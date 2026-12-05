//! **`pi.tool` 任务定义**（spec §7.2 Hooks/Gates + §7.3 park + §8.4 Tool，票 #140/B3 + #146/C3 合一）。
//!
//! 本文件是两条集成线的**合二为一**：
//!
//! - **B3 #140**：`pi.tool` 三相位（`call` / `parked` / `execute`），工具内部 park 的宿主落库
//!   （`park` / `cancel` / `invalid_park` / replay 处置），`version 4` 加了 `parked` 与 `execute`
//!   的可选字段。
//! - **C3 #146**：`call` 相位里的 gate 链 —— `resolve → repair → validate → beforeTool 链 →
//!   再 validate → intent → execute → afterTool → 落结果`；`beforeTool` 返回 `sleep(GateSleep)`
//!   时提交 `sleeping`、checkpoint 仍是 `{phase:"call"}`，**每次 wake 从顶部重跑整个 phase**；
//!   deadline 靠 hook 自己的 `api.memo()`（first-writer-wins）跨 wake 稳定；intent 落库后
//!   `beforeTool` 永不再跑。
//!
//! 两条语义在同一条相位机里共存：一个 `pi.tool` 定义同时拥有 B3 的 `parked` 相位与 C3 的 gate
//! 链。记录面上的区分靠 checkpoint 的 `phase`：
//!
//! | checkpoint `phase` | 谁产出 | 语义 |
//! |---|---|---|
//! | `call` | 新调用 / gate sleep（C3） | 整条 gate 链；gate sleep 时仍是 `call`，醒后重跑 |
//! | `execute` | intent 落库后 / 恢复 | 只由恢复进入；replay-safe 重跑，否则 `interrupted` |
//! | `parked` | 工具内部 park（B3） | 唤醒带 `wake`+`checkpoint` 重跑；未唤醒的 restart 不跑工具代码 |
//!
//! ## 工具经 [`ToolBackend`] 注入
//!
//! 真工具跑在扩展进程里（`nous-extend`）；本库的 `pi-durable` 不认识帧协议，只认识一张 JSON 面。
//! [`ToolBackend`] 同时给出 C3 的解析/校验面（[`ToolBackend::resolve`] / [`ToolBackend::validate`]，
//! 有缺省实现）与 B3 的执行面（[`ToolBackend::execute`] 返回 [`ToolRun`]（result 或 park）、
//! [`ToolBackend::cancel`]、[`ToolBackend::after_tool`]）。生产适配器在 app 层把这几个面转成帧
//! 往返；判据用假实现数调用次数、造 park / 抛错 / 造 invalid_park。
//!
//! ## 边界（票面）
//!
//! 不做嵌套 `executeTool` / `NestedCallDoc` / `pi.live` 槽位（B4 #141）。其余 7 种 hook 归 C4 #147。
//! 这里只把 park / cancel / invalid_park / replay 与 `beforeTool` / `afterTool` 链、gate park 的
//! 核心语义与记录面钉住。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::harness::clock::Clock;
use crate::harness::live::{
    finish_nested_slot, set_nested_slot_status, set_tool_slot_status, start_nested_slot,
    NestedToolSlot, NestedToolSummary, SlotProgress, ToolStatus,
};
use crate::session::tasks::{NewTask, TaskHostError, ToolFinishPlan, ToolOutcome, ToolReceipt};
use crate::StorageWrite;
use crate::tasks::defs::{
    AbortHandler, FnAbort, FnPhase, HandlerFut, PhaseHandler, StaticRegistry, TaskRegistry, TaskSpec,
};
use crate::tasks::effect::{self, Replay, ToolResultEntry};
use crate::tasks::generation::TRANSCRIPT_ENTRY_LIMIT;
use crate::tasks::hooks::{
    hook_snapshot, run_after_chain, run_before_chain, Decision, GateSleep, HookApi, HookError,
    ToolCall, ToolHook, ToolHookRegistry,
};
use crate::tasks::limit;
use crate::tasks::runtime::TaskRuntime;
use crate::tasks::scheduler::Scheduler;
use crate::tasks::signals::{SignalKey, SignalState, SignalToken};
use crate::tasks::state::{checkpoint, status, CommitError, JoinPolicy, NextState, TaskStatus};
use crate::types::TaskRecord;
use crate::Id;

/// 工具任务 kind（spec §8.4）。
pub const TOOL_TASK: &str = "pi.tool";

/// `pi.tool` 的定义版本。B3（park）取 4，C3（gate）取 1 —— **取两者更高者** 4。
pub const TOOL_TASK_VERSION: i64 = 4;

/// gate 决策区的重试上限（#159 第 4 条）：世界一直往前走时明确失败，不无限自旋。
pub const GATE_DECISION_ATTEMPTS: usize = 8;

/// 相位名（checkpoint 的 `phase` 字段）。
pub const PHASE_CALL: &str = "call";
pub const PHASE_EXECUTE: &str = "execute";
pub const PHASE_PARKED: &str = "parked";

// ── 输入形状 ──────────────────────────────────────────────────────────────

/// 一次工具调用在记录面上的身份（B3 形状）。输入落 `TaskRecord.input`。
///
/// B4 #141 加上**嵌套调用**身份（[`NestedIdentity`]）：模型发起的调用的参数在 assistant entry
/// 里，嵌套调用的参数没有 entry 可住，只能住在自己的 input 里（spec §7.3 `ToolTaskInput`）。
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallSpec {
    /// 工具名（`ToolBackend` 认它）。
    pub tool: String,
    /// 调用参数。
    pub arguments: Value,
    /// 模型发起的调用 id（`pi.tool-result` 的 `toolCallId`）；嵌套调用是 `<父 callId>/<key>`。
    pub call_id: String,
    /// 嵌套调用的身份；`None` = 模型发起的调用。
    pub nested: Option<NestedIdentity>,
    /// 这次调用在请求的 `cutoff` 下**没有被提供**（`unoffered: true`，spec §8.2 / §8.4）。
    ///
    /// 它 settle `tool_unavailable` 且**不解析名字**：即使当前 Registry / 工具表里已经有同名
    /// 实现，也不能执行（票 #157 §4 第 2 条）。
    pub unoffered: bool,
}

/// 一次嵌套调用（`executeTool()`）在 input 上的身份（spec §7.3）。
#[derive(Clone, Debug, PartialEq)]
pub struct NestedIdentity {
    /// 发起这次调用的工具任务。
    pub parent: Id,
    /// 发起它的那个调用的 `callId`。
    pub parent_call_id: String,
    /// 在调用方里的 key（`NestedCallDoc` 的成员键）。
    pub key: String,
    /// `progress: false`：只把状态写进槽，不写跑动中的输出 / details / diagnostics。
    pub progress: bool,
}

impl ToolCallSpec {
    pub fn new(
        tool: impl Into<String>,
        arguments: Value,
        call_id: impl Into<String>,
    ) -> Self {
        Self {
            tool: tool.into(),
            arguments,
            call_id: call_id.into(),
            nested: None,
            unoffered: false,
        }
    }

    /// 这次调用**没有被提供**（`unoffered: true`）：`call` 只回 `tool_unavailable`，
    /// 不解析名字、不执行。
    #[must_use]
    pub fn unoffered(mut self, unoffered: bool) -> Self {
        self.unoffered = unoffered;
        self
    }

    /// `input.kind == "nested"`：没有 entry，结果住调用方的 `NestedCallDoc` 里。
    pub fn is_nested(&self) -> bool {
        self.nested.is_some()
    }

    /// 落任务 `input` 的 JSON。
    pub fn to_input(&self) -> Value {
        let mut value = json!({
            "tool": self.tool,
            "arguments": self.arguments,
            "callId": self.call_id,
        });
        if self.unoffered {
            value["unoffered"] = json!(true);
        }
        if let Some(nested) = &self.nested {
            value["kind"] = json!("nested");
            value["parent"] = json!(nested.parent);
            value["parentCallId"] = json!(nested.parent_call_id);
            value["key"] = json!(nested.key);
            if !nested.progress {
                value["progress"] = json!(false);
            }
        }
        value
    }
}

/// 从任务 `input` 读调用身份（B3 形状；C3 用 `name` 承载工具名，这里两者都认）。
/// 缺工具名 → 形状错误（handler 会把它当 fault）。
pub fn tool_input(task: &TaskRecord) -> Result<ToolCallSpec, String> {
    let input = &task.input;
    let tool = input
        .get("tool")
        .and_then(Value::as_str)
        .or_else(|| input.get("name").and_then(Value::as_str))
        .ok_or_else(|| format!("tool task {} input has no `tool`/`name`: {input}", task.id))?;
    let arguments = input
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let call_id = input
        .get("callId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("call-{}", task.id));
    let nested = if input.get("kind").and_then(Value::as_str) == Some("nested") {
        let parent = input
            .get("parent")
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("nested tool task {} input has no `parent`: {input}", task.id))?;
        let parent_call_id = input
            .get("parentCallId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!(
                    "nested tool task {} input has no `parentCallId`: {input}",
                    task.id
                )
            })?
            .to_string();
        let key = input
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("nested tool task {} input has no `key`: {input}", task.id))?
            .to_string();
        Some(NestedIdentity {
            parent,
            parent_call_id,
            key,
            progress: input
                .get("progress")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        })
    } else {
        None
    };
    Ok(ToolCallSpec {
        tool: tool.to_string(),
        arguments,
        call_id,
        nested,
        unoffered: input.get("unoffered").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// 模型发起一次工具调用的输入（C3 形状）。真实生产从 assistant entry 读；判据直接放进 `input`。
///
/// ```json
/// { "callId": "call-1", "name": "bash", "arguments": { "command": "rm -rf /" }, "replay": "safe" }
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct ToolTaskInput {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub replay: Replay,
}

impl ToolTaskInput {
    pub fn new(
        call_id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
        replay: Replay,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            arguments,
            replay,
        }
    }

    /// 从任务 `input` 读。缺 `callId` / `name` 直接报错（坏数据，不静默）。
    pub fn from_record(task: &TaskRecord) -> Result<Self, String> {
        let input = &task.input;
        let call_id = input
            .get("callId")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("pi.tool {} input has no callId: {input}", task.id))?
            .to_string();
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| input.get("tool").and_then(Value::as_str))
            .ok_or_else(|| format!("pi.tool {} input has no name: {input}", task.id))?
            .to_string();
        let arguments = input.get("arguments").cloned().unwrap_or(Value::Null);
        let replay = input
            .get("replay")
            .and_then(Value::as_str)
            .and_then(Replay::parse)
            .unwrap_or(Replay::Unsafe);
        Ok(Self {
            call_id,
            name,
            arguments,
            replay,
        })
    }

    pub fn to_input(&self) -> Value {
        json!({
            "callId": self.call_id,
            "name": self.name,
            "arguments": self.arguments,
            "replay": self.replay.as_str(),
        })
    }
}

