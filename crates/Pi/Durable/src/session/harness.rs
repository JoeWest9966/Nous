//! Harness 的**唤醒宿主契约**（spec §5.6「Wakeups」，票 #138 / B1）。
//!
//! 上游 `Harness` 是整套任务机器的门面；本库的调度器还不存在（A2 #135），所以这里先落
//! **只有睡眠与唤醒**的那条接缝：一个 [`Harness`] 包着 [`TaskHost`] 与这条会话的钟，回答
//! 宿主两个问题 ——
//!
//! 1. **现在要不要进程**：[`Harness::wake`] 给出 [`Wake`]（`active` 有活能跑或在跑；`at` 最早
//!    睡眠点）。
//! 2. **没有 `onWake` 时该上哪个定时器**：[`Harness::next_alarm`] 给出最早的睡眠点；宿主按它
//!    上一只只为了「到点把睡眠任务叫起来」的定时器。
//!
//! ## 可驱逐宿主：`onWake`（这是本票要留的接缝）
//!
//! 当 [`HarnessOptions::on_wake`] 给了回调，Harness **自己不上定时器**（[`Harness::next_alarm`]
//! 恒为 `None`），而是在 `wake()` 变化时把值告诉宿主；宿主自己保持 alarm，到点调
//! [`Harness::resume`]。于是进程可以被驱逐 / 休眠，醒来由宿主的 alarm 驱动。这正是 Cloudflare
//! Durable Object 那类宿主的形态（README「Sleeping and Waking Up」）。
//!
//! ## 恢复心跳
//!
//! 有工作在跑时，宿主的心跳不能晚于最早睡眠点 —— 否则一个还在跑的任务会跟着进程一起被回收。
//! 那条算法是纯函数 [`wakeup_at`](crate::tasks::sleep::wakeup_at)（`min(now + heartbeat, at)`）。
//!
//! ## 边界
//!
//! signal 由 [`Harness::signal`]（B2 #139）在自己的 commit 里投递；不做工具 park（B3）。
//! `resume()` 把「到点的睡眠」与「signal-ready 的睡眠」列出来交给调度，
//! 真正的预留 / 跑 phase 是 A2 的事：本库没有调度循环，判据用 [`TaskHost::reserve`] 续跑。

use std::sync::{Arc, Mutex};

use crate::session::tasks::{TaskHost, TaskHostError};
use crate::tasks::signals::{SignalResult, SignalToken};
use crate::tasks::sleep::{due_sleeps, wake_of, Wake};
use crate::Id;

/// Harness 的宿主选项。上游 `HarnessOptions` 里与本票相关的那部分。
#[derive(Clone)]
pub struct HarnessOptions {
    /// 可驱逐宿主：Harness 不上定时器，改在 `wake()` 变化时回调它。`None` = 普通宿主，
    /// Harness 按最早睡眠点上定时器。
    pub on_wake: Option<Arc<dyn Fn(Wake) + Send + Sync>>,
    /// 只读 Harness：永远不需要进程（`wake()` 恒 inactive、`onWalk` 从不触发）。
    pub read_only: bool,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            on_wake: None,
            read_only: false,
        }
    }
}

impl std::fmt::Debug for HarnessOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessOptions")
            .field("on_wake", &self.on_wake.is_some())
            .field("read_only", &self.read_only)
            .finish()
    }
}

impl HarnessOptions {
    /// 普通宿主：没有 `onWake`，Harness 自己上定时器。
    pub fn polling() -> Self {
        Self::default()
    }

    /// 可驱逐宿主：给一个 `onWake` 回调，Harness 不上定时器。
    pub fn evictable(on_wake: impl Fn(Wake) + Send + Sync + 'static) -> Self {
        Self {
            on_wake: Some(Arc::new(on_wake)),
            read_only: false,
        }
    }

    /// 只读 Harness。
    pub fn read_only() -> Self {
        Self {
            on_wake: None,
            read_only: true,
        }
    }
}

/// 唤醒驱动：`TaskHost` + 这条会话的钟 + 宿主选项。见模块文档。
pub struct Harness {
    host: Arc<TaskHost>,
    options: HarnessOptions,
    /// 上一次交给 `onWake` 的值：没变就不重复回调（上游 `#lastWake`）。
    last_wake: Mutex<Option<Wake>>,
}

impl Harness {
    pub fn new(host: Arc<TaskHost>, options: HarnessOptions) -> Self {
        Self {
            host,
            options,
            last_wake: Mutex::new(None),
        }
    }

    /// 方便的构造：普通宿主（Harness 上定时器）。
    pub fn polling(host: Arc<TaskHost>) -> Self {
        Self::new(host, HarnessOptions::polling())
    }

    /// 方便的构造：可驱逐宿主（Harness 不上定时器，变化走回调）。
    pub fn evictable(host: Arc<TaskHost>, on_wake: impl Fn(Wake) + Send + Sync + 'static) -> Self {
        Self::new(host, HarnessOptions::evictable(on_wake))
    }

    /// 有没有挂 `onWake`。`true` 时 [`next_alarm`](Self::next_alarm) 恒 `None`。
    pub fn has_on_wake(&self) -> bool {
        self.options.on_wake.is_some()
    }

