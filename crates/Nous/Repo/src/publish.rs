//! 发布与归档三代：git add/commit/push，按 pathspec 防搭车。

use std::path::Path;

use serde::Serialize;

use crate::error::{RepoError, Result};
use crate::git;

/// 推送结果的 wire 三态：`true`（推上去了）/ `false`（推失败）/ `null`（没有远端）。
/// 默认序列化为 `true|false|null`，不是字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Pushed {
    Yes,
    No,
    #[default]
    Unknown,
}

impl Serialize for Pushed {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Pushed::Yes => serializer.serialize_bool(true),
            Pushed::No => serializer.serialize_bool(false),
            Pushed::Unknown => serializer.serialize_none(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CommitResult {
    pub commit: String,
    pub pushed: Pushed,
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommitFile {
    pub path: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommitDetail {
    pub hash: String,
    pub message: String,
    pub files: Vec<CommitFile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryItem {
    pub hash: String,
    pub at: String,
    pub actor: String,
    pub message: String,
    /// #116：那一版提交里 `<name>/nous.json` 的 `version`。清单没这个键就整个省略
    /// （不是空串 —— 客户端据此回落短 sha，见 NousDesk `HistoryItem::label`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// #116：同上，那一版清单的 `summary`。缺省 = 「这一版没写」，不是「空摘要」。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// #116：`POST /v1/repos/extend/rollback` 的回执。
///
/// `head` 是**回滚之后** HEAD 的**全 sha** —— 回滚不提交，所以它等于回滚之前的那个值；
/// 带上它是为了让客户端不必再拉一次 `status` 就能说「HEAD 没动」。口径与
/// `GET /v1/repos/:repo/status` 的 `head` 同一个（40 位全 sha，不截短）。
/// `files_changed` 是相对仓根的路径（`<name>/index.js`），含义是
/// 「这次回滚**实际动到的**路径」，不是事后 `git status` 的快照 —— 见
/// [`rollback_extend`] 的三步做法。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackResult {
    pub name: String,
    pub hash: String,
    pub head: String,
    pub files_changed: Vec<String>,
}

/// #107：触发器工程的发布历史。一条 = 一次碰到该目录的提交；
/// `version` / `summary` 取那一版提交里的 `nous.json`（没有就空串，不跳过）。
#[derive(Debug, Clone, Serialize)]
pub struct ProjectHistoryItem {
    pub version: String,
    pub commit: String,
    pub time: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LifecycleResult {
    pub commit: String,
    pub pushed: Pushed,
}

/// 「写/删 + 提交 + 尽力推」的入参：一次只碰一条路径。
#[derive(Debug, Clone)]
pub struct WriteCommit<'a> {
    pub path: &'a str,
    /// `None` = 删除这条路径。
    pub content: Option<&'a [u8]>,
    /// Some = If-Match（内容指纹不符回 409）；None = 新建或硬写。
    pub base_etag: Option<&'a str>,
    pub message: &'a str,
    /// 幂等锚：同一个 `requestId` 只提交一次，重放回 `replay: true`。
    pub request_id: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct WriteCommitResult {
    /// 写后的内容指纹；删除时为 None。
    pub etag: Option<String>,
    /// 真的产生了提交才有；内容没变 / 重放时为 None。
    pub commit: Option<CommitResult>,
    /// 同一 `requestId` 之前已提交过：这次一个字节都没写。
    pub replay: bool,
}

/// `find_request_id` 只看最近这么多条提交（私库是内容仓，重试不会比这更旧）。
pub const REQUEST_ID_WINDOW: usize = 1000;

fn lines(out: &str) -> Vec<String> {
    out.lines().map(str::to_string).filter(|l| !l.is_empty()).collect()
}

/// 内容闸：不同私库有自己的规则。失败时绝不 commit / push。
/// 返回 `RepoError::Validation { field, problem }`，HTTP 层直接映射为 400 + `{field, problem}`。
fn validate(root: &Path, paths: &[String]) -> Result<()> {
    let repo_kind = detect_kind(root);
    for path in paths {
        let full = root.join(path);
        if !full.is_file() { continue; }
        let content = std::fs::read_to_string(&full).map_err(|e| RepoError::Io(e.to_string()))?;
        let issue: Option<(String, String)> = match repo_kind.as_str() {
            "skills" if path == "sources.json" => {
                let value = serde_json::from_str::<serde_json::Value>(&content);
                match value {
                    Err(_) => Some(("sources.json".into(), "不是合法 JSON".into())),
                    Ok(v) if !v.get("sources").is_some_and(|s| s.is_array()) => {
                        Some(("sources".into(), "缺 sources 数组".into()))
                    }
                    Ok(v) => {
                        let bad: Vec<String> = v["sources"].as_array().unwrap()
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| {
                                s.get("name").and_then(|n| n.as_str()).unwrap_or_default().is_empty()
                                    || s.get("url").and_then(|u| u.as_str()).unwrap_or_default().is_empty()
                            })
                            .map(|(i, _)| format!("sources[{i}]"))
                            .collect();
                        if bad.is_empty() { None }
                        else { Some(("sources".into(), format!("缺 name/url：{}", bad.join(", ")))) }
                    }
                }
            }
            "skills" if path.ends_with("SKILL.md") => {
                if !(content.starts_with("---\n") && content[4..].contains("\n---")) {
                    Some(("SKILL.md".into(), "缺少 frontmatter".into()))
                } else {
                    let fm = content[4..].split("\n---").next().unwrap_or("");
                    let missing: Vec<&str> = ["name", "description"].into_iter()
                        .filter(|field| !fm.lines().any(|l| l.trim_start().starts_with(&format!("{field}:"))))
                        .collect();
                    if missing.is_empty() { None }
                    else { Some(("SKILL.md".into(), format!("frontmatter 缺字段：{}", missing.join(", ")))) }
                }
            }
            "prompts" if path.ends_with(".md") => {
                if content.trim().is_empty() { Some(("body".into(), "正文为空".into())) } else { None }
            }
            "prompts" if path.ends_with("nous.json") => {
                match serde_json::from_str::<serde_json::Value>(&content) {
                    Err(_) => Some(("nous.json".into(), "不是合法 JSON".into())),
                    Ok(v) => {
                        // 提示词清单的真实形状是 `{name, summary, category}`（`Skeleton::prompt`）；
                        // 旧闸抄的是另一套字段（`description` / `prompt`），合仓后 untracked 目录
                        // 不再折叠，这条错误闸第一次真的跑起来，把每次发布都挡成 400。
                        let missing: Vec<&str> = ["name", "summary"]
                            .into_iter().filter(|k| v.get(k).is_none()).collect();
                        if missing.is_empty() { None }
                        else { Some(("nous.json".into(), format!("缺字段：{}", missing.join(", ")))) }
                    }
                }
            }
            "presets" if path.ends_with(".json") => {
                match serde_json::from_str::<serde_json::Value>(&content) {
                    Err(_) => Some(("spec".into(), "不是合法 JSON".into())),
                    Ok(v) => {
                        if v.get("v").is_none() { Some(("spec.v".into(), "缺字段".into())) }
                        else {
                            let allowed = ["v","name","summary","description","category","trigger","params","session","enabled"];
                            let bad: Vec<String> = v.as_object().unwrap().keys()
                                .filter(|k| !allowed.contains(&k.as_str())).cloned().collect();
                            if bad.is_empty() { None }
                            else { Some(("spec".into(), format!("不认识的键：{}", bad.join(", ")))) }
                        }
                    }
                }
            }
            "triggers" if path.ends_with("nous.json") => trigger_manifest_issue(&full),
            "triggers" if path.ends_with("Cargo.toml") => None,
            "triggers" if path.ends_with("src/main.rs") => None,
            "extend" if path.ends_with("nous.json") => {
                match serde_json::from_str::<serde_json::Value>(&content) {
                    Err(_) => Some(("nous.json".into(), "不是合法 JSON".into())),
                    Ok(v) => {
                        let declared = v.get("name").and_then(|n| n.as_str()).unwrap_or("");
                        let dir_name = full.parent().and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        if declared != dir_name {
                            Some(("name".into(), format!("name 必须等于目录名 {dir_name}")))
                        } else {
                            // `entry` 只有**源码入口**（`index.js` / `src/x.js`）才要求在
                            // 条目目录里存在；原生扩展的 entry 是产物二进制名（`exts-nous`），
                            // 它在数据根的 artifacts 里，不在源码目录 —— 拿它当源码文件查
                            // 会把每一条原生扩展的发布都挡成 400（合仓后 -uall 把这条旧闸
                            // 从「未跟踪目录折叠」的遮蔽里露了出来）。
                            let entry = v.get("entry").and_then(|e| e.as_str()).unwrap_or("index.js");
                            let source_entry = entry.ends_with(".js")
                                || entry.ends_with(".ts")
                                || entry.ends_with(".mjs")
                                || entry.contains('/');
                            if !source_entry || full.parent().unwrap().join(entry).is_file() {
                                None
                            } else {
                                Some(("entry".into(), format!("入口文件不存在：{entry}")))
                            }
                        }
                    }
                }
            }
            _ => None,
        };
        if let Some((field, problem)) = issue {
            return Err(RepoError::Validation { field, problem });
        }
    }
    Ok(())
}

/// 触发器清单的内容闸：字段齐全、类型合法、目录名对上、骨架三件在。
///
/// 只校验 `nous.json` 这一份声明；`Cargo.toml` / `src/main.rs` 的存在性一并查，
/// 因为「清单写好了但项目编不了」在触发器页上就是一条坏卡。
///
/// 回的是**第一句**（`field：problem`），发布闸只要一句就够。**判据本体是
/// [`manifest_issues`]** —— 编辑器的 `/validate` 与这里读同一份，不许第二套。
pub fn validate_manifest(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("nous.json")).ok()?;
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => return Some(format!("nous.json：不是合法 JSON：{error}")),
    };
    let dir_name = dir.file_name()?.to_string_lossy().into_owned();
    let issues = manifest_issues(&dir_name, &value, Some(&text));
    if let Some(first) = issues.first() {
        return Some(format!("{}：{}", first.field, first.problem));
    }
    // 骨架两件：清单本身说不了话（「清单写好了但项目编不了」在触发器页上就是一条坏卡）。
    for (path, problem) in [("Cargo.toml", "缺 Cargo.toml"), ("src/main.rs", "缺 src/main.rs")] {
        if !dir.join(path).is_file() {
            return Some(format!("{path}：{problem}"));
        }
    }
    None
}

/// 清单的一条问题：`field` 是清单里的位置（`params[1].type`），`problem` 是人话，
/// `line` 是它在那份**草稿 JSON 文本**里的行号（1 起；定位不到自己那一行就退到
/// 所属对象那一行，顶层对象是第 1 行）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManifestIssue {
    pub field: String,
    pub problem: String,
    pub line: usize,
}

/// 参数声明的封闭词表（`nous.json` 的 `params[].type`）。
///
/// **唯一来源**：发布闸（本文件）、`validate` 端点、`affected` 判据都读这一份；
/// 再加类型只改这里，别在别的 crate 里重新抄一遍六个字符串。
pub const PARAM_TYPES: [&str; 6] = ["epoch", "number", "string", "text", "boolean", "select"];

/// 一个值跟参数类型对不对得上（`epoch` 只认非负整数秒、`select` 只认字符串、其余按 JSON 类型）。
///
/// `kind` 不在 [`PARAM_TYPES`] 里时**不猜**：返回 `true`，让清单判据单独报「类型不认识」。
/// `affected`（组合传的值）与发布闸（`default`）因此共用同一套口径，不会一边说行一边说坏。
pub fn param_value_ok(kind: &str, value: &serde_json::Value) -> bool {
    match kind {
        "epoch" => value.as_i64().is_some_and(|seconds| seconds >= 0),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "select" | "string" | "text" => value.is_string(),
        _ => true,
    }
}

/// 这一类型要什么样的值（人话，给错误串拼句子用；判据本身在 [`param_value_ok`]）。
pub fn param_expectation(kind: &str) -> &'static str {
    match kind {
        "epoch" => "得是 UTC 秒（正整数）",
        "number" => "得是数字",
        "boolean" => "得是 true / false",
        _ => "得是字符串",
    }
}

/// 清单判据的**唯一来源**：一次回全部问题，不是遇到第一个就停。
///
/// `dir_name` 是「目录名」（发布时是项目目录，编辑器草稿是它准备存进去的那个目录名）；
/// `text` 是草稿原文，给了才能给出行号 —— 没有原文时一律报第 1 行，不假装知道。
///
/// 这里**不读盘、不碰 git**：毫秒级，编辑器每敲一下都能问。
pub fn manifest_issues(
    dir_name: &str,
    manifest: &serde_json::Value,
    text: Option<&str>,
) -> Vec<ManifestIssue> {
    let locator = Locator::new(text);
    let mut issues: Vec<ManifestIssue> = Vec::new();
    let Some(object) = manifest.as_object() else {
        return vec![ManifestIssue {
            field: "nous.json".into(),
            problem: "顶层必须是对象".into(),
            line: 1,
        }];
    };

    // 必填三项：缺 / 空都算。缺 name 时不再追一句「name ≠ 目录名」—— 同一件事说两遍是噪音。
    for field in ["name", "version", "summary"] {
        if object.get(field).and_then(|v| v.as_str()).is_none_or(str::is_empty) {
            issues.push(ManifestIssue {
                field: field.into(),
                problem: format!("缺字段或为空：{field}"),
                line: locator.line(&[field]),
            });
        }
    }
    if let Some(name) = object.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        if name != dir_name {
            issues.push(ManifestIssue {
                field: "name".into(),
                problem: format!("name 必须等于目录名 {dir_name}"),
                line: locator.line(&["name"]),
            });
        }
    }
    if let Some(category) = object.get("category") {
        if !category.as_array().is_some_and(|list| list.iter().all(|v| v.is_string())) {
            issues.push(ManifestIssue {
                field: "category".into(),
                problem: "必须是字符串数组".into(),
                line: locator.line(&["category"]),
            });
        }
    }
    match object.get("params") {
        None => {}
        Some(serde_json::Value::Array(params)) => {
            for (i, param) in params.iter().enumerate() {
                let at = |key: &str| locator.line(&[&format!("params[{i}]"), key]);
                let kind = param.get("type").and_then(|v| v.as_str()).unwrap_or_default();
                if param.get("name").and_then(|v| v.as_str()).is_none_or(str::is_empty) {
                    issues.push(ManifestIssue {
                        field: format!("params[{i}].name"),
                        problem: "缺字段".into(),
                        line: at("name"),
                    });
                }
                if !PARAM_TYPES.contains(&kind) {
                    issues.push(ManifestIssue {
                        field: format!("params[{i}].type"),
                        problem: format!("不认识：{kind}"),
                        line: at("type"),
                    });
                } else if let Some(problem) = default_conflict(kind, param.get("default")) {
                    issues.push(ManifestIssue {
                        field: format!("params[{i}].default"),
                        problem,
                        line: at("default"),
                    });
                }
                if kind == "select"
                    && !param.get("options").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty())
                {
                    issues.push(ManifestIssue {
                        field: format!("params[{i}].options"),
                        problem: "select 必须给非空 options".into(),
                        line: at("options"),
                    });
                }
            }
        }
        Some(_) => issues.push(ManifestIssue {
            field: "params".into(),
            problem: "必须是数组".into(),
            line: locator.line(&["params"]),
        }),
    }

    // 未知顶层键：`nous.json` 认得的就这些（`binary` / `upstream` / `copiedFrom` 各有读者）。
    // 参数写成顶层键是最常见的一种手滑，这里只报「不认识」，不猜它想干什么。
    const KNOWN: [&str; 8] = [
        "name", "version", "summary", "category", "binary", "params", "upstream", "copiedFrom",
    ];
    for key in object.keys() {
        if !KNOWN.contains(&key.as_str()) {
            issues.push(ManifestIssue {
                field: key.clone(),
                problem: "不是 nous.json 认识的键".into(),
                line: locator.line(&[key.as_str()]),
            });
        }
    }
    issues
}

