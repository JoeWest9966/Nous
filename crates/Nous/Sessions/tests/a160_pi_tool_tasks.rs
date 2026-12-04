//! 票 #160（A 部分）判据：**生产 generation 的每个工具调用都创建并驱动 `pi.tool` 任务**。
//!
//! 载体与 `turn_end_to_end.rs` 同一条：真 `HarnessTurnDriver` + 真 provider（faux）+ 真
//! `read` 工具（真读盘副作用）+ 真 SQLite。断言不 grep 方法名：用 TaskRecord / entry /
//! 回执这些**落库事实**证明工具调用走了任务机器。
//!
//! 红的起点：当前生产路径（`ProviderBackend::execute_tool_with` 直 `AgentTool::execute`）
//! 调工具时库里**没有** `pi.tool` TaskRecord —— 第一条判据就是抓这个旁路。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::Context;
use pi_durable::actor::Actor;
use pi_durable::session::commands::{SubmitRequest, submit_message};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{ScanOrder, Storage, StorageWrite, TaskQuery};
use nous_sessions::turn::{HarnessTurnDriver, TurnDriver, TurnRequest, TurnRuntime};
use serde_json::{json, Value};

#[derive(Debug)]
struct TickingClock;

#[async_trait::async_trait]
impl pi_durable::harness::clock::Clock for TickingClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
    async fn wait_until(&self, at_ms: u64) {
        let now = self.now_ms();
        if at_ms > now {
            tokio::time::sleep(std::time::Duration::from_millis(at_ms - now)).await;
        }
    }
}

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-a160-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn read_tool() -> BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>> {
    let env = Arc::new(nous_tools::OsExecutionEnv::with_cwd(std::env::temp_dir()));
    let ctx = nous_tools::ExecutionToolContext::new(
        env.clone(),
        Some(env.clone() as Arc<dyn nous_tools::file_mutation_queue::MutatingEnv>),
    );
    let mut tools = BTreeMap::new();
    tools.insert("read".to_string(), nous_tools::create_read_tool(&ctx, None));
    tools
}

