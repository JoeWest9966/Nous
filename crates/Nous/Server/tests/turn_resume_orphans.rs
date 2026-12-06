//! #113：引擎重启后自动续写未完成的生成（接管孤儿 live）。
//!
//! 接缝与 `turn_real_provider.rs` 同形：进程内真 Router + 真库 + 假设的「假 provider」，
//! 用 `resume_orphans` 模拟「重启后又跑起来」。**重启本身**用一个种子库表示 ——
//! 那种形状（`pi.live.generation.message` 有半截 + `input/queued` submission）已经由
//! `crates/Nous/Sessions/tests/turn_end_to_end.rs` 的慢流判据证明「生成中途真的会落成这样」。
//!
//! 三条不同源的判据（`docs/decisions.md` R8：不许写成空转的绿）：
//!
//! 1. entries：`pi.user` 仍是一条（不许伪造用户消息）、`pi.assistant` 一条且 `reason:"done"`、
//!    正文是「半截 + 续写」；
//! 2. submissions：原来那条 `input/queued` 变成 `done`，`answer` 指向那条 entry；
//! 3. SSE：重启后的连接上仍收到 `message_update`（字还在跳）与 `message_end`。

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::StreamExt;
use nous_server::runtime::AssembledRuntime;
use nous_server::{router, AppState, DurableCommands, SessionObserver};
use nous_sessions::turn::TurnDriver;
use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_durable::session::{CommitOptions, ObserverRegistry, Session};
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};
use tower::ServiceExt;

const PARTIAL: &str = "half of the answer, ";
const CONTINUATION: &str = "and the rest of it.";

/// 库里那份半截回答的**真形状**：`pi.live.generation.message` 是我们自己从 `AssistantMessage`
/// 序列化出来的（`generation::message_json`），所以这里也照它的必填字段造 —— 少了 `api` /
/// `usage` / `timestamp` 那种「缩水消息」在 `turn.rs` 里会解析失败（那是显式失败的一条路，
/// 判据另钉，别拿它当夹具）。
fn partial_message() -> Value {
    json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": PARTIAL }],
        "api": "faux",
        "provider": "catalog",
        "model": "resume-model",
        "usage": {
            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
            "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
        },
        "stopReason": "pending",
        "timestamp": 0
    })
}

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-113-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 崩溃现场的种子：会话 1 + 一条带墙钟的 `pi.user` + 一条 `input/queued` submission +
/// 一份带半截回答的 `pi.live`。**没有终态 entry**（轮次崩在终态提交之前）。
async fn seed_crash(path: &Path, at: u64) {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                // 会话的 model 写在 pi.agent 文档里（/v1/sessions 的投影与发消息共用这一份）。
                StorageWrite::DocumentCreate {
                    id: 10,
                    record: json!({
                        "id": 10,
                        "kind": "pi.agent",
                        "scope": { "kind": "conversation", "conversationId": 1 },
                        "history": "latest",
                        "fork": "current",
                    }),
                    content: DocumentContent::Base {
                        version: 0,
                        value: json!({ "model": { "provider": "catalog", "modelId": "resume-model" } }),
                    },
                },
                StorageWrite::Entry(json!({
                    "id": 11,
                    "conversationId": 1,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "写一半", "timestamp": at }],
                })),
                StorageWrite::Submission(json!({
                    "id": 12,
                    "conversationId": 1,
                    "type": "input",
                    "status": "queued",
                })),
                StorageWrite::DocumentCreate {
                    id: 13,
                    record: pi_durable::harness::generation::live_record(13, 1),
                    content: DocumentContent::Base {
                        version: 1,
                        value: json!({
                            "generation": {
                                "attempt": 1,
                                "startedAt": at,
                                "message": partial_message()
                            }
                        }),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session.close().await.unwrap();
}

/// 只读连接：观察落库结果（entries / submissions）。
fn read_rows(path: &Path, table: &str) -> Vec<Value> {
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            "import json,sqlite3,sys\nc=sqlite3.connect(sys.argv[1])\nrows=c.execute('select record from '+sys.argv[2]+' order by id').fetchall()\nprint(json.dumps([json.loads(r[0]) for r in rows]))",
            path.to_str().unwrap(),
            table,
        ])
        .output()
        .expect("python3 可用");
    assert!(
        output.status.success(),
        "查库失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("库里的 record 是 JSON")
}

/// 一条真会「吐字」的假 provider：慢流才有 partial 帧（也就是「字还在跳」）。
fn slow_provider() -> Arc<dyn pi_ai::Provider> {
    FauxProvider::new(
        FauxScript::new()
            .with_text(format!("{} ", CONTINUATION).repeat(20))
            .with_tokens_per_second(80.0),
    )
}

