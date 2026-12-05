//! 会话数据从哪来。端点层只认这个 trait，不认具体存储。
//!
//! ## 为什么是一层 trait
//!
//! 判据不能依赖 `fixtures/agent.sqlite`：它是真实用户数据、不进 git，CI 上不存在。
//! 于是「HTTP 形状对不对」用假源测（手写 `SessionItem` / entry JSON），「fixture 读得出
//! 同形 JSON」由 `scripts/verify.sh` 第 2 段单独跑（`nous-fixture`）。两层各测一面。
//!
//! ## 为什么每次请求重新读，而不是开库时缓存一份
//!
//! `POST /messages` / `fork` 会往**同一份库**写。缓存一份 `ImportedStore` 等于在端点层
//! 再造一个失效管理：写进去的会话在 `/v1/sessions` 里看不见，测试就会去测缓存而不是测库。
//! 189 条会话的全量读是毫秒级；真到了量级瓶颈，那时候已经有提交信号可以用来失效。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi_durable::storage::cursor::{Cursor, ScanOrder};
// `BEGIN DEFERRED` / `COMMIT` 走 `SqliteExecutor`（快照要在同一个读事务里）。
use pi_durable::SqliteExecutor;
use pi_durable::storage::import::ImportedStore;
use pi_durable::storage::sessions::SessionItem;
pub use pi_durable::SearchItem;
use serde_json::{json, Value};

use crate::error::{self, Result, SessionError};

/// `#156`：SSE 首帧要的**同一份切点**上的全部基线数据。
///
/// 为什么不是「路由层自己拼几个 GET」：`seq` 与各表必须来自同一个读事务，否则
/// 「快照到 N，另一个 GET 读到 N+10」没有对账方法（票面 §1 明令禁止）。真源在
/// 一个 `BEGIN DEFERRED` 读事务里把五样一起读出来；假源给默认实现。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SnapshotView {
    /// 切点：这份数据对应的提交 `seq`（空库 `None` / 假源 `None`）。
    pub seq: Option<i64>,
    /// 完整的 `pi.live`（`run` / `generation` / `tools` / `nestedTools` / `compactions` …）。
    pub live: Option<Value>,
    /// entry 历史，新的在前（`snapshot.entries`）。
    pub entries: Vec<Value>,
    /// 活的 `tasks` 记录（`status != "terminal"`），id 升序。
    pub tasks: Vec<Value>,
    /// 还没收场的提交（`queued` / `placed` / `unanswered`），按 id 升序。
    ///
    /// **队列顺序的唯一真相是 `pi.inbox.items[]` 的数组顺序**（`#160` F1）：这个数组只是
    /// 稳定顺序，客户端按 `id` 与队列项关联，不从这里的先后推「下一条会答谁」。
    pub submissions: Vec<Value>,
    /// 会话作用域文档的当前值：`[{documentId, kind, key, value}]`。
    pub documents: Vec<Value>,
}

/// 端点要读的两类东西：会话快照 + 分页历史。
pub trait SessionSource: Send + Sync {
    /// 会话树，新的在前（`GET /v1/sessions`）。
    fn sessions(&self) -> Result<Vec<SessionItem>>;

    /// 把 `device` 编目的档位表交给投影层。默认什么都不做：假源不关心档位，
    /// 真源覆写它，在装配期把编目折成纯数据（kernel 不依赖 app 层的编目 crate）。
    fn set_model_levels(&self, _models: &nous_device::ModelsResponse) {}

    /// 一个会话的 entry 历史，新的在前（`snapshot.entries` 用它）。
    fn entries(&self, session: i64) -> Result<Vec<Value>>;

    /// 一页 entry：`(items, next)`。默认实现从 [`entries`](Self::entries) 里切，
    /// 够假源用；真源覆写它走库里的游标扫描。
    fn entries_page(
        &self,
        session: i64,
        limit: usize,
        cursor: Option<&Cursor>,
    ) -> Result<(Vec<Value>, Option<Cursor>)> {
        // 上限是**端点策略**（`wire.md` 的 1000），不在这里悄悄夹 —— 否则路由层漏夹也测不出来。
        let limit = limit.max(1);
        let after = cursor.map(|cursor| cursor.after).unwrap_or(i64::MAX);
        let mut items: Vec<Value> = self
            .entries(session)?
            .into_iter()
            .filter(|entry| entry.get("id").and_then(Value::as_i64).unwrap_or(0) < after)
            .collect();
        let next = if items.len() > limit {
            items.truncate(limit);
            items
                .last()
                .and_then(|entry| entry.get("id").and_then(Value::as_i64))
                .map(|id| Cursor::new(id, ScanOrder::Descending))
        } else {
            None
        };
        Ok((items, next))
    }

    /// 正在生成的那条消息（`snapshot.generation.message`）；没有就是 `None`。
    fn live_message(&self, session: i64) -> Result<Option<Value>>;

