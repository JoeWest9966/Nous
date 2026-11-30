//! #108：沙箱试跑（`POST /v1/trigger-projects/test`）。
//!
//! 判据只打 HTTP 面 + 盘面事实：跑的是**工作区版**（不是 HEAD）、假事件与参数真的
//! 喂进 stdin、产物自己的退出码 / stderr 原样透出、试跑**不落盘 · 不提交 · 不开会话**、
//! 同名发布进行中 → 409 `stage:"lock"`、名字不存在 → 404。
//!
//! 夹具的 `main.rs` 一律**不引第三方 crate**：判据要能在没有 registry 缓存的机器上跑。

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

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

fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("triggers");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "t@e"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::write(root.join("README.md"), "init\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(&root, &["commit", "-qm", "init"]);
    (tmp, root)
}

fn app_with(root: &Path) -> axum::Router {
    let state = AppState::with_source(common::FakeSource::two_sessions())
        .with_repos_for_test("triggers", root);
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

fn manifest(name: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "name": name,
        "version": "0.1.0",
        "summary": "试跑用触发器",
        "category": ["日常"],
        "binary": name,
        "params": [],
    }))
    .unwrap()
}

/// 一个能编过的项目；`main_rs` 就是它的 `src/main.rs`。
fn project(root: &Path, name: &str, main_rs: &str) {
    std::fs::create_dir_all(root.join(name).join("src")).unwrap();
    std::fs::write(root.join(name).join("nous.json"), manifest(name) + "\n").unwrap();
    std::fs::write(
        root.join(name).join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(root.join(name).join("src/main.rs"), main_rs).unwrap();
}

fn commit_project(root: &Path, name: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", &format!("add {name}")]);
}

/// 工作区版（还没提交）—— 试跑的意义就在这里：HEAD 版已经过 cargo check 了。
const WORKSPACE_MAIN: &str = r#"fn main() {
    println!("{{\"fire\":true,\"reason\":\"workspace\"}}");
}
"#;

const HEAD_MAIN: &str = r#"fn main() {
    println!("{{\"fire\":false,\"reason\":\"head\"}}");
}
"#;

async fn test_call(app: &axum::Router, body: Value) -> (StatusCode, Value) {
    call(app, "POST", "/v1/trigger-projects/test", Some(body)).await
}

/// 判据 1：跑的是**工作区版**，不是 HEAD；且试跑**不落盘、不提交**。
#[tokio::test]
async fn runs_the_workspace_version_and_writes_nothing_back() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest", HEAD_MAIN);
    commit_project(&root, "daily-digest");
    let head_before = git(&root, &["rev-parse", "HEAD"]);

    // 改工作区，不提交 —— 这正是「发布前先试一下」要看的那个版本。
    std::fs::write(root.join("daily-digest/src/main.rs"), WORKSPACE_MAIN).unwrap();
    let app = app_with(&root);

    let (status, body) = test_call(
        &app,
        json!({ "name": "daily-digest", "event": {"type": "git.push"}, "params": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "试跑要 200：{body}");
    assert_eq!(body["ok"], json!(true), "编得过、跑得通：{body}");
    assert_eq!(body["exitCode"], json!(0), "{body}");
    assert!(
        body["stdout"].as_str().unwrap_or_default().contains("workspace"),
        "跑的必须是工作区版（HEAD 版打印的是 head）：{body}"
    );
    assert_eq!(body["result"]["fire"], json!(true), "result 是产物的结构化输出：{body}");
    assert_eq!(body["result"]["reason"], json!("workspace"), "{body}");
    assert!(
        body["elapsedMs"].as_i64().unwrap_or(-1) >= 0,
        "elapsedMs 必须是数字：{body}"
    );

    // 不提交、不写 index.json、不多出别的文件。
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head_before, "试跑不许落提交");
    assert!(
        !root.join("index.json").exists(),
        "试跑不许写 index.json（那是发布的事）"
    );
    let porcelain = git(&root, &["status", "--porcelain"]);
    assert_eq!(
        porcelain.trim(),
        "M daily-digest/src/main.rs",
        "试跑只该留下我自己改的那一处：{porcelain:?}"
    );
}

