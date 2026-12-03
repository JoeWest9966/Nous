//! `pi.inbox`：一个会话里**排队等边界**的提交（spec §6）。
//!
//! 上游 `packages/durable/src/harness/inbox.ts` 的 inbox 文档。本票（A4 #137）只需要 reset 的
//! 那一半：reset 是一条 `head: "self"` 的 write，忙时排进 inbox，在工具轮 / 最终边界上落地。
//! **完整的 steer / followUp / admit 归 D1 #150** —— 这里只落 `write` 与「用户输入」两种 item 的
//! 形状，够 A4 的 reset 队列用，D1 会把它扩成三态。
//!
//! ## 为什么单独一份文档
//!
//! 排队项必须在**边界**上才落地：工具轮里现在就把 reset entry 追加进去，会把这一轮的工具结果
//! 甩到新上下文之外（reset 的 head 落在它们前面），旧上下文就回不来了。所以排队的条目先住在
//! 一份 `history: latest` 的会话文档里，等 generation 在边界上按序 append、再删掉。
//!
//! ## 字段名
//!
//! 一律照上游 `camelCase`。`items` 缺席等于空表（`initial()` 是 `{items: []}`）。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::Id;

/// `pi.inbox` 的文档 kind（上游 `InboxDoc.kind`）。
pub const INBOX_KIND: &str = "pi.inbox";

/// `pi.inbox` 的文档记录，给 `DocumentCreate` 用（与 [`super::generation::live_record`] 同形）。
pub fn inbox_record(id: Id, conversation: Id) -> Value {
    json!({
        "id": id,
        "kind": INBOX_KIND,
        "scope": { "kind": "conversation", "conversationId": conversation },
        "history": "latest",
        "fork": "initial",
    })
}

/// inbox 的值：一个有序的 item 表（spec §6 的 `InboxState`）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InboxState {
    /// 排队项，按 id 升序。
    #[serde(default)]
    pub items: Vec<InboxItem>,
}

/// 一个排队项。A4 只落 `write`（reset）与用户输入两种；steer 的 `mode` 值由 D1 补。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum InboxItem {
    /// 一条 write：`entry` 是 `EntryDraft`（`kind` / `head` / `model` / `data` …）原样存 JSON。
    Write {
        /// 对应的 submission。
        id: Id,
        /// entry 草稿。
        entry: Value,
    },
    /// 一条用户输入，`content` 是 `UserInput`；`entry` 给出时用它当被放置 entry 的 kind/data。
    #[serde(rename = "steer")]
    Steer {
        /// 对应的 submission。
        id: Id,
        /// 用户输入内容。
        content: Value,
        /// 被放置 entry 的 `{kind, data}`（可选）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<Value>,
    },
    /// 一条排队追问（放到 run 结束的最终边界）。
    #[serde(rename = "followUp")]
    FollowUp {
        /// 对应的 submission。
        id: Id,
        /// 用户输入内容。
        content: Value,
        /// 被放置 entry 的 `{kind, data}`（可选）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<Value>,
    },
}

/// 从文档值里取 item 表（缺席 = 空）。
pub fn items_of(value: &Value) -> Vec<InboxItem> {
    serde_json::from_value::<InboxState>(value.clone())
        .map(|state| state.items)
        .unwrap_or_default()
}

/// 这条 item 是不是一条 reset（`write` 且 `entry.head == "self"`）。
pub fn is_reset(item: &InboxItem) -> bool {
    matches!(
        item,
        InboxItem::Write { entry, .. }
            if entry.get("head").and_then(Value::as_str) == Some("self")
    )
}

/// item 表里有没有排队的 reset。
pub fn has_queued_reset(items: &[InboxItem]) -> bool {
    items.iter().any(is_reset)
}
