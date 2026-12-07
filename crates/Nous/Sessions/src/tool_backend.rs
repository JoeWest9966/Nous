//! #160 A：**生产 `ToolBackend`** —— 内置工具与进程外扩展共用 `pi.tool` 任务语义。
//!
//! 它是 `pi-durable` 那张 [`ToolBackend`] JSON 面在 Sessions 层的实现：
//!
//! - `resolve` / `replay`：内置目录（[`ToolSet`]）+ 扩展注册表（`library_extend::Runtime`）
//!   的声明面；两边都没有 = `tool_unavailable`。
//! - `execute`：内置工具走 `AgentTool::execute`（进度经 [`ToolSlotPublisher`] 节流进
//!   `pi.live`，终局 flush 在返回前做完）；扩展工具走 `call_tool_resumed`（唤醒原因与
//!   park checkpoint 进帧，`park` 映射 [`ToolRun::Park`]，由宿主的任务层落库）。
//! - `cancel`：扩展工具走同一条 host→ext 管道的 `cancel`；内置工具没有外部工作可清。
//! - `callable`：`conversation.agent()` 的 `agent.callable`（工具之间能调谁）。
//!
//! 它不负责：gate 链（`beforeTool` / `afterTool` 在任务机器里，经 `ToolHookRegistry`）、
//! park / wake / replay / abort 的状态机（同在任务机器）、结果 entry 与槽收尾（提交点）。

use std::sync::Arc;

use async_trait::async_trait;
use pi_durable::harness::registry::ToolDecl;
use pi_durable::session::Session;
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::tool::{
    ResolvedTool, ToolBackend, ToolExecutionResult, ToolRun, ToolRunRequest,
};
use pi_durable::Id;
use serde_json::Value;

use crate::generation_backend::ToolSlotPublisher;
use crate::turn::{abort_token, CallMaterials, TurnRuntime};

/// 生产工具后端：一轮一个（带 live / conversation）。
pub struct SessionToolBackend {
    session: Arc<Session>,
    runtime: TurnRuntime,
    /// 每调用环境工厂（`HarnessOptions.env`）；`None` = 用装配时的固定表。
    materials: Option<Arc<dyn CallMaterials>>,
    live: Id,
    conversation: Id,
    /// 嵌套解析面（`agent.callable`）：构造时从 `conversation.agent()` 解析。
    callable: Vec<ToolDecl>,
    /// 进程外扩展运行时：有它，扩展工具的 execute 接 `call_tool_resumed`（A2）。
    ext: Option<Arc<library_extend::Runtime>>,
    /// 多库（#176）：这一轮属于哪个库 —— 扩展工具调用的审计写回本库提交线。
    db_id: Option<String>,
}

impl SessionToolBackend {
    /// 构造：`callable` 由调用方（turn 驱动器）在构造前用 `conversation.agent()` 解好 ——
    /// 这一层的解析面与 `tools_schema` 用同一个 `agent()`。
    pub fn new(
        session: Arc<Session>,
        runtime: TurnRuntime,
        materials: Option<Arc<dyn CallMaterials>>,
        live: Id,
        conversation: Id,
        callable: Vec<ToolDecl>,
        ext: Option<Arc<library_extend::Runtime>>,
    ) -> Self {
        Self {
            session,
            runtime,
            materials,
            live,
            conversation,
            callable,
            ext,
            db_id: None,
        }
    }

    /// 多库（#176）：把本轮所属库交给扩展工具调用（审计写本库）。
    pub fn with_db(mut self, db_id: Option<String>) -> Self {
        self.db_id = db_id;
        self
    }

    /// 内置目录的声明（缺省声明的补 `ToolDecl::new`）。
    fn decl_of(&self, name: &str) -> Option<ToolDecl> {
        self.runtime
            .tools
            .declarations()
            .into_iter()
            .find(|decl| decl.name == name)
    }

    /// 这次调用要用的内置工具表：装了 `CallMaterials` 就每次执行前现造环境；否则固定表。
    fn call_tools(&self) -> Result<std::collections::BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>>, String> {
        match &self.materials {
            Some(materials) => match materials.build(self.conversation, None)? {
                Some(setup) => Ok(setup.tools),
                None => Err("没有执行环境（HarnessOptions.env 返回 None）".to_string()),
            },
            None => Ok(self.runtime.tools.to_map()),
        }
    }

    /// 扩展名下挂了这个工具名的扩展（装载序）。
    fn ext_owner(&self, name: &str) -> Option<Arc<library_extend::Runtime>> {
        let ext = self.ext.as_ref()?;
        let found = ext
            .registry()
            .snapshot()
            .tools()
            .into_iter()
            .any(|(_, decl)| decl.name == name);
        found.then(|| ext.clone())
    }

