//! 睡眠与宿主唤醒（spec §5.6，票 #138 / B1）。
//!
//! 这一层是**纯函数**：给定一批已提交的活任务记录与注入钟的当前值，算出 [`Wake`]（宿主该
//! 何时再拉起进程），以及哪些睡眠已经到点。它不碰库、不读 `SystemTime` —— 提交点与驱动在
//! [`crate::session::harness::Harness`] / [`crate::session::tasks::TaskHost`]。
//!
//! ## `Wake` 的两个字段（上游 `Harness.wake()`）
//!
//! - `active`：有任务**现在能跑或在跑**。B1 只认：`running`（在跑）、`pending`（能跑，是否被
//!   定义挡住是 A2 的注册表判断，这里按「能跑」算）、到点的 `sleeping`（`until <= now`）。
//! - `at`：**最早**一个尚未到点的睡眠 `until`。没有 `until` 的睡眠只等 signal（B2），既不
//!   让它 active 也不贡献 `at`。
//!
//! `waiting`（等别的任务）与 `completing`（hold 结局）都既不算 active、也不贡献 `at`。
//!
//! ## A2 会接管的地方
//!
//! 上游 `Harness.wake()` 从内存算，并把「被定义挡住的任务不算能跑」「对账 pass 也算工作」这些
//! 都算进去。本库没有调度器（A2 #135），这里从**已提交的记录**算一个忠实的子集；A2 落调度器
//! 后把内存视图接进来，语义不变、判据可复用。

use crate::types::TaskRecord;
use crate::Id;

use super::signals;
use super::state::{sleep_deadline, status, TaskStatus};

/// 宿主何时需要再拉起进程（上游 `Wake`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wake {
    /// 有任务现在能跑或在跑。
    pub active: bool,
    /// 最早一个尚未到点的睡眠 `until`（epoch ms）。没有就是 `None`。
    pub at: Option<u64>,
}

impl Wake {
    /// 没有工作、没有睡眠点时的值。只读 Harness 恒为它。
    pub const INACTIVE: Wake = Wake {
        active: false,
        at: None,
    };
}

/// 从一批活任务记录与当前钟值算 [`Wake`]。见模块文档。
pub fn wake_of(records: &[TaskRecord], now_ms: u64) -> Wake {
    let mut active = false;
    let mut at: Option<u64> = None;
    for record in records {
        match status(record) {
            Ok(TaskStatus::Running) | Ok(TaskStatus::Pending) => active = true,
            Ok(TaskStatus::Sleeping) => {
                // 列出的某个 key 上有未被消费的值 = 现在就能醒（active），不看 until。
                if signals::ready_signal(record).is_some() {
                    active = true;
                    continue;
                }
                match sleep_deadline(record) {
                    // 到点 = 能跑（active）；未到点 = 只是宿主的一个唤醒点（at）。
                    Some(until) if until <= now_ms => active = true,
                    Some(until) => at = Some(at.map_or(until, |earliest| earliest.min(until))),
                    // 只等 signal 且还没有值：既不 active，也不贡献 at。
                    None => {}
                }
            }
            // 等别的任务 / hold 结局：都不算工作。
            Ok(TaskStatus::Waiting) | Ok(TaskStatus::Completing) => {}
            // 形状坏了的记录不该左右宿主；对账在别处报错。
            _ => {}
        }
    }
    Wake { active, at }
}

/// 已经到点（`until <= now`）、或列出的 signal key 上已有未被消费的值、的睡眠任务 id，升序。
pub fn due_sleeps(records: &[TaskRecord], now_ms: u64) -> Vec<Id> {
    let mut ids: Vec<Id> = records
        .iter()
        .filter(|record| matches!(status(record), Ok(TaskStatus::Sleeping)))
        .filter(|record| {
            signals::ready_signal(record).is_some()
                || sleep_deadline(record).is_some_and(|until| until <= now_ms)
        })
        .map(|record| record.id)
        .collect();
    ids.sort_unstable();
    ids
}

