//! 三个「还没进库」的形状：草稿、待建、待结。
//!
//! 它们与 [`super::records`] 的区别就一句：**没有 id**（或者 id 由 session 盖章）。
//! session 交给 storage 的永远是盖过章的记录，这三个只在 session 内部和测试里出现。
//!
//! 取值域照上游，不比记录松：`EntryDraft.head` 允许字面量 `"self"`，`SubmissionSettlement`
//! 只有 `done` / `unanswered` 两个终态。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::records::{ContextEdit, SubmissionFields};
use crate::Id;

/// 宿主侧的一条**提交草稿**（spec §2.2 `SubmissionDraft` / §6）。
///
/// 这是 `submit` / `admit` 的入参，不是落库记录（落库的是 [`SubmissionFields`] 那套）。三态
/// `input` / `write` / `continue`，字段名照上游 `camelCase`；`whenBusy` / `whenIdle` / `onAbort`
/// 只属于 `input`，`entry` 只在 `input` 上出现（写进被放置 entry 的 `kind` / `data`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SubmissionDraft {
    /// 用户输入：可能起一轮 run。
    #[serde(rename_all = "camelCase")]
    Input {
        /// 用户输入内容（字符串或段落数组）。
        content: Value,
        /// 忙时的去处：`steer` / `followUp` / `reject`（默认 `followUp`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        when_busy: Option<WhenBusy>,
        /// `reject`：空闲会话拒输入（`ConversationIdle`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        when_idle: Option<WhenIdle>,
        /// abort 时排队中的输入怎么办：`withdraw`（默认）/ `keep`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_abort: Option<OnAbort>,
        /// 被放置 entry 的 `{kind, data}`（可选；否则是 `pi.user`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<Value>,
        /// 幂等键（会话内去重）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        /// 结算时投 `SubmissionSettled` 给这个任务的这个 key。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notify: Option<SubmissionNotify>,
    },
    /// 一条被动写入：落 entry、不产生回答。
    Write {
        /// entry 草稿（`kind` / `head` / `model` / `data` …）。
        entry: Value,
        /// 幂等键。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        /// 结算时投 `SubmissionSettled`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notify: Option<SubmissionNotify>,
    },
    /// 无用户消息起一轮 run：无 entry、从不排队（只在空闲时受理）。
    Continue {
        /// 幂等键。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        /// 结算时投 `SubmissionSettled`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notify: Option<SubmissionNotify>,
    },
}

impl SubmissionDraft {
    /// 这条草稿的 `type` 字面量（`input` / `write` / `continue`）。
    pub fn kind_str(&self) -> &'static str {
        match self {
            SubmissionDraft::Input { .. } => "input",
            SubmissionDraft::Write { .. } => "write",
            SubmissionDraft::Continue { .. } => "continue",
        }
    }

    pub fn request_id(&self) -> Option<&str> {
        match self {
            SubmissionDraft::Input { request_id, .. }
            | SubmissionDraft::Write { request_id, .. }
            | SubmissionDraft::Continue { request_id, .. } => request_id.as_deref(),
        }
    }

    pub fn notify(&self) -> Option<&SubmissionNotify> {
        match self {
            SubmissionDraft::Input { notify, .. }
            | SubmissionDraft::Write { notify, .. }
            | SubmissionDraft::Continue { notify, .. } => notify.as_ref(),
        }
    }
}

/// `whenBusy` 的取值域。上游 `"steer" | "followUp" | "reject"`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WhenBusy {
    Steer,
    FollowUp,
    Reject,
}

/// `whenIdle` 的取值域。上游只有 `"reject"`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WhenIdle {
    Reject,
}

/// `onAbort` 的取值域。上游 `"withdraw" | "keep"`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OnAbort {
    Withdraw,
    Keep,
}

/// 结算时把内建 `SubmissionSettled` signal 投给哪个任务的哪个 key（spec §5.7 / §6）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmissionNotify {
    /// 收 signal 的任务。
    pub task_id: Id,
    /// 等这个 signal 的 key。
    pub key: String,
}

/// session 分配 id 与任务归属**之前**的 entry 内容。上游 `EntryDraft`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryDraft {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// `"self"` 表示活动上下文从**刚分配的这条 entry** 开始。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<EntryHead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<Vec<ContextEdit>>,
}

/// `EntryDraft.head` 的取值域：一条已有 entry 的 id，或字面量 `"self"`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryHead {
    Id(Id),
    /// 上游字面量 `"self"`：head 指向这条草稿落地后的 id。
    SelfRef,
}

impl Serialize for EntryHead {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            EntryHead::Id(id) => serializer.serialize_i64(*id),
            EntryHead::SelfRef => serializer.serialize_str("self"),
        }
    }
}

impl<'de> Deserialize<'de> for EntryHead {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Number(number) => number
                .as_i64()
                .map(EntryHead::Id)
                .ok_or_else(|| serde::de::Error::custom("entry head id must be an integer")),
            Value::String(text) if text == "self" => Ok(EntryHead::SelfRef),
            other => Err(serde::de::Error::custom(format!(
                "entry head must be an id or \"self\", got {other}"
            ))),
        }
    }
}

/// session 分配 id **之前**的提交记录。上游 `Omit<SubmissionRecord, "id">`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SubmissionCreate {
    #[serde(flatten)]
    pub fields: SubmissionFields,
}

/// 提交的终态。上游 `SubmissionSettlement`。
///
/// 身份、`type`、`entry` 都取自它**当前**的记录，这里只放要改成什么。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum SubmissionSettlement {
    /// 回答者是 `answer` 这条 entry。
    Done { answer: Id },
    /// 没答上，`reason` 必填（`detail` 可选）。
    #[serde(rename_all = "camelCase")]
    Unanswered {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Value>,
    },
}
