//! 盒子的存储：`nous.db` 里 `boxes` / `box_sections` 两张表。
//!
//! ## 为什么是 SQLite 而不是一个 JSON 文件
//!
//! 盒子树会一直长（无限层级 × 每个盒子若干段），整棵树写成一个文件时，改一个名字要
//! 重写全部；两个人/两个窗口同时改就靠「最后写的人赢」。这里每次写只动一行，
//! `PRAGMA foreign_keys` + `ON DELETE CASCADE` 让「删盒子连段一起删」由库保证，
//! 而不是靠调用方记得。
//!
//! ## 三条规矩
//!
//! 1. **迁移单向、版本只增**：`schema_version` 是版本表，一条迁移一个事务。
//! 2. **没有直接时钟**：`created_at` / `updated_at` 全由调用方传（可以穷举测）。
//! 3. **连接是进程内的**：库路径来自 `NOUS_PLUGINS_DB`，由宿主的入口读一次传进来，
//!    本模块不读环境变量。
//!
//! ## 无 IO 替身
//!
//! [`BoxStore::open_in_memory`] 是同一个 `BoxStore`、同一份迁移与约束，只是不落盘
//! （`platform` 层的要求：有 IO 就要有不碰 IO 的那一份）。判据里需要「不碰盘也能验」
//! 的地方用它。

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::spec::{
    clean_name, is_descendant, BoxNode, EditBox, NewBox, Refusal, Section, SectionWrite, Snapshot,
};

/// 这一版支持的 schema 版本（迁移链最后一条）。
pub const CURRENT_VERSION: u32 = 1;

/// 版本表名。`nous_plugins` 前缀是本库的名字空间（一个库将来还住别的插件）。
pub const VERSION_TABLE: &str = "nous_plugins_schema";

