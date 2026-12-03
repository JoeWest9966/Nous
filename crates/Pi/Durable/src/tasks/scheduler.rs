//! 调度器：预留循环、phase 边界、abort 协议、ownership 遍历、结构化并发（spec §5.1 / §5.3 /
//! §5.4 / §5.5，票 #135 / A2）。
//!
//! ## 这一层做什么
//!
//! 上游 `scheduler.ts` 是任务机器的**驱动**。本库 A1 已经落了记录机器（[`TaskHost`]），A5 落了
//! effect sandwich；这一层把「谁该跑、跑到哪、abort 怎么四级下流、结局什么时候 hold」接起来：
//!
//! | 动作 | 入口 | 上游 |
//! |---|---|---|
//! | 打开对账 + 首轮级联 | [`Scheduler::open`] | `open` |
//! | 跑一轮调度（预留 + 跑 invocation） | [`Scheduler::run_once`] / [`Scheduler::drive`] | `#reserve` / `#run` |
//! | 派生取消标记 / failFast / finalize hold | [`Scheduler::reconcile`] | `#reconcile` / `#marks` / `#finalize` |
//! | abort（直接 / 会话 / 级联） | [`Scheduler::abort_task`] / [`Scheduler::abort_conversation`] | `abort` / `abortConversation` |
//! | idle | [`Scheduler::wait_for_idle`] | `waitForIdle` |
//! | 关闭（不写 outcome） | [`Scheduler::close`] | `join` |
//!
//! ## 与上游的两处结构差（有意，写在这里免得下一个人按上游做错）
//!
//! 1. **没有 `Tx`、也没有决策区 overlay**。上游的决策区「读到未发布的写就等它发布再重跑」长在
//!    `commitWith` 上；本库没有 `Tx`，所以每个决策都是「拿一次存储锁、扫一遍、算出该写什么、
//!    放锁、再逐条提交」。因为**驱动是串行的**（`run_once` 一次跑一轮、同一时刻至多一个写者），
//!    这个窗口今天观察不到；`docs/pitfalls.md` 记一条，等 C0/写者变多时补 `commit_with`。
//! 2. **invocation 是「同步跑到停」而不是常驻 tokio task**。上游 handler 在 Session 线外跑、abort
//!    时 `signal + join`；本库把一次 invocation 在 `run_task` 里跑到它自然停（park / terminal /
//!    fault / 撞 abort mark），**四步 abort 协议**仍然成立：mark 先落，run 循环每个 phase 前重读、
//!    一旦见到 mark 就 `signal.end()` 并不再提交；owned 工作排干后才起 abort invocation。结构性
//!    gate 在 [`TaskHost::runtime_commit`]（run 模式带 mark → 拒绝），不靠调用方自觉。
//!
//! ## 边界（票面原话）
//!
//! 不做 sleep / signal 的**驱动**（B1 已落睡眠，B2 做 signal；本层只让到点的 sleeping 可跑），
//! 不驱动生成（A3 把 generation 落成任务定义）。A2 只搬调度器 + ownership + 并发原语。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::harness::clock::Clock;
use crate::session::tasks::{ReserveOutcome, TaskHost, TaskHostError};
use crate::session::Session;
use crate::tasks::state::{
    outcome, sleep_deadline, status, BlockedReason, CommitError, NextState, TaskError, TaskStatus,
};
use crate::tasks::{signals, sleep, version};
use crate::types::{AbortReason, TaskRecord};
use crate::{Id, StorageWrite};

use super::defs::{DefinitionIdentity, TaskRegistry, TaskSpec};
use super::ownership::{has_intent, OwnershipIndex};
use super::report::{
    NoReports, ReportSink, ReportTask, TaskReport, TaskReportKind,
};
use super::runtime::{InvocationMode, InvocationSignal, TaskRuntime};

/// 调度器的失败。全都是「这次调用没法继续」；存储失败会把会话关掉（`TaskHostError` 里那条）。
#[derive(Debug)]
pub enum SchedulerError {
    Closed,
    TaskHost(TaskHostError),
    Commit(CommitError),
    Task(TaskError),
    Message(String),
}

impl std::fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("session is closed"),
            Self::TaskHost(error) => write!(f, "{error}"),
            Self::Commit(error) => write!(f, "{error}"),
            Self::Task(error) => write!(f, "{error}"),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SchedulerError {}

impl From<TaskHostError> for SchedulerError {
    fn from(error: TaskHostError) -> Self {
        Self::TaskHost(error)
    }
}
impl From<CommitError> for SchedulerError {
    fn from(error: CommitError) -> Self {
        Self::Commit(error)
    }
}
impl From<TaskError> for SchedulerError {
    fn from(error: TaskError) -> Self {
        Self::Task(error)
    }
}
impl From<crate::StorageError> for SchedulerError {
    fn from(error: crate::StorageError) -> Self {
        Self::Message(error.to_string())
    }
}

/// abort 的结果（上游 `"marked" | "terminal"`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortOutcome {
    /// 打了 mark，abort handler 还没跑（或没有可跑的 handler）。
    Marked,
    /// 已经到了终态。
    Terminal,
}

/// `inspect()` 的一条：一个活任务的派生状态（blocked / phase / 在等谁）。
#[derive(Clone, Debug, PartialEq)]
pub struct TaskInspection {
    pub id: Id,
    pub conversation_id: Id,
    pub kind: String,
    pub version: i64,
    pub status: TaskStatus,
    pub background: bool,
    pub abort_requested: bool,
    pub abort_reason: Option<AbortReason>,
    pub blocked: Option<BlockedReason>,
    /// blocked 的那句人话（上游 `TaskInspection.blocked.error`）；未 blocked 时没有。
    pub blocked_error: Option<String>,
    pub phase: Option<String>,
    pub waiting_on: Vec<Id>,
}

struct SchedulerState {
    closing: bool,
    /// `abandonOnRestart` 的首次预留 pass 还没跑过（纯 open 不标记，第一次调度才标）。
    first_pass_pending: bool,
    /// 有一次「gate 该被唤醒重审」的信号（open 首轮 / 注册表发布 / 快照替换）。
    /// 下一次 `candidates()` 会把它消费掉，把睡着的 parked gate 放成可跑。
    gate_wake_pending: bool,
}

/// 一条待打的取消标记：目标任务 + 可选的 `restart` 原因。
type Mark = (Id, Option<AbortReason>);

/// 一次 reconcile pass 算出来的、要落库的动作。
struct ReconcilePlan {
    abandon: Vec<Id>,
    cascade: Vec<Mark>,
    failfast: Vec<Mark>,
    finalize: Vec<Id>,
}

/// 一条会话上的调度器。见模块文档。
pub struct Scheduler {
    session: Arc<Session>,
    host: Arc<TaskHost>,
    registry: Arc<dyn TaskRegistry>,
    state: Mutex<SchedulerState>,
    /// 报告的去处（`migration_failed` / `task_outdated`，spec §10.1）。
    reports: Arc<dyn ReportSink>,
    /// 已经失败过的迁移：kind → (定义身份, 人话)。同一条身份上**不再重跑** `migrate`、
    /// 也不再报第二次（spec §5.4「reported once ... retried only after the registry resolves a
    /// different definition object」）。
    failed_migrations: Mutex<BTreeMap<String, (DefinitionIdentity, String)>>,
}

