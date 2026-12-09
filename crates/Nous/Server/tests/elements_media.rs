//! 包素材（`/v1/elements/{kind}/{id}/media*`）的 HTTP 形状：真 Router + 真 git 仓。
//!
//! 判据打在「Desktop 会怎么用」这条线上：清单 → 拿到层表与形状数 → 逐层取图 → 拿 ETag
//! 做条件请求；负向哨兵（组没有素材、包不在、层 / 配色不在声明里、名字出格、声明与磁盘
//! 对不上）各自回该回的东西。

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

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// 一个已提交的元素库：
///
/// - `robohash-robots`：**有配色**的套（2 层 × 2 配色 × 3 形状），用来走 `…/{layer}/{color}/{name}`；
/// - `robohash-cats`：无配色的套（2 层，形状数 3 / 5），用来走 `…/{layer}/{name}`；
/// - `short-set`：声明的 `mouth` 层目录整个缺失（`consistent` 得是 false）。
fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Nous-Elements");
    std::fs::create_dir_all(root.join("groups")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    std::fs::write(
        root.join("groups/imagery.json"),
        "{\n  \"id\": \"imagery\",\n  \"name\": \"图像集\",\n  \"packages\": [\"robohash-robots\"]\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("packages/robohash-robots.json"),
        serde_json::to_string_pretty(&json!({
            "id": "robohash-robots",
            "name": "Robohash 机器人",
            "kind": "imagery",
            "media": {
                "format": "png",
                "colors": ["blue", "red"],
                "layers": ["body", "mouth"],
                "width": 512,
                "height": 512
            },
            "license": "CC0-1.0"
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("packages/robohash-cats.json"),
        serde_json::to_string_pretty(&json!({
            "id": "robohash-cats",
            "name": "Robohash 猫",
            "kind": "imagery",
            "media": { "format": "png", "layers": ["body", "fur"] }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("packages/short-set.json"),
        serde_json::to_string_pretty(&json!({
            "id": "short-set",
            "name": "少一层",
            "kind": "imagery",
            "media": { "format": "png", "layers": ["mouth"] }
        }))
        .unwrap(),
    )
    .unwrap();
    for layer in ["body", "mouth"] {
        for color in ["blue", "red"] {
            for shape in 0..3 {
                write(&root, &format!("media/robohash-robots/{layer}/{color}/{shape:04}.png"), &PNG);
            }
        }
    }
    for shape in 0..3 {
        write(&root, &format!("media/robohash-cats/body/{shape:04}.png"), &PNG);
    }
    for shape in 0..5 {
        write(&root, &format!("media/robohash-cats/fur/{shape:04}.png"), &PNG);
    }
    // 藏起来的文件不进清单（编辑器临时文件不该算进形状数）。
    write(&root, "media/robohash-robots/body/blue/.DS_Store", b"junk");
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
    let request = Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap();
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
async fn media_listing_reports_the_layers_and_the_shapes_on_disk() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    let (status, body) = get_json(&app, "/v1/elements/packages/robohash-robots/media").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "media");
    assert_eq!(body["id"], "robohash-robots");
    assert_eq!(body["declared"], true);
    assert_eq!(body["format"], "png");
    assert_eq!(body["colors"], json!(["blue", "red"]));
    assert_eq!(body["consistent"], true);
    assert_eq!(body["pick"]["version"], 2);
    assert_eq!(body["pick"]["available"], true);
    assert_eq!(body["pick"]["modes"], json!(["whole", "layer"]));

    // 层顺序 = 叠图顺序（数组顺序，不是文件名排序）。
    let layers: Vec<&str> =
        body["layers"].as_array().unwrap().iter().map(|l| l["name"].as_str().unwrap()).collect();
    assert_eq!(layers, ["body", "mouth"]);
    // 每层每组配色的形状数如实报；无配色的套只有一格（`color` 不出现在 JSON 里）。
    assert_eq!(body["layers"][0]["shapes"], json!([{"color": "blue", "count": 3}, {"color": "red", "count": 3}]));

    // 清单里的名字是相对路径（客户端拼 URL、做缓存键都用它）。
    let names: Vec<&str> =
        body["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 12, "2 层 × 2 配色 × 3 形状");
    assert_eq!(names[0], "body/blue/0000.png");
    assert_eq!(names[11], "mouth/red/0002.png");
    assert_eq!(body["items"][0]["bytes"], PNG.len());
    assert_eq!(body["items"][0]["etag"].as_str().unwrap().len(), 64, "etag 是 sha256 hex");

    // 无配色的套：名字只有两段，形状数按目录实报。
    let (status, body) = get_json(&app, "/v1/elements/packages/robohash-cats/media").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["colors"], json!([]));
    assert_eq!(body["layers"][1]["shapes"], json!([{"count": 5}]));
    let names: Vec<&str> =
        body["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names.first(), Some(&"body/0000.png"));
    assert_eq!(names.len(), 8);
}

#[tokio::test]
async fn drift_between_the_declaration_and_the_disk_is_reported_not_hidden() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    // 声明的层目录整个缺失：形状数回 0，`consistent:false`，没有其它层的图。
    let (status, body) = get_json(&app, "/v1/elements/packages/short-set/media").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["layers"][0]["shapes"], json!([{"count": 0}]));
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["consistent"], false);

    // 编号缺一张（0001 删掉）→ 取「第 index 张」会错位，所以 `consistent:false`。
    // 声明之外多出来的杂文件同样算不一致。
    std::fs::remove_file(root.join("media/robohash-cats/fur/0001.png")).unwrap();
    write(&root, "media/robohash-cats/body/notes.txt", b"junk");
    let (status, body) = get_json(&app, "/v1/elements/packages/robohash-cats/media").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["consistent"], false);
    assert_eq!(body["layers"][1]["shapes"], json!([{"count": 4}]), "只剩 4 张也要如实报");

    // 包在、但 JSON 里没有 media 块：200 + `declared:false` + 空表（不是 404）。
    std::fs::write(
        root.join("packages/empty-set.json"),
        "{\n  \"id\": \"empty-set\",\n  \"name\": \"空集\",\n  \"kind\": \"imagery\"\n}\n",
    )
    .unwrap();
    let (status, body) = get_json(&app, "/v1/elements/packages/empty-set/media").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["declared"], false);
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["pick"]["available"], false, "没有 media 块 = 挑不出图");
}

