//! 票 #141（B4）的判据：工具管道的**嵌套调用那一层**（`executeTool()` / `NestedCallDoc` /
//! `pi.live.nestedTools`）。
//!
//! 票面判据（第三条）拆成四件事，逐条断言：
//!
//! 1. 嵌套调用的结果落调用方的 `NestedCallDoc`（`{kind:"nested", taskId, result}`）；
//! 2. **不追加 entry**（转录里只有调用方那一条 `pi.tool-result`）；
//! 3. `pi.live.nestedTools` 槽位正确（`callId` = `<父 callId>/<key>`、父先于子、任务 id 递增、
//!    结算后 `done` + `summary`，调用方结算时整段删掉）；
//! 4. 崩溃后按 key 重连（同一 storage 上丢掉内存态再开，子任务不被重建）。
//!
//! 调度器是串行的，所以「等嵌套调用」= park 在 `{kind:"wait", on:[子任务]}` 上（B3 的 wait 语义），
//! 醒来带同一个 key 再问一次。这正是生产 `ToolBackend` 适配器该做的事。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_durable::harness::agent::{self, AgentState, ModelToolsFilter};
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::registry::{Callers, ExtensionSpec, Registry, ToolDecl};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::tool::{
    self, check_nested_key, drive_to_stable, outcome_of, start, NestedCallOptions, NestedCalls,
    ToolBackend, ToolCallSpec, ToolExecutionResult, ToolRun, ToolRunRequest,
};
use pi_durable::tasks::{Scheduler, TaskStatus};
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-b4-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
}

const CONVERSATION: i64 = 2;
const LIVE_ID: i64 = 100;

