//! 票 #165 的判据：`pi.context-edit` 的**活动窗口 / 批量原子 / 工具组闭合**。
//!
//! #164 落的是写命令与幂等锚；本票在同一个写者临界区里补三层校验（`scan_entries` 的 fork 链
//! 口径，不是 `/v1/entries` 的 `WHERE conversation_id`）：
//!
//! 1. 目标必须在当前模型活动窗口：**最新 head ∩ 最新 1000 条 ∩ fork 可见链**；
//! 2. 边界 entry（`pi.reset` / `pi.compaction`）与无 `model` 的展示 / 控制 entry 不可作为目标；
//! 3. assistant 的 toolCall 与对应 `pi.tool-result` 必须整组选；只选一半 → 整批 400，结构化列出
//!    缺口，**不静默扩大用户选择**。
//!
//! restore 只针对当前被 omit 的活动 entry；重复 exclude 同一目标不追加冗余 edit、回执仍可重放。
//! 全部校验在**同一把写锁**里做完再提交：批量只落一个提交，失败不留半成品。
//!
//! ## 判据名带 `ctx165_` 前缀
//!
//! 库面测试一律用独立临时库，不碰 `fixtures/agent.sqlite`。
//!
//! ## 负向哨兵（2026-12-23 实测：四条变异分别让对应判据变红）
//!
//! - 去掉最新 head 收紧（`id < start` 短路）→ `ctx165_entries_before_the_latest_head_are_rejected` 红。
//! - 把 `scan_entries` 的 limit 从 `TRANSCRIPT_ENTRY_LIMIT` 放大成 10_000 →
//!   `ctx165_entries_older_than_the_latest_1000_are_rejected` 红。
//! - 把 `entry_in_conversation` 换成全局 `entry` 并放过已存在的目标 →
//!   `ctx165_entries_invisible_on_the_fork_chain_are_rejected` 红。
//! - 关掉 `gaps` 的返回 → 工具组四条（半选 / 整组 restore / 失败三不变 / 并发）全红。
//!
//! 四条同时打开时套件 6 passed / 7 failed；恢复后 13 passed。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_chord::context::Context;
use pi_chord::watch::WatchEnd;
use pi_durable::session::commands::{
    fork, set_context_exclusions, CommandError, ContextEditAction, ContextEditRequest, ForkRequest,
    ToolGroupGap,
};
use pi_durable::session::{
    CommitChange, CommitObserver, CommitOptions, CommitPublication, ObserverRegistry, Session,
};
use pi_durable::tasks::generation::active_messages;
use pi_durable::{DocumentPoint, EntryQuery, ScanOrder, Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

const CONVERSATION: i64 = 1;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-ctx165-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn user_entry(id: i64, conversation: i64, text: &str) -> StorageWrite {
    StorageWrite::Entry(json!({
        "id": id,
        "conversationId": conversation,
        "kind": "pi.user",
        "model": [{ "role": "user", "content": text, "timestamp": 1_700_000_000_000i64 }],
    }))
}

/// 三条带 `model` 的 entry（user / assistant / user），没有 head —— 活动窗口就是整个会话。
async fn seeded(tag: &str) -> (Session, PathBuf) {
    let path = temp_db(tag);
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                user_entry(10, CONVERSATION, "one"),
                StorageWrite::Entry(json!({
                    "id": 11,
                    "conversationId": CONVERSATION,
                    "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant",
                        "content": [{ "type": "text", "text": "two" }],
                        "stopReason": "stop",
                    }],
                })),
                user_entry(12, CONVERSATION, "three"),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    (session, path)
}

/// 一条 assistant toolCall + 它对应的 `pi.tool-result`（同一组），前后各一条 user。
async fn seeded_tool_group(tag: &str) -> (Session, PathBuf) {
    let path = temp_db(tag);
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                user_entry(10, CONVERSATION, "one"),
                StorageWrite::Entry(json!({
                    "id": 11,
                    "conversationId": CONVERSATION,
                    "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant",
                        "content": [
                            { "type": "toolCall", "id": "call-1", "name": "read", "arguments": {} },
                            { "type": "text", "text": "calling" },
                        ],
                        "stopReason": "toolUse",
                    }],
                })),
                StorageWrite::Entry(json!({
                    "id": 12,
                    "conversationId": CONVERSATION,
                    "kind": "pi.tool-result",
                    "model": [{
                        "role": "toolResult",
                        "toolCallId": "call-1",
                        "content": [{ "type": "text", "text": "result" }],
                    }],
                })),
                user_entry(13, CONVERSATION, "after"),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    (session, path)
}