async fn open_session(tag: &str) -> (Arc<Session>, PathBuf, pi_durable::Id) {
    let path = temp_db(tag);
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submitted = submit_message(
        &session,
        SubmitRequest {
            conversation: 1,
            content: json!("read the file"),
            request_id: Some(format!("a160-{tag}")),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap();
    (session, path, submitted.submission_id)
}

fn scan_pi_tool(storage: &Storage) -> Vec<Value> {
    storage
        .scan_tasks(
            &TaskQuery {
                conversation_id: Some(1),
                kind: Some("pi.tool".to_string()),
                order: Some(ScanOrder::Ascending),
                ..Default::default()
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items
}

fn scan_entries(storage: &Storage) -> Vec<Value> {
    storage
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
        .items
}

/// 模型那次调用的 tool call id（assistant entry 里的 toolCall 块）。
fn tool_call_id_of(entries: &[Value]) -> String {
    for entry in entries {
        if entry["kind"] != json!("pi.assistant") {
            continue;
        }
        if let Some(messages) = entry["model"].as_array() {
            for message in messages {
                if let Some(blocks) = message["content"].as_array() {
                    for block in blocks {
                        if block["type"] == json!("toolCall") {
                            return block["id"].as_str().unwrap_or_default().to_string();
                        }
                    }
                }
            }
        }
    }
    panic!("assistant entry 里没有 tool call");
}

/// A1 红测起点：生产路径调用工具时，库里必须有 `pi.tool` TaskRecord（callId 对得上）、
/// 对应 `pi.tool-result` entry（回执 entryId 指向它）。旁路直执行 = 这条红。
#[tokio::test]
async fn a160_every_model_tool_call_leaves_a_pi_tool_task_record() {
    let (session, path, submission) = open_session("task-record").await;
    let fixture = PathBuf::from(format!("{}.txt", temp_db("fixture").display()));
    std::fs::write(&fixture, "hello from a160\n").unwrap();

    let script = FauxScript::new()
        .with_tool_call("read", json!({ "path": fixture.to_string_lossy() }))
        .with_text("done reading");
    let provider = FauxProvider::new(script);
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::from(read_tool())),
        clock: Arc::new(TickingClock),
        generation_hooks: None,
    };
    let outcome = HarnessTurnDriver::new(session.clone(), runtime)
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
        .expect("工具轮跑完");
    assert_eq!(outcome.tool_calls.len(), 1, "工具真的调用了一次");

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let tasks = scan_pi_tool(&storage);
    assert!(
        !tasks.is_empty(),
        "生产路径的工具调用必须创建 pi.tool 任务（直执行旁路 = 这条红）"
    );
    let entries = scan_entries(&storage);
    let call_id = tool_call_id_of(&entries);
    let record = tasks
        .iter()
        .find(|task| {
            task["input"]["callId"].as_str() == Some(call_id.as_str())
        })
        .unwrap_or_else(|| {
            panic!(
                "pi.tool 任务的 callId 必须对上模型的调用 id {call_id}；实际任务：{tasks:?}"
            )
        });
    assert_eq!(
        record["state"]["status"].as_str(),
        Some("terminal"),
        "工具任务必须驱动到终态：{record:?}"
    );
    let entry_id = record["state"]["outcome"]["result"]["entryId"]
        .as_i64()
        .expect("工具任务回执带 entryId");
    let result_entry = entries
        .iter()
        .find(|entry| entry["id"].as_i64() == Some(entry_id))
        .unwrap_or_else(|| panic!("回执 entryId {entry_id} 不在转录里"));
    assert_eq!(result_entry["kind"], json!("pi.tool-result"));
    assert_eq!(
        result_entry["model"][0]["toolCallId"].as_str(),
        Some(call_id.as_str())
    );
}

// ── 判据用的注入件 ────────────────────────────────────────────────────────

use pi_durable::harness::registry::ToolDecl;
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::hooks::{
    Decision, HookClass, StaticToolHooks, ToolHook, ToolHookRegistry,
};
use pi_durable::tasks::tool::{NestedCallOptions, ToolBackend, ToolRun, ToolRunRequest};

/// gate 类 hook：`beforeTool` 一律 block（fail-closed 路径的载体）。
struct BlockingHook;

#[async_trait::async_trait]
impl ToolHook for BlockingHook {
    fn name(&self) -> &str {
        "blocker"
    }
    fn class(&self) -> HookClass {
        HookClass::Gate
    }
    async fn before_tool(
        &self,
        _call: &pi_durable::tasks::hooks::ToolCall,
        _snapshot: &Value,
        _api: &dyn pi_durable::tasks::hooks::HookApi,
    ) -> Result<Decision, pi_durable::tasks::hooks::HookError> {
        Ok(Decision::Block("blocked by the a160 gate".into()))
    }
}

/// A3 判据：gate 类扩展 block 工具 → 任务按 gate 语义拒绝（fail-closed），
/// 模型收到的 `pi.tool-result` 是 `isError` 的 blocked 结果，run 继续完成。
#[tokio::test]
async fn a160_gate_block_fails_closed_through_the_production_tool_chain() {
    let (session, path, submission) = open_session("gate-block").await;
    let fixture = PathBuf::from(format!("{}.txt", temp_db("fixture").display()));
    std::fs::write(&fixture, "hello from a160 gate\n").unwrap();

    let script = FauxScript::new()
        .with_tool_call("read", json!({ "path": fixture.to_string_lossy() }))
        .with_text("after the blocked call");
    let provider = FauxProvider::new(script);
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::from(read_tool())),
        clock: Arc::new(TickingClock),
        generation_hooks: None,
    };
    let outcome = HarnessTurnDriver::new(session.clone(), runtime)
        .with_tool_hooks(StaticToolHooks::new(vec![Arc::new(BlockingHook)]))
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
        .expect("被 block 的工具轮也要跑完（错误结果给模型，run 不崩）");

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = scan_entries(&storage);
    let call_id = tool_call_id_of(&entries);
    // 被挡的调用：pi.tool 任务终态（blocked 也是一次完成），结果 entry 是 isError。
    let tasks = scan_pi_tool(&storage);
    let record = tasks
        .iter()
        .find(|task| task["input"]["callId"].as_str() == Some(call_id.as_str()))
        .expect("被 block 的调用同样有 pi.tool 任务");
    assert_eq!(record["state"]["status"].as_str(), Some("terminal"));
    let entry_id = record["state"]["outcome"]["result"]["entryId"]
        .as_i64()
        .expect("blocked 结果也有 entryId");
    let result = entries
        .iter()
        .find(|entry| entry["id"].as_i64() == Some(entry_id))
        .unwrap();
    assert_eq!(
        result["model"][0]["isError"], json!(true),
        "block = 错误结果，不是伪造成功"
    );
    let text = result["model"][0]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("blocked"),
        "错误文本来自 gate：{text}"
    );
    assert_eq!(outcome.terminal, pi_durable::types::TerminalReason::Done);
}

