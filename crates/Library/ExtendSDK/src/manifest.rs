//! `nous.json`：能力声明，不是分发清单。
//!
//! 清单里**只有**这些字段（spec ch1.1）：`name` / `version` / `protocol` / `file` /
//! `entry` / `sections`（有序，每项带 `tag`）/ `handles`（句柄**名**）/ `wraps`（声明式
//! wrap，#149 C6：aspect 枚举，不是任意代码）/ `summary` / `category`。没有超时、没有并发、
//! 没有内核版本（`E7`），没有本机路径（EX-01）。

use serde::{Deserialize, Serialize};

/// 九个 hook 的合法声明名（spec §7.2 Hooks 表；单一来源，宿主与 SDK 共用这一份）。
///
/// **进程外模型下清单是路由依据**：扩展只被问自己声明的 hook；未声明的一律不路由
/// （不静默忽略 —— 声明缺失 / 实现缺失都走诊断）。
pub const HOOK_NAMES: [&str; 9] = [
    "beforeTool",
    "afterTool",
    "beforeRequest",
    "beforeProviderRequest",
    "afterResponse",
    "onYield",
    "afterTools",
    "afterRun",
    "beforeCompact",
];

/// 工具类 hook（能 `block` / `sleep` 的 gate 只有 `beforeTool`）。
pub const GATE_HOOKS: [&str; 1] = ["beforeTool"];

/// 清单里的一项 section。**顺序就是提示词里的顺序**；`tag` 也在清单里。
///
/// 应答里的顺序与 `tag` 一律不算数（EX-15 / EX-16）—— 所以两者必须随清单走。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionDecl {
    pub key: String,
    #[serde(default)]
    pub tag: String,
}

/// `nous.json` 里的一条声明式 wrap（#149 C6）。
///
/// 进程外扩展拿不到宿主内存里的工具 / 段对象，也看不见别的扩展注册了什么 —— 上游的
/// `wrapTool(tool, wrapper)` 同进程装饰做不到。清单能声明的只有「包哪个目标 + 用哪个
/// aspect」，本体由宿主按枚举实现：**工具** `timing`（计时）/ `argvPrefix`（参数前缀
/// 改写）/ `deny`（拒绝）；**段** `prefix` / `suffix`（渲染输出文本后处理）。
/// `text` 是清单里的数据：argvPrefix 的前缀文本 / deny 的理由 / 段的先后缀文本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestWrap {
    /// 目标工具名（与 `section` 二选一）。
    #[serde(default)]
    pub tool: Option<String>,
    /// 目标段 key（与 `tool` 二选一）。
    #[serde(default)]
    pub section: Option<String>,
    /// aspect 枚举。未知值一律拒载，不静默忽略。
    pub aspect: String,
    /// argvPrefix 的前缀文本 / deny 的理由 / 段的前后缀文本。
    #[serde(default)]
    pub text: Option<String>,
}

impl ManifestWrap {
    /// 工具 aspect 的合法声明名。**内核枚举的镜像**：权威在
    /// `pi_durable::harness::registry::ToolAspect::declared_names()`（本 crate 不许依赖内核），
    /// 一致由 `library-extend` 的 `aspect_names_match_the_kernel_enums` 钉住。
    pub const TOOL_ASPECTS: &[&str] = &["timing", "argvPrefix", "deny"];

    /// 段 aspect 的合法声明名。同上，权威在 `SectionAspect::declared_names()`。
    pub const SECTION_ASPECTS: &[&str] = &["prefix", "suffix"];

    /// aspect 合法值（按目标类型分两组）。
    pub fn aspects_for_tool() -> &'static [&'static str] {
        Self::TOOL_ASPECTS
    }

    pub fn aspects_for_section() -> &'static [&'static str] {
        Self::SECTION_ASPECTS
    }
}

/// `nous.json`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// **`name` 就是 API**：会话里存的是这个名字。
    pub name: String,
    pub version: String,
    /// 协议版本。与宿主不符即拒载并报双方版本（EX-06）。
    pub protocol: u32,
    /// 产物名（相对 `artifacts` 目录）。清单里不写本机路径。
    pub file: String,
    /// 入口标识。原生扩展里等于产物名，留给将来的解释型入口。
    #[serde(default)]
    pub entry: String,
    /// 有序：顺序就是提示词里的顺序。
    #[serde(default)]
    pub sections: Vec<SectionDecl>,
    /// 句柄**名**（`skills` / `prompts` / …），不是值、不是路径。
    #[serde(default)]
    pub handles: Vec<String>,
    /// 声明式 wrap（#149 C6）：目标 + aspect 枚举，本体由宿主实现。
    #[serde(default)]
    pub wraps: Vec<ManifestWrap>,
    /// 本扩展提供哪些 hook（#159：进程外 hook 帧的路由依据）。
    /// 九个名字见 [`HOOK_NAMES`]；未知名字一律拒载。
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
}

