//! `pi.usage` 的语义（上游 spec §8.6）：一条会话自己的花费账本。
//!
//! ## 形状（字段名照上游 camelCase）
//!
//! ```json
//! { "models": { "provider/modelId": Usage }, "tools": { "toolName": Usage } }
//! ```
//!
//! `models` 收 assistant entry 与压缩摘要（后者没有 entry）的 `usage`，按 `provider/modelId`
//! 归桶；`tools` 收工具结果（含嵌套调用）的 `usage`，按工具名归桶（工具的花费没有模型身份）。
//!
//! ## 为什么这一层不引 `nous_ai_types::Usage`
//!
//! 库里的 `usage` 比类型宽（provider 可能多给 `imageOutput` 之类），把它解成定长结构再写回
//! 会**静默丢掉**没见过的计数器。这个账本是累加器，不是强类型领域对象 —— 所以按原样 JSON
//! 逐键数值相加（对象递归，非数字键跳过）。这正是上游 `usage.ts` 的 `addUsage`：把每个计数器
//! 加到 total 上，可选计数器**任一侧报了**就要留。
//!
//! ## 文档设置
//!
//! `history: "rewindable"` · `fork: "initial"`：fork 时子会话从零起算（spec §8.6「A fork starts
//! at zero」），`rewindable` 让「用量随文档回到该点」这条判据能用 as-of 读验证（见
//! `docs/decisions.md` 2026-12-14 D3 那条，含与 §8.6 `latest` 的偏离和反悔点）。
//! 每次变更写**整份 base**（spec §8.6 `checkpointWhen: () => true`）。

use serde_json::{json, Value};

use crate::{DocumentContent, DocumentPoint, Id, Storage, StorageWrite, StoredDocument};

/// `pi.usage` 的文档 kind。
pub const USAGE_KIND: &str = "pi.usage";

/// 一份 `pi.usage` 的初始值（上游 `initial: () => ({ models: {}, tools: {} })`）。
pub fn initial() -> Value {
    json!({ "models": {}, "tools": {} })
}

/// `pi.usage` 的文档记录，给 `DocumentCreate` 用。
pub fn usage_record(id: Id, conversation: Id) -> Value {
    json!({
        "id": id,
        "kind": USAGE_KIND,
        "scope": { "kind": "conversation", "conversationId": conversation },
        "history": "rewindable",
        "fork": "initial",
    })
}

/// 往哪个桶记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageBucket {
    /// assistant entry / 压缩摘要：按 `provider/modelId`。
    Models,
    /// 工具结果 / 嵌套调用：按工具名。
    Tools,
}

impl UsageBucket {
    fn field(self) -> &'static str {
        match self {
            UsageBucket::Models => "models",
            UsageBucket::Tools => "tools",
        }
    }
}

/// 一条待记入 `pi.usage` 的花费。
#[derive(Debug, Clone, PartialEq)]
pub struct UsageContribution {
    pub bucket: UsageBucket,
    pub key: String,
    /// 一次请求 / 一个工具结果的 `usage`（原样 JSON，`serde_json::to_value` 的产物）。
    pub usage: Value,
}

impl UsageContribution {
    /// assistant entry / 压缩摘要的花费（`provider/modelId`）。
    pub fn model(key: impl Into<String>, usage: Value) -> Self {
        Self { bucket: UsageBucket::Models, key: key.into(), usage }
    }

    /// 工具结果的花费（工具名）。
    pub fn tool(name: impl Into<String>, usage: Value) -> Self {
        Self { bucket: UsageBucket::Tools, key: name.into(), usage }
    }
}

