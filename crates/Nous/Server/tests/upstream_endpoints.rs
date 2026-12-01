//! #77 接缝 B：`/v1/repos/:repo/{sources,upstream*}` 的 HTTP 形状与判据 1-5。

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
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
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    upstream: PathBuf,
    root: PathBuf,
    data: PathBuf,
    /// #103：元素库根（凭证包的元数据在这里）。
    elements: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let upstream = tmp.path().join("upstream-origin");
        let root = tmp.path().join("skills");
        let data = tmp.path().join("data");
        let elements = tmp.path().join("elements");
        for dir in [&upstream, &root, &data, &elements] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(elements.join("packages")).unwrap();
        git(&upstream, &["init", "-q"]);
        git(&upstream, &["config", "user.email", "t@e"]);
        git(&upstream, &["config", "user.name", "T"]);
        git(&upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        Self { _tmp: tmp, upstream, root, data, elements }
    }

    /// #103：落一份凭证包的元数据 + 值（元素库 json 里永远没有 `value` 键）。
    fn seed_credential(&self, id: &str, host: &str, ckind: &str, value: Value) {
        fs::create_dir_all(self.elements.join("packages")).unwrap();
        fs::write(
            self.elements.join(format!("packages/{id}.json")),
            serde_json::to_string_pretty(&json!({
                "id": id, "name": id, "kind": "credential", "host": host, "ckind": ckind,
            }))
            .unwrap(),
        )
        .unwrap();
        let path = self.data.join("credentials.json");
        let mut doc: Value = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({}));
        doc[id] = value;
        fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    }

    fn commit(&self, rel: &str, content: &str) -> String {
        let path = self.upstream.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        git(&self.upstream, &["add", rel]);
        git(&self.upstream, &["commit", "-qm", "add {rel}"]);
        git(&self.upstream, &["rev-parse", "HEAD"])
    }

    fn app(&self) -> axum::Router {
        let state = AppState::with_source(common::FakeSource::two_sessions())
            .with_repos_for_test("skills", &self.root)
            .with_repos_for_test("elements", &self.elements)
            .with_upstream_data_for_test(&self.data);
        router(state)
    }

    /// 把 `skills` 这条订阅搬到新地址：sources.json（check 用它）与镜像 origin
    /// （refresh 用它）一起改 —— 上游「没了」就是这两处一起指向 404。
    fn rehome(&self, url: &str) {
        let path = self.root.join("sources.json");
        let mut doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        doc["sources"][0]["url"] = json!(url);
        fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        let mirror = self.data.join("upstream/skills");
        if mirror.join(".git").is_dir() {
            git(&mirror, &["remote", "set-url", "origin", url]);
        }
    }
}

/// 一个只回固定状态码的假上游（404 / 401 / 410）：git 会把它当远端错误。
struct MockHttp {
    url: String,
}

impl MockHttp {
    fn status(code: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let response = format!(
                    "HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self { url: format!("http://{addr}/upstream.git") }
    }
}

/// 一个「没人听」的端口：连接立刻被拒 —— 网络抖那种失败。
fn refused_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}/upstream.git")
}

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri)
        .header("content-type", "application/json")
        .body(match body { Some(v) => Body::from(serde_json::to_vec(&v).unwrap()), None => Body::empty() })
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

fn source(url: &str) -> Value {
    json!({ "name": "skills", "url": url, "branch": "main" })
}

#[tokio::test]
async fn check_reports_newer_and_sync_pins_over_http() {
    let f = Fixture::new();
    let first = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();

    let (status, written) = call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    assert_eq!(status, StatusCode::OK, "sources 整份替换 200：{written}");

    // sources.json 是 {v, sources}；GET 要把 v 也摆出来，不能吞掉版本。
    let (_, doc) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(doc["v"], json!(1), "sources 文档要有 v：{doc}");
    let on_disk: Value = serde_json::from_str(&fs::read_to_string(f.root.join("sources.json")).unwrap()).unwrap();
    assert_eq!(on_disk["v"], json!(1), "sources.json 要写 v：{on_disk}");

    let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");
    assert_eq!(refreshed["head"], json!(first));

    let second = f.commit("demo/extra.md", "附件\n");
    let (status, checked) = call(&app, "POST", "/v1/repos/skills/upstream/check",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "check 200：{checked}");
    assert_eq!(checked["checks"][0]["head"], json!(second));

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["mirror_head"], json!(first));
    assert_eq!(row["pinned"], json!(first), "首拉基线：{row}");
    assert_eq!(row["newer"], json!(true), "远端 HEAD != pinned → newer");
    assert_eq!(row["drift"], json!(false));
    assert!(row.get("bytes").is_some() && row.get("entries").is_some(), "概览必须有 bytes/entries：{row}");

    let (status, synced) = call(&app, "POST", "/v1/repos/skills/upstream/sync",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "sync 200：{synced}");
    assert_eq!(synced["head"], json!(second));
    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["pinned"], json!(second), "sync 必须更新 pinned：{row}");
    assert_eq!(row["newer"], json!(false), "sync 后 newer 归零");

    // 别的端点不改 version：pin 之外只有首拉基线能写。
    let mtime_before = fs::metadata(f.root.join("sources.json")).unwrap().modified().unwrap();
    call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    call(&app, "GET", "/v1/repos/skills/upstream/file?name=skills&path=demo%2FSKILL.md", None).await;
    let (_, after_sources) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(after_sources["sources"][0]["version"]["commit"], json!(second));
    assert_eq!(fs::metadata(f.root.join("sources.json")).unwrap().modified().unwrap(), mtime_before, "只读端点不许重写 sources.json");

    let (status, pinned) = call(&app, "POST", "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills", "commit": first }))).await;
    assert_eq!(status, StatusCode::OK, "pin 200：{pinned}");
    assert_eq!(pinned["commit"], json!(first));
    let (_, final_overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(final_overview["sources"][0]["pinned"], json!(first));
}

#[tokio::test]
async fn drift_clears_after_refresh_over_http() {
    let f = Fixture::new();
    let first = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;

    let mirror = f.data.join("upstream/skills");
    fs::write(mirror.join("demo/SKILL.md"), "---\nname: demo\ndescription: 手改\n---\n").unwrap();

    let (_, drifted) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(drifted["sources"][0]["drift"], json!(true), "手改镜像文件 → drift：{drifted}");

    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (_, clean) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(clean["sources"][0]["mirror_head"], json!(first));
    assert_eq!(clean["sources"][0]["drift"], json!(false), "refresh 后 drift 清零：{clean}");
}

#[tokio::test]
async fn check_does_not_download_or_touch_mirror_files_over_http() {
    let f = Fixture::new();
    let first = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    f.commit("demo/extra.md", "上游新增\n");

    let mirror = f.data.join("upstream/skills");
    let before: Vec<_> = files_with_mtime(&mirror)
        .into_iter()
        .filter(|(p, _)| p.file_name().and_then(|n| n.to_str()) != Some("nous-check.json"))
        .collect();
    let objects_before = files_with_mtime(&mirror.join(".git/objects")).len();

    call(&app, "POST", "/v1/repos/skills/upstream/check", Some(json!({ "name": "skills" }))).await;
    assert_eq!(fs::metadata(f.data.join("upstream/skills/.git/nous-check.json")).is_ok(), true, "check 写缓存");
    // 2026-12-03 起 check **会**往镜像的 .git 里抓那个 commit 的树：
    // 逐条口径（`states`）要比「本地 vs 远端最新」，而远端最新那一版的树不在盘上。
    // 判据从「不下载对象」收窄成「不动工作树、不动 HEAD、不动 version」——
    // 那三条才是「check 只问不认」的实质（认版本是 pin / sync 的事）。
    let worktree: Vec<_> = before
        .iter()
        .filter(|(p, _)| !p.to_string_lossy().contains("/.git/"))
        .cloned()
        .collect();
    let after: Vec<_> = files_with_mtime(&mirror)
        .into_iter()
        .filter(|(p, _)| p.file_name().and_then(|n| n.to_str()) != Some("nous-check.json"))
        .filter(|(p, _)| !p.to_string_lossy().contains("/.git/"))
        .collect();
    assert_eq!(worktree, after, "check 不改工作树里任何文件");
    assert_eq!(git(&mirror, &["rev-parse", "HEAD"]), first, "check 不移动镜像 HEAD");
    let _ = objects_before;
}