/// 清单不合法的一条原因。`Display` 出来的就是诊断原文（判据里 `grep -F` 用得上）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestProblem {
    /// 问题分类：`empty` / `forbidden-key` / `absolute-path` / `missing-field` / `duplicate`。
    pub kind: &'static str,
    /// 指向清单里的哪个字段；整体性问题用 `*`。
    pub field: String,
    /// 给人看的一句话。
    pub message: String,
}

impl std::fmt::Display for ManifestProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} ({})", self.kind, self.message, self.field)
    }
}

/// 四件能力全空 ⇒ 拒载，并指名"这个扩展什么都不提供"（EX-03）。
pub const EMPTY_REASON: &str = "这个扩展什么都不提供";

/// TS 时代（`qrd3wh`）JS 插件的清单读出来应该看见的话。
///
/// 报 `missing-field` 等于告诉人去改 JSON —— 那条路是死的：新运行时 `spawn` 的是
/// 原生产物，`index.js` 没有解释器可跑。所以先把「这是换代，不是笔误」说清楚。
pub const LEGACY_JS_REASON: &str = "TS 时代的 JS 插件（index.js + defineExtension）新运行时装载不了：
扩展已换成原生进程 + 协议握手，需按 nous-ext-sdk 重写";

/// 这份清单是不是 TS 时代 JS 插件的形状。
///
/// 三个记号里占两个才算 —— 单看 `file` 以 `.js` 结尾可能是别的东西，单看没有
/// `protocol` 可能只是漏写。两个同时成立，才不是"字段笔误"而是换了一整套装载形态。
pub fn legacy_js_shape(raw: &serde_json::Value) -> bool {
    let file_is_js = raw
        .get("file")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|file| file.ends_with(".js") || file.ends_with(".mjs"));
    let sections_are_strings = raw
        .get("sections")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|items| items.iter().any(serde_json::Value::is_string));
    let no_protocol = raw.get("protocol").is_none();
    [file_is_js, sections_are_strings, no_protocol]
        .iter()
        .filter(|hit| **hit)
        .count()
        >= 2
}

/// 清单里被禁止的字段（`E7`）。出现即拒载。
pub const FORBIDDEN_KEYS: [&str; 5] = ["kernel", "timeout", "concurrency", "rss", "budget"];

