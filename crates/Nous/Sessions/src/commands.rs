//! 写命令的后端。端点只认这个 trait：路由不直接碰 `Session`。
//!
//! 生产实现 [`DurableCommands`] 把 `pi_durable::session::commands` 包了一层，并把
//! `CommitObserver` 挂到同一个 `ObserverRegistry` 上 —— 提交落库后帧立刻进 `Hub`，
//! 端点不用自己「发一条 message_start」。
//!
//! 只读装配（[`ReadOnlyCommands`]）返回 409：`/v1/sessions` 与 SSE 不需要写后端，
//! 判据也不该为了读一条会话去建一个库。写请求打到只读装配上是**明确拒绝**，不是 500。

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use pi_durable::actor::Actor;
use pi_durable::session::commands::{
    abort, configure_session, fork, mark_read, purge_session, read_selection, rename_session,
    reset, scan_orphans, set_context_exclusions, set_pin, set_selection, submit_message, unread_map,
    CommandError, ScanOutcome, TakeoverLimits, TakeoverPlan,
    ConfigResult, ContextEditAction, ContextEditOutcome, ContextEditRequest, ForkRequest,
    PinOutcome, PinRequest, PurgeResult, ResetRequest, SelectionResult, SubmitRequest,
    archive_conversation, list_archives, restore_conversation, ArchiveResult, RestoreResult,
};
use pi_durable::storage::archive::Generation;
use pi_durable::session::{CommitObserver, ObserverRegistry, Session};
use pi_durable::Storage;
use serde_json::{json, Value};

use crate::error::{self, Result, SessionError};
use crate::records::{CreateSessionRequest, CreatedSession};

/// 挂钟毫秒（app 层允许 IO；kernel 不许，见 `pi_durable::harness::clock`）。
/// durable 的命令只收 `now` 不读钟，所以时间从这一处进。
fn wall_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// 受理结果（`POST /messages` 的 202 体）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitResult {
    pub submission_id: i64,
    pub status: String,
    /// durable 的 `submit_message` 同批分配的整块：user entry、submission。
    /// 一轮要用的其余 id（答案 entry / `pi.live` / `pi.system`）由同一块**预留**（`#159`），
    /// 下面三个字段直接取它们，调用方与端点层都不再做 `entry_id + 2` 那种算术。
    pub entry_id: i64,
    pub assistant_entry_id: i64,
    pub live_id: i64,
    pub system_entry_id: i64,
}

/// fork 结果（`POST /fork` 的 201 体）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkResult {
    pub id: i64,
    pub at: i64,
}

/// reset 结果（`POST /reset` 的 202 体）。
///
/// `entryId` 只在**空闲落地**时有值（新建的 `pi.reset` entry）；忙时排队 → `null`
/// （真落地由 `pi.generation` 在工具轮 / final 边界上做）。`status` 是 submission 的
/// 四态原文，客户端不许把它改写成「已重置」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetResult {
    pub submission_id: i64,
    pub entry_id: Option<i64>,
    pub status: String,
}

/// `POST /v1/read/:id` 的回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadResult {
    pub id: i64,
    pub read_at: i64,
    pub unread: u64,
}

/// `POST /v1/sessions/:id/rename` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameResult {
    pub id: i64,
    pub name: String,
}

/// `POST /v1/sessions/:id/pin` 的回执。
pub type PinResult = PinOutcome;

/// `POST /v1/sessions/:id/context/exclusions` 的回执：durable 那一份就是 wire 形状
/// （`{requestId, status, entryId, entryIds}`，camelCase），端点直接序列化它 ——
/// 这里**不**再包一层，免得两份回执漂成两种 JSON。
pub type ContextEditResult = ContextEditOutcome;

