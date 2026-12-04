//! `TaskRecord.state` 的**取值域**与下一状态（spec §2 / §5.1，票 #133 / A1）。
//!
//! 存储层仍然把 `state` 当不透明 JSON（`docs/storage.md` §12.5），解释它的是这一层：
//! 六个状态、每个状态带自己的键。**类型在这里，存储层不跟着改** —— 这是 A1 那条
//! 「只补机器、不改已存在的字段语义」的落点。
//!
//! 上游的判别联合是：
//!
//! ```text
//! pending    {status, checkpoint, wake?}
//! running    {status, checkpoint, wake?}
//! waiting    {status, checkpoint, on[], policy}
//! sleeping   {status, checkpoint, until?, signals[]?}
//! completing {status, outcome}
//! terminal   {status, outcome}
//! ```
//!
//! 这一票只造 `running` / `waiting` / `completing` / `terminal` 四种**下一状态**，
//! 外加 B1（#138）补的 `sleeping`：任务以「睡着」结束一个 phase 来等时间，睡眠**落库**。
//! `pending` 只有打开时的对账与交接会写（[`super::machine`]），没有任务自己提交的入口。

use serde_json::{json, Map, Value};

use crate::types::TaskRecord;
use crate::Id;
use crate::Seq;

use super::signals::SignalKey;

/// 任务状态。上游 `TaskState.status` 的六个值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Pending,
    Running,
    Waiting,
    Sleeping,
    Completing,
    Terminal,
}

impl TaskStatus {
    /// 线格式上的那个值（`tasks.status` 列与记录里的 `state.status` 同一个词）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Sleeping => "sleeping",
            Self::Completing => "completing",
            Self::Terminal => "terminal",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "waiting" => Self::Waiting,
            "sleeping" => Self::Sleeping,
            "completing" => Self::Completing,
            "terminal" => Self::Terminal,
            _ => return None,
        })
    }

    /// 已经收场。终态记录是 durable 的结果回执。
    pub fn is_terminal(self) -> bool {
        self == Self::Terminal
    }

    /// 还活着（`inspect()` / 打开时扫描的那一批）。
    pub fn is_live(self) -> bool {
        !self.is_terminal()
    }

    /// 不起调用、占着一条活任务（spec §5.5 的 `parked`）。
    pub fn is_parked(self) -> bool {
        matches!(self, Self::Waiting | Self::Sleeping | Self::Completing)
    }

    /// 结局已经定了：memos 与 restarts 在这一步消失（spec §5.1 / §5.3）。
    pub fn decides_outcome(self) -> bool {
        matches!(self, Self::Completing | Self::Terminal)
    }
}

/// `waiting` 的结算策略。上游 `JoinPolicy`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinPolicy {
    FailFast,
    AllSettled,
    Any,
}

impl JoinPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FailFast => "failFast",
            Self::AllSettled => "allSettled",
            Self::Any => "any",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "failFast" => Self::FailFast,
            "allSettled" => Self::AllSettled,
            "any" => Self::Any,
            _ => return None,
        })
    }
}

/// 任务自己可以提交的下一状态。上游 `NextTaskState`。
///
/// **没有 `pending`，也没有 `wake`**：前者只有对账与交接写；后者由唤醒那次预留写。
/// `sleeping` 可以等时间（`until`）、等 signal（非空 `signals`），或两者都等 —— spec §5.7。
#[derive(Clone, Debug, PartialEq)]
pub enum NextState {
    /// 换了一个 checkpoint（或把同一个 checkpoint 再写一次当 intent）。
    Running { checkpoint: Value },
    /// 睡到 Harness 钟到 `until`（epoch ms，**存的是注入钟的值**）或某个 listed signal
    /// key 上出现一个未被消费的值，再从 `checkpoint` 续跑。
    ///
    /// 一个 phase 只能以它收尾：没有「phase 中间睡」，重开后 phase 从顶部重跑，等待之后的
    /// 活进下一个 phase，需要的东西进 checkpoint（spec §5.6）。`until` 与 `signals` 至少有一个。
    Sleeping {
        checkpoint: Value,
        until: Option<u64>,
        signals: Vec<SignalKey>,
    },
    /// 挂起等别的任务（`on` / `policy` 的校验是 A2 的事，这里只负责形状）。
    Waiting {
        checkpoint: Value,
        on: Vec<Id>,
        policy: JoinPolicy,
    },
    /// 结局定了，但下面还有活着的普通子任务，先 hold 住（spec §5.5 rule 4）。
    Completing { outcome: Value },
    /// 终态。执行 checkpoint 与 memos 从此消失。
    Terminal { outcome: Value },
}

