//! #117：引用面 —— 定义回包补 `templateRef` / `firesAllowedBy`，
//! 发布前与回滚前用**同一个函数**算「谁会坏」。
//!
//! 接缝（都是 HTTP 面，不打内部函数）：
//! - `GET /v1/trigger-projects` 的 `triggers[].templateRef` / `firesAllowedBy`；
//! - `GET /v1/trigger-projects/{name}/preflight` 的 `affected`（发布前：HEAD 的声明 vs 盘上）；
//! - `POST /v1/trigger-projects/rollback` 回包的 `affected`（回滚前：盘上的声明 vs 目标版本）。
//!
//! 判据的独立真相：`affected` 的期望值是**手写的**（哪个组合、为什么），不是拿被测函数
//! 再算一遍；盘上的 `preset.json`（组合）与 `nous.json`（参数声明）是两处不同的源。

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use pi_durable::session::{ObserverRegistry, Session};
use pi_durable::Storage;
use nous_server::{router, AppState};
use nous_store::Store as TriggerStore;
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

/// 触发器仓（git）+ 模板私库（组合段）+ 一个真 TriggerRuntime（定义行在库里）。
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    presets: PathBuf,
    trigger_db: PathBuf,
    durable_db: PathBuf,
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
    let trigger_db = tmp.path().join("triggers.db");
    let durable_db = tmp.path().join("durable.db");
    Fixture { _tmp: tmp, root, presets, trigger_db, durable_db }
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

/// 触发器工程：`nous.json` 的 `params[]` 就是参数声明（**只写盘，不提交**）。
fn write_project(fixture: &Fixture, name: &str, params: Value) {
    write_project_version(fixture, name, params, "0.1.0")
}

