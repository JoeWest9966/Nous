//! 会话语义层。上游 `packages/durable/src/session/**`，只借语义、不借结构。
//!
//! 这一层回答一个问题：**一次提交把什么变成了什么** —— 会话的可见转录、活动上下文、
//! 提交（submission）的生命周期，以及提交后谁该知道。它不碰传输（`nous-server`，#22）、
//! 不碰模型调用（`harness`，#14）、不碰工具（`nous-tools`）。
//!
//! ## 与上游的结构差别（有意为之）
//!
//! - 上游把事务回调（`Tx`）交给调用方，回调里再读写；本库的事务封在
//!   [`Storage::commit`](crate::Storage) 里，调用方给的是**一批写**（`12b` 的
//!   [`StorageWrite`](crate::StorageWrite)）。`Tx` 不进 Rust 的公开面。
//! - 上游 `session/` 有 2,105 行的 `session.ts` + 1,300 行的 `transaction.ts` + 缓存的
//!   `cached-storage.ts`。缓存是性能件（#18），本层先不搬；语义对得上再谈缓存。
//!
//! ## 现在有什么
//!
//! - [`entries`] —— 七个 entry 判别键（`pi.user` … `pi.context-edit`）；
//! - [`system`] —— `pi.system` 的唯一写入口：段表重放 + 最小增量 + 记录形状（C5 #148）；
//! - [`publish`] —— 提交发布面：`CommitPublication` / `CommitChange` 与观察者名单；
//! - [`Session`] —— 六个方法的公开面（`commit` / `close` / `closed` / `snapshot` / `get_entry`
//!   / `create_conversation`）。第六个是 #42 加的建会话写命令；判据从 5 改 6 已在
//!   `docs/decisions.md` 签字。
//!
//! ## 公开面就是这张表，这是判据不是愿望
//!
//! `tests/session.rs` 扫这个文件的源码，断言 `pub async fn` 恰好是那六个、`pub fn` 恰好是
//! 两个构造器。多一个就红 —— 因为这张表是 `#22` 的输入，让它漂就等于让端点层猜。
//!
//! `observe_doc` / `watch_doc` / `observe_commits` / `subscribe_close` **不在**这里：订阅机制属
//! `#19`。本模块只交发布侧的**回调契约**（[`CommitObserver`]），挂在构造器入参上 ——
//! 谁要观察提交，自己造 [`ObserverRegistry`] 并留着那个 `Arc`。

pub mod commands;
pub mod entries;
pub mod harness;
pub mod system;
pub mod tasks;
pub mod transcript;
pub mod publish;
mod session_document;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use pi_chord::context::Context;
use pi_chord::watch::WatchEnd;

use crate::storage::commit::{StoredBatch, StoredChange, StoredDocumentChange};
use crate::storage::writes::Refusal;
use crate::types::EntryRecord;
use crate::{DocumentPoint, Id, Seq, Storage, StorageError, StorageWrite, StoredDocument};

pub use entries::EntryKind;
pub use harness::{Harness, HarnessOptions};
pub use publish::{
    CommitChange, CommitObservation, CommitObserver, CommitPublication, DocumentCommitChange,
    ObserverRegistry,
};

/// 会话怎么收的场。上游 `SessionEnd`。
///
/// `failed` 的 `error` 上游是 `unknown`；这里落成可读文本 —— 它不过线上（`closed()` 是进程内的
/// settle 点），所以不假装 `Error` 有对象形状。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SessionEnd {
    Closed,
    Failed { error: String },
}

/// 这次提交什么时候落库。上游 `CommitPersistence`。
///
/// **本票只支持 [`Immediate`](CommitPersistence::Immediate)**。`deferred` 不是「还没做」，是
/// **明确拒绝**（[`SessionError::DeferredUnsupported`]）：上游的延后提交只对「丢了也无所谓」的
/// 流式进度成立（崩溃就丢），静默按 immediate 存会让调用方以为自己拿到了延后语义 —— 那正是
/// 崩溃丢数据的那类差别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CommitPersistence {
    #[default]
    Immediate,
    Deferred {
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "withinMs")]
        within_ms: Option<u64>,
    },
}

/// 一次提交的选项。上游 `CommitOptions`。默认 [`CommitPersistence::Immediate`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommitOptions {
    #[serde(default)]
    pub persistence: CommitPersistence,
}

/// 一次提交的结果。`stored` 是落库的批数，`refused` 是这一段被拒的原因，
/// `publication` 只在真落库时才有（拒绝不回滚，但这一段没写就没有可发布的事实）。
#[derive(Debug, Clone, PartialEq)]
pub struct CommitOutcome {
    pub stored: usize,
    pub refused: Option<Refusal>,
    pub publication: Option<CommitPublication>,
}

