//! #168：context-edit 的 **SSE 面**（内核半边）与 Desk 对接判据。
//!
//! 接缝是**真 Router + 真 durable 库 + 真 HTTP SSE**：判据只读线上 JSON，不碰内存状态、
//! 不调私有函数。四条断言对应票面的四条：
//!
//! 1. `pi.context-edit` 落库后走**现有** `entry_appended`（不新增事件族），帧里 `edits` 完整；
//! 2. **一帧足够**：别的客户端拿这一帧里的 `edits` 就能算出与重连 `snapshot` 相同的灰态，
//!    不需要第二次 HTTP 去 `/v1/entries` 对账；
//! 3. 重连的 `snapshot` 是权威恢复面：目标带 `contextExcluded` / `contextExcludedBy`；
//! 4. 能力门是布尔：`agent.features.contextExclusions === true` 时入口开，缺省（老引擎）
//!    由客户端按 `false` 关 —— 这一格**必须是布尔**，否则 Desk 的 `Option<bool>` 解不出来。
//!
//! 合帧纪律（16 ms）不在本文件重写：`entry_appended` 不是增量帧，`coalesce` 只合并
//! `message_update`（`crates/Nous/Sessions/src/coalesce.rs`）。这里钉住最容易被写坏的那半：
//! **这条帧不许被攒起来、也不许和别的 entry 合并**（判据：一次 exclude 恰一帧、恰一条 entry）。
//!
//! ## 负向哨兵（2026-12-25 实测：下面这条变异让本文件变红）
//!
//! - 把 `project::entry_events` 的默认分支改成只带 `{id, kind}`（模拟「新事件族只带身份」）
//!   → 四条里三条红（`edits` / 一帧算灰态 / restore 的 `messages` 全丢）；
//!   能力门那条照旧绿（它不读帧，这是应该的）。
//!
//! 判据名带 `ctx168_` 前缀。

use std::path::PathBuf;
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{Request, StatusCode};
use axum::Router;
use futures::StreamExt;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{StorageWrite};
use nous_server::{router, AppState};
use serde_json::{json, Value};
use tower::ServiceExt;

const CONVERSATION: i64 = 1;
const PATH: &str = "/v1/sessions/1/context/exclusions";

fn temp_db(tag: &str) -> PathBuf {
    // 归档 / gen 文件落在 db 同级，每个测试独占目录。
    let dir = std::env::temp_dir().join(format!(
        "nous-issue168-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("nous.sqlite")
}

/// 会话 1：三条带 `model` 的 entry（10 user / 11 assistant / 12 user）。空闲（无 `pi.live`）。
async fn seed(path: &PathBuf) {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": CONVERSATION }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session
        .commit(
            vec![
                StorageWrite::Entry(json!({
                    "id": 10, "conversationId": CONVERSATION, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "one", "timestamp": 1_700_000_000_000i64 }],
                })),
                StorageWrite::Entry(json!({
                    "id": 11, "conversationId": CONVERSATION, "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "timestamp": 1_700_000_000_500i64,
                                "content": [{ "type": "text", "text": "two" }] }],
                })),
                StorageWrite::Entry(json!({
                    "id": 12, "conversationId": CONVERSATION, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "three", "timestamp": 1_700_000_001_000i64 }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session.close().await.unwrap();
}

/// 真进程的装配路径：`Session` 的 `CommitObserver` 挂到同一个 `Hub` 上，提交后帧立刻进 SSE。
fn service(path: &PathBuf) -> Router {
    router(AppState::durable(path).unwrap())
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

/// 开一条 SSE，返回（首帧 `snapshot`，流）。
async fn subscribe(app: &Router) -> (Value, BodyDataStream) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/sessions/1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "SSE 200");
    let mut stream = response.into_body().into_data_stream();
    let first = next_frame(&mut stream).await.expect("首帧 snapshot");
    assert_eq!(first["type"], json!("snapshot"), "首帧是快照：{first}");
    (first, stream)
}

async fn next_frame(stream: &mut BodyDataStream) -> Option<Value> {
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .ok()?
            .expect("流不该先关")
            .expect("块读得出来");
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data: ")) {
            return serde_json::from_str(data).expect("帧是 JSON");
        }
    }
}