/// `default` 与 `type` 打架：类型判定走 [`param_value_ok`]（与 `affected` 同一份）。
fn default_conflict(kind: &str, default: Option<&serde_json::Value>) -> Option<String> {
    let default = default?;
    // `epoch` 是 UTC 秒：非负整数（`1800000060.5` / `-1` 都不是秒）。
    if param_value_ok(kind, default) {
        return None;
    }
    let got = match default {
        serde_json::Value::String(_) => "字符串",
        serde_json::Value::Number(_) => "数字",
        serde_json::Value::Bool(_) => "布尔",
        serde_json::Value::Array(_) => "数组",
        serde_json::Value::Object(_) => "对象",
        serde_json::Value::Null => "null",
    };
    Some(format!("default 与 type 打架：{kind} 的默认值不能是{got}"))
}

/// 字段路径 → 草稿文本里的行号。
///
/// 做法是顺着草稿文本走一遍：每读到一个键，记下这个键所在的行（对象从第 1 行开始）；
/// 找不到的路径退到最近一个找到了的祖先（缺字段的 `summary` 就落在顶层对象那一行）。
/// 行号只为「标红跳到那一行」，**不参与判据** —— 文本与 `manifest` 对不上时最坏只是行号不准。
struct Locator {
    lines: std::collections::HashMap<String, usize>,
}

