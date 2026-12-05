//! 票 #161 阶段 4（p4a）：`pi.codemode.store` 的**跨 fork / rewind 可见性矩阵**（存储层）。
//!
//! 票 §5 给 store 定的语义是 conversation scope + `history:"rewindable"` + `fork:"asOf"`。
//! 本文件只钉存储层能证明的事实（没有脚本、没有宿主）：
//!
//! 1. **rewind**：`materialize(At(seq))` 读旧值，`Current` 读最新值（不把当前值冒充过去）；
//! 2. **fork-asOf**：在 entry E 处 fork，子会话拿到 E 那次提交处的 store —— 不是父的当前值，
//!    也**读不到 fork 点之后**父写的值；
//! 3. **单向**：父/子各自写自己的 store，互不泄漏（同一份 store 不会变成两条会话共享的表）；
//! 4. **负向哨兵**：`history:"latest"` 的文档声明 `fork:"asOf"` 必须被拒（asOf 要求 rewindable），
//!    否则 store 的 fork 语义就是靠「碰巧有历史」成立的。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use pi_durable::session::commands::{fork, ForkRequest};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{DocumentContent, DocumentPoint, Storage, StorageWrite};
use nous_sessions::codemode::docs;
use serde_json::{json, Value};

const CONVERSATION: i64 = 2;

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-c161store-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn entry(id: i64, conversation: i64, text: &str) -> StorageWrite {
    StorageWrite::Entry(json!({
        "id": id,
        "conversationId": conversation,
        "kind": "pi.user",
        "model": [{ "role": "user", "content": text, "timestamp": 1 }],
    }))
}

/// 一份文档在某条会话作用域下的当前记录 + 值。
fn conversation_doc(storage: &Storage, kind: &str, conversation: i64) -> (Value, Value) {
    let record = storage
        .find_document(
            &json!({
                "kind": kind,
                "scope": { "kind": "conversation", "conversationId": conversation },
            }),
            DocumentPoint::Current,
        )
        .expect("按地址找文档")
        .unwrap_or_else(|| panic!("{kind} 不在会话 {conversation} 的库里"));
    let id = record["id"].as_i64().expect("文档 id");
    let doc = storage
        .materialize(id, DocumentPoint::Current)
        .expect("物化")
        .expect("文档可物化");
    (record, doc.value)
}

fn store_values(storage: &Storage, conversation: i64) -> Value {
    conversation_doc(storage, docs::STORE_KIND, conversation).1["values"].clone()
}

fn seq_of(storage: &Storage, entry_id: i64) -> i64 {
    storage.entry(entry_id).expect("读 entry").expect("entry 在库").1
}

