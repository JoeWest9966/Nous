//! 票 #161 阶段 2a 的判据：**Code Mode 核心纵切** —— 生产 `pi.tool` 主链接上
//! 「模型触发 codemode → 脚本 `tools.read(...)` 调工具 → 得到结果 → 脚本 return →
//! 最终结果只回脚本输出」的完整竖直路径。
//!
//! 载体：真 `HarnessTurnDriver` / 真调度器 + 真 SQLite + **真 Node 宿主进程**
//! （`prototype/codemode/host/host.mjs`，帧协议 v1）。断言全部从**落库事实**来
//! （TaskRecord / entry / 文档 / `pi.live`），不 grep 方法名。
//!
//! 红的起点（改前）：生产里没有 codemode 工具、库里没有 `pi.codemode.run` 文档 ——
//! 脚本根本无法运行。
//!
//! 对应票面判据：
//! 1. 端到端：每个 nested 工具调用都是独立 `pi.tool` 任务 + `NestedCallDoc` +
//!    `pi.live.nestedTools` 槽，**没有**普通顶层 entry 追加；最终结果只回脚本输出；
//! 2. 原子准入（窗口 2）：snapshot+calls 已提交、nested 未执行 → 丢句柄重开 →
//!    从已提交点续，不重发已完成副作用、不残留半建 nested；
//! 3. 宿主崩溃：Node 进程被杀 → 从最后提交点恢复，脚本不丢、已完成工具不重跑；
//! 4. 交付乱序：Promise.all 两个工具 → settle 后 advance 结果确定、id 稳定；
//! 5. abort：codemode + owned nested 全部收敛，不继续释放新调用；
//! 6. 递归防线：脚本不能递归启动 codemode（工具面不含它，也没有第二个 run 文档）；
//! 7. 快照拒载：`snapshot_rejected` → begin+deliveries 重放分支。

use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::Context;
use pi_durable::actor::Actor;
use pi_durable::harness::clock::ManualClock;
use pi_durable::harness::registry::{Callers, ToolDecl};
use pi_durable::session::commands::{
    agent_state, resolve_live_document, submit_message, SubmitRequest,
};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::hooks::{Decision, HookClass, StaticToolHooks, ToolHook};
use pi_durable::tasks::tool::{self, drive_to_stable, start, ToolBackend, ToolCallSpec};
use pi_durable::tasks::{Scheduler, TaskStatus};
use pi_durable::{DocumentPoint, Storage, StorageWrite, TaskQuery};
use nous_sessions::codemode::{
    CodeModeBackend, CodemodeStubTool, HostFailure, HostProcess, HostSpawner, NodeHostSpawner,
    CODEMODE_TOOL,
};
use nous_sessions::turn::{HarnessTurnDriver, TurnDriver, TurnRequest, TurnRuntime};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-c161-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 仓库根（`crates/Nous/Sessions` 往上三级）。
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// Code Mode 宿主脚本（阶段 1 产物；生产由 `NOUS_CODEMODE_HOST` 指到同一份）。
fn host_script() -> PathBuf {
    repo_root().join("prototype/codemode/host/host.mjs")
}

/// 宿主的 npm 依赖（`@earendil-works/djs` 精确锁 0.3.1）必须在场 —— 缺了就装；
/// 装不上就 panic（SKIP 不是 PASS：真 Node 宿主是本票判据的载体，不是可选项）。
///
/// 两个判据二进制（主链 / chaos）并行跑时会同时进这里，而 `scripts` 的 rsync 不带
/// `node_modules`：所以装的时候用**目录锁**串行化，并且用入口文件 `dist/index.js`
/// 当「装完了」的标记（半装目录存在但入口不在）。`c161_codemode_chaos.rs` 有同一份。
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
        "npm install failed (node >= 20 与网络都是判据的前置)：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(djs.is_file(), "npm install 成功但 {} 不在", djs.display());
}

struct NpmLock(std::path::PathBuf);

impl Drop for NpmLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn spawner() -> Arc<dyn HostSpawner> {
    ensure_host_deps();
    Arc::new(NodeHostSpawner::new(
        "node".into(),
        host_script(),
    ))
}

// ── 工具 ───────────────────────────────────────────────────────────────────

/// 计数回声工具：结果 = 参数的 JSON；执行次数进共享计数器（「已完成工具不重跑」
/// 的判据读它）。名字可换（`read` / `echo` / `slow`）。
struct CountingEcho {
    schema: pi_ai::Tool,
    calls: Arc<AtomicU64>,
}

impl CountingEcho {
    fn tool(name: &'static str, calls: Arc<AtomicU64>) -> Arc<dyn pi_ai::tool::AgentTool> {
        Arc::new(Self {
            schema: pi_ai::Tool {
                name: name.to_string(),
                description: format!("{name} (c161 counting echo)"),
                parameters: pi_ai::types::Schema::new(json!({ "type": "object" })),
                constrained_sampling: None,
            },
            calls,
        })
    }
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
        self.calls.fetch_add(1, Ordering::SeqCst);
        let v = params.get("v").and_then(Value::as_i64).unwrap_or(0);
        Ok(pi_ai::tool::AgentToolResult::text(format!("echo-{v}")))
    }
}