/// 判据 1b：项目属于 cargo workspace（`version.workspace = true`）时也要跑得起来。
///
/// 只复制项目目录的那种沙箱会在这里假红：`cargo` 找不到根 `Cargo.toml` / 兄弟成员。
/// 试跑必须把项目所在的 workspace 一起带进临时目录（发布走的是真 workspace，能过）。
#[tokio::test]
async fn a_workspace_inheriting_project_runs_with_its_workspace() {
    let (_tmp, root) = fixture();
    // 触发器私库根就是一个 workspace；成员是它下面的项目。
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
resolver = "2"
members = ["ws-trigger"]

[workspace.package]
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("ws-trigger/src")).unwrap();
    std::fs::write(
        root.join("ws-trigger/Cargo.toml"),
        r#"[package]
name = "ws-trigger"
version.workspace = true
edition.workspace = true
"#,
    )
    .unwrap();
    std::fs::write(root.join("ws-trigger/nous.json"), manifest("ws-trigger") + "\n").unwrap();
    std::fs::write(
        root.join("ws-trigger/src/main.rs"),
        "fn main() { println!(\"{{\\\"fire\\\":true,\\\"reason\\\":\\\"workspace-inherit\\\"}}\"); }\n",
    )
    .unwrap();
    commit_project(&root, "ws-trigger");
    let head_before = git(&root, &["rev-parse", "HEAD"]);
    let app = app_with(&root);

    let (status, body) = test_call(
        &app,
        json!({ "name": "ws-trigger", "event": {"type": "git.push"}, "params": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "试跑要 200：{body}");
    assert_eq!(body["ok"], json!(true), "workspace 继承也要编得过：{body}");
    assert_eq!(body["result"]["reason"], json!("workspace-inherit"), "{body}");
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head_before, "试跑不许落提交");
    assert!(
        !root.join("Cargo.lock").exists(),
        "cargo 写的 Cargo.lock 必须落在沙箱里，不许碰真 workspace"
    );
    assert_eq!(git(&root, &["status", "--porcelain"]).trim(), "", "试跑不许碰工作区");
}

