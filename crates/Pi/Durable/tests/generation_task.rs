//! 票 #136（A3）的判据：`pi.generation` 七相位任务。
//!
//! 崩溃用「同一 storage 上丢掉内存态（drop Session/Scheduler）再开」模拟（协议 §3）。时间一律
//! 走 [`ManualClock`]；provider 用假 backend 数请求次数 / 造工具轮 / 造错误。判据名带 `a3_` 前缀。
//!
//! > 生产路径用真 provider 的适配器实现 [`GenerationBackend`]（app 层），本文件用假实现，
//! > 但走的是**同一个** `pi.generation` TaskSpec 与 A2 调度器的 `run_task_now`。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::generation::RetryPolicy;
use pi_durable::session::tasks::NewTask;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation::{
    self, GenerationBackend, GenerationInput, ToolExecution,
};
use pi_durable::tasks::{
    status, sleep_deadline, InvocationMode, Scheduler, TaskDefinition, TaskStatus,
};
use pi_durable::types::TaskRecord;
use pi_durable::{Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-a3-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

// ── 假 backend ────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum Step {
    Text(String),
    Tools(Vec<(String, Value)>),
    Error { message: String, retryable: bool },
}

struct FakeBackend {
    streams: AtomicU64,
    deferred_fetches: AtomicU64,
    tools: AtomicU64,
    script: Mutex<VecDeque<Step>>,
    deferred: Mutex<VecDeque<Step>>,
    max_turns: Option<u64>,
}

impl FakeBackend {
    fn new(script: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            streams: AtomicU64::new(0),
            deferred_fetches: AtomicU64::new(0),
            tools: AtomicU64::new(0),
            script: Mutex::new(script.into_iter().collect()),
            deferred: Mutex::new(VecDeque::new()),
            max_turns: None,
        })
    }

    fn with_max_turns(self: Arc<Self>, max: u64) -> Arc<Self> {
        // Arc 里的字段不能改：重建一个。
        let Self {
            streams,
            deferred_fetches,
            tools,
            script,
            deferred,
            ..
        } = Arc::try_unwrap(self).ok().unwrap();
        Arc::new(Self {
            streams,
            deferred_fetches,
            tools,
            script,
            deferred,
            max_turns: Some(max),
        })
    }

    fn stream_count(&self) -> u64 {
        self.streams.load(Ordering::SeqCst)
    }
    fn tool_count(&self) -> u64 {
        self.tools.load(Ordering::SeqCst)
    }
    fn deferred_count(&self) -> u64 {
        self.deferred_fetches.load(Ordering::SeqCst)
    }

    fn next(&self) -> Step {
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Step::Text("default answer".to_string()))
    }
}

fn text_message(text: &str) -> Value {
    json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": text }],
        "stopReason": "stop",
    })
}

fn tool_message(calls: &[(String, Value)]) -> Value {
    let content: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            json!({
                "type": "toolCall",
                "id": format!("call-{index}"),
                "name": name,
                "arguments": arguments,
            })
        })
        .collect();
    json!({ "role": "assistant", "content": content, "stopReason": "toolUse" })
}

#[async_trait::async_trait]
impl GenerationBackend for FakeBackend {
    fn resolve_model(&self, _model: &Value) -> Option<Value> {
        Some(json!({ "provider": "fake", "modelId": "m" }))
    }

    async fn stream(
        &self,
        _model: &Value,
        _messages: Vec<Value>,
        _prefill: Option<String>,
    ) -> Result<Value, String> {
        self.streams.fetch_add(1, Ordering::SeqCst);
        Ok(match self.next() {
            Step::Text(text) => text_message(&text),
            Step::Tools(calls) => tool_message(&calls),
            Step::Error { message, retryable } => json!({
                "role": "assistant",
                "content": [],
                "stopReason": "error",
                "errorMessage": message,
                "retryable": retryable,
            }),
        })
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        self.deferred_fetches.fetch_add(1, Ordering::SeqCst);
        Ok(match self.deferred.lock().unwrap().pop_front() {
            Some(Step::Text(text)) => text_message(&text),
            _ => json!({
                "role": "assistant",
                "content": [],
                "stopReason": "deferred",
                "deferred": { "pollAfterMs": 1000 },
            }),
        })
    }

