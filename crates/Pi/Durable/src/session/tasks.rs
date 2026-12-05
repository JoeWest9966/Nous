//! 任务记录在**会话线上**的提交点（票 #133 / A1）。
//!
//! [`crate::tasks`] 是纯机器；这里负责「读已提交的记录 → 算下一版 → 一次提交 → 发布」。
//! 名字叫 `TaskHost` 而不是 `TaskRuntime`：上游的 `TaskRuntime` 把 `Tx` 交给任务代码，本库
//! 没有 `Tx`（提交是一批写），而且这一票**不跑任务代码**（调度器是 A2 #135）。
//!
//! ## 一个会话一个钟
//!
//! 打开时拿一个 [`Clock`]，之后这条会话上所有 `startedAt` / `endedAt` 都从它来。上游的
//! `HarnessOptions.now` 同一条纪律；本库不在 `TaskHost` 里读 `SystemTime`。
//! 把钟放在这里而不是 `Session` 的构造器上，是为了不动 `Session` 那条被判据钉住的公开面
//! （`tests/session.rs` 的 A3 表）；决定记在 `docs/decisions.md`。A2 的 scheduler 会把自己
//! 的 harness 钟原样传进来，仍是「一个会话一个钟」。
//!
//! ## 读改写要在同一把锁里
//!
//! 每个写方法都**先拿 `Session` 的存储锁，再读、再提交** —— 读完立刻放手再提交，会让两个
//! 并发候选各自读到「还没有」然后都写（memo 的 first-writer-wins 直接破了）。`Session::commit`
//! 自己也是同一把锁，所以这里的读改写与别的提交不可能交错。

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::harness::clock::Clock;
use crate::harness::submissions::{self, AdmissionOutcome, RuntimeAdmissionError};
use crate::session::commands::{commit_and_publish, CommandError};
use crate::session::{ConversationStamp, Session, SessionError, StampCheck, WorldStamp};
use crate::storage::commit::ConversationQuery;
use crate::storage::documents::DocumentPoint;
use crate::storage::scans::{DocumentQuery, TaskQuery};
use crate::storage::writes::StorageWrite;
use crate::tasks::runtime::{Committed, EntryDraft};
use crate::tasks::effect::{self, Recovery, Replay, ToolResultEntry};
use crate::tasks::limit::{self, RestartLimit};
use crate::tasks::machine;
use crate::tasks::signals::{self, SignalKey, SignalRegistry, SignalResult, SignalState, SignalToken};
use crate::tasks::ownership::OwnershipIndex;
use crate::tasks::sleep::{self, Wake};
use crate::tasks::state::{
    self, BlockedReason, CommitError, JoinPolicy, NextState, TaskError, TaskStatus,
};
use crate::tasks::version::{self, Resolution, TaskDefinition, TaskMigrator};
use crate::types::{AbortReason, SubmissionDraft, TaskRecord};
use crate::{Id, ScanOrder, Storage, StorageError};

/// 一条新任务的输入。上游 `Tx.createTask()` 的入参在记录面上的那部分。
#[derive(Clone, Debug, PartialEq)]
pub struct NewTask {
    pub conversation_id: Id,
    pub kind: String,
    pub version: i64,
    pub input: Value,
    /// 父任务；由会话自己拥有的任务没有。
    pub owner: Option<Id>,
    /// 会话自带的任务是否被排进普通 idle 等待 / 会话 abort / 级联之外。
    pub background: bool,
    /// 「只在内存里等它，重启后不接着跑」。落到记录上只在为 `true` 时出现。
    pub abandon_on_restart: bool,
    /// 初始 checkpoint（上游 `definition.initial(input)` 的产物）。
    pub checkpoint: Value,
}

impl NewTask {
    pub fn new(conversation_id: Id, kind: impl Into<String>, checkpoint: Value) -> Self {
        Self {
            conversation_id,
            kind: kind.into(),
            version: 1,
            input: Value::Null,
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint,
        }
    }
}

/// 预留的结果。上游 `Resolution`（`ready` / `blocked`）+「到上限被结算」。
#[derive(Clone, Debug, PartialEq)]
pub enum ReserveOutcome {
    /// 记成 `running`（迁移过的记录也在里面）。
    Running(TaskRecord),
    /// 定义接不下：记录**一个字没写**，原因照 spec §5.4 的三个值。
    Blocked {
        record: TaskRecord,
        reason: BlockedReason,
        message: String,
    },
    /// 连续被掐断到 `restartLimit`，扩展 kind 不再跑：已写终态 `faulted`。
    Settled(TaskRecord),
}

/// 预留的**决策结果**：该写什么 + 写完之后的结果面。
///
/// [`TaskHost::reserve_plan`] 产出它，[`TaskHost::reserve`] 在同一把锁里直接提交，
/// 调度器的决策区（`Scheduler::run_task`）则把它放进 `Session::commit_with` 的应用段。
#[derive(Debug)]
pub(crate) enum ReservePlan {
    Running {
        record: TaskRecord,
        writes: Vec<StorageWrite>,
    },
    Blocked {
        record: TaskRecord,
        reason: BlockedReason,
        message: String,
    },
    Settled {
        record: TaskRecord,
        writes: Vec<StorageWrite>,
    },
}

impl ReservePlan {
    pub(crate) fn writes(&self) -> &[StorageWrite] {
        match self {
            ReservePlan::Running { writes, .. } | ReservePlan::Settled { writes, .. } => writes,
            ReservePlan::Blocked { .. } => &[],
        }
    }

    pub(crate) fn into_outcome(self) -> ReserveOutcome {
        match self {
            ReservePlan::Running { record, .. } => ReserveOutcome::Running(record),
            ReservePlan::Blocked {
                record,
                reason,
                message,
            } => ReserveOutcome::Blocked {
                record,
                reason,
                message,
            },
            ReservePlan::Settled { record, .. } => ReserveOutcome::Settled(record),
        }
    }
}

/// 任务提交点的失败。
#[derive(Debug)]
pub enum TaskHostError {
    Task(TaskError),
    Command(CommandError),
}

impl From<TaskError> for TaskHostError {
    fn from(error: TaskError) -> Self {
        Self::Task(error)
    }
}

impl From<signals::SignalAccessError> for TaskHostError {
    fn from(error: signals::SignalAccessError) -> Self {
        // 短码留在文案里（`no_definition:` / `owner_unavailable:` …），判据与日志都按它读；
        // 它绝不是 `missing_task` —— 那是「任务记录不存在」。
        Self::Task(TaskError::Shape(error.to_string()))
    }
}

impl From<effect::EffectError> for TaskHostError {
    fn from(error: effect::EffectError) -> Self {
        Self::Task(TaskError::Shape(error.0))
    }
}

impl From<CommandError> for TaskHostError {
    fn from(error: CommandError) -> Self {
        Self::Command(error)
    }
}

impl From<StorageError> for TaskHostError {
    fn from(error: StorageError) -> Self {
        Self::Command(CommandError::from(error))
    }
}

impl From<SessionError> for TaskHostError {
    fn from(error: SessionError) -> Self {
        Self::Command(CommandError::from(error))
    }
}

impl std::fmt::Display for TaskHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Task(error) => write!(f, "{error}"),
            Self::Command(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for TaskHostError {}

/// 工具结果怎样收场。
///
/// 注意：`isError` 的结果仍可 `Completed`（spec §8.4「An `isError` result still completes」）；
/// `Interrupted` 只属于 replay-unsafe 的恢复。`Failed` 是 `execute()` 抛错。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolOutcome {
    Completed,
    Failed,
    Interrupted,
    /// 被 abort（park 期间被停 / 醒来后被掐断 / abort handler 跑完 `afterTool` 链）：终态 `aborted`
    /// （spec §8.4 abort handler，B3 #140 + C3 #146）。
    Aborted,
}

/// 一次工具任务的**回执形状**（spec §7.3 `ToolTaskResult`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolReceipt {
    /// 模型发起的调用：追一条 `pi.tool-result` entry，回执带 `entryId`（版本 1 形状，控制器与
    /// 现有判据都按 `outcome.result.entryId` 读）。
    Model,
    /// 嵌套调用（`executeTool()`）：**不追加 entry**，结果写进调用方的 `NestedCallDoc` 成员，
    /// 回执是 `{ kind: "nested" }`。结果本身由调用方在边界（`extra`）里写好。
    Nested { parent_task: Id, key: String },
}

/// 一次工具终态提交的输入。`submission` 是「由它 settle 的 submission」收口后的记录。
#[derive(Clone, Debug)]
pub struct ToolFinishPlan {
    pub result: ToolResultEntry,
    pub outcome: ToolOutcome,
    pub submission: Option<Value>,
    /// 回执形状：默认模型发起的调用。
    pub receipt: ToolReceipt,
    /// 与终态**同一次提交**的额外写（嵌套调用的结果文档 + `pi.live.nestedTools` 槽）。
    /// 放进这一批而不是写两次：崩溃后不会出现「任务终态了、结果没落文档」。
    pub extra: Vec<StorageWrite>,
    /// 控制面（#160 A，spec §7.3 `ToolTaskResult.control`）：只在 completed 时落进回执，
    /// 供 generation 的工具轮谈 terminate / handoff。
    pub control: Option<Value>,
    /// 模型发起的调用的**槽收尾**（#160 A，spec §8.4「结果提交 marks the slot done」）：
    /// entry id 由提交点铸出来之后才填得进槽，所以放在这里而不是 `extra`。
    pub slot: Option<ToolSlotFinish>,
}

/// 一次模型调用的槽收尾素材：`pi.live` 的文档 id、槽的 callId、提交前读到的快照、
/// 它名下嵌套槽的父任务（一并删，同一份 draft）。
#[derive(Clone, Debug)]
pub struct ToolSlotFinish {
    pub live: Id,
    pub call_id: String,
    pub snapshot: crate::StoredDocument,
    /// 结果提交同时删掉这个任务名下的嵌套槽呈现（None = 只收槽）。
    pub nested_parent: Option<Id>,
}

impl ToolFinishPlan {
    /// 正常完成（`isError` 与否都能用，看 `result.is_error`）。
    pub fn completed(result: ToolResultEntry) -> Self {
        Self {
            result,
            outcome: ToolOutcome::Completed,
            submission: None,
            receipt: ToolReceipt::Model,
            extra: Vec::new(),
            control: None,
            slot: None,
        }
    }

    /// 嵌套调用（spec §7.3）：不追加 entry，结果写进调用方的 `NestedCallDoc`。
    pub fn nested(
        result: ToolResultEntry,
        outcome: ToolOutcome,
        parent_task: Id,
        key: impl Into<String>,
        extra: Vec<StorageWrite>,
    ) -> Self {
        Self {
            result,
            outcome,
            submission: None,
            receipt: ToolReceipt::Nested {
                parent_task,
                key: key.into(),
            },
            extra,
            control: None,
            slot: None,
        }
    }

    /// 同一批里额外写的东西（嵌套调用的结果文档 / 槽）。
    #[must_use]
    pub fn with_extra(mut self, extra: Vec<StorageWrite>) -> Self {
        self.extra = extra;
        self
    }