/// 会用 `api.executeTool()` 调另一个工具的后端（A4 判据的注入叶子）：
/// 第一次 execute 发起嵌套调用并 park（wait），醒来读结果、落自己的结果。
struct NestingBackend {
    /// 收到的嵌套调用结果文本（断言用）。
    seen: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ToolBackend for NestingBackend {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }
    fn resolve(&self, name: &str) -> Option<pi_durable::tasks::tool::ResolvedTool> {
        Some(pi_durable::tasks::tool::ResolvedTool {
            name: name.to_string(),
            replay: Replay::Safe,
        })
    }
    fn callable(&self, _conversation: i64) -> Option<Vec<ToolDecl>> {
        Some(vec![ToolDecl::new("inner")])
    }
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        let nested = request.nested.as_ref().expect("嵌套面在（callable 有 inner）");
        // 第二趟（唤醒后）：读结果。
        if request.wake.is_some() {
            let result = nested
                .result("child")
                .await
                .map_err(|e| e.to_string())?
                .expect("唤醒时嵌套调用已结算");
            self.seen
                .lock()
                .unwrap()
                .push(result.structured_output.unwrap_or_default().to_string());
            return Ok(ToolRun::Result(pi_durable::tasks::tool::ToolExecutionResult::text(
                "outer done with the nested result",
            )));
        }
        // 第一趟：发起嵌套调用（key 显式），park 等它。
        let call = nested
            .execute_tool(
                "inner",
                json!({ "x": 1 }),
                NestedCallOptions {
                    key: Some("child".to_string()),
                    wait: false,
                    progress: true,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(ToolRun::Park {
            park: json!({ "kind": "wait", "on": [call.task_id], "policy": "any" }),
            details: None,
            diagnostics: None,
        })
    }
}

/// inner 工具的后端：结果带 structuredOutput。
struct InnerBackend;

#[async_trait::async_trait]
impl ToolBackend for InnerBackend {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }
    fn resolve(&self, name: &str) -> Option<pi_durable::tasks::tool::ResolvedTool> {
        Some(pi_durable::tasks::tool::ResolvedTool {
            name: name.to_string(),
            replay: Replay::Safe,
        })
    }
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        let _ = request;
        Ok(ToolRun::Result(
            pi_durable::tasks::tool::ToolExecutionResult::text("inner output").with_structured_output(
                json!("inner-structured"),
            ),
        ))
    }
}

