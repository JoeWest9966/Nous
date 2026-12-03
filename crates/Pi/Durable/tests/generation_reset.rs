//! 票 #137（A4）的判据：Reset / Handoff（开新上下文，旧 entry 保留）。
//!
//! 判据（票面）：
//! 1. 忙时 `reset()` 排队；落地后当前 run 以 `reset` 结算，旧 entry 仍可查。
//! 2. 工具 `control: { handoff }`：run 继续到最终回答，下一次请求只见 handoff 文本 + 之后的 entry。
//! 3. handoff + 全 `terminate`：run 在 handoff 之后结束。
//!
//! 时间走 [`ManualClock`]；provider 用假 backend 数请求 / 造工具轮 / 记录每次请求的 messages。
//! 判据名带 `a4_` 前缀。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::actor::Actor;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::inbox;
use pi_durable::session::commands::{self, ResetRequest};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation::{
    self, GenerationBackend, GenerationInput, ToolControl, ToolExecution,
};
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-a4-{tag}-{}-{}.sqlite",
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
struct ToolSpec {
    name: String,
    control: Option<ToolControl>,
}

#[derive(Clone, Debug)]
enum Step {
    Text(String),
    Tools(Vec<ToolSpec>),
}

struct FakeBackend {
    streams: AtomicU64,
    requests: Mutex<Vec<Vec<Value>>>,
    script: Mutex<VecDeque<Step>>,
    pending_controls: Mutex<VecDeque<Option<ToolControl>>>,
}

impl FakeBackend {
    fn new(script: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            streams: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
            script: Mutex::new(script.into_iter().collect()),
            pending_controls: Mutex::new(VecDeque::new()),
        })
    }

    fn stream_count(&self) -> u64 {
        self.streams.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<Vec<Value>> {
        self.requests.lock().unwrap().clone()
    }
}

fn text_message(text: &str) -> Value {
    json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": text }],
        "stopReason": "stop",
    })
}

