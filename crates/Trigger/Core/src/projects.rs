//! 触发器项目面：`/v1/trigger-projects*` 那 20 条端点。
//!
//! 搬自 `server/src/trigger_projects.rs`，一行逻辑没改。每个触发器项目是仓里一个
//! 目录（`nous.json` + `Cargo.toml` + `src/main.rs`），「发布」= cargo check → cargo
//! build → 写根 `index.json` → 只 add 这一个项目的文件 → 提交（可推则推）。
//! 「试跑」（`POST test`）是同一段编译面的一次性用法：跑工作区版，不落盘、不提交。
//!
//! 起进程**不在这里**：走 `nous_tools::os_env::run_capture_async`（spec 第 1 章
//! 判据 6 / 12 守的唯一执行面）。宿主要给的只有一件事：`triggers` 那个私库的句柄。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use nous_repo::{Pushed, Repo, RepoError, WriteFile};
use nous_routes::HttpRefusal;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::refusal::{bad, conflict, conflict_at, internal, not_found};
use crate::routes::Host;

/// 本模块的失败都是「拒绝 + 状态码」：语义在 `nous_routes::HttpRefusal`，不另造一套枚举。
type Result<T> = std::result::Result<T, HttpRefusal>;

/// 构建超时：旧 n8qkkj 是 180s；首次编译要比 check 长，给同一份预算。
const BUILD_TIMEOUT: Duration = Duration::from_secs(180);
/// 单个触发器目录里允许读写的最大文件（与 `nous_repo` 同一道闸）。
const MAX_BYTES: usize = nous_repo::MAX_FILE_BYTES;
/// 只认这些扩展名/文件名，避免把 target/ 里的东西当源码列出来。
const SKIP_DIRS: [&str; 4] = [".git", "target", ".archive", "node_modules"];

// ── 仓 / 路径 ───────────────────────────────────────────────────────────

fn repo<H: Host>(host: &H) -> Result<Arc<Repo>> {
    host.triggers_repo().ok_or_else(|| {
        conflict(
            "触发器仓没装配：NOUS_TRIGGERS 指向的目录不存在或不是 git 仓",
        )
    })
}

/// 名字是目录名，也是 `nous.json.name` 和二进制名；**建完不可变**。
fn check_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let first = chars.next().unwrap_or(' ');
    if !first.is_ascii_lowercase()
        || !(3..=64).contains(&name.len())
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'))
    {
        return Err(bad(format!(
            "名字不合法：{name}（小写字母开头，只含小写 / 数字 / . _ -，3–64 位）"
        )));
    }
    Ok(())
}

/// 触发器目录下的文件路径（`src/main.rs`），不接受绝对路径 / `..`。
fn check_rel(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.split('/').any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(bad(format!("文件路径不合法：{path}")));
    }
    Ok(())
}

fn project_dir(repo: &Repo, name: &str) -> Result<PathBuf> {
    check_name(name)?;
    let dir = repo.root().join(name);
    if !dir.is_dir() {
        return Err(not_found(format!("没有这个触发器：{name}")));
    }
    Ok(dir)
}

/// `RepoError` → HTTP 回包：语义判在 `nous_repo::Refusal`（它拥有 `RepoError`），
/// 这里只把 `(status, body())` 两格搬过来，不重新判一遍。
fn repo_error(error: RepoError) -> HttpRefusal {
    let refusal = nous_repo::Refusal::from_repo(error);
    HttpRefusal::new(refusal.status, refusal.body())
}

fn pushed_json(pushed: Pushed) -> Value {
    match pushed {
        Pushed::Yes => json!(true),
        Pushed::No => json!(false),
        Pushed::Unknown => Value::Null,
    }
}

// ── 清单 ───────────────────────────────────────────────────────────────

/// `GET /v1/trigger-projects`：旧 n8qkkj 的清单形状。
///
/// #117：每条多 `templateRef` / `firesAllowedBy`（从库里那一行定义读；没定义就是
/// `null` / `[]`）。定义快照只取一次，不是每个目录各查一次库。
pub async fn list<H: Host>(State(host): State<H>) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let definitions = trigger_definitions(&host);
    Ok(Json(list_value(&repo, &definitions)?))
}

/// 库里的定义行 → `{code: {templateRef, firesAllowedBy}}`（#117）。
///
/// 走 `runtime.definition_json` 同一个取法：清单的这两格与 `/v1/triggers` 的必须是
/// 同一个来源，否则「盘上清单说有模板、库里说没有」这种账对不上。没装配运行时 = 空表。
fn trigger_definitions<H: Host>(host: &H) -> BTreeMap<String, Value> {
    let Some(runtime) = host.triggers_runtime() else {
        return BTreeMap::new();
    };
    runtime
        .definitions()
        .iter()
        .map(|trigger| {
            (
                trigger.code().to_string(),
                json!({
                    "templateRef": crate::runtime::template_ref_json(trigger),
                    "firesAllowedBy": crate::runtime::fires_allowed_by_json(trigger),
                }),
            )
        })
        .collect()
}

fn list_value(repo: &Repo, definitions: &BTreeMap<String, Value>) -> Result<Value> {
    let status = repo.status().map_err(repo_error)?;
    let pending = repo.pending().map_err(repo_error)?;
    // `state == "unpushed"` 是「提交了没推上去」（`ahead`），不是工作树脏 —— 旧版
    // 顶栏把这两件事分成两个 chip，别把未推送算成「有改动」。
    let mut dirty_files: std::collections::BTreeMap<String, usize> = Default::default();
    let mut dirty_count = 0usize;
    for unit in &pending {
        if unit.state == "unpushed" {
            continue;
        }
        for path in &unit.paths {
            let name = path.split('/').next().unwrap_or(path).to_string();
            *dirty_files.entry(name).or_default() += 1;
            dirty_count += 1;
        }
    }

    let mut triggers = Vec::new();
    let mut archived = Vec::new();
    if let Ok(entries) = std::fs::read_dir(repo.root()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                if name == ".archive" {
                    archived = archived_value(&path);
                }
                continue;
            }
            let item = item_of(
                repo,
                &name,
                dirty_files.get(&name).copied().unwrap_or(0),
                definitions.get(&name),
            );
            triggers.push(item);
        }
    }
    // 顺序以 `order.json` 为准（拖拽排序写进去的），没进表的按名字补在后面 ——
    // `GET order` 用的是同一个函数，客户端保存完看到的顺序就是下次读到的顺序。
    let rank: BTreeMap<String, usize> = effective_order(repo.root())
        .into_iter()
        .enumerate()
        .map(|(at, name)| (name, at))
        .collect();
    triggers.sort_by(|a, b| {
        let key = |value: &Value| {
            value
                .get("name")
                .and_then(Value::as_str)
                .and_then(|name| rank.get(name).copied())
                .unwrap_or(usize::MAX)
        };
        key(a).cmp(&key(b))
    });
    let categories = vocab_with_usage(repo.root());
    Ok(json!({
        "triggers": triggers,
        "repo": {
            "path": status.root,
            "head": status.head.map(short_head),
            "branch": status.branch,
            "ahead": status.ahead,
            "behind": status.behind,
            "dirty": status.dirty,
            "dirtyCount": dirty_count,
        },
        "categories": categories,
        "archived": archived,
    }))
}

fn short_head(head: String) -> String {
    head.chars().take(7).collect()
}

