//! `EntryRecord.edits` 四处消费面共用的**唯一** latest-wins 实现。
//!
//! 模型取材（`tasks/generation.rs::active_messages`）、压缩取材
//! （`harness/compaction.rs::context_view`）、读面投影（`storage/sessions.rs::fold_edits`）与
//! 写面校验（`session/commands.rs::active_window`）必须**逐字同义**：按 entry 顺序走，同一
//! `target` 后来的覆盖先来的；只有 `omit` 进排除集，`replace` 让目标回到可见。
//!
//! 这四份各写一遍时，改一处忘三处的症状是「模型看见的」与「客户端看见的」说两套话，而
//! **没有任何判据会红**（#163 评审 S-5）。所以这里把两张表抽出来：调用方只负责给出
//! `(entry id, record)` 序列（升序）与读取 action，不再各自折一遍。

use std::collections::BTreeMap;

use serde_json::Value;

use crate::Id;

/// `target entry id → (决定它的 entry id, edit 原文)`。
///
/// 决定它的 entry id 给投影用（`contextExcludedBy`）；模型取材只需要 edit 本身。
pub(crate) type EffectiveEdits<'a> = BTreeMap<Id, (Id, &'a Value)>;

/// 有效 edit 表：按给定 `(entry id, record)` 顺序折，后来的覆盖先来的。
///
/// 「有没有 `edits`」只看字段，**不看 `kind`**：`pi.context-edit` 是写入口，但引擎从不拿
/// kind 当条件（`docs/decisions.md` #166 第 2 条）。
pub(crate) fn effective_edits<'a>(
    rows: impl IntoIterator<Item = (Id, &'a Value)>,
) -> EffectiveEdits<'a> {
    let mut table: EffectiveEdits<'a> = EffectiveEdits::new();
    for (entry_id, record) in rows {
        let Some(list) = record.get("edits").and_then(Value::as_array) else {
            continue;
        };
        for edit in list {
            let Some(target) = edit.get("target").and_then(Value::as_i64) else {
                continue;
            };
            table.insert(target, (entry_id, edit));
        }
    }
    table
}

/// `head` 推导出的区间下界：`"self"` 是标记自己，数字就是那个 id。
///
/// 三处调用（模型取材 / 压缩取材 / 写面窗口）原先各写一份 `match`；这里是唯一实现。
pub(crate) fn head_start(entry: &Value) -> Option<Id> {
    match entry.get("head") {
        Some(Value::String(text)) if text == "self" => entry.get("id").and_then(Value::as_i64),
        Some(value) => value.as_i64(),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_latest_edit_for_a_target_wins() {
        let first = json!({ "id": 10, "edits": [{ "action": "omit", "target": 5 }] });
        let second =
            json!({ "id": 11, "edits": [{ "action": "replace", "target": 5, "messages": [] }] });
        let table = effective_edits([(10, &first), (11, &second)]);
        let (by, edit) = table.get(&5).expect("target 5 has an edit");
        assert_eq!(*by, 11, "决定它的是后一条 entry");
        assert_eq!(edit["action"], json!("replace"));
    }

    #[test]
    fn head_start_reads_self_and_numbers() {
        assert_eq!(head_start(&json!({ "id": 7, "head": "self" })), Some(7));
        assert_eq!(head_start(&json!({ "id": 7, "head": 3 })), Some(3));
        assert_eq!(head_start(&json!({ "id": 7 })), None);
    }
}
