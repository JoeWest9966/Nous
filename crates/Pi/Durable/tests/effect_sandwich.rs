//! 票 #134（A5）的判据：effect sandwich（intent → 副作用 → outcome）、终态原子四件事、
//! `completing` hold、`durationMs`（含 park 整段）。
//!
//! 崩溃用「同一 storage 上丢掉内存状态（drop Session/Host）再重开」模拟（协议 §3）。
//! 判据名一律带 `a5_` 前缀。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_chord::context::Context;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::{NewTask, ReserveOutcome, TaskHost, ToolExecOutput, ToolExecSpec};
use pi_durable::session::tasks::{ToolFinish, ToolFinishPlan};
use pi_durable::session::{
    CommitChange, CommitObservation, CommitObserver, CommitOptions, CommitPublication,
    DocumentCommitChange, ObserverRegistry, Session,
};
use pi_durable::tasks::{self, Replay, TaskDefinition, TaskStatus, ToolResultEntry};
use pi_durable::types::TaskRecord;
use pi_durable::{DocumentContent, DocumentPoint, EntryQuery, ScanOrder, Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-a5-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
}

fn open_host(path: &Path, clock: Arc<dyn Clock>) -> (Arc<Session>, TaskHost) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let host = TaskHost::new(session.clone(), clock);
    (session, host)
}

async fn conversation(session: &Session, id: i64) {
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": id }))],
            CommitOptions::default(),
        )
        .await
        .expect("建会话");
}

fn definition(kind: &str, version: i64) -> TaskDefinition {
    TaskDefinition::new(kind, version)
}

fn running(outcome: ReserveOutcome) -> TaskRecord {
    match outcome {
        ReserveOutcome::Running(record) => record,
        other => panic!("期望 Running，得到 {other:?}"),
    }
}