/// A4 判据：嵌套 `executeTool()` 走 `NestedCallHost` —— 父子 durable identity、
/// `pi.live.nestedTools` 槽、嵌套结果**不追加普通顶层 entry**（转录里只有模型那次
/// outer 调用的 tool-result）。
#[tokio::test]
async fn a160_nested_execute_tool_uses_nested_call_host_in_production() {
    let (session, path, submission) = open_session("nested").await;
    let script = FauxScript::new()
        .with_tool_call("outer", json!({}))
        .with_text("after the nested round");
    let provider = FauxProvider::new(script);
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::new()),
        clock: Arc::new(TickingClock),
        generation_hooks: None,
    };
    // outer 与 inner 用同一个后端实例（按工具名分流）。
    #[allow(clippy::redundant_clone)]
    let backend = Arc::new(NestingBackend {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let outcome = HarnessTurnDriver::new(session.clone(), runtime)
        .with_tool_backend(backend.clone())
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
        .expect("嵌套调用这一轮跑完");
    assert_eq!(outcome.tool_calls.len(), 1);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = scan_entries(&storage);
    let call_id = tool_call_id_of(&entries);
    // 外层调用收到了嵌套调用的结果（模型可见的只有 outer 的 tool-result 文本）。
    assert_eq!(
        backend.seen.lock().unwrap().first().map(|s| s.clone()),
        Some("\"inner-structured\"".to_string()),
        "调用方拿到嵌套调用的 structuredOutput"
    );
    let tasks = scan_pi_tool(&storage);
    // 父子 identity：两条 pi.tool 任务，子任务的 input 是嵌套形状（callId = <父>/<key>）。
    assert_eq!(tasks.len(), 2, "outer + inner 两条工具任务：{tasks:?}");
    let parent = tasks
        .iter()
        .find(|task| task["input"]["callId"].as_str() == Some(call_id.as_str()))
        .expect("父任务按模型 callId 找到");
    let nested_id = format!("{}/child", call_id);
    let child = tasks
        .iter()
        .find(|task| task["input"]["callId"].as_str() == Some(nested_id.as_str()))
        .expect("子任务的 callId 是 <父>/<key>");
    assert_eq!(
        child["input"]["kind"].as_str(),
        Some("nested"),
        "子任务 input 是嵌套形状"
    );
    assert_eq!(
        child["input"]["parent"].as_i64(),
        parent["id"].as_i64(),
        "父子 durable identity"
    );
    // 嵌套结果不追加普通顶层 entry：转录里 outer 调用的 pi.tool-result 只有一条。
    let outer_results: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["kind"] == json!("pi.tool-result")
                && entry["model"][0]["toolCallId"].as_str() == Some(call_id.as_str())
        })
        .collect();
    assert_eq!(outer_results.len(), 1, "嵌套结果不追加顶层 entry");
    let inner_results: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["kind"] == json!("pi.tool-result")
                && entry["model"][0]["toolCallId"]
                    .as_str()
                    .is_some_and(|id| id.contains("/child"))
        })
        .collect();
    assert!(inner_results.is_empty(), "嵌套调用不写自己的顶层 entry");
}

/// A6 判据：execute 中途 kill -9（进程内模拟：把驱动任务掐死在 execute 里）→
/// 重开后按 §8.4 恢复；replay-safe 工具不重复副作用（副作用计数 = 1）。
struct CrashingBackend {
    /// 副作用账本：幂等键 → 次数。
    effects: std::sync::Mutex<std::collections::BTreeMap<String, usize>>,
    /// 第一次 execute 挂死在这（模拟 kill -9 时工具正在跑）。
    hang: tokio::sync::watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl ToolBackend for CrashingBackend {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }
    fn resolve(&self, name: &str) -> Option<pi_durable::tasks::tool::ResolvedTool> {
        Some(pi_durable::tasks::tool::ResolvedTool {
            name: name.to_string(),
            replay: Replay::Safe,
        })
    }
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        let key = request.idempotency_key.clone();
        {
            let mut effects = self.effects.lock().unwrap();
            let count = effects.entry(key).or_insert(0);
            *count += 1;
        }
        // 第一次（没挂断信号）：永远不返回 —— 调用方把整个驱动任务掐死 = kill -9。
        if !*self.hang.borrow() {
            let mut hang = self.hang.clone();
            let _ = hang.changed().await;
            return Err("unreachable".into());
        }
        Ok(ToolRun::Result(
            pi_durable::tasks::tool::ToolExecutionResult::text("recovered"),
        ))
    }
}

