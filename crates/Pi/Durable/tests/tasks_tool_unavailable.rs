//! 票 #157 §4 的判据：`tool_unavailable` 的全部分支（**不是**第四种 blocked reason）。
//!
//! | 场景 | 结局 | 本文件的判据 |
//! |---|---|---|
//! | 请求里没提供（`unoffered`） | `tool_unavailable`，不解析、不执行 | `s157_an_unoffered_call_...` |
//! | prepare 后实现消失（解析失败） | `tool_unavailable`，结果仍过 `afterTool` | `s157_a_tool_that_no_longer_resolves_...` |
//! | park 醒来实现消失 | `tool_unavailable`，**不跑 `cancel`** | `s157_a_parked_tool_...` |
//! | 崩溃在 execute 中途、实现消失 | `interrupted`（按 unsafe 处理），**不改写成 unavailable** | `s157_a_crash_in_execute_...` |
//! | 参数校验失败 / gate block | `invalid` / `blocked`，不与 unavailable 合并 | `s157_invalid_arguments_and_blocks_...` |

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::signals::define_signal;
use pi_durable::tasks::tool::{
    self, drive_to_stable, outcome_of, start, ResolvedTool, ToolBackend, ToolCallSpec,
    ToolExecutionResult, ToolRun, ToolRunRequest,
};
use pi_durable::tasks::{Scheduler, TaskStatus};
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-s157-tool-{tag}-{}-{}.sqlite",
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

// ── 假后端：可实现 / 可消失 / 可脚本化 ────────────────────────────────────────

#[derive(Default)]
struct Calls {
    requests: Vec<ToolRunRequest>,
    cancels: Vec<Option<Value>>,
    after: Vec<ToolExecutionResult>,
}

struct FakeTool {
    replay: Replay,
    available: AtomicBool,
    steps: Mutex<VecDeque<ToolRun>>,
    calls: Mutex<Calls>,
}

impl FakeTool {
    fn new(steps: Vec<ToolRun>) -> Arc<Self> {
        Arc::new(Self {
            replay: Replay::Safe,
            available: AtomicBool::new(true),
            steps: Mutex::new(steps.into()),
            calls: Mutex::new(Calls::default()),
        })
    }

    fn disappear(&self) {
        self.available.store(false, Ordering::SeqCst);
    }

    fn requests(&self) -> Vec<ToolRunRequest> {
        self.calls.lock().unwrap().requests.clone()
    }

    fn cancels(&self) -> Vec<Option<Value>> {
        self.calls.lock().unwrap().cancels.clone()
    }

    fn last_after(&self) -> ToolExecutionResult {
        self.calls
            .lock()
            .unwrap()
            .after
            .last()
            .cloned()
            .expect("afterTool 链上有一个结果")
    }
}

#[async_trait]
impl ToolBackend for FakeTool {
    fn replay(&self, _tool: &str) -> Replay {
        self.replay
    }

    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        self.available.load(Ordering::SeqCst).then(|| ResolvedTool {
            name: name.to_string(),
            replay: self.replay,
        })
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        self.calls.lock().unwrap().requests.push(request);
        self.steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "script exhausted".to_string())
    }

    async fn cancel(
        &self,
        _tool: &str,
        _arguments: &Value,
        checkpoint: Option<Value>,
    ) -> Result<(), String> {
        self.calls.lock().unwrap().cancels.push(checkpoint);
        Ok(())
    }

    async fn after_tool(&self, _tool: &str, result: ToolExecutionResult) -> ToolExecutionResult {
        self.calls.lock().unwrap().after.push(result.clone());
        result
    }
}

async fn open_scheduler(
    path: &Path,
    clock: Arc<dyn Clock>,
    backend: Arc<FakeTool>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).expect("打开库"));
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock,
        tool::tool_registry(
            backend as Arc<dyn ToolBackend>,
            Arc::new(pi_durable::tasks::NoToolHooks),
        ),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .expect("打开调度器");
    (session, scheduler)
}