    async fn execute_tool(&self, name: &str, _arguments: Value) -> ToolExecution {
        self.tools.fetch_add(1, Ordering::SeqCst);
        ToolExecution::text(format!("result of {name}"))
    }

    fn max_turns(&self) -> Option<u64> {
        self.max_turns
    }

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy { enabled: true, max_retries: 3, delay_ms: 1_000 }
    }
}

// ── 夹具 ──────────────────────────────────────────────────────────────

fn input_at(entry_id: i64, prefill: Option<Value>) -> GenerationInput {
    GenerationInput {
        conversation: 2,
        live: 100,
        inputs: vec![],
        submission: 200,
        entry_id,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill,
        actor: None,
    }
}

/// 建会话 2 + 一条 user entry（id 5）+ submission（id 200）。给 `prepare` 的 nothing_to_answer 判据用。
async fn seed_base(session: &Session) {
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": 2,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hello", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": 2,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
}

/// 在「崩溃前」把一条 generation 任务置到给定 checkpoint 并进入 running，然后**不 close** 就丢内存态。
async fn seed_base_file(path: &PathBuf) {
    // 幂等：已经建过就吞掉重复（finish 判据先在别的 session 里种了 base + 一条答案 entry）。
    let session = Arc::new(Session::open(path).unwrap());
    let _ = session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": 2,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hello", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": 2,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ],
            CommitOptions::default(),
        )
        .await;
}

async fn seed_running(path: &PathBuf, input: &GenerationInput, checkpoint: Value) {
    let session = Arc::new(Session::open(path).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let host = pi_durable::session::tasks::TaskHost::new(session.clone(), clock);
    let task = host
        .create(NewTask {
            conversation_id: input.conversation,
            kind: "pi.generation".to_string(),
            version: 3,
            input: serde_json::to_value(input).unwrap(),
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint,
        })
        .await
        .unwrap();
    host.reserve(task.id, Some(&TaskDefinition::new("pi.generation", 3)), None)
        .await
        .unwrap();
    drop(host);
    drop(session);
}

async fn reopen_scheduler(
    path: &PathBuf,
    clock: Arc<ManualClock>,
    backend: Arc<dyn GenerationBackend>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).unwrap());
    let registry = generation::generation_registry(backend);
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock.clone(),
        registry,
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .unwrap();
    (session, scheduler)
}

fn outcome_of(record: &TaskRecord) -> Value {
    record.state.get("outcome").cloned().unwrap_or(Value::Null)
}

/// 把一条任务驱动到终态：睡着的就推钟（ManualClock），不真 sleep。
async fn pump(
    scheduler: &Arc<Scheduler>,
    clock: &ManualClock,
    task_id: i64,
) -> TaskRecord {
    loop {
        let record = scheduler
            .host()
            .load(task_id)
            .await
            .unwrap()
            .expect("任务在");
        match status(&record).unwrap() {
            TaskStatus::Terminal => return record,
            TaskStatus::Sleeping => {
                if let Some(until) = sleep_deadline(&record) {
                    if until > clock.now_ms() {
                        clock.advance(until - clock.now_ms());
                    }
                }
                scheduler
                    .run_task_now(task_id, InvocationMode::Run)
                    .await
                    .unwrap();
            }
            _ => {
                scheduler
                    .run_task_now(task_id, InvocationMode::Run)
                    .await
                    .unwrap();
            }
        }
    }
}

async fn task_of(path: &PathBuf) -> Vec<TaskRecord> {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_tasks(&pi_durable::TaskQuery::default(), 100, None)
        .unwrap()
        .unwrap();
    page.items
        .iter()
        .map(|value| serde_json::from_value(value.clone()).unwrap())
        .collect()
}

async fn assistant_entries(path: &PathBuf) -> Vec<Value> {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    page.items
        .into_iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect()
}

fn submission_status(path: &PathBuf) -> Value {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    let submissions = storage.submissions(2).unwrap();
    submissions
        .iter()
        .find(|record| record["id"] == json!(200))
        .cloned()
        .unwrap_or(Value::Null)
}

