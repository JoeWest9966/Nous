//! 票 #164 的判据：`pi.context-edit` 的 durable 写命令（exclude / restore / requestId 幂等）。
//!
//! 本票只做**库面**：一条无 `model` 的 `pi.context-edit` entry + 引擎构造的 `omit` / `replace`
//! edits。活动窗口与工具组校验在 #165，读面投影在 #166，HTTP 在 #167 —— 这里不碰。
//!
//! ## 判据（票面逐条）
//!
//! 1. 单条 / 批量 omit 后 `active_messages` 不含目标 model；restore 后原始 messages 回来，
//!    latest-wins（后写的 edit 赢）。
//! 2. 每次请求只追加**一条**无 `model` 的 entry；不删历史、不记 usage。
//! 3. `requestId` 重放只落一条 entry、回执与第一次逐字段相等；跨 submission type 冲突沿用 400
//!    （文案与 `admit_locked` 一致，**两个方向**都拒：submissions 先占 / context edit 先占）。
//! 4. 空数组 / 空 requestId / 不在本会话的目标 → 明确校验错误，**且不留半成品**。
//! 5. 无 `model` 的展示 / 控制 entry 不能作为 restore 的内容来源。
//!
//! ## 负向哨兵（下面几条变异都让对应判据变红）
//!
//! - 去掉 `targets.dedup()` → `ctx164_batch_exclude_dedupes_and_uses_canonical_order` 红
//!   （`entryIds` 变 `[10, 12, 12]`）。
//! - 去掉"重放前查锚"那段 → `ctx164_the_same_request_id_…` / `…_survives_a_reopened_session`
//!   红（第二次请求又铸了一条 entry）。
//! - 把 restore 的"缺 `model`"当成空数组放过 → `ctx164_restore_refuses_a_target_without_model`
//!   红（空 `replace` 静默落地）。
//! - 把幂等锚的"按会话分桶"改成全局一个桶 → `ctx164_a_request_id_is_scoped_to_its_own_session`
//!   红（会话 2 的同名 requestId 被当成会话 1 的重放，`entryIds` 回 `[10]` 而不是 `[20]`）。
//! - 拿掉 `admit_locked` 的反向查锚（只查 submissions）→
//!   `ctx164_a_request_id_owned_by_a_context_edit_is_a_bad_request` 红（`/messages` 照常受理）。
//! - 把 `entryIds` 空的 schema 校验挪回判忙之后 →
//!   `ctx167_an_empty_entry_list_is_a_bad_request_even_while_busy` 红（变成 409）。
//!
//! 另外所有校验失败用例都断言 entry 数与"锚不存在"（下一次真请求仍能落）—— 把校验挪到写之后必红。
//!
//! 判据名带 `ctx164_` 前缀。库面测试一律用独立临时库，不碰 `fixtures/agent.sqlite`。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use pi_durable::harness::submissions::{admit, AdmissionError};
use pi_durable::session::commands::{
    set_context_exclusions, submit_message, CommandError, ContextEditAction, ContextEditRequest,
    SubmitRequest,
};
use pi_durable::session::{entries, CommitOptions, Session};
use pi_durable::tasks::generation::active_messages;
use pi_durable::types::SubmissionDraft;
use pi_durable::{DocumentContent, DocumentPoint, EntryQuery, ScanOrder, Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

const CONVERSATION: i64 = 1;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-ctx164-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 三条带 `model` 的 entry（user / assistant / user）+ 一份 `pi.usage`。**没有 head**，
/// 于是 `active_messages` 的起点就是整个会话。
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
                // 记账文档：命令不许碰它（票面「不记 usage」）。
                StorageWrite::DocumentCreate {
                    id: 30,
                    record: pi_durable::usage_ledger::usage_record(30, CONVERSATION),
                    content: DocumentContent::Base {
                        version: 1,
                        value: pi_durable::usage_ledger::initial(),
                    },
                },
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

fn all_entries_in(path: &PathBuf, conversation: i64) -> Vec<Value> {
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
    page.items
}

fn all_entries(path: &PathBuf) -> Vec<Value> {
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

fn active_texts_in(path: &PathBuf, conversation: i64) -> Vec<String> {
    message_texts(&active_messages(&all_entries_in(path, conversation)))
}

fn active_texts(path: &PathBuf) -> Vec<String> {
    active_texts_in(path, CONVERSATION)
}

fn usage_document(path: &PathBuf) -> (i64, Value) {
    let storage = Storage::open_read_only(path).unwrap();
    let address = json!({
        "kind": pi_durable::usage_ledger::USAGE_KIND,
        "scope": { "kind": "conversation", "conversationId": CONVERSATION },
    });
    let record = storage
        .find_document(&address, DocumentPoint::Current)
        .unwrap()
        .expect("usage 文档必须还在");
    let id = record["id"].as_i64().unwrap();
    let document = storage.materialize(id, DocumentPoint::Current).unwrap().unwrap();
    (document.version, document.value)
}

fn is_bad_request<T>(result: Result<T, CommandError>) -> String {
    match result {
        Err(CommandError::BadRequest(message)) => message,
        Err(other) => panic!("应该是 BadRequest，实际是 {other:?}"),
        Ok(_) => panic!("应该被拒绝，实际成功了"),
    }
}

// ── kind ─────────────────────────────────────────────────────────────

#[test]
fn ctx164_the_context_edit_kind_is_registered() {
    assert_eq!(entries::CONTEXT_EDIT.kind(), "pi.context-edit");
    let names: Vec<&str> = entries::ALL.iter().map(|kind| kind.kind()).collect();
    assert!(
        names.contains(&"pi.context-edit"),
        "新 kind 必须进 ALL，实际：{names:?}"
    );
}

// ── exclude：单条 / 批量 / 规范顺序 ──────────────────────────────────

#[tokio::test]
async fn ctx164_exclude_lands_one_entry_and_hides_the_target_from_active_messages() {
    let (session, path) = seeded("exclude-one").await;
    let before = all_entries(&path).len();
    let usage_before = usage_document(&path);

    let outcome = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1"))
        .await
        .unwrap();

    assert_eq!(outcome.request_id, "r1");
    assert_eq!(outcome.status, "done");
    assert_eq!(outcome.entry_ids, vec![11], "回执的 entryIds 是规范顺序");

    let entries = all_entries(&path);
    assert_eq!(
        entries.len(),
        before + 1,
        "一次请求只追加一条 entry（不删历史）"
    );
    let edits = context_edits(&entries);
    assert_eq!(edits.len(), 1);
    let entry = &edits[0];
    assert_eq!(entry["id"].as_i64(), Some(outcome.entry_id));
    assert!(
        entry.get("model").is_none(),
        "pi.context-edit 不许带 model：{entry}"
    );
    assert!(
        entry.get("head").is_none(),
        "pi.context-edit 不是上下文边界：{entry}"
    );
    assert_eq!(
        entry["edits"],
        json!([{ "action": "omit", "target": 11 }]),
        "exclude 落的是 omit"
    );

    assert_eq!(active_texts(&path), vec!["one", "three"], "被 exclude 的 model 不再进请求");

    let usage_after = usage_document(&path);
    assert_eq!(usage_after, usage_before, "不记 usage：值与版本都不动");
}

#[tokio::test]
async fn ctx164_batch_exclude_dedupes_and_uses_canonical_order() {
    let (session, path) = seeded("exclude-batch").await;

    // 请求顺序乱、还带重复：回执与 edits 都按升序（规范顺序）。
    let outcome =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[12, 10, 12], "r1"))
            .await
            .unwrap();
    assert_eq!(outcome.entry_ids, vec![10, 12]);

    let entries = all_entries(&path);
    let edits = context_edits(&entries);
    assert_eq!(edits.len(), 1, "批量也只追加一条 entry");
    assert_eq!(
        edits[0]["edits"],
        json!([
            { "action": "omit", "target": 10 },
            { "action": "omit", "target": 12 },
        ]),
        "重复 id 去重，顺序按升序"
    );
    assert_eq!(active_texts(&path), vec!["two"], "两条都被排除，只剩 assistant");
}

