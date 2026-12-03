//! 票 #152（D3）的判据：`pi.usage` 落文档域（spec §8.6）。
//!
//! - 记账点全部进**同一个 commit**（不是事后补账）：模型请求 / 工具结果 / 嵌套调用 / 压缩摘要；
//! - fork：子会话从零起算（`fork: initial`），父后续花费不泄漏；
//! - rewind：`history: rewindable` 使 as-of 读能把用量读回某点；
//! - DataManager 的 `/v1` 用量端点读数与文档一致（那边自己的测试文件对账）。
//!
//! 时间一律走 [`ManualClock`]；provider 用假 backend 报 usage。判据名带 `d3_` 前缀。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::commands::{fork, ForkRequest};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation::{
    self, GenerationBackend, GenerationInput, ToolExecution,
};
use pi_durable::{DocumentPoint, Storage, StorageWrite};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-d3-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

const CONVERSATION: i64 = 2;
const LIVE: i64 = 100;
const SUBMISSION: i64 = 200;
const ENTRY: i64 = 5;

// ── 假 backend（报 usage 的那种） ─────────────────────────────────────────

#[derive(Clone, Debug)]
enum Step {
    /// 一条带 usage 的文本回答。
    Text { text: String, usage: Value },
    /// 一条带 usage 的工具调用。
    Tools { calls: Vec<(String, Value)>, usage: Value },
}

struct ReportingBackend {
    script: Mutex<VecDeque<Step>>,
}

impl ReportingBackend {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(steps.into_iter().collect()),
        })
    }

    fn next(&self) -> Step {
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Text {
                text: "default".to_string(),
                usage: json!({ "input": 0, "output": 0, "totalTokens": 0, "cost": { "total": 0.0 } }),
            })
    }
}

#[async_trait::async_trait]
impl GenerationBackend for ReportingBackend {
    fn resolve_model(&self, _model: &Value) -> Option<Value> {
        Some(json!({ "provider": "fake", "modelId": "m" }))
    }

    async fn stream(
        &self,
        _model: &Value,
        _messages: Vec<Value>,
        _prefill: Option<String>,
    ) -> Result<Value, String> {
        Ok(match self.next() {
            Step::Text { text, usage } => json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": text }],
                "stopReason": "stop",
                "provider": "fake",
                "modelId": "m",
                "usage": usage,
            }),
            Step::Tools { calls, usage } => {
                let content: Vec<Value> = calls
                    .iter()
                    .enumerate()
                    .map(|(index, (name, arguments))| {
                        json!({
                            "type": "toolCall",
                            "id": format!("call-{index}"),
                            "name": name,
                            "arguments": arguments,
                        })
                    })
                    .collect();
                json!({
                    "role": "assistant",
                    "content": content,
                    "stopReason": "toolUse",
                    "provider": "fake",
                    "modelId": "m",
                    "usage": usage,
                })
            }
        })
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        Ok(json!({
            "role": "assistant", "content": [], "stopReason": "deferred",
            "deferred": { "pollAfterMs": 1 },
        }))
    }

    async fn execute_tool(&self, name: &str, _arguments: Value) -> ToolExecution {
        // 嵌套调用（subagent 等）也自报 usage：按工具名归进 tools 桶。
        ToolExecution::text(format!("result of {name}"))
            .with_usage(json!({
                "input": 7, "output": 3, "totalTokens": 10,
                "cost": { "total": 0.5 },
            }))
    }
}

// ── 夹具 ─────────────────────────────────────────────────────────────────

fn usage(input: i64, output: i64, cost: f64) -> Value {
    json!({
        "input": input, "output": output,
        "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": input + output,
        "cost": { "input": cost, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost },
    })
}

async fn seed_conversation(path: &Path, conversation: i64, entry: i64, submission: i64) {
    let session = Arc::new(Session::open(path).unwrap());
    let mut writes = vec![StorageWrite::Conversation(json!({ "id": conversation }))];
    writes.extend(input_writes(conversation, entry, submission));
    let committed = session
        .commit(writes, CommitOptions::default())
        .await
        .unwrap();
    assert!(committed.refused.is_none(), "seed 被拒：{:?}", committed.refused);
    let storage = Storage::open_read_only(path).unwrap();
    assert!(
        storage.submission(submission).unwrap().is_some(),
        "seed 后 submission {submission} 应在库里"
    );
}

/// 同会话的第二笔输入：conversation 行已经在，只追加 entry + submission。
async fn seed_input(path: &Path, conversation: i64, entry: i64, submission: i64) {
    let session = Arc::new(Session::open(path).unwrap());
    let committed = session
        .commit(
            input_writes(conversation, entry, submission),
            CommitOptions::default(),
        )
        .await
        .unwrap();
    assert!(
        committed.refused.is_none(),
        "第二笔输入被拒：{:?}",
        committed.refused
    );
}

