//! #177 多库路由判据：scoped `/v1/databases/:db/*` + default 兼容别名 + 等价性 + 负向。
//!
//! 打真 Router（`tower::ServiceExt::oneshot`），不起端口。库状态用**轻量视图**
//! （`AppState::with_database_views_for_test`，真 `durable` / 假源）—— 测的是**路由**
//! 把请求送到哪个库，不需要为一套 `AssembledRuntime` 付代价。

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{Request, StatusCode};
use axum::Router;
use common::FakeSource;
use data_databases::Databases;
use futures::StreamExt;
use nous_server::{router, AppState};
use nous_wire::RemoteEvent;
use serde_json::{json, Value};
use tower::ServiceExt;

type NoRuntimes = BTreeMap<String, Arc<nous_server::databases::DatabaseRuntime>>;

async fn get(app: &Router, uri: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let (status, body) = get(app, uri).await;
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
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

/// 兼容别名必须是 scoped default 的**逐字节等价**（同一 handler、同一库解析）。
#[tokio::test]
async fn legacy_alias_is_byte_equal_to_scoped_default() {
    let app = router(AppState::with_source(FakeSource::two_sessions()));

    for (legacy, scoped) in [
        ("/v1/sessions", "/v1/databases/default/sessions"),
        (
            "/v1/sessions/1/entries",
            "/v1/databases/default/sessions/1/entries",
        ),
    ] {
        let (l_status, l_body) = get(&app, legacy).await;
        let (s_status, s_body) = get(&app, scoped).await;
        assert_eq!(l_status, s_status, "{legacy} vs {scoped} 状态码");
        assert_eq!(
            l_body, s_body,
            "{legacy} 与 {scoped} 的响应必须逐字节相等（钉住两套表面不漂移）"
        );
    }

    // SSE 首帧也必须逐字节相等（订阅在算快照之前做的这层语义不能分叉）。
    let open = |uri: &'static str| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let mut stream = response.into_body().into_data_stream();
            let first = wait_for_data(&mut stream, Duration::from_secs(2))
                .await
                .expect("SSE 首帧");
            (content_type, first)
        }
    };
    let legacy = open("/v1/sessions/1/events").await;
    let scoped = open("/v1/databases/default/sessions/1/events").await;
    assert_eq!(legacy.0, "text/event-stream");
    assert_eq!(legacy.0, scoped.0);
    assert_eq!(
        legacy.1, scoped.1,
        "SSE 首帧（snapshot）必须逐字节相等：{} vs {}",
        legacy.1, scoped.1
    );
}

/// `:db` 不存在 → 404，形状与现有 404 一致（`{error}`）。
#[tokio::test]
async fn an_unknown_database_is_404_with_the_error_shape() {
    let app = router(AppState::with_source(FakeSource::two_sessions()));
    let (status, body) = get_json(&app, "/v1/databases/ghost/sessions").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        body["error"].is_string(),
        "404 形状必须是 {{ error: string }}：{body}"
    );
}

/// 库在清单里、但还没打开（没 runtime）→ 503，不假装空数据。
#[tokio::test]
async fn a_known_but_unopened_database_is_503_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Databases::open(dir.path()).unwrap();
    engine.create(Some("work"), "工作", "create-1", 0).unwrap();
    let engine = Arc::new(Mutex::new(engine));

    // 空库表：default 由路由从宿主自身补一份；work 只在清单里、没有 runtime。
    let state = AppState::with_source(FakeSource::two_sessions()).with_databases(
        NoRuntimes::new(),
        engine,
        "default",
    );
    let app = router(state);

    let (status, body) = get_json(&app, "/v1/databases/work/sessions").await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "库打开中/不可用必须 503，不许装作空数据：{body}"
    );
    assert!(body["error"].is_string(), "503 形状 {{ error }}：{body}");
}

