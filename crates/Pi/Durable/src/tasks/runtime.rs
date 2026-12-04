//! TaskRuntime：phase handler / abort handler 手里那个**带 gate 的运行时**（spec §5.1，票 #135 / A2）。
//!
//! 上游 `TaskRuntime` 把 `Tx` 交给 handler；本库没有 `Tx`（提交是一批写），所以这里只暴露
//! 一组**会先重读、再 gate、再提交**的方法：
//!
//! - [`commit`](TaskRuntime::commit)：可带一个 [`NextState`] 与额外写；run 模式下任务一旦带
//!   abort mark 就拒绝（结构性 gate，不靠调用方自觉）。
//! - [`get_task`](TaskRuntime::get_task) / [`outcomes`](TaskRuntime::outcomes)：读已提交记录。
//! - [`memo`](TaskRuntime::memo)：first-writer-wins。
//!
//! invocation 一旦结束（[`InvocationSignal::end`]），所有 runtime 操作 reject —— 这正是
//! 「mark 之后 run invocation 不得再提交」与「abort 后 handler 上下文一起 abort」的落点。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::tasks::limit::RestartLimit;
use crate::tasks::state::{CommitError, JoinPolicy, NextState};
use crate::session::tasks::ToolFinishPlan;
use crate::types::{SubmissionDraft, TaskRecord};
use crate::Id;

use super::scheduler::Scheduler;

/// 一次提交里要新建的一条 entry（id 由提交点在锁内 mint，与那条写同一事务）。
///
/// A3（`pi.generation`）要在同一次状态转换里追加 assistant / tool-result entry：id 必须在
/// 「读到当前记录 → mint → 落库」这同一把存储锁里发，否则两个写者会撞 id。所以 handler 只交
/// 一份「草稿」，mint 与拼装都在 [`crate::session::tasks::TaskHost`] 里做。
#[derive(Clone, Debug)]
pub struct EntryDraft {
    /// entry kind（`pi.assistant` / `pi.tool-result` …）。
    pub kind: String,
    /// 除 `id` / `conversationId` / `kind` 之外的字段（`model` / `submissionId` / `reason` …）。
    pub fields: Map<String, Value>,
}

impl EntryDraft {
    pub fn new(kind: impl Into<String>, fields: Value) -> Self {
        let fields = fields.as_object().cloned().unwrap_or_default();
        Self {
            kind: kind.into(),
            fields,
        }
    }
}

/// 一次 `commit_with` 的结果。`entry_ids` 与 `entries` 一一对应。
#[derive(Clone, Debug)]
pub struct Committed {
    pub record: TaskRecord,
    pub entry_ids: Vec<Id>,
}

/// 一次内存里的执行是 run 还是 abort（spec §5.4：mode 易失，reopen 后从 durable mark 推导）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvocationMode {
    Run,
    Abort,
}

/// 一次 invocation 的取消 / 结束信号。`ended` 之后 runtime 操作一律拒绝。
#[derive(Debug)]
pub struct InvocationSignal {
    ended: AtomicBool,
}

impl InvocationSignal {
    pub fn new() -> Self {
        Self {
            ended: AtomicBool::new(false),
        }
    }

    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    pub fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

impl Default for InvocationSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// phase / abort handler 手里的运行时。克隆廉价（持 `Arc`）。
#[derive(Clone)]
pub struct TaskRuntime {
    scheduler: Arc<Scheduler>,
    task_id: Id,
    conversation_id: Id,
    mode: InvocationMode,
    signal: Arc<InvocationSignal>,
}

impl TaskRuntime {
    pub(crate) fn new(
        scheduler: Arc<Scheduler>,
        task_id: Id,
        conversation_id: Id,
        mode: InvocationMode,
        signal: Arc<InvocationSignal>,
    ) -> Self {
        Self {
            scheduler,
            task_id,
            conversation_id,
            mode,
            signal,
        }
    }

    pub fn task_id(&self) -> Id {
        self.task_id
    }

    pub fn conversation_id(&self) -> Id {
        self.conversation_id
    }

    pub fn mode(&self) -> InvocationMode {
        self.mode
    }

    /// invocation 是否已经结束。handler 可以拿它自己决定提前收尾。
    pub fn is_ended(&self) -> bool {
        self.signal.ended()
    }

