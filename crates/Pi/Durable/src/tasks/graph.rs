//! 任务图投影（spec §9.4，票 #157 的「Desk 能消费的 snapshot」）。
//!
//! 上游 `TaskGraph` 是「一条会话里每个活任务 + 它在等谁 + 它拥有哪些会话」的一张结构值，
//! 给 UI / 调试用。它是**只读投影**：节点里不放 input / checkpoint payload / outcome payload /
//! memos，只放 `phase`、等待面（`on` + `policy`）、睡眠面（`until` + `signals`）与 hold 的
//! outcome 状态。
//!
//! 两条纪律（票面原话）：
//!
//! 1. **blocked 是派生的**：节点上的 `blocked` 来自调用方给的函数（调度器用当前 Registry
//!    快照 + 记录算），Registry 一变就重算，**不落库**；
//! 2. **只收活任务**：终态任务的节点在写终态那次提交里消失。
//!
//! 本模块是纯函数（记录 + 会话 owner 边 + 派生函数进，值出），不读库、不碰时钟；写库 / 扫描在
//! [`super::scheduler::Scheduler::task_graph`]。

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::types::TaskRecord;
use crate::Id;

use super::state::{self, BlockedReason, JoinPolicy, TaskStatus};

/// 一个节点在等什么 / 在跑什么。上游 `TaskGraphState`。
#[derive(Clone, Debug, PartialEq)]
pub enum TaskGraphState {
    Pending { phase: String },
    Running { phase: String },
    Waiting {
        phase: String,
        on: Vec<Id>,
        policy: JoinPolicy,
    },
    Sleeping {
        phase: String,
        until: Option<u64>,
        signals: Vec<Value>,
    },
    Completing { phase: String, outcome: String },
}

impl TaskGraphState {
    fn phase(&self) -> &str {
        match self {
            Self::Pending { phase }
            | Self::Running { phase }
            | Self::Waiting { phase, .. }
            | Self::Sleeping { phase, .. }
            | Self::Completing { phase, .. } => phase,
        }
    }

    pub fn status(&self) -> &'static str {
        match self {
            Self::Pending { .. } => "pending",
            Self::Running { .. } => "running",
            Self::Waiting { .. } => "waiting",
            Self::Sleeping { .. } => "sleeping",
            Self::Completing { .. } => "completing",
        }
    }

    pub fn as_value(&self) -> Value {
        let mut value = json!({ "status": self.status(), "phase": self.phase() });
        match self {
            Self::Waiting { on, policy, .. } => {
                value["on"] = json!(on);
                value["policy"] = json!(policy.as_str());
            }
            Self::Sleeping { until, signals, .. } => {
                if let Some(until) = until {
                    value["until"] = json!(until);
                }
                if !signals.is_empty() {
                    value["signals"] = Value::Array(signals.clone());
                }
            }
            Self::Completing { outcome, .. } => value["outcome"] = json!(outcome),
            _ => {}
        }
        value
    }
}

/// 任务图里的一个活任务。上游 `TaskGraphNode`。
#[derive(Clone, Debug, PartialEq)]
pub struct TaskGraphNode {
    pub id: Id,
    pub kind: String,
    pub conversation_id: Id,
    pub owner: Option<Id>,
    pub background: bool,
    pub abort_requested: bool,
    pub state: TaskGraphState,
    /// 这个任务拥有的会话（id 升序）。
    pub conversations: Vec<Id>,
    /// 为什么它在这里跑不了（spec §5.4）；Registry 变化后重算。
    pub blocked: Option<BlockedReason>,
}

impl TaskGraphNode {
    pub fn as_value(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "kind": self.kind,
            "conversationId": self.conversation_id,
            "background": self.background,
            "abortRequested": self.abort_requested,
            "state": self.state.as_value(),
            "conversations": self.conversations,
        });
        if let Some(owner) = self.owner {
            value["owner"] = json!(owner);
        }
        if let Some(blocked) = self.blocked {
            value["blocked"] = json!(blocked.as_str());
        }
        value
    }
}

/// 一张任务图。上游是 `{ tasks: Record<string, TaskGraphNode> }`（键是十进制 id）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskGraph {
    pub tasks: BTreeMap<Id, TaskGraphNode>,
}

