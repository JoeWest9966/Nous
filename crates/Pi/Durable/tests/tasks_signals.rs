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

// ── #160 C：旧版本 signal 的迁移（spec §5.7 Reading）─────────────────────────────────
//
// 判据（票面）：迁移成功 / 校验失败 / 定义缺失 / 版本更新各自结算，不混成 `missing_task`；
// 重开 / 重放按当前 token 版本恢复；迁移不重复投递、不重复唤醒。

/// v1 → v2 的 `{text}` → `{text, tone}` 迁移：补一个 `tone` 字段。
fn answer_v2_with_migrator() -> SignalToken {
    define_signal(
        "app.answer",
        2,
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "tone": { "type": "string" },
            },
            "required": ["text", "tone"],
        }),
    )
    .expect("合法 signal")
    .with_migrator(signals::signal_migrator(|value, from| {
        assert_eq!(from, 1, "fromVersion 逐字传给 migrator");
        let text = value.get("text").and_then(Value::as_str).ok_or("v1 值没有 text")?;
        Ok(json!({ "text": text, "tone": "plain" }))
    }))
}

#[tokio::test]
async fn c160_an_old_version_value_migrates_on_read_and_is_idempotent() {
    let path = temp_db("migrate");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    // 用 v1 投进一个值（旧代码存的 memo）。
    let v1 = answer();
    host.signal(task.id, &v1, "answer", json!({ "text": "42" }))
        .await
        .unwrap();
    // v2 token（带 migrator）读：拿到当前版本的形状。
    let v2 = answer_v2_with_migrator();
    match host.read_signal(task.id, &v2, "answer").await.unwrap() {
        Some(SignalState::Value(value)) => {
            assert_eq!(value, json!({ "text": "42", "tone": "plain" }), "读时迁到当前形状")
        }
        other => panic!("应当读到迁移后的值，得到 {other:?}"),
    }
    // 迁移是读时行为：memo 里存的仍是 v1 的原文（不回写、幂等）。
    let stored = host.load(task.id).await.unwrap().unwrap();
    let memo = stored
        .memos
        .as_ref()
        .and_then(|m| m.get("pi.signal.app.answer/answer"))
        .cloned()
        .unwrap();
    assert_eq!(memo.get("version"), Some(&json!(1)), "不回写 memo");
    assert_eq!(memo.get("value"), Some(&json!({ "text": "42" })));
    // 第二次读 = 同一个结果（重放恢复，幂等）。
    assert_eq!(
        host.read_signal(task.id, &v2, "answer").await.unwrap(),
        Some(SignalState::Value(json!({ "text": "42", "tone": "plain" })))
    );

    // 重开库（重放）：同一批 memos，v2 token 照旧按当前版本恢复。
    drop(host);
    drop(session);
    let (session, host) = open_host(&path, clock.clone());
    assert_eq!(
        host.read_signal(task.id, &v2, "answer").await.unwrap(),
        Some(SignalState::Value(json!({ "text": "42", "tone": "plain" })))
    );
    // 迁移不重复投递：再投一次同 key 仍是 duplicate（值还在，没被迁移路径消费）。
    let harness = Harness::new(host.clone(), Default::default());
    assert_eq!(
        harness.signal(task.id, &v2, "answer", json!({ "text": "x", "tone": "y" })).await.unwrap(),
        SignalResult::Duplicate,
        "旧值迁移不等于清掉 key：重投还是 duplicate"
    );

    drop(host);
    drop(session);
}