#[tokio::test]
async fn c161_store_rewind_reads_the_old_value_and_fork_as_of_stops_at_the_fork_point() {
    let path = temp_db("store-fork");
    let session = Arc::new(Session::open(&path).expect("打开库"));
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": CONVERSATION }))],
            CommitOptions::default(),
        )
        .await
        .expect("建会话");

    // 第一版 store：{ level: 1 }。
    let store_id = session.mint_id().await.expect("铸 store id");
    session
        .commit(
            vec![
                docs::store_create_with(store_id, CONVERSATION, &json!({ "level": 1 })),
                entry(101, CONVERSATION, "before the first write"),
            ],
            CommitOptions::default(),
        )
        .await
        .expect("建 store");
    let fork_entry = 102;
    // 第二版：{ level: 2 }（fork 点之前的最后一次写）。
    session
        .commit(
            vec![
                StorageWrite::DocumentChange {
                    id: store_id,
                    content: DocumentContent::Base {
                        version: 2,
                        value: json!({ "version": 1, "values": { "level": 2 } }),
                    },
                },
                entry(fork_entry, CONVERSATION, "fork here"),
            ],
            CommitOptions::default(),
        )
        .await
        .expect("第二版 store");
    // 第三版：fork 点**之后**父会话又写了一版。
    let later_entry = 103;
    session
        .commit(
            vec![
                StorageWrite::DocumentChange {
                    id: store_id,
                    content: DocumentContent::Base {
                        version: 3,
                        value: json!({ "version": 1, "values": { "level": 3, "afterFork": true } }),
                    },
                },
                entry(later_entry, CONVERSATION, "after the fork point"),
            ],
            CommitOptions::default(),
        )
        .await
        .expect("第三版 store");

    let storage = Storage::open_read_only(&path).expect("只读打开");
    let (record, current) = conversation_doc(&storage, docs::STORE_KIND, CONVERSATION);
    assert_eq!(record["history"], json!("rewindable"), "store 必须保留 as-of 历史");
    assert_eq!(record["fork"], json!("asOf"), "store 按 fork 点的值分叉");
    assert_eq!(current["values"], json!({ "level": 3, "afterFork": true }));

    // ① rewind：第 2 版提交处的旧值仍读得到。
    let second = storage
        .materialize(store_id, DocumentPoint::At(seq_of(&storage, fork_entry)))
        .expect("as-of 读")
        .expect("第 2 版在世");
    assert_eq!(second.value["values"], json!({ "level": 2 }));
    let first = storage
        .materialize(store_id, DocumentPoint::At(seq_of(&storage, 101)))
        .expect("as-of 读")
        .expect("第 1 版在世");
    assert_eq!(first.value["values"], json!({ "level": 1 }));
    // 当前值没有被旧读污染。
    let again = storage
        .materialize(store_id, DocumentPoint::Current)
        .expect("Current 读")
        .expect("在世");
    assert_eq!(again.value["values"], json!({ "level": 3, "afterFork": true }));

    // ② fork-asOf：在 `fork here` 处 fork，子会话拿到第 2 版的值。
    let outcome = fork(
        &session,
        ForkRequest {
            conversation: CONVERSATION,
            at: Some(fork_entry),
            name: None,
        },
    )
    .await
    .expect("fork 成功");
    let child = outcome.id;
    assert_ne!(child, CONVERSATION);
    drop(storage);
    let storage = Storage::open_read_only(&path).expect("只读打开（fork 之后）");
    assert_eq!(
        store_values(&storage, child),
        json!({ "level": 2 }),
        "子会话的 store 是 fork 点的值，不是父的当前值"
    );
    assert_eq!(
        store_values(&storage, CONVERSATION),
        json!({ "level": 3, "afterFork": true }),
        "父会话不受 fork 影响"
    );
    // 子会话的 store 是**另一份**文档（conversation scope），不是同 id 共享。
    let (child_record, _) = conversation_doc(&storage, docs::STORE_KIND, child);
    assert_ne!(child_record["id"].as_i64(), Some(store_id));
    // ③ fork 点之后的写不可见：子会话再怎么读也读不到 `afterFork`。
    assert!(
        store_values(&storage, child).get("afterFork").is_none(),
        "fork 点之后的 store 值不许泄漏进子会话"
    );

    // ④ 单向：子会话自己写一版，父会话当前值不变。
    drop(storage);
    let child_store_id = child_record["id"].as_i64().expect("子 store id");
    session
        .commit(
            vec![StorageWrite::DocumentChange {
                id: child_store_id,
                content: DocumentContent::Base {
                    version: 2,
                    value: json!({ "version": 1, "values": { "level": 2, "child": true } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect("子会话写 store");
    session.close().await.expect("关库");
    let storage = Storage::open_read_only(&path).expect("只读打开（子写之后）");
    assert_eq!(store_values(&storage, child), json!({ "level": 2, "child": true }));
    assert_eq!(
        store_values(&storage, CONVERSATION),
        json!({ "level": 3, "afterFork": true }),
        "子会话的写不回流到父会话"
    );
}

/// 负向哨兵：`history:"latest"` 声明 `fork:"asOf"` 必须被拒。没有这条，store 的 asOf 就是
/// 「碰巧库里有历史」而不是一条被钉住的契约。
#[tokio::test]
async fn c161_store_fork_as_of_without_rewindable_history_is_refused() {
    let path = temp_db("store-refuse");
    let session = Arc::new(Session::open(&path).expect("打开库"));
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": CONVERSATION }))],
            CommitOptions::default(),
        )
        .await
        .expect("建会话");
    let id = session.mint_id().await.expect("铸 id");
    let refused = session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id,
                record: json!({
                    "id": id,
                    "kind": "pi.codemode.store",
                    "scope": { "kind": "conversation", "conversationId": CONVERSATION },
                    "history": "latest",
                    "fork": "asOf",
                }),
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({ "version": 1, "values": {} }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect_err("asOf + latest 必须被拒，不能静默忽略");
    let message = refused.to_string();
    assert!(
        message.contains("rewindable"),
        "拒绝理由点名 asOf 需要 rewindable 历史：{message}"
    );
}