fn request(action: ContextEditAction, ids: &[i64], request_id: &str) -> ContextEditRequest {
    ContextEditRequest {
        conversation: CONVERSATION,
        action,
        entry_ids: ids.to_vec(),
        request_id: request_id.to_string(),
    }
}

fn all_entries_in(path: &Path, conversation: i64) -> Vec<Value> {
    let storage = Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_entries(
            &EntryQuery {
                conversation_id: conversation,
                min_entry_id: None,
                max_entry_id: None,
                order: Some(ScanOrder::Ascending),
            },
            10_000,
            None,
        )
        .unwrap()
        .unwrap();
    page.items
}

fn all_entries(path: &Path) -> Vec<Value> {
    all_entries_in(path, CONVERSATION)
}

fn context_edits(entries: &[Value]) -> Vec<Value> {
    entries
        .iter()
        .filter(|entry| entry.get("kind").and_then(Value::as_str) == Some("pi.context-edit"))
        .cloned()
        .collect()
}

fn message_texts(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .map(|message| match message.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        })
        .collect()
}

fn active_texts_in(path: &Path, conversation: i64) -> Vec<String> {
    message_texts(&active_messages(&all_entries_in(path, conversation)))
}

fn active_texts(path: &Path) -> Vec<String> {
    active_texts_in(path, CONVERSATION)
}

fn submissions(path: &Path) -> Vec<Value> {
    Storage::open_read_only(path)
        .unwrap()
        .submissions(CONVERSATION)
        .unwrap()
}

/// 幂等锚文档的当前值；还没写过就是 `None`。
fn anchor_value(path: &Path) -> Option<Value> {
    let storage = Storage::open_read_only(path).unwrap();
    let address = json!({
        "kind": "qrd3wh.context-edits",
        "scope": { "kind": "session" },
    });
    let record = storage.find_document(&address, DocumentPoint::Current).unwrap()?;
    let id = record.get("id").and_then(Value::as_i64)?;
    storage
        .materialize(id, DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value)
}

fn bad_request<T>(result: Result<T, CommandError>) -> String {
    match result {
        Err(CommandError::BadRequest(message)) => message,
        Err(other) => panic!("应该是 BadRequest，实际是 {other:?}"),
        Ok(_) => panic!("应该被拒绝，实际成功了"),
    }
}

