//! 票 #161 阶段 4（p4a）：Code Mode **Rust 侧**收口项的判据。
//!
//! | 项 | 判据（本文件的测试） |
//! |---|---|
//! | 1. `ToolDecl` 结构化面 | `c161_p4a_face_is_structured_and_persisted`（`begin` 帧 + run 文档） |
//! | 2. 声明数据 + token 预算 | 同上（`declarations.budgetTokens`/`charsPerToken`、`namespaces`） |
//! | 3. `models.*` 内部工具 | `c161_p4a_models_calls_settle_as_real_unsupported_errors`、`c161_p4a_six_model_calls_all_settle_without_abort` |
//! | 4. `timeout_ms` → 持久 deadline | `c161_p4a_timeout_ms_becomes_the_persisted_deadline`、`…without_options…`、`…expired_restart…`、`c161_p4a_real_host_reports_timeout_ms` |
//! | 6. release 前读 parent deadline | `c161_p4a_expired_restart…`（chaos 的 `c161_w10_deadline_expired_before_releasing_an_admitted_child` 也由同一条接缝翻绿） |
//!
//! 载体两种：**脚本宿主**（断言帧形状 / 确定性地报 deadline）与**真 Node 宿主**
//! （`prototype/codemode/host/host.mjs`，证明 `// @options:` 的 `timeout_ms` 真的被报回来）。
//! 断言只看落库事实（TaskRecord / run 文档 / NestedCallDoc / 结果 entry），不看实现内部。

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::Provider;
use pi_durable::harness::clock::ManualClock;
use pi_durable::harness::registry::{Callers, ToolDecl};
use pi_durable::session::commands::{agent_state, resolve_live_document};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::tool::{self, drive_to_stable, start, ToolBackend, ToolCallSpec};
use pi_durable::tasks::{InvocationMode, Scheduler, TaskStatus};
use pi_durable::{
    DocumentPoint, EntryQuery, Storage, StorageWrite, TaskQuery,
};
use nous_sessions::codemode::{
    models, CodeModeBackend, CodemodeReleaseGate, CodemodeStubTool, HostFailure, HostProcess,
    HostSpawner, NodeHostSpawner, CLASSIFY_TOOL, CODEMODE_TOOL, GENERATE_IMAGES_TOOL,
};
use nous_sessions::turn::{TurnRuntime, ToolSet};
use serde_json::{json, Value};

const CONVERSATION: i64 = 2;
const CODEMODE_CALL_ID: &str = "call-cm";

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-c161p4a-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn host_script() -> PathBuf {
    repo_root().join("prototype/codemode/host/host.mjs")
}

/// 真宿主的 npm 依赖（`@earendil-works/djs` 精确锁 0.3.1）必须在场；缺了就装。
/// 目录锁与 `c161_codemode_mainchain.rs` / `c161_codemode_chaos.rs` 同一份（并行测试会同时进来）。
fn ensure_host_deps() {
    let host_dir = repo_root().join("prototype/codemode/host");
    let djs = host_dir.join("node_modules/@earendil-works/djs/dist/index.js");
    if djs.is_file() {
        return;
    }
    let lock = host_dir.join(".npm-install.lock");
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    loop {
        match std::fs::create_dir(&lock) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if djs.is_file() {
                    return;
                }
                if std::time::Instant::now() > deadline {
                    let _ = std::fs::remove_dir(&lock);
                    continue;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(error) => panic!("codemode host deps lock {lock:?}: {error}"),
        }
    }
    let _guard = NpmLock(lock);
    if djs.is_file() {
        return;
    }
    let _ = std::fs::remove_dir_all(host_dir.join("node_modules"));
    let output = StdCommand::new("npm")
        .arg("install")
        .arg("--no-audit")
        .arg("--no-fund")
        .current_dir(&host_dir)
        .output()
        .expect("spawn npm install for the codemode host deps");
    assert!(
        output.status.success(),
        "npm install failed（node >= 20 与网络是判据的前置）：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        djs.is_file(),
        "npm install 成功但 {} 不在（依赖契约破了）",
        djs.display()
    );
}

struct NpmLock(PathBuf);

