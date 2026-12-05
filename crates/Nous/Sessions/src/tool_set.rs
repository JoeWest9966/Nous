//! 宿主交给一轮的**工具目录**：工具实现 + 声明面（spec §7.3 的 `callers` / `deferred`）。
//!
//! 为什么单独一个模块：`turn.rs` 切成 `pi.generation` 薄壳之后（#158）不再碰工具表，工具表只在
//! `generation_backend`（给模型的 schema、执行工具）与本模块（解析）之间流动。

use std::collections::BTreeMap;
use std::sync::Arc;

use pi_ai::tool::AgentTool;
use pi_durable::harness::agent::{Agent, AgentState};
use pi_durable::harness::registry::ToolDecl;

/// 宿主交给一轮的**工具目录**：工具实现 + 声明面（spec §7.3 的 `callers` / `deferred`）。
///
/// 为什么实现与声明分开放：`Arc<dyn AgentTool>` 只有 pi-ai 的 schema，`callers` / `deferred`
/// 是应用元数据（`nous.json` / 扩展握手给的），模型永远不该看见它们。目录把它们配起来，
/// [`resolve`](Self::resolve) 再把「这一轮给模型什么、嵌套调用能解析什么」算成三张表。
#[derive(Clone, Default)]
pub struct ToolSet {
    tools: BTreeMap<String, Arc<dyn AgentTool>>,
    declarations: BTreeMap<String, ToolDecl>,
}

impl ToolSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// 装一个工具，声明取缺省（`callers` = 两者都行、不 `deferred`）。
    pub fn insert(&mut self, name: impl Into<String>, tool: Arc<dyn AgentTool>) {
        self.insert_declared(name, tool, ToolDecl::new(""));
    }

    /// 装一个工具，连同它的声明（`callers` / `deferred`）。声明里的 `name` 会被工具名覆盖。
    pub fn insert_declared(
        &mut self,
        name: impl Into<String>,
        tool: Arc<dyn AgentTool>,
        mut decl: ToolDecl,
    ) {
        let name = name.into();
        decl.name = name.clone();
        self.declarations.insert(name.clone(), decl);
        self.tools.insert(name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        self.tools.get(name).cloned()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 目录里的工具名（按名字序）。装配点用它填 `plugin` / `tool_names` 这类清单。
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// 实现表的副本（没有每调用环境时，一轮直接用目录里的工具跑）。
    pub fn to_map(&self) -> BTreeMap<String, Arc<dyn AgentTool>> {
        self.tools.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// 目录里的全部声明，按名字序（缺省声明的补上 `ToolDecl::new`）。
    ///
    /// #161 阶段 4（p4a）：声明里的 `description` / `input_schema` 从工具本体的 schema 补上
    /// —— 声明段渲染 TypeScript 签名要用它，而调用方（`nous.json` / 扩展握手）不一定写。
    /// 显式写过的不覆盖（清单是权威，工具 schema 只是缺省来源）。
    pub fn declarations(&self) -> Vec<ToolDecl> {
        self.tools
            .keys()
            .map(|name| {
                let mut decl = self
                    .declarations
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| ToolDecl::new(name.clone()));
                if let Some(tool) = self.tools.get(name) {
                    let schema = tool.schema();
                    if decl.description.is_none() && !schema.description.is_empty() {
                        decl.description = Some(schema.description.clone());
                    }
                    if decl.input_schema.is_none() && !schema.parameters.is_empty() {
                        decl.input_schema = Some(schema.parameters.as_value().clone());
                    }
                }
                decl
            })
            .collect()
    }

    /// `conversation.agent()` 的工具面：存储选择 × 目录 → 三张表。
    pub fn resolve(&self, state: &AgentState) -> Agent {
        pi_durable::harness::agent::resolve_declarations(state, self.declarations())
    }

    /// 嵌套调用（`executeTool()`）的解析面（`agent.callable`）：生产 `ToolBackend::callable`
    /// 就是拿它回答「这条会话里工具之间能调谁」。
    pub fn callable_for(&self, state: &AgentState) -> Vec<ToolDecl> {
        self.resolve(state).callable
    }
}

impl From<BTreeMap<String, Arc<dyn AgentTool>>> for ToolSet {
    fn from(tools: BTreeMap<String, Arc<dyn AgentTool>>) -> Self {
        let mut set = Self::new();
        for (name, tool) in tools {
            set.insert(name, tool);
        }
        set
    }
}
