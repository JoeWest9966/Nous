//! **`pi.tool` 任务定义**：`call` / `execute` 两个 phase，`beforeTool` / `afterTool` 链与 gate
//! park（spec §8.4 Tool + §7.2 Hooks/Gates，票 #146 / C3）。
//!
//! 上游 `defineTask` 的 `pi.tool`（version 4）在 `call` 里一次做完
//! `resolve → repair → validate → beforeTool 链 → 再 validate → intent → execute → afterTool → 落结果`，
//! 因为「解析与结算不能被拆开」。`execute` 只由**恢复**到达（replay 规则）；`parked` 归 B3 #140。
//! 本文件只落 `call` / `execute` 与 abort；`parked`（工具内部 park）不在 C3 边界内。
//!
//! ## Gate（本票的核心）
//!
//! `beforeTool` 返回 `sleep(GateSleep)` 时，`call` 把任务**提交为 `sleeping`**、checkpoint 仍是
//! `{phase:"call"}`、槽位 `sleeping`；**每次 wake 在 intent 之前从顶部重跑整个 phase**：重新解析 →
//! 校验 → 每条 `beforeTool`（按扩展序）→ 再校验。只有整轮 pass 无 block 无 sleep 才提交 intent
//! 并执行；**intent 落库后 `beforeTool` 永不再跑**。
//!
//! 已等的 key、跨 wake 稳定的 deadline 都靠 hook 自己的 `api.read_signal()` / `api.memo()`
//! （memo first-writer-wins，deadline 首次 pass 写下后复用）。
//!
//! ## afterTool 吃每一个结果
//!
//! `call` 拒绝（tool_unavailable / invalid / blocked / invalid_park）与 `execute` 的
//! interrupted / restart_limit / abort 都会构造一条 Harness 错误结果，**同样过 `afterTool` 链**
//! （按 diagnostic `code` 区分）。过了 `restartLimit` 之后链不再跑（[`limit::after_tool_runs`]）。
//!
//! ## hook 没有 commit 权
//!
//! hook 只回答 [`Decision`]；本任务在 phase 边界 commit。hook 的外部副作用必须按任务派生的键
//! 幂等（随 phase 重跑），预留的资源由 `afterTool` 在结果里释放。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::session::tasks::{ToolExecOutput, ToolFinishPlan, ToolOutcome};
use crate::tasks::effect::{self, ToolResultEntry};
use crate::tasks::{limit, state};
use crate::types::{AbortReason, TaskRecord};
use crate::Id;

use super::defs::{AbortHandler, FnAbort, FnPhase, HandlerFut, PhaseHandler, StaticRegistry, TaskRegistry, TaskSpec};
use super::hooks::{
    hook_snapshot, run_after_chain, run_before_chain, Decision, GateSleep, HookApi, HookError,
    ToolCall, ToolHook, ToolHookRegistry,
};
use super::runtime::TaskRuntime;
use super::signals::{SignalState, SignalToken};
use super::state::NextState;

/// `pi.tool` 的模型发起调用输入。真实生产从 assistant entry 读；判据直接放进 `input`。
///
/// ```json
/// { "callId": "call-1", "name": "bash", "arguments": { "command": "rm -rf /" }, "replay": "safe" }
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct ToolTaskInput {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub replay: effect::Replay,
}

impl ToolTaskInput {
    pub fn new(
        call_id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
        replay: effect::Replay,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            arguments,
            replay,
        }
    }

    /// 从任务 `input` 读。缺 `callId` / `name` 直接报错（坏数据，不静默）。
    pub fn from_record(task: &TaskRecord) -> Result<Self, String> {
        let input = &task.input;
        let call_id = input
            .get("callId")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("pi.tool {} input has no callId: {input}", task.id))?
            .to_string();
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("pi.tool {} input has no name: {input}", task.id))?
            .to_string();
        let arguments = input.get("arguments").cloned().unwrap_or(Value::Null);
        let replay = input
            .get("replay")
            .and_then(Value::as_str)
            .and_then(effect::Replay::parse)
            .unwrap_or(effect::Replay::Unsafe);
        Ok(Self {
            call_id,
            name,
            arguments,
            replay,
        })
    }

    pub fn to_input(&self) -> Value {
        json!({
            "callId": self.call_id,
            "name": self.name,
            "arguments": self.arguments,
            "replay": self.replay.as_str(),
        })
    }
}

/// 一次解析到的工具：名字 + 重放策略（上游 `ToolRegistration` 的最小子集）。
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTool {
    pub name: String,
    pub replay: effect::Replay,
}