/// 会话层的失败。**不是**拒绝（拒绝是 [`CommitOutcome::refused`]）：能到这里的都是「这次调用
/// 没法继续」，而且存储层的失败会把会话自己关掉（上游同一语义）。
#[derive(Debug)]
pub enum SessionError {
    /// 会话已经关了（`close()` 之后，或在它排队期间关的）。不 panic、不挂住，就是这条错误。
    Closed,
    /// `deferred` 落库本库还不支持。
    DeferredUnsupported,
    /// 存储层失败。**存储失败会把会话关掉**（`SessionEnd::Failed`），之后任何调用都拿到 `Closed`。
    Storage(StorageError),
    /// 存进去的记录读不回我们自己的类型 —— 只可能是记录形状和类型定义分叉了。
    Shape(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Closed => f.write_str("session is closed"),
            SessionError::DeferredUnsupported => {
                f.write_str("deferred commit persistence is not supported yet")
            }
            SessionError::Storage(error) => write!(f, "{error}"),
            SessionError::Shape(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SessionError::Storage(error) => Some(error),
            _ => None,
        }
    }
}

impl From<StorageError> for SessionError {
    fn from(error: StorageError) -> Self {
        SessionError::Storage(error)
    }
}

/// 世界印章：一次真落库推进一格（= 那一批的 `seq`）。
///
/// **乐观并发的前置条件**。决策区（[`Session::commit_with`]）在**读世界时**记下它，在**提交时**
/// 比对：不相等就说明中间有别的提交落了库，这条决策读到的世界已经不存在 —— 整条作废，
/// 一个字都不写（[`Applied::Retry`]），调用方重新读世界再决策。
///
/// 为什么是全局 seq 而不是上游那种按 key 记的读集：本库的决策几乎都是**扫一遍**（`OwnershipIndex`
/// 就是上游「所有权节点下的活工作」那一类宽 key），一个按 key 的读集在这里会退化成一张随写随改的
/// 表；单个写者互斥（`Session.storage`）让「全局印章 + 重试」在语义上是它的超集（上游「读了某个
/// 未发布的写就等它发布再重跑」→ 这里「任何写落了库就重跑」）。代价是无关提交会让决策多跑一次 ——
/// 决策必须本来就幂等（spec §5.4 / §7.2 的要求），所以这是安全的。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct WorldStamp(pub(crate) Seq);

impl WorldStamp {
    pub(crate) fn of(storage: &Storage) -> Self {
        Self(storage.world())
    }
}

/// 会话级世界印章（`#160` E 收尾）：[`WorldStamp`] 的会话范围版。
///
/// `epoch` 是「全作废」水位（会话域 / 任务域文档这类摸不准碰谁的写会推它）；`seq` 是这条
/// 会话最后被碰的那一批。两者任一前进，拿旧印章的决策在提交时就失配（重试，一个写不落）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConversationStamp {
    pub(crate) conversation: Id,
    pub(crate) epoch: Seq,
    pub(crate) seq: Seq,
}

impl ConversationStamp {
    pub(crate) fn of(storage: &Storage, conversation: Id) -> Self {
        let (epoch, seq) = storage.conversation_world(conversation);
        Self { conversation, epoch, seq }
    }
}

/// 决策区印章的两种范围：全库（[`WorldStamp`]）或单会话（[`ConversationStamp`]）。
/// 用哪种由决策读什么决定：只读一条会话的东西（final 边界 / 工具 gate）用会话级，
/// 跨会话扫的决策用全库。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StampCheck {
    World(WorldStamp),
    Conversation(ConversationStamp),
}

/// 一次**决策**：决策本身在写线外算完（[`Decision`] 带着它读到的世界），要写的东西在写线内
/// **一次**落库。
///
/// `apply` 拿到锁内的 `&mut Storage`：世界已验证没变，所以它读到的记录与决策时一致；
/// 它要交回**一批**写与一个结果（要铸 id 就在这里铸，随同一批落库）。
pub(crate) struct Decision<T, F>
where
    F: FnOnce(&mut Storage) -> Result<(Vec<StorageWrite>, T), SessionError>,
{
    based_on: WorldStamp,
    apply: F,
}

impl<T, F> Decision<T, F>
where
    F: FnOnce(&mut Storage) -> Result<(Vec<StorageWrite>, T), SessionError>,
{
    pub(crate) fn new(based_on: WorldStamp, apply: F) -> Self {
        Self { based_on, apply }
    }
}

