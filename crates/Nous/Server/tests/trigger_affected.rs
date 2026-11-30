//! #117：引用面 —— 定义回包补 `templateRef` / `firesAllowedBy`，
//! 发布前与回滚前用**同一个函数**算「谁会坏」。
//!
//! 接缝（都是 HTTP 面，不打内部函数）：
//! - `GET /v1/trigger-projects` 的 `triggers[].templateRef` / `firesAllowedBy`；
//! - `GET /v1/trigger-projects/{name}/preflight` 的 `affected`（发布前）；
//! - `POST /v1/trigger-projects/rollback` 回包的 `affected`（回滚前）。
//!
//! 判据的独立真相：`affected` 的期望值是**手写的**（哪个组合、哪个参数、为什么），
//! 不是拿被测函数再算一遍；盘上的 `preset.json` 与库里的触发器定义是两处不同的源。

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use nous_server::{router, AppState};
use serde_json::{json, Value};
use tower::ServiceExt;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// 触发器仓（git）+ 模板私库（组合段）两个根。
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    presets: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("triggers");
    let presets = tmp.path().join("presets");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&presets).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "t@e"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::write(root.join("README.md"), "init\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(&root, &["commit", "-qm", "init"]);
    Fixture { _tmp: tmp, root, presets }
}

/// 盘上的组合：`<presets>/Ultimate-Template/<name>/preset.json`。
fn combo(fixture: &Fixture, name: &str, trigger: &str, params: Value) {
    let dir = fixture.presets.join("Ultimate-Template").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let body = json!({
        "name": name,
        "summary": name,
        "spec": { "v": 1, "trigger": trigger, "params": params, "session": "scratch" },
    });
    std::fs::write(dir.join("preset.json"), serde_json::to_vec_pretty(&body).unwrap()).unwrap();
}