#[tokio::test]
async fn c160_migration_does_not_rewake_or_double_deliver() {
    let path = temp_db("migrate-wake");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    // v1 投值 → 睡在该 key 上 → 醒来（消费）→ v2 读走迁移值，全程只有一次唤醒。
    let v1 = answer();
    host.signal(task.id, &v1, "answer", json!({ "text": "42" }))
        .await
        .unwrap();
    let until = 1_000 + 4 * 60 * 60 * 1_000;
    host.sleep_signals(task.id, vec![v1.key("answer").unwrap()], Some(until), json!({ "phase": "answered" }))
        .await
        .unwrap();
    assert!(host.wake().await.unwrap().active, "有未消费的值 = 能动");
    let resumed = running(host.reserve(task.id, Some(&definition("pi.agent")), None).await.unwrap());
    assert_eq!(
        tasks::wake(&resumed),
        Some(&json!({ "reason": "signal", "signal": "app.answer", "key": "answer" })),
        "旧版本的值照样唤醒（唤醒只看 key 上有没有值，不看版本）"
    );
    // 同 key 再睡：被拒（one wait per key）。
    let v2 = answer_v2_with_migrator();
    let result = host
        .sleep_signals(task.id, vec![v2.key("answer").unwrap()], Some(until + 1), json!({}))
        .await;
    assert!(result.is_err(), "消费过的 key 不能再睡：{result:?}");
    // 睡在**新** key 上：有值的旧 key 不再让它 active；读（迁移）也不让它 active。
    let second = host
        .sleep_signals(task.id, vec![v2.key("answer-2").unwrap()], Some(until), json!({}))
        .await
        .unwrap();
    assert_eq!(tasks::status(&second).unwrap(), TaskStatus::Sleeping);
    let before = host.wake().await.unwrap();
    assert!(!before.active, "没有新值：旧 key 的迁移不该再唤醒：{before:?}");
    assert_eq!(before.at, Some(until), "只剩时间这一条唤醒点");
    // v2 读走迁移后的值：仍然不 active（迁移是读时行为，不产生唤醒点）。
    assert_eq!(
        host.read_signal(task.id, &v2, "answer").await.unwrap(),
        Some(SignalState::Value(json!({ "text": "42", "tone": "plain" })))
    );
    let after = host.wake().await.unwrap();
    assert!(!after.active, "读 + 迁移不重复唤醒：{after:?}");
    assert_eq!(after.at, Some(until));

    drop(host);
    drop(session);
}

#[tokio::test]
async fn c160_migration_outcomes_are_distinct_not_missing_task() {
    let path = temp_db("migrate-errors");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;
    let v1 = answer();
    host.signal(task.id, &v1, "answer", json!({ "text": "42" }))
        .await
        .unwrap();
    let stored = host.load(task.id).await.unwrap().unwrap();

    // 定义缺失（token 没带 migrate）。
    let no_migrator = define_signal("app.answer", 2, json!({ "type": "object" })).unwrap();
    match signals::read_state(&stored, &no_migrator, "answer") {
        Err(error @ signals::SignalAccessError::NoMigrator { .. }) => {
            assert_eq!(error.code(), "no_migrator");
            assert!(error.to_string().contains("no migrator"));
        }
        other => panic!("定义缺失应是 NoMigrator，得到 {other:?}"),
    }
    // 任务还在：错误绝不是 missing_task（load 得到的是同一条记录）。
    assert!(host.load(task.id).await.unwrap().is_some());

    // 迁移抛了。
    let throwing = define_signal("app.answer", 2, json!({ "type": "object" }))
        .unwrap()
        .with_migrator(signals::signal_migrator(|_value, _from| Err("boom".to_string())));
    match signals::read_state(&stored, &throwing, "answer") {
        Err(error @ signals::SignalAccessError::MigrationFailed { .. }) => {
            assert_eq!(error.code(), "migration_failed");
            assert!(error.to_string().contains("boom"));
        }
        other => panic!("迁移抛了应是 MigrationFailed，得到 {other:?}"),
    }

    // 迁移结果不合当前 schema。
    let invalid = define_signal("app.answer", 2, json!({ "type": "string" }))
        .unwrap()
        .with_migrator(signals::signal_migrator(|_value, _from| Ok(json!({ "text": "ok" }))));
    match signals::read_state(&stored, &invalid, "answer") {
        Err(error @ signals::SignalAccessError::MigratedInvalid { .. }) => {
            assert_eq!(error.code(), "migrated_invalid");
        }
        other => panic!("迁移结果不合 schema 应是 MigratedInvalid，得到 {other:?}"),
    }

    // 存的版本比 token 新。
    match signals::read_state(&stored, &answer(), "answer") {
        Err(error @ signals::SignalAccessError::NewerStored { .. }) => {
            // v1 token 读 v1 存的值其实是同版本 —— 这里换成 v2 存 / v1 读。
            panic!("不应到这：v1 token 读 v1 值是合法的，得到 {error:?}");
        }
        Ok(value) => {
            // v1 读 v1：走通，顺带钉住同版本合法路径。
            assert_eq!(value, Some(SignalState::Value(json!({ "text": "42" }))));
        }
        other => panic!("{other:?}"),
    }
    let v2_token_no_migrate = define_signal("app.answer", 2, json!({ "type": "object" })).unwrap();
    // 先用 v2 投一个值到新 key，再用 v1 读 → NewerStored。
    host.signal(task.id, &v2_token_no_migrate, "second", json!({ "a": 1 }))
        .await
        .unwrap();
    let stored2 = host.load(task.id).await.unwrap().unwrap();
    match signals::read_state(&stored2, &answer(), "second") {
        Err(error @ signals::SignalAccessError::NewerStored { stored: 2, token: 1, .. }) => {
            assert_eq!(error.code(), "newer_stored");
        }
        other => panic!("token 比存的旧应是 NewerStored，得到 {other:?}"),
    }

    // read_signal 面上：四种错误都报得出来，而且不是 MissingTask。
    for (token, code) in [
        (&no_migrator, "no_migrator"),
        (&throwing, "migration_failed"),
        (&invalid, "migrated_invalid"),
    ] {
        let error = host.read_signal(task.id, token, "answer").await.unwrap_err();
        let text = error.to_string();
        assert!(text.contains(code), "{code} 的错误要带自己的短码：{text}");
    }

    drop(host);
    drop(session);
}

