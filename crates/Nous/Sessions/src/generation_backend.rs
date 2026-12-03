//! `GenerationBackend` 的真 provider 适配器（票 #136 / A3 的生产侧）。
//!
//! `pi-durable` 的 `pi.generation` 任务只认识 JSON 面；这里把它落到 [`TurnRuntime`] 的 provider /
//! 工具 / 时钟上：`stream` 走 `generation::stream_response`（于是 partial 仍然节流落 `pi.live`，
//! #113 的断点不变），`execute_tool` 走装配时那张工具表。
//!
//! 这是把「生成 = 任务定义」接到生产 provider 的唯一一处转译。它**不**改 `HarnessTurnDriver::run`
//! 的现有路径（那条仍在用 `turn.rs` 的手写循环）；把它接进 `run` 等 A4（工具任务）/ C4（hook）/
//! D1（inbox）落齐后一并做，理由见 `docs/decisions.md`。

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use pi_ai::provider::SimpleStreamOptions;
use pi_ai::tool::AgentTool;
use pi_ai::{Content, Context, Message, Model};
use pi_durable::harness::generation::{self, StreamRequest};
use pi_durable::session::Session;
use pi_durable::tasks::generation::{GenerationBackend, ToolExecution};
use pi_durable::Id;
use serde_json::{json, Value};

use crate::turn::{abort_token, TurnRuntime};

/// 把 [`TurnRuntime`] 包成 [`GenerationBackend`]。一次 run 一个（带 live / attempt / prefill）。
pub struct ProviderBackend {
    session: Arc<Session>,
    runtime: TurnRuntime,
    model: Model,
    live: Id,
    conversation: Id,
    attempt: u64,
    interval_ms: u64,
    prefill: Option<String>,
    /// 起轮前注入的系统段（`TurnRequest.context`，尚未落成 entry）。
    extra_messages: Vec<Message>,
    max_turns: Option<u64>,
}

impl ProviderBackend {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session: Arc<Session>,
        runtime: TurnRuntime,
        model: Model,
        live: Id,
        conversation: Id,
        attempt: u64,
        interval_ms: u64,
        prefill: Option<String>,
        extra_messages: Vec<Message>,
        max_turns: Option<u64>,
    ) -> Self {
        Self {
            session,
            runtime,
            model,
            live,
            conversation,
            attempt,
            interval_ms,
            prefill,
            extra_messages,
            max_turns,
        }
    }

    /// 模型可见的工具表（spec §2.2 / §7.3）：存储选择（`pi.agent`）收窄之后的 `agent.tools`。
    /// 声明只留 pi-ai `Tool` 的字段（`toToolDeclaration`），应用元数据不进转录。
    async fn tools_schema(&self) -> Result<Vec<pi_ai::Tool>, String> {
        let state = pi_durable::session::commands::agent_state(&self.session, self.conversation)
            .await
            .map_err(|error| error.to_string())?;
        let agent = self.runtime.tools.resolve(&state);
        Ok(agent
            .tools
            .iter()
            .filter_map(|decl| {
                self.runtime
                    .tools
                    .get(&decl.name)
                    .map(|tool| pi_durable::harness::agent::to_tool_declaration(decl, tool.schema()))
            })
            .collect())
    }

    fn tools(&self) -> BTreeMap<String, Arc<dyn AgentTool>> {
        self.runtime.tools.to_map()
    }
}

#[async_trait]
impl GenerationBackend for ProviderBackend {
    fn resolve_model(&self, _model: &Value) -> Option<Value> {
        Some(json!({ "provider": self.model.provider, "modelId": self.model.id }))
    }

    async fn stream(
        &self,
        _model: &Value,
        messages: Vec<Value>,
        prefill: Option<String>,
    ) -> Result<Value, String> {
        let mut context = Context::new(self.extra_messages.clone());
        for message in messages {
            if let Ok(message) = serde_json::from_value::<Message>(message) {
                context.messages.push(message);
            }
        }
        context.tools = self.tools_schema().await?;
        let opts = SimpleStreamOptions::new().with_signal(abort_token(&self.session));
        let stream = self
            .runtime
            .providers
            .stream_simple(&self.model, &context, &opts)
            .await;
        let request = StreamRequest {
            live: self.live,
            conversation: self.conversation,
            attempt: self.attempt,
            interval_ms: self.interval_ms.max(1),
            prefill: prefill.or_else(|| self.prefill.clone()),
        };
        let assistant = generation::stream_response(
            &self.session,
            &request,
            stream,
            None,
            self.runtime.clock.clone(),
        )
        .await
        .map_err(|error| error.to_string())?;
        serde_json::to_value(&assistant).map_err(|error| error.to_string())
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        // A3 未接真实 deferred（provider 侧 long-poll 由后续票接）；显式失败，不假装。
        Err("deferred responses are not wired for the provider backend yet".to_string())
    }

    async fn execute_tool(&self, name: &str, arguments: Value) -> ToolExecution {
        let tools = self.tools();
        let Some(tool) = tools.get(name) else {
            return ToolExecution::error(format!("unknown tool: {name}"));
        };
        match tool
            .execute(
                &format!("call-{name}"),
                arguments,
                abort_token(&self.session),
                Arc::new(|_| {}),
            )
            .await
        {
            Ok(result) => {
                let terminate = result.terminate;
                let text = result
                    .into_content()
                    .into_iter()
                    .filter_map(|block| match block {
                        Content::Text(text) => Some(text.text),
                        _ => None,
                    })
                    .collect::<String>();
                let mut execution = ToolExecution::text(text);
                // `AgentToolResult.terminate` 映射到 `control.terminate`（spec §8.5）。handoff 由
                // 扩展工具在 C4 的 `control` 通道里给；当前 `AgentToolResult` 没有那个字段。
                if terminate {
                    execution = execution.with_control(
                        pi_durable::tasks::generation::ToolControl {
                            terminate: Some(true),
                            ..Default::default()
                        },
                    );
                }
                execution
            }
            Err(error) => ToolExecution::error(error.to_string()),
        }
    }

    fn max_turns(&self) -> Option<u64> {
        self.max_turns
    }

    fn partial_interval_ms(&self) -> u64 {
        self.interval_ms
    }
}
