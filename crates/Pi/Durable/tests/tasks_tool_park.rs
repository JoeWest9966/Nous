//! 票 #140（B3）的判据：工具 park（checkpoint 由宿主落库，cancel / invalid_park 全语义）。
//!
//! 崩溃用「同一 storage 上丢掉内存态（drop Session/Scheduler）再开」模拟（协议 §3），**不真杀进程**；
//! 时间走 [`ManualClock`]。工具经 [`ToolBackend`] 注入一个带脚本的假实现，数 `execute` / `cancel`
//! 次数、记录注入的 `wake` / `checkpoint`。判据名带 `b3_` 前缀。
//!
//! 对应票面判据：
//! 1. CI 工具 park 等 webhook → kill -9 → 重开 → 不跑工具代码，webhook 到后从 checkpoint 续跑；
//! 2. park 期间 Stop → `cancel` 恰好一次，外部工作被清理；
//! 3. `invalid_park` 走 `afterTool` 链成为错误结果，调用终态。
//!
//! 另加：park 前崩溃按 replay 策略处置（safe 重跑 / unsafe 不跑）、abort 拒绝 park 时带那份未存的
//! checkpoint 跑 cancel、restart during park 不跑任何工具代码（含 replay-unsafe）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::TaskHost;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::signals::define_signal;
use pi_durable::tasks::tool::{
    self, drive_to_stable, outcome_of, start, ToolBackend, ToolCallSpec, ToolExecutionResult,
    ToolRun, ToolRunRequest,
};
use pi_durable::tasks::{Scheduler, TaskStatus};
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-b3-{tag}-{}-{}.sqlite",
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

// ── 假工具后端：按脚本依次返回 result / park / throw，记录每次请求 ─────────────────

enum Step {
    Result(ToolExecutionResult),
    Park {
        park: Value,
        details: Option<Value>,
        diagnostics: Option<Value>,
    },
}

#[derive(Clone, Default)]
struct Calls {
    requests: Vec<ToolRunRequest>,
    cancels: Vec<Option<Value>>,
    after: Vec<ToolExecutionResult>,
}

struct FakeTool {
    replay: Replay,
    steps: Mutex<VecDeque<Step>>,
    calls: Mutex<Calls>,
    /// 让 `execute` 停在原处等一个信号（造「park 提交时被 abort 标记」的并发场景）。
    gate: Option<Arc<tokio::sync::Notify>>,
    entered: Option<Arc<tokio::sync::Notify>>,
}

impl FakeTool {
    fn new(replay: Replay, steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            replay,
            steps: Mutex::new(steps.into()),
            calls: Mutex::new(Calls::default()),
            gate: None,
            entered: None,
        })
    }

    fn with_gate(
        replay: Replay,
        steps: Vec<Step>,
        gate: Arc<tokio::sync::Notify>,
        entered: Arc<tokio::sync::Notify>,
    ) -> Arc<Self> {
        Arc::new(Self {
            replay,
            steps: Mutex::new(steps.into()),
            calls: Mutex::new(Calls::default()),
            gate: Some(gate),
            entered: Some(entered),
        })
    }

    fn requests(&self) -> Vec<ToolRunRequest> {
        self.calls.lock().unwrap().requests.clone()
    }
    fn cancels(&self) -> Vec<Option<Value>> {
        self.calls.lock().unwrap().cancels.clone()
    }
    fn after(&self) -> Vec<ToolExecutionResult> {
        self.calls.lock().unwrap().after.clone()
    }
}

#[async_trait]
impl ToolBackend for FakeTool {
    fn replay(&self, _tool: &str) -> Replay {
        self.replay
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        self.calls.lock().unwrap().requests.push(request);
        if let (Some(entered), Some(gate)) = (&self.entered, &self.gate) {
            entered.notify_one();
            gate.notified().await;
        }
        let step = self.steps.lock().unwrap().pop_front();
        match step {
            Some(Step::Result(result)) => Ok(ToolRun::Result(result)),
            Some(Step::Park {
                park,
                details,
                diagnostics,
            }) => Ok(ToolRun::Park {
                park,
                details,
                diagnostics,
            }),
            None => Err("script exhausted".to_string()),
        }
    }

    async fn cancel(
        &self,
        _tool: &str,
        _arguments: &Value,
        checkpoint: Option<Value>,
    ) -> Result<(), String> {
        self.calls.lock().unwrap().cancels.push(checkpoint);
        Ok(())
    }

    async fn after_tool(&self, _tool: &str, result: ToolExecutionResult) -> ToolExecutionResult {
        self.calls.lock().unwrap().after.push(result.clone());
        result
    }
}

