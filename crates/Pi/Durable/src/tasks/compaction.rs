//! `pi.compaction`：把会话的一段旧上下文摘要成一条带 head 的 `pi.compaction` entry（spec §8.7，票 #151 / D2）。
//!
//! ## 三相位
//!
//! ```text
//! select   —— 解析设置 + 模型，选范围；没东西可压 → completed {}；否则进 summarize
//! summarize —— 从 tail 不可变上下文重新序列化摘要源，请 backend 摘要，一次提交记账 / 放置 / 退避 / 失败
//! retry    —— 退避到点后回到 summarize，attempt+1
//! abort    —— 删状态、终态 aborted（不写 entry）
//! ```
//!
//! ## 三个触发器，同一任务，只是归属与放置不同
//!
//! - `blocking`（`record.owner` 有值）：生成在阈值 / 溢出后建它并等它；摘要**直接 append**（那次生成本身
//!   占着 run，没有别的写者）。结果 `{ entryId }`。
//! - 会话自己的（`owner` 无值）：`compact()`（manual，非后台）与阈值背景压缩（background）。摘要落库前先
//!   做 **stale 结算**（切点早于当前上下文起点 → 不落），否则直接 append（空闲时）或排进 inbox 等边界。
//!
//! ## 边界（票面）
//!
//! 不做 `beforeCompact` 扩展侧协议（C4）；不改 token 计数器本身（`harness::compaction` 用
//! `Usage::context_tokens()` + 估算）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::harness::compaction::{self, CompactionSettings};
use crate::harness::generation::{live_fields_change, live_record};
use crate::harness::inbox::{self, InboxItem};
use crate::harness::live::{CompactionReason, CompactionStatus, LiveState};
use crate::session::tasks::NewTask;
use crate::session::Session;
use crate::tasks::defs::{FnAbort, FnPhase, PhaseHandler, TaskSpec};
use crate::tasks::runtime::EntryDraft;
use crate::tasks::state::{checkpoint, sleep_deadline, status, NextState, TaskStatus};
use crate::tasks::{limit, Scheduler};
use crate::types::TaskRecord;
use crate::{DocumentContent, Id, StorageWrite};

use super::generation::GenerationBackend;

/// 任务 kind。
pub const COMPACTION_KIND: &str = "pi.compaction";
/// 读转录上限（与生成同一条）。
pub const TRANSCRIPT_LIMIT: usize = 1000;

const PHASE_SELECT: &str = "select";
const PHASE_SUMMARIZE: &str = "summarize";
const PHASE_RETRY: &str = "retry";

/// 压缩任务的输入（`CompactionInput`）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionInput {
    /// 会话 id（与 `record.conversation_id` 同值，放这里方便相位直接读）。
    pub conversation: Id,
    /// `pi.live` 文档 id（写压缩状态）。
    pub live: Id,
    /// 谁起的。
    pub reason: CompactionReason,
    /// 手动压缩的额外关注点。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// 摘要用的模型 JSON 引用。
    pub model: Value,
    /// 选中的摘要范围（第一条原样保留的 entry）；跨 `select → summarize → retry` 固定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept: Option<Id>,
    /// 选范围时上下文里最新一条 entry（不可变上界）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<Id>,
    /// 摘要请求的 token 上限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

fn input_of(task: &TaskRecord) -> Result<CompactionInput, String> {
    serde_json::from_value(task.input.clone())
        .map_err(|error| format!("pi.compaction input is not a CompactionInput: {error}"))
}

fn entry_id(entry: &Value) -> Id {
    entry.get("id").and_then(Value::as_i64).unwrap_or(0)
}

fn attempt_of(task: &TaskRecord) -> u64 {
    checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("attempt"))
        .and_then(Value::as_u64)
        .unwrap_or(1)
}

fn get_i64(task: &TaskRecord, key: &str) -> Option<i64> {
    checkpoint(task)
        .and_then(|checkpoint| checkpoint.get(key))
        .and_then(Value::as_i64)
}

