//! `pi.live`：正在跑的那一轮生成 / 工具 / 压缩的可呈现状态。
//!
//! 上游：`packages/durable/src/harness/live.ts`（452 行）。这里落**类型面 + 九个 draft 变更函数 +
//! `checkpoint_when`**；上游那份里与本库无关的（`defineDoc` 的地址盖章、`renameReason` 迁移、
//! 任务类型判定那组）不落，理由写在各条下面。
//!
//! ## 这些函数不提交
//!
//! 九个函数都只改 `Draft<LiveState>` / `&mut LiveState`，**不碰 `Session`**（上游签名同样只拿
//! `Tx` + `Draft`）。所以 `pi.live` 的提交点在调用方 —— 工具执行层、调度层、`generation.rs`。
//! 这条不是随口说的：书签类变更**没有自家节拍**（`docs/storage.md` §6），必须**每次状态转换自带
//! 一次提交**，不许攒到下一次别的事件（一个跑 60 秒的 `bash` 期间没有别的事件，攒就等于客户端
//! 60 秒看不见这个工具）。
//!
//! **D4 #153 已兑现的那一半**：`turn.rs` 的工具环按 [`admit_tool_slots`] → 每调用
//! [`start_tool_slot`] → 节流 [`append_tool_output`] → [`finish_tool_slot`] →
//! [`end_tool_slots`] 逐次提交；generation 的 attempt / retry / deferred / 终态各已有提交点
//! （`harness::generation::classify`、`tasks::generation`）。嵌套槽的写入点随 B4 #141 落
//! （本库的 `tool_slot` / `finish_slot` 已对称支持两种槽）；`sleeping` / `waiting` 的写入点
//! 随工具 park 接线落（B3 的 `pi.tool` 任务相位），五值状态先补齐。
//!
//! ## 字段名
//!
//! 一律照上游 `camelCase`（`callId` / `droppedBytes` / `taskId` / `pollAt` / `parentTaskId` …），
//! `Option` 为 `None` 时整个键不出现；`unoffered` 只在 `true` 时出现（上游是字面量 `true`，不是
//! 布尔）。`ToolSlot` 与 `NestedToolSlot` 共用的那截写成 [`SlotProgress`] 并用 `flatten` 展开 ——
//! 上游是 TS 的交叉类型，Rust 没有交叉类型，而**两处各自抄一遍**会让 `finish_slot`/`clear_progress`
//! 需要两个几乎一样的实现，那才是真坑。
//!
//! ## 刻意不落的三件
//!
//! - **`LiveDoc.version = 3` 与它的 `migrate`**：本库的文档记录没有 per-document 版本号
//!   （`DocumentRecord` 只有 `kind`/`scope`/`history`/`fork`），而且我们从没写过 v1/v2，迁移无对象。
//!   真需要版本时按 `docs/storage.md` 的迁移链走，别在 `pi.live` 里单开一套。
//! - **`defineDoc` 自动写地址**：本库要显式建文档，地址在
//!   [`super::generation::live_record`] 一处生成，别在调用点手抄。
//! - **`RUN_TASK_KINDS` / `cutOffTooOften` / `salvageable`**：那是任务调度层的判定（要
//!   `settings.restartLimit`），随调度层落。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use pi_chord::delta::codec::Encoder;
use pi_chord::delta::draft::Draft;
use pi_chord::delta::{Revision, Seg};

use crate::harness::HarnessError;
use crate::types::SubmissionSettlement;
use crate::{DocumentContent, Id, StorageWrite};

/// 一次工具调用对外公布的那截，模型发起与嵌套调用共用（上游 `SlotProgress`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotProgress {
    /// 这次调用的 ID（嵌套调用是 `<父 callId>/<key>`）。
    pub call_id: String,
    /// 工具名。
    pub name: String,
    /// 到哪一步了。
    pub status: ToolStatus,
    /// 保留的运行时输出；只有跑着的时候才写。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// 被丢掉多少字节。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_bytes: Option<u64>,
    /// 被丢掉多少行。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_lines: Option<u64>,
    /// 上一次 `details()` 的值。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// 通过 `api.diagnostic()` 记下的诊断。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<ToolDiagnostic>>,
}

/// 工具槽的状态（上游 spec §8.2 的五值全抄）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolStatus {
    /// 还没开始（顺序轮次里排着）。
    Pending,
    /// 正在跑。
    Running,
    /// park 在睡眠门上（spec §8.4）。写入点随工具 park 接线落（B3 任务相位）。
    Sleeping,
    /// park 在等任务（spec §8.4）。写入点随工具 park 接线落（B3 任务相位）。
    Waiting,
    /// 做完了。
    Done,
}

impl ToolStatus {
    /// 线格式上的那个值（`status` 字段）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Sleeping => "sleeping",
            Self::Waiting => "waiting",
            Self::Done => "done",
        }
    }
}

/// 一条工具诊断（上游 `ToolDiagnostic`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDiagnostic {
    /// 严重程度。
    pub severity: DiagnosticSeverity,
    /// 文本。
    pub message: String,
    /// 机器可读的码（可选）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// 诊断的严重程度。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    /// 提示。
    Info,
    /// 警告。
    Warn,
    /// 错误。
    Error,
}

/// 当前工具轮里的一次模型发起的调用。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSlot {
    /// 共用那截（`callId` / `name` / `status` / `output` / `droppedBytes` / `droppedLines` /
    /// `details` / `diagnostics`），展开到本结构体的顶层。
    #[serde(flatten)]
    pub progress: SlotProgress,
    /// 还没开始的调用（顺序执行的轮次里）没有它。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<Id>,
    /// 请求里没提供这个工具：它的任务直接以 `tool_unavailable` 结束，什么都不跑。上游是字面量
    /// `true`，所以 `false` 时整个键不出现，而不是写成 `false`。反序列化给默认 `false`：
    /// 键缺席 = 没标注（老文档与上游 `false` 时都不带这个键）。
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub unoffered: bool,
    /// 做完之后的结果 entry；工具任务 faulted 或孤儿时没有。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<Id>,
}