/// 建会话 + 一份在世 `pi.live`（嵌套调用的槽要写进它）。
async fn scene(session: &Session) {
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": CONVERSATION })),
                StorageWrite::DocumentCreate {
                    id: LIVE_ID,
                    record: pi_durable::harness::generation::live_record(LIVE_ID, CONVERSATION),
                    content: DocumentContent::Base {
                        version: 0,
                        value: json!({}),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .expect("建会话 + pi.live");
}

// ── 假后端：脚本按 execute 次数依次消费 ──────────────────────────────────────

// 判据夹具：`ToolExecutionResult` 比别的变体大得多，装箱只会把每个调用点写脏。
#[allow(clippy::large_enum_variant)]
enum Step {
    Result(ToolExecutionResult),
    /// 起一次嵌套调用并 park 等它；唤醒后读调用方文档里的结果，把它当自己的结果交回。
    NestedThenWait {
        name: String,
        arguments: Value,
        key: String,
    },
    /// 直接读调用方文档里某个 key 的结果（不新建、不等），把 isError / 首个诊断码写进结果。
    ReadNested { key: String },
    /// 起一次嵌套调用（不 park），立刻交回自己的结果 —— 调用方会在子调用还活着时结算。
    NestedThenSettle {
        name: String,
        arguments: Value,
        key: String,
    },
}

#[derive(Clone, Default)]
struct Calls {
    requests: Vec<ToolRunRequest>,
    /// 每次 `execute_tool()` 拿到的任务 id（按调用序）。
    nested_tasks: Vec<i64>,
    /// 每次 `execute_tool()` 拿到的 callId。
    nested_call_ids: Vec<String>,
}

struct FakeTool {
    replay: Replay,
    callable: Option<Vec<ToolDecl>>,
    steps: Mutex<VecDeque<Step>>,
    calls: Mutex<Calls>,
}

impl FakeTool {
    fn new(replay: Replay, callable: Option<Vec<ToolDecl>>, steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            replay,
            callable,
            steps: Mutex::new(steps.into()),
            calls: Mutex::new(Calls::default()),
        })
    }

    fn calls(&self) -> Calls {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ToolBackend for FakeTool {
    fn replay(&self, _tool: &str) -> Replay {
        self.replay
    }

    fn callable(&self, _conversation: i64) -> Option<Vec<ToolDecl>> {
        self.callable.clone()
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        self.calls.lock().unwrap().requests.push(request.clone());
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "script exhausted".to_string())?;
        match step {
            Step::Result(result) => Ok(ToolRun::Result(result)),
            Step::ReadNested { key } => {
                let nested: &dyn NestedCalls = request
                    .nested
                    .as_deref()
                    .expect("嵌套调用入口（后端给了 agent.callable）");
                let result = nested
                    .result(&key)
                    .await
                    .expect("读嵌套结果")
                    .expect("终态子调用一定有结果（存储的或合成的）");
                let code = result
                    .diagnostics
                    .first()
                    .and_then(|diagnostic| diagnostic.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                Ok(ToolRun::Result(ToolExecutionResult::text(format!(
                    "isError={} code={code}",
                    result.is_error
                ))))
            }
            Step::NestedThenSettle {
                name,
                arguments,
                key,
            } => {
                let nested: &dyn NestedCalls = request
                    .nested
                    .as_deref()
                    .expect("嵌套调用入口（后端给了 agent.callable）");
                let call = nested
                    .execute_tool(
                        &name,
                        arguments,
                        NestedCallOptions {
                            key: Some(key),
                            wait: false,
                            progress: true,
                        },
                    )
                    .await
                    .expect("起嵌套调用");
                let mut calls = self.calls.lock().unwrap();
                calls.nested_tasks.push(call.task_id);
                calls.nested_call_ids.push(call.call_id.clone());
                Ok(ToolRun::Result(ToolExecutionResult::text("spawned")))
            }
            Step::NestedThenWait {
                name,
                arguments,
                key,
            } => {
                let nested: &dyn NestedCalls = request
                    .nested
                    .as_deref()
                    .expect("嵌套调用入口（后端给了 agent.callable）");
                if request.wake.is_none() {
                    let call = nested
                        .execute_tool(
                            &name,
                            arguments,
                            NestedCallOptions {
                                key: Some(key),
                                wait: false,
                                progress: true,
                            },
                        )
                        .await
                        .expect("起嵌套调用");
                    assert!(call.settled.is_none(), "刚起的嵌套调用还没结算");
                    let mut calls = self.calls.lock().unwrap();
                    calls.nested_tasks.push(call.task_id);
                    calls.nested_call_ids.push(call.call_id.clone());
                    Ok(ToolRun::Park {
                        park: json!({
                            "kind": "wait",
                            "on": [call.task_id],
                            "policy": "any",
                        }),
                        details: None,
                        diagnostics: None,
                    })
                } else {
                    // 醒来：按 key 读已落库的结果（重放不重建子任务）。
                    let result = nested
                        .result(&key)
                        .await
                        .expect("读嵌套结果")
                        .expect("子调用已结算");
                    Ok(ToolRun::Result(
                        ToolExecutionResult::text(format!(
                            "inner said: {}",
                            result
                                .structured_output
                                .as_ref()
                                .map(|value| value.to_string())
                                .unwrap_or_default()
                        ))
                        .with_structured_output(json!({ "inner": result.structured_output })),
                    ))
                }
            }
        }
    }
}

// ── 装配 ──────────────────────────────────────────────────────────────────

async fn open(path: &Path, clock: Arc<dyn Clock>, backend: Arc<FakeTool>) -> (Arc<Session>, Arc<Scheduler>) {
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

async fn live_value(session: &Session) -> Value {
    session
        .snapshot(LIVE_ID)
        .await
        .expect("读 pi.live")
        .expect("pi.live 在库里")
        .value
}

fn nested_callable(names: &[&str]) -> Option<Vec<ToolDecl>> {
    Some(names.iter().map(|name| ToolDecl::new(*name)).collect())
}

// ── 判据：结果落文档、无新 entry、槽位正确 ────────────────────────────────────

#[tokio::test]
async fn b4_nested_call_writes_the_doc_and_no_entry_and_keeps_slots_in_order() {
    let path = temp_db("doc");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        nested_callable(&["inner"]),
        vec![
            Step::NestedThenWait {
                name: "inner".to_string(),
                arguments: json!({ "topic": "x" }),
                key: "a".to_string(),
            },
            Step::Result(ToolExecutionResult::text("inner answer")),
            Step::NestedThenWait {
                name: "inner".to_string(),
                arguments: json!({ "topic": "x" }),
                key: "a".to_string(),
            },
        ],
    );
    let (session, scheduler) = open(&path, clock.clone(), backend.clone()).await;
    scene(&session).await;

    let parent = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("research", json!({ "q": "x" }), "call-outer"),
    )
    .await
    .expect("建调用方任务");

    // 第一跑：起嵌套调用 → park 在 wait.on 上。
    let record = drive_to_stable(&scheduler, parent, clock.clone()).await.unwrap();
    assert_eq!(pi_durable::tasks::status(&record).unwrap(), TaskStatus::Waiting);
    let calls = backend.calls();
    assert_eq!(calls.nested_tasks.len(), 1, "起了一次嵌套调用");
    let child = calls.nested_tasks[0];
    assert!(child > parent, "子任务 id 在父之后（创建序 = id 递增）");
    assert_eq!(
        calls.nested_call_ids[0], "call-outer/a",
        "callId = <父 callId>/<key>"
    );

    // 槽：父先于子，字段齐全，状态 pending → running。
    let live = live_value(&session).await;
    let slots = live["nestedTools"].as_array().expect("nestedTools 槽位");
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["callId"], json!("call-outer/a"));
    assert_eq!(slots[0]["parentCallId"], json!("call-outer"));
    assert_eq!(slots[0]["parentTaskId"], json!(parent));
    assert_eq!(slots[0]["taskId"], json!(child));
    assert_eq!(slots[0]["name"], json!("inner"));
    assert_eq!(slots[0]["arguments"], json!({ "topic": "x" }));
    assert_eq!(slots[0]["status"], json!("pending"));

    // 跑子调用：它自己的 `pi.tool-result` **不落 entry**，结果写进调用方文档。
    let child_record = drive_to_stable(&scheduler, child, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&child_record).unwrap(),
        TaskStatus::Terminal
    );
    let child_outcome = outcome_of(&child_record);
    assert_eq!(
        child_outcome.outcome["result"],
        json!({ "kind": "nested" }),
        "嵌套调用的回执恒为 {{kind:nested}}"
    );
    assert!(child_outcome.entry_id.is_none(), "嵌套调用没有结果 entry");

    let live = live_value(&session).await;
    let slots = live["nestedTools"].as_array().expect("槽还在");
    assert_eq!(slots[0]["status"], json!("done"), "子调用结算：槽 done");
    assert_eq!(slots[0]["summary"]["isError"], json!(false));
    assert!(slots[0]["summary"]["durationMs"].is_number());

    // 调用方文档：`{kind:"nested", taskId, result}`，结果给程序读（没有 output）。
    let member = pi_durable::session::commands::task_document(
        &session,
        parent,
        tool::NESTED_CALL_DOC_KIND,
        "a",
    )
    .await
    .expect("读成员文档")
    .expect("成员文档存在");
    assert_eq!(member.value["kind"], json!("nested"));
    assert_eq!(member.value["taskId"], json!(child));
    assert_eq!(member.value["result"]["taskId"], json!(child));
    assert_eq!(member.value["result"]["isError"], json!(false));
    assert_eq!(
        member.value["result"]["structuredOutput"],
        json!("inner answer"),
        "schema-less 工具的输出收成字符串给程序读"
    );
    assert!(member.value["result"].get("output").is_none(), "结果里没有 output");
    assert!(member.value["result"]["diagnostics"].is_array());

    // 唤醒调用方：它按 key 读到结果，终态。（`waiting` 不会被 `drive_to_stable` 主动跑 ——
    // 唤醒是调度器的事，这里用 `wait_for_task` 走真实的等待语义。）
    let parent_done = scheduler.wait_for_task(parent).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parent_done).unwrap(),
        TaskStatus::Terminal
    );
    let parent_outcome = outcome_of(&parent_done);
    assert!(parent_outcome.entry_id.is_some(), "调用方自己仍有一条结果 entry");

    // 转录：只有调用方那一条 `pi.tool-result`（嵌套调用不追加 entry）。
    let entries =
        pi_durable::session::transcript::entries_in(&session, CONVERSATION, 100).await.unwrap();
    assert_eq!(entries.len(), 1, "嵌套调用不追加 entry：{entries:?}");
    assert_eq!(entries[0].kind, "pi.tool-result");
    assert_eq!(
        entries[0].model.as_ref().and_then(|model| model[0].get("toolCallId")),
        Some(&json!("call-outer")),
        "转录里只有调用方那次调用"
    );

    // 调用方结算：它名下的嵌套槽整段删掉（结果本身随调用方任务域退役）。
    let live = live_value(&session).await;
    assert!(
        live.get("nestedTools").is_none(),
        "调用方终态后不再有这一轮的嵌套槽：{live}"
    );
}