#[tokio::test]
async fn a160_crash_during_execute_recovers_without_duplicate_side_effects() {
    let (session, path, submission) = open_session("crash").await;
    let script = FauxScript::new()
        .with_tool_call("slow", json!({}))
        .with_text("after recovery");
    let provider = FauxProvider::new(script);
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::new()),
        clock: Arc::new(TickingClock),
        generation_hooks: None,
    };
    let (hang_tx, hang_rx) = tokio::sync::watch::channel(false);
    let backend = Arc::new(CrashingBackend {
        effects: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        hang: hang_rx,
    });
    // 第一遍：跑到工具 execute 里挂死，掐死驱动任务 = kill -9。
    let driver = HarnessTurnDriver::new(session.clone(), runtime.clone())
        .with_tool_backend(backend.clone());
    let first = tokio::spawn(async move {
        driver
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
    });
    // 等副作用发生（execute 已进），再掐。
    loop {
        let total: usize = backend
            .effects
            .lock()
            .unwrap()
            .values()
            .sum();
        if total >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    first.abort();
    let _ = first.await;
    drop(session);
    // kill -9 之后的重开：新 Session、新驱动、同一后端（副作用账本还在）。
    let session = Arc::new(Session::open(&path).unwrap());
    let hang_tx = hang_tx;
    let _ = hang_tx.send(true);
    let driver = HarnessTurnDriver::new(session.clone(), runtime)
        .with_tool_backend(backend.clone());
    let outcome = driver
        .run(TurnRequest {
            conversation: 1,
            submission,
            entry_id: 210,
            live: 200,
            model: FauxProvider::new(
                FauxScript::new().with_text("done"),
            )
            .default_model()
            .clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("重开后从 checkpoint 续跑完成");
    assert_eq!(outcome.terminal, pi_durable::types::TerminalReason::Done);

    // replay-safe：副作用只在第一次 execute 里发生一次。
    let total: usize = backend.effects.lock().unwrap().values().sum();
    assert_eq!(total, 1, "replay-safe 工具不重复副作用：{:?}", backend.effects);
    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = scan_entries(&storage);
    let results: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.tool-result"))
        .collect();
    assert_eq!(results.len(), 1, "恢复后恰好一条结果 entry");
    assert_eq!(results[0]["model"][0]["content"][0]["text"], json!("recovered"));
}

/// A6 判据：`unoffered`（请求没提供这个工具，spec §8.4）在生产路径结算成
/// `tool_unavailable` 的错误结果 —— 即使目录里有同名实现也不执行。
#[tokio::test]
async fn a160_unoffered_call_settles_tool_unavailable_without_running_the_tool() {
    let (session, path, submission) = open_session("unoffered").await;
    // modelTools 收窄到 read：模型却调 bash（目录里有）→ unoffered。
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 300,
                record: json!({
                    "id": 300,
                    "kind": "pi.agent",
                    "scope": { "kind": "conversation", "conversationId": 1 },
                    "history": "rewindable",
                    "fork": "asOf",
                }),
                content: pi_durable::DocumentContent::Base {
                    version: 1,
                    value: json!({ "modelTools": { "remove": [], "add": ["read"] } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let script = FauxScript::new()
        .with_tool_call("bash", json!({ "command": "echo side-effect" }))
        .with_text("after the unoffered call");
    let provider = FauxProvider::new(script);
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::from(read_tool())),
        clock: Arc::new(TickingClock),
        generation_hooks: None,
    };
    let outcome = HarnessTurnDriver::new(session.clone(), runtime)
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
        .expect("unoffered 调用也是一次错误结果，run 不崩");
    assert_eq!(outcome.tool_calls.len(), 1);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = scan_entries(&storage);
    let call_id = tool_call_id_of(&entries);
    let tasks = scan_pi_tool(&storage);
    let record = tasks
        .iter()
        .find(|task| task["input"]["callId"].as_str() == Some(call_id.as_str()))
        .expect("unoffered 调用同样有 pi.tool 任务");
    assert_eq!(
        record["input"]["unoffered"], json!(true),
        "unoffered 标进任务 input"
    );
    assert_eq!(record["state"]["status"].as_str(), Some("terminal"));
    let entry_id = record["state"]["outcome"]["result"]["entryId"].as_i64().unwrap();
    let result = entries
        .iter()
        .find(|entry| entry["id"].as_i64() == Some(entry_id))
        .unwrap();
    assert_eq!(result["model"][0]["isError"], json!(true));
    let text = result["model"][0]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("not offered"),
        "tool_unavailable 的文案：{text}"
    );
    // 诊断 code 在 data.diagnostics。
    assert_eq!(
        result["data"]["diagnostics"][0]["code"].as_str(),
        Some("tool_unavailable")
    );
}