#[tokio::test]
async fn ctx164_exclude_keeps_earlier_edits_and_latest_wins() {
    let (session, path) = seeded("exclude-twice").await;

    let first =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    let second =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r2")).await.unwrap();
    assert_ne!(first.entry_id, second.entry_id);

    assert_eq!(active_texts(&path), vec!["three"], "两批 exclude 叠起来生效");
}

// ── restore：引擎读原始 model 造 replace ─────────────────────────────

#[tokio::test]
async fn ctx164_restore_rebuilds_replace_from_the_original_model() {
    let (session, path) = seeded("restore").await;
    let original = all_entries(&path)
        .into_iter()
        .find(|entry| entry["id"].as_i64() == Some(11))
        .unwrap()["model"]
        .clone();

    set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1")).await.unwrap();
    assert_eq!(active_texts(&path), vec!["one", "three"]);

    let outcome =
        set_context_exclusions(&session, request(ContextEditAction::Restore, &[11], "r2")).await.unwrap();
    let entries = all_entries(&path);
    let edits = context_edits(&entries);
    assert_eq!(edits.len(), 2);
    let restored = &edits[1];
    assert_eq!(restored["id"].as_i64(), Some(outcome.entry_id));
    assert_eq!(
        restored["edits"],
        json!([{ "action": "replace", "target": 11, "messages": original }]),
        "restore 的 messages 是引擎从目标 entry 读出来的原始 model，逐字段相同"
    );
    assert_eq!(
        active_texts(&path),
        vec!["one", "two", "three"],
        "restore 后原始 messages 回来"
    );
}