// ── 判据：崩溃后按 key 重连（不重建子任务） ──────────────────────────────────

#[tokio::test]
async fn b4_a_crash_reconnects_nested_calls_by_key() {
    let path = temp_db("restart");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        nested_callable(&["inner"]),
        vec![
            Step::NestedThenWait {
                name: "inner".to_string(),
                arguments: json!({ "topic": "x" }),
                key: "a".to_string(),
            },
            Step::Result(ToolExecutionResult::text("inner answer")),
            Step::NestedThenWait {
                name: "inner".to_string(),
                arguments: json!({ "topic": "x" }),
                key: "a".to_string(),
            },
        ],
    );
    let (session, scheduler) = open(&path, clock.clone(), backend.clone()).await;
    scene(&session).await;
    let parent = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("research", json!({}), "call-outer"),
    )
    .await
    .unwrap();
    drive_to_stable(&scheduler, parent, clock.clone()).await.unwrap();
    let child = backend.calls().nested_tasks[0];

    // kill -9：丢掉内存态（不 close），同一 storage 重开。
    drop(scheduler);
    drop(session);
    let (session2, scheduler2) = open(&path, clock.clone(), backend.clone()).await;
    let before = scheduler2.inspect().await.unwrap();
    assert_eq!(before.len(), 2, "重开后只剩调用方 + 那一个嵌套任务：{before:?}");
    assert!(before.iter().any(|task| task.id == parent));
    assert!(before.iter().any(|task| task.id == child));

    // 重开后续跑：子调用跑完、调用方醒来按 key 读到同一份结果。
    scheduler2.drive().await.unwrap();
    let parent_record = scheduler2.host().load(parent).await.unwrap().unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parent_record).unwrap(),
        TaskStatus::Terminal
    );

    let calls = backend.calls();
    assert_eq!(
        calls.nested_tasks.len(),
        1,
        "重放同一个 key 不新建子任务（只在第一跑那次记了 id）"
    );
    assert_eq!(calls.nested_tasks[0], child);
    let live_tasks = scheduler2.inspect().await.unwrap();
    assert!(live_tasks.is_empty(), "全部终态：{live_tasks:?}");

    // 调用方一终态，它的任务域文档（`NestedCallDoc`）就退役了（spec §7.3：结果只活到调用方
    // 结算为止）。所以上面那次读是唯一一次能读到 result 的机会。
    assert!(
        pi_durable::session::commands::task_document(
            &session2,
            parent,
            tool::NESTED_CALL_DOC_KIND,
            "a",
        )
        .await
        .unwrap()
        .is_none(),
        "调用方终态后成员文档退役"
    );
}

