//! 多库调用上下文（#176）：这次扩展工具调用属于哪个库。
//!
//! ## 为什么需要它
//!
//! 扩展运行时**全局一份**（子进程不按库乘进程），但它写回审计 / `pi.ext` 提交时要落到
//! **调用方所在的那个库**的 `Session::commit`。会话 id 在每个库里各自从 1 起（`root=1`），
//! 光凭 `conversation` 无法跨库区分 —— 所以「这条调用属于哪个库」必须由调用链带下来。
//!
//! ## 怎么带
//!
//! 生产工具调用是**同步**的（`Runtime::call_tool_resumed` 一路阻塞到扩展回帧、`Session::commit`
//! 用 `block_on` 桥接，中途没有 `.await`）。因此一次调用在**一个线程**上跑完，用 thread-local
//! 携带库 id 是安全的：两个库的并发调用各在各自线程上，互不串。
//!
//! 入口是 [`Runtime::call_tool_resumed_in_db`](crate::runtime::Runtime::call_tool_resumed_in_db)，
//! 它用 [`with_database`] 把库 id 圈进整段调用；宿主的 `SessionSinkFactory`（`nous-sessions`
//! 的 `SessionSinks`）在选提交线时读 [`current_database`]。旧的 `call_tool_resumed`（不带库）
//! 不设上下文，选提交线时回落到 factory 的默认库 —— 老调用一字不改，行为同单库。

use std::cell::RefCell;

thread_local! {
    static CURRENT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// 当前线程正在跑的扩展调用属于哪个库（`None` = 没设 / 老调用）。
pub fn current_database() -> Option<String> {
    CURRENT.with(|current| current.borrow().clone())
}

/// 在 `db` 上下文里同步跑 `f`，退出时恢复外层值（支持嵌套）。
pub fn with_database<R>(db: Option<&str>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|current| *current.borrow_mut() = self.0.take());
        }
    }
    let previous = CURRENT.with(|current| current.replace(db.map(str::to_string)));
    let _restore = Restore(previous);
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_round_trips_and_restores() {
        assert_eq!(current_database(), None);
        with_database(Some("work"), || {
            assert_eq!(current_database().as_deref(), Some("work"));
            with_database(Some("default"), || {
                assert_eq!(current_database().as_deref(), Some("default"));
            });
            assert_eq!(current_database().as_deref(), Some("work"));
        });
        assert_eq!(current_database(), None);
    }
}
