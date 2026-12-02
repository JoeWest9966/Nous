//! 票 #135（A2）的判据：调度器 + abort 级联 + 结构化并发。
//!
//! 崩溃用「同一 storage 上丢掉内存态（drop Session/Host/Scheduler）再开」模拟（协议 §3）。
//! 时间一律走 [`ManualClock`]；任务定义用闭包包成 handler 注入 [`StaticRegistry`]。
//! 判据名一律带 `a2_` 前缀。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, TaskHost};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::{
    AbortHandler, CommitError, FnAbort, FnPhase, HandlerFut, JoinPolicy, NextState, PhaseHandler,
    Scheduler, StaticRegistry, TaskDefinition, TaskRegistry, TaskRuntime, TaskSpec, TaskStatus,
};
use pi_durable::types::TaskRecord;
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-a2-{tag}-{}-{}.sqlite",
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
    phases: Vec<(&str, Arc<dyn PhaseHandler>)>,
    abort: Arc<dyn AbortHandler>,
) -> Arc<TaskSpec> {
    Arc::new(TaskSpec::new(
        name,
        1,
        phases.into_iter().map(|(key, value)| (key.to_string(), value)),
        abort,
    ))
}

fn registry(specs: Vec<Arc<TaskSpec>>) -> Arc<dyn TaskRegistry> {
    Arc::new(StaticRegistry::new(specs))
}

