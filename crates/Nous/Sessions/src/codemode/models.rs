//! #161 阶段 4（p4a）：`models.*` 的**内部工具**（上游 `createModelTools()` 的 Rust 侧）。
//!
//! 上游把脚本的 `models.classify()` / `models.generateImages()` 呈现成两个内部工具
//! （票 §4.9）：`callers: ["tools"]`（模型永远看不见）、隐藏声明（不进 `tools` /
//! `ALL_TOOLS` / 搜索面），每次调用是独立的嵌套 `pi.tool` 任务（自己的 live 槽、abort、
//! usage 与 replay policy）。`models.getModelsOfType` 这类 catalog 函数是**宿主 global**，
//! 不进工具表。
//!
//! ## 本仓的诚实边界（票 §4.9「provider 不支持返回真实错误，不伪造」）
//!
//! Rust 侧还没有 `Models` 目录 API：`pi_ai::Provider` 只按 id 提供 chat 模型，没有
//! chat / image / classifier 的类型位，也没有按模型类型解析 auth 的入口。所以这两个内部
//! 工具在这里**注册声明面**（名字、schema、权限、隐藏位），执行时返回**真实工具错误**
//! `unsupported_capability` —— 不伪造 `structuredOutput`、不落空的 nested 任务。
//! 宿主侧（`prototype/codemode/host/models.mjs`）在没有 catalog 时同样在起调用之前拒绝，
//! 两边一致。接真 catalog 是「`pi_ai` 出 Models 面」之后的事，不在本票里假装做到。
//!
//! ## 并发上限
//!
//! 上游最多 4 个在飞模型调用（`MAX_CONCURRENT_MODEL_CALLS`），第 5 个起等。宿主侧负责
//! 把等待的调用标成 `waiting`；**启动方**（Rust 驱动）负责真的别同时放跑超过 4 条：
//! [`crate::codemode::gate::CodemodeReleaseGate`] 在预留 owned nested 之前数同一 owner
//! 下 `running` 的模型调用，到顶就 `Defer`（保持 pending，不 abort、不丢弃）。

use std::sync::Arc;

use async_trait::async_trait;
use pi_ai::types::Schema;
use pi_durable::harness::registry::{Callers, ToolDecl};
use serde_json::{json, Value};

use crate::tool_set::ToolSet;

/// 内部工具名的保留前缀（上游 `CODEMODE_INTERNAL_PREFIX`）。
pub const INTERNAL_PREFIX: &str = "pi.codemode.";
/// `models.classify()` 背后的内部工具。
pub const CLASSIFY_TOOL: &str = "pi.codemode.models.classify";
/// `models.generateImages()` 背后的内部工具。
pub const GENERATE_IMAGES_TOOL: &str = "pi.codemode.models.generateImages";
/// 一次脚本最多同时在飞的模型调用（上游 `MAX_CONCURRENT_MODEL_CALLS`）。
pub const MAX_CONCURRENT_MODEL_CALLS: usize = 4;

/// 是不是 Code Mode 的模型内部工具（`pi.codemode.models.*`）。
pub fn is_model_tool(name: &str) -> bool {
    name == CLASSIFY_TOOL || name == GENERATE_IMAGES_TOOL
}

/// 模型调用的参数 schema（上游 `ModelCallParameters = obj({ model, context }, { open: true })`）。
fn parameters() -> Schema {
    Schema::new(json!({
        "type": "object",
        "properties": {
            "model": {
                "type": "object",
                "description": "The model by provider and id ({ provider, id }); script-supplied headers/baseUrl are dropped.",
            },
            "context": {
                "type": "object",
                "description": "The call context (classifier questions / image input blocks).",
            },
        },
        "required": ["model", "context"],
        "additionalProperties": true,
    }))
}

/// 一个模型内部工具的声明面（`callers:["tools"]`、隐藏、结构化输出）。
pub fn declaration(name: &str) -> ToolDecl {
    ToolDecl::new(name)
        .with_callers(Callers::tools_only())
        .with_hidden(true)
        .with_structured(true)
        .with_description(match name {
            CLASSIFY_TOOL => "models.classify() of code mode scripts.",
            GENERATE_IMAGES_TOOL => "models.generateImages() of code mode scripts.",
            _ => "models.* of code mode scripts.",
        })
        .with_namespace("models")
        .with_input_schema(parameters().into_value())
        .with_replay(pi_durable::tasks::effect::Replay::Unsafe)
}

/// 一个模型内部工具的实现：声明面在，能力不在 —— 返回真实工具错误，绝不伪造结果。
pub struct ModelCallTool {
    schema: pi_ai::Tool,
}

