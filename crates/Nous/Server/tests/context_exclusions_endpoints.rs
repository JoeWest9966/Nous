//! #167：`POST /v1/sessions/:id/context/exclusions` 的公共接缝。
//!
//! 接缝是**真 Router + 临时 durable 库**：判据只读线上 JSON 与随后的 `/v1/entries`，
//! 不查私有函数、不断言内存状态。
//!
//! 票面逐条：
//!
//! 1. 成功 200 `{requestId, status:"done", entryId, entryIds}`；
//! 2. 同 `requestId` 重放**逐字节**等于第一次回执，且不新增 entry；
//! 3. 会话不存在 404；非法目标 / 工具组不闭合 400（`gaps` 给机器读）；忙时 409，不排队；
//! 4. 失败不留半成品（没有 `pi.context-edit` entry，也没有幂等锚）；
//! 5. 端点出现在 capabilities / `_routes` / openapi 三处（同一张注册表）；
//! 6. 老客户端面对加法字段不崩：未知字段原样透传（不加 `deny_unknown_fields`）。
//!
//! 判据名带 `ctx167_` 前缀。

mod common;

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{DocumentContent, Storage, StorageWrite};
use nous_server::{router, AppState, DurableCommands, ImportedSource};
use serde_json::{json, Value};
use tower::ServiceExt;

const CONVERSATION: i64 = 1;
/// `pi.live` 文档的固定 id：忙时场景里要回来把它改成空闲。
const LIVE: i64 = 90;

fn temp_db(tag: &str) -> PathBuf {
    // 每个测试独立目录（归档 gen 文件落在 db 同级，共用 /tmp 会并发写同一份）。
    let dir = std::env::temp_dir().join(format!(
        "nous-issue167-{tag}-{}-{}",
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

/// 一条会话、四段对话（其中 11 / 12 是同一个工具调用的两半）+ 一条别的会话的 entry。
async fn seed(path: &PathBuf) {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 10, "conversationId": CONVERSATION, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "one", "timestamp": 1_700_000_000_000i64 }]
                })),
                StorageWrite::Entry(json!({
                    "id": 11, "conversationId": CONVERSATION, "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant",
                        "content": [{ "type": "toolCall", "id": "call-1", "name": "bash", "arguments": {} }],
                        "stopReason": "toolUse"
                    }]
                })),
                StorageWrite::Entry(json!({
                    "id": 12, "conversationId": CONVERSATION, "kind": "pi.tool-result",
                    "model": [{ "role": "toolResult", "toolCallId": "call-1", "toolName": "bash", "content": [] }]
                })),
                StorageWrite::Entry(json!({
                    "id": 13, "conversationId": CONVERSATION, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "four", "timestamp": 1_700_000_001_000i64 }]
                })),
                // 上下文边界（pi.reset）与没有 `model` 的控制 entry：都不能当编辑目标。
                StorageWrite::Entry(json!({
                    "id": 14, "conversationId": CONVERSATION, "kind": "pi.reset",
                    "model": [{ "role": "user", "content": "handoff", "timestamp": 1_700_000_002_000i64 }]
                })),
                StorageWrite::Entry(json!({
                    "id": 15, "conversationId": CONVERSATION, "kind": "pi.system"
                })),
                StorageWrite::Entry(json!({
                    "id": 20, "conversationId": 2, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "other", "timestamp": 1 }]
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session.close().await.unwrap();
}