// ── 装配 ──────────────────────────────────────────────────────────────────

async fn open_scheduler(
    path: &Path,
    clock: Arc<dyn Clock>,
    backend: Arc<FakeTool>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock,
        tool::tool_registry(
            backend as Arc<dyn ToolBackend>,
            Arc::new(pi_durable::tasks::NoToolHooks),
        ),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .expect("打开调度器");
    (session, scheduler)
}

fn ci_signal() -> pi_durable::tasks::SignalToken {
    define_signal("app.ci-result", 1, json!({})).expect("定义 signal")
}

fn sleep_park(checkpoint: Value) -> Step {
    Step::Park {
        park: json!({
            "kind": "sleep",
            "signals": [{ "signal": "app.ci-result", "key": "done" }],
            "checkpoint": checkpoint,
        }),
        details: None,
        diagnostics: None,
    }
}

async fn status_of(host: &TaskHost, id: i64) -> TaskStatus {
    let record = host.load(id).await.unwrap().unwrap();
    pi_durable::tasks::status(&record).unwrap()
}

// ── 判据 1：CI 工具 park 等 webhook → 重开不跑工具代码 → webhook 到后续跑 ────────────

#[tokio::test]
async fn b3_ci_tool_parks_then_a_restart_runs_no_tool_code_and_the_webhook_resumes_it() {
    let path = temp_db("ci");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        vec![
            sleep_park(json!({ "buildId": "b-42" })),
            Step::Result(ToolExecutionResult::text("CI passed for main")),
        ],
    );

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(
        &scheduler,
        2,
        &ToolCallSpec::new("run_ci", json!({ "ref": "main" }), "call-ci"),
    )
    .await
    .expect("建工具任务");

    // 第一跑：park，任务睡眠、checkpoint 是 parked，副作用已发生一次。
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Sleeping);
    assert_eq!(
        record
            .state
            .get("checkpoint")
            .and_then(|c| c.get("phase"))
            .and_then(Value::as_str),
        Some("parked")
    );
    assert_eq!(backend.requests().len(), 1, "第一跑 execute 一次");
    // durationMs 的起点：park 前先记下来。
    let started_at = record.started_at.expect("startedAt");

    // kill -9：丢掉内存态（不 close），同一 storage 重开；把钟推过 park。
    drop(scheduler);
    drop(session);
    clock.set_ms(9_000);
    let (session2, scheduler2) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    let _ = &session2;

    // 重开 + 跑一轮：parked 的睡眠既不到点也没 signal → **不跑任何工具代码**。
    scheduler2.run_once().await.unwrap();
    assert_eq!(
        backend.requests().len(),
        1,
        "park 期间的重启不跑工具代码（replay-safe 也不跑）"
    );
    assert_eq!(status_of(scheduler2.host(), id).await, TaskStatus::Sleeping);

    // webhook 到：投 signal（key=done），再从 parked checkpoint 续跑。
    let delivery = scheduler2
        .host()
        .signal(id, &ci_signal(), "done", json!({ "status": "passed" }))
        .await
        .unwrap();
    assert_eq!(delivery, pi_durable::tasks::SignalResult::Delivered);
    scheduler2.run_once().await.unwrap();

    let requests = backend.requests();
    assert_eq!(requests.len(), 2, "唤醒后从 checkpoint 续跑一次");
    let wake = requests[1].wake.as_ref().expect("唤醒的 api.wake");
    assert_eq!(wake.get("reason").and_then(Value::as_str), Some("signal"));
    assert_eq!(wake.get("signal").and_then(Value::as_str), Some("app.ci-result"));
    assert_eq!(wake.get("key").and_then(Value::as_str), Some("done"));
    assert_eq!(
        requests[1].checkpoint,
        Some(json!({ "buildId": "b-42" })),
        "唤醒的 api.checkpoint 是 park 时存的那份"
    );

    let done = scheduler2.host().load(id).await.unwrap().unwrap();
    assert_eq!(pi_durable::tasks::status(&done).unwrap(), TaskStatus::Terminal);
    let outcome = outcome_of(&done);
    assert_eq!(outcome.outcome.get("status").and_then(Value::as_str), Some("completed"));
    assert!(outcome.entry_id.is_some(), "完成时带 pi.tool-result entry");

    // durationMs 含 park 整段：从 startedAt 到结果提交的跨度至少覆盖到 9000。
    let entry_id = outcome.entry_id.unwrap();
    let (entry, _seq) = session2
        .get_entry(entry_id)
        .await
        .unwrap()
        .expect("结果 entry 在库里");
    let model = entry.model.expect("tool-result entry 带 model");
    let duration = model[0].get("durationMs").and_then(Value::as_i64).unwrap();
    assert!(
        duration >= 9_000 - started_at,
        "durationMs={duration} 应含 park 整段（startedAt={started_at}）"
    );
}