fn archived_value(dir: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let manifest = read_manifest(&path);
            let at = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| ymd(d.as_secs() as i64))
                .unwrap_or_default();
            out.push(json!({
                "name": name,
                "at": at,
                "version": manifest.as_ref().and_then(|m| m.get("version")).cloned().unwrap_or(Value::Null),
                "summary": manifest.as_ref().and_then(|m| m.get("summary")).cloned().unwrap_or(Value::Null),
                "category": manifest.as_ref().and_then(|m| m.get("category")).cloned().unwrap_or(json!([])),
            }));
        }
    }
    out.sort_by(|a, b| {
        b.get("at").and_then(Value::as_str).cmp(&a.get("at").and_then(Value::as_str))
    });
    out
}

/// 一条卡片：清单投影 + 仓库状态。`error` 是内容闸的第一句，页面直接显示。
///
/// #117：多两格正向引用面 —— `templateRef` / `firesAllowedBy`，来自**库里那一行定义**
/// （同一 `code`）。库里还没有这条定义时是 `null` / `[]`，不拿盘上的目录名瞎猜。
fn item_of(repo: &Repo, name: &str, dirty_files: usize, definition: Option<&Value>) -> Value {
    let dir = repo.root().join(name);
    let manifest = read_manifest(&dir);
    let (error, params, version, summary, category, binary) = match &manifest {
        None => (
            Some("nous.json 读不出来（缺文件或不是 JSON）".to_string()),
            json!([]),
            Value::Null,
            Value::Null,
            json!([]),
            Value::Null,
        ),
        Some(value) => {
            let issue = nous_repo::validate_manifest(&dir);
            (
                issue,
                value.get("params").cloned().unwrap_or(json!([])),
                value.get("version").cloned().unwrap_or(Value::Null),
                value.get("summary").cloned().unwrap_or(Value::Null),
                value.get("category").cloned().unwrap_or(json!([])),
                value.get("binary").cloned().unwrap_or(Value::Null),
            )
        }
    };
    // tracked = HEAD 里有这个目录的任何文件；建完没发布就是 false。
    let tracked = repo
        .tracked_paths(name)
        .map(|paths| !paths.is_empty())
        .unwrap_or(false);
    json!({
        "name": name,
        "version": version,
        "summary": summary,
        "category": category,
        "binary": binary,
        "params": params,
        "tracked": tracked,
        "dirty": dirty_files > 0,
        "dirtyFiles": dirty_files,
        "error": error,
        "templateRef": definition.and_then(|item| item.get("templateRef")).cloned().unwrap_or(Value::Null),
        "firesAllowedBy": definition.and_then(|item| item.get("firesAllowedBy")).cloned().unwrap_or_else(|| json!([])),
    })
}

/// 这批路径里有没有和 HEAD 不同的内容（用于「重复发布」的幂等判定）。
fn has_changes(repo: &Repo, paths: &[String]) -> Result<bool> {
    for path in paths {
        let diff = repo.pending_diff(path).map_err(repo_error)?;
        if diff.before != diff.after {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_manifest(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join("nous.json")).ok()?;
    serde_json::from_str(&text).ok()
}

// ── 文件面 ─────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct NameQuery {
    name: String,
}

#[derive(Debug, Deserialize)]
pub struct FileQuery {
    name: String,
    path: String,
}

/// `GET /v1/trigger-projects/files?name=`：递归清单，路径相对触发器目录。
pub async fn files<H: Host>(
    State(host): State<H>,
    Query(query): Query<NameQuery>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let dir = project_dir(&repo, &query.name)?;
    let mut files = Vec::new();
    walk(&dir, "", &mut files);
    for file in &mut files {
        let Some(rel_path) = file.get("path").and_then(Value::as_str) else { continue };
        let rel = format!("{}/{}", query.name, rel_path);
        let Ok(diff) = repo.pending_diff(&rel) else { continue };
        let before = diff.before.lines().count() as i64;
        let after = diff.after.lines().count() as i64;
        let changed = diff.before != diff.after;
        if let Some(object) = file.as_object_mut() {
            object.insert("changed".into(), json!(changed));
            object.insert("added".into(), json!((after - before).max(0)));
            object.insert("removed".into(), json!((before - after).max(0)));
        }
    }
    files.sort_by(|a, b| {
        let rank = |p: &str| match p {
            "nous.json" => 0,
            "src/main.rs" => 1,
            "Cargo.toml" => 2,
            "README.md" => 3,
            _ => 9,
        };
        rank(a.get("path").and_then(Value::as_str).unwrap_or(""))
            .cmp(&rank(b.get("path").and_then(Value::as_str).unwrap_or("")))
            .then_with(|| {
                a.get("path")
                    .and_then(Value::as_str)
                    .cmp(&b.get("path").and_then(Value::as_str))
            })
    });
    Ok(Json(json!({ "files": files })))
}

fn walk(dir: &Path, prefix: &str, out: &mut Vec<Value>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let full = entry.path();
        if full.is_dir() {
            walk(&full, &path, out);
            continue;
        }
        if !full.is_file() {
            continue;
        }
        let size = std::fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
        out.push(json!({
            "path": path,
            "size": size,
            "kind": kind_of(&path),
            // 相对 HEAD 的增删在下一条 `file` 里算（这里只看工作区大小，列表要快）。
            "changed": false,
            "added": 0,
            "removed": 0,
        }));
    }
}

fn kind_of(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "json" => "json",
        "rs" => "rust",
        "toml" => "toml",
        "md" => "markdown",
        "txt" => "text",
        _ => "other",
    }
}