// ── #160 C：signal 注册表（名字 / 版本 / schema / 归属的唯一解析来源）────────────────

#[test]
fn c160_signal_registry_validates_at_publish_and_resolves_by_name() {
    use signals::{RegistryError, SignalDefinition, SignalRegistry, StaticSignalRegistry};

    // 装载期校验：坏名字 / 坏版本 / 坏 schema / 同名重复各拒一次，整批不落地。
    assert!(matches!(
        StaticSignalRegistry::new([SignalDefinition::new("a/b", 1, json!({}))]),
        Err(RegistryError::BadDefinition(_))
    ));
    assert!(matches!(
        StaticSignalRegistry::new([SignalDefinition::new("app.answer", 0, json!({}))]),
        Err(RegistryError::BadDefinition(_))
    ));
    assert!(matches!(
        StaticSignalRegistry::new([SignalDefinition::new("app.answer", 1, json!({ "type": "nonsense" }))]),
        Err(RegistryError::BadDefinition(_))
    ));
    let dup = || {
        StaticSignalRegistry::new([
            SignalDefinition::new("app.answer", 1, json!({})),
            SignalDefinition::new("app.answer", 2, json!({})),
        ])
    };
    assert!(matches!(dup(), Err(RegistryError::Duplicate(_))));

    // 合法装载：归属、token、扩展归属都从这一个来源解析。
    let registry = StaticSignalRegistry::new([
        SignalDefinition::new("app.answer", 2, json!({ "type": "object" }))
            .from_extension("chat-bridge"),
        SignalDefinition::new("pi.submission-settled", 1, json!({})),
    ])
    .expect("合法装载");
    let resolved = registry.resolve("app.answer").unwrap();
    assert_eq!(resolved.version, 2);
    assert!(resolved.migrate.is_none());
    assert_eq!(registry.extension_of("app.answer").as_deref(), Some("chat-bridge"));
    assert_eq!(registry.extension_of("pi.submission-settled"), None, "内置没有归属");
    assert!(registry.resolve("nope").is_none(), "没注册的名字解析不到");

    // token 从定义构造：名字 / 版本 / schema（含 migrate）一次到位。
    let token = registry.token("app.answer").unwrap();
    assert_eq!(token.name(), "app.answer");
    assert_eq!(token.version(), 2);
    assert!(registry.token("nope").is_none());

    // 重发同名 = 替换（扩展重载自己的定义）。
    registry
        .publish([SignalDefinition::new("app.answer", 3, json!({ "type": "object" }))])
        .unwrap();
    assert_eq!(registry.resolve("app.answer").unwrap().version, 3);
}

// ── #160 C：结果域与 deadline / abort / terminal 的组合 ─────────────────────────────

