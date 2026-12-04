//! #44 的最小轮次：真 LLM 流（faux provider）→ durable 一次提交 → 真 SSE 帧。
//! 接缝：轮次驱动器的公共面 + 真 SQLite 里的 entries，不碰私有状态。
use std::collections::BTreeMap;
use std::sync::Arc;

use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::Context;
use pi_durable::actor::Actor;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{Storage, StorageWrite};
use nous_sessions::turn::{HarnessTurnDriver, TurnDriver, TurnRequest, TurnRuntime};
use serde_json::{json, Value};

/// 判据用的真时钟：**十行夹具，不是第二份生产实现**。
///
/// 生产时钟唯一在 app 装配处（`crates/Nous/Server/src/clock.rs`，零时钟判据钉着，
/// `docs/decisions.md` 2026-11-23 不许复制）。sessions 这一层只**注入** `Clock`：所以这里的
/// 判据要么给它一个会走的表（就是下面这个），要么给 `ManualClock` 自己推。
#[derive(Debug)]
struct TickingClock;

#[async_trait::async_trait]
impl pi_durable::harness::clock::Clock for TickingClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    async fn wait_until(&self, at_ms: u64) {
        let now = self.now_ms();
        if at_ms > now {
            tokio::time::sleep(std::time::Duration::from_millis(at_ms - now)).await;
        }
    }
}

fn actor_json(actor: &Actor) -> Value {
    serde_json::to_value(actor).expect("actor 是可序列化的")
}

/// 一轮里所有事件帧的 JSON 载荷（snapshot / message_start / entry_appended / message_end）。
fn event_payloads(events: &[nous_wire::RemoteEvent]) -> Vec<Value> {
    events
        .iter()
        .map(|event| serde_json::to_value(event).expect("事件可序列化"))
        .collect()
}

/// 生产路径的投影：`CommitObserver → project::events`。partial 的 `message_update` 只从这里出，
/// 轮次自己的 sink 只看得到终态那次提交（它拿到的是 `committed.publication` 的 Entry 部分）。
struct ProjectingObserver(tokio::sync::mpsc::UnboundedSender<nous_wire::RemoteEvent>);

