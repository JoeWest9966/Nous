//! Skill 插件：`SKILL.md` 的盘上真相（#71）+ 7 条 `/v1/skills*` 端点。
//!
//! 两半：
//!
//! - **解析**（[`scan`] / [`assemble_prompts`]）：只读，扫目录、解析 frontmatter、
//!   数附件、汇总类别词表。不碰 git、不 spawn 进程、不写回私库。
//! - **端点**（[`routes`]）：`GET /v1/skills` 是上面那层投影；另外五条是编辑页的
//!   管理面，盘面规矩在 `nous_repo::entries`，这里只做 HTTP 翻译。

use std::fs;
use std::path::{Path, PathBuf};

pub mod routes;

use serde_json::Value;

/// 一条加载结果。`state` 只有 `ok` / `problem`；`detail` 装失败原文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadState {
    pub state: String,
    pub detail: Option<String>,
}

/// 一个技能目录的盘上真相。字段名就是 wire 契约的形状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub description: Option<String>,
    /// **单值**（2026-12-08 合仓）：目录就是类别，父级由路径推导。
    /// `[]` = 未分类（住在 kind 根）。frontmatter 里的 `category` 不再当真相。
    pub category: Vec<String>,
    pub hidden: bool,
    /// 本票不判定：恒 `None`（不碰 git）。
    pub tracked: Option<bool>,
    /// 条目在 kind 根下的相对目录（`工程/事故/incident-postmortem` 或 `ask-matt`）。
    /// 客户端靠它开文件、也靠它画类别树；`name` 永远只是最后一段。
    pub path: String,
    pub dir: PathBuf,
    pub file: Option<PathBuf>,
    /// 目录内除 SKILL.md 外的文件数。
    pub attachments: usize,
    /// `nous.json` 的 `upstream` 脚标（`<源>/<路径>@<sha>`）。
    ///
    /// 有它才比得动差异、才认得出这条是从上游导进来的。**只读文件，不查 git。**
    /// 老技能的清单里没这个键 = `None`（自建），和「读坏了」分开报。
    pub upstream: Option<String>,
    pub load: LoadState,
}

/// 把选中的技能正文按**选中顺序**拼成 `sections.prompts` 的一段（#83）。
///
/// 这是纯函数：只读 `root/<name>/SKILL.md`，不看环境、不看时钟、不写盘。
/// 缺目录 / 读不到 / frontmatter 坏都变成 `skill: …` 诊断行，并继续拼后面的技能；
/// 一轮 Assembly 永不因为一条坏技能失败。正文去掉 frontmatter，保留原文其余字节。
pub fn assemble_prompts(root: &Path, selected: &[String]) -> String {
    let mut blocks = Vec::new();
    for name in selected {
        // 合仓后条目可能住在类别目录里（`工程/code-review`）：按盘上真实位置读。
        let Some(rel) = nous_repo::entry_rel(root, name) else {
            blocks.push(format!("skill: missing ({name})"));
            continue;
        };
        let file = root.join(&rel).join("SKILL.md");
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(_) => {
                blocks.push(format!("skill: missing ({name})"));
                continue;
            }
        };
        match parse_frontmatter(&text) {
            Ok(_) => blocks.push(strip_frontmatter(&text).trim().to_string()),
            Err(detail) => blocks.push(format!("skill: problem ({name}): {detail}")),
        }
    }
    blocks.into_iter().filter(|block| !block.is_empty()).collect::<Vec<_>>().join("\n\n")
}

/// 去掉开头的 `--- … ---` 那一段；没有 frontmatter 时原文返回（调用方已校验过）。
fn strip_frontmatter(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return text.to_string();
    }
    let remainder: Vec<&str> = lines.skip_while(|line| line.trim() != "---").collect();
    // skip_while 在收尾 `---` 那一行停住（没吃掉它），这里显式去掉。
    if remainder.first().is_some_and(|line| line.trim() == "---") {
        remainder[1..].join("\n")
    } else {
        String::new()
    }
}

/// 一次扫描的结果：条目 + 汇总类别词表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillScan {
    pub skills: Vec<SkillEntry>,
    pub categories: Vec<String>,
}

/// 扫一个私库根：条目可以住在类别目录里（`工程/事故/incident-postmortem`）。
///
/// 规则（2026-12-08 合仓）：有 `SKILL.md` 的目录 = 一条技能；没有的 = 类别目录，
/// 最多再下 [`nous_env::max_category_depth`] 层。未分类 = kind 根直下。
/// 点开头的目录（`.archive` 等）、`node_modules`、`test` 一律跳过。
pub fn scan(root: &Path) -> SkillScan {
    let mut skills = Vec::new();
    walk_skills(root, "", 0, nous_env::max_category_depth(), &mut skills);
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    let categories = collect_categories(&skills, root);
    SkillScan { skills, categories }
}