/// 打开 / 迁移时可能出的错。
#[derive(Debug)]
pub enum StoreError {
    /// 库比代码新：拒绝打开，别让写入落在看不懂的表结构上。
    SchemaTooNew { found: u32, supported: u32 },
    /// 迁移链断了（版本号不连续）。
    MigrationChain { expected: u32, found: u32 },
    /// 业务拒绝：名字空、找不到、成环、重名。
    Refused(Refusal),
    /// SQLite / IO 自己的失败，原样带上。
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<Refusal> for StoreError {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaTooNew { found, supported } => {
                write!(f, "库版本 {found} 比代码支持的 {supported} 新，拒绝打开")
            }
            Self::MigrationChain { expected, found } => {
                write!(f, "迁移链断了：期望 {expected}，遇到 {found}")
            }
            Self::Refused(refusal) => f.write_str(&refusal.message()),
            Self::Sqlite(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StoreError {}

pub type Result<T> = std::result::Result<T, StoreError>;

/// 第一版：两张表 + 两条索引 + 级联删除。
///
/// `parent` 自引用、`ON DELETE CASCADE`：删一个盒子，它的整棵子树一起走
/// （链再深也只走一次递归删除，由库负责）。
const V1: &str = r#"
CREATE TABLE boxes (
  id          INTEGER PRIMARY KEY,
  parent      INTEGER REFERENCES boxes(id) ON DELETE CASCADE,
  name        TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
) STRICT;

CREATE INDEX boxes_by_parent ON boxes (parent);

CREATE TABLE box_sections (
  box_id     INTEGER NOT NULL REFERENCES boxes(id) ON DELETE CASCADE,
  name       TEXT NOT NULL,
  kind       TEXT NOT NULL DEFAULT '',
  body       TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (box_id, name)
) STRICT;
"#;

/// 迁移链：版本号从 1 连续排到 [`CURRENT_VERSION`]。
pub fn steps() -> Vec<(u32, &'static str)> {
    vec![(1, V1)]
}

/// 一份盒子库。单写者：WAL + `busy_timeout`（与 `docs/storage.md` §7 同一组数）。
pub struct BoxStore {
    conn: Connection,
}

impl BoxStore {
    /// 打开（不存在就建），设好 pragma，再把迁移推到 [`CURRENT_VERSION`]。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA busy_timeout=5000;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;",
        )?;
        migrate(&mut conn)?;
        let store = Self { conn };
        let found = store.schema_version()?;
        if found != CURRENT_VERSION {
            return Err(StoreError::SchemaTooNew {
                found,
                supported: CURRENT_VERSION,
            });
        }
        Ok(store)
    }

    /// 内存库：同一份迁移、同一套约束，零文件 IO（判据用）。
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        // 外键约束默认是关的，内存库也一样要显式开，否则级联删除在测试里是假的。
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// 多个端点同时读它：一份库包在锁里共享。
    ///
    /// `rusqlite::Connection` 不是 `Sync`（里面是 `RefCell`），所以进程内共享只能靠
    /// `Mutex`。一把锁而不是连接池：盒子库的写入是人的节奏（改名、搬家），
    /// 读是整棵树一次拿完；池只会把「一个写者在排队」变复杂，不会更快。
    /// 单写者的前提与 `docs/storage.md` §7 一致（WAL + busy_timeout）。
    pub fn shared(self) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(self))
    }

    /// 库的 schema 版本（`--check` / 诊断用）。
    pub fn schema_version(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            &format!("SELECT version FROM {VERSION_TABLE} WHERE singleton = 1"),
            [],
            |row| row.get(0),
        )?)
    }

    // ── 读 ────────────────────────────────────────────────────────────

    /// 整棵树：盒子按 id、段按 (盒子, 名字) 排好序。
    pub fn snapshot(&self) -> Result<Snapshot> {
        let mut boxes = self
            .conn
            .prepare(
                "SELECT id, parent, name, description, created_at, updated_at
                 FROM boxes ORDER BY id",
            )?
            .query_map([], |row| {
                Ok(BoxNode {
                    id: row.get(0)?,
                    parent: row.get(1)?,
                    name: row.get(2)?,
                    description: row.get(3)?,
                    created_at: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        boxes.sort_by_key(|node| node.id);
        let mut sections = self
            .conn
            .prepare(
                "SELECT box_id, name, kind, body, updated_at
                 FROM box_sections ORDER BY box_id, name",
            )?
            .query_map([], |row| {
                Ok(Section {
                    box_id: row.get(0)?,
                    name: row.get(1)?,
                    kind: row.get(2)?,
                    body: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        sections.sort_by(|a, b| (a.box_id, &a.name).cmp(&(b.box_id, &b.name)));
        Ok(Snapshot { boxes, sections })
    }

    /// 盒子数（诊断用；不读整棵树）。
    pub fn count(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM boxes", [], |row| row.get(0))?;
        Ok(n as usize)
    }

    /// 一个盒子（含它下面整棵子树）。
    ///
    /// 从根往下走一遍（`children` 表 + 队列），不是「对每个盒子都往上找一次根」：
    /// 后者的代价是 深度 × 盒子数，树一深就成平方。
    pub fn subtree(&self, id: u64) -> Result<Snapshot> {
        let snapshot = self.snapshot()?;
        if !snapshot.boxes.iter().any(|node| node.id == id) {
            return Err(Refusal::NotFound.into());
        }
        let mut children: std::collections::BTreeMap<u64, Vec<u64>> =
            std::collections::BTreeMap::new();
        for node in &snapshot.boxes {
            if let Some(parent) = node.parent {
                children.entry(parent).or_default().push(node.id);
            }
        }
        let mut keep: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        let mut queue = vec![id];
        while let Some(current) = queue.pop() {
            if !keep.insert(current) {
                continue; // 成环的那一圈：每个盒子只进一次
            }
            if let Some(kids) = children.get(&current) {
                queue.extend(kids.iter().copied());
            }
        }
        Ok(Snapshot {
            boxes: snapshot
                .boxes
                .iter()
                .filter(|node| keep.contains(&node.id))
                .cloned()
                .collect(),
            sections: snapshot
                .sections
                .iter()
                .filter(|section| keep.contains(&section.box_id))
                .cloned()
                .collect(),
        })
    }

    // ── 写 ────────────────────────────────────────────────────────────

    /// 建一个盒子。父不存在 → 404 语义的拒绝（不是悄悄建成根）。
    pub fn create(&self, new: NewBox, now_ms: i64) -> Result<BoxNode> {
        let name = clean_name(&new.name)?;
        // 先做完全部检查再开事务：拒绝路径上不留一个「开了一半又 drop 回去」的事务
        // （`Transaction` 的 Drop 会回滚，但那依赖 drop 顺序，不如根本不开始）。
        if let Some(parent) = new.parent {
            let exists: Option<u64> = self
                .conn
                .query_row("SELECT id FROM boxes WHERE id = ?1", [parent], |row| {
                    row.get(0)
                })
                .optional()?;
            if exists.is_none() {
                return Err(Refusal::NotFound.into());
            }
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO boxes (parent, name, description, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            rusqlite::params![new.parent, name, new.description, now_ms],
        )?;
        let id = tx.last_insert_rowid() as u64;
        tx.commit()?;
        Ok(BoxNode {
            id,
            parent: new.parent,
            name,
            description: new.description,
            created_at: now_ms,
            updated_at: now_ms,
        })
    }

    /// 改一个盒子。只有给了的字段动，`updated_at` 一定动。
    pub fn edit(&self, id: u64, edit: EditBox, now_ms: i64) -> Result<BoxNode> {
        let snapshot = self.snapshot()?;
        let Some(mut node) = snapshot.boxes.iter().find(|node| node.id == id).cloned() else {
            return Err(Refusal::NotFound.into());
        };
        if let Some(parent) = edit.parent {
            if let Some(target) = parent {
                // 目标必须存在；不能是自己；不能是自己的后代（那就是环）。
                if !snapshot.boxes.iter().any(|node| node.id == target) {
                    return Err(Refusal::NotFound.into());
                }
                if target == id || is_descendant(&snapshot.boxes, id, target) {
                    return Err(Refusal::Cycle.into());
                }
            }
            node.parent = parent;
        }
        if let Some(name) = edit.name {
            node.name = clean_name(&name)?;
        }
        if let Some(description) = edit.description {
            node.description = description;
        }
        node.updated_at = now_ms;
        self.conn.execute(
            "UPDATE boxes SET parent = ?1, name = ?2, description = ?3, updated_at = ?4
             WHERE id = ?5",
            rusqlite::params![
                node.parent,
                node.name,
                node.description,
                node.updated_at,
                node.id
            ],
        )?;
        Ok(node)
    }

    /// 删一个盒子：它的整棵子树与所有段由外键级联一起删。
    pub fn delete(&self, id: u64) -> Result<()> {
        let changed = self.conn.execute("DELETE FROM boxes WHERE id = ?1", [id])?;
        if changed == 0 {
            return Err(Refusal::NotFound.into());
        }
        Ok(())
    }

    /// 写一段：盒子里没有这个名字就是新建，有就是覆盖（`name` 给了就顺带改名，
    /// 改名撞上已有名字是拒绝，不是静默合并）。
    pub fn write_section(
        &self,
        box_id: u64,
        key: &str,
        write: SectionWrite,
        now_ms: i64,
    ) -> Result<Section> {
        let key = clean_name(key)?;
        // 同 `create`：检查全部做完再开事务。
        let exists: Option<u64> = self
            .conn
            .query_row("SELECT id FROM boxes WHERE id = ?1", [box_id], |row| {
                row.get(0)
            })
            .optional()?;
        if exists.is_none() {
            return Err(Refusal::NotFound.into());
        }
        let current: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT name, kind, body FROM box_sections WHERE box_id = ?1 AND name = ?2",
                rusqlite::params![box_id, key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (name, kind, body) = current.unwrap_or((key.clone(), String::new(), String::new()));
        let name = match write.name {
            Some(new_name) => clean_name(&new_name)?,
            None => name,
        };
        if name != key {
            let taken: Option<String> = self
                .conn
                .query_row(
                    "SELECT name FROM box_sections WHERE box_id = ?1 AND name = ?2",
                    rusqlite::params![box_id, name],
                    |row| row.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(Refusal::DuplicateSection.into());
            }
        }
        let tx = self.conn.unchecked_transaction()?;
        let kind = write.kind.unwrap_or(kind);
        let body = write.body.unwrap_or(body);
        tx.execute(
            "INSERT INTO box_sections (box_id, name, kind, body, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (box_id, name) DO UPDATE SET
                 kind = excluded.kind, body = excluded.body, updated_at = excluded.updated_at",
            rusqlite::params![box_id, name, kind, body, now_ms],
        )?;
        if name != key {
            // 改名 = 删旧插新（主键是 (box_id, name)，没有别的身份）。
            tx.execute(
                "DELETE FROM box_sections WHERE box_id = ?1 AND name = ?2",
                rusqlite::params![box_id, key],
            )?;
        }
        tx.commit()?;
        Ok(Section {
            box_id,
            name,
            kind,
            body,
            updated_at: now_ms,
        })
    }

    /// 删一段。
    pub fn delete_section(&self, box_id: u64, name: &str) -> Result<()> {
        let changed = self.conn.execute(
            "DELETE FROM box_sections WHERE box_id = ?1 AND name = ?2",
            rusqlite::params![box_id, name],
        )?;
        if changed == 0 {
            return Err(Refusal::NotFound.into());
        }
        Ok(())
    }
}

impl std::fmt::Debug for BoxStore {
    /// 打印版本，不打印连接（连接里没有值得看的东西，`rusqlite::Connection` 也没实现 `Debug`）。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoxStore")
            .field("schema_version", &self.schema_version().ok())
            .finish()
    }
}

/// 建版本表 → 读版本 → 按链推进（可重复调用，第二次什么都不做）。
fn migrate(conn: &mut Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {VERSION_TABLE} (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             version   INTEGER NOT NULL
         ) STRICT;"
    ))?;
    let found: Option<u32> = conn
        .query_row(
            &format!("SELECT version FROM {VERSION_TABLE} WHERE singleton = 1"),
            [],
            |row| row.get(0),
        )
        .optional()?;
    let mut current = match found {
        Some(version) => version,
        None => {
            conn.execute(
                &format!("INSERT INTO {VERSION_TABLE} (singleton, version) VALUES (1, 0)"),
                [],
            )?;
            0
        }
    };
    if current > CURRENT_VERSION {
        return Err(StoreError::SchemaTooNew {
            found: current,
            supported: CURRENT_VERSION,
        });
    }
    for (version, sql) in steps() {
        if version <= current {
            continue;
        }
        if version != current + 1 {
            return Err(StoreError::MigrationChain {
                expected: current + 1,
                found: version,
            });
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(sql)?;
        tx.execute(
            &format!("UPDATE {VERSION_TABLE} SET version = ?1 WHERE singleton = 1"),
            [version],
        )?;
        tx.commit()?;
        current = version;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> BoxStore {
        BoxStore::open_in_memory().unwrap()
    }

    /// 级联删除是**库**保证的，不是 API 保证的：关掉外键约束它会失效。
    /// 这条钉住「打开时真的开了 PRAGMA foreign_keys」。
    #[test]
    fn foreign_keys_are_on_so_cascade_is_real() {
        let store = store();
        let fk: i64 = store
            .conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 1, "内存库也要显式开外键，否则级联删除在测试里是假的");
    }

    fn new(parent: Option<u64>, name: &str) -> NewBox {
        NewBox {
            parent,
            name: name.to_string(),
            description: String::new(),
        }
    }

    /// 三级、五级、随便几级都建得出来，深度就是链长。
    #[test]
    fn boxes_nest_to_any_depth() {
        let store = store();
        let mut parent = None;
        for level in 1..=12 {
            let node = store
                .create(new(parent, &format!("第{level}级")), level as i64)
                .unwrap();
            parent = Some(node.id);
        }
        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.boxes.len(), 12);
        assert_eq!(snapshot.depth_of(snapshot.boxes.last().unwrap().id), 12);
        assert_eq!(snapshot.roots().len(), 1);
    }

    /// 把盒子搬到自己的后代下面 = 环，必须拒绝，树不动。
    #[test]
    fn moving_a_box_under_its_own_descendant_is_refused() {
        let store = store();
        let root = store.create(new(None, "根"), 1).unwrap();
        let child = store.create(new(Some(root.id), "子"), 2).unwrap();
        let grand = store.create(new(Some(child.id), "孙"), 3).unwrap();
        let edit = EditBox {
            parent: Some(Some(grand.id)),
            ..Default::default()
        };
        assert!(matches!(
            store.edit(root.id, edit, 4),
            Err(StoreError::Refused(Refusal::Cycle))
        ));
        // 搬到自己身上也一样
        let edit = EditBox {
            parent: Some(Some(root.id)),
            ..Default::default()
        };
        assert!(matches!(
            store.edit(root.id, edit, 4),
            Err(StoreError::Refused(Refusal::Cycle))
        ));
        // 合法搬家：孙 → 根
        let edit = EditBox {
            parent: Some(Some(root.id)),
            ..Default::default()
        };
        let moved = store.edit(grand.id, edit, 5).unwrap();
        assert_eq!(moved.parent, Some(root.id));
        assert_eq!(store.snapshot().unwrap().depth_of(grand.id), 2);
    }

    /// 删父节点，整棵子树和所有段一起走（外键级联，不是调用方记得删）。
    #[test]
    fn deleting_a_box_takes_its_subtree_and_sections() {
        let store = store();
        let root = store.create(new(None, "根"), 1).unwrap();
        let child = store.create(new(Some(root.id), "子"), 2).unwrap();
        store
            .write_section(
                child.id,
                "笔记",
                SectionWrite {
                    body: Some("正文".into()),
                    ..Default::default()
                },
                3,
            )
            .unwrap();
        store.delete(root.id).unwrap();
        let snapshot = store.snapshot().unwrap();
        assert!(snapshot.boxes.is_empty());
        assert!(snapshot.sections.is_empty());
    }

    /// 段：没有就建、有就覆盖；盒子里重名是拒绝。
    #[test]
    fn sections_upsert_and_rename_collisions_are_refused() {
        let store = store();
        let b = store.create(new(None, "盒"), 1).unwrap();
        let s = store
            .write_section(
                b.id,
                "清单",
                SectionWrite {
                    kind: Some("list".into()),
                    body: Some("a".into()),
                    ..Default::default()
                },
                2,
            )
            .unwrap();
        assert_eq!(
            (s.name.as_str(), s.kind.as_str(), s.body.as_str()),
            ("清单", "list", "a")
        );
        // 只改正文：kind 保留
        let s = store
            .write_section(
                b.id,
                "清单",
                SectionWrite {
                    body: Some("b".into()),
                    ..Default::default()
                },
                3,
            )
            .unwrap();
        assert_eq!(
            (s.kind.as_str(), s.body.as_str(), s.updated_at),
            ("list", "b", 3)
        );
        // 另一个段，改名撞上「清单」
        store
            .write_section(b.id, "别的", SectionWrite::default(), 4)
            .unwrap();
        let clash = store.write_section(
            b.id,
            "别的",
            SectionWrite {
                name: Some("清单".into()),
                ..Default::default()
            },
            5,
        );
        assert!(matches!(
            clash,
            Err(StoreError::Refused(Refusal::DuplicateSection))
        ));
        // 改名成功：旧名消失、新名在位
        let renamed = store
            .write_section(
                b.id,
                "别的",
                SectionWrite {
                    name: Some("新名".into()),
                    ..Default::default()
                },
                6,
            )
            .unwrap();
        assert_eq!(renamed.name, "新名");
        let names: Vec<String> = store
            .snapshot()
            .unwrap()
            .sections_of(b.id)
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(names, vec!["新名".to_string(), "清单".to_string()]);
    }

    /// 写一段到不存在的盒子 = 404 语义，不会凭空造盒子。
    #[test]
    fn writing_into_a_missing_box_is_not_found() {
        let store = store();
        let got = store.write_section(42, "x", SectionWrite::default(), 1);
        assert!(matches!(got, Err(StoreError::Refused(Refusal::NotFound))));
    }

    /// 空白名字建不出盒子。
    #[test]
    fn blank_names_are_refused() {
        let store = store();
        assert!(matches!(
            store.create(new(None, "   "), 1),
            Err(StoreError::Refused(Refusal::EmptyName))
        ));
    }

    /// 库比代码新：拒绝打开（判据用一份手工把版本调高的库）。
    #[test]
    fn a_newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nous-plugins.db");
        {
            let store = BoxStore::open(&path).unwrap();
            let _ = store;
        }
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(&format!("UPDATE {VERSION_TABLE} SET version = 99"), [])
                .unwrap();
        }
        assert!(matches!(
            BoxStore::open(&path),
            Err(StoreError::SchemaTooNew { found: 99, .. })
        ));
    }
}
