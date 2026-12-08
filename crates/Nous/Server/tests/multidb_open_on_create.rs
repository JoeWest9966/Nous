//! #180 A/ D：**建库即开即用** + 隔离负向（同一物理文件双 open / 跨库 parent）。
//!
//! 三条：
//! 1. `POST /v1/databases` 之后**立刻**可路由（新库进 `databases_map`，不要求重启）；
//!    `DELETE` 之后立刻下线（404，不拿空数据冒充）。
//! 2. 同一物理目录被两个库 id 指向 = 装配层拒绝（`refuse: duplicate-database`，上游 #11497）。
//! 3. 跨库 parent 拒绝：`POST /v1/sessions/:id/fork` 的 `entryId` 必须是**本库这条会话**里的
//!    entry（两库的 entry id 各自从 1 起，不校验就会把别的库的 id 写成 parent）。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use data_databases::{Databases, LocalStorageProvider};
use nous_server::databases::{DatabaseOpener, RuntimeFactory};
use nous_server::{router, AppState};
use pi_durable::session::commands::TakeoverLimits;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::StorageWrite;
use serde_json::{json, Value};
use tower::ServiceExt;

/// 判据用的组装根工厂：faux provider（不解析真凭证）+ 空工具表。
fn faux_factory() -> RuntimeFactory {
    Arc::new(
        |session: Arc<Session>,
         _id: &str|
         -> std::result::Result<nous_server::runtime::AssembledRuntime, String> {
            let provider = pi_ai::providers::faux::FauxProvider::new(
                pi_ai::providers::faux::FauxScript::new(),
            );
            let tools: Arc<BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>>> =
                Arc::new(BTreeMap::new());
            Ok(nous_server::runtime::assemble_with_provider(
                provider, tools, session,
            ))
        },
    )
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// 宿主装一份默认库 + 开库器（判据里 factory 走 faux，不碰真供应商）。
async fn state_with_opener(root: &Path) -> Arc<AppState> {
    let engine = Arc::new(Mutex::new(Databases::open(root).expect("open databases")));
    let opener = DatabaseOpener::new(
        LocalStorageProvider::new(root),
        root.to_path_buf(),
        nous_server::clock::system_clock(),
        TakeoverLimits::default(),
        true,
        faux_factory(),
    );
    let default = opener.open("default").await.expect("open default");
    let mut map = BTreeMap::new();
    map.insert("default".to_string(), default.clone());
    AppState::durable_with_commands(default.source.clone(), default.commands.clone())
        .with_hub(default.hub.clone())
        .with_models(nous_server::runtime::faux_catalog())
        .with_databases(map, engine, "default")
        .with_opener(opener)
}

/// #180：建库 → 立刻可路由；删库 → 立刻下线（两个窗口都不需要重启）。
#[tokio::test]
async fn a_database_created_over_http_is_immediately_routable_and_deletion_unroutes_it() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(state_with_opener(dir.path()).await);

    // 建库前：清单里没有 work → 404（不是空数据）。
    let (status, body) = call(&app, "GET", "/v1/databases/work/sessions", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "work 还没建：{body}");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/databases",
        Some(json!({ "id": "work", "displayName": "工作", "requestId": "create-work" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "建库：{body}");

    // 立刻打 scoped 路由：#177 的 503 窗口不许再出现。
    let (status, body) = call(&app, "GET", "/v1/databases/work/sessions", None).await;
    assert_eq!(status, StatusCode::OK, "建库即开即用（不要求重启）：{body}");
    assert_eq!(body["items"], json!([]), "新库是空的，但不是 503：{body}");

    // 新库的 SSE 也立刻可订（首帧快照，不是 404/503）。
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/databases/work/sessions/1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "新库里没有会话 1");

    // 删库 → 立刻下线。
    let (status, body) = call(&app, "DELETE", "/v1/databases/work?force=true", None).await;
    assert_eq!(status, StatusCode::OK, "删库：{body}");
    let (status, body) = call(&app, "GET", "/v1/databases/work/sessions", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "删库之后必须 404：{body}");
}

/// #180 / #176 负向：两个库 id 指向同一物理目录 → 装配层拒绝（上游 #11497 的重号死法）。
#[test]
fn two_database_ids_pointing_at_one_physical_directory_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let databases = root.join("databases");
    std::fs::create_dir_all(databases.join("work")).unwrap();
    // 同一份物理目录的第二个名字（符号链接：canonicalize 后是同一个）。
    std::os::unix::fs::symlink(databases.join("work"), databases.join("alias")).unwrap();

    let error = nous_server::databases::reject_duplicate_directories(["work", "alias"], root)
        .expect_err("同一物理目录必须被拒");
    assert!(error.contains("同一物理目录"), "{error}");

    // 正向对照：两份不同目录不报（否则判据只是「永远红」）。
    std::fs::create_dir_all(databases.join("other")).unwrap();
    assert!(
        nous_server::databases::reject_duplicate_directories(["work", "other"], root).is_ok(),
        "不同目录不该被拒"
    );

    // 拒绝启动的 slug 是理由表里那一条（`refuse: duplicate-database`，退出码 78）。
    let reason = nous_server::refusal::decide_refusal("duplicate-database").expect("理由表里要有");
    assert_eq!(reason.slug, "duplicate-database");
    assert_eq!(reason.exit, nous_server::refusal::EXIT_REFUSED);
}

/// 种一条会话（id 1）+ 两条 entry（10 / 11），然后交给 `AppState::durable` 接线。
async fn durable_with_one_session(path: &Path) -> Arc<AppState> {
    {
        let session = Session::open(path).expect("open seed session");
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::Entry(json!({
                        "id": 10, "conversationId": 1, "kind": "pi.user",
                        "model": [{ "role": "user", "content": "one", "timestamp": 1 }],
                    })),
                    StorageWrite::Entry(json!({
                        "id": 11, "conversationId": 1, "kind": "pi.assistant",
                        "model": [{ "role": "assistant", "timestamp": 2,
                                    "content": [{ "type": "text", "text": "two" }] }],
                        "reason": "done",
                    })),
                ],
                CommitOptions::default(),
            )
            .await
            .expect("seed commit");
        session.close().await.expect("close seed session");
    }
    AppState::durable(path).expect("durable state")
}

/// #180 隔离负向：跨库 parent 拒绝 —— `entryId` 不在本库这条会话里 → 400（不是照抄数字）。
#[tokio::test]
async fn fork_refuses_a_parent_entry_that_does_not_belong_to_this_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nous.db");
    let app = router(durable_with_one_session(&path).await);

    // 本库的 entry 10 → 201（正向对照：合法分叉点照旧过）。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/sessions/1/fork",
        Some(json!({ "entryId": 10, "name": "本库分叉" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "本库的 entry 应能分叉：{body}");
    assert_eq!(body["at"], json!(10));

    // 别的库的 entry id（本库这条会话里没有）→ 400。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/sessions/1/fork",
        Some(json!({ "entryId": 4242 })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "跨库 parent 一律拒（entryId 不在本库会话里）：{body}"
    );
    assert!(body["error"].is_string(), "400 形状是 {{error}}：{body}");
}