impl Drop for NpmLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn real_spawner() -> Arc<dyn HostSpawner> {
    ensure_host_deps();
    Arc::new(NodeHostSpawner::new("node".into(), host_script()))
}

// ── 脚本宿主（记录帧、按脚本回帧；确定性，不受 Node 影响） ─────────────────

/// 按帧类型回一份预置响应；所有往返记进 `frames`（跨 spawn 共享）。
struct ScriptedHost {
    frames: Arc<Mutex<Vec<Value>>>,
    respond: Arc<dyn Fn(&Value) -> Value + Send + Sync>,
}

impl HostProcess for ScriptedHost {
    fn request(&self, frame: Value, _timeout: Duration) -> Result<Value, HostFailure> {
        self.frames.lock().unwrap().push(frame.clone());
        let mut response = (self.respond)(&frame);
        if let Some(req) = frame.get("req") {
            response["req"] = req.clone();
        }
        Ok(response)
    }

    fn kill(&self) {}
}

struct ScriptedSpawner {
    frames: Arc<Mutex<Vec<Value>>>,
    respond: Arc<dyn Fn(&Value) -> Value + Send + Sync>,
}

impl HostSpawner for ScriptedSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        Ok(Box::new(ScriptedHost {
            frames: self.frames.clone(),
            respond: self.respond.clone(),
        }))
    }
}

type Respond = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

fn scripted(respond: impl Fn(&Value) -> Value + Send + Sync + 'static) -> (Arc<dyn HostSpawner>, Arc<Mutex<Vec<Value>>>) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let respond: Respond = Arc::new(respond);
    (
        Arc::new(ScriptedSpawner {
            frames: frames.clone(),
            respond,
        }),
        frames,
    )
}

fn hello_ready() -> Value {
    json!({
        "type": "ready",
        "hostV": 1,
        "djs": "0.3.1",
        "node": "v20",
        "maxFrameBytes": 1_048_576,
        "defaultBudgets": {},
        "defaultMaxOutputTokens": 10_000,
    })
}

fn sha() -> String {
    "0".repeat(64)
}

fn open_call(id: i64, tool: &str, args: Value) -> Value {
    json!({
        "id": id,
        "fn": format!("tools.{tool}"),
        "name": tool,
        "target": "tool",
        "args": [args],
    })
}

fn idle(calls: Vec<Value>, extra: Value) -> Value {
    let mut state = json!({
        "type": "state",
        "state": "idle",
        "calls": calls,
        "fuelUsed": 1,
        "output": [],
    });
    if let Some(object) = extra.as_object() {
        for (key, value) in object {
            state[key] = value.clone();
        }
    }
    state
}

fn snapshot(calls: Vec<Value>, extra: &Value) -> Value {
    let mut data = json!({
        "type": "snapshotData",
        "payloadB64": "AA==",
        "bytes": 1,
        "sha256": sha(),
        "deliveries": [],
        "openCalls": calls,
        "fuelUsed": 1,
        "output": [],
    });
    if let Some(deadline) = extra.get("deadline") {
        data["deadline"] = deadline.clone();
    }
    data
}

fn done() -> Value {
    json!({
        "type": "state",
        "state": "done",
        "value": null,
        "calls": [],
        "fuelUsed": 2,
        "output": [],
    })
}

fn ack() -> Value {
    json!({ "type": "ack", "settled": true })
}

// ── 计数回声工具（「不释放已准入子任务」的判据） ──────────────────────────

#[derive(Clone, Default)]
struct Echo {
    attempts: Arc<AtomicU64>,
}

impl Echo {
    fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::SeqCst)
    }
}

struct CountingEcho {
    schema: pi_ai::Tool,
    echo: Echo,
}

#[async_trait]
impl pi_ai::tool::AgentTool for CountingEcho {
    fn schema(&self) -> &pi_ai::Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        &self.schema.name
    }

    async fn execute(
        &self,
        _id: &str,
        params: Value,
        _signal: tokio_util::sync::CancellationToken,
        _on_update: Arc<dyn Fn(pi_ai::tool::ToolResultPartial) + Send + Sync>,
    ) -> Result<pi_ai::tool::AgentToolResult, pi_ai::tool::AgentError> {
        self.echo.attempts.fetch_add(1, Ordering::SeqCst);
        let v = params.get("v").and_then(Value::as_i64).unwrap_or(0);
        Ok(pi_ai::tool::AgentToolResult::text(format!("echo-{v}")))
    }
}

