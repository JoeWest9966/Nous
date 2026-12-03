//! 票 #139（B2）的判据：Signals —— 等外部世界的唯一通道。
//!
//! 全部用 [`ManualClock`]（假钟）驱动，**不真 sleep、不真杀进程**。判据名带 `b2_` 前缀。
//!
//! 对应票面判据：
//! - 人的回答唤醒睡着的任务；过期后迟到的回答得 `closed`；
//! - Early signal：先 signal 后睡 → 立即唤醒，值不丢；
//! - 同 key 重投 → `duplicate`，不重复唤醒；
//! - 五种结果在 webhook 重试场景下各出现一次。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, ReserveOutcome, TaskHost};
use pi_durable::session::{Harness, Session};
use pi_durable::tasks::signals::{self, define_signal, SignalResult, SignalState, SignalToken};
use pi_durable::tasks::{
    self, JoinPolicy, NextState, TaskDefinition, TaskStatus, Wake,
};
use pi_durable::types::TaskRecord;
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-b2-{tag}-{}-{}.sqlite",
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

fn running(outcome: ReserveOutcome) -> TaskRecord {
    match outcome {
        ReserveOutcome::Running(record) => record,
        other => panic!("期望 Running，得到 {other:?}"),
    }
}

fn checkpoint(record: &TaskRecord) -> Value {
    tasks::checkpoint(record)
        .cloned()
        .unwrap_or_else(|| panic!("task {} 没有 checkpoint", record.id))
}

/// 一个「人的回答」signal：`{ text: string }`，版本 1。
fn answer() -> SignalToken {
    define_signal(
        "app.answer",
        1,
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
        }),
    )
    .expect("合法 signal")
}

async fn started_task(clock: &ManualClock, host: &TaskHost, conversation_id: i64) -> TaskRecord {
    clock.advance(10);
    let task = host
        .create(NewTask::new(
            conversation_id,
            "pi.agent",
            json!({ "phase": "ask" }),
        ))
        .await
        .expect("建任务");
    running(
        host.reserve(task.id, Some(&definition("pi.agent")), None)
            .await
            .expect("预留"),
    )
}

// ── 判据：人的回答唤醒睡着的任务，值读得回、key 被消费 ────────────────────────────────

#[tokio::test]
async fn b2_a_persons_answer_wakes_a_sleeping_task_and_the_value_survives() {
    let path = temp_db("answer");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    let token = answer();
    let key = token.key("answer").unwrap();
    let until = 1_000 + 4 * 60 * 60 * 1_000;
    host.sleep_signals(task.id, vec![key], Some(until), json!({ "phase": "answered" }))
        .await
        .expect("睡在 answer 上");
    assert_eq!(
        host.wake().await.unwrap(),
        Wake { active: false, at: Some(until) },
        "只等 signal 的睡眠：未到点，也不 active"
    );

    let harness = Harness::new(host.clone(), Default::default());
    let result = harness
        .signal(task.id, &token, "answer", json!({ "text": "42" }))
        .await
        .expect("投递");
    assert_eq!(result, SignalResult::Delivered);
    assert!(host.wake().await.unwrap().active, "有未消费的值 = 现在能动");

    let resumed = running(
        host.reserve(task.id, Some(&definition("pi.agent")), None)
            .await
            .expect("signal 到达后的预留"),
    );
    assert_eq!(tasks::status(&resumed).unwrap(), TaskStatus::Running);
    assert_eq!(checkpoint(&resumed), json!({ "phase": "answered" }), "从睡眠前的 checkpoint 续跑");
    assert_eq!(
        tasks::wake(&resumed),
        Some(&json!({ "reason": "signal", "signal": "app.answer", "key": "answer" })),
        "wake 逐字：reason/signal/key"
    );

    match host.read_signal(task.id, &token, "answer").await.unwrap() {
        Some(SignalState::Value(value)) => assert_eq!(value, json!({ "text": "42" })),
        other => panic!("应当读回值，得到 {other:?}"),
    }
    let stored = host.load(task.id).await.unwrap().unwrap();
    assert!(signals::is_consumed(&stored, "app.answer", "answer"), "唤醒用掉了这个 key");

    drop(host);
    drop(session);
}

