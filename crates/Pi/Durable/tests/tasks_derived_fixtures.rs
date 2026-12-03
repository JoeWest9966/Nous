//! 票 #157 判据 11：**Desk 可消费的 snapshot 夹具**（#156 未落地，先由引擎侧给出结构）。
//!
//! 四个场景各出一份 JSON，放在 `tests/fixtures/s157/`：
//!
//! | 文件 | 场景 |
//! |---|---|
//! | `blocked_missing_task.json` | 定义卸载 → `blocked: missing_task` |
//! | `blocked_task_too_old.json` | 记录版本高于定义 → `blocked: task_too_old` |
//! | `blocked_migration_failed.json` | 迁移失败 → `blocked: migration_failed` + `migration_failed` 报告 |
//! | `orphaned_tool.json` | 工具任务被 orphaned → 终态 `orphaned` + reason + 槽 `done` |
//!
//! 每份都是**自描述**的：
//!
//! ```json
//! { "scenario": "...", "taskGraph": { "tasks": { "1": {...} } },
//!   "reports": [ {...} ], "terminal": [ {...} ], "live": {...} }
//! ```
//!
//! `taskGraph` 就是 [`Scheduler::task_graph`] 的投影（spec §9.4），`reports` 是
//! `migration_failed` / `task_outdated` 的线格式（spec §10.1）。Desk 只消费这两样，不自己推
//! Registry（票面边界）。
//!
//! 另两条判据也在这里：**重放同 id 不重复**、**reopen 后 reason 不丢失**。
//!
//! 重新生成夹具：`S157_PRINT_FIXTURES=1 cargo test -p pi-durable --test tasks_derived_fixtures -- --nocapture`，
//! 把 stdout 里的 `=== fixture <name> ===` 段拷进对应文件（生成器与判据是同一段代码）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::tasks::NewTask;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::{
    AbortOutcome, FnPhase, HandlerFut, MigratedTask, PhaseHandler, RecordingReports, RestartLimit,
    Scheduler, StaticRegistry, TaskMigrator, TaskRegistry, TaskRuntime, TaskSpec,
};
use pi_durable::types::TaskRecord;
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-s157-fixture-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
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

fn phase<F>(f: F) -> Arc<dyn PhaseHandler>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync + 'static,
{
    Arc::new(FnPhase(f))
}

fn noop_abort() -> Arc<dyn pi_durable::tasks::AbortHandler> {
    Arc::new(pi_durable::tasks::FnAbort(|_t, _rt| {
        Box::pin(async { Ok(()) }) as HandlerFut
    }))
}

fn spec(name: &str, version: i64) -> Arc<TaskSpec> {
    Arc::new(TaskSpec::new(
        name,
        version,
        [(
            "run".to_string(),
            phase(|_t, _rt| Box::pin(async { Ok(()) })),
        )],
        noop_abort(),
    ))
}

async fn open(
    path: &Path,
    registry: Arc<dyn TaskRegistry>,
    reports: Arc<RecordingReports>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let scheduler = Scheduler::open_with_reports(
        session.clone(),
        clock,
        registry,
        RestartLimit::default(),
        reports,
    )
    .await
    .expect("打开调度器");
    (session, scheduler)
}

/// 一份 Desk 夹具：任务图 + 报告 + 终态回执 + `pi.live`。
async fn snapshot(scheduler: &Scheduler, reports: &RecordingReports, scenario: &str) -> Value {
    let graph = scheduler.task_graph().await.expect("任务图").as_value();
    let mut terminal = Vec::new();
    for item in scheduler.inspect().await.expect("inspect") {
        if let Some(record) = scheduler.host().load(item.id).await.expect("读任务") {
            let status = record
                .state
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if status == "terminal" {
                terminal.push(terminal_node(&record));
            }
        }
    }
    json!({
        "scenario": scenario,
        "taskGraph": graph,
        "reports": reports.values(),
        "terminal": terminal,
    })
}

fn terminal_node(record: &TaskRecord) -> Value {
    json!({
        "id": record.id,
        "kind": record.kind,
        "conversationId": record.conversation_id,
        "abortRequested": record.abort_requested,
        "state": record.state,
    })
}

/// 图上唯一一个节点的键（判据不写死 id：分配器是库里的）。
fn only_node(graph: &Value) -> Value {
    let tasks = graph["tasks"].as_object().expect("tasks 是对象");
    assert_eq!(tasks.len(), 1, "{graph}");
    tasks.values().next().cloned().expect("一个节点")
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/s157")
}

/// 比对（缺文件 = 未完成，不 SKIP）；`S157_PRINT_FIXTURES=1` 时打印可拷贝的 JSON。
fn check(name: &str, produced: &Value) {
    let pretty = serde_json::to_string_pretty(produced).unwrap();
    if std::env::var("S157_PRINT_FIXTURES").is_ok() {
        println!("=== fixture {name} ===\n{pretty}\n=== end {name} ===");
        return;
    }
    let path = fixtures_dir().join(format!("{name}.json"));
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "缺夹具 {}（{error}）。用 S157_PRINT_FIXTURES=1 生成。\n实际值：\n{pretty}",
            path.display()
        )
    });
    let expected: Value = serde_json::from_str(&expected).expect("夹具是合法 JSON");
    assert_eq!(produced, &expected, "夹具 {name} 漂了");
}

// ── 场景 1：missing_task ──────────────────────────────────────────────────

