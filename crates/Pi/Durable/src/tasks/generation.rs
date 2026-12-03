//! `pi.generation`：把一次生成落成**七相位任务**（spec §8.3 / §8.5，票 #136 / A3）。
//!
//! ## 这一层做什么
//!
//! 上游 `harness/generation.ts` 是 `defineTask` 出来的 `GenerationTask`，跑在调度器之上；本模块
//! 把它的相位机器搬过来：`prepare` / `request` / `retry` / `poll` / `tools` / `finish` / `drain`
//! 七个相位，加一个 `abort` handler，全部走 [`crate::tasks::Scheduler`] 的预留 / 跑 / gate 机制。
//!
//! ## 模型 / 工具经 [`GenerationBackend`] 注入
//!
//! 上游相位直接从 `runtime.models` / `runtime.agent` 拿 provider 与工具表。本库的 `pi-durable`
//! **不依赖 provider 半**（`AGENTS.md`：kernel 只拿 `nous-ai-types` 的纯半），所以相位不认识
//! provider，只认识一张 JSON 面：真 provider 适配器在 app 层实现 [`GenerationBackend`]（把
//! `Message` 与 `AssistantMessage` 转成 JSON），判据用假 backend 数请求次数 / 造错误 / 造工具轮。
//! 这是本票对上游唯一的转译（`docs/decisions.md`）。
//!
//! ## 一次 run 的形状
//!
//! 一轮的输入（`conversation` / `live` / `submission` / `entryId` / `model` / `attempt`）住在
//! 任务的 `input` 里；`pi.live.run` 由会话持有，本模块在开轮时写、终态时删。相位 checkpoint
//! 用 `serde_json::Value` 表示（与 [`crate::tasks::state`] 其余消费 `state` 的方式一致），
//! `phase` 字段决定调度器派给哪个 handler。
//!
//! ## 边界（票面）
//!
//! 不做压缩本身（D2 留 `prepare` 的等待点与 `overflow` 检查）、不做 hook（C3/C4：`finish` /
//! `drain` 无 hook 直通）、不做 inbox steer（D1）。工具轮把调用**就地**跑完（工具任务相位属 A4
//! #137），`maxTurns` 界一 run 的工具回合数，到限那轮工具照跑、run 以 `unanswered` + `turn_limit`
//! 结束。

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::harness::clock::Clock;
use crate::harness::generation::{self, RetryPolicy};
use crate::harness::inbox::{self, InboxItem};
use crate::harness::live::LiveState;
use crate::session::commands::{fail_submission, settle_submission};
use crate::session::Session;
use crate::tasks::defs::{FnPhase, PhaseHandler, StaticRegistry, TaskRegistry, TaskSpec};
use crate::tasks::limit;
use crate::tasks::runtime::{EntryDraft, TaskRuntime};
use crate::tasks::scheduler::Scheduler;
use crate::tasks::state::{checkpoint, sleep_deadline, status, NextState, TaskStatus};
use crate::types::TaskRecord;
use crate::{Id, StorageWrite};

use super::defs::FnAbort;

/// 读转录时的上限（与 `/v1/entries` 同一条：截最老的，超了不报错）。
pub const TRANSCRIPT_ENTRY_LIMIT: usize = 1000;

/// provider 侧延后响应的默认轮询间隔（spec §8.3 `DEFAULT_POLL_AFTER_MS`）。
pub const DEFAULT_POLL_AFTER_MS: u64 = 5_000;

/// 一轮生成的输入。落在 `TaskRecord.input`（session-owned）。**不含 prefill**：半截正文在
/// `pi.live.generation.message` 里（run 的输入住在 `pi.live.run`，spec §8.3 尾句）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationInput {
    pub conversation: Id,
    /// `pi.live` 文档 id。
    pub live: Id,
    /// 结算的 submission（这一轮的第一个输入，也是被放置 entry 的 `submissionId` 来源）。
    pub submission: Id,
    /// 这一轮 **`pi.live.run.inputs` 要列的全部输入**（steer 会在运行中追加；一轮回答要把它们
    /// 全部结算）。空 = 只有 `submission` 自己。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<Id>,
    /// 这一轮答案 entry 的候选 id（调用方铸的；工具轮里 assistant / tool-result 的 id 由提交点 mint）。
    pub entry_id: Id,
    /// 模型的 JSON 引用（`GenerationBackend::resolve_model` 认它）。
    pub model: Value,
    /// 第几次尝试（checkpoint 也带，这个是首轮值）。
    #[serde(default = "one")]
    pub attempt: u64,
    /// 续写（#113）时库里的半截回答：`pi.live.generation.message` 的原文。`prepare` 把它当
    /// assistant prefill 交给 backend，终态与续写正文拼成一条。首轮是 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill: Option<Value>,
}

fn one() -> u64 {
    1
}

/// 一次工具调用的执行结果（backend 返回）。
#[derive(Clone, Debug)]
pub struct ToolExecution {
    pub content: String,
    pub is_error: bool,
    /// 工具结果的 post-tools 控制（spec §8.5 / `ToolControl`）：`terminate` / `handoff` / `addTools`。
    pub control: Option<ToolControl>,
}

impl ToolExecution {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: text.into(),
            is_error: false,
            control: None,
        }
    }
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: text.into(),
            is_error: true,
            control: None,
        }
    }
    /// 附带一个 post-tools 控制（工具想要结束本轮 / 开新上下文）。
    pub fn with_control(mut self, control: ToolControl) -> Self {
        self.control = Some(control);
        self
    }
}

/// 一次工具返回的 post-tools 控制（spec §8.5）。
///
/// `terminate`：本轮**每一个**结果都设 `true` 时结束 run，不再发下一次请求；`false` 是无操作。
/// `handoff`：以这段文本起一个新上下文（写一条 head=`self` 的 `pi.reset`），run **继续**，下一次
/// 模型请求在新上下文里；一轮里按调用顺序最后一个 handoff 获胜。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolControl {
    /// 本轮所有调用都 `true` 时结束 run。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminate: Option<bool>,
    /// 用这段文本起新上下文并继续 run。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
    /// 追加到 agent 的 tools / modelTools 的工具名（C4 接管；A4 只保留形状）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_tools: Vec<String>,
}

/// 生成的模型 / 工具 / 设置注入点。app 层用真 provider 实现，判据用假实现数请求。
///
/// 所有方法以 JSON 面交流：`messages` 是已提交 entry 的 `model` 数组拼起来；返回的 `message`
/// 是 `AssistantMessage` 的 JSON 形态（含 `stopReason` / `content` / `usage` …）。
#[async_trait]
pub trait GenerationBackend: Send + Sync {
    /// 解析模型引用；不认识的返回 `None`（相位据此判 `no_model`）。
    fn resolve_model(&self, model: &Value) -> Option<Value>;

    /// 流一次请求，返回终态 assistant 消息。`prefill` 是续写基线（#113）。
    ///
    /// `Err` 表示传输层失败（相位按「可重试错误」处置，除非重试用尽）。
    async fn stream(
        &self,
        model: &Value,
        messages: Vec<Value>,
        prefill: Option<String>,
    ) -> Result<Value, String>;

    /// 轮询一个延后响应。仍延后 → 返回 `stopReason:"deferred"` 的消息；完成 → 终态消息。
    async fn fetch_deferred(&self, model: &Value, handle: Value) -> Result<Value, String>;

    /// 取消一个不会再被轮询的延后响应（默认无害）。
    async fn cancel_deferred(&self, _model: &Value, _handle: Value) -> Result<(), String> {
        Ok(())
    }

    /// 跑一次工具调用。
    async fn execute_tool(&self, name: &str, arguments: Value) -> ToolExecution;

    /// 这个 agent / 会话的 `maxTurns`（`None` = 不设上限）。
    fn max_turns(&self) -> Option<u64> {
        None
    }

