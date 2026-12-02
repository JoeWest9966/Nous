//! 任务记录的**生命周期纪律**：谁在什么时候写 `startedAt` / `endedAt`、`restarts`、
//! `memos`，以及「任务自己换状态」意味着什么（spec §5.1 / §5.3 / §5.4 的记录部分，票 #133）。
//!
//! 这些都是**纯函数**：输入一条已提交的记录（或加上「同一次事务里被替换的那条」），输出下一版。
//! 提交、发 publication、开扫描在 [`super::super::session::tasks::TaskHost`]；调度循环在 A2
//! （#135）。分层的原因是判据：纯函数可以在没有库、没有 tokio 的测试里逐条钉住，
//! 而「打开 / 关闭 / 预留」这些提交点各有一条集成判据。
//!
//! 三条不能混的界线：
//!
//! 1. **`startedAt` 只在第一次进 `running` 时盖章，之后一律沿用**（等待 / reopen /
//!    `completing` hold 都不重盖）；`endedAt` 只在进 `terminal` 时盖。章来自注入的钟
//!    （[`stamp_lifecycle`] 的 `now_ms` 参数），不是 `SystemTime`。
//! 2. **`restarts` 只被「任务自己换了状态」清零**。同一 checkpoint 再提交一次、写 memo、
//!    写文档都不算进度。abort 标记把计数**重新开始**（spec §5.4「An abort mark starts the
//!    count over」）。
//! 3. **结局决定的替换（`completing` / `terminal`）一次把 `memos` 与 `restarts` 摘掉**，
//!    `terminal` 连执行 checkpoint 一起 —— 终态记录是回执，不是状态机。

use serde_json::{json, Value};

use crate::types::{AbortReason, TaskRecord};
use crate::Id;

use super::signals;
use super::state::{
    checkpoint, state_without_wake, status, NextState, TaskError, TaskStatus,
};

/// 一条记录换成新的 `state`。上游 `withState`：
///
/// 结局决定的替换（`completing` / `terminal`）**同时摘掉 memos 与 restarts**；其余状态原样保留。
pub fn with_state(record: &TaskRecord, state: Value) -> Result<TaskRecord, TaskError> {
    let status = state
        .get("status")
        .and_then(Value::as_str)
        .and_then(TaskStatus::parse)
        .ok_or_else(|| {
            TaskError::Shape(format!(
                "task {} is being written with a state that has no known status: {state}",
                record.id
            ))
        })?;
    let mut next = record.clone();
    next.state = state;
    if status.decides_outcome() {
        next.memos = None;
        next.restarts = None;
    }
    Ok(next)
}

/// 打开时的对账：活下来的 `running` 记一条 `pending`，`restarts` 加一，checkpoint 原样留着
/// （spec §5.4「Open counts every surviving running task as cut off」）。
///
/// 其余状态一个字都不改：`waiting` 继续等、`sleeping` 继续睡、`completing` 由 A2 重新判。
pub fn reconcile_open(record: &TaskRecord) -> Result<TaskRecord, TaskError> {
    if status(record)? != TaskStatus::Running {
        return Ok(record.clone());
    }
    let mut state = record.state.clone();
    state_status(&mut state, TaskStatus::Pending)?;
    let mut next = with_state(record, state)?;
    next.restarts = Some(record.restarts.unwrap_or(0) + 1);
    Ok(next)
}

/// 关闭（不是崩溃）写回 `pending` 的动作：**不加计数**。
///
/// spec §5.4：「A close is not a crash: after joining the invocations it stopped, close writes
/// those tasks back as `pending` without a count」。只有进程死 / 被驱逐 / 被 reset 才会留下
/// `running` 记录，那些由 [`reconcile_open`] 数。
pub fn close_stopped(record: &TaskRecord) -> Result<TaskRecord, TaskError> {
    if status(record)? != TaskStatus::Running {
        return Ok(record.clone());
    }
    let mut state = record.state.clone();
    state_status(&mut state, TaskStatus::Pending)?;
    // `pending` 本来就不摘 restarts，`with_state` 只做状态替换。
    with_state(record, state)
}