/// scoped 路由把请求送到**那个库**的 source（不是默认库）。
#[tokio::test]
async fn scoped_route_reads_the_addressed_database_not_the_default() {
    let work = Arc::new(FakeSource {
        sessions: vec![common::item(7, "work-seven")],
        ..Default::default()
    });
    let mut views = BTreeMap::new();
    views.insert("work".to_string(), AppState::with_source(work));
    let state =
        AppState::with_source(FakeSource::two_sessions()).with_database_views_for_test(views);
    let app = router(state);

    // 默认库看到的是 2 / 1。
    let (_, default_body) = get_json(&app, "/v1/sessions").await;
    let default_ids: Vec<i64> = default_body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_i64().unwrap())
        .collect();
    assert_eq!(default_ids, vec![2, 1]);

    // work 库看到的是 7。
    let (status, work_body) = get_json(&app, "/v1/databases/work/sessions").await;
    assert_eq!(status, StatusCode::OK);
    let work_ids: Vec<i64> = work_body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_i64().unwrap())
        .collect();
    assert_eq!(work_ids, vec![7], "scoped 路由必须读 work 库，不是默认库");
}

/// SSE 按库：库 A 的订阅者收不到库 B 的帧（最小隔离判据）。
#[tokio::test]
async fn sse_subscribers_only_receive_their_own_database_frames() {
    let default_state = AppState::with_source(FakeSource::two_sessions());
    let work_state = AppState::with_source(FakeSource::two_sessions());
    let mut views = BTreeMap::new();
    views.insert("work".to_string(), work_state.clone());
    let state = default_state.clone().with_database_views_for_test(views);
    let app = router(state);

    // 订阅默认库的 SSE，读掉 snapshot 首帧。
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/databases/default/sessions/1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let snapshot = wait_for_data(&mut stream, Duration::from_secs(2))
        .await
        .expect("snapshot 首帧");
    assert!(
        snapshot.contains("\"snapshot\""),
        "首帧应是 snapshot：{snapshot}"
    );

    // 往 work 库的 hub 推一帧：默认库订阅者不该看到（串库 = 红）。
    work_state.publish_event(
        1,
        RemoteEvent::EntryAppended {
            entry: json!({ "text": "work-only" }),
        },
    );
    assert!(
        wait_for_data(&mut stream, Duration::from_millis(300))
            .await
            .is_none(),
        "默认库订阅者收到了 work 库的帧（SSE 串库了）"
    );

    // 往默认库自己的 hub 推一帧：应当收到（判据不是「永远收不到」）。
    default_state.publish_event(
        1,
        RemoteEvent::EntryAppended {
            entry: json!({ "text": "default-own" }),
        },
    );
    let own = wait_for_data(&mut stream, Duration::from_secs(2))
        .await
        .expect("默认库自己的帧 2 秒内到");
    assert!(own.contains("default-own"), "默认库自己的帧没到：{own}");
}

/// capabilities `databases` 四位：未装配 → 全 false + 原因；装配 → 全 true。
#[tokio::test]
async fn capabilities_databases_gates_have_true_and_false_states() {
    // false 态：只读装配没有库清单引擎。
    let off = router(AppState::with_source(FakeSource::two_sessions()));
    let (status, body) = get_json(&off, "/v1/capabilities").await;
    assert_eq!(status, StatusCode::OK);
    for gate in ["list", "create", "rename", "delete"] {
        assert_eq!(
            body["databases"][gate]["enabled"],
            json!(false),
            "未装配 {gate} 必须 false：{body}"
        );
        assert!(
            body["databases"][gate]["reason"].is_string(),
            "false 的 {gate} 必须带原因：{body}"
        );
    }

    // true 态：宿主装上了库清单引擎。
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(Mutex::new(Databases::open(dir.path()).unwrap()));
    let on = router(
        AppState::with_source(FakeSource::two_sessions()).with_databases(
            NoRuntimes::new(),
            engine,
            "default",
        ),
    );
    let (status, body) = get_json(&on, "/v1/capabilities").await;
    assert_eq!(status, StatusCode::OK);
    for gate in ["list", "create", "rename", "delete"] {
        assert_eq!(
            body["databases"][gate]["enabled"],
            json!(true),
            "装配后 {gate} 必须 true：{body}"
        );
        assert!(
            body["databases"][gate].get("reason").is_none(),
            "true 的 {gate} 不该带 reason：{body}"
        );
    }
}