impl Scheduler {
    /// 打开并跑一次对账（`running` → `pending` + `restarts+1`）。**不**在这里标 `abandonOnRestart`
    /// ——纯检查的 open 不标任何任务（spec §5.4）；第一次 `drive` / 调度 pass 才标。
    pub async fn open(
        session: Arc<Session>,
        clock: Arc<dyn Clock>,
        registry: Arc<dyn TaskRegistry>,
        limit: crate::tasks::limit::RestartLimit,
    ) -> Result<Arc<Self>, SchedulerError> {
        Self::open_with_reports(session, clock, registry, limit, Arc::new(NoReports)).await
    }

    /// 同 [`open`](Self::open)，但把任务报告交给宿主（`migration_failed` / `task_outdated`）。
    pub async fn open_with_reports(
        session: Arc<Session>,
        clock: Arc<dyn Clock>,
        registry: Arc<dyn TaskRegistry>,
        limit: crate::tasks::limit::RestartLimit,
        reports: Arc<dyn ReportSink>,
    ) -> Result<Arc<Self>, SchedulerError> {
        let host = Arc::new(TaskHost::new(session.clone(), clock.clone()).with_restart_limit(limit));
        host.open().await?;
        Ok(Arc::new(Self {
            session,
            host,
            registry,
            state: Mutex::new(SchedulerState {
                closing: false,
                first_pass_pending: true,
                gate_wake_pending: true,
            }),
            reports,
            failed_migrations: Mutex::new(BTreeMap::new()),
        }))
    }

    /// 方便测试：默认 `restartLimit`。
    pub async fn open_default(
        session: Arc<Session>,
        clock: Arc<dyn Clock>,
        registry: Arc<dyn TaskRegistry>,
    ) -> Result<Arc<Self>, SchedulerError> {
        Self::open(
            session,
            clock,
            registry,
            crate::tasks::limit::RestartLimit::default(),
        )
        .await
    }

    pub fn host(&self) -> &Arc<TaskHost> {
        &self.host
    }

    pub fn registry(&self) -> &Arc<dyn TaskRegistry> {
        &self.registry
    }

    pub fn restart_limit(&self) -> crate::tasks::limit::RestartLimit {
        self.host.restart_limit()
    }

    /// 构造一个**只驱动指定任务**的调度器：不跑全局 `open()` 对账（那会扫全库的 running）。
    /// A3 的 `GenerationRunner` 用它按会话里的「一轮」跑一个 generation 任务，而不是常驻调度。
    pub async fn open_scoped(
        session: Arc<Session>,
        clock: Arc<dyn Clock>,
        registry: Arc<dyn TaskRegistry>,
        limit: crate::tasks::limit::RestartLimit,
    ) -> Result<Arc<Self>, SchedulerError> {
        let host = Arc::new(TaskHost::new(session.clone(), clock.clone()).with_restart_limit(limit));
        Ok(Arc::new(Self {
            session,
            host,
            registry,
            state: Mutex::new(SchedulerState {
                closing: false,
                first_pass_pending: false,
                gate_wake_pending: true,
            }),
            reports: Arc::new(NoReports),
            failed_migrations: Mutex::new(BTreeMap::new()),
        }))
    }

    /// 对单条任务做打开对账（崩溃后 `running` → `pending` + `restarts` + 1）。
    pub async fn reconcile_task(&self, id: Id) -> Result<TaskRecord, SchedulerError> {
        self.host.reconcile_one(id).await.map_err(Into::into)
    }

    /// 跑**指定这一条**任务的 run / abort invocation（不扫描别的任务）。
    pub async fn run_task_now(
        self: &Arc<Self>,
        id: Id,
        mode: InvocationMode,
    ) -> Result<bool, SchedulerError> {
        self.run_task(id, mode).await
    }

    pub fn now_ms(&self) -> i64 {
        self.host.now_ms()
    }

    /// 读一份已提交文档（压缩状态的写入面用）。
    pub async fn read_document(&self, id: Id) -> Result<Option<crate::StoredDocument>, String> {
        self.session
            .snapshot(id)
            .await
            .map_err(|error| error.to_string())
    }

    /// 提交一批不绑当前任务状态的写。
    pub async fn commit_writes(&self, writes: Vec<StorageWrite>) -> Result<(), String> {
        self.runtime_commit_writes(writes)
            .await
            .map_err(|error| error.to_string())
    }

    pub fn is_closing(&self) -> bool {
        self.state.lock().expect("state poisoned").closing
    }

    /// 让第一次调度 pass 去标 `abandonOnRestart`（宿主第一次 submission / wait 时调）。
    pub fn resume(&self) {
        // 首轮 pass 标志本来就在 open 时置 true；resume 只是给宿主一个明确的入口。
    }

    /// **注册表发布 / 快照替换**后调一次：唤醒所有睡在 gate 上的 parked 调用重审
    /// （spec §7.2「The gates installed now decide」）。下一次调度 pass 会把它们放成可跑。
    pub fn publish_gates(&self) {
        self.state.lock().expect("state poisoned").gate_wake_pending = true;
    }

    /// **Registry 发布 / 快照替换**后调一次：让被定义卡住的任务重新可被考虑。
    ///
    /// spec §5.4：「only a registry change can let it run, and it makes `onWake` report it
    /// active」—— blocked 不是持久状态，所以这里不写库，只叫醒下一轮决策。
    pub fn registry_changed(&self) {
        self.publish_gates();
    }

    /// 跑到没有进展为止（预留 + 跑 + 对账，直到稳定）。
    pub async fn drive(self: &Arc<Self>) -> Result<(), SchedulerError> {
        loop {
            if self.is_closing() {
                return Ok(());
            }
            let progressed = self.run_once().await?;
            if !progressed {
                return Ok(());
            }
        }
    }

    /// 跑**一轮**调度：先对账（mark / failFast / finalize），再预留并跑每个可跑任务。
    /// 返回这一轮是否真的推进了什么（否则调用方可以停）。
    pub async fn run_once(self: &Arc<Self>) -> Result<bool, SchedulerError> {
        if self.is_closing() {
            return Ok(false);
        }
        let mut progressed = false;
        if self.reconcile().await? {
            progressed = true;
        }
        let candidates = self.candidates().await?;
        for (id, mode) in candidates {
            if self.is_closing() {
                break;
            }
            if self.run_task(id, mode).await? {
                progressed = true;
            }
        }
        Ok(progressed)
    }

    /// `waitForIdle`：跑到普通遍历里没有活的非后台任务。
    pub async fn wait_for_idle(self: &Arc<Self>, conversation: Option<Id>) -> Result<(), SchedulerError> {
        loop {
            if self.is_closing() {
                return Ok(());
            }
            let progressed = self.run_once().await?;
            if self.idle(conversation).await? {
                return Ok(());
            }
            if !progressed {
                // 卡住了（定义缺失 / 循环依赖）：不再空转，交给调用方。
                return Ok(());
            }
        }
    }

    /// 等一条任务到终态。
    pub async fn wait_for_task(self: &Arc<Self>, id: Id) -> Result<TaskRecord, SchedulerError> {
        loop {
            if let Some(record) = self.host.load(id).await? {
                if matches!(status(&record), Ok(TaskStatus::Terminal)) {
                    return Ok(record);
                }
            }
            if self.is_closing() {
                return Err(SchedulerError::Closed);
            }
            let progressed = self.run_once().await?;
            if !progressed {
                if let Some(record) = self.host.load(id).await? {
                    if matches!(status(&record), Ok(TaskStatus::Terminal)) {
                        return Ok(record);
                    }
                }
                return Err(SchedulerError::Message(format!(
                    "task {id} did not reach a terminal state"
                )));
            }
        }
    }

