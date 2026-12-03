//! 修复票 fixspec 的判据（评审规格轴 ③④）：
//!
//! - ③ `Scheduler::abort_conversation` / 级联 **撤排队输入**（§5.4：`Conversation.abort()`
//!   withdraws queued inputs；`onAbort: "keep"` 例外；排队 write 留着；级联到达的每个会话
//!   都撤，取消任务自己的会话不撤）。
//! - ④ 调度器自写结局（`orphaned` / `faulted`）的 builtin 结算带**已提交 partial →
//!   aborted `pi.assistant` entry** 与 **task-scoped documents retire**（§5.4 末段）。
//!
//! 判据名一律带 `fixspec_` 前缀。时间走 [`ManualClock`]；读库一律另开只读 Storage
//! （`Session.storage` 是私有的）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::submissions;
use pi_durable::session::tasks::NewTask;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::{
    AbortHandler, FnAbort, FnPhase, HandlerFut, PhaseHandler, Scheduler,
    StaticRegistry, TaskRegistry, TaskRuntime, TaskSpec,
};
use pi_durable::types::{OnAbort, SubmissionDraft, TaskRecord, WhenBusy};
use pi_durable::{DocumentContent, Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

const CONVERSATION: i64 = 2;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-fixspec-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

async fn conversation(session: &Session, id: i64) {
    let outcome = session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": id }))],
            CommitOptions::default(),
        )
        .await
        .expect("建会话");

}

fn phase<F>(f: F) -> Arc<dyn PhaseHandler>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync + 'static,
{
    Arc::new(FnPhase(f))
}

fn abort<F>(f: F) -> Arc<dyn AbortHandler>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync + 'static,
{
    Arc::new(FnAbort(f))
}

fn spec(
    name: &str,
    phases: Vec<(&str, Arc<dyn PhaseHandler>)>,
    abort: Arc<dyn AbortHandler>,
) -> Arc<TaskSpec> {
    Arc::new(TaskSpec::new(
        name,
        1,
        phases.into_iter().map(|(key, value)| (key.to_string(), value)),
        abort,
    ))
}

async fn open(path: &Path, registry: Arc<dyn TaskRegistry>) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let scheduler = Scheduler::open_default(session.clone(), Arc::new(ManualClock::new(1_000)), registry)
        .await
        .expect("打开调度器");
    (session, scheduler)
}

async fn load(scheduler: &Scheduler, id: i64) -> TaskRecord {
    scheduler
        .host()
        .load(id)
        .await
        .expect("读任务")
        .expect("任务存在")
}

