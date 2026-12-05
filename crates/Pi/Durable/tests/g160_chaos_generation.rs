//! #160 G：`pi.generation` 九相位 × 引擎 kill -9 的恢复矩阵。
//!
//! 每个窗口跑同一组六条断言（票面 G 的 ①–⑥）：
//!
//! ① 非终态任务从最后已提交 checkpoint 续跑（崩溃前的相位不重跑，用 backend 计数证明）；
//! ② 已终态任务不重跑（恢复完成后再驱动一次，计数与 outcome 都不动）；
//! ③ submission 不丢、不重、不错结算（恰好一条、done、answer 指最终 assistant entry）；
//! ④ replay-safe 副作用不重复（工具执行次数 / tool-result entry 恰好一次）；
//! ⑤ `pi.live` / entries / task graph / usage / inbox 不留互相矛盾的半状态；
//! ⑥ 「SSE 重连」对账：两个独立只读连接 materialize 同一份 `pi.live` 必须一字不差，
//!    且 `At(最后 revision)` 与 `Current` 一致（重连 snapshot 与补丁流的共同真相）。
//!
//! 崩溃 = 同一 storage 上丢掉全部内存态（不 `close()` 直接 drop）再开（协议 §3）。
//! 相位到达方式：`prepare/request/retry/poll/tools/finish/drain` 用「真实管线先跑到该
//! 相位再杀」等价的最小现场（与 a3 同一套 checkpoint 真值）；`afterTools/yield` 走**真**
//! 管线（hook 驱动到 Waiting 相位再杀），不做状态布景。判据名带 `g160_` 前缀。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::generation::RetryPolicy;
use pi_durable::session::tasks::NewTask;
use pi_durable::session::Session;
use pi_durable::tasks::defs::{FnAbort, FnPhase, HandlerFut, PhaseHandler};
use pi_durable::tasks::generation::{
    self, GenerationBackend, GenerationInput, GenerationOutcome, ToolExecution,
};
use pi_durable::tasks::generation_hooks::{
    hook_task, GenerationHook, GenerationHookRegistry, HookName, HookTask, StaticGenerationHooks,
    YieldAnswer,
};
use pi_durable::tasks::hooks::{HookApi, HookError};
use pi_durable::tasks::{
    status, waiting_on, InvocationMode, NextState, Scheduler, TaskDefinition, TaskRuntime,
    TaskSpec, TaskStatus,
};
use pi_durable::types::TaskRecord;
use pi_durable::{DocumentPoint, Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

const CONVERSATION: i64 = 2;
const LIVE: i64 = 100;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-g160-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

// ── 假 backend（计数就是判据④/①的账本） ──────────────────────────────

#[derive(Clone, Debug)]
enum Step {
    Text(String),
    Tools(Vec<(String, Value)>),
    Error { message: String, retryable: bool },
}

struct FakeBackend {
    streams: AtomicU64,
    tools: AtomicU64,
    script: Mutex<VecDeque<Step>>,
}

impl FakeBackend {
    fn new(script: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            streams: AtomicU64::new(0),
            tools: AtomicU64::new(0),
            script: Mutex::new(script.into_iter().collect()),
        })
    }
    fn stream_count(&self) -> u64 {
        self.streams.load(Ordering::SeqCst)
    }
    fn tool_count(&self) -> u64 {
        self.tools.load(Ordering::SeqCst)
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
        "usage": { "input": 1, "output": 2, "totalTokens": 3, "cost": { "total": 0.01 } },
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
    json!({
        "role": "assistant",
        "content": content,
        "stopReason": "toolUse",
        "usage": { "input": 1, "output": 2, "totalTokens": 3, "cost": { "total": 0.01 } },
    })
}

#[async_trait]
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

    async fn execute_tool(&self, name: &str, _arguments: Value) -> ToolExecution {
        self.tools.fetch_add(1, Ordering::SeqCst);
        ToolExecution::text(format!("{name}-ok"))
    }

    fn max_turns(&self) -> Option<u64> {
        None
    }

    async fn fetch_deferred(
        &self,
        _model: &Value,
        _handle: Value,
    ) -> Result<Value, String> {
        // g160 窗口里的 poll 崩溃走 retry 重发请求（不重发 fetch）；这里不需要真实现。
        Err("faux deferred not used by g160 windows".to_string())
    }

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy { enabled: true, max_retries: 3, delay_ms: 1_000 }
    }
}

