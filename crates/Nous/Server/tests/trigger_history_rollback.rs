//! #107：发布历史 + 一键回滚。
//!
//! 历史来自 git log（不另建 journal），回滚 = `git checkout <commit> -- <name>/`
//! 后走既有整段发布。判据只打 HTTP 面：history 的形状、回滚后的盘上内容、同锚重放、
//! 404 / 409 两个错误语义，以及「回滚不碰面数据」。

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

fn manifest(name: &str, version: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "name": name,
        "version": version,
        "summary": "测试用触发器",
        "category": ["日常"],
        "binary": name,
        "params": [],
    }))
    .unwrap()
}

fn project(root: &Path, name: &str) {
    std::fs::create_dir_all(root.join(name).join("src")).unwrap();
    std::fs::write(root.join(name).join("nous.json"), manifest(name, "0.1.0") + "\n").unwrap();
    std::fs::write(
        root.join(name).join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(
        root.join(name).join("src/main.rs"),
        "fn main() { println!(\"{{\\\"fire\\\":false}}\"); }\n",
    )
    .unwrap();
}

fn set_version(root: &Path, name: &str, version: &str) {
    std::fs::write(root.join(name).join("nous.json"), manifest(name, version) + "\n").unwrap();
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
    assert_eq!(body["committed"], json!(true), "每次换版本都该有新提交：{body}");
    body
}

async fn history(app: &axum::Router, name: &str) -> Vec<Value> {
    let (status, body) = call(
        app,
        "GET",
        &format!("/v1/trigger-projects/history?name={name}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "history 要 200：{body}");
    body["history"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn history_lists_each_publish_newest_first() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    let app = app_with(&root);

    publish(&app, "daily-digest").await;
    set_version(&root, "daily-digest", "0.2.0");
    publish(&app, "daily-digest").await;

    let items = history(&app, "daily-digest").await;
    assert_eq!(items.len(), 2, "两版 = 两条：{items:?}");
    assert_eq!(items[0]["version"], json!("0.2.0"), "新在前：{items:?}");
    assert_eq!(items[1]["version"], json!("0.1.0"), "旧在后：{items:?}");
    for item in &items {
        assert_eq!(item["summary"], json!("测试用触发器"), "{item}");
        assert!(
            item["commit"].as_str().is_some_and(|hash| hash.len() >= 7),
            "每条要带 commit：{item}"
        );
        assert!(
            item["time"].as_str().is_some_and(|time| !time.is_empty()),
            "每条要带时间：{item}"
        );
        assert!(item["version"].is_string(), "{item}");
    }
}

#[tokio::test]
async fn rollback_restores_the_old_version_and_leaves_face_data_alone() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    let app = app_with(&root);

    publish(&app, "daily-digest").await;
    set_version(&root, "daily-digest", "0.2.0");
    publish(&app, "daily-digest").await;

    // 面数据：排序与类别不是内容版本的一部分，回滚一个字都不许动。
    std::fs::write(root.join("order.json"), "{\"v\":1,\"order\":[\"daily-digest\"]}\n").unwrap();
    std::fs::write(root.join("categories.json"), "[\"日常\"]\n").unwrap();

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/rollback",
        Some(json!({
            "name": "daily-digest",
            "toVersion": "0.1.0",
            "requestId": "rb-1",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rollback 要 200：{body}");
    assert_eq!(body["committed"], json!(true), "{body}");
    assert!(body["head"].as_str().is_some_and(|head| head.len() == 7), "{body}");
    assert_eq!(body["pushed"], Value::Null, "夹具没有远端：{body}");

    let restored: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("daily-digest/nous.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(restored["version"], json!("0.1.0"), "盘上内容要回到 v1");

    let items = history(&app, "daily-digest").await;
    assert_eq!(items.len(), 3, "回滚本身也是一次发布：{items:?}");
    assert_eq!(items[0]["version"], json!("0.1.0"), "新提交在最前：{items:?}");
    assert_eq!(
        std::fs::read_to_string(root.join("order.json")).unwrap(),
        "{\"v\":1,\"order\":[\"daily-digest\"]}\n",
        "回滚不重排 order.json"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("categories.json")).unwrap(),
        "[\"日常\"]\n",
        "回滚不动 categories.json"
    );
}

#[tokio::test]
async fn replaying_the_same_request_id_does_not_commit_again() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    let app = app_with(&root);

    publish(&app, "daily-digest").await;
    set_version(&root, "daily-digest", "0.2.0");
    publish(&app, "daily-digest").await;

    let body = json!({
        "name": "daily-digest",
        "toVersion": "0.1.0",
        "requestId": "rb-replay",
    });
    let (status, first) = call(
        &app,
        "POST",
        "/v1/trigger-projects/rollback",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let head = git(&root, &["rev-parse", "HEAD"]);

    let (status, replay) = call(
        &app,
        "POST",
        "/v1/trigger-projects/rollback",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "同锚重放也要 200：{replay}");
    assert_eq!(replay["committed"], json!(true), "回执说的是第一次那笔：{replay}");
    assert_eq!(
        replay["head"], first["head"],
        "重放不许把 head 挪走：{first} / {replay}"
    );
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head, "不许落第二条提交");
    assert_eq!(history(&app, "daily-digest").await.len(), 3, "历史也不许多一条");
}

#[tokio::test]
async fn unknown_version_is_404_and_a_publish_in_flight_blocks_rollback_with_409() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    let app = app_with(&root);
    publish(&app, "daily-digest").await;

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/rollback",
        Some(json!({
            "name": "daily-digest",
            "toVersion": "9.9.9",
            "requestId": "rb-missing",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "版本不存在要 404：{body}");

    // 正在编译的发布持有同名锁；此时打回滚必须是 409，不是排队等它跑完。
    let slow = root.join("slow-trigger");
    std::fs::create_dir_all(slow.join("src")).unwrap();
    std::fs::write(slow.join("nous.json"), manifest("slow-trigger", "0.1.0") + "\n").unwrap();
    std::fs::write(
        slow.join("Cargo.toml"),
        "[package]\nname = \"slow-trigger\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        slow.join("src/main.rs"),
        "fn main() { println!(\"{{\\\"fire\\\":false}}\"); }\n",
    )
    .unwrap();
    std::fs::write(
        slow.join("build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(2)); }\n",
    )
    .unwrap();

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
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/rollback",
        Some(json!({
            "name": "slow-trigger",
            "toVersion": "0.1.0",
            "requestId": "rb-concurrent",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "发布进行中要 409：{body}");
    let (publish_status, publish_body) = publishing.await.unwrap();
    assert_eq!(publish_status, StatusCode::OK, "在飞的那次照常完成：{publish_body}");
}