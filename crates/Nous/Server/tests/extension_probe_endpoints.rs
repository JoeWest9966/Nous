//! #111：探针端点的协议形状判据（不写库、不碰生产路径）。
//!
//! 404 未注册 / 422 legacy 待重写是**拒绝**，不是五步探针失败；
//! 这里用真 Router + 临时目录打 HTTP，不造子进程。

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use nous_server::{router, AppState};
use std::path::Path;
use std::process::Command;

mod common;

fn app_with_exts(root: &Path) -> Router {
    let mut config = library_extend::RuntimeConfig::new(root.join("exts"), root.join("artifacts"));
    config.db = None; // 探针只读
    let runtime = library_extend::Runtime::new(config);
    // 注册表只有 AdminStore 一处：probe 的 404 与 refs 同口径。
    let state = AppState::with_source(common::FakeSource::two_sessions())
        .with_ext(runtime)
        .with_ext_admin(root.join("exts"), root.join("data/extend-trash"));
    router(state)
}

fn workspace_root() -> std::path::PathBuf {
    let mut root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop();
    root.pop();
    root.pop();
    root
}

/// 造一份真 `exts-tool` 扩展（带 probe 句柄），不落任何库。
fn install_tool_sample(root: &Path) -> usize {
    let built = Command::new("cargo")
        .args(["build", "--quiet", "-p", "exts-tool", "--bin", "exts-tool"])
        .current_dir(workspace_root())
        .output()
        .expect("cargo build exts-tool");
    assert!(built.status.success(), "样例扩展编译失败：{}", String::from_utf8_lossy(&built.stderr));
    let binary = std::path::PathBuf::from(env!("CARGO_BIN_EXE_nous-app"))
        .parent().unwrap().join("exts-tool");
    assert!(binary.exists(), "exts-tool 二进制不存在：{}", binary.display());

    let exts = root.join("exts");
    let artifacts = root.join("artifacts");
    std::fs::create_dir_all(&exts).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::create_dir_all(root.join("probe")).unwrap();
    let ext = exts.join("tool");
    std::fs::create_dir_all(&ext).unwrap();
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(workspace_root().join("exts/tool/nous.json")).unwrap(),
    ).unwrap();
    std::fs::write(ext.join("nous.json"), manifest.to_string()).unwrap();
    let target = artifacts.join("exts-tool");
    std::fs::copy(&binary, &target).unwrap();
    let hash = String::from_utf8(
        Command::new("sha256sum").arg(&target).output().unwrap().stdout,
    ).unwrap().split_whitespace().next().unwrap().to_string();
    std::fs::write(artifacts.join("exts-tool.json"), json!({
        "hash": hash, "builtFrom": "t111", "buildMachine": "container",
        "protocol": 3, "triple": "x86_64-unknown-linux-gnu"
    }).to_string()).unwrap();
    1
}

/// 造一个握手就崩的 evil 扩展（复用 exts-evil 的 crash 模式）。
fn install_evil_sample(root: &Path) {
    let built = Command::new("cargo")
        .args(["build", "--quiet", "-p", "exts-evil", "--bin", "exts-evil"])
        .current_dir(workspace_root())
        .output()
        .expect("cargo build exts-evil");
    assert!(built.status.success(), "样例扩展编译失败：{}", String::from_utf8_lossy(&built.stderr));
    let binary = std::path::PathBuf::from(env!("CARGO_BIN_EXE_nous-app"))
        .parent().unwrap().join("exts-evil");
    assert!(binary.exists(), "exts-evil 二进制不存在：{}", binary.display());

    let exts = root.join("exts");
    let artifacts = root.join("artifacts");
    std::fs::create_dir_all(&exts).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();
    let ext = exts.join("evil");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(ext.join("nous.json"), json!({
        "name": "evil", "version": "0.1.0", "protocol": 3,
        "file": "exts-evil", "entry": "exts-evil",
        "sections": [{ "key": "evil", "tag": "evil" }],
        "handles": [], "summary": "#111 bad sample", "category": "sample"
    }).to_string()).unwrap();
    std::fs::write(ext.join("mode"), "exit-after-hello").unwrap();
    let target = artifacts.join("exts-evil");
    std::fs::copy(&binary, &target).unwrap();
    let hash = String::from_utf8(
        Command::new("sha256sum").arg(&target).output().unwrap().stdout,
    ).unwrap().split_whitespace().next().unwrap().to_string();
    std::fs::write(artifacts.join("exts-evil.json"), json!({
        "hash": hash, "builtFrom": "t111", "buildMachine": "container",
        "protocol": 3, "triple": "x86_64-unknown-linux-gnu"
    }).to_string()).unwrap();
}

fn app_with_probe(root: &Path) -> Router {
    let mut config = library_extend::RuntimeConfig::new(root.join("exts"), root.join("artifacts"));
    config.db = None;
    config.isolation.enabled = false;
    config.handles.insert(
        "probe".into(),
        library_extend::HandleValue::dir(root.join("probe")),
    );
    let runtime = library_extend::Runtime::new(config);
    let state = AppState::with_source(common::FakeSource::two_sessions())
        .with_ext(runtime)
        .with_ext_admin(root.join("exts"), root.join("data/extend-trash"));
    router(state)
}

