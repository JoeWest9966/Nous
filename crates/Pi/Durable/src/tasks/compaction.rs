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
use crate::harness::live::{CompactionReason, CompactionStatus, LiveState};
use crate::session::tasks::NewTask;
use crate::tasks::defs::{FnAbort, FnPhase, PhaseHandler, TaskSpec};
use crate::tasks::runtime::EntryDraft;
use crate::tasks::state::{checkpoint, NextState};
use crate::tasks::{limit, Scheduler};
use crate::types::{SubmissionDraft, TaskRecord};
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
    write_live_with(rt, conversation, live, state, None).await
}

/// 同 [`write_live`]，但可以顺手把 `contextUsage` 写进**同一次** `pi.live` 变更。
///
/// 为什么要「顺手」：一批提交里对同一个文档只能有一条 content command
/// （否则 `Document 100 has more than one content command`）。压缩落地那次提交
/// 本来就要删 `compactions` / 清失败，占用必须跟它并进同一条 delta。
async fn write_live_with(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    state: &LiveState,
    context: Option<Value>,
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
                    ("contextUsage", context),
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
            if let Some(context) = context {
                value.insert("contextUsage".to_string(), context);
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
    context: Option<Value>,
) -> Result<Vec<StorageWrite>, String> {
    let mut state = read_live(rt, live).await?;
    crate::harness::live::remove_compaction_status(&mut state, task_id);
    state.compaction_failure = None;
    write_live_with(rt, conversation, live, &state, context).await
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

/// 把一次摘要响应的 `usage` 记进会话的 `pi.usage.models[provider/modelId]`（spec §8.6 / §8.7）。
///
/// 返回**与分类这次尝试同一个提交**的写：摘要没有 entry（放不放进上下文都一样），这笔花费只能
/// 记在这里；放不进去 / 失败 / 中止 / 过期的尝试同样计。累加与文档铸造走 `usage_ledger`（D3
/// 收口的那一套），本文件不再自己写一份算术 —— 缺文档时那套会顺手铸一份（`fork: initial`）。
async fn record_usage(
    rt: &crate::tasks::runtime::TaskRuntime,
    response: &Value,
) -> Result<Vec<StorageWrite>, String> {
    let Some(usage) = response.get("usage").filter(|usage| !usage.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(key) = crate::usage_ledger::model_key(response) else {
        return Ok(Vec::new());
    };
    rt.record_usage(&[crate::UsageContribution::model(key, usage.clone())])
        .await
        .map_err(|error| error.to_string())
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
    hooks: Option<Arc<dyn crate::tasks::generation_hooks::GenerationHookRegistry>>,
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
    let decision = ask_before_compact(&backend, hooks, rt, &input, &range).await?;
    match decision {
        Some(compaction::CompactionDecision::Decline) => {
            return complete_nothing(rt, &input, task.id).await;
        }
        Some(compaction::CompactionDecision::Summary { summary }) => {
            let extra =
                clear_status_and_failure(rt, input.conversation, input.live, task.id, None).await?;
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

/// `beforeCompact`（spec §7.2）：先问 C4 的 generation hook 表（第一个决策获胜），没接 hook 表
/// 或 hook 都不表态时再看 [`GenerationBackend::before_compact`] 这条接缝。
async fn ask_before_compact(
    backend: &Arc<dyn GenerationBackend>,
    hooks: Option<Arc<dyn crate::tasks::generation_hooks::GenerationHookRegistry>>,
    rt: &crate::tasks::runtime::TaskRuntime,
    input: &CompactionInput,
    range: &compaction::CompactionRange,
) -> Result<Option<compaction::CompactionDecision>, String> {
    if let Some(registry) = hooks {
        let hooks = registry.hooks_for(input.conversation);
        if !hooks.is_empty() {
            let snapshot = crate::tasks::generation::snapshot_of(rt);
            let api = crate::tasks::generation::GenerationHookApi { rt };
            let ask = crate::tasks::HookAsk::new(input.conversation, &snapshot, &api);
            let value = serde_json::to_value(range).map_err(|error| error.to_string())?;
            match ask.before_compact(&hooks, &value).await {
                Ok(Some(crate::tasks::generation_hooks::CompactDecision::Decline)) => {
                    return Ok(Some(compaction::CompactionDecision::Decline));
                }
                Ok(Some(crate::tasks::generation_hooks::CompactDecision::Summary(summary))) => {
                    return Ok(Some(compaction::CompactionDecision::Summary { summary }));
                }
                Ok(None) => {}
                Err(crate::tasks::hooks::HookError::Aborted(message)) => return Err(message),
                // 普通 throw 已在 `HookAsk` 里记为诊断（`onReport`），这里按「不表态」继续。
                Err(crate::tasks::hooks::HookError::Ordinary(_)) => {}
            }
            crate::tasks::generation::report_all(registry.as_ref(), &ask);
        }
    }
    Ok(backend.before_compact(range).await)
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

    let mut extra = record_usage(rt, &response).await?;
    if let Some(summary) = compaction::summary_text(&response) {
        // 摘要落地那一刻把 `pi.live.contextUsage` 刷成**压缩之后**的规模（Desk-A7 / #86）：
        // 等下一轮生成再刷的话，卡上的「已到点」会在摘要刚落地时变成一句谎话。
        // 它必须跟「删状态 / 清失败」并进**同一条** `pi.live` delta（一批提交里同一个文档
        // 只能有一条 content command）。
        let context =
            context_after_compaction(rt, &backend, &input, &entries_at_tail, cut, &summary).await?;
        extra.extend(
            clear_status_and_failure(rt, input.conversation, input.live, task.id, context).await?,
        );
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

/// 压缩落地那一刻的 `pi.live.contextUsage`（加法键，Desk-A7 / #86）。
///
/// 按落地后的形状重建一次视图：一条 head 标记（`head = firstKept`，正文就是刚拿到的摘要）
/// + 保留下来的 entry，再跑同一个 [`compaction::estimate_context`]。这样卡上的「还差 Xk」
/// 在摘要落地的同一次提交里就回到压缩后的值，不会停在上一次的「已到点」。
async fn context_after_compaction(
    rt: &crate::tasks::runtime::TaskRuntime,
    backend: &Arc<dyn GenerationBackend>,
    input: &CompactionInput,
    entries: &[Value],
    cut: usize,
    summary: &str,
) -> Result<Option<Value>, String> {
    let Some((context_window, _)) = backend.model_window(&input.model) else {
        return Ok(None);
    };
    if context_window == 0 {
        return Ok(None);
    }
    let Some(first_kept) = entries.get(cut).map(entry_id) else {
        return Ok(None);
    };
    // 标记的 id 只要排在所有活动 entry 之后就行（真实落地时由 commit 铸 id）。
    let marker_id = entries.iter().map(entry_id).max().unwrap_or(0) + 1;
    let mut after: Vec<Value> = vec![json!({
        "id": marker_id,
        "kind": "pi.compaction",
        "head": first_kept,
        "model": [{
            "role": "user",
            "content": [{ "type": "text", "text": compaction::wrapped_summary(summary) }],
        }],
    })];
    after.extend(entries[cut..].iter().cloned());
    let view = compaction::context_view(&after);
    let harness = backend.compaction_settings();
    let conversation = conversation_settings(rt).await?;
    let policy = compaction::compaction_policy(&harness, &input.model, conversation.as_ref());
    let usage = compaction::context_usage(
        &view,
        context_window as i64,
        &policy,
        &compaction::model_identity(&input.model),
        rt.now_ms(),
    );
    serde_json::to_value(&usage)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// 当前上下文的起点：最新 head 标记的 `head`（没有就是 `i64::MIN`）。
/// 摘要入口：算 entry，按归属放置。`extra` 是已备好的写（记账 + 清状态）。
///
/// - **归生成所有**（`task.owner` 有值）：那次生成占着 run，摘要**直接 append** —— 同一次提交里
///   写 entry、把任务结算成 `completed { entryId }`、带上 `extra`。entry id 在这批写里铸。
/// - **会话自己的**：走 D1 的准入（`submissions::admit`）—— 空闲且 inbox 空 → 立刻 append；
///   忙 / 有排队项 → 排进 inbox 等下个边界；切点早于当前上下文起点 → 结算 `unanswered/stale`
///   （spec §8.7：多个在飞时切得最远的那个生效）。`requestId = compaction:<taskId>` 让崩溃重进
///   的第二次准入幂等。
async fn place(
    rt: &crate::tasks::runtime::TaskRuntime,
    task: &TaskRecord,
    input: &CompactionInput,
    first_kept: Id,
    summary: &str,
    extra: Vec<StorageWrite>,
) -> Result<(), String> {
    let now = rt.now_ms();
    // entry 的字段（`kind` 由 `EntryDraft` / `admit` 自己带，这里只给其余部分）。
    let fields = json!({
        "head": first_kept,
        "model": [{
            "role": "user",
            "content": [{ "type": "text", "text": compaction::wrapped_summary(summary) }],
            "timestamp": now,
        }],
        "data": { "reason": reason_str(input.reason) },
    });

    if task.owner.is_some() {
        rt.commit_then(
            vec![EntryDraft::new("pi.compaction", fields)],
            extra,
            |ids| {
                let entry_id = ids.entries.first().copied().unwrap_or(0);
                Some(NextState::Terminal {
                    outcome: json!({ "status": "completed", "result": { "entryId": entry_id } }),
                })
            },
            |_| Ok(Vec::new()),
        )
        .await
        .map_err(|error| error.to_string())?;
        return Ok(());
    }

    let mut entry_value = fields;
    entry_value["kind"] = json!("pi.compaction");
    // 准入与「删状态 / 清失败 / 记账」同一批提交（#158 的任务侧投影）：空闲即落、忙则排队、
    // 切点早于活动范围起点结算 `unanswered/stale`，都在这一批里决定。
    let admitted = rt
        .admit(
            &SubmissionDraft::Write {
                entry: entry_value,
                request_id: Some(format!("compaction:{}", task.id)),
                notify: None,
            },
            extra,
        )
        .await
        .map_err(|error| error.to_string())?;
    let result = match admitted.entry {
        Some(entry_id) => json!({ "entryId": entry_id }),
        None => json!({ "submissionId": admitted.id }),
    };
    rt.finish(json!({ "status": "completed", "result": result }))
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// 建一条**归生成所有**（阻塞）的压缩任务，并与「生成进入 `waiting`」落在同一次提交里。
///
/// 为什么必须同一次：否则崩溃会落在「建了任务、生成还没等它」之间 —— 生成重进 `prepare` 会再建一条，
/// 两条都直接 append 摘要。`waiting.on` 与 `pi.live.compactions` 都按这次铸出的子任务 id 写。
#[allow(clippy::too_many_arguments)]
pub async fn spawn_blocking<F>(
    rt: &crate::tasks::runtime::TaskRuntime,
    conversation: Id,
    live: Id,
    model: Value,
    reason: CompactionReason,
    instructions: Option<String>,
    owner: Id,
    checkpoint_of: F,
) -> Result<Id, String>
where
    F: FnOnce(Id) -> Value,
{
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
    let new = new_task(conversation, &input, Some(owner), reason);
    let existing = rt.document(live).await.map_err(|error| error.to_string())?;
    let template = CompactionStatus {
        task_id: 0,
        trigger: reason,
        blocking: true,
        attempt: 1,
        retry: None,
    };
    let (_, ids) = rt
        .spawn_children(
            vec![new],
            Vec::new(),
            Vec::new(),
            move |ids| {
                let child = ids.children.first().copied()?;
                Some(NextState::Waiting {
                    checkpoint: checkpoint_of(child),
                    on: ids.children.clone(),
                    policy: crate::tasks::state::JoinPolicy::AllSettled,
                })
            },
            move |ids| {
                let Some(child) = ids.children.first().copied() else {
                    return Ok(Vec::new());
                };
                let status = CompactionStatus {
                    task_id: child,
                    ..template
                };
                // `status_writes` 只在 JSON 序列化失败时报错（不可能：类型全是我们自己的），
                // 这里没有可传播的去处 —— 退化成「live 里没这条状态」，任务与 waiting 照落。
                Ok(status_writes(existing.as_ref(), live, conversation, status).unwrap_or_default())
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    ids.children
        .first()
        .copied()
        .ok_or_else(|| "spawn_blocking minted no child".to_string())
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
///
/// `hooks` 是 C4 #147 的 generation hook 表：`beforeCompact` 在「范围选定、摘要之前」问一次，
/// 第一个决策获胜。没有 hook 表时只看 [`GenerationBackend::before_compact`] 这条接缝。
pub fn compaction_spec(
    backend: Arc<dyn GenerationBackend>,
    hooks: Option<Arc<dyn crate::tasks::generation_hooks::GenerationHookRegistry>>,
) -> Arc<TaskSpec> {
    fn of<F>(
        backend: Arc<dyn GenerationBackend>,
        hooks: Option<Arc<dyn crate::tasks::generation_hooks::GenerationHookRegistry>>,
        f: F,
    ) -> Arc<dyn PhaseHandler>
    where
        F: Fn(
                Arc<dyn GenerationBackend>,
                Option<Arc<dyn crate::tasks::generation_hooks::GenerationHookRegistry>>,
                TaskRecord,
                crate::tasks::runtime::TaskRuntime,
            ) -> crate::tasks::defs::HandlerFut
            + Send
            + Sync
            + 'static,
    {
        Arc::new(FnPhase(move |task: TaskRecord, rt: crate::tasks::runtime::TaskRuntime| {
            let backend = backend.clone();
            let hooks = hooks.clone();
            f(backend, hooks, task, rt)
        }))
    }
    let phases = vec![
        (
            PHASE_SELECT.to_string(),
            of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_select(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_SUMMARIZE.to_string(),
            of(backend.clone(), hooks.clone(), |b, _h, task, rt| {
                Box::pin(async move { phase_summarize(b, &task, &rt).await })
            }),
        ),
        (
            PHASE_RETRY.to_string(),
            of(backend.clone(), hooks.clone(), |b, _h, task, rt| {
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
fn status_writes(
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
    let writes = status_writes(existing.as_ref(), live, conversation, status)?;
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
    let writes = status_writes(existing.as_ref(), live, conversation, status)?;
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