    /// `#156`：首帧的完整基线（同一份切点）。默认实现只拼老的三样 ——
    /// 假源不假装读得出库里的任务 / 提交 / 文档。
    fn snapshot_view(&self, session: i64) -> Result<SnapshotView> {
        let message = self.live_message(session)?;
        let live = message.map(|message| json!({ "generation": { "message": message } }));
        Ok(SnapshotView {
            seq: None,
            live,
            entries: self.entries(session)?,
            tasks: Vec::new(),
            submissions: Vec::new(),
            documents: Vec::new(),
        })
    }

    /// 会话在不在。不存在时端点返回 404，而不是空快照。
    fn exists(&self, session: i64) -> Result<bool> {
        Ok(self.sessions()?.iter().any(|item| item.id == session))
    }

    fn search(&self, query: &str, kind: &str) -> Result<Vec<SearchItem>> {
        let _ = (query, kind);
        Err(SessionError::Conflict("search not configured".into()))
    }

    /// #85：谁在用某个扩展 / 技能。读会话记录的对应字段。
    fn usage(&self, field: &str) -> Result<Value> {
        let _ = field;
        Ok(json!({}))
    }

    /// #110：active 会话里谁还在用这个扩展（只读，按生效值扫）。
    /// 返回 `(会话名, detail)`；假源默认没引用，不假装读得出库。
    fn ext_refs(&self, _name: &str) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
}

/// 只读打开一份库（上游 v2 或本库自己的都行）。**永远不写回去**。
pub struct ImportedSource {
    path: PathBuf,
    model_levels: std::sync::Mutex<BTreeMap<String, Vec<String>>>,
}

impl ImportedSource {
    pub fn open(path: impl AsRef<Path>) -> Result<Arc<Self>> {
        let path = path.as_ref().to_path_buf();
        // 开库时就试读一次：路径错了要在装配期报，不要等第一个请求。
        ImportedStore::read(&path)
            .map_err(|error| SessionError::Internal(format!("open {}: {error}", path.display())))?;
        Ok(Arc::new(Self {
            path,
            model_levels: std::sync::Mutex::new(BTreeMap::new()),
        }))
    }

    /// 把 `device` 编目折成 `"provider/modelId" → thinkingLevels`。
    /// 只在装配期算一次；端点层不理解模型语义。
    fn fold_levels(models: &nous_device::ModelsResponse) -> BTreeMap<String, Vec<String>> {
        models
            .items
            .iter()
            .map(|item| {
                (
                    format!("{}/{}", item.provider, item.model_id),
                    item.thinking_levels.clone(),
                )
            })
            .collect()
    }

    fn store(&self) -> Result<ImportedStore> {
        ImportedStore::read(&self.path).map_err(|error| {
            SessionError::Internal(format!("read {}: {error}", self.path.display()))
        })
    }

    /// 按会话直查用的只读句柄。
    ///
    /// 开一次连接很便宜（微秒级），但它必须**每次请求现开**：写者（`POST /messages` 等）
    /// 与这里共用同一个库文件，WAL 下新提交对同一连接的下一次读可见 —— 而缓存一个连接
    /// 或缓存一份 `ImportedStore` 就轮到我们自己做失效管理（`source.rs` 顶部那段注释
    /// 说的就是这个）。现开的只读连接由 SQLite 的 MVCC 保证「看到最新已提交」。
    fn db(&self) -> Result<pi_durable::LocalDatabase> {
        pi_durable::LocalDatabase::open_read_only(&self.path).map_err(|error| {
            SessionError::Internal(format!("open {}: {error}", self.path.display()))
        })
    }

    fn schema() -> pi_durable::SqliteSchema {
        pi_durable::SqliteSchema::unprefixed()
    }
}

impl SessionSource for ImportedSource {
    fn set_model_levels(&self, models: &nous_device::ModelsResponse) {
        *self.model_levels.lock().unwrap_or_else(|e| e.into_inner()) =
            Self::fold_levels(models);
    }

    /// **直查**：每张表都把过滤下推到 SQL（名字/置顶读一份文档、每个会话的
    /// agent/last/busy 各一条索引查询），成本只跟会话数有关，跟库里堆了多少
    /// `document_revisions`（partial 100ms 一条）无关。
    fn sessions(&self) -> Result<Vec<SessionItem>> {
        let levels = self.model_levels.lock().unwrap_or_else(|e| e.into_inner());
        pi_durable::storage::sessions::render_sessions_query(&self.db()?, &Self::schema(), &levels)
        .map_err(|error| SessionError::Internal(format!("render /v1/sessions: {error}")))
    }

    /// **直查**，不是全库导出：`WHERE conversation_id = ?`。
    ///
    /// 早先这两条读走的是 [`Self::store`]（`ImportedStore::read`，为导入/迁移设计的
    /// 全库导出）。线上 13 万行调度器心跳把这个端点拖到了 5 秒 —— 成本跟**整库总量**
    /// 成正比，而且库每天都在长。现在只碰到这一条会话自己的行。
    fn entries(&self, session: i64) -> Result<Vec<Value>> {
        pi_durable::storage::sessions::render_entries_query(&self.db()?, &Self::schema(), session)
            .map_err(|error| SessionError::Internal(format!("render entries: {error}")))
    }