/// 预留把一个可跑的记录换成 `running`（spec §5.4 的 `reserved()`）：
///
/// - `pending` / `running`：只换状态，**保住 `wake`**（「a task written back as `pending`
///   keeps the wake it woke with」）；
/// - `waiting` / `sleeping`：`running` + 原 checkpoint，`wake` 丢掉（唤醒由 B1 写）；
/// - `completing` / `terminal`：不能预留，报错。
///
/// **不**在这里写 `startedAt`：章由 [`stamp_lifecycle`] 统一盖，调用点只有一处。
pub fn reserve_state(record: &TaskRecord) -> Result<TaskRecord, TaskError> {
    match status(record)? {
        TaskStatus::Pending | TaskStatus::Running => {
            let mut state = record.state.clone();
            state_status(&mut state, TaskStatus::Running)?;
            with_state(record, state)
        }
        TaskStatus::Waiting | TaskStatus::Sleeping => {
            let checkpoint = checkpoint(record).cloned().ok_or_else(|| {
                TaskError::Shape(format!("task {} has no checkpoint to resume", record.id))
            })?;
            with_state(
                record,
                json!({ "status": "running", "checkpoint": checkpoint }),
            )
        }
        TaskStatus::Completing | TaskStatus::Terminal => Err(TaskError::Shape(format!(
            "task {} cannot be reserved from {}",
            record.id,
            status(record)?.as_str()
        ))),
    }
}

/// 预留一条 **parked**（`sleeping` / `waiting`）记录：换 `running` + 写 `wake`，并把唤醒同一次提交
/// 要落的 memos（信号的 `consumed` / `expired` 标记）一起带上（spec §5.6 Wakes）。
///
/// `wake` 由调用点算好（睡眠走 [`signals::wake_sleeping`]，等任务在 [`crate::session::tasks::TaskHost`]
/// 里按 `on` 的终态算）；这个函数只负责把形状写对。已有 `wake` 的记录（`pending` 保留的）走
/// [`reserve_state`]，不走这里。
pub fn reserve_parked(
    record: &TaskRecord,
    wake: Value,
    memos: Option<Value>,
) -> Result<TaskRecord, TaskError> {
    let checkpoint = checkpoint(record)
        .cloned()
        .ok_or_else(|| TaskError::Shape(format!("task {} has no checkpoint to resume", record.id)))?;
    let mut staged = with_state(
        record,
        json!({ "status": "running", "checkpoint": checkpoint, "wake": wake }),
    )?;
    if let Some(memos) = memos {
        staged.memos = Some(memos);
    }
    Ok(staged)
}

/// 任务提交自己的下一状态。上游 `#commitState` 的判定顺序：
///
/// 1. **同一 checkpoint 再提交一次 = 不是进度**：保留当前记录（连 `wake` 一起），`restarts`
///    不动；
/// 2. 任何别的状态 = 进度：`restarts` 清零，换成新状态；
/// 3. 新状态是 `completing` / `terminal`：`memos` 与 `restarts` 一起摘掉（终态没有
///    checkpoint，`NextState` 的 JSON 里本来就不带它）。
///
/// 「下面还有活着的普通子任务 → 先写 `completing`」那条判断要看 ownership 图，属 A2（#135）；
/// 这里只负责把显式给的 `Completing` / `Terminal` 写对。
pub fn commit_state(record: &TaskRecord, next: &NextState) -> Result<TaskRecord, TaskError> {
    let current = status(record)?;
    if current.is_terminal() {
        return Err(TaskError::Shape(format!(
            "task {} already has a terminal record",
            record.id
        )));
    }
    // 一个 phase 只能以 `sleeping` 收尾：phase 在 `running` 下跑，所以只有 `running` 能睡。
    // 「phase 中间不许睡」在这里落成一条记录面判据：还没进 running（pending）或已挂起（waiting /
    // sleeping / completing）的记录不能提交睡眠。等待之后的活进下一个 phase（spec §5.6）。
    if let NextState::Sleeping {
        until, signals, ..
    } = next
    {
        if current != TaskStatus::Running {
            return Err(TaskError::Shape(format!(
                "task {} can only sleep from running (a phase ends asleep); it is {current:?}",
                record.id
            )));
        }
        // 一个睡眠要等 `until`、非空 `signals`，或两者（spec §5.6）。
        if until.is_none() && signals.is_empty() {
            return Err(TaskError::Shape(format!(
                "task {} sleep needs until, a non-empty signals list, or both",
                record.id
            )));
        }
        // 一个 key 只等一次：已消费 / 已过期的 key 上再睡要拒（spec §5.7「One wait per key」），
        // 否则一个 phase 醒后又睡同一个 key 会立刻再醒、无限循环。
        for signal_key in signals {
            let name = signals::memo_name(&signal_key.signal, &signal_key.key);
            if let Some(entry) = super::state::memo(record, &name) {
                if entry.get("consumed").and_then(Value::as_bool) == Some(true) {
                    return Err(TaskError::Shape(format!(
                        "task {} cannot sleep on signal key {}/{}: it was already consumed",
                        record.id, signal_key.signal, signal_key.key
                    )));
                }
                if entry.get("expired").and_then(Value::as_bool) == Some(true) {
                    return Err(TaskError::Shape(format!(
                        "task {} cannot sleep on signal key {}/{}: it is expired",
                        record.id, signal_key.signal, signal_key.key
                    )));
                }
            }
        }
    }
    let next_value = next.to_value();
    let same = state_without_wake(&record.state) == next_value;
    if same {
        // 不是进度：原记录一字不动（包括任务没写的 `wake`）。
        return Ok(record.clone());
    }
    let mut staged = record.clone();
    staged.restarts = None;
    with_state(&staged, next_value)
}

