//! 票 #133（A1）在 `nous-sessions` 这一层的判据：任务记录的恢复纪律与它的投影。
//!
//! 两条：崩溃后重开（同一个库、不同的 `Session`）时任务从最后 checkpoint 续跑、memo 仍能当
//! 幂等键；到重启上限的终态在 SSE 投影上只出 `task_failed`（`project::` 是本 crate 的代码）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, ReserveOutcome, TaskHost};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::{NextState, TaskDefinition, TaskStatus};
use pi_durable::StorageWrite;
use nous_sessions::project;
use serde_json::json;

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-sessions-a1-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
}

fn open_host(path: &PathBuf, clock: Arc<dyn Clock>) -> (Arc<Session>, TaskHost) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let host = TaskHost::new(session.clone(), clock);
    (session, host)
}

#[tokio::test]
async fn a1_a_crashed_tool_task_reopens_at_its_checkpoint_and_keeps_its_memo_winner() {
    let path = temp_db("recovery");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 2 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let task = host
        .create(NewTask::new(2, "pi.tool", json!({ "phase": "call" })))
        .await
        .unwrap();
    let definition = TaskDefinition::new("pi.tool", 1);
    let ReserveOutcome::Running(_) = host
        .reserve(task.id, Some(&definition), None)
        .await
        .unwrap()
    else {
        panic!("首次预留必须 Running");
    };
    // 幂等键：重放安全工具第一次执行时写下的「已经做过」。
    let receipt = host
        .memo(task.id, "bash/exec-1", json!({ "result": "ok" }))
        .await
        .unwrap();

    // 除了 checkpoint 之外没写别的：模拟一次工具执行到一半的崩溃。
    host.commit_state(
        task.id,
        NextState::Running {
            checkpoint: json!({ "phase": "execute" }),
        },
    )
    .await
    .unwrap();
    drop(host);
    drop(session);

    // 应用重启：新 Session + 新 TaskHost，跑打开对账。
    let (session, host) = open_host(&path, clock.clone());
    let live = host.open().await.unwrap();
    let reopened = live.iter().find(|record| record.id == task.id).unwrap();
    assert_eq!(
        pi_durable::tasks::status(reopened).unwrap(),
        TaskStatus::Pending
    );
    assert_eq!(reopened.restarts, Some(1));
    assert_eq!(
        pi_durable::tasks::checkpoint(reopened),
        Some(&json!({ "phase": "execute" })),
        "从最后 checkpoint 续跑，不是从 call 重来"
    );
    assert_eq!(
        host.read_memo(task.id, "bash/exec-1").await.unwrap(),
        Some(receipt),
        "memo 是重放安全工具的幂等键：重启后仍是同一个赢家"
    );

    // 续跑预留：state 回到 running，checkpoint 不变。
    let ReserveOutcome::Running(resumed) = host
        .reserve(task.id, Some(&definition), None)
        .await
        .unwrap()
    else {
        panic!("重开后的预留必须 Running");
    };
    assert_eq!(
        pi_durable::tasks::checkpoint(&resumed),
        Some(&json!({ "phase": "execute" }))
    );
    assert_eq!(resumed.restarts, Some(1));
    drop(host);
    drop(session);
}

#[tokio::test]
async fn a1_a_restart_limit_fault_projects_as_task_failed_and_a_restart_mark_does_not() {
    // 到上限的扩展任务：先把「被掐断 5 次」的记录算成终态 outcome，再看它的投影。
    let stalled = pi_durable::types::TaskRecord {
        id: 12,
        conversation_id: 2,
        kind: "ext.task".to_string(),
        version: 1,
        input: json!({}),
        owner: None,
        background: false,
        abort_requested: false,
        abort_reason: None,
        abandon_on_restart: None,
        started_at: Some(1),
        ended_at: Some(2),
        restarts: Some(5),
        state: json!({ "status": "running", "checkpoint": {} }),
        memos: None,
    };
    let terminal = pi_durable::types::TaskRecord {
        state: json!({
            "status": "terminal",
            "outcome": pi_durable::tasks::restart_limit_outcome(&stalled),
        }),
        restarts: None,
        ..stalled
    };
    let change = pi_durable::session::CommitChange::Task(terminal);
    let events = project::of_change(&change).expect("投影");
    assert_eq!(events.len(), 1, "失败终态只发一条：{events:?}");
    let nous_wire::RemoteEvent::TaskFailed { message, task_id } = &events[0] else {
        panic!("失败终态必须发 task_failed，实测 {events:?}");
    };
    assert_eq!(task_id.as_deref(), Some("12"));
    assert!(
        message.contains("was cut off 5 times without progress"),
        "message 要带重启上限的归因：{message}"
    );
    // 归属仍是任务所在会话：SSE 按会话分发。
    assert_eq!(project::session_of(&change), Some(2));

    // `restart` 是「重启遗弃」不是失败：运行中的任务不发帧。
    let abandoned = pi_durable::types::TaskRecord {
        id: 13,
        conversation_id: 2,
        kind: "ext.task".to_string(),
        version: 1,
        input: json!({}),
        owner: None,
        background: false,
        abort_requested: true,
        abort_reason: Some(pi_durable::types::AbortReason::Restart),
        abandon_on_restart: None,
        started_at: None,
        ended_at: None,
        restarts: None,
        state: json!({ "status": "pending", "checkpoint": {} }),
        memos: None,
    };
    let events = project::of_change(&pi_durable::session::CommitChange::Task(abandoned))
        .expect("投影");
    assert!(events.is_empty(), "restart 标记不是失败：{events:?}");
}