    pub fn host(&self) -> &Arc<TaskHost> {
        &self.host
    }

    /// 现在这条会话的唤醒点（上游 `Harness.wake()`）。只读 Harness 恒 inactive。
    pub async fn wake(&self) -> Result<Wake, TaskHostError> {
        if self.options.read_only {
            return Ok(Wake::INACTIVE);
        }
        let live = self.host.live().await?;
        Ok(wake_of(&live, self.host.now_ms().max(0) as u64))
    }

    /// 重算 `wake()`，值有变化且挂了 `onWake` 就回调宿主。`open` 之后、任何可能让会话从
    /// idle 变 active 的调用（submit / signal / resume 等）之后都该调它。返回当前值。
    ///
    /// 上游在微任务里回调、不等待、抛错只报告；本库同步调用（回调应是轻量的「写 alarm」）。
    pub async fn refresh(&self) -> Result<Wake, TaskHostError> {
        let wake = self.wake().await?;
        let changed = {
            let mut last = self.last_wake.lock().expect("last_wake poisoned");
            if last.as_ref() == Some(&wake) {
                false
            } else {
                *last = Some(wake);
                true
            }
        };
        if changed {
            if let Some(on_wake) = &self.options.on_wake {
                on_wake(wake);
            }
        }
        Ok(wake)
    }

    /// 没有 `onWake` 时，Harness 该上的定时器指向什么时候：最早睡眠点（`wake().at`）。
    /// 挂了 `onWake` 就**不上定时器**，恒 `None` —— 这是「可驱逐宿主」的机器判据。
    pub async fn next_alarm(&self) -> Result<Option<u64>, TaskHostError> {
        if self.has_on_wake() || self.options.read_only {
            return Ok(None);
        }
        Ok(self.wake().await?.at)
    }

    /// 已经到点的睡眠任务 id（升序）。`resume()` 交给调度去预留的就是这批。
    pub async fn due_sleeps(&self) -> Result<Vec<Id>, TaskHostError> {
        let live = self.host.live().await?;
        Ok(due_sleeps(&live, self.host.now_ms().max(0) as u64))
    }

    /// **`Harness.signal()`**：在它自己的 commit 里把一个值投给一条活任务（spec §5.7），
    /// 解析出 [`SignalResult`] 的五个值之一。**不检查谁在发** —— 宿主负责鉴权。
    ///
    /// 投递可能让一条只等 signal 的睡眠变得可跑，所以随后刷新 `wake()`（挂了 `onWake`
    /// 就通知宿主）；这也是 spec「`signal()` … can make an idle Session active」那条。
    pub async fn signal(
        &self,
        task_id: Id,
        token: &SignalToken,
        key: &str,
        value: serde_json::Value,
    ) -> Result<SignalResult, TaskHostError> {
        let result = self.host.signal(task_id, token, key, value).await?;
        self.refresh().await?;
        Ok(result)
    }

    /// **按名字投递**（#160 C）：token 从 `TaskHost` 接的 signal 注册表解析 —— 名字 / 版本 /
    /// schema / `migrate` / 归属只有那一个来源。名字没注册 → `no_definition`（不是 `not_found`）。
    pub async fn signal_named(
        &self,
        task_id: Id,
        name: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<SignalResult, TaskHostError> {
        let result = self.host.signal_named(task_id, name, key, value).await?;
        self.refresh().await?;
        Ok(result)
    }

    /// **按名字 `readSignal()`**（#160 C）。只读：不改 `wake()`。
    pub async fn read_signal_named(
        &self,
        task_id: Id,
        name: &str,
        key: &str,
    ) -> Result<Option<crate::tasks::signals::SignalState>, TaskHostError> {
        self.host.read_signal_named(task_id, name, key).await
    }

    /// 宿主 alarm 到点 / 收到唤醒：把到点的睡眠列出来（调度据此让它们可跑），并刷新 `wake()`
    /// 通知宿主。幂等。真正的 phase 续跑由 [`TaskHost::reserve`] 完成（A2 调度器接管）。
    pub async fn resume(&self) -> Result<Vec<Id>, TaskHostError> {
        let due = self.due_sleeps().await?;
        self.refresh().await?;
        Ok(due)
    }

    /// 等最早一个睡眠点到点（走注入钟的 `wait_until`），然后 [`resume`](Self::resume)。
    /// 没有睡眠点就立即返回。**只在没有 `onWake` 时该被调用** —— 可驱逐宿主自己等。
    pub async fn wait_for_due(&self) -> Result<Vec<Id>, TaskHostError> {
        if let Some(at) = self.next_alarm().await? {
            self.host.clock().wait_until(at).await;
        }
        self.resume().await
    }
}

#[cfg(test)]
mod tests {
    // 驱动本身要真库，判据在 tests/tasks_sleep.rs；这里只放纯逻辑的构造面自检。
    use super::*;

    #[test]
    fn evictable_options_expose_an_on_wake_and_polling_does_not() {
        let polling = HarnessOptions::polling();
        assert!(polling.on_wake.is_none());
        assert!(!polling.read_only);
        let evictable = HarnessOptions::evictable(|_wake| {});
        assert!(evictable.on_wake.is_some());
    }
}