#[tokio::test]
async fn adopt_writes_foot_and_file_states_over_http() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("demo/attach.md", "附件原文\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;

    let (status, tree) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert_eq!(status, StatusCode::OK, "tree 200：{tree}");
    assert!(tree["items"].as_array().is_some_and(|a| a.iter().any(|i| i["path"] == json!("demo/attach.md"))), "tree 列附件：{tree}");

    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/file?name=skills&path=demo%2Fattach.md", None).await;
    assert_eq!(status, StatusCode::OK, "file 200：{body}");
    assert_eq!(body["text"], json!("附件原文\n"));

    let (status, adopted) = call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "demo" }))).await;
    assert_eq!(status, StatusCode::OK, "adopt 200：{adopted}");
    let foot = adopted["foot"].as_str().expect("adopt 必须回 foot 标记");
    assert!(foot.starts_with("skills/demo@"), "foot 形状 source/path@commit：{foot}");
    let manifest: Value = serde_json::from_str(&fs::read_to_string(f.root.join("demo/nous.json")).unwrap()).unwrap();
    assert_eq!(manifest["upstream"], json!(foot), "foot 落进 nous.json");

    let (_, states) = call(&app, "GET", "/v1/repos/skills/upstream/files?name=skills&path=demo", None).await;
    assert!(states["files"].as_array().is_some_and(|a| a.iter().any(|f| f["path"] == "SKILL.md" && f["state"] == "same")), "same：{states}");

    fs::write(f.root.join("demo/attach.md"), "本地改过\n").unwrap();
    let (_, states) = call(&app, "GET", "/v1/repos/skills/upstream/files?name=skills&path=demo", None).await;
    assert!(states["files"].as_array().is_some_and(|a| a.iter().any(|f| f["path"] == "attach.md" && f["state"] == "diff")), "diff：{states}");

    fs::remove_file(f.root.join("demo/attach.md")).unwrap();
    let (_, states) = call(&app, "GET", "/v1/repos/skills/upstream/files?name=skills&path=demo", None).await;
    assert!(states["files"].as_array().is_some_and(|a| a.iter().any(|f| f["path"] == "attach.md" && f["state"] == "missing")), "missing：{states}");

    let (status, conflict) = call(&app, "POST", "/v1/repos/skills/upstream/copy",
        Some(json!({ "name": "skills", "path": "demo", "to": "demo" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "目标已存在 409：{conflict}");
}

#[tokio::test]
async fn overview_is_envelope_with_sources_and_errors() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;

    let (status, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(status, StatusCode::OK, "overview 200：{overview}");
    let rows = overview.get("sources").and_then(Value::as_array)
        .expect("overview 必须是 {{sources, errors}} 信封：{overview}");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["mirror"], json!("missing"));
    assert_eq!(rows[0]["pinned"], Value::Null, "没拉过镜像就没有 pinned");
    assert_eq!(rows[0]["newer"], json!(false), "没 check 过 → newer:false（打开面板不联网）");
    assert_eq!(rows[0]["drift"], json!(false));
    assert!(overview.get("errors").is_some_and(Value::is_array), "overview 必须有 errors 数组：{overview}");

    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (_, ready) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(ready["sources"][0]["mirror"], json!("ready"));
    assert!(ready["sources"][0].get("entries").is_some(), "概览必须报 entries：{ready}");
}

#[tokio::test]
async fn unknown_repo_is_400_and_unknown_source_is_400() {
    let f = Fixture::new();
    let app = f.app();
    let (status, _) = call(&app, "GET", "/v1/repos/unknown/upstream", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "not-subscribed" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

fn files_with_mtime(dir: &Path) -> Vec<(PathBuf, std::time::SystemTime)> {
    fn collect(dir: &Path, out: &mut Vec<(PathBuf, std::time::SystemTime)>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        out.push((path, meta.modified().unwrap()));
                    } else if meta.is_dir() {
                        collect(&path, out);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    collect(dir, &mut out);
    out
}

/// #99 preview：订之前先看货。**不写 sources.json、不留镜像**，只看「有几条、多大」。
#[tokio::test]
async fn preview_counts_homes_without_subscribing() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("demo/REFERENCE.md", "ref ref ref\n");
    f.commit("other/SKILL.md", "---\nname: other\ndescription: o\n---\nx\n");
    f.commit("no-skill/notes.md", "没有 SKILL.md 的目录不算\n");
    f.commit("nested/deep/SKILL.md", "---\nname: deep\ndescription: x\n---\n");
    let app = f.app();

    let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/preview",
        Some(json!({ "url": f.upstream.to_string_lossy(), "branch": "main" }))).await;
    // 本地路径不是仓地址 —— 预览会真跑 git，所以只认 http(s)/ssh/git。
    assert_eq!(status, StatusCode::BAD_REQUEST, "本地路径要挡掉：{body}");

    // 用 file:// 也不行（同上）。这里验的是**防御**，不是功能。
    let (status, _) = call(&app, "POST", "/v1/repos/skills/upstream/preview",
        Some(json!({ "url": format!("file://{}", f.upstream.to_string_lossy()) }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "file:// 要挡掉");

    // 真正的看货走 `preview_count` 的同一份算术（HTTP 那条要真远端，CI 里没有）。
    let up = nous_repo::Upstream::open(&f.root, &f.data).unwrap();
    let counted = up.preview_count_for_test(&f.upstream, "").unwrap();
    let homes: Vec<&str> = counted.homes.iter().map(|h| h.home.as_str()).collect();
    assert_eq!(homes, vec!["demo", "nested/deep", "other"], "只数含 SKILL.md 的目录：{homes:?}");
    assert_eq!(counted.entries, 3);
    assert!(counted.bytes > 0, "字节要大于 0");

    // 一次预览之后：sources.json 还是不存在（没订阅），data/preview 也不留。
    assert!(!f.root.join("sources.json").exists(), "preview 不许写 sources.json");
    assert!(!f.data.join("preview").exists(), "preview 不许留盘");
}

/// #99 states：**逐条**口径。源有新提交时，只有真的动了的那条技能算 `changed`。
#[tokio::test]
async fn states_are_per_skill_not_per_source() {
    let f = Fixture::new();
    let first = f.commit("research/SKILL.md", "---\nname: research\ndescription: d\n---\nbody\n");
    f.commit("tdd/SKILL.md", "---\nname: tdd\ndescription: t\n---\nt\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    // 两条都导进来（adopt 写脚标，states 只认这份脚标）。
    call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "research" }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "tdd" }))).await;

    // 全都一样的时候：remote 还没检查过 → unknown；local = same。
    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    assert_eq!(status, StatusCode::OK, "states 200：{body}");
    let rows = body["skills"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "只列导入过的：{body}");
    for row in rows {
        assert_eq!(row["local"], json!("same"), "本地和镜像一致：{row}");
        assert_eq!(row["remote"], json!("unknown"), "还没检查过：{row}");
    }

    // 远端只动 research 一条 → 检查后只有它 changed。
    f.commit("research/SKILL.md", "---\nname: research\ndescription: d\n---\nbody changed\n");
    let (_, checked) = call(&app, "POST", "/v1/repos/skills/upstream/check",
        Some(json!({ "name": "skills" }))).await;
    let states = &checked["checks"][0]["skills"].as_array().cloned().unwrap_or_default();
    assert!(!states.is_empty(), "check 要逐条算：{checked}");
    let (_, body) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    let research = body["skills"].as_array().unwrap().iter()
        .find(|r| r["name"] == json!("research")).unwrap().clone();
    let tdd = body["skills"].as_array().unwrap().iter()
        .find(|r| r["name"] == json!("tdd")).unwrap().clone();
    assert_eq!(research["remote"], json!("changed"), "research 变了：{research}");
    assert_eq!(tdd["remote"], json!("same"), "tdd 没变（源有新提交也不算）：{tdd}");

    // 本地改一个字 → local 变 drift（和 remote 是两个维度，不合并）。
    fs::write(f.root.join("research/NOTES.md"), "本地笔记\n").unwrap();
    let (_, body) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    let research = body["skills"].as_array().unwrap().iter()
        .find(|r| r["name"] == json!("research")).unwrap().clone();
    assert_eq!(research["local"], json!("drift"), "本地改过：{research}");
}

// ---------------------------------------------------------------- #102 死链稳定可判

/// 404：refresh 的错误对象带 `kind`（老字段 `error` 还在），概览常驻红标，
/// 但镜像还在 —— `tree` / `adopt` 照常。
#[tokio::test]
async fn dead_source_carries_kind_and_keeps_mirror_browsable() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    // 第二个源指向同一个本地仓（只是另一个名字）：验「坏的那条不影响别的」。
    let mut other = source(&f.upstream.to_string_lossy());
    other["name"] = json!("other");
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy()), other] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "other" }))).await;

    let gone = MockHttp::status(404);
    f.rehome(&gone.url);
    let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "上游死链是 502：{body}");
    assert_eq!(body["kind"], json!("repo-gone"), "错误对象要带 kind：{body}");
    assert_eq!(body["source"], json!("skills"), "错误对象要能定位源：{body}");
    assert!(body["error"].as_str().is_some_and(|e| !e.is_empty()), "老字段 error 还在：{body}");

    let (status, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(status, StatusCode::OK, "overview 200：{overview}");
    let row = &overview["sources"][0];
    assert_eq!(row["dead"], json!(true), "404 一次就判死：{row}");
    assert_eq!(row["dead_reason"], json!("repo-gone"));
    assert_eq!(row["mirror"], json!("ready"), "只报不降级：{row}");
    assert!(overview["errors"].as_array().is_some_and(|a| a.is_empty()), "死链不影响别的源：{overview}");
    let other_row = &overview["sources"][1];
    assert_eq!(other_row["name"], json!("other"));
    assert_eq!(other_row["dead"], json!(false), "别的源照常：{other_row}");
    assert_eq!(other_row["dead_reason"], Value::Null);

    // 死的是远端更新，不是库存：还能看、还能导入。
    let (status, tree) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert_eq!(status, StatusCode::OK, "镜像还在 → tree 照常：{tree}");
    let (status, adopted) = call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "demo" }))).await;
    assert_eq!(status, StatusCode::OK, "镜像还在 → adopt 照常：{adopted}");
}

/// 一次网络抖：`check` 的批量回执里坏的那条带 `kind`，但还不判死。
#[tokio::test]
async fn check_failure_reports_kind_without_marking_dead() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;

    f.rehome(&refused_url());
    // 批量（name 空）：别的源照问，坏的那条进 errors。
    let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/check",
        Some(json!({ "name": "" }))).await;
    assert_eq!(status, StatusCode::OK, "批量 check 一条坏不拖垮全部：{body}");
    assert_eq!(body["checks"].as_array().map(Vec::len), Some(0), "坏的那条不进 checks：{body}");
    let error = &body["errors"][0];
    assert_eq!(error["source"], json!("skills"));
    assert_eq!(error["kind"], json!("unreachable"), "网络抖要报 unreachable：{body}");
    assert!(error["error"].as_str().is_some_and(|e| !e.is_empty()), "老字段 error 还在：{body}");

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["dead"], json!(false), "一次抖动不判死：{row}");
    assert_eq!(row["dead_reason"], Value::Null);

    // 单条 check 失败 → 带 kind 的错误回执。
    let (status, one) = call(&app, "POST", "/v1/repos/skills/upstream/check",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "单条 check 失败是 502：{one}");
    assert_eq!(one["kind"], json!("unreachable"));
}