/// `GET /v1/trigger-projects/file?name=&path=`：正文 + etag + HEAD 基线。
pub async fn read<H: Host>(
    State(host): State<H>,
    Query(query): Query<FileQuery>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let _dir = project_dir(&repo, &query.name)?;
    check_rel(&query.path)?;
    let rel = format!("{}/{}", query.name, query.path);
    let file = repo.read_file(&rel).map_err(repo_error)?;
    if file.content.len() > MAX_BYTES {
        return Err(bad(format!(
            "文件超过 {}KB：{}",
            MAX_BYTES / 1024,
            query.path
        )));
    }
    let text = String::from_utf8(file.content).map_err(|_| {
        bad(format!("拒绝非 UTF-8 文件：{}", query.path))
    })?;
    let base = repo
        .pending_diff(&rel)
        .map(|diff| {
            if diff.before.trim().is_empty() {
                Value::Null
            } else {
                Value::String(diff.before)
            }
        })
        .unwrap_or(Value::Null);
    Ok(Json(json!({
        "path": query.path,
        "kind": kind_of(&query.path),
        "text": text,
        "etag": file.etag,
        "base": base,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SaveBody {
    name: String,
    path: String,
    text: String,
    /// 旧客户端叫 `base`，是上一次读到的 etag；不匹配 → 409。
    #[serde(default)]
    base: Option<String>,
}

/// `PUT /v1/trigger-projects/file`：只落盘，不提交、不编译。
pub async fn write<H: Host>(
    State(host): State<H>,
    Json(body): Json<SaveBody>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let _dir = project_dir(&repo, &body.name)?;
    check_rel(&body.path)?;
    if body.text.len() > MAX_BYTES {
        return Err(bad(format!(
            "文件超过 {}KB：{}",
            MAX_BYTES / 1024,
            body.path
        )));
    }
    let rel = format!("{}/{}", body.name, body.path);
    let written = repo
        .write_file(WriteFile {
            path: &rel,
            content: body.text.as_bytes(),
            base_etag: body.base.as_deref(),
        })
        .map_err(repo_error)?;
    Ok(Json(json!({
        "path": body.path,
        "etag": written.etag,
    })))
}

// ── 新建 ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    name: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    category: Vec<String>,
}

/// `POST /v1/trigger-projects/create`：生成能编过的骨架，**不提交**（建完是「未发布」）。
pub async fn create<H: Host>(
    State(host): State<H>,
    Json(body): Json<CreateBody>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    check_name(&body.name)?;
    let dir = repo.root().join(&body.name);
    if dir.exists() {
        return Err(conflict(format!("目录已存在：{}", body.name)));
    }
    if repo.root().join(".archive").join(&body.name).exists() {
        return Err(conflict(format!(
            "归档里还有同名目录：{}（code 永不复用）",
            body.name
        )));
    }
    std::fs::create_dir_all(dir.join("src"))
        .map_err(|e| internal(format!("建目录失败：{e}")))?;
    let summary = if body.summary.trim().is_empty() {
        "还没写说明"
    } else {
        body.summary.trim()
    };
    let manifest = json!({
        "name": body.name,
        "version": "0.1.0",
        "summary": summary,
        "category": body.category,
        "binary": body.name,
        "params": [],
    });
    let files = [
        ("nous.json", serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n"),
        (
            "Cargo.toml",
            format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde_json = \"1\"\n",
                body.name
            ),
        ),
        (
            "src/main.rs",
            format!(
                "//! {} —— {}。\n//! 契约：stdin 一行 JSON 进，stdout 一行 JSON 出。\n\nfn main() {{\n    println!(\"{{{{\\\"fire\\\":false,\\\"reason\\\":\\\"还没写条件\\\"}}}}\");\n}}\n",
                body.name, summary
            ),
        ),
        ("README.md", format!("# {}\n\n{}\n", body.name, summary)),
    ];
    for (path, content) in files {
        std::fs::write(dir.join(path), content)
            .map_err(|e| internal(format!("写 {path} 失败：{e}")))?;
    }
    Ok(Json(json!({ "name": body.name, "untracked": true })))
}

// ── 引用面：谁会坏（#117）───────────────────────────────────────────
//
// `affected` 的判据本体在 [`crate::affected`]，这里只负责**凑两份声明**与**凑组合回包**：
// 发布前（preflight）与回滚前（rollback）两个时刻走同一个函数，不许各写一套。

/// 一份 `nous.json` 的参数声明（`params`）。
fn manifest_schema(manifest: &Value) -> Result<crate::affected::Schema> {
    crate::affected::Schema::parse(manifest.get("params"))
        .map_err(|problem| bad(format!("清单的 params 判不了：{problem}")))
}

/// 读盘上的 `nous.json`（读不出来就是 400：判不了不等于没人坏）。
fn disk_schema(dir: &Path) -> Result<crate::affected::Schema> {
    let text = std::fs::read_to_string(dir.join("nous.json"))
        .map_err(|error| bad(format!("nous.json 读不出来：{error}")))?;
    let manifest: Value = serde_json::from_str(&text)
        .map_err(|error| bad(format!("nous.json 不是合法 JSON：{error}")))?;
    manifest_schema(&manifest)
}

/// HEAD 里那一版 `nous.json` 的参数声明（发布前的基线）。
///
/// **不用 `pending_diff`**：它的 `before` 走 `git HEAD:<path>`（少一个 `show`），恒为空串
/// —— 拿它当基线会把「HEAD 里有声明」错读成「还没有基线」。这里走 `history_diff`，
/// 它用的是 `git cat-file -p <hash>:<path>`，与 `history` / `diff` 同一个读法。
///
/// 工程还没进过 HEAD（新建未发布）时：**没有基线**，`Ok(None)` —— 调用方把这次发布
/// 当成「从零开始」，而不是拿空声明去把每个组合都判成「参数新版没有了」。
fn head_schema(repo: &Repo, name: &str) -> Result<Option<crate::affected::Schema>> {
    let Some(head) = repo.status().map_err(repo_error)?.head else {
        return Ok(None);
    };
    commit_schema(repo, name, &head)
}

/// 某个历史提交里的 `nous.json` 的参数声明（回滚的基线）。
fn commit_schema(repo: &Repo, name: &str, commit: &str) -> Result<Option<crate::affected::Schema>> {
    let text = repo
        .history_diff(name, commit, "nous.json")
        .map_err(repo_error)?
        .after;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let manifest: Value = serde_json::from_str(&text)
        .map_err(|error| bad(format!("那一版 nous.json 不是合法 JSON：{error}")))?;
    manifest_schema(&manifest).map(Some)
}

/// 盘上的组合名册（`GET /v1/combos/Ultimate-Template` 的 `combos` 数组）。
///
/// 只读不写、不缓存；没装配组合根时 `Ok(None)` —— 那时「谁受影响」判不了，
/// 回包里的 `affected` 就是 `null`，不是空数组（空数组是一句「没人坏」的假话）。
fn combos_roster<H: Host>(host: &H) -> Result<Option<Vec<Value>>> {
    let Some(store) = host.combo_roots() else { return Ok(None) };
    let roster = store
        .roster(nous_combos::SECTIONS[0])
        .map_err(|refusal| HttpRefusal::new(refusal.status, refusal.body))?;
    Ok(Some(
        roster
            .get("combos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    ))
}

/// 两个时刻共用的那一步：`before` → `after` 这次声明变化会弄坏谁。
///
/// `before = None`（没有基线）→ 拿 `after` 自己当基线：只判「组合传的东西 `after` 收不收」
/// （删参数 / 换类型 / 缺必填照样会坏），不把「组合传的旧参数」判成「新版没有了」。
fn affected_between<H: Host>(
    host: &H,
    code: &str,
    before: Option<crate::affected::Schema>,
    after: &crate::affected::Schema,
) -> Result<Value> {
    let Some(combos) = combos_roster(host)? else {
        return Ok(Value::Null);
    };
    let before = before.unwrap_or_else(|| after.clone());
    Ok(Value::Array(
        crate::affected::affected(&combos, code, &before, after)
            .iter()
            .map(crate::affected::Affected::to_json)
            .collect(),
    ))
}

/// `GET /v1/trigger-projects/{name}/preflight`：**发布前**的引用面。
///
/// 比的是 HEAD 里那一版 `nous.json`（已发布）与盘上草稿（这次要发的）：发新版参数声明前，
/// 引擎先说谁会坏。判据与 `rollback` 是同一个函数（[`crate::affected::affected`]）。
///
/// 只读：不编译、不碰 git 写面、不提交。工程不存在 → 404；清单读不出来 / `params`
/// 不是数组 → 400（判不了就别说「没人坏」）。没装配组合根 → `affected: null`。
pub async fn preflight<H: Host>(
    State(host): State<H>,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let dir = project_dir(&repo, &name)?;
    let after = disk_schema(&dir)?;
    let before = head_schema(&repo, &name)?;
    let affected = affected_between(&host, &name, before, &after)?;
    Ok(Json(json!({ "name": name, "affected": affected })))
}

// ── 发布历史 / 回滚（#107）─────────────────────────────────────────
/// 同名触发器同一时刻只许有一个发布（含回滚）。别的名字 / 别的仓不排队 —— 409 只锁同名。
///
/// 锁在 `try_lock()` 拿到的 guard 上，**所有**退出路径（成功 / 没有改动 / 各 stage 失败 /
/// panic）都由 `Drop` 释放；调用方只负责让 `_guard` 活到函数结束，别手动 drop 在中间。
fn publish_gate(repo: &Repo, name: &str) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: OnceLock<Mutex<BTreeMap<(PathBuf, String), Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    let gates = GATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut gates = gates.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    gates
        .entry((repo.root().to_path_buf(), name.to_string()))
        .or_default()
        .clone()
}

/// 同名触发器正在被引擎动着：409 + `stage: "lock"`（#109）。
///
/// 409 而不是排队 / 静默丢弃：第二个调用方什么都没做，它该知道「现在不行」。
/// 也**不**顺手把第一次的回执复制回去 —— 两次请求不是同一件事（`requestId` 那一套
/// 是幂等锚，发布这条路没有锚，冒充幂等只会让人以为第二次也生效了）。
/// `stage` 与失败那 422 的 `stage` 同一套词（`check`/`build`/`index`/`commit`），
/// 多一个 `lock`：客户端不用再给「现在不行」单开一条分支。
fn already_publishing(name: &str) -> HttpRefusal {
    conflict_at("lock", format!("触发器正在发布：{name}"))
}

/// `GET /v1/trigger-projects/history?name=`：git log 里每次碰到该项目目录的提交。
///
/// 新在前。`version` / `summary` 取那一版提交里的 `nous.json`（旧仓也没有第二份存储）。
pub async fn history<H: Host>(
    State(host): State<H>,
    Query(query): Query<NameQuery>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    project_dir(&repo, &query.name)?;
    let items = repo.project_history(&query.name).map_err(repo_error)?;
    Ok(Json(json!({ "history": items })))
}

#[derive(Debug, Deserialize)]
pub struct RollbackBody {
    name: String,
    #[serde(rename = "toVersion")]
    to_version: String,
    #[serde(rename = "requestId")]
    request_id: String,
}

/// `POST /v1/trigger-projects/rollback`：checkout 旧版落盘，再走**同一段**发布流程。
///
/// 回滚不是 revert：源码换回旧提交，check → build → index → commit → push 一步不减。
/// `requestId` 必填；同锚重放回第一次的回执，不再落第二条提交。
///
/// #117：回包多一个 `affected` —— 回滚是**制造坏参数**的另一个时刻，跟发布前同一份判据
/// （[`crate::affected::affected`]）：盘上的声明（旧）对比目标版本那份（新）。
/// 判不出来（组合根没装配 / 清单坏了）就回 `null`，不假装「没人坏」。
pub async fn rollback<H: Host>(
    State(host): State<H>,
    Json(body): Json<RollbackBody>,
) -> Result<Response> {
    let repo = repo(&host)?;
    let dir = project_dir(&repo, &body.name)?;
    if body.request_id.trim().is_empty() {
        return Err(bad("requestId 必填"));
    }
    let gate = publish_gate(&repo, &body.name);
    let _guard = gate.try_lock().map_err(|_| already_publishing(&body.name))?;

    // 幂等锚先于版本查找：同一次回滚的重试要回第一次的回执，哪怕之后又发了新版。
    if let Some(hash) = repo.find_request_id(&body.request_id).map_err(repo_error)? {
        let status = repo.status().map_err(repo_error)?;
        return Ok(Json(json!({
            "committed": true,
            "pushed": Value::Null,
            "pushError": Value::Null,
            "head": short_head(hash),
            "branch": status.branch,
            "ahead": status.ahead,
            // 重放不是新的一次转变，没有新的影响面可报。
            "affected": Value::Null,
        }))
        .into_response());
    }

    let target = repo
        .project_history(&body.name)
        .map_err(repo_error)?
        .into_iter()
        .find(|item| item.version == body.to_version)
        .ok_or_else(|| not_found(format!("没有这个版本：{}", body.to_version)))?;

    // #117：影响面在**落盘之前**算 —— 两个时刻同一个函数，不许各写一套。
    // 基线是盘上现在的声明（即将被覆盖的那份），对比的是目标版本那份。
    let before = disk_schema(&dir)?;
    let after = commit_schema(&repo, &body.name, &target.commit)?.unwrap_or_else(|| before.clone());
    let affected = affected_between(&host, &body.name, Some(before), &after)?;

    repo.checkout_path(&target.commit, &body.name)
        .map_err(repo_error)?;
    publish_locked(repo, &body.name, Some(&body.request_id), Some(affected)).await
}

// ── 沙箱试跑（#108）───────────────────────────────────────────────────

/// 试跑的超时上限（#108 票面）：超了按失败回，不挂死。
///
/// 与发布的 `BUILD_TIMEOUT` 分开：发布是 check + build 两步、给 180s；试跑是**一步**
/// （`cargo run` 顺带编译 + 跑），票面把上限钉在 60s。
const TEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Deserialize)]
pub struct TestBody {
    name: String,
    /// 假事件：任意 JSON。形状以引擎事件总线为准（`nous_wire::RemoteEvent`，
    /// `{"type": "...", ...}`），不另造一套「测试事件格式」。
    #[serde(default)]
    event: Value,
    /// 参数名 → 取值。形状与触发器 `spec.params` 同一条闸（标量）。
    #[serde(default)]
    params: Value,
}

/// `POST /v1/trigger-projects/test`：把**工作区版**跑一遍，回 stdout / stderr / exit code。
///
/// 边界（票面第 3 条）：**不落盘 · 不提交 · 不触发真事件**。所以这条路径不碰 git、
/// 不写 `index.json`、不开会话、不写 inbox，也不进 `publish_gate` 的「发布」语义 ——
/// 它只**共用那把锁**：同名触发器正在发布时 409 `stage:"lock"`（两件事都要碰同一个
/// 工作区的源码与 `target/`，同时跑只会互相踩）。
///
/// 跑的是工作区版而不是 HEAD：发布前验证的意义就在这里（HEAD 版已经过了 cargo check）。
/// `cargo run` 本来就只读工作区的源码，所以「工作区版」是默认行为，不用 checkout。
pub async fn test<H: Host>(
    State(host): State<H>,
    Json(body): Json<TestBody>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let dir = project_dir(&repo, &body.name)?;
    // 先过形状再取锁：params 写坏了没必要排队等别人的发布。
    if !body.params.is_null() {
        let object = body
            .params
            .as_object()
            .ok_or_else(|| bad("params 必须是对象"))?;
        if object.values().any(|value| {
            !(value.is_string() || value.is_number() || value.is_boolean() || value.is_null())
        }) {
            return Err(bad("params 的值只能是字符串 / 数字 / 布尔 / null"));
        }
    }
    if !dir.join("Cargo.toml").is_file() {
        return Err(bad("缺 Cargo.toml，没法编译"));
    }
    let gate = publish_gate(&repo, &body.name);
    let _guard = gate.try_lock().map_err(|_| already_publishing(&body.name))?;

    let params = if body.params.is_null() {
        json!({})
    } else {
        body.params.clone()
    };
    // stdin 一行 JSON：`{event, params}`。事件原样透传（不校验、不改写），产物自己解释。
    let payload = json!({ "event": body.event, "params": params });
    let payload = serde_json::to_string(&payload)
        .map_err(|error| internal(format!("试跑载荷序列化失败：{error}")))?;

    // 沙箱：源码**复制**到一次性的临时目录再编，库路径也指到那里，跑完连目录一起删。
    //
    // 为什么复制而不是原地跑：`cargo` 会在 `Cargo.toml` 旁边写 `Cargo.lock`，
    // `build.rs` 也可能往项目目录里落东西 —— 那都是**落盘**（票面第 3 条不许）。
    // 复制出来的那份就是**当前工作区**的内容（不是 HEAD），所以「跑工作区版」照样成立，
    // 而且工作区一个字节都不会被碰。构建目录仍与发布共用（`${TMPDIR}/nous-trigger-build/<name>`）：
    // 依赖的编译产物能复用，只有本地 crate 因源码路径变化要重编（几秒）。
    //
    // 这**不是**安全沙箱（没有 uid / 命名空间），只是把「别碰真库、别碰工作区」变成默认行为；
    // 真正的隔离归 `ext` 那一层（`#81`）。
    let sandbox = std::env::temp_dir().join(format!(
        "nous-trigger-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    //
    // 项目若是某个 cargo workspace 的成员（`version.workspace = true` / 相对路径依赖），
    // 只复制项目目录会让 `cargo` 找不到根 `Cargo.toml` 与兄弟成员 —— 发布能过、试跑假红。
    // 所以按项目所在的 workspace 整棵复制（同样跳过 target/.git/隐藏项），并保留相对布局。
    let staged = match cargo_workspace_root(&dir) {
        Some(workspace) if workspace != dir => {
            let staged_root = sandbox.join("workspace");
            if let Err(error) = copy_project(&workspace, &staged_root) {
                let _ = std::fs::remove_dir_all(&sandbox);
                return Err(internal(format!("建试跑沙箱失败：{error}")));
            }
            staged_root.join(dir.strip_prefix(&workspace).unwrap_or(Path::new(&body.name)))
        }
        _ => {
            let staged = sandbox.join(&body.name);
            if let Err(error) = copy_project(&dir, &staged) {
                let _ = std::fs::remove_dir_all(&sandbox);
                return Err(internal(format!("建试跑沙箱失败：{error}")));
            }
            staged
        }
    };
    let db = sandbox.join("nous.db").to_string_lossy().to_string();
    let plugins_db = sandbox.join("nous-plugins.db").to_string_lossy().to_string();
    let scratch = sandbox.to_string_lossy().to_string();

    let target_dir = std::env::temp_dir().join("nous-trigger-build").join(&body.name);
    let target = target_dir.to_string_lossy().to_string();
    let manifest = staged.join("Cargo.toml").to_string_lossy().to_string();
    let args = [
        "run",
        "--quiet",
        "--manifest-path",
        manifest.as_str(),
        "--target-dir",
        target.as_str(),
    ];
    let started = std::time::Instant::now();
    let captured = nous_tools::os_env::run_capture_async_with(
        "cargo",
        &args,
        Some(&staged),
        TEST_TIMEOUT,
        Some(&format!("{payload}\n")),
        &[
            ("NOUS_TRIGGER_SANDBOX", "1"),
            ("NOUS_DB", db.as_str()),
            ("NOUS_PLUGINS_DB", plugins_db.as_str()),
            ("NOUS_TRIGGER_SCRATCH", scratch.as_str()),
        ],
    )
    .await;
    let elapsed_ms = started.elapsed().as_millis() as i64;
    let _ = std::fs::remove_dir_all(&sandbox);

    let captured = match captured {
        Ok(captured) => captured,
        // 起不来 / 超时：不是「产物说了失败」，而是试跑本身没跑成 —— 按失败回，
        // 但**仍然是 200 + ok:false**：Desk 拿到的是「试跑结果」，不是协议错。
        Err(error) => {
            return Ok(Json(json!({
                "ok": false,
                "exitCode": Value::Null,
                "stdout": "",
                "stderr": error,
                "result": Value::Null,
                "elapsedMs": elapsed_ms,
            })))
        }
    };

    // `result`：产物的结构化输出（stdout 最后一行是 JSON 就取它），没有回 null。
    // 不美化、不改写：Desk 把 stdout / stderr 原样显示。
    let result = captured
        .stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .unwrap_or(Value::Null);
    Ok(Json(json!({
        "ok": captured.success,
        "exitCode": captured.code,
        "stdout": captured.stdout,
        "stderr": captured.stderr,
        "result": result,
        "elapsedMs": elapsed_ms,
    })))
}

// ── 草稿清单校验（#115）────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ValidateBody {
    /// 草稿准备存进去的那个目录名（`name ≠ 目录名` 就是拿它比的）。
    name: String,
    /// 没保存的 `nous.json` 草稿。可以是对象，也可以是**原文**（JSON 字符串）——
    /// 编辑器手里本来就是一段文本，行号只能从原文里数；给了原文就按原文的行号。
    manifest: Value,
}

/// `POST /v1/trigger-projects/validate`：body 里的**草稿**过一遍发布闸的判据，一次回全部问题。
///
/// 与 `POST /publish` 同一条路径拓扑，但**不读盘、不碰 git、不编译**：毫秒级，编辑器
/// 每敲一下都能问。判据就是 `nous_repo::manifest_issues`（发布闸读同一份），不另造一套。
///
/// 回包 `{ok, issues:[{field, problem, line}]}`：`ok` = 没有问题；`line` 是草稿文本里的行号
/// （1 起；没给原文时一律 1，不假装知道）。`manifest` 不是对象 → 400。
pub async fn validate<H: Host>(Json(body): Json<ValidateBody>) -> Result<Json<Value>> {
    let (manifest, text) = match &body.manifest {
        Value::String(text) => {
            let value: Value = serde_json::from_str(text)
                .map_err(|error| bad(format!("manifest 不是合法 JSON：{error}")))?;
            (value, Some(text.as_str()))
        }
        other => (other.clone(), None),
    };
    if !manifest.is_object() {
        return Err(bad("manifest 必须是对象"));
    }
    let issues: Vec<Value> = nous_repo::manifest_issues(&body.name, &manifest, text)
        .into_iter()
        .map(|issue| {
            json!({
                "field": issue.field,
                "problem": issue.problem,
                "line": issue.line,
            })
        })
        .collect();
    Ok(Json(json!({ "ok": issues.is_empty(), "issues": issues })))
}

// ── 发布 ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct PublishBody {
    name: String,
}

fn unprocessable(stage: &str, error: String) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "error": error, "stage": stage })),
    )
        .into_response()
}

