//! #95：触发器工程面（n8qkkj 的宿主）—— 一个触发器 = 盘上一个 cargo 项目。
//!
//! 与 `/v1/triggers` 的定义面分开测：这里只认目录、文件、etag、git、归档和发布。

mod common;

use std::path::Path;
use std::process::Command;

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
        "summary": "测试用触发器",
        "category": ["日常"],
        "binary": name,
        "params": [
            { "name": "at", "type": "epoch", "label": "每天几点", "required": true },
            { "name": "tone", "type": "select", "label": "语气", "options": ["简洁", "详细"] }
        ]
    }))
    .unwrap()
}

fn project(root: &Path, name: &str) {
    std::fs::create_dir_all(root.join(name).join("src")).unwrap();
    std::fs::write(root.join(name).join("nous.json"), manifest(name) + "\n").unwrap();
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

#[tokio::test]
async fn empty_repo_still_reports_repo_block() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(status, StatusCode::OK, "空仓也要 200：{body}");
    assert_eq!(body["triggers"], json!([]));
    assert_eq!(body["archived"], json!([]));
    assert_eq!(body["repo"]["branch"], json!("main"));
    assert!(body["repo"]["head"].as_str().is_some_and(|h| h.len() == 7));
}

#[tokio::test]
async fn create_writes_a_compilable_skeleton_without_committing() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/create",
        Some(json!({
            "name": "morning-review",
            "summary": "每天按昨天的日志起一条复盘",
            "category": ["日常", "日常/复盘"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create 200：{body}");
    for file in ["nous.json", "Cargo.toml", "src/main.rs", "README.md"] {
        assert!(root.join("morning-review").join(file).is_file(), "缺 {file}");
    }
    // 建完不提交：HEAD 里没有它，清单里 tracked=false。
    let head_files = git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]);
    assert!(!head_files.contains("morning-review"), "create 不许提交：{head_files}");
    let (_, list) = call(&app, "GET", "/v1/trigger-projects", None).await;
    let item = list["triggers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "morning-review")
        .expect("清单里有新建的这一条");
    assert_eq!(item["tracked"], json!(false));
    assert!(item["error"].is_null(), "骨架必须过内容闸：{item}");
    assert_eq!(item["params"].as_array().unwrap().len(), 0);
    // 骨架是真能编译的（j1900 真机首次发布就是在这里炸的：println! 里裸 `{}`）。
    let target = _tmp.path().join("skeleton-target");
    let out = Command::new("cargo")
        .args(["check", "--quiet", "--manifest-path"])
        .arg(root.join("morning-review/Cargo.toml"))
        .env("CARGO_TARGET_DIR", &target)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "骨架编不过：{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn archive_works_for_an_unpublished_project() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/create",
        Some(json!({ "name": "never-published" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 没发布过（index 里没它）也要能归档 —— `git mv` 之前先把目录纳入跟踪。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/archive",
        Some(json!({ "name": "never-published" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!root.join("never-published").exists());
    assert!(root.join(".archive/never-published").is_dir());
    let (_, list) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert!(list["archived"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["name"] == "never-published"));
}

#[tokio::test]
async fn create_rejects_bad_names_and_existing_dirs() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    for bad in ["Morning", "a", "../x", "has space"] {
        let (status, body) = call(
            &app,
            "POST",
            "/v1/trigger-projects/create",
            Some(json!({ "name": bad })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "坏名字必须 400：{bad} {body}");
    }
    project(&root, "taken");
    let (status, _) = call(
        &app,
        "POST",
        "/v1/trigger-projects/create",
        Some(json!({ "name": "taken" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn file_roundtrip_uses_etag_and_409_on_stale_base() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    let app = app_with(&root);

    let (status, files) = call(
        &app,
        "GET",
        "/v1/trigger-projects/files?name=daily-digest",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{files}");
    let paths: Vec<&str> = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["nous.json", "src/main.rs", "Cargo.toml"], "{files}");

    let (_, file) = call(
        &app,
        "GET",
        "/v1/trigger-projects/file?name=daily-digest&path=nous.json",
        None,
    )
    .await;
    let etag = file["etag"].as_str().unwrap().to_string();
    assert!(file["text"].as_str().unwrap().contains("daily-digest"));

    let (status, saved) = call(
        &app,
        "PUT",
        "/v1/trigger-projects/file",
        Some(json!({
            "name": "daily-digest",
            "path": "nous.json",
            "text": file["text"].as_str().unwrap().replace("测试用触发器", "测试用触发器 v2"),
            "base": etag,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "第一次保存成功：{saved}");

    // 旧 etag 再存一次 → 409，且盘上内容不变（没有静默覆盖）。
    let (status, body) = call(
        &app,
        "PUT",
        "/v1/trigger-projects/file",
        Some(json!({
            "name": "daily-digest",
            "path": "nous.json",
            "text": "{\"name\":\"daily-digest\"}",
            "base": etag,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "旧 etag 必须 409：{body}");
    let disk = std::fs::read_to_string(root.join("daily-digest/nous.json")).unwrap();
    assert!(disk.contains("测试用触发器"), "409 不许落盘：{disk}");
}

#[tokio::test]
async fn categories_add_rename_remove_rewrite_manifests() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    let app = app_with(&root);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/categories",
        Some(json!({ "op": "add", "name": "日常/摘录" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["categories"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "日常/摘录"));

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/categories",
        Some(json!({ "op": "rename", "name": "日常", "to": "每天" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let manifest_text = std::fs::read_to_string(root.join("daily-digest/nous.json")).unwrap();
    assert!(manifest_text.contains("每天"), "改名要重写 nous.json：{manifest_text}");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/categories",
        Some(json!({ "op": "remove", "name": "每天" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let manifest_text = std::fs::read_to_string(root.join("daily-digest/nous.json")).unwrap();
    let manifest_json: Value = serde_json::from_str(&manifest_text).unwrap();
    assert_eq!(manifest_json["category"], json!([]), "删除连子类一起摘：{manifest_text}");
    let (_, list) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(list["triggers"][0]["category"], json!([]));
}

#[tokio::test]
async fn publish_commits_without_a_repo_identity() {
    // j1900 实测：服务账号没有 ~/.gitconfig，而 nous_repo 隔离了全局配置。
    // 身份必须由 git() 自己注入，否则发布卡在「作者身份未知」。
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("triggers");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("README.md"), "init\n").unwrap();
    git(&root, &["add", "README.md"]);
    // 初始化提交显式带身份；之后仓里**不留**任何 user.name/email 配置。
    git(&root, &["-c", "user.name=T", "-c", "user.email=t@e", "commit", "-qm", "init"]);
    let listed = git(&root, &["config", "--local", "--list"]);
    assert!(!listed.contains("user.name"), "夹具不该带身份：{listed}");

    project(&root, "no-identity");
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "no-identity" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["committed"], true, "{body}");
    assert!(body["commit"].as_str().unwrap_or_default().len() >= 7, "{body}");
}

#[tokio::test]
async fn untracked_project_makes_the_repo_dirty() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (_, clean) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(clean["repo"]["dirty"], false);
    project(&root, "fresh-one");
    let (_, dirty) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(dirty["repo"]["dirty"], true, "未跟踪的新项目也要算脏：{dirty}");
    assert!(
        dirty["repo"]["dirtyCount"].as_u64().unwrap_or(0) >= 1,
        "脏路径数要跟着算：{dirty}"
    );
}

#[tokio::test]
async fn categories_come_from_manifests_when_file_is_missing() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    let manifest_path = root.join("daily-digest/nous.json");
    let mut value: Value = serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    value["category"] = json!(["日常", "日常/摘录"]);
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    // 旧仓没有 categories.json；类别只写在 nous.json 里。
    assert!(!root.join("categories.json").exists());
    let app = app_with(&root);
    let (status, body) = call(&app, "GET", "/v1/trigger-projects/categories", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let categories: Vec<&str> = body["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(categories.contains(&"日常"), "在用类别要进词表：{body}");
    assert!(categories.contains(&"日常/摘录"), "前缀祖先要进词表：{body}");
    let (_, list) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert!(list["categories"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "日常"));
}

#[tokio::test]
async fn archive_restore_purge_round_trip() {
    let (_tmp, root) = fixture();
    project(&root, "daily-digest");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "add daily-digest"]);
    let app = app_with(&root);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/archive",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "archive 200：{body}");
    assert!(root.join(".archive/daily-digest").is_dir());
    let (_, list) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(list["triggers"], json!([]), "归档后清单不返回：{list}");
    assert_eq!(list["archived"][0]["name"], json!("daily-digest"));

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/restore",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore 200：{body}");
    assert!(root.join("daily-digest").is_dir());
    assert!(!root.join(".archive/daily-digest").exists());

    // 没归档就 purge → 404；归档之后才能真删。
    let (status, _) = call(
        &app,
        "POST",
        "/v1/trigger-projects/purge",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    call(
        &app,
        "POST",
        "/v1/trigger-projects/archive",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/purge",
        Some(json!({ "name": "daily-digest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "purge 200：{body}");
    assert!(!root.join(".archive/daily-digest").exists());
}

#[tokio::test]
async fn broken_manifest_is_a_card_error_not_a_500() {
    let (_tmp, root) = fixture();
    project(&root, "bad-trigger");
    std::fs::write(
        root.join("bad-trigger/nous.json"),
        r#"{"name":"bad-trigger","version":"0.1.0","summary":"x","params":[{"name":"a","type":"percent"}]}"#,
    )
    .unwrap();
    let app = app_with(&root);
    let (status, list) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(status, StatusCode::OK, "坏清单也要能列：{list}");
    let item = &list["triggers"][0];
    assert_eq!(item["name"], json!("bad-trigger"));
    assert!(item["error"].as_str().unwrap().contains("percent"), "{item}");
}

#[tokio::test]
async fn publish_runs_cargo_generates_index_and_commits() {
    let (_tmp, root) = fixture();
    project(&root, "tiny-trigger");
    // 项目里有一个没被 .gitignore 的 target/ 垃圾文件：发布只按显式文件清单 add。
    std::fs::create_dir_all(root.join("tiny-trigger/target")).unwrap();
    std::fs::write(root.join("tiny-trigger/target/junk"), "junk").unwrap();
    let app = app_with(&root);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "tiny-trigger" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "publish 200：{body}");
    assert_eq!(body["committed"], json!(true));
    assert_eq!(body["pushed"], json!(null), "fixture 没有远端：{body}");
    assert!(root.join("index.json").is_file(), "发布要生成 index.json");
    let names = git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]);
    assert!(names.contains("tiny-trigger/nous.json"), "{names}");
    assert!(names.contains("index.json"), "{names}");
    // 再发一次：源码与清单都没变，是幂等的 200，而不是「nothing to commit」422。
    let (again, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "tiny-trigger" })),
    )
    .await;
    assert_eq!(again, StatusCode::OK, "{body}");
    assert_eq!(body["committed"], json!(false), "{body}");
    assert!(!names.contains("target/"), "target 不许进提交：{names}");
    assert!(!names.contains("junk"), "target 里的文件不许进提交：{names}");

}

#[tokio::test]
async fn publish_reports_the_failing_stage() {
    let (_tmp, root) = fixture();
    std::fs::create_dir_all(root.join("broken-build/src")).unwrap();
    std::fs::write(root.join("broken-build/nous.json"), manifest("broken-build")).unwrap();
    std::fs::write(
        root.join("broken-build/Cargo.toml"),
        "[package]\nname = \"broken-build\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("broken-build/src/main.rs"),
        "fn main() { let _ = missing_symbol; }\n",
    )
    .unwrap();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "broken-build" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["stage"], json!("check"), "编译失败要说是 check：{body}");
    let head_files = git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]);
    assert!(!head_files.contains("broken-build"), "失败不许提交：{head_files}");
}

// ── 发布锁（#109）：同名进行中 409 + `stage:"lock"`，失败后立刻能重试 ──────────

/// 同步地打一次 publish —— 给 `spawn_blocking` 用（`call()` 是 async，阻塞线程上
/// 要跑它就得有自己的一次性 runtime）。
fn publish_blocking(root: &Path, name: &str) -> (StatusCode, Value) {
    let app = app_with(root);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": name })),
    ))
}

/// `cargo` 真起跑了吗 —— 它一启动就会建 `${TMPDIR}/nous-trigger-build/<name>`。
/// 这是「已经进到 check 阶段」的诚实信号（票面验收第 1 条要的正是这个时刻）。
fn cargo_started(name: &str) -> bool {
    std::env::temp_dir()
        .join("nous-trigger-build")
        .join(name)
        .is_dir()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn publish_in_flight_is_409_with_lock_stage_and_the_first_one_still_commits() {
    let (_tmp, root) = fixture();
    project(&root, "busy-trigger");
    // 上一次跑留下的 target 会让「cargo 起跑」的判据一开始就为真 —— 先清掉。
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("nous-trigger-build").join("busy-trigger"));

    let first = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || publish_blocking(&root, "busy-trigger"))
    };
    // 等到「cargo 已经起跑」为止：票面验收第 1 条要的是**check 阶段**打第二次，
    // 不是「锁刚拿到、cargo 还没起」。轮询而不是固定 sleep，慢机器上也不会假绿。
    let mut waited = 0;
    while !cargo_started("busy-trigger") {
        assert!(waited < 20_000, "第一次发布没进到 cargo check 阶段（等了 {waited}ms）");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 10;
    }

    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "busy-trigger" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "同名发布中必须 409：{body}");
    assert_eq!(body["stage"], json!("lock"), "409 要带 stage=lock：{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("正在发布"),
        "409 的 error 要说人话：{body}"
    );

    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK, "被挡的那次不许影响第一次：{body}");
    assert_eq!(body["committed"], json!(true), "{body}");

    // 票面验收第 3 条：两次发布后只有一条新提交。
    assert_eq!(
        git(&root, &["rev-list", "--count", "HEAD"]),
        "2",
        "init + 一次发布（第二次根本没进 cargo / commit）"
    );
    let subjects = git(&root, &["log", "--pretty=%s"]);
    assert_eq!(
        subjects.lines().filter(|line| line.contains("busy-trigger")).count(),
        1,
        "只该有一条 trigger(busy-trigger) 提交：{subjects}"
    );

    // 跑完锁要放掉，不然这个触发器再也发不出去。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "busy-trigger" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "跑完该能再发（幂等 200）：{body}");
    assert_eq!(body["committed"], json!(false), "没改动就不落新提交：{body}");
}

#[tokio::test]
async fn failed_publish_releases_the_lock_so_retry_is_not_409() {
    let (_tmp, root) = fixture();
    std::fs::create_dir_all(root.join("broken-lock/src")).unwrap();
    std::fs::write(root.join("broken-lock/nous.json"), manifest("broken-lock")).unwrap();
    std::fs::write(
        root.join("broken-lock/Cargo.toml"),
        "[package]\nname = \"broken-lock\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("broken-lock/src/main.rs"),
        "fn main() { let _ = missing_symbol; }\n",
    )
    .unwrap();
    let app = app_with(&root);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "broken-lock" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["stage"], json!("check"), "{body}");

    // 票面验收第 2 条：立刻再试 → 不 409，还是同一个 check 失败（锁已释放）。
    let (again, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "broken-lock" })),
    )
    .await;
    assert_eq!(
        again,
        StatusCode::UNPROCESSABLE_ENTITY,
        "锁已释放，不该 409：{body}"
    );
    assert_eq!(body["stage"], json!("check"), "{body}");
}

#[tokio::test]
async fn different_trigger_names_do_not_block_each_other() {
    let (_tmp, root) = fixture();
    // a 编得很慢（build.rs 睡 2s），b 应该照样能发出去 —— 锁只锁同名。
    std::fs::create_dir_all(root.join("slow-a/src")).unwrap();
    std::fs::write(root.join("slow-a/nous.json"), manifest("slow-a")).unwrap();
    std::fs::write(
        root.join("slow-a/Cargo.toml"),
        "[package]\nname = \"slow-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("slow-a/src/main.rs"),
        "fn main() { println!(\"{{\\\"fire\\\":false}}\"); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("slow-a/build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(2)); }\n",
    )
    .unwrap();
    project(&root, "quick-b");

    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("nous-trigger-build").join("slow-a"));
    let app = app_with(&root);
    let first = {
        let app = app.clone();
        tokio::spawn(async move {
            call(
                &app,
                "POST",
                "/v1/trigger-projects/publish",
                Some(json!({ "name": "slow-a" })),
            )
            .await
        })
    };
    // 轮询到 `slow-a` 真进到 cargo 阶段（它建 target 目录），不睡固定时长：
    // 慢机器上固定 300ms 可能还没取锁，那样这条判据就是空转的绿。
    let mut waited = 0;
    while !cargo_started("slow-a") {
        assert!(waited < 20_000, "slow-a 没进到 cargo 阶段（等了 {waited}ms）");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 10;
    }
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/publish",
        Some(json!({ "name": "quick-b" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "别的名字不许被挡：{body}");
    assert_eq!(body["committed"], json!(true), "{body}");
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK, "慢的那次照常完成：{body}");
}

// ── 排序（/v1/trigger-projects/order）──────────────────────────────────

fn names_of(body: &Value) -> Vec<String> {
    body["triggers"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item["name"].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn order_round_trips_and_reorders_the_list() {
    let (_tmp, root) = fixture();
    for name in ["alpha", "beta", "gamma"] {
        project(&root, name);
    }
    let app = app_with(&root);

    // 没排过：按名字。
    let (status, body) = call(&app, "GET", "/v1/trigger-projects/order", None).await;
    assert_eq!(status, StatusCode::OK, "GET order：{body}");
    assert_eq!(body["order"], json!(["alpha", "beta", "gamma"]));

    let (status, body) = call(
        &app,
        "PUT",
        "/v1/trigger-projects/order",
        Some(json!({ "order": ["gamma", "alpha", "beta"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT order：{body}");
    assert_eq!(body["order"], json!(["gamma", "alpha", "beta"]));

    // 落盘进工作树，但**不提交** —— 和 category 一样等「提交并推送」。
    assert!(root.join("order.json").is_file(), "order.json 没落盘");
    let porcelain = git(&root, &["status", "--porcelain"]);
    assert!(porcelain.contains("order.json"), "PUT 不许自己提交：{porcelain}");
    let committed = git(&root, &["show", "--pretty=format:", "--name-only", "HEAD"]);
    assert!(!committed.contains("order.json"), "order.json 不该已进 HEAD：{committed}");

    // 列表顺序跟着走 —— 不然拖完松手会弹回原来的位置。
    let (_, body) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(names_of(&body), vec!["gamma", "alpha", "beta"], "{body}");
}

#[tokio::test]
async fn order_drops_unknown_names_and_appends_missing_ones() {
    let (_tmp, root) = fixture();
    for name in ["alpha", "beta", "gamma"] {
        project(&root, name);
    }
    let app = app_with(&root);

    let (status, body) = call(
        &app,
        "PUT",
        "/v1/trigger-projects/order",
        Some(json!({ "order": ["gamma", "ghost"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT order：{body}");
    assert_eq!(
        body["order"],
        json!(["gamma", "alpha", "beta"]),
        "不存在的名字丢掉、漏掉的按名字补在后面：{body}"
    );
}

#[tokio::test]
async fn broken_order_file_falls_back_to_names() {
    let (_tmp, root) = fixture();
    for name in ["alpha", "beta"] {
        project(&root, name);
    }
    std::fs::write(root.join("order.json"), "{ 这不是 json\n").unwrap();
    let app = app_with(&root);

    let (status, body) = call(&app, "GET", "/v1/trigger-projects", None).await;
    assert_eq!(status, StatusCode::OK, "排序表坏了也要 200：{body}");
    assert_eq!(names_of(&body), vec!["alpha", "beta"]);
}

// ── #115：草稿清单校验（毫秒级，不读盘、不编译） ──────────────────────

/// 一份「五个毛病同框」的草稿：`summary` 缺、`name` ≠ 目录名、`params[0].type` 不认识、
/// `params[1].default` 与 type 打架、顶层多一个 `retries`。行号是手数的。
const DRAFT: &str = r#"{
  "name": "other-name",
  "version": "0.1.13",
  "category": ["事件"],
  "params": [
    {
      "name": "mode",
      "type": "enum"
    },
    {
      "name": "max_events",
      "type": "number",
      "default": "10"
    }
  ],
  "retries": 3
}
"#;

#[tokio::test]
async fn validate_returns_every_issue_of_a_draft_at_once() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/validate",
        Some(json!({ "name": "repo-watch", "manifest": DRAFT })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "validate 是只读的，200：{body}");
    assert_eq!(body["ok"], json!(false), "{body}");
    let issues = body["issues"].as_array().expect("issues 必须是数组");
    let fields: Vec<&str> = issues.iter().map(|i| i["field"].as_str().unwrap()).collect();
    assert_eq!(
        fields,
        vec!["summary", "name", "params[0].type", "params[1].default", "retries"],
        "一次回全部问题，不是遇到第一个就停：{body}"
    );
    // 行号对上草稿文本（1 起）；缺字段退到它所属的对象（顶层 → 1）。
    let line = |field: &str| {
        issues
            .iter()
            .find(|i| i["field"] == json!(field))
            .map(|i| i["line"].as_u64().unwrap())
            .unwrap_or(0)
    };
    assert_eq!(line("summary"), 1, "{body}");
    assert_eq!(line("name"), 2, "{body}");
    assert_eq!(line("params[0].type"), 8, "{body}");
    assert_eq!(line("params[1].default"), 13, "{body}");
    assert_eq!(line("retries"), 16, "{body}");
    assert!(issues.iter().all(|i| i["problem"].as_str().is_some_and(|p| !p.is_empty())));
}

#[tokio::test]
async fn validate_reads_the_draft_not_the_disk() {
    let (_tmp, root) = fixture();
    // 盘上是一份干净的清单；body 里的是另一份（名字还故意不同）。
    project(&root, "repo-watch");
    let before = std::fs::read_to_string(root.join("repo-watch/nous.json")).unwrap();
    // 这份 fixture 本身就让工作树脏（项目目录未跟踪）；判的是**前后不变**，不是「干净」。
    let status_before = git(&root, &["status", "--porcelain"]);
    let app = app_with(&root);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/validate",
        Some(json!({ "name": "repo-watch", "manifest": DRAFT })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], json!(false), "盘上干净、草稿坏了 → 必须说草稿坏：{body}");
    let fields: Vec<&str> = body["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["field"].as_str().unwrap())
        .collect();
    assert!(fields.contains(&"retries"), "{body}");
    // 只读：盘上一个字节没变，也没有新提交。
    assert_eq!(
        std::fs::read_to_string(root.join("repo-watch/nous.json")).unwrap(),
        before,
        "validate 不许写盘"
    );
    assert_eq!(
        git(&root, &["status", "--porcelain"]),
        status_before,
        "validate 不许动工作树"
    );
}

/// 草稿可以是**还没建**的项目：不读盘、不要求骨架（`Cargo.toml` / `src/main.rs`），
/// 也不要求目录存在 —— 建之前就该能问「这份清单行不行」。
#[tokio::test]
async fn validate_accepts_a_draft_for_a_project_that_does_not_exist_yet() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/validate",
        Some(json!({
            "name": "brand-new",
            "manifest": {
                "name": "brand-new",
                "version": "0.1.0",
                "summary": "还没建的项目",
                "category": [],
                "params": [{ "name": "at", "type": "epoch", "required": true }]
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], json!(true), "{body}");
    assert_eq!(body["issues"], json!([]), "{body}");
    assert!(!root.join("brand-new").exists(), "validate 不许建目录");
}

/// 未知字段原样透传：body 多带的键不吃 400，`manifest` 里的未知顶层键变成一条 issue。
#[tokio::test]
async fn validate_tolerates_unknown_body_keys() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/validate",
        Some(json!({
            "name": "alpha",
            "manifest": {
                "name": "alpha",
                "version": "0.1.0",
                "summary": "x",
                "category": [],
                "retries": 3
            },
            "requestId": "ignored-by-validate",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "未知 body 键不拦：{body}");
    assert_eq!(body["ok"], json!(false), "{body}");
    let issues = body["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{body}");
    assert_eq!(issues[0]["field"], json!("retries"));
    assert!(issues[0]["line"].as_u64().unwrap() >= 1);
}

/// `manifest` 不是对象 / 不是 JSON 形状 → 400 + `{error}`（不是 500，也不是空 issues）。
#[tokio::test]
async fn validate_rejects_a_manifest_that_is_not_an_object() {
    let (_tmp, root) = fixture();
    let app = app_with(&root);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/trigger-projects/validate",
        Some(json!({ "name": "alpha", "manifest": [1, 2, 3] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].is_string(), "{body}");
}
