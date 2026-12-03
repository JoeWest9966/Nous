//! **`pi.tool` 任务定义**（spec §7.2 Hooks/Gates + §7.3 park + §8.4 Tool，票 #140/B3 + #146/C3 合一）。
//!
//! 本文件是两条集成线的**合二为一**：
//!
//! - **B3 #140**：`pi.tool` 三相位（`call` / `parked` / `execute`），工具内部 park 的宿主落库
//!   （`park` / `cancel` / `invalid_park` / replay 处置），`version 4` 加了 `parked` 与 `execute`
//!   的可选字段。
//! - **C3 #146**：`call` 相位里的 gate 链 —— `resolve → repair → validate → beforeTool 链 →
//!   再 validate → intent → execute → afterTool → 落结果`；`beforeTool` 返回 `sleep(GateSleep)`
//!   时提交 `sleeping`、checkpoint 仍是 `{phase:"call"}`，**每次 wake 从顶部重跑整个 phase**；
//!   deadline 靠 hook 自己的 `api.memo()`（first-writer-wins）跨 wake 稳定；intent 落库后
//!   `beforeTool` 永不再跑。
//!
//! 两条语义在同一条相位机里共存：一个 `pi.tool` 定义同时拥有 B3 的 `parked` 相位与 C3 的 gate
//! 链。记录面上的区分靠 checkpoint 的 `phase`：
//!
//! | checkpoint `phase` | 谁产出 | 语义 |
//! |---|---|---|
//! | `call` | 新调用 / gate sleep（C3） | 整条 gate 链；gate sleep 时仍是 `call`，醒后重跑 |
//! | `execute` | intent 落库后 / 恢复 | 只由恢复进入；replay-safe 重跑，否则 `interrupted` |
//! | `parked` | 工具内部 park（B3） | 唤醒带 `wake`+`checkpoint` 重跑；未唤醒的 restart 不跑工具代码 |
//!
//! ## 工具经 [`ToolBackend`] 注入
//!
//! 真工具跑在扩展进程里（`nous-extend`）；本库的 `pi-durable` 不认识帧协议，只认识一张 JSON 面。
//! [`ToolBackend`] 同时给出 C3 的解析/校验面（[`ToolBackend::resolve`] / [`ToolBackend::validate`]，
//! 有缺省实现）与 B3 的执行面（[`ToolBackend::execute`] 返回 [`ToolRun`]（result 或 park）、
//! [`ToolBackend::cancel`]、[`ToolBackend::after_tool`]）。生产适配器在 app 层把这几个面转成帧
//! 往返；判据用假实现数调用次数、造 park / 抛错 / 造 invalid_park。
//!
//! ## 边界（票面）
//!
//! 不做嵌套 `executeTool` / `NestedCallDoc` / `pi.live` 槽位（B4 #141）。其余 7 种 hook 归 C4 #147。
//! 这里只把 park / cancel / invalid_park / replay 与 `beforeTool` / `afterTool` 链、gate park 的
//! 核心语义与记录面钉住。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::harness::clock::Clock;
use crate::session::tasks::{NewTask, TaskHostError, ToolFinishPlan, ToolOutcome};
use crate::tasks::defs::{
    AbortHandler, FnAbort, FnPhase, HandlerFut, PhaseHandler, StaticRegistry, TaskRegistry, TaskSpec,
};
use crate::tasks::effect::{self, Replay, ToolResultEntry};
use crate::tasks::generation::TRANSCRIPT_ENTRY_LIMIT;
use crate::tasks::hooks::{
    hook_snapshot, run_after_chain, run_before_chain, Decision, GateSleep, HookApi, HookError,
    ToolCall, ToolHook, ToolHookRegistry,
};
use crate::tasks::limit;
use crate::tasks::runtime::TaskRuntime;
use crate::tasks::scheduler::Scheduler;
use crate::tasks::signals::{SignalKey, SignalState, SignalToken};
use crate::tasks::state::{checkpoint, status, JoinPolicy, NextState, TaskStatus};
use crate::types::TaskRecord;
use crate::Id;

/// 工具任务 kind（spec §8.4）。
pub const TOOL_TASK: &str = "pi.tool";

/// `pi.tool` 的定义版本。B3（park）取 4，C3（gate）取 1 —— **取两者更高者** 4。
pub const TOOL_TASK_VERSION: i64 = 4;

/// 相位名（checkpoint 的 `phase` 字段）。
pub const PHASE_CALL: &str = "call";
pub const PHASE_EXECUTE: &str = "execute";
pub const PHASE_PARKED: &str = "parked";

