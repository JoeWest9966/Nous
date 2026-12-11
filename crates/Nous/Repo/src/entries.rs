//! 资源仓管理面的纯逻辑：名字 / 路径校验、递归清单、骨架落盘、发布。
//!
//! 三个私库（技能 / 模板 / 扩展）共用**同一套文件形状**：仓根下一条目一个目录，
//! 目录里是若干文本文件。`/v1/{skills,prompts,extensions}/{files,file,create,publish}`
//! 那一组端点的 HTTP 翻译在各自的插件里，**盘面规矩只写在这里** —— 抄第二份就等于
//! 让「什么名字合法」「清单截到多少个文件」出现两处真相。
//!
//! 这里不 spawn `git`（发布走 [`Repo::commit`] / [`Repo::sync`]），也不读环境变量：
//! 仓根由调用方给。

use std::path::Path;

use serde::Serialize;
use serde_json::json;

use crate::{Repo, RepoError, Result, WriteFile, MAX_FILE_BYTES};

/// 一次列清单最多这么多文件（旧面板 spec §6.1 同一个数）：递归不设层数上限，
/// 只靠这个数刹车 —— 截到第 4 层等于「文件在盘上、面板里看不见」。
pub const MAX_FILES: usize = 200;

/// 名字最长多少字（旧面板 `checkName` 同一个数）。
pub const MAX_NAME: usize = 64;

/// 仓库根下不是条目的保留名（撞上它们 = 把 index.json 当技能编辑）。
pub const RESERVED: &[&str] = &[
    "categories.json",
    // 删除名单的旧位置（升级兜底读；新位置在 `NOUS_DATA/extend/deleted.json`）。
    "deleted-extensions.json",
    "index.json",
    "index.mjs",
    "nous.json",
    "SKILL.md",
    "PROMPT.md",
    "README.md",
    "settings.json",
    "sources.json",
    "AGENTS.md",
    "test",
    "node_modules",
];

/// 旧面板 `checkName` 的同一套规矩：名字就是目录名、就是会话里的键。
///
/// 只认小写字母 / 数字 / 点 / 下划线 / 连字符，且以字母或数字开头；保留名不许用。
pub fn check_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(RepoError::BadRequest("名字不能为空".into()));
    }
    if name.chars().count() > MAX_NAME {
        return Err(RepoError::BadRequest(format!(
            "名字太长（最多 {MAX_NAME} 字）：{name}"
        )));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or_default();
    let valid = first.is_ascii_lowercase() || first.is_ascii_digit();
    let rest = name
        .chars()
        .skip(1)
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    if !valid || !rest {
        return Err(RepoError::BadRequest(format!(
            "名字只认小写字母、数字、点、下划线、连字符，且以字母或数字开头：{name}"
        )));
    }
    if RESERVED.contains(&name) {
        return Err(RepoError::BadRequest(format!(
            "「{name}」是仓库自己的文件名，不能当条目名"
        )));
    }
    Ok(name.to_string())
}

/// 条目目录里的相对路径：不许绝对路径、不许 `..`、不许反斜杠 —— 串到别的条目里
/// 也算「逃出这一条」（[`crate::files::safe_path`] 只保证不出仓根）。
pub fn check_path(raw: &str) -> Result<String> {
    let path = raw.trim();
    if path.is_empty() {
        return Err(RepoError::BadRequest("path 不能为空".into()));
    }
    if path.starts_with('/') || path.contains('\\') {
        return Err(RepoError::BadRequest(format!(
            "路径必须是条目目录里的相对路径：{path}"
        )));
    }
    if path.split('/').any(|part| part == ".." || part == ".") {
        return Err(RepoError::BadRequest(format!("路径里有 .. 或 .：{path}")));
    }
    Ok(path.to_string())
}

/// 类别路径里每一段最长多少字（`工程/事故` 的 `工程`、`事故` 各算一段）。
const MAX_CATEGORY_SEGMENT: usize = 40;