fn tool_set(echo: Echo) -> Arc<ToolSet> {
    let mut set = ToolSet::new();
    set.insert_declared(
        "echo",
        Arc::new(CountingEcho {
            schema: pi_ai::Tool {
                name: "echo".to_string(),
                description: "echo (c161 p4a)".to_string(),
                parameters: pi_ai::types::Schema::new(json!({ "type": "object" })),
                constrained_sampling: None,
            },
            echo,
        }),
        ToolDecl::new("echo")
            .with_replay(Replay::Safe)
            .with_description("counts attempts and echoes v (c161 p4a)")
            .with_namespace("chaos"),
    );
    set.insert_declared(
        CODEMODE_TOOL,
        CodemodeStubTool::arc(),
        ToolDecl::new(CODEMODE_TOOL)
            .with_callers(Callers::model_only())
            .with_replay(Replay::Safe),
    );
    models::register(&mut set);
    Arc::new(set)
}

fn unused_provider() -> Arc<dyn Provider> {
    FauxProvider::new(FauxScript::new().with_text("unused"))
}

struct WorldConfig {
    clock_ms: u64,
    spawner: Arc<dyn HostSpawner>,
    create_conversation: bool,
}

struct World {
    path: PathBuf,
    scheduler: Arc<Scheduler>,
    _backend: Arc<dyn ToolBackend>,
    echo: Echo,
}