/// `ToolSet`：真 read 工具（或计数回声）+ codemode 占位（callers=model、replay=safe）。
fn tool_set(extra: &[(&'static str, Arc<dyn pi_ai::tool::AgentTool>)]) -> Arc<nous_sessions::turn::ToolSet> {
    let mut set = nous_sessions::turn::ToolSet::new();
    for (name, tool) in extra {
        set.insert(name.to_string(), tool.clone());
    }
    set.insert_declared(
        CODEMODE_TOOL,
        CodemodeStubTool::arc(),
        ToolDecl::new(CODEMODE_TOOL)
            .with_callers(Callers::model_only())
            .with_replay(Replay::Safe),
    );
    Arc::new(set)
}

async fn open_conversation(session: &Session, id: i64) {
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": id }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
}

fn scan_pi_tool(storage: &Storage, conversation: i64) -> Vec<Value> {
    storage
        .scan_tasks(
            &TaskQuery {
                conversation_id: Some(conversation),
                kind: Some("pi.tool".to_string()),
                ..Default::default()
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items
}

fn find_task_doc(storage: &Storage, kind: &str, task: i64, key: &str) -> Value {
    storage
        .find_document(
            &json!({
                "kind": kind,
                "scope": { "kind": "task", "taskId": task },
                "key": key,
            }),
            DocumentPoint::Current,
        )
        .unwrap()
        .unwrap_or_else(|| panic!("任务域文档 {kind}/{key}（task {task}）不在库里"))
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
        .unwrap()
        .expect("pi.live 在库里");
    storage
        .materialize(record["id"].as_i64().unwrap(), DocumentPoint::Current)
        .unwrap()
        .expect("pi.live 可物化")
        .value
}

/// run 文档的当前 value（任务还在世时用；终态后任务域文档退役，走 final_doc_value）。
fn run_doc_value(storage: &Storage, task: i64) -> Value {
    let record = find_task_doc(storage, "pi.codemode.run", task, "run");
    storage
        .materialize(record["id"].as_i64().unwrap(), DocumentPoint::Current)
        .unwrap()
        .expect("run 文档可物化")
        .value
}

/// run 文档的 id（任务在世时；终态后任务域文档退役，Current 查不到）。
fn doc_id_alive(storage: &Storage, task: i64) -> Option<i64> {
    storage
        .find_document(
            &json!({
                "kind": "pi.codemode.run",
                "scope": { "kind": "task", "taskId": task },
                "key": "run",
            }),
            DocumentPoint::Current,
        )
        .unwrap()
        .and_then(|record| record["id"].as_i64())
}

/// journal 文档的 id（任务在世时）。
fn journal_id_alive(storage: &Storage, task: i64) -> Option<i64> {
    storage
        .find_document(
            &json!({
                "kind": "pi.codemode.journal",
                "scope": { "kind": "task", "taskId": task },
                "key": "journal",
            }),
            DocumentPoint::Current,
        )
        .unwrap()
        .and_then(|record| record["id"].as_i64())
}

/// `pi.codemode.store` 的在世记录与值（conversation scope；阶段 3 的 store/load 面）。
fn store_doc(storage: &Storage, conversation: i64) -> Option<(Value, Value)> {
    let record = storage
        .find_document(
            &json!({
                "kind": "pi.codemode.store",
                "scope": { "kind": "conversation", "conversationId": conversation },
            }),
            DocumentPoint::Current,
        )
        .unwrap()?;
    let id = record["id"].as_i64()?;
    let doc = storage.materialize(id, DocumentPoint::Current).unwrap()?;
    Some((record, doc.value))
}

// ── 判据 1：端到端（真引擎 + 真 Node 宿主 + 真 read 工具） ─────────────────────

/// 模型那次 codemode 调用的 tool call id。
fn codemode_call_id(entries: &[Value]) -> String {
    for entry in entries {
        if entry["kind"] != json!("pi.assistant") {
            continue;
        }
        if let Some(messages) = entry["model"].as_array() {
            for message in messages {
                if let Some(blocks) = message["content"].as_array() {
                    for block in blocks {
                        if block["type"] == json!("toolCall")
                            && block["name"] == json!("codemode")
                        {
                            return block["id"].as_str().unwrap_or_default().to_string();
                        }
                    }
                }
            }
        }
    }
    panic!("assistant entry 里没有 codemode tool call");
}

#[tokio::test]
async fn c161_end_to_end_model_codemode_runs_script_through_nested_pi_tool() {
    let (session, path, submission) = open_submitted_session("e2e").await;
    let fixture = PathBuf::from(format!("{}.txt", temp_db("fixture").display()));
    std::fs::write(&fixture, "hello from c161\n").unwrap();
    let script = format!(
        "const c = await tools.read({{ path: {:?} }});\nreturn \"script got: \" + c;",
        fixture.display().to_string()
    );

    let provider = FauxProvider::new(
        FauxScript::new()
            .with_tool_call("codemode", json!({ "code": script }))
            .with_text("done with codemode"),
    );
    let env = Arc::new(nous_tools::OsExecutionEnv::with_cwd(std::env::temp_dir()));
    let tool_ctx = nous_tools::ExecutionToolContext::new(
        env.clone(),
        Some(env.clone() as Arc<dyn nous_tools::file_mutation_queue::MutatingEnv>),
    );
    let mut tools = std::collections::BTreeMap::new();
    tools.insert(
        "read".to_string(),
        nous_tools::create_read_tool(&tool_ctx, None),
    );
    let mut set = nous_sessions::turn::ToolSet::from(tools);
    set.insert_declared(
        CODEMODE_TOOL,
        CodemodeStubTool::arc(),
        ToolDecl::new(CODEMODE_TOOL)
            .with_callers(Callers::model_only())
            .with_replay(Replay::Safe),
    );
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(set),
        clock: Arc::new(ManualClock::new(1_000)),
        generation_hooks: None,
    };
    let outcome = HarnessTurnDriver::new(session.clone(), runtime)
        .with_codemode(spawner())
        .run(TurnRequest {
            conversation: 1,
            submission,
            entry_id: 210,
            live: 200,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("codemode 工具轮跑完");

    assert_eq!(outcome.tool_calls.len(), 1);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let tasks = scan_pi_tool(&storage, 1);
    let codemode = tasks
        .iter()
        .find(|t| t["input"]["tool"] == json!("codemode"))
        .expect("codemode 自己的 pi.tool 任务在库里");
    assert_eq!(
        codemode["state"]["status"], json!("terminal"),
        "codemode 任务必须终态：{codemode:?}"
    );
    let codemode_id = codemode["id"].as_i64().unwrap();

    // 嵌套 read：独立 pi.tool 任务 + 嵌套身份 <codemodeCallId>/c<n>。
    let nested = tasks
        .iter()
        .find(|t| t["input"]["kind"] == json!("nested"))
        .expect("脚本的 tools.read 必须是独立嵌套 pi.tool 任务（绕过 = 红）");
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    let call_id = codemode_call_id(&entries);
    let nested_call_id = nested["input"]["callId"].as_str().unwrap();
    assert!(
        nested_call_id.starts_with(&format!("{call_id}/c")),
        "嵌套身份必须是 <codemodeCallId>/c<n>，实测 {nested_call_id}（callId {call_id}）"
    );

    // 任务域文档随任务终态退役（spec §5）：run / journal 在 Current 上都查不到了
    //（在世内容的判据在 reopen 那条 —— parked 时读全量映射与快照）。
    assert!(
        doc_id_alive(&storage, codemode_id).is_none(),
        "run 文档必须随任务终态退役（spec §5）"
    );
    assert!(
        journal_id_alive(&storage, codemode_id).is_none(),
        "journal 文档必须随任务终态退役（spec §5）"
    );

    // pi.live.nestedTools：codemode 结算时把它名下的嵌套槽收掉（#160 A 的收尾纪律）——
    // 终态后无泄漏（槽的「在场」由 reopen 判据的 parked 断言覆盖：与子任务同批准入）。
    let live = live_value(&storage, 1);
    let leaked = live["nestedTools"]
        .as_array()
        .map(|slots| slots.iter().any(|s| s["parentTaskId"] == json!(codemode_id)))
        .unwrap_or(false);
    assert!(!leaked, "终态后 codemode 名下的嵌套槽必须收掉：{live}");

    // 没有普通顶层 entry 追加：pi.tool-result 只有一条（codemode 自己的），
    // 它的内容是脚本输出，不是工具的原始结果。
    let tool_results: Vec<&Value> = entries
        .iter()
        .filter(|e| e["kind"] == json!("pi.tool-result"))
        .collect();
    assert_eq!(tool_results.len(), 1, "嵌套调用不追加顶层 entry：{entries:?}");
    let content = tool_results[0]["model"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        content.contains("script got: hello from c161"),
        "最终结果只回脚本输出，实测 {content:?}"
    );
    assert!(
        !content.contains("hello from c161\n\"script"),
        "结果不是工具原始输出的复读"
    );
}

// ── 任务级驱动（窗口 / 崩溃 / abort 判据的载体） ─────────────────────────────

/// 任务级装配：真 SessionToolBackend（内层）+ CodeModeBackend 包装 + 真调度器。
struct TaskRig {
    session: Arc<Session>,
    path: PathBuf,
    backend: Arc<CodeModeBackend>,
    echo_calls: Arc<AtomicU64>,
}

async fn open_rig(tag: &str, spawner: Arc<dyn HostSpawner>) -> TaskRig {
    let path = temp_db(tag);
    let session = Arc::new(Session::open(&path).unwrap());
    open_conversation(&session, 2).await;
    let echo_calls = Arc::new(AtomicU64::new(0));
    let tools = tool_set(&[("echo", CountingEcho::tool("echo", echo_calls.clone()))]);
    let runtime = TurnRuntime {
        providers: unused_provider(),
        tools: tools.clone(),
        clock: Arc::new(ManualClock::new(1_000)),
        generation_hooks: None,
    };
    // pi.live：嵌套槽的落点（起轮那次提交在生产里建；任务级判据先建好）。
    let live = resolve_live_document(&session, 2, 900).await.unwrap();
    let state = agent_state(&session, 2).await.unwrap();
    let callable = tools.callable_for(&state);
    let inner: Arc<dyn ToolBackend> = Arc::new(nous_sessions::tool_backend::SessionToolBackend::new(
        session.clone(),
        runtime,
        None,
        live,
        2,
        callable,
        None,
    ));
    let backend = Arc::new(CodeModeBackend::new(inner, spawner));
    TaskRig {
        session,
        path,
        backend,
        echo_calls,
    }
}

/// 没有生成也用不到的 provider（任务级判据不跑 pi.generation）。
fn unused_provider() -> Arc<dyn pi_ai::Provider> {
    FauxProvider::new(FauxScript::new().with_text("unused"))
}

impl TaskRig {
    async fn scheduler(&self) -> Arc<Scheduler> {
        Scheduler::open_scoped(
            self.session.clone(),
            Arc::new(ManualClock::new(1_000)),
            tool::tool_registry(
                self.backend.clone() as Arc<dyn ToolBackend>,
                Arc::new(pi_durable::tasks::NoToolHooks),
            ),
            pi_durable::tasks::limit::RestartLimit::default(),
        )
        .await
        .unwrap()
    }

    /// 起 codemode 任务并驱动到稳定（park / 终态）。
    async fn start_codemode(&self, scheduler: &Arc<Scheduler>, code: &str) -> i64 {
        let id = start(
            scheduler,
            2,
            &ToolCallSpec::new(CODEMODE_TOOL, json!({ "code": code }), "call-cm"),
        )
        .await
        .unwrap();
        id
    }
}

async fn drive_to_terminal(scheduler: &Arc<Scheduler>, id: i64) -> Value {
    let record = scheduler
        .wait_for_task(id)
        .await
        .expect("codemode 任务到终态");
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal
    );
    serde_json::to_value(&record).unwrap()
}

const SIMPLE_SCRIPT: &str = "const c = await tools.echo({ v: 1 });\nreturn \"got \" + c;";

// ── 判据 2：原子准入（窗口 2 的 kill -9：丢句柄重开） ─────────────────────────

#[tokio::test]
async fn c161_reopen_resumes_from_the_committed_admission_without_reissuing_effects() {
    let rig = open_rig("reopen", spawner()).await;
    let scheduler = rig.scheduler().await;
    let id = rig.start_codemode(&scheduler, SIMPLE_SCRIPT).await;

    // 第一拍：begin → 窗口 0 原子提交（run + journal + 嵌套任务 + 槽）→ park。
    let record = drive_to_stable(&scheduler, id, Arc::new(ManualClock::new(1_000)))
        .await
        .unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Waiting,
        "窗口 0 之后 codemode park 在嵌套任务上：{record:?}"
    );
    let codemode_id = record.id;

    // 已提交事实：run 文档 + 嵌套任务（还没执行）+ 槽。
    let (run_doc_id, journal_doc_id);
    {
        let storage = Storage::open_read_only(&rig.path).unwrap();
        let tasks = scan_pi_tool(&storage, 2);
        let nested: Vec<&Value> = tasks
            .iter()
            .filter(|t| t["input"]["kind"] == json!("nested"))
            .collect();
        assert_eq!(nested.len(), 1, "恰好一个嵌套任务（不残留半建）：{tasks:?}");
        assert_eq!(
            nested[0]["state"]["status"], json!("pending"),
            "窗口 2：snapshot+calls 已提交、nested 未执行"
        );
        let run = run_doc_value(&storage, codemode_id);
        assert_eq!(run["openCalls"][0]["task"], nested[0]["id"]);
        assert_eq!(run["openCalls"][0]["fn"], json!("tools.echo"));
        assert!(run["snapshot"]["payloadB64"].is_string(), "run 带快照：{run}");
        assert_eq!(run["snapshot"]["sha256"].as_str().map(str::len), Some(64));
        assert!(run["outcome"].is_null(), "parked 时还没有 outcome：{run}");
        run_doc_id = doc_id_alive(&storage, codemode_id).expect("run 文档在世");
        journal_doc_id = journal_id_alive(&storage, codemode_id).expect("journal 文档在世");
        assert_eq!(rig.echo_calls.load(Ordering::SeqCst), 0, "工具还没执行过");
    }

    // kill -9：丢掉全部句柄（同库重开模拟，协议 §3）。
    drop(scheduler);
    drop(rig.session);
    let echo_before = rig.echo_calls.load(Ordering::SeqCst);

    // 重开：全局对账（running→pending）+ 驱动到终态。
    let session = Arc::new(Session::open(&rig.path).unwrap());
    let scheduler = Scheduler::open(
        session.clone(),
        Arc::new(ManualClock::new(1_000)),
        tool::tool_registry(
            rig.backend.clone() as Arc<dyn ToolBackend>,
            Arc::new(pi_durable::tasks::NoToolHooks),
        ),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .unwrap();
    let terminal = drive_to_terminal(&scheduler, id).await;

    // 从已提交点续：工具恰好执行一次（不重发已完成副作用）、没有第二次准入。
    assert_eq!(
        rig.echo_calls.load(Ordering::SeqCst) - echo_before,
        1,
        "重开后嵌套工具恰好执行一次"
    );
    drop(session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    let tasks = scan_pi_tool(&storage, 2);
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert_eq!(nested.len(), 1, "重开不重复准入：{tasks:?}");
    assert_eq!(nested[0]["state"]["status"], json!("terminal"));
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "codemode 任务完成：{terminal:?}"
    );
    // 任务域文档随终态退役（spec §5；task 作用域是 current-only，退役即清内容 ——
    // 最终 outcome 的持久真相是任务 outcome + 结果 entry，上面已断言）。
    assert!(
        doc_id_alive(&storage, id).is_none() && journal_id_alive(&storage, id).is_none(),
        "run / journal 文档随任务终态退役"
    );
    let _ = (run_doc_id, journal_doc_id);
}

// ── 判据 3：宿主崩溃（帧往返中途被杀 → 从最后提交点恢复） ────────────────────

/// 包装宿主：第一次见到指定类型的帧就杀掉真宿主、报 Gone。
struct KillOnFirstAdvance {
    inner: Box<dyn HostProcess>,
}

impl HostProcess for KillOnFirstAdvance {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        if frame.get("type").and_then(Value::as_str) == Some("advance") {
            self.inner.kill();
            return Err(HostFailure::Gone(
                "c161: host killed on the first advance (simulated crash)".to_string(),
            ));
        }
        self.inner.request(frame, timeout)
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

#[derive(Default)]
struct KillAdvanceSpawner {
    inner: Mutex<Option<Arc<dyn HostSpawner>>>,
    armed: AtomicU64,
}

impl KillAdvanceSpawner {
    fn wrap(real: Arc<dyn HostSpawner>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Some(real)),
            armed: AtomicU64::new(0),
        })
    }
}

impl HostSpawner for KillAdvanceSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        let real = self
            .inner
            .lock()
            .unwrap()
            .clone()
            .expect("c161: real spawner armed");
        let process = real.spawn()?;
        // 武装在**第二次** spawn 上：第一次是 fresh（begin 路径，没有 advance），
        // 第二次是 resume（loadSnapshot → settle → advance）—— 杀在 settle 之后、
        // 窗口提交之前。
        if self.armed.fetch_add(1, Ordering::SeqCst) == 1 {
            Ok(Box::new(KillOnFirstAdvance { inner: process }))
        } else {
            Ok(process)
        }
    }
}