/// 把 `addition` 的每个计数器加到 `total` 上（对象递归 = `cost`；数字相加 = 各 token 计数器）。
///
/// `total` 缺某个键时直接取 `addition` 的值（所以可选计数器任一侧报了都留）；非数字、非对象
/// 的键（理论上没有）跳过。这是累加器的全部规则。
fn add_value(total: &mut Value, addition: &Value) {
    let Some(add_object) = addition.as_object() else { return };
    let Some(total_object) = total.as_object_mut() else {
        *total = addition.clone();
        return;
    };
    for (key, add) in add_object {
        match add {
            Value::Number(_) => match total_object.get_mut(key) {
                Some(Value::Number(existing)) => {
                    let sum = existing.as_f64().unwrap_or(0.) + add.as_f64().unwrap_or(0.);
                    *existing = number(sum);
                }
                Some(slot) => *slot = add.clone(),
                None => {
                    total_object.insert(key.clone(), add.clone());
                }
            },
            Value::Object(_) => {
                let slot = total_object.entry(key.clone()).or_insert_with(|| json!({}));
                if !slot.is_object() {
                    *slot = json!({});
                }
                add_value(slot, add);
            }
            _ => {}
        }
    }
}

/// 数字相加后落成 JSON：整数仍是整数（token 计数器），有小数才是小数（cost）。
/// 同上，但要的是 `Number` 本身（写回 `Value::Number` 的槽位时用）。
fn number(value: f64) -> serde_json::Number {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        return serde_json::Number::from(value as i64);
    }
    serde_json::Number::from_f64(value).unwrap_or_else(|| serde_json::Number::from(0))
}

/// 从当前文档值（可能缺席）出发，把一批花费累加进去，返回新的整份值。
pub fn changed_value(current: Option<&Value>, contributions: &[UsageContribution]) -> Value {
    let mut value = match current {
        Some(value) if value.is_object() => value.clone(),
        _ => initial(),
    };
    for contribution in contributions {
        let field = contribution.bucket.field();
        if !value.get(field).is_some_and(Value::is_object) {
            value[field] = json!({});
        }
        let bucket = value.get_mut(field).and_then(Value::as_object_mut).expect("just ensured object");
        match bucket.get_mut(&contribution.key) {
            Some(total) => add_value(total, &contribution.usage),
            None => {
                bucket.insert(contribution.key.clone(), contribution.usage.clone());
            }
        }
    }
    value
}

/// 把一批花费记进会话的 `pi.usage`，产出一条与本次提交同批的写。
///
/// `snapshot` 是当前在世文档（`None` = 还没建过，用 `new_id` 造一份初始 base）。
pub fn usage_write(
    conversation: Id,
    new_id: Id,
    snapshot: Option<&StoredDocument>,
    contributions: &[UsageContribution],
) -> StorageWrite {
    let value = changed_value(snapshot.map(|document| &document.value), contributions);
    match snapshot {
        Some(document) => {
            let id = document
                .record
                .get("id")
                .and_then(Value::as_i64)
                .unwrap_or(new_id);
            StorageWrite::DocumentChange {
                id,
                content: DocumentContent::Base { version: document.version + 1, value },
            }
        }
        None => StorageWrite::DocumentCreate {
            id: new_id,
            record: usage_record(new_id, conversation),
            content: DocumentContent::Base { version: 1, value },
        },
    }
}

