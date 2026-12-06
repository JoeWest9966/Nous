//! #159 判据：进程外 hook 帧 —— **真扩展进程**（`exts/hooks` 编译产物）+ `pi.tool`
//! 任务 + 注册表路由 + fail-closed / fail-open。
//!
//! 载体：`exts/hooks` 样例扩展（probe 句柄的 mode 文件驱动行为），二进制由本文件显式
//! `cargo build -p exts-hooks` 编出（与 judge.sh 同一条生产路径，不猜 target 目录）。
//! 不使用进程内 fake —— 每一帧都走真管道。

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use library_extend::config::RuntimeConfig;
use library_extend::{ExtState, Runtime};
use pi_durable::harness::clock::ManualClock;
use pi_durable::session::tasks::NewTask;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation_hooks::{HookAsk, HookName};
use pi_durable::tasks::hooks::HookApi;
use pi_durable::tasks::signals;
use pi_durable::tasks::tool::{
    tool_registry, ResolvedTool, ToolBackend, ToolExecutionResult, ToolRun, ToolRunRequest,
    ToolTaskInput, TOOL_TASK_VERSION,
};
use pi_durable::tasks::{status, InvocationMode, Replay, Scheduler, TaskStatus};
use pi_durable::types::TaskRecord;
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);
static BUILD_LOCK: AtomicU64 = AtomicU64::new(0);

/// 样例扩展二进制：显式编出（与 judge.sh 的 `cargo build -p exts-*` 同一条路径）。
/// 两个测试可能并行：目录锁串行化 cargo build，别互抢 target 锁。
fn sample_bin() -> PathBuf {
    while BUILD_LOCK.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent() // crates/Library/Extend
        .and_then(|p| p.parent()) // crates
        .and_then(|p| p.parent()) // 仓根
        .expect("仓根");
    let built = Command::new("cargo")
        .args(["build", "--quiet", "-p", "exts-hooks", "--bin", "exts-hooks"])
        .current_dir(root)
        .output()
        .expect("cargo build 样例扩展");
    BUILD_LOCK.store(0, Ordering::SeqCst);
    assert!(built.status.success(), "样例扩展编译失败：{}", String::from_utf8_lossy(&built.stderr));
    // 产物住在 target 根（`CARGO_TARGET_DIR` 或仓根 target；与编译期同一个盘）。
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let bin = target.join("debug").join("exts-hooks");
    assert!(bin.exists(), "样例扩展二进制不存在：{}", bin.display());
    bin
}

/// 一个沙盒：exts/hooks（清单 + probe mode）+ 产物 + 真库。
struct Sandbox {
    root: PathBuf,
    exts: PathBuf,
    artifacts: PathBuf,
    probe: PathBuf,
    /// 会话库（pi-durable Session 用）。
    db: PathBuf,
    /// 扩展审计库（library-extend Audit 用；与会话库分开 —— 两条迁移链）。
    audit_db: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "nous-hook-{tag}-{}-{}",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let exts = root.join("exts/hooks");
        let artifacts = root.join("artifacts");
        let probe = root.join("probe");
        std::fs::create_dir_all(&exts).expect("mkdir exts");
        std::fs::create_dir_all(&artifacts).expect("mkdir artifacts");
        std::fs::create_dir_all(&probe).expect("mkdir probe");
        // 必须 `join` 进**本沙盒**目录：`with_file_name` 会把目录换掉，两个库都落到
        // `/tmp/audit.db` —— 那是全文件共用的一个路径，并行判据同时开库就 `database is locked`
        // （2026-12-06 CI 真红过一次）。
        let db = root.join("session.db");
        let audit_db = root.join("audit.db");
        let sandbox = Self {
            root,
            exts,
            artifacts,
            probe,
            db,
            audit_db,
        };
        sandbox.install_manifest(r#"{"name":"hooks","version":"0.1.0","protocol":4,"file":"exts-hooks","entry":"exts-hooks","sections":[{"key":"hooks","tag":"hooks"}],"handles":["probe"],"hooks":["beforeTool","afterTool","beforeRequest","beforeProviderRequest"]}"#);
        sandbox
    }