    pub fn with_outcome(mut self, outcome: ToolOutcome) -> Self {
        self.outcome = outcome;
        self
    }

    /// 把「由它 settle 的 submission」带进同一批写。
    pub fn settling(mut self, submission: Value) -> Self {
        self.submission = Some(submission);
        self
    }

    /// 带控制面（只对 completed 的模型调用生效）。
    #[must_use]
    pub fn with_control(mut self, control: Option<Value>) -> Self {
        self.control = control;
        self
    }

    /// 带模型调用的槽收尾（`done` + `entry` 与结果 entry 同一提交，#160 A）。
    #[must_use]
    pub fn with_slot(mut self, slot: ToolSlotFinish) -> Self {
        self.slot = Some(slot);
        self
    }
}

/// 一次工具终态提交的结果：要么先落 `completing` hold，要么直接终态。
#[derive(Clone, Debug, PartialEq)]
pub enum ToolFinish {
    /// 任务自有工作还活着：结果 entry / submission 已经落下，但终态 record、文档退役、等待者
    /// 要等最后一次 `finalize_completing`（spec §5.5 rule 4）。
    Completing(TaskRecord),
    /// 四件事一次提交全部落定。
    Terminal(TaskRecord),
}

impl ToolFinish {
    pub fn record(&self) -> &TaskRecord {
        match self {
            Self::Completing(record) | Self::Terminal(record) => record,
        }
    }

    pub fn is_completing(&self) -> bool {
        matches!(self, Self::Completing(_))
    }
}

/// 工具执行闭包的身份（`pi.tool-result` entry 的 `toolCallId` / `toolName`）。
#[derive(Clone, Debug)]
pub struct ToolExecSpec {
    pub tool_call_id: String,
    pub tool_name: String,
}

/// 工具执行闭包给回的结果。`content` 是 content part 数组。
#[derive(Clone, Debug)]
pub struct ToolExecOutput {
    pub content: Value,
    pub diagnostics: Option<Value>,
    /// 工具自报的 `usage`（spec §8.4 / §8.6）：提交点记进 `pi.usage.tools[<工具名>]`。
    pub usage: Option<Value>,
}

impl ToolExecOutput {
    /// 一段纯文本结果。
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: json!([{ "type": "text", "text": text.into() }]),
            diagnostics: None,
            usage: None,
        }
    }
}

/// 一条会话上的任务提交点。见模块文档。
pub struct TaskHost {
    session: Arc<Session>,
    clock: Arc<dyn Clock>,
    limit: RestartLimit,
    /// signal 定义表（#160 C）：名字 / 版本 / schema / `migrate` / 归属的唯一解析来源。
    /// `None` = 这个装配没接注册表，按 token 调的旧面照旧可用。
    signals: Option<Arc<dyn SignalRegistry>>,
}

impl TaskHost {
    /// 用这条会话打开时的那口钟。`restartLimit` 取默认 5；A2 会把 `settings.restartLimit`
    /// 经 [`with_restart_limit`](Self::with_restart_limit) 传进来。
    pub fn new(session: Arc<Session>, clock: Arc<dyn Clock>) -> Self {
        Self {
            session,
            clock,
            limit: RestartLimit::default(),
            signals: None,
        }
    }

    pub fn with_restart_limit(mut self, limit: RestartLimit) -> Self {
        self.limit = limit;
        self
    }

    /// 接上 signal 注册表（宿主装配一次；判据里注入带 `migrate` 的定义）。
    pub fn with_signal_registry(mut self, registry: Arc<dyn SignalRegistry>) -> Self {
        self.signals = Some(registry);
        self
    }

    /// 当前接的 signal 注册表（`None` = 没接）。
    pub fn signal_registry(&self) -> Option<Arc<dyn SignalRegistry>> {
        self.signals.clone()
    }

    /// 装一批 signal 定义到注册表。没接注册表 → [`RegistryError::ReadOnly`]（诚实报，不假装装上了）。
    pub fn publish_signals(
        &self,
        definitions: impl IntoIterator<Item = signals::SignalDefinition>,
    ) -> Result<(), signals::RegistryError> {
        let Some(registry) = &self.signals else {
            return Err(signals::RegistryError::ReadOnly);
        };
        registry.publish(definitions.into_iter().collect())
    }

    /// 按名字解析出投递 / 读取用的 token（注册表是唯一来源）。
    pub fn resolve_signal(&self, name: &str) -> Result<SignalToken, signals::SignalAccessError> {
        match &self.signals {
            Some(registry) => registry.token_or_error(name),
            None => Err(signals::SignalAccessError::NoDefinition {
                signal: name.to_string(),
            }),
        }
    }

    pub fn restart_limit(&self) -> RestartLimit {
        self.limit
    }

