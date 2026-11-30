//! #116：扩展回滚 —— `history` 带 version/summary，`POST /v1/repos/extend/rollback`
//! **checkout 到工作区就停**（不 commit / 不 push / HEAD 不变）。
//!
//! 判据只打 HTTP 面与盘上事实：history 的字段来源、回滚后的文件内容、HEAD 没动、
//! `filesChanged` 的路径、以及四条错误语义（400 非法 hash / 404 版本不存在 /
//! 404 仓不支持回滚 / 409 同名发布中）。

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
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

fn fixture(kind: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(kind);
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

fn state_with(kind: &str, root: &Path) -> Arc<AppState> {
    AppState::with_source(common::FakeSource::two_sessions()).with_repos_for_test(kind, root)
}

fn app_with(kind: &str, root: &Path) -> axum::Router {
    router(state_with(kind, root))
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

fn manifest(name: &str, version: &str, summary: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "name": name,
        "version": version,
        "summary": summary,
        "category": ["工具"],
        "entry": "index.js",
    }))
    .unwrap()
        + "\n"
}

/// 一个扩展目录：`nous.json` + 入口文件（内容带上版本，方便断言盘上回到哪一版）。
fn extension(root: &Path, name: &str, version: &str, summary: &str) {
    std::fs::create_dir_all(root.join(name)).unwrap();
    std::fs::write(root.join(name).join("nous.json"), manifest(name, version, summary)).unwrap();
    std::fs::write(
        root.join(name).join("index.js"),
        format!("// {version}\nexport default () => '{version}';\n"),
    )
    .unwrap();
}

/// 发布：只提交该扩展目录（真实用户走 `POST /v1/extensions/publish`，这里直接落一笔提交，
/// 判据关心的是「历史里有什么」而不是发布按钮怎么攒路径）。
fn publish(root: &Path, name: &str, message: &str) -> String {
    git(root, &["add", "--", &format!("{name}/")]);
    git(root, &["commit", "-qm", message]);
    git(root, &["rev-parse", "HEAD"])
}

async fn history(app: &axum::Router, kind: &str, name: &str) -> Vec<Value> {
    let (status, body) = call(
        app,
        "GET",
        &format!("/v1/repos/{kind}/history?name={name}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "history 要 200：{body}");
    body["items"].as_array().cloned().unwrap_or_default()
}

// ── history 的 version / summary ────────────────────────────────────────────

#[tokio::test]
async fn history_carries_version_and_summary_from_that_commits_manifest() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);

    extension(&root, "tool-journal", "0.1.0", "记日志");
    publish(&root, "tool-journal", "发布 0.1.0");
    extension(&root, "tool-journal", "0.2.0", "记更好的日志");
    publish(&root, "tool-journal", "发布 0.2.0");

    let items = history(&app, "extend", "tool-journal").await;
    assert_eq!(items.len(), 2, "两版 = 两条：{items:?}");
    assert_eq!(items[0]["version"], json!("0.2.0"), "新在前：{items:?}");
    assert_eq!(items[0]["summary"], json!("记更好的日志"), "{items:?}");
    assert_eq!(items[1]["version"], json!("0.1.0"), "旧在后：{items:?}");
    assert_eq!(items[1]["summary"], json!("记日志"), "{items:?}");
    // 老四格照旧，加字段不许挤掉它们。
    for item in &items {
        assert!(
            item["hash"].as_str().is_some_and(|h| h.len() == 40),
            "hash 是完整 sha：{item}"
        );
        assert!(item["at"].as_str().is_some_and(|t| !t.is_empty()), "{item}");
        assert!(item["actor"].is_string(), "{item}");
        assert!(item["message"].is_string(), "{item}");
    }
}

/// 验收第 1 条：改一个文件**不发布** → history 第一条的 version 仍是上一次发布的值。
#[tokio::test]
async fn unpublished_edits_do_not_change_the_history_version() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);

    extension(&root, "tool-journal", "0.1.0", "记日志");
    publish(&root, "tool-journal", "发布 0.1.0");
    // 盘上改成 0.9.9，但不提交：历史是「发生过什么」，不是「盘上现在写着什么」。
    extension(&root, "tool-journal", "0.9.9", "还没发");
    git(&root, &["status", "--porcelain"]);

    let items = history(&app, "extend", "tool-journal").await;
    assert_eq!(items.len(), 1, "没提交就没有第二条：{items:?}");
    assert_eq!(items[0]["version"], json!("0.1.0"), "取自提交里的清单：{items:?}");
    assert_eq!(items[0]["summary"], json!("记日志"), "{items:?}");
}

