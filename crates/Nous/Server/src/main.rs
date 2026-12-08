//! `nous-server`：把 `/v1/*` 接到一个真监听端口上。
//!
//! 两个环境变量，别的都走默认：
//!
//! | 变量 | 默认 | 说明 |
//! |---|---|---|
//! | `NOUS_LISTEN` | `127.0.0.1:4789` | 监听地址。端口给 0 时由内核选，实际地址打到 stdout |
//! | `NOUS_DB` | `./nous.db` | 旧单库口径的库路径；**它的父目录就是数据根**（含 `databases/`）。多库后它只用来推数据根 / 领养旧单库 |
//! | `NOUS_DATA` | 不设 | 上游镜像 / 头像 / 凭证根。**`NOUS_DB` 没显式给时**，也用它当数据根（验收 / 测试只设它） |
//! | `NOUS_START_DIRS` | 进程 cwd | `GET /v1/fs/dirs` 的默认起点（冒号分隔，取第一条） |
//! | `NOUS_EXTEND` | `/opt/Nous-extend` | 扩展源码根（#63）；产物在根下 `artifacts/` |
//! | `NOUS_ADOPT_LEGACY` | 不设 | `1` = 把一份**上游 v2 副本**领养成本库可写库（见下） |
//!
//! ## 运维 CLI（不启服务、不碰 Session）
//!
//! `--backup <file>`（旧单库）/ `--backup <dir> --database <id>` / `--backup-all <dir>`（整库，按清单逐库）；
//! `--check <file>`（旧单库两行）/ `--check --database <id>` / `--check-all`（按库）；`--active-tasks` / `--triggers`。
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
use std::collections::BTreeMap;

use axum::Router;
use pi_durable::storage::adopt_legacy_copy;
use pi_durable::StorageError;
use nous_server::{auth, refusal, router, AppState};
use nous_server::refusal::{decide_refusal, EXIT_ERROR, EXIT_REFUSED};
#[allow(unused_imports)]
use refusal::REFUSAL_REASONS;

use std::path::{Path, PathBuf};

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

/// #179：数据根（含 `databases/` 与 `databases/manifest.json` 的那一级）。
///
/// **`NOUS_DB` 显式给了就以它的父目录为准**（旧单库语义，`NOUS_DB=/var/lib/nous/nous.db`
/// → 数据根 `/var/lib/nous`，旧库就在数据根上被 #175 领养进 `databases/default/`）；
/// 没给 `NOUS_DB` 时退回 `NOUS_DATA`（验收 / 测试只设 `NOUS_DATA` 就能把 `databases/`
/// 落到临时目录，不污染 cwd）；两者都没有 → `.`。
fn resolve_data_root() -> PathBuf {
    if let Some(db) = std::env::var_os("NOUS_DB") {
        let path = PathBuf::from(db);
        return path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
    }
    match std::env::var_os("NOUS_DATA") {
        Some(root) if !root.is_empty() => PathBuf::from(root),
        _ => PathBuf::from("."),
    }
}

/// 取 `--flag <值>` 的值（手写 args 分发用，不引 clap）。
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

/// 取第一个位置参数（跳过 `--flag` 和它的值）。
fn positional_arg(args: &[String], flag: &str) -> Option<String> {
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == flag {
            skip_next = true;
            continue;
        }
        if !arg.starts_with("--") {
            return Some(arg.clone());
        }
    }
    None
}

/// `--check` / `--check-all` 的一行人读输出。durable 段与旧的两行契约同形。
fn print_check_report(report: &nous_server::backup::CheckReport) {
    match report.durable_schema {
        Some(schema) => println!("{} quick_check=ok schema={schema}", report.id),
        None => println!("{} durable=absent", report.id),
    }
    if let Some(plugins) = report.plugins_schema {
        println!(
            "{} plugins quick_check=ok schema_plugins={plugins}",
            report.id
        );
    }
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
            let rest = &args[1..];
            if let Some(id) = flag_value(rest, "--database") {
                // #179：按库整库备份到 `<dir>/<id>/`。
                let dest = positional_arg(rest, "--database")
                    .ok_or("--backup --database <id> 需要 <dir>")?;
                let root = resolve_data_root();
                let outcome = nous_server::backup::backup_database(&root, &id, Path::new(&dest))?;
                println!(
                    "{} durable_bytes={} plugins_bytes={}",
                    outcome.id, outcome.durable_bytes, outcome.plugins_bytes
                );
                return Ok(());
            }
            // 旧单库口径保留（deploy 的 `--check <file>` 与判据都用它）。
            let path = rest.first().ok_or("--backup 需要 <path>")?;
            let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
            pi_durable::ops::backup(&db, std::path::Path::new(path))?;
            return Ok(());
        }
        Some("--backup-all") => {
            // #179：按清单逐库整库备份，逐行打 `<id>`（deploy 拿它循环 --check）。
            let dest = args.get(1).ok_or("--backup-all 需要 <dir>")?;
            let root = resolve_data_root();
            let outcomes = nous_server::backup::backup_all(&root, Path::new(dest))?;
            for outcome in outcomes {
                println!("{}", outcome.id);
            }
            return Ok(());
        }
        Some("--check") => {
            let rest = &args[1..];
            if let Some(id) = flag_value(rest, "--database") {
                let root = resolve_data_root();
                let report = nous_server::backup::check_database(&root, &id)?;
                print_check_report(&report);
                return Ok(());
            }
            let path = rest.first().ok_or("--check 需要 <path>")?;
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
        Some("--check-all") => {
            let root = resolve_data_root();
            let reports = nous_server::backup::check_all(&root)?;
            for report in &reports {
                print_check_report(report);
            }
            return Ok(());
        }
        Some("--active-tasks") => {
            let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
            println!("{}", pi_durable::ops::active_tasks(&db)?);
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
    // #179：数据根（含 `databases/` 与 `manifest.json` 的那一级）统一走 `resolve_data_root`：
    // `NOUS_DB` 显式给了就取它的父目录（旧单库被 #175 领养进 `databases/default/`），
    // 没给才退回 `NOUS_DATA`。`NOUS_DATA` 仍是上游镜像 / 头像 / 凭证根的锚点。
    let db = std::env::var("NOUS_DB").unwrap_or_else(|_| DEFAULT_DB.to_string());
    let data_root: PathBuf = resolve_data_root();
    // 上游 v2 副本的显式领养（只针对 `NOUS_DB` 那份文件；#175 的领养式迁移把它搬进
    // `databases/default/`）。放在 `Databases::open` 之前：先让它成为本库可写，再搬。
    if std::env::var("NOUS_ADOPT_LEGACY").is_ok_and(|value| value == "1") && Path::new(&db).exists() {
        match adopt_legacy_copy(&db) {
            Ok(()) => eprintln!("nous-server: adopted legacy copy at {db}"),
            // 已经是可写库（writer='nous'）：开关重复打开是无害意图，不报错。
            Err(StorageError::WriterMismatch { .. }) => {}
            Err(error) => return Err(format!("adopt {db}: {error}").into()),
        }
    }

    // #176：读清单 → 打开所有库（每库一份 Session，单 owner）。打开失败 = 拒绝启动。
    let engine = Arc::new(std::sync::Mutex::new(
        data_databases::Databases::open(data_root.clone()).map_err(|error| {
            RunError::Failed(format!("open databases {}: {error}", data_root.display()).into())
        })?,
    ));

    // #180：`NOUS_FAUX_SCENARIO` 必须在 **open_all 之前**读一次 —— 多库场景声明自己要哪几个
    // 库，启动先把清单 / 目录立起来，再一起打开（场景不要求重启才能跑）。
    let scenario = nous_server::scenarios::from_env();
    let scenario_databases = match scenario.as_deref() {
        Some(name) => nous_server::scenarios::databases_for(name)
            .map_err(|error| RunError::Failed(error.into()))?,
        None => Vec::new(),
    };
    if let Some(name) = scenario.as_deref() {
        let mut guard = engine
            .lock()
            .map_err(|_| RunError::Failed("databases 清单锁中毒".to_string().into()))?;
        for id in scenario_databases.iter().filter(|id| *id != "default") {
            // 幂等：同一个 `requestId` 重放不建第二份（恢复后的第二次启动也走这条）。
            match guard.create(
                Some(id.as_str()),
                id.as_str(),
                &format!("scenario-{name}-{id}"),
                now_ms(),
            ) {
                Ok(_) => {}
                Err(data_databases::DatabasesError::AlreadyExists(_)) => {}
                Err(error) => {
                    return Err(format!("scenario {name}: 建库 {id} 失败: {error}").into());
                }
            }
        }
    }

    let entries = engine
        .lock()
        .map_err(|_| RunError::Failed("databases 清单锁中毒".to_string().into()))?
        .list();
    if entries.is_empty() {
        return Err("databases 清单为空（至少应有 default）".to_string().into());
    }

    let provider = data_databases::LocalStorageProvider::new(data_root.clone());
    let scan_now_ms = nous_server::clock::system_clock().now_ms();
    let takeover_limits = nous_server::takeover::limits_from_env();
    nous_server::takeover::announce(&takeover_limits);

    // 同一物理文件被两个 runtime open = 负向哨兵（上游 #11497：第二个 owner 会 mint 重号 ID）。
    // 先按规范化目录判重，再开 Storage —— 在真正 open（mint 重号）之前就挡住。
    if let Err(detail) = nous_server::databases::reject_duplicate_directories(
        entries.iter().map(|entry| entry.id.as_str()),
        &data_root,
    ) {
        return Err(RunError::Refused("duplicate-database", detail));
    }

    let mut cores: BTreeMap<String, nous_server::databases::DatabaseCore> = BTreeMap::new();
    for entry in &entries {
        let core = match nous_server::databases::open_core(
            &provider,
            entry,
            &data_root,
            scan_now_ms,
            takeover_limits,
        )
        .await
        {
            Ok(core) => core,
            Err(nous_server::databases::DatabaseOpenError::SchemaTooNew(detail)) => {
                return Err(RunError::Refused(
                    "schema-too-new",
                    format!("{}: {detail}", entry.id),
                ));
            }
            Err(nous_server::databases::DatabaseOpenError::UpstreamV2) => {
                return Err(format!(
                    "{} is an upstream v2 library; the writer refuses it by design \
                     (docs/storage.md §12.3).\n\
                     Work on a throwaway copy and adopt it explicitly:\n  \
                     cp <legacy.sqlite> /var/tmp/nous-e2e.db\n  \
                     NOUS_ADOPT_LEGACY=1 NOUS_DB=/var/tmp/nous-e2e.db nous-server",
                    entry.id
                )
                .into());
            }
            Err(nous_server::databases::DatabaseOpenError::Other(message)) => {
                return Err(RunError::Refused(
                    "database-open-failed",
                    format!("{}: {message}", entry.id),
                ));
            }
        };
        cores.insert(entry.id.clone(), core);
    }

    // #156/#180：场景**只写一次库**（幂等）。库由目录声明（多库场景声明 ≥2 个），每个
    // 声明的库各自种一份 —— 不是「全部倒进 default」。
    if let Some(name) = scenario.as_deref() {
        for db_id in &scenario_databases {
            let core = cores.get(db_id).ok_or_else(|| {
                RunError::Failed(format!("scenario {name}: 声明的库 {db_id} 没打开").into())
            })?;
            match nous_server::scenarios::seed_in(&core.session, name, db_id).await {
                Ok(true) => eprintln!("nous-server: faux scenario {name} seeded into {db_id}"),
                Ok(false) => eprintln!("nous-server: faux scenario {name} already seeded in {db_id}"),
                Err(detail) => return Err(detail.into()),
            }
        }
    }

    let address = std::env::var("NOUS_LISTEN").unwrap_or_else(|_| DEFAULT_ADDR.to_string());
    // 场景自带状态时也要 faux provider（否则 503，场景等于没起）。
    let faux = nous_server::runtime::provider_kind(&nous_server::runtime::ProcessEnvValues) == "faux"
        || scenario.is_some();

    // 默认库的骨架先立起来（扩展装配要一个 `AppState`）；hub/source/commands/resources 全是
    // 本库的同一份 —— 观察者、SSE 订阅、写命令必须指向同一个库对象，不能各开一份。
    let default_core = cores
        .get("default")
        .ok_or_else(|| RunError::Failed("清单缺 default 库".to_string().into()))?;
    let state = AppState::durable_with_commands(
        default_core.source.clone(),
        default_core.commands.clone(),
    )
    .with_hub(default_core.hub.clone())
    .with_resources(default_core.resources.clone());
    // L2：模块运行时覆盖集在启动时读一次盘。
    let toggles = nous_device::toggles::ModuleToggles::open(Some(data_root.as_path()))
        .map_err(|error| RunError::Failed(format!("module toggles: {error}").into()))?;
    let state = state.with_module_toggles(toggles);

    // #81：扩展运行时**全局一份**（子进程不按库乘进程）；#176：审计提交线按库选
    // （`SessionSinks::with_databases`，扩展调用携带库 id → 落到本库 `Session::commit`）。
    let sink_databases: Vec<(String, Arc<pi_durable::session::Session>, PathBuf)> = cores
        .iter()
        .map(|(id, core)| (id.clone(), core.session.clone(), core.paths.durable.clone()))
        .collect();
    let sinks: Arc<dyn library_extend::SessionSinkFactory> = Arc::new(
        nous_sessions::ext_store::SessionSinks::with_databases("default", sink_databases),
    );
    let state = nous_server::extensions::assemble_extensions_with_sinks(
        state,
        nous_env::EXTEND.resolve(),
        Some(sinks),
        |_| {},
    );
    let ext = state.ext().cloned();

    // 逐库第二段：本库 AssembledRuntime（driver 绑本库 Session）+ 触发器 + 接管断点 + 宿主循环。
    //
    // 组装根工厂：生产 = `assemble_for_database`（带库 id，扩展 audit 写回本库）；
    // 「运行期建库」的 `DatabaseOpener` 用**同一份**工厂，不另开一条装配路。
    let cwd = std::env::current_dir()?;
    let clock = nous_server::clock::system_clock();
    let values: Arc<dyn nous_runtime::ValueSource> =
        Arc::new(nous_server::runtime::ProcessEnvValues);
    let factory: nous_server::databases::RuntimeFactory = {
        let cwd = cwd.clone();
        let ext = ext.clone();
        let values = values.clone();
        Arc::new(move |session, id| {
            nous_server::runtime::assemble_for_database(
                &cwd,
                &*values,
                session,
                ext.clone(),
                id,
            )
            .map_err(|error| error.to_string())
        })
    };
    let opener = nous_server::databases::DatabaseOpener::new(
        provider.clone(),
        data_root.clone(),
        clock.clone(),
        takeover_limits,
        faux,
        factory.clone(),
    );
    let mut runtimes: BTreeMap<String, Arc<nous_server::databases::DatabaseRuntime>> = BTreeMap::new();
    for (id, core) in cores {
        let runtime = core
            .finish(
                id.clone(),
                faux,
                clock.clone(),
                scan_now_ms,
                &factory,
            )
            .await?;
        runtimes.insert(id, runtime);
    }

    // 默认库那一份接到 `AppState` 的全局字段上（旧路由仍只服务 default，#177 才长 scoped 路由）。
    let default_runtime = runtimes
        .get("default")
        .cloned()
        .ok_or_else(|| RunError::Failed("清单缺 default 库".to_string().into()))?;
    let state = state
        .with_runtime(default_runtime.runtime.clone())
        .with_triggers_arc(default_runtime.triggers.clone())
        .with_plugins_db(default_runtime.paths.plugins_db.clone())
        // #178：凭证值文件按库落（`databases/default/credentials.json`），不再读全局
        // `NOUS_DATA/credentials.json`（#175 已把它搬进 `databases/default/`）。
        .with_credentials_data(default_runtime.paths.dir.clone())
        .with_stats(default_runtime.stats.clone());
    // faux 验收模式保留自己的固定编目（与单库一致）。
    let state = if faux {
        state.with_models(nous_server::runtime::faux_catalog())
    } else {
        state
    };

    // #60：模板面 = 模板私库根 + 本库插件库（修订表）+ 外部名册根。**全局一份**（#178 边界），
    // `db` 取默认库的 plugins_db（修订表随库走的那半归 #178）。
    let state = state.with_presets(nous_presets_admin::routes::Sources {
        root: nous_env::PRESETS.resolve(),
        db: default_runtime.paths.plugins_db.clone(),
        skills: nous_env::SKILLS.resolve(),
        prompts: nous_env::PROMPTS.resolve(),
        extensions: nous_env::EXTEND.resolve(),
        triggers: nous_env::TRIGGERS.resolve(),
        models: None,
        device_model: None,
        catalog_env: nous_device::CatalogEnvironment::from_env(),
    });
    // #61：combos 复用同一份模板私库根；触发器名册从 NOUS_TRIGGER 读。
    let state = state.with_combos_roots(nous_env::PRESETS.resolve(), triggers_root());

    // #82：试跑判定复用 #73 的 evaluate —— 时钟由这里注入一次，许可名单看默认库的触发器定义。
    let clock_allowed = {
        let store = default_runtime.triggers.store.lock().await;
        trigger_core::TriggerRuntime::open_definitions_only(&store)
            .map(|definitions| {
                definitions.iter().any(|definition| {
                    definition.spec().on.as_deref().is_some_and(|on| on == "cron" || on == "clock")
                        || definition.spec().schedule.is_some()
                })
            })
            .unwrap_or(false)
    };
    let state = state.with_combos_action_clock(clock.clone(), clock_allowed);

    // #73/#176：**一条**调度循环遍历各库（不按库乘常驻任务）。心跳推进各库 sleeping 任务，
    // 点火仍走各库自己的 TriggerRuntime::fire。
    let dispatcher_cancel = tokio_util::sync::CancellationToken::new();
    let dispatcher_sessions: Vec<Arc<pi_durable::session::Session>> =
        runtimes.values().map(|runtime| runtime.session.clone()).collect();
    let dispatcher_interval = nous_dispatcher::interval_from_env();
    let dispatcher_task = tokio::spawn(nous_dispatcher::run_dispatcher_multi(
        dispatcher_sessions,
        clock.clone(),
        dispatcher_interval,
        dispatcher_cancel.clone(),
    ));

    // 库表 + 清单引擎交给 `AppState`（`GET/POST/PATCH/DELETE /v1/databases` 用真数字）。
    // #180：开库器也交进去 —— `POST /v1/databases` 建完当场把库接进库表（不要求重启）。
    let state = state
        .with_databases(runtimes.clone(), engine.clone(), "default")
        .with_opener(opener);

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
