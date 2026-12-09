//! `nous-server`：把 `/v1/*` 接到一个真监听端口上。
//!
//! 两个环境变量，别的都走默认：
//!
//! | 变量 | 默认 | 说明 |
//! |---|---|---|
//! | `NOUS_LISTEN` | `127.0.0.1:4789` | 监听地址。端口给 0 时由内核选，实际地址打到 stdout |
//! | `NOUS_DB` | `./nous.db` | 库路径（**本库自己写的 v1 库**） |
//! | `NOUS_START_DIRS` | 进程 cwd | `GET /v1/fs/dirs` 的默认起点（冒号分隔，取第一条） |
//! | `NOUS_EXTEND` | `/opt/Nous-extend` | 扩展源码根（#63）；产物在根下 `artifacts/` |
//! | `NOUS_ADOPT_LEGACY` | 不设 | `1` = 把一份**上游 v2 副本**领养成本库可写库（见下） |
//!
//! ## 启动行是给脚本抓的
//!
//! 绑定成功后 stdout **只打一行** `listening on <addr>`，然后 flush —— 端口写 0 时脚本要
//! 靠这一行知道真实端口。其余日志走 stderr。
//!
//! ## 为什么需要 `NOUS_ADOPT_LEGACY`
//!
//! 上游 v2 库在写模式下是**明确拒绝**的（`docs/storage.md` §12.3）：两边的版本号不可比，
//! 认门靠 `durable_schema.writer`。所以拿 `fixtures/agent.sqlite` 的副本起服务，默认会
//! 报错并提示这个开关。它只做两件事：补 `writer` 列（值 `nous`）、版本号记成本库当前版本（2）—— 表结构
//! 已逐字相同，不动任何行。**只对副本用**：跑完那份文件在本库眼里就是 v1。

use std::io::Write;
use std::sync::Arc;
use std::process::ExitCode;

use axum::Router;
use pi_durable::storage::{adopt_legacy_copy, SqliteStore};
use pi_durable::StorageError;
use nous_server::{auth, refusal, router, AppState, DurableCommands, SessionObserver};
use nous_server::refusal::{decide_refusal, EXIT_ERROR, EXIT_REFUSED};
#[allow(unused_imports)]
use refusal::REFUSAL_REASONS;

use std::path::Path;

const DEFAULT_ADDR: &str = "127.0.0.1:4789";
const DEFAULT_DB: &str = "./nous.db";

/// epoch 毫秒（fire 与观测的时钟入口；store 层零时钟，时间都由这里传入）。
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// 启动门槛的统一出口：一行 `refuse: <slug>` 到 stderr，退出码走理由表。
/// 触发器名册根：`NOUS_TRIGGER` 优先，默认 `/opt/Nous-Trigger`（与旧 TS 版一致）。
///
/// 搬家前这条在 `server::combos::triggers_root`；`combos` 整份搬进插件之后，
/// 装配点还在这里（生产只在 `main` 解析一次，插件不读环境）。
fn triggers_root() -> std::path::PathBuf {
    std::env::var_os("NOUS_TRIGGER")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/opt/Nous-Trigger"))
}


/// #50 的 token 门槛、#51 的 faux 门槛、D12 的 cwd 门槛共用这一个函数。
fn refuse_startup(code: &str, detail: Option<&str>) -> ! {
    match decide_refusal(code) {
        Some(reason) => {
            eprintln!("{}", reason.line());
            if let Some(detail) = detail {
                eprintln!("nous-server: {detail}");
            }
            std::process::exit(reason.exit as i32);
        }
        None => {
            eprintln!("nous-server: unknown refusal code: {code}");
            std::process::exit(EXIT_ERROR as i32);
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(RunError::Refused(code, detail)) => {
            refuse_startup(&code, Some(&detail))
        }
        Err(RunError::Failed(error)) => {
            eprintln!("nous-server: {error}");
            ExitCode::from(EXIT_ERROR)
        }
    }
}

/// 运行错误分两类：拒绝启动（78，理由表）与一般失败（2）。
enum RunError {
    Refused(&'static str, String),
    Failed(Box<dyn std::error::Error>),
}

impl From<Box<dyn std::error::Error>> for RunError {
    fn from(error: Box<dyn std::error::Error>) -> Self {
        Self::Failed(error)
    }
}

/// 会话层的错误在启动期只是「一般失败」：没有 HTTP 回包可发，理由表也还没到那一步。
impl From<nous_sessions::SessionError> for RunError {
    fn from(error: nous_sessions::SessionError) -> Self {
        Self::Failed(error.to_string().into())
    }
}

impl From<String> for RunError {
    fn from(message: String) -> Self {
        Self::Failed(message.into())
    }
}

impl From<&str> for RunError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_string().into())
    }
}