    /// **决策区印章**：handler 在「读世界」之前取它，然后 `await` 外部世界（慢审批 / 子任务 /
    /// 网络），最后用 [`commit_if_unchanged`](Self::commit_if_unchanged) 落决策。
    ///
    /// 决策读的是**已提交**世界（提交是串行的，读到的一致）。
    pub async fn world(&self) -> Result<crate::session::WorldStamp, CommitError> {
        self.gate()?;
        self.scheduler.runtime_world().await
    }

    /// **会话级决策区印章**（`#160` E 收尾）：决策只读这条会话的东西时用它 —— 跨会话的提交
    /// 不作废它（多会话并发时全库印章会把彼此的重试预算烧光）。同 [`commit_if_unchanged`] 的
    /// 用法，配 [`commit_if_conversation_unchanged`](Self::commit_if_conversation_unchanged)。
    pub async fn conversation_world(
        &self,
    ) -> Result<crate::session::ConversationStamp, CommitError> {
        self.gate()?;
        self.scheduler.runtime_conversation_world(self.conversation_id).await
    }

    /// 同 [`commit`](Self::commit)，但带决策区印章：读世界之后有别的提交落了库（abort、信号投递、
    /// 别的轮次的状态推进）就 `Err(CommitError::Retry)`，**一个写都不落**。
    ///
    /// 记录面的硬 gate 先判：任务已经 abort / 终态时拿到的是 `AbortMarked` / `Terminal` /
    /// `NotRunning`，不是 `Retry` —— 已经掐断的调用不需要重新决策。
    /// 同 [`commit_if_conversation_unchanged`](Self::commit_if_conversation_unchanged)，但用全库
    /// 印章：跨会话扫的决策用这个。
    pub async fn commit_if_unchanged(
        &self,
        based_on: crate::session::WorldStamp,
        next: Option<NextState>,
        extra: Vec<crate::StorageWrite>,
    ) -> Result<TaskRecord, CommitError> {
        self.commit_checked(crate::session::StampCheck::World(based_on), next, extra).await
    }

    /// 会话级版的 [`commit_if_unchanged`](Self::commit_if_unchanged)：印章只覆盖本会话 ——
    /// 别的会话提交不作废这次决策；本会话被碰（或全作废水位前进）才 `Retry`。
    pub async fn commit_if_conversation_unchanged(
        &self,
        based_on: crate::session::ConversationStamp,
        next: Option<NextState>,
        extra: Vec<crate::StorageWrite>,
    ) -> Result<TaskRecord, CommitError> {
        self.commit_checked(crate::session::StampCheck::Conversation(based_on), next, extra).await
    }

    async fn commit_checked(
        &self,
        based_on: crate::session::StampCheck,
        next: Option<NextState>,
        extra: Vec<crate::StorageWrite>,
    ) -> Result<TaskRecord, CommitError> {
        self.gate()?;
        if self.mode == InvocationMode::Abort {
            if let Some(next) = &next {
                if matches!(
                    next,
                    NextState::Waiting { .. } | NextState::Sleeping { .. }
                ) {
                    return Err(CommitError::Task(crate::tasks::state::TaskError::Shape(
                        "an abort handler cannot wait or sleep".to_string(),
                    )));
                }
            }
        }
        self.scheduler
            .runtime_commit_at(self.task_id, self.mode, Some(based_on), next, extra)
            .await
    }

    /// Harness 钟现在几毫秒（注入钟，不读 `SystemTime`）。
    pub fn now_ms(&self) -> i64 {
        self.scheduler.now_ms()
    }

    /// 提交一个下一状态（可带额外写）。走 gate + 同一次事务。
    pub async fn commit(
        &self,
        next: Option<NextState>,
        extra: Vec<crate::StorageWrite>,
    ) -> Result<TaskRecord, CommitError> {
        self.gate()?;
        // abort handler 不能 wait / sleep（spec §5.5）。
        if self.mode == InvocationMode::Abort {
            if let Some(next) = &next {
                if matches!(
                    next,
                    NextState::Waiting { .. } | NextState::Sleeping { .. }
                ) {
                    return Err(CommitError::Task(crate::tasks::state::TaskError::Shape(
                        "an abort handler cannot wait or sleep".to_string(),
                    )));
                }
            }
        }
        let record = self
            .scheduler
            .runtime_commit(self.task_id, self.mode, next, extra)
            .await?;
        Ok(record)
    }

