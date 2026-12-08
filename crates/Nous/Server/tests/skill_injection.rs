//! #83 判据：选中的技能正文进 `pi.system` 的 `sections.prompts`。
//!
//! 接缝：真 Router（HTTP 建会话 / 起轮 / 读 entries）+ 临时私库里的 SKILL.md。
//! 判据打的是字节级事实：两条技能各自独一无二的正文逐字出现在回放段里。

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use pi_durable::session::Session;
use nous_server::{router, AppState};
use serde_json::{json, Value};
use tower::ServiceExt;

const BODY_A: &str = "SKILL-ALPHA-SENTINEL-3f91c";
const BODY_B: &str = "SKILL-BETA-SENTINEL-82d4e";

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("nous-skill-inject-{tag}-{}-{:?}.sqlite", std::process::id(), std::thread::current().id()));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(serde_json::to_vec(&value).unwrap()),
            None => Body::empty(),
        }).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// 两条技能 + 一份 faux 装配的真 Router。技能的正文是独立字符串，重复时用名字数不出来。
async fn fixture(tag: &str, skills: &[&str]) -> (axum::Router, std::path::PathBuf, i64) {
    let db = temp_db(tag);
    // 合仓后只有一个内容根：技能住在 `<库根>/Skill`（未分类 = kind 根直下）。
    let library = std::env::temp_dir().join(format!("nous-skill-inject-lib-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = fs::remove_dir_all(&library);
    let root = library.join("Skill");
    for (dir, body) in [("alpha", BODY_A), ("beta", BODY_B)] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("SKILL.md"), format!("---\nname: {dir}\ndescription: {dir}\n---\n\n{body}\n")).unwrap();
    }
    std::env::set_var("NOUS_LIBRARY", &library);
    // 不挂 template：`Prompt/` 目录不建 —— 本票只验技能（#72 的模板注入已另有判据）。

    let session = Arc::new(Session::open(&db).unwrap());
    let provider = pi_ai::providers::faux::FauxProvider::new(
        // 一条会话可能起多轮（#160 D1 的判据起三轮）：脚本排队多条，多余的不会被消费。
        pi_ai::providers::faux::FauxScript::new()
            .with_text("ok")
            .with_text("ok")
            .with_text("ok")
            .with_text("ok"),
    );
    let tools: Arc<BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>>> = Arc::new(BTreeMap::new());
    let runtime = nous_server::runtime::assemble_with_provider(provider, tools, session.clone());
    let state = AppState::durable_with_commands(
        nous_server::ImportedSource::open(&db).unwrap(),
        nous_server::DurableCommands::with_session(session, pi_durable::session::ObserverRegistry::new()),
    // #70：messages 现在要求模型来源。给 #83 的旧夹具注入最小 faux catalog，
    // 让这些判据继续只验「技能注入」，不被模型解析挡掉。
    ).with_models(nous_server::runtime::faux_catalog()).with_runtime(Arc::new(runtime));
    let app = router(state);
    let (status, created) = call(&app, "POST", "/v1/sessions", Some(json!({"name": "", "skills": skills, "template": null}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    (app, root, created["id"].as_i64().unwrap())
}

/// 起一轮，等到 assistant entry 落库后读回放段（最后一条生效的 system 的 sections.prompts）。
async fn turn_prompts(app: &axum::Router, id: i64, request_id: &str) -> String {
    let (status, submitted) = call(app, "POST", &format!("/v1/sessions/{id}/messages"), Some(json!({"content": "hi", "requestId": request_id}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    for _ in 0..100 {
        let (status, body) = call(app, "GET", &format!("/v1/sessions/{id}/entries?system=1"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body["items"].as_array().is_some_and(|items| items.iter().any(|item| item["kind"] == json!("pi.assistant"))) {
            // #72 同款接缝：pi.system entry 的 model[0].sections.prompts。
            // 最后一条 system entry 就是本轮生效的那份（顺序稳定、覆盖式）。
            return body["items"].as_array().unwrap().iter()
                .rev()
                .find(|item| item["kind"] == json!("pi.system"))
                .and_then(|item| item["model"][0]["sections"]["prompts"].as_str())
                .unwrap_or_default()
                .to_string();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("轮次没落库");
}

#[tokio::test]
async fn selected_skill_bodies_are_replayed_in_the_system_prompt() {
    let (app, _root, id) = fixture("two", &["alpha", "beta"]).await;
    let prompts = turn_prompts(&app, id, "r1").await;
    assert!(prompts.contains(BODY_A), "判据 1a：系统提示词要含技能 alpha 独有正文，实测：{prompts}");
    assert!(prompts.contains(BODY_B), "判据 1b：系统提示词要含技能 beta 独有正文，实测：{prompts}");
}

#[tokio::test]
async fn the_same_selection_replays_byte_identical_sections_across_turns() {
    // 判据 2 + 哨兵：选择顺序故意打乱（beta 在前），按目录遍历会得到相反顺序。
    let (app, _root, id) = fixture("order", &["beta", "alpha"]).await;
    let first = turn_prompts(&app, id, "r2a").await;
    let second = turn_prompts(&app, id, "r2b").await;
    assert_eq!(first, second, "判据 2a：同一选择两轮逐字相同");
    let beta = first.find(BODY_B).expect("beta 正文应存在");
    let alpha = first.find(BODY_A).expect("alpha 正文应存在");
    assert!(beta < alpha, "判据 2b：顺序 = 选中顺序 beta → alpha，实测 {first}");
}

#[tokio::test]
async fn a_missing_skill_does_not_fail_the_turn_and_records_a_diagnostic() {
    let (app, root, id) = fixture("missing", &["alpha", "ghost"]).await;
    let prompts = turn_prompts(&app, id, "r3").await;
    assert!(prompts.contains(BODY_A), "还在的技能正文仍要注入：{prompts}");
    assert!(prompts.contains("skill: missing (ghost)"), "判据 3：缺技能要有诊断，实测：{prompts}");
    let _ = root;
}

#[tokio::test]
async fn skills_chosen_through_config_are_injected_on_the_next_turn() {
    let (app, _root, id) = fixture("via-config", &["alpha"]).await;
    let (status, body) = call(&app, "POST", &format!("/v1/sessions/{id}/config"), Some(json!({"skills": {"add": ["beta"]}}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["skills"], json!(["alpha", "beta"]), "{body}");
    let prompts = turn_prompts(&app, id, "r6").await;
    assert!(prompts.contains(BODY_A) && prompts.contains(BODY_B), "config 选的技能也要进提示词：{prompts}");
}

#[tokio::test]
async fn read_only_sessions_still_receive_skill_prompts() {
    let (app, _root, id) = fixture("readonly", &["alpha"]).await;
    let (status, body) = call(&app, "POST", &format!("/v1/sessions/{id}/config"), Some(json!({"readOnly": true}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["readOnly"], json!(true), "{body}");
    let prompts = turn_prompts(&app, id, "r5").await;
    assert!(prompts.contains(BODY_A), "技能是提示词，只读会话也要注入：{prompts}");
}

#[tokio::test]
async fn no_selected_skills_leaves_no_skill_block_in_the_system_prompt() {
    let (app, _root, id) = fixture("none", &[]).await;
    let prompts = turn_prompts(&app, id, "r4").await;
    assert!(!prompts.contains(BODY_A) && !prompts.contains(BODY_B), "判据 4：未选技能不该残留技能块：{prompts}");
    assert!(!prompts.contains("skill:"), "判据 4：未选技能也不该有技能诊断：{prompts}");
}

/// 起一轮，返回最后一条 `pi.system` entry 的 `sections`（有顺序，`preserve_order`）。
async fn turn_sections(app: &axum::Router, id: i64, request_id: &str) -> Value {
    // 等**这一轮**的 assistant（上一轮的 assistant 不算），否则会读到上一轮的 pi.system。
    let assistants = |body: &Value| {
        body["items"]
            .as_array()
            .map(|items| items.iter().filter(|item| item["kind"] == json!("pi.assistant")).count())
            .unwrap_or(0)
    };
    let (_, before) = call(app, "GET", &format!("/v1/sessions/{id}/entries?system=1"), None).await;
    let before = assistants(&before);
    // 上一轮还没落空闲时提交会被排进 inbox（那条路不再注入段表）：等会话空闲再发。
    for _ in 0..200 {
        let (_, listing) = call(app, "GET", "/v1/sessions", None).await;
        let busy = listing["items"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == json!(id)))
            .and_then(|item| item["busy"].as_bool())
            .unwrap_or(false);
        if !busy {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let (status, submitted) = call(app, "POST", &format!("/v1/sessions/{id}/messages"), Some(json!({"content": "hi", "requestId": request_id}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    for _ in 0..100 {
        let (status, body) = call(app, "GET", &format!("/v1/sessions/{id}/entries?system=1"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if assistants(&body) > before {
            // 生效段表 = 全部已提交 `pi.system` 的重放（不是最后一条的补丁）：`null` 补丁
            // 意味着「删掉这一段」，只看最后一条会把删除误读成「值是一个 null」。
            let items = body["items"].as_array().cloned().unwrap_or_default();
            let shown = pi_durable::session::system::replay_sections(&items);
            let mut map = serde_json::Map::new();
            for (key, text) in shown {
                map.insert(key, json!(text));
            }
            return Value::Object(map);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("轮次没落库");
}

/// #160 D1：agent `instructions`（`pi.agent.instructions`）的最终位置与优先级按上游 §7.4：
/// 扩展段 / 模板技能段之后，**最后**一段，带 `<instructions>` tag，换值只影响它自己。
#[tokio::test]
async fn d160_agent_instructions_is_the_last_tagged_section() {
    let (app, _root, id) = fixture("instructions", &["alpha"]).await;
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/sessions/{id}/config"),
        Some(json!({ "instructions": "Be terse." })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["instructions"], json!("Be terse."), "生效值回包：{body}");

    // 类型错整份拒（400），且不改已生效的值。
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/sessions/{id}/config"),
        Some(json!({ "instructions": 3 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let sections = turn_sections(&app, id, "d1").await;
    let keys: Vec<&String> = sections.as_object().expect("sections 是对象").keys().collect();
    assert_eq!(
        keys.last().map(|key| key.as_str()),
        Some("instructions"),
        "instructions 必须是最后一段：{sections}"
    );
    assert_eq!(
        sections["instructions"],
        json!("<instructions>\nBe terse.\n</instructions>"),
        "带 tag（`section()` 的默认）：{sections}"
    );
    // 模板 / 技能段在它前面，逐字还在（两段规则互不吞并）。
    let prompts = sections["prompts"].as_str().expect("技能段仍在");
    assert!(prompts.contains(BODY_A), "技能正文不被 instructions 吃掉：{sections}");

    // 改 instructions：只动这一段，且仍在最后。
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/sessions/{id}/config"),
        Some(json!({ "instructions": "Be brief." })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sections = turn_sections(&app, id, "d1b").await;
    assert_eq!(
        sections["instructions"],
        json!("<instructions>\nBe brief.\n</instructions>")
    );
    assert_eq!(
        sections.as_object().unwrap().keys().next_back().map(String::as_str),
        Some("instructions")
    );
    // 删掉 instructions（null）：段消失，扩展段照旧。
    let (status, body) = call(
        &app,
        "POST",
        &format!("/v1/sessions/{id}/config"),
        Some(json!({ "instructions": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sections = turn_sections(&app, id, "d1c").await;
    assert!(
        sections.get("instructions").is_none(),
        "null 之后段表里没有 instructions：{sections}"
    );
    assert!(sections["prompts"].as_str().is_some_and(|text| text.contains(BODY_A)));

    // `?system=1` 的 system 文本也一样带上 tag（同一份重放）。
    let (status, body) = call(&app, "GET", &format!("/v1/sessions/{id}/entries?system=1"), None).await;
    assert_eq!(status, StatusCode::OK);
    let replay = body["system"].as_str().unwrap_or_default();
    assert!(replay.contains(BODY_A), "system 里仍有技能正文：{replay}");
    assert!(!replay.contains("<instructions>"), "删掉后不该还在：{replay}");
}
