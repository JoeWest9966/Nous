//! 票 #150（D1）的判据：Inbox —— steer / followUp / admit / `SubmissionSettled` 通知。
//!
//! 对应票面判据：
//! 1. 上游 `19-inbox` 的核心场景：忙时 followUp / steer 排队、display-only write 立即落地、
//!    `whenBusy: "reject"` 拒、排队项可撤回、final 边界把 write + steer + followUp 放下并起后继 run。
//! 2. 上游 `34-submit-in-commit`：`admit_with` 在宿主自己的提交里准入；`whenIdle: "reject"` 拒；
//!    被拒时宿主自己的写也不落。
//! 3. 上游 `43-subagent-waits` 的关键点：父工具 park 在内建 `SubmissionSettled` signal 上，子代理
//!    答完自动唤醒父工具；park 期间父任务不占进程。
//! 4. abort 的 `withdraw`（默认）与 `keep`；keep 的输入在下一轮被回答；`Submission.abort()` 连
//!    keep 也撤。
//!
//! 编译/运行只在编译机（协议 §2）；判据名带 `d1_` 前缀。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::inbox;
use pi_durable::harness::submissions::{self, AdmissionError};
use pi_durable::session::commands;
use pi_durable::session::Session;
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::generation::{
    self, GenerationBackend, GenerationInput, ToolExecution,
};
use pi_durable::tasks::tool::{
    self, drive_to_stable, ToolBackend, ToolCallSpec, ToolExecutionResult, ToolRun, ToolRunRequest,
};
use pi_durable::tasks::{Scheduler, TaskStatus};
use pi_durable::types::{
    OnAbort, SubmissionDraft, SubmissionNotify, WhenBusy, WhenIdle,
};
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-d1-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

// ── 假 generation backend ──────────────────────────────────────────────

enum Step {
    Text(String),
    /// 请求一进来先通知 `entered`，等 `gate` 放行再给答案（造「busy」窗口）。
    HoldText {
        text: String,
        entered: Arc<tokio::sync::Notify>,
        gate: Arc<tokio::sync::Notify>,
    },
    /// 工具轮；工具调用会先通知 `entered`、等 `gate`（如果装了 gate）。
    Tools {
        calls: Vec<(String, Value)>,
        entered: Option<Arc<tokio::sync::Notify>>,
        gate: Option<Arc<tokio::sync::Notify>>,
    },
}

struct FakeBackend {
    streams: AtomicU64,
    tools: AtomicU64,
    requests: Mutex<Vec<Vec<Value>>>,
    script: Mutex<VecDeque<Step>>,
    tool_gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl FakeBackend {
    fn new(script: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            streams: AtomicU64::new(0),
            tools: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
            script: Mutex::new(script.into_iter().collect()),
            tool_gate: Mutex::new(None),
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

#[async_trait]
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
        let step = self.script.lock().unwrap().pop_front();
        Ok(match step {
            Some(Step::Text(text)) => text_message(&text),
            Some(Step::HoldText { text, entered, gate }) => {
                entered.notify_one();
                gate.notified().await;
                text_message(&text)
            }
            Some(Step::Tools { calls, entered, gate }) => {
                *self.tool_gate.lock().unwrap() = gate.map(|gate| {
                    (
                        entered.expect("a held tool round needs an entered notify"),
                        gate,
                    )
                });
                tool_message(&calls)
            }
            None => text_message("default answer"),
        })
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        Ok(json!({ "role": "assistant", "content": [], "stopReason": "deferred", "deferred": { "pollAfterMs": 1000 } }))
    }

    async fn execute_tool(&self, name: &str, _arguments: Value) -> ToolExecution {
        self.tools.fetch_add(1, Ordering::SeqCst);
        let gate = self.tool_gate.lock().unwrap().take();
        if let Some((entered, gate)) = gate {
            entered.notify_one();
            gate.notified().await;
        }
        ToolExecution::text(format!("result of {name}"))
    }
}

// ── 假工具 backend（父工具 park 在 SubmissionSettled 上） ───────────────

struct FakeTool {
    steps: Mutex<VecDeque<ToolStep>>,
    calls: Mutex<Vec<ToolRunRequest>>,
}

// B4 #141 给 `ToolExecutionResult` 加了 `structuredOutput` / `usage`，这个夹具的变体差过大；
// 装箱只会把每个匹配点写脏，判据本身不关心大小。
#[allow(clippy::large_enum_variant)]
enum ToolStep {
    Result(ToolExecutionResult),
    Park(Value),
}

#[async_trait]
impl ToolBackend for FakeTool {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        self.calls.lock().unwrap().push(request);
        match self.steps.lock().unwrap().pop_front() {
            Some(ToolStep::Result(result)) => Ok(ToolRun::Result(result)),
            Some(ToolStep::Park(park)) => Ok(ToolRun::Park {
                park,
                details: None,
                diagnostics: None,
            }),
            None => Err("script exhausted".to_string()),
        }
    }