impl Locator {
    fn new(text: Option<&str>) -> Self {
        let mut lines = std::collections::HashMap::new();
        if let Some(text) = text {
            let mut chars = text.chars().peekable();
            walk_value(&mut chars, &mut lines, "", 1);
        }
        Self { lines }
    }

    /// `path` 是逐段的键（`params[3]` / `type`）。找不到自己就退到最近一个找得到的祖先，
    /// 一个都没有就报第 1 行（顶层对象就在那儿）。
    fn line(&self, path: &[&str]) -> usize {
        for take in (1..=path.len()).rev() {
            if let Some(line) = self.lines.get(&path[..take].join(".")) {
                return *line;
            }
        }
        1
    }
}

/// 跳空白并推进行号：换行是行号的唯一来源，任何一处跳过空白都得记账。
fn skip_ws(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, line: &mut usize) {
    while let Some(c) = chars.peek() {
        if c.is_whitespace() {
            if *c == '\n' {
                *line += 1;
            }
            chars.next();
        } else {
            break;
        }
    }
}

/// 走一段 JSON 文本，把每个键 / 数组元素的起始行记进 `lines`。
///
/// 返回值是走完这段之后「当前行号」：调用方拿它继续往下走（单遍扫描，不做二次解析）。
fn walk_value(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    lines: &mut std::collections::HashMap<String, usize>,
    prefix: &str,
    mut line: usize,
) -> usize {
    skip_ws(chars, &mut line);
    match chars.peek().copied() {
        Some('{') => {
            chars.next();
            let mut first = true;
            loop {
                skip_ws(chars, &mut line);
                match chars.peek().copied() {
                    Some('}') => {
                        chars.next();
                        return line;
                    }
                    Some(',') if !first => {
                        chars.next();
                        continue;
                    }
                    Some('"') => {}
                    _ => return line,
                }
                first = false;
                let key_line = line;
                let key = match read_string(chars, &mut line) {
                    Some(key) => key,
                    None => return line,
                };
                skip_ws(chars, &mut line);
                if chars.peek() == Some(&':') {
                    chars.next();
                }
                let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
                lines.insert(path.clone(), key_line);
                line = walk_value(chars, lines, &path, line);
            }
        }
        Some('[') => {
            chars.next();
            let mut index = 0usize;
            let mut first = true;
            loop {
                skip_ws(chars, &mut line);
                match chars.peek().copied() {
                    Some(']') => {
                        chars.next();
                        return line;
                    }
                    Some(',') if !first => {
                        chars.next();
                        continue;
                    }
                    None => return line,
                    _ => {}
                }
                first = false;
                let path = format!("{prefix}[{index}]");
                lines.insert(path.clone(), line);
                line = walk_value(chars, lines, &path, line);
                index += 1;
            }
        }
        Some('"') => {
            read_string(chars, &mut line);
            line
        }
        Some(_) => {
            // 数字 / true / false / null：吃到分隔符为止。
            while let Some(c) = chars.peek().copied() {
                if c == ',' || c == '}' || c == ']' || c.is_whitespace() {
                    break;
                }
                chars.next();
            }
            line
        }
        None => line,
    }
}