/// 决策区的结果。**只有这两种**：落了（值 + 提交回执），或世界变了（什么都没写）。
#[derive(Debug)]
pub(crate) enum Applied<T> {
    Committed {
        value: T,
        outcome: CommitOutcome,
    },
    /// 决策读到的世界已经不是提交时的世界：一个写都没落，调用方重新决策。
    Retry {
        /// 决策区的名字（诊断用；`commit_with` 的入参原样带回）。
        key: String,
        based_on: WorldStamp,
        current: WorldStamp,
    },
}

impl<T> Applied<T> {
    #[cfg(test)]
    pub(crate) fn committed(&self) -> bool {
        matches!(self, Applied::Committed { .. })
    }
}

/// 一条会话的公开面：提交、关、等它关、读一份文档、读一条 entry。
///
/// ## 为什么不是「一次调用一个回调」
///
/// 上游 `commit((tx) => ...)` 把事务句柄交给调用方。本库的 `12b` 已经把事务封在
/// [`Storage::commit`] 里，再开一层就是**两处管事务** —— 所以这里只收一批写
/// （[`StorageWrite`]），不暴露 `Tx`、也不暴露 `Storage`。
///
/// ## `close()` 的三条语义
///
/// 1. 之后的 [`commit`](Self::commit) 拿到 [`SessionError::Closed`]：明确错误，不 panic、不挂住；
/// 2. **幂等**：第二次 `close()` 返回 `Ok`（不是「已经关过」的错误）；
/// 3. **在飞的提交走完再关**：提交与关共用一把异步锁，先拿到锁的提交整个跑完，`close()` 才拿到锁。
pub struct Session {
    /// `None` = 关了。关的时候存储被**消费掉**（[`Storage::close`] 消费自己），于是不会留一个
    /// 「已关但还能用」的状态。
    pub(crate) storage: tokio::sync::Mutex<Option<Storage>>,
    observers: Arc<ObserverRegistry>,
    /// settle 点。写进去之后不再改动（先写再 `notify`）。
    end: tokio::sync::Mutex<Option<SessionEnd>>,
    settled: tokio::sync::Notify,
    /// 这个会话唯一的取消通道。客户端 abort / 内核超时 / 扩展进程死全拿到它的 clone，
    /// 三个源都调 [`CancelHandle::cancel`](pi_chord::context::CancelHandle::cancel) ——
    /// 取消的**实现**只有 chord 那一处（spec ch5 / S7）。
    cancellation: pi_chord::context::CancelHandle,
}

impl Session {
    /// 打开一份库并起一条会话（观察者名单现造一个）。
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self, SessionError> {
        Ok(Self::with_observers(
            Storage::open(path)?,
            ObserverRegistry::new(),
        ))
    }

    /// 用现成的存储与观察者名单。观察者名单要由调用方留着 —— `Session` 不提供「给我名单」的
    /// 访问器，因为公开面就是五个方法，而挂观察者是构造期的事。
    pub fn with_observers(storage: Storage, observers: Arc<ObserverRegistry>) -> Self {
        let (_, cancellation) = pi_chord::context::with_cancel(pi_chord::context::Context::new());
        Self {
            storage: tokio::sync::Mutex::new(Some(storage)),
            observers,
            end: tokio::sync::Mutex::new(None),
            settled: tokio::sync::Notify::new(),
            cancellation,
        }
    }

    /// 提交一批写。落库成功后**先**把 publication 交给观察者，**再**返回 —— 「先落库后可见」。
    pub async fn commit(
        &self,
        batch: Vec<StorageWrite>,
        options: CommitOptions,
    ) -> Result<CommitOutcome, SessionError> {
        if !matches!(options.persistence, CommitPersistence::Immediate) {
            return Err(SessionError::DeferredUnsupported);
        }
        let mut guard = self.storage.lock().await;
        if guard.is_none() {
            return Err(SessionError::Closed);
        }
        let committed = self.commit_locked(&mut guard, batch);
        drop(guard);
        match committed {
            Ok(outcome) => Ok(outcome),
            Err(error) => Err(self.fail_session(error).await),
        }
    }

    /// 世界印章（当前已提交的最后一版）。决策区拿它当乐观并发的前置条件。
    ///
    /// 读它也走存储锁：印章与「读到的记录」必须出自同一版世界，否则决策区的比较就是假的。
    pub(crate) async fn world(&self) -> Result<WorldStamp, SessionError> {
        let guard = self.storage.lock().await;
        let storage = guard.as_ref().ok_or(SessionError::Closed)?;
        Ok(WorldStamp::of(storage))
    }

