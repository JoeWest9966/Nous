//! `pi.tool`：把一次工具调用落成**任务相位机**（spec §7.3 park / §8.4 Tool 任务，票 #140 / B3）。
//!
//! ## 这一层做什么
//!
//! 上游 `harness/tool.ts` 是 `defineTask` 出来的 `ToolTask`，三个相位：
//!
//! | 相位 | 什么时候跑 | 干什么 |
//! |---|---|---|
//! | `call` | 新调用 | 解析工具、校验、跑 `beforeTool`、提交 intent（`execute`），同一 handler 里跑 `execute()` |
//! | `parked` | 唤醒（睡眠到点 / signal / 等任务结束） | 重新解析工具、带 `wake`+`checkpoint` 提交 intent，同一 handler 里再跑 `execute()` |
//! | `execute` | **只由恢复进入**（进程在 `execute` 里被掐断） | replay-safe 重跑；否则（woken 的先 `cancel`）记 `interrupted` |
//!
//! 工具的 `execute()` 返回 result 或 park。**park 的 checkpoint 由宿主落库**（本模块把它写进任务
//! record 的 `parked` checkpoint，扩展自己不存）；唤醒那次跑的 `api.wake` / `api.checkpoint` 也
//! 由宿主从落库的 checkpoint 里读出来注入。
//!
//! ## 工具经 [`ToolBackend`] 注入
//!
//! 真工具跑在扩展进程里（`nous-extend`）；本库的 `pi-durable` 不认识帧协议，只认识一张 JSON 面。
//! 生产适配器在 app 层实现 [`ToolBackend`]（把 `execute()` / `cancel()` 转成帧往返）；判据用假
//! 实现数调用次数、造 park / 抛错 / 造 invalid_park。
//!
//! ## 边界（票面）
//!
//! 不做 hook（C3 #146：`beforeTool` / `afterTool` 本体未落，本模块给 `after_tool` 一个**注入点**
//! 让错误结果可被链看到）；不做嵌套 `executeTool` / `NestedCallDoc` / `pi.live` 槽位（B4 #141）。
//! 这里只把 park / cancel / invalid_park / replay 的核心语义与记录面钉住。
//!
//! ## 与上游的转译
//!
//! 上游 `execute()` 直接返回 `ToolExecutionResult | ToolPark`。本库的工具在进程外，返回值过帧，
//! 所以 [`ToolBackend::execute`] 返回 [`ToolRun`]（result 或 raw park JSON）。raw park 的形状校验
//! （`kind` 是 sleep/wait、不带 result 字段、`wait.on` 都属于自己）在 [`run_and_finish`] 里做，
//! **形状不对 = `invalid_park` 错误结果，走 `after_tool` 链**，任务 `failed`（spec §7.3）。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::harness::clock::Clock;
use crate::session::tasks::{ToolFinishPlan, TaskHostError, ToolOutcome};
use crate::tasks::defs::{FnAbort, FnPhase, PhaseHandler, TaskRegistry, TaskSpec, StaticRegistry};
use crate::tasks::effect::Replay;
use crate::tasks::effect::ToolResultEntry;
use crate::tasks::runtime::TaskRuntime;
use crate::tasks::signals::SignalKey;
use crate::tasks::scheduler::Scheduler;
use crate::tasks::state::{checkpoint, status, JoinPolicy, NextState, TaskStatus};
use crate::types::TaskRecord;
use crate::Id;

/// 工具任务 kind（spec §8.4）。
pub const TOOL_TASK: &str = "pi.tool";

/// `pi.tool` 的定义版本（spec §8.4：version 4 加了 `parked` 与 `execute` 的可选字段）。
pub const TOOL_TASK_VERSION: i64 = 4;

/// 相位名（checkpoint 的 `phase` 字段）。
pub const PHASE_CALL: &str = "call";
pub const PHASE_EXECUTE: &str = "execute";
pub const PHASE_PARKED: &str = "parked";

/// 一次工具调用在记录面上的身份。输入落 `TaskRecord.input`。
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

/// 从任务 `input` 读调用身份。缺字段 → 形状错误（handler 会把它当 fault）。
pub fn tool_input(task: &TaskRecord) -> Result<ToolCallSpec, String> {
    let tool = task
        .input
        .get("tool")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("tool task {} input has no `tool`", task.id))?;
    let arguments = task
        .input
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let call_id = task
        .input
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