fn tool_message(specs: &[ToolSpec]) -> Value {
    let content: Vec<Value> = specs
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            json!({
                "type": "toolCall",
                "id": format!("call-{index}"),
                "name": spec.name,
                "arguments": {},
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
        messages: Vec<Value>,
        _prefill: Option<String>,
    ) -> Result<Value, String> {
        self.streams.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(messages);
        Ok(match self.script.lock().unwrap().pop_front() {
            Some(Step::Text(text)) => text_message(&text),
            Some(Step::Tools(specs)) => {
                let mut controls = self.pending_controls.lock().unwrap();
                for spec in &specs {
                    controls.push_back(spec.control.clone());
                }
                tool_message(&specs)
            }
            None => text_message("default answer"),
        })
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        Ok(json!({ "role": "assistant", "content": [], "stopReason": "deferred", "deferred": { "pollAfterMs": 1000 } }))
    }

    async fn execute_tool(&self, name: &str, _arguments: Value) -> ToolExecution {
        let control = self.pending_controls.lock().unwrap().pop_front().flatten();
        let mut execution = ToolExecution::text(format!("result of {name}"));
        if let Some(control) = control {
            execution = execution.with_control(control);
        }
        execution
    }
}

// ── 夹具 ──────────────────────────────────────────────────────────────

fn input_at(entry_id: i64, submission: i64) -> GenerationInput {
    GenerationInput {
        conversation: 2,
        live: 100,
        inputs: vec![],
        submission,
        entry_id,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    }
}

/// 会话 2 + 一条 user entry（id 5）+ 一条 placed input submission。
async fn seed_base(path: &PathBuf) {
    let session = Arc::new(Session::open(path).unwrap());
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

/// 造一份忙着的 `pi.live`（`run` 在 = busy）。
async fn seed_live_busy(session: &Session) {
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 100,
                record: pi_durable::harness::generation::live_record(100, 2),
                content: DocumentContent::Base {
                    version: 0,
                    value: json!({ "run": { "taskId": 1, "inputs": [], "turns": 0 } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
}

/// 往 `pi.inbox` 排一条 reset（write），并在库里放它的 queued write submission。
async fn seed_queued_reset(session: &Session, inbox_id: i64, submission: i64, handoff: &str) {
    let items = json!([{
        "id": submission,
        "mode": "write",
        "entry": {
            "kind": "pi.reset",
            "head": "self",
            "model": [{ "role": "user", "content": handoff, "timestamp": 0 }],
        },
    }]);
    session
        .commit(
            vec![
                StorageWrite::DocumentCreate {
                    id: inbox_id,
                    record: inbox::inbox_record(inbox_id, 2),
                    content: DocumentContent::Base {
                        version: 0,
                        value: json!({ "items": items }),
                    },
                },
                StorageWrite::Submission(json!({
                    "id": submission,
                    "conversationId": 2,
                    "type": "write",
                    "status": "queued",
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
}

async fn run(path: &PathBuf, backend: Arc<FakeBackend>, input: GenerationInput) -> generation::GenerationOutcome {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let session = Arc::new(Session::open(path).unwrap());
    generation::run_generation(session, clock, backend as Arc<dyn GenerationBackend>, input)
        .await
        .unwrap()
}

fn submission(path: &PathBuf, id: i64) -> Value {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    storage
        .submissions(2)
        .unwrap()
        .into_iter()
        .find(|record| record["id"] == json!(id))
        .unwrap_or(Value::Null)
}

fn entries(path: &PathBuf) -> Vec<Value> {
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
}

fn text_of(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<String>(),
        _ => String::new(),
    }
}

fn messages_text(messages: &[Value]) -> String {
    messages.iter().map(text_of).collect::<Vec<_>>().join("\n")
}

// ── 判据 1a：reset() 空闲落地 / 忙时排队 ───────────────────────────────

#[tokio::test]
async fn a4_reset_places_when_idle_and_queues_when_busy() {
    let path = temp_db("resetcmd");
    seed_base(&path).await;
    let session = Arc::new(Session::open(&path).unwrap());
    let actor = Actor::system("test");
    // reset 的时间戳走注入的钟（不读挂钟）。
    let clock = ManualClock::new(1_000);

    // 空闲：直接落地，写一条 pi.reset（head = 自己），submission done。
    let idle = commands::reset(
        &session,
        ResetRequest {
            conversation: 2,
            handoff: Some("we were fixing the flaky test".to_string()),
            request_id: None,
        },
        &actor,
        clock.now_ms() as i64,
    )
    .await
    .unwrap();
    assert_eq!(idle.status, "done");
    let idle_entry = idle.entry_id.expect("idle reset writes an entry");
    let idle_record = entries(&path)
        .into_iter()
        .find(|entry| entry["id"] == json!(idle_entry))
        .expect("reset entry exists");
    assert_eq!(idle_record["kind"], json!("pi.reset"));
    assert_eq!(idle_record["head"], json!(idle_entry), "head 指向自己");
    assert!(
        serde_json::to_string(&idle_record).unwrap().contains("we were fixing"),
        "交接文本进了 entry: {idle_record}"
    );
    assert_eq!(submission(&path, idle.submission_id)["status"], json!("done"));

    // 忙：排进 inbox，submission queued，不写 entry。
    seed_live_busy(&session).await;
    let busy = commands::reset(
        &session,
        ResetRequest {
            conversation: 2,
            handoff: Some("next context".to_string()),
            request_id: None,
        },
        &actor,
        clock.now_ms() as i64,
    )
    .await
    .unwrap();
    assert_eq!(busy.status, "queued");
    assert_eq!(busy.entry_id, None);
    assert_eq!(submission(&path, busy.submission_id)["status"], json!("queued"));

    let storage = pi_durable::Storage::open_read_only(&path).unwrap();
    let inbox_doc = storage
        .find_document(
            &json!({ "kind": "pi.inbox", "scope": { "kind": "conversation", "conversationId": 2 } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .expect("inbox document exists");
    let inbox_id = inbox_doc["id"].as_i64().unwrap();
    let snapshot = storage
        .materialize(inbox_id, pi_durable::DocumentPoint::Current)
        .unwrap()
        .unwrap();
    let items = inbox::items_of(&snapshot.value);
    assert_eq!(items.len(), 1, "一条排队 reset");
    assert!(inbox::has_queued_reset(&items), "排的是 reset");
}

// ── 判据 1b：排队 reset 在工具边界落地 → 当前 run 以 reset 结算，旧 entry 仍在 ──

#[tokio::test]
async fn a4_queued_reset_ends_run_as_reset_and_keeps_old_entries() {
    let path = temp_db("queuedreset");
    seed_base(&path).await;
    {
        let session = Arc::new(Session::open(&path).unwrap());
        seed_queued_reset(&session, 500, 201, "fresh context").await;
    }

    let backend = FakeBackend::new(vec![Step::Tools(vec![ToolSpec {
        name: "read".to_string(),
        control: None,
    }])]);
    let outcome = run(&path, backend.clone(), input_at(300, 200)).await;

    assert_eq!(
        outcome.outcome["error"]["detail"]["reason"],
        json!("reset"),
        "outcome = {}",
        outcome.outcome
    );
    assert_eq!(submission(&path, 200)["status"], json!("unanswered"));
    assert_eq!(submission(&path, 200)["reason"], json!("reset"));
    assert_eq!(submission(&path, 201)["status"], json!("done"), "排队 reset 自己结算 done");

    let all = entries(&path);
    // 旧 entry 仍可查。
    assert!(all.iter().any(|entry| entry["id"] == json!(5)), "旧 user entry 仍在");
    // 新的 reset entry：head 指向自己。
    let reset = all
        .iter()
        .find(|entry| entry["kind"] == json!("pi.reset"))
        .expect("reset entry exists");
    assert_eq!(reset["head"], reset["id"]);
    // inbox 已清空。
    let storage = pi_durable::Storage::open_read_only(&path).unwrap();
    let inbox_doc = storage
        .find_document(
            &json!({ "kind": "pi.inbox", "scope": { "kind": "conversation", "conversationId": 2 } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .unwrap();
    let snapshot = storage
        .materialize(inbox_doc["id"].as_i64().unwrap(), pi_durable::DocumentPoint::Current)
        .unwrap()
        .unwrap();
    assert!(inbox::items_of(&snapshot.value).is_empty(), "reset 落地后 inbox 空");
}

// ── 判据 2：工具 handoff → run 继续到最终回答，下一次请求只见 handoff 文本 + 之后 entry ──

#[tokio::test]
async fn a4_tool_handoff_continues_run_in_new_context() {
    let path = temp_db("handoff");
    seed_base(&path).await;
    let backend = FakeBackend::new(vec![
        Step::Tools(vec![ToolSpec {
            name: "read".to_string(),
            control: Some(ToolControl {
                handoff: Some("We were fixing the flaky login test. Continue.".to_string()),
                ..Default::default()
            }),
        }]),
        Step::Text("final answer after handoff".to_string()),
    ]);
    let outcome = run(&path, backend.clone(), input_at(300, 200)).await;

    assert_eq!(outcome.outcome["status"], json!("completed"), "outcome = {}", outcome.outcome);
    assert_eq!(backend.stream_count(), 2, "handoff 之后 run 继续，再发一次请求");
    assert_eq!(submission(&path, 200)["status"], json!("done"));
    assert_eq!(submission(&path, 200)["answer"], json!(300));

    // 下一次请求的上下文：只有 handoff 文本，旧 user（"hello"）与工具结果都看不见。
    let requests = backend.requests();
    let second = messages_text(&requests[1]);
    assert!(
        second.contains("We were fixing the flaky login test"),
        "第二次请求看见 handoff 文本：{second}"
    );
    assert!(!second.contains("hello"), "旧 user entry 不在新上下文：{second}");
    assert!(!second.contains("result of read"), "工具结果不在新上下文：{second}");

    // reset entry 落了，旧 entry 仍在。
    let all = entries(&path);
    assert!(all.iter().any(|entry| entry["kind"] == json!("pi.reset")));
    assert!(all.iter().any(|entry| entry["id"] == json!(5)));
}

// ── 判据 3：handoff + 全 terminate → run 在 handoff 之后结束 ──────────────

#[tokio::test]
async fn a4_handoff_with_terminate_ends_run_after_handoff() {
    let path = temp_db("handoffterm");
    seed_base(&path).await;
    let backend = FakeBackend::new(vec![Step::Tools(vec![ToolSpec {
        name: "read".to_string(),
        control: Some(ToolControl {
            handoff: Some("done; next context".to_string()),
            terminate: Some(true),
            ..Default::default()
        }),
    }])]);
    let outcome = run(&path, backend.clone(), input_at(300, 200)).await;

    assert_eq!(outcome.outcome["status"], json!("completed"), "outcome = {}", outcome.outcome);
    assert_eq!(backend.stream_count(), 1, "全 terminate：handoff 之后不再发请求");

    // 答案是工具调用那条 assistant，不是 input.entry_id。
    let all = entries(&path);
    let tool_assistant = all
        .iter()
        .find(|entry| {
            entry["kind"] == json!("pi.assistant")
                && serde_json::to_string(entry).unwrap().contains("toolCall")
        })
        .expect("tool-calling assistant entry");
    assert_eq!(submission(&path, 200)["status"], json!("done"));
    assert_eq!(submission(&path, 200)["answer"], tool_assistant["id"]);

    // run.last = handoff 的那条 reset（spec §7.2 RunSummary.last）。
    let reset = all
        .iter()
        .find(|entry| entry["kind"] == json!("pi.reset"))
        .expect("handoff reset entry");
    assert_eq!(
        outcome.outcome["result"]["last"],
        reset["id"],
        "terminate 轮的 last 是它的 handoff reset；outcome = {}",
        outcome.outcome
    );
    // 旧 entry 仍可查。
    assert!(all.iter().any(|entry| entry["id"] == json!(5)));
}
