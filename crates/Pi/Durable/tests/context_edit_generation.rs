//! #168：端到端证明 context-edit 改变的是**模型取材**，不只是 UI 字段。
//!
//! ## 为什么必须走 `FakeBackend`
//!
//! `active_messages` / `compaction::context_view` 的单测（`tests/context_edit.rs`）只证明
//! 「投影函数读到了编辑表」；`NOUS_PROVIDER=faux` 的假 provider 也不记录请求（它只有脚本队列）。
//! 能证明「provider 真的没收到那条 message」的唯一一条路是：[`FakeBackend`] 在 `stream()`
//! 里把每次请求的 `messages` 全量留档，判据读它（`tests/generation_reset.rs` 的同一骨架）。
//!
//! ## 判据（票面「判据」逐条）
//!
//! 1. exclude 之后，**真发起的一轮** provider 请求里没有那条 message 的正文；
//! 2. restore 之后，同一段正文回到下一次请求（latest-wins：后写的 `replace` 赢）；
//! 3. `pi.context-edit` 这条审计 entry 自己没有正文，也不进请求（无 `model`）；
//! 4. 两轮之间没有任何「只改读面投影」的中间层：请求的 messages 就是
//!    `active_messages` 的输出，这里比的是 provider 实际收到的数组。
//!
//! 判据名带 `ctx168_` 前缀。库用独立临时库，不碰 `fixtures/agent.sqlite`。
//!
//! ## 负向哨兵（2026-12-25 实测：下面这条变异让本文件变红）
//!
//! - 把 `generation::active_messages` 的 `Some("omit") => continue` 改成「什么也不做」
//!   → 判据 1 与判据 3 红（被排除的正文出现在 `FakeBackend::requests()` 里），
//!   同时 `tests/context_edit.rs` 的 `ctx164_*` 成片变红（库面/端到端两层都真在看取材）。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::commands::{
    set_context_exclusions, ContextEditAction, ContextEditRequest,
};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation::{self, GenerationBackend, GenerationInput, ToolExecution};
use pi_durable::{EntryQuery, Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

const CONVERSATION: i64 = 2;
const LIVE: i64 = 100;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-ctx168-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

// ── 假 backend：把每次请求的 messages 全量留档 ────────────────────────

struct FakeBackend {
    streams: AtomicU64,
    requests: Mutex<Vec<Vec<Value>>>,
    script: Mutex<VecDeque<String>>,
}

impl FakeBackend {
    fn new(script: Vec<&str>) -> Arc<Self> {
        Arc::new(Self {
            streams: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
            script: Mutex::new(script.into_iter().map(str::to_string).collect()),
        })
    }

    fn requests(&self) -> Vec<Vec<Value>> {
        self.requests.lock().unwrap().clone()
    }

    fn stream_count(&self) -> u64 {
        self.streams.load(Ordering::SeqCst)
    }
}

/// 全部 `content` 的正文字符串拼接（字符串与段落数组两种形状都认）。
fn text_of(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn request_texts(messages: &[Value]) -> Vec<String> {
    messages.iter().map(text_of).collect()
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
        let text = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "default answer".to_string());
        Ok(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": text }],
            "stopReason": "stop",
        }))
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        Ok(json!({
            "role": "assistant",
            "content": [],
            "stopReason": "deferred",
            "deferred": { "pollAfterMs": 1000 },
        }))
    }

    async fn execute_tool(&self, _name: &str, _arguments: Value) -> ToolExecution {
        ToolExecution::text("unused")
    }
}

// ── 夹具 ──────────────────────────────────────────────────────────────

/// 会话 2：三条带 `model` 的 user entry（5 / 6 / 7）+ 一条 placed input submission。
/// 没有 `pi.live` → 空闲（context-edit 只在空闲被接受）。
async fn seeded(path: &PathBuf) {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hello", "timestamp": 0 }],
                })),
                StorageWrite::Entry(json!({
                    "id": 6,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "secret plans", "timestamp": 1 }],
                })),
                StorageWrite::Entry(json!({
                    "id": 7,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "and more", "timestamp": 2 }],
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
        .unwrap();
    session.close().await.unwrap();
}

fn edit(ids: &[i64], action: ContextEditAction, request_id: &str) -> ContextEditRequest {
    ContextEditRequest {
        conversation: CONVERSATION,
        action,
        entry_ids: ids.to_vec(),
        request_id: request_id.to_string(),
    }
}

async fn exclude(path: &PathBuf, ids: &[i64], request_id: &str) {
    let session = Session::open(path).unwrap();
    let outcome = set_context_exclusions(&session, edit(ids, ContextEditAction::Exclude, request_id))
        .await
        .unwrap_or_else(|error| panic!("exclude {ids:?}: {error}"));
    assert_ne!(outcome.entry_id, 0, "排除改变了状态，要铸一条审计 entry");
    session.close().await.unwrap();
}

async fn restore(path: &PathBuf, ids: &[i64], request_id: &str) {
    let session = Session::open(path).unwrap();
    let outcome = set_context_exclusions(&session, edit(ids, ContextEditAction::Restore, request_id))
        .await
        .unwrap_or_else(|error| panic!("restore {ids:?}: {error}"));
    assert_ne!(outcome.entry_id, 0, "恢复改变了状态，要铸一条审计 entry");
    session.close().await.unwrap();
}

fn input_at(entry_id: i64, submission: i64) -> GenerationInput {
    GenerationInput {
        conversation: CONVERSATION,
        live: LIVE,
        inputs: vec![],
        submission,
        entry_id,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    }
}