/// 清单里没有 version / summary 的键 → 那两个键整个省略（不是空串）。
#[tokio::test]
async fn history_omits_the_keys_when_the_manifest_has_none() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);

    std::fs::create_dir_all(root.join("bare")).unwrap();
    std::fs::write(
        root.join("bare/nous.json"),
        "{\"name\":\"bare\",\"entry\":\"index.js\"}\n",
    )
    .unwrap();
    std::fs::write(root.join("bare/index.js"), "export default () => 1;\n").unwrap();
    publish(&root, "bare", "发布 bare");

    let items = history(&app, "extend", "bare").await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(
        items[0].get("version").is_none(),
        "没有就省略这个键，不是空串：{items:?}"
    );
    assert!(
        items[0].get("summary").is_none(),
        "没有就省略这个键，不是空串：{items:?}"
    );
}

// ── rollback ────────────────────────────────────────────────────────────────

/// 验收第 2 条：回滚到上一条只动该扩展的提交 → 盘上回到旧快照、HEAD 未变、
/// `filesChanged` 列出被覆盖的路径。
#[tokio::test]
async fn rollback_restores_the_working_tree_and_leaves_head_alone() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);

    extension(&root, "tool-journal", "0.1.0", "记日志");
    let first = publish(&root, "tool-journal", "发布 0.1.0");
    extension(&root, "tool-journal", "0.2.0", "记更好的日志");
    publish(&root, "tool-journal", "发布 0.2.0");
    let head_before = git(&root, &["rev-parse", "HEAD"]);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": first })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rollback 要 200：{body}");
    assert_eq!(body["name"], json!("tool-journal"), "{body}");
    assert_eq!(body["hash"], json!(first), "回执要原样给回目标 hash：{body}");
    assert_eq!(
        body["head"],
        json!(head_before.chars().take(7).collect::<String>()),
        "HEAD 没动：{body}"
    );

    let manifest_on_disk =
        std::fs::read_to_string(root.join("tool-journal/nous.json")).unwrap();
    assert!(
        manifest_on_disk.contains("\"0.1.0\""),
        "盘上要回到旧快照：{manifest_on_disk}"
    );
    let entry = std::fs::read_to_string(root.join("tool-journal/index.js")).unwrap();
    assert!(entry.contains("0.1.0"), "入口文件也要回去：{entry}");

    // HEAD 与分支一个字节都没挪：回滚不是提交。
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head_before, "HEAD 不许动");
    assert_eq!(
        git(&root, &["rev-list", "--count", "HEAD"]),
        "3",
        "不许落新提交（init + 两次发布）"
    );

    let changed: Vec<String> = body["filesChanged"]
        .as_array()
        .expect("filesChanged 是数组")
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_string())
        .collect();
    let mut sorted = changed.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        vec![
            "tool-journal/index.js".to_string(),
            "tool-journal/nous.json".to_string(),
        ],
        "filesChanged 是相对仓根的路径：{body}"
    );

    // 回滚之后这些路径真的在 git status 里（Desk 的确认层 / 横幅靠它）。
    let porcelain = git(&root, &["status", "--porcelain", "--", "tool-journal/"]);
    for path in &changed {
        assert!(
            porcelain.contains(path.as_str()),
            "git status 要显示 {path}：{porcelain}"
        );
    }

    // 历史没多一条（回滚不提交，所以也不会自己变成一条历史）。
    assert_eq!(
        history(&app, "extend", "tool-journal").await.len(),
        2,
        "回滚不许制造历史条目"
    );
}

