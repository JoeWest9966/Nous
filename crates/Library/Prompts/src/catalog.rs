//! 私库目录的只读扫描：`PROMPT.md` + `nous.json` + 根目录 `settings.json`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

/// 一条提示词模板：目录名是身份，正文与元数据分开读。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub name: String,
    pub description: Option<String>,
    pub category: Vec<String>,
    pub body: String,
}

/// 列表里的一条：目录扫描能看见的事实，`problem` 是给客户端看的诊断（空串 = 没毛病）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptEntry {
    pub name: String,
    pub description: Option<String>,
    /// **单值**（2026-12-08 合仓）：目录就是类别；`[]` = 未分类。
    pub category: Vec<String>,
    /// 绝对路径（wire 原样保留，客户端用 `rel` 开文件）。
    pub path: String,
    /// 条目在 kind 根下的相对目录（`写作/one-sentence` 或 `smart-ass`）。
    pub rel: String,
    pub problem: String,
}

/// `GET /v1/prompts` 的投影。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    pub default: Option<String>,
    pub entries: Vec<PromptEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct NousJson {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    category: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Settings {
    #[serde(default)]
    default: Option<String>,
}

/// 只读扫描一个提示词根目录。目录不存在时回空表，不建、不写。
///
/// 条目可以住在类别目录里（`写作/one-sentence`）；有 `PROMPT.md` 的目录 = 一条模板，
/// 没有的就是类别目录（最多 `library.json` 给的 `categories.maxDepth` 层）。
pub fn read_catalog(root: &Path) -> Catalog {
    let mut entries = Vec::new();
    walk_catalog(root, "", 0, nous_env::max_category_depth(), &mut entries);
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let default = std::fs::read_to_string(root.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Settings>(&text).ok())
        .and_then(|settings| settings.default);
    Catalog { default, entries }
}

fn walk_catalog(root: &Path, prefix: &str, depth: usize, max: usize, out: &mut Vec<PromptEntry>) {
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
        // 条目 = 有主文件，或有一份 `nous.json`（缺 `PROMPT.md` 要报 problem，
        // 不能静默当类别目录）。
        if path.join("PROMPT.md").is_file() || path.join("nous.json").is_file() {
            let manifest = path.join("nous.json");
            let metadata: Option<NousJson> = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok());
            let mut problems = Vec::new();
            if metadata.is_none() {
                problems.push("缺少 nous.json".to_string());
            }
            if !path.join("PROMPT.md").is_file() {
                problems.push("缺少 PROMPT.md".to_string());
            }
            let category = match rel.rsplit_once('/') {
                Some((category, _)) => vec![category.to_string()],
                None => Vec::new(),
            };
            out.push(PromptEntry {
                name,
                description: metadata.as_ref().and_then(|m| m.description.clone()),
                category,
                path: path.to_string_lossy().into_owned(),
                rel,
                problem: problems.join("；"),
            });
        } else if depth < max {
            walk_catalog(root, &rel, depth + 1, max, out);
        }
    }
}

/// 读一条模板正文（给注入用）。`None` = 磁盘上没有 PROMPT.md。
pub fn read_template(root: &Path, name: &str) -> Option<Template> {
    let rel = nous_repo::entry_rel(root, name)?;
    let dir = root.join(&rel);
    let body = std::fs::read_to_string(dir.join("PROMPT.md")).ok()?;
    let metadata: Option<NousJson> = std::fs::read_to_string(dir.join("nous.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    Some(Template {
        name: name.to_string(),
        description: metadata.as_ref().and_then(|m| m.description.clone()),
        category: match rel.rsplit_once('/') {
            Some((category, _)) => vec![category.to_string()],
            None => Vec::new(),
        },
        body,
    })
}

/// 列表投影：把 `default` 指向不存在模板的错误说清楚，不静默吞成 null。
pub fn catalog_value(root: &Path) -> Value {
    let catalog = read_catalog(root);
    let mut prompts = Vec::new();
    for entry in &catalog.entries {
        prompts.push(serde_json::json!({
            "name": entry.name,
            "description": entry.description,
            "category": entry.category,
            "path": entry.path,
            "rel": entry.rel,
            "problem": if entry.problem.is_empty() { Value::Null } else { Value::String(entry.problem.clone()) },
        }));
    }
    let mut categories: BTreeMap<String, ()> = BTreeMap::new();
    for entry in &catalog.entries {
        for category in &entry.category {
            categories.insert(category.clone(), ());
        }
    }
    let mut body = serde_json::json!({
        "default": catalog.default,
        "categories": categories.keys().collect::<Vec<_>>(),
        "prompts": prompts,
    });
    if let Some(default) = catalog.default.as_deref() {
        if !catalog.entries.iter().any(|entry| entry.name == default) {
            body["problem"] = serde_json::json!(format!("settings.json 的 default 指向不存在的模板：{default}"));
        }
    }
    body
}

/// 兼容旧调用点：默认私库路径由 `nous-env` 统一解析（合仓后是 `<library>/Prompt`）。
pub fn default_root() -> PathBuf {
    nous_env::PROMPTS.resolve()
}