#[tokio::test]
async fn ctx164_restore_then_exclude_again_is_latest_wins() {
    let (session, path) = seeded("restore-latest").await;

    set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r1")).await.unwrap();
    set_context_exclusions(&session, request(ContextEditAction::Restore, &[11], "r2")).await.unwrap();
    assert_eq!(active_texts(&path), vec!["one", "two", "three"]);

    set_context_exclusions(&session, request(ContextEditAction::Exclude, &[11], "r3")).await.unwrap();
    assert_eq!(
        active_texts(&path),
        vec!["one", "three"],
        "后写的 omit 赢过前面的 replace（latest-wins）"
    );
}

#[tokio::test]
async fn ctx164_restore_refuses_a_target_without_model() {
    let (session, path) = seeded("restore-no-model").await;
    let first =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    let before = all_entries(&path).len();

    // 负向哨兵：把「目标没有 model」当成空数组放过，这条必红（会多出一条 entry）。
    let message = is_bad_request(
        set_context_exclusions(
            &session,
            request(ContextEditAction::Restore, &[first.entry_id], "r2"),
        )
        .await,
    );
    assert!(
        message.contains("model"),
        "错误要说清是缺 model，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before, "被拒的请求不留半成品");
    assert_eq!(active_texts(&path), vec!["two", "three"], "上下文没被空 replace 改掉");
}

// ── requestId 幂等 ──────────────────────────────────────────────────

#[tokio::test]
async fn ctx164_the_same_request_id_lands_one_entry_and_replays_the_first_receipt() {
    let (session, path) = seeded("replay").await;

    let first =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    let before = all_entries(&path).len();

    // 负向哨兵：第二次换了目标、换了动作。没有查重就会多一条 entry，且 "two" 消失。
    let replay =
        set_context_exclusions(&session, request(ContextEditAction::Restore, &[11], "r1")).await.unwrap();
    assert_eq!(replay, first, "重放原样返回第一次回执");
    assert_eq!(all_entries(&path).len(), before, "重放不新增 entry");
    assert_eq!(
        active_texts(&path),
        vec!["two", "three"],
        "第二次请求的内容不许生效（它只是重放）"
    );
}

#[tokio::test]
async fn ctx164_a_request_id_is_scoped_to_its_own_session() {
    let (session, path) = seeded("anchor-scope").await;
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 20,
                    "conversationId": 2,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "other", "timestamp": 1 }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    // 负向哨兵：锚如果不按会话分桶，第二次会被当成重放，回执指向会话 1 的 entry。
    let first =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    let mut other = request(ContextEditAction::Exclude, &[20], "r1");
    other.conversation = 2;
    let second = set_context_exclusions(&session, other).await.unwrap();

    assert_eq!(first.entry_ids, vec![10]);
    assert_eq!(second.entry_ids, vec![20], "另一个会话的同名 requestId 是独立请求");
    assert_ne!(first.entry_id, second.entry_id);

    assert_eq!(active_texts_in(&path, 2), Vec::<String>::new(), "会话 2 的唯一一条被排除");
    assert_eq!(active_texts(&path), vec!["two", "three"], "会话 1 的遮罩不受影响");
}