// ── 输入形状 ──────────────────────────────────────────────────────────────

/// 一次工具调用在记录面上的身份（B3 形状）。输入落 `TaskRecord.input`。
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallSpec {
    /// 工具名（`ToolBackend` 认它）。
    pub tool: String,
    /// 调用参数。
    pub arguments: Value,
    /// 模型发起的调用 id（`pi.tool-result` 的 `toolCallId`）。
    pub call_id: String,
}

impl ToolCallSpec {
    pub fn new(tool: impl Into<String>, arguments: Value, call_id: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            arguments,
            call_id: call_id.into(),
        }
    }

    /// 落任务 `input` 的 JSON。
    pub fn to_input(&self) -> Value {
        json!({
            "tool": self.tool,
            "arguments": self.arguments,
            "callId": self.call_id,
        })
    }
}

/// 从任务 `input` 读调用身份（B3 形状；C3 用 `name` 承载工具名，这里两者都认）。
/// 缺工具名 → 形状错误（handler 会把它当 fault）。
pub fn tool_input(task: &TaskRecord) -> Result<ToolCallSpec, String> {
    let input = &task.input;
    let tool = input
        .get("tool")
        .and_then(Value::as_str)
        .or_else(|| input.get("name").and_then(Value::as_str))
        .ok_or_else(|| format!("tool task {} input has no `tool`/`name`: {input}", task.id))?;
    let arguments = input
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let call_id = input
        .get("callId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("call-{}", task.id));
    Ok(ToolCallSpec {
        tool: tool.to_string(),
        arguments,
        call_id,
    })
}

/// 模型发起一次工具调用的输入（C3 形状）。真实生产从 assistant entry 读；判据直接放进 `input`。
///
/// ```json
/// { "callId": "call-1", "name": "bash", "arguments": { "command": "rm -rf /" }, "replay": "safe" }
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct ToolTaskInput {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub replay: Replay,
}

impl ToolTaskInput {
    pub fn new(
        call_id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
        replay: Replay,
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
            .or_else(|| input.get("tool").and_then(Value::as_str))
            .ok_or_else(|| format!("pi.tool {} input has no name: {input}", task.id))?
            .to_string();
        let arguments = input.get("arguments").cloned().unwrap_or(Value::Null);
        let replay = input
            .get("replay")
            .and_then(Value::as_str)
            .and_then(Replay::parse)
            .unwrap_or(Replay::Unsafe);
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

/// 幂等键：从任务 id 派生（durable、跨重跑不变）。工具的外部副作用靠它去重。
pub fn idempotency_key(task: &TaskRecord) -> String {
    format!("tool-{}", task.id)
}

/// 一次解析到的工具：名字 + 重放策略（上游 `ToolRegistration` 的最小子集，C3）。
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTool {
    pub name: String,
    pub replay: Replay,
}

// ── execute 返回 / 结果 ─────────────────────────────────────────────────────

/// 一次 `execute()` 返回的东西（B3）。
#[derive(Clone, Debug, PartialEq)]
pub enum ToolRun {
    /// 终态结果。
    Result(ToolExecutionResult),
    /// 挂起。`details` / `diagnostics` 是**这一趟**报的（park 前的缓冲），随 parked checkpoint 落库，
    /// 下一趟继续累积。
    Park {
        park: Value,
        details: Option<Value>,
        diagnostics: Option<Value>,
    },
}

/// 一条工具结果（不含 id / 时间戳——那些由提交点补）。内容三通道：model / structured / UI。
#[derive(Clone, Debug, PartialEq)]
pub struct ToolExecutionResult {
    /// content part 数组（`[{"type":"text","text":"..."}]`）。
    pub content: Value,
    pub is_error: bool,
    pub details: Option<Value>,
    /// diagnostic 数组（`[{"severity":"error","message":"...","code":"..."}]`）。
    pub diagnostics: Option<Value>,
}

impl ToolExecutionResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: json!([{ "type": "text", "text": text.into() }]),
            is_error: false,
            details: None,
            diagnostics: None,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: json!([{ "type": "text", "text": text.into() }]),
            is_error: true,
            details: None,
            diagnostics: None,
        }
    }

    /// 带 diagnostic code 的错误结果（`invalid_park` / `tool_error`）。
    pub fn error_with_code(code: &str, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content: json!([{ "type": "text", "text": text.clone() }]),
            is_error: true,
            details: None,
            diagnostics: Some(json!([{ "severity": "error", "message": text, "code": code }])),
        }
    }
}