impl Manifest {
    /// 解析 + 结构校验。`raw` 是 JSON，因为「哪些键出现了」本身是判据（EX-05）。
    pub fn parse(raw: &serde_json::Value) -> Result<Self, Vec<ManifestProblem>> {
        let mut problems = Vec::new();
        for key in forbidden_keys(raw) {
            problems.push(ManifestProblem {
                kind: "forbidden-key",
                field: key.clone(),
                message: format!("清单不许自报 {key}（超时/并发/内核版本由宿主给）"),
            });
        }
        if let Some(path) = first_absolute_path(raw) {
            problems.push(ManifestProblem {
                kind: "absolute-path",
                field: path.clone(),
                message: format!("清单里出现了本机路径：{path}"),
            });
        }
        let manifest: Manifest = match serde_json::from_value(raw.clone()) {
            Ok(manifest) => manifest,
            Err(error) => {
                problems.push(ManifestProblem {
                    kind: "missing-field",
                    field: "*".to_string(),
                    message: format!("清单字段不完整：{error}"),
                });
                return Err(problems);
            }
        };
        if manifest.name.trim().is_empty() {
            problems.push(ManifestProblem {
                kind: "missing-field",
                field: "name".to_string(),
                message: "清单缺 name".to_string(),
            });
        }
        if manifest.protocol == 0 {
            problems.push(ManifestProblem {
                kind: "missing-field",
                field: "protocol".to_string(),
                message: "清单缺 protocol".to_string(),
            });
        }
        let mut seen = std::collections::BTreeSet::new();
        for section in &manifest.sections {
            if !seen.insert(section.key.clone()) {
                problems.push(ManifestProblem {
                    kind: "duplicate",
                    field: format!("sections.{}", section.key),
                    message: format!("section 键重复：{}", section.key),
                });
            }
        }
        // #149 C6：wraps 声明校验 —— 目标二选一、aspect 必须在枚举里、数据字段按
        // aspect 要求。**未知 aspect 一律拒载**，不静默忽略（判据）。
        for (index, wrap) in manifest.wraps.iter().enumerate() {
            let field = format!("wraps.{index}");
            let (has_tool, has_section) = (wrap.tool.is_some(), wrap.section.is_some());
            if has_tool == has_section {
                problems.push(ManifestProblem {
                    kind: "invalid-wrap",
                    field: field.clone(),
                    message: "wrap 必须二选一声明目标：tool（工具名）或 section（段 key）".to_string(),
                });
                continue;
            }
            let aspects = if has_tool {
                ManifestWrap::aspects_for_tool()
            } else {
                ManifestWrap::aspects_for_section()
            };
            if !aspects.contains(&wrap.aspect.as_str()) {
                problems.push(ManifestProblem {
                    kind: "invalid-wrap",
                    field,
                    message: format!(
                        "wrap aspect {:?} 不在枚举里（{}）",
                        wrap.aspect,
                        aspects.join(" / ")
                    ),
                });
                continue;
            }
            let needs_text = wrap.aspect == "argvPrefix"
                || wrap.aspect == "prefix"
                || wrap.aspect == "suffix";
            if needs_text
                && wrap
                    .text
                    .as_ref()
                    .is_none_or(|text| text.trim().is_empty())
            {
                problems.push(ManifestProblem {
                    kind: "invalid-wrap",
                    field,
                    message: format!("wrap aspect {} 需要非空 text（前缀 / 理由 / 段文本）", wrap.aspect),
                });
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        // #159：hook 声明校验 —— 未知名字一律拒载（不静默忽略），重复报 duplicate。
        let mut seen_hooks = std::collections::BTreeSet::new();
        for (index, hook) in manifest.hooks.iter().enumerate() {
            let field = format!("hooks.{index}");
            if !HOOK_NAMES.contains(&hook.as_str()) {
                problems.push(ManifestProblem {
                    kind: "invalid-hook",
                    field,
                    message: format!(
                        "hook {:?} 不在九个声明名里（{}）",
                        hook,
                        HOOK_NAMES.join(" / ")
                    ),
                });
                continue;
            }
            if !seen_hooks.insert(hook.clone()) {
                problems.push(ManifestProblem {
                    kind: "duplicate",
                    field,
                    message: format!("hook 声明重复：{hook}"),
                });
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(manifest)
    }

    /// 四件能力全空？section 与句柄都在清单里；tool / 名牌在应答里（本方法只看清单面）。
    /// wrap / hook 不是自足能力（它们只挂别人的相位），只声明它们的扩展仍算空（EX-03）。
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty() && self.handles.is_empty()
    }

    /// 声明的 hook 名（保序、去重后）。
    pub fn hook_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.hooks.iter().map(String::as_str).collect();
        names.sort();
        names.dedup();
        names
    }
}

/// 清单里出现过的禁止键（含嵌套）。EX-05 的载体。
pub fn forbidden_keys(raw: &serde_json::Value) -> Vec<String> {
    let mut hits = Vec::new();
    walk_keys(raw, &mut |key| {
        if FORBIDDEN_KEYS.contains(&key) {
            hits.push(key.to_string());
        }
    });
    hits.sort();
    hits.dedup();
    hits
}

fn walk_keys(value: &serde_json::Value, visit: &mut impl FnMut(&str)) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                visit(key);
                walk_keys(child, visit);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                walk_keys(item, visit);
            }
        }
        _ => {}
    }
}

/// 第一个绝对路径（字符串以 `/` 开头或以 `~` 开头）。EX-01 的载体。
pub fn first_absolute_path(raw: &serde_json::Value) -> Option<String> {
    let mut found = None;
    walk_strings(raw, &mut |text| {
        if found.is_none() && (text.starts_with('/') || text.starts_with("~/")) {
            found = Some(text.to_string());
        }
    });
    found
}