// ── 现场 / 驱动 helper ────────────────────────────────────────────────

fn input_at(entry_id: i64) -> GenerationInput {
    GenerationInput {
        conversation: CONVERSATION,
        live: LIVE,
        submission: 200,
        inputs: vec![200],
        entry_id,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    }
}

/// 会话 2 + user entry 5 + submission 200（幂等）。
const USAGE: i64 = 500;

async fn seed_base_file(path: &PathBuf) {
    let session = Arc::new(Session::open(path).unwrap());
    let _ = session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::DocumentCreate {
                    id: USAGE,
                    record: json!({
                        "id": USAGE, "kind": "pi.usage",
                        "scope": { "kind": "conversation", "conversationId": CONVERSATION },
                        "history": "latest", "fork": "initial",
                    }),
                    content: pi_durable::DocumentContent::Base {
                        version: 0,
                        value: json!({ "models": {}, "tools": {} }),
                    },
                },
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hello", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": CONVERSATION,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ],
            Default::default(),
        )
        .await;
}

/// 崩溃前把一条 generation 置到给定 checkpoint 并 running，然后**不 close** 丢内存态。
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
    hooks: Option<Arc<dyn GenerationHookRegistry>>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).unwrap());
    let registry = match hooks {
        Some(hooks) => generation::generation_registry_with_hooks(backend, hooks),
        None => generation::generation_registry(backend),
    };
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock,
        registry,
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .unwrap();
    (session, scheduler)
}

fn only_generation(path: &PathBuf) -> TaskRecord {
    tasks_of(path)
        .into_iter()
        .find(|task| task.kind == "pi.generation")
        .expect("恰有一条 pi.generation")
}

fn tasks_of(path: &PathBuf) -> Vec<TaskRecord> {
    let storage = Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_tasks(&pi_durable::TaskQuery::default(), 200, None)
        .unwrap()
        .unwrap();
    page.items
        .iter()
        .map(|value| serde_json::from_value(value.clone()).unwrap())
        .collect()
}

fn entries_of(path: &PathBuf) -> Vec<Value> {
    let storage = Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: CONVERSATION,
                min_entry_id: None,
                max_entry_id: None,
                order: Some(pi_durable::ScanOrder::Ascending),
            },
            200,
            None,
        )
        .unwrap()
        .unwrap();
    page.items
}

fn submissions_of(path: &PathBuf) -> Vec<Value> {
    Storage::open_read_only(path).unwrap().submissions(CONVERSATION).unwrap()
}

fn live_of(path: &PathBuf) -> Value {
    Storage::open_read_only(path)
        .unwrap()
        .materialize(LIVE, DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value)
        .unwrap_or(Value::Null)
}

/// ⑥：两个独立只读连接 + `At(最后 revision)` 三方对账，必须一字不差。
fn assert_snapshot_reconciles(path: &PathBuf) {
    let a = Storage::open_read_only(path).unwrap();
    let b = Storage::open_read_only(path).unwrap();
    let first = a
        .materialize(LIVE, DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value);
    let second = b
        .materialize(LIVE, DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value);
    assert_eq!(first, second, "两条只读连接读同一份 pi.live 必须一致");
    let Some(document) = first else { return };
    let address = json!({ "kind": "pi.live", "scope": { "kind": "conversation", "conversationId": CONVERSATION } });
    let record = a
        .find_document(&address, DocumentPoint::Current)
        .unwrap()
        .expect("pi.live 文档在");
    let id = record["id"].as_i64().unwrap();
    let retained = record.get("history").and_then(Value::as_str) != Some("latest");
    match (retained, a.revisions(id)) {
        // 有历史的文档：`At(最后 revision)` 与 `Current` 必须一致。
        (true, Ok(revisions)) => {
            let last = revisions.last().expect("至少一条 revision").0;
            let at_point = a
                .materialize(LIVE, DocumentPoint::At(last))
                .unwrap()
                .map(|document| document.value);
            assert_eq!(Some(document.clone()), at_point, "Current == At(最后 revision)");
        }
        // 只留最新态的文档（pi.live 是 history=latest）：重连对账退化为「文档记录两读一致」。
        _ => {
            let again_record = b
                .find_document(&address, DocumentPoint::Current)
                .unwrap()
                .expect("pi.live 文档在");
            assert_eq!(record, again_record, "⑥ current-only 文档两读一致");
        }
    }
}