fn input_writes(conversation: i64, entry: i64, submission: i64) -> Vec<StorageWrite> {
    vec![
        StorageWrite::Entry(json!({
            "id": entry,
            "conversationId": conversation,
            "kind": "pi.user",
            "model": [{ "role": "user", "content": "hello", "timestamp": 0 }],
        })),
        StorageWrite::Submission(json!({
            "id": submission,
            "conversationId": conversation,
            "type": "input",
            "status": "placed",
            "entry": entry,
        })),
    ]
}

/// 一次生成的输入。`entry_id` 是**调用方铸的答案 entry id**，必须未被占用（内核不另 mint，
/// 直接用它对那条 assistant entry 盖章）—— 所以不能填 `seed_input` 刚用掉的 id。
fn input_at(entry_id: i64, submission: i64, conversation: i64) -> GenerationInput {
    GenerationInput {
        conversation,
        live: LIVE,
        submission,
        inputs: Vec::new(),
        entry_id,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    }
}

async fn drive(
    path: &Path,
    backend: Arc<ReportingBackend>,
    input: GenerationInput,
) -> generation::GenerationOutcome {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let session = Arc::new(Session::open(path).unwrap());
    let outcome =
        generation::run_generation(session.clone(), clock, backend as Arc<dyn GenerationBackend>, input)
            .await
            .unwrap();
    if outcome.outcome.get("status").and_then(Value::as_str) != Some("completed") {
        // 失败的 outcome 本身不带原因链，断言之外先把它打到 stderr（`--nocapture` 可见）。
        eprintln!("generation outcome: {:?}", outcome.outcome);
    }
    outcome
}

