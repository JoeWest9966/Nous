//! 票 #141（B4）在**会话层**的判据：`conversation.agent()` 的两张表 ——
//! 模型可见的 `tools` 与嵌套调用解析用的 `callable` —— 由存储选择（`pi.agent` 的
//! `tools` / `modelTools`）× 工具目录声明（`callers` / `deferred`）解出来。
//!
//! 这一层不跑一整轮：轮次驱动器（`turn.rs`）与 `pi.generation`（`generation_backend.rs`）
//! 都调 [`ToolSet::resolve`]，所以断言这里的三张表就等于断言「模型请求里有什么」。
//!
//! 判据：
//! 1. `callers: ["tools"]` 的工具不进模型工具表，进 `callable`；
//! 2. `modelTools` 收窄模型面，工具间调用不受限；
//! 3. `deferred` 的工具装载前不给模型、随时可被工具调；
//! 4. 模型可见声明只有 pi-ai `Tool` 的字段（应用元数据不进转录）。

use std::sync::Arc;

use async_trait::async_trait;
use pi_ai::tool::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use pi_ai::Tool;
use pi_durable::harness::agent::AgentState;
use pi_durable::harness::registry::{Callers, ToolDecl};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::StorageWrite;
use nous_sessions::turn::ToolSet;
use serde_json::json;
use tokio_util::sync::CancellationToken;

struct StubTool {
    schema: Tool,
}

impl StubTool {
    fn stub(name: &str) -> Arc<dyn AgentTool> {
        Arc::new(Self {
            schema: Tool {
                name: name.to_string(),
                description: format!("{name} tool"),
                parameters: pi_ai::types::Schema::new(json!({ "type": "object" })),
                constrained_sampling: None,
            },
        })
    }
}

#[async_trait]
impl AgentTool for StubTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        &self.schema.name
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        Ok(AgentToolResult::text("ok"))
    }
}

fn catalog() -> ToolSet {
    let mut set = ToolSet::new();
    set.insert("read", StubTool::stub("read"));
    set.insert("bash", StubTool::stub("bash"));
    set.insert_declared(
        "mcp__github__search",
        StubTool::stub("mcp__github__search"),
        ToolDecl::new("mcp__github__search").with_callers(Callers::tools_only()),
    );
    set.insert_declared(
        "browser_open",
        StubTool::stub("browser_open"),
        ToolDecl::new("browser_open").with_deferred(true),
    );
    set
}

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-b4-sessions-{tag}-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

/// 判据 1 + 2 + 3：三张表各自的边界。
#[test]
fn b4_tools_callable_and_deferred_are_three_different_tables() {
    let set = catalog();
    let agent = set.resolve(&AgentState::default());
    assert_eq!(
        agent.tools_names(),
        vec!["bash", "read"],
        "deferred 与 tools-only 都不给模型"
    );
    assert_eq!(agent.deferred_names(), vec!["browser_open"]);
    assert_eq!(
        agent.callable_names(),
        vec!["bash", "browser_open", "mcp__github__search", "read"],
        "工具之间能调的工具不受 modelTools / deferred 限制"
    );

    // `modelTools` 只收窄模型面。
    let narrowed = set.resolve(&AgentState {
        tools: None,
        model_tools: Some(pi_durable::harness::agent::ModelToolsFilter::Array(vec![
            "read".into(),
        ])),
        instructions: None,
    });
    assert_eq!(narrowed.tools_names(), vec!["read"]);
    assert_eq!(
        narrowed.callable_names(),
        agent.callable_names(),
        "callable 一个都不少"
    );
    assert_eq!(narrowed.deferred_names(), vec!["browser_open"]);
}

/// 判据 4：模型可见的声明只有 pi-ai `Tool` 的字段。
#[test]
fn b4_model_declaration_carries_no_app_metadata() {
    let set = catalog();
    let state = AgentState::default();
    let agent = set.resolve(&state);
    let declarations: Vec<serde_json::Value> = agent
        .tools
        .iter()
        .map(|decl| {
            let schema = set.get(&decl.name).expect("目录里有实现").schema().clone();
            serde_json::to_value(pi_durable::harness::agent::to_tool_declaration(
                decl, &schema,
            ))
            .expect("序列化")
        })
        .collect();
    for declaration in &declarations {
        let keys: Vec<&str> = declaration
            .as_object()
            .expect("对象")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["name", "description", "parameters"]);
    }
}

/// `pi.agent` 的存储选择真的被读出来（不是调用方凭空传的）。
#[tokio::test]
async fn b4_agent_state_comes_from_the_pi_agent_document() {
    let path = temp_db("state");
    let session = Session::open(&path).expect("打开库");
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 3 })),
                StorageWrite::DocumentCreate {
                    id: 30,
                    record: json!({
                        "id": 30,
                        "kind": "pi.agent",
                        "scope": { "kind": "conversation", "conversationId": 3 },
                        "history": "rewindable",
                        "fork": "asOf",
                    }),
                    content: pi_durable::DocumentContent::Base {
                        version: 1,
                        value: json!({
                            "model": { "provider": "faux", "modelId": "x" },
                            "tools": { "remove": ["bash"] },
                            "modelTools": { "remove": [], "add": ["browser_open"] },
                        }),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .expect("写 pi.agent");

    let state = pi_durable::session::commands::agent_state(&session, 3)
        .await
        .expect("读 pi.agent");
    let set = catalog();
    let agent = set.resolve(&state);
    assert_eq!(
        agent.tools_names(),
        vec!["read", "browser_open"],
        "bash 被 tools.remove 去掉；装载的 deferred 按 add 顺序跟在后面"
    );
    assert_eq!(
        agent.callable_names(),
        vec!["browser_open", "mcp__github__search", "read"],
        "callable 跟随 tools（bash 不再启用），不受 modelTools 影响"
    );
    assert!(agent.deferred.is_empty(), "装载后不再 deferred");
    assert_eq!(
        set.callable_for(&state),
        agent.callable,
        "生产 ToolBackend::callable 就是拿这张表回答的"
    );
}
