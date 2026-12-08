//! B5 #142：工具任务的每调用执行环境（`HarnessOptions.env`）。
//!
//! 两条判据：
//! 1. 两个会话不同 `cwd`：同一工具在各自的目录里读写（写进 A 的文件，B 读不到）。
//! 2. `env` 抛错 → 这次调用是**错误结果**（模型收到），run 不崩。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use nous_env::ExecutionEnv;
use nous_sessions::turn::{
    CallMaterials, HarnessTurnDriver, ToolCallEnv, TurnDriver, TurnRequest, TurnRuntime,
};
use nous_tools::tools::tool_context::ExecutionToolContext;
use nous_tools::EnvBridge;
use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::tool::{AgentTool, AgentToolResult};
use pi_ai::Context;
use pi_durable::actor::Actor;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::StorageWrite;
use serde_json::json;
use tokio_util::sync::CancellationToken;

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

/// 每会话一个目录 + 一组绑定到该目录的真工具（read / write）。`fail = true` 时模拟 env 抛错。
struct PerConversationMaterials {
    base: PathBuf,
    fail: bool,
}

#[async_trait::async_trait]
impl CallMaterials for PerConversationMaterials {
    async fn build(
        &self,
        conversation: i64,
        _cwd: Option<&str>,
    ) -> Result<Option<ToolCallEnv>, String> {
        if self.fail {
            return Err("环境构建失败（判据注入）".to_string());
        }
        let dir = self.base.join(format!("session-{conversation}"));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let env: Arc<dyn ExecutionEnv> = Arc::new(nous_env_local::LocalExecutionEnv::new(dir));
        let bridge = Arc::new(EnvBridge::new(env.clone()));
        let tool_ctx = ExecutionToolContext::new(bridge.clone(), Some(bridge.clone()));
        let mut tools: BTreeMap<String, Arc<dyn AgentTool>> = BTreeMap::new();
        tools.insert("read".into(), nous_tools::tools::create_read_tool(&tool_ctx, None));
        tools.insert("write".into(), nous_tools::tools::create_write_tool(&tool_ctx));
        tools.insert("bash".into(), nous_tools::tools::create_bash_tool(&tool_ctx, None));
        Ok(Some(ToolCallEnv { env, tools }))
    }
}

async fn run_tool(
    tool: Arc<dyn AgentTool>,
    args: serde_json::Value,
) -> Result<AgentToolResult, pi_ai::tool::AgentError> {
    tool.execute("t", args, CancellationToken::new(), Arc::new(|_| {}))
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn same_tool_sees_different_directories_per_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let materials = PerConversationMaterials {
        base: dir.path().to_path_buf(),
        fail: false,
    };

    // 会话 1：写一个文件到自己的目录。
    let setup1 = materials.build(1, None).await.unwrap().unwrap();
    run_tool(
        setup1.tools.get("write").unwrap().clone(),
        json!({ "path": "note.txt", "content": "hello from 1" }),
    )
    .await
    .unwrap();

    // 同一套「工具工厂」给会话 2 的是另一个目录：同一路径读不到会话 1 的文件。
    let setup2 = materials.build(2, None).await.unwrap().unwrap();
    let cross = run_tool(
        setup2.tools.get("read").unwrap().clone(),
        json!({ "path": "note.txt" }),
    )
    .await;
    assert!(cross.is_err(), "会话 2 不该读到会话 1 目录里的文件");

    // 会话 1 自己读得到。
    let own = run_tool(
        setup1.tools.get("read").unwrap().clone(),
        json!({ "path": "note.txt" }),
    )
    .await
    .unwrap();
    let text = format!("{:?}", own.content);
    assert!(text.contains("hello from 1"), "会话 1 应读到自己写的内容：{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn env_error_becomes_an_error_result_and_the_run_finishes() {
    let path = std::env::temp_dir().join(format!(
        "nous-sessions-env-error-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!("please read"),
            request_id: Some("req-env-error".into()),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap();

    // 模型先调一次工具（env 会抛错），再给一句收尾文本。
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_tool_call("read", json!({ "path": "note.txt" }))
            .with_text("done"),
    );
    let runtime = TurnRuntime {
        providers: provider.clone(),
        tools: Arc::new(nous_sessions::turn::ToolSet::new()),
        clock: Arc::new(TickingClock),
      generation_hooks: None,
    };
    let materials: Arc<dyn CallMaterials> = Arc::new(PerConversationMaterials {
        base: std::env::temp_dir(),
        fail: true,
    });
    let driver = HarnessTurnDriver::new(session.clone(), runtime).with_materials(materials);
    let outcome = driver
        .run(TurnRequest {
            conversation: 1,
            submission: submitted.submission_id,
            entry_id: 200,
            live: 100,
            model: provider.default_model().clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("env 抛错不该让 run 崩；应落成错误结果后继续");

    // run 完成了（走到了收尾文本），并且工具调用确实发生过（循环没被 `?` 打断）。
    assert_eq!(outcome.terminal, pi_durable::types::TerminalReason::Done);
    assert_eq!(outcome.tool_calls.len(), 1, "工具调用应被记录");
}

#[tokio::test(flavor = "multi_thread")]
async fn bash_tool_runs_over_the_local_environment() {
    let dir = tempfile::tempdir().unwrap();
    let materials = PerConversationMaterials {
        base: dir.path().to_path_buf(),
        fail: false,
    };
    let setup = materials.build(7, None).await.unwrap().unwrap();
    let result = run_tool(
        setup.tools.get("bash").unwrap().clone(),
        json!({ "command": "printf hello-env" }),
    )
    .await
    .unwrap();
    let text = format!("{:?}", result.content);
    assert!(text.contains("hello-env"), "bash 应在本地环境里跑出输出：{text}");
    // 会话目录真的被建出来了（env 的 cwd 就是它）。
    assert!(dir.path().join("session-7").is_dir());
}