/// 跑着的工具通过 `executeTool()` 发起的一次嵌套调用。
///
/// 上游按任务 id 关联：`taskId` 是这次调用的工具任务，`parentTaskId` 是发起它的那个。
/// `callId` 是 `<父 callId>/<key>`，因为 key 里没有 `/`，拼出来唯一。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedToolSlot {
    /// 共用那截，展开到顶层（见 [`SlotProgress`]）。
    #[serde(flatten)]
    pub progress: SlotProgress,
    /// 发起这次调用的那个调用的 `callId`。
    pub parent_call_id: String,
    /// 发起它的那个调用的任务。
    pub parent_task_id: Id,
    /// 这次调用自己的工具任务。
    pub task_id: Id,
    /// 这次调用拿到的参数；开始执行之后换成修复 / `beforeTool` / 强转之后的实参。模型发起的调用
    /// 的参数在 assistant entry 里，不在这里。
    pub arguments: Map<String, Value>,
    /// 做完之后怎么写状态行；结果本身在调用方的嵌套调用文档里。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<NestedToolSummary>,
}

/// 嵌套调用怎么结束的：错误标志、耗时、花费、最多 500 字的错误文本。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedToolSummary {
    /// 是不是失败结束。
    pub is_error: bool,
    /// 跑了多久（毫秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 这次调用自己的花费。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// 错误文本。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 一次正在跑的压缩任务（规范 §8.7）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionStatus {
    /// 压缩任务。
    pub task_id: Id,
    /// 谁起的：手动 / 过阈值 / 上下文溢出。
    pub trigger: CompactionReason,
    /// 有没有一次生成在等它（这次压缩归那次生成所有）。
    pub blocking: bool,
    /// 第几次尝试。
    pub attempt: u64,
    /// 下一次摘要尝试前的退避。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
}

/// 什么起了这次压缩。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactionReason {
    /// 用户 / 宿主显式要求。
    Manual,
    /// 过了上下文阈值。
    Threshold,
    /// 上下文溢出触发的压缩。
    Overflow,
}

/// 自上次压缩产出摘要以来，最近一次失败的压缩（规范 §8.7）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionFailure {
    /// 失败的那个压缩任务。
    pub task_id: Id,
    /// 是什么起的这次压缩。
    pub trigger: CompactionReason,
    /// 失败 / faulted 结果的错误文本，或者调度器为什么把它当孤儿。
    pub error: String,
}

/// 当前上下文的占用与生效阈值（`pi.live.contextUsage`，加法键；Desk-A7 / #86 的用量条）。
///
/// 这个对象回答的是「**现在**占了窗口多少」，**不是**「花了多少」：
///
/// - `usedTokens` 是活动上下文的规模，与阈值判定用**同一个**
///   [`estimate_context`](super::compaction::estimate_context)；
/// - `pi.usage` 是只增不减的累计花费账本（含已被压缩掉的内容），拿它当占用会永远停在
///   「已到点」，两者不可互换；
/// - 窗口未知（`model_window` 返回 `None` / 0）时**整项不写** —— 没有分母就不编百分比。
///
/// 三档阈值都写出来，是因为客户端只该「读引擎算好的数」：`thresholdTokens` 是阻塞阈值
/// （`window - reserveTokens`），`backgroundThresholdTokens` 是后台阈值
/// （再降 `backgroundTokens`，`backgroundTokens == 0` 时等于关闭）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveContext {
    /// 当前活动上下文估算出的 token 数（与阈值判定同一条算法）。
    pub used_tokens: i64,
    /// 模型窗口（`contextWindow`）。
    pub window_tokens: i64,
    /// 给回答留的空间（生效值）。
    pub reserve_tokens: i64,
    /// 最近多少 token 原样保留（生效值）。
    pub keep_recent_tokens: i64,
    /// 阻塞阈值：`windowTokens - reserveTokens`。
    pub threshold_tokens: i64,
    /// 后台压缩的提前量（`0` = 后台压缩关闭）。
    pub background_tokens: i64,
    /// 后台阈值：`thresholdTokens - backgroundTokens`。
    pub background_threshold_tokens: i64,
    /// `thresholdTokens - usedTokens`；可以为负（已越线、在等压缩）。
    pub remaining_tokens: i64,
    /// 自动压缩开着没有（会话值胜过全局 override 的规则已在引擎里算完）。
    pub enabled: bool,
    /// 这份窗口 / 阈值属于哪个模型（`provider/modelId`，与 `pi.usage` 的桶键同一套身份）。
    pub model: String,
    /// 观测时刻（epoch ms）。
    pub at: i64,
}

/// 一轮运行是怎么结束的：答上了，还是没答上（并说明为什么）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]#[serde(tag = "status", rename_all = "lowercase")]
pub enum RunEnd {
    /// 答上了，`answer` 是那条 entry。
    Done {
        /// 回答 entry。
        answer: Id,
    },
    /// 没答上：把它这一轮的输入按 `unanswered` 结算，并记下原因。
    #[serde(rename_all = "camelCase")]
    Unanswered {
        /// 为什么没答上。
        reason: RunFailureReason,
        /// 补充说明。
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// 输入怎么结算；不给就按 `unanswered` + `reason` + `detail`。
        #[serde(skip_serializing_if = "Option::is_none")]
        settlement: Option<SubmissionSettlement>,
    },
}

/// 一轮运行为什么没答上（上游 `RunFailureReason`，十种取值全抄）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunFailureReason {
    /// 模型请求失败（重试用尽之后），或者请求需要的压缩失败了。
    ModelError,
    /// 没配模型，或配的那个不可用。
    NoModel,
    /// 这一轮被中止（`Conversation.abort()` / `abortTask()`）；`detail` 说它的 abort 处理被切断
    /// `settings.restartLimit` 次还没做完。
    Aborted,
    /// 排在队里的 reset 在工具之后、回答之前的边界上另起了新上下文（工具的 handoff 会接着跑）。
    Reset,
    /// 这一轮的任务在无法恢复的地方抛了，或者存储拒绝了它那次提交。
    Faulted,
    /// 这一轮的任务被中止时，没有任何已注册的定义能接它。
    Orphaned,
    /// 宿主在模型回答时停了，次数超过 `settings.retry` 的重试上限。
    Interrupted,
    /// 这一轮的生成被连续切断 `settings.restartLimit` 次；被切断的请求或轮询先算一次失败尝试。
    RestartLimit,
    /// 上下文没以用户消息或工具结果结尾（空的，或者以一条回答结尾），所以没发请求。
    NothingToAnswer,
    /// 一轮工具达到了会话的 `maxTurns`；continue 会接着它的结果跑。
    TurnLimit,
}

