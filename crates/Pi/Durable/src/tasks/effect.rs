//! **Effect sandwich**：外部副作用的语义纪律（spec §5.2 / §5.3 / §8.4，票 #134 / A5）。
//!
//! 一个会产生外部副作用的 phase 分三段：
//!
//! ```text
//! commit intent  →  perform external effect  →  commit outcome / next phase
//! ```
//!
//! 重开时停在 intent（工具任务的 `execute`）意味着**副作用可能已经发生**：调用方按落库的
//! `replay` 策略处置——`safe` 用落库的参数重跑（外部副作用靠幂等键去重，结果唯一），
//! `unsafe` 不重跑、记 `interrupted`。
//!
//! 这一层**只有纯函数与数据**：阶段判定、intent checkpoint、重开处置、结果 entry / 终态
//! outcome 的构造，以及「一次提交」的批次拼装。提交点、存储扫描与钟在
//! [`crate::session::tasks::TaskHost`]；本模块不认识库，也不读 `SystemTime`。
//!
//! 边界（票面原话）：不做调度循环（A2 #135）、不做 park 本身（B3 #140）、不做 sleep / signal。
//! 这里只把 `parked` 当成一个可识别的阶段（恢复按 replay 处置），绝不实现挂起 / 唤醒。

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::storage::writes::StorageWrite;
use crate::types::TaskRecord;
use crate::Id;

/// 重放策略。spec §8.4 的 `replay: "safe" | "unsafe"`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Replay {
    /// 重跑安全：副作用可重复执行，结果唯一（靠幂等键）。
    Safe,
    /// 重跑不安全：重开时绝不重跑，记 `interrupted`。
    #[default]
    Unsafe,
}

impl Replay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Unsafe => "unsafe",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "safe" => Some(Self::Safe),
            "unsafe" => Some(Self::Unsafe),
            _ => None,
        }
    }

    pub fn is_safe(self) -> bool {
        matches!(self, Self::Safe)
    }
}

/// 工具任务 checkpoint 的阶段（spec §8.4 的 `ToolTaskCheckpoint`）。
#[derive(Clone, Debug, PartialEq)]
pub enum ToolPhase {
    /// 还没提交 intent：副作用一定没发生，从 `call` 重新开始。
    Call,
    /// intent 已提交：参数、重放策略、幂等键都落库了；`execute()` 跑在提交它的那个 handler 里。
    Execute {
        arguments: Value,
        replay: Replay,
        idempotency_key: String,
    },
    /// 工具挂起（park）。B3 #140 负责；这里只识别它，恢复按 replay 处置。
    Parked {
        arguments: Value,
        replay: Replay,
        idempotency_key: String,
        checkpoint: Value,
    },
}

/// 重开时对一条工具任务的处置。
#[derive(Clone, Debug, PartialEq)]
pub enum Recovery {
    /// 停在 `call`：副作用一定没发生。
    NotStarted,
    /// 停在 `execute` 且 `replay = safe`：用落库的参数重跑（结果唯一）。
    Rerun {
        arguments: Value,
        idempotency_key: String,
    },
    /// 停在 `execute` 且 `replay = unsafe`：不重跑，记 `interrupted`。
    Interrupted {
        arguments: Value,
        idempotency_key: String,
    },
    /// 已经是终态，没有可恢复的动作。
    Settled,
}

/// 一次 effect sandwich 的相位错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectError(pub String);

impl fmt::Display for EffectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EffectError {}

/// 读 checkpoint 的阶段。缺 `phase` 当作 `call`（历史记录 / 刚创建的工具任务）。
pub fn tool_phase(checkpoint: &Value) -> Result<ToolPhase, EffectError> {
    let phase = checkpoint
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("call");
    match phase {
        "call" => Ok(ToolPhase::Call),
        "execute" => Ok(ToolPhase::Execute {
            arguments: checkpoint.get("arguments").cloned().unwrap_or(Value::Null),
            replay: replay_field(checkpoint)?,
            idempotency_key: idempotency_field(checkpoint)?,
        }),
        "parked" => Ok(ToolPhase::Parked {
            arguments: checkpoint.get("arguments").cloned().unwrap_or(Value::Null),
            replay: replay_field(checkpoint)?,
            idempotency_key: idempotency_field(checkpoint)?,
            checkpoint: checkpoint.get("checkpoint").cloned().unwrap_or(Value::Null),
        }),
        other => Err(EffectError(format!(
            "tool checkpoint has an unknown phase {other:?}: {checkpoint}"
        ))),
    }
}

