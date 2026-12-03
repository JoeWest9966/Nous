//! `pi.usage` 文档的读侧投影（#152 / D3，spec §8.6）。
//!
//! DataManager 不再从 entry 记用量真相：花费住在**每会话一份**的 `pi.usage` 文档里
//! （`{models: {provider/modelId: Usage}, tools: {toolName: Usage}}`）。本模块把文档摊成
//! 「每次变更各记了多少」，供 `/v1/stats/{usage,cost,conversations}` 归桶。
//!
//! ## 为什么能靠修订链摊出明细
//!
//! `pi.usage` 每次变更都写**整份 base**（spec §8.6 `checkpoint: complete base on every change`），
//! 所以相邻两份 base 的差就是那次变更记了多少 —— 不必另存一张明细表（票面约束：不建表）。
//!
//! **时间归属**：一条变更落在它那条 base 所在的提交；该提交的时间戳取同提交 entry 的
//! `model[].timestamp` 最小值（内核零直接时钟，时间只住在 entry 里）。提交里没有带时间戳的
//! entry（只有文档 / 任务写入的提交，例如压缩摘要的分类提交）→ 时间不可归属：**不进任何桶、
//! 也不进 totals**（`wire.md` 的 `/v1/stats/usage` 规矩不变：没有时间戳就不用猜时间）。
//!
//! 口径是「文档给值、时间给归属」：tokens / cost 的真相在文档，窗口与按天按小时仍按提交时间。

use std::collections::HashMap;

use pi_chord::sqlite::{SqliteExecutor, SqliteValue};
use pi_durable::diff_values;
use serde_json::{Map, Value};

use crate::util;
use crate::Result;

/// `pi.usage` 的文档 kind。
pub const USAGE_KIND: &str = "pi.usage";

/// 一份 `pi.usage` 文档：会话 + 它的 base 修订链（`(seq, 值)` 升序）。
pub struct UsageDoc {
    pub conversation: i64,
    bases: Vec<(i64, Value)>,
}

impl UsageDoc {
    /// 当前值（最后一条 base；空链 = 还没记过花费）。
    pub fn current(&self) -> &Value {
        self.bases.last().map(|(_, value)| value).unwrap_or(&Value::Null)
    }
}

/// 一次变更：一条 base 相对前一份的差值 + 它的提交时间（总是可归属的那一批）。
pub struct UsageChange {
    /// 该提交的时间戳（epoch ms）。
    pub at: i64,
    /// 差值，形状与整份值相同：`{models: {...}, tools: {...}}`。
    pub value: Value,
}

/// 读全部在世 `pi.usage` 文档（含 base 修订链）。
pub fn load_docs(db: &dyn SqliteExecutor) -> Result<Vec<UsageDoc>> {
    let rows = util::all(
        db,
        "SELECT id, kind, record FROM documents WHERE retired_at IS NULL ORDER BY id",
    )?;
    let mut docs = Vec::new();
    for row in &rows {
        if util::unquote(util::col_str(row, "kind").as_str()) != USAGE_KIND {
            continue;
        }
        let Some(text) = row.get("record").and_then(SqliteValue::as_str) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let conversation = record
            .get("scope")
            .and_then(|scope| scope.get("conversationId"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if conversation == 0 {
            continue;
        }
        let document_id = util::col_i64(row, "id");
        docs.push(UsageDoc {
            conversation,
            bases: load_bases(db, document_id)?,
        });
    }
    Ok(docs)
}

/// 一份文档的 base 修订链（升序）。坏 JSON 的修订跳过（不让一条坏行毁掉整屏）。
fn load_bases(db: &dyn SqliteExecutor, document_id: i64) -> Result<Vec<(i64, Value)>> {
    let sql = format!(
        "SELECT seq, content FROM document_revisions \
         WHERE document_id = {document_id} AND kind = 'base' ORDER BY seq"
    );
    let rows = util::all(db, &sql)?;
    let mut bases = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(text) = row.get("content").and_then(SqliteValue::as_str) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        bases.push((util::col_i64(row, "seq"), value));
    }
    Ok(bases)
}

/// 一趟扫 `entries` 能得到的全部读侧信息：**时间归属 + 错误结局**共用这一趟。
///
/// 两份投影都只要这两个数，各扫一遍就要把每条 entry 的 JSON 解析两遍（190 会话 / 1710 entry
/// 的全量 day 聚合实测就卡在这里）；所以收敛成一个入口。
pub struct EntryScan {
    /// `commit_seq` → 该提交里 entry 的最早时间戳（变更的时间归属）。
    pub times: HashMap<i64, i64>,
    /// 有错误结局的 assistant entry：`(时间戳, provider/modelId, conversationId)`。
    /// 文档不记请求结局，所以 `errors` 仍从这里数（`wire.md`）。
    pub errors: Vec<(i64, String, String)>,
}

/// 扫一遍 `entries`：每条只解析一次 JSON。
///
/// 一条 entry 一条提交（内核的提交盖章），所以提交时间取同一 `commit_seq` 里的**最小**时间戳。
pub fn scan_entries(db: &dyn SqliteExecutor) -> Result<EntryScan> {
    let rows = util::all(db, "SELECT commit_seq, conversation_id, record FROM entries")?;
    let mut times: HashMap<i64, i64> = HashMap::new();
    let mut errors = Vec::new();
    for row in &rows {
        let Some(text) = row.get("record").and_then(SqliteValue::as_str) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let Some(message) = record
            .get("model")
            .and_then(Value::as_array)
            .and_then(|messages| messages.first())
        else {
            continue;
        };
        let at = message.get("timestamp").and_then(Value::as_i64).unwrap_or(0);
        if at == 0 {
            continue;
        }
        let seq = util::col_i64(row, "commit_seq");
        times
            .entry(seq)
            .and_modify(|best| *best = (*best).min(at))
            .or_insert(at);
        // errors 的口径与 #62 相同：assistant entry 的 `stopReason == "error"`。
        if record.get("kind").and_then(Value::as_str) == Some("pi.assistant")
            && message.get("stopReason").and_then(Value::as_str) == Some("error")
        {
            let model = message
                .get("provider")
                .and_then(Value::as_str)
                .zip(message.get("modelId").and_then(Value::as_str))
                .map(|(provider, model_id)| format!("{provider}/{model_id}"))
                .unwrap_or_else(|| "unknown".to_string());
            let conversation = row
                .get("conversation_id")
                .and_then(SqliteValue::as_i64)
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            errors.push((at, model, conversation));
        }
    }
    Ok(EntryScan { times, errors })
}

/// 把一份文档摊成变更序列（每次变更 = 相邻两份 base 的差值）。
///
/// 时间不可归属（提交里没有带时间戳的 entry）的变更**不产出**：窗口过滤与按天归桶都指不上它，
/// 算进 totals 又会让 `rows` 的和回不到 totals。口径写在模块头与 `wire.md`。
pub fn changes(doc: &UsageDoc, times: &HashMap<i64, i64>) -> Vec<UsageChange> {
    let mut out = Vec::new();
    let mut previous: Option<&Value> = None;
    for (seq, value) in &doc.bases {
        let delta = diff_values(previous, value);
        previous = Some(value);
        if delta.is_null() {
            continue;
        }
        let Some(at) = times.get(seq).copied() else {
            continue;
        };
        out.push(UsageChange { at, value: delta });
    }
    out
}

/// 差值里某个桶（`models` / `tools`）的只读视图。
pub fn bucket_of(delta: &Value, field: &str) -> Map<String, Value> {
    delta
        .get(field)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// 一个 usage 值的关键计数（`input` / `output` / `cacheRead` / `cacheWrite` / `reasoning` /
/// `totalTokens` / `cost.total`）。缺席一律 0。
#[derive(Default)]
pub struct UsageParts {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
    pub tokens: i64,
    pub cost: f64,
}

impl UsageParts {
    fn add(&mut self, other: &UsageParts) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.reasoning += other.reasoning;
        self.tokens += other.tokens;
        self.cost += other.cost;
    }
}

pub fn parts(usage: &Value) -> UsageParts {
    let number = |key: &str| -> i64 {
        usage.get(key).and_then(Value::as_i64).unwrap_or(0)
    };
    UsageParts {
        input: number("input"),
        output: number("output"),
        cache_read: number("cacheRead"),
        cache_write: number("cacheWrite"),
        reasoning: number("reasoning"),
        tokens: number("totalTokens"),
        cost: usage
            .get("cost")
            .and_then(Value::as_object)
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64)
            .unwrap_or(0.),
    }
}