    /// 装清单 + 拷二进制 + 写产物元数据（真哈希）。
    fn install_manifest(&self, manifest: &str) {
        std::fs::write(self.exts.join("nous.json"), manifest).expect("写清单");
        let bin = sample_bin();
        let target = self.artifacts.join("exts-hooks");
        std::fs::copy(&bin, &target).expect("拷产物");
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755));
        let bytes = std::fs::read(&target).expect("读产物");
        let meta = json!({
            "hash": library_extend::sha256::hex(&bytes),
            "builtFrom": "test",
            "buildMachine": "test",
            "protocol": 4,
            "triple": "x86_64-unknown-linux-gnu",
        });
        std::fs::write(
            self.artifacts.join("exts-hooks.json"),
            serde_json::to_string_pretty(&meta).expect("meta json"),
        )
        .expect("写元数据");
    }

    /// probe 句柄的场景开关（mode 文件）。
    fn set_mode(&self, mode: &str) {
        std::fs::write(self.probe.join("mode"), mode).expect("写 mode");
    }

    fn runtime(&self, tag: &str) -> Arc<Runtime> {
        let mut config = RuntimeConfig::new(self.exts.parent().expect("exts 根"), self.artifacts.clone());
        config.db = Some(self.audit_db.clone());
        // gate 超时判据：把等回包上限压到 500ms（样例 slowBefore 睡 5s）。
        if tag == "slow" {
            config.limits.hook_timeout_ms = 500;
        }
        config.handles.insert("probe".to_string(), library_extend::HandleValue::dir(self.probe.clone()));
        let runtime = Runtime::new_with_clock(config, None, Arc::new(ManualClock::new(1_000_000)));
        let _ = runtime.start_all();
        assert!(
            runtime.names().contains(&"hooks".to_string()),
            "样例扩展必须装载成功"
        );
        runtime
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ── 假工具后端（记录收到的参数） ────────────────────────────────────────

struct FakeTool {
    execs: Arc<AtomicU64>,
    last_args: Arc<std::sync::Mutex<Value>>,
}

impl FakeTool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            execs: Arc::new(AtomicU64::new(0)),
            last_args: Arc::new(std::sync::Mutex::new(Value::Null)),
        })
    }
}

#[async_trait]
impl ToolBackend for FakeTool {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }
    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        (name == "bash").then(|| ResolvedTool {
            name: name.to_string(),
            replay: Replay::Safe,
        })
    }
    fn validate(&self, _tool: &ResolvedTool, arguments: &Value) -> Result<Value, String> {
        Ok(arguments.clone())
    }
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        self.execs.fetch_add(1, Ordering::SeqCst);
        *self.last_args.lock().unwrap() = request.arguments.clone();
        Ok(ToolRun::Result(ToolExecutionResult::text("executed")))
    }
}

// ── 假 HookApi（组合函数要传进来；进程外适配器只读 conversation_id） ──────

struct TestApi {
    conversation: i64,
}

#[async_trait]
impl HookApi for TestApi {
    fn task_id(&self) -> i64 {
        1
    }
    fn conversation_id(&self) -> i64 {
        self.conversation
    }
    fn now_ms(&self) -> i64 {
        1_000_000
    }
    async fn read_signal(&self, _t: &pi_durable::tasks::signals::SignalToken, _k: &str) -> Result<Option<pi_durable::tasks::signals::SignalState>, String> {
        Ok(None)
    }
    async fn memo(&self, _n: &str, candidate: Value) -> Result<Value, String> {
        Ok(candidate)
    }
    async fn read_memo(&self, _n: &str) -> Result<Option<Value>, String> {
        Ok(None)
    }
    async fn snapshot(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
}

// ── 任务驱动 ────────────────────────────────────────────────────────────

async fn conversation(session: &Session, id: i64) {
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": id }))],
            CommitOptions::default(),
        )
        .await
        .expect("建会话");
}

async fn open_tool(sandbox: &Sandbox, runtime: &Arc<Runtime>) -> (Arc<Session>, Arc<Scheduler>, Arc<FakeTool>) {
    let session = Arc::new(Session::open(&sandbox.db).unwrap());
    let backend = FakeTool::new();
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        Arc::new(pi_durable::harness::clock::ManualClock::new(1_000_000)),
        tool_registry(backend.clone(), runtime.tool_hooks()),
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .expect("开调度器");
    (session, scheduler, backend)
}