// ── 判据：key 规则 / 不可用的工具结算成错误结果 ──────────────────────────────

#[tokio::test]
async fn b4_nested_calls_reject_bad_keys_and_settle_unavailable_tools_as_errors() {
    // key 规则（spec §7.3）：非空、不含 `/`、不是 `__proto__`、不是正整数。
    for bad in ["", "a/b", "__proto__", "1", "42"] {
        assert!(
            check_nested_key(bad).is_err(),
            "key {bad:?} 应该被拒"
        );
    }
    assert!(check_nested_key("a").is_ok());
    assert!(check_nested_key("topic-1").is_ok());
    // 「正整数」逐字对齐上游 `/^[1-9][0-9]*$/`：`0` 与带前导零的不是正整数。
    assert!(check_nested_key("0").is_ok());
    assert!(check_nested_key("007").is_ok());

    // `callers:["model"]`（不在 agent.callable 里）的工具：任务照样建，结算成
    // `tool_unavailable` 的**嵌套错误结果**（不是宿主异常）。
    let path = temp_db("unavailable");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        nested_callable(&["inner"]),
        vec![
            Step::NestedThenWait {
                name: "codemode".to_string(),
                arguments: json!({}),
                key: "a".to_string(),
            },
            Step::NestedThenWait {
                name: "codemode".to_string(),
                arguments: json!({}),
                key: "a".to_string(),
            },
        ],
    );
    let (session, scheduler) = open(&path, clock.clone(), backend.clone()).await;
    scene(&session).await;
    let parent = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("research", json!({}), "call-outer"),
    )
    .await
    .unwrap();
    drive_to_stable(&scheduler, parent, clock.clone()).await.unwrap();
    let child = backend.calls().nested_tasks[0];
    drive_to_stable(&scheduler, child, clock.clone()).await.unwrap();

    let member = pi_durable::session::commands::task_document(
        &session,
        parent,
        tool::NESTED_CALL_DOC_KIND,
        "a",
    )
    .await
    .unwrap()
    .expect("成员文档");
    assert_eq!(member.value["result"]["isError"], json!(true));
    let codes: Vec<&str> = member.value["result"]["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter_map(|diagnostic| diagnostic.get("code").and_then(Value::as_str))
        .collect();
    assert_eq!(codes, vec!["tool_unavailable"]);

    // 唤醒调用方：它拿到的是那个错误结果（不是 panic，也不是「没结果」）。
    let parent_done = scheduler.wait_for_task(parent).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parent_done).unwrap(),
        TaskStatus::Terminal
    );
}

