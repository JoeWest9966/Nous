//! 元素库（`/v1/elements*`）的 HTTP 形状：真 Router + 真 git 仓（临时目录）。
//!
//! Desk 的页面按这几条接线：全量 → 单条读 → 存（带 base / requestId）→ 新建 → 删 → 补推；
//! 判据打在公共接缝上，不调内部函数。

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
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// 一个已提交的元素库：一份组（引用了在的与不在的包）、一份包、一份坏 JSON。
fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Nous-Elements");
    std::fs::create_dir_all(root.join("groups")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    std::fs::write(
        root.join("groups/frontend.json"),
        "{\n  \"id\": \"frontend\",\n  \"name\": \"前端\",\n  \"packages\": [\"react-rules\", \"gone\"]\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("packages/react-rules.json"),
        "{\n  \"id\": \"react-rules\",\n  \"name\": \"React 规范\",\n  \"kind\": \"prompt\",\n  \"body\": \"1. Hooks 只能放顶层。\",\n  \"tags\": [\"react\"]\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("packages/broken.json"), "{ 这不是 JSON").unwrap();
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

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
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

fn commits(root: &Path) -> i32 {
    git(root, &["rev-list", "--count", "HEAD"]).parse().unwrap()
}

#[tokio::test]
async fn state_lists_both_kinds_flags_broken_and_resolves_references() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/elements", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "elements");
    assert_eq!(body["repo"]["present"], true);
    assert_eq!(body["repo"]["branch"], "main");

    let groups = body["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["kind"], "groups");
    assert_eq!(groups[0]["id"], "frontend");
    assert_eq!(groups[0]["state"], "ok");
    assert!(groups[0]["etag"].as_str().unwrap().len() == 64, "etag 是 sha256 hex");

    let packages = body["packages"].as_array().unwrap();
    assert_eq!(packages.len(), 2, "坏的那份也在列表里，只是标红");
    let broken = packages.iter().find(|item| item["id"] == "broken").unwrap();
    assert_eq!(broken["state"], "problem");
    assert_eq!(broken["fields"], Value::Null);
    assert!(broken["detail"].as_str().unwrap().contains("JSON"));
    let ok = packages.iter().find(|item| item["id"] == "react-rules").unwrap();
    assert_eq!(ok["state"], "ok");
    assert_eq!(ok["fields"]["kind"], "prompt");

    assert_eq!(body["resolved"]["groups"]["frontend"]["react-rules"]["state"], "ok");
    assert_eq!(body["resolved"]["groups"]["frontend"]["gone"]["state"], "missing");
    assert_eq!(body["resolved"]["missing"][0], "frontend/gone");
}

#[tokio::test]
async fn get_reads_one_element_with_the_full_fields() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/elements/packages/react-rules", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "packages");
    assert_eq!(body["id"], "react-rules");
    assert_eq!(body["fields"]["tags"][0], "react");
    assert!(body["etag"].is_string());

    let (status, _) = call(&app, "GET", "/v1/elements/packages/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unknown_kind_is_400_not_a_guess() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/elements/skills", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("groups"));
}

#[tokio::test]
async fn put_writes_commits_and_reports_the_receipt() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let before = commits(&root);
    let fields = json!({
        "id": "backend",
        "name": "后端",
        "packages": ["react-rules"],
        "unknown": { "keep": true }
    });
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/elements/groups/backend",
        Some(json!({ "fields": fields, "requestId": "req-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "groups");
    assert_eq!(body["id"], "backend");
    assert_eq!(body["created"], true);
    assert_eq!(body["replay"], false);
    assert!(body["commit"].as_str().unwrap().len() >= 7);
    assert_eq!(body["pushed"], Value::Null, "没有远端 = null，不是 false");
    assert_eq!(commits(&root), before + 1);

    let text = std::fs::read_to_string(root.join("groups/backend.json")).unwrap();
    assert_eq!(text, "{\n  \"id\": \"backend\",\n  \"name\": \"后端\",\n  \"packages\": [\n    \"react-rules\"\n  ],\n  \"unknown\": {\n    \"keep\": true\n  }\n}\n");
    let log = git(&root, &["log", "-1", "--format=%s%n%b"]);
    assert!(log.contains("feat(group): backend"));
    assert!(log.contains("Request-Id: req-1"));
}

#[tokio::test]
async fn replaying_the_same_request_id_does_not_write_or_commit_again() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let fields = json!({ "id": "backend", "name": "后端" });
    let (_, first) = call(
        &app,
        "PUT",
        "/v1/elements/groups/backend",
        Some(json!({ "fields": fields, "requestId": "req-2" })),
    )
    .await;
    assert!(first["commit"].is_string());
    let after_first = commits(&root);

    let (status, replay) = call(
        &app,
        "PUT",
        "/v1/elements/groups/backend",
        Some(json!({ "fields": fields, "requestId": "req-2" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replay"], true);
    assert_eq!(replay["commit"], Value::Null);
    assert_eq!(commits(&root), after_first, "重放不许再提交一条");
}

#[tokio::test]
async fn stale_base_is_a_conflict() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/elements/packages/react-rules",
        Some(json!({ "fields": { "id": "react-rules", "name": "改" }, "base": "deadbeef" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("If-Match"));
}

#[tokio::test]
async fn create_takes_the_id_from_the_body_and_returns_201() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/packages",
        Some(json!({ "fields": { "id": "hooks-rules", "name": "Hooks 规范", "body": "只放顶层" } })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["id"], "hooks-rules");
    assert_eq!(body["created"], true);
    assert!(root.join("packages/hooks-rules.json").is_file());

    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/packages",
        Some(json!({ "fields": { "name": "缺 id" } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("id"));
}

#[tokio::test]
async fn delete_commits_and_then_reads_404() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let before = commits(&root);
    let (status, body) = call(&app, "DELETE", "/v1/elements/packages/react-rules", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["commit"].is_string());
    assert_eq!(commits(&root), before + 1);
    assert!(!root.join("packages/react-rules.json").exists());
    assert!(git(&root, &["log", "-1", "--format=%s"]).contains("chore(package): rm react-rules"));

    let (status, _) = call(&app, "GET", "/v1/elements/packages/react-rules", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, "DELETE", "/v1/elements/packages/react-rules", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "删两次只算一次");
}

#[tokio::test]
async fn unassembled_repo_is_an_honest_empty_state() {
    let (tmp, _root) = fixture();
    // 只装配 skills → elements 缺席（不是「路径在但空」）。
    let state = AppState::with_source(common::FakeSource::two_sessions())
        .with_repos_for_test("skills", tmp.path());
    let app = router(state);
    let (status, body) = call(&app, "GET", "/v1/elements", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["repo"]["present"], false);
    assert!(body["repo"]["missing"].as_str().unwrap().contains("NOUS_ELEMENTS"));
    assert_eq!(body["groups"], json!([]));

    let (status, _) = call(&app, "DELETE", "/v1/elements/packages/x", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "写端点不假装能写");
}

#[tokio::test]
async fn capabilities_declare_the_elements_module_with_its_endpoints() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/capabilities", None).await;
    assert_eq!(status, StatusCode::OK);
    let module = body["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["name"] == "Element_Core")
        .expect("capabilities 里必须有 elements");
    assert_eq!(module["enabled"], true);
    assert_eq!(module["layer"], "app");
    assert_eq!(module["crate"], "`element-core`");
    // 搬家后这 8 条由插件自己的 `routes()` 交上来，注册表写法是 `:kind` / `:id`
    // （`nous-routes::to_registry_path` 折的）；静态表里那批才是 `{kind}`。
    // 逐条比对整张表，不只抽两条 —— 漏一条、多一条都要红。
    let endpoints: Vec<&str> = module["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert_eq!(
        endpoints,
        vec![
            "GET /v1/elements",
            "GET /v1/elements/:kind",
            "POST /v1/elements/:kind",
            "GET /v1/elements/:kind/:id",
            "PUT /v1/elements/:kind/:id",
            "DELETE /v1/elements/:kind/:id",
            "POST /v1/elements/:kind/:id/lock",
            "POST /v1/elements/push",
        ]
    );
}

#[tokio::test]
async fn a_locked_element_refuses_writes_and_deletes_with_423() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);

    // 上锁。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/groups/frontend/lock",
        Some(json!({ "locked": true, "requestId": "lock-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["locked"], true);
    assert_eq!(body["kind"], "groups");
    assert_eq!(body["changed"], true);
    assert!(body["commit"].as_str().unwrap().len() >= 7);
    assert_eq!(git(&root, &["log", "-1", "--format=%s"]), "chore(group): lock frontend");

    // 存：423，且盘上那份没被改。
    let before = std::fs::read_to_string(root.join("groups/frontend.json")).unwrap();
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/elements/groups/frontend",
        Some(json!({ "fields": { "id": "frontend", "name": "改名", "packages": [] } })),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert!(body["error"].as_str().unwrap().contains("已锁定"), "{body}");
    assert!(body["error"].as_str().unwrap().contains("/lock"), "要说清楚下一步怎么解");
    assert_eq!(
        std::fs::read_to_string(root.join("groups/frontend.json")).unwrap(),
        before
    );

    // 删：423。
    let (status, body) = call(&app, "DELETE", "/v1/elements/groups/frontend", None).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(
        call(&app, "GET", "/v1/elements/groups/frontend", None).await.0,
        StatusCode::OK,
        "删不掉 = 还在"
    );

    // 已经锁着再锁一次：changed=false，不造提交。
    let commits_before = commits(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/groups/frontend/lock",
        Some(json!({ "locked": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], false);
    assert_eq!(commits(&root), commits_before);

    // 解锁 → 能删。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/groups/frontend/lock",
        Some(json!({ "locked": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["locked"], false);
    assert_eq!(git(&root, &["log", "-1", "--format=%s"]), "chore(group): unlock frontend");
    let (status, _) = call(&app, "DELETE", "/v1/elements/groups/frontend", None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_lock_endpoint_needs_locked_and_404s_on_unknown_ids() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(&app, "POST", "/v1/elements/groups/frontend/lock", Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("locked"));

    let (status, _) = call(
        &app,
        "POST",
        "/v1/elements/groups/nope/lock",
        Some(json!({ "locked": true })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "不存在的元素不许凭空锁出一个来");
}

/// 锁和旧 `base` 一起撞上来：**423 先出**（`If-Match` 排后面）。
///
/// 客户端看到 409 会以为「拉一遍再来就行」，可锁着的东西拉多少遍也写不进去 ——
/// 所以 423 必须是那个先说出口的号。
#[tokio::test]
async fn a_lock_outranks_a_stale_if_match() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/groups/frontend/lock",
        Some(json!({ "locked": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = commits(&root);

    let stale = "0".repeat(64);
    let (status, body) = call(
        &app,
        "PUT",
        &format!("/v1/elements/groups/frontend?base={stale}"),
        Some(json!({ "fields": { "id": "frontend", "name": "改名" } })),
    )
    .await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert!(body["error"].as_str().unwrap().contains("/lock"), "{body}");

    let (status, body) =
        call(&app, "DELETE", &format!("/v1/elements/groups/frontend?base={stale}"), None).await;
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(commits(&root), before, "两条被拒的请求没造提交");
}

/// 解锁走 `/lock`，它不被锁拦，但**照样认 `If-Match`**：拿旧指纹 409，拿对指纹 200。
#[tokio::test]
async fn unlocking_honours_if_match_but_is_not_blocked_by_the_lock() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    call(&app, "POST", "/v1/elements/groups/frontend/lock", Some(json!({ "locked": true }))).await;
    let current = call(&app, "GET", "/v1/elements/groups/frontend", None).await.1["etag"]
        .as_str()
        .unwrap()
        .to_string();

    let stale = "0".repeat(64);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/groups/frontend/lock",
        Some(json!({ "locked": false, "base": stale })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        call(&app, "GET", "/v1/elements/groups/frontend", None).await.1["fields"]["locked"],
        true,
        "409 之后还是锁着"
    );

    let (status, body) = call(
        &app,
        "POST",
        "/v1/elements/groups/frontend/lock",
        Some(json!({ "locked": false, "base": current })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["locked"], false);
    assert_eq!(body["changed"], true);
}

// ─────────────────────────────── #103 凭证包 ───────────────────────────────

/// 一个只回固定状态码的假 host（保存前试探打它）。
fn probe_server(status: u16) -> String {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let response =
                format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}")
}

/// 元素库 + data 根（`credentials.json` 的家）+ 技能仓（`sources.json` 的引用清单）。
struct CredFixture {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    data: std::path::PathBuf,
    skills: std::path::PathBuf,
}

impl CredFixture {
    fn new() -> Self {
        let (tmp, root) = fixture();
        let data = tmp.path().join("data");
        let skills = data.join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        Self { _tmp: tmp, root, data, skills }
    }

    fn app(&self) -> Router {
        let state = AppState::with_source(common::FakeSource::two_sessions())
            .with_repos_for_test("elements", &self.root)
            .with_repos_for_test("skills", &self.skills)
            .with_upstream_data_for_test(&self.data);
        router(state)
    }

    fn credentials(&self) -> Value {
        std::fs::read_to_string(self.data.join("credentials.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null)
    }
}

/// 元素仓里每一份文件的正文（判「元素库永远搜不到真值」用）。
fn repo_texts(root: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) != Some(".git") {
                    stack.push(path);
                }
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                out.push_str(&text);
            }
        }
    }
    out
}

fn credential_body(id: &str, host: &str, ckind: &str, value: Value) -> Value {
    json!({
        "fields": {
            "id": id, "name": "只读 PAT", "kind": "credential", "host": host,
            "ckind": ckind, "scope": "contents:read", "tags": ["team"], "value": value,
        }
    })
}

#[tokio::test]
async fn credential_value_is_masked_and_never_lands_in_the_elements_repo() {
    let f = CredFixture::new();
    let root = f.root.clone();
    let app = f.app();
    let host = probe_server(200);
    let (status, receipt) =
        call(&app, "POST", "/v1/elements/packages", Some(credential_body("gh-pat", &host, "token", json!("ghp_supersecret")))).await;
    assert_eq!(status, StatusCode::CREATED, "存凭证包 201：{receipt}");

    // 盘上两份文件：元素 JSON 只有元数据，值在 credentials.json。
    let on_disk = std::fs::read_to_string(root.join("packages/gh-pat.json")).unwrap();
    assert!(!on_disk.contains("ghp_supersecret"), "元素库不许有真值：{on_disk}");
    assert!(!on_disk.contains("\"value\""), "元素库不许有 value 键：{on_disk}");
    assert!(on_disk.contains("\"credential\""), "kind 要落盘：{on_disk}");
    assert_eq!(f.credentials()["gh-pat"], json!("ghp_supersecret"));
    assert!(
        !repo_texts(&root).contains("ghp_supersecret"),
        "整个元素仓（含 .git 以外的文件）都搜不到真值"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.data.join("credentials.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "值文件必须 0600");
    }

    // 回读打码 + 状态灯由内核现算（不进 JSON）。
    let (status, got) = call(&app, "GET", "/v1/elements/packages/gh-pat", None).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["fields"]["value"], json!("***"), "回读一律 ***：{got}");
    assert_eq!(got["credential"]["state"], json!("ready"), "{got}");
    assert_eq!(got["credential"]["ckind"], json!("token"), "{got}");

    // 全量列表同样打码（Desk 一屏拉的就是这一条）。
    let (_, state) = call(&app, "GET", "/v1/elements", None).await;
    let package = state["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!("gh-pat"))
        .unwrap();
    assert_eq!(package["fields"]["value"], json!("***"), "{package}");
    assert_eq!(package["credential"]["state"], json!("ready"), "{package}");

    // JSON 视图整份回写（字段里带着 `***`）：哨兵不算真值 —— 不试探、不覆盖。
    let (status, echoed) = call(
        &app,
        "PUT",
        "/v1/elements/packages/gh-pat",
        Some(json!({ "fields": got["fields"].clone() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "整份回写 200：{echoed}");
    assert_eq!(f.credentials()["gh-pat"], json!("ghp_supersecret"), "回写不许换掉钥匙");
    let (_, again) = call(&app, "GET", "/v1/elements/packages/gh-pat", None).await;
    assert_eq!(again["credential"]["state"], json!("ready"), "{again}");
}

#[tokio::test]
async fn credential_probe_before_save_refuses_on_401_and_writes_nothing() {
    let f = CredFixture::new();
    let root = f.root.clone();
    let app = f.app();
    let host = probe_server(401);
    let (status, refused) =
        call(&app, "POST", "/v1/elements/packages", Some(credential_body("gh-bad", &host, "token", json!("ghp_wrong")))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "探不过 400：{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(message.contains("401"), "原因要说得出来：{message}");
    assert!(message.contains("auth"), "原因分类在回包里：{message}");
    assert!(!root.join("packages/gh-bad.json").exists(), "探不过不许落元数据");
    assert!(f.credentials().is_null(), "探不过不许写值文件");
}

#[tokio::test]
async fn credential_delete_removes_the_value_and_reports_references() {
    let f = CredFixture::new();
    let root = f.root.clone();
    let app = f.app();
    let host = probe_server(200);
    let (status, _) =
        call(&app, "POST", "/v1/elements/packages", Some(credential_body("gh-pat", &host, "token", json!("ghp_supersecret")))).await;
    assert_eq!(status, StatusCode::CREATED);
    // 订阅源引用它（引用清单由引擎回，客户端不自己数）。
    std::fs::write(
        f.skills.join("sources.json"),
        serde_json::to_string_pretty(&json!({
            "v": 1,
            "sources": [
                { "name": "genui", "url": "https://github.com/a/b", "credential": "gh-pat" },
                { "name": "other", "url": "https://github.com/a/c" },
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let (status, receipt) = call(&app, "DELETE", "/v1/elements/packages/gh-pat", None).await;
    assert_eq!(status, StatusCode::OK, "删除 200：{receipt}");
    assert_eq!(receipt["valueRemoved"], json!(true), "值要跟着删：{receipt}");
    assert_eq!(receipt["references"], json!(["genui"]), "引用清单：{receipt}");
    assert_eq!(f.credentials().get("gh-pat"), None, "值文件里那条没了：{:?}", f.credentials());
    assert!(!root.join("packages/gh-pat.json").exists());
    let (status, _) = call(&app, "GET", "/v1/elements/packages/gh-pat", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_credential_without_a_value_is_missing_and_can_be_filled_later() {
    let f = CredFixture::new();
    let app = f.app();
    // 先只存元数据（没有 value 键）：允许，状态是 missing。
    let (status, receipt) = call(&app, "POST", "/v1/elements/packages", Some(json!({
        "fields": { "id": "later", "name": "稍后填", "kind": "credential", "host": "github.com", "ckind": "token" }
    })))
    .await;
    assert_eq!(status, StatusCode::CREATED, "{receipt}");
    let (_, got) = call(&app, "GET", "/v1/elements/packages/later", None).await;
    assert_eq!(got["credential"]["state"], json!("missing"), "{got}");
    assert_eq!(got["fields"]["value"], json!("***"), "没值也一律打码：{got}");

    // 补值（PUT 带 value）：探通就落值文件，元数据更新。
    let host = probe_server(200);
    let (status, updated) = call(&app, "PUT", "/v1/elements/packages/later", Some(json!({
        "fields": { "id": "later", "name": "稍后填", "kind": "credential", "host": host, "ckind": "token", "value": "ghp_later" }
    })))
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(f.credentials()["later"], json!("ghp_later"));
    let (_, got) = call(&app, "GET", "/v1/elements/packages/later", None).await;
    assert_eq!(got["fields"]["value"], json!("***"));
    assert_eq!(got["credential"]["state"], json!("ready"));

    // 只改元数据（不带 value）：值不能被抹掉。
    let (status, _) = call(&app, "PUT", "/v1/elements/packages/later", Some(json!({
        "fields": { "id": "later", "name": "改个名字", "kind": "credential", "host": host, "ckind": "token" }
    })))
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(f.credentials()["later"], json!("ghp_later"), "不带 value 的保存不动值");
}

#[tokio::test]
async fn a_group_whose_name_is_not_the_package_host_is_marked() {
    let f = CredFixture::new();
    let root = f.root.clone();
    std::fs::write(
        root.join("packages/gh-pat.json"),
        serde_json::to_string_pretty(&json!({
            "id": "gh-pat", "name": "只读 PAT", "kind": "credential",
            "host": "github.com", "ckind": "token",
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("groups/github-com.json"),
        serde_json::to_string_pretty(&json!({
            "id": "github-com", "name": "github.com", "packages": ["gh-pat", "gone"]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("groups/gitlab-com.json"),
        serde_json::to_string_pretty(&json!({
            "id": "gitlab-com", "name": "gitlab.com", "packages": ["gh-pat"]
        }))
        .unwrap(),
    )
    .unwrap();

    let app = f.app();
    let (status, body) = call(&app, "GET", "/v1/elements", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 组名 = 包 host → ok；不一样 → mismatch（断链同款机制，客户端只消费）。
    assert_eq!(body["resolved"]["groups"]["github-com"]["gh-pat"]["state"], json!("ok"), "{body}");
    assert_eq!(body["resolved"]["groups"]["github-com"]["gone"]["state"], json!("missing"));
    assert_eq!(body["resolved"]["groups"]["gitlab-com"]["gh-pat"]["state"], json!("mismatch"), "{body}");
    assert_eq!(body["resolved"]["mismatched"], json!(["gitlab-com/gh-pat"]), "{body}");
    assert!(
        body["resolved"]["missing"]
            .as_array()
            .is_some_and(|list| list.contains(&json!("github-com/gone"))),
        "{body}"
    );
}

/// #172 §3：`element-ssh` 组的机器包 → `GET /v1/machines`（机器键是包 id，不是下标）。
#[tokio::test]
async fn machines_project_the_element_ssh_group_by_package_id() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Nous-Elements");
    std::fs::create_dir_all(root.join("groups")).unwrap();
    std::fs::create_dir_all(root.join("packages")).unwrap();
    std::fs::write(
        root.join("groups/element-ssh.json"),
        serde_json::to_string_pretty(&json!({
            "id": "element-ssh", "name": "SSH 机器", "packages": ["build-host"]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("packages/build-host.json"),
        serde_json::to_string_pretty(&json!({
            "id": "build-host", "name": "构建机", "kind": "machine",
            "user": "builder", "host": "10.0.0.9", "port": 2222,
            "defaultCwd": "/workspace",
            "privateKeyRef": "credential://ssh-build-host",
            "futureField": { "kept": true }
        }))
        .unwrap(),
    )
    .unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "t@e"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);

    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/machines", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "elements");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{body}");
    assert_eq!(items[0]["name"], "build-host", "机器键 = 包 id");
    assert_eq!(items[0]["label"], "构建机");
    assert_eq!(items[0]["addr"], "10.0.0.9");
    assert_eq!(items[0]["user"], "builder");
    assert_eq!(items[0]["port"], 2222);
    assert_eq!(items[0]["defaultCwd"], "/workspace");
    assert_eq!(items[0]["sourceElement"], "element-ssh/machine/build-host");
    assert_eq!(items[0]["privateKeyRef"], "credential://ssh-build-host");
    assert_eq!(items[0]["futureField"]["kept"], true, "未知字段原样透传");
    // `machines` 与 `items` 是同一份（老客户端读前一个）。
    assert_eq!(body["machines"], body["items"]);
}

/// #172 §3.3：私钥值（或私钥路径）不能写进元素库 —— 只认 `credential://` 引用。
#[tokio::test]
async fn an_inline_private_key_is_refused_before_it_reaches_git() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let before = commits(&root);
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/elements/packages/build-host",
        Some(json!({ "fields": {
            "id": "build-host", "name": "构建机", "kind": "machine",
            "user": "builder", "host": "10.0.0.9",
            "privateKey": "-----BEGIN OPENSSH PRIVATE KEY-----"
        } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["field"], "privateKey", "{body}");
    assert!(
        body["problem"].as_str().unwrap().contains("privateKeyRef"),
        "要说清楚下一步写什么：{body}"
    );
    assert_eq!(commits(&root), before, "拒掉就不许留提交");
}
