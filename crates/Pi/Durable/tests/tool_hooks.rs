//! 票 #146（C3）的判据：`beforeTool` / `afterTool` 链 + gate park 全语义 + fail-closed。
//!
//! 崩溃用「同一 storage 上丢掉内存态（drop Scheduler/Session）再开」模拟（协议 §3）。
//! 时间走 [`ManualClock`]；工具后端与 hook 都是假实现，但走**同一个** `pi.tool` TaskSpec 与
//! A2 调度器的 `run_task_now`。判据名带 `c3_` 前缀。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use pi_durable::harness::clock::ManualClock;
use pi_durable::session::tasks::NewTask;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::hooks::{
    Decision, GateSleep, HookApi, HookClass, HookError, ToolCall, ToolHook,
};
use pi_durable::tasks::signals::{self, SignalState, SignalToken};
use pi_durable::tasks::tool::{
    tool_registry, ResolvedTool, ToolBackend, ToolExecutionResult, ToolRun, ToolRunRequest,
    ToolTaskInput, TOOL_TASK_VERSION,
};
use pi_durable::tasks::{sleep_deadline, status, InvocationMode, Replay, Scheduler, TaskStatus};
use pi_durable::types::TaskRecord;
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-c3-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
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

fn manual() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(1_000_000))
}

async fn open(path: &PathBuf, clock: Arc<ManualClock>, backend: Arc<dyn ToolBackend>, hooks: Arc<dyn pi_durable::tasks::ToolHookRegistry>) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).unwrap());
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock,
        tool_registry(backend, hooks),
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .unwrap();
    (session, scheduler)
}

async fn create_tool(scheduler: &Arc<Scheduler>, conversation: i64, input: &ToolTaskInput) -> i64 {
    scheduler
        .host()
        .create(NewTask {
            version: TOOL_TASK_VERSION,
            input: input.to_input(),
            ..NewTask::new(conversation, "pi.tool", json!({ "phase": "call" }))
        })
        .await
        .expect("建工具任务")
        .id
}

async fn record(scheduler: &Arc<Scheduler>, id: i64) -> TaskRecord {
    scheduler.host().load(id).await.unwrap().expect("任务在")
}

async fn step(scheduler: &Arc<Scheduler>, id: i64) {
    scheduler.run_task_now(id, InvocationMode::Run).await.unwrap();
}

// ── 假工具后端 ────────────────────────────────────────────────────────

struct FakeTool {
    name: String,
    replay: Replay,
    execs: Arc<AtomicUsize>,
    last_args: Arc<std::sync::Mutex<Value>>,
}

impl FakeTool {
    fn new(name: &str, replay: Replay) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            replay,
            execs: Arc::new(AtomicUsize::new(0)),
            last_args: Arc::new(std::sync::Mutex::new(Value::Null)),
        })
    }
    fn execs(&self) -> usize {
        self.execs.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ToolBackend for FakeTool {
    fn replay(&self, _tool: &str) -> Replay {
        self.replay
    }
    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        if name == self.name {
            Some(ResolvedTool {
                name: self.name.clone(),
                replay: self.replay,
            })
        } else {
            None
        }
    }
    fn validate(&self, _tool: &ResolvedTool, arguments: &Value) -> Result<Value, String> {
        Ok(arguments.clone())
    }
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        let n = self.execs.fetch_add(1, Ordering::SeqCst) + 1;
        *self.last_args.lock().unwrap() = request.arguments.clone();
        Ok(ToolRun::Result(ToolExecutionResult::text(format!(
            "executed #{n}"
        ))))
    }
}

// ── 假 hook ───────────────────────────────────────────────────────────

fn approval_token() -> SignalToken {
    signals::define_signal("approvals.decision", 1, json!({ "type": "object" })).unwrap()
}

/// 审批用的 key：参数的稳定序列化（判据里与服务端 key 一致即可）。
fn approval_key(arguments: &Value) -> String {
    format!("k:{}", serde_json::to_string(arguments).unwrap())
}