    /// 这口钟现在几毫秒。生命周期章唯一的时间来源。
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms() as i64
    }

    /// 这条会话打开时的那口钟。`Harness`（唤醒驱动）用它算 `wake()` 与定时器，保证「一个会话
    /// 一个钟」不会分叉成两口。
    pub fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    /// 建一条 `pending` 任务。id 由 `Storage::mint_id` 铸（与下一批写在同一个事务里推进）。
    ///
    /// `conversation_id = 0` 是调度器心跳那类「没有会话行」的记录（`nous.dispatcher.tick`），
    /// 不校验会话存在。
    pub async fn create(&self, new: NewTask) -> Result<TaskRecord, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let id = {
            let storage = storage_mut(&mut guard)?;
            if new.conversation_id != 0 && storage.conversation(new.conversation_id)?.is_none() {
                return Err(CommandError::NotFound(format!(
                    "conversation {} does not exist",
                    new.conversation_id
                ))
                .into());
            }
            storage.mint_id()?
        };
        let record = new_record(&new, id, self.now_ms());
        self.write_record(&mut guard, &record).await?;
        Ok(record)
    }

    /// 一条任务记录（已提交的那一版）。
    pub async fn load(&self, id: Id) -> Result<Option<TaskRecord>, TaskHostError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(closed())?;
        match storage.task(id)? {
            None => Ok(None),
            Some(value) => Ok(Some(record_of(value, id)?)),
        }
    }

    /// 这条会话里全部活着的任务（`status` 升序、`id` 升序）。给判据与 A2 的装载用。
    pub async fn live(&self) -> Result<Vec<TaskRecord>, TaskHostError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(closed())?;
        live_records(storage)
    }

    /// 打开时的对账（spec §5.4）：活下来的 `running` 记 `pending` + `restarts` 加一，
    /// checkpoint 与 `wake` 原样留着。一次提交写完全部对账结果（上游 `open()` 同一条）。
    ///
    /// 返回对账之后全部活着的任务。`sleeping` / `waiting` / `completing` 不动 —— 它们的
    /// 重新评估属 A2 / B1。
    pub async fn open(&self) -> Result<Vec<TaskRecord>, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = {
            let storage = storage_mut(&mut guard)?;
            live_records(storage)?
        };
        let now = self.now_ms();
        let mut writes = Vec::new();
        let mut reconciled = Vec::with_capacity(current.len());
        for record in current {
            let next = machine::reconcile_open(&record)?;
            let next = machine::stamp_lifecycle(&next, Some(&record), now);
            if next != record {
                writes.push(StorageWrite::Task(to_value(&next)?));
            }
            reconciled.push(next);
        }
        if !writes.is_empty() {
            commit_and_publish(&self.session, &mut guard, writes).await?;
        }
        Ok(reconciled)
    }

    /// **关闭（不是崩溃）**：把还记着 `running` 的任务写回 `pending`，**不加计数**
    /// （spec §5.4：只有进程死 / 被驱逐 / 被 reset 才留 `running`）。返回写回了几条。
    pub async fn close(&self) -> Result<usize, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let running = {
            let storage = storage_mut(&mut guard)?;
            scan_status(storage, TaskStatus::Running)?
        };
        let now = self.now_ms();
        let mut writes = Vec::new();
        for record in &running {
            let next = machine::close_stopped(record)?;
            let next = machine::stamp_lifecycle(&next, Some(record), now);
            writes.push(StorageWrite::Task(to_value(&next)?));
        }
        let count = writes.len();
        if !writes.is_empty() {
            commit_and_publish(&self.session, &mut guard, writes).await?;
        }
        Ok(count)
    }

    /// 任务提交自己的下一状态（上游 `runtime.commit(() => next)`）。返回已提交的记录。
    pub async fn commit_state(&self, id: Id, next: NextState) -> Result<TaskRecord, TaskHostError> {
        self.commit_state_with(id, next, Vec::new()).await
    }

    /// 同 [`commit_state`](Self::commit_state)，但把 `extra` 里的其它写与这条任务记录**放进
    /// 同一个事务**一起提交（上游 `runtime.commit()` 返回 `sleeping` 时「与同一批其它写一起
    /// 提交」的那条）。任何一条写被拒，整批都不落库（`commit_and_publish` 的语义）。
    pub async fn commit_state_with(
        &self,
        id: Id,
        next: NextState,
        extra: Vec<StorageWrite>,
    ) -> Result<TaskRecord, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id)?;
        let staged = machine::commit_state(&current, &next)?;
        let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
        let mut writes = vec![StorageWrite::Task(to_value(&staged)?)];
        writes.extend(extra);
        commit_and_publish(&self.session, &mut guard, writes).await?;
        Ok(staged)
    }

    /// **睡到 `until`（epoch ms，注入钟的值）再从 `checkpoint` 续跑**（spec §5.6，B1）。
    ///
    /// 一次 commit 落 `{ status: "sleeping", until, checkpoint }`。一个 phase 只能以它收尾
    /// —— [`machine::commit_state`] 只接受从 `running` 提交睡眠；`pending` / `waiting` 等记录
    /// 来睡会报 `Shape`。deadline 用调用方给的值（`until`）原样落库，所以调用点要用
    /// [`now_ms`](Self::now_ms) / [`sleep_for`](Self::sleep_for) 算，别自己读 `SystemTime`。
    pub async fn sleep_until(
        &self,
        id: Id,
        until: u64,
        checkpoint: Value,
    ) -> Result<TaskRecord, TaskHostError> {
        self.commit_state(
            id,
            NextState::Sleeping {
                checkpoint,
                until: Some(until),
                signals: Vec::new(),
            },
        )
        .await
    }

    /// **睡在 signal 上（可选同时等时间）**（spec §5.7）。`until` 为 `None` 时只等 signal；
    /// `signals` 为空时只等时间（等价 [`sleep_until`](Self::sleep_until)）。两个都空由
    /// [`machine::commit_state`] 拒绝。
    pub async fn sleep_signals(
        &self,
        id: Id,
        signals: Vec<SignalKey>,
        until: Option<u64>,
        checkpoint: Value,
    ) -> Result<TaskRecord, TaskHostError> {
        self.commit_state(
            id,
            NextState::Sleeping {
                checkpoint,
                until,
                signals,
            },
        )
        .await
    }

    /// [`sleep_until`](Self::sleep_until) 的便利形：从现在起睡 `ms` 毫秒。deadline 由注入钟
    /// 算出（`now + ms`），不是墙钟。
    pub async fn sleep_for(
        &self,
        id: Id,
        ms: u64,
        checkpoint: Value,
    ) -> Result<TaskRecord, TaskHostError> {
        let until = (self.now_ms().max(0) as u64).saturating_add(ms);
        self.sleep_until(id, until, checkpoint).await
    }

    // ── Signals（B2 #139） ────────────────────────────────────────────────────────

    /// **`harness.signal()` 的记录面**：在自己的 commit 里把一个值投给一条活任务，返回
    /// [`SignalResult`] 的五个值之一。值不存在时 `not_found`（不报错）。
    ///
    /// 读改写与提交在同一把存储锁里，所以两个并发投递不会都读到「还没有」。
    pub async fn signal(
        &self,
        id: Id,
        token: &SignalToken,
        key: &str,
        value: Value,
    ) -> Result<SignalResult, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = {
            let storage = storage_mut(&mut guard)?;
            match storage.task(id)? {
                None => return Ok(SignalResult::NotFound),
                Some(value) => record_of(value, id)?,
            }
        };
        let delivery = signals::deliver(
            &current,
            token,
            key,
            &value,
            self.now_ms().max(0) as u64,
        )?;
        if let Some(staged) = delivery.record {
            let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
            self.write_record(&mut guard, &staged).await?;
        }
        Ok(delivery.result)
    }

    /// **按名字投递**（#160 C）：token 从注册表解析，宿主 / 传输层不再自带一份版本与 schema。
    ///
    /// 名字没注册 → [`SignalAccessError::NoDefinition`]（不是 `not_found`：那是任务记录不存在）。
    pub async fn signal_named(
        &self,
        id: Id,
        name: &str,
        key: &str,
        value: Value,
    ) -> Result<SignalResult, TaskHostError> {
        let token = self.resolve_signal(name)?;
        self.signal(id, &token, key, value).await
    }

    /// **`tx.signal()`**：在自己的 commit 里算好投递，**只构造不提交**，把任务记录写交回给调用点
    /// —— 调用点把它放在该 commit 的**第一个表写**之前（与上游「`tx.signal()` comes before the
    /// commit's first table write」一致；之后再做读会抛 `ReadAfterWrite`）。没有改变（
    /// `duplicate` / `invalid` / `closed` / `not_found`）时写列表为空。
    pub async fn signal_writes(
        &self,
        token: &SignalToken,
        id: Id,
        key: &str,
        value: Value,
    ) -> Result<(SignalResult, Vec<StorageWrite>), TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = {
            let storage = storage_mut(&mut guard)?;
            match storage.task(id)? {
                None => return Ok((SignalResult::NotFound, Vec::new())),
                Some(value) => record_of(value, id)?,
            }
        };
        let delivery = signals::deliver(
            &current,
            token,
            key,
            &value,
            self.now_ms().max(0) as u64,
        )?;
        let writes = match delivery.record {
            None => Vec::new(),
            Some(staged) => {
                let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
                vec![StorageWrite::Task(to_value(&staged)?)]
            }
        };
        Ok((delivery.result, writes))
    }

    /// **`readSignal()`**（spec §5.7 Reading）：读一个 key 已提交的状态，不等。没东西来时
    /// `None`；过期是 [`SignalState::Expired`]；有值时版本相同 → schema 校验，版本更旧 →
    /// token 的 `migrate` 迁到当前形状再校验（迁移是读时行为，不回写 memo、不重复投递 /
    /// 唤醒），版本更新 → 报错。缺 `migrate`、迁移抛、迁移结果不合 schema、版本更新各自
    /// 是**不同的错误**（[`crate::tasks::SignalAccessError`]），不与 `missing_task` 混：
    /// 它们落在调用方（phase fault / `tool_error` / gate 拒），`missing_task` 只属于
    /// 任务记录不存在那一种。
    pub async fn read_signal(
        &self,
        id: Id,
        token: &SignalToken,
        key: &str,
    ) -> Result<Option<SignalState>, TaskHostError> {
        let record = self.load(id).await?.ok_or(TaskError::MissingTask(id))?;
        signals::read_state(&record, token, key)
            .map_err(|error| TaskError::Shape(error.to_string()).into())
    }

    /// **按名字 `readSignal()`**（#160 C）：token 从注册表解析（版本 / schema / `migrate` / 归属），
    /// 其余同 [`read_signal`](Self::read_signal)。名字没注册 → `no_definition`。
    pub async fn read_signal_named(
        &self,
        id: Id,
        name: &str,
        key: &str,
    ) -> Result<Option<SignalState>, TaskHostError> {
        let token = self.resolve_signal(name)?;
        self.read_signal(id, &token, key).await
    }

    /// 这条会话现在的宿主唤醒点（上游 `Harness.wake()` 的记录面版本，B1 子集）。
    ///
    /// 从已提交的活任务算 `active` / `at`；完整的（内存 / 注册表 / 对账）版本在 A2 的调度器。
    pub async fn wake(&self) -> Result<Wake, TaskHostError> {
        let live = self.live().await?;
        Ok(sleep::wake_of(&live, self.now_ms().max(0) as u64))
    }

    /// 已经到点（`until <= now`）的睡眠任务 id，升序。与 `Harness::due_sleeps` 同一条。
    pub async fn due_sleeps(&self) -> Result<Vec<Id>, TaskHostError> {
        let live = self.live().await?;
        Ok(sleep::due_sleeps(&live, self.now_ms().max(0) as u64))
    }

    /// 写一条终态（结局由调度器 / 任务自己定）。与 [`commit_state`](Self::commit_state) 的
    /// `NextState::Terminal` 同一条路；单独列出来是因为 A2 的 fault / orphan 路径要直接写它。
    pub async fn terminate(&self, id: Id, outcome: Value) -> Result<TaskRecord, TaskHostError> {
        self.commit_state(id, NextState::Terminal { outcome }).await
    }

    /// **在任务自己的提交锁里准入一条 submission**（#158；上游 `admit(tx, draft)` 的投影）。
    ///
    /// `extra` 与准入写在同一批提交里：被拒（`Busy` / `Idle`）时**一条也不落**。任务记录本身
    /// 不在这里改（仍 `running`）—— hook 任务可以用它放 write / follow-up / steer，再用自己的
    /// 下一次提交结束自己。`abort_mark_rejects` 与 [`runtime_commit`](Self::runtime_commit)
    /// 同一条 gate：run invocation 见到 durable abort mark 之后不得再写。
    pub async fn runtime_admit(
        &self,
        id: Id,
        draft: &SubmissionDraft,
        extra: Vec<StorageWrite>,
        abort_mark_rejects: bool,
    ) -> Result<(AdmissionOutcome, TaskRecord), RuntimeAdmissionError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id).map_err(host_commit)?;
        let current_status = state::status(&current).map_err(CommitError::Task)?;
        if current_status.is_terminal() {
            return Err(CommitError::Terminal.into());
        }
        if abort_mark_rejects && current.abort_requested {
            return Err(CommitError::AbortMarked.into());
        }
        let now = self.now_ms().max(0) as u64;
        let conversation = current.conversation_id;
        let (outcome, mut writes) = {
            let storage = storage_mut(&mut guard).map_err(host_commit)?;
            submissions::admit_locked(storage, conversation, draft, now)
                .map_err(RuntimeAdmissionError::Admission)?
        };
        writes.extend(extra);
        if !writes.is_empty() {
            commit_and_publish(&self.session, &mut guard, writes)
                .await
                .map_err(|error| RuntimeAdmissionError::Commit(host_commit(TaskHostError::Command(error))))?;
        }
        Ok((outcome, current))
    }

    /// **一次 invocation 内的 gated 提交**（spec §5.1 `runtime.commit()`，票 #135 / A2）。
    ///
    /// 先重读 + gate，再写：
    /// - 任务终态 → [`CommitError::Terminal`]；
    /// - `abort_mark_rejects` 且记录带 durable abort mark → [`CommitError::AbortMarked`]
    ///   （**结构性 gate**：mark 出现后同一次 run 不得再提交，不靠调用方自觉）；
    /// - 决策区印章不再成立（#159 第 4 条）→ [`CommitError::Retry`]；
    /// - `next` 是 `Terminal` 但下面还有活的普通自有工作 → 改写成 `Completing`（spec §5.5 hold），
    ///   真的 `Terminal` 则同一次事务里退役任务域文档；
    /// - `extra` 的其它写与任务记录**同一批**提交。
    pub async fn runtime_commit(
        &self,
        id: Id,
        next: Option<NextState>,
        extra: Vec<StorageWrite>,
        abort_mark_rejects: bool,
    ) -> Result<TaskRecord, CommitError> {
        self.runtime_commit_at(id, next, extra, abort_mark_rejects, None)
            .await
    }

    /// 同 [`runtime_commit`](Self::runtime_commit)，但带**决策区印章**：`based_on` 之后世界又落了库
    /// （印章覆盖的范围内）就整条作废（[`CommitError::Retry`]，一个写都不落）。
    ///
    /// 记录面的硬 gate（终态 / abort 标记）先判：abort 赢了就拿到 [`CommitError::AbortMarked`]
    /// 而不是 `Retry` —— 否则调用方会一直重决策一条已经被掐断的任务。
    pub async fn runtime_commit_at(
        &self,
        id: Id,
        next: Option<NextState>,
        extra: Vec<StorageWrite>,
        abort_mark_rejects: bool,
        based_on: Option<StampCheck>,
    ) -> Result<TaskRecord, CommitError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id).map_err(host_commit)?;
        let current_status = state::status(&current).map_err(CommitError::Task)?;
        if current_status.is_terminal() {
            return Err(CommitError::Terminal);
        }
        if abort_mark_rejects && current.abort_requested {
            return Err(CommitError::AbortMarked);
        }
        if let Some(based_on) = based_on {
            let storage = storage_mut(&mut guard).map_err(host_commit)?;
            let (based_on, current) = match based_on {
                StampCheck::World(stamp) => (stamp.0, WorldStamp::of(storage).0),
                StampCheck::Conversation(stamp) => {
                    let current = ConversationStamp::of(storage, stamp.conversation);
                    (
                        stamp.seq.max(stamp.epoch),
                        current.seq.max(current.epoch),
                    )
                }
            };
            if current != based_on {
                return Err(CommitError::Retry { based_on, current });
            }
        }
        let mut writes = Vec::new();
        let mut staged = current.clone();
        if let Some(next) = next {
            if current_status != TaskStatus::Running {
                return Err(CommitError::NotRunning(current_status));
            }
            // 最小 wait 校验：`on` 不得命名不存在的任务；`failFast` 只能等自己拥有的任务。
            if let NextState::Waiting { on, policy, .. } = &next {
                {
                    let storage = storage_mut(&mut guard).map_err(host_commit)?;
                    for member in on {
                        if storage
                            .task(*member)
                            .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?
                            .is_none()
                        {
                            return Err(CommitError::Task(TaskError::Shape(format!(
                                "task {id} wait names a missing task: {member}"
                            ))));
                        }
                    }
                    if matches!(policy, JoinPolicy::FailFast) {
                        for member in on {
                            let value = storage
                                .task(*member)
                                .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?
                                .expect("checked above");
                            let owner = value
                                .get("owner")
                                .and_then(Value::as_i64);
                            if owner != Some(id) {
                                return Err(CommitError::Task(TaskError::Shape(format!(
                                    "task {id} can wait failFast only on tasks it owns; {member} is not one"
                                ))));
                            }
                        }
                    }
                }
            }
            // `completing` hold：`Terminal` 但自有普通工作还活着 → 改 `Completing`。
            let next = match next {
                NextState::Terminal { outcome } => {
                    let held = {
                        let storage = storage_mut(&mut guard).map_err(host_commit)?;
                        let index = OwnershipIndex::load(storage)
                            .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?;
                        index.has_owned_live(id)
                    };
                    if held {
                        NextState::Completing { outcome }
                    } else {
                        NextState::Terminal { outcome }
                    }
                }
                other => other,
            };
            staged = machine::commit_state(&current, &next).map_err(CommitError::Task)?;
            staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
            writes.push(StorageWrite::Task(
                to_value(&staged).map_err(CommitError::Task)?,
            ));
            if matches!(state::status(&staged), Ok(TaskStatus::Terminal)) {
                let docs = {
                    let storage = storage_mut(&mut guard).map_err(host_commit)?;
                    task_scoped_documents(storage, id).map_err(host_commit)?
                };
                for doc in docs {
                    writes.push(StorageWrite::DocumentRetire { id: doc });
                }
            }
        }
        writes.extend(extra);
        if !writes.is_empty() {
            commit_and_publish(&self.session, &mut guard, writes)
                .await
                .map_err(|error| host_commit(TaskHostError::Command(error)))?;
        }
        Ok(staged)
    }

    /// 单条任务的打开对账（崩溃后 `running` → `pending` + `restarts` + 1）。A3 的 scoped runner
    /// 用它只对「这一轮」的 generation 做对账，而不是扫全库。
    pub async fn reconcile_one(&self, id: Id) -> Result<TaskRecord, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id)?;
        let next = machine::reconcile_open(&current)?;
        let next = machine::stamp_lifecycle(&next, Some(&current), self.now_ms());
        if next != current {
            self.write_record(&mut guard, &next).await?;
        }
        Ok(next)
    }
    /// 同 [`runtime_commit`](Self::runtime_commit)，但**在同一次事务里**追加若干 entry：
    /// entry id 在存储锁内 mint，与任务记录同批落库（不会与别的写者撞 id）。
    pub async fn runtime_commit_with(
        &self,
        id: Id,
        next: Option<NextState>,
        entries: Vec<EntryDraft>,
        extra: Vec<StorageWrite>,
        abort_mark_rejects: bool,
    ) -> Result<Committed, CommitError> {
        self.runtime_commit_then(
            id,
            entries,
            extra,
            abort_mark_rejects,
            move |_ids| next,
            |_ids| Ok(Vec::new()),
        )
        .await
    }

    /// 同 [`runtime_commit_with`](Self::runtime_commit_with)，但**下一状态与额外写在这一批 entry 的
    /// id 铸好之后才算**（票 #147 / C4）。
    ///
    /// 为什么需要：`onYield` 的任务从 `pi.live.run.yield.answer` 读答案，答案 entry 的 id 要在
    /// **同一次**提交里写进去；而 id 是锁内 mint 的。于是把「算下一状态 / 额外写」推迟到 mint
    /// 之后 —— 一次提交落齐答案 entry、run 的 `yield` 字段、`waiting` 的 checkpoint 与子任务。
    pub async fn runtime_commit_then<F, G>(
        &self,
        id: Id,
        entries: Vec<EntryDraft>,
        extra: Vec<StorageWrite>,
        abort_mark_rejects: bool,
        next_of: F,
        extra_of: G,
    ) -> Result<Committed, CommitError>
    where
        F: FnOnce(&MintedIds) -> Option<NextState>,
        G: FnOnce(&MintedIds) -> Result<Vec<StorageWrite>, String>,
    {
        let (committed, _ids) = self
            .runtime_ids_then(
                id,
                Vec::new(),
                entries,
                extra,
                abort_mark_rejects,
                next_of,
                extra_of,
            )
            .await?;
        Ok(committed)
    }

    /// 同 [`runtime_commit_then`](Self::runtime_commit_then)，但这一批里还**建若干子任务**
    /// （C4 #147 的 `hookTask`）。
    ///
    /// 子任务的 id 与 entry 的 id 都在锁内 mint，`next_of` / `extra_of` 拿到两组 id 之后才决定
    /// 下一状态（`waiting` 的 `on`）与额外写（`pi.live.run.afterRun.tasks`）。所以「建子任务 +
    /// 记下它们 + 提交 `waiting`」是**一次**提交 —— 崩溃只会落在「建了」或「没建」两侧。
    #[allow(clippy::too_many_arguments)]
    pub async fn runtime_spawn_then<F, G>(
        &self,
        id: Id,
        children: Vec<NewTask>,
        entries: Vec<EntryDraft>,
        extra: Vec<StorageWrite>,
        abort_mark_rejects: bool,
        next_of: F,
        extra_of: G,
    ) -> Result<(Committed, MintedIds), CommitError>
    where
        F: FnOnce(&MintedIds) -> Option<NextState>,
        G: FnOnce(&MintedIds) -> Result<Vec<StorageWrite>, String>,
    {
        self.runtime_ids_then(
            id,
            children,
            entries,
            extra,
            abort_mark_rejects,
            next_of,
            extra_of,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn runtime_ids_then<F, G>(
        &self,
        id: Id,
        children: Vec<NewTask>,
        entries: Vec<EntryDraft>,
        extra: Vec<StorageWrite>,
        abort_mark_rejects: bool,
        next_of: F,
        extra_of: G,
    ) -> Result<(Committed, MintedIds), CommitError>
    where
        F: FnOnce(&MintedIds) -> Option<NextState>,
        G: FnOnce(&MintedIds) -> Result<Vec<StorageWrite>, String>,
    {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id).map_err(host_commit)?;
        let current_status = state::status(&current).map_err(CommitError::Task)?;
        if current_status.is_terminal() {
            return Err(CommitError::Terminal);
        }
        if abort_mark_rejects && current.abort_requested {
            return Err(CommitError::AbortMarked);
        }
        // entry 草稿：先在锁内 mint id（`ids.entries` 的顺序与 `entries` 一致）。
        let mut ids = MintedIds::default();
        let mut entry_writes = Vec::with_capacity(entries.len());
        for draft in entries {
            let entry_id = {
                let storage = storage_mut(&mut guard).map_err(host_commit)?;
                storage.mint_id().map_err(|error| {
                    host_commit(TaskHostError::Command(CommandError::from(error)))
                })?
            };
            let mut entry = serde_json::Map::new();
            entry.insert("id".to_string(), json!(entry_id));
            entry.insert("conversationId".to_string(), json!(current.conversation_id));
            entry.insert("kind".to_string(), json!(draft.kind));
            for (key, value) in draft.fields {
                // `head: "self"` 是上游 EntryDraft 的字面量：指向这条草稿落地后的 id。
                // id 在锁内 mint，所以在这里翻译，而不是在调用点猜。
                if key == "head" && value == serde_json::json!("self") {
                    entry.insert("head".to_string(), json!(entry_id));
                } else {
                    entry.insert(key, value);
                }
            }
            entry_writes.push(StorageWrite::Entry(Value::Object(entry)));
            ids.entries.push(entry_id);
        }
        // 子任务：id 与记录在同一把锁里铸好，只是先放在这批写里。
        let now = self.now_ms();
        let mut child_writes = Vec::with_capacity(children.len());
        for new in children {
            let child_id = {
                let storage = storage_mut(&mut guard).map_err(host_commit)?;
                storage.mint_id().map_err(|error| {
                    host_commit(TaskHostError::Command(CommandError::from(error)))
                })?
            };
            let record = new_record(&new, child_id, now);
            child_writes.push(StorageWrite::Task(to_value(&record).map_err(CommitError::Task)?));
            ids.children.push(child_id);
        }
        let next = next_of(&ids);
        let (staged, mut writes) =
            stage_commit(&mut guard, id, &current, current_status, next, &ids.children, now)?;
        writes.extend(child_writes);
        writes.extend(entry_writes);
        writes.extend(extra);
        writes.extend(
            extra_of(&ids).map_err(|message| CommitError::Task(TaskError::Shape(message)))?,
        );
        if !writes.is_empty() {
            commit_and_publish(&self.session, &mut guard, writes)
                .await
                .map_err(|error| host_commit(TaskHostError::Command(error)))?;
        }
        Ok((
            Committed {
                record: staged,
                entry_ids: ids.entries.clone(),
            },
            ids,
        ))
    }
    /// 写一条**调度器定的** outcome（`faulted` / `orphaned`）或收尾一条 `completing`。
    ///
    /// 与 [`runtime_commit`](Self::runtime_commit) 的差别：接受任意非终态状态（`pending` /
    /// `waiting` / `sleeping` 也能被 orphan），且不跑 gate。下面还有活的普通自有工作就先 hold
    /// 成 `completing`；真的终态则同一次事务退役任务域文档，并给内置任务做调度器该做的结算
    /// （spec §5.4 末段，票 #157）：`pi.generation` 的 run/输入、`pi.tool` 的槽、
    /// `pi.compaction` 的压缩状态 —— 任务自己的 abort handler 不会跑，这些不能留在 `pi.live`。
    pub async fn commit_outcome(&self, id: Id, outcome: Value) -> Result<TaskRecord, CommitError> {
        self.commit_outcome_full(id, outcome, true, false).await
    }

    /// 写终态 `orphaned`：**永不进 `completing` hold**，并在**同一次提交**里打上 abort 标记
    /// （spec §5.4「the marking commit settles it directly」）。
    pub async fn commit_orphaned(
        &self,
        id: Id,
        reason: BlockedReason,
    ) -> Result<TaskRecord, CommitError> {
        self.commit_outcome_full(
            id,
            json!({ "status": "orphaned", "reason": reason.as_str() }),
            false,
            true,
        )
        .await
    }

    async fn commit_outcome_full(
        &self,
        id: Id,
        outcome: Value,
        hold: bool,
        mark_abort: bool,
    ) -> Result<TaskRecord, CommitError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id).map_err(host_commit)?;
        if matches!(state::status(&current), Ok(TaskStatus::Terminal)) {
            return Ok(current);
        }
        let now = self.now_ms();
        let marked = if mark_abort {
            machine::set_abort_mark(&current, None).map_err(CommitError::Task)?
        } else {
            current.clone()
        };
        let held = hold && {
            let storage = storage_mut(&mut guard).map_err(host_commit)?;
            OwnershipIndex::load(storage)
                .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?
                .has_owned_live(id)
        };
        let state_value = if held {
            json!({ "status": "completing", "outcome": outcome })
        } else {
            json!({ "status": "terminal", "outcome": outcome })
        };
        let staged = machine::with_state(&marked, state_value).map_err(CommitError::Task)?;
        let staged = machine::stamp_lifecycle(&staged, Some(&current), now);
        let mut writes = vec![StorageWrite::Task(
            to_value(&staged).map_err(CommitError::Task)?,
        )];
        if !held {
            let (docs, settlement) = {
                let storage = storage_mut(&mut guard).map_err(host_commit)?;
                let docs = task_scoped_documents(storage, id).map_err(host_commit)?;
                let outcome = staged
                    .state
                    .get("outcome")
                    .cloned()
                    .unwrap_or(Value::Null);
                let settlement =
                    settle_builtin(storage, &staged, &outcome, now).map_err(CommitError::Task)?;
                (docs, settlement)
            };
            for doc in docs {
                writes.push(StorageWrite::DocumentRetire { id: doc });
            }
            writes.extend(settlement);
        }
        commit_and_publish(&self.session, &mut guard, writes)
            .await
            .map_err(|error| host_commit(TaskHostError::Command(error)))?;
        Ok(staged)
    }

    /// 读一条 submission 记录（判据 / 投影用；`pi.live` 的输入结算靠它看当前状态）。
    pub async fn submission(&self, id: Id) -> Result<Option<Value>, TaskHostError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or_else(closed)?;
        storage.submission(id).map_err(Into::into)
    }

    /// 读一个 memo。**只认自有键**，终态记录上什么都不剩。
    pub async fn read_memo(&self, id: Id, name: &str) -> Result<Option<Value>, TaskHostError> {
        let record = self.load(id).await?;
        let Some(record) = record else {
            return Err(TaskError::MissingTask(id).into());
        };
        Ok(state::memo(&record, name).cloned())
    }

    /// first-writer-wins 的 memo。上游 `runtime.memo(name, candidate)`：
    ///
    /// - 已经有赢家：**不写**，直接把它交回去；
    /// - 没有：把候选写进 `memos` 并提交。候选的写入与「读到赢家」是同一个锁内的读改写，
    ///   所以并发候选拿到的是同一个 durable 赢家。
    ///
    /// 返回真正的赢家（可能是别的候选先写下的那个）。
    pub async fn memo(&self, id: Id, name: &str, candidate: Value) -> Result<Value, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id)?;
        let current_status = state::status(&current)?;
        if current_status.decides_outcome() {
            return Err(TaskError::Shape(format!(
                "task {id} is {current_status:?} and keeps no memos"
            ))
            .into());
        }
        if let Some(winner) = state::memo(&current, name) {
            return Ok(winner.clone());
        }
        let mut memos = match current.memos.clone() {
            None => Map::new(),
            Some(Value::Object(memos)) => memos,
            Some(other) => {
                return Err(TaskError::Shape(format!(
                    "task {id} has memos that are not an object: {other}"
                ))
                .into())
            }
        };
        memos.insert(name.to_string(), candidate.clone());
        let mut staged = current.clone();
        staged.memos = Some(Value::Object(memos));
        let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
        self.write_record(&mut guard, &staged).await?;
        Ok(candidate)
    }

    /// 打 abort 标记（spec §5.4）。`None` 是「请求 / 级联」，`Some(Restart)` 是重启遗弃。
    /// 计数重新开始；一条终态记录不收标记。
    pub async fn set_abort(
        &self,
        id: Id,
        reason: Option<AbortReason>,
    ) -> Result<TaskRecord, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id)?;
        let staged = machine::set_abort_mark(&current, reason)?;
        let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
        self.write_record(&mut guard, &staged).await?;
        Ok(staged)
    }

    /// 预留一条任务（spec §5.4 的判定顺序，这一票里的记录部分）：
    ///
    /// 1. 连续被掐断到 `restartLimit`：扩展 kind 写终态 `faulted`（`Settled`）；内置任务
    ///    （[`limit::LIMITS_RESTARTS`]）自己结束，照常写 `running`；
    /// 2. 按 kind 解析定义：缺失 / 比记录旧 / 迁移失败 → `Blocked`，**记录不变**；
    /// 3. 迁移成功或版本相同 → 迁移后的记录 + `running` **同一次提交**。
    ///
    /// 调度循环、ownership、`awaiting` 的 join 校验都是 A2 的事。
    pub async fn reserve(
        &self,
        id: Id,
        definition: Option<&TaskDefinition>,
        migrator: Option<&dyn TaskMigrator>,
    ) -> Result<ReserveOutcome, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id)?;
        let plan = {
            let storage = storage_mut(&mut guard)?;
            self.reserve_plan(storage, &current, definition, migrator)?
        };
        let writes = plan.writes().to_vec();
        if !writes.is_empty() {
            commit_and_publish(&self.session, &mut guard, writes).await?;
        }
        Ok(plan.into_outcome())
    }

    /// 预留的**决策部分**（纯读 + 纯计算，不提交）：按这份定义把记录解析成「该写什么」。
    ///
    /// 拆出来是为了让调度器把它放进**决策区**（[`crate::session::Session::commit_with`]）：
    /// 读世界与落库之间不能有第二条写线插进来，否则「预留这条」这个决策可能基于一份已经
    /// 不再成立的世界（例如扫描时还没 abort 标记、提交时已经有了）。
    ///
    /// `storage` 与 `current` 必须出自**同一版世界**：认账的印章比对照 Emp 在决策区里做。
    pub(crate) fn reserve_plan(
        &self,
        storage: &mut Storage,
        current: &TaskRecord,
        definition: Option<&TaskDefinition>,
        migrator: Option<&dyn TaskMigrator>,
    ) -> Result<ReservePlan, TaskHostError> {
        let id = current.id;
        if state::status(current)?.is_terminal() {
            return Err(TaskError::Shape(format!("task {id} is already terminal")).into());
        }

        // 到上限先结算：内置任务自己结束，扩展到上限由这里 faulted。
        if limit::cut_off_too_often(self.limit, current)
            && !self.limit.ends_itself(&current.kind)
        {
            let staged = machine::with_state(
                current,
                json!({
                    "status": "terminal",
                    "outcome": limit::restart_limit_outcome(current),
                }),
            )?;
            let staged = machine::stamp_lifecycle(&staged, Some(current), self.now_ms());
            let writes = vec![task_write(&staged)?];
            return Ok(ReservePlan::Settled {
                record: staged,
                writes,
            });
        }

        // 定义必须真的是这个 kind 的（上游按 `TaskRecord.kind` 查注册表）。
        let definition = match definition {
            Some(definition) if definition.name == current.kind => Some(definition),
            Some(_) => None,
            None => None,
        };
        match version::resolve(current, definition, migrator) {
            Resolution::Blocked { reason, message } => Ok(ReservePlan::Blocked {
                record: current.clone(),
                reason,
                message,
            }),
            Resolution::Ready(migrated) => {
                version::check_migrated(current, &migrated)?;
                let staged = match state::status(&migrated)? {
                    TaskStatus::Sleeping => {
                        // 能醒（有 signal-ready 的值 / 到点）就把 wake 写下来；否则这可能是
                        // abort 预留（abort handler 不等信号/deadline），退回旧行为：直接换 running。
                        let now = self.now_ms().max(0) as u64;
                        match signals::wake_sleeping(&migrated, now)? {
                            Some(woken) => {
                                machine::reserve_parked(&migrated, woken.wake, woken.memos)?
                            }
                            None => machine::reserve_state(&migrated)?,
                        }
                    }
                    TaskStatus::Waiting => {
                        let wake = waiting_wake(storage, &migrated)?;
                        match wake {
                            Some(wake) => machine::reserve_parked(&migrated, wake, None)?,
                            // 等条件未满足：可能是 abort 预留（abort handler 不等 join），退回旧行为。
                            None => machine::reserve_state(&migrated)?,
                        }
                    }
                    _ => machine::reserve_state(&migrated)?,
                };
                let staged = machine::stamp_lifecycle(&staged, Some(current), self.now_ms());
                let writes = vec![task_write(&staged)?];
                Ok(ReservePlan::Running {
                    record: staged,
                    writes,
                })
            }
        }
    }

    /// **定义交接**（spec §5.4）：运行中的调用发现注册表解析出了另一份能接这条记录的定义时，
    /// 把任务写回 `pending`（checkpoint / memos / abort 标记原样留着）、由下一次预留按新定义
    /// 重新开始。**不加** `restarts`（这不是崩溃）。
    pub async fn hand_over(&self, id: Id) -> Result<TaskRecord, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let current = load_locked(&mut guard, id)?;
        if state::status(&current)?.is_terminal() {
            return Err(TaskError::Shape(format!(
                "task {id} is terminal and cannot hand over"
            ))
            .into());
        }
        let staged = machine::close_stopped(&current)?;
        let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
        self.write_record(&mut guard, &staged).await?;
        Ok(staged)
    }

    /// 写一条已经算好的记录（对账 / 关闭之外的一条捷径，留给 A2 的交接）。
    pub async fn write(&self, record: &TaskRecord) -> Result<(), TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        self.write_record(&mut guard, record).await
    }

    // ── Effect sandwich（A5 #134） ────────────────────────────────────────────────
    //
    // 工具任务 = 一次产生外部副作用的 phase。下面这些方法复用上面同一条写路径
    // （`create` / `commit_state` / `commit_and_publish`），只把「intent → 副作用 →
    // outcome」的相位纪律与终态原子四件事补上。所有时间戳都从同一口钟来。

    /// 建一条 `pi.tool` 任务，checkpoint = `{ phase: "call" }`（spec §8.4）。
    pub async fn create_tool(
        &self,
        conversation_id: Id,
        input: Value,
    ) -> Result<TaskRecord, TaskHostError> {
        let mut new = NewTask::new(conversation_id, "pi.tool", json!({ "phase": "call" }));
        new.input = input;
        self.create(new).await
    }

    /// 提交 intent：把 checkpoint 换成 `execute`（参数 + replay 策略 + 幂等键）.
    /// 这一提交之后副作用才允许发生；重开时 [`recover_tool`](Self::recover_tool) 从这里接着走。
    pub async fn commit_intent(
        &self,
        id: Id,
        arguments: Value,
        replay: Replay,
        idempotency_key: impl Into<String>,
    ) -> Result<TaskRecord, TaskHostError> {
        let checkpoint = effect::execute_checkpoint(arguments, replay, idempotency_key);
        self.commit_state(id, NextState::Running { checkpoint }).await
    }

    /// 重开时看一条工具任务该干什么（纯 [`effect::recover`] 罩在已提交记录上）。
    pub async fn recover_tool(&self, id: Id) -> Result<Recovery, TaskHostError> {
        let record = self.load(id).await?.ok_or(TaskError::MissingTask(id))?;
        Ok(effect::recover(&record)?)
    }

    /// 一次工具终态提交：task record + 结果 entry + 任务域文档退役 + submission 结算
    /// **同一批、一次事务**（spec §5.3 的原子四件事）。
    ///
    /// 任务自有普通工作还活着时先落 `completing` hold：结果 entry 与 submission 在 hold 落，
    /// 终态 record / 文档退役留到 [`finalize_completing`](Self::finalize_completing)
    /// （spec §5.5 rule 4）。
    pub async fn finish_tool(
        &self,
        id: Id,
        plan: ToolFinishPlan,
    ) -> Result<ToolFinish, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let (record, held, writes) = self.build_finish_locked(&mut guard, id, plan)?;
        commit_and_publish(&self.session, &mut guard, writes).await?;
        Ok(if held {
            ToolFinish::Completing(record)
        } else {
            ToolFinish::Terminal(record)
        })
    }

    /// 同 [`finish_tool`](Self::finish_tool)，但**只构造不提交**。给判据（失败注入）与需要
    /// 把这一批和别的东西拼在一起时用；生产只走 `finish_tool`。
    ///
    /// 返回 `(待写记录, 是否 hold, 这一批写)`。
    pub async fn tool_finish_writes(
        &self,
        id: Id,
        plan: ToolFinishPlan,
    ) -> Result<(TaskRecord, bool, Vec<StorageWrite>), TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        self.build_finish_locked(&mut guard, id, plan)
    }

    /// `completing` hold 的收尾：自有工作已排干后，写终态 record + 退役任务域文档，
    /// 同一次提交（结果 entry 与 submission 已在 hold 时落定）。
    pub async fn finalize_completing(&self, id: Id) -> Result<TaskRecord, TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        let record = load_locked(&mut guard, id)?;
        if state::status(&record)? != TaskStatus::Completing {
            return Err(TaskError::Shape(format!(
                "task {id} is not completing and cannot be finalized"
            ))
            .into());
        }
        let live = {
            let storage = storage_mut(&mut guard)?;
            owned_work_live(storage, id)?
        };
        if live {
            return Err(TaskError::Shape(format!(
                "task {id} still has live ordinary owned work"
            ))
            .into());
        }
        let now = self.now_ms();
        let outcome = record.state.get("outcome").cloned().unwrap_or(Value::Null);
        let terminal = machine::with_state(
            &record,
            json!({ "status": "terminal", "outcome": outcome }),
        )?;
        let terminal = machine::stamp_lifecycle(&terminal, Some(&record), now);
        let retire = {
            let storage = storage_mut(&mut guard)?;
            task_scoped_documents(storage, id)?
        };
        let mut writes = vec![StorageWrite::Task(to_value(&terminal)?)];
        for doc in retire {
            writes.push(StorageWrite::DocumentRetire { id: doc });
        }
        commit_and_publish(&self.session, &mut guard, writes).await?;
        Ok(terminal)
    }

    /// 跑一次完整的 effect sandwich：提交 intent → 执行闭包 → 提交 outcome。
    ///
    /// `exec(idempotency_key, arguments)` 返回结果（或 `Err` = 工具报错）。重开后的续跑走
    /// [`resume_tool_task`](Self::resume_tool_task)。
    pub async fn run_tool_task<F, Fut>(
        &self,
        id: Id,
        arguments: Value,
        replay: Replay,
        idempotency_key: impl Into<String>,
        spec: ToolExecSpec,
        exec: F,
    ) -> Result<ToolFinish, TaskHostError>
    where
        F: FnOnce(String, Value) -> Fut,
        Fut: std::future::Future<Output = Result<ToolExecOutput, String>>,
    {
        let key: String = idempotency_key.into();
        self.commit_intent(id, arguments.clone(), replay, key.clone())
            .await?;
        let outcome = exec(key, arguments).await;
        self.finish_execution(id, spec, outcome).await
    }

    /// 重开后续跑一条工具任务：
    ///
    /// - `Rerun`（replay-safe）：重跑闭包，外部副作用靠幂等键去重；
    /// - `Interrupted`（replay-unsafe）：**不跑闭包**，提交一条 `interrupted` 错误结果、任务 `failed`；
    /// - `NotStarted` / `Settled`：没有可续的动作，报错（`NotStarted` 走 `run_tool_task`）。
    pub async fn resume_tool_task<F, Fut>(
        &self,
        id: Id,
        spec: ToolExecSpec,
        exec: F,
    ) -> Result<ToolFinish, TaskHostError>
    where
        F: FnOnce(String, Value) -> Fut,
        Fut: std::future::Future<Output = Result<ToolExecOutput, String>>,
    {
        match self.recover_tool(id).await? {
            Recovery::Rerun {
                arguments,
                idempotency_key,
            } => {
                let outcome = exec(idempotency_key, arguments).await;
                self.finish_execution(id, spec, outcome).await
            }
            Recovery::Interrupted {
                idempotency_key, ..
            } => {
                let result = ToolResultEntry::error(
                    &spec.tool_call_id,
                    &spec.tool_name,
                    format!(
                        "Tool {} was interrupted while executing; it was not run again (replay=unsafe, key {idempotency_key})",
                        spec.tool_name
                    ),
                );
                self.finish_tool(
                    id,
                    ToolFinishPlan {
                        result,
                        outcome: ToolOutcome::Interrupted,
                        submission: None,
                        receipt: ToolReceipt::Model,
                        extra: Vec::new(),
                        control: None,
                        slot: None,
                    },
                )
                .await
            }
            Recovery::NotStarted => Err(TaskError::Shape(format!(
                "task {id} has not committed intent; use run_tool_task"
            ))
            .into()),
            Recovery::Settled => Err(TaskError::Shape(format!(
                "task {id} is already terminal"
            ))
            .into()),
        }
    }

    async fn finish_execution(
        &self,
        id: Id,
        spec: ToolExecSpec,
        outcome: Result<ToolExecOutput, String>,
    ) -> Result<ToolFinish, TaskHostError> {
        let plan = match outcome {
            Ok(output) => ToolFinishPlan {
                result: ToolResultEntry {
                    tool_call_id: spec.tool_call_id,
                    tool_name: spec.tool_name,
                    content: output.content,
                    details: None,
                    is_error: false,
                    diagnostics: output.diagnostics,
                    usage: output.usage,
                },
                outcome: ToolOutcome::Completed,
                submission: None,
                receipt: ToolReceipt::Model,
                extra: Vec::new(),
                control: None,
                slot: None,
            },
            Err(message) => ToolFinishPlan {
                result: ToolResultEntry::error(spec.tool_call_id, spec.tool_name, message),
                outcome: ToolOutcome::Failed,
                submission: None,
                receipt: ToolReceipt::Model,
                extra: Vec::new(),
                control: None,
                slot: None,
            },
        };
        self.finish_tool(id, plan).await
    }

    fn build_finish_locked(
        &self,
        guard: &mut Option<Storage>,
        id: Id,
        plan: ToolFinishPlan,
    ) -> Result<(TaskRecord, bool, Vec<StorageWrite>), TaskHostError> {
        let record = load_locked(guard, id)?;
        let current = state::status(&record)?;
        if current.is_terminal() {
            return Err(TaskError::Shape(format!("task {id} is already terminal")).into());
        }
        let now = self.now_ms();
        // 嵌套调用**不铸 entry**：结果住在调用方的 `NestedCallDoc` 里（spec §7.3），
        // 模型永远不会看见它 —— 除非调用方自己写进自己的结果。
        let entry_id = match &plan.receipt {
            ToolReceipt::Model => Some(storage_mut(guard)?.mint_id()?),
            ToolReceipt::Nested { .. } => None,
        };
        let entry = entry_id.map(|entry_id| {
            effect::tool_result_entry(&record, entry_id, &plan.result, now)
        });
        let outcome = match (&plan.receipt, plan.outcome) {
            (ToolReceipt::Nested { .. }, ToolOutcome::Completed) => effect::nested_outcome("completed", None),
            (ToolReceipt::Nested { .. }, ToolOutcome::Failed) => effect::nested_outcome(
                "failed",
                Some(format!("Tool {} failed", plan.result.tool_name)),
            ),
            (ToolReceipt::Nested { .. }, ToolOutcome::Interrupted) => effect::nested_outcome(
                "failed",
                Some(format!(
                    "Tool {} was interrupted and was not run again",
                    plan.result.tool_name
                )),
            ),
            (ToolReceipt::Nested { .. }, ToolOutcome::Aborted) => effect::nested_outcome("aborted", None),
            (ToolReceipt::Model, ToolOutcome::Completed) => effect::completed_outcome_with_control(
                entry_id.expect("model calls mint an entry"),
                plan.control.as_ref(),
            ),
            (ToolReceipt::Model, ToolOutcome::Failed) => effect::failed_outcome(
                entry_id.expect("model calls mint an entry"),
                format!("Tool {} failed", plan.result.tool_name),
            ),
            (ToolReceipt::Model, ToolOutcome::Interrupted) => effect::interrupted_outcome(
                entry_id.expect("model calls mint an entry"),
                &plan.result.tool_name,
            ),
            (ToolReceipt::Model, ToolOutcome::Aborted) => {
                effect::aborted_outcome(entry_id.expect("model calls mint an entry"))
            }
        };
        // `completing` hold：任务自有普通工作还活着 → 先 hold（spec §5.5 rule 4）。
        let held = {
            let storage = storage_mut(guard)?;
            owned_work_live(storage, id)?
        };
        let (next_record, retire) = if held {
            let record = machine::with_state(
                &record,
                json!({ "status": "completing", "outcome": outcome }),
            )?;
            (record, Vec::new())
        } else {
            let retire = {
                let storage = storage_mut(guard)?;
                task_scoped_documents(storage, id)?
            };
            let record = machine::with_state(
                &record,
                json!({ "status": "terminal", "outcome": outcome }),
            )?;
            (record, retire)
        };
        let next_record = machine::stamp_lifecycle(&next_record, Some(&record), now);
        let mut writes = effect::tool_finish_batch(
            &next_record,
            entry.as_ref(),
            &retire,
            plan.submission.as_ref(),
            &plan.extra,
        )?;
        // 工具自报的 usage（spec §8.4 / §8.6，含嵌套调用的结果提交）与这次结算**同一个提交**：
        // 在同一把存储锁里找到（或铸出）会话的 `pi.usage`、累加、产写。记账取 `plan.result`，
        // 也就是过了 afterTool 链之后的最终结果；嵌套调用按它自己的工具名归桶。
        if let Some(usage) = &plan.result.usage {
            let storage = storage_mut(guard)?;
            let contributions = vec![crate::UsageContribution::tool(
                plan.result.tool_name.clone(),
                usage.clone(),
            )];
            writes.extend(crate::usage_ledger::storage_usage_writes(
                storage,
                record.conversation_id,
                &contributions,
            )?);
        }
        // #160 A（spec §8.4）：模型调用的结果提交 marks the slot done —— `done` + `entry`
        // 与结果 entry **同一批**。快照是提交前读的那份（工具已返回、进度发布器已停，
        // 这期间没有别的写手）；entry id 在这里刚铸出来，所以没法提前拼进 `extra`。
        if let (Some(entry_id), Some(slot)) = (entry_id, &plan.slot) {
            if let Some(write) = crate::harness::live::finish_tool_slot_with_nested(
                slot.live,
                &slot.snapshot,
                &slot.call_id,
                Some(entry_id),
                slot.nested_parent,
            )
            .map_err(|error| TaskError::Shape(format!("tool slot finish: {error}")))?
            {
                writes.push(write);
            }
        }
        Ok((next_record, held, writes))
    }

    async fn write_record(
        &self,
        guard: &mut Option<Storage>,
        record: &TaskRecord,
    ) -> Result<(), TaskHostError> {
        let write = StorageWrite::Task(to_value(record)?);
        commit_and_publish(&self.session, guard, vec![write]).await?;
        Ok(())
    }
}

