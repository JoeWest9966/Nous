//! `#159`（接线票 II 第 5 条）：受理时把**整块** id 一起取号并落库。
//!
//! 缺陷（`docs/pitfalls.md` 2026-12-17 复现过）：`submit_message` 只铸 user entry 与
//! submission 两个号，`+2 / +3 / +4`（答案 entry / `pi.live` / `pi.system`）是**调用方的
//! 算术**，库里没人认账。两条会话在任一轮次的第一次提交之前先后受理，第二条就把第一条的
//! 保留位铸走 → `IdAlreadyBelongs { … table: Submission }`。32 条并发对话时是常态。
//!
//! 这里的判据是**真并发**（`worker_threads > 1` + 32 个 tokio 任务）：同时受理，然后拿自己
//! 那一块的号去写（答案 entry、`pi.live`、`pi.system` —— 轮次与端点层做的正是这三件事），
//! 一条都不许被拒；最后再跑 32 条首轮，全部要收敛到 `done`。
use std::sync::Arc;

use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::Context;
use pi_durable::actor::Actor;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{Storage, StorageWrite};
use nous_sessions::turn::{HarnessTurnDriver, TurnDriver, TurnRequest, TurnRuntime};
use serde_json::{json, Value};

/// 对话条数：票面的 32（不是挑出来的数 —— 并发尺度就是缺陷的触发条件）。
const CONVERSATIONS: i64 = 32;

/// 一次受理在 id 序列上占的整块（偏移即契约，`wire.md` 的 `pi.system` 那条写着 `+4`）。
///
/// 这里故意写**字面偏移**、不引 `SubmitIds` 的常量：判据 1–3 对比的是契约，判据 4 对比的
/// 是实现 —— 两源比，两边不一致就红（同一个常量读三遍不算判据）。
const ASSISTANT_OFFSET: i64 = 2;
const LIVE_OFFSET: i64 = 3;
const SYSTEM_OFFSET: i64 = 4;
/// 整块长度：`+4` 之后还有一格（段表重排时 `pi.system` 是两条）。
const BLOCK: i64 = 6;

/// 判据用的真时钟（十行夹具，生产时钟只有一个，见 `docs/decisions.md` 2026-11-23）。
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

/// 32 条空会话（一条提交建完：建会话不是被测对象）。
async fn seeded(tag: &str) -> (Arc<Session>, std::path::PathBuf) {
    let path = temp_db(tag);
    let session = Arc::new(Session::open(&path).expect("打开"));
    session
        .commit(
            (1..=CONVERSATIONS)
                .map(|id| StorageWrite::Conversation(json!({ "id": id })))
                .collect(),
            CommitOptions::default(),
        )
        .await
        .expect("建会话");
    (session, path)
}

/// 并发的 32 次受理。返回 `(conversation, entry_id, submission_id)`。
async fn accept_all(session: &Arc<Session>, tag: &str) -> Vec<(i64, i64, i64)> {
    let mut handles = Vec::new();
    for conversation in 1..=CONVERSATIONS {
        let session = session.clone();
        let tag = tag.to_string();
        handles.push(tokio::spawn(async move {
            let submitted = pi_durable::session::commands::submit_message(
                &session,
                pi_durable::session::commands::SubmitRequest {
                    conversation,
                    content: json!(format!("hello from {conversation}")),
                    request_id: Some(format!("{tag}-req-{conversation}")),
                },
                &Actor::system("nous-app"),
                1_700_000_000_000)
            .await
            .unwrap_or_else(|error| panic!("会话 {conversation} 受理失败：{error}"));
            (conversation, submitted.entry_id, submitted.submission_id)
        }));
    }
    let mut accepted = Vec::new();
    for handle in handles {
        accepted.push(handle.await.expect("并发受理"));
    }
    accepted
}

