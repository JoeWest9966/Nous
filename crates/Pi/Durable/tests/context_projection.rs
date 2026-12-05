//! 票 #166 的判据：entry 投影里的 `contextExcluded` / `contextExcludedBy`。
//!
//! ## 判据（票面逐条）
//!
//! 1. omit 后目标 entry 是 `true` + 那条 `pi.context-edit` 的 id；restore 后是 `false` / `null`。
//! 2. 同 target 多条 edit 时只有**最新**一条决定投影（latest-wins，两个方向都测）。
//! 3. `/v1/entries` 的投影与 `snapshot.entries` 的投影**逐字段一致** —— 两条路都走
//!    `storage/sessions.rs::entry_item`；这里钉「导出版 / 直查版 / 分页版」三面同形，
//!    并且**分页不裁剪投影**（有效 edit 表来自整条会话，不是这一页）。
//! 4. `pi.context-edit` 自身作为审计记录留在 entries 里，自身永远不会被排除。
//! 5. fork：子会话的 edit 不回写父会话（不泄漏）；父会话的行不在子会话的读面里，
//!    投影也不替它编一份（与 durable 的 `active_messages` 各说各的读面）。
//! 6. 重连（重新开库）后投影不变：它不是内存态，是从库里现算的。
//!
//! 判据名带 `ctx166_` 前缀。库面测试一律用独立临时库，不碰 `fixtures/agent.sqlite`。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pi_durable::session::commands::{
    fork, set_context_exclusions, ContextEditAction, ContextEditRequest, ForkRequest,
};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::storage::import::ImportedStore;
use pi_durable::storage::sessions::{
    render_entries, render_entries_page_query, render_entries_query,
};
use pi_durable::tasks::generation::active_messages;
use pi_durable::{
    EntryQuery, LocalDatabase, ScanOrder, SqliteSchema, Storage, StorageWrite,
};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

const CONVERSATION: i64 = 1;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-ctx166-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 三条带 `model` 的 entry（user / assistant / user），没有 `head`。
async fn seeded(tag: &str) -> (Session, PathBuf) {
    let path = temp_db(tag);
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": CONVERSATION }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session
        .commit(
            vec![
                StorageWrite::Entry(json!({
                    "id": 10,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "one", "timestamp": 1_700_000_000_000i64 }],
                })),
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
                StorageWrite::Entry(json!({
                    "id": 12,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "three", "timestamp": 1_700_000_001_000i64 }],
                })),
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

/// `/v1/entries` 与 `snapshot.entries` 共用的那条直查投影（新的在前）。
fn projection(path: &Path, conversation: i64) -> Vec<Value> {
    let db = LocalDatabase::open_read_only(path).unwrap();
    render_entries_query(&db, &SqliteSchema::unprefixed(), conversation).unwrap()
}

fn item(items: &[Value], id: i64) -> &Value {
    items
        .iter()
        .find(|item| item["id"].as_i64() == Some(id))
        .unwrap_or_else(|| panic!("投影里没有 entry {id}：{items:?}"))
}

fn excluded(item: &Value) -> (bool, Option<i64>) {
    let excluded = item
        .get("contextExcluded")
        .unwrap_or_else(|| panic!("缺 contextExcluded：{item}"))
        .as_bool()
        .unwrap_or_else(|| panic!("contextExcluded 不是布尔：{item}"));
    let by = match item
        .get("contextExcludedBy")
        .unwrap_or_else(|| panic!("缺 contextExcludedBy：{item}"))
    {
        Value::Null => None,
        other => Some(
            other
                .as_i64()
                .unwrap_or_else(|| panic!("contextExcludedBy 不是 id 或 null：{item}")),
        ),
    };
    (excluded, by)
}

// ── 1. omit / restore 的投影 ─────────────────────────────────────────

