//! 票 #133（A1）的判据：任务记录的全语义 / 状态机 / memos / restarts / 生命周期章。
//!
//! 这些测试都跑在**真的 SQLite 文件**上：`kill -9` 用「同一 storage 上不 `close()` 就直接丢掉，
//! 再开一条会话」模拟（协议 §3 允许的模拟方式）。判据名一律带 `a1_` 前缀。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_chord::context::Context;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, ReserveOutcome, TaskHost};
use pi_durable::session::{
    CommitObservation, CommitObserver, CommitOptions, CommitPublication, ObserverRegistry, Session,
};
use pi_durable::tasks::{
    self, BlockedReason, JoinPolicy, MigratedTask, NextState, Resolution, TaskDefinition,
    TaskMigrator, TaskStatus,
};
use pi_durable::types::{AbortReason, TaskRecord};
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-a1-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
}

fn open_host(path: &Path, clock: Arc<dyn Clock>) -> (Arc<Session>, TaskHost) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let host = TaskHost::new(session.clone(), clock);
    (session, host)
}

async fn conversation(session: &Session, id: i64) {
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": id }))],
            CommitOptions::default(),
        )
        .await
        .expect("建会话");
}

fn definition(kind: &str, version: i64) -> TaskDefinition {
    TaskDefinition::new(kind, version)
}

/// 预留必须是 `Running`，否则这条测试的前提就不成立。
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

#[derive(Clone, Default)]
struct Recorder {
    publications: Arc<Mutex<Vec<CommitPublication>>>,
}

impl CommitObserver for Recorder {
    fn advance(&self, publication: &CommitPublication, _context: &Context) {
        self.publications.lock().unwrap().push(publication.clone());
    }
    fn end(&self, _end: &pi_chord::watch::WatchEnd) {}
}

fn recording_session(path: &Path, recorder: &Recorder) -> (Arc<Session>, CommitObservation) {
    let registry = ObserverRegistry::new();
    // 句柄必须活到测试结束：`CommitObservation` 一放手就摘掉观察者。
    let observation = registry.attach(Arc::new(recorder.clone()));
    let session = Arc::new(Session::with_observers(
        pi_durable::Storage::open(path).expect("打开库"),
        registry,
    ));
    (session, observation)
}

// ── 判据 1：崩溃 → 重开 → restarts +1，从最后 checkpoint 续跑，state 不变 ────────────

#[tokio::test]
async fn a1_a_crashed_running_task_reopens_as_pending_with_one_more_restart_and_the_same_checkpoint() {
    let path = temp_db("crash-reopen");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;

    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "prepare" })))
        .await
        .expect("建任务");
    let reserved = running(
        host.reserve(task.id, Some(&definition("pi.agent", 1)), None)
            .await
            .expect("首次预留"),
    );
    assert_eq!(tasks::status(&reserved).unwrap(), TaskStatus::Running);
    assert_eq!(reserved.started_at, Some(1_000));
    assert_eq!(reserved.restarts, None);

    // 任务推进了一个 checkpoint（新阶段），这是进度 → 计数保持「没有」。
    clock.advance(10);
    let effect = host
        .commit_state(
            task.id,
            NextState::Running {
                checkpoint: json!({ "phase": "effect", "attempt": 1 }),
            },
        )
        .await
        .expect("写新 checkpoint");
    assert_eq!(checkpoint(&effect), json!({ "phase": "effect", "attempt": 1 }));
    assert_eq!(effect.restarts, None);

    // 「kill -9」：不 close，直接丢掉会话与存储。
    drop(host);
    drop(session);
    clock.advance(1_000);

    // 重开：只剩 pending + restarts 1，checkpoint 还是最后那个（不是最初的 prepare）。
    let (session, host) = open_host(&path, clock.clone());
    let live = host.open().await.expect("打开对账");
    let reopened = live
        .iter()
        .find(|record| record.id == task.id)
        .expect("任务还在");
    assert_eq!(tasks::status(reopened).unwrap(), TaskStatus::Pending);
    assert_eq!(reopened.restarts, Some(1));
    assert_eq!(checkpoint(reopened), json!({ "phase": "effect", "attempt": 1 }));
    assert_eq!(reopened.started_at, Some(1_000), "startedAt 跨 reopen 沿用原值");

    // 「续跑」：预留回 running，checkpoint（= 相位）不变。
    let resumed = running(
        host.reserve(task.id, Some(&definition("pi.agent", 1)), None)
            .await
            .expect("重开后的预留"),
    );
    assert_eq!(tasks::status(&resumed).unwrap(), TaskStatus::Running);
    assert_eq!(checkpoint(&resumed), json!({ "phase": "effect", "attempt": 1 }));
    assert_eq!(resumed.restarts, Some(1));
    assert_eq!(resumed.started_at, Some(1_000), "跨等待/重开都不重盖 startedAt");

    // 再崩一次 → 2。
    drop(host);
    drop(session);
    let (session, host) = open_host(&path, clock.clone());
    let live = host.open().await.expect("第二次对账");
    let again = live.iter().find(|record| record.id == task.id).unwrap();
    assert_eq!(again.restarts, Some(2), "连续两次崩溃要数得出来");
    drop(host);
    drop(session);
}

