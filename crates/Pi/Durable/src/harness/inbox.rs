//! `pi.inbox`：一个会话里**排队等边界**的提交（spec §6）。
//!
//! 上游 `packages/durable/src/harness/inbox.ts` 的 inbox 文档 + 边界选择（`applyBoundary`）。
//! A4 #137 只落了 reset 那一半；本票（D1 #150）把它扩成上游三态：`steer` / `followUp` / `write`。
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
//!
//! ## 边界选择是纯函数
//!
//! [`plan_boundary`] 只吃「inbox 里的 item 表 + 队列模式 + 活动范围起点」算出要 append 哪些
//! entry、结算哪些（stale）、留下哪些，**不碰存储**。真正 mint id / 提交交给调用方（generation
//! 的 `TaskRuntime::commit_with`）—— 本库没有 `Tx`（`#13` 提交是一批写），所以边界先算、后落。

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

/// 一个排队项。上游 `InboxItem`：用户输入（steer / followUp）或一条被动 write。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum InboxItem {
    /// 插进当前 run 的下一步（postTools 边界）。
    Steer {
        /// 对应的 submission。
        id: Id,
        /// 用户输入内容（`UserInput`：字符串或段落数组）。
        content: Value,
        /// 被放置 entry 的 `{kind, data}`（可选；否则是 `pi.user`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<Value>,
        /// `keep`：abort 时留着排队（上游 `onAbort: "keep"`）。缺席 = `withdraw`。
        #[serde(
            default,
            rename = "onAbort",
            skip_serializing_if = "Option::is_none"
        )]
        on_abort: Option<String>,
    },
    /// 排到 run 之后（final 边界）。
    FollowUp {
        /// 对应的 submission。
        id: Id,
        /// 用户输入内容。
        content: Value,
        /// 被放置 entry 的 `{kind, data}`（可选）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<Value>,
        /// `keep`：abort 时留着排队。
        #[serde(
            default,
            rename = "onAbort",
            skip_serializing_if = "Option::is_none"
        )]
        on_abort: Option<String>,
    },
    /// 一条被动写入：`entry` 是 `EntryDraft`（`kind` / `head` / `model` / `data` …）原样存 JSON。
    Write {
        /// 对应的 submission。
        id: Id,
        /// entry 草稿。
        entry: Value,
    },
}

impl InboxItem {
    /// 这个排队项对应的 submission id。
    pub fn id(&self) -> Id {
        match self {
            InboxItem::Steer { id, .. }
            | InboxItem::FollowUp { id, .. }
            | InboxItem::Write { id, .. } => *id,
        }
    }

    /// 是不是用户输入（steer / followUp）。
    pub fn is_input(&self) -> bool {
        matches!(self, InboxItem::Steer { .. } | InboxItem::FollowUp { .. })
    }
}

/// 边界选择里的一条用户输入：给调用方 append 一个 entry、再把 submission 放进 run。
#[derive(Clone, Debug, PartialEq)]
pub struct InboxPlacement {
    /// 对应的 submission。
    pub id: Id,
    /// 用户输入内容。
    pub content: Value,
    /// 被放置 entry 的 `{kind, data}`（可选）。
    pub entry: Option<Value>,
}

/// 一次边界选择的纯结果。调用方按 [`BoundaryPlan::appends`] 顺序 append（先 write、后 user），
/// 拿到 mint 出来的 entry id 后：`place` 里的 submission 用对应 entry 放置，`stale` 里的结算
/// `unanswered` + reason `stale`，`remaining` 写回 inbox。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoundaryPlan {
    /// 要 append 的 entry，按顺序：(submission id, entry draft)。先 write、后 user。
    pub appends: Vec<(Id, Value)>,
    /// 选中并要放进 run 的用户输入（按 item 顺序）。
    pub users: Vec<Id>,
    /// 因为 head 太旧（落在活动范围之前）而结算 `stale` 的 write submission。
    pub stale: Vec<Id>,
    /// 选择之后 inbox 里剩下的 item（保持原顺序）。
    pub remaining: Vec<InboxItem>,
    /// 这次选择里有没有 `head: "self"` 的 write（reset）；有就把 postTools 当 final。
    pub reset: bool,
}

/// 队列模式（上游 `steeringMode` / `followUpMode`）：一个边界选第一个还是全部。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    /// 每个边界只选该模式的第一个。
    #[default]
    OneAtATime,
    /// 每个边界选该模式的全部。
    All,
}