// ── 判据：过期后迟到的回答得 closed，key 被标 expired，醒来 wake=expired ───────────────

#[tokio::test]
async fn b2_a_late_answer_after_the_deadline_is_closed_and_the_wake_is_expired() {
    let path = temp_db("late");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    let token = answer();
    let key = token.key("answer").unwrap();
    let until = 5_000;
    host.sleep_signals(task.id, vec![key], Some(until), json!({ "phase": "answered" }))
        .await
        .expect("睡在 answer 上");

    // deadline 先到：迟到回答拿 closed，同一次提交把 key 标 expired。
    clock.set_ms(until);
    let harness = Harness::new(host.clone(), Default::default());
    let result = harness
        .signal(task.id, &token, "answer", json!({ "text": "too late" }))
        .await
        .expect("投递");
    assert_eq!(result, SignalResult::Closed);
    let stored = host.load(task.id).await.unwrap().unwrap();
    assert!(signals::is_expired(&stored, "app.answer", "answer"), "key 被标 expired");
    assert!(!signals::has_value(&stored, "app.answer", "answer"), "关闭的 key 不存值");

    // 预留走 deadline 路：wake=expired，checkpoint 照旧续跑。
    let resumed = running(
        host.reserve(task.id, Some(&definition("pi.agent")), None)
            .await
            .expect("到点后的预留"),
    );
    assert_eq!(
        tasks::wake(&resumed),
        Some(&json!({ "reason": "expired" })),
        "有 signals 的睡眠到点 = expired"
    );
    assert!(matches!(
        host.read_signal(task.id, &token, "answer").await.unwrap(),
        Some(SignalState::Expired)
    ));

    drop(host);
    drop(session);
}

// ── 判据：Early signal —— 值先到也保留，之后睡在该 key 上立即醒 ────────────────────────

#[tokio::test]
async fn b2_an_early_signal_is_kept_and_wakes_the_next_sleep_at_once() {
    let path = temp_db("early");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    let token = answer();
    // 任务还在跑、还没睡，值先到。
    let result = host
        .signal(task.id, &token, "answer", json!({ "text": "early" }))
        .await
        .unwrap();
    assert_eq!(result, SignalResult::Delivered);
    assert!(signals::has_value(&host.load(task.id).await.unwrap().unwrap(), "app.answer", "answer"));

    // 之后才睡在这个 key 上：值没被消费，所以醒得来。
    let until = 1_000 + 60 * 60 * 1_000;
    host.sleep_signals(
        task.id,
        vec![token.key("answer").unwrap()],
        Some(until),
        json!({ "phase": "answered" }),
    )
    .await
    .expect("睡在已到值的 key 上");
    assert!(host.wake().await.unwrap().active, "早到的值让睡眠立即可跑");

    let resumed = running(
        host.reserve(task.id, Some(&definition("pi.agent")), None)
            .await
            .expect("早到值后的预留"),
    );
    assert_eq!(
        tasks::wake(&resumed),
        Some(&json!({ "reason": "signal", "signal": "app.answer", "key": "answer" }))
    );
    match host.read_signal(task.id, &token, "answer").await.unwrap() {
        Some(SignalState::Value(value)) => assert_eq!(value, json!({ "text": "early" })),
        other => panic!("早到的值不该丢，得到 {other:?}"),
    }

    drop(host);
    drop(session);
}

// ── 判据：同 key 重投 duplicate，不重复唤醒（消费前 / 消费后都一样）────────────────────