/// 读一个字符串字面量（含转义），返回解码后的值；换行会推进 `line`。
fn read_string(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    line: &mut usize,
) -> Option<String> {
    if chars.peek() != Some(&'"') {
        return None;
    }
    chars.next();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('b') => out.push('\u{8}'),
                Some('f') => out.push('\u{c}'),
                Some('u') => {
                    let mut code = String::new();
                    for _ in 0..4 {
                        code.push(chars.next()?);
                    }
                    if let Some(ch) = u32::from_str_radix(&code, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(other),
                None => return None,
            },
            '\n' => {
                *line += 1;
                out.push(c);
            }
            other => out.push(other),
        }
    }
    None
}

/// 发布闸里那一条（`commit` 的 `triggers` 分支）：读盘取**第一句**，形状与以前一致。
fn trigger_manifest_issue(full: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(full).ok()?;
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => return Some(("nous.json".into(), format!("不是合法 JSON：{error}"))),
    };
    let dir = full.parent()?.file_name()?.to_string_lossy().into_owned();
    manifest_issues(&dir, &value, Some(&text))
        .into_iter()
        .next()
        .map(|issue| (issue.field, issue.problem))
}

/// 这条内容仓根是哪一种内容：内容闸（`validate`）按它挑规矩。
///
/// 2026-12-08 合仓后目录名是 `Skill` / `Prompt` / `Extension`（单数、含大写），
/// 老形状（`Nous-skills` 这类）还得认一段时间 —— 先精确匹配新目录，再退回包含匹配。
fn detect_kind(root: &Path) -> String {
    let name = root.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let exact = match name.as_str() {
        "skill" => Some("skills"),
        "prompt" => Some("prompts"),
        "extension" => Some("extend"),
        _ => None,
    };
    if let Some(kind) = exact {
        return kind.to_string();
    }
    for kind in ["presets", "skills", "prompts", "extend", "trigger"] {
        if name.contains(kind) { return kind.to_string(); }
    }
    String::new()
}

/// 这条路径在**工作区**里存在吗（含坏掉的符号链接）。
///
/// 只用来分「要不要进 `git add`」：删除的路径工作区里没有，add 它会 fatal。
fn in_worktree(root: &Path, path: &str) -> bool {
    root.join(path).symlink_metadata().is_ok()
}