/// 读到 `entry_appended`（`pi.context-edit`）为止的全部帧。
///
/// `snapshot` 之后的帧都收集起来：票面第 1 条要证明「**不新增事件族**」——
/// 所以断言的对象是「这期间出现的**全部**帧」，不是「我们挑出来的那一帧」。
async fn frames_until_edit(stream: &mut BodyDataStream) -> Vec<Value> {
    let mut frames = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let Some(frame) = next_frame(stream).await else {
            break;
        };
        let done = frame["type"] == json!("entry_appended")
            && frame["entry"]["kind"] == json!("pi.context-edit");
        frames.push(frame);
        if done {
            return frames;
        }
    }
    panic!("3 秒内没看到 pi.context-edit 的 entry_appended：{frames:#?}");
}

fn exclude(ids: &[i64], request_id: &str) -> Value {
    json!({ "action": "exclude", "entryIds": ids, "requestId": request_id })
}

fn restore(ids: &[i64], request_id: &str) -> Value {
    json!({ "action": "restore", "entryIds": ids, "requestId": request_id })
}

fn snapshot_entry<'a>(snapshot: &'a Value, id: i64) -> &'a Value {
    snapshot["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == json!(id))
        .unwrap_or_else(|| panic!("快照里没有 entry {id}：{}", snapshot["entries"]))
}

// ── 判据 1：现有帧、完整 edits、不新增事件族 ──────────────────────────

#[tokio::test]
async fn ctx168_the_exclusion_rides_the_existing_entry_appended_frame() {
    let path = temp_db("frame");
    seed(&path).await;
    let app = service(&path);

    let (_snapshot, mut stream) = subscribe(&app).await;
    let (status, receipt) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::OK, "exclude 200：{receipt}");

    let frames = frames_until_edit(&mut stream).await;
    // 不新增事件族：这一批只发了这一帧（幂等锚的文档写不产生帧）。
    assert_eq!(frames.len(), 1, "一次 exclude 恰一帧：{frames:#?}");
    let frame = &frames[0];
    assert_eq!(frame["type"], json!("entry_appended"));
    assert_eq!(frame["sessionId"], json!(CONVERSATION), "帧挂会话");
    assert!(frame["seq"].as_i64().unwrap_or(0) >= 1, "帧挂提交线 seq");
    // entry 是库里的**原始 record**：kind、edits 完整，没有 model 也没有投影字段。
    let entry = &frame["entry"];
    assert_eq!(entry["kind"], json!("pi.context-edit"));
    assert_eq!(entry["id"], receipt["entryId"], "帧里的 entryId 就是回执那条");
    assert_eq!(
        entry["edits"],
        json!([{ "action": "omit", "target": 10 }]),
        "帧内 edits 是完整数组：{entry}"
    );
    assert!(entry.get("model").is_none(), "审计 entry 没有 model：{entry}");
    assert!(
        entry.get("contextExcluded").is_none() && entry.get("text").is_none(),
        "entry_appended 不带 /v1/entries 的投影字段（重连看 snapshot）：{entry}"
    );
}

// ── 判据 2：一帧 = 与重连 snapshot 相同的灰态（无需第二次 HTTP）───────

