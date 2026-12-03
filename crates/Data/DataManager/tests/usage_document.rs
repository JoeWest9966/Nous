//! 票 #152（D3）的读侧判据：`/v1/stats/{usage,cost,conversations}` 的读数与会话的
//! `pi.usage` 文档**同源**（spec §8.6：花费的真相在文档域，端点只是投影）。
//!
//! 文档由 fixture 用内核的真账本原语（`changed_value`）写，并在产生它的 entry 同一个
//! `commit_seq` 上 —— 与运行时的提交纪律一致。

mod common;

use common::Db;
use data_data_manager::{GroupBy, UsageWindow};
use serde_json::{json, Value};

const T0: i64 = 1_700_000_000_000;

/// 直接读文档最后一份 base 的合计（`models` + `tools`）：判据的对账对象。
fn document_spend(db: &Db, conversation: i64) -> (i64, f64) {
    let conn = rusqlite::Connection::open(&db.path).unwrap();
    let text: String = conn
        .query_row(
            "SELECT content FROM document_revisions WHERE document_id = ?1 \
             ORDER BY seq DESC LIMIT 1",
            [7_000_000 + conversation],
            |row| row.get(0),
        )
        .unwrap();
    let value: Value = serde_json::from_str(&text).unwrap();
    let mut tokens = 0;
    let mut cost = 0.;
    for bucket in ["models", "tools"] {
        for usage in value[bucket].as_object().into_iter().flatten().map(|(_, u)| u) {
            tokens += usage["totalTokens"].as_i64().unwrap_or(0);
            cost += usage["cost"]["total"].as_f64().unwrap_or(0.);
        }
    }
    (tokens, cost)
}

fn as_i64(value: &Value) -> i64 {
    value.as_i64().or_else(|| value.as_f64().map(|n| n as i64)).unwrap_or(0)
}

fn as_f64(value: &Value) -> f64 {
    value.as_f64().or_else(|| value.as_i64().map(|n| n as f64)).unwrap_or(0.)
}

/// 判据（“`/v1` 用量端点读数与文档一致”）：两笔模型请求 + 一条工具结果，`usage` / `cost` /
/// `conversations` 三个读口的 tokens / cost 都必须等于文档的合计，`requests` 只数模型请求。
#[test]
fn d3_endpoint_readouts_match_the_usage_document() {
    let db = Db::new("doc-parity");
    db.conversation(10, None);
    db.conversation(11, None);
    db.assistant(1, 10, T0, "p", "m", 12, 3, false);
    db.assistant(2, 10, T0 + 1_000, "p", "m", 20, 4, true);
    db.tool_result(3, 10, T0 + 2_000, "read", 7, 0.5);
    db.assistant(4, 11, T0 + 3_000, "openai", "gpt-5", 5, 1, false);

    let (tokens, cost) = document_spend(&db, 10);
    assert_eq!((tokens, cost), (39, 7.5), "手算先钉住：12 + 20 + 7，3 + 4 + 0.5");
    // 全量读数 = 两份文档的合计（会话 10 的 39 / 7.5 + 会话 11 的 5 / 1）。
    let (tokens11, cost11) = document_spend(&db, 11);
    let (all_tokens, all_cost) = (tokens + tokens11, cost + cost11);

    let usage = data_data_manager::usage(&db.path, UsageWindow::default(), GroupBy::Conversation)
        .unwrap();
    assert_eq!(as_i64(&usage["totals"]["totalTokens"]), all_tokens);
    assert_eq!(as_f64(&usage["totals"]["costTotal"]), all_cost);
    assert_eq!(as_i64(&usage["totals"]["requests"]), 3, "只有模型请求进 requests");
    assert_eq!(as_i64(&usage["totals"]["errors"]), 1, "entry 上的 stopReason");
    // 按会话分桶：每行的 tokens 就是那份文档的合计，行和回到 totals。
    let conv_rows = usage["rows"].as_array().unwrap();
    let row10 = conv_rows.iter().find(|row| row["key"] == json!("10")).expect("会话 10 一行");
    assert_eq!(as_i64(&row10["totalTokens"]), tokens);
    assert_eq!(as_f64(&row10["costTotal"]), cost);
    let row_sum: i64 = conv_rows.iter().map(|row| as_i64(&row["totalTokens"])).sum();
    assert_eq!(row_sum, all_tokens, "rows 的和回到 totals");

    let cost_report = data_data_manager::cost(&db.path).unwrap();
    assert_eq!(as_i64(&cost_report["totals"]["tokens"]), all_tokens, "两会话 + 工具");
    assert_eq!(as_f64(&cost_report["totals"]["cost"]), all_cost);
    assert_eq!(as_i64(&cost_report["totals"]["entries"]), 3, "三次模型请求 = 三个 calls");
    // byModel 只有模型身份；工具的花费没有模型身份，不进 byModel。
    let models: Vec<&str> = cost_report["byModel"]
        .as_array()
        .unwrap()
        .iter()
        .map(|bucket| bucket["label"].as_str().unwrap())
        .collect();
    assert_eq!(models, vec!["p/m", "openai/gpt-5"], "按 tokens 降序");

    let conversations = data_data_manager::conversations(&db.path).unwrap();
    let conv10 = conversations["list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(10))
        .expect("会话 10 有一行（文档在，entry 也在）");
    assert_eq!(as_i64(&conv10["tokens"]), tokens);
    assert_eq!(as_i64(&conv10["cost"]), 7, "会话行的 cost 仍是整数（形状不变）");
}

/// 带 `group_by=model` 时工具的花费（无模型身份）归 `unknown`，于是行和总能回到 totals。
#[test]
fn d3_tool_spend_lands_under_unknown_when_grouping_by_model() {
    let db = Db::new("doc-tools-model");
    db.assistant(1, 10, T0, "p", "m", 5, 1, false);
    db.tool_result(2, 10, T0 + 1_000, "read", 3, 0.25);

    let report = data_data_manager::usage(&db.path, UsageWindow::default(), GroupBy::Model).unwrap();
    let rows = report["rows"].as_array().unwrap();
    let tokens: i64 = rows.iter().map(|row| as_i64(&row["totalTokens"])).sum();
    let cost: f64 = rows.iter().map(|row| as_f64(&row["costTotal"])).sum();
    assert_eq!(tokens, as_i64(&report["totals"]["totalTokens"]));
    assert_eq!(cost, as_f64(&report["totals"]["costTotal"]));
    let unknown = rows.iter().find(|row| row["key"] == json!("unknown")).expect("工具归 unknown");
    assert_eq!(as_i64(&unknown["totalTokens"]), 3);
    assert_eq!(as_i64(&unknown["requests"]), 0, "工具结果不是模型请求");
}

/// 窗口只切“提交时间”，切不掉文档里的值 —— 但选了窗口的读数必须等于**窗口内变更**的和，
/// 而不是整份文档的当前值（`rewind` 之后读旧点就是这种形状）。
#[test]
fn d3_window_slices_changes_not_the_document_total() {
    let db = Db::new("doc-window");
    db.assistant(1, 10, T0, "p", "m", 10, 1, false);
    db.assistant(2, 10, T0 + 5_000, "p", "m", 20, 2, false);

    let (tokens, _) = document_spend(&db, 10);
    assert_eq!(tokens, 30);

    let early = data_data_manager::usage(
        &db.path,
        UsageWindow { from: None, to: Some(T0 + 1) },
        GroupBy::Day,
    )
    .unwrap();
    assert_eq!(as_i64(&early["totals"]["totalTokens"]), 10, "窗口里只有第一笔");
    assert_eq!(as_i64(&early["totals"]["requests"]), 1);
}
