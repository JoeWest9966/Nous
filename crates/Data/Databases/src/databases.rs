//! 库清单引擎：建 / 列 / 改显示名 / 物理改名 / 删 + 启动对账。
//!
//! 这一层不碰 HTTP，也不读环境变量：根目录由宿主给（`Databases::open(root)`），
//! handler 在 [`crate::routes`]。
//!
//! ## 目录
//!
//! ```text
//! <root>/databases/manifest.json   ← 清单（唯一真相）
//! <root>/databases/intents/        ← 改名 intent（改名前落盘，成功后删）
//! <root>/databases/<dbId>/         ← 一份物理库（nous.db / nous-plugins.db / … 由 StorageProvider 打开）
//! <root>/nous.db                   ← 旧单库；首次启动被领养进 databases/default/
//! ```
//!
//! ## 崩溃对账（本票拍板的策略，见 `docs/decisions.md`）
//!
//! - **清单有、目录没有** → 从清单摘除（幽灵库）。理由：manifest 是真相，目录不在 = 那份库
//!   已经不在这台盘上，留着清单只会让每个读口都 500。
//! - **目录有、清单没有** → 领养进清单（displayName = id）。理由：建库的崩溃窗口是
//!   「目录已建、清单还没写」，丢数据比多一行清单更糟。被删库的崩溃窗口也落在这里，所以
//!   删除的顺序是**先删目录、后改清单**：kill -9 后目录没了，清单行按上一条摘除。
//! - **改名**：intent 先落盘；目录 rename 后再改清单。重启时 intent 在、新目录在、清单元 id
//!   还在 → 补完；新目录不在 → 当作没改过。intent 两端目录都在 = 异常，两边各自成库并报告。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::error::DatabasesError;
use crate::manifest::{
    self, database_dir, databases_root, intent_path, intents_root, manifest_path, DatabaseEntry,
    Manifest, RenameIntent, LEGACY_FILES,
};

/// 宿主报给清单层的「这份库现在多忙」。**全部由宿主算**，清单层不猜。
///
/// `sessions` / `tasks` 是库里的总条数（删库要空库）；`live_sessions` / `live_tasks`
/// 是活着的（删 / 改名一律 409）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DatabaseUsage {
    pub sessions: u64,
    pub tasks: u64,
    pub live_sessions: u64,
    pub live_tasks: u64,
}

impl DatabaseUsage {
    pub fn is_empty(&self) -> bool {
        self.sessions == 0 && self.tasks == 0
    }

    pub fn is_busy(&self) -> bool {
        self.live_sessions > 0 || self.live_tasks > 0
    }
}

/// `POST /v1/databases` 的结果。
#[derive(Debug, Clone)]
pub struct CreateOutcome {
    pub entry: DatabaseEntry,
    /// 同 `requestId` 重放：没有第二次建库。
    pub replay: bool,
}

/// `PATCH /v1/databases/:db` 的结果。
#[derive(Debug, Clone)]
pub struct PatchOutcome {
    pub entry: DatabaseEntry,
    /// 这次真的做了物理改名（目录 rename）。
    pub renamed: bool,
    /// 同 `requestId` 重放：没有第二次变更。
    pub replay: bool,
}

/// `DELETE /v1/databases/:db` 的结果。
#[derive(Debug, Clone)]
pub struct RemoveOutcome {
    pub id: String,
    pub deleted: bool,
}

/// 库清单引擎。**一份进程一份**（`Arc<Mutex<Databases>>` 由宿主持有）。
pub struct Databases {
    root: PathBuf,
    manifest: Manifest,
    repairs: Vec<String>,
}

impl Databases {
    /// 打开数据根：建目录、清理临时文件、读清单、跑对账。
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, DatabasesError> {
        let mut databases = Self {
            root: root.into(),
            manifest: Manifest::default(),
            repairs: Vec::new(),
        };
        databases.bootstrap()?;
        Ok(databases)
    }

    /// 数据根（`databases/` 的上一级）。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 清单当前内容（只读）。
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// 列库（按 id 排序，稳定）。
    pub fn list(&self) -> Vec<DatabaseEntry> {
        let mut entries = self.manifest.databases.clone();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries
    }

