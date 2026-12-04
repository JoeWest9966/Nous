//! agent 解析：`pi.agent` 的存储选择 × 注册表快照 → 这一轮**看得见什么、能调什么**（spec §2.2 / §7.3）。
//!
//! 上游 `resolveAgent()` 把「存的选择」与「进程内注册表」合成一个 `Agent`，其中三张工具表各管
//! 一件事，混在一起就必然出错：
//!
//! | 表 | 是什么 | 谁读 |
//! |---|---|---|
//! | [`Agent::tools`] | **给模型**的工具：已启用、`callers` 含 `model`、被 `modelTools` 选中（`deferred` 的没被 `add` 就不在里面） | 请求的 `context.tools` |
//! | [`Agent::callable`] | **工具之间**能调的：已启用、`callers` 含 `tools` | 嵌套 `executeTool()` 的解析面 |
//! | [`Agent::deferred`] | 已启用、模型能调、但**还没装载**的（`deferred: true` 且没被 `modelTools` 选中） | 将来的 `tool_search` / `control.addTools` |
//!
//! 三条纪律（票 #141 / B4 的判据）：
//!
//! 1. **`modelTools` 只收窄模型面**：它绝不进 `callable`。收窄后模型只见子集，工具之间照旧互调。
//! 2. **谁都不能加宽 `tools`**：`modelTools` 点到的名字必须在「已启用且模型可调」里，否则无声消失
//!    （上游同一条：`offeredTools()` 只在 `modelCallable` 里挑）。
//! 3. **`deferred` 只是「不给模型」**，不是「不能用」：其它工具随时可调它，`modelTools` 的数组或
//!    `add` 指名它即视为装载。
//!
//! `toToolDeclaration()` 是这条边界的落地：模型可见的声明**只有** pi-ai `Tool` 的字段，
//! `callers` / `deferred` / `modelTools` 这些应用元数据永远不进转录。
//!
//! 边界（票面）：不做 codemode、不做 `tool_search` 本体。本模块只把四层结构（callers /
//! modelTools / deferred / callable）算清楚，装载动作（`control.addTools` 写回 `modelTools`）归
//! 生成侧的 `tools` 相位。

use serde_json::Value;

use crate::harness::registry::{Callers, RegistrySnapshot, ToolDecl};

/// `pi.agent` 的文档 kind（conversation 作用域，`rewindable` / `asOf`）。
pub const AGENT_DOC_KIND: &str = "pi.agent";

/// 一条会话存在 `pi.agent` 里的**选择**（spec §2.2 `AgentState`）。
///
/// 收本票要的三样：`tools`（启用哪些）、`modelTools`（模型看见哪些）、`instructions`
/// （提示词最后那一段，spec §7.4）。`model` / `cwd` / `extensions` 不在这里 —— 它们与
/// 提示词段表无关，读的人各不相同。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentState {
    /// 启用的工具：数组 = 恰好这些（按数组顺序）；`{remove}` = 全启用的去掉这些。
    pub tools: Option<ToolFilter>,
    /// 模型能调的子集：数组 = 恰好这些；`{remove, add}` = 全启用的去掉 `remove`，再按 `add`
    /// 顺序接上被装载的 `deferred`。
    pub model_tools: Option<ModelToolsFilter>,
    /// agent 的 instructions（spec §2.2 / §7.1）。`None` = 没设（段表里没有 `instructions`），
    /// `Some("")` = 明确设成空串（段出现，tag 里是空的）—— 与上游 `instructions !== undefined`
    /// 同一条判据，不与「没设」混。
    pub instructions: Option<String>,
}

impl AgentState {
    /// 从 `pi.agent` 文档值读。**缺席 = 全缺省**；认不出的形状是错（本地文档，fail-fast）。
    /// 其它字段（`model` / `cwd` / `skills` …）原样忽略 —— 协议是哑的。
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let tools = match value.get("tools") {
            None | Some(Value::Null) => None,
            Some(value) => Some(ToolFilter::parse(value)?),
        };
        let model_tools = match value.get("modelTools") {
            None | Some(Value::Null) => None,
            Some(value) => Some(ModelToolsFilter::parse(value)?),
        };
        let instructions = match value.get("instructions") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(other) => {
                return Err(format!(
                    "pi.agent.instructions must be a string or null: {other}"
                ))
            }
        };
        Ok(Self {
            tools,
            model_tools,
            instructions,
        })
    }
}