#[tokio::test]
async fn c161_host_death_mid_delivery_recovers_from_the_last_committed_point() {
    let rig = open_rig("host-death", KillAdvanceSpawner::wrap(spawner())).await;
    let scheduler = rig.scheduler().await;
    let id = rig.start_codemode(&scheduler, SIMPLE_SCRIPT).await;

    // 第一拍 park（记下文档 id）；第二拍（resume：loadSnapshot → settle → advance 被
    // 杀）→ 驱动器从最后提交点重试 → 完成。
    let parked = drive_to_stable(&scheduler, id, Arc::new(ManualClock::new(1_000)))
        .await
        .unwrap();
    assert_eq!(pi_durable::tasks::status(&parked).unwrap(), TaskStatus::Waiting);
    let run_doc_id = {
        let storage = Storage::open_read_only(&rig.path).unwrap();
        doc_id_alive(&storage, parked.id).expect("parked 时 run 文档在世")
    };
    let terminal = drive_to_terminal(&scheduler, id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "宿主死亡不是脚本结局：{terminal:?}"
    );
    assert_eq!(
        rig.echo_calls.load(Ordering::SeqCst),
        1,
        "宿主崩溃不重跑已完成的嵌套工具"
    );
    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    let tasks = scan_pi_tool(&storage, 2);
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert_eq!(nested.len(), 1, "崩溃恢复不重复准入");
    assert!(
        doc_id_alive(&storage, id).is_none(),
        "run 文档随任务终态退役（spec §5）"
    );
    let _ = run_doc_id;
}