/// 让会话「忙」：`pi.live.run` 非 null（唯一口径，`submissions::admit` 的同一句）。
async fn make_busy(path: &PathBuf) {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: LIVE,
                record: pi_durable::harness::generation::live_record(LIVE, CONVERSATION),
                content: DocumentContent::Base {
                    version: 0,
                    value: json!({ "run": { "taskId": 70, "inputs": [], "turns": 1 } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session.close().await.unwrap();
}

/// 一轮收尾：`run` 置空。
async fn make_idle(path: &PathBuf) {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![StorageWrite::DocumentChange {
                id: LIVE,
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({ "run": Value::Null }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session.close().await.unwrap();
}

fn service(path: &PathBuf) -> Router {
    let commands = DurableCommands::open(path).unwrap();
    router(AppState::durable_with_commands(
        ImportedSource::open(path).unwrap(),
        commands,
    ))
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

const PATH: &str = "/v1/sessions/1/context/exclusions";

/// 库里 `pi.context-edit` 的条数（审计面的唯一真相，不看内存）。
async fn edit_entries(app: &Router) -> Vec<Value> {
    let (status, body) = call(app, "GET", "/v1/sessions/1/entries?kind=pi.context-edit", None).await;
    assert_eq!(status, StatusCode::OK, "entries 200：{body}");
    body["items"].as_array().cloned().unwrap_or_default()
}

fn exclude(ids: &[i64], request_id: &str) -> Value {
    json!({ "action": "exclude", "entryIds": ids, "requestId": request_id })
}

#[tokio::test]
async fn ctx167_exclude_is_200_and_a_replay_is_byte_identical() {
    let path = temp_db("exclude");
    seed(&path).await;
    let app = service(&path);

    let (status, receipt) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::OK, "exclude 200：{receipt}");
    assert_eq!(receipt["requestId"], json!("r1"));
    assert_eq!(receipt["status"], json!("done"));
    assert_eq!(receipt["entryIds"], json!([10]));
    let entry_id = receipt["entryId"].as_i64().expect("回执带新增 entry 的 id");
    assert_ne!(entry_id, 0, "有状态变化就必须铸 entry");

    let edits = edit_entries(&app).await;
    assert_eq!(edits.len(), 1, "一次请求一条 pi.context-edit：{edits:?}");
    assert_eq!(edits[0]["id"], json!(entry_id));
    assert_eq!(edits[0]["kind"], json!("pi.context-edit"));
    assert!(
        edits[0].get("model").is_none(),
        "审计 entry 没有 model：{}",
        edits[0]
    );

    // 幂等：同 requestId 重放，逐字节相同且不新增 entry。
    let (status, replay) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::OK, "重放也是 200：{replay}");
    assert_eq!(
        serde_json::to_vec(&replay).unwrap(),
        serde_json::to_vec(&receipt).unwrap(),
        "重放逐字节等于第一次回执"
    );
    assert_eq!(edit_entries(&app).await.len(), 1, "重放不新增 entry");
}

#[tokio::test]
async fn ctx167_restore_comes_back_from_the_library_not_from_the_client() {
    let path = temp_db("restore");
    seed(&path).await;
    let app = service(&path);

    let (status, _) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::OK);
    // 客户端只回传 action + 目标：内容由引擎从库里取（#163 的三条约束之一）。
    let (status, receipt) = call(
        &app,
        "POST",
        PATH,
        Some(json!({ "action": "restore", "entryIds": [10], "requestId": "r2" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore 200：{receipt}");
    assert_eq!(receipt["entryIds"], json!([10]));

    let edits = edit_entries(&app).await;
    assert_eq!(edits.len(), 2, "restore 也是一条 pi.context-edit：{edits:?}");
    // 回包体不带 `edits`（那是 entry 正文，不是回执）：按回执给的 entryId 从公共读口取那一行。
    let restore_entry = receipt["entryId"].as_i64().expect("restore 铸了 entry");
    let storage = Storage::open_read_only(&path).unwrap();
    let (record, _) = storage
        .entry_in_conversation(CONVERSATION, restore_entry)
        .unwrap()
        .expect("restore entry 在库里");
    assert_eq!(
        record["edits"],
        json!([{
            "action": "replace",
            "target": 10,
            "messages": [{ "role": "user", "content": "one", "timestamp": 1_700_000_000_000i64 }],
        }]),
        "replace 的 messages 是库里那份原始 model（逐字节）"
    );

    // 读面同源：被 restore 的目标回到 `false` / `null`。
    let (_, entries) = call(&app, "GET", "/v1/sessions/1/entries", None).await;
    let target = entries["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == json!(10))
        .expect("目标还在 items 里");
    assert_eq!(target["contextExcluded"], json!(false));
    assert_eq!(target["contextExcludedBy"], Value::Null);
}

#[tokio::test]
async fn ctx167_bad_bodies_and_foreign_targets_are_400_without_half_products() {
    let path = temp_db("bad");
    seed(&path).await;
    let app = service(&path);

    for (case, body) in [
        ("空 body", None),
        ("action 不封闭", Some(json!({ "action": "drop", "entryIds": [10], "requestId": "r" }))),
        ("缺 requestId", Some(json!({ "action": "exclude", "entryIds": [10] }))),
        (
            "requestId 是空白",
            Some(json!({ "action": "exclude", "entryIds": [10], "requestId": "   " })),
        ),
        ("entryIds 空数组", Some(exclude(&[], "r"))),
        ("entryIds 不是数组", Some(json!({ "action": "exclude", "entryIds": 10, "requestId": "r" }))),
        ("目标是别的会话的 entry", Some(exclude(&[20], "r"))),
        ("目标不存在", Some(exclude(&[999], "r"))),
        ("目标是上下文边界", Some(exclude(&[14], "r"))),
        ("目标没有 model", Some(exclude(&[15], "r"))),
    ] {
        let (status, body) = call(&app, "POST", PATH, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case} 应 400：{body}");
        assert!(
            body["error"].is_string(),
            "{case} 的 400 要有 {{error}}：{body}"
        );
    }

    assert!(
        edit_entries(&app).await.is_empty(),
        "被拒的请求一条 entry 都不许留"
    );
    // 负向哨兵：失败若先写了幂等锚，下面这条同 requestId 的真请求会被「重放」成空回执。
    let (status, receipt) = call(&app, "POST", PATH, Some(exclude(&[10], "r"))).await;
    assert_eq!(status, StatusCode::OK, "同 requestId 的真请求仍能落地：{receipt}");
    assert_eq!(receipt["entryIds"], json!([10]));
}

#[tokio::test]
async fn ctx167_a_half_selected_tool_group_lists_the_missing_entry() {
    let path = temp_db("gaps");
    seed(&path).await;
    let app = service(&path);

    // 11 / 12 是同一个 toolCall（call-1）的两半，只选 11 → 400 + 机器可读的 gaps。
    let (status, body) = call(&app, "POST", PATH, Some(exclude(&[11], "r1"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "工具组不闭合 400：{body}");
    assert!(body["error"].is_string(), "仍然带人话 error：{body}");
    assert_eq!(
        body["gaps"],
        json!([{ "callId": "call-1", "selectedEntryId": 11, "missingEntryId": 12 }]),
        "缺哪一半必须结构化给出（Desk 与判据都解析它）：{body}"
    );
    assert!(
        edit_entries(&app).await.is_empty(),
        "不闭合的批量不落任何 entry"
    );

    // 两半一起选 → 通过；回执按升序规范顺序。
    let (status, receipt) = call(&app, "POST", PATH, Some(exclude(&[12, 11], "r2"))).await;
    assert_eq!(status, StatusCode::OK, "同组两半一起选 200：{receipt}");
    assert_eq!(receipt["entryIds"], json!([11, 12]));
}

#[tokio::test]
async fn ctx167_a_missing_session_is_404() {
    let path = temp_db("missing");
    seed(&path).await;
    let app = service(&path);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/sessions/999/context/exclusions",
        Some(exclude(&[10], "r1")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "会话不存在 404：{body}");
    assert!(body["error"].is_string());
}

#[tokio::test]
async fn ctx167_a_busy_session_is_409_and_nothing_is_written() {
    let path = temp_db("busy");
    seed(&path).await;
    make_busy(&path).await;
    let app = service(&path);

    let (status, body) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "忙时 409 不排队：{body}");
    assert!(body["error"].is_string(), "409 带 {{error}}：{body}");
    assert!(
        edit_entries(&app).await.is_empty(),
        "忙时被拒的请求不落 entry"
    );

    // 负向哨兵：忙时若先写了幂等锚，空下来之后这条同 requestId 的真请求会被「重放」成
    // 空回执（entryIds 为空 / entryId 为 0），这条断言必红。
    make_idle(&path).await;
    let reopened = service(&path);
    let (status, receipt) = call(&reopened, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::OK, "空下来之后同 requestId 能落地：{receipt}");
    assert_eq!(receipt["entryIds"], json!([10]));
    assert_ne!(receipt["entryId"], json!(0), "真请求必须铸 entry");
    assert_eq!(edit_entries(&reopened).await.len(), 1);
}

#[tokio::test]
async fn ctx167_unknown_request_fields_are_ignored() {
    let path = temp_db("additive");
    seed(&path).await;
    let app = service(&path);

    // 加法字段：老引擎（或新客户端）多带一个键不许崩（不加 `deny_unknown_fields`）。
    let (status, receipt) = call(
        &app,
        "POST",
        PATH,
        Some(json!({
            "action": "exclude",
            "entryIds": [10],
            "requestId": "r1",
            "clientHint": { "why": "too long" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "未知字段被忽略：{receipt}");
    assert_eq!(receipt["entryIds"], json!([10]));
}

#[tokio::test]
async fn ctx167_the_endpoint_is_declared_in_capabilities_routes_and_openapi() {
    let path = temp_db("declared");
    seed(&path).await;
    let app = service(&path);

    let (_, capabilities) = call(&app, "GET", "/v1/capabilities", None).await;
    let sessions = capabilities["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["name"] == json!("Sessions"))
        .expect("capabilities 有 Sessions");
    let endpoints = sessions["endpoints"].as_array().unwrap();
    assert!(
        endpoints
            .iter()
            .any(|endpoint| endpoint == "POST /v1/sessions/:id/context/exclusions"),
        "capabilities 含新端点：{endpoints:?}"
    );

    let (_, routes) = call(&app, "GET", "/v1/_routes", None).await;
    let route = routes["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|route| route["path"] == json!("/v1/sessions/:id/context/exclusions"))
        .expect("_routes 含新端点");
    assert_eq!(route["method"], json!("POST"));
    assert_eq!(route["module"], json!("Sessions"));

    let (_, openapi) = call(&app, "GET", "/v1/openapi.json", None).await;
    assert!(
        openapi["paths"]
            .get("/v1/sessions/:id/context/exclusions")
            .is_some(),
        "openapi 含新端点：{}",
        openapi["paths"]
    );

    // 端点是真活的：同一份注册表挂上去之后，路径本身能接住请求（不是只声明不实现）。
    let (status, _) = call(&app, "POST", PATH, Some(exclude(&[10], "live"))).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn ctx167_a_read_only_assembly_refuses_the_write_with_409() {
    // 只读装配没有写者：写请求一律 409（不是 500），与其它写命令一致，且不顺手写库。
    let path = temp_db("read-only");
    seed(&path).await;
    let source = ImportedSource::open(&path).unwrap();
    let app = router(AppState::with_source(source));
    let (status, body) = call(&app, "POST", PATH, Some(exclude(&[10], "r1"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "只读装配 409：{body}");
    assert!(body["error"].is_string());

    // 只读装配不该顺手写东西：库里的 entry 数与 seed 时一致。
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: CONVERSATION,
                min_entry_id: None,
                max_entry_id: None,
                order: Some(pi_durable::ScanOrder::Ascending),
            },
            1000,
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(entries.items.len(), 6, "只读装配没有写出任何 entry");
}
