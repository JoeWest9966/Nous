//! `#170` 的判据：run 离场那次提交，观察者在同一条连接上补推一帧 `snapshot`。
//!
//! 载体是公开接缝：`SessionObserver::advance`（真观察者）+ `Hub`（真扇出）+ 假只读源。
//! 不起 HTTP —— 帧序与「补的是快照、切点是提交序」在这一层就能钉死；端到端（真 SSE 流、
//! 真 provider）在 `nous-server` 的 `turn_real_provider.rs`。
//!
//! 负向同文件：run 还在的提交（流式期间每 16ms 一发的形状）一个多余的帧都不许有 ——
//! 否则快照刷屏，客户端每秒重画整份基线。

use pi_chord::delta::codec::Encoder;
use pi_chord::delta::{Op, Seg};
use pi_durable::harness::generation::live_record;
use pi_durable::session::publish::{
    CommitChange, CommitPublication, Context, DocumentCommitChange,
};
use pi_durable::session::CommitObserver;
use pi_durable::storage::sessions::SessionItem;
use pi_durable::types::{DocumentRecord, EntryRecord};
use nous_sessions::hub::Hub;
use nous_sessions::observer::SessionObserver;
use nous_sessions::source::{SessionSource, SnapshotView};
use nous_sessions::{Result, SessionError};
use nous_wire::RemoteEvent;
use serde_json::{json, Value};

/// 只读源：一条会话（id 1），快照切点固定为 `seq`（判据要的就是「补帧带切点」）。
struct SettledSource {
    seq: Option<i64>,
}

impl SessionSource for SettledSource {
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
            // run 已离场：live 里没有 run（终态提交后的真实形状）。
            live: Some(json!({})),
            entries: Vec::new(),
            tasks: Vec::new(),
            submissions: Vec::new(),
            documents: Vec::new(),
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
fn frames_of(publication: &CommitPublication) -> Vec<nous_wire::Frame> {
    let hub = Hub::new();
    let mut receiver = hub.subscribe(1);
    let observer = SessionObserver::new(hub.clone(), std::sync::Arc::new(SettledSource { seq: Some(7) }));
    observer.advance(publication, &Context::new());
    let mut frames = Vec::new();
    while let Ok(frame) = receiver.try_recv() {
        frames.push(frame);
    }
    frames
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
    let types: Vec<&str> = frames.iter().map(|frame| frame.event.type_tag().unwrap_or("")).collect();
    assert_eq!(types, vec!["message_end", "snapshot"], "实测 {frames:?}");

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

/// run 还在的提交（流式期间的形状）：一个多余的帧都不许有。
#[test]
fn a_publication_that_keeps_the_run_emits_no_snapshot() {
    let running = json!({ "run": { "taskId": 3, "inputs": [] } });
    let publication = CommitPublication::new(
        8,
        vec![live_change(
            running,
            &[Op::Set(vec![Seg::key("run"), Seg::key("turns")], json!(2))],
        )],
    );
    let frames = frames_of(&publication);
    assert!(frames.is_empty(), "run 还在就不许补快照：{frames:?}");
}

/// run 子路径的删除不是 run 离场；快照读不出来时观察者不许抛（错误只进日志）。
#[test]
fn sub_path_removal_is_not_a_leave_and_a_missing_session_does_not_panic() {
    let publication = CommitPublication::new(
        9,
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