// ── 判据 1 的对侧：正常关闭不算崩溃 ─────────────────────────────────────────────

#[tokio::test]
async fn a1_a_graceful_close_writes_running_tasks_back_without_counting_a_restart() {
    let path = temp_db("graceful-close");
    let clock = Arc::new(ManualClock::new(10));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "start" })))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.agent", 1)), None).await.unwrap());

    assert_eq!(host.close().await.unwrap(), 1);
    drop(host);
    drop(session);

    let (session, host) = open_host(&path, clock.clone());
    let closed = host.load(task.id).await.unwrap().expect("还在");
    assert_eq!(tasks::status(&closed).unwrap(), TaskStatus::Pending, "close 写回 pending");
    assert_eq!(closed.restarts, None, "close 不加计数（只有真崩才加）");
    drop(host);
    drop(session);
}

// ── 判据 2：memos 是 first-writer-wins，并发候选拿同一个 durable 赢家 ───────────────

#[tokio::test]
async fn a1_two_concurrent_memo_candidates_share_the_first_durable_winner_across_reopen() {
    let path = temp_db("memo-race");
    let clock = Arc::new(ManualClock::new(5));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.tool", json!({ "phase": "call" })))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.tool", 1)), None).await.unwrap());

    // 两个候选同时打进来。锁把两次读改写串起来：先到的写、后到的读到赢家直接返回。
    let (first, second) = tokio::join!(
        host.memo(task.id, "charge/receipt", json!({ "id": "first" })),
        host.memo(task.id, "charge/receipt", json!({ "id": "second" })),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first, second, "两个并发候选必须拿到同一个 durable 赢家");
    assert!(
        first == json!({ "id": "first" }) || first == json!({ "id": "second" }),
        "赢家只能是某个候选本体：{first}"
    );

    // 第三次候选（顺序）也必须让位。
    let third = host
        .memo(task.id, "charge/receipt", json!({ "id": "third" }))
        .await
        .unwrap();
    assert_eq!(third, first, "first-writer-wins：后来的候选永远不改写赢家");
    assert_eq!(
        host.read_memo(task.id, "charge/receipt").await.unwrap(),
        Some(first.clone())
    );

    // 跨 checkpoint（新相位）存活。
    host.commit_state(
        task.id,
        NextState::Running {
            checkpoint: json!({ "phase": "execute" }),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        host.read_memo(task.id, "charge/receipt").await.unwrap(),
        Some(first.clone())
    );

    // 重开后读到的是同一个值。
    drop(host);
    drop(session);
    let (session, host) = open_host(&path, clock.clone());
    host.open().await.unwrap();
    assert_eq!(
        host.read_memo(task.id, "charge/receipt").await.unwrap(),
        Some(first.clone()),
        "memo 跨重启存活，且赢家不变"
    );
    drop(host);
    drop(session);
}

// ── 判据 3：terminal 的 memos 与执行 checkpoint 不再出现 ────────────────────────────