/// 会话 2 的 `pi.live` 当前值（没有文档就是 `Null`）。
fn live_value(path: &PathBuf) -> Value {
    Storage::open_read_only(path)
        .unwrap()
        .materialize(100, pi_durable::DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value)
        .unwrap_or(Value::Null)
}

fn tool_result_entries(path: &PathBuf) -> Vec<Value> {
    let storage = Storage::open_read_only(path).unwrap();
    storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items
        .into_iter()
        .filter(|entry| entry["kind"] == json!("pi.tool-result"))
        .collect()
}

// ── 判据 1：7 个 phase 任意一个崩溃 → 从该 checkpoint 续跑，不重复发请求 ─────────

#[tokio::test]
async fn a3_crash_at_prepare_resumes_and_sends_exactly_one_request() {
    let path = temp_db("prep");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_running(&path, &input, json!({ "phase": "prepare", "attempt": 1 })).await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    let outcome = pi_durable::tasks::generation::GenerationOutcome {
        entry_id: outcome_of(&record)["result"]["entryId"].as_i64(),
        outcome: outcome_of(&record),
        parked: false,
    };
    generation::settle_outcome(&session, 200, &outcome).await.unwrap();

    assert_eq!(status(&record).unwrap(), TaskStatus::Terminal);
    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 1, "prepare 崩溃续跑只发一次请求");
    drop(session);
    let assistants = assistant_entries(&path).await;
    assert_eq!(assistants.len(), 1, "一条 assistant entry");
    assert_eq!(submission_status(&path)["status"], json!("done"));
}

#[tokio::test]
async fn a3_crash_at_request_charges_one_failed_attempt_then_retries_once() {
    let path = temp_db("req");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_running(&path, &input, json!({ "phase": "request", "attempt": 1, "model": { "provider": "fake", "modelId": "m" } })).await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    let outcome = pi_durable::tasks::generation::GenerationOutcome {
        entry_id: outcome_of(&record)["result"]["entryId"].as_i64(),
        outcome: outcome_of(&record),
        parked: false,
    };
    generation::settle_outcome(&session, 200, &outcome).await.unwrap();

    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    // 崩溃中的那一次请求没有真的发（interrupted 记一次失败尝试），重试用一次请求。
    assert_eq!(backend.stream_count(), 1, "崩溃的请求不重发，重试只发一次");
    drop(session);
    assert_eq!(submission_status(&path)["status"], json!("done"));
}

#[tokio::test]
async fn a3_crash_at_retry_sleeps_again_then_resumes_without_sending_before_due() {
    let path = temp_db("retry");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_running(
        &path,
        &input,
        json!({ "phase": "retry", "attempt": 1, "until": 5_000 }),
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();

    // 第一拍：还没到 until → 继续睡，一次请求都不发。
    scheduler.run_task_now(task_id, InvocationMode::Run).await.unwrap();
    let sleeping = scheduler.host().load(task_id).await.unwrap().unwrap();
    assert_eq!(status(&sleeping).unwrap(), TaskStatus::Sleeping);
    assert_eq!(backend.stream_count(), 0, "未到退避点不发请求");

    let record = pump(&scheduler, &clock, task_id).await;
    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 1, "到点后重试只发一次");
    drop(session);
}

