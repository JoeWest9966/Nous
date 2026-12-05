//! #156：Agent 客户端契约（snapshot / SSE 身份与顺序 / seq / 慢消费者）。
//!
//! 接缝是**真 Router 的 `/v1/sessions/:id/events`**：判据读的是线上 JSON，不是 Rust 类型。
//! 这一组测试对应票面「判据」的机器可测部分：
//!
//! - 首帧是一份**同一切点**的完整基线（`live` / `tasks` / `submissions` / `documents` /
//!   `signals` / `context` 全在内嵌里，不需要第二个 GET 去对账）；
//! - 每帧都带 `sessionId` + `seq`，身份键（`taskId` / `callId` / `submissionId` …）在事件体里；
//! - `seq` 跳号不是丢帧，同一份 publication 重放**逐字节相同**（客户端按身份去重）；
//! - 慢消费者被**断开**（不是 `continue` 静默跳帧），重连拿新 snapshot；
//! - 后台任务失败是 `task_failed`（带 `taskId`），**不是** 前台 `submission` 失败。

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{item, FakeSource};
use nous_server::{router, AppState};
use nous_wire::RemoteEvent;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

/// 一份把新契约全部字段都塞满的假源：`pi.live` 带 run / generation / 工具槽 / 嵌套槽 /
/// 压缩与失败；任务里有一个睡着的 signal 和一个 early signal；提交按 id 升序排队。
fn seeded_source() -> Arc<FakeSource> {
    let live = json!({
        "run": { "taskId": 70, "inputs": [11], "turns": 2, "first": 11 },
        "generation": {
            "attempt": 2,
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "half" }] },
            "retry": { "at": 1_700_000_001_000_i64, "error": "rate limited" },
            "deferred": { "pollAt": 1_700_000_002_000_i64 }
        },
        "tools": [{ "callId": "call-1", "name": "bash", "status": "running", "taskId": 71 }],
        "nestedTools": [{
            "callId": "call-1/k", "parentCallId": "call-1", "parentTaskId": 71, "taskId": 72,
            "name": "read", "status": "running", "arguments": {}
        }],
        "compactions": [{ "taskId": 80, "trigger": "manual" }],
        "compactionFailure": { "taskId": 81, "trigger": "overflow", "error": "too big" }
    });
    let entries = vec![
        json!({ "id": 30, "kind": "pi.reset", "head": "self", "model": [{ "role": "user", "content": "handoff" }] }),
        json!({ "id": 29, "kind": "pi.user", "model": [{ "role": "user", "content": "hi" }] }),
    ];
    let tasks = vec![json!({
        "id": 41,
        "conversationId": 1,
        "kind": "pi.tool",
        "state": {
            "status": "sleeping",
            "until": 1_700_000_000_000_i64,
            "signals": [{ "signal": "app.answer", "key": "answer" }]
        },
        "memos": { "pi.signal.app.answer/answer": { "version": 2, "value": { "approved": true } } }
    })];
    let submissions = vec![
        json!({ "id": 51, "conversationId": 1, "type": "input", "status": "queued", "requestId": "r-1" }),
        json!({ "id": 52, "conversationId": 1, "type": "input", "status": "queued", "requestId": "r-2" }),
    ];
    // `#160` F2：`pi.inbox` 的项是**真 `InboxItem`** `{mode, id, content, entry?, onAbort?}`，
    // 数组顺序就是队列顺序（旧的 `{submissionId}` 形状已经不存在了）。
    let documents = vec![json!({
        "documentId": 90, "kind": "pi.inbox", "key": "",
        "value": { "items": [
            { "mode": "steer", "id": 51, "content": "先答这个", "onAbort": "keep" },
            { "mode": "followUp", "id": 52, "content": "之后再说" }
        ] }
    })];
    Arc::new(FakeSource {
        sessions: vec![item(1, "contract")],
        entries: HashMap::from([(1, entries)]),
        live: HashMap::new(),
        live_documents: HashMap::from([(1, live)]),
        tasks: HashMap::from([(1, tasks)]),
        submissions: HashMap::from([(1, submissions)]),
        documents: HashMap::from([(1, documents)]),
        seq: Some(42),
    })
}

