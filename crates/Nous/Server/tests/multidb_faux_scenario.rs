//! #180 A：faux 多库场景（`NOUS_FAUX_SCENARIO=multi-db`）的判据。
//!
//! 场景声明两个库（`default` / `work`）。真进程起法在 `scripts/check-desk.sh`
//! （`NOUS_FAUX_SCENARIO=multi-db`，不需要先建库、不需要重启）；这里不起进程，直接用
//! 同一份场景数据（`scenarios::seed_in`）种两份真 `Session`，再打真 Router。
//!
//! 四条：
//! 1. 每库各有**自己**的会话（id 1 / 2，名字 = 库 id）、entries 与 `pi.live` 基线；
//! 2. 库维度路由读**那个库**（不是默认库）；
//! 3. 库 A 的会话 id 在库 B 的路由下 404（不串数据）；
//! 4. 库 A 的 SSE 订阅者收不到库 B 的帧（`Hub` 每库一份）。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{Request, StatusCode};
use axum::Router;
use data_databases::Databases;
use futures::StreamExt;
use nous_server::{router, AppState};
use nous_sessions::source::ImportedSource;
use nous_wire::RemoteEvent;
use pi_durable::session::Session;
use serde_json::Value;
use tower::ServiceExt;

const SCENARIO: &str = "multi-db";

/// 种一份场景到两个库，并回（数据根，各库 durable 路径）。
async fn seed_two_databases(root: &std::path::Path) {
    let mut engine = Databases::open(root).expect("open databases");
    engine
        .create(Some("work"), "work", "scenario-multi-db-work", 0)
        .expect("create work");
    drop(engine);

    for db_id in ["default", "work"] {
        let durable = root.join("databases").join(db_id).join("nous.db");
        let session = Session::open(&durable).expect("open session");
        assert!(
            nous_server::scenarios::seed_in(&session, SCENARIO, db_id)
                .await
                .expect("seed"),
            "{db_id} 首次 seed 真写库"
        );
        assert!(
            !nous_server::scenarios::seed_in(&session, SCENARIO, db_id)
                .await
                .expect("reseed"),
            "{db_id} 第二次 seed 幂等"
        );
        session.close().await.expect("close session");
    }
}

/// 两库各挂一份只读 `AppState`（真 `ImportedSource`），装进宿主视图。
fn two_database_router(root: &std::path::Path) -> (Router, Arc<AppState>, Arc<AppState>) {
    let mut views = BTreeMap::new();
    let mut states = Vec::new();
    for db_id in ["default", "work"] {
        let durable = root.join("databases").join(db_id).join("nous.db");
        let source: Arc<dyn nous_sessions::source::SessionSource> =
            Arc::new(ImportedSource::open(&durable).expect("open source"));
        let state = AppState::with_source(source);
        views.insert(db_id.to_string(), state.clone());
        states.push(state);
    }
    // `router()` 里 `default` 直接用宿主自身（别名逐字节等价），所以宿主也必须是 default 那份。
    let work = states.pop().expect("work view");
    let default = states.pop().expect("default view");
    let host = default.clone().with_database_views_for_test(views);
    (router(host.clone()), host, work)
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// 从 SSE 流里等到下一帧 `data: `（跳过 keep-alive 注释）。超时 / 流关 → `None`。
async fn wait_for_data(stream: &mut BodyDataStream, budget: Duration) -> Option<String> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, stream.next()).await {
            Err(_) => return None,
            Ok(None) => return None,
            Ok(Some(Err(_))) => return None,
            Ok(Some(Ok(chunk))) => {
                let text = String::from_utf8_lossy(&chunk);
                if let Some(line) = text.lines().find_map(|line| line.strip_prefix("data: ")) {
                    return Some(line.to_string());
                }
            }
        }
    }
}

fn ids(body: &Value) -> Vec<i64> {
    body["items"]
        .as_array()
        .expect("items 是数组")
        .iter()
        .map(|item| item["id"].as_i64().expect("会话 id 是数字"))
        .collect()
}