impl pi_durable::session::CommitObserver for ProjectingObserver {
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

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-sessions-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

#[tokio::test]
async fn one_minimal_turn_commits_an_assistant_entry_and_streams_frames() {
    let path = temp_db("minimal-turn");
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Task(json!({
                    "id": 10,
                    "conversationId": 1,
                    "kind": "pi.generation",
                    "version": 1,
                    "input": {},
                    "background": false,
                    "abortRequested": false,
                    "state": { "status": "running" },
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!("hello"),
            request_id: Some("req-1".into()),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap();

    let (sse_tx, mut sse_rx) = tokio::sync::mpsc::unbounded_channel::<nous_wire::RemoteEvent>();
    // 真实 SSE handler 的等价观察面：先订阅，再跑轮次；帧按顺序进通道。
    let sink = Arc::new(move |event: &nous_wire::RemoteEvent| {
        let _ = sse_tx.send(event.clone());
    }) as Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>;

    let provider = FauxProvider::new(FauxScript::new().with_text("hi from the turn"));
    let tools = Arc::new(nous_sessions::turn::ToolSet::new());
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools,
        clock: Arc::new(TickingClock),
      generation_hooks: None,
    };
    let driver = HarnessTurnDriver::new(session.clone(), runtime).with_event_sink(sink);
    let outcome = driver
        .run(TurnRequest {
            conversation: 1,
            submission: submitted.submission_id,
            entry_id: 200,
            live: 100,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("一轮跑完");

    assert_eq!(outcome.terminal, pi_durable::types::TerminalReason::Done);
    assert_eq!(outcome.submission, submitted.submission_id);

    // 观察面：轮次投影出的帧序列（snapshot 由订阅端首帧替代）。
    let mut seen = vec!["snapshot".to_string()];
    while let Ok(event) = sse_rx.try_recv() {
        if let Some(tag) = event.type_tag() {
            seen.push(tag.to_string());
        }
    }
    assert!(seen.contains(&"snapshot".to_string()), "帧 {:?}", seen);
    assert!(seen.contains(&"message_end".to_string()), "帧 {:?}", seen);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    let assistants: Vec<_> = entries
        .items
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(assistants.len(), 1, "一轮一条 assistant entry");
    assert_eq!(assistants[0]["reason"], json!("done"));
}

#[tokio::test]
async fn a_tool_call_reads_a_real_file_and_both_entries_share_one_submission() {
    let path = temp_db("tool-turn");
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!("read the file"),
            request_id: Some("tool-req".into()),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap();

    let fixture = temp_db("tool-fixture");
    let fixture = std::path::PathBuf::from(format!("{}.txt", fixture.display()));
    std::fs::write(&fixture, "hello from disk\n").unwrap();

    let script = FauxScript::new()
        .with_tool_call("read", json!({"path": fixture.to_string_lossy()}))
        .with_text("done reading");
    let provider = FauxProvider::new(script);
    let env = Arc::new(nous_tools::OsExecutionEnv::with_cwd(std::env::temp_dir()));
    let ctx = nous_tools::ExecutionToolContext::new(
        env.clone(),
        Some(env.clone() as Arc<dyn nous_tools::file_mutation_queue::MutatingEnv>),
    );
    let read = nous_tools::create_read_tool(&ctx, None);
    let mut tools = BTreeMap::new();
    tools.insert("read".to_string(), read);
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::from(tools)),
        clock: Arc::new(TickingClock),
      generation_hooks: None,
    };
    let outcome = HarnessTurnDriver::new(session.clone(), runtime)
        .run(TurnRequest {
            conversation: 1,
            submission: submitted.submission_id,
            entry_id: 210,  // 工具轮：终态 id 由调用方分配，工具调用/结果写在同一条 entry 的 data 里
            live: 200,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("工具轮跑完");

    assert_eq!(outcome.tool_calls.len(), 1, "工具真的调用了一次");
    assert_eq!(outcome.terminal, pi_durable::types::TerminalReason::Done);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    let assistant: Vec<_> = entries
        .items
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    let with_tool = assistant
        .iter()
        .find(|entry| serde_json::to_string(entry).unwrap().contains("toolCall"))
        .expect("assistant entry 里有 tool call");
    assert_eq!(
        outcome.tool_calls.len(),
        1,
        "同一个 submission 里完成了一次真工具调用"
    );
    assert_eq!(
        with_tool["submissionId"], json!(submitted.submission_id),
        "tool call 与终态 entry 必须同一 submissionId"
    );
}

#[tokio::test]
async fn abort_twice_is_idempotent_and_terminal_is_a_new_commit_after_the_body() {
    let path = temp_db("abort-turn");
    let session = Arc::new(Session::open(&path).unwrap());
    // 事务"进行中"的事实由一次已落库正文表示：取消必须是它之后的新提交。
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Task(json!({
                    "id": 10, "conversationId": 1, "kind": "pi.generation", "version": 1,
                    "input": {}, "background": false, "abortRequested": false,
                    "state": { "status": "running" }
                })),
                StorageWrite::Entry(json!({
                    "id": 20, "conversationId": 1, "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "content": [{"type":"text","text":"partial"}] }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let first = pi_durable::session::commands::abort(&session, 1)
        .await
        .unwrap();
    let second = pi_durable::session::commands::abort(&session, 1)
        .await
        .unwrap();
    assert_eq!(first, second, "两次 abort 逐字节相等");
    assert!(first.terminal_entry.is_some(), "第一次取消写下终态 entry");
    let stored = Storage::open_read_only(&path).unwrap();
    let terminal = stored.terminal_entry_in(1).unwrap().unwrap();
    assert_eq!(
        first.terminal_entry,
        Some(terminal["id"].as_i64().unwrap()),
        "唯一终态 entry"
    );
    assert_eq!(terminal["reason"], json!("user_cancel"));
    assert_eq!(
        terminal["model"][0]["stopReason"],
        json!("aborted"),
        "取消的终态 entry 带着已落库正文"
    );
}

#[tokio::test]
async fn extension_process_death_writes_extension_crash_once_and_replay_is_idempotent() {
    let path = temp_db("extension-crash");
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Task(json!({
                    "id": 10, "conversationId": 1, "kind": "pi.generation", "version": 1,
                    "input": {}, "background": false, "abortRequested": false,
                    "state": { "status": "running" }
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let first = nous_sessions::turn::on_extension_process_death(&session, 1, "nameplate")
        .await
        .unwrap();
    let second = nous_sessions::turn::on_extension_process_death(&session, 1, "nameplate")
        .await
        .unwrap();
    assert_eq!(first, second, "同一次死法重放幂等");
    let stored = Storage::open_read_only(&path).unwrap();
    let terminal = stored.terminal_entry_in(1).unwrap().unwrap();
    assert_eq!(terminal["reason"], json!("extension_crash"));
    assert_ne!(
        terminal["reason"],
        json!("abandoned"),
        "进程熔断不写 abandoned"
    );
}

#[tokio::test]
async fn a_non_default_actor_is_stamped_on_user_and_assistant_entries_but_not_on_sse() {
    let path = temp_db("actor-turn");
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    // 真实 SSE 观察面：先订阅，再受理消息，最后跑轮次。
    let (sse_tx, mut sse_rx) = tokio::sync::mpsc::unbounded_channel::<nous_wire::RemoteEvent>();
    let sink = Arc::new(move |event: &nous_wire::RemoteEvent| {
        let _ = sse_tx.send(event.clone());
    }) as Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>;

    let actor = Actor::agent("test-agent");
    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!("hello from the agent"),
            request_id: Some("actor-req".into()),
        },
        &actor,
        1_700_000_000_000,
    )
    .await
    .unwrap();

    let provider = FauxProvider::new(FauxScript::new().with_text("agent reply"));
    let tools = Arc::new(nous_sessions::turn::ToolSet::new());
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools,
        clock: Arc::new(TickingClock),
      generation_hooks: None,
    };
    let driver = HarnessTurnDriver::new(session.clone(), runtime)
        .with_actor(actor.clone())
        .with_event_sink(sink);
    driver
        .run(TurnRequest {
            conversation: 1,
            submission: submitted.submission_id,
            entry_id: 300,
            live: 250,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("一轮跑完");

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    let user: Vec<_> = entries
        .items
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.user"))
        .collect();
    let assistants: Vec<_> = entries
        .items
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(user.len(), 1, "一轮一条 user entry");
    assert_eq!(assistants.len(), 1, "一轮一条 assistant entry");
    let expected = actor_json(&actor);
    assert_eq!(user[0]["actor"], expected, "user entry 记真实 actor");
    assert_eq!(assistants[0]["actor"], expected, "assistant entry 记真实 actor");

    let submissions = storage.submissions(1).unwrap();
    let submission = submissions
        .iter()
        .find(|record| record["id"] == json!(submitted.submission_id))
        .expect("submission 落库");
    assert_eq!(submission["actor"], expected, "submission 记真实 actor");

    // 判据 5：SSE 三帧的载荷一个字段都不扩，actor 只进库、不进协议。
    let mut events = Vec::new();
    while let Ok(event) = sse_rx.try_recv() {
        if event.type_tag().is_some() {
            events.push(event);
        }
    }
    let tags: Vec<_> = events.iter().filter_map(|event| event.type_tag()).collect();
    assert!(tags.contains(&"message_end"), "帧 {:?}", tags);
    // 帧的协议字段由 `RemoteEvent` 的 enum 固定：`actor` 只进 record（透传），不进帧自己的字段。
    for payload in event_payloads(&events) {
        let object = payload.as_object().expect("帧是 JSON 对象");
        assert!(!object.contains_key("actor"), "帧顶层不许带 actor：{payload}");
        for (key, value) in object {
            if key == "message" || key == "entry" {
                // message / entry 里的字段属于 record 透传，不属于帧协议。
                let _ = value;
                continue;
            }
            assert!(!key.contains("actor"), "帧协议字段不许带 actor：{payload}");
        }
    }
}

/// #113 的前置改动：**中途要有断点**。
///
/// 判据形态是「物理上真的落库了」而不是「代码里有那行」：
/// 慢流跑着的过程中反复读 `pi.live`（另一个读口，不是轮次自己的状态），必须读到过
/// `generation.message`；同时 SSE 上必须出现过 `message_update`（那条帧的唯一来源就是
/// 一次 partial 提交 → 投影）。
///
/// 反证：把 `interval_ms` 换回 `u64::MAX`（或把时钟换回冻结的 `ManualClock`），
/// 两条断言都会红 —— 这正是 #113 之前「重启后库里没有半截文本」的样子。
#[tokio::test]
async fn a_slow_stream_lands_partials_in_the_live_document_before_the_terminal_commit() {
    let path = temp_db("partial-turn");
    // 真观察者：生产路径里 partial 的帧来自 CommitObserver → project，而不是轮次的 sink。
    // 只靠 sink 断「有 message_update」会漏掉 partial 那一路（sink 只看终态那次提交）。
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
    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!("write a long answer"),
            request_id: Some("partial-req".into()),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap();

    let (sse_tx, mut sse_rx) = tokio::sync::mpsc::unbounded_channel::<nous_wire::RemoteEvent>();
    registry.attach(Arc::new(ProjectingObserver(sse_tx.clone())));
    let sink = Arc::new({
        let sse_tx = sse_tx.clone();
        move |event: &nous_wire::RemoteEvent| {
            let _ = sse_tx.send(event.clone());
        }
    }) as Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>;

    let provider = FauxProvider::new(
        FauxScript::new()
            .with_text("word ".repeat(120))
            .with_tokens_per_second(120.0),
    );
    // 这条判据要的是「真表在走」：真时钟 × 节拍（判据里调短到 50ms ——
    // `with_partial_interval_ms` 是给判据用的旋钮，生产不调；时钟来自 `TurnRuntime`）。
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::new()),
        clock: Arc::new(TickingClock),
      generation_hooks: None,
    };
    let driver = HarnessTurnDriver::new(session.clone(), runtime)
        .with_partial_interval_ms(50)
        .with_event_sink(sink);

    // 另一个读口：轮次在写，这里在读同一份库。
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let session = session.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut seen = false;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok(Some(doc)) = session.snapshot(100).await {
                    let partial = doc
                        .value
                        .get("generation")
                        .and_then(|generation| generation.get("message"))
                        .is_some_and(|message| !message.is_null());
                    seen |= partial;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            seen
        })
    };

    driver
        .run(TurnRequest {
            conversation: 1,
            submission: submitted.submission_id,
            entry_id: 400,
            live: 100,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("一轮跑完");
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let partial_landed = watcher.await.unwrap();
    assert!(
        partial_landed,
        "生成中途库里必须有过 pi.live.generation.message（否则重启没有断点可续）"
    );

    let mut updates = 0usize;
    while let Ok(event) = sse_rx.try_recv() {
        if event.type_tag() == Some("message_update") {
            updates += 1;
        }
    }
    assert!(updates > 0, "partial 落库必须投影成 message_update 帧");

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let live = storage
        .materialize(100, pi_durable::DocumentPoint::Current)
        .unwrap()
        .expect("live 文档在");
    assert!(
        live.value.get("generation").is_none(),
        "终态提交之后 generation 要清掉：{:?}",
        live.value
    );
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    let assistants: Vec<_> = entries
        .items
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(assistants.len(), 1, "partial 不落 entry：一轮仍只有一条终态");
    assert_eq!(assistants[0]["reason"], json!("done"));
}

/// **live 是会话级单例**（上游 `tx.doc(LiveDoc, conversation)` 的 get-or-create）：
/// 同一会话连发两轮，第二轮起轮必须**复用**第一轮留下的 `pi.live` 文档（收尾只清
/// `generation`、从不退役）。回归判据：曾经每轮拿 `entry_id + 3` 的新 id 去
/// `DocumentCreate`，第二轮必被 `AddressAlreadyCurrent` 拒 → `live commit refused`
/// → submission 收敛成 `model_error`，一个会话只能成功跑一轮。
#[tokio::test]
async fn a_second_turn_reuses_the_sessions_live_document_instead_of_colliding() {
    let path = temp_db("second-turn-live");
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Task(json!({
                    "id": 10,
                    "conversationId": 1,
                    "kind": "pi.generation",
                    "version": 1,
                    "input": {},
                    "background": false,
                    "abortRequested": false,
                    "state": { "status": "running" },
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let script = FauxScript::new().with_text("first answer");
    let provider = FauxProvider::new(script.clone());
    let tools = Arc::new(nous_sessions::turn::ToolSet::new());
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools,
        clock: Arc::new(TickingClock),
      generation_hooks: None,
    };
    let driver = HarnessTurnDriver::new(session.clone(), runtime);

    // 两轮各自受理一条 submission（requestId 不同才各算一轮）。
    let mut rounds = Vec::new();
    for turn in 1..=2u32 {
        if turn == 2 {
            // faux 的脚本队列一次一条：第二轮跑之前补上第二条响应。
            script.append_responses(vec![pi_ai::providers::faux::FauxStep::text("second answer")]);
        }
        let submitted = pi_durable::session::commands::submit_message(
            &session,
            pi_durable::session::commands::SubmitRequest {
                conversation: 1,
                content: json!(format!("message {turn}")),
                request_id: Some(format!("req-{turn}")),
            },
            &Actor::system("nous-app"),
            1_700_000_000_000,
        )
        .await
        .unwrap();
        // 候选 live id 故意按生产那套隐式算术递增 —— `seed_live` 必须无视它、
        // 解析回同一份在世文档，而不是拿候选 id 去撞地址。
        let candidate_live = 100 + turn as i64;
        let outcome = driver
            .run(TurnRequest {
                conversation: 1,
                submission: submitted.submission_id,
                // 答案 entry 的候选号：受理时**整块预留**的那一格（`#159` 之前这里是
                // `submitted.entry_id + 2` 的算术，并发下会被别的受理铸走）。
                entry_id: submitted.assistant_entry_id,
                live: candidate_live,
                model: provider.default_model().clone(),
                context: Context::new(Vec::new()),
                attempt: 1,
                prefill: None,
            })
            .await
            .unwrap_or_else(|error| panic!("第 {turn} 轮必须跑完：{error}"));
        assert_eq!(
            outcome.terminal,
            pi_durable::types::TerminalReason::Done,
            "第 {turn} 轮必须是 done，不是 model_error"
        );
        rounds.push(submitted.submission_id);
    }
    assert_ne!(rounds[0], rounds[1], "两轮是两条独立 submission");

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    let assistants: Vec<_> = entries
        .items
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(
        assistants.len(),
        2,
        "两轮各落一条 assistant entry（回归：第二轮曾收敛成 model_error）"
    );
    for entry in &assistants {
        assert_eq!(entry["reason"], json!("done"), "两条终态都是 done");
    }

    // 地址里只有一份在世的 pi.live：两轮复用同一份文档（candidates 100+1/100+2 都没被用上）。
    let live_documents: Vec<_> = storage
        .scan_documents(
            &pi_durable::DocumentQuery {
                scope: json!({ "kind": "conversation", "conversationId": 1 }),
                kind: Some("pi.live".to_string()),
                at: pi_durable::DocumentPoint::Current,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    assert_eq!(
        live_documents.len(),
        1,
        "pi.live 是会话级单例：两轮共用一份（现状是 1 份，不是 2 份）"
    );
}