// ── 判据 2：park 期间 Stop → cancel 恰好一次 ──────────────────────────────────────

#[tokio::test]
async fn b3_stopping_a_parked_tool_runs_cancel_exactly_once() {
    let path = temp_db("stop");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(Replay::Safe, vec![sleep_park(json!({ "buildId": "b-1" }))]);

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("run_ci", json!({}), "call-1"))
        .await
        .unwrap();
    drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(status_of(scheduler.host(), id).await, TaskStatus::Sleeping);
    assert!(backend.cancels().is_empty(), "park 后还没停，cancel 不跑");

    // 停：abort 这条 parked 任务。
    let outcome = scheduler.abort_task(id).await.unwrap();
    assert_eq!(outcome, pi_durable::tasks::AbortOutcome::Terminal);
    let cancels = backend.cancels();
    assert_eq!(cancels.len(), 1, "park 期间被停：cancel 恰好跑一次");
    assert_eq!(
        cancels[0],
        Some(json!({ "buildId": "b-1" })),
        "cancel 的 api.checkpoint 是上次 park 存的"
    );

    let record = scheduler.host().load(id).await.unwrap().unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Terminal);
    assert_eq!(
        record.state.get("outcome").and_then(|o| o.get("status")).and_then(Value::as_str),
        Some("aborted")
    );
    // 停之后不再起一次 execute。
    assert_eq!(backend.requests().len(), 1, "abort 不再跑工具代码");
}

// ── 判据 3：invalid_park 走 afterTool 链成为错误结果，调用终态 ────────────────────────

#[tokio::test]
async fn b3_an_invalid_park_becomes_an_error_result_through_the_after_tool_chain() {
    let path = temp_db("invalid");
    let clock = Arc::new(ManualClock::new(1_000));
    // 同时 sleep 和 wait：形状违规。
    let backend = FakeTool::new(
        Replay::Safe,
        vec![Step::Park {
            park: json!({
                "kind": "sleep",
                "until": 5_000,
                "on": [1, 2],
            }),
            details: None,
            diagnostics: None,
        }],
    );

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("bad", json!({}), "call-bad"))
        .await
        .unwrap();
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Terminal);
    let outcome = outcome_of(&record);
    assert_eq!(outcome.outcome.get("status").and_then(Value::as_str), Some("failed"));

    let after = backend.after();
    assert!(!after.is_empty(), "错误结果必须过 afterTool 链");
    let last = after.last().unwrap();
    assert!(last.is_error, "invalid_park 是错误结果");
    let code = last
        .diagnostics
        .as_ref()
        .and_then(|d| d.as_array())
        .and_then(|arr| arr.first())
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str);
    assert_eq!(code, Some("invalid_park"));
}

#[tokio::test]
async fn b3_a_wait_park_on_a_task_the_call_does_not_own_is_invalid() {
    let path = temp_db("wait-owner");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        vec![Step::Park {
            park: json!({ "kind": "wait", "on": [999_999], "policy": "any" }),
            details: None,
            diagnostics: None,
        }],
    );

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("bad", json!({}), "call-w"))
        .await
        .unwrap();
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Terminal);
    let outcome = outcome_of(&record);
    assert_eq!(outcome.outcome.get("status").and_then(Value::as_str), Some("failed"));
    let last = backend.after().last().cloned().unwrap();
    assert_eq!(
        last.diagnostics
            .as_ref()
            .and_then(|d| d.as_array())
            .and_then(|arr| arr.first())
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("invalid_park")
    );
}

// ── replay 策略：park 前崩溃 safe 重跑 / unsafe 不跑 ──────────────────────────────

#[tokio::test]
async fn b3_a_crash_before_the_park_reruns_a_replay_safe_tool_with_its_durable_key() {
    let path = temp_db("rerun");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(Replay::Safe, vec![Step::Result(ToolExecutionResult::text("ok"))]);

    // 崩溃前：任务已经提交 intent（execute），但还没跑出结果。
    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("run", json!({}), "call-r"))
        .await
        .unwrap();
    scheduler
        .host()
        .commit_intent(id, json!({}), Replay::Safe, format!("tool-{id}"))
        .await
        .unwrap();
    drop(scheduler);
    drop(session);

    // 重开：对账（running→pending）后从 execute 相位重跑。
    let (_session2, scheduler2) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    scheduler2.reconcile_task(id).await.unwrap();
    scheduler2.run_task_now(id, pi_durable::tasks::InvocationMode::Run).await.unwrap();
    let requests = backend.requests();
    assert_eq!(requests.len(), 1, "replay-safe 重跑了一次");
    assert_eq!(requests[0].idempotency_key, format!("tool-{id}"), "复用落库的幂等键");
    let record = scheduler2.host().load(id).await.unwrap().unwrap();
    assert_eq!(
        record.state.get("outcome").and_then(|o| o.get("status")).and_then(Value::as_str),
        Some("completed")
    );
}