/// `POST /v1/trigger-projects/publish`：五步同步长请求。失败 422 + `stage`。
pub async fn publish<H: Host>(
    State(host): State<H>,
    Json(body): Json<PublishBody>,
) -> Result<Response> {
    let repo = repo(&host)?;
    project_dir(&repo, &body.name)?;
    let gate = publish_gate(&repo, &body.name);
    let _guard = gate.try_lock().map_err(|_| already_publishing(&body.name))?;
    publish_locked(repo, &body.name, None, None).await
}

/// 发布本体：`publish` 与 `rollback` 共用，锁由调用方先取。
///
/// `affected` 是 #117 的影响面（只有回滚会传）：它**不参与**发布判定，只是回执上多一格
/// —— 状态码与 `stage` 一个字不改。`None` = 这次不报影响面（发布侧用 `/preflight` 先问）。
async fn publish_locked(
    repo: Arc<Repo>,
    name: &str,
    request_id: Option<&str>,
    affected: Option<Value>,
) -> Result<Response> {
    let dir = project_dir(&repo, name)?;
    if !dir.join("Cargo.toml").is_file() {
        return Ok(unprocessable("check", "缺 Cargo.toml，没法编译".into()));
    }
    if !dir.join("nous.json").is_file() {
        return Ok(unprocessable("index", "缺 nous.json".into()));
    }
    let manifest = read_manifest(&dir).unwrap_or_else(|| json!({}));
    if let Some(problem) = nous_repo::validate_manifest(&dir) {
        return Ok(unprocessable("index", problem));
    }

    let target_dir = std::env::temp_dir().join("nous-trigger-build").join(name);
    if let Err(error) = run_cargo("check", name, &dir, &target_dir).await {
        return Ok(unprocessable("check", error));
    }
    if let Err(error) = run_cargo("build", name, &dir, &target_dir).await {
        return Ok(unprocessable("build", error));
    }
    if let Err(error) = write_index(&repo) {
        return Ok(unprocessable("index", error));
    }

    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("0.1.0");
    // 显式文件清单，不给目录 pathspec：旧仓可能没有 .gitignore，`git add <name>/`
    // 会把 `target/` 一起带进提交。也只 add 这一个项目（不搭车）。
    let mut paths = project_files(&dir, name);
    paths.push("index.json".to_string());
    // 重复发布同一条（源码与清单都没变）不该红：没有新提交就如实回执。
    // 只看这清单里的文件 —— 仓里别处的 untracked（比如项目下的 target/）不影响。
    if !has_changes(repo.as_ref(), &paths)? {
        let snapshot = repo.status().map_err(repo_error)?;
        return Ok(Json(with_affected(json!({
            "committed": false,
            "pushed": Value::Null,
            "pushError": Value::Null,
            "head": snapshot.head.map(short_head),
            "branch": snapshot.branch,
            "ahead": snapshot.ahead,
            "version": version,
            "note": "没有改动：源码与清单都和 HEAD 一致，未产生新提交",
        }), &affected))
        .into_response());
    }
    let message = format!("trigger({}): v{}", name, version);
    let commit = match repo.commit(&paths, &message, request_id) {
        Ok(commit) => commit,
        Err(error) => {
            // 这批路径 add 完 staged 没变化时 `git commit` 会把提示写到 stdout，
            // 错误串只剩前缀 —— 那说明「没东西可提交」，按幂等回执，不冒充失败。
            let text = error.to_string();
            let empty = text.trim_end().ends_with('：') || text.contains("nothing to commit");
            if empty {
                let snapshot = repo.status().map_err(repo_error)?;
                return Ok(Json(with_affected(json!({
                    "committed": false,
                    "pushed": Value::Null,
                    "pushError": Value::Null,
                    "head": snapshot.head.map(short_head),
                    "branch": snapshot.branch,
                    "ahead": snapshot.ahead,
                    "version": version,
                    "note": "没有改动：未产生新提交",
                }), &affected))
                .into_response());
            }
            return Ok(unprocessable("commit", text));
        }
    };
    let status = repo.status().map_err(repo_error)?;
    let push_error = match commit.pushed {
        Pushed::Yes => Value::Null,
        Pushed::Unknown => Value::String("没有远端，没推".into()),
        Pushed::No => Value::String("推送未成功：本地提交已保留（查 git 凭据 / 远端）".into()),
    };
    Ok(Json(with_affected(json!({
        "committed": true,
        "pushed": pushed_json(commit.pushed),
        "pushError": push_error,
        "head": status.head.map(short_head),
        "branch": status.branch,
        "ahead": status.ahead,
        "commit": commit.commit,
    }), &affected))
    .into_response())
}

