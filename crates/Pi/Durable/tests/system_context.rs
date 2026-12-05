//! #160 D 的判据：`pi.system` 与请求上下文（spec §7.4 / §2.1 / §2.2）。
//!
//! 两块各打一个红的原点：
//!
//! - **D（§7.4）**：`shown`（已提交 `pi.system` 重放）、实际发给模型的 system、以及这一轮
//!   要提交的段表必须**逐字同源**；顺序变化 / 同名覆盖 / 删除 / `instructions` 组合各测一次。
//!   `instructions` 是 agent 独占的保留 key，**在最后、带 tag、不吃扩展段 wrapper**。
//! - **D（§2.1）**：请求上下文除了 head / edits 之外还有四步（工具结果归位、缺结果补 error、
//!   排除 aborted/error/deferred、把 baseline 的 system 消息提到最前）；这里逐条钉住。

use pi_durable::session::system;
use pi_durable::tasks::generation;
use pi_durable::StorageWrite;
use serde_json::{json, Value};

// ── 造 entry ─────────────────────────────────────────────────────────────────

fn user(id: i64, text: &str) -> Value {
    json!({
        "id": id,
        "conversationId": 2,
        "kind": "pi.user",
        "model": [{ "role": "user", "content": [{ "type": "text", "text": text }] }],
    })
}

fn assistant(id: i64, stop: &str, content: Value) -> Value {
    json!({
        "id": id,
        "conversationId": 2,
        "kind": "pi.assistant",
        "model": [{ "role": "assistant", "content": content, "stopReason": stop, "timestamp": 7 }],
    })
}

fn call(id: &str, name: &str) -> Value {
    json!({ "type": "toolCall", "id": id, "name": name, "arguments": {} })
}

fn tool_result(id: &str, name: &str, text: &str) -> Value {
    json!({ "role": "toolResult", "toolCallId": id, "toolName": name, "content": [{ "type": "text", "text": text }], "isError": false })
}

fn tool_entry(id: i64, result: Value) -> Value {
    json!({ "id": id, "conversationId": 2, "kind": "pi.tool-result", "model": [result] })
}

fn roles(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string();
            match message.get("toolCallId").and_then(Value::as_str) {
                Some(id) => format!("{role}:{id}"),
                None => role,
            }
        })
        .collect()
}

// ── §2.1 步骤 7/8/9/10：请求上下文的裁剪与保留 ─────────────────────────────────

#[tokio::test]
async fn d160_tool_results_follow_their_call_in_call_order() {
    // 结果按**调用顺序**归位，不按落库顺序；中间夹着的 user 消息留在后面。
    let entries = vec![
        user(10, "run both"),
        assistant(11, "toolUse", json!([call("a", "read"), call("b", "write")])),
        user(12, "meanwhile"),
        tool_entry(13, tool_result("b", "write", "wrote")),
        tool_entry(14, tool_result("a", "read", "read")),
    ];
    let messages = generation::active_messages(&entries);
    assert_eq!(
        roles(&messages),
        vec!["user", "assistant", "toolResult:a", "toolResult:b", "user"],
        "结果紧跟调用、按 call 顺序：{messages:?}"
    );
    assert_eq!(
        messages[2].get("toolName").and_then(Value::as_str),
        Some("read"),
        "call 顺序里 a 是 read"
    );
}

#[tokio::test]
async fn d160_a_missing_result_is_synthesized_and_orphans_are_dropped() {
    let entries = vec![
        user(10, "go"),
        assistant(11, "toolUse", json!([call("a", "read"), call("b", "bash")])),
        // 只有 a 的结果；另有一条谁都没调过的孤儿结果。
        tool_entry(12, tool_result("a", "read", "ok")),
        tool_entry(13, tool_result("ghost", "bash", "orphan")),
        user(14, "next"),
    ];
    let messages = generation::active_messages(&entries);
    assert_eq!(
        roles(&messages),
        vec!["user", "assistant", "toolResult:a", "toolResult:b", "user"],
        "缺 b 的结果要补、孤儿要丢：{messages:?}"
    );
    let missing = &messages[3];
    assert_eq!(missing.get("toolCallId").and_then(Value::as_str), Some("b"));
    assert_eq!(missing.get("toolName").and_then(Value::as_str), Some("bash"));
    assert_eq!(missing["isError"], json!(true));
    assert_eq!(missing["details"], json!({ "reason": "missing_result" }));
    assert_eq!(
        missing["content"][0]["text"],
        json!("Tool result unavailable: history ends before this call completed."),
        "文案逐字照上游"
    );
    assert_eq!(missing["timestamp"], json!(7), "替身用 assistant 的时间戳");
}