impl RunFailureReason {
    /// 线格式上的那个值。给「结算的 `reason` 写什么」用，不用再 `serde_json` 绕一圈。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelError => "model_error",
            Self::NoModel => "no_model",
            Self::Aborted => "aborted",
            Self::Reset => "reset",
            Self::Faulted => "faulted",
            Self::Orphaned => "orphaned",
            Self::Interrupted => "interrupted",
            Self::RestartLimit => "restart_limit",
            Self::NothingToAnswer => "nothing_to_answer",
            Self::TurnLimit => "turn_limit",
        }
    }
}

/// 最近一次没答上就结束的运行（规范 §8.2）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFailure {
    /// 结束这一轮的那个任务：它是这一轮结束时的任务。
    pub task_id: Id,
    /// 这一轮的输入，按 `unanswered` 结算的那些。
    pub inputs: Vec<Id>,
    /// 为什么没答上。
    pub reason: RunFailureReason,
    /// 补充说明（各个原因各自的意思见上游 `RunFailureReason` 的注释）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// 那一轮的 `run.first`，好让 continue 的 `afterRun` 钩子也看到它的历史。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<Id>,
}

/// 一轮运行的控制面（规范 §8.2）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRun {
    /// 把这一轮输入跑完的那个任务：它的生成，从一次交到下一次。
    pub task_id: Id,
    /// 这一轮摆进来的输入，结束时结算；答完之后只跑 `afterRun` 任务时是 `[]`。
    pub inputs: Vec<Id>,
    /// 到目前为止几轮工具（`AgentState.maxTurns` 约束它；`onYield` 续跑从 0 重数）。
    pub turns: u64,
    /// 这一轮的第一条 entry。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<Id>,
    /// 答完之后还在等 `afterRun` 钩子要的任务时才有。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_run: Option<AfterRun>,
    /// 答案已经进转录、输入还开着：`onYield` 钩子要的任务在决定它是否成立（spec §8.2 / §8.3）。
    #[serde(rename = "yield", skip_serializing_if = "Option::is_none")]
    pub yield_: Option<RunYield>,
}

/// `pi.live.run.yield`（spec §8.2）：答案 entry + 决定它的任务。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunYield {
    /// 已经在转录里的答案。
    pub answer: Id,
    /// 决定它是否成立的任务，按创建序。
    pub tasks: Vec<Id>,
}

/// 答完之后还在等的那些任务。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AfterRun {
    /// 已经建出来的任务；排队中的在终态之前一直排队，这一轮随后按「没有失败」结束。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks: Option<Vec<Id>>,
}

/// 一轮生成尝试的呈现：第几次、已提交的节流 partial、重试与延后轮询的时间点。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveGeneration {
    /// 第几次尝试（从 1 起）。
    pub attempt: u64,
    /// 这一轮**开始生成**的墙钟（epoch ms）。加法字段（#113）：起轮时写一次，判据与启动扫描
    /// 用它算「这一轮死了多久」——没有它就只能退回 entry 的时间戳（那是**用户提问**的时刻，
    /// 一次长生成超过窗口就会被误判成「上一辈子的事」）。老文档没有这个键：`Option` +
    /// `serde(default)`，读到 `None` 就走回退路径，不是坏数据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// 这一轮正睡在哪里（`#159` 第 3 条）：`until` 是唤醒时刻，`reason` 是为什么睡
    /// （`retry` / `deferred`）。加法字段：老文档没有这个键，读到 `None` 不是坏数据。
    /// 与任务记录的 `sleeping` 状态同一次提交；醒来那一刻删掉。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleeping: Option<GenerationSleeping>,
    /// 这一轮正等着谁（`#159` 第 3 条）：`on` 是还没终态的子任务 id，`policy` 是 join 规则。
    /// 加法字段；等齐（或 run 结束）时删掉。工具槽自己的 `sleeping` / `waiting` 仍在
    /// [`ToolSlot::progress`] 上，这里说的是**这一轮生成**在等谁。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<GenerationWaiting>,
    /// 已提交的节流 partial：**整条 assistant 消息的 JSON 形态**，不是 `AssistantMessage` 结构体
    /// （文档里存的是 JSON）。上游类型是 `JsonRepresentation<AssistantMessage>`，同一个意思。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Value>,
    /// 下一次尝试前的退避：什么时候（毫秒时间戳）试、上次为什么失败。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    /// provider 侧延后响应，等它到点再轮询。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred: Option<Deferred>,
}

/// 这一轮生成睡在哪里（`#159` 第 3 条）。形状照任务状态的 `sleeping`：`until` 是唤醒时刻；
/// `reason` 是 sleep 的来由（本库只写 `retry` / `deferred`，客户端只显示不解释）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationSleeping {
    /// 唤醒时刻（epoch ms）。上游任务状态的 `sleeping` 可以没有 `until`（只等 signal）；
    /// 生成这一层今天不写这种，但键保留可选，客户端不必假设它总在。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// 为什么睡：`retry`（等退避）/ `deferred`（等 provider 的延后响应）。
    pub reason: String,
}

/// 这一轮生成在等谁（`#159` 第 3 条）。形状照任务状态的 `waiting`：`on` 是子任务 id，
/// `policy` 是 join 规则（`allSettled` / `any`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationWaiting {
    /// 还没终态的子任务 id，按创建序。
    pub on: Vec<Id>,
    /// join 规则；缺省 = 上游 `allSettled`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
}

/// 重试退避。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Retry {
    /// 什么时候（毫秒时间戳）可以重试。
    pub at: u64,
    /// 上一次失败的错误文本。
    pub error: String,
}

/// 延后响应的轮询时间点。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Deferred {
    /// 什么时候（毫秒时间戳）轮询。
    pub poll_at: u64,
}

/// `pi.live` 的文档值：运行控制面 + 这一轮生成 / 工具 / 压缩的呈现。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveState {
    /// 运行控制面：**只在忙的时候出现**，包括答完但还在跑 `afterRun` 任务的那段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<LiveRun>,
    /// 当前这次生成尝试。**它定义了 `checkpoint_when` 的一半**（有它在跑就说明不是完整 base）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<LiveGeneration>,
    /// 当前这一轮的工具调用，按调用顺序：从那条发起工具的 assistant 消息开始，到生成的 `tools` 阶段
    /// 结束它为止。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSlot>>,
    /// 跑着的工具发起的嵌套调用，按创建顺序（父在子前，任务 id 递增）。调用结算时它的子槽一起删。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nested_tools: Option<Vec<NestedToolSlot>>,
    /// 正在跑的压缩任务，按任务 id 排序；没有时整个键不出现。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compactions: Option<Vec<CompactionStatus>>,
    /// 最近一次失败的压缩，好让客户端在任务结束之后还能显示。产出摘要的压缩会清掉它；被中止的、
    /// 或发现没东西可压的留着它。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_failure: Option<CompactionFailure>,
    /// 最近一次没答上就结束的运行为什么结束。在这一轮结束的那次提交里写；之后开始新一轮时删掉
    /// （同一次提交里由 `afterFailedRun: "continue"` 或 reset 起的新一轮保留它）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_failure: Option<RunFailure>,
}

