//! `GET /v1/stats/cost` 的读口：tokens / 钱，按天 / 小时 / 模型 / 会话四组桶（#152 / D3 起
//! 从 `pi.usage` 文档读，spec §8.6）。
//!
//! 六屏里的「账单」。和 `/v1/stats/usage` 的区别：usage 是**一个** `group_by`、四元组；
//! cost 是**四组一起**、每组带 `input/output/cacheRead`，外加 `byHour` 与那句 `note`。
//! 花费真相在每会话一份的 `pi.usage` 文档里，本文件只做投影：不建表、不写库。
//! 时间归属同 `doc_usage`（变更所在提交的时间戳）；`calls` = 模型请求数（文档修订链上
//! models 桶有内容的变更），工具的花费只进 tokens / cost 与分项，不进 calls。
//!
//! 面板原话必须带上（**cost 全 0 不代表免费**）：provider 不回 price 时 pi-durable 记 0，
//! `tokens` 才是真数。

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::doc_usage;
use crate::util;
use crate::Result;

const NOTE: &str =
    "cost 为 0 不代表免费：provider 没回 price 的时候 pi-durable 记 0，tokens 才是真数。";

/// 一个桶的累加器。
#[derive(Default)]
struct Bucket {
    tokens: i64,
    cost: f64,
    calls: i64,
    input: i64,
    output: i64,
    cache_read: i64,
}

impl Bucket {
    fn add(&mut self, parts: &doc_usage::UsageParts) {
        self.tokens += parts.tokens;
        self.cost += parts.cost;
        self.input += parts.input;
        self.output += parts.output;
        self.cache_read += parts.cache_read;
    }

    fn to_json(&self, label: &str) -> Value {
        json!({
            "label": label,
            "tokens": self.tokens,
            "cost": self.cost,
            "calls": self.calls,
            "input": self.input,
            "output": self.output,
            "cacheRead": self.cache_read,
        })
    }
}

/// 把一条花费记进一个桶；`request` = 它是不是一次模型请求（进 `calls`）。
fn record(bucket: &mut Bucket, parts: &doc_usage::UsageParts, request: bool) {
    bucket.add(parts);
    if request {
        bucket.calls += 1;
    }
}

/// 面板的 `day` / `hour` 标签：`MM-DD` 与 `MM-DD HHh`（UTC 日期 + 本地小时；面板同算法）。
fn day_label(epoch_ms: i64) -> String {
    let (_, month, day) = civil_from_days(epoch_ms.div_euclid(86_400_000));
    format!("{month:02}-{day:02}")
}

fn hour_label(epoch_ms: i64) -> String {
    let hour = epoch_ms.rem_euclid(86_400_000) / 3_600_000;
    format!("{} {:02}h", day_label(epoch_ms), hour)
}

/// Howard Hinnant 的 days_from_civil 逆运算（UTC，不引 chrono）。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}

/// `GET /v1/stats/cost`：四组桶 + totals + note。全部从 `pi.usage` 文档现算。
pub fn cost(durable_db: &Path) -> Result<Value> {
    let db = util::open_read_only(durable_db)?;
    let times = doc_usage::scan_entries(&db)?.times;
    let docs = doc_usage::load_docs(&db)?;

    let mut totals = Bucket::default();
    let mut total_cache_write = 0i64;
    let mut total_reasoning = 0i64;
    let mut by_day: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut by_hour: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut by_model: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut by_conv: BTreeMap<String, Bucket> = BTreeMap::new();

    for doc in &docs {
        // 会话桶的标签与 #62 一致（`#<id>`）：形状与读数都不变，只是值的来源换成文档。
        let conversation = format!("#{}", doc.conversation);
        for change in doc_usage::changes(doc, &times) {
            let at = change.at;
            // 一次模型请求 = `models` 桶的一条（按 `provider/modelId`），进 calls。
            for (key, usage) in doc_usage::bucket_of(&change.value, "models") {
                let parts = doc_usage::parts(&usage);
                total_cache_write += parts.cache_write;
                total_reasoning += parts.reasoning;
                record(&mut totals, &parts, true);
                record(by_day.entry(day_label(at)).or_default(), &parts, true);
                record(by_hour.entry(hour_label(at)).or_default(), &parts, true);
                record(by_model.entry(key).or_default(), &parts, true);
                record(by_conv.entry(conversation.clone()).or_default(), &parts, true);
            }
            // 工具结果 / 嵌套调用自报的花费：没有模型身份，只进 tokens / cost / 分项。
            for usage in doc_usage::bucket_of(&change.value, "tools").values() {
                let parts = doc_usage::parts(usage);
                total_cache_write += parts.cache_write;
                total_reasoning += parts.reasoning;
                record(&mut totals, &parts, false);
                record(by_day.entry(day_label(at)).or_default(), &parts, false);
                record(by_hour.entry(hour_label(at)).or_default(), &parts, false);
                record(by_conv.entry(conversation.clone()).or_default(), &parts, false);
            }
        }
    }

    let collect = |map: &BTreeMap<String, Bucket>| -> Vec<Value> {
        map.iter().map(|(label, bucket)| bucket.to_json(label)).collect()
    };
    let mut models = collect(&by_model);
    models.sort_by_key(|item| std::cmp::Reverse(item["tokens"].as_i64().unwrap_or(0)));
    let mut convs = collect(&by_conv);
    convs.sort_by_key(|item| std::cmp::Reverse(item["tokens"].as_i64().unwrap_or(0)));

    Ok(json!({
        "totals": {
            "entries": totals.calls,
            "tokens": totals.tokens,
            "input": totals.input,
            "output": totals.output,
            "cacheRead": totals.cache_read,
            "cacheWrite": total_cache_write,
            "reasoning": total_reasoning,
            "cost": totals.cost,
        },
        "byDay": collect(&by_day),
        "byHour": collect(&by_hour),
        "byModel": models,
        "byConv": convs,
        "note": NOTE,
    }))
}
