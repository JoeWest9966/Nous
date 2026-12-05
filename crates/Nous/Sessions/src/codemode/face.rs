//! #161 阶段 4（p4a）：Code Mode **工具面**的结构化数据（宿主渲染 TypeScript declarations 用）。
//!
//! 驱动方下发给宿主的 `tools` 字段是**结构化对象**（PROTOCOL §6 的对象形状；字符串形状是
//! 阶段 1/2 的旧形，宿主两种都收）：
//!
//! ```jsonc
//! { "name": "read",            // 原名（nested 任务名 / `fn: tools.<原名>`）
//!   "jsName": "read",          // 脚本名（非法标识符换成 `_`，上游 toCodemodeIdentifier）
//!   "description": "Read a file",
//!   "structured": true,        // 声明了 structuredOutputSchema（§9 outcome 语义）
//!   "deferred": false,         // 声明段不列（仍可搜索/可调）
//!   "hidden": false,           // 内部工具：不进 tools/ALL_TOOLS/搜索
//!   "namespace": "fs",         // 分组（`declaredNamespaces()` 用）
//!   "inputSchema": { ... },    // `Tool.parameters` 原样；宿主渲染 TS 签名
//!   "outputSchema": { "type": "string" } }  // 只有 schema-less 工具才有（§7.6）
//! ```
//!
//! 协议是哑的：未知字段由宿主原样保留，新增字段不改宿主形状。这里只产出**数据**，
//! TS 文本与 inline token 预算下的取舍归宿主（另一条车道）。
//!
//! 工具面同时是 run 文档的启动快照（票 §5「启动时工具/namespace/global 描述快照，保证重放
//! 看到同一工具面」）：窗口 0 与后续窗口都写这份结构，恢复时原样读回再下发，所以快照标签
//! 里的 host function 名字对得上。

use pi_durable::harness::registry::ToolDecl;
use serde_json::{json, Value};

/// `codemode` 系统段里工具声明的 inline token 预算（上游 `DEFAULT_CODEMODE_INLINE_BUDGET`）。
pub const INLINE_BUDGET_TOKENS: i64 = 3000;
/// 估算 token 的成本（上游 `CHARS_PER_TOKEN`）：宿主按「渲染文本长度 / 4」算每个工具的成本。
pub const CHARS_PER_TOKEN: i64 = 4;

/// `// @options:` 之外的兜底 deadline（票 §7.5 的固定 30s；`timeout_ms` 存在时以宿主报的
/// 持久 deadline 为准）。
pub const FALLBACK_DEADLINE_MS: i64 = 30_000;

/// 一条工具面的结构化数据。
pub fn entry(decl: &ToolDecl) -> Value {
    let js_name = decl.js_name();
    let mut out = json!({
        "name": decl.name,
        "jsName": js_name,
        "description": decl.description.clone().unwrap_or_default(),
        "structured": decl.structured,
        "deferred": decl.deferred,
        "hidden": decl.hidden,
        "namespace": decl.namespace.clone(),
    });
    if let Some(schema) = &decl.input_schema {
        out["inputSchema"] = schema.clone();
    }
    if !decl.structured {
        // schema-less：脚本拿到的是有界文本（§7.6），声明里写死 `string`。
        out["outputSchema"] = json!({ "type": "string" });
    }
    out
}

/// 整张面的结构化数据（保持声明顺序；宿主按输入顺序注册，先到先得）。
pub fn entries(decls: &[ToolDecl]) -> Vec<Value> {
    decls.iter().map(entry).collect()
}

/// 面里被引用到的 namespace（声明名去重、按名字排序；描述留给宿主 / 扩展清单）。
pub fn namespaces(face: &[Value]) -> Vec<Value> {
    let mut names: Vec<String> = face
        .iter()
        .filter_map(|tool| tool.get("namespace").and_then(Value::as_str))
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    names.sort();
    names.dedup();
    names.into_iter().map(|name| json!({ "name": name })).collect()
}