/// 幂等键：从任务 id 派生（durable、跨重跑不变）。工具的外部副作用靠它去重。
pub fn idempotency_key(task: &TaskRecord) -> String {
    format!("tool-{}", task.id)
}

/// 一次解析到的工具：名字 + 重放策略（上游 `ToolRegistration` 的最小子集，C3）。
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTool {
    pub name: String,
    pub replay: Replay,
}

// ── execute 返回 / 结果 ─────────────────────────────────────────────────────

/// 一次 `execute()` 返回的东西（B3）。
#[derive(Clone, Debug, PartialEq)]
pub enum ToolRun {
    /// 终态结果。
    Result(ToolExecutionResult),
    /// 终态结果 + 与结果**同一次提交**落库的额外写（#161 2a：Code Mode 的 run/journal
    /// 终态要随工具结果的终态原子边界一次提交，票 §6.3「最终 outcome/store/工具结果
    /// 一次原子提交」）。写走 [`crate::session::tasks::ToolFinishPlan::extra`]，与
    /// `pi.tool-result` entry / 终态 record 同一个 storage transaction。
    ResultWithWrites {
        result: ToolExecutionResult,
        writes: Vec<crate::StorageWrite>,
    },
    /// 挂起。`details` / `diagnostics` 是**这一趟**报的（park 前的缓冲），随 parked checkpoint 落库，
    /// 下一趟继续累积。
    Park {
        park: Value,
        details: Option<Value>,
        diagnostics: Option<Value>,
    },
}

/// 一条工具结果（不含 id / 时间戳——那些由提交点补）。内容三通道：model / structured / UI。
#[derive(Clone, Debug, PartialEq)]
pub struct ToolExecutionResult {
    /// content part 数组（`[{"type":"text","text":"..."}]`）。
    pub content: Value,
    pub is_error: bool,
    pub details: Option<Value>,
    /// diagnostic 数组（`[{"severity":"error","message":"...","code":"..."}]`）。
    pub diagnostics: Option<Value>,
    /// 给**程序**读的值（spec §7.3 `structuredOutput`）：声明了 schema 的工具的校验值；
    /// schema 工具的错误结果可以缺它。模型看不见它。
    pub structured_output: Option<Value>,
    /// 工具自报的 `usage`（spec §8.4 / §8.6，嵌套调用的子会话花费也走这里）：随结果留在
    /// entry 上，并由提交点记进 `pi.usage.tools[<工具名>]`。
    pub usage: Option<Value>,
    /// 控制面（#160 A，spec §7.3 `ToolControl`）：只对模型发起的调用、且任务 completed 时
    /// 落进回执（`ToolTaskResult.control`）；嵌套调用不适用。
    pub control: Option<Value>,
}

impl ToolExecutionResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: json!([{ "type": "text", "text": text.into() }]),
            is_error: false,
            details: None,
            diagnostics: None,
            structured_output: None,
            usage: None,
            control: None,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: json!([{ "type": "text", "text": text.into() }]),
            is_error: true,
            details: None,
            diagnostics: None,
            structured_output: None,
            usage: None,
            control: None,
        }
    }

    /// 带 diagnostic code 的错误结果（`invalid_park` / `tool_error`）。
    pub fn error_with_code(code: &str, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content: json!([{ "type": "text", "text": text.clone() }]),
            is_error: true,
            details: None,
            diagnostics: Some(json!([{ "severity": "error", "message": text, "code": code }])),
            structured_output: None,
            usage: None,
            control: None,
        }
    }

    /// 带 `structuredOutput` 的结果（程序读它，模型看不见）。
    #[must_use]
    pub fn with_structured_output(mut self, value: Value) -> Self {
        self.structured_output = Some(value);
        self
    }

    /// 带花销的结果（spec §8.6：结算时计入 `pi.usage.tools`）。
    #[must_use]
    pub fn with_usage(mut self, usage: Value) -> Self {
        self.usage = Some(usage);
        self
    }

    /// 带控制面（spec §7.3 `ToolControl`；只对模型发起的调用生效，嵌套调用忽略）。
    #[must_use]
    pub fn with_control(mut self, control: Value) -> Self {
        self.control = Some(control);
        self
    }
}

/// 嵌套调用（`executeTool()`）给**程序**读的结果（spec §7.3 `NestedToolExecutionResult`）。
///
/// 没有 `output`（那只是模型读的，存一份就够）、没有 `control`（只对模型发起的调用适用）。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedToolExecutionResult {
    /// 这次调用的工具任务。
    pub task_id: Id,
    /// 工具自己的值：schema 工具的校验 `structuredOutput`；schema-less 工具的有界输出。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub structured_output: Option<Value>,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub details: Option<Value>,
    #[serde(default)]
    pub diagnostics: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub usage: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub duration_ms: Option<u64>,
}

/// `executeTool()` 的启动选项（spec §7.3 `{ key, progress, wait }`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestedCallOptions {
    /// 在调用方里的 key。缺省 = 这个 invocation 里的位置（`1`, `2`, ...）；唤醒后必填。
    pub key: Option<String>,
    /// `wait: false` 只拿句柄；`wait: true` （缺省）未结算时由调用方 park 等它。
    pub wait: bool,
    /// `progress: false` 不往槽里写跑动中的输出 / details / diagnostics。
    pub progress: bool,
}

impl Default for NestedCallOptions {
    fn default() -> Self {
        Self {
            key: None,
            wait: true,
            progress: true,
        }
    }
}

/// 一次已建（或已找到）的嵌套调用的句柄（spec §7.3 `NestedToolCall`）。
#[derive(Clone, Debug, PartialEq)]
pub struct NestedToolCall {
    /// 这次调用的工具任务，给 park 的 `wait.on` 用。
    pub task_id: Id,
    /// `<父 callId>/<key>`。
    pub call_id: String,
    pub key: String,
    /// 已经结算就带着存储的那份结果（`None` = 还在跑）。
    pub settled: Option<NestedToolExecutionResult>,
}

impl NestedToolCall {
    pub fn is_settled(&self) -> bool {
        self.settled.is_some()
    }
}

/// 工具里调另一个工具的接口（spec §7.3 `api.executeTool()`）。
///
/// **本库的调度器是串行的**：handler 里不允许把子任务跑一遍（那会重入同一个调度循环）。
/// 所以 `wait: true` 而结果还没落库时，调用方必须 park 在 `{kind:"wait", on:[taskId], policy}`
/// 上；醒来后带同一个 key 再问一次（`result(key)` 或 `execute_tool` 重放）拿结果。
#[async_trait]
pub trait NestedCalls: Send + Sync {
    /// 建（或按 key 找到）一次嵌套调用。key 用错 / 同名不同参 → `Err`（spec：throws）。
    async fn execute_tool(
        &self,
        name: &str,
        arguments: Value,
        options: NestedCallOptions,
    ) -> Result<NestedToolCall, String>;

    /// `NestedToolCall.result()`：读调用方 `NestedCallDoc` 里已落库的结果（`None` = 未结算）。
    async fn result(&self, key: &str) -> Result<Option<NestedToolExecutionResult>, String>;
}

/// 嵌套调用的结果文档族 kind（spec §7.3 `NestedCallDoc`）：任务作用域，key = 嵌套调用的 key。
pub const NESTED_CALL_DOC_KIND: &str = "pi.tool.nested-call";

/// 嵌套调用 key 的规则（spec §7.3）：非空、不含 `/`、不是 `__proto__`、不是**正整数**。
///
/// 正整数被排除是因为缺省的 key 就是 `1`, `2`, ...；两者混用会让 call ID 在「位置」与
/// 「显式 key」之间撞车。与上游 `/^[1-9][0-9]*$/` 逐字对齐：`0` / `007` 不是正整数，放行。
pub fn check_nested_key(key: &str) -> Result<(), String> {
    let positive_integer = !key.is_empty()
        && key.starts_with(|ch: char| ('1'..='9').contains(&ch))
        && key.chars().all(|ch| ch.is_ascii_digit());
    if key.is_empty() || key.contains('/') || key == "__proto__" || positive_integer {
        return Err(format!(
            "Nested call key {key:?} must be non-empty, without \"/\", not \"__proto__\", and not a positive integer"
        ));
    }
    Ok(())
}

/// 一次 `execute()` / `cancel()` 的入参。`wake` / `checkpoint` 由宿主从落库的 checkpoint 注入：
/// 全新调用两者都是 `None`；唤醒那次 `wake` 说明为什么（`{reason:"signal"|"time"|"expired"|"tasks"}`），
/// `checkpoint` 是 park 时存的那份；`cancel` 里 `wake` 恒 `None`。
#[derive(Clone, Default)]
pub struct ToolRunRequest {
    pub tool: String,
    pub arguments: Value,
    pub idempotency_key: String,
    pub wake: Option<Value>,
    pub checkpoint: Option<Value>,
    /// 前几趟累积下来的 details / diagnostics（唤醒那趟会带着它继续加）。
    pub details: Option<Value>,
    pub diagnostics: Option<Value>,
    /// 这次调用自己的 `callId`（模型发起的是 assistant 里的 id，嵌套的是 `<父>/<key>`）。
    pub call_id: String,
    /// `api.executeTool()`（spec §7.3）。`None` = 这个后端 / 这次调用不接受嵌套调用。
    pub nested: Option<Arc<dyn NestedCalls>>,
    /// #161 2a 的事务接缝：要把「子任务 + 文档 + 槽」拼进**同一个 storage transaction**
    /// 的后端（Code Mode）用它。`None` = 判据假后端（没装接缝的旧实现）。
    pub tx: Option<Arc<dyn ToolTx>>,
}

impl std::fmt::Debug for ToolRunRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRunRequest")
            .field("tool", &self.tool)
            .field("arguments", &self.arguments)
            .field("idempotency_key", &self.idempotency_key)
            .field("wake", &self.wake)
            .field("checkpoint", &self.checkpoint)
            .field("details", &self.details)
            .field("diagnostics", &self.diagnostics)
            .field("call_id", &self.call_id)
            .field("nested", &self.nested.is_some())
            .field("tx", &self.tx.is_some())
            .finish()
    }
}

// ── 后端 ──────────────────────────────────────────────────────────────────

/// 工具的执行后端（进程外的扩展经帧协议实现；判据用假实现）。
///
/// 把 C3 的解析/校验面与 B3 的执行面合成一张 trait：
///
/// - [`resolve`](Self::resolve) / [`validate`](Self::validate)：`call` 相位的 `resolve → repair →
///   validate` 用（C3）。缺省实现让"不知道解析/校验"的后端（B3 判据）直接透传。
/// - [`replay`](Self::replay) / [`execute`](Self::execute) / [`cancel`](Self::cancel) /
///   [`after_tool`](Self::after_tool)：B3 的执行面。`execute` 返回 [`ToolRun`]（result 或 park）。
#[async_trait]
pub trait ToolBackend: Send + Sync {
    /// 这个工具的 replay 策略（缺省 `unsafe`，spec §7.3）。
    fn replay(&self, tool: &str) -> Replay;

