//! `#156`：SSE 首帧（`snapshot`）的组装。**纯函数**：输入是 [`SnapshotView`] + 会话值，
//! 输出是一条 `RemoteEvent::Snapshot`。读库在 [`crate::source`]，这里只拼形状。
//!
//! ## 为什么不把这几样留在路由里
//!
//! `pendingSignals` 与 `context` 是**语义**（signal memo 的名字规则、reset / compaction 的
//! `head` 边界），不是 HTTP 细节。放进路由会让「哪条 entry 是 context 起点」变成一处没人
//! 单测的字符串判断。这里是判据的家。
//!
//! ## 快照与后续帧的关系
//!
//! 快照是**替换基线**，不是叠加：客户端拿到它就把本地状态整份换掉。信封上的 `seq` 是切点，
//! 之后帧的 `seq` 只会更大（不保证 +1，见 `nous_wire::Frame`）。

use nous_wire::{Generation, RemoteEvent};
use pi_durable::tasks::signals::{memo_consumed, memo_expired, parse_memo_name};
use serde_json::{json, Value};

use crate::error::{Result, SessionError};
use crate::source::{SessionSource, SnapshotView};

/// 首帧（或轮内 run 离场那一帧）+ 它对应的切点 `seq`（信封用）。
///
/// 快照的 `seq` 永远是**切点**：轮内补推的那帧也一样 —— 它是在那次提交发布之后、
/// 下一次提交之前读的，切点就是 run 离场那次提交。
pub(crate) struct SnapshotFrame {
    pub(crate) event: RemoteEvent,
    pub(crate) seq: Option<i64>,
}

/// 组一帧快照：会话值 + 同一切点的 [`SnapshotView`]。只负责 404 与「会话值怎么序列化」，
/// 形状在 [`event`]。
///
/// 调用方有两处：SSE 首帧（`routes`）与 run 离场补推（`observer`，`#170`）。
/// 后者在提交观察者的同步回调里调 —— 那里只读库（每次新开只读连接），不碰写路径。
pub(crate) fn frame(source: &dyn SessionSource, id: i64) -> Result<SnapshotFrame> {
    let session = source
        .sessions()?
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| SessionError::NotFound(format!("session {id} not found")))?;
    let session = serde_json::to_value(&session)
        .map_err(|error| SessionError::Internal(format!("serialize session: {error}")))?;
    let view = source.snapshot_view(id)?;
    let seq = view.seq;
    Ok(SnapshotFrame {
        event: event(session, view),
        seq,
    })
}

/// 组装首帧。
pub fn event(session: Value, view: SnapshotView) -> RemoteEvent {
    let generation = view
        .live
        .as_ref()
        .and_then(|live| live.get("generation"))
        .and_then(|generation| generation.get("message"))
        .map(|message| Generation {
            message: Some(message.clone()),
        });
    let context = context_boundary(&view.entries);
    let signals = pending_signals(&view.tasks);
    RemoteEvent::Snapshot {
        session: Some(session),
        generation,
        entries: view.entries,
        live: view.live,
        tasks: view.tasks,
        submissions: view.submissions,
        documents: view.documents,
        signals,
        context,
    }
}