#[tokio::test]
async fn ctx164_the_receipt_survives_a_reopened_session() {
    let (session, path) = seeded("replay-reopen").await;
    let first =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    let before = all_entries(&path).len();
    drop(session);

    let session = Session::open(&path).unwrap();
    let replay =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    assert_eq!(replay, first, "幂等锚落库，重启后仍能重放");
    assert_eq!(all_entries(&path).len(), before);
}

#[tokio::test]
async fn ctx164_a_request_id_owned_by_another_submission_type_is_a_bad_request() {
    let (session, path) = seeded("cross-type").await;
    submit_message(
        &session,
        SubmitRequest {
            conversation: CONVERSATION,
            content: json!("hello"),
            request_id: Some("r1".to_string()),
        },
        &pi_durable::actor::Actor::system("ctx164"),
        1_700_000_000_000,
    )
    .await
    .unwrap();
    let before = all_entries(&path).len();

    let message = is_bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await,
    );
    assert!(
        message.contains("already identifies a submission of type input"),
        "沿用 admit 的跨 type 冲突文案，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before, "冲突不留半成品");
}

#[tokio::test]
async fn ctx164_a_request_id_owned_by_a_context_edit_is_a_bad_request() {
    let (session, path) = seeded("cross-type-reverse").await;
    set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1"))
        .await
        .unwrap();
    let before = all_entries(&path).len();

    // 反方向：先占了 context-edit 的锚，`/messages` 的准入也必须拒（`wire.md` 的
    // 「与 POST /messages 共用同一个名字空间」是双向的）。
    let message = is_bad_request(
        submit_message(
            &session,
            SubmitRequest {
                conversation: CONVERSATION,
                content: json!("hello"),
                request_id: Some("r1".to_string()),
            },
            &pi_durable::actor::Actor::system("ctx164"),
            1_700_000_000_000,
        )
        .await,
    );
    assert!(
        message.contains("already identifies a submission of type context-edit"),
        "反方向也沿用同一句跨 type 冲突文案，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before, "冲突不留半成品");

    // `/messages` 走的是 `admit` 那条准入，不是 `submit_message`；两边都查同一个锚。
    let admitted = admit(
        &session,
        CONVERSATION,
        &SubmissionDraft::Input {
            content: json!("hello"),
            when_busy: None,
            when_idle: None,
            on_abort: None,
            entry: None,
            request_id: Some("r1".to_string()),
            notify: None,
        },
        1_700_000_000_000,
    )
    .await;
    match admitted {
        Err(AdmissionError::BadRequest(message)) => assert!(
            message.contains("already identifies a submission of type context-edit"),
            "admit 也沿用同一句跨 type 冲突文案，实际：{message}"
        ),
        other => panic!("admit 应该拒绝，实际：{other:?}"),
    }
    assert_eq!(all_entries(&path).len(), before, "冲突不留半成品");
}

// ── 校验：空数组 / 空 requestId / 非法目标 ───────────────────────────

#[tokio::test]
async fn ctx164_an_empty_entry_list_is_a_bad_request_and_leaves_no_anchor() {
    let (session, path) = seeded("empty").await;
    let before = all_entries(&path).len();

    let message =
        is_bad_request(set_context_exclusions(&session, request(ContextEditAction::Exclude, &[], "r1")).await);
    assert!(
        message.contains("entryIds"),
        "错误要明确指出 entryIds，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before);

    // 负向哨兵：失败如果先写了锚，这条同 requestId 的真请求会被「重放」成空回执（也必红）。
    let real =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await.unwrap();
    assert_eq!(real.entry_ids, vec![10]);
    assert_eq!(active_texts(&path), vec!["two", "three"]);
}

#[tokio::test]
async fn ctx164_a_blank_request_id_is_a_bad_request() {
    let (session, _path) = seeded("blank-request").await;
    let message = is_bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "   ")).await,
    );
    assert!(
        message.contains("requestId"),
        "错误要指出 requestId，实际：{message}"
    );
}