#[tokio::test]
async fn a1_a_terminal_replacement_drops_memos_and_the_execution_checkpoint() {
    let path = temp_db("terminal-drops");
    let clock = Arc::new(ManualClock::new(100));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "charge" })))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.agent", 1)), None).await.unwrap());
    host.memo(task.id, "receipt", json!({ "id": "r1" })).await.unwrap();

    // 崩一次，把 restarts 弄成 1：terminal 之后它也应当消失。
    drop(host);
    drop(session);
    let (session, host) = open_host(&path, clock.clone());
    let live = host.open().await.unwrap();
    let before = live.iter().find(|record| record.id == task.id).unwrap();
    assert_eq!(before.restarts, Some(1));
    assert!(before.memos.is_some(), "终态前 memos 在");
    assert_eq!(checkpoint(before), json!({ "phase": "charge" }));

    clock.advance(50);
    let terminal = host
        .terminate(
            task.id,
            json!({ "status": "completed", "result": { "entryId": 9 } }),
        )
        .await
        .expect("写终态");
    assert_eq!(tasks::status(&terminal).unwrap(), TaskStatus::Terminal);
    assert!(terminal.memos.is_none(), "terminal 记录不再带 memos");
    assert!(terminal.restarts.is_none(), "terminal 记录不再带 restarts");
    assert!(
        terminal.state.get("checkpoint").is_none(),
        "terminal 记录不再带执行 checkpoint：{}",
        terminal.state
    );
    assert_eq!(
        terminal.state.get("outcome").cloned(),
        Some(json!({ "status": "completed", "result": { "entryId": 9 } })),
        "结局本身要留下来（终态是回执）"
    );
    assert_eq!(terminal.started_at, Some(100));
    assert_eq!(terminal.ended_at, Some(150));

    // 再读一遍库里的那一份（不是内存里那份）。
    let stored = host.load(task.id).await.unwrap().unwrap();
    assert_eq!(stored, terminal);
    drop(host);
    drop(session);
}

// ── 生命周期纪律：startedAt 一次、跨等待 / reopen / completing 沿用；endedAt 只在 terminal

#[tokio::test]
async fn a1_lifecycle_times_are_stamped_once_by_the_injected_clock_and_carry_over() {
    let path = temp_db("lifecycle");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "prepare" })))
        .await
        .unwrap();
    assert_eq!(task.started_at, None, "从没跑过就没有 startedAt");
    assert_eq!(task.ended_at, None);

    clock.advance(7);
    let running_record =
        running(host.reserve(task.id, Some(&definition("pi.agent", 1)), None).await.unwrap());
    assert_eq!(running_record.started_at, Some(1_007), "第一次进 running 盖章");

    clock.advance(7);
    let waiting = host
        .commit_state(
            task.id,
            NextState::Waiting {
                checkpoint: json!({ "phase": "await" }),
                on: vec![99],
                policy: JoinPolicy::AllSettled,
            },
        )
        .await
        .unwrap();
    assert_eq!(waiting.started_at, Some(1_007), "跨等待沿用原值");
    assert_eq!(waiting.ended_at, None);

    // 跨 reopen：等待中的任务不被对账改写，重开后预留仍是同一个盖章。
    drop(host);
    drop(session);
    clock.advance(10_000);
    let (session, host) = open_host(&path, clock.clone());
    host.open().await.unwrap();
    let resumed = running(host.reserve(task.id, Some(&definition("pi.agent", 1)), None).await.unwrap());
    assert_eq!(resumed.started_at, Some(1_007), "跨 reopen 的首次 running 不重盖");
    assert_eq!(resumed.ended_at, None);

    clock.advance(7);
    let holding = host
        .commit_state(
            task.id,
            NextState::Completing {
                outcome: json!({ "status": "completed", "result": { "entryId": 3 } }),
            },
        )
        .await
        .unwrap();
    assert_eq!(holding.started_at, Some(1_007), "completing hold 沿用原值");
    assert_eq!(holding.ended_at, None, "completing 不是 terminal，不盖 endedAt");

    clock.advance(7);
    let terminal = host
        .commit_state(
            task.id,
            NextState::Terminal {
                outcome: json!({ "status": "completed", "result": { "entryId": 3 } }),
            },
        )
        .await
        .unwrap();
    assert_eq!(terminal.started_at, Some(1_007));
    assert_eq!(terminal.ended_at, Some(11_028), "endedAt 只在进 terminal 时盖");
    drop(host);
    drop(session);
}

#[tokio::test]
async fn a1_a_task_that_never_ran_has_only_ended_at() {
    let path = temp_db("orphan-times");
    let clock = Arc::new(ManualClock::new(42));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "prepare" })))
        .await
        .unwrap();

    clock.advance(8);
    let orphaned = host
        .terminate(
            task.id,
            json!({ "status": "orphaned", "reason": "missing_task" }),
        )
        .await
        .unwrap();
    assert_eq!(orphaned.started_at, None, "从没进过 running 的任务只有 endedAt");
    assert_eq!(orphaned.ended_at, Some(50));
    drop(host);
    drop(session);
}