fn runtime(provider: Arc<dyn pi_ai::Provider>, session: Arc<Session>) -> Arc<AssembledRuntime> {
    let tools: BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>> = BTreeMap::new();
    let mut assembled =
        nous_server::runtime::assemble_with_provider(provider, Arc::new(tools), session);
    assembled.provider_kind = "real";
    Arc::new(assembled)
}

fn catalog_with_default(provider: &str, id: &str) -> nous_device::ModelsResponse {
    nous_device::ModelsResponse {
        default: Some(nous_device::ModelRef {
            provider: provider.into(),
            model_id: id.into(),
        }),
        items: vec![nous_device::ModelItem {
            provider: provider.into(),
            model_id: id.into(),
            name: id.into(),
            thinking_levels: vec![],
            context_window: None,
            max_tokens: None,
            input: Vec::new(),
        }],
        catalog: nous_device::CatalogDiagnostics {
            state: "ok",
            source: Some("file"),
            path: PathBuf::from("/tmp/models.json"),
            fetched_at: None,
            error: None,
        },
    }
}

/// 下一帧（读 SSE 的 `data:` 行，给整帧 JSON）。
async fn next_frame(
    stream: &mut (impl StreamExt<Item = Result<axum::body::Bytes, axum::Error>> + Unpin),
) -> Vec<Value> {
    let chunk = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .expect("帧 3 秒内到")
        .expect("流不该先关")
        .expect("块可读");
    let mut frames = Vec::new();
    for line in String::from_utf8(chunk.to_vec()).unwrap().lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if let Ok(frame) = serde_json::from_str::<Value>(data) {
                frames.push(frame);
            }
        }
    }
    frames
}

/// 一帧的 `type`。
fn kind(frame: &Value) -> &str {
    frame["type"].as_str().unwrap_or_default()
}

/// 一条消息 JSON 的正文（文本块拼起来）。
fn message_text(message: &Value) -> Option<String> {
    message["content"].as_array().map(|blocks| {
        blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<String>()
    })
}