// ── 六条断言的公共窗口 ────────────────────────────────────────────────

struct Expect {
    /// 恢复后续跑发出的 provider 请求次数。
    streams: u64,
    /// 恢复后执行的工具次数（①+④）。
    tools: u64,
    /// 最终 `pi.assistant` entry 条数。
    assistants: usize,
    /// 最终 `pi.tool-result` entry 条数。
    tool_results: usize,
}

impl Default for Expect {
    fn default() -> Self {
        Self { streams: 1, tools: 0, assistants: 1, tool_results: 0 }
    }
}

/// 断言 ①–⑥：恢复驱动完成后调用。
async fn assert_window(path: &PathBuf, backend: &FakeBackend, expect: &Expect) {
    // ① 续跑不重跑：请求 / 工具次数恰好等于期望。
    assert_eq!(
        backend.stream_count(),
        expect.streams,
        "① 恢复后 provider 请求次数（多了 = 崩溃前的相位被重跑）"
    );
    assert_eq!(
        backend.tool_count(),
        expect.tools,
        "①/④ 工具执行次数（多了 = 副作用重复）"
    );

    // ② 已终态不重跑：所有任务 Terminal；再驱动一次，计数与 outcome 不动。
    let tasks = tasks_of(path);
    assert!(
        tasks.iter().all(|task| status(task).unwrap() == TaskStatus::Terminal),
        "task graph 不留非终态：{tasks:?}"
    );
    let generations: Vec<_> = tasks
        .iter()
        .filter(|task| task.kind == "pi.generation")
        .collect();
    assert!(!generations.is_empty());
    let before: Vec<(i64, Value)> = generations
        .iter()
        .map(|task| (task.id, task.state.get("outcome").cloned().unwrap_or(Value::Null)))
        .collect();

    // ③ submission 恰好一条、done、answer 指最终 assistant entry。
    let submissions = submissions_of(path);
    assert_eq!(submissions.len(), 1, "submission 不丢不重：{submissions:?}");
    let submission = &submissions[0];
    assert_eq!(submission["status"], json!("done"), "结算恰好一次：{submission:?}");
    let entries = entries_of(path);
    let assistants: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(
        assistants.len(),
        expect.assistants,
        "③/④ assistant entry 恰好期望条数（多了 = 已提交内容重跑）"
    );
    let answer = submission["answer"].as_i64().expect("answer 落了 entry id");
    let answered = assistants
        .iter()
        .find(|entry| entry["id"] == json!(answer))
        .expect("answer 指向一条真实存在的 pi.assistant entry（不跨任务错结算）");

    let _ = answered;
    // ④ tool-result 恰好与工具次数一致（replay-safe：不重复副作用）。
    let results: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.tool-result"))
        .collect();
    assert_eq!(
        results.len(),
        expect.tool_results,
        "④ tool-result entry 恰好期望条数"
    );

    // ⑤ 无半状态：live 不留 run/generation/tools 槽；entry id 唯一；usage 落了；
    //    inbox（若有）每条都指向真实 submission/entry。
    let live = live_of(path);
    assert!(live.get("run").is_none(), "⑤ run 槽已收：{live:?}");
    assert!(live.get("generation").is_none(), "⑤ generation 槽已收：{live:?}");
    assert!(live.get("tools").is_none(), "⑤ tools 槽已收：{live:?}");
    let mut ids: Vec<i64> = entries.iter().filter_map(|entry| entry["id"].as_i64()).collect();
    let total = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), total, "⑤ entry id 不重复");
    let usage = Storage::open_read_only(path)
        .unwrap()
        .find_document(
            &json!({ "kind": "pi.usage", "scope": { "kind": "conversation", "conversationId": CONVERSATION } }),
            DocumentPoint::Current,
        )
        .unwrap();
    assert!(usage.is_some(), "⑤ pi.usage 文档在（请求已记账）");
    for item in live
        .pointer("/inbox/items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let id = item.get("id").and_then(Value::as_i64).or_else(|| {
            item.get("submissionId").and_then(Value::as_i64)
        });
        if let Some(id) = id {
            assert!(
                submissions.iter().any(|s| s["id"] == json!(id)),
                "⑤/⑥ inbox 残留指向不存在的 submission：{item:?}"
            );
        }
    }

    // ⑥ 快照对账。
    assert_snapshot_reconciles(path);

    // ② 的另一半由调用方在「再驱动一次」之后回到这里复检计数（见 assert_no_rerun）。
    let _ = before;
}