#[tokio::test]
async fn ctx166_an_omit_marks_its_target_with_the_editing_entry_id() {
    let (session, path) = seeded("omit").await;
    let outcome = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1"))
        .await
        .unwrap();
    assert_ne!(outcome.entry_id, 0, "exclude 改变了状态，要铸 entry");

    let items = projection(&path, CONVERSATION);
    assert_eq!(excluded(item(&items, 11)), (true, Some(outcome.entry_id)), "omit 的目标是 true + 那条 edit 的 id");
    for untouched in [10, 12] {
        assert_eq!(
            excluded(item(&items, untouched)),
            (false, None),
            "没被 omit 的 entry 也必须有这两个键，值是 false / null"
        );
    }

    // 审计记录本身留在 entries 里，而且它自己不是排除目标。
    let edit = item(&items, outcome.entry_id);
    assert_eq!(edit["kind"], json!("pi.context-edit"));
    assert_eq!(edit["text"], json!(""), "pi.context-edit 没有 model，正文是空串");
    assert_eq!(excluded(edit), (false, None), "edit entry 自己不会被排除");
}

#[tokio::test]
async fn ctx166_restore_turns_the_projection_back_off() {
    let (session, path) = seeded("restore").await;
    let omit = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1"))
        .await
        .unwrap();
    assert_eq!(
        excluded(item(&projection(&path, CONVERSATION), 11)),
        (true, Some(omit.entry_id))
    );

    let restore = set_context_exclusions(&session, request(ContextEditAction::Restore, &[11], "r2"))
        .await
        .unwrap();
    let items = projection(&path, CONVERSATION);
    assert_eq!(
        excluded(item(&items, 11)),
        (false, None),
        "restore 之后是 false / null —— 不是「删掉键」"
    );
    // 两条 edit 都还在（审计可见），投影只认最新那条。
    assert_eq!(item(&items, omit.entry_id)["kind"], json!("pi.context-edit"));
    assert_eq!(item(&items, restore.entry_id)["kind"], json!("pi.context-edit"));
}

// ── 2. latest-wins ──────────────────────────────────────────────────

