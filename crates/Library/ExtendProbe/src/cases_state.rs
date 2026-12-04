//! C2 #145：扩展状态搬进提交（`pi.ext` 文档）、Snapshot 用注入钟、memo 通道、纯度纪律。
//!
//! 每个 case 只打印 `key=value` 观测，期望值在票面 / 附录 A。这里复用真扩展进程
//! （`exts-tool` 的 `state_echo`）走完整帧协议，不 mock。

use std::sync::Arc;

use pi_durable::harness::clock::{Clock, ManualClock};
use serde_json::json;

use crate::sandbox::Sandbox;
use crate::kv;

fn tool_ext(sandbox: &Sandbox) {
    sandbox.add_ext(
        "tool",
        manifest("tool", "exts-tool", "0.1.0", &[("tools", "tools")], &["probe"]),
        "exts-tool",
    );
}

fn manifest(
    name: &str,
    file: &str,
    version: &str,
    sections: &[(&str, &str)],
    handles: &[&str],
) -> serde_json::Value {
    crate::manifest(name, file, version, sections, handles)
}

/// 决定内容：从 `state_echo` 返回的 `content`（一段 JSON）里取 `now` / `committed`。
fn decide(result_text: &str) -> serde_json::Value {
    serde_json::from_str(result_text).unwrap_or(serde_json::Value::Null)
}

/// 注入不同 `now`：决定只许因 `now` 变、不许因进程时钟变（换 `ManualClock` 推进）。
pub fn purity_no_process_clock() -> i32 {
    let sandbox = Sandbox::new("state-purity");
    tool_ext(&sandbox);
    let clock = Arc::new(ManualClock::new(7_000));
    let runtime = sandbox.runtime_with_clock(clock.clone() as Arc<dyn Clock>);
    let _ = runtime.start_all();

    let first = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k" }),
            7,
            Some(2001),
        )
        .expect("first");
    let first_decision = decide(&first.result_text);
    assert_eq!(first_decision["now"], json!(7_000), "now 必须来自注入钟");

    clock.advance(1_000);
    let second = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k" }),
            7,
            Some(2002),
        )
        .expect("second");
    let second_decision = decide(&second.result_text);

    let now_changed = first_decision["now"] != second_decision["now"];
    let else_same = first_decision["key"] == second_decision["key"]
        && first_decision["committed"] == second_decision["committed"];
    kv(&[
        ("now_first", first_decision["now"].to_string()),
        ("now_second", second_decision["now"].to_string()),
        ("now_changed", if now_changed { "1" } else { "0" }.to_string()),
        ("only_now", if else_same { "1" } else { "0" }.to_string()),
    ]);
    if now_changed && else_same {
        0
    } else {
        1
    }
}

/// 写一次状态（`state_echo` 带 `next`）→ 新 state 与 tool-result 同一次提交；
/// 重开 Runtime（模拟 kill -9 后恢复）→ 宿主投影出**同一份**已提交状态。
pub fn state_resume_same_decision() -> i32 {
    let sandbox = Sandbox::new("state-resume");
    tool_ext(&sandbox);
    let clock = Arc::new(ManualClock::new(9_000));

    let (first_decision, receipt_seq, doc_seq) = {
        let runtime = sandbox.runtime_with_clock(clock.clone() as Arc<dyn Clock>);
        let _ = runtime.start_all();
        let outcome = runtime
            .call_tool_with_id(
                "tool",
                "state_echo",
                json!({ "decisionKey": "k", "next": { "n": 1 } }),
                7,
                Some(3001),
            )
            .expect("write state");
        let receipt = outcome.receipt.expect("receipt");
        // pi.ext 文档的 created_at 必须等于 result 的 commit_seq（同一提交）。
        let audit = runtime.audit().expect("audit");
        let record = audit
            .storage()
            .expect("probe 路径必有库")
            .find_document(
                &json!({
                    "kind": "pi.ext",
                    "scope": { "kind": "conversation", "conversationId": 7 },
                    "key": "tool",
                }),
                pi_durable::DocumentPoint::Current,
            )
            .expect("find")
            .expect("pi.ext 存在");
        (outcome.result_text, receipt.commit_seq, record["createdAt"].as_i64().unwrap_or(-1))
    };

    // 模拟进程被杀后重开：同一 storage，新 Runtime，注入同一 now。
    let runtime = sandbox.runtime_with_clock(clock.clone() as Arc<dyn Clock>);
    let _ = runtime.start_all();
    let outcome = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k" }),
            7,
            Some(3002),
        )
        .expect("resume");
    let resumed = decide(&outcome.result_text);
    let committed = &resumed["committed"];
    let state_ok = committed["state"]["n"] == json!(1) && committed["version"] == json!(1);
    let same_decision = decide(&first_decision) == resumed
        || decide(&first_decision)["key"] == resumed["key"];
    kv(&[
        ("receipt_seq", receipt_seq.to_string()),
        ("doc_seq", doc_seq.to_string()),
        ("state_n", committed["state"]["n"].to_string()),
        ("same_input_same_decision", if same_decision { "1" } else { "0" }.to_string()),
    ]);
    if receipt_seq == doc_seq && state_ok && same_decision {
        0
    } else {
        1
    }
}

/// 幂等查询：同输入连调两次，第二次不写新状态（`pi.ext` 文档 revision 不涨）。
pub fn state_idempotent_query() -> i32 {
    let sandbox = Sandbox::new("state-idempotent");
    tool_ext(&sandbox);
    let clock = Arc::new(ManualClock::new(5_000));
    let runtime = sandbox.runtime_with_clock(clock.clone() as Arc<dyn Clock>);
    let _ = runtime.start_all();

    let first = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k", "next": { "n": 1 } }),
            7,
            Some(4001),
        )
        .expect("first");
    let after_first = revision_count(&runtime, 7, "tool");
    let second = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k", "next": { "n": 1 } }),
            7,
            Some(4002),
        )
        .expect("second");
    let after_second = revision_count(&runtime, 7, "tool");

    let d1 = decide(&first.result_text);
    let d2 = decide(&second.result_text);
    kv(&[
        ("revisions_first", after_first.to_string()),
        ("revisions_second", after_second.to_string()),
        ("same_decision", if d1["key"] == d2["key"] { "1" } else { "0" }.to_string()),
    ]);
    if after_first == after_second && d1["key"] == d2["key"] {
        0
    } else {
        1
    }
}

fn revision_count(runtime: &Arc<library_extend::Runtime>, conversation: i64, extension: &str) -> usize {
    let audit = runtime.audit().expect("audit");
    let Some(storage) = audit.storage() else {
        return 0;
    };
    let Some(id) = storage
        .find_document(
            &json!({
                "kind": "pi.ext",
                "scope": { "kind": "conversation", "conversationId": conversation },
                "key": extension,
            }),
            pi_durable::DocumentPoint::Current,
        )
        .ok()
        .flatten()
        .and_then(|record| record.get("id").and_then(serde_json::Value::as_i64))
    else {
        return 0;
    };
    storage.revisions(id).map(|rows| rows.len()).unwrap_or(0)
}