    pub fn get(&self, id: &str) -> Option<&DatabaseEntry> {
        self.manifest
            .databases
            .iter()
            .find(|entry| entry.id.eq_ignore_ascii_case(id))
    }

    /// 最近一次 `open` 的对账报告（人话，给日志 / 观测）。
    pub fn repairs(&self) -> &[String] {
        &self.repairs
    }

    /// 一份库目录的字节数（列库的 `size`；目录不在 = 0）。
    pub fn size(&self, id: &str) -> u64 {
        dir_size(&database_dir(&self.root, id))
    }

    /// 这一份库在磁盘上的目录。
    pub fn database_dir(&self, id: &str) -> PathBuf {
        database_dir(&self.root, id)
    }

    /// `POST /v1/databases`：建库（`id` 缺省由引擎铸）。
    ///
    /// 幂等：同 `requestId` 重放不建第二份。同一个 `requestId` 指向另一个库 = 409。
    pub fn create(
        &mut self,
        id: Option<&str>,
        display_name: &str,
        request_id: &str,
        at: i64,
    ) -> Result<CreateOutcome, DatabasesError> {
        let display_name = manifest::validate_display_name(display_name)?;
        let request_id = manifest::validate_request_id(request_id)?;
        let requested = match id {
            Some(raw) => Some(manifest::validate_db_id(raw)?),
            None => None,
        };

        if let Some(existing) = self
            .manifest
            .databases
            .iter()
            .find(|entry| entry.request_id.as_deref() == Some(request_id.as_str()))
        {
            let same_target = requested
                .as_deref()
                .map_or(true, |wanted| existing.id.eq_ignore_ascii_case(wanted));
            if same_target {
                return Ok(CreateOutcome {
                    entry: existing.clone(),
                    replay: true,
                });
            }
            return Err(DatabasesError::RequestIdConflict(format!(
                "{request_id:?} 已经用于库 {:?}",
                existing.id
            )));
        }

        let id = match requested {
            Some(id) => id,
            None => self.mint_id(),
        };
        if self
            .manifest
            .databases
            .iter()
            .any(|entry| entry.id.eq_ignore_ascii_case(&id))
        {
            return Err(DatabasesError::AlreadyExists(id));
        }
        let dir = database_dir(&self.root, &id);
        if dir.exists() {
            return Err(DatabasesError::AlreadyExists(format!(
                "{id}（磁盘目录已在，但清单里没有；先重启让对账领养）"
            )));
        }
        fs::create_dir_all(&dir)?;

        let entry = DatabaseEntry {
            id,
            display_name,
            created_at: at,
            version: 0,
            request_id: Some(request_id),
        };
        self.manifest.databases.push(entry.clone());
        if let Err(error) = self.persist() {
            self.manifest
                .databases
                .retain(|candidate| candidate.id != entry.id);
            return Err(error);
        }
        Ok(CreateOutcome {
            entry,
            replay: false,
        })
    }