impl ModelCallTool {
    pub fn arc(name: &str) -> Arc<dyn pi_ai::tool::AgentTool> {
        Arc::new(Self {
            schema: pi_ai::Tool {
                name: name.to_string(),
                description: declaration(name)
                    .description
                    .unwrap_or_default(),
                parameters: parameters(),
                constrained_sampling: None,
            },
        })
    }
}

/// 真实错误文本（诊断里带 `unsupported_capability`，不写成成功）。
pub fn unsupported_message(name: &str) -> String {
    format!(
        "{name}: unsupported_capability: this build has no model-type catalog for code mode \
         (classifier/image), so the call was not sent to any provider and produced no result"
    )
}

#[async_trait]
impl pi_ai::tool::AgentTool for ModelCallTool {
    fn schema(&self) -> &pi_ai::Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        &self.schema.name
    }

    async fn execute(
        &self,
        _id: &str,
        _params: Value,
        _signal: tokio_util::sync::CancellationToken,
        _on_update: Arc<dyn Fn(pi_ai::tool::ToolResultPartial) + Send + Sync>,
    ) -> Result<pi_ai::tool::AgentToolResult, pi_ai::tool::AgentError> {
        Err(pi_ai::tool::AgentError::tool(unsupported_message(
            &self.schema.name,
        )))
    }
}

/// 把两个内部工具装进工具目录（生产组装根在开 Code Mode 时调一次）。
///
/// 声明面是 `callers:["tools"]` + hidden，所以模型面看不见它们；`agent.callable` 能解析到
/// 它们（Code Mode 的嵌套调用要这个名字），codemode 工具面里带 `hidden:true` 交给宿主，
/// 宿主据此不把它们列进 `tools` / `ALL_TOOLS` / 搜索面。
pub fn register(set: &mut ToolSet) {
    for name in [CLASSIFY_TOOL, GENERATE_IMAGES_TOOL] {
        set.insert_declared(name, ModelCallTool::arc(name), declaration(name));
    }
}

/// 同一 owner（发起 codemode 的那个任务）名下 **running** 的模型调用数。
///
/// 计数只看落库事实（`TaskRecord`），不用内存计数器 —— 崩溃重开后这条上限照样成立。
/// 入参是 `storage.tasks(conversation)` 读到的原样记录。
pub fn model_calls_in_flight(tasks: &[Value], owner: i64) -> usize {
    tasks
        .iter()
        .filter(|task| task.get("owner").and_then(Value::as_i64) == Some(owner))
        .filter(|task| {
            task.get("state")
                .and_then(|state| state.get("status"))
                .and_then(Value::as_str)
                == Some("running")
        })
        .filter(|task| {
            task.get("input")
                .and_then(|input| input.get("tool"))
                .and_then(Value::as_str)
                .is_some_and(is_model_tool)
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(owner: i64, tool: &str, status: &str) -> Value {
        json!({
            "id": 1,
            "owner": owner,
            "state": { "status": status },
            "input": { "tool": tool },
        })
    }

    #[test]
    fn c161_p4a_model_calls_in_flight_counts_only_running_model_calls_of_the_owner() {
        let tasks = vec![
            task(7, CLASSIFY_TOOL, "running"),
            task(7, GENERATE_IMAGES_TOOL, "running"),
            task(7, CLASSIFY_TOOL, "pending"),
            task(7, "echo", "running"),
            task(8, CLASSIFY_TOOL, "running"),
        ];
        assert_eq!(model_calls_in_flight(&tasks, 7), 2);
        assert_eq!(model_calls_in_flight(&tasks, 8), 1);
        assert_eq!(model_calls_in_flight(&tasks, 9), 0);
    }

    #[test]
    fn c161_p4a_model_tools_are_tools_only_and_hidden() {
        for name in [CLASSIFY_TOOL, GENERATE_IMAGES_TOOL] {
            let decl = declaration(name);
            assert!(decl.tools_callable(), "{name} 必须能被工具调用");
            assert!(!decl.model_callable(), "{name} 不许出现在模型工具面");
            assert!(decl.hidden, "{name} 是内部工具（隐藏声明）");
            assert!(decl.structured, "{name} 声明了 structuredOutput");
            assert_eq!(decl.namespace.as_deref(), Some("models"));
            assert!(decl.input_schema.is_some());
        }
    }

    #[test]
    fn c161_p4a_register_hides_models_tools_from_the_model_but_not_from_tools() {
        let mut set = ToolSet::new();
        register(&mut set);
        let decls = set.declarations();
        let names: Vec<&str> = decls.iter().map(|decl| decl.name.as_str()).collect();
        assert!(names.contains(&CLASSIFY_TOOL));
        assert!(names.contains(&GENERATE_IMAGES_TOOL));
        for decl in &decls {
            // 目录里只有这两个；模型面必须一个都没有，工具面必须都在。
            assert!(!decl.model_callable());
            assert!(decl.tools_callable());
        }
    }
}