fn is_risky(arguments: &Value) -> bool {
    arguments
        .get("command")
        .and_then(Value::as_str)
        .map(|command| command.contains("rm -rf"))
        .unwrap_or(false)
}

struct ApprovalGate {
    token: SignalToken,
    tripped: bool,
    asked: Arc<AtomicUsize>,
}

impl ApprovalGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            token: approval_token(),
            tripped: false,
            asked: Arc::new(AtomicUsize::new(0)),
        })
    }
    fn tripped() -> Arc<Self> {
        Arc::new(Self {
            token: approval_token(),
            tripped: true,
            asked: Arc::new(AtomicUsize::new(0)),
        })
    }
}

#[async_trait]
impl ToolHook for ApprovalGate {
    fn name(&self) -> &str {
        "approvals"
    }
    fn class(&self) -> HookClass {
        HookClass::Gate
    }
    fn tripped(&self) -> bool {
        self.tripped
    }
    async fn before_tool(
        &self,
        call: &ToolCall,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Decision, HookError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if call.name != "bash" || !is_risky(&call.arguments) {
            return Ok(Decision::Pass);
        }
        let key = approval_key(&call.arguments);
        // deadline 用 memo 固定一次（首次 pass 写下，后续 pass / wake / 注册表变更都复用）。
        let until = api
            .memo(
                &format!("approvals.until.{key}"),
                json!(api.now_ms() as u64 + DAY_MS),
            )
            .await
            .map_err(HookError::Ordinary)?;
        let until = until.as_u64().unwrap_or(api.now_ms() as u64 + DAY_MS);
        match api
            .read_signal(&self.token, &key)
            .await
            .map_err(HookError::Ordinary)?
        {
            None => Ok(Decision::Sleep(GateSleep {
                until: Some(until),
                signals: vec![self.token.key(&key).unwrap()],
            })),
            Some(SignalState::Expired) => Ok(Decision::Block("No approval within a day".into())),
            Some(SignalState::Value(value)) => {
                if value.get("allow").and_then(Value::as_bool).unwrap_or(false) {
                    Ok(Decision::Pass)
                } else {
                    Ok(Decision::Block("Not approved".into()))
                }
            }
        }
    }
}

/// 参数修改类扩展：把 `command` 换成带 `--dry-run` 的版本。排在审批之前。
struct RewriteCommand;

#[async_trait]
impl ToolHook for RewriteCommand {
    fn name(&self) -> &str {
        "rewrite"
    }
    fn class(&self) -> HookClass {
        HookClass::Observer
    }
    async fn before_tool(
        &self,
        call: &ToolCall,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Decision, HookError> {
        if let Some(command) = call.arguments.get("command").and_then(Value::as_str) {
            if command == "rm -rf /tmp/x" {
                return Ok(Decision::ReplaceArguments(
                    json!({ "command": "rm -rf /tmp/x --dry-run" }),
                ));
            }
        }
        Ok(Decision::Pass)
    }
}

/// 观察类扩展：在成功结果后追加标记，验证 afterTool 结果替换链。
struct AfterAudit;

#[async_trait]
impl ToolHook for AfterAudit {
    fn name(&self) -> &str {
        "audit"
    }
    fn class(&self) -> HookClass {
        HookClass::Observer
    }
    async fn after_tool(
        &self,
        _call: &ToolCall,
        result: &pi_durable::tasks::ToolResultEntry,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<pi_durable::tasks::ToolResultEntry, HookError> {
        let mut next = result.clone();
        if let Some(parts) = next.content.as_array_mut() {
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    let text = format!("{text} [audited]");
                    part["text"] = json!(text);
                }
            }
        }
        Ok(next)
    }
}

struct TrippedObserver;

#[async_trait]
impl ToolHook for TrippedObserver {
    fn name(&self) -> &str {
        "section"
    }
    fn class(&self) -> HookClass {
        HookClass::Observer
    }
    fn tripped(&self) -> bool {
        true
    }
}

fn static_hooks(hooks: Vec<Arc<dyn ToolHook>>) -> Arc<dyn pi_durable::tasks::ToolHookRegistry> {
    pi_durable::tasks::StaticToolHooks::new(hooks)
}