    /// 直接 abort 一条任务：commit mark → 跑到它终态（abort handler 在 owned 工作排干后跑）。
    ///
    /// 这是**四步 abort 协议**的本库落点：mark 先落（durable）；run 循环下一次重读见到 mark 就
    /// `signal.end()` 不再提交；owned 工作 drain 之后才起 abort invocation。因为驱动是串行的，
    /// 「signal + join」等价于「run 循环因 mark 停下」。
    pub async fn abort_task(self: &Arc<Self>, id: Id) -> Result<AbortOutcome, SchedulerError> {
        let Some(record) = self.host.load(id).await? else {
            return Err(SchedulerError::Message(format!("task {id} does not exist")));
        };
        if matches!(status(&record), Ok(TaskStatus::Terminal)) {
            return Ok(AbortOutcome::Terminal);
        }
        // 直接结算（spec §5.4）：没有活的 invocation、没有活的普通自有工作、当前快照接不下
        // 这条任务 —— 这次 marking commit 就写终态 `orphaned`，abort handler 一次都不跑。
        if status(&record)? != TaskStatus::Running && !self.has_owned_live(id).await? {
            if let Some((reason, _message)) = self.blocked_derived(&record) {
                self.host.commit_orphaned(id, reason).await?;
                return Ok(AbortOutcome::Terminal);
            }
        }
        // 1. commit abortRequested（请求替换 restart 标记）。
        if !record.abort_requested || record.abort_reason.is_some() {
            self.host.set_abort(id, None).await?;
        }
        // 2–4. 驱动：run 循环见到 mark 停下、owned 排干、abort invocation 提交终态。
        loop {
            if let Some(record) = self.host.load(id).await? {
                if matches!(status(&record), Ok(TaskStatus::Terminal)) {
                    return Ok(AbortOutcome::Terminal);
                }
            }
            let progressed = self.run_once().await?;
            if let Some(record) = self.host.load(id).await? {
                if matches!(status(&record), Ok(TaskStatus::Terminal)) {
                    return Ok(AbortOutcome::Terminal);
                }
            }
            if !progressed {
                return Ok(AbortOutcome::Marked);
            }
        }
    }

    /// `Conversation.abort()`：标记从这条会话普通遍历到的活非后台任务；`background: true` 时跨过
    /// 后台边界并等它标到的全部任务终态。
    ///
    /// §5.4：`Conversation.abort()` **撤回排队输入**（`onAbort: "keep"` 的留着、排队 write 留着），
    /// `background: true` 时撤遍历到达的**每个**会话的排队输入。级联（reconcile 派生的 mark）同理：
    /// 级联到达的每个会话撤排队输入，但取消任务**自己**的会话不撤（级联从它之下开始）。
    pub async fn abort_conversation(
        self: &Arc<Self>,
        conversation: Id,
        background: bool,
    ) -> Result<(), SchedulerError> {
        let reached = self.scope_live(conversation, background).await?;
        // 撤回排队输入：先于打 mark（上游顺序：withdraw 与 mark 同属这次 abort 的清理面）。
        let mut targets = vec![conversation];
        if background {
            let guard = self.session.storage.lock().await;
            let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
            let index = OwnershipIndex::load(storage).map_err(SchedulerError::from)?;
            targets.extend(index.scope_conversations(conversation, true));
        }
        for target in targets {
            self.withdraw_queued_inputs(target).await?;
        }
        for id in &reached {
            if let Some(record) = self.host.load(*id).await? {
                if matches!(status(&record), Ok(TaskStatus::Terminal)) {
                    continue;
                }
                if !record.abort_requested || record.abort_reason.is_some() {
                    self.host.set_abort(*id, None).await?;
                }
            }
        }
        if background {
            for id in &reached {
                let _ = self.wait_for_task(*id).await;
            }
        }
        self.wait_for_idle(Some(conversation)).await
    }

    /// `close()`：停所有 invocation，把还记着 `running` 的任务写回 `pending`，**不写 outcome**
    /// （spec §5.4）。重开续跑。
    pub async fn close(&self) -> Result<(), SchedulerError> {
        {
            let mut state = self.state.lock().expect("state poisoned");
            if state.closing {
                return Ok(());
            }
            state.closing = true;
        }
        self.host.close().await?;
        Ok(())
    }

    // ── inspect / wake ────────────────────────────────────────────────────

    /// 每个活任务的派生状态。不跑任务代码。
    pub async fn inspect(&self) -> Result<Vec<TaskInspection>, SchedulerError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        let mut out = Vec::new();
        for record in index.live() {
            let st = status(record)?;
            let derived = self.blocked_derived(record);
            let blocked = derived.as_ref().map(|(reason, _)| *reason);
            let blocked_error = derived.map(|(_, message)| message);
            let phase = record
                .state
                .get("checkpoint")
                .and_then(|checkpoint| checkpoint.get("phase"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let waiting_on = record
                .state
                .get("on")
                .and_then(Value::as_array)
                .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            out.push(TaskInspection {
                id: record.id,
                conversation_id: record.conversation_id,
                kind: record.kind.clone(),
                version: record.version,
                status: st,
                background: record.background,
                abort_requested: record.abort_requested,
                abort_reason: record.abort_reason,
                blocked,
                blocked_error,
                phase,
                waiting_on,
            });
        }
        Ok(out)
    }

    /// 这条任务若因定义缺失 / 太旧 / 迁移失败而不能跑，返回原因（`running` / `completing` /
    /// 请求 abort 的任务永不 blocked）。
    fn blocked_reason(&self, record: &TaskRecord) -> Option<BlockedReason> {
        self.blocked_derived(record).map(|(reason, _)| reason)
    }

    /// **派生**的 blocked：原因来自当前 Registry 快照 + 记录，**不是**持久化状态
    /// （spec §5.4「The blocked reason is derived runtime state, not a persisted task status」）。
    ///
    /// 三个来源，和上游那张解析表一一对应：
    ///
    /// - 这个 kind 没有定义 → `missing_task`；
    /// - 已记下的失败迁移（同一份定义身份）→ `migration_failed`，**不再跑** `migrate`；
    /// - 定义比记录旧 → `task_too_old`；定义更新且有 `migrate` 只是「还没试」，不算 blocked。
    fn blocked_derived(&self, record: &TaskRecord) -> Option<(BlockedReason, String)> {
        match status(record) {
            Ok(TaskStatus::Running) | Ok(TaskStatus::Completing) | Ok(TaskStatus::Terminal) => {
                return None
            }
            _ => {}
        }
        if record.abort_requested && record.abort_reason.is_none() {
            return None;
        }
        let Some(spec) = self.registry.resolve(&record.kind) else {
            return Some((
                BlockedReason::MissingTask,
                format!(
                    "task {} has no registered definition for kind {}",
                    record.id, record.kind
                ),
            ));
        };
        if let Some(identity) = self.identity_of(&record.kind) {
            if let Some((failed, message)) = self
                .failed_migrations
                .lock()
                .expect("failed migrations poisoned")
                .get(&record.kind)
            {
                if *failed == identity {
                    return Some((BlockedReason::MigrationFailed, message.clone()));
                }
            }
        }
        match version::reservable(record, &spec.projection(), spec.migrator.is_some()) {
            Ok(()) => None,
            Err(reason) => Some((reason, blocked_message(record, &spec, reason))),
        }
    }

    /// 当前 Registry 给这个 kind 的定义身份；实现不提供代次时退回 `(kind, version, 0)`。
    fn identity_of(&self, kind: &str) -> Option<DefinitionIdentity> {
        self.registry
            .identity(kind)
            .or_else(|| self.registry.resolve(kind).map(|spec| DefinitionIdentity::of_spec(&spec)))
    }

    /// 记下一次失败的迁移（同一身份只记一次，也就只报一次）。
    ///
    /// 返回 `true` = 这是**这条身份上的第一次**（报告该发）。
    fn note_migration_failure(&self, record: &TaskRecord, message: &str) -> bool {
        let Some(identity) = self.identity_of(&record.kind) else {
            return false;
        };
        let mut failed = self
            .failed_migrations
            .lock()
            .expect("failed migrations poisoned");
        if let Some((previous, _)) = failed.get(&record.kind) {
            if *previous == identity {
                return false;
            }
        }
        failed.insert(record.kind.clone(), (identity, message.to_string()));
        true
    }

    /// 报一条任务报告（`migration_failed` / `task_outdated`）。归属 = 装出这个定义的扩展。
    fn report_task(&self, record: &TaskRecord, kind: TaskReportKind, error: String) {
        let report = TaskReport {
            kind,
            task: ReportTask::of(record),
            extension: self.registry.extension_of(&record.kind),
            error,
        };
        self.reports.report(report);
    }

    /// **任务图投影**（spec §9.4）：每个活任务一个节点，`blocked` 按当前 Registry 重算。
    ///
    /// 这是 Desk 唯一该消费的任务结构（不在客户端另推一份 Registry）。读的是已提交记录 +
    /// 会话 owner 边，不跑任务代码、不写库。
    pub async fn task_graph(&self) -> Result<crate::tasks::graph::TaskGraph, SchedulerError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        let owned = owned_conversations(storage)?;
        crate::tasks::graph::TaskGraph::project(index.live(), |id| {
            owned.get(&id).cloned().unwrap_or_default()
        }, |record| self.blocked_reason(record))
        .map_err(SchedulerError::Message)
    }