/// 401：凭证问题一次就判死（不会自愈）。
#[tokio::test]
async fn auth_failed_marks_dead_immediately() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;

    let denied = MockHttp::status(401);
    f.rehome(&denied.url);
    let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "401 是 502：{body}");
    assert_eq!(body["kind"], json!("auth-failed"), "401 要报 auth-failed：{body}");

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["dead"], json!(true), "一次就判死：{row}");
    assert_eq!(row["dead_reason"], json!("auth-failed"));
}

/// 超时/连不上：两次抖动不标 dead，第三次才升级成 `unreachable`。
#[tokio::test]
async fn unreachable_needs_three_strikes() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;

    f.rehome(&refused_url());
    for round in 1..nous_repo::DEAD_STRIKES {
        let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
            Some(json!({ "name": "skills" }))).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "第 {round} 次抖动 502：{body}");
        assert_eq!(body["kind"], json!("unreachable"));
        let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
        assert_eq!(overview["sources"][0]["dead"], json!(false), "第 {round} 次抖动不判死：{overview}");
    }
    let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["dead"], json!(true), "连续三振才判死：{row}");
    assert_eq!(row["dead_reason"], json!("unreachable"));
}

/// 上游死了就不知道远端是哪一版：已导入技能的 `remote` 一律 `unknown`。
#[tokio::test]
async fn states_reports_unknown_for_dead() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "demo" }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/check",
        Some(json!({ "name": "skills" }))).await;
    let (_, alive) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    assert_eq!(alive["skills"][0]["remote"], json!("same"), "远端没动 → same：{alive}");

    f.rehome(&MockHttp::status(404).url);
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    let (status, dead) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    assert_eq!(status, StatusCode::OK, "states 200：{dead}");
    assert_eq!(dead["skills"][0]["remote"], json!("unknown"), "死链源不许说 same：{dead}");
}

/// #100 purge：删镜像**只删镜像** —— `sources.json` 逐字节不变、已导入技能零变化。
#[tokio::test]
async fn purge_removes_mirror_but_keeps_sources_and_skill_library() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("demo/attach.md", "附件原文\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/adopt", Some(json!({ "name": "skills", "path": "demo" }))).await;

    let mirror = f.data.join("upstream/skills");
    assert!(mirror.join(".git").is_dir(), "先有镜像：{}", mirror.display());
    let sources_before = fs::read(f.root.join("sources.json")).unwrap();
    let skills_before = files_with_mtime(&f.root)
        .into_iter()
        .filter(|(p, _)| !p.ends_with("sources.json"))
        .map(|(p, _)| {
            let body = fs::read(&p).unwrap();
            (p, body)
        })
        .collect::<Vec<_>>();

    let (status, purged) = call(&app, "POST", "/v1/repos/skills/upstream/purge",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "purge 200：{purged}");
    assert_eq!(purged["ok"], json!(true));
    assert_eq!(purged["name"], json!("skills"));
    assert_eq!(purged["removed"], json!(true), "真删了要报 removed:true：{purged}");
    assert!(purged["bytes"].as_u64().is_some_and(|b| b > 0), "要报删掉多少字节：{purged}");

    assert!(!mirror.exists(), "purge 之后镜像目录必须消失：{}", mirror.display());
    assert_eq!(fs::read(f.root.join("sources.json")).unwrap(), sources_before, "sources.json 逐字节不变");
    let skills_after = files_with_mtime(&f.root)
        .into_iter()
        .filter(|(p, _)| !p.ends_with("sources.json"))
        .map(|(p, _)| {
            let body = fs::read(&p).unwrap();
            (p, body)
        })
        .collect::<Vec<_>>();
    assert_eq!(skills_after, skills_before, "已导入技能一个字节都不许动");
    // 订阅表还在 → 概览照常有一行，只是镜像缺了。
    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(overview["sources"].as_array().map(Vec::len), Some(1), "订阅不许被 purge 顺手删：{overview}");
    assert_eq!(overview["sources"][0]["mirror"], json!("missing"));
}

/// #100 purge 幂等：重复调用回同一个回执形状（`removed:false`），不写任何东西。
#[tokio::test]
async fn purge_is_idempotent() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;

    let (status, first) = call(&app, "POST", "/v1/repos/skills/upstream/purge",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["removed"], json!(true));

    let sources_before = fs::read(f.root.join("sources.json")).unwrap();
    let (status, second) = call(&app, "POST", "/v1/repos/skills/upstream/purge",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "重放也是成功，不是 404/500：{second}");
    assert_eq!(second["ok"], json!(true));
    assert_eq!(second["name"], json!("skills"));
    assert_eq!(second["removed"], json!(false), "本来就没有镜像：removed:false");
    assert_eq!(second["bytes"], json!(0));
    assert_eq!(fs::read(f.root.join("sources.json")).unwrap(), sources_before, "幂等：不写 sources.json");
    assert!(!f.data.join("upstream/skills").exists(), "幂等：不重建镜像");
}

/// #100 purge 的拒绝语义：源不在订阅表 → 404；名字不合法 → 400。
#[tokio::test]
async fn purge_unknown_source_is_404_and_bad_name_is_400() {
    let f = Fixture::new();
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;

    let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/purge",
        Some(json!({ "name": "not-subscribed" }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "没订阅这个名字 → 404，不是 200：{body}");

    for bad in ["../etc", "Skills", "", "a b"] {
        let (status, body) = call(&app, "POST", "/v1/repos/skills/upstream/purge",
            Some(json!({ "name": bad }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "名字不合法要 400（{bad}）：{body}");
    }
}

/// #100 orphan：脚标指向的源已不在订阅表 → 那条技能**照常列出来**，`remote:"orphan"`。
///
/// 旧口径在 `states_against` 里 `self.source(..).ok()` 失败就整张表清空，这条技能于是
/// 从 `states` 里静默蒸发：没 chip、不进带子、治理页看不见。
#[tokio::test]
async fn orphan_states_are_listed_not_dropped() {
    let f = Fixture::new();
    f.commit("research/SKILL.md", "---\nname: research\ndescription: d\n---\nbody\n");
    f.commit("tdd/SKILL.md", "---\nname: tdd\ndescription: t\n---\nt\n");
    // 第二条上游：验证「源被摘了但镜像还在」时 local 那一列照旧算得出来。
    let other = f._tmp.path().join("upstream-other");
    fs::create_dir_all(other.join("keeper")).unwrap();
    fs::write(other.join("keeper/SKILL.md"), "---\nname: keeper\ndescription: k\n---\nk\n").unwrap();
    git(&other, &["init", "-q"]);
    git(&other, &["config", "user.email", "t@e"]);
    git(&other, &["config", "user.name", "T"]);
    git(&other, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(&other, &["add", "keeper"]);
    git(&other, &["commit", "-qm", "keeper"]);
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [
        source(&f.upstream.to_string_lossy()),
        json!({ "name": "other", "url": other.to_string_lossy(), "branch": "main" }),
    ] }))).await;
    for name in ["skills", "other"] {
        let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
            Some(json!({ "name": name }))).await;
        assert_eq!(status, StatusCode::OK, "refresh {name} 200：{refreshed}");
    }
    call(&app, "POST", "/v1/repos/skills/upstream/adopt", Some(json!({ "name": "skills", "path": "research" }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/adopt", Some(json!({ "name": "skills", "path": "tdd" }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/adopt", Some(json!({ "name": "other", "path": "keeper" }))).await;

    // skills：先 purge 掉镜像（还在订阅时），再摘订阅 → research / tdd 成孤儿、没镜像可比。
    let (status, purged) = call(&app, "POST", "/v1/repos/skills/upstream/purge",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "purge 200：{purged}");
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [
        json!({ "name": "other", "url": other.to_string_lossy(), "branch": "main" }),
    ] }))).await;

    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    assert_eq!(status, StatusCode::OK, "孤儿不许把 states 弄成报错：{body}");
    let rows = body["skills"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "孤儿必须照常列出来，不许蒸发：{body}");
    let research = rows.iter().find(|r| r["name"] == json!("research")).unwrap();
    let keeper = rows.iter().find(|r| r["name"] == json!("keeper")).unwrap();
    assert_eq!(research["source"], json!("skills"));
    assert_eq!(research["remote"], json!("orphan"), "源不在订阅表 → orphan：{research}");
    assert_eq!(research["local"], json!("unknown"), "镜像被 purge 了，没得比：{research}");
    assert_eq!(keeper["remote"], json!("unknown"), "keeper 的源还在表里，不是孤儿：{keeper}");

    // 再摘掉 other 的订阅（**镜像留在盘上**）：keeper 也成孤儿，但 local 照旧可比。
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [] }))).await;
    let (_, body) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    let keeper = body["skills"].as_array().unwrap().iter()
        .find(|r| r["name"] == json!("keeper")).unwrap().clone();
    assert_eq!(keeper["remote"], json!("orphan"), "镜像还在也算孤儿（源没了就没远端）：{keeper}");
    assert_eq!(keeper["local"], json!("same"), "local 是本地 vs 镜像，口径照旧：{keeper}");

    // 重新订阅回来 → 不再是孤儿（口径是「源在不在表里」，不是一次性标记）。
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [
        json!({ "name": "other", "url": other.to_string_lossy(), "branch": "main" }),
    ] }))).await;
    let (_, back) = call(&app, "GET", "/v1/repos/skills/upstream/states", None).await;
    let keeper = back["skills"].as_array().unwrap().iter()
        .find(|r| r["name"] == json!("keeper")).unwrap().clone();
    assert_ne!(keeper["remote"], json!("orphan"), "重新订阅后不是孤儿：{keeper}");
}
// ---------------------------------------------------------------- #101 订阅源头像

