//! 压缩（spec §8.7）的**纯函数半**：设置取值（四层）、范围选择、token 估算、摘要序列化与提示。
//!
//! 压缩任务（[`crate::tasks::compaction`]）拿到已提交的 entry 后，在这里算「压哪一段」「摘要请求
//! 长什么样」「放下的 entry 长什么样」。这一层不碰 `Session`、不碰调度器，全部可用纯 JSON 判据
//! 单测 —— 四层取值与 `modelOverrides` 换模型阈值随之变这两条，就靠这里的单测逐层验。
//!
//! ## 与上游的对应
//!
//! 上游 `packages/durable/src/harness/compaction.ts` 的 `compactionPolicy` / `selectCut` /
//! `estimateContext` / `serializeConversation` / `summaryPrompt`。token 估算照
//! `packages/ai/src/utils/estimate.ts` 的算法（`CHARS_PER_TOKEN = 3.5`）；已测量到的 assistant
//! usage 直接用 `nous_ai_types` 里 `Usage::context_tokens()`（与 `calculateContextTokens` 同一条）。
//!
//! ## 字段名
//!
//! 一律照上游 `camelCase`。`modelOverrides` 的键是 `"provider/modelId"`，精确匹配，不做前缀。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use nous_ai_types::types::Usage;

use super::edits::{effective_edits, head_start, EffectiveEdits};

/// 自动压缩阈值（spec §8.7 `CompactionPolicy`）。手动压缩不看 `enabled`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionPolicy {
    /// 阈值与溢出压缩是否开启。
    pub enabled: bool,
    /// 给回答留的空间：超过 `contextWindow - reserveTokens` 就阻塞等一次压缩。
    pub reserve_tokens: i64,
    /// 最近多少 token 原样保留。
    pub keep_recent_tokens: i64,
    /// 比阻塞阈值低这么多时起后台压缩；`0` 关闭。
    pub background_tokens: i64,
}

impl CompactionPolicy {
    /// 上游默认值：`{ enabled: true, reserveTokens: 16384, keepRecentTokens: 20000, backgroundTokens: 32768 }`。
    pub fn defaults() -> Self {
        Self {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            background_tokens: 32_768,
        }
    }
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self::defaults()
    }
}

/// 一层里可能设置的若干字段。用于 `modelOverrides` 的条目（`Partial<CompactionPolicy>`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialCompactionPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_recent_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tokens: Option<i64>,
}

impl PartialCompactionPolicy {
    fn number(&self, field: Field) -> Option<i64> {
        match field {
            Field::Reserve => self.reserve_tokens,
            Field::KeepRecent => self.keep_recent_tokens,
            Field::Background => self.background_tokens,
        }
    }
}

/// 一份压缩设置：可能是全局（harness）的，也可能是某个会话自己的（`AgentState.compaction`）。
///
/// `Partial<CompactionPolicy> & { modelOverrides? }` 的落点：字段全 `Option`，`modelOverrides`
/// 按 `"provider/modelId"` 精确匹配。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_recent_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_overrides: BTreeMap<String, PartialCompactionPolicy>,
}

impl CompactionSettings {
    /// 从 JSON 解出来（坏形状返回错误）。`configure()` 的入口。
    pub fn from_value(value: Value) -> Result<Self, CompactionError> {
        let settings: Self = serde_json::from_value(value)
            .map_err(|error| CompactionError::Range(format!("invalid compaction settings: {error}")))?;
        settings.validate()?;
        Ok(settings)
    }

