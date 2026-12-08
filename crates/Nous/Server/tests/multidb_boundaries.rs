//! #178 边界验收（全局件 vs 每库件）：逐行对票面的边界表落判据。
//!
//! 不起 HTTP、不联网、无固定端口。用真临时目录 + 真 `Session` / `ImportedSource` /
//! `TriggerRuntime` 组出**两个** `DatabaseRuntime`（default / work），再装进
//! `AppState::with_databases`。断言直接打 `AppState::database(id)` 的宿主面
//! （#177 的 scoped 路由还没落地，这里按票面允许的方式调 Host 层）。
//!
//! 边界表（用户 2026-12-07 确认）逐行对应：
//! - `Storage`/`Session`/`Hub` 每库          → `storage_session_and_hub_are_per_database`
//! - `nous-plugins.db`（触发器/fires）每库   → `plugins_db_and_triggers_are_per_database`
//! - `resources/` 附件、凭证 每库            → `resources_and_credentials_are_per_database`
//! - 归档目录 每库                          → `archive_dir_is_per_database`
//! - 模型编目全局                            → `models_and_private_library_are_global`
//! - 私库（presets/skills/prompts/extend）全局 → `multidb_private_lib.rs`
//! - 扩展运行时全局（audit 按库）             → 既有 `multidb_isolation.rs`（audit 隔离）
//! - dispatcher 全局单循环                    → 既有 `crates/Trigger/Dispatcher/tests/multi.rs`
//!
//! 统计按库报：#178 的 `GET /v1/stats/db`（durable + plugins 两条路径都带库维度）在
//! 本文件 `stats_report_carries_the_database_dimension` 用 `AppState::stats_for` + `db_for` 验；
//! 真 HTTP scoped 路由归 #177。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use data_databases::Databases;
use nous_server::databases::{DatabasePaths, DatabaseRuntime};
use nous_server::AppState;
use nous_sessions::commands::{CommandSource, DurableCommands};
use nous_sessions::hub::Hub;
use nous_sessions::observer::SessionObserver;
use nous_sessions::resources::ResourceStore;
use nous_sessions::source::{ImportedSource, SessionSource};
use pi_durable::session::{ObserverRegistry, Session};
use pi_durable::Storage;
use serde_json::json;
use trigger_core::{TemplateLookup, TriggerRuntime};
use nous_store::{NewTriggerDefinition as NewTrigger, Store as TriggerStore, Trigger};

/// 组一个库的运行时束（手工拼 `DatabaseRuntime`，不起宿主循环 / 不 resume，
/// 判据只关心字段划分与各自的提交线）。
fn build_runtime(root: &Path, id: &str) -> Arc<DatabaseRuntime> {
    let paths = DatabasePaths::for_id(root, id);
    std::fs::create_dir_all(&paths.dir).unwrap();

    let storage = Storage::open(&paths.durable).unwrap();
    let registry = ObserverRegistry::new();
    let session = Arc::new(Session::with_observers(storage, registry.clone()));
    let durable_commands = DurableCommands::with_session(session.clone(), registry);
    let source: Arc<dyn SessionSource> = ImportedSource::open(&paths.durable).unwrap();
    let hub = Hub::new();
    durable_commands.attach(SessionObserver::new(hub.clone(), source.clone()));
    let commands: Arc<dyn CommandSource> = durable_commands;
    let resources = Arc::new(ResourceStore::open(paths.resources.clone()).unwrap());

    // 触发器模板读取：任意名字都回一句正文，让 fire 走到提交（判据只验落哪个库）。
    let lookup: TemplateLookup = Arc::new(|_name: &str| Some("hello {{code}}".to_string()));
    let triggers = TriggerRuntime::new(
        TriggerStore::open(&paths.plugins_db).unwrap(),
        session.clone(),
        lookup,
        None,
        None,
        paths.durable.clone(),
    )
    .unwrap();

    let provider =
        pi_ai::providers::faux::FauxProvider::new(pi_ai::providers::faux::FauxScript::new());
    let tools: Arc<BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>>> = Arc::new(BTreeMap::new());
    let assembled =
        Arc::new(nous_server::runtime::assemble_with_provider(provider, tools, session.clone()));

    Arc::new(DatabaseRuntime {
        id: id.to_string(),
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
        triggers: Arc::new(triggers),
        host: Mutex::new(None),
    })
}

/// 两库（default / work）装进一个 `AppState`；旧路由字段绑 default。
fn build_state(root: &Path) -> Arc<AppState> {
    let mut engine = Databases::open(root).expect("open databases");
    engine
        .create(Some("work"), "工作", "create-1", 0)
        .expect("create work");
    let engine = Arc::new(Mutex::new(engine));

    let default = build_runtime(root, "default");
    let work = build_runtime(root, "work");
    let mut map = BTreeMap::new();
    map.insert("default".to_string(), default.clone());
    map.insert("work".to_string(), work);

    AppState::durable_with_commands(default.source.clone(), default.commands.clone())
        .with_hub(default.hub.clone())
        .with_models(nous_server::runtime::faux_catalog())
        .with_stats(default.stats.clone())
        .with_credentials_data(default.paths.dir.clone())
        .with_databases(map, engine, "default")
}