/// 工具后端：解析 / 校验（含 repair）/ 执行。生产侧接到真工具表；判据用假实现。
#[async_trait]
pub trait ToolBackend: Send + Sync {
    /// 按名解析工具。`None` = `tool_unavailable`。
    fn resolve(&self, name: &str) -> Option<ResolvedTool>;
    /// 校验（可先 repair）参数，返回最终实参或给模型看的错误文本。
    fn validate(&self, tool: &ResolvedTool, arguments: &Value) -> Result<Value, String>;
    /// 执行一次。`idempotency_key` 由任务派生，重放同一调用靠它去重（spec §5.2）。
    async fn execute(
        &self,
        tool: &ResolvedTool,
        call_id: &str,
        arguments: Value,
        idempotency_key: &str,
    ) -> Result<ToolExecOutput, String>;
}

/// 把 [`TaskRuntime`] 包成 hook 的 [`HookApi`]。
struct RuntimeHookApi<'a> {
    rt: &'a TaskRuntime,
}

#[async_trait]
impl HookApi for RuntimeHookApi<'_> {
    fn task_id(&self) -> Id {
        self.rt.task_id()
    }
    fn conversation_id(&self) -> Id {
        self.rt.conversation_id()
    }
    fn now_ms(&self) -> i64 {
        self.rt.now_ms()
    }
    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
    ) -> Result<Option<SignalState>, String> {
        self.rt.read_signal(token, key).await.map_err(|e| e.to_string())
    }
    async fn memo(&self, name: &str, candidate: Value) -> Result<Value, String> {
        self.rt.memo(name, candidate).await.map_err(|e| e.to_string())
    }
    async fn read_memo(&self, name: &str) -> Result<Option<Value>, String> {
        self.rt.read_memo(name).await.map_err(|e| e.to_string())
    }
    async fn snapshot(&self) -> Result<Value, String> {
        Ok(hook_snapshot(
            self.rt.task_id(),
            self.rt.conversation_id(),
            self.rt.now_ms(),
        ))
    }
}

fn snapshot_of(rt: &TaskRuntime) -> Value {
    hook_snapshot(rt.task_id(), rt.conversation_id(), rt.now_ms())
}

fn idempotency_key(task: &TaskRecord, call_id: &str) -> String {
    format!("pi.tool:{}:{}", task.id, call_id)
}

/// 一条 Harness 自己写的错误结果（`tool_unavailable` / `invalid` / `blocked` / `invalid_park` …），
/// 带 diagnostic code（spec §7.3 ToolDiagnostic）。
fn harness_error_result(call: &ToolCall, code: &str, message: impl Into<String>) -> ToolResultEntry {
    let message = message.into();
    let mut result = ToolResultEntry::error(call.call_id.clone(), call.name.clone(), message.clone());
    result.diagnostics = Some(json!([{
        "severity": "error",
        "message": message,
        "code": code,
    }]));
    result
}

