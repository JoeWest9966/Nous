//! 票 #151（D2）判据：压缩（手动 / 阈值 / 溢出）、溢出重试一次、stale、四层取值、live、usage、entry 形状。
//!
//! 时间走 `ManualClock`，provider 用假 backend（聊天与摘要分开计数）。判据名带 `d2_` 前缀。
//! 驱动走 `Scheduler::run_once`（会顺带驱动阻塞压缩子任务），睡觉用推进虚拟钟。
//!
//! ## 负向哨兵（#163 评审 P-1 补的 `ctx168_*` 两条）
//!
//! - 删掉 `harness/compaction.rs::contribution` 的 `Some("omit") => return Vec::new()`
//!   → `ctx168_compaction_summary_omits_excluded_content` 红（被排除的正文重新进摘要请求）。
//! - 把 `replace` 分支接成忽略 / 退化成 `omit`，或把 latest-wins 改成先来者赢
//!   → `ctx168_compaction_summary_uses_restored_content` 红（摘要里拿到旧正文而不是恢复内容）。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::compaction::{
    compaction_policy, CompactionDecision, CompactionRange, CompactionSettings,
    PartialCompactionPolicy,
};
use pi_durable::harness::generation::RetryPolicy;
use pi_durable::harness::live::LiveState;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation::{
    self, GenerationBackend, GenerationInput, ToolExecution,
};
use pi_durable::tasks::{compaction, Scheduler, TaskStatus};
use pi_durable::types::TaskRecord;
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-d2-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

const CONVERSATION: i64 = 2;
const LIVE: i64 = 100;
const USAGE: i64 = 500;

// ── 假 backend ────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum ChatStep {
    Text(String),
    Overflow(String),
}

#[derive(Clone, Debug)]
enum SummaryStep {
    Ok { text: String, usage: Option<Value> },
    Error { message: String, retryable: bool },
}

struct FakeBackend {
    chat: Mutex<VecDeque<ChatStep>>,
    summary: Mutex<VecDeque<SummaryStep>>,
    decisions: Mutex<VecDeque<CompactionDecision>>,
    hooks: Mutex<Vec<CompactionRange>>,
    summary_inputs: Mutex<Vec<Vec<Value>>>,
    streams: AtomicU64,
    summaries: AtomicU64,
    window: Mutex<(u64, u64)>,
    settings: Mutex<CompactionSettings>,
    retry: Mutex<RetryPolicy>,
}

impl FakeBackend {
    fn new(chat: Vec<ChatStep>, summary: Vec<SummaryStep>) -> Arc<Self> {
        Arc::new(Self {
            chat: Mutex::new(chat.into_iter().collect()),
            summary: Mutex::new(summary.into_iter().collect()),
            decisions: Mutex::new(VecDeque::new()),
            hooks: Mutex::new(Vec::new()),
            summary_inputs: Mutex::new(Vec::new()),
            streams: AtomicU64::new(0),
            summaries: AtomicU64::new(0),
            window: Mutex::new((1_000_000, 10_000)),
            settings: Mutex::new(CompactionSettings::default()),
            retry: Mutex::new(RetryPolicy { enabled: false, max_retries: 0, delay_ms: 1_000 }),
        })
    }

    fn window(self: &Arc<Self>, context: u64, max: u64) -> Arc<Self> {
        *self.window.lock().unwrap() = (context, max);
        self.clone()
    }

    fn settings(self: &Arc<Self>, settings: CompactionSettings) -> Arc<Self> {
        *self.settings.lock().unwrap() = settings;
        self.clone()
    }

    /// 摘要失败时的重试策略（默认关）。
    fn retry(self: &Arc<Self>, max_retries: u64, delay_ms: u64) -> Arc<Self> {
        *self.retry.lock().unwrap() = RetryPolicy { enabled: true, max_retries, delay_ms };
        self.clone()
    }

    /// `beforeCompact` 的剧本（第一个决策获胜）。
    fn decisions(self: &Arc<Self>, decisions: Vec<CompactionDecision>) -> Arc<Self> {
        *self.decisions.lock().unwrap() = decisions.into_iter().collect();
        self.clone()
    }

    fn hook_ranges(&self) -> Vec<CompactionRange> {
        self.hooks.lock().unwrap().clone()
    }

    fn stream_count(&self) -> u64 {
        self.streams.load(Ordering::SeqCst)
    }
    fn summary_count(&self) -> u64 {
        self.summaries.load(Ordering::SeqCst)
    }

    /// 每次 `summarize` 收到的完整消息数组（证明摘要取材，不只是计数）。
    fn summary_inputs(&self) -> Vec<Vec<Value>> {
        self.summary_inputs.lock().unwrap().clone()
    }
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
        Ok(match self.chat.lock().unwrap().pop_front() {
            Some(ChatStep::Text(text)) => json!({
                "role": "assistant", "content": [{ "type": "text", "text": text }], "stopReason": "stop",
                "provider": "fake", "model": "m",
            }),
            Some(ChatStep::Overflow(message)) => json!({
                "role": "assistant", "content": [], "stopReason": "error", "errorMessage": message,
            }),
            None => json!({
                "role": "assistant", "content": [], "stopReason": "error", "errorMessage": "prompt is too long",
            }),
        })
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        Err("not wired".to_string())
    }

    async fn execute_tool(&self, _name: &str, _arguments: Value) -> ToolExecution {
        ToolExecution::text("ok")
    }

    fn model_window(&self, _model: &Value) -> Option<(u64, u64)> {
        let window = *self.window.lock().unwrap();
        if window.0 > 0 {
            Some(window)
        } else {
            None
        }
    }

    fn compaction_settings(&self) -> CompactionSettings {
        self.settings.lock().unwrap().clone()
    }

    async fn before_compact(&self, range: &CompactionRange) -> Option<CompactionDecision> {
        self.hooks.lock().unwrap().push(range.clone());
        self.decisions.lock().unwrap().pop_front()
    }

    async fn summarize(
        &self,
        _model: &Value,
        messages: Vec<Value>,
        _max_tokens: u64,
    ) -> Result<Value, String> {
        self.summaries.fetch_add(1, Ordering::SeqCst);
        self.summary_inputs.lock().unwrap().push(messages);
        Ok(match self.summary.lock().unwrap().pop_front() {
            Some(SummaryStep::Ok { text, usage }) => {
                let mut message = json!({
                    "role": "assistant",
                    "content": [{ "type": "text", "text": text }],
                    "stopReason": "stop",
                    "provider": "fake",
                    "model": "m",
                });
                if let Some(usage) = usage {
                    message["usage"] = usage;
                }
                message
            }
            Some(SummaryStep::Error { message, retryable }) => json!({
                "role": "assistant", "content": [], "stopReason": "error",
                "errorMessage": message, "retryable": retryable,
            }),
            None => json!({
                "role": "assistant", "content": [{ "type": "text", "text": "default summary" }],
                "stopReason": "stop", "provider": "fake", "model": "m",
            }),
        })
    }

    fn retry_policy(&self) -> RetryPolicy {
        *self.retry.lock().unwrap()
    }
}