/// 幂等键：从任务 id 派生（durable、跨重跑不变）。工具的外部副作用靠它去重。
pub fn idempotency_key(task: &TaskRecord) -> String {
    format!("tool-{}", task.id)
}

/// 一次 `execute()` 返回的东西。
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
    /// 工具自报的 `usage`（spec §8.4 / §8.6）：提交点记进 `pi.usage.tools[<工具名>]`。
    pub usage: Option<Value>,
}

impl ToolExecutionResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: json!([{ "type": "text", "text": text.into() }]),
            is_error: false,
            details: None,
            diagnostics: None,
            usage: None,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: json!([{ "type": "text", "text": text.into() }]),
            is_error: true,
            details: None,
            diagnostics: None,
            usage: None,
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
            usage: None,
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

/// 工具的执行后端（进程外的扩展经帧协议实现；判据用假实现）。
#[async_trait]
pub trait ToolBackend: Send + Sync {
    /// 这个工具的 replay 策略（缺省 `unsafe`，spec §7.3）。
    fn replay(&self, tool: &str) -> Replay;

    /// 跑一次 `execute()`。返回 result 或 park（raw JSON，由本模块校验形状）。
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String>;

    /// 清理一次 park 了的调用的外部工作（spec §8.4 `cancel`）。`checkpoint` 是上次 park 的。
    async fn cancel(&self, tool: &str, arguments: &Value, checkpoint: Option<Value>) -> Result<(), String>;

    /// `afterTool` 链的注入点（C3 #146 落真正的钩子前先给一个可观察的缝）。默认原样返回。
    async fn after_tool(&self, _tool: &str, result: ToolExecutionResult) -> ToolExecutionResult {
        result
    }
}

// ── 相位 ──────────────────────────────────────────────────────────────────

/// 一次 run 从哪续起：`wake` 为什么醒、`checkpoint` 上次 park 存了什么、累积的 details / diagnostics。
#[derive(Clone, Debug, Default)]
struct Resumed {
    wake: Option<Value>,
    checkpoint: Option<Value>,
    details: Option<Value>,
    diagnostics: Option<Value>,
}

fn execute_checkpoint(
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

/// `call`：提交 intent（`execute`），同一 handler 里跑 `execute()`。
async fn phase_call(
    backend: Arc<dyn ToolBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let spec = tool_input(task)?;
    let replay = backend.replay(&spec.tool);
    let idem = idempotency_key(task);
    let intent = execute_checkpoint(spec.arguments.clone(), replay, &idem, None, None);
    rt.advance(intent).await.map_err(|error| error.to_string())?;
    run_and_finish(&backend, task, rt, &spec, Resumed::default()).await
}

/// `parked`：唤醒。带 `wake` / 上次 park 的 `checkpoint` 提交 intent，再跑 `execute()`。
async fn phase_parked(
    backend: Arc<dyn ToolBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let spec = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let arguments = cp.get("arguments").cloned().unwrap_or(spec.arguments.clone());
    let replay = backend.replay(&spec.tool);
    let idem = cp
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| idempotency_key(task));
    let wake = task.state.get("wake").cloned();
    let tool_checkpoint = cp.get("checkpoint").cloned();
    let details = cp.get("details").cloned();
    let diagnostics = cp.get("diagnostics").cloned();
    let intent = execute_checkpoint(
        arguments.clone(),
        replay,
        &idem,
        wake.clone(),
        tool_checkpoint.clone(),
    );
    rt.advance(intent).await.map_err(|error| error.to_string())?;
    let spec = ToolCallSpec {
        tool: spec.tool,
        arguments,
        call_id: spec.call_id,
    };
    run_and_finish(
        &backend,
        task,
        rt,
        &spec,
        Resumed {
            wake,
            checkpoint: tool_checkpoint,
            details,
            diagnostics,
        },
    )
    .await
}

