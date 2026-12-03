//! SSE 帧的**公共信封**：`sessionId` + `seq`（`#156`）。
//!
//! `wire.md` 的规则：每帧都要能被客户端挂到「哪条会话、哪一次提交」上。事件体
//! （[`RemoteEvent`]）保持原样 —— 信封是**加法**，不是重排：线上仍然是
//! `{"type": "...", ...}` 的扁平对象，只是多了三个可选键。
//!
//! ## `seq` 的语义
//!
//! - `seq` = 这一帧**最后一个**来源提交的序。事件体是由那条提交投影出来的。
//! - `seqFrom` = 合帧时**第一个**来源提交的序。只有跨多条提交的 `message_update`
//!   才带它；单提交帧不带（客户端别把它当「总是有」）。
//! - **跳号不是丢帧**：一次提交可以产 0 帧（`docs/projection.md` §1），所以客户端
//!   绝不能假设 `seq + 1`。丢帧只有一个判据：连接被关（见 `wire.md` 的 SSE 一节）。
//! - 快照帧的 `seq` 是**切点**：快照里的 `live` / `tasks` / `submissions` / `documents`
//!   都是「这条提交之后」的同一份读。
//!
//! ## 为什么要手写 `Serialize` / `Deserialize`
//!
//! `RemoteEvent` 是内部标签枚举（`tag = "type"`）。把信封 `#[serde(flatten)]` 进每个变体
//! 会让 13 个构造点都要写一遍信封，而且给 `#[serde(other)]` 的 `Unknown` 变体添字段是
//! 无意义的。手写这一层只做「序列化事件体 → 往对象里补三个键」，反序列化作反向操作，
//! 两条路径都能单测。

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::event::RemoteEvent;

/// 信封不带任何东西时的默认值（`sessionId` / `seq` 都缺省）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Envelope {
    pub session_id: Option<i64>,
    pub seq: Option<i64>,
    pub seq_from: Option<i64>,
}

/// 一条已封好的 SSE 帧：事件体 + 信封。
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub event: RemoteEvent,
    pub envelope: Envelope,
}

impl Frame {
    /// 只包事件体（信封全空）。只给「不来自提交」的帧与判据用。
    pub fn new(event: RemoteEvent) -> Self {
        Self {
            event,
            envelope: Envelope::default(),
        }
    }

    /// 挂到一条会话 + 一次提交上。
    pub fn at(event: RemoteEvent, session_id: i64, seq: Option<i64>) -> Self {
        Self {
            event,
            envelope: Envelope {
                session_id: Some(session_id),
                seq,
                seq_from: None,
            },
        }
    }

    /// 合帧后的区间：`seq` 是最后一条，`seq_from` 只在跨提交时出现。
    pub fn merged(event: RemoteEvent, session_id: Option<i64>, from: Option<i64>, to: Option<i64>) -> Self {
        Self {
            event,
            envelope: Envelope {
                session_id,
                seq: to,
                seq_from: if from == to { None } else { from },
            },
        }
    }
}

impl Serialize for Frame {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.event).map_err(serde::ser::Error::custom)?;
        let Value::Object(object) = &mut value else {
            return value.serialize(serializer);
        };
        if let Some(session_id) = self.envelope.session_id {
            object.insert("sessionId".to_string(), Value::from(session_id));
        }
        if let Some(seq) = self.envelope.seq {
            object.insert("seq".to_string(), Value::from(seq));
        }
        if let Some(seq_from) = self.envelope.seq_from {
            object.insert("seqFrom".to_string(), Value::from(seq_from));
        }
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Frame {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        let Value::Object(object) = &mut value else {
            return Err(serde::de::Error::custom("SSE 帧必须是 JSON 对象"));
        };
        let take = |object: &mut serde_json::Map<String, Value>, key: &str| {
            object.remove(key).and_then(|value| match value {
                Value::Null => None,
                other => other.as_i64(),
            })
        };
        let session_id = take(object, "sessionId");
        let seq = take(object, "seq");
        let seq_from = take(object, "seqFrom");
        let event: RemoteEvent = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            event,
            envelope: Envelope {
                session_id,
                seq,
                seq_from,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::MessageChange;
    use serde_json::json;

    #[test]
    fn a_frame_is_the_event_plus_three_optional_keys() {
        let frame = Frame::at(
            RemoteEvent::MessageUpdate {
                changes: vec![MessageChange::TextDelta {
                    content_index: 0,
                    delta: "hi".into(),
                }],
                message_id: Some("m1".into()),
                message: None,
            },
            7,
            Some(41),
        );
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(value["type"], json!("message_update"));
        assert_eq!(value["sessionId"], json!(7));
        assert_eq!(value["seq"], json!(41));
        assert!(
            value.get("seqFrom").is_none(),
            "单提交帧不该带 seqFrom：{value}"
        );
        assert_eq!(value["changes"][0]["delta"], json!("hi"));

        let parsed: Frame = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, frame);
    }

    #[test]
    fn a_merged_frame_reports_first_and_last_commit() {
        let frame = Frame::merged(
            RemoteEvent::EntryAppended {
                entry: json!({"id": 1}),
            },
            Some(3),
            Some(10),
            Some(12),
        );
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(value["seq"], json!(12));
        assert_eq!(value["seqFrom"], json!(10));
        assert_eq!(serde_json::from_value::<Frame>(value).unwrap(), frame);
    }

    #[test]
    fn a_frame_without_an_envelope_serializes_exactly_like_the_bare_event() {
        let event = RemoteEvent::TaskFailed {
            message: "boom".into(),
            task_id: Some("9".into()),
        };
        let frame = Frame::new(event.clone());
        assert_eq!(
            serde_json::to_value(&frame).unwrap(),
            serde_json::to_value(&event).unwrap(),
            "空信封是加法：不加任何键"
        );
    }

    #[test]
    fn an_unknown_event_type_is_still_a_frame_and_keeps_the_envelope() {
        // 未来事件：`Unknown` 不 panic、不断连接，信封照样读得出来。
        let raw = r#"{"type":"run_start","sessionId":2,"seq":5,"runId":"r1"}"#;
        let frame: Frame = serde_json::from_str(raw).unwrap();
        assert!(matches!(frame.event, RemoteEvent::Unknown));
        assert_eq!(frame.envelope.session_id, Some(2));
        assert_eq!(frame.envelope.seq, Some(5));
    }
}