/// `submit_input` 的结果：一条 input 的准入（fixspec ① —— server 不再手判忙闲）。
///
/// `live_id` 是**候选** live 文档 id（只有落地起轮时才有意义；排队时是 0）：起轮时由
/// `pi-durable` 的 `resolve_live_document` 按地址 get-or-create，候选不可用就换新的。
#[derive(Debug, Clone)]
pub struct SubmitAdmission {
    pub submission_id: i64,
    pub entry_id: Option<i64>,
    pub status: String,
    /// live 文档候选 id（只有落地起轮时才有意义；排队时是 0）。
    pub live_id: i64,
    /// 本轮 `pi.system` 段的预留 entry id（受理时整块取号；排队时是 0）。
    /// #159 评审：wire.md 不再承诺 `entry_id + 4`，端点层只认这个预留号。
    pub system_entry_id: i64,
}

#[async_trait]
pub trait CommandSource: Send + Sync {
    /// 真写后端的同一条 `Session`（只读投影用）；只读装配没有，`None`。
    fn session(&self) -> Option<Arc<Session>> { None }

    /// 建会话：经 `Session::create_conversation`，和别的写共享一把锁并广播帧。
    async fn create(&self, request: CreateSessionRequest) -> Result<CreatedSession>;

    async fn submit(
        &self,
        session: i64,
        content: Value,
        request_id: Option<String>,
    ) -> Result<SubmitResult>;

    /// `POST /v1/sessions/:id/messages` 的**准入**（D1 #150 的 inbox/submission 语义）。
    ///
    /// fixspec ①：忙不忙、排队还是落地，全部由 `submissions::admit` 按 `pi.live` 决定 ——
    /// server 不再手判 `whenBusy`。忙（`pi.live.run` 在）→ submission `queued` + 进
    /// `pi.inbox`，不起轮；空闲 → 落地（entry + submission `placed`），调用方起轮。
    /// `entry_id` 为 `None` = 只是排队（还没进转录）。忙 + `reject` 由 `admit` 回
    /// `AdmissionError::Busy`，适配器翻成 `SessionError::Conflict`（409）。
    ///
    /// `when_busy` 是 D1 的三态（`steer` / `followUp` / `reject`；wire 的 `queue` 就是
    /// `followUp` 的别名），取值封闭性在路由层（wire 契约）。
    async fn submit_input(
        &self,
        session: i64,
        content: Value,
        when_busy: pi_durable::types::WhenBusy,
        request_id: Option<String>,
    ) -> Result<SubmitAdmission> {
        let _ = (session, content, when_busy, request_id);
        Ok(SubmitAdmission {
            submission_id: 0,
            entry_id: None,
            status: "queued".to_string(),
            live_id: 0,
            system_entry_id: 0,
        })
    }

    async fn abort(&self, session: i64) -> Result<()>;

    /// #70：会话有没有未收敛的轮次（`whenBusy=interrupt` 用）。
    async fn busy(&self, session: i64) -> Result<bool> { let _ = session; Ok(false) }

    /// #70：轮次失败时把 submission 收敛到 `unanswered`，不许停在 queued。
    async fn fail_submission(
        &self,
        session: i64,
        submission: i64,
        reason: &str,
    ) -> Result<()> {
        let _ = (session, submission, reason);
        Ok(())
    }

    async fn fork(&self, session: i64, at: Option<i64>, name: Option<String>) -> Result<ForkResult>;

    /// `POST /v1/sessions/:id/reset`（#137 的 HTTP 入口）：开一个新上下文。
    ///
    /// 空闲且没有排队项 → 直接追加 `head="self"` 的 `pi.reset` entry（`status="done"`）；
    /// 忙或已有排队项 → 写一条 `write/queued` submission 排进 `pi.inbox`，真落地由
    /// `pi.generation` 在边界上做。**不排队是错的口径**：reset 本来就是「下一轮起新上下文」，
    /// 排队是它的正常语义，不是拒绝。`handoff` 非空 = 带一段用户消息起新上下文。
    async fn reset(
        &self,
        session: i64,
        handoff: Option<String>,
        request_id: Option<String>,
    ) -> Result<ResetResult> {
        let _ = (session, handoff, request_id);
        Err(read_only())
    }