// ── 判据 4：Promise.all 两个工具（结果确定、id 稳定） ────────────────────────

#[tokio::test]
async fn c161_promise_all_settles_deterministically_with_stable_ids() {
    let script = r#"
        const [a, b] = await Promise.all([tools.echo({ v: 1 }), tools.echo({ v: 2 })]);
        return [a, b];
    "#;
    let rig = open_rig("promise-all", spawner()).await;
    let scheduler = rig.scheduler().await;
    let id = rig.start_codemode(&scheduler, script).await;

    // 第一拍 park：两个调用都准入（映射在 run 文档里 —— durable 身份的唯一来源）。
    let parked = drive_to_stable(&scheduler, id, Arc::new(ManualClock::new(1_000)))
        .await
        .unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parked).unwrap(),
        TaskStatus::Waiting,
        "promise-all 第一拍必须 park：{parked:?}"
    );
    {
        let storage = Storage::open_read_only(&rig.path).unwrap();
        let run = run_doc_value(&storage, id);
        let mapping = run["openCalls"].as_array().unwrap();
        assert_eq!(mapping.len(), 2, "Promise.all 的两个调用都准入：{run}");
        for call in mapping {
            let vm = call["vm"].as_i64().unwrap();
            assert_eq!(
                call["key"], json!(format!("c{vm}")),
                "key = c<vm>（不是 pid/进程内计数/到达顺序，票 §6）"
            );
        }
        // 两个嵌套槽都在 pi.live 上（与子任务同批准入）。
        let live = live_value(&storage, 2);
        assert_eq!(
            live["nestedTools"].as_array().map(Vec::len),
            Some(2),
            "两个嵌套槽：{live}"
        );
    }
    let terminal = drive_to_terminal(&scheduler, id).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));

    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    let tasks = scan_pi_tool(&storage, 2);
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert_eq!(nested.len(), 2);
    for task in &nested {
        assert_eq!(task["state"]["status"], json!("terminal"));
    }
    assert_eq!(rig.echo_calls.load(Ordering::SeqCst), 2);
    // 结果确定：settle 按 VM id 升序交付，done 值是 [echo(1), echo(2)] 的脚本序，
    // 不是完成序 —— 从结果 entry 断言。
    let entry_id = terminal["state"]["outcome"]["result"]["entryId"].as_i64().unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    let entry = entries
        .iter()
        .find(|e| e["id"].as_i64() == Some(entry_id))
        .expect("codemode 结果 entry 在转录里");
    let text = entry["model"][0]["content"][0]["text"].as_str().unwrap();
    let pos1 = text.find("echo-1").expect("结果里有第一个 echo 的值");
    let pos2 = text.find("echo-2").expect("结果里有第二个 echo 的值");
    assert!(
        pos1 < pos2,
        "Promise.all 的结果按脚本序（确定，不依赖完成序）：{text:?}"
    );
    assert!(
        doc_id_alive(&storage, id).is_none(),
        "run 文档随任务终态退役（spec §5）"
    );
}