fn diagnostic_code(result: &ToolExecutionResult) -> Option<String> {
    result
        .diagnostics
        .as_ref()
        .and_then(|diagnostics| diagnostics.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn outcome_status(record: &pi_durable::types::TaskRecord) -> String {
    outcome_of(record)
        .outcome
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

// ── 分支 2：`unoffered` —— 即使现在有实现也不解析、不执行 ─────────────────────────

#[tokio::test]
async fn s157_an_unoffered_call_is_not_executed_even_when_the_tool_now_exists() {
    let path = temp_db("unoffered");
    let clock = Arc::new(ManualClock::new(1_000));
    // 后端**有**这个工具（`resolve` 会成功）；`unoffered` 必须让 call 连名字都不解析。
    let backend = FakeTool::new(vec![ToolRun::Result(ToolExecutionResult::text("should not run"))]);

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(
        &scheduler,
        2,
        &ToolCallSpec::new("bash", json!({ "command": "rm -rf /" }), "call-u").unoffered(true),
    )
    .await
    .expect("建工具任务");
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal
    );
    assert_eq!(outcome_status(&record), "completed", "错误结果仍然完成调用");
    assert!(backend.requests().is_empty(), "unoffered 不执行工具代码");
    assert_eq!(
        diagnostic_code(&backend.last_after()).as_deref(),
        Some("tool_unavailable"),
        "返回 tool_unavailable"
    );
}

// ── 分支 3：prepare 后实现消失（解析失败）→ tool_unavailable，run 继续 ──────────────

#[tokio::test]
async fn s157_a_tool_that_no_longer_resolves_settles_tool_unavailable_and_the_run_continues() {
    let path = temp_db("gone");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(vec![ToolRun::Result(ToolExecutionResult::text("never"))]);
    backend.disappear();
    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("bash", json!({}), "call-g"))
        .await
        .expect("建工具任务");
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal
    );
    assert_eq!(outcome_status(&record), "completed", "工具不可用不失败整轮");
    assert!(backend.requests().is_empty(), "解析失败不跑 execute");
    assert_eq!(
        diagnostic_code(&backend.last_after()).as_deref(),
        Some("tool_unavailable"),
        "结果仍过 afterTool 链"
    );
}

// ── 分支 4：park 醒来实现消失 → tool_unavailable，且不跑 cancel ──────────────────────

#[tokio::test]
async fn s157_a_parked_tool_whose_implementation_disappeared_settles_unavailable_without_cancel() {
    let path = temp_db("parked-gone");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(vec![ToolRun::Park {
        park: json!({
            "kind": "sleep",
            "signals": [{ "signal": "app.webhook", "key": "done" }],
            "checkpoint": { "job": "j-1" },
        }),
        details: None,
        diagnostics: None,
    }]);
    let signal = define_signal("app.webhook", 1, json!({})).expect("定义 signal");

    let (session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    conversation(&session, 2).await;
    let id = start(&scheduler, 2, &ToolCallSpec::new("slow", json!({}), "call-p"))
        .await
        .expect("建工具任务");
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Sleeping,
        "先 park 住"
    );

    // 卸载实现，再唤醒。
    backend.disappear();
    scheduler
        .host()
        .signal(id, &signal, "done", json!({ "ok": true }))
        .await
        .expect("投 signal");
    // 醒来那一轮：`run_once` 把 signal-ready 的 sleeping 任务放成可跑。
    scheduler.run_once().await.expect("唤醒");
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal
    );
    assert_eq!(outcome_status(&record), "failed", "parked 时实现消失：failed");
    assert_eq!(backend.requests().len(), 1, "唤醒后不再执行工具（只有 park 那一趟）");
    assert!(
        backend.cancels().is_empty(),
        "唤醒即发现不可用：不跑 cancel（它名下没有人在监督的工作）"
    );
    assert_eq!(
        diagnostic_code(&backend.last_after()).as_deref(),
        Some("tool_unavailable")
    );
}

// ── 分支 5：崩在 execute 中途、实现消失 → interrupted（不是 tool_unavailable） ────────

#[tokio::test]
async fn s157_a_crash_in_execute_with_the_implementation_gone_yields_interrupted() {
    let path = temp_db("execute-gone");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(vec![ToolRun::Result(ToolExecutionResult::text("never"))]);

    // 崩溃前的样子：intent 已提交（checkpoint = execute），实现随后消失。
    {
        let session = Arc::new(Session::open(&path).expect("打开库"));
        conversation(&session, 2).await;
        session
            .commit(
                vec![StorageWrite::Task(json!({
                    "id": 7,
                    "conversationId": 2,
                    "kind": "pi.tool",
                    "version": 4,
                    "input": { "tool": "bash", "callId": "call-x", "arguments": {} },
                    "state": {
                        "status": "running",
                        "checkpoint": {
                            "phase": "execute",
                            "arguments": {},
                            "replay": "safe",
                            "idempotencyKey": "key-1"
                        }
                    },
                    "background": false,
                    "abortRequested": false
                }))],
                CommitOptions::default(),
            )
            .await
            .expect("种下崩溃前的工具任务");
    }
    backend.disappear();
    let (_session, scheduler) = open_scheduler(&path, clock.clone(), backend.clone()).await;
    let record = drive_to_stable(&scheduler, 7, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal
    );
    assert_eq!(outcome_status(&record), "failed");
    assert_eq!(
        diagnostic_code(&backend.last_after()).as_deref(),
        Some("tool_interrupted"),
        "崩在 execute 中途 + 实现消失：按 unsafe 记 interrupted，不改写成 tool_unavailable"
    );
    assert!(backend.requests().is_empty(), "不重跑副作用");
}