/// 一次 `execute()` / `cancel()` 的入参。`wake` / `checkpoint` 由宿主从落库的 checkpoint 注入：
/// 全新调用两者都是 `None`；唤醒那次 `wake` 说明为什么（`{reason:"signal"|"time"|"expired"|"tasks"}`），
/// `checkpoint` 是 park 时存的那份；`cancel` 里 `wake` 恒 `None`。
#[derive(Clone, Debug, Default)]
pub struct ToolRunRequest {
    pub tool: String,
    pub arguments: Value,
    pub idempotency_key: String,
    pub wake: Option<Value>,
    pub checkpoint: Option<Value>,
    /// 前几趟累积下来的 details / diagnostics（唤醒那趟会带着它继续加）。
    pub details: Option<Value>,
    pub diagnostics: Option<Value>,
}

// ── 后端 ──────────────────────────────────────────────────────────────────

/// 工具的执行后端（进程外的扩展经帧协议实现；判据用假实现）。
///
/// 把 C3 的解析/校验面与 B3 的执行面合成一张 trait：
///
/// - [`resolve`](Self::resolve) / [`validate`](Self::validate)：`call` 相位的 `resolve → repair →
///   validate` 用（C3）。缺省实现让"不知道解析/校验"的后端（B3 判据）直接透传。
/// - [`replay`](Self::replay) / [`execute`](Self::execute) / [`cancel`](Self::cancel) /
///   [`after_tool`](Self::after_tool)：B3 的执行面。`execute` 返回 [`ToolRun`]（result 或 park）。
#[async_trait]
pub trait ToolBackend: Send + Sync {
    /// 这个工具的 replay 策略（缺省 `unsafe`，spec §7.3）。
    fn replay(&self, tool: &str) -> Replay;

    /// 按名解析工具。`None` = `tool_unavailable`。缺省：认得这个名字，replay 走 [`replay`](Self::replay)。
    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        Some(ResolvedTool {
            name: name.to_string(),
            replay: self.replay(name),
        })
    }

    /// 校验（可先 repair）参数，返回最终实参或给模型看的错误文本。缺省原样透传。
    fn validate(&self, _tool: &ResolvedTool, arguments: &Value) -> Result<Value, String> {
        Ok(arguments.clone())
    }

    /// 跑一次 `execute()`。返回 result 或 park（raw JSON，由本模块校验形状）。
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String>;

    /// 清理一次 park 了的调用的外部工作（spec §8.4 `cancel`）。`checkpoint` 是上次 park 的。
    async fn cancel(
        &self,
        _tool: &str,
        _arguments: &Value,
        _checkpoint: Option<Value>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// `afterTool` 链的注入点（B3 的观察缝；真正的 hook 链走得是 [`run_after_chain`]）。默认原样返回。
    async fn after_tool(&self, _tool: &str, result: ToolExecutionResult) -> ToolExecutionResult {
        result
    }
}

// ── hook api 适配 ──────────────────────────────────────────────────────────

/// 把 [`TaskRuntime`] 包成 hook 的 [`HookApi`]（C3）。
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
    async fn doc(&self, kind: &str) -> Result<Option<Value>, String> {
        Ok(self
            .rt
            .conversation_document(kind)
            .await
            .map_err(|error| error.to_string())?
            .map(|document| document.value))
    }
    async fn entry(&self, id: Id) -> Result<Option<Value>, String> {
        let entries = self
            .rt
            .entries(self.rt.conversation_id(), TRANSCRIPT_ENTRY_LIMIT)
            .await
            .map_err(|error| error.to_string())?;
        Ok(entries
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_i64) == Some(id)))
    }
    async fn entries(&self, min: Id, max: Id, limit: usize) -> Result<Vec<Value>, String> {
        let entries = self
            .rt
            .entries(self.rt.conversation_id(), TRANSCRIPT_ENTRY_LIMIT)
            .await
            .map_err(|error| error.to_string())?;
        Ok(entries
            .into_iter()
            .filter(|entry| {
                entry
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id >= min && id <= max)
            })
            .take(limit)
            .collect())
    }
}

fn snapshot_of(rt: &TaskRuntime) -> Value {
    hook_snapshot(rt.task_id(), rt.conversation_id(), rt.now_ms())
}

/// 一条 Harness 自己写的错误结果（`tool_unavailable` / `invalid` / `blocked` / `invalid_park` …），
/// 带 diagnostic code（spec §7.3 ToolDiagnostic）。
fn harness_error_result(code: &str, message: impl Into<String>) -> ToolExecutionResult {
    ToolExecutionResult::error_with_code(code, message)
}

// ── 相位运行上下文 ────────────────────────────────────────────────────────

