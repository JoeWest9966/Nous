//! #123 附件：`/v1/resources` 的 HTTP 判据（真 router + 真盘）。
//!
//! 打在临时目录上：判据看的是状态码与 JSON 形状，以及**盘上真的有什么** ——
//! 拒绝（413/400）之后盘上不许留下任何附件文件，这是「不静默改名 / 不静默截断」的证据。
//!
//! 四条：
//! 1. 上传 → 回包形状 → `GET` 元数据一致 → sha256 与盘上字节一致；
//! 2. 超上限 → 413 `{error}`（不是 400，也不是截断后 201）；
//! 3. 名字带 `../` / `/` / 控制字符 → 400，且盘上零附件；
//! 4. 重启（重开 store）后同一 id 仍可解析 —— id 是盘上的序号，不是进程内计数器。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use nous_server::{router, AppState};
use serde_json::{json, Value};
use std::path::PathBuf;
use tower::ServiceExt;

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nous-resources-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn state_with_store(root: &PathBuf) -> std::sync::Arc<AppState> {
    let store = nous_sessions::resources::ResourceStore::open(root.join("resources")).unwrap();
    AppState::with_source(common::FakeSource::two_sessions())
        .with_resources(std::sync::Arc::new(store))
}

fn sha256_hex(bytes: &[u8]) -> String {
    nous_server::version::bytes_to_hex(&nous_server::version::sha256(bytes))
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    body: Vec<u8>,
    content_type: &str,
) -> (StatusCode, Value, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, bytes.to_vec())
}

#[tokio::test]
async fn upload_then_fetch_metadata_and_body_round_trips() {
    let root = temp_root("roundtrip");
    let app = router(state_with_store(&root));
    let body = b"line 1: WAL\nline 2: fsync\n".to_vec();

    let (status, created, _) = send(&app, "POST", "/v1/resources?name=deploy.log", body.clone(), "text/plain").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    // 回包形状与票面逐字一致（客户端按它写死了 `resource #<id>` 的引用）。
    assert_eq!(created["id"], json!("r-1"));
    assert_eq!(created["name"], json!("deploy.log"));
    assert_eq!(created["bytes"], json!(body.len()));
    assert_eq!(created["createdAt"].as_u64().is_some(), true);
    let sha = created["sha256"].as_str().unwrap().to_string();
    assert_eq!(sha.len(), 64, "sha256 是 64 个 hex：{sha}");

    // 盘上的字节算出来的 sha256 必须等于回包里那个（不是只在内存里算了一次）。
    let on_disk = std::fs::read(root.join("resources").join("r-1.bin")).unwrap();
    assert_eq!(sha256_hex(&on_disk), sha, "盘上字节与回包 sha256 不一致");

    // `GET` 元数据一致（多一个 mime，引用不需要它、下载需要）。
    let (status, meta, _) = send(&app, "GET", "/v1/resources/r-1", Vec::new(), "application/json").await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    assert_eq!(meta["name"], json!("deploy.log"));
    assert_eq!(meta["bytes"], json!(body.len()));
    assert_eq!(meta["sha256"], json!(sha));
    assert_eq!(meta["mime"], json!("text/plain"));

    // 正文：字节逐字相同，content-type 用存下来的那个。
    let request = Request::builder()
        .method("GET")
        .uri("/v1/resources/r-1/content")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("text/plain")
    );
    let got = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(got.to_vec(), body);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn oversize_is_413_not_400_and_lands_nothing() {
    let root = temp_root("oversize");
    let app = router(state_with_store(&root));
    // 10 MB + 1 字节：恰好越过上限（边界值本身是允许的，下面单独验）。
    let big = vec![0u8; nous_sessions::resources::MAX_BYTES + 1];
    let (status, body, _) = send(&app, "POST", "/v1/resources?name=big.bin", big, "application/octet-stream").await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(body["error"].as_str().is_some_and(|e| e.contains("上限")), "{body}");
    assert!(
        !root.join("resources").join("r-1.bin").exists(),
        "超限的附件不许落盘（连半截都不许）"
    );

    // 边界值（正好 10 MB）是**允许**的：上限不是「小于」。
    let exact = vec![7u8; nous_sessions::resources::MAX_BYTES];
    let (status, created, _) = send(&app, "POST", "/v1/resources?name=exact.bin", exact, "application/octet-stream").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["bytes"], json!(nous_sessions::resources::MAX_BYTES));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn traversal_names_are_400_and_leave_no_files() {
    let root = temp_root("traversal");
    let app = router(state_with_store(&root));
    for bad in ["../etc/passwd", "a/b", "a%2Fb", "..", "nul%00byte"] {
        let uri = format!("/v1/resources?name={bad}");
        let (status, body, _) = send(&app, "POST", &uri, b"x".to_vec(), "text/plain").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "name={bad} 应 400，实得 {status} {body}");
        assert!(body["error"].as_str().is_some(), "错误形状必须是 {{error}}：{body}");
    }
    let files: Vec<String> = std::fs::read_dir(root.join("resources"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".bin") || name.ends_with(".json"))
        .collect();
    assert!(files.is_empty(), "400 之后盘上不该有附件：{files:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn ids_survive_a_restart_and_capabilities_says_upload() {
    let root = temp_root("restart");
    let id = {
        let app = router(state_with_store(&root));
        let (status, created, _) = send(&app, "POST", "/v1/resources?name=a.txt", b"alpha".to_vec(), "text/plain").await;
        assert_eq!(status, StatusCode::CREATED, "{created}");

        // 能力位：装配了存储 → true（Desk 侧读 `.resources.upload`）。
        let (status, caps, _) = send(&app, "GET", "/v1/capabilities", Vec::new(), "application/json").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(caps["resources"], json!({ "upload": true }), "装配了存储就该报 true");
        created["id"].as_str().unwrap().to_string()
    };

    // 「重启」= 同一份目录重开一次 store + 一个新 router：id 必须还能解析（不是进程内序号）。
    let app = router(state_with_store(&root));
    let (status, meta, _) = send(&app, "GET", &format!("/v1/resources/{id}"), Vec::new(), "application/json").await;
    assert_eq!(status, StatusCode::OK, "重启后引用必须仍可解析：{meta}");
    assert_eq!(meta["name"], json!("a.txt"));
    // 新上传拿到**下一个** id（不是 r-1 覆盖老的）。
    let (status, created, _) = send(&app, "POST", "/v1/resources?name=b.txt", b"beta".to_vec(), "text/plain").await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["id"], json!("r-2"), "重启后序号要接着盘上走");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn without_a_store_the_endpoints_say_503_not_ok() {
    let app = router(AppState::with_source(common::FakeSource::two_sessions()));
    let (status, body, _) = send(&app, "POST", "/v1/resources?name=a.txt", b"alpha".to_vec(), "text/plain").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    // 并且能力位是 false —— 端点说 503、能力位说 true 就是两份自述打架。
    let (_, caps, _) = send(&app, "GET", "/v1/capabilities", Vec::new(), "application/json").await;
    assert_eq!(caps["resources"], json!({ "upload": false }));
}