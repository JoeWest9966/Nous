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
use pi_durable::{Cursor, ScanOrder, Storage, StorageWrite, TaskQuery};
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