async fn create_tool(scheduler: &Arc<Scheduler>, conversation: i64, arguments: Value) -> i64 {
    let input = ToolTaskInput::new("call-1", "bash", arguments, Replay::Safe);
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

/// 结果 entry 的文本（block 文案 / afterTool 替换都看它）。
async fn result_text(session: &Session, task: &TaskRecord) -> String {
    let entry_id = task
        .state
        .get("outcome")
        .and_then(|o| o.get("result"))
        .and_then(|r| r.get("entryId"))
        .and_then(Value::as_i64)
        .expect("结果 entry");
    let (entry, _) = session.get_entry(entry_id).await.unwrap().expect("entry 在");
    let model = entry.model.unwrap_or_default();
    model
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect()
}

// ── 判据 ─────────────────────────────────────────────────────────────────

/// 判据：beforeTool 改参数生效（真进程）—— 工具按改写后的参数执行。
#[tokio::test]
async fn h1_before_tool_replaces_arguments_end_to_end() {
    let sandbox = Sandbox::new("replace");
    sandbox.set_mode("replaceArgs");
    let runtime = sandbox.runtime("normal");
    let (session, scheduler, backend) = open_tool(&sandbox, &runtime).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, json!({ "command": "ls" })).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs.load(Ordering::SeqCst), 1, "工具执行一次");
    assert_eq!(
        *backend.last_args.lock().unwrap(),
        json!({ "command": "echo replaced:ls" }),
        "工具按改写后的参数执行"
    );
}

/// 判据：beforeTool block 生效（真进程）—— 工具不执行，错误文本回给模型。
#[tokio::test]
async fn h2_before_tool_blocks_end_to_end() {
    let sandbox = Sandbox::new("block");
    sandbox.set_mode("block");
    let runtime = sandbox.runtime("normal");
    let (session, scheduler, backend) = open_tool(&sandbox, &runtime).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, json!({ "command": "ls" })).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs.load(Ordering::SeqCst), 0, "block 后绝不执行");
    let text = result_text(&session, &done).await;
    assert!(
        text.contains("blocked by the hooks extension"),
        "block 文案回给模型：{text}"
    );
}

/// 判据：gate sleep → 人批准 → 继续执行（真进程 + pi.tool 任务睡眠/唤醒）。
#[tokio::test]
async fn h3_gate_sleep_then_approve_continues() {
    let sandbox = Sandbox::new("sleep");
    sandbox.set_mode("sleep");
    let runtime = sandbox.runtime("normal");
    let (session, scheduler, backend) = open_tool(&sandbox, &runtime).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, json!({ "command": "ls" })).await;
    step(&scheduler, id).await;
    let parked = record(&scheduler, id).await;
    assert_eq!(
        status(&parked).unwrap(),
        pi_durable::tasks::TaskStatus::Sleeping,
        "gate sleep：任务提交为 sleeping"
    );
    assert_eq!(backend.execs.load(Ordering::SeqCst), 0, "park 期间不执行");

    // 人批准：投递 signal `gate:approve`，然后唤醒整条链重跑（注册表重载换 mode=pass，
    // 等价于「批准之后重审通过」）。
    let token = signals::define_signal("gate", 1, json!({ "type": "object" })).unwrap();
    scheduler
        .host()
        .signal(id, &token, "approve", json!({ "allow": true }))
        .await
        .unwrap();
    sandbox.set_mode("pass");
    runtime.reload("hooks").expect("重载换行为");
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs.load(Ordering::SeqCst), 1, "批准后执行一次");
    assert_eq!(*backend.last_args.lock().unwrap(), json!({ "command": "ls" }));
}

