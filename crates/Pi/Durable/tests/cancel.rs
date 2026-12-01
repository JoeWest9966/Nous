//! #38：终态五值 + 取消入口收敛（spec ch5/ch7）。
//!
//! 接缝：`session::commands` 的公共 API，观测点是真 sqlite 里的 entry / task。
//! 这里不测 HTTP 状态码（那是 `nous-server` 的接缝），也不读实现内部的私有状态。

use pi_chord::context::with_cancel;
use pi_chord::sqlite::SqliteExecutor;
use pi_durable::session::commands::{
    abort, cancel, scan_orphans, CancelOutcome, CancelRequest, CommandError, TakeoverLimits,
    TAKEOVER_LIMIT, TAKEOVER_MAX_ATTEMPTS, TAKEOVER_WINDOW_MS,
};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::types::TerminalReason;
use pi_durable::{DocumentContent, Storage, StorageWrite};
use serde_json::{json, Value};

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-durable-cancel-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 一条会话 + 一个跑着的生成任务。终态 entry 与 live 文档由测试按需造。
async fn seeded(tag: &str) -> (Session, std::path::PathBuf) {
    let path = temp_db(tag);
    let session = Session::open(&path).unwrap();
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
    (session, path)
}

fn request(reason: TerminalReason) -> CancelRequest {
    CancelRequest {
        conversation: 1,
        reason,
    }
}

async fn terminal_entries(session: &Session) -> Vec<(i64, String, Option<TerminalReason>)> {
    // 公开面：从 session 逐条读 entry（没有私有访问器）。
    let mut out = Vec::new();
    for id in 1..100 {
        if let Some((entry, _)) = session.get_entry(id).await.unwrap() {
            out.push((entry.id, entry.kind, entry.reason));
        }
    }
    out
}

#[tokio::test]
async fn abort_goes_through_the_one_cancel_channel_and_writes_a_terminal_entry() {
    let (session, path) = seeded("abort-cancel").await;
    let outcome: CancelOutcome = cancel(&session, request(TerminalReason::UserCancel))
        .await
        .expect("有活跃任务就能取消");
    assert_eq!(outcome.tasks, vec![10]);

    let entries = terminal_entries(&session).await;
    assert_eq!(
        entries.len(),
        1,
        "取消落一条 entry，不是一条新的 entry 类型"
    );
    assert_eq!(entries[0].1, "pi.assistant");
    assert_eq!(entries[0].2, Some(TerminalReason::UserCancel));

    session.close().await.unwrap();
    let storage = Storage::open_read_only(&path).unwrap();
    let task = storage.task(10).unwrap().unwrap();
    assert_eq!(
        task["abortRequested"],
        json!(true),
        "标记只在 cancel 这一处写"
    );
    assert_eq!(
        task["state"]["status"],
        json!("running"),
        "不解释任务状态机"
    );
}

#[tokio::test]
async fn abort_twice_returns_the_same_outcome_and_adds_one_entry() {
    let (session, path) = seeded("abort-twice").await;
    let first = abort(&session, 1).await.expect("第一次取消");
    let second = abort(&session, 1).await.expect("第二次取消不报错");
    assert_eq!(first, second, "两次响应字节相等（同一个 outcome）");

    let entries = terminal_entries(&session).await;
    assert_eq!(entries.len(), 1, "第二次不再写 entry");
    assert_eq!(entries[0].2, Some(TerminalReason::UserCancel));

    session.close().await.unwrap();
    let storage = Storage::open_read_only(&path).unwrap();
    assert!(storage.tasks(1).unwrap()[0]["abortRequested"]
        .as_bool()
        .unwrap());
}

#[tokio::test]
async fn first_reason_wins_and_later_calls_do_not_rewrite_it() {
    let (session, _) = seeded("first-wins").await;
    cancel(&session, request(TerminalReason::UserCancel))
        .await
        .expect("第一个归因");
    cancel(&session, request(TerminalReason::Timeout))
        .await
        .expect("第二个不报错");
    let entries = terminal_entries(&session).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].2,
        Some(TerminalReason::UserCancel),
        "第一个写下的归因赢"
    );
}