/// 一次 run 从哪续起：`wake` 为什么醒、`checkpoint` 上次 park 存了什么、累积的 details / diagnostics。
#[derive(Clone, Debug, Default)]
struct Resumed {
    wake: Option<Value>,
    checkpoint: Option<Value>,
    details: Option<Value>,
    diagnostics: Option<Value>,
}

/// `parked` / `execute` 唤醒时提交的 intent（带 `wake` + park checkpoint，B3 形状）。
fn woken_intent_checkpoint(
    arguments: Value,
    replay: Replay,
    idempotency_key: &str,
    wake: Option<Value>,
    tool_checkpoint: Option<Value>,
) -> Value {
    let mut value = json!({
        "phase": PHASE_EXECUTE,
        "arguments": arguments,
        "replay": replay.as_str(),
        "idempotencyKey": idempotency_key,
    });
    if let Some(wake) = wake {
        value["wake"] = wake;
    }
    if let Some(checkpoint) = tool_checkpoint {
        value["checkpoint"] = checkpoint;
    }
    value
}

fn parked_checkpoint(
    arguments: Value,
    replay: Replay,
    idempotency_key: &str,
    tool_checkpoint: Option<Value>,
    details: Option<Value>,
    diagnostics: Option<Value>,
) -> Value {
    let mut value = json!({
        "phase": PHASE_PARKED,
        "arguments": arguments,
        "replay": replay.as_str(),
        "idempotencyKey": idempotency_key,
    });
    if let Some(checkpoint) = tool_checkpoint {
        value["checkpoint"] = checkpoint;
    }
    if let Some(details) = details {
        value["details"] = details;
    }
    if let Some(diagnostics) = diagnostics {
        value["diagnostics"] = diagnostics;
    }
    value
}

// ── 相位：call（gate 链 + intent + execute） ────────────────────────────────

/// `call`：C3 的整条 gate 链，再提交 intent 并跑 `execute()`（B3 的 execute/park）。
///
/// 流程：restart_limit → resolve → repair+validate → `beforeTool` 链 → 再 validate → intent →
/// `execute()` → `afterTool` → 落结果 / park。`beforeTool` 返回 `sleep` 时在 gate 上挂起
/// （checkpoint 仍是 `{phase:"call"}`），醒后从顶部重跑本相位。
async fn phase_call(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let call = ToolCall::new(parsed.call_id.clone(), parsed.tool.clone(), parsed.arguments.clone());
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };

    // 到重启上限：不再跑，写 restart_limit 错误结果。
    if limit::cut_off_too_often(rt.restart_limit(), task) {
        let message = limit::tool_cut_off_message(&call.name, task);
        let result = harness_error_result("restart_limit", message);
        return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Failed)
            .await;
    }

    // resolve：工具不在 = tool_unavailable（走过 afterTool 链）。
    let Some(tool) = backend.resolve(&call.name) else {
        let result = harness_error_result(
            "tool_unavailable",
            format!("Tool {} is not available", call.name),
        );
        return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
            .await;
    };

    // repair + validate（第一遍）。
    let repaired = match backend.validate(&tool, &call.arguments) {
        Ok(arguments) => arguments,
        Err(message) => {
            let result = harness_error_result("invalid", message);
            return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                .await;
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
            let result = harness_error_result("blocked", format!("Tool call blocked: {message}"));
            return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                .await;
        }
    };
    let call = before.call;
    match before.decision {
        Decision::Block(text) => {
            let result = harness_error_result("blocked", format!("Tool call blocked: {text}"));
            return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                .await;
        }
        Decision::Sleep(gate) => {
            return park_at_gate(rt, &backend, &hooks, task, &call, &snapshot, &api, gate).await;
        }
        Decision::Pass | Decision::ReplaceArguments(_) => {}
    }

    // 再 validate（参数可能被替换过）。
    let final_arguments = match backend.validate(&tool, &call.arguments) {
        Ok(arguments) => arguments,
        Err(message) => {
            let result = harness_error_result("invalid", message);
            return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                .await;
        }
    };

    // intent：提交 execute checkpoint（之后 beforeTool 永不再跑）。
    let key = idempotency_key(task);
    let checkpoint = effect::execute_checkpoint(final_arguments.clone(), tool.replay, key);
    rt.commit_state(NextState::Running { checkpoint })
        .await
        .map_err(|error| error.to_string())?;

    let call = ToolCall {
        arguments: final_arguments,
        ..call
    };
    run_and_finish(&backend, &hooks, task, rt, &call, &snapshot, &api, Resumed::default()).await
}