/// `AgentState.tools`（spec §2.2）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolFilter {
    /// 恰好启用这些，按数组顺序（不认识的名字静默跳过：名字比代码长寿）。
    Array(Vec<String>),
    /// 启用全部，去掉这些。
    Remove(Vec<String>),
}

impl ToolFilter {
    pub fn parse(value: &Value) -> Result<Self, String> {
        if let Some(items) = value.as_array() {
            return Ok(Self::Array(names(items)?));
        }
        if let Some(object) = value.as_object() {
            let remove = object
                .get("remove")
                .map(|value| names(value.as_array().map(Vec::as_slice).unwrap_or(&[])))
                .transpose()?
                .unwrap_or_default();
            return Ok(Self::Remove(remove));
        }
        Err(format!("`tools` must be an array or {{remove}}, got {value}"))
    }
}

/// `AgentState.modelTools`（spec §2.2）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelToolsFilter {
    /// 恰好这些，按数组顺序；`deferred` 的点了名就算装载。
    Array(Vec<String>),
    /// 全部（不含未装载的 `deferred`）去掉 `remove`，再按 `add` 顺序接上被装载的 `deferred`。
    Edit {
        remove: Vec<String>,
        add: Vec<String>,
    },
}

impl ModelToolsFilter {
    pub fn parse(value: &Value) -> Result<Self, String> {
        if let Some(items) = value.as_array() {
            return Ok(Self::Array(names(items)?));
        }
        if let Some(object) = value.as_object() {
            let remove = object
                .get("remove")
                .map(|value| names(value.as_array().map(Vec::as_slice).unwrap_or(&[])))
                .transpose()?
                .unwrap_or_default();
            let add = object
                .get("add")
                .map(|value| names(value.as_array().map(Vec::as_slice).unwrap_or(&[])))
                .transpose()?
                .unwrap_or_default();
            return Ok(Self::Edit { remove, add });
        }
        Err(format!(
            "`modelTools` must be an array or {{remove, add}}, got {value}"
        ))
    }
}

fn names(items: &[Value]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = item
            .as_str()
            .ok_or_else(|| format!("tool filter holds a non-string: {item}"))?;
        out.push(name.to_string());
    }
    Ok(out)
}

/// 一次 agent 解析的结果：三张工具表（spec §2.2 `Agent`）。顺序都是**注册表顺序**
/// （`modelTools` 数组例外：按数组顺序）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Agent {
    /// 已启用的全部（`tools` 过滤之后）。诊断与「谁在同名胜负里赢了」看它。
    pub enabled: Vec<ToolDecl>,
    /// 给模型的：已启用、`callers` 含 `model`、被 `modelTools` 选中。
    pub tools: Vec<ToolDecl>,
    /// 嵌套调用解析面：已启用、`callers` 含 `tools`。**`modelTools` 碰不到它**。
    pub callable: Vec<ToolDecl>,
    /// 已启用、模型可调、还没装载的 `deferred`（注册表顺序）。
    pub deferred: Vec<ToolDecl>,
}

impl Agent {
    pub fn tools_names(&self) -> Vec<&str> {
        self.tools.iter().map(|tool| tool.name.as_str()).collect()
    }

    pub fn callable_names(&self) -> Vec<&str> {
        self.callable.iter().map(|tool| tool.name.as_str()).collect()
    }

    pub fn deferred_names(&self) -> Vec<&str> {
        self.deferred.iter().map(|tool| tool.name.as_str()).collect()
    }

    /// 这个工具在不在「给模型」的表里（模型发起的调用的准入面）。
    pub fn offers(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name == name)
    }

    /// 这个工具能不能被别的工具嵌套调用（`agent.callable`）。
    pub fn can_call_by_tools(&self, name: &str) -> bool {
        self.callable.iter().any(|tool| tool.name == name)
    }
}