/// 一个本地假头像上游：`GET /<owner>.png?size=64` 回固定字节（或 404），并记命中次数。
struct MockAvatar {
    url: String,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl MockAvatar {
    fn serving(bytes: &'static [u8]) -> Self {
        Self::with_body(Some(bytes))
    }

    fn missing() -> Self {
        Self::with_body(None)
    }

    fn with_body(body: Option<&'static [u8]>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .split(' ')
                    .nth(1)
                    .unwrap_or_default();
                let response = match body {
                    Some(bytes) if path.contains(".png") => {
                        let mut head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        )
                        .into_bytes();
                        head.extend_from_slice(bytes);
                        head
                    }
                    _ => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = stream.write_all(&response);
            }
        });
        Self {
            url: format!("http://{addr}"),
            hits,
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// 真 PNG 头（89 50 4E 47 ...）：判据只比字节，不校验完整图像。
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89";

impl Fixture {
    fn app_with_avatar(&self, base: &str) -> axum::Router {
        let state = AppState::with_source(common::FakeSource::two_sessions())
            .with_repos_for_test("skills", &self.root)
            .with_upstream_data_for_test(&self.data)
            .with_avatar_base_for_test(base);
        router(state)
    }

    /// 直接落一份 `sources.json`（不经过 POST）：模拟「老文件 / 头像还没补」。
    fn seed_sources(&self, sources: Value) {
        let doc = json!({ "v": 1, "sources": sources });
        fs::write(
            self.root.join("sources.json"),
            serde_json::to_string_pretty(&doc).unwrap(),
        )
        .unwrap();
    }

    fn github_source(url: &str) -> Value {
        json!({ "name": "skills", "url": url, "branch": "main" })
    }
}

async fn call_raw(app: &axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

#[tokio::test]
async fn sources_json_gains_avatar_key() {
    let f = Fixture::new();
    let mock = MockAvatar::serving(PNG);
    let app = f.app_with_avatar(&mock.url);
    let url = "https://github.com/mattpocock/skills";

    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/skills/sources",
        Some(json!({ "sources": [Fixture::github_source(url)] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "订阅成功：{body}");
    assert_eq!(
        body["sources"][0]["avatar"],
        json!("mattpocock"),
        "订阅回包带 avatar：{body}"
    );
    assert_eq!(mock.hits(), 1, "新增的 GitHub 源取一次图");

    let disk: Value =
        serde_json::from_str(&fs::read_to_string(f.root.join("sources.json")).unwrap()).unwrap();
    assert_eq!(
        disk["sources"][0]["avatar"],
        json!("mattpocock"),
        "sources.json 落 avatar 键：{disk}"
    );
    assert!(
        f.data.join("avatars/mattpocock.png").is_file(),
        "data/avatars/<owner>.png 要有图"
    );
    assert_eq!(
        fs::read(f.data.join("avatars/mattpocock.png")).unwrap(),
        PNG
    );

    // 再订阅一个内网地址：不取图、不写键，但订阅照常成功。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/skills/sources",
        Some(json!({ "sources": [
            Fixture::github_source(url),
            json!({ "name": "other", "url": "http://192.168.1.7/other.git", "branch": "main" }),
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "内网源也订得进去：{body}");
    assert_eq!(
        body["sources"][1].get("avatar"),
        None,
        "内网源没有 avatar 键：{body}"
    );
    assert_eq!(mock.hits(), 1, "内网源不出网");
}

#[tokio::test]
async fn avatar_cached_hit_does_not_touch_upstream() {
    let f = Fixture::new();
    let mock = MockAvatar::serving(PNG);
    let app = f.app_with_avatar(&mock.url);
    let url = "https://github.com/obaiz/skills.git";
    call(
        &app,
        "POST",
        "/v1/repos/skills/sources",
        Some(json!({ "sources": [Fixture::github_source(url)] })),
    )
    .await;

    let (status, headers, bytes) =
        call_raw(&app, "/v1/repos/skills/upstream/avatar?owner=obaiz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"].to_str().unwrap(), "image/png");
    assert_eq!(headers["cache-control"].to_str().unwrap(), "max-age=604800");
    assert_eq!(bytes, PNG);

    let (_, _, again) = call_raw(&app, "/v1/repos/skills/upstream/avatar?owner=obaiz").await;
    assert_eq!(again, PNG, "同 owner 幂等：回同一份字节");
    assert_eq!(mock.hits(), 1, "缓存命中不再出网（订阅时取过一次）");
}

#[tokio::test]
async fn avatar_fetch_and_cache() {
    let f = Fixture::new();
    let mock = MockAvatar::serving(PNG);
    // 老文件：有 GitHub 源、还没有 avatar 键，盘上也没有缓存。
    f.seed_sources(json!([Fixture::github_source(
        "https://github.com/foo/bar"
    )]));
    let app = f.app_with_avatar(&mock.url);
    assert_eq!(mock.hits(), 0, "seed 不动网");

    let (status, _, bytes) = call_raw(&app, "/v1/repos/skills/upstream/avatar?owner=foo").await;
    assert_eq!(status, StatusCode::OK, "缺缓存时补一次");
    assert_eq!(bytes, PNG);
    assert_eq!(mock.hits(), 1);

    let (_, _, again) = call_raw(&app, "/v1/repos/skills/upstream/avatar?owner=foo").await;
    assert_eq!(again, PNG);
    assert_eq!(mock.hits(), 1, "取到即落缓存，第二次不再出网");
    assert!(f.data.join("avatars/foo.png").is_file());
}

#[tokio::test]
async fn avatar_missing_404() {
    let f = Fixture::new();
    let mock = MockAvatar::missing();
    f.seed_sources(json!([Fixture::github_source(
        "https://github.com/ghost/repo"
    )]));
    let app = f.app_with_avatar(&mock.url);

    let (status, _, _) = call_raw(&app, "/v1/repos/skills/upstream/avatar?owner=ghost").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "取不到头像回 404（不是 500）"
    );
    assert!(
        !f.data.join("avatars/ghost.png").exists(),
        "空响应不许落半张图"
    );
}

#[tokio::test]
async fn avatar_bad_owner_400() {
    let f = Fixture::new();
    let mock = MockAvatar::serving(PNG);
    let app = f.app_with_avatar(&mock.url);
    for owner in ["", "../../etc/passwd", "a/b", "a.b", "-owner"] {
        let uri = format!("/v1/repos/skills/upstream/avatar?owner={owner}");
        let (status, _, _) = call_raw(&app, &uri).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{owner:?} 必须 400（SSRF 白名单）"
        );
    }
    // 订阅表里没有这个合法 owner（内网源）：404，不是 400。
    f.seed_sources(json!([Fixture::github_source("http://192.168.1.7/x.git")]));
    let (status, _, _) = call_raw(&app, "/v1/repos/skills/upstream/avatar?owner=nobody").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "没订阅这个 GitHub 源 → 404");
    assert_eq!(mock.hits(), 0, "不在订阅表就不该出网");
}

#[tokio::test]
async fn old_sources_without_avatar_still_parses() {
    let f = Fixture::new();
    // 老文件：没有 avatar 键。GET 照常透传（不凭空补 None，也不报错）。
    f.seed_sources(
        json!([{ "name": "skills", "url": "https://github.com/old/repo", "branch": "main" }]),
    );
    let mock = MockAvatar::serving(PNG);
    let app = f.app_with_avatar(&mock.url);

    let (status, body) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "没有 avatar 键的旧文件照样解析：{body}"
    );
    assert_eq!(body["sources"][0]["name"], json!("skills"));
    assert!(
        body["sources"][0].get("avatar").is_none(),
        "没写过的键不凭空出现：{body}"
    );
    assert_eq!(mock.hits(), 0, "读 sources 不出网");
}

// ─────────────────────────────── #103 凭证注入 ───────────────────────────────

/// 标准 base64（只用于拼 `Authorization: Basic` 的期望值）。
fn b64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

/// #103：要 Basic 认证的 smart-HTTP 假上游 —— 后端是 `git http-backend`。
///
/// 为什么不是「只回状态码」的假上游：凭证注入要真的走得通一次 `clone --depth=1`
/// （浅克隆只有 smart HTTP 支持，dumb HTTP 会直接拒绝），而匿名又必须失败。
/// 认证挡在 git 前面一层，`git http-backend` 原样做 smart 协议。
struct AuthedGit {
    url: String,
}

impl AuthedGit {
    /// `root` 是 `GIT_PROJECT_ROOT`（**包含**裸仓的目录），`repo` 是裸仓目录名。
    fn start(root: &Path, repo: &str, user: &str, pass: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let expect = format!("Basic {}", b64(format!("{user}:{pass}").as_bytes()));
        let root = root.to_path_buf();
        let repo_name = repo.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let _ = serve_git_request(stream, &root, &expect);
            }
        });
        Self { url: format!("http://{addr}/{repo_name}") }
    }
}