/// 验收第 3 条：目标 hash 属于**别的目录**的提交 → 只动 `<name>/`，别的目录原样。
#[tokio::test]
async fn rolling_back_to_a_commit_of_another_directory_leaves_it_alone() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);

    extension(&root, "tool-journal", "0.1.0", "记日志");
    extension(&root, "other-ext", "0.1.0", "另一个扩展");
    let both = publish(&root, "tool-journal", "发布两条");
    // `both` 这次提交同时带着两个目录：拿它当回滚目标时 pathspec 只到 `tool-journal/`。
    let other_commit = {
        git(&root, &["add", "--", "other-ext/"]);
        git(&root, &["commit", "-qm", "只改 other-ext"]);
        git(&root, &["rev-parse", "HEAD"])
    };
    assert_ne!(both, other_commit);
    extension(&root, "tool-journal", "0.2.0", "记更好的日志");
    publish(&root, "tool-journal", "发布 0.2.0");

    let other_before = std::fs::read_to_string(root.join("other-ext/index.js")).unwrap();

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": other_commit })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_eq!(
        std::fs::read_to_string(root.join("other-ext/index.js")).unwrap(),
        other_before,
        "别的目录一个字节都不许动"
    );
    assert!(
        std::fs::read_to_string(root.join("tool-journal/nous.json"))
            .unwrap()
            .contains("\"0.1.0\""),
        "自己那一半回到目标提交里的样子"
    );
    for path in body["filesChanged"].as_array().unwrap() {
        let path = path.as_str().unwrap_or_default();
        assert!(
            path.starts_with("tool-journal/"),
            "filesChanged 只许出现本扩展的路径：{path}"
        );
    }
}

#[tokio::test]
async fn a_hash_that_is_not_hex_is_a_400() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);
    extension(&root, "tool-journal", "0.1.0", "记日志");
    publish(&root, "tool-journal", "发布 0.1.0");

    for bad in ["", "zzzz", "HEAD", "0.1.0", "abc/../def"] {
        let (status, body) = call(
            &app,
            "POST",
            "/v1/repos/extend/rollback",
            Some(json!({ "name": "tool-journal", "hash": bad })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "hash {bad:?} 不是 [0-9a-f]+ → 400：{body}"
        );
    }
}

#[tokio::test]
async fn an_unknown_commit_is_404() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);
    extension(&root, "tool-journal", "0.1.0", "记日志");
    publish(&root, "tool-journal", "发布 0.1.0");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": "deadbee" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "版本不存在要 404：{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|text| text.contains("该版本不存在")),
        "回包要人话：{body}"
    );
}

/// 只接受 `repo = extend`：别的仓（技能 / 提示词）回 404「该仓不支持回滚」。
#[tokio::test]
async fn a_repo_other_than_extend_is_404() {
    let (_tmp, root) = fixture("skills");
    let app = app_with("skills", &root);
    std::fs::create_dir_all(root.join("some-skill")).unwrap();
    std::fs::write(root.join("some-skill/SKILL.md"), "---\nname: some-skill\n---\n").unwrap();
    git(&root, &["add", "--", "some-skill/"]);
    git(&root, &["commit", "-qm", "发布技能"]);
    let hash = git(&root, &["rev-parse", "HEAD"]);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/skills/rollback",
        Some(json!({ "name": "some-skill", "hash": hash })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "非 extend 要 404：{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|text| text.contains("该仓不支持回滚")),
        "回包要人话：{body}"
    );
    // 而且一个字节都没动：仓不支持就是什么都不做。
    assert_eq!(
        git(&root, &["status", "--porcelain"]),
        "",
        "被拒的回滚不许留脏"
    );
}

/// 同名 unit 正在发布（仓写锁被占用）→ 409，不许当成功、不许排队等。
#[tokio::test]
async fn a_publish_in_flight_blocks_rollback_with_409() {
    let (_tmp, root) = fixture("extend");
    let state = state_with("extend", &root);
    let app = router(state.clone());
    extension(&root, "tool-journal", "0.1.0", "记日志");
    let first = publish(&root, "tool-journal", "发布 0.1.0");
    extension(&root, "tool-journal", "0.2.0", "记更好的日志");
    publish(&root, "tool-journal", "发布 0.2.0");

    // 拿住同一个 `Repo` 实例的写锁 —— 那就是「发布正在进行」的形状。
    //
    // 锁在**另一个线程**里拿（不是本 async 函数）：`MutexGuard` 跨 `.await` 会被
    // `clippy::await_holding_lock` 判为隐患，而这里要的恰恰是「别人持锁、我发请求」。
    let permit = state.repo("extend").expect("extend 已装配").write_permit();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _guard = permit.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        held_tx.send(()).expect("锁已拿住");
        let _ = release_rx.recv();
    });
    held_rx.recv().expect("等持锁线程就位");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": first })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "发布进行中要 409：{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|text| text.contains("正在发布")),
        "回包要人话：{body}"
    );
    release_tx.send(()).expect("放锁");
    holder.join().expect("持锁线程退出");

    // 锁放掉之后立刻能回滚（409 不是永久状态）。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": first })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "锁放掉要能重试：{body}");
}