async fn open_world(path: PathBuf, echo: Echo, cfg: WorldConfig) -> World {
    let clock = Arc::new(ManualClock::new(cfg.clock_ms));
    let session = Arc::new(Session::open(&path).expect("打开库"));
    if cfg.create_conversation {
        session
            .commit(
                vec![StorageWrite::Conversation(json!({ "id": CONVERSATION }))],
                CommitOptions::default(),
            )
            .await
            .expect("建会话");
    }
    let tools = tool_set(echo.clone());
    let runtime = TurnRuntime {
        providers: unused_provider(),
        tools: tools.clone(),
        clock: clock.clone(),
        generation_hooks: None,
    };
    let live = resolve_live_document(&session, CONVERSATION, 900)
        .await
        .expect("pi.live");
    let state = agent_state(&session, CONVERSATION).await.expect("agent state");
    let callable = tools.callable_for(&state);
    let inner: Arc<dyn ToolBackend> = Arc::new(
        nous_sessions::tool_backend::SessionToolBackend::new(
            session.clone(),
            runtime,
            None,
            live,
            CONVERSATION,
            callable,
            None,
        ),
    );
    let codemode: Arc<dyn ToolBackend> = Arc::new(CodeModeBackend::new(inner, cfg.spawner));
    // #161 窗口 8：生产同样的释放闸门（release 前读 parent 的持久 deadline / 模型并发上限）。
    let registry = tool::tool_registry_with_gate(
        codemode.clone(),
        Arc::new(pi_durable::tasks::NoToolHooks),
        CodemodeReleaseGate::arc(),
    );
    let scheduler = Scheduler::open(
        session,
        clock,
        registry,
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .expect("打开调度器");
    World {
        path,
        scheduler,
        _backend: codemode,
        echo,
    }
}

impl World {
    async fn start(&self, code: &str) -> i64 {
        start(
            &self.scheduler,
            CONVERSATION,
            &ToolCallSpec::new(CODEMODE_TOOL, json!({ "code": code }), CODEMODE_CALL_ID),
        )
        .await
        .expect("起 codemode 任务")
    }

    async fn run_once(&self, id: i64) -> Value {
        self.scheduler
            .run_task_now(id, InvocationMode::Run)
            .await
            .expect("跑一次 invocation");
        self.record(id).await
    }

    async fn record(&self, id: i64) -> Value {
        let record = self
            .scheduler
            .host()
            .load(id)
            .await
            .expect("读任务")
            .expect("任务还在");
        serde_json::to_value(&record).unwrap()
    }

    async fn to_stable(&self, id: i64) -> Value {
        let record = drive_to_stable(&self.scheduler, id, Arc::new(ManualClock::new(1_000)))
            .await
            .expect("驱动到稳定");
        serde_json::to_value(&record).unwrap()
    }

    async fn to_terminal(&self, id: i64) -> Value {
        let record = self.scheduler.wait_for_task(id).await.expect("codemode 到终态");
        assert_eq!(
            pi_durable::tasks::status(&record).unwrap(),
            TaskStatus::Terminal
        );
        serde_json::to_value(&record).unwrap()
    }
}

fn crash(world: World) -> (PathBuf, Echo) {
    let World {
        path, echo, ..
    } = world;
    (path, echo)
}

// ── 只读落库事实 ──────────────────────────────────────────────────────────

fn read_only(path: &Path) -> Storage {
    Storage::open_read_only(path).expect("只读打开库")
}

fn all_tasks(storage: &Storage) -> Vec<Value> {
    storage
        .scan_tasks(
            &TaskQuery {
                conversation_id: Some(CONVERSATION),
                kind: Some("pi.tool".to_string()),
                ..Default::default()
            },
            200,
            None,
        )
        .expect("扫任务")
        .expect("扫任务")
        .items
}

fn all_entries(storage: &Storage) -> Vec<Value> {
    storage
        .scan_entries(
            &EntryQuery {
                conversation_id: CONVERSATION,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            200,
            None,
        )
        .expect("扫 entry")
        .expect("扫 entry")
        .items
}

fn task_doc(storage: &Storage, kind: &str, task: i64, key: &str) -> Option<(Value, Value)> {
    let record = storage
        .find_document(
            &json!({
                "kind": kind,
                "scope": { "kind": "task", "taskId": task },
                "key": key,
            }),
            DocumentPoint::Current,
        )
        .expect("按地址找文档")?;
    let id = record.get("id").and_then(Value::as_i64)?;
    let doc = storage.materialize(id, DocumentPoint::Current).expect("物化")?;
    Some((record, doc.value))
}

fn run_doc(storage: &Storage, task: i64) -> Value {
    task_doc(storage, "pi.codemode.run", task, "run")
        .unwrap_or_else(|| panic!("run 文档不在库（task {task}）"))
        .1
}

fn nested_tasks(tasks: &[Value]) -> Vec<Value> {
    tasks
        .iter()
        .filter(|task| task["input"]["kind"] == json!("nested"))
        .cloned()
        .collect()
}

fn result_entry(storage: &Storage, task: i64) -> Value {
    all_entries(storage)
        .into_iter()
        .find(|entry| entry["byTaskId"] == json!(task))
        .unwrap_or_else(|| panic!("任务 {task} 的结果 entry 不在转录里"))
}

fn entry_diagnostics(entry: &Value) -> Vec<Value> {
    entry["data"]["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn nested_member(storage: &Storage, parent: i64, key: &str) -> Value {
    task_doc(storage, "pi.tool.nested-call", parent, key)
        .unwrap_or_else(|| panic!("成员文档 {key} 不在库（parent {parent}）"))
        .1
}

fn begin_frames(frames: &Arc<Mutex<Vec<Value>>>) -> Vec<Value> {
    frames
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| frame["type"] == json!("begin"))
        .cloned()
        .collect()
}

// ── 判据 1/2：结构化工具面 + 声明预算（begin 帧与 run 文档一致） ─────────────

#[tokio::test]
async fn c161_p4a_face_is_structured_and_persisted() {
    let path = temp_db("face");
    let calls = vec![open_call(1, "echo", json!({ "v": 1 }))];
    let (spawner, frames) = scripted({
        let calls = calls.clone();
        move |frame| match frame["type"].as_str() {
            Some("hello") => hello_ready(),
            Some("begin") => idle(calls.clone(), json!({})),
            Some("loadSnapshot") => idle(calls.clone(), json!({})),
            Some("snapshot") => snapshot(calls.clone(), &json!({})),
            Some("settle") => ack(),
            Some("advance") => done(),
            other => panic!("脚本宿主收到未预期的帧 {other:?}"),
        }
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start("await tools.echo({ v: 1 }); return 1;").await;
    let parked = world.to_stable(id).await;
    assert_eq!(parked["state"]["status"], json!("waiting"));

    let begin = begin_frames(&frames).remove(0);
    let tools = begin["tools"].as_array().expect("begin.tools 是结构化数组");
    let echo = tools
        .iter()
        .find(|tool| tool["name"] == json!("echo"))
        .expect("echo 在工具面上");
    assert_eq!(echo["jsName"], json!("echo"));
    assert_eq!(echo["description"], json!("counts attempts and echoes v (c161 p4a)"));
    assert_eq!(echo["namespace"], json!("chaos"));
    assert_eq!(echo["structured"], json!(false));
    assert_eq!(echo["deferred"], json!(false));
    assert_eq!(echo["hidden"], json!(false));
    assert_eq!(echo["inputSchema"], json!({ "type": "object" }));
    assert_eq!(echo["outputSchema"], json!({ "type": "string" }));

    // models.* 内部工具在 callable 面上，但 hidden（宿主不列进 tools/ALL_TOOLS/搜索）。
    let classify = tools
        .iter()
        .find(|tool| tool["name"] == json!(CLASSIFY_TOOL))
        .expect("models.classify 内部工具在 callable 面上");
    assert_eq!(classify["hidden"], json!(true));
    assert_eq!(classify["structured"], json!(true));
    assert_eq!(classify["namespace"], json!("models"));
    assert!(
        !tools.iter().any(|tool| tool["name"] == json!(CODEMODE_TOOL)),
        "codemode 自己是 model-only，不在脚本面上"
    );

    assert_eq!(
        begin["declarations"],
        json!({ "budgetTokens": 3000, "charsPerToken": 4 }),
        "声明段的 token 预算字段"
    );
    assert_eq!(
        begin["namespaces"],
        json!([{ "name": "chaos" }, { "name": "models" }]),
        "namespace 按名字排序去重"
    );
    assert_eq!(
        begin["capabilities"],
        json!({ "models": false }),
        "本仓没有模型目录：能力位如实关掉（宿主回真实错误）"
    );

    // run 文档里的启动面快照与下发的面一致（恢复/重放看到同一工具面）。
    let storage = read_only(&path);
    let run = run_doc(&storage, id);
    assert_eq!(run["toolFace"], begin["tools"], "run 文档与 begin 帧同一张面");
    assert_eq!(run["declarations"], begin["declarations"]);
    assert_eq!(run["capabilities"], begin["capabilities"]);
    assert_eq!(run["namespaces"], begin["namespaces"]);
}

// ── 判据 4：`timeout_ms` 并进 run 文档 deadline（重启不延长） ────────────────

#[tokio::test]
async fn c161_p4a_timeout_ms_becomes_the_persisted_deadline() {
    let path = temp_db("deadline");
    let calls = vec![open_call(1, "echo", json!({ "v": 1 }))];
    let (spawner, _frames) = scripted({
        let calls = calls.clone();
        move |frame| match frame["type"].as_str() {
            Some("hello") => hello_ready(),
            // `// @options: {"timeout_ms": 60000}` → 宿主报 deadline = startedAt + 60000。
            Some("begin") => idle(calls.clone(), json!({ "deadline": 61_000 })),
            Some("snapshot") => snapshot(calls.clone(), &json!({ "deadline": 61_000 })),
            Some("settle") => ack(),
            Some("advance") => done(),
            other => panic!("脚本宿主收到未预期的帧 {other:?}"),
        }
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start("// @options: {\"timeout_ms\": 60000}\nawait tools.echo({ v: 1 });").await;
    let _parked = world.to_stable(id).await;

    let storage = read_only(&path);
    let run = run_doc(&storage, id);
    assert_eq!(run["startedAt"], json!(1_000));
    assert_eq!(
        run["deadline"],
        json!(61_000),
        "timeout_ms 的 deadline 持久化进 run 文档；不是固定 30s 兜底"
    );
}

#[tokio::test]
async fn c161_p4a_without_options_the_fallback_deadline_is_30s() {
    let path = temp_db("deadline-fallback");
    let calls = vec![open_call(1, "echo", json!({ "v": 1 }))];
    let (spawner, _frames) = scripted({
        let calls = calls.clone();
        move |frame| match frame["type"].as_str() {
            Some("hello") => hello_ready(),
            Some("begin") => idle(calls.clone(), json!({})),
            Some("loadSnapshot") => idle(calls.clone(), json!({})),
            Some("snapshot") => snapshot(calls.clone(), &json!({})),
            Some("settle") => ack(),
            Some("advance") => done(),
            other => panic!("脚本宿主收到未预期的帧 {other:?}"),
        }
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start("await tools.echo({ v: 1 });").await;
    let _parked = world.to_stable(id).await;
    let storage = read_only(&path);
    assert_eq!(
        run_doc(&storage, id)["deadline"],
        json!(1_000 + 30_000),
        "没有 options 时仍是 30s 兜底（票 §7.5 的固定值）"
    );
}

#[tokio::test]
async fn c161_p4a_expired_restart_does_not_extend_the_deadline_and_does_not_release_the_child() {
    let path = temp_db("deadline-expired");
    let calls = vec![open_call(1, "echo", json!({ "v": 1 }))];
    // deadline = startedAt(1000) + 5000 —— 比 30s 兜底更早，能区分「读持久 deadline」与「又给 30s」。
    let (spawner, _frames) = scripted({
        let calls = calls.clone();
        move |frame| match frame["type"].as_str() {
            Some("hello") => hello_ready(),
            Some("begin") => idle(calls.clone(), json!({ "deadline": 6_000 })),
            Some("snapshot") => snapshot(calls.clone(), &json!({ "deadline": 6_000 })),
            Some("settle") => ack(),
            Some("advance") => done(),
            other => panic!("脚本宿主收到未预期的帧 {other:?}"),
        }
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start("// @options: {\"timeout_ms\": 5000}\nawait tools.echo({ v: 1 });").await;
    let _parked = world.to_stable(id).await;
    assert_eq!(world.echo.attempts(), 0, "窗口 0 只准入，不执行");

    let (path, echo) = crash(world);
    // 停机超过 timeout_ms（但不到 30s 兜底）：持久 deadline 不能让超时无限延长。
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 6_001,
            spawner: Arc::new(ScriptedSpawner {
                frames: Arc::new(Mutex::new(Vec::new())),
                respond: Arc::new(|_frame| panic!("deadline 已过的 resume 不该再起宿主")),
            }),
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["status"], json!("terminal"));
    let (path, echo) = crash(world);
    assert_eq!(
        echo.attempts(),
        0,
        "deadline 已过：已准入但没跑过的 owned nested 不许被释放"
    );
    let storage = read_only(&path);
    let tasks = all_tasks(&storage);
    let nested = nested_tasks(&tasks);
    assert_eq!(nested.len(), 1);
    assert_eq!(
        nested[0]["state"]["outcome"]["status"],
        json!("aborted"),
        "owned nested 按 abort 收敛：{nested:?}"
    );
    let entry = result_entry(&storage, id);
    assert!(
        entry_diagnostics(&entry)
            .iter()
            .any(|d| d["code"] == json!("budget_deadline")),
        "父任务以 budget_deadline 结算：{entry:?}"
    );
}

// ── 判据 4（真宿主）：`// @options:` 的 timeout_ms 真的被宿主报回来 ───────────

#[tokio::test]
async fn c161_p4a_real_host_reports_timeout_ms_in_the_run_deadline() {
    let path = temp_db("deadline-real-host");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            create_conversation: true,
        },
    )
    .await;
    let id = world
        .start("// @options: {\"timeout_ms\": 120000}\nawait tools.echo({ v: 1 });")
        .await;
    let _parked = world.to_stable(id).await;
    let storage = read_only(&path);
    let run = run_doc(&storage, id);
    let started = run["startedAt"].as_i64().expect("startedAt");
    assert_eq!(
        run["deadline"].as_i64().expect("deadline") - started,
        120_000,
        "真宿主按 `// @options: timeout_ms` 报回持久 deadline：{run}"
    );
}

// ── 判据 3：models.* 内部工具（真实错误，不伪造） ────────────────────────────

#[tokio::test]
async fn c161_p4a_models_calls_settle_as_real_unsupported_errors() {
    let path = temp_db("models-error");
    let calls = vec![open_call(
        1,
        CLASSIFY_TOOL,
        json!({ "model": { "provider": "p", "id": "m" }, "context": { "questions": {} } }),
    )];
    let (spawner, frames) = scripted({
        let calls = calls.clone();
        move |frame| match frame["type"].as_str() {
            Some("hello") => hello_ready(),
            Some("begin") => idle(calls.clone(), json!({})),
            Some("loadSnapshot") => idle(calls.clone(), json!({})),
            Some("snapshot") => snapshot(calls.clone(), &json!({})),
            Some("settle") => ack(),
            Some("advance") => done(),
            other => panic!("脚本宿主收到未预期的帧 {other:?}"),
        }
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start("await tools.pi_codemode_models_classify({});").await;
    let _parked = world.to_stable(id).await;

    // 内部工具在 callable 面上（hidden，不进声明），nested 任务按普通 pi.tool 跑一次。
    let begin = begin_frames(&frames).remove(0);
    assert!(begin["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == json!(CLASSIFY_TOOL) && tool["hidden"] == json!(true)));

    // 先只跑那条 nested（父还 waiting），读成员文档 —— 父终态时任务域文档会退役。
    let nested_id = {
        let storage = read_only(&path);
        nested_tasks(&all_tasks(&storage))[0]["id"].as_i64().expect("nested id")
    };
    world.run_once(nested_id).await;
    let storage = read_only(&path);
    let member = nested_member(&storage, id, "c1");
    let result = &member["result"];
    assert_eq!(result["isError"], json!(true), "真实错误结果：{member}");
    assert!(
        result["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == json!("unsupported_capability")),
        "诊断码是 unsupported_capability（不是伪造成功）：{member}"
    );
    assert!(
        result.get("structuredOutput").is_none(),
        "不支持的能力不产出 structuredOutput"
    );
    assert!(nested_tasks(&all_tasks(&storage)).len() == 1);
    assert_eq!(GENERATE_IMAGES_TOOL, "pi.codemode.models.generateImages");
    drop(storage);
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
}

// ── 判据 3（并发上限）：多条模型调用都跑完，没有一条被 abort ─────────────────

#[tokio::test]
async fn c161_p4a_six_model_calls_all_settle_without_abort() {
    let path = temp_db("models-six");
    let calls: Vec<Value> = (1..=6)
        .map(|id| {
            open_call(
                id,
                CLASSIFY_TOOL,
                json!({ "model": { "provider": "p", "id": "m" }, "context": { "questions": {} } }),
            )
        })
        .collect();
    let (spawner, _frames) = scripted({
        let calls = calls.clone();
        move |frame| match frame["type"].as_str() {
            Some("hello") => hello_ready(),
            Some("begin") => idle(calls.clone(), json!({})),
            Some("loadSnapshot") => idle(calls.clone(), json!({})),
            Some("snapshot") => snapshot(calls.clone(), &json!({})),
            Some("settle") => ack(),
            Some("advance") => done(),
            other => panic!("脚本宿主收到未预期的帧 {other:?}"),
        }
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start("await Promise.all([1,2,3,4,5,6].map(() => null));").await;
    let _parked = world.to_stable(id).await;
    let nested_ids: Vec<i64> = {
        let storage = read_only(&path);
        nested_tasks(&all_tasks(&storage))
            .iter()
            .map(|task| task["id"].as_i64().expect("nested id"))
            .collect()
    };
    assert_eq!(nested_ids.len(), 6, "6 条模型调用各一个 nested 任务");
    for nested_id in &nested_ids {
        world.run_once(*nested_id).await;
    }
    // 每一条都结算成**错误结果**，没有一条被 abort / 丢弃（上限只排队，不丢调用）。
    let storage = read_only(&path);
    for (index, task) in nested_tasks(&all_tasks(&storage)).iter().enumerate() {
        assert_eq!(
            task["state"]["outcome"]["status"],
            json!("completed"),
            "模型调用是「跑完并带回错误结果」：{task}"
        );
        let member = nested_member(&storage, id, &format!("c{}", index + 1));
        assert_eq!(member["result"]["isError"], json!(true), "真实错误结果：{member}");
    }
    // 上限是 4（`models::MAX_CONCURRENT_MODEL_CALLS`）：第 5/6 条在闸门里排队，最终都跑到。
    assert_eq!(models::MAX_CONCURRENT_MODEL_CALLS, 4);
    drop(storage);
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
}