/// 脚本首行 `// @options:` 里的 `timeout_ms`（1 … 2147483647 的整数）。
///
/// 只读这一项：**完整校验归宿主**（`parseCodemodeSource`，错误文案与上游一致）。Rust 侧要它
/// 是因为 `begin` 帧的 `budgets.deadlineMs` 是宿主 `#deadlineFrame()` 的**上限**
/// （PROTOCOL §4：`timeout_ms` 与 `budgets.deadlineMs` 取较小者）—— 固定发 30s 会把大于 30s
/// 的 `timeout_ms` 削成 30s，持久 deadline 就永远不是脚本声明的那个。解析不出来 = `None`
/// （宿主会自己报 `bad_options`）。
pub fn declared_timeout_ms(code: &str) -> Option<i64> {
    let first = code.lines().next()?.trim_start();
    let rest = first.strip_prefix("// @options:")?;
    let options: Value = serde_json::from_str(rest.trim()).ok()?;
    let timeout = options.get("timeout_ms")?.as_i64()?;
    (1..=2_147_483_647).contains(&timeout).then_some(timeout)
}

/// 声明段的预算字段（宿主选哪些工具进 TS 声明段用；文本归宿主渲染）。
pub fn declarations() -> Value {
    json!({
        "budgetTokens": INLINE_BUDGET_TOKENS,
        "charsPerToken": CHARS_PER_TOKEN,
    })
}

/// 从 run 文档读回的面：旧文档是字符串数组（阶段 2 的形状），新文档是结构化对象。
/// 字符串原样升级成最小对象（`{name, jsName, ...}`）——**不丢旧 run 的可恢复性**。
pub fn from_persisted(face: &[Value]) -> Vec<Value> {
    face.iter()
        .map(|item| match item {
            Value::String(name) => {
                let name = name
                    .strip_prefix("tools.")
                    .unwrap_or(name.as_str())
                    .to_string();
                json!({
                    "name": name,
                    "jsName": pi_durable::harness::registry::to_script_identifier(&name),
                    "description": "",
                    "structured": false,
                    "deferred": false,
                    "hidden": false,
                    "namespace": Value::Null,
                })
            }
            other => other.clone(),
        })
        .collect()
}

/// 这次 run 的**启动面快照**（票 §5）：工具面 + namespace + 声明预算 + 能力位。
///
/// 窗口 0 写进 `pi.codemode.run`，恢复时原样读回——同一份数据既下发宿主也用得着，
/// 不会出现「重放时看到另一张工具面」。
pub fn snapshot(decls: &[ToolDecl]) -> FaceSnapshot {
    let tools = entries(decls);
    let namespaces = namespaces(&tools);
    FaceSnapshot {
        tools,
        namespaces,
        declarations: declarations(),
        capabilities: capabilities(),
    }
}

/// 能力位：本仓 Rust 侧没有按模型类型解析的 catalog（见 [`crate::codemode::models`] 的
/// 诚实边界），所以 `models` 明确关掉：宿主的 catalog globals 与模型调用闸门会返回**真实
/// 错误**，而不是拿一个空目录伪造「能用」。`image` / `outputFiles` 不管（宿主默认）。
pub fn capabilities() -> Value {
    json!({ "models": false })
}

/// run 文档里的启动面快照（`toolFace` / `namespaces` / `declarations` / `capabilities`）。
#[derive(Clone, Debug, PartialEq)]
pub struct FaceSnapshot {
    pub tools: Vec<Value>,
    pub namespaces: Vec<Value>,
    pub declarations: Value,
    pub capabilities: Value,
}