async fn serve(state: Arc<AppState>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// 读下一帧的 JSON（`data:` 行）。测试用完就丢连接，不追求优雅收尾。
async fn next_frame(stream: &mut axum::body::BodyDataStream) -> Value {
    use futures::StreamExt;
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("3 秒内该到一帧")
            .expect("流不该先关")
            .expect("块读得出来");
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        if let Some(data) = text.lines().find_map(|line| line.strip_prefix("data: ")) {
            return serde_json::from_str(data).expect("帧是 JSON");
        }
        // keep-alive 注释行 / 空行：继续读。
    }
}

async fn open(app: &axum::Router) -> axum::body::BodyDataStream {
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
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().into_data_stream()
}

/// 票面 §1：首帧能当完整基线。字段名逐条对 `wire.md` 的 `agent.snapshot` 一节。
#[tokio::test]
async fn the_first_frame_is_a_complete_baseline_at_one_cut() {
    let app = router(AppState::with_source(seeded_source()));
    let mut stream = open(&app).await;
    let snapshot = next_frame(&mut stream).await;

    assert_eq!(snapshot["type"], json!("snapshot"));
    assert_eq!(snapshot["sessionId"], json!(1), "每帧都挂会话身份");
    assert_eq!(snapshot["seq"], json!(42), "快照的 seq 是切点");
    assert_eq!(snapshot["session"]["id"], json!(1));

    // 完整 pi.live：不是只有 generation.message。
    assert_eq!(snapshot["live"]["run"]["taskId"], json!(70));
    assert_eq!(snapshot["live"]["run"]["turns"], json!(2));
    assert_eq!(snapshot["live"]["generation"]["attempt"], json!(2));
    assert_eq!(
        snapshot["live"]["generation"]["retry"]["error"],
        json!("rate limited")
    );
    assert_eq!(
        snapshot["live"]["generation"]["deferred"]["pollAt"],
        json!(1_700_000_002_000_i64)
    );
    assert_eq!(snapshot["generation"]["message"]["content"][0]["text"], json!("half"));

    // 顶层工具槽与 nested tools：父子身份都在。
    assert_eq!(snapshot["live"]["tools"][0]["callId"], json!("call-1"));
    assert_eq!(snapshot["live"]["tools"][0]["status"], json!("running"));
    assert_eq!(
        snapshot["live"]["nestedTools"][0]["callId"],
        json!("call-1/k")
    );
    assert_eq!(
        snapshot["live"]["nestedTools"][0]["parentCallId"],
        json!("call-1")
    );
    assert_eq!(snapshot["live"]["nestedTools"][0]["taskId"], json!(72));

    // compactions / compactionFailure。
    assert_eq!(snapshot["live"]["compactions"][0]["trigger"], json!("manual"));
    assert_eq!(
        snapshot["live"]["compactionFailure"]["error"],
        json!("too big")
    );

    // 还在队列里的提交按 id 升序给出；**队列顺序**看 `pi.inbox.items[]` 的数组顺序（#160 F1），
    // 不看这个数组的下标。
    let submissions = snapshot["submissions"].as_array().unwrap();
    assert_eq!(submissions.len(), 2);
    assert_eq!(submissions[0]["id"], json!(51));
    assert_eq!(submissions[0]["requestId"], json!("r-1"));
    assert_eq!(submissions[1]["id"], json!(52));

    // 活任务 + 等待键（含 early signal 的已到值）。
    assert_eq!(snapshot["tasks"][0]["id"], json!(41));
    let signals = snapshot["signals"].as_array().unwrap();
    assert!(signals.iter().any(|s| s["signal"] == json!("app.answer")
        && s["key"] == json!("answer")
        && s["taskId"] == json!(41)));
    assert!(
        signals.iter().any(|s| s["arrived"] == json!(true) && s["version"] == json!(2)),
        "early signal（值已到、还没消费）也要在快照里：{signals:?}"
    );

    // 会话作用域文档（pi.inbox）与 context 边界。
    assert_eq!(snapshot["documents"][0]["kind"], json!("pi.inbox"));
    // 队列项的身份是 `id`，顺序是数组顺序（`#160` F1/F2）。
    assert_eq!(snapshot["documents"][0]["value"]["items"][0]["mode"], json!("steer"));
    assert_eq!(snapshot["documents"][0]["value"]["items"][0]["id"], json!(51));
    assert_eq!(
        snapshot["documents"][0]["value"]["items"][1]["mode"],
        json!("followUp")
    );
    assert_eq!(snapshot["context"]["startEntryId"], json!(30));
    assert_eq!(snapshot["context"]["boundary"]["kind"], json!("pi.reset"));
}

