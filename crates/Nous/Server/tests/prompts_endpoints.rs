//! #72 判据 1/2：GET /v1/prompts 真读盘，settings.default 不静默变 null。

mod common;

use std::fs;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

/// 提示词的 kind 根（真实布局：`<NOUS_LIBRARY>/Prompt`）。
fn temp_root(tag: &str) -> std::path::PathBuf {
    let library = std::env::temp_dir().join(format!("nous-library-http-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&library);
    let root = library.join("Prompt");
    fs::create_dir_all(&root).unwrap();
    root
}

/// 2026-12-08 合仓：环境变量只剩内容仓根，kind 目录由库根派生
/// （`<库根>/Prompt`）—— 夹具把内容挂在真实的 kind 目录下，不另指一条。
async fn get_prompts(root: &std::path::Path) -> Value {
    std::env::set_var("NOUS_LIBRARY", root.parent().expect("kind 根一定有库根父目录"));
    let app = nous_server::router(nous_server::AppState::with_source(common::FakeSource::two_sessions()));
    let response = app.oneshot(Request::builder().uri("/v1/prompts").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
}

#[tokio::test]
async fn prompts_lists_real_directories_and_names_an_unconfigured_default() {
    let root = temp_root("list");
    // 分类模板：住在 `写作/` 里。`nous.json` 的 `category` 故意写别的 —— 目录是唯一真相。
    fs::create_dir_all(root.join("写作/alpha")).unwrap();
    fs::write(root.join("写作/alpha/PROMPT.md"), "alpha body").unwrap();
    fs::write(root.join("写作/alpha/nous.json"), json!({"description": "A", "category": ["别的"]}).to_string()).unwrap();
    // kind 根直下 = 未分类；有清单、缺 PROMPT.md → problem 里点名缺什么
    // （空目录在合仓后是「类别目录」，不算条目）。
    fs::create_dir_all(root.join("beta")).unwrap();
    fs::write(root.join("beta/nous.json"), json!({"summary": "缺正文"}).to_string()).unwrap();
    fs::write(root.join("settings.json"), json!({"default": "alpha"}).to_string()).unwrap();

    let body = get_prompts(&root).await;
    let items = body["prompts"].as_array().expect("prompts 数组");
    assert_eq!(items.len(), 2, "两个目录两条：{body}");
    let alpha = items.iter().find(|i| i["name"] == json!("alpha")).unwrap();
    assert_eq!(alpha["description"], json!("A"));
    assert_eq!(alpha["problem"], Value::Null);
    assert_eq!(alpha["category"], json!(["写作"]), "类别 = 目录（单值）：{body}");
    assert_eq!(
        alpha["path"],
        json!(root.join("写作/alpha").display().to_string()),
        "path 是条目的绝对目录（wire 原样保留）：{body}"
    );
    let categories = body["categories"].as_array().unwrap();
    assert_eq!(categories, &vec![json!("写作")], "词表同样来自目录：{body}");
    let beta = items.iter().find(|i| i["name"] == json!("beta")).unwrap();
    assert_eq!(beta["category"], json!([]), "kind 根直下 = 未分类：{body}");
    assert!(beta["problem"].as_str().unwrap_or_default().contains("PROMPT.md"), "缺文件说清：{body}");
    assert_eq!(body["default"], json!("alpha"));

    fs::write(root.join("settings.json"), json!({"default": "ghost"}).to_string()).unwrap();
    let body = get_prompts(&root).await;
    assert_eq!(body["default"], json!("ghost"), "错配置不许变 null");
    let problem = body["problem"].as_str().unwrap_or_default();
    assert!(problem.contains("不存在"), "不存在要点名：{problem}");
    assert_readonly(&root).await;
}

/// 只读取端点不许改提示词目录：跑之前/之后逐文件 sha256 完全相同。
async fn assert_readonly(root: &std::path::Path) {
    use std::process::Command;
    fn digests(root: &std::path::Path) -> String {
        fn files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
            let mut out = Vec::new();
            for entry in dir.read_dir().unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() { out.extend(files(&path)); } else { out.push(path); }
            }
            out
        }
        let out = Command::new("sha256sum").args(files(root)).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    }
    let root = root.to_path_buf();
    fs::create_dir_all(root.join("X")).unwrap();
    fs::write(root.join("X/PROMPT.md"), "readonly body").unwrap();
    fs::write(root.join("X/nous.json"), json!({"description":"X","category":[]}).to_string()).unwrap();
    fs::write(root.join("settings.json"), json!({"default":"X"}).to_string()).unwrap();
    let before = digests(&root);
    assert!(!before.is_empty(), "目录里真有文件才谈得上只读");
    let _ = get_prompts(&root).await;
    assert_eq!(digests(&root), before, "GET /v1/prompts 不许写盘");
}