impl TaskGraph {
    /// 从一批活任务 + 会话 owner 边 + 派生的 blocked 函数投影。
    ///
    /// `owned_conversations` 给「这个任务拥有哪些会话」（[`crate::types::ConversationRecord::owner`]
    /// 的反向边），`blocked` 给当前 Registry 快照下这条任务为什么跑不了。
    pub fn project<'a, F, G>(
        records: impl IntoIterator<Item = &'a TaskRecord>,
        owned_conversations: F,
        blocked: G,
    ) -> Result<Self, String>
    where
        F: Fn(Id) -> Vec<Id>,
        G: Fn(&TaskRecord) -> Option<BlockedReason>,
    {
        let mut tasks = BTreeMap::new();
        for record in records {
            let status = state::status(record).map_err(|error| error.to_string())?;
            if status.is_terminal() {
                continue;
            }
            let phase = record
                .state
                .get("checkpoint")
                .and_then(|checkpoint| checkpoint.get("phase"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state_value = match status {
                TaskStatus::Pending => TaskGraphState::Pending { phase },
                TaskStatus::Running => TaskGraphState::Running { phase },
                TaskStatus::Waiting => TaskGraphState::Waiting {
                    phase,
                    on: record
                        .state
                        .get("on")
                        .and_then(Value::as_array)
                        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
                        .unwrap_or_default(),
                    policy: record
                        .state
                        .get("policy")
                        .and_then(Value::as_str)
                        .and_then(JoinPolicy::parse)
                        .unwrap_or(JoinPolicy::AllSettled),
                },
                TaskStatus::Sleeping => TaskGraphState::Sleeping {
                    phase,
                    until: record.state.get("until").and_then(Value::as_u64),
                    signals: record
                        .state
                        .get("signals")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                },
                TaskStatus::Completing => TaskGraphState::Completing {
                    phase,
                    outcome: record
                        .state
                        .get("outcome")
                        .and_then(|outcome| outcome.get("status"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                },
                TaskStatus::Terminal => continue,
            };
            tasks.insert(
                record.id,
                TaskGraphNode {
                    id: record.id,
                    kind: record.kind.clone(),
                    conversation_id: record.conversation_id,
                    owner: record.owner,
                    background: record.background,
                    abort_requested: record.abort_requested,
                    state: state_value,
                    conversations: owned_conversations(record.id),
                    blocked: blocked(record),
                },
            );
        }
        Ok(Self { tasks })
    }

    pub fn as_value(&self) -> Value {
        let mut tasks = serde_json::Map::new();
        for (id, node) in &self.tasks {
            tasks.insert(id.to_string(), node.as_value());
        }
        json!({ "tasks": Value::Object(tasks) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(id: Id, kind: &str, state_value: Value) -> TaskRecord {
        TaskRecord {
            id,
            conversation_id: 2,
            kind: kind.to_string(),
            version: 1,
            input: json!(null),
            state: state_value,
            owner: None,
            background: false,
            abandon_on_restart: None,
            abort_requested: false,
            abort_reason: None,
            restarts: None,
            memos: None,
            started_at: None,
            ended_at: None,
        }
    }

    #[test]
    fn s157_task_graph_projects_live_nodes_with_derived_blocked_and_owned_conversations() {
        let records = vec![
            record(
                1,
                "pi.generation",
                json!({ "status": "pending", "checkpoint": { "phase": "request" } }),
            ),
            record(
                2,
                "pi.tool",
                json!({
                    "status": "sleeping",
                    "checkpoint": { "phase": "parked" },
                    "until": 500,
                    "signals": [{ "signal": "webhook", "key": "k" }],
                }),
            ),
            record(
                3,
                "done",
                json!({ "status": "terminal", "outcome": { "status": "completed" } }),
            ),
        ];
        let graph = TaskGraph::project(
            &records,
            |id| if id == 1 { vec![7, 8] } else { Vec::new() },
            |record| (record.id == 1).then_some(BlockedReason::MissingTask),
        )
        .expect("投影");
        assert!(!graph.tasks.contains_key(&3), "终态任务不进图");
        let value = graph.as_value();
        assert_eq!(value["tasks"]["1"]["blocked"], "missing_task");
        assert_eq!(value["tasks"]["1"]["conversations"], json!([7, 8]));
        assert_eq!(value["tasks"]["2"]["state"]["status"], "sleeping");
        assert_eq!(value["tasks"]["2"]["state"]["until"], 500);
        assert_eq!(
            value["tasks"]["2"]["state"]["signals"],
            json!([{ "signal": "webhook", "key": "k" }])
        );
        assert!(value["tasks"].get("3").is_none());
    }
}