// ── 判据 5：abort 级联（codemode + owned nested，不释放新调用） ───────────────

/// gate 类 hook：对指定工具一律 sleep（造「脚本运行中」的 parked nested）。
struct SleepGate {
    tool: &'static str,
}

#[async_trait]
impl ToolHook for SleepGate {
    fn name(&self) -> &str {
        "c161-sleep-gate"
    }

    fn class(&self) -> HookClass {
        HookClass::Gate
    }

    async fn before_tool(
        &self,
        call: &pi_durable::tasks::hooks::ToolCall,
        _snapshot: &Value,
        _api: &dyn pi_durable::tasks::hooks::HookApi,
    ) -> Result<Decision, pi_durable::tasks::hooks::HookError> {
        if call.name == self.tool {
            Ok(Decision::Sleep(pi_durable::tasks::hooks::GateSleep {
                until: Some(4_102_444_800_000), // 2100 年：判据里不会到点
                signals: Vec::new(),
            }))
        } else {
            Ok(Decision::Pass)
        }
    }
}

#[tokio::test]
async fn c161_abort_cascades_to_owned_nested_and_releases_no_new_calls() {
    let script = "await tools.echo({ v: 1 });\nreturn \"done\";";
    let rig = open_rig("abort", spawner()).await;
    // 嵌套工具在 gate 上睡（脚本运行中、工具在飞）。
    let hooks: Arc<dyn pi_durable::tasks::hooks::ToolHookRegistry> =
        StaticToolHooks::new(vec![Arc::new(SleepGate { tool: "echo" })]);
    let scheduler = Scheduler::open_scoped(
        rig.session.clone(),
        Arc::new(ManualClock::new(1_000)),
        tool::tool_registry(rig.backend.clone() as Arc<dyn ToolBackend>, hooks),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .unwrap();
    let id = rig.start_codemode(&scheduler, script).await;

    let record = drive_to_stable(&scheduler, id, Arc::new(ManualClock::new(1_000)))
        .await
        .unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Waiting);

    // abort：级联 codemode + owned nested，各自按自己的语义收敛。
    let outcome = scheduler.abort_task(id).await.unwrap();
    assert_eq!(outcome, pi_durable::tasks::AbortOutcome::Terminal);

    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    let tasks = scan_pi_tool(&storage, 2);
    let codemode = tasks
        .iter()
        .find(|t| t["input"]["tool"] == json!("codemode"))
        .unwrap();
    assert_eq!(
        codemode["state"]["outcome"]["status"], json!("aborted"),
        "codemode 按 aborted 收敛：{codemode:?}"
    );
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert_eq!(nested.len(), 1, "abort 不释放新调用：{tasks:?}");
    assert_eq!(
        nested[0]["state"]["outcome"]["status"], json!("aborted"),
        "owned nested 按 abort 收敛：{nested:?}"
    );
    // run 文档随任务终态退役（spec §5）。abort 走通用结算、不是 VM 结局 ——
    // 「parked 时没有 outcome」由 reopen 判据的在世断言覆盖。
    assert!(
        doc_id_alive(&storage, id).is_none(),
        "run 文档随任务终态退役（spec §5）"
    );
}

