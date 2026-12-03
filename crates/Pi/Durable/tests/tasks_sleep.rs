//! 票 #138（B1）的判据：睡眠与定时器 —— `sleep_until` 落库 + `onWake` 宿主契约。
//!
//! 全部用 [`ManualClock`]（假钟）驱动，**不真 sleep、不真杀进程**：`kill -9` 用「同一 storage
//! 上不 `close()` 就丢掉会话，再开一条」模拟（协议 §3 允许）。判据名带 `b1_` 前缀。
//!
//! 对应票面三条判据：
//! - 睡到一小时后 kill -9 → 重开 → 不占进程、不跑代码，到点从 checkpoint 续跑；
//! - fake clock 下提前不跑；
//! - `onWake` 模式下 Harness 不上定时器。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, ReserveOutcome, TaskHost};
use pi_durable::session::{Harness, HarnessOptions, Session};
use pi_durable::tasks::{self, NextState, TaskDefinition, TaskStatus, Wake};
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-b1-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
}

fn open_host(path: &Path, clock: Arc<dyn Clock>) -> (Arc<Session>, Arc<TaskHost>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let host = Arc::new(TaskHost::new(session.clone(), clock));
    (session, host)
}

async fn conversation(session: &Session, id: i64) {
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": id }))],
            Default::default(),
        )
        .await
        .expect("建会话");
}

fn definition(kind: &str) -> TaskDefinition {
    TaskDefinition::new(kind, 1)
}

fn running(outcome: ReserveOutcome) -> pi_durable::types::TaskRecord {
    match outcome {
        ReserveOutcome::Running(record) => record,
        other => panic!("期望 Running，得到 {other:?}"),
    }
}

fn checkpoint(record: &pi_durable::types::TaskRecord) -> Value {
    tasks::checkpoint(record)
        .cloned()
        .unwrap_or_else(|| panic!("task {} 没有 checkpoint", record.id))
}

// ── 判据 1：睡到一小时后 kill -9 → 重开不占进程 / 不跑代码 → 到点从 checkpoint 续跑 ──────────

#[tokio::test]
async fn b1_a_sleep_survives_kill9_holds_no_process_and_resumes_from_its_checkpoint_at_the_deadline() {
    let path = temp_db("crash-sleep");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;

    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "wait" })))
        .await
        .expect("建任务");
    let started = running(
        host.reserve(task.id, Some(&definition("pi.agent")), None)
            .await
            .expect("首次预留"),
    );
    assert_eq!(tasks::status(&started).unwrap(), TaskStatus::Running);
    assert_eq!(started.started_at, Some(1_000));

    // 一个 phase 以「睡着」收尾：睡到一小时后，等工作进下一个 phase（deliver）。
    clock.advance(10); // now = 1_010
    let until = 1_010 + 3_600_000;
    let slept = host
        .sleep_until(task.id, until, json!({ "phase": "deliver" }))
        .await
        .expect("睡眠落库");
    assert_eq!(tasks::status(&slept).unwrap(), TaskStatus::Sleeping);
    assert_eq!(tasks::sleep_deadline(&slept), Some(until), "deadline 存的是注入钟的值");
    assert_eq!(checkpoint(&slept), json!({ "phase": "deliver" }));
    assert_eq!(slept.started_at, Some(1_000), "跨睡眠沿用 startedAt");
    assert_eq!(slept.memos, None);

    // 「kill -9」：不 close，直接丢掉会话与存储。进程没了，睡眠仍在库里。
    drop(host);
    drop(session);

    // 重开：睡眠保持睡着，不被对账改成 pending、不涨 restarts —— 不占进程、不跑代码。
    let (session, host) = open_host(&path, clock.clone());
    let live = host.open().await.expect("打开对账");
    let reopened = live.iter().find(|record| record.id == task.id).expect("任务还在");
    assert_eq!(tasks::status(reopened).unwrap(), TaskStatus::Sleeping, "重开仍是 sleeping");
    assert_eq!(reopened.restarts, None, "睡眠不是崩溃，不涨 restarts");
    assert_eq!(tasks::sleep_deadline(reopened), Some(until), "deadline 跨重启存活");
    assert_eq!(checkpoint(reopened), json!({ "phase": "deliver" }));

    // 还没到点：没有活能跑，只有一个唤醒点 —— 所以进程可以被回收。
    let wake = host.wake().await.unwrap();
    assert_eq!(wake, Wake { active: false, at: Some(until) }, "未到点：inactive + at");
    assert!(host.due_sleeps().await.unwrap().is_empty(), "提前不跑");

    // 假钟拨到 deadline：到点 → active，睡眠任务可跑。
    clock.set_ms(until);
    assert_eq!(host.wake().await.unwrap(), Wake { active: true, at: None });
    assert_eq!(host.due_sleeps().await.unwrap(), vec![task.id]);

    // 「续跑」：预留回 running，checkpoint（= 相位）不变，接着跑 deliver。
    let resumed = running(
        host.reserve(task.id, Some(&definition("pi.agent")), None)
            .await
            .expect("到点后的预留"),
    );
    assert_eq!(tasks::status(&resumed).unwrap(), TaskStatus::Running);
    assert_eq!(checkpoint(&resumed), json!({ "phase": "deliver" }), "从睡眠前的 checkpoint 续跑");
    assert_eq!(resumed.started_at, Some(1_000), "跨睡眠/重开不重盖 startedAt");
    drop(host);
    drop(session);
}

// ── 判据 2：fake clock 下只在钟到点时跑，提前一毫秒都不跑 ─────────────────────────────────