// ── 夹具 ──────────────────────────────────────────────────────────────

fn user_entry(id: i64, text: &str) -> Value {
    json!({ "id": id, "conversationId": CONVERSATION, "kind": "pi.user",
        "model": [{ "role": "user", "content": text, "timestamp": 0 }] })
}
fn assistant_entry(id: i64, text: &str) -> Value {
    json!({ "id": id, "conversationId": CONVERSATION, "kind": "pi.assistant",
        "model": [{ "role": "assistant", "content": [{ "type": "text", "text": text }], "timestamp": 0 }] })
}

async fn seed(path: &PathBuf, entries: Vec<Value>, last_submission_entry: i64) {
    let session = Session::open(path).unwrap();
    let mut writes = vec![
        StorageWrite::Conversation(json!({ "id": CONVERSATION })),
        StorageWrite::DocumentCreate {
            id: LIVE,
            record: pi_durable::harness::generation::live_record(LIVE, CONVERSATION),
            content: DocumentContent::Base { version: 0, value: json!({}) },
        },
        StorageWrite::Submission(json!({
            "id": 200, "conversationId": CONVERSATION, "type": "input",
            "status": "placed", "entry": last_submission_entry,
        })),
        StorageWrite::DocumentCreate {
            id: USAGE,
            record: json!({ "id": USAGE, "kind": "pi.usage",
                "scope": { "kind": "conversation", "conversationId": CONVERSATION },
                "history": "latest", "fork": "initial" }),
            content: DocumentContent::Base { version: 0, value: json!({ "models": {}, "tools": {} }) },
        },
    ];
    for entry in entries {
        writes.push(StorageWrite::Entry(entry));
    }
    session.commit(writes, CommitOptions::default()).await.unwrap();
}

async fn append_entry(path: &PathBuf, entry: Value) {
    let session = Session::open(path).unwrap();
    session
        .commit(vec![StorageWrite::Entry(entry)], CommitOptions::default())
        .await
        .unwrap();
}

fn input(entry_id: i64) -> GenerationInput {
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

async fn read_entries(path: &PathBuf) -> Vec<Value> {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: CONVERSATION,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            1000,
            None,
        )
        .unwrap()
        .unwrap()
        .items
}

/// 库里的下一个 id（`Storage::next_id`，跨表单调）。答案 entry id 由调用方预铸，必须避开
/// 「下一次 mint 出来的 id」（那会和任务 / 摘要 entry 撞 id），所以留一段距离。
fn next_id(path: &PathBuf) -> i64 {
    read_storage(path).next_id()
}

fn read_storage(path: &PathBuf) -> pi_durable::Storage {
    pi_durable::Storage::open_read_only(path).unwrap()
}

/// 读一条 submission（只读连接，不拿 `Session` 的写面）。
fn submission(path: &PathBuf, id: i64) -> Value {
    read_storage(path)
        .submission(id)
        .unwrap()
        .unwrap_or_else(|| panic!("submission {id} 不在"))
}

async fn live_state(path: &PathBuf) -> LiveState {
    let session = Session::open(path).unwrap();
    let document = session.snapshot(LIVE).await.unwrap().unwrap();
    serde_json::from_value(document.value).unwrap()
}

async fn pump(scheduler: &Arc<Scheduler>, clock: &Arc<ManualClock>, id: i64) -> TaskRecord {
    loop {
        let record = scheduler.host().load(id).await.unwrap().unwrap();
        if pi_durable::tasks::status(&record).unwrap() == TaskStatus::Terminal {
            return record;
        }
        let progressed = scheduler.run_once().await.unwrap();
        let record = scheduler.host().load(id).await.unwrap().unwrap();
        if pi_durable::tasks::status(&record).unwrap() == TaskStatus::Terminal {
            return record;
        }
        if !progressed {
            let wake = scheduler.wake().await.unwrap();
            match wake.at {
                Some(at) if at > clock.now_ms() => clock.advance(at - clock.now_ms()),
                Some(_) => clock.advance(1),
                None => panic!("task {id} stuck"),
            }
        }
    }
}

/// 建一个含 generation + compaction 的 scoped scheduler。
async fn scheduler_for(
    path: &PathBuf,
    clock: Arc<ManualClock>,
    backend: Arc<dyn GenerationBackend>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).unwrap());
    let registry = generation::generation_registry(backend);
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

fn small_keep_recent() -> CompactionSettings {
    CompactionSettings { keep_recent_tokens: Some(1), ..Default::default() }
}

// ── 判据：溢出 → 压缩 → 重试一次（成功） ─────────────────────────────