    /// 宿主何时还要进程：有能跑 / 在跑的任务就算 active；`pending` 但被定义挡住的**不算**
    /// （B1 的 `wake_of` 一律算 active，这一层收窄它）。
    pub async fn wake(&self) -> Result<sleep::Wake, SchedulerError> {
        let gate_wake = self
            .state
            .lock()
            .expect("state poisoned")
            .gate_wake_pending;
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        let now = self.now_ms().max(0) as u64;
        let mut active = false;
        let mut at: Option<u64> = None;
        for record in index.live() {
            match status(record) {
                Ok(TaskStatus::Running) => active = true,
                Ok(TaskStatus::Pending) => {
                    if self.blocked_reason(record).is_none() {
                        active = true;
                    }
                }
                Ok(TaskStatus::Sleeping) => {
                    // signal-ready（列出的 key 上有未消费的值）也是「现在能跑」，不看 until。
                    if signals::ready_signal(record).is_some() {
                        active = true;
                        continue;
                    }
                    // 注册表发布 / open 首轮：parked gate 要被唤醒重审。
                    if gate_wake && is_gated_call(record) {
                        active = true;
                        continue;
                    }
                    match sleep_deadline(record) {
                        Some(until) if until <= now => active = true,
                        Some(until) => at = Some(at.map_or(until, |earliest| earliest.min(until))),
                        None => {}
                    }
                }
                Ok(TaskStatus::Waiting) | Ok(TaskStatus::Completing) => {}
                _ => {}
            }
        }
        Ok(sleep::Wake { active, at })
    }

    // ── 内部：候选 / 对账 ────────────────────────────────────────────────

    /// 这一轮可以预留的任务（id + run/abort 模式）。
    async fn candidates(&self) -> Result<Vec<(Id, InvocationMode)>, SchedulerError> {
        let gate_wake = {
            let mut state = self.state.lock().expect("state poisoned");
            let pending = state.gate_wake_pending;
            state.gate_wake_pending = false;
            pending
        };
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        let now = self.now_ms().max(0) as u64;
        let mut out = Vec::new();
        for record in index.live() {
            let st = match status(record) {
                Ok(status) => status,
                Err(_) => continue,
            };
            if st == TaskStatus::Terminal || st == TaskStatus::Completing {
                continue;
            }
            if record.abort_requested {
                // abort 自底向上：owned 工作还活着时不跑 abort handler。
                if index.has_owned_live(record.id) {
                    continue;
                }
                out.push((record.id, InvocationMode::Abort));
                continue;
            }
            match st {
                TaskStatus::Waiting => {
                    if !wait_ready(record, &index) {
                        continue;
                    }
                }
                TaskStatus::Sleeping => {
                    let due = sleep_deadline(record)
                        .map(|until| until <= now)
                        .unwrap_or(false);
                    // 到点，或某个 listed key 上已有未消费的值（signal-ready）都能跑。
                    // 另：open 首轮 / 注册表发布后，parked 的 gate 调用即使未到点也唤醒重审。
                    let gate_wake_now = gate_wake && is_gated_call(record);
                    if !due && signals::ready_signal(record).is_none() && !gate_wake_now {
                        continue;
                    }
                }
                TaskStatus::Pending | TaskStatus::Running => {}
                _ => continue,
            }
            // 头顶有取消 owner：不跑 run phase，等 reconcile 打 mark。
            if !record.background && index.cancelling_owner(record.id).is_some() {
                continue;
            }
            out.push((record.id, InvocationMode::Run));
        }
        Ok(out)
    }