// ── restarts 的纪律：只有「任务自己换过状态」才清零；memo / 同 checkpoint 不算 ─────

#[tokio::test]
async fn a1_restarts_clear_only_on_a_state_the_task_itself_changes() {
    let path = temp_db("restarts-progress");
    let clock = Arc::new(ManualClock::new(1));
    let mut session: Arc<Session>;
    let mut host: TaskHost;
    {
        let opened = open_host(&path, clock.clone());
        session = opened.0;
        host = opened.1;
    }
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "charge" })))
        .await
        .unwrap();
    running(host.reserve(task.id, Some(&definition("pi.agent", 1)), None).await.unwrap());

    // 崩两次（每次都重开 + 预留），restarts 数到 2。
    for _ in 0..2 {
        drop(host);
        drop(session);
        let opened = open_host(&path, clock.clone());
        session = opened.0;
        host = opened.1;
        host.open().await.unwrap();
        running(host.reserve(task.id, Some(&definition("pi.agent", 1)), None).await.unwrap());
    }
    let counted = host.load(task.id).await.unwrap().unwrap();
    assert_eq!(counted.restarts, Some(2), "两次崩溃数得出来");

    // 写 memo 不是进度。
    host.memo(task.id, "note", json!("kept")).await.unwrap();
    assert_eq!(
        host.load(task.id).await.unwrap().unwrap().restarts,
        Some(2),
        "memo 不算进度"
    );

    // 同一个 checkpoint 再提交一次不是进度；`wake` 由预留写，这里手工摆一份，
    // 判据是「同 checkpoint → 原记录（含 wake）原样留着」。
    let mut seeded = counted.clone();
    seeded.state["wake"] = json!({ "reason": "time" });
    host.write(&seeded).await.unwrap();
    let same = host
        .commit_state(
            task.id,
            NextState::Running {
                checkpoint: json!({ "phase": "charge" }),
            },
        )
        .await
        .unwrap();
    assert_eq!(same.restarts, Some(2), "同 checkpoint 不算进度");
    assert_eq!(
        same.state.get("wake"),
        Some(&json!({ "reason": "time" })),
        "同 checkpoint 的提交保住任务没写的 wake"
    );

    // 换 checkpoint 才是进度：计数清零。
    let progressed = host
        .commit_state(
            task.id,
            NextState::Running {
                checkpoint: json!({ "phase": "effect" }),
            },
        )
        .await
        .unwrap();
    assert_eq!(progressed.restarts, None, "新 checkpoint 清掉计数");
    assert!(progressed.state.get("wake").is_none(), "换状态丢掉换来的 wake");
    drop(host);
    drop(session);
}

#[tokio::test]
async fn a1_an_abort_mark_starts_the_restart_count_over_and_a_request_replaces_restart() {
    let path = temp_db("abort-mark");
    let clock = Arc::new(ManualClock::new(1));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "pi.agent", json!({ "phase": "prepare" })))
        .await
        .unwrap();
    let mut record = host.load(task.id).await.unwrap().unwrap();
    record.restarts = Some(4);
    host.write(&record).await.unwrap();

    let marked = host.set_abort(task.id, Some(AbortReason::Restart)).await.unwrap();
    assert!(marked.abort_requested);
    assert_eq!(marked.abort_reason, Some(AbortReason::Restart));
    assert_eq!(marked.restarts, None, "abort 标记让计数重新开始");

    // 请求（无 reason）替换 restart 标记。
    let requested = host.set_abort(task.id, None).await.unwrap();
    assert!(requested.abort_requested);
    assert_eq!(requested.abort_reason, None, "请求替换 restart 标记");

    // 已经打过请求标记的记录再收到 restart 级联：不许把请求降级成 restart。
    let cascade = host.set_abort(task.id, Some(AbortReason::Restart)).await.unwrap();
    assert_eq!(cascade.abort_reason, None, "restart 不许覆盖一次请求");
    drop(host);
    drop(session);
}

// ── 记录全字段：owner / background / abandonOnRestart 落库且跨状态不可变 ────────────

