//! 重启上限（spec §5.4 的 `settings.restartLimit` + §7.2 的 `afterTool` 例外，票 #133）。
//!
//! `TaskRecord.restarts` 是「连续被掐断、任务自己没换过状态」的次数（[`super::machine`] 维护）。
//! 到上限时**不无限重跑**：
//!
//! - 扩展自己注册的 `kind`：调度器把它结算成 `faulted`，detail `{reason: "restart_limit"}`；
//! - 内置任务（`pi.generation` / `pi.tool` / `pi.compaction`）自己结束（它们各有一段清理），
//!   这一票只给它们**判据与话术**，相位里的「检查点在哪里查」归 A3；
//! - `afterTool` 链在上限**之后**不再跑（§7.2「Once the task's restarts exceed
//!   `settings.restartLimit`, the chain no longer runs」）—— 链本身可能就是把任务掐断的原因。
//!
//! 时间/计数的表示只用 `i64`：库里 `restarts` 就是 `i64`，`Infinity` 落成
//! [`RestartLimit::Unlimited`]。

use serde_json::{json, Value};

use crate::harness::live::{RunFailure, RunFailureReason};
use crate::types::TaskRecord;
use crate::Id;

/// `settings.restartLimit` 的默认值（spec §5.4：default 5）。
pub const DEFAULT_RESTART_LIMIT: i64 = 5;

/// 内置任务里**自己结束**（而不是被调度器 faulted）的那三种 kind。上游 `LIMITS_RESTARTS`。
pub const LIMITS_RESTARTS: [&str; 3] = ["pi.compaction", "pi.generation", "pi.tool"];

/// 这个 kind 是内置任务吗（spec §7.2：`pi.*` 是内置，`hookTask` 一律拒绝它们）。
pub fn is_builtin(kind: &str) -> bool {
    kind.starts_with("pi.")
}

/// 上限。上游 `number`，`Infinity` 表示永不因此结束任务。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartLimit {
    Unlimited,
    At(i64),
}

impl Default for RestartLimit {
    fn default() -> Self {
        Self::At(DEFAULT_RESTART_LIMIT)
    }
}

impl RestartLimit {
    /// 到上限了吗。`Unlimited` 永远为假。
    pub fn reached(self, record: &TaskRecord) -> bool {
        match self {
            Self::Unlimited => false,
            Self::At(limit) => record.restarts.unwrap_or(0) >= limit,
        }
    }

    /// 还能做「结束时的清理」吗（上游 `salvageable`：**只在上限之内或正好在上限**）。
    ///
    /// 超过上限之后，清理本身可能就是把任务掐断的原因，所以任务直接结束、不做清理。
    pub fn salvageable(self, record: &TaskRecord) -> bool {
        match self {
            Self::Unlimited => true,
            Self::At(limit) => record.restarts.unwrap_or(0) <= limit,
        }
    }

    /// 这个 kind 到上限时会自己结束（内置任务），而不是被调度器 faulted。
    pub fn ends_itself(self, kind: &str) -> bool {
        LIMITS_RESTARTS.contains(&kind)
    }
}

/// `afterTool` 链还跑吗（§7.2 的例外）。**超过上限之后不跑**，正好在上限时跑。
pub fn after_tool_runs(limit: RestartLimit, record: &TaskRecord) -> bool {
    limit.salvageable(record)
}

/// 「被掐断几次」的人话：`once` / `3 times in a row`。上游 `cutOffCount`。
pub fn cut_off_count(restarts: Option<i64>) -> String {
    match restarts.unwrap_or(0) {
        1 => "once".to_string(),
        many => format!("{many} times in a row"),
    }
}

/// 扩展 kind 被调度器 faulted 时的消息（上游 scheduler.ts 的原文）。
pub fn task_cut_off_message(record: &TaskRecord) -> String {
    format!(
        "Task {} ({}) was cut off {} times without progress",
        record.id,
        record.kind,
        record.restarts.unwrap_or(0)
    )
}

/// abort 处理被掐断到上限时的消息（上游同一处）。
pub fn abort_handler_cut_off_message(record: &TaskRecord) -> String {
    format!(
        "Abort handler of task {} ({}) was cut off {} times",
        record.id,
        record.kind,
        record.restarts.unwrap_or(0)
    )
}

/// 工具调用到上限时的结果消息（spec §5.4 表格里的原话）。
pub fn tool_cut_off_message(tool: &str, record: &TaskRecord) -> String {
    format!(
        "Tool {tool} was interrupted {}; it is not run again",
        cut_off_count(record.restarts)
    )
}

/// 生成到上限时的消息（`RunFailure.detail` 与终态错误共用）。
pub fn generation_cut_off_message(record: &TaskRecord, phase: &str) -> String {
    format!(
        "The generation was interrupted {} in its {phase} phase",
        cut_off_count(record.restarts)
    )
}

/// `failed` 结局 + `restart_limit` 诊断载荷。上游每个到上限的终态都是这个形状。
pub fn faulted_outcome(message: impl Into<String>) -> Value {
    json!({
        "status": "failed",
        "error": {
            "message": message.into(),
            "detail": { "reason": "restart_limit" },
        },
    })
}

/// 扩展 kind 在预留时被掐断到上限：直接写成终态 `faulted`。
pub fn restart_limit_outcome(record: &TaskRecord) -> Value {
    faulted_outcome(task_cut_off_message(record))
}

/// 一轮生成到上限没答上：写进 `pi.live.runFailure`（spec §8.2/§8.3）。
///
/// `detail` 是「哪一段被掐断、掐了几次」；`inputs` 是这一轮按 `unanswered` 结算的输入。
pub fn restart_limit_run_failure(
    task_id: Id,
    inputs: Vec<Id>,
    first: Option<Id>,
    detail: impl Into<String>,
) -> RunFailure {
    RunFailure {
        task_id,
        inputs,
        reason: RunFailureReason::RestartLimit,
        detail: Some(detail.into()),
        first,
    }
}

/// 这条记录到上限了吗（`restarts` 缺席 = 从没被掐断）。
pub fn cut_off_too_often(limit: RestartLimit, record: &TaskRecord) -> bool {
    record.restarts.is_some() && limit.reached(record)
}