#[tokio::test]
async fn c160_delivery_results_combine_with_deadline_abort_and_terminal() {
    let path = temp_db("combos");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;

    // 组合 A：terminal closed —— 终态任务上投递 = closed。
    let task = started_task(&clock, &host, 2).await;
    host.terminate(task.id, json!({ "status": "completed", "result": {} }))
        .await
        .unwrap();
    assert_eq!(
        host.signal(task.id, &answer(), "answer", json!({ "text": "x" })).await.unwrap(),
        SignalResult::Closed
    );

    // 组合 B：abort-marked closed。
    let task = started_task(&clock, &host, 2).await;
    host.set_abort(task.id, None).await.unwrap();
    assert_eq!(
        host.signal(task.id, &answer(), "answer", json!({ "text": "x" })).await.unwrap(),
        SignalResult::Closed
    );

    // 组合 C：invalid × duplicate —— spec §5.7 Delivery 的顺序是**先值校验（2）后看 key（3）**：
    // 空 key / 不合 schema 的值恒 `invalid`，哪怕这个 key 上已经有值。
    let task = started_task(&clock, &host, 2).await;
    assert_eq!(
        host.signal(task.id, &answer(), "answer", json!({ "text": 42 })).await.unwrap(),
        SignalResult::Invalid,
        "不合 schema 的值是 invalid"
    );
    assert_eq!(
        host.signal(task.id, &answer(), "answer", json!({ "text": "ok" })).await.unwrap(),
        SignalResult::Delivered
    );
    assert_eq!(
        host.signal(task.id, &answer(), "answer", json!({ "text": 42 })).await.unwrap(),
        SignalResult::Invalid,
        "步骤 2 先于步骤 3：坏值仍是 invalid"
    );
    assert_eq!(
        host.signal(task.id, &answer(), "", json!({ "text": "x" })).await.unwrap(),
        SignalResult::Invalid,
        "空 key 也走 invalid"
    );
    assert_eq!(
        host.signal(task.id, &answer(), "answer", json!({ "text": "again" })).await.unwrap(),
        SignalResult::Duplicate,
        "合法值撞上已有值的 key 才是 duplicate"
    );

    // 组合 D：not_found。
    assert_eq!(
        host.signal(999, &answer(), "answer", json!({ "text": "x" })).await.unwrap(),
        SignalResult::NotFound
    );

    drop(host);
    drop(session);
}

// ── #160 C：注册表是名字 / 版本 / schema / 归属的唯一解析来源 ─────────────────────────

/// 带 `migrate` 且归属 `chat-bridge` 的 v2 定义（注册表形态）。
fn answer_v2_definition() -> signals::SignalDefinition {
    signals::SignalDefinition::new(
        "app.answer",
        2,
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "tone": { "type": "string" },
            },
            "required": ["text", "tone"],
        }),
    )
    .with_migrator(signals::signal_migrator(|value, from| {
        assert_eq!(from, 1, "fromVersion 逐字传给 migrator");
        let text = value.get("text").and_then(Value::as_str).ok_or("v1 值没有 text")?;
        Ok(json!({ "text": text, "tone": "plain" }))
    }))
    .from_extension("chat-bridge")
}

