//! #159 第 4 条的判据：**决策区 + 真并发 invocation**（A2 #135 的偏离在此收口）。
//!
//! 票面判据（逐条对应下面的测试）：
//!
//! 1. 决策 handler await 外部世界（慢审批）期间，**同一会话的 abort 提交不被挡**；
//! 2. 审批慢的 handler 与 abort 并发：abort 赢则 handler 的提交被判「重试/丢弃」，**不落半条决策**；
//! 3. 两并发决策同一 gate：恰好一条生效，另一条明确重试而不是覆盖（`src/session/mod.rs` 的
//!    `decision_tests` 覆盖原语层；这里覆盖调度器层：世界变了 → 重决策）；
//! 4. 悬挂 invocation 重启收敛（`kill -9` 用「丢掉内存态、同一份库再开」模拟，协议 §3）；
//! 5. 同一任务两条驱动线不会把 handler 跑两遍（`signal + join` 的前提）。
//!
//! 判据名一律带 `s159d_` 前缀。崩溃模拟与时间走 [`ManualClock`]。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::NewTask;
use pi_durable::session::{CommitOptions, Session};
use async_trait::async_trait;
use pi_durable::tasks::hooks::{Decision as HookDecision, GateSleep, HookApi, HookClass, ToolCall};
use pi_durable::tasks::tool::{
    tool_registry, ResolvedTool, ToolBackend, ToolExecutionResult, ToolRun, ToolRunRequest,
    ToolTaskInput, TOOL_TASK_VERSION,
};
use pi_durable::tasks::{
    status, AbortHandler, CommitError, FnAbort, FnPhase, HandlerFut, InvocationMode, NextState,
    PhaseHandler, Replay, RestartLimit, Scheduler, StaticRegistry, StaticToolHooks, TaskRegistry,
    TaskRuntime, TaskSpec, TaskStatus, ToolHook,
};
use pi_durable::types::TaskRecord;
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-s159d-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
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

async fn open(
    path: &PathBuf,
    registry: Arc<dyn TaskRegistry>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let scheduler = Scheduler::open(
        session.clone(),
        clock,
        registry,
        RestartLimit::default(),
    )
    .await
    .expect("打开调度器");
    (session, scheduler)
}

async fn record(scheduler: &Arc<Scheduler>, id: i64) -> TaskRecord {
    scheduler
        .host()
        .load(id)
        .await
        .expect("读任务")
        .expect("任务存在")
}