#[tokio::test]
async fn d2_overflow_compacts_then_retries_once_and_answers() {
    let path = temp_db("overflow-ok");
    seed(
        &path,
        vec![
            user_entry(5, "hello there"),
            assistant_entry(6, "hi"),
            user_entry(7, "what next"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![ChatStep::Overflow("prompt is too long".into()), ChatStep::Text("answer after compaction".into())],
        vec![SummaryStep::Ok { text: "the summary".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"), "outcome={}", outcome.outcome);
    assert_eq!(backend.stream_count(), 2, "一次溢出 + 一次重试");
    assert_eq!(backend.summary_count(), 1, "压了一次");
    let entries = read_entries(&path).await;
    assert!(
        entries.iter().any(|entry| entry["kind"] == json!("pi.compaction")),
        "有一条 pi.compaction entry：{entries:?}"
    );
}

// ── 判据：溢出 → 压缩 → 重试仍溢出 → 报错 ────────────────────────────

#[tokio::test]
async fn d2_overflow_retries_only_once_then_fails() {
    let path = temp_db("overflow-fail");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "again")],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![
            ChatStep::Overflow("prompt is too long".into()),
            ChatStep::Overflow("prompt is too long".into()),
            ChatStep::Text("should not reach".into()),
        ],
        vec![SummaryStep::Ok { text: "the summary".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("failed"));
    assert_eq!(outcome.outcome["error"]["detail"]["reason"], json!("model_error"));
    assert_eq!(backend.stream_count(), 2, "溢出只重试一次（第二次仍溢出即失败）");
    assert_eq!(backend.summary_count(), 1, "只压一次");
}

// ── 判据：阻塞阈值 → 压缩 → 再发请求 ────────────────────────────────

#[tokio::test]
async fn d2_blocking_threshold_compacts_before_request() {
    let path = temp_db("threshold");
    // 长文本使估算越过阻塞阈值（context 200, reserve 10 → 阈值 190）。
    seed(
        &path,
        vec![
            user_entry(5, &"x".repeat(700)),
            assistant_entry(6, &"y".repeat(700)),
            user_entry(7, "short"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![ChatStep::Text("answered".into())],
        vec![SummaryStep::Ok { text: "summarized".into(), usage: None }],
    )
    .window(200, 100)
    .settings(CompactionSettings {
        reserve_tokens: Some(10),
        keep_recent_tokens: Some(1),
        background_tokens: Some(0),
        ..Default::default()
    });
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 1, "阈值压缩后只发一次正常请求");
    assert_eq!(backend.summary_count(), 1, "阈值触发了压缩");
    let entries = read_entries(&path).await;
    let compaction_entry = entries
        .iter()
        .find(|entry| entry["kind"] == json!("pi.compaction"))
        .expect("有一条 pi.compaction");
    // entry 形状：head 是数字（firstKept）、data.reason、model[0] 是 user 包起来的那段。
    assert!(compaction_entry["head"].as_i64().is_some(), "head 是 firstKept（数字）");
    assert_eq!(compaction_entry["data"]["reason"], json!("threshold"));
    let text = compaction_entry["model"][0]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("summarized"), "包起来的是摘要：{text}");
}

// ── 判据：后台阈值压缩（会话自有），生成不等它 ─────────────────────

#[tokio::test]
async fn d2_background_threshold_starts_conversation_owned_compaction() {
    let path = temp_db("background");
    seed(
        &path,
        vec![
            user_entry(5, &"x".repeat(700)),
            assistant_entry(6, &"y".repeat(700)),
            user_entry(7, "short"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    // 阈值 190；后台阈值 190-50=140。估算 ~ 400 在 140 与 190 之间 → 后台。
    let backend = FakeBackend::new(
        vec![ChatStep::Text("answered".into())],
        vec![SummaryStep::Ok { text: "bg summary".into(), usage: None }],
    )
    .window(200, 100)
    .settings(CompactionSettings {
        reserve_tokens: Some(10),
        keep_recent_tokens: Some(1),
        background_tokens: Some(50),
        ..Default::default()
    });
    let session = Arc::new(Session::open(&path).unwrap());
    let registry = generation::generation_registry(backend.clone() as Arc<dyn GenerationBackend>);
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock.clone(),
        registry,
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .unwrap();
    let task_id = generation::start(&session, &scheduler, &input(300)).await.unwrap();
    let record = pump(&scheduler, &clock, task_id).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 1, "后台压缩不阻塞请求");
    // 后台压缩任务由后续调度驱动到完成。
    for _ in 0..20 {
        scheduler.run_once().await.unwrap();
    }
    // 后台压缩任务在 pi.live.compactions 里出现过（跑到终态后清掉），这里断言它真压了一条。
    let entries = read_entries(&path).await;
    assert!(
        entries.iter().any(|entry| entry["kind"] == json!("pi.compaction")),
        "后台压缩产出了摘要：{entries:?}"
    );
}

// ── 判据：手动空闲压缩立即放置 ──────────────────────────────────────

#[tokio::test]
async fn d2_manual_compaction_when_idle_places_immediately() {
    let path = temp_db("manual");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "next")],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![SummaryStep::Ok { text: "manual summary".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(&scheduler, CONVERSATION, LIVE, json!({"provider":"fake","modelId":"m"}), Some("keep it short".into()))
        .await
        .unwrap();
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert_eq!(backend.summary_count(), 1);
    let entries = read_entries(&path).await;
    assert!(entries.iter().any(|e| e["kind"] == json!("pi.compaction")));
    // 状态已清。
    assert!(live_state(&path).await.compactions.is_none());
    drop(session);
}

// ── 判据：#163 总验收「compaction 摘要不含 excluded 内容」 ──────────

/// 摘要有没拿到某段正文：把 `summarize` 收到的整批消息序列化后查子串。
fn summary_text(backend: &FakeBackend) -> String {
    serde_json::to_string(&backend.summary_inputs()).unwrap()
}

fn context_edit_entry(id: i64, edits: Value) -> Value {
    json!({
        "id": id,
        "conversationId": CONVERSATION,
        "kind": "pi.context-edit",
        "edits": edits,
    })
}

#[tokio::test]
async fn ctx168_compaction_summary_omits_excluded_content() {
    let path = temp_db("ctx168-omit");
    seed(
        &path,
        vec![
            user_entry(5, "SECRET-EXCLUDED"),
            assistant_entry(6, "visible answer"),
            user_entry(7, "next"),
            // 真实写命令会追加一条无 `model` 的审计 entry；这里只造它的 `edits` 形状。
            context_edit_entry(8, json!([{ "action": "omit", "target": 5 }])),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![SummaryStep::Ok { text: "summary".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(
        &scheduler,
        CONVERSATION,
        LIVE,
        json!({ "provider": "fake", "modelId": "m" }),
        None,
    )
    .await
    .unwrap();
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert_eq!(backend.summary_count(), 1, "摘要确实被请求了");

    let text = summary_text(&backend);
    assert!(
        !text.contains("SECRET-EXCLUDED"),
        "被 exclude 的正文不许进摘要请求：{text}"
    );
    assert!(
        text.contains("visible answer"),
        "未被排除的内容仍要在摘要源里（否则判据只是空转）：{text}"
    );
    drop(session);
}

#[tokio::test]
async fn ctx168_compaction_summary_uses_restored_content() {
    let path = temp_db("ctx168-restore");
    seed(
        &path,
        vec![
            user_entry(5, "ORIGINAL-EXCLUDED"),
            assistant_entry(6, "visible answer"),
            user_entry(7, "next"),
            context_edit_entry(8, json!([{ "action": "omit", "target": 5 }])),
            // restore 写的是 `replace`（内容由引擎从原始 model 读）；跨 entry latest-wins。
            context_edit_entry(
                9,
                json!([{
                    "action": "replace",
                    "target": 5,
                    "messages": [{ "role": "user", "content": "RESTORED-CONTENT", "timestamp": 0 }],
                }]),
            ),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![SummaryStep::Ok { text: "summary".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(
        &scheduler,
        CONVERSATION,
        LIVE,
        json!({ "provider": "fake", "modelId": "m" }),
        None,
    )
    .await
    .unwrap();
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));

    let text = summary_text(&backend);
    assert!(
        text.contains("RESTORED-CONTENT"),
        "restore 后摘要源要用 replace 的内容：{text}"
    );
    assert!(
        !text.contains("ORIGINAL-EXCLUDED"),
        "latest-wins：后写的一条 replace 覆盖先前的 omit：{text}"
    );
    drop(session);
}

// ── 判据：abort 取消手动压缩 ────────────────────────────────────────

#[tokio::test]
async fn d2_abort_cancels_manual_compaction() {
    let path = temp_db("manual-abort");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "next")],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![SummaryStep::Ok { text: "should not appear".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(&scheduler, CONVERSATION, LIVE, json!({"provider":"fake","modelId":"m"}), None)
        .await
        .unwrap();
    // 还没跑就 Esc（会话级 `abort()`）：它给这个会话所有活任务打 abort 标记，压缩任务也在内。
    pi_durable::session::commands::abort(&session, CONVERSATION)
        .await
        .unwrap();
    let marked = scheduler.host().load(id).await.unwrap().unwrap();
    assert!(marked.abort_requested, "abort() 给压缩任务打了标记");
    // 调度器跑 abort handler：终态 aborted，不写 entry。
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Terminal);
    assert_eq!(record.state["outcome"]["status"], json!("aborted"));
    let entries = read_entries(&path).await;
    assert!(
        !entries.iter().any(|e| e["kind"] == json!("pi.compaction")),
        "中止的压缩不写 entry"
    );
    assert_eq!(backend.summary_count(), 0, "中止后不再请模型摘要");
    drop(session);
}

// ── 判据：多个在飞摘要，stale 语义下切最远者生效 ───────────────────

/// 用给定 firstKept/tail 在 `summarize` 相位种一条压缩任务。
async fn seed_summarizing_task(
    path: &PathBuf,
    first_kept: i64,
    tail: i64,
) -> i64 {
    let session = Arc::new(Session::open(path).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let host = pi_durable::session::tasks::TaskHost::new(session.clone(), clock);
    let input = compaction_input(first_kept, tail);
    let task = host
        .create(pi_durable::session::tasks::NewTask {
            conversation_id: CONVERSATION,
            kind: compaction::COMPACTION_KIND.to_string(),
            version: 1,
            input: serde_json::to_value(&input).unwrap(),
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint: json!({
                "phase": "summarize", "attempt": 1,
                "model": { "provider": "fake", "modelId": "m" },
                "firstKept": first_kept, "tail": tail, "maxTokens": 100,
            }),
        })
        .await
        .unwrap();
    task.id
}

fn compaction_input(first_kept: i64, tail: i64) -> compaction::CompactionInput {
    compaction::CompactionInput {
        conversation: CONVERSATION,
        live: LIVE,
        reason: pi_durable::harness::live::CompactionReason::Manual,
        instructions: None,
        model: json!({ "provider": "fake", "modelId": "m" }),
        first_kept: Some(first_kept),
        tail: Some(tail),
        max_tokens: Some(100),
    }
}

#[tokio::test]
async fn d2_multiple_in_flight_farther_cut_wins() {
    let path = temp_db("stale");
    seed(
        &path,
        vec![
            user_entry(5, "u5"),
            assistant_entry(6, "a6"),
            user_entry(7, "u7"),
            assistant_entry(8, "a8"),
            user_entry(9, "u9"),
        ],
        9,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![
            SummaryStep::Ok { text: "near".into(), usage: None },
            SummaryStep::Ok { text: "far-should-stale".into(), usage: None },
        ],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;

    // A：切在 entry 7（较远，先跑先落）；B：切在 entry 5（更近，后跑应 stale）。
    let a = seed_summarizing_task(&path, 7, 9).await;
    let b = seed_summarizing_task(&path, 5, 9).await;
    let ra = pump(&scheduler, &clock, a).await;
    assert_eq!(ra.state["outcome"]["status"], json!("completed"));
    let before = read_entries(&path).await;
    let heads: Vec<i64> = before.iter().filter_map(|e| e["head"].as_i64()).collect();
    assert_eq!(heads.last().copied(), Some(7), "A 的 head 是 7");

    let rb = pump(&scheduler, &clock, b).await;
    assert_eq!(rb.state["outcome"]["status"], json!("completed"));
    let after = read_entries(&path).await;
    assert_eq!(after.len(), before.len(), "B 的摘要 stale，不落 entry");
    let heads_after: Vec<i64> = after.iter().filter_map(|e| e["head"].as_i64()).collect();
    assert_eq!(heads_after.last().copied(), Some(7), "切得最远者（7）生效");
    drop(session);
}

// ── 判据：失败写 compactionFailure，成功清掉；usage 记账 ────────────

#[tokio::test]
async fn d2_failure_sets_live_failure_and_usage_is_recorded() {
    let path = temp_db("usage-fail");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "next")],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![
            SummaryStep::Error { message: "provider blew up".into(), retryable: false },
        ],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(&scheduler, CONVERSATION, LIVE, json!({"provider":"fake","modelId":"m"}), None)
        .await
        .unwrap();
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(record.state["outcome"]["status"], json!("failed"));
    assert_eq!(record.state["outcome"]["error"]["detail"]["reason"], json!("model_error"));
    let live = live_state(&path).await;
    let failure = live.compaction_failure.expect("compactionFailure 记下了");
    assert_eq!(failure.task_id, id);
    assert!(failure.error.contains("provider blew up"));
    assert!(live.compactions.is_none(), "失败也删掉运行中状态");
    drop(session);
}

#[tokio::test]
async fn d2_summary_usage_goes_into_pi_usage() {
    let path = temp_db("usage");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "next")],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![SummaryStep::Ok {
            text: "sum".into(),
            usage: Some(json!({
                "input": 40, "output": 10, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 50,
                "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
            })),
        }],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(&scheduler, CONVERSATION, LIVE, json!({"provider":"fake","modelId":"m"}), None)
        .await
        .unwrap();
    let _ = pump(&scheduler, &clock, id).await;
    let usage = session.snapshot(USAGE).await.unwrap().unwrap().value;
    assert_eq!(usage["models"]["fake/m"]["input"], json!(40));
    assert_eq!(usage["models"]["fake/m"]["totalTokens"], json!(50));
    drop(session);
}

// ── 判据：摘要失败的退避写进 pi.live.compactions 的 retry ────────────

#[tokio::test]
async fn d2_summary_retry_backoff_shows_in_live() {
    let path = temp_db("summary-retry");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "next")],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![
            SummaryStep::Error { message: "rate limited".into(), retryable: true },
            SummaryStep::Ok { text: "second time lucky".into(), usage: None },
        ],
    )
    .settings(small_keep_recent())
    .retry(1, 5_000);
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(
        &scheduler,
        CONVERSATION,
        LIVE,
        json!({ "provider": "fake", "modelId": "m" }),
        None,
    )
    .await
    .unwrap();
    // 跑一轮：select + summarize 失败 → 睡着退避。这时 live 里能看见 attempt / retry。
    scheduler.run_once().await.unwrap();
    let live = live_state(&path).await;
    let status = live
        .compactions
        .as_ref()
        .and_then(|statuses| statuses.iter().find(|each| each.task_id == id))
        .expect("运行中的压缩状态还在");
    assert_eq!(status.trigger, pi_durable::harness::live::CompactionReason::Manual);
    assert!(!status.blocking, "会话自有的压缩不阻塞生成");
    assert_eq!(status.attempt, 1);
    let retry = status.retry.as_ref().expect("退避写进了 retry");
    assert!(retry.at >= 1_000 + 5_000, "at 是退避到点：{}", retry.at);
    assert!(retry.error.contains("rate limited"), "{}", retry.error);

    // 睡醒后第二次摘要成功，摘要落库、状态清掉。
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert_eq!(backend.summary_count(), 2, "失败一次 + 成功一次");
    assert!(live_state(&path).await.compactions.is_none());
    let entries = read_entries(&path).await;
    let entry = entries
        .iter()
        .find(|entry| entry["kind"] == json!("pi.compaction"))
        .expect("第二次摘要落库");
    let text = entry["model"][0]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("second time lucky"), "{text}");
    drop(session);
}

// ── 判据：会话 enabled:false 关掉阈值与溢出压缩；溢出也不直接重试 ────

#[tokio::test]
async fn d2_enabled_false_disables_threshold_and_overflow() {
    let path = temp_db("disabled");
    seed(
        &path,
        vec![
            user_entry(5, &"x".repeat(700)),
            assistant_entry(6, &"y".repeat(700)),
            user_entry(7, "short"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![ChatStep::Overflow("prompt is too long".into())],
        vec![SummaryStep::Ok { text: "should not happen".into(), usage: None }],
    )
    .window(200, 100)
    .settings(CompactionSettings {
        enabled: Some(false),
        reserve_tokens: Some(10),
        keep_recent_tokens: Some(1),
        background_tokens: Some(0),
        ..Default::default()
    });
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();

    // 阈值压缩没起（一次请求），溢出也不重试（`stream_count == 1` 就是它只发了一次）。
    assert_eq!(outcome.outcome["status"], json!("failed"));
    assert_eq!(outcome.outcome["error"]["detail"]["reason"], json!("model_error"));
    assert_eq!(backend.stream_count(), 1, "溢出永远不直接重试");
    assert_eq!(backend.summary_count(), 0, "enabled:false 不摘要");
    let entries = read_entries(&path).await;
    assert!(
        !entries.iter().any(|entry| entry["kind"] == json!("pi.compaction")),
        "关掉压缩就不落 pi.compaction"
    );
}

// ── 判据：四层取值（modelOverrides 换模型阈值随之变） ───────────────

#[test]
fn d2_model_overrides_change_threshold_with_model() {
    let mut settings = CompactionSettings::default();
    settings.model_overrides.insert(
        "local/small-32k".to_string(),
        PartialCompactionPolicy { keep_recent_tokens: Some(8_000), ..Default::default() },
    );
    settings.keep_recent_tokens = Some(20_000);
    let conversation = CompactionSettings { keep_recent_tokens: Some(60_000), ..Default::default() };
    let small = compaction_policy(&settings, &json!({"provider":"local","modelId":"small-32k"}), Some(&conversation));
    let large = compaction_policy(&settings, &json!({"provider":"large","modelId":"1m"}), Some(&conversation));
    assert_eq!(small.keep_recent_tokens, 8_000, "小窗口模型用它的 override");
    assert_eq!(large.keep_recent_tokens, 60_000, "大窗口模型用会话自己的字段");
}

// ── 判据：阻塞压缩失败 → 生成失败、不发请求、输入 unanswered + detail ──

#[tokio::test]
async fn d2_blocking_compaction_failure_fails_generation_without_request() {
    let path = temp_db("threshold-fail");
    seed(
        &path,
        vec![
            user_entry(5, &"x".repeat(700)),
            assistant_entry(6, &"y".repeat(700)),
            user_entry(7, "short"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![ChatStep::Text("must not be sent".into())],
        vec![SummaryStep::Error { message: "provider blew up".into(), retryable: false }],
    )
    .window(200, 100)
    .settings(CompactionSettings {
        reserve_tokens: Some(10),
        keep_recent_tokens: Some(1),
        background_tokens: Some(0),
        ..Default::default()
    });
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("failed"));
    assert_eq!(outcome.outcome["error"]["detail"]["reason"], json!("model_error"));
    assert_eq!(
        backend.stream_count(),
        0,
        "压缩失败就不发请求（不是先发一次再报错）"
    );
    // 输入结算：unanswered + model_error + detail「Compaction failed: …」。
    let settled = submission(&path, 200);
    assert_eq!(settled["status"], json!("unanswered"));
    assert_eq!(settled["reason"], json!("model_error"));
    let detail = settled["detail"].as_str().unwrap_or("");
    assert!(
        detail.starts_with("Compaction failed: ") && detail.contains("provider blew up"),
        "detail={detail}"
    );
}

// ── 判据：没内容可压 / beforeCompact decline → 请求照常发 ────────────

#[tokio::test]
async fn d2_before_compact_decline_still_sends_request() {
    let path = temp_db("decline");
    seed(
        &path,
        vec![
            user_entry(5, &"x".repeat(700)),
            assistant_entry(6, &"y".repeat(700)),
            user_entry(7, "short"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![ChatStep::Text("answered anyway".into())],
        vec![],
    )
    .window(200, 100)
    .settings(CompactionSettings {
        reserve_tokens: Some(10),
        keep_recent_tokens: Some(1),
        background_tokens: Some(0),
        ..Default::default()
    })
    .decisions(vec![CompactionDecision::Decline]);
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 1, "decline 之后请求照常发");
    assert_eq!(backend.summary_count(), 0, "decline 不摘要");
    let hooks = backend.hook_ranges();
    assert_eq!(hooks.len(), 1, "beforeCompact 问了一次");
    assert_eq!(hooks[0].reason, "threshold");
    assert!(!hooks[0].messages.is_empty(), "钩子拿到被摘要的消息");
    let entries = read_entries(&path).await;
    assert!(
        !entries.iter().any(|entry| entry["kind"] == json!("pi.compaction")),
        "decline 不落 pi.compaction"
    );
}

#[tokio::test]
async fn d2_before_compact_summary_is_placed_without_model_summary() {
    let path = temp_db("hook-summary");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "next")],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![], vec![])
        .settings(small_keep_recent())
        .decisions(vec![CompactionDecision::Summary {
            summary: "hook supplied this".into(),
        }]);
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(
        &scheduler,
        CONVERSATION,
        LIVE,
        json!({ "provider": "fake", "modelId": "m" }),
        None,
    )
    .await
    .unwrap();
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert_eq!(backend.summary_count(), 0, "钩子给了摘要就不再请模型");
    let entries = read_entries(&path).await;
    let entry = entries
        .iter()
        .find(|entry| entry["kind"] == json!("pi.compaction"))
        .expect("落了 pi.compaction");
    let text = entry["model"][0]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("hook supplied this"), "{text}");
    drop(session);
}

// ── 判据：手动压缩忙时排队，下一回合边界放置 ────────────────────────

#[tokio::test]
async fn d2_manual_compaction_while_busy_queues_then_boundary_places() {
    let path = temp_db("manual-busy");
    seed(
        &path,
        vec![user_entry(5, "hello"), assistant_entry(6, "hi"), user_entry(7, "next")],
        7,
    )
    .await;
    // 把会话标成忙（有一个 run 在跑），手动压缩就只能排队。
    {
        let session = Session::open(&path).unwrap();
        session
            .commit(
                vec![StorageWrite::DocumentChange {
                    id: LIVE,
                    content: DocumentContent::Base {
                        version: 1,
                        value: json!({ "run": { "taskId": 999, "inputs": [200], "turns": 0 } }),
                    },
                }],
                CommitOptions::default(),
            )
            .await
            .unwrap();
    }
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![ChatStep::Text("the answer".into())],
        vec![SummaryStep::Ok { text: "queued summary".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(
        &scheduler,
        CONVERSATION,
        LIVE,
        json!({ "provider": "fake", "modelId": "m" }),
        None,
    )
    .await
    .unwrap();
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(
        record.state["outcome"]["status"],
        json!("completed"),
        "outcome={} end={:?}",
        record.state["outcome"],
        session.closed().await
    );
    let submission_id = record.state["outcome"]["result"]["submissionId"]
        .as_i64()
        .expect("会话自有的压缩给 submissionId");
    // 忙：摘要已备好但还没落 entry，submission 是 queued。
    let entries = read_entries(&path).await;
    assert!(
        !entries.iter().any(|entry| entry["kind"] == json!("pi.compaction")),
        "忙时不在摘要完成那一刻直接 append"
    );
    let queued = submission(&path, submission_id);
    assert_eq!(queued["status"], json!("queued"));

    // 下一回合跑完（边界）：摘要落地，submission done。
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input(400),
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"));
    let entries = read_entries(&path).await;
    let placed = entries
        .iter()
        .find(|entry| entry["kind"] == json!("pi.compaction"))
        .expect("边界上落了摘要");
    // keepRecentTokens=1：只保留最近一条（entry 7），摘要覆盖 5..6。
    assert_eq!(placed["head"], json!(7), "切点照 select 时选的");
    let done = submission(&path, submission_id);
    assert_eq!(done["status"], json!("done"));
    assert_eq!(done["entry"], placed["id"]);
    drop(session);
}

// ── 判据：configure() 的 RangeError 对应物（负数 / 非整数 → 400） ────

#[tokio::test]
async fn d2_configure_compaction_rejects_bad_tokens() {
    let path = temp_db("configure");
    seed(&path, vec![user_entry(5, "hello"), user_entry(7, "next")], 7).await;
    let session = Session::open(&path).unwrap();
    let negative = pi_durable::session::commands::configure_session(
        &session,
        CONVERSATION,
        json!({ "compaction": { "reserveTokens": -1 } }),
    )
    .await;
    assert!(
        matches!(
            negative,
            Err(pi_durable::session::commands::CommandError::BadRequest(_))
        ),
        "负数 token 数按 400 拒绝：{negative:?}"
    );
    let fractional = pi_durable::session::commands::configure_session(
        &session,
        CONVERSATION,
        json!({ "compaction": { "keepRecentTokens": 1.5 } }),
    )
    .await;
    assert!(
        matches!(
            fractional,
            Err(pi_durable::session::commands::CommandError::BadRequest(_))
        ),
        "非整数 token 数按 400 拒绝：{fractional:?}"
    );
    // 合法的落库，并且子会话 / fork 继承。
    let ok = pi_durable::session::commands::configure_session(
        &session,
        CONVERSATION,
        json!({ "compaction": { "backgroundTokens": 0, "reserveTokens": 4096 } }),
    )
    .await
    .unwrap();
    assert_eq!(ok.value["compaction"]["reserveTokens"], json!(4096));
    let fork = pi_durable::session::commands::fork(
        &session,
        pi_durable::session::commands::ForkRequest {
            conversation: CONVERSATION,
            at: None,
            name: None,
        },
    )
    .await
    .unwrap();
    let child = {
        let storage = read_storage(&path);
        let id = storage
            .find_document(
                &json!({
                    "kind": "pi.agent",
                    "scope": { "kind": "conversation", "conversationId": fork.id },
                }),
                pi_durable::DocumentPoint::Current,
            )
            .unwrap()
            .and_then(|record| record.get("id").and_then(Value::as_i64));
        id.and_then(|id| {
            storage
                .materialize(id, pi_durable::DocumentPoint::Current)
                .unwrap()
        })
    }
    .expect("子会话有 pi.agent");
    assert_eq!(
        child.value["compaction"],
        json!({ "backgroundTokens": 0, "reserveTokens": 4096 }),
        "fork 继承压缩设置"
    );
}

// ── 判据：改写上游 test/examples/24-compaction（长聊天后台压缩 / 忙时手动 / 溢出后压缩） ──

#[tokio::test]
async fn d2_example_24_long_chat_background_then_overflow() {
    let path = temp_db("example-24");
    // 一段已经长到「过后台阈值但没到阻塞阈值」的聊天：3000 窗口、reserve 1000 → 阻塞 2000，
    // background 800 → 后台 1200；~1700 token 的上下文正好落在两者之间。
    seed(
        &path,
        vec![
            user_entry(5, &"x".repeat(3000)),
            assistant_entry(6, &"y".repeat(3000)),
            user_entry(7, "Where should we stay?"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    // 3000 窗口、reserve 1000 → 阻塞阈值 2000；background 800 → 后台阈值 1200。
    let backend = FakeBackend::new(
        vec![
            // 1) 长聊天的两条回答（第二条之后起后台压缩）。
            ChatStep::Text(format!("answer one {}", "details ".repeat(200))),
            ChatStep::Text(format!("answer two {}", "details ".repeat(200))),
            // 2) 忙时手动压缩之后那一回合的回答（摘要要在这次 final 边界落下）。
            ChatStep::Text("public transport it is".into()),
            // 3) 上下文过长的拒绝 → 压缩 → 重试一次。
            ChatStep::Overflow("prompt is too long".into()),
            ChatStep::Text("answer after overflow compaction".into()),
        ],
        vec![
            SummaryStep::Ok { text: "## Goal\nPlan a week in Lisbon".into(), usage: None },
            SummaryStep::Ok { text: "Keep the hotel shortlist".into(), usage: None },
            SummaryStep::Ok { text: "## Goal\nPlan a week in Lisbon (overflow)".into(), usage: None },
        ],
    )
    .window(3_000, 1_000)
    .settings(CompactionSettings {
        reserve_tokens: Some(1_000),
        keep_recent_tokens: Some(1),
        background_tokens: Some(800),
        ..Default::default()
    });

    // 1. 长聊天：上下文过后台阈值就起一次后台压缩，聊天照常进行。
    let first = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();
    assert_eq!(
        first.outcome["status"],
        json!("completed"),
        "outcome={}",
        first.outcome
    );
    assert_eq!(backend.stream_count(), 1, "后台压缩不阻塞请求");
    // 后台压缩任务随后由调度器驱动到完成（它的摘要落在空闲会话上）。
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    for _ in 0..20 {
        scheduler.run_once().await.unwrap();
    }
    let entries = read_entries(&path).await;
    assert!(
        entries
            .iter()
            .any(|entry| entry["kind"] == json!("pi.compaction")
                && entry["data"]["reason"] == json!("threshold")),
        "长聊天里出了一条 threshold 压缩：{entries:?}"
    );
    // 压缩之后模型上下文从摘要起算（旧 entry 仍在库里）。
    let context = generation::active_messages(&entries);
    assert!(
        context
            .first()
            .and_then(|message| message.get("content"))
            .and_then(|content| content.as_array())
            .and_then(|blocks| blocks.first())
            .and_then(|block| block.get("text"))
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("Plan a week in Lisbon")),
        "上下文从摘要开始：{context:?}"
    );
    let stored_before = entries.len();
    assert!(stored_before >= 4, "旧 entry 都还在库里：{stored_before}");

    // 又问一句（上下文以 user 结尾才能发请求）。
    // 答案 entry id 由调用方预铸：从 `next_id()` 起留一段距离（运行期会 mint 任务 / 摘要 entry）。
    let base = next_id(&path);
    append_entry(&path, user_entry(base, "Any museums?")).await;
    let second = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input(base + 50),
    )
    .await
    .unwrap();
    assert_eq!(second.outcome["status"], json!("completed"), "{}", second.outcome);

    // 2. 忙时手动压缩（上游示例第二段）：摘要先备好、排队等边界，回答落下后立刻放置。
    {
        // 把会话标成忙（有一个 run 在跑）。
        let busy = Session::open(&path).unwrap();
        busy.commit(
            vec![StorageWrite::DocumentChange {
                id: LIVE,
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({ "run": { "taskId": 999, "inputs": [200], "turns": 0 } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    }
    let manual = compaction::compact(
        &scheduler,
        CONVERSATION,
        LIVE,
        json!({ "provider": "fake", "modelId": "m" }),
        Some("Keep the hotel shortlist".into()),
    )
    .await
    .unwrap();
    let record = pump(&scheduler, &clock, manual).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    let placement = record.state["outcome"]["result"]["submissionId"]
        .as_i64()
        .expect("会话自有的压缩给 submissionId");
    assert_eq!(
        submission(&path, placement)["status"],
        json!("queued"),
        "忙的时候摘要排队，不在摘要完成那一刻 append"
    );
    let base = next_id(&path);
    append_entry(&path, user_entry(base, "How do we get around?")).await;
    let answered = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input(base + 50),
    )
    .await
    .unwrap();
    assert_eq!(answered.outcome["status"], json!("completed"), "{}", answered.outcome);
    let placed = submission(&path, placement);
    assert_eq!(placed["status"], json!("done"), "下一回合的边界把它放下来了：{placed}");
    assert!(placed["entry"].as_i64().is_some(), "放置后 submission 指向那条摘要 entry");

    // 3. 关掉后台压缩，让 provider 报一次上下文过长：生成压缩后重试一次。
    let mut settings = backend.settings.lock().unwrap().clone();
    settings.background_tokens = Some(0);
    *backend.settings.lock().unwrap() = settings;
    // 答案 entry id 由调用方预铸：从 `next_id()` 起留一段距离，避开运行期 mint 出来的 id。
    let next = next_id(&path);
    append_entry(&path, user_entry(next, "Summarize the plan for my partner")).await;
    let overflow = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input(next + 50),
    )
    .await
    .unwrap();
    assert_eq!(
        overflow.outcome["status"],
        json!("completed"),
        "溢出 → 压缩 → 重试一次后答上：{}",
        overflow.outcome
    );
    assert!(
        backend.summary_count() >= 3,
        "长聊天 / 手动 / 溢出各要过一次摘要：{}",
        backend.summary_count()
    );
    let entries = read_entries(&path).await;
    for reason in ["threshold", "manual", "overflow"] {
        assert!(
            entries
                .iter()
                .any(|entry| entry["kind"] == json!("pi.compaction")
                    && entry["data"]["reason"] == json!(reason)),
            "缺一次 {reason} 压缩：{entries:?}"
        );
    }
    // 按 entry id 界的读取在压缩前后不变：旧 entry 一条没删。
    assert!(entries.len() > stored_before, "压缩不删 entry，只追加");
    drop(session);
}

// ── #160 G：kill -9 全矩阵格 —— summarize 相位 × 引擎 kill -9 ──────────

/// 六条断言的窗口：`summarize` 相位崩溃（丢内存态）→ 重开 → 恰好一次摘要、恰好一条
/// `pi.compaction` entry、submission 不丢、live 无半状态、快照对账。
#[tokio::test]
async fn g160_kill9_at_summarize_places_exactly_one_summary_and_keeps_the_submission() {
    let path = temp_db("g160-summarize");
    seed(
        &path,
        vec![
            user_entry(5, "u5"),
            assistant_entry(6, "a6"),
            user_entry(7, "u7"),
            assistant_entry(8, "a8"),
        ],
        7,
    )
    .await;
    // 崩溃前：压缩任务已进 `summarize` 相位（checkpoint 已提交），然后丢掉全部内存态。
    let id = seed_summarizing_task(&path, 5, 7).await;

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![],
        vec![SummaryStep::Ok { text: "g160 summary".into(), usage: None }],
    )
    .settings(small_keep_recent());
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(record.state["outcome"]["status"], json!("completed"));

    // ① 续跑：恢复后恰好一次摘要请求（崩溃前那次未提交，不重复计费）。
    assert_eq!(backend.summary_count(), 1, "①/④ 摘要恰好请求一次");
    // ④ 副作用恰好一条 `pi.compaction` entry，head 是 5。
    let entries = read_entries(&path).await;
    let compactions: Vec<&Value> = entries
        .iter()
        .filter(|e| e["kind"] == json!("pi.compaction"))
        .collect();
    assert_eq!(compactions.len(), 1, "④ 恰好一条压缩 entry");
    assert_eq!(compactions[0]["head"], json!(5));
    // ③ submission 不丢不重：仍是 placed（压缩不结算用户输入）。
    assert_eq!(submission(&path, 200)["status"], json!("placed"));
    // ⑤ live 无半状态：compactions 槽已清，任务终态。
    assert!(live_state(&path).await.compactions.is_none(), "⑤ compactions 槽已清");
    // ⑥ 快照对账：两条独立只读连接 + At(最后 revision) 三方一致。
    let a = read_storage(&path);
    let b = read_storage(&path);
    let current = a
        .materialize(LIVE, pi_durable::DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value);
    let again = b
        .materialize(LIVE, pi_durable::DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value);
    assert_eq!(current, again, "⑥ 两条只读连接读同一份 pi.live");
    // ② 已终态不重跑：再驱动一轮，计数与 entry 不动。
    drop(session);
    let (session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let _ = scheduler.run_once().await;
    assert_eq!(backend.summary_count(), 1, "② 终态后不再请求摘要");
    let entries_after = read_entries(&path).await;
    assert_eq!(entries_after.len(), entries.len(), "② entry 不再涨");
    drop(session);
}

// ── 判据：`pi.live.contextUsage` 的占用与阈值（Desk-A7 / #86 的用量条） ──────
//
// 三件事：① 占用是**活动上下文**的规模，与阈值判定同一个 `estimate_context`；
// ② 三档阈值 = 生效策略（window / reserve / background），客户端不用自己算；
// ③ 窗口未知（`model_window` 给 0）时整项不写 —— 没有分母就不编百分比。

/// 读 `pi.live` 的原始值（`LiveState` 不认 `context` 这个加法键，判据要看原样）。
async fn live_value(path: &PathBuf) -> Value {
    let session = Session::open(path).unwrap();
    session.snapshot(LIVE).await.unwrap().unwrap().value
}

/// 一条带 usage 的 assistant（`totalTokens` 就是引擎认的 `context_tokens`）。
fn assistant_with_usage(id: i64, text: &str, total_tokens: i64) -> Value {
    json!({ "id": id, "conversationId": CONVERSATION, "kind": "pi.assistant",
        "model": [{
            "role": "assistant",
            "content": [{ "type": "text", "text": text }],
            "timestamp": 0,
            "usage": { "totalTokens": total_tokens, "input": total_tokens, "output": 0,
                       "cacheRead": 0, "cacheWrite": 0, "cost": { "total": 0 } },
        }] })
}

#[tokio::test]
async fn d2_live_context_projects_active_usage_and_effective_thresholds() {
    let path = temp_db("live-context");
    seed(
        &path,
        vec![
            user_entry(5, "hello there"),
            assistant_with_usage(6, "hi", 1_000),
            user_entry(7, "ok"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    // 默认策略：reserve 16384 / keepRecent 20000 / background 32768。
    let backend = FakeBackend::new(vec![ChatStep::Text("answered".into())], vec![])
        .window(200_000, 10_000);
    generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();

    let live = live_value(&path).await;
    let context = live
        .get("contextUsage")
        .unwrap_or_else(|| panic!("live.contextUsage 应当写上：{live}"));
    // ① 与阈值判定同一个口径：`estimate_context` 在**发请求前**那份活动上下文上的值。
    //
    // 1000（assistant 的 `context_tokens`）+ 尾随「ok」的估算 1；答完之后引擎又落了一条
    // assistant entry，所以「现在的 entry 再估一遍」只会更大 —— 投影不是事后重算的。
    let used = context["usedTokens"].as_i64().unwrap();
    assert_eq!(used, 1_001, "占用 = 发请求前那份活动上下文的估算：{context}");
    let entries = read_entries(&path).await;
    let view = pi_durable::harness::compaction::context_view(&entries);
    let after_answer = pi_durable::harness::compaction::estimate_context(&view, &[]);
    assert!(
        used <= after_answer,
        "投影是发请求前的数（{used}），不该比答完之后重算的 {after_answer} 还大"
    );
    assert!(used >= 1_000, "至少含那条 assistant 的 usage：{context}");
    // ② 三档阈值全是生效策略算出来的。
    assert_eq!(context["windowTokens"], json!(200_000));
    assert_eq!(context["reserveTokens"], json!(16_384));
    assert_eq!(context["keepRecentTokens"], json!(20_000));
    assert_eq!(context["thresholdTokens"], json!(200_000 - 16_384));
    assert_eq!(context["backgroundTokens"], json!(32_768));
    assert_eq!(
        context["backgroundThresholdTokens"],
        json!(200_000 - 16_384 - 32_768)
    );
    assert_eq!(
        context["remainingTokens"],
        json!(200_000 - 16_384 - used),
        "remaining = 阈值 - 占用（同一次观测里的两个数）"
    );
    assert_eq!(context["enabled"], json!(true));
    assert_eq!(context["model"], json!("fake/m"));
    assert!(context["at"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn d2_live_context_refreshes_after_compaction_lands() {
    let path = temp_db("live-context-compact");
    let long = "x".repeat(4_000);
    seed(
        &path,
        vec![
            user_entry(5, &long),
            assistant_with_usage(6, &long, 40_000),
            user_entry(7, "next"),
        ],
        7,
    )
    .await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(
        vec![ChatStep::Text("first".into())],
        vec![SummaryStep::Ok { text: "the summary".into(), usage: None }],
    )
    .window(200_000, 10_000)
    .settings(small_keep_recent());
    let outcome = generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"));
    let before = live_value(&path)
        .await
        .get("contextUsage")
        .and_then(|context| context["usedTokens"].as_i64())
        .expect("起轮时写过 context");

    // 手动压缩（会话自有任务），压完之后同一次提交里刷新 context。
    let (_session, scheduler) = scheduler_for(&path, clock.clone(), backend.clone()).await;
    let id = compaction::compact(
        &scheduler,
        CONVERSATION,
        LIVE,
        json!({ "provider": "fake", "modelId": "m" }),
        None,
    )
    .await
    .unwrap();
    let record = pump(&scheduler, &clock, id).await;
    assert_eq!(
        record.state["outcome"]["status"],
        json!("completed"),
        "压缩任务的结局：{}",
        record.state
    );

    let after = live_value(&path)
        .await
        .get("contextUsage")
        .and_then(|context| context["usedTokens"].as_i64())
        .expect("压完仍然有 context");
    assert!(
        after < before,
        "摘要落地后占用必须回落（before={before} after={after}）"
    );
    // 阈值不动：窗口与 reserve 还是同一份策略。
    let live = live_value(&path).await;
    assert_eq!(live["contextUsage"]["thresholdTokens"], json!(200_000 - 16_384));
    drop(_session);
}

#[tokio::test]
async fn d2_live_context_absent_when_window_unknown() {
    let path = temp_db("live-context-no-window");
    seed(&path, vec![user_entry(5, "hello")], 5).await;
    let clock = Arc::new(ManualClock::new(1_000));
    // 编目没写窗口：没有分母，不写这一项（也不拿 0 冒充窗口）。
    let backend = FakeBackend::new(vec![ChatStep::Text("answered".into())], vec![]).window(0, 0);
    generation::run_generation(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend as Arc<dyn GenerationBackend>,
        input(300),
    )
    .await
    .unwrap();
    let live = live_value(&path).await;
    assert!(live.get("contextUsage").is_none(), "窗口未知时不写 contextUsage：{live}");
}