    /// 会话级世界印章（`#160` E 收尾）：只追踪「这条会话被碰过没有」，跨会话的提交不作废
    /// 它 —— 多会话并发时全库印章会把彼此的重试预算烧光。读它同样走存储锁。
    pub(crate) async fn conversation_world(
        &self,
        conversation: Id,
    ) -> Result<ConversationStamp, SessionError> {
        let guard = self.storage.lock().await;
        let storage = guard.as_ref().ok_or(SessionError::Closed)?;
        Ok(ConversationStamp::of(storage, conversation))
    }

    /// **决策区**（spec §4 「decisions stay serialized on the line while their storage overlaps」/
    /// §5.4；A2 #135 的偏离在 #159 第 4 条收口）。
    ///
    /// 两段：
    ///
    /// 1. `decide` 在写线**外**跑 —— 它可以 await 外部世界（慢审批 / 子任务 / 网络），
    ///    期间别的提交（abort、另一轮次的状态推进）照常落库，不被挡；
    /// 2. `Decision::apply` 在写线**内**跑一次：先比对 [`WorldStamp`]，不相等就整条作废
    ///    （[`Applied::Retry`]，一个字都不写）；相等时把「检查前置条件 + 应用决策」做成
    ///    **一次**提交。
    ///
    /// `key` 是决策区的名字（哪一处决策），随 [`Applied::Retry`] 带回做诊断 —— 本库**不**做按 key
    /// 的细粒度 gate：理由见 [`WorldStamp`]。
    pub(crate) async fn commit_with<T, F, Fut>(
        &self,
        key: &str,
        decide: Fut,
    ) -> Result<Applied<T>, SessionError>
    where
        Fut: std::future::Future<Output = Result<Decision<T, F>, SessionError>>,
        F: FnOnce(&mut Storage) -> Result<(Vec<StorageWrite>, T), SessionError>,
    {
        // ① 锁外：决策（可 await 外部世界）。
        let decision = decide.await?;
        // ② 锁内：验世界 → 应用 → 一次落库 + 发布（与 `commit` 同一条路径）。
        let mut guard = self.storage.lock().await;
        let current = match guard.as_ref() {
            Some(storage) => WorldStamp::of(storage),
            None => return Err(SessionError::Closed),
        };
        if current != decision.based_on {
            return Ok(Applied::Retry {
                key: key.to_string(),
                based_on: decision.based_on,
                current,
            });
        }
        let (writes, value) = match guard.as_mut() {
            Some(storage) => (decision.apply)(storage)?,
            None => return Err(SessionError::Closed),
        };
        if writes.is_empty() {
            return Ok(Applied::Committed {
                value,
                outcome: CommitOutcome {
                    stored: 0,
                    refused: None,
                    publication: None,
                },
            });
        }
        let committed = self.commit_locked(&mut guard, writes);
        drop(guard);
        match committed {
            Ok(outcome) => Ok(Applied::Committed { value, outcome }),
            Err(error) => Err(self.fail_session(error).await),
        }
    }

    /// 把一批写交给**当前持锁的**存储，并发布。锁由调用方持有；失败时把存储从 `guard` 里
    /// **取走并关掉**（存储失败会把会话关掉，上游同一语义）。
    fn commit_locked(
        &self,
        guard: &mut tokio::sync::MutexGuard<'_, Option<Storage>>,
        batch: Vec<StorageWrite>,
    ) -> Result<CommitOutcome, SessionError> {
        let committed = {
            let storage = guard.as_mut().ok_or(SessionError::Closed)?;
            storage.commit(&[batch], |_, _| {})
        };
        let result = match committed {
            Ok(result) => result,
            Err(error) => {
                let storage = guard.take();
                if let Some(mut storage) = storage {
                    let _ = storage.close();
                }
                return Err(SessionError::Storage(error));
            }
        };
        match result.batches.first() {
            None => Ok(CommitOutcome {
                stored: result.stored,
                refused: result.refused,
                publication: None,
            }),
            Some(batch) => {
                let publication = publication_of(batch)?;
                // 在释放锁之前发布：提交是串行的， 发布的顺序就是落库的顺序。
                self.observers.publish(&publication, &Context::new());
                Ok(CommitOutcome {
                    stored: result.stored,
                    refused: result.refused,
                    publication: Some(publication),
                })
            }
        }
    }