    /// **准入一条 submission**，与 `extra` 同一批提交（#158；上游 `admit(tx, draft)` 的投影）。
    ///
    /// C4 的 `afterRun` / `afterTools` 任务用它放 write / steer / follow-up：`pi.live.run` 还
    /// 在时（包括 `run.inputs = []` 的收尾段）按 `whenBusy` 排队，任务自己的写与准入同一次
    /// 提交；被拒（`Busy` / `Idle`）时一条也不落。任务记录本身不变。
    pub async fn admit(
        &self,
        draft: &SubmissionDraft,
        extra: Vec<crate::StorageWrite>,
    ) -> Result<
        crate::harness::submissions::AdmissionOutcome,
        crate::harness::submissions::RuntimeAdmissionError,
    > {
        self.gate()
            .map_err(crate::harness::submissions::RuntimeAdmissionError::Commit)?;
        let (outcome, _record) = self
            .scheduler
            .runtime_admit(self.task_id, self.mode, draft, extra)
            .await?;
        Ok(outcome)
    }

    /// 同 [`commit`](Self::commit)，但**在同一次提交里**追加若干 entry（id 锁内 mint），
    /// 并带回这些 entry 的 id。A3 的 `pi.generation` 用它把 assistant / tool-result entry 与
    /// 那次状态转换写成一批。
    pub async fn commit_with(
        &self,
        next: Option<NextState>,
        entries: Vec<EntryDraft>,
        extra: Vec<crate::StorageWrite>,
    ) -> Result<Committed, CommitError> {
        self.gate()?;
        if self.mode == InvocationMode::Abort {
            if let Some(next) = &next {
                if matches!(
                    next,
                    NextState::Waiting { .. } | NextState::Sleeping { .. }
                ) {
                    return Err(CommitError::Task(crate::tasks::state::TaskError::Shape(
                        "an abort handler cannot wait or sleep".to_string(),
                    )));
                }
            }
        }
        self.scheduler
            .runtime_commit_with(self.task_id, self.mode, next, entries, extra)
            .await
    }

    /// 建一条子任务（压缩）。
    pub async fn create_task(
        &self,
        new: crate::session::tasks::NewTask,
    ) -> Result<TaskRecord, CommitError> {
        self.gate()?;
        self.scheduler.runtime_create_task(new).await
    }

    /// 提交一批不绑当前任务状态的写（压缩状态落 `pi.live`）。
    pub async fn commit_writes(&self, writes: Vec<crate::StorageWrite>) -> Result<(), CommitError> {
        self.gate()?;
        self.scheduler.runtime_commit_writes(writes).await
    }

    /// 只提交下一状态。
    pub async fn commit_state(&self, next: NextState) -> Result<TaskRecord, CommitError> {
        self.commit(Some(next), Vec::new()).await
    }

    /// 同 [`commit_with`](Self::commit_with)，但下一状态与额外写在这一批 entry 的 id 铸好之后
    /// 才算（C4 #147：答案 entry 的 id 要在同一批里写进 `outcome` / `pi.live.run`）。
    pub async fn commit_then<F, G>(
        &self,
        entries: Vec<EntryDraft>,
        extra: Vec<crate::StorageWrite>,
        next_of: F,
        extra_of: G,
    ) -> Result<Committed, CommitError>
    where
        F: FnOnce(&crate::session::tasks::MintedIds) -> Option<NextState>,
        G: FnOnce(&crate::session::tasks::MintedIds) -> Result<Vec<crate::StorageWrite>, String>,
    {
        self.gate()?;
        self.scheduler
            .runtime_commit_then(
                self.task_id,
                self.mode,
                entries,
                extra,
                next_of,
                extra_of,
            )
            .await
    }

