//! #160 G：自定义扩展任务相位 × 引擎 kill -9 的恢复窗口。
//!
//! 票面 G 的「自定义扩展任务」一栏：pending/running 由 a1_/a2_ 系列覆盖（见
//! docs/chaos-matrix-160g.md 的映射表），本文件补**两个此前没有 kill -9 窗口的格**：
//!
//! - `waiting`：父任务等在子任务上时杀引擎，重开后子任务先跑、父任务从 checkpoint 续跑，
//!   崩溃前的相位不重跑；
//! - `completing`：终局已被 completing hold 接住（spec §5.5 rule 4）时杀引擎，重开后
//!   自有工作排干才 finalize，outcome 原样落终态，abort handler 从未运行。
//!
//! 崩溃 = 同一 storage 上丢掉全部内存态再开（协议 §3）。判据名带 `g160_` 前缀。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::NewTask;
use pi_durable::session::Session;
use pi_durable::tasks::defs::{FnAbort, FnPhase, HandlerFut, PhaseHandler};
use pi_durable::tasks::registry::StaticRegistry;
use pi_durable::tasks::{status, JoinPolicy, NextState, Scheduler, TaskRegistry, TaskRecord, TaskRuntime, TaskSpec, TaskStatus};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-g160t-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn phase<F>(f: F) -> Arc<dyn PhaseHandler>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync + 'static,
{
    Arc::new(FnPhase(f))
}

fn abort<F>(f: F) -> Arc<dyn pi_durable::tasks::defs::AbortHandler>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync + 'static,
{
    Arc::new(FnAbort(f))
}

fn spec(
    name: &str,
    phases: Vec<(&str, Arc<dyn PhaseHandler>)>,
    abort_handler: Arc<dyn pi_durable::tasks::defs::AbortHandler>,
) -> Arc<TaskSpec> {
    Arc::new(TaskSpec::new(
        name,
        1,
        phases.into_iter().map(|(key, value)| (key.to_string(), value)),
        abort_handler,
    ))
}

async fn conversation(session: &Session, id: i64) {
    session
        .commit(
            vec![pi_durable::StorageWrite::Conversation(json!({ "id": id }))],
            Default::default(),
        )
        .await
        .unwrap();
}

async fn open_scheduler(
    path: &PathBuf,
    clock: Arc<dyn Clock>,
    registry: Arc<dyn TaskRegistry>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let scheduler = Scheduler::open_default(session.clone(), clock, registry)
        .await
        .expect("打开调度器");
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
    status(record).expect("状态")
}

fn tasks_of(path: &PathBuf) -> Vec<TaskRecord> {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_tasks(&pi_durable::TaskQuery::default(), 200, None)
        .unwrap()
        .unwrap();
    page.items
        .iter()
        .map(|value| serde_json::from_value(value.clone()).unwrap())
        .collect()
}

// ── 格：waiting × 引擎 kill -9 ────────────────────────────────────────