/// 判据 2：假事件 + 参数真的喂进了 stdin（一行 JSON：`{event, params}`）。
#[tokio::test]
async fn feeds_the_event_and_params_on_stdin() {
    let (_tmp, root) = fixture();
    // 把 stdin 原样回显：回显的那一行就是 payload，正好能被 result 解析出来。
    project(
        &root,
        "echo-trigger",
        r#"use std::io::Read;

fn main() {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf).unwrap();
    println!("{}", buf.trim());
}
"#,
    );
    commit_project(&root, "echo-trigger");
    let app = app_with(&root);

    let (status, body) = test_call(
        &app,
        json!({
            "name": "echo-trigger",
            "event": {"type": "git.push", "repo": "nous", "commits": 2},
            "params": {"repo": "nous", "mode": "single-shot", "max_events": 10},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "试跑要 200：{body}");
    assert_eq!(body["ok"], json!(true), "{body}");
    assert_eq!(body["result"]["event"]["type"], json!("git.push"), "{body}");
    assert_eq!(body["result"]["event"]["commits"], json!(2), "{body}");
    assert_eq!(body["result"]["params"]["mode"], json!("single-shot"), "{body}");
    assert_eq!(body["result"]["params"]["max_events"], json!(10), "{body}");
    assert!(
        body["stderr"].as_str().unwrap_or_default().is_empty(),
        "干净的试跑不该有 stderr：{body}"
    );
}

/// 判据 3：产物自己失败 → stderr + 退出码原样透出，`ok:false`，**不提交**。
#[tokio::test]
async fn a_failing_artifact_returns_its_stderr_and_exit_code() {
    let (_tmp, root) = fixture();
    project(
        &root,
        "bad-params",
        r#"fn main() {
    eprintln!("参数校验失败：mode = \"singl-shot\"");
    std::process::exit(2);
}
"#,
    );
    commit_project(&root, "bad-params");
    let head_before = git(&root, &["rev-parse", "HEAD"]);
    let app = app_with(&root);

    let (status, body) = test_call(
        &app,
        json!({ "name": "bad-params", "event": {}, "params": {"mode": "singl-shot"} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "产物失败是结果、不是协议错：{body}");
    assert_eq!(body["ok"], json!(false), "{body}");
    assert_eq!(body["exitCode"], json!(2), "退出码原样透出：{body}");
    assert!(
        body["stderr"]
            .as_str()
            .unwrap_or_default()
            .contains("参数校验失败"),
        "stderr 原样透出：{body}"
    );
    assert_eq!(body["result"], Value::Null, "没输出就没有 result：{body}");
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head_before, "失败也不许提交");
}

/// 判据 4：沙箱 = 不碰真库、不开会话、不写 inbox。
#[tokio::test]
async fn runs_inside_a_sandbox_and_opens_no_session() {
    let (_tmp, root) = fixture();
    // 产物自己报告它看到的沙箱标记与库路径。
    project(
        &root,
        "env-probe",
        r#"fn main() {
    println!(
        "{{\"fire\":true,\"sandbox\":\"{}\",\"db\":\"{}\"}}",
        std::env::var("NOUS_TRIGGER_SANDBOX").unwrap_or_default(),
        std::env::var("NOUS_DB").unwrap_or_default(),
    );
}
"#,
    );
    commit_project(&root, "env-probe");
    let app = app_with(&root);

    let (_, before) = call(&app, "GET", "/v1/sessions", None).await;
    let sessions_before = before["items"].as_array().map(Vec::len).unwrap_or(0);
    assert!(sessions_before > 0, "夹具本来就该有会话：{before}");

    let (status, body) = test_call(&app, json!({ "name": "env-probe", "event": {}, "params": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], json!(true), "{body}");
    assert_eq!(
        body["result"]["sandbox"],
        json!("1"),
        "产物必须知道自己跑在沙箱里：{body}"
    );
    let db = body["result"]["db"].as_str().unwrap_or_default();
    assert!(
        db.contains("nous-trigger-test"),
        "NOUS_DB 要指到试跑的临时目录，不是真库：{db}"
    );
    assert!(!Path::new(db).exists(), "试跑收尾要把临时库清掉：{db}");

    let (_, after) = call(&app, "GET", "/v1/sessions", None).await;
    assert_eq!(
        after["items"].as_array().map(Vec::len).unwrap_or(0),
        sessions_before,
        "试跑不许开会话"
    );
}

/// 判据 5：名字不存在 → 404；params 形状不对 → 400（不编译、不跑）。
#[tokio::test]
async fn unknown_trigger_is_404_and_bad_params_is_400() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest", WORKSPACE_MAIN);
    commit_project(&root, "daily-digest");
    let app = app_with(&root);

    let (status, body) = test_call(&app, json!({ "name": "ghost", "event": {}, "params": {} })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "没有这个触发器要 404：{body}");

    let (status, body) = test_call(
        &app,
        json!({ "name": "daily-digest", "event": {}, "params": {"nested": {"a": 1}} }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "params 值只能是标量：{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("params"),
        "400 要说清是 params：{body}"
    );
}

/// 判据 6：同名触发器正在发布 → 409 + `stage:"lock"`（与 publish / rollback 同一把锁）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publish_in_flight_blocks_the_test_with_409() {
    let (_tmp, root) = fixture();
    project(
        &root,
        "slow-trigger",
        "fn main() { println!(\"{{\\\"fire\\\":false}}\"); }\n",
    );
    std::fs::write(
        root.join("slow-trigger/build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(2)); }\n",
    )
    .unwrap();
    commit_project(&root, "slow-trigger");
    let _ = std::fs::remove_dir_all(
        std::env::temp_dir().join("nous-trigger-build").join("slow-trigger"),
    );
    let app = app_with(&root);

    let publishing = {
        let app = app.clone();
        tokio::spawn(async move {
            call(
                &app,
                "POST",
                "/v1/trigger-projects/publish",
                Some(json!({ "name": "slow-trigger" })),
            )
            .await
        })
    };
    // 轮询到 cargo 真起跑（它一启动就建 target 目录），不用固定 sleep。
    let mut waited = 0;
    while !std::env::temp_dir()
        .join("nous-trigger-build")
        .join("slow-trigger")
        .is_dir()
    {
        assert!(waited < 20_000, "发布没进到 cargo 阶段（等了 {waited}ms）");
        tokio::time::sleep(Duration::from_millis(10)).await;
        waited += 10;
    }

    let (status, body) = test_call(
        &app,
        json!({ "name": "slow-trigger", "event": {}, "params": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "发布进行中要 409：{body}");
    assert_eq!(body["stage"], json!("lock"), "409 要带 stage=lock：{body}");

    let (publish_status, publish_body) = publishing.await.unwrap();
    assert_eq!(
        publish_status,
        StatusCode::OK,
        "在飞的那次照常完成：{publish_body}"
    );
}

/// 判据 7：端点登记在唯一注册表里（与 publish / rollback 平级）。
#[tokio::test]
async fn the_endpoint_shows_up_in_routes() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/_routes", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let hit = body["routes"]
        .as_array()
        .map(|routes| {
            routes.iter().any(|route| {
                route["path"] == json!("/v1/trigger-projects/test")
                    && route["method"] == json!("POST")
                    && route["module"] == json!("Trigger_Core")
            })
        })
        .unwrap_or(false);
    assert!(hit, "/v1/_routes 缺 POST /v1/trigger-projects/test：{body}");
}