/// 一次提交里 mint 出来的两组 id（票 #147 / C4）：这批 entry 的、这批子任务的。
///
/// `runtime_commit_then` / `runtime_spawn_then` 把 `next_of` / `extra_of` 推迟到 mint 之后，
/// 让「答案 entry 的 id 写进 `pi.live.run.yield`」「子任务的 id 写进 `waiting.on`」都能落在
/// **同一次**提交里。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MintedIds {
    pub entries: Vec<Id>,
    pub children: Vec<Id>,
}

/// 一条新任务记录的记录面（`create` 与同批 spawn 共用）。
fn new_record(new: &NewTask, id: Id, now_ms: i64) -> TaskRecord {
    let record = TaskRecord {
        id,
        conversation_id: new.conversation_id,
        kind: new.kind.clone(),
        version: new.version,
        input: new.input.clone(),
        owner: new.owner,
        background: new.background,
        abort_requested: false,
        abort_reason: None,
        abandon_on_restart: new.abandon_on_restart.then_some(true),
        started_at: None,
        ended_at: None,
        restarts: None,
        state: json!({ "status": "pending", "checkpoint": new.checkpoint }),
        memos: None,
    };
    machine::stamp_lifecycle(&record, None, now_ms)
}

/// 把「下一状态」算成这一批写：任务记录（+ 终态退役任务域文档）。
///
/// `known` 是这批写里**同时新建**的子任务 id —— `waiting` 的 `on` 命名它们时，存储里还查不到，
/// 所以先拿 `known` 放行；别的一律仍按「引用的任务必须存在」校验。
fn stage_commit(
    guard: &mut Option<Storage>,
    id: Id,
    current: &TaskRecord,
    current_status: TaskStatus,
    next: Option<NextState>,
    known: &[Id],
    now_ms: i64,
) -> Result<(TaskRecord, Vec<StorageWrite>), CommitError> {
    let mut writes = Vec::new();
    let mut staged = current.clone();
    let Some(next) = next else {
        return Ok((staged, writes));
    };
    if current_status != TaskStatus::Running {
        return Err(CommitError::NotRunning(current_status));
    }
    if let NextState::Waiting { on, policy, .. } = &next {
        for member in on {
            if known.contains(member) {
                continue;
            }
            let present = {
                let storage = storage_mut(guard).map_err(host_commit)?;
                storage
                    .task(*member)
                    .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?
                    .is_some()
            };
            if !present {
                return Err(CommitError::Task(TaskError::Shape(format!(
                    "task {id} wait names a missing task: {member}"
                ))));
            }
        }
        if matches!(policy, JoinPolicy::FailFast) {
            for member in on {
                if known.contains(member) {
                    // 同批新建的子任务：owner 就是这条任务。
                    continue;
                }
                let owner = {
                    let storage = storage_mut(guard).map_err(host_commit)?;
                    storage
                        .task(*member)
                        .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?
                        .and_then(|value| value.get("owner").and_then(Value::as_i64))
                };
                if owner != Some(id) {
                    return Err(CommitError::Task(TaskError::Shape(format!(
                        "task {id} can wait failFast only on tasks it owns; {member} is not one"
                    ))));
                }
            }
        }
    }
    let next = match next {
        NextState::Terminal { outcome } => {
            let held = {
                let storage = storage_mut(guard).map_err(host_commit)?;
                let index = OwnershipIndex::load(storage)
                    .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?;
                index.has_owned_live(id)
            };
            if held {
                NextState::Completing { outcome }
            } else {
                NextState::Terminal { outcome }
            }
        }
        other => other,
    };
    staged = machine::commit_state(current, &next).map_err(CommitError::Task)?;
    staged = machine::stamp_lifecycle(&staged, Some(current), now_ms);
    writes.push(StorageWrite::Task(
        to_value(&staged).map_err(CommitError::Task)?,
    ));
    if matches!(state::status(&staged), Ok(TaskStatus::Terminal)) {
        let docs = {
            let storage = storage_mut(guard).map_err(host_commit)?;
            task_scoped_documents(storage, id).map_err(host_commit)?
        };
        for doc in docs {
            writes.push(StorageWrite::DocumentRetire { id: doc });
        }
    }
    Ok((staged, writes))
}