/// 票面 §2：稳定身份 —— 事件体里必须有能挂对象的键。
#[tokio::test]
async fn every_frame_carries_session_and_commit_identity() {
    let state = AppState::with_source(seeded_source());
    let app = router(state.clone());
    let mut stream = open(&app).await;
    let _ = next_frame(&mut stream).await;

    let slot = json!({ "callId": "call-9", "name": "bash", "status": "running" });
    let change = pi_durable::session::publish::CommitChange::Document(
        pi_durable::session::publish::DocumentCommitChange::Change {
            record: common::live_record(100, 1),
            conversation_id: Some(1),
            version: 3,
            value: json!({ "tools": [slot] }),
            ops: json!([["s", ["tools", 0], slot]]),
        },
    );
    state
        .publish_publication(&pi_durable::session::publish::CommitPublication::new(77, vec![change]))
        .expect("投影");

    let frame = next_frame(&mut stream).await;
    assert_eq!(frame["type"], json!("tool_execution_start"));
    assert_eq!(frame["sessionId"], json!(1), "帧要挂会话 id");
    assert_eq!(frame["seq"], json!(77), "帧要挂提交 seq");
    assert_eq!(frame["toolCallId"], json!("call-9"), "工具身份是 callId");
    assert!(frame.get("parentCallId").is_none(), "顶层工具没有父调用");
}

/// 票面 §3：`seq` 跳号不是丢帧；同一份 publication 重放逐字节相同。
#[tokio::test]
async fn seq_gaps_are_not_frame_loss_and_a_replay_is_byte_identical() {
    let state = AppState::with_source(seeded_source());
    let app = router(state.clone());
    let mut stream = open(&app).await;
    let _ = next_frame(&mut stream).await;

    let entry = json!({
        "id": 61, "conversationId": 1, "kind": "pi.user",
        "model": [{ "role": "user", "content": "again" }]
    });
    let mut publication = pi_durable::session::publish::CommitPublication::new(
        100,
        vec![pi_durable::session::publish::CommitChange::Entry(
            serde_json::from_value(entry).unwrap(),
        )],
    );
    state.publish_publication(&publication).expect("投影");
    let first = next_frame(&mut stream).await;
    let second = next_frame(&mut stream).await;
    assert_eq!(first["seq"], json!(100), "同一提交的两帧同 seq");
    assert_eq!(second["seq"], json!(100));
    // user entry 先开气泡（message_start，身份是 messageId），再报 entry_appended。
    assert_eq!(first["type"], json!("message_start"));
    assert_eq!(first["messageId"], json!("61"), "user entry 的 messageId 是 entry id");
    assert_eq!(second["type"], json!("entry_appended"));
    assert_eq!(second["entry"]["id"], json!(61), "entry 的身份是 entryId");

    // 中间那次提交（101..104）没有帧；再发 105。客户端不得假设 100+1。
    publication.seq = 105;
    state.publish_publication(&publication).expect("投影");
    let gap = (next_frame(&mut stream).await, next_frame(&mut stream).await);
    assert_eq!(gap.0["seq"], json!(105), "跳号照常到达，不是丢帧");
    assert_eq!(gap.1["seq"], json!(105));

    // 同一份 publication 重放两次：每一帧都逐字节相同（客户端按身份去重，不靠到达顺序）。
    state.publish_publication(&publication).expect("投影");
    let replay = (next_frame(&mut stream).await, next_frame(&mut stream).await);
    assert_eq!(replay, gap, "同 seq 同载荷 = 同一帧，重放不许拼出第二条气泡");
}