#[tokio::test]
async fn c160_registry_resolves_version_schema_owner_and_migrator_for_the_host() {
    let path = temp_db("registry-host");
    let clock = Arc::new(ManualClock::new(1_000));
    let session = Arc::new(Session::open(&path).expect("打开库"));
    let registry = Arc::new(signals::StaticSignalRegistry::empty());
    host_publish(&registry, [answer_v2_definition()]);
    let host = Arc::new(
        TaskHost::new(session.clone(), clock.clone())
            .with_signal_registry(registry.clone() as Arc<dyn signals::SignalRegistry>),
    );
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    // 解析：名字 / 版本 / schema / 归属 / migrate 全从注册表来。
    let resolved = host.resolve_signal("app.answer").expect("注册过");
    assert_eq!(resolved.name(), "app.answer");
    assert_eq!(resolved.version(), 2);
    assert_eq!(resolved.owner(), Some("chat-bridge"));
    assert!(resolved.has_migrator());
    // 没注册的名字：no_definition（不是 not_found、更不是 missing_task）。
    let missing = host.resolve_signal("app.nope").unwrap_err();
    assert_eq!(missing.code(), "no_definition");
    assert!(matches!(missing, signals::SignalAccessError::NoDefinition { .. }));

    // 投递按名字：schema 用注册表的（v2 要 tone），不是调用点自带的。
    assert_eq!(
        host.signal_named(task.id, "app.answer", "late", json!({ "text": "x" }))
            .await
            .unwrap(),
        SignalResult::Invalid,
        "注册表的 schema 说了算"
    );
    assert_eq!(
        host.signal_named(task.id, "app.answer", "late", json!({ "text": "x", "tone": "warm" }))
            .await
            .unwrap(),
        SignalResult::Delivered
    );
    let stored = host.load(task.id).await.unwrap().unwrap();
    let memo = stored
        .memos
        .as_ref()
        .and_then(|memos| memos.get("pi.signal.app.answer/late"))
        .cloned()
        .unwrap();
    assert_eq!(memo["version"], json!(2), "投递写的是注册表的版本");
    // 按名字读：同版本直接过 schema。
    assert_eq!(
        host.read_signal_named(task.id, "app.answer", "late").await.unwrap(),
        Some(SignalState::Value(json!({ "text": "x", "tone": "warm" })))
    );
    assert_eq!(
        host.read_signal_named(task.id, "app.nope", "late").await.unwrap_err().to_string(),
        "no_definition: signal app.nope is not registered"
    );
    // Harness 面同样按名字走注册表（生产投递就是这么进的）。
    let harness = Harness::new(host.clone(), Default::default());
    assert_eq!(
        harness.signal_named(task.id, "app.answer", "via-harness", json!({ "text": "h", "tone": "calm" }))
            .await
            .unwrap(),
        SignalResult::Delivered
    );
    assert_eq!(
        harness.read_signal_named(task.id, "app.answer", "via-harness").await.unwrap(),
        Some(SignalState::Value(json!({ "text": "h", "tone": "calm" })))
    );
    assert_eq!(
        harness
            .signal_named(task.id, "app.ghost", "k", json!({}))
            .await
            .unwrap_err()
            .to_string(),
        "no_definition: signal app.ghost is not registered"
    );

    // 没接注册表的宿主：按名字解析同样报 no_definition（诚实，不自己造一份 schema）。
    let bare = TaskHost::new(session.clone(), clock.clone());
    assert_eq!(
        bare.signal_named(task.id, "app.answer", "x", json!({}))
            .await
            .unwrap_err()
            .to_string(),
        "no_definition: signal app.answer is not registered"
    );
    assert!(matches!(
        bare.publish_signals([answer_v2_definition()]),
        Err(signals::RegistryError::ReadOnly)
    ));
    // 重装定义：同名替换（扩展重载自己的定义），失效的 migrate 也跟着换。
    host_publish(
        &registry,
        [signals::SignalDefinition::new("app.answer", 2, json!({ "type": "object" }))],
    );
    let replaced = host.resolve_signal("app.answer").unwrap();
    assert!(!replaced.has_migrator(), "重装后的定义就是新的一份");
    assert_eq!(replaced.owner(), None);

    drop(host);
    drop(session);
}

fn host_publish(
    registry: &Arc<signals::StaticSignalRegistry>,
    definitions: impl IntoIterator<Item = signals::SignalDefinition>,
) {
    registry.publish(definitions).expect("装载定义");
}

#[tokio::test]
async fn c160_missing_definition_and_unreachable_owner_are_their_own_outcomes() {
    let path = temp_db("owner-gone");
    let clock = Arc::new(ManualClock::new(1_000));
    let session = Arc::new(Session::open(&path).expect("打开库"));
    let registry = Arc::new(signals::StaticSignalRegistry::empty());
    host_publish(&registry, [answer_v2_definition()]);
    let host = Arc::new(
        TaskHost::new(session.clone(), clock.clone())
            .with_signal_registry(registry.clone() as Arc<dyn signals::SignalRegistry>),
    );
    conversation(&session, 2).await;
    let task = started_task(&clock, &host, 2).await;

    // v1 值先落库（旧记录，扩展进程当时还在）。
    host.signal(task.id, &answer(), "answer", json!({ "text": "42" }))
        .await
        .unwrap();

    // 扩展进程不可达：旧值迁不动 → owner_unavailable；它既不是 no_definition，也不是
    // missing_task（任务记录明明在），更不是 migration_failed（迁移代码没跑）。
    registry.set_extension_available("chat-bridge", false);
    assert_eq!(registry.unavailable_extensions(), vec!["chat-bridge".to_string()]);
    let unreachable = host.read_signal_named(task.id, "app.answer", "answer").await.unwrap_err();
    let text = unreachable.to_string();
    assert_eq!(
        text,
        "owner_unavailable: signal app.answer is owned by extension chat-bridge, whose process is not reachable"
    );
    assert!(!text.contains("does not exist"), "不许混成 missing_task：{text}");
    assert_eq!(host.load(task.id).await.unwrap().unwrap().id, task.id, "任务还在");
    // 同版本的值不需要扩展代码：进程不在也读得出来（schema 是注册表的）。
    host.signal(task.id, &answer_v2_no_migrator(), "same", json!({ "text": "x", "tone": "dry" }))
        .await
        .unwrap();
    assert_eq!(
        host.read_signal_named(task.id, "app.answer", "same").await.unwrap(),
        Some(SignalState::Value(json!({ "text": "x", "tone": "dry" }))),
        "不可达只挡迁移，不挡同版本读取"
    );
    // 定义缺失是另一格：no_definition。
    let absent = host.read_signal_named(task.id, "app.ghost", "answer").await.unwrap_err();
    assert!(absent.to_string().starts_with("no_definition: "), "{absent}");

    // 进程回来：同一条旧值按当前版本迁出来。
    registry.set_extension_available("chat-bridge", true);
    assert!(registry.unavailable_extensions().is_empty());
    assert_eq!(
        host.read_signal_named(task.id, "app.answer", "answer").await.unwrap(),
        Some(SignalState::Value(json!({ "text": "42", "tone": "plain" })))
    );

    drop(host);
    drop(session);
}