/// 打 abort 标记。上游 `withAbortMark`：
///
/// - `abortRequested = true`；
/// - `abortReason` 只在**原来没有标记**时接受 `restart` —— 请求（无 reason）会替换 `restart`
///   标记，而 `restart` 不许把一次请求降级；
/// - **计数重新开始**（spec §5.4）。
pub fn set_abort_mark(
    record: &TaskRecord,
    reason: Option<AbortReason>,
) -> Result<TaskRecord, TaskError> {
    if status(record)?.is_terminal() {
        return Err(TaskError::Shape(format!(
            "task {} is terminal and cannot take an abort mark",
            record.id
        )));
    }
    let mut next = record.clone();
    next.abort_requested = true;
    next.abort_reason = match reason {
        // 已经打过标记：这一次不带 reason 的意图（请求 / 级联）把 restart 换成「请求」；
        // 带 reason 的级联不许覆盖已有的请求。
        Some(AbortReason::Restart) if !record.abort_requested => Some(AbortReason::Restart),
        _ => None,
    };
    next.restarts = None;
    Ok(next)
}

/// 给一条记录盖生命周期章。上游 `#stampTimes`：
///
/// ```text
/// startedAt = previous?.startedAt ?? record.startedAt ?? (status == running ? now : 无)
/// endedAt   = previous?.endedAt   ?? record.endedAt   ?? (status == terminal ? now : 无)
/// ```
///
/// `previous` 是**同一个事务里被替换的那条**（新建时没有）。一旦写下，跨等待、`completing`
/// hold、reopen 都沿用原值；从没跑过就被孤儿化的任务（`pending` → `terminal`）只有 `endedAt`。
pub fn stamp_lifecycle(record: &TaskRecord, previous: Option<&TaskRecord>, now_ms: i64) -> TaskRecord {
    let Ok(status) = status(record) else {
        return record.clone();
    };
    let started = previous
        .and_then(|previous| previous.started_at)
        .or(record.started_at)
        .or_else(|| (status == TaskStatus::Running).then_some(now_ms));
    let ended = previous
        .and_then(|previous| previous.ended_at)
        .or(record.ended_at)
        .or_else(|| status.is_terminal().then_some(now_ms));
    let mut next = record.clone();
    next.started_at = started;
    next.ended_at = ended;
    next
}

/// 「任务自己换过状态」：把一条记录里与状态机无关的进度（`restarts`）清掉。
///
/// 公开给 A2：调度器把任务写回 `pending` 时用 [`close_stopped`] / [`reconcile_open`]，
/// 「任务提交了新 checkpoint」走 [`commit_state`]；这条给「手工推进」的调用点留一个明确的
/// 名字，省得有人直接 `record.restarts = None`。
pub fn progressed(record: &TaskRecord) -> TaskRecord {
    let mut next = record.clone();
    next.restarts = None;
    next
}

/// 把 `state.status` 换掉；`state` 不是对象就报错，不靠 `Value` 索引的隐式建对象。
fn state_status(state: &mut Value, status: TaskStatus) -> Result<(), TaskError> {
    if !state.is_object() {
        return Err(TaskError::Shape(format!(
            "task state is not an object: {state}"
        )));
    }
    let map = state
        .as_object_mut()
        .expect("checked that the state is an object");
    map.insert("status".to_string(), json!(status.as_str()));
    Ok(())
}

/// 一条终态记录吗？纯读口，给投影 / 扫描层用。
pub fn is_terminal(record: &TaskRecord) -> bool {
    matches!(status(record), Ok(TaskStatus::Terminal))
}

/// `waiting` 里等的那些任务（给 A2 的 join 校验读）。
pub fn waiting_on(record: &TaskRecord) -> Option<Vec<Id>> {
    record
        .state
        .get("on")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
}