/// 回执上多一格 `affected`（#117）。`None` = 这次不报（发布侧先走 `/preflight`），
/// 回执形状与 #107 一字不差；`Some` = 回滚，`affected` 恒在（判不了时是 `null`，不是缺席）。
fn with_affected(mut receipt: Value, affected: &Option<Value>) -> Value {
    if let (Some(affected), Some(object)) = (affected, receipt.as_object_mut()) {
        object.insert("affected".into(), affected.clone());
    }
    receipt
}

/// 跑一步 `cargo`。**不在这个文件里起进程**：走 `nous_tools::os_env::run_capture_async`
/// （S1 的唯一执行面，spec ch1 判据 6 / 12 守的就是这条）。
///
/// 每步**进日志一行、出日志一行**（#109）：部署侧 `journalctl -u nous-app` 就能看出
/// 「现在卡在 check 还是 build」，不用等这个同步长请求回包。日志不是回包的一部分，
/// 失败仍然只经 `stage` + `error` 回。
///
/// `name` 只用于日志（`<name> → cargo <step> …`）—— 日志里必须能区分并发着的两个触发器，
/// 光有 `step` 时两条 `cargo check 开始` 分不清谁是谁。
async fn run_cargo(
    step: &str,
    name: &str,
    dir: &Path,
    target_dir: &Path,
) -> std::result::Result<(), String> {
    let manifest = dir.join("Cargo.toml").to_string_lossy().to_string();
    let target = target_dir.to_string_lossy().to_string();
    let args = [
        step,
        "--quiet",
        "--manifest-path",
        manifest.as_str(),
        "--target-dir",
        target.as_str(),
    ];
    eprintln!("nous-trigger: 发布 {name} → cargo {step} 开始");
    let started = std::time::Instant::now();
    let captured = nous_tools::os_env::run_capture_async(
        "cargo",
        &args,
        Some(dir),
        BUILD_TIMEOUT,
    )
    .await;
    let elapsed = started.elapsed().as_secs();
    let captured = match captured {
        Ok(captured) => captured,
        Err(error) => {
            eprintln!("nous-trigger: 发布 {name} → cargo {step} 起不来/超时（{elapsed}s）：{error}");
            return Err(error);
        }
    };
    if captured.success {
        eprintln!("nous-trigger: 发布 {name} → cargo {step} 通过（{elapsed}s）");
        return Ok(());
    }
    eprintln!(
        "nous-trigger: 发布 {name} → cargo {step} 失败（退出码 {}，{elapsed}s）",
        captured.code.unwrap_or(-1)
    );
    let tail: String = captured
        .stderr
        .chars()
        .skip(captured.stderr.chars().count().saturating_sub(2000))
        .collect();
    Err(format!(
        "cargo {step} 失败（退出码 {}）：\n{}",
        captured.code.unwrap_or(-1),
        tail.trim()
    ))
}