#[tokio::test]
async fn d160_aborted_error_and_deferred_assistants_leave_future_requests() {
    let entries = vec![
        user(10, "one"),
        assistant(11, "aborted", json!([{ "type": "text", "text": "half" }])),
        assistant(12, "error", json!([])),
        assistant(13, "deferred", json!([])),
        assistant(14, "stop", json!([{ "type": "text", "text": "done" }])),
        user(15, "two"),
    ];
    let messages = generation::active_messages(&entries);
    assert_eq!(roles(&messages), vec!["user", "assistant", "user"]);
    assert_eq!(
        messages[1]["content"][0]["text"],
        json!("done"),
        "只有正常收尾的 assistant 留下"
    );
    // 被 replace 的 edit 里带这些 stop reason 也一样排除（spec §2.1 步骤 9 对 contributions 生效）。
    let mut edited = entries.clone();
    edited.push(json!({
        "id": 16, "conversationId": 2, "kind": "pi.user",
        "edits": [{ "target": 15, "action": "replace", "messages": [
            { "role": "assistant", "content": [{ "type": "text", "text": "x" }], "stopReason": "aborted" },
            { "role": "user", "content": [{ "type": "text", "text": "two" }] },
        ]}],
    }));
    assert_eq!(
        roles(&generation::active_messages(&edited)),
        vec!["user", "assistant", "user"]
    );
}

#[tokio::test]
async fn d160_the_baseline_system_message_leads_the_request() {
    // 一轮的输入先落库、baseline 的 `pi.system` 后写：只把第一条 system 提前。
    let entries = vec![
        user(10, "hi"),
        json!({
            "id": 11, "conversationId": 2, "kind": "pi.system",
            "model": [{ "role": "system", "content": "", "sections": { "preamble": "P" }, "timestamp": 0 }],
        }),
        assistant(12, "stop", json!([{ "type": "text", "text": "hello" }])),
        user(13, "again"),
    ];
    let messages = generation::active_messages(&entries);
    assert_eq!(
        roles(&messages),
        vec!["system", "user", "assistant", "user"],
        "baseline 提到最前：{messages:?}"
    );
    // 它后面再追加的 system 消息（delta）原地不动。
    let appended = vec![
        entries[0].clone(),
        entries[1].clone(),
        entries[2].clone(),
        entries[3].clone(),
        json!({
            "id": 14, "conversationId": 2, "kind": "pi.system",
            "model": [{ "role": "system", "content": "", "sections": { "cwd": "C" }, "timestamp": 0 }],
        }),
    ];
    assert_eq!(
        roles(&generation::active_messages(&appended)),
        vec!["system", "user", "assistant", "user", "system"],
        "只有第一条 system 能提前：{appended:?}"
    );
}

#[tokio::test]
async fn d160_a_system_message_behind_an_assistant_stays_where_it_was_committed() {
    // 第一条 system 出现在 assistant 之后、且不是 baseline（前面已经有过 system 消息）→ 不动。
    let entries = vec![
        user(10, "hi"),
        assistant(11, "stop", json!([{ "type": "text", "text": "hello" }])),
        json!({
            "id": 12, "conversationId": 2, "kind": "pi.note",
            "model": [{ "role": "system", "content": "handoff" }],
        }),
        user(13, "next"),
    ];
    let messages = generation::active_messages(&entries);
    assert_eq!(
        roles(&messages),
        vec!["user", "assistant", "system", "user"],
        "挪了会改变它对模型的意义：{messages:?}"
    );

    // head 标记之后的第一条 `pi.system` 就是 baseline（哪怕它前面有 assistant 历史）。
    let head = json!({
        "id": 20, "conversationId": 2, "kind": "pi.compaction", "head": 20,
        "model": [{ "role": "user", "content": [{ "type": "text", "text": "summary" }] }],
    });
    let entries = vec![
        user(10, "old"),
        assistant(11, "stop", json!([{ "type": "text", "text": "old answer" }])),
        head,
        json!({
            "id": 21, "conversationId": 2, "kind": "pi.system",
            "model": [{ "role": "system", "content": "", "sections": { "preamble": "P" }, "timestamp": 0 }],
        }),
        assistant(22, "stop", json!([{ "type": "text", "text": "after" }])),
        user(23, "again"),
    ];
    let messages = generation::active_messages(&entries);
    assert_eq!(
        roles(&messages),
        vec!["system", "user", "assistant", "user"],
        "head 之后的 baseline 提前，区间外的旧 entry 不出现：{messages:?}"
    );
}