    /// 一次扩展工具调用（A2：`call_tool_resumed`，唤醒 / park checkpoint 进帧）。
    fn execute_extension(
        &self,
        ext: &Arc<library_extend::Runtime>,
        request: &ToolRunRequest,
    ) -> Result<ToolRun, String> {
        // durable 调用身份：任务机器的幂等键（`tool-<taskId>`）派生的 id —— 同一任务重放
        // 时扩展侧扫库命中既有结果，不重复外部副作用。
        let durable_id = request
            .idempotency_key
            .strip_prefix("tool-")
            .and_then(|id| id.parse::<u64>().ok());
        let owner = self.extension_name(ext, &request.tool);
        let outcome = ext
            .call_tool_resumed_in_db(
                &owner,
                &request.tool,
                request.arguments.clone(),
                self.db_id.as_deref(),
                self.conversation,
                durable_id,
                request.wake.clone(),
                request.checkpoint.clone(),
            )
            .map_err(|error| error.to_string())?;
        // park：扩展没有结果、没有提交 —— checkpoint 由宿主的任务层落库（B3 #140）。
        if let Some(park) = outcome.park {
            return Ok(ToolRun::Park {
                park,
                details: None,
                diagnostics: None,
            });
        }
        if outcome.cancelled {
            return Ok(ToolRun::Result(ToolExecutionResult::error(format!(
                "Tool {} was cancelled",
                request.tool
            ))));
        }
        Ok(ToolRun::Result(ToolExecutionResult::text(
            outcome.result_text.clone(),
        )))
    }

    /// 这个工具挂在哪个扩展名下（按装载序找第一个）。
    fn extension_name(&self, ext: &Arc<library_extend::Runtime>, tool: &str) -> String {
        ext.registry()
            .snapshot()
            .tools()
            .into_iter()
            .find(|(_, decl)| decl.name == tool)
            .map(|(owner, _)| owner.name().to_string())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ToolBackend for SessionToolBackend {
    fn replay(&self, tool: &str) -> Replay {
        self.decl_of(tool)
            .map(|decl| decl.replay)
            .unwrap_or(Replay::Unsafe)
    }

    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        let replay = self.replay(name);
        Some(ResolvedTool {
            name: name.to_string(),
            replay,
        })
        // 注意：解析「认得名字」就过 —— 真正的执行面（env / 进程）在 execute 里现造；
        // 名下没有实现（内置表没有、扩展也没挂）在 execute 报错，由任务机器结算 tool_error。
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        // 扩展工具：进程外执行，接 #159② 的帧协议（wake / checkpoint / park）。
        if let Some(ext) = self.ext_owner(&request.tool) {
            return self.execute_extension(&ext, &request);
        }
        // 内置工具：每调用环境（B5 #142）+ 进度发布器（D4 #153 的节流纪律）。
        let tools = self.call_tools()?;
        let Some(tool) = tools.get(&request.tool) else {
            return Err(format!("unknown tool: {}", request.tool));
        };
        let publisher = ToolSlotPublisher::new(
            self.live,
            self.session.clone(),
            self.runtime.clock.clone(),
            request.call_id.clone(),
        );
        let executed = tool
            .execute(
                &request.call_id,
                request.arguments.clone(),
                abort_token(&self.session),
                publisher.on_update(),
            )
            .await;
        // 终局 flush：在结果提交之前把最后一截输出落进槽。
        publisher.stop_and_flush().await;
        let result = executed.map_err(|error| error.to_string())?;
        let content = serde_json::to_value(&result.content)
            .map_err(|error| format!("tool content is not serializable: {error}"))?;
        let mut mapped = ToolExecutionResult {
            content,
            is_error: false,
            details: (!result.details.is_null()).then(|| result.details.clone()),
            diagnostics: None,
            structured_output: None,
            usage: None,
            control: None,
        };
        // 工具自报的 usage（spec §8.4）：随结果进 entry 与 `pi.usage.tools`（同一提交）。
        if let Some(usage) = &result.usage {
            if let Ok(usage) = serde_json::to_value(usage) {
                mapped = mapped.with_usage(usage);
            }
        }
        // `AgentToolResult.terminate` → `control.terminate`（spec §8.5）。
        if result.terminate {
            mapped = mapped.with_control(serde_json::json!({ "terminate": true }));
        }
        Ok(ToolRun::Result(mapped))
    }

    async fn cancel(&self, tool: &str, _arguments: &Value, _checkpoint: Option<Value>) -> Result<(), String> {
        // 扩展工具：走同一条 host→ext 管道（帧协议的 cancel）。
        if let Some(ext) = self.ext_owner(tool) {
            let name = self.extension_name(&ext, tool);
            let _ = ext.cancel(&name, 0);
        }
        // 内置工具没有「park 期间的外部工作」可清（进程退出即结束）。
        Ok(())
    }

    fn callable(&self, _conversation: Id) -> Option<Vec<ToolDecl>> {
        Some(self.callable.clone())
    }
}