/// 在一个 gate 上挂起：任务提交 `sleeping`、checkpoint `{phase:"call"}`。非法 park（既无
/// `until` 又无 signals）走 `invalid_park`，像 block 一样结算。
#[allow(clippy::too_many_arguments)]
async fn park_at_gate(
    rt: &TaskRuntime,
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    gate: GateSleep,
) -> Result<(), String> {
    if !gate.is_valid() {
        let result = harness_error_result(
            "invalid_park",
            format!(
                "Tool call {} cannot wait at its gates: sleep needs an until or a signal",
                call.call_id
            ),
        );
        return settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Completed)
            .await;
    }
    let checkpoint = json!({ "phase": PHASE_CALL });
    match rt.sleep_signals(gate.signals, gate.until, checkpoint).await {
        Ok(_) => Ok(()),
        Err(error) => {
            let result = harness_error_result(
                "invalid_park",
                format!("Tool call {} cannot wait at its gates: {error}", call.call_id),
            );
            settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Completed).await
        }
    }
}

// ── 相位：parked（工具内部 park 唤醒） ──────────────────────────────────────

/// `parked`：工具内部 park 后的唤醒。带 `wake` / 上次 park 的 `checkpoint` 提交 intent，再跑
/// `execute()`。**不再跑 beforeTool 链**（intent 已落库）。
async fn phase_parked(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let arguments = cp.get("arguments").cloned().unwrap_or(parsed.arguments.clone());
    let replay = backend.replay(&parsed.tool);
    let idem = cp
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| idempotency_key(task));
    let wake = task.state.get("wake").cloned();
    let tool_checkpoint = cp.get("checkpoint").cloned();
    let details = cp.get("details").cloned();
    let diagnostics = cp.get("diagnostics").cloned();
    let intent = woken_intent_checkpoint(
        arguments.clone(),
        replay,
        &idem,
        wake.clone(),
        tool_checkpoint.clone(),
    );
    rt.advance(intent).await.map_err(|error| error.to_string())?;
    let call = ToolCall::new(parsed.call_id, parsed.tool, arguments);
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };
    run_and_finish(
        &backend,
        &hooks,
        task,
        rt,
        &call,
        &snapshot,
        &api,
        Resumed {
            wake,
            checkpoint: tool_checkpoint,
            details,
            diagnostics,
        },
    )
    .await
}

// ── 相位：execute（恢复） ───────────────────────────────────────────────────

/// `execute`：只由恢复进入。replay-safe 重跑；否则（woken 先 `cancel`）记 `interrupted`。
/// **不跑 beforeTool 链**（intent 已落库）。
async fn phase_execute(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let arguments = cp.get("arguments").cloned().unwrap_or(parsed.arguments.clone());
    let stored_replay = cp
        .get("replay")
        .and_then(Value::as_str)
        .and_then(Replay::parse)
        .unwrap_or(Replay::Unsafe);
    let current_replay = backend.replay(&parsed.tool);
    let wake = cp.get("wake").cloned();
    let tool_checkpoint = cp.get("checkpoint").cloned();
    let call = ToolCall::new(parsed.call_id, parsed.tool, arguments);
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };
    if stored_replay.is_safe() && current_replay.is_safe() {
        // park 前的崩溃：replay-safe 重跑（幂等键已落库，外部副作用靠它去重）。
        run_and_finish(
            &backend,
            &hooks,
            task,
            rt,
            &call,
            &snapshot,
            &api,
            Resumed {
                wake,
                checkpoint: tool_checkpoint,
                details: None,
                diagnostics: None,
            },
        )
        .await
    } else {
        // replay-unsafe（或策略变了）：绝不重跑。woken 的先清外部工作。
        if wake.is_some() {
            let _ = backend
                .cancel(&call.name, &call.arguments, tool_checkpoint.clone())
                .await;
        }
        let result = harness_error_result(
            "tool_interrupted",
            format!(
                "Tool {} was interrupted while executing; it was not run again (replay=unsafe)",
                call.name
            ),
        );
        settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Interrupted)
            .await
    }
}