#[tokio::test]
async fn s157_fixture_blocked_missing_task() {
    let path = temp_db("missing");
    let reports = RecordingReports::new();
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, reports.clone()).await;
    conversation(&session, 2).await;
    scheduler
        .host()
        .create(NewTask::new(2, "demo.worker", json!({ "phase": "run" })))
        .await
        .expect("建任务");
    scheduler.drive().await.expect("调度");
    let produced = snapshot(&scheduler, &reports, "blocked_missing_task").await;
    // reason 是派生的：任务仍在图上（pending），节点带 blocked。
    let node = only_node(&produced["taskGraph"]);
    assert_eq!(node["blocked"], "missing_task");
    assert_eq!(node["state"]["status"], "pending");
    check("blocked_missing_task", &produced);

    // reopen 后 reason 不丢失：同一份库、同一份 Registry → 同一张图。
    drop(scheduler);
    drop(session);
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (_session, reopened) = open(&path, registry, reports.clone()).await;
    let after = snapshot(&reopened, &reports, "blocked_missing_task").await;
    assert_eq!(after["taskGraph"], produced["taskGraph"], "reopen 后 reason 不丢失");
}

// ── 场景 2：task_too_old ──────────────────────────────────────────────────

#[tokio::test]
async fn s157_fixture_blocked_task_too_old() {
    let path = temp_db("too-old");
    let reports = RecordingReports::new();
    let registry = Arc::new(StaticRegistry::new(vec![spec("demo.worker", 1)]));
    let (session, scheduler) = open(&path, registry, reports.clone()).await;
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "demo.worker", json!({ "phase": "run" }));
    new.version = 2;
    scheduler.host().create(new).await.expect("建任务");
    scheduler.drive().await.expect("调度");
    let produced = snapshot(&scheduler, &reports, "blocked_task_too_old").await;
    assert_eq!(only_node(&produced["taskGraph"])["blocked"], "task_too_old");
    check("blocked_task_too_old", &produced);
}

// ── 场景 3：migration_failed（带报告） ────────────────────────────────────

struct FailingMigrator;

impl TaskMigrator for FailingMigrator {
    fn step(
        &self,
        _from: i64,
        _input: &Value,
        _checkpoint: &Value,
    ) -> Option<Result<MigratedTask, String>> {
        Some(Err("migrate threw".to_string()))
    }
}

#[tokio::test]
async fn s157_fixture_blocked_migration_failed_with_its_report() {
    let path = temp_db("migration");
    let reports = RecordingReports::new();
    let definition = Arc::new(
        TaskSpec::new(
            "demo.worker",
            2,
            [(
                "run".to_string(),
                phase(|_t, _rt| Box::pin(async { Ok(()) })),
            )],
            noop_abort(),
        )
        .with_migrator(Arc::new(FailingMigrator)),
    );
    let registry = Arc::new(StaticRegistry::new(vec![definition]).with_owner("demo.worker", "demo-ext"));
    let (session, scheduler) = open(&path, registry, reports.clone()).await;
    conversation(&session, 2).await;
    let mut new = NewTask::new(2, "demo.worker", json!({ "phase": "run" }));
    new.version = 1;
    scheduler.host().create(new).await.expect("建任务");
    scheduler.drive().await.expect("调度");
    let produced = snapshot(&scheduler, &reports, "blocked_migration_failed").await;
    assert_eq!(
        only_node(&produced["taskGraph"])["blocked"],
        "migration_failed"
    );
    assert_eq!(produced["reports"][0]["kind"], "migration_failed");
    assert_eq!(produced["reports"][0]["extension"], "demo-ext");
    check("blocked_migration_failed", &produced);
}

// ── 场景 4：terminal orphaned（工具任务 + 槽收尾） ─────────────────────────

#[tokio::test]
async fn s157_fixture_terminal_orphaned_tool() {
    let path = temp_db("orphaned");
    let reports = RecordingReports::new();
    let registry = Arc::new(StaticRegistry::new(Vec::<Arc<TaskSpec>>::new()));
    let (session, scheduler) = open(&path, registry, reports.clone()).await;
    conversation(&session, 2).await;
    // 一条在跑的 pi.tool + 它的 `pi.live` 槽（与生产同一份形状）。
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 100,
                record: pi_durable::harness::generation::live_record(100, 2),
                content: DocumentContent::Base {
                    version: 0,
                    value: json!({}),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect("pi.live");
    let task = scheduler
        .host()
        .create(NewTask::new(2, "pi.tool", json!({ "phase": "execute" })))
        .await
        .expect("建工具任务");
    scheduler
        .commit_writes(vec![StorageWrite::DocumentChange {
            id: 100,
            content: DocumentContent::Base {
                version: 0,
                value: json!({
                    "tools": [{
                        "callId": "call-1",
                        "name": "demo",
                        "status": "running",
                        "taskId": task.id
                    }],
                }),
            },
        }])
        .await
        .expect("写 pi.live");

    // 重放同一个 abort 两次：只有一个终态回执，不重复写。
    assert_eq!(
        scheduler.abort_task(task.id).await.expect("abort"),
        AbortOutcome::Terminal
    );
    assert_eq!(
        scheduler.abort_task(task.id).await.expect("abort again"),
        AbortOutcome::Terminal
    );
    let live = scheduler
        .read_document(100)
        .await
        .expect("读 pi.live")
        .expect("在")
        .value;
    let record = scheduler.host().load(task.id).await.expect("读").expect("在");
    let mut produced = snapshot(&scheduler, &reports, "orphaned_tool").await;
    produced["terminal"] = json!([terminal_node(&record)]);
    produced["live"] = live;
    assert_eq!(produced["terminal"][0]["state"]["outcome"]["status"], "orphaned");
    assert_eq!(
        produced["terminal"][0]["state"]["outcome"]["reason"],
        "missing_task"
    );
    assert_eq!(produced["live"]["tools"][0]["status"], "done");
    assert_eq!(produced["taskGraph"]["tasks"], json!({}), "终态任务不在图上");
    check("orphaned_tool", &produced);
}
