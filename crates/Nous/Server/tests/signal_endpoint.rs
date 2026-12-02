//! #139（B2）的 HTTP 判据：`POST /v1/tasks/:id/signal` 把五种投递结果映射成回包。
//!
//! 接缝是真 Router + 临时 sqlite：先经 `TaskHost` 在同一个 `Session` 上种一条睡着的任务，
//! 再用 `DurableCommands` 起同一个库的 `AppState`，打端点看 `{result}` 与 HTTP 码。
//!
//! 端点内部用生产 `SystemClock`，所以种任务时把 `until` 放到极远（永不因时间过期），
//! 只让「已终态」这条走 `closed`。

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, TaskHost};
use pi_durable::session::{ObserverRegistry, Session};
use pi_durable::tasks::signals::{define_signal, SignalToken};
use pi_durable::tasks::TaskDefinition;
use pi_durable::{StorageWrite};
use nous_server::{router, AppState, DurableCommands};
use serde_json::{json, Value};
use tower::ServiceExt;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-139-signal-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
}

fn token() -> SignalToken {
    define_signal(
        "app.answer",
        1,
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
        }),
    )
    .unwrap()
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(body) => Body::from(serde_json::to_vec(&body).unwrap()),
            None => Body::empty(),
        })
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, body)
}

/// 在同一个 `Session` 上种一条 `pi.agent` 任务；`sleep` 为真时让它睡在 `app.answer/answer` 上。
/// 返回任务 id。
async fn seed_task(
    session: &Arc<Session>,
    clock: &Arc<ManualClock>,
    conversation: i64,
    sleep: bool,
) -> i64 {
    let host = TaskHost::new(session.clone(), clock.clone());
    let task = host
        .create(NewTask::new(conversation, "pi.agent", json!({ "phase": "ask" })))
        .await
        .unwrap();
    host.reserve(task.id, Some(&TaskDefinition::new("pi.agent", 1)), None)
        .await
        .unwrap();
    if sleep {
        let answer = token();
        host.sleep_signals(
            task.id,
            vec![answer.key("answer").unwrap()],
            // 生产 SystemClock 的 now 远小于它 → 永不因时间过期。
            Some(u64::MAX / 4),
            json!({ "phase": "answered" }),
        )
        .await
        .unwrap();
    }
    task.id
}

#[tokio::test]
async fn b2_signal_endpoint_maps_the_five_results() {
    let path = temp_db("five");
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 2 }))],
            Default::default(),
        )
        .await
        .unwrap();
    let clock = Arc::new(ManualClock::new(1_000));

    let sleeping = seed_task(&session, &clock, 2, true).await;
    let terminal = seed_task(&session, &clock, 2, false).await;
    // 让第二条任务终态。
    {
        let host = TaskHost::new(session.clone(), clock.clone());
        host.terminate(terminal, json!({ "status": "completed" }))
            .await
            .unwrap();
    }

    let registry = ObserverRegistry::new();
    let commands = DurableCommands::with_session(session.clone(), registry);
    let state = AppState::durable_with_commands(
        nous_server::ImportedSource::open(&path).unwrap(),
        commands,
    );
    let app = router(state);

    // delivered
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/tasks/{sleeping}/signal"),
        Some(json!({ "signal": "app.answer", "version": 1, "key": "answer", "value": { "text": "ok" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delivered：{body}");
    assert_eq!(body["result"], json!("delivered"));

    // duplicate（webhook 重试同一个 key）
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/tasks/{sleeping}/signal"),
        Some(json!({ "signal": "app.answer", "version": 1, "key": "answer", "value": { "text": "retry" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "duplicate：{body}");
    assert_eq!(body["result"], json!("duplicate"));

    // invalid（空 key）
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/tasks/{sleeping}/signal"),
        Some(json!({ "signal": "app.answer", "version": 1, "key": "", "value": { "text": "x" } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "invalid：{body}");
    assert_eq!(body["result"], json!("invalid"));

    // closed（任务已终态）
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/tasks/{terminal}/signal"),
        Some(json!({ "signal": "app.answer", "version": 1, "key": "answer", "value": { "text": "late" } })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "closed：{body}");
    assert_eq!(body["result"], json!("closed"));

    // not_found（不存在的任务）
    let (status, body) = call(
        &app,
        "POST",
        "/v1/tasks/999999/signal",
        Some(json!({ "signal": "app.answer", "version": 1, "key": "answer", "value": { "text": "x" } })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not_found：{body}");
    assert_eq!(body["result"], json!("not_found"));

    // 请求体不合法（名字带 /）是 400 的 error 域，不是某个 result。
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/tasks/{sleeping}/signal"),
        Some(json!({ "signal": "bad/name", "version": 1, "key": "answer", "value": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string(), "非法请求体走 {{error}}：{body}");

    drop(session);
}