/// 宿主该把 alarm 定在什么时候（README「Sleeping and Waking Up」里 `#arm` 的纯逻辑）。
///
/// - 有工作跑（`active`）：心跳 = `now + heartbeat_ms`，保证不会因为等睡眠而睡死；
/// - alarm = `min(心跳, 最早睡眠点)` —— 于是**心跳不晚于最早睡眠点**（哪个更早就取哪个）。
/// - 两样都没有：`None`（宿主删掉 alarm）。
pub fn wakeup_at(wake: &Wake, now_ms: u64, heartbeat_ms: u64) -> Option<u64> {
    let heartbeat = wake.active.then(|| now_ms.saturating_add(heartbeat_ms));
    match (heartbeat, wake.at) {
        (Some(heartbeat), Some(at)) => Some(heartbeat.min(at)),
        (Some(heartbeat), None) => Some(heartbeat),
        (None, Some(at)) => Some(at),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TaskRecord;
    use serde_json::json;

    fn record(id: Id, state: serde_json::Value) -> TaskRecord {
        TaskRecord {
            id,
            conversation_id: 1,
            kind: "pi.agent".to_string(),
            version: 1,
            input: json!(null),
            owner: None,
            background: false,
            abort_requested: false,
            abort_reason: None,
            abandon_on_restart: None,
            started_at: None,
            ended_at: None,
            restarts: None,
            state,
            memos: None,
        }
    }

    #[test]
    fn sleeping_before_its_deadline_is_inactive_but_reports_the_deadline() {
        let records = vec![record(
            1,
            json!({ "status": "sleeping", "checkpoint": {}, "until": 5_000 }),
        )];
        assert_eq!(
            wake_of(&records, 1_000),
            Wake { active: false, at: Some(5_000) }
        );
        assert!(due_sleeps(&records, 1_000).is_empty(), "提前不跑");
    }

    #[test]
    fn a_sleep_is_active_once_the_clock_reaches_until() {
        let records = vec![record(
            1,
            json!({ "status": "sleeping", "checkpoint": {}, "until": 5_000 }),
        )];
        assert_eq!(
            wake_of(&records, 5_000),
            Wake { active: true, at: None },
            "到点即 active，不再给 at"
        );
        assert_eq!(due_sleeps(&records, 5_000), vec![1]);
    }

    #[test]
    fn at_is_the_earliest_not_yet_due_sleep() {
        let records = vec![
            record(1, json!({ "status": "sleeping", "checkpoint": {}, "until": 9_000 })),
            record(2, json!({ "status": "sleeping", "checkpoint": {}, "until": 7_000 })),
        ];
        assert_eq!(wake_of(&records, 1_000), Wake { active: false, at: Some(7_000) });
    }

    #[test]
    fn running_and_pending_are_active_running_work() {
        let running = vec![record(1, json!({ "status": "running", "checkpoint": {} }))];
        assert_eq!(wake_of(&running, 0), Wake { active: true, at: None });
        let pending = vec![record(1, json!({ "status": "pending", "checkpoint": {} }))];
        assert_eq!(wake_of(&pending, 0), Wake { active: true, at: None });
    }

    #[test]
    fn waiting_and_completing_count_for_neither() {
        let records = vec![
            record(1, json!({ "status": "waiting", "checkpoint": {}, "on": [9], "policy": "allSettled" })),
            record(2, json!({ "status": "completing", "outcome": {} })),
        ];
        assert_eq!(wake_of(&records, 0), Wake::INACTIVE);
    }

    #[test]
    fn a_signal_only_sleep_counts_for_neither() {
        let records = vec![record(
            1,
            json!({ "status": "sleeping", "checkpoint": {}, "signals": { "k": true } }),
        )];
        assert_eq!(wake_of(&records, 0), Wake::INACTIVE);
    }

    #[test]
    fn the_host_heartbeat_is_never_later_than_the_earliest_sleep() {
        // 有工作、睡眠点在心跳之后：alarm = 心跳（更早）。
        assert_eq!(
            wakeup_at(&Wake { active: true, at: Some(100_000) }, 0, 60_000),
            Some(60_000)
        );
        // 有工作、睡眠点在心跳之前：alarm = 睡眠点（更早）。
        assert_eq!(
            wakeup_at(&Wake { active: true, at: Some(10_000) }, 0, 60_000),
            Some(10_000)
        );
        // 只有睡眠点：alarm = 那个点。
        assert_eq!(wakeup_at(&Wake { active: false, at: Some(10_000) }, 0, 60_000), Some(10_000));
        // 什么都没有：不设 alarm。
        assert_eq!(wakeup_at(&Wake::INACTIVE, 0, 60_000), None);
    }
}