/// 触发器工程：`nous.json` 的 `params[]` 就是参数声明。
fn project(fixture: &Fixture, name: &str, params: Value) {
    let dir = fixture.root.join(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let manifest = json!({
        "name": name,
        "version": "0.1.0",
        "summary": "测试用触发器",
        "category": ["日常"],
        "binary": name,
        "params": params,
    });
    std::fs::write(
        dir.join("nous.json"),
        serde_json::to_string_pretty(&manifest).unwrap() + "\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("src/main.rs"),
        "fn main() { println!(\"{{\\\"fire\\\":false}}\"); }\n",
    )
    .unwrap();
}

fn app(fixture: &Fixture) -> axum::Router {
    let state = AppState::with_source(common::FakeSource::two_sessions())
        .with_repos_for_test("triggers", &fixture.root)
        .with_combos_roots(fixture.presets.clone(), fixture.root.clone());
    router(state)
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(serde_json::to_vec(&value).unwrap()),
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

async fn publish(app: &axum::Router, name: &str) -> Value {
    let (status, body) = call(
        app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "publish 要 200：{body}");
    body
}

fn find_item<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["triggers"]
        .as_array()
        .unwrap_or_else(|| panic!("triggers 不是数组：{list}"))
        .iter()
        .find(|item| item["name"] == json!(name))
        .unwrap_or_else(|| panic!("清单里没有 {name}：{list}"))
}

// ── 正向：清单回包带上 templateRef / firesAllowedBy ────────────────────────

#[tokio::test]
async fn list_reports_template_ref_and_fires_allowed_by_from_the_database() {
    let fixture = fixture();
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&fixture);

    // 清单是盘上的目录；两个新字段来自**库里的定义行**（同一 code），不是盘上猜的。
    let (status, body) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = find_item(&body, "daily-digest");
    assert!(
        item["templateRef"].is_null(),
        "库里还没有这条定义 → null，不猜：{item}"
    );
    assert_eq!(item["firesAllowedBy"], json!([]), "同上：{item}");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/triggers",
        Some(json!({
            "code": "daily_digest",
            "name": "每日摘要",
            "spec": { "spec_version": 1, "schedule": "0 8 * * *", "on": null },
            "templateRef": { "kind": "preset", "ref": "nightly" },
            "firesAllowedBy": [{ "kind": "system", "id": "cron" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = find_item(&body, "daily-digest");
    assert_eq!(
        item["templateRef"],
        json!({ "kind": "preset", "ref": "nightly" }),
        "定义行的 template_ref 原样透出：{item}"
    );
    assert_eq!(
        item["firesAllowedBy"],
        json!([{ "kind": "system", "id": "cron" }]),
        "点火许可名单原样透出（顺序不变）：{item}"
    );
}

// ── 发布前：preflight 说谁会坏 ─────────────────────────────────────────────

#[tokio::test]
async fn preflight_lists_the_combos_a_new_schema_would_break() {
    let fixture = fixture();
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&fixture);
    publish(&app, "daily-digest").await;

    // 两个组合钉着它：一个传了 `tone`（新版没有这个参数了），一个干净。
    combo(&fixture, "morning", "daily-digest", json!({ "at": 1_800_000_000, "tone": "简洁" }));
    combo(&fixture, "evening", "daily-digest", json!({ "at": 1_800_000_000 }));

    // 盘上草稿：删掉 `at`，加上 `mode`（必填）。发出去就是制造坏参数的时刻。
    let draft = json!([
        { "name": "mode", "type": "string", "required": true }
    ]);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "daily-digest", "params": draft })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "preflight 要 200：{body}");

    let affected = body["affected"]
        .as_array()
        .unwrap_or_else(|| panic!("affected 不是数组：{body}"));
    assert_eq!(affected.len(), 2, "两个组合都会坏：{body}");
    let morning = affected
        .iter()
        .find(|item| item["combo"] == json!("morning"))
        .unwrap_or_else(|| panic!("affected 里没有 morning：{body}"));
    assert_eq!(morning["params"], json!({ "at": 1_800_000_000, "tone": "简洁" }), "原样回传组合的参数：{body}");
    let reason = morning["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("mode"), "要说清缺哪个必填参数：{reason}");
    assert!(reason.contains("tone"), "要说清哪个参数没了：{reason}");

    let evening = affected
        .iter()
        .find(|item| item["combo"] == json!("evening"))
        .unwrap_or_else(|| panic!("affected 里没有 evening：{body}"));
    assert_eq!(evening["params"], json!({ "at": 1_800_000_000 }), "{body}");
    assert!(
        evening["reason"].as_str().unwrap_or_default().contains("mode"),
        "缺必填参数也算坏：{body}"
    );
}

#[tokio::test]
async fn preflight_is_empty_when_the_schema_only_grows_compatible_params() {
    let fixture = fixture();
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&fixture);
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "at": 1_800_000_000 }));

    // 只加一个**有默认值**的参数：老组合照跑，没人坏。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({
            "name": "daily-digest",
            "params": [
                { "name": "at", "type": "epoch", "required": true },
                { "name": "tone", "type": "string", "default": "简洁" }
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["affected"], json!([]), "没人的参数会坏：{body}");

    // 对照：把 `at` 改成必填以外的类型（epoch → string），值对不上也算坏。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({
            "name": "daily-digest",
            "params": [{ "name": "at", "type": "string", "required": true }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let affected = body["affected"].as_array().unwrap();
    assert_eq!(affected.len(), 1, "类型换了，传着的值就不合格：{body}");
    assert_eq!(affected[0]["combo"], json!("morning"), "{body}");
}