/// 项目所在 cargo workspace 的根（往上找第一个带 `[workspace]` 表的 `Cargo.toml`）。
///
/// 只扫 `[workspace]` 这一行（不做 TOML 解析）：够用来判「这个项目是不是 workspace 成员」，
/// 而试跑只需要知道从哪一层开始整棵带进沙箱。项目自己就是 workspace（`[workspace]` 在
/// 自己的 `Cargo.toml` 里）时返回项目目录本身。
fn cargo_workspace_root(dir: &Path) -> Option<PathBuf> {
    for ancestor in dir.ancestors() {
        let manifest = ancestor.join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        if text.lines().any(|line| line.trim() == "[workspace]") {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// 把目录**原样**复制到沙箱（跳过 `target` / `.git` / 隐藏项 —— 与提交面同一套跳法）。
///
/// 只给试跑用：复制出来的那一份才是 `cargo` 的 `current_dir`，工作区一个字节都不会被碰。
/// 项目属于 workspace 时，`from` 是 workspace 根（见 [`cargo_workspace_root`]），
/// 否则就是项目目录本身。
fn copy_project(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let target = to.join(&name);
        if path.is_dir() {
            copy_project(&path, &target)?;
        } else if path.is_file() {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

/// 项目内所有该提交的文件（相对仓根），跳过 target / .git / 隐藏项。
fn project_files(dir: &Path, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(dir: &Path, name: &str, prefix: &str, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().to_string();
            if file.starts_with('.') || SKIP_DIRS.contains(&file.as_str()) {
                continue;
            }
            let rel = if prefix.is_empty() {
                file.clone()
            } else {
                format!("{prefix}/{file}")
            };
            if entry.path().is_dir() {
                walk(&entry.path(), name, &rel, out);
            } else if entry.path().is_file() {
                out.push(format!("{name}/{rel}"));
            }
        }
    }
    walk(dir, name, "", &mut out);
    out.sort();
    out
}

/// 根目录 `index.json`：一个触发器一行投影。旧版由 `index.mjs` 生成，现在同一进程里写。
fn write_index(repo: &Repo) -> std::result::Result<(), String> {
    let mut items = Vec::new();
    let entries = std::fs::read_dir(repo.root()).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if let Some(manifest) = read_manifest(&path) {
            items.push(json!({
                "name": name,
                "version": manifest.get("version"),
                "summary": manifest.get("summary"),
                "category": manifest.get("category"),
                "binary": manifest.get("binary"),
                "params": manifest.get("params"),
            }));
        }
    }
    items.sort_by(|a, b| a.get("name").and_then(Value::as_str).cmp(&b.get("name").and_then(Value::as_str)));
    let text = serde_json::to_string_pretty(&json!({ "triggers": items })).map_err(|e| e.to_string())?;
    std::fs::write(repo.root().join("index.json"), text + "\n").map_err(|e| e.to_string())
}

// ── 归档三代 ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ArchiveBody {
    name: String,
}

pub async fn archive<H: Host>(
    State(host): State<H>,
    Json(body): Json<ArchiveBody>,
) -> Result<Json<Value>> {
    lifecycle(host, body, |repo, name| repo.archive(name, None)).await
}

pub async fn restore<H: Host>(
    State(host): State<H>,
    Json(body): Json<ArchiveBody>,
) -> Result<Json<Value>> {
    lifecycle(host, body, |repo, name| repo.restore(name, None)).await
}

pub async fn purge<H: Host>(
    State(host): State<H>,
    Json(body): Json<ArchiveBody>,
) -> Result<Json<Value>> {
    lifecycle(host, body, |repo, name| repo.purge(name, None)).await
}

async fn lifecycle<H: Host>(
    host: H,
    body: ArchiveBody,
    action: impl FnOnce(&Repo, &str) -> std::result::Result<nous_repo::LifecycleResult, RepoError>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    check_name(&body.name)?;
    let result = action(&repo, &body.name).map_err(repo_error)?;
    let push_error = match result.pushed {
        Pushed::Yes => Value::Null,
        Pushed::Unknown => Value::String("没有远端，没推".into()),
        Pushed::No => Value::String("推送未成功：本地提交已保留（查 git 凭据 / 远端）".into()),
    };
    Ok(Json(json!({
        "pushed": pushed_json(result.pushed),
        "pushError": push_error,
        "commit": result.commit,
        "dropped": false,
    })))
}

// ── 类别 ───────────────────────────────────────────────────────────────

fn vocab_path(root: &Path) -> PathBuf {
    root.join("categories.json")
}

/// 词表两种历史写法都认：`["a","b"]` 或 `{"categories":["a","b"]}`。
fn read_vocab(root: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(vocab_path(root)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let array = value
        .as_array()
        .cloned()
        .or_else(|| value.get("categories").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let mut out: Vec<String> = array
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// 词表 = `categories.json` ∪ 所有 `nous.json` 的 category ∪ 它们的每一级前缀。
///
/// 旧仓（j1900 的 `/opt/Nous-Trigger`）根本没有 `categories.json`，类别只写在每条
/// `nous.json` 里；只读文件会让类别树空掉。前缀祖先也要登记，否则 `日常/摘要` 挂不上 `日常`。
fn vocab_with_usage(root: &Path) -> Vec<String> {
    let mut set = BTreeSet::new();
    for category in read_vocab(root) {
        insert_with_parents(&mut set, &category);
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let Some(manifest) = read_manifest(&path) else { continue };
            let Some(categories) = manifest.get("category").and_then(Value::as_array) else {
                continue;
            };
            for category in categories.iter().filter_map(Value::as_str) {
                insert_with_parents(&mut set, category);
            }
        }
    }
    set.into_iter().collect()
}

fn insert_with_parents(set: &mut BTreeSet<String>, category: &str) {
    let mut acc = String::new();
    for part in category.split('/').filter(|part| !part.is_empty()) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        set.insert(acc.clone());
    }
}

fn write_vocab(root: &Path, vocab: &[String]) -> Result<()> {
    let text = serde_json::to_string_pretty(vocab)
        .map_err(|e| internal(format!("词表序列化失败：{e}")))?;
    std::fs::write(vocab_path(root), text + "\n")
        .map_err(|e| internal(format!("写 categories.json 失败：{e}")))
}

/// 改所有 `nous.json` 的 `category` 数组：`rename` 带子类一起搬，`remove` 连子类一起摘。
fn rewrite_manifests(root: &Path, old: &str, new: Option<&str>) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let manifest_path = path.join("nous.json");
        let Ok(text) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(categories) = value.get("category").and_then(Value::as_array).cloned() else {
            continue;
        };
        let mapped: Vec<Value> = categories
            .into_iter()
            .filter_map(|item| {
                let category = item.as_str()?;
                if category == old {
                    new.map(|value| Value::String(value.to_string()))
                } else if let Some(rest) = category.strip_prefix(&format!("{old}/")) {
                    new.map(|value| Value::String(format!("{value}/{rest}")))
                } else {
                    Some(item.clone())
                }
            })
            .collect();
        if let Some(object) = value.as_object_mut() {
            object.insert("category".into(), Value::Array(mapped));
        }
        let text = serde_json::to_string_pretty(&value)
            .map_err(|e| internal(format!("序列化 {name}/nous.json 失败：{e}")))?;
        std::fs::write(&manifest_path, text + "\n")
            .map_err(|e| internal(format!("写 {name}/nous.json 失败：{e}")))?;
    }
    Ok(())
}

pub async fn categories<H: Host>(State(host): State<H>) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    Ok(Json(json!({ "categories": vocab_with_usage(repo.root()) })))
}

