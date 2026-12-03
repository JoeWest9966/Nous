//! 票 #157 的判据：**derived blocked 三原因**（`missing_task` / `task_too_old` /
//! `migration_failed`）+ **abort blocked → terminal `orphaned`** + **调度器自写结局的内置任务结算**。
//!
//! 纪律（票面原话）：
//!
//! - `blocked` **不是持久化状态**：`tasks.status` 的 CHECK 里没有它，这一条用 SQL 断言；
//! - 失败迁移**只报一次**，只有 Registry 解析出**不同的定义身份/发布代次**才重试；
//! - `orphaned` 只在**真正 abort** 时出现（缺定义 / 只有 `restart` 标记都不算）；
//! - 调度器写 `orphaned` / `faulted` 时把 `pi.live` 上的 run / 槽 / 压缩状态一起收尾。
//!
//! 崩溃用「丢掉内存态、同一份库再开」模拟（协议 §3）；时间走 [`ManualClock`]。
//! 判据名一律带 `s157_` 前缀。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, TaskHost};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::{
    AbortHandler, AbortOutcome, BlockedReason, FnAbort, FnPhase, HandlerFut, MigratedTask,
    NextState, PhaseHandler, RecordingReports, RestartLimit, Scheduler, StaticRegistry,
    TaskDefinition, TaskMigrator, TaskRegistry, TaskRuntime, TaskSpec, TaskStatus,
};
use pi_durable::types::TaskRecord;
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-s157-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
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

fn phase<F>(f: F) -> Arc<dyn PhaseHandler>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync + 'static,
{
    Arc::new(FnPhase(f))
}

fn abort<F>(f: F) -> Arc<dyn AbortHandler>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync + 'static,
{
    Arc::new(FnAbort(f))
}

fn spec(
    name: &str,
    version: i64,
    phases: Vec<(&str, Arc<dyn PhaseHandler>)>,
    abort: Arc<dyn AbortHandler>,
) -> Arc<TaskSpec> {
    Arc::new(TaskSpec::new(
        name,
        version,
        phases.into_iter().map(|(key, value)| (key.to_string(), value)),
        abort,
    ))
}

async fn open(
    path: &Path,
    registry: Arc<dyn TaskRegistry>,
    reports: Option<Arc<RecordingReports>>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let scheduler = match reports {
        Some(reports) => {
            Scheduler::open_with_reports(
                session.clone(),
                clock,
                registry,
                RestartLimit::default(),
                reports,
            )
            .await
            .expect("打开调度器")
        }
        None => Scheduler::open_default(session.clone(), clock, registry)
            .await
            .expect("打开调度器"),
    };
    (session, scheduler)
}

async fn load(scheduler: &Scheduler, id: i64) -> TaskRecord {
    scheduler
        .host()
        .load(id)
        .await
        .expect("读任务")
        .expect("任务存在")
}

fn status_of(record: &TaskRecord) -> TaskStatus {
    pi_durable::tasks::status(record).expect("状态")
}