/// 真发起一轮（真 `generation` 任务、真提交、真 provider 请求）。
async fn run(path: &PathBuf, backend: Arc<FakeBackend>, input: GenerationInput) -> Value {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let session = Arc::new(Session::open(path).unwrap());
    let outcome = generation::run_generation(
        session,
        clock,
        backend as Arc<dyn GenerationBackend>,
        input,
    )
    .await
    .expect("一轮跑得完");
    outcome.outcome
}

fn entries(path: &PathBuf) -> Vec<Value> {
    let storage = Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_entries(
            &EntryQuery {
                conversation_id: CONVERSATION,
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

// ── 判据 1：exclude 之后 provider 请求里没有那条正文 ──────────────────

#[tokio::test]
async fn ctx168_an_excluded_entry_never_reaches_the_provider_request() {
    let path = temp_db("exclude");
    seeded(&path).await;
    exclude(&path, &[6], "ce-1").await;

    let backend = FakeBackend::new(vec!["first answer"]);
    let outcome = run(&path, backend.clone(), input_at(300, 200)).await;
    assert_eq!(outcome["status"], json!("completed"), "outcome = {outcome}");
    assert_eq!(backend.stream_count(), 1, "一轮一次请求");

    let requests = backend.requests();
    assert_eq!(requests.len(), 1);
    let texts = request_texts(&requests[0]);
    assert!(
        texts.contains(&"hello".to_string()),
        "没被排除的正文照旧进请求：{texts:?}"
    );
    assert!(
        texts.contains(&"and more".to_string()),
        "同会话其它正文照旧进请求：{texts:?}"
    );
    assert!(
        !texts.contains(&"secret plans".to_string()),
        "被排除的正文不许出现在 provider 请求里：{texts:?}"
    );

    // 审计 entry 自己无 `model` → 不进请求正文（不是「空消息」混进去）。
    assert_eq!(
        requests[0].len(),
        2,
        "请求里只有两段正文（第三条被排除，审计 entry 不占位）：{texts:?}"
    );

    // 排除不改历史：三条 entry 与两条审计记录都在库里。
    let all = entries(&path);
    for id in [5, 6, 7] {
        assert!(
            all.iter().any(|entry| entry["id"] == json!(id)),
            "entry {id} 仍在库里"
        );
    }
    assert_eq!(
        all.iter()
            .filter(|entry| entry["kind"] == json!("pi.context-edit"))
            .count(),
        1,
        "一次 exclude 一条审计 entry：{all:?}"
    );
}

// ── 判据 2：restore 之后正文回到下一次请求（latest-wins）─────────────

#[tokio::test]
async fn ctx168_a_restore_brings_the_original_text_back_to_the_provider() {
    let path = temp_db("restore");
    seeded(&path).await;
    // 空闲窗口里先排除、再恢复（#167：忙时 409，不排队；这里两件都在一轮之前做完）。
    exclude(&path, &[6], "ce-1").await;
    restore(&path, &[6], "ce-2").await;

    let backend = FakeBackend::new(vec!["answer after restore"]);
    let outcome = run(&path, backend.clone(), input_at(300, 200)).await;
    assert_eq!(outcome["status"], json!("completed"), "outcome = {outcome}");

    let requests = backend.requests();
    assert_eq!(requests.len(), 1, "一轮一次请求");
    let texts = request_texts(&requests[0]);
    assert!(
        texts.contains(&"secret plans".to_string()),
        "restore 之后正文必须回到 provider 请求里：{texts:?}"
    );
    assert_eq!(
        texts,
        ["hello", "secret plans", "and more"],
        "latest-wins：最后一条 edit 是 replace，三段正文按 entry 顺序都在"
    );

    // 两条审计 entry 都在，restore 是后写的那条（`scan_entries` 新的在前，按 id 翻回来）。
    let mut all = entries(&path);
    all.sort_by_key(|entry| entry["id"].as_i64().unwrap_or(0));
    let edits: Vec<_> = all
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.context-edit"))
        .collect();
    assert_eq!(edits.len(), 2, "exclude + restore 各一条：{all:?}");
    assert_eq!(edits[0]["edits"][0]["action"], json!("omit"));
    assert_eq!(edits[1]["edits"][0]["action"], json!("replace"));
    assert_eq!(
        edits[1]["edits"][0]["messages"],
        json!([{ "role": "user", "content": "secret plans", "timestamp": 1 }]),
        "restore 的 replace 带的是引擎从库里读到的**原始 model**（逐字节）：{all:?}"
    );
}

// ── 判据 3：再 exclude 一次是 latest-wins，正文又消失 ─────────────────

#[tokio::test]
async fn ctx168_a_second_exclude_wins_over_the_restore_in_the_next_request() {
    let path = temp_db("latest");
    seeded(&path).await;
    exclude(&path, &[6], "ce-1").await;
    restore(&path, &[6], "ce-2").await;
    exclude(&path, &[6], "ce-3").await;

    let backend = FakeBackend::new(vec!["answer"]);
    let outcome = run(&path, backend.clone(), input_at(300, 200)).await;
    assert_eq!(outcome["status"], json!("completed"), "outcome = {outcome}");
    let texts = request_texts(&backend.requests()[0]);
    assert!(
        !texts.contains(&"secret plans".to_string()),
        "最后一条 edit 是 omit → 正文不在请求里：{texts:?}"
    );
    assert_eq!(texts, ["hello", "and more"], "其余正文不受影响");
}