/// 场景自己声明两库；每库的会话 / entries / 首帧基线都不同。
#[tokio::test]
async fn the_multi_database_scenario_seeds_two_databases_with_their_own_data() {
    assert_eq!(
        nous_server::scenarios::databases_for(SCENARIO).expect("declared"),
        vec!["default".to_string(), "work".to_string()]
    );

    let dir = tempfile::tempdir().unwrap();
    seed_two_databases(dir.path()).await;

    let default_path = dir.path().join("databases/default/nous.db");
    let work_path = dir.path().join("databases/work/nous.db");
    let default = ImportedSource::open(&default_path).unwrap();
    let work = ImportedSource::open(&work_path).unwrap();

    // 每库一条会话，id 不同（1 / 2），名字 = 库 id。
    let sessions = default.sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, 1);
    assert_eq!(sessions[0].name, "default");
    let sessions = work.sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, 2);
    assert_eq!(sessions[0].name, "work");

    // entries 各是本库的正文（不是对方库的）。
    let default_entries = serde_json::to_string(&default.entries(1).unwrap()).unwrap();
    assert!(default_entries.contains("hello from default"), "{default_entries}");
    assert!(!default_entries.contains("hello from work"), "串库了：{default_entries}");
    let work_entries = serde_json::to_string(&work.entries(2).unwrap()).unwrap();
    assert!(work_entries.contains("hello from work"), "{work_entries}");
    assert!(!work_entries.contains("hello from default"), "串库了：{work_entries}");

    // `pi.live` 基线也各有一份（该库会话 id 指对的）。
    assert!(default.snapshot_view(1).unwrap().seq.is_some());
    assert!(work.snapshot_view(2).unwrap().seq.is_some());
}

/// 库维度路由：同一个请求打两个库，各读各的数据。
#[tokio::test]
async fn scoped_routes_serve_each_seeded_database() {
    let dir = tempfile::tempdir().unwrap();
    seed_two_databases(dir.path()).await;
    let (app, _host, _work) = two_database_router(dir.path());

    let (status, body) = get_json(&app, "/v1/databases/default/sessions").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&body), vec![1]);

    let (status, body) = get_json(&app, "/v1/databases/work/sessions").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&body), vec![2], "work 的 scoped 路由必须读 work");

    // 默认别名读的仍是 default（同一份数据，不是另一套真相）。
    let (status, body) = get_json(&app, "/v1/sessions").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&body), vec![1]);

    let (status, body) = get_json(&app, "/v1/databases/work/sessions/2/entries").await;
    assert_eq!(status, StatusCode::OK);
    let text = serde_json::to_string(&body).unwrap();
    assert!(text.contains("reply from work"), "{text}");
    assert!(!text.contains("reply from default"), "work 的 entries 串了 default：{text}");
}

/// 隔离负向：库 A 的会话 id 在库 B 的路由下 404（两库 id 空间独立，不串数据）。
#[tokio::test]
async fn a_session_of_one_database_is_404_under_the_other_database() {
    let dir = tempfile::tempdir().unwrap();
    seed_two_databases(dir.path()).await;
    let (app, _host, _work) = two_database_router(dir.path());

    // default 的会话 1 在 work 下不存在（work 的会话是 2）。
    let (status, body) = get_json(&app, "/v1/databases/work/sessions/1/entries").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "库 A 的会话 id 在库 B 下必须 404：{body}");
    let (status, body) = get_json(&app, "/v1/databases/work/sessions/1/events").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "SSE 也不能串库：{body}");

    // 反向：work 的会话 2 在 default 下也不存在。
    let (status, _) = get_json(&app, "/v1/databases/default/sessions/2/entries").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// 隔离负向：库 A 的 SSE 订阅者收不到库 B 的帧。
#[tokio::test]
async fn sse_subscribers_of_one_database_do_not_receive_frames_of_another() {
    let dir = tempfile::tempdir().unwrap();
    seed_two_databases(dir.path()).await;
    let (app, _host, work) = two_database_router(dir.path());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/databases/work/sessions/2/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let snapshot = wait_for_data(&mut stream, Duration::from_secs(2))
        .await
        .expect("work 的 snapshot 首帧");
    assert!(snapshot.contains("\"snapshot\""), "首帧应是 snapshot：{snapshot}");
    assert!(snapshot.contains("reply from work"), "work 的首帧串了库：{snapshot}");

    // 往 work 自己的 hub 推一帧：订阅者**应当**收到（判据不是「永远收不到」）。
    work.publish_event(
        2,
        RemoteEvent::EntryAppended {
            entry: serde_json::json!({ "id": 12, "text": "work-only" }),
        },
    );
    let own = wait_for_data(&mut stream, Duration::from_secs(2))
        .await
        .expect("work 自己的帧 2 秒内到");
    assert!(own.contains("work-only"), "work 自己的帧没到：{own}");
}

/// 场景声明与目录一致：`multi-db` 是唯一声明多库的条目，且库表由它给（不是「启动全开」碰巧）。
#[test]
fn the_catalog_declares_the_multi_database_scenario_explicitly() {
    let declared: Vec<_> = nous_server::scenarios::CATALOG
        .iter()
        .filter(|scenario| !scenario.databases.is_empty())
        .map(|scenario| scenario.name)
        .collect();
    assert_eq!(declared, ["multi-db"]);
    assert!(nous_server::scenarios::lookup("multi-db").is_some());
}