    /// `PATCH /v1/databases/:db`：改显示名 / 物理改名（`new_id`）。
    ///
    /// 幂等与并发口径跟 pin 一样：先看 `requestId`（同 id 重放原样返回），再看 `version`
    /// （不符 = 409）。物理改名要先确认库不忙，再走 intent → rename → 清单 → reopen。
    pub fn patch(
        &mut self,
        id: &str,
        display_name: Option<&str>,
        new_id: Option<&str>,
        version: i64,
        request_id: &str,
        usage: DatabaseUsage,
        at: i64,
    ) -> Result<PatchOutcome, DatabasesError> {
        let request_id = manifest::validate_request_id(request_id)?;
        let display_name = match display_name {
            Some(raw) => Some(manifest::validate_display_name(raw)?),
            None => None,
        };
        let index = self.index_of(id)?;
        let current = self.manifest.databases[index].clone();

        if current.request_id.as_deref() == Some(request_id.as_str()) {
            return Ok(PatchOutcome {
                entry: current,
                renamed: false,
                replay: true,
            });
        }
        if current.version != version {
            return Err(DatabasesError::VersionMismatch {
                expected: current.version,
                found: version,
            });
        }
        if display_name.is_none() && new_id.is_none() {
            return Err(DatabasesError::InvalidDisplayName(
                "PATCH 至少要带 displayName 或 id".to_string(),
            ));
        }

        let mut updated = current.clone();
        let mut renamed = false;
        if let Some(raw) = new_id {
            let target = manifest::validate_db_id(raw)?;
            if !target.eq_ignore_ascii_case(&current.id) {
                if usage.is_busy() {
                    return Err(DatabasesError::Busy(format!(
                        "库 {} 还有活会话 {} / 活任务 {}，现在不能改名",
                        current.id, usage.live_sessions, usage.live_tasks
                    )));
                }
                if self
                    .manifest
                    .databases
                    .iter()
                    .any(|entry| entry.id.eq_ignore_ascii_case(&target))
                {
                    return Err(DatabasesError::AlreadyExists(target));
                }
                let old_dir = database_dir(&self.root, &current.id);
                let new_dir = database_dir(&self.root, &target);
                if !old_dir.is_dir() {
                    return Err(DatabasesError::NotFound(format!(
                        "{}（目录不在磁盘上）",
                        current.id
                    )));
                }
                if new_dir.exists() {
                    return Err(DatabasesError::AlreadyExists(format!(
                        "{target}（磁盘目录已在，但清单里没有；先重启让对账领养）"
                    )));
                }
                let intent = RenameIntent {
                    from: current.id.clone(),
                    to: target.clone(),
                    request_id: request_id.clone(),
                    at,
                };
                manifest::write_intent(&self.root, &intent)?;
                if let Err(error) = fs::rename(&old_dir, &new_dir) {
                    let _ = manifest::clear_intent(&self.root);
                    return Err(error.into());
                }
                updated.id = target;
                renamed = true;
            }
        }
        if let Some(name) = display_name {
            updated.display_name = name;
        }
        updated.version = current.version.saturating_add(1);
        updated.request_id = Some(request_id);

        let before = self.manifest.databases[index].clone();
        self.manifest.databases[index] = updated.clone();
        if let Err(error) = self.persist() {
            self.manifest.databases[index] = before;
            if renamed {
                // 清单没落盘：把目录也搬回去，别留下「清单 old / 目录 new」的半截。
                let new_dir = database_dir(&self.root, &updated.id);
                let old_dir = database_dir(&self.root, &current.id);
                if fs::rename(&new_dir, &old_dir).is_ok() {
                    let _ = manifest::clear_intent(&self.root);
                }
                // 搬不回去就留着 intent：下次启动的幂等对账会补完。
            }
            return Err(error);
        }
        if renamed {
            // intent 删不掉不影响正确性（下次启动看到清单已指向 to 就只清 intent）。
            let _ = manifest::clear_intent(&self.root);
        }
        Ok(PatchOutcome {
            entry: updated,
            renamed,
            replay: false,
        })
    }

    /// `DELETE /v1/databases/:db`：删库（目录整体下线，不先归档 —— 见 decisions）。
    ///
    /// 活会话 / 活任务一律 409（`force` 也不放行）；非空库要 `force`。
    /// 顺序是**先删目录、后改清单**，崩溃窗口按「清单有、目录没有」摘除。
    pub fn remove(
        &mut self,
        id: &str,
        usage: DatabaseUsage,
        force: bool,
    ) -> Result<RemoveOutcome, DatabasesError> {
        let id = manifest::validate_db_id(id)?;
        let index = self.index_of(&id)?;
        if usage.is_busy() {
            return Err(DatabasesError::Busy(format!(
                "库 {id} 还有活会话 {} / 活任务 {}，现在不能删",
                usage.live_sessions, usage.live_tasks
            )));
        }
        if !usage.is_empty() && !force {
            return Err(DatabasesError::NotEmpty {
                id: id.clone(),
                sessions: usage.sessions,
                tasks: usage.tasks,
            });
        }
        let dir = database_dir(&self.root, &id);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        self.manifest.databases.remove(index);
        self.persist()?;
        Ok(RemoveOutcome { id, deleted: true })
    }