    /// 全部会话的未读状态（平铺 map），只读。
    async fn unread(&self) -> Result<Value>;

    /// 标已读：走 `Session` 写者并广播。
    async fn read(&self, session: i64) -> Result<ReadResult>;

    /// 改名：走 `Session` 写者并广播。
    async fn rename(&self, session: i64, name: String) -> Result<RenameResult>;

    /// 置顶/取消置顶：走 `Session` 写者并广播。
    async fn pin(&self, session: i64, pinned: bool, request_id: String) -> Result<PinResult>;

    /// #167：上下文排除 / 恢复（`pi.context-edit`），走 `Session` 写者并广播。
    ///
    /// 校验（活动窗口 / 边界 entry / 工具组闭合）与**忙时 409** 都在 durable 的命令里、
    /// 同一把写锁内完成；这里只转发。只读装配没有写者 → 409（不是 500）。
    async fn context_exclusions(
        &self,
        session: i64,
        action: ContextEditAction,
        entry_ids: Vec<i64>,
        request_id: String,
    ) -> Result<ContextEditResult> {
        let _ = (session, action, entry_ids, request_id);
        Err(read_only())
    }

    /// 当前选中的会话：读走同一个 durable 源，不存在则清掉死指针。
    async fn selection(&self) -> Result<SelectionResult>;

    /// 写选中的会话：`None` 表示清空，落 durable 文档、经 `Session` 写者广播。
    async fn select(&self, session: Option<i64>) -> Result<SelectionResult>;

    /// 逐键覆盖会话配置：只改传进来的键，回包是生效值。
    async fn configure(&self, session: i64, patch: Value) -> Result<ConfigResult>;

    /// 真删一条会话并写墓碑；已有墓碑 → 409。
    async fn purge(&self, session: i64) -> Result<PurgeResult>;

    /// #67：归档（闭包复印进 gen 文件 + 墓碑）；忙 / 活后代 → 409。
    async fn archive(&self, session: i64, at: i64, gen: Option<String>) -> Result<ArchiveResult> {
        let _ = (session, at, gen);
        Err(read_only())
    }

    /// #67：世代列表 + 墓碑 + live。
    async fn archives(&self) -> Result<Vec<Generation>> {
        Err(read_only())
    }

    /// #67：从 gen 文件打捞回活库并抹墓碑；原件还在 → 409。
    async fn restore(&self, session: i64, gen: String, at: i64) -> Result<RestoreResult> {
        let _ = (session, gen, at);
        Err(read_only())
    }

    /// #72：一条会话挂的 template 名（durable 的 session 作用域文档，重启后仍在）。
    async fn template(&self, session: i64) -> Result<Option<String>> { let _ = session; Ok(None) }

    /// #83：一条会话选中的技能名，**按选中顺序**（pi.agent 文档）。
    async fn skills(&self, session: i64) -> Result<Vec<String>> { let _ = session; Ok(Vec::new()) }

    /// #160 D1：agent 的 `instructions`（`pi.agent.instructions`，spec §2.2 / §7.4）。
    /// `None` = 没设；`Some("")` = 明确设成空串（段出现，tag 里空）。
    async fn instructions(&self, session: i64) -> Result<Option<String>> { let _ = session; Ok(None) }

    /// 启动时处理孤儿（整机崩/重启留下的）。**只在组装根里调一次**，不是端点。
    ///
    /// 放在这条 trait 上是为了让**同一个 `Session` 写者**做这件事：另开一个 `Session`
    /// 等于第二条写通道（`#38` 收尾，2026-11-18）。
    ///
    /// #113：返回值从 `usize` 变成 [`ScanOutcome`] —— 除了「补了几条 `abandoned`」，
    /// 还带「该接管哪些断点」。`now_ms` 由组装根注入（kernel 不读墙钟）。
    ///
    /// #122：接管旋钮（窗口 / 每次启动上限 / 同一会话上限）由装配根注入
    /// （`pi_durable::session::commands::TakeoverLimits`，默认值 == 产品语义）；
    /// kernel 自己不读 env。
    async fn reclaim_orphans(&self, now_ms: u64, limits: TakeoverLimits) -> Result<ScanOutcome>;