impl NextState {
    pub fn status(&self) -> TaskStatus {
        match self {
            Self::Running { .. } => TaskStatus::Running,
            Self::Sleeping { .. } => TaskStatus::Sleeping,
            Self::Waiting { .. } => TaskStatus::Waiting,
            Self::Completing { .. } => TaskStatus::Completing,
            Self::Terminal { .. } => TaskStatus::Terminal,
        }
    }

    /// 记录里 `state` 的 JSON 形态。
    pub fn to_value(&self) -> Value {
        match self {
            Self::Running { checkpoint } => {
                json!({ "status": "running", "checkpoint": checkpoint })
            }
            Self::Sleeping {
                checkpoint,
                until,
                signals,
            } => {
                let mut value = json!({ "status": "sleeping", "checkpoint": checkpoint });
                if let Some(until) = until {
                    value
                        .as_object_mut()
                        .expect("sleeping state is an object")
                        .insert("until".to_string(), json!(until));
                }
                if !signals.is_empty() {
                    value
                        .as_object_mut()
                        .expect("sleeping state is an object")
                        .insert("signals".to_string(), json!(signals));
                }
                value
            }
            Self::Waiting {
                checkpoint,
                on,
                policy,
            } => json!({
                "status": "waiting",
                "checkpoint": checkpoint,
                "on": on,
                "policy": policy.as_str(),
            }),
            Self::Completing { outcome } => {
                json!({ "status": "completing", "outcome": outcome })
            }
            Self::Terminal { outcome } => json!({ "status": "terminal", "outcome": outcome }),
        }
    }
}

/// 任务记录/机器的失败。**不是**存储拒绝（那是 `Refusal`）：这是「这条记录没法按语义往下走」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskError {
    /// 记录形状不对：没有 `state.status`、状态不认识、或者想改一条终态记录。
    Shape(String),
    /// 定义接不下这条记录（spec §5.4 的 `BlockedReason`）。`message` 是给人看的那一句。
    Blocked {
        reason: BlockedReason,
        message: Option<String>,
    },
    /// 记录不在库里。
    MissingTask(Id),
}

impl TaskError {
    pub fn blocked(reason: BlockedReason) -> Self {
        Self::Blocked {
            reason,
            message: None,
        }
    }

    pub fn blocked_with(reason: BlockedReason, message: impl Into<String>) -> Self {
        Self::Blocked {
            reason,
            message: Some(message.into()),
        }
    }
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shape(message) => f.write_str(message),
            Self::Blocked {
                reason,
                message: Some(message),
            } => write!(f, "{}: {message}", reason.as_str()),
            Self::Blocked { reason, message: None } => f.write_str(reason.as_str()),
            Self::MissingTask(id) => write!(f, "task {id} does not exist"),
        }
    }
}

impl std::error::Error for TaskError {}

/// 定义接不下这条记录的原因。上游 `BlockedReason`，三个值。
///
/// **`task_too_old` 是「旧版定义看到新版记录」的那条路**：记录里的版本比注册的定义新时，
/// 定义不静默降级（spec §5.4 `stored version newer than it -> stay pending, blocked:
/// task_too_old`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockedReason {
    /// 这个 `kind` 没有注册的定义。
    MissingTask,
    /// 库里的记录版本比注册的定义新。
    TaskTooOld,
    /// 定义更新，但迁移失败或没有相邻的迁移步骤。
    MigrationFailed,
}

impl BlockedReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingTask => "missing_task",
            Self::TaskTooOld => "task_too_old",
            Self::MigrationFailed => "migration_failed",
        }
    }
}