/// 类别路径校验：`工程` / `工程/事故`；空串 = 未分类。
///
/// 类别是**目录**（2026-12-08 合仓），所以这里只挡路径穿越与深度：
/// - 段数上限由 `library.json` 的 `categories.maxDepth` 给（默认 2）；
/// - 允许中文（现有词表就是中文），但禁止 `.` / `..` / 反斜杠 / 点开头段 / 空段。
///
/// 返回规范化后的 `a/b`（未分类回 `""`）。
pub fn check_category(raw: &str) -> Result<String> {
    let text = raw.trim().trim_matches('/');
    if text.is_empty() {
        return Ok(String::new());
    }
    if text.contains('\\') {
        return Err(RepoError::BadRequest(format!("类别路径不许有反斜杠：{text}")));
    }
    let parts: Vec<&str> = text.split('/').collect();
    let depth = nous_env::max_category_depth();
    if parts.len() > depth {
        return Err(RepoError::BadRequest(format!(
            "类别最多 {depth} 段（形状是 <类别>/<条目>）：{text}"
        )));
    }
    for part in &parts {
        if part.is_empty() || *part == "." || *part == ".." {
            return Err(RepoError::BadRequest(format!("类别路径里有空段或 ..：{text}")));
        }
        if part.starts_with('.') {
            return Err(RepoError::BadRequest(format!("类别段不许以点开头：{part}")));
        }
        if part.chars().count() > MAX_CATEGORY_SEGMENT {
            return Err(RepoError::BadRequest(format!(
                "类别段太长（最多 {MAX_CATEGORY_SEGMENT} 字）：{part}"
            )));
        }
    }
    Ok(parts.join("/"))
}

/// 条目在仓里的相对目录（`工程/事故/incident-postmortem` 或 `code-review`）。
///
/// 合仓后条目住在类别目录里，深度由 `library.json` 封顶（默认 2）。判定「这是一个
/// 条目」只看盘：目录里有 `nous.json`，或该目录里有主文件（`SKILL.md` / `PROMPT.md`
/// / `index.js`）。**不读 `index.json`** —— 索引是生成物，盘才是真相。
///
/// 找不到 → `None`（调用方翻 404，不猜）。
pub fn entry_rel(root: &Path, name: &str) -> Option<String> {
    // 两个名字都得认：**目录名**和 `nous.json` 里的 `name`。
    //
    // 症状（2026-12-10 真机）：一条技能的目录是 `123-2`（当年撞名落的后缀），而
    // `nous.json` 的 `name` 还是 `123`；列表 / 归档按钮给的是 `nous.json` 那个名字，
    // 老实现只拿目录名比，于是 `POST /v1/skills/archive {"name":"123"}` 回
    // `要归档的单元不存在：123` —— 盘上明明有。
    //
    // 目录名精确命中优先：撞名后缀那一条（`123-2`）与「名字就叫 `123` 的目录」是两条时，
    // 用户点哪条就是哪条，不能被 manifest 的同名条目抢走。
    fn walk(
        dir: &Path,
        prefix: &str,
        depth: usize,
        max: usize,
        name: &str,
        manifest_hit: &mut Option<String>,
    ) -> Option<String> {
        let mut dirs: Vec<_> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
            .collect();
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            let child = entry.file_name().to_string_lossy().into_owned();
            if child.starts_with('.') || child == "node_modules" || child == "test" {
                continue;
            }
            let rel = if prefix.is_empty() { child.clone() } else { format!("{prefix}/{child}") };
            let path = entry.path();
            if is_entry_dir(&path) {
                if child == name {
                    return Some(rel);
                }
                if manifest_hit.is_none() && manifest_name(&path).as_deref() == Some(name) {
                    *manifest_hit = Some(rel);
                }
                continue;
            }
            if depth < max {
                if let Some(found) = walk(&path, &rel, depth + 1, max, name, manifest_hit) {
                    return Some(found);
                }
            }
        }
        None
    }
    let mut manifest_hit = None;
    walk(root, "", 0, nous_env::max_category_depth(), name, &mut manifest_hit).or(manifest_hit)
}

/// 条目 `nous.json` 里的 `name`（读不到 / 不是字符串 → `None`）。
fn manifest_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("nous.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("name").and_then(serde_json::Value::as_str).map(str::to_string)
}