impl From<std::io::Error> for RunError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(Box::new(error))
    }
}

/// 插件把端点共用函数（触发器观测读口）搬出去之后，CLI 侧拿到的是
/// `HttpRefusal`：语义拒绝 + 状态码。`Display` 打的就是回包里那句人话。
impl From<nous_routes::HttpRefusal> for RunError {
    fn from(error: nous_routes::HttpRefusal) -> Self {
        Self::Failed(Box::new(error))
    }
}

impl From<std::net::AddrParseError> for RunError {
    fn from(error: std::net::AddrParseError) -> Self {
        Self::Failed(Box::new(error))
    }
}

macro_rules! run_error_from {
    ($($ty:ty),* $(,)?) => {
        $(impl From<$ty> for RunError {
            fn from(error: $ty) -> Self {
                Self::Failed(Box::new(error))
            }
        })*
    };
}

run_error_from!(
    axum::Error,
    nous_server::ServerError,
);

impl From<pi_durable::StorageError> for RunError {
    fn from(error: pi_durable::StorageError) -> Self {
        if error.is_schema_too_new() {
            return Self::Refused(
                "schema-too-new",
                format!("database schema is newer than this binary: {error}"),
            );
        }
        Self::Failed(error.into())
    }
}

// verify.sh 2b 读 EXIT_REFUSED；保证常量与本文件同一处定义。
const _: u8 = EXIT_REFUSED;

