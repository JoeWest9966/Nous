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

use crate::actor::Actor;
use crate::harness::clock::Clock;
use crate::harness::compaction;
use crate::harness::generation::{self, RetryPolicy};
use crate::harness::inbox::{self, InboxItem};
use crate::harness::live::LiveState;
use crate::session::commands::{fail_submission, settle_submission};
use crate::session::tasks::NewTask;
use crate::session::Session;
use crate::tasks::defs::{FnPhase, PhaseHandler, StaticRegistry, TaskRegistry, TaskSpec};
use crate::tasks::generation_hooks::{
    after_tools_terminate, HookAsk, HookTask, GenerationHook, GenerationHookRegistry, YieldAnswer,
};
use crate::tasks::hooks::{hook_snapshot, HookApi, HookError, ToolHookRegistry};
use crate::tasks::tool::{ToolBackend, ToolCallSpec, TOOL_TASK, TOOL_TASK_VERSION, tool_spec};
use crate::tasks::signals;
use crate::tasks::limit;
use crate::tasks::runtime::{EntryDraft, TaskRuntime};
use crate::tasks::scheduler::Scheduler;
use crate::tasks::signals::{SignalState, SignalToken};
use crate::tasks::state::{checkpoint, sleep_deadline, status, JoinPolicy, NextState, TaskStatus};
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
    /// 全部结算）。空 = 只有 `submission` 自己（D1 #150）。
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
    /// 写这一轮 entry 的 actor（#158 接线：生产路径把组装根的 actor 带进来）。
    /// 旧任务 / 旧记录没有这个键，缺省就是 `None`（不盖章，而不是伪造一个）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Actor>,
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
    /// 工具结果自报的 `usage`（spec §8.4 / §8.6）：随结果留在 entry 上，并由提交点记进
    /// `pi.usage.tools[<工具名>]`（与那条 `pi.tool-result` 同一个提交）。
    pub usage: Option<Value>,
}