/// 建一份任务作用域文档（终态时要被退役）。
async fn task_document(session: &Session, task_id: i64, doc_id: i64) {
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: doc_id,
                record: json!({
                    "id": doc_id,
                    "kind": "pi.note",
                    "key": format!("note-{doc_id}"),
                    "scope": { "kind": "task", "taskId": task_id },
                }),
                content: DocumentContent::Base {
                    version: 1,
                    value: json!({ "hello": true }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect("建任务文档");
}

#[derive(Clone, Default)]
struct Recorder {
    publications: Arc<Mutex<Vec<CommitPublication>>>,
}

impl CommitObserver for Recorder {
    fn advance(&self, publication: &CommitPublication, _context: &Context) {
        self.publications.lock().unwrap().push(publication.clone());
    }
    fn end(&self, _end: &pi_chord::watch::WatchEnd) {}
}

fn recording_session(path: &Path) -> (Arc<Session>, TaskHost, Recorder, CommitObservation) {
    let registry = ObserverRegistry::new();
    let recorder = Recorder::default();
    let observation = registry.attach(Arc::new(recorder.clone()));
    let session = Arc::new(Session::with_observers(
        Storage::open(path).expect("打开库"),
        registry,
    ));
    let host = TaskHost::new(session.clone(), Arc::new(ManualClock::new(1_000)));
    (session, host, recorder, observation)
}

// ── 判据 1：effect sandwich 先 intent、后副作用、再 outcome；durationMs 是整段跨度 ────────────

#[tokio::test]
async fn a5_effect_sandwich_commits_intent_then_outcome_and_stamps_duration() {
    let path = temp_db("sandwich");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;

    let task = host
        .create_tool(2, json!({ "kind": "model", "assistant": 1, "callId": "call-1" }))
        .await
        .expect("建工具任务");
    assert_eq!(
        tasks::checkpoint(&running(
            host.reserve(task.id, Some(&definition("pi.tool", 1)), None)
                .await
                .unwrap()
        )),
        Some(&json!({ "phase": "call" }))
    );

    // 提交 intent：checkpoint 从 call 换成 execute，参数 / replay / 幂等键都落库。
    let intent = host
        .commit_intent(task.id, json!({ "path": "hello.txt" }), Replay::Safe, "exec-1")
        .await
        .expect("提交 intent");
    assert_eq!(
        tasks::checkpoint(&intent).and_then(|c| c.get("phase")).and_then(Value::as_str),
        Some("execute")
    );
    assert_eq!(
        tasks::checkpoint(&intent).and_then(|c| c.get("idempotencyKey")).and_then(Value::as_str),
        Some("exec-1")
    );

    // 跨一段「park / 睡眠」的跨度：把钟推到 9000，耗时必须是 8000（含整段）。
    clock.set_ms(9_000);
    let exec = |_key: String, _args: Value| async move { Ok(ToolExecOutput::text("wrote hello.txt")) };
    let finish = host
        .run_tool_task(
            task.id,
            json!({ "path": "hello.txt" }),
            Replay::Safe,
            "exec-1",
            ToolExecSpec {
                tool_call_id: "call-1".into(),
                tool_name: "write_file".into(),
            },
            exec,
        )
        .await
        .expect("跑工具");
    let finish = match finish {
        // `run_tool_task` 会重新提交 intent（同一 checkpoint，不算进度）然后提交 outcome。
        ToolFinish::Terminal(record) => record,
        other => panic!("期望 Terminal，得到 {other:?}"),
    };
    assert_eq!(tasks::status(&finish).unwrap(), TaskStatus::Terminal);
    let outcome = tasks::outcome(&finish).cloned().unwrap();
    assert_eq!(outcome.get("status").and_then(Value::as_str), Some("completed"));
    let entry_id = outcome
        .get("result")
        .and_then(|r| r.get("entryId"))
        .and_then(Value::as_i64)
        .expect("outcome 带 entryId");

    // durationMs = startedAt(1000) → result commit(9000) = 8000，含 park 整段。
    let entry = session.get_entry(entry_id).await.unwrap().expect("结果 entry");
    let duration = entry.0.model.as_ref().unwrap()[0]["durationMs"].as_i64().unwrap();
    assert_eq!(duration, 8_000, "durationMs 必须含 park 的整段跨度");
    assert_eq!(entry.0.data.as_ref().unwrap()["diagnostics"], json!([]));
    drop(host);
    drop(session);
}

// ── 判据 2：replay-safe 崩溃后重跑，副作用不重复（结果唯一） ──────────────────────────────

#[tokio::test]
async fn a5_replay_safe_reruns_after_crash_without_duplicating_the_effect() {
    let path = temp_db("safe");
    // 外部副作用用「文件里一行」模拟；幂等键是文件名，已存在就不再写第二行。
    let effect_dir = path.with_extension("effect");
    let _ = std::fs::remove_dir_all(&effect_dir);
    std::fs::create_dir_all(&effect_dir).unwrap();
    let effect_file = effect_dir.join("effect.log");
    let apply_effect = {
        let effect_file = effect_file.clone();
        move |key: &str| {
            let marker = effect_dir.join(format!("done-{key}"));
            if !marker.exists() {
                std::fs::write(&marker, b"done").unwrap();
                let mut log = std::fs::read_to_string(&effect_file).unwrap_or_default();
                log.push_str("effect\n");
                std::fs::write(&effect_file, log).unwrap();
            }
        }
    };

    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host.create_tool(2, json!({ "kind": "model", "callId": "call-2" })).await.unwrap();
    running(host.reserve(task.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    host.commit_intent(task.id, json!({ "k": 1 }), Replay::Safe, "mkdir-1")
        .await
        .unwrap();

    // 副作用已经发生（写了一次），但**还没提交 outcome**就崩溃。
    apply_effect("mkdir-1");
    assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "effect\n");
    drop(host);
    drop(session);

    // 重开：对账 → 从 execute 续跑（replay-safe → Rerun），重跑副作用（幂等键去重）。
    let (session, host) = open_host(&path, clock.clone());
    let live = host.open().await.unwrap();
    let reopened = live.iter().find(|r| r.id == task.id).unwrap();
    assert_eq!(tasks::status(reopened).unwrap(), TaskStatus::Pending);
    assert_eq!(reopened.restarts, Some(1));
    let recovery = host.recover_tool(task.id).await.unwrap();
    assert!(matches!(recovery, pi_durable::tasks::Recovery::Rerun { .. }));

    running(host.reserve(task.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    let finish = host
        .resume_tool_task(
            task.id,
            ToolExecSpec {
                tool_call_id: "call-2".into(),
                tool_name: "mkdir".into(),
            },
            {
                let apply_effect = apply_effect.clone();
                move |key, _args| {
                    apply_effect(&key);
                    async move { Ok(ToolExecOutput::text("ok")) }
                }
            },
        )
        .await
        .expect("续跑工具");
    let record = finish.record();
    assert_eq!(tasks::status(record).unwrap(), TaskStatus::Terminal);
    // 副作用只发生过一次：幂等键让重跑是空操作。
    assert_eq!(
        std::fs::read_to_string(&effect_file).unwrap(),
        "effect\n",
        "replay-safe 重跑不得重复副作用"
    );
    // 结果唯一：库里只有一条这个任务的 `pi.tool-result`。
    let read = Storage::open_read_only(&path).unwrap();
    let page = read
        .scan_entries(
            &EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: Some(ScanOrder::Ascending),
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    let results = page
        .items
        .iter()
        .filter(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some("pi.tool-result")
                && entry.get("byTaskId").and_then(Value::as_i64) == Some(task.id)
        })
        .count();
    assert_eq!(results, 1, "replay-safe 重跑后结果唯一：只有一条 pi.tool-result");
    drop(host);
    drop(session);
}

// ── 判据 3：replay-unsafe 崩溃后记 interrupted，不重跑副作用 ────────────────────────────────

#[tokio::test]
async fn a5_replay_unsafe_records_interrupted_and_never_reruns_the_effect() {
    let path = temp_db("unsafe");
    let effect_dir = path.with_extension("unsafe-effect");
    let _ = std::fs::remove_dir_all(&effect_dir);
    std::fs::create_dir_all(&effect_dir).unwrap();
    let effect_file = effect_dir.join("effect.log");
    let apply_effect = {
        let effect_file = effect_file.clone();
        move || {
            let mut log = std::fs::read_to_string(&effect_file).unwrap_or_default();
            log.push_str("effect\n");
            std::fs::write(&effect_file, log).unwrap();
        }
    };

    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    let task = host.create_tool(2, json!({ "kind": "model", "callId": "call-3" })).await.unwrap();
    running(host.reserve(task.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    host.commit_intent(task.id, json!({}), Replay::Unsafe, "rm-1").await.unwrap();

    // 不可重放的副作用发生过一次，然后崩溃（还没提交 outcome）。
    apply_effect();
    assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "effect\n");
    drop(host);
    drop(session);

    let (session, host) = open_host(&path, clock.clone());
    host.open().await.unwrap();
    let recovery = host.recover_tool(task.id).await.unwrap();
    assert!(
        matches!(recovery, pi_durable::tasks::Recovery::Interrupted { .. }),
        "unsafe 恢复必须判 interrupted，实测 {recovery:?}"
    );

    running(host.reserve(task.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    // 续跑：unsafe → 绝不调用 exec。计数器用 Arc，跨 move 闭包看得到。
    let exec_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let exec_calls_in = exec_calls.clone();
    let finish = host
        .resume_tool_task(
            task.id,
            ToolExecSpec {
                tool_call_id: "call-3".into(),
                tool_name: "rm".into(),
            },
            move |_key, _args| {
                exec_calls_in.fetch_add(1, Ordering::SeqCst);
                async move { Ok(ToolExecOutput::text("should not run")) }
            },
        )
        .await
        .expect("续跑工具");
    assert_eq!(exec_calls.load(Ordering::SeqCst), 0, "replay-unsafe 恢复不得重跑 exec");
    // 副作用只发生过一次（重开没有再来一遍）。
    assert_eq!(std::fs::read_to_string(&effect_file).unwrap(), "effect\n");

    let record = finish.record();
    assert_eq!(tasks::status(record).unwrap(), TaskStatus::Terminal);
    let outcome = tasks::outcome(record).cloned().unwrap();
    assert_eq!(outcome.get("status").and_then(Value::as_str), Some("failed"));
    let entry_id = outcome.get("result").and_then(|r| r.get("entryId")).and_then(Value::as_i64).unwrap();
    let entry = session.get_entry(entry_id).await.unwrap().expect("中断结果 entry");
    assert_eq!(entry.0.model.as_ref().unwrap()[0]["isError"], json!(true));
    let text = entry.0.model.as_ref().unwrap()[0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.contains("interrupted"), "中断结果要写明 interrupted：{text}");
    drop(host);
    drop(session);
}

// ── 判据 4：终态四件事在一次 commit；四者要么都在 ────────────────────────────────────────────

#[tokio::test]
async fn a5_terminal_transition_writes_task_entry_retire_and_submission_in_one_commit() {
    let path = temp_db("atomic-ok");
    let (session, host, recorder, _observation) = recording_session(&path);
    conversation(&session, 2).await;

    // 一条待结算的 submission（input / queued，没有 entry）。
    session
        .commit(
            vec![StorageWrite::Submission(json!({
                "id": 7000, "conversationId": 2, "type": "input", "status": "queued"
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let task = host.create_tool(2, json!({ "kind": "model", "callId": "call-4" })).await.unwrap();
    running(host.reserve(task.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    host.commit_intent(task.id, json!({}), Replay::Safe, "exec-4").await.unwrap();
    task_document(&session, task.id, 5000).await;

    let before = recorder.publications.lock().unwrap().len();
    let plan = ToolFinishPlan::completed(ToolResultEntry::text("call-4", "bash", "done")).settling(
        json!({ "id": 7000, "conversationId": 2, "type": "input", "status": "unanswered", "reason": "tool-finished" }),
    );
    let finish = host.finish_tool(task.id, plan).await.expect("终态提交");
    assert!(matches!(finish, ToolFinish::Terminal(_)));

    // **一次提交**：只多发布一份 publication，且它同时带着四类改动。
    let publications = recorder.publications.lock().unwrap().clone();
    assert_eq!(
        publications.len(),
        before + 1,
        "终态四件事必须在一次提交里（多发就是四次写）"
    );
    let last = &publications[publications.len() - 1];
    let mut saw_task = false;
    let mut saw_entry = false;
    let mut saw_retire = false;
    let mut saw_submission = false;
    for change in &last.changes {
        match change {
            CommitChange::Task(record) if record.id == task.id => saw_task = true,
            CommitChange::Entry(entry) if entry.kind == "pi.tool-result" => saw_entry = true,
            CommitChange::Document(DocumentCommitChange::Retire { record, .. })
                if record.id == 5000 =>
            {
                saw_retire = true;
            }
            CommitChange::Submission(submission) if submission.id == 7000 => {
                saw_submission = true;
            }
            _ => {}
        }
    }
    assert!(saw_task, "同一份 publication 里要有终态 task record：{last:?}");
    assert!(saw_entry, "同一份 publication 里要有结果 entry：{last:?}");
    assert!(saw_retire, "同一份 publication 里要有任务域文档退役：{last:?}");
    assert!(saw_submission, "同一份 publication 里要有 submission 结算：{last:?}");

    // 落库状态也齐全。
    let record = finish.record();
    assert_eq!(tasks::status(record).unwrap(), TaskStatus::Terminal);
    assert!(session.snapshot(5000).await.unwrap().is_none(), "任务域文档已退役");

    let read = Storage::open_read_only(&path).unwrap();
    let submission = read
        .submissions(2)
        .unwrap()
        .into_iter()
        .find(|s| s.get("id").and_then(Value::as_i64) == Some(7000))
        .unwrap();
    assert_eq!(submission.get("status").and_then(Value::as_str), Some("unanswered"));
    drop(host);
    drop(session);
}

// ── 判据 4（负）：任意一条写在事务里抛错 → 四者都不在（没有半套） ─────────────────────────────

#[tokio::test]
async fn a5_terminal_transition_rolls_back_all_four_when_one_write_throws() {
    let path = temp_db("atomic-fail");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    session
        .commit(
            vec![StorageWrite::Submission(json!({
                "id": 7000, "conversationId": 2, "type": "input", "status": "queued"
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let task = host.create_tool(2, json!({ "kind": "model", "callId": "call-5" })).await.unwrap();
    running(host.reserve(task.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    host.commit_intent(task.id, json!({}), Replay::Safe, "exec-5").await.unwrap();
    task_document(&session, task.id, 5000).await;

    let plan = ToolFinishPlan::completed(ToolResultEntry::text("call-5", "bash", "done")).settling(
        json!({ "id": 7000, "conversationId": 2, "type": "input", "status": "unanswered", "reason": "tool-finished" }),
    );
    let (_record, held, mut writes) = host.tool_finish_writes(task.id, plan).await.expect("构造批次");
    assert!(!held, "没有自有工作时不该 hold");
    let entry_id = writes
        .iter()
        .find_map(|write| match write {
            StorageWrite::Entry(entry) => entry.get("id").and_then(Value::as_i64),
            _ => None,
        })
        .expect("批次里有结果 entry");

    // 失败注入：混进一条非法 status 的 task——`CHECK (status IN (...))` 在事务 flush 时抛错，
    // 让**整批**回滚。四件事里任意一条抛错，另外三条也都不该落库。
    writes.push(StorageWrite::Task(json!({
        "id": 9_000_000,
        "conversationId": 2,
        "kind": "poison",
        "version": 1,
        "input": {},
        "background": false,
        "abortRequested": false,
        "state": { "status": "poison" },
    })));
    let result = session.commit(writes, CommitOptions::default()).await;
    assert!(result.is_err(), "非法 status 必须让整批事务抛错");
    drop(host);
    drop(session);

    // 重开验四者都不在。
    let read = Storage::open_read_only(&path).unwrap();
    // 1. task 仍在跑（不是 terminal）——终态 record 没落。
    let record = read
        .tasks(2)
        .unwrap()
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_i64) == Some(task.id))
        .expect("工具任务还在");
    assert_eq!(
        record.get("state").and_then(|s| s.get("status")).and_then(Value::as_str),
        Some("running"),
        "终态 task record 不应落库"
    );
    // 2. 结果 entry 没落。
    assert!(read.entry(entry_id).unwrap().is_none(), "结果 entry 不应落库");
    // 3. 任务域文档没退役。
    assert!(
        read.materialize(5000, DocumentPoint::Current).unwrap().is_some(),
        "任务域文档不应被退役"
    );
    // 4. submission 没结算。
    let submission = read
        .submissions(2)
        .unwrap()
        .into_iter()
        .find(|s| s.get("id").and_then(Value::as_i64) == Some(7000))
        .unwrap();
    assert_eq!(
        submission.get("status").and_then(Value::as_str),
        Some("queued"),
        "submission 不应被结算"
    );
}

// ── 判据 5：completing hold——自有工作还活着先 hold，只落 entry/submission；终态后补 finalize ──

#[tokio::test]
async fn a5_completing_hold_defers_terminal_record_and_document_retirement() {
    let path = temp_db("hold");
    let clock = Arc::new(ManualClock::new(1_000));
    let (session, host) = open_host(&path, clock.clone());
    conversation(&session, 2).await;
    session
        .commit(
            vec![StorageWrite::Submission(json!({
                "id": 7100, "conversationId": 2, "type": "input", "status": "queued"
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let parent = host.create_tool(2, json!({ "kind": "model", "callId": "call-6" })).await.unwrap();
    running(host.reserve(parent.id, Some(&definition("pi.tool", 1)), None).await.unwrap());
    host.commit_intent(parent.id, json!({}), Replay::Safe, "exec-6").await.unwrap();
    task_document(&session, parent.id, 6000).await;

    // 父任务拥有一个还活着（pending）的子任务 = 普通自有工作。
    let child = host
        .create(NewTask {
            owner: Some(parent.id),
            ..NewTask::new(2, "pi.tool", json!({ "phase": "call" }))
        })
        .await
        .expect("建子任务");
    assert_eq!(tasks::status(&child).unwrap(), TaskStatus::Pending);

    let plan = ToolFinishPlan::completed(ToolResultEntry::text("call-6", "subagent", "spawned")).settling(
        json!({ "id": 7100, "conversationId": 2, "type": "input", "status": "unanswered", "reason": "spawned" }),
    );
    let hold = host.finish_tool(parent.id, plan).await.expect("先落 hold");
    let ToolFinish::Completing(held) = hold else {
        panic!("自有工作还活着必须先 completing hold，实测 {hold:?}");
    };
    assert_eq!(tasks::status(&held).unwrap(), TaskStatus::Completing);
    // hold 已落：结果 entry + submission。
    let outcome = tasks::outcome(&held).cloned().unwrap();
    let entry_id = outcome.get("result").and_then(|r| r.get("entryId")).and_then(Value::as_i64).unwrap();
    assert!(session.get_entry(entry_id).await.unwrap().is_some(), "hold 时结果 entry 已落");
    let read = Storage::open_read_only(&path).unwrap();
    assert_eq!(
        read.submissions(2).unwrap().into_iter()
            .find(|s| s.get("id").and_then(Value::as_i64) == Some(7100)).unwrap()
            .get("status").and_then(Value::as_str),
        Some("unanswered"),
        "hold 时 submission 已结算"
    );
    // hold **不**退役文档、**不**写终态记录。
    assert!(session.snapshot(6000).await.unwrap().is_some(), "hold 时文档仍在世");
    drop(read);

    // 自有工作排干：子任务终态。
    host.terminate(child.id, json!({ "status": "completed", "result": null }))
        .await
        .expect("子任务终态");

    let finalized = host.finalize_completing(parent.id).await.expect("finalize");
    assert_eq!(tasks::status(&finalized).unwrap(), TaskStatus::Terminal);
    assert!(session.snapshot(6000).await.unwrap().is_none(), "finalize 后任务域文档退役");
    drop(host);
    drop(session);
}