    // ── 内部 ──────────────────────────────────────────────────────────────

    fn index_of(&self, id: &str) -> Result<usize, DatabasesError> {
        self.manifest
            .databases
            .iter()
            .position(|entry| entry.id.eq_ignore_ascii_case(id.trim()))
            .ok_or_else(|| DatabasesError::NotFound(id.trim().to_string()))
    }

    fn mint_id(&self) -> String {
        let mut n: u64 = 1;
        loop {
            let candidate = format!("db-{n}");
            let used = self
                .manifest
                .databases
                .iter()
                .any(|entry| entry.id.eq_ignore_ascii_case(&candidate));
            if !used && !database_dir(&self.root, &candidate).exists() {
                return candidate;
            }
            n += 1;
        }
    }

    fn persist(&mut self) -> Result<(), DatabasesError> {
        manifest::write_manifest(&self.root, &self.manifest)
    }

    fn bootstrap(&mut self) -> Result<(), DatabasesError> {
        fs::create_dir_all(databases_root(&self.root))?;
        fs::create_dir_all(intents_root(&self.root))?;
        manifest::purge_temps(&self.root)?;
        let intent = manifest::read_intent(&self.root)?;
        self.manifest = manifest::read_manifest(&self.root)?;

        let mut dirty = false;
        if self.adopt_legacy()? {
            dirty = true;
        }
        if let Some(intent) = intent {
            if self.apply_intent(&intent)? {
                dirty = true;
            }
            manifest::clear_intent(&self.root)?;
        }
        if self.reconcile()? {
            dirty = true;
        }
        if dirty || !manifest_path(&self.root).exists() {
            self.persist()?;
        }
        Ok(())
    }

    /// 旧单库领养：`<root>/nous.db`（连同跟着它的每库件）搬进 `databases/default/`。
    /// 只搬不改格式；归档的新路径策略归 #179。
    ///
    /// **侧车文件（`-wal` / `-shm` / `-journal`）跟主库一起搬**：WAL 里有已提交但未
    /// checkpoint 的事务，漏掉一个就是丢数据。顺序是主库在前、它的侧车在后；任意一步
    /// 被 kill -9，下次启动都还能从「根上剩的那个文件」接着搬（侧车只在主库源/目标
    /// 至少一边在时才搬，孤立的侧车不造库）。
    fn adopt_legacy(&mut self) -> Result<bool, DatabasesError> {
        let has_legacy = LEGACY_FILES
            .iter()
            .any(|name| self.root.join(name).exists());
        if !has_legacy {
            return Ok(false);
        }
        let default_dir = database_dir(&self.root, "default");
        fs::create_dir_all(&default_dir)?;
        let mut moved = false;
        for name in LEGACY_FILES {
            let from = self.root.join(name);
            if !from.exists() {
                continue;
            }
            if let Some(base) = manifest::sidecar_base(name) {
                let base_here = self.root.join(base).exists();
                let base_there = default_dir.join(base).exists();
                if !base_here && !base_there {
                    continue;
                }
            }
            let to = default_dir.join(name);
            if to.exists() {
                continue;
            }
            fs::rename(&from, &to)?;
            moved = true;
        }
        let mut dirty = false;
        if !self
            .manifest
            .databases
            .iter()
            .any(|entry| entry.id.eq_ignore_ascii_case("default"))
        {
            self.manifest.databases.push(DatabaseEntry {
                id: "default".to_string(),
                display_name: "default".to_string(),
                created_at: manifest::now_ms(),
                version: 0,
                request_id: None,
            });
            dirty = true;
        }
        if moved {
            self.repairs
                .push("领养旧单库：数据根上的 nous.db 一族 → databases/default/".to_string());
        }
        Ok(dirty)
    }