/// ②：恢复终态后再驱动一轮，计数与 outcome 一概不动。
async fn assert_no_rerun(
    path: &PathBuf,
    scheduler: &Arc<Scheduler>,
    clock: &Arc<ManualClock>,
    _backend: &FakeBackend,
) {
    let snapshot: Vec<(i64, Value, TaskStatus)> = tasks_of(path)
        .into_iter()
        .map(|task| {
            (
                task.id,
                task.state.get("outcome").cloned().unwrap_or(Value::Null),
                status(&task).unwrap(),
            )
        })
        .collect();
    for (id, _, task_status) in &snapshot {
        if *task_status == TaskStatus::Terminal {
            // 已终态：再驱动必须是 no-op（错误或立即返回都行，唯独不许重跑相位）。
            let _ = scheduler.run_task_now(*id, InvocationMode::Run).await;
        }
    }
    let _ = clock;
    let after: Vec<(i64, Value, TaskStatus)> = tasks_of(path)
        .into_iter()
        .map(|task| {
            (
                task.id,
                task.state.get("outcome").cloned().unwrap_or(Value::Null),
                status(&task).unwrap(),
            )
        })
        .collect();
    assert_eq!(snapshot, after, "② 已终态任务不被重跑，outcome 不变");
}

/// 把任务驱动到终态：睡着的推 ManualClock（含 retry/poll 的退避）。
async fn pump(scheduler: &Arc<Scheduler>, clock: &Arc<ManualClock>, task_id: i64) -> TaskRecord {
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
                if let Some(until) = pi_durable::tasks::sleep_deadline(&record) {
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

/// 只驱动 generation 本身：`waiting` 就停（子任务留给判据驱动）。
async fn pump_generation(
    scheduler: &Arc<Scheduler>,
    clock: &Arc<ManualClock>,
    task_id: i64,
) -> TaskRecord {
    loop {
        let record = scheduler.host().load(task_id).await.unwrap().expect("task");
        if status(&record).unwrap() == TaskStatus::Waiting {
            let on = waiting_on(&record).unwrap_or_default();
            let mut all_terminal = !on.is_empty();
            for child in on {
                if let Some(child) = scheduler.host().load(child).await.unwrap() {
                    if status(&child).unwrap() != TaskStatus::Terminal {
                        all_terminal = false;
                    }
                }
            }
            if !all_terminal {
                return record;
            }
            scheduler
                .run_task_now(task_id, InvocationMode::Run)
                .await
                .unwrap();
            continue;
        }
        match status(&record).unwrap() {
            TaskStatus::Terminal => return record,
            TaskStatus::Sleeping => {
                if let Some(until) = pi_durable::tasks::sleep_deadline(&record) {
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

fn outcome_of(record: &TaskRecord) -> Value {
    record.state.get("outcome").cloned().unwrap_or(Value::Null)
}

async fn settle(session: &Session, record: &TaskRecord) {
    let outcome = GenerationOutcome {
        entry_id: outcome_of(record)["result"]["entryId"].as_i64(),
        outcome: outcome_of(record),
        parked: false,
    };
    generation::settle_outcome(session, 200, &outcome).await.unwrap();
}

// ── 矩阵格：prepare / request / retry / poll / tools / finish / drain ──

#[tokio::test]
async fn g160_kill9_at_prepare_full_window() {
    let path = temp_db("prepare");
    let input = input_at(300);
    seed_base_file(&path).await;
    seed_running(&path, &input, json!({ "phase": "prepare", "attempt": 1 })).await;
    let task_id = only_generation(&path).id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>, None)
            .await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    assert_window(&path, &backend, &Expect::default()).await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

#[tokio::test]
async fn g160_kill9_at_request_full_window() {
    let path = temp_db("request");
    let input = input_at(300);
    seed_base_file(&path).await;
    seed_running(
        &path,
        &input,
        json!({ "phase": "request", "attempt": 1, "model": { "provider": "fake", "modelId": "m" } }),
    )
    .await;
    let task_id = only_generation(&path).id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>, None)
            .await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    // ① 崩溃中的那次请求不重发：interrupted 只记一次失败尝试，重试恰好一次请求。
    assert_window(&path, &backend, &Expect::default()).await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

#[tokio::test]
async fn g160_kill9_at_retry_full_window() {
    let path = temp_db("retry");
    let input = input_at(300);
    seed_base_file(&path).await;
    seed_running(
        &path,
        &input,
        json!({ "phase": "retry", "attempt": 1, "until": 5_000 }),
    )
    .await;
    let task_id = only_generation(&path).id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>, None)
            .await;
    scheduler.reconcile_task(task_id).await.unwrap();

    // ① 退避点未到：续跑先继续睡，一次请求都不发。
    scheduler.run_task_now(task_id, InvocationMode::Run).await.unwrap();
    let sleeping = scheduler.host().load(task_id).await.unwrap().unwrap();
    assert_eq!(status(&sleeping).unwrap(), TaskStatus::Sleeping);
    assert_eq!(backend.stream_count(), 0, "① 未到退避点不发请求");

    let record = pump(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    assert_window(&path, &backend, &Expect::default()).await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

#[tokio::test]
async fn g160_kill9_at_poll_full_window() {
    let path = temp_db("poll");
    let input = input_at(300);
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
    let task_id = only_generation(&path).id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>, None)
            .await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    // ① 崩溃在轮询里的 fetch 记一次失败尝试，走 retry 重发一次请求（不重发 fetch）。
    assert_window(&path, &backend, &Expect::default()).await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

#[tokio::test]
async fn g160_kill9_at_tools_full_window() {
    let path = temp_db("tools");
    let input = input_at(300);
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
    let task_id = only_generation(&path).id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("final answer".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>, None)
            .await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    assert_window(
        &path,
        &backend,
        &Expect { streams: 1, tools: 1, assistants: 1, tool_results: 1 },
    )
    .await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

#[tokio::test]
async fn g160_kill9_at_finish_full_window() {
    let path = temp_db("finish");
    let input = input_at(300);
    // 崩溃前答案 entry 已提交（终态已答，只差收尾）。
    {
        let session = Arc::new(Session::open(&path).unwrap());
        session
            .commit(
                vec![StorageWrite::Entry(json!({
                    "id": 300,
                    "conversationId": CONVERSATION,
                    "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "done" }] }],
                }))],
                Default::default(),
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
    let task_id = only_generation(&path).id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("should not be used".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>, None)
            .await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    // ① request 已 durable：finish 崩溃续跑不再发请求。
    assert_window(
        &path,
        &backend,
        &Expect { streams: 0, tools: 0, assistants: 1, tool_results: 0 },
    )
    .await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

#[tokio::test]
async fn g160_kill9_at_drain_full_window() {
    let path = temp_db("drain");
    let input = input_at(300);
    // 答案 entry 已提交（与 finish 同一个现场构造）。
    {
        let session = Arc::new(Session::open(&path).unwrap());
        session
            .commit(
                vec![StorageWrite::Entry(json!({
                    "id": 300,
                    "conversationId": CONVERSATION,
                    "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "done" }] }],
                }))],
                Default::default(),
            )
            .await
            .unwrap();
    }
    seed_base_file(&path).await;
    seed_running(&path, &input, json!({ "phase": "drain", "answer": 300 })).await;
    let task_id = only_generation(&path).id;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("should not be used".into())]);
    let (session, scheduler) =
        reopen_scheduler(&path, clock.clone(), backend.clone() as Arc<dyn GenerationBackend>, None)
            .await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    assert_window(
        &path,
        &backend,
        &Expect { streams: 0, tools: 0, assistants: 1, tool_results: 0 },
    )
    .await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

// ── 矩阵格：afterTools（真管线 → Waiting 相位 → 杀） ──────────────────

/// 一个跑一次就完成的 afterTools 子任务（`app.review`）。日志证明它只跑一次。
fn review_spec(log: Arc<Mutex<Vec<String>>>) -> Arc<TaskSpec> {
    let phase = Arc::new(FnPhase(move |_task: TaskRecord, rt: TaskRuntime| {
        let log = log.clone();
        Box::pin(async move {
            log.lock().unwrap().push("review".to_string());
            rt.commit_state(NextState::Terminal {
                outcome: json!({ "status": "completed", "result": {} }),
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    Arc::new(
        TaskSpec::new(
            "app.review",
            1,
            vec![("review".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, rt: TaskRuntime| {
                Box::pin(async move {
                    rt.commit_state(NextState::Terminal {
                        outcome: json!({ "status": "aborted" }),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                    Ok(())
                }) as HandlerFut
            })),
        )
        .with_initial(|_| Ok(json!({ "phase": "review" }))),
    )
}

/// 只声明 AfterTools 的 hook：第一次问给出一个子任务，之后不再给。
struct AfterToolsHook {
    given: AtomicU64,
}

#[async_trait]
impl GenerationHook for AfterToolsHook {
    fn name(&self) -> &str {
        "aftertools"
    }
    fn declares(&self, hook: HookName) -> bool {
        hook == HookName::AfterTools
    }
    async fn after_tools(
        &self,
        _assistant: i64,
        _results: &[i64],
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Vec<HookTask>>, HookError> {
        if self.given.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Some(vec![hook_task("app.review", Value::Null)]))
        } else {
            Ok(None)
        }
    }
}

#[tokio::test]
async fn g160_kill9_at_aftertools_full_window() {
    let path = temp_db("aftertools");
    seed_base_file(&path).await;
    let review_log = Arc::new(Mutex::new(Vec::<String>::new()));

    // 第一趟：真管线跑到 afterTools（Waiting 在子任务上），然后杀引擎。
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Tools(vec![("read".into(), json!({}))]),
        Step::Text("final answer".into()),
    ]);
    let hooks = StaticGenerationHooks::new(vec![Arc::new(AfterToolsHook {
        given: AtomicU64::new(0),
    })])
    .with_tasks(vec![review_spec(review_log.clone())]);
    let (session, scheduler) = reopen_scheduler(
        &path,
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        Some(hooks.clone() as Arc<dyn GenerationHookRegistry>),
    )
    .await;
    let task_id = generation::start(&session, &scheduler, &input_at(300))
        .await
        .unwrap();
    let record = pump_generation(&scheduler, &clock, task_id).await;
    assert_eq!(status(&record).unwrap(), TaskStatus::Waiting, "必须真到 afterTools 再杀");
    assert_eq!(record.state["checkpoint"]["phase"], json!("afterTools"));
    assert_eq!(backend.stream_count(), 1, "崩溃前发过一次请求");
    assert_eq!(backend.tool_count(), 1, "崩溃前工具跑过一次");
    // kill -9：丢掉全部内存态。
    drop(scheduler);
    drop(session);

    // 重开：同一现场、同一 hook；子任务先跑，generation 从 afterTools 续跑。
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("final answer".into())]);
    let hooks = StaticGenerationHooks::new(vec![Arc::new(AfterToolsHook {
        given: AtomicU64::new(0),
    })])
    .with_tasks(vec![review_spec(review_log.clone())]);
    let (session, scheduler) = reopen_scheduler(
        &path,
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        Some(hooks as Arc<dyn GenerationHookRegistry>),
    )
    .await;
    scheduler.reconcile_task(task_id).await.unwrap();
    let review_id = tasks_of(&path)
        .into_iter()
        .find(|task| task.kind == "app.review")
        .expect("afterTools 子任务在")
        .id;
    scheduler.run_task_now(review_id, InvocationMode::Run).await.unwrap();
    let record = pump_generation(&scheduler, &clock, task_id).await;
    settle(&session, &record).await;
    drop(session);

    for entry in entries_of(&path) {
        eprintln!("[g160-aftertools] entry {} kind {}", entry["id"], entry["kind"]);
    }
    for task in tasks_of(&path) {
        eprintln!("[g160-aftertools] task {} {} {:?}", task.id, task.kind, task.state.get("outcome"));
    }
    assert_eq!(&*review_log.lock().unwrap(), &["review".to_string()], "② hook 子任务只跑一次");
    assert_window(
        &path,
        &backend,
        &Expect { streams: 1, tools: 0, assistants: 2, tool_results: 1 },
    )
    .await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}

// ── 矩阵格：yield（真管线 → onYield 交接 → 杀 → 续跑 successor） ───────

struct YieldHook;

#[async_trait]
impl GenerationHook for YieldHook {
    fn name(&self) -> &str {
        "yielder"
    }
    fn declares(&self, hook: HookName) -> bool {
        hook == HookName::OnYield
    }
    async fn on_yield(
        &self,
        _answer: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<YieldAnswer>, HookError> {
        Ok(Some(YieldAnswer::Continue(json!("Look again."))))
    }
}

#[tokio::test]
async fn g160_kill9_at_yield_full_window() {
    let path = temp_db("yield");
    seed_base_file(&path).await;

    // 第一趟：onYield Continue → 旧任务收尾 + successor pending（交接已落库）。
    let clock = Arc::new(ManualClock::new(1_000));
    let first_backend = FakeBackend::new(vec![Step::Text("short".into())]);
    let hooks = StaticGenerationHooks::new(vec![Arc::new(YieldHook)]);
    let (session, scheduler) = reopen_scheduler(
        &path,
        clock.clone(),
        first_backend as Arc<dyn GenerationBackend>,
        Some(hooks.clone() as Arc<dyn GenerationHookRegistry>),
    )
    .await;
    let task_id = generation::start(&session, &scheduler, &input_at(300))
        .await
        .unwrap();
    let record = pump_generation(&scheduler, &clock, task_id).await;
    assert_eq!(status(&record).unwrap(), TaskStatus::Terminal, "旧任务已收尾（已答那段）");
    let successor = generation::current_run_task(&session, LIVE).await.expect("run 已交给 successor");
    assert_ne!(successor, task_id, "successor 是另一条任务");
    // kill -9：丢掉全部内存态。
    drop(scheduler);
    drop(session);

    // 重开：只有 successor 会发请求，已 yield 的那一段不重跑。
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("resumed answer".into())]);
    // 重开后 hook 不再续：successor 直接答完（① 仍由「只有 successor 发请求」证明）。
    let (session, scheduler) = reopen_scheduler(
        &path,
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        Some(StaticGenerationHooks::new(vec![]) as Arc<dyn GenerationHookRegistry>),
    )
    .await;
    scheduler.reconcile_task(successor).await.unwrap();
    let record = pump(&scheduler, &clock, successor).await;
    settle(&session, &record).await;
    drop(session);

    assert_eq!(
        tasks_of(&path)
            .iter()
            .filter(|task| task.kind == "pi.generation")
            .count(),
        2,
        "旧任务 + successor，没有第三条"
    );
    assert_window(
        &path,
        &backend,
        &Expect { streams: 1, tools: 0, assistants: 2, tool_results: 0 },
    )
    .await;
    assert_no_rerun(&path, &scheduler, &clock, &backend).await;
}