// ── §7.4：段表的组合规则 ─────────────────────────────────────────────────────

#[test]
fn d160_desired_sections_follow_extension_order_and_replace_in_place() {
    let extension = vec![
        ("preamble".to_string(), "You review diffs.".to_string()),
        ("cwd".to_string(), "/repo".to_string()),
        // 后面的扩展同名覆盖前面的：**就地**换值，不挪到末尾。
        ("preamble".to_string(), "You review diffs carefully.".to_string()),
        ("skills".to_string(), "- alpha".to_string()),
    ];
    assert_eq!(
        system::desired_sections(&extension, None),
        vec![
            ("preamble".to_string(), "You review diffs carefully.".to_string()),
            ("cwd".to_string(), "/repo".to_string()),
            ("skills".to_string(), "- alpha".to_string()),
        ],
        "同名就地替换，顺序是数据"
    );
}

#[test]
fn d160_instructions_is_last_tagged_and_reserved() {
    let extension = vec![
        ("preamble".to_string(), "P".to_string()),
        ("cwd".to_string(), "C".to_string()),
        // 扩展想抢保留 key：注册表本来拒装，这里纵深防御 —— agent 的说了算。
        ("instructions".to_string(), "from an extension".to_string()),
    ];
    assert_eq!(
        system::desired_sections(&extension, Some("Be terse.")),
        vec![
            ("preamble".to_string(), "P".to_string()),
            ("cwd".to_string(), "C".to_string()),
            (
                "instructions".to_string(),
                "<instructions>\nBe terse.\n</instructions>".to_string(),
            ),
        ],
        "instructions 永远最后、带 tag、扩展段让位"
    );
    // 没设 = 段表里没有它（不是空段）。
    assert_eq!(
        system::desired_sections(&extension, None)
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        vec!["preamble", "cwd"]
    );
    // 显式空串 = 设了（段出现，tag 里空）—— 与上游 `instructions !== undefined` 同一条判据。
    assert_eq!(
        system::desired_sections(&[], Some("")),
        vec![(
            "instructions".to_string(),
            "<instructions>\n\n</instructions>".to_string()
        )]
    );
    assert_eq!(system::tagged("cwd", "/repo"), "<cwd>\n/repo\n</cwd>");
}