/// 同上，但换清单里的 `version`（回滚按 `version` 找提交）。
fn write_project_version(fixture: &Fixture, name: &str, params: Value, version: &str) {
    let dir = fixture.root.join(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let manifest = json!({
        "name": name,
        "version": version,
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

/// 一条空的 TriggerRuntime（定义行在 `triggers.db` 里，由 `POST /v1/triggers` 写）。
fn runtime(fixture: &Fixture) -> trigger_core::TriggerRuntime {
    let store = TriggerStore::open(&fixture.trigger_db).unwrap();
    let registry = ObserverRegistry::new();
    let durable = Arc::new(Session::with_observers(
        Storage::open(&fixture.durable_db).unwrap(),
        registry,
    ));
    let lookup: trigger_core::TemplateLookup = Arc::new(|_: &str| Some("hello".to_string()));
    trigger_core::TriggerRuntime::new(store, durable, lookup, None, None, fixture.durable_db.clone())
        .unwrap()
}

fn app(fixture: &Fixture) -> axum::Router {
    let state = AppState::with_source(common::FakeSource::two_sessions())
        .with_repos_for_test("triggers", &fixture.root)
        .with_combos_roots(fixture.presets.clone(), fixture.root.clone())
        .with_triggers(runtime(fixture));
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

async fn preflight(app: &axum::Router, name: &str) -> (StatusCode, Value) {
    call(
        app,
        "GET",
        &format!("/v1/trigger-projects/{name}/preflight"),
        None,
    )
    .await
}

fn affected_of(body: &Value) -> &Vec<Value> {
    body["affected"]
        .as_array()
        .unwrap_or_else(|| panic!("affected 不是数组：{body}"))
}

fn find_item<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["triggers"]
        .as_array()
        .unwrap_or_else(|| panic!("triggers 不是数组：{list}"))
        .iter()
        .find(|item| item["name"] == json!(name))
        .unwrap_or_else(|| panic!("清单里没有 {name}：{list}"))
}

/// `at` 是必填的 epoch 秒 —— 大多数判据的 v1 声明。
fn schema_at() -> Value {
    json!([{ "name": "at", "type": "epoch", "required": true }])
}

// ── 正向：清单回包带上 templateRef / firesAllowedBy ────────────────────────

#[tokio::test]
async fn list_reports_template_ref_and_fires_allowed_by_from_the_database() {
    let fixture = fixture();
    write_project(&fixture, "daily_digest", schema_at());
    let app = app(&fixture);

    // 清单是盘上的目录；两个新字段来自**库里的定义行**（同一 code），不是盘上猜的。
    let (status, body) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = find_item(&body, "daily_digest");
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
            "firesAllowedBy": [
                { "kind": "system", "id": "cron" },
                { "kind": "human", "id": "joe" }
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = find_item(&body, "daily_digest");
    assert_eq!(
        item["templateRef"],
        json!({ "kind": "preset", "ref": "nightly" }),
        "定义行的 template_ref 原样透出：{item}"
    );
    assert_eq!(
        item["firesAllowedBy"],
        json!(["system:cron", "human:joe"]),
        "点火许可名单按 `<kind>:<id>` 透出（顺序不变）：{item}"
    );

    // `/v1/triggers` 的观测条目也是定义回包：同两个字段、同一个来源。
    let (status, body) = call(&app, "GET", "/v1/triggers", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = body["triggers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["code"] == json!("daily_digest"))
        .unwrap_or_else(|| panic!("观测清单里没有 daily-digest：{body}"));
    assert_eq!(item["templateRef"], json!({ "kind": "preset", "ref": "nightly" }), "{item}");
    assert_eq!(item["firesAllowedBy"], json!(["system:cron", "human:joe"]), "{item}");
}

// ── 发布前：preflight 说谁会坏 ─────────────────────────────────────────────

#[tokio::test]
async fn preflight_lists_the_combos_a_new_schema_would_break() {
    let fixture = fixture();
    write_project(&fixture, "daily-digest", schema_at());
    let app = app(&fixture);
    publish(&app, "daily-digest").await;

    // 两个组合钉着它：一个传了 `tone`，一个只传 `at`。
    combo(&fixture, "morning", "daily-digest", json!({ "at": 1_800_000_000, "tone": "简洁" }));
    combo(&fixture, "evening", "daily-digest", json!({ "at": 1_800_000_000 }));

    // 盘上草稿（还没发布）：删掉 `at`，换成必填的 `mode`。发布就是制造坏参数的时刻。
    write_project(
        &fixture,
        "daily-digest",
        json!([{ "name": "mode", "type": "string", "required": true }]),
    );

    let (status, body) = preflight(&app, "daily-digest").await;
    assert_eq!(status, StatusCode::OK, "preflight 要 200：{body}");
    assert_eq!(body["name"], json!("daily-digest"), "{body}");

    let affected = affected_of(&body);
    assert_eq!(affected.len(), 2, "两个组合都会坏：{body}");
    // 顺序是组合名，不是盘面扫描顺序：判据不靠目录顺序。
    assert_eq!(affected[0]["combo"], json!("evening"), "{body}");
    assert_eq!(affected[1]["combo"], json!("morning"), "{body}");

    let evening = &affected[0];
    assert_eq!(evening["params"], json!({ "at": 1_800_000_000 }), "组合的参数原样回传：{body}");
    let reason = evening["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("mode"), "要说清缺哪个必填参数：{reason}");
    assert!(reason.contains("at"), "要说清哪个参数没了：{reason}");
    assert_eq!(
        reason, "参数「at」新版没有了；缺必填参数「mode」",
        "坏因的顺序 = 先「老参数没了」后「缺新的必填」：{reason}"
    );

    let morning = &affected[1];
    assert_eq!(
        morning["params"],
        json!({ "at": 1_800_000_000, "tone": "简洁" }),
        "原样回传，不裁剪：{body}"
    );
    let reason = morning["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("mode"), "{reason}");
    assert!(
        !reason.contains("tone"),
        "`tone` 两边都没声明 —— 那是这条组合本来就有的毛病，不是这次发布弄坏的：{reason}"
    );
}

#[tokio::test]
async fn preflight_is_empty_when_the_schema_only_grows_an_optional_param() {
    let fixture = fixture();
    write_project(&fixture, "daily-digest", schema_at());
    let app = app(&fixture);
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "at": 1_800_000_000 }));

    // 只加一个**有默认值**的参数：老组合照跑，没人坏。
    write_project(
        &fixture,
        "daily-digest",
        json!([
            { "name": "at", "type": "epoch", "required": true },
            { "name": "tone", "type": "string", "default": "简洁" }
        ]),
    );
    let (status, body) = preflight(&app, "daily-digest").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["affected"], json!([]), "没人的参数会坏：{body}");

}

/// 负向哨兵（对照组）：同一份组合，只把 `at` 的类型从 `epoch` 换成 `string` ——
/// 传着的值就不合格，`affected` 必须从空变成一条。没有这一条，「只加参数不坏人」
/// 可能只是判据在空转。
#[tokio::test]
async fn changing_a_param_type_does_break_the_combo_that_passes_it() {
    let fixture = fixture();
    write_project(&fixture, "daily-digest", schema_at());
    let app = app(&fixture);
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "at": 1_800_000_000 }));

    write_project(
        &fixture,
        "daily-digest",
        json!([{ "name": "at", "type": "string", "required": true }]),
    );
    let (status, body) = preflight(&app, "daily-digest").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let affected = affected_of(&body);
    assert_eq!(affected.len(), 1, "类型换了，传着的值就不合格：{body}");
    assert_eq!(affected[0]["combo"], json!("morning"), "{body}");
    assert!(
        affected[0]["reason"].as_str().unwrap_or_default().contains("at"),
        "{body}"
    );
}

#[tokio::test]
async fn preflight_reports_an_empty_list_when_nobody_pins_the_trigger() {
    let fixture = fixture();
    write_project(&fixture, "lonely", schema_at());
    let app = app(&fixture);
    publish(&app, "lonely").await;
    write_project(&fixture, "lonely", json!([]));

    let (status, body) = preflight(&app, "lonely").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["affected"], json!([]), "没人钉着它，不许 404 / null：{body}");
}

// ── 回滚：同一个函数，同一个形状 ──────────────────────────────────────────

/// 一版 v1（要 `at`）+ 一版 v2（要 `mode`），组合跟着 v2 传 `mode`。
/// 「v2 → v1」这个转变，发布前（preflight）与回滚（rollback）必须看到同一份 `affected`。
#[tokio::test]
async fn preflight_and_rollback_agree_on_the_same_affected_list() {
    let fixture = fixture();
    write_project(&fixture, "daily-digest", schema_at());
    let app = app(&fixture);
    publish(&app, "daily-digest").await;

    write_project_version(
        &fixture,
        "daily-digest",
        json!([{ "name": "mode", "type": "string", "required": true }]),
        "0.2.0",
    );
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "mode": "详细" }));

    // ① 发布前：盘上摆回 v1（HEAD 还是 v2）—— preflight 说的就是「v2 → v1」。
    let v1 = git(&fixture.root, &["show", "HEAD~1:daily-digest/nous.json"]);
    std::fs::write(fixture.root.join("daily-digest/nous.json"), v1).unwrap();
    let (status, preview) = preflight(&app, "daily-digest").await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert!(
        !affected_of(&preview).is_empty(),
        "这条判据不能空跑（v2 → v1 真的会坏一个组合）：{preview}"
    );

    // ② 回滚：盘上还是 v2，目标 v1 —— 同一个转变，同一个函数。
    let v2 = git(&fixture.root, &["show", "HEAD:daily-digest/nous.json"]);
    std::fs::write(fixture.root.join("daily-digest/nous.json"), v2).unwrap();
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
    assert_eq!(rollback["affected"][0]["combo"], json!("morning"), "{rollback}");
    assert_eq!(rollback["affected"][0]["params"], json!({ "mode": "详细" }), "{rollback}");
}