/// `executeTool()` 的缺省 key 是这次 invocation 里的位置（`1`, `2`, ...）；唤醒后必须显式。
#[tokio::test]
async fn b4_positional_keys_and_the_wake_rule() {
    let path = temp_db("keys");
    let clock = Arc::new(ManualClock::new(1_000));
    // 第一次跑用缺省 key（None）；醒来那次也要求显式 —— 这里让工具直接撞上那条错。
    struct KeyProbe;
    #[async_trait]
    impl ToolBackend for KeyProbe {
        fn replay(&self, _tool: &str) -> Replay {
            Replay::Safe
        }
        fn callable(&self, _conversation: i64) -> Option<Vec<ToolDecl>> {
            nested_callable(&["inner"])
        }
        async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
            // 只有外层工具会嵌套；子工具直接交结果（否则会无限嵌套下去 —— 语义允许，
            // 但这条判据不测那个）。
            if request.tool != "outer" {
                return Ok(ToolRun::Result(ToolExecutionResult::text("inner")));
            }
            let nested = request.nested.as_deref().expect("嵌套入口");
            if request.wake.is_none() {
                let call = nested
                    .execute_tool("inner", json!({}), NestedCallOptions::default())
                    .await
                    .expect("位置 key");
                assert_eq!(call.key, "1", "缺省 key = 位置");
                assert_eq!(call.call_id, format!("{}/1", request.call_id));
                return Ok(ToolRun::Park {
                    park: json!({ "kind": "wait", "on": [call.task_id], "policy": "any" }),
                    details: None,
                    diagnostics: None,
                });
            }
            let error = nested
                .execute_tool("inner", json!({}), NestedCallOptions::default())
                .await
                .expect_err("唤醒后的缺省 key 必须被拒");
            assert!(error.contains("explicit key"), "{error}");
            Ok(ToolRun::Result(ToolExecutionResult::text("ok")))
        }
    }
    let session = Arc::new(Session::open(&path).expect("打开库"));
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock.clone(),
        tool::tool_registry(
            Arc::new(KeyProbe) as Arc<dyn ToolBackend>,
            Arc::new(pi_durable::tasks::NoToolHooks),
        ),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .unwrap();
    scene(&session).await;
    let parent = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("outer", json!({}), "call-outer"),
    )
    .await
    .unwrap();
    drive_to_stable(&scheduler, parent, clock.clone()).await.unwrap();
    let member = pi_durable::session::commands::task_document(
        &session,
        parent,
        tool::NESTED_CALL_DOC_KIND,
        "1",
    )
    .await
    .unwrap()
    .expect("位置 key 的成员文档");
    let child = member.value["taskId"].as_i64().unwrap();
    drive_to_stable(&scheduler, child, clock.clone()).await.unwrap();
    let parent_done = scheduler.wait_for_task(parent).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parent_done).unwrap(),
        TaskStatus::Terminal
    );
}