// ── 判据 6：递归防线 ───────────────────────────────────────────────────────

#[tokio::test]
async fn c161_script_cannot_recurse_into_codemode() {
    let script = r#"
        try {
            await tools.codemode({ code: "return 1" });
            return "recursed";
        } catch (e) {
            return "blocked: " + String(e);
        }
    "#;
    let rig = open_rig("recurse", spawner()).await;
    let scheduler = rig.scheduler().await;
    let id = rig.start_codemode(&scheduler, script).await;
    let terminal = drive_to_terminal(&scheduler, id).await;

    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    // 恰好一个 run 文档（codemode 自己的）；没有嵌套 codemode 任务。
    let tasks = scan_pi_tool(&storage, 2);
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert!(
        nested.iter().all(|t| t["input"]["tool"] != json!("codemode")),
        "脚本不能递归启动 codemode：{nested:?}"
    );
    // 脚本收到的是错误（tools.codemode 不在工具面上），不是递归成功。
    let entry_id = terminal["state"]["outcome"]["result"]["entryId"].as_i64().unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    let entry = entries
        .iter()
        .find(|e| e["id"].as_i64() == Some(entry_id))
        .expect("codemode 结果 entry 在转录里");
    let text = entry["model"][0]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("blocked"),
        "脚本调 tools.codemode 必须收到错误（工具面上没有它），实测 {text:?}"
    );
    assert!(
        !text.contains("recursed"),
        "递归不能成功：{text:?}"
    );
}

// ── 判据 7：快照拒载 → deliveries 重放 ──────────────────────────────────────

/// 包装宿主：对 loadSnapshot 回一个 snapshot_rejected 错误帧（模拟 djs 升级拒载）。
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
                "message": "c161: simulated djs upgrade rejection",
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

