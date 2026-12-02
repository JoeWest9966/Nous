//! 宿主钟（应用层）。
//!
//! 扩展状态里出现的 `now` **必须**来自这里注入的 [`Clock`]，不许在扩展或宿主里直接读
//! `SystemTime`（C2 #145：`Snapshot.now` 是注入的 Harness 钟）。判据在
//! `crates/Library/ExtendProbe/src/cases_state.rs`：换一个 `ManualClock`，帧里的
//! `snapshot.now` 只跟着它走、不跟进程时钟走。
//!
//! 真相层（`pi-durable`）不读时钟；这个实现住在应用层，只给「真的要跑」的宿主用。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use pi_durable::harness::clock::Clock;

/// 生产宿主用的真实钟：墙上毫秒。
#[derive(Debug, Default)]
pub struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0)
    }

    async fn wait_until(&self, at_ms: u64) {
        // Extend 宿主不用 `wait_until`（只有 `now_ms` 进 Snapshot）。这里给一个不依赖
        // tokio 的最小实现，避免给应用层平白加一条 async 运行时依赖。
        while self.now_ms() < at_ms {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