    /// #113：这次启动会接管哪几条断点（诊断用的视图）。
    ///
    /// **它是一次完整的 `scan_orphans`，会写库**：窗口外 / 超上限的那些会照常补
    /// `abandoned` 终态 entry，窗口内的会照常把 `generation.attempt + 1` 写回（防抖计数器）。
    /// 返回的只是这次扫描里「该接管」的那一列 —— 别把它当只读查询用。
    ///
    /// 与 [`CommandSource::reclaim_orphans`] 是**同一次扫描**的两个视图，所以启动路径只调
    /// `reclaim_orphans`，**别两个都调** —— 那会把计数器一次走两遍（同一份断点被当成续过
    /// 两次，少接管一条）。这个入口留给诊断与判据（例如部署后问一句「重启会接着写哪几条」）。
    async fn takeover_orphans(&self, now_ms: u64, limits: TakeoverLimits) -> Result<Vec<TakeoverPlan>>;
}

/// 生产写后端：一条 `Session` + 它的观察者名单。
pub struct DurableCommands {
    session: Arc<Session>,
    registry: Arc<ObserverRegistry>,
    /// 写 entry / submission 时显式传下去的 actor；将来认证在这里换成 principal。
    actor: Actor,
}

impl DurableCommands {
    /// 用一条现成的 `Session` 装配写命令；与 sessions 的轮次共享同一个取消 token。
    pub fn with_session(session: Arc<Session>, registry: Arc<ObserverRegistry>) -> Arc<Self> {
        Arc::new(Self { session, registry, actor: Actor::system("nous-app") })
    }

    /// 换掉写命令用的 actor（认证落地时由 principal 派生；现在只有显式调用）。
    pub fn with_actor(&self, actor: Actor) -> Arc<Self> {
        Arc::new(Self {
            session: self.session.clone(),
            registry: self.registry.clone(),
            actor,
        })
    }

    /// 打开**本库自己**的库（上游 v2 库在写模式下会明确失败，见 `storage/mod.rs`）。
    pub fn open(path: impl AsRef<Path>) -> Result<Arc<Self>> {
        let path = path.as_ref();
        let registry = ObserverRegistry::new();
        let storage = Storage::open(path)
            .map_err(|error| SessionError::Internal(format!("open {}: {error}", path.display())))?;
        Ok(Arc::new(Self {
            session: Arc::new(Session::with_observers(storage, registry.clone())),
            registry,
            actor: Actor::system("nous-app"),
        }))
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// 挂观察者。必须在开始接请求之前调用；挂上之后的每一次提交都会走到它。
    pub fn attach(&self, observer: Arc<dyn CommitObserver>) {
        self.registry.attach(observer);
    }
}

#[async_trait]
impl CommandSource for DurableCommands {
    fn session(&self) -> Option<Arc<Session>> {
        Some(self.session.clone())
    }

    async fn create(&self, request: CreateSessionRequest) -> Result<CreatedSession> {
        let config = request.into_config();
        let value = self.session.create_conversation(config).await.map_err(error::from_session)?;
        serde_json::from_value(value).map_err(|error| SessionError::Internal(error.to_string()))
    }

    async fn submit(
        &self,
        session: i64,
        content: Value,
        request_id: Option<String>,
    ) -> Result<SubmitResult> {
        let outcome = submit_message(
            &self.session,
            SubmitRequest {
                conversation: session,
                content,
                request_id,
            },
            &self.actor,
            wall_now_ms(),
        )
        .await
        .map_err(command_error)?;
        Ok(SubmitResult {
            submission_id: outcome.submission_id,
            status: outcome.status,
            entry_id: outcome.entry_id,
            // 整块是受理时取的号（`#159`）：不在这里推导偏移，偏移属于 durable 的 `SubmitIds`。
            assistant_entry_id: outcome.assistant_entry_id,
            live_id: outcome.live_id,
            system_entry_id: outcome.system_entry_id,
        })
    }