/// `#160` F6 负向一：重连拿到的 `snapshot` 是**替换基线**，不是叠在旧基线上的增量。
///
/// 用**真源**（`ImportedSource` 读同一份 `nous.db`）而不是假源：这里要证明的正是
/// 「两次连接之间别人提交了东西，新快照仍然是完整历史」。若实现退化成「只发增量」，
/// 第二次的 `entries` 就只剩新那条。
#[tokio::test]
async fn f160_a_reconnect_snapshot_replaces_the_baseline_instead_of_extending_it() {
    fn user_entry(id: i64, text: &str, at: i64) -> Value {
        json!({
            "id": id,
            "conversationId": 1,
            "kind": "pi.user",
            "model": [{ "role": "user", "content": text, "timestamp": at }],
        })
    }
    fn entry_ids(snapshot: &Value) -> Vec<i64> {
        snapshot["entries"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry["id"].as_i64())
                    .collect()
            })
            .unwrap_or_default()
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nous.db");
    let session = pi_durable::session::Session::open(&path).unwrap();
    session
        .commit(
            vec![
                pi_durable::StorageWrite::Conversation(json!({ "id": 1 })),
                pi_durable::StorageWrite::Entry(user_entry(11, "one", 1_700_000_000_000)),
            ],
            pi_durable::session::CommitOptions::default(),
        )
        .await
        .unwrap();
    drop(session);

    let source = nous_sessions::source::ImportedSource::open(&path).unwrap();
    let app = router(AppState::with_source(source));

    let mut stream = open(&app).await;
    let first = next_frame(&mut stream).await;
    assert_eq!(first["type"], json!("snapshot"));
    assert_eq!(entry_ids(&first), vec![11]);
    // 断掉：模拟桌面重连（不是继续读同一条流）。
    drop(stream);

    // 期间另一个写者往同一份库追加一条（真提交，不是假源的静态数组）。
    let session = pi_durable::session::Session::open(&path).unwrap();
    session
        .commit(
            vec![pi_durable::StorageWrite::Entry(user_entry(
                12,
                "two",
                1_700_000_001_000,
            ))],
            pi_durable::session::CommitOptions::default(),
        )
        .await
        .unwrap();
    drop(session);

    let mut again = open(&app).await;
    let second = next_frame(&mut again).await;
    assert_eq!(second["type"], json!("snapshot"));
    assert!(
        second["seq"].as_i64().unwrap() > first["seq"].as_i64().unwrap(),
        "切点要前进：{} → {}",
        first["seq"],
        second["seq"]
    );
    assert_eq!(
        entry_ids(&second),
        vec![12, 11],
        "替换基线 = 完整历史（新的在前）；只剩 [12] 说明实现把它当增量了"
    );
}