#[tokio::test]
async fn ctx166_the_latest_edit_for_a_target_decides_the_projection() {
    let path = temp_db("latest");
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::Entry(json!({
                    "id": 10, "conversationId": CONVERSATION, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "one" }],
                })),
                StorageWrite::Entry(json!({
                    "id": 11, "conversationId": CONVERSATION, "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "content": "two" }],
                })),
                // 两条 omit 打同一个 target（写命令会去重，但库面允许历史里叠着）：
                // 投影只能认**后一条**的 id。
                StorageWrite::Entry(json!({
                    "id": 20, "conversationId": CONVERSATION, "kind": "pi.context-edit",
                    "edits": [{ "action": "omit", "target": 11 }],
                })),
                StorageWrite::Entry(json!({
                    "id": 21, "conversationId": CONVERSATION, "kind": "pi.context-edit",
                    "edits": [{ "action": "omit", "target": 11 }],
                })),
                StorageWrite::Entry(json!({
                    "id": 22, "conversationId": CONVERSATION, "kind": "pi.context-edit",
                    "edits": [{ "action": "replace", "target": 10,
                                "messages": [{ "role": "user", "content": "one" }] }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let items = projection(&path, CONVERSATION);
    assert_eq!(
        excluded(item(&items, 11)),
        (true, Some(21)),
        "同一 target 的两条 omit，只有最新那条（21）决定 contextExcludedBy"
    );
    assert_eq!(
        excluded(item(&items, 10)),
        (false, None),
        "replace（restore 的写法）不是排除"
    );

    // 反向：再加一条 replace 收掉 11 → 立刻变 false / null。
    session
        .commit(
            vec![StorageWrite::Entry(json!({
                "id": 23, "conversationId": CONVERSATION, "kind": "pi.context-edit",
                "edits": [{ "action": "replace", "target": 11,
                            "messages": [{ "role": "assistant", "content": "two" }] }],
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        excluded(item(&projection(&path, CONVERSATION), 11)),
        (false, None),
        "最新的 replace 让投影回到未排除"
    );
}

// ── 2b. 投影与 durable 同一套 latest-wins（不看 kind） ────────────────

#[tokio::test]
async fn ctx166_edits_on_any_entry_count_not_just_pi_context_edit() {
    let path = temp_db("kind-agnostic");
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::Entry(json!({
                    "id": 10, "conversationId": CONVERSATION, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "one" }],
                })),
                StorageWrite::Entry(json!({
                    "id": 11, "conversationId": CONVERSATION, "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "content": "two" }],
                })),
                // `edits` 不只有 `pi.context-edit` 能带：引擎的 latest-wins 认字段不认 kind，
                // 所以投影也不许比它窄（否则两边对「模型看见什么」说两套话）。
                StorageWrite::Entry(json!({
                    "id": 20, "conversationId": CONVERSATION, "kind": "app.note",
                    "edits": [{ "action": "omit", "target": 11 }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let items = projection(&path, CONVERSATION);
    assert_eq!(
        excluded(item(&items, 11)),
        (true, Some(20)),
        "带 edits 的 entry 就够，不要求 kind 是 pi.context-edit"
    );
    assert_eq!(
        active_texts(&path, CONVERSATION),
        vec!["one"],
        "durable 侧同样把 two 拿掉了：投影与它说同一件事"
    );
}

// ── 3. 三条读面同形 + 分页不裁剪投影 ────────────────────────────────

#[tokio::test]
async fn ctx166_every_read_plane_projects_the_same_item() {
    let (session, path) = seeded("planes").await;
    let outcome = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1"))
        .await
        .unwrap();

    let db = LocalDatabase::open_read_only(&path).unwrap();
    let schema = SqliteSchema::unprefixed();
    let queried = render_entries_query(&db, &schema, CONVERSATION).unwrap();
    let (paged, _) = render_entries_page_query(&db, &schema, CONVERSATION, 1000, None).unwrap();
    let exported = render_entries(&ImportedStore::read(&path).unwrap(), CONVERSATION).unwrap();

    assert_eq!(paged, queried, "分页版与整段版逐字段一致（/v1/entries vs snapshot.entries）");
    assert_eq!(exported, queried, "导出版与直查版逐字段一致（导入器不能少这两个字段）");
    assert_eq!(excluded(item(&queried, 11)), (true, Some(outcome.entry_id)));
}

#[tokio::test]
async fn ctx166_a_page_that_only_holds_the_target_still_knows_it_is_excluded() {
    let (session, path) = seeded("page-target").await;
    let outcome = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1"))
        .await
        .unwrap();

    let db = LocalDatabase::open_read_only(&path).unwrap();
    let schema = SqliteSchema::unprefixed();
    // 一页只装一条：有效 edit 表必须来自**整条会话**，不是这一页碰巧读到的行。
    let (mut cursor, mut seen) = (None, Vec::new());
    for _ in 0..8 {
        let (page, next) = render_entries_page_query(&db, &schema, CONVERSATION, 1, cursor.as_ref())
            .unwrap();
        let Some(first) = page.first() else { break };
        seen.push(first["id"].as_i64().unwrap());
        if first["id"].as_i64() == Some(11) {
            assert_eq!(
                excluded(first),
                (true, Some(outcome.entry_id)),
                "只装目标那一条的页也必须带上投影：{first}"
            );
        }
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    assert!(seen.contains(&11), "翻页必须能翻到目标：{seen:?}");
}

// ── 4. 重连 ─────────────────────────────────────────────────────────

#[tokio::test]
async fn ctx166_a_reconnect_reads_the_same_projection() {
    let (session, path) = seeded("reconnect").await;
    let outcome = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1"))
        .await
        .unwrap();
    let before = projection(&path, CONVERSATION);
    drop(session);

    // 重连 = 丢掉一切内存态，重新开库读（快照恢复走的就是这条）。
    let reopened = Session::open(&path).unwrap();
    let after = projection(&path, CONVERSATION);
    assert_eq!(after, before, "重连后投影逐字段不变");
    assert_eq!(excluded(item(&after, 11)), (true, Some(outcome.entry_id)));

    // 重连后再写一次：投影跟着最新一条走，不是缓存里那份。
    reopened
        .commit(
            vec![StorageWrite::Entry(json!({
                "id": 30, "conversationId": CONVERSATION, "kind": "pi.user",
                "model": [{ "role": "user", "content": "after reconnect" }],
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let grown = projection(&path, CONVERSATION);
    assert_eq!(item(&grown, 30)["text"], json!("after reconnect"));
    assert_eq!(
        excluded(item(&grown, 11)),
        (true, Some(outcome.entry_id)),
        "新写入不改变已有的排除投影"
    );
}

// ── 5. fork：继承 / 不泄漏 ──────────────────────────────────────────

#[tokio::test]
async fn ctx166_a_forked_child_inherits_the_exclusion_without_leaking_its_own_edits() {
    let (session, path) = seeded("fork").await;
    let parent_omit =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1"))
            .await
            .unwrap();
    // fork 点在 edit 之后 → 子会话的 durable 链包含这条 edit：排除被**继承**。
    let forked = fork(
        &session,
        ForkRequest {
            conversation: CONVERSATION,
            at: Some(parent_omit.entry_id),
            name: None,
        },
    )
    .await
    .unwrap();
    let child = forked.id;

    assert_eq!(
        active_texts(&path, child),
        vec!["one", "three"],
        "子会话的 durable 链继承了父会话的 omit（模型看不见 two）"
    );
    // 子会话的读面只有它自己的行（fork 祖先不在 `WHERE conversation_id = ?` 里，现状不动）。
    assert!(
        projection(&path, child).is_empty(),
        "子会话还没有自己的 entry，投影不许把父会话说过的行借过来"
    );

    // 子会话 restore 一条**父会话**的行（它在子会话的活动窗口里，且确实处于 omit）。
    let child_restore = set_context_exclusions(
        &session,
        ContextEditRequest {
            conversation: child,
            action: ContextEditAction::Restore,
            entry_ids: vec![11],
            request_id: "c1".to_string(),
        },
    )
    .await
    .unwrap();
    assert_ne!(child_restore.entry_id, 0, "子会话的 restore 要铸自己的 edit entry");

    assert_eq!(
        active_texts(&path, child),
        vec!["one", "two", "three"],
        "子会话的 restore 只改子会话链"
    );
    assert_eq!(
        active_texts(&path, CONVERSATION),
        vec!["one", "three"],
        "子会话的 edit 不回写父会话的 durable 链"
    );

    let parent_items = projection(&path, CONVERSATION);
    assert_eq!(
        excluded(item(&parent_items, 11)),
        (true, Some(parent_omit.entry_id)),
        "父会话的投影仍归父会话的那条 edit（不泄漏）"
    );
    assert!(
        parent_items
            .iter()
            .all(|item| item["id"].as_i64() != Some(child_restore.entry_id)),
        "子会话的 entry 不在父会话的读面里"
    );

    let child_items = projection(&path, child);
    assert_eq!(
        child_items
            .iter()
            .map(|item| item["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![child_restore.entry_id],
        "子会话只投影自己的行：{child_items:?}"
    );
}

/// durable 侧的活动上下文（fork 链），用来对照投影说的是不是同一件事。
fn active_texts(path: &Path, conversation: i64) -> Vec<String> {
    let storage = Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_entries(
            &EntryQuery {
                conversation_id: conversation,
                min_entry_id: None,
                max_entry_id: None,
                order: Some(ScanOrder::Ascending),
            },
            1000,
            None,
        )
        .unwrap()
        .unwrap();
    active_messages(&page.items)
        .iter()
        .map(|message| match message.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        })
        .collect()
}