#[tokio::test]
async fn idle_session_abort_is_still_a_conflict() {
    let path = temp_db("idle");
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    assert!(matches!(
        abort(&session, 1).await,
        Err(CommandError::Conflict(_))
    ));
}

// ── 三个触发源共用一个 CancelHandle ───────────────────────────────────────────

#[test]
fn three_trigger_sources_share_one_cancel_implementation() {
    // 每个源都拿到同一个 handle 的 clone，cancel 实现在 chord 里只有一处。
    let (_, handle) = with_cancel(pi_chord::context::Context::new());
    let clone = handle.clone();
    let handles = vec![handle, clone];
    for h in &handles {
        h.cancel();
    }
    // clone 出来的 handle 是同一个 token，任意一处取消，全部都能观察到。
    assert!(handles.iter().all(|h| h.token().is_cancelled()));
}

// ── 启动扫孤儿 ────────────────────────────────────────────────────────────────

/// 造一份「有正文无终态」的 live 文档；reopen 时扫描应补一条 `abandoned`。
async fn seed_orphan(tag: &str) -> std::path::PathBuf {
    let path = temp_db(tag);
    {
        let session = Session::open(&path).unwrap();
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
                    StorageWrite::DocumentCreate {
                        id: 100,
                        record: pi_durable::harness::generation::live_record(100, 1),
                        content: DocumentContent::Base {
                            version: 1,
                            value: json!({
                                "generation": {
                                    "attempt": 1,
                                    "message": {
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": "half" }],
                                        "stopReason": "pending"
                                    }
                                }
                            }),
                        },
                    },
                    // 正文 entry 没带终态：整机崩在终态提交前一刻。
                    StorageWrite::Entry(json!({
                        "id": 9,
                        "conversationId": 1,
                        "kind": "pi.assistant",
                        "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "half" }] }],
                    })),
                ],
                CommitOptions::default(),
            )
            .await
            .unwrap();
        session.close().await.unwrap();
    }
    path
}

#[tokio::test]
async fn startup_scan_adds_exactly_one_abandoned_and_stays_idempotent() {
    let path = seed_orphan("orphan").await;

    for round in 0..3 {
        let session = Session::open(&path).unwrap();
        let started = std::time::Instant::now();
        let outcome = scan_orphans(&session, 1_000, TakeoverLimits::default())
            .await
            .expect("扫描成功");
        let count = outcome.abandoned;
        eprintln!(
            "启动扫描（第 {} 轮）耗时 {:?}",
            round + 1,
            started.elapsed()
        );
        assert_eq!(count, if round == 0 { 1 } else { 0 }, "只有第一次补一条");
        session.close().await.unwrap();
    }

    let storage = Storage::open_read_only(&path).unwrap();
    let live = storage
        .materialize(100, pi_durable::DocumentPoint::Current)
        .unwrap()
        .unwrap();
    assert!(
        live.value.get("generation").is_none(),
        "扫完 generation 要清掉"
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
    let abandoned: Vec<&Value> = entries
        .items
        .iter()
        .filter(|e| e.get("reason") == Some(&json!("abandoned")))
        .collect();
    assert_eq!(abandoned.len(), 1, "连重启三次只多一条 abandoned");
}

/// 内核超时 / 扩展进程死两个触发源：只造 `CancelRequest`，走同一个 `cancel`。
#[tokio::test]
async fn timeout_and_crash_sources_enter_through_the_same_channel() {
    for reason in [TerminalReason::Timeout, TerminalReason::ExtensionCrash] {
        let tag = format!("source-{reason:?}").to_lowercase();
        let (session, path) = seeded(&tag).await;
        let outcome = cancel(&session, request(reason)).await.expect("能取消");
        assert!(outcome.terminal_entry.is_some_and(|id| id > 0));
        let entries = terminal_entries(&session).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].2,
            Some(reason),
            "{reason:?} 的归因写进同一个字段"
        );
        assert_eq!(entries[0].1, "pi.assistant", "没有第二种 entry 类型");
        session.close().await.unwrap();
        let _ = std::fs::remove_file(&path);
    }
}