fn walk_skills(root: &Path, prefix: &str, depth: usize, max: usize, out: &mut Vec<SkillEntry>) {
    let Ok(read_dir) = fs::read_dir(if prefix.is_empty() { root.to_path_buf() } else { root.join(prefix) }) else {
        return;
    };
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
        // 条目 = 有主文件，或有一份 `nous.json`（只写了清单、忘了 SKILL.md 的那种
        // 要报 problem，不能静默当成类别目录 —— 那正是「忘了写正文」最常见的形状）。
        if path.join("SKILL.md").is_file() || path.join("nous.json").is_file() {
            out.push(scan_skill(&path, &name, &rel));
        } else if depth < max {
            walk_skills(root, &rel, depth + 1, max, out);
        }
    }
}

/// `rel` 是相对 kind 根的目录（`工程/code-review`）；类别就是它的父路径。
fn scan_skill(dir: &Path, dir_name: &str, rel: &str) -> SkillEntry {
    let file = dir.join("SKILL.md");
    let category = match rel.rsplit_once('/') {
        Some((category, _)) => vec![category.to_string()],
        None => Vec::new(),
    };
    let mut skill = SkillEntry {
        name: dir_name.to_string(),
        description: None,
        category,
        hidden: false,
        tracked: None,
        path: rel.to_string(),
        dir: dir.to_path_buf(),
        file: None,
        attachments: 0,
        upstream: read_upstream(dir),
        load: LoadState { state: "ok".into(), detail: None },
    };
    skill.attachments = count_attachments(dir, 0);

    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) => {
            skill.load = LoadState {
                state: "problem".into(),
                detail: Some(format!("{}: {}", file.display(), error)),
            };
            return skill;
        }
    };
    skill.file = Some(file);

    match parse_frontmatter(&text) {
        Ok(front) => {
            skill.name = front.name.unwrap_or_else(|| dir_name.to_string());
            skill.description = front.description;
            skill.hidden = front.hidden;
            // frontmatter 的 `category` **不再**覆盖目录：目录是唯一真相。
            // 不一致由内容仓的 lint（`tools/lint.mjs`）当场红，不在内核里悄悄改口。
        }
        Err(detail) => {
            skill.load = LoadState { state: "problem".into(), detail: Some(detail) };
        }
    }
    skill
}

struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    category: Vec<String>,
    hidden: bool,
}

/// 极简 frontmatter：`---` 包裹的 `key: value`，以及 `category: [a, b]` 行内数组。
/// 第一行不是 `---` 或没有收尾 `---` = 坏。
fn parse_frontmatter(text: &str) -> Result<Frontmatter, String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err("SKILL.md 开头没有 frontmatter（两行 --- 包起来的那一段）".into());
    }
    let mut body = String::new();
    let mut closed = false;
    for line in &mut lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        body.push_str(line);
        body.push('\n');
    }
    if !closed {
        return Err("SKILL.md 的 frontmatter 没有收尾的 ---".into());
    }

    let mut result = Frontmatter { name: None, description: None, category: Vec::new(), hidden: false };
    for line in body.lines() {
        let Some((key, raw)) = line.split_once(':') else { continue };
        let value = raw.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "name" => result.name = Some(unquote(value)),
            "description" => result.description = Some(unquote(value)),
            "disable-model-invocation" => result.hidden = value.eq_ignore_ascii_case("true"),
            "category" => result.category = parse_list(value),
            _ => {}
        }
    }
    Ok(result)
}

fn parse_list(value: &str) -> Vec<String> {
    let trimmed = value.trim().trim_start_matches('[').trim_end_matches(']');
    trimmed
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| unquote(part))
        .collect()
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\''))) {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

/// 目录内文件数：跳过点开头、`node_modules`、`test`；目录本身不算。
/// `nous.json` 里有 `upstream` 就拿出来；文件不在 / 不是 JSON / 没有这个键 = `None`。
///
/// 一条技能的清单坏掉不该让整份 `GET /v1/skills` 失败 —— 所以这里吞错误，
/// 和 `scan_skill` 对 SKILL.md 的做法一致（坏在 `load` 里报，不在这里报）。
fn read_upstream(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join("nous.json")).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    doc.get("upstream")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn count_attachments(dir: &Path, depth: usize) -> usize {
    if depth > 8 {
        return 0;
    }
    let Ok(read_dir) = fs::read_dir(dir) else { return 0 };
    let mut total = 0;
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" || name == "test" || name == "SKILL.md" {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_file() {
            total += 1;
        } else if kind.is_dir() {
            total += count_attachments(&entry.path(), depth + 1);
        }
    }
    total
}

/// `categories.json` 存在就用它的词表，不写回；否则只汇总技能身上的 category。
fn collect_categories(skills: &[SkillEntry], root: &Path) -> Vec<String> {
    let mut seen = Vec::new();
    let file = root.join("categories.json");
    if let Ok(text) = fs::read_to_string(&file) {
        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) {
            for item in items {
                if let Some(name) = item.as_str() {
                    if !seen.contains(&name.to_string()) {
                        seen.push(name.to_string());
                    }
                }
            }
        }
    }
    for skill in skills {
        for category in &skill.category {
            if !seen.contains(category) {
                seen.push(category.clone());
            }
        }
    }
    seen.sort();
    seen
}