#[tokio::test]
async fn ctx168_one_frame_paints_the_same_gray_state_as_a_reconnect() {
    let path = temp_db("oneframe");
    seed(&path).await;
    let app = service(&path);

    let (_snapshot, mut stream) = subscribe(&app).await;
    let (status, receipt) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::OK, "exclude 200：{receipt}");
    let frames = frames_until_edit(&mut stream).await;
    let frame = frames.last().expect("有帧");

    // 客户端只拿这一帧就能算出「谁被排除」：omit 的 target 集合。
    let live_excluded: Vec<i64> = frame["entry"]["edits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edit| edit["action"] == json!("omit"))
        .map(|edit| edit["target"].as_i64().unwrap())
        .collect();
    let live_by: i64 = frame["entry"]["id"].as_i64().unwrap();

    // 重连（丢掉旧流、重新开）：snapshot 是权威恢复面。
    drop(stream);
    let (snapshot, _reopened) = subscribe(&app).await;

    let snapshot_excluded: Vec<i64> = [10i64, 11, 12]
        .into_iter()
        .filter(|id| snapshot_entry(&snapshot, *id)["contextExcluded"] == json!(true))
        .collect();
    assert_eq!(
        snapshot_excluded, live_excluded,
        "一帧算出的排除集 == 重连快照的排除集（不需要第二次 HTTP）"
    );
    assert_eq!(snapshot_excluded, vec![10]);
    let projected = snapshot_entry(&snapshot, 10);
    assert_eq!(
        projected["contextExcludedBy"],
        json!(live_by),
        "快照的 contextExcludedBy 就是帧里那条审计 entry：{projected}"
    );

    // 恢复面同样带审计 entry（`pi.context-edit` 留在 entries 里，不藏）。快照 entries
    // 新的在前，所以它在最前面。
    let audit = snapshot["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["kind"] == json!("pi.context-edit"))
        .expect("审计 entry 在快照里");
    assert_eq!(audit["id"], json!(live_by));
}

// ── 判据 3：restore 帧带回原始 messages，重连后灰态清掉 ────────────────

#[tokio::test]
async fn ctx168_a_restore_frame_carries_the_original_messages_and_clears_the_gray_state() {
    let path = temp_db("restore");
    seed(&path).await;
    let app = service(&path);

    let (_snapshot, mut stream) = subscribe(&app).await;
    let (status, excluded) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::OK, "exclude 200：{excluded}");
    let _ = frames_until_edit(&mut stream).await;

    let (status, restored) = call(&app, "POST", PATH, Some(restore(&[10], "r2"))).await;
    assert_eq!(status, StatusCode::OK, "restore 200：{restored}");
    let frames = frames_until_edit(&mut stream).await;
    let frame = frames.last().expect("有帧");
    assert_eq!(frame["entry"]["kind"], json!("pi.context-edit"));
    assert_eq!(frame["entry"]["id"], restored["entryId"]);
    assert_eq!(
        frame["entry"]["edits"],
        json!([{
            "action": "replace",
            "target": 10,
            "messages": [{ "role": "user", "content": "one", "timestamp": 1_700_000_000_000i64 }],
        }]),
        "restore 的 replace 带引擎从库里读到的原始 model（逐字节）：{frame}"
    );

    drop(stream);
    let (snapshot, _reopened) = subscribe(&app).await;
    let target = snapshot_entry(&snapshot, 10);
    assert_eq!(
        target["contextExcluded"], json!(false),
        "restore 之后灰态清掉：{target}"
    );
    assert!(
        target["contextExcludedBy"].is_null(),
        "restore 之后不再指向审计 entry：{target}"
    );
    // 审计记录两条都在（append-only，不删历史）。
    let audits = snapshot["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.context-edit"))
        .count();
    assert_eq!(audits, 2, "exclude + restore 各留一条审计 entry");
}

// ── 判据 4：能力门是布尔，且与端点同源 ────────────────────────────────

#[tokio::test]
async fn ctx168_the_capability_gate_is_a_boolean_and_the_route_is_registered() {
    let path = temp_db("capability");
    seed(&path).await;
    let app = service(&path);

    let (status, capabilities) = call(&app, "GET", "/v1/capabilities", None).await;
    assert_eq!(status, StatusCode::OK);
    let gate = &capabilities["agent"]["features"]["contextExclusions"];
    assert_eq!(
        gate,
        &json!(true),
        "引擎实现了 → 入口开：{gate}"
    );
    assert!(
        gate.is_boolean(),
        "必须是布尔（Desk 读 Option<bool>；缺省 = 关，对象/字符串都不行）：{gate}"
    );

    // 能力门与端点同源：注册表里那条路由必须在，否则「声明 true 但打不通」。
    let (status, routes) = call(&app, "GET", "/v1/_routes", None).await;
    assert_eq!(status, StatusCode::OK);
    let declared = routes["routes"]
        .as_array()
        .map(|routes| {
            routes.iter().any(|route| {
                route["method"] == json!("POST") && route["path"] == json!("/v1/sessions/:id/context/exclusions")
            })
        })
        .unwrap_or_default();
    assert!(
        declared,
        "agent.features.contextExclusions=true 时端点必须在同一张注册表里：{routes}"
    );
}
