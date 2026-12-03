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
use crate::types::TaskRecord;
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

    /// 压缩 / 工具落地用：同一次事务里 mint entry id、写 entry、结算成 `completed { entryId }`。
    /// 返回 `(committed record, entry id)`。
    pub async fn finish_with_entry(
        &self,
        entry: EntryDraft,
        extra: Vec<crate::StorageWrite>,
    ) -> Result<(TaskRecord, Id), CommitError> {
        self.gate()?;
        self.scheduler
            .runtime_finish_with_entry(self.task_id, self.mode, entry, extra)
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

    /// 读一条已提交的 submission 记录（给边界上结算 queued write 用）。
    pub async fn submission(&self, id: Id) -> Result<Option<Value>, CommitError> {
        self.gate()?;
        self.scheduler.runtime_submission(id).await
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

    /// **提交一条工具终态结果**（`pi.tool` 相位用，票 #140 / B3）：结果 entry + 终态 / `completing`
    /// hold 走 A5 `TaskHost::finish_tool` 的同一条原子路径（entry id 锁内 mint、`durationMs` 从
    /// `startedAt` 算起，含 park 整段）。run 模式下任务已带 abort mark 时拒绝（结构性 gate）。
    pub async fn finish_tool(&self, plan: ToolFinishPlan) -> Result<(), CommitError> {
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