#[derive(Debug, Deserialize)]
pub struct VocabBody {
    op: String,
    name: String,
    #[serde(default)]
    to: Option<String>,
}

/// `POST /v1/trigger-projects/categories`：`add` / `rename` / `remove`。不提交（sync 才提交）。
pub async fn edit_vocab<H: Host>(
    State(host): State<H>,
    Json(body): Json<VocabBody>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let root = repo.root();
    let mut vocab = vocab_with_usage(root);
    match body.op.as_str() {
        "add" => {
            if !vocab.iter().any(|c| c == &body.name) {
                vocab.push(body.name.clone());
            }
        }
        "rename" => {
            let to = body
                .to
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| bad("rename 缺 to"))?;
            check_category(to)?;
            for category in &mut vocab {
                if category == &body.name {
                    *category = to.to_string();
                } else if let Some(rest) = category.strip_prefix(&format!("{}/", body.name)) {
                    *category = format!("{to}/{rest}");
                }
            }
            rewrite_manifests(root, &body.name, Some(to))?;
        }
        "remove" => {
            vocab.retain(|category| {
                category != &body.name && !category.starts_with(&format!("{}/", body.name))
            });
            rewrite_manifests(root, &body.name, None)?;
        }
        other => return Err(bad(format!("不认识的 op：{other}"))),
    }
    vocab.sort();
    vocab.dedup();
    write_vocab(root, &vocab)?;
    Ok(Json(catalog_value(&repo)?))
}