    /// 存储失败后的收场：结束观察者 + 写 settle 点。**调用方必须先放掉存储锁**，
    /// 否则 `settle` 会撞锁（本函数自己不再摸存储）。
    async fn fail_session(&self, error: SessionError) -> SessionError {
        if let SessionError::Storage(ref error) = error {
            self.end_all(&WatchEnd::Failed {
                error: error.to_string(),
            });
            self.settle(SessionEnd::Failed {
                error: error.to_string(),
            })
            .await;
        }
        error
    }

    /// 关会话：密封入场、等**在飞的提交走完**、然后关存储。幂等。
    pub async fn close(&self) -> Result<(), SessionError> {
        let mut guard = self.storage.lock().await;
        let Some(mut storage) = guard.take() else {
            // 已经关过（或已经失败收场）：第二次 `close()` 返回 `Ok`。
            return Ok(());
        };
        drop(guard);
        match storage.close() {
            Ok(()) => {
                self.end_all(&WatchEnd::Ended);
                self.settle(SessionEnd::Closed).await;
                Ok(())
            }
            Err(error) => {
                self.end_all(&WatchEnd::Failed {
                    error: error.to_string(),
                });
                self.settle(SessionEnd::Failed {
                    error: error.to_string(),
                })
                .await;
                Err(SessionError::Storage(error))
            }
        }
    }

    /// 等它关。**一个 settle 点**，不是 watch 通道：`SessionEnd` 只出现一次。
    pub async fn closed(&self) -> SessionEnd {
        loop {
            // 先登记再查：`notify_waiters` 只叫已经等着的，漏掉这一下就会永远等下去。
            let notified = self.settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(end) = self.end.lock().await.clone() {
                return end;
            }
            notified.await;
        }
    }

    /// 一份文档的当前值（`materialize(Current)`）。退役的、不存在的都是 `None`。
    pub async fn snapshot(&self, id: Id) -> Result<Option<StoredDocument>, SessionError> {
        let guard = self.storage.lock().await;
        let storage = guard.as_ref().ok_or(SessionError::Closed)?;
        Ok(storage.materialize(id, DocumentPoint::Current)?)
    }

    /// 取一个新的记录 id（entry / task / submission / document / revision 共用同一个命名空间，
    /// 且删记录也不回收）。
    ///
    /// **不落盘**：id 跟着下一次 [`commit`](Self::commit) 一起推上 `durable_metadata.next_id`；
    /// 只取号不提交不会消耗任何东西（分配器只增不减，铸了不用也没事）。调用方拿它当
    /// 「候选 id」交给会 get-or-create 的语义 API（`session::commands::resolve_live_document`），
    /// 由那边避开已被占用的候选或直接用它新建 —— 调用方**不许**自己拼算术 id（#159 评审：
    /// 算术保留的两条 id 会在两条会话先后受理时相撞）。
    ///
    /// 这是 `Session` 的第七个方法（#159 fixspec 加）。
    pub async fn mint_id(&self) -> Result<Id, SessionError> {
        let mut guard = self.storage.lock().await;
        let storage = guard.as_mut().ok_or(SessionError::Closed)?;
        storage.mint_id().map_err(SessionError::from)
    }

