//! #176：每库运行时束（`DatabaseRuntime`）+ 多库启动装配的构件。
//!
//! 一个物理库运行起来需要的一切收拢在这里：`Storage` + `Session`（单 owner，open 一次）+
//! `Hub`（SSE 按库）+ 读投影 / 写命令 + 本库 `nous-plugins.db`（`TriggerRuntime`）+
//! `resources/` + 凭证路径 + stats 两条路径 + 本库 `AssembledRuntime`（driver 绑本库 Session）+
//! `host::spawn` 句柄。
//!
//! ## 放在 `nous-server` 而不是 `data-databases`
//!
//! 束里全是**宿主装配物**：`Session` / `Hub` / `TriggerRuntime` / `AssembledRuntime` /
//! `ResourceStore`。放进 `data-databases` 会让那个插件反依赖 trigger / sessions / server，
//! 与「插件不认识 server」的边界打架。库清单 / 生命周期仍在 `data-databases`（`Databases`），
//! 这里只消费它的清单 + `StorageProvider`。见 `docs/decisions.md` 2026-12 #176。
//!
//! ## 装配两阶段
//!
//! 1. [`open_core`]：开 `Storage`→`Session`→命令/投影/Hub/资源，接观察者，扫孤儿。这一步
//!    只依赖本库，可先把所有库的 Session 都开出来。
//! 2. 全局件（扩展运行时）用第一阶段的各库 Session 装配一次；再 [`DatabaseRuntime::finish`]
//!    逐库建 `AssembledRuntime`（driver 绑本库 Session）+ 触发器 + 接管断点 + 宿主循环。
//!
//! 拆两阶段是被「扩展运行时全局一份，但 audit 要按库选提交线」逼出来的：扩展的 sink 工厂
//! 要拿到**所有**库的 Session 才能按库路由（见 `crates/Nous/Sessions/src/ext_store.rs`）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use data_databases::{DatabaseEntry, LocalStorageProvider, StorageProvider};
use nous_sessions::commands::{CommandSource, DurableCommands};
use nous_sessions::hub::Hub;
use nous_sessions::observer::SessionObserver;
use nous_sessions::resources::ResourceStore;
use nous_sessions::source::{ImportedSource, SessionSource};
use pi_durable::harness::clock::Clock;
use pi_durable::session::commands::{ScanOutcome, TakeoverLimits};
use pi_durable::session::{ObserverRegistry, Session};
use pi_durable::Storage;

use crate::runtime::AssembledRuntime;

/// 一份库的路径集合（`<data root>/databases/<id>/` 下）。
#[derive(Debug, Clone)]
pub struct DatabasePaths {
    pub dir: PathBuf,
    pub durable: PathBuf,
    pub plugins_db: PathBuf,
    pub resources: PathBuf,
    pub archives: PathBuf,
    pub credentials: PathBuf,
}

impl DatabasePaths {
    /// 从数据根 + 库 id 推一份路径。`id` 由清单校验过（`validate_db_id`），不在这里再判。
    pub fn for_id(data_root: &Path, id: &str) -> Self {
        let dir = data_root.join("databases").join(id);
        Self {
            durable: dir.join("nous.db"),
            plugins_db: dir.join("nous-plugins.db"),
            resources: dir.join("resources"),
            archives: dir.join("archives"),
            credentials: dir.join("credentials.json"),
            dir,
        }
    }
}

/// 第一阶段产物：只有本库自身、不依赖全局扩展运行时。
pub struct DatabaseCore {
    pub paths: DatabasePaths,
    pub session: Arc<Session>,
    pub commands: Arc<dyn CommandSource>,
    pub source: Arc<dyn SessionSource>,
    pub hub: Arc<Hub>,
    pub resources: Arc<ResourceStore>,
    pub orphan_scan: ScanOutcome,
}

/// 一个库运行起来的一切（#176 的 `DatabaseRuntime` 束）。
pub struct DatabaseRuntime {
    pub id: String,
    pub paths: DatabasePaths,
    pub session: Arc<Session>,
    pub source: Arc<dyn SessionSource>,
    pub commands: Arc<dyn CommandSource>,
    pub hub: Arc<Hub>,
    pub resources: Arc<ResourceStore>,
    /// 本库的组装根：`driver` 绑**本库** `Session`（轮次写回本库）。
    pub runtime: Arc<AssembledRuntime>,
    pub triggers: Arc<trigger_core::TriggerRuntime>,
    pub stats: data_data_manager::routes::Paths,
    /// 本库宿主循环（Scheduler / Harness）句柄；循环任务自己持 `Arc` 活到进程结束，
    /// 这里只是留个把手（诊断 / 未来关闭用）。
    pub host: Mutex<Option<Arc<crate::host::HostHandle>>>,
}