    /// 派生并落取消标记（级联 + abandonOnRestart + failFast），再 finalize 到点可收的
    /// `completing` 任务。一次 pass 里每条只写一次；已经对了的不重复写（避免空转）。
    async fn reconcile(&self) -> Result<bool, SchedulerError> {
        let first = {
            let mut state = self.state.lock().expect("state poisoned");
            let first = state.first_pass_pending;
            state.first_pass_pending = false;
            first
        };

        let plan: ReconcilePlan = {
            let guard = self.session.storage.lock().await;
            let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
            let index = OwnershipIndex::load(storage)?;

            let mut abandon = Vec::new();
            if first {
                for record in index.live() {
                    if record.abandon_on_restart == Some(true)
                        && !record.abort_requested
                        && !keeps_abandoned(&index, record)
                    {
                        abandon.push(record.id);
                    }
                }
            }

            let intents: Vec<Id> = index.live().iter().filter(|r| has_intent(r)).map(|r| r.id).collect();
            let mut cascade: Vec<Mark> = Vec::new();
            for owner in intents {
                let Some(owner_record) = index.get(owner) else {
                    continue;
                };
                let reason = if owner_record.abort_reason == Some(AbortReason::Restart)
                    && !failed_outcome(owner_record)
                {
                    Some(AbortReason::Restart)
                } else {
                    None
                };
                for target in index.mark_cascade(owner) {
                    if let Some(record) = index.get(target) {
                        if mark_needed(record, reason) {
                            cascade.push((target, reason));
                        }
                    }
                }
            }

            let mut failfast: Vec<Mark> = Vec::new();
            for record in index.live() {
                if !matches!(status(record), Ok(TaskStatus::Waiting)) {
                    continue;
                }
                if record.state.get("policy").and_then(Value::as_str) != Some("failFast") {
                    continue;
                }
                let on = ids_of(record);
                let failed = on.iter().any(|member| {
                    index
                        .get(*member)
                        .map(failed_outcome)
                        .unwrap_or(false)
                });
                if !failed {
                    continue;
                }
                for member in &on {
                    if let Some(record) = index.get(*member) {
                        if matches!(status(record), Ok(s) if !s.is_terminal())
                            && mark_needed(record, None)
                        {
                            failfast.push((*member, None));
                        }
                    }
                }
            }

            let mut finalize = Vec::new();
            for record in index.live() {
                if matches!(status(record), Ok(TaskStatus::Completing))
                    && !index.has_owned_live(record.id)
                {
                    finalize.push(record.id);
                }
            }

            ReconcilePlan {
                abandon,
                cascade,
                failfast,
                finalize,
            }
        };

        let mut wrote = false;
        // 级联是否非空要在消费 `plan.cascade` 之前记（后面还要借它判「要不要扫级联会话」）。
        let cascade_empty = plan.cascade.is_empty();
        for id in plan.abandon {
            self.host.set_abort(id, Some(AbortReason::Restart)).await?;
            wrote = true;
        }
        for (id, reason) in plan.cascade {
            self.host.set_abort(id, reason).await?;
            wrote = true;
        }
        // §5.4 级联的会话面：级联到达的每个会话都像 `Conversation.abort()` 一样撤排队输入
        // （`onAbort: "keep"` 留着、排队 write 留着）；取消任务**自己**的会话不撤 —— 级联从
        // 它之下开始。只在实际打了 mark 的 owner 上做（没写就不扫，避免每轮空扫）。
        if !cascade_empty {
            // 先收清单再放锁：`withdraw_queued_inputs` 要抢同一把 storage 锁，持着锁调它
            // 是死锁（tokio Mutex 不可重入）。
            let targets: Vec<Id> = {
                let guard = self.session.storage.lock().await;
                let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
                let index = OwnershipIndex::load(storage).map_err(SchedulerError::from)?;
                let mut targets = Vec::new();
                for record in index.live() {
                    if has_intent(record) {
                        targets.extend(index.cascade_conversations(record.id));
                    }
                }
                targets.sort_unstable();
                targets.dedup();
                targets
            };
            for conversation in targets {
                self.withdraw_queued_inputs(conversation).await?;
            }
        }
        for (id, reason) in plan.failfast {
            self.host.set_abort(id, reason).await?;
            wrote = true;
        }
        for id in plan.finalize {
            if self.host.finalize_completing(id).await.is_ok() {
                wrote = true;
            }
        }
        Ok(wrote)
    }

    /// 撤这条会话**排队的用户输入**（§5.4 / §6）：`keep_kept` 为真时保留 `onAbort: "keep"`
    /// 的项，其余置 `unanswered`/`aborted` 并移出 inbox；排队 write 一律留着等之后的边界。
    async fn withdraw_queued_inputs(&self, conversation: Id) -> Result<(), SchedulerError> {
        crate::harness::submissions::withdraw_queued_inputs(
            &self.session,
            conversation,
            "aborted",
            true,
            self.now_ms() as u64,
        )
        .await
        .map_err(|error| SchedulerError::Message(error.to_string()))?;
        Ok(())
    }