/// 同一个 hash 回滚两次结果相同（天然幂等），不要求 requestId。
#[tokio::test]
async fn rolling_back_twice_to_the_same_hash_is_idempotent() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);
    extension(&root, "tool-journal", "0.1.0", "记日志");
    let first = publish(&root, "tool-journal", "发布 0.1.0");
    extension(&root, "tool-journal", "0.2.0", "记更好的日志");
    publish(&root, "tool-journal", "发布 0.2.0");

    let (status, first_body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": first })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first_body}");
    let after_first = git(&root, &["status", "--porcelain", "--", "tool-journal/"]);

    let (status, second_body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": first })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "第二次也要 200：{second_body}");
    assert_eq!(
        git(&root, &["status", "--porcelain", "--", "tool-journal/"]),
        after_first,
        "同一 hash checkout 两次，盘上状态必须一样"
    );
}

/// 回滚**只**碰盘：之后 `POST /v1/extensions/publish` 才让引擎看到旧版。
///
/// 这条守的是「回滚 ≠ 发布」那条铁律 —— 判据是「回滚之后仓里仍然 dirty」，
/// 因为 dirty 正是「还没发布」的证据。
#[tokio::test]
async fn rollback_leaves_the_repo_dirty_until_a_publish() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);
    extension(&root, "tool-journal", "0.1.0", "记日志");
    let first = publish(&root, "tool-journal", "发布 0.1.0");
    extension(&root, "tool-journal", "0.2.0", "记更好的日志");
    publish(&root, "tool-journal", "发布 0.2.0");

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": first })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, repo_status) = call(&app, "GET", "/v1/repos/extend/status", None).await;
    assert_eq!(
        repo_status["dirty"],
        json!(true),
        "回滚完仓该是脏的（等用户点发布）：{repo_status}"
    );
    // 暂停一小会儿确认没有后台提交（回滚路径里没有 commit，别让异步任务偷偷补一笔）。
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        git(&root, &["rev-list", "--count", "HEAD"]),
        "3",
        "回滚之后也不许自己补提交"
    );
}

/// 票面验收第 5 条：回滚本身不生效 —— 之后 `POST /v1/extensions/publish` 才把旧版
/// 落成一次提交，引擎读的才是旧版。
///
/// 这条把「回滚 → 发布」两段串起来判：回滚后 HEAD 不动、仓是脏的；发布后 HEAD 前进
/// 一笔，且那笔提交里 `<name>/nous.json` 是**旧**版本号。
#[tokio::test]
async fn the_old_version_only_lands_after_an_explicit_publish() {
    let (_tmp, root) = fixture("extend");
    let app = app_with("extend", &root);
    extension(&root, "tool-journal", "0.1.0", "记日志");
    let first = publish(&root, "tool-journal", "发布 0.1.0");
    extension(&root, "tool-journal", "0.2.0", "记更好的日志");
    publish(&root, "tool-journal", "发布 0.2.0");
    let head_before = git(&root, &["rev-parse", "HEAD"]);

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/extend/rollback",
        Some(json!({ "name": "tool-journal", "hash": first })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        git(&root, &["rev-parse", "HEAD"]),
        head_before,
        "回滚不许推进 HEAD"
    );
    // 引擎此刻看到的仍是已发布的那一版（HEAD 里是 0.2.0）。
    assert!(
        git(&root, &["show", "HEAD:tool-journal/nous.json"]).contains("\"0.2.0\""),
        "回滚只改盘，已发布的那一版还是 0.2.0"
    );

    // 再点发布：这时才落一笔新提交，内容是旧版。
    let (status, published) = call(
        &app,
        "POST",
        "/v1/extensions/publish",
        Some(json!({ "message": "回滚到 0.1.0" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "publish 要 200：{published}");
    assert!(
        published["commit"].as_str().is_some_and(|c| !c.is_empty()),
        "发布要落一笔提交：{published}"
    );
    assert_ne!(
        git(&root, &["rev-parse", "HEAD"]),
        head_before,
        "发布之后 HEAD 才前进"
    );
    assert!(
        git(&root, &["show", "HEAD:tool-journal/nous.json"]).contains("\"0.1.0\""),
        "发布之后引擎读到的才是旧版"
    );
    // 发布完盘上干净了（回滚造成的脏被这次提交收走）。
    assert_eq!(
        git(&root, &["status", "--porcelain", "--", "tool-journal/"]),
        "",
        "发布之后这个扩展不再脏"
    );
}