// ── 跑一次 execute 并按返回收场 ────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_and_finish(
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    rt: &TaskRuntime,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    resumed: Resumed,
) -> Result<(), String> {
    let request = ToolRunRequest {
        tool: call.name.clone(),
        arguments: call.arguments.clone(),
        idempotency_key: idempotency_key(task),
        wake: resumed.wake.clone(),
        checkpoint: resumed.checkpoint.clone(),
        details: resumed.details.clone(),
        diagnostics: resumed.diagnostics.clone(),
    };
    let returned = match backend.execute(request).await {
        Ok(returned) => returned,
        Err(message) => {
            let result = harness_error_result("tool_error", message);
            return settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Failed)
                .await;
        }
    };
    match returned {
        ToolRun::Result(result) => {
            let result = merge_carried(result, &resumed);
            settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Completed).await
        }
        ToolRun::Park {
            park,
            details,
            diagnostics,
        } => {
            let parsed = match validate_park(rt, task, &park).await {
                Ok(parsed) => parsed,
                Err(message) => {
                    let result = harness_error_result("invalid_park", message);
                    return settle(
                        rt,
                        backend,
                        hooks,
                        task,
                        call,
                        snapshot,
                        api,
                        result,
                        ToolOutcome::Failed,
                    )
                    .await;
                }
            };
            let details = details.or_else(|| resumed.details.clone());
            let diagnostics = concat_diagnostics(resumed.diagnostics.clone(), diagnostics);
            let replay = backend.replay(&call.name);
            let parked = parked_checkpoint(
                call.arguments.clone(),
                replay,
                &idempotency_key(task),
                parsed.tool_checkpoint(),
                details,
                diagnostics,
            );
            let next = match parsed {
                ValidPark::Sleep {
                    until, signals, ..
                } => NextState::Sleeping {
                    checkpoint: parked,
                    until,
                    signals,
                },
                ValidPark::Wait { on, policy, .. } => NextState::Waiting {
                    checkpoint: parked,
                    on,
                    policy,
                },
            };
            match rt.commit_state(next).await {
                Ok(_) => Ok(()),
                Err(crate::tasks::state::CommitError::AbortMarked) => {
                    // park 的 commit 因为期间被 abort 标记而拒绝：用**这份从未存储的** park checkpoint
                    // 清一次外部工作，然后结束（第一次跑不再由 abort handler 跑 cancel）。
                    let _ = backend
                        .cancel(&call.name, &call.arguments, parsed_tool_checkpoint(&park))
                        .await;
                    Ok(())
                }
                Err(crate::tasks::state::CommitError::Task(
                    crate::tasks::state::TaskError::Shape(message),
                )) => {
                    // 睡眠 / 等待的规则被 commit 拒绝：`invalid_park`（spec §7.3）。
                    let result = harness_error_result("invalid_park", message);
                    settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Failed)
                        .await
                }
                Err(error) => Err(error.to_string()),
            }
        }
    }
}

/// 把前几趟累积的 details / diagnostics 合进这一趟的 result。
fn merge_carried(result: ToolExecutionResult, resumed: &Resumed) -> ToolExecutionResult {
    let mut result = result;
    if result.details.is_none() {
        result.details = resumed.details.clone();
    }
    result.diagnostics = concat_diagnostics(resumed.diagnostics.clone(), result.diagnostics);
    result
}

fn concat_diagnostics(carried: Option<Value>, new: Option<Value>) -> Option<Value> {
    let mut out = Vec::new();
    for value in [carried, new].into_iter().flatten() {
        if let Some(items) = value.as_array() {
            out.extend(items.iter().cloned());
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Array(out))
    }
}