    async fn idle(&self, conversation: Option<Id>) -> Result<bool, SchedulerError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        Ok(index.is_idle(conversation))
    }

    async fn scope_live(
        &self,
        conversation: Id,
        background: bool,
    ) -> Result<Vec<Id>, SchedulerError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        Ok(index.scope_live(conversation, background))
    }

    // ── 内部：跑一条 invocation ──────────────────────────────────────────

    async fn run_task(
        self: &Arc<Self>,
        id: Id,
        mode: InvocationMode,
    ) -> Result<bool, SchedulerError> {
        let Some(record) = self.host.load(id).await? else {
            return Ok(false);
        };
        if matches!(status(&record), Ok(TaskStatus::Terminal)) {
            return Ok(false);
        }
        // 派生的 blocked（定义缺失 / 太旧 / 已失败的迁移）：**记录一个字都不写**、不预留，
        // 也不在这条身份上重跑 `migrate`（spec §5.4）。
        if let Some((reason, _message)) = self.blocked_derived(&record) {
            return self.blocked_outcome(id, mode, reason).await;
        }
        let Some(spec) = self.registry.resolve(&record.kind) else {
            // `blocked_derived` 已经盖住缺失；走到这里说明两次读之间定义被撤了 —— 当缺失处理。
            return self
                .blocked_outcome(id, mode, BlockedReason::MissingTask)
                .await;
        };
        let identity = self.identity_of(&record.kind);

        let projection = spec.projection();
        let reserve = self
            .host
            .reserve(
                id,
                Some(&projection),
                spec.migrator.as_deref().map(|m| m as &dyn version::TaskMigrator),
            )
            .await?;
        let record = match reserve {
            ReserveOutcome::Running(record) => record,
            ReserveOutcome::Settled(_) => return Ok(true),
            ReserveOutcome::Blocked {
                record,
                reason,
                message,
            } => {
                if reason == BlockedReason::MigrationFailed
                    && self.note_migration_failure(&record, &message)
                {
                    // 一次失败迁移只报一次；下一条定义身份才重试、才再报（spec §5.4 / §10.1）。
                    self.report_task(
                        &record,
                        TaskReportKind::MigrationFailed,
                        message.clone(),
                    );
                }
                return self.blocked_outcome(id, mode, reason).await;
            }
        };

        let signal = Arc::new(InvocationSignal::new());
        let runtime = TaskRuntime::new(
            self.clone(),
            id,
            record.conversation_id,
            mode,
            signal.clone(),
        );
        let result = match mode {
            InvocationMode::Run => {
                self.run_loop(id, &spec, identity, &runtime, &signal).await
            }
            InvocationMode::Abort => self.run_abort(id, &spec, &runtime).await,
        };
        signal.end();
        result?;
        Ok(true)
    }

    /// run invocation：phase 边界 step（rules 1–6）与 handler 交替，直到停下。
    async fn run_loop(
        &self,
        id: Id,
        spec: &Arc<TaskSpec>,
        identity: Option<DefinitionIdentity>,
        runtime: &TaskRuntime,
        signal: &Arc<InvocationSignal>,
    ) -> Result<(), SchedulerError> {
        let mut prev: Option<(Value, Option<String>)> = None;
        // 这次 invocation 里已经报过 `task_outdated` 的定义身份（每个解析到的定义一次）。
        let mut outdated: BTreeSet<Option<DefinitionIdentity>> = BTreeSet::new();
        loop {
            if signal.ended() {
                return Ok(());
            }
            let Some(record) = self.host.load(id).await? else {
                return Ok(());
            };
            let st = status(&record)?;
            // 规则 1：终态 / completing / waiting / sleeping → 停。
            if matches!(
                st,
                TaskStatus::Terminal | TaskStatus::Completing | TaskStatus::Waiting | TaskStatus::Sleeping
            ) {
                return Ok(());
            }
            // 规则 2：closing → 停。
            if self.is_closing() {
                return Ok(());
            }
            // 规则 3：run 模式带 abort mark / 头顶有取消 owner → 停。
            if record.abort_requested {
                return Ok(());
            }
            if !record.background && self.cancelling_owner_of(id).await? {
                return Ok(());
            }
            if let Some((checkpoint_before, failure)) = &prev {
                // 规则 4：未捕获错误 → fault。
                if let Some(message) = failure {
                    self.fault(id, message.clone()).await?;
                    return Ok(());
                }
                // 规则 6：checkpoint 没变 → fault（no durable progress）。
                let now_checkpoint = machine_checkpoint(&record);
                if now_checkpoint == *checkpoint_before {
                    let phase = checkpoint_before
                        .get("phase")
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    self.fault(
                        id,
                        format!(
                            "Task {} phase {} returned without durable progress",
                            record.kind, phase
                        ),
                    )
                    .await?;
                    return Ok(());
                }
                // 规则 5：progress。刷新 registry 快照（spec §5.4 的交接 / `task_outdated`）：
                // 换到能接这条记录的新定义就把任务写回 pending、结束这次 invocation，下一次预留
                // 按新定义重新开始；新定义接不下就继续用旧定义跑，每个解析到的定义只报一次。
                if let Some(start) = &identity {
                    let current = self.identity_of(&record.kind);
                    if current.as_ref() != Some(start) {
                        match self.registry.resolve(&record.kind) {
                            Some(next_spec)
                                if version::reservable(
                                    &record,
                                    &next_spec.projection(),
                                    next_spec.migrator.is_some(),
                                )
                                .is_ok() =>
                            {
                                self.host.hand_over(id).await?;
                                return Ok(());
                            }
                            next => {
                                if outdated.insert(current.clone()) {
                                    let reason = match next {
                                        None => BlockedReason::MissingTask,
                                        Some(next_spec) => version::reservable(
                                            &record,
                                            &next_spec.projection(),
                                            next_spec.migrator.is_some(),
                                        )
                                        .err()
                                        .unwrap_or(BlockedReason::MissingTask),
                                    };
                                    self.report_task(
                                        &record,
                                        TaskReportKind::TaskOutdated { reason },
                                        format!(
                                            "task {id} keeps its old definition for kind {}: {}",
                                            record.kind,
                                            reason.as_str()
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
                let _ = checkpoint_before;
            }

            let checkpoint_before = machine_checkpoint(&record);
            let phase = checkpoint_before
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let Some(handler) = spec.phase(&phase) else {
                self.fault(
                    id,
                    format!("Task {} has no phase handler for {phase}", record.kind),
                )
                .await?;
                return Ok(());
            };
            let result = handler.handle(&record, runtime).await;
            prev = Some((checkpoint_before, result.err()));
        }
    }

    async fn run_abort(
        &self,
        id: Id,
        spec: &Arc<TaskSpec>,
        runtime: &TaskRuntime,
    ) -> Result<(), SchedulerError> {
        let Some(record) = self.host.load(id).await? else {
            return Ok(());
        };
        if matches!(status(&record), Ok(TaskStatus::Terminal)) {
            return Ok(());
        }
        let result = spec.abort.abort(&record, runtime).await;
        let record = self.host.load(id).await?;
        if let Some(record) = &record {
            if matches!(status(record), Ok(TaskStatus::Terminal) | Ok(TaskStatus::Completing)) {
                return Ok(());
            }
        }
        match result {
            Err(message) => self.fault(id, message).await?,
            Ok(()) => {
                self.fault(
                    id,
                    format!("Abort handler of task {id} returned without a terminal outcome"),
                )
                .await?
            }
        }
        Ok(())
    }

    async fn cancelling_owner_of(&self, id: Id) -> Result<bool, SchedulerError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        Ok(index.cancelling_owner(id).is_some())
    }

    async fn fault(&self, id: Id, message: String) -> Result<(), SchedulerError> {
        let outcome = json!({ "status": "faulted", "error": { "message": message } });
        self.host.commit_outcome(id, outcome).await?;
        Ok(())
    }

    /// 定义接不下这条任务的 abort 结局：**不是** `aborted`（那要求任务自己的 abort handler 真跑
    /// 过、决定了结局），而是 `orphaned` + 原因 —— 外部副作用可能没清（spec §5.4）。
    ///
    /// 永不进 `completing` hold：调度器只在自有工作排干后才预留 abort invocation。
    async fn orphan(&self, id: Id, reason: BlockedReason) -> Result<(), SchedulerError> {
        self.host.commit_orphaned(id, reason).await?;
        Ok(())
    }

    /// 一个可跑 mode 的「定义接不下」结局：abort invocation（且不是 `restart` 标记）→ `orphaned`；
    /// 其余保持 blocked（记录不变、仍阻塞 idle）。
    async fn blocked_outcome(
        &self,
        id: Id,
        mode: InvocationMode,
        reason: BlockedReason,
    ) -> Result<bool, SchedulerError> {
        if mode != InvocationMode::Abort {
            return Ok(false);
        }
        let Some(record) = self.host.load(id).await? else {
            return Ok(false);
        };
        if record.abort_reason == Some(AbortReason::Restart) {
            // `restart` 标记的任务等它的定义回来跑 abort handler（spec §5.4）；不是请求。
            return Ok(false);
        }
        self.orphan(id, reason).await?;
        Ok(true)
    }

    async fn has_owned_live(&self, id: Id) -> Result<bool, SchedulerError> {
        let guard = self.session.storage.lock().await;
        let storage = guard.as_ref().ok_or(SchedulerError::Closed)?;
        let index = OwnershipIndex::load(storage)?;
        Ok(index.has_owned_live(id))
    }

    // ── runtime 支撑（TaskRuntime 调用） ─────────────────────────────────

    /// 任务运行时的准入投影（#158）：与任务自己的提交同一把锁 / 同一批写。
    pub(crate) async fn runtime_admit(
        &self,
        id: Id,
        mode: InvocationMode,
        draft: &crate::types::SubmissionDraft,
        extra: Vec<StorageWrite>,
    ) -> Result<(crate::harness::submissions::AdmissionOutcome, TaskRecord), crate::harness::submissions::RuntimeAdmissionError> {
        self.host
            .runtime_admit(id, draft, extra, mode == InvocationMode::Run)
            .await
    }

    pub(crate) async fn runtime_commit(
        &self,
        id: Id,
        mode: InvocationMode,
        next: Option<NextState>,
        extra: Vec<StorageWrite>,
    ) -> Result<TaskRecord, CommitError> {
        self.host
            .runtime_commit(id, next, extra, mode == InvocationMode::Run)
            .await
    }

    pub(crate) async fn runtime_get_task(&self, id: Id) -> Result<Option<TaskRecord>, CommitError> {
        self.host.load(id).await.map_err(commit_from_host)
    }

    /// 铸一个新 id（D1 #150）：边界在**一次提交**里同时写 entry / submission / 后继任务，
    /// 需要先拿到 id 再拼那批写。`Storage::mint_id` 只推进内存里的分配器，随下一批提交落库；
    /// 期间别的写者铸的 id 只会更大，不会撞。
    pub(crate) async fn runtime_mint_id(&self) -> Result<Id, CommitError> {
        let mut guard = self.session.storage.lock().await;
        let storage = guard.as_mut().ok_or_else(|| {
            CommitError::Task(TaskError::Shape("session is closed".to_string()))
        })?;
        storage
            .mint_id()
            .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))
    }

    /// 一次工具终态结果的提交（B3 #140 + C3 #146）。run 模式下带 abort mark 的任务拒绝（与 run
    /// 的其它 gated 提交一致：mark 出现后同一次 run 不得再写结果）。返回 `ToolFinish`。
    pub(crate) async fn runtime_finish_tool(
        &self,
        id: Id,
        mode: InvocationMode,
        plan: crate::session::tasks::ToolFinishPlan,
    ) -> Result<crate::session::tasks::ToolFinish, CommitError> {
        if mode == InvocationMode::Run {
            let record = self.host.load(id).await.map_err(commit_from_host)?;
            if record.map(|record| record.abort_requested).unwrap_or(false) {
                return Err(CommitError::AbortMarked);
            }
        }
        self.host.finish_tool(id, plan).await.map_err(commit_from_host)
    }

    pub(crate) async fn runtime_document(
        &self,
        id: Id,
    ) -> Result<Option<crate::StoredDocument>, CommitError> {
        self.session
            .snapshot(id)
            .await
            .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))
    }

    /// 按 `{kind, scope: conversation}` 查当前在世文档，再取它的完整快照。
    pub(crate) async fn runtime_find_document(
        &self,
        conversation: Id,
        kind: &str,
    ) -> Result<Option<crate::StoredDocument>, CommitError> {
        let id = {
            let guard = self.session.storage.lock().await;
            let storage = guard
                .as_ref()
                .ok_or_else(|| CommitError::Task(TaskError::Shape("session is closed".to_string())))?;
            let address = serde_json::json!({
                "kind": kind,
                "scope": { "kind": "conversation", "conversationId": conversation },
            });
            storage
                .find_document(&address, crate::storage::documents::DocumentPoint::Current)
                .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?
                .and_then(|record| record.get("id").and_then(Value::as_i64))
        };
        match id {
            Some(id) => self.runtime_document(id).await,
            None => Ok(None),
        }
    }

    /// 按 `(kind, key)` 读 `task_id` 作用域里在世的文档（B4 #141 的 `NestedCallDoc`）。
    pub(crate) async fn runtime_find_task_document(
        &self,
        task_id: Id,
        kind: &str,
        key: &str,
    ) -> Result<Option<crate::StoredDocument>, CommitError> {
        let id = {
            let guard = self.session.storage.lock().await;
            let storage = guard
                .as_ref()
                .ok_or_else(|| CommitError::Task(TaskError::Shape("session is closed".to_string())))?;
            let address = serde_json::json!({
                "kind": kind,
                "scope": { "kind": "task", "taskId": task_id },
                "key": key,
            });
            storage
                .find_document(&address, crate::storage::documents::DocumentPoint::Current)
                .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?
                .and_then(|record| record.get("id").and_then(Value::as_i64))
        };
        match id {
            Some(id) => self.runtime_document(id).await,
            None => Ok(None),
        }
    }

    /// 读一条 submission 记录（`storage.submission` 的 runtime 包装）。
    pub(crate) async fn runtime_submission(&self, id: Id) -> Result<Option<Value>, CommitError> {
        let guard = self.session.storage.lock().await;
        let storage = guard
            .as_ref()
            .ok_or_else(|| CommitError::Task(TaskError::Shape("session is closed".to_string())))?;
        storage
            .submission(id)
            .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))
    }

    /// 把一批花费记进会话的 `pi.usage`：在同一把存储锁里找到（或铸出）文档、累加、产出写。
    ///
    /// 单会话单写者前提下，读到的快照到提交之间没有第二个 usage 写者（与本库 `pi.live` 同一前提）。
    pub(crate) async fn runtime_usage_writes(
        &self,
        conversation: Id,
        contributions: &[crate::UsageContribution],
    ) -> Result<Vec<StorageWrite>, CommitError> {
        let mut guard = self.session.storage.lock().await;
        let storage = guard
            .as_mut()
            .ok_or_else(|| CommitError::Task(TaskError::Shape("session is closed".to_string())))?;
        crate::usage_ledger::storage_usage_writes(storage, conversation, contributions)
            .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))
    }

    pub(crate) async fn runtime_entries(
        &self,
        conversation_id: Id,
        limit: usize,
    ) -> Result<Vec<Value>, CommitError> {
        let entries = crate::session::transcript::entries_in(&self.session, conversation_id, limit)
            .await
            .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            out.push(
                serde_json::to_value(entry)
                    .map_err(|error| CommitError::Task(TaskError::Shape(error.to_string())))?,
            );
        }
        Ok(out)
    }

    pub(crate) async fn runtime_commit_with(
        &self,
        id: Id,
        mode: InvocationMode,
        next: Option<NextState>,
        entries: Vec<crate::tasks::runtime::EntryDraft>,
        extra: Vec<StorageWrite>,
    ) -> Result<crate::tasks::runtime::Committed, CommitError> {
        self.host
            .runtime_commit_with(id, next, entries, extra, mode == InvocationMode::Run)
            .await
    }

    /// 同 [`runtime_commit_with`](Self::runtime_commit_with)，但下一状态 / 额外写在那批 entry 的 id
    /// 铸好之后才算（C4 #147）。
    pub(crate) async fn runtime_commit_then<F, G>(
        &self,
        id: Id,
        mode: InvocationMode,
        entries: Vec<crate::tasks::runtime::EntryDraft>,
        extra: Vec<StorageWrite>,
        next_of: F,
        extra_of: G,
    ) -> Result<crate::tasks::runtime::Committed, CommitError>
    where
        F: FnOnce(&crate::session::tasks::MintedIds) -> Option<NextState>,
        G: FnOnce(&crate::session::tasks::MintedIds) -> Result<Vec<StorageWrite>, String>,
    {
        self.host
            .runtime_commit_then(
                id,
                entries,
                extra,
                mode == InvocationMode::Run,
                next_of,
                extra_of,
            )
            .await
    }

    /// 同 [`runtime_commit_then`](Self::runtime_commit_then)，但这一批里还建若干子任务
    /// （C4 #147 的 `hookTask`）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn runtime_spawn_then<F, G>(
        &self,
        id: Id,
        mode: InvocationMode,
        children: Vec<crate::session::tasks::NewTask>,
        entries: Vec<crate::tasks::runtime::EntryDraft>,
        extra: Vec<StorageWrite>,
        next_of: F,
        extra_of: G,
    ) -> Result<(crate::tasks::runtime::Committed, crate::session::tasks::MintedIds), CommitError>
    where
        F: FnOnce(&crate::session::tasks::MintedIds) -> Option<NextState>,
        G: FnOnce(&crate::session::tasks::MintedIds) -> Result<Vec<StorageWrite>, String>,
    {
        self.host
            .runtime_spawn_then(
                id,
                children,
                entries,
                extra,
                mode == InvocationMode::Run,
                next_of,
                extra_of,
            )
            .await
    }

    /// 建一条子任务（压缩归生成所有时用）。
    pub(crate) async fn runtime_create_task(
        &self,
        new: crate::session::tasks::NewTask,
    ) -> Result<crate::types::TaskRecord, CommitError> {
        self.host.create(new).await.map_err(commit_from_host)
    }

    /// 提交任意一批写（不绑到当前任务状态）。压缩状态落 `pi.live` 用它。
    pub(crate) async fn runtime_commit_writes(
        &self,
        writes: Vec<StorageWrite>,
    ) -> Result<(), CommitError> {
        match self
            .session
            .commit(writes, crate::session::CommitOptions::default())
            .await
        {
            Ok(_) => Ok(()),
            // 关会话是真 `Closed`；被拒的提交（形状 / 地址冲突）带上原错误 —— 否则排查时只看到
            // 一句误导的「session is closed」。
            Err(crate::session::SessionError::Closed) => Err(CommitError::Closed),
            Err(error) => Err(CommitError::Task(crate::tasks::state::TaskError::Shape(
                error.to_string(),
            ))),
        }
    }

    pub(crate) async fn runtime_outcomes(&self, ids: &[Id]) -> Result<Vec<Value>, CommitError> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let record = self.host.load(*id).await.map_err(commit_from_host)?;
            let Some(record) = record else {
                return Err(CommitError::Task(TaskError::MissingTask(*id)));
            };
            if !matches!(status(&record), Ok(TaskStatus::Terminal)) {
                return Err(CommitError::Task(TaskError::Shape(format!(
                    "task {id} is not terminal; outcomes() requires terminal tasks"
                ))));
            }
            out.push(outcome(&record).cloned().unwrap_or(Value::Null));
        }
        Ok(out)
    }

    pub(crate) async fn runtime_memo(
        &self,
        id: Id,
        _mode: InvocationMode,
        name: &str,
        candidate: Value,
    ) -> Result<Value, CommitError> {
        self.host.memo(id, name, candidate).await.map_err(commit_from_host)
    }

    /// `readSignal()`：`beforeTool` 醒来后用它的 key 读值 / 过期 / 还没有（spec §5.7）。
    pub(crate) async fn runtime_read_signal(
        &self,
        id: Id,
        token: &crate::tasks::signals::SignalToken,
        key: &str,
    ) -> Result<Option<crate::tasks::signals::SignalState>, CommitError> {
        self.host
            .read_signal(id, token, key)
            .await
            .map_err(commit_from_host)
    }
}