    /// `configure()` 的判据：token 数必须是非负整数（`i64` 已排除小数，这里挡负数）。
    pub fn validate(&self) -> Result<(), CompactionError> {
        for (name, value) in [
            ("reserveTokens", self.reserve_tokens),
            ("keepRecentTokens", self.keep_recent_tokens),
            ("backgroundTokens", self.background_tokens),
        ] {
            if let Some(value) = value {
                if value < 0 {
                    return Err(CompactionError::Range(format!(
                        "{name} must be a non-negative integer, got {value}"
                    )));
                }
            }
        }
        for (key, entry) in &self.model_overrides {
            for (name, value) in [
                ("reserveTokens", entry.reserve_tokens),
                ("keepRecentTokens", entry.keep_recent_tokens),
                ("backgroundTokens", entry.background_tokens),
            ] {
                if let Some(value) = value {
                    if value < 0 {
                        return Err(CompactionError::Range(format!(
                            "modelOverrides[{key}].{name} must be a non-negative integer, got {value}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// `configure()` 的失败：上游 `RangeError` 的对应物（非整数 / 负数）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionError {
    /// token 数不合法。
    Range(String),
}

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Range(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CompactionError {}

/// `beforeCompact` 的入参（spec §7.2）：范围选定后、摘要前给钩子看的那一份。
///
/// **扩展侧协议归 C4**（票面边界）：本票只把接缝留在 [`crate::tasks::generation::GenerationBackend`]
/// 上，宿主 / 扩展按这条把决策塞进来；这里不带任何扩展加载逻辑。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionRange {
    /// 谁起的这次压缩。
    pub reason: String,
    /// 第一条原样保留的 entry（将来那条摘要的 `head`）。
    pub first_kept: i64,
    /// 被摘要的 entry（head 标记在前）。
    pub entries: Vec<Value>,
    /// 被摘要的 model 消息。
    pub messages: Vec<Value>,
    /// 手动压缩的额外关注点。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// `beforeCompact` 的第一个决策获胜（spec §7.2）：拒绝，或自备摘要。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CompactionDecision {
    /// 不压了：任务 `completed {}`（阻塞压缩的那次生成照常发请求）。
    Decline,
    /// 用这个摘要代替模型摘要（同一提交里放置）。
    Summary {
        /// 摘要正文。
        summary: String,
    },
}

#[derive(Clone, Copy)]
enum Field {
    Reserve,
    KeepRecent,
    Background,
}

/// 一个模型的 `"provider/modelId"` 键。
pub fn model_key(model: &Value) -> String {
    let provider = model.get("provider").and_then(Value::as_str).unwrap_or("");
    let model_id = model.get("modelId").and_then(Value::as_str).unwrap_or("");
    format!("{provider}/{model_id}")
}

/// 四层取值（spec §8.7 `compactionPolicy`）：会话的 `modelOverrides` 条目 → 全局的
/// `modelOverrides` 条目 → 会话自己的字段 → 全局设置。同层会话胜过全局；例外：会话自己的
/// `enabled: false` 也胜过全局的 model override（关掉压缩跟模型无关）。
///
/// `model` 是当前模型的 JSON 引用（取 `provider/modelId`）。
pub fn compaction_policy(
    harness: &CompactionSettings,
    model: &Value,
    conversation: Option<&CompactionSettings>,
) -> CompactionPolicy {
    let key = model_key(model);
    let conversation_model = conversation.and_then(|each| each.model_overrides.get(&key));
    let harness_model = harness.model_overrides.get(&key);

    let field = |name: Field| -> i64 {
        let layers = [
            conversation_model.and_then(|each| each.number(name)),
            harness_model.and_then(|each| each.number(name)),
            conversation.and_then(|each| match name {
                Field::Reserve => each.reserve_tokens,
                Field::KeepRecent => each.keep_recent_tokens,
                Field::Background => each.background_tokens,
            }),
            match name {
                Field::Reserve => harness.reserve_tokens,
                Field::KeepRecent => harness.keep_recent_tokens,
                Field::Background => harness.background_tokens,
            },
        ];
        layers
            .into_iter()
            .flatten()
            .next()
            .unwrap_or_else(|| match name {
                Field::Reserve => CompactionPolicy::defaults().reserve_tokens,
                Field::KeepRecent => CompactionPolicy::defaults().keep_recent_tokens,
                Field::Background => CompactionPolicy::defaults().background_tokens,
            })
    };

    let enabled = if let Some(enabled) = conversation_model.and_then(|each| each.enabled) {
        enabled
    } else if conversation.and_then(|each| each.enabled) == Some(false) {
        false
    } else {
        harness_model
            .and_then(|each| each.enabled)
            .or_else(|| conversation.and_then(|each| each.enabled))
            .or(harness.enabled)
            .unwrap_or(true)
    };

    CompactionPolicy {
        enabled,
        reserve_tokens: field(Field::Reserve),
        keep_recent_tokens: field(Field::KeepRecent),
        background_tokens: field(Field::Background),
    }
}

// ── token 估算（照 packages/ai/src/utils/estimate.ts） ─────────────────────

const CHARS_PER_TOKEN: f64 = 3.5;
const ESTIMATED_IMAGE_CHARS: i64 = 4800;

fn ceil_tokens(chars: i64) -> i64 {
    (chars as f64 / CHARS_PER_TOKEN).ceil() as i64
}

fn content_chars(content: &Value) -> i64 {
    if let Some(text) = content.as_str() {
        return text.chars().count() as i64;
    }
    let mut chars = 0i64;
    if let Some(blocks) = content.as_array() {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                chars += block.get("text").and_then(Value::as_str).map(|t| t.chars().count()).unwrap_or(0) as i64;
            } else {
                chars += ESTIMATED_IMAGE_CHARS;
            }
        }
    }
    chars
}

fn safe_json_len(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        other => serde_json::to_string(other).map(|text| text.chars().count()).unwrap_or(0) as i64,
    }
}

/// 一条 model 消息的 token 估算。`estimateMessageTokens` 的对应物。
fn estimate_message_tokens(message: &Value) -> i64 {
    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
    match role {
        "system" => {
            let text = message
                .get("content")
                .and_then(Value::as_str)
                .map(|text| text.chars().count())
                .unwrap_or_else(|| content_chars(message.get("content").unwrap_or(&Value::Null)) as usize)
                as i64;
            let tools_added = safe_json_len(message.get("toolsAdded").unwrap_or(&Value::Null));
            let tools_removed = safe_json_len(message.get("toolsRemoved").unwrap_or(&Value::Null));
            ceil_tokens(text) + ceil_tokens(tools_added) + ceil_tokens(tools_removed)
        }
        "user" | "toolResult" => ceil_tokens(content_chars(message.get("content").unwrap_or(&Value::Null))),
        _ => {
            // assistant：正文 + thinking + toolCall(name + 参数)。
            let mut chars = 0i64;
            if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            chars += block.get("text").and_then(Value::as_str).map(|t| t.chars().count()).unwrap_or(0) as i64;
                        }
                        Some("thinking") => {
                            chars += block.get("thinking").and_then(Value::as_str).map(|t| t.chars().count()).unwrap_or(0) as i64;
                        }
                        _ => {
                            chars += block.get("name").and_then(Value::as_str).map(|t| t.chars().count()).unwrap_or(0) as i64;
                            chars += safe_json_len(block.get("arguments").unwrap_or(&Value::Null));
                        }
                    }
                }
            }
            ceil_tokens(chars)
        }
    }
}

fn usage_tokens(message: &Value) -> i64 {
    let Some(usage) = message.get("usage") else {
        return 0;
    };
    if let Ok(usage) = serde_json::from_value::<Usage>(usage.clone()) {
        return usage.context_tokens();
    }
    // 部分 usage 缺 `cost`：按同一条算法（totalTokens 优先，否则四项相加）兜底。
    let total = usage.get("totalTokens").and_then(Value::as_i64).unwrap_or(0);
    if total > 0 {
        total
    } else {
        ["input", "output", "cacheRead", "cacheWrite"]
            .iter()
            .map(|key| usage.get(*key).and_then(Value::as_i64).unwrap_or(0))
            .sum()
    }
}

// ── 上下文视图 ─────────────────────────────────────────────────────────

/// 一个会话已提交上下文的最小视图（spec §2.1 / `ContextView`）。
///
/// `entries` 是活动 entry（head 标记在首位，然后是 `id >= head.head` 的非标记 entry），
/// `contributions[i]` 是第 i 条 entry 的 model 消息（应用 edit 之后），`messages` 是展平结果。
#[derive(Clone, Debug, Default)]
pub struct ContextView {
    /// 最新一条带 `head` 的 entry（`None` = 从转录开头）。
    pub head: Option<Value>,
    /// 活动 entry，head 标记在首位。
    pub entries: Vec<Value>,
    /// 与 `entries` 等长，每条 entry 的 model 消息。
    pub contributions: Vec<Vec<Value>>,
    /// 展平的 model 消息。
    pub messages: Vec<Value>,
}

fn entry_id(entry: &Value) -> i64 {
    entry.get("id").and_then(Value::as_i64).unwrap_or(0)
}

fn contribution(entry: &Value, edits: &EffectiveEdits<'_>) -> Vec<Value> {
    let id = entry_id(entry);
    if let Some((_, edit)) = edits.get(&id) {
        match edit.get("action").and_then(Value::as_str) {
            Some("omit") => return Vec::new(),
            Some("replace") => {
                return edit
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
            _ => {}
        }
    }
    entry
        .get("model")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// 从升序 entry 列表（JSON）建视图。`entries` 里 `head` 字段最新的那条是下界。
pub fn context_view(entries: &[Value]) -> ContextView {
    let edits = effective_edits(entries.iter().map(|entry| (entry_id(entry), entry)));
    let head = entries
        .iter()
        .rev()
        .find(|entry| entry.get("head").is_some())
        .cloned();

    let mut active: Vec<Value> = Vec::new();
    if let Some(head) = &head {
        let start = head_start(head).unwrap_or(i64::MIN);
        let head_id = entry_id(head);
        active.push(head.clone());
        for entry in entries {
            if entry_id(entry) != head_id && entry_id(entry) >= start {
                active.push(entry.clone());
            }
        }
    } else {
        for entry in entries {
            active.push(entry.clone());
        }
    }

    let mut view = ContextView {
        head,
        ..Default::default()
    };
    for entry in &active {
        let contribution = contribution(entry, &edits);
        view.messages.extend(contribution.iter().cloned());
        view.contributions.push(contribution);
        view.entries.push(entry.clone());
    }
    view
}

fn is_candidate(contributions: &[Vec<Value>], index: usize) -> bool {
    let Some(first) = contributions.get(index).and_then(|entry| entry.first()) else {
        return false;
    };
    let role = first.get("role").and_then(Value::as_str).unwrap_or("");
    if role == "assistant" {
        return true;
    }
    if role != "user" {
        return false;
    }
    // 紧邻的前一条 assistant 的工具调用结果若还在这一条之后、下一个 assistant 之前，就不算候选。
    let mut calls: Vec<String> = Vec::new();
    for before in (0..index).rev() {
        if let Some(assistant) = contributions[before]
            .iter()
            .rev()
            .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        {
            calls = assistant
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
                        .filter_map(|block| block.get("id").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            break;
        }
    }
    if calls.is_empty() {
        return true;
    }
    for (after, contribution) in contributions.iter().enumerate().skip(index) {
        for (position, message) in contribution.iter().enumerate() {
            if message.get("role").and_then(Value::as_str) == Some("assistant")
                && (after > index || position > 0)
            {
                return true;
            }
            if message.get("role").and_then(Value::as_str) == Some("toolResult") {
                if let Some(call_id) = message.get("toolCallId").and_then(Value::as_str) {
                    if calls.iter().any(|id| id == call_id) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// 选切点（`selectCut`）：返回 `view.entries` 里第一条被保留的 entry 的下标，或 `None`（没东西可压）。
pub fn select_cut(view: &ContextView, keep_recent_tokens: i64) -> Option<usize> {
    let start = if view.head.is_some() { 1 } else { 0 };
    if view.entries.len() <= start {
        return None;
    }
    let candidates: Vec<usize> = (start..view.contributions.len())
        .filter(|index| is_candidate(&view.contributions, *index))
        .collect();
    let mut kept = 0i64;
    let mut cut = None;
    for index in (start..view.contributions.len()).rev() {
        for message in &view.contributions[index] {
            kept += estimate_message_tokens(message);
        }
        if kept < keep_recent_tokens {
            continue;
        }
        cut = candidates
            .iter()
            .copied()
            .find(|candidate| *candidate >= index)
            .or_else(|| candidates.last().copied());
        break;
    }
    let cut = cut?;
    for contribution in view.contributions.iter().take(cut).skip(start) {
        if !contribution.is_empty() {
            return Some(cut);
        }
    }
    None
}

/// 被摘要的 entry 的 model 消息（head 标记在前，`0..cut` 展开）。
pub fn summarized_messages(view: &ContextView, cut: usize) -> Vec<Value> {
    view.contributions
        .iter()
        .take(cut)
        .flat_map(|contribution| contribution.iter().cloned())
        .collect()
}

/// 一次请求的规模（`estimateContext`）：最新一条 head 之后、usage 非零的 assistant 的
/// `context_tokens`，加上其后每条消息与 `extra` 的估算；没有这样的 assistant 就全量估算。
pub fn estimate_context(view: &ContextView, extra: &[Value]) -> i64 {    let after = view
        .head
        .as_ref()
        .and_then(head_start)
        .unwrap_or(i64::MIN);
    let mut measured: Option<(usize, i64)> = None;
    let mut index = 0usize;
    for (entry_index, entry) in view.entries.iter().enumerate() {
        let id = entry_id(entry);
        for message in &view.contributions[entry_index] {
            if id > after && message.get("role").and_then(Value::as_str) == Some("assistant") {
                let tokens = usage_tokens(message);
                if tokens > 0 {
                    measured = Some((index, tokens));
                }
            }
            index += 1;
        }
    }
    let (from, mut tokens) = match measured {
        Some((index, tokens)) => (index + 1, tokens),
        None => (0, 0),
    };
    for message in view.messages.iter().skip(from) {
        tokens += estimate_message_tokens(message);
    }
    for message in extra {
        tokens += estimate_message_tokens(message);
    }
    tokens
}

// ── 上下文占用投影（`pi.live.contextUsage`，Desk-A7 / #86） ─────────────────

/// 模型的身份：`provider/modelId`（与 `pi.usage` 的桶键同一套，不另造一套名字）。
///
/// 认不出的形状不猜：只给认得出的那一截，两边都认不出就给空串。
pub fn model_identity(model: &Value) -> String {
    let provider = model.get("provider").and_then(Value::as_str).unwrap_or("");
    let id = model.get("modelId").and_then(Value::as_str).unwrap_or("");
    match (provider.is_empty(), id.is_empty()) {
        (false, false) => format!("{provider}/{id}"),
        (false, true) => provider.to_string(),
        (true, false) => id.to_string(),
        (true, true) => String::new(),
    }
}

/// 把一次观测折成 `pi.live.contextUsage`（加法键）。
///
/// **只搬运，不再算**：`usedTokens` 与阈值判定用同一个 [`estimate_context`]，三档阈值全从
/// 已经生效的 [`CompactionPolicy`] 里取。客户端拿到的是引擎算好的数，不需要（也不应该）
/// 自己再拿 entry 的 `usage` 估一遍——那会变成第二套算法，卡上的进度和引擎的判定就会分家。
pub fn context_usage(
    view: &ContextView,
    window_tokens: i64,
    policy: &CompactionPolicy,
    model: &str,
    at: i64,
) -> super::live::LiveContext {
    let used_tokens = estimate_context(view, &[]);
    let threshold_tokens = window_tokens - policy.reserve_tokens;
    super::live::LiveContext {
        used_tokens,
        window_tokens,
        reserve_tokens: policy.reserve_tokens,
        keep_recent_tokens: policy.keep_recent_tokens,
        threshold_tokens,
        background_tokens: policy.background_tokens,
        background_threshold_tokens: threshold_tokens - policy.background_tokens,
        remaining_tokens: threshold_tokens - used_tokens,
        enabled: policy.enabled,
        model: model.to_string(),
        at,
    }
}

// ── 摘要序列化与提示 ──────────────────────────────────────────────────

const TOOL_RESULT_MAX_CHARS: usize = 2000;

const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

const SUMMARIZATION_PROMPT: &str = "The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work. If the conversation starts with an earlier summary, preserve its information and fold the newer messages into it.\n\nUse this EXACT format:\n\n## Goal\n[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]\n\n## Constraints & Preferences\n- [Any constraints, preferences, or requirements mentioned by user]\n- [Or \"(none)\" if none were mentioned]\n\n## Progress\n### Done\n- [x] [Completed tasks/changes]\n\n### In Progress\n- [ ] [Current work]\n\n### Blocked\n- [Issues preventing progress, if any]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale]\n\n## Next Steps\n1. [Ordered list of what should happen next]\n\n## Critical Context\n- [Any data, examples, or references needed to continue]\n- [Or \"(none)\" if not applicable]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";

const SUMMARY_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
const SUMMARY_SUFFIX: &str = "\n</summary>";

fn content_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn truncate(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}\n\n[... {} more characters truncated]", count - max_chars)
}

/// 把消息序列化成纯文本给摘要模型读（`serializeConversation`）。system 与 thinking 省略。
fn serialize_conversation(messages: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in messages {
        match message.get("role").and_then(Value::as_str).unwrap_or("") {
            "user" => {
                let text = content_text(message.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            "assistant" => {
                let blocks = message.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
                let text = blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    parts.push(format!("[Assistant]: {text}"));
                }
                let calls = blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
                    .map(|block| {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let args = block
                            .get("arguments")
                            .and_then(Value::as_object)
                            .map(|object| {
                                object
                                    .iter()
                                    .map(|(key, value)| format!("{key}={value}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_default();
                        format!("{name}({args})")
                    })
                    .collect::<Vec<_>>();
                if !calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
                }
            }
            "toolResult" => {
                let text = content_text(message.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    parts.push(format!("[Tool result]: {}", truncate(&text, TOOL_RESULT_MAX_CHARS)));
                }
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

/// 摘要任务发给模型的提示（`summaryPrompt`）。
pub fn summary_prompt(messages: &[Value], instructions: Option<&str>) -> String {
    let focus = instructions
        .map(|text| format!("\n\nAdditional focus: {text}"))
        .unwrap_or_default();
    format!(
        "<conversation>\n{}\n</conversation>\n\n{}{}",
        serialize_conversation(messages),
        SUMMARIZATION_PROMPT,
        focus
    )
}

/// 摘要请求的两条消息（system + user），时间戳由调用方给。
pub fn summary_request_messages(messages: &[Value], instructions: Option<&str>, now: i64) -> Vec<Value> {
    vec![
        serde_json::json!({ "role": "system", "content": SUMMARIZATION_SYSTEM_PROMPT, "timestamp": now }),
        serde_json::json!({
            "role": "user",
            "content": [{ "type": "text", "text": summary_prompt(messages, instructions) }],
            "timestamp": now,
        }),
    ]
}

/// 干净的 `stop`、有正文、无工具调用才算摘要（`summaryText`）。
pub fn summary_text(message: &Value) -> Option<String> {
    if message.get("stopReason").and_then(Value::as_str) != Some("stop") {
        return None;
    }
    let blocks = message.get("content").and_then(Value::as_array)?;
    if blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
    {
        return None;
    }
    let text = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// 摘要失败的人话（`summaryFailure`）。
pub fn summary_failure(message: &Value) -> String {
    match message.get("stopReason").and_then(Value::as_str).unwrap_or("") {
        "error" | "aborted" => {
            let text = message
                .get("errorMessage")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            format!("Summarization failed: {text}")
        }
        "length" => "Summarization hit the token limit; the summary is incomplete".to_string(),
        _ => {
            let has_call = message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
                });
            if has_call {
                "Summarization attempted to call a tool".to_string()
            } else {
                "Summarization produced no text".to_string()
            }
        }
    }
}

/// 放下时包起来的那段正文（`SUMMARY_PREFIX + summary + SUMMARY_SUFFIX`）。
pub fn wrapped_summary(summary: &str) -> String {
    format!("{SUMMARY_PREFIX}{summary}{SUMMARY_SUFFIX}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": text })
    }
    fn assistant(text: &str) -> Value {
        json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] })
    }
    fn entry(id: i64, model: Vec<Value>) -> Value {
        json!({ "id": id, "conversationId": 1, "kind": "pi.user", "model": model })
    }

    // d2_ 四层取值：会话 model override → 全局 model override → 会话字段 → 全局设置。

    #[test]
    fn d2_policy_four_layers_and_model_overrides() {
        let harness = CompactionSettings {
            reserve_tokens: Some(1000),
            keep_recent_tokens: Some(20_000),
            background_tokens: Some(800),
            model_overrides: BTreeMap::from([(
                "local/small-32k".to_string(),
                PartialCompactionPolicy {
                    keep_recent_tokens: Some(8_000),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let conversation = CompactionSettings {
            keep_recent_tokens: Some(60_000),
            ..Default::default()
        };
        // 大窗口：会话自己的字段胜过全局（8000 是全局小模型的 override，与 1m 无关）。
        let large = compaction_policy(&harness, &json!({ "provider": "large", "modelId": "1m" }), Some(&conversation));
        assert_eq!(large.keep_recent_tokens, 60_000);
        assert_eq!(large.reserve_tokens, 1000);
        assert_eq!(large.background_tokens, 800);
        // 32k：全局 model override 胜过大窗口会话的一般字段。
        let small = compaction_policy(&harness, &json!({ "provider": "local", "modelId": "small-32k" }), Some(&conversation));
        assert_eq!(small.keep_recent_tokens, 8_000);
    }

    #[test]
    fn d2_policy_conversation_model_override_beats_global_and_own_field() {
        let harness = CompactionSettings {
            model_overrides: BTreeMap::from([(
                "p/m".to_string(),
                PartialCompactionPolicy {
                    reserve_tokens: Some(1),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let conversation = CompactionSettings {
            reserve_tokens: Some(2),
            model_overrides: BTreeMap::from([(
                "p/m".to_string(),
                PartialCompactionPolicy {
                    reserve_tokens: Some(3),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let policy = compaction_policy(&harness, &json!({ "provider": "p", "modelId": "m" }), Some(&conversation));
        assert_eq!(policy.reserve_tokens, 3, "会话的 model override 最优先");
    }

    #[test]
    fn d2_policy_conversation_enabled_false_beats_global_model_override() {
        let harness = CompactionSettings {
            model_overrides: BTreeMap::from([(
                "p/m".to_string(),
                PartialCompactionPolicy {
                    enabled: Some(true),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let conversation = CompactionSettings {
            enabled: Some(false),
            ..Default::default()
        };
        let policy = compaction_policy(&harness, &json!({ "provider": "p", "modelId": "m" }), Some(&conversation));
        assert!(!policy.enabled, "会话 enabled:false 胜过全局 model override");
    }

    #[test]
    fn d2_policy_conversation_model_enabled_beats_conversation_disabled() {
        let harness = CompactionSettings::default();
        let conversation = CompactionSettings {
            enabled: Some(false),
            model_overrides: BTreeMap::from([(
                "p/m".to_string(),
                PartialCompactionPolicy {
                    enabled: Some(true),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let policy = compaction_policy(&harness, &json!({ "provider": "p", "modelId": "m" }), Some(&conversation));
        assert!(policy.enabled, "会话的 model override 里显式 enabled 胜过会话自己的 enabled:false");
    }

    #[test]
    fn d2_configure_rejects_negative_and_non_integer() {
        assert!(matches!(
            CompactionSettings::from_value(json!({ "reserveTokens": -1 })),
            Err(CompactionError::Range(_))
        ));
        // 非整数：serde 反序列化失败，也归到 Range。
        assert!(matches!(
            CompactionSettings::from_value(json!({ "reserveTokens": 1.5 })),
            Err(CompactionError::Range(_))
        ));
        assert!(CompactionSettings::from_value(json!({ "reserveTokens": 0 })).is_ok());
    }

    // d2_ 范围选择：从尾往前走累计到 keepRecentTokens，切在第一个不早于该 entry 的候选。

    #[test]
    fn d2_select_cut_keeps_recent_tail() {
        // 1 user, 2 assistant, 3 tool result ≈30k tokens, 4 assistant, 5 user, 6 assistant
        let entries = vec![
            entry(1, vec![user("u1")]),
            entry(2, vec![assistant("a2")]),
            entry(
                3,
                vec![json!({ "role": "toolResult", "toolCallId": "c", "content": "x".repeat(105_000) })],
            ),
            entry(4, vec![assistant("a4")]),
            entry(5, vec![user("u5")]),
            entry(6, vec![assistant("a6")]),
        ];
        let view = context_view(&entries);
        // keepRecentTokens 20k：从 6 累计到 3 达到 20k，第一个 >=3 的候选是 4（下标 3）。
        let cut = select_cut(&view, 20_000).unwrap();
        assert_eq!(entry_id(&view.entries[cut]), 4, "切在 entry 4");
        let summarized = summarized_messages(&view, cut);
        assert!(summarized.iter().any(|m| m.get("role") == Some(&json!("user"))));
        assert!(summarized.iter().all(|m| m.get("role") != Some(&json!("assistant")) || m.get("content") != Some(&json!([{ "type": "text", "text": "a4" }]))));
    }

    #[test]
    fn d2_select_cut_none_when_below_keep_recent() {
        let entries = vec![
            entry(1, vec![user("hi")]),
            entry(2, vec![assistant("there")]),
        ];
        let view = context_view(&entries);
        assert_eq!(select_cut(&view, 20_000), None);
    }

    #[test]
    fn d2_estimate_context_uses_measured_usage_plus_trailing() {
        let entries = vec![
            entry(1, vec![user("u1")]),
            entry(
                2,
                vec![json!({
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "a2" }],
                    "usage": { "input": 100, "output": 20, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 120 },
                })],
            ),
            entry(3, vec![user("u3")]),
        ];
        let view = context_view(&entries);
        let estimate = estimate_context(&view, &[]);
        // 120（已测）+ u3 的估算。
        assert!(estimate >= 120);
        assert!(estimate < 120 + 100);
    }

    #[test]
    fn d2_context_usage_carries_effective_policy_and_remaining() {
        let entries = vec![
            entry(1, vec![user("u1")]),
            entry(
                2,
                vec![json!({
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "a2" }],
                    "usage": { "input": 5_000, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 5_000 },
                })],
            ),
        ];
        let view = context_view(&entries);
        let policy = CompactionPolicy {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            background_tokens: 32_768,
        };
        let usage = context_usage(&view, 200_000, &policy, "fake/m", 42);
        assert_eq!(usage.used_tokens, estimate_context(&view, &[]), "占用与阈值判定同一个口径");
        assert_eq!(usage.threshold_tokens, 200_000 - 16_384);
        assert_eq!(usage.background_threshold_tokens, 200_000 - 16_384 - 32_768);
        assert_eq!(usage.remaining_tokens, 200_000 - 16_384 - usage.used_tokens);
        assert_eq!(usage.model, "fake/m");
        assert_eq!(usage.at, 42);
        assert!(usage.enabled);
    }

    #[test]
    fn d2_context_usage_remaining_goes_negative_past_the_threshold() {
        let policy = CompactionPolicy {
            enabled: false,
            reserve_tokens: 1_000,
            keep_recent_tokens: 20_000,
            background_tokens: 0,
        };
        // 空上下文：占用 0，但阈值照样写出来（客户端要画「还差多少」）。
        let usage = context_usage(&context_view(&[]), 2_000, &policy, "", 0);
        assert_eq!(usage.used_tokens, 0);
        assert_eq!(usage.threshold_tokens, 1_000);
        assert_eq!(usage.remaining_tokens, 1_000);
        assert!(!usage.enabled, "自动压缩关着也照样投影占用");
    }

    #[test]
    fn d2_model_identity_is_provider_slash_id() {
        assert_eq!(model_identity(&json!({ "provider": "anthropic", "modelId": "claude" })), "anthropic/claude");
        assert_eq!(model_identity(&json!({ "provider": "anthropic" })), "anthropic");
        assert_eq!(model_identity(&json!({ "modelId": "claude" })), "claude");
        assert_eq!(model_identity(&json!(null)), "");
    }
}