fn closed() -> TaskHostError {
    CommandError::Conflict("session is closed".to_string()).into()
}

/// 把 `TaskHostError` 收到 invocation 的 [`CommitError`] 里：任务语义错误原样，其余（会话 / 存储）
/// 视为会话不可再写。
fn host_commit(error: TaskHostError) -> CommitError {
    match error {
        TaskHostError::Task(error) => CommitError::Task(error),
        // 会话真关了才是 `Closed`；其它命令错误带上原消息（否则排查时只看到「session is closed」）。
        TaskHostError::Command(crate::session::commands::CommandError::Session(
            crate::session::SessionError::Closed,
        )) => CommitError::Closed,
        TaskHostError::Command(error) => CommitError::Task(TaskError::Shape(error.to_string())),
    }
}

fn storage_mut(guard: &mut Option<Storage>) -> Result<&mut Storage, TaskHostError> {
    guard.as_mut().ok_or_else(closed)
}

fn load_locked(guard: &mut Option<Storage>, id: Id) -> Result<TaskRecord, TaskHostError> {
    load_in(storage_mut(guard)?, id)
}

/// 从**当前持锁的**存储里读一条任务记录（决策区的应用段用；`None` 当缺失）。
pub(crate) fn load_in(storage: &Storage, id: Id) -> Result<TaskRecord, TaskHostError> {
    match storage.task(id)? {
        None => Err(TaskError::MissingTask(id).into()),
        Some(value) => Ok(record_of(value, id)?),
    }
}