// ── 纯函数 ───────────────────────────────────────────────────────────────

/// blocked 的那句人话（给人看的 `inspect` 文本；与 `version::resolve` 的口径一致）。
fn blocked_message(record: &TaskRecord, spec: &TaskSpec, reason: BlockedReason) -> String {
    match reason {
        BlockedReason::MissingTask => format!(
            "task {} has no registered definition for kind {}",
            record.id, record.kind
        ),
        BlockedReason::TaskTooOld => format!(
            "task {} is stored at {} version {}; the registered definition is version {}",
            record.id, record.kind, record.version, spec.version
        ),
        BlockedReason::MigrationFailed => version::missing_migration_message(
            record,
            &spec.projection(),
            record.version,
        ),
    }
}

/// 每条任务拥有的会话（`ConversationRecord.owner` 的反向边），按任务 id 分组。
fn owned_conversations(storage: &crate::Storage) -> Result<BTreeMap<Id, Vec<Id>>, SchedulerError> {
    use crate::storage::commit::ConversationQuery;
    let mut owned: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    let mut cursor = None;
    loop {
        let query = ConversationQuery::default();
        let page = match storage
            .scan_conversations(&query, 256, cursor.as_ref())
            .map_err(|error| SchedulerError::Message(error.to_string()))?
        {
            Ok(page) => page,
            Err(refusal) => {
                return Err(SchedulerError::Message(format!(
                    "scan conversations: {refusal}"
                )))
            }
        };
        for value in &page.items {
            let Some(id) = value.get("id").and_then(Value::as_i64) else {
                continue;
            };
            if let Some(owner) = value.get("owner").and_then(Value::as_i64) {
                owned.entry(owner).or_default().push(id);
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    for ids in owned.values_mut() {
        ids.sort_unstable();
    }
    Ok(owned)
}

fn machine_checkpoint(record: &TaskRecord) -> Value {
    record
        .state
        .get("checkpoint")
        .cloned()
        .unwrap_or(Value::Null)
}

fn commit_from_host(error: TaskHostError) -> CommitError {
    match error {
        TaskHostError::Task(error) => CommitError::Task(error),
        // 会话真关了才是 `Closed`；其它命令错误（形状 / 地址冲突 / 版本闸）带上原消息 —— 否则
        // 排查时只看到一句误导的「session is closed」。
        TaskHostError::Command(crate::session::commands::CommandError::Session(
            crate::session::SessionError::Closed,
        )) => CommitError::Closed,
        TaskHostError::Command(error) => CommitError::Task(TaskError::Shape(error.to_string())),
    }
}

/// 一条 `failFast` / `allSettled` / `any` 的 waiter 现在能不能跑。
fn wait_ready(record: &TaskRecord, index: &OwnershipIndex) -> bool {
    let on = ids_of(record);
    if on.is_empty() {
        return true;
    }
    let policy = record.state.get("policy").and_then(Value::as_str);
    let terminal = |id: &Id| -> bool {
        index
            .get(*id)
            .map(|member| matches!(status(member), Ok(s) if s.is_terminal()))
            .unwrap_or(true)
    };
    match policy {
        Some("any") => on.iter().any(terminal),
        _ => on.iter().all(terminal),
    }
}

fn ids_of(record: &TaskRecord) -> Vec<Id> {
    record
        .state
        .get("on")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn failed_outcome(record: &TaskRecord) -> bool {
    // `completed` 之外的四种结局都记取消意图（spec §5.4）。
    crate::tasks::state::outcome_status(record)
        .map(|status| status.cancels())
        .unwrap_or(false)
}

/// 这次 reconcile 要不要给 `record` 打 `reason` 的 mark（避免重复写 / 别把请求降级成 restart）。
fn mark_needed(record: &TaskRecord, reason: Option<AbortReason>) -> bool {
    match reason {
        Some(_) => !record.abort_requested,
        None => !record.abort_requested || record.abort_reason.is_some(),
    }
}

/// `abandonOnRestart` 的子任务，其 owner 是不是「没被掐断、会重跑」的 tool 任务（`call` / `parked`
/// checkpoint）—— 是的话保住它，不标 restart（spec §5.4「owner 的 checkpoint 压过子任务的 flag」）。
fn keeps_abandoned(index: &OwnershipIndex, record: &TaskRecord) -> bool {
    let Some(owner) = record.owner else {
        return false;
    };
    let Some(owner_record) = index.get(owner) else {
        return false;
    };
    if owner_record.kind != "pi.tool" {
        return false;
    }
    let phase = owner_record
        .state
        .get("checkpoint")
        .and_then(|checkpoint| checkpoint.get("phase"))
        .and_then(Value::as_str);
    matches!(phase, Some("call") | Some("parked"))
}

/// 一条睡着的记录是不是「工具任务停在 gate 上」（spec §7.2 `gatedCall`）：kind `pi.tool`、
/// `sleeping`、checkpoint 是 `{phase:"call"}`。这类调用会在注册表发布 / open 首轮被唤醒重审。
fn is_gated_call(record: &TaskRecord) -> bool {
    if record.kind != "pi.tool" {
        return false;
    }
    if !matches!(status(record), Ok(TaskStatus::Sleeping)) {
        return false;
    }
    record
        .state
        .get("checkpoint")
        .and_then(|checkpoint| checkpoint.get("phase"))
        .and_then(Value::as_str)
        == Some("call")
}
