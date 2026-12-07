//! #176：**一条** dispatcher 循环推进**多个库**的 sleeping 任务（不按库乘常驻任务）。
//!
//! 真 `Session`（临时文件）+ 假 Clock（不真睡）+ 真 arm 写库；断言两个库各自长出了
//! `nous.dispatcher.tick` 的 sleeping 行，而循环只有一条（单 task）。
//!
//! 不靠「advance 一次就期望到点」——spawn 出来的循环读 `now_ms()` 与测试 advance 之间有
//! 竞态（循环可能先读到已经前进过的时间，于是把下一拍推得更远）。这里**反复推进**直到
//! 两个库都长出 tick（带超时），对调度顺序不敏感。

use std::sync::Arc;
use std::time::{Duration, Instant};

use pi_durable::harness::clock::ManualClock;
use pi_durable::session::Session;
use tokio_util::sync::CancellationToken;

fn ticks(path: &std::path::Path) -> i64 {
    nous_dispatcher::tick_history_count(path).unwrap_or(0)
}

#[tokio::test]
async fn a_single_loop_advances_every_database() {
    let dir = tempfile::tempdir().unwrap();
    let a_path = dir.path().join("a.db");
    let b_path = dir.path().join("b.db");
    let a = Arc::new(Session::open(&a_path).unwrap());
    let b = Arc::new(Session::open(&b_path).unwrap());

    let clock = Arc::new(ManualClock::new(0));
    let cancel = CancellationToken::new();
    // 一条循环、一个 task，喂两个库的 Session。
    let task = tokio::spawn(nous_dispatcher::run_dispatcher_multi(
        vec![a.clone(), b.clone()],
        clock.clone(),
        60_000,
        cancel.clone(),
    ));

    // 反复推进时钟（每步一拍），直到两库都长出 sleeping tick 或超时。
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        clock.advance(60_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
        if ticks(&a_path) >= 1 && ticks(&b_path) >= 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "单循环下两库都该长出 sleeping tick（A={} B={}）",
            ticks(&a_path),
            ticks(&b_path)
        );
    }

    cancel.cancel();
    let _ = task.await;
    assert!(ticks(&a_path) >= 1);
    assert!(ticks(&b_path) >= 1);
}