    /// 建一条新会话（写命令）。和 [`commit`](Self::commit) 走同一把写锁、同一个事务、
    /// 同一份 publication —— 落库后立刻经 `ObserverRegistry` 广播，别的客户端才看得见。
    ///
    /// 入参 `config` 是端点层拼好的一整份会话配置（名字 / 模型 / 各类设置），键名由 wire
    /// 契约决定，durable 不认识也不解释。durable 只做三件语义事：铸会话 id、把 `name`
    /// 合进 session 作用域的 `qrd3wh.sessions.names`（那份文档是单例，见
    /// [`session_document`]）、广播。配置其余字段没有读者，不写进库；201 回包原样带回去。
    /// 这样 `Session` 的签名不携带任何产品词（判据 3 的词表基线只减不增），也不反向依赖
    /// 端点层的请求类型。
    ///
    /// 这是 `Session` 的第六个方法。#42 前这里只有五个，端点层为了绕开判据开过第二条
    /// 裸 `Storage` 写通道，结果建会话不广播帧 —— 判据迁就架构的反例，见 `docs/decisions.md`。
    pub async fn create_conversation(
        &self,
        config: serde_json::Value,
    ) -> Result<serde_json::Value, SessionError> {
        use serde_json::{json, Value};

        let mut guard = self.storage.lock().await;
        let storage = guard.as_mut().ok_or(SessionError::Closed)?;
        let id = storage.mint_id()?;
        let name = config.get("name").cloned().unwrap_or(json!(""));

        // `qrd3wh.sessions` 是 session 作用域的单例：第二、第三条会话都合并进同一份文档，
        // 绝不再次 DocumentCreate（地址唯一，第二次会被 storage 拒绝）。本次只补 names 的
        // 一个新键，不改 pins/archived 等别人管的字段；config 没有任何读者，不再写进去。
        let template = config.get("template").cloned().unwrap_or(Value::Null);
        // #72：names 与 templates 住在同一份单例文档，必须一次读改写；
        // 分两次 merge 第二次会撞地址（docs/pitfalls.md 的 DocumentCreate 坑）。
        let (document_id, existing) = session_document::session_scope_document(storage, "qrd3wh.sessions")?;
        let mut document = existing.unwrap_or_else(|| json!({}));
        if !document.is_object() {
            document = json!({});
        }
        let mut names = document.get("names").cloned().unwrap_or_else(|| json!({}));
        if !names.is_object() {
            names = json!({});
        }
        names[id.to_string()] = name;
        document["names"] = names;
        let mut templates = document.get("templates").cloned().unwrap_or_else(|| json!({}));
        if !templates.is_object() {
            templates = json!({});
        }
        templates[id.to_string()] = template;
        document["templates"] = templates;
        let mut document_writes = session_document::upsert_session_document(storage, "qrd3wh.sessions", document_id, document)?;
        let mut writes = vec![StorageWrite::Conversation(json!({ "id": id }))];
        // #83 / #172：建会话时的配置落在 conversation 作用域的 `pi.agent` 文档。
        // `machine` / `cwd` 必须在这里落库 —— 工具执行面（`SessionMaterials`）与
        // `GET /v1/sessions` 都从这一份读；只回在 201 响应里等于没保存。
        let mut agent_content = serde_json::Map::new();
        for key in [
            "model",
            "thinkingLevel",
            "thinkingLevels",
            "skills",
            "extensions",
            "readOnly",
            "instructions",
            "compaction",
            "machine",
            "cwd",
        ] {
            let Some(value) = config.get(key).filter(|value| !value.is_null()) else {
                continue;
            };
            if value.as_array().is_some_and(|items| items.is_empty()) {
                continue;
            }
            if value.as_str().is_some_and(str::is_empty) {
                continue;
            }
            agent_content.insert(key.to_string(), value.clone());
        }
        if !agent_content.is_empty() {
            let agent_id = storage.mint_id()?;
            writes.push(StorageWrite::DocumentCreate {
                id: agent_id,
                record: json!({
                    "id": agent_id,
                    "kind": "pi.agent",
                    "scope": { "kind": "conversation", "conversationId": id },
                    "history": "latest", "fork": "current",
                }),
                content: crate::DocumentContent::Base {
                    version: 1,
                    value: Value::Object(agent_content),
                },
            });
        }
        writes.append(&mut document_writes);
        let committed = storage.commit(&[writes], |_, _| {})?;
        if let Some(refusal) = committed.refused {
            return Err(SessionError::Shape(format!("create refused: {refusal}")));
        }
        let Some(batch) = committed.batches.first() else {
            return Err(SessionError::Shape("create stored no batch".to_string()));
        };
        let publication = publication_of(batch)?;
        // 在释放锁之前发布：提交是串行的，发布顺序就是落库顺序。
        self.observers.publish(&publication, &Context::new());
        drop(guard);
        let mut result = config;
        result["id"] = json!(id);
        Ok(result)
    }

    /// 一条 entry 与它落库时的 `seq`。
    pub async fn get_entry(&self, id: Id) -> Result<Option<(EntryRecord, Seq)>, SessionError> {
        let guard = self.storage.lock().await;
        let storage = guard.as_ref().ok_or(SessionError::Closed)?;
        let Some((record, seq)) = storage.entry(id)? else {
            return Ok(None);
        };
        let record: EntryRecord = serde_json::from_value(record)
            .map_err(|error| SessionError::Shape(format!("entry {id}: {error}")))?;
        Ok(Some((record, seq)))
    }

    fn end_all(&self, end: &WatchEnd) {
        self.observers.end_all(end);
    }

    /// 写 settle 点并叫醒在等的人。**只写一次**：最先到的那个定调。
    async fn settle(&self, end: SessionEnd) {
        let mut slot = self.end.lock().await;
        if slot.is_some() {
            return;
        }
        *slot = Some(end);
        drop(slot);
        self.settled.notify_waiters();
    }
}