/// 判据：未声明的 hook 不被调用 —— 清单只声明 beforeRequest，beforeTool 帧不发。
#[tokio::test]
async fn h4_undeclared_hook_never_called() {
    let sandbox = Sandbox::new("undeclared");
    sandbox.set_mode("replaceArgs");
    sandbox.install_manifest(r#"{"name":"hooks","version":"0.1.0","protocol":4,"file":"exts-hooks","entry":"exts-hooks","sections":[{"key":"hooks","tag":"hooks"}],"handles":["probe"],"hooks":["beforeRequest"]}"#);
    let runtime = sandbox.runtime("normal");
    let (session, scheduler, backend) = open_tool(&sandbox, &runtime).await;
    conversation(&session, 2).await;

    // 工具类注册表：没有任何 hook（beforeTool 未声明）→ 链空跑，工具直接执行。
    let id = create_tool(&scheduler, 2, json!({ "command": "ls" })).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(
        *backend.last_args.lock().unwrap(),
        json!({ "command": "ls" }),
        "未声明 beforeTool：参数不被改写"
    );

    // generation 注册表：只问声明了的 beforeRequest（帧真的发出去了）。
    let hooks = runtime.generation_hooks().hooks_for(2);
    assert_eq!(hooks.len(), 1, "声明了 beforeRequest 的扩展在注册表里");
    let api = TestApi { conversation: 2 };
    let messages = vec![json!({ "role": "user", "content": "hi" })];
    let snapshot = json!({});
    let ask = HookAsk::new(2, &snapshot, &api);
    let out = ask.before_request(&hooks, messages).await.unwrap();
    assert_eq!(out.len(), 1, "observer 未改时原样交还");
    let frames = runtime.frames();
    assert!(
        frames.iter().any(|f| f.get("kind").and_then(Value::as_str) == Some("hook")
            && f.get("hook").and_then(Value::as_str) == Some("beforeRequest")),
        "beforeRequest 帧真的发给了扩展：{frames:?}"
    );
    assert!(
        !frames.iter().any(|f| f.get("hook").and_then(Value::as_str) == Some("beforeTool")),
        "未声明的 beforeTool 帧不得发出"
    );
}

/// 判据：声明了但实现缺失 → 装载诊断（declared-missing），该 hook 不路由。
#[tokio::test]
async fn h5_declared_missing_impl_is_diagnosed() {
    let sandbox = Sandbox::new("missing");
    // 清单声明 afterResponse（样例没实现它），其余照常。
    sandbox.install_manifest(r#"{"name":"hooks","version":"0.1.0","protocol":4,"file":"exts-hooks","entry":"exts-hooks","sections":[{"key":"hooks","tag":"hooks"}],"handles":["probe"],"hooks":["afterResponse","beforeTool"]}"#);
    let runtime = sandbox.runtime("normal");
    let diags = runtime.diagnostics_for("hooks");
    assert!(
        diags.iter().any(|(_, segment, kind)| segment == "hook" && kind == "declared-missing"),
        "声明了 afterResponse 但握手未自报实现 → declared-missing 诊断：{diags:?}"
    );
    // 该 hook 不路由：问 afterResponse 不问它（其余 hook 照常）。
    let hooks = runtime.generation_hooks().hooks_for(2);
    let asked: Vec<String> = hooks
        .iter()
        .filter(|h| h.declares(HookName::AfterResponse))
        .map(|h| h.name().to_string())
        .collect();
    assert!(asked.is_empty(), "afterResponse 未声明实现，不路由");
    // beforeTool 照常工作（声明了且实现了）。
    let tool_hooks = runtime.tool_hooks().hooks_for(2);
    assert_eq!(tool_hooks.len(), 1, "beforeTool 声明且实现，照常路由");
}

/// 判据：扩展崩溃（gate 类）→ fail-closed：危险工具被拒，文案明说审批扩展不可用。
#[tokio::test]
async fn h6_gate_crash_fails_closed() {
    let sandbox = Sandbox::new("crash");
    sandbox.set_mode("crashBefore");
    let runtime = sandbox.runtime("normal");
    let (session, scheduler, backend) = open_tool(&sandbox, &runtime).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, json!({ "command": "rm -rf /" })).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs.load(Ordering::SeqCst), 0, "熔断/崩溃后绝不放行");
    let text = result_text(&session, &done).await;
    assert!(
        text.contains("审批扩展不可用"),
        "gate fail-closed 文案明说审批扩展不可用：{text}"
    );
    let state = runtime.state_of("hooks");
    assert!(
        matches!(state, Some(ExtState::Degraded | ExtState::TrippedProcess)),
        "崩溃进状态机：{state:?}"
    );
}