// ── 分支 6：invalid / blocked 不与 unavailable 合并 ────────────────────────────

struct RejectingTool {
    block: bool,
}

#[async_trait]
impl ToolBackend for RejectingTool {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }

    fn validate(&self, _tool: &ResolvedTool, arguments: &Value) -> Result<Value, String> {
        if self.block {
            Ok(arguments.clone())
        } else {
            Err("argument `command` is required".to_string())
        }
    }

    async fn execute(&self, _request: ToolRunRequest) -> Result<ToolRun, String> {
        Ok(ToolRun::Result(ToolExecutionResult::text("never")))
    }
}

struct BlockingHook;

#[async_trait]
impl pi_durable::tasks::ToolHook for BlockingHook {
    fn name(&self) -> &str {
        "blocker"
    }

    fn class(&self) -> pi_durable::tasks::HookClass {
        pi_durable::tasks::HookClass::Gate
    }

    async fn before_tool(
        &self,
        _call: &pi_durable::tasks::ToolCall,
        _snapshot: &Value,
        _api: &dyn pi_durable::tasks::HookApi,
    ) -> Result<pi_durable::tasks::Decision, pi_durable::tasks::HookError> {
        Ok(pi_durable::tasks::Decision::Block("policy".to_string()))
    }
}

async fn drive_with(
    tag: &str,
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn pi_durable::tasks::ToolHookRegistry>,
) -> (pi_durable::types::TaskRecord, ToolExecutionResult) {
    let path = temp_db(tag);
    let clock = Arc::new(ManualClock::new(1_000));
    let session = Arc::new(Session::open(&path).expect("打开库"));
    conversation(&session, 2).await;
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock.clone(),
        tool::tool_registry(backend, hooks),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .expect("打开调度器");
    let id = start(&scheduler, 2, &ToolCallSpec::new("bash", json!({}), "call-r"))
        .await
        .expect("建工具任务");
    let record = drive_to_stable(&scheduler, id, clock.clone()).await.unwrap();
    let last = {
        // 结果总是过 `afterTool`；用一次直接的 registry 拿不到它，改读终态 entry。
        let outcome = outcome_of(&record);
        let entry_id = outcome.entry_id.expect("model call mints an entry");
        let (entry, _) = session.get_entry(entry_id).await.unwrap().unwrap();
        let data = entry.data.unwrap_or(Value::Null);
        let diagnostics = data.get("diagnostics").cloned();
        ToolExecutionResult {
            content: Value::Null,
            is_error: true,
            details: None,
            diagnostics,
            structured_output: None,
            usage: None,
            control: None,
        }
    };
    (record, last)
}

#[tokio::test]
async fn s157_invalid_arguments_and_gate_blocks_are_not_merged_with_tool_unavailable() {
    let (record, result) = drive_with(
        "invalid",
        Arc::new(RejectingTool { block: false }),
        Arc::new(pi_durable::tasks::NoToolHooks),
    )
    .await;
    assert_eq!(outcome_status(&record), "completed");
    assert_eq!(
        diagnostic_code(&result).as_deref(),
        Some("invalid"),
        "参数修复 / 校验失败仍是 invalid"
    );

    let (record, result) = drive_with(
        "blocked",
        Arc::new(RejectingTool { block: true }),
        pi_durable::tasks::StaticToolHooks::new(vec![
            Arc::new(BlockingHook) as Arc<dyn pi_durable::tasks::ToolHook>
        ]),
    )
    .await;
    assert_eq!(outcome_status(&record), "completed");
    assert_eq!(
        diagnostic_code(&result).as_deref(),
        Some("blocked"),
        "gate block 仍是 blocked"
    );
}