// ── 判据 1+2：callers / modelTools 分出「模型看得见」与「工具调得到」 ──────────

/// `callers:["tools"]` 的工具（MCP 类）不出现在模型工具表里，却被**另一个工具**调得到；
/// `modelTools` 把模型面收窄到子集，工具之间的解析面一个都不少。
///
/// 这条把两层判据接起来：上半是 `conversation.agent()` 的三张表，下半是把 `agent.callable`
/// 当作后端的解析面（生产 `ToolBackend::callable` 就是它）真的跑一次嵌套调用。
#[tokio::test]
async fn b4_tools_only_tools_are_callable_by_tools_but_never_offered_to_the_model() {
    let registry = Registry::new(pi_durable::harness::registry::builtin_tasks());
    registry
        .install(
            ExtensionSpec::new("core")
                .with_tool(ToolDecl::new("read"))
                .with_tool(ToolDecl::new("bash"))
                .with_tool(
                    ToolDecl::new("mcp__github__search").with_callers(Callers::tools_only()),
                ),
        )
        .expect("install core");
    let snapshot = registry.snapshot();
    let state = AgentState {
        tools: None,
        model_tools: Some(ModelToolsFilter::Array(vec!["read".into()])),
        instructions: None,
    };
    let agent = agent::resolve(&state, &snapshot, &["core".to_string()]);
    assert_eq!(agent.tools_names(), vec!["read"], "模型只见 modelTools 选中的子集");
    assert!(
        !agent.offers("mcp__github__search"),
        "`callers:[\"tools\"]` 永不直接给模型"
    );
    assert!(!agent.offers("bash"), "modelTools 收窄掉了 bash");
    assert_eq!(
        agent.callable_names(),
        vec!["read", "bash", "mcp__github__search"],
        "工具之间的解析面不受 modelTools 影响"
    );

    let path = temp_db("callers");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        Some(agent.callable.clone()),
        vec![
            Step::NestedThenWait {
                name: "mcp__github__search".to_string(),
                arguments: json!({ "q": "nous" }),
                key: "a".to_string(),
            },
            Step::Result(ToolExecutionResult::text("found it")),
            Step::NestedThenWait {
                name: "mcp__github__search".to_string(),
                arguments: json!({ "q": "nous" }),
                key: "a".to_string(),
            },
        ],
    );
    let (session, scheduler) = open(&path, clock.clone(), backend.clone()).await;
    scene(&session).await;
    let parent = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("bash", json!({}), "call-outer"),
    )
    .await
    .expect("建调用方任务");
    drive_to_stable(&scheduler, parent, clock.clone()).await.unwrap();
    let calls = backend.calls();
    assert_eq!(calls.nested_call_ids, vec!["call-outer/a".to_string()]);
    let child = calls.nested_tasks[0];

    drive_to_stable(&scheduler, child, clock.clone()).await.unwrap();
    let child_request = backend
        .calls()
        .requests
        .iter()
        .find(|request| request.tool == "mcp__github__search")
        .cloned()
        .expect("嵌套调用跑的是那个 tools-only 工具");
    assert_eq!(
        child_request.arguments,
        json!({ "q": "nous" }),
        "嵌套调用拿到调用方给的参数"
    );

    let parent_done = scheduler.wait_for_task(parent).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parent_done).unwrap(),
        TaskStatus::Terminal
    );
    // 调用方把子工具的结果写进了自己的结果；子调用自己没有 entry。
    let entries =
        pi_durable::session::transcript::entries_in(&session, CONVERSATION, 100).await.unwrap();
    let text: String = entries
        .iter()
        .flat_map(|entry| entry.model.clone().unwrap_or_default())
        .filter_map(|block| block.get("content").and_then(Value::as_array).cloned())
        .flatten()
        .filter_map(|block| block.get("text").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert!(text.contains("found it"), "调用方的结果里有子工具的输出：{text}");
}

// ── 判据 3：槽位按创建序、父先于子、任务 id 递增、传递删除 ────────────────────