    async fn cancel(
        &self,
        _tool: &str,
        _arguments: &Value,
        _checkpoint: Option<Value>,
    ) -> Result<(), String> {
        Ok(())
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

fn input_draft(content: &str) -> SubmissionDraft {
    SubmissionDraft::Input {
        content: json!(content),
        when_busy: None,
        when_idle: None,
        on_abort: None,
        entry: None,
        request_id: None,
        notify: None,
    }
}

fn steer(content: &str) -> SubmissionDraft {
    SubmissionDraft::Input {
        content: json!(content),
        when_busy: Some(WhenBusy::Steer),
        when_idle: None,
        on_abort: None,
        entry: None,
        request_id: None,
        notify: None,
    }
}

fn keep(content: &str) -> SubmissionDraft {
    SubmissionDraft::Input {
        content: json!(content),
        when_busy: None,
        when_idle: None,
        on_abort: Some(OnAbort::Keep),
        entry: None,
        request_id: None,
        notify: None,
    }
}

/// 会话 2 + 一条 user entry（id 5）+ 一条 placed 的 input submission（id 200）。
async fn seed_base(path: &Path) {
    // 先把分配器推过种子里的固定 id：后续 mint 的 entry（边界 / 答案）必须排在种子 entry 之后，
    // 否则 `scan_entries` 的 id 序会把新 entry 排到前面（测试里固定 id 与 mint 混用）。
    {
        let mut storage = pi_durable::Storage::open(path).unwrap();
        for _ in 0..16 {
            storage.mint_id().unwrap();
        }
        storage
            .commit(&[vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": 2,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "First question", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": 2,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ]], |_, _| {})
            .unwrap();
    }
}

fn read_storage(path: &Path) -> pi_durable::Storage {
    pi_durable::Storage::open_read_only(path).unwrap()
}

fn submission(path: &Path, id: i64) -> Value {
    read_storage(path)
        .submissions(2)
        .unwrap()
        .into_iter()
        .find(|record| record["id"] == json!(id))
        .unwrap_or(Value::Null)
}

fn submissions(path: &Path) -> Vec<Value> {
    read_storage(path).submissions(2).unwrap()
}

fn entries(path: &Path) -> Vec<Value> {
    let storage = read_storage(path);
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
}

fn inbox_items(path: &Path) -> Vec<inbox::InboxItem> {
    let storage = read_storage(path);
    let record = storage
        .find_document(
            &json!({ "kind": "pi.inbox", "scope": { "kind": "conversation", "conversationId": 2 } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap();
    let Some(record) = record else {
        return Vec::new();
    };
    let snapshot = storage
        .materialize(record["id"].as_i64().unwrap(), pi_durable::DocumentPoint::Current)
        .unwrap()
        .unwrap();
    inbox::items_of(&snapshot.value)
}

fn live_run(path: &Path) -> Value {
    let storage = read_storage(path);
    let record = storage
        .find_document(
            &json!({ "kind": "pi.live", "scope": { "kind": "conversation", "conversationId": 2 } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap();
    let Some(record) = record else {
        return Value::Null;
    };
    let snapshot = storage
        .materialize(record["id"].as_i64().unwrap(), pi_durable::DocumentPoint::Current)
        .unwrap()
        .unwrap();
    snapshot.value.get("run").cloned().unwrap_or(Value::Null)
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

// ── 判据 1：19-inbox 的核心场景 ────────────────────────────────────────

#[tokio::test]
async fn d1_inbox_steer_followup_write_and_withdraw_while_busy() {
    let path = temp_db("inbox");
    seed_base(&path).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let backend = FakeBackend::new(vec![
        Step::HoldText {
            text: "Answer to the first question.".to_string(),
            entered: entered.clone(),
            gate: gate.clone(),
        },
        Step::Text("Answer to the follow-up and the steer.".to_string()),
    ]);

    let session = Arc::new(Session::open(&path).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let waiting = entered.notified();
    let handle = tokio::spawn(generation::run_generation(
        session.clone(),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input_at(10, 200),
    ));
    waiting.await;

    // 忙时：默认 followUp、显式 steer、display-only write、以及会被撤回的一条。
    let follow = submissions::admit(&session, 2, &input_draft("A follow-up"), clock.now_ms())
        .await
        .unwrap();
    assert_eq!(follow.status, pi_durable::types::SubmissionStatus::Queued);
    let steer = submissions::admit(&session, 2, &steer("A steer"), clock.now_ms())
        .await
        .unwrap();
    assert_eq!(steer.status, pi_durable::types::SubmissionStatus::Queued);
    let note = submissions::admit(
        &session,
        2,
        &SubmissionDraft::Write {
            entry: json!({ "kind": "app.note", "data": "noted while busy" }),
            request_id: None,
            notify: None,
        },
        clock.now_ms(),
    )
    .await
    .unwrap();
    assert_eq!(note.status, pi_durable::types::SubmissionStatus::Done);
    assert!(note.entry.is_some(), "display-only write 立即落 entry");
    let withdrawn = submissions::admit(&session, 2, &input_draft("Never mind"), clock.now_ms())
        .await
        .unwrap();

    // whenBusy: "reject" → ConversationBusy，且不写记录。
    let rejected = submissions::admit(
        &session,
        2,
        &SubmissionDraft::Input {
            content: json!("Now or never"),
            when_busy: Some(WhenBusy::Reject),
            when_idle: None,
            on_abort: None,
            entry: None,
            request_id: None,
            notify: None,
        },
        clock.now_ms(),
    )
    .await;
    assert!(matches!(rejected, Err(AdmissionError::Busy(2))), "{rejected:?}");

    // 忙时 continue 也被拒（从不排队）。
    let continued = submissions::admit(
        &session,
        2,
        &SubmissionDraft::Continue {
            request_id: None,
            notify: None,
        },
        clock.now_ms(),
    )
    .await;
    assert!(matches!(continued, Err(AdmissionError::Busy(2))), "{continued:?}");

    // 排队 submission 可撤回（unanswered / aborted）。
    let result = submissions::abort_submission(&session, withdrawn.id, clock.now_ms())
        .await
        .unwrap();
    assert_eq!(result, "aborted");
    assert_eq!(submission(&path, withdrawn.id)["status"], json!("unanswered"));
    assert_eq!(submission(&path, withdrawn.id)["reason"], json!("aborted"));

    // 忙时 run 的 `pi.live.run.inputs` 只列已放置输入（steer 还在队列里）。
    assert_eq!(live_run(&path)["inputs"], json!([200]));
    let queued = inbox_items(&path);
    assert_eq!(queued.len(), 2, "inbox = {queued:?}");
    assert_eq!(queued[0].id(), follow.id);
    assert_eq!(queued[1].id(), steer.id);

    gate.notify_one();
    let outcome = handle.await.unwrap().unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"), "{:?}", outcome.outcome);
    assert_eq!(backend.stream_count(), 2, "答案 + 后继 run 各一次请求");

    // 后继 run 回答了 steer 与 followUp；first 已 done；write done；撤回的不再出现。
    assert_eq!(submission(&path, 200)["status"], json!("done"));
    assert_eq!(submission(&path, follow.id)["status"], json!("done"));
    assert_eq!(submission(&path, steer.id)["status"], json!("done"));
    assert_eq!(submission(&path, note.id)["status"], json!("done"));
    assert_eq!(submission(&path, withdrawn.id)["reason"], json!("aborted"));
    assert!(
        !submissions(&path)
            .iter()
            .any(|record| serde_json::to_string(record).unwrap().contains("Now or never")),
        "whenBusy: reject 不写 submission"
    );

    // 后继 run 的一次请求看见了 steer + followUp 两条 user 消息。
    let second = messages_text(&backend.requests()[1]);
    assert!(second.contains("A steer"), "后继请求看见 steer：{second}");
    assert!(second.contains("A follow-up"), "后继请求看见 followUp：{second}");

    // 最终 inbox 清空、run 收掉、transcript 里有 note。
    assert!(inbox_items(&path).is_empty(), "final 边界放下所有项");
    assert!(live_run(&path).is_null(), "没有更多触发 → idle");
    assert!(
        entries(&path).iter().any(|entry| entry["kind"] == json!("app.note")),
        "display-only write 落了 entry"
    );
}

// ── 判据 2：34-submit-in-commit 的核心场景 ─────────────────────────────

#[tokio::test]
async fn d1_admit_joins_the_hosts_commit_and_rejects_atomically() {
    let path = temp_db("submitcommit");
    seed_base(&path).await;
    let session = Arc::new(Session::open(&path).unwrap());

    // 空闲 + whenIdle: "reject" → ConversationIdle，且同批的宿主写不落。
    let visitors = |id: i64, text: &str| StorageWrite::DocumentCreate {
        id,
        record: json!({
            "id": id,
            "kind": "app.visitors",
            "scope": { "kind": "conversation", "conversationId": 2 },
            "history": "latest",
            "fork": "initial",
        }),
        content: DocumentContent::Base {
            version: 0,
            value: json!({ "sent": [{ "from": "ana", "text": text }] }),
        },
    };
    let idle = submissions::admit_with(
        &session,
        2,
        &SubmissionDraft::Input {
            content: json!("ana: Add a test for the build."),
            when_busy: Some(WhenBusy::Steer),
            when_idle: Some(WhenIdle::Reject),
            on_abort: None,
            entry: None,
            request_id: Some("ana-1".to_string()),
            notify: None,
        },
        vec![visitors(900, "must not land")],
        1_000,
    )
    .await;
    assert!(matches!(idle, Err(AdmissionError::Idle(2))), "{idle:?}");
    assert!(submissions(&path).iter().all(|record| record["id"] != json!(900)));
    assert!(submissions(&path).iter().all(|record| {
        record["requestId"] != json!("ana-1")
    }));

    // 忙时（工具挂着）：宿主自己的写 + steer 同一提交。
    let tool_entered = Arc::new(tokio::sync::Notify::new());
    let tool_gate = Arc::new(tokio::sync::Notify::new());
    let backend = FakeBackend::new(vec![
        Step::Tools {
            calls: vec![("build".to_string(), json!({}))],
            entered: Some(tool_entered.clone()),
            gate: Some(tool_gate.clone()),
        },
        Step::Text("Built, and I added the test Ana asked for.".to_string()),
    ]);
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let waiting = tool_entered.notified();
    let handle = tokio::spawn(generation::run_generation(
        session.clone(),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input_at(10, 200),
    ));
    waiting.await;

    let admitted = submissions::admit_with(
        &session,
        2,
        &SubmissionDraft::Input {
            content: json!("ana: Add a test for the build."),
            when_busy: Some(WhenBusy::Steer),
            when_idle: Some(WhenIdle::Reject),
            on_abort: None,
            entry: None,
            request_id: Some("ana-2".to_string()),
            notify: None,
        },
        vec![visitors(901, "Add a test for the build.")],
        1_000,
    )
    .await
    .unwrap();
    assert_eq!(admitted.status, pi_durable::types::SubmissionStatus::Queued);
    assert_eq!(submission(&path, admitted.id)["requestId"], json!("ana-2"));
    let stored = read_storage(&path)
        .find_document(
            &json!({ "kind": "app.visitors", "scope": { "kind": "conversation", "conversationId": 2 } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap();
    assert!(stored.is_some(), "宿主的写与准入同一提交落库");

    // 同一个 requestId 再来一次：返回同一条，不重复写。
    let again = submissions::admit(
        &session,
        2,
        &SubmissionDraft::Input {
            content: json!("ana: Add a test for the build."),
            when_busy: Some(WhenBusy::Steer),
            when_idle: Some(WhenIdle::Reject),
            on_abort: None,
            entry: None,
            request_id: Some("ana-2".to_string()),
            notify: None,
        },
        1_000,
    )
    .await
    .unwrap();
    assert_eq!(again.id, admitted.id);
    assert_eq!(
        submissions(&path)
            .iter()
            .filter(|record| record["requestId"] == json!("ana-2"))
            .count(),
        1
    );

    // 被拒的准入（whenBusy reject）连同宿主写一起不落。
    let rejected = submissions::admit_with(
        &session,
        2,
        &SubmissionDraft::Input {
            content: json!("bob: Delete everything."),
            when_busy: Some(WhenBusy::Reject),
            when_idle: None,
            on_abort: None,
            entry: None,
            request_id: Some("bob-1".to_string()),
            notify: None,
        },
        vec![visitors(902, "Delete everything.")],
        1_000,
    )
    .await;
    assert!(matches!(rejected, Err(AdmissionError::Busy(2))), "{rejected:?}");
    assert!(read_storage(&path)
        .find_document(
            &json!({ "kind": "app.visitors", "scope": { "kind": "conversation", "conversationId": 2 } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .is_some());
    assert!(read_storage(&path)
        .materialize(901, pi_durable::DocumentPoint::Current)
        .unwrap()
        .is_some());
    assert!(read_storage(&path)
        .materialize(902, pi_durable::DocumentPoint::Current)
        .unwrap()
        .is_none());

    tool_gate.notify_one();
    handle.await.unwrap().unwrap();
    // steer 在 postTools 边界加入当前 run，下一次请求就看见它。
    assert_eq!(backend.stream_count(), 2);
    let second = messages_text(&backend.requests()[1]);
    assert!(
        second.contains("ana: Add a test for the build."),
        "postTools 之后的下一次请求看见 steer：{second}"
    );
    assert_eq!(submission(&path, admitted.id)["status"], json!("done"));
}

// ── 判据 3：write / continue 的形状 ────────────────────────────────────

#[tokio::test]
async fn d1_write_is_done_without_a_run_and_continue_is_placed_without_an_entry() {
    let path = temp_db("writecontinue");
    seed_base(&path).await;
    let session = Arc::new(Session::open(&path).unwrap());

    // display-only write：立即 done、落 entry、不起 run。
    let note = submissions::admit(
        &session,
        2,
        &SubmissionDraft::Write {
            entry: json!({ "kind": "app.note", "data": "idle note" }),
            request_id: None,
            notify: None,
        },
        1_000,
    )
    .await
    .unwrap();
    assert_eq!(note.status, pi_durable::types::SubmissionStatus::Done);
    assert!(note.run.is_none(), "write 从不触发 generation");
    assert_eq!(submission(&path, note.id)["status"], json!("done"));
    assert!(entries(&path).iter().any(|entry| entry["id"] == json!(note.entry.unwrap())));

    // continue：placed、没有 entry、inputs = [自己]。
    let cont = submissions::admit(
        &session,
        2,
        &SubmissionDraft::Continue {
            request_id: None,
            notify: None,
        },
        1_000,
    )
    .await
    .unwrap();
    assert_eq!(cont.status, pi_durable::types::SubmissionStatus::Placed);
    assert!(cont.entry.is_none(), "continue 不落 entry");
    let start = cont.run.expect("continue 空闲时起 run");
    assert_eq!(start.inputs, vec![cont.id]);

    let backend = FakeBackend::new(vec![Step::Text("continued answer".to_string())]);
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let input = GenerationInput {
        conversation: 2,
        live: 100,
        inputs: start.inputs,
        submission: cont.id,
        entry_id: 0,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    };
    let outcome = generation::run_generation(session.clone(), clock, backend, input)
        .await
        .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"));
    let record = submission(&path, cont.id);
    assert_eq!(record["status"], json!("done"));
    let answer = record["answer"].as_i64().expect("continue 的 done 有 answer");
    assert!(answer > 5, "答案 entry 在边界 entry 之后：{record}");
    assert!(record.get("entry").is_none(), "continue 的 done 不带 entry：{record}");
}

// ── 判据 4：abort 的 withdraw / keep ──────────────────────────────────

#[tokio::test]
async fn d1_abort_withdraws_default_inputs_and_keeps_keep_for_the_next_run() {
    let path = temp_db("abortkeep");
    seed_base(&path).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let backend = FakeBackend::new(vec![
        Step::HoldText {
            text: "answer that never lands".to_string(),
            entered: entered.clone(),
            gate: gate.clone(),
        },
        Step::Text("answer to the kept input".to_string()),
        Step::Text("answer to the next input".to_string()),
    ]);
    let session = Arc::new(Session::open(&path).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let waiting = entered.notified();
    let handle = tokio::spawn(generation::run_generation(
        session.clone(),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input_at(10, 200),
    ));
    waiting.await;

    let plain = submissions::admit(&session, 2, &input_draft("withdraw me"), clock.now_ms())
        .await
        .unwrap();
    let kept = submissions::admit(&session, 2, &keep("kept for the next run"), clock.now_ms())
        .await
        .unwrap();
    let kept_but_aborted = submissions::admit(
        &session,
        2,
        &keep("kept, then explicitly aborted"),
        clock.now_ms(),
    )
    .await
    .unwrap();

    // 会话 abort（Stop）：默认输入撤回，keep 留着；排队 write 也留（这里没有）。
    let cancelled = commands::abort(&session, 2).await.unwrap();
    assert!(!cancelled.tasks.is_empty());
    assert_eq!(submission(&path, plain.id)["status"], json!("unanswered"));
    assert_eq!(submission(&path, plain.id)["reason"], json!("aborted"));
    assert_eq!(submission(&path, kept.id)["status"], json!("queued"));

    // `Submission.abort()` 连 keep 也撤。
    assert_eq!(
        submissions::abort_submission(&session, kept_but_aborted.id, clock.now_ms())
            .await
            .unwrap(),
        "aborted"
    );
    assert_eq!(submission(&path, kept_but_aborted.id)["status"], json!("unanswered"));

    gate.notify_one();
    let outcome = handle.await.unwrap().unwrap();
    assert_eq!(outcome.outcome["status"], json!("aborted"), "{:?}", outcome.outcome);
    assert_eq!(submission(&path, 200)["status"], json!("unanswered"));
    assert_eq!(submission(&path, kept.id)["status"], json!("queued"), "run abort 不动 inbox");

    // 下一轮：空闲 + 非空 inbox → 新输入排在 keep 后面，final 边界把两者一起放下。
    let next = submissions::admit(&session, 2, &input_draft("next question"), clock.now_ms())
        .await
        .unwrap();
    let start = next.run.expect("final 边界起了下一轮");
    assert_eq!(start.inputs, vec![kept.id], "one-at-a-time 先放 keep，再在下一轮放新输入");

    let backend = FakeBackend::new(vec![
        Step::Text("answer to the kept input".to_string()),
        Step::Text("answer to the next input".to_string()),
    ]);
    let input = GenerationInput {
        conversation: 2,
        live: 100,
        inputs: start.inputs.clone(),
        submission: start.inputs[0],
        entry_id: 0,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    };
    let outcome = generation::run_generation(session.clone(), clock, backend, input)
        .await
        .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"), "{:?}", outcome.outcome);
    assert_eq!(submission(&path, kept.id)["status"], json!("done"), "keep 在下一轮被回答");
    assert_eq!(
        submission(&path, next.id)["status"],
        json!("done"),
        "排队的新输入在再下一轮被回答"
    );
}

// ── 判据 5：wait() 在 done / unanswered 解出，取消等待不取消工作 ────────

#[tokio::test]
async fn d1_wait_resolves_on_done_and_unanswered_and_dropping_it_cancels_only_the_wait() {
    let path = temp_db("wait");
    seed_base(&path).await;
    let session = Arc::new(Session::open(&path).unwrap());
    let draft = input_draft("wait for me");
    let admitted = submissions::admit(&session, 2, &draft, 1_000).await.unwrap();

    // 取消等待 = 丢掉 future：submission 仍在队列里。
    {
        let wait = submissions::wait(&session, admitted.id);
        tokio::pin!(wait);
        let _ = tokio::time::timeout(std::time::Duration::from_millis(10), &mut wait).await;
    }
    assert_eq!(submission(&path, admitted.id)["status"], json!("placed"));

    let waiter = tokio::spawn({
        let session = session.clone();
        let id = admitted.id;
        async move { submissions::wait(&session, id).await }
    });
    submissions::settle(
        &session,
        admitted.id,
        pi_durable::types::SubmissionSettlement::Done { answer: 800 },
        1_000,
    )
    .await
    .unwrap();
    let done = waiter.await.unwrap().unwrap();
    assert_eq!(done["status"], json!("done"));
    assert_eq!(done["answer"], json!(800));

    let failed = submissions::admit(&session, 2, &input_draft("fail me"), 1_000).await.unwrap();
    let waiter = tokio::spawn({
        let session = session.clone();
        let id = failed.id;
        async move { submissions::wait(&session, id).await }
    });
    submissions::settle(
        &session,
        failed.id,
        pi_durable::types::SubmissionSettlement::Unanswered {
            reason: "aborted".to_string(),
            detail: None,
        },
        1_000,
    )
    .await
    .unwrap();
    let unanswered = waiter.await.unwrap().unwrap();
    assert_eq!(unanswered["status"], json!("unanswered"));
    assert_eq!(unanswered["reason"], json!("aborted"));
}

// ── 判据 6：父工具 park 在 SubmissionSettled 上，子代理答完自动唤醒 ────

#[tokio::test]
async fn d1_submission_settled_wakes_a_parked_parent_tool() {
    let path = temp_db("subagent");
    seed_base(&path).await;
    let session = Arc::new(Session::open(&path).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));

    // 父工具：第一次 execute park 在内建 `SubmissionSettled` 的 key `answered` 上；醒来后再 execute。
    let tool_backend = Arc::new(FakeTool {
        steps: Mutex::new(
            vec![
                ToolStep::Park(json!({
                    "kind": "sleep",
                    "signals": [{ "signal": "pi.submission-settled", "key": "answered" }],
                    "checkpoint": { "step": 1 },
                })),
                ToolStep::Result(ToolExecutionResult::text("child answered")),
            ]
            .into(),
        ),
        calls: Mutex::new(Vec::new()),
    });
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock.clone(),
        tool::tool_registry(
            tool_backend.clone() as Arc<dyn ToolBackend>,
            Arc::new(pi_durable::tasks::NoToolHooks),
        ),
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .unwrap();
    let parent = tool::start(
        &scheduler,
        2,
        &ToolCallSpec::new("subagent", json!({ "task": "find out" }), "call-1"),
    )
    .await
    .unwrap();
    let record = drive_to_stable(&scheduler, parent, clock.clone())
        .await
        .unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Sleeping);
    assert!(!scheduler.wake().await.unwrap().active, "park 期间父工具不占进程");

    // 子代理的 submission 带 notify：结算时把值投给父任务该 key。
    let child = submissions::admit(
        &session,
        2,
        &SubmissionDraft::Input {
            content: json!("delegate this"),
            when_busy: None,
            when_idle: None,
            on_abort: None,
            entry: None,
            request_id: None,
            notify: Some(SubmissionNotify {
                task_id: parent,
                key: "answered".to_string(),
            }),
        },
        clock.now_ms(),
    )
    .await
    .unwrap();

    let backend = FakeBackend::new(vec![Step::Text("the child's answer".to_string())]);
    let child_input = GenerationInput {
        conversation: 2,
        live: 100,
        inputs: child.run.unwrap().inputs,
        submission: child.id,
        entry_id: 0,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    };
    generation::run_generation(session.clone(), clock.clone(), backend, child_input)
        .await
        .unwrap();

    // 结算那一提交把记录投给了父任务的 key（值就是 done 的那条 submission）。
    let parked = scheduler.host().load(parent).await.unwrap().unwrap();
    let memo = parked.memos.clone().unwrap_or(Value::Null);
    let settled = memo.get("pi.signal.pi.submission-settled/answered").cloned();
    let settled = settled.expect("父任务收到 SubmissionSettled");
    assert_eq!(settled["version"], json!(1));
    assert_eq!(settled["value"]["status"], json!("done"));
    let child_record = submission(&path, child.id);
    assert_eq!(settled["value"]["answer"], child_record["answer"]);
    assert!(scheduler.wake().await.unwrap().active, "signal-ready 的睡眠算 active");

    // 唤醒父工具：再 execute 一次，拿到结果并终态。
    scheduler
        .run_task_now(parent, pi_durable::tasks::InvocationMode::Run)
        .await
        .unwrap();
    let record = drive_to_stable(&scheduler, parent, clock).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal
    );
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert_eq!(tool_backend.calls.lock().unwrap().len(), 2, "park 一次 + 醒来一次");
}