fn state_of(record: &TaskRecord) -> TaskStatus {
    status(record).expect("状态")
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

fn marker_entry(id: i64) -> StorageWrite {
    StorageWrite::Entry(json!({
        "id": id,
        "conversationId": 1,
        "kind": "pi.user",
        "model": [{ "role": "user", "content": "半条决策", "timestamp": 1 }],
    }))
}

/// 让其它 future 推进一下（`select!` 的「没有进展」分支）。
async fn tick() {
    tokio::task::yield_now().await;
}

// ── 判据 1 + 2：慢 handler 期间 abort 不被挡、abort 赢则决策丢弃、且真的 join ──────────

#[derive(Default)]
struct Order {
    runs: AtomicUsize,
    run_finished: AtomicBool,
    abort_started: AtomicBool,
    abort_saw_run_finished: AtomicBool,
    /// 被掐断的那次提交拿到了什么（`AbortMarked` / `Retry` / ...）。
    decision: Mutex<Option<String>>,
}

#[tokio::test]
async fn s159d_abort_is_not_blocked_by_a_slow_handler_and_joins_it() {
    let path = temp_db("abort-join");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let order = Arc::new(Order::default());

    let work = {
        let entered = entered.clone();
        let release = release.clone();
        let order = order.clone();
        phase(move |_task, rt| {
            let entered = entered.clone();
            let release = release.clone();
            let order = order.clone();
            Box::pin(async move {
                order.runs.fetch_add(1, Ordering::SeqCst);
                // 决策区印章：**读世界之前**取（慢审批期间世界会变）。
                let based_on = rt.world().await.map_err(|error| error.to_string())?;
                entered.notify_one();
                // 慢审批：等外部世界，不持任何锁。
                release.notified().await;
                let next = NextState::Sleeping {
                    checkpoint: json!({ "phase": "approval" }),
                    until: Some(9_999),
                    signals: Vec::new(),
                };
                let outcome = match rt
                    .commit_if_unchanged(based_on, Some(next), vec![marker_entry(700)])
                    .await
                {
                    Ok(_) => "committed".to_string(),
                    Err(error) => format!("{error:?}"),
                };
                *order.decision.lock().unwrap() = Some(outcome);
                order.run_finished.store(true, Ordering::SeqCst);
                Ok(())
            })
        })
    };
    let abort_handler = {
        let order = order.clone();
        abort(move |_task, rt| {
            let order = order.clone();
            Box::pin(async move {
                order.abort_started.store(true, Ordering::SeqCst);
                order.abort_saw_run_finished.store(
                    order.run_finished.load(Ordering::SeqCst),
                    Ordering::SeqCst,
                );
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        })
    };
    let registry = Arc::new(StaticRegistry::new(vec![spec(
        "s159d.gate",
        vec![("work", work)],
        abort_handler,
    )]));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, 1).await;
    let id = scheduler
        .host()
        .create(NewTask::new(1, "s159d.gate", json!({ "phase": "work" })))
        .await
        .expect("建任务")
        .id;

    // 驱动一次 run，直到 handler 挂在「慢审批」上。
    let run = scheduler.run_once();
    tokio::pin!(run);
    tokio::select! {
        _ = entered.notified() => {}
        finished = &mut run => panic!("run 在进入 handler 之前就结束了：{finished:?}"),
    }

    // abort：mark 必须先落（不等 handler），然后 signal + join 等它收尾。
    let aborting = scheduler.abort_task(id);
    tokio::pin!(aborting);
    let mut marked = false;
    for _ in 0..64 {
        tokio::select! {
            biased;
            _ = tick() => {}
            finished = &mut aborting => panic!("abort 在 handler 还挂着的时候就结束了：{finished:?}"),
            finished = &mut run => panic!("run 提前结束：{finished:?}"),
        }
        if record(&scheduler, id).await.abort_requested {
            marked = true;
            break;
        }
    }
    assert!(
        marked,
        "慢审批期间 abort 的 mark 必须能落库（不被 handler 挡）"
    );
    assert!(
        !order.abort_started.load(Ordering::SeqCst),
        "abort handler 不得在 run handler 返回之前开始（signal + join 的顺序）"
    );

    // 放行 handler：它的决策必须被判「丢弃」，一个写都不落。
    release.notify_one();
    run.await.expect("run");
    aborting.await.expect("abort");

    assert_eq!(order.runs.load(Ordering::SeqCst), 1, "同一个 handler 只跑了一次");
    assert!(
        order.abort_saw_run_finished.load(Ordering::SeqCst),
        "abort handler 跑到的时候 run handler 已经返回（join 真的等了）"
    );
    let decision = order.decision.lock().unwrap().clone().unwrap_or_default();
    // `Ended` = abort 的 signal 已经把这次 invocation 结束了；`AbortMarked` / `Retry` 是
    // 提交那一刻看到的世界。三者都是「丢弃这次决策」，都不会写。
    assert!(
        decision.contains("AbortMarked") || decision.contains("Retry") || decision.contains("Ended"),
        "abort 赢了之后，那次决策应当是「重试/丢弃」：{decision}"
    );

    // 库里没有半条决策：没有睡在 gate 上、没有那条额外写、终态是 aborted。
    let stored = record(&scheduler, id).await;
    assert_eq!(state_of(&stored), TaskStatus::Terminal);
    assert_eq!(outcome_status(&stored), "aborted");
    assert!(
        stored.state.get("checkpoint").is_none(),
        "被丢弃的决策不落 checkpoint：{:?}",
        stored.state
    );
    assert!(
        session.get_entry(700).await.expect("读 entry").is_none(),
        "被丢弃的决策的额外写也不落（不半提交）"
    );
    assert!(
        scheduler.inspect().await.expect("inspect").is_empty(),
        "没有留下活任务"
    );
}

// ── 判据 3（调度器层）：世界变了 → 重决策，最后落到「看到新世界」的那条决策 ─────────────

#[tokio::test]
async fn s159d_a_gate_decision_is_redone_when_the_world_moves() {
    let path = temp_db("redecide");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let retries = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::new(AtomicUsize::new(0));

    let work = {
        let entered = entered.clone();
        let release = release.clone();
        let retries = retries.clone();
        let attempts = attempts.clone();
        phase(move |_task, rt| {
            let entered = entered.clone();
            let release = release.clone();
            let retries = retries.clone();
            let attempts = attempts.clone();
            Box::pin(async move {
                for round in 0..4 {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    // 每一轮都重新读世界：这一轮读到的是「现在」。
                    let based_on = rt.world().await.map_err(|error| error.to_string())?;
                    if round == 0 {
                        // 第一轮的决策基于**审批之前**的世界，而且审批来得很慢。
                        entered.notify_one();
                        release.notified().await;
                    }
                    let approved = rt
                        .conversation_document("s159d.approval")
                        .await
                        .map_err(|error| error.to_string())?
                        .is_some();
                    let next = if approved {
                        NextState::Terminal {
                            outcome: json!({ "status": "completed", "result": { "approved": true } }),
                        }
                    } else {
                        NextState::Sleeping {
                            checkpoint: json!({ "phase": "approval" }),
                            until: Some(9_999),
                            signals: Vec::new(),
                        }
                    };
                    match rt.commit_if_unchanged(based_on, Some(next), Vec::new()).await {
                        Ok(_) => return Ok(()),
                        Err(CommitError::Retry { .. }) => {
                            retries.fetch_add(1, Ordering::SeqCst);
                            continue;
                        }
                        Err(error) => return Err(error.to_string()),
                    }
                }
                Err("决策一直没落（世界一直在动）".to_string())
            })
        })
    };
    let registry = Arc::new(StaticRegistry::new(vec![spec(
        "s159d.gate",
        vec![("work", work)],
        abort(|_task, rt| {
            Box::pin(async move {
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    )]));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, 1).await;
    let id = scheduler
        .host()
        .create(NewTask::new(1, "s159d.gate", json!({ "phase": "work" })))
        .await
        .expect("建任务")
        .id;

    let run = scheduler.run_once();
    tokio::pin!(run);
    tokio::select! {
        _ = entered.notified() => {}
        finished = &mut run => panic!("run 提前结束：{finished:?}"),
    }
    // 「审批」在慢决策期间落库：一次普通提交，改的是世界。
    let approval = session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 5,
                record: json!({
                    "id": 5,
                    "kind": "s159d.approval",
                    "scope": { "kind": "conversation", "conversationId": 1 },
                    "history": "latest",
                    "fork": "current",
                }),
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({ "allow": true }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect("审批落库");
    assert_eq!(approval.stored, 1, "审批真的落了库（决策期间的世界变了）");

    release.notify_one();
    run.await.expect("run");

    assert_eq!(
        retries.load(Ordering::SeqCst),
        1,
        "第一轮决策基于旧世界，拿到 Retry 后重决策一次"
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2, "决策重做了且只重做一次");
    let stored = record(&scheduler, id).await;
    assert_eq!(state_of(&stored), TaskStatus::Terminal);
    assert_eq!(outcome_status(&stored), "completed");
    assert_eq!(
        stored.state["outcome"]["result"]["approved"],
        json!(true),
        "最终决策看到的是新世界（审批），不是旧世界的 sleeping"
    );
    assert!(
        stored.state.get("checkpoint").is_none(),
        "没有留在 gate 上：{:?}",
        stored.state
    );
}

// ── 判据 4：悬挂 invocation 在重启后收敛（kill -9 模拟）────────────────────────────

#[tokio::test]
async fn s159d_a_suspended_invocation_converges_after_reopen() {
    let path = temp_db("reopen");
    let entered = Arc::new(tokio::sync::Notify::new());
    let forever = Arc::new(tokio::sync::Notify::new());
    let runs = Arc::new(AtomicUsize::new(0));

    let work = {
        let entered = entered.clone();
        let forever = forever.clone();
        let runs = runs.clone();
        phase(move |_task, rt| {
            let entered = entered.clone();
            let forever = forever.clone();
            let runs = runs.clone();
            Box::pin(async move {
                let attempt = runs.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt == 1 {
                    // 第一次：挂着（模拟「进程被 kill -9 时 invocation 还在飞」）。
                    entered.notify_one();
                    forever.notified().await;
                }
                rt.finish(json!({ "status": "completed", "result": { "attempt": attempt } }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        })
    };
    let registry = Arc::new(StaticRegistry::new(vec![spec(
        "s159d.gate",
        vec![("work", work)],
        abort(|_task, rt| {
            Box::pin(async move {
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    )]));
    let (session, scheduler) = open(&path, registry.clone()).await;
    conversation(&session, 1).await;
    let id = scheduler
        .host()
        .create(NewTask::new(1, "s159d.gate", json!({ "phase": "work" })))
        .await
        .expect("建任务")
        .id;

    // 跑到 handler 挂住，然后把内存态整个丢掉（= 进程被杀）。
    {
        let run = scheduler.run_once();
        tokio::pin!(run);
        tokio::select! {
            _ = entered.notified() => {}
            finished = &mut run => panic!("run 提前结束：{finished:?}"),
        }
        // `run` 在这个块结束时被 drop：在飞的 invocation 连同它的内存登记一起没了
        // （库里还是 running）—— 这就是「进程被 kill -9」在不杀进程时的等价模拟。
    }
    session.close().await.expect("关库");
    drop(scheduler);
    drop(session);

    // 重开：同一份库、新的内存态。
    let (_session2, scheduler2) = open(&path, registry).await;
    let reopened = record(&scheduler2, id).await;
    assert_eq!(
        state_of(&reopened),
        TaskStatus::Pending,
        "崩溃后 running 对账回 pending"
    );
    assert_eq!(reopened.restarts, Some(1), "重启记一次 restarts");

    scheduler2.drive().await.expect("续跑");

    let stored = record(&scheduler2, id).await;
    assert_eq!(state_of(&stored), TaskStatus::Terminal);
    assert_eq!(outcome_status(&stored), "completed", "从原 checkpoint 续跑收尾");
    assert_eq!(runs.load(Ordering::SeqCst), 2, "第一次挂着、重开后重跑一次");
    assert!(
        scheduler2.inspect().await.expect("inspect").is_empty(),
        "收敛后没有残留的活任务"
    );
    assert!(
        !scheduler2.wake().await.expect("wake").active,
        "scheduler 不卡在 active 上"
    );
}

// ── 判据 5：同一任务的两条驱动线不会把 handler 跑两遍 ───────────────────────────────

#[tokio::test]
async fn s159d_two_drivers_never_run_one_handler_twice() {
    let path = temp_db("drivers");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let runs = Arc::new(AtomicUsize::new(0));

    let work = {
        let entered = entered.clone();
        let release = release.clone();
        let runs = runs.clone();
        phase(move |_task, rt| {
            let entered = entered.clone();
            let release = release.clone();
            let runs = runs.clone();
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                entered.notify_one();
                release.notified().await;
                rt.finish(json!({ "status": "completed" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        })
    };
    let registry = Arc::new(StaticRegistry::new(vec![spec(
        "s159d.gate",
        vec![("work", work)],
        abort(|_task, _rt| Box::pin(async { Ok(()) })),
    )]));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, 1).await;
    let _id = scheduler
        .host()
        .create(NewTask::new(1, "s159d.gate", json!({ "phase": "work" })))
        .await
        .expect("建任务")
        .id;

    let first = scheduler.run_once();
    tokio::pin!(first);
    let second = scheduler.run_once();
    tokio::pin!(second);
    tokio::select! {
        _ = entered.notified() => {}
        finished = &mut first => panic!("第一条驱动线提前结束：{finished:?}"),
    }
    // 第二条驱动线在同一个 handler 在飞时被驱动：它不得再跑一遍 handler。
    second.await.expect("第二条驱动线");
    release.notify_one();
    first.await.expect("第一条驱动线");

    assert_eq!(runs.load(Ordering::SeqCst), 1, "handler 只跑了一次");
    let record = record(&scheduler, _id).await;
    assert_eq!(state_of(&record), TaskStatus::Terminal);
    let _ = InvocationMode::Run;
}

// ── 判据 2（工具 gate 这一处）：慢审批期间世界变了 → 相位重跑 gate 链，按新世界重新决策 ────────

/// 一次「慢审批」：先等外部世界，再读审批文档决定放行还是挂起。
struct SlowGate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    asked: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolHook for SlowGate {
    fn name(&self) -> &str {
        "s159d.slow-approval"
    }

    fn class(&self) -> HookClass {
        HookClass::Gate
    }

    fn tripped(&self) -> bool {
        false
    }

    async fn before_tool(
        &self,
        _call: &ToolCall,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<HookDecision, pi_durable::tasks::HookError> {
        let asked = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        if asked == 1 {
            self.entered.notify_one();
            // 审批很慢：等外部世界（不持任何锁）。
            self.release.notified().await;
        }
        // 决策读的是**现在**的世界：审批文档在就是放行，否则睡在 gate 上等审批。
        let approved = api
            .doc("s159d.approval")
            .await
            .map_err(pi_durable::tasks::HookError::Ordinary)?
            .is_some();
        Ok(if approved {
            HookDecision::Pass
        } else {
            HookDecision::Sleep(GateSleep {
                until: Some(9_999),
                signals: Vec::new(),
            })
        })
    }
}

struct CountingTool {
    execs: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolBackend for CountingTool {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }

    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        Some(ResolvedTool {
            name: name.to_string(),
            replay: Replay::Safe,
        })
    }

    async fn execute(&self, _request: ToolRunRequest) -> Result<ToolRun, String> {
        self.execs.fetch_add(1, Ordering::SeqCst);
        Ok(ToolRun::Result(ToolExecutionResult::text("ran")))
    }
}

#[tokio::test]
async fn s159d_the_tool_gate_reasks_after_the_world_moves() {
    let path = temp_db("gate");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(AtomicUsize::new(0));
    let execs = Arc::new(AtomicUsize::new(0));

    let hook = Arc::new(SlowGate {
        entered: entered.clone(),
        release: release.clone(),
        asked: asked.clone(),
    });
    let registry: Arc<dyn TaskRegistry> = tool_registry(
        Arc::new(CountingTool {
            execs: execs.clone(),
        }),
        StaticToolHooks::new(vec![hook]),
    );

    let session = Arc::new(Session::open(&path).expect("打开库"));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock,
        registry,
        RestartLimit::default(),
    )
    .await
    .expect("打开调度器");
    conversation(&session, 1).await;
    let input = ToolTaskInput::new("call-1", "bash", json!({ "command": "rm -rf /" }), Replay::Safe);
    let id = scheduler
        .host()
        .create(NewTask {
            version: TOOL_TASK_VERSION,
            input: input.to_input(),
            ..NewTask::new(1, "pi.tool", json!({ "phase": "call" }))
        })
        .await
        .expect("建工具任务")
        .id;

    let run = scheduler.run_once();
    tokio::pin!(run);
    tokio::select! {
        _ = entered.notified() => {}
        finished = &mut run => panic!("run 提前结束：{finished:?}"),
    }
    // 慢审批期间审批落了库（世界变了）：这次 gate 决策基于旧世界，必须整条作废。
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 6,
                record: json!({
                    "id": 6,
                    "kind": "s159d.approval",
                    "scope": { "kind": "conversation", "conversationId": 1 },
                    "history": "latest",
                    "fork": "current",
                }),
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({ "allow": true }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect("审批落库");
    release.notify_one();
    run.await.expect("run");

    assert_eq!(
        asked.load(Ordering::SeqCst),
        2,
        "世界变了 → 相位重跑一次 gate 链（审批读的是它跑时的世界）"
    );
    assert_eq!(execs.load(Ordering::SeqCst), 1, "重新决策后放行并跑一次工具");
    let stored = record(&scheduler, id).await;
    assert_eq!(
        state_of(&stored),
        TaskStatus::Terminal,
        "没有留在 gate 上：{:?}",
        stored.state
    );
    assert_eq!(outcome_status(&stored), "completed");
    assert!(
        stored.state["outcome"]["result"]["entryId"].is_i64(),
        "结果 entry 与终态同一次提交：{:?}",
        stored.state
    );
}

// ── #160 E 收尾：会话级决策区印章 ─────────────────────────────────────────────
//
// 全库世界印章在多会话并发时会让彼此无关的提交烧掉对方的重试预算（`s159a_32` 32 条并发
// 首轮即复现：final 边界 5 次重试被别的会话的提交耗光，轮次硬失败）。会话级印章只追踪
// 「这条会话被碰过没有」。三条判据：别人的会话动 ≠ 作废；自己的会话动 = 作废；
// 摸不准碰谁的写（会话域文档）= 全作废。

async fn s160e_stamp_outcome(
    interference: StorageWrite,
) -> String {
    let path = temp_db("s160e-stamp");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let decision = Arc::new(Mutex::new(None));
    let work = {
        let entered = entered.clone();
        let release = release.clone();
        let decision = decision.clone();
        phase(move |_task, rt| {
            let entered = entered.clone();
            let release = release.clone();
            let decision = decision.clone();
            Box::pin(async move {
                // 会话级印章：读世界之前取。
                let based_on = rt.conversation_world().await.map_err(|e| e.to_string())?;
                entered.notify_one();
                release.notified().await;
                let next = NextState::Sleeping {
                    checkpoint: json!({ "phase": "s160e" }),
                    until: Some(9_999),
                    signals: Vec::new(),
                };
                let outcome = match rt
                    .commit_if_conversation_unchanged(based_on, Some(next), vec![])
                    .await
                {
                    Ok(_) => "committed".to_string(),
                    Err(error) => format!("{error:?}"),
                };
                *decision.lock().unwrap() = Some(outcome);
                Ok(())
            })
        })
    };
    let registry = Arc::new(StaticRegistry::new(vec![spec(
        "s160e.stamp",
        vec![("work", work)],
        abort(|_task, rt| {
            Box::pin(async move {
                rt.finish(json!({ "status": "aborted" }))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
        }),
    )]));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, 1).await;
    conversation(&session, 2).await;
    let id = scheduler
        .host()
        .create(NewTask::new(1, "s160e.stamp", json!({ "phase": "work" })))
        .await
        .expect("建任务")
        .id;

    let run = scheduler.run_once();
    tokio::pin!(run);
    tokio::select! {
        _ = entered.notified() => {}
        finished = &mut run => panic!("run 在进入 handler 之前就结束了：{finished:?}"),
    }
    // handler 挂在慢审批上：此刻落一笔「干扰提交」。
    session
        .commit(vec![interference], CommitOptions::default())
        .await
        .expect("干扰提交");
    release.notify_one();
    let _ = (&mut run).await;
    let outcome = decision.lock().unwrap().clone().expect("决策结果");
    let _ = std::fs::remove_file(&path);
    outcome
}

/// 判据 1：别的会话动（entry / task 落在会话 2）**不作废**会话 1 的决策 —— 印章提交成功。
#[tokio::test]
async fn s160e_conversation_stamp_ignores_other_conversations() {
    let outcome = s160e_stamp_outcome(StorageWrite::Entry(json!({
        "id": 900,
        "conversationId": 2,
        "kind": "pi.user",
        "model": [{ "role": "user", "content": "别的会话", "timestamp": 1 }],
    })))
    .await;
    assert_eq!(outcome, "committed", "跨会话的提交不作废会话级印章：{outcome}");
}

/// 判据 2：自己的会话动（entry 落在会话 1）作废决策 —— `Retry`，一个写不落。
#[tokio::test]
async fn s160e_conversation_stamp_retries_when_own_conversation_moves() {
    let outcome = s160e_stamp_outcome(marker_entry(901)).await;
    assert!(
        outcome.contains("Retry"),
        "本会话被碰必须作废印章：{outcome}"
    );
}

/// 判据 3：摸不准碰谁的写（会话域文档）作废**全部**会话级印章 —— 保守退化回全库语义。
#[tokio::test]
async fn s160e_conversation_stamp_retries_on_session_scoped_write() {
    let outcome = s160e_stamp_outcome(StorageWrite::DocumentCreate {
        id: 902,
        record: json!({
            "id": 902,
            "kind": "pi.agent",
            "scope": { "kind": "session" },
        }),
        content: DocumentContent::Base { version: 0, value: json!({}) },
    })
    .await;
    assert!(
        outcome.contains("Retry"),
        "会话域文档的写必须作废所有会话级印章：{outcome}"
    );
}
