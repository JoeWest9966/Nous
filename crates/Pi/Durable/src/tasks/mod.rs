//! `tasks`：**任务记录的机器**（上游 spec §2 / §5.1 / §5.3 / §5.4 的记录部分，票 #133 / A1）。
//!
//! 这一层只回答「一条 `TaskRecord` 在某个事件之后该长什么样」：
//!
//! | 事件 | 入口 | 判据 |
//! |---|---|---|
//! | 打开一条会话 | [`machine::reconcile_open`] | 活着的 `running` 记 `pending`，`restarts` +1，checkpoint 不变 |
//! | 正常关闭 | [`machine::close_stopped`] | 写回 `pending`，**不加**计数 |
//! | 预留 | [`machine::reserve_state`] + [`stamp_lifecycle`] | 第一次进 `running` 盖 `startedAt` |
//! | 任务提交状态 | [`machine::commit_state`] | 同一 checkpoint 不算进度；换状态清 `restarts`；结局摘 `memos` |
//! | abort 标记 | [`machine::set_abort_mark`] | 计数重新开始；请求替换 `restart` 标记 |
//! | 到重启上限 | [`limit`] | 扩展 kind faulted；`afterTool` 不再跑；run 按 `runFailure` 结算 |
//! | 定义版本变化 | [`version::resolve`] | 定义旧 → `task_too_old`；定义新 → 只走相邻迁移链 |
//! | 睡觉等时间 | [`sleep`] / [`machine::commit_state`] | 以 `{status: sleeping, until, checkpoint}` 结束一个 phase（B1 #138） |
//! | 睡在 signal 上 / 等任务 | [`signals`] / [`machine::commit_state`] | 睡眠带 `signals`，预留写 `wake`（signal / expired / tasks，B2 #139） |
//!
//! ## 边界（票面原话）
//!
//! **不做调度器（A2 #135）、不做工具 park（B3 #140）。**
//! 所以这里没有预留循环、没有 ownership 图（`effect` 里只读 owner 边判 hold）、没有 abort 级联。
//! `pending` 也不从 [`state::NextState`] 走 —— 只有对账与交接会写它。effect sandwich
//! （A5 #134）在 [`effect`] 与 `session::tasks::TaskHost` 的 `commit_intent` / `finish_tool` 里。
//! Signals（等外部世界的唯一通道）在 [`signals`]（B2 #139）；睡眠可以只等 `until`、只等
//! `signals`，或两者都等，唤醒那次预留把 `wake` 与 consumed/expired 标记一起落库。
//!
//! ## 存储层的不透明约定没变
//!
//! `TaskRecord.state` / `memos` 在**存储层**仍然原样存、原样取（`docs/storage.md` §12.5）；
//! 解释它们的是本模块。判据「写进去的 JSON 与读出来的一字不差」仍由存储层那侧的测试钉着，
//! 这里只钉语义。
//!
//! ## 生命周期章来自注入的钟
//!
//! [`machine::stamp_lifecycle`] 收 `now_ms`，不读 `SystemTime`。提交点
//! [`crate::session::tasks::TaskHost`] 在打开时拿一个 [`crate::harness::clock::Clock`]，
//! 整条会话的章都从它来（上游 `HarnessOptions.now` 的同一条纪律）。

pub mod effect;
pub mod defs;
pub mod compaction;
pub mod generation;
pub mod generation_hooks;
pub mod graph;
pub mod hooks;
pub mod limit;
pub mod machine;
pub mod signals;
pub mod ownership;
pub mod report;
pub mod runtime;
pub mod scheduler;
pub mod sleep;
pub mod state;
pub mod tool;
pub mod version;

pub use effect::{
    aborted_outcome, completed_outcome, execute_checkpoint, failed_outcome, interrupted_outcome,
    nested_outcome, recover, tool_finish_batch, tool_phase, tool_result_entry, EffectError, Recovery,
    Replay, ToolPhase, ToolResultEntry,
};
pub use defs::{
    AbortHandler, DefinitionIdentity, EmptyRegistry, FnAbort, FnPhase, HandlerFut, PhaseHandler,
    Release, ReleaseGate, StaticRegistry, TaskRegistry, TaskSpec,
};
pub use report::{
    NoReports, RecordingReports, ReportSink, ReportTask, TaskReport, TaskReportKind,
};
pub use graph::{TaskGraph, TaskGraphNode, TaskGraphState};
pub use ownership::{has_intent, OwnershipIndex};
pub use runtime::{Committed, EntryDraft, InvocationMode, InvocationSignal, TaskRuntime};
pub use crate::session::WorldStamp;
pub use scheduler::{
    AbortOutcome, Scheduler, SchedulerError, TaskInspection,
};
pub use limit::{
    abort_handler_cut_off_message, after_tool_runs, cut_off_count, cut_off_too_often,
    faulted_outcome, generation_cut_off_message, restart_limit_outcome,
    restart_limit_run_failure, task_cut_off_message, tool_cut_off_message, RestartLimit,
    DEFAULT_RESTART_LIMIT, LIMITS_RESTARTS,
};
pub use machine::{
    close_stopped, commit_state, is_terminal, progressed, reconcile_open, reserve_parked,
    reserve_state, set_abort_mark, stamp_lifecycle, waiting_on, with_state,
};
pub use state::{
    checkpoint, memo, memos, outcome, outcome_status, sleep_deadline, state_without_wake, status,
    wake, BlockedReason, CommitError, JoinPolicy, NextState, OutcomeStatus, TaskError, TaskStatus,
};
pub use hooks::{
    approval_unavailable, hook_snapshot, run_after_chain, run_before_chain, BeforeOutcome,
    Decision, GateSleep, HookApi, HookClass, HookError, NoToolHooks, ParentCall, StaticToolHooks,
    ToolCall, ToolHook, ToolHookRegistry, APPROVAL_UNAVAILABLE,
};
pub use generation_hooks::{
    after_tools_terminate, hook_task, CompactDecision, GenerationHook, GenerationHookRegistry,
    HookAsk, HookName, HookReport, HookTask, HookTaskRequest, NoGenerationHooks,
    StaticGenerationHooks, YieldAnswer,
};
pub use sleep::{due_sleeps, wake_of, wakeup_at, Wake};
pub use signals::{
    define_signal, deliver, read_state, signal_keys, signal_migrator, RegistryError,
    SignalAccessError, SignalDefinition, SignalError, SignalKey, SignalMigrator, SignalRegistry,
    SignalResult, SignalState, SignalToken, StaticSignalRegistry,
};
pub use tool::{
    tool_registry, tool_spec, drive_to_stable, outcome_of, start, EmptyBackend, ResolvedTool,
    ToolBackend, ToolCallSpec, ToolExecutionResult, ToolRun, ToolRunRequest, ToolTaskInput,
    ToolTaskOutcome, TOOL_TASK, TOOL_TASK_VERSION,
};
pub use version::{
    check_migrated, missing_migration_message, reservable, resolve, MigratedTask, Resolution,
    TaskDefinition, TaskMigrator,
};