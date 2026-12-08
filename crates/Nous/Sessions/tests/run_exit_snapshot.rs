//! `#170` / `#84` 的判据：**基线变了但没有对应事件**的那次提交，观察者在同一条连接上补推
//! 一帧 `snapshot`。
//!
//! 载体是公开接缝：`SessionObserver::advance`（真观察者）+ `Hub`（真扇出）+ 假只读源。
//! 不起 HTTP —— 帧序与「补的是快照、切点是提交序」在这一层就能钉死；端到端（真 SSE 流、
//! 真 provider）在 `nous-server` 的 `turn_real_provider.rs`。
//!
//! 覆盖四种触发：run 离场（`#170`）、run 写入 / 改写（开轮 / afterRun）、task 状态转换
//! （`abortRequested` 就在这上面）、`pi.inbox` 文档变化。负向同文件：消息增量的提交
//! （流式期间每 16ms 一发的形状）一个多余的帧都不许有 —— 否则快照刷屏，客户端每秒重画整份基线。

use pi_chord::delta::codec::Encoder;
use pi_chord::delta::{Op, Seg};
use pi_durable::harness::generation::live_record;
use pi_durable::session::publish::{
    CommitChange, CommitPublication, Context, DocumentCommitChange,
};
use pi_durable::session::CommitObserver;
use pi_durable::storage::sessions::SessionItem;
use pi_durable::types::{DocumentRecord, EntryRecord, TaskRecord};
use nous_sessions::hub::Hub;
use nous_sessions::observer::SessionObserver;
use nous_sessions::source::{SessionSource, SnapshotView};
use nous_sessions::{Result, SessionError};
use nous_wire::RemoteEvent;
use serde_json::{json, Value};

/// 只读源：一条会话（id 1），快照切点固定为 `seq`（判据要的就是「补帧带切点」）。
/// `live` / `tasks` / `documents` 是「补帧那一刻」库里的世界。
struct FakeSource {
    seq: Option<i64>,
    live: Option<Value>,
    tasks: Vec<Value>,
    documents: Vec<Value>,
}

impl FakeSource {
    fn new(live: Value) -> Self {
        Self {
            seq: Some(7),
            live: Some(live),
            tasks: Vec::new(),
            documents: Vec::new(),
        }
    }
}

impl SessionSource for FakeSource {
    fn sessions(&self) -> Result<Vec<SessionItem>> {
        Ok(vec![SessionItem {
            id: 1,
            name: "one".to_string(),
            parent: None,
            owner: None,
            model: None,
            thinking_level: None,
            thinking_levels: Vec::new(),
            skills: Vec::new(),
            template: None,
            machine: None,
            cwd: None,
            read_only: false,
            busy: None,
            updated_at: None,
            last: None,
            archived: None,
            pinned: false,
        }])
    }

    fn entries(&self, _session: i64) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }

    fn live_message(&self, _session: i64) -> Result<Option<Value>> {
        Ok(None)
    }

    fn snapshot_view(&self, _session: i64) -> Result<SnapshotView> {
        Ok(SnapshotView {
            seq: self.seq,
            live: self.live.clone(),
            entries: Vec::new(),
            tasks: self.tasks.clone(),
            submissions: Vec::new(),
            documents: self.documents.clone(),
        })
    }

    fn exists(&self, session: i64) -> Result<bool> {
        Ok(session == 1)
    }
}

/// `pi.live` 的文档记录（`live_record` 产出的形状补上 storage 盖的章）。
fn live_document() -> DocumentRecord {
    let mut value = live_record(100, 1);
    value["createdAt"] = json!(1);
    serde_json::from_value(value).expect("live_record 的形状读得进 DocumentRecord")
}

/// 一条 `pi.live` 文档改动。`ops` 走编码器 —— 观察者那边用解码器读回来，
/// 往返本身就是判据的一部分（真实 publication 里的 `ops` 就是编码后的线上形状）。
fn live_change(value: Value, ops: &[Op]) -> CommitChange {
    CommitChange::Document(DocumentCommitChange::Change {
        record: live_document(),
        conversation_id: Some(1),
        version: 1,
        value,
        ops: Value::Array(Encoder::new().encode(ops)),
    })
}

/// `pi.inbox` 的文档改动（形状与 `live_change` 同，只换 kind）。
fn inbox_change(value: Value, ops: &[Op]) -> CommitChange {
    let mut record = live_document();
    record.kind = "pi.inbox".to_string();
    CommitChange::Document(DocumentCommitChange::Change {
        record,
        conversation_id: Some(1),
        version: 1,
        value,
        ops: Value::Array(Encoder::new().encode(ops)),
    })
}

fn task_record(id: i64, abort_requested: bool) -> CommitChange {
    task_record_of(1, id, abort_requested)
}