async fn open_scheduler(
    path: &Path,
    clock: Arc<dyn Clock>,
    registry: Arc<dyn TaskRegistry>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let scheduler = Scheduler::open_default(session.clone(), clock, registry)
        .await
        .expect("打开调度器");
    (session, scheduler)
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

// ── 判据 1a：崩溃 → 重开，活任务按 checkpoint 续跑（不重跑已过的相位） ─────────────

#[tokio::test]
async fn a2_crash_and_reopen_resumes_a_running_task_from_its_last_checkpoint() {
    let path = temp_db("resume");
    let clock = Arc::new(ManualClock::new(1_000));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));

    // 在崩溃前手工把任务推进到「running @ checkpoint two」。
    let session = Arc::new(Session::open(&path).expect("打开库"));
    let host = TaskHost::new(session.clone(), clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "resume", json!({ "phase": "one" })))
        .await
        .expect("建任务");
    host.reserve(task.id, Some(&TaskDefinition::new("resume", 1)), None)
        .await
        .expect("预留");
    host.commit_state(
        task.id,
        NextState::Running {
            checkpoint: json!({ "phase": "two" }),
        },
    )
    .await
    .expect("推进到 two");
    // kill -9：不 close，直接丢掉内存态。
    drop(host);
    drop(session);
    clock.advance(500);

    // 重开：running → pending + restarts+1，checkpoint 仍是 two。
    let log_phase = log.clone();
    let resume_spec = {
        let lp_one = log_phase.clone();
        let lp_two = log_phase.clone();
        spec(
            "resume",
            vec![
                (
                    "one",
                    phase(move |_task, _rt| {
                        let log = lp_one.clone();
                        Box::pin(async move {
                            log.lock().unwrap().push("one".to_string());
                            Ok(())
                        })
                    }),
                ),
                (
                    "two",
                    phase(move |_task, rt| {
                        let log = lp_two.clone();
                        Box::pin(async move {
                            log.lock().unwrap().push("two".to_string());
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
    };
    let (_session, scheduler) = open_scheduler(&path, clock.clone(), registry(vec![resume_spec])).await;
    scheduler.drive().await.expect("调度");

    assert_eq!(&*log.lock().unwrap(), &["two".to_string()], "只从 two 续跑，不重跑 one");
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(outcome_status(&record), "completed");
    assert_eq!(record.restarts, None, "推进过 checkpoint 的终态清掉 restarts");
}

// ── 判据 1b：已 abort 的任务重开后不再跑 run，只跑 abort handler 一次 ─────────────

#[tokio::test]
async fn a2_crash_and_reopen_does_not_run_an_aborted_task_again() {
    let path = temp_db("aborted");
    let clock = Arc::new(ManualClock::new(1_000));
    let run_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let abort_log = Arc::new(Mutex::new(Vec::<String>::new()));

    let session = Arc::new(Session::open(&path).expect("打开库"));
    let host = TaskHost::new(session.clone(), clock.clone());
    conversation(&session, 2).await;
    let task = host
        .create(NewTask::new(2, "aborted", json!({ "phase": "work" })))
        .await
        .expect("建任务");
    host.reserve(task.id, Some(&TaskDefinition::new("aborted", 1)), None)
        .await
        .expect("预留");
    host.set_abort(task.id, None).await.expect("请求 abort");
    drop(host);
    drop(session);

    let run_log2 = run_log.clone();
    let abort_log2 = abort_log.clone();
    let aborted_spec = spec(
        "aborted",
        vec![(
            "work",
            phase(move |_task, _rt| {
                let log = run_log2.clone();
                Box::pin(async move {
                    log.lock().unwrap().push("work".to_string());
                    Ok(())
                })
            }),
        )],
        abort(move |_task, rt| {
            let log = abort_log2.clone();
            Box::pin(async move {
                log.lock().unwrap().push("abort".to_string());
                rt.finish(json!({ "status": "aborted", "reason": "user" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    );
    let (_session, scheduler) = open_scheduler(&path, clock.clone(), registry(vec![aborted_spec])).await;
    scheduler.drive().await.expect("调度");

    assert!(run_log.lock().unwrap().is_empty(), "已 abort 的任务不再跑 run 相位");
    assert_eq!(&*abort_log.lock().unwrap(), &["abort".to_string()], "abort handler 只跑一次");
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(outcome_status(&record), "aborted");
}

// ── 判据 2：后台任务是普通 abort 的边界；显式 abort 才波及 ─────────────────────

#[tokio::test]
async fn a2_background_task_is_a_boundary_for_ordinary_abort_and_reachable_by_explicit_abort() {
    let path = temp_db("background");
    let clock = Arc::new(ManualClock::new(1_000));

    let park = spec(
        "park",
        vec![(
            "park",
            phase(|task, rt| {
                Box::pin(async move {
                    // 等一个永远不结束的 gate（另一个会话里的缺失定义任务）。
                    let gate = task.input.get("gate").and_then(Value::as_i64).unwrap_or(0);
                    rt.wait(vec![gate], JoinPolicy::AllSettled, json!({ "phase": "park" }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        abort(|_task, rt| {
            Box::pin(async move {
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    );
    let (session, scheduler) = open_scheduler(&path, clock.clone(), registry(vec![park])).await;
    conversation(&session, 2).await;
    conversation(&session, 3).await;

    // gate 在别的会话里、没有定义 → 永远 pending。
    let gate = scheduler
        .host()
        .create(NewTask::new(3, "gate", json!({ "phase": "x" })))
        .await
        .expect("gate");

    let mut fg_new = NewTask::new(2, "park", json!({ "phase": "park" }));
    fg_new.input = json!({ "gate": gate.id });
    let fg = scheduler.host().create(fg_new).await.expect("fg");

    let mut bg_new = NewTask::new(2, "park", json!({ "phase": "park" }));
    bg_new.input = json!({ "gate": gate.id });
    bg_new.background = true;
    let bg = scheduler.host().create(bg_new).await.expect("bg");

    scheduler.drive().await.expect("跑起来");
    assert_eq!(status_of(&load(&scheduler, fg.id).await), TaskStatus::Waiting);
    assert_eq!(status_of(&load(&scheduler, bg.id).await), TaskStatus::Waiting);

    // 普通会话 abort：只标 fg，不碰 background 的 bg。
    scheduler.abort_conversation(2, false).await.expect("普通 abort");
    assert_eq!(status_of(&load(&scheduler, fg.id).await), TaskStatus::Terminal);
    let bg_after = load(&scheduler, bg.id).await;
    assert_eq!(status_of(&bg_after), TaskStatus::Waiting, "后台任务不被普通 abort 波及");
    assert!(!bg_after.abort_requested, "后台任务没被标 abort");

    // 显式 abort 后台任务：它自己被波及。
    let outcome = scheduler.abort_task(bg.id).await.expect("显式 abort");
    assert_eq!(outcome, pi_durable::tasks::AbortOutcome::Terminal);
    let bg_final = load(&scheduler, bg.id).await;
    assert_eq!(status_of(&bg_final), TaskStatus::Terminal);
    assert_eq!(outcome_status(&bg_final), "aborted");
}

// ── 判据 3a：failFast——一个失败，其余三个被 abort，waiter 读到 [aborted, aborted, failed, aborted] ──

#[tokio::test]
async fn a2_fail_fast_aborts_every_other_live_child_and_the_waiter_reads_their_outcomes() {
    let path = temp_db("failfast");
    let clock = Arc::new(ManualClock::new(1_000));
    let read = Arc::new(Mutex::new(Vec::<String>::new()));

    let payment = spec(
        "payment",
        vec![(
            "run",
            phase(|task, rt| {
                Box::pin(async move {
                    let fail = task
                        .input
                        .get("fail")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if fail {
                        rt.finish(json!({ "status": "failed", "error": { "message": "card expired" } }))
                            .await
                            .map_err(|error| error.to_string())?;
                    } else {
                        let gate = task.input.get("gate").and_then(Value::as_i64).unwrap_or(0);
                        rt.wait(vec![gate], JoinPolicy::AllSettled, json!({ "phase": "park" }))
                            .await
                            .map_err(|error| error.to_string())?;
                    }
                    Ok(())
                })
            }),
        )],
        abort(|_task, rt| {
            Box::pin(async move {
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    );

    let read2 = read.clone();
    let checkout = spec(
        "checkout",
        vec![
            (
                "start",
                phase(|task, rt| {
                    Box::pin(async move {
                        let on: Vec<i64> = task
                            .input
                            .get("on")
                            .and_then(Value::as_array)
                            .unwrap()
                            .iter()
                            .filter_map(Value::as_i64)
                            .collect();
                        rt.wait(on, JoinPolicy::FailFast, json!({ "phase": "decide" }))
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            ),
            (
                "decide",
                {
                    let read = read2.clone();
                    phase(move |task, rt| {
                        let read = read.clone();
                        Box::pin(async move {
                            let on: Vec<i64> = task
                                .input
                                .get("on")
                                .and_then(Value::as_array)
                                .unwrap()
                                .iter()
                                .filter_map(Value::as_i64)
                                .collect();
                            let outcomes = rt.outcomes(&on).await.map_err(|error| error.to_string())?;
                            let statuses: Vec<&str> = outcomes
                                .iter()
                                .map(|outcome| outcome.get("status").and_then(Value::as_str).unwrap_or("?"))
                                .collect();
                            read.lock().unwrap().push(statuses.join(","));
                            rt.finish(json!({ "status": "completed", "result": null }))
                                .await
                                .map_err(|error| error.to_string())?;
                            Ok(())
                        })
                    })
                },
            ),
        ],
        abort(|_task, rt| {
            Box::pin(async move {
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    );

    let (session, scheduler) =
        open_scheduler(&path, clock.clone(), registry(vec![payment, checkout])).await;
    conversation(&session, 2).await;
    conversation(&session, 3).await;
    let gate = scheduler
        .host()
        .create(NewTask::new(3, "gate", json!({ "phase": "x" })))
        .await
        .expect("gate");

    let checkout_task = scheduler
        .host()
        .create(NewTask::new(2, "checkout", json!({ "phase": "start" })))
        .await
        .expect("checkout");
    let mut payments = Vec::new();
    for (index, fail) in [(0, false), (1, false), (2, true), (3, false)] {
        let mut new = NewTask::new(2, "payment", json!({ "phase": "run" }));
        new.owner = Some(checkout_task.id);
        new.input = json!({ "fail": fail, "gate": gate.id });
        let payment = scheduler.host().create(new).await.expect("payment");
        payments.push((index, payment));
    }
    // 把 on 写进 checkout 的 input（handler 读它）。
    let mut checkout_task = checkout_task;
    checkout_task.input = json!({ "on": payments.iter().map(|(_, t)| t.id).collect::<Vec<_>>() });
    scheduler.host().write(&checkout_task).await.expect("写 checkout input");

    scheduler.drive().await.expect("调度");

    let statuses: Vec<TaskStatus> = {
        let mut out = Vec::new();
        for (_, task) in &payments {
            out.push(status_of(&load(&scheduler, task.id).await));
        }
        out
    };
    assert_eq!(statuses, vec![TaskStatus::Terminal; 4], "四个 payment 全部终态");
    assert_eq!(
        &*read.lock().unwrap(),
        &["aborted,aborted,failed,aborted".to_string()],
        "checkout 读到 [aborted, aborted, failed, aborted]"
    );
    assert_eq!(status_of(&load(&scheduler, checkout_task.id).await), TaskStatus::Terminal);
}

// ── 判据 3b：any——一个完成即唤醒，其它不被标 ──────────────────────────────────

#[tokio::test]
async fn a2_any_wakes_on_the_first_terminal_task_and_does_not_mark_the_rest() {
    let path = temp_db("any");
    let clock = Arc::new(ManualClock::new(1_000));
    let woke = Arc::new(Mutex::new(false));

    let fast = spec(
        "fast",
        vec![(
            "run",
            phase(|_task, rt| {
                Box::pin(async move {
                    rt.finish(json!({ "status": "completed", "result": null }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    );
    let slow = spec(
        "slow",
        vec![(
            "run",
            phase(|task, rt| {
                Box::pin(async move {
                    let gate = task.input.get("gate").and_then(Value::as_i64).unwrap_or(0);
                    rt.wait(vec![gate], JoinPolicy::AllSettled, json!({ "phase": "park" }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    );
    let woke2 = woke.clone();
    let waiter = spec(
        "waiter",
        vec![
            (
                "start",
                phase(|task, rt| {
                    Box::pin(async move {
                        let on: Vec<i64> = task
                            .input
                            .get("on")
                            .and_then(Value::as_array)
                            .unwrap()
                            .iter()
                            .filter_map(Value::as_i64)
                            .collect();
                        rt.wait(on, JoinPolicy::Any, json!({ "phase": "decide" }))
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(())
                    })
                }),
            ),
            (
                "decide",
                {
                    let woke = woke2.clone();
                    phase(move |_task, rt| {
                        let woke = woke.clone();
                        Box::pin(async move {
                            *woke.lock().unwrap() = true;
                            rt.finish(json!({ "status": "completed", "result": null }))
                                .await
                                .map_err(|error| error.to_string())?;
                            Ok(())
                        })
                    })
                },
            ),
        ],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    );

    let (session, scheduler) =
        open_scheduler(&path, clock.clone(), registry(vec![fast, slow, waiter])).await;
    conversation(&session, 2).await;
    conversation(&session, 3).await;
    let gate = scheduler
        .host()
        .create(NewTask::new(3, "gate", json!({ "phase": "x" })))
        .await
        .expect("gate");
    let fast_task = scheduler
        .host()
        .create(NewTask::new(2, "fast", json!({ "phase": "run" })))
        .await
        .expect("fast");
    let mut slow_new = NewTask::new(2, "slow", json!({ "phase": "run" }));
    slow_new.input = json!({ "gate": gate.id });
    let slow_task = scheduler.host().create(slow_new).await.expect("slow");
    let mut waiter_new = NewTask::new(2, "waiter", json!({ "phase": "start" }));
    waiter_new.input = json!({ "on": [fast_task.id, slow_task.id] });
    let waiter_task = scheduler.host().create(waiter_new).await.expect("waiter");

    scheduler.drive().await.expect("调度");

    assert!(*woke.lock().unwrap(), "any 一完成 waiter 就醒了");
    assert_eq!(status_of(&load(&scheduler, waiter_task.id).await), TaskStatus::Terminal);
    let slow_record = load(&scheduler, slow_task.id).await;
    assert_eq!(status_of(&slow_record), TaskStatus::Waiting, "slow 还活着（any 不标其它）");
    assert!(!slow_record.abort_requested, "any 不标其它任务");
}

// ── 判据 4：abandon_on_restart——重开后以 restart 结算，abort handler 恰好一次 ─────

#[tokio::test]
async fn a2_abandon_on_restart_settles_with_restart_and_runs_the_abort_handler_exactly_once() {
    let path = temp_db("abandon");
    let clock = Arc::new(ManualClock::new(1_000));
    let run_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let abort_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let saw_reason = Arc::new(Mutex::new(false));

    let session = Arc::new(Session::open(&path).expect("打开库"));
    let host = TaskHost::new(session.clone(), clock.clone());
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "abandon", json!({ "phase": "work" }));
    new.abandon_on_restart = true;
    let task = host.create(new).await.expect("建任务");
    host.reserve(task.id, Some(&TaskDefinition::new("abandon", 1)), None)
        .await
        .expect("预留");
    drop(host);
    drop(session);

    let run_log2 = run_log.clone();
    let abort_log2 = abort_log.clone();
    let saw2 = saw_reason.clone();
    let abandon_spec = spec(
        "abandon",
        vec![(
            "work",
            phase(move |_task, _rt| {
                let log = run_log2.clone();
                Box::pin(async move {
                    log.lock().unwrap().push("work".to_string());
                    Ok(())
                })
            }),
        )],
        abort(move |task, rt| {
            let log = abort_log2.clone();
            let saw = saw2.clone();
            Box::pin(async move {
                log.lock().unwrap().push("abort".to_string());
                if task.abort_reason == Some(pi_durable::types::AbortReason::Restart) {
                    *saw.lock().unwrap() = true;
                }
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    );
    let (_session, scheduler) = open_scheduler(&path, clock.clone(), registry(vec![abandon_spec])).await;
    scheduler.drive().await.expect("调度");

    assert!(run_log.lock().unwrap().is_empty(), "被 abandon 的任务不跑 run 相位");
    assert_eq!(&*abort_log.lock().unwrap(), &["abort".to_string()], "abort handler 恰好一次");
    assert!(*saw_reason.lock().unwrap(), "abort handler 从记录上看到 reason=restart");
    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(record.abort_reason, Some(pi_durable::types::AbortReason::Restart));
}

// ── 补判据 5：同一 checkpoint 再提交（无进度）→ faulted "no durable progress" ────────

#[tokio::test]
async fn a2_a_phase_that_makes_no_durable_progress_is_faulted() {
    let path = temp_db("noprogress");
    let clock = Arc::new(ManualClock::new(1_000));
    let noprog = spec(
        "noprog",
        vec![(
            "wait",
            // 什么都不提交，返回 Ok：checkpoint 没变 → 规则 6 fault。
            phase(|_task, _rt| Box::pin(async { Ok(()) })),
        )],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    );
    let (session, scheduler) = open_scheduler(&path, clock.clone(), registry(vec![noprog])).await;
    conversation(&session, 2).await;
    let task = scheduler
        .host()
        .create(NewTask::new(2, "noprog", json!({ "phase": "wait" })))
        .await
        .expect("建任务");

    scheduler.drive().await.expect("调度");

    let record = load(&scheduler, task.id).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(outcome_status(&record), "faulted");
    let message = record
        .state
        .get("outcome")
        .and_then(|outcome| outcome.get("error"))
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(message.contains("without durable progress"), "faulted 原因是 no durable progress，实测 {message}");
}

// ── 补判据 6：completing hold——自有工作还活着先 hold，排干后 finalize ────────────────

#[tokio::test]
async fn a2_completing_hold_defers_terminal_until_owned_work_drains() {
    let path = temp_db("hold");
    let clock = Arc::new(ManualClock::new(1_000));
    let parent_spec = spec(
        "parent",
        vec![(
            "finish",
            phase(|_task, rt| {
                Box::pin(async move {
                    rt.finish(json!({ "status": "completed", "result": null }))
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
            }),
        )],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    );
    let (session, scheduler) = open_scheduler(&path, clock.clone(), registry(vec![parent_spec])).await;
    conversation(&session, 2).await;
    let parent = scheduler
        .host()
        .create(NewTask::new(2, "parent", json!({ "phase": "finish" })))
        .await
        .expect("parent");
    // 子任务用没有定义的 kind → 永远 pending live → hold 住 parent。
    let mut child_new = NewTask::new(2, "child", json!({ "phase": "x" }));
    child_new.owner = Some(parent.id);
    let child = scheduler.host().create(child_new).await.expect("child");

    scheduler.drive().await.expect("调度");

    let held = load(&scheduler, parent.id).await;
    assert_eq!(status_of(&held), TaskStatus::Completing, "自有工作还活着先 hold");

    // 自有工作排干：子任务终态。
    scheduler
        .host()
        .terminate(child.id, json!({ "status": "completed", "result": null }))
        .await
        .expect("子任务终态");
    scheduler.drive().await.expect("再调度");

    let finalized = load(&scheduler, parent.id).await;
    assert_eq!(status_of(&finalized), TaskStatus::Terminal, "排干后 finalize 到终态");
    assert_eq!(outcome_status(&finalized), "completed");
}

// ── 补判据 7：结构性 gate——run 模式带 abort mark 后不得再提交 ────────────────────

#[tokio::test]
async fn a2_a_run_commit_after_the_durable_abort_mark_is_rejected() {
    let path = temp_db("gate");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, scheduler) = open_scheduler(&path, clock.clone(), registry(vec![])).await;
    conversation(&session, 2).await;
    let task = scheduler
        .host()
        .create(NewTask::new(2, "g", json!({ "phase": "wait" })))
        .await
        .expect("建任务");
    scheduler
        .host()
        .reserve(task.id, Some(&TaskDefinition::new("g", 1)), None)
        .await
        .expect("预留");
    scheduler.host().set_abort(task.id, None).await.expect("abort mark");

    let error = scheduler
        .host()
        .runtime_commit(
            task.id,
            Some(NextState::Running {
                checkpoint: json!({ "phase": "next" }),
            }),
            Vec::new(),
            true,
        )
        .await
        .expect_err("mark 之后 run 提交必须被拒");
    assert_eq!(error, CommitError::AbortMarked);

    let record = load(&scheduler, task.id).await;
    assert_eq!(
        record.state.get("checkpoint").and_then(|c| c.get("phase")).and_then(Value::as_str),
        Some("wait"),
        "被拒的提交没有改 checkpoint"
    );
}