fn replay_field(checkpoint: &Value) -> Result<Replay, EffectError> {
    checkpoint
        .get("replay")
        .and_then(Value::as_str)
        .and_then(Replay::parse)
        .ok_or_else(|| {
            EffectError(format!(
                "tool checkpoint has no valid replay policy: {checkpoint}"
            ))
        })
}

fn idempotency_field(checkpoint: &Value) -> Result<String, EffectError> {
    checkpoint
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            EffectError(format!(
                "tool checkpoint has no idempotencyKey: {checkpoint}"
            ))
        })
}

/// 构造 `execute` 阶段的 checkpoint：intent 提交时落库的东西。
pub fn execute_checkpoint(
    arguments: Value,
    replay: Replay,
    idempotency_key: impl Into<String>,
) -> Value {
    json!({
        "phase": "execute",
        "arguments": arguments,
        "replay": replay.as_str(),
        "idempotencyKey": idempotency_key.into(),
    })
}

/// 重开时看一条工具任务该干什么：终态 → `Settled`，否则按 checkpoint 阶段与 replay 决定。
pub fn recover(record: &TaskRecord) -> Result<Recovery, EffectError> {
    if super::state::status(record)
        .map(|status| status.is_terminal())
        .unwrap_or(false)
    {
        return Ok(Recovery::Settled);
    }
    let checkpoint = super::state::checkpoint(record)
        .cloned()
        .unwrap_or(Value::Null);
    match tool_phase(&checkpoint)? {
        ToolPhase::Call => Ok(Recovery::NotStarted),
        ToolPhase::Execute {
            arguments,
            replay,
            idempotency_key,
        }
        | ToolPhase::Parked {
            arguments,
            replay,
            idempotency_key,
            ..
        } => decide(arguments, replay, idempotency_key),
    }
}

fn decide(arguments: Value, replay: Replay, idempotency_key: String) -> Result<Recovery, EffectError> {
    if replay.is_safe() {
        Ok(Recovery::Rerun {
            arguments,
            idempotency_key,
        })
    } else {
        Ok(Recovery::Interrupted {
            arguments,
            idempotency_key,
        })
    }
}

/// 一条工具结果的输入形状（不含 id / 时间戳 / 耗时——那些由提交点补）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResultEntry {
    pub tool_call_id: String,
    pub tool_name: String,
    /// content part 数组（`[{"type":"text","text":"..."}]`）。
    pub content: Value,
    pub details: Option<Value>,
    pub is_error: bool,
    pub diagnostics: Option<Value>,
    /// 工具结果自报的 `usage`（spec §8.4 / §8.6）：落进 `pi.usage.tools[<工具名>]`，
    /// 与这条结果 entry **同一个提交**。嵌套调用（subagent）的结果也走这里。
    pub usage: Option<Value>,
}

impl ToolResultEntry {
    /// 一条成功的文本结果。
    pub fn text(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            content: json!([{ "type": "text", "text": text.into() }]),
            details: None,
            is_error: false,
            diagnostics: None,
            usage: None,
        }
    }

    /// 一条 `isError` 的文本结果（工具报错 / 中断都走它；注意：`isError` 结果仍可 `completed`）。
    pub fn error(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            content: json!([{ "type": "text", "text": text.into() }]),
            details: None,
            is_error: true,
            diagnostics: None,
            usage: None,
        }
    }
}