    /// 在同一次提交里建若干**子任务**（C4 #147 的 `hookTask`）：子任务 id 由提交点铸，
    /// `next_of` / `extra_of` 拿到两组 id（entry / children）之后才决定 `waiting.on` 与
    /// `pi.live.run.afterRun.tasks`。
    pub async fn spawn_children<F, G>(
        &self,
        children: Vec<crate::session::tasks::NewTask>,
        entries: Vec<EntryDraft>,
        extra: Vec<crate::StorageWrite>,
        next_of: F,
        extra_of: G,
    ) -> Result<(Committed, crate::session::tasks::MintedIds), CommitError>
    where
        F: FnOnce(&crate::session::tasks::MintedIds) -> Option<NextState>,
        G: FnOnce(&crate::session::tasks::MintedIds) -> Result<Vec<crate::StorageWrite>, String>,
    {
        self.gate()?;
        self.scheduler
            .runtime_spawn_then(
                self.task_id,
                self.mode,
                children,
                entries,
                extra,
                next_of,
                extra_of,
            )
            .await
    }

    /// 推进到下一个 checkpoint（`running`）。
    pub async fn advance(&self, checkpoint: Value) -> Result<TaskRecord, CommitError> {
        self.commit_state(NextState::Running { checkpoint }).await
    }

    /// 提交终态 outcome。
    pub async fn finish(&self, outcome: Value) -> Result<TaskRecord, CommitError> {
        self.commit_state(NextState::Terminal { outcome }).await
    }

    /// 挂起等别的任务。
    pub async fn wait(
        &self,
        on: Vec<Id>,
        policy: JoinPolicy,
        checkpoint: Value,
    ) -> Result<TaskRecord, CommitError> {
        self.commit_state(NextState::Waiting {
            checkpoint,
            on,
            policy,
        })
        .await
    }

    /// 睡到 `until`（注入钟的 epoch ms）再从 `checkpoint` 续跑。
    pub async fn sleep_until(&self, until: u64, checkpoint: Value) -> Result<TaskRecord, CommitError> {
        self.commit_state(NextState::Sleeping {
            checkpoint,
            until: Some(until),
            signals: Vec::new(),
        })
        .await
    }

    /// 睡在 signal 上（可选同时等时间，B2 #139）。
    pub async fn sleep_signals(
        &self,
        signals: Vec<crate::tasks::signals::SignalKey>,
        until: Option<u64>,
        checkpoint: Value,
    ) -> Result<TaskRecord, CommitError> {
        self.commit_state(NextState::Sleeping {
            checkpoint,
            until,
            signals,
        })
        .await
    }

    /// 这条会话的 `restartLimit`（内置任务自己判「到上限没」，见 [`crate::tasks::limit`]）。
    pub fn restart_limit(&self) -> RestartLimit {
        self.scheduler.restart_limit()
    }

    /// 读一份已提交文档的值（`pi.live` 等）。缺文档返回 `None`。
    pub async fn snapshot(&self, id: Id) -> Result<Option<Value>, CommitError> {
        self.gate()?;
        Ok(self
            .scheduler
            .runtime_document(id)
            .await?
            .map(|document| document.value))
    }

    /// 读一份已提交文档（带版本，给构造 `DocumentChange` 用）。
    pub async fn document(&self, id: Id) -> Result<Option<crate::StoredDocument>, CommitError> {
        self.gate()?;
        self.scheduler.runtime_document(id).await
    }

    /// 按 `kind` 取这条会话的**在世**文档（spec §6 的 `tx.doc(InboxDoc, conversation)` 读面）。
    /// 地址 = `{kind, scope: conversation}`；缺文档返回 `None`。
    pub async fn conversation_document(
        &self,
        kind: &str,
    ) -> Result<Option<crate::StoredDocument>, CommitError> {
        self.gate()?;
        self.scheduler
            .runtime_find_document(self.conversation_id, kind)
            .await
    }

    /// 按 `(kind, key)` 取 `task_id` 作用域里**在世**的文档（B4 #141 的 `NestedCallDoc`：
    /// 调用方的任务域文档族，key = 嵌套调用的 key）。缺文档返回 `None`。
    pub async fn task_document(
        &self,
        task_id: Id,
        kind: &str,
        key: &str,
    ) -> Result<Option<crate::StoredDocument>, CommitError> {
        self.gate()?;
        self.scheduler
            .runtime_find_task_document(task_id, kind, key)
            .await
    }