    async fn submit_input(
        &self,
        session: i64,
        content: Value,
        when_busy: pi_durable::types::WhenBusy,
        request_id: Option<String>,
    ) -> Result<SubmitAdmission> {
        // fixspec ①：准入走 D1 的 `submissions::admit` —— 忙（`pi.live.run` 在）排进
        // `pi.inbox`（submission queued、不起轮），空闲落地（entry + placed、起轮）；
        // `steer` / `followUp` / `reject` 三态与 `onAbort` 的判定全在 `pi-durable` 里，
        // server 只转发。忙 + `reject` → `AdmissionError::Busy` → 409。
        let draft = pi_durable::types::SubmissionDraft::Input {
            content,
            when_busy: Some(when_busy),
            when_idle: None,
            on_abort: None,
            entry: None,
            request_id,
            notify: None,
        };
        let outcome = pi_durable::harness::submissions::admit(
            &self.session,
            session,
            &draft,
            wall_now_ms() as u64,
        )
        .await
            .map_err(|error| match error {
                pi_durable::harness::submissions::AdmissionError::Busy(_)
                | pi_durable::harness::submissions::AdmissionError::Idle(_) => {
                    crate::error::SessionError::Conflict(error.to_string())
                }
                pi_durable::harness::submissions::AdmissionError::NotFound(_) => {
                    crate::error::SessionError::NotFound(error.to_string())
                }
                pi_durable::harness::submissions::AdmissionError::BadRequest(message) => {
                    crate::error::SessionError::BadRequest(message)
                }
                // 会话层自己的错误（closed / storage …）原样上抛。
                pi_durable::harness::submissions::AdmissionError::Session(error) => {
                    crate::error::SessionError::Internal(error.to_string())
                }
            })?;
        // 落地时起轮要用的两个候选号（live 文档 / system 段）：都走 `Session::mint_id`
        // （#159 评审：不许摸 `storage` 私有字段，也不许拿 entry_id 算术拼 —— 分配器共用
        // 命名空间，算术保留会在两条会话先后受理时相撞）。文档 / 段本身由起轮时落。
        let (live_id, system_entry_id) = match outcome.entry {
            Some(_) => (
                self.session.mint_id().await.map_err(|error| {
                    crate::error::SessionError::Internal(error.to_string())
                })?,
                self.session.mint_id().await.map_err(|error| {
                    crate::error::SessionError::Internal(error.to_string())
                })?,
            ),
            None => (0, 0),
        };
        Ok(SubmitAdmission {
            submission_id: outcome.id,
            entry_id: outcome.entry,
            status: match outcome.status {
                pi_durable::types::SubmissionStatus::Placed => "placed".to_string(),
                pi_durable::types::SubmissionStatus::Queued => "queued".to_string(),
                pi_durable::types::SubmissionStatus::Done => "done".to_string(),
                pi_durable::types::SubmissionStatus::Unanswered => "unanswered".to_string(),
            },
            live_id,
            system_entry_id,
        })
    }

    async fn abort(&self, session: i64) -> Result<()> {
        abort(&self.session, session).await.map_err(command_error)?;
        Ok(())
    }

    async fn reset(
        &self,
        session: i64,
        handoff: Option<String>,
        request_id: Option<String>,
    ) -> Result<ResetResult> {
        let outcome = reset(
            &self.session,
            ResetRequest {
                conversation: session,
                handoff,
                request_id,
            },
            &self.actor,
            wall_now_ms(),
        )
        .await
        .map_err(command_error)?;
        Ok(ResetResult {
            submission_id: outcome.submission_id,
            entry_id: outcome.entry_id,
            status: outcome.status,
        })
    }