/// `#160` F6 负向二：同一个 entry id 再写一次必须**被拒**（不许悄悄覆盖，也不许留两行）。
///
/// 客户端的去重是「按身份（seq + 对象 id）」；这条保证的是另一半：引擎不会给同一个身份
/// 造出第二个版本的记录。
#[tokio::test]
async fn f160_a_duplicate_entry_id_is_refused_and_leaves_one_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nous.db");
    let session = pi_durable::session::Session::open(&path).unwrap();
    let entry = |text: &str| {
        json!({
            "id": 11,
            "conversationId": 1,
            "kind": "pi.user",
            "model": [{ "role": "user", "content": text, "timestamp": 1 }],
        })
    };
    session
        .commit(
            vec![
                pi_durable::StorageWrite::Conversation(json!({ "id": 1 })),
                pi_durable::StorageWrite::Entry(entry("one")),
            ],
            pi_durable::session::CommitOptions::default(),
        )
        .await
        .unwrap();
    let refused = session
        .commit(
            vec![pi_durable::StorageWrite::Entry(entry("again"))],
            pi_durable::session::CommitOptions::default(),
        )
        .await
        .expect("拒绝不是 Err（`CommitOutcome::refused`），会话照常活着");
    assert!(
        refused.refused.is_some(),
        "同一 entry id 再写一次必须被拒：{refused:?}"
    );
    assert_eq!(refused.stored, 0, "被拒的批一个字都不落");
    drop(session);

    let source = nous_sessions::source::ImportedSource::open(&path).unwrap();
    let app = router(AppState::with_source(source));
    let mut stream = open(&app).await;
    let snapshot = next_frame(&mut stream).await;
    let entries = snapshot["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "基线里不许留两行：{entries:?}");
    assert_eq!(
        entries[0]["model"][0]["content"],
        json!("one"),
        "被拒的写不许覆盖原文"
    );
}

/// `#160` F6 负向三：一条提交可以产出**多帧**（同一 `seq`、单提交不带 `seqFrom`），也可以
/// **一帧都没有**（客户端不许把 `seq + 1` 当成「下一帧」）。
#[tokio::test]
async fn f160_one_commit_may_emit_several_frames_and_a_quiet_commit_emits_none() {
    let state = AppState::with_source(seeded_source());
    let app = router(state.clone());
    let mut stream = open(&app).await;
    let _ = next_frame(&mut stream).await;

    let entry = json!({
        "id": 61, "conversationId": 1, "kind": "pi.user",
        "model": [{ "role": "user", "content": "again", "timestamp": 0 }]
    });
    let submission = json!({
        "id": 71, "conversationId": 1, "type": "input",
        "status": "unanswered", "reason": "model_error", "detail": "boom"
    });
    state
        .publish_publication(&pi_durable::session::publish::CommitPublication::new(
            130,
            vec![
                pi_durable::session::publish::CommitChange::Entry(
                    serde_json::from_value(entry).unwrap(),
                ),
                pi_durable::session::publish::CommitChange::Submission(
                    serde_json::from_value(submission).unwrap(),
                ),
            ],
        ))
        .expect("投影");
    let frames = [
        next_frame(&mut stream).await,
        next_frame(&mut stream).await,
        next_frame(&mut stream).await,
    ];
    assert_eq!(frames[0]["type"], json!("message_start"));
    assert_eq!(frames[1]["type"], json!("entry_appended"));
    assert_eq!(frames[2]["type"], json!("submission"));
    for frame in &frames {
        assert_eq!(frame["seq"], json!(130), "多帧同属一条提交：{frame}");
        assert!(
            frame.get("seqFrom").is_none(),
            "单提交帧不带 seqFrom：{frame}"
        );
    }

    // 一帧都不产的提交（空 publication 是「0 帧」的极限情形）：后面的帧照常到达。
    state
        .publish_publication(&pi_durable::session::publish::CommitPublication::new(
            131,
            Vec::new(),
        ))
        .expect("投影");
    let later = json!({
        "id": 62, "conversationId": 1, "kind": "pi.user",
        "model": [{ "role": "user", "content": "later", "timestamp": 0 }]
    });
    state
        .publish_publication(&pi_durable::session::publish::CommitPublication::new(
            132,
            vec![pi_durable::session::publish::CommitChange::Entry(
                serde_json::from_value(later).unwrap(),
            )],
        ))
        .expect("投影");
    let next = next_frame(&mut stream).await;
    assert_eq!(
        next["seq"],
        json!(132),
        "131 一帧都没有：客户端不许等 `130 + 1` / `131 + 1`"
    );
}