#[tokio::test]
async fn b4_nested_slots_keep_creation_order_and_go_with_the_caller() {
    let path = temp_db("slots");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        nested_callable(&["mid", "inner"]),
        vec![
            // outer 起 mid 并 park 等它
            Step::NestedThenWait {
                name: "mid".to_string(),
                arguments: json!({}),
                key: "a".to_string(),
            },
            // mid 起 inner 并 park 等它
            Step::NestedThenWait {
                name: "inner".to_string(),
                arguments: json!({}),
                key: "b".to_string(),
            },
            // inner 交结果
            Step::Result(ToolExecutionResult::text("deep")),
            // mid 醒来读结果
            Step::NestedThenWait {
                name: "inner".to_string(),
                arguments: json!({}),
                key: "b".to_string(),
            },
            // outer 醒来读结果
            Step::NestedThenWait {
                name: "mid".to_string(),
                arguments: json!({}),
                key: "a".to_string(),
            },
        ],
    );
    let (session, scheduler) = open(&path, clock.clone(), backend.clone()).await;
    scene(&session).await;
    let outer = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("outer", json!({}), "call-outer"),
    )
    .await
    .expect("建调用方任务");
    drive_to_stable(&scheduler, outer, clock.clone()).await.unwrap();
    let mid = backend.calls().nested_tasks[0];
    drive_to_stable(&scheduler, mid, clock.clone()).await.unwrap();
    let inner = backend.calls().nested_tasks[1];

    // 创建序 = 任务 id 递增；父先于子；callId 是 `<父 callId>/<key>` 链。
    assert!(mid > outer && inner > mid, "outer={outer} mid={mid} inner={inner}");
    let live = live_value(&session).await;
    let slots = live["nestedTools"].as_array().expect("nestedTools 槽位");
    assert_eq!(slots.len(), 2, "两层嵌套各一个槽：{live}");
    assert_eq!(slots[0]["callId"], json!("call-outer/a"));
    assert_eq!(slots[1]["callId"], json!("call-outer/a/b"), "孙辈的 callId 接在父后");
    assert_eq!(slots[0]["parentTaskId"], json!(outer));
    assert_eq!(slots[1]["parentTaskId"], json!(mid));
    assert_eq!(slots[0]["taskId"], json!(mid));
    assert_eq!(slots[1]["taskId"], json!(inner));
    // 父在等任务 → 它的槽是 `waiting`（spec §8.2）；子还没跑。
    assert_eq!(slots[0]["status"], json!("waiting"), "park 在等任务上的槽");
    assert_eq!(slots[1]["status"], json!("pending"));

    // 全部跑完：调用方终态的那次提交把它名下的槽传递删掉。
    scheduler.drive().await.unwrap();
    for id in [outer, mid, inner] {
        let record = scheduler.host().load(id).await.unwrap().expect("任务在");
        assert_eq!(
            pi_durable::tasks::status(&record).unwrap(),
            TaskStatus::Terminal,
            "任务 {id} 应该终态"
        );
    }
    let live = live_value(&session).await;
    assert!(
        live.get("nestedTools").is_none(),
        "调用方终态后不再有嵌套槽：{live}"
    );
}

// ── 判据：子调用 faulted / 孤儿 → 合成错误结果，不让调用方永远等 ──────────────