    async fn busy(&self, session: i64) -> Result<bool> {
        pi_durable::session::commands::has_pending_submission(&self.session, session)
            .await
            .map_err(command_error)
    }

    async fn fail_submission(
        &self,
        _session: i64,
        submission: i64,
        reason: &str,
    ) -> Result<()> {
        pi_durable::session::commands::fail_submission(
            &self.session,
            submission,
            reason,
            None,
        )
        .await
        .map_err(command_error)
    }

    async fn template(&self, session: i64) -> Result<Option<String>> {
        pi_durable::session::commands::session_template(&self.session, session)
            .await.map_err(command_error)
    }

    async fn skills(&self, session: i64) -> Result<Vec<String>> {
        pi_durable::session::commands::session_skills(&self.session, session)
            .await.map_err(command_error)
    }

    async fn instructions(&self, session: i64) -> Result<Option<String>> {
        pi_durable::session::commands::agent_state(&self.session, session)
            .await
            .map(|state| state.instructions)
            .map_err(command_error)
    }

    async fn reclaim_orphans(&self, now_ms: u64, limits: TakeoverLimits) -> Result<ScanOutcome> {
        scan_orphans(&self.session, now_ms, limits).await.map_err(command_error)
    }

    async fn takeover_orphans(
        &self,
        now_ms: u64,
        limits: TakeoverLimits,
    ) -> Result<Vec<TakeoverPlan>> {
        let outcome = scan_orphans(&self.session, now_ms, limits)
            .await
            .map_err(command_error)?;
        Ok(outcome.takeover)
    }

    async fn fork(&self, session: i64, at: Option<i64>, name: Option<String>) -> Result<ForkResult> {
        let outcome = fork(
            &self.session,
            ForkRequest {
                conversation: session,
                at,
                name,
            },
        )
        .await
        .map_err(command_error)?;
        Ok(ForkResult {
            id: outcome.id,
            at: outcome.at,
        })
    }

    async fn unread(&self) -> Result<Value> {
        unread_map(&self.session).await.map_err(command_error)
    }

    async fn read(&self, session: i64) -> Result<ReadResult> {
        let outcome = mark_read(&self.session, session, wall_now_ms())
            .await
            .map_err(command_error)?;
        Ok(ReadResult {
            id: outcome.id,
            read_at: outcome.read_at,
            unread: outcome.unread,
        })
    }

    async fn rename(&self, session: i64, name: String) -> Result<RenameResult> {
        let outcome = rename_session(&self.session, session, &name)
            .await
            .map_err(command_error)?;
        Ok(RenameResult {
            id: outcome.id,
            name: outcome.name,
        })
    }

    async fn pin(&self, session: i64, pinned: bool, request_id: String) -> Result<PinResult> {
        set_pin(
            &self.session,
            PinRequest {
                conversation: session,
                pinned,
                request_id,
            },
        )
        .await
        .map_err(command_error)
    }

    async fn context_exclusions(
        &self,
        session: i64,
        action: ContextEditAction,
        entry_ids: Vec<i64>,
        request_id: String,
    ) -> Result<ContextEditResult> {
        set_context_exclusions(
            &self.session,
            ContextEditRequest {
                conversation: session,
                action,
                entry_ids,
                request_id,
            },
        )
        .await
        .map_err(command_error)
    }

    async fn selection(&self) -> Result<SelectionResult> {
        read_selection(&self.session).await.map_err(command_error)
    }

    async fn select(&self, session: Option<i64>) -> Result<SelectionResult> {
        set_selection(&self.session, session)
            .await
            .map_err(command_error)
    }

    async fn configure(&self, session: i64, patch: Value) -> Result<ConfigResult> {
        configure_session(&self.session, session, patch)
            .await
            .map_err(command_error)
    }

    async fn purge(&self, session: i64) -> Result<PurgeResult> {
        purge_session(&self.session, session, self.actor.clone(), wall_now_ms())
            .await
            .map_err(command_error)
    }