/// 在**同一把存储锁里**找到（或铸出）会话的 `pi.usage`，把一批花费记进去，返回写。
///
/// `TaskRuntime::record_usage` 与建会话 / fork 都走这里：文档缺席就先 mint 一个 id（与即将提交
/// 的同批写共用 `Storage` 的 id 分配器）。单会话单写者（本库一贯前提），所以读到的快照到提交
/// 之间没有第二个 usage 写者。
pub fn storage_usage_writes(
    storage: &mut Storage,
    conversation: Id,
    contributions: &[UsageContribution],
) -> crate::Result<Vec<StorageWrite>> {
    if contributions.is_empty() {
        return Ok(Vec::new());
    }
    let address = json!({
        "kind": USAGE_KIND,
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let found = storage.find_document(&address, DocumentPoint::Current)?;
    let (id, snapshot) = match found {
        Some(record) => {
            let id = record
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| crate::StorageError::Shape("pi.usage document has no id".to_string()))?;
            let document = storage.materialize(id, DocumentPoint::Current)?;
            (id, document)
        }
        None => (storage.mint_id()?, None),
    };
    // 一笔全零 / 与当前值完全相同的记法不写：没有花费就没有要记的账。留着它会往修订链里
    // 塞一条「什么都没变」的 base，读侧还得再滤一遍（真实场景：provider 报全零 usage 的重试）。
    let value = changed_value(snapshot.as_ref().map(|document| &document.value), contributions);
    if snapshot.as_ref().map(|document| &document.value) == Some(&value) {
        return Ok(Vec::new());
    }
    Ok(vec![usage_write(conversation, id, snapshot.as_ref(), contributions)])
}

/// assistant entry 那条消息的 `usage` 归到哪个键：`provider/modelId`。
///
/// 缺 provider / modelId（理论上没有：assistant entry 的消息恒带模型身份）→ 不记账，
/// 返回 `None`。调用方据此跳过（上游同一条：没模型身份就无从归桶）。
pub fn model_key(message: &Value) -> Option<String> {
    let provider = message.get("provider").and_then(Value::as_str)?;
    let model = message.get("modelId").or_else(|| message.get("model"))?.as_str()?;
    Some(format!("{provider}/{model}"))
}

/// 相邻两份 base 的差值（`next - prev`，同 `add_value` 的算术：数字相减、对象递归）。
///
/// 读侧用它把一条文档的修订链摊成「每次变更各记了多少」：DataManager 按天 / 小时归桶
/// 靠它（§8.6 `checkpoint: complete base on every change` 使这份 diff 足够）。`prev`
/// 缺席（链的起点）按空初始值算。负数（库被写坏）钳到 0，不把损坏变成负账单。
///
/// 相减后的清理（[`prune_unchanged`]）：**`prev` 里就有、这回减完是零**的桶条直接丢掉
/// （其它模型 / 工具在整份 base 里没变，留着会让读侧把「这次没花这家的钱」记成一次请求）；
/// `prev` 里**没有**的键即使全零也留着 —— 它是一个新出现的桶，也就是一次真的请求 / 一次真的
/// 工具结果（provider 报全零计数的响应也存在）。这是 [`crate::usage_ledger`] 头里说的那个
/// 「报全零与没有这条不可区分」的代价的收窄：第一次出现永远算数，之后的零不重复算。
pub fn diff_values(prev: Option<&Value>, next: &Value) -> Value {
    let mut result = match next {
        Value::Object(_) => next.clone(),
        _ => return Value::Null,
    };
    subtract_into(&mut result, prev);
    prune_unchanged(prev, &mut result);
    result
}

/// 把 `prev` 里已有、这回减完全零的桶条删掉（见 [`diff_values`]）。
fn prune_unchanged(prev: Option<&Value>, value: &mut Value) {
    let Some(object) = value.as_object_mut() else { return };
    for field in ["models", "tools"] {
        let previous = prev
            .and_then(|prev| prev.get(field))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(bucket) = object.get_mut(field).and_then(Value::as_object_mut) {
            bucket.retain(|key, usage| !previous.contains_key(key) || !is_zero(usage));
        }
    }
}

/// 一个 usage 值是不是全零（数字叶子全是 0；对象递归）。
fn is_zero(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().unwrap_or(0.) == 0.,
        Value::Object(object) => object.values().all(is_zero),
        Value::Array(items) => items.iter().all(is_zero),
        Value::Null => true,
        Value::String(_) | Value::Bool(_) => false,
    }
}