#[tokio::test]
async fn b2_a_duplicate_delivery_on_the_same_key_does_not_wake_twice() {
    let path = temp_db("duplicate");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    let token = answer();
    host.sleep_signals(
        task.id,
        vec![token.key("answer").unwrap()],
        Some(1_000 + 60_000),
        json!({ "phase": "answered" }),
    )
    .await
    .unwrap();

    // webhook 第一次送达，第二次重试。
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "text": "first" }))
            .await
            .unwrap(),
        SignalResult::Delivered
    );
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "text": "retry" }))
            .await
            .unwrap(),
        SignalResult::Duplicate,
        "同 key 第二次送达 = duplicate"
    );

    // 只唤醒一次：reserve 后 wake=signal，值仍是第一次那个。
    running(
        host.reserve(task.id, Some(&definition("pi.agent")), None)
            .await
            .expect("一次唤醒"),
    );
    match host.read_signal(task.id, &token, "answer").await.unwrap() {
        Some(SignalState::Value(value)) => assert_eq!(value, json!({ "text": "first" })),
        other => panic!("值不该被重投覆盖，得到 {other:?}"),
    }
    // 消费之后再投同样的 key 仍是 duplicate（key 已有值，consumed 也算）。
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "text": "after-consume" }))
            .await
            .unwrap(),
        SignalResult::Duplicate
    );

    drop(host);
    drop(session);
}

// ── 判据：五种结果各一例（webhook 重试的真实流程）────────────────────────────────────

#[tokio::test]
async fn b2_the_five_signal_results_each_appear_once() {
    let path = temp_db("five");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;
    let token = answer();

    // not_found：不存在的任务。
    assert_eq!(
        host.signal(999_999, &token, "answer", json!({ "text": "x" }))
            .await
            .unwrap(),
        SignalResult::NotFound
    );

    // invalid #1：空 key。
    assert_eq!(
        host.signal(task.id, &token, "", json!({ "text": "x" }))
            .await
            .unwrap(),
        SignalResult::Invalid
    );
    // invalid #2：值不符 schema。
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "nope": 1 }))
            .await
            .unwrap(),
        SignalResult::Invalid
    );

    // delivered：第一次送达。
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "text": "ok" }))
            .await
            .unwrap(),
        SignalResult::Delivered
    );
    // duplicate：webhook 重试同一个 key。
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "text": "ok" }))
            .await
            .unwrap(),
        SignalResult::Duplicate
    );

    // closed：投给一条已终态的任务。
    let done = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "ask" })))
        .await
        .unwrap();
    running(host.reserve(done.id, Some(&definition("pi.agent")), None).await.unwrap());
    host.terminate(done.id, json!({ "status": "completed" }))
        .await
        .unwrap();
    assert_eq!(
        host.signal(done.id, &token, "answer", json!({ "text": "late" }))
            .await
            .unwrap(),
        SignalResult::Closed
    );

    drop(host);
    drop(session);
}

// ── 判据：一个 key 只等一次；同种 signal 的第二次等待用新 key ───────────────────────────

#[tokio::test]
async fn b2_a_second_sleep_on_the_same_key_is_rejected_but_a_new_key_is_allowed() {
    let path = temp_db("one-wait");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;
    let token = answer();

    host.sleep_signals(
        task.id,
        vec![token.key("ci-1").unwrap()],
        Some(1_000 + 60_000),
        json!({ "phase": "wait" }),
    )
    .await
    .unwrap();
    host.signal(task.id, &token, "ci-1", json!({ "text": "done" }))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.agent")), None).await.unwrap());

    // 同一个 key 再睡 = 拒绝（它已经被消费）。
    let error = host
        .sleep_signals(
            task.id,
            vec![token.key("ci-1").unwrap()],
            Some(1_000 + 120_000),
            json!({ "phase": "wait" }),
        )
        .await
        .expect_err("消费过的 key 不能再等");
    assert!(
        error.to_string().contains("consumed"),
        "错误要说清是 key 已消费：{error}"
    );

    // 新 key 可以。
    let slept = host
        .sleep_signals(
            task.id,
            vec![token.key("ci-2").unwrap()],
            Some(1_000 + 120_000),
            json!({ "phase": "wait" }),
        )
        .await
        .expect("新 key 可以等");
    assert_eq!(tasks::status(&slept).unwrap(), TaskStatus::Sleeping);

    drop(host);
    drop(session);
}

// ── 判据：waiting + policy any，on 中任一任务结束即醒，wake={reason:"tasks",ended} ─────────