/// 票面 §3 的负向哨兵：慢消费者**不得继续跳帧**。
///
/// 判据看两件事：① 连接被服务端关掉（读到 EOF）；② 最后收到的 `seq` 严格小于灌进去的总数
/// —— 若实现退回 `Lagged(_) => continue`，流会一直活着并把后面的帧全送出来。
#[tokio::test]
async fn a_lagged_reader_is_disconnected_instead_of_skipping_frames() {
    let state = AppState::with_source(seeded_source());
    let base = serve(state.clone()).await;
    let mut socket = TcpStream::connect(base.trim_start_matches("http://"))
        .await
        .unwrap();
    socket
        .write_all(
            b"GET /v1/sessions/1/events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    // 只连不读：让 forward → mpsc → 合帧 → 编码整条链堵住，广播缓冲溢出。
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 每帧带上 8 KiB 正文：要么把 socket / 队列顶满（客户端不读），要么根本到不了
    // `Lagged`。小帧会全部塞进内核发送缓冲，测试就变成「客户端只是读得慢」。
    const FRAMES: i64 = 2_000;
    let payload = "x".repeat(8 * 1024);
    for seq in 1..=FRAMES {
        state.hub().publish_at(
            1,
            Some(seq),
            RemoteEvent::EntryAppended {
                entry: json!({ "id": seq, "kind": "pi.user", "text": payload }),
            },
        );
        if seq % 50 == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    let mut received = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let eof = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match socket.read(&mut buf).await {
                Ok(0) => return true,
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(_) => return true,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(eof, "慢消费者必须被断开（读到 EOF），而不是继续被灌帧");

    let last_seq = String::from_utf8_lossy(&received)
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter_map(|frame| frame["seq"].as_i64())
        .max()
        .unwrap_or(0);
    assert!(
        last_seq < FRAMES,
        "断开前只该收到缓冲里那一段（last seq {last_seq} < {FRAMES}）；\
         收到最后一帧说明流没关、实现仍在 continue 跳帧"
    );

    // 重连：先拿到一份新的 snapshot（替换基线，不是叠加）。
    let app = router(state);
    let mut stream = open(&app).await;
    let snapshot = next_frame(&mut stream).await;
    assert_eq!(snapshot["type"], json!("snapshot"));
    assert_eq!(snapshot["sessionId"], json!(1));
}

/// 票面「判据」第三条负向哨兵：后台 task failure 不得被当成前台 submission failure。
#[tokio::test]
async fn a_background_task_failure_is_not_a_foreground_submission_failure() {
    let state = AppState::with_source(seeded_source());
    let app = router(state.clone());
    let mut stream = open(&app).await;
    let _ = next_frame(&mut stream).await;

    // 后台任务失败：会话号 1、任务号 700（≠ 任何 submissionId）。
    let task = json!({
        "id": 700, "conversationId": 1, "kind": "pi.generation", "version": 1,
        "background": true, "abortRequested": false, "input": {},
        "state": { "status": "terminal",
                   "outcome": { "status": "failed", "error": { "message": "bg boom" } } }
    });
    state
        .publish_publication(&pi_durable::session::publish::CommitPublication::new(
            120,
            vec![pi_durable::session::publish::CommitChange::Task(
                serde_json::from_value(task).unwrap(),
            )],
        ))
        .expect("投影");

    let frame = next_frame(&mut stream).await;
    assert_eq!(frame["type"], json!("task_failed"), "后台失败只发 task_failed");
    assert_eq!(frame["taskId"], json!("700"));
    assert!(
        frame.get("record").is_none(),
        "不许伪装成 submission 帧（那是前台没答上来的形状）：{frame}"
    );
}

/// 票面 §5：能力粒度在 `/v1/capabilities.agent`，客户端不靠 404 猜。
#[tokio::test]
async fn capabilities_declare_agent_granularity() {
    let app = router(AppState::with_source(seeded_source()));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/capabilities")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(body["contract"], json!(2), "#156 把客户端契约升到 2");
    let agent = &body["agent"];
    assert_eq!(agent["contract"], json!(2));
    assert_eq!(agent["snapshot"]["cut"], json!("seq"));
    assert_eq!(agent["events"]["slowConsumer"], json!("disconnect"));
    assert_eq!(agent["events"]["runIdentity"], json!("live.run.taskId"));
    assert_eq!(agent["events"]["seq"]["gapsAreLossless"], json!(true));
    // 已实现 / 未实现要说实话（#133–#155 的功能本体不在本票）。
    assert_eq!(agent["features"]["signals"], json!(true));
    assert_eq!(agent["features"]["approvals"], json!(false));
    assert_eq!(agent["features"]["steer"], json!(false));
    assert_eq!(agent["features"]["compaction"]["configure"], json!(true));
    assert_eq!(agent["features"]["compaction"]["manual"], json!(false));
    // #167：会话上下文排除（`POST /v1/sessions/:id/context/exclusions`）已落地。
    // 老客户端不读这一格，行为不变；Desk 只凭它决定要不要显示排除/恢复入口。
    assert_eq!(agent["features"]["contextExclusions"], json!(true));
    assert_eq!(agent["features"]["nestedTools"]["snapshot"], json!(true));
    assert_eq!(agent["features"]["nestedTools"]["events"], json!(false));
    assert_eq!(agent["features"]["backgroundTasks"]["signal"], json!(true));
    assert_eq!(agent["extensions"]["protocol"], json!(4));
    assert_eq!(agent["extensions"]["stateDocument"], json!("pi.ext"));
    assert_eq!(
        agent["whenBusy"]["aliases"]["followUp"],
        json!("queue"),
        "别名迁移必须明说：followUp ≡ queue"
    );
    assert_eq!(agent["whenBusy"]["unsupported"], json!(["steer", "reject"]));
}

/// 票面 §「`whenBusy` 破坏性变化必须明说」：不支持的取值**400**，不静默换成排队。
#[tokio::test]
async fn unimplemented_when_busy_values_are_rejected_not_silently_mapped() {
    let app = router(AppState::with_source(seeded_source()));
    for value in ["steer", "reject"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/sessions/1/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({ "content": "x", "whenBusy": value })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "whenBusy={value}：{body}");
        let message = body["error"].as_str().unwrap_or_default();
        assert!(
            message.contains("agent.whenBusy"),
            "错误要说清去哪看能力声明：{message}"
        );
    }
}

/// 判据「`wire.md` 与机器可测的 wire shape 同步」：文档里的 `agent` 块与编译期声明
/// 逐字段相等。散文改一个字不会红，**这段 JSON 改错一定红**。
#[test]
fn the_agent_capability_block_in_wire_md_matches_the_declaration() {
    let wire = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../wire.md"))
        .expect("wire.md 可读");
    let start = wire
        .find("<!-- agent-capabilities:start -->")
        .expect("wire.md 有 agent 能力块")
        + "<!-- agent-capabilities:start -->".len();
    let rest = &wire[start..];
    let end = rest.find("<!-- agent-capabilities:end -->").expect("能力块有结束标记");
    let block = rest[..end].trim();
    let fenced = block
        .strip_prefix("```json")
        .and_then(|block| block.strip_suffix("```"))
        .expect("能力块是一段 json 代码块")
        .trim();
    let documented: Value = serde_json::from_str(fenced).expect("能力块是合法 JSON");
    assert_eq!(
        documented,
        nous_device::agent::declaration(),
        "wire.md 的 agent 块与编译器里的声明漂了：改一处必须改两处"
    );
}