/// 构造一条 `pi.tool-result` entry（spec §8.4 的结果提交）。
///
/// `durationMs` = 工具任务 `startedAt` 到这次结果提交的跨度（**含 park / 睡眠的整段**）；
/// 没有 `startedAt`（从没跑过的记录）就记 0。
pub fn tool_result_entry(
    record: &TaskRecord,
    entry_id: Id,
    result: &ToolResultEntry,
    now_ms: i64,
) -> Value {
    let started = record.started_at.unwrap_or(now_ms);
    let duration_ms = (now_ms - started).max(0);
    let mut model = json!({
        "role": "toolResult",
        "toolCallId": result.tool_call_id,
        "toolName": result.tool_name,
        "content": result.content,
        "isError": result.is_error,
        "durationMs": duration_ms,
        "timestamp": now_ms,
    });
    // 工具自报的 usage 原样留在结果消息上（spec §8.4），记账由提交点并进 pi.usage。
    if let Some(usage) = &result.usage {
        model["usage"] = usage.clone();
    }
    if let Some(details) = &result.details {
        model["details"] = details.clone();
    }
    let diagnostics = result
        .diagnostics
        .clone()
        .unwrap_or_else(|| json!([]));
    json!({
        "id": entry_id,
        "conversationId": record.conversation_id,
        "kind": "pi.tool-result",
        "byTaskId": record.id,
        "model": [model],
        "data": { "diagnostics": diagnostics },
    })
}

/// 完成的终态 outcome：`{ status: "completed", result: { entryId } }`（spec §5.3 的回执形状）。
pub fn completed_outcome(entry_id: Id) -> Value {
    json!({ "status": "completed", "result": { "entryId": entry_id } })
}

/// 带控制面的完成终态（#160 A：spec §7.3 `ToolTaskResult = { kind: "model", entryId, control? }`）。
/// `control` 只在任务 **completed** 时适用（spec §8.4「`control` applies only when the task
/// completes」）。
pub fn completed_outcome_with_control(entry_id: Id, control: Option<&Value>) -> Value {
    let mut value = completed_outcome(entry_id);
    if let Some(control) = control {
        value["result"]["control"] = control.clone();
    }
    value
}

/// 失败的终态 outcome：`{ status: "failed", error, result: { entryId } }`。
pub fn failed_outcome(entry_id: Id, message: impl Into<String>) -> Value {
    json!({
        "status": "failed",
        "error": { "message": message.into() },
        "result": { "entryId": entry_id },
    })
}

/// 被 abort 时的终态（spec §8.4 abort handler）：`{ status: "aborted", result: { entryId } }`。
pub fn aborted_outcome(entry_id: Id) -> Value {
    json!({ "status": "aborted", "result": { "entryId": entry_id } })
}

/// `replay = unsafe` 恢复时的终态：失败 + 一条说明为什么没重跑。
pub fn interrupted_outcome(entry_id: Id, tool_name: &str) -> Value {
    failed_outcome(
        entry_id,
        format!(
            "Tool {tool_name} was interrupted while executing; it was not run again (replay=unsafe)"
        ),
    )
}

/// 嵌套调用（`executeTool()`）的终态 outcome（spec §7.3 `ToolTaskResult`）：**结果不进回执**，
/// 回执永远只是 `{ kind: "nested" }`；失败带 error 文本，与模型发起的调用同一条错误面。
pub fn nested_outcome(status: &str, error: Option<String>) -> Value {
    let mut value = json!({ "status": status, "result": { "kind": "nested" } });
    if let Some(error) = error {
        value["error"] = json!({ "message": error });
    }
    value
}

/// 把一次工具终态落库的**一批写**拼好：终态 / `completing` task record + 结果 entry（模型发起的
/// 调用才有）+ 任务作用域文档退役 + 结算的 submission + 同一批的额外写。**调用方必须一次事务
/// 提交这一整批**（spec §5.3 的原子四件事；`TaskHost::finish_tool` 就是这么做的）。
pub fn tool_finish_batch(
    record: &TaskRecord,
    entry: Option<&Value>,
    retire: &[Id],
    submission: Option<&Value>,
    extra: &[StorageWrite],
) -> Result<Vec<StorageWrite>, EffectError> {
    let task = serde_json::to_value(record)
        .map_err(|error| EffectError(format!("task record cannot be encoded: {error}")))?;
    let mut writes = vec![StorageWrite::Task(task)];
    if let Some(entry) = entry {
        writes.push(StorageWrite::Entry(entry.clone()));
    }
    writes.extend(extra.iter().cloned());
    for id in retire {
        writes.push(StorageWrite::DocumentRetire { id: *id });
    }
    if let Some(submission) = submission {
        writes.push(StorageWrite::Submission(submission.clone()));
    }
    Ok(writes)
}