#[tokio::test]
async fn a_restart_resumes_the_half_written_answer_on_the_same_submission() {
    let path = temp_db("resume");
    let at = now_ms();
    seed_crash(&path, at).await;

    // 生产形状：driver 与 commands 共用同一个 Session / 同一个 ObserverRegistry。
    let registry = ObserverRegistry::new();
    let session = Arc::new(Session::with_observers(
        pi_durable::Storage::open(&path).unwrap(),
        registry.clone(),
    ));
    let commands = DurableCommands::with_session(session.clone(), registry.clone());
    let state = AppState::durable_with_commands(
        nous_server::ImportedSource::open(&path).unwrap(),
        commands.clone(),
    );
    commands.attach(SessionObserver::new(state.hub().clone(), state.source().clone()));
    let state = state
        .with_runtime(runtime(slow_provider(), session))
        .with_models(catalog_with_default("catalog", "resume-model"));
    let app = router(state.clone());

    // 「重启后先问一句：会接管谁」—— 诊断入口也是判据：清单里必须真有这条断点。
    let plans = state.takeover_orphans(now_ms(), Default::default()).await.expect("扫描成功");
    assert_eq!(plans.len(), 1, "{plans:?}");
    let plan = &plans[0];
    assert_eq!(plan.conversation, 1);
    assert_eq!(plan.submission, 12, "复用原来那条 submission");
    assert_eq!(plan.live, 13);
    assert_eq!(
        plan.partial.as_ref().unwrap()["content"][0]["text"],
        json!(PARTIAL)
    );

    // 先订阅再续写：重连之后的第一帧必须是 snapshot，而且它已经带着半截文本。
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/sessions/1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    if response.status() != StatusCode::OK {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        panic!("SSE 打不开：{status} {}", String::from_utf8_lossy(&bytes));
    }
    let mut stream = response.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("snapshot 2 秒内到")
        .expect("流不该先关")
        .expect("块可读");
    let snapshot = String::from_utf8(first.to_vec()).unwrap();
    assert!(
        snapshot.contains("\"snapshot\""),
        "第一帧必须是 snapshot：{snapshot}"
    );
    assert!(
        snapshot.contains(PARTIAL.trim()),
        "重连的 snapshot 里要有半截回答（客户端先接着显示它）：{snapshot}"
    );

    // 接管 + 屏障：起轮的第一次提交落库之后才返回（R7 的那条声明现在是行为，不是位置）。
    let started = now_ms();
    let resumed = nous_server::resume::resume_orphans(&state, plans, started).await;
    assert_eq!(resumed, 1, "一条断点要真的接上（起轮提交已落库）");

    // 续写期间的帧：字要继续跳（message_update），最后收尾 message_end。
    let mut frames = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !frames.iter().any(|frame| kind(frame) == "message_end")
        && tokio::time::Instant::now() < deadline
    {
        frames.extend(next_frame(&mut stream).await);
    }
    let types: Vec<String> = frames.iter().map(|frame| kind(frame).to_string()).collect();
    assert!(
        types.iter().any(|kind| kind == "message_end"),
        "续写没有收尾：{types:?}"
    );
    assert!(
        types
            .iter()
            .filter(|kind| *kind == "message_update")
            .count()
            > 0,
        "重启后的 SSE 上必须还看得到 partial（字在跳）：{types:?}"
    );

    // 判据 0（P0：**续写不许把 live 覆盖成只剩片段**）：
    //
    // - 续写期间收到的第一帧 message_update 必须是**追加**（text_delta），不是把 0 号块整块
    //   换掉的 `block`（那正是「diff 是半截→续写」的投影，客户端上的正文会被抹掉再长回来）；
    // - 整段期间不许出现针对 0 号块的 `block` 替换帧；
    // - 客户端按「snapshot 的半截 + 追加的字」拼出来的正文必须以半截开头 —— 重跑整轮会从头
    //   开始，这条就红。
    //
    // 判法就是「照客户端那样放帧」：snapshot 给的是半截；之后 `message` / `block` 是整段替换、
    // `text_delta` 是追加。**任何一帧之后的正文都不许比半截短** —— 那才是「把正文抹空」。
    // 只看帧类型会漏掉 `message` 帧（它也能把正文换掉），只看「有没有 update」更是空转。
    let mut current = PARTIAL.to_string();
    let mut deltas = 0usize;
    for frame in &frames {
        if kind(frame) != "message_update" {
            continue;
        }
        for change in frame["changes"].as_array().into_iter().flatten() {
            match change["type"].as_str() {
                Some("text_delta") => {
                    deltas += 1;
                    current.push_str(change["delta"].as_str().unwrap_or_default());
                }
                Some("message") => {
                    current = message_text(&change["message"]).unwrap_or_default();
                }
                Some("block") if change["contentIndex"] == json!(0) => {
                    current = message_text(&json!({ "content": [change["block"].clone()] }))
                        .unwrap_or_default();
                }
                _ => {}
            }
            assert!(
                current.starts_with(PARTIAL.trim_end()),
                "续写期间正文被抹掉了（帧之后只剩 {:?}）：{change}",
                current
            );
        }
    }
    assert!(
        deltas > 0,
        "续写必须发 text_delta（追加），不是每帧整段替换"
    );
    assert!(
        current.contains(CONTINUATION),
        "续写结束前客户端上的正文必须已经长到续写部分：{current:?}"
    );
    // `current` 留到下面跟终态正文对账（它就是客户端上的那一段）。

    // 判据 1：entries —— 用户消息仍只有一条，assistant 只有一条且 reason=done。
    let entries = read_rows(&path, "entries");
    let users: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.user"))
        .collect();
    let assistants: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(users.len(), 1, "续写不许再写一条 pi.user：{entries:?}");
    assert_eq!(assistants.len(), 1, "续写只产生一条终态 entry：{entries:?}");
    let assistant = assistants[0];
    assert_eq!(assistant["reason"], json!("done"), "{assistant}");
    assert_eq!(
        assistant["submissionId"],
        json!(12),
        "submissionId 仍是原来那条"
    );
    // 终态正文可能有多个文本块（半截一块、续写一块）：一个气泡里的全部文本。
    let text: String = assistant["model"][0]["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    assert!(
        text.starts_with(PARTIAL.trim_start()),
        "终态正文必须包含半截（不是丢前半段重写）：{text}"
    );
    assert!(
        text.contains(CONTINUATION),
        "终态正文必须包含续写部分：{text}"
    );
    // SSE 上拼出来的那段必须是终态正文的前缀（尾帧故意不提交，所以 SSE 上可能短一点）：
    // 两处是**同一段文本**，不是这里另拼的一段。
    assert!(
        text.starts_with(current.trim_end()),
        "SSE 上的正文是终态正文的前缀：sse={current:?} entry={text:?}"
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry["reason"] != json!("abandoned")),
        "续写成功就不许有 abandoned 条目：{entries:?}"
    );

    // 判据 2：submissions —— 原来那条 queued 收口成 done。
    let submissions = read_rows(&path, "submissions");
    let submission = submissions
        .iter()
        .find(|row| row["id"] == json!(12))
        .expect("submission 在");
    assert_eq!(submission["status"], json!("done"), "{submission}");
    assert_eq!(
        submission["answer"], assistant["id"],
        "answer 指向这条 entry：{submission}"
    );

    // 判据 3（第四源）：`pi.live` 的 generation 被清掉，不会在下次启动又被当成孤儿。
    let storage = pi_durable::Storage::open_read_only(&path).unwrap();
    let live = storage
        .materialize(13, pi_durable::DocumentPoint::Current)
        .unwrap()
        .expect("live 文档在");
    assert!(
        live.value.get("generation").is_none(),
        "终态之后 generation 要清掉：{:?}",
        live.value
    );

    // 再启动一次扫描：没有任何孤儿可接管/可定稿。
    let again = state.takeover_orphans(now_ms(), Default::default()).await.expect("扫描成功");
    assert!(again.is_empty(), "续写完成后不该再有接管计划：{again:?}");
}