/// 会话的 `pi.usage` 文档（`(id, 当前值)`；没建过返回 `None`）。
async fn usage_document(path: &Path, conversation: i64) -> Option<(i64, Value)> {
    let storage = Storage::open_read_only(path).unwrap();
    let address = json!({
        "kind": "pi.usage",
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let record = storage
        .find_document(&address, DocumentPoint::Current)
        .unwrap()?;
    let id = record.get("id").and_then(Value::as_i64)?;
    let document = storage.materialize(id, DocumentPoint::Current).unwrap()?;
    Some((id, document.value))
}

/// 这份文档全部 base 修订的 `(seq, 值)`（升序）。
async fn usage_bases(path: &Path, document_id: i64) -> Vec<(i64, Value)> {
    let db = pi_durable::LocalDatabase::open_read_only(path).unwrap();
    let sql = format!(
        "SELECT seq, content FROM document_revisions \
         WHERE document_id = {document_id} AND kind = 'base' ORDER BY seq"
    );
    let rows = pi_durable::SqliteExecutor::all(&db, &sql, &[]).unwrap();
    rows.iter()
        .filter_map(|row| {
            let seq = row.get("seq")?.as_i64()?;
            let text = row.get("content")?.as_str()?;
            Some((seq, serde_json::from_str::<Value>(text).unwrap()))
        })
        .collect()
}

/// 某会话里最后一条某 kind 的 entry 记录。
fn latest_entry(path: &Path, conversation: i64, kind: &str) -> Value {
    let db = pi_durable::LocalDatabase::open_read_only(path).unwrap();
    let sql = format!(
        "SELECT record FROM entries WHERE conversation_id = {conversation} ORDER BY id DESC"
    );
    let rows = pi_durable::SqliteExecutor::all(&db, &sql, &[]).unwrap();
    rows.iter()
        .filter_map(|row| serde_json::from_str::<Value>(row.get("record")?.as_str()?).ok())
        .find(|record| record.get("kind").and_then(Value::as_str) == Some(kind))
        .unwrap_or_else(|| panic!("no {kind} entry"))
}

/// 某会话里最后一条某 kind 的 entry 的提交 seq。
///
/// 不写死 entry id：生成过程会按需铸 id（doc / task / entry 共用一个 id 空间），
/// 写死的 id 会在「上一次运行铸了几个」变化时漂。
fn latest_entry_seq(path: &Path, conversation: i64, kind: &str) -> Option<i64> {
    let db = pi_durable::LocalDatabase::open_read_only(path).unwrap();
    let sql = format!(
        "SELECT id, commit_seq, record FROM entries WHERE conversation_id = {conversation} \
         ORDER BY id DESC"
    );
    let rows = pi_durable::SqliteExecutor::all(&db, &sql, &[]).unwrap();
    rows.iter().find_map(|row| {
        let record: Value = serde_json::from_str(row.get("record")?.as_str()?).ok()?;
        (record.get("kind").and_then(Value::as_str) == Some(kind))
            .then(|| row.get("commit_seq").and_then(|seq| seq.as_i64()))
            .flatten()
    })
}

// ── 判据 ─────────────────────────────────────────────────────────────────

/// 判据 1（记账点）：模型请求的 usage 进 `models` 桶，且与那条 assistant entry
/// **同一个提交**（usage base 的 seq == entry 的 commit_seq，不是事后补账）。
#[tokio::test]
async fn d3_model_request_usage_lands_in_pi_usage_same_commit() {
    let path = temp_db("model-request");
    seed_conversation(&path, CONVERSATION, ENTRY, SUBMISSION).await;
    let backend = ReportingBackend::new(vec![Step::Text {
        text: "hi".to_string(),
        usage: usage(10, 5, 1.0),
    }]);
    drive(&path, backend, input_at(6, SUBMISSION, CONVERSATION)).await;

    let (document_id, value) = usage_document(&path, CONVERSATION)
        .await
        .expect("pi.usage 文档随会话建起");
    assert_eq!(
        value["models"]["fake/m"]["totalTokens"],
        json!(15),
        "按 provider/modelId 归桶"
    );
    assert_eq!(value["models"]["fake/m"]["cost"]["total"], json!(1.0));

    // 同一个提交：usage base 的 seq == assistant entry 的 commit_seq。
    let entry_seq =
        latest_entry_seq(&path, CONVERSATION, "pi.assistant").expect("assistant entry 已提交");
    let base_seqs: Vec<i64> =
        usage_bases(&path, document_id).await.into_iter().map(|(seq, _)| seq).collect();
    assert_eq!(base_seqs, vec![entry_seq], "usage 与 assistant entry 同批提交");
}

/// 判据 2（工具结果）：工具自报的 usage 进 `tools` 桶，按工具名归桶，与 tool-result
/// entry 同一个提交；同一次请求的模型花费照旧进 `models`（两个提交各一笔）。
#[tokio::test]
async fn d3_tool_result_usage_lands_in_the_tools_bucket_same_commit() {
    let path = temp_db("tool-result");
    seed_conversation(&path, CONVERSATION, ENTRY, SUBMISSION).await;
    let backend = ReportingBackend::new(vec![Step::Tools {
        calls: vec![("read".to_string(), json!({ "path": "/x" }))],
        usage: usage(4, 2, 0.25),
    }]);
    drive(&path, backend, input_at(6, SUBMISSION, CONVERSATION)).await;

    let (document_id, value) = usage_document(&path, CONVERSATION)
        .await
        .expect("pi.usage 文档随会话建起");
    // 工具结果自报的 usage（假 backend 的 execute_tool 报 7+3 / 0.5）。
    assert_eq!(value["tools"]["read"]["totalTokens"], json!(10), "按工具名归桶");
    assert_eq!(value["tools"]["read"]["cost"]["total"], json!(0.5));
    // 那次工具调用的模型请求也有自己的花费。
    assert_eq!(value["models"]["fake/m"]["totalTokens"], json!(6));
    // §8.4：结果消息本身也留着同一份 usage（可观测、与账同源）。
    let entry = latest_entry(&path, CONVERSATION, "pi.tool-result");
    assert_eq!(entry["model"][0]["usage"]["totalTokens"], json!(10));

    // 两条 base：模型请求那笔与工具结果那笔，各自和产生它的 entry 同批。
    let assistant_seq =
        latest_entry_seq(&path, CONVERSATION, "pi.assistant").expect("assistant entry");
    let tool_seq =
        latest_entry_seq(&path, CONVERSATION, "pi.tool-result").expect("tool-result entry");
    let base_seqs: Vec<i64> =
        usage_bases(&path, document_id).await.into_iter().map(|(seq, _)| seq).collect();
    assert_eq!(base_seqs, vec![assistant_seq, tool_seq], "usage 与 tool-result 同批");
}

/// 判据 3a（嵌套调用）：嵌套工具（subagent）自报的 usage 按**它的工具名**归进
/// 本会话的 tools 桶 —— 而不是子会话的模型花费（那在子会话自己的文档里）。
#[tokio::test]
async fn d3_nested_tool_usage_goes_to_the_tools_bucket_by_name() {
    let path = temp_db("nested");
    seed_conversation(&path, CONVERSATION, ENTRY, SUBMISSION).await;
    let backend = ReportingBackend::new(vec![Step::Tools {
        calls: vec![("subagent".to_string(), json!({ "task": "x" }))],
        usage: usage(9, 1, 0.75),
    }]);
    drive(&path, backend, input_at(6, SUBMISSION, CONVERSATION)).await;

    let (_, value) = usage_document(&path, CONVERSATION)
        .await
        .expect("pi.usage 文档随会话建起");
    assert_eq!(value["tools"]["subagent"]["totalTokens"], json!(10));
    assert_eq!(value["tools"]["subagent"]["cost"]["total"], json!(0.5));
}

/// 判据 3b（压缩摘要，§8.7）：摘要响应的 usage 在**分类它的那次提交**里进 `models` 桶
/// （没有 entry 也算 —— 失败 / 中止 / 放不进去的尝试同样计）。
///
/// 端到端那条在 D2 的 `tests/compaction.rs::d2_summary_usage_goes_into_pi_usage`（#151 落地时
/// 自己写了个临时记账口，D3 把它收进 `usage_ledger`）；这里钉住原语 + 提交纪律这一层：
/// 一笔花费与一次状态转换同批落库。
#[tokio::test]
async fn d3_summary_usage_contributes_to_models_without_an_entry() {
    let path = temp_db("summary");
    seed_conversation(&path, CONVERSATION, ENTRY, SUBMISSION).await;
    let mut storage = Storage::open(&path).unwrap();
    let contributions =
        vec![pi_durable::UsageContribution::model("fake/summary-model", usage(20, 30, 2.0))];
    let usage_writes =
        pi_durable::usage_ledger::storage_usage_writes(&mut storage, CONVERSATION, &contributions)
            .unwrap();
    // 与一次状态转换同一个提交（这里用 task 写模拟 classify 提交里的其它写）。
    let mut batch = usage_writes;
    batch.push(StorageWrite::Task(json!({
        "id": 900, "conversationId": CONVERSATION, "kind": "pi.compaction",
        "state": { "status": "running" },
    })));
    let committed = storage.commit(&[batch], |_, _| {}).unwrap();
    assert!(committed.refused.is_none(), "同批写被接受");
    storage.close().unwrap();

    let (_, value) = usage_document(&path, CONVERSATION)
        .await
        .expect("摘要花费进文档");
    assert_eq!(value["models"]["fake/summary-model"]["totalTokens"], json!(50));
    assert_eq!(value["models"]["fake/summary-model"]["cost"]["total"], json!(2.0));
}

/// 判据 4（fork）：子会话从零起算（§8.6 `fork: initial`），父后续花费不泄漏进子。
#[tokio::test]
async fn d3_fork_child_usage_starts_at_zero_and_parent_leaks_nothing() {
    let path = temp_db("fork");
    seed_conversation(&path, CONVERSATION, ENTRY, SUBMISSION).await;
    // 父会话花两笔：15 + 5 = 20。
    drive(
        &path,
        ReportingBackend::new(vec![Step::Text {
            text: "one".to_string(),
            usage: usage(10, 5, 1.0),
        }]),
        input_at(6, SUBMISSION, CONVERSATION),
    )
    .await;
    seed_input(&path, CONVERSATION, 500, 501).await;
    drive(
        &path,
        ReportingBackend::new(vec![Step::Text {
            text: "two".to_string(),
            usage: usage(3, 2, 0.5),
        }]),
        input_at(510, 501, CONVERSATION),
    )
    .await;
    let (_, parent_value) = usage_document(&path, CONVERSATION)
        .await
        .expect("父会话的 pi.usage");
    assert_eq!(
        parent_value["models"]["fake/m"]["totalTokens"],
        json!(20),
        "10+5 与 3+2 都在父会话"
    );

    // 分叉（空闲才允许）。
    let session = Arc::new(Session::open(&path).unwrap());
    let outcome = fork(
        &session,
        ForkRequest {
            conversation: CONVERSATION,
            at: None,
            name: Some("child".to_string()),
        },
    )
    .await
    .expect("空闲会话可 fork");
    let child = outcome.id;
    drop(session);

    // 分叉点：子会话还没有自己的 pi.usage（fork: initial 不复制）。
    assert!(
        usage_document(&path, child).await.is_none(),
        "fork: initial —— 子会话首次记账时才铸文档"
    );

    // 子会话花一笔（`fork` 已经建好子会话行，这里只追加 entry + submission）。
    seed_input(&path, child, 700, 701).await;
    drive(
        &path,
        ReportingBackend::new(vec![Step::Text {
            text: "child".to_string(),
            usage: usage(1, 1, 0.25),
        }]),
        input_at(710, 701, child),
    )
    .await;
    let (_, child_value) = usage_document(&path, child)
        .await
        .expect("子会话自己的 pi.usage");
    assert_eq!(
        child_value["models"]["fake/m"]["totalTokens"],
        json!(2),
        "子会话从零起算：只算自己的那一笔"
    );

    // 父会话再花一笔，子的文档不受影响。
    seed_input(&path, CONVERSATION, 900, 901).await;
    drive(
        &path,
        ReportingBackend::new(vec![Step::Text {
            text: "three".to_string(),
            usage: usage(100, 50, 9.0),
        }]),
        input_at(910, 901, CONVERSATION),
    )
    .await;
    let (_, child_value) = usage_document(&path, child).await.unwrap();
    assert_eq!(child_value["models"]["fake/m"]["totalTokens"], json!(2), "父后续花费不泄漏进子");
    let (_, parent_value) = usage_document(&path, CONVERSATION).await.unwrap();
    assert_eq!(parent_value["models"]["fake/m"]["totalTokens"], json!(170), "20 + 150");
}

/// 判据 5（rewind）：`history: rewindable` + 每次变更写完整 base，使 as-of 读能把
/// 用量读回某点（「用量随文档回到该点」）。
#[tokio::test]
async fn d3_rewind_usage_reads_back_to_the_committed_point() {
    let path = temp_db("rewind");
    seed_conversation(&path, CONVERSATION, ENTRY, SUBMISSION).await;
    drive(
        &path,
        ReportingBackend::new(vec![Step::Text {
            text: "one".to_string(),
            usage: usage(10, 5, 1.0),
        }]),
        input_at(6, SUBMISSION, CONVERSATION),
    )
    .await;
    seed_input(&path, CONVERSATION, 700, 701).await;
    drive(
        &path,
        ReportingBackend::new(vec![Step::Text {
            text: "two".to_string(),
            usage: usage(3, 2, 0.5),
        }]),
        input_at(710, 701, CONVERSATION),
    )
    .await;

    let (document_id, current) = usage_document(&path, CONVERSATION)
        .await
        .expect("pi.usage 文档");
    assert_eq!(current["models"]["fake/m"]["totalTokens"], json!(20));

    // 每条 base 之后的累计值：回到第二条 base 就是前两笔的 20。
    let bases = usage_bases(&path, document_id).await;
    assert_eq!(bases.len(), 2, "两笔各一次完整 base");
    assert_eq!(bases[0].1["models"]["fake/m"]["totalTokens"], json!(15));
    assert_eq!(bases[1].1["models"]["fake/m"]["totalTokens"], json!(20));
    let (second_seq, _) = bases[1];
    let storage = Storage::open_read_only(&path).unwrap();
    let at_second = storage
        .materialize(document_id, DocumentPoint::At(second_seq))
        .unwrap()
        .expect("该点在世");
    assert_eq!(at_second.value["models"]["fake/m"]["totalTokens"], json!(20));
    assert_eq!(at_second.value["models"]["fake/m"]["cost"]["total"], json!(1.5));
    // 更早的点（第一条 base 之前）读不到 —— 文档还没出生。
    let (first_seq, _) = bases[0];
    assert!(
        storage
            .materialize(document_id, DocumentPoint::At(first_seq - 1))
            .unwrap()
            .is_none(),
        "第一条 base 之前文档不在世"
    );
}

/// 文档设置照 §8.6：`history: rewindable`（as-of 读的前提）、`fork: initial`
///（fork 从零起算），值形状 `{models, tools}`。
#[tokio::test]
async fn d3_usage_document_record_shape_matches_spec() {
    let path = temp_db("shape");
    seed_conversation(&path, CONVERSATION, ENTRY, SUBMISSION).await;
    let backend = ReportingBackend::new(vec![Step::Text {
        text: "hi".to_string(),
        usage: usage(1, 1, 0.1),
    }]);
    drive(&path, backend, input_at(6, SUBMISSION, CONVERSATION)).await;

    let storage = Storage::open_read_only(&path).unwrap();
    let address = json!({
        "kind": "pi.usage",
        "scope": { "kind": "conversation", "conversationId": CONVERSATION },
    });
    let record = storage
        .find_document(&address, DocumentPoint::Current)
        .unwrap()
        .expect("文档在世");
    assert_eq!(record["history"], json!("rewindable"), "as-of 读的前提");
    assert_eq!(record["fork"], json!("initial"), "fork 从零起算");
    assert_eq!(record["kind"], json!("pi.usage"));
    assert_eq!(
        record["scope"],
        json!({ "kind": "conversation", "conversationId": CONVERSATION })
    );
}