    async fn archive(&self, session: i64, at: i64, gen: Option<String>) -> Result<ArchiveResult> {
        archive_conversation(&self.session, session, at, gen)
            .await
            .map_err(command_error)
    }

    async fn archives(&self) -> Result<Vec<Generation>> {
        list_archives(&self.session).map_err(command_error)
    }

    async fn restore(&self, session: i64, gen: String, at: i64) -> Result<RestoreResult> {
        restore_conversation(&self.session, session, gen, at)
            .await
            .map_err(command_error)
    }
}

/// 只读装配：写请求一律 409；读投影（unread）从注入的只读数据源出处，形状与写装配一致。
pub struct ReadOnlyCommands {
    source: Arc<dyn crate::source::SessionSource>,
}

impl ReadOnlyCommands {
    pub fn new(source: Arc<dyn crate::source::SessionSource>) -> Arc<Self> {
        Arc::new(Self { source })
    }
}

#[async_trait]
impl CommandSource for ReadOnlyCommands {
    async fn create(&self, _: CreateSessionRequest) -> Result<CreatedSession> {
        Err(read_only())
    }

    async fn submit(&self, _: i64, _: Value, _: Option<String>) -> Result<SubmitResult> {
        Err(read_only())
    }

    async fn abort(&self, _: i64) -> Result<()> {
        Err(read_only())
    }

    async fn fork(&self, _: i64, _: Option<i64>, _: Option<String>) -> Result<ForkResult> {
        Err(read_only())
    }

    async fn unread(&self) -> Result<Value> {
        let mut map = serde_json::Map::new();
        for session in self.source.sessions()? {
            map.insert(session.id.to_string(), json!({ "unread": 0, "readAt": Value::Null }));
        }
        Ok(Value::Object(map))
    }

    async fn read(&self, _: i64) -> Result<ReadResult> {
        Err(read_only())
    }

    async fn rename(&self, _: i64, _: String) -> Result<RenameResult> {
        Err(read_only())
    }

    async fn pin(&self, _: i64, _: bool, _: String) -> Result<PinResult> {
        Err(read_only())
    }

    async fn selection(&self) -> Result<SelectionResult> {
        // 只读装配没有 durable 源，selection 的契约形状必须是 `{id:null}`，不是 409。
        Ok(SelectionResult { id: None })
    }

    async fn select(&self, _: Option<i64>) -> Result<SelectionResult> {
        Err(read_only())
    }

    async fn configure(&self, _: i64, _: Value) -> Result<ConfigResult> {
        Err(read_only())
    }

    async fn purge(&self, _: i64) -> Result<PurgeResult> {
        Err(read_only())
    }

    async fn archive(&self, _: i64, _: i64, _: Option<String>) -> Result<ArchiveResult> {
        Err(read_only())
    }

    async fn archives(&self) -> Result<Vec<Generation>> {
        Err(read_only())
    }

    async fn restore(&self, _: i64, _: String, _: i64) -> Result<RestoreResult> {
        Err(read_only())
    }

    /// 只读装配没有写者，也就没有孤儿要补/要接管：明确返回空账，不报错。
    async fn reclaim_orphans(&self, _now_ms: u64, _limits: TakeoverLimits) -> Result<ScanOutcome> {
        Ok(ScanOutcome::default())
    }