#[tokio::test]
async fn a3_crash_at_poll_charges_failed_attempt_then_retries() {
    let path = temp_db("poll");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_running(
        &path,
        &input,
        json!({
            "phase": "poll",
            "attempt": 1,
            "model": { "provider": "fake", "modelId": "m" },
            "handle": { "id": "h" },
            "pollAt": 5_000,
        }),
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;

    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    // 崩溃在轮询里的 fetch 被记一次失败尝试，走 retry 再发一次请求；不调用 fetch_deferred。
    assert_eq!(backend.deferred_count(), 0, "崩溃的轮询不重发 fetch");
    assert_eq!(backend.stream_count(), 1, "重试发一次请求");
    drop(session);
}

#[tokio::test]
async fn a3_crash_at_tools_runs_tools_then_sends_the_next_request_once() {
    let path = temp_db("tools");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_running(
        &path,
        &input,
        json!({
            "phase": "tools",
            "attempt": 1,
            "model": { "provider": "fake", "modelId": "m" },
            "turns": 1,
            "calls": [{ "type": "toolCall", "id": "call-0", "name": "read", "arguments": {} }],
        }),
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("final answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;

    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.tool_count(), 1, "工具真的跑了一次");
    assert_eq!(backend.stream_count(), 1, "崩溃在 tools 不重发已完成的请求，只发下一轮一次");
    drop(session);
}

#[tokio::test]
async fn a3_crash_at_finish_does_not_send_a_request() {
    let path = temp_db("finish");
    let input = input_at(300, None);
    // 先落一条答案 entry（终态已答，只差收尾），模拟 finish 崩溃现场。
    {
        let session = Arc::new(Session::open(&path).unwrap());
        seed_base(&session).await;
        session
            .commit(
                vec![StorageWrite::Entry(json!({
                    "id": 300,
                    "conversationId": 2,
                    "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "done" }] }],
                }))],
                CommitOptions::default(),
            )
            .await
            .unwrap();
    }
    seed_base_file(&path).await;
    seed_running(
        &path,
        &input,
        json!({ "phase": "finish", "run": { "reason": "answer", "answer": 300, "first": 300, "last": 300 } }),
    )
    .await;
    // seed_running 又建了一次会话/entry：重建一份干净的 base 会撞 id。这里只取任务 id。
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("should not be used".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;

    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 0, "request 已 durable，finish 崩溃续跑不再发请求");
    drop(session);
}

#[tokio::test]
async fn a3_crash_at_drain_does_not_send_a_request() {
    let path = temp_db("drain");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_running(
        &path,
        &input,
        json!({ "phase": "drain", "answer": 300 }),
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("should not be used".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;

    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 0, "drain 崩溃续跑不再发请求");
    drop(session);
}

// ── 判据 2：半截正文 → 续写，历史里仍只有一个 assistant 气泡 ─────────────────────

#[tokio::test]
async fn a3_half_text_resumes_in_prepare_and_keeps_one_assistant_bubble() {
    let path = temp_db("halftext");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    // 库里有一份半截 assistant（generation.message）；prepare 把它当 prefill 交给 backend。
    let partial = json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "Half of the answer, " }],
        "stopReason": "pending",
    });
    let input = input_at(300, Some(partial));
    let clock: Arc<ManualClock> = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("and the rest.".into())]);
    drop(session);

    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input,
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"));

    let assistants = assistant_entries(&path).await;
    assert_eq!(assistants.len(), 1, "历史里仍只有一个 assistant 气泡");
    let text = assistants[0]["model"][0]["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .unwrap_or_default();
    assert!(
        text.contains("Half of the answer") && text.contains("and the rest"),
        "终态是「半截 + 续写」一条：{text}"
    );
    assert_eq!(backend.stream_count(), 1);
}

// ── 判据 3：maxTurns 到限 → 输入结算 unanswered/turn_limit，工具照跑，回答仍在 ─────────

#[tokio::test]
async fn a3_max_turns_ends_unanswered_turn_limit_and_still_runs_the_tools() {
    let path = temp_db("maxturns");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    let input = input_at(300, None);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Tools(vec![("read".to_string(), json!({}))])])
        .with_max_turns(1);
    drop(session);

    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome.outcome["status"],
        json!("failed"),
        "outcome = {}",
        outcome.outcome
    );
    assert_eq!(
        outcome.outcome["error"]["detail"]["reason"],
        json!("turn_limit"),
        "到限是 turn_limit；outcome = {}",
        outcome.outcome
    );
    assert_eq!(backend.tool_count(), 1, "到限的那一轮工具照跑");
    assert_eq!(backend.stream_count(), 1, "只发一轮请求就撞上限");
    // 输入结算 unanswered / turn_limit（不是 done、不是 failure status）。
    assert_eq!(submission_status(&path)["status"], json!("unanswered"));
    assert_eq!(submission_status(&path)["reason"], json!("turn_limit"));
    // 回答（工具调用那条 assistant）仍可能出现。
    let assistants = assistant_entries(&path).await;
    assert!(
        assistants.iter().any(|entry| serde_json::to_string(entry).unwrap().contains("toolCall")),
        "工具调用的回答仍在历史里：{assistants:?}"
    );
}