/// 查找结果：上游的 `Draft<ToolSlot | NestedToolSlot>`（两处共用那截 [`SlotProgress`]）。
pub enum SlotRef<'a> {
    /// 模型发起的一轮里的槽。
    Model(&'a mut ToolSlot),
    /// 嵌套调用。
    Nested(&'a mut NestedToolSlot),
}

impl<'a> SlotRef<'a> {
    /// 共用那截，可变。
    pub fn progress_mut(&mut self) -> &mut SlotProgress {
        match self {
            Self::Model(slot) => &mut slot.progress,
            Self::Nested(slot) => &mut slot.progress,
        }
    }

    /// 这个槽的工具任务 id。
    pub fn task_id(&self) -> Option<Id> {
        match self {
            Self::Model(slot) => slot.task_id,
            Self::Nested(slot) => Some(slot.task_id),
        }
    }

    /// 消费自己，只留共用那截（`finish_slot` / `clear_progress` 用）。
    pub fn into_progress(self) -> &'a mut SlotProgress {
        match self {
            Self::Model(slot) => &mut slot.progress,
            Self::Nested(slot) => &mut slot.progress,
        }
    }
}

/// 结掉 `task_id` 名下的那一轮：结算它的输入、删 `run`，没答上时记 `runFailure`。
///
/// **总是**删 `generation` / `tools` / `nestedTools` —— 它们是那一轮的呈现，跟着结束的轮走。
/// 返回要结算的输入（`(submissionId, settlement)`）：上游在 `Tx` 里直接 `settleSubmission`，
/// 本库没有 `Tx`（`#13` 的提交是一批写），所以**把结算拿出来交给调用方**，和它那次提交一起落。
pub fn end_run(live: &mut LiveState, task_id: Id, end: &RunEnd) -> Vec<(Id, SubmissionSettlement)> {
    let mut settlements = Vec::new();
    if live.run.as_ref().is_some_and(|run| run.task_id == task_id) {
        // 先拷出来：下面要改 `live`，而 `run` 只是按值读。
        let (inputs, first, has_after_run) = live
            .run
            .as_ref()
            .map(|run| (run.inputs.clone(), run.first, run.after_run.is_some()))
            .unwrap_or_default();
        match end {
            RunEnd::Done { answer } => {
                for id in &inputs {
                    settlements.push((
                        *id,
                        SubmissionSettlement::Done {
                            answer: *answer,
                        },
                    ));
                }
            }
            // 答完之后只跑 `afterRun` 任务的那一轮，不管怎么结束都不记失败（上游同一条判断）。
            RunEnd::Unanswered {
                reason,
                detail,
                settlement,
            } if !has_after_run => {
                let fallback = SubmissionSettlement::Unanswered {
                    reason: reason.as_str().to_string(),
                    detail: detail.clone().map(Value::String),
                };
                for id in &inputs {
                    settlements.push((*id, settlement.clone().unwrap_or_else(|| fallback.clone())));
                }
                live.run_failure = Some(RunFailure {
                    task_id,
                    inputs: inputs.clone(),
                    reason: *reason,
                    detail: detail.clone(),
                    first,
                });
            }
            RunEnd::Unanswered { .. } => {}
        }
        live.run = None;
    }
    live.generation = None;
    live.tools = None;
    live.nested_tools = None;
    settlements
}

/// 记下一个在这次提交里建出来的压缩任务的状态；状态按任务 id 排序。
pub fn add_compaction_status(live: &mut LiveState, status: CompactionStatus) {
    let statuses = live.compactions.get_or_insert_with(Vec::new);
    statuses.push(status);
    // 上游依赖「任务 id 按建任务的提交顺序递增」，同一批里按 id 再排一次，不花什么钱。
    statuses.sort_by_key(|each| each.task_id);
}

/// `task_id` 那个压缩任务的状态，如果在列表里。
pub fn compaction_status(live: &LiveState, task_id: Id) -> Option<&CompactionStatus> {
    live.compactions
        .as_ref()
        .and_then(|statuses| statuses.iter().find(|each| each.task_id == task_id))
}

/// 删掉 `task_id` 那个压缩任务的状态，列表空了就把列表也删掉。
pub fn remove_compaction_status(live: &mut LiveState, task_id: Id) {
    let Some(statuses) = live.compactions.as_mut() else {
        return;
    };
    if let Some(index) = statuses.iter().position(|each| each.task_id == task_id) {
        statuses.remove(index);
    }
    if statuses.is_empty() {
        live.compactions = None;
    }
}

/// 删掉 `task_id` 那个压缩任务的状态，并记下它是因为 `error` 失败的。
pub fn fail_compaction_status(live: &mut LiveState, task_id: Id, error: String) {
    if let Some(status) = compaction_status(live, task_id) {
        live.compaction_failure = Some(CompactionFailure {
            task_id: status.task_id,
            trigger: status.trigger,
            error,
        });
    }
    remove_compaction_status(live, task_id);
}

/// 工具任务 `task_id` 的槽（模型发起的或嵌套的），如果 `pi.live` 还列着它。
///
/// 嵌套槽用二分查找：一个工具可能发起几千次嵌套调用，每次都要在好几个提交里查自己的槽，而二分
/// 每读一个元素都要在 draft 的变更跟踪里记一个节点。它们的任务 id 递增（每个槽在建它那个任务的
/// 提交里追加，任务 id 按提交顺序递增，删除又保持顺序）。
pub fn tool_slot<'a>(live: &'a mut LiveState, task_id: Id) -> Option<SlotRef<'a>> {
    if let Some(tools) = live.tools.as_mut() {
        if let Some(slot) = tools.iter_mut().find(|each| each.task_id == Some(task_id)) {
            return Some(SlotRef::Model(slot));
        }
    }
    let nested = live.nested_tools.as_mut()?;
    let found = nested
        .binary_search_by_key(&task_id, |slot| slot.task_id)
        .ok()?;
    Some(SlotRef::Nested(&mut nested[found]))
}

