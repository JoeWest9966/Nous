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
use crate::session::commands::{commit_and_publish, CommandError};
use crate::session::{Session, SessionError};
use crate::storage::scans::TaskQuery;
use crate::storage::writes::StorageWrite;
use crate::tasks::limit::{self, RestartLimit};
use crate::tasks::machine;
use crate::tasks::sleep::{self, Wake};
use crate::tasks::state::{self, BlockedReason, NextState, TaskError, TaskStatus};
use crate::tasks::version::{self, Resolution, TaskDefinition, TaskMigrator};
use crate::types::{AbortReason, TaskRecord};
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

/// 一条会话上的任务提交点。见模块文档。
pub struct TaskHost {
    session: Arc<Session>,
    clock: Arc<dyn Clock>,
    limit: RestartLimit,
}

impl TaskHost {
    /// 用这条会话打开时的那口钟。`restartLimit` 取默认 5；A2 会把 `settings.restartLimit`
    /// 经 [`with_restart_limit`](Self::with_restart_limit) 传进来。
    pub fn new(session: Arc<Session>, clock: Arc<dyn Clock>) -> Self {
        Self {
            session,
            clock,
            limit: RestartLimit::default(),
        }
    }

    pub fn with_restart_limit(mut self, limit: RestartLimit) -> Self {
        self.limit = limit;
        self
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
        let record = TaskRecord {
            id,
            conversation_id: new.conversation_id,
            kind: new.kind,
            version: new.version,
            input: new.input,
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
        let record = machine::stamp_lifecycle(&record, None, self.now_ms());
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
        self.commit_state(id, NextState::Sleeping { checkpoint, until })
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
        if state::status(&current)?.is_terminal() {
            return Err(TaskError::Shape(format!("task {id} is already terminal")).into());
        }

        // 到上限先结算：内置任务自己结束，扩展到上限由这里 faulted。
        if limit::cut_off_too_often(self.limit, &current)
            && !self.limit.ends_itself(&current.kind)
        {
            let staged = machine::with_state(
                &current,
                json!({
                    "status": "terminal",
                    "outcome": limit::restart_limit_outcome(&current),
                }),
            )?;
            let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
            self.write_record(&mut guard, &staged).await?;
            return Ok(ReserveOutcome::Settled(staged));
        }

        // 定义必须真的是这个 kind 的（上游按 `TaskRecord.kind` 查注册表）。
        let definition = match definition {
            Some(definition) if definition.name == current.kind => Some(definition),
            Some(_) => None,
            None => None,
        };
        match version::resolve(&current, definition, migrator) {
            Resolution::Blocked { reason, message } => Ok(ReserveOutcome::Blocked {
                record: current,
                reason,
                message,
            }),
            Resolution::Ready(migrated) => {
                version::check_migrated(&current, &migrated)?;
                let staged = machine::reserve_state(&migrated)?;
                let staged = machine::stamp_lifecycle(&staged, Some(&current), self.now_ms());
                self.write_record(&mut guard, &staged).await?;
                Ok(ReserveOutcome::Running(staged))
            }
        }
    }

    /// 写一条已经算好的记录（对账 / 关闭之外的一条捷径，留给 A2 的交接）。
    pub async fn write(&self, record: &TaskRecord) -> Result<(), TaskHostError> {
        let mut guard = self.session.storage.lock().await;
        self.write_record(&mut guard, record).await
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

fn closed() -> TaskHostError {
    CommandError::Conflict("session is closed".to_string()).into()
}

fn storage_mut(guard: &mut Option<Storage>) -> Result<&mut Storage, TaskHostError> {
    guard.as_mut().ok_or_else(closed)
}

fn load_locked(guard: &mut Option<Storage>, id: Id) -> Result<TaskRecord, TaskHostError> {
    let storage = storage_mut(guard)?;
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