/// 在某个库的 `nous-plugins.db` 里建一条触发器（target=new，manual fire 能直接点）。
async fn define_trigger(runtime: &DatabaseRuntime, code: &str) {
    let store = runtime.triggers.store.lock().await;
    let new = NewTrigger {
        code,
        name: "边界判据",
        spec: "{\"spec_version\":1,\"schedule\":null,\"on\":null}",
        template_ref: "{\"kind\":\"preset\",\"ref\":\"greeting\"}",
        fires_allowed_by: "[{\"kind\":\"system\",\"id\":\"local\"}]",
        target: "{\"kind\":\"new\"}",
        policy: "serial",
    };
    let trigger = Trigger::new(new, 1_000, Some(&store)).expect("new trigger");
    store
        .update_definition(code, &trigger.definition_json())
        .expect("store trigger");
    drop(store);
    runtime.triggers.reload_definitions().await;
}

#[tokio::test]
async fn storage_session_and_hub_are_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(dir.path());
    let default = state.database("default").unwrap();
    let work = state.database("work").unwrap();

    // 每库一份 Session / Hub（SSE 按库、写锁按库，绝不是共用同一份）。
    assert!(
        !Arc::ptr_eq(&default.session, &work.session),
        "每库必须有一份自己的 Session"
    );
    assert!(
        !Arc::ptr_eq(&default.hub, &work.hub),
        "每库必须有一个自己的 Hub（SSE 按库扇出）"
    );
    // durable 文件各自落在 <root>/databases/<id>/nous.db。
    assert_eq!(default.paths.durable, DatabasePaths::for_id(dir.path(), "default").durable);
    assert_eq!(work.paths.durable, DatabasePaths::for_id(dir.path(), "work").durable);
    assert_ne!(default.paths.durable, work.paths.durable);
}

/// 票面 B：#178 判据 —— 定义在库 A 的触发器只烧库 A 的会话。
///
/// 「A 定义 + A 事件点火」= `work.triggers.fire` 成功、work 多出一条会话；
/// 「A 定义 + B 事件不点火」= 拿同一个 code 去 default 的运行时点火 → 未找到，default 不变。
#[tokio::test]
async fn plugins_db_and_triggers_are_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(dir.path());
    let work = state.database("work").unwrap();
    let default = state.database("default").unwrap();

    // 只在 work 的 plugins.db 里定义触发器（default 的 plugins.db 里没有）。
    define_trigger(work.as_ref(), "work_only").await;

    let actor = pi_durable::actor::Actor::system("local");

    // A 定义 + A 事件 → 点火成功，落在 work。
    let outcome = work.triggers.fire("work_only", &actor, 2_000).await;
    assert!(
        matches!(outcome, Ok(trigger_core::FireOutcome::Fired { .. })),
        "work 的触发器应在 work 点火成功：{outcome:?}"
    );
    assert_eq!(
        work.source.sessions().unwrap().len(),
        1,
        "work 应因点火多出一条会话"
    );

    // A 定义 + B 事件 → default 根本没有 work_only，点火报未找到，default 一行不动。
    let miss = default.triggers.fire("work_only", &actor, 3_000).await;
    assert!(miss.is_err(), "default 没有 work_only，点火应报未找到：{miss:?}");
    assert_eq!(
        default.source.sessions().unwrap().len(),
        0,
        "库 A 的触发器不许烧库 B 的会话"
    );
}

/// #180 隔离负向（定义面）：触发器定义只在本库的 `nous-plugins.db` 里 —— 另一个库的
/// 定义表里**根本查不到**它。上面那条验的是「点火报未找到」，这条把根因也钉住：
/// 「B 里没有定义」不是「B 的 fire 碰巧失败」。
#[tokio::test]
async fn a_trigger_defined_in_one_database_is_absent_from_the_other_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(dir.path());
    let work = state.database("work").unwrap();
    let default = state.database("default").unwrap();

    define_trigger(work.as_ref(), "work_only").await;

    let codes = |runtime: &DatabaseRuntime| {
        let store = runtime.triggers.store.clone();
        async move {
            let store = store.lock().await;
            TriggerRuntime::open_definitions_only(&store)
                .expect("definitions")
                .iter()
                .map(|definition| definition.code().to_string())
                .collect::<Vec<_>>()
        }
    };
    let work_codes = codes(work.as_ref()).await;
    let default_codes = codes(default.as_ref()).await;
    assert!(
        work_codes.iter().any(|code| code == "work_only"),
        "work 的定义表里应有 work_only：{work_codes:?}"
    );
    assert!(
        !default_codes.iter().any(|code| code == "work_only"),
        "default 的定义表里不许出现 work 的触发器：{default_codes:?}"
    );
}

