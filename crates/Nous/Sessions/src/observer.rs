//! `CommitObserver` 适配：把 `pi-durable` 的同步回调接成 SSE 扇出。
//!
//! `advance` 是**同步**契约（`session/publish.rs`）：不许 await、不许回调 Session、不许抛。
//! 所以这里只做三件事：投影（纯函数，见 [`crate::project`]）、`broadcast::send`（不阻塞），
//! 以及「基线变了但没有对应事件」时同步补读一帧快照（`#170` 的 run 离场 +
//! [`publish_baseline_snapshots`] 的轮内 run / task / inbox 变化）。
//! 投影失败时**不发帧**并记一条 stderr —— 观察者没有错误通道，把库里的 bug 变成「静默断流」
//! 比「少一帧 + 一条日志」更难查；但 panic 会冒到提交调用方，也不能选。
//!
//! ## 为什么不持 `AppState`
//!
//! 这个适配器只需要三样东西：一条提交公开、一条扇出通道、一个只读源。持整个宿主会让它跟着
//! `AppState` 的每个字段一起搬家 —— 而它本来只认 [`Hub`]。

use std::sync::Arc;

use pi_durable::harness::project::{inbox_changed, run_left, run_written};
use pi_durable::session::publish::{
    CommitChange, CommitObserver, CommitPublication, Context, WatchEnd,
};

use crate::hub::Hub;
use crate::project;
use crate::source::SessionSource;

pub struct SessionObserver {
    hub: Arc<Hub>,
    /// run 离场补帧要现读一份快照（`#170`）。只读：`ImportedSource` 每次新开只读连接，
    /// 不碰写路径，也不回调 Session。
    source: Arc<dyn SessionSource>,
}

impl SessionObserver {
    pub fn new(hub: Arc<Hub>, source: Arc<dyn SessionSource>) -> Arc<Self> {
        Arc::new(Self { hub, source })
    }
}

impl CommitObserver for SessionObserver {
    fn advance(&self, publication: &CommitPublication, _context: &Context) {
        if let Err(error) = publish_publication(&self.hub, publication) {
            tracing_error(&error.to_string());
        }
        if let Err(error) =
            publish_baseline_snapshots(&self.hub, self.source.as_ref(), publication)
        {
            tracing_error(&error.to_string());
        }
    }

    fn end(&self, _end: &WatchEnd) {
        // 连接收尾在 `Session::close` 那边：SSE 的下游是客户端连接，不是观察者的生命周期。
        // 客户端会自己重连（第一帧 `snapshot` 就是为这个存在的）。
    }
}

/// 一份提交公开 → 零到多帧，逐条扔进对应会话的通道。
///
/// 一条改动属于哪个会话由 [`project::session_of`] 判；判不出来（比如 `Conversation`
/// 元数据）就跳过 —— `wire.md` 没有会话元数据帧。
pub fn publish_publication(
    hub: &Hub,
    publication: &CommitPublication,
) -> crate::error::Result<()> {
    for change in &publication.changes {
        let Some(session) = project::session_of(change) else {
            continue;
        };
        // #156：同一批里的每一帧都挂同一个 `seq` —— 客户端据此把帧挂回提交线。
        hub.publish_all_at(session, Some(publication.seq), project::of_change(change)?);
    }
    Ok(())
}

/// 「基线变了、但没有对应事件」的那次提交，在同一条连接上补推一帧 `snapshot`。
///
/// 三种来源（每一种都是 `#84` 真机缺的范围）：
/// - **run 离场**（`#170`）：这一轮跑完了，客户端不重连也能认收场；
/// - **run 写入 / 改写**（开轮、`inputs`、`afterRun`、`yield`）：订阅那帧快照是发送之前算的，
///   轮内没有别的帧会带 `run` / `tasks`，不补这一帧客户端整轮都看不到「停止范围」；
/// - **task / `pi.inbox` 变化**：task 只在失败终态发 `task_failed`，`abortRequested` 与
///   pending / running 都没有帧；inbox 的排队项（`onAbort: keep / withdraw`）同理。
///
/// 为什么是快照而不是新事件族：`snapshot` 是**替换基线**，客户端（含老客户端）本来就
/// 会处理它 —— 重连第一帧就是它；`wire.md` 不用新增事件，Desk 也不用等新版本才能收场。
/// 帧序在这次提交自己的帧之后：先增量后基线，客户端看到的顺序不变。
///
/// 为什么可以在这里同步读库：`advance` 在**存储锁内、sqlite 提交之后**被调
/// （`session/mod.rs`：「在释放锁之前发布」）—— 读到的一定是刚结算完的世界，切点就是
/// 这次提交；`ImportedSource` 每次新开只读连接，不碰写路径。代价是这类提交串行多等一次
/// 快照读（每轮 / 每次任务状态转换一次，毫秒级）—— 不是每条流式增量都补：消息增量本身
/// 有 `message_update` 帧，不会走到这里。
///
/// 同一次提交里几条改动都指向同一条会话时只补**一帧**（`done` 去重）。
pub fn publish_baseline_snapshots(
    hub: &Hub,
    source: &dyn SessionSource,
    publication: &CommitPublication,
) -> crate::error::Result<()> {
    let mut done: Vec<i64> = Vec::new();
    for change in &publication.changes {
        let baseline = needs_baseline(change)
            .map_err(|error| crate::error::SessionError::Internal(format!("baseline projection: {error}")))?;
        if !baseline {
            continue;
        }
        // `conversationId = 0` 的系统任务（如 `nous.dispatcher.tick`）不属于任何会话：
        // 快照读不出来，也不能把「session 0 不存在」每 5 秒刷进日志。
        let Some(session) = project::session_of(change).filter(|id| *id > 0) else {
            continue;
        };
        if done.contains(&session) {
            continue;
        }
        done.push(session);
        let frame = crate::snapshot::frame(source, session)?;
        hub.publish_at(session, frame.seq, frame.event);
    }
    Ok(())
}

/// 这条改动是否「没有自己的帧、但会改变客户端该看到的基线」。
fn needs_baseline(change: &CommitChange) -> Result<bool, pi_durable::harness::HarnessError> {
    // task 的每个状态转换（pending → running → sleeping → terminal / abortRequested）
    // 都只存在于快照的 `tasks[]` 里；`task_failed` 只覆盖「失败终态」那一种。
    if matches!(change, CommitChange::Task(_)) {
        return Ok(true);
    }
    if inbox_changed(change) {
        return Ok(true);
    }
    Ok(run_left(change)? || run_written(change)?)
}

fn tracing_error(message: &str) {
    // 不引 `tracing` 依赖：一条 stderr 足够，且不把观测栈带进传输层。
    eprintln!("nous-sessions: publication projection failed: {message}");
}