#[tokio::test]
async fn ctx164_targets_outside_the_session_are_bad_requests() {
    let (session, path) = seeded("foreign").await;
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 20,
                    "conversationId": 2,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "other", "timestamp": 1 }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let before = all_entries(&path).len();

    // 别的会话的 entry
    let message = is_bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[20], "r1")).await,
    );
    assert!(message.contains("20"), "错误要指出目标 id，实际：{message}");

    // 根本不存在的 entry
    let message = is_bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[999], "r2")).await,
    );
    assert!(message.contains("999"), "错误要指出目标 id，实际：{message}");

    assert_eq!(all_entries(&path).len(), before, "被拒的请求不留半成品");
}

#[tokio::test]
async fn ctx164_a_missing_session_is_not_found() {
    let (session, _path) = seeded("no-session").await;
    let mut request = request(ContextEditAction::Exclude, &[10], "r1");
    request.conversation = 404;
    match set_context_exclusions(&session, request).await {
        Err(CommandError::NotFound(message)) => assert!(message.contains("404")),
        Err(other) => panic!("会话不存在必须是 NotFound，实际是 {other:?}"),
        Ok(_) => panic!("会话不存在不许成功"),
    }
}

// ── 与读面同源的最小证据：edits 能被 storage 原样读回 ────────────────

#[tokio::test]
async fn ctx164_the_edit_entry_round_trips_through_storage() {
    let (session, path) = seeded("roundtrip").await;
    let outcome =
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[12, 10], "r1")).await.unwrap();

    let storage = Storage::open_read_only(&path).unwrap();
    let (record, _) = storage
        .entry_in_conversation(CONVERSATION, outcome.entry_id)
        .unwrap()
        .expect("entry 必须在库里");
    assert_eq!(record["kind"], json!("pi.context-edit"));
    assert_eq!(
        record["edits"],
        json!([
            { "action": "omit", "target": 10 },
            { "action": "omit", "target": 12 },
        ])
    );
    // 不同源：读面用的 entry 查询与点查给出同一条记录。
    let listed = all_entries(&path)
        .into_iter()
        .find(|entry| entry["id"] == json!(outcome.entry_id))
        .unwrap();
    assert_eq!(listed, record);
    // 类型面也认：generation 的 `entries_in` 走 `EntryRecord` 反序列化，edits 形状必须过。
    let typed: pi_durable::types::EntryRecord = serde_json::from_value(record.clone()).unwrap();
    assert!(entries::CONTEXT_EDIT.is(&typed));
    assert_eq!(typed.edits.unwrap().len(), 2);
}

// ── #167：忙时 409，不排队 ──────────────────────────────────────────
//
// 口径是 `pi.live.run` 非 null（与 `submissions::admit` 同一句判定），不是「有非 terminal
// task」——那是 fork 的口径。命令在**写锁里**判，所以判完到提交之间没有缝隙。