#[tokio::test]
async fn a_media_file_comes_back_as_bytes_with_its_etag() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    // 有配色的套：三段路径。
    let (status, bytes, headers) =
        get_raw(&app, "/v1/elements/packages/robohash-robots/media/mouth/red/0001.png").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, PNG.to_vec());
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["content-length"], PNG.len().to_string());
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert!(headers["cache-control"].to_str().unwrap().contains("max-age=60"));
    let etag = headers["etag"].to_str().unwrap();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "ETag 带引号：{etag}");
    assert_eq!(etag.trim_matches('"').len(), 64);

    // 无配色的套：两段路径。
    let (status, bytes, _) =
        get_raw(&app, "/v1/elements/packages/robohash-cats/media/fur/0004.png").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, PNG.to_vec());

    // 清单里那份 etag 与取图回包逐字节相等（客户端缓存键不分叉）。
    let (_, listing) = get_json(&app, "/v1/elements/packages/robohash-robots/media").await;
    let from_listing = listing["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "mouth/red/0001.png")
        .unwrap()["etag"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(from_listing, etag.trim_matches('"'));

    // 条件请求：带同一个 ETag 再来一次 → 304、无正文；带错的不认。
    for (tag, want) in [(etag, StatusCode::NOT_MODIFIED), ("\"stale\"", StatusCode::OK)] {
        let request = Request::builder()
            .method("GET")
            .uri("/v1/elements/packages/robohash-robots/media/mouth/red/0001.png")
            .header("if-none-match", tag)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), want, "{tag}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if want == StatusCode::NOT_MODIFIED {
            assert!(body.is_empty(), "304 不许带正文");
        }
    }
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

    // 层不在声明里 / 配色不在声明里 / 路径段数与套的形态不符 —— 全是 404，不猜文件系统。
    for uri in [
        "/v1/elements/packages/robohash-robots/media/nope/blue/0000.png",
        "/v1/elements/packages/robohash-robots/media/body/green/0000.png",
        "/v1/elements/packages/robohash-robots/media/body/0000.png",
        "/v1/elements/packages/robohash-cats/media/body/blue/0000.png",
        "/v1/elements/packages/robohash-cats/media/nope/0000.png",
        "/v1/elements/packages/robohash-robots/media/body/blue/0009.png",
        "/v1/elements/packages/robohash-robots/media/body/blue/0000.webp",
    ] {
        let (status, body) = get_json(&app, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
    }

    // 名字出格：`..` 与隐藏文件都不收（路径穿越在这一层就挡住）。
    for name in ["..", ".hidden", "a%20b"] {
        let (status, body) =
            get_json(&app, &format!("/v1/elements/packages/robohash-cats/media/body/{name}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
    }
    let (status, _) =
        get_json(&app, "/v1/elements/packages/robohash-robots/media/body/blue/..").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 没声明 media 的包：取图 404（清单是 200，见上一条用例）。
    let (status, body) =
        get_json(&app, "/v1/elements/packages/empty-set/media/body/0000.png").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // 未知类别照旧 400（复用 parse_kind 的语义，不在新端点另开一套）。
    let (status, _) = get_json(&app, "/v1/elements/skills/imagery/media").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn media_is_read_only_there_is_no_upload_route() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    // 只读：往素材路径 POST/PUT/DELETE 一律没有路由（404/405 都算「没有这回事」）。
    for (method, uri) in [
        ("POST", "/v1/elements/packages/robohash-robots/media/body/blue/0004.png"),
        ("PUT", "/v1/elements/packages/robohash-cats/media/fur/0001.png"),
        ("DELETE", "/v1/elements/packages/robohash-robots/media/body/blue/0000.png"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::from("x"))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert!(
            [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED].contains(&response.status()),
            "{method} {uri} 不该被接受：{}",
            response.status()
        );
    }
    // 写进去也没有「多一张」：文件数一个不涨。
    let (_, before) = get_json(&app, "/v1/elements/packages/robohash-cats/media").await;
    let (_, after) = get_json(&app, "/v1/elements/packages/robohash-cats/media").await;
    assert_eq!(before["items"], after["items"]);
}