/// 跑 `afterTool` 链（若未过 restartLimit）后提交终态。
#[allow(clippy::too_many_arguments)]
async fn settle(
    rt: &TaskRuntime,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    result: ToolResultEntry,
    outcome: ToolOutcome,
) -> Result<(), String> {
    let result = if limit::after_tool_runs(rt.restart_limit(), task) {
        run_after_chain(hooks, call, result, snapshot, api)
            .await
            .map_err(|error| error.to_string())?
    } else {
        result
    };
    rt.finish_tool(ToolFinishPlan {
        result,
        outcome,
        submission: None,
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

// ── phases ────────────────────────────────────────────────────────────

async fn phase_call(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = ToolTaskInput::from_record(task)?;
    let call = ToolCall::new(input.call_id.clone(), input.name.clone(), input.arguments.clone());
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };

    // 到重启上限：不再跑，写 restart_limit 错误结果（过链仅在 salvageable）。
    if limit::cut_off_too_often(rt.restart_limit(), task) {
        let message = limit::tool_cut_off_message(&call.name, task);
        let result = harness_error_result(&call, "restart_limit", message);
        return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Failed).await;
    }

    // resolve：工具不在 = tool_unavailable（走过 afterTool 链，仍旧 completed 的 isError 结果）。
    let Some(tool) = backend.resolve(&call.name) else {
        let result = harness_error_result(
            &call,
            "tool_unavailable",
            format!("Tool {} is not available", call.name),
        );
        return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed).await;
    };

    // repair + validate（第一遍）。
    let repaired = match backend.validate(&tool, &call.arguments) {
        Ok(arguments) => arguments,
        Err(message) => {
            let result = harness_error_result(&call, "invalid", message);
            return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed).await;
        }
    };
    let call = ToolCall {
        arguments: repaired,
        ..call
    };

    // beforeTool 链。
    let before = match run_before_chain(&hooks, call.clone(), &snapshot, &api).await {
        Ok(before) => before,
        Err(HookError::Aborted(message)) => return Err(message),
        Err(HookError::Ordinary(message)) => {
            // 理论上 run_before_chain 已把普通 throw 变成 block；兜底。
            let result = harness_error_result(&call, "blocked", format!("Tool call blocked: {message}"));
            return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed).await;
        }
    };
    let call = before.call;
    match before.decision {
        Decision::Block(text) => {
            let result = harness_error_result(&call, "blocked", format!("Tool call blocked: {text}"));
            return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed).await;
        }
        Decision::Sleep(gate) => {
            return park_at_gate(rt, &hooks, task, &call, &snapshot, &api, gate).await;
        }
        Decision::Pass | Decision::ReplaceArguments(_) => {}
    }

    // 再 validate（参数可能被替换过）。
    let final_arguments = match backend.validate(&tool, &call.arguments) {
        Ok(arguments) => arguments,
        Err(message) => {
            let result = harness_error_result(&call, "invalid", message);
            return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed).await;
        }
    };

    // intent：提交 execute checkpoint（之后 beforeTool 永不再跑）。
    let key = idempotency_key(task, &call.call_id);
    let checkpoint = effect::execute_checkpoint(final_arguments.clone(), tool.replay, key.clone());
    rt.commit_state(NextState::Running { checkpoint })
        .await
        .map_err(|error| error.to_string())?;

    // execute + afterTool + 落结果。
    run_and_settle(rt, &backend, &hooks, task, &call, &snapshot, &api, tool, final_arguments, key).await
}

/// 在一个 gate 上挂起：任务提交 `sleeping`、checkpoint `{phase:"call"}`、槽位由状态反映。
/// 非法 park（既无 `until` 又无 signals）走 `invalid_park`，像 block 一样结算。
async fn park_at_gate(
    rt: &TaskRuntime,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    gate: GateSleep,
) -> Result<(), String> {
    if !gate.is_valid() {
        let result = harness_error_result(
            call,
            "invalid_park",
            format!(
                "Tool call {} cannot wait at its gates: sleep needs an until or a signal",
                call.call_id
            ),
        );
        return settle(rt, hooks, task, call, snapshot, api, result, ToolOutcome::Completed).await;
    }
    let checkpoint = json!({ "phase": "call" });
    match rt
        .sleep_signals(gate.signals, gate.until, checkpoint)
        .await
    {
        Ok(_) => Ok(()),
        Err(error) => {
            let result = harness_error_result(
                call,
                "invalid_park",
                format!("Tool call {} cannot wait at its gates: {error}", call.call_id),
            );
            settle(rt, hooks, task, call, snapshot, api, result, ToolOutcome::Completed).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_and_settle(
    rt: &TaskRuntime,
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    tool: ResolvedTool,
    arguments: Value,
    key: String,
) -> Result<(), String> {
    let (result, outcome) = match backend
        .execute(&tool, &call.call_id, arguments, &key)
        .await
    {
        Ok(output) => (
            ToolResultEntry {
                tool_call_id: call.call_id.clone(),
                tool_name: call.name.clone(),
                content: output.content,
                details: None,
                is_error: false,
                diagnostics: output.diagnostics,
            },
            ToolOutcome::Completed,
        ),
        Err(message) => (
            harness_error_result(call, "tool_error", message),
            ToolOutcome::Failed,
        ),
    };
    settle(rt, hooks, task, call, snapshot, api, result, outcome).await
}

/// 只在恢复时到达（崩溃停在 intent 之后）。replay 安全才重跑；否则记 `interrupted`。
async fn phase_execute(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = ToolTaskInput::from_record(task)?;
    let checkpoint = state::checkpoint(task)
        .cloned()
        .ok_or_else(|| format!("pi.tool {} execute phase has no checkpoint", task.id))?;
    let arguments = checkpoint.get("arguments").cloned().unwrap_or(Value::Null);
    let stored_replay = checkpoint
        .get("replay")
        .and_then(Value::as_str)
        .and_then(effect::Replay::parse)
        .unwrap_or(effect::Replay::Unsafe);
    let key = checkpoint
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| idempotency_key(task, &input.call_id));
    let call = ToolCall::new(input.call_id.clone(), input.name.clone(), arguments.clone());
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };

    if limit::cut_off_too_often(rt.restart_limit(), task) {
        let message = limit::tool_cut_off_message(&call.name, task);
        let result = harness_error_result(&call, "restart_limit", message);
        return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Failed).await;
    }

    let Some(tool) = backend.resolve(&call.name) else {
        let result = harness_error_result(
            &call,
            "tool_unavailable",
            format!("Tool {} is not available", call.name),
        );
        return settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed).await;
    };

    if stored_replay.is_safe() && tool.replay.is_safe() {
        // 重跑安全：用落库参数再执行一次（外部副作用靠幂等键去重）。
        return run_and_settle(rt, &backend, &hooks, task, &call, &snapshot, &api, tool, arguments, key)
            .await;
    }

    // 重跑不安全：不执行，记 interrupted（过 afterTool 链）。
    let message = format!(
        "Tool {} was interrupted and may have partially run",
        call.name
    );
    let result = harness_error_result(&call, "interrupted", message);
    settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Interrupted).await
}