    /// 补完一次被中断的物理改名。返回「清单是否变了」。
    fn apply_intent(&mut self, intent: &RenameIntent) -> Result<bool, DatabasesError> {
        let old_dir = database_dir(&self.root, &intent.from);
        let new_dir = database_dir(&self.root, &intent.to);
        let old_exists = old_dir.is_dir();
        let new_exists = new_dir.is_dir();

        if old_exists && new_exists {
            self.repairs.push(format!(
                "改名 intent 两端目录都在（{} / {}）：两边各自成库，不合并",
                intent.from, intent.to
            ));
            return Ok(false);
        }
        if !new_exists {
            // rename 没发生（或在它之前崩了）：清单保持原样。
            return Ok(false);
        }
        let Some(index) = self
            .manifest
            .databases
            .iter()
            .position(|entry| entry.id == intent.from)
        else {
            // 清单已经指到 to（或这行本来就没有）。
            return Ok(false);
        };
        let mut entry = self.manifest.databases.remove(index);
        if self
            .manifest
            .databases
            .iter()
            .any(|candidate| candidate.id == intent.to)
        {
            return Ok(true);
        }
        entry.id = intent.to.clone();
        entry.version = entry.version.saturating_add(1);
        entry.request_id = Some(intent.request_id.clone());
        self.manifest.databases.push(entry);
        self.repairs.push(format!(
            "补完改名：{} → {}（intent 在，目录已 rename）",
            intent.from, intent.to
        ));
        Ok(true)
    }

    /// 清单 ↔ 磁盘目录对账。返回「清单是否变了」。
    fn reconcile(&mut self) -> Result<bool, DatabasesError> {
        let on_disk = self.disk_ids()?;
        let mut dirty = false;

        let before = self.manifest.databases.len();
        self.manifest
            .databases
            .retain(|entry| on_disk.iter().any(|id| id.eq_ignore_ascii_case(&entry.id)));
        if self.manifest.databases.len() != before {
            self.repairs.push(format!(
                "清单有、目录没有：摘除 {} 份幽灵库",
                before - self.manifest.databases.len()
            ));
            dirty = true;
        }

        for id in &on_disk {
            if self
                .manifest
                .databases
                .iter()
                .any(|entry| entry.id.eq_ignore_ascii_case(id))
            {
                continue;
            }
            self.repairs.push(format!(
                "目录有、清单没有：领养 {id}/（displayName = {id}）"
            ));
            self.manifest.databases.push(DatabaseEntry {
                id: id.clone(),
                display_name: id.clone(),
                created_at: manifest::now_ms(),
                version: 0,
                request_id: None,
            });
            dirty = true;
        }

        if self.manifest.databases.is_empty() {
            self.repairs.push("空清单：建默认库 default".to_string());
            fs::create_dir_all(database_dir(&self.root, "default"))?;
            self.manifest.databases.push(DatabaseEntry {
                id: "default".to_string(),
                display_name: "default".to_string(),
                created_at: manifest::now_ms(),
                version: 0,
                request_id: None,
            });
            dirty = true;
        }

        self.manifest.databases.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(dirty)
    }

    /// `databases/` 下合法的库目录（跳过清单 / intents / 临时目录 / 非法名）。
    fn disk_ids(&self) -> Result<Vec<String>, DatabasesError> {
        let root = databases_root(&self.root);
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name == "intents" || name.starts_with('.') {
                continue;
            }
            if let Ok(id) = manifest::validate_db_id(name) {
                ids.push(id);
            }
        }
        ids.sort();
        Ok(ids)
    }
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

/// 列库行（`GET /v1/databases` 的 `databases[]`）。路由与测试共用同一份形状。
pub fn row_value(entry: &DatabaseEntry, usage: &DatabaseUsage, size: u64) -> serde_json::Value {
    json!({
        "id": entry.id,
        "displayName": entry.display_name,
        "createdAt": entry.created_at,
        "version": entry.version,
        "sessions": usage.sessions,
        "tasks": usage.tasks,
        "liveSessions": usage.live_sessions,
        "liveTasks": usage.live_tasks,
        "busy": usage.is_busy(),
        "size": size,
    })
}

/// `intents/` 的目录（测试要模拟「改名半截」时把 intent 放在这里）。
pub fn intent_dir(root: &Path) -> PathBuf {
    intents_root(root)
}

/// intent 文件路径（给测试 / 运维只读检查）。
pub fn intent_file(root: &Path) -> PathBuf {
    intent_path(root)
}