// ── 判据 4：普通一轮答完（回归） ────────────────────────────────────────

#[tokio::test]
async fn a3_a_simple_turn_answers_and_settles_done() {
    let path = temp_db("simple");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    let input = input_at(300, None);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("hello there".into())]);
    drop(session);

    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input,
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(outcome.entry_id, Some(300));
    let assistants = assistant_entries(&path).await;
    assert_eq!(assistants.len(), 1);
    assert_eq!(assistants[0]["submissionId"], json!(200));
    assert_eq!(submission_status(&path)["status"], json!("done"));
    assert_eq!(submission_status(&path)["answer"], json!(300));
}

// ── 判据 4b：可重试错误 → 退避睡眠 → 重试一次（不真 sleep） ─────────────────

#[tokio::test]
async fn a3_retryable_error_sleeps_then_answers() {
    let path = temp_db("errretry");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    let input = input_at(300, None);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Error { message: "boom".into(), retryable: true },
        Step::Text("ok after retry".into()),
    ]);
    let registry = generation::generation_registry(backend.clone() as Arc<dyn GenerationBackend>);
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock.clone(),
        registry,
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .unwrap();
    let task_id = generation::start(&session, &scheduler, &input).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;

    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 2, "一次错误 + 一次重试");
    generation::settle_outcome(
        &session,
        200,
        &pi_durable::tasks::generation::GenerationOutcome {
            entry_id: outcome_of(&record)["result"]["entryId"].as_i64(),
            outcome: outcome_of(&record),
            parked: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(submission_status(&path)["status"], json!("done"));
}

// ── 判据 5：nothing_to_answer——空上下文不发请求 ─────────────────────────

#[tokio::test]
async fn a3_empty_context_fails_nothing_to_answer_without_a_request() {
    let path = temp_db("empty");
    let session = Arc::new(Session::open(&path).unwrap());
    // 只建会话 + submission，不放 user entry：上下文为空。
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Submission(json!({
                    "id": 200, "conversationId": 2, "type": "input", "status": "queued"
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let input = input_at(300, None);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("never".into())]);
    drop(session);

    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input,
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome["error"]["detail"]["reason"], json!("nothing_to_answer"));
    assert_eq!(backend.stream_count(), 0, "无对象可答时不发请求");
    assert_eq!(submission_status(&path)["status"], json!("unanswered"));
    assert_eq!(submission_status(&path)["reason"], json!("nothing_to_answer"));
}

// ── #159 第 3 条：`pi.live.generation` 的 sleeping / ToolSlot.entry ─────────────

#[tokio::test]
async fn s159_retry_sleep_is_readable_with_until_and_reason_then_clears() {
    let path = temp_db("live-sleeping");
    seed_base_file(&path).await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Error {
            message: "rate limited".to_string(),
            retryable: true,
        },
        Step::Text("answer after retry".into()),
    ]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    let task_id = generation::start(&session, &scheduler, &input_at(300, None))
        .await
        .unwrap();

    // 第一次驱动停在 retry 睡眠：live 上要能读到「睡到什么时候、为什么」。
    let outcome = generation::drive_to_end(&scheduler, task_id, clock.clone())
        .await
        .unwrap();
    assert!(outcome.parked, "retry 退避未到点：parked");
    let live = live_value(&path);
    assert_eq!(live["generation"]["sleeping"]["until"], json!(2_000));
    assert_eq!(live["generation"]["sleeping"]["reason"], json!("retry"));
    assert_eq!(live["generation"]["retry"]["at"], json!(2_000));

    // 到点续跑：`sleeping` / `retry` 不许留在 live 上。
    clock.advance(1_000);
    let outcome = generation::drive_to_end(&scheduler, task_id, clock.clone())
        .await
        .unwrap();
    assert!(!outcome.parked);
    let live = live_value(&path);
    assert!(
        live.get("generation").and_then(|g| g.get("sleeping")).is_none(),
        "醒来后 sleeping 槽要清掉：{live}"
    );
    assert_eq!(outcome.outcome["status"], json!("completed"));
    drop(session);
}

