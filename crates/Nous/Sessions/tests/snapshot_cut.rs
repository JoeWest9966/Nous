//! #156：首帧快照在**真库**上的同一份切点。
//!
//! 假源测形状（`crates/Nous/Server/tests/client_contract.rs`），这里测 SQL：`seq` 与
//! live / tasks / submissions / documents 来自**同一个读事务**，并且 `seq` 就是
//! `durable_metadata.next_seq - 1`（下一条提交的号减一）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use nous_sessions::source::{ImportedSource, SessionSource, SnapshotView};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-156-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 会话 1 + 完整 `pi.live` + `pi.inbox` + 一个睡着的任务 + 一条排队的提交 + 一条 entry。
async fn seed(session: &Session) {
    let live = json!({
        "run": { "taskId": 70, "inputs": [11], "turns": 1 },
        "generation": { "attempt": 1, "message": { "role": "assistant", "content": [] } },
        "tools": [{ "callId": "call-1", "name": "bash", "status": "running" }]
    });
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Entry(json!({
                    "id": 20, "conversationId": 1, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hi", "timestamp": 1 }]
                })),
                StorageWrite::DocumentCreate {
                    id: 100,
                    record: pi_durable::harness::generation::live_record(100, 1),
                    content: DocumentContent::Base { version: 0, value: live },
                },
                StorageWrite::DocumentCreate {
                    id: 101,
                    record: json!({
                        "id": 101, "kind": "pi.inbox",
                        "scope": { "kind": "conversation", "conversationId": 1 },
                        "history": "latest", "fork": "current"
                    }),
                    content: DocumentContent::Base {
                        version: 0,
                        value: json!({ "items": [{ "submissionId": 51 }] }),
                    },
                },
                StorageWrite::Task(json!({
                    "id": 41, "conversationId": 1, "kind": "pi.tool", "version": 1,
                    "input": {}, "background": false, "abortRequested": false,
                    "state": {
                        "status": "sleeping", "until": 1_700_000_000_000_i64,
                        "signals": [{ "signal": "app.answer", "key": "answer" }]
                    },
                    "memos": {
                        "pi.signal.app.answer/answer": { "version": 2, "value": { "ok": true } }
                    }
                })),
                StorageWrite::Submission(json!({
                    "id": 51, "conversationId": 1, "type": "input", "status": "queued",
                    "requestId": "req-51"
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .expect("seed 提交");
}

fn assert_complete(view: &SnapshotView) {
    let live = view.live.as_ref().expect("完整 pi.live");
    assert_eq!(live["run"]["taskId"], json!(70));
    assert_eq!(live["tools"][0]["callId"], json!("call-1"));
    assert_eq!(view.entries.len(), 1);
    assert_eq!(view.tasks.len(), 1, "活任务要进快照：{:?}", view.tasks);
    assert_eq!(view.tasks[0]["id"], json!(41));
    assert_eq!(view.submissions.len(), 1);
    assert_eq!(view.submissions[0]["requestId"], json!("req-51"));
    let inbox = view
        .documents
        .iter()
        .find(|document| document["kind"] == json!("pi.inbox"))
        .expect("pi.inbox 要在会话文档里");
    assert_eq!(inbox["value"]["items"][0]["submissionId"], json!(51));
}

#[tokio::test]
async fn the_snapshot_cut_and_every_embedded_field_come_from_one_read() {
    let path = temp_db("cut");
    let session = Session::open(&path).unwrap();
    seed(&session).await;
    // seed 是一批提交；当前切点 = 这一批的 seq。
    let seed_seq = session.snapshot(100).await.unwrap().unwrap();
    drop(session);

    let source = ImportedSource::open(&path).unwrap();
    let view = source.snapshot_view(1).unwrap();
    assert_complete(&view);
    let seq = view.seq.expect("真库要给 seq");
    assert!(seq >= 1, "seed 之后至少有一条提交：{seq}");

    // 再提交一次：切点前进。已经拿到的 view 不会被改写（它是那一份切点的读）。
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![StorageWrite::Entry(json!({
                "id": 21, "conversationId": 1, "kind": "pi.user",
                "model": [{ "role": "user", "content": "again", "timestamp": 2 }]
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let newer = source.snapshot_view(1).unwrap();
    assert!(
        newer.seq.unwrap() > seq,
        "新提交必须让切点前进：{} vs {seq}",
        newer.seq.unwrap()
    );
    assert_eq!(
        newer.entries.iter().filter(|entry| entry["kind"] == json!("pi.user")).count(),
        2,
        "切点之后的新 entry 只在新的读里出现"
    );
    assert_eq!(view.entries.len(), 1, "已经算好的 view 不被后续提交改写");
    assert_eq!(seed_seq.value["run"]["taskId"], json!(70));
}

#[tokio::test]
async fn a_rejected_commit_does_not_advance_the_cut() {
    let path = temp_db("refused");
    let session = Session::open(&path).unwrap();
    seed(&session).await;
    let before = ImportedSource::open(&path).unwrap().snapshot_view(1).unwrap().seq;
    // 撞 CHECK 的写：整次回滚，seq 不动（`next_seq` 只在真落库时推进）。
    let refused = session
        .commit(
            vec![StorageWrite::Task(json!({
                "id": 90, "conversationId": 1, "kind": "pi.generation",
                "state": { "status": "nonsense" }
            }))],
            CommitOptions::default(),
        )
        .await;
    if refused.is_ok() {
        // 存储层把「拒」当 `Ok(refused)` 回来也算没落库；断言的是切点不变。
        let after = ImportedSource::open(&path).unwrap().snapshot_view(1).unwrap().seq;
        assert_eq!(after, before, "被拒的提交不许推进切点");
    }
    let after = ImportedSource::open(&path).unwrap().snapshot_view(1).unwrap().seq;
    assert_eq!(after, before, "切点只随真落库前进");
}

#[test]
fn the_full_live_value_and_the_message_view_are_the_same_replay() {
    // 同一份库：`snapshot.live.generation.message` 与 `live_message()` 必须一字不差
    // （`render_live_message_query` 现在就是 `conversation_live_query` 的投影）。
    let path = temp_db("message");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let session = Session::open(&path).unwrap();
        seed(&session).await;
    });
    let source = ImportedSource::open(&path).unwrap();
    let view = source.snapshot_view(1).unwrap();
    let live = view.live.as_ref().unwrap();
    assert_eq!(
        live["generation"]["message"],
        source.live_message(1).unwrap().unwrap()
    );
    let _: Value = live.clone();
}

/// `#159` 第 3 条：`generation.sleeping` / `generation.waiting` 走同一套 `pi_chord` 重放，
/// 首帧 `snapshot.live` 不许丢槽、也不许因为新键 500。
#[test]
fn the_snapshot_carries_the_generation_park_slots() {
    let path = temp_db("park-slots");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let session = Session::open(&path).unwrap();
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::DocumentCreate {
                        id: 100,
                        record: pi_durable::harness::generation::live_record(100, 1),
                        content: DocumentContent::Base {
                            version: 0,
                            value: json!({
                                "generation": {
                                    "attempt": 2,
                                    "startedAt": 1_700_000_000_000_i64,
                                    "sleeping": { "until": 1_700_000_010_000_i64, "reason": "retry" },
                                    "waiting": { "on": [41], "policy": "allSettled" },
                                }
                            }),
                        },
                    },
                ],
                CommitOptions::default(),
            )
            .await
            .expect("seed park slots");
    });

    let view = ImportedSource::open(&path)
        .unwrap()
        .snapshot_view(1)
        .unwrap();
    let live = view.live.as_ref().expect("完整 pi.live");
    assert_eq!(
        live["generation"]["sleeping"]["until"],
        json!(1_700_000_010_000_i64)
    );
    assert_eq!(live["generation"]["sleeping"]["reason"], json!("retry"));
    assert_eq!(live["generation"]["waiting"]["on"], json!([41]));
    assert_eq!(live["generation"]["waiting"]["policy"], json!("allSettled"));
    assert_eq!(live["generation"]["attempt"], json!(2));
}