/// 把「存进去的样子」翻成类型的 publication。
///
/// 记录是**从库里回来的**（不是提交时那份副本）：`document` 的 `createdAt` / `retiredAt` 是提交
/// 盖的章，delta 的 `value` 是重放出来的 —— 拿提交时的副本会漏掉这两样。
fn publication_of(batch: &StoredBatch) -> Result<CommitPublication, SessionError> {
    let mut changes = Vec::with_capacity(batch.changes.len());
    for change in &batch.changes {
        changes.push(match change {
            StoredChange::Conversation(record) => CommitChange::Conversation(typed(record, "conversation")?),
            StoredChange::Entry(record) => CommitChange::Entry(typed(record, "entry")?),
            StoredChange::Task(record) => CommitChange::Task(typed(record, "task")?),
            StoredChange::Submission(record) => CommitChange::Submission(typed(record, "submission")?),
            StoredChange::Document(change) => CommitChange::Document(match change {
                StoredDocumentChange::Change {
                    record,
                    conversation_id,
                    version,
                    value,
                    ops,
                } => DocumentCommitChange::Change {
                    record: typed(record, "document")?,
                    conversation_id: *conversation_id,
                    version: *version,
                    value: value.clone(),
                    ops: ops.clone(),
                },
                StoredDocumentChange::Retire {
                    record,
                    conversation_id,
                } => DocumentCommitChange::Retire {
                    record: typed(record, "document")?,
                    conversation_id: *conversation_id,
                },
                StoredDocumentChange::Copy {
                    record,
                    conversation_id,
                    source,
                } => DocumentCommitChange::Copy {
                    record: typed(record, "document")?,
                    conversation_id: *conversation_id,
                    source: *source,
                },
            }),
        });
    }
    Ok(CommitPublication::new(batch.seq, changes))
}

fn typed<T: serde::de::DeserializeOwned>(
    record: &serde_json::Value,
    what: &str,
) -> Result<T, SessionError> {
    serde_json::from_value(record.clone()).map_err(|error| {
        SessionError::Shape(format!("stored {what} record does not fit its type: {error}"))
    })
}