fn serve_git_request(
    mut stream: std::net::TcpStream,
    root: &Path,
    expect: &str,
) -> std::io::Result<()> {
    use std::io::{Read as _, Write as _};

    // 头读到 `\r\n\r\n`；按 Content-Length 再读正文（POST 的 upload-pack 请求）。
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 || raw.len() > 64 * 1024 {
            return Ok(());
        }
        raw.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&raw).to_string();
    let mut lines = head.lines();
    let request = lines.next().unwrap_or_default().to_string();
    let mut auth = String::new();
    let mut content_type = String::new();
    let mut length = 0usize;
    for line in lines {
        let Some((key, value)) = line.split_once(':') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        match key.as_str() {
            "authorization" => auth = value,
            "content-type" => content_type = value,
            "content-length" => length = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        stream.read_exact(&mut body)?;
    }
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    if auth != expect {
        let response = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"git\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        return stream.write_all(response.as_bytes());
    }

    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let env: Vec<(String, String)> = vec![
        ("REQUEST_METHOD".into(), method.clone()),
        // 请求路径里已经含了仓名（`/origin.git/…`），PATH_INFO 就是它本身。
        ("PATH_INFO".into(), path.to_string()),
        ("QUERY_STRING".into(), query.to_string()),
        ("CONTENT_TYPE".into(), content_type),
        ("CONTENT_LENGTH".into(), body.len().to_string()),
        ("GIT_PROJECT_ROOT".into(), root.to_string_lossy().into_owned()),
        ("GIT_HTTP_EXPORT_ALL".into(), "1".into()),
        ("REMOTE_USER".into(), "x-access-token".into()),
    ];
    let mut command = Command::new("git");
    command.arg("http-backend");
    for (key, value) in &env {
        command.env(key, value);
    }
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&body)?;
    }
    let output = child.wait_with_output()?;
    let raw = output.stdout;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(raw.len());
    let cgi = String::from_utf8_lossy(&raw[..split]).to_string();
    let payload = raw.get(split + 4..).unwrap_or(&[]);
    let mut status = "200 OK".to_string();
    let mut headers = Vec::new();
    for line in cgi.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        if key.trim().eq_ignore_ascii_case("status") {
            status = value.trim().to_string();
        } else {
            headers.push(format!("{}: {}", key.trim(), value.trim()));
        }
    }
    let mut response = format!("HTTP/1.1 {status}\r\n");
    for header in headers {
        response.push_str(&header);
        response.push_str("\r\n");
    }
    response.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    ));
    stream.write_all(response.as_bytes())?;
    stream.write_all(payload)?;
    Ok(())
}

/// 把一个普通仓变成「别人 clone 的裸仓」，放进 `root` 供假上游伺服。
fn bare_copy(root: &Path, source: &Path, name: &str) -> String {
    fs::create_dir_all(root).unwrap();
    let target = root.join(name);
    git(root, &["clone", "-q", "--bare", &source.to_string_lossy(), &target.to_string_lossy()]);
    target.to_string_lossy().into_owned()
}

#[tokio::test]
async fn refresh_injects_the_referenced_credential_and_anon_still_fails() {
    let f = Fixture::new();
    let head = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let served = f._tmp.path().join("served");
    bare_copy(&served, &f.upstream, "origin.git");
    let server = AuthedGit::start(&served, "origin.git", "x-access-token", "ghp_demo");
    f.seed_credential("gh-pat", "github.com", "token", json!("ghp_demo"));

    let app = f.app();
    // 引用了凭证包的源：refresh 必须成功（值是通过 askpass 进的 git）。
    let (status, written) = call(&app, "POST", "/v1/repos/skills/sources", Some(json!({
        "sources": [{ "name": "skills", "url": server.url, "branch": "main", "credential": "gh-pat" }]
    })))
    .await;
    assert_eq!(status, StatusCode::OK, "写 sources 200：{written}");
    let (status, refreshed) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "带凭证的 refresh 必须成功：{refreshed}");
    assert_eq!(refreshed["head"], json!(head));

    // 同一个地址、不写 credential = 匿名 → 401，且分类是 auth-failed（不是 unreachable）。
    let (status, written) = call(&app, "POST", "/v1/repos/skills/sources", Some(json!({
        "sources": [
            { "name": "skills", "url": server.url, "branch": "main", "credential": "gh-pat" },
            { "name": "anon", "url": server.url, "branch": "main" }
        ]
    })))
    .await;
    assert_eq!(status, StatusCode::OK, "再写一条匿名源：{written}");
    let (status, failed) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "anon" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "匿名拉要认证的仓必须失败：{failed}");
    assert_eq!(failed["kind"], json!("auth-failed"), "{failed}");
    assert_eq!(failed["source"], json!("anon"), "{failed}");
}

#[tokio::test]
async fn a_credential_without_a_value_or_a_package_is_auth_failed() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    // 包在、值不在。
    fs::create_dir_all(f.elements.join("packages")).unwrap();
    fs::write(
        f.elements.join("packages/no-value.json"),
        serde_json::to_string_pretty(&json!({
            "id": "no-value", "name": "空凭证", "kind": "credential",
            "host": "github.com", "ckind": "token",
        }))
        .unwrap(),
    )
    .unwrap();

    let app = f.app();
    let url = f.upstream.to_string_lossy().into_owned();
    let (status, written) = call(&app, "POST", "/v1/repos/skills/sources", Some(json!({
        "sources": [
            { "name": "skills", "url": url, "branch": "main", "credential": "no-value" },
            { "name": "ghost", "url": url, "branch": "main", "credential": "not-there" }
        ]
    })))
    .await;
    assert_eq!(status, StatusCode::OK, "引用一个没值的包不算写错：{written}");

    for name in ["skills", "ghost"] {
        let (status, failed) = call(
            &app,
            "POST",
            "/v1/repos/skills/upstream/refresh",
            Some(json!({ "name": name })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{name}: {failed}");
        assert_eq!(failed["kind"], json!("auth-failed"), "{name} 缺值/缺包归 auth-failed：{failed}");
    }

    // 凭证问题也进健康证据：概览那一行要标死，理由是 auth-failed（不会自愈）。
    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let ghost = overview["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == json!("ghost"))
        .unwrap();
    assert_eq!(ghost["dead"], json!(true), "{ghost}");
    assert_eq!(ghost["dead_reason"], json!("auth-failed"), "{ghost}");
}

#[tokio::test]
async fn old_sources_without_credential_round_trip_unchanged() {
    let f = Fixture::new();
    let head = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    // 手写一份「老文件」：没有 credential 键。
    let before = serde_json::json!({
        "v": 1,
        "sources": [{ "name": "skills", "url": f.upstream.to_string_lossy(), "branch": "main" }]
    });
    let text = serde_json::to_string_pretty(&before).unwrap();
    fs::write(f.root.join("sources.json"), format!("{text}\n")).unwrap();
    let app = f.app();

    let (status, doc) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(status, StatusCode::OK, "老文件照常解析：{doc}");
    assert!(doc["sources"][0].get("credential").is_none(), "缺省不凭空补键：{doc}");

    // 匿名 refresh 照旧成功，且 sources.json 没被塞进一个 credential 键。
    let (status, refreshed) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "匿名源行为不变：{refreshed}");
    assert_eq!(refreshed["head"], json!(head));
    let after: Value =
        serde_json::from_str(&fs::read_to_string(f.root.join("sources.json")).unwrap()).unwrap();
    assert!(after["sources"][0].get("credential").is_none(), "匿名源不写 credential：{after}");
}
// ---------------------------------------------------------------- #104 版本管理内核半边

impl Fixture {
    fn tag(&self, name: &str, rev: &str) {
        git(&self.upstream, &["tag", name, rev]);
    }

    fn annotated_tag(&self, name: &str, rev: &str) {
        git(&self.upstream, &["tag", "-a", name, "-m", name, rev]);
    }

    fn mirror(&self) -> PathBuf {
        self.data.join("upstream/skills")
    }

    fn mirror_head(&self) -> String {
        git(&self.mirror(), &["rev-parse", "HEAD"])
    }
}

async fn subscribe_and_refresh(f: &Fixture, app: &axum::Router) {
    let (status, written) = call(
        app,
        "POST",
        "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "订阅 200：{written}");
    let (status, refreshed) = call(
        app,
        "POST",
        "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");
}

/// 两个 tag（一轻一重）+ 三个提交，返回 (first, second)。
fn seed_tagged_upstream(f: &Fixture) -> (String, String) {
    let first = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.tag("v1.0.0", &first);
    let second = f.commit("demo/extra.md", "附件\n");
    f.annotated_tag("v2.4.0", &second);
    (first, second)
}

#[tokio::test]
async fn tags_endpoint_lists_from_mirror() {
    let f = Fixture::new();
    let (first, second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;

    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/skills/tags", None).await;
    assert_eq!(status, StatusCode::OK, "tags 200：{body}");
    assert_eq!(body["mirror"], json!("ready"));
    assert_eq!(body["mirror_head"], json!(second), "分支 HEAD：{body}");
    let tags = body["tags"].as_array().unwrap();
    assert_eq!(tags.len(), 2, "镜像里两个 tag：{body}");
    assert_eq!(tags[0]["t"], json!("v2.4.0"), "版本号新→旧：{body}");
    assert_eq!(tags[0]["sha"], json!(second), "annotated tag 要剥壳成 commit：{body}");
    assert_eq!(tags[1]["t"], json!("v1.0.0"));
    assert_eq!(tags[1]["sha"], json!(first), "轻量 tag 直接指向 commit");
    assert!(
        tags.iter().all(|row| row["date"].as_str().is_some_and(|d| !d.is_empty())),
        "每行要有日期：{body}"
    );
}

#[tokio::test]
async fn tags_empty_for_mirrorless_source() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "x\n");
    let app = f.app();
    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "订阅 200：{body}");

    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/skills/tags", None).await;
    assert_eq!(status, StatusCode::OK, "没拉过镜像不是 500：{body}");
    assert_eq!(body["mirror"], json!("missing"));
    assert_eq!(body["tags"], json!([]), "镜像不存在 → 空数组 + 镜像状态：{body}");
}