    /// 按名解析工具。`None` = `tool_unavailable`。缺省：认得这个名字，replay 走 [`replay`](Self::replay)。
    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        Some(ResolvedTool {
            name: name.to_string(),
            replay: self.replay(name),
        })
    }

    /// 校验（可先 repair）参数，返回最终实参或给模型看的错误文本。缺省原样透传。
    fn validate(&self, _tool: &ResolvedTool, arguments: &Value) -> Result<Value, String> {
        Ok(arguments.clone())
    }

    /// 跑一次 `execute()`。返回 result 或 park（raw JSON，由本模块校验形状）。
    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String>;

    /// 清理一次 park 了的调用的外部工作（spec §8.4 `cancel`）。`checkpoint` 是上次 park 的。
    async fn cancel(
        &self,
        _tool: &str,
        _arguments: &Value,
        _checkpoint: Option<Value>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// `afterTool` 链的注入点（B3 的观察缝；真正的 hook 链走得是 [`run_after_chain`]）。默认原样返回。
    async fn after_tool(&self, _tool: &str, result: ToolExecutionResult) -> ToolExecutionResult {
        result
    }

    /// 嵌套调用（`executeTool()`）的**解析面**：这条会话里工具之间能调哪些工具
    /// （spec §7.1 / §7.3 `agent.callable`）。
    ///
    /// 缺省 `None` = 这个后端不接受嵌套调用（工具拿到 `nested: None`）。`Some` 里没有的名字
    /// = `tool_unavailable` —— 嵌套调用照样建任务、照样结算成错误结果，因为「不可用」也是
    /// 一次调用（spec §7.3）。
    fn callable(&self, _conversation: Id) -> Option<Vec<crate::harness::registry::ToolDecl>> {
        None
    }
}

// ── 事务接缝（#161 2a） ─────────────────────────────────────────────────────

/// `ToolRunRequest::tx`：后端在 `execute` 里需要的**任务域读面 + 事务性写面**（#161 2a）。
///
/// 为什么要有它：`NestedCallHost::execute_tool` 的准入是「立即单独 commit」；Code Mode
/// 需要「run 文档 + snapshot + open-call→nested 子任务 + 槽」**同一个 storage
/// transaction**（票 #161 §6.1：提交成功后 scheduler 才能执行 nested tasks）。宿主把
/// [`TaskRuntime`] 包成这个窄面交给后端 —— 不是整个 runtime：后端不能改任务状态、不能
/// 结算结果（那些仍归任务机器）。
#[async_trait]
pub trait ToolTx: Send + Sync {
    /// 这条工具任务自己（任务域文档的 scope）。
    fn task_id(&self) -> Id;
    /// 它所在的会话。
    fn conversation_id(&self) -> Id;
    /// 注入钟现在几毫秒（deadline / 预算都读它，不读墙钟）。
    fn now_ms(&self) -> i64;
    /// 这次 invocation 是否已被控断（abort / 结束）：宿主进程死了也别再提交。
    fn is_ended(&self) -> bool;
    /// 任务域文档（`NestedCallDoc` / Code Mode 的 `pi.codemode.run` / `pi.codemode.journal`）。
    async fn task_document(
        &self,
        task: Id,
        kind: &str,
        key: &str,
    ) -> Result<Option<crate::StoredDocument>, String>;
    /// 会话域文档（`pi.live`）。
    async fn conversation_document(&self, kind: &str)
        -> Result<Option<crate::StoredDocument>, String>;
    /// 铸一个新 id（随下一批提交落库；见 [`TaskRuntime::mint_id`]）。
    async fn mint_id(&self) -> Result<Id, String>;
    /// **一次 storage transaction**：建 `children`（id 由提交点在锁内铸）+ `writes` +
    /// `writes_of`（拿到铸好的 id 之后才构造依赖它们的写：成员文档 / 槽 / run 文档的
    /// open-call→nested 映射）。返回子任务 id（按入参顺序）。abort mark / invocation
    /// 结束会拒绝整批（一个写都不落）。
    async fn commit_batch(
        &self,
        children: Vec<NewTask>,
        writes: Vec<crate::StorageWrite>,
        writes_of: Box<
            dyn for<'a> FnOnce(&'a crate::session::tasks::MintedIds) -> Result<Vec<crate::StorageWrite>, String>
                + Send,
        >,
    ) -> Result<Vec<Id>, String>;
}

/// [`ToolTx`] 的生产实现：包一层 [`TaskRuntime`]（克隆廉价，持 `Arc`）。
pub struct RuntimeToolTx {
    rt: TaskRuntime,
}

impl RuntimeToolTx {
    pub fn new(rt: TaskRuntime) -> Self {
        Self { rt }
    }
}

#[async_trait]
impl ToolTx for RuntimeToolTx {
    fn task_id(&self) -> Id {
        self.rt.task_id()
    }

    fn conversation_id(&self) -> Id {
        self.rt.conversation_id()
    }

    fn now_ms(&self) -> i64 {
        self.rt.now_ms()
    }

    fn is_ended(&self) -> bool {
        self.rt.is_ended()
    }

    async fn task_document(
        &self,
        task: Id,
        kind: &str,
        key: &str,
    ) -> Result<Option<crate::StoredDocument>, String> {
        self.rt
            .task_document(task, kind, key)
            .await
            .map_err(|error| error.to_string())
    }

    async fn conversation_document(
        &self,
        kind: &str,
    ) -> Result<Option<crate::StoredDocument>, String> {
        self.rt
            .conversation_document(kind)
            .await
            .map_err(|error| error.to_string())
    }

    async fn mint_id(&self) -> Result<Id, String> {
        self.rt.mint_id().await.map_err(|error| error.to_string())
    }

    async fn commit_batch(
        &self,
        children: Vec<NewTask>,
        writes: Vec<crate::StorageWrite>,
        writes_of: Box<
            dyn for<'a> FnOnce(&'a crate::session::tasks::MintedIds) -> Result<Vec<crate::StorageWrite>, String>
                + Send,
        >,
    ) -> Result<Vec<Id>, String> {
        let (_, ids) = self
            .rt
            .spawn_children(children, Vec::new(), writes, |_| None, move |ids| {
                writes_of(ids)
            })
            .await
            .map_err(|error| error.to_string())?;
        Ok(ids.children)
    }
}

// ── hook api 适配 ──────────────────────────────────────────────────────────

/// 把 [`TaskRuntime`] 包成 hook 的 [`HookApi`]（C3）。
struct RuntimeHookApi<'a> {
    rt: &'a TaskRuntime,
}

#[async_trait]
impl HookApi for RuntimeHookApi<'_> {
    fn task_id(&self) -> Id {
        self.rt.task_id()
    }
    fn conversation_id(&self) -> Id {
        self.rt.conversation_id()
    }
    fn now_ms(&self) -> i64 {
        self.rt.now_ms()
    }
    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
    ) -> Result<Option<SignalState>, String> {
        self.rt.read_signal(token, key).await.map_err(|e| e.to_string())
    }
    async fn memo(&self, name: &str, candidate: Value) -> Result<Value, String> {
        self.rt.memo(name, candidate).await.map_err(|e| e.to_string())
    }
    async fn read_memo(&self, name: &str) -> Result<Option<Value>, String> {
        self.rt.read_memo(name).await.map_err(|e| e.to_string())
    }
    async fn snapshot(&self) -> Result<Value, String> {
        Ok(hook_snapshot(
            self.rt.task_id(),
            self.rt.conversation_id(),
            self.rt.now_ms(),
        ))
    }
    async fn doc(&self, kind: &str) -> Result<Option<Value>, String> {
        Ok(self
            .rt
            .conversation_document(kind)
            .await
            .map_err(|error| error.to_string())?
            .map(|document| document.value))
    }
    async fn entry(&self, id: Id) -> Result<Option<Value>, String> {
        let entries = self
            .rt
            .entries(self.rt.conversation_id(), TRANSCRIPT_ENTRY_LIMIT)
            .await
            .map_err(|error| error.to_string())?;
        Ok(entries
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_i64) == Some(id)))
    }
    async fn entries(&self, min: Id, max: Id, limit: usize) -> Result<Vec<Value>, String> {
        let entries = self
            .rt
            .entries(self.rt.conversation_id(), TRANSCRIPT_ENTRY_LIMIT)
            .await
            .map_err(|error| error.to_string())?;
        Ok(entries
            .into_iter()
            .filter(|entry| {
                entry
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id >= min && id <= max)
            })
            .take(limit)
            .collect())
    }
}

fn snapshot_of(rt: &TaskRuntime) -> Value {
    hook_snapshot(rt.task_id(), rt.conversation_id(), rt.now_ms())
}

/// 一条 Harness 自己写的错误结果（`tool_unavailable` / `invalid` / `blocked` / `invalid_park` …），
/// 带 diagnostic code（spec §7.3 ToolDiagnostic）。
fn harness_error_result(code: &str, message: impl Into<String>) -> ToolExecutionResult {
    ToolExecutionResult::error_with_code(code, message)
}

// ── 嵌套调用（`api.executeTool()`） ──────────────────────────────────────────

/// 一次嵌套调用的宿主实现（spec §7.3）。
///
/// 一次提交里建三样：**子任务**（`pi.tool`，owner = 调用方任务）、**成员文档**
/// （`NestedCallDoc`，`{kind:"nested", taskId}`）、**`pi.live.nestedTools` 槽**。三样同批落库：
/// 只落了任务没有槽，「有调用在跑」就没人看得见，`checkpoint_when` 也会永远为假。
///
/// 重放：带同一个 key 再来（同一趟 / replay-safe 重跑 / 唤醒后），先找成员文档 —— 找到同一个
/// 工具同一份参数就复用那个任务，名字或参数不同则 `Err`（spec：throws）。**不重跑子调用**。
pub struct NestedCallHost {
    rt: TaskRuntime,
    /// 调用方（发起 `executeTool()` 的那个 `pi.tool` 任务）。
    task: TaskRecord,
    parent_call_id: String,
    /// 这一趟是被 park 唤醒的：位置不再稳定，key 必须显式（spec §7.3）。
    after_wake: bool,
    /// 调用方是不是 replay-safe：不是的话，嵌套调用跟着 `abandonOnRestart`（spec §5.4）。
    caller_replay: Replay,
    /// 缺省 key 的位置计数（`1`, `2`, ...）：一次 invocation 一个。
    reserved: Mutex<u64>,
}

/// 一份 `StoredDocument` 的文档 id（`record` 是原始记录，id 在它里面）。
fn document_id(document: &crate::StoredDocument) -> Result<Id, String> {
    document
        .record
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("stored document has no id: {}", document.record))
}