#[tokio::test]
async fn b3_a_crash_before_the_park_does_not_rerun_a_replay_unsafe_tool() {
    let path = temp_db("unsafe");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(Replay::Unsafe, vec![Step::Result(ToolExecutionResult::text("ok"))]);

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("rm", json!({}), "call-u"))
        .await
        .unwrap();
    scheduler
        .host()
        .commit_intent(id, json!({}), Replay::Unsafe, format!("tool-{id}"))
        .await
        .unwrap();
    drop(scheduler);
    drop(session);

    let (_session2, scheduler2) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    scheduler2.reconcile_task(id).await.unwrap();
    scheduler2.run_task_now(id, pi_durable::tasks::InvocationMode::Run).await.unwrap();
    assert!(backend.requests().is_empty(), "replay-unsafe 不重跑");
    let record = scheduler2.host().load(id).await.unwrap().unwrap();
    assert_eq!(
        record.state.get("outcome").and_then(|o| o.get("status")).and_then(Value::as_str),
        Some("failed"),
        "replay-unsafe 恢复记 interrupted（failed）"
    );
}

// ── restart during park：即使 replay-unsafe 也不跑任何工具代码 ─────────────────────

#[tokio::test]
async fn b3_a_restart_while_parked_runs_no_tool_code_even_for_replay_unsafe() {
    let path = temp_db("park-unsafe");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(Replay::Unsafe, vec![sleep_park(json!({ "buildId": "x" }))]);

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("run", json!({}), "call-p"))
        .await
        .unwrap();
    drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(backend.requests().len(), 1);
    drop(scheduler);
    drop(session);

    let (_session2, scheduler2) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    scheduler2.run_once().await.unwrap();
    assert_eq!(
        backend.requests().len(),
        1,
        "park 期间的restart 不跑任何工具代码（replay-unsafe 也不跑）"
    );
    assert_eq!(status_of(scheduler2.host(), id).await, TaskStatus::Sleeping);
}

// ── abort 拒绝 park：带那份从未存储的 park checkpoint 跑一次 cancel ─────────────────

#[tokio::test]
async fn b3_an_abort_mark_that_refuses_the_park_runs_cancel_with_the_unstored_checkpoint() {
    let path = temp_db("refuse");
    let clock = Arc::new(ManualClock::new(1_000));
    let gate = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let backend = FakeTool::with_gate(
        Replay::Safe,
        vec![sleep_park(json!({ "buildId": "never-stored" }))],
        gate.clone(),
        entered.clone(),
    );

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("run", json!({}), "call-a"))
        .await
        .unwrap();

    // 在 execute 里卡住，期间打 abort 标记，再放行让它返回 park —— park 的 commit 会被拒。
    // 同一个任务里并发驱动（run 的 future 不是 Send，不能 tokio::spawn）。
    let run = scheduler.run_task_now(id, pi_durable::tasks::InvocationMode::Run);
    tokio::pin!(run);
    tokio::select! {
        _ = entered.notified() => {}
        finished = &mut run => panic!("run finished before entering execute: {finished:?}"),
    }
    scheduler.host().set_abort(id, None).await.unwrap();
    gate.notify_one();
    run.await.unwrap();

    // 拒绝 park 的运行里用那份「从未存储」的 park checkpoint 跑一次 cancel。
    let cancels = backend.cancels();
    assert_eq!(cancels.len(), 1, "abort 拒绝 park 时跑一次 cancel");
    assert_eq!(
        cancels[0],
        Some(json!({ "buildId": "never-stored" })),
        "cancel 带的是那份从未存储的 park checkpoint"
    );

    // 收尾到终态（abort handler；第一次跑在 park 前被掐断，不再跑 cancel）。
    scheduler.abort_task(id).await.unwrap();
    assert_eq!(backend.cancels().len(), 1, "abort handler 不再重复 cancel（第一次跑在 park 前）");
    let record = scheduler.host().load(id).await.unwrap().unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Terminal);
    assert_eq!(
        record.state.get("outcome").and_then(|o| o.get("status")).and_then(Value::as_str),
        Some("aborted")
    );
}