    /// 重试策略（退避参数）。默认 3 次、1s 起、指数退避。
    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::default()
    }

    /// partial 落库节拍（毫秒）。A3 只把它写进 checkpoint，不真落 partial（`docs/decisions.md`）。
    fn partial_interval_ms(&self) -> u64 {
        100
    }
}

// ── 相位 ──────────────────────────────────────────────────────────────

const PHASE_PREPARE: &str = "prepare";
const PHASE_REQUEST: &str = "request";
const PHASE_RETRY: &str = "retry";
const PHASE_POLL: &str = "poll";
const PHASE_TOOLS: &str = "tools";
const PHASE_FINISH: &str = "finish";
const PHASE_DRAIN: &str = "drain";

fn input_of(task: &TaskRecord) -> Result<GenerationInput, String> {
    serde_json::from_value(task.input.clone())
        .map_err(|error| format!("pi.generation input is not a GenerationInput: {error}"))
}

fn phase_of(task: &TaskRecord) -> String {
    checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("phase"))
        .and_then(Value::as_str)
        .unwrap_or(PHASE_PREPARE)
        .to_string()
}

fn attempt_of(task: &TaskRecord) -> u64 {
    checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("attempt"))
        .and_then(Value::as_u64)
        .unwrap_or(1)
}

fn model_of(task: &TaskRecord) -> Value {
    checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("model"))
        .cloned()
        .unwrap_or(Value::Null)
}

// ── 读 live / 拼 live 写 ──────────────────────────────────────────────

async fn live_value(rt: &TaskRuntime, live: Id) -> Result<Option<Value>, String> {
    rt.snapshot(live).await.map_err(|error| error.to_string())
}

async fn live_write(
    rt: &TaskRuntime,
    live: Id,
    fields: &[(&str, Option<Value>)],
) -> Result<Vec<StorageWrite>, String> {
    let Some(document) = rt.document(live).await.map_err(|error| error.to_string())? else {
        return Ok(Vec::new());
    };
    let write =
        generation::live_fields_change(live, &document, fields).map_err(|error| error.to_string())?;
    Ok(vec![write])
}