/// 一次嵌套调用的子任务（`pi.tool`，owner = 调用方）—— `executeTool()` 与 Code Mode 的
/// 原子准入（#161 2a）共用这一份构造，别两处漂移。
/// 嵌套身份是 `<父 callId>/<key>`（spec §7.3）：**不得**用 pid / 进程内计数 / 到达顺序
/// 当 durable identity。
pub fn nested_child_task(
    conversation: Id,
    parent: Id,
    parent_call_id: &str,
    caller_replay: Replay,
    name: &str,
    arguments: Value,
    key: &str,
    progress: bool,
) -> NewTask {
    let call_id = format!("{parent_call_id}/{key}");
    let spec = ToolCallSpec {
        tool: name.to_string(),
        arguments,
        call_id,
        nested: Some(NestedIdentity {
            parent,
            parent_call_id: parent_call_id.to_string(),
            key: key.to_string(),
            progress,
        }),
        unoffered: false,
    };
    NewTask {
        conversation_id: conversation,
        kind: TOOL_TASK.to_string(),
        version: TOOL_TASK_VERSION,
        input: spec.to_input(),
        owner: Some(parent),
        background: false,
        // 调用方不是 replay-safe 时，嵌套调用跟着 abandonOnRestart（spec §5.4）。
        abandon_on_restart: !caller_replay.is_safe(),
        checkpoint: json!({ "phase": PHASE_CALL }),
    }
}

/// 一次嵌套调用的批量准入成员（[`nested_member_writes`] 的入参）。
pub struct NestedMember<'a> {
    /// 成员文档 id（调用方先 mint）。
    pub member_document_id: Id,
    /// **同批**铸出的子任务 id。
    pub child: Id,
    /// 嵌套调用 key（`c<vm>`）。
    pub key: &'a str,
    /// 工具名。
    pub name: &'a str,
    /// 工具实参（槽上的 `arguments`）。
    pub arguments: &'a Value,
}

/// 一批嵌套调用的「成员文档（`NestedCallDoc`）× N + `pi.live.nestedTools` 槽 × **一条**」写。
/// 成员文档 id 由调用方先 mint；`child` 是**同批**铸出的子任务 id —— 所以这些写只能出现在
/// [`ToolTx::commit_batch`] 的 `writes_of` 里（依赖子任务 id，且必须与子任务同一个
/// storage transaction，#161 2a）。槽合进同一条写（[`admit_nested_slots`]）：对同一份
/// live 快照各出一条 delta 会撞版本接续。
pub fn nested_member_writes(
    members: &[NestedMember<'_>],
    live: &crate::StoredDocument,
    parent: Id,
    parent_call_id: &str,
) -> Result<Vec<crate::StorageWrite>, String> {
    let live_id = document_id(live)?;
    let mut writes = Vec::new();
    let mut slots = Vec::with_capacity(members.len());
    for member in members {
        let call_id = format!("{parent_call_id}/{}", member.key);
        writes.push(StorageWrite::DocumentCreate {
            id: member.member_document_id,
            record: json!({
                "id": member.member_document_id,
                "kind": NESTED_CALL_DOC_KIND,
                "key": member.key,
                "scope": { "kind": "task", "taskId": parent },
            }),
            content: crate::DocumentContent::Base {
                version: 1,
                value: json!({ "kind": "nested", "taskId": member.child }),
            },
        });
        slots.push(NestedToolSlot {
            progress: SlotProgress {
                call_id,
                name: member.name.to_string(),
                status: ToolStatus::Pending,
                output: None,
                dropped_bytes: None,
                dropped_lines: None,
                details: None,
                diagnostics: None,
            },
            parent_call_id: parent_call_id.to_string(),
            parent_task_id: parent,
            task_id: member.child,
            arguments: member.arguments.as_object().cloned().unwrap_or_default(),
            summary: None,
        });
    }
    match crate::harness::live::admit_nested_slots(live_id, live, &slots) {
        Ok(Some(write)) => writes.push(write),
        Ok(None) => {}
        Err(error) => return Err(error.to_string()),
    }
    Ok(writes)
}

/// 某条调用名下（含更深层）的嵌套调用任务 id，按创建序（父先于子）。
///
/// 槽按创建序追加，所以一趟线性扫就能传递到孙辈：先见到的父已经在 `reached` 里。
fn live_descendants(live: &Value, task_id: Id) -> Vec<Id> {
    let Some(slots) = live.get("nestedTools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut reached = vec![task_id];
    let mut out = Vec::new();
    for slot in slots {
        let parent = slot.get("parentTaskId").and_then(Value::as_i64);
        if parent.is_some_and(|parent| reached.contains(&parent)) {
            if let Some(own) = slot.get("taskId").and_then(Value::as_i64) {
                reached.push(own);
                out.push(own);
            }
        }
    }
    out
}

/// 这条调用在 `pi.live` 上的槽写一条状态（`running` / `sleeping` / `waiting`）。
///
/// **状态转换自带一次提交**（D4 #153）：park 一次、唤醒一次，不被节流闸住。嵌套调用按任务 id
/// 认槽，模型发起的调用按 `callId` 认槽；槽不在（生成侧还没摆槽）= 不写。
async fn slot_status_writes(
    rt: &TaskRuntime,
    task: &TaskRecord,
    call_id: &str,
    nested: bool,
    status: ToolStatus,
) -> Result<Vec<crate::StorageWrite>, String> {
    let Some(live) = rt
        .conversation_document(crate::harness::generation::LIVE_KIND)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(Vec::new());
    };
    let live_id = document_id(&live)?;
    let write = if nested {
        set_nested_slot_status(live_id, &live, task.id, status)
    } else {
        set_tool_slot_status(live_id, &live, call_id, status)
    }
    .map_err(|error| error.to_string())?;
    Ok(write.into_iter().collect())
}

/// 一次新的 execute 要进 `running`（spec §8.2）：状态转换提交。嵌套调用顺带把槽的实参换成
/// 修复 / `beforeTool` / 强转之后的那份。
async fn start_slot_writes(
    rt: &TaskRuntime,
    task: &TaskRecord,
    call_id: &str,
    nested: bool,
    arguments: Option<&serde_json::Map<String, Value>>,
) -> Result<Vec<crate::StorageWrite>, String> {
    if !nested {
        return slot_status_writes(rt, task, call_id, false, ToolStatus::Running).await;
    }
    let Some(live) = rt
        .conversation_document(crate::harness::generation::LIVE_KIND)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(Vec::new());
    };
    let live_id = document_id(&live)?;
    let write = start_nested_slot(live_id, &live, task.id, arguments)
        .map_err(|error| error.to_string())?;
    Ok(write.into_iter().collect())
}

impl NestedCallHost {
    fn new(rt: &TaskRuntime, task: &TaskRecord, call_id: String, after_wake: bool, caller_replay: Replay) -> Self {
        Self {
            rt: rt.clone(),
            task: task.clone(),
            parent_call_id: call_id,
            after_wake,
            caller_replay,
            reserved: Mutex::new(0),
        }
    }

    /// 下一个缺省 key（`1`, `2`, ...）。
    fn next_position(&self) -> String {
        let mut next = self.reserved.lock().expect("nested key counter");
        *next += 1;
        next.to_string()
    }

    /// 成员文档 → 已落库的结果（没有 = 还在跑）。
    fn settled_of(value: &Value) -> Result<Option<NestedToolExecutionResult>, String> {
        let Some(result) = value.get("result") else {
            return Ok(None);
        };
        if result.is_null() {
            return Ok(None);
        }
        serde_json::from_value(result.clone())
            .map(Some)
            .map_err(|error| format!("nested call result does not fit its type: {error}"))
    }

    /// 读这次嵌套调用的结果：先看成员文档，再看子任务是不是已经终态。
    ///
    /// 子任务被调度器 faulted / 当孤儿时**没有存储的结果**（终态提交没跑成），上游给一个合成的
    /// `isError` 结果（spec §7.3）。没有它，调用方会永远等一条不会落库的结果。
    async fn stored_result(
        &self,
        record: &TaskRecord,
        document: &Value,
    ) -> Result<Option<NestedToolExecutionResult>, String> {
        if let Some(settled) = Self::settled_of(document)? {
            return Ok(Some(settled));
        }
        if crate::tasks::status(record).map_err(|error| error.to_string())? != crate::tasks::TaskStatus::Terminal {
            return Ok(None);
        }
        let name = tool_input(record).map(|input| input.tool).unwrap_or_default();
        Ok(Some(fallback_nested_result(
            record.id,
            &name,
            crate::tasks::outcome(record),
        )))
    }
}