impl ToolExecution {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: text.into(),
            is_error: false,
            control: None,
            usage: None,
        }
    }
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: text.into(),
            is_error: true,
            control: None,
            usage: None,
        }
    }
    /// 附带一个 post-tools 控制（工具想要结束本轮 / 开新上下文）。
    pub fn with_control(mut self, control: ToolControl) -> Self {
        self.control = Some(control);
        self
    }
    /// 附带工具结果自报的 `usage`（记账原语 `pi.usage.tools[<工具名>]`）。
    #[must_use]
    pub fn with_usage(mut self, usage: Value) -> Self {
        self.usage = Some(usage);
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

    /// pi-ai 建好 provider 请求体之后、发出之前的那一步（C4 #147 的 `beforeProviderRequest`
    /// 接缝）。默认把 `{ model, messages }` 当请求体。
    fn build_provider_request(&self, model: &Value, messages: &[Value]) -> Value {
        json!({ "model": model, "messages": messages })
    }

    /// 发一次请求。`body` 已经过 `beforeProviderRequest` 链（可能被替换）。
    ///
    /// 默认从 `body.messages` 取回消息列表后走 [`stream`](Self::stream)；真 provider 适配器可以
    /// 覆写成「把这份 body 原样送给 pi-ai」。
    async fn stream_body(
        &self,
        model: &Value,
        body: Value,
        prefill: Option<String>,
    ) -> Result<Value, String> {
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.stream(model, messages, prefill).await
    }

    /// 轮询一个延后响应。仍延后 → 返回 `stopReason:"deferred"` 的消息；完成 → 终态消息。
    async fn fetch_deferred(&self, model: &Value, handle: Value) -> Result<Value, String>;

    /// 取消一个不会再被轮询的延后响应（默认无害）。
    async fn cancel_deferred(&self, _model: &Value, _handle: Value) -> Result<(), String> {
        Ok(())
    }

    /// 跑一次工具调用。
    async fn execute_tool(&self, name: &str, arguments: Value) -> ToolExecution;

    /// 工具轮里每个调用是否「这次请求没提供它」（spec §8.2 `unoffered`）。
    ///
    /// #160 A：装了 [`ToolMachinery`] 的生产路径用它把 unoffered 标进 `pi.tool` 任务的
    /// input（任务机器据此 settle `tool_unavailable`、不解析名字）。缺省全 false：
    /// 库层假 backend 不设这层门。
    async fn unoffered_tool_calls(&self, calls: &[Value]) -> Result<Vec<bool>, String> {
        Ok(vec![false; calls.len()])
    }

    /// 一轮工具开始时（#158：生产路径把 `pi.live.tools` 的入场写在这里）。
    ///
    /// 默认什么也不做：假 backend / 没有 live 的判据不需要工具槽。真 provider 适配器用它在
    /// **第一次执行前**把整轮槽一次提交成 `pending`（D4 #153 的提交纪律）。
    async fn begin_tool_round(&self, _calls: &[Value]) -> Result<(), String> {
        Ok(())
    }

    /// 跑一次工具调用，带上调用 id（工具槽 / 进度发布器要用）。默认转 [`execute_tool`](Self::execute_tool)。
    async fn execute_tool_with(
        &self,
        _call_id: &str,
        name: &str,
        arguments: Value,
    ) -> ToolExecution {
        self.execute_tool(name, arguments).await
    }

    /// 一轮工具结束时（#158：真适配器在这里删 `pi.live.tools`）。
    async fn end_tool_round(&self) -> Result<(), String> {
        Ok(())
    }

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

    /// 模型的窗口信息 `(contextWindow, maxTokens)`；不认识的模型 / 未接线返回 `None`。
    ///
    /// 压缩的阻塞 / 后台阈值只在 `contextWindow > 0` 时生效（与上游同一条），所以默认 `None`
    /// 等于「这个 backend 不参与自动压缩」——A3 的旧假 backend 一行不改也不会被压缩干扰。
    fn model_window(&self, _model: &Value) -> Option<(u64, u64)> {
        None
    }

    /// 全局压缩设置（harness 的 `settings.compaction`）。默认全空（取 `CompactionPolicy` 默认值）。
    fn compaction_settings(&self) -> crate::harness::compaction::CompactionSettings {
        crate::harness::compaction::CompactionSettings::default()
    }

    /// 摘要请求：一次独立的朴素流式调用（无工具、system+user 两条），返回 assistant message JSON。
    ///
    /// 默认落到 [`stream`](GenerationBackend::stream)（判据的假 backend 可覆写以区分聊天与摘要）。
    async fn summarize(
        &self,
        model: &Value,
        messages: Vec<Value>,
        _max_tokens: u64,
    ) -> Result<Value, String> {
        self.stream(model, messages, None).await
    }

    /// `beforeCompact` 的接缝（spec §7.2）：范围选定后、摘要前问一次，第一个决策获胜。
    ///
    /// **扩展侧协议归 C4**（票面边界）：默认无决策（照常摘要）。C4 把钩子表接到这里即可。
    async fn before_compact(
        &self,
        _range: &compaction::CompactionRange,
    ) -> Option<compaction::CompactionDecision> {
        None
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

/// 在现有 `generation` 上打一个 park 标记（`#159` 第 3 条）。
///
/// `sleeping` / `waiting` 是**加法字段**：睡 / 等的那一刻写，醒来 / 等齐时删。这里只改这两个
/// 键，不动 `attempt` / `startedAt` / `message`（partial 提交可能刚写过它们）。睡 / 等时清掉
/// `message` / `retry` / `deferred`：park 的生成不流式，残留的半截与退避点会误导客户端；
/// 需要 `retry` / `deferred` 的调用点在 `extra` 里显式写回。
fn generation_park(
    current: &Value,
    attempt: u64,
    sleeping: Option<Value>,
    waiting: Option<Value>,
    extra: &[(&str, Option<Value>)],
) -> Value {
    let mut generation = current
        .get("generation")
        .filter(|generation| generation.is_object())
        .cloned()
        .unwrap_or_else(|| json!({ "attempt": attempt }));
    if !generation.get("attempt").is_some_and(Value::is_u64) {
        generation["attempt"] = json!(attempt);
    }
    if sleeping.is_some() || waiting.is_some() {
        if let Some(object) = generation.as_object_mut() {
            object.remove("message");
            object.remove("retry");
            object.remove("deferred");
        }
    }
    for (key, value) in [("sleeping", sleeping), ("waiting", waiting)] {
        if let Some(object) = generation.as_object_mut() {
            match value {
                Some(value) => {
                    object.insert(key.to_string(), value);
                }
                None => {
                    object.remove(key);
                }
            }
        }
    }
    if let Some(object) = generation.as_object_mut() {
        for (key, value) in extra {
            match value {
                Some(value) => {
                    object.insert((*key).to_string(), value.clone());
                }
                None => {
                    object.remove(*key);
                }
            }
        }
    }
    generation
}

/// 写 `generation.sleeping` / `generation.waiting` 的一次提交（与任务状态同一次）。
async fn write_generation_park(
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
    sleeping: Option<Value>,
    waiting: Option<Value>,
    extra: &[(&str, Option<Value>)],
) -> Result<Vec<StorageWrite>, String> {
    let live = LiveDoc::read(rt, input.live).await?;
    let current = live.value();
    let generation = generation_park(&current, attempt, sleeping, waiting, extra);
    live.write(input.conversation, &[("generation", Some(generation))])
}

/// 槽上记着的这次调用的结果 entry（`pi.live.tools[].entry`）。
fn slot_entry(live: &Value, call_id: &str) -> Option<Id> {
    live.get("tools")
        .and_then(Value::as_array)?
        .iter()
        .find(|slot| slot.get("callId").and_then(Value::as_str) == Some(call_id))?
        .get("entry")
        .and_then(Value::as_i64)
}

/// 凭槽上的 `entry` 找到那条已经提交的 `pi.tool-result`（#159 第 3 条：崩溃重开不重跑）。
///
/// 只有 id 对得上、kind 对得上、`toolCallId` 也同一次调用时才复用；任一对不上就当没有 ——
/// 宁可重跑一次（replay-safe 的幂等键会兜住副作用），也不拿错的结果冒充。
fn stored_tool_result(
    entries: &[Value],
    entry_id: Id,
    call_id: &str,
) -> Option<(Value, Option<Value>)> {
    let entry = entries.iter().find(|entry| {
        entry.get("id").and_then(Value::as_i64) == Some(entry_id)
            && entry.get("kind").and_then(Value::as_str) == Some("pi.tool-result")
    })?;
    let message = entry
        .get("model")
        .and_then(Value::as_array)
        .and_then(|messages| messages.first())?
        .clone();
    if message.get("toolCallId").and_then(Value::as_str) != Some(call_id) {
        return None;
    }
    let usage = message
        .get("usage")
        .cloned()
        .filter(|usage| !usage.is_null());
    Some((message, usage))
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

/// **final / postTools 两个边界共用的放置 + 结算段**（坏味道 4 的提取）：
///
/// ① 铸好的 entry 写（调用方先 mint —— final 的答案 entry 与 postTools 的顺序约束不同）；
/// ② 选中的 submission 放置（write → done，input → placed）；③ stale 结算 unanswered；
/// ④ 剩余 inbox 写回 `items`。四处逐行重复过一次，提成这一处。
#[allow(clippy::too_many_arguments)]
async fn settle_boundary(
    rt: &TaskRuntime,
    plan: &inbox::BoundaryPlan,
    entries: Vec<StorageWrite>,
    entry_ids: Vec<Id>,
    doc: Option<&crate::StoredDocument>,
    now: u64,
) -> Result<Vec<StorageWrite>, String> {
    let mut writes = entries;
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
    if let Some(doc) = doc {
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
    Ok(writes)
}

/// final 边界最多重来几次：见 [`apply_final_boundary`] 的决策区说明。
const BOUNDARY_ATTEMPTS: u32 = 5;

/// 一次边界尝试的结果：写完 / 世界变了重来 / 真错。
enum BoundaryAttempt {
    Done,
    Retry,
    Failed(String),
}

/// **final 边界**（spec §6）：答案 entry + 结算本轮输入 + 放下排队项 +
/// （有选中 user 时）**同一提交**里起后继 generation。
///
/// `answer_entry` 为 `None` 表示答案 entry **已经**落过（`yield` 相位里它先落、任务再决定它是否
/// 成立），这一次只放边界。后继任务的 `pi.live.run` 指向它、`inputs` 是选中的 user submission；
/// `run_generation` 会继续驱动它。没有选中 user 时删掉 `run`，会话回到 idle。
///
/// ## 为什么是**决策区**（先取会话级印章、写时比对、不等就重来）
///
/// 边界要读三样东西（`pi.inbox`、活动范围 head、`pi.live`）—— 都是**本会话**的，再把
/// 「放哪些项 + 结算哪些输入 + 起不起后继」写成**一次**提交。准入（`harness::submissions::admit`，
/// `POST /messages` 走它）是**另一条提交**：它能在「边界读完 inbox」与「边界落库」之间插进来
/// 一条排队的用户输入。那时边界照旧提交「inbox 空的结论」，排队项就永远留在 `pi.inbox` 里
/// 没人放 —— 用户的话丢了（`#160` F：`faux_scenarios` 的 `multi-message` 连发两条即复现）。
///
/// 上游用事务解决（读与写同一个 `tx`）；本库的提交是一批写，所以用同一条纪律：读之前取
/// **会话级** `ConversationStamp`（`#160` E 收尾），提交时比对 —— 本会话被碰（或全作废水位
/// 前进）才作废重来。印章是会话级的：多会话并发时（32 条轮次同时收尾），全库印章会让
/// 彼此无关的提交烧掉对方的重试预算，把能完成的轮次判死。
///
/// 重试会烧掉几个 entry / 任务 id（`mint_id` 只推进内存分配器，不落盘），没有别的副作用。
async fn apply_final_boundary(
    rt: &TaskRuntime,
    input: &GenerationInput,
    model: &Value,
    answer_entry: Option<Value>,
    answer_id: Id,
    last: Option<Id>,
) -> Result<(), String> {
    for attempt in 0..BOUNDARY_ATTEMPTS {
        // 印章必须先于任何读：它不是「读过之后再看一眼」，而是「这些读属于哪一版世界」。
        let stamp = rt.conversation_world().await.map_err(|error| error.to_string())?;
        match final_boundary_once(rt, stamp, input, model, &answer_entry, answer_id, last).await {
            BoundaryAttempt::Done => return Ok(()),
            BoundaryAttempt::Retry if attempt + 1 < BOUNDARY_ATTEMPTS => continue,
            BoundaryAttempt::Retry => {
                return Err(format!(
                    "final boundary kept racing with a concurrent write to conversation {} {} times",
                    input.conversation, BOUNDARY_ATTEMPTS
                ))
            }
            BoundaryAttempt::Failed(message) => return Err(message),
        }
    }
    Err("final boundary made no attempt".to_string())
}

#[allow(clippy::too_many_arguments)]
async fn final_boundary_once(
    rt: &TaskRuntime,
    stamp: crate::session::ConversationStamp,
    input: &GenerationInput,
    model: &Value,
    answer_entry: &Option<Value>,
    answer_id: Id,
    last: Option<Id>,
) -> BoundaryAttempt {
    match build_final_boundary(rt, input, model, answer_entry.clone(), answer_id, last).await {
        Err(message) => BoundaryAttempt::Failed(message),
        Ok((writes, outcome)) => match rt
            .commit_if_conversation_unchanged(stamp, Some(NextState::Terminal { outcome }), writes)
            .await
        {
            Ok(_) => BoundaryAttempt::Done,
            Err(crate::tasks::state::CommitError::Retry { .. }) => BoundaryAttempt::Retry,
            Err(error) => BoundaryAttempt::Failed(error.to_string()),
        },
    }
}

/// 算一次边界的全部写 + outcome（`final_boundary_once` 的纯前半，不提交）。
#[allow(clippy::too_many_arguments)]
async fn build_final_boundary(
    rt: &TaskRuntime,
    input: &GenerationInput,
    model: &Value,
    answer_entry: Option<Value>,
    mut answer_id: Id,
    last: Option<Id>,
) -> Result<(Vec<StorageWrite>, Value), String> {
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
    // 是下一轮的输入，落在答案之后）。`answer_id == 0` 表示调用方没预铸。
    let mut answer_entry = answer_entry;
    if answer_id == 0 {
        answer_id = rt.mint_id().await.map_err(|error| error.to_string())?;
        if let Some(entry) = answer_entry.as_mut() {
            entry["id"] = json!(answer_id);
        }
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

    // 放置选中的 submission（write → done，input → placed）；stale 结算；剩余写回。
    let mut writes = settle_boundary(rt, &plan, entries, entry_ids, inbox.as_ref(), now)
        .await
        .map_err(|error| error.to_string())?;
    writes.extend(settle_run_inputs(rt, input.live, task_id, Some(answer_id), None).await?);
    if let Some(answer_entry) = answer_entry {
        // §8.6：这条 assistant entry 的花费与它同一个提交。消息从 entry 自己的 `model[0]` 取 ——
        // 走到边界时它就是最终那条（`yield` 已先落过的路径从上面另一处记过，这里只处理本轮落的）。
        if let Some(message) = answer_entry
            .get("model")
            .and_then(Value::as_array)
            .and_then(|messages| messages.first())
        {
            writes.extend(record_message_usage(rt, message).await?);
        }
        writes.push(StorageWrite::Entry(answer_entry));
    }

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
            actor: input.actor.clone(),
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

    let mut result = json!({ "entryId": answer_id });
    if let Some(last) = last {
        // spec §7.2 `RunSummary.last`：terminate 轮的 last 是它最新的结果 / handoff 的 reset。
        result["last"] = json!(last);
    }
    let outcome = json!({ "status": "completed", "result": result });
    Ok((writes, outcome))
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
async fn apply_post_tools_boundary(
    rt: &TaskRuntime,
    input: &GenerationInput,
    doc: &crate::StoredDocument,
    plan: &inbox::BoundaryPlan,
    model: &Value,
    attempt: u64,
) -> Result<(), String> {
    let now = rt.now_ms().max(0) as u64;

    // entry id 先 mint：entry、submission 放置、run.inputs 要在**同一次提交**里落。
    let mut entry_ids = Vec::with_capacity(plan.appends.len());
    let mut extra = Vec::new();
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
    // 放置 + stale 结算 + 剩余写回（与 final 边界同一处）。
    extra = settle_boundary(rt, plan, extra, entry_ids, Some(doc), now)
        .await
        .map_err(|error| error.to_string())?;
    extra.extend(run_with_inputs(rt, input.live, &plan.users).await?);
    let next = NextState::Running {
        checkpoint: json!({ "phase": PHASE_REQUEST, "attempt": attempt, "model": model }),
    };
    rt.commit_with(Some(next), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// ── hook 的宿主现场（C4 #147） ──────────────────────────────────────────

const PHASE_AFTER_TOOLS: &str = "afterTools";
const PHASE_YIELD: &str = "yield";

/// 把 [`TaskRuntime`] 包成 hook 的 [`HookApi`]。
///
/// 比 C3 那份多两件事：`entry` / `entries` 读**按 entry id 界**的历史区间（`HookApi` 没有
/// `context()`，问「这轮干了什么」走历史），以及没有 `context()` 这件事本身。
pub(crate) struct GenerationHookApi<'a> {
    pub(crate) rt: &'a TaskRuntime,
}

#[async_trait]
impl HookApi for GenerationHookApi<'_> {
    fn task_id(&self) -> Id {
        self.rt.task_id()
    }
    fn conversation_id(&self) -> Id {
        self.rt.conversation_id()
    }
    fn now_ms(&self) -> i64 {
        self.rt.now_ms()
    }
    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
    ) -> Result<Option<SignalState>, String> {
        self.rt
            .read_signal(token, key)
            .await
            .map_err(|error| error.to_string())
    }
    async fn memo(&self, name: &str, candidate: Value) -> Result<Value, String> {
        self.rt.memo(name, candidate).await.map_err(|e| e.to_string())
    }
    async fn read_memo(&self, name: &str) -> Result<Option<Value>, String> {
        self.rt.read_memo(name).await.map_err(|e| e.to_string())
    }
    async fn snapshot(&self) -> Result<Value, String> {
        Ok(snapshot_of(self.rt))
    }
    async fn doc(&self, kind: &str) -> Result<Option<Value>, String> {
        Ok(self
            .rt
            .conversation_document(kind)
            .await
            .map_err(|error| error.to_string())?
            .map(|document| document.value))
    }
    async fn entry(&self, id: Id) -> Result<Option<Value>, String> {
        let entries = self
            .rt
            .entries(self.rt.conversation_id(), TRANSCRIPT_ENTRY_LIMIT)
            .await
            .map_err(|error| error.to_string())?;
        Ok(entries
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_i64) == Some(id)))
    }
    async fn entries(&self, min: Id, max: Id, limit: usize) -> Result<Vec<Value>, String> {
        let entries = self
            .rt
            .entries(self.rt.conversation_id(), TRANSCRIPT_ENTRY_LIMIT)
            .await
            .map_err(|error| error.to_string())?;
        Ok(entries
            .into_iter()
            .filter(|entry| {
                entry
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id >= min && id <= max)
            })
            .take(limit)
            .collect())
    }
}

pub(crate) fn snapshot_of(rt: &TaskRuntime) -> Value {
    hook_snapshot(rt.task_id(), rt.conversation_id(), rt.now_ms())
}

/// 把这一轮 hook 攒下的诊断交给注册表（`onReport`）。
pub(crate) fn report_all(registry: &dyn GenerationHookRegistry, ask: &HookAsk<'_>) {
    let conversation = ask.conversation_id();
    for report in ask.take_reports() {
        registry.report(conversation, &report.hook, &report.message);
    }
}

/// abort 错误永远传播：相位返回 `Err` → 调度器把任务 faulted。
fn hook_problem(error: HookError) -> String {
    match error {
        HookError::Ordinary(message) | HookError::Aborted(message) => message,
    }
}

/// 这条会话的 hook 列表。
fn hooks_of(registry: &Arc<dyn GenerationHookRegistry>, conversation: Id) -> Vec<Arc<dyn GenerationHook>> {
    registry.hooks_for(conversation)
}

/// 有没有**选中** `afterRun` hook（决定答复后是就地结束还是进 `finish`）。
fn after_run_selected(hooks: &[Arc<dyn GenerationHook>]) -> bool {
    hooks
        .iter()
        .any(|hook| !hook.tripped() && hook.declares(crate::tasks::generation_hooks::HookName::AfterRun))
}

/// `pi.live` 的一份快照：给「id 要等提交点铸好才知道」的那几笔写用（C4 #147）。
struct LiveDoc {
    id: Id,
    snapshot: Option<crate::StoredDocument>,
}

impl LiveDoc {
    async fn read(rt: &TaskRuntime, id: Id) -> Result<Self, String> {
        let snapshot = rt.document(id).await.map_err(|error| error.to_string())?;
        Ok(Self { id, snapshot })
    }

    /// 已提交的值（文档还不存在时是 `{}`）。
    fn value(&self) -> Value {
        self.snapshot
            .as_ref()
            .map(|document| document.value.clone())
            .unwrap_or_else(|| json!({}))
    }

    /// 一批 `pi.live` 顶层字段的写。文档还不存在时只接受 `run`（建文档的那一次）。
    fn write(
        &self,
        conversation: Id,
        fields: &[(&str, Option<Value>)],
    ) -> Result<Vec<StorageWrite>, String> {
        match &self.snapshot {
            Some(document) => Ok(vec![generation::live_fields_change(self.id, document, fields)
                .map_err(|error| error.to_string())?]),
            None => {
                if fields
                    .iter()
                    .all(|(key, value)| *key != "run" || value.is_none())
                {
                    return Ok(Vec::new());
                }
                let record = generation::live_record(self.id, conversation);
                let mut value = json!({});
                for (key, field) in fields {
                    if let Some(field) = field {
                        value[key] = field.clone();
                    }
                }
                Ok(vec![StorageWrite::DocumentCreate {
                    id: self.id,
                    record,
                    content: crate::DocumentContent::Base { version: 0, value },
                }])
            }
        }
    }
}

/// 这次答案 entry 用哪个 id。
///
/// `input.entry_id != 0` 时沿用调用方（`start()` / final 边界）铸的那个（A3 判据钉住）；
/// `0` 是哨兵 —— `onYield` 续跑起的 successor generation 在**建任务的那次提交里**还不知道
/// 自己的答案 entry id（它必须排在那次提交追加的 `pi.user` 续跑 entry 之后），于是在自己
/// 答上的那次提交里铸（见 [`hand_over_to_successor`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnswerEntry {
    Fixed(Id),
    Mint,
}

impl AnswerEntry {
    fn of(task: &TaskRecord, input: &GenerationInput) -> Self {
        // 兼容 2026-12-15 那条旧决定（续跑用同一条任务 + `stretch`）：那时续跑段把段号写进
        // checkpoint，且 `input.entry_id` 已被第一段用掉 —— 那种记录只可能由提交点铸。
        // 2026-12-20 起新记录不再写 `stretch`（见 `docs/decisions.md`）。
        let legacy_stretch = checkpoint(task)
            .and_then(|checkpoint| checkpoint.get("stretch"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if legacy_stretch == 0 && input.entry_id != 0 {
            Self::Fixed(input.entry_id)
        } else {
            Self::Mint
        }
    }
}

/// 把 hook 请求的任务逐个校验成 [`NewTask`]（spec §8.3）：
///
/// - kind 必须是**已安装**的任务（[`GenerationHookRegistry::task`]）；
/// - 内置任务（`pi.*`）一律拒绝；
/// - 装的定义必须给出 `initial()`，它返回的 checkpoint 必须带一个定义里存在的相位。
///
/// 坏请求经 `onReport` 记到 hook 所属扩展后跳过；run 不会因为一个坏请求失败。
fn checked_children(
    registry: &dyn GenerationHookRegistry,
    conversation: Id,
    owner: Id,
    hook: &str,
    tasks: Vec<HookTask>,
) -> Vec<NewTask> {
    let mut children = Vec::new();
    for task in tasks {
        if crate::tasks::limit::is_builtin(&task.task) {
            registry.report(
                conversation,
                hook,
                &format!("hookTask {} is a built-in task and cannot be requested", task.task),
            );
            continue;
        }
        let Some(spec) = registry.task(&task.task) else {
            registry.report(
                conversation,
                hook,
                &format!("hookTask {} is not an installed task", task.task),
            );
            continue;
        };
        let Some(initial) = &spec.initial else {
            registry.report(
                conversation,
                hook,
                &format!("hookTask {} has no initial()", task.task),
            );
            continue;
        };
        let checkpoint = match initial(task.input.clone()) {
            Ok(checkpoint) => checkpoint,
            Err(message) => {
                registry.report(
                    conversation,
                    hook,
                    &format!("hookTask {} initial() threw: {message}", task.task),
                );
                continue;
            }
        };
        let phase = checkpoint.get("phase").and_then(Value::as_str);
        match phase {
            Some(phase) if spec.phases.contains_key(phase) => {}
            _ => {
                registry.report(
                    conversation,
                    hook,
                    &format!(
                        "hookTask {} initial() returned a checkpoint for an unknown phase: {checkpoint}",
                        task.task
                    ),
                );
                continue;
            }
        }
        children.push(NewTask {
            conversation_id: conversation,
            kind: spec.name.clone(),
            version: spec.version,
            input: task.input,
            owner: Some(owner),
            background: false,
            abandon_on_restart: false,
            checkpoint,
        });
    }
    children
}

/// 把 `pi.live.run` 换成给定值（保留 `run` 的其它字段）。
fn run_fields(live: &Value, fields: &[(&str, Option<Value>)]) -> Value {
    let mut run = live
        .get("run")
        .cloned()
        .unwrap_or_else(|| json!({ "inputs": [], "turns": 0 }));
    let object = run.as_object_mut().expect("run is an object");
    for (key, value) in fields {
        match value {
            Some(value) => {
                object.insert((*key).to_string(), value.clone());
            }
            None => {
                object.remove(*key);
            }
        }
    }
    run
}

/// `RunSummary`（spec §7.2）：`afterRun` 拿到的「这一轮怎么结束的」。
fn run_summary(reason: &str, live: &Value, answer: Id, last: Option<Id>) -> Value {
    let first = live
        .get("run")
        .and_then(|run| run.get("first"))
        .and_then(Value::as_i64)
        .unwrap_or(answer);
    json!({
        "reason": reason,
        "first": first,
        "answer": answer,
        "last": last.unwrap_or(answer),
    })
}

// ── 请求上下文 / 消息 ─────────────────────────────────────────────────

async fn context_messages(rt: &TaskRuntime, conversation: Id) -> Result<Vec<Value>, String> {
    let entries = rt
        .entries(conversation, TRANSCRIPT_ENTRY_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    Ok(active_messages(&entries))
}

/// 把一条会话的 entry（升序）折成**当前活动上下文**里的 model 消息（spec §2.1 步骤 1–10）。
///
/// - **head 标记**：最新一条带 `head` 的 entry 是一段区间的真实下界 —— reset 的 head 指向它自己，
///   压缩的 head 指向保留下来的第一条。区间从 `head.head` 起算，之前的 entry **模型不再看见**
///   （但它们仍在库里，rewind / fork 照旧）。**标记本身排在活动上下文的第一位**（spec §2.1
///   规则 7/8）—— 压缩的摘要 entry 虽然 id 最大，但它界定的区间从 `head` 起，所以它就是那段
///   上下文的第一条。
/// - **edits**：同一 target 取最新一条 edit；`omit` 跳过那条 entry 的 model，`replace` 用它给的
///   messages 替换（`ContextEdit`）。
/// - **拼 flat messages**：按上面那个顺序展开每条的 `model` 数组（位置即语义：system 消息留在
///   转录里的位置，第 10 步才允许把**第一条**提到最前）。
/// - **排除不该进请求的 assistant 消息**：`aborted` / `error` / `deferred` 的 stop reason
///   （spec §2.1 步骤 9）。
/// - **工具结果归位**：每条 assistant 的结果按 call 顺序紧跟它，缺的补一条 error 结果
///   （`missing_result`），没有前驱调用的结果丢掉（spec §2.1 步骤 7/8；provider 协议要求
///   结果紧跟调用）。
/// - **第一条 system 消息提到最前**：只在「它前面全是 user」或「它就是 baseline」时；其它
///   位置上的 system 消息原地不动（挪了会改变它对模型的意义，spec §2.1 步骤 10）。
pub fn active_messages(entries: &[Value]) -> Vec<Value> {
    // 最新 head 标记：升序遍历，最后一个带 `head` 的赢。
    let marker = entries.iter().rev().find(|entry| entry.get("head").is_some());
    let start = marker.and_then(|entry| crate::harness::edits::head_start(entry));
    let marker_id = marker.and_then(|entry| entry.get("id").and_then(Value::as_i64));
    // 活动 entry 的顺序：标记在前，然后是非标记且 id >= 起点的 entry（升序）。
    let mut active: Vec<&Value> = Vec::new();
    if let Some(marker) = marker {
        active.push(marker);
    }
    for entry in entries {
        let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
        if Some(id) == marker_id {
            continue;
        }
        if start.is_some_and(|start| id < start) {
            continue;
        }
        active.push(entry);
    }
    // edits：同一 target 最新一条赢（按 entry 顺序覆盖）。
    let edits = crate::harness::edits::effective_edits(entries.iter().map(|entry| {
        (
            entry.get("id").and_then(Value::as_i64).unwrap_or(0),
            entry,
        )
    }));
    let mut messages = Vec::new();
    for entry in &active {
        let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
        if let Some((_, edit)) = edits.get(&id) {
            match edit.get("action").and_then(Value::as_str) {
                Some("omit") => continue,
                Some("replace") => {
                    if let Some(replacement) = edit.get("messages").and_then(Value::as_array) {
                        messages.extend(
                            replacement
                                .iter()
                                .filter(|message| !excluded_assistant(message))
                                .cloned(),
                        );
                    }
                    continue;
                }
                _ => {}
            }
        }
        if let Some(model) = entry.get("model").and_then(Value::as_array) {
            messages.extend(
                model
                    .iter()
                    .filter(|message| !excluded_assistant(message))
                    .cloned(),
            );
        }
    }
    let messages = order_tool_results(&messages);
    let baseline = baseline_of(marker_id, entries, &edits);
    lead_with_system(messages, &baseline)
}

/// 这些 stop reason 的 assistant 消息**不进未来的请求**（spec §2.1 步骤 9）。
const EXCLUDED_STOP_REASONS: [&str; 3] = ["aborted", "error", "deferred"];

fn role_of(message: &Value) -> &str {
    message.get("role").and_then(Value::as_str).unwrap_or("")
}

fn excluded_assistant(message: &Value) -> bool {
    role_of(message) == "assistant"
        && message
            .get("stopReason")
            .and_then(Value::as_str)
            .is_some_and(|reason| EXCLUDED_STOP_REASONS.contains(&reason))
}

/// `baseline` 是「generation 写的那条**完整** system 消息」在活动上下文里的身份（spec §2.1
/// 步骤 10 / §7.4）。没有 head 标记时它只在那条 `pi.system` 之前**没有任何 entry 带过 system
/// 消息**时成立；有 head 标记时区间里的第一条 `pi.system` 就是 baseline。
///
/// 三态与上游 `findBaseline()` 一致：[`Baseline::Message`]（它）/ [`Baseline::None`]（这个区间
/// 不可能有 baseline）/ [`Baseline::Pending`]（后面的 entry 才可能是，此刻不认任何消息）。
#[derive(Clone, Debug, PartialEq)]
enum Baseline {
    Message(Value),
    None,
    Pending,
}

/// 一条 entry 自己（`model`）或它的 `replace` edit 是否带 system 消息（上游 `carriesSystemMessage`）。
fn carries_system_message(entry: &Value, edits: &crate::harness::edits::EffectiveEdits<'_>) -> bool {
    let is_system = |message: &Value| role_of(message) == "system";
    let own = entry
        .get("model")
        .and_then(Value::as_array)
        .is_some_and(|model| model.iter().any(is_system));
    if own {
        return true;
    }
    let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
    edits.get(&id).is_some_and(|(_, edit)| {
        edit.get("action").and_then(Value::as_str) == Some("replace")
            && edit
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|messages| messages.iter().any(is_system))
    })
}

fn baseline_of(
    marker_id: Option<i64>,
    entries: &[Value],
    edits: &crate::harness::edits::EffectiveEdits<'_>,
) -> Baseline {
    for entry in entries {
        let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
        if marker_id.is_some_and(|marker| id <= marker) {
            continue;
        }
        if crate::session::system::is_system_entry(entry) {
            // 这条 entry 被 edit 改写（omit / replace）时，贡献出来的就不是它自己那条消息了：
            // 上游拿对象身份比，必然不相等 → 与「不再是 baseline」同一条路。
            if edits.contains_key(&id) {
                return Baseline::None;
            }
            let first = entry
                .get("model")
                .and_then(Value::as_array)
                .and_then(|model| model.iter().find(|message| role_of(message) == "system"))
                .cloned();
            return match first {
                Some(message) => Baseline::Message(message),
                None => Baseline::None,
            };
        }
        if marker_id.is_none() && carries_system_message(entry, edits) {
            return Baseline::None;
        }
    }
    Baseline::Pending
}

/// spec §2.1 步骤 10：把**第一条** system 消息提到最前，只在它前面全是 user、或它就是
/// baseline 时。别的 system 消息（assistant 之前那条等）原地不动。
fn lead_with_system(messages: Vec<Value>, baseline: &Baseline) -> Vec<Value> {
    let Some(index) = messages.iter().position(|message| role_of(message) == "system") else {
        return messages;
    };
    if index == 0 {
        return messages;
    }
    let is_baseline = matches!(baseline, Baseline::Message(message) if *message == messages[index]);
    if !is_baseline && messages[..index].iter().any(|message| role_of(message) != "user") {
        return messages;
    }
    let mut lead = Vec::with_capacity(messages.len());
    lead.push(messages[index].clone());
    lead.extend(messages[..index].iter().cloned());
    lead.extend(messages[index + 1..].iter().cloned());
    lead
}

/// 结果缺口的替身文案（上游 `MISSING_RESULT_TEXT`，逐字）。
const MISSING_RESULT_TEXT: &str =
    "Tool result unavailable: history ends before this call completed.";

/// spec §2.1 步骤 7/8：assistant 的工具结果按 **call 顺序**紧跟它；缺的补 error 结果；
/// 没有前驱调用的结果丢掉。
fn order_tool_results(messages: &[Value]) -> Vec<Value> {
    let mut ordered: Vec<Value> = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        if role_of(message) == "toolResult" {
            continue;
        }
        ordered.push(message.clone());
        if role_of(message) != "assistant" {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        let calls: Vec<&Value> = content
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
            .collect();
        if calls.is_empty() {
            continue;
        }
        // 结果只从「这条 assistant 之后、下一条 assistant 之前」里取，同名 call 的第一条赢。
        let mut results: BTreeMap<&str, &Value> = BTreeMap::new();
        for candidate in &messages[index + 1..] {
            if role_of(candidate) == "assistant" {
                break;
            }
            if role_of(candidate) != "toolResult" {
                continue;
            }
            if let Some(call_id) = candidate.get("toolCallId").and_then(Value::as_str) {
                results.entry(call_id).or_insert(candidate);
            }
        }
        for call in calls {
            match call.get("id").and_then(Value::as_str).and_then(|id| results.get(id)) {
                Some(result) => ordered.push((*result).clone()),
                None => ordered.push(missing_result(call, message)),
            }
        }
    }
    ordered
}

/// 一条没有结果落库的调用的替身（spec §2.1 步骤 8；`isError` + `missing_result`）。
fn missing_result(call: &Value, assistant: &Value) -> Value {
    json!({
        "role": "toolResult",
        "toolCallId": call.get("id").cloned().unwrap_or(Value::Null),
        "toolName": call.get("name").cloned().unwrap_or(Value::Null),
        "content": [{ "type": "text", "text": MISSING_RESULT_TEXT }],
        "isError": true,
        "details": { "reason": "missing_result" },
        "timestamp": assistant.get("timestamp").cloned().unwrap_or(json!(0)),
    })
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

/// 一次 `error` 响应是不是上下文溢出（`isContextOverflow`）：显式 `overflow` 标志，或错误正文里的常见措辞。
fn is_overflow(message: &Value) -> bool {
    if message.get("overflow").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let text = message
        .get("errorMessage")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    text.contains("too long")
        || text.contains("context length")
        || text.contains("context window")
        || text.contains("maximum context")
        || text.contains("prompt is too long")
}

/// 给一条 entry 草稿盖上 actor（`GenerationInput.actor` 有值时才写）。
fn with_actor(mut value: Value, input: &GenerationInput) -> Value {
    if let Some(actor) = &input.actor {
        if let Ok(actor) = serde_json::to_value(actor) {
            value["actor"] = actor;
        }
    }
    value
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
    // 阻塞压缩的等待结果（spec §8.3）：带着 `compacted` 醒来时读一次它的结局。
    let compacted_in = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("compacted"))
        .and_then(Value::as_i64);
    let overflow_text = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("overflow"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut carried_compacted = None;
    if let Some(compacted) = compacted_in {
        let (status, entry_id, error) = compaction_outcome(rt, compacted).await?;
        match status.as_str() {
            "completed" => {
                // 溢出压缩必须真产出 summary（有 entryId）才能重试；否则按溢出失败。
                if overflow_text.is_some() && entry_id.is_none() {
                    let text = overflow_text
                        .clone()
                        .unwrap_or_else(|| "Context overflow".to_string());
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
                carried_compacted = Some(compacted);
            }
            _ => {
                // 失败 / faulted / orphaned / aborted：不发请求，输入以 model_error 结算。
                let detail = if status == "aborted" {
                    "Compaction was aborted".to_string()
                } else {
                    format!(
                        "Compaction failed: {}",
                        error.unwrap_or_else(|| status.clone())
                    )
                };
                end_unanswered(
                    rt,
                    &input,
                    task.id,
                    "model_error",
                    Some(detail.clone()),
                    detail,
                    Vec::new(),
                    Vec::new(),
                )
                .await?;
                return Ok(());
            }
        }
    }
    // 上下文必须以 user / toolResult 结尾（system 不算）：空会话 / continue 之后 → nothing_to_answer。
    //
    // 例外：最后一条 entry 已经带终态 reason（用户取消 / 扩展熔断在轮次起来之前就落了终态）。
    // 这时不判「没得答」——旧手写循环也会照样向 provider 发一次请求，让取消 token 真的传到
    // provider（#113 的 abort 判据要看到 `signal.cancelled()`）。
    let entries = rt
        .entries(input.conversation, TRANSCRIPT_ENTRY_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    let messages = active_messages(&entries);
    // 只放过「取消类」终态（user_cancel / timeout / extension_crash）：`done` 说明上一轮已经
    // 正常答完，这条 generation 没有 user 可答，仍按 nothing_to_answer 收场。
    let last_entry_cancelled = entries
        .iter()
        .rev()
        .find(|entry| entry.get("model").is_some())
        .and_then(|entry| entry.get("reason"))
        .and_then(Value::as_str)
        .is_some_and(|reason| {
            matches!(reason, "user_cancel" | "timeout" | "extension_crash")
        });
    match last_non_system_role(&messages) {
        Some("user") | Some("toolResult") => {}
        _ if last_entry_cancelled => {}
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
    // 上下文占用（`pi.live.contextUsage`，Desk-A7 / #86 的用量条）+ 阻塞 / 后台阈值检查
    // （spec §8.3 / §8.7）。
    //
    // 占用与阈值判定走**同一个** `estimate_context`：卡上的「还差 Xk」和引擎什么时候真压
    // 必须是同一个数，否则客户端会显示一个引擎不同意的进度。窗口未知（`model_window` 返回
    // `None` / 0）时不写这一项 —— 没有分母就没有百分比，不编。
    let mut context_usage: Option<Value> = None;
    if let Some((context_window, _)) = backend.model_window(&input.model) {
        if context_window > 0 {
            let harness = backend.compaction_settings();
            let conversation = conversation_compaction_settings(rt).await?;
            let policy = compaction::compaction_policy(&harness, &input.model, conversation.as_ref());
            let view = compaction::context_view(&entries);
            let usage = compaction::context_usage(
                &view,
                context_window as i64,
                &policy,
                &compaction::model_identity(&input.model),
                rt.now_ms(),
            );
            let estimate = usage.used_tokens;
            let blocking_threshold = usage.threshold_tokens;
            context_usage = Some(
                serde_json::to_value(&usage).map_err(|error| error.to_string())?,
            );
            // 阈值 / 后台压缩只在 `compacted` 缺席、策略开启、且真切得出范围时。
            if carried_compacted.is_none()
                && policy.enabled
                && compaction::select_cut(&view, policy.keep_recent_tokens).is_some()
            {
                if estimate > blocking_threshold {
                    // 子任务与 `waiting` 同一次提交：`compacted` 与 `on` 都用铸出来的 id。
                    crate::tasks::compaction::spawn_blocking(
                        rt,
                        input.conversation,
                        input.live,
                        input.model.clone(),
                        crate::harness::live::CompactionReason::Threshold,
                        None,
                        task.id,
                        |child| {
                            json!({
                                "phase": PHASE_PREPARE,
                                "attempt": attempt,
                                "compacted": child,
                                "threshold": true,
                            })
                        },
                    )
                    .await?;
                    return Ok(());
                }
                if policy.background_tokens > 0
                    && estimate > usage.background_threshold_tokens
                    && !has_live_compaction(rt, input.live).await?
                {
                    crate::tasks::compaction::create_for_task(
                        rt,
                        input.conversation,
                        input.live,
                        input.model.clone(),
                        crate::harness::live::CompactionReason::Threshold,
                        None,
                        None,
                    )
                    .await?;
                }
            }
        }
    }
    // 续写基线（#113）：半截回答作为本次 request 的 prefill。
    let prefix = input
        .prefill
        .as_ref()
        .map(content_text)
        .filter(|text| !text.trim().is_empty());
    let mut checkpoint = json!({
        "phase": PHASE_REQUEST,
        "attempt": attempt,
        "model": input.model,
    });
    if let Some(prefix) = &prefix {
        checkpoint["prefix"] = json!(prefix);
    }
    if let Some(compacted) = carried_compacted {
        checkpoint["compacted"] = json!(compacted);
    }
    // #113 / #158：起轮的 `generation` 也在这里落（下一批提交）。两件事：
    //
    // 1. `startedAt` = 这一轮开始生成的时刻，接管路径的屏障等它；
    // 2. 续写基线 = 半截正文归一成**一条文本块**，partial 的 diff 从它起算（`a` 追加，
    //    而不是整块替换）。没有半截时保留库里已有的 message，别把上一辈子的数据删掉。
    let existing = rt
        .snapshot(input.live)
        .await
        .map_err(|error| error.to_string())?;
    let existing_message = existing
        .as_ref()
        .and_then(|value| value.get("generation"))
        .and_then(|generation| generation.get("message"))
        .cloned();
    let baseline = match &prefix {
        Some(prefix) => {
            let mut message = existing_message
                .filter(Value::is_object)
                .unwrap_or_else(|| {
                    json!({
                        "role": "assistant",
                        "content": [],
                        "stopReason": "pending",
                    })
                });
            message["content"] =
                json!([{ "type": "text", "text": prefix }]);
            Some(message)
        }
        None => existing_message.filter(|message| !message.is_null()),
    };
    let generation = crate::harness::live::LiveGeneration {
        attempt,
        started_at: Some(rt.now_ms().max(0) as u64),
        sleeping: None,
        waiting: None,
        message: baseline,
        retry: None,
        deferred: None,
    };
    let extra = live_write(
        rt,
        input.live,
        &[
            (
                "generation",
                Some(serde_json::to_value(generation).map_err(|error| error.to_string())?),
            ),
            // 窗口未知时写 `None` = 删掉这一项，别把上一轮的旧数留在盘上冒充现状。
            ("contextUsage", context_usage),
        ],
    )
    .await?;
    rt.commit(Some(NextState::Running { checkpoint }), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// 读一条（阻塞）压缩任务的结局：`(status, entryId, errorMessage)`。
async fn compaction_outcome(
    rt: &TaskRuntime,
    id: Id,
) -> Result<(String, Option<Id>, Option<String>), String> {
    let record = rt
        .get_task(id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("compaction task {id} disappeared"))?;
    let outcome = record.state.get("outcome").cloned().unwrap_or(Value::Null);
    let status = outcome
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("failed")
        .to_string();
    let entry_id = outcome
        .get("result")
        .and_then(|result| result.get("entryId"))
        .and_then(Value::as_i64);
    // `failed` 带 `error.message`；`orphaned` 只带 `reason`（spec §5.5）。
    let error = outcome
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| outcome.get("reason").and_then(Value::as_str))
        .map(str::to_string);
    Ok((status, entry_id, error))
}

/// 会话自己的压缩设置（`pi.agent.compaction`）。
async fn conversation_compaction_settings(
    rt: &TaskRuntime,
) -> Result<Option<compaction::CompactionSettings>, String> {
    let document = rt
        .conversation_document("pi.agent")
        .await
        .map_err(|error| error.to_string())?;
    let Some(document) = document else {
        return Ok(None);
    };
    let Some(value) = document.value.get("compaction") else {
        return Ok(None);
    };
    Ok(compaction::CompactionSettings::from_value(value.clone()).ok())
}

/// `pi.live.compactions` 是否非空。
async fn has_live_compaction(rt: &TaskRuntime, live: Id) -> Result<bool, String> {
    let Some(value) = rt.snapshot(live).await.map_err(|error| error.to_string())? else {
        return Ok(false);
    };
    Ok(value
        .get("compactions")
        .and_then(Value::as_array)
        .is_some_and(|statuses| !statuses.is_empty()))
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
    // `#159` 第 3 条：睡在哪、为什么睡要能从 live 读出来（`retry` 仍保留给老客户端）。
    let extra = write_generation_park(
        rt,
        input,
        attempt,
        Some(json!({ "until": until, "reason": "retry" })),
        None,
        &[("retry", Some(json!({ "at": until, "error": text })))],
    )
    .await?;
    rt.commit_with(Some(next), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// 一条 assistant 消息的 `usage` 记进 `pi.usage.models`（spec §8.6），返回**与本次提交同批**的写。
///
/// 没 usage / 没模型身份就什么都不写（上游同一条：无模型身份无从归桶）。调用方把它并进
/// 下一次 commit 的 extra，于是花费与那条 assistant entry 同一个提交，不是事后补账。
async fn record_message_usage(
    rt: &TaskRuntime,
    message: &Value,
) -> Result<Vec<StorageWrite>, String> {
    let Some(usage) = message.get("usage").filter(|usage| !usage.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(key) = crate::usage_ledger::model_key(message) else {
        return Ok(Vec::new());
    };
    rt.record_usage(&[crate::UsageContribution::model(key, usage.clone())])
        .await
        .map_err(|error| error.to_string())
}

/// 一批工具结果的 `usage` 记进 `pi.usage.tools`（spec §8.4 / §8.6），返回同批的写。
///
/// 嵌套调用（§7.3 的子调用）的结果提交也走这里：它自报的 usage 按**它自己的工具名**归进本会话
/// 的 `tools` 桶；子会话自己的模型花费在它自己的 `pi.usage` 里，不会重复计。
async fn record_tool_usage(
    rt: &TaskRuntime,
    results: &[(String, Option<Value>)],
) -> Result<Vec<StorageWrite>, String> {
    let contributions: Vec<_> = results
        .iter()
        .filter_map(|(name, usage)| {
            usage
                .clone()
                .map(|usage| crate::UsageContribution::tool(name.clone(), usage))
        })
        .collect();
    if contributions.is_empty() {
        return Ok(Vec::new());
    }
    rt.record_usage(&contributions)
        .await
        .map_err(|error| error.to_string())
}

async fn phase_request(
    backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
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
    let compacted = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("compacted"))
        .and_then(Value::as_i64);
    let messages = context_messages(rt, input.conversation).await?;
    // `beforeRequest`：每次请求尝试（含恢复）前，替换该次请求的 messages —— 只对这一次生效。
    let hooks = hooks_of(&registry, input.conversation);
    let snapshot = snapshot_of(rt);
    let api = GenerationHookApi { rt };
    let ask = HookAsk::new(input.conversation, &snapshot, &api);
    let messages = ask
        .before_request(&hooks, messages)
        .await
        .map_err(hook_problem)?;
    // `beforeProviderRequest`：provider 请求体建好之后、发出之前，替换 body —— 同样只这一次。
    let body = backend.build_provider_request(&model, &messages);
    let body = ask
        .before_provider_request(&hooks, &model, body)
        .await
        .map_err(hook_problem)?;
    report_all(registry.as_ref(), &ask);
    let message = match backend.stream_body(&model, body, prefix.clone()).await {
        Ok(message) => message,
        Err(error) => {
            // 传输层失败按可重试错误处置（retry policy 在 classify 里判定）。
            json!({ "role": "assistant", "content": [], "stopReason": "error", "errorMessage": error, "retryable": true })
        }
    };
    classify(
        backend,
        registry,
        task,
        rt,
        &input,
        attempt,
        &model,
        prefix,
        message,
        None,
        compacted,
    )
    .await
}

// ── classify（request / poll 共用） ───────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn classify(
    backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
    model: &Value,
    prefix: Option<String>,
    mut message: Value,
    poll_at: Option<u64>,
    compacted: Option<Id>,
) -> Result<(), String> {
    // provider 侧的消息可能用 `tooluse`（pi-ai 的 `StopReason` 序列化是 lowercase），
    // 这里认 spec 的 `toolUse`；两种拼法归一，别让一次工具轮被当成模型错误。
    let stop = message
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_string();
    let stop = if stop.eq_ignore_ascii_case("tooluse") {
        "toolUse".to_string()
    } else {
        stop
    };
    let now = rt.now_ms().max(0) as u64;
    let hooks = hooks_of(&registry, input.conversation);

    // `afterResponse`：每条**终态** provider 消息、分类之前（延后响应还不是终态）。
    if stop != "deferred" {
        let snapshot = snapshot_of(rt);
        let api = GenerationHookApi { rt };
        let ask = HookAsk::new(input.conversation, &snapshot, &api);
        ask.after_response(&hooks, &message)
            .await
            .map_err(hook_problem)?;
        report_all(registry.as_ref(), &ask);
    }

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
            checkpoint: {
                let mut checkpoint = json!({
                    "phase": PHASE_POLL,
                    "attempt": attempt,
                    "model": model,
                    "handle": handle,
                    "pollAt": next_poll,
                });
                if let Some(compacted) = compacted {
                    checkpoint["compacted"] = json!(compacted);
                }
                checkpoint
            },
            until: Some(next_poll),
            signals: Vec::new(),
        };
        let extra = write_generation_park(
            rt,
            input,
            attempt,
            Some(json!({ "until": next_poll, "reason": "deferred" })),
            None,
            &[("deferred", Some(json!({ "pollAt": next_poll })))],
        )
        .await?;
        rt.commit_with(Some(next), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // toolUse：追加 assistant（工具调用）entry，开工具轮。
    if stop == "toolUse" && !tool_calls(&message).is_empty() {
        return start_tool_round(rt, input, attempt, model, message).await;
    }

    // stop / length（以及没有调用的 toolUse）：一个最终回答。先问 `onYield`，再四选一。
    if stop == "stop" || stop == "length" || stop == "toolUse" {
        merge_prefix(&mut message, prefix.as_deref());
        return finish_answer(
            backend, registry, task, rt, input, attempt, model, hooks, message,
        )
        .await;
    }

    // 上下文溢出（spec §8.7）：只重试一次。策略开启、还没压缩过（`compacted` 缺）、范围选得出
    // 切点才压缩重试；**溢出永远不直接重试**（只有压缩能让下一次请求装得下）。
    let overflow = stop == "error" && is_overflow(&message);
    if overflow && compacted.is_none() {
        if let Some((context_window, _)) = backend.model_window(model) {
            if context_window > 0 {
                let harness = backend.compaction_settings();
                let conversation = conversation_compaction_settings(rt).await?;
                let policy = compaction::compaction_policy(&harness, model, conversation.as_ref());
                if policy.enabled {
                    let entries = rt
                        .entries(input.conversation, TRANSCRIPT_ENTRY_LIMIT)
                        .await
                        .map_err(|error| error.to_string())?;
                    let view = compaction::context_view(&entries);
                    if compaction::select_cut(&view, policy.keep_recent_tokens).is_some() {
                        let text = message
                            .get("errorMessage")
                            .and_then(Value::as_str)
                            .unwrap_or("Context overflow")
                            .to_string();
                        crate::tasks::compaction::spawn_blocking(
                            rt,
                            input.conversation,
                            input.live,
                            model.clone(),
                            crate::harness::live::CompactionReason::Overflow,
                            None,
                            rt.task_id(),
                            |child| {
                                json!({
                                    "phase": PHASE_PREPARE,
                                    "attempt": attempt,
                                    "compacted": child,
                                    "overflow": text,
                                })
                            },
                        )
                        .await?;
                        return Ok(());
                    }
                }
            }
        }
    }

    // 错误 / 其它：重试或失败。
    let retryable = stop == "error"
        && !overflow
        && message.get("retryable").and_then(Value::as_bool).unwrap_or(false);
    let policy = backend.retry_policy();
    let text = message
        .get("errorMessage")
        .and_then(Value::as_str)
        .unwrap_or("The model response failed")
        .to_string();
    if retryable && policy.enabled && attempt <= policy.max_retries {
        let until = now + policy.delay_for(attempt);
        let next = NextState::Sleeping {
            checkpoint: {
                let mut checkpoint = json!({
                    "phase": PHASE_RETRY,
                    "attempt": attempt,
                    "until": until,
                });
                if let Some(compacted) = compacted {
                    checkpoint["compacted"] = json!(compacted);
                }
                checkpoint
            },
            until: Some(until),
            signals: Vec::new(),
        };
        let extra = write_generation_park(
            rt,
            input,
            attempt,
            Some(json!({ "until": until, "reason": "retry" })),
            None,
            &[("retry", Some(json!({ "at": until, "error": text })))],
        )
        .await?;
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

// ── 一个最终回答：onYield / 续跑 / yield 任务 / finish / 结束 ──────────────

/// `stop` / `length` 的终态：`onYield` 链第一个结果获胜（spec §8.3）。
///
/// - `{ tasks }` 且至少一个任务通过校验：回答 entry 落下、`run` 保留（输入**保持打开**）、
///   `run.yield` 记下答案与任务、`generation` 删掉，建子任务并 `waiting` 在 `yield` 相位。
/// - `{ continue }` 且 inbox 里没有排队的 steer / follow-up / reset：回答落下，再追加
///   一条 `pi.user` 续跑 entry，同一次提交交出 run、起一条 successor generation 任务
///   （`run.turns` 归 0）。旧任务按 `completed` + 答案收尾（spec §8.3）。
/// - 否则：回答成立 —— 选中了 `afterRun` hook 就进 `finish`，没有就当场结束。
#[allow(clippy::too_many_arguments)]
async fn finish_answer(
    _backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
    model: &Value,
    hooks: Vec<Arc<dyn GenerationHook>>,
    message: Value,
) -> Result<(), String> {
    let identity = AnswerEntry::of(task, input);
    let snapshot = snapshot_of(rt);
    let api = GenerationHookApi { rt };
    let ask = HookAsk::new(input.conversation, &snapshot, &api);
    let decision = ask.on_yield(&hooks, &message).await.map_err(hook_problem)?;
    report_all(registry.as_ref(), &ask);

    match decision {
        Some((hook, YieldAnswer::Tasks(tasks))) => {
            let children = checked_children(
                registry.as_ref(),
                input.conversation,
                rt.task_id(),
                &hook,
                tasks,
            );
            if children.is_empty() {
                // 一个合法任务都没有：坏请求已经记过，回答照常成立。
                return end_stop_answer(rt, input, attempt, model, &hooks, identity, &message)
                    .await;
            }
            // 答案先落（id 走调用方铸的那个 / 提交点铸），`run.yield` 记下它，子任务同批建。
            let answer_id = mint_answer_id(rt, identity).await?;
            let mut entry = answer_entry(input, &message);
            entry["id"] = json!(answer_id);
            let live = LiveDoc::read(rt, input.live).await?;
            let current = live.value();
            // §8.6：这条答案 entry 的模型花费与它同一个提交。
            let mut answer_writes = record_message_usage(rt, &message).await?;
            answer_writes.push(StorageWrite::Entry(entry));
            rt.spawn_children(
                children,
                Vec::new(),
                answer_writes,
                |ids| {
                    Some(NextState::Waiting {
                        on: ids.children.clone(),
                        policy: JoinPolicy::AllSettled,
                        checkpoint: json!({
                            "phase": PHASE_YIELD,
                            "answer": answer_id,
                            "tasks": ids.children,
                            "attempt": attempt,
                            "model": model,
                        }),
                    })
                },
                |ids| {
                    Ok(live
                        .write(
                            input.conversation,
                            &[
                                (
                                    "generation",
                                    Some(generation_park(
                                        &current,
                                        attempt,
                                        None,
                                        Some(json!({
                                            "on": ids.children,
                                            "policy": "allSettled"
                                        })),
                                        &[],
                                    )),
                                ),
                                ("tools", None),
                                (
                                    "run",
                                    Some(run_fields(
                                        &current,
                                        &[(
                                            "yield",
                                            Some(json!({
                                                "answer": answer_id,
                                                "tasks": ids.children,
                                            })),
                                        )],
                                    )),
                                ),
                            ],
                        )
                        .unwrap_or_default())
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }
        Some((_, YieldAnswer::Continue(continuation))) => {
            if plan_defers_continuation(rt, input).await {
                // 排队的用户消息胜出：续跑丢掉，回答成立。
                return end_stop_answer(rt, input, attempt, model, &hooks, identity, &message)
                    .await;
            }
            // 续跑 = 交出 run、起 successor（spec §8.3）。回答 entry 与 `pi.user` 续跑 entry
            // 同一次提交。答案的 id 由提交点铸：上下文按 entry id 排序，它必须排在那条
            // `pi.user` **之前**，而那条的 id 只能在提交锁里定（调用方预铸的候选号做不到）。
            let answer_id = rt.mint_id().await.map_err(|error| error.to_string())?;
            let mut entry = answer_entry(input, &message);
            entry["id"] = json!(answer_id);
            let usage = record_message_usage(rt, &message).await?;
            hand_over_to_successor(rt, input, answer_id, Some(entry), usage, continuation).await
        }
        None => {
            end_stop_answer(rt, input, attempt, model, &hooks, identity, &message).await
        }
    }
}

/// 回答成立之后的去向：选中了 `afterRun` → `finish`；否则走 **final 边界**（spec §6 / §8.3）。
#[allow(clippy::too_many_arguments)]
async fn end_stop_answer(
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
    model: &Value,
    hooks: &[Arc<dyn GenerationHook>],
    identity: AnswerEntry,
    message: &Value,
) -> Result<(), String> {
    let answer_id = mint_answer_id(rt, identity).await?;
    let mut entry = answer_entry(input, message);
    entry["id"] = json!(answer_id);
    if !after_run_selected(hooks) {
        return apply_final_boundary(rt, input, model, Some(entry), answer_id, None).await;
    }
    // 回答先落库、输入先结算；`pi.live.run` 保留（`inputs: []`、`afterRun: {}`），
    // 会话保持忙，`generation` 删掉，进 `finish` 问 `afterRun`。
    let live = LiveDoc::read(rt, input.live).await?;
    let current = live.value();
    let mut writes =
        settle_run_inputs(rt, input.live, rt.task_id(), Some(answer_id), None).await?;
    writes.extend(record_message_usage(rt, message).await?);
    writes.push(StorageWrite::Entry(entry));
    writes.extend(live.write(
        input.conversation,
        &[
            ("generation", None),
            ("tools", None),
            (
                "run",
                Some(run_fields(
                    &current,
                    &[
                        ("inputs", Some(json!([]))),
                        ("afterRun", Some(json!({}))),
                    ],
                )),
            ),
        ],
    )?);
    let next = NextState::Running {
        checkpoint: json!({
            "phase": PHASE_FINISH,
            "answer": answer_id,
            "attempt": attempt,
            "model": model,
            "run": run_summary("answer", &current, answer_id, None),
        }),
    };
    rt.commit_with(Some(next), Vec::new(), writes)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// `onYield` 的续跑（spec §8.3 末段）：**交出 run，起一条 successor generation 任务**。
///
/// 同一次提交里（顺序按 entry id 递增）：
///
/// 1. 这一段回答的 entry（`answer_entry` 有值时才在这里落；`yield` 相位里它已经落过）；
/// 2. 一条 `pi.user` 续跑 entry（不是用户提交：没有 `submissionId`）；
/// 3. successor `pi.generation` 任务（`pending` / `prepare` / `attempt: 1`，owner = 会话）；
/// 4. `pi.live.run` 交给它（`taskId` 换、`inputs` 原样带走、`turns` 归 0），删 `generation` / `tools`。
///
/// 旧任务在这同一次提交里 `completed`（`{entryId: 答案}`）—— 它认为自己这一轮答完了；
/// 续跑是**下一条** generation 的事。于是：
///
/// - **ownership**：`run.inputs` 跟着 `pi.live.run` 走，到最后一个 successor 的 final 边界才结算；
/// - **abort 范围**：旧任务已终态，`live_task_ids` 只找得到链上活着的那个；
/// - **turns**：每段一整份 `maxTurns` 预算（§8.3「bounding `onYield` loops is the extension's job」）；
/// - **崩溃窗口**：交接是原子的 —— 崩在它前面就是「没交接」（续跑没生效），
///   崩在它后面 `pi.live.run.taskId` 已指向 successor，重开只续没答完的那一段。
async fn hand_over_to_successor(
    rt: &TaskRuntime,
    input: &GenerationInput,
    answer_id: Id,
    answer_entry: Option<Value>,
    usage_writes: Vec<StorageWrite>,
    continuation: Value,
) -> Result<(), String> {
    let live = LiveDoc::read(rt, input.live).await?;
    let current = live.value();
    let now = rt.now_ms();
    // successor 的 `input.entry_id` 是 0 哨兵：它的答案必须排在这一批下去的那条 `pi.user`
    // 续跑 entry **之后**，而这条 entry 的 id 只能在提交锁里铸（`AnswerEntry::Mint`）。
    let run_inputs: Vec<Id> = current
        .get("run")
        .and_then(|run| run.get("inputs"))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_else(|| input.inputs.clone());
    let successor_input = GenerationInput {
        conversation: input.conversation,
        live: input.live,
        submission: input.submission,
        inputs: run_inputs,
        entry_id: 0,
        model: input.model.clone(),
        attempt: 1,
        prefill: None,
        actor: input.actor.clone(),
    };
    let successor = rt.mint_id().await.map_err(|error| error.to_string())?;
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
    let mut writes = usage_writes;
    writes.extend(live.write(
        input.conversation,
        &[
            ("generation", None),
            ("tools", None),
            (
                "run",
                Some(run_fields(
                    &current,
                    &[
                        ("taskId", Some(json!(successor))),
                        ("turns", Some(json!(0))),
                        ("yield", None),
                    ],
                )),
            ),
        ],
    )?);
    if let Some(entry) = answer_entry {
        writes.push(StorageWrite::Entry(entry));
    }
    writes.push(StorageWrite::Task(
        serde_json::to_value(&record).map_err(|error| error.to_string())?,
    ));
    let outcome = json!({ "status": "completed", "result": { "entryId": answer_id } });
    rt.commit_with(
        Some(NextState::Terminal { outcome }),
        vec![user_entry(&continuation, now, input.actor.as_ref())],
        writes,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// 一条答案 entry 的记录面（`pi.assistant`，`reason: "done"`）。`id` 由调用方填。
fn answer_entry(input: &GenerationInput, message: &Value) -> Value {
    with_actor(
        json!({
            "id": 0,
            "conversationId": input.conversation,
            "kind": "pi.assistant",
            "model": [message],
            "submissionId": input.submission,
            "reason": "done",
        }),
        input,
    )
}

/// 这次答案 entry 用哪个 id：调用方预铸的 `input.entry_id`，或由提交点铸（successor）。
async fn mint_answer_id(rt: &TaskRuntime, identity: AnswerEntry) -> Result<Id, String> {
    match identity {
        AnswerEntry::Fixed(id) => Ok(id),
        AnswerEntry::Mint => rt.mint_id().await.map_err(|error| error.to_string()),
    }
}

/// 排队的 steer / follow-up / reset（或 final 边界会选中的 user 项）是否压过续跑。
async fn plan_defers_continuation(rt: &TaskRuntime, input: &GenerationInput) -> bool {
    let Ok(Some(document)) = rt.conversation_document(inbox::INBOX_KIND).await else {
        return false;
    };
    let items = inbox::items_of(&document.value);
    if items.iter().any(inbox::is_reset) {
        return true;
    }
    let head = latest_head(rt, input.conversation).await;
    let plan = inbox::plan_boundary(
        &items,
        inbox::BoundaryAt::Final,
        inbox::QueueMode::default(),
        inbox::QueueMode::default(),
        head,
    );
    !plan.users.is_empty() || !plan.appends.is_empty()
}

/// 一条 `pi.user` 续跑 entry（不是用户提交：没有 submission）。
fn user_entry(content: &Value, now: i64, actor: Option<&Actor>) -> EntryDraft {
    let mut fields = json!({ "model": [{ "role": "user", "content": content, "timestamp": now }] });
    if let Some(actor) = actor {
        if let Ok(actor) = serde_json::to_value(actor) {
            fields["actor"] = actor;
        }
    }
    EntryDraft::new("pi.user", fields)
}

async fn start_tool_round(
    rt: &TaskRuntime,
    input: &GenerationInput,
    attempt: u64,
    model: &Value,
    message: Value,
) -> Result<(), String> {
    let calls = tool_calls(&message);
    let live = LiveDoc::read(rt, input.live).await?;
    let current = live.value();
    let turns = run_turns(&current) + 1;
    // §8.6：这一轮的模型请求花费与它的 assistant entry 同一个提交。
    let usage_writes = record_message_usage(rt, &message).await?;
    let draft = EntryDraft::new(
        "pi.assistant",
        with_actor(
            json!({
                "model": [message],
                "submissionId": input.submission,
            }),
            input,
        ),
    );
    // 一次提交：追加 assistant + run.turns（+ run.first）+ 删 generation + checkpoint 转 tools。
    rt.commit_then(
        vec![draft],
        usage_writes,
        |ids| {
            let assistant = ids.entries[0];
            Some(NextState::Running {
                checkpoint: json!({
                    "phase": PHASE_TOOLS,
                    "calls": calls,
                    "assistant": assistant,
                    "turns": turns,
                    "attempt": attempt,
                    "model": model,
                }),
            })
        },
        |ids| {
            let first = current
                .get("run")
                .and_then(|run| run.get("first"))
                .and_then(Value::as_i64)
                .unwrap_or(ids.entries[0]);
            Ok(live
                .write(
                    input.conversation,
                    &[
                        ("generation", None),
                        (
                            "run",
                            Some(run_fields(
                                &current,
                                &[("turns", Some(json!(turns))), ("first", Some(json!(first)))],
                            )),
                        ),
                    ],
                )
                .unwrap_or_default())
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// `tools` 相位的 checkpoint：每次调用结算都推进一次 `results`（`#159` 第 3 条）。
///
/// `results[i]` 是第 i 个调用的 `pi.tool-result` entry（没结算的是 `null`）；`controls` 给
/// 中途崩溃后重算 `terminate` / `handoff` 用（entry 里没有控制面）。`afterTools` 的终态
/// checkpoint 不再带 `controls`，只带 `results` 与两个布尔。
fn tools_checkpoint(
    cp: &Value,
    phase: &str,
    results: &[Option<Id>],
    controls: &[Option<ToolControl>],
    terminate: bool,
    handoff: bool,
) -> Value {
    let mut checkpoint = json!({
        "phase": phase,
        "calls": cp.get("calls").cloned().unwrap_or_else(|| json!([])),
        "assistant": cp.get("assistant").cloned().unwrap_or(Value::Null),
        "results": results.iter().flatten().copied().collect::<Vec<Id>>(),
        "attempt": cp.get("attempt").cloned().unwrap_or_else(|| json!(1)),
        "model": cp.get("model").cloned().unwrap_or(Value::Null),
        "turns": cp.get("turns").cloned().unwrap_or_else(|| json!(1)),
    });
    if phase == PHASE_TOOLS {
        if controls.iter().any(Option::is_some) {
            checkpoint["controls"] = serde_json::to_value(controls).unwrap_or(Value::Null);
        }
    } else {
        checkpoint["terminate"] = json!(terminate);
        checkpoint["handoff"] = json!(handoff);
    }
    checkpoint
}

/// 生产工具机器（#160 A，spec §8.5）：装了它，`pi.generation` 的 `tools` 相位不再直执行
/// 工具，而是**每个调用建一条 `pi.tool` 子任务**（owner = generation）并等它们终态；
/// gate 链 / park / 嵌套 / 恢复全部由任务机器（`tasks::tool`）承担。
///
/// 没装它（库层判据 / 假 backend）保持旧的就地执行路径（`execute_tool_with`）。
/// 生产路径（Sessions 的 `HarnessTurnDriver`）永远装它 —— 负向哨兵在
/// `nous-sessions/tests/a160_pi_tool_tasks.rs`：生产调工具而没有 `pi.tool` TaskRecord = 红。
#[derive(Clone)]
pub struct ToolMachinery {
    /// 工具执行面：解析 / 校验 / execute / cancel / callable（生产在 Sessions 层实现）。
    pub backend: Arc<dyn ToolBackend>,
    /// `beforeTool` / `afterTool` 链（#159① 的进程外 hook 帧路由；fail-closed 在链里）。
    pub hooks: Arc<dyn ToolHookRegistry>,
    /// #161 窗口 8：释放闸门（可选）。装了它，调度器在预留 `pi.tool` 子任务前问一次
    /// （Code Mode 用它先读父任务的持久 deadline、再决定放不放 owned nested）。
    pub release_gate: Option<Arc<dyn crate::tasks::ReleaseGate>>,
}

/// 一次 `pi.tool-result` 与它槽上的 `entry` **同一批**写：`commit_then` 的 `next_of` 把铸出来
/// 的 id 填进 checkpoint，`extra_of` 用同一个 id 收尾槽。
async fn phase_tools_direct(
    backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let _ = &registry;
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let calls = cp
        .get("calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let now = rt.now_ms();
    // D4 #153：入场一次提交（整轮槽 `pending`）→ 每调用 running / 进度 → 该调用的结果 entry
    // 与槽 `done` + `entry` **同一批** → 轮结束删槽。入场 / 进度在真适配器里做。
    backend
        .begin_tool_round(&calls)
        .await
        .map_err(|error| format!("tool round begin: {error}"))?;

    let mut call_ids: Vec<String> = Vec::with_capacity(calls.len());
    let mut result_ids: Vec<Option<Id>> = vec![None; calls.len()];
    // 旧 checkpoint（`#159` 之前）没有 `results` / `controls`：缺省就是「一个都还没结算」。
    if let Some(committed) = cp.get("results").and_then(Value::as_array) {
        for (index, id) in committed.iter().filter_map(Value::as_i64).enumerate() {
            if let Some(slot) = result_ids.get_mut(index) {
                *slot = Some(id);
            }
        }
    }
    let mut controls: Vec<Option<ToolControl>> = vec![None; calls.len()];
    if let Some(committed) = cp.get("controls").and_then(Value::as_array) {
        for (index, control) in committed.iter().enumerate() {
            if let Some(slot) = controls.get_mut(index) {
                *slot = serde_json::from_value(control.clone()).ok();
            }
        }
    }

    // 回放锚：槽上的 `entry` 指向一条已提交的 `pi.tool-result` 就复用它，不重跑工具。
    let replay_live = LiveDoc::read(rt, input.live).await?;
    let replay_live = replay_live.value();
    let entries = rt
        .entries(input.conversation, TRANSCRIPT_ENTRY_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    // checkpoint 说结算过、但那条 entry 不在库里（或身份对不上）→ 当没结算，重跑一次。
    // 「slot 说完成但库里没 entry」与「checkpoint 说有结果但 entry 没了」都这样收敛。
    for (index, id) in result_ids.iter_mut().enumerate() {
        let call_id = calls
            .get(index)
            .and_then(|call| call.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(entry_id) = *id {
            if stored_tool_result(&entries, entry_id, call_id).is_none() {
                *id = None;
            }
        }
    }

    for (index, call) in calls.iter().enumerate() {
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        let arguments = call.get("arguments").cloned().unwrap_or(Value::Null);
        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
        call_ids.push(call_id.to_string());

        if result_ids[index].is_none() {
            if let Some(entry_id) = slot_entry(&replay_live, call_id) {
                if stored_tool_result(&entries, entry_id, call_id).is_some() {
                    result_ids[index] = Some(entry_id);
                }
            }
        }

        // 槽上有可复用的结果（崩溃前已提交）：只推进 checkpoint 并收尾槽，不调 backend。
        if let Some(entry_id) = result_ids[index] {
            let finish_live = LiveDoc::read(rt, input.live).await?;
            let finish_snapshot = finish_live.snapshot.clone();
            let next_results = result_ids.clone();
            let next_controls = controls.clone();
            let next_cp = tools_checkpoint(
                &cp,
                PHASE_TOOLS,
                &next_results,
                &next_controls,
                false,
                false,
            );
            let call_id = call_id.to_string();
            rt.commit_then(
                Vec::new(),
                Vec::new(),
                move |_| {
                    Some(NextState::Running {
                        checkpoint: next_cp.clone(),
                    })
                },
                move |_| {
                    let Some(snapshot) = finish_snapshot.as_ref() else {
                        return Ok(Vec::new());
                    };
                    Ok(crate::harness::live::finish_tool_slots(
                        input.live,
                        snapshot,
                        &[(call_id.clone(), Some(entry_id))],
                    )
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .collect())
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            continue;
        }

        let result = backend.execute_tool_with(call_id, name, arguments).await;
        controls[index] = result.control.clone();
        let usage_writes =
            record_tool_usage(rt, &[(name.to_string(), result.usage.clone())]).await?;
        // 结果消息本身也带上工具自报的 usage（spec §8.4），记账由提交点并进 `pi.usage.tools`。
        let mut message = json!({
            "role": "toolResult",
            "toolCallId": call_id,
            "toolName": name,
            "content": [{ "type": "text", "text": result.content }],
            "isError": result.is_error,
            "timestamp": now,
        });
        if let Some(usage) = &result.usage {
            message["usage"] = usage.clone();
        }
        let draft = EntryDraft::new(
            "pi.tool-result",
            with_actor(json!({ "model": [message] }), &input),
        );
        let finish_live = LiveDoc::read(rt, input.live).await?;
        let finish_snapshot = finish_live.snapshot.clone();
        let base_results = result_ids.clone();
        let next_controls = controls.clone();
        let extra_results = result_ids.clone();
        let next_cp = cp.clone();
        let call_id = call_id.to_string();
        let committed = rt
            .commit_then(
                vec![draft],
                usage_writes,
                move |ids| {
                    let mut results = base_results.clone();
                    results[index] = ids.entries.first().copied();
                    Some(NextState::Running {
                        checkpoint: tools_checkpoint(
                            &next_cp,
                            PHASE_TOOLS,
                            &results,
                            &next_controls,
                            false,
                            false,
                        ),
                    })
                },
                move |ids| {
                    let Some(snapshot) = finish_snapshot.as_ref() else {
                        return Ok(Vec::new());
                    };
                    let mut results = extra_results.clone();
                    results[index] = ids.entries.first().copied();
                    let entry = results[index];
                    Ok(crate::harness::live::finish_tool_slots(
                        input.live,
                        snapshot,
                        &[(call_id.clone(), entry)],
                    )
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .collect())
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        result_ids[index] = committed.entry_ids.first().copied();
    }

    // 全部调用都结算了：算这一轮的控制面，然后进 `afterTools`。
    let terminate = !calls.is_empty()
        && controls
            .iter()
            .all(|control| control.as_ref().and_then(|c| c.terminate) == Some(true));
    let handoff = controls
        .iter()
        .rev()
        .find_map(|control| control.as_ref().and_then(|c| c.handoff.clone()));
    let mut drafts = Vec::new();
    // handoff：在工具结果之后追加一条 head=`self` 的 `pi.reset`，下一次请求就在新上下文。
    if let Some(text) = &handoff {
        let mut fields = serde_json::Map::new();
        fields.insert("head".to_string(), json!("self"));
        fields.insert(
            "model".to_string(),
            json!([{ "role": "user", "content": text, "timestamp": now }]),
        );
        if let Some(actor) = &input.actor {
            if let Ok(actor) = serde_json::to_value(actor) {
                fields.insert("actor".to_string(), actor);
            }
        }
        drafts.push(EntryDraft::new("pi.reset", Value::Object(fields)));
    }
    let final_cp = tools_checkpoint(
        &cp,
        PHASE_AFTER_TOOLS,
        &result_ids,
        &controls,
        terminate,
        handoff.is_some(),
    );
    rt.commit_then(
        drafts,
        Vec::new(),
        move |_| {
            Some(NextState::Running {
                checkpoint: final_cp.clone(),
            })
        },
        |_| Ok(Vec::new()),
    )
    .await
    .map_err(|error| error.to_string())?;
    // 轮结束：整键删 `tools`（生成回 request 的那次提交，上游同一条）。
    backend
        .end_tool_round()
        .await
        .map_err(|error| format!("tool round end: {error}"))?;
    Ok(())
}

// ── tools（任务机器路径，#160 A） ─────────────────────────────────────

/// `pi.tool-result` 按调用 id 找（合成结果的回放锚：崩溃后不重复合成）。
fn tool_result_by_call(entries: &[Value], call_id: &str) -> Option<Id> {
    for entry in entries {
        if entry.get("kind").and_then(Value::as_str) != Some("pi.tool-result") {
            continue;
        }
        let matches = entry
            .get("model")
            .and_then(Value::as_array)
            .and_then(|messages| messages.first())
            .and_then(|message| message.get("toolCallId"))
            .and_then(Value::as_str)
            == Some(call_id);
        if matches {
            return entry.get("id").and_then(Value::as_i64);
        }
    }
    None
}

/// 读已终态工具子任务的回执（#160 A）：`entryId` / `control` 进 `result_ids` / `controls`；
/// faulted / orphaned（没有结果 entry）按上下文错误**合成**一条 `pi.tool-result`（A5：
/// 不伪造普通成功结果），回放锚按调用 id 认，崩溃后不重复合成。
#[allow(clippy::too_many_arguments)]
async fn read_tool_outcomes(
    rt: &TaskRuntime,
    tasks: &[Option<Id>],
    calls: &[Value],
    entries: &[Value],
    result_ids: &mut Vec<Option<Id>>,
    controls: &mut Vec<Option<ToolControl>>,
    input: &GenerationInput,
    now: i64,
    cp: &Value,
) -> Result<(), String> {
    let ids: Vec<Id> = tasks.iter().flatten().copied().collect();
    let outcomes = rt
        .outcomes(&ids)
        .await
        .map_err(|error| error.to_string())?;
    let mut by_id = std::collections::BTreeMap::new();
    for (id, outcome) in ids.iter().zip(outcomes.iter()) {
        by_id.insert(*id, outcome.clone());
    }
    let mut synth: Vec<(usize, EntryDraft)> = Vec::new();
    for (index, task_id) in tasks.iter().enumerate() {
        if result_ids.get(index).copied().flatten().is_some() {
            continue;
        }
        let Some(task_id) = *task_id else { continue };
        let call = calls.get(index).cloned().unwrap_or(Value::Null);
        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(outcome) = by_id.get(&task_id) else { continue };
        let entry_id = outcome.pointer("/result/entryId").and_then(Value::as_i64);
        match entry_id {
            Some(entry_id) if stored_tool_result(entries, entry_id, &call_id).is_some() => {
                result_ids[index] = Some(entry_id);
                controls[index] = outcome
                    .pointer("/result/control")
                    .cloned()
                    .and_then(|control| serde_json::from_value(control).ok());
            }
            _ => {
                let state = outcome
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("faulted");
                let message = outcome
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(|text| text.to_string())
                    .unwrap_or_else(|| format!("Tool {name} ended without a result ({state})"));
                let message = json!({
                    "role": "toolResult",
                    "toolCallId": call_id,
                    "toolName": name,
                    "content": [{ "type": "text", "text": message }],
                    "isError": true,
                    "timestamp": now,
                });
                synth.push((
                    index,
                    EntryDraft::new("pi.tool-result", with_actor(json!({ "model": [message] }), input)),
                ));
            }
        }
    }
    if !synth.is_empty() {
        let indexes: Vec<usize> = synth.iter().map(|(index, _)| *index).collect();
        let indexes_after = indexes.clone();
        let drafts: Vec<EntryDraft> = synth.into_iter().map(|(_, draft)| draft).collect();
        let base_results = result_ids.clone();
        let next_controls = controls.clone();
        let base_cp = cp.clone();
        let committed = rt
            .commit_then(
                drafts,
                Vec::new(),
                move |ids| {
                    let mut results = base_results.clone();
                    for (offset, index) in indexes.iter().enumerate() {
                        results[*index] = ids.entries.get(offset).copied();
                    }
                    let mut checkpoint = tools_checkpoint(
                        &base_cp,
                        PHASE_TOOLS,
                        &results,
                        &next_controls,
                        false,
                        false,
                    );
                    // toolTasks 原样带过去：合成结果也算这一格结算了。
                    if let Some(tasks) = base_cp.get("toolTasks") {
                        checkpoint["toolTasks"] = tasks.clone();
                    }
                    Some(NextState::Running { checkpoint })
                },
                |_| Ok(Vec::new()),
            )
            .await
            .map_err(|error| error.to_string())?;
        for (offset, index) in indexes_after.iter().enumerate() {
            result_ids[*index] = committed.entry_ids.get(offset).copied();
        }
    }
    Ok(())
}

/// `tools` 相位（生产路径，#160 A / spec §8.5）：每个未结算的调用建一条 `pi.tool` 子任务
/// （owner = generation，unoffered 标进 input），一次提交进 `waiting`（AllSettled）；等它们
/// 全部终态后被唤醒，从子任务回执读 `entryId` / `control`，然后走与就地路径同一条轮尾
/// （terminate / handoff / `afterTools` checkpoint / 删槽）。
///
/// 回放锚（#159 第 3 条 + 本票）：checkpoint 的 `results`、槽上的 `entry`、以及**按调用 id
/// 已在转录里的结果**（合成的错误结果）三层都能把「已结算」认回来，不重跑、不重复合成。
async fn phase_tools_task(
    backend: Arc<dyn GenerationBackend>,
    tools: &ToolMachinery,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let _ = tools;
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let calls: Vec<Value> = cp
        .get("calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let now = rt.now_ms();
    // D4 #153：入场一次提交（整轮槽 `pending`，含 unoffered 标记）。
    backend
        .begin_tool_round(&calls)
        .await
        .map_err(|error| format!("tool round begin: {error}"))?;

    // 恢复 checkpoint 的 results / controls（旧 checkpoint 没有就全 None）。
    let mut result_ids: Vec<Option<Id>> = vec![None; calls.len()];
    if let Some(committed) = cp.get("results").and_then(Value::as_array) {
        for (index, id) in committed.iter().filter_map(Value::as_i64).enumerate() {
            if let Some(slot) = result_ids.get_mut(index) {
                *slot = Some(id);
            }
        }
    }
    let mut controls: Vec<Option<ToolControl>> = vec![None; calls.len()];
    if let Some(committed) = cp.get("controls").and_then(Value::as_array) {
        for (index, control) in committed.iter().enumerate() {
            if let Some(slot) = controls.get_mut(index) {
                *slot = serde_json::from_value(control.clone()).ok();
            }
        }
    }

    let replay_live = LiveDoc::read(rt, input.live).await?;
    let replay_live_value = replay_live.value();
    let entries = rt
        .entries(input.conversation, TRANSCRIPT_ENTRY_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    for (index, call) in calls.iter().enumerate() {
        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
        // checkpoint 说结算过、entry 不在库（或身份对不上）→ 当没结算，重跑一次。
        if let Some(entry_id) = result_ids[index] {
            if stored_tool_result(&entries, entry_id, call_id).is_none() {
                result_ids[index] = None;
            }
        }
        // 槽上的 `entry` 指向一条已提交的 `pi.tool-result` 就复用它（#159 第 3 条）。
        if result_ids[index].is_none() {
            if let Some(entry_id) = slot_entry(&replay_live_value, call_id) {
                if stored_tool_result(&entries, entry_id, call_id).is_some() {
                    result_ids[index] = Some(entry_id);
                }
            }
        }
        // 合成结果的回放锚：转录里已经有这条调用的结果（上一趟合成的）就复用。
        if result_ids[index].is_none() {
            result_ids[index] = tool_result_by_call(&entries, call_id);
        }
    }

    // 已建过的工具任务：读它们的回执（`waiting` 的门保证全部终态才回到这一相位）。
    let spawned: Vec<Option<Id>> = cp
        .get("toolTasks")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().map(|id| id.as_i64()).collect())
        .unwrap_or_default();
    if let Some(tasks) = cp
        .get("toolTasks")
        .and_then(Value::as_array)
        .cloned()
        .map(|ids| ids.iter().map(|id| id.as_i64()).collect::<Vec<Option<Id>>>())
    {
        if tasks.iter().any(Option::is_some) {
            read_tool_outcomes(
                rt,
                &tasks,
                &calls,
                &entries,
                &mut result_ids,
                &mut controls,
                &input,
                now,
                &cp,
            )
            .await?;
        }
    }
    // 还有没结算的调用 → 建**下一个**的 `pi.tool` 子任务（一次提交）并 `waiting` 等它终态。
    // 顺序轮（spec §8.5：一次提交建下一个调用的任务并等它；并行轮是 executionMode 声明面，
    // 后续票接，这里不预支）。
    {
        let unsettled: Vec<usize> = (0..calls.len())
            .filter(|index| result_ids[*index].is_none())
            .take(1)
            .collect();
        if !unsettled.is_empty() {
            let unoffered = backend.unoffered_tool_calls(&calls).await?;
            let children: Vec<NewTask> = unsettled
                .iter()
                .map(|&index| {
                    let call = &calls[index];
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = call.get("arguments").cloned().unwrap_or(Value::Null);
                    let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
                    let spec = ToolCallSpec {
                        tool: name.to_string(),
                        arguments,
                        call_id: call_id.to_string(),
                        nested: None,
                        unoffered: unoffered.get(index).copied().unwrap_or(false),
                    };
                    NewTask {
                        conversation_id: input.conversation,
                        kind: TOOL_TASK.to_string(),
                        version: TOOL_TASK_VERSION,
                        input: spec.to_input(),
                        owner: Some(task.id),
                        background: false,
                        abandon_on_restart: false,
                        checkpoint: json!({ "phase": crate::tasks::tool::PHASE_CALL }),
                    }
                })
                .collect();
            // 槽 → 任务的指针（同一次提交）：`pi.live.tools[i].taskId`。
            let live = LiveDoc::read(rt, input.live).await?;
            let live_snapshot = live.snapshot.clone();
            let slot_calls: Vec<String> = unsettled
                .iter()
                .map(|&index| {
                    calls[index]
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                })
                .collect();
            let total = calls.len();
            let base_results = result_ids.clone();
            let next_controls = controls.clone();
            let base_cp = cp.clone();
            let spawned_for_next = spawned.clone();
            rt.spawn_children(
                children,
                Vec::new(),
                Vec::new(),
                move |ids| {
                    // 累积：已结算/已建的 id 保留，新子任务写进它那一格。
                    let mut tool_tasks: Vec<Value> = spawned_for_next.iter().map(|id| match id {
                        Some(id) => json!(id),
                        None => Value::Null,
                    }).collect();
                    tool_tasks.resize(total, Value::Null);
                    for (offset, child) in ids.children.iter().enumerate() {
                        if let Some(index) = unsettled.get(offset) {
                            tool_tasks[*index] = json!(child);
                        }
                    }
                    let mut checkpoint = tools_checkpoint(
                        &base_cp,
                        PHASE_TOOLS,
                        &base_results,
                        &next_controls,
                        false,
                        false,
                    );
                    checkpoint["toolTasks"] = Value::Array(tool_tasks);
                    Some(NextState::Waiting {
                        on: ids.children.clone(),
                        policy: JoinPolicy::AllSettled,
                        checkpoint,
                    })
                },
                move |ids| {
                    let Some(snapshot) = live_snapshot.as_ref() else {
                        return Ok(Vec::new());
                    };
                    let entries: Vec<(String, Id)> = slot_calls
                        .iter()
                        .zip(ids.children.iter())
                        .map(|(call_id, child)| (call_id.clone(), *child))
                        .collect();
                    Ok(
                        crate::harness::live::set_tool_slot_tasks(
                            input.live,
                            snapshot,
                            &entries,
                        )
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .collect(),
                    )
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            return Ok(());
        }
    }

    // 轮尾：与就地路径同一条（terminate / handoff / `afterTools` checkpoint / 删槽）。
    let terminate = !calls.is_empty()
        && controls
            .iter()
            .all(|control| control.as_ref().and_then(|c| c.terminate) == Some(true));
    let handoff = controls
        .iter()
        .rev()
        .find_map(|control| control.as_ref().and_then(|c| c.handoff.clone()));
    let mut drafts = Vec::new();
    if let Some(text) = &handoff {
        let mut fields = serde_json::Map::new();
        fields.insert("head".to_string(), json!("self"));
        fields.insert(
            "model".to_string(),
            json!([{ "role": "user", "content": text, "timestamp": now }]),
        );
        if let Some(actor) = &input.actor {
            if let Ok(actor) = serde_json::to_value(actor) {
                fields.insert("actor".to_string(), actor);
            }
        }
        drafts.push(EntryDraft::new("pi.reset", Value::Object(fields)));
    }
    let final_cp = tools_checkpoint(
        &cp,
        PHASE_AFTER_TOOLS,
        &result_ids,
        &controls,
        terminate,
        handoff.is_some(),
    );
    rt.commit_then(
        drafts,
        Vec::new(),
        move |_| {
            Some(NextState::Running {
                checkpoint: final_cp.clone(),
            })
        },
        |_| Ok(Vec::new()),
    )
    .await
    .map_err(|error| error.to_string())?;
    // 轮结束：整键删 `tools`（生成回 request 的那次提交，上游同一条）。
    backend
        .end_tool_round()
        .await
        .map_err(|error| format!("tool round end: {error}"))?;
    Ok(())
}

// ── afterTools ───────────────────────────────────────────────────────

/// 一轮所有工具终态之后（spec §8.3 `afterTools`）：
///
/// - 第一次进来问 `afterTools` 链（全跑，任务按扩展序拼接），建子任务并等它们；
/// - 子任务全部终态后再进来：任何任务以 `{terminate:true}` 完成，本轮就按「所有调用都要求
///   terminate」结束 run；
/// - 然后走本轮边界（排队 reset / maxTurns / terminate / 回 request）。
async fn phase_after_tools(
    backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let attempt = cp.get("attempt").and_then(Value::as_u64).unwrap_or(1);
    let model = cp.get("model").cloned().unwrap_or(Value::Null);
    let turns = cp.get("turns").and_then(Value::as_u64).unwrap_or(1);
    let terminate = cp.get("terminate").and_then(Value::as_bool).unwrap_or(false);
    let handoff = cp.get("handoff").and_then(Value::as_bool).unwrap_or(false);
    let assistant = cp.get("assistant").and_then(Value::as_i64);
    let results: Vec<Id> = cp
        .get("results")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();

    if cp.get("asked").and_then(Value::as_bool) != Some(true) {
        let hooks = hooks_of(&registry, input.conversation);
        let snapshot = snapshot_of(rt);
        let api = GenerationHookApi { rt };
        let ask = HookAsk::new(input.conversation, &snapshot, &api);
        let requested = ask
            .after_tools(&hooks, assistant.unwrap_or(input.entry_id), &results)
            .await
            .map_err(hook_problem)?;
        report_all(registry.as_ref(), &ask);
        let mut children = Vec::new();
        for request in requested {
            children.extend(checked_children(
                registry.as_ref(),
                input.conversation,
                rt.task_id(),
                &request.hook,
                vec![request.task],
            ));
        }
        if !children.is_empty() {
            let live = LiveDoc::read(rt, input.live).await?;
            let current = live.value();
            rt.spawn_children(
                children,
                Vec::new(),
                Vec::new(),
                |ids| {
                    Some(NextState::Waiting {
                        on: ids.children.clone(),
                        policy: JoinPolicy::AllSettled,
                        checkpoint: json!({
                            "phase": PHASE_AFTER_TOOLS,
                            "asked": true,
                            "assistant": assistant,
                            "results": results,
                            "tasks": ids.children,
                            "attempt": attempt,
                            "model": model,
                            "turns": turns,
                            "terminate": terminate,
                            "handoff": handoff,
                        }),
                    })
                },
                |ids| {
                    Ok(live
                        .write(
                            input.conversation,
                            &[(
                                "generation",
                                Some(generation_park(
                                    &current,
                                    attempt,
                                    None,
                                    Some(json!({
                                        "on": ids.children,
                                        "policy": "allSettled"
                                    })),
                                    &[],
                                )),
                            )],
                        )
                        .unwrap_or_default())
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            return Ok(());
        }
        return end_round(
            backend, registry, rt, &input, task, &cp, terminate, handoff, turns, attempt, &model,
            assistant, &results,
        )
        .await;
    }

    // 已问过：子任务全部终态（`waiting` 的 gate 保证），读它们的回答。
    let tasks: Vec<Id> = cp
        .get("tasks")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let outcomes = rt
        .outcomes(&tasks)
        .await
        .map_err(|error| error.to_string())?;
    let asked_terminate = outcomes.iter().any(after_tools_terminate);
    end_round(
        backend,
        registry,
        rt,
        &input,
        task,
        &cp,
        terminate || asked_terminate,
        handoff,
        turns,
        attempt,
        &model,
        assistant,
        &results,
    )
    .await
}

/// 一轮的边界（spec §8.5）：排队 reset 先落地；`maxTurns` 到限以 `turn_limit` 结算；全 terminate
/// 结束 run（选中了 `afterRun` 就先进 `finish`）；否则回到 `request` 开下一轮。
#[allow(clippy::too_many_arguments)]
async fn end_round(
    backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
    rt: &TaskRuntime,
    input: &GenerationInput,
    task: &TaskRecord,
    cp: &Value,
    terminate: bool,
    handoff: bool,
    turns: u64,
    attempt: u64,
    model: &Value,
    assistant: Option<Id>,
    results: &[Id],
) -> Result<(), String> {
    // 崩溃续跑：reset 已经落过，只剩终态那一次提交。
    if cp.get("reset_placed").and_then(Value::as_bool) == Some(true) {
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
            return end_at_queued_reset(rt, input, task, cp, doc, &items, model, attempt, turns)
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
            apply_post_tools_boundary(rt, input, doc, &plan, model, attempt).await?;
        }
    }

    // 这一轮继续跑（再请求一次）时，排队的被动写（压缩摘要）还在等真正的结束边界。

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
                input,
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

    // 全 terminate：run 结束，答案是工具调用那条 assistant（spec §8.3）。
    if terminate {
        let answer = match assistant {
            Some(assistant) => assistant,
            None => latest_tool_assistant(rt, input.conversation, input.submission)
                .await
                .unwrap_or(input.entry_id),
        };
        // spec §7.2 `RunSummary.last`：terminate 轮的 last 是它最新的结果；带 handoff 时是
        // 那条 reset（它在结果之后落下，是这一轮最后一条 entry）。
        let last = if handoff {
            latest_reset_id(rt, input.conversation)
                .await
                .or_else(|| results.last().copied())
        } else {
            results.last().copied()
        };
        let live = LiveDoc::read(rt, input.live).await?;
        let current = live.value();
        let hooks = hooks_of(&registry, input.conversation);
        if after_run_selected(&hooks) {
            // 回答先落库、输入先结算；`pi.live.run` 保留（`inputs: []`、`afterRun: {}`），进 finish。
            let mut writes =
                settle_run_inputs(rt, input.live, task.id, Some(answer), None).await?;
            writes.extend(live.write(
                input.conversation,
                &[
                    ("generation", None),
                    ("tools", None),
                    (
                        "run",
                        Some(run_fields(
                            &current,
                            &[("inputs", Some(json!([]))), ("afterRun", Some(json!({})))],
                        )),
                    ),
                ],
            )?);
            let next = NextState::Running {
                checkpoint: json!({
                    "phase": PHASE_FINISH,
                    "answer": answer,
                    "attempt": attempt,
                    "model": model,
                    "run": run_summary("terminate", &current, answer, last),
                }),
            };
            rt.commit_with(Some(next), Vec::new(), writes)
                .await
                .map_err(|error| error.to_string())?;
            return Ok(());
        }
        // final 边界：答案 entry 已经在转录里（工具调用那条），这一步放边界 + 结束。
        return apply_final_boundary(rt, input, model, None, answer, last).await;
    }

    // 否则回到 request 开下一轮；带 handoff 时下一次请求就在新上下文（reset 已在上面落下）。
    let extra = live_write(rt, input.live, &[("generation", None)]).await?;
    let next = NextState::Running {
        checkpoint: json!({
            "phase": PHASE_REQUEST,
            "attempt": attempt,
            "model": model,
        }),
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
            "phase": PHASE_AFTER_TOOLS,
            "asked": true,
            "reset_placed": true,
            "assistant": cp.get("assistant").cloned().unwrap_or(Value::Null),
            "results": cp.get("results").cloned().unwrap_or(json!([])),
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
    let mut extra = live_write(
        rt,
        input.live,
        &end_fields(Some(run_failure(input, task.id, "reset", None))),
    )
    .await?;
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
    let input = input_of(task)?;
    let attempt = attempt_of(task);
    let until = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("until"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if until > rt.now_ms().max(0) as u64 {
        // 提前醒：同一 checkpoint 再睡。`#159` 第 3 条：旧文档没有 `sleeping` 也在这里补上，
        // 让「睡到什么时候、为什么」在 park 之后读得到。
        let extra = write_generation_park(
            rt,
            &input,
            attempt,
            Some(json!({ "until": until, "reason": "retry" })),
            None,
            &[],
        )
        .await?;
        rt.commit_with(
            Some(NextState::Sleeping {
                checkpoint: checkpoint(task).cloned().unwrap_or(Value::Null),
                until: Some(until),
                signals: Vec::new(),
            }),
            Vec::new(),
            extra,
        )
        .await
        .map_err(|error| error.to_string())?;
        return Ok(());
    }
    let next = NextState::Running {
        checkpoint: {
            let mut next_checkpoint = json!({
                "phase": PHASE_PREPARE,
                "attempt": attempt + 1,
            });
            // 溢出的那次压缩重试跨过 retry 睡眠：`compacted` 带着走，否则重试后又能再压一次。
            if let Some(compacted) = checkpoint(task)
                .and_then(|value| value.get("compacted"))
                .and_then(Value::as_i64)
            {
                next_checkpoint["compacted"] = json!(compacted);
            }
            next_checkpoint
        },
    };
    // 到点了：`sleeping` / `retry` 一起删，别让客户端还显示在睡。
    let extra = write_generation_park(rt, &input, attempt, None, None, &[("retry", None)]).await?;
    rt.commit_with(Some(next), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// ── poll ──────────────────────────────────────────────────────────────

async fn phase_poll(
    backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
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
        // `#159` 第 3 条：睡在 provider 的延后响应上也要能从 live 读出来。
        let extra = write_generation_park(
            rt,
            &input,
            attempt,
            Some(json!({ "until": poll_at, "reason": "deferred" })),
            None,
            &[("deferred", Some(json!({ "pollAt": poll_at })))],
        )
        .await?;
        rt.commit_with(
            Some(NextState::Sleeping {
                checkpoint: cp,
                until: Some(poll_at),
                signals: Vec::new(),
            }),
            Vec::new(),
            extra,
        )
        .await
        .map_err(|e| e.to_string())?;
        return Ok(());
    }
    // 到点了：先去 `sleeping` / `deferred`，再去拿响应（拿不到时 retry 会重新写）。
    let extra = write_generation_park(rt, &input, attempt, None, None, &[("deferred", None)]).await?;
    rt.commit_writes(extra).await.map_err(|e| e.to_string())?;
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
    let compacted = cp.get("compacted").and_then(Value::as_i64);
    classify(
        backend,
        registry,
        task,
        rt,
        &input,
        attempt,
        &model,
        None,
        message,
        Some(poll_at),
        compacted,
    )
    .await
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

/// `finish`：run 回答之后问 `afterRun` 链（spec §8.3）。
///
/// 回答 entry、输入结算都在进 `finish` 之前的那次提交里落定（`end_stop_answer` /
/// `end_round` 的 terminate 支）；这里只决定「还在等哪些任务」。
///
/// 崩溃语义（票面判据）：崩溃在**建任务之前** → 重进本相位、重问一次 hook（什么也没建）；
/// 建任务与 `waiting` 是同一次提交 → 崩溃在**建之后**只会续 `drain` 的等待，绝不再问。
async fn phase_finish(
    _backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let answer = cp
        .get("answer")
        .and_then(Value::as_i64)
        .or_else(|| {
            cp.get("run")
                .and_then(|run| run.get("answer"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(input.entry_id);
    let run = cp.get("run").cloned().unwrap_or_else(|| {
        json!({ "reason": "answer", "first": answer, "answer": answer, "last": answer })
    });
    // 到重启上限：run 以 completed + 答案结束，不跑任务、不留 runFailure（spec §8.3）。
    let limit = rt.restart_limit();
    if task.restarts.is_some() && limit.reached(task) {
        return end_answered(rt, task, answer).await;
    }

    let hooks = hooks_of(&registry, input.conversation);
    let snapshot = snapshot_of(rt);
    let api = GenerationHookApi { rt };
    let ask = HookAsk::new(input.conversation, &snapshot, &api);
    let requested = ask
        .after_run(&hooks, &run)
        .await
        .map_err(hook_problem)?;
    report_all(registry.as_ref(), &ask);
    let mut children = Vec::new();
    for request in requested {
        children.extend(checked_children(
            registry.as_ref(),
            input.conversation,
            rt.task_id(),
            &request.hook,
            vec![request.task],
        ));
    }
    if children.is_empty() {
        let model = cp.get("model").cloned().unwrap_or(Value::Null);
        return apply_final_boundary(rt, &input, &model, None, answer, None).await;
    }

    let live = LiveDoc::read(rt, input.live).await?;
    let current = live.value();
    rt.spawn_children(
        children,
        Vec::new(),
        Vec::new(),
        |ids| {
            Some(NextState::Waiting {
                on: ids.children.clone(),
                policy: JoinPolicy::AllSettled,
                checkpoint: json!({
                    "phase": PHASE_DRAIN,
                    "answer": answer,
                    "run": run,
                    "tasks": ids.children,
                }),
            })
        },
        |ids| {
            let attempt = cp.get("attempt").and_then(Value::as_u64).unwrap_or(1);
            Ok(live
                .write(
                    input.conversation,
                    &[
                        (
                            "generation",
                            Some(generation_park(
                                &current,
                                attempt,
                                None,
                                Some(json!({
                                    "on": ids.children,
                                    "policy": "allSettled"
                                })),
                                &[],
                            )),
                        ),
                        (
                            "run",
                            Some(run_fields(
                                &current,
                                &[("afterRun", Some(json!({ "tasks": ids.children })))],
                            )),
                        ),
                    ],
                )
                .unwrap_or_default())
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// `drain`：`afterRun` 的任务全部终态（无论结局），run 结束（spec §8.3）。
async fn phase_drain(
    _backend: Arc<dyn GenerationBackend>,
    _registry: Arc<dyn GenerationHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let answer = cp
        .get("answer")
        .and_then(Value::as_i64)
        .or_else(|| {
            cp.get("run")
                .and_then(|run| run.get("answer"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(input.entry_id);
    let limit = rt.restart_limit();
    if task.restarts.is_some() && limit.reached(task) {
        return end_answered(rt, task, answer).await;
    }
    let tasks: Vec<Id> = cp
        .get("tasks")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    if !tasks.is_empty() {
        // 结局不影响 run 的结束（`whatever its outcome`），读一遍只为了让「没终态」成为硬错误。
        rt.outcomes(&tasks)
            .await
            .map_err(|error| error.to_string())?;
    }
    let model = cp.get("model").cloned().unwrap_or(Value::Null);
    apply_final_boundary(rt, &input, &model, None, answer, None).await
}

/// `yield`：`onYield` 的任务全部终态（spec §8.3）。
///
/// 第一个（按创建序）以 `{continue}` 完成的「合法 `UserInput`」给出续跑；它在 inbox 里有排队的
/// steer / follow-up / reset 时不生效。没有续跑时 run 按 `stop` 的回答结束：选中了 `afterRun`
/// 就进 `finish`，否则当场结束。
async fn phase_yield(
    _backend: Arc<dyn GenerationBackend>,
    registry: Arc<dyn GenerationHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let answer = cp
        .get("answer")
        .and_then(Value::as_i64)
        .unwrap_or(input.entry_id);
    let tasks: Vec<Id> = cp
        .get("tasks")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let outcomes = rt
        .outcomes(&tasks)
        .await
        .map_err(|error| error.to_string())?;
    let limit = rt.restart_limit();
    if task.restarts.is_some() && limit.reached(task) {
        return end_answered(rt, task, answer).await;
    }
    let continuation = tasks
        .iter()
        .zip(outcomes.iter())
        .find_map(|(_, outcome)| YieldAnswer::from_outcome(outcome));

    let live = LiveDoc::read(rt, input.live).await?;
    let current = live.value();

    if let Some(YieldAnswer::Continue(continuation)) = continuation {
        if !plan_defers_continuation(rt, &input).await {
            // 答案已经在进 `yield` 的那次提交里落过了（`answer_entry: None`）：这一步只交接。
            return hand_over_to_successor(rt, &input, answer, None, Vec::new(), continuation)
                .await;
        }
    }

    // 回答成立。选中了 `afterRun` → 进 finish（输入先结算 done）；否则走 final 边界。
    let hooks = hooks_of(&registry, input.conversation);
    let model = cp.get("model").cloned().unwrap_or(Value::Null);
    if after_run_selected(&hooks) {
        let mut writes =
            settle_run_inputs(rt, input.live, rt.task_id(), Some(answer), None).await?;
        writes.extend(live.write(
            input.conversation,
            &[
                ("generation", None),
                ("run", Some(run_fields(&current, &[("yield", None)]))),
            ],
        )?);
        let next = NextState::Running {
            checkpoint: json!({
                "phase": PHASE_FINISH,
                "answer": answer,
                "attempt": cp.get("attempt").cloned().unwrap_or(json!(1)),
                "model": model,
                "run": run_summary("answer", &current, answer, None),
            }),
        };
        rt.commit_with(Some(next), Vec::new(), writes)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    // 答案已经落过（`entry: None`），这一步只放边界。
    apply_final_boundary(rt, &input, &model, None, answer, None).await
}

// ── abort ─────────────────────────────────────────────────────────────

async fn abort_handler(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let phase = phase_of(task);
    // `finish` / `drain` / `yield`：run 已经答过了（spec §8.3 abort handler）—— 删 `run`、
    // 不记 `runFailure`，按 completed + 答案结束；`yield` 里用 `run.yield.answer`。
    if matches!(phase.as_str(), PHASE_FINISH | PHASE_DRAIN | PHASE_YIELD) {
        let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
        let answer = cp
            .get("answer")
            .and_then(Value::as_i64)
            .or_else(|| {
                cp.get("run")
                    .and_then(|run| run.get("answer"))
                    .and_then(Value::as_i64)
            })
            .or_else(|| {
                cp.get("run")
                    .and_then(|run| run.get("yield"))
                    .and_then(|yield_| yield_.get("answer"))
                    .and_then(Value::as_i64)
            })
            .unwrap_or(input.entry_id);
        let extra = live_write(rt, input.live, &end_fields(None)).await?;
        let outcome = json!({ "status": "completed", "result": { "entryId": answer } });
        rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    // 轮询中的延后响应：取消它（失败只记不改结局）。
    if phase == PHASE_POLL {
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

/// 构造 `pi.generation` 的 [`TaskSpec`]（版本 3，9 个相位）。
///
/// 版本号不动：上游把 `afterTools` / `yield` 这两相位算在 **version 3** 里（A3 先落了另外 7 个），
/// 记录形状向后兼容 —— 旧 checkpoint 没有 `assistant` / `results` 时按缺省处理。
pub fn generation_spec(backend: Arc<dyn GenerationBackend>) -> Arc<TaskSpec> {
    generation_spec_with_hooks(backend, Arc::new(crate::tasks::generation_hooks::NoGenerationHooks))
}

/// 带 hook 注册表的 `pi.generation` 定义（C4 #147）。
pub fn generation_spec_with_hooks(
    backend: Arc<dyn GenerationBackend>,
    hooks: Arc<dyn GenerationHookRegistry>,
) -> Arc<TaskSpec> {
    generation_spec_full(backend, hooks, None)
}

/// 同上，但装上生产工具机器（#160 A）：`tools` 相位走 `pi.tool` 任务而不是就地执行。
pub fn generation_spec_full(
    backend: Arc<dyn GenerationBackend>,
    hooks: Arc<dyn GenerationHookRegistry>,
    tools: Option<ToolMachinery>,
) -> Arc<TaskSpec> {
    /// 一个相位的纯入口（backend + hook 注册表 + 任务 + 运行时）。
    type PhaseEntry = fn(
        Arc<dyn GenerationBackend>,
        Arc<dyn GenerationHookRegistry>,
        TaskRecord,
        TaskRuntime,
    ) -> crate::tasks::defs::HandlerFut;

    fn of(
        backend: Arc<dyn GenerationBackend>,
        registry: Arc<dyn GenerationHookRegistry>,
        f: PhaseEntry,
    ) -> Arc<dyn PhaseHandler> {
        let backend = backend.clone();
        let registry = registry.clone();
        Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
            f(backend.clone(), registry.clone(), task, rt)
        }))
    }
    let phases = vec![
        (
            PHASE_PREPARE.to_string(),
            of(backend.clone(), hooks.clone(), |b, _h, task, rt| {
                Box::pin(async move { phase_prepare(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_REQUEST.to_string(),
            of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_request(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_RETRY.to_string(),
            of(backend.clone(), hooks.clone(), |b, _h, task, rt| {
                Box::pin(async move { phase_retry(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_POLL.to_string(),
            of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_poll(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_TOOLS.to_string(),
            {
                // #160 A：装了工具机器走任务路径（每个调用一条 `pi.tool` 子任务），
                // 没装保持就地执行（库层判据 / 假 backend）。
                let backend = backend.clone();
                let machinery = tools.clone();
                Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
                    let backend = backend.clone();
                    let machinery = machinery.clone();
                    Box::pin(async move {
                        match machinery {
                            Some(tools) => phase_tools_task(backend, &tools, &task, &rt).await,
                            None => {
                                let hooks = Arc::new(
                                    crate::tasks::generation_hooks::NoGenerationHooks,
                                );
                                phase_tools_direct(backend, hooks, &task, &rt).await
                            }
                        }
                    }) as crate::tasks::defs::HandlerFut
                }))
            },
        ),
        (
            PHASE_AFTER_TOOLS.to_string(),
            of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_after_tools(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_FINISH.to_string(),
            of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_finish(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_DRAIN.to_string(),
            of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_drain(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_YIELD.to_string(),
            of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_yield(b, h, &task, &rt).await })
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
    /// 任务**睡在非就绪态**（没到点、也没有 signal 值）：这一轮不推进它，也不阻塞整轮 ——
    /// 交给宿主唤醒（§5.6 的 `wake` / `due_sleeps`，B1/B2）。`true` 时 submission 保持
    /// `placed`，不结算（run 还在，只是在睡）。
    pub parked: bool,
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
    let (_record, outcome) = drive_task(scheduler, task_id, &clock).await?;
    Ok(outcome)
}

/// 把一条任务（以及它 `waiting` 的子任务）驱动到终态；睡在非就绪态时返回
/// `parked`（见 [`GenerationOutcome::parked`]）。
///
/// 除了 generation，还要驱动 `hookTask` 的子任务（`afterTools` / `yield` / `afterRun` 那一层）：
/// `waiting` 的 gate 只表示「等它们终态」，不会自己推动它们。子任务自己也可能 `waiting`（它的
/// 子任务），所以用一个显式的栈走所有权树（不用递归：那会把 boxed future 变成 `!Send`，
/// 而 `reserve()` 借的 `&dyn TaskMigrator` 不是 `Sync`）。ownership 图无环，不会转圈。
async fn drive_task(
    scheduler: &Arc<Scheduler>,
    root: Id,
    clock: &Arc<dyn Clock>,
) -> Result<(TaskRecord, GenerationOutcome), String> {
    let outcome_of = |record: &TaskRecord| GenerationOutcome {
        outcome: record.state.get("outcome").cloned().unwrap_or(Value::Null),
        entry_id: record
            .state
            .get("outcome")
            .and_then(|outcome| outcome.get("result"))
            .and_then(|result| result.get("entryId"))
            .and_then(Value::as_i64),
        parked: false,
    };
    let mut stack: Vec<Id> = vec![root];
    loop {
        let task_id = *stack
            .last()
            .ok_or_else(|| "generation driving stack ran dry".to_string())?;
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
            TaskStatus::Terminal | TaskStatus::Completing => {
                if task_id == root {
                    let outcome = outcome_of(&record);
                    return Ok((record, outcome));
                }
                stack.pop();
            }
            TaskStatus::Sleeping => {
                // 睡着的任务**不进「现在可跑」集合**（评审 fixspec ②）：只由 signal 投递
                // （B2 `ready_signal`）、deadline 到期，或 abort mark 唤醒。没到点、没值、
                // 没人取消 → 这一轮**不推进**它：不空转（旧代码立刻 `run_task_now` → 相位再睡，
                // 热自旋），也不拿 `clock.wait_until` 阻塞整轮（那绕过 §5.6 的 onWake / 轮询契约）。
                // abort mark（#160 B3：poll 期间取消）：spec §5.4「abort mark 让 pending 工作
                // 到达它的 abort handler」—— 睡着也一样要收敛，不能等到 pollAt。
                let due = sleep_deadline(&record)
                    .map(|until| until <= clock.now_ms())
                    .unwrap_or(false);
                if due || signals::ready_signal(&record).is_some() || record.abort_requested {
                    scheduler
                        .run_task_now(task_id, mode)
                        .await
                        .map_err(|error| error.to_string())?;
                } else {
                    return Ok((
                        record,
                        GenerationOutcome {
                            outcome: Value::Null,
                            entry_id: None,
                            parked: true,
                        },
                    ));
                }
            }
            TaskStatus::Waiting => {
                let on = crate::tasks::machine::waiting_on(&record).unwrap_or_default();
                let mut pushed = false;
                for child in on {
                    let Some(child_record) = scheduler
                        .host()
                        .load(child)
                        .await
                        .map_err(|error| error.to_string())?
                    else {
                        continue;
                    };
                    if matches!(status(&child_record), Ok(TaskStatus::Terminal)) {
                        continue;
                    }
                    stack.push(child);
                    pushed = true;
                }
                if !pushed {
                    scheduler
                        .run_task_now(task_id, crate::tasks::runtime::InvocationMode::Run)
                        .await
                        .map_err(|error| error.to_string())?;
                }
            }
            TaskStatus::Pending | TaskStatus::Running => {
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
    run_generation_with(
        session,
        clock,
        backend,
        Arc::new(crate::tasks::generation_hooks::NoGenerationHooks),
        input,
    )
    .await
}

/// 同 [`run_generation`]，但带上 generation hook 注册表（C4 #147）。
///
/// 注册表同时给出「这条会话问哪些 hook」与「`hookTask` 能建哪些任务」——后者会一起进调度器的
/// 任务注册表，否则 hook 请求的子任务没有定义可解析。
pub async fn run_generation_with(
    session: Arc<Session>,
    clock: Arc<dyn Clock>,
    backend: Arc<dyn GenerationBackend>,
    hooks: Arc<dyn GenerationHookRegistry>,
    input: GenerationInput,
) -> Result<GenerationOutcome, String> {
    run_with_registry(
        session,
        clock,
        generation_registry_with_hooks(backend, hooks),
        input,
    )
    .await
}

/// #160 A：生产路径入口 —— 装上工具机器，`pi.tool` 进调度器注册表，工具轮走任务语义。
pub async fn run_generation_with_tools(
    session: Arc<Session>,
    clock: Arc<dyn Clock>,
    backend: Arc<dyn GenerationBackend>,
    hooks: Arc<dyn GenerationHookRegistry>,
    tools: ToolMachinery,
    input: GenerationInput,
) -> Result<GenerationOutcome, String> {
    run_with_registry(
        session,
        clock,
        generation_registry_full(backend, hooks, Some(tools)),
        input,
    )
    .await
}

/// 公共驱动体：开 scoped 调度器 → 接管或新建 generation → 驱动到终态 / 稳定睡眠。
async fn run_with_registry(
    session: Arc<Session>,
    clock: Arc<dyn Clock>,
    registry: Arc<dyn TaskRegistry>,
    input: GenerationInput,
) -> Result<GenerationOutcome, String> {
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
    // final 边界可能在同一提交里起了后继 generation（选中的 steer / followUp）。它属于
    // 同一次「run 的延续」，这里接着把它驱动到终态（spec §6 final boundary）。
    loop {
        let outcome = drive_to_end(&scheduler, task_id, clock.clone()).await?;
        if outcome.parked {
            // 睡在非就绪态（没到点、无 signal 值）：这一轮不推进它，也不结算submission ——
            // run 还在（由宿主循环在 §5.6 的唤醒点续跑，评审 fixspec ②⑤）。
            return Ok(outcome);
        }
        if let Some(next) = current_run_task(&session, input.live).await {
            if next != task_id {
                if let Some(record) = scheduler.host().load(next).await.map_err(|e| e.to_string())? {
                    if !matches!(status(&record), Ok(TaskStatus::Terminal)) {
                        task_id = next;
                        continue;
                    }
                }
            }
        }
        settle_outcome(&session, input.submission, &outcome).await?;
        return Ok(outcome);
    }
}

/// 用给定 backend 建一个只含 `pi.generation` + `pi.compaction` 的 registry。
pub fn generation_registry(backend: Arc<dyn GenerationBackend>) -> Arc<dyn TaskRegistry> {
    generation_registry_with_hooks(
        backend,
        Arc::new(crate::tasks::generation_hooks::NoGenerationHooks),
    )
}

/// 带上 generation hook 的 registry：`pi.generation` + `pi.compaction` + 全部已安装的 hook 任务定义。
pub fn generation_registry_with_hooks(
    backend: Arc<dyn GenerationBackend>,
    hooks: Arc<dyn GenerationHookRegistry>,
) -> Arc<dyn TaskRegistry> {
    generation_registry_full(backend, hooks, None)
}

/// #160 A：带工具机器的注册表 —— `pi.tool` 的定义也进调度器，否则工具轮建的子任务
/// 没有定义可解析。
pub fn generation_registry_full(
    backend: Arc<dyn GenerationBackend>,
    hooks: Arc<dyn GenerationHookRegistry>,
    tools: Option<ToolMachinery>,
) -> Arc<dyn TaskRegistry> {
    let mut specs = vec![
        generation_spec_full(backend.clone(), hooks.clone(), tools.clone()),
        crate::tasks::compaction::compaction_spec(backend, Some(hooks.clone())),
    ];
    let release_gate = tools.as_ref().and_then(|tools| tools.release_gate.clone());
    if let Some(tools) = tools {
        specs.push(tool_spec(tools.backend, tools.hooks));
    }
    specs.extend(hooks.task_specs());
    let registry = StaticRegistry::new(specs);
    match release_gate {
        Some(gate) => Arc::new(registry.with_release_gate(gate)),
        None => Arc::new(registry),
    }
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
    // `detail`：阻塞压缩失败那条要带到输入上 —— 「Compaction failed: <error>」（spec §8.7）。
    let detail = outcome
        .outcome
        .get("error")
        .and_then(|error| error.get("detail"))
        .and_then(|detail| detail.get("detail"))
        .cloned()
        .filter(|detail| !detail.is_null());
    fail_submission(session, submission, &reason, detail)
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