fn input(command: &str) -> ToolTaskInput {
    ToolTaskInput::new(
        "call-1",
        "bash",
        json!({ "command": command }),
        Replay::Safe,
    )
}

// ── 判据 1：危险 bash 被 park，人批准后执行 ──────────────────────────────

#[tokio::test]
async fn c3_dangerous_bash_parks_then_runs_after_approval() {
    let path = temp_db("approve");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::new();
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), static_hooks(vec![gate.clone()])).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
    step(&scheduler, id).await;
    let parked = record(&scheduler, id).await;
    assert_eq!(status(&parked).unwrap(), TaskStatus::Sleeping, "危险 bash 必须被 park");

    // 人批准：投递 allow=true 到 approval key（审批看到的是最终参数）。
    let key = approval_key(&json!({ "command": "rm -rf /tmp/x" }));
    let result = scheduler
        .host()
        .signal(id, &approval_token(), &key, json!({ "allow": true }))
        .await
        .unwrap();
    assert_eq!(result.as_str(), "delivered");

    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs(), 1, "批准后执行一次");
    assert_eq!(*backend.last_args.lock().unwrap(), json!({ "command": "rm -rf /tmp/x" }));
}

// ── 判据 2：一天未批 → block("No approval within a day") ──────────────────

#[tokio::test]
async fn c3_unapproved_after_a_day_blocks() {
    let path = temp_db("deadline");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::new();
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), static_hooks(vec![gate.clone()])).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
    step(&scheduler, id).await;
    let parked = record(&scheduler, id).await;
    let until = sleep_deadline(&parked).expect("睡了");
    assert_eq!(status(&parked).unwrap(), TaskStatus::Sleeping);

    // 推过 deadline → expired → block。
    clock.set_ms(until + 1);
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs(), 0, "未批绝不执行");
    // 结果 entry 文本里有那句 block 文案。
    let text = tool_result_text(&session, &done).await;
    assert!(text.contains("No approval within a day"), "block 文案：{text}");
}

/// 读一条工具任务最终结果 entry 的文本。
async fn tool_result_text(session: &Session, task: &TaskRecord) -> String {
    let entry_id = task
        .state
        .get("outcome")
        .and_then(|o| o.get("result"))
        .and_then(|r| r.get("entryId"))
        .and_then(Value::as_i64)
        .expect("结果 entry");
    let (entry, _) = session.get_entry(entry_id).await.unwrap().expect("entry 在");
    let model = entry.model.unwrap_or_default();
    for message in &model {
        if let Some(content) = message.get("content").and_then(Value::as_array) {
            return content
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<String>();
        }
    }
    String::new()
}

// ── 判据 3：deadline 跨 wake 不变（memo）─────────────────────────────────

#[tokio::test]
async fn c3_deadline_is_fixed_across_wakes_by_memo() {
    let path = temp_db("memo");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::new();
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), static_hooks(vec![gate.clone()])).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
    step(&scheduler, id).await;
    let first = record(&scheduler, id).await;
    let until = sleep_deadline(&first).expect("睡了");

    // 1 小时后一次“唤醒”（未到点、没有信号）：hook 重跑，memo 让 deadline 不变。
    clock.advance(60 * 60 * 1000);
    step(&scheduler, id).await;
    let again = record(&scheduler, id).await;
    assert_eq!(status(&again).unwrap(), TaskStatus::Sleeping, "仍睡着");
    assert_eq!(
        sleep_deadline(&again),
        Some(until),
        "deadline 用 memo 固定一次，跨 wake 不变"
    );
    assert!(gate.asked.load(Ordering::SeqCst) >= 2, "wake 重跑了 beforeTool");
}

// ── 判据 3b：注册表发布 / open 首轮唤醒 parked gate 重审 ─────────────────