/// 打开一份库失败：区分「不想起」（schema 比代码新）、上游 v2 副本、其它。
#[derive(Debug)]
pub enum DatabaseOpenError {
    /// 库 schema 比本代码新 → 拒绝启动（78，`refuse: schema-too-new`）。
    SchemaTooNew(String),
    /// 上游 v2 库（认门列缺失、版本 2）：给出可操作报错。
    UpstreamV2,
    /// 其它打开失败。
    Other(String),
}

impl From<String> for DatabaseOpenError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl std::fmt::Display for DatabaseOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaTooNew(message) => write!(f, "库 schema 比代码新：{message}"),
            Self::UpstreamV2 => write!(f, "上游 v2 库（写入端拒绝，见 docs/storage.md §12.3）"),
            Self::Other(message) => write!(f, "{message}"),
        }
    }
}

/// 组装根工厂：`(本库 Session, 库 id) → AssembledRuntime`。
///
/// 生产是 [`crate::runtime::assemble_for_database`]（driver 绑本库 Session）；判据缝注入
/// faux provider（`tests/multidb_open_on_create.rs`），不为测路由去解析真凭证。
pub type RuntimeFactory =
    Arc<dyn Fn(Arc<Session>, &str) -> Result<AssembledRuntime, String> + Send + Sync>;

/// #180：**运行期开库**（建库即开即用 / 改名后的新 id）。
///
/// 主启动走两阶段装配（先开所有 `Storage`，再建全局扩展运行时）；运行期只有**一个**库要开，
/// 所以这里直接「开核心 → finish」一趟做完。`Storage` 单 owner 的语义不变：`AppState`
/// 在把新库插进库表前先查表（已开 = 什么都不做）。
pub struct DatabaseOpener {
    provider: LocalStorageProvider,
    data_root: PathBuf,
    clock: Arc<dyn Clock>,
    takeover: TakeoverLimits,
    faux: bool,
    factory: RuntimeFactory,
}

impl DatabaseOpener {
    pub fn new(
        provider: LocalStorageProvider,
        data_root: impl Into<PathBuf>,
        clock: Arc<dyn Clock>,
        takeover: TakeoverLimits,
        faux: bool,
        factory: RuntimeFactory,
    ) -> Arc<Self> {
        Arc::new(Self {
            provider,
            data_root: data_root.into(),
            clock,
            takeover,
            faux,
            factory,
        })
    }

    /// 开一份库（`nous.db` + `nous-plugins.db` + `resources/` + 本库宿主循环）。
    pub async fn open(&self, id: &str) -> Result<Arc<DatabaseRuntime>, DatabaseOpenError> {
        let entry = DatabaseEntry {
            id: id.to_string(),
            display_name: id.to_string(),
            created_at: 0,
            version: 0,
            request_id: None,
        };
        let now_ms = self.clock.now_ms();
        let core = open_core(
            &self.provider,
            &entry,
            &self.data_root,
            now_ms,
            self.takeover,
        )
        .await?;
        core.finish(
            id.to_string(),
            self.faux,
            self.clock.clone(),
            now_ms,
            &self.factory,
        )
        .await
        .map_err(DatabaseOpenError::Other)
    }
}

/// 装配层判重：两个库 id 指向**同一物理目录** → 拒绝（上游 #11497 的重号死法）。
///
/// 比的是规范化后的目录（符号链接 / 相对路径都归一）。目录不存在时退回落原路径 ——
/// 两支同样的相对路径也照样判出来；「目录不在」不是这里的错（对账会把幽灵库摘除）。
pub fn reject_duplicate_directories<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    data_root: &Path,
) -> Result<(), String> {
    let mut seen: std::collections::BTreeMap<PathBuf, String> = std::collections::BTreeMap::new();
    for id in ids {
        let dir = DatabasePaths::for_id(data_root, id).dir;
        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
        if let Some(first) = seen.insert(canonical.clone(), id.to_string()) {
            return Err(format!(
                "两个库指向同一物理目录：{}（{} 与 {}；同一文件不许被 open 两次）",
                canonical.display(),
                first,
                id
            ));
        }
    }
    Ok(())
}