struct RejectOnceSpawner {
    inner: Mutex<Option<Arc<dyn HostSpawner>>>,
    rejected: AtomicU64,
}

impl RejectOnceSpawner {
    fn wrap(real: Arc<dyn HostSpawner>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Some(real)),
            rejected: AtomicU64::new(0),
        })
    }
}

impl HostSpawner for RejectOnceSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        let real = self
            .inner
            .lock()
            .unwrap()
            .clone()
            .expect("c161: real spawner armed");
        let process = real.spawn()?;
        // 武装在第二次 spawn（resume 那次才会发 loadSnapshot；fresh 的 begin 路径不发）。
        if self.rejected.fetch_add(1, Ordering::SeqCst) == 1 {
            Ok(Box::new(RejectSnapshot { inner: process }))
        } else {
            Ok(process)
        }
    }
}

#[tokio::test]
async fn c161_snapshot_rejection_falls_back_to_deliveries_replay() {
    // text 在 park 之前就进了缓冲：重放帧必须带回它（不回灌 = 窗口提交把 output 覆盖成空，
    // 结果 entry 里模型的输出凭空消失）。这也是「重放不重复记」的判据。
    let script = "text(\"shown-before-park\");\nconst c = await tools.echo({ v: 1 });\nreturn \"got \" + c;";
    let rig = open_rig("replay", RejectOnceSpawner::wrap(spawner())).await;
    let scheduler = rig.scheduler().await;
    let id = rig.start_codemode(&scheduler, script).await;

    // 第一拍 park（记下文档 id）；第二拍 loadSnapshot 被拒 → begin+deliveries
    // 重放 → settle → done。
    let parked = drive_to_stable(&scheduler, id, Arc::new(ManualClock::new(1_000)))
        .await
        .unwrap();
    assert_eq!(pi_durable::tasks::status(&parked).unwrap(), TaskStatus::Waiting);
    let run_doc_id = {
        let storage = Storage::open_read_only(&rig.path).unwrap();
        doc_id_alive(&storage, parked.id).expect("parked 时 run 文档在世")
    };
    let terminal = drive_to_terminal(&scheduler, id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "拒载走重放分支：{terminal:?}"
    );
    assert_eq!(
        rig.echo_calls.load(Ordering::SeqCst),
        1,
        "重放期间不执行任何新 nested 副作用（票 §7.3）"
    );
    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    assert!(
        doc_id_alive(&storage, id).is_none(),
        "run 文档随任务终态退役（spec §5）"
    );
    let _ = run_doc_id;
    let tasks = scan_pi_tool(&storage, 2);
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert_eq!(nested.len(), 1, "重放不重复准入");
    // 结果 entry：park 前的 text 只出现一次（回灌一次、重放桩不重记）。
    let entry_id = terminal["state"]["outcome"]["result"]["entryId"]
        .as_i64()
        .unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    let entry = entries
        .iter()
        .find(|e| e["id"].as_i64() == Some(entry_id))
        .expect("codemode 结果 entry 在转录里");
    let text = entry["model"][0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(
        text.matches("shown-before-park").count(),
        1,
        "重放必须回灌已持久化的 output，且不重复记：{text:?}"
    );
    assert!(text.contains("got echo-1"), "脚本结果仍在：{text:?}");
}

// ── 判据 8：三件文档（store 占位：rewindable / asOf / start 快照 / 失败不写） ──

#[tokio::test]
async fn c161_store_doc_is_rewindable_as_of_snapshotted_and_not_written_by_failures() {
    let rig = open_rig("store", spawner()).await;
    let scheduler = rig.scheduler().await;

    // 第一次 run 只负责把 store 文档建出来（与 run/journal 同一批提交）。
    let first = rig.start_codemode(&scheduler, SIMPLE_SCRIPT).await;
    let terminal = drive_to_terminal(&scheduler, first).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));

    let (store_id, store_version) = {
        let storage = Storage::open_read_only(&rig.path).unwrap();
        let (record, value) = store_doc(&storage, 2).expect("2a 的 store 占位文档必须在世");
        assert_eq!(record["history"], json!("rewindable"), "票 §5：store 必须 rewindable");
        assert_eq!(record["fork"], json!("asOf"), "票 §5：store 必须 asOf 分叉");
        assert_eq!(value["values"], json!({}), "初始 values 为空");
        let id = record["id"].as_i64().unwrap();
        let doc = storage
            .materialize(id, DocumentPoint::Current)
            .unwrap()
            .expect("store 可物化");
        (id, doc.version)
    };

    // 预置一份 store 值（阶段 3 的脚本 store() 会走同一条文档；2a 直接写库造夹具）。
    rig.session
        .commit(
            vec![StorageWrite::DocumentChange {
                id: store_id,
                content: pi_durable::DocumentContent::Base {
                    version: store_version + 1,
                    value: json!({ "version": 1, "values": { "seeded": 1 } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    // 第二次 run：脚本先等一个工具、再 throw。窗口 0 把 store 快照进 run 文档；
    // 失败终态不应用任何 store 写入（票 §5「失败执行无写入」）。
    let second = rig
        .start_codemode(
            &scheduler,
            "await tools.echo({ v: 1 });\nthrow new Error(\"boom\");",
        )
        .await;
    let parked = drive_to_stable(&scheduler, second, Arc::new(ManualClock::new(1_000)))
        .await
        .unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parked).unwrap(),
        TaskStatus::Waiting
    );
    {
        let storage = Storage::open_read_only(&rig.path).unwrap();
        let run = run_doc_value(&storage, second);
        assert_eq!(
            run["store"], json!({ "seeded": 1 }),
            "run 文档必须带启动时的 store 快照（票 §5 start.store）：{run}"
        );
        assert_eq!(run["storeWrites"], json!({ "set": {}, "delete": [] }));
    }
    let terminal = drive_to_terminal(&scheduler, second).await;
    assert_eq!(terminal["state"]["outcome"]["status"], json!("completed"));
    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    let (_, value) = store_doc(&storage, 2).expect("store 随任务终态保留（conversation scope）");
    assert_eq!(
        value["values"], json!({ "seeded": 1 }),
        "失败脚本不写 store：{value}"
    );
}

// ── 判据 9：exit() 是正常提前结束 + dropped 只记录、不释放新调用 ──────────────

#[tokio::test]
async fn c161_exit_is_a_normal_early_end_and_unawaited_calls_stay_dropped() {
    let script = r#"
        const a = await tools.echo({ v: 1 });
        const pending = tools.echo({ v: 2 });
        exit("early:" + a);
        return "not reached";
    "#;
    let rig = open_rig("exit", spawner()).await;
    let scheduler = rig.scheduler().await;
    let id = rig.start_codemode(&scheduler, script).await;
    let terminal = drive_to_terminal(&scheduler, id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "exit() 不是 threw：{terminal:?}"
    );
    assert_eq!(rig.echo_calls.load(Ordering::SeqCst), 1, "只执行了被 await 的那个调用");
    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    let tasks = scan_pi_tool(&storage, 2);
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert_eq!(
        nested.len(),
        1,
        "exit() 时未 await 的调用只进 dropped，不提前准入成 nested：{tasks:?}"
    );
    let entry_id = terminal["state"]["outcome"]["result"]["entryId"].as_i64().unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    let entry = entries
        .iter()
        .find(|e| e["id"].as_i64() == Some(entry_id))
        .expect("codemode 结果 entry 在转录里");
    let text = entry["model"][0]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("early:echo-1"),
        "exit 的值就是 run 的值，实测 {text:?}"
    );
    assert!(!text.contains("not reached"), "exit 之后的脚本不跑：{text:?}");
}

// ── 判据 10：kill -9 在 begin/snapshot 之后、初始提交之前 ────────────────────

/// 包装宿主：第一次 `snapshot` 就杀真宿主、报 Gone（窗口 0 提交前丢句柄）。
struct KillOnFirstSnapshot {
    inner: Box<dyn HostProcess>,
}

impl HostProcess for KillOnFirstSnapshot {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        if frame.get("type").and_then(Value::as_str) == Some("snapshot") {
            self.inner.kill();
            return Err(HostFailure::Gone(
                "c161: host killed before the window-0 commit (simulated kill -9)".to_string(),
            ));
        }
        self.inner.request(frame, timeout)
    }

    fn kill(&self) {
        self.inner.kill();
    }
}

struct KillSnapshotSpawner {
    inner: Mutex<Option<Arc<dyn HostSpawner>>>,
    armed: AtomicU64,
}

impl KillSnapshotSpawner {
    fn wrap(real: Arc<dyn HostSpawner>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Some(real)),
            armed: AtomicU64::new(0),
        })
    }
}