fn outcome_status(record: &TaskRecord) -> String {
    record
        .state
        .get("outcome")
        .and_then(|outcome| outcome.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// 一次成功的迁移：把 `checkpoint.migratedFrom` 记上，好让判据看出迁移真的跑了。
struct CountingMigrator {
    calls: AtomicUsize,
    outcome: Result<(), String>,
}

impl CountingMigrator {
    fn new(outcome: Result<(), String>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            outcome,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl TaskMigrator for CountingMigrator {
    fn step(
        &self,
        from: i64,
        input: &Value,
        checkpoint: &Value,
    ) -> Option<Result<MigratedTask, String>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.outcome {
            Err(message) => Some(Err(message.clone())),
            Ok(()) => {
                let mut checkpoint = checkpoint.clone();
                if let Some(map) = checkpoint.as_object_mut() {
                    map.insert("migratedFrom".to_string(), json!(from));
                }
                Some(Ok(MigratedTask {
                    input: input.clone(),
                    checkpoint,
                }))
            }
        }
    }
}

// ── 判据 1 / 5：卸载定义 → 仍 pending + blocked: missing_task，装回后从原 checkpoint 续跑 ──

#[tokio::test]
async fn s157_missing_definition_keeps_the_task_pending_blocked_and_inactive_then_resumes() {
    let path = temp_db("missing");
    let ran = Arc::new(Mutex::new(Vec::<String>::new()));
    let worker = {
        let ran = ran.clone();
        spec(
            "worker",
            1,
            vec![
                (
                    "one",
                    phase({
                        let ran = ran.clone();
                        move |_task, _rt| {
                            let ran = ran.clone();
                            Box::pin(async move {
                                ran.lock().unwrap().push("one".to_string());
                                Ok(())
                            })
                        }
                    }),
                ),
                (
                    "two",
                    phase({
                        let ran = ran.clone();
                        move |_task, rt| {
                            let ran = ran.clone();
                            Box::pin(async move {
                                ran.lock().unwrap().push("two".to_string());
                                rt.finish(json!({ "status": "completed", "result": null }))
                                    .await
                                    .map_err(|error| error.to_string())?;
                                Ok(())
                            })
                        }
                    }),
                ),
            ],
            abort(|_task, _rt| Box::pin(async { Ok(()) })),
        )
    };
    let registry = Arc::new(StaticRegistry::new(vec![worker.clone()]));

    let (session, scheduler) = open(&path, registry.clone(), None).await;
    conversation(&session, 2).await;
    let task = scheduler
        .host()
        .create(NewTask::new(2, "worker", json!({ "phase": "two" })))
        .await
        .expect("建任务");
    let before = serde_json::to_value(load(&scheduler, task.id).await).unwrap();

    // 卸载定义（扩展没了）。
    registry.publish(Vec::<Arc<TaskSpec>>::new());
    scheduler.registry_changed();
    scheduler.drive().await.expect("调度");

    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Pending, "blocked 不是状态：仍是 pending");
    assert_eq!(
        serde_json::to_value(&record).unwrap(),
        before,
        "blocked 时 durable record 一个字都不写（不落 blocked 状态、不改版本）"
    );
    let inspection = scheduler.inspect().await.expect("inspect");
    assert_eq!(inspection.len(), 1);
    assert_eq!(inspection[0].blocked, Some(BlockedReason::MissingTask));
    assert!(
        inspection[0]
            .blocked_error
            .as_deref()
            .unwrap_or("")
            .contains("no registered definition"),
        "{:?}",
        inspection[0].blocked_error
    );
    assert!(
        !scheduler.wake().await.expect("wake").active,
        "被定义挡住的 pending 不算 active（默认不唤醒宿主）"
    );
    assert!(ran.lock().unwrap().is_empty(), "blocked 不跑任务代码");
    // 仍阻塞普通 idle：`wait_for_idle` 不会把它当收场（任务还在图里、还是 pending）。
    scheduler.wait_for_idle(None).await.expect("等 idle");
    assert_eq!(
        scheduler.inspect().await.expect("inspect").len(),
        1,
        "blocked 任务仍 live、仍阻塞普通 idle"
    );
    assert_eq!(status_of(&load(&scheduler, task.id).await), TaskStatus::Pending);

    // 装回**兼容**定义：从原 checkpoint（two）续跑，不重跑 one。
    registry.publish(vec![worker.clone()]);
    scheduler.registry_changed();
    assert!(
        scheduler.wake().await.expect("wake").active,
        "可用定义发布后 onWake 报 active（宿主不必轮询）"
    );
    scheduler.drive().await.expect("调度");
    assert_eq!(&*ran.lock().unwrap(), &["two".to_string()]);
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(outcome_status(&record), "completed");
}

// ── 判据 2：存储版本高于当前定义 → task_too_old，只阻塞这一条 ─────────────────────

#[tokio::test]
async fn s157_task_too_old_blocks_only_that_task_and_the_library_still_opens() {
    let path = temp_db("too-old");
    let older = spec(
        "worker",
        1,
        vec![(
            "run",
            phase(|_t, rt| {
                Box::pin(async move {
                    rt.finish(json!({ "status": "completed", "result": null }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        abort(|_t, _rt| Box::pin(async { Ok(()) })),
    );
    let other = spec(
        "other",
        1,
        vec![(
            "run",
            phase(|_t, rt| {
                Box::pin(async move {
                    rt.finish(json!({ "status": "completed", "result": null }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        abort(|_t, _rt| Box::pin(async { Ok(()) })),
    );
    let registry = Arc::new(StaticRegistry::new(vec![older, other]));

    let (session, scheduler) = open(&path, registry, None).await;
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "worker", json!({ "phase": "run" }));
    new.version = 2; // 新版写的记录，当前定义是 version 1
    let blocked_task = scheduler.host().create(new).await.expect("建任务");
    let fine = scheduler
        .host()
        .create(NewTask::new(2, "other", json!({ "phase": "run" })))
        .await
        .expect("建另一条");

    scheduler.drive().await.expect("调度");

    let inspection = scheduler.inspect().await.expect("inspect");
    assert_eq!(inspection.len(), 1, "只有还没终态的那条在图里");
    assert_eq!(inspection[0].id, blocked_task.id);
    assert_eq!(inspection[0].blocked, Some(BlockedReason::TaskTooOld));
    assert_eq!(status_of(&load(&scheduler, blocked_task.id).await), TaskStatus::Pending);
    assert_eq!(
        status_of(&load(&scheduler, fine.id).await),
        TaskStatus::Terminal,
        "只阻塞该任务：整库与其它任务照常打开 / 运行"
    );
}

// ── 判据 3：迁移失败只报一次；无变化发布不重试；新定义身份才重试；成功时 migrated+running 原子 ──

#[tokio::test]
async fn s157_failed_migration_reports_once_and_retries_only_for_a_new_definition_identity() {
    let path = temp_db("migration");
    let reports = RecordingReports::new();
    let failing = CountingMigrator::new(Err("migrate blew up".to_string()));
    let failing_spec = Arc::new(
        TaskSpec::new(
            "worker",
            2,
            [(
                "run".to_string(),
                phase(|task: TaskRecord, rt| {
                    Box::pin(async move {
                        // 迁移成功时：一条记录里同时是 version 2 与 running（原子）。
                        assert_eq!(task.version, 2, "迁移后的版本与 running 同一次提交");
                        assert_eq!(
                            task.state.get("status").and_then(Value::as_str),
                            Some("running"),
                        );
                        assert_eq!(
                            task.state
                                .get("checkpoint")
                                .and_then(|checkpoint| checkpoint.get("migratedFrom"))
                                .and_then(Value::as_i64),
                            Some(1)
                        );
                        rt.finish(json!({ "status": "completed", "result": null }))
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            )],
            abort(|_t, _rt| Box::pin(async { Ok(()) })),
        )
        .with_migrator(failing.clone()),
    );
    let registry = Arc::new(
        StaticRegistry::new(vec![failing_spec.clone()]).with_owner("worker", "demo-ext"),
    );

    let (session, scheduler) = open(&path, registry.clone(), Some(reports.clone())).await;
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "worker", json!({ "phase": "run" }));
    new.version = 1;
    let task = scheduler.host().create(new).await.expect("建任务");

    scheduler.drive().await.expect("调度");
    assert_eq!(failing.calls(), 1, "预留时跑了一次迁移");
    assert_eq!(reports.kinds(), vec!["migration_failed"]);
    assert_eq!(
        reports.values()[0]["extension"], "demo-ext",
        "报告归属装出这个定义的扩展"
    );
    assert_eq!(
        reports.values()[0]["task"]["id"],
        json!(task.id),
        "报告带稳定 taskId"
    );
    let inspection = scheduler.inspect().await.expect("inspect");
    assert_eq!(inspection[0].blocked, Some(BlockedReason::MigrationFailed));
    assert_eq!(
        status_of(&load(&scheduler, task.id).await),
        TaskStatus::Pending,
        "迁移失败不终态化"
    );

    // 同一个定义对象再发布一次：身份不变 → 不重跑 migrate、不再报。
    registry.publish(vec![failing_spec.clone()]);
    scheduler.registry_changed();
    scheduler.drive().await.expect("调度");
    assert_eq!(failing.calls(), 1, "无变化的发布不重跑 migrate");
    assert_eq!(reports.kinds().len(), 1, "同一条身份只报一次 migration_failed");

    // 换了一个定义对象（同版本、新 migrator）：身份变了 → 重试一次，成功。
    let succeeding = CountingMigrator::new(Ok(()));
    let succeeding_spec = Arc::new(
        TaskSpec::new(
            "worker",
            2,
            [(
                "run".to_string(),
                phase(|task: TaskRecord, rt| {
                    Box::pin(async move {
                        assert_eq!(task.version, 2);
                        assert_eq!(
                            task.state.get("status").and_then(Value::as_str),
                            Some("running"),
                        );
                        rt.finish(json!({ "status": "completed", "result": null }))
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            )],
            abort(|_t, _rt| Box::pin(async { Ok(()) })),
        )
        .with_migrator(succeeding.clone()),
    );
    registry.publish(vec![succeeding_spec]);
    scheduler.registry_changed();
    scheduler.drive().await.expect("调度");
    assert_eq!(succeeding.calls(), 1, "换了定义身份才重试");
    assert_eq!(failing.calls(), 1, "旧 migrator 不再被调用");
    assert_eq!(reports.kinds().len(), 1, "成功重试不追加报告");
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(record.version, 2);
    drop(session);
}

// ── 判据 4：SQL 断言找不到持久化 status=blocked；reopen 后按当前 Registry 重算 ──────

#[tokio::test]
async fn s157_blocked_is_never_persisted_and_reopen_recomputes_it_from_the_registry() {
    let path = temp_db("derived");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, None).await;
    conversation(&session, 2).await;
    let task = scheduler
        .host()
        .create(NewTask::new(2, "worker", json!({ "phase": "run" })))
        .await
        .expect("建任务");
    scheduler.drive().await.expect("调度");
    let blocked_record = serde_json::to_value(load(&scheduler, task.id).await).unwrap();
    drop(scheduler);
    drop(session);

    // SQL 判据（不同源）：tasks.status 里没有 blocked；schema 的 CHECK 也拒它（负向哨兵）。
    {
        use pi_chord::sqlite::SqliteExecutor;
        let storage = pi_durable::Storage::open(&path).expect("打开库");
        let db = storage.store().db();
        let count = db
            .get("SELECT COUNT(*) AS n FROM tasks WHERE status = 'blocked'", &[])
            .expect("查库")
            .expect("一行");
        assert_eq!(count.get("n").and_then(|n| n.as_i64()), Some(0));
        assert!(
            db.exec("UPDATE tasks SET status = 'blocked'").is_err(),
            "CHECK 必须拒绝持久化 status=blocked"
        );
        let states = db
            .all("SELECT json_extract(record, '$.state.status') AS state FROM tasks", &[])
            .expect("查库");
        assert!(
            states.iter().all(|row| row
                .get("state")
                .and_then(|state| state.as_str())
                .map(|state| state != "blocked")
                .unwrap_or(true)),
            "{states:?}"
        );
    }

    // reopen：换一份**更旧**的定义 → 同一份记录现在派生 `task_too_old`，记录仍一字不差。
    let older = spec(
        "worker",
        0,
        vec![("run", phase(|_t, _rt| Box::pin(async { Ok(()) })))],
        abort(|_t, _rt| Box::pin(async { Ok(()) })),
    );
    let registry = Arc::new(StaticRegistry::new(vec![older]));
    let (session, scheduler) = open(&path, registry, None).await;
    let inspection = scheduler.inspect().await.expect("inspect");
    assert_eq!(
        inspection[0].blocked,
        Some(BlockedReason::TaskTooOld),
        "reason 随 Registry 重算，不需要写 blocked 状态"
    );
    assert_eq!(
        serde_json::to_value(load(&scheduler, task.id).await).unwrap(),
        blocked_record,
        "reopen 不改记录"
    );
    assert_eq!(status_of(&load(&scheduler, task.id).await), TaskStatus::Pending);
    drop(session);
}

// ── 判据 6：blocked 且无 active/owned → abort 当次提交 terminal orphaned，handler 0 次 ──

#[tokio::test]
async fn s157_aborting_a_blocked_task_settles_orphaned_in_the_marking_commit_without_a_handler() {
    let path = temp_db("orphan-direct");
    let aborted = Arc::new(AtomicUsize::new(0));
    let newer = {
        let aborted = aborted.clone();
        spec(
            "worker",
            3,
            vec![("run", phase(|_t, _rt| Box::pin(async { Ok(()) })))],
            abort(move |_t, _rt| {
                let aborted = aborted.clone();
                Box::pin(async move {
                    aborted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }),
        )
    };
    // 注册表里装的是 version 3，记录是 version 4 → 定义接不下（task_too_old）。
    let registry = Arc::new(StaticRegistry::new(vec![newer]));
    let (session, scheduler) = open(&path, registry, None).await;
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "worker", json!({ "phase": "run" }));
    new.version = 4;
    let task = scheduler.host().create(new).await.expect("建任务");

    assert_eq!(
        scheduler.abort_task(task.id).await.expect("abort"),
        AbortOutcome::Terminal
    );
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal, "不进 completing hold");
    assert_eq!(outcome_status(&record), "orphaned");
    assert_eq!(
        record.state["outcome"]["reason"], "task_too_old",
        "orphaned 的 reason 就是 blocked reason"
    );
    assert!(record.abort_requested, "marking commit 与终态同一次提交");
    assert_eq!(aborted.load(Ordering::SeqCst), 0, "abort handler 一次都不跑");
    assert!(scheduler.inspect().await.expect("inspect").is_empty());
}

// ── 判据 7：只有 restart 标记 / 只有定义缺失都不 orphaned；真 abort 才 orphaned ─────

#[tokio::test]
async fn s157_restart_mark_does_not_orphan_but_a_real_abort_does() {
    let path = temp_db("restart");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, None).await;
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "worker", json!({ "phase": "run" }));
    new.abandon_on_restart = true;
    let task = scheduler.host().create(new).await.expect("建任务");

    scheduler.drive().await.expect("调度");
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Pending, "缺定义 + 只有 restart：不 orphaned");
    assert!(record.abort_requested);
    assert_eq!(
        record.abort_reason,
        Some(pi_durable::types::AbortReason::Restart)
    );
    assert_eq!(outcome_status(&record), "", "不是终态");

    // 真 abort：请求替换 restart 标记 → 定义接不下 → terminal orphaned。
    scheduler.abort_task(task.id).await.expect("abort");
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(outcome_status(&record), "orphaned");
    assert_eq!(record.state["outcome"]["reason"], "missing_task");
    assert_eq!(record.abort_reason, None, "请求替换了 restart 标记");
}

// ── 判据 8a：generation 被调度器 orphaned / faulted：inputs、run、runFailure 各自收尾 ──

const CONVERSATION: i64 = 2;
const LIVE_ID: i64 = 100;

async fn live_scene(session: &Session, value: Value) {
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::DocumentCreate {
                    id: LIVE_ID,
                    record: pi_durable::harness::generation::live_record(LIVE_ID, CONVERSATION),
                    content: DocumentContent::Base { version: 0, value },
                },
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hi", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": CONVERSATION,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .expect("会话 + pi.live");
}

async fn live_value(scheduler: &Scheduler) -> Value {
    scheduler
        .read_document(LIVE_ID)
        .await
        .expect("读 pi.live")
        .expect("pi.live 在")
        .value
}

#[tokio::test]
async fn s157_an_orphaned_generation_settles_inputs_and_clears_run_with_a_run_failure() {
    let path = temp_db("generation-orphan");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, None).await;
    live_scene(&session, json!({})).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("建 generation 任务");
    // 这一轮的控制面指向它。
    scheduler
        .commit_writes(vec![StorageWrite::DocumentChange {
            id: LIVE_ID,
            content: DocumentContent::Base {
                version: 0,
                value: json!({
                    "run": { "taskId": task.id, "inputs": [200], "turns": 0, "first": 5 },
                    "generation": { "attempt": 1 },
                    "tools": [{
                        "callId": "call-1",
                        "name": "bash",
                        "status": "running",
                        "taskId": 999
                    }],
                }),
            },
        }])
        .await
        .expect("写 pi.live");

    scheduler.abort_task(task.id).await.expect("abort");
    let record = load(&scheduler, task.id).await;
    assert_eq!(outcome_status(&record), "orphaned");

    let live = live_value(&scheduler).await;
    assert!(live.get("run").is_none(), "run 删掉");
    assert!(live.get("generation").is_none(), "generation 删掉");
    assert!(live.get("tools").is_none(), "tools 删掉");
    assert_eq!(live["runFailure"]["reason"], "orphaned");
    assert_eq!(live["runFailure"]["detail"], "missing_task");
    assert_eq!(live["runFailure"]["inputs"], json!([200]));
    assert_eq!(live["runFailure"]["taskId"], json!(task.id));

    let submission = scheduler
        .host()
        .submission(200)
        .await
        .expect("读 submission")
        .expect("存在");
    assert_eq!(submission["status"], "unanswered", "输入按原因结算");
    assert_eq!(submission["reason"], "missing_task");
}

#[tokio::test]
async fn s157_a_faulted_generation_does_not_retroactively_fail_an_answered_run() {
    // (a) faulted 且答案还没落：输入 unanswered + reason faulted。
    let path = temp_db("generation-faulted");
    let boom = spec(
        "pi.generation",
        1,
        vec![(
            "request",
            phase(|_t, _rt| Box::pin(async move { Err("boom".to_string()) })),
        )],
        abort(|_t, _rt| Box::pin(async { Ok(()) })),
    );
    let registry = Arc::new(StaticRegistry::new(vec![boom]));
    let (session, scheduler) = open(&path, registry, None).await;
    live_scene(&session, json!({})).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("建任务");
    scheduler
        .commit_writes(vec![StorageWrite::DocumentChange {
            id: LIVE_ID,
            content: DocumentContent::Base {
                version: 0,
                value: json!({ "run": { "taskId": task.id, "inputs": [200], "turns": 0 } }),
            },
        }])
        .await
        .expect("写 pi.live");
    scheduler.drive().await.expect("调度");
    let record = load(&scheduler, task.id).await;
    assert_eq!(outcome_status(&record), "faulted");
    let live = live_value(&scheduler).await;
    assert!(live.get("run").is_none());
    assert_eq!(live["runFailure"]["reason"], "faulted");
    assert_eq!(live["runFailure"]["detail"], "boom");
    let submission = scheduler
        .host()
        .submission(200)
        .await
        .expect("读")
        .expect("在");
    assert_eq!(submission["status"], "unanswered");
    assert_eq!(submission["reason"], "faulted");
    drop(session);

    // (b) 已经答过（`finish` 相位 / 输入已 done）：不被 retroactively 改成失败。
    let path = temp_db("generation-answered");
    let boom = spec(
        "pi.generation",
        1,
        vec![(
            "finish",
            phase(|_t, _rt| Box::pin(async move { Err("late boom".to_string()) })),
        )],
        abort(|_t, _rt| Box::pin(async { Ok(()) })),
    );
    let registry = Arc::new(StaticRegistry::new(vec![boom]));
    let (session, scheduler) = open(&path, registry, None).await;
    live_scene(&session, json!({})).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "finish" }),
        ))
        .await
        .expect("建任务");
    scheduler
        .commit_writes(vec![
            StorageWrite::Submission(json!({
                "id": 200,
                "conversationId": CONVERSATION,
                "type": "input",
                "status": "done",
                "entry": 5,
                "answer": 7,
            })),
            StorageWrite::DocumentChange {
                id: LIVE_ID,
                content: DocumentContent::Base {
                    version: 0,
                    value: json!({ "run": { "taskId": task.id, "inputs": [200], "turns": 1 } }),
                },
            },
        ])
        .await
        .expect("写答案 + pi.live");
    scheduler.drive().await.expect("调度");
    let record = load(&scheduler, task.id).await;
    assert_eq!(outcome_status(&record), "faulted", "任务自己的错还是 faulted");
    let live = live_value(&scheduler).await;
    assert!(live.get("run").is_none(), "run 照样清掉");
    assert!(
        live.get("runFailure").is_none(),
        "已回答的 run 不写 runFailure（不 retroactively 改成失败）"
    );
    let submission = scheduler
        .host()
        .submission(200)
        .await
        .expect("读")
        .expect("在");
    assert_eq!(submission["status"], "done", "已答 submission 不被改成失败");
    assert_eq!(submission["answer"], 7);
    drop(session);
}

// ── 判据 8b / 8c：tool 槽标 done 不伪造 entry；compaction 状态不留 running ────────

#[tokio::test]
async fn s157_an_orphaned_tool_marks_its_slot_done_without_faking_a_result_entry() {
    let path = temp_db("tool-orphan");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, None).await;
    live_scene(&session, json!({})).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.tool",
            json!({ "phase": "execute" }),
        ))
        .await
        .expect("建工具任务");
    scheduler
        .commit_writes(vec![StorageWrite::DocumentChange {
            id: LIVE_ID,
            content: DocumentContent::Base {
                version: 0,
                value: json!({
                    "tools": [{
                        "callId": "call-1",
                        "name": "bash",
                        "status": "running",
                        "output": "half",
                        "taskId": task.id
                    }],
                }),
            },
        }])
        .await
        .expect("写 pi.live");

    scheduler.abort_task(task.id).await.expect("abort");
    let live = live_value(&scheduler).await;
    assert_eq!(live["tools"][0]["status"], "done", "槽标 done");
    assert!(
        live["tools"][0].get("entry").is_none(),
        "不伪造普通结果 entry"
    );
    assert!(live["tools"][0].get("output").is_none(), "跑动中的输出清掉");
    assert_eq!(live["tools"][0]["taskId"], json!(task.id), "槽仍指着这条任务");
}

#[tokio::test]
async fn s157_an_orphaned_compaction_leaves_no_running_status() {
    let path = temp_db("compaction-orphan");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, None).await;
    live_scene(&session, json!({})).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.compaction",
            json!({ "phase": "summarize" }),
        ))
        .await
        .expect("建压缩任务");
    scheduler
        .commit_writes(vec![StorageWrite::DocumentChange {
            id: LIVE_ID,
            content: DocumentContent::Base {
                version: 0,
                value: json!({
                    "compactions": [{
                        "taskId": task.id,
                        "trigger": "manual",
                        "blocking": false,
                        "attempt": 1
                    }],
                }),
            },
        }])
        .await
        .expect("写 pi.live");

    scheduler.abort_task(task.id).await.expect("abort");
    let live = live_value(&scheduler).await;
    assert!(
        live.get("compactions").is_none(),
        "不留永远 running 的压缩状态"
    );
    assert_eq!(
        live["compactionFailure"]["taskId"],
        json!(task.id),
        "失败展示按 §8.7：留下一条 compactionFailure"
    );
    assert_eq!(live["compactionFailure"]["error"], "missing_task");
}

// ── 判据 10：worker 崩溃但定义仍在 ≠ missing_task；迁移器不可达 ≠ 定义缺失 ──────────

#[tokio::test]
async fn s157_a_crash_with_the_definition_still_present_is_not_missing_task() {
    let path = temp_db("crash-def-present");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, None).await;
    conversation(&session, 2).await;
    // 崩溃前：记录停在 running（进程死掉留下的样子）。
    let host = TaskHost::new(session.clone(), Arc::new(ManualClock::new(1_000)));
    let task = host
        .create(NewTask::new(2, "worker", json!({ "phase": "run" })))
        .await
        .expect("建任务");
    host.reserve(task.id, Some(&TaskDefinition::new("worker", 1)), None)
        .await
        .expect("进 running");
    drop(host);
    drop(scheduler);
    drop(session);

    // 重开：定义还在（进程监管的东西不在 durable record 里）→ 不是 missing_task。
    let finished = Arc::new(AtomicUsize::new(0));
    let worker = {
        let finished = finished.clone();
        spec(
            "worker",
            1,
            vec![(
                "run",
                phase(move |_t, rt| {
                    let finished = finished.clone();
                    Box::pin(async move {
                        finished.fetch_add(1, Ordering::SeqCst);
                        rt.finish(json!({ "status": "completed", "result": null }))
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            )],
            abort(|_t, _rt| Box::pin(async { Ok(()) })),
        )
    };
    let registry = Arc::new(StaticRegistry::new(vec![worker]));
    let (session, scheduler) = open(&path, registry, None).await;
    scheduler.drive().await.expect("调度");
    assert!(
        scheduler
            .inspect()
            .await
            .expect("inspect")
            .iter()
            .all(|item| item.blocked.is_none()),
        "worker 崩溃 + 定义仍在：不误报 missing_task"
    );
    assert_eq!(finished.load(Ordering::SeqCst), 1, "按 checkpoint 续跑");
    drop(session);

    // 迁移器那一步不可达（IPC 失败）：是 migration_failed，不是 missing_task、也不是 missing worker。
    let path = temp_db("migrate-unreachable");
    let unreachable = CountingMigrator::new(Err("extension worker is unreachable".to_string()));
    let spec_v2 = Arc::new(
        TaskSpec::new(
            "worker",
            2,
            vec![(
                "run".to_string(),
                phase(|_t, _rt| Box::pin(async { Ok(()) })),
            )],
            abort(|_t, _rt| Box::pin(async { Ok(()) })),
        )
        .with_migrator(unreachable.clone()),
    );
    let registry = Arc::new(StaticRegistry::new(vec![spec_v2]));
    let reports = RecordingReports::new();
    let (session, scheduler) = open(&path, registry, Some(reports.clone())).await;
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "worker", json!({ "phase": "run" }));
    new.version = 1;
    let task = scheduler.host().create(new).await.expect("建任务");
    scheduler.drive().await.expect("调度");
    let inspection = scheduler.inspect().await.expect("inspect");
    assert_eq!(
        inspection[0].blocked,
        Some(BlockedReason::MigrationFailed),
        "迁移承载者不可达按 migration_failed 报，不伪装成 missing_task"
    );
    assert_eq!(reports.kinds(), vec!["migration_failed"]);
    assert_eq!(status_of(&load(&scheduler, task.id).await), TaskStatus::Pending);
    drop(session);
}

// ── 判据 3 的副作用面：`task_outdated` 报告 + 交接（每次解析到的定义一次） ────────────

#[tokio::test]
async fn s157_a_running_invocation_reports_task_outdated_and_hands_over_to_a_capable_definition() {
    let path = temp_db("outdated");
    let reports = RecordingReports::new();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let registry: Arc<Mutex<Option<Arc<StaticRegistry>>>> = Arc::new(Mutex::new(None));
    let log = |seen: &Arc<Mutex<Vec<String>>>, what: &str| {
        seen.lock().unwrap().push(what.to_string());
    };

    // 旧定义 v1：one → two。里面两次发布：先更旧（接不下，报 task_outdated），再换新（交接）。
    let old = {
        let seen_one = seen.clone();
        let seen_two = seen.clone();
        let registry_one = registry.clone();
        let registry_two = registry.clone();
        spec(
            "worker",
            1,
            vec![
                (
                    "one",
                    phase(move |_task, rt| {
                        let seen = seen_one.clone();
                        let registry = registry_one.clone();
                        Box::pin(async move {
                            log(&seen, "old-one");
                            if let Some(registry) = registry.lock().unwrap().as_ref() {
                                let older = Arc::new(TaskSpec::new(
                                    "worker",
                                    0,
                                    [
                                        (
                                            "one".to_string(),
                                            phase(|_t, _rt| Box::pin(async { Ok(()) })),
                                        ),
                                        (
                                            "two".to_string(),
                                            phase(|_t, _rt| Box::pin(async { Ok(()) })),
                                        ),
                                    ],
                                    abort(|_t, _rt| Box::pin(async { Ok(()) })),
                                ));
                                registry.publish(vec![older]);
                            }
                            rt.commit(
                                Some(NextState::Running {
                                    checkpoint: json!({ "phase": "two" }),
                                }),
                                Vec::new(),
                            )
                            .await
                            .map_err(|error| error.to_string())?;
                            Ok(())
                        })
                    }),
                ),
                (
                    "two",
                    phase(move |_task, rt| {
                        let seen = seen_two.clone();
                        let registry = registry_two.clone();
                        Box::pin(async move {
                            log(&seen, "old-two");
                            // 换一份能接这条记录的同版本新定义：下一个 phase 边界交接。
                            if let Some(registry) = registry.lock().unwrap().as_ref() {
                                registry.publish(vec![capable(seen.clone())]);
                            }
                            rt.commit(
                                Some(NextState::Running {
                                    checkpoint: json!({ "phase": "three" }),
                                }),
                                Vec::new(),
                            )
                            .await
                            .map_err(|error| error.to_string())?;
                            Ok(())
                        })
                    }),
                ),
            ],
            abort(|_t, _rt| Box::pin(async { Ok(()) })),
        )
    };
    fn capable(seen: Arc<Mutex<Vec<String>>>) -> Arc<TaskSpec> {
        let mut phases: Vec<(&str, Arc<dyn PhaseHandler>)> = Vec::new();
        for name in ["one", "two"] {
            let seen = seen.clone();
            phases.push((
                Box::leak(name.to_string().into_boxed_str()) as &'static str,
                phase(move |_t, _rt| {
                    let seen = seen.clone();
                    Box::pin(async move {
                        seen.lock().unwrap().push("new-should-not-run".to_string());
                        Ok(())
                    })
                }),
            ));
        }
        let seen = seen.clone();
        phases.push((
            "three",
            phase(move |_t, rt| {
                let seen = seen.clone();
                Box::pin(async move {
                    seen.lock().unwrap().push("new-three".to_string());
                    rt.finish(json!({ "status": "completed", "result": null }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        ));
        spec("worker", 1, phases, abort(|_t, _rt| Box::pin(async { Ok(()) })))
    }

    let registry_inner = Arc::new(StaticRegistry::new(vec![old]));
    *registry.lock().unwrap() = Some(registry_inner.clone());
    let (session, scheduler) = open(&path, registry_inner, Some(reports.clone())).await;
    conversation(&session, 2).await;
    let task = scheduler
        .host()
        .create(NewTask::new(2, "worker", json!({ "phase": "one" })))
        .await
        .expect("建任务");
    scheduler.drive().await.expect("调度");

    // 更旧的定义接不下 → 不交接，继续跑旧定义；只报一次 `task_outdated(task_too_old)`。
    assert_eq!(reports.kinds(), vec!["task_outdated"]);
    assert_eq!(reports.values()[0]["reason"], "task_too_old");
    assert_eq!(
        reports.values()[0]["task"]["id"],
        json!(task.id),
        "报告带稳定 taskId"
    );
    // 能接的新定义出现后交接：旧定义的 two 跑完，新定义只管 three。
    assert_eq!(
        &*seen.lock().unwrap(),
        &[
            "old-one".to_string(),
            "old-two".to_string(),
            "new-three".to_string()
        ],
        "交接不是替换运行中的代码：旧 invocation 跑完当前相位就写回 pending"
    );
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(outcome_status(&record), "completed");
    assert_eq!(reports.kinds().len(), 1, "同一个解析到的定义只报一次");
}

// ── 判据 6 的后半：有 live owned work 时等它排干再 orphaned，**不进 completing hold** ──

#[tokio::test]
async fn s157_abort_waits_for_owned_work_to_drain_before_settling_orphaned() {
    let path = temp_db("orphan-drain");
    let aborted = Arc::new(AtomicUsize::new(0));
    let child = {
        let aborted = aborted.clone();
        spec(
            "child",
            1,
            vec![(
                "run",
                phase(|_t, rt| {
                    // 有定义、能跑：先 park 在信号上，好让父任务的 abort 发生在「owned 还活着」时。
                    Box::pin(async move {
                        rt.sleep_until(999_000, json!({ "phase": "run" }))
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            )],
            abort(move |_t, rt| {
                let aborted = aborted.clone();
                Box::pin(async move {
                    aborted.fetch_add(1, Ordering::SeqCst);
                    rt.finish(json!({ "status": "aborted" }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )
    };
    // 父任务没有定义（会被 orphan），子任务有定义并停在 owned 状态（向父任务级联 abort）。
    let registry = Arc::new(StaticRegistry::new(vec![child]));
    let (session, scheduler) = open(&path, registry, None).await;
    conversation(&session, 2).await;
    let parent = scheduler
        .host()
        .create(NewTask::new(2, "parent", json!({ "phase": "run" })))
        .await
        .expect("建父任务");
    let mut child_new = NewTask::new(2, "child", json!({ "phase": "run" }));
    child_new.owner = Some(parent.id);
    let owned = scheduler.host().create(child_new).await.expect("建子任务");
    // 先把子任务跑到 sleeping（owned work 活着）。
    scheduler.drive().await.expect("调度");
    assert_eq!(
        status_of(&load(&scheduler, owned.id).await),
        TaskStatus::Sleeping
    );

    assert_eq!(
        scheduler.abort_task(parent.id).await.expect("abort"),
        AbortOutcome::Terminal
    );
    assert_eq!(
        aborted.load(Ordering::SeqCst),
        1,
        "owned work 按级联跑一次 abort handler（不是被跳过）"
    );
    let owned_record = load(&scheduler, owned.id).await;
    assert_eq!(status_of(&owned_record), TaskStatus::Terminal);
    assert_eq!(outcome_status(&owned_record), "aborted");

    let record = load(&scheduler, parent.id).await;
    assert_eq!(
        status_of(&record),
        TaskStatus::Terminal,
        "排干后直接终态，不留在 completing hold"
    );
    assert_eq!(outcome_status(&record), "orphaned");
    assert_eq!(record.state["outcome"]["reason"], "missing_task");
}
