//! `GET /v1/plugins/{name}/readme`：插件人话 README 的只读口。
//!
//! 三条判据都在「真 Router」上打（`tower::ServiceExt::oneshot`）：白名单、未装文档的
//! 404 措辞、以及读盘缓存（改文件后不用重启就能读到新正文）。
//!
//! `NOUS_DOCS_DIR` 是进程级环境变量，同文件内的测试用一把锁串行，避免互相污染。

mod common;

use std::sync::Mutex;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::FakeSource;
use nous_server::{router, AppState};
use serde_json::Value;
use tower::ServiceExt;

static ENV_LOCK: Mutex<()> = Mutex::new(());

async fn get(uri: &str) -> (StatusCode, Value) {
    let app = router(AppState::with_source(FakeSource::two_sessions()));
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// 仓根：从 `CARGO_MANIFEST_DIR` 往上找 `docs/plugins.md`。
fn repo_root() -> std::path::PathBuf {
    let mut dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while !dir.join("docs/plugins.md").is_file() {
        assert!(dir.pop(), "从 CARGO_MANIFEST_DIR 往上找不到仓根（docs/plugins.md）");
    }
    dir
}

/// `plugin.toml` 的 `version`（规则 8：插件自己的 semver，不是发行版号）。
fn manifest_version(rel: &str) -> String {
    let manifest = std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|error| panic!("{rel} 必须存在：{error}"));
    manifest
        .lines()
        .find_map(|line| line.split('#').next().unwrap_or("").trim().strip_prefix("version"))
        .and_then(|rest| rest.trim_start().strip_prefix('='))
        .map(|value| value.trim().trim_matches('"').to_string())
        .expect("plugin.toml 里要有 version")
}

#[tokio::test]
async fn readme_serves_the_doc_from_the_published_directory() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("env.md"),
        "# env\n\n执行环境的契约层。\n",
    )
    .unwrap();
    std::env::set_var("NOUS_DOCS_DIR", dir.path());

    let (status, body) = get("/v1/plugins/env/readme").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["module"], "env");
    assert_eq!(body["markdown"], "# env\n\n执行环境的契约层。\n");
    assert_eq!(body["bytes"], "# env\n\n执行环境的契约层。\n".len());

    // 缓存键是 mtime + 长度：改长一点一定失效，不用重启引擎。
    std::fs::write(
        dir.path().join("env.md"),
        "# env\n\n执行环境的契约层，改过。\n",
    )
    .unwrap();
    let (status, body) = get("/v1/plugins/env/readme").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["markdown"], "# env\n\n执行环境的契约层，改过。\n");

    std::env::remove_var("NOUS_DOCS_DIR");
}

#[tokio::test]
async fn readme_serves_library_docs_too_not_only_manifest_modules() {
    // #97 任务 A：白名单从 MANIFEST 那 16 个端点模块扩到盘上 `plugin.toml` 全集。
    // `durable` 是依赖层的库，不在 MANIFEST 里 —— 以前这里 404 `unknown_module`。
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("durable.md"), "# durable\n\n存储与事务边界。\n").unwrap();
    std::env::set_var("NOUS_DOCS_DIR", dir.path());

    let (status, body) = get("/v1/plugins/durable/readme").await;
    assert_eq!(status, StatusCode::OK, "库的文档也应当 200：{body}");
    assert_eq!(body["module"], "durable");
    assert_eq!(body["markdown"], "# durable\n\n存储与事务边界。\n");
    // 版本来自这个插件自己的 `plugin.toml`（规则 8），不是发行版号；两边不同源比较。
    assert_eq!(body["version"], manifest_version("crates/Pi/Durable/plugin.toml").as_str());
    assert!(body.get("versionSource").is_none(), "插件自己的版本不是回退值");

    std::env::remove_var("NOUS_DOCS_DIR");
}

#[tokio::test]
async fn readme_rejects_names_outside_the_plugin_directory() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("NOUS_DOCS_DIR", dir.path());

    let (status, body) = get("/v1/plugins/..%2F..%2Fetc/readme").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "unknown_module");

    let (status, body) = get("/v1/plugins/not-a-plugin/readme").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "unknown_module");

    std::env::remove_var("NOUS_DOCS_DIR");
}

#[tokio::test]
async fn readme_says_so_when_the_doc_was_not_published() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("NOUS_DOCS_DIR", dir.path());

    let (status, body) = get("/v1/plugins/sessions/readme").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "readme_not_installed");
    assert!(body["hint"].as_str().unwrap().contains("--docs-only"));

    std::env::remove_var("NOUS_DOCS_DIR");
}

#[tokio::test]
async fn readme_reports_presets_own_version_once_it_has_a_body() {
    // #98：`Presets` 以前只有 `meta::MANIFEST` 一行、盘上没有 `plugin.toml`。
    // 白名单回落到清单行 → 版本只能借发行版号（`versionSource: "release"`），
    // 而 `scripts/deploy.sh` 是按 `plugin.toml` 遍历拷 README 的 → `presets.md` 永远缺席，
    // 真机上 `GET /v1/plugins/presets/readme` 404 `readme_not_installed`。
    // 补了 `crates/Template/Presets/{plugin.toml,README.md}` 之后：版本是插件自己的，文档有得发布。
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let markdown = "# Presets\n\n模板名册的读面。\n";
    std::fs::write(dir.path().join("Presets.md"), markdown).unwrap();
    std::env::set_var("NOUS_DOCS_DIR", dir.path());

    let (status, body) = get("/v1/plugins/Presets/readme").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["module"], "Presets");
    assert_eq!(body["markdown"], markdown);
    assert_eq!(
        body["version"],
        manifest_version("crates/Template/Presets/plugin.toml").as_str(),
        "版本要来自插件自己的清单：{body}"
    );
    assert!(body.get("versionSource").is_none(), "插件自己的版本不是回退值：{body}");

    std::env::remove_var("NOUS_DOCS_DIR");
}