/// 第一阶段：开一个库的 `Storage`/`Session`/命令/投影/Hub/资源，接观察者，扫孤儿。
///
/// **单 owner**：同一份物理文件只能有一个 `Storage::open`（装配层的重号哨兵见 `main`）。
pub async fn open_core(
    provider: &LocalStorageProvider,
    entry: &DatabaseEntry,
    data_root: &Path,
    now_ms: u64,
    takeover: TakeoverLimits,
) -> Result<DatabaseCore, DatabaseOpenError> {
    let paths = DatabasePaths::for_id(data_root, &entry.id);
    // #180：本库归档复印的半截临时件（`archives/gen-*.db.tmp`）在**本库装配点**清掉。
    // kill -9 落在「临时文件写好、rename 之前」留下的就是它；它不会被 `list()` 看见，
    // 但会是下次同日归档开始前的一块脏底。放在拿到本库写者之前：此刻不会有别的写者。
    pi_durable::storage::archive::purge_temps(&paths.durable);
    let storage = match provider.open(&entry.id) {
        Ok(storage) => storage,
        Err(data_databases::DatabasesError::SchemaTooNew(message)) => {
            return Err(DatabaseOpenError::SchemaTooNew(message));
        }
        Err(error) => {
            if is_upstream_v2(&paths.durable) {
                return Err(DatabaseOpenError::UpstreamV2);
            }
            return Err(DatabaseOpenError::Other(format!(
                "open database {}: {error}",
                entry.id
            )));
        }
    };
    // 写者与观察者必须共用同一张 `ObserverRegistry`：`Session::open` 会另造一张，
    // 于是 `commands.attach(...)` 挂到空名单，提交永远播不出来（#51 的坑）。
    let registry = ObserverRegistry::new();
    let session = Arc::new(Session::with_observers(storage, registry.clone()));
    let durable_commands = DurableCommands::with_session(session.clone(), registry);
    let source: Arc<dyn SessionSource> = ImportedSource::open(&paths.durable)
        .map_err(|error| format!("open database source {}: {error}", entry.id))?;
    let hub = Hub::new();
    let resources = Arc::new(
        ResourceStore::open(paths.resources.clone())
            .map_err(|error| format!("open database resources {}: {error}", entry.id))?,
    );
    // 观察者必须在接任何请求之前挂上（`commands.attach` 的契约）。
    durable_commands.attach(SessionObserver::new(hub.clone(), source.clone()));
    let commands: Arc<dyn CommandSource> = durable_commands;
    // #113：扫描整机崩留下的孤儿（每库自己的 Session）。
    let orphan_scan = commands
        .reclaim_orphans(now_ms, takeover)
        .await
        .map_err(|error| format!("reclaim orphans {}: {error}", entry.id))?;
    Ok(DatabaseCore {
        paths,
        session,
        commands,
        source,
        hub,
        resources,
        orphan_scan,
    })
}

impl DatabaseCore {
    /// 第二阶段：本库组装根（driver 绑本库 Session）+ 触发器 + 接管断点 + 宿主循环。
    ///
    /// `ext` 是**全局一份**的扩展运行时（已用所有库的 Session 建好按库路由的审计 sink）；
    /// 这里只 clone 它的 `Arc`。`faux` 决定触发器是否拿到一条自动 driver。
    pub async fn finish(
        self,
        id: String,
        faux: bool,
        clock: Arc<dyn Clock>,
        now_ms: u64,
        factory: &RuntimeFactory,
    ) -> Result<Arc<DatabaseRuntime>, String> {
        let DatabaseCore {
            paths,
            session,
            commands,
            source,
            hub,
            resources,
            orphan_scan,
        } = self;

        // 组装根：driver 绑本库 Session（`assemble_for_database` 把库 id 带进 driver，
        // 扩展工具调用据此把 audit 写回本库）。工厂由装配根给（生产 = `assemble_for_database`，
        // 判据 = faux provider），这样「运行期开库」与启动全开走同一段。
        let assembled = factory(session.clone(), &id)
            .map_err(|error| format!("assemble runtime {id}: {error}"))?;
        let assembled = Arc::new(assembled);

        // #57：本库 `nous-plugins.db` → 触发器。模板读取走本库 durable 的只读连接。
        let trigger_store = nous_store::Store::open(&paths.plugins_db)
            .map_err(|error| format!("open {}: {error}", paths.plugins_db.display()))?;
        let lookup = template_lookup(&paths.durable)?;
        let trigger_driver = if faux {
            Some(assembled.driver.clone())
        } else {
            None
        };
        let trigger_runtime = trigger_core::TriggerRuntime::new(
            trigger_store,
            session.clone(),
            lookup,
            trigger_driver,
            None,
            paths.durable.clone(),
        )
        .map_err(|error| format!("trigger runtime {id}: {error}"))?;

        // #113：把上一辈子断在半轮的生成接着写完（本库自己的 plans/session/driver）。
        let resumed = crate::resume::resume_orphans_for(
            session.clone(),
            assembled.driver.clone(),
            commands.clone(),
            source.clone(),
            &assembled.models,
            assembled.provider_kind,
            orphan_scan.takeover,
            now_ms,
            &id,
        )
        .await;
        if resumed > 0 {
            eprintln!("nous-server: 库 {id} 已接管 {resumed} 条断点（起轮提交已落库）");
        }

        // 宿主循环（Scheduler::open + Harness 唤醒），每库一条（Scheduler 绑本库 Session）。
        let host = crate::host::spawn(
            session.clone(),
            assembled.driver.clone(),
            commands.clone(),
            clock,
            id.clone(),
        )
        .await;

        let host_handle = match host {
            Ok(handle) => Some(handle),
            Err(error) => {
                return Err(format!("host loop {id}: {error}"));
            }
        };

        Ok(Arc::new(DatabaseRuntime {
            id: id.clone(),
            stats: data_data_manager::routes::Paths {
                durable: paths.durable.clone(),
                plugins: paths.plugins_db.clone(),
            },
            paths,
            session,
            source,
            commands,
            hub,
            resources,
            runtime: assembled,
            triggers: Arc::new(trigger_runtime),
            host: Mutex::new(host_handle),
        }))
    }
}