/// `execute`：只由恢复进入。replay-safe 重跑；否则（woken 先 `cancel`）记 `interrupted`。
async fn phase_execute(
    backend: Arc<dyn ToolBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let spec = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let arguments = cp.get("arguments").cloned().unwrap_or(spec.arguments.clone());
    let stored_replay = cp
        .get("replay")
        .and_then(Value::as_str)
        .and_then(Replay::parse)
        .unwrap_or(Replay::Unsafe);
    let current_replay = backend.replay(&spec.tool);
    let wake = cp.get("wake").cloned();
    let tool_checkpoint = cp.get("checkpoint").cloned();
    if stored_replay.is_safe() && current_replay.is_safe() {
        // park 前的崩溃：replay-safe 重跑（幂等键已落库，外部副作用靠它去重）。
        let spec = ToolCallSpec {
            tool: spec.tool,
            arguments,
            call_id: spec.call_id,
        };
        run_and_finish(
            &backend,
            task,
            rt,
            &spec,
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
                .cancel(&spec.tool, &arguments, tool_checkpoint.clone())
                .await;
        }
        let result = backend
            .after_tool(
                &spec.tool,
                ToolExecutionResult::error_with_code(
                    "tool_interrupted",
                    format!(
                        "Tool {} was interrupted while executing; it was not run again (replay=unsafe)",
                        spec.tool
                    ),
                ),
            )
            .await;
        finish(rt, &spec, result, ToolOutcome::Interrupted).await
    }
}

// ── 跑一次 execute 并按返回收场 ────────────────────────────────────────────

async fn run_and_finish(
    backend: &Arc<dyn ToolBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
    spec: &ToolCallSpec,
    resumed: Resumed,
) -> Result<(), String> {
    let request = ToolRunRequest {
        tool: spec.tool.clone(),
        arguments: spec.arguments.clone(),
        idempotency_key: idempotency_key(task),
        wake: resumed.wake.clone(),
        checkpoint: resumed.checkpoint.clone(),
        details: resumed.details.clone(),
        diagnostics: resumed.diagnostics.clone(),
    };
    let returned = match backend.execute(request).await {
        Ok(returned) => returned,
        Err(message) => {
            let result = backend
                .after_tool(
                    &spec.tool,
                    ToolExecutionResult::error_with_code("tool_error", message),
                )
                .await;
            return finish(rt, spec, result, ToolOutcome::Failed).await;
        }
    };
    match returned {
        ToolRun::Result(result) => {
            let result = merge_carried(backend, &spec.tool, result, &resumed).await;
            finish(rt, spec, result, ToolOutcome::Completed).await
        }
        ToolRun::Park {
            park,
            details,
            diagnostics,
        } => {
            let parsed = match validate_park(rt, task, &park).await {
                Ok(parsed) => parsed,
                Err(message) => {
                    let result = backend
                        .after_tool(
                            &spec.tool,
                            ToolExecutionResult::error_with_code("invalid_park", message),
                        )
                        .await;
                    return finish(rt, spec, result, ToolOutcome::Failed).await;
                }
            };
            let details = details.or_else(|| resumed.details.clone());
            let diagnostics = concat_diagnostics(resumed.diagnostics.clone(), diagnostics);
            let replay = backend.replay(&spec.tool);
            let parked = parked_checkpoint(
                spec.arguments.clone(),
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
                        .cancel(&spec.tool, &spec.arguments, parsed_tool_checkpoint(&park))
                        .await;
                    Ok(())
                }
                Err(crate::tasks::state::CommitError::Task(
                    crate::tasks::state::TaskError::Shape(message),
                )) => {
                    // 睡眠 / 等待的规则被 commit 拒绝：`invalid_park`（spec §7.3）。
                    let result = backend
                        .after_tool(
                            &spec.tool,
                            ToolExecutionResult::error_with_code("invalid_park", message),
                        )
                        .await;
                    finish(rt, spec, result, ToolOutcome::Failed).await
                }
                Err(error) => Err(error.to_string()),
            }
        }
    }
}