fn run_turns(live: &Value) -> u64 {
    live.get("run")
        .and_then(|run| run.get("turns"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// 把这一轮 run 的 `turns` 改成给定值（其它字段原样保留）。
fn run_with_turns(live: &Value, turns: u64) -> Value {
    let mut run = live
        .get("run")
        .cloned()
        .unwrap_or_else(|| json!({ "inputs": [], "turns": 0 }));
    if let Some(object) = run.as_object_mut() {
        object.insert("turns".to_string(), json!(turns));
    }
    run
}

/// 终态时删 `run` / `generation`（可选写 `runFailure`）。
fn end_fields(failure: Option<Value>) -> Vec<(&'static str, Option<Value>)> {
    vec![
        ("run", None),
        ("generation", None),
        ("tools", None),
        ("runFailure", failure),
    ]
}

// ── 请求上下文 / 消息 ─────────────────────────────────────────────────

async fn context_messages(rt: &TaskRuntime, conversation: Id) -> Result<Vec<Value>, String> {
    let entries = rt
        .entries(conversation, TRANSCRIPT_ENTRY_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    Ok(active_messages(&entries))
}

/// 把一条会话的 entry（升序）折成**当前活动上下文**里的 model 消息。
///
/// 三步（spec §2.1 / `context.ts` 的最小面）：
///
/// 1. **head 标记**：最新一条带 `head` 的 entry 是一段区间的真实下界 —— reset 的 head 指向它自己，
///    压缩的 head 指向保留下来的第一条。区间从 `head.head` 起算，之前的 entry **模型不再看见**
///    （但它们仍在库里，rewind / fork 照旧）。
/// 2. **edits**：同一 target 取最新一条 edit；`omit` 跳过那条 entry 的 model，`replace` 用它给的
///    messages 替换（`ContextEdit`）。
/// 3. **拼 flat messages**：按 entry 顺序展开每条的 `model` 数组。
///
/// 这是 A4 从「全量拼接」改成的真实语义：工具 handoff 写一条 head=`self` 的 `pi.reset` 之后，
/// 下一次请求就只看见交接文本 + 之后的 entry。
pub fn active_messages(entries: &[Value]) -> Vec<Value> {
    // 最新 head 标记：升序遍历，最后一个带 `head` 的赢。
    let start = entries
        .iter()
        .rev()
        .find_map(|entry| entry.get("head").and_then(Value::as_i64));
    // edits：同一 target 最新一条赢（按 entry 顺序覆盖）。
    let mut edits: BTreeMap<i64, Value> = BTreeMap::new();
    for entry in entries {
        if let Some(list) = entry.get("edits").and_then(Value::as_array) {
            for edit in list {
                if let Some(target) = edit.get("target").and_then(Value::as_i64) {
                    edits.insert(target, edit.clone());
                }
            }
        }
    }
    let mut messages = Vec::new();
    for entry in entries {
        let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
        if start.is_some_and(|start| id < start) {
            continue;
        }
        if let Some(edit) = edits.get(&id) {
            match edit.get("action").and_then(Value::as_str) {
                Some("omit") => continue,
                Some("replace") => {
                    if let Some(replacement) = edit.get("messages").and_then(Value::as_array) {
                        messages.extend(replacement.iter().cloned());
                    }
                    continue;
                }
                _ => {}
            }
        }
        if let Some(model) = entry.get("model").and_then(Value::as_array) {
            messages.extend(model.iter().cloned());
        }
    }
    messages
}

fn last_non_system_role(messages: &[Value]) -> Option<&str> {
    messages
        .iter()
        .rev()
        .map(|message| message.get("role").and_then(Value::as_str).unwrap_or(""))
        .find(|role| *role != "system")
}

fn content_text(message: &Value) -> String {
    message
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// 把续写基线与这一次的正文拼成一条（`prefix` 非空且正文不以它开头时前置一块文本）。
fn merge_prefix(message: &mut Value, prefix: Option<&str>) {
    let Some(prefix) = prefix else { return };
    if prefix.trim().is_empty() {
        return;
    }
    let continuation = content_text(message);
    if continuation.trim_start().starts_with(prefix.trim()) {
        return;
    }
    let mut blocks = vec![json!({ "type": "text", "text": prefix })];
    if let Some(content) = message.get("content").and_then(Value::as_array) {
        blocks.extend(content.iter().cloned());
    }
    message["content"] = Value::Array(blocks);
}

fn tool_calls(message: &Value) -> Vec<Value> {
    message
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

// ── 终态结算 helpers ──────────────────────────────────────────────────

fn failed_outcome(reason: &str, message: impl Into<String>, detail: Option<String>) -> Value {
    let mut error = json!({ "message": message.into(), "detail": { "reason": reason } });
    if let Some(detail) = detail {
        error["detail"]["detail"] = json!(detail);
    }
    json!({ "status": "failed", "error": error })
}

fn run_failure(input: &GenerationInput, task_id: Id, reason: &str, detail: Option<String>) -> Value {
    json!({
        "taskId": task_id,
        "inputs": [input.submission],
        "reason": reason,
        "detail": detail,
    })
}

/// 结算当前 run 列出的**全部**输入（steer 会在运行中把 id 追加进 `pi.live.run.inputs`），
/// 并在同一批写里给带 `notify` 的 submission 投内建 `SubmissionSettled`。
///
/// `done_answer` 有值 → 按 `done` 结算（`continue` 不写 `entry`）；否则用 `reason` 按
/// `unanswered` 结算。已终态的跳过。读的是 live 里 `run.inputs`，不受 `end_fields` 清 run 影响
/// （调用方在清 run 之前调）。
async fn settle_run_inputs(
    rt: &TaskRuntime,
    live_id: Id,
    task_id: Id,
    done_answer: Option<Id>,
    reason: Option<(&str, Option<String>)>,
) -> Result<Vec<StorageWrite>, String> {
    let Some(live) = rt.snapshot(live_id).await.map_err(|error| error.to_string())? else {
        return Ok(Vec::new());
    };
    let Some(run) = live.get("run") else {
        return Ok(Vec::new());
    };
    if run.get("taskId").and_then(Value::as_i64) != Some(task_id) {
        return Ok(Vec::new());
    }
    let inputs: Vec<Id> = run
        .get("inputs")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let now = rt.now_ms().max(0) as u64;
    let mut writes = Vec::new();
    for id in inputs {
        let Some(mut record) = rt.submission(id).await.map_err(|error| error.to_string())? else {
            continue;
        };
        let status = record.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "done" || status == "unanswered" {
            continue;
        }
        let kind = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("input")
            .to_string();
        match (&done_answer, &reason) {
            (Some(answer), _) => {
                record["status"] = json!("done");
                record["answer"] = json!(answer);
                if kind != "continue" {
                    record["entry"] = json!(answer);
                }
            }
            (None, Some((reason, detail))) => {
                record["status"] = json!("unanswered");
                record["reason"] = json!(reason);
                if let Some(detail) = detail {
                    record["detail"] = json!(detail);
                }
            }
            _ => {}
        }
        if let Some(notify) = record.get("notify").cloned() {
            if let Some(write) = notify_task_write(rt, &notify, &record, now).await? {
                writes.push(write);
            }
        }
        writes.push(StorageWrite::Submission(record));
    }
    Ok(writes)
}

/// 投递内建 `SubmissionSettled` 给 `notify` 指定的任务/key，返要写的任务记录（无变化则 `None`）。
async fn notify_task_write(
    rt: &TaskRuntime,
    notify: &Value,
    settled: &Value,
    now: u64,
) -> Result<Option<StorageWrite>, String> {
    let Some(task_id) = notify.get("taskId").and_then(Value::as_i64) else {
        return Ok(None);
    };
    let Some(key) = notify.get("key").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(record) = rt.get_task(task_id).await.map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let token = crate::harness::submissions::submission_settled();
    let delivery = crate::tasks::signals::deliver(&record, &token, key, settled, now)
        .map_err(|error| error.to_string())?;
    Ok(delivery.record.map(|record| {
        StorageWrite::Task(serde_json::to_value(record).unwrap_or(Value::Null))
    }))
}

/// 把一条 entry 草稿拼成带 id 的 entry 记录（边界要先 mint id 才能**一次提交**写全批）。
fn minted_entry(conversation: Id, entry_id: Id, draft: &Value, now: u64) -> Value {
    let mut fields = draft.as_object().cloned().unwrap_or_default();
    let kind = fields
        .remove("kind")
        .and_then(|kind| kind.as_str().map(str::to_string))
        .unwrap_or_else(|| "pi.user".to_string());
    let mut entry = serde_json::Map::new();
    entry.insert("id".to_string(), json!(entry_id));
    entry.insert("conversationId".to_string(), json!(conversation));
    entry.insert("kind".to_string(), json!(kind));
    for (key, value) in fields {
        if key == "head" && value == json!("self") {
            entry.insert(key, json!(entry_id));
        } else if key == "model" {
            entry.insert(key, stamp_model_timestamps(&value, now));
        } else {
            entry.insert(key, value);
        }
    }
    Value::Object(entry)
}

/// 一次终态答案的完整提交（spec §6 final boundary）：答案 entry + 结算本轮输入 + 放下排队项 +
/// （有选中 user 时）**同一提交**里起后继 generation。
///
/// 后继任务的 `pi.live.run` 指向它、`inputs` 是选中的 user submission；`run_generation` 会继续
/// 驱动它。没有选中 user 时删掉 `run`，会话回到 idle。
async fn finish_answer(
    rt: &TaskRuntime,
    input: &GenerationInput,
    model: &Value,
    mut answer_entry: Value,
    mut answer_id: Id,
) -> Result<(), String> {
    let now = rt.now_ms().max(0) as u64;
    let task_id = rt.task_id();
    let inbox = rt
        .conversation_document(inbox::INBOX_KIND)
        .await
        .map_err(|error| error.to_string())?;
    let items = inbox
        .as_ref()
        .map(|doc| inbox::items_of(&doc.value))
        .unwrap_or_default();
    let head = latest_head(rt, input.conversation).await;
    let plan = inbox::plan_boundary(
        &items,
        inbox::BoundaryAt::Final,
        inbox::QueueMode::default(),
        inbox::QueueMode::default(),
        head,
    );

    // 答案 entry 先 mint：它必须排在这次边界 append 的 entry **之前**（final 边界选中的 user
    // 是下一轮的输入，落在答案之后）。`entry_id == 0` 表示调用方没预铸。
    if answer_id == 0 {
        answer_id = rt.mint_id().await.map_err(|error| error.to_string())?;
        answer_entry["id"] = json!(answer_id);
    }

    // 边界 entry 随后 mint（与提交同一把锁之后的下一批写），write 先、user 后。
    let mut entries = Vec::with_capacity(plan.appends.len());
    let mut entry_ids = Vec::with_capacity(plan.appends.len());
    for (_, draft) in &plan.appends {
        let entry_id = rt.mint_id().await.map_err(|error| error.to_string())?;
        entries.push(StorageWrite::Entry(minted_entry(
            input.conversation,
            entry_id,
            draft,
            now,
        )));
        entry_ids.push(entry_id);
    }
    let first = entry_ids.first().copied();

    // 放置选中的 submission（write → done，input → placed）；stale 结算。
    let mut writes = Vec::new();
    for ((submission_id, _), entry_id) in plan.appends.iter().zip(entry_ids.iter()) {
        let Some(mut record) = rt
            .submission(*submission_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        let is_user = plan.users.contains(submission_id);
        record["status"] = json!(if is_user { "placed" } else { "done" });
        record["entry"] = json!(entry_id);
        if !is_user {
            if let Some(notify) = record.get("notify").cloned() {
                if let Some(task_write) = notify_task_write(rt, &notify, &record, now).await? {
                    writes.push(task_write);
                }
            }
        }
        writes.push(StorageWrite::Submission(record));
    }
    for submission_id in &plan.stale {
        let Some(mut record) = rt
            .submission(*submission_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        record["status"] = json!("unanswered");
        record["reason"] = json!("stale");
        if let Some(notify) = record.get("notify").cloned() {
            if let Some(task_write) = notify_task_write(rt, &notify, &record, now).await? {
                writes.push(task_write);
            }
        }
        writes.push(StorageWrite::Submission(record));
    }
    if let Some(doc) = &inbox {
        let doc_id = doc
            .record
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| "pi.inbox record has no id".to_string())?;
        let remaining = serde_json::to_value(&plan.remaining).map_err(|error| error.to_string())?;
        writes.push(
            generation::live_fields_change(doc_id, doc, &[("items", Some(remaining))])
                .map_err(|error| error.to_string())?,
        );
    }
    writes.extend(entries);

    // 本轮列出的输入全部结算（done），notification 与结算同一批写。
    writes.extend(settle_run_inputs(rt, input.live, task_id, Some(answer_id), None).await?);
    writes.push(StorageWrite::Entry(answer_entry));

    // 有选中 user → 同一提交里起后继 generation；否则删掉 run，回到 idle。
    let live_fields = if plan.users.is_empty() {
        end_fields(None)
    } else {
        let successor = rt.mint_id().await.map_err(|error| error.to_string())?;
        let answer_candidate = rt.mint_id().await.map_err(|error| error.to_string())?;
        let successor_input = GenerationInput {
            conversation: input.conversation,
            live: input.live,
            submission: plan.users[0],
            inputs: plan.users.clone(),
            entry_id: answer_candidate,
            model: model.clone(),
            attempt: 1,
            prefill: None,
        };
        let record = TaskRecord {
            id: successor,
            conversation_id: input.conversation,
            kind: "pi.generation".to_string(),
            version: 3,
            input: serde_json::to_value(&successor_input).map_err(|error| error.to_string())?,
            owner: None,
            background: false,
            abort_requested: false,
            abort_reason: None,
            abandon_on_restart: None,
            started_at: None,
            ended_at: None,
            restarts: None,
            state: json!({ "status": "pending", "checkpoint": { "phase": PHASE_PREPARE, "attempt": 1 } }),
            memos: None,
        };
        writes.push(StorageWrite::Task(
            serde_json::to_value(&record).map_err(|error| error.to_string())?,
        ));
        let run = json!({
            "taskId": successor,
            "inputs": plan.users,
            "turns": 0,
            "first": first,
        });
        vec![
            ("run", Some(run)),
            ("generation", None),
            ("tools", None),
            ("runFailure", None),
        ]
    };
    writes.extend(live_write(rt, input.live, &live_fields).await?);

    let outcome = json!({ "status": "completed", "result": { "entryId": answer_id } });
    rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), writes)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// 把 run 以「没答上」结束（失败/终态）：删 run/generation，写 runFailure。
#[allow(clippy::too_many_arguments)]
async fn end_unanswered(
    rt: &TaskRuntime,
    input: &GenerationInput,
    task_id: Id,
    reason: &str,
    detail: Option<String>,
    message: impl Into<String>,
    entries: Vec<EntryDraft>,
    extra_entries: Vec<StorageWrite>,
) -> Result<(), String> {
    let mut extra = extra_entries;
    extra.extend(
        settle_run_inputs(rt, input.live, task_id, None, Some((reason, detail.clone()))).await?,
    );
    extra.extend(live_write(
        rt,
        input.live,
        &end_fields(Some(run_failure(input, task_id, reason, detail.clone()))),
    )
    .await?);
    let outcome = failed_outcome(reason, message, detail);
    rt.commit_with(Some(NextState::Terminal { outcome }), entries, extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// ── prepare ───────────────────────────────────────────────────────────

async fn phase_prepare(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let attempt = attempt_of(task);
    let limit = rt.restart_limit();
    // 到重启上限：内置任务自己结束（spec §5.4）。
    if task.restarts.is_some() && limit.reached(task) {
        let message = limit::generation_cut_off_message(task, PHASE_PREPARE);
        end_unanswered(
            rt,
            &input,
            task.id,
            "restart_limit",
            Some(message.clone()),
            message,
            Vec::new(),
            Vec::new(),
        )
        .await?;
        return Ok(());
    }
    // 解析模型（一次，固定本次请求）。
    if backend.resolve_model(&input.model).is_none() {
        let message = "No model is configured / the model is not available".to_string();
        end_unanswered(
            rt,
            &input,
            task.id,
            "no_model",
            Some("no_model".to_string()),
            message,
            Vec::new(),
            Vec::new(),
        )
        .await?;
        return Ok(());
    }
    // 阻塞压缩等待点（D2 未落）：带 overflow 的 checkpoint 到这里时 A3 直接按 model_error 结束。
    if checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("overflow"))
        .and_then(Value::as_str)
        .is_some()
    {
        let text = checkpoint(task)
            .and_then(|checkpoint| checkpoint.get("overflow"))
            .and_then(Value::as_str)
            .unwrap_or("Context overflow")
            .to_string();
        end_unanswered(
            rt,
            &input,
            task.id,
            "model_error",
            Some(text.clone()),
            text,
            Vec::new(),
            Vec::new(),
        )
        .await?;
        return Ok(());
    }
    // 上下文必须以 user / toolResult 结尾（system 不算）：空会话 / continue 之后 → nothing_to_answer。
    let messages = context_messages(rt, input.conversation).await?;
    match last_non_system_role(&messages) {
        Some("user") | Some("toolResult") => {}
        _ => {
            let message = "The conversation has nothing to answer".to_string();
            end_unanswered(
                rt,
                &input,
                task.id,
                "nothing_to_answer",
                None,
                message,
                Vec::new(),
                Vec::new(),
            )
            .await?;
            return Ok(());
        }
    }
    // 续写基线（#113）：半截回答作为本次 request 的 prefill。
    let prefix = input
        .prefill
        .as_ref()
        .map(content_text)
        .filter(|text| !text.trim().is_empty());
    let mut checkpoint = json!({ "phase": PHASE_REQUEST, "attempt": attempt, "model": input.model });
    if let Some(prefix) = &prefix {
        checkpoint["prefix"] = json!(prefix);
    }
    rt.advance(checkpoint).await.map_err(|error| error.to_string())?;
    Ok(())
}

// ── request ───────────────────────────────────────────────────────────

async fn interrupted(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
) -> Result<(), String> {
    let policy = backend.retry_policy();
    let retry = policy.enabled && attempt <= policy.max_retries;
    if !retry {
        let text = format!(
            "The host stopped while the model was answering, on attempt {attempt}"
        );
        end_unanswered(
            rt,
            input,
            task.id,
            "interrupted",
            Some(text.clone()),
            text,
            Vec::new(),
            Vec::new(),
        )
        .await?;
        return Ok(());
    }
    let until = rt.now_ms().max(0) as u64 + policy.delay_for(attempt);
    let text = format!(
        "The host stopped while the model was answering, on attempt {attempt}"
    );
    let next = NextState::Sleeping {
        checkpoint: json!({
            "phase": PHASE_RETRY,
            "attempt": attempt,
            "until": until,
        }),
        until: Some(until),
        signals: Vec::new(),
    };
    let gen = json!({ "attempt": attempt, "retry": { "at": until, "error": text } });
    let extra = live_write(rt, input.live, &[("generation", Some(gen))]).await?;
    rt.commit_with(Some(next), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn phase_request(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let attempt = attempt_of(task);
    // 宿主死在请求中（restarts 有值）：记一次失败尝试，不是重发（spec §8.3）。
    if task.restarts.is_some() {
        return interrupted(backend, task, rt, &input, attempt).await;
    }
    let model = model_of(task);
    if backend.resolve_model(&model).is_none() {
        let message = "Model is not available".to_string();
        end_unanswered(
            rt,
            &input,
            task.id,
            "no_model",
            Some("no_model".to_string()),
            message,
            Vec::new(),
            Vec::new(),
        )
        .await?;
        return Ok(());
    }
    let prefix = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("prefix"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let messages = context_messages(rt, input.conversation).await?;
    let message = match backend.stream(&model, messages, prefix.clone()).await {
        Ok(message) => message,
        Err(error) => {
            // 传输层失败按可重试错误处置（retry policy 在 classify 里判定）。
            json!({ "role": "assistant", "content": [], "stopReason": "error", "errorMessage": error, "retryable": true })
        }
    };
    classify(backend, rt, &input, attempt, &model, prefix, message, None).await
}

// ── classify（request / poll 共用） ───────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn classify(
    backend: Arc<dyn GenerationBackend>,
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
    model: &Value,
    prefix: Option<String>,
    mut message: Value,
    poll_at: Option<u64>,
) -> Result<(), String> {
    let stop = message
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_string();
    let now = rt.now_ms().max(0) as u64;

    // deferred：睡到 pollAt 再轮询。
    if stop == "deferred" {
        let handle = message.get("deferred").cloned().unwrap_or(Value::Null);
        let poll_after = handle
            .get("pollAfterMs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_POLL_AFTER_MS);
        let next_poll = now + poll_after.max(1);
        // 轮询时间严格递增。
        let next_poll = match poll_at {
            Some(previous) if next_poll <= previous => previous + 1,
            _ => next_poll,
        };
        let next = NextState::Sleeping {
            checkpoint: json!({
                "phase": PHASE_POLL,
                "attempt": attempt,
                "model": model,
                "handle": handle,
                "pollAt": next_poll,
            }),
            until: Some(next_poll),
            signals: Vec::new(),
        };
        let gen = json!({ "attempt": attempt, "deferred": { "pollAt": next_poll } });
        let extra = live_write(rt, input.live, &[("generation", Some(gen))]).await?;
        rt.commit_with(Some(next), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // toolUse：追加 assistant（工具调用）entry，开工具轮。
    if stop == "toolUse" {
        let calls = tool_calls(&message);
        if !calls.is_empty() {
            return start_tool_round(rt, input, attempt, model, message).await;
        }
        // 没有调用的 toolUse 按 stop 处置（spec §8.3）。
    }

    if stop == "stop" || stop == "length" || (stop == "toolUse" && tool_calls(&message).is_empty()) {
        // 答案：与续写基线拼成一条。entry id 用调用方铸的（`input.entry_id`），不另 mint。
        merge_prefix(&mut message, prefix.as_deref());
        let entry = json!({
            "id": input.entry_id,
            "conversationId": input.conversation,
            "kind": "pi.assistant",
            "model": [message],
            "submissionId": input.submission,
            "reason": "done",
        });
        return finish_answer(rt, input, model, entry, input.entry_id).await;
    }

    // 错误 / 其它：重试或失败。
    let retryable = stop == "error"
        && message.get("retryable").and_then(Value::as_bool).unwrap_or(false)
        && !message.get("overflow").and_then(Value::as_bool).unwrap_or(false);
    let policy = backend.retry_policy();
    let text = message
        .get("errorMessage")
        .and_then(Value::as_str)
        .unwrap_or("The model response failed")
        .to_string();
    if retryable && policy.enabled && attempt <= policy.max_retries {
        let until = now + policy.delay_for(attempt);
        let next = NextState::Sleeping {
            checkpoint: json!({
                "phase": PHASE_RETRY,
                "attempt": attempt,
                "until": until,
            }),
            until: Some(until),
            signals: Vec::new(),
        };
        let gen = json!({ "attempt": attempt, "retry": { "at": until, "error": text } });
        let extra = live_write(rt, input.live, &[("generation", Some(gen))]).await?;
        rt.commit_with(Some(next), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    end_unanswered(
        rt,
        input,
        rt.task_id(),
        "model_error",
        Some(text.clone()),
        text,
        Vec::new(),
        Vec::new(),
    )
    .await
}

async fn start_tool_round(
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
    model: &Value,
    message: Value,
) -> Result<(), String> {
    let calls = tool_calls(&message);
    let live = live_value(rt, input.live).await?.unwrap_or_else(|| json!({}));
    let turns = run_turns(&live) + 1;
    let draft = EntryDraft::new(
        "pi.assistant",
        json!({
            "model": [message],
            "submissionId": input.submission,
        }),
    );
    // 一次提交：追加 assistant + run.turns + 删 generation + checkpoint 转 tools。
    let fields = vec![
        ("generation", None),
        ("run", Some(run_with_turns(&live, turns))),
    ];
    let extra = live_write(rt, input.live, &fields).await?;
    rt.commit_with(
        Some(NextState::Running {
            checkpoint: json!({
                "phase": PHASE_TOOLS,
                "calls": calls,
                "turns": turns,
                "attempt": attempt,
                "model": model,
            }),
        }),
        vec![draft],
        extra,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

// ── tools ─────────────────────────────────────────────────────────────

async fn phase_tools(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let attempt = cp.get("attempt").and_then(Value::as_u64).unwrap_or(1);
    let model = cp.get("model").cloned().unwrap_or(Value::Null);
    let turns = cp.get("turns").and_then(Value::as_u64).unwrap_or(1);
    let executed = cp.get("executed").and_then(Value::as_bool).unwrap_or(false);

    // ── 第一次进 tools：按调用顺序跑工具（spec §8.5） ──────────────────
    if !executed {
        let calls = cp
            .get("calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let now = rt.now_ms();
        let mut drafts = Vec::new();
        let mut controls: Vec<Option<ToolControl>> = Vec::new();
        for call in &calls {
            let name = call.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = call.get("arguments").cloned().unwrap_or(Value::Null);
            let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let result = backend.execute_tool(name, arguments).await;
            controls.push(result.control.clone());
            drafts.push(EntryDraft::new(
                "pi.tool-result",
                json!({
                    "model": [{
                        "role": "toolResult",
                        "toolCallId": call_id,
                        "toolName": name,
                        "content": [{ "type": "text", "text": result.content }],
                        "isError": result.is_error,
                        "timestamp": now,
                    }],
                }),
            ));
        }
        // 本轮的控制（spec §8.5）：每个结果都 terminate=true 才终止；handoff 取调用顺序里最后一个。
        let terminate = !calls.is_empty()
            && controls
                .iter()
                .all(|control| control.as_ref().and_then(|c| c.terminate) == Some(true));
        let handoff = controls
            .iter()
            .rev()
            .find_map(|control| control.as_ref().and_then(|c| c.handoff.clone()));
        // handoff：在工具结果之后追加一条 head=`self` 的 `pi.reset`，下一次请求就在新上下文。
        if let Some(text) = &handoff {
            let mut fields = serde_json::Map::new();
            fields.insert("head".to_string(), json!("self"));
            fields.insert(
                "model".to_string(),
                json!([{ "role": "user", "content": text, "timestamp": now }]),
            );
            drafts.push(EntryDraft::new("pi.reset", Value::Object(fields)));
        }
        let next = NextState::Running {
            checkpoint: json!({
                "phase": PHASE_TOOLS,
                "executed": true,
                "attempt": attempt,
                "model": model,
                "turns": turns,
                "terminate": terminate,
                "handoff": handoff.is_some(),
            }),
        };
        rt.commit_with(Some(next), drafts, Vec::new())
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // ── 已跑完工具：在边界上收尾（spec §8.5） ──────────────────────────
    let terminate = cp.get("terminate").and_then(Value::as_bool).unwrap_or(false);
    let handoff = cp.get("handoff").and_then(Value::as_bool).unwrap_or(false);

    // 崩溃续跑：placed 已经落过，只剩终态那一次提交。
    if cp.get("reset_placed").and_then(Value::as_bool) == Some(true) {
        let mut extra =
            settle_run_inputs(rt, input.live, task.id, None, Some(("reset", None))).await?;
        extra.extend(
            live_write(
                rt,
                input.live,
                &end_fields(Some(run_failure(&input, task.id, "reset", None))),
            )
            .await?,
        );
        let outcome = failed_outcome("reset", "A queued reset started a new context", None);
        rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // 边界上先看 inbox：排队的 reset 胜过本轮的 handoff，当前 run 以 reset 结算。
    let inbox = rt
        .conversation_document(inbox::INBOX_KIND)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(doc) = &inbox {
        let items = inbox::items_of(&doc.value);
        if items.iter().any(inbox::is_reset) {
            return end_at_queued_reset(rt, &input, task, &cp, doc, &items, &model, attempt, turns)
                .await;
        }
        // postTools 边界：落排队的 write + steer（不选 followUp）；选中的 steer 加入本轮 run 的
        // `inputs`，在下一步（下一次请求）生效。落地之后才轮 maxTurns / terminate / 下一次请求。
        let head = latest_head(rt, input.conversation).await;
        let plan = inbox::plan_boundary(
            &items,
            inbox::BoundaryAt::PostTools,
            inbox::QueueMode::default(),
            inbox::QueueMode::default(),
            head,
        );
        if !plan.appends.is_empty() || !plan.stale.is_empty() {
            apply_post_tools_boundary(rt, &input, task, doc, &plan, &model, attempt, turns).await?;
        }
    }

    // 到 maxTurns 上限：这一轮工具照跑，run 以 unanswered + turn_limit 结束。
    if let Some(max_turns) = backend.max_turns() {
        if turns >= max_turns {
            let detail = if turns == 1 {
                "1 turn".to_string()
            } else {
                format!("{turns} turns")
            };
            let message = format!("The run reached the conversation's maxTurns ({detail})");
            end_unanswered(
                rt,
                &input,
                task.id,
                "turn_limit",
                Some(detail),
                message,
                Vec::new(),
                Vec::new(),
            )
            .await?;
            return Ok(());
        }
    }

    // 全 terminate：run 在 handoff（如果有）之后结束，答案是工具调用那条 assistant。
    if terminate {
        let answer = latest_tool_assistant(rt, input.conversation, input.submission)
            .await
            .unwrap_or(input.entry_id);
        let mut result = json!({ "entryId": answer });
        if handoff {
            if let Some(last) = latest_reset_id(rt, input.conversation).await {
                // spec §7.2 `RunSummary.last`：terminate 轮的 last 是它的 handoff 的 reset。
                result["last"] = json!(last);
            }
        }
        let extra = live_write(rt, input.live, &end_fields(None)).await?;
        let outcome = json!({ "status": "completed", "result": result });
        rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // 否则回到 request 开下一轮；带 handoff 时下一次请求就在新上下文（reset 已在上面落下）。
    let extra = live_write(rt, input.live, &[("generation", None)]).await?;
    let next = NextState::Running {
        checkpoint: json!({ "phase": PHASE_REQUEST, "attempt": attempt, "model": model }),
    };
    rt.commit_with(Some(next), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// 活动范围起点：最新一条带 `head` 的 entry 的 head。
async fn latest_head(rt: &TaskRuntime, conversation: Id) -> Option<Id> {
    let entries = rt
        .entries(conversation, TRANSCRIPT_ENTRY_LIMIT)
        .await
        .ok()?;
    entries
        .iter()
        .rev()
        .find_map(|entry| entry.get("head").and_then(Value::as_i64))
}

fn stamp_model_timestamps(model: &Value, now: u64) -> Value {
    let Some(messages) = model.as_array() else {
        return model.clone();
    };
    Value::Array(
        messages
            .iter()
            .map(|message| {
                let mut message = message.clone();
                if message.get("timestamp").is_none() {
                    if let Some(object) = message.as_object_mut() {
                        object.insert("timestamp".to_string(), json!(now));
                    }
                }
                message
            })
            .collect(),
    )
}

/// 把 `extra_inputs` 追加进 `pi.live.run.inputs`（去重），返回一条 live 改字段写。
async fn run_with_inputs(
    rt: &TaskRuntime,
    live_id: Id,
    extra_inputs: &[Id],
) -> Result<Vec<StorageWrite>, String> {
    let Some(document) = rt.document(live_id).await.map_err(|error| error.to_string())? else {
        return Ok(Vec::new());
    };
    let mut run = document
        .value
        .get("run")
        .cloned()
        .unwrap_or_else(|| json!({ "inputs": [], "turns": 0 }));
    let mut inputs: Vec<Id> = run
        .get("inputs")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    for id in extra_inputs {
        if !inputs.contains(id) {
            inputs.push(*id);
        }
    }
    run["inputs"] = json!(inputs);
    Ok(vec![generation::live_fields_change(
        live_id,
        &document,
        &[("run", Some(run))],
    )
    .map_err(|error| error.to_string())?])
}

/// 把一次 postTools 边界选择落地：append 选中的 write / steer entry，放置对应 submission，
/// 把选中的 steer 追加进本轮 `run.inputs`，写回剩余 inbox。之后 run 继续到下一次请求。
#[allow(clippy::too_many_arguments)]
async fn apply_post_tools_boundary(
    rt: &TaskRuntime,
    input: &GenerationInput,
    _task: &TaskRecord,
    doc: &crate::StoredDocument,
    plan: &inbox::BoundaryPlan,
    model: &Value,
    attempt: u64,
    _turns: u64,
) -> Result<(), String> {
    let now = rt.now_ms().max(0) as u64;
    let doc_id = doc
        .record
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "pi.inbox record has no id".to_string())?;
    let remaining = serde_json::to_value(&plan.remaining).map_err(|error| error.to_string())?;
    let mut extra = vec![generation::live_fields_change(
        doc_id,
        doc,
        &[("items", Some(remaining))],
    )
    .map_err(|error| error.to_string())?];

    // entry id 先 mint：entry、submission 放置、run.inputs 要在**同一次提交**里落。
    let mut entry_ids = Vec::with_capacity(plan.appends.len());
    for (_, draft) in &plan.appends {
        let entry_id = rt.mint_id().await.map_err(|error| error.to_string())?;
        extra.push(StorageWrite::Entry(minted_entry(
            input.conversation,
            entry_id,
            draft,
            now,
        )));
        entry_ids.push(entry_id);
    }
    for ((submission_id, _), entry_id) in plan.appends.iter().zip(entry_ids.iter()) {
        let Some(mut record) = rt
            .submission(*submission_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        let is_user = plan.users.contains(submission_id);
        record["status"] = json!(if is_user { "placed" } else { "done" });
        record["entry"] = json!(entry_id);
        if !is_user {
            if let Some(notify) = record.get("notify").cloned() {
                if let Some(task_write) = notify_task_write(rt, &notify, &record, now).await? {
                    extra.push(task_write);
                }
            }
        }
        extra.push(StorageWrite::Submission(record));
    }
    for id in &plan.stale {
        if let Some(mut record) = rt.submission(*id).await.map_err(|error| error.to_string())? {
            record["status"] = json!("unanswered");
            record["reason"] = json!("stale");
            if let Some(notify) = record.get("notify").cloned() {
                if let Some(task_write) = notify_task_write(rt, &notify, &record, now).await? {
                    extra.push(task_write);
                }
            }
            extra.push(StorageWrite::Submission(record));
        }
    }
    extra.extend(run_with_inputs(rt, input.live, &plan.users).await?);
    let next = NextState::Running {
        checkpoint: json!({ "phase": PHASE_REQUEST, "attempt": attempt, "model": model }),
    };
    rt.commit_with(Some(next), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// 边界上落地排队的 reset（spec §8.5 的 `postTools` 队首 reset）：
///
/// 1. 追加 reset entry（head=`self`），把它从 inbox 删掉；
/// 2. 它自己的 submission 结算 `done`；
/// 3. 当前 run 结束，输入以 `unanswered` + reason `reset` 结算，旧 entry 原样留着。
#[allow(clippy::too_many_arguments)]
async fn end_at_queued_reset(
    rt: &TaskRuntime,
    input: &GenerationInput,
    task: &TaskRecord,
    cp: &Value,
    doc: &crate::StoredDocument,
    items: &[InboxItem],
    model: &Value,
    attempt: u64,
    turns: u64,
) -> Result<(), String> {
    let mut drafts = Vec::new();
    let mut placed_submissions = Vec::new();
    let mut remaining = Vec::new();
    for item in items {
        match item {
            InboxItem::Write { id, entry }
                if entry.get("head").and_then(Value::as_str) == Some("self") =>
            {
                let mut fields = entry.as_object().cloned().unwrap_or_default();
                fields.insert("head".to_string(), json!("self"));
                let kind = fields
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("pi.reset")
                    .to_string();
                drafts.push(EntryDraft::new(kind, Value::Object(fields)));
                placed_submissions.push(*id);
            }
            other => remaining.push(other.clone()),
        }
    }
    let doc_id = doc
        .record
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "pi.inbox record has no id".to_string())?;
    let inbox_write = generation::live_fields_change(
        doc_id,
        doc,
        &[("items", Some(json!(remaining)))],
    )
    .map_err(|error| error.to_string())?;
    let next = NextState::Running {
        checkpoint: json!({
            "phase": PHASE_TOOLS,
            "executed": true,
            "reset_placed": true,
            "attempt": attempt,
            "model": model,
            "turns": turns,
            "terminate": cp.get("terminate").and_then(Value::as_bool).unwrap_or(false),
            "handoff": cp.get("handoff").and_then(Value::as_bool).unwrap_or(false),
        }),
    };
    let committed = rt
        .commit_with(Some(next), drafts, vec![inbox_write])
        .await
        .map_err(|error| error.to_string())?;
    // 把排队的 reset submission 结算 `done`（write done = entry，不含 answer）。
    let mut submission_writes = Vec::new();
    for (index, submission_id) in placed_submissions.iter().enumerate() {
        if let Some(entry_id) = committed.entry_ids.get(index) {
            if let Some(mut record) = rt
                .submission(*submission_id)
                .await
                .map_err(|error| error.to_string())?
            {
                let status = record.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "done" && status != "unanswered" {
                    record["status"] = json!("done");
                    record["entry"] = json!(entry_id);
                    submission_writes.push(StorageWrite::Submission(record));
                }
            }
        }
    }
    let mut extra =
        settle_run_inputs(rt, input.live, task.id, None, Some(("reset", None))).await?;
    extra.extend(
        live_write(
            rt,
            input.live,
            &end_fields(Some(run_failure(input, task.id, "reset", None))),
        )
        .await?,
    );
    extra.extend(submission_writes);
    let outcome = failed_outcome("reset", "A queued reset started a new context", None);
    rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// 会话当前最新的 head 标记那条 entry 的 id（reset / compaction 的区间下界）。
/// 工具轮跑完后它就是刚追加的 handoff reset。
async fn latest_reset_id(rt: &TaskRuntime, conversation: Id) -> Option<Id> {
    let entries = rt.entries(conversation, TRANSCRIPT_ENTRY_LIMIT).await.ok()?;
    entries
        .iter()
        .rev()
        .find_map(|entry| entry.get("head").and_then(Value::as_i64))
}

/// 这一轮工具调用对应的 assistant entry（`submissionId` 匹配、stopReason=toolUse）。
async fn latest_tool_assistant(
    rt: &TaskRuntime,
    conversation: Id,
    _submission: Id,
) -> Option<Id> {
    let entries = rt.entries(conversation, TRANSCRIPT_ENTRY_LIMIT).await.ok()?;
    entries.iter().rev().find_map(|entry| {
        if entry.get("kind").and_then(Value::as_str) != Some("pi.assistant") {
            return None;
        }
        let has_tool_call = entry
            .get("model")
            .and_then(Value::as_array)
            .is_some_and(|messages| {
                messages.iter().any(|message| {
                    message
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                block.get("type").and_then(Value::as_str) == Some("toolCall")
                            })
                        })
                })
            });
        if has_tool_call {
            entry.get("id").and_then(Value::as_i64)
        } else {
            None
        }
    })
}

// ── retry ─────────────────────────────────────────────────────────────

async fn phase_retry(
    _backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let attempt = attempt_of(task);
    let until = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("until"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if until > rt.now_ms().max(0) as u64 {
        // 提前醒：同一 checkpoint 再睡。
        rt.sleep_until(until, checkpoint(task).cloned().unwrap_or(Value::Null))
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    let next = NextState::Running {
        checkpoint: json!({ "phase": PHASE_PREPARE, "attempt": attempt + 1 }),
    };
    rt.commit_state(next).await.map_err(|error| error.to_string())?;
    Ok(())
}

// ── poll ──────────────────────────────────────────────────────────────

async fn phase_poll(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let attempt = cp.get("attempt").and_then(Value::as_u64).unwrap_or(1);
    let model = cp.get("model").cloned().unwrap_or(Value::Null);
    let handle = cp.get("handle").cloned().unwrap_or(Value::Null);
    let poll_at = cp.get("pollAt").and_then(Value::as_u64).unwrap_or(0);
    if task.restarts.is_some() {
        return interrupted(backend, task, rt, &input, attempt).await;
    }
    if poll_at > rt.now_ms().max(0) as u64 {
        rt.sleep_until(poll_at, cp).await.map_err(|e| e.to_string())?;
        return Ok(());
    }
    if backend.resolve_model(&model).is_none() {
        let message = "Model is not available".to_string();
        end_unanswered(
            rt,
            &input,
            task.id,
            "no_model",
            Some("no_model".to_string()),
            message,
            Vec::new(),
            Vec::new(),
        )
        .await?;
        return Ok(());
    }
    let message = match backend.fetch_deferred(&model, handle).await {
        Ok(message) => message,
        Err(error) => {
            json!({ "role": "assistant", "content": [], "stopReason": "error", "errorMessage": error, "retryable": true })
        }
    };
    classify(backend, rt, &input, attempt, &model, None, message, Some(poll_at)).await
}

// ── finish / drain（无 hook 直通） ────────────────────────────────────

async fn end_answered(
    rt: &TaskRuntime,
    task: &TaskRecord,
    answer: Id,
) -> Result<(), String> {
    let input = input_of(task)?;
    let mut extra = settle_run_inputs(rt, input.live, task.id, Some(answer), None).await?;
    extra.extend(live_write(rt, input.live, &end_fields(None)).await?);
    let outcome = json!({ "status": "completed", "result": { "entryId": answer } });
    rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn phase_finish(
    _backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let answer = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("run"))
        .and_then(|run| run.get("answer"))
        .and_then(Value::as_i64)
        .unwrap_or_else(|| task.input.get("entryId").and_then(Value::as_i64).unwrap_or(0));
    end_answered(rt, task, answer).await
}

async fn phase_drain(
    _backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let answer = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("answer"))
        .and_then(Value::as_i64)
        .unwrap_or_else(|| task.input.get("entryId").and_then(Value::as_i64).unwrap_or(0));
    end_answered(rt, task, answer).await
}

// ── abort ─────────────────────────────────────────────────────────────

async fn abort_handler(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    // 轮询中的延后响应：取消它（失败只记不改结局）。
    if phase_of(task) == PHASE_POLL {
        let model = model_of(task);
        let handle = checkpoint(task)
            .and_then(|checkpoint| checkpoint.get("handle"))
            .cloned()
            .unwrap_or(Value::Null);
        let _ = backend.cancel_deferred(&model, handle).await;
    }
    let mut extra =
        settle_run_inputs(rt, input.live, task.id, None, Some(("aborted", None))).await?;
    extra.extend(live_write(rt, input.live, &end_fields(None)).await?);
    let outcome = json!({ "status": "aborted" });
    rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// ── TaskSpec 装配 ─────────────────────────────────────────────────────

/// 构造 `pi.generation` 的 [`TaskSpec`]（版本 3）。只装 7 个相位；`afterTools` / `yield`
/// 属于 C4 #147，未落地（checkpoint 形状留着，但没有 handler）。
pub fn generation_spec(backend: Arc<dyn GenerationBackend>) -> Arc<TaskSpec> {
    fn of<F>(backend: Arc<dyn GenerationBackend>, f: F) -> Arc<dyn PhaseHandler>
    where
        F: Fn(Arc<dyn GenerationBackend>, TaskRecord, TaskRuntime) -> crate::tasks::defs::HandlerFut
            + Send
            + Sync
            + 'static,
    {
        Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
            let backend = backend.clone();
            f(backend, task, rt)
        }))
    }
    let phases = vec![
        (
            PHASE_PREPARE.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_prepare(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_REQUEST.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_request(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_RETRY.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_retry(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_POLL.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_poll(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_TOOLS.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_tools(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_FINISH.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_finish(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_DRAIN.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_drain(b, &task, &rt).await })
            }),
        ),
    ];
    let abort = Arc::new(FnAbort(move |task: TaskRecord, rt: TaskRuntime| {
        let backend = backend.clone();
        Box::pin(async move { abort_handler(backend, &task, &rt).await })
            as crate::tasks::defs::HandlerFut
    }));
    Arc::new(TaskSpec::new("pi.generation", 3, phases, abort))
}

/// 这一轮跑完后 runner 看到的结果。
#[derive(Clone, Debug)]
pub struct GenerationOutcome {
    /// 任务的终态 outcome（`completed` / `failed` / `aborted`）。
    pub outcome: Value,
    /// 答上的那条 entry（`completed` 时）。
    pub entry_id: Option<Id>,
}

/// 把一条 `pi.generation` 任务从当前 checkpoint 驱动到终态（**只驱动这一条**，不扫别的任务）。
///
/// 用 [`Scheduler::open_scoped`] + [`Scheduler::run_task_now`]：相位边界规则（含「同一 checkpoint
/// 无进度 → faulted」）复用 A2 的 `run_loop`，但只作用于 `task_id` 这一条，不去扫整库。
pub async fn drive_to_end(
    scheduler: &Arc<Scheduler>,
    task_id: Id,
    clock: Arc<dyn Clock>,
) -> Result<GenerationOutcome, String> {
    loop {
        let record = scheduler
            .host()
            .load(task_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("generation task {task_id} disappeared"))?;
        let st = status(&record).map_err(|error| error.to_string())?;
        // 带 abort mark 的任务要跑 abort handler（否则 run_loop 按规则 3 直接停，drive 会空转）。
        let mode = if record.abort_requested {
            crate::tasks::runtime::InvocationMode::Abort
        } else {
            crate::tasks::runtime::InvocationMode::Run
        };
        match st {
            TaskStatus::Terminal => {
                let outcome = record.state.get("outcome").cloned().unwrap_or(Value::Null);
                let entry_id = outcome
                    .get("result")
                    .and_then(|result| result.get("entryId"))
                    .and_then(Value::as_i64);
                return Ok(GenerationOutcome { outcome, entry_id });
            }
            TaskStatus::Sleeping => {
                if let Some(until) = sleep_deadline(&record) {
                    if until > clock.now_ms() {
                        clock.wait_until(until).await;
                    }
                }
                scheduler
                    .run_task_now(task_id, mode)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            TaskStatus::Completing => {
                // 没有 owned 子任务的 generation 不应 hold；保守地当终态处理。
                let outcome = record.state.get("outcome").cloned().unwrap_or(Value::Null);
                return Ok(GenerationOutcome {
                    outcome,
                    entry_id: None,
                });
            }
            TaskStatus::Pending | TaskStatus::Running | TaskStatus::Waiting => {
                scheduler
                    .run_task_now(task_id, mode)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
    }
}

/// 建一条新的 `pi.generation` 任务（version 3）并把 `pi.live.run` 指向它。
///
/// 一轮的输入落进 task.input；`run` 落进 `pi.live`（会话级单例，没有就新建）。
pub async fn start(
    session: &Session,
    scheduler: &Arc<Scheduler>,
    input: &GenerationInput,
) -> Result<Id, String> {
    let task = scheduler
        .host()
        .create(crate::session::tasks::NewTask {
            conversation_id: input.conversation,
            kind: "pi.generation".to_string(),
            version: 3,
            input: serde_json::to_value(input).map_err(|error| error.to_string())?,
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint: json!({ "phase": PHASE_PREPARE, "attempt": input.attempt }),
        })
        .await
        .map_err(|error| error.to_string())?;
    let snapshot = session
        .snapshot(input.live)
        .await
        .map_err(|error| error.to_string())?;
    let run_inputs: Vec<Id> = if input.inputs.is_empty() {
        vec![input.submission]
    } else {
        input.inputs.clone()
    };
    let run = json!({
        "taskId": task.id,
        "inputs": run_inputs,
        "turns": 0,
    });
    let writes = run_start_writes(input.live, input.conversation, snapshot.as_ref(), run)?;
    if !writes.is_empty() {
        session
            .commit(writes, crate::session::CommitOptions::default())
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(task.id)
}

/// 一次完整的生成 run：建/接管 generation 任务 → 驱动到终态 → 结算 submission。
///
/// 生产路径（Sessions 的 turn 驱动）调它；`pi.live.run.taskId` 指向一个还活着的 generation 时
/// 接管它（先做单条崩溃对账），否则开一条新的。
pub async fn run_generation(
    session: Arc<Session>,
    clock: Arc<dyn Clock>,
    backend: Arc<dyn GenerationBackend>,
    input: GenerationInput,
) -> Result<GenerationOutcome, String> {
    let registry = generation_registry(backend);
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock.clone(),
        registry,
        crate::tasks::limit::RestartLimit::default(),
    )
    .await
    .map_err(|error| error.to_string())?;
    let resume = match current_run_task(&session, input.live).await {
        Some(id) => match scheduler.host().load(id).await.map_err(|e| e.to_string())? {
            Some(record) if !matches!(status(&record), Ok(TaskStatus::Terminal)) => Some(id),
            _ => None,
        },
        None => None,
    };
    let mut task_id = match resume {
        Some(id) => {
            scheduler.reconcile_task(id).await.map_err(|e| e.to_string())?;
            id
        }
        None => start(&session, &scheduler, &input).await?,
    };
    // final boundary 可能在同一提交里起了后继 generation（选中的 steer / followUp）。它属于
    // 同一次「run 的延续」，这里接着把它驱动到终态（spec §6 final boundary）。
    loop {
        let outcome = drive_to_end(&scheduler, task_id, clock.clone()).await?;
        let successor = current_run_task(&session, input.live).await;
        match successor {
            Some(next) if next != task_id => {
                match scheduler.host().load(next).await.map_err(|e| e.to_string())? {
                    Some(record) if !matches!(status(&record), Ok(TaskStatus::Terminal)) => {
                        task_id = next;
                        continue;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        settle_outcome(&session, input.submission, &outcome).await?;
        return Ok(outcome);
    }
}

/// 用给定 backend 建一个只含 `pi.generation` 的 registry。
pub fn generation_registry(backend: Arc<dyn GenerationBackend>) -> Arc<dyn TaskRegistry> {
    Arc::new(StaticRegistry::new(vec![generation_spec(backend)]))
}

/// 按终态 outcome 结算 submission：`completed` → done；`failed` → 读 reason 后 unanswered。
pub async fn settle_outcome(
    session: &Session,
    submission: Id,
    outcome: &GenerationOutcome,
) -> Result<(), String> {
    let status = outcome
        .outcome
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status == "completed" {
        if let Some(answer) = outcome.entry_id {
            settle_submission(session, submission, answer)
                .await
                .map_err(|error| error.to_string())?;
        }
        return Ok(());
    }
    let reason = outcome
        .outcome
        .get("error")
        .and_then(|error| error.get("detail"))
        .and_then(|detail| detail.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or(if status == "aborted" { "aborted" } else { "model_error" })
        .to_string();
    fail_submission(session, submission, &reason, None)
        .await
        .map_err(|error| error.to_string())
}

/// 读 `pi.live` 里当前 run 指向的 generation 任务（会话正在跑时才有）。
pub async fn current_run_task(session: &Session, live: Id) -> Option<Id> {
    let document = session.snapshot(live).await.ok().flatten()?;
    let _: LiveState = serde_json::from_value(document.value.clone()).ok()?;
    document
        .value
        .get("run")
        .and_then(|run| run.get("taskId"))
        .and_then(Value::as_i64)
}

/// 确保 `pi.live` 存在并在其中写入 `run`（开轮 / 接管时用）。返回是否需要新建文档。
pub fn run_start_writes(
    live: Id,
    conversation: Id,
    snapshot: Option<&crate::StoredDocument>,
    run: Value,
) -> Result<Vec<StorageWrite>, String> {
    match snapshot {
        None => {
            let record = generation::live_record(live, conversation);
            Ok(vec![StorageWrite::DocumentCreate {
                id: live,
                record,
                content: crate::DocumentContent::Base {
                    version: 0,
                    value: json!({ "run": run }),
                },
            }])
        }
        Some(document) => Ok(vec![generation::live_fields_change(
            live,
            document,
            &[("run", Some(run))],
        )
        .map_err(|error| error.to_string())?]),
    }
}