fn record_of(value: Value, id: Id) -> Result<TaskRecord, TaskError> {
    serde_json::from_value(value).map_err(|error| {
        TaskError::Shape(format!("task {id} does not fit its record type: {error}"))
    })
}

fn to_value(record: &TaskRecord) -> Result<Value, TaskError> {
    serde_json::to_value(record)
        .map_err(|error| TaskError::Shape(format!("task {} cannot be encoded: {error}", record.id)))
}

fn task_write(record: &TaskRecord) -> Result<StorageWrite, TaskHostError> {
    Ok(StorageWrite::Task(to_value(record)?))
}

/// 一条 `waiting` 任务现在能不能醒、醒来的 `wake`（spec §5.6 Wakes 的 `tasks` 那条）。
///
/// `any`：`on` 里任一任务终态即可（`ended` = 所有已终态的 id）；其余策略：`on` 全部终态。
/// 还没满足就返回 `None`（调用点退回 reserve_state —— 例如 abort 预留不等 join）。
fn waiting_wake(storage: &Storage, record: &TaskRecord) -> Result<Option<Value>, TaskHostError> {
    let on = machine::waiting_on(record).unwrap_or_default();
    let policy = record
        .state
        .get("policy")
        .and_then(Value::as_str)
        .and_then(JoinPolicy::parse)
        .unwrap_or(JoinPolicy::AllSettled);
    let mut ended = Vec::new();
    let mut all_terminal = !on.is_empty();
    for task_id in &on {
        let terminal = match storage.task(*task_id)? {
            None => true,
            Some(value) => {
                let dep = record_of(value, *task_id)?;
                state::status(&dep)
                    .map(|status| status.is_terminal())
                    .unwrap_or(false)
            }
        };
        if terminal {
            ended.push(*task_id);
        } else {
            all_terminal = false;
        }
    }
    let ready = match policy {
        JoinPolicy::Any => !ended.is_empty(),
        JoinPolicy::FailFast | JoinPolicy::AllSettled => all_terminal,
    };
    if !ready {
        return Ok(None);
    }
    Ok(Some(json!({ "reason": "tasks", "ended": ended })))
}