fn task_record_of(conversation: i64, id: i64, abort_requested: bool) -> CommitChange {
    let record: TaskRecord = serde_json::from_value(json!({
        "id": id,
        "conversationId": conversation,
        "kind": "pi.afterRun",
        "version": 3,
        "input": {},
        "background": false,
        "abortRequested": abort_requested,
        "state": { "status": "running" }
    }))
    .expect("TaskRecord 形状");
    CommitChange::Task(record)
}

fn assistant_entry() -> CommitChange {
    CommitChange::Entry(
        serde_json::from_value::<EntryRecord>(json!({
            "id": 12,
            "conversationId": 1,
            "kind": "pi.assistant",
            "model": [{"role": "assistant", "timestamp": 1,
                       "content": [{"type": "text", "text": "hi"}]}]
        }))
        .expect("entry 形状"),
    )
}

/// 订阅 → 推一份提交 → 把这次收到的帧全部倒出来（`advance` 是同步的，收完即定）。
fn frames_of_with_source(publication: &CommitPublication, source: FakeSource) -> Vec<nous_wire::Frame> {
    let hub = Hub::new();
    let mut receiver = hub.subscribe(1);
    let observer = SessionObserver::new(hub.clone(), std::sync::Arc::new(source));
    observer.advance(publication, &Context::new());
    let mut frames = Vec::new();
    while let Ok(frame) = receiver.try_recv() {
        frames.push(frame);
    }
    frames
}

fn frames_of(publication: &CommitPublication) -> Vec<nous_wire::Frame> {
    frames_of_with_source(publication, FakeSource::new(json!({})))
}

fn types(frames: &[nous_wire::Frame]) -> Vec<&str> {
    frames.iter().map(|frame| frame.event.type_tag().unwrap_or("")).collect()
}

/// run 离场的那次提交：先增量（`message_end`），最后一帧是补推的 `snapshot`，
/// 信封带切点 `seq` 与 `sessionId` —— 客户端不重连也能认收场。
#[test]
fn a_run_exit_publication_appends_one_snapshot_after_the_frames() {
    let publication = CommitPublication::new(
        7,
        vec![
            assistant_entry(),
            // 终态提交的真实形状：`("run", None)` → `Op::Remove(["run"])`，批后 live 只剩 `{}`。
            live_change(json!({}), &[Op::Remove(vec![Seg::key("run")])]),
        ],
    );
    let frames = frames_of(&publication);
    assert_eq!(types(&frames), vec!["message_end", "snapshot"], "实测 {frames:?}");

    let snapshot = frames.last().expect("补帧必须在");
    let RemoteEvent::Snapshot { live, .. } = &snapshot.event else {
        panic!("最后一帧必须是 snapshot：{frames:?}");
    };
    assert!(
        live.as_ref().and_then(|live| live.get("run")).map(Value::is_null).unwrap_or(true),
        "补推的快照里 run 必须已经不在：{snapshot:?}"
    );
    assert_eq!(snapshot.envelope.session_id, Some(1), "快照要挂回会话：{snapshot:?}");
    assert_eq!(snapshot.envelope.seq, Some(7), "快照的 seq 是切点（= run 离场那次提交）：{snapshot:?}");
}

/// 开轮：`pi.live` 刚写入 `run` —— 补一帧快照，客户端整轮第一次拿到「停止范围」。
#[test]
fn a_run_start_publication_appends_one_snapshot_with_the_run() {
    let running = json!({ "run": { "taskId": 70, "inputs": [1], "turns": 0 } });
    let publication = CommitPublication::new(
        8,
        vec![live_change(
            running.clone(),
            &[Op::Set(vec![Seg::key("run")], running["run"].clone())],
        )],
    );
    let frames = frames_of_with_source(&publication, FakeSource::new(running.clone()));
    assert_eq!(types(&frames), vec!["snapshot"], "实测 {frames:?}");
    let RemoteEvent::Snapshot { live, .. } = &frames[0].event else {
        panic!("必须补一帧 snapshot：{frames:?}");
    };
    assert_eq!(
        live.as_ref().and_then(|live| live.get("run")).and_then(|run| run.get("taskId")),
        Some(&json!(70)),
        "补推的快照里必须带 run：{frames:?}"
    );
}

/// `afterRun` 是 run 的改写（不是子路径）—— 同样要补帧，否则「跑完之后」那一组没有数据。
#[test]
fn an_after_run_rewrite_appends_a_snapshot() {
    let running = json!({ "run": { "taskId": 70, "inputs": [], "turns": 2,
                                   "afterRun": { "tasks": [701] } } });
    let publication = CommitPublication::new(
        9,
        vec![live_change(
            running.clone(),
            &[Op::Set(vec![Seg::key("run")], running["run"].clone())],
        )],
    );
    assert_eq!(types(&frames_of(&publication)), vec!["snapshot"]);
}