#[tokio::test]
async fn preflight_without_a_draft_compares_against_the_disk() {
    let fixture = fixture();
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&fixture);
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "at": 1_800_000_000, "tone": "简洁" }));

    // 不给草稿 = 拿盘上的 nous.json 跟 HEAD 那一版比（发布前的「这次发布会不会弄坏谁」）。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["affected"], json!([]), "盘上与 HEAD 一致 → 没人坏：{body}");

    // 真改了盘：删掉 `at` 换成 `mode`。
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "mode", "type": "string", "required": true }]),
    );
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let affected = body["affected"].as_array().unwrap();
    assert_eq!(affected.len(), 1, "morning 传的 tone 没了、mode 没给：{body}");
    assert_eq!(affected[0]["combo"], json!("morning"), "{body}");

    // 没有组合钉着它 → 空数组，不是 404 / null。
    let empty = fixture();
    project(
        &empty,
        "lonely",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&empty);
    publish(&app, "lonely").await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "lonely" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["affected"], json!([]), "没人钉着它：{body}");
}

// ── 回滚前：同一个函数，同一个形状 ────────────────────────────────────────

#[tokio::test]
async fn rollback_reports_the_same_affected_shape_before_it_commits() {
    let fixture = fixture();
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&fixture);
    publish(&app, "daily-digest").await;

    // 组合跟着新版参数走：v2 要 `mode`。
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "mode", "type": "string", "required": true }]),
    );
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "mode": "详细" }));

    // 回滚到 0.1.0（要 `at`）→ morning 传的 `mode` 会没了、`at` 也没给。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/rollback",
        Some(json!({
            "name": "daily-digest",
            "toVersion": "0.1.0",
            "requestId": "rb-affected",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rollback 要 200：{body}");
    let affected = body["affected"]
        .as_array()
        .unwrap_or_else(|| panic!("rollback 回包要带 affected：{body}"));
    assert_eq!(affected.len(), 1, "morning 会坏：{body}");
    assert_eq!(affected[0]["combo"], json!("morning"), "{body}");
    assert_eq!(affected[0]["params"], json!({ "mode": "详细" }), "组合的参数原样回传：{body}");
    let reason = affected[0]["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("at"), "要说清回滚后缺哪个必填参数：{reason}");

    // 回滚是「制造坏参数」的那一刻：盘上已经回到 v1，组合仍旧坏着。
    let restored: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.root.join("daily-digest/nous.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(restored["params"][0]["name"], json!("at"), "盘上真的回去了：{restored}");
}

#[tokio::test]
async fn preflight_and_rollback_agree_on_the_same_affected_list() {
    let fixture = fixture();
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&fixture);
    publish(&app, "daily-digest").await;
    let old: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.root.join("daily-digest/nous.json")).unwrap(),
    )
    .unwrap();

    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "mode", "type": "string", "required": true }]),
    );
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "mode": "详细", "extra": 1 }));

    // 发布前（拿旧版清单当草稿）与回滚（真的回到旧版）必须是**同一份**判定。
    let (status, preview) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "daily-digest", "params": old["params"].clone() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let (status, rollback) = call(
        &app,
        "POST",
        "/v1/trigger-projects/rollback",
        Some(json!({
            "name": "daily-digest",
            "toVersion": "0.1.0",
            "requestId": "rb-agree",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rollback}");
    assert_eq!(
        preview["affected"], rollback["affected"],
        "一处实现两个时刻：发布前说的和回滚说的必须一字不差\npreview={preview}\nrollback={rollback}"
    );
    assert!(
        !preview["affected"].as_array().unwrap().is_empty(),
        "这条判据不能空跑：{preview}"
    );
}

// ── 错误语义 ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn preflight_refuses_unknown_projects_and_broken_drafts() {
    let fixture = fixture();
    project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "epoch", "required": true }]),
    );
    let app = app(&fixture);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "nobody-here" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不存在的工程要 404：{body}");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "daily-digest", "params": { "at": 1 } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "params 不是数组 → 400：{body}");

    // 盘上的清单坏了又没给草稿：清单读不出来就直说 400，不假装「没人坏」。
    std::fs::write(fixture.root.join("daily-digest/nous.json"), "{ 坏").unwrap();
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/preflight",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "坏清单要 400，不许空 200：{body}");
}