/// 按状态扫全库（分页）。只用来做打开 / 关闭的对账。
fn scan_status(storage: &Storage, status: TaskStatus) -> Result<Vec<TaskRecord>, TaskHostError> {
    let mut records = Vec::new();
    let mut cursor = None;
    loop {
        let query = TaskQuery {
            status: Some(status.as_str().to_string()),
            order: Some(ScanOrder::Ascending),
            ..Default::default()
        };
        let page = match storage.scan_tasks(&query, 256, cursor.as_ref())? {
            Ok(page) => page,
            Err(refusal) => {
                return Err(CommandError::BadRequest(format!("scan tasks: {refusal}")).into())
            }
        };
        for value in &page.items {
            let id = value.get("id").and_then(Value::as_i64).ok_or_else(|| {
                TaskError::Shape(format!("task row has no id: {value}"))
            })?;
            records.push(record_of(value.clone(), id)?);
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(records)
}

/// 全部活着的任务，按 id 升序。
fn live_records(storage: &Storage) -> Result<Vec<TaskRecord>, TaskHostError> {
    let mut records = Vec::new();
    for status in [
        TaskStatus::Pending,
        TaskStatus::Running,
        TaskStatus::Waiting,
        TaskStatus::Sleeping,
        TaskStatus::Completing,
    ] {
        records.extend(scan_status(storage, status)?);
    }
    records.sort_by_key(|record| record.id);
    Ok(records)
}
/// 这个任务作用域下**在世**的文档 id（spec §5.3 item 3：终态时全部退役）。
pub(crate) fn task_scoped_documents(storage: &Storage, task_id: Id) -> Result<Vec<Id>, TaskHostError> {
    let mut ids = Vec::new();
    let mut cursor = None;
    loop {
        let query = DocumentQuery {
            scope: json!({ "kind": "task", "taskId": task_id }),
            kind: None,
            at: DocumentPoint::Current,
        };
        let page = match storage.scan_documents(&query, 256, cursor.as_ref())? {
            Ok(page) => page,
            Err(refusal) => {
                return Err(CommandError::BadRequest(format!("scan task documents: {refusal}")).into())
            }
        };
        for value in &page.items {
            if let Some(id) = value.get("id").and_then(Value::as_i64) {
                ids.push(id);
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(ids)
}

/// 全部任务（含终态），按 id 升序。`owned_work_live` 要穿过终态的子任务去看孙辈。
fn all_tasks(storage: &Storage) -> Result<Vec<TaskRecord>, TaskHostError> {
    let mut records = Vec::new();
    let mut cursor = None;
    loop {
        let page = match storage.scan_tasks(&TaskQuery::default(), 256, cursor.as_ref())? {
            Ok(page) => page,
            Err(refusal) => {
                return Err(CommandError::BadRequest(format!("scan all tasks: {refusal}")).into())
            }
        };
        for value in &page.items {
            let id = value
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| TaskError::Shape(format!("task row has no id: {value}")))?;
            records.push(record_of(value.clone(), id)?);
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(records)
}

/// 这个任务拥有的会话 id。
fn conversations_owned_by(storage: &Storage, task_id: Id) -> Result<Vec<Id>, TaskHostError> {
    let mut ids = Vec::new();
    let mut cursor = None;
    loop {
        let query = ConversationQuery {
            owner_task_id: Some(task_id),
            ..Default::default()
        };
        let page = match storage.scan_conversations(&query, 256, cursor.as_ref())? {
            Ok(page) => page,
            Err(refusal) => {
                return Err(CommandError::BadRequest(format!("scan owned conversations: {refusal}")).into())
            }
        };
        for value in &page.items {
            if let Some(id) = value.get("id").and_then(Value::as_i64) {
                ids.push(id);
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(ids)
}

/// 这个任务的**普通自有工作**里还有活着的吗（spec §5.5：`completing` hold 的判据）。
///
/// 普通自有工作 = 普通遍历能到达的、T 下面的一切：T 拥有的子任务、T 拥有的会话里的
/// 会话级任务，以及逐一传递下去；`background` 任务及其子树是边界（跳过）。这里只关心
/// 「还有没有活着的」，所以穿过终态子任务继续看孙辈。
fn owned_work_live(storage: &Storage, root: Id) -> Result<bool, TaskHostError> {
    use std::collections::HashSet;

    let tasks = all_tasks(storage)?;
    let mut visited: HashSet<Id> = HashSet::new();
    let mut queue: Vec<Id> = vec![root];
    while let Some(node) = queue.pop() {
        if !visited.insert(node) {
            continue;
        }
        for task in &tasks {
            if task.owner == Some(node) && !task.background {
                if state::status(task).map(|s| !s.is_terminal()).unwrap_or(false) {
                    return Ok(true);
                }
                queue.push(task.id);
            }
        }
        for conversation_id in conversations_owned_by(storage, node)? {
            for task in &tasks {
                if task.conversation_id == conversation_id
                    && task.owner.is_none()
                    && !task.background
                {
                    if state::status(task).map(|s| !s.is_terminal()).unwrap_or(false) {
                        return Ok(true);
                    }
                    queue.push(task.id);
                }
            }
        }
    }
    Ok(false)
}

// ── 调度器自写结局的内置任务结算（spec §5.4 末段，票 #157）─────────────────────────
//
// 调度器写 `faulted` / `orphaned` 时，任务的 abort handler 不会跑（faulted 是任务自己的错、
// orphaned 是定义缺失/接不下），所以它必须把内置任务在 `pi.live` 上的那一半**在同一次提交里**
// 收掉。三条边界：
//
// 1. **只动内置任务**（`pi.generation` / `pi.tool` / `pi.compaction`）：别的 kind 不碰 `pi.live`；
// 2. **已回答的 run 不被 retroactively 改成失败**：`finish` / `drain` / `yield` /
//    `run.afterRun` 说明答案已经在转录里、输入已经 `done`，这一次只删 `run`；
// 3. **不伪造结果**：`pi.tool` 的槽只标 `done`，不写 `entry`（生成侧按 §2.1 合成缺失结果）。

/// 这个任务结局是「调度器自己写的」时，要在**同一次提交**里带上的内置任务结算写。
///
/// 读 `pi.live` / submissions / 任务记录都走传入的 [`Storage`]（调用点已持有会话写锁）。
fn settle_builtin(
    storage: &mut Storage,
    record: &TaskRecord,
    outcome: &Value,
    now: i64,
) -> Result<Vec<StorageWrite>, TaskError> {
    use crate::harness::live::{self, LiveState};

    if !matches!(
        record.kind.as_str(),
        "pi.generation" | "pi.tool" | "pi.compaction"
    ) {
        return Ok(Vec::new());
    }
    let Some(live_id) = live_document(storage, record.conversation_id)? else {
        return Ok(Vec::new());
    };
    let Some(snapshot) = storage
        .materialize(live_id, DocumentPoint::Current)
        .map_err(|error| TaskError::Shape(error.to_string()))?
    else {
        return Ok(Vec::new());
    };
    let mut state: LiveState = serde_json::from_value(snapshot.value.clone()).map_err(|error| {
        TaskError::Shape(format!("pi.live {live_id} is not a LiveState: {error}"))
    })?;
    let mut writes = Vec::new();
    let mut changed = false;
    let status = outcome
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("faulted");

    match record.kind.as_str() {
        "pi.generation" => {
            let Some(run) = state.run.clone() else {
                return Ok(Vec::new());
            };
            if run.task_id != record.id {
                return Ok(Vec::new());
            }
            // 答案已经进转录（`run.afterRun` / `run.yield`），或这一轮的输入已经按答案结算
            // （全部 `done`）：不把已答的 submission retroactively 改成失败（票 #157 §3）。
            //
            // 记录本身在这里已经**不是**活状态（`terminal` / `completing` 都把 checkpoint 摘掉），
            // 所以判据只能来自 `pi.live` + submissions —— 那也正是「答案是否已经落库」的真相。
            let mut answered = run.after_run.is_some() || run.yield_.is_some();
            if !answered && !run.inputs.is_empty() {
                answered = true;
                for id in &run.inputs {
                    let settled_done = storage
                        .submission(*id)
                        .map_err(|error| TaskError::Shape(error.to_string()))?
                        .and_then(|record| {
                            record
                                .get("status")
                                .and_then(Value::as_str)
                                .map(|status| status == "done")
                        })
                        .unwrap_or(false);
                    if !settled_done {
                        answered = false;
                        break;
                    }
                }
            }
            if !answered {
                let (reason, detail, failure_reason) = if status == "orphaned" {
                    let reason = outcome
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("missing_task")
                        .to_string();
                    (
                        reason.clone(),
                        Some(reason),
                        crate::harness::live::RunFailureReason::Orphaned,
                    )
                } else {
                    let message = outcome
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    (
                        "faulted".to_string(),
                        message,
                        crate::harness::live::RunFailureReason::Faulted,
                    )
                };
                writes.extend(settle_run_inputs(
                    storage,
                    &run,
                    &reason,
                    detail.clone(),
                    now,
                )?);
                // §5.4 末段 / §8.3：故障 / 孤儿结算把**已提交的 partial** 落成一条 aborted
                // `pi.assistant` entry（与 abort handler 同一条规矩）：半截正文不许只留在
                // live 里没人收。entry 的 `reason` 不盖（TerminalReason 里没有 aborted 这一
                // 变体；「被中止」由 message 的 stopReason=aborted 表达，与 commands::cancel
                // 的 user_cancel entry 同一条转录规矩）。
                if status == "orphaned" || status == "faulted" {
                    if let Some(generation) = &state.generation {
                        if let Some(message) = &generation.message {
                            if let Some(object) = message.as_object() {
                                let mut body = object.clone();
                                body.insert("stopReason".to_string(), json!("aborted"));
                                let entry_id = storage
                                    .mint_id()
                                    .map_err(|error| TaskError::Shape(error.to_string()))?;
                                writes.push(StorageWrite::Entry(json!({
                                    "id": entry_id,
                                    "conversationId": record.conversation_id,
                                    "kind": "pi.assistant",
                                    "model": [Value::Object(body)],
                                })));
                            }
                        }
                    }
                }
                state.run_failure = Some(crate::harness::live::RunFailure {
                    task_id: record.id,
                    inputs: run.inputs.clone(),
                    reason: failure_reason,
                    detail,
                    first: run.first,
                });
            }
            state.run = None;
            state.generation = None;
            state.tools = None;
            changed = true;
        }
        "pi.tool" => {
            // 槽标 `done`、清掉跑动时公布的东西；**不**写 `entry`（不伪造结果）。
            if let Some(slot) = live::tool_slot(&mut state, record.id) {
                live::finish_slot(slot);
                changed = true;
            }
        }
        "pi.compaction" if live::compaction_status(&state, record.id).is_some() => {
            // spec §8.7「Failure」：调度器 faulted / orphaned 的压缩要留一条失败展示
            // （fault 的 message / orphan 的 reason），不能只把状态悄悄删掉。
            let error = if status == "orphaned" {
                outcome
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("missing_task")
                    .to_string()
            } else {
                outcome
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("compaction was faulted")
                    .to_string()
            };
            live::fail_compaction_status(&mut state, record.id, error);
            changed = true;
        }
        _ => {}
    }

    if changed {
        writes.push(StorageWrite::DocumentChange {
            id: live_id,
            content: crate::storage::writes::DocumentContent::Base {
                version: snapshot.version,
                value: serde_json::to_value(&state).map_err(|error| {
                    TaskError::Shape(format!("pi.live {live_id} cannot be encoded: {error}"))
                })?,
            },
        });
    }
    Ok(writes)
}

/// 这条会话当前的 `pi.live` 文档 id（没有就是没有）。
fn live_document(storage: &Storage, conversation_id: Id) -> Result<Option<Id>, TaskError> {
    let address = json!({
        "kind": "pi.live",
        "scope": { "kind": "conversation", "conversationId": conversation_id },
    });
    Ok(storage
        .find_document(&address, DocumentPoint::Current)
        .map_err(|error| TaskError::Shape(error.to_string()))?
        .and_then(|record| record.get("id").and_then(Value::as_i64)))
}

/// 把这一轮列出的输入按 `unanswered` + `reason` 结算（已 `done` / `unanswered` 的跳过 ——
/// 已答的 submission 不许被 retroactively 改成失败）。带 `notify` 的同一批投 `SubmissionSettled`。
fn settle_run_inputs(
    storage: &Storage,
    run: &crate::harness::live::LiveRun,
    reason: &str,
    detail: Option<String>,
    now: i64,
) -> Result<Vec<StorageWrite>, TaskError> {
    let mut writes = Vec::new();
    for id in &run.inputs {
        let Some(mut record) = storage
            .submission(*id)
            .map_err(|error| TaskError::Shape(error.to_string()))?
        else {
            continue;
        };
        let status = record.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "done" || status == "unanswered" {
            continue;
        }
        record["status"] = json!("unanswered");
        record["reason"] = json!(reason);
        if let Some(detail) = &detail {
            record["detail"] = json!(detail);
        }
        if let Some(notify) = record.get("notify").cloned() {
            if let Some(write) = settled_notify_write(storage, &notify, &record, now)? {
                writes.push(write);
            }
        }
        writes.push(StorageWrite::Submission(record));
    }
    Ok(writes)
}

/// 内建 `SubmissionSettled` 投给 `notify` 指定的任务/key（与 `pi.generation` 的同一规则）。
fn settled_notify_write(
    storage: &Storage,
    notify: &Value,
    settled: &Value,
    now: i64,
) -> Result<Option<StorageWrite>, TaskError> {
    let Some(task_id) = notify.get("taskId").and_then(Value::as_i64) else {
        return Ok(None);
    };
    let Some(key) = notify.get("key").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(value) = storage
        .task(task_id)
        .map_err(|error| TaskError::Shape(error.to_string()))?
    else {
        return Ok(None);
    };
    let record = record_of(value, task_id)?;
    let token = crate::harness::submissions::submission_settled();
    let delivery = crate::tasks::signals::deliver(&record, &token, key, settled, now.max(0) as u64)
        .map_err(|error| TaskError::Shape(error.to_string()))?;
    match delivery.record {
        Some(record) => Ok(Some(StorageWrite::Task(to_value(&record)?))),
        None => Ok(None),
    }
}