/// 一次终态提交：先过 B3 的 [`ToolBackend::after_tool`] 观察缝，再走 C3 的 `afterTool` 链
/// （`restartLimit` 之后不再跑），最后落 `pi.tool-result` 与终态 record。
#[allow(clippy::too_many_arguments)]
async fn settle(
    rt: &TaskRuntime,
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    result: ToolExecutionResult,
    outcome: ToolOutcome,
) -> Result<(), String> {
    // B3 的 afterTool 观察缝。
    let result = backend.after_tool(&call.name, result).await;
    let mut entry = ToolResultEntry {
        tool_call_id: call.call_id.clone(),
        tool_name: call.name.clone(),
        content: result.content,
        details: result.details,
        is_error: result.is_error,
        diagnostics: result.diagnostics,
    };
    // C3 的 afterTool 结果替换链（过了 restartLimit 后不再跑）。
    if limit::after_tool_runs(rt.restart_limit(), task) {
        entry = run_after_chain(hooks, call, entry, snapshot, api)
            .await
            .map_err(|error| error.to_string())?;
    }
    rt.finish_tool(ToolFinishPlan {
        result: entry,
        outcome,
        submission: None,
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

// ── park 形状 / 语义校验 ──────────────────────────────────────────────────

enum ValidPark {
    Sleep {
        tool_checkpoint: Option<Value>,
        until: Option<u64>,
        signals: Vec<SignalKey>,
    },
    Wait {
        tool_checkpoint: Option<Value>,
        on: Vec<Id>,
        policy: JoinPolicy,
    },
}

impl ValidPark {
    fn tool_checkpoint(&self) -> Option<Value> {
        match self {
            ValidPark::Sleep { tool_checkpoint, .. } | ValidPark::Wait { tool_checkpoint, .. } => {
                tool_checkpoint.clone()
            }
        }
    }
}

fn parsed_tool_checkpoint(park: &Value) -> Option<Value> {
    park.get("checkpoint").cloned()
}

const RESULT_FIELDS: [&str; 7] = [
    "output",
    "structuredOutput",
    "isError",
    "details",
    "diagnostics",
    "usage",
    "control",
];

/// 校验 park 的形状与语义（spec §7.3 `parkError` + §5.6/§5.7 睡眠规则 + §7.3 wait 所有权）。
async fn validate_park(
    rt: &TaskRuntime,
    task: &TaskRecord,
    park: &Value,
) -> Result<ValidPark, String> {
    let Some(object) = park.as_object() else {
        return Err(format!("a park must be an object, got {park}"));
    };
    let kind = object.get("kind").and_then(Value::as_str);
    let kind = match kind {
        Some(kind @ ("sleep" | "wait")) => kind,
        other => return Err(format!("a park's kind is sleep or wait, not {other:?}")),
    };
    if let Some(field) = RESULT_FIELDS.iter().find(|field| object.contains_key(**field)) {
        return Err(format!("a park has no result field, but this one has {field}"));
    }
    let has_sleep = object.contains_key("until") || object.contains_key("signals");
    let has_wait = object.contains_key("on");
    if has_sleep && has_wait {
        return Err("a park cannot be both sleep and wait".to_string());
    }
    let tool_checkpoint = object.get("checkpoint").cloned();
    match kind {
        "sleep" => {
            let until = object.get("until").and_then(Value::as_u64);
            let signals = parse_signals(object.get("signals"))?;
            if until.is_none() && signals.is_empty() {
                return Err("a sleep park needs until, a non-empty signals list, or both".to_string());
            }
            Ok(ValidPark::Sleep {
                tool_checkpoint,
                until,
                signals,
            })
        }
        _ => {
            let on = parse_ids(object.get("on"))?;
            if on.is_empty() {
                return Err("a wait park needs a non-empty `on` list".to_string());
            }
            let policy = object
                .get("policy")
                .and_then(Value::as_str)
                .and_then(JoinPolicy::parse)
                .ok_or_else(|| "a wait park needs a valid policy".to_string())?;
            for member in &on {
                let owned = rt
                    .get_task(*member)
                    .await
                    .map_err(|error| error.to_string())?
                    .map(|record| record.owner == Some(task.id))
                    .unwrap_or(false);
                if !owned {
                    return Err(format!("task {member} is not owned by the call"));
                }
            }
            Ok(ValidPark::Wait {
                tool_checkpoint,
                on,
                policy,
            })
        }
    }
}

fn parse_signals(value: Option<&Value>) -> Result<Vec<SignalKey>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("a sleep park's signals must be an array".to_string());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let key: SignalKey = serde_json::from_value(item.clone())
            .map_err(|error| format!("bad signal key {item}: {error}"))?;
        out.push(key);
    }
    Ok(out)
}

fn parse_ids(value: Option<&Value>) -> Result<Vec<Id>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("a wait park's `on` must be an array".to_string());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .as_i64()
            .ok_or_else(|| format!("a wait park's `on` holds a non-id: {item}"))?;
        out.push(id);
    }
    Ok(out)
}

// ── abort ─────────────────────────────────────────────────────────────────

/// abort handler：park 期间被停、醒来后再次 park 前被掐断 → `cancel`；第一次跑在 park 前被掐断则不跑。
/// 然后提交一条 `aborted` 错误结果（过 `afterTool` 链）。
async fn tool_abort(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let phase = cp
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or(PHASE_CALL)
        .to_string();
    let arguments = cp.get("arguments").cloned().unwrap_or(parsed.arguments.clone());
    let stored_park_checkpoint = cp.get("checkpoint").cloned();
    let woken = cp.get("wake").is_some();
    // 只有「真的 park 过」（parked）或「醒来的那次执行被掐断」（execute + wake）才清外部工作。
    let should_cancel = phase == PHASE_PARKED || (phase == PHASE_EXECUTE && woken);
    if should_cancel {
        let _ = backend
            .cancel(&parsed.tool, &arguments, stored_park_checkpoint)
            .await;
    }
    let call = ToolCall::new(parsed.call_id, parsed.tool, arguments);
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };
    let result = harness_error_result("aborted", format!("Tool {} was aborted while {phase}", call.name));
    settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Aborted).await
}