/// 从**已启用的声明**解析三张表（宿主目录是平表时用这个 —— `turn.rs` 的 `ToolSet`）。
pub fn resolve_declarations(state: &AgentState, enabled: Vec<ToolDecl>) -> Agent {
    let enabled = filter_enabled(enabled, state.tools.as_ref());
    let model_callable: Vec<ToolDecl> = enabled
        .iter()
        .filter(|tool| tool.model_callable())
        .cloned()
        .collect();
    let tools = offered(model_callable.clone(), state.model_tools.as_ref());
    let offered: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let deferred = model_callable
        .into_iter()
        .filter(|tool| tool.deferred && !offered.contains(&tool.name.as_str()))
        .collect();
    let callable = enabled
        .iter()
        .filter(|tool| tool.tools_callable())
        .cloned()
        .collect();
    Agent {
        enabled,
        tools,
        callable,
        deferred,
    }
}

/// 从注册表快照 + 会话选中的扩展解析（上游 `resolveAgent()` 的工具面）。
///
/// `selection` 是**已解析的扩展名**（`pi.agent.extensions` 的存储形；没装的名字静默跳过由
/// [`RegistrySnapshot::resolve_selection`] 负责）。
pub fn resolve(state: &AgentState, snapshot: &RegistrySnapshot, selection: &[String]) -> Agent {
    resolve_declarations(state, snapshot.tool_declarations(selection))
}

/// `tools`：数组 = 恰好这些（按数组顺序）；`{remove}` = 去掉这些。
fn filter_enabled(enabled: Vec<ToolDecl>, filter: Option<&ToolFilter>) -> Vec<ToolDecl> {
    let Some(filter) = filter else {
        return enabled;
    };
    match filter {
        ToolFilter::Array(names) => {
            let mut out = Vec::new();
            for name in names {
                // 同名只算一次（上游 `new Set(filter)`），位置按数组。
                if out.iter().any(|tool: &ToolDecl| &tool.name == name) {
                    continue;
                }
                if let Some(tool) = enabled.iter().find(|tool| &tool.name == name) {
                    out.push(tool.clone());
                }
            }
            out
        }
        ToolFilter::Remove(remove) => enabled
            .into_iter()
            .filter(|tool| !remove.contains(&tool.name))
            .collect(),
    }
}

/// `modelTools`：默认「全部但未装载的 `deferred`」；`add` 把人点名的 `deferred` 接在后面。
fn offered(tools: Vec<ToolDecl>, filter: Option<&ModelToolsFilter>) -> Vec<ToolDecl> {
    let Some(filter) = filter else {
        return tools.into_iter().filter(|tool| !tool.deferred).collect();
    };
    match filter {
        ModelToolsFilter::Array(names) => {
            let mut out = Vec::new();
            for name in names {
                if out.iter().any(|tool: &ToolDecl| &tool.name == name) {
                    continue;
                }
                if let Some(tool) = tools.iter().find(|tool| &tool.name == name) {
                    out.push(tool.clone());
                }
            }
            out
        }
        ModelToolsFilter::Edit { remove, add } => {
            let mut out: Vec<ToolDecl> = tools
                .iter()
                .filter(|tool| !tool.deferred && !remove.contains(&tool.name))
                .cloned()
                .collect();
            // 装载的 deferred 跟在后面，按 `add` 顺序 —— 转录里声明的追加就发生在这个位置。
            for name in add {
                if remove.contains(name) {
                    continue;
                }
                if out.iter().any(|tool| &tool.name == name) {
                    continue;
                }
                if let Some(tool) = tools
                    .iter()
                    .find(|tool| &tool.name == name && tool.deferred)
                {
                    out.push(tool.clone());
                }
            }
            out
        }
    }
}

/// `toToolDeclaration`（spec §7.3）：模型可见的工具声明**只留 pi-ai `Tool` 的字段**。
///
/// 应用元数据（`callers` / `deferred` / `modelTools`）住在 [`ToolDecl`] 上，永远不在这里拼 ——
/// 所以「元数据不进转录」是结构性的，不是靠调用点自觉。
pub fn to_tool_declaration(
    decl: &ToolDecl,
    schema: &nous_ai_types::types::Tool,
) -> nous_ai_types::types::Tool {
    nous_ai_types::types::Tool {
        name: decl.name.clone(),
        description: schema.description.clone(),
        parameters: schema.parameters.clone(),
        constrained_sampling: schema.constrained_sampling.clone(),
    }
}