/// 子任务 spec：跑一次 `one` 相位并完成。日志证明它恰好跑一次。
fn child_spec(log: Arc<Mutex<Vec<String>>>) -> Arc<TaskSpec> {
    spec(
        "g.child",
        vec![(
            "one",
            phase(move |_task, rt| {
                let log = log.clone();
                Box::pin(async move {
                    log.lock().unwrap().push("child".to_string());
                    rt.finish(json!({ "status": "completed", "result": null }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    )
}

/// 父任务 spec：`work` 相位生一个子任务并转 `Waiting`；醒来后 `wait` 相位收尾。
fn parent_spec(log: Arc<Mutex<Vec<String>>>) -> Arc<TaskSpec> {
    let work_log = log.clone();
    let wait_log = log.clone();
    spec(
        "g.parent",
        vec![
            (
                "work",
                phase(move |_task, rt| {
                    let log = work_log.clone();
                    Box::pin(async move {
                        log.lock().unwrap().push("work".to_string());
                        let child = NewTask::new(2, "g.child", json!({ "phase": "one" }));
                        rt.spawn_children(
                            vec![child],
                            Vec::new(),
                            Vec::new(),
                            |ids| {
                                Some(NextState::Waiting {
                                    on: ids.children.clone(),
                                    policy: JoinPolicy::AllSettled,
                                    checkpoint: json!({ "phase": "wait" }),
                                })
                            },
                            |_ids| Ok(Vec::new()),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            ),
            (
                "wait",
                phase(move |_task, rt| {
                    let log = wait_log.clone();
                    Box::pin(async move {
                        log.lock().unwrap().push("wait".to_string());
                        rt.finish(json!({ "status": "completed", "result": null }))
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            ),
        ],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    )
}

#[tokio::test]
async fn g160_kill9_at_waiting_resumes_the_parent_without_rerunning_work() {
    let path = temp_db("waiting");
    let clock = Arc::new(ManualClock::new(1_000));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));

    // 第一趟：父任务跑到 Waiting（子任务故意没有定义 → 阻塞着，父任务等得住）。
    let (session, scheduler) = open_scheduler(
        &path,
        clock.clone(),
        Arc::new(StaticRegistry::new(vec![parent_spec(log.clone())])),
    )
    .await;
    conversation(&session, 2).await;
    let parent = scheduler
        .host()
        .create(NewTask::new(2, "g.parent", json!({ "phase": "work" })))
        .await
        .unwrap();
    scheduler.drive().await.unwrap();
    let record = load(&scheduler, parent.id).await;
    assert_eq!(status_of(&record), TaskStatus::Waiting, "必须真到 waiting 再杀");
    assert_eq!(&*log.lock().unwrap(), &["work".to_string()]);
    // kill -9：丢掉全部内存态。
    drop(scheduler);
    drop(session);

    // 重开：注册表补上子任务定义 → 子任务跑 → 父任务从 wait 相位续跑。
    let (session, scheduler) = open_scheduler(
        &path,
        clock.clone(),
        Arc::new(StaticRegistry::new(vec![
            parent_spec(log.clone()),
            child_spec(log.clone()),
        ])),
    )
    .await;
    let record = loop {
        scheduler.drive().await.unwrap();
        let record = load(&scheduler, parent.id).await;
        if status_of(&record) == TaskStatus::Terminal {
            break record;
        }
    };
    drop(session);

    // ① 续跑不重跑：work 只在崩溃前跑过一次，wait 只在恢复后跑一次。
    assert_eq!(
        &*log.lock().unwrap(),
        &["work".to_string(), "child".to_string(), "wait".to_string()],
        "① 崩溃前的相位不重跑，子任务恰好一次"
    );
    // ② 已终态不重跑：再驱动一轮，日志与状态不动。
    let _ = scheduler.drive().await;
    assert_eq!(
        &*log.lock().unwrap(),
        &["work".to_string(), "child".to_string(), "wait".to_string()]
    );
    let after = load(&scheduler, parent.id).await;
    assert_eq!(status_of(&after), TaskStatus::Terminal);
    assert_eq!(after.state["outcome"]["status"], json!("completed"));
    // ⑤ task graph 全终态，没有半状态。
    for task in tasks_of(&path) {
        assert_eq!(status_of(&task), TaskStatus::Terminal, "⑤ {task:?}");
    }
}

// ── 格：completing × 引擎 kill -9 ─────────────────────────────────────

#[tokio::test]
async fn g160_kill9_at_completing_finalizes_the_held_outcome_and_never_runs_abort() {
    let path = temp_db("completing");
    let clock = Arc::new(ManualClock::new(1_000));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let abort_log = Arc::new(Mutex::new(Vec::<String>::new()));

    // 第一趟：finish 相位已提交终局（completed），自有子任务还活着 → completing hold。
    let finish_log = log.clone();
    let parent = spec(
        "g.parent",
        vec![(
            "finish",
            phase(move |_task, rt| {
                let log = finish_log.clone();
                Box::pin(async move {
                    log.lock().unwrap().push("finish".to_string());
                    rt.finish(json!({ "status": "completed", "result": { "v": 7 } }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        {
            let abort_log = abort_log.clone();
            abort(move |_task, _rt| {
                let abort_log = abort_log.clone();
                Box::pin(async move {
                    abort_log.lock().unwrap().push("abort".to_string());
                    Ok(())
                })
            })
        },
    );
    let (session, scheduler) = open_scheduler(
        &path,
        clock.clone(),
        Arc::new(StaticRegistry::new(vec![parent])),
    )
    .await;
    conversation(&session, 2).await;
    let parent_task = scheduler
        .host()
        .create(NewTask::new(2, "g.parent", json!({ "phase": "finish" })))
        .await
        .unwrap();
    // 子任务没有定义 → pending 活着，把终局 hold 在 completing。
    let mut child_new = NewTask::new(2, "g.child", json!({ "phase": "one" }));
    child_new.owner = Some(parent_task.id);
    let child = scheduler.host().create(child_new).await.unwrap();
    scheduler.drive().await.unwrap();
    let held = load(&scheduler, parent_task.id).await;
    assert_eq!(status_of(&held), TaskStatus::Completing, "必须真到 completing 再杀");
    assert_eq!(held.state["outcome"]["status"], json!("completed"));
    // kill -9：丢掉全部内存态。
    drop(scheduler);
    drop(session);

    // 重开：子任务有了定义 → 跑完排干 → 父任务 finalize 到终态。
    let (session, scheduler) = open_scheduler(
        &path,
        clock.clone(),
        Arc::new(StaticRegistry::new(vec![child_spec(log.clone())])),
    )
    .await;
    let record = loop {
        scheduler.drive().await.unwrap();
        let record = load(&scheduler, parent_task.id).await;
        if status_of(&record) == TaskStatus::Terminal {
            break record;
        }
    };
    drop(session);

    // ① 续跑不重跑：finish 相位只在崩溃前跑过一次。
    assert_eq!(&*log.lock().unwrap(), &["finish".to_string(), "child".to_string()]);
    // ② outcome 原样落终态，重启不把它变成 abort/restart。
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert_eq!(record.state["outcome"]["result"]["v"], json!(7));
    // ④/② abort handler 从未运行（completing 的终局不许被崩溃改写成 abort）。
    assert!(abort_log.lock().unwrap().is_empty(), "abort handler 不许跑");
    // ⑤ 子任务也终态；再驱动一轮不动。
    let _ = scheduler.drive().await;
    assert_eq!(status_of(&load(&scheduler, parent_task.id).await), TaskStatus::Terminal);
    assert_eq!(status_of(&load(&scheduler, child.id).await), TaskStatus::Terminal);
    assert_eq!(&*log.lock().unwrap(), &["finish".to_string(), "child".to_string()]);
}

// 附：`Value` 在 helper 签名里用过，这里钉住避免未使用告警误报。
#[allow(dead_code)]
fn _value_pin(_: Value) {}