fn alive(pid: u32) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let state = stat.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next());
    state.is_some_and(|ch| ch != 'Z')
}

async fn call(app: &Router, name: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/extensions/probe")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&json!({ "name": name })).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() };
    (status, value)
}

#[tokio::test]
async fn unregistered_extension_is_404_not_a_probe_failure() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("exts")).unwrap();
    let app = app_with_exts(tmp.path());

    let (status, body) = call(&app, "never-installed").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "未注册应是 404：{status} {body}");
}

#[tokio::test]
async fn good_extension_reports_five_green_steps_and_leaves_no_process() {
    let tmp = tempfile::tempdir().unwrap();
    install_tool_sample(tmp.path());
    let app = app_with_probe(tmp.path());

    let (status, body) = call(&app, "tool").await;
    assert_eq!(status, StatusCode::OK, "好扩展应 200：{status} {body}");
    assert_eq!(body["ok"], json!(true), "五步全绿：{body}");
    assert_eq!(body["steps"].as_array().unwrap().len(), 5, "五步都要出现：{body}");
    for expected in ["manifest", "spawn", "handshake", "invoke", "teardown"] {
        assert!(
            body["steps"].as_array().unwrap().iter().any(|s| s["step"] == json!(expected)),
            "缺步骤 {expected}：{body}"
        );
    }
    assert!(body["elapsedMs"].is_u64(), "elapsedMs 要有：{body}");

    // 探针进程退干净：读 /proc 看有没有残留 exts-tool 子进程。
    let out = Command::new("pgrep").args(["-f", "exts-tool"]).output().unwrap();
    let pids = String::from_utf8_lossy(&out.stdout);
    for pid in pids.split_whitespace() {
        if let Ok(pid) = pid.parse::<u32>() {
            assert!(!alive(pid), "探针留下孤儿进程 {pid}");
        }
    }
}

#[tokio::test]
async fn bad_extension_stops_at_the_failing_step_and_writes_no_db() {
    let tmp = tempfile::tempdir().unwrap();
    install_evil_sample(tmp.path());
    let db = tmp.path().join("nous.db");
    let plugins_db = tmp.path().join("nous-plugins.db");
    let app = app_with_probe(tmp.path());

    let (status, body) = call(&app, "evil").await;
    assert_eq!(status, StatusCode::OK, "探针失败不是 HTTP 错：{status} {body}");
    assert_eq!(body["ok"], json!(false), "坏扩展必须 ok:false：{body}");
    let steps = body["steps"].as_array().unwrap();
    assert!(steps.len() < 5, "失败即停，后续步骤不出现：{body}");
    assert!(!steps.last().unwrap()["ok"].as_bool().unwrap(), "末步必须红：{body}");
    assert!(
        steps.last().unwrap()["detail"].as_str().is_some_and(|s| !s.is_empty()),
        "detail 带错误原文：{body}"
    );
    assert!(!db.exists() && !plugins_db.exists(), "探针不写库：{body}");
}

/// 坏清单不是 404：它停在 manifest 步红（`200 {ok:false}`）。
#[tokio::test]
async fn broken_manifest_stops_at_manifest_step_not_404() {
    let tmp = tempfile::tempdir().unwrap();
    let ext = tmp.path().join("exts").join("broken");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(ext.join("nous.json"), "not json").unwrap();
    let app = app_with_exts(tmp.path());

    let (status, body) = call(&app, "broken").await;
    assert_eq!(status, StatusCode::OK, "坏清单不是 404：{status} {body}");
    assert_eq!(body["ok"], json!(false), "{body}");
    let steps = body["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1, "第一步失败即停：{body}");
    assert_eq!(steps[0]["step"], json!("manifest"), "{body}");
    assert_eq!(steps[0]["ok"], json!(false), "{body}");
    assert!(!steps[0]["detail"].as_str().unwrap().is_empty(), "{body}");
}

/// 名字直接拼扩展根：路径穿越要被挡在 404 之前（400），不是去读 `/etc`。
#[tokio::test]
async fn probe_rejects_path_traversal_names() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("exts")).unwrap();
    let app = app_with_exts(tmp.path());
    for name in ["../etc", "..", "a/b", ".hidden"] {
        let (status, body) = call(&app, name).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name} 必须 400：{status} {body}");
    }
}

#[tokio::test]
async fn legacy_js_extension_is_422_with_rewrite_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let ext = tmp.path().join("exts").join("legacy");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(
        ext.join("nous.json"),
        r#"{"name":"legacy","file":"index.js","sections":["preamble"]}"#,
    )
    .unwrap();
    let app = app_with_exts(tmp.path());

    let (status, body) = call(&app, "legacy").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "legacy 应是 4xx：{status} {body}");
    let text = body.to_string();
    assert!(text.contains("legacy-js"), "错误要带 legacy-js：{body}");
    assert!(text.contains("重写"), "错误要带待重写语义：{body}");
}