/// 忙会话场景（任意会话）：pi.live.run 指向一条活 generation + 一条 placed 的 input submission。
/// 三样 id（live 文档 / user entry / submission）都现铸 —— 硬编码会与前面 mint 走的
/// 任务 id 相撞（#159 评审：不用算术拼候选 id）。
async fn busy_scene(session: &Session, conversation: i64, task_id: i64) {
    let live_id = session.mint_id().await.expect("live 号");
    let entry_id = session.mint_id().await.expect("entry 号");
    let submission_id = session.mint_id().await.expect("submission 号");
    let outcome = session
        .commit(
            vec![
                StorageWrite::DocumentCreate {
                    id: live_id,
                    record: pi_durable::harness::generation::live_record(live_id, conversation),
                    content: DocumentContent::Base {
                        version: 0,
                        value: json!({
                            "run": { "taskId": task_id, "inputs": [submission_id], "turns": 0 },
                        }),
                    },
                },
                StorageWrite::Entry(json!({
                    "id": entry_id,
                    "conversationId": conversation,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hi", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": submission_id,
                    "conversationId": conversation,
                    "type": "input",
                    "status": "placed",
                    "entry": entry_id,
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .expect("忙会话场景");
    if outcome.refused.is_some() {
        panic!("busy_scene 提交被拒：{:?}", outcome.refused);
    }
}

/// 读一条 submission 记录（只读 Storage）。
async fn submission_of(path: &Path, id: i64) -> Value {
    let storage = Storage::open_read_only(path).unwrap();
    storage
        .submission(id)
        .unwrap()
        .unwrap_or(json!(null))
}

/// 读一条会话的 inbox 里排着的 submission id（升序）。
async fn queued_ids(path: &Path, conversation: i64) -> Vec<i64> {
    let storage = Storage::open_read_only(path).unwrap();
    let address = json!({
        "kind": "pi.inbox",
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let Some(record) = storage
        .find_document(&address, pi_durable::storage::documents::DocumentPoint::Current)
        .unwrap()
    else {
        return Vec::new();
    };
    let doc = storage
        .materialize(record["id"].as_i64().expect("id"), pi_durable::storage::documents::DocumentPoint::Current)
        .unwrap()
        .unwrap();
    pi_durable::harness::inbox::items_of(&doc.value)
        .into_iter()
        .map(|item| item.id())
        .collect()
}

/// 给一条 busy 会话排一条 input（走 D1 的准入：忙 → 进 inbox，submission queued）。
async fn queue_input(
    session: &Session,
    path: &Path,
    conversation: i64,
    content: &str,
    request_id: Option<String>,
    on_abort: Option<OnAbort>,
) -> i64 {
    let draft = SubmissionDraft::Input {
        content: json!(content),
        when_busy: Some(WhenBusy::FollowUp),
        when_idle: None,
        on_abort,
        entry: None,
        request_id,
        notify: None,
    };
    let outcome = submissions::admit(session, conversation, &draft)
        .await
        .expect("忙时准入 = 排队");
    assert_eq!(outcome.status, pi_durable::types::SubmissionStatus::Queued);
    outcome.id
}

// ── 判据 ③-1：Conversation.abort() 撤排队输入；onAbort:"keep" 留着 ──────────────────

#[tokio::test]
async fn fixspec_conversation_abort_withdraws_queued_inputs_but_keeps_on_abort_keep() {
    let path = temp_db("abort-withdraw");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, CONVERSATION).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("建 generation 任务");
    busy_scene(&session, CONVERSATION, task.id).await;

    let plain = queue_input(&session, &path, CONVERSATION, "普通排队", Some("fs-1".into()), None)
        .await;
    let kept = queue_input(
        &session,
        &path,
        CONVERSATION,
        "留着的那条",
        Some("fs-2".into()),
        Some(OnAbort::Keep),
    )
    .await;
    // 撤之前：两条都在队列里。
    assert_eq!(queued_ids(&path, CONVERSATION).await.len(), 2, "两条都排着");

    scheduler
        .abort_conversation(CONVERSATION, false)
        .await
        .expect("会话 abort");

    // 普通那条：unanswered + reason aborted，移出 inbox。
    let record = submission_of(&path, plain).await;
    assert_eq!(record["status"], json!("unanswered"));
    assert_eq!(record["reason"], json!("aborted"));
    // onAbort:"keep"：还排着。
    let kept_record = submission_of(&path, kept).await;
    assert_eq!(kept_record["status"], json!("queued"), "keep 的不动");
    let items = queued_ids(&path, CONVERSATION).await;
    assert_eq!(items.len(), 1, "队列里只剩 keep 那一条");
    assert_eq!(items[0], kept);
}

// ── 判据 ③-2：background:true 撤遍历到达的每个会话的排队输入 ─────────────────────────

#[tokio::test]
async fn fixspec_background_abort_withdraws_every_reached_conversation() {
    let path = temp_db("abort-bg");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, CONVERSATION).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("建任务");
    busy_scene(&session, CONVERSATION, task.id).await;

    // 会话 3 也是忙的（它才排得进队），并挂在任务 T 下：会话行是 INSERT（重复写会被拒），
    // id 由 `Session::mint_id` 取 —— 显式写死 id 会撞任务 mint 走的号。
    let conv3 = session.mint_id().await.expect("会话 3 的号");
    session
        .commit(
            vec![StorageWrite::Conversation(json!({
                "id": conv3,
                "owner": { "conversationId": CONVERSATION, "taskId": task.id },
            }))],
            CommitOptions::default(),
        )
        .await
        .expect("会话 3 挂 owner");

    let inner = scheduler
        .host()
        .create(NewTask::new(conv3, "pi.generation", json!({ "phase": "request", "attempt": 1 })))
        .await
        .expect("会话 3 的活任务");
    busy_scene(&session, conv3, inner.id).await;

    let in_2 = queue_input(&session, &path, CONVERSATION, "会话 2 的", Some("fs-3".into()), None)
        .await;
    let in_3 = queue_input(&session, &path, conv3, "会话 3 的", Some("fs-4".into()), None).await;
    let _ = (in_2, in_3);

    scheduler
        .abort_conversation(CONVERSATION, true)
        .await
        .expect("跨背景 abort");

    let r2 = submission_of(&path, in_2).await;
    assert_eq!(r2["status"], json!("unanswered"), "被 abort 的会话撤输入");
    assert_eq!(r2["reason"], json!("aborted"));
    let r3 = submission_of(&path, in_3).await;
    assert_eq!(r3["status"], json!("unanswered"), "遍历到达的会话同样撤");
    assert_eq!(r3["reason"], json!("aborted"));
    assert!(queued_ids(&path, CONVERSATION).await.is_empty(), "会话 2 队列清空");
    assert!(queued_ids(&path, conv3).await.is_empty(), "会话 3 队列清空");
}

// ── 判据 ③-3：级联撤级联到达会话的排队输入；取消任务自己的会话不撤 ───────────────────

#[tokio::test]
async fn fixspec_cascade_withdraws_reached_conversations_but_not_the_owners_own() {
    let path = temp_db("cascade-withdraw");
    // 注册一个 extension kind：级联目标能跑 abort handler（真 abort → aborted 而不是 orphaned）。
    let done = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    // 断言用的那一份：闭包要 move 捕获 `done`（'static），原变量留给断言。
    let observed = done.clone();
    let spec = spec(
        "ext.worker",
        vec![("run", phase(|_t, _rt| Box::pin(async move { Ok(()) })))],
        abort(move |_t, _rt| {
            let value = done.clone();
            Box::pin(async move {
                value.lock().unwrap().push("aborted".into());
                Ok(())
            })
        })
    );
    let registry = Arc::new(StaticRegistry::new(vec![spec]));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, CONVERSATION).await;

    // 取消 owner：会话 2 的任务 O（带 abort mark = 取消意图）。
    let owner = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "ext.owner",
            json!({ "phase": "run" }),
        ))
        .await
        .expect("建 owner");
    scheduler
        .host()
        .set_abort(owner.id, None)
        .await
        .expect("给 owner 打取消 mark");
    // 级联目标：会话 3（由 O 拥有）—— 先 mint 号再写行（会话行是 INSERT，显式 id
    // 撞上已 mint 的任务 id 会被拒）；要在会话 3 的任务创建之前。
    let conv3 = session.mint_id().await.expect("会话 3 的号");
    session
        .commit(
            vec![StorageWrite::Conversation(json!({
                "id": conv3,
                "owner": { "conversationId": CONVERSATION, "taskId": owner.id },
            }))],
            CommitOptions::default(),
        )
        .await
        .expect("会话 3 挂在 owner 下");
    scheduler
        .host()
        .create(NewTask::new(conv3, "ext.worker", json!({ "phase": "run" })))
        .await
        .expect("建级联目标");
    // 两个会话都得忙，排队输入才进 inbox（会话 2 用一条占位 generation 当 run）。
    let own_run = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("会话 2 的占位 run");
    busy_scene(&session, CONVERSATION, own_run.id).await;
    let inner = scheduler
        .host()
        .create(NewTask::new(conv3, "pi.generation", json!({ "phase": "request", "attempt": 1 })))
        .await
        .expect("会话 3 的占位 run");
    busy_scene(&session, conv3, inner.id).await;
    // 排队输入：会话 3（级联到达）一条；会话 2（owner 自己的）一条。
    let _in_3 = queue_input(&session, &path, conv3, "排队", Some("fs-5".into()), None).await;
    let _in_2 = queue_input(&session, &path, CONVERSATION, "排队", Some("fs-6".into()), None).await;

    // 驱动一轮：reconcile 派生级联 mark（会话 3 的任务被标）→ 级联会话撤排队输入。
    scheduler.run_once().await.expect("跑一轮");

    // 会话 3 的那条：unanswered/aborted（撤了）—— 按 requestId 找。
    let withdrawn_3 = {
        let storage = Storage::open_read_only(&path).unwrap();
        storage
            .submissions(conv3)
            .unwrap()
            .into_iter()
            .find(|r| r.get("requestId").and_then(Value::as_str) == Some("fs-5"))
            .map(|r| {
                r.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("missing")
                    .to_string()
            })
    };
    assert_eq!(
        withdrawn_3.as_deref(),
        Some("unanswered"),
        "级联到达的会话撤排队输入"
    );
    // owner 自己的会话 2：留着（级联从它之下开始）。
    let own = {
        let storage = Storage::open_read_only(&path).unwrap();
        storage
            .submissions(CONVERSATION)
            .unwrap()
            .into_iter()
            .find(|r| r.get("requestId").and_then(Value::as_str) == Some("fs-6"))
            .and_then(|r| r.get("status").and_then(Value::as_str).map(str::to_string))
    };
    assert_eq!(own.unwrap_or_else(|| "missing".to_string()), "queued", "取消任务自己的会话不撤");
    assert_eq!(observed.lock().unwrap().len(), 1, "级联目标的 abort handler 跑了一次");
}

// ── 判据 ④-1：orphaned generation 把已提交 partial 落成 aborted pi.assistant entry ────

#[tokio::test]
async fn fixspec_orphaned_generation_converts_committed_partial_into_an_aborted_entry() {
    let path = temp_db("orphan-partial");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, CONVERSATION).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("建 generation 任务");
    session
        .commit(
            vec![
                StorageWrite::DocumentCreate {
                    id: 900,
                    record: pi_durable::harness::generation::live_record(900, CONVERSATION),
                    content: DocumentContent::Base {
                        version: 0,
                        value: json!({
                            "run": { "taskId": task.id, "inputs": [200], "turns": 0 },
                            "generation": {
                                "attempt": 1,
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": "半截回答" }],
                                    "stopReason": "stop",
                                },
                            },
                        }),
                    },
                },
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": CONVERSATION,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hi", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": CONVERSATION,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .expect("场景");

    scheduler.abort_task(task.id).await.expect("abort → orphaned");
    let record = load(&scheduler, task.id).await;
    assert_eq!(record.state["outcome"]["status"], json!("orphaned"));

    // 已提交的 partial 落成一条 aborted pi.assistant entry（§5.4 / §8.3）。
    let entries = {
        let storage = Storage::open_read_only(&path).unwrap();
        use pi_durable::{EntryQuery, ScanOrder};
        let scan = storage
            .scan_entries(
                &EntryQuery {
                    conversation_id: CONVERSATION,
                    min_entry_id: None,
                    max_entry_id: None,
                    order: Some(ScanOrder::Ascending),
                },
                100,
                None,
            )
            .unwrap()
            .unwrap();
        if scan.items.is_empty() {
            panic!("orphaned 结算没写 entry：entries 为空");
        }
        scan.items
    };
    let aborted = entries
        .iter()
        .find(|entry| entry.get("kind").and_then(Value::as_str) == Some("pi.assistant"))
        .expect("有一条 aborted assistant entry");
    assert_eq!(
        aborted["model"][0]["stopReason"],
        json!("aborted"),
        "partial 转成的 entry 带 aborted 结局"
    );
    assert_eq!(
        aborted["model"][0]["content"][0]["text"],
        json!("半截回答"),
        "正文是库里那份 partial"
    );

    // live 收尾：generation 清掉、run 删掉、输入 unanswered。
    let live = scheduler
        .read_document(900)
        .await
        .expect("读 live")
        .expect("live 在");
    assert!(live.value.get("generation").is_none(), "generation 清掉");
    assert!(live.value.get("run").is_none(), "run 删掉");
    let submission = submission_of(&path, 200).await;
    assert_eq!(submission["status"], json!("unanswered"));
}

// ── 判据 ④-2：orphaned 退役 task-scoped documents（§3 / §5.4） ───────────────────────

#[tokio::test]
async fn fixspec_orphaned_generation_retires_its_task_scoped_documents() {
    let path = temp_db("orphan-docs");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, CONVERSATION).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("建 generation 任务");
    let doc_id = 9001;
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::DocumentCreate {
                    id: doc_id,
                    record: json!({
                        "id": doc_id,
                        "kind": "pi.tool.nested-call",
                        "key": "a",
                        "scope": { "kind": "task", "taskId": task.id },
                    }),
                    content: DocumentContent::Base {
                        version: 1,
                        value: json!({ "kind": "nested", "taskId": task.id + 1 }),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .expect("建 task-scoped 文档");

    scheduler.abort_task(task.id).await.expect("abort → orphaned");

    // 退役后 Current 查不到它（§3：task 文档随任务终态原子退役）。
    let storage = Storage::open_read_only(&path).unwrap();
    let address = json!({
        "kind": "pi.tool.nested-call",
        "scope": { "kind": "task", "taskId": task.id },
        "key": "a",
    });
    let current = storage
        .find_document(&address, pi_durable::storage::documents::DocumentPoint::Current)
        .unwrap();
    assert!(current.is_none(), "task-scoped 文档随 orphaned 一起退役");
}

/// busy_scene 的自检：写完之后按地址能读回 `pi.live`，且 `run.taskId` 指回那条任务。
#[tokio::test]
async fn fixspec_debug_busy_scene_reads_back() {
    let path = temp_db("debug-busy");
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry).await;
    conversation(&session, CONVERSATION).await;
    let task = scheduler
        .host()
        .create(NewTask::new(
            CONVERSATION,
            "pi.generation",
            json!({ "phase": "request", "attempt": 1 }),
        ))
        .await
        .expect("建任务");
    busy_scene(&session, CONVERSATION, task.id).await;
    let storage = Storage::open_read_only(&path).unwrap();
    let address = json!({
        "kind": "pi.live",
        "scope": { "kind": "conversation", "conversationId": CONVERSATION },
    });
    let found = storage
        .find_document(&address, pi_durable::storage::documents::DocumentPoint::Current)
        .unwrap()
        .expect("pi.live 按地址读得回");
    let doc = storage
        .materialize(
            found["id"].as_i64().unwrap(),
            pi_durable::storage::documents::DocumentPoint::Current,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        doc.value["run"]["taskId"],
        json!(task.id),
        "busy_scene 写的 run 指向那条任务"
    );
}
