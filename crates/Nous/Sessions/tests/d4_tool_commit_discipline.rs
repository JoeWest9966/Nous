//! D4 #153：`pi.live` 提交纪律 —— 每状态转换一次提交。
//!
//! 判据（票面）：
//! - 跑一个 60 秒工具（假钟 + 假 provider，不真等）：客户端在 1 秒内看到 `running`，
//!   输出按节流节奏增长，不等工具结束；
//! - `checkpoint_when` 一致性：任意前缀 apply 后 == 同时刻快照（durable 层判据在
//!   `harness_live.rs`），本文件补「工具之间必为 base」的**线上**断言；
//! - 节流只管进度不管状态：状态转换的提交不被时间闸住。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::tool::AgentTool;
use pi_ai::types::{Context, Tool};
use pi_ai::{AgentError, AgentToolResult, AssistantMessage, StopReason};
use pi_durable::actor::Actor;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{Storage, StorageWrite};
use nous_sessions::turn::{HarnessTurnDriver, TurnDriver, TurnRequest, TurnRuntime};
use serde_json::{json, Value};

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-d4-{tag}-{}.sqlite",
        std::process::id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

static SUBMISSION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn submit(session: &Session, text: &str) -> pi_durable::Id {
    let seq = SUBMISSION_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    pi_durable::session::commands::submit_message(
        session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!(text),
            request_id: Some(format!("d4-req-{seq}")),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap()
    .submission_id
}

/// 一条带**两个**工具调用的 assistant 步（同一轮里顺序跑两个工具）。
fn two_calls_step() -> pi_ai::providers::faux::FauxStep {
    pi_ai::providers::faux::FauxStep::message(AssistantMessage {
        role: Default::default(),
        content: vec![
            pi_ai::Content::tool_call("call_a", "quick_a", json!({})),
            pi_ai::Content::tool_call("call_b", "quick_b", json!({})),
        ],
        api: pi_ai::Api::Faux,
        provider: "faux".to_string(),
        model: "faux-model".to_string(),
        response_model: None,
        response_id: None,
        usage: pi_ai::Usage::zero(),
        stop_reason: StopReason::ToolUse,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 0,
    })
}

/// 一个跑 `ticks × 100ms`（手动时钟）的假工具：每拍发一段输出。
struct SlowTool {
    clock: Arc<ManualClock>,
    ticks: u64,
    /// 每拍的小增量（字节数）。
    per_tick: usize,
    /// 第几拍发一大段（字节数）；`None` = 不发。
    big_at: Option<u64>,
    big_bytes: usize,
}

#[async_trait::async_trait]
impl AgentTool for SlowTool {
    fn schema(&self) -> &Tool {
        static SCHEMA: std::sync::OnceLock<Tool> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| Tool {
            name: "slowbash".to_string(),
            description: "a tool that runs for a while".to_string(),
            parameters: json!({}).into(),
            constrained_sampling: None,
        })
    }

    fn label(&self) -> &str {
        "slowbash"
    }

    async fn execute(
        &self,
        _call_id: &str,
        _params: serde_json::Value,
        _signal: tokio_util::sync::CancellationToken,
        on_update: Arc<dyn Fn(pi_ai::tool::ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let mut output = String::new();
        for tick in 0..self.ticks {
            // bash 的形状：每次给**全量**（累计）输出，不是增量。
            if self.big_at == Some(tick) {
                output.push_str(&"y".repeat(self.big_bytes));
            } else {
                output.push_str(&"x".repeat(self.per_tick));
            }
            on_update(AgentToolResult::text(output.clone()));
            // 假钟：这一拍就是 100 ms。不真等 60 秒 —— 但每拍让出一次运行时，
            // 好让进度提交任务与观察口真的插进来（真工具跑命令本来就在 await I/O）。
            self.clock.advance(100);
            tokio::time::sleep(std::time::Duration::from_micros(50)).await;
        }
        Ok(AgentToolResult::text("done"))
    }
}

/// 一个快速工具（几拍就完），用于「两个工具之间必为 base」。
struct QuickTool {
    clock: Arc<ManualClock>,
    ticks: u64,
    name: &'static str,
}

#[async_trait::async_trait]
impl AgentTool for QuickTool {
    fn schema(&self) -> &Tool {
        static SCHEMA: std::sync::OnceLock<Tool> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| Tool {
            name: self.name.to_string(),
            description: "a quick tool".to_string(),
            parameters: json!({}).into(),
            constrained_sampling: None,
        })
    }

    fn label(&self) -> &str {
        self.name
    }

    async fn execute(
        &self,
        _call_id: &str,
        _params: serde_json::Value,
        _signal: tokio_util::sync::CancellationToken,
        on_update: Arc<dyn Fn(pi_ai::tool::ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        for _ in 0..self.ticks {
            on_update(AgentToolResult::text("working..."));
            self.clock.advance(100);
        }
        Ok(AgentToolResult::text("ok"))
    }
}

/// 收集 SSE 帧（真观察者：CommitObserver → project，与生产同一路）。
struct Frames(tokio::sync::mpsc::UnboundedSender<nous_wire::RemoteEvent>);

impl pi_durable::session::CommitObserver for Frames {
    fn advance(
        &self,
        publication: &pi_durable::session::CommitPublication,
        _context: &pi_durable::session::publish::Context,
    ) {
        for event in nous_sessions::project::events(publication).unwrap_or_default() {
            let _ = self.0.send(event);
        }
    }

    fn end(&self, _end: &pi_durable::session::publish::WatchEnd) {}
}

/// 每次 `pi.live` 提交记一份 tools 状态列表（「工具之间必为 base」的线上断言原料）。
struct Recording {
    inner: Frames,
    /// `tools` 各槽的 `callId:status`（tools 不在时是空 vec）。
    snapshots: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
}

impl pi_durable::session::CommitObserver for Recording {
    fn advance(
        &self,
        publication: &pi_durable::session::CommitPublication,
        context: &pi_durable::session::publish::Context,
    ) {
        for change in &publication.changes {
            if let pi_durable::session::CommitChange::Document(
                pi_durable::session::DocumentCommitChange::Change { value, .. },
            ) = change
            {
                let statuses: Vec<String> = value
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(|tools| {
                        tools
                            .iter()
                            .map(|slot| {
                                format!(
                                    "{}:{}",
                                    slot.get("callId")
                                        .and_then(Value::as_str)
                                        .unwrap_or("?"),
                                    slot.get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("?")
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.snapshots.lock().unwrap().push(statuses);
            }
        }
        self.inner.advance(publication, context);
    }

    fn end(&self, end: &pi_durable::session::publish::WatchEnd) {
        self.inner.end(end);
    }
}

/// 每一拍读一次 `pi.live`：running 的首次时刻、每次输出增长（时刻 + 当时长度）。
struct LiveWatcher {
    live: pi_durable::Id,
    session: Arc<Session>,
    clock: Arc<ManualClock>,
    running_at: Arc<std::sync::Mutex<Option<u64>>>,
    /// (时刻, tools[0].output 长度) 每次增长记一条。
    growths: Arc<std::sync::Mutex<Vec<(u64, usize)>>>,
}

impl Clone for LiveWatcher {
    fn clone(&self) -> Self {
        Self {
            live: self.live,
            session: self.session.clone(),
            clock: self.clock.clone(),
            running_at: self.running_at.clone(),
            growths: self.growths.clone(),
        }
    }
}

impl LiveWatcher {
    fn new(live: pi_durable::Id, session: Arc<Session>, clock: Arc<ManualClock>) -> Self {
        Self {
            live,
            session,
            clock,
            running_at: Arc::new(std::sync::Mutex::new(None)),
            growths: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    async fn poll(&self) {
        let Some(doc) = self.session.snapshot(self.live).await.ok().flatten() else {
            return;
        };
        let now = self.clock.now_ms();
        let running = doc
            .value
            .get("tools")
            .and_then(Value::as_array)
            .and_then(|tools| tools.first())
            .and_then(|slot| slot.get("status"))
            .and_then(Value::as_str)
            == Some("running");
        if running && self.running_at.lock().unwrap().is_none() {
            *self.running_at.lock().unwrap() = Some(now);
        }
        let len = doc
            .value
            .get("tools")
            .and_then(Value::as_array)
            .and_then(|tools| tools.first())
            .and_then(|slot| slot.get("output"))
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0);
        let mut growths = self.growths.lock().unwrap();
        if len > growths.last().map(|(_, old)| *old).unwrap_or(0) {
            growths.push((now, len));
        }
    }
}

/// 票面判据 1：60 秒工具 —— 客户端在 1 秒内看到 `running`，输出按节流节奏增长，
/// **不等工具结束**；配速（100 KiB/s）真的在闸。
#[tokio::test]
async fn d4_a_60s_tool_shows_running_within_1s_and_grows_output_while_it_runs() {
    let path = temp_db("d4-slow-tool");
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submission = submit(&session, "run a slow command").await;

    let clock = Arc::new(ManualClock::new(1_000_000));
    let registry = pi_durable::session::ObserverRegistry::new();
    let session = Arc::new(Session::with_observers(
        Storage::open(&path).unwrap(),
        registry.clone(),
    ));
    let (frames_tx, mut frames_rx) =
        tokio::sync::mpsc::unbounded_channel::<nous_wire::RemoteEvent>();
    registry.attach(Arc::new(Frames(frames_tx)));

    let slow: Arc<dyn AgentTool> = Arc::new(SlowTool {
        clock: clock.clone(),
        ticks: 600, // 60 秒（手动）
        per_tick: 64,
        big_at: Some(100), // 第 10 秒：200 KiB 一口气
        big_bytes: 200 * 1024,
    });
    let mut tools = BTreeMap::new();
    tools.insert("slowbash".to_string(), slow);
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_tool_call("slowbash", json!({ "command": "sleep 60" }))
            .with_text("all done"),
    );
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::from(tools)),
        clock: clock.clone(),
      generation_hooks: None,
    };
    let driver = HarnessTurnDriver::new(session.clone(), runtime);

    let live: pi_durable::Id = 100;
    let watcher = LiveWatcher::new(live, session.clone(), clock.clone());
    let _watcher_task = {
        let watcher = watcher.clone();
        tokio::spawn(async move {
            while watcher.clock.now_ms() < 1_000_000 + 60_000 {
                watcher.poll().await;
                tokio::time::sleep(std::time::Duration::from_micros(200)).await;
            }
            watcher.poll().await;
        })
    };

    let outcome = driver
        .run(TurnRequest {
            conversation: 1,
            submission,
            entry_id: 200,
            live,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("60 秒工具这一轮跑完");
    assert_eq!(outcome.tool_calls.len(), 1);

    let running_at = watcher.running_at.lock().unwrap().expect("必须先看到 running");
    assert!(
        running_at <= 1_000_000 + 1_000,
        "running 必须在 1 秒内可见（实际 {running_at}）—— 状态转换不被节流闸住"
    );

    let growths = watcher.growths.lock().unwrap().clone();
    assert!(growths.len() > 10, "输出按节流节奏增长，实际 {growths:?}");
    // 输出增长发生在工具结束**之前**（不等工具结束）。
    let tool_end = 1_000_000 + 60_000;
    assert!(
        growths.iter().any(|(at, _)| *at < tool_end),
        "运行中就有输出增量落地：{growths:?}"
    );
    // 配速：200 KiB 那一次提交之后，下一次增长至少隔 1.5 s（配速算出的是 2 s）。
    let index = growths
        .iter()
        .position(|(_, len)| *len >= 200 * 1024)
        .expect("200 KiB 整段要落在一次提交里");
    let gap = growths
        .get(index + 1)
        .map(|(at, _)| at - growths[index].0)
        .unwrap_or_default();
    assert!(
        gap >= 1_500,
        "200 KiB 之后必须按 100 KiB/s 配速（实际隔了 {gap} ms）：{growths:?}"
    );

    // 终态：轮结束那次提交删了 tools，不留 running。
    let doc = session
        .snapshot(live)
        .await
        .unwrap()
        .expect("live 文档在");
    assert!(
        doc.value.get("tools").is_none(),
        "轮结束必须删 tools：{:?}",
        doc.value
    );

    // SSE 上：start 帧至少一条，update 帧按节流节奏来。
    let mut starts = 0usize;
    let mut updates = 0usize;
    while let Ok(event) = frames_rx.try_recv() {
        match event.type_tag() {
            Some("tool_execution_start") => starts += 1,
            Some("tool_execution_update") => updates += 1,
            _ => {}
        }
    }
    assert_eq!(starts, 1, "工具卡片开出来");
    assert!(updates > 10, "节流节奏的 update 帧：{updates}");
}

/// 票面判据 2（线上形态）：两个顺序工具之间，`pi.live` 必须是完整 base —— 工具 A done
/// 之后、工具 B running 的那次提交里，除了 B 没有 running 槽。每个状态转换各一次提交。
#[tokio::test]
async fn d4_between_two_tools_the_live_document_is_a_complete_base() {
    let path = temp_db("d4-two-tools");
    let registry = pi_durable::session::ObserverRegistry::new();
    let session = Arc::new(Session::with_observers(
        Storage::open(&path).unwrap(),
        registry.clone(),
    ));
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submission = submit(&session, "two quick tools").await;

    let clock = Arc::new(ManualClock::new(2_000_000));
    let first: Arc<dyn AgentTool> = Arc::new(QuickTool {
        clock: clock.clone(),
        ticks: 3,
        name: "quick_a",
    });
    let second: Arc<dyn AgentTool> = Arc::new(QuickTool {
        clock: clock.clone(),
        ticks: 3,
        name: "quick_b",
    });
    let mut tools = BTreeMap::new();
    tools.insert("quick_a".to_string(), first);
    tools.insert("quick_b".to_string(), second);
    let script = FauxScript::new();
    script.set_responses(vec![two_calls_step(), pi_ai::providers::faux::FauxStep::text("both done")]);
    let provider = FauxProvider::new(script);
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::from(tools)),
        clock: clock.clone(),
      generation_hooks: None,
    };
    let driver = HarnessTurnDriver::new(session.clone(), runtime);

    // 每次 pi.live 提交记一份 tools 状态列表。
    let snapshots = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let (frames_tx, _frames_rx) =
        tokio::sync::mpsc::unbounded_channel::<nous_wire::RemoteEvent>();
    registry.attach(Arc::new(Recording {
        inner: Frames(frames_tx),
        snapshots: snapshots.clone(),
    }));

    let outcome = driver
        .run(TurnRequest {
            conversation: 1,
            submission,
            entry_id: 300,
            live: 100,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("两个工具这一轮跑完");
    assert_eq!(outcome.tool_calls.len(), 2);

    let snapshots = snapshots.lock().unwrap().clone();
    // 每个状态转换各一次提交：admit + startA + finishA + startB + finishB + end = 6。
    assert!(
        snapshots.len() >= 6,
        "每状态转换一次提交，实际 {snapshots:?}"
    );
    // 入场那次提交里两个槽都是 pending（一次提交摆上全部槽）。
    assert!(
        snapshots[0].iter().all(|slot| slot.ends_with(":pending")),
        "入场一次提交：{:?}",
        snapshots[0]
    );
    let b_running = snapshots
        .iter()
        .position(|statuses| statuses.iter().any(|slot| slot == "call_b:running"))
        .expect("B 进 running 的那次提交存在");
    // 工具之间必为 base：那一刻 A 已 done，且除 B 外没有 running 槽。
    assert!(
        snapshots[b_running]
            .iter()
            .any(|slot| slot == "call_a:done"),
        "A 必须已 done：{:?}",
        snapshots[b_running]
    );
    assert_eq!(
        snapshots[b_running]
            .iter()
            .filter(|slot| slot.ends_with(":running"))
            .count(),
        1,
        "除 B 外不许有 running 槽：{:?}",
        snapshots[b_running]
    );
    // 轮结束：tools 删掉（最后一次提交里没有 tools）。
    assert!(
        snapshots.last().unwrap().is_empty(),
        "轮结束删 tools：{:?}",
        snapshots.last().unwrap()
    );
}

/// `#159` 第 3 条：`ToolSlot.entry` 与那条 `pi.tool-result` 必须**同一次提交**，
/// 且任何时候都不许出现「槽说 done、entry 缺席」。
#[derive(Default)]
struct SlotEntryAudit {
    /// `pi.tool-result` entry id → 它在哪次提交里落库。
    entry_seq: std::sync::Mutex<HashMap<i64, i64>>,
    /// 每次提交里看到的 done 槽：`(seq, callId, entry)`。
    done_slots: std::sync::Mutex<Vec<(i64, String, Option<i64>)>>,
}

impl pi_durable::session::CommitObserver for SlotEntryAudit {
    fn advance(
        &self,
        publication: &pi_durable::session::CommitPublication,
        _context: &pi_durable::session::publish::Context,
    ) {
        let mut results = Vec::new();
        for change in &publication.changes {
            if let pi_durable::session::CommitChange::Entry(record) = change {
                if record.kind == "pi.tool-result" {
                    results.push(record.id);
                }
            }
        }
        if !results.is_empty() {
            let mut entry_seq = self.entry_seq.lock().unwrap();
            for id in results {
                entry_seq.insert(id, publication.seq);
            }
        }
        let mut done = self.done_slots.lock().unwrap();
        for change in &publication.changes {
            if let pi_durable::session::CommitChange::Document(
                pi_durable::session::DocumentCommitChange::Change { value, .. },
            ) = change
            {
                for slot in value
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if slot.get("status").and_then(Value::as_str) == Some("done") {
                        done.push((
                            publication.seq,
                            slot.get("callId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            slot.get("entry").and_then(Value::as_i64),
                        ));
                    }
                }
            }
        }
    }

    fn end(&self, _end: &pi_durable::session::publish::WatchEnd) {}
}

#[tokio::test]
async fn s159_the_tool_slot_entry_is_committed_with_its_pi_tool_result() {
    let path = temp_db("s159-tool-slot-entry");
    let registry = pi_durable::session::ObserverRegistry::new();
    let session = Arc::new(Session::with_observers(
        Storage::open(&path).unwrap(),
        registry.clone(),
    ));
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submission = submit(&session, "use one tool").await;

    let clock = Arc::new(ManualClock::new(3_000_000));
    let tool: Arc<dyn AgentTool> = Arc::new(QuickTool {
        clock: clock.clone(),
        ticks: 1,
        name: "quick_audit",
    });
    let mut tools = BTreeMap::new();
    tools.insert("quick_audit".to_string(), tool);
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_tool_call("quick_audit", json!({}))
            .with_text("done"),
    );
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::from(tools)),
        clock: clock.clone(),
        generation_hooks: None,
    };
    let driver = HarnessTurnDriver::new(session.clone(), runtime);
    let audit = Arc::new(SlotEntryAudit::default());
    registry.attach(audit.clone());

    let outcome = driver
        .run(TurnRequest {
            conversation: 1,
            submission,
            entry_id: 200,
            live: 100,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("一轮跑完");
    assert_eq!(outcome.tool_calls.len(), 1);

    let done = audit.done_slots.lock().unwrap().clone();
    assert!(!done.is_empty(), "至少有一次提交看见 done 槽");
    assert!(
        done.iter().all(|(_, _, entry)| entry.is_some()),
        "槽说 done 就必须带 entry：{done:?}"
    );
    let (seq, call_id, entry) = done.last().cloned().unwrap();
    let entry = entry.unwrap();
    assert!(!call_id.is_empty(), "槽上要有这次调用的 callId");
    assert_eq!(
        audit.entry_seq.lock().unwrap().get(&entry).copied(),
        Some(seq),
        "ToolSlot.entry 与 pi.tool-result 必须同一次提交"
    );
}