    fn entries_page(
        &self,
        session: i64,
        limit: usize,
        cursor: Option<&Cursor>,
    ) -> Result<(Vec<Value>, Option<Cursor>)> {
        pi_durable::storage::sessions::render_entries_page_query(
            &self.db()?,
            &Self::schema(),
            session,
            limit,
            cursor,
        )
        .map_err(|error| SessionError::Internal(format!("render entries page: {error}")))
    }

    /// 一条 `SELECT 1`（见 [`conversation_exists`]）。
    ///
    /// 默认实现是「把全部会话渲染出来再找」—— 于是 `entries` 一次请求全库读两遍。
    fn exists(&self, session: i64) -> Result<bool> {
        pi_durable::storage::sessions::conversation_exists(&self.db()?, &Self::schema(), session)
            .map_err(|error| SessionError::Internal(format!("exists {session}: {error}")))
    }

    /// **直查**：`pi.live` 按地址下推，重放只读本文档的 revision —— 整张
    /// `document_revisions` 表（partial 100ms 一条）不再逐行筛一遍。
    fn live_message(&self, session: i64) -> Result<Option<Value>> {
        pi_durable::storage::sessions::render_live_message_query(&self.db()?, &Self::schema(), session)
            .map_err(|error| SessionError::Internal(format!("render live message: {error}")))
    }

    /// **一个读事务里的五样**：`seq`（`durable_metadata.next_seq - 1`）、`pi.live`、
    /// entries、活任务、未收场提交、会话作用域文档。SQLite 的 deferred 事务在第一次读
    /// 时定住快照，之后的提交看不见 —— 所以这五样对得上同一个 `seq`。
    ///
    /// 不缓存连接（见模块顶部那段）：事务只活这一个请求。
    fn snapshot_view(&self, session: i64) -> Result<SnapshotView> {
        let db = self.db()?;
        let schema = Self::schema();
        db.exec("BEGIN DEFERRED")
            .map_err(|error| SessionError::Internal(format!("snapshot begin: {error}")))?;
        let result = (|| {
            let seq = pi_durable::storage::sessions::current_seq_query(&db, &schema)?;
            let live = pi_durable::storage::sessions::conversation_live_query(&db, &schema, session)?;
            let entries = pi_durable::storage::sessions::render_entries_query(&db, &schema, session)?;
            let tasks = pi_durable::storage::sessions::conversation_tasks_query(&db, &schema, session)?;
            let submissions =
                pi_durable::storage::sessions::conversation_submissions_query(&db, &schema, session)?;
            let documents =
                pi_durable::storage::sessions::conversation_documents_query(&db, &schema, session)?;
            Ok::<_, pi_durable::StorageError>(SnapshotView {
                seq: Some(seq),
                live,
                entries,
                tasks,
                submissions,
                documents,
            })
        })();
        // 读事务永远以 `COMMIT` 收尾（它只定快照，不写）；出错也回滚掉，不让它挂在连接上。
        let finish = match result {
            Ok(_) => db.exec("COMMIT"),
            Err(_) => db.exec("ROLLBACK"),
        };
        if let Err(error) = finish {
            return Err(SessionError::Internal(format!("snapshot end: {error}")));
        }
        result.map_err(|error| SessionError::Internal(format!("snapshot: {error}")))
    }

    fn search(&self, query: &str, kind: &str) -> Result<Vec<SearchItem>> {
        let store = self.store()?;
        let map_err = |error| SessionError::Internal(format!("search {kind}: {error}"));
        let mut items = match kind {
            "sessions" => pi_durable::search_sessions(&store, query).map_err(map_err)?,
            "documents" => pi_durable::search_documents(&store, query).map_err(map_err)?,
            _ => {
                let mut items = pi_durable::search_sessions(&store, query).map_err(map_err)?;
                items.extend(pi_durable::search_documents(&store, query).map_err(map_err)?);
                items
            }
        };
        // `all` 是两类命中的合并：会话 id 是数字（新的在前），文档地址是字符串，
        // 两者没有同一条时间轴。按 kind 分组 + 组内降序，顺序稳定可断言。
        items.sort_by(|a, b| {
            b.kind
                .cmp(&a.kind)
                .then_with(|| match (a.kind, b.kind) {
                    ("sessions", "sessions") => {
                        let left = a.id.parse::<i64>().unwrap_or(0);
                        let right = b.id.parse::<i64>().unwrap_or(0);
                        right.cmp(&left)
                    }
                    _ => b.id.cmp(&a.id),
                })
        });
        Ok(items)
    }

    fn usage(&self, field: &str) -> Result<Value> {
        pi_durable::usage(&self.store()?, field)
            .map_err(|error| SessionError::Internal(format!("usage {field}: {error}")))
    }

    fn ext_refs(&self, name: &str) -> Result<Vec<(String, String)>> {
        pi_durable::ext_refs(&self.store()?, name)
            .map_err(|error| SessionError::Internal(format!("ext refs {name}: {error}")))
    }
}