/// 子任务 faulted / 孤儿时给程序的合成错误结果（spec §7.3 `fallbackResult`）：没有
/// `structuredOutput`，诊断说明为什么没有结果。
fn fallback_nested_result(
    task_id: Id,
    name: &str,
    outcome: Option<&Value>,
) -> NestedToolExecutionResult {
    let state = outcome.and_then(|outcome| outcome.get("status")).and_then(Value::as_str);
    let message = match state {
        Some("faulted") => {
            let error = outcome
                .and_then(|outcome| outcome.get("error"))
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("faulted");
            format!("Tool {name} failed: {error}")
        }
        Some("orphaned") => {
            let reason = outcome
                .and_then(|outcome| outcome.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("orphaned");
            format!("Tool {name} could not resume: {reason}")
        }
        _ => format!("Tool {name} ended without a result"),
    };
    let code = state.unwrap_or("orphaned");
    NestedToolExecutionResult {
        task_id,
        structured_output: None,
        is_error: true,
        details: None,
        diagnostics: vec![json!({ "severity": "error", "message": message, "code": code })],
        usage: None,
        duration_ms: None,
    }
}

#[async_trait]
impl NestedCalls for NestedCallHost {
    async fn execute_tool(
        &self,
        name: &str,
        arguments: Value,
        options: NestedCallOptions,
    ) -> Result<NestedToolCall, String> {
        let key = match options.key.as_deref() {
            Some(key) => {
                check_nested_key(key)?;
                key.to_string()
            }
            None => {
                if self.after_wake {
                    return Err(format!(
                        "tool call {} needs an explicit key for a nested call after a wake",
                        self.parent_call_id
                    ));
                }
                self.next_position()
            }
        };
        let call_id = format!("{}/{key}", self.parent_call_id);
        // 重放：成员文档在就是「这次调用已经建过」。
        if let Some(document) = self
            .rt
            .task_document(self.task.id, NESTED_CALL_DOC_KIND, &key)
            .await
            .map_err(|error| error.to_string())?
        {
            let task_id = document
                .value
                .get("taskId")
                .and_then(Value::as_i64)
                .ok_or_else(|| format!("nested call {call_id} has no taskId in its member"))?;
            let existing = self
                .rt
                .get_task(task_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("nested call {call_id} names a missing task {task_id}"))?;
            let input = tool_input(&existing)?;
            let same = input.nested.is_some() && input.tool == name && input.arguments == arguments;
            if !same {
                return Err(format!(
                    "Nested call {call_id} was already made with another tool or other arguments"
                ));
            }
            return Ok(NestedToolCall {
                task_id,
                call_id,
                key,
                settled: self.stored_result(&existing, &document.value).await?,
            });
        }

        // 新建：一次提交里落子任务 + 成员文档 + 槽。
        let live = self
            .rt
            .conversation_document(crate::harness::generation::LIVE_KIND)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                "nested calls need the conversation's pi.live: start the run first".to_string()
            })?;
        let member_document_id = self.rt.mint_id().await.map_err(|error| error.to_string())?;
        let child = nested_child_task(
            self.task.conversation_id,
            self.task.id,
            &self.parent_call_id,
            self.caller_replay,
            name,
            arguments.clone(),
            &key,
            options.progress,
        );
        let parent = self.task.id;
        let parent_call_id = self.parent_call_id.clone();
        let member_key = key.clone();
        let member_name = name.to_string();
        let member_arguments = arguments.clone();
        let (_, ids) = self
            .rt
            .spawn_children(
                vec![child],
                Vec::new(),
                Vec::new(),
                |_| None,
                move |ids| {
                    let child = *ids
                        .children
                        .first()
                        .ok_or_else(|| "nested call commit minted no task".to_string())?;
                    nested_member_writes(
                        &[crate::tasks::tool::NestedMember {
                            member_document_id,
                            child,
                            key: &member_key,
                            name: &member_name,
                            arguments: &member_arguments,
                        }],
                        &live,
                        parent,
                        &parent_call_id,
                    )
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        let task_id = *ids
            .children
            .first()
            .ok_or_else(|| "nested call commit minted no task".to_string())?;
        Ok(NestedToolCall {
            task_id,
            call_id,
            key,
            settled: None,
        })
    }

    async fn result(&self, key: &str) -> Result<Option<NestedToolExecutionResult>, String> {
        let Some(document) = self
            .rt
            .task_document(self.task.id, NESTED_CALL_DOC_KIND, key)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        let Some(task_id) = document.value.get("taskId").and_then(Value::as_i64) else {
            return Self::settled_of(&document.value);
        };
        let Some(record) = self
            .rt
            .get_task(task_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            // 子任务不见了（被清理 / 从没落库）：按孤儿给合成错误，不让调用方永远等下去。
            return Ok(Some(fallback_nested_result(task_id, "", None)));
        };
        self.stored_result(&record, &document.value).await
    }
}

/// 嵌套调用给程序读的结果（spec §7.3）：没有 `output`、没有 `control`。
///
/// schema-less 工具的「有界输出，collapsed」：一个文本块 → 它的字符串，一个图片 → 自身，
/// 没有 → `""`，其余 → content 列表。
fn nested_result_of(
    task_id: Id,
    entry: &ToolResultEntry,
    structured_output: Option<Value>,
    structured: bool,
    usage: Option<Value>,
    duration_ms: u64,
) -> NestedToolExecutionResult {
    // 声明了 schema 的工具给校验过的 `structuredOutput`；schema-less 的给有界输出（collapsed）。
    //
    // #161 阶段 4（p4a）：**声明了 structured 的工具不做文本折叠**。上游 §7.6：结构化工具的
    // 错误结果「带值时也 resolve」，**不带值时没有 structuredOutput**——把错误文本折成一个
    // 字符串塞进 structuredOutput 是伪造值（`models.*` 能力缺席时正好走这条）。
    let structured_output = if structured {
        structured_output
    } else {
        structured_output.or_else(|| {
            if entry.is_error && entry.content.is_null() {
                None
            } else {
                Some(collapse_output(&entry.content))
            }
        })
    };
    NestedToolExecutionResult {
        task_id,
        structured_output,
        is_error: entry.is_error,
        details: entry.details.clone(),
        diagnostics: entry
            .diagnostics
            .as_ref()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        usage,
        duration_ms: Some(duration_ms),
    }
}

/// schema-less 工具的输出收成程序可读的值（spec §7.3）。
fn collapse_output(content: &Value) -> Value {
    let Some(items) = content.as_array() else {
        return Value::String(String::new());
    };
    match items.as_slice() {
        [] => Value::String(String::new()),
        [only] => match only.get("type").and_then(Value::as_str) {
            Some("text") => only
                .get("text")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
            // 图片：程序拿到 `ImageContent` 本身。
            _ => only.clone(),
        },
        _ => content.clone(),
    }
}

/// 嵌套调用的状态行（spec §7.3 `NestedToolSummary`）：错误标志、耗时、花销、最多 500 字的错误文本。
fn summary_of(result: &NestedToolExecutionResult, output: &Value) -> NestedToolSummary {
    let error = result.is_error.then(|| {
        let text = one_text(output).unwrap_or_default();
        text.chars().take(500).collect::<String>()
    });
    NestedToolSummary {
        is_error: result.is_error,
        duration_ms: result.duration_ms,
        usage: result.usage.clone(),
        error,
    }
}

fn one_text(content: &Value) -> Option<String> {
    let items = content.as_array()?;
    let mut out = String::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) == Some("text") {
            out.push_str(item.get("text").and_then(Value::as_str).unwrap_or_default());
        }
    }
    (!out.is_empty()).then_some(out)
}

// ── 相位运行上下文 ────────────────────────────────────────────────────────

/// 一次 run 从哪续起：`wake` 为什么醒、`checkpoint` 上次 park 存了什么、累积的 details / diagnostics。
#[derive(Clone, Debug, Default)]
struct Resumed {
    wake: Option<Value>,
    checkpoint: Option<Value>,
    details: Option<Value>,
    diagnostics: Option<Value>,
}

/// `parked` / `execute` 唤醒时提交的 intent（带 `wake` + park checkpoint，B3 形状）。
fn woken_intent_checkpoint(
    arguments: Value,
    replay: Replay,
    idempotency_key: &str,
    wake: Option<Value>,
    tool_checkpoint: Option<Value>,
) -> Value {
    let mut value = json!({
        "phase": PHASE_EXECUTE,
        "arguments": arguments,
        "replay": replay.as_str(),
        "idempotencyKey": idempotency_key,
    });
    if let Some(wake) = wake {
        value["wake"] = wake;
    }
    if let Some(checkpoint) = tool_checkpoint {
        value["checkpoint"] = checkpoint;
    }
    value
}

fn parked_checkpoint(
    arguments: Value,
    replay: Replay,
    idempotency_key: &str,
    tool_checkpoint: Option<Value>,
    details: Option<Value>,
    diagnostics: Option<Value>,
) -> Value {
    let mut value = json!({
        "phase": PHASE_PARKED,
        "arguments": arguments,
        "replay": replay.as_str(),
        "idempotencyKey": idempotency_key,
    });
    if let Some(checkpoint) = tool_checkpoint {
        value["checkpoint"] = checkpoint;
    }
    if let Some(details) = details {
        value["details"] = details;
    }
    if let Some(diagnostics) = diagnostics {
        value["diagnostics"] = diagnostics;
    }
    value
}

// ── 相位：call（gate 链 + intent + execute） ────────────────────────────────

/// `call`：C3 的整条 gate 链，再提交 intent 并跑 `execute()`（B3 的 execute/park）。
///
/// 流程：restart_limit → resolve → repair+validate → `beforeTool` 链 → 再 validate → intent →
/// `execute()` → `afterTool` → 落结果 / park。`beforeTool` 返回 `sleep` 时在 gate 上挂起
/// （checkpoint 仍是 `{phase:"call"}`），醒后从顶部重跑本相位。
async fn phase_call(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let call = ToolCall::new(parsed.call_id.clone(), parsed.tool.clone(), parsed.arguments.clone());
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };

    // 请求里没提供这次调用：`tool_unavailable`，**不解析名字、不执行** —— 即使当前表里已经有
    // 同名实现（spec §8.4「A call flagged `unoffered` resolves no tool」）。
    if parsed.unoffered {
        let result = harness_error_result(
            "tool_unavailable",
            format!("Tool {} was not offered to this request", parsed.tool),
        );
        return settle(
            rt, &backend, &hooks, task, &call, &snapshot, &api, result,
            ToolOutcome::Completed,
        )
        .await;
    }

    // 嵌套调用解析在 `agent.callable`（spec §7.3）：后端给了这张表、名字却不在里面 = `tool_unavailable`。
    // 照样建了任务、照样走完闸门链 —— 「不可用」是一次调用的错误结果，不是宿主异常。
    if parsed.nested.is_some() {
        if let Some(callable) = backend.callable(task.conversation_id) {
            if !callable.iter().any(|decl| decl.name == parsed.tool) {
                let result = harness_error_result(
                    "tool_unavailable",
                    format!("Tool {} is not callable by tools", parsed.tool),
                );
                return settle(
                    rt, &backend, &hooks, task, &call, &snapshot, &api, result,
                    ToolOutcome::Completed,
                )
                .await;
            }
        }
    }

    // 到重启上限：不再跑，写 restart_limit 错误结果。
    if limit::cut_off_too_often(rt.restart_limit(), task) {
        let message = limit::tool_cut_off_message(&call.name, task);
        let result = harness_error_result("restart_limit", message);
        return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Failed)
            .await;
    }

    // resolve：工具不在 = tool_unavailable（走过 afterTool 链）。
    let Some(tool) = backend.resolve(&call.name) else {
        let result = harness_error_result(
            "tool_unavailable",
            format!("Tool {} is not available", call.name),
        );
        return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
            .await;
    };

    // repair + validate（第一遍）。
    let repaired = match backend.validate(&tool, &call.arguments) {
        Ok(arguments) => arguments,
        Err(message) => {
            let result = harness_error_result("invalid", message);
            return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                .await;
        }
    };
    let call = ToolCall {
        arguments: repaired,
        ..call
    };

    // ── 决策区（#159 第 4 条）────────────────────────────────────────────
    //
    // `beforeTool` 链可能 await 外部世界（慢审批 / 扩展进程往返），它答的是「这条调用该
    // 怎么办」这个**决策**。决策在写线外跑，落库时用 `commit_if_conversation_unchanged(印章)`：世界在
    // 决策之后变了（信号投递 / abort / 别的轮次推进），这次提交整条作废（`Retry`），从头
    // 重跑一次链 —— 审批读的始终是「它跑的时候的世界」（spec §7.2）。被 abort 掐断则是
    // **丢弃**（`AbortMarked` / `Ended`），不是重试。
    for _ in 0..GATE_DECISION_ATTEMPTS {
        // 已经掐断 / 终态：决策作废，不跑外部链。
        match rt.get_task(rt.task_id()).await.map_err(|error| error.to_string())? {
            None => return Ok(()),
            Some(record) => {
                if record.abort_requested
                    || matches!(status(&record), Ok(TaskStatus::Terminal))
                {
                    return Ok(());
                }
            }
        }
        // 印章在读世界**之前**取：这两步之间落了库就是一次保守的重试（会话级，`#160` E 收尾：
        // 别的会话提交不作废这条决策）。
        let based_on = rt.conversation_world().await.map_err(|error| error.to_string())?;

        // beforeTool 链（外部世界）。
        let before = match run_before_chain(&hooks, call.clone(), &snapshot, &api).await {
            Ok(before) => before,
            Err(HookError::Aborted(message)) => return Err(message),
            Err(HookError::Ordinary(message)) => {
                // 理论上 run_before_chain 已把普通 throw 变成 block；兜底。
                let result = harness_error_result("blocked", format!("Tool call blocked: {message}"));
                return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                    .await;
            }
        };
        let call = before.call;
        match before.decision {
            Decision::Block(text) => {
                let result = harness_error_result("blocked", format!("Tool call blocked: {text}"));
                return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                    .await;
            }
            Decision::Sleep(gate) => match park_at_gate(
                rt, &backend, &hooks, task, &call, &snapshot, &api, gate, based_on,
            )
            .await?
            {
                GateOutcome::Settled => return Ok(()),
                GateOutcome::Retry => continue,
            },
            Decision::Pass | Decision::ReplaceArguments(_) => {}
        }

        // 再 validate（参数可能被替换过）。
        let final_arguments = match backend.validate(&tool, &call.arguments) {
            Ok(arguments) => arguments,
            Err(message) => {
                let result = harness_error_result("invalid", message);
                return settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Completed)
                    .await;
            }
        };

        // intent：提交 execute checkpoint（之后 beforeTool 永不再跑）。槽在同一次提交里进
        // `running`（spec §8.2：状态转换自带一次提交，不被节流闸住）；嵌套调用的槽顺带换成
        // 实际跑的实参。
        let key = idempotency_key(task);
        let checkpoint = effect::execute_checkpoint(final_arguments.clone(), tool.replay, key);
        let extra = start_slot_writes(
            rt,
            task,
            &call.call_id,
            parsed.nested.is_some(),
            final_arguments.as_object(),
        )
        .await?;
        match rt
            .commit_if_conversation_unchanged(based_on, Some(NextState::Running { checkpoint }), extra)
            .await
        {
            Ok(_) => {}
            Err(CommitError::Retry { .. }) => continue,
            // 决策被掐断 / 任务已经不在这一刻的世界里：丢弃，让 run 循环按 mark 收尾。
            Err(CommitError::AbortMarked)
            | Err(CommitError::Ended)
            | Err(CommitError::Terminal)
            | Err(CommitError::NotRunning(_)) => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }

        let call = ToolCall {
            arguments: final_arguments,
            ..call
        };
        return run_and_finish(&backend, &hooks, task, rt, &call, &snapshot, &api, Resumed::default())
            .await;
    }
    Err(format!(
        "Tool call {} kept being re-decided: the world moved {GATE_DECISION_ATTEMPTS} times while the gate chain ran",
        call.call_id
    ))
}