// ── TaskSpec 装配 ─────────────────────────────────────────────────────────

/// 构造 `pi.tool` 的 [`TaskSpec`]（版本 4）：三个相位（`call` / `execute` / `parked`）+ abort handler。
pub fn tool_spec(
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn ToolHookRegistry>,
) -> Arc<TaskSpec> {
    fn phase_of<F>(
        backend: Arc<dyn ToolBackend>,
        hooks: Arc<dyn ToolHookRegistry>,
        f: F,
    ) -> Arc<dyn PhaseHandler>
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
            PHASE_CALL.to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_call(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_EXECUTE.to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_execute(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_PARKED.to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_parked(b, h, &task, &rt).await })
            }),
        ),
    ];

    let abort: Arc<dyn AbortHandler> = Arc::new(FnAbort({
        let backend = backend.clone();
        let hooks = hooks.clone();
        move |task: TaskRecord, rt: TaskRuntime| -> HandlerFut {
            let backend = backend.clone();
            let hooks = hooks.clone();
            Box::pin(async move { tool_abort(backend, hooks, &task, &rt).await })
        }
    }));

    Arc::new(TaskSpec::new(TOOL_TASK, TOOL_TASK_VERSION, phases, abort))
}

/// 把 `pi.tool` 装进一个只含它的静态 registry（判据 / 单任务驱动）。
pub fn tool_registry(
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn ToolHookRegistry>,
) -> Arc<dyn TaskRegistry> {
    Arc::new(StaticRegistry::new(vec![tool_spec(backend, hooks)]))
}

// ── 驱动一条工具任务（B3 便利函数） ────────────────────────────────────────

/// 一条工具任务的收场。`outcome.status` 是 `completed` / `failed` / `aborted`。
#[derive(Clone, Debug)]
pub struct ToolTaskOutcome {
    pub outcome: Value,
    pub entry_id: Option<Id>,
}

/// 把一条 `pi.tool` 任务从当前 checkpoint 驱动到**稳定**（终态 / 睡眠 / 等待）。
pub async fn drive_to_stable(
    scheduler: &Arc<Scheduler>,
    task_id: Id,
    _clock: Arc<dyn Clock>,
) -> Result<TaskRecord, String> {
    loop {
        let record = scheduler
            .host()
            .load(task_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("tool task {task_id} disappeared"))?;
        let st = status(&record).map_err(|error| error.to_string())?;
        match st {
            TaskStatus::Terminal | TaskStatus::Sleeping | TaskStatus::Waiting
            | TaskStatus::Completing => return Ok(record),
            TaskStatus::Pending | TaskStatus::Running => {
                scheduler
                    .run_task_now(task_id, crate::tasks::runtime::InvocationMode::Run)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
    }
}

/// 从一条终态记录读收场。
pub fn outcome_of(record: &TaskRecord) -> ToolTaskOutcome {
    let outcome = record.state.get("outcome").cloned().unwrap_or(Value::Null);
    let entry_id = outcome
        .get("result")
        .and_then(|result| result.get("entryId"))
        .and_then(Value::as_i64);
    ToolTaskOutcome { outcome, entry_id }
}

/// 建一条 `pi.tool` 任务（版本 4，checkpoint `{phase:"call"}`）。
pub async fn start(
    scheduler: &Arc<Scheduler>,
    conversation_id: Id,
    spec: &ToolCallSpec,
) -> Result<Id, String> {
    let task = scheduler
        .host()
        .create(NewTask {
            conversation_id,
            kind: TOOL_TASK.to_string(),
            version: TOOL_TASK_VERSION,
            input: spec.to_input(),
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint: json!({ "phase": PHASE_CALL }),
        })
        .await
        .map_err(|error: TaskHostError| error.to_string())?;
    Ok(task.id)
}

// ── 空后端（装配占位，C3） ────────────────────────────────────────────────

/// 一个什么都不做的后端（没有工具）。装配占位用。
pub struct EmptyBackend;

#[async_trait]
impl ToolBackend for EmptyBackend {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Unsafe
    }
    fn resolve(&self, _name: &str) -> Option<ResolvedTool> {
        None
    }
    fn validate(&self, _tool: &ResolvedTool, _arguments: &Value) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn execute(&self, _request: ToolRunRequest) -> Result<ToolRun, String> {
        Err("empty backend cannot execute tools".to_string())
    }
}