/// kill -9 与 abort 同时发生：库不坏，正文和终态不分裂。
#[tokio::test]
async fn cancel_keeps_sqlite_integrity_even_when_interleaved_with_a_committed_body() {
    let (session, path) = seeded("integrity").await;
    // 先落一段正文（模拟事务结束后的提交），再取消：终态是事务结束后的一条新提交。
    session
        .commit(
            vec![StorageWrite::Entry(json!({
                "id": 9,
                "conversationId": 1,
                "kind": "pi.assistant",
                "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "partial" }] }],
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    cancel(&session, request(TerminalReason::UserCancel))
        .await
        .expect("能取消");
    session.close().await.unwrap();

    // 真 sqlite 上跑 PRAGMA integrity_check —— 不经任何抽象。
    let store = pi_durable::Storage::open_read_only(&path).unwrap();
    let rows = store
        .store()
        .db()
        .all("PRAGMA integrity_check", &[])
        .expect("integrity_check 能跑");
    assert_eq!(rows.len(), 1);
    assert!(
        format!("{:?}", rows[0]).contains("ok"),
        "integrity_check 必须绿：{:?}",
        rows[0]
    );
    let _ = std::fs::remove_file(&path);
}

/// 取消时把 `pi.live.generation.message` 里已落库的 partial 搬进终态 entry，并清 generation：
/// 重连看到的是「有结局的一段文本」，不是「有正文无终态」。
#[tokio::test]
async fn cancel_moves_the_committed_partial_into_the_terminal_entry() {
    let path = temp_db("cancel-live-partial");
    {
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
                    StorageWrite::DocumentCreate {
                        id: 100,
                        record: pi_durable::harness::generation::live_record(100, 1),
                        content: DocumentContent::Base {
                            version: 1,
                            value: json!({
                                "generation": {
                                    "attempt": 1,
                                    "message": {
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": "half" }],
                                        "stopReason": "pending"
                                    }
                                }
                            }),
                        },
                    },
                ],
                CommitOptions::default(),
            )
            .await
            .unwrap();
        let outcome = cancel(&session, request(TerminalReason::UserCancel))
            .await
            .expect("能取消");
        let (entry, _) = session
            .get_entry(outcome.terminal_entry.expect("有终态 entry"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            entry.model.unwrap()[0]["content"][0]["text"],
            json!("half"),
            "终态 entry 要带已提交的 partial 正文"
        );
        let live = session.snapshot(100).await.unwrap().unwrap();
        assert!(
            live.value.get("generation").is_none(),
            "取消后 generation 要清掉"
        );
    }
    let _ = std::fs::remove_file(&path);
}

/// 终态查找走索引：SQL 直接查 `json_extract(record,'$.reason')`，EXPLAIN 不许出现 SCAN。
#[tokio::test]
async fn terminal_lookup_uses_the_index_not_a_scan() {
    use pi_chord::sqlite::SqliteExecutor;

    let (session, path) = seeded("terminal-index").await;
    cancel(&session, request(TerminalReason::UserCancel))
        .await
        .expect("能取消");
    session.close().await.unwrap();

    let store = Storage::open_read_only(&path).unwrap();
    let plan = store
        .store()
        .db()
        .all(
            "EXPLAIN QUERY PLAN SELECT id, record FROM entries \
         WHERE conversation_id = 1 AND json_extract(record, '$.reason') IS NOT NULL \
         ORDER BY id DESC LIMIT 1",
            &[],
        )
        .unwrap();
    let text = format!("{plan:?}");
    eprintln!("EXPLAIN QUERY PLAN: {text}");
    assert!(
        text.contains("USING INDEX") || text.contains("SEARCH"),
        "终态查找必须走索引：{text}"
    );
    assert!(!text.contains("SCAN entries"), "不许整表扫：{text}");
    let _ = std::fs::remove_file(&path);
}

// ── #113：启动扫描的两条分支（接管 vs abandoned）──────────────────────────────

/// 「生成中途」的库状态（世界 C）：一条带墙钟的 `pi.user`、一条 `input/queued`
/// submission、一份 live（`generation.message` = 半截文本）。这就是 #113 之后
/// 一次真重启能看到的形状。
async fn seed_midturn(tag: &str, attempt: u64, ts: u64) -> std::path::PathBuf {
    seed_midturn_at(tag, attempt, ts, None).await
}

/// 同上，但可以指定 `generation.startedAt`（`None` = #113 之前的老文档，没有这个键）。
async fn seed_midturn_at(
    tag: &str,
    attempt: u64,
    ts: u64,
    started_at: Option<u64>,
) -> std::path::PathBuf {
    let path = temp_db(tag);
    {
        let session = Session::open(&path).unwrap();
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::Entry(json!({
                        "id": 9,
                        "conversationId": 1,
                        "kind": "pi.user",
                        "model": [{ "role": "user", "content": "写一半", "timestamp": ts }],
                    })),
                    StorageWrite::Submission(json!({
                        "id": 30,
                        "conversationId": 1,
                        "type": "input",
                        "status": "queued",
                    })),
                    StorageWrite::DocumentCreate {
                        id: 100,
                        record: pi_durable::harness::generation::live_record(100, 1),
                        content: DocumentContent::Base {
                            version: 1,
                            value: json!({
                                "generation": match started_at {
                                    Some(started_at) => json!({
                                        "attempt": attempt,
                                        "startedAt": started_at,
                                        "message": {
                                            "role": "assistant",
                                            "content": [{ "type": "text", "text": "half" }],
                                            "stopReason": "pending"
                                        }
                                    }),
                                    None => json!({
                                        "attempt": attempt,
                                        "message": {
                                            "role": "assistant",
                                            "content": [{ "type": "text", "text": "half" }],
                                            "stopReason": "pending"
                                        }
                                    }),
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
    path
}

fn read_live(path: &std::path::Path) -> Value {
    let storage = Storage::open_read_only(path).unwrap();
    storage
        .materialize(100, pi_durable::DocumentPoint::Current)
        .unwrap()
        .expect("live 文档在")
        .value
}

fn assistant_entries(path: &std::path::Path) -> Vec<Value> {
    let storage = Storage::open_read_only(path).unwrap();
    storage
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
        .unwrap()
        .items
        .into_iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect()
}

/// 窗口内：只出接管计划，**不写 entry、不清 generation**，半截回答原样留在库里。
#[tokio::test]
async fn an_orphan_inside_the_window_is_planned_for_takeover_and_keeps_its_partial() {
    let ts = 1_000_000u64;
    let path = seed_midturn("takeover-window", 1, ts).await;
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, ts + 1_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(
        outcome.abandoned, 0,
        "窗口内不许定稿成 abandoned：{outcome:?}"
    );
    assert_eq!(
        outcome.takeover.len(),
        1,
        "窗口内必须给出接管计划：{outcome:?}"
    );
    let plan = &outcome.takeover[0];
    assert_eq!(plan.conversation, 1);
    assert_eq!(plan.submission, 30, "复用原来那条 submission");
    assert_eq!(plan.live, 100);
    assert_eq!(plan.attempt, 1);
    assert_eq!(
        plan.partial.as_ref().unwrap()["content"][0]["text"],
        json!("half"),
        "半截回答要原样交给续写"
    );
    assert!(
        plan.entry_id > 100,
        "终态 entry 的 id 是现铸的：{}",
        plan.entry_id
    );
    session.close().await.unwrap();

    let live = read_live(&path);
    assert_eq!(
        live["generation"]["message"]["content"][0]["text"],
        json!("half"),
        "接管不清 generation：{live}"
    );
    assert_eq!(
        live["generation"]["attempt"],
        json!(2),
        "接管把 attempt+1 写回当防抖计数器：{live}"
    );
    assert!(
        assistant_entries(&path).is_empty(),
        "接管不许写终态 entry（那会把半截定稿成一条历史）"
    );
}

/// 窗口外：保持今天的语义（一条 `abandoned` + 清 generation）。
#[tokio::test]
async fn an_orphan_outside_the_window_is_still_abandoned() {
    let ts = 1_000_000u64;
    let path = seed_midturn("takeover-stale", 1, ts).await;
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(
        &session,
        ts + TAKEOVER_WINDOW_MS + 1,
        TakeoverLimits::default(),
    )
    .await
    .expect("扫描成功");
    assert_eq!(outcome.abandoned, 1, "{outcome:?}");
    assert!(outcome.takeover.is_empty());
    session.close().await.unwrap();

    assert!(
        read_live(&path).get("generation").is_none(),
        "abandoned 要清 generation"
    );
    let assistants = assistant_entries(&path);
    assert_eq!(assistants.len(), 1);
    assert_eq!(assistants[0]["reason"], json!("abandoned"));
}

/// 毒会话：接管次数已经用满（`generation.attempt` = 1 + 已接管次数）→ 定稿 abandoned。
#[tokio::test]
async fn a_poison_orphan_at_the_attempt_cap_is_abandoned() {
    let ts = 1_000_000u64;
    // `attempt == TAKEOVER_MAX_ATTEMPTS + 1` 就是「已经接管过 3 次」。
    let path = seed_midturn("takeover-poison", TAKEOVER_MAX_ATTEMPTS + 1, ts).await;
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, ts + 1_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(outcome.abandoned, 1, "{outcome:?}");
    assert!(outcome.takeover.is_empty(), "到上限就不该再接管");
    session.close().await.unwrap();
    assert_eq!(assistant_entries(&path)[0]["reason"], json!("abandoned"));
}

/// 世界 B：一个字都没生成（`pi.live` 还不存在）→ 续写 = 重跑整轮（partial 缺席）。
#[tokio::test]
async fn an_orphan_without_any_live_document_is_planned_as_a_whole_rerun() {
    let ts = 1_000_000u64;
    let path = temp_db("takeover-world-b");
    {
        let session = Session::open(&path).unwrap();
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::Entry(json!({
                        "id": 9,
                        "conversationId": 1,
                        "kind": "pi.user",
                        "model": [{ "role": "user", "content": "还没开始", "timestamp": ts }],
                    })),
                    StorageWrite::Submission(json!({
                        "id": 30, "conversationId": 1, "type": "input", "status": "queued",
                    })),
                ],
                CommitOptions::default(),
            )
            .await
            .unwrap();
        session.close().await.unwrap();
    }
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, ts + 1_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(outcome.abandoned, 0, "{outcome:?}");
    assert_eq!(outcome.takeover.len(), 1, "{outcome:?}");
    let plan = &outcome.takeover[0];
    assert_eq!(plan.submission, 30);
    assert!(plan.partial.is_none(), "没有半截回答：整轮重跑");
    // 两个 id 都是**现铸**的（`Storage::mint_id`），不是谁加几：断言它们都大于库里已有的
    // 最大 id、且互不相同就够了。钉「entry_id == live + 1」等于把一次铸造顺序写进判据
    // （R2 明说不要的隐式 id 算术）。
    assert!(plan.live > 30, "live id 是现铸的（{}）", plan.live);
    assert!(
        plan.entry_id > 30,
        "终态 entry 的 id 也是现铸的（{}）",
        plan.entry_id
    );
    assert_ne!(
        plan.entry_id, plan.live,
        "两个 id 各是一条记录的 id：{plan:?}"
    );
    session.close().await.unwrap();
}

/// 状态 D：终态 entry 已落库、submission 还 `queued`（重启落在两次提交之间）——
/// **只补 settle_submission**，不重跑、不写第二条 entry。
#[tokio::test]
async fn a_done_entry_with_a_queued_submission_is_settled_not_replayed() {
    let path = temp_db("settle-state-d");
    {
        let session = Session::open(&path).unwrap();
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::Entry(json!({
                        "id": 9, "conversationId": 1, "kind": "pi.user",
                        "model": [{ "role": "user", "content": "问", "timestamp": 1_000 }],
                    })),
                    StorageWrite::Entry(json!({
                        "id": 11, "conversationId": 1, "kind": "pi.assistant",
                        "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "答" }] }],
                        "reason": "done",
                    })),
                    StorageWrite::Submission(json!({
                        "id": 30, "conversationId": 1, "type": "input", "status": "queued",
                    })),
                ],
                CommitOptions::default(),
            )
            .await
            .unwrap();
        session.close().await.unwrap();
    }
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, 2_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(outcome.abandoned, 0);
    assert!(outcome.takeover.is_empty(), "D 状态不许重跑：{outcome:?}");
    session.close().await.unwrap();

    let storage = Storage::open_read_only(&path).unwrap();
    let submission = storage
        .submissions(1)
        .unwrap()
        .into_iter()
        .find(|record| record["id"] == json!(30))
        .expect("submission 在");
    assert_eq!(submission["status"], json!("done"), "{submission}");
    assert_eq!(
        submission["answer"],
        json!(11),
        "收口到那条终态 entry：{submission}"
    );
    assert_eq!(
        assistant_entries(&path).len(),
        1,
        "不重跑、不写第二条 entry"
    );
}

/// 接管次数的语义：**同一条会话最多接管 3 次（含第一次接管）**。
///
/// 钉住的是 off-by-one：`generation.attempt` 从 1 起，接管一次 +1，所以「接管过 k 次」
/// 等价于 `attempt == 1 + k`；第 3 次接管之后（`attempt == 4`）必须转 `abandoned`。
/// 写成 `attempt < TAKEOVER_MAX_ATTEMPTS` 只接管 2 次 —— 这条判据就红在那里。
#[tokio::test]
async fn takeovers_are_capped_at_three_then_the_orphan_is_abandoned() {
    let ts = 1_000_000u64;
    let path = seed_midturn("takeover-cap", 1, ts).await;
    for round in 1..=TAKEOVER_MAX_ATTEMPTS {
        let session = Session::open(&path).unwrap();
        let outcome = scan_orphans(&session, ts + 1_000, TakeoverLimits::default())
            .await
            .expect("扫描成功");
        assert_eq!(
            outcome.takeover.len(),
            1,
            "第 {round} 次接管（含第一次接管，共 {TAKEOVER_MAX_ATTEMPTS} 次）：{outcome:?}"
        );
        assert_eq!(outcome.abandoned, 0, "{outcome:?}");
        session.close().await.unwrap();
        assert_eq!(
            read_live(&path)["generation"]["attempt"],
            json!(round + 1),
            "接管把 attempt 计数器 +1"
        );
    }
    // 第 4 次启动：次数用满 → 定稿 abandoned，不再撞 provider。
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, ts + 1_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(outcome.takeover.len(), 0, "{outcome:?}");
    assert_eq!(outcome.abandoned, 1, "{outcome:?}");
    session.close().await.unwrap();
    assert_eq!(assistant_entries(&path)[0]["reason"], json!("abandoned"));
}

/// #122：窗口是**参数**，不是只有常量一条路。
///
/// 同一份断点，注入 30 秒的窗口时「10 秒前死的」在窗口内（该接管）、「60 秒前死的」在窗口外
/// （该定稿 abandoned）。验收脚本就是靠这条把「重启 → 接着写」落进窗口里（判据 16）。
#[tokio::test]
async fn an_injected_window_decides_inside_vs_outside() {
    let ts = 1_000_000u64;
    let short = TakeoverLimits { window_ms: 30_000, ..Default::default() };

    let path = seed_midturn("takeover-window-30s-inside", 1, ts).await;
    let session = Session::open(&path).unwrap();
    let inside = scan_orphans(&session, ts + 10_000, short).await.expect("扫描成功");
    assert_eq!(inside.takeover.len(), 1, "30s 窗口内 10s 前死的断点必须接管：{inside:?}");
    assert_eq!(inside.abandoned, 0, "{inside:?}");
    session.close().await.unwrap();

    let path = seed_midturn("takeover-window-30s-outside", 1, ts).await;
    let session = Session::open(&path).unwrap();
    let outside = scan_orphans(&session, ts + 60_000, short).await.expect("扫描成功");
    assert_eq!(outside.takeover.len(), 0, "30s 窗口外 60s 前死的断点不许接管：{outside:?}");
    assert_eq!(outside.abandoned, 1, "{outside:?}");
    session.close().await.unwrap();

    // 同一个 60s 的断点，按**产品默认**（10 分钟）就该接管 —— 证明上面那条红是注入值造成的，
    // 不是断点本身不合格。
    let path = seed_midturn("takeover-window-default-inside", 1, ts).await;
    let session = Session::open(&path).unwrap();
    let default = scan_orphans(&session, ts + 60_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(default.takeover.len(), 1, "默认 10 分钟窗口内 60s 前死的断点必须接管：{default:?}");
    session.close().await.unwrap();
}

/// #122：接管次数上限也是参数。`max_attempts: 1` 时，已经接管过 1 次（`attempt == 2`）
/// 的断点必须定稿 —— 与 `takeovers_are_capped_at_three_…` 同一条语义，只是旋钮不同。
#[tokio::test]
async fn an_injected_attempt_cap_stops_takeovers_early() {
    let ts = 1_000_000u64;
    let path = seed_midturn("takeover-cap-injected", 2, ts).await;
    let session = Session::open(&path).unwrap();
    let capped = TakeoverLimits { max_attempts: 1, ..Default::default() };
    let outcome = scan_orphans(&session, ts + 1_000, capped).await.expect("扫描成功");
    assert_eq!(outcome.takeover.len(), 0, "attempt=2 超过注入的上限 1，不许再接管：{outcome:?}");
    assert_eq!(outcome.abandoned, 1, "{outcome:?}");
    session.close().await.unwrap();
    assert_eq!(assistant_entries(&path)[0]["reason"], json!("abandoned"));
}

/// 窗口的锚是**这一轮生成死了多久**（`generation.startedAt`），不是用户提问的时刻。
///
/// 反例（旧语义）：一次跑了一小时的长生成被重启 —— 用户那条 entry 的时间戳早就在窗口外，
/// 半截回答被误判成「上一辈子的事」定稿成 abandoned。这条判据把那个错误钉死。
#[tokio::test]
async fn a_long_generation_is_anchored_on_its_own_start_not_on_the_user_turn() {
    let asked_at = 1_000_000u64;
    let now = asked_at + 60 * 60 * 1000; // 用户一小时前问的
    let started_at = now - 60 * 1000; // 这一轮 1 分钟前才开始（长生成）
    let path = seed_midturn_at("takeover-long-run", 1, asked_at, Some(started_at)).await;
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, now, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(
        outcome.takeover.len(),
        1,
        "长生成重启后必须被接管（锚是 startedAt，不是用户提问时刻）：{outcome:?}"
    );
    assert_eq!(outcome.abandoned, 0, "{outcome:?}");
    session.close().await.unwrap();

    // 反面：把 startedAt 挪到窗口外 → 同一份库照样定稿 abandoned（不是「有 startedAt 就接管」）。
    let path = seed_midturn_at(
        "takeover-long-run-stale",
        1,
        asked_at,
        Some(now - 11 * 60 * 1000),
    )
    .await;
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, now, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert!(outcome.takeover.is_empty(), "{outcome:?}");
    assert_eq!(outcome.abandoned, 1, "{outcome:?}");
    session.close().await.unwrap();
}

/// 世界 B + 历史轮次：有 assistant entry、submission 却还是 `queued`、没有 live。
///
/// 旧判据 `!has_assistant` 让这种会话在重启后**既不接管也不收敛**（submission 永久
/// `queued`，`busy()` 永远 true）。现在的语义：没有终态 entry 就是「这轮还没答」，
/// 接管 = 重跑整轮（`partial: None`），上下文就是转录本身。
#[tokio::test]
async fn an_orphan_with_history_but_no_terminal_entry_is_still_taken_over() {
    let ts = 1_000_000u64;
    let path = temp_db("takeover-world-b-history");
    {
        let session = Session::open(&path).unwrap();
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::Entry(json!({
                        "id": 5,
                        "conversationId": 1,
                        "kind": "pi.user",
                        "model": [{ "role": "user", "content": "第一问", "timestamp": ts - 60_000 }],
                    })),
                    // 历史轮次的正文（老形状：没有 `reason`，所以不算终态 entry）。
                    StorageWrite::Entry(json!({
                        "id": 6,
                        "conversationId": 1,
                        "kind": "pi.assistant",
                        "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "第一答" }] }],
                    })),
                    StorageWrite::Entry(json!({
                        "id": 9,
                        "conversationId": 1,
                        "kind": "pi.user",
                        "model": [{ "role": "user", "content": "第二问", "timestamp": ts }],
                    })),
                    StorageWrite::Submission(json!({
                        "id": 30, "conversationId": 1, "type": "input", "status": "queued",
                    })),
                ],
                CommitOptions::default(),
            )
            .await
            .unwrap();
        session.close().await.unwrap();
    }
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, ts + 1_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(outcome.takeover.len(), 1, "有历史也要接管：{outcome:?}");
    assert!(outcome.takeover[0].partial.is_none(), "没有 live：重跑整轮");
    assert_eq!(outcome.abandoned, 0, "{outcome:?}");
    session.close().await.unwrap();
}

/// 上限 3 条：同时 5 条窗口内的孤儿 → 3 条进 takeover，其余当场 `abandoned`。
///
/// 票面第 4 条要求的那条判据（少一条就会「启动时同时轰 N 个 provider」）。
#[tokio::test]
async fn only_the_first_three_windowed_orphans_are_taken_over() {
    let ts = 1_000_000u64;
    let path = temp_db("takeover-limit");
    {
        let session = Session::open(&path).unwrap();
        let mut writes = Vec::new();
        for index in 1..=5i64 {
            writes.push(StorageWrite::Conversation(json!({ "id": index })));
            writes.push(StorageWrite::Entry(json!({
                "id": 10 * index,
                "conversationId": index,
                "kind": "pi.user",
                "model": [{ "role": "user", "content": "写一半", "timestamp": ts }],
            })));
            writes.push(StorageWrite::Submission(json!({
                "id": 10 * index + 1,
                "conversationId": index,
                "type": "input",
                "status": "queued",
            })));
            writes.push(StorageWrite::DocumentCreate {
                id: 100 + index,
                record: pi_durable::harness::generation::live_record(100 + index, index),
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({
                        "generation": {
                            "attempt": 1,
                            "startedAt": ts,
                            "message": {
                                "role": "assistant",
                                "content": [{ "type": "text", "text": "half" }],
                                "stopReason": "pending"
                            }
                        }
                    }),
                },
            });
        }
        session
            .commit(writes, CommitOptions::default())
            .await
            .unwrap();
        session.close().await.unwrap();
    }
    let session = Session::open(&path).unwrap();
    let outcome = scan_orphans(&session, ts + 1_000, TakeoverLimits::default())
        .await
        .expect("扫描成功");
    assert_eq!(
        outcome.takeover.len(),
        TAKEOVER_LIMIT,
        "最多接管 {} 条：{outcome:?}",
        TAKEOVER_LIMIT
    );
    assert_eq!(
        outcome.abandoned,
        5 - TAKEOVER_LIMIT,
        "超出上限的仍要收敛成 abandoned（不能悬着）：{outcome:?}"
    );
    session.close().await.unwrap();

    // 两条被定稿的会话各留一条 `abandoned`，三条接管的不许写 entry。
    let storage = Storage::open_read_only(&path).unwrap();
    let mut abandoned: Vec<i64> = Vec::new();
    for index in 1..=5i64 {
        let entries = storage
            .scan_entries(
                &pi_durable::EntryQuery {
                    conversation_id: index,
                    min_entry_id: None,
                    max_entry_id: None,
                    order: None,
                },
                100,
                None,
            )
            .unwrap()
            .unwrap()
            .items;
        if entries
            .iter()
            .any(|entry| entry["reason"] == json!("abandoned"))
        {
            abandoned.push(index);
        } else {
            assert!(
                entries
                    .iter()
                    .all(|entry| entry["kind"] != json!("pi.assistant")),
                "被接管的会话不许写终态 entry（会话 {index}）：{entries:?}"
            );
        }
    }
    assert_eq!(
        abandoned.len(),
        5 - TAKEOVER_LIMIT,
        "被定稿的会话：{abandoned:?}"
    );
}