#[tokio::test]
async fn rollback_reports_affected_alongside_its_normal_receipt() {
    let fixture = fixture();
    write_project(&fixture, "daily-digest", schema_at());
    let app = app(&fixture);
    publish(&app, "daily-digest").await;
    write_project_version(
        &fixture,
        "daily-digest",
        json!([{ "name": "mode", "type": "string", "required": true }]),
        "0.2.0",
    );
    publish(&app, "daily-digest").await;
    combo(&fixture, "morning", "daily-digest", json!({ "mode": "详细" }));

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
    // 回执的形状一位没变（#107），只是多一个 `affected`。
    assert_eq!(body["committed"], json!(true), "{body}");
    assert!(body["head"].as_str().is_some_and(|head| head.len() == 7), "{body}");
    let affected = affected_of(&body);
    assert_eq!(affected.len(), 1, "morning 会坏：{body}");
    assert_eq!(affected[0]["combo"], json!("morning"), "{body}");
    assert_eq!(affected[0]["params"], json!({ "mode": "详细" }), "{body}");
    let reason = affected[0]["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("at"), "要说清回滚后缺哪个必填参数：{reason}");

    // 回滚是「制造坏参数」的那一刻：盘上真的回到 v1 了。
    let restored: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.root.join("daily-digest/nous.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(restored["params"][0]["name"], json!("at"), "盘上真的回去了：{restored}");
}

// ── 错误语义 ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn preflight_refuses_unknown_projects_and_unreadable_manifests() {
    let fixture = fixture();
    write_project(&fixture, "daily-digest", schema_at());
    let app = app(&fixture);

    let (status, body) = preflight(&app, "nobody-here").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不存在的工程要 404：{body}");

    // 盘上的清单坏了：清单读不出来就直说 400，不假装「没人坏」。
    std::fs::write(fixture.root.join("daily-digest/nous.json"), "{ 坏").unwrap();
    let (status, body) = preflight(&app, "daily-digest").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "坏清单要 400，不许空 200：{body}");

    // `params` 不是数组同理：判不了就别说没人坏。
    std::fs::write(
        fixture.root.join("daily-digest/nous.json"),
        "{\"name\":\"daily-digest\",\"version\":\"0.1.0\",\"summary\":\"x\",\"params\":{\"at\":1}}",
    )
    .unwrap();
    let (status, body) = preflight(&app, "daily-digest").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "params 不是数组 → 400：{body}");
}