/// 边界时机。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundaryAt {
    /// 工具轮之后：选全部 write + steer，不选 followUp。
    PostTools,
    /// run 结束后：选全部 write + steer + followUp。
    Final,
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

/// 一条 write 是不是「display-only」：没有 `model` / `head` / `edits`（出现即算，哪怕空）。
pub fn is_display_only(entry: &Value) -> bool {
    entry.get("model").is_none() && entry.get("head").is_none() && entry.get("edits").is_none()
}

/// 从一条 input 的 `entry` 里只取 `kind` / `data`（上游 `pickInputEntry`）。
pub fn pick_input_entry(entry: &Value) -> Value {
    let mut picked = serde_json::Map::new();
    if let Some(kind) = entry.get("kind") {
        picked.insert("kind".to_string(), kind.clone());
    }
    if let Some(data) = entry.get("data") {
        picked.insert("data".to_string(), data.clone());
    }
    Value::Object(picked)
}

/// 一条 write 的 head 是不是落在活动范围起点之前（早于 `head`）—— 落地会把切掉的历史带回来。
fn is_stale(head: Option<Id>, entry: &Value) -> bool {
    match (entry.get("head"), head) {
        (Some(value), Some(range_start)) => value
            .as_i64()
            .is_some_and(|target| target < range_start),
        _ => false,
    }
}

/// 一次边界选择（上游 `applyBoundary` 的纯前半）：给定 inbox item 表、队列模式、时机与活动范围
/// 起点，算出要 append 的 entry、选中放进 run 的 user、结算 stale 的 write、以及剩下的 item。
///
/// - `reset`（有 `head: "self"` 的 write）会把 `PostTools` 升格为 final（也选 followUp）。
/// - write 先 append（保持 item 顺序），user 后 append（选中项按 item 顺序）。
/// - 目标 head 早于活动范围（含本次边界里刚 append 的 head）的 write 结算 `stale`、不 append。
pub fn plan_boundary(
    items: &[InboxItem],
    at: BoundaryAt,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    head: Option<Id>,
) -> BoundaryPlan {
    let reset = has_queued_reset(items);
    let final_boundary = at == BoundaryAt::Final || reset;

    // 选中用户输入的下标。
    let pick = |mode: fn(&InboxItem) -> bool, queue: QueueMode| -> Vec<usize> {
        let indexes: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| mode(item))
            .map(|(index, _)| index)
            .collect();
        match queue {
            QueueMode::All => indexes,
            QueueMode::OneAtATime => indexes.into_iter().take(1).collect(),
        }
    };
    let mut user_indexes = pick(
        |item| matches!(item, InboxItem::Steer { .. }),
        steering_mode,
    );
    if final_boundary {
        user_indexes.extend(pick(
            |item| matches!(item, InboxItem::FollowUp { .. }),
            follow_up_mode,
        ));
    }
    user_indexes.sort_unstable();

    let write_indexes: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| matches!(item, InboxItem::Write { .. }))
        .map(|(index, _)| index)
        .collect();

    let mut plan = BoundaryPlan {
        reset,
        ..Default::default()
    };
    // 本次边界里已经落地的 head（self 之后是「刚追加的 entry」，比现有任何 entry 都新）。
    let mut running_head = head;
    let mut removed: Vec<usize> = Vec::new();

    // write 先 append（保持顺序）；stale 的结算掉。
    for index in &write_indexes {
        let InboxItem::Write { id, entry } = &items[*index] else {
            continue;
        };
        if is_stale(running_head, entry) {
            plan.stale.push(*id);
            removed.push(*index);
            continue;
        }
        plan.appends.push((*id, entry.clone()));
        match entry.get("head") {
            Some(Value::String(text)) if text == "self" => {
                // self：head 指向刚追加的 entry（比现有任一条新）。用一个足够大的哨兵判后续 stale。
                running_head = Some(Id::MAX);
            }
            Some(value) => {
                if let Some(target) = value.as_i64() {
                    running_head = Some(target);
                }
            }
            None => {}
        }
        removed.push(*index);
    }

    // user 后 append（选中项按 item 顺序）。
    for index in &user_indexes {
        match &items[*index] {
            InboxItem::Steer { id, content, entry, .. }
            | InboxItem::FollowUp { id, content, entry, .. } => {
                plan.appends.push((*id, input_draft(content, entry.as_ref())));
                plan.users.push(*id);
                removed.push(*index);
            }
            InboxItem::Write { .. } => {}
        }
    }

    // 剩下的保持原顺序。
    plan.remaining = items
        .iter()
        .enumerate()
        .filter(|(index, _)| !removed.contains(index))
        .map(|(_, item)| item.clone())
        .collect();

    plan
}