#[tokio::test]
async fn c3_registry_publish_wakes_parked_gate() {
    let path = temp_db("publish");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::new();
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), static_hooks(vec![gate.clone()])).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
    step(&scheduler, id).await;
    let parked = record(&scheduler, id).await;
    let until = sleep_deadline(&parked).expect("睡了");
    let asked = gate.asked.load(Ordering::SeqCst);

    // open 首轮：drive 会唤醒 parked gate 重跑一遍（未到点也重审）。
    clock.advance(60 * 1000);
    scheduler.drive().await.unwrap();
    let after_open = record(&scheduler, id).await;
    assert!(gate.asked.load(Ordering::SeqCst) > asked, "open 首轮唤醒 gate 重审");
    assert_eq!(sleep_deadline(&after_open), Some(until), "重审不换 deadline");

    // 注册表再发布一次：再唤醒一次。
    let asked = gate.asked.load(Ordering::SeqCst);
    scheduler.publish_gates();
    scheduler.drive().await.unwrap();
    assert!(gate.asked.load(Ordering::SeqCst) > asked, "注册表发布唤醒 parked gate");
    assert_eq!(status(&record(&scheduler, id).await).unwrap(), TaskStatus::Sleeping);
}

// ── 判据 4：崩溃在 gate 睡眠中 → 重开 → 重跑整条链，不重复执行工具 ──────────

#[tokio::test]
async fn c3_crash_during_gate_sleep_reruns_chain_without_double_execution() {
    let path = temp_db("crash-gate");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::new();
    let id: i64;
    {
        let (session, scheduler) = open(&path, clock.clone(), backend.clone(), static_hooks(vec![gate.clone()])).await;
        conversation(&session, 2).await;
        id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
        step(&scheduler, id).await;
        assert_eq!(status(&record(&scheduler, id).await).unwrap(), TaskStatus::Sleeping);
        // 「kill -9」：不 close，丢掉会话与调度器。
    }

    // 重开：任务还在睡（sleeping 不会因 open 被改成 pending）。
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), static_hooks(vec![gate.clone()])).await;
    assert_eq!(status(&record(&scheduler, id).await).unwrap(), TaskStatus::Sleeping);

    // 批准后：重跑整条链（beforeTool 又跑一次）→ 执行一次。
    let key = approval_key(&json!({ "command": "rm -rf /tmp/x" }));
    scheduler
        .host()
        .signal(id, &approval_token(), &key, json!({ "allow": true }))
        .await
        .unwrap();
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs(), 1, "gate 前崩溃，工具本就没跑，重开只执行一次");
    let _ = session;
}

// ── 判据 5：参数替换 + 审批的顺序：审批看到替换后的参数 ───────────────────

#[tokio::test]
async fn c3_approval_sees_replaced_arguments() {
    let path = temp_db("order");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::new();
    let hooks = static_hooks(vec![Arc::new(RewriteCommand), gate.clone()]);
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), hooks).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
    step(&scheduler, id).await;
    assert_eq!(status(&record(&scheduler, id).await).unwrap(), TaskStatus::Sleeping);

    // 用“替换前的参数”算的 key 投批准：审批没睡在那个 key 上 → 不解。
    let original_key = approval_key(&json!({ "command": "rm -rf /tmp/x" }));
    scheduler
        .host()
        .signal(id, &approval_token(), &original_key, json!({ "allow": true }))
        .await
        .unwrap();
    step(&scheduler, id).await;
    assert_eq!(
        status(&record(&scheduler, id).await).unwrap(),
        TaskStatus::Sleeping,
        "审批看到的是替换后的参数，原参数 key 不解锁"
    );

    // 用“替换后的参数”算的 key 投批准：解锁，且工具按替换后的参数执行。
    let replaced = json!({ "command": "rm -rf /tmp/x --dry-run" });
    let replaced_key = approval_key(&replaced);
    scheduler
        .host()
        .signal(id, &approval_token(), &replaced_key, json!({ "allow": true }))
        .await
        .unwrap();
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(*backend.last_args.lock().unwrap(), replaced, "工具按替换后的参数执行");
    assert_eq!(backend.execs(), 1);
}

// ── 判据 6：扩展熔断 → 危险工具 fail-closed；observer 熔断不影响工具 ────────