fn walk_strings(value: &serde_json::Value, visit: &mut impl FnMut(&str)) {
    match value {
        serde_json::Value::String(text) => visit(text),
        serde_json::Value::Object(map) => {
            for child in map.values() {
                walk_strings(child, visit);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                walk_strings(item, visit);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod legacy_tests {
    use super::*;

    /// TS 时代（qrd3wh）真实的 `nous.json`：`file` 是 JS、`sections` 是字符串数组、
    /// 没有 `protocol`。三个记号全中 —— 必须认出来，否则报 `missing-field` 把人引去改
    /// JSON，而改 JSON 也跑不起来（没有 JS 解释器）。
    #[test]
    fn old_js_manifest_is_legacy() {
        let raw = serde_json::json!({
            "name": "skills",
            "version": "0.2.0",
            "file": "index.js",
            "entry": "createSkills",
            "sections": ["skills"],
            "default": true,
            "summary": "扫私库里的技能目录",
            "needs": { "dir": "…" },
            "category": ["工具", "Basics"]
        });
        assert!(legacy_js_shape(&raw));
    }

    /// 新清单（原生产物 + protocol + 结构化 sections）不能被误判。
    #[test]
    fn native_manifest_is_not_legacy() {
        let raw = serde_json::json!({
            "name": "skills",
            "version": "0.3.0",
            "protocol": 1,
            "file": "skills",
            "entry": "skills",
            "sections": [{ "key": "skills", "tag": "skills" }],
            "handles": ["skills"]
        });
        assert!(!legacy_js_shape(&raw));
    }

    /// 只有一个记号成立时不下结论：`.js` 可能是别的东西，缺 `protocol` 可能只是漏写。
    /// 这种该照常报 `missing-field`，别把人误导到「要重写插件」上。
    #[test]
    fn single_marker_is_not_enough() {
        let only_js = serde_json::json!({
            "name": "x", "version": "0.1.0", "protocol": 1,
            "file": "index.js", "entry": "x",
            "sections": [{ "key": "a", "tag": "a" }]
        });
        assert!(!legacy_js_shape(&only_js));

        let only_no_protocol = serde_json::json!({
            "name": "x", "version": "0.1.0",
            "file": "bin", "entry": "x",
            "sections": [{ "key": "a", "tag": "a" }]
        });
        assert!(!legacy_js_shape(&only_no_protocol));
    }
}

#[cfg(test)]
mod wrap_tests {
    use super::*;

    fn base() -> serde_json::Value {
        serde_json::json!({
            "name": "timing",
            "version": "0.1.0",
            "protocol": 4,
            "file": "timing",
            "entry": "timing",
            "sections": [{ "key": "a", "tag": "a" }],
            "handles": ["probe"]
        })
    }

    fn with_wraps(raw: serde_json::Value, wraps: serde_json::Value) -> serde_json::Value {
        let mut value = raw;
        value["wraps"] = wraps;
        value
    }

    /// #149 C6 判据：未声明（未知）的 aspect 一律拒绝装载，**不静默忽略**。
    /// 工具的 aspect 不在 {timing, argvPrefix, deny} 里 → 拒；段的 aspect 不在
    /// {prefix, suffix} 里 → 拒；把工具的枚举用在段上（反之）同样拒。
    #[test]
    fn c6_unknown_aspect_rejected_not_ignored() {
        let cases: Vec<(&str, &str)> = vec![
            ("tool", "exec"),
            ("tool", "count"),
            ("tool", "TIMING"),
            ("section", "timing"),
            ("section", "deny"),
            ("section", "wrap"),
        ];
        for (target, aspect) in cases {
            let wrap = if target == "tool" {
                serde_json::json!({ "tool": "echo", "aspect": aspect })
            } else {
                serde_json::json!({ "section": "preamble", "aspect": aspect })
            };
            let raw = with_wraps(base(), serde_json::json!([wrap]));
            let problems = Manifest::parse(&raw).expect_err("未知 aspect 必须拒载");
            assert!(
                problems.iter().any(|problem| problem.kind == "invalid-wrap"),
                "target={target} aspect={aspect} 该报 invalid-wrap：{problems:?}"
            );
            assert!(
                problems.iter().any(|problem| problem.message.contains(aspect)),
                "诊断要指名 aspect {aspect}：{problems:?}"
            );
        }
    }

    /// wrap 目标必须二选一：tool 与 section 都给、或都不给 → 拒。
    #[test]
    fn c6_wrap_target_must_be_exactly_one() {
        let both = with_wraps(
            base(),
            serde_json::json!([{ "tool": "echo", "section": "preamble", "aspect": "timing" }]),
        );
        assert!(Manifest::parse(&both).expect_err("两个目标都给了必须拒").iter().any(|p| p.kind == "invalid-wrap"));

        let neither = with_wraps(base(), serde_json::json!([{ "aspect": "timing" }]));
        assert!(Manifest::parse(&neither).expect_err("没有目标必须拒").iter().any(|p| p.kind == "invalid-wrap"));
    }

    /// 五个合法 aspect 全部解析通过（工具三个 + 段两个）。
    #[test]
    fn c6_all_five_aspects_parse() {
        let raw = with_wraps(
            base(),
            serde_json::json!([
                { "tool": "echo", "aspect": "timing" },
                { "tool": "echo", "aspect": "argvPrefix", "text": "source .venv/bin/activate" },
                { "tool": "write", "aspect": "deny", "text": "needs approval" },
                { "section": "preamble", "aspect": "prefix", "text": "BEFORE:" },
                { "section": "preamble", "aspect": "suffix", "text": "AFTER:" }
            ]),
        );
        let manifest = Manifest::parse(&raw).expect("五个合法 aspect 全部通过");
        assert_eq!(manifest.wraps.len(), 5);
        assert_eq!(manifest.wraps[1].text.as_deref(), Some("source .venv/bin/activate"));
    }

    /// argvPrefix / 段前后缀需要非空 text；deny 的 text 可省（默认理由）。
    #[test]
    fn c6_argv_prefix_and_section_text_required() {
        let no_text = with_wraps(
            base(),
            serde_json::json!([{ "tool": "echo", "aspect": "argvPrefix" }]),
        );
        assert!(Manifest::parse(&no_text).expect_err("argvPrefix 缺 text 必须拒").iter().any(|p| p.kind == "invalid-wrap"));

        let blank = with_wraps(
            base(),
            serde_json::json!([{ "section": "preamble", "aspect": "prefix", "text": "  " }]),
        );
        assert!(Manifest::parse(&blank).expect_err("空白 text 必须拒").iter().any(|p| p.kind == "invalid-wrap"));

        let bare_deny = with_wraps(base(), serde_json::json!([{ "tool": "echo", "aspect": "deny" }]));
        let bare_deny = Manifest::parse(&bare_deny).expect("deny 无 text 合法");
        assert_eq!(bare_deny.wraps[0].text, None, "deny 的理由可省");
    }

    /// 只声明 wraps 的扩展不提供任何自足能力：is_empty 仍为 true（装载按 EX-03 拒）。
    #[test]
    fn c6_wrap_only_extension_is_empty() {
        let raw = with_wraps(
            serde_json::json!({
                "name": "timing",
                "version": "0.1.0",
                "protocol": 4,
                "file": "timing",
                "entry": "timing"
            }),
            serde_json::json!([{ "tool": "echo", "aspect": "timing" }]),
        );
        let manifest = Manifest::parse(&raw).expect("wraps 合法");
        assert!(manifest.is_empty(), "wrap 只装饰别人的工具，不算自足能力");
    }
}

#[cfg(test)]
mod hook_tests {
    use super::*;

    fn base() -> serde_json::Value {
        serde_json::json!({
            "name": "hooks",
            "version": "0.1.0",
            "protocol": 4,
            "file": "exts-hooks",
            "entry": "exts-hooks",
            "sections": [{ "key": "a", "tag": "a" }],
            "handles": ["probe"]
        })
    }

    /// #159 判据：未知 hook 名一律拒载（不静默忽略），诊断指名字与九个合法名。
    #[test]
    fn hooks_unknown_name_rejected() {
        for hook in ["beforeToll", "BeforeTool", "onyield", "compact", ""] {
            let mut raw = base();
            raw["hooks"] = serde_json::json!([hook]);
            let problems = Manifest::parse(&raw).expect_err("未知 hook 名必须拒载");
            assert!(
                problems.iter().any(|p| p.kind == "invalid-hook"),
                "hook={hook} 该报 invalid-hook：{problems:?}"
            );
            assert!(
                problems.iter().any(|p| p.message.contains(hook)),
                "诊断要指名 hook={hook}：{problems:?}"
            );
        }
    }

    /// #159 判据：九个合法名全部解析通过；重复声明报 duplicate。
    #[test]
    fn hooks_nine_names_parse_and_duplicates_rejected() {
        for hook in HOOK_NAMES {
            let mut raw = base();
            raw["hooks"] = serde_json::json!([hook]);
            Manifest::parse(&raw).expect("九个合法名全部通过");
        }
        let mut raw = base();
        raw["hooks"] = serde_json::json!(["beforeTool", "beforeTool"]);
        let problems = Manifest::parse(&raw).expect_err("重复声明必须拒");
        assert!(problems.iter().any(|p| p.kind == "duplicate"));
    }

    /// hook 不是自足能力：只声明 hooks 的扩展仍算空（EX-03，装载按空拒）。
    #[test]
    fn hooks_only_extension_is_empty() {
        let mut raw = serde_json::json!({
            "name": "hooks",
            "version": "0.1.0",
            "protocol": 4,
            "file": "exts-hooks",
            "entry": "exts-hooks",
        });
        raw["hooks"] = serde_json::json!(["beforeTool"]);
        let manifest = Manifest::parse(&raw).expect("hooks 合法");
        assert!(manifest.is_empty(), "只声明 hook 不算自足能力");
    }
}