/// 逐轮改段表：新增 → 改值 → 同名覆盖 → 删一段 → 重排 → instructions 加/去。
/// 每一轮都要求「已提交 `pi.system` 重放 == 期望段表」（这就是 `shown` 与实际发出的同源）。
#[test]
fn d160_every_round_commits_exactly_the_desired_sections() {
    let mut entries: Vec<Value> = Vec::new();
    let mut next_id = 100;
    let rounds: Vec<Vec<(String, String)>> = vec![
        // 第一轮：扩展 preamble + cwd，instructions 最后。
        system::desired_sections(
            &[
                ("preamble".to_string(), "P1".to_string()),
                ("cwd".to_string(), "C1".to_string()),
            ],
            Some("Be terse."),
        ),
        // 只改一个值：最小补丁。
        system::desired_sections(
            &[
                ("preamble".to_string(), "P1".to_string()),
                ("cwd".to_string(), "C2".to_string()),
            ],
            Some("Be terse."),
        ),
        // 同名覆盖（后一个扩展赢）+ 新增 skills。
        system::desired_sections(
            &[
                ("preamble".to_string(), "P2".to_string()),
                ("cwd".to_string(), "C2".to_string()),
                ("skills".to_string(), "- alpha".to_string()),
            ],
            Some("Be terse."),
        ),
        // 删一段（cwd 没了）。
        system::desired_sections(
            &[
                ("preamble".to_string(), "P2".to_string()),
                ("skills".to_string(), "- alpha".to_string()),
            ],
            Some("Be terse."),
        ),
        // 重排（skills 在 preamble 前）：两条（先全删再按序全加）。
        system::desired_sections(
            &[
                ("skills".to_string(), "- alpha".to_string()),
                ("preamble".to_string(), "P2".to_string()),
            ],
            Some("Be terse."),
        ),
        // instructions 去掉。
        system::desired_sections(
            &[
                ("skills".to_string(), "- alpha".to_string()),
                ("preamble".to_string(), "P2".to_string()),
            ],
            None,
        ),
    ];
    for (round, desired) in rounds.iter().enumerate() {
        let shown = system::replay_sections(&entries);
        let writes = system::writes(2, next_id, &shown, desired, "extensions");
        for write in &writes {
            let StorageWrite::Entry(record) = write else {
                panic!("段增量只写 entry");
            };
            next_id += 1;
            entries.push(record.clone());
        }
        assert_eq!(
            system::replay_sections(&entries),
            *desired,
            "第 {round} 轮：已提交的 pi.system 重放必须等于期望段表（写了 {} 条）",
            writes.len()
        );
        assert_eq!(
            system::replay_text(&entries),
            model_system_text(desired),
            "第 {round} 轮：`?system=1` 的文本与模型实际看到的 system 逐字相同"
        );
    }
}

/// 模型实际看到的 system 文本：走 pi-ai 的折叠（与 provider 同一条路）。
fn model_system_text(desired: &[(String, String)]) -> String {
    let pairs: Vec<(&str, Option<&str>)> = desired
        .iter()
        .map(|(key, text)| (key.as_str(), Some(text.as_str())))
        .collect();
    let context = pi_ai::types::Context {
        messages: vec![pi_ai::types::Message::System(Box::new(
            pi_ai::transform::system::section_patch(&pairs, 0),
        ))],
        ..Default::default()
    };
    pi_ai::transform::system::prepare(&context).system_text()
}

/// fork / 重开：同一批段值换个会话与 id 重写一遍，重放与模型文本都不漂。
#[test]
fn d160_replay_does_not_drift_after_a_fork_rewrite() {
    let mut entries: Vec<Value> = Vec::new();
    let first = system::desired_sections(
        &[("preamble".to_string(), "P".to_string())],
        Some("Be terse."),
    );
    let writes = system::writes(2, 100, &[], &first, "extensions");
    for write in &writes {
        let StorageWrite::Entry(record) = write else { panic!() };
        entries.push(record.clone());
    }
    let second = system::desired_sections(
        &[
            ("preamble".to_string(), "P2".to_string()),
            ("cwd".to_string(), "C".to_string()),
        ],
        Some("Be brief."),
    );
    let writes = system::writes(2, 101, &system::replay_sections(&entries), &second, "extensions");
    for write in &writes {
        let StorageWrite::Entry(record) = write else { panic!() };
        entries.push(record.clone());
    }

    // fork = 同样的值写进另一个会话、另一段 id（`fork` 只搬 entry，不重算段）。
    let mut forked: Vec<Value> = Vec::new();
    for (offset, entry) in entries.iter().enumerate() {
        let patch = system::entry_patch(entry);
        let record = system::record(99, 500 + offset as i64, &patch, "extensions");
        forked.push(record);
    }
    assert_eq!(
        system::replay_sections(&forked),
        system::replay_sections(&entries)
    );
    assert_eq!(system::replay_text(&forked), system::replay_text(&entries));
    assert_eq!(
        system::replay_sections(&forked),
        second,
        "fork 之后生效段表不漂"
    );
    assert_eq!(system::replay_text(&forked), model_system_text(&second));

    // 重开（同一批 entry 再重放一次）也是幂等的。
    assert_eq!(system::replay_sections(&forked), system::replay_sections(&forked.clone()));
}