/// **判据 1**：32 条并发受理之后，每一块保留位都还是自己的。
///
/// 三条写覆盖了整块的三个消费者：`pi.live`（`resolve_live_document`，起轮）、答案 entry
/// （`+2`）、`pi.system`（`+4`，端点层的唯一写入口）。谁被别的受理铸走了，这里就红。
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn s159a_32_concurrent_accepts_keep_their_whole_id_block() {
    let (session, path) = seeded("s159a-block").await;
    let accepted = accept_all(&session, "block").await;

    // 受理本身一定互不重号（这条以前就是绿的 —— 缺陷不在这一层）。
    let mut entries: Vec<i64> = accepted.iter().map(|(_, entry, _)| *entry).collect();
    entries.sort_unstable();
    entries.dedup();
    assert_eq!(entries.len(), CONVERSATIONS as usize, "32 条受理的 user entry id 必须互不相同");

    let mut problems: Vec<String> = Vec::new();
    for (conversation, entry, _submission) in &accepted {
        let (conversation, entry) = (*conversation, *entry);

        // `+3`：pi.live 的候选必须是这一轮自己的号（被占就说明保留位丢了）。
        let reserved_live = entry + LIVE_OFFSET;
        let live = pi_durable::session::commands::resolve_live_document(
            &session,
            conversation,
            reserved_live,
        )
        .await
        .expect("起轮建 pi.live");
        if live != reserved_live {
            problems.push(format!(
                "会话 {conversation}: 保留的 pi.live {reserved_live} 已被别人铸走，只能另建 {live}"
            ));
        }

        // `+4`：pi.system 的唯一写入口（端点层就是这么写的）。
        let writes = pi_durable::session::system::writes(
            conversation,
            entry + SYSTEM_OFFSET,
            &[],
            &[("prompts".to_string(), format!("prompt {conversation}"))],
            "extensions",
        );
        assert!(!writes.is_empty(), "段表非空时 plan 必须给出补丁");
        let outcome = session
            .commit(writes, CommitOptions::default())
            .await
            .expect("写 pi.system");
        if let Some(refusal) = outcome.refused {
            problems.push(format!(
                "会话 {conversation}: pi.system 的保留号 {} 被拒：{refusal}",
                entry + SYSTEM_OFFSET
            ));
        }

        // `+2`：答案 entry（`#158` 之后边界自己铸，但这一格仍然是「留给这一轮」的）。
        let outcome = session
            .commit(
                vec![StorageWrite::Entry(json!({
                    "id": entry + ASSISTANT_OFFSET,
                    "conversationId": conversation,
                    "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant",
                        "content": [{ "type": "text", "text": "ok" }],
                        "timestamp": 0,
                    }],
                    "reason": "done",
                }))],
                CommitOptions::default(),
            )
            .await
            .expect("写答案 entry");
        if let Some(refusal) = outcome.refused {
            problems.push(format!(
                "会话 {conversation}: 答案 entry 的保留号 {} 被拒：{refusal}",
                entry + ASSISTANT_OFFSET
            ));
        }
    }

    drop(session);
    let _ = std::fs::remove_file(&path);
    assert!(
        problems.is_empty(),
        "32 条并发受理里 {} 条的保留位被铸走：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// **判据 2**：32 条并发首轮全部跑完（真实驱动器 + faux provider），
/// 每条会话的 `pi.live` 就是它那一块保留的号，答案 entry 落在转录里且 `done`。
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn s159a_32_concurrent_first_turns_all_complete() {
    let (session, path) = seeded("s159a-turns").await;
    let accepted = accept_all(&session, "turns").await;

    let mut handles = Vec::new();
    for (conversation, entry, submission) in accepted {
        let session = session.clone();
        // 一条会话一份 provider：faux 的脚本是**有状态的**队列，共享会让两条会话抢同一句回答。
        let provider = FauxProvider::new(FauxScript::new().with_text("answer"));
        let runtime = TurnRuntime {
            providers: provider.clone(),
            tools: Arc::new(nous_sessions::turn::ToolSet::new()),
            clock: Arc::new(TickingClock),
          generation_hooks: None,
        };
        let driver = HarnessTurnDriver::new(session.clone(), runtime);
        let model = provider.default_model().clone();
        handles.push(tokio::spawn(async move {
            let outcome = driver
                .run(TurnRequest {
                    conversation,
                    submission,
                    // 生产路径（`#158`）：答案 entry 由边界铸，候选 live 用受理保留的那一个。
                    entry_id: 0,
                    live: entry + LIVE_OFFSET,
                    model,
                    context: Context::new(Vec::new()),
                    attempt: 1,
                    prefill: None,
                })
                .await
                .unwrap_or_else(|error| panic!("会话 {conversation} 的首轮失败：{error}"));
            (conversation, entry, outcome)
        }));
    }

    let mut problems: Vec<String> = Vec::new();
    for handle in handles {
        let (conversation, entry, outcome) = handle.await.expect("并发首轮");
        if outcome.terminal != pi_durable::types::TerminalReason::Done {
            problems.push(format!(
                "会话 {conversation}: 首轮没有 done，是 {:?}",
                outcome.terminal
            ));
        }
        let live = pi_durable::session::commands::current_live_document(&session, conversation)
            .await
            .expect("读 pi.live")
            .expect("首轮之后一定有 pi.live");
        if live != entry + LIVE_OFFSET {
            problems.push(format!(
                "会话 {conversation}: 首轮建在了 {live}，不是受理保留的 {}",
                entry + LIVE_OFFSET
            ));
        }
    }

    drop(session);
    let storage = Storage::open_read_only(&path).expect("只读打开");
    for conversation in 1..=CONVERSATIONS {
        let entries = storage
            .scan_entries(
                &pi_durable::EntryQuery {
                    conversation_id: conversation,
                    min_entry_id: None,
                    max_entry_id: None,
                    order: None,
                },
                100,
                None,
            )
            .expect("扫转录")
            .expect("转录");
        let assistants: Vec<&Value> = entries
            .items
            .iter()
            .filter(|entry| entry["kind"] == json!("pi.assistant"))
            .collect();
        if assistants.len() != 1 || assistants[0]["reason"] != json!("done") {
            problems.push(format!(
                "会话 {conversation}: 转录里答案 entry 不是恰好一条 done（{} 条）",
                assistants.len()
            ));
        }
    }
    let _ = std::fs::remove_file(&path);
    assert!(
        problems.is_empty(),
        "32 条并发首轮里 {} 条没有跑完：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// **判据 3**：错误路径不许把号用光、也不许把保留位泄漏出去。
///
/// - 不存在的会话 → `NotFound`，一个号都不铸、水位不动；
/// - 成功受理 → 水位一次推过**整块**（这正是「落库保留」的定义：库里别的写者拿不到块里的号）。
#[tokio::test]
async fn s159a_a_failed_accept_burns_no_ids_and_a_successful_one_reserves_the_block() {
    let (session, path) = seeded("s159a-errors").await;
    let watermark = || Storage::open_read_only(&path).expect("只读打开").next_id();
    let before = watermark();

    for attempt in 0..8 {
        let error = pi_durable::session::commands::submit_message(
            &session,
            pi_durable::session::commands::SubmitRequest {
                conversation: 999,
                content: json!(format!("nobody {attempt}")),
                request_id: Some(format!("nobody-{attempt}")),
            },
            &Actor::system("nous-app"),
            1_700_000_000_000)
        .await
        .expect_err("会话 999 不存在");
        assert!(
            matches!(error, pi_durable::session::commands::CommandError::NotFound(_)),
            "实测 {error:?}"
        );
    }
    assert_eq!(before, watermark(), "失败路径不许铸号");

    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!("hello"),
            request_id: Some("reserve-1".into()),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000)
    .await
    .expect("受理");
    assert_eq!(submitted.entry_id, before, "受理从水位开始取号");
    assert_eq!(
        submitted.entry_id + BLOCK,
        watermark(),
        "受理要把整块（+0..+5）一起落库：水位必须推过整块，而不是只推过写进去的两个号"
    );

    drop(session);
    let _ = std::fs::remove_file(&path);
}

/// **判据 4**：整块由 durable 按名字报出来（调用方不用再算偏移），而且幂等命中**不会**再占
/// 一个已经发出去的块。
///
/// 这条与上面三条是**不同源**：上面用字面偏移（契约），这条用 `SubmitIds`（实现）。
#[tokio::test]
async fn s159a_submit_returns_the_block_by_name_and_idempotency_does_not_reuse_it() {
    use pi_durable::session::commands::SubmitIds;

    let (session, path) = seeded("s159a-names").await;
    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 4,
            content: json!("hello"),
            request_id: Some("names-1".into()),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000)
    .await
    .expect("受理");
    assert_eq!(submitted.assistant_entry_id, submitted.entry_id + SubmitIds::ASSISTANT_OFFSET);
    assert_eq!(submitted.live_id, submitted.entry_id + SubmitIds::LIVE_OFFSET);
    assert_eq!(submitted.system_entry_id, submitted.entry_id + SubmitIds::SYSTEM_OFFSET);
    assert_eq!(
        submitted.submission_id,
        submitted.entry_id + 1,
        "submission 紧跟 user entry（同一块）"
    );

    // 幂等命中：库里也只有一条 submission（既有判据），但“这一次”要起的那一轮仍得有一块号。
    // 这条 submission 还没放置（`input/queued` 没有 `entry`），所以块是现取的 —— 不许重发上一块。
    let again = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 4,
            content: json!("hello"),
            request_id: Some("names-1".into()),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000)
    .await
    .expect("幂等受理");
    assert_eq!(again.submission_id, submitted.submission_id, "同一条 submission");
    assert!(
        again.assistant_entry_id >= submitted.entry_id + SubmitIds::LEN as i64,
        "幂等命中不重发上一块：{} vs {}",
        again.assistant_entry_id,
        submitted.entry_id
    );

    drop(session);
    let _ = std::fs::remove_file(&path);
}