#[tokio::test]
async fn b1_a_sleeping_task_runs_only_when_the_injected_clock_reaches_until() {
    let path = temp_db("fake-clock");
    let clock = Arc::new(ManualClock::new(10_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "wait" })))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.agent")), None).await.unwrap());

    // 从现在起睡 5_000ms（deadline = 注入钟 now + 5_000）。
    let slept = host
        .sleep_for(task.id, 5_000, json!({ "phase": "after" }))
        .await
        .unwrap();
    let until = 15_000;
    assert_eq!(tasks::sleep_deadline(&slept), Some(until), "sleep_for 用注入钟算 deadline");

    // 差一毫秒：还没到点。
    clock.set_ms(until - 1);
    assert_eq!(host.wake().await.unwrap(), Wake { active: false, at: Some(until) });
    assert!(host.due_sleeps().await.unwrap().is_empty(), "提前一毫秒都不跑");

    // 正好到点：可跑。
    clock.set_ms(until);
    assert_eq!(host.wake().await.unwrap(), Wake { active: true, at: None });
    assert_eq!(host.due_sleeps().await.unwrap(), vec![task.id]);
    drop(host);
    drop(session);
}

// ── 判据 3：onWake 模式下 Harness 不上定时器，唤醒完全由宿主驱动 ─────────────────────────

#[tokio::test]
async fn b1_under_onwake_the_harness_arms_no_timer_and_reports_the_wake_to_the_host() {
    let path = temp_db("onwake");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "wait" })))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.agent")), None).await.unwrap());
    let until = 1_000 + 600_000;
    host.sleep_until(task.id, until, json!({ "phase": "deliver" }))
        .await
        .unwrap();

    // 可驱逐宿主：变化的 wake 交给回调。
    let seen: Arc<Mutex<Vec<Wake>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let evictable = Harness::new(
        host.clone(),
        HarnessOptions::evictable(move |wake| sink.lock().unwrap().push(wake)),
    );
    assert!(evictable.has_on_wake());

    // open 之后刷新：宿主收到 inactive + 最早睡眠点。
    evictable.refresh().await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Wake { active: false, at: Some(until) }],
        "onWake 把最早睡眠点告诉宿主"
    );
    assert_eq!(
        evictable.next_alarm().await.unwrap(),
        None,
        "onWake 模式下 Harness 不上定时器"
    );

    // 普通宿主对照：同一份状态，Harness 会把定时器定在最早睡眠点。
    let polling = Harness::new(host.clone(), HarnessOptions::polling());
    assert_eq!(polling.next_alarm().await.unwrap(), Some(until));
    assert!(!polling.has_on_wake());

    // 值没变就不重复回调。
    evictable.refresh().await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1, "wake 没变不重复回调");

    // 宿主到点（模拟 alarm 触发）：resume 把到点的睡眠列出来，并把 active 变化报给宿主。
    clock.set_ms(until);
    let due = evictable.resume().await.unwrap();
    assert_eq!(due, vec![task.id]);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            Wake { active: false, at: Some(until) },
            Wake { active: true, at: None },
        ],
        "到点后 active 变化也报给宿主"
    );
    drop(host);
    drop(session);
}

// ── 判据 4：`runtime.commit` 返回 sleeping 时与同一批其它写一起提交 ──────────────────────

#[tokio::test]
async fn b1_a_sleeping_commit_lands_in_the_same_batch_as_other_writes() {
    let path = temp_db("batch");
    let clock = Arc::new(ManualClock::new(500));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "wait" })))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.agent")), None).await.unwrap());

    // 同一次提交里，任务记录（sleeping）与一份文档一起落库。
    let doc_id = 900;
    let doc = StorageWrite::DocumentCreate {
        id: doc_id,
        record: json!({ "id": doc_id, "kind": "test.doc", "scope": { "kind": "session" } }),
        content: DocumentContent::Base { version: 1, value: json!({ "note": "x" }) },
    };
    let staged = host
        .commit_state_with(
            task.id,
            NextState::Sleeping {
                checkpoint: json!({ "phase": "deliver" }),
                until: Some(9_999),
                signals: Vec::new(),
            },
            vec![doc],
        )
        .await
        .expect("sleeping 与其它写同批提交");

    assert_eq!(tasks::status(&staged).unwrap(), TaskStatus::Sleeping);
    // 两样都落了：任务还是 sleeping，文档读得到。
    assert_eq!(
        tasks::status(&host.load(task.id).await.unwrap().unwrap()).unwrap(),
        TaskStatus::Sleeping
    );
    assert!(session.snapshot(doc_id).await.unwrap().is_some(), "同批的文档也落库");
    drop(host);
    drop(session);
}

// ── 边界：phase 中间不许睡（只有 running 能以 sleeping 收尾） ────────────────────────────

#[tokio::test]
async fn b1_a_pending_task_cannot_sleep_because_a_phase_must_end_asleep_not_wake_up_to_sleep() {
    let path = temp_db("sleep-from-pending");
    let clock = Arc::new(ManualClock::new(1));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "wait" })))
        .await
        .unwrap();

    // pending（还没进 running）就睡 = phase 中间睡，拒。
    let error = host
        .sleep_until(task.id, 5_000, json!({ "phase": "deliver" }))
        .await
        .expect_err("pending 不能睡");
    assert!(
        error.to_string().contains("can only sleep from running"),
        "错误要说清是「只有 running 能睡」：{error}"
    );
    // 记录一个字没写，仍是 pending。
    assert_eq!(
        tasks::status(&host.load(task.id).await.unwrap().unwrap()).unwrap(),
        TaskStatus::Pending
    );
    drop(host);
    drop(session);
}