/// `pi.live.generation.message` 的正文（文本块拼起来）。
fn live_text(value: &Value) -> Option<String> {
    value
        .get("generation")?
        .get("message")?
        .get("content")?
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<String>()
        })
}

/// P0（续写中途又崩）：库里那半截原文**必须还在**，不能只剩续写的片段。
///
/// 这是「基线」那条修法的第二个判据。修之前 `flush` 的 diff 是「半截 → 续写片段」，
/// 一次 partial 提交就把 `pi.live.generation.message` 整条换成片段（投影出来还是一帧把正文
/// 抹掉的 `Block`）；真崩在那里，半截原文就永久丢了。修之后基线是半截，每次提交都是追加。
#[tokio::test]
async fn a_crash_mid_continuation_keeps_the_half_written_text() {
    let path = temp_db("resume-crash");
    let at = now_ms();
    seed_crash(&path, at).await;
    let session = Arc::new(Session::open(&path).unwrap());
    const LIVE: i64 = 13;
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_text(format!("{} ", CONTINUATION).repeat(60))
            .with_tokens_per_second(80.0),
    );
    let driver = nous_sessions::turn::HarnessTurnDriver::new(
        session.clone(),
        nous_sessions::turn::TurnRuntime {
            providers: provider.clone(),
            tools: Arc::new(nous_sessions::turn::ToolSet::new()),
            clock: nous_server::clock::system_clock(),
            generation_hooks: None,
        },
    );
    let running = tokio::spawn(async move {
        driver
            .run(nous_sessions::turn::TurnRequest {
                conversation: 1,
                submission: 12,
                entry_id: 30,
                live: LIVE,
                model: provider.default_model().clone(),
                context: pi_ai::Context::new(Vec::new()),
                attempt: 2,
                prefill: Some(partial_message()),
            })
            .await
    });

    // 等续写真的落了几片 partial（live 的正文比半截长）。
    let mut observed = PARTIAL.to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && observed.len() <= PARTIAL.len() {
        if let Ok(Some(doc)) = session.snapshot(LIVE).await {
            if let Some(text) = live_text(&doc.value) {
                observed = text;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        observed.len() > PARTIAL.len(),
        "续写要真的落了 partial 才有断点可验：{observed:?}"
    );
    assert!(
        observed.starts_with(PARTIAL.trim_end()),
        "续写期间库里的正文必须仍以半截开头（不是只剩片段）：{observed:?}"
    );

    // 中途再崩（这个 future 不再推进 = 进程在这时死掉）。
    running.abort();

    // 崩之后库里那份：半截原文在，续写的那几片也在。
    let doc = session
        .snapshot(LIVE)
        .await
        .expect("读得到 live")
        .expect("live 文档在");
    let text = live_text(&doc.value).expect("generation.message 还在（孤儿形状）");
    assert!(
        text.starts_with(PARTIAL.trim_end()),
        "崩溃之后半截原文不许丢：{text:?}"
    );
    assert!(
        text.len() > PARTIAL.len(),
        "崩溃之后续写的那几片也该在库里：{text:?}"
    );
    // 它仍然是「孤儿」形状：没有终态 entry、submission 还 queued —— 下次启动还能接着写。
    let entries = read_rows(&path, "entries");
    assert!(
        entries
            .iter()
            .all(|entry| entry["kind"] != json!("pi.assistant")),
        "崩在终态之前不该有 assistant entry：{entries:?}"
    );
    let submissions = read_rows(&path, "submissions");
    let submission = submissions
        .iter()
        .find(|row| row["id"] == json!(12))
        .expect("submission 在");
    assert_eq!(submission["status"], json!("queued"), "{submission}");
}
