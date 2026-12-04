//! #166：`snapshot.entries` 与 `GET /v1/entries` 是**同一份投影**。
//!
//! 这两条路在真源上分别走 `render_entries_query`（SSE 首帧）与 `render_entries_page_query`
//! （分页端点）。票面第 3 条禁止路由层各算一份 —— 判据就在这一层：同一份库、同一个会话，
//! 两条路给出的条目**逐字段相等**，重连（重新开源）后也一样。
//!
//! 另外钉住 `context.startEntryId` 的口径：它只表达 reset / compaction 下界，
//! 不承载排除集合（排除只看每条 entry 的 `contextExcluded`）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use nous_sessions::snapshot;
use nous_sessions::source::{ImportedSource, SessionSource};
use pi_durable::session::commands::{
    set_context_exclusions, ContextEditAction, ContextEditRequest,
};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-166-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 会话 1：三条带 `model` 的 entry。排除命令随后追加一条 `pi.context-edit`。
async fn seed(path: &PathBuf) -> i64 {
    let session = Session::open(path).unwrap();
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    session
        .commit(
            vec![
                StorageWrite::Entry(json!({
                    "id": 10, "conversationId": 1, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "one", "timestamp": 1_700_000_000_000i64 }],
                })),
                StorageWrite::Entry(json!({
                    "id": 11, "conversationId": 1, "kind": "pi.assistant",
                    "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "two" }] }],
                })),
                StorageWrite::Entry(json!({
                    "id": 12, "conversationId": 1, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "three", "timestamp": 1_700_000_001_000i64 }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let outcome = set_context_exclusions(
        &session,
        ContextEditRequest {
            conversation: 1,
            action: ContextEditAction::Exclude,
            entry_ids: vec![11],
            request_id: "r1".to_string(),
        },
    )
    .await
    .unwrap();
    assert_ne!(outcome.entry_id, 0, "排除改变了状态，要铸一条 edit entry");
    outcome.entry_id
}

fn excluded(item: &Value) -> (bool, Option<i64>) {
    let flag = item["contextExcluded"]
        .as_bool()
        .unwrap_or_else(|| panic!("投影缺 contextExcluded：{item}"));
    let by = match &item["contextExcludedBy"] {
        Value::Null => None,
        other => Some(other.as_i64().unwrap_or_else(|| panic!("不是 id：{item}"))),
    };
    (flag, by)
}

fn entry(items: &[Value], id: i64) -> &Value {
    items
        .iter()
        .find(|item| item["id"].as_i64() == Some(id))
        .unwrap_or_else(|| panic!("投影里没有 entry {id}：{items:?}"))
}

#[tokio::test]
async fn ctx166_the_snapshot_and_the_entries_endpoint_carry_one_projection() {
    let path = temp_db("seams");
    let edit_id = seed(&path).await;

    let source = ImportedSource::open(&path).unwrap();
    let view = source.snapshot_view(1).unwrap();
    let (page, _) = source.entries_page(1, 1000, None).unwrap();

    assert_eq!(
        view.entries, page,
        "同一份库、同一个会话：snapshot.entries 与 /v1/entries 必须逐字段相等"
    );
    assert_eq!(
        excluded(entry(&view.entries, 11)),
        (true, Some(edit_id)),
        "快照这条读面也要带 contextExcluded / contextExcludedBy"
    );
    assert!(
        view.entries
            .iter()
            .any(|item| item["id"].as_i64() == Some(edit_id) && item["kind"] == json!("pi.context-edit")),
        "pi.context-edit 作为审计记录留在快照里：{:?}",
        view.entries
    );
    assert_eq!(
        excluded(entry(&view.entries, 10)),
        (false, None),
        "没被排除的 entry 是 false / null"
    );

    // `context.startEntryId` 不变成第二个排除边界：没有 reset / compaction 时仍然是 null。
    assert!(
        snapshot::context_boundary(&view.entries).is_none(),
        "只有 context-edit 时不许冒出上下文边界：{:?}",
        snapshot::context_boundary(&view.entries)
    );

    // 重连：丢掉这个源，重新开一份（新的读事务 + 新的连接）。
    drop(source);
    let reconnected = ImportedSource::open(&path).unwrap();
    let again = reconnected.snapshot_view(1).unwrap();
    assert_eq!(again.entries, view.entries, "重连后的快照投影逐字段不变");
    let (page_again, _) = reconnected.entries_page(1, 1000, None).unwrap();
    assert_eq!(page_again, again.entries, "重连后两条读面仍然同形");
}

#[tokio::test]
async fn ctx166_a_restore_is_visible_on_both_read_planes() {
    let path = temp_db("restore");
    seed(&path).await;

    let session = Session::open(&path).unwrap();
    set_context_exclusions(
        &session,
        ContextEditRequest {
            conversation: 1,
            action: ContextEditAction::Restore,
            entry_ids: vec![11],
            request_id: "r2".to_string(),
        },
    )
    .await
    .unwrap();
    drop(session);

    let source = ImportedSource::open(&path).unwrap();
    let view = source.snapshot_view(1).unwrap();
    let (page, _) = source.entries_page(1, 1000, None).unwrap();
    assert_eq!(view.entries, page, "restore 之后两条读面仍然逐字段相等");
    assert_eq!(
        excluded(entry(&view.entries, 11)),
        (false, None),
        "restore 后快照里是 false / null"
    );
}