/// 让会话「忙」：按地址建一份 `pi.live`，`run` 指向一条活任务。
async fn make_busy(session: &Session) {
    let live_id = session.mint_id().await.unwrap();
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: live_id,
                record: pi_durable::harness::generation::live_record(live_id, CONVERSATION),
                content: DocumentContent::Base {
                    version: 0,
                    value: json!({ "run": { "taskId": 70, "inputs": [], "turns": 1 } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
}

/// 一轮收尾：`run` 置空（其余键不动），会话回到空闲。
async fn make_idle(session: &Session, path: &PathBuf) {
    let storage = Storage::open_read_only(path).unwrap();
    let address = json!({
        "kind": pi_durable::harness::generation::LIVE_KIND,
        "scope": { "kind": "conversation", "conversationId": CONVERSATION },
    });
    let record = storage
        .find_document(&address, DocumentPoint::Current)
        .unwrap()
        .expect("忙场景已经建过 pi.live");
    let live_id = record["id"].as_i64().unwrap();
    drop(storage);
    session
        .commit(
            vec![StorageWrite::DocumentChange {
                id: live_id,
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({ "run": Value::Null }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn ctx167_a_busy_session_refuses_the_edit_and_leaves_no_anchor() {
    let (session, path) = seeded("busy").await;
    make_busy(&session).await;
    let before = all_entries(&path).len();

    match set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1")).await {
        Err(CommandError::Conflict(message)) => assert!(
            message.contains("busy"),
            "409 的原因要说清是忙，实际：{message}"
        ),
        Err(other) => panic!("忙时必须是 Conflict（409），实际是 {other:?}"),
        Ok(_) => panic!("忙时不许排队落地：context edit 首版就是 409"),
    }
    assert_eq!(all_entries(&path).len(), before, "被拒的请求不留半成品");

    // 负向哨兵：忙时的拒绝如果先写了锚，会话空下来之后这条同 requestId 的真请求会被
    // 「重放」成空回执（entryIds 也会是旧的），这条断言必红。
    make_idle(&session, &path).await;
    let after_idle = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1"))
        .await
        .unwrap();
    assert_eq!(after_idle.entry_ids, vec![10]);
    assert_ne!(after_idle.entry_id, 0, "空下来之后这条真请求必须落 entry");
    assert_eq!(active_texts(&path), vec!["two", "three"], "10 被排除");
}

#[tokio::test]
async fn ctx167_a_replay_is_answered_even_while_the_session_is_busy() {
    let (session, path) = seeded("busy-replay").await;
    let first = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1"))
        .await
        .unwrap();
    make_busy(&session).await;
    let entries_after_first = all_entries(&path).len();

    // 重放 = 原样回第一次的回执。**重放先于判忙**：否则一次已成功的写会被网络重试
    // 换成 409，客户端只能无限重试。
    let replay = set_context_exclusions(&session, request(ContextEditAction::Exclude, &[10], "r1"))
        .await
        .unwrap();
    assert_eq!(replay, first, "重放逐字段等于第一次回执");
    assert_eq!(all_entries(&path).len(), entries_after_first, "重放不新增 entry");
}

#[tokio::test]
async fn ctx167_an_empty_entry_list_is_a_bad_request_even_while_busy() {
    let (session, path) = seeded("busy-empty").await;
    make_busy(&session).await;
    let before = all_entries(&path).len();

    // body 的纯 schema 错误先于判忙：忙不改变「这个请求本身不合法」的事实。
    let message = is_bad_request(
        set_context_exclusions(&session, request(ContextEditAction::Exclude, &[], "r1")).await,
    );
    assert!(
        message.contains("entryIds"),
        "空数组必须说清是 entryIds，实际：{message}"
    );
    assert_eq!(all_entries(&path).len(), before, "被拒的请求不留半成品");
}