/// 一次 gate 决策的结局：落了 / 世界变了要重决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateOutcome {
    /// 已经落了提交（睡在 gate 上），或者落成了错误结果（`invalid_park`）。
    Settled,
    /// 决策之后世界又落了库：一个写都没落，相位从头重跑一次 gate 链。
    Retry,
}

/// 在一个 gate 上挂起：任务提交 `sleeping`、checkpoint `{phase:"call"}`。非法 park（既无
/// `until` 又无 signals）走 `invalid_park`，像 block 一样结算。
///
/// `based_on` 是 gate 链**之前**取的决策区印章：这个 `sleeping` 决策基于那版世界；世界变了
/// （信号投递 / abort / 别的提交）就不落这条决策，交回 [`GateOutcome::Retry`]。
#[allow(clippy::too_many_arguments)]
async fn park_at_gate(
    rt: &TaskRuntime,
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    gate: GateSleep,
    based_on: crate::session::ConversationStamp,
) -> Result<GateOutcome, String> {
    if !gate.is_valid() {
        let result = harness_error_result(
            "invalid_park",
            format!(
                "Tool call {} cannot wait at its gates: sleep needs an until or a signal",
                call.call_id
            ),
        );
        return settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Completed)
            .await
            .map(|()| GateOutcome::Settled);
    }
    let checkpoint = json!({ "phase": PHASE_CALL });
    let parsed = tool_input(task)?;
    // 槽在 park 的这次提交里换成 `sleeping`（spec §8.2 / D4 #153）。
    let extra = slot_status_writes(
        rt,
        task,
        &call.call_id,
        parsed.nested.is_some(),
        ToolStatus::Sleeping,
    )
    .await?;
    let next = NextState::Sleeping {
        checkpoint,
        until: gate.until,
        signals: gate.signals,
    };
    match rt.commit_if_conversation_unchanged(based_on, Some(next), extra).await {
        Ok(_) => Ok(GateOutcome::Settled),
        Err(CommitError::Retry { .. }) => Ok(GateOutcome::Retry),
        // 决策被掐断 / 任务已经不在这一刻的世界里：丢弃，交回 run 循环按 mark 收尾。
        Err(CommitError::AbortMarked)
        | Err(CommitError::Ended)
        | Err(CommitError::Terminal)
        | Err(CommitError::NotRunning(_)) => Ok(GateOutcome::Settled),
        Err(error) => {
            // 睡眠 / 等待的规则被 commit 拒绝：`invalid_park`（spec §7.3）。
            let result = harness_error_result(
                "invalid_park",
                format!("Tool call {} cannot wait at its gates: {error}", call.call_id),
            );
            settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Completed)
                .await
                .map(|()| GateOutcome::Settled)
        }
    }
}

// ── 相位：parked（工具内部 park 唤醒） ──────────────────────────────────────

/// `parked`：工具内部 park 后的唤醒。带 `wake` / 上次 park 的 `checkpoint` 提交 intent，再跑
/// `execute()`。**不再跑 beforeTool 链**（intent 已落库）。
async fn phase_parked(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let arguments = cp.get("arguments").cloned().unwrap_or(parsed.arguments.clone());
    let replay = backend.replay(&parsed.tool);
    let idem = cp
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| idempotency_key(task));
    let wake = task.state.get("wake").cloned();
    let tool_checkpoint = cp.get("checkpoint").cloned();
    let details = cp.get("details").cloned();
    let diagnostics = cp.get("diagnostics").cloned();
    // 唤醒时实现已经没了（卸载 / deselect / tools filter 收窄）：`tool_unavailable` 错误结果，
    // **不跑 `cancel`** —— 这次调用已经不是「在跑的工作」了；它名下不再有人监督的工作按 aborted
    // 处理（spec §8.4 `parked`）。这里不提交 intent：没有谁能执行它。
    if backend.resolve(&parsed.tool).is_none() {
        let hooks = hooks_reg.hooks_for(task.conversation_id);
        let snapshot = snapshot_of(rt);
        let api = RuntimeHookApi { rt };
        let call = ToolCall::new(parsed.call_id, parsed.tool, arguments);
        let result = harness_error_result(
            "tool_unavailable",
            format!("Tool {} is not available", call.name),
        );
        return settle(
            rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Failed,
        )
        .await;
    }
    let intent = woken_intent_checkpoint(
        arguments.clone(),
        replay,
        &idem,
        wake.clone(),
        tool_checkpoint.clone(),
    );
    rt.commit(Some(NextState::Running { checkpoint: intent }), {
        start_slot_writes(
            rt,
            task,
            &parsed.call_id,
            parsed.nested.is_some(),
            arguments.as_object(),
        )
        .await?
    })
    .await
    .map_err(|error| error.to_string())?;
    let call = ToolCall::new(parsed.call_id, parsed.tool, arguments);
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };
    run_and_finish(
        &backend,
        &hooks,
        task,
        rt,
        &call,
        &snapshot,
        &api,
        Resumed {
            wake,
            checkpoint: tool_checkpoint,
            details,
            diagnostics,
        },
    )
    .await
}

// ── 相位：execute（恢复） ───────────────────────────────────────────────────

/// `execute`：只由恢复进入。replay-safe 重跑；否则（woken 先 `cancel`）记 `interrupted`。
/// **不跑 beforeTool 链**（intent 已落库）。
async fn phase_execute(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let arguments = cp.get("arguments").cloned().unwrap_or(parsed.arguments.clone());
    let stored_replay = cp
        .get("replay")
        .and_then(Value::as_str)
        .and_then(Replay::parse)
        .unwrap_or(Replay::Unsafe);
    let current_replay = backend.replay(&parsed.tool);
    let wake = cp.get("wake").cloned();
    let tool_checkpoint = cp.get("checkpoint").cloned();
    let resolves = backend.resolve(&parsed.tool).is_some();
    let call = ToolCall::new(parsed.call_id, parsed.tool, arguments);
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };
    // 「当前策略」按 `call` 的解析面算：解析不到工具 = 当前策略不可知，**按 unsafe 处理**，
    // 走 `interrupted`（崩溃在 execute 中途、重开时实现消失，spec §8.4 / 票 #157 §4 第 5 条）——
    // 不能一律改写成 `tool_unavailable`：那次副作用可能已经发生了。
    if resolves && stored_replay.is_safe() && current_replay.is_safe() {
        // park 前的崩溃：replay-safe 重跑（幂等键已落库，外部副作用靠它去重）。
        run_and_finish(
            &backend,
            &hooks,
            task,
            rt,
            &call,
            &snapshot,
            &api,
            Resumed {
                wake,
                checkpoint: tool_checkpoint,
                details: None,
                diagnostics: None,
            },
        )
        .await
    } else {
        // replay-unsafe（或策略变了）：绝不重跑。woken 的先清外部工作。
        if wake.is_some() {
            let _ = backend
                .cancel(&call.name, &call.arguments, tool_checkpoint.clone())
                .await;
        }
        let result = harness_error_result(
            "tool_interrupted",
            format!(
                "Tool {} was interrupted while executing; it was not run again (replay=unsafe)",
                call.name
            ),
        );
        settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Interrupted)
            .await
    }
}