/// 还没被消费 / 没过期的等待键。
///
/// 两条输入合起来才是全貌（spec §5.7）：
///
/// 1. `sleeping` 任务的 `state.signals[]` —— 它**正在等**哪些 `(signal, key)`，deadline 是
///    `state.until`；
/// 2. 任务 `memos` 里的 `pi.signal.<name>/<key>` —— 值**已经到了**（early signal），但任务
///    还没被唤醒消费。这类也要让客户端看得见，否则「人已经批了、界面还在等」。
///
/// 输出按 `taskId`、`key` 排序（不依赖 JSON 对象的键序）。
pub fn pending_signals(tasks: &[Value]) -> Vec<Value> {
    let mut signals = Vec::new();
    for task in tasks {
        let task_id = task.get("id").and_then(Value::as_i64);
        let state = task.get("state").cloned().unwrap_or(Value::Null);
        let deadline = state.get("until").and_then(Value::as_u64);
        // 1. 正在等的键。
        if let Some(waiting) = state.get("signals").and_then(Value::as_array) {
            for entry in waiting {
                let (Some(signal), Some(key)) = (
                    entry.get("signal").and_then(Value::as_str),
                    entry.get("key").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let mut value = json!({ "signal": signal, "key": key });
                if let Some(task_id) = task_id {
                    value["taskId"] = json!(task_id);
                }
                if let Some(deadline) = deadline {
                    value["deadline"] = json!(deadline);
                }
                value["arrived"] = json!(false);
                signals.push(value);
            }
        }
        // 2. 值已到、还没消费（`memos` 是任务 record 里唯一放 signal 值的地方）。
        let Some(memos) = task.get("memos").and_then(Value::as_object) else {
            continue;
        };
        for (name, memo) in memos {
            // 前缀与分隔规则只有 `tasks::signals` 一处（`SIGNAL_MEMO_PREFIX` /
            // `parse_memo_name`），不在这边再抄一份 `"pi.signal."`。
            let Some((signal, key)) = parse_memo_name(name) else {
                continue;
            };
            if memo_consumed(memo) || memo_expired(memo) {
                continue;
            }
            let mut value = json!({ "signal": signal, "key": key, "arrived": true });
            if let Some(task_id) = task_id {
                value["taskId"] = json!(task_id);
            }
            if let Some(version) = memo.get("version").and_then(Value::as_i64) {
                value["version"] = json!(version);
            }
            signals.push(value);
        }
    }
    signals.sort_by(|a, b| {
        let order = |value: &Value| {
            (
                value.get("taskId").and_then(Value::as_i64).unwrap_or_default(),
                value.get("signal").and_then(Value::as_str).unwrap_or_default().to_string(),
                value.get("key").and_then(Value::as_str).unwrap_or_default().to_string(),
            )
        };
        order(a).cmp(&order(b))
    });
    signals
}

/// 当前 context 的起点与边界。
///
/// `pi.reset`（`head: "self"`，可带 handoff 正文）与 `pi.compaction`（`head: firstKept`）
/// 是**唯二**会开新上下文的 entry（A4 / D2）。后出现的那个说了算；一个都没有 = 从第一条
/// entry 起（`startEntryId: null`）。
///
/// entries 是**新的在前**（`wire.md` 的顺序），所以取 id 最大的那个边界。
pub fn context_boundary(entries: &[Value]) -> Option<Value> {
    let boundary = entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.get("kind").and_then(Value::as_str),
                Some("pi.reset") | Some("pi.compaction")
            )
        })
        .max_by_key(|entry| entry.get("id").and_then(Value::as_i64).unwrap_or(i64::MIN))?;
    let entry_id = boundary.get("id").and_then(Value::as_i64);
    let kind = boundary.get("kind").and_then(Value::as_str)?;
    // `head` 是「这条 entry 的上下文从哪一条算起」：`"self"` = 自己，数字 = 那条 entry 的 id。
    // 注意渲染形状：`/v1/entries` 与快照的 entry 把库里的 `head` 叫 **`parent`**
    // （`storage/sessions.rs::entry_item`），所以两处都认。客户端只需要「起点在哪」。
    let head = boundary
        .get("head")
        .or_else(|| boundary.get("parent"))
        .cloned()
        .unwrap_or(Value::Null);
    let start = match &head {
        Value::Number(number) => number.as_i64(),
        _ => entry_id,
    };
    Some(json!({
        "startEntryId": start,
        "boundary": {
            "entryId": entry_id,
            "kind": kind,
            "head": head,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleeping_task() -> Value {
        json!({
            "id": 41,
            "state": { "status": "sleeping", "until": 1_700_000_000_000_i64,
                       "signals": [{ "signal": "app.answer", "key": "answer" }] },
            "memos": { "pi.signal.app.answer/answer": { "version": 1, "value": {"ok": true} } }
        })
    }

    #[test]
    fn pending_signals_show_waiting_and_early_arrivals_with_identity() {
        let signals = pending_signals(&[sleeping_task()]);
        assert_eq!(signals.len(), 2, "等的那个 + 已到的那个：{signals:?}");
        let waiting = signals.iter().find(|s| s["arrived"] == json!(false)).unwrap();
        assert_eq!(waiting["taskId"], json!(41));
        assert_eq!(waiting["signal"], json!("app.answer"));
        assert_eq!(waiting["key"], json!("answer"));
        assert_eq!(waiting["deadline"], json!(1_700_000_000_000_i64));
        let arrived = signals.iter().find(|s| s["arrived"] == json!(true)).unwrap();
        assert_eq!(arrived["version"], json!(1));
    }

    #[test]
    fn consumed_or_expired_signals_drop_out() {
        let mut task = sleeping_task();
        task["memos"]["pi.signal.app.answer/answer"] = json!({ "consumed": true });
        let signals = pending_signals(&[task]);
        assert_eq!(signals.len(), 1, "消费掉的值不该再出现：{signals:?}");

        // expired 走同一条（键名与前缀不再抄第二份）：
        let mut task = sleeping_task();
        task["memos"]["pi.signal.app.answer/answer"] = json!({ "expired": true });
        let signals = pending_signals(&[task]);
        assert_eq!(signals.len(), 1, "过期的值不该再出现：{signals:?}");
    }

    /// 硬违规判据（review-standards）：前缀与 `consumed` / `expired` 键名的单一来源。
    /// `parse_memo_name` 是 `memo_name` 的逆，且快照的过滤与 `tasks::signals` 的
    /// `is_consumed` / `is_expired` 对同一条记录给出同一个答案 —— 任何一处改键名，
    /// 这条立刻红。
    #[test]
    fn signal_memo_names_have_one_source() {
        // memo 名 ↔ (signal, key) 往返：前缀与分隔只有 signals 一处。
        let name = pi_durable::tasks::signals::memo_name("app.answer", "answer");
        assert_eq!(
            pi_durable::tasks::signals::parse_memo_name(&name),
            Some(("app.answer", "answer"))
        );
        assert_eq!(pi_durable::tasks::signals::SIGNAL_MEMO_PREFIX, "pi.signal.");
        assert!(pi_durable::tasks::signals::parse_memo_name("pi.signal.no-slash").is_none());
        assert!(pi_durable::tasks::signals::parse_memo_name("other.app/answer").is_none());

        // 快照的过滤与 signals 的判定对同一条记录一致（键名单一来源）。
        fn record(name: &str, memo: Value) -> pi_durable::types::TaskRecord {
            pi_durable::types::TaskRecord {
                id: 41,
                conversation_id: 2,
                kind: "pi.tool".to_string(),
                version: 1,
                input: json!({}),
                owner: None,
                background: false,
                abort_requested: false,
                abort_reason: None,
                abandon_on_restart: None,
                started_at: None,
                ended_at: None,
                restarts: None,
                state: json!({ "status": "sleeping" }),
                memos: Some(json!({ name: memo })),
            }
        }
        assert!(
            !pi_durable::tasks::signals::is_consumed(
                &record(&name, json!({ "version": 1, "value": {"ok": true} })),
                "app.answer",
                "answer"
            ),
            "未消费"
        );
        assert!(
            pi_durable::tasks::signals::is_consumed(
                &record(&name, json!({ "consumed": true })),
                "app.answer",
                "answer"
            ),
            "consumed 键被 signals 认"
        );
        assert!(
            pi_durable::tasks::signals::is_expired(
                &record(&name, json!({ "expired": true })),
                "app.answer",
                "answer"
            ),
            "expired 键被 signals 认"
        );
        assert!(
            !pi_durable::tasks::signals::is_consumed(
                &record(&name, json!({ "expired": true })),
                "app.answer",
                "answer"
            ),
            "expired 不是 consumed"
        );
    }

    #[test]
    fn the_latest_reset_or_compaction_is_the_context_boundary() {
        let entries = vec![
            json!({ "id": 30, "kind": "pi.compaction", "head": 20 }),
            json!({ "id": 22, "kind": "pi.reset", "head": "self" }),
            json!({ "id": 10, "kind": "pi.user" }),
        ];
        let context = context_boundary(&entries).unwrap();
        // 压缩的 `head` 是第一条原样保留的 entry：context 从它（20）起，不是从摘要（30）起。
        assert_eq!(context["startEntryId"], json!(20));
        assert_eq!(context["boundary"]["entryId"], json!(30));
        assert_eq!(context["boundary"]["kind"], json!("pi.compaction"));
        assert_eq!(context["boundary"]["head"], json!(20));

        // reset 的 `head: "self"`：context 从 reset 那条自己起。
        let reset = context_boundary(&[json!({ "id": 22, "kind": "pi.reset", "head": "self" })])
            .unwrap();
        assert_eq!(reset["startEntryId"], json!(22));
        assert!(context_boundary(&[json!({ "id": 10, "kind": "pi.user" })]).is_none());
    }
}