/// 一条工具在声明面上的「谁可调」投影（诊断 / `plugin.toml` 自检用）。
pub fn callers_of(decl: &ToolDecl) -> Callers {
    decl.callers.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::registry::{Caller, ExtensionSpec, Registry};
    use serde_json::json;

    fn decl(name: &str) -> ToolDecl {
        ToolDecl::new(name)
    }

    fn schema(name: &str) -> nous_ai_types::types::Tool {
        nous_ai_types::types::Tool {
            name: name.to_string(),
            description: format!("{name} tool"),
            parameters: nous_ai_types::types::Schema::new(json!({ "type": "object" })),
            constrained_sampling: None,
        }
    }

    fn state(tools: &[&str], model_tools: Option<ModelToolsFilter>) -> AgentState {
        AgentState {
            tools: Some(ToolFilter::Array(
                tools.iter().map(|name| name.to_string()).collect(),
            )),
            model_tools,
            instructions: None,
        }
    }

    // ── callers（票判据 1） ───────────────────────────────────────────────

    /// `callers:["tools"]` 的工具（MCP 类）**不进**模型工具表，但进 `callable`。
    #[test]
    fn b4_tools_only_tool_is_callable_but_not_offered() {
        let enabled = vec![
            decl("read"),
            decl("bash"),
            decl("mcp__github__search").with_callers(Callers::tools_only()),
        ];
        let agent = resolve_declarations(&AgentState::default(), enabled);
        assert_eq!(agent.tools_names(), vec!["read", "bash"]);
        assert_eq!(
            agent.callable_names(),
            vec!["read", "bash", "mcp__github__search"],
            "工具之间能调它（永不直接给模型）"
        );
        assert!(!agent.offers("mcp__github__search"));
        assert!(agent.can_call_by_tools("mcp__github__search"));
    }

    /// `callers:["model"]` 的工具（codemode 类）只给模型，脚本不能再起脚本。
    #[test]
    fn b4_model_only_tool_is_offered_but_not_callable_by_tools() {
        let enabled = vec![
            decl("codemode").with_callers(Callers::model_only()),
            decl("read"),
        ];
        let agent = resolve_declarations(&AgentState::default(), enabled);
        assert_eq!(agent.tools_names(), vec!["codemode", "read"]);
        assert_eq!(agent.callable_names(), vec!["read"]);
        assert!(!agent.can_call_by_tools("codemode"));
    }

    /// 不写 `callers` = 两者都行（缺省）。
    #[test]
    fn b4_omitted_callers_means_both() {
        let decl = ToolDecl::new("read");
        assert!(decl.model_callable());
        assert!(decl.tools_callable());
        // 显式空数组 = 谁都不能调（与「不写」不是一回事）。
        let nobody = decl.clone().with_callers(Callers::from_list([]));
        assert!(!nobody.model_callable());
        assert!(!nobody.tools_callable());
    }

    // ── modelTools（票判据 2） ───────────────────────────────────────────

    /// `modelTools` 收窄模型面，`callable` 一个都不少。
    #[test]
    fn b4_model_tools_narrows_only_the_model_face() {
        let enabled = vec![decl("read"), decl("bash"), decl("edit"), decl("grep")];
        let agent = resolve_declarations(
            &state(
                &["read", "bash", "edit", "grep"],
                Some(ModelToolsFilter::Array(vec!["read".into()])),
            ),
            enabled,
        );
        assert_eq!(agent.tools_names(), vec!["read"], "模型只见子集");
        assert_eq!(
            agent.callable_names(),
            vec!["read", "bash", "edit", "grep"],
            "工具间调用不受 modelTools 限制"
        );
    }

    /// `modelTools` 不能加宽 `tools`：点到一个没启用的名字，它不会出现。
    #[test]
    fn b4_model_tools_cannot_widen_the_enabled_set() {
        let enabled = vec![decl("read"), decl("bash")];
        let agent = resolve_declarations(
            &state(&["read"], Some(ModelToolsFilter::Array(vec!["bash".into()]))),
            enabled,
        );
        assert!(agent.tools.is_empty(), "bash 没被 tools 启用，modelTools 点名也不行");
    }

    /// `{remove}` 形状：按注册表顺序去掉；`{remove, add}` 的 `add` 只接 `deferred`。
    #[test]
    fn b4_model_tools_edit_shape() {
        let enabled = vec![decl("read"), decl("bash"), decl("edit")];
        let agent = resolve_declarations(
            &AgentState {
                tools: None,
                model_tools: Some(ModelToolsFilter::Edit {
                    remove: vec!["bash".into()],
                    add: vec![],
                }),
                instructions: None,
            },
            enabled.clone(),
        );
        assert_eq!(agent.tools_names(), vec!["read", "edit"]);

        let with_add = resolve_declarations(
            &AgentState {
                tools: None,
                model_tools: Some(ModelToolsFilter::Edit {
                    remove: vec![],
                    add: vec!["edit".into()],
                }),
                instructions: None,
            },
            enabled,
        );
        // `edit` 不是 deferred → `add` 不装载它（它本来就在默认表里）。
        assert_eq!(with_add.tools_names(), vec!["read", "bash", "edit"]);
    }

    // ── deferred（票判据 3） ────────────────────────────────────────────

    /// `deferred: true` 的工具：装载前不提供给模型，仍在 `callable` 里；`deferred` 表列出它。
    #[test]
    fn b4_deferred_tool_is_hidden_until_loaded_but_always_callable() {
        let enabled = vec![
            decl("read"),
            decl("browser_open").with_deferred(true),
        ];
        let agent = resolve_declarations(&AgentState::default(), enabled.clone());
        assert_eq!(agent.tools_names(), vec!["read"], "装载前不给模型");
        assert_eq!(agent.deferred_names(), vec!["browser_open"]);
        assert_eq!(agent.callable_names(), vec!["read", "browser_open"], "其它工具随时可调");

        // 装载 = `modelTools` 的数组或 `add` 点名它。
        let loaded = resolve_declarations(
            &AgentState {
                tools: None,
                model_tools: Some(ModelToolsFilter::Edit {
                    remove: vec![],
                    add: vec!["browser_open".into()],
                }),
                instructions: None,
            },
            enabled.clone(),
        );
        assert_eq!(loaded.tools_names(), vec!["read", "browser_open"], "装载后跟在后面");
        assert!(loaded.deferred.is_empty(), "装载后不在 deferred 表里");

        let loaded_by_array = resolve_declarations(
            &state(&["read", "browser_open"], Some(ModelToolsFilter::Array(vec!["browser_open".into()]))),
            enabled,
        );
        assert_eq!(loaded_by_array.tools_names(), vec!["browser_open"]);
        assert!(loaded_by_array.deferred.is_empty());
    }

    // ── 注册表接线 + 声明面 ──────────────────────────────────────────────

    /// 注册表快照 → 三张表：同名后者胜、位置留在首次出现处。
    #[test]
    fn b4_resolve_from_registry_snapshot() {
        let registry = Registry::new(crate::harness::registry::builtin_tasks());
        registry
            .install(
                ExtensionSpec::new("core")
                    .with_tool(decl("read"))
                    .with_tool(decl("code").with_callers(Callers::model_only()))
                    .with_tool(decl("search").with_callers(Callers::tools_only()))
                    .with_tool(decl("browser").with_deferred(true)),
            )
            .expect("install core");
        registry
            .install(
                ExtensionSpec::new("overlay").with_tool(
                    decl("read").with_callers(Callers::tools_only()),
                ),
            )
            .expect("install overlay");
        let snapshot = registry.snapshot();
        let agent = resolve(&AgentState::default(), &snapshot, &["core".into(), "overlay".into()]);
        // overlay 的 `read` 是 tools-only 且**替换**了 core 的，位置不变。
        assert_eq!(agent.tools_names(), vec!["code"], "read 被替换成 tools-only");
        assert_eq!(
            agent.callable_names(),
            vec!["read", "search", "browser"],
            "code 是 model-only，嵌套调用解析不到它"
        );
        assert_eq!(agent.deferred_names(), vec!["browser"]);
    }

    /// `toToolDeclaration`：模型可见的声明里没有应用元数据。
    #[test]
    fn b4_tool_declaration_carries_no_app_metadata() {
        let declared = decl("browser").with_deferred(true).with_callers(Callers::tools_only());
        let declaration = to_tool_declaration(&declared, &schema("browser"));
        let value = serde_json::to_value(&declaration).expect("序列化");
        let keys: Vec<&str> = value
            .as_object()
            .expect("对象")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["name", "description", "parameters"], "只有 pi-ai Tool 的字段");
        assert!(value.get("callers").is_none());
        assert!(value.get("deferred").is_none());
        assert_eq!(value["name"], json!("browser"));
    }

    /// `pi.agent` 的解析：缺省、`null`、数组、`{remove}`、`{remove, add}`；未知字段忽略。
    #[test]
    fn b4_agent_state_parses_stored_choices() {
        assert_eq!(
            AgentState::from_json(&json!({})).unwrap(),
            AgentState::default()
        );
        assert_eq!(
            AgentState::from_json(&json!({ "tools": null, "modelTools": null, "skills": ["s"] })).unwrap(),
            AgentState::default(),
            "别的字段原样忽略（协议是哑的）"
        );
        let parsed = AgentState::from_json(&json!({
            "tools": { "remove": ["bash"] },
            "modelTools": { "remove": ["edit"], "add": ["browser"] },
        }))
        .unwrap();
        assert_eq!(parsed.tools, Some(ToolFilter::Remove(vec!["bash".into()])));
        assert_eq!(
            parsed.model_tools,
            Some(ModelToolsFilter::Edit {
                remove: vec!["edit".into()],
                add: vec!["browser".into()],
            })
        );
        let bad = AgentState::from_json(&json!({ "tools": "read" }));
        assert!(bad.is_err(), "认不出的形状 = 错（本地文档 fail-fast）");
    }

    /// `#160 D1`：`pi.agent.instructions` 的解析 —— 缺席 / `null` = 没设，串 = 设了
    /// （空串也算设了），别的形状是错。
    #[test]
    fn d160_agent_state_parses_instructions() {
        assert_eq!(AgentState::from_json(&json!({})).unwrap().instructions, None);
        assert_eq!(
            AgentState::from_json(&json!({ "instructions": null })).unwrap().instructions,
            None
        );
        assert_eq!(
            AgentState::from_json(&json!({ "instructions": "Be terse." })).unwrap().instructions,
            Some("Be terse.".to_string())
        );
        assert_eq!(
            AgentState::from_json(&json!({ "instructions": "" })).unwrap().instructions,
            Some(String::new()),
            "空串是「设成空」，不是「没设」"
        );
        for bad in [json!(3), json!(["x"]), json!({ "text": "x" }), json!(true)] {
            let error = AgentState::from_json(&json!({ "instructions": bad.clone() }))
                .unwrap_err();
            assert!(error.contains("instructions"), "{error}");
        }
    }

    /// `callers` 的声明面解析：未知名字报错、重复去重、不写 = both。
    #[test]
    fn b4_callers_parse() {
        assert_eq!(
            Callers::parse_names(["tools"]).unwrap(),
            Callers::tools_only()
        );
        assert_eq!(
            Callers::parse_names(["model", "tools", "model"]).unwrap(),
            Callers::from_list([Caller::Model, Caller::Tools])
        );
        assert!(Callers::parse_names(["codemode"]).is_err());
        assert_eq!(
            Callers::parse(None).unwrap(),
            Callers::both(),
            "不写 = 两者都行"
        );
        assert_eq!(
            Callers::parse(Some(&json!([]))).unwrap(),
            Callers::from_list([]),
            "空数组 = 谁都不能调"
        );
    }

    /// 诊断用的 `callers_of` 是纯投影。
    #[test]
    fn b4_callers_of_is_a_projection() {
        let declared = decl("x").with_callers(Callers::tools_only());
        assert_eq!(callers_of(&declared), Callers::tools_only());
    }
}