    async fn takeover_orphans(
        &self,
        _now_ms: u64,
        _limits: TakeoverLimits,
    ) -> Result<Vec<TakeoverPlan>> {
        Ok(Vec::new())
    }
}

/// #113：接管一条断点 —— **票面第 2 条要的那个函数，它就该在这里**。
///
/// 分工（`docs/decisions.md` 2026-12-01「续写入口归位」）：
///
/// - **durable** 只扫描、出 [`TakeoverPlan`]（谁断了、断在哪、半截正文是什么）；
/// - **sessions（本函数）** 起这一轮：`TurnRequest`、驱动、失败收敛都是会话自己的面；
/// - **server** 只做它才做得了的两件：注入时钟、解析模型（要编目与配置）。
///
/// 上一版把起轮写在 `Server/src/resume.rs` 里，sessions 只多了个 `takeover_orphans`
/// —— 那是偏离票面的实现位置，不是设计（起轮离不开 `TurnDriver` / `Provider`）。
///
/// ## 屏障（R7：「先接管、后点火」不能是空话）
///
/// 返回前等**这一轮的第一次提交**落库：起轮的第一步（`pi.generation` 的 `prepare`）会把
/// `generation.startedAt` 写成「现在」，所以「`startedAt >= since_ms`」就是
/// 「写者已经被拿过一次」的证据（另一个读口，不是读同一份内存变量）。带超时：
/// 等不到就返回 `Err`（调用方打印并继续），不许把启动挂在这里。
///
/// 它保证的是「扫描 → 起轮」不与 dispatcher 点火交错；**不保证**这一轮跑完（那要等
/// provider，启动不可能等它）。
pub async fn resume_orphan(
    session: Arc<Session>,
    driver: Arc<dyn crate::turn::TurnDriver>,
    commands: Arc<dyn CommandSource>,
    plan: TakeoverPlan,
    model: pi_ai::Model,
    since_ms: u64,
) -> std::result::Result<(), String> {
    let conversation = plan.conversation;
    let submission = plan.submission;
    let live = plan.live;
    let request = crate::turn::TurnRequest {
        conversation,
        submission,
        entry_id: plan.entry_id,
        live,
        model,
        // 上下文由驱动自己按会话转录拼（续写不重注入 `pi.system` 段）。
        context: pi_ai::Context::new(Vec::new()),
        attempt: plan.attempt.saturating_add(1),
        prefill: plan.partial.clone(),
    };
    let failing = commands.clone();
    tokio::spawn(async move {
        crate::turn::mark_turn_started(conversation);
        if let Err(error) = driver.run(request).await {
            eprintln!(
                "nous-server: 续写失败（会话 {conversation}，submission {submission}）：{error}"
            );
            if let Err(fail) = failing
                .fail_submission(conversation, submission, "model_error")
                .await
            {
                eprintln!("nous-server: submission 收敛失败：{fail}");
            }
        }
        crate::turn::mark_turn_finished(conversation);
    });
    wait_for_first_commit(&session, live, since_ms).await
}

/// 等 `live` 的 `generation.startedAt` 落到 `since_ms` 之后（见 [`resume_orphan`]）。
///
/// `generation` 整个不见了也算等到了：那是这一轮**已经收尾**（短答案快得连 partial 都没有），
/// 写者当然拿过锁。超时 5 秒：起轮的第一步只是一次提交，拿不到锁说明写者队列里有人卡着，
/// 那种事不该让启动陪着等。
async fn wait_for_first_commit(
    session: &Session,
    live: i64,
    since_ms: u64,
) -> std::result::Result<(), String> {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        let snapshot = session
            .snapshot(live)
            .await
            .map_err(|error| format!("读 pi.live {live} 失败：{error}"))?;
        if let Some(snapshot) = &snapshot {
            let generation = snapshot.value.get("generation");
            let started = generation
                .and_then(|generation| generation.get("startedAt"))
                .and_then(Value::as_u64);
            if generation.is_none() || started.is_some_and(|at| at >= since_ms) {
                return Ok(());
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "5 秒内没等到 pi.live {live} 的起轮提交（接管没接上）"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn read_only() -> SessionError {
    SessionError::Conflict("this server was started read-only".to_string())
}

/// `CommandError` → HTTP 语义。**409 不许写成 400**：状态冲突是「现在不行」，
/// 参数错误才是「这么写不行」。实现在 `crate::error::from_command`（一处判）。
fn command_error(error: CommandError) -> SessionError {
    error::from_command(error)
}