impl FaceSnapshot {
    /// 从已提交的 run 文档读回（旧文档缺字段时给今天的默认值）。
    pub fn from_run(value: &Value) -> Self {
        let tools = value
            .get("toolFace")
            .and_then(Value::as_array)
            .map(|face| from_persisted(face))
            .unwrap_or_default();
        let namespaces = value
            .get("namespaces")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| namespaces(&tools));
        Self {
            tools,
            namespaces,
            declarations: value
                .get("declarations")
                .cloned()
                .unwrap_or_else(declarations),
            capabilities: value
                .get("capabilities")
                .cloned()
                .unwrap_or_else(capabilities),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn decl(name: &str) -> ToolDecl {
        ToolDecl::new(name)
            .with_description("reads a file")
            .with_namespace("fs")
            .with_input_schema(json!({ "type": "object" }))
    }

    #[test]
    fn c161_p4a_face_entry_carries_every_declaration_field() {
        let entry = entry(&decl("read-file"));
        assert_eq!(entry["name"], json!("read-file"), "原名（nested 任务名）");
        assert_eq!(entry["jsName"], json!("read_file"), "脚本名把非法字符换成 _");
        assert_eq!(entry["description"], json!("reads a file"));
        assert_eq!(entry["namespace"], json!("fs"));
        assert_eq!(entry["structured"], json!(false));
        assert_eq!(entry["deferred"], json!(false));
        assert_eq!(entry["hidden"], json!(false));
        assert_eq!(entry["inputSchema"], json!({ "type": "object" }));
        assert_eq!(
            entry["outputSchema"],
            json!({ "type": "string" }),
            "schema-less 工具的输出声明是 string"
        );
    }

    #[test]
    fn c161_p4a_structured_tool_has_no_text_output_schema_and_hidden_survives() {
        let structured = entry(
            &decl("bash")
                .with_structured(true)
                .with_hidden(true)
                .with_deferred(true),
        );
        assert!(structured.get("outputSchema").is_none(), "结构化工具的输出 schema 不在声明里");
        assert_eq!(structured["structured"], json!(true));
        assert_eq!(structured["hidden"], json!(true));
        assert_eq!(structured["deferred"], json!(true));
    }

    #[test]
    fn c161_p4a_namespaces_are_deduped_sorted_and_skip_empty() {
        let face = vec![
            entry(&decl("b").with_namespace("zeta")),
            entry(&decl("a").with_namespace("alpha")),
            entry(&decl("c").with_namespace("alpha")),
            entry(&ToolDecl::new("plain")),
        ];
        assert_eq!(
            namespaces(&face),
            vec![json!({"name": "alpha"}), json!({"name": "zeta"})]
        );
    }

    #[test]
    fn c161_p4a_persisted_old_string_face_upgrades_without_losing_the_name() {
        let restored = from_persisted(&[json!("tools.read-file"), json!("tools.echo")]);
        assert_eq!(restored[0]["name"], json!("read-file"));
        assert_eq!(restored[0]["jsName"], json!("read_file"));
        assert_eq!(restored[1]["name"], json!("echo"));
    }

    #[test]
    fn c161_p4a_declared_timeout_ms_reads_only_the_first_options_line() {
        assert_eq!(
            declared_timeout_ms("// @options: {\"timeout_ms\": 120000}\nreturn 1;"),
            Some(120_000)
        );
        assert_eq!(
            declared_timeout_ms("  // @options: {\"timeout_ms\": 5, \"max_output_tokens\": 10}"),
            Some(5)
        );
        // 不是首行 / 未知形状 / 越界 / 坏 JSON：不算（宿主会报 bad_options，Rust 不抢这个判定）。
        assert_eq!(declared_timeout_ms("return 1;\n// @options: {\"timeout_ms\": 5}"), None);
        assert_eq!(declared_timeout_ms("// @options: {\"timeout_ms\": 0}"), None);
        assert_eq!(declared_timeout_ms("// @options: {\"timeout_ms\": 2147483648}"), None);
        assert_eq!(declared_timeout_ms("// @options: not-json"), None);
        assert_eq!(declared_timeout_ms("// @options: {\"max_output_tokens\": 10}"), None);
    }

    #[test]
    fn c161_p4a_declaration_budget_is_pinned() {
        assert_eq!(
            declarations(),
            json!({ "budgetTokens": 3000, "charsPerToken": 4 })
        );
    }
}