/// 一条 input 被放置成的 entry draft：`{kind, data?, model: [user message]}`。
/// `entry` 只取 `kind` / `data`；没有就是 `pi.user`。`model` 的时间戳由调用方在 append 时盖。
fn input_draft(content: &Value, entry: Option<&Value>) -> Value {
    let mut draft = match entry {
        Some(entry) => pick_input_entry(entry),
        None => json!({ "kind": "pi.user" }),
    };
    if let Some(object) = draft.as_object_mut() {
        object.insert(
            "model".to_string(),
            json!([{ "role": "user", "content": content.clone() }]),
        );
    }
    draft
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steer(id: Id) -> InboxItem {
        InboxItem::Steer {
            id,
            content: json!("steer"),
            entry: None,
            on_abort: None,
        }
    }
    fn follow(id: Id) -> InboxItem {
        InboxItem::FollowUp {
            id,
            content: json!("follow"),
            entry: None,
            on_abort: None,
        }
    }
    fn write(id: Id, entry: Value) -> InboxItem {
        InboxItem::Write { id, entry }
    }

    #[test]
    fn post_tools_takes_writes_and_steers_but_not_follow_ups() {
        let items = vec![
            write(1, json!({ "kind": "app.note", "data": "x" })),
            steer(2),
            follow(3),
        ];
        let plan = plan_boundary(
            &items,
            BoundaryAt::PostTools,
            QueueMode::All,
            QueueMode::All,
            None,
        );
        assert_eq!(plan.appends.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(plan.users, vec![2]);
        assert_eq!(plan.remaining, vec![follow(3)]);
    }

    #[test]
    fn final_takes_writes_then_steers_then_follow_ups_in_id_order() {
        let items = vec![steer(2), follow(3), write(1, json!({ "kind": "app.note" }))];
        let plan = plan_boundary(
            &items,
            BoundaryAt::Final,
            QueueMode::All,
            QueueMode::All,
            None,
        );
        // write 先，然后 user 按 item 顺序：steer(2) 在 follow(3) 前。
        assert_eq!(
            plan.appends.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(plan.users, vec![2, 3]);
        assert!(plan.remaining.is_empty());
    }

    #[test]
    fn one_at_a_time_takes_only_the_first_of_each_mode() {
        let items = vec![steer(1), steer(2), follow(3), follow(4)];
        let plan = plan_boundary(
            &items,
            BoundaryAt::Final,
            QueueMode::OneAtATime,
            QueueMode::OneAtATime,
            None,
        );
        assert_eq!(plan.users, vec![1, 3]);
        assert_eq!(plan.remaining, vec![steer(2), follow(4)]);
    }

    #[test]
    fn a_queued_reset_turns_post_tools_into_final() {
        let items = vec![
            write(1, json!({ "kind": "pi.reset", "head": "self" })),
            follow(2),
        ];
        let plan = plan_boundary(
            &items,
            BoundaryAt::PostTools,
            QueueMode::All,
            QueueMode::All,
            None,
        );
        assert!(plan.reset);
        assert_eq!(plan.users, vec![2], "reset 把 postTools 升格为 final，选 followUp");
    }

    #[test]
    fn a_head_write_before_the_active_range_is_stale() {
        let items = vec![write(1, json!({ "kind": "pi.summary", "head": 40 }))];
        let plan = plan_boundary(
            &items,
            BoundaryAt::Final,
            QueueMode::All,
            QueueMode::All,
            Some(50),
        );
        assert!(plan.appends.is_empty());
        assert_eq!(plan.stale, vec![1]);
        assert!(plan.remaining.is_empty());
    }

    #[test]
    fn is_display_only_checks_the_three_context_keys() {
        assert!(is_display_only(&json!({ "kind": "app.note", "data": 1 })));
        assert!(!is_display_only(&json!({ "kind": "app.note", "model": [] })));
        assert!(!is_display_only(&json!({ "kind": "app.note", "head": "self" })));
        assert!(!is_display_only(&json!({ "kind": "app.note", "edits": [] })));
    }

    #[test]
    fn pick_input_entry_keeps_kind_and_data_only() {
        assert_eq!(
            pick_input_entry(&json!({ "kind": "app.author", "data": { "name": "ana" }, "model": [] })),
            json!({ "kind": "app.author", "data": { "name": "ana" } })
        );
    }
}
