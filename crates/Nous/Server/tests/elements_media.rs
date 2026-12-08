//! 包素材（`/v1/elements/{kind}/{id}/media*`）的 HTTP 形状：真 Router + 真 git 仓。
//!
//! 判据打在「Desktop 会怎么用」这条线上：清单 → 取一张 → 拿 ETag 做条件请求的素材；
//! 负向哨兵（组没有素材、包不在、名字出格、声明与实际不符）各自回该回的东西。

mod common;

use std::path::Path;
use std::process::Command;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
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
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

const PNG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// 一个已提交的元素库：`imagery` 组 → `robohash-robots` 包（声明 3 张，实际 3 张）；
/// 外加一个声明 9 张、实际 1 张的包（`consistent` 得是 false）。
fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Nous-Elements");
    std::fs::create_dir_all(root.join("groups")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    std::fs::create_dir_all(root.join("media/robohash-robots")).unwrap();
    std::fs::create_dir_all(root.join("media/short-set")).unwrap();
    std::fs::write(
        root.join("groups/imagery.json"),
        "{\n  \"id\": \"imagery\",\n  \"name\": \"图像集\",\n  \"packages\": [\"robohash-robots\", \"short-set\"]\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("packages/robohash-robots.json"),
        "{\n  \"id\": \"robohash-robots\",\n  \"name\": \"Robohash 机器人\",\n  \"kind\": \"imagery\",\n  \"media\": { \"count\": 3, \"format\": \"png\" },\n  \"license\": \"CC0-1.0\"\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("packages/short-set.json"),
        "{\n  \"id\": \"short-set\",\n  \"name\": \"少一张\",\n  \"kind\": \"imagery\",\n  \"media\": { \"count\": 9, \"format\": \"png\" }\n}\n",
    )
    .unwrap();
    for name in ["0000.png", "0001.png", "0002.png"] {
        std::fs::write(root.join("media/robohash-robots").join(name), PNG).unwrap();
    }
    std::fs::write(root.join("media/short-set/0000.png"), PNG).unwrap();
    // 藏起来的文件不进清单（编辑器临时文件不该算进「声明 N 实际 M」）。
    std::fs::write(root.join("media/robohash-robots/.DS_Store"), b"junk").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "t@e"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    (tmp, root)
}

fn app_with(root: &Path) -> Router {
    let state =
        AppState::with_source(common::FakeSource::two_sessions()).with_repos_for_test("elements", root);
    router(state)
}

async fn get_raw(app: &Router, uri: &str) -> (StatusCode, Vec<u8>, axum::http::HeaderMap) {
    let request =
        Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec(), headers)
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let (status, bytes, _) = get_raw(app, uri).await;
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn media_listing_reports_what_the_package_declares_and_what_is_on_disk() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    let (status, body) = get_json(&app, "/v1/elements/packages/robohash-robots/media").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "media");
    assert_eq!(body["id"], "robohash-robots");
    assert_eq!(body["declaredCount"], 3);
    assert_eq!(body["format"], "png");
    assert_eq!(body["consistent"], true);
    assert_eq!(body["pick"]["version"], 1);
    assert_eq!(body["pick"]["available"], true);
    let names: Vec<&str> =
        body["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["0000.png", "0001.png", "0002.png"], "按文件名排序，隐藏文件不进清单");
    assert_eq!(body["items"][0]["bytes"], PNG.len());
    assert_eq!(body["items"][0]["etag"].as_str().unwrap().len(), 64, "etag 是 sha256 hex");
}

#[tokio::test]
async fn a_short_or_absent_media_dir_is_reported_not_hidden() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    // 声明 9 张、实际 1 张：如实回 false，不把 9 改成 1。
    let (status, body) = get_json(&app, "/v1/elements/packages/short-set/media").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["declaredCount"], 9);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["consistent"], false);

    // 包在、但还没有 media 目录：空清单，不是 404，也不是错误。
    std::fs::write(
        root.join("packages/empty-set.json"),
        "{\n  \"id\": \"empty-set\",\n  \"name\": \"空集\",\n  \"kind\": \"imagery\"\n}\n",
    )
    .unwrap();
    let (status, body) = get_json(&app, "/v1/elements/packages/empty-set/media").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["pick"]["available"], false, "没有 media 块 = 挑不出图");
    assert_eq!(body["consistent"], false);
}

#[tokio::test]
async fn a_media_file_comes_back_as_bytes_with_its_etag() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    let (status, bytes, headers) =
        get_raw(&app, "/v1/elements/packages/robohash-robots/media/0001.png").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, PNG.to_vec());
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["content-length"], PNG.len().to_string());
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert!(headers["cache-control"].to_str().unwrap().contains("max-age=60"));
    let etag = headers["etag"].to_str().unwrap();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "ETag 带引号：{etag}");
    assert_eq!(etag.trim_matches('"').len(), 64);

    // 清单里那份 etag 与取图回包逐字节相等（客户端缓存键不分叉）。
    let (_, listing) = get_json(&app, "/v1/elements/packages/robohash-robots/media").await;
    let from_listing = listing["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "0001.png")
        .unwrap()["etag"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(from_listing, etag.trim_matches('"'));

    // 条件请求：带同一个 ETag 再来一次 → 304、无正文；带错的不认。
    let request = Request::builder()
        .method("GET")
        .uri("/v1/elements/packages/robohash-robots/media/0001.png")
        .header("if-none-match", etag)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty(), "304 不许带正文");

    let request = Request::builder()
        .method("GET")
        .uri("/v1/elements/packages/robohash-robots/media/0001.png")
        .header("if-none-match", "\"stale\"")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "ETag 不符照发整张");
}

#[tokio::test]
async fn negative_sentinels_are_explicit() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    // 组没有素材。
    let (status, body) = get_json(&app, "/v1/elements/groups/imagery/media").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body["error"].as_str().unwrap().contains("组没有素材"));

    // 包不存在 = 「没有这份包」，不是「没有这张素材」。
    let (status, body) = get_json(&app, "/v1/elements/packages/nope/media").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body["error"].as_str().unwrap().contains("包"));

    // 素材不存在。
    let (status, body) = get_json(&app, "/v1/elements/packages/robohash-robots/media/9999.png").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body["error"].as_str().unwrap().contains("素材"));

    // 名字出格：`..` 与隐藏文件都不收（路径穿越在这一层就挡住）。
    for name in ["..", ".hidden", "a%20b"] {
        let (status, body) =
            get_json(&app, &format!("/v1/elements/packages/robohash-robots/media/{name}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
    }

    // 未知类别照旧 400（复用 parse_kind 的语义，不在新端点另开一套）。
    let (status, _) = get_json(&app, "/v1/elements/skills/imagery/media").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn media_is_read_only_there_is_no_upload_route() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    // 只读：往素材目录 POST/PUT/DELETE 一律没有路由（404/405 都算「没有这回事」）。
    for method in ["POST", "PUT", "DELETE"] {
        let request = Request::builder()
            .method(method)
            .uri("/v1/elements/packages/robohash-robots/media/0004.png")
            .body(Body::from("x"))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert!(
            [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED].contains(&response.status()),
            "{method} 不该被接受：{}",
            response.status()
        );
    }
}