/// 把槽标成做完并清掉它跑着时公布的东西；调用方自己设模型发起的调用的结果 `entry`，或嵌套调用的
/// `summary`。任务 faulted 或成孤儿时这两个都不设。
pub fn finish_slot(slot: SlotRef<'_>) {
    let progress = slot.into_progress();
    progress.status = ToolStatus::Done;
    clear_progress(progress);
}

/// 删掉工具任务 `task_id` 底下的嵌套槽，连带传递：列表里父在子前面。
pub fn remove_nested_slots(live: &mut LiveState, task_id: Id) {
    let Some(nested) = live.nested_tools.as_mut() else {
        return;
    };
    let mut removed = vec![task_id];
    for slot in nested.iter() {
        if removed.contains(&slot.parent_task_id) {
            removed.push(slot.task_id);
        }
    }
    nested.retain(|slot| !removed.contains(&slot.parent_task_id));
    if nested.is_empty() {
        live.nested_tools = None;
    }
}

/// 删掉工具跑着时公布的东西；它的结果 entry（或重跑）会替换它。
pub fn clear_progress(progress: &mut SlotProgress) {
    progress.output = None;
    progress.dropped_bytes = None;
    progress.dropped_lines = None;
    progress.details = None;
    progress.diagnostics = None;
}

/// 什么时候 `pi.live` 算一份**完整 base**（规范 §8.2）：没有生成在跑，也没有跑着的工具槽。
///
/// 上游注释里那句 REMINDER 是判据不是注释：空闲时、把生成交给工具轮的那次提交、两次工具之间，
/// 都成立，所以 delta 链最多跨一次生成或一轮工具的重叠执行。槽只在跑着的时候带输出，所以每份
/// base 都很小；嵌套调用的结果住在调用方的任务文档里，不在这里。
///
/// **不要**给它加「delta 条数上限」：那是另一条规则，工具输出基准看的是这一条。
pub fn checkpoint_when(live: &LiveState) -> bool {
    live.generation.is_none()
        && !live
            .tools
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|slot| slot.progress.status == ToolStatus::Running)
        && !live
            .nested_tools
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|slot| slot.progress.status == ToolStatus::Running)
}

// ── 工具槽的 draft 变更形状（提交点在调用方，纪律见模块文档） ─────────────────────────

/// 工具输出进度提交的最小间隔（毫秒）。上游 `settings.progress.outputIntervalMs` 默认 100。
pub const TOOL_OUTPUT_INTERVAL_MS: u64 = 100;

/// 一次进度提交买来的暂停：**至少** [`TOOL_OUTPUT_INTERVAL_MS`]，再按 100 KiB/s 配速
/// （上游 `Progress` 的 `nextAt = started + max(minIntervalMs, bytes * 1000 / rate)`，
/// `PROGRESS_BYTES_PER_SECOND` = 100 * 1024）。节流**只管进度、不管状态**：状态转换的提交
/// 不经过这个闸。
pub fn output_pause_ms(bytes_written: usize) -> u64 {
    let paced = bytes_written as u64 * 1000 / pi_chord::output::PROGRESS_BYTES_PER_SECOND as u64;
    paced.max(TOOL_OUTPUT_INTERVAL_MS)
}

/// `pi.live.tools` 数组里 `call_id` 那个槽的下标。找不到 = 上游那句「槽只在 taskId 存在时
/// 更新」——本库最小轮次里没有 `pi.tool` 任务，槽没有 `taskId`，按 `callId` 认。
fn tool_index(value: &Value, call_id: &str) -> Option<usize> {
    value
        .get("tools")
        .and_then(Value::as_array)?
        .iter()
        .position(|slot| slot.get("callId").and_then(Value::as_str) == Some(call_id))
}

/// 工具槽入场后重放一批 op 得到的值（判据用；`chord` 的 `apply_in_place` 的薄壳）。
///
/// 一条判据的形态是「任意前缀 apply 后 == 同时刻快照」：`ops` 从同一份 base 起按批顺序
/// 应用，每一批之后读回来的值必须等于那一批提交时的快照 —— 攒着不提交（把几批合成一批）
/// 会让中间前缀对不上，这条就红。
pub fn replay_tool_ops(base: &Value, batches: &[Vec<pi_chord::delta::Op>]) -> Result<Vec<Value>, String> {
    let mut value = base.clone();
    let mut out = Vec::with_capacity(batches.len());
    for ops in batches {
        pi_chord::delta::apply::apply_in_place(&mut value, ops)
            .map_err(|error| error.to_string())?;
        out.push(value.clone());
    }
    Ok(out)
}

