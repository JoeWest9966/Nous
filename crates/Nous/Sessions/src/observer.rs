//! `CommitObserver` 适配：把 `pi-durable` 的同步回调接成 SSE 扇出。
//!
//! `advance` 是**同步**契约（`session/publish.rs`）：不许 await、不许回调 Session、不许抛。
//! 所以这里只做三件事：投影（纯函数，见 [`crate::project`]）、`broadcast::send`（不阻塞），
//! 以及 run 离场时同步补读一帧快照（`#170`，见 [`publish_run_exit_snapshots`]）。
//! 投影失败时**不发帧**并记一条 stderr —— 观察者没有错误通道，把库里的 bug 变成「静默断流」
//! 比「少一帧 + 一条日志」更难查；但 panic 会冒到提交调用方，也不能选。
//!
//! ## 为什么不持 `AppState`
//!
//! 这个适配器只需要三样东西：一条提交公开、一条扇出通道、一个只读源。持整个宿主会让它跟着
//! `AppState` 的每个字段一起搬家 —— 而它本来只认 [`Hub`]。

use std::sync::Arc;

use pi_durable::harness::project::run_left;
use pi_durable::session::publish::{CommitObserver, CommitPublication, Context, WatchEnd};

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
            publish_run_exit_snapshots(&self.hub, self.source.as_ref(), publication)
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

/// run 离场的那次提交，在同一条连接上补推一帧 `snapshot`（`#170`）。
///
/// 为什么是快照而不是新事件族：`snapshot` 是**替换基线**，客户端（含老客户端）本来就
/// 会处理它 —— 重连第一帧就是它；`wire.md` 不用新增事件，Desk 也不用等新版本才能收场。
/// 帧序在这次提交自己的帧之后：先增量后基线，客户端看到的顺序不变。
///
/// 为什么可以在这里同步读库：`advance` 在**存储锁内、sqlite 提交之后**被调
/// （`session/mod.rs`：「在释放锁之前发布」）—— 读到的一定是刚结算完的世界，切点就是
/// 这次提交；`ImportedSource` 每次新开只读连接，不碰写路径。代价是提交串行多等一次
/// 快照读（每轮一次，毫秒级），换来客户端不用再靠 60 秒超时重连续场。
pub fn publish_run_exit_snapshots(
    hub: &Hub,
    source: &dyn SessionSource,
    publication: &CommitPublication,
) -> crate::error::Result<()> {
    let mut done: Vec<i64> = Vec::new();
    for change in &publication.changes {
        let left = run_left(change)
            .map_err(|error| crate::error::SessionError::Internal(format!("run projection: {error}")))?;
        if !left {
            continue;
        }
        let Some(session) = project::session_of(change) else {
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

fn tracing_error(message: &str) {
    // 不引 `tracing` 依赖：一条 stderr 足够，且不把观测栈带进传输层。
    eprintln!("nous-sessions: publication projection failed: {message}");
}