/// 这些路径里，盘上（工作区 + index）还有变化的那些 —— 按**调用方给的顺序**保留。
///
/// 一条 `git status --porcelain -- <paths>` 同时覆盖未跟踪 / 改动 / 删除，而历史提交里
/// 的旧路径（`unpushed` 单元的 `paths[]`）不会出现在输出里 —— 这正是要剔除的那一类。
fn changed_paths(root: &Path, paths: &[&str]) -> Result<Vec<String>> {
    let mut args = vec!["status", "--porcelain", "--untracked-files=all", "--"];
    args.extend(paths.iter().copied());
    let porcelain = git::git_ok(root, &args)?;
    let hits: Vec<String> = porcelain
        .lines()
        .filter_map(git::porcelain_entry)
        // `status` 的路径是仓库根相对的（`Skill/工程/x`），回给调用方的要仓根相对。
        .map(|(_, path)| git::strip_prefix(root, path))
        .collect();
    // 调用方给的可能是**文件**（`类别/条目/SKILL.md`）也可能是**目录**（`类别/条目`）：
    // 目录在 porcelain 里只会以它下面的文件出现，所以前缀也算命中。
    Ok(paths
        .iter()
        .filter(|path| {
            hits.iter().any(|hit| {
                hit == *path || hit.strip_prefix(**path).is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .map(|path| path.to_string())
        .collect())
}

pub fn commit(
    root: &Path,
    paths: &[String],
    message: &str,
    request_id: Option<&str>,
    auth: Option<&crate::git_auth::GitAuth>,
) -> Result<CommitResult> {
    if paths.is_empty() { return Err(RepoError::BadRequest("paths 不能为空".into())); }
    validate(root, paths)?;

    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    // `git add` 只负责一件事：让**未跟踪**的路径进 index —— `git commit -- <pathspec>`
    // 对 index 里没有的路径会直接 fatal（`pathspec ... did not match any file`）。
    // 已经 tracked 的路径（修改 / 已暂存删除）不需要 add，而**多 add 会坏事**：
    // 对「已暂存删除」的路径再 `git add --` 是 fatal（工作区里已经没有这个文件），
    // 整条命令失败 → 一次发布 500。2026-12-10 真机踩的就是这个：
    // 类别改名留下「旧目录删除已 stage + 新目录 untracked」，两条 unit 分属不同顶层名，
    // Desk 只勾其中一条，提交时把那条已暂存删除的路径又塞进 `git add`。
    //
    // 判据只用文件系统：**路径在工作区里存在才 add**。删除（工作区没有）交给下面
    // `commit -- pathspec`（它认 tracked 路径），改名两半（新 add、旧 commit）一提交就对。
    // 不查 `ls-files`：已暂存删除后它对同一条路径返回空，会把删除误判成未跟踪再 add 一次。
    // （`symlink_metadata` 而不是 `exists`：坏掉的符号链接也是 index 里能 add 的东西。）
    let present: Vec<&str> = paths
        .iter()
        .filter(|path| in_worktree(root, path))
        .map(String::as_str)
        .collect();
    if !present.is_empty() {
        let mut add_args = vec!["add", "--"];
        add_args.extend(present.iter().copied());
        git::git_ok(root, &add_args)?;
    }

    // 只把**真的还有变化**的路径交给 commit。
    //
    // `pending` 里 `unpushed` 单元的 `paths[]` 是历史提交里的路径，工作区与 index 里
    // 早就没有它们了（改名 / 删过）。把它们塞进 `git commit -- <pathspec>` 就是
    // `fatal: pathspec ... did not match any file(s) known to git` → 发布 500
    // （2026-12-10 真机第二次踩：抽屉里勾了「新目录 4 项」，其中两项是 unpushed）。
    //
    // 判据用一次 `status --porcelain`：它在同一条路径上同时说清 `??`（未跟踪）、
    // `M`（改动）、`D`（删除）、以及**什么都没有**（历史里的旧路径）。比按
    // `state` 猜更硬 —— 状态位是内核给的，但真正能不能提交由盘上说话。
    let changed = changed_paths(root, &path_refs)?;
    if changed.is_empty() {
        return Err(RepoError::BadRequest(
            "这些路径都没有可提交的改动（只有「已提交没推」的内容请直接推送）".into(),
        ));
    }

    let subject = match request_id {
        Some(id) if !id.is_empty() => format!("{message}\n\nRequest-Id: {id}"),
        _ => message.to_string(),
    };
    let mut commit_args = vec!["commit", "-m", &subject, "--"];
    commit_args.extend(changed.iter().map(String::as_str));
    git::git_ok(root, &commit_args)?;

    let hash = git::git_ok(root, &["rev-parse", "HEAD"])?;
    let hash = hash.trim().to_string();
    let pushed = git::git_push(root, auth)?;
    let refs = lines(&git::git_ok(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])?);
    Ok(CommitResult { commit: hash, pushed, refs })
}

pub fn commit_detail(root: &Path, hash: &str) -> Result<CommitDetail> {
    let files = commit_files(root, hash)?;
    let message = git::git_ok(root, &["show", "-s", "--pretty=format:%s", hash])
        .unwrap_or_default().trim().to_string();
    Ok(CommitDetail { hash: hash.to_string(), message, files })
}

pub fn commit_files(root: &Path, hash: &str) -> Result<Vec<CommitFile>> {
    // 这条（`pending/commit` / `history/diff` 的 `hash` 参数）wire 没规定大小写，
    // 保持原样：只收紧 #116 回滚那一条（wire 写的是 `[0-9a-f]+`）。
    if !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(RepoError::BadRequest("hash 非法".into()));
    }
    let names = git::git_ok(root, &["show", "--pretty=format:", "--name-only", hash])?;
    let mut files = Vec::new();
    for path in lines(&names) {
        // `show --name-only` 是仓库根相对的：去掉 kind 前缀，回执才是仓根相对。
        let path = git::strip_prefix(root, &path);
        // 回执里的 `path` 是仓根相对；`rev:path` 必须用仓库根相对。
        let git_path = git::repo_path(root, &path);
        let parent = format!("{hash}^:{git_path}");
        let blob = format!("{hash}:{git_path}");
        let before = git::git_ok(root, &[&parent]).unwrap_or_default();
        let after = git::git_ok(root, &["cat-file", "-p", &blob]).unwrap_or_default();
        files.push(CommitFile { path, before, after });
    }
    Ok(files)
}

/// 私库 git 历史（一条 = 一次碰到该目录的提交），新在前。
///
/// #116：每条还带那一版提交里的 `version` / `summary`（读 `git show <hash>:<name>/nous.json`），
/// 清单里没这两个键就整个省略。与 [`project_history`] 同一个读法 —— 历史是「发生过什么」，
/// 不是「盘上现在写着什么」，所以读的是**提交里**的清单，不是工作树。
pub fn history(root: &Path, name: &str, limit: usize) -> Result<Vec<HistoryItem>> {
    let name = name.trim().trim_matches('/');
    if name.is_empty() || name.contains("..") || name.starts_with('/') {
        return Err(RepoError::BadRequest("name 非法".into()));
    }
    // 合仓后历史按条目的真实目录走（`<类别>/<name>`）。
    let rel = crate::entries::entry_rel(root, name)
        .ok_or_else(|| RepoError::NotFound(format!("仓库里没有这个条目：{name}")))?;
    let format = "%H%x1f%aI%x1f%an%x1f%s";
    let out = git::git_ok(root, &["log", &format!("-{limit}"), &format!("--pretty=format:{format}"), "--", &rel])?;
    Ok(out.lines().filter_map(|line| {
        let parts: Vec<&str> = line.split('\x1f').collect();
        if parts.len() != 4 { return None; }
        let manifest = manifest_at(root, parts[0], &rel);
        Some(HistoryItem {
            hash: parts[0].into(),
            at: parts[1].into(),
            actor: parts[2].into(),
            message: parts[3].into(),
            version: manifest_field(&manifest, "version"),
            summary: manifest_field(&manifest, "summary"),
        })
    }).collect())
}

/// 某个提交里的 `<rel>/nous.json`（`rel` 是仓内相对目录；读不到 / 不是 JSON /
/// 已删除 → `None`）。触发器的调用方直接传条目目录名。
fn manifest_at(root: &Path, hash: &str, rel: &str) -> Option<serde_json::Value> {
    git::git(root, &["show", &format!("{hash}:{}", git::repo_path(root, &format!("{rel}/nous.json")))])
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
}

/// 清单里的一个字符串键；**键不存在才省略**（空串原样带）。
///
/// 口径是 wire 那句「清单里有这两个键才出现，缺省整键省略」——
/// 「有键、值是空串」与「没写这个键」是两件事：前者是作者明确留空，
/// 后者是这一版根本没这项。把空串也当成缺省会替作者改口。
///
/// **不**顺手把 `#107` 的 [`project_history`] 改成同一口径：那边回的是
/// `ProjectHistoryItem` 的非可选字符串字段（`version: String`），空串就是它的
/// 「没写」，改这里会连带改掉那边的形状。
fn manifest_field(manifest: &Option<serde_json::Value>, key: &str) -> Option<String> {
    manifest
        .as_ref()
        .and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// wire 的 `hash` 口径：`[0-9a-f]+`。**大写不认** —— `is_ascii_hexdigit()` 会放行
/// `ABC`，而契约写的是小写十六进制，多认一个形状就是多一处会漂的口径。
fn is_lower_hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// #116：把一条扩展落回某个提交 —— **checkout 到工作区就停**。
///
/// 与 `/v1/presets/:section/:name/rollback`、`/v1/trigger-projects/rollback` 相反：
/// 那两个是 checkout + 同段发布，这里刻意不 commit / 不 push / 不动 HEAD。
/// 理由与「保存 ≠ 发布」同一条：发布搞砸时「自动生效」正是危险的那一半。
/// 所以也没有 `requestId` —— 同一 hash checkout 两次结果相同，天然幂等。
///
/// `name` 走 [`crate::check_name`]（目录名口径），pathspec 只到 `<name>/`：目标提交
/// 属于别的目录时也不会把别处带坏。
///
/// **三步，`filesChanged` 是「这次回滚实际动到的路径」**：
///
/// 1. 动手之前先算「工作树 vs 目标提交」的差异（`diff --name-only <hash> -- <name>/`）——
///    这一步才看得见**回滚前就脏、并且被 checkout 覆盖掉**的文件（事后 `status` 里它们
///    已经跟目标提交一致，看不见了 = 回执漏报）。
/// 2. checkout 之后把「HEAD 有、目标提交里没有」的**已跟踪**文件从盘上删掉：
///    `git checkout <hash> -- <name>/` 只写目标提交里有的路径，不会删 HEAD 里多出来的
///    那些 —— 不删就**不是**旧快照（盘上多出目标版根本没有的文件）。集合差走两次
///    `ls-tree`（`target \ HEAD`），不走 `git diff`：后者把「两边都有但内容不同」也算进来，
///    而那些路径刚被 checkout 写成旧版，按 diff 删就把回滚做成了删除。
/// 3. `filesChanged` = 第 1 步的集合 ∪ 第 2 步删掉的路径。
///
/// **绝不碰未跟踪文件**：那是用户的草稿，确认层已经点名它们了（`views::pending` 的
/// `untracked`）。第 1 步与第 2 步的路径全部来自 git 的**已跟踪**面（diff / `ls-tree`），
/// 不扫目录，也就不可能误删草稿。
pub fn rollback_extend(root: &Path, name: &str, hash: &str) -> Result<RollbackResult> {
    let name = crate::check_name(name)?;
    // 合仓后条目在类别目录里：pathspec 与 `git checkout` 都按真实相对路径走。
    let rel = crate::entries::entry_rel(root, &name)
        .ok_or_else(|| RepoError::NotFound("该版本不存在".into()))?;
    let hash = hash.trim();
    // 与 `commit_files` 同一层校验：只认小写 hex（wire 的 `[0-9a-f]+`）。`HEAD` / 版本号 /
    // 带 `..` 的一律 400，不交给 git 去猜（`git checkout` 认得的东西比「一条提交」多得多）。
    if !is_lower_hex(hash) {
        return Err(RepoError::BadRequest(format!("hash 非法：{hash}")));
    }
    if !commit_exists(root, hash) || !path_in_commit(root, hash, &rel) {
        // 文案逐字是 wire 的那句，不带 hash：客户端原样显示，不拼第二句。
        return Err(RepoError::NotFound("该版本不存在".into()));
    }

    let prefix = format!("{rel}/");
    // 第 1 步：checkout **之前**的工作树 vs 目标提交（含回滚前就脏、且会被覆盖的那些）。
    let diff_before = git::git_ok(root, &["diff", "--name-only", "--relative", hash, "--", &prefix])?;
    let mut files_changed: Vec<String> = diff_before
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();

    git::checkout_path(root, hash, &rel)?;

    // 第 2 步：HEAD 里多出来的已跟踪文件（目标提交里没有）从盘上删掉 —— 否则盘上不是旧快照。
    // 两边都走 `ls-tree`（已跟踪面），取**集合差**：`git diff` 会把「两边都有但内容不同」也算进来，
    // 那些已经被 checkout 写成旧版，删掉就把回滚做成了删除。
    let tracked_at = |rev: &str| -> Result<std::collections::BTreeSet<String>> {
        let out = git::git_ok(root, &["ls-tree", "-r", "--name-only", rev, "--", &prefix])?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| git::strip_prefix(root, line))
            .collect())
    };
    let in_target = tracked_at(hash)?;
    let in_head = tracked_at("HEAD")?;
    for path in in_head.difference(&in_target) {
        let full = root.join(path);
        if !full.is_file() {
            continue;
        }
        std::fs::remove_file(&full).map_err(|error| RepoError::Io(format!("删除 {path}：{error}")))?;
        files_changed.push(path.clone());
    }
    files_changed.sort();
    files_changed.dedup();

    // 回执的 `head` 与 `GET /v1/repos/:repo/status` 同口径：全 sha，不截短。
    let head = git::git_ok(root, &["rev-parse", "HEAD"])?.trim().to_string();
    Ok(RollbackResult { name, hash: hash.to_string(), head, files_changed })
}

/// 这个 hash 指的是一条真提交（`git cat-file -e` 认得标签 / 树，所以多问一句 `^{commit}`）。
fn commit_exists(root: &Path, hash: &str) -> bool {
    git::git_ok(root, &["rev-parse", "--verify", "--quiet", &format!("{hash}^{{commit}}")])
        .is_ok()
}

/// 这条提交的树里有没有 `<name>/`（没有 = 「该扩展的那一版」不存在，不是空目录）。
fn path_in_commit(root: &Path, hash: &str, name: &str) -> bool {
    git::git(root, &["cat-file", "-e", &format!("{hash}:{}", git::repo_path(root, name))])
        .is_ok_and(|output| output.status.success())
}

/// #107：触发器工程面的发布历史 = 碰到该目录的每个提交，配上那一版的 `nous.json`。
///
/// 不另建 journal：`version` / `summary` 就是提交里那份清单，`time` 是提交时间。
/// 一个提交只改了 `.rs`、没换版本时照旧出现（两行同 version）—— 历史是「发生过什么」，
/// 不是「版本号变过几次」。
pub fn project_history(root: &Path, name: &str) -> Result<Vec<ProjectHistoryItem>> {
    let name = name.trim().trim_matches('/');
    if name.is_empty() || name.contains("..") || name.starts_with('/') {
        return Err(RepoError::BadRequest("name 非法".into()));
    }
    let format = "%H%x1f%aI";
    let out = match git::git_ok(root, &["log", &format!("--pretty=format:{format}"), "--", name]) {
        Ok(out) => out,
        // 空仓没有 HEAD：那是「还没有历史」，不是查询失败。
        Err(_) if !has_commits(root)? => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut items = Vec::new();
    for line in out.lines() {
        let Some((hash, time)) = line.split_once('\u{1f}') else { continue };
        let manifest = manifest_at(root, hash, name);
        items.push(ProjectHistoryItem {
            version: manifest_field(&manifest, "version").unwrap_or_default(),
            commit: hash.to_string(),
            time: time.to_string(),
            summary: manifest_field(&manifest, "summary").unwrap_or_default(),
        });
    }
    Ok(items)
}

fn commit_and_push(
    root: &Path,
    pathspecs: &[&str],
    message: &str,
    request_id: Option<&str>,
    auth: Option<&crate::git_auth::GitAuth>,
) -> Result<LifecycleResult> {
    // git mv / rm 已把变更放进 index；commit 仍按 pathspec 约束，避免无关 staged 文件搭车。
    // 注意：pathspec 里只能放「index 里有记录」的路径，否则 git 直接报未匹配。
    let subject = match request_id {
        Some(id) if !id.is_empty() => format!("{message}\n\nRequest-Id: {id}"),
        _ => message.to_string(),
    };
    let mut args = vec!["commit", "-m", &subject, "--"];
    args.extend_from_slice(pathspecs);
    git::git_ok(root, &args)?;
    let hash = git::git_ok(root, &["rev-parse", "HEAD"])?.trim().to_string();
    Ok(LifecycleResult { commit: hash, pushed: git::git_push(root, auth)? })
}

/// index 里有没有这个路径（未发布过的新单元 = 没有）。
fn is_tracked(root: &Path, path: &str) -> Result<bool> {
    Ok(!git::git_ok(root, &["ls-files", "--", path])?.trim().is_empty())
}

pub fn archive(
    root: &Path,
    name: &str,
    request_id: Option<&str>,
    auth: Option<&crate::git_auth::GitAuth>,
) -> Result<LifecycleResult> {
    // 合仓后条目住在类别目录里：先定位它真实住在哪儿（`<类别>/<name>`）。
    let rel = crate::entries::entry_rel(root, name)
        .ok_or_else(|| RepoError::NotFound(format!("要归档的单元不存在：{name}")))?;
    let safe = root.join(&rel);
    if !safe.is_dir() || safe == root {
        return Err(RepoError::NotFound(format!("要归档的单元不存在：{name}")));
    }
    let archive_root = root.join(".archive");
    std::fs::create_dir_all(&archive_root).map_err(|e| RepoError::Io(e.to_string()))?;
    let target = archive_root.join(name);
    if target.exists() { return Err(RepoError::Conflict { message: format!("已归档过：{name}"), current: None, etag: None }); }
    let category = match rel.rsplit_once('/') {
        Some((category, _)) => category.to_string(),
        None => String::new(),
    };
    // 先记下来源类别（恢复时按它搬回去）；`nous.json` 是内容，跟着目录一起进提交。
    write_archive_origin(&safe, &category)?;
    let message = format!("archive: {name}");
    if is_tracked(root, &rel)? {
        // 已跟踪：mv 会同时 stage「删除旧路径 + 新增 .archive 路径」，两条都在 index 里。
        git::git_ok(root, &["mv", &rel, &format!(".archive/{name}")])?;
        commit_and_push(root, &[&rel, &format!(".archive/{name}")], &message, request_id, auth)
    } else {
        // 建完没发布的项目在 index 里一条记录都没有：`git mv` 报「源目录为空」，
        // 而且 pathspec 放 `rel` 也会报未匹配 —— 直接改名 + 只提交新路径。
        std::fs::rename(&safe, &target).map_err(|e| RepoError::Io(format!("改名失败：{e}")))?;
        git::git_ok(root, &["add", "-A", "--", &format!(".archive/{name}")])?;
        commit_and_push(root, &[&format!(".archive/{name}")], &message, request_id, auth)
    }
}

/// 归档前把「原来住在哪个类别」写进条的 `nous.json`（未分类写空串）。
///
/// 没有这一行，恢复只能落回 kind 根 —— 类别是目录，盘上就只有这一处能记住它。
fn write_archive_origin(dir: &Path, category: &str) -> Result<()> {
    let manifest = dir.join("nous.json");
    let Ok(bytes) = std::fs::read(&manifest) else {
        // 没有清单的条目（罕见）：仍然按「未分类」归档，恢复时落 kind 根。
        return Ok(());
    };
    let mut value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| RepoError::Io(format!("解析 nous.json：{e}")))?;
    value["archiveOrigin"] = serde_json::json!(category);
    let text = serde_json::to_string_pretty(&value)
        .map(|text| text + "\n")
        .unwrap_or_else(|_| "{}\n".to_string());
    std::fs::write(&manifest, text).map_err(|e| RepoError::Io(e.to_string()))
}

/// 读归档物记住的来源类别；没有这个键 = 老归档，落回 kind 根。
fn read_archive_origin(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("nous.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("archiveOrigin")?.as_str().map(|origin| origin.trim().to_string())
}

/// 恢复时清掉 `archiveOrigin`：它只在归档区里有意义。
fn clear_archive_origin(dir: &Path) -> Result<()> {
    let manifest = dir.join("nous.json");
    let Ok(bytes) = std::fs::read(&manifest) else { return Ok(()) };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return Ok(()) };
    let Some(object) = value.as_object_mut() else { return Ok(()) };
    object.remove("archiveOrigin");
    let text = serde_json::to_string_pretty(&value)
        .map(|text| text + "\n")
        .unwrap_or_else(|_| "{}\n".to_string());
    std::fs::write(&manifest, text).map_err(|e| RepoError::Io(e.to_string()))
}

pub fn restore(
    root: &Path,
    name: &str,
    request_id: Option<&str>,
    auth: Option<&crate::git_auth::GitAuth>,
) -> Result<LifecycleResult> {
    let archived = format!(".archive/{name}");
    if !root.join(&archived).is_dir() {
        return Err(RepoError::NotFound(format!("没有归档单元：{name}")));
    }
    // 回原来的类别目录（`archiveOrigin`）；老归档没有这一行 → 落 kind 根。
    let origin = read_archive_origin(&root.join(&archived)).unwrap_or_default();
    let target = if origin.is_empty() { name.to_string() } else { format!("{origin}/{name}") };
    if root.join(&target).exists() {
        return Err(RepoError::Conflict { message: format!("目标已存在：{target}"), current: None, etag: None });
    }
    let message = format!("restore: {name}");
    if is_tracked(root, &archived)? {
        git::git_ok(root, &["mv", &archived, &target])?;
        clear_archive_origin(&root.join(&target))?;
        commit_and_push(root, &[&target, &archived], &message, request_id, auth)
    } else {
        if let Some(parent) = root.join(&target).parent() {
            std::fs::create_dir_all(parent).map_err(|e| RepoError::Io(e.to_string()))?;
        }
        std::fs::rename(root.join(&archived), root.join(&target))
            .map_err(|e| RepoError::Io(format!("改名失败：{e}")))?;
        clear_archive_origin(&root.join(&target))?;
        git::git_ok(root, &["add", "-A", "--", &target])?;
        commit_and_push(root, &[&target], &message, request_id, auth)
    }
}

pub fn purge(
    root: &Path,
    name: &str,
    request_id: Option<&str>,
    auth: Option<&crate::git_auth::GitAuth>,
) -> Result<LifecycleResult> {
    let archived = format!(".archive/{name}");
    if !root.join(&archived).is_dir() {
        return Err(RepoError::NotFound(format!("没有归档单元：{name}")));
    }
    let message = format!("purge: {name}");
    if is_tracked(root, &archived)? {
        git::git_ok(root, &["rm", "-r", "-q", "--", &archived])?;
        commit_and_push(root, &[&archived], &message, request_id, auth)
    } else {
        // 归档时没进过 index 的目录：盘上删掉就行，没有提交可做。
        std::fs::remove_dir_all(root.join(&archived)).map_err(|e| RepoError::Io(format!("删除失败：{e}")))?;
        let hash = git::git_ok(root, &["rev-parse", "HEAD"])?.trim().to_string();
        Ok(LifecycleResult { commit: hash, pushed: git::git_push(root, auth)? })
    }
}

/// 最近 [`REQUEST_ID_WINDOW`] 条提交里找 `Request-Id: <id>` trailer，命中给那条提交的 hash。
///
/// 幂等回执只认这一处：`commit` 写 trailer，`write_and_commit` 重放前查它。
pub fn find_request_id(root: &Path, request_id: &str) -> Result<Option<String>> {
    if request_id.is_empty() {
        return Ok(None);
    }
    let window = REQUEST_ID_WINDOW.to_string();
    // `%B` 是多行正文：用 0x1e 作记录分隔、0x1f 作字段分隔，不能靠换行切。
    //
    // **空仓也是合法状态**：`git log` 在「还没有任何提交」时退出码 128
    // （`your current branch 'master' does not have any commits yet`）。
    // 那不是「回执查不到」，是「根本没有历史」—— 按 `None` 处理，让第一次写能成功。
    // 踩过：用空私库验元素库的新建，PUT 直接回「git log 失败」（Desk 只看到一句红字）。
    let out = match git::git_ok(root, &["log", "--format=%H%x1f%B%x1e", "-n", &window]) {
        Ok(out) => out,
        Err(_) if !has_commits(root)? => return Ok(None),
        Err(e) => return Err(e),
    };
    let trailer = format!("Request-Id: {request_id}");
    for record in out.split('\u{1e}') {
        let Some((hash, body)) = record.split_once('\u{1f}') else { continue };
        let hash = hash.trim();
        if hash.is_empty() {
            continue;
        }
        if body.lines().any(|line| line.trim() == trailer) {
            return Ok(Some(hash.to_string()));
        }
    }
    Ok(None)
}

/// 这个仓有没有提交（空仓的 `git log` 会失败，那是状态不是错误）。
fn has_commits(root: &Path) -> Result<bool> {
    match git::git_ok(root, &["rev-parse", "--verify", "-q", "HEAD"]) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

/// 写 / 删一条路径，再提交它（写一次提交一次）；同一个 `requestId` 只做一次。
pub fn write_and_commit(
    root: &Path,
    input: WriteCommit<'_>,
    auth: Option<&crate::git_auth::GitAuth>,
) -> Result<WriteCommitResult> {
    // 幂等：这条 requestId 已经提交过 = 上次的写入就是结果，重放一个字节都不碰。
    if let Some(request_id) = input.request_id.filter(|id| !id.is_empty()) {
        if find_request_id(root, request_id)?.is_some() {
            return Ok(WriteCommitResult { etag: None, commit: None, replay: true });
        }
    }

    let path = input.path.to_string();
    // 动手之前先记下原来那份：提交失败时要用它把盘上和索引还原。
    // （提交会失败：pre-commit 钩子、磁盘满、身份没配 —— 都不是「半成功」的理由。）
    let previous = crate::files::read(root, input.path).ok().map(|read| read.content);
    let (etag, changed) = match input.content {
        Some(content) => {
            // 内容与盘上逐字节相同 = 没有改动，不制造空提交（回执里 commit 为 null）。
            let unchanged = crate::files::read(root, input.path)
                .is_ok_and(|old| old.content == content);
            let written = crate::files::write(root, crate::files::WriteFile {
                path: input.path,
                content,
                base_etag: input.base_etag,
            })?;
            (Some(written.etag), !unchanged)
        }
        None => {
            crate::files::remove(root, input.path, input.base_etag)?;
            (None, true)
        }
    };

    if !changed {
        return Ok(WriteCommitResult { etag, commit: None, replay: false });
    }
    // 工作区里其实没变化（未跟踪被 ignore / 与 HEAD 一致）时 `git commit` 会失败；
    // 先问一句 status，别把「没有实际改动」报成 500。
    let dirty = git::git_ok(root, &["status", "--porcelain", "--", &path])?;
    if dirty.trim().is_empty() {
        return Ok(WriteCommitResult { etag, commit: None, replay: false });
    }

    let commit = match commit(root, std::slice::from_ref(&path), input.message, input.request_id, auth) {
        Ok(commit) => commit,
        Err(error) => {
            // **提交失败 = 这次什么也没发生**：把内容和索引都还原回去，再把错误交出去。
            // 不还原的话，调用方收到的是错误、盘上却已经是新的那份 —— 锁最怕这个：
            // 盘上写着 `locked: true`，`git log` 里找不到谁锁的，`push` 也永远带不上去。
            restore_after_failed_commit(root, &path, previous.as_deref());
            return Err(error);
        }
    };
    Ok(WriteCommitResult { etag, commit: Some(commit), replay: false })
}

/// 提交失败之后把一条路径还原成「动手之前」的样子：索引退回，内容写回 / 删掉。
///
/// 尽力而为：**它自己的失败不盖住原来那个错误** —— 用户要看的是「为什么没提交成功」。
fn restore_after_failed_commit(root: &Path, path: &str, previous: Option<&[u8]>) {
    // 先把索引退回（`git add` 过的那一份），否则下次提交会捎上这次的半成品。
    let _ = git::git_ok(root, &["reset", "-q", "--", path]);
    let full = root.join(path);
    match previous {
        Some(bytes) => {
            if let Some(parent) = full.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&full, bytes);
        }
        None => {
            let _ = std::fs::remove_file(&full);
        }
    }
}