/// 一份 `pi.usage` 整份值的合计（`models` + `tools`）：会话行 / 合计行用它。
pub fn spend(value: &Value) -> UsageParts {
    let mut sum = UsageParts::default();
    for field in ["models", "tools"] {
        for usage in bucket_of(value, field).values() {
            sum.add(&parts(usage));
        }
    }
    sum
}

/// 一个时间戳过不过窗口（`[from, to)` 闭开区间；from 命中、to 不命中）。
pub fn in_window(at: i64, from: Option<i64>, to: Option<i64>) -> bool {
    from.map(|bound| at >= bound).unwrap_or(true) && to.map(|bound| at < bound).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn usage_value(input: i64, output: i64, total: i64, cost: f64) -> Value {
        json!({
            "input": input, "output": output,
            "cacheRead": 0, "cacheWrite": 0, "totalTokens": total,
            "cost": { "total": cost },
        })
    }

    fn usage_doc(bases: Vec<(i64, Value)>) -> UsageDoc {
        UsageDoc { conversation: 1, bases }
    }

    #[test]
    fn empty_delta_is_skipped_and_unattributable_changes_are_dropped() {
        let doc = usage_doc(vec![
            (1, json!({ "models": { "p/m": usage_value(1, 1, 2, 0.) } })),
            (2, json!({ "models": { "p/m": usage_value(1, 1, 2, 0.) } })),
            (3, json!({ "models": { "p/m": usage_value(2, 2, 4, 1.) } })),
        ]);
        let times = HashMap::from([(1, 100)]);
        let changes = changes(&doc, &times);
        assert_eq!(changes.len(), 1, "没变化的 base 不算；无时间的变更也丢掉");
        assert_eq!(changes[0].at, 100);
        assert_eq!(changes[0].value["models"]["p/m"]["totalTokens"], json!(2));
    }

    #[test]
    fn window_rules_match_the_closed_open_interval() {
        assert!(in_window(5, Some(5), Some(10)));
        assert!(!in_window(10, Some(5), Some(10)), "to 不命中");
        assert!(!in_window(4, Some(5), None), "from 不命中");
        assert!(in_window(0, None, None), "无窗口：全量");
    }

    #[test]
    fn spend_sums_models_and_tools_of_the_current_value() {
        let value = json!({
            "models": { "p/m": usage_value(1, 1, 2, 0.5) },
            "tools": { "read": usage_value(3, 0, 3, 0.25) },
        });
        let sum = spend(&value);
        assert_eq!(sum.tokens, 5);
        assert_eq!(sum.cost, 0.75);
    }
}