/// v2 的 schema 与 [`answer_v2_definition`] 相同，但**不带** `migrate`（同版本值用）。
fn answer_v2_no_migrator() -> SignalToken {
    define_signal(
        "app.answer",
        2,
        json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "tone": { "type": "string" },
            },
            "required": ["text", "tone"],
        }),
    )
    .unwrap()
}

#[tokio::test]
async fn c160_deadline_paths_are_closed_and_marked_expired() {
    let path = temp_db("deadline");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let token = answer();

    // 组合 1：key 已经因 deadline 过期（memo `{expired:true}`）→ 再投 closed（expired 先于值校验？不：
    // 步骤 2 的值校验仍在前面，合法值才走到步骤 3 的 expired）。
    let task = started_task(&clock, &host, 2).await;
    let until = 1_000 + 100;
    host.sleep_signals(task.id, vec![token.key("answer").unwrap()], Some(until), json!({}))
        .await
        .unwrap();
    clock.advance(200);
    let resumed = running(host.reserve(task.id, Some(&definition("pi.agent")), None).await.unwrap());
    assert_eq!(tasks::wake(&resumed), Some(&json!({ "reason": "expired" })));
    let stored = host.load(task.id).await.unwrap().unwrap();
    assert!(signals::is_expired(&stored, "app.answer", "answer"));
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "text": "late" })).await.unwrap(),
        SignalResult::Closed,
        "过期 key 的迟到投递是 closed"
    );
    assert!(host.read_signal(task.id, &token, "answer").await.unwrap()
        == Some(SignalState::Expired));

    // 组合 2：任务正睡在这个 key 上但 `until` 已过 → closed，同一次提交把 key 标 expired
    // （不写值）。睡着的任务还没被预留时走这一格。
    let task = started_task(&clock, &host, 2).await;
    let until = clock.now_ms() + 100;
    host.sleep_signals(task.id, vec![token.key("answer").unwrap()], Some(until), json!({}))
        .await
        .unwrap();
    clock.advance(200);
    assert_eq!(
        host.signal(task.id, &token, "answer", json!({ "text": "too late" })).await.unwrap(),
        SignalResult::Closed
    );
    let stored = host.load(task.id).await.unwrap().unwrap();
    assert!(
        signals::is_expired(&stored, "app.answer", "answer"),
        "closed 的同一次提交把 key 标 expired"
    );
    assert!(!signals::has_value(&stored, "app.answer", "answer"), "不写值");

    // 组合 3：deadline 换了新 key 之后，旧 key 的 closed 不影响新 key。
    let task = started_task(&clock, &host, 2).await;
    host.sleep_signals(
        task.id,
        vec![token.key("answer").unwrap()],
        Some(clock.now_ms() + 100),
        json!({}),
    )
    .await
    .unwrap();
    clock.advance(200);
    let resumed = running(host.reserve(task.id, Some(&definition("pi.agent")), None).await.unwrap());
    assert_eq!(tasks::wake(&resumed), Some(&json!({ "reason": "expired" })));
    host.sleep_signals(task.id, vec![token.key("answer-2").unwrap()], None, json!({}))
        .await
        .unwrap();
    assert_eq!(
        host.signal(task.id, &token, "answer-2", json!({ "text": "second" })).await.unwrap(),
        SignalResult::Delivered
    );

    drop(host);
    drop(session);
}