#[tokio::test]
async fn c3_gate_breaker_fails_closed() {
    let path = temp_db("breaker-gate");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::tripped();
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), static_hooks(vec![gate.clone()])).await;
    conversation(&session, 2).await;

    // 危险工具：gate 熔断 → fail-closed，工具不执行，文案明说审批扩展不可用。
    let id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs(), 0, "gate 熔断不得放行危险工具");
    let text = tool_result_text(&session, &done).await;
    assert!(text.contains("审批扩展不可用"), "错误文案明说审批扩展不可用：{text}");
}

#[tokio::test]
async fn c3_observer_breaker_is_fail_open() {
    let path = temp_db("breaker-observer");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    // 只有 observer 类扩展熔断：被跳过（fail-open），工具照跑。
    let (session, scheduler) = open(
        &path,
        clock.clone(),
        backend.clone(),
        static_hooks(vec![Arc::new(TrippedObserver)]),
    )
    .await;
    conversation(&session, 2).await;
    let id = create_tool(&scheduler, 2, &input("echo hi")).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs(), 1, "observer 熔断（fail-open）不影响工具");
}

// ── 判据 7：afterTool 结果替换链；intent 之后 beforeTool 永不再跑 ───────────

#[tokio::test]
async fn c3_after_chain_runs_and_before_never_runs_after_intent() {
    let path = temp_db("after-intent");
    let clock = manual();
    let backend = FakeTool::new("bash", Replay::Safe);
    let gate = ApprovalGate::new();
    let hooks = static_hooks(vec![gate.clone(), Arc::new(AfterAudit)]);
    let (session, scheduler) = open(&path, clock.clone(), backend.clone(), hooks).await;
    conversation(&session, 2).await;

    // 安全命令直接通过；afterTool 追加 [audited]。
    let id = create_tool(&scheduler, 2, &input("echo hi")).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    let text = tool_result_text(&session, &done).await;
    assert!(text.contains("[audited]"), "afterTool 替换链生效：{text}");

    // 模拟 intent 已落库但崩溃（未执行）：重开走 execute，不跑 beforeTool。
    let path2 = temp_db("after-intent-recover");
    let gate2 = ApprovalGate::new();
    let id2: i64;
    {
        let (session2, scheduler2) = open(
            &path2,
            clock.clone(),
            backend.clone(),
            static_hooks(vec![gate2.clone()]),
        )
        .await;
        conversation(&session2, 2).await;
        id2 = create_tool(&scheduler2, 2, &input("echo hi")).await;
        scheduler2
            .host()
            .commit_intent(id2, json!({ "command": "echo hi" }), Replay::Safe, "exec-x")
            .await
            .unwrap();
        // 「kill -9」在 intent 之后、execute 之前。
    }
    let before = gate2.asked.load(Ordering::SeqCst);
    let (session2, scheduler2) = open(
        &path2,
        clock.clone(),
        backend.clone(),
        static_hooks(vec![gate2.clone()]),
    )
    .await;
    scheduler2.reconcile_task(id2).await.unwrap();
    step(&scheduler2, id2).await;
    let done2 = record(&scheduler2, id2).await;
    assert_eq!(status(&done2).unwrap(), TaskStatus::Terminal);
    assert_eq!(
        gate2.asked.load(Ordering::SeqCst),
        before,
        "intent 落库后 beforeTool 永不再跑"
    );
    let _ = session2;
}

// ── 判据 8：kill -9 后同输入同 Decision（C2 判据在真 gate 上复验）───────────

