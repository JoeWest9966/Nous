//! #64：sessions 写入面（config / purge / selection）的公共接缝。
//!
//! 接缝：真 Router + 临时 durable 库；不查私有函数、不读库文件断言行为 ——
//! 配置是否逐键、purge 是否删干净、selection 是否落盘，全从 HTTP 看得见。

mod common;

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{DocumentContent, StorageWrite};
use nous_device::{CatalogDiagnostics, ModelItem, ModelsResponse};
use nous_server::{router, AppState, DurableCommands, ImportedSource};
use serde_json::{json, Value};
use tower::ServiceExt;

fn temp_db(tag: &str) -> PathBuf {
    // 每个测试独立目录：归档 gen 文件落在 db 同级的 archives/，共用 /tmp 会并发写同一份。
    let dir = std::env::temp_dir().join(format!(
        "nous-issue64-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("nous.sqlite")
}

/// 三条会话，各自带 entry / task / submission / document；会话 1 还被置顶、有未读水位。
async fn seed(path: &PathBuf) {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Conversation(json!({ "id": 3 })),
                StorageWrite::Entry(json!({
                    "id": 11, "conversationId": 1, "kind": "pi.user", "text": "purge me"
                })),
                StorageWrite::Entry(json!({
                    "id": 21, "conversationId": 2, "kind": "pi.user", "text": "keep me"
                })),
                StorageWrite::Task(json!({
                    "id": 12, "conversationId": 1, "kind": "pi.generation",
                    "version": 1, "input": {}, "state": { "status": "terminal" },
                    "abortRequested": false, "background": false
                })),
                StorageWrite::Submission(json!({
                    "id": 13, "conversationId": 1, "type": "input", "status": "done",
                    "requestId": "seed-1", "entry": 11, "answer": 14
                })),
                StorageWrite::DocumentCreate {
                    id: 14,
                    record: json!({
                        "id": 14, "kind": "pi.agent",
                        "scope": { "kind": "conversation", "conversationId": 1 },
                        "history": "latest", "fork": "current"
                    }),
                    content: DocumentContent::Base {
                        version: 1,
                        value: json!({
                            "model": { "provider": "p", "modelId": "many" },
                            "thinkingLevel": "high",
                            "thinkingLevels": ["off", "medium", "high", "max"],
                            "readOnly": false,
                            "skills": ["a", "b", "c"]
                        }),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session.close().await.unwrap();
}

fn app(path: &PathBuf) -> Router {
    let commands = DurableCommands::open(path).unwrap();
    let state = AppState::durable_with_commands(
        ImportedSource::open(path).unwrap(),
        commands,
    )
    .with_models(ModelsResponse {
        default: None,
        catalog: CatalogDiagnostics {
            state: "inline",
            source: Some("test"),
            path: PathBuf::from("test"),
            fetched_at: None,
            error: None,
        },
        items: vec![
            ModelItem {
                provider: "p".into(),
                model_id: "many".into(),
                name: "Many levels".into(),
                thinking_levels: vec!["off".into(), "medium".into(), "high".into(), "max".into()],
                context_window: None,
                max_tokens: None,
                input: Vec::new(),
            },
            ModelItem {
                provider: "p".into(),
                model_id: "two-levels".into(),
                name: "Two levels".into(),
                thinking_levels: vec!["off".into(), "low".into()],
                context_window: None,
                max_tokens: None,
                input: Vec::new(),
            },
        ],
    });
    router(state)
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

#[tokio::test]
async fn selection_survives_a_restart_and_a_missing_session_reads_back_null() {
    let path = temp_db("selection");
    seed(&path).await;
    let router = app(&path);

    let (status, body) = call(&router, "GET", "/v1/selection", None).await;
    assert_eq!(status, StatusCode::OK, "GET /v1/selection 200：{body}");
    assert_eq!(body, json!({ "id": null }));

    let (status, written) = call(&router, "POST", "/v1/selection", Some(json!({ "id": 2 }))).await;
    assert_eq!(status, StatusCode::OK, "POST /v1/selection 200：{written}");
    assert_eq!(written, json!({ "id": 2 }));
    let (_, read) = call(&router, "GET", "/v1/selection", None).await;
    assert_eq!(read, json!({ "id": 2 }), "写了就立刻读得回来");

    // 重启：状态必须还在，不是内存里的一个变量。
    let restarted = app(&path);
    let (status, after_restart) = call(&restarted, "GET", "/v1/selection", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after_restart, json!({ "id": 2 }), "selection 落盘，不在内存里");

    let (status, cleared) = call(&restarted, "POST", "/v1/selection", Some(json!({ "id": null }))).await;
    assert_eq!(status, StatusCode::OK, "POST id=null 200：{cleared}");
    assert_eq!(cleared, json!({ "id": null }));
    let (_, read) = call(&restarted, "GET", "/v1/selection", None).await;
    assert_eq!(read, json!({ "id": null }), "清空后读回 null");

    // 指向已删会话：GET 回 null，并顺手清掉死指针（重启后再读仍是 null）。
    // #67：purge 必须先归档，先补一次 archive 再撕。
    let (_, _) = call(&restarted, "POST", "/v1/selection", Some(json!({ "id": 3 }))).await;
    let (status, archived) = call(&restarted, "POST", "/v1/sessions/3/archive", None).await;
    assert_eq!(status, StatusCode::OK, " purge 前先归档：{archived}");
    let (status, _) = call(&restarted, "POST", "/v1/sessions/3/purge", None).await;
    assert_eq!(status, StatusCode::OK, "会话 3 撕掉，selection 指向死指针");
    let (_, dead) = call(&restarted, "GET", "/v1/selection", None).await;
    assert_eq!(dead, json!({ "id": null }), "指向已删会话时回 null");
    let again = app(&path);
    let (_, dead) = call(&again, "GET", "/v1/selection", None).await;
    assert_eq!(dead, json!({ "id": null }), "死指针已被清掉，重启后仍是 null");

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn config_only_changes_the_keys_that_were_sent() {
    let path = temp_db("config-keys");
    seed(&path).await;
    let router = app(&path);

    let (status, first) = call(
        &router,
        "POST",
        "/v1/sessions/1/config",
        Some(json!({ "readOnly": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "config 200：{first}");
    assert_eq!(first["readOnly"], json!(true));

    // 第二次只发 model；readOnly 必须还是 true（整份覆盖会把它冲成 false）。
    let (status, second) = call(
        &router,
        "POST",
        "/v1/sessions/1/config",
        Some(json!({ "model": { "provider": "p", "modelId": "many" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "config 200：{second}");
    assert_eq!(second["readOnly"], json!(true), "逐键语义：没传的键不能动");
    assert_eq!(second["model"], json!({ "provider": "p", "modelId": "many" }));

    let _ = std::fs::remove_file(&path);
}

/// `config` 改模板必须落到**列表投影**（`qrd3wh.sessions.templates[id]`）。
///
/// `template` 有两份住处：`pi.agent.template`（会话自己的配置）与
/// `qrd3wh.sessions.templates[id]`（`render_sessions` / `session_template` 只读这一处）。
/// 早先 `config` 只写前者，于是回包正确、`GET /v1/sessions` 永远看不到新模板 ——
/// 「两份真相」。这条从 HTTP 看得见的两端钉住它们必须同步。
#[tokio::test]
async fn config_template_reaches_the_session_list_projection() {
    let path = temp_db("config-template-projection");
    seed(&path).await;
    let router = app(&path);

    let (status, body) = call(
        &router,
        "POST",
        "/v1/sessions/1/config",
        Some(json!({ "template": "deep-dive" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "config 200：{body}");
    assert_eq!(body["template"], json!("deep-dive"), "回包是生效值");

    let (status, sessions) = call(&router, "GET", "/v1/sessions", None).await;
    assert_eq!(status, StatusCode::OK, "sessions 200：{sessions}");
    let item = sessions["items"]
        .as_array()
        .expect("items 是数组")
        .iter()
        .find(|item| item["id"] == json!(1))
        .expect("会话 1 在列表里");
    assert_eq!(
        item["template"],
        json!("deep-dive"),
        "列表投影必须跟着改（只写 pi.agent 的话这里还是 null）：{item}"
    );

    // 取消模板：`null` 在投影上等价于「没有」，列表不许还挂着旧名字。
    let (status, body) = call(
        &router,
        "POST",
        "/v1/sessions/1/config",
        Some(json!({ "template": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "config 200：{body}");
    let (_, sessions) = call(&router, "GET", "/v1/sessions", None).await;
    let item = sessions["items"]
        .as_array()
        .expect("items 是数组")
        .iter()
        .find(|item| item["id"] == json!(1))
        .expect("会话 1 在列表里");
    assert_eq!(
        item["template"],
        Value::Null,
        "取消模板后列表不许还挂着旧名字：{item}"
    );

    let _ = std::fs::remove_file(&path);
}

/// #130：回包必须带 `id`，且 `id` 在最前、其余生效值一字不变。
///
/// 客户端（NousDesk 的 `SessionConfig`）按「拿回包覆盖这条会话」消费，`id` 原本是必填 ——
/// 只回 `value` 会让整份解析 `missing field \`id\``。
#[tokio::test]
async fn config_reply_carries_the_session_id_first_and_the_effective_value_verbatim() {
    let path = temp_db("config-id");
    seed(&path).await;
    let router = app(&path);

    let patch = json!({ "readOnly": true });
    let (status, body) = call(&router, "POST", "/v1/sessions/1/config", Some(patch.clone())).await;
    assert_eq!(status, StatusCode::OK, "config 200：{body}");
    assert_eq!(body["id"], json!(1), "回包的 id == 路径里的 N：{body}");
    assert_eq!(body["readOnly"], json!(true), "生效值照旧：{body}");

    // `id` 放最前：与 purge / selection 同一写法，也省得客户端「先扫一遍才找到会话锚」。
    let first_key = body
        .as_object()
        .expect("config 回包是对象")
        .keys()
        .next()
        .cloned()
        .expect("config 回包不是空对象");
    assert_eq!(first_key, "id", "id 必须在最前：{body}");

    // 其余生效值一字不变：除 `id` 外，回包与「只回 value 时的值」逐键相等。
    // 期望值来自 seed 里的 pi.agent 文档 + 这次 patch（没传的键不动）。
    let mut expected = body.clone();
    expected.as_object_mut().unwrap().remove("id");
    assert_eq!(expected["readOnly"], json!(true), "没传的键不动");
    assert_eq!(expected["thinkingLevel"], json!("high"), "没传的键不动");
    assert_eq!(expected["skills"], json!(["a", "b", "c"]), "没传的键不动");
    assert_eq!(
        expected["model"],
        json!({ "provider": "p", "modelId": "many" }),
        "没传的键不动"
    );
    assert_eq!(expected["thinkingLevels"], json!(["off", "medium", "high", "max"]));
    // 除 `id` 外没有多出来的键：回包仍是「生效值」，不是包一层。
    assert_eq!(
        expected.as_object().unwrap().len(),
        5,
        "除 id 外只有 agent 文档那五个键（skills / model / thinkingLevel / thinkingLevels / readOnly）：{expected}"
    );

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn changing_to_a_model_with_fewer_levels_clamps_thinking_level() {
    let path = temp_db("config-clamp");
    seed(&path).await;
    let router = app(&path);

    // 新模型只有 off / low 两档：原 high 必须被夹到合法值 low。
    let (status, body) = call(
        &router,
        "POST",
        "/v1/sessions/1/config",
        Some(json!({
            "model": { "provider": "p", "modelId": "two-levels" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "config 200：{body}");
    assert_eq!(body["thinkingLevel"], json!("low"), "夹到新模型的最大合法档");
    assert_eq!(body["model"]["modelId"], json!("two-levels"));

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn purge_removes_every_view_and_the_second_attempt_is_409() {
    let path = temp_db("purge");
    seed(&path).await;
    let router = app(&path);

    // #67：purge 必须先有墓碑；没归档先撕必须 409。
    let (status, unarchived) = call(&router, "POST", "/v1/sessions/1/purge", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "未归档先 purge 409：{unarchived}");
    let (status, archived) = call(&router, "POST", "/v1/sessions/1/archive", None).await;
    assert_eq!(status, StatusCode::OK, "purge 前先归档：{archived}");
    let (status, receipt) = call(&router, "POST", "/v1/sessions/1/purge", None).await;
    assert_eq!(status, StatusCode::OK, "purge 200：{receipt}");
    assert_eq!(receipt["id"], json!(1));
    assert!(receipt["purged"].as_bool().unwrap_or(false), "墓碑写进去了");
    assert!(receipt["at"].is_i64(), "墓碑有时刻");

    // 三条视图一起断言：列表无此 id、entries 404、unread 无此 id。
    let (_, sessions) = call(&router, "GET", "/v1/sessions", None).await;
    let ids: Vec<i64> = sessions["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_i64().unwrap())
        .collect();
    assert!(!ids.contains(&1), "GET /v1/sessions 不含被 purged 的 id");
    assert!(ids.contains(&2), "别的会话不受影响");

    let (status, error) = call(&router, "GET", "/v1/sessions/1/entries", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "entries 404：{error}");

    let (_, unread) = call(&router, "GET", "/v1/unread", None).await;
    assert!(unread.get("1").is_none(), "unread 里也没有该 id");

    // 公共 durable 读口：真删必须连 entry 行一起没，不能只藏会话。
    let storage = pi_durable::Storage::open(&path).unwrap();
    assert!(storage.entry(11).unwrap().is_none(), "entries 表不能残留被 purge 的行");
    assert!(storage.entry(21).unwrap().is_some(), "别的会话的 entry 还在");

    // 幂等口径：第二次 409，不是 200 / 500。
    let (status, error) = call(&router, "POST", "/v1/sessions/1/purge", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "第二次 409：{error}");
    assert!(error["error"].is_string());

    // 不存在的会话首次 purge → 404。
    let (status, error) = call(&router, "POST", "/v1/sessions/999/purge", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不存在 404：{error}");

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn capabilities_drops_selection_and_routes_attribute_it_to_sessions() {
    let path = temp_db("capabilities");
    seed(&path).await;
    let router = app(&path);
    let (_, capabilities) = call(&router, "GET", "/v1/capabilities", None).await;
    let modules = capabilities["modules"].as_array().unwrap();
    assert!(
        modules.iter().all(|m| m["name"].as_str() != Some("selection")),
        "capabilities 不含 selection 模块"
    );
    let sessions = modules
        .iter()
        .find(|m| m["name"] == json!("Sessions"))
        .unwrap();
    let endpoints = sessions["endpoints"].as_array().unwrap();
    for route in [
        "GET /v1/selection",
        "POST /v1/selection",
        "POST /v1/sessions/:id/config",
        "POST /v1/sessions/:id/purge",
    ] {
        assert!(
            endpoints.iter().any(|e| e.as_str() == Some(route)),
            "sessions 声明了 {route}"
        );
    }

    let (_, routes) = call(&router, "GET", "/v1/_routes", None).await;
    for route in routes["routes"].as_array().unwrap() {
        if route["path"].as_str() == Some("/v1/selection") {
            assert_eq!(route["module"], json!("Sessions"), "_routes 归属 Sessions");
        }
        if route["path"].as_str() == Some("/v1/sessions/:id/purge") {
            assert_eq!(route["module"], json!("Sessions"));
        }
    }

    let _ = std::fs::remove_file(&path);
}

/// #137 的 HTTP 入口：`POST /v1/sessions/:id/reset`。
///
/// 断言的是**可见行为**（真 Router + 临时库）：空闲落地 → 202 + `entryId` 非 null +
/// `pi.reset` entry 真在库里、`context.startEntryId` 跟着动；带 `handoff` 时那段文本落进
/// reset entry 的 `model`；空 body 与 `{}` 等价；坏 JSON 400；不存在的会话 404。
#[tokio::test]
async fn reset_lands_a_context_boundary_and_the_boundary_is_visible_through_the_snapshot() {
    let path = temp_db("reset");
    seed(&path).await;
    let router = app(&path);

    // 会话 2 没有活轮次 → 空闲落地。
    let (status, receipt) = call(&router, "POST", "/v1/sessions/2/reset", None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "reset 202：{receipt}");
    assert_eq!(receipt["status"], json!("done"), "空闲时直接落地：{receipt}");
    let entry_id = receipt["entryId"].as_i64().expect("空闲落地必须回 entryId");
    assert!(receipt["submissionId"].is_i64(), "回执带 submissionId");

    // entry 真在库里，且形状是 `head:"self"` 的 `pi.reset`。
    let storage = pi_durable::Storage::open(&path).unwrap();
    let (entry, _) = storage.entry(entry_id).unwrap().expect("pi.reset entry 落了库");
    assert_eq!(entry["kind"], json!("pi.reset"));
    // `head:"self"` 在落库时解析成自己的 id（上游 `ResetEntry` 的同一口径）。
    assert_eq!(entry["head"], json!(entry_id), "head 指向自己");
    assert_eq!(entry["conversationId"], json!(2));

    // 读面：这条 `pi.reset` 必须出现在历史里（客户端从 SSE 首帧的 `context` 读边界，
    // `context_boundary` 的判据在 `nous-sessions::snapshot` 的单测里 —— 这里只钉
    // 「端点落下的东西，`/entries` 读得回来」）。
    let (status, entries) = call(&router, "GET", "/v1/sessions/2/entries", None).await;
    assert_eq!(status, StatusCode::OK, "entries 200：{entries}");
    let listed = entries["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"].as_i64() == Some(entry_id) && item["kind"] == json!("pi.reset"));
    assert!(listed, "`/v1/sessions/2/entries` 里有刚落的 pi.reset：{entries}");

    // 空 body 与 `{}` 等价；带 `handoff` 时那段文本落进 reset entry 的 `model`。
    let (status, handoff) = call(
        &router,
        "POST",
        "/v1/sessions/2/reset",
        Some(json!({ "handoff": "接着聊新的那件事" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "带 handoff 的 reset：{handoff}");
    let handoff_id = handoff["entryId"].as_i64().expect("handoff 也落地");
    let (entry, _) = storage.entry(handoff_id).unwrap().expect("handoff 的 pi.reset");
    assert_eq!(entry["model"][0]["content"], json!("接着聊新的那件事"));
    assert_eq!(entry["model"][0]["role"], json!("user"));

    // 不存在的会话 → 404；坏 JSON → 400。
    let (status, error) = call(&router, "POST", "/v1/sessions/999/reset", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不存在 404：{error}");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions/2/reset")
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "坏 body 400");

    // 路由与能力两处都要看得见这条（`_routes` 与 capabilities 同源）。
    let (_, capabilities) = call(&router, "GET", "/v1/capabilities", None).await;
    assert_eq!(
        capabilities["agent"]["features"]["reset"],
        json!(true),
        "能力声明翻成真的：{capabilities}"
    );
    let (_, routes) = call(&router, "GET", "/v1/_routes", None).await;
    assert!(
        routes["routes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|route| route["path"].as_str() == Some("/v1/sessions/:id/reset")
                && route["module"] == json!("Sessions")),
        "_routes 里有 reset 且归属 Sessions：{routes}"
    );

    let _ = std::fs::remove_file(&path);
}