#[tokio::test]
async fn s159_a_replayed_tool_result_is_reused_from_the_slot_entry_without_executing() {
    let path = temp_db("live-replay-entry");
    seed_base_file(&path).await;
    // 「结果已提交、槽位还没更新」的半截态：entry 900 已经在库里，槽上记着它。
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![
                StorageWrite::Entry(json!({
                    "id": 900,
                    "conversationId": 2,
                    "kind": "pi.tool-result",
                    "model": [{
                        "role": "toolResult",
                        "toolCallId": "call-0",
                        "toolName": "read",
                        "content": [{ "type": "text", "text": "already done" }],
                        "isError": false,
                        "timestamp": 0,
                    }],
                })),
                StorageWrite::DocumentCreate {
                    id: 100,
                    record: pi_durable::harness::generation::live_record(100, 2),
                    content: pi_durable::DocumentContent::Base {
                        version: 0,
                        value: json!({
                            "run": { "taskId": 0, "inputs": [200], "turns": 1 },
                            "tools": [{
                                "callId": "call-0",
                                "name": "read",
                                "status": "running",
                                "entry": 900,
                            }],
                        }),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    drop(session);

    let input = input_at(300, None);
    seed_running(
        &path,
        &input,
        json!({
            "phase": "tools",
            "attempt": 1,
            "model": { "provider": "fake", "modelId": "m" },
            "turns": 1,
            "calls": [{ "type": "toolCall", "id": "call-0", "name": "read", "arguments": {} }],
        }),
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.tool_count(), 0, "凭槽上的 entry 复用结果，工具不重跑");
    assert_eq!(tool_result_entries(&path).len(), 1, "不追加第二条结果 entry");
    drop(session);
}

#[tokio::test]
async fn s159_a_checkpoint_result_without_its_entry_reruns_and_finishes_with_one() {
    let path = temp_db("live-result-no-entry");
    seed_base_file(&path).await;
    let input = input_at(300, None);
    // checkpoint 说 call-0 的结算是 entry 999，但库里根本没有 999：当没结算重跑。
    seed_running(
        &path,
        &input,
        json!({
            "phase": "tools",
            "attempt": 1,
            "model": { "provider": "fake", "modelId": "m" },
            "turns": 1,
            "calls": [{ "type": "toolCall", "id": "call-0", "name": "read", "arguments": {} }],
            "results": [999],
        }),
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.tool_count(), 1, "checkpoint 的结果 entry 不在库里：重跑一次");
    assert_eq!(tool_result_entries(&path).len(), 1, "重跑后落且只落一条结果 entry");
    drop(session);
}

#[tokio::test]
async fn s159_a_done_slot_without_an_entry_reruns_and_finishes_with_one() {
    let path = temp_db("live-done-no-entry");
    seed_base_file(&path).await;
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 100,
                record: pi_durable::harness::generation::live_record(100, 2),
                content: pi_durable::DocumentContent::Base {
                    version: 0,
                    value: json!({
                        "run": { "taskId": 0, "inputs": [200], "turns": 1 },
                        "tools": [{ "callId": "call-0", "name": "read", "status": "done" }],
                    }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    drop(session);

    let input = input_at(300, None);
    seed_running(
        &path,
        &input,
        json!({
            "phase": "tools",
            "attempt": 1,
            "model": { "provider": "fake", "modelId": "m" },
            "turns": 1,
            "calls": [{ "type": "toolCall", "id": "call-0", "name": "read", "arguments": {} }],
        }),
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>).await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    assert_eq!(outcome_of(&record)["status"], json!("completed"));
    assert_eq!(backend.tool_count(), 1, "slot 说 done 但没有 entry：重跑一次收敛");
    assert_eq!(tool_result_entries(&path).len(), 1, "重跑后落且只落一条结果 entry");
    drop(session);
}

// ── fixspec ②：睡着的任务不进「现在可跑」集合（signal / deadline 才醒） ────────────

/// 建一条睡着的 generation 任务：`until` / `signals` 至少给一个（与生产同一形状）。
async fn seed_sleeping(
    path: &PathBuf,
    input: &GenerationInput,
    checkpoint: Value,
    until: Option<i64>,
    signal: Option<&str>,
) {
    let session = Arc::new(Session::open(path).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let host = pi_durable::session::tasks::TaskHost::new(session.clone(), clock);
    let task = host
        .create(NewTask {
            conversation_id: input.conversation,
            kind: "pi.generation".to_string(),
            version: 3,
            input: serde_json::to_value(input).unwrap(),
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint: checkpoint.clone(),
        })
        .await
        .unwrap();
    let signals = match signal {
        Some(name) => {
            let token = pi_durable::tasks::signals::define_signal(name, 1, json!({}))
                .expect("signal 定义合法");
            vec![token.key("k").unwrap()]
        }
        None => vec![],
    };
    // 睡眠只能从 running 提交（「一个 phase 以睡收尾」）：先 running 再 sleeping。
    let _ = host
        .commit_state_with(
            task.id,
            pi_durable::tasks::NextState::Running {
                checkpoint: checkpoint.clone(),
            },
            Vec::new(),
        )
        .await
        .unwrap();
    let next = pi_durable::tasks::NextState::Sleeping {
        checkpoint,
        until: until.map(|ms| ms as u64),
        signals,
    };
    let _ = host.commit_state_with(task.id, next, Vec::new()).await.unwrap();
    drop(host);
    drop(session);
}

#[tokio::test]
async fn fixspec_signals_only_sleep_parks_the_drive_without_spinning_or_blocking() {
    let path = temp_db("sig-sleep");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_sleeping(&path, &input, json!({ "phase": "retry", "attempt": 1 }), None, Some("sig"))
        .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>)
            .await;

    // 只等 signal 的睡眠（无 until、无值）：驱动**parked** —— 旧代码立刻
    // `run_task_now`（相位再睡，热自旋）或 `clock.wait_until`（阻塞整轮，绕过 §5.6）。
    let outcome = generation::drive_to_end(&scheduler, task_id, clock.clone())
        .await
        .unwrap();
    assert!(outcome.parked, "signal-only 睡眠应 parked，交宿主唤醒");
    let record = scheduler.host().load(task_id).await.unwrap().unwrap();
    assert_eq!(status(&record).unwrap(), TaskStatus::Sleeping, "任务还睡着");
    assert_eq!(backend.stream_count(), 0, "没发请求");
    assert!(
        !matches!(status(&record).unwrap(), TaskStatus::Terminal),
        "没被 fault / 结算"
    );

    // signal 投递（B2 deliver）→ ready_signal 变真 → 驱动续跑。
    let token = pi_durable::tasks::signals::define_signal("sig", 1, json!({})).expect("signal 定义合法");
    scheduler
        .host()
        .signal(task_id, &token, "k", json!("go"))
        .await
        .unwrap();
    let outcome = generation::drive_to_end(&scheduler, task_id, clock.clone())
        .await
        .unwrap();
    assert!(!outcome.parked, "signal 到了就该续跑");
    assert_eq!(outcome_of(&scheduler.host().load(task_id).await.unwrap().unwrap())["status"], json!("completed"));
    drop(session);
}

#[tokio::test]
async fn fixspec_sleep_with_future_deadline_parks_until_due() {
    let path = temp_db("deadline-sleep");
    let input = input_at(300, None);
    seed_base_file(&path).await;
    seed_sleeping(
        &path,
        &input,
        json!({ "phase": "retry", "attempt": 1 }),
        Some(50_000),
        None,
    )
    .await;
    let task_id = task_of(&path).await.first().unwrap().id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>)
            .await;

    // 未到点：parked，不推进（旧代码在这里 wait_until 阻塞整轮）。
    let outcome = generation::drive_to_end(&scheduler, task_id, clock.clone())
        .await
        .unwrap();
    assert!(outcome.parked, "未到点的睡眠应 parked");
    assert_eq!(backend.stream_count(), 0, "没发请求");

    // 到点（宿主唤醒点）：续跑。
    clock.advance(50_000);
    let outcome = generation::drive_to_end(&scheduler, task_id, clock.clone())
        .await
        .unwrap();
    assert!(!outcome.parked, "到点就该续跑");
    assert_eq!(outcome_of(&scheduler.host().load(task_id).await.unwrap().unwrap())["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 1, "到点后只发一次");
    drop(session);
}