#[tokio::test]
async fn tags_empty_for_notag_repo() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "x\n");
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;
    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/skills/tags", None).await;
    assert_eq!(status, StatusCode::OK, "无 tag 仓：{body}");
    assert_eq!(body["mirror"], json!("ready"));
    assert_eq!(body["tags"], json!([]), "无 tag 回空数组，不是错误：{body}");
}

#[tokio::test]
async fn pin_to_tag_and_sha() {
    let f = Fixture::new();
    let (first, second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;

    // 从最新（v2.4.0 / second）钉回 v1.0.0 / first：门面 + 锚 + 幂等锚一起带。
    let (status, pinned) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills", "pin": first, "tag": "v1.0.0", "requestId": "pin-v1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pin 200：{pinned}");
    assert_eq!(pinned["pin"], json!(first));
    assert_eq!(pinned["commit"], json!(first), "老客户端读 commit：{pinned}");
    assert_eq!(pinned["tag"], json!("v1.0.0"));
    assert_eq!(pinned["version"], json!(1), "第一次钉 → version 1：{pinned}");
    assert_eq!(pinned["checked_out"], json!(true), "从第二版钉回第一版要 checkout：{pinned}");
    assert_eq!(pinned["requestId"], json!("pin-v1"));

    // sources.json 落两行：门面 tag + 既有锚 version.commit。
    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(f.root.join("sources.json")).unwrap()).unwrap();
    assert_eq!(on_disk["sources"][0]["tag"], json!("v1.0.0"), "门面落盘：{on_disk}");
    assert_eq!(on_disk["sources"][0]["version"]["commit"], json!(first), "锚不动：{on_disk}");
    assert!(
        on_disk["sources"][0].get("pin").is_none(),
        "写出去只有 version，不是两份真相：{on_disk}"
    );

    assert_eq!(f.mirror_head(), first, "镜像必须真的 checkout 到目标");

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["cur"], json!("v1.0.0"), "cur = 钉的 tag：{row}");
    assert_eq!(row["cur_sha"], json!(first), "cur_sha = 锚：{row}");
    assert_eq!(row["latest"], json!("v2.4.0"), "latest = 上游最新 tag：{row}");
    assert_eq!(row["latest_sha"], json!(second), "{row}");
    assert_eq!(row["behind"], json!(1), "v1.0.0 后面还有 v2.4.0：{row}");
    assert_eq!(row["tag_orphan"], json!(false));
    assert_eq!(row["pinned"], json!(first), "老字段照旧：{row}");
}

#[tokio::test]
async fn pin_replay_same_request_id_is_inert() {
    let f = Fixture::new();
    let (first, _second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;

    let body = json!({ "name": "skills", "pin": first, "tag": "v1.0.0", "requestId": "replay-1" });
    let (status, first_receipt) =
        call(&app, "POST", "/v1/repos/skills/upstream/pin", Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "第一次 pin：{first_receipt}");
    let sources_before = fs::read(f.root.join("sources.json")).unwrap();
    let head_before = f.mirror_head();

    let (status, replay) = call(&app, "POST", "/v1/repos/skills/upstream/pin", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "重放 200：{replay}");
    assert_eq!(replay, first_receipt, "同一个 requestId 回第一次的回执");
    assert_eq!(replay["version"], json!(1), "重放 version 不涨");
    assert_eq!(
        fs::read(f.root.join("sources.json")).unwrap(),
        sources_before,
        "重放一个字节都不碰 sources.json"
    );
    assert_eq!(f.mirror_head(), head_before, "重放不动镜像 HEAD");
}

#[tokio::test]
async fn pin_to_missing_tag_400_with_list() {
    let f = Fixture::new();
    let (_first, second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;

    let sources_before = fs::read(f.root.join("sources.json")).unwrap();
    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills", "pin": second, "tag": "v9.9.9" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "不存在的 tag → 400：{body}");
    assert_eq!(body["tag"], json!("v9.9.9"));
    let listed = body["tags"].as_array().expect("400 要带现有 tag 清单");
    assert!(
        listed.iter().any(|row| row["t"] == json!("v2.4.0")),
        "回包列出镜像里真有的 tag：{body}"
    );
    assert_eq!(
        fs::read(f.root.join("sources.json")).unwrap(),
        sources_before,
        "失败的 pin 不改 sources.json"
    );

    // tag 在清单里但指向别的 commit：同样 400 + 清单（门面不能替锚说谎）。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills", "pin": _first, "tag": "v2.4.0" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "tag 指向别的 commit → 400：{body}");
    assert!(
        body["error"].as_str().is_some_and(|p| p.contains("不是这一版")),
        "错误要说清是「指向别的 commit」：{body}"
    );
    assert!(body["tags"].as_array().is_some_and(|a| !a.is_empty()), "{body}");
}

#[tokio::test]
async fn pin_absent_pins_latest_unchanged() {
    let f = Fixture::new();
    let (first, second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;

    // 老调用一：只带 commit（老 Desk 形状）—— 认这个锚，门面顺手补上。
    let (status, receipt) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills", "commit": first })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "老调用 200：{receipt}");
    assert_eq!(receipt["commit"], json!(first));
    assert_eq!(receipt["tag"], json!("v1.0.0"), "门面能对上就顺手记：{receipt}");
    assert_eq!(f.mirror_head(), first);

    // 老调用二：什么都不带 = 钉当前镜像 HEAD（refresh 之后就是分支最新版）。
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (status, receipt) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "缺省 pin 200：{receipt}");
    assert_eq!(receipt["pin"], json!(second), "缺省 = 镜像 HEAD：{receipt}");
    assert_eq!(receipt["tag"], json!("v2.4.0"));

    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(f.root.join("sources.json")).unwrap()).unwrap();
    assert!(
        on_disk["sources"][0].get("pin").is_none() && on_disk["sources"][0]["version"]["commit"] == json!(second),
        "老形状的盘面不变（还是 version.commit）：{on_disk}"
    );
}

#[tokio::test]
async fn tag_orphan_after_remote_deletes_tag() {
    let f = Fixture::new();
    let (first, second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;
    call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills", "pin": first, "tag": "v1.0.0", "requestId": "orphan-1" })),
    )
    .await;

    // 上游删掉 v1.0.0：门面失效，锚（first）还在 —— refresh 把镜像里的 tag 也 prune 掉。
    git(&f.upstream, &["tag", "-d", "v1.0.0"]);
    let (status, refreshed) = call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");

    let (_, tags) = call(&app, "GET", "/v1/repos/skills/upstream/skills/tags", None).await;
    assert_eq!(tags["tags"].as_array().unwrap().len(), 1, "镜像 tag 跟着上游消失：{tags}");

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["cur"], json!("v1.0.0"), "门面照旧显示（客户端降级标「已移除」）：{row}");
    assert_eq!(row["cur_sha"], json!(first), "锚在退路就在：{row}");
    assert_eq!(row["tag_orphan"], json!(true), "上游删了 tag → 标 orphan：{row}");
    assert_eq!(row["latest"], json!("v2.4.0"));
    assert_eq!(row["latest_sha"], json!(second));
}

#[tokio::test]
async fn check_ls_remote_only() {
    let f = Fixture::new();
    let (first, second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;
    call(
        &app,
        "POST",
        "/v1/repos/skills/upstream/pin",
        Some(json!({ "name": "skills", "pin": first, "tag": "v1.0.0", "requestId": "check-1" })),
    )
    .await;

    let mirror = f.mirror();
    let before = files_with_mtime(&mirror);
    let head_before = f.mirror_head();
    let sources_before = fs::read(f.root.join("sources.json")).unwrap();

    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/skills/check", None).await;
    assert_eq!(status, StatusCode::OK, "check 200：{body}");
    assert_eq!(body["latest"], json!("v2.4.0"), "ls-remote 现查最新 tag：{body}");
    assert_eq!(body["latest_sha"], json!(second));
    assert_eq!(body["behind"], json!(1), "钉在 v1.0.0，落后 1 个 tag：{body}");
    assert!(
        body["checked_at"].as_str().is_some_and(|s| !s.is_empty()),
        "回执要带时刻：{body}"
    );
    assert!(body.get("unreachable").is_none(), "问得到就没有 unreachable：{body}");

    assert_eq!(files_with_mtime(&mirror), before, "check 不落盘、不动镜像文件");
    assert_eq!(f.mirror_head(), head_before, "check 不 checkout");
    assert_eq!(
        fs::read(f.root.join("sources.json")).unwrap(),
        sources_before,
        "check 不动 pin"
    );
    assert!(
        !f.data.join("upstream/.health").exists(),
        "GET check 不写 Health 证据（不落盘）"
    );
}

#[tokio::test]
async fn check_unreachable_shape() {
    let f = Fixture::new();
    let (_first, second) = seed_tagged_upstream(&f);
    let app = f.app();
    subscribe_and_refresh(&f, &app).await;
    f.rehome(&refused_url());

    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/skills/check", None).await;
    assert_eq!(status, StatusCode::OK, "出网失败不是 5xx：{body}");
    assert_eq!(body["unreachable"], json!(true), "回 unreachable:true：{body}");
    assert_eq!(body["latest"], Value::Null);
    assert_eq!(body["latest_sha"], Value::Null);
    assert!(
        !f.data.join("upstream/.health").exists(),
        "出网失败也只回 unreachable，不写 Health（不在这条腿上判死）"
    );

    // pin / 锚都没被动过：这只是「没问到」，不在这条腿上判死。
    let (_, sources) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(sources["sources"][0]["version"]["commit"], json!(second));
}

#[tokio::test]
async fn old_sources_without_tag_key_unchanged() {
    let f = Fixture::new();
    let first = f.commit("demo/SKILL.md", "x\n");
    // 老文件：只有 version，没有 tag / pin 键。
    f.seed_sources(json!([{
        "name": "skills",
        "url": f.upstream.to_string_lossy(),
        "branch": "main",
        "version": { "commit": first, "at": "2026-11-12T00:00:00Z" },
    }]));
    let app = f.app();

    let (status, sources) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(status, StatusCode::OK, "老文件照常解析：{sources}");
    assert_eq!(sources["sources"][0]["version"]["commit"], json!(first));
    assert!(
        sources["sources"][0].get("tag").is_none(),
        "没写过的 tag 不凭空出现：{sources}"
    );

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["cur"], Value::Null, "老数据 cur=null（与现状一致）：{row}");
    assert_eq!(row["cur_sha"], json!(first), "锚读得出来：{row}");
    assert_eq!(row["tag_orphan"], json!(false));
    assert_eq!(row["behind"], json!(0));
}