#[tokio::test]
async fn a1_a_record_keeps_owner_background_and_abandon_on_restart_across_states() {
    let path = temp_db("record-fields");
    let clock = Arc::new(ManualClock::new(1));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let owner = host
        .create(NewTask::new(2, "pi.generation", json!({ "phase": "prepare" })))
        .await
        .unwrap();

    let mut spec = NewTask::new(2, "pi.tool", json!({ "phase": "call" }));
    spec.owner = Some(owner.id);
    spec.background = false;
    spec.abandon_on_restart = true;
    spec.input = json!({ "call": { "name": "bash" } });
    let child = host.create(spec).await.expect("子任务");
    assert_eq!(child.owner, Some(owner.id));
    assert!(!child.background);
    assert_eq!(child.abandon_on_restart, Some(true));

    let running = running(host.reserve(child.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    let stored = host.load(child.id).await.unwrap().unwrap();
    assert_eq!(stored.owner, Some(owner.id));
    assert!(!stored.background);
    assert_eq!(stored.abandon_on_restart, Some(true));

    // 线上形状照上游：camelCase，且 `abandonOnRestart` 是字面量 true。
    let value = serde_json::to_value(&stored).unwrap();
    assert_eq!(value["owner"], json!(owner.id));
    assert_eq!(value["background"], json!(false));
    assert_eq!(value["abandonOnRestart"], json!(true));
    assert!(value.get("abortReason").is_none());
    assert_eq!(value["state"]["status"], json!("running"));
    assert_eq!(running.owner, Some(owner.id));
    drop(host);
    drop(session);
}

// ── 判据 5（写路径）：迁移与 running 同一次提交 ─────────────────────────────────────

struct ChainMigrator {
    steps: Vec<i64>,
}

impl TaskMigrator for ChainMigrator {
    fn step(&self, from: i64, _input: &Value, checkpoint: &Value) -> Option<Result<MigratedTask, String>> {
        self.steps.contains(&from).then(|| {
            Ok(MigratedTask {
                input: json!({ "migrated_through": from }),
                checkpoint: json!({ "phase": "migrated", "from": from, "was": checkpoint }),
            })
        })
    }
}

#[tokio::test]
async fn a1_reserve_commits_a_chain_migration_and_running_in_one_publication() {
    let path = temp_db("migrate-reserve");
    let recorder = Recorder::default();
    let (session, observation) = recording_session(&path, &recorder);
    conversation(&session, 2).await;
    let clock = Arc::new(ManualClock::new(10));
    let host = TaskHost::new(session.clone(), clock);
    let task = host
        .create(NewTask {
            version: 1,
            ..NewTask::new(2, "ext.task", json!({ "phase": "prepare" }))
        })
        .await
        .unwrap();
    recorder.publications.lock().unwrap().clear();

    let definition = definition("ext.task", 3);
    let migrator = ChainMigrator { steps: vec![1, 2] };
    let reserved = running(
        host.reserve(task.id, Some(&definition), Some(&migrator))
            .await
            .expect("迁移 + 预留"),
    );
    assert_eq!(reserved.version, 3, "迁移后的版本是定义版本");
    assert_eq!(tasks::status(&reserved).unwrap(), TaskStatus::Running);
    assert_eq!(reserved.input, json!({ "migrated_through": 2 }), "相邻链走完两步");
    assert_eq!(
        checkpoint(&reserved),
        json!({ "phase": "migrated", "from": 2, "was": { "phase": "migrated", "from": 1, "was": { "phase": "prepare" } } })
    );

    // 原子：迁移 + running 只发布一次提交，里面只有一条 task 改动。
    let publications = recorder.publications.lock().unwrap().clone();
    assert_eq!(publications.len(), 1, "迁移与 running 必须同一次提交");
    assert_eq!(publications[0].changes.len(), 1);
    assert!(matches!(
        publications[0].changes[0],
        pi_durable::session::CommitChange::Task(_)
    ));
    drop(host);
    drop(session);
    drop(observation);
}

#[tokio::test]
async fn a1_a_blocked_reservation_writes_nothing() {
    let path = temp_db("blocked-no-write");
    let clock = Arc::new(ManualClock::new(1));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask {
            version: 3,
            ..NewTask::new(2, "ext.task", json!({ "phase": "prepare" }))
        })
        .await
        .unwrap();
    let before = host.load(task.id).await.unwrap().unwrap();

    // 旧定义读新记录 → task_too_old，记录一个字不写（版本不许被降级）。
    match host
        .reserve(task.id, Some(&definition("ext.task", 2)), None)
        .await
        .unwrap()
    {
        ReserveOutcome::Blocked { reason, message, record } => {
            assert_eq!(reason, BlockedReason::TaskTooOld);
            assert_eq!(reason.as_str(), "task_too_old");
            assert!(message.contains("version 2"), "文案要说清定义版本：{message}");
            assert_eq!(record, before);
        }
        other => panic!("期望 Blocked，得到 {other:?}"),
    }
    assert_eq!(host.load(task.id).await.unwrap().unwrap(), before, "Blocked 不落库");

    // 新定义但没有迁移步骤 → migration_failed（文案是上游那句原文）。
    match host
        .reserve(task.id, Some(&definition("ext.task", 4)), None)
        .await
        .unwrap()
    {
        ReserveOutcome::Blocked { reason, message, .. } => {
            assert_eq!(reason, BlockedReason::MigrationFailed);
            assert!(
                message.contains("Task ext.task version 4 has no migration from 3"),
                "{message}"
            );
        }
        other => panic!("期望 Blocked，得到 {other:?}"),
    }
    assert_eq!(host.load(task.id).await.unwrap().unwrap(), before);
    drop(host);
    drop(session);
}

// ── 判据 6：到 restartLimit，扩展 kind 被结算成 faulted ────────────────────────────

#[tokio::test]
async fn a1_reservation_at_the_restart_limit_faults_an_extension_kind() {
    let path = temp_db("restart-limit");
    let clock = Arc::new(ManualClock::new(1));
    let mut session: Arc<Session>;
    let mut host: TaskHost;
    {
        let opened = open_host(&path, clock.clone());
        session = opened.0;
        host = opened.1;
    }
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "ext.task", json!({ "phase": "prepare" })))
        .await
        .unwrap();
    let definition = definition("ext.task", 1);
    running(host.reserve(task.id, Some(&definition), None).await.unwrap());

    // 连续崩 4 次（每次都重开 + 预留），计数到 4；再崩一次到默认上限 5。
    for _ in 0..4 {
        drop(host);
        drop(session);
        let opened = open_host(&path, clock.clone());
        session = opened.0;
        host = opened.1;
        host.open().await.unwrap();
        running(host.reserve(task.id, Some(&definition), None).await.unwrap());
    }
    drop(host);
    drop(session);
    let opened = open_host(&path, clock.clone());
    session = opened.0;
    host = opened.1;
    host.open().await.unwrap();
    let at_limit = host.load(task.id).await.unwrap().unwrap();
    assert_eq!(at_limit.restarts, Some(5), "计数到默认上限");

    match host.reserve(task.id, Some(&definition), None).await.unwrap() {
        ReserveOutcome::Settled(settled) => {
            assert_eq!(tasks::status(&settled).unwrap(), TaskStatus::Terminal);
            assert_eq!(settled.state["outcome"]["status"], json!("failed"));
            assert_eq!(
                settled.state["outcome"]["error"]["detail"]["reason"],
                json!("restart_limit")
            );
            assert!(
                settled.state["outcome"]["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("was cut off 5 times without progress"),
                "{}",
                settled.state["outcome"]
            );
            assert!(settled.ended_at.is_some(), "faulted 也盖 endedAt");
            assert!(settled.memos.is_none());
        }
        other => panic!("到上限应被结算，得到 {other:?}"),
    }
    drop(host);
    drop(session);
}

// ── 纯机器：Resolution 的形状（判据 4 的纯部分在 tasks_version.rs，这里留一条 smoke） ──

#[test]
fn a1_resolution_of_a_matching_definition_is_ready_and_a_missing_one_is_blocked() {
    let record = TaskRecord {
        id: 1,
        conversation_id: 2,
        kind: "ext.task".to_string(),
        version: 2,
        input: json!({}),
        owner: None,
        background: false,
        abort_requested: false,
        abort_reason: None,
        abandon_on_restart: None,
        started_at: None,
        ended_at: None,
        restarts: None,
        state: json!({ "status": "pending", "checkpoint": {} }),
        memos: None,
    };
    assert!(matches!(
        tasks::resolve(&record, Some(&definition("ext.task", 2)), None),
        Resolution::Ready(_)
    ));
    match tasks::resolve(&record, None, None) {
        Resolution::Blocked { reason, .. } => assert_eq!(reason, BlockedReason::MissingTask),
        other => panic!("{other:?}"),
    }
}