#[tokio::test]
async fn resources_and_credentials_are_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(dir.path());
    let default = state.database("default").unwrap();
    let work = state.database("work").unwrap();

    // 附件库每库一份，且资源库的根就是本库目录。
    assert_ne!(default.paths.resources, work.paths.resources);
    assert_eq!(work.resources.root(), work.paths.resources.as_path());
    assert_eq!(default.resources.root(), default.paths.resources.as_path());

    // 写一个附件进 work，只落 work 的 resources/。
    let meta = work
        .resources
        .put("hi.txt", Some("text/plain"), b"hello", 1_000)
        .expect("put resource");
    assert!(work.paths.resources.join(format!("{}.bin", meta.id)).exists());

    // 凭证值文件：`Store::at(<dir>).path()` == `<dir>/credentials.json`（每库一份）。
    // 生产 default 的凭证目录由 `with_credentials_data` 接成 `databases/default/`。
    let default_cred = nous_repo::credentials::Store::at(state.elements_data().unwrap());
    assert_eq!(default_cred.path(), default.paths.credentials.as_path());
    let work_cred = nous_repo::credentials::Store::at(work.paths.dir.clone());
    assert_eq!(work_cred.path(), work.paths.credentials.as_path());
    assert_ne!(default.paths.credentials, work.paths.credentials);
}

#[tokio::test]
async fn archive_dir_is_per_database() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(dir.path());
    let default = state.database("default").unwrap();
    let work = state.database("work").unwrap();

    // `archive_dir(db)` 落 `<db 父目录>/archives`，正好等于本库的 `paths.archives`。
    let a = pi_durable::storage::archive::archive_dir(&default.paths.durable);
    let b = pi_durable::storage::archive::archive_dir(&work.paths.durable);
    assert_eq!(a, default.paths.archives, "default 的归档目录");
    assert_eq!(b, work.paths.archives, "work 的归档目录");
    assert_ne!(a, b, "两库归档目录不许同路径（否则 gen 文件撞名）");
}

#[tokio::test]
async fn models_and_private_library_are_global() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(dir.path());
    let default = state.database("default").unwrap();
    let work = state.database("work").unwrap();

    // 编目在 `AppState` 上只有一份；两库的组装根拿到的是同一份全局编目，
    // `DatabaseRuntime` 根本没有 per-db 的 models 字段（编译期即证不按库乘）。
    assert_eq!(state.models(), default.runtime.models);
    assert_eq!(state.models(), work.runtime.models);

    // 私库根也只在 `AppState` 上（`presets` / `repos`），不在 `DatabaseRuntime` 里。
    // 这里只正向断言「全局模型面一致」；模板 / 技能正文的跨库同源见 `multidb_private_lib.rs`。
}

/// #178 D：#178 的 per-db stats 报告（durable + plugins 两条路径都带库维度）。
///
/// 旧 `/v1/stats/db`（`AppState::stats()`）仍绑 default；这里用 `AppState::stats_for(id)`
/// 取本库两条路径，再走 `data_data_manager::db_for`（#177 的 scoped 路由将复用它）。
#[tokio::test]
async fn stats_report_carries_the_database_dimension() {
    let dir = tempfile::tempdir().unwrap();
    let state = build_state(dir.path());
    let work = state.database("work").unwrap();

    // 让两库的 durable / plugins 行数不同：work 建一条会话 + 一条触发器。
    work.session
        .create_conversation(json!({ "name": "work-session" }))
        .await
        .unwrap();
    define_trigger(work.as_ref(), "stats_only").await;

    let work_stats = state.stats_for("work").expect("work stats paths");
    let default_stats = state.stats_for("default").expect("default stats paths");

    // 两条只读路径都指向本库（durable + plugins 同属一库，不串）。
    assert_eq!(work_stats.durable, DatabasePaths::for_id(dir.path(), "work").durable);
    assert_eq!(
        work_stats.plugins,
        DatabasePaths::for_id(dir.path(), "work").plugins_db
    );
    assert_eq!(
        default_stats.plugins,
        DatabasePaths::for_id(dir.path(), "default").plugins_db
    );

    let work_report =
        data_data_manager::db_for("work", &work_stats.durable, &work_stats.plugins).unwrap();
    let default_report =
        data_data_manager::db_for("default", &default_stats.durable, &default_stats.plugins).unwrap();

    // 回包带库维度（`db`），且各读各库。
    assert_eq!(work_report["db"], json!("work"));
    assert_eq!(default_report["db"], json!("default"));
    assert_eq!(work_report["durable"]["rows"]["conversations"], json!(1));
    assert_eq!(default_report["durable"]["rows"]["conversations"], json!(0));
    assert_eq!(work_report["plugins"]["rows"]["triggers"], json!(1));
    assert_eq!(default_report["plugins"]["rows"]["triggers"], json!(0));

    // 旧路由 `AppState::stats()` 仍绑 default（旧形状不变）。
    let old = state.stats().expect("legacy stats bound to default").clone();
    assert_eq!(old.durable, default_stats.durable);
    assert_eq!(old.plugins, default_stats.plugins);
}