fn get_u64(task: &TaskRecord, key: &str) -> Option<u64> {
    checkpoint(task)
        .and_then(|checkpoint| checkpoint.get(key))
        .and_then(Value::as_u64)
}

// ── pi.live 压缩状态 ──────────────────────────────────────────────────

/// 读 live 当前值；文档不在就是空状态。
async fn read_live(rt: &crate::tasks::runtime::TaskRuntime, live: Id) -> Result<LiveState, String> {
    match rt.document(live).await.map_err(|error| error.to_string())? {
        Some(document) => serde_json::from_value(document.value)
            .map_err(|error| format!("pi.live is not a LiveState: {error}")),
        None => Ok(LiveState::default()),
    }
}

/// 把 `LiveState` 的 `compactions` / `compactionFailure` 写回，返回一批写。
async fn write_live(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    state: &LiveState,
) -> Result<Vec<StorageWrite>, String> {
    let compactions = state
        .compactions
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|error| error.to_string())?;
    let failure = state
        .compaction_failure
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|error| error.to_string())?;
    match rt.document(live).await.map_err(|error| error.to_string())? {
        Some(document) => Ok(vec![
            live_fields_change(
                live,
                &document,
                &[
                    ("compactions", compactions),
                    ("compactionFailure", failure),
                ],
            )
            .map_err(|error| error.to_string())?,
        ]),
        None => {
            let mut value = serde_json::Map::new();
            if let Some(compactions) = &compactions {
                value.insert("compactions".to_string(), compactions.clone());
            }
            if let Some(failure) = &failure {
                value.insert("compactionFailure".to_string(), failure.clone());
            }
            Ok(vec![StorageWrite::DocumentCreate {
                id: live,
                record: live_record(live, conversation),
                content: DocumentContent::Base {
                    version: 0,
                    value: Value::Object(value),
                },
            }])
        }
    }
}

/// 加一条压缩状态。
pub async fn add_status(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    status: CompactionStatus,
) -> Result<(), String> {
    let mut state = read_live(rt, live).await?;
    crate::harness::live::add_compaction_status(&mut state, status);
    let writes = write_live(rt, conversation, live, &state).await?;
    rt.commit_writes(writes)
        .await
        .map_err(|error| error.to_string())
}

/// 删掉某任务的状态（放置 / 中止时）。
async fn remove_status(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    task_id: Id,
) -> Result<Vec<StorageWrite>, String> {
    let mut state = read_live(rt, live).await?;
    crate::harness::live::remove_compaction_status(&mut state, task_id);
    write_live(rt, conversation, live, &state).await
}

/// 删状态并清掉 `compactionFailure`（产出摘要时）。
async fn clear_status_and_failure(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    task_id: Id,
) -> Result<Vec<StorageWrite>, String> {
    let mut state = read_live(rt, live).await?;
    crate::harness::live::remove_compaction_status(&mut state, task_id);
    state.compaction_failure = None;
    write_live(rt, conversation, live, &state).await
}

/// 删状态并记下失败。
async fn fail_status(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    task_id: Id,
    error: String,
) -> Result<Vec<StorageWrite>, String> {
    let mut state = read_live(rt, live).await?;
    crate::harness::live::fail_compaction_status(&mut state, task_id, error);
    write_live(rt, conversation, live, &state).await
}

/// 更新某任务状态（attempt / retry），不删。
async fn update_status(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    task_id: Id,
    update: impl FnOnce(&mut CompactionStatus),
) -> Result<Vec<StorageWrite>, String> {
    let mut state = read_live(rt, live).await?;
    if let Some(statuses) = state.compactions.as_mut() {
        if let Some(status) = statuses.iter_mut().find(|each| each.task_id == task_id) {
            update(status);
        }
    }
    write_live(rt, conversation, live, &state).await
}

// ── 记账：摘要花费进 pi.usage ─────────────────────────────────────────