/// 判据：超时（gate 类）→ fail-closed（与崩溃同一条分流）。
#[tokio::test]
async fn h7_gate_timeout_fails_closed() {
    let sandbox = Sandbox::new("slow");
    sandbox.set_mode("slowBefore");
    let runtime = sandbox.runtime("slow");
    let (session, scheduler, backend) = open_tool(&sandbox, &runtime).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, json!({ "command": "rm -rf /" })).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    assert_eq!(backend.execs.load(Ordering::SeqCst), 0, "超时后绝不放行");
    let text = result_text(&session, &done).await;
    assert!(
        text.contains("审批扩展不可用"),
        "gate 超时 fail-closed：{text}"
    );
}

/// 判据：observer 类崩溃（beforeRequest）→ fail-open：run 继续，不挡。
#[tokio::test]
async fn h8_observer_crash_is_fail_open() {
    let sandbox = Sandbox::new("observer");
    sandbox.set_mode("crashBeforeRequest");
    let runtime = sandbox.runtime("normal");
    let hooks = runtime.generation_hooks().hooks_for(2);
    assert_eq!(hooks.len(), 1);

    let api = TestApi { conversation: 2 };
    let messages = vec![json!({ "role": "user", "content": "hi" })];
    let snapshot = json!({});
    let ask = HookAsk::new(2, &snapshot, &api);
    let out = ask.before_request(&hooks, messages.clone()).await;
    // fail-open：扩展崩了也继续 —— 结果仍是原 messages（Ok），不是 Err。
    assert!(out.is_ok(), "observer 崩溃必须 fail-open（run 继续）");
    assert_eq!(out.unwrap(), messages, "跳过这个扩展，原样继续");
    assert_eq!(
        runtime.state_of("hooks"),
        Some(ExtState::Degraded),
        "崩溃记一次失败（进状态机，但 observer 不因此挡 run）"
    );
}

/// 判据：beforeProviderRequest 改 body（帧往返 + 注册表路由）。
#[tokio::test]
async fn h9_before_provider_request_replaces_payload() {
    let sandbox = Sandbox::new("body");
    sandbox.set_mode("replaceBody");
    let runtime = sandbox.runtime("normal");
    let hooks = runtime.generation_hooks().hooks_for(2);
    assert_eq!(hooks.len(), 1);

    let api = TestApi { conversation: 2 };
    let model = json!({ "provider": "faux", "modelId": "faux-1" });
    let payload = json!({ "model": model, "messages": [{ "role": "user", "content": "original" }] });
    let snapshot = json!({});
    let ask = HookAsk::new(2, &snapshot, &api);
    let out = ask
        .before_provider_request(&hooks, &model, payload)
        .await
        .expect("observer 替换链");
    assert_eq!(
        out["messages"][0]["content"],
        json!("[body-replaced-by-hooks]"),
        "扩展改过的 body 原样回给宿主（假 provider 校验点）"
    );

    // 帧复用 state / snapshot / memo 通道。
    let frames = runtime.frames();
    let hook_frame = frames
        .iter()
        .find(|f| f.get("kind").and_then(Value::as_str) == Some("hook"))
        .expect("hook 帧");
    assert!(hook_frame.get("state").is_some(), "帧带已提交 state 通道");
    assert!(hook_frame.get("snapshot").is_some(), "帧带注入钟 snapshot 通道");
    assert!(hook_frame.get("memo").is_some(), "帧带 memo 通道");
}

/// 判据：afterTool 吃每个结果（结果替换链生效，真进程）。
#[tokio::test]
async fn h10_after_tool_replaces_result() {
    let sandbox = Sandbox::new("after");
    sandbox.set_mode("approve");
    let runtime = sandbox.runtime("normal");
    let (session, scheduler, _backend) = open_tool(&sandbox, &runtime).await;
    conversation(&session, 2).await;

    let id = create_tool(&scheduler, 2, json!({ "command": "ls" })).await;
    step(&scheduler, id).await;
    let done = record(&scheduler, id).await;
    assert_eq!(status(&done).unwrap(), TaskStatus::Terminal);
    let text = result_text(&session, &done).await;
    assert!(
        text.contains("executed") && text.contains("[approved-by-hooks]"),
        "afterTool 替换后的结果落库：{text}"
    );
}