async fn abort_handler(
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = ToolTaskInput::from_record(task)?;
    let call = ToolCall::new(input.call_id.clone(), input.name.clone(), input.arguments.clone());
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };
    let phase = state::checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("phase"))
        .and_then(Value::as_str)
        .unwrap_or("call");
    let (code, message) = match task.abort_reason {
        Some(AbortReason::Restart) if phase == "execute" => (
            "interrupted",
            format!(
                "Tool {} was interrupted by a restart and may have partially run",
                call.name
            ),
        ),
        Some(AbortReason::Restart) if phase == "call" => (
            "abandoned",
            format!("Tool {} was not started: its caller ended with a restart", call.name),
        ),
        Some(AbortReason::Restart) => (
            "abandoned",
            format!("Tool {} was abandoned by a restart", call.name),
        ),
        _ => ("aborted", format!("Tool {} was aborted", call.name)),
    };
    let result = harness_error_result(&call, code, message);
    settle(rt, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Aborted).await
}

// ── TaskSpec 装配 ─────────────────────────────────────────────────────

/// 构造 `pi.tool` 的 [`TaskSpec`]（版本 1）。只装 C3 的两个相位 `call` / `execute` 与 abort；
/// `parked`（工具内部 park，B3 #140）不在本票边界。
pub fn tool_spec(
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn ToolHookRegistry>,
) -> Arc<TaskSpec> {
    fn phase_of<F>(backend: Arc<dyn ToolBackend>, hooks: Arc<dyn ToolHookRegistry>, f: F) -> Arc<dyn PhaseHandler>
    where
        F: Fn(Arc<dyn ToolBackend>, Arc<dyn ToolHookRegistry>, TaskRecord, TaskRuntime) -> HandlerFut
            + Send
            + Sync
            + 'static,
    {
        Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
            let backend = backend.clone();
            let hooks = hooks.clone();
            f(backend, hooks, task, rt)
        }))
    }

    let phases = vec![
        (
            "call".to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_call(b, h, &task, &rt).await })
            }),
        ),
        (
            "execute".to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_execute(b, h, &task, &rt).await })
            }),
        ),
    ];

    let abort: Arc<dyn AbortHandler> = Arc::new(FnAbort({
        let hooks = hooks.clone();
        move |task: TaskRecord, rt: TaskRuntime| -> HandlerFut {
            let hooks = hooks.clone();
            Box::pin(async move { abort_handler(hooks, &task, &rt).await })
        }
    }));

    Arc::new(TaskSpec::new("pi.tool", 1, phases, abort))
}

/// 把 `pi.tool` 装进一个只含它的静态 registry（判据 / 单任务驱动）。
pub fn tool_registry(
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn ToolHookRegistry>,
) -> Arc<dyn TaskRegistry> {
    Arc::new(StaticRegistry::new(vec![tool_spec(backend, hooks)]))
}

/// 一个什么都不做的后端（没有工具）。装配占位用。
pub struct EmptyBackend;

#[async_trait]
impl ToolBackend for EmptyBackend {
    fn resolve(&self, _name: &str) -> Option<ResolvedTool> {
        None
    }
    fn validate(&self, _tool: &ResolvedTool, _arguments: &Value) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn execute(
        &self,
        _tool: &ResolvedTool,
        _call_id: &str,
        _arguments: Value,
        _idempotency_key: &str,
    ) -> Result<ToolExecOutput, String> {
        Err("empty backend cannot execute tools".to_string())
    }
}
