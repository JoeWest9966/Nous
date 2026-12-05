//! 票 #161 阶段 2 的 **§10.2 全窗口 kill -9 矩阵**（Code Mode）。
//!
//! 载体与 `c161_codemode_mainchain.rs` 同一条：真 `SessionToolBackend`、`CodeModeBackend`、
//! 真调度器、真 SQLite、**真 Node 宿主进程**（`prototype/codemode/host/host.mjs`）。
//! 「kill -9」= 丢掉全部内存态（Session / Scheduler / backend / 宿主进程），在同一份
//! storage 上重开（协议 §3 认可的模拟；与 `tasks_sleep.rs` / `g160_chaos_tasks.rs` 同法）。
//! 断言只看**落库事实**：TaskRecord、entry、`pi.codemode.run|journal`、`pi.live`、
//! `pi.tool.nested-call`。
//!
//! 窗口 ↔ 测试（票 §10.2 的十条）：
//!
//! | # | 窗口 | 测试 |
//! |---|------|------|
//! | 1 | begin 后、初始提交前 | `c161_w1_*_before_the_initial_commit`（两条：begin 帧 / snapshot 帧） |
//! | 2 | snapshot+calls 已提交、nested 未执行 | `c161_w2_*` |
//! | 3 | nested execute 中途 | `c161_w3_*`、`c161_w3b_*`（第二波） |
//! | 4 | nested 结果已提交、未交付 VM | `c161_w4_*` |
//! | 5 | settle/advance 后、新 snapshot 未提交 | `c161_w5_*` |
//! | 6 | 新 snapshot+calls 已提交、下一批 nested 未执行 | `c161_w6_*` |
//! | 7 | parked / 慢工具 / 人工审批等待期间 | `c161_w7_*`（时间门）、`c161_w7b_*`（signal 审批门） |
//! | 8 | 最终 outcome 已算/已提交、通用工具终态边界前后 | `c161_w8_*`（边界前）、`c161_w8b_*`（边界后） |
//! | 9 | load 拒绝 → deliveries 重放 → 重放 divergence | `c161_w9_*`（两条）、`c161_w9b_*`（真实旧版 fixture）、`c161_w9c_*`（后一窗口拒载） |
//! | 10 | abort / dropped calls / engine trap / deadline | `c161_w10_*`（四条） |
//!
//! 阶段 4 收口：每个窗口的六条断言（不丢 / 不重复 / 身份不变 / 无双重 store-output /
//! 无重复结果 / 无泄漏槽且只结算一次）统一走 [`assert_window_invariants`]。
//!
//! **杀法**：§10.2 说「分别杀 nous-app、Code Mode Node 进程、二者同时杀」。宿主进程每次
//! invocation 现起现死（2a 的结构性决定），所以「杀 Node」与「二者同时杀」在存储上同一件事：
//! 丢掉宿主 → 驱动方从最后提交点重试/恢复。「杀 nous-app」= 丢掉 Session/Scheduler；窗口 1/2
//! 的「提交前」两种情况的可观察状态相同（没有任何已提交的 codemode 事实），测试在杀点直接用
//! 只读库**证明**这一点（见 `Facts`），不是靠注释声称。
//!
//! **诚实的余量**：driver 仍固定 30s deadline（`// @options:` 归发布车道）；`store()` 的
//! 成功终态应用已判（`c161_w8b_*`/`c161_w9c_*`），但 rewind/fork 的存储层读值矩阵待阶段；
//! discovery/models.* 的生产工具表注册待阶段（宿主侧判据在 `prototype/codemode/host/`）。

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use pi_durable::tasks::signals::{define_signal, SignalResult, SignalState, SignalToken};
use pi_durable::tasks::hooks::{
    Decision, GateSleep, HookApi, HookClass, HookError, StaticToolHooks, ToolCall, ToolHook,
    ToolHookRegistry,
};
use pi_durable::tasks::tool::{
    self, drive_to_stable, start, ToolBackend, ToolCallSpec, ToolRun, ToolRunRequest,
};
use pi_durable::tasks::{InvocationMode, Scheduler, TaskStatus};
use pi_durable::{
    DocumentContent, DocumentPoint, EntryQuery, Storage, StorageWrite, TaskQuery,
};
use nous_sessions::codemode::{
    CodeModeBackend, CodemodeReleaseGate, CodemodeStubTool, HostFailure, HostProcess, HostSpawner,
    NodeHostSpawner, CODEMODE_TOOL,
};
use nous_sessions::turn::{TurnRuntime, ToolSet};
use serde_json::{json, Value};

const CONVERSATION: i64 = 2;
/// 任务级 `tool::start` 的 callId（嵌套身份是 `<它>/c<vm>`）。
const CODEMODE_CALL_ID: &str = "call-cm";
/// 窗口 3 的「慢工具」：足够长，判据只会因超时把它掐断。
const SLOW_EXECUTE: Duration = Duration::from_secs(300);
/// 等「慢工具已经真的进了 execute」的上限（真 Node 起进程 + begin + 提交窗口）。
const SLOW_EXECUTE_TIMEOUT: Duration = Duration::from_secs(10);

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-c161chaos-{tag}-{}-{}.sqlite",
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

/// 宿主的 npm 依赖必须在场 —— 缺了就装；装不上 panic（SKIP 不是 PASS）。
///
/// 判据是并行跑的（这个二进制内 15 条 + workspace 里的 `c161_codemode_mainchain`），
/// 而 rsync 不带 `node_modules`：同一个宿主目录会被多方同时 `npm install`，互相把
/// 对方的半成品删成 `ENOTEMPTY`。所以用**目录锁**把安装串行化（跨进程也有效）。
fn ensure_host_deps() {
    let host_dir = repo_root().join("prototype/codemode/host");
    // 用**入口文件**当「装完了」的标记：半装目录（上次 ENOTEMPTY 的残留）里
    // `@earendil-works/djs/` 目录存在但 `dist/index.js` 不在，不能当成功。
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
                    // 上一次安装的进程死了没清锁：接管它（超时本身就是判据失败的前置）。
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
    // 上一次失败可能留下半装目录：整个删掉重来（`npm install` 不会自己修 ENOTEMPTY）。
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

// ── 计数回声工具（副作用计数 = 「已完成工具不重复」的判据） ─────────────────

#[derive(Clone, Default)]
struct Echo {
    attempts: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    seen: Arc<Mutex<Vec<i64>>>,
    /// 第几次进 execute 时「慢」（0 基）；`None` = 从不。可以跨「杀」改（同一个 Echo 跟着库走）。
    slow_at: Arc<Mutex<Option<u64>>>,
}

impl Echo {
    fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::SeqCst)
    }

    fn completed(&self) -> u64 {
        self.completed.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<i64> {
        self.seen.lock().unwrap().clone()
    }

    /// 让第 `n` 次（0 基，跨「杀」累计）execute 变慢：窗口 3 的「execute 中途」。
    fn set_slow_at(&self, n: Option<u64>) {
        *self.slow_at.lock().unwrap() = n;
    }

    fn is_slow(&self, attempt: u64) -> bool {
        *self.slow_at.lock().unwrap() == Some(attempt)
    }
}

/// 结果 = `echo-<v>`；`attempts` 每次进 execute 都涨（含被掐断的那次），
/// `completed` 只在返回时涨 —— 崩溃恢复的判据读这两个数。
struct ChaosEcho {
    schema: pi_ai::Tool,
    echo: Echo,
}

impl ChaosEcho {
    fn arc(echo: Echo) -> Arc<dyn pi_ai::tool::AgentTool> {
        Arc::new(Self {
            schema: pi_ai::Tool {
                name: "echo".to_string(),
                description: "echo (c161 chaos)".to_string(),
                parameters: pi_ai::types::Schema::new(json!({ "type": "object" })),
                constrained_sampling: None,
            },
            echo,
        })
    }
}

#[async_trait]
impl pi_ai::tool::AgentTool for ChaosEcho {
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
        let attempt = self.echo.attempts.fetch_add(1, Ordering::SeqCst);
        if self.echo.is_slow(attempt) {
            // 窗口 3：真的进了 execute、还没提交任何结果。「杀」由外层 timeout 丢 future。
            tokio::time::sleep(SLOW_EXECUTE).await;
        }
        let v = params.get("v").and_then(Value::as_i64).unwrap_or(0);
        self.echo.completed.fetch_add(1, Ordering::SeqCst);
        self.echo.seen.lock().unwrap().push(v);
        Ok(pi_ai::tool::AgentToolResult::text(format!("echo-{v}")))
    }
}

fn tool_set(echo: Echo) -> Arc<ToolSet> {
    let mut set = ToolSet::new();
    // `replay: safe`：窗口 3（execute 中途被杀）要判「replay-safe 重跑、副作用只完成一次」；
    // 缺省声明是 `replay: unsafe`（那样中断一次就按 `tool_interrupted` 结算，不重跑）。
    set.insert_declared(
        "echo",
        ChaosEcho::arc(echo),
        ToolDecl::new("echo").with_replay(Replay::Safe),
    );
    set.insert_declared(
        CODEMODE_TOOL,
        CodemodeStubTool::arc(),
        ToolDecl::new(CODEMODE_TOOL)
            .with_callers(Callers::model_only())
            .with_replay(Replay::Safe),
    );
    Arc::new(set)
}

fn unused_provider() -> Arc<dyn Provider> {
    FauxProvider::new(FauxScript::new().with_text("unused"))
}

// ── 世界（一份 storage + 一整套内存态；drop = kill -9） ────────────────────

/// 一个用来包 `CodeModeBackend` 的测试包装（窗口 8 的「终态提交前掐住」）。
type WrapFn = Arc<dyn Fn(Arc<dyn ToolBackend>) -> Arc<dyn ToolBackend> + Send + Sync>;

struct WorldConfig {
    clock_ms: u64,
    spawner: Arc<dyn HostSpawner>,
    hooks: Arc<dyn ToolHookRegistry>,
    /// 窗口 3：让**第一次**进 execute 的 echo 变慢（想慢在别的窗口就自己
    /// `echo.set_slow_at(Some(n))` —— 计数跟着库走，跨「杀」累计）。
    slow_first_echo: bool,
    wrap: Option<WrapFn>,
    create_conversation: bool,
}