/// 仓里所有条目的 `(相对目录, 名字)`，最长 rel 在前。
///
/// 路径 → 条目的映射（pending 分组、上游对比、归档）都靠它：合仓后路径第一段是类别，
/// 只按第一段切会把一个类别当成一条条目。与 [`entry_rel`] 同一个遍历口径。
pub fn entry_rels(root: &Path) -> Vec<(String, String)> {
    fn walk(root: &Path, prefix: &str, depth: usize, max: usize, out: &mut Vec<(String, String)>) {
        let dir = if prefix.is_empty() { root.to_path_buf() } else { root.join(prefix) };
        let Ok(read_dir) = std::fs::read_dir(&dir) else { return };
        let mut dirs: Vec<_> = read_dir.flatten().collect();
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "node_modules" || name == "test" {
                continue;
            }
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            let path = entry.path();
            if is_entry_dir(&path) {
                out.push((rel, name));
            } else if depth < max {
                walk(root, &rel, depth + 1, max, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", 0, nous_env::max_category_depth(), &mut out);
    // 最长前缀优先：类别名与条目名重名时也不会认错。
    out.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    out
}

/// 一个目录「是一条条目」的盘上证据：有清单，或有任一主文件。
pub(crate) fn is_entry_dir(dir: &Path) -> bool {
    ["nous.json", "SKILL.md", "PROMPT.md", "index.js"]
        .iter()
        .any(|file| dir.join(file).is_file())
}

/// 条目目录的绝对路径（找不到 → 404，不猜）。
fn entry_dir(repo: &Repo, name: &str, label: &str) -> Result<(String, std::path::PathBuf)> {
    let rel = entry_rel(repo.root(), name)
        .ok_or_else(|| RepoError::NotFound(format!("仓库里没有这个{label}：{name}")))?;
    Ok((rel.clone(), repo.root().join(rel)))
}

/// 清单里的一行：相对路径 + 字节数（面板据此画树、判断要不要给预览）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EntryFile {
    pub path: String,
    pub size: u64,
}

/// `GET /v1/{kind}/files`：递归清单，正文与附件一起给（不按扩展名筛）。
///
/// 跳过点开头的文件与 `node_modules`；符号链接一律不进列表（面板是编辑器，
/// 不是任意路径的读口）；超过 [`MAX_FILE_BYTES`] 的也不列（读它必然失败）。
/// 遍历口径只有 [`walk`] 一份（draft 计数也用它）；200 文件上限由 `walk` 刹车。
pub fn list_entry_files(repo: &Repo, name: &str) -> Result<Vec<EntryFile>> {
    let (_, dir) = entry_dir(repo, name, "条目")?;
    let mut out = Vec::new();
    walk(&dir, "", &mut out);
    Ok(out)
}

/// 递归走一个条目目录。`rel` 是前缀（列清单时是空串，draft 时是 `<name>`）。
///
/// 返回 **是否被 [`MAX_FILES`] 截断** —— 截断不是静默事实：调用方要把它带进结果
/// （列清单回 `truncated`，draft 说明是下限）。文件集合口径只有这一份：
/// 跳过点开头与 `node_modules`、符号链接不进、超过 [`MAX_FILE_BYTES`] 的不列。
pub(crate) fn walk(dir: &Path, rel: &str, out: &mut Vec<EntryFile>) -> bool {
    if out.len() >= MAX_FILES {
        return true;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= MAX_FILES {
            return true;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if kind.is_dir() {
            if walk(&entry.path(), &child, out) {
                return true;
            }
            continue;
        }
        // 符号链接一律不进列表：面板是编辑器，不是任意路径的读口。
        if !kind.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_FILE_BYTES as u64 {
            continue;
        }
        out.push(EntryFile { path: child, size: meta.len() });
    }
    false
}

/// 条目在不在（是目录才算）。不在 → 404，**不是**空清单：
/// 「这条没了」和「这条一个文件都没有」是两件事。
pub fn require_entry(repo: &Repo, name: &str, label: &str) -> Result<()> {
    entry_dir(repo, name, label).map(|_| ())
}

/// 条目所在类别（`""` = 未分类）。`entry_rel` 的父路径。
pub fn entry_category(repo: &Repo, name: &str) -> Result<String> {
    let (rel, _) = entry_dir(repo, name, "条目")?;
    Ok(match rel.rsplit_once('/') {
        Some((category, _)) => category.to_string(),
        None => String::new(),
    })
}

/// 一条新条目要落的那两个文件：主文件（`SKILL.md` / `PROMPT.md`）+ `nous.json`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skeleton {
    pub primary: &'static str,
    pub primary_text: String,
    pub summary: String,
    pub category: Vec<String>,
}

impl Skeleton {
    /// 技能骨架：`description` 走 JSON 字符串字面量 —— 引号 / 反斜杠都被转义，
    /// frontmatter 不会被一句话里的 `---` 撕开。
    pub fn skill(name: &str, description: &str) -> Self {
        let quoted = serde_json::to_string(description).unwrap_or_else(|_| "\"\"".to_string());
        Self {
            primary: "SKILL.md",
            primary_text: format!("---\nname: {name}\ndescription: {quoted}\n---\n\n# {name}\n"),
            summary: String::new(),
            category: Vec::new(),
        }
    }

    /// 模板骨架：正文可给；不给就落一个 `# <name>` 标题。
    pub fn prompt(name: &str, summary: &str, body: &str) -> Self {
        let text = if body.trim().is_empty() {
            format!("# {name}\n")
        } else {
            body.to_string()
        };
        Self {
            primary: "PROMPT.md",
            primary_text: text,
            summary: summary.to_string(),
            category: Vec::new(),
        }
    }

    pub fn with_category(mut self, category: Vec<String>) -> Self {
        self.category = category;
        self
    }

    /// `nous.json` 的正文（`{name, summary, category}`，缩进 + 尾换行）。
    pub fn manifest(&self, name: &str) -> String {
        let manifest = json!({
            "name": name,
            "summary": self.summary,
            "category": self.category,
        });
        serde_json::to_string_pretty(&manifest)
            .map(|text| text + "\n")
            .unwrap_or_else(|_| "{}\n".to_string())
    }
}

/// `POST /v1/{kind}/create`：落骨架两个文件，**不提交**。
///
/// 先写点开头的暂存目录再 `rename` —— 半截目录不许落到条目根里
/// （落一半就失败的话，面板会看见一条缺 `nous.json` 的「技能」）。
/// 已存在 → 409：换个名字，或者直接去改它。
pub fn create_entry(repo: &Repo, name: &str, category: &str, skeleton: &Skeleton) -> Result<()> {
    let category = check_category(category)?;
    let rel = if category.is_empty() { name.to_string() } else { format!("{category}/{name}") };
    let landing = repo.root().join(&rel);
    if landing.exists() || entry_rel(repo.root(), name).is_some() {
        return Err(RepoError::Conflict {
            message: format!("{name}/ 已经在了 —— 换个名字，或者直接去改它"),
            current: None,
            etag: None,
        });
    }
    // 暂存目录落在**父目录**里（不是仓根）：跨目录 `rename` 在挂载点边界会 EXDEV，
    // 而且半截目录落进类别目录本来就会出现在别人的列表里。
    let parent = if category.is_empty() { repo.root().to_path_buf() } else { repo.root().join(&category) };
    std::fs::create_dir_all(&parent).map_err(|e| RepoError::Io(e.to_string()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let staging = parent.join(format!(".new-{name}-{stamp}"));
    std::fs::create_dir(&staging).map_err(|e| RepoError::Io(e.to_string()))?;
    let landed = (|| {
        std::fs::write(staging.join(skeleton.primary), &skeleton.primary_text)
            .map_err(|e| RepoError::Io(e.to_string()))?;
        std::fs::write(staging.join("nous.json"), skeleton.manifest(name))
            .map_err(|e| RepoError::Io(e.to_string()))?;
        std::fs::rename(&staging, &landing).map_err(|e| RepoError::Io(e.to_string()))
    })();
    if landed.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    landed
}

/// 发布的结果：要么提交了一条，要么只是把已提交的推上去。
///
/// 形状与 [`crate::CommitResult`] **逐字一致**（`{commit, pushed, refs}`）：
/// 只推没提交那条分支回 `commit: null` —— 客户端按同一个形状读，不认第二种。
#[derive(Debug, Clone, Serialize)]
pub struct Published {
    /// 提交的 hash；只推没提交时是 `null`。
    pub commit: Option<String>,
    pub pushed: crate::Pushed,
    pub refs: Vec<String>,
}

/// `POST /v1/{kind}/publish`：把私库里 dirty 的路径提交（并尝试 push）。
///
/// 自己不拼 `git add`：先问 [`Repo::pending`] 拿 dirty 路径，再交给 [`Repo::commit`]
/// —— 内容闸与 pathspec 防搭车都在那一层。
///
/// 只有「已提交没推」时再 commit 一次会撞 `nothing to commit`，所以那条分支只推。
/// 两样都没有 → 400（「没有待发布的改动」是调用方的操作问题，不是仓库坏了）。
pub fn publish_entry(repo: &Repo, message: &str) -> Result<Published> {
    let units = repo.pending()?;
    let mut paths: Vec<String> = Vec::new();
    let mut unpushed = false;
    for unit in &units {
        if unit.state == "unpushed" {
            unpushed = true;
            continue;
        }
        for path in &unit.paths {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }

    if !paths.is_empty() {
        let result = repo.commit(&paths, message, None)?;
        return Ok(Published {
            commit: Some(result.commit),
            pushed: result.pushed,
            refs: result.refs,
        });
    }
    if unpushed {
        let pushed = repo.sync()?;
        return Ok(Published { commit: None, pushed, refs: Vec::new() });
    }
    Err(RepoError::BadRequest("没有待发布的改动".into()))
}

/// 类别目录操作的回执：`{op, from, to, moved, categories}`。
///
/// `moved` 是被挪了目录的条目名（排序）；`categories` 是改完之后盘上真有的类别路径
/// （父在子前）—— 客户端拿它直接重画树，不必再猜一次。
#[derive(Debug, Clone, Serialize)]
pub struct CategoryChange {
    pub op: String,
    pub from: String,
    pub to: String,
    pub moved: Vec<String>,
    pub categories: Vec<String>,
}

/// 盘上真有的类别路径（每个含条目的目录及其祖先），父在子前、按名字排。
///
/// 与 [`entry_rels`] 同一个遍历口径：一条 `工程/事故/x` 贡献 `工程` 与 `工程/事故`。
pub fn category_dirs(root: &Path) -> Vec<String> {
    use std::collections::BTreeSet;
    // **按盘扫目录，不按条目反推**。反推那版有个致命的可见性 bug：刚 `add` 出来的空类别
    // 一条条目都没有，于是 `categories` 里没有它 —— 用户在界面上点了「加类别」，什么都
    // 没出现（2026-12-10 真机：`POST …/categories {op:add}` 回 200 + `categories: []`）。
    // 类别就是目录，盘的真相就该是这一层的真相。
    fn walk(root: &Path, prefix: &str, depth: usize, max: usize, out: &mut BTreeSet<String>) {
        let dir = if prefix.is_empty() { root.to_path_buf() } else { root.join(prefix) };
        let Ok(read_dir) = std::fs::read_dir(&dir) else { return };
        let mut dirs: Vec<_> = read_dir.flatten().collect();
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // 与 `entry_rels` 同一套跳过规则（点开头、`node_modules`、`test`）。
            if name.starts_with('.') || name == "node_modules" || name == "test" {
                continue;
            }
            let path = entry.path();
            // 条目目录不是类别（它自己带 `nous.json` / 主文件）。
            if is_entry_dir(&path) {
                continue;
            }
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            out.insert(rel.clone());
            if depth + 1 < max {
                walk(root, &rel, depth + 1, max, out);
            }
        }
    }
    let mut set: BTreeSet<String> = BTreeSet::new();
    walk(root, "", 0, nous_env::max_category_depth(), &mut set);
    // 条目反推那一路留着兜底：`max_category_depth` 收紧、或者盘上出现「条目深过类别上限」
    // 的历史数据时，条目自己说的类别也不能从清单里消失。
    for (rel, _) in entry_rels(root) {
        let parts: Vec<&str> = rel.split('/').collect();
        let mut acc = String::new();
        for seg in parts.iter().take(parts.len().saturating_sub(1)) {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            set.insert(acc.clone());
        }
    }
    set.into_iter().collect()
}

/// 类别目录的增 / 改名 / 删（`POST /v1/repos/{repo}/categories`）。
///
/// 合仓后类别就是目录，所以这三个动作是**目录动作**，不是一份词表的增删：
/// - `add`：建目录（父目录一起建）。条目一条不动。
/// - `rename`：`from` 连同子类别改前缀（`写作` → `文字` 时 `写作/长文` → `文字/长文`），
///   被挪条目的 `nous.json` 的 `category` 跟着改，目录用 `git mv` 挪（历史不断）。
/// - `remove`：目录删掉，里面的条目清成未分类（挪回 kind 根，不删内容），
///   子类别目录一起删。**它不删条目** —— 那是 `archive` / `purge` 的事。
///
/// 只动工作区，**不提交**：调用方接着走 `publish`（与 create / duplicate 同一条规矩）。
pub fn category_op(root: &Path, op: &str, from: &str, to: Option<&str>) -> Result<CategoryChange> {
    let from = check_category(from)?;
    let to = match to {
        Some(raw) => check_category(raw)?,
        None => String::new(),
    };
    match op {
        "add" => {
            if from.is_empty() {
                return Err(RepoError::BadRequest("加类别要给名字".into()));
            }
            let dir = root.join(&from);
            if dir.is_dir() {
                return Err(RepoError::Conflict {
                    message: format!("类别已经在了：{from}"),
                    current: None,
                    etag: None,
                });
            }
            std::fs::create_dir_all(&dir).map_err(|e| RepoError::Io(e.to_string()))?;
            Ok(CategoryChange {
                op: op.into(),
                from,
                to: String::new(),
                moved: Vec::new(),
                categories: category_dirs(root),
            })
        }
        "rename" => {
            if from.is_empty() || to.is_empty() {
                return Err(RepoError::BadRequest("改名要给原名和新名字".into()));
            }
            let from_dir = root.join(&from);
            if !from_dir.is_dir() {
                return Err(RepoError::NotFound(format!("类别目录不存在：{from}")));
            }
            if from == to {
                return Ok(CategoryChange {
                    op: op.into(),
                    from,
                    to,
                    moved: Vec::new(),
                    categories: category_dirs(root),
                });
            }
            let to_dir = root.join(&to);
            if to_dir.exists() {
                return Err(RepoError::Conflict {
                    message: format!("目标类别已经在了：{to}"),
                    current: None,
                    etag: None,
                });
            }
            let moved: Vec<String> = entries_under(root, &from)
                .into_iter()
                .map(|(_, name)| name)
                .collect();
            if let Some(parent) = to_dir.parent() {
                std::fs::create_dir_all(parent).map_err(|e| RepoError::Io(e.to_string()))?;
            }
            // 已跟踪的目录用 `git mv`（历史跟着走）；没跟踪的（新建没发布）直接 rename。
            move_dir(root, &from, &to)?;
            // 挪过去之后，每条的真实目录前缀变成 `to`（含子类别 `to/子`）。
            for (rel, _) in entries_under(root, &to) {
                let parent = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("").to_string();
                rewrite_manifest_category(root, &rel, &parent)?;
            }
            Ok(CategoryChange {
                op: op.into(),
                from,
                to,
                moved,
                categories: category_dirs(root),
            })
        }
        "remove" => {
            if from.is_empty() {
                return Err(RepoError::BadRequest("删类别要给名字".into()));
            }
            let from_dir = root.join(&from);
            if !from_dir.is_dir() {
                return Err(RepoError::NotFound(format!("类别目录不存在：{from}")));
            }
            // 不删内容：里面的条目挪回 kind 根（清成未分类），子类别目录一起没了。
            let mut moved = Vec::new();
            for (rel, name) in entries_under(root, &from) {
                let landing = unique_landing(root, &name);
                if git_tracked(root, &rel)? {
                    let repo_rel = crate::git::repo_path(root, &rel);
                    let repo_dest = crate::git::repo_path(root, &landing);
                    crate::git::git_ok(root, &["mv", &repo_rel, &repo_dest])?;
                } else {
                    std::fs::rename(root.join(&rel), root.join(&landing))
                        .map_err(|e| RepoError::Io(e.to_string()))?;
                }
                rewrite_manifest_category(root, &landing, "")?;
                moved.push(name);
            }
            if from_dir.exists() {
                std::fs::remove_dir_all(&from_dir).map_err(|e| RepoError::Io(e.to_string()))?;
            }
            Ok(CategoryChange {
                op: op.into(),
                from,
                to: String::new(),
                moved,
                categories: category_dirs(root),
            })
        }
        other => Err(RepoError::BadRequest(format!(
            "不认识的 op：{other}（只有 add / rename / remove）"
        ))),
    }
}

/// 某个类别前缀下所有条目（含子类别）的 `(相对目录, 名字)`；口径同 [`entry_rels`]。
fn entries_under(root: &Path, category: &str) -> Vec<(String, String)> {
    entry_rels(root)
        .into_iter()
        .filter(|(rel, _)| {
            let parent = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            parent == category || parent.starts_with(&format!("{category}/"))
        })
        .collect()
}

/// 挪类别目录：跟踪过就 `git mv`（index 里有记录，历史不断），没跟踪过就直接 rename。
fn move_dir(root: &Path, from: &str, to: &str) -> Result<()> {
    let from_repo = crate::git::repo_path(root, from);
    let to_repo = crate::git::repo_path(root, to);
    if git_tracked(root, from)? {
        crate::git::git_ok(root, &["mv", &from_repo, &to_repo]).map(|_| ())
    } else {
        let src = root.join(from);
        let dest = root.join(to);
        std::fs::rename(&src, &dest).map_err(|e| RepoError::Io(e.to_string()))
    }
}

fn git_tracked(root: &Path, rel: &str) -> Result<bool> {
    let repo_rel = crate::git::repo_path(root, rel);
    Ok(!crate::git::git_ok(root, &["ls-files", "--", &repo_rel])?.trim().is_empty())
}

/// 条目挪到 kind 根时撞名 → `name-2`、`name-3`…（不覆盖别人的内容）。
fn unique_landing(root: &Path, name: &str) -> String {
    if !root.join(name).exists() {
        return name.to_string();
    }
    for n in 2..1000 {
        let candidate = format!("{name}-{n}");
        if !root.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{name}-{}", std::process::id())
}

/// 改一条条目 `nous.json` 的 `category`（单值目录化之后是 `[前缀]`，空 = 未分类）。
fn rewrite_manifest_category(root: &Path, rel: &str, category: &str) -> Result<()> {
    let path = root.join(rel).join("nous.json");
    if !path.is_file() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&path).map_err(|e| RepoError::Io(e.to_string()))?;
    let mut manifest: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| RepoError::Io(format!("解析清单：{e}")))?;
    let Some(map) = manifest.as_object_mut() else {
        return Ok(());
    };
    if category.is_empty() {
        map.remove("category");
    } else {
        map.insert("category".into(), serde_json::json!([category]));
    }
    let bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
    let mut bytes = bytes;
    bytes.push(b'\n');
    std::fs::write(&path, bytes).map_err(|e| RepoError::Io(e.to_string()))
}

/// 复制一条目的回执：`{name, to, files}`，与扩展的 `duplicate` 同形。
#[derive(Debug, Clone, Serialize)]
pub struct Duplicate {
    /// 源条目名。
    pub name: String,
    /// 新条目名。
    pub to: String,
    /// 拷过去的相对路径（递归、跳过点开头与 `node_modules`），已排序。
    pub files: Vec<String>,
}

/// `POST /v1/{kind}/duplicate`：整目录复制一条目（`from` → `to`），改名字，**不提交**。
///
/// 与 `create` 的区别只有一个：源不是空骨架，而是另一条已有目录（含子目录 / 附件）。
/// `primary` 是「主文件里也写着条目名」的那个文件名（技能是 `SKILL.md` 的
/// frontmatter `name:`；模板的 `PROMPT.md` 没有内嵌名字，传 `None`）。
/// 先拷进点开头的暂存目录再 `rename`，半截副本不许落到条目根里（同 [`create_entry`]）。
pub fn duplicate_entry(
    repo: &Repo,
    from: &str,
    to: &str,
    primary: Option<&str>,
) -> Result<Duplicate> {
    let from = check_name(from)?;
    let to = check_name(to)?;
    // 副本落在**源条目所在的类别**里：复制一条技能不该把它搬到未分类。
    let (from_rel, source) = entry_dir(repo, &from, "条目")?;
    let category = match from_rel.rsplit_once('/') {
        Some((category, _)) => category.to_string(),
        None => String::new(),
    };
    let to_rel = if category.is_empty() { to.clone() } else { format!("{category}/{to}") };
    let landing = repo.root().join(&to_rel);
    if landing.exists() {
        return Err(RepoError::Conflict {
            message: format!("{to}/ 已经在了 —— 换个名字，或者直接去改它"),
            current: None,
            etag: None,
        });
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    if entry_rel(repo.root(), &to).is_some() {
        return Err(RepoError::Conflict {
            message: format!("{to}/ 已经在了 —— 换个名字，或者直接去改它"),
            current: None,
            etag: None,
        });
    }
    let staging_parent = if category.is_empty() { repo.root().to_path_buf() } else { repo.root().join(&category) };
    std::fs::create_dir_all(&staging_parent).map_err(|e| RepoError::Io(e.to_string()))?;
    let staging = staging_parent.join(format!(".dup-{to}-{stamp}"));
    let mut files: Vec<String> = Vec::new();
    let landed = (|| -> Result<()> {
        copy_tree(&source, &staging, "", &mut files)?;
        rewrite_manifest_name(&staging, &to)?;
        if let Some(primary) = primary {
            rewrite_frontmatter_name(&staging.join(primary), &to)?;
        }
        std::fs::rename(&staging, &landing).map_err(|e| RepoError::Io(e.to_string()))
    })();
    if landed.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    landed?;
    files.sort();
    Ok(Duplicate { name: from, to, files })
}

/// 递归拷目录；跳过点开头项与 `node_modules`；符号链接不跟（面板是编辑器，
/// 不是任意路径的读口）。`files` 收被拷的相对路径。
fn copy_tree(from: &Path, to: &Path, rel: &str, files: &mut Vec<String>) -> Result<()> {
    std::fs::create_dir_all(to).map_err(|e| RepoError::Io(e.to_string()))?;
    let mut entries: Vec<_> = std::fs::read_dir(from)
        .map_err(|e| RepoError::Io(e.to_string()))?
        .flatten()
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let kind = entry.file_type().map_err(|e| RepoError::Io(e.to_string()))?;
        let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        let src = entry.path();
        let dst = to.join(&name);
        if kind.is_dir() {
            copy_tree(&src, &dst, &child, files)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dst).map_err(|e| RepoError::Io(e.to_string()))?;
            files.push(child);
        }
    }
    Ok(())
}

/// 把 `nous.json` 的 `name` 改成新名字；其它字段（summary / category / 未知键）原样保留。
fn rewrite_manifest_name(dir: &Path, to: &str) -> Result<()> {
    let manifest = dir.join("nous.json");
    let Ok(bytes) = std::fs::read(&manifest) else {
        return Ok(());
    };
    let mut value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| RepoError::Io(format!("解析 nous.json：{e}")))?;
    value["name"] = json!(to);
    let text = serde_json::to_string_pretty(&value)
        .map(|text| text + "\n")
        .unwrap_or_else(|_| "{}\n".to_string());
    std::fs::write(&manifest, text).map_err(|e| RepoError::Io(e.to_string()))
}

/// 把主文件 frontmatter 里已有的 `name:` 改成新名字（没有 `name:` 行就不动 ——
/// 技能扫描时 `name` 缺席会回退到目录名，而目录名已经是新名字）。
fn rewrite_frontmatter_name(file: &Path, to: &str) -> Result<()> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Ok(());
    };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    if lines.first().map(|line| line.trim()) != Some("---") {
        return Ok(());
    }
    let Some(close) = lines.iter().skip(1).position(|line| line.trim() == "---") else {
        return Ok(());
    };
    let close = close + 1;
    for line in lines.iter_mut().take(close).skip(1) {
        if line.trim_start().starts_with("name:") {
            *line = format!("name: {to}");
        }
    }
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    std::fs::write(file, out).map_err(|e| RepoError::Io(e.to_string()))
}

/// 读一个文本文件：二进制 / 非 UTF-8 直接 400（面板不编辑二进制）。
pub fn read_text(repo: &Repo, path: &str) -> Result<(String, String)> {
    let read = repo.read_file(path)?;
    if read.content.contains(&0) {
        return Err(RepoError::BadRequest(format!("{path} 是二进制，这一页不编辑它")));
    }
    let text = String::from_utf8(read.content)
        .map_err(|_| RepoError::BadRequest(format!("{path} 不是 UTF-8 文本")))?;
    Ok((text, read.etag))
}

/// 写一个文本文件：只落盘、不提交。`base` 不符时回 409。
pub fn write_text(repo: &Repo, path: &str, text: &str, base: Option<&str>) -> Result<String> {
    let written = repo.write_file(WriteFile {
        path,
        content: text.as_bytes(),
        base_etag: base,
    })?;
    Ok(written.etag)
}