async fn run() -> Result<(), RunError> {
    // D13 运维动作：手写 args 分发，不引 clap。动作本身不启服务、不进 Session。
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("{}", nous_server::version::version_line());
            return Ok(());
        }
        Some("--print-token") => {
            // `--print-token`：只打印 token 本身，不启服务、不碰库。
            let Some((token, _)) = auth::load_or_generate(&auth::token_path(), true)? else {
                return Err("generate=true 必有 token".into());
            };
            println!("{token}");
            return Ok(());
        }
        Some("--backup") => {
            let path = args.get(1).ok_or("--backup 需要 <path>")?;
            let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
            pi_durable::ops::backup(&db, std::path::Path::new(path))?;
            return Ok(());
        }
        Some("--check") => {
            let path = args.get(1).ok_or("--check 需要 <path>")?;
            match pi_durable::ops::check(std::path::Path::new(path)) {
                Ok(schema) => {
                    println!("quick_check=ok");
                    println!("schema={schema}");
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("nous-server: {error}");
                    return Err(RunError::Failed("quick_check 未通过".into()));
                }
            }
        }
        Some("--active-tasks") => {
            let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
            println!("{}", pi_durable::ops::active_tasks(&db)?);
            return Ok(());
        }
        Some("--boxes") => {
            // 工作空间的观测读口：与 `GET /v1/boxes` 同一个函数、同一份序列化。
            let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
            let plugins_db = nous_server::plugins_db_path(&db).to_string_lossy().into_owned();
            let store = nous_box::BoxStore::open(&plugins_db)
                .map_err(|error| RunError::Failed(format!("open {plugins_db}: {error}").into()))?;
            let snapshot = store
                .snapshot()
                .map_err(|error| RunError::Failed(format!("read {plugins_db}: {error}").into()))?;
            // 同一个视图函数：端点的回包就是这一份，CLI 不另写 SQL。
            println!(
                "{}",
                serde_json::to_string(&nous_box::routes::snapshot_value(&snapshot))
                    .map_err(|e| RunError::Failed(e.to_string().into()))?
            );
            return Ok(());
        }
        Some("--triggers") => {
            // #58：观测读口的 CLI 出口。与 `GET /v1/triggers` **同一个函数、同一份序列化**
            // （判据 4：不许另写一份 SQL）。库路径与启动同一套规则（同一个函数）。
            let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
            let plugins_db = nous_server::plugins_db_path(&db).to_string_lossy().into_owned();
            let store = nous_store::Store::open(&plugins_db)
                .map_err(|error| RunError::Failed(format!("open {plugins_db}: {error}").into()))?;
            let definitions = trigger_core::TriggerRuntime::open_definitions_only(&store)?;
            // CLI 里没有调度循环在跑：lastTickAt = null，lag 由纯函数现算（也是 0）。
            let report = trigger_core::observation_report(&store, &definitions, None, now_ms())?;
            println!("{}", serde_json::to_string(&report).map_err(|e| e.to_string())?);
            return Ok(());
        }
        _ => {}
    }

    // D12：工作目录断言只在真启动服务时做；失败 = refuse: workdir-missing。
    if let Err(detail) = nous_server::workdir::assert_workdir() {
        refuse_startup("workdir-missing", Some(&detail));
    }

    let token_path = auth::token_path();
    let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
    if std::env::var("NOUS_ADOPT_LEGACY").is_ok_and(|value| value == "1") && Path::new(&db).exists() {
        match adopt_legacy_copy(&db) {
            Ok(()) => eprintln!("nous-server: adopted legacy copy at {db}"),
            // 已经是可写库（writer='nous'）：开关重复打开是无害意图，不报错。
            Err(StorageError::WriterMismatch { .. }) => {}
            Err(error) => return Err(format!("adopt {db}: {error}").into()),
        }
    }

    let registry = pi_durable::session::ObserverRegistry::new();
    // 写者与观察者必须共用同一张 `ObserverRegistry`：`Session::open` 会另造一张，
    // 于是 `commands.attach(...)` 挂到的是一张空名单，真实提交永远播不出来（#51 合并时发现）。
    let session = match pi_durable::Storage::open(&db) {
        Ok(storage) => Arc::new(pi_durable::session::Session::with_observers(
            storage,
            registry.clone(),
        )),
        Err(error) => {
            // 「库比代码新」是**不想起**（78 + `refuse: schema-too-new`），不是崩了（2）。
            // `StorageError::is_schema_too_new()` 早就写好了，但一直没人接上，于是
            // SchemaTooNew 走下面那条泛化路径 → 退出码 2 → systemd 每 3 秒拉一次，
            // 正是 unit 里 `RestartPreventExitStatus=78` 要挡的那件事（j1900 上实测抓到）。
            if error.is_schema_too_new() {
                return Err(RunError::Refused(
                    "schema-too-new",
                    format!("{db}: {error}"),
                ));
            }
            if is_upstream_v2(&db) {
                return Err(format!(
                    "{db} is an upstream v2 library; the writer refuses it by design \
                     (docs/storage.md §12.3).\n\
                     Work on a throwaway copy and adopt it explicitly:\n  \
                     cp <legacy.sqlite> /var/tmp/nous-e2e.db\n  \
                     NOUS_ADOPT_LEGACY=1 NOUS_DB=/var/tmp/nous-e2e.db nous-server"
                )
                .into());
            }
            return Err(error.to_string().into());
        }
    };
    // `#156`：`NOUS_FAUX_SCENARIO` 在装配根读一次。场景**只写一次库**（幂等），
    // 之后照样走真轮次 / 真 HTTP / 真 SSE；名字不在目录里就拒绝启动（别静默跑空场景）。
    let scenario = nous_server::scenarios::from_env();
    if let Some(name) = scenario.as_deref() {
        match nous_server::scenarios::seed(&session, name).await {
            Ok(true) => eprintln!("nous-server: faux scenario {name} seeded"),
            Ok(false) => eprintln!("nous-server: faux scenario {name} already seeded"),
            Err(detail) => return Err(detail.into()),
        }
    }
    let commands = DurableCommands::with_session(session.clone(), registry);
    let address = std::env::var("NOUS_LISTEN").unwrap_or_else(|_| DEFAULT_ADDR.to_string());
    // 场景自带状态时也要 faux provider（否则 503，场景等于没起）。
    let faux = nous_server::runtime::provider_kind(&nous_server::runtime::ProcessEnvValues) == "faux"
        || scenario.is_some();

    let state = AppState::durable_with_commands(
        nous_server::ImportedSource::open(&db)?,
        commands.clone(),
    );
    // L2：模块运行时覆盖集在启动时读一次盘；NOUS_DATA 未设就只在内存里。
    let data_root = std::env::var_os("NOUS_DATA").map(std::path::PathBuf::from);
    // #123：附件库落在数据目录下（`<data>/resources/`），不进 `nous.db`（见 `resources.rs`）。
    // 没有 data 根就**不装**：那时 `/v1/resources` 回 503、`capabilities.resources.upload`
    // 是 false —— 「这个进程能不能收附件」不许靠猜。
    let state = match data_root.as_ref() {
        Some(root) => {
            let store = nous_sessions::resources::ResourceStore::open(root.join("resources"))
                .map_err(|error| RunError::Failed(format!("open resources: {error}").into()))?;
            state.with_resources(Arc::new(store))
        }
        None => state,
    };
    let toggles = nous_device::toggles::ModuleToggles::open(data_root.as_deref())
        .map_err(|error| RunError::Failed(format!("module toggles: {error}").into()))?;
    let state = state.with_module_toggles(toggles);
    commands.attach(SessionObserver::new(state.hub().clone(), state.source().clone()));

    // spec §3.4：监听地址是本进程自己的配置，不是「服务器地址发现」。生产配置里
    // 不许出现 `NOUS_SERVER_ADDR`（spec ch1 判据 11：发现唯一，走 resolve），所以
    // 这个变量叫 `NOUS_LISTEN`。测试与 verify.sh 冷启动段用它给临时端口。
    // 整机崩 / 重启留下的孤儿：启动扫一次，补一条 `abandoned`。幂等（连重启三次只多一条），
    // 进程熔断不走这里（那是 `extension_crash`）。**走 `state` 已经持有的那个写者** ——
    // 另开 `Session` 就是第二条写通道（`#38` 收尾，2026-11-18）。
    //
    // #113：这次扫描回两样 —— 补了几条 `abandoned`、该接管哪些断点。时间从组装根注入
    // （kernel 不读墙钟）；接管本身在 `assemble` 之后（它要 provider 与工具表）。
    // 这一毫秒也当接管屏障的锚（`startedAt >= 它` = 这一轮已经落过第一次提交）。
    let scan_now_ms = nous_server::clock::system_clock().now_ms();
    // #122：接管旋钮在这里读一次（kernel 不读 env）。缺省 = 10 分钟 / 3 次，行为一字不变；
    // 只给验收脚本用（判据 16 靠它把「重启」落进窗口里）。非默认值会打一行日志。
    let takeover_limits = nous_server::takeover::limits_from_env();
    nous_server::takeover::announce(&takeover_limits);
    let orphan_scan = state.reclaim_orphans(scan_now_ms, takeover_limits).await?;
    if orphan_scan.abandoned > 0 || !orphan_scan.takeover.is_empty() {
        eprintln!(
            "nous-server: 启动扫描：abandoned {} 条，待接管 {} 条",
            orphan_scan.abandoned,
            orphan_scan.takeover.len()
        );
    }

    // #81: 扩展运行时在组装根**之前**装配完（hook 帧路由要从它建；观测/重载都打同一个实例）。
    // 放在 `assemble` 之前：TurnRuntime 的 generation hook 注册表由扩展运行时的装载序决定。
    let state = nous_server::extensions::assemble_extensions(state, &db);

    // 组装根：这里构造 provider / tool 两张注册表，交给 sessions 的轮次驱动器。
    // 只装配、不绑定监听；真轮次由命令层构造 TurnRequest 时调用 driver.run。
    // 它和写命令**共用同一个 `Session`**（`session.clone()`）—— 另开一条就是第二个写者。
    let assembled = nous_server::runtime::assemble(
        std::env::current_dir()?,
        &nous_server::runtime::ProcessEnvValues,
        session,
        // #159：进程外扩展的 generation hook 帧路由（未装配扩展 = None，行为同接线前）。
        state.ext().cloned(),
    )?;;
    // 只有 faux 装配才在点火后自动跑一轮（和 `POST /messages` 同一条规矩：真 provider
    // 的轮次由各自的生成路径负责，这里拿 faux Model 硬跑一轮会产出一条假回复）。
    let trigger_driver = if faux { Some(assembled.driver.clone()) } else { None };
    // fixspec ⑤：宿主循环要 driver（睡眠的 generation 续跑走它）—— 先 clone 再 move。
    let host_driver = assembled.driver.clone();
    let state = state.with_runtime(Arc::new(assembled));
    // faux 验收模式保留自己的固定编目（原来由 assemble 注入），它优先于文件编目。
    // 真 provider 走 `nous_device` 的文件/内联来源。
    let state = if faux {
        state.with_models(nous_server::runtime::faux_catalog())
    } else {
        state
    };
    // #113：把上一辈子断在半轮的生成接着写完。
    // 位置是被逼的：续写要 driver / provider / 工具表（`assemble` 之后才有），
    // 又要早于 dispatcher —— 两者抢同一把 `Session` 写锁。
    //
    // 「先接管、后点火」不是靠这里的**调用顺序**成立的（`resume_orphans` 内部是 `spawn`）：
    // 每条接管返回前都等到了这一轮的第一次提交（屏障在 `nous_sessions::commands::resume_orphan`
    // 的 `wait_for_first_commit`）。它只保证写者被拿过一次，不保证这一轮跑完（那要等 provider）。
    let resumed =
        nous_server::resume::resume_orphans(&state, orphan_scan.takeover, scan_now_ms).await;
    if resumed > 0 {
        eprintln!("nous-server: 已接管 {resumed} 条断点（起轮提交已落库）");
    }

    // fixspec ⑤：引擎启动路径接上调度器 —— `Scheduler::open`（全库 running 对账 +
    // abandonOnRestart 首轮 pass）+ Harness 宿主循环（睡眠 / signal 唤醒）。放在接管之后：
    // 接管先起轮（登记在飞），宿主循环只补「睡着的 generation」唤醒，不双驱。
    // 这是「kill -9 → 重启续跑」在真引擎上成立的前提。
    if state.runtime().is_some() {
        let session = state
            .commands()
            .session()
            .expect("有 runtime 就一定有写后端 Session");
        match nous_server::host::spawn(
            session,
            host_driver,
            state.commands().clone(),
            nous_server::clock::system_clock(),
        )
        .await
        {
            Ok(_) => {
                eprintln!("nous-server: 宿主循环已启动（调度器 open + Harness 唤醒）")
            }
            Err(error) => eprintln!("nous-server: 宿主循环启动失败：{error}"),
        }
    }

    // #57：Nous 自己的库（`nous-plugins.db`：triggers/fires，往后是审计与别的插件数据），
    // 点火走的是上面那条同一个 Session。路径推导和 `--triggers` 共用一个函数
    // （`plugins_db_path`）—— 两处各推一次就会分叉：CLI 读 A 库、服务写 B 库，
    // 「同一个读口」就只剩函数名相同了。
    let plugins_db = nous_server::plugins_db_path(&db).to_string_lossy().into_owned();
    // #110：只读 refs 也走同一份路径推导，不另开第二份环境变量读取。
    let state = state.with_plugins_db(&plugins_db);
    let trigger_store = nous_store::Store::open(&plugins_db)
        .map_err(|error| RunError::Failed(format!("open {plugins_db}: {error}").into()))?;
    // 工作空间（`Box` 插件）：同一个 `nous-plugins.db`，它自己的表与迁移链。
    // 打开一次共享给端点；库坏了是启动失败，不是静默空树。
    let box_store = nous_box::BoxStore::open(&plugins_db)
        .map_err(|error| RunError::Failed(format!("open {plugins_db} (boxes): {error}").into()))?;
    let state = state.with_boxes(std::sync::Arc::new(box_store));
    // #60：模板面 = 模板私库根（NOUS_PRESETS）+ 同一份插件库（修订表）+ 三个外部名册根。
    // 路径解析只走 env 插件，不在这里自己读环境变量；写者在插件里，宿主只交来源。
    let state = state.with_presets(nous_presets_admin::routes::Sources {
        root: nous_env::PRESETS.resolve(),
        db: std::path::PathBuf::from(&plugins_db),
        skills: nous_env::SKILLS.resolve(),
        prompts: nous_env::PROMPTS.resolve(),
        extensions: nous_env::EXTEND.resolve(),
        triggers: nous_env::TRIGGERS.resolve(),
        models: None,
        device_model: None,
        catalog_env: nous_device::CatalogEnvironment::from_env(),
    });
    // #61：combos 复用同一份模板私库根；触发器名册从 NOUS_TRIGGER 读（两个根都只在这里解析一次）。
    let state = state.with_combos_roots(
        nous_env::PRESETS.resolve(),
        triggers_root(),
    );
    let readonly = Arc::new(std::sync::Mutex::new(pi_durable::Storage::open_read_only(&db)?));
    let lookup: trigger_core::TemplateLookup = Arc::new(move |name: &str| {
        let readonly = readonly.lock().unwrap_or_else(|p| p.into_inner());
        let address = serde_json::json!({
            "kind": "presets.Session-Template",
            "scope": { "kind": "session" },
            "key": name,
        });
        let Ok(Some(record)) = readonly
            .find_document(&address, pi_durable::DocumentPoint::Current)
        else {
            return None;
        };
        let id = record.get("id").and_then(serde_json::Value::as_i64)?;
        readonly
            .materialize(id, pi_durable::DocumentPoint::Current)
            .ok()
            .flatten()
            .and_then(|doc| doc.value.get("body").and_then(serde_json::Value::as_str).map(str::to_string))
    });
    let trigger_runtime = trigger_core::TriggerRuntime::new(
        trigger_store,
        commands.session().clone(),
        lookup,
        trigger_driver,
        None,
        std::path::PathBuf::from(&db),
    )?;
    // #82：试跑判定复用 #73 的 evaluate —— 时钟由这里注入一次，许可名单看当前触发器定义。
    let clock_allowed = {
        let store = trigger_runtime.store.lock().await;
        trigger_core::TriggerRuntime::open_definitions_only(&store)
            .map(|definitions| definitions.iter().any(|definition| {
                definition.spec().on.as_deref().is_some_and(|on| on == "cron" || on == "clock")
                    || definition.spec().schedule.is_some()
            }))
            .unwrap_or(false)
    };
    let state = state.with_triggers(trigger_runtime);
    let state = state.with_combos_action_clock(nous_server::clock::system_clock(), clock_allowed);

    // #73：常驻调度节拍在 app 的唯一装配处起。真实 Clock 由 dispatcher 提供，
    // 这里只注入它；间隔从 NOUS_DISPATCHER_INTERVAL_MS 读（默认 60s）。
    // 心跳推进 durable 的 sleeping 任务与 tick 记录；点火仍走 TriggerRuntime::fire。
    let dispatcher_cancel = tokio_util::sync::CancellationToken::new();
    let dispatcher_session = commands.session().clone();
    let dispatcher_clock: Arc<dyn pi_durable::harness::clock::Clock> =
        nous_server::clock::system_clock();
    let dispatcher_interval = nous_dispatcher::interval_from_env();
    let dispatcher_task = tokio::spawn(nous_dispatcher::run_dispatcher(
        dispatcher_session.clone(),
        dispatcher_clock,
        dispatcher_interval,
        dispatcher_cancel.clone(),
    ));

    // #62：stats 的只读句柄。库路径与启动/`--check`/`--triggers` 共用 `db` 与
    // `plugins_db_path()` 的推导，不让三条端点读另一份库。
    let state = state.with_stats(data_data_manager::routes::Paths {
        durable: std::path::PathBuf::from(&db),
        plugins: std::path::PathBuf::from(&plugins_db),
    });

    // 认证：token 文件存在就启用，不存在时只有绑回环才放行（且不启用中间件，
    // 判据 4「无 token 照常可用」）。绑非回环必须有 token，否则拒绝启动。
    let loaded = auth::load_or_generate(&token_path, false)?;
    let socket: std::net::SocketAddr = address.parse()?;
    let loopback = socket.ip().is_loopback();

    // 门槛理由集中在**这一个**数组里：#51 的 faux 检查与 #50 的 token 检查共用
    // refuse_startup。不许再写第二个 if + refuse_startup —— 那会让两条理由的日志口径分叉。
    if faux && !loopback {
        refuse_startup(
            "faux-on-non-loopback",
            Some(&format!(
                "faux provider 只允许绑回环（127.0.0.1），当前监听 {address}"
            )),
        );
    }
    if loaded.is_none() && !loopback {
        refuse_startup(
            "no-token-on-non-loopback",
            Some(&format!(
                "NOUS_LISTEN={address} 绑非回环但没有可用 token；请先用 `nous-app --print-token` 生成/抄取 token（文件：{}）",
                token_path.display()
            )),
        );
    }

    let token = match loaded {
        Some((token, _)) => {
            if let Ok(false) = auth::has_secured_permissions(&token_path) {
                eprintln!(
                    "nous-server: warning: token 文件 {} 权限不是 0600（容器里常见，不拦启动）",
                    token_path.display()
                );
            }
            Some(token)
        }
        None => None, // 只有回环能走到这里
    };

    let listener = tokio::net::TcpListener::bind(&address).await?;
    let actual = listener.local_addr()?;
    // 脚本抓这一行：先写行、再 flush，之后的 serve 才可能阻塞。
    println!("listening on {actual}");
    std::io::stdout().flush()?;
    // 端口给 0 时实际地址只有绑定后才知道；`NOUS_ORIGIN` 显式给出则优先。
    let state = if std::env::var("NOUS_ORIGIN").is_ok_and(|value| !value.is_empty()) {
        state
    } else {
        state.with_origin(format!("http://{actual}"))
    };
    let app: Router = match token {
        // 用 `route_layer` 而不是 `layer`：认证只裹**匹配到的路由**。
        // 用 `layer` 时未知路径也会先过认证，`/health` 这类探测点会回 401 而不是 404
        // （判据 9 的「负空间」：没东西的地方就该是 404，不能因为有没有 token 而变成 401）。
        Some(token) => router(state).route_layer(axum::middleware::from_fn(move |req, next| {
            auth::require_bearer(token.clone(), req, next)
        })),
        None => router(state),
    };
    let served = axum::serve(listener, app).await;
    // 进程退出（含 serve 失败）都收节拍：不留下继续写库的孤儿任务。
    dispatcher_cancel.cancel();
    let _ = dispatcher_task.await;
    served?;
    Ok(())
}

/// 只读地看一眼：这是不是一份上游 v2 库（没有认门列、版本 2）。用来给出可操作的报错。
fn is_upstream_v2(db: &str) -> bool {
    let Ok(store) = SqliteStore::open_read_only(db) else {
        return false;
    };
    matches!(store.writer(), Ok(None)) && store.schema_version().ok() == Some(2)
}