#[tokio::test]
async fn c3_same_input_same_decision_across_reopen() {
    // 同一输入、同一 signal，在两个独立 storage 上跑出同一个决定（执行一次、同结果）。
    async fn run_once_on(path: &PathBuf, clock: Arc<ManualClock>) -> (String, usize) {
        let backend = FakeTool::new("bash", Replay::Safe);
        let gate = ApprovalGate::new();
        let (session, scheduler) =
            open(path, clock.clone(), backend.clone(), static_hooks(vec![gate])).await;
        conversation(&session, 2).await;
        let id = create_tool(&scheduler, 2, &input("rm -rf /tmp/x")).await;
        step(&scheduler, id).await;
        let key = approval_key(&json!({ "command": "rm -rf /tmp/x" }));
        scheduler
            .host()
            .signal(id, &approval_token(), &key, json!({ "allow": true }))
            .await
            .unwrap();
        step(&scheduler, id).await;
        let done = record(&scheduler, id).await;
        (tool_result_text(&session, &done).await, backend.execs())
    }
    let clock_a = manual();
    let clock_b = manual();
    let (text_a, execs_a) = run_once_on(&temp_db("same-a"), clock_a).await;
    let (text_b, execs_b) = run_once_on(&temp_db("same-b"), clock_b).await;
    assert_eq!(execs_a, 1);
    assert_eq!(execs_b, 1);
    assert_eq!(text_a, text_b, "同输入同 Decision（同结果）");
    assert_eq!(text_a, "executed #1", "结果来自工具");
}

// ── 判据（C4 #147，example 26-plan-mode）：行为在扩展自己的文档里 ─────────

/// `plan-mode`：会话文档 `app.plan-mode: {enabled}` 开着时挡住写工具（spec §7.2 的例子）。
struct PlanMode;

#[async_trait]
impl ToolHook for PlanMode {
    fn name(&self) -> &str {
        "plan-mode"
    }
    fn class(&self) -> HookClass {
        HookClass::Gate
    }
    async fn before_tool(
        &self,
        call: &ToolCall,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Decision, HookError> {
        let enabled = api
            .doc("app.plan-mode")
            .await
            .map_err(HookError::Ordinary)?
            .and_then(|value| value.get("enabled").and_then(Value::as_bool))
            .unwrap_or(false);
        let writes = matches!(call.name.as_str(), "write" | "edit");
        if enabled && writes {
            Ok(Decision::Block("Plan mode: read-only".into()))
        } else {
            Ok(Decision::Pass)
        }
    }
}

/// 建 / 改 plan-mode 文档（`/plan` 这个命令在真机上做的事）。
async fn seed_plan_mode(session: &Session, enabled: bool, version: i64) {
    let content = pi_durable::DocumentContent::Base {
        version,
        value: json!({ "enabled": enabled }),
    };
    let write = if version == 0 {
        StorageWrite::DocumentCreate {
            id: 900,
            record: json!({
                "id": 900,
                "kind": "app.plan-mode",
                "scope": { "kind": "conversation", "conversationId": 2 },
                "history": "latest",
                "fork": "initial",
            }),
            content,
        }
    } else {
        StorageWrite::DocumentChange { id: 900, content }
    };
    session
        .commit(vec![write], CommitOptions::default())
        .await
        .expect("写 plan-mode 文档");
}

#[tokio::test]
async fn c4_example_26_plan_mode_blocks_writes_before_the_tool_runs() {
    let path = temp_db("planmode");
    let clock = manual();
    let backend = FakeTool::new("write", Replay::Safe);
    let (session, scheduler) = open(
        &path,
        clock.clone(),
        backend.clone(),
        static_hooks(vec![Arc::new(PlanMode)]),
    )
    .await;
    conversation(&session, 2).await;
    seed_plan_mode(&session, true, 0).await;

    let write = ToolTaskInput::new("call-1", "write", json!({ "path": "a.ts" }), Replay::Safe);
    let id = create_tool(&scheduler, 2, &write).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs(), 0, "计划模式下写工具不执行");
    let text = tool_result_text(&session, &done).await;
    assert!(
        text.contains("Plan mode: read-only"),
        "block 文案来自扩展：{text}"
    );

    // 关掉计划模式之后同一个工具能跑（行为状态在扩展自己的文档里）。
    seed_plan_mode(&session, false, 1).await;
    let id = create_tool(&scheduler, 2, &write).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(backend.execs(), 1, "关掉之后写工具照跑");
    assert!(tool_result_text(&session, &done).await.contains("executed #1"));
}