#[tokio::test]
async fn pin_accepts_top_level_pin_key_in_sources() {
    // #104 的另一种写者把锚写成顶层 `pin`：读进来折成 version，写出去只写 version。
    let f = Fixture::new();
    let first = f.commit("demo/SKILL.md", "x\n");
    f.seed_sources(json!([{
        "name": "skills",
        "url": f.upstream.to_string_lossy(),
        "branch": "main",
        "pin": first,
    }]));
    let app = f.app();
    let (status, body) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(status, StatusCode::OK, "顶层 pin 也能读：{body}");
    assert_eq!(body["sources"][0]["version"]["commit"], json!(first));
}

// ---------------------------------------------------------------- #126 上游路径漂移

/// 三条读上游的端点（`tree` / `file` / `files`）问一个**不在当前 HEAD 的路径**时必须同一口径：
/// 404 + 那句人话 + `kind:"path-gone"`，且回包里不许出现 git 原文（`fatal: …`）。
async fn assert_path_gone(app: &axum::Router, dir: &str, what: &str) {
    let uris = [
        ("tree", format!("/v1/repos/skills/upstream/tree?name=skills&path={dir}")),
        ("file", format!("/v1/repos/skills/upstream/file?name=skills&path={dir}%2FSKILL.md")),
        ("files", format!("/v1/repos/skills/upstream/files?name=skills&path={dir}")),
    ];
    for (label, uri) in uris {
        let (status, body) = call(app, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{what} / {label} 应回 404：{body}");
        assert_eq!(body["kind"], json!("path-gone"), "{what} / {label} 要有可判定的 kind：{body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.contains("不存在"), "{what} / {label} 的 error 要是人话：{error}");
        assert!(
            !error.contains("fatal") && !error.contains("Not a valid object name") && !error.contains("git "),
            "{what} / {label} 泄漏了 git 原文：{error}"
        );
    }
}

/// #126：路径本就不存在 / 上游删了 / 上游改名 —— 三处（tree/file/files）都是 404 + kind，
/// 且**留下的那条照常 200**（不是「全都 404」的空转）。
#[tokio::test]
async fn upstream_path_gone_returns_404_with_kind() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("other/SKILL.md", "---\nname: other\ndescription: o\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");

    // 1) 路径本就不存在。
    assert_path_gone(&app, "ghost", "从未存在").await;

    // 2) 上游删了：删掉 demo 再 refresh，镜像 HEAD 就不再含这棵树。
    git(&f.upstream, &["rm", "-rq", "demo"]);
    git(&f.upstream, &["commit", "-qm", "drop demo"]);
    let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");
    assert_path_gone(&app, "demo", "上游删了").await;

    // 3) 上游改名：other → renamed。
    git(&f.upstream, &["mv", "other", "renamed"]);
    git(&f.upstream, &["commit", "-qm", "rename other"]);
    let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");
    assert_path_gone(&app, "other", "上游改名").await;

    // 反向哨兵：改名后的那条照样能问（证明 404 是逐条判的，不是整条腿坏了）。
    let (status, renamed) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=renamed", None).await;
    assert_eq!(status, StatusCode::OK, "留下的路径照常 200：{renamed}");
    assert_eq!(renamed["items"].as_array().map(Vec::len), Some(1), "renamed 里应有 SKILL.md：{renamed}");
}

/// #126 负面判据：镜像对象库坏了是**服务端算错了**，仍是 500 —— `classify_path_gone`
/// 只认「对象不在 HEAD 里」那几句话，不许把本地错误一并归一成 404。
#[tokio::test]
async fn broken_mirror_objects_still_return_500() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("other/SKILL.md", "---\nname: other\ndescription: o\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let mirror = f.data.join("upstream/skills");
    let drop = |sha: &str| {
        fs::remove_file(mirror.join(format!(".git/objects/{}/{}", &sha[..2], &sha[2..]))).unwrap();
    };

    // 路径自己的树对象没了 → git 说 `not a tree object`；不是「上游删了」。
    let tree = git(&mirror, &["rev-parse", "HEAD:demo"]);
    drop(&tree);
    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "镜像树对象坏了仍是 500：{body}");
    assert!(body["kind"].is_null(), "本地错误不许带 path-gone：{body}");

    // 文件自己的 blob 没了 → git 说 `bad object`；`file` 那条腿也不许归一成 404。
    let blob = git(&mirror, &["rev-parse", "HEAD:other/SKILL.md"]);
    drop(&blob);
    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/file?name=skills&path=other%2FSKILL.md", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "镜像 blob 坏了仍是 500：{body}");
    assert!(body["kind"].is_null(), "本地错误不许带 path-gone：{body}");
}

// ---------------------------------------------------------------- #126 负面判据（本地错误不许归一成 path-gone）

/// #126 负面判据：**镜像目录被删**（`rm -rf <data>/upstream/<name>`）后问 tree —— 本地
/// 「还没拉过」不是上游漂移，**不许**回 404 + `kind:"path-gone"`。
///
/// 票面 #126 写的是「仍是 500」，实测是既有语义的 400（`mirror()` 说「还没拉过镜像 —— 先 refresh」）。
/// 不为迁就票面把 400 改成 500；这里只钉「不许被归一成 404 / path-gone」。
/// （差已记进 `docs/pitfalls.md` 2026-12-08 那条，交给人类拍板要不要改票面/语义。）
#[tokio::test]
async fn missing_mirror_is_not_path_gone() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");

    fs::remove_dir_all(f.data.join("upstream/skills")).unwrap();
    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert_ne!(status, StatusCode::NOT_FOUND, "镜像没拉过不是 path-gone（实际 {status}）：{body}");
    assert_ne!(body["kind"], json!("path-gone"), "本地错误不许带 path-gone（实际 {status}）：{body}");
}

/// #126 负面判据：**数据目录只读**（`chmod a-w`）后问 tree —— 同上，不许被归一成 404 / path-gone。
///
/// 只读只影响写（refresh / pin），读盘照旧 —— 实测这一段回 200（`tree` 只读，不以只读失败）。
/// 这条的价值是**负向哨兵**：只读绝不能被算成「上游删了这条路径」。
/// 权限在断言前**先还原**，否则 TempDir 删不干净。
#[tokio::test]
async fn read_only_data_dir_is_not_path_gone() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");

    let original = fs::metadata(&f.data).unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&f.data, readonly).unwrap();
    let (status, body) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    fs::set_permissions(&f.data, original).unwrap();
    assert_ne!(status, StatusCode::NOT_FOUND, "只读不是 path-gone（实际 {status}）：{body}");
    assert_ne!(body["kind"], json!("path-gone"), "本地错误不许带 path-gone（实际 {status}）：{body}");
}

// ---------------------------------------------------------------- #106 导入历史 / 邻居

#[tokio::test]
async fn adopt_history_and_purge_removal_over_http() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\n先看 grill。\n");
    f.commit("grill/SKILL.md", "---\nname: grill\ndescription: g\n---\ngrill\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources", Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;

    // 空历史 = 空数组，不是 404 / null。
    let (status, empty) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert_eq!(status, StatusCode::OK, "history 200：{empty}");
    assert_eq!(empty["history"], json!([]), "没导过就是空数组：{empty}");

    let (status, adopted) = call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "demo" }))).await;
    assert_eq!(status, StatusCode::OK, "adopt 200：{adopted}");
    let neighbors = adopted["neighbors"].as_array().expect("adopt 回包带 neighbors");
    assert!(neighbors.iter().any(|n| n["skill"] == "grill" && n["present"] == json!(false)), "缺邻居要报：{adopted}");

    let (_, history) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert_eq!(history["history"].as_array().unwrap().len(), 1, "adopt 记一条：{history}");
    assert!(history["history"][0]["removed_at"].is_null(), "还在仓里：{history}");

    // 归档不是删除：verifying lifecycle 能在非 git 仓起步（先 init 一个本地私库）。
    git(&f.root, &["init", "-q"]);
    git(&f.root, &["config", "user.email", "t@e"]);
    git(&f.root, &["config", "user.name", "T"]);
    let (status, archived) = call(&app, "POST", "/v1/repos/skills/archive", Some(json!({ "name": "demo" }))).await;
    assert_eq!(status, StatusCode::OK, "archive 200：{archived}");
    let (_, still) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert!(still["history"][0]["removed_at"].is_null(), "归档不算删除：{still}");

    let (status, purged) = call(&app, "POST", "/v1/repos/skills/purge", Some(json!({ "name": "demo" }))).await;
    assert_eq!(status, StatusCode::OK, "purge 200：{purged}");
    let (_, removed) = call(&app, "GET", "/v1/repos/skills/upstream/tree?name=skills&path=demo", None).await;
    assert!(!removed["history"][0]["removed_at"].is_null(), "删除腿补 removed_at：{removed}");
    assert!(!f.root.join("adopt_history.json").exists(), "账本不在用户仓");
    assert!(f.data.join("adopt_history.json").is_file(), "账本在 data 根");
}