/// 一次 **invocation 内**的运行时提交为什么被拒（spec §5.1 `runtime.commit()` 的 gate，票 #135 / A2）。
///
/// 与 [`TaskError`] 的区别：`TaskError` 是「这条记录没法按语义往下走」；`CommitError` 还包含
/// 「invocation 已经结束 / 会话在关 / 任务终态 / run 模式带 abort mark」这些**结构性 gate**，
/// 它们不是数据的错，是这次调用不该再写。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// invocation 已经结束（handler 返回之后、或被 abort join 之后）。
    Ended,
    /// 会话在关 / 已关，runtime 操作一律拒绝。
    Closed,
    /// 任务已经终态。
    Terminal,
    /// 任务不再是 `running`（`completing` / `waiting` / `sleeping` 等）。
    NotRunning(TaskStatus),
    /// run 模式的任务带了 durable abort mark：这一次提交必须被拒（abort 落地后同一次 run 不得再写）。
    AbortMarked,
    /// 决策区的前置条件不再成立：`based_on` 之后世界又落了库（别的提交），这条决策基于的世界
    /// 已经不存在。**一个写都没落**，调用方重新读世界再决策（#159 第 4 条）。
    Retry {
        based_on: Seq,
        current: Seq,
    },
    /// 记录语义错误（形状 / 版本等）。
    Task(TaskError),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ended => f.write_str("invocation has ended"),
            Self::Closed => f.write_str("session is closed"),
            Self::Terminal => f.write_str("task is terminal"),
            Self::NotRunning(status) => write!(f, "task is not running ({})", status.as_str()),
            Self::AbortMarked => f.write_str("task has a durable abort mark"),
            Self::Retry { based_on, current } => write!(
                f,
                "the decision was made on world seq {based_on} but the session is now at {current}; retry it"
            ),
            Self::Task(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CommitError {}

impl From<TaskError> for CommitError {
    fn from(error: TaskError) -> Self {
        Self::Task(error)
    }
}

/// 记录的状态。**形状不对就报错**：读回一条没有 `state.status` 的任务不算「未知状态」，
/// 那是坏数据。
pub fn status(record: &TaskRecord) -> Result<TaskStatus, TaskError> {
    record
        .state
        .get("status")
        .and_then(Value::as_str)
        .and_then(TaskStatus::parse)
        .ok_or_else(|| {
            TaskError::Shape(format!(
                "task {} has no known state.status: {}",
                record.id, record.state
            ))
        })
}

/// 活着的任务带的执行 checkpoint。终态记录没有（spec §5.3）。
pub fn checkpoint(record: &TaskRecord) -> Option<&Value> {
    record.state.get("checkpoint")
}

/// 结局（`completing` / `terminal` 才有）。上游 `TaskOutcome`。
pub fn outcome(record: &TaskRecord) -> Option<&Value> {
    record.state.get("outcome")
}

/// 结局的种类。上游 `TaskOutcome["status"]` 的五值（票 #157 把 `orphaned` 补齐）。
///
/// 记录里的 outcome 仍是**不透明 JSON**（`docs/storage.md` §12.5）；这里只给想按种类分流的
/// 调用点（结算 / 投影 / 判据）一个类型化的读口，不再到处字符串比较。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeStatus {
    Completed,
    Failed,
    Aborted,
    /// 定义接不下、没有任务代码能跑清理（`reason` 是 blocked 原因）。**不是** `aborted`。
    Orphaned,
    Faulted,
}

impl OutcomeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Orphaned => "orphaned",
            Self::Faulted => "faulted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "aborted" => Self::Aborted,
            "orphaned" => Self::Orphaned,
            "faulted" => Self::Faulted,
            _ => return None,
        })
    }

    /// 记不记 durable 取消意图（spec §5.4：`completed` 不记，其余记）。
    pub fn cancels(self) -> bool {
        self != Self::Completed
    }
}

/// 这条记录（`completing` / `terminal`）的结局种类；没有 outcome 或值不认识 = `None`。
pub fn outcome_status(record: &TaskRecord) -> Option<OutcomeStatus> {
    outcome(record)
        .and_then(|outcome| outcome.get("status"))
        .and_then(Value::as_str)
        .and_then(OutcomeStatus::parse)
}

/// 一次写入里带的 `wake`（唤醒它的那次预留写的，任务自己不写）。
pub fn wake(record: &TaskRecord) -> Option<&Value> {
    record.state.get("wake")
}

/// 一条 `sleeping` 记录的 `until`（epoch ms，注入钟的值）。没有 `until` 的睡眠只等 signal
/// （B2），这里给 `None`；读 `until` 的代码必须处理它缺席。
pub fn sleep_deadline(record: &TaskRecord) -> Option<u64> {
    record.state.get("until").and_then(Value::as_u64)
}

/// 记录上的 memos（只读视图）。
pub fn memos(record: &TaskRecord) -> Option<&Map<String, Value>> {
    record.memos.as_ref().and_then(Value::as_object)
}

/// 一个 memo 名的胜者。**只认自有键**：`toString` 这类名字不许解析成别的对象上的属性
/// （上游 `Object.hasOwn` 那条）。
pub fn memo<'a>(record: &'a TaskRecord, name: &str) -> Option<&'a Value> {
    memos(record).and_then(|memos| memos.get(name))
}

/// 判断「任务自己换过状态」时用的比较键：把 `wake` 摘掉。
///
/// 上游 `#commitState` 的 `const { wake: _wake, ...was } = current.state`。`wake` 由预留写，
/// 同一 checkpoint 再提交一次不算进度（restarts 不清零）。
pub fn state_without_wake(state: &Value) -> Value {
    let mut value = state.clone();
    if let Some(map) = value.as_object_mut() {
        map.remove("wake");
    }
    value
}