/// 这一轮全部工具槽入场（**一次提交**）：`tools` 数组按调用顺序摆上全部 `pending` 槽。
///
/// 上游在「追加工具调用那条 assistant」的提交里建全部槽（spec §8.2）；本库最小轮次没有那条
/// entry，提交点就是开跑前的这一次。数组不存在（或为 null）时先建一个空数组，再逐槽
/// `Set` —— 整数组一次 `Set` 会让投影认不出「哪个槽刚开出来」（`Start` 帧按槽发）。
///
/// 返回 `None` = 一轮没有调用（不必提交）。
pub fn admit_tool_slots(
    live: Id,
    snapshot: &crate::StoredDocument,
    slots: &[ToolSlot],
) -> Result<Option<StorageWrite>, HarnessError> {
    if slots.is_empty() {
        return Ok(None);
    }
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    if snapshot.value.get("tools").is_none_or(Value::is_null) {
        draft
            .set(&[Seg::key("tools")], Value::Array(Vec::new()))
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    let base = snapshot
        .value
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    for (offset, slot) in slots.iter().enumerate() {
        let value = serde_json::to_value(slot)
            .map_err(|error| HarnessError::Shape(error.to_string()))?;
        draft
            .set(&[Seg::key("tools"), Seg::index(base + offset)], value)
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 槽进 `running`（**状态转换提交，不被节流闸住**）。槽不在就什么都不写（上游同一条规则）。
pub fn start_tool_slot(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = tool_index(&snapshot.value, call_id) else {
        return Ok(None);
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[Seg::key("tools"), Seg::index(index), Seg::key("status")],
            Value::String("running".into()),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 槽记下它的 `pi.tool` 任务（#160 A：generation 建工具任务的那次提交里写 `taskId` 指针，
/// 客户端从槽跳到任务）。槽不在就什么都不写。
pub fn set_tool_slot_task(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
    task_id: Id,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = tool_index(&snapshot.value, call_id) else {
        return Ok(None);
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[Seg::key("tools"), Seg::index(index), Seg::key("taskId")],
            Value::from(task_id),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// [`set_tool_slot_task`] 的合批版本：一次提交里写多个槽的 `taskId` 指针（同一份 draft ——
/// 一个文档一次 content 命令，两个单写会被 commit 拒绝）。
pub fn set_tool_slot_tasks(
    live: Id,
    snapshot: &crate::StoredDocument,
    entries: &[(String, Id)],
) -> Result<Option<StorageWrite>, HarnessError> {
    if entries.is_empty() {
        return Ok(None);
    }
    let current = Revision::new(snapshot.version as u64);
    let mut draft: Option<Draft> = None;
    for (call_id, task_id) in entries {
        let Some(index) = tool_index(&snapshot.value, call_id) else {
            continue;
        };
        let draft = draft
            .get_or_insert_with(|| Draft::new(&snapshot.value, current));
        draft
            .set(
                &[Seg::key("tools"), Seg::index(index), Seg::key("taskId")],
                Value::from(*task_id),
            )
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    match draft {
        Some(draft) => Ok(Some(delta_write(live, snapshot, draft)?)),
        None => Ok(None),
    }
}

/// 模型调用的**终态提交收尾合批**（#160 A，spec §8.4）：槽 `done` + `entry`、它名下
/// 嵌套槽的删除，同一份 draft —— 结果 entry、槽收尾、嵌套呈现清理一次提交落定。
pub fn finish_tool_slot_with_nested(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
    entry: Option<Id>,
    nested_parent: Option<Id>,
) -> Result<Option<StorageWrite>, HarnessError> {
    let index = tool_index(&snapshot.value, call_id);
    // 嵌套槽的删除集（连带传递）。
    let mut keep: Option<Vec<Value>> = None;
    if let Some(parent_task) = nested_parent {
        if let Some(slots) = snapshot.value.get("nestedTools").and_then(Value::as_array) {
            let mut removed = vec![parent_task];
            let mut list = Vec::with_capacity(slots.len());
            let mut changed = false;
            for slot in slots {
                let parent = slot.get("parentTaskId").and_then(Value::as_i64);
                if parent.is_some_and(|parent| removed.contains(&parent)) {
                    if let Some(own) = slot.get("taskId").and_then(Value::as_i64) {
                        removed.push(own);
                    }
                    changed = true;
                    continue;
                }
                list.push(slot.clone());
            }
            if changed {
                keep = Some(list);
            }
        }
    }
    let Some(index) = index else {
        // 槽不在（最小轮次 / 假 backend）：只剩嵌套槽删除那一半。
        return match keep {
            Some(keep) => {
                let current = Revision::new(snapshot.version as u64);
                let mut draft = Draft::new(&snapshot.value, current);
                if keep.is_empty() {
                    draft
                        .remove(&[Seg::key("nestedTools")])
                        .map_err(|error| HarnessError::Ops(error.to_string()))?;
                } else {
                    draft
                        .set(&[Seg::key("nestedTools")], Value::Array(keep))
                        .map_err(|error| HarnessError::Ops(error.to_string()))?;
                }
                Ok(Some(delta_write(live, snapshot, draft)?))
            }
            None => Ok(None),
        };
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[Seg::key("tools"), Seg::index(index), Seg::key("status")],
            Value::String("done".into()),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    for key in ["output", "droppedBytes", "droppedLines", "details", "diagnostics"] {
        let path = [Seg::key("tools"), Seg::index(index), Seg::key(key)];
        draft
            .remove(&path)
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    if let Some(entry) = entry {
        let path = [Seg::key("tools"), Seg::index(index), Seg::key("entry")];
        draft
            .set(&path, Value::from(entry))
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    if let Some(keep) = keep {
        if keep.is_empty() {
            draft
                .remove(&[Seg::key("nestedTools")])
                .map_err(|error| HarnessError::Ops(error.to_string()))?;
        } else {
            draft
                .set(&[Seg::key("nestedTools")], Value::Array(keep))
                .map_err(|error| HarnessError::Ops(error.to_string()))?;
        }
    }
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 往跑着的槽的 `output` **追加**一段（节流提交；`append` 让投影出 `output.append` 帧）。
///
/// 槽还没有 `output` 键时（刚进 running 的第一次进度）先整段 `Set`：上游那句 REMINDER ——
/// `output` 作为一个字符串字段赋值，Chord 再把它 diff 成追加；第一次没有旧值可追加。
///
/// 只在 `running` 时写：上游「槽只在跑着的时候带输出」，所以每份 base 都很小。
pub fn append_tool_output(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
    chunk: &str,
) -> Result<Option<StorageWrite>, HarnessError> {
    if chunk.is_empty() {
        return Ok(None);
    }
    let Some(index) = tool_index(&snapshot.value, call_id) else {
        return Ok(None);
    };
    let has_output = snapshot
        .value
        .get("tools")
        .and_then(Value::as_array)
        .and_then(|tools| tools.get(index))
        .and_then(|slot| slot.get("output"))
        .is_some_and(|output| !output.is_null());
    if !has_output {
        return set_tool_output(live, snapshot, call_id, chunk);
    }
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .append_text(
            &[Seg::key("tools"), Seg::index(index), Seg::key("output")],
            chunk,
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 整段**覆盖**槽的 `output`（工具交来的全量与已提交的对不上前缀时用；投影出 `output.set`）。
pub fn set_tool_output(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
    text: &str,
) -> Result<Option<StorageWrite>, HarnessError> {
    if text.is_empty() {
        return Ok(None);
    }
    let Some(index) = tool_index(&snapshot.value, call_id) else {
        return Ok(None);
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[Seg::key("tools"), Seg::index(index), Seg::key("output")],
            Value::String(text.into()),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 把槽标成 `unoffered`（spec §7.3：请求里没提供这个工具）。任务不跑，结果由调用方写错误结果。
///
/// 这是**加法字段**（上游 `unoffered?: true`）。这里**只标 `unoffered`，不进 `done`**：
/// `done` 与结果 entry 必须同一次提交（`#159` 第 3 条），所以收尾留给 `finish_tool_slots`；
/// 否则会出现「槽说完成、库里还没有 `pi.tool-result`」的半截态。
pub fn unoffer_tool_slot(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = tool_index(&snapshot.value, call_id) else {
        return Ok(None);
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[Seg::key("tools"), Seg::index(index), Seg::key("unoffered")],
            Value::Bool(true),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 槽收尾（**状态转换提交**）：`done` + 清掉跑动时公布的东西 + 可选结果 entry。
///
/// 上游在终态提交里连结果 entry 一起写；本库最小轮次一条 turn 只有一条终态 entry，工具
/// 结果住在它的 `data` 里，没有每调用 entry —— 所以 `entry` 恒 `None`（同 faulted / 孤儿
/// 那样不写这个键）。
pub fn finish_tool_slot(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
    entry: Option<Id>,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = tool_index(&snapshot.value, call_id) else {
        return Ok(None);
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[Seg::key("tools"), Seg::index(index), Seg::key("status")],
            Value::String("done".into()),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    // `clear_progress` 那五个键：结果 entry（或最小轮次的终态 data）接管它们。
    for key in ["output", "droppedBytes", "droppedLines", "details", "diagnostics"] {
        let path = [Seg::key("tools"), Seg::index(index), Seg::key(key)];
        draft
            .remove(&path)
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    if let Some(entry) = entry {
        let path = [Seg::key("tools"), Seg::index(index), Seg::key("entry")];
        draft
            .set(&path, Value::from(entry))
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 一轮工具收尾的**合批**版本（`#159` 第 3 条）：每个调用的结果 entry 与 `done` 状态
/// **同一次提交**。上游在终态提交里连结果 entry 一起写；本库的 `pi.tool-result` entry 由
/// `pi.generation` 的提交点铸，所以调用方把「调用 id → entry id」一次交进来。
///
/// 槽不在就不碰它（上游同一条「槽只在存在时更新」）。缺 `entry` 的槽（faulted / 孤儿）
/// 由 [`finish_tool_slot`] 处理；这里只处理有结果 entry 的那批。
pub fn finish_tool_slots(
    live: Id,
    snapshot: &crate::StoredDocument,
    entries: &[(String, Option<Id>)],
) -> Result<Option<StorageWrite>, HarnessError> {
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    let mut changed = false;
    for (call_id, entry) in entries {
        let Some(index) = tool_index(&snapshot.value, call_id) else {
            continue;
        };
        draft
            .set(
                &[Seg::key("tools"), Seg::index(index), Seg::key("status")],
                Value::String("done".into()),
            )
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
        for key in ["output", "droppedBytes", "droppedLines", "details", "diagnostics"] {
            draft
                .remove(&[
                    Seg::key("tools"),
                    Seg::index(index),
                    Seg::key(key),
                ])
                .map_err(|error| HarnessError::Ops(error.to_string()))?;
        }
        let path = [Seg::key("tools"), Seg::index(index), Seg::key("entry")];
        match entry {
            Some(entry) => draft
                .set(&path, Value::from(*entry))
                .map_err(|error| HarnessError::Ops(error.to_string()))?,
            None => draft
                .remove(&path)
                .map_err(|error| HarnessError::Ops(error.to_string()))?,
        }
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    let trusted = draft
        .prepare(current)
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    if trusted.is_empty() {
        return Ok(None);
    }
    let ops = trusted.into_ops();
    Ok(Some(StorageWrite::DocumentChange {
        id: live,
        content: DocumentContent::Delta {
            version: snapshot.version,
            ops: Value::Array(Encoder::new().encode(&ops)),
        },
    }))
}

/// `pi.live.nestedTools` 里 `task_id` 那个槽的下标。
///
/// 嵌套槽按创建序追加，任务 id 按提交顺序递增 —— 所以二分查找成立。一个工具可能发起几千次
/// 嵌套调用，每次都要在好几个提交里查自己的槽，线性扫描在这条路上太贵（上游也是二分）。
fn nested_index(value: &Value, task_id: Id) -> Option<usize> {
    value
        .get("nestedTools")
        .and_then(Value::as_array)?
        .binary_search_by_key(&task_id, |slot| {
            slot.get("taskId")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MIN)
        })
        .ok()
}

/// 追加一个嵌套调用槽（spec §8.2）。**建子任务的那次提交**里与 `NestedCallDoc` 成员一起写：
/// 任务 id、槽、文档成员三样原子（否则「有任务没槽」会让 `checkpoint_when` 永远为假）。
///
/// 槽必须按创建序追加：父先于子、任务 id 递增（`remove_nested_slots` 的传递删除靠这个前提）。
pub fn admit_nested_slot(
    live: Id,
    snapshot: &crate::StoredDocument,
    slot: &NestedToolSlot,
) -> Result<Option<StorageWrite>, HarnessError> {
    admit_nested_slots(live, snapshot, std::slice::from_ref(slot))
}

/// 批量嵌套槽准入（#161 2a）：一个提交窗口里的多个嵌套调用，槽**合进同一条写** ——
/// 对同一份 live 快照各出一条 delta 会撞版本接续（一批里第二条的 version 对不上
/// 第一条推进过的基线）。与 [`admit_tool_slots`] 同构。
pub fn admit_nested_slots(
    live: Id,
    snapshot: &crate::StoredDocument,
    slots: &[NestedToolSlot],
) -> Result<Option<StorageWrite>, HarnessError> {
    if slots.is_empty() {
        return Ok(None);
    }
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    if snapshot
        .value
        .get("nestedTools")
        .is_none_or(Value::is_null)
    {
        draft
            .set(&[Seg::key("nestedTools")], Value::Array(Vec::new()))
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    let base = snapshot
        .value
        .get("nestedTools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    for (offset, slot) in slots.iter().enumerate() {
        let value =
            serde_json::to_value(slot).map_err(|error| HarnessError::Shape(error.to_string()))?;
        draft
            .set(&[Seg::key("nestedTools"), Seg::index(base + offset)], value)
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 槽换状态（park 的 `sleeping` / `waiting`、唤醒时的 `running`）。**状态转换提交**，不被
/// 节流闸住；槽不在就什么都不写。
///
/// 模型发起的调用按 `callId` 认槽；嵌套调用按任务 id 认槽（见 [`set_nested_slot_status`]）。
pub fn set_tool_slot_status(
    live: Id,
    snapshot: &crate::StoredDocument,
    call_id: &str,
    status: ToolStatus,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = tool_index(&snapshot.value, call_id) else {
        return Ok(None);
    };
    set_status_at(live, snapshot, &[Seg::key("tools"), Seg::index(index)], status)
}

/// 嵌套槽换状态（spec §8.2：park 时 `sleeping` / `waiting`，唤醒那次进 `running`）。
pub fn set_nested_slot_status(
    live: Id,
    snapshot: &crate::StoredDocument,
    task_id: Id,
    status: ToolStatus,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = nested_index(&snapshot.value, task_id) else {
        return Ok(None);
    };
    set_status_at(
        live,
        snapshot,
        &[Seg::key("nestedTools"), Seg::index(index)],
        status,
    )
}

/// 槽数组里某个槽的 `status` 一次 `Set`。
fn set_status_at(
    live: Id,
    snapshot: &crate::StoredDocument,
    prefix: &[Seg],
    status: ToolStatus,
) -> Result<Option<StorageWrite>, HarnessError> {
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    let mut path = prefix.to_vec();
    path.push(Seg::key("status"));
    draft
        .set(&path, Value::String(status.as_str().into()))
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 嵌套槽进 `running`（状态转换提交，不被节流闸住）。槽不在就什么都不写。
///
/// 工具开始那次（intent）顺带把槽的 `arguments` 换成它**实际跑的**实参（修复 / `beforeTool` /
/// 强转之后）；唤醒那次只有一个参数就是实参本身（spec §8.2）。二者相同就不写那个键。
pub fn start_nested_slot(
    live: Id,
    snapshot: &crate::StoredDocument,
    task_id: Id,
    arguments: Option<&Map<String, Value>>,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = nested_index(&snapshot.value, task_id) else {
        return Ok(None);
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[
                Seg::key("nestedTools"),
                Seg::index(index),
                Seg::key("status"),
            ],
            Value::String(ToolStatus::Running.as_str().into()),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    let committed = snapshot
        .value
        .get("nestedTools")
        .and_then(Value::as_array)
        .and_then(|slots| slots.get(index))
        .and_then(|slot| slot.get("arguments"));
    if let Some(arguments) = arguments {
        if committed != Some(&Value::Object(arguments.clone())) {
            draft
                .set(
                    &[
                        Seg::key("nestedTools"),
                        Seg::index(index),
                        Seg::key("arguments"),
                    ],
                    Value::Object(arguments.clone()),
                )
                .map_err(|error| HarnessError::Ops(error.to_string()))?;
        }
    }
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 嵌套槽收尾：`done` + 清掉跑动时公布的东西 + 写状态行 `summary`。结果本身在调用方的
/// `NestedCallDoc` 里（spec §7.3）。
pub fn finish_nested_slot(
    live: Id,
    snapshot: &crate::StoredDocument,
    task_id: Id,
    summary: &NestedToolSummary,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(index) = nested_index(&snapshot.value, task_id) else {
        return Ok(None);
    };
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .set(
            &[
                Seg::key("nestedTools"),
                Seg::index(index),
                Seg::key("status"),
            ],
            Value::String("done".into()),
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    for key in ["output", "droppedBytes", "droppedLines", "details", "diagnostics"] {
        draft
            .remove(&[
                Seg::key("nestedTools"),
                Seg::index(index),
                Seg::key(key),
            ])
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    let value =
        serde_json::to_value(summary).map_err(|error| HarnessError::Shape(error.to_string()))?;
    draft
        .set(
            &[
                Seg::key("nestedTools"),
                Seg::index(index),
                Seg::key("summary"),
            ],
            value,
        )
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 删掉调用 `task_id` 底下的嵌套槽（连带传递：列表里父在子前面）。
///
/// 调用方结算时用它：调用方一终态，它名下（以及更深）的嵌套调用的**呈现**就不再属于这一轮；
/// 结果本身已经随调用方任务域文档一起退役。
pub fn end_nested_slots(
    live: Id,
    snapshot: &crate::StoredDocument,
    task_id: Id,
) -> Result<Option<StorageWrite>, HarnessError> {
    let Some(slots) = snapshot.value.get("nestedTools").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut removed = vec![task_id];
    let mut keep: Vec<Value> = Vec::with_capacity(slots.len());
    let mut changed = false;
    for slot in slots {
        let parent = slot.get("parentTaskId").and_then(Value::as_i64);
        if parent.is_some_and(|parent| removed.contains(&parent)) {
            if let Some(own) = slot.get("taskId").and_then(Value::as_i64) {
                removed.push(own);
            }
            changed = true;
            continue;
        }
        keep.push(slot.clone());
    }
    if !changed {
        return Ok(None);
    }
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    if keep.is_empty() {
        draft
            .remove(&[Seg::key("nestedTools")])
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    } else {
        draft
            .set(&[Seg::key("nestedTools")], Value::Array(keep))
            .map_err(|error| HarnessError::Ops(error.to_string()))?;
    }
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// 一轮工具结束：整键删 `tools`（生成回到 request 的那次提交，上游同一条）。
pub fn end_tool_slots(
    live: Id,
    snapshot: &crate::StoredDocument,
) -> Result<Option<StorageWrite>, HarnessError> {
    if snapshot.value.get("tools").is_none_or(Value::is_null) {
        return Ok(None);
    }
    let current = Revision::new(snapshot.version as u64);
    let mut draft = Draft::new(&snapshot.value, current);
    draft
        .remove(&[Seg::key("tools")])
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    Ok(Some(delta_write(live, snapshot, draft)?))
}

/// draft → 一条 `pi.live` delta 写。
fn delta_write(
    live: Id,
    snapshot: &crate::StoredDocument,
    draft: Draft,
) -> Result<StorageWrite, HarnessError> {
    let current = Revision::new(snapshot.version as u64);
    let trusted = draft
        .prepare(current)
        .map_err(|error| HarnessError::Ops(error.to_string()))?;
    let ops = trusted.into_ops();
    if ops.is_empty() {
        return Err(HarnessError::Ops(
            "tool slot change produced no ops".to_string(),
        ));
    }
    Ok(StorageWrite::DocumentChange {
        id: live,
        content: DocumentContent::Delta {
            version: snapshot.version,
            ops: Value::Array(Encoder::new().encode(&ops)),
        },
    })
}