fn tool_gaps<T>(result: Result<T, CommandError>) -> Vec<ToolGroupGap> {
    match result {
        Err(CommandError::IncompleteToolGroup { gaps }) => gaps,
        Err(other) => panic!("应该是工具组不闭合，实际是 {other:?}"),
        Ok(_) => panic!("部分选择工具组不许成功"),
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<CommitPublication>>>);

impl CommitObserver for Recorder {
    fn advance(&self, publication: &CommitPublication, _: &Context) {
        self.0.lock().unwrap().push(publication.clone());
    }
    fn end(&self, _: &WatchEnd) {}
}

// ── 活动窗口：pre-head / 最新 1000 条 / fork 可见链 ────────────────────

#[tokio::test]
async fn ctx165_entries_before_the_latest_head_are_rejected() {
    let path = temp_db("pre-head");
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                user_entry(10, CONVERSATION, "one"),
                user_entry(11, CONVERSATION, "two"),
                StorageWrite::Entry(json!({
                    "id": 12,
                    "conversationId": CONVERSATION,
                    "kind": "pi.reset",
                    "head": 12,
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let before = all_entries(&path).len();

    // 负向哨兵：不按最新 head 收紧窗口，这条会成功（10 明明已被 reset 切出活动段）。
    let message = bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await,
    );
    assert!(
        message.contains("head"),
        "错误要说清是 pre-head，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before, "被拒的请求不留半成品");
}

#[tokio::test]
async fn ctx165_entries_older_than_the_latest_1000_are_rejected() {
    let path = temp_db("limit-1000");
    let session = Session::open(&path).unwrap();
    let mut writes = vec![StorageWrite::Conversation(json!({ "id": CONVERSATION }))];
    for id in 10..1015 {
        writes.push(user_entry(id, CONVERSATION, &format!("m{id}")));
    }
    session.commit(writes, CommitOptions::default()).await.unwrap();
    let before = all_entries(&path).len();

    // 负向哨兵：去掉 1000 条窗口，最老那条会成功（模型根本看不见它）。
    let message = bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await,
    );
    assert!(
        message.contains("1000"),
        "错误要说清是超窗，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before);

    // 窗口内的最新一条照常可以排除。
    let outcome =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[1014], "r2"))
            .await
            .unwrap();
    assert_eq!(outcome.entry_ids, vec![1014]);
}

#[tokio::test]
async fn ctx165_entries_invisible_on_the_fork_chain_are_rejected() {
    let (session, path) = seeded("fork-visible").await;
    // 在 11 处 fork：子会话看得见 10 / 11，看不见 fork 点之后写的 12。
    let child = fork(
        &session,
        ForkRequest {
            conversation: CONVERSATION,
            at: Some(11),
            name: None,
        },
    )
    .await
    .unwrap();
    let mut child_request = request(ContextEditAction::Exclude, &[12], "r1");
    child_request.conversation = child.id;
    let before = all_entries(&path).len();

    // 负向哨兵：校验退化成「本会话那一段存在」，12 会成功（fork 点之后写的，子会话读不到）。
    let message = bad_request(set_context_exclusions(&session, child_request).await);
    assert!(
        message.contains("12"),
        "错误要指出目标 id，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before);

    // fork 点本身左闭：子会话可以排除 11；父会话不受影响。
    let mut child_request = request(ContextEditAction::Exclude, &[11], "r2");
    child_request.conversation = child.id;
    set_context_exclusions(&session, child_request).await.unwrap();
    assert_eq!(
        active_texts_in(&path, 1),
        vec!["one", "two", "three"],
        "子会话的排除不回写父会话"
    );
    assert_eq!(active_texts_in(&path, child.id), vec!["one"]);
}

// ── 边界 / 展示 entry ────────────────────────────────────────────────

#[tokio::test]
async fn ctx165_reset_and_compaction_boundary_entries_are_rejected() {
    let reset_path = temp_db("boundary-reset");
    let reset = Session::open(&reset_path).unwrap();
    reset
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                user_entry(10, CONVERSATION, "one"),
                StorageWrite::Entry(json!({
                    "id": 11,
                    "conversationId": CONVERSATION,
                    "kind": "pi.reset",
                    "head": 11,
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let message = bad_request(
        set_context_exclusions(&reset, request(ContextEditAction::Exclude, &[11], "r1")).await,
    );
    assert!(
        message.contains("pi.reset"),
        "错误要指出边界 kind，实际：{message}"
    );

    let compaction_path = temp_db("boundary-compaction");
    let compaction = Session::open(&compaction_path).unwrap();
    compaction
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                user_entry(10, CONVERSATION, "one"),
                StorageWrite::Entry(json!({
                    "id": 11,
                    "conversationId": CONVERSATION,
                    "kind": "pi.compaction",
                    "head": 10,
                    "model": [{ "role": "user", "content": "summary" }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let message = bad_request(
        set_context_exclusions(&compaction, request(ContextEditAction::Exclude, &[11], "r2"))
            .await,
    );
    assert!(
        message.contains("pi.compaction"),
        "错误要指出边界 kind，实际：{message}"
    );
}

#[tokio::test]
async fn ctx165_display_only_entries_without_model_are_rejected() {
    let path = temp_db("display-only");
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                user_entry(10, CONVERSATION, "one"),
                StorageWrite::Entry(json!({
                    "id": 11,
                    "conversationId": CONVERSATION,
                    "kind": "pi.context-edit",
                    "edits": [],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let before = all_entries(&path).len();

    let message = bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1")).await,
    );
    assert!(
        message.contains("model"),
        "错误要说清是缺 model 的展示 / 控制 entry，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before);
}

// ── 工具组：整组选，部分选择整批 400 ─────────────────────────────────

#[tokio::test]
async fn ctx165_a_partial_tool_group_is_rejected_with_the_missing_id() {
    let (session, path) = seeded_tool_group("tool-partial").await;
    assert_eq!(
        active_texts(&path),
        vec!["one", "calling", "result", "after"]
    );
    let before = all_entries(&path).len();

    // 负向哨兵：去掉配对校验，只选 assistant 会静默落地（provider 请求里 call 没有 result）。
    let gaps = tool_gaps(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1")).await,
    );
    assert_eq!(
        gaps,
        vec![ToolGroupGap {
            call_id: "call-1".to_string(),
            selected_entry_id: 11,
            missing_entry_id: 12,
        }],
        "结构化列出缺口：选了 11，缺 12"
    );
    assert_eq!(all_entries(&path).len(), before, "整批被拒，不留半成品");

    let gaps = tool_gaps(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[12], "r2")).await,
    );
    assert_eq!(
        gaps,
        vec![ToolGroupGap {
            call_id: "call-1".to_string(),
            selected_entry_id: 12,
            missing_entry_id: 11,
        }],
        "反向也缺 11"
    );
    assert_eq!(all_entries(&path).len(), before);
    assert_eq!(
        active_texts(&path),
        vec!["one", "calling", "result", "after"],
        "引擎不得静默扩大选择"
    );
}

#[tokio::test]
async fn ctx165_a_complete_tool_group_is_excluded_as_one_edit_batch() {
    let (session, path) = seeded_tool_group("tool-complete").await;
    let before = all_entries(&path).len();

    let outcome =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[12, 11], "r1"))
            .await
            .unwrap();
    assert_eq!(outcome.entry_ids, vec![11, 12], "规范顺序仍是升序");
    assert_eq!(all_entries(&path).len(), before + 1, "整组只追加一条 entry");

    let edits = context_edits(&all_entries(&path));
    assert_eq!(
        edits[0]["edits"],
        json!([
            { "action": "omit", "target": 11 },
            { "action": "omit", "target": 12 },
        ])
    );
    assert_eq!(active_texts(&path), vec!["one", "after"]);
}

#[tokio::test]
async fn ctx165_restore_must_take_the_whole_tool_group() {
    let (session, path) = seeded_tool_group("tool-restore").await;
    set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11, 12], "r1"))
        .await
        .unwrap();
    let before = all_entries(&path).len();

    let gaps = tool_gaps(
        set_context_exclusions(&session, request(ContextEditAction::Restore, &[11], "r2")).await,
    );
    assert_eq!(
        gaps,
        vec![ToolGroupGap {
            call_id: "call-1".to_string(),
            selected_entry_id: 11,
            missing_entry_id: 12,
        }]
    );
    assert_eq!(all_entries(&path).len(), before, "半组 restore 不落");
    assert_eq!(active_texts(&path), vec!["one", "after"], "状态没被半组 restore 改动");

    set_context_exclusions(&session, request(ContextEditAction::Restore, &[11, 12], "r3"))
        .await
        .unwrap();
    assert_eq!(
        active_texts(&path),
        vec!["one", "calling", "result", "after"],
        "整组 restore 后原始 messages 回来"
    );
}

// ── restore 只针对当前被 omit 的活动 entry；重复 exclude 不追加冗余 edit ──

#[tokio::test]
async fn ctx165_restore_refuses_a_target_that_is_not_currently_excluded() {
    let (session, path) = seeded("restore-not-omitted").await;
    let before = all_entries(&path).len();

    let message = bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Restore, &[10], "r1")).await,
    );
    assert!(
        message.contains("excluded"),
        "错误要说清当前没被排除，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before);
}

#[tokio::test]
async fn ctx165_repeating_an_exclude_does_not_append_a_redundant_edit() {
    let (session, path) = seeded("repeat-exclude").await;
    let first =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    let after_first = all_entries(&path).len();
    assert_eq!(context_edits(&all_entries(&path))[0]["edits"], json!([{ "action": "omit", "target": 10 }]));

    // 同一个目标换个 requestId 再来：已经是排除态 → 不追加 edit，也不铸 entry。
    let repeat =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r2")).await.unwrap();
    assert_eq!(all_entries(&path).len(), after_first, "不追加冗余 edit");
    assert_eq!(repeat.entry_id, 0, "没有新 entry 时 entryId = 0");
    assert_eq!(repeat.entry_ids, vec![10], "回执仍回请求的规范顺序");
    assert_ne!(repeat.request_id, first.request_id);
    assert_eq!(active_texts(&path), vec!["two", "three"]);

    // 回执可重放：同一个 requestId 再打一次，逐字段相同。
    let replay =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r2")).await.unwrap();
    assert_eq!(replay, repeat);
    assert_eq!(all_entries(&path).len(), after_first);

    // 混合批次：只有真正改变状态的那条进 edits，回执仍回请求全集。
    let mixed =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10, 12], "r3")).await.unwrap();
    assert_eq!(mixed.entry_ids, vec![10, 12]);
    let edits = context_edits(&all_entries(&path));
    assert_eq!(edits.len(), 2, "r1 一条 + r3 一条（r2 没铸 entry）");
    assert_eq!(
        edits[1]["edits"],
        json!([{ "action": "omit", "target": 12 }]),
        "已排除的 10 不再重复写 omit"
    );
    assert_eq!(active_texts(&path), vec!["two"]);
}

// ── 原子性：失败不留半成品、一次批量一个提交、并发不绕过校验 ─────────

#[tokio::test]
async fn ctx165_a_failed_validation_leaves_entries_submissions_and_anchor_untouched() {
    let (session, path) = seeded_tool_group("atomic-failure").await;
    session
        .commit(
            vec![StorageWrite::Submission(json!({
                "id": 40,
                "conversationId": CONVERSATION,
                "type": "input",
                "status": "placed",
                "entry": 10,
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let before_entries = all_entries(&path).len();
    let before_submissions = submissions(&path).len();
    assert_eq!(anchor_value(&path), None, "还没成功过，锚文档不存在");

    // 半组选择 → 400；任何东西都不许动。
    tool_gaps(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1")).await,
    );
    assert_eq!(all_entries(&path).len(), before_entries);
    assert_eq!(submissions(&path).len(), before_submissions);
    assert_eq!(anchor_value(&path), None, "校验失败不许先写幂等锚");

    // 同一个 requestId 换成完整组仍然能落：证明失败没有占用锚。
    let outcome =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11, 12], "r1"))
            .await
            .unwrap();
    assert_eq!(outcome.entry_ids, vec![11, 12]);
    assert_eq!(all_entries(&path).len(), before_entries + 1);
    assert_eq!(submissions(&path).len(), before_submissions, "不产生 submission");

    // 锚里只有成功那一次。
    let anchor = anchor_value(&path).unwrap();
    assert!(anchor["requests"]["1"]["r1"]["entryId"].as_i64().is_some());
}

#[tokio::test]
async fn ctx165_a_batch_lands_as_exactly_one_commit() {
    let path = temp_db("one-commit");
    {
        let session = Session::open(&path).unwrap();
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                    user_entry(10, CONVERSATION, "one"),
                    user_entry(11, CONVERSATION, "two"),
                    user_entry(12, CONVERSATION, "three"),
                ],
                CommitOptions::default(),
            )
            .await
            .unwrap();
        session.close().await.unwrap();
    }

    let registry = ObserverRegistry::new();
    let recorder = Recorder::default();
    let _watch = registry.attach(Arc::new(recorder.clone()));
    let session = Session::with_observers(Storage::open(&path).unwrap(), registry);
    assert!(recorder.0.lock().unwrap().is_empty());

    set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10, 11, 12], "r1"))
        .await
        .unwrap();

    let publications = recorder.0.lock().unwrap();
    assert_eq!(publications.len(), 1, "批量只产生一个提交");
    let changes = &publications[0].changes;
    let entry_changes = changes
        .iter()
        .filter(|change| matches!(change, CommitChange::Entry(_)))
        .count();
    let document_changes = changes
        .iter()
        .filter(|change| matches!(change, CommitChange::Document(_)))
        .count();
    assert_eq!(entry_changes, 1, "三条目标合成一条 pi.context-edit entry");
    assert_eq!(document_changes, 1, "幂等锚与新 entry 同一批");
    let edits = changes
        .iter()
        .find_map(|change| match change {
            CommitChange::Entry(entry) => serde_json::to_value(entry).ok(),
            _ => None,
        })
        .and_then(|entry| entry.get("edits").cloned())
        .unwrap();
    assert_eq!(edits.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn ctx165_concurrent_half_group_batches_leave_no_half_product() {
    let (session, path) = seeded("concurrent").await;
    let session = Arc::new(session);
    let before = all_entries(&path).len();

    // 两个同 requestId 的请求同时进来：串行化后第二个应当按幂等锚重放，而不是各写一条。
    let (left, right) = tokio::join!(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")),
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")),
    );
    assert_eq!(left.unwrap(), right.unwrap(), "并发重放回同一份回执");
    assert_eq!(all_entries(&path).len(), before + 1, "只落一条 entry");

    // 并发下校验也不会被绕过：两条半组工具选择同时进来，都必须 400。
    let (tools, _) = seeded_tool_group("concurrent-tools").await;
    let tools = Arc::new(tools);
    let (left, right) = tokio::join!(
        set_context_exclusions(&tools, request(ContextEditAction::Exclude, &[11], "c1")),
        set_context_exclusions(&tools, request(ContextEditAction::Exclude, &[12], "c2")),
    );
    assert!(matches!(left, Err(CommandError::IncompleteToolGroup { .. })));
    assert!(matches!(right, Err(CommandError::IncompleteToolGroup { .. })));
}