/// 把一次摘要响应的 usage 加到 `pi.usage.models[provider/modelId]`（一次提交）。
async fn record_usage(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    response: &Value,
) -> Result<Vec<StorageWrite>, String> {
    let Some(usage) = response.get("usage") else {
        return Ok(Vec::new());
    };
    let provider = response.get("provider").and_then(Value::as_str).unwrap_or("");
    let model = response.get("model").and_then(Value::as_str).unwrap_or("");
    let key = format!("{provider}/{model}");
    let existing = rt
        .conversation_document("pi.usage")
        .await
        .map_err(|error| error.to_string())?;
    let mut value = existing
        .as_ref()
        .map(|document| document.value.clone())
        .unwrap_or_else(|| json!({ "models": {}, "tools": {} }));
    if !value.get("models").is_some_and(Value::is_object) {
        value["models"] = json!({});
    }
    let mut entry = value["models"]
        .get(&key)
        .cloned()
        .unwrap_or_else(|| json!({ "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 } }));
    merge_usage(&mut entry, usage);
    value["models"][&key] = entry;
    Ok(match existing {
        Some(document) => {
            let id = document
                .record
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| "pi.usage record has no id".to_string())?;
            vec![StorageWrite::DocumentChange {
                id,
                content: DocumentContent::Base {
                    version: document.version.max(1),
                    value,
                },
            }]
        }
        None => {
            // 文档 id：用会话现存的 live id 之外的单例。没有就交给调用方建；这里借 task 会话的 live 不行，
            // 因此缺文档时直接跳过（D3 落地后统一建）。至少不 panic。
            let _ = conversation;
            Vec::new()
        }
    })
}

fn merge_usage(entry: &mut Value, usage: &Value) {
    for key in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
        let add = usage.get(key).and_then(Value::as_i64).unwrap_or(0);
        let current = entry.get(key).and_then(Value::as_i64).unwrap_or(0);
        entry[key] = json!(current + add);
    }
    if let Some(cost) = usage.get("cost") {
        if !entry.get("cost").is_some_and(Value::is_object) {
            entry["cost"] = json!({});
        }
        for key in ["input", "output", "cacheRead", "cacheWrite", "total"] {
            let add = cost.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            let current = entry["cost"].get(key).and_then(Value::as_f64).unwrap_or(0.0);
            entry["cost"][key] = json!(current + add);
        }
    }
}

// ── 设置 ──────────────────────────────────────────────────────────────

/// 会话自己的压缩设置（`pi.agent.compaction`）。
async fn conversation_settings(
    rt: &crate::tasks::runtime::TaskRuntime,
) -> Result<Option<CompactionSettings>, String> {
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
    Ok(CompactionSettings::from_value(value.clone()).ok())
}

fn max_tokens_for(backend: &Arc<dyn GenerationBackend>, model: &Value, reserve_tokens: i64) -> u64 {
    let reserve = reserve_tokens.max(0) as u64;
    let budget = (reserve as f64 * 0.8).floor() as u64;
    match backend.model_window(model) {
        Some((_, max)) if max > 0 => budget.min(max),
        _ => budget,
    }
}

// ── 相位 ──────────────────────────────────────────────────────────────

async fn phase_select(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &crate::tasks::runtime::TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    // 到重启上限：内置任务自己结束。
    let limit = rt.restart_limit();
    if task.restarts.is_some() && limit.reached(task) {
        let message = format!(
            "Compaction was interrupted {} in its select phase",
            limit::cut_off_count(task.restarts)
        );
        let extra = fail_status(rt, input.conversation, input.live, task.id, message.clone()).await?;
        let outcome = limit::faulted_outcome(message);
        rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    if backend.resolve_model(&input.model).is_none() {
        return fail_no_model(rt, &input, task.id).await;
    }
    let harness = backend.compaction_settings();
    let conversation = conversation_settings(rt).await?;
    let policy = compaction::compaction_policy(&harness, &input.model, conversation.as_ref());
    let entries = rt
        .entries(input.conversation, TRANSCRIPT_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    let view = compaction::context_view(&entries);
    let Some(cut) = compaction::select_cut(&view, policy.keep_recent_tokens) else {
        return complete_nothing(rt, &input, task.id).await;
    };
    let first_kept = entry_id(&view.entries[cut]);
    // `beforeCompact` 的接缝（spec §7.2）：范围选定后、摘要前，第一个决策获胜。
    let range = compaction::CompactionRange {
        reason: reason_str(input.reason).to_string(),
        first_kept,
        entries: view.entries.iter().take(cut).cloned().collect(),
        messages: compaction::summarized_messages(&view, cut),
        instructions: input.instructions.clone(),
    };
    match backend.before_compact(&range).await {
        Some(compaction::CompactionDecision::Decline) => {
            return complete_nothing(rt, &input, task.id).await;
        }
        Some(compaction::CompactionDecision::Summary { summary }) => {
            let extra =
                clear_status_and_failure(rt, input.conversation, input.live, task.id).await?;
            return place(rt, task, &input, first_kept, &summary, extra).await;
        }
        None => {}
    }
    let tail = view
        .entries
        .iter()
        .map(entry_id)
        .max()
        .unwrap_or(first_kept);
    let max_tokens = max_tokens_for(&backend, &input.model, policy.reserve_tokens);
    let checkpoint = json!({
        "phase": PHASE_SUMMARIZE,
        "attempt": 1,
        "model": input.model,
        "firstKept": first_kept,
        "tail": tail,
        "maxTokens": max_tokens,
    });
    rt.advance(checkpoint).await.map_err(|error| error.to_string())?;
    Ok(())
}

/// 没东西可压 / 被 `beforeCompact` decline：删状态，`completed {}`。
async fn complete_nothing(
    rt: &crate::tasks::runtime::TaskRuntime,
    input: &CompactionInput,
    task_id: Id,
) -> Result<(), String> {
    let extra = remove_status(rt, input.conversation, input.live, task_id).await?;
    rt.commit_with(
        Some(NextState::Terminal {
            outcome: json!({ "status": "completed", "result": {} }),
        }),
        Vec::new(),
        extra,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

async fn fail_no_model(
    rt: &crate::tasks::runtime::TaskRuntime,
    input: &CompactionInput,
    task_id: Id,
) -> Result<(), String> {
    let message = "No model is configured / the model is not available".to_string();
    let extra = fail_status(rt, input.conversation, input.live, task_id, message.clone()).await?;
    let outcome = json!({
        "status": "failed",
        "error": { "message": message, "detail": { "reason": "no_model" } },
    });
    rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn phase_summarize(
    backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &crate::tasks::runtime::TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let limit = rt.restart_limit();
    if task.restarts.is_some() && limit.reached(task) {
        let message = format!(
            "Compaction was interrupted {} in its summarize phase",
            limit::cut_off_count(task.restarts)
        );
        let extra = fail_status(rt, input.conversation, input.live, task.id, message.clone()).await?;
        rt.commit_with(
            Some(NextState::Terminal {
                outcome: limit::faulted_outcome(message),
            }),
            Vec::new(),
            extra,
        )
        .await
        .map_err(|error| error.to_string())?;
        return Ok(());
    }
    let model = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("model"))
        .cloned()
        .unwrap_or(Value::Null);
    if backend.resolve_model(&model).is_none() {
        return fail_no_model(rt, &input, task.id).await;
    }
    let attempt = attempt_of(task);
    let first_kept = get_i64(task, "firstKept").unwrap_or(0);
    let tail = get_i64(task, "tail").unwrap_or(first_kept);
    let max_tokens = get_u64(task, "maxTokens").unwrap_or(0);

    // 从 tail 的不可变上下文重新序列化摘要源。
    let entries = rt
        .entries(input.conversation, TRANSCRIPT_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    let entries_at_tail: Vec<Value> = entries
        .into_iter()
        .filter(|entry| entry_id(entry) <= tail)
        .collect();
    let view = compaction::context_view(&entries_at_tail);
    let Some(cut) = view
        .entries
        .iter()
        .position(|entry| entry_id(entry) == first_kept)
    else {
        let message = "The compaction range is no longer present".to_string();
        let extra = fail_status(rt, input.conversation, input.live, task.id, message.clone()).await?;
        rt.commit_with(
            Some(NextState::Terminal {
                outcome: json!({ "status": "failed", "error": { "message": message, "detail": { "reason": "model_error" } } }),
            }),
            Vec::new(),
            extra,
        )
        .await
        .map_err(|error| error.to_string())?;
        return Ok(());
    };
    let messages = compaction::summarized_messages(&view, cut);
    let now = rt.now_ms();
    let request_messages =
        compaction::summary_request_messages(&messages, input.instructions.as_deref(), now);
    let response = match backend.summarize(&model, request_messages, max_tokens).await {
        Ok(response) => response,
        Err(error) => json!({
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": error,
            "retryable": true,
        }),
    };

    let mut extra = record_usage(rt, input.conversation, &response).await?;
    if let Some(summary) = compaction::summary_text(&response) {
        extra.extend(clear_status_and_failure(rt, input.conversation, input.live, task.id).await?);
        return place(rt, task, &input, first_kept, &summary, extra).await;
    }

    let policy = backend.retry_policy();
    let retryable = response.get("stopReason").and_then(Value::as_str) == Some("error")
        && response.get("retryable").and_then(Value::as_bool).unwrap_or(false)
        && policy.enabled
        && attempt <= policy.max_retries;
    if retryable {
        let until = now.max(0) as u64 + policy.delay_for(attempt);
        let error = response
            .get("errorMessage")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        extra.extend(
            update_status(rt, input.conversation, input.live, task.id, |status| {
                status.retry = Some(crate::harness::live::Retry {
                    at: until,
                    error: error.clone(),
                });
            })
            .await?,
        );
        let next = NextState::Sleeping {
            checkpoint: json!({
                "phase": PHASE_RETRY,
                "attempt": attempt,
                "model": model,
                "firstKept": first_kept,
                "tail": tail,
                "maxTokens": max_tokens,
                "until": until,
            }),
            until: Some(until),
            signals: Vec::new(),
        };
        rt.commit_with(Some(next), Vec::new(), extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    let text = compaction::summary_failure(&response);
    extra.extend(fail_status(rt, input.conversation, input.live, task.id, text.clone()).await?);
    let outcome = json!({
        "status": "failed",
        "error": { "message": text, "detail": { "reason": "model_error" } },
    });
    rt.commit_with(Some(NextState::Terminal { outcome }), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn phase_retry(
    _backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &crate::tasks::runtime::TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let until = get_u64(task, "until").unwrap_or(0);
    let now = rt.now_ms().max(0) as u64;
    if until > now {
        rt.sleep_until(until, checkpoint(task).cloned().unwrap_or(Value::Null))
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    let attempt = attempt_of(task) + 1;
    let model = checkpoint(task)
        .and_then(|checkpoint| checkpoint.get("model"))
        .cloned()
        .unwrap_or(Value::Null);
    let first_kept = get_i64(task, "firstKept").unwrap_or(0);
    let tail = get_i64(task, "tail").unwrap_or(first_kept);
    let max_tokens = get_u64(task, "maxTokens").unwrap_or(0);
    let extra = update_status(rt, input.conversation, input.live, task.id, |status| {
        status.attempt = attempt;
        status.retry = None;
    })
    .await?;
    let next = NextState::Running {
        checkpoint: json!({
            "phase": PHASE_SUMMARIZE,
            "attempt": attempt,
            "model": model,
            "firstKept": first_kept,
            "tail": tail,
            "maxTokens": max_tokens,
        }),
    };
    rt.commit_with(Some(next), Vec::new(), extra)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// ── 放置 ──────────────────────────────────────────────────────────────

/// 当前上下文的起点：最新 head 标记的 `head`（没有就是 `i64::MIN`）。
async fn active_start(rt: &crate::tasks::runtime::TaskRuntime, conversation: Id) -> Result<i64, String> {
    let entries = rt
        .entries(conversation, TRANSCRIPT_LIMIT)
        .await
        .map_err(|error| error.to_string())?;
    let start = entries
        .iter()
        .rev()
        .find(|entry| entry.get("head").is_some())
        .map(|entry| match entry.get("head") {
            Some(Value::String(text)) if text == "self" => entry_id(entry),
            Some(value) => value.as_i64().unwrap_or(i64::MIN),
            None => i64::MIN,
        });
    Ok(start.unwrap_or(i64::MIN))
}

async fn is_busy(rt: &crate::tasks::runtime::TaskRuntime, live: Id) -> Result<bool, String> {
    Ok(read_live(rt, live)
        .await?
        .run
        .is_some())
}

async fn inbox_items(
    rt: &crate::tasks::runtime::TaskRuntime,
) -> Result<(Option<crate::StoredDocument>, Vec<InboxItem>), String> {
    let document = rt
        .conversation_document(inbox::INBOX_KIND)
        .await
        .map_err(|error| error.to_string())?;
    let items = document
        .as_ref()
        .map(|document| inbox::items_of(&document.value))
        .unwrap_or_default();
    Ok((document, items))
}

/// 摘要入口：算 entry，按归属放置。`extra` 是已备好的写（记账 + 清状态）。
async fn place(
    rt: &crate::tasks::runtime::TaskRuntime,
    task: &TaskRecord,
    input: &CompactionInput,
    first_kept: Id,
    summary: &str,
    extra: Vec<StorageWrite>,
) -> Result<(), String> {
    let now = rt.now_ms();
    let entry = EntryDraft::new(
        "pi.compaction",
        json!({
            "head": first_kept,
            "model": [{
                "role": "user",
                "content": [{ "type": "text", "text": compaction::wrapped_summary(summary) }],
                "timestamp": now,
            }],
            "data": { "reason": reason_str(input.reason) },
        }),
    );

    // 归生成所有：那次生成占着 run，直接 append。
    if task.owner.is_some() {
        rt.finish_with_entry(entry, extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // 会话自己的：先做 stale 结算（切点早于当前上下文起点 → 不落）。
    let start = active_start(rt, input.conversation).await?;
    if first_kept < start {
        rt.commit_with(
            Some(NextState::Terminal {
                outcome: json!({ "status": "completed", "result": {} }),
            }),
            Vec::new(),
            extra,
        )
        .await
        .map_err(|error| error.to_string())?;
        return Ok(());
    }

    let busy = is_busy(rt, input.live).await?;
    let (_inbox_doc, items) = inbox_items(rt).await?;
    if !busy && items.is_empty() {
        // 空闲且无排队项：立即 append。
        rt.finish_with_entry(entry, extra)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // 忙 / 有排队项：排进 inbox，等下个边界放置。submission id 用 task id（全局唯一）。
    let mut queued = items;
    let entry_value = json!({
        "kind": "pi.compaction",
        "head": first_kept,
        "model": [{
            "role": "user",
            "content": [{ "type": "text", "text": compaction::wrapped_summary(summary) }],
            "timestamp": now,
        }],
        "data": { "reason": reason_str(input.reason) },
    });
    queued.push(InboxItem::Write {
        id: task.id,
        entry: entry_value,
    });
    let items_value = serde_json::to_value(&queued).map_err(|error| error.to_string())?;
    let mut writes = extra;
    match rt
        .conversation_document(inbox::INBOX_KIND)
        .await
        .map_err(|error| error.to_string())?
    {
        Some(document) => {
            let id = document
                .record
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| "pi.inbox record has no id".to_string())?;
            writes.push(
                live_fields_change(id, &document, &[("items", Some(items_value))])
                    .map_err(|error| error.to_string())?,
            );
        }
        None => {
            writes.push(StorageWrite::DocumentCreate {
                id: task.id,
                record: inbox::inbox_record(task.id, input.conversation),
                content: DocumentContent::Base {
                    version: 0,
                    value: json!({ "items": items_value }),
                },
            });
        }
    }
    writes.push(StorageWrite::Submission(json!({
        "id": task.id,
        "conversationId": input.conversation,
        "type": "write",
        "status": "queued",
        "requestId": format!("compaction:{}", task.id),
    })));
    rt.commit_with(
        Some(NextState::Terminal {
            outcome: json!({ "status": "completed", "result": { "submissionId": task.id } }),
        }),
        Vec::new(),
        writes,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn reason_str(reason: CompactionReason) -> &'static str {
    match reason {
        CompactionReason::Manual => "manual",
        CompactionReason::Threshold => "threshold",
        CompactionReason::Overflow => "overflow",
    }
}

async fn abort_handler(
    _backend: Arc<dyn GenerationBackend>,
    task: &TaskRecord,
    rt: &crate::tasks::runtime::TaskRuntime,
) -> Result<(), String> {
    let input = input_of(task)?;
    let extra = remove_status(rt, input.conversation, input.live, task.id).await?;
    rt.commit_with(
        Some(NextState::Terminal {
            outcome: json!({ "status": "aborted" }),
        }),
        Vec::new(),
        extra,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

// ── 装配 ──────────────────────────────────────────────────────────────

/// `pi.compaction` 的 [`TaskSpec`]（版本 1）。
pub fn compaction_spec(backend: Arc<dyn GenerationBackend>) -> Arc<TaskSpec> {
    fn of<F>(backend: Arc<dyn GenerationBackend>, f: F) -> Arc<dyn PhaseHandler>
    where
        F: Fn(Arc<dyn GenerationBackend>, TaskRecord, crate::tasks::runtime::TaskRuntime) -> crate::tasks::defs::HandlerFut
            + Send
            + Sync
            + 'static,
    {
        Arc::new(FnPhase(move |task: TaskRecord, rt: crate::tasks::runtime::TaskRuntime| {
            let backend = backend.clone();
            f(backend, task, rt)
        }))
    }
    let phases = vec![
        (
            PHASE_SELECT.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_select(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_SUMMARIZE.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_summarize(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_RETRY.to_string(),
            of(backend.clone(), |b, task, rt| {
                Box::pin(async move { phase_retry(b, &task, &rt).await })
            }),
        ),
    ];
    let abort = Arc::new(FnAbort(move |task: TaskRecord, rt: crate::tasks::runtime::TaskRuntime| {
        let backend = backend.clone();
        Box::pin(async move { abort_handler(backend, &task, &rt).await })
            as crate::tasks::defs::HandlerFut
    }));
    Arc::new(TaskSpec::new(COMPACTION_KIND, 1, phases, abort))
}

/// 把一条压缩状态写进 `pi.live` 的必要写（文档不在就建）。
async fn status_writes(
    existing: Option<&crate::StoredDocument>,
    live: Id,
    conversation: Id,
    status: CompactionStatus,
) -> Result<Vec<StorageWrite>, String> {
    let mut state = existing
        .and_then(|document| serde_json::from_value::<LiveState>(document.value.clone()).ok())
        .unwrap_or_default();
    crate::harness::live::add_compaction_status(&mut state, status);
    let compactions = state
        .compactions
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|error| error.to_string())?;
    match existing {
        Some(document) => Ok(vec![
            live_fields_change(live, document, &[("compactions", compactions)])
                .map_err(|error| error.to_string())?,
        ]),
        None => Ok(vec![StorageWrite::DocumentCreate {
            id: live,
            record: live_record(live, conversation),
            content: DocumentContent::Base {
                version: 0,
                value: json!({ "compactions": compactions }),
            },
        }]),
    }
}

fn new_task(
    conversation: Id,
    input: &CompactionInput,
    owner: Option<Id>,
    reason: CompactionReason,
) -> NewTask {
    NewTask {
        conversation_id: conversation,
        kind: COMPACTION_KIND.to_string(),
        version: 1,
        input: serde_json::to_value(input).unwrap_or(Value::Null),
        owner,
        background: owner.is_none() && reason != CompactionReason::Manual,
        abandon_on_restart: false,
        checkpoint: json!({ "phase": PHASE_SELECT }),
    }
}

/// 从**任务相位内**建一条压缩任务（阻塞压缩由生成建）。用 [`TaskRuntime`] 的建任务 / 读文档 / 提交写面。
#[allow(clippy::too_many_arguments)]
pub async fn create_for_task(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    model: Value,
    reason: CompactionReason,
    instructions: Option<String>,
    owner: Option<Id>,
) -> Result<Id, String> {
    let input = CompactionInput {
        conversation,
        live,
        reason,
        instructions,
        model,
        first_kept: None,
        tail: None,
        max_tokens: None,
    };
    let task = rt
        .create_task(new_task(conversation, &input, owner, reason))
        .await
        .map_err(|error| error.to_string())?;
    let existing = rt.document(live).await.map_err(|error| error.to_string())?;
    let status = CompactionStatus {
        task_id: task.id,
        trigger: reason,
        blocking: owner.is_some(),
        attempt: 1,
        retry: None,
    };
    let writes = status_writes(existing.as_ref(), live, conversation, status).await?;
    if !writes.is_empty() {
        rt.commit_writes(writes)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(task.id)
}

/// 从**调度器外**（手动 `compact()`）建一条会话自有的压缩任务。
pub async fn create(
    scheduler: &Arc<Scheduler>,
    conversation: Id,
    live: Id,
    model: Value,
    reason: CompactionReason,
    instructions: Option<String>,
    owner: Option<Id>,
) -> Result<Id, String> {
    let input = CompactionInput {
        conversation,
        live,
        reason,
        instructions,
        model,
        first_kept: None,
        tail: None,
        max_tokens: None,
    };
    let task = scheduler
        .host()
        .create(new_task(conversation, &input, owner, reason))
        .await
        .map_err(|error| error.to_string())?;
    let existing = scheduler.read_document(live).await?;
    let status = CompactionStatus {
        task_id: task.id,
        trigger: reason,
        blocking: owner.is_some(),
        attempt: 1,
        retry: None,
    };
    let writes = status_writes(existing.as_ref(), live, conversation, status).await?;
    if !writes.is_empty() {
        scheduler.commit_writes(writes).await?;
    }
    Ok(task.id)
}

/// 手动压缩：`compact(instructions?)`。建一条会话自有的压缩任务，返回任务 id。
pub async fn compact(
    scheduler: &Arc<Scheduler>,
    conversation: Id,
    live: Id,
    model: Value,
    instructions: Option<String>,
) -> Result<Id, String> {
    create(
        scheduler,
        conversation,
        live,
        model,
        CompactionReason::Manual,
        instructions,
        None,
    )
    .await
}

/// 一个会话当前活着的压缩任务（`pi.live.compactions` 里的 id）。
pub async fn running(session: &Session, live: Id) -> Result<Vec<Id>, String> {
    let document = session
        .snapshot(live)
        .await
        .map_err(|error| error.to_string())?;
    let Some(document) = document else {
        return Ok(Vec::new());
    };
    let state: LiveState = serde_json::from_value(document.value)
        .map_err(|error| format!("pi.live is not a LiveState: {error}"))?;
    Ok(state
        .compactions
        .map(|statuses| statuses.into_iter().map(|status| status.task_id).collect())
        .unwrap_or_default())
}

/// 读一条任务是否终态（驱动器 / 判据用）。
pub fn is_terminal(record: &TaskRecord) -> bool {
    matches!(status(record), Ok(TaskStatus::Terminal))
}

/// 该任务的 checkpoint 是否以 `phase` 收尾（判据用）。
pub fn in_phase(record: &TaskRecord, phase: &str) -> bool {
    checkpoint(record)
        .and_then(|checkpoint| checkpoint.get("phase"))
        .and_then(Value::as_str)
        == Some(phase)
}

/// 供驱动器判断：任务是否睡到某个时刻（测试推进钟用）。
pub fn sleeping_until(record: &TaskRecord) -> Option<u64> {
    sleep_deadline(record)
}