/// 把前几趟累积的 details / diagnostics 合进这一趟的 result，再过 `after_tool` 链。
async fn merge_carried(
    backend: &Arc<dyn ToolBackend>,
    tool: &str,
    result: ToolExecutionResult,
    resumed: &Resumed,
) -> ToolExecutionResult {
    let mut result = result;
    if result.details.is_none() {
        result.details = resumed.details.clone();
    }
    result.diagnostics = concat_diagnostics(resumed.diagnostics.clone(), result.diagnostics);
    backend.after_tool(tool, result).await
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

async fn finish(
    rt: &TaskRuntime,
    spec: &ToolCallSpec,
    result: ToolExecutionResult,
    outcome: ToolOutcome,
) -> Result<(), String> {
    let entry = ToolResultEntry {
        tool_call_id: spec.call_id.clone(),
        tool_name: spec.tool.clone(),
        content: result.content,
        details: result.details,
        is_error: result.is_error,
        diagnostics: result.diagnostics,
        usage: result.usage,
    };
    rt.finish_tool(ToolFinishPlan {
        result: entry,
        outcome,
        submission: None,
    })
    .await
    .map_err(|error| error.to_string())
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
/// 然后提交一条 `aborted` 错误结果（过 `after_tool` 链）。
async fn tool_abort(
    backend: Arc<dyn ToolBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let spec = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let phase = cp
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or(PHASE_CALL)
        .to_string();
    let arguments = cp.get("arguments").cloned().unwrap_or(spec.arguments.clone());
    let stored_park_checkpoint = cp.get("checkpoint").cloned();
    let woken = cp.get("wake").is_some();
    // 只有「真的 park 过」（parked）或「醒来的那次执行被掐断」（execute + wake）才清外部工作。
    let should_cancel = phase == PHASE_PARKED || (phase == PHASE_EXECUTE && woken);
    if should_cancel {
        let _ = backend
            .cancel(&spec.tool, &arguments, stored_park_checkpoint)
            .await;
    }
    let result = backend
        .after_tool(
            &spec.tool,
            ToolExecutionResult::error_with_code(
                "aborted",
                format!("Tool {} was aborted while {phase}", spec.tool),
            ),
        )
        .await;
    finish(rt, &spec, result, ToolOutcome::Aborted).await
}

// ── TaskSpec 装配 ─────────────────────────────────────────────────────────

/// 构造 `pi.tool` 的 [`TaskSpec`]（版本 4）：三个相位 + abort handler。
pub fn tool_spec(backend: Arc<dyn ToolBackend>) -> Arc<TaskSpec> {
    fn of<F>(backend: Arc<dyn ToolBackend>, f: F) -> Arc<dyn PhaseHandler>
    where
        F: Fn(Arc<dyn ToolBackend>, TaskRecord, TaskRuntime) -> crate::tasks::defs::HandlerFut
            + Send
            + Sync
            + 'static,
    {
        Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
            let backend = backend.clone();
            f(backend, task, rt)
        }))
    }
    let phases = vec![
        (
            PHASE_CALL.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_call(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_EXECUTE.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_execute(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_PARKED.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_parked(b, &task, &rt).await })
            }),
        ),
    ];
    let abort_backend = backend.clone();
    let abort = Arc::new(FnAbort(move |task: TaskRecord, rt: TaskRuntime| {
        let backend = abort_backend.clone();
        Box::pin(async move { tool_abort(backend, &task, &rt).await })
            as crate::tasks::defs::HandlerFut
    }));
    Arc::new(TaskSpec::new(TOOL_TASK, TOOL_TASK_VERSION, phases, abort))
}

/// 只含 `pi.tool` 的 registry。
pub fn tool_registry(backend: Arc<dyn ToolBackend>) -> Arc<dyn TaskRegistry> {
    Arc::new(StaticRegistry::new(vec![tool_spec(backend)]))
}

// ── 驱动一条工具任务 ──────────────────────────────────────────────────────

/// 一条工具任务的收场。`outcome.status` 是 `completed` / `failed` / `aborted`。
#[derive(Clone, Debug)]
pub struct ToolTaskOutcome {
    pub outcome: Value,
    pub entry_id: Option<Id>,
}

/// 把一条 `pi.tool` 任务从当前 checkpoint 驱动到**稳定**（终态 / 睡眠 / 等待）。
///
/// 用 [`Scheduler::open_scoped`] + [`Scheduler::run_task_now`]：只驱动这一条，不扫全库。返回时若
/// 任务停在中途（parked），`outcome.status` 为空、任务状态由调用方读记录。终态时把 entry id 带回来。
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
        .create(crate::session::tasks::NewTask {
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

