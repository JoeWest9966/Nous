//! #176：**一条** dispatcher 循环推进**多个库**的 sleeping 任务（不按库乘常驻任务）。
//!
//! 真 `Session`（临时文件）+ 假 Clock（不真睡）+ 真 arm 写库；断言两个库各自长出了
//! `nous.dispatcher.tick` 的 sleeping 行，而循环只有一条（单 task）。

use std::sync::Arc;

use pi_durable::harness::clock::ManualClock;
use pi_durable::session::Session;
use tokio_util::sync::CancellationToken;

async fn wait_ticks(path: &std::path::Path) -> bool {
    for _ in 0..100 {
        if nous_dispatcher::tick_history_count(path).unwrap_or(0) >= 1 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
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

    // 推一拍：wait_until(60s) 到点 → 两库各 arm 一拍 sleeping tick。
    clock.advance(60_000);

    assert!(
        wait_ticks(&a_path).await,
        "库 A 在单循环下应当出现 sleeping tick"
    );
    assert!(
        wait_ticks(&b_path).await,
        "库 B 在单循环下应当出现 sleeping tick"
    );

    cancel.cancel();
    let _ = task.await;
    // 两个库各至少一条 tick（同一条循环推进，不是每库一条循环）。
    assert!(nous_dispatcher::tick_history_count(&a_path).unwrap() >= 1);
    assert!(nous_dispatcher::tick_history_count(&b_path).unwrap() >= 1);
}