// ---------------------------------------------------------------- #105 License 识别

const MIT_LICENSE: &str = "MIT License\n\nCopyright (c) 2026 someone\n\nPermission is hereby granted, free of charge, to any person obtaining a copy\n";

/// #105：clone（首拉 refresh）时看一眼根目录 → `sources.json` 落 `license`，
/// 概览每行显式透传（Desk 确认层亮一行用）。
#[tokio::test]
async fn clone_detects_mit_license() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("LICENSE", MIT_LICENSE);
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;

    let (status, refreshed) = call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    assert_eq!(status, StatusCode::OK, "refresh 200：{refreshed}");

    let on_disk: Value = serde_json::from_str(&fs::read_to_string(f.root.join("sources.json")).unwrap()).unwrap();
    assert_eq!(on_disk["sources"][0]["license"], json!("MIT"), "sources.json 落判定：{on_disk}");
    assert_eq!(on_disk["sources"][0]["license_file"], json!("LICENSE"), "认得出也记文件名：{on_disk}");

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["license"], json!("MIT"), "概览每行透传 license：{row}");
    assert_eq!(row["license_file"], json!("LICENSE"));

    let (_, doc) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert_eq!(doc["sources"][0]["license"], json!("MIT"), "sources 文档也透传：{doc}");
}

/// #105：根目录没有 LICENSE → `none`；有文件但认不出 → `custom` + 文件名。
#[tokio::test]
async fn clone_detects_missing_license() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["license"], json!("none"), "没文件 → none（不是 null）：{row}");
    assert!(row.get("license_file").is_none(), "没文件就没有 license_file：{row}");

    // 同名**目录**不是声明：`git show HEAD:LICENSE` 对树也成功，别把它当文件读。
    f.commit("LICENSE/notes.md", "这不是协议正文\n");
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["license"], json!("none"), "目录 LICENSE 不是声明：{row}");
    assert!(row.get("license_file").is_none(), "目录不算 license_file：{row}");
}

/// #105：有声明但认不出协议 → `custom`，文件名照记。
#[tokio::test]
async fn unrecognized_license() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("COPYING", "All rights reserved. Contact the author before redistribution.\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;

    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["license"], json!("custom"), "有文件但不是常见协议：{row}");
    assert_eq!(row["license_file"], json!("COPYING"));
}

/// #105：每次 refresh 重判（上游可能换协议），不是只判首拉那一次。
#[tokio::test]
async fn refresh_rejudges_license() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("LICENSE", MIT_LICENSE);
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (_, first) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(first["sources"][0]["license"], json!("MIT"));

    f.commit("LICENSE", "Apache License\nVersion 2.0, January 2004\n");
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (_, second) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(second["sources"][0]["license"], json!("Apache-2.0"), "refresh 重判：{second}");

    // 上游删掉 LICENSE → 下次 refresh 回到 none，license_file 一起清掉。
    git(&f.upstream, &["rm", "-q", "LICENSE"]);
    git(&f.upstream, &["commit", "-qm", "drop license"]);
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (_, third) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    assert_eq!(third["sources"][0]["license"], json!("none"), "删了就是 none：{third}");
    assert!(third["sources"][0].get("license_file").is_none(), "license_file 跟着消失：{third}");
}

/// #105：adopt 才构成再分发 —— 有声明就随包拷一份 `LICENSE.upstream`；`none` 不拷也不拦。
#[tokio::test]
async fn adopt_copies_license_upstream() {
    // 有 MIT：技能目录旁多一份内容一致的文件。
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("LICENSE", MIT_LICENSE);
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (status, adopted) = call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "demo" }))).await;
    assert_eq!(status, StatusCode::OK, "adopt 200：{adopted}");
    let copied = f.root.join("demo/LICENSE.upstream");
    assert!(copied.is_file(), "有声明就必须拷：{}", copied.display());
    assert_eq!(fs::read_to_string(&copied).unwrap(), MIT_LICENSE, "内容与上游一致");
    assert!(!adopted["files"].as_array().unwrap().iter().any(|p| p == "LICENSE.upstream"),
        "LICENSE.upstream 是伴随文件，不进文件清单：{adopted}");

    // 没声明：照常导入，不拷、不拦。
    let g = Fixture::new();
    g.commit("plain/SKILL.md", "---\nname: plain\ndescription: p\n---\nbody\n");
    let app = g.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&g.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (status, adopted) = call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "plain" }))).await;
    assert_eq!(status, StatusCode::OK, "none 不拦导入：{adopted}");
    assert!(!g.root.join("plain/LICENSE.upstream").exists(), "none → 没有 LICENSE.upstream");
}

/// #105：老 `sources.json`（没有 license 键）不被读端点改写，回包 `license: null`，行为同现状。
#[tokio::test]
async fn old_sources_without_license_key_unchanged() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    f.commit("LICENSE", MIT_LICENSE);
    f.seed_sources(json!([Fixture::github_source(&f.upstream.to_string_lossy())]));
    let app = f.app();

    let before = fs::metadata(f.root.join("sources.json")).unwrap().modified().unwrap();
    let (_, overview) = call(&app, "GET", "/v1/repos/skills/upstream", None).await;
    let row = &overview["sources"][0];
    assert_eq!(row["license"], Value::Null, "老数据没有键 → 回包 null：{row}");
    assert!(row.get("license_file").is_none());
    let (_, doc) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert!(doc["sources"][0].get("license").is_none(), "读端点不凭空补键：{doc}");
    assert_eq!(fs::metadata(f.root.join("sources.json")).unwrap().modified().unwrap(), before,
        "只读端点不许重写 sources.json");

    // 老数据 adopt 照旧：没有 license_file 就没有可拷的东西，但导入不坏。
    call(&app, "POST", "/v1/repos/skills/upstream/refresh", Some(json!({ "name": "skills" }))).await;
    let (status, adopted) = call(&app, "POST", "/v1/repos/skills/upstream/adopt",
        Some(json!({ "name": "skills", "path": "demo" }))).await;
    assert_eq!(status, StatusCode::OK, "老数据照样导入：{adopted}");
    assert_eq!(fs::read_to_string(f.root.join("demo/SKILL.md")).unwrap().contains("body"), true);
}

/// #105：判定只由 refresh 写 —— 客户端整份提交时不能伪造 verdict（否则能左右 adopt 拷什么）。
#[tokio::test]
async fn sources_post_cannot_forge_license() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    let (status, body) = call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [{
            "name": "skills", "url": f.upstream.to_string_lossy(), "branch": "main",
            "license": "MIT", "license_file": "LICENSE"
        }] }))).await;
    assert_eq!(status, StatusCode::OK, "sources 200：{body}");
    let (_, doc) = call(&app, "GET", "/v1/repos/skills/sources", None).await;
    assert!(doc["sources"][0].get("license").is_none(), "没判过就不许带 verdict：{doc}");
    assert!(doc["sources"][0].get("license_file").is_none(), "没判过就不许带文件名：{doc}");
}

// ---------------------------------------------------------------- #125 版本间 diff

/// 判据 5：镜像不存在 → 404「先 refresh」。
#[tokio::test]
async fn diff_missing_mirror_returns_404() {
    let f = Fixture::new();
    f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nbody\n");
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    // 不 refresh：镜像还没拉。
    let (status, body) = call(&app, "GET",
        "/v1/repos/skills/upstream/diff?name=skills&from=v1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "镜像缺失应 404：{body}");
    assert!(body["error"].as_str().unwrap_or("").contains("refresh"), "提示先 refresh：{body}");
}

/// 判据 4：`from` 解析不出来 → 400，回包带现有 tag 清单。
#[tokio::test]
async fn diff_unknown_ref_400_carries_tags() {
    let f = Fixture::new();
    let c1 = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nv1\n");
    git(&f.upstream, &["tag", "v1", &c1]);
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;

    let (status, body) = call(&app, "GET",
        "/v1/repos/skills/upstream/diff?name=skills&from=does-not-exist", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "未知 ref 应 400：{body}");
    let tags = body["tags"].as_array().expect("400 要带 tag 清单");
    assert!(tags.iter().any(|t| t["t"] == json!("v1")), "清单里应有 v1：{body}");
}

/// 判据 7：diff 全程不出网（只读镜像对象）。
#[tokio::test]
async fn diff_never_touches_network() {
    let f = Fixture::new();
    let c1 = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nv1\n");
    git(&f.upstream, &["tag", "v1", &c1]);
    let app = f.app();
    call(&app, "POST", "/v1/repos/skills/sources",
        Some(json!({ "sources": [source(&f.upstream.to_string_lossy())] }))).await;
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;
    let c2 = f.commit("demo/SKILL.md", "---\nname: demo\ndescription: d\n---\nv1\nv2\n");
    git(&f.upstream, &["tag", "v2", &c2]);
    // 把镜像里再抓一遍新 tag（也只读盘面后的结果；refresh 是明确会出网的，先做完）。
    call(&app, "POST", "/v1/repos/skills/upstream/refresh",
        Some(json!({ "name": "skills" }))).await;

    // 之后把这条源整体指向一个「打一次记一笔」的假上游：diff 若出网就会被记到。
    let mock = MockAvatar::missing();
    f.rehome(&mock.url);
    let (status, body) = call(&app, "GET",
        "/v1/repos/skills/upstream/diff?name=skills&from=v1&to=v2", None).await;
    assert_eq!(status, StatusCode::OK, "diff 200：{body}");
    assert_eq!(mock.hits(), 0, "diff 全程不许出网：{body}");
    assert_eq!(body["summary"]["files"], json!(1), "v1→v2 一个文件：{body}");
}