// ── 跑一次 execute 并按返回收场 ────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_and_finish(
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    rt: &TaskRuntime,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    resumed: Resumed,
) -> Result<(), String> {
    // 嵌套调用的入口：后端说得出 `agent.callable` 才给 `executeTool()`（spec §7.3）。
    let nested: Option<Arc<dyn NestedCalls>> = backend
        .callable(task.conversation_id)
        .map(|_| {
            Arc::new(NestedCallHost::new(
                rt,
                task,
                call.call_id.clone(),
                resumed.wake.is_some(),
                backend.replay(&call.name),
            )) as Arc<dyn NestedCalls>
        });
    let request = ToolRunRequest {
        tool: call.name.clone(),
        arguments: call.arguments.clone(),
        idempotency_key: idempotency_key(task),
        wake: resumed.wake.clone(),
        checkpoint: resumed.checkpoint.clone(),
        details: resumed.details.clone(),
        diagnostics: resumed.diagnostics.clone(),
        call_id: call.call_id.clone(),
        nested,
        // #161 2a：事务接缝（子任务 + 文档 + 槽同一个 storage transaction）。
        tx: Some(Arc::new(RuntimeToolTx::new(rt.clone()))),
    };
    let returned = match backend.execute(request).await {
        Ok(returned) => returned,
        Err(message) => {
            let result = harness_error_result("tool_error", message);
            return settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Failed)
                .await;
        }
    };
    match returned {
        ToolRun::Result(result) => {
            let result = merge_carried(result, &resumed);
            settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Completed).await
        }
        ToolRun::ResultWithWrites { result, writes } => {
            // #161 2a：额外写随终态结果的**同一个提交**落库（票 §6.3 的最终原子边界）。
            let result = merge_carried(result, &resumed);
            settle_with_writes(
                rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Completed, writes,
            )
            .await
        }
        ToolRun::Park {
            park,
            details,
            diagnostics,
        } => {
            let parsed = match validate_park(rt, task, &park).await {
                Ok(parsed) => parsed,
                Err(message) => {
                    let result = harness_error_result("invalid_park", message);
                    return settle(
                        rt,
                        backend,
                        hooks,
                        task,
                        call,
                        snapshot,
                        api,
                        result,
                        ToolOutcome::Failed,
                    )
                    .await;
                }
            };
            let details = details.or_else(|| resumed.details.clone());
            let diagnostics = concat_diagnostics(resumed.diagnostics.clone(), diagnostics);
            let replay = backend.replay(&call.name);
            let parked = parked_checkpoint(
                call.arguments.clone(),
                replay,
                &idempotency_key(task),
                parsed.tool_checkpoint(),
                details,
                diagnostics,
            );
            let status = match &parsed {
                ValidPark::Sleep { .. } => ToolStatus::Sleeping,
                ValidPark::Wait { .. } => ToolStatus::Waiting,
            };
            // 槽在 park 的这次提交里换成 `sleeping` / `waiting`（spec §8.2 / D4 #153）。
            let extra = slot_status_writes(
                rt,
                task,
                &call.call_id,
                tool_input(task)?.nested.is_some(),
                status,
            )
            .await?;
            let next = match parsed {
                ValidPark::Sleep {
                    until, signals, ..
                } => NextState::Sleeping {
                    checkpoint: parked,
                    until,
                    signals,
                },
                ValidPark::Wait { on, policy, .. } => NextState::Waiting {
                    checkpoint: parked,
                    on,
                    policy,
                },
            };
            match rt.commit(Some(next), extra).await {
                Ok(_) => Ok(()),
                Err(crate::tasks::state::CommitError::AbortMarked) => {
                    // park 的 commit 因为期间被 abort 标记而拒绝：用**这份从未存储的** park checkpoint
                    // 清一次外部工作，然后结束（第一次跑不再由 abort handler 跑 cancel）。
                    let _ = backend
                        .cancel(&call.name, &call.arguments, parsed_tool_checkpoint(&park))
                        .await;
                    Ok(())
                }
                Err(crate::tasks::state::CommitError::Task(
                    crate::tasks::state::TaskError::Shape(message),
                )) => {
                    // 睡眠 / 等待的规则被 commit 拒绝：`invalid_park`（spec §7.3）。
                    let result = harness_error_result("invalid_park", message);
                    settle(rt, backend, hooks, task, call, snapshot, api, result, ToolOutcome::Failed)
                        .await
                }
                Err(error) => Err(error.to_string()),
            }
        }
    }
}

/// 把前几趟累积的 details / diagnostics 合进这一趟的 result。
fn merge_carried(result: ToolExecutionResult, resumed: &Resumed) -> ToolExecutionResult {
    let mut result = result;
    if result.details.is_none() {
        result.details = resumed.details.clone();
    }
    result.diagnostics = concat_diagnostics(resumed.diagnostics.clone(), result.diagnostics);
    result
}

fn concat_diagnostics(carried: Option<Value>, new: Option<Value>) -> Option<Value> {
    let mut out = Vec::new();
    for value in [carried, new].into_iter().flatten() {
        if let Some(items) = value.as_array() {
            out.extend(items.iter().cloned());
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Array(out))
    }
}

/// 一次终态提交：先过 B3 的 [`ToolBackend::after_tool`] 观察缝，再走 C3 的 `afterTool` 链
/// （`restartLimit` 之后不再跑），最后落 `pi.tool-result` 与终态 record。
#[allow(clippy::too_many_arguments)]
async fn settle(
    rt: &TaskRuntime,
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    result: ToolExecutionResult,
    outcome: ToolOutcome,
) -> Result<(), String> {
    settle_with_writes(
        rt, backend, hooks, task, call, snapshot, api, result, outcome, Vec::new(),
    )
    .await
}

/// [`settle`] + 随这次终态**同一批提交**的额外写（#161 2a：Code Mode 的 run/journal 终态、
/// 将来的 store 写）。写进 [`ToolFinishPlan::extra`]，与结果 entry / 终态 record 同一个
/// storage transaction。
#[allow(clippy::too_many_arguments)]
async fn settle_with_writes(
    rt: &TaskRuntime,
    backend: &Arc<dyn ToolBackend>,
    hooks: &[Arc<dyn ToolHook>],
    task: &TaskRecord,
    call: &ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
    result: ToolExecutionResult,
    outcome: ToolOutcome,
    extra_writes: Vec<StorageWrite>,
) -> Result<(), String> {
    // B3 的 afterTool 观察缝。
    let result = backend.after_tool(&call.name, result).await;
    let mut entry = ToolResultEntry {
        tool_call_id: call.call_id.clone(),
        tool_name: call.name.clone(),
        content: result.content,
        details: result.details,
        is_error: result.is_error,
        diagnostics: result.diagnostics,
        usage: result.usage,
    };
    // C3 的 afterTool 结果替换链（过了 restartLimit 后不再跑）。
    if limit::after_tool_runs(rt.restart_limit(), task) {
        entry = run_after_chain(hooks, call, entry, snapshot, api)
            .await
            .map_err(|error| error.to_string())?;
    }
    let parsed = tool_input(task)?;
    // 结算前给它名下的**活**嵌套调用打 abort 标记（spec §7.3）：它们先报进槽里，槽才随这次结算
    // 离开 `pi.live`。标记与结算写进**同一批**（不另开一个窗口），所以不会出现「调用方已终态、
    // 子调用还在跑」。调用方自有工作没排干时 `completing` hold 会先接住终态（spec §5.5 rule 4）。
    let mut abort_marks = Vec::new();
    if let Some(live) = rt
        .conversation_document(crate::harness::generation::LIVE_KIND)
        .await
        .map_err(|error| error.to_string())?
    {
        for id in live_descendants(&live.value, task.id) {
            let Some(record) = rt.get_task(id).await.map_err(|error| error.to_string())? else {
                continue;
            };
            if status(&record).map_err(|error| error.to_string())? == TaskStatus::Terminal
                || record.abort_requested
            {
                continue;
            }
            let marked = crate::tasks::set_abort_mark(&record, None)
                .map_err(|error| error.to_string())?;
            abort_marks.push(StorageWrite::Task(
                serde_json::to_value(&marked).map_err(|error| error.to_string())?,
            ));
        }
    }
    let Some(nested) = parsed.nested.clone() else {
        // 模型发起的调用：追加结果 entry；同一批里把它名下的嵌套槽删掉（结果文档随任务域退役），
        // 槽的 `done` + `entry` 也进同一批（#160 A：spec §8.4 结果提交 marks the slot done）。
        let mut extra = abort_marks;
        // #161 2a：后端随结果同批提交的额外写（run/journal 终态）在这里进同一批。
        extra.extend(extra_writes);
        // #160 A：快照在提交前读一份 —— 槽收尾（done + entry + 名下嵌套槽删除，同一份
        // draft）由提交点在铸出 entry id 之后拼进这一批。
        let live = rt
            .conversation_document(crate::harness::generation::LIVE_KIND)
            .await
            .map_err(|error| error.to_string())?;
        let slot = live.as_ref().and_then(|live| {
            document_id(live).ok().map(|live_id| {
                crate::session::tasks::ToolSlotFinish {
                    live: live_id,
                    call_id: call.call_id.clone(),
                    snapshot: live.clone(),
                    nested_parent: Some(task.id),
                }
            })
        });
        let plan = ToolFinishPlan {
            result: entry,
            outcome,
            submission: None,
            receipt: ToolReceipt::Model,
            extra,
            control: result.control.clone(),
            slot,
        };
        rt.finish_tool(plan).await.map_err(|error| error.to_string())?;
        return Ok(());
    };

    // 嵌套调用（spec §7.3）：**不追加 entry**；结果写进调用方的 `NestedCallDoc` 成员，
    // 槽在同一批里收尾（`done` + 状态行）。回执是 `{kind:"nested"}`。
    let started = task.started_at.unwrap_or_else(|| rt.now_ms());
    let duration_ms = (rt.now_ms() - started).max(0) as u64;
    // 这条工具是不是声明了 `structuredOutputSchema`（声明面来自 `agent.callable`）。
    let structured = backend
        .callable(task.conversation_id)
        .and_then(|decls| decls.into_iter().find(|decl| decl.name == call.name))
        .map(|decl| decl.structured)
        .unwrap_or(false);
    let nested_result = nested_result_of(
        task.id,
        &entry,
        result.structured_output.clone(),
        structured,
        entry.usage.clone(),
        duration_ms,
    );
    let member = rt
        .task_document(nested.parent, NESTED_CALL_DOC_KIND, &nested.key)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "nested call {} has no member document under task {}",
                call.call_id, nested.parent
            )
        })?;
    let member_id = document_id(&member)?;
    let mut extra = abort_marks;
    extra.extend(extra_writes);
    extra.push(StorageWrite::DocumentChange {
        id: member_id,
        content: crate::DocumentContent::Base {
            version: member.version + 1,
            value: json!({
                "kind": "nested",
                "taskId": task.id,
                "result": nested_result,
            }),
        },
    });
    if nested.progress {
        if let Some(live) = rt
            .conversation_document(crate::harness::generation::LIVE_KIND)
            .await
            .map_err(|error| error.to_string())?
        {
            let summary = summary_of(&nested_result, &entry.content);
            let live_id = document_id(&live)?;
            if let Some(write) = finish_nested_slot(live_id, &live, task.id, &summary)
                .map_err(|error| error.to_string())?
            {
                extra.push(write);
            }
        }
    }
    let plan = ToolFinishPlan::nested(entry, outcome, nested.parent, nested.key.clone(), extra);
    rt.finish_tool(plan).await.map_err(|error| error.to_string())?;
    Ok(())
}