// ── 判据：决策区（#159 第 4 条） ─────────────────────────────────────────────
//
// `commit_with` 是 `pub(crate)`（公开面判据 `tests/session.rs` 只认那七条），所以决策区的
// 单元判据放在这里；调度器层面的判据在 `tests/commit_with.rs`。
#[cfg(test)]
mod decision_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    static NEXT_DB: AtomicU64 = AtomicU64::new(0);

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "nous-s159d-unit-{tag}-{}-{}.sqlite",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::SeqCst)
        ));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        path
    }

    fn conversation(id: i64) -> StorageWrite {
        StorageWrite::Conversation(json!({ "id": id }))
    }

    fn user_entry(id: i64, conversation_id: i64) -> StorageWrite {
        StorageWrite::Entry(json!({
            "id": id,
            "conversationId": conversation_id,
            "kind": "pi.user",
            "model": [{ "role": "user", "content": "hi", "timestamp": 1 }],
        }))
    }

    /// **判据 1**：决策（慢审批）在写线外跑 —— 它挂着的时候，同一条会话的提交不被挡。
    ///
    /// 反例（这就是红）：决策与提交共用一把锁、决策拿着锁等外部世界 —— `commit` 会一直等到
    /// 决策算完。这里的断言是「提交先完成，决策后拿到 `Retry`」。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s159d_a_suspended_decision_does_not_block_a_commit() {
        let session = Arc::new(Session::open(temp_db("slow")).expect("打开库"));
        session
            .commit(vec![conversation(1)], CommitOptions::default())
            .await
            .expect("建会话");

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let committed = Arc::new(tokio::sync::Notify::new());

        let deciding = session.clone();
        let commit_done = committed.clone();
        let decision = async move {
            // 决策读世界：印章 + 决策依据（这里只记印章）。
            let based_on = deciding.world().await.expect("取印章");
            entered_tx.send(()).expect("报进入");
            // 「慢审批」：等外部世界。**不持锁**。
            release_rx.await.expect("等放行");
            deciding
                .commit_with("test:slow", async move {
                    Ok(Decision::new(based_on, |_storage: &mut Storage| {
                        Ok((vec![user_entry(900, 1)], ()))
                    }))
                })
                .await
                .expect("决策区")
        };

        let committing = session.clone();
        let commit = async move {
            entered_rx.await.expect("等决策进入");
            let outcome = committing
                .commit(vec![user_entry(901, 1)], CommitOptions::default())
                .await
                .expect("提交不被决策挡");
            commit_done.notify_one();
            // 提交落了之后才放行决策（判据看的是「决策作废」）。
            release_tx.send(()).expect("放行决策");
            outcome
        };

        let (applied, outcome) = tokio::join!(decision, commit);
        assert_eq!(outcome.stored, 1, "提交真的落库了");
        match applied {
            Applied::Retry {
                key,
                based_on,
                current,
            } => {
                assert_eq!(key, "test:slow");
                assert!(current > based_on, "世界确实往前走了：{based_on:?} → {current:?}");
            }
            Applied::Committed { .. } => panic!("世界已经变了，决策必须整条作废（Retry）"),
        }
        // **不半提交**：决策那条 entry 不在库里，先完成的那条在。
        assert!(
            session.get_entry(901).await.expect("读 entry").is_some(),
            "先完成的提交在库里"
        );
        assert!(
            session.get_entry(900).await.expect("读 entry").is_none(),
            "作废的决策一个写都没落"
        );
    }

    /// **判据 2**：两个并发决策基于同一版世界 —— 恰好一条生效，另一条明确拿到 `Retry`，
    /// 库里不会出现互相覆盖的半决策。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn s159d_two_decisions_on_one_world_commit_exactly_once() {
        let session = Arc::new(Session::open(temp_db("twice")).expect("打开库"));
        session
            .commit(vec![conversation(1)], CommitOptions::default())
            .await
            .expect("建会话");
        // 两条决策都基于**同一版**世界。
        let world = session.world().await.expect("取印章");
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel::<i64>(2);

        let decide = |entry: i64, release: Arc<tokio::sync::Notify>| {
            let session = session.clone();
            let entered_tx = entered_tx.clone();
            async move {
                entered_tx.send(entry).await.expect("报进入");
                // 两条都读到同一版世界、都还没提交，等主线程一起放行。
                release.notified().await;
                session
                    .commit_with("test:gate", async move {
                        Ok(Decision::new(world, move |_storage: &mut Storage| {
                            Ok((vec![user_entry(entry, 1)], entry))
                        }))
                    })
                    .await
                    .expect("决策区")
            }
        };

        let release_a = Arc::new(tokio::sync::Notify::new());
        let release_b = Arc::new(tokio::sync::Notify::new());
        let first = decide(910, release_a.clone());
        let second = decide(911, release_b.clone());
        let both = async { tokio::join!(first, second) };
        tokio::pin!(both);
        let mut entered = 0;
        while entered < 2 {
            tokio::select! {
                _ = entered_rx.recv() => entered += 1,
                out = &mut both => panic!("两条决策都该先挂住等放行，结果提前返回：{out:?}"),
            }
        }
        release_a.notify_one();
        release_b.notify_one();
        let (a, b) = both.await;

        let committed = [&a, &b].iter().filter(|applied| applied.committed()).count();
        let retried = [&a, &b]
            .iter()
            .filter(|applied| matches!(applied, Applied::Retry { .. }))
            .count();
        assert_eq!(committed, 1, "恰好一条决策生效");
        assert_eq!(retried, 1, "另一条明确拿到 Retry（不是覆盖）");
        let stored = usize::from(session.get_entry(910).await.expect("读").is_some())
            + usize::from(session.get_entry(911).await.expect("读").is_some());
        assert_eq!(stored, 1, "库里只有一条 entry，没有半决策");
        let after = session.world().await.expect("印章");
        assert!(after > world, "世界只前进了一格（一次提交）");
    }

    /// **判据 3**：决策的写**要么全落要么全不落** —— 批里有一条被拒，整批不落。
    #[tokio::test]
    async fn s159d_a_decision_never_lands_half_of_its_batch() {
        let session = Arc::new(Session::open(temp_db("atomic")).expect("打开库"));
        session
            .commit(vec![conversation(1)], CommitOptions::default())
            .await
            .expect("建会话");
        let based_on = session.world().await.expect("取印章");
        let applied = session
            .commit_with("test:atomic", async move {
                Ok(Decision::new(based_on, |_storage: &mut Storage| {
                    // 同一批里：一个合法的新会话 + 一个撞已有会话 id 的写（被拒）。
                    Ok((vec![conversation(7), conversation(1)], ()))
                }))
            })
            .await
            .expect("决策区");
        let Applied::Committed { outcome, .. } = applied else {
            panic!("世界没变，决策应当落库（被拒也是落库的回执）");
        };
        assert!(outcome.refused.is_some(), "批里有一条被拒");
        assert_eq!(outcome.stored, 0, "整批一段都没落");
        let guard = session.storage.lock().await;
        let storage = guard.as_ref().expect("存储还在");
        assert!(
            storage.conversation(7).expect("读会话").is_none(),
            "合法的那条也没落（不半提交）"
        );
    }
}