/// task 状态转换（`abortRequested` 就是这一种）：补帧 —— 这是「收尾中」唯一的 durable 证据。
#[test]
fn a_task_change_appends_a_snapshot_with_the_task() {
    let publication = CommitPublication::new(10, vec![task_record(701, true)]);
    let mut source = FakeSource::new(json!({ "run": { "taskId": 70 } }));
    source.tasks = vec![json!({ "id": 701, "kind": "pi.afterRun",
                                "abortRequested": true,
                                "state": { "status": "running" } })];
    let frames = frames_of_with_source(&publication, source);
    assert_eq!(types(&frames), vec!["snapshot"], "实测 {frames:?}");
    let RemoteEvent::Snapshot { tasks, .. } = &frames[0].event else {
        panic!("必须补一帧 snapshot：{frames:?}");
    };
    assert_eq!(tasks[0]["abortRequested"], json!(true));
}

/// `pi.inbox` 变化（withdraw / keep 两种 `onAbort` 就写在这份文档里）：补帧。
#[test]
fn an_inbox_change_appends_a_snapshot_with_the_queue() {
    let inbox = json!({ "items": [{ "submissionId": 51, "mode": "followUp" }] });
    let publication = CommitPublication::new(
        11,
        vec![inbox_change(
            inbox.clone(),
            &[Op::Set(vec![Seg::key("items")], inbox["items"].clone())],
        )],
    );
    let mut source = FakeSource::new(json!({}));
    source.documents = vec![json!({ "documentId": 9, "kind": "pi.inbox",
                                    "key": "inbox", "value": inbox })];
    let frames = frames_of_with_source(&publication, source);
    assert_eq!(types(&frames), vec!["snapshot"], "实测 {frames:?}");
    let RemoteEvent::Snapshot { documents, .. } = &frames[0].event else {
        panic!("必须补一帧 snapshot：{frames:?}");
    };
    assert_eq!(documents[0]["kind"], json!("pi.inbox"));
}

/// 系统任务（`conversationId = 0`，例如 `nous.dispatcher.tick`）不属于任何会话：
/// 不补快照、也不喊「session 0 不存在」（它每 5 秒提交一次，会刷屏）。
#[test]
fn a_sessionless_system_task_emits_no_snapshot() {
    let publication = CommitPublication::new(12, vec![task_record_of(0, 139239, false)]);
    assert!(frames_of(&publication).is_empty());
}

/// 同一次提交里 run 写入 + task 写入：只补**一帧**快照（去重按会话）。
#[test]
fn one_publication_appends_at_most_one_snapshot_per_session() {
    let running = json!({ "run": { "taskId": 70 } });
    let publication = CommitPublication::new(
        12,
        vec![
            live_change(
                running.clone(),
                &[Op::Set(vec![Seg::key("run")], running["run"].clone())],
            ),
            task_record(70, false),
        ],
    );
    let frames = frames_of(&publication);
    assert_eq!(types(&frames), vec!["snapshot"], "实测 {frames:?}");
}

/// 消息增量的提交（流式期间的形状）：一个多余的帧都不许有。
#[test]
fn a_streaming_message_publication_emits_no_snapshot() {
    let running = json!({ "run": { "taskId": 3, "inputs": [] } });
    let publication = CommitPublication::new(
        13,
        vec![live_change(
            running,
            &[Op::Set(vec![Seg::key("generation"), Seg::key("turns")], json!(2))],
        )],
    );
    assert!(frames_of(&publication).is_empty(), "流式增量不许补快照：{publication:?}");
}

/// run 子路径的删除不是 run 离场；快照读不出来时观察者不许抛（错误只进日志）。
#[test]
fn sub_path_removal_is_not_a_leave_and_a_missing_session_does_not_panic() {
    let publication = CommitPublication::new(
        14,
        vec![live_change(
            json!({}),
            &[Op::Remove(vec![Seg::key("run"), Seg::key("inputs")])],
        )],
    );
    assert!(frames_of(&publication).is_empty(), "子路径删除不是离场");

    // 会话不在源里（比如刚被删）：补帧静默跳过，`advance` 不许 panic。
    let hub = Hub::new();
    let observer = SessionObserver::new(hub.clone(), std::sync::Arc::new(NowhereSource));
    observer.advance(&publication, &Context::new());
}

/// 什么都读不出来的源：`snapshot` 返回 `NotFound`，观察者把它当「少一帧 + 一条日志」。
struct NowhereSource;

impl SessionSource for NowhereSource {
    fn sessions(&self) -> Result<Vec<SessionItem>> {
        Ok(Vec::new())
    }

    fn entries(&self, _session: i64) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }

    fn live_message(&self, _session: i64) -> Result<Option<Value>> {
        Ok(None)
    }

    fn snapshot_view(&self, _session: i64) -> Result<SnapshotView> {
        Err(SessionError::NotFound("nowhere".to_string()))
    }

    fn exists(&self, _session: i64) -> Result<bool> {
        Ok(false)
    }
}