// ── park 形状 / 语义校验 ──────────────────────────────────────────────────

enum ValidPark {
    Sleep {
        tool_checkpoint: Option<Value>,
        until: Option<u64>,
        signals: Vec<SignalKey>,
    },
    Wait {
        tool_checkpoint: Option<Value>,
        on: Vec<Id>,
        policy: JoinPolicy,
    },
}

impl ValidPark {
    fn tool_checkpoint(&self) -> Option<Value> {
        match self {
            ValidPark::Sleep { tool_checkpoint, .. } | ValidPark::Wait { tool_checkpoint, .. } => {
                tool_checkpoint.clone()
            }
        }
    }
}

fn parsed_tool_checkpoint(park: &Value) -> Option<Value> {
    park.get("checkpoint").cloned()
}

const RESULT_FIELDS: [&str; 7] = [
    "output",
    "structuredOutput",
    "isError",
    "details",
    "diagnostics",
    "usage",
    "control",
];

/// 校验 park 的形状与语义（spec §7.3 `parkError` + §5.6/§5.7 睡眠规则 + §7.3 wait 所有权）。
async fn validate_park(
    rt: &TaskRuntime,
    task: &TaskRecord,
    park: &Value,
) -> Result<ValidPark, String> {
    let Some(object) = park.as_object() else {
        return Err(format!("a park must be an object, got {park}"));
    };
    let kind = object.get("kind").and_then(Value::as_str);
    let kind = match kind {
        Some(kind @ ("sleep" | "wait")) => kind,
        other => return Err(format!("a park's kind is sleep or wait, not {other:?}")),
    };
    if let Some(field) = RESULT_FIELDS.iter().find(|field| object.contains_key(**field)) {
        return Err(format!("a park has no result field, but this one has {field}"));
    }
    let has_sleep = object.contains_key("until") || object.contains_key("signals");
    let has_wait = object.contains_key("on");
    if has_sleep && has_wait {
        return Err("a park cannot be both sleep and wait".to_string());
    }
    let tool_checkpoint = object.get("checkpoint").cloned();
    match kind {
        "sleep" => {
            let until = object.get("until").and_then(Value::as_u64);
            let signals = parse_signals(object.get("signals"))?;
            if until.is_none() && signals.is_empty() {
                return Err("a sleep park needs until, a non-empty signals list, or both".to_string());
            }
            Ok(ValidPark::Sleep {
                tool_checkpoint,
                until,
                signals,
            })
        }
        _ => {
            let on = parse_ids(object.get("on"))?;
            if on.is_empty() {
                return Err("a wait park needs a non-empty `on` list".to_string());
            }
            let policy = object
                .get("policy")
                .and_then(Value::as_str)
                .and_then(JoinPolicy::parse)
                .ok_or_else(|| "a wait park needs a valid policy".to_string())?;
            for member in &on {
                let owned = rt
                    .get_task(*member)
                    .await
                    .map_err(|error| error.to_string())?
                    .map(|record| record.owner == Some(task.id))
                    .unwrap_or(false);
                if !owned {
                    return Err(format!("task {member} is not owned by the call"));
                }
            }
            Ok(ValidPark::Wait {
                tool_checkpoint,
                on,
                policy,
            })
        }
    }
}

fn parse_signals(value: Option<&Value>) -> Result<Vec<SignalKey>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("a sleep park's signals must be an array".to_string());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let key: SignalKey = serde_json::from_value(item.clone())
            .map_err(|error| format!("bad signal key {item}: {error}"))?;
        out.push(key);
    }
    Ok(out)
}

fn parse_ids(value: Option<&Value>) -> Result<Vec<Id>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("a wait park's `on` must be an array".to_string());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .as_i64()
            .ok_or_else(|| format!("a wait park's `on` holds a non-id: {item}"))?;
        out.push(id);
    }
    Ok(out)
}

// ── abort ─────────────────────────────────────────────────────────────────

/// abort handler：park 期间被停、醒来后再次 park 前被掐断 → `cancel`；第一次跑在 park 前被掐断则不跑。
/// 然后提交一条 `aborted` 错误结果（过 `afterTool` 链）。
async fn tool_abort(
    backend: Arc<dyn ToolBackend>,
    hooks_reg: Arc<dyn ToolHookRegistry>,
    task: &TaskRecord,
    rt: &TaskRuntime,
) -> Result<(), String> {
    let parsed = tool_input(task)?;
    let cp = checkpoint(task).cloned().unwrap_or(Value::Null);
    let phase = cp
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or(PHASE_CALL)
        .to_string();
    let arguments = cp.get("arguments").cloned().unwrap_or(parsed.arguments.clone());
    let stored_park_checkpoint = cp.get("checkpoint").cloned();
    let woken = cp.get("wake").is_some();
    // 只有「真的 park 过」（parked）或「醒来的那次执行被掐断」（execute + wake）才清外部工作。
    let should_cancel = phase == PHASE_PARKED || (phase == PHASE_EXECUTE && woken);
    if should_cancel {
        let _ = backend
            .cancel(&parsed.tool, &arguments, stored_park_checkpoint)
            .await;
    }
    let call = ToolCall::new(parsed.call_id, parsed.tool, arguments);
    let hooks = hooks_reg.hooks_for(task.conversation_id);
    let snapshot = snapshot_of(rt);
    let api = RuntimeHookApi { rt };
    let result = harness_error_result("aborted", format!("Tool {} was aborted while {phase}", call.name));
    settle(rt, &backend, &hooks, task, &call, &snapshot, &api, result, ToolOutcome::Aborted).await
}

// ── TaskSpec 装配 ─────────────────────────────────────────────────────────

/// 构造 `pi.tool` 的 [`TaskSpec`]（版本 4）：三个相位（`call` / `execute` / `parked`）+ abort handler。
pub fn tool_spec(
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn ToolHookRegistry>,
) -> Arc<TaskSpec> {
    fn phase_of<F>(
        backend: Arc<dyn ToolBackend>,
        hooks: Arc<dyn ToolHookRegistry>,
        f: F,
    ) -> Arc<dyn PhaseHandler>
    where
        F: Fn(Arc<dyn ToolBackend>, Arc<dyn ToolHookRegistry>, TaskRecord, TaskRuntime) -> HandlerFut
            + Send
            + Sync
            + 'static,
    {
        Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
            let backend = backend.clone();
            let hooks = hooks.clone();
            f(backend, hooks, task, rt)
        }))
    }

    let phases = vec![
        (
            PHASE_CALL.to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_call(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_EXECUTE.to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_execute(b, h, &task, &rt).await })
            }),
        ),
        (
            PHASE_PARKED.to_string(),
            phase_of(backend.clone(), hooks.clone(), |b, h, task, rt| {
                Box::pin(async move { phase_parked(b, h, &task, &rt).await })
            }),
        ),
    ];

    let abort: Arc<dyn AbortHandler> = Arc::new(FnAbort({
        let backend = backend.clone();
        let hooks = hooks.clone();
        move |task: TaskRecord, rt: TaskRuntime| -> HandlerFut {
            let backend = backend.clone();
            let hooks = hooks.clone();
            Box::pin(async move { tool_abort(backend, hooks, &task, &rt).await })
        }
    }));

    Arc::new(TaskSpec::new(TOOL_TASK, TOOL_TASK_VERSION, phases, abort))
}

/// 把 `pi.tool` 装进一个只含它的静态 registry（判据 / 单任务驱动）。
pub fn tool_registry(
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn ToolHookRegistry>,
) -> Arc<dyn TaskRegistry> {
    Arc::new(StaticRegistry::new(vec![tool_spec(backend, hooks)]))
}

/// 同 [`tool_registry`]，但装上释放闸门（#161 窗口 8：reserve 前先读 parent 的持久 deadline）。
pub fn tool_registry_with_gate(
    backend: Arc<dyn ToolBackend>,
    hooks: Arc<dyn ToolHookRegistry>,
    gate: Arc<dyn crate::tasks::ReleaseGate>,
) -> Arc<dyn TaskRegistry> {
    Arc::new(StaticRegistry::new(vec![tool_spec(backend, hooks)]).with_release_gate(gate))
}

// ── 驱动一条工具任务（B3 便利函数） ────────────────────────────────────────

/// 一条工具任务的收场。`outcome.status` 是 `completed` / `failed` / `aborted`。
#[derive(Clone, Debug)]
pub struct ToolTaskOutcome {
    pub outcome: Value,
    pub entry_id: Option<Id>,
}

/// 把一条 `pi.tool` 任务从当前 checkpoint 驱动到**稳定**（终态 / 睡眠 / 等待）。
pub async fn drive_to_stable(
    scheduler: &Arc<Scheduler>,
    task_id: Id,
    _clock: Arc<dyn Clock>,
) -> Result<TaskRecord, String> {
    loop {
        let record = scheduler
            .host()
            .load(task_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("tool task {task_id} disappeared"))?;
        let st = status(&record).map_err(|error| error.to_string())?;
        match st {
            TaskStatus::Terminal | TaskStatus::Sleeping | TaskStatus::Waiting
            | TaskStatus::Completing => return Ok(record),
            TaskStatus::Pending | TaskStatus::Running => {
                scheduler
                    .run_task_now(task_id, crate::tasks::runtime::InvocationMode::Run)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
    }
}

/// 从一条终态记录读收场。
pub fn outcome_of(record: &TaskRecord) -> ToolTaskOutcome {
    let outcome = record.state.get("outcome").cloned().unwrap_or(Value::Null);
    let entry_id = outcome
        .get("result")
        .and_then(|result| result.get("entryId"))
        .and_then(Value::as_i64);
    ToolTaskOutcome { outcome, entry_id }
}

/// 建一条 `pi.tool` 任务（版本 4，checkpoint `{phase:"call"}`）。
pub async fn start(
    scheduler: &Arc<Scheduler>,
    conversation_id: Id,
    spec: &ToolCallSpec,
) -> Result<Id, String> {
    let task = scheduler
        .host()
        .create(NewTask {
            conversation_id,
            kind: TOOL_TASK.to_string(),
            version: TOOL_TASK_VERSION,
            input: spec.to_input(),
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint: json!({ "phase": PHASE_CALL }),
        })
        .await
        .map_err(|error: TaskHostError| error.to_string())?;
    Ok(task.id)
}

// ── 空后端（装配占位，C3） ────────────────────────────────────────────────

/// 一个什么都不做的后端（没有工具）。装配占位用。
pub struct EmptyBackend;

#[async_trait]
impl ToolBackend for EmptyBackend {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Unsafe
    }
    fn resolve(&self, _name: &str) -> Option<ResolvedTool> {
        None
    }
    fn validate(&self, _tool: &ResolvedTool, _arguments: &Value) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn execute(&self, _request: ToolRunRequest) -> Result<ToolRun, String> {
        Err("empty backend cannot execute tools".to_string())
    }
}