    /// 读一条已提交的 submission 记录（给边界上结算 queued write 用）。
    pub async fn submission(&self, id: Id) -> Result<Option<Value>, CommitError> {
        self.gate()?;
        self.scheduler.runtime_submission(id).await
    }

    /// 把一批花费记进会话的 `pi.usage`（spec §8.6），返回**与本次提交同批**要写的写。
    ///
    /// 调用方在下一次 `commit` / `commit_with` 里把它塞进 `extra`，于是「模型请求 / 工具结果 /
    /// 嵌套调用 / 压缩摘要的 usage」与产生它的 entry / 状态转换落在同一个提交里（不是事后补账）。
    pub async fn record_usage(
        &self,
        contributions: &[crate::UsageContribution],
    ) -> Result<Vec<crate::StorageWrite>, CommitError> {
        self.gate()?;
        self.scheduler
            .runtime_usage_writes(self.conversation_id, contributions)
            .await
    }

    /// 这条会话已提交的 entry（升序，最多 `limit` 条，`model` 字段是 JSON 数组）。
    pub async fn entries(&self, conversation_id: Id, limit: usize) -> Result<Vec<Value>, CommitError> {
        self.gate()?;
        self.scheduler.runtime_entries(conversation_id, limit).await
    }

    /// 读一条已提交任务记录。
    pub async fn get_task(&self, id: Id) -> Result<Option<TaskRecord>, CommitError> {
        self.gate()?;
        self.scheduler.runtime_get_task(id).await
    }

    /// 铸一个新 id（D1 #150）。边界要在**同一次提交**里写 entry / submission / 后继任务，
    /// 所以先在这里拿 id，再自己拼那批写（与 [`commit_with`](Self::commit_with) 的 entry 薄荷
    /// 同一分配器；`mint_id` 只推进内存分配器，随下一批提交落库）。
    pub async fn mint_id(&self) -> Result<Id, CommitError> {
        self.gate()?;
        self.scheduler.runtime_mint_id().await
    }

    /// 一批任务的终态 outcome（按给定顺序）。任一未终态就报错。
    pub async fn outcomes(&self, ids: &[Id]) -> Result<Vec<Value>, CommitError> {
        self.gate()?;
        self.scheduler.runtime_outcomes(ids).await
    }

    /// first-writer-wins 的 memo。
    pub async fn memo(&self, name: &str, candidate: Value) -> Result<Value, CommitError> {
        self.gate()?;
        self.scheduler
            .runtime_memo(self.task_id, self.mode, name, candidate)
            .await
    }

    /// 读一个 signal key 的已提交状态（`beforeTool` 醒来后用）：`None` / `Value` / `Expired`。
    pub async fn read_signal(
        &self,
        token: &crate::tasks::signals::SignalToken,
        key: &str,
    ) -> Result<Option<crate::tasks::signals::SignalState>, CommitError> {
        self.gate()?;
        self.scheduler
            .runtime_read_signal(self.task_id, token, key)
            .await
    }

    /// **提交一条工具终态结果**（`pi.tool` 相位用，票 #140 / B3 + #146 / C3）：结果 entry + 终态 /
    /// `completing` hold 走 A5 `TaskHost::finish_tool` 的同一条原子路径（entry id 锁内 mint、
    /// `durationMs` 从 `startedAt` 算起，含 park 整段）。run 模式下任务已带 abort mark 时拒绝
    /// （结构性 gate）。返回 `ToolFinish`（终态 / `completing`），供调用方判断是否已 hold。
    pub async fn finish_tool(
        &self,
        plan: ToolFinishPlan,
    ) -> Result<crate::session::tasks::ToolFinish, CommitError> {
        self.gate()?;
        self.scheduler
            .runtime_finish_tool(self.task_id, self.mode, plan)
            .await
    }

    // 读一份 memo（没有就是 None）。
    pub async fn read_memo(&self, name: &str) -> Result<Option<Value>, CommitError> {
        self.gate()?;
        let record = self.scheduler.runtime_get_task(self.task_id).await?;
        Ok(record.and_then(|record| {
            record
                .memos
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|memos| memos.get(name).cloned())
        }))
    }

    fn gate(&self) -> Result<(), CommitError> {
        if self.signal.ended() {
            return Err(CommitError::Ended);
        }
        Ok(())
    }
}