/// 从 `value` 里减去 `subtrahend`（对象递归；缺席的键不动）。
fn subtract_into(value: &mut Value, subtrahend: Option<&Value>) {
    let Some(subtrahend) = subtrahend else { return };
    let Some(sub) = subtrahend.as_object() else { return };
    let obj = match value {
        Value::Object(_) => value,
        _ => return,
    };
    let obj = obj.as_object_mut().expect("checked above");
    for (key, sub_value) in sub {
        match sub_value {
            Value::Number(_) => {
                if let Some(Value::Number(existing)) = obj.get_mut(key) {
                    let diff = existing.as_f64().unwrap_or(0.) - sub_value.as_f64().unwrap_or(0.);
                    *existing = number(diff.max(0.));
                }
            }
            Value::Object(_) => {
                let slot = obj.entry(key.clone()).or_insert_with(|| json!({}));
                if slot.is_object() {
                    subtract_into(slot, Some(sub_value));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: i64, output: i64, cost: f64) -> Value {
        json!({
            "input": input,
            "output": output,
            "cacheRead": 0,
            "cacheWrite": 0,
            "totalTokens": input + output,
            "cost": { "input": cost, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost },
        })
    }

    #[test]
    fn changed_value_starts_from_initial_and_accumulates_by_key() {
        let first = changed_value(None, &[UsageContribution::model("p/m", usage(10, 5, 1.0))]);
        assert_eq!(first["models"]["p/m"]["totalTokens"], json!(15));
        assert_eq!(first["tools"], json!({}));

        let second = changed_value(
            Some(&first),
            &[UsageContribution::model("p/m", usage(3, 2, 0.5))],
        );
        assert_eq!(second["models"]["p/m"]["input"], json!(13));
        assert_eq!(second["models"]["p/m"]["output"], json!(7));
        assert_eq!(second["models"]["p/m"]["totalTokens"], json!(20));
        // cost 是对象，递归相加。
        assert_eq!(second["models"]["p/m"]["cost"]["total"], json!(1.5));
    }

    #[test]
    fn tools_are_keyed_by_name_and_kept_separate_from_models() {
        let value = changed_value(
            None,
            &[UsageContribution::tool("read", usage(4, 1, 0.0))],
        );
        assert_eq!(value["tools"]["read"]["totalTokens"], json!(5));
        assert_eq!(value["models"], json!({}));
    }

    #[test]
    fn diff_drops_bucket_entries_that_did_not_change() {
        let prev = json!({
            "models": { "p/a": usage(10, 5, 1.0) },
            "tools": {},
        });
        let next = json!({
            "models": { "p/a": usage(10, 5, 1.0), "p/b": usage(3, 1, 0.5) },
            "tools": { "read": usage(2, 1, 0.0) },
        });
        let delta = diff_values(Some(&prev), &next);
        assert_eq!(delta["models"]["p/a"], json!(null), "没变的键要删掉，不是留零");
        assert_eq!(delta["models"]["p/b"]["totalTokens"], json!(4));
        assert_eq!(delta["tools"]["read"]["totalTokens"], json!(3));
        // 第一份 base 的差值 = 整份值。
        assert_eq!(diff_values(None, &next)["models"]["p/a"]["totalTokens"], json!(15));
    }

    #[test]
    fn diff_keeps_a_bucket_that_first_appears_with_all_zero_counters() {
        // 一次报全零计数的请求：prev 里没有这个键，所以它「第一次出现」—— 哪怕全是 0 也留着，
        // 否则这次请求在修订链上就凭空消失了。
        let prev = json!({
            "models": { "p/a": usage(10, 5, 1.0) },
            "tools": {},
        });
        let next = json!({
            "models": { "p/a": usage(10, 5, 1.0), "p/b": usage(0, 0, 0.0) },
            "tools": {},
        });
        let delta = diff_values(Some(&prev), &next);
        assert_eq!(delta["models"]["p/b"]["totalTokens"], json!(0), "新键留着，哪怕全零");
        assert_eq!(delta["models"]["p/a"], json!(null), "旧键没变就删");
    }

    #[test]
    fn optional_counters_appear_once_either_side_reports_them() {
        let without = json!({ "input": 1, "output": 1, "totalTokens": 2, "cost": { "total": 0.0 } });
        let with = json!({ "input": 1, "output": 1, "reasoning": 9, "totalTokens": 2, "cost": { "total": 0.0 } });
        let first = changed_value(None, &[UsageContribution::model("p/m", without)]);
        let second = changed_value(Some(&first), &[UsageContribution::model("p/m", with.clone())]);
        assert_eq!(second["models"]["p/m"]["reasoning"], json!(9));
        // 再累一次，reasoning 继续加。
        let third = changed_value(Some(&second), &[UsageContribution::model("p/m", with)]);
        assert_eq!(third["models"]["p/m"]["reasoning"], json!(18));
    }
}