impl HostSpawner for KillSnapshotSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        let real = self
            .inner
            .lock()
            .unwrap()
            .clone()
            .expect("c161: real spawner armed");
        let process = real.spawn()?;
        if self.armed.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Box::new(KillOnFirstSnapshot { inner: process }))
        } else {
            Ok(process)
        }
    }
}

#[tokio::test]
async fn c161_kill_before_the_initial_commit_admits_nothing_and_recovers() {
    let rig = open_rig("kill-snapshot", KillSnapshotSpawner::wrap(spawner())).await;
    let scheduler = rig.scheduler().await;
    let id = rig.start_codemode(&scheduler, SIMPLE_SCRIPT).await;
    let terminal = drive_to_terminal(&scheduler, id).await;
    assert_eq!(
        terminal["state"]["outcome"]["status"], json!("completed"),
        "窗口 0 提交前宿主死亡不是脚本结局：{terminal:?}"
    );
    assert_eq!(rig.echo_calls.load(Ordering::SeqCst), 1, "重试不重发已完成副作用");
    drop(scheduler);
    drop(rig.session);
    let storage = Storage::open_read_only(&rig.path).unwrap();
    let tasks = scan_pi_tool(&storage, 2);
    let nested: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["input"]["kind"] == json!("nested"))
        .collect();
    assert_eq!(nested.len(), 1, "窗口提交前丢句柄不留半建嵌套：{tasks:?}");
    assert!(doc_id_alive(&storage, id).is_none(), "run 文档随终态退役");
}

// ── 会话开洞（判据 1 用） ──────────────────────────────────────────────────

async fn open_submitted_session(tag: &str) -> (Arc<Session>, PathBuf, pi_durable::Id) {
    let path = temp_db(tag);
    let session = Arc::new(Session::open(&path).unwrap());
    open_conversation(&session, 1).await;
    let submitted = submit_message(
        &session,
        SubmitRequest {
            conversation: 1,
            content: json!("run a codemode script"),
            request_id: Some(format!("c161-{tag}")),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap();
    (session, path, submitted.submission_id)
}