fn check_category(category: &str) -> Result<()> {
    if category.trim().is_empty()
        || category.starts_with('/')
        || category.ends_with('/')
        || category.split('/').any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(bad(format!("类别不合法：{category}")));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct SetCategoryBody {
    name: String,
    category: Vec<String>,
}

/// `POST /v1/trigger-projects/category`：给一个触发器挂/换类别（单值写进 `category` 数组）。
pub async fn set_category<H: Host>(
    State(host): State<H>,
    Json(body): Json<SetCategoryBody>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let dir = project_dir(&repo, &body.name)?;
    for category in &body.category {
        check_category(category)?;
    }
    let manifest_path = dir.join("nous.json");
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| internal(format!("读 nous.json 失败：{e}")))?;
    let mut value: Value = serde_json::from_str(&text)
        .map_err(|e| internal(format!("nous.json 不是 JSON：{e}")))?;
    if let Some(object) = value.as_object_mut() {
        object.insert("category".into(), json!(body.category));
    }
    let text = serde_json::to_string_pretty(&value)
        .map_err(|e| internal(format!("序列化 nous.json 失败：{e}")))?;
    std::fs::write(&manifest_path, text + "\n")
        .map_err(|e| internal(format!("写 nous.json 失败：{e}")))?;

    let mut vocab = vocab_with_usage(repo.root());
    for category in &body.category {
        if !vocab.iter().any(|c| c == category) {
            vocab.push(category.clone());
        }
    }
    vocab.sort();
    vocab.dedup();
    write_vocab(repo.root(), &vocab)?;
    Ok(Json(catalog_value(&repo)?))
}

// ── 排序 ─────────────────────────────────────────────────────────────────

/// 排序表在 `<root>/order.json`（`{"v":1,"order":[...]}`），和仓里其它东西一起提交。
/// 形状照 `/v1/presets/:section/order` —— 同一个「整段顺序」的语义，客户端不用学两套。
fn order_path(root: &Path) -> PathBuf {
    root.join("order.json")
}

/// 表坏了当没排过：排序是装饰，不该让整页 500。
fn read_order(root: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(order_path(root)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value
        .get("order")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// 盘上活着的触发器名（`.archive` 这类隐藏目录不算）。
fn live_names(root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') {
                names.push(name);
            }
        }
    }
    names.sort();
    names
}

/// 生效顺序：表里认得、且盘上还在的，按表排；其余按名字补在后面（新建的落尾）。
fn effective_order(root: &Path) -> Vec<String> {
    let names = live_names(root);
    let mut ordered: Vec<String> = Vec::new();
    for name in read_order(root) {
        if names.contains(&name) && !ordered.contains(&name) {
            ordered.push(name);
        }
    }
    for name in names {
        if !ordered.contains(&name) {
            ordered.push(name);
        }
    }
    ordered
}

fn write_order(root: &Path, order: &[String]) -> Result<()> {
    let text = serde_json::to_string_pretty(&json!({ "v": 1, "order": order }))
        .map_err(|e| internal(format!("排序表序列化失败：{e}")))?;
    std::fs::write(order_path(root), text + "\n")
        .map_err(|e| internal(format!("写 order.json 失败：{e}")))
}

/// `GET /v1/trigger-projects/order`：生效顺序（含补齐），不是裸的 `order.json`。
pub async fn get_order<H: Host>(State(host): State<H>) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    Ok(Json(json!({ "order": effective_order(repo.root()) })))
}

#[derive(Debug, Deserialize)]
pub struct OrderBody {
    order: Vec<String>,
}

/// `PUT /v1/trigger-projects/order`：整段顺序。不认的名字丢掉、漏掉的名字补在后面 ——
/// 和 presets 的 `put_order` 一个语义，客户端不用负责把表补全。不提交（等 sync/publish）。
pub async fn put_order<H: Host>(
    State(host): State<H>,
    Json(body): Json<OrderBody>,
) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let root = repo.root();
    let existing = effective_order(root);
    let mut ordered: Vec<String> = Vec::new();
    for name in body.order {
        if existing.contains(&name) && !ordered.contains(&name) {
            ordered.push(name);
        }
    }
    for name in existing {
        if !ordered.contains(&name) {
            ordered.push(name);
        }
    }
    write_order(root, &ordered)?;
    Ok(Json(json!({ "order": ordered })))
}

fn catalog_value(repo: &Repo) -> Result<Value> {
    // 词表 / 类别端点回的是同一份清单投影。这里**没查库**（`list_value` 传空表）：
    // 所以每条卡片的 `templateRef` / `firesAllowedBy` 恒为 `null` / `[]` ——
    // 不是「没有引用面」，而是这两个端点只要名字与类别，不去开库。
    let value = list_value(repo, &BTreeMap::new())?;
    Ok(json!({
        "catalog": value.get("triggers").cloned().unwrap_or(json!([])),
        "categories": value.get("categories").cloned().unwrap_or(json!([])),
    }))
}

/// `POST /v1/trigger-projects/sync`：只提交词表 / 清单，不碰 `.rs`（代码要走 publish）。
pub async fn sync<H: Host>(State(host): State<H>) -> Result<Json<Value>> {
    let repo = repo(&host)?;
    let mut paths = vec!["categories.json".to_string(), "index.json".to_string()];
    if let Ok(entries) = std::fs::read_dir(repo.root()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if path.join("nous.json").is_file() {
                paths.push(format!("{name}/nous.json"));
            }
        }
    }
    paths.retain(|path| repo.root().join(path).exists());
    let commit = repo
        .commit(&paths, "trigger: 同步词表与清单", None)
        .map_err(repo_error)?;
    let push_error = match commit.pushed {
        Pushed::Yes => Value::Null,
        Pushed::Unknown => Value::String("没有远端，没推".into()),
        Pushed::No => Value::String("推送未成功：本地提交已保留（查 git 凭据 / 远端）".into()),
    };
    Ok(Json(json!({
        "committed": true,
        "pushed": pushed_json(commit.pushed),
        "pushError": push_error,
        "head": short_head(commit.commit),
    })))
}

/// 把 epoch 秒转成 `YYYY-MM-DD`（归档行只需要日期，不引时间库）。
fn ymd(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