/// 触发器模板读取口：本库 durable 的只读连接（与 `main` 原先那份同一形状）。
fn template_lookup(
    durable: &Path,
) -> Result<trigger_core::TemplateLookup, String> {
    let readonly = Arc::new(Mutex::new(
        Storage::open_read_only(durable)
            .map_err(|error| format!("open read-only {}: {error}", durable.display()))?,
    ));
    let lookup: trigger_core::TemplateLookup = Arc::new(move |name: &str| {
        let readonly = readonly.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let address = serde_json::json!({
            "kind": "presets.Session-Template",
            "scope": { "kind": "session" },
            "key": name,
        });
        let Ok(Some(record)) = readonly.find_document(&address, pi_durable::DocumentPoint::Current)
        else {
            return None;
        };
        let id = record.get("id").and_then(serde_json::Value::as_i64)?;
        readonly
            .materialize(id, pi_durable::DocumentPoint::Current)
            .ok()
            .flatten()
            .and_then(|doc| {
                doc.value
                    .get("body")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
    });
    Ok(lookup)
}

impl DatabaseRuntime {
    /// 宿主报给清单层的真实用量（`GET /v1/databases` 的 `sessions` / `tasks` / `live*`）。
    ///
    /// 全从本库现读：会话数 / 忙会话来自读投影，任务数 / 活任务来自 durable 的 `tasks` 表
    /// （`tasks` = 总行数，`live` = 非 terminal 且非 sleeping，与 `--active-tasks` 同口径）。
    pub fn usage(&self) -> data_databases::DatabaseUsage {
        let sessions = self.source.sessions().unwrap_or_default();
        let live_sessions = sessions
            .iter()
            .filter(|item| item.busy.is_some())
            .count() as u64;
        let sessions = sessions.len() as u64;
        let (tasks, live_tasks) = count_tasks(&self.paths.durable);
        data_databases::DatabaseUsage {
            sessions,
            tasks,
            live_sessions,
            live_tasks,
        }
    }
}

/// 只读地看一眼：这是不是一份上游 v2 库（没有认门列、版本 2）。用来给出可操作报错。
fn is_upstream_v2(durable: &Path) -> bool {
    let Ok(store) = pi_durable::storage::SqliteStore::open_read_only(durable) else {
        return false;
    };
    matches!(store.writer(), Ok(None)) && store.schema_version().ok() == Some(2)
}

/// durable 的 `tasks` 表：总行数 + 活任务数（非 terminal、非 sleeping）。
fn count_tasks(durable: &Path) -> (u64, u64) {
    if !durable.exists() {
        return (0, 0);
    }
    let Ok(db) = pi_durable::LocalDatabase::open_read_only(durable) else {
        return (0, 0);
    };
    use pi_durable::SqliteExecutor;
    let total = db
        .get("SELECT count(*) AS n FROM tasks", &[])
        .ok()
        .flatten()
        .and_then(|row| row.get("n").and_then(pi_durable::SqliteValue::as_i64))
        .unwrap_or(0);
    let live = db
        .get(
            "SELECT count(*) AS n FROM tasks \
             WHERE status IN ('pending', 'running', 'waiting', 'completing')",
            &[],
        )
        .ok()
        .flatten()
        .and_then(|row| row.get("n").and_then(pi_durable::SqliteValue::as_i64))
        .unwrap_or(0);
    (total.max(0) as u64, live.max(0) as u64)
}