struct World {
    path: PathBuf,
    scheduler: Arc<Scheduler>,
    /// 保持 backend（以及它持有的 Session）活着；判据不直接调它。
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
    if cfg.slow_first_echo {
        echo.set_slow_at(Some(0));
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
    let backend = match cfg.wrap {
        Some(wrap) => wrap(codemode),
        None => codemode,
    };
    // 每次「重开」都走 `Scheduler::open` 的全局对账（running → pending + restarts+1）。
    // #161 窗口 8：生产同样的释放闸门（reserve 前读 parent 的持久 deadline）。
    let scheduler = Scheduler::open(
        session,
        clock,
        tool::tool_registry_with_gate(
            backend.clone(),
            cfg.hooks,
            CodemodeReleaseGate::arc(),
        ),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .expect("打开调度器");
    World {
        path,
        scheduler,
        _backend: backend,
        echo,
    }
}

fn hooks_none() -> Arc<dyn ToolHookRegistry> {
    Arc::new(pi_durable::tasks::NoToolHooks)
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

    /// 只跑**这一条**任务的一次 invocation（不扫描别的任务）。
    async fn run_once(&self, id: i64) -> Value {
        self.scheduler
            .run_task_now(id, InvocationMode::Run)
            .await
            .expect("跑一次 invocation");
        self.record(id).await
    }

    /// 驱动 codemode 到稳定（终态 / 睡眠 / 等待）。
    async fn to_stable(&self, id: i64) -> Value {
        let record = drive_to_stable(
            &self.scheduler,
            id,
            Arc::new(ManualClock::new(1_000)),
        )
        .await
        .expect("驱动到稳定");
        serde_json::to_value(&record).unwrap()
    }

    /// 驱动 codemode 到终态（会顺带跑 owned nested）。
    async fn to_terminal(&self, id: i64) -> Value {
        let record = self
            .scheduler
            .wait_for_task(id)
            .await
            .expect("codemode 到终态");
        assert_eq!(
            pi_durable::tasks::status(&record).unwrap(),
            TaskStatus::Terminal
        );
        serde_json::to_value(&record).unwrap()
    }
}

/// 丢掉全部内存态（= kill -9），把路径与计数器交回来。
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

fn all_tasks(storage: &Storage, conversation: i64) -> Vec<Value> {
    storage
        .scan_tasks(
            &TaskQuery {
                conversation_id: Some(conversation),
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

fn all_entries(storage: &Storage, conversation: i64) -> Vec<Value> {
    storage
        .scan_entries(
            &EntryQuery {
                conversation_id: conversation,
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

/// 任务域文档（在世）：(record, value)。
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

fn journal_windows(storage: &Storage, task: i64) -> Vec<Value> {
    task_doc(storage, "pi.codemode.journal", task, "journal")
        .unwrap_or_else(|| panic!("journal 文档不在库（task {task}）"))
        .1
        .get("windows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn live_value(storage: &Storage, conversation: i64) -> Value {
    let record = storage
        .find_document(
            &json!({
                "kind": "pi.live",
                "scope": { "kind": "conversation", "conversationId": conversation },
            }),
            DocumentPoint::Current,
        )
        .expect("找 pi.live")
        .expect("pi.live 在库里");
    let id = record["id"].as_i64().expect("pi.live id");
    storage
        .materialize(id, DocumentPoint::Current)
        .expect("物化 pi.live")
        .expect("pi.live 可物化")
        .value
}

fn slots_of(live: &Value, parent: i64) -> Vec<Value> {
    live.get("nestedTools")
        .and_then(Value::as_array)
        .map(|slots| {
            slots
                .iter()
                .filter(|slot| slot["parentTaskId"] == json!(parent))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn codemode_task(tasks: &[Value]) -> Value {
    tasks
        .iter()
        .find(|task| task["input"]["tool"] == json!(CODEMODE_TOOL))
        .cloned()
        .expect("codemode 自己的 pi.tool 任务在库里")
}

fn nested_tasks(tasks: &[Value]) -> Vec<Value> {
    tasks
        .iter()
        .filter(|task| task["input"]["kind"] == json!("nested"))
        .cloned()
        .collect()
}

fn entry_of_task(entries: &[Value], task: i64) -> Value {
    entries
        .iter()
        .find(|entry| entry["byTaskId"] == json!(task))
        .cloned()
        .unwrap_or_else(|| panic!("任务 {task} 的结果 entry 不在转录里"))
}

fn entry_text(entry: &Value) -> String {
    entry["model"][0]["content"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn entry_diagnostics(entry: &Value) -> Vec<Value> {
    entry["data"]["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// 所有 `pi.tool-result` 里由这条任务结算出来的（恰好一条 = 「只结算一次」）。
fn result_entries_of(storage: &Storage, conversation: i64, task: i64) -> Vec<Value> {
    all_entries(storage, conversation)
        .into_iter()
        .filter(|entry| entry["kind"] == json!("pi.tool-result") && entry["byTaskId"] == json!(task))
        .collect()
}

fn assert_nothing_leaked(storage: &Storage, conversation: i64, codemode: i64) {
    let live = live_value(storage, conversation);
    assert!(
        slots_of(&live, codemode).is_empty(),
        "终态后 codemode 名下的嵌套/live 槽必须收掉：{live}"
    );
}

/// 杀点上的落库事实（证明「窗口还没提交」/「只提交到上一窗口」）。
fn facts(path: &Path) -> Value {
    let storage = read_only(path);
    let tasks = all_tasks(&storage, CONVERSATION);
    let nested = nested_tasks(&tasks);
    let nested_terminal = nested
        .iter()
        .filter(|task| task["state"]["status"] == json!("terminal"))
        .count();
    let (run_present, journal_windows) = match tasks
        .iter()
        .find(|task| task["input"]["tool"] == json!(CODEMODE_TOOL))
    {
        Some(task) => {
            let id = task["id"].as_i64().expect("codemode task id");
            (
                task_doc(&storage, "pi.codemode.run", id, "run").is_some(),
                task_doc(&storage, "pi.codemode.journal", id, "journal")
                    .map(|(_, value)| value["windows"].as_array().map(Vec::len).unwrap_or(0)),
            )
        }
        None => (false, None),
    };
    json!({
        "runPresent": run_present,
        "journalWindows": journal_windows,
        "nested": nested.len(),
        "nestedTerminal": nested_terminal,
    })
}

// ── 宿主包装（杀在指定帧 / 拒载 / 重放分歧 / trap） ────────────────────────

type ProcessWrap = Box<dyn Fn(Box<dyn HostProcess>) -> Box<dyn HostProcess> + Send + Sync>;

/// 只包住第 `arm` 次 `spawn()`（0 基）；其余进程原样放行。
struct ArmedSpawner {
    inner: Arc<dyn HostSpawner>,
    arm: u64,
    spawns: AtomicU64,
    wrap: ProcessWrap,
}

impl HostSpawner for ArmedSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        let process = self.inner.spawn()?;
        let index = self.spawns.fetch_add(1, Ordering::SeqCst);
        if index == self.arm {
            Ok((self.wrap)(process))
        } else {
            Ok(process)
        }
    }
}

fn armed(
    inner: Arc<dyn HostSpawner>,
    arm: u64,
    wrap: impl Fn(Box<dyn HostProcess>) -> Box<dyn HostProcess> + Send + Sync + 'static,
) -> Arc<dyn HostSpawner> {
    Arc::new(ArmedSpawner {
        inner,
        arm,
        spawns: AtomicU64::new(0),
        wrap: Box::new(wrap),
    })
}

type Probe = Arc<dyn Fn() + Send + Sync>;

/// 见到第 `nth` 个 `frame` 类型的帧就杀真宿主、报 Gone（= 宿主/进程被 kill -9）。
struct KillOnFrame {
    inner: Box<dyn HostProcess>,
    frame: &'static str,
    nth: u64,
    seen: AtomicU64,
    probe: Option<Probe>,
}

impl HostProcess for KillOnFrame {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        if frame.get("type").and_then(Value::as_str) == Some(self.frame)
            && self.seen.fetch_add(1, Ordering::SeqCst) == self.nth
        {
            if let Some(probe) = &self.probe {
                probe();
            }
            self.inner.kill();
            return Err(HostFailure::Gone(format!(
                "c161 chaos: host killed on {:?} frame (simulated kill -9)",
                self.frame
            )));
        }
        self.inner.request(frame, timeout)
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

/// `loadSnapshot` 一律回 `snapshot_rejected`（= djs 升级后拒载），之后交给真实宿主。
struct RejectSnapshot {
    inner: Box<dyn HostProcess>,
}

impl HostProcess for RejectSnapshot {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        if frame.get("type").and_then(Value::as_str) == Some("loadSnapshot") {
            let req = frame.get("req").cloned();
            self.inner.kill();
            let mut error = json!({
                "type": "error",
                "code": "snapshot_rejected",
                "message": "c161 chaos: simulated djs upgrade rejection",
                "fatal": false,
            });
            if let Some(req) = req {
                error["req"] = req;
            }
            return Ok(error);
        }
        self.inner.request(frame, timeout)
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

/// 拒载 + 重放 divergence：`begin(deliveries)` 返回一份与 run 文档不一致的 idle 状态。
struct DivergentReplay {
    inner: Box<dyn HostProcess>,
}

impl HostProcess for DivergentReplay {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        match frame.get("type").and_then(Value::as_str) {
            Some("loadSnapshot") => {
                let req = frame.get("req").cloned();
                self.inner.kill();
                let mut error = json!({
                    "type": "error",
                    "code": "snapshot_rejected",
                    "message": "c161 chaos: simulated djs upgrade rejection (divergence run)",
                    "fatal": false,
                });
                if let Some(req) = req {
                    error["req"] = req;
                }
                Ok(error)
            }
            // 重放 begin：VM 报出的 open call 与 run 文档的映射不同（id / 实参都变了）。
            Some("begin") => Ok(json!({
                "type": "state",
                "state": "idle",
                "calls": [{ "id": 999, "fn": "tools.echo", "args": [{ "v": 7 }] }],
                "fuelUsed": 0,
                "output": [],
            })),
            _ => self.inner.request(frame, timeout),
        }
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

/// `advance` 回一个 engine trap 错误帧（规范允许的脚本级结局：销毁沙箱，不重试）。
struct TrapOnAdvance {
    inner: Box<dyn HostProcess>,
}

impl HostProcess for TrapOnAdvance {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        if frame.get("type").and_then(Value::as_str) == Some("advance") {
            self.inner.kill();
            return Ok(json!({
                "type": "error",
                "code": "engine_trap",
                "message": "c161 chaos: simulated engine trap",
                "fatal": true,
            }));
        }
        self.inner.request(frame, timeout)
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

// ── 窗口 8 的后端包装：终态结果已算、提交前「掐住」 ─────────────────────────

/// `CodeModeBackend` 外面的测试包装：codemode 的 execute 返回**终态结果**时通知测试、
/// 然后永远 pending（提交还没发生）。abort 掉驱动 future = 「终态边界前被 kill -9」。
struct HoldFinal {
    inner: Arc<dyn ToolBackend>,
    gate: Arc<tokio::sync::Semaphore>,
    held: Arc<AtomicBool>,
    run_docs: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl ToolBackend for HoldFinal {
    fn replay(&self, tool: &str) -> Replay {
        self.inner.replay(tool)
    }

    fn resolve(&self, name: &str) -> Option<pi_durable::tasks::tool::ResolvedTool> {
        self.inner.resolve(name)
    }

    fn validate(
        &self,
        tool: &pi_durable::tasks::tool::ResolvedTool,
        arguments: &Value,
    ) -> Result<Value, String> {
        self.inner.validate(tool, arguments)
    }

    fn callable(&self, conversation: i64) -> Option<Vec<ToolDecl>> {
        self.inner.callable(conversation)
    }

    async fn cancel(
        &self,
        tool: &str,
        arguments: &Value,
        checkpoint: Option<Value>,
    ) -> Result<(), String> {
        self.inner.cancel(tool, arguments, checkpoint).await
    }

    async fn after_tool(
        &self,
        tool: &str,
        result: pi_durable::tasks::tool::ToolExecutionResult,
    ) -> pi_durable::tasks::tool::ToolExecutionResult {
        self.inner.after_tool(tool, result).await
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        let tool = request.tool.clone();
        let run = self.inner.execute(request).await?;
        if tool == CODEMODE_TOOL {
            // 只观察「终态那批写」：run 文档的当前 value（含 outcome）。
            match &run {
                ToolRun::ResultWithWrites { writes, .. } => {
                    for write in writes {
                        if let StorageWrite::DocumentChange {
                            content: pi_durable::DocumentContent::Base { value, .. },
                            ..
                        } = write
                        {
                            // run 文档的**值**不带 `kind`（那在 record 上）：按 semantics 认它。
                            if value
                                .get("semantics")
                                .and_then(|semantics| semantics.get("codemode"))
                                .is_some()
                            {
                                self.run_docs.lock().unwrap().push(value.clone());
                            }
                        }
                    }
                }
                // 不入库的终态结果（begin 就 done/threw）：记个标记，断言能看出走错了路。
                ToolRun::Result(_) => {
                    self.run_docs
                        .lock()
                        .unwrap()
                        .push(json!({ "marker": "ToolRun::Result (no writes)" }));
                }
                ToolRun::Park { .. } => {}
            }
            if matches!(
                &run,
                ToolRun::Result(_) | ToolRun::ResultWithWrites { .. }
            ) {
                self.held.store(true, Ordering::SeqCst);
                self.gate.add_permits(1);
                std::future::pending::<()>().await;
            }
        }
        Ok(run)
    }
}

// ── gate：慢工具（时间感知，避免到点后原地打转） ──────────────────────────

struct SlowGate {
    tool: &'static str,
    until: u64,
}

#[async_trait]
impl ToolHook for SlowGate {
    fn name(&self) -> &str {
        "c161-chaos-slow-gate"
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
        if call.name == self.tool && (api.now_ms().max(0) as u64) < self.until {
            Ok(Decision::Sleep(GateSleep {
                until: Some(self.until),
                signals: Vec::new(),
            }))
        } else {
            Ok(Decision::Pass)
        }
    }
}

fn slow_gate(tool: &'static str, until: u64) -> Arc<dyn ToolHookRegistry> {
    StaticToolHooks::new(vec![Arc::new(SlowGate { tool, until })])
}

// ── 共用判据片段 ──────────────────────────────────────────────────────────

/// 一条完成的 codemode：恰好一条结果 entry、没有泄漏槽、run/journal 随终态退役。
fn assert_completed_once(path: &Path, codemode: i64, expect_error: bool) -> Value {
    let storage = read_only(path);
    let entry = entry_of_task(&all_entries(&storage, CONVERSATION), codemode);
    assert_eq!(
        entry["model"][0]["isError"], json!(expect_error),
        "结果 entry 的 isError：{entry}"
    );
    let results = result_entries_of(&storage, CONVERSATION, codemode);
    assert_eq!(results.len(), 1, "codemode 只结算一次：{results:?}");
    assert_nothing_leaked(&storage, CONVERSATION, codemode);
    entry
}

fn assert_retired(path: &Path, run_doc_id: i64, journal_doc_id: i64) {
    let storage = read_only(path);
    let run = storage.document(run_doc_id).expect("读 run 文档记录");
    let journal = storage.document(journal_doc_id).expect("读 journal 文档记录");
    for (name, record) in [("run", run), ("journal", journal)] {
        let record = record.unwrap_or_else(|| panic!("{name} 文档记录被删了（应留在退役态）"));
        assert!(
            !record["retiredAt"].is_null(),
            "{name} 文档必须随任务终态退役、且只退役一次：{record}"
        );
    }
}

const ONE_CALL: &str = "console.log(\"tick\");\nconst c = await tools.echo({ v: 1 });\nreturn \"got \" + c;";

const TWO_WAVES: &str = "console.log(\"tick\");\n\
    const a = await tools.echo({ v: 1 });\n\
    const b = await tools.echo({ v: 2 });\n\
    return [a, b];";

// ── 窗口 1：begin 后、初始提交前 ──────────────────────────────────────────

async fn w1(tag: &str, frame: &'static str) {
    let path = temp_db(tag);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let probe: Probe = {
        let path = path.clone();
        let seen = seen.clone();
        Arc::new(move || seen.lock().unwrap().push(facts(&path)))
    };
    let spawner = armed(real_spawner(), 0, move |process| {
        Box::new(KillOnFrame {
            inner: process,
            frame,
            nth: 0,
            seen: AtomicU64::new(0),
            probe: Some(probe.clone()),
        })
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "窗口 1 的宿主死亡不是脚本结局：{terminal:?}"
    );

    let killed_at = seen.lock().unwrap().clone();
    assert_eq!(killed_at.len(), 1, "只在分配的窗口杀一次：{killed_at:?}");
    assert_eq!(
        killed_at[0]["runPresent"], json!(false),
        "窗口 1：杀点上没有任何已提交的 run 文档：{killed_at:?}"
    );
    assert_eq!(
        killed_at[0]["nested"], json!(0),
        "窗口 1：杀点上没有半建 nested：{killed_at:?}"
    );

    let (path, echo) = crash(world);
    assert_eq!(echo.completed(), 1, "重试不重发已完成副作用");
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1, "窗口提交前丢句柄不留半建嵌套");
    assert_eq!(nested[0]["state"]["status"], json!("terminal"));
    let entry = assert_completed_once(&path, id, false);
    assert!(
        entry_text(&entry).contains("got echo-1"),
        "脚本不丢：{}",
        entry_text(&entry)
    );
}

#[tokio::test]
async fn c161_w1_kill_after_begin_before_the_initial_commit() {
    w1("w1-begin", "begin").await;
}

#[tokio::test]
async fn c161_w1_kill_at_snapshot_before_the_initial_commit() {
    w1("w1-snapshot", "snapshot").await;
}

// ── 窗口 2：snapshot+calls 已提交、nested 尚未执行 ────────────────────────

#[tokio::test]
async fn c161_w2_kill_after_the_window_commit_before_nested_runs() {
    let path = temp_db("w2");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let parked = world.to_stable(id).await;
    assert_eq!(
        pi_durable::tasks::status(
            &serde_json::from_value(parked.clone()).expect("TaskRecord")
        )
        .unwrap(),
        TaskStatus::Waiting,
        "窗口 0 之后 park 在 nested 上：{parked:?}"
    );

    let (nested_id, nested_key, run_doc_id, journal_doc_id);
    {
        let storage = read_only(&path);
        let tasks = all_tasks(&storage, CONVERSATION);
        let nested = nested_tasks(&tasks);
        assert_eq!(nested.len(), 1, "恰好一个嵌套任务：{tasks:?}");
        assert_eq!(
            nested[0]["state"]["status"], json!("pending"),
            "窗口 2：snapshot+calls 已提交、nested 未执行"
        );
        nested_id = nested[0]["id"].as_i64().unwrap();
        let run = run_doc(&storage, id);
        assert_eq!(run["openCalls"][0]["task"], json!(nested_id));
        nested_key = run["openCalls"][0]["key"].as_str().unwrap().to_string();
        assert_eq!(
            nested[0]["input"]["callId"],
            json!(format!("{CODEMODE_CALL_ID}/{nested_key}")),
            "嵌套身份必须是 <codemodeCallId>/c<n>"
        );
        assert!(run["outcome"].is_null(), "parked 时还没有 outcome：{run}");
        run_doc_id = task_doc(&storage, "pi.codemode.run", id, "run").unwrap().0["id"]
            .as_i64()
            .unwrap();
        journal_doc_id = task_doc(&storage, "pi.codemode.journal", id, "journal")
            .unwrap()
            .0["id"]
            .as_i64()
            .unwrap();
        let live = live_value(&storage, CONVERSATION);
        assert_eq!(slots_of(&live, id).len(), 1, "嵌套槽与子任务同批准入：{live}");
        assert_eq!(world.echo.completed(), 0, "nested 还没执行过");
    }

    let (path, echo) = crash(world);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    assert_eq!(world.echo.completed(), 0, "重开还没跑 nested");
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let (path, echo) = crash(world);

    assert_eq!(echo.completed(), 1, "重开后嵌套工具恰好执行一次");
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1, "重开不重复准入");
    assert_eq!(nested[0]["id"], json!(nested_id), "未决调用身份不变");
    assert_eq!(
        nested[0]["input"]["callId"],
        json!(format!("{CODEMODE_CALL_ID}/{nested_key}"))
    );
    let entry = assert_completed_once(&path, id, false);
    assert!(entry_text(&entry).contains("got echo-1"));
    assert_retired(&path, run_doc_id, journal_doc_id);
}

// ── 窗口 3：nested execute 中途 ───────────────────────────────────────────

#[tokio::test]
async fn c161_w3_kill_while_the_nested_tool_is_executing() {
    let path = temp_db("w3");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: true,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;

    // 把 codemode 驱动到终态；nested 进 execute 后第一次是「慢」的 —— 超时丢掉 future = kill -9。
    let elapsed = tokio::time::timeout(
        SLOW_EXECUTE_TIMEOUT,
        world.scheduler.wait_for_task(id),
    )
    .await;
    assert!(elapsed.is_err(), "慢工具必须把判据卡在 execute 中途");
    assert_eq!(world.echo.attempts(), 1, "第一趟真的进了 execute");
    assert_eq!(world.echo.completed(), 0, "被掐断的那次没有完成");

    {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(nested.len(), 1);
        assert_eq!(
            nested[0]["state"]["status"], json!("running"),
            "kill 点在 nested execute 中途：{nested:?}"
        );
    }

    let (path, echo) = crash(world);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: true,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(
            nested[0]["state"]["status"], json!("pending"),
            "重开对账把 running 变回 pending（从哪里续由 checkpoint 决定）：{nested:?}"
        );
        assert_eq!(
            nested[0]["state"]["checkpoint"]["phase"], json!("execute"),
            "续跑点是 execute（intent 已提交）：{nested:?}"
        );
    }
    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "execute 中途被杀不是脚本结局：{terminal:?}"
    );
    let (path, echo) = crash(world);
    assert_eq!(echo.attempts(), 2, "replay=safe 的嵌套调用重跑一次");
    assert_eq!(echo.completed(), 1, "副作用恰好完成一次");
    assert_eq!(echo.seen(), vec![1], "结果只交付一次");
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1, "不重复准入");
    assert_eq!(nested[0]["state"]["status"], json!("terminal"));
    let entry = assert_completed_once(&path, id, false);
    assert!(entry_text(&entry).contains("got echo-1"));
}

// ── 窗口 4：nested 结果已提交、尚未交付 VM ────────────────────────────────

#[tokio::test]
async fn c161_w4_kill_after_the_nested_result_commits_before_delivery() {
    let path = temp_db("w4");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let _parked = world.to_stable(id).await;

    let (nested_id, nested_key) = {
        let storage = read_only(&path);
        let run = run_doc(&storage, id);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(nested.len(), 1);
        let key = run["openCalls"][0]["key"].as_str().unwrap().to_string();
        (nested[0]["id"].as_i64().unwrap(), key)
    };

    // 只跑 nested 那条任务：结果落 NestedCallDoc，codemode 仍 parked（还没交付 VM）。
    world.run_once(nested_id).await;
    {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(nested[0]["state"]["status"], json!("terminal"));
        let member = task_doc(&storage, "pi.tool.nested-call", id, &nested_key)
            .expect("NestedCallDoc 在 codemode 任务域里");
        assert_eq!(
            member.1["result"]["structuredOutput"], json!("echo-1"),
            "嵌套结果已提交（NestedCallDoc 是权威）：{member:?}"
        );
        let run = run_doc(&storage, id);
        assert!(run["outcome"].is_null(), "结果还没交付 VM：{run}");
        assert_eq!(run["openCalls"][0]["task"], json!(nested_id));
        assert_eq!(world.echo.completed(), 1);
    }

    let (path, echo) = crash(world);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let (path, echo) = crash(world);

    assert_eq!(echo.completed(), 1, "已提交的嵌套结果不重跑");
    assert_eq!(echo.seen(), vec![1]);
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1);
    assert_eq!(nested[0]["id"], json!(nested_id), "未决调用身份不变");
    assert_eq!(
        nested[0]["input"]["callId"],
        json!(format!("{CODEMODE_CALL_ID}/{nested_key}"))
    );
    let entry = assert_completed_once(&path, id, false);
    assert!(
        entry_text(&entry).contains("got echo-1"),
        "交付的是已提交的那份结果：{}",
        entry_text(&entry)
    );
}

// ── 窗口 5：settle/advance 后、新 snapshot 提交前 ──────────────────────────

#[tokio::test]
async fn c161_w5_kill_after_settle_and_advance_before_the_new_snapshot_commit() {
    let path = temp_db("w5");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let probe: Probe = {
        let path = path.clone();
        let seen = seen.clone();
        Arc::new(move || seen.lock().unwrap().push(facts(&path)))
    };
    // 第 2 次 spawn 是 resume：hello → loadSnapshot → settle → advance → snapshot（杀在这里）。
    let spawner = armed(real_spawner(), 1, move |process| {
        Box::new(KillOnFrame {
            inner: process,
            frame: "snapshot",
            nth: 0,
            seen: AtomicU64::new(0),
            probe: Some(probe.clone()),
        })
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(TWO_WAVES).await;
    let _parked = world.to_stable(id).await;

    let first_nested = {
        let storage = read_only(&path);
        let run = run_doc(&storage, id);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(nested.len(), 1);
        let vm1 = run["openCalls"][0]["vm"].as_i64().unwrap();
        (nested[0]["id"].as_i64().unwrap(), vm1)
    };
    // 第一批 nested 结算（结果已提交、还没交付）。
    world.run_once(first_nested.0).await;

    // 跑**一次** codemode invocation：resume → settle/advance → snapshot 被杀 → 重试 →
    // 第二次 snapshot 提交窗口 1 → park 在第二批 nested 上。
    let parked = world.run_once(id).await;
    assert_eq!(
        pi_durable::tasks::status(
            &serde_json::from_value(parked.clone()).expect("TaskRecord")
        )
        .unwrap(),
        TaskStatus::Waiting,
        "窗口 1 提交后 park 在第二批 nested 上：{parked:?}"
    );

    let killed_at = seen.lock().unwrap().clone();
    assert_eq!(killed_at.len(), 1, "只在窗口 5 杀一次：{killed_at:?}");
    assert_eq!(
        killed_at[0]["journalWindows"], json!(1),
        "窗口 5：杀点上只有窗口 0 已提交、窗口 1 未提交：{killed_at:?}"
    );
    assert_eq!(
        killed_at[0]["nested"], json!(1),
        "窗口 5：杀点上还没有第二批 nested 准入：{killed_at:?}"
    );
    assert_eq!(
        killed_at[0]["nestedTerminal"], json!(1),
        "窗口 5：杀点上第一批 nested 的结果**已**提交（还没交付 VM）"
    );

    {
        let storage = read_only(&path);
        let windows = journal_windows(&storage, id);
        assert_eq!(windows.len(), 2, "重试后只多一个窗口（没有双重提交）：{windows:?}");
        let run = run_doc(&storage, id);
        let open_calls = run["openCalls"].as_array().unwrap();
        assert_eq!(open_calls.len(), 1, "新窗口只有第二批的 open call：{run}");
        let vm2 = open_calls[0]["vm"].as_i64().unwrap();
        assert_ne!(vm2, first_nested.1, "settle 后旧 VM call id 不再出现在新窗口");
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(nested.len(), 2, "两批 exactly 一个子任务：{nested:?}");
        let second = nested
            .iter()
            .find(|task| task["id"] != json!(first_nested.0))
            .expect("第二批 nested");
        assert_eq!(second["state"]["status"], json!("pending"));
        assert_eq!(
            second["input"]["callId"],
            json!(format!(
                "{CODEMODE_CALL_ID}/{}",
                open_calls[0]["key"].as_str().unwrap()
            )),
            "未决调用身份不变"
        );
        assert_eq!(world.echo.seen(), vec![1], "重放不重复执行第一批工具");
    }

    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let (path, echo) = crash(world);
    assert_eq!(echo.completed(), 2, "两批工具各完成一次");
    assert_eq!(echo.seen(), vec![1, 2], "没有重复副作用、也没有丢调用");
    let entry = assert_completed_once(&path, id, false);
    let text = entry_text(&entry);
    assert_eq!(text.matches("tick").count(), 1, "缓冲 output 不重复：{text:?}");
    assert!(text.contains("echo-1") && text.contains("echo-2"));
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 2, "窗口重试不重复准入");
}

// ── 窗口 6：新 snapshot+calls 已提交、下一批 nested 未执行 ─────────────────

#[tokio::test]
async fn c161_w6_kill_after_the_second_window_commit_before_the_next_nested_batch() {
    let path = temp_db("w6");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(TWO_WAVES).await;
    let _parked = world.to_stable(id).await;

    let first_nested = {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        nested[0]["id"].as_i64().unwrap()
    };
    world.run_once(first_nested).await;
    let parked = world.run_once(id).await;
    assert_eq!(
        pi_durable::tasks::status(
            &serde_json::from_value(parked.clone()).expect("TaskRecord")
        )
        .unwrap(),
        TaskStatus::Waiting
    );

    let (second_nested, second_key) = {
        let storage = read_only(&path);
        let run = run_doc(&storage, id);
        assert_eq!(run["openCalls"].as_array().unwrap().len(), 1);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(nested.len(), 2, "窗口 1 提交时第二批 nested 已准入：{nested:?}");
        let second = nested
            .iter()
            .find(|task| task["id"] != json!(first_nested))
            .expect("第二批 nested");
        assert_eq!(
            second["state"]["status"], json!("pending"),
            "窗口 6：新 snapshot+calls 已提交、nested 未执行"
        );
        let key = run["openCalls"][0]["key"].as_str().unwrap().to_string();
        assert_eq!(
            second["input"]["callId"],
            json!(format!("{CODEMODE_CALL_ID}/{key}"))
        );
        (second["id"].as_i64().unwrap(), key)
    };
    assert_eq!(world.echo.seen(), vec![1], "第二批还没跑");

    let (path, echo) = crash(world);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    assert_eq!(world.echo.seen(), vec![1], "重开还没跑第二批");
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let (path, echo) = crash(world);
    assert_eq!(echo.seen(), vec![1, 2], "已完成的不重跑、未执行的补上");
    assert_eq!(echo.completed(), 2);

    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 2);
    let second = nested
        .iter()
        .find(|task| task["id"] == json!(second_nested))
        .expect("第二批 nested 身份不变");
    assert_eq!(second["state"]["status"], json!("terminal"));
    assert_eq!(
        second["input"]["callId"],
        json!(format!("{CODEMODE_CALL_ID}/{second_key}"))
    );
    let entry = assert_completed_once(&path, id, false);
    let text = entry_text(&entry);
    assert_eq!(text.matches("tick").count(), 1, "output 不重复：{text:?}");
}

// ── 窗口 7：parked / 慢工具等待期间 ───────────────────────────────────────

#[tokio::test]
async fn c161_w7_kill_while_parked_on_a_slow_tool() {
    let path = temp_db("w7");
    let until = 5_000_u64;
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: slow_gate("echo", until),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let parked = world.to_stable(id).await;
    assert_eq!(
        pi_durable::tasks::status(
            &serde_json::from_value(parked.clone()).expect("TaskRecord")
        )
        .unwrap(),
        TaskStatus::Waiting
    );
    // 让嵌套任务真的走到 gate：只有它的 invocation 会把工具 park 在睡眠门上。
    let nested_id = {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        nested[0]["id"].as_i64().unwrap()
    };
    world.run_once(nested_id).await;
    {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        assert_eq!(nested.len(), 1);
        assert_eq!(
            nested[0]["state"]["status"], json!("sleeping"),
            "慢工具在 gate 上 sleeping：{nested:?}"
        );
        let live = live_value(&storage, CONVERSATION);
        let slots = slots_of(&live, id);
        assert_eq!(slots.len(), 1, "parked 期间槽在场：{live}");
        assert_eq!(slots[0]["status"], json!("sleeping"));
        assert_eq!(world.echo.attempts(), 0, "parked 期间工具没执行");
    }

    let (path, echo) = crash(world);
    // 重开时注入钟已过 until：park 不占进程，到点从 checkpoint 续跑。
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 6_000,
            spawner: real_spawner(),
            hooks: slow_gate("echo", until),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let (path, echo) = crash(world);
    assert_eq!(echo.attempts(), 1, "慢工具只执行一次");
    assert_eq!(echo.seen(), vec![1]);
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1);
    assert_eq!(nested[0]["state"]["status"], json!("terminal"));
    let entry = assert_completed_once(&path, id, false);
    assert!(entry_text(&entry).contains("got echo-1"));
}

// ── 窗口 8：最终 outcome 已算、通用工具终态边界前后 ────────────────────────

#[tokio::test]
async fn c161_w8_kill_at_the_terminal_commit_boundary_and_reopen_after_it() {
    let path = temp_db("w8");
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let held = Arc::new(AtomicBool::new(false));
    let run_docs = Arc::new(Mutex::new(Vec::new()));
    let wrap: WrapFn = {
        let gate = gate.clone();
        let held = held.clone();
        let run_docs = run_docs.clone();
        Arc::new(move |inner| {
            Arc::new(HoldFinal {
                inner,
                gate: gate.clone(),
                held: held.clone(),
                run_docs: run_docs.clone(),
            }) as Arc<dyn ToolBackend>
        })
    };
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: Some(wrap),
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;

    // 在后台把驱动跑到「终态结果已算、还没提交」，再 abort 掉 = 终态边界前的 kill -9。
    let drive = {
        let scheduler = world.scheduler.clone();
        tokio::spawn(async move { scheduler.wait_for_task(id).await })
    };
    let permit = tokio::time::timeout(Duration::from_secs(60), gate.acquire())
        .await
        .expect("必须到达终态提交边界")
        .expect("semaphore 不关");
    permit.forget();
    assert!(held.load(Ordering::SeqCst), "掐在 codemode 的终态结果上");
    drive.abort();
    let _ = drive.await;

    // 终态边界前：run 文档仍在世、outcome 还是 null（那批写没提交）。
    {
        let storage = read_only(&path);
        let run = run_doc(&storage, id);
        assert!(run["outcome"].is_null(), "终态提交还没落：{run}");
        let pending = run_docs.lock().unwrap().clone();
        assert_eq!(
            pending.len(),
            1,
            "终态那批写已经算好（含 run 文档的 outcome），只是还没提交：{pending:?}"
        );
        assert_eq!(
            pending[0]["outcome"]["status"], json!("done"),
            "窗口 8：最终 run outcome 已算、未提交：{}",
            pending[0]["outcome"]
        );
        assert_eq!(world.echo.completed(), 1, "nested 的副作用已提交、不重跑");
    }

    let (path, echo) = crash(world);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "终态边界前被杀：重开后从最后提交点收尾：{terminal:?}"
    );
    let (path, echo) = crash(world);
    assert_eq!(echo.completed(), 1, "收尾不重跑已提交的嵌套工具");
    assert_eq!(echo.seen(), vec![1]);
    let entry = assert_completed_once(&path, id, false);
    assert!(entry_text(&entry).contains("got echo-1"));

    // 终态边界**之后**：重开只返回已提交结果，不再起 VM、不再结算。
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let again = world.record(id).await;
    assert_eq!(again["state"]["status"], json!("terminal"));
    let (path, echo) = crash(world);
    assert_eq!(echo.completed(), 1, "终态之后不再执行任何工具");
    let storage = read_only(&path);
    assert_eq!(
        result_entries_of(&storage, CONVERSATION, id).len(),
        1,
        "最终只结算一次"
    );
    assert_nothing_leaked(&storage, CONVERSATION, id);
}

// ── 窗口 9：load 拒绝 → deliveries 重放 / 重放 divergence ─────────────────

#[tokio::test]
async fn c161_w9_snapshot_rejection_replays_deliveries_without_new_side_effects() {
    let path = temp_db("w9-replay");
    let spawner = armed(real_spawner(), 1, |process| {
        Box::new(RejectSnapshot { inner: process })
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let _parked = world.to_stable(id).await;
    let nested = {
        let storage = read_only(&path);
        nested_tasks(&all_tasks(&storage, CONVERSATION))[0]["id"]
            .as_i64()
            .unwrap()
    };
    world.run_once(nested).await;

    // resume：loadSnapshot 被拒 → begin+deliveries 重放 → settle → done。
    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "拒载走重放分支：{terminal:?}"
    );
    let (path, echo) = crash(world);
    assert_eq!(echo.completed(), 1, "重放期间不执行任何新 nested 副作用");
    assert_eq!(echo.seen(), vec![1]);
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1, "重放不重复准入");
    let entry = assert_completed_once(&path, id, false);
    assert!(
        entry_text(&entry).contains("got echo-1"),
        "deliveries 重放交付的是同一份已提交结果：{}",
        entry_text(&entry)
    );
}

#[tokio::test]
async fn c161_w9_replay_divergence_settles_once_and_releases_no_new_calls() {
    let path = temp_db("w9-diverge");
    let spawner = armed(real_spawner(), 1, |process| {
        Box::new(DivergentReplay { inner: process })
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let _parked = world.to_stable(id).await;
    let nested = {
        let storage = read_only(&path);
        nested_tasks(&all_tasks(&storage, CONVERSATION))[0]["id"]
            .as_i64()
            .unwrap()
    };
    world.run_once(nested).await;

    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("failed"),
        "重放 divergence 是失败结局（不是继续释放新调用）：{terminal:?}"
    );
    let (path, echo) = crash(world);
    assert_eq!(echo.completed(), 1, "divergence 不重跑、也不再跑新调用");
    let storage = read_only(&path);
    let tasks = all_tasks(&storage, CONVERSATION);
    let nested = nested_tasks(&tasks);
    assert_eq!(nested.len(), 1, "divergence 不再准入新的 nested：{tasks:?}");
    let entry = assert_completed_once(&path, id, true);
    let text = entry_text(&entry);
    assert!(
        text.contains("diverged"),
        "错误文本点名 divergence：{text:?}"
    );
    let codemode = codemode_task(&tasks);
    assert_eq!(
        codemode["state"]["status"], json!("terminal"),
        "divergence 不把任务留成在飞：{codemode:?}"
    );
}

// ── 窗口 10：abort / dropped calls / engine trap / deadline ────────────────

#[tokio::test]
async fn c161_w10_kill_during_the_abort_cascade() {
    let path = temp_db("w10-abort");
    let until = 4_102_444_800_000_u64; // 2100：判据里不会到点
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: slow_gate("echo", until),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let _parked = world.to_stable(id).await;

    // 只落 abort mark，然后立刻 kill —— 级联还没跑。
    world
        .scheduler
        .host()
        .set_abort(id, None)
        .await
        .expect("abort mark");
    let (path, echo) = crash(world);

    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: slow_gate("echo", until),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("aborted"),
        "abort 级联：codemode 按 aborted 收敛：{terminal:?}"
    );
    let (path, echo) = crash(world);
    assert_eq!(echo.attempts(), 0, "abort 不释放新调用");
    let storage = read_only(&path);
    let tasks = all_tasks(&storage, CONVERSATION);
    let nested = nested_tasks(&tasks);
    assert_eq!(nested.len(), 1, "abort 不释放新调用：{tasks:?}");
    assert_eq!(
        nested[0]["state"]["outcome"]["status"], json!("aborted"),
        "owned nested 按 abort 收敛：{nested:?}"
    );
    let entry = assert_completed_once(&path, id, true);
    assert_eq!(
        entry_diagnostics(&entry)
            .iter()
            .filter_map(|d| d["code"].as_str())
            .collect::<Vec<_>>(),
        vec!["aborted"],
        "codemode 的终态是 aborted：{entry:?}"
    );
}

#[tokio::test]
async fn c161_w10_dropped_calls_are_recorded_and_never_admitted_across_a_kill() {
    let path = temp_db("w10-dropped");
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let held = Arc::new(AtomicBool::new(false));
    let run_docs = Arc::new(Mutex::new(Vec::new()));
    let wrap: WrapFn = {
        let gate = gate.clone();
        let held = held.clone();
        let run_docs = run_docs.clone();
        Arc::new(move |inner| {
            Arc::new(HoldFinal {
                inner,
                gate: gate.clone(),
                held: held.clone(),
                run_docs: run_docs.clone(),
            }) as Arc<dyn ToolBackend>
        })
    };
    let script = "const a = await tools.echo({ v: 1 });\n\
        const pending = tools.echo({ v: 2 });\n\
        console.log(\"after\");\n\
        return \"ok:\" + a;";
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: Some(wrap),
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(script).await;
    let drive = {
        let scheduler = world.scheduler.clone();
        tokio::spawn(async move { scheduler.wait_for_task(id).await })
    };
    let permit = tokio::time::timeout(Duration::from_secs(60), gate.acquire())
        .await
        .expect("必须到达终态提交边界")
        .expect("semaphore 不关");
    permit.forget();
    assert!(held.load(Ordering::SeqCst));
    drive.abort();
    let _ = drive.await;

    // 终态那批写（未提交）里已经算好了 dropped：未 await 的调用只进 dropped，不建 nested。
    {
        let docs = run_docs.lock().unwrap().clone();
        assert_eq!(docs.len(), 1, "终态写恰好一份：{docs:?}");
        let dropped = docs[0]["outcome"]["dropped"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            dropped.len(),
            1,
            "未 await 的调用进 dropped：{}",
            docs[0]["outcome"]
        );
        assert!(
            docs[0]["outcome"]["value"]
                .as_str()
                .unwrap_or_default()
                .starts_with("ok:echo-1"),
            "exit/return 的值不变：{}",
            docs[0]["outcome"]
        );
    }
    let (path, echo) = crash(world);
    assert_eq!(echo.seen(), vec![1], "dropped 调用从未被准入/执行");

    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let (path, echo) = crash(world);
    assert_eq!(echo.seen(), vec![1], "恢复也不执行 dropped 调用");
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1, "dropped 调用不变成 nested：{nested:?}");
    let entry = assert_completed_once(&path, id, false);
    let text = entry_text(&entry);
    assert_eq!(text.matches("after").count(), 1, "output 只交付一次：{text:?}");
    assert!(text.contains("ok:echo-1"));
}

#[tokio::test]
async fn c161_w10_engine_trap_is_a_script_outcome_and_settles_once() {
    let path = temp_db("w10-trap");
    let spawner = armed(real_spawner(), 1, |process| {
        Box::new(TrapOnAdvance { inner: process })
    });
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let _parked = world.to_stable(id).await;
    let nested = {
        let storage = read_only(&path);
        nested_tasks(&all_tasks(&storage, CONVERSATION))[0]["id"]
            .as_i64()
            .unwrap()
    };
    world.run_once(nested).await;

    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "engine trap 是工具错误结果、不是任务状态：{terminal:?}"
    );
    let (path, echo) = crash(world);
    assert_eq!(echo.completed(), 1, "trap 之前已提交的嵌套结果不重跑");
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 1);
    let entry = assert_completed_once(&path, id, true);
    assert!(
        entry_diagnostics(&entry)
            .iter()
            .any(|d| d["code"] == json!("engine_trap")),
        "trap 的 diagnostic code 原样落库：{entry:?}"
    );
}

#[tokio::test]
async fn c161_w10_deadline_after_downtime_settles_once_without_replaying_the_settled_child() {
    let path = temp_db("w10-deadline");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let _parked = world.to_stable(id).await;
    let (nested_id, run_doc_id) = {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        (
            nested[0]["id"].as_i64().unwrap(),
            task_doc(&storage, "pi.codemode.run", id, "run").unwrap().0["id"]
                .as_i64()
                .unwrap(),
        )
    };
    // 结果在 deadline 之前已提交；重开时 deadline 过了 —— 不再交付新的执行、只结算一次。
    world.run_once(nested_id).await;
    assert_eq!(world.echo.completed(), 1);

    let (path, echo) = crash(world);
    // 停机超过 30s 的 run deadline：持久化 deadline 不让超时无限延长（票 §7.5）。
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000 + 30_000 + 1,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["status"], json!("terminal"));
    let (path, echo) = crash(world);
    assert_eq!(echo.attempts(), 1, "deadline 到期不重跑已提交的嵌套结果");

    let storage = read_only(&path);
    let tasks = all_tasks(&storage, CONVERSATION);
    let nested = nested_tasks(&tasks);
    assert_eq!(nested.len(), 1);
    assert_eq!(
        nested[0]["state"]["outcome"]["status"], json!("completed"),
        "已提交的 owned nested 不因父 deadline 被改写：{nested:?}"
    );
    let entry = assert_completed_once(&path, id, true);
    assert!(
        entry_diagnostics(&entry)
            .iter()
            .any(|d| d["code"] == json!("budget_deadline")),
        "deadline 的 diagnostic code：{entry:?}"
    );
    let run = storage.document(run_doc_id).expect("读 run 文档记录");
    assert!(
        !run.expect("run 文档记录还在退役态")["retiredAt"].is_null(),
        "run 文档随终态退役"
    );
}

/// **#161 阶段 4 翻绿**：重开时「已准入但没跑过」的 owned nested 不许先被调度器放跑。
/// 严格读 §7.5（重启不能让超时无限延长）要求先是父的 deadline 判定、再决定是否放子任务 ——
/// 这条接缝是 `pi_durable::tasks::ReleaseGate`（`Scheduler` 在预留 run invocation 前问一次），
/// Code Mode 的实现读父任务持久化的 `pi.codemode.run.deadline`（`CodemodeReleaseGate`）。
#[tokio::test]
async fn c161_w10_deadline_expired_before_releasing_an_admitted_child() {
    let path = temp_db("w10-deadline-open-child");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let _parked = world.to_stable(id).await;

    let (path, echo) = crash(world);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000 + 30_000 + 1,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["status"], json!("terminal"));
    let (path, echo) = crash(world);
    assert_eq!(echo.attempts(), 0, "deadline 已过：不释放已准入但没跑过的 nested");
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(
        nested[0]["state"]["outcome"]["status"], json!("aborted"),
        "owned nested 按 abort 收敛：{nested:?}"
    );
    let entry = assert_completed_once(&path, id, true);
    assert!(entry_diagnostics(&entry)
        .iter()
        .any(|d| d["code"] == json!("budget_deadline")));
}

// ══════════════════════════════════════════════════════════════════════════
// 阶段 4 收口（本文件后补）：§10.2 剩余窗口（3/7/8 的第二形态）、§11 旧版
// djs snapshot fixture 的升级续跑、deliveries fallback 的第二形态。
//
// 每个窗口都按 §10.2 的六条断言收口（见 `assert_window_invariants`）：
// ① 脚本不丢 ② 已完成的工具不重复 ③ 未决调用身份不变 ④ 无双重 store/output
// ⑤ 无重复工具结果 ⑥ 无泄漏 nested/live 槽（终态只结算一次）。
// ══════════════════════════════════════════════════════════════════════════

// ── 阶段 4 的判据小件 ─────────────────────────────────────────────────────

/// `pi.codemode.store` 的在世记录与值（conversation scope）。
fn store_doc(storage: &Storage, conversation: i64) -> Option<(Value, Value)> {
    let record = storage
        .find_document(
            &json!({
                "kind": "pi.codemode.store",
                "scope": { "kind": "conversation", "conversationId": conversation },
            }),
            DocumentPoint::Current,
        )
        .expect("找 store 文档")?;
    let id = record["id"].as_i64()?;
    let doc = storage
        .materialize(id, DocumentPoint::Current)
        .expect("物化 store 文档")?;
    Some((record, doc.value))
}

/// 计数的 spawner：终态之后重开**不许再起宿主**（「不再启动 VM」是落事实，不是注释）。
struct CountingSpawner {
    inner: Arc<dyn HostSpawner>,
    spawns: Arc<AtomicU64>,
}

impl HostSpawner for CountingSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        let process = self.inner.spawn()?;
        self.spawns.fetch_add(1, Ordering::SeqCst);
        Ok(process)
    }
}

fn counting(inner: Arc<dyn HostSpawner>) -> (Arc<dyn HostSpawner>, Arc<AtomicU64>) {
    let spawns = Arc::new(AtomicU64::new(0));
    (
        Arc::new(CountingSpawner {
            inner,
            spawns: spawns.clone(),
        }),
        spawns,
    )
}

/// 把某一类请求帧原样记一份（判「恢复走的是 loadSnapshot 还是重放」的实证）。
struct RecordFrames {
    inner: Box<dyn HostProcess>,
    frame: &'static str,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl HostProcess for RecordFrames {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        if frame.get("type").and_then(Value::as_str) == Some(self.frame) {
            self.seen.lock().unwrap().push(frame.clone());
        }
        self.inner.request(frame, timeout)
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

/// 记录**每一次** spawn 上的某类帧（`armed` 之外的另一半：`arm` 只包一次进程，
/// 而「恢复路上的 loadSnapshot」可能出现在多个进程里 —— 窗口 0 的快照一次、
/// 之后每个提交窗口的快照又一次）。
fn recording_all(
    inner: Arc<dyn HostSpawner>,
    frame: &'static str,
) -> (Arc<dyn HostSpawner>, Arc<Mutex<Vec<Value>>>) {
    struct AllFrames {
        inner: Arc<dyn HostSpawner>,
        frame: &'static str,
        seen: Arc<Mutex<Vec<Value>>>,
    }

    impl HostSpawner for AllFrames {
        fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
            Ok(Box::new(RecordFrames {
                inner: self.inner.spawn()?,
                frame: self.frame,
                seen: self.seen.clone(),
            }))
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    (
        Arc::new(AllFrames {
            inner,
            frame,
            seen: seen.clone(),
        }),
        seen,
    )
}

/// 人工审批门：`echo` 停在 signal `app.approval/<key>` 上；值到达后放行。
///
/// 与「慢工具」（`SlowGate` 等时间）是**两种** parked：审批不占进程、不看钟，
/// 只看已提交的信号值（票 §10.2 窗口 7 的「人工审批等待期间」）。
struct ApprovalGate {
    token: SignalToken,
    key: &'static str,
}

#[async_trait]
impl ToolHook for ApprovalGate {
    fn name(&self) -> &str {
        "c161-chaos-approval"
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
        if call.name != "echo" {
            return Ok(Decision::Pass);
        }
        match api.read_signal(&self.token, self.key).await {
            Ok(Some(SignalState::Value(_))) => Ok(Decision::Pass),
            Ok(_) => Ok(Decision::Sleep(GateSleep {
                until: None,
                signals: vec![self
                    .token
                    .key(self.key)
                    .map_err(|error| HookError::Ordinary(error.to_string()))?],
            })),
            Err(error) => Err(HookError::Ordinary(format!(
                "approval gate could not read its signal: {error}"
            ))),
        }
    }
}

fn approval_gate(token: SignalToken) -> Arc<dyn ToolHookRegistry> {
    StaticHooks::wrap(vec![Arc::new(ApprovalGate { token, key: "echo" })])
}

/// `StaticToolHooks::new` 的别名（`vec![Arc<...>]` 的类型推断在这儿收敛一次）。
struct StaticHooks;

impl StaticHooks {
    fn wrap(hooks: Vec<Arc<dyn ToolHook>>) -> Arc<dyn ToolHookRegistry> {
        StaticToolHooks::new(hooks)
    }
}

/// §10.2 的六条断言（每个窗口终态后都跑一遍）。
///
/// `expect` 是脚本期望看到的结果片段（脚本不丢）；`nested_ids` 是窗口里已见过的
/// 嵌套任务 id（身份不变）；`output_once` 是每条必须**恰好出现一次**的缓冲 output。
struct WindowExpect {
    id: i64,
    entry_fragments: Vec<&'static str>,
    output_once: Vec<&'static str>,
    /// 必须还在、且已收敛到终态的嵌套任务 id（③ 身份不变）。
    nested_ids: Vec<i64>,
    /// 整条 run 的嵌套任务总数（③ 不重复准入；窗口里还没见到的不填在
    /// `nested_ids` 里，但数量要对得上）。
    nested_total: usize,
    /// 期望的嵌套执行顺序（`echo` 的 `v`，各一次 = 已完成的不重跑）。
    executed: Vec<i64>,
    /// 期望的 store 值（`None` = 不检查）。
    store: Option<Value>,
}

fn assert_window_invariants(path: &Path, echo: &Echo, expect: WindowExpect) {
    let entry = assert_completed_once(path, expect.id, false);
    // ① 脚本不丢
    let text = entry_text(&entry);
    for fragment in &expect.entry_fragments {
        assert!(
            text.contains(fragment),
            "① 脚本不丢：结果里应有 {fragment:?}：{text:?}"
        );
    }
    // ② 已完成的工具不重复
    assert_eq!(echo.completed(), expect.executed.len() as u64, "② 工具完成次数");
    assert_eq!(echo.seen(), expect.executed, "② 工具执行顺序（各一次）");
    // ④ 无双重 store/output
    for line in &expect.output_once {
        assert_eq!(
            text.matches(line).count(),
            1,
            "④ 缓冲 output 只能出现一次 {line:?}：{text:?}"
        );
    }
    if let Some(values) = &expect.store {
        let storage = read_only(path);
        let (_, store) = store_doc(&storage, CONVERSATION).expect("store 文档在世");
        assert_eq!(&store["values"], values, "④ store 只应用一次：{store}");
    }
    let storage = read_only(path);
    // ③ 未决调用身份不变 + ⑥ 不泄漏槽 / 只结算一次
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    for id in &expect.nested_ids {
        let task = nested
            .iter()
            .find(|task| task["id"] == json!(id))
            .unwrap_or_else(|| panic!("③ 未决调用身份变了：嵌套任务 {id} 不在：{nested:?}"));
        assert_eq!(
            task["state"]["status"], json!("terminal"),
            "③ 窗口里的嵌套任务要收敛到终态：{task}"
        );
    }
    assert_eq!(nested.len(), expect.nested_total, "③ 不重复准入：{nested:?}");
    // ⑤ 无重复工具结果
    assert_eq!(
        result_entries_of(&storage, CONVERSATION, expect.id).len(),
        1,
        "⑤ 只结算一次"
    );
    assert_nothing_leaked(&storage, CONVERSATION, expect.id);
}

// ── 窗口 3（第二形态）：nested execute 中途，杀在**第二波** ──────────────────

#[tokio::test]
async fn c161_w3b_kill_while_the_second_wave_child_is_executing() {
    let path = temp_db("w3b");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(TWO_WAVES).await;
    let _parked = world.to_stable(id).await;

    // 第一波：结算并提交窗口 1（park 在第二波上）。
    let first_nested = {
        let storage = read_only(&path);
        nested_tasks(&all_tasks(&storage, CONVERSATION))[0]["id"]
            .as_i64()
            .unwrap()
    };
    world.run_once(first_nested).await;
    let parked = world.run_once(id).await;
    assert_eq!(
        pi_durable::tasks::status(
            &serde_json::from_value(parked.clone()).expect("TaskRecord")
        )
        .unwrap(),
        TaskStatus::Waiting
    );
    let (second_nested, second_key, run_doc_id, journal_doc_id) = {
        let storage = read_only(&path);
        let tasks = all_tasks(&storage, CONVERSATION);
        let nested = nested_tasks(&tasks);
        assert_eq!(nested.len(), 2, "两波各一个子任务：{nested:?}");
        let second = nested
            .iter()
            .find(|task| task["id"] != json!(first_nested))
            .expect("第二波 nested");
        let run = run_doc(&storage, id);
        assert_eq!(run["openCalls"][0]["task"], second["id"]);
        let key = run["openCalls"][0]["key"].as_str().unwrap().to_string();
        assert_eq!(
            second["input"]["callId"],
            json!(format!("{CODEMODE_CALL_ID}/{key}")),
            "③ 第三波之前身份已经是 <codemodeCallId>/c<n>"
        );
        let ids = |kind: &str| {
            task_doc(&storage, kind, id, "run")
                .map(|(record, _)| record["id"].as_i64().unwrap())
        };
        (
            second["id"].as_i64().unwrap(),
            key,
            ids("pi.codemode.run").unwrap(),
            task_doc(&storage, "pi.codemode.journal", id, "journal")
                .unwrap()
                .0["id"]
                .as_i64()
                .unwrap(),
        )
    };
    assert_eq!(world.echo.seen(), vec![1], "第二波还没跑");

    // 让**第二次**进 execute（第二波）变慢：杀点在 execute 中途。
    world.echo.set_slow_at(Some(1));
    let elapsed = tokio::time::timeout(SLOW_EXECUTE_TIMEOUT, world.scheduler.wait_for_task(id)).await;
    assert!(elapsed.is_err(), "慢工具必须把判据卡在 execute 中途");
    assert_eq!(world.echo.attempts(), 2, "第二波真的进了 execute");
    assert_eq!(world.echo.completed(), 1, "被掐断的那次没有完成");
    {
        let storage = read_only(&path);
        let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
        let second = nested
            .iter()
            .find(|task| task["id"] == json!(second_nested))
            .expect("第二波 nested 还在");
        assert_eq!(second["state"]["status"], json!("running"), "杀点在 execute 中途");
        let run = run_doc(&storage, id);
        assert_eq!(run["openCalls"][0]["task"], json!(second_nested));
        assert_eq!(run["openCalls"][0]["key"], json!(second_key));
        assert_eq!(journal_windows(&storage, id).len(), 2, "窗口 0/1 已提交");
    }

    let (path, echo) = crash(world);
    echo.set_slow_at(None);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let (path, echo) = crash(world);
    assert_eq!(echo.attempts(), 3, "replay=safe 的第二次执行重跑一次");
    assert_window_invariants(
        &path,
        &echo,
        WindowExpect {
            id,
            entry_fragments: vec!["echo-1", "echo-2"],
            output_once: vec!["tick"],
            nested_ids: vec![first_nested, second_nested],
            nested_total: 2,
            executed: vec![1, 2],
            store: None,
        },
    );
    assert_retired(&path, run_doc_id, journal_doc_id);
}

// ── 窗口 7（第二形态）：parked 在**人工审批**上 ─────────────────────────────

#[tokio::test]
async fn c161_w7b_kill_while_parked_on_a_human_approval_signal() {
    let token = define_signal("app.approval", 1, json!({})).expect("审批 signal 定义合法");
    let path = temp_db("w7b");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: approval_gate(token.clone()),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(ONE_CALL).await;
    let parked = world.to_stable(id).await;
    assert_eq!(
        pi_durable::tasks::status(
            &serde_json::from_value(parked.clone()).expect("TaskRecord")
        )
        .unwrap(),
        TaskStatus::Waiting
    );

    // 嵌套任务真的走到审批门：sleeping 在 signal 上（不是时间上）。
    let nested_id = {
        let storage = read_only(&path);
        nested_tasks(&all_tasks(&storage, CONVERSATION))[0]["id"]
            .as_i64()
            .unwrap()
    };
    world.run_once(nested_id).await;
    {
        let storage = read_only(&path);
        let tasks = all_tasks(&storage, CONVERSATION);
        let nested = nested_tasks(&tasks);
        assert_eq!(nested.len(), 1);
        assert_eq!(
            nested[0]["state"]["status"], json!("sleeping"),
            "审批等待 = sleeping 在 signal 上：{nested:?}"
        );
        let signals = nested[0]["state"]["signals"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            signals,
            vec![json!({ "signal": "app.approval", "key": "echo" })],
            "睡在审批 signal 上（不是时间门）：{nested:?}"
        );
        let live = live_value(&storage, CONVERSATION);
        let slots = slots_of(&live, id);
        assert_eq!(slots.len(), 1, "审批等待期间槽在场：{live}");
        assert_eq!(slots[0]["status"], json!("sleeping"));
        assert_eq!(world.echo.attempts(), 0, "审批没下来，工具一次都没执行");
    }

    let (path, echo) = crash(world);
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 2_000,
            spawner: real_spawner(),
            hooks: approval_gate(token.clone()),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    // 人点「同意」：值走 durable signal，调度器才放行（不是测试直接改内存）。
    let delivered = world
        .scheduler
        .host()
        .signal(nested_id, &token, "echo", json!({ "approved": true, "by": "c161" }))
        .await
        .expect("投递审批结果");
    assert_eq!(delivered, SignalResult::Delivered, "审批 signal 投递成功");

    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "审批放行后脚本跑完：{terminal:?}"
    );
    let (path, echo) = crash(world);
    assert_eq!(echo.attempts(), 1, "审批只放行一次、工具执行一次");
    assert_window_invariants(
        &path,
        &echo,
        WindowExpect {
            id,
            entry_fragments: vec!["got echo-1"],
            output_once: vec!["tick"],
            nested_ids: vec![nested_id],
            nested_total: 1,
            executed: vec![1],
            store: None,
        },
    );
    // 审批的值是已提交事实，消费过一次就不再复活（重开也不重新睡）。
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert!(
        nested[0]["state"]["signals"].as_array().map(Vec::is_empty).unwrap_or(true),
        "唤醒用掉的 signal 不再挂在任务上：{}",
        nested[0]
    );
}

// ── 窗口 8（第二形态）：outcome 已提交、终态边界**之后** ────────────────────

#[tokio::test]
async fn c161_w8b_kill_after_the_outcome_committed_restarts_nothing_and_applies_store_once() {
    let path = temp_db("w8b");
    let (spawner, spawns) = counting(real_spawner());
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(
        "store(\"n\", (load(\"n\") || 0) + 1);\n\
         text(\"once\");\n\
         const c = await tools.echo({ v: 1 });\n\
         return \"got \" + c;",
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    let spawned_before = spawns.load(Ordering::SeqCst);
    assert!(spawned_before >= 2, "第一趟至少起过一次宿主（begin + 交付）");

    // 终态边界**之后**杀：outcome / 结果 entry / store 写入都已经提交。
    let (path, echo) = crash(world);
    {
        let storage = read_only(&path);
        let (_, store) = store_doc(&storage, CONVERSATION).expect("store 文档在世");
        assert_eq!(store["values"], json!({ "n": 1 }), "store 成功终态应用一次：{store}");
    }

    let (spawner, spawns) = counting(real_spawner());
    let world = open_world(
        path.clone(),
        echo.clone(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let again = world.record(id).await;
    assert_eq!(again["state"]["status"], json!("terminal"), "重开后仍是终态");
    // 再推一次：终态任务没有 invocation 可跑，也不许再起宿主。
    let _ = world.scheduler.run_task_now(id, InvocationMode::Run).await;
    let (path, echo) = crash(world);
    assert_eq!(spawns.load(Ordering::SeqCst), 0, "终态之后不再启动 VM");
    assert_eq!(echo.completed(), 1, "不再执行任何工具");
    assert_window_invariants(
        &path,
        &echo,
        WindowExpect {
            id,
            entry_fragments: vec!["got echo-1"],
            output_once: vec!["once"],
            nested_ids: {
                let storage = read_only(&path);
                nested_tasks(&all_tasks(&storage, CONVERSATION))
                    .iter()
                    .filter_map(|task| task["id"].as_i64())
                    .collect()
            },
            nested_total: 1,
            executed: vec![1],
            store: Some(json!({ "n": 1 })),
        },
    );
    let storage = read_only(&path);
    let (_, store) = store_doc(&storage, CONVERSATION).expect("store 文档在世");
    let id_store = {
        let record = storage
            .find_document(
                &json!({
                    "kind": "pi.codemode.store",
                    "scope": { "kind": "conversation", "conversationId": CONVERSATION },
                }),
                DocumentPoint::Current,
            )
            .expect("找 store 文档")
            .expect("store 文档在世");
        record["id"].as_i64().unwrap()
    };
    let doc = storage
        .materialize(id_store, DocumentPoint::Current)
        .expect("物化 store 文档")
        .expect("store 可物化");
    assert_eq!(doc.version, 2, "store 只被终态那次写过一遍（create=1，apply=2）：{store}");
}

// ── §11 升级验收：旧版 djs 的真实 snapshot fixture ─────────────────────────

/// 与 `prototype/codemode/host/fixtures/snapshot-djs-0.3.0-window0.json` 里的 `code` 同一份。
const FIXTURE_SCRIPT: &str = "text(\"wave-1\");\n\
    const a = await tools.echo({ v: 1 });\n\
    console.log(\"got\", a);\n\
    const b = await tools.echo({ v: 2 });\n\
    return { a, b };";

fn old_snapshot_fixture() -> Value {
    let path = repo_root().join(
        "prototype/codemode/host/fixtures/snapshot-djs-0.3.0-window0.json",
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "上一版 djs 的 snapshot fixture 缺了（{}）：{error}（票 §11 要求签入）",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("fixture 是 JSON")
}

/// 把 run 文档里的 snapshot 换成旧版 fixture 那份（升级场景的落库模拟：老版本
/// 写下的快照留在 run 文档里，新版本要能续跑它）。sha/bytes 一起换 —— 完整性闸
/// 按 fixture 自洽（不是绕过校验）。
async fn install_old_snapshot(path: &Path, task: i64, fixture: &Value) {
    let (doc_id, version, mut value) = {
        let storage = read_only(path);
        let record = storage
            .find_document(
                &json!({
                    "kind": "pi.codemode.run",
                    "scope": { "kind": "task", "taskId": task },
                    "key": "run",
                }),
                DocumentPoint::Current,
            )
            .expect("找 run 文档")
            .expect("run 文档在世");
        let id = record["id"].as_i64().expect("run 文档 id");
        let doc = storage
            .materialize(id, DocumentPoint::Current)
            .expect("物化 run 文档")
            .expect("run 可物化");
        (id, doc.version, doc.value)
    };
    let snapshot = &fixture["snapshot"];
    value["snapshot"] = json!({
        "payloadB64": snapshot["payloadB64"],
        "bytes": snapshot["bytes"],
        "sha256": snapshot["sha256"],
        "fuelUsed": fixture["fuelUsed"],
    });
    let session = Session::open(path).expect("打开库打补丁");
    session
        .commit(
            vec![StorageWrite::DocumentChange {
                id: doc_id,
                content: DocumentContent::Base {
                    version: version + 1,
                    value,
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect("写回 run 文档");
}

#[tokio::test]
async fn c161_w9b_old_djs_snapshot_fixture_resumes_from_the_committed_idle_point() {
    let fixture = old_snapshot_fixture();
    assert_eq!(
        fixture["code"].as_str(),
        Some(FIXTURE_SCRIPT),
        "fixture 的脚本与判据里的脚本必须是同一份（否则快照对不上，测的就不是升级）"
    );
    assert_eq!(fixture["djs"], json!("0.3.0"), "fixture 必须来自上一版官方包");

    let path = temp_db("w9b");
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner: real_spawner(),
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(FIXTURE_SCRIPT).await;
    let parked = world.to_stable(id).await;
    assert_eq!(
        pi_durable::tasks::status(
            &serde_json::from_value(parked.clone()).expect("TaskRecord")
        )
        .unwrap(),
        TaskStatus::Waiting
    );

    let (first_nested, first_key, run_doc_id, journal_doc_id) = {
        let storage = read_only(&path);
        let tasks = all_tasks(&storage, CONVERSATION);
        let nested = nested_tasks(&tasks);
        assert_eq!(nested.len(), 1);
        let run = run_doc(&storage, id);
        // fixture 的 open call 与窗口 0 的那条必须是同一个 durable 调用（id / 实参），
        // 否则恢复会被 divergence 判定拦下 —— 那才是对的，所以这里也一起钉住。
        assert_eq!(
            run["openCalls"][0]["vm"], fixture["openCalls"][0]["id"],
            "本轮窗口 0 的 VM call id 与旧 fixture 相同：{run}"
        );
        assert_eq!(run["openCalls"][0]["args"], fixture["openCalls"][0]["args"]);
        let key = run["openCalls"][0]["key"].as_str().unwrap().to_string();
        (
            nested[0]["id"].as_i64().unwrap(),
            key,
            task_doc(&storage, "pi.codemode.run", id, "run").unwrap().0["id"]
                .as_i64()
                .unwrap(),
            task_doc(&storage, "pi.codemode.journal", id, "journal")
                .unwrap()
                .0["id"]
                .as_i64()
                .unwrap(),
        )
    };

    let (path, echo) = crash(world);
    install_old_snapshot(&path, id, &fixture).await;
    {
        // 补丁落库了才算「升级场景」：读回 run 文档，snapshot 就是 fixture 那份。
        let storage = read_only(&path);
        let run = run_doc(&storage, id);
        assert_eq!(
            run["snapshot"]["payloadB64"], fixture["snapshot"]["payloadB64"],
            "旧快照必须真的写进了 run 文档（否则测的还是本轮自己的快照）"
        );
        assert_eq!(run["snapshot"]["fuelUsed"], fixture["fuelUsed"]);
    }

    let (spawner, loads) = recording_all(real_spawner(), "loadSnapshot");
    let (spawner, begins) = recording_all(spawner, "begin");
    let world = open_world(
        path.clone(),
        echo,
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: false,
        },
    )
    .await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "旧快照被接受并续跑完：{terminal:?}"
    );
    let (path, echo) = crash(world);

    let loads = loads.lock().unwrap().clone();
    assert!(
        loads.len() >= 2,
        "恢复走 loadSnapshot（§7.1 优先路径）：第一份是旧版快照，最后一波是新提交的窗口快照 —— {loads:?}"
    );
    assert_eq!(
        loads[0]["payloadB64"], fixture["snapshot"]["payloadB64"],
        "第一次恢复加载的就是旧版 fixture 的那份 payload"
    );
    assert_eq!(loads[0]["sha256"], fixture["snapshot"]["sha256"]);
    assert_ne!(
        loads[loads.len() - 1]["payloadB64"], fixture["snapshot"]["payloadB64"],
        "续跑后的窗口快照是新版本产出的（旧 fixture 只被加载一次）"
    );
    let begins = begins.lock().unwrap().clone();
    assert!(
        begins
            .iter()
            .all(|frame| frame["deliveries"].as_array().map(Vec::is_empty).unwrap_or(true)),
        "接受路径不该再走 deliveries 重放：{begins:?}"
    );

    assert_eq!(echo.attempts(), 2, "两波工具各执行一次");
    assert_window_invariants(
        &path,
        &echo,
        WindowExpect {
            id,
            entry_fragments: vec!["got echo-1", "echo-2"],
            output_once: vec!["wave-1", "got echo-1"],
            nested_ids: vec![first_nested],
            nested_total: 2,
            executed: vec![1, 2],
            store: Some(json!({})),
        },
    );
    let storage = read_only(&path);
    let nested = nested_tasks(&all_tasks(&storage, CONVERSATION));
    assert_eq!(nested.len(), 2, "续跑只准入第二波：{nested:?}");
    // 终态后 run 文档已退役（`task_doc` 只找在世的），open call 表不再对外可见；
    // 窗口 0 那条的交付结果由 NestedCallDoc 与结果 entry 共同兜住（下面几行）。
    let second = nested
        .iter()
        .find(|task| task["id"] != json!(first_nested))
        .expect("第二波 nested");
    let second_call_id = second["input"]["callId"].as_str().expect("嵌套身份是字符串");
    let suffix = second_call_id
        .strip_prefix(&format!("{CODEMODE_CALL_ID}/c"))
        .unwrap_or_else(|| {
            panic!("③ 第二波身份必须是 <codemodeCallId>/c<n>，得到 {second_call_id:?}")
        });
    assert!(
        suffix.parse::<i64>().is_ok(),
        "③ 身份后缀是 VM call id（数字），得到 {second_call_id:?}"
    );
    assert_eq!(
        second["input"]["arguments"], json!({ "v": 2 }),
        "③ 第二波的实参来自脚本（续跑看到同一调用面）"
    );
    assert_eq!(
        nested
            .iter()
            .find(|task| task["id"] == json!(first_nested))
            .expect("第一波 nested 身份不变")["input"]["callId"],
        json!(format!("{CODEMODE_CALL_ID}/{first_key}"))
    );
    assert_retired(&path, run_doc_id, journal_doc_id);
}

// ── §7.2 fallback 的第二形态：从**后面的窗口**拒载重放 ─────────────────────

#[tokio::test]
async fn c161_w9c_deliveries_fallback_from_a_later_window_is_idempotent() {
    // 两波 + 一次 store 写入：拒载发生在第二波交付之后的恢复上，persisted
    // deliveries 有两条（第一波、第二波各一次），缓冲里还有 store 写入。
    let script = "store(\"k\", \"v\");\n\
        text(\"wave-1\");\n\
        const a = await tools.echo({ v: 1 });\n\
        console.log(\"got\", a);\n\
        const b = await tools.echo({ v: 2 });\n\
        return [a, b];";
    let path = temp_db("w9c");
    // spawn 0 = 窗口 0 的 begin；spawn 1 = 第一波交付后的 loadSnapshot；
    // spawn 2 = 第二波交付后的 loadSnapshot —— 只拒这一个（后面那个窗口）。
    let (spawner, begins) = recording_all(
        armed(real_spawner(), 2, |process| {
            Box::new(RejectSnapshot { inner: process })
        }),
        "begin",
    );
    let world = open_world(
        path.clone(),
        Echo::default(),
        WorldConfig {
            clock_ms: 1_000,
            spawner,
            hooks: hooks_none(),
            slow_first_echo: false,
            wrap: None,
            create_conversation: true,
        },
    )
    .await;
    let id = world.start(script).await;
    let terminal = world.to_terminal(id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "第二个窗口的快照被拒 → 走 deliveries 重放，仍要跑完：{terminal:?}"
    );
    let (path, echo) = crash(world);

    // 重放帧：一次性把两条 deliveries + 缓冲 output/storeWrites 回灌。
    let begins = begins.lock().unwrap().clone();
    assert_eq!(begins.len(), 2, "一个 begin（fresh）+ 一个 begin（重放）：{begins:?}");
    let replay = &begins[1];
    assert_eq!(
        replay["deliveries"].as_array().map(Vec::len),
        Some(1),
        "重放回灌的是已提交窗口里的 deliveries（窗口 1 的一条）：{replay}"
    );
    assert!(
        replay["deliveries"][0]["id"].is_i64(),
        "重放带着原 VM call id（不是重新编号）：{replay}"
    );
    assert_eq!(
        replay["deliveries"][0]["args"],
        json!([{ "v": 1 }]),
        "交付的是第一波那次调用的原实参：{replay}"
    );
    assert_eq!(
        replay["deliveries"][0]["value"], json!("echo-1"),
        "交付的是已提交的嵌套结果（NestedCallDoc 是权威）：{replay}"
    );
    assert_eq!(
        replay["output"],
        json!([
            { "type": "text", "text": "wave-1" },
            { "type": "text", "text": "got echo-1", "console": true }
        ]),
        "重放回灌缓冲 output（不回灌 = 窗口提交把模型输出覆盖成空）：{replay}"
    );
    assert_eq!(
        replay["storeWrites"],
        json!({ "set": { "k": "v" }, "delete": [] }),
        "重放回灌尚未提交的 store 写入：{replay}"
    );

    assert_eq!(echo.attempts(), 2, "重放期间零新工具执行（只补第二波那一次）");
    assert_eq!(echo.seen(), vec![1, 2], "已交付的不重跑、未执行的不丢");
    assert_window_invariants(
        &path,
        &echo,
        WindowExpect {
            id,
            entry_fragments: vec!["echo-1", "echo-2"],
            output_once: vec!["wave-1", "got echo-1"],
            nested_ids: {
                let storage = read_only(&path);
                nested_tasks(&all_tasks(&storage, CONVERSATION))
                    .iter()
                    .filter_map(|task| task["id"].as_i64())
                    .collect()
            },
            nested_total: 2,
            executed: vec![1, 2],
            store: Some(json!({ "k": "v" })),
        },
    );
    // store 只应用一次：create=1 + 终态 apply=2（重放不叠加第二遍）。
    let storage = read_only(&path);
    let record = storage
        .find_document(
            &json!({
                "kind": "pi.codemode.store",
                "scope": { "kind": "conversation", "conversationId": CONVERSATION },
            }),
            DocumentPoint::Current,
        )
        .expect("找 store 文档")
        .expect("store 文档在世");
    let store_id = record["id"].as_i64().unwrap();
    let doc = storage
        .materialize(store_id, DocumentPoint::Current)
        .expect("物化 store")
        .expect("store 可物化");
    assert_eq!(doc.version, 2, "store 只被成功终态写过一遍：{}", doc.value);
}