#[tokio::test]
async fn b2_a_waiting_task_with_any_policy_wakes_when_one_of_its_tasks_ends() {
    let path = temp_db("wait-any");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;

    let parent = host
        .create(NewTask::new(2, "pi.parent", json!({ "phase": "join" })))
        .await
        .unwrap();
    running(host.reserve(parent.id, Some(&definition("pi.parent")), None).await.unwrap());

    let a = host
        .create(NewTask::new(2, "pi.child", json!({ "phase": "run" })))
        .await
        .unwrap();
    let b = host
        .create(NewTask::new(2, "pi.child", json!({ "phase": "run" })))
        .await
        .unwrap();
    running(host.reserve(a.id, Some(&definition("pi.child")), None).await.unwrap());
    running(host.reserve(b.id, Some(&definition("pi.child")), None).await.unwrap());

    host.commit_state(
        parent.id,
        NextState::Waiting {
            checkpoint: json!({ "phase": "join" }),
            on: vec![a.id, b.id],
            policy: JoinPolicy::Any,
        },
    )
    .await
    .expect("挂起等 a/b");

    // 只结束 a：any 就能醒，b 还在跑。
    host.terminate(a.id, json!({ "status": "completed" }))
        .await
        .unwrap();

    let resumed = running(
        host.reserve(parent.id, Some(&definition("pi.parent")), None)
            .await
            .expect("any 唤醒"),
    );
    assert_eq!(
        tasks::wake(&resumed),
        Some(&json!({ "reason": "tasks", "ended": [a.id] })),
        "wake 逐字：reason=tasks, ended=[a]"
    );

    // b 还没结束，any 在只有 b 时醒不了（负向哨兵：不写 tasks wake）。
    let parent2 = host
        .create(NewTask::new(2, "pi.parent", json!({ "phase": "join" })))
        .await
        .unwrap();
    running(host.reserve(parent2.id, Some(&definition("pi.parent")), None).await.unwrap());
    host.commit_state(
        parent2.id,
        NextState::Waiting {
            checkpoint: json!({ "phase": "join" }),
            on: vec![b.id],
            policy: JoinPolicy::Any,
        },
    )
    .await
    .unwrap();
    let early = running(
        host.reserve(parent2.id, Some(&definition("pi.parent")), None)
            .await
            .expect("预留本身不该失败（abort 等路径也要能预留下）"),
    );
    assert_eq!(
        tasks::wake(&early),
        None,
        "b 还没结束：any 不该写 tasks wake（不早醒）"
    );

    drop(host);
    drop(session);
}

// ── `tx.signal()` 形状：只构造写（先于其它表写），由调用方在同一 commit 提交 ──────────────

#[tokio::test]
async fn b2_signal_writes_returns_the_task_write_for_the_callers_commit() {
    let path = temp_db("tx-signal");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;
    let token = answer();

    let (result, writes) = host
        .signal_writes(&token, task.id, "answer", json!({ "text": "inline" }))
        .await
        .unwrap();
    assert_eq!(result, SignalResult::Delivered);
    assert_eq!(writes.len(), 1, "投递只产生一条任务记录写");
    assert!(matches!(writes[0], StorageWrite::Task(_)), "就是那条 Task 写");

    // 调用方把它放进自己的 commit。
    session.commit(writes, Default::default()).await.unwrap();
    assert!(signals::has_value(
        &host.load(task.id).await.unwrap().unwrap(),
        "app.answer",
        "answer"
    ));

    drop(host);
    drop(session);
}

// ── defineSignal 的合法性校验 ──────────────────────────────────────────────────────

#[test]
fn b2_define_signal_rejects_bad_name_or_version() {
    assert!(define_signal("a/b", 1, json!({})).is_err(), "名字不能含 /");
    assert!(define_signal("", 1, json!({})).is_err(), "名字不能为空");
    assert!(define_signal("app.answer", 0, json!({})).is_err(), "版本必须正整数");
    assert!(define_signal("app.answer", -1, json!({})).is_err(), "版本必须正整数");
    assert!(define_signal("app.answer", 1, json!({ "type": "string" })).is_ok());
    // 空 key 的 key() 抛。
    let token = answer();
    assert!(token.key("").is_err());
}