#[tokio::test]
async fn b4_a_faulted_nested_call_gets_a_synthesized_error_result() {
    let path = temp_db("faulted");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        nested_callable(&["inner"]),
        vec![Step::ReadNested {
            key: "a".to_string(),
        }],
    );
    let (session, scheduler) = open(&path, clock.clone(), backend.clone()).await;
    scene(&session).await;
    let parent = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("outer", json!({}), "call-outer"),
    )
    .await
    .expect("建调用方任务");

    // 模拟「子任务的终态提交没跑成」：一个已 faulted 的工具任务 + 它的成员文档。
    let child = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("inner", json!({}), "call-outer/a"),
    )
    .await
    .expect("建子任务");
    let record = scheduler.host().load(child).await.unwrap().expect("子任务在");
    let mut value = serde_json::to_value(&record).expect("record");
    value["state"] = json!({
        "status": "terminal",
        "outcome": { "status": "faulted", "error": { "message": "boom" } },
    });
    let outcome = session
        .commit(
            vec![
                StorageWrite::Task(value),
                StorageWrite::DocumentCreate {
                    id: LIVE_ID + 5_000,
                    record: json!({
                        "id": LIVE_ID + 5_000,
                        "kind": tool::NESTED_CALL_DOC_KIND,
                        "key": "a",
                        "scope": { "kind": "task", "taskId": parent },
                    }),
                    content: DocumentContent::Base {
                        version: 1,
                        value: json!({ "kind": "nested", "taskId": child }),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .expect("写 faulted 子任务 + 成员文档");
    assert!(
        outcome.refused.is_none(),
        "提交被拒：{:?}（拒绝走 `CommitOutcome::refused`，不是 Err）",
        outcome.refused
    );

    // 装配自检：成员文档在、子任务读到的是终态。
    assert!(
        session.snapshot(LIVE_ID + 5_000).await.unwrap().is_some(),
        "文档 {} 落库了",
        LIVE_ID + 5_000
    );
    let member = pi_durable::session::commands::task_document(
        &session,
        parent,
        tool::NESTED_CALL_DOC_KIND,
        "a",
    )
    .await
    .unwrap()
    .expect("成员文档在");
    assert_eq!(member.value["taskId"], json!(child));
    let stored = scheduler.host().load(child).await.unwrap().expect("子任务在");
    assert_eq!(
        pi_durable::tasks::status(&stored).unwrap(),
        TaskStatus::Terminal,
        "子任务落库后读到终态：{}",
        stored.state
    );

    let parent_done = drive_to_stable(&scheduler, parent, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parent_done).unwrap(),
        TaskStatus::Terminal,
        "调用方不该挂在一条不会落库的结果上"
    );
    let entries =
        pi_durable::session::transcript::entries_in(&session, CONVERSATION, 100).await.unwrap();
    let text: String = entries
        .iter()
        .flat_map(|entry| entry.model.clone().unwrap_or_default())
        .filter_map(|block| block.get("content").and_then(Value::as_array).cloned())
        .flatten()
        .filter_map(|block| block.get("text").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert!(
        text.contains("isError=true code=faulted"),
        "合成错误结果带 faulted 诊断：{text}"
    );
}

// ── 判据：调用方结算时名下的活嵌套调用先被 abort，不留下没人管的子任务 ────────

#[tokio::test]
async fn b4_a_caller_that_settles_aborts_the_nested_calls_it_leaves_behind() {
    let path = temp_db("abandon");
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeTool::new(
        Replay::Safe,
        nested_callable(&["inner"]),
        vec![Step::NestedThenSettle {
            name: "inner".to_string(),
            arguments: json!({}),
            key: "a".to_string(),
        }],
    );
    let (session, scheduler) = open(&path, clock.clone(), backend.clone()).await;
    scene(&session).await;
    let parent = start(
        &scheduler,
        CONVERSATION,
        &ToolCallSpec::new("outer", json!({}), "call-outer"),
    )
    .await
    .expect("建调用方任务");
    // 调用方立刻结算，子调用还活着 → 自有工作没排干，先 hold 在 `completing`。
    let held = drive_to_stable(&scheduler, parent, clock.clone()).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&held).unwrap(),
        TaskStatus::Completing,
        "有活着的子调用时调用方不能直接终态（spec §5.5 rule 4）"
    );
    let child = backend.calls().nested_tasks[0];

    scheduler.drive().await.unwrap();
    let child_record = scheduler.host().load(child).await.unwrap().expect("子任务在");
    assert_eq!(
        pi_durable::tasks::status(&child_record).unwrap(),
        TaskStatus::Terminal
    );
    assert_eq!(
        outcome_of(&child_record).outcome["status"],
        json!("aborted"),
        "调用方结算前把留下的嵌套调用标 abort、结算成 aborted"
    );
    assert_eq!(
        pi_durable::tasks::status(
            &scheduler.host().load(parent).await.unwrap().expect("调用方在")
        )
        .unwrap(),
        TaskStatus::Terminal,
        "子调用排干后调用方才终态"
    );
    let live = live_value(&session).await;
    assert!(live.get("nestedTools").is_none(), "{live}");
}
