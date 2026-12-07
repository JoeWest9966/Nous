//! 最小轮次：pi 本体。
//!
//! 一轮 = `pi.generation` 任务（#158 接线）：建输入 → 驱动七相位 → 把 outcome 映射回
//! [`TurnOutcome`] 并补发终态 entry 的 SSE 帧。SSE 的 partial / 工具帧仍由提交观察者投影，
//! 这里不再有手写循环、不再自建 `pi.live.generation`（起轮的 `startedAt` 与续写基线在
//! `pi.generation` 的 `prepare` 里）。
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use pi_ai::provider::Provider;
use pi_ai::tool::AgentTool;
use pi_ai::{AssistantMessage, Context, Model};
use pi_durable::actor::Actor;
use pi_durable::session::Session;
use pi_durable::tasks::generation::{self, GenerationInput, ToolMachinery};
use pi_durable::tasks::generation_hooks::{GenerationHookRegistry, NoGenerationHooks};
use pi_durable::tasks::hooks::{NoToolHooks, ToolHookRegistry};
use pi_durable::types::TerminalReason;
use pi_durable::Id;

use nous_env::ExecutionEnv;

pub use crate::tool_set::ToolSet;

/// 一轮的输入。
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub conversation: i64,
    /// 终态 assistant entry 的**候选** id（旧调用方从 submission 的 user entry 派生）。
    ///
    /// #158 起答案 entry 由 `pi.generation` 在 final boundary 的提交里 mint（起轮先铸任务 id，
    /// 工具轮还会先铸 assistant / tool-result），所以驱动不再使用这个字段；保留它是为了
    /// `TurnRequest` 的调用面不变。结果 id 见 [`TurnOutcome::entry`]。
    pub entry_id: Id,
    /// 这一轮的受理 id，写进终态 entry 的 `submissionId`。
    pub submission: pi_durable::Id,
    /// live 文档的**候选** id：地址里没有在世 `pi.live` 时才用它新建（live 是会话级
    /// 单例；驱动会先按地址解析出实际要用的那份）。
    pub live: i64,
    pub model: Model,
    pub context: Context,
    pub attempt: u64,
    /// #113：接管续写时库里的半截回答（`pi.live.generation.message` 的原文）。
    /// `None` = 普通首轮。非 `None` 时它既作为 assistant prefill 交给 provider，
    /// 也在终态里与这次续写的正文拼成一条完整消息。
    pub prefill: Option<serde_json::Value>,
}

/// 一轮的结果：正文 + 终态 + 本轮实际调用的 tool call id。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    pub submission: pi_durable::Id,
    pub assistant: AssistantMessage,
    pub terminal: TerminalReason,
    pub tool_calls: Vec<String>,
    /// #70：终态 entry 的完整记录（waitMs>0 要原样回给调用方）。
    pub entry: serde_json::Value,
    /// 这一轮**睡在非就绪态**（§5.6）：驱动到睡眠点就交回宿主，submission 保持 `placed`
    /// 不结算；宿主循环到点 / signal 到达后续跑（评审 fixspec ②⑤）。
    pub parked: bool,
}

/// 应用层的轮次驱动器。
#[async_trait]
pub trait TurnDriver: Send + Sync {
    async fn run(&self, request: TurnRequest) -> Result<TurnOutcome, String>;
}

/// 组装根交下来的运行时依赖。
///
/// `ProviderRegistry` / `ToolRegistry` 不在 sessions 里造：它们属于宿主配置，
/// server 才是组装根。sessions 只消费这里的两张注册表。
///
/// `clock` 也在这里，而且**是必填的**：生产时钟的唯一实现住在 app 装配处
/// （`crates/Nous/Server/src/clock.rs`，`scripts/check-dispatcher-clock.sh` 钉着），
/// sessions 这一层只注入、不实现 —— 上一版在 `turn.rs` 里另写了一份 `WallClock`，
/// 逐字抄了 `SystemClock`（`docs/decisions.md` 2026-11-23 明令禁止复制时钟实现）。
/// 必填而不是「有默认值」：默认值一旦是冻结的虚拟表，partial 就永不出帧，而且没人发现。
#[derive(Clone)]
pub struct TurnRuntime {
    pub providers: Arc<dyn Provider>,
    /// 工具目录：实现 + 声明（`callers` / `deferred`）。给模型的表与嵌套解析面都从它解
    /// （`conversation.agent()`，见 [`ToolSet::resolve`]）。
    pub tools: Arc<ToolSet>,
    /// 这一轮用的时钟：partial 节拍闸与 `generation.startedAt` 都读它。
    pub clock: Arc<dyn pi_durable::harness::clock::Clock>,
    /// generation hook 注册表（#159：进程外扩展的七种 hook 帧路由）。
    /// `None` = 不问 hook（`NoGenerationHooks`，行为同接线前）。组装根从扩展运行时给。
    pub generation_hooks: Option<Arc<dyn GenerationHookRegistry>>,
}

/// 一次工具调用的执行环境 + 绑定到它的工具表。
///
/// `env` 就是 `HarnessOptions.env` 造出来的环境（spec §2.2）；`tools` 是绑定到这份 env 的
/// 内置工具（read/bash/... 都通过 env 读写文件、跑命令）。一次调用现造一份，和「每会话一个
/// 目录」或「每会话一个容器」是同一件事 —— 差别只在 `CallMaterials` 的实现怎么给 cwd。
pub struct ToolCallEnv {
    pub env: Arc<dyn ExecutionEnv>,
    pub tools: BTreeMap<String, Arc<dyn AgentTool>>,
}

/// 工具任务执行前的环境工厂（上游 `HarnessOptions.env` 的接缝，spec §2.2 / §8.4）。
///
/// **每次工具执行前**（fresh per call 是允许的）`build` 一次：拿到 env 与绑定它的工具。
/// 返回 `Err` → 这次调用收敛成**错误结果**（模型收到），run 不崩；`Ok(None)` = 没有环境，
/// 内置工具同样按错误结果失败。
pub trait CallMaterials: Send + Sync {
    fn build(&self, conversation: i64, cwd: Option<&str>) -> Result<Option<ToolCallEnv>, String>;
}

/// 客户端 abort 走同一个 token：cancellation 停 provider，落库终态仍由 `cancel` 做。
pub fn abort_token(session: &Session) -> CancellationToken {
    pi_durable::session::commands::cancel_token(&session)
}

/// 扩展熔断监听：进程真的死后由它调 `commands::cancel(extension_crash)`。
///
/// 幂等与 first-wins 全在 `commands::cancel` 里；这里只做「谁死了 → 哪个会话 → 哪个归因」
/// 这一跳，不另造状态。
pub async fn on_extension_process_death(
    session: &Session,
    conversation: pi_durable::Id,
    extension: impl Into<String>,
) -> Result<
    pi_durable::session::commands::CancelOutcome,
    pi_durable::session::commands::CommandError,
> {
    let _extension = extension.into();
    pi_durable::session::commands::cancel(
        session,
        pi_durable::session::commands::CancelRequest {
            conversation,
            reason: TerminalReason::ExtensionCrash,
        },
    )
    .await
}

/// 一个具体的轮次驱动器：`pi.generation` 任务 + durable harness 的提交。
/// 一轮最多读多少条 entry 当上下文。与 `wire.md` 的 `/v1/entries` 同一条上限：
/// 超了**截断不报错**，但截的是最老的（取最新的 N 条再升序）。
const TRANSCRIPT_ENTRY_LIMIT: usize = 1000;

/// 两次 partial 提交之间的默认节拍（毫秒）。上游 `settings.progress.partialIntervalMs`。
///
/// #113 之前这里是 `u64::MAX`（= 这一轮不落 partial），于是「重启发生在生成中途」时库里
/// 连半截文本都没有，续写没有断点可用。现在它是**策略默认值**：harness 判据可以经
/// [`HarnessTurnDriver::with_partial_interval_ms`] 调短，**但它不是产品旋钮** ——
/// 没有对应的 env（`docs/decisions.md` 2026-11-30）。
pub const PARTIAL_INTERVAL_MS: u64 = 100;

pub struct HarnessTurnDriver {
    session: Arc<Session>,
    runtime: TurnRuntime,
    /// 这一轮写进 entry 的 actor。来自组装根；将来认证落地只换源头，不改这里。
    actor: Actor,
    /// SSE 出口。生产由 server 注入，测试可观测。
    on_event: Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>,
    /// partial 落库节拍。默认 [`PARTIAL_INTERVAL_MS`]；harness 判据可调短。
    interval_ms: u64,
    /// 工具任务的每调用环境工厂（`HarnessOptions.env`）。`None` = 沿用装配时那张固定工具表
    /// （向后兼容；老的调用点不设它）。
    materials: Option<Arc<dyn CallMaterials>>,
    /// #160 A：`beforeTool` / `afterTool` 链（#159① 的进程外帧路由）。未装 = 不问 hook。
    tool_hooks: Option<Arc<dyn ToolHookRegistry>>,
    /// #160 A：进程外扩展运行时（扩展工具的 execute 接 `call_tool_resumed`）。未装 = 只有内置工具。
    ext_tools: Option<Arc<library_extend::Runtime>>,
    /// #160 A：判据注入的 ToolBackend（生产是 SessionToolBackend；这里给「走同一条
    /// pi.generation + pi.tool + 调度器 + SQLite 生产驱动、只换工具后端叶子」的判据用。
    tool_backend_override: Option<Arc<dyn pi_durable::tasks::tool::ToolBackend>>,
    /// #161 2a：Code Mode 宿主面。`Some` 时工具后端包上
    /// [`codemode::CodeModeBackend`](crate::codemode::CodeModeBackend)（`codemode` 进
    /// 状态机，其余原样转 SessionToolBackend）；`None` = 没配 Code Mode。
    codemode: Option<Arc<dyn crate::codemode::HostSpawner>>,
    /// #160 B：判据注入的 `maxTurns`（`with_max_turns`）。
    max_turns: Option<u64>,
    /// 多库（#176）：这一轮属于哪个库 —— 扩展工具调用的审计 / `pi.ext` 提交落到这个库。
    /// `None` = 单库 / 不指定（扩展运行时回落到默认库）。
    db_id: Option<String>,
}

impl HarnessTurnDriver {
    pub fn new(session: Arc<Session>, runtime: TurnRuntime) -> Self {
        Self {
            on_event: Arc::new(|_| {}),
            interval_ms: PARTIAL_INTERVAL_MS,
            session,
            runtime,
            actor: Actor::system("nous-app"),
            materials: None,
            tool_hooks: None,
            ext_tools: None,
            tool_backend_override: None,
            codemode: None,
            max_turns: None,
            db_id: None,
        }
    }

    /// 换 partial 节拍。**只给判据用**：生产路径不读 env、不读设置，就是
    /// [`PARTIAL_INTERVAL_MS`]（调大等于把「中途」又变回没有断点，那正是 #113 要修的病）。
    pub fn with_partial_interval_ms(mut self, interval_ms: u64) -> Self {
        self.interval_ms = interval_ms.max(1);
        self
    }

    pub fn with_actor(mut self, actor: Actor) -> Self {
        self.actor = actor;
        self
    }

    pub fn with_event_sink(
        mut self,
        sink: Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>,
    ) -> Self {
        self.on_event = sink;
        self
    }

    /// 装上「每调用环境 + 绑定工具」的工厂（`HarnessOptions.env`）。
    pub fn with_materials(mut self, materials: Arc<dyn CallMaterials>) -> Self {
        self.materials = Some(materials);
        self
    }

    /// 多库（#176）：这一轮属于哪个库。扩展工具调用据此把审计写回**本库**的提交线。
    pub fn with_db(mut self, db: Option<String>) -> Self {
        self.db_id = db;
        self
    }

    /// 装上 `beforeTool` / `afterTool` 链（#160 A / #159①）。
    pub fn with_tool_hooks(mut self, hooks: Arc<dyn ToolHookRegistry>) -> Self {
        self.tool_hooks = Some(hooks);
        self
    }

    /// 装上进程外扩展运行时（#160 A2：扩展工具经 `call_tool_resumed` 执行）。
    pub fn with_extension_tools(mut self, ext: Arc<library_extend::Runtime>) -> Self {
        self.ext_tools = Some(ext);
        self
    }

    /// 判据注入：换掉工具后端叶子，其余（任务机器 / 调度器 / 提交纪律）不变。
    pub fn with_tool_backend(
        mut self,
        backend: Arc<dyn pi_durable::tasks::tool::ToolBackend>,
    ) -> Self {
        self.tool_backend_override = Some(backend);
        self
    }

    /// #161 2a：装上 Code Mode（宿主面由组装根解析 `NOUS_CODEMODE_HOST` 后传入；
    /// 这里不读 env —— 地址/路径单来源）。`codemode` 工具的声明（callers/model、
    /// replay/safe）由组装根进 `ToolSet`；这里只接执行面。
    pub fn with_codemode(mut self, spawner: Arc<dyn crate::codemode::HostSpawner>) -> Self {
        self.codemode = Some(spawner);
        self
    }

    /// 判据注入（#160 B）：这一轮的 `maxTurns`（生产由 `pi.agent` 的设置决定，当前生产
    /// 装配不设上限；判据用这里钉住 turn_limit 结算）。`None` = 不设上限。
    pub fn with_max_turns(mut self, max_turns: Option<u64>) -> Self {
        self.max_turns = max_turns;
        self
    }
}

#[async_trait]
impl TurnDriver for HarnessTurnDriver {
    async fn run(&self, request: TurnRequest) -> Result<TurnOutcome, String> {
        let TurnRequest {
            conversation,
            submission,
            entry_id: _,
            live,
            model,
            context,
            attempt,
            prefill,
        } = request;

        // live 是会话级单例（上游 `tx.doc(LiveDoc, conversation)`）：地址里有在世化身就复用它，
        // 没有才用候选 id 建一份（候选已被系统段 / 任务占用时由这里换一个新 id）。起轮的
        // `generation`（startedAt + 续写基线）由 `prepare` 落。
        let live = pi_durable::session::commands::resolve_live_document(
            &self.session,
            conversation,
            live,
        )
        .await
        .map_err(|error| error.to_string())?;

        let backend = crate::generation_backend::ProviderBackend::new(
            self.session.clone(),
            self.runtime.clone(),
            model.clone(),
            live,
            conversation,
            attempt,
            self.interval_ms,
            prefill.as_ref().map(prefill_text).filter(|text| !text.is_empty()),
            context.messages.clone(),
            self.max_turns,
        );
        let backend = match &self.materials {
            Some(materials) => backend.with_materials(materials.clone()),
            None => backend,
        };
        let input = GenerationInput {
            conversation,
            live,
            inputs: Vec::new(),
            submission,
            // 答案 entry 的 id 交给 `pi.generation` 在边界提交里铸：起轮要先铸一个任务 id，
            // 调用方按 `entry_id + 2` 推出来的候选会与它相撞（#158）。工具轮也会先铸
            // assistant / tool-result 的 id，所以**预铸的答案 id 本身**不再安全。
            entry_id: 0,
            model: serde_json::json!({ "provider": model.provider, "modelId": model.id }),
            attempt,
            prefill,
            actor: Some(self.actor.clone()),
        };
        // #160 A：生产工具机器 —— 每个模型工具调用建 `pi.tool` 子任务（gate / park / 嵌套 /
        // 恢复全由任务机器承担），不再 `execute_tool_with` 直执行。嵌套解析面（`agent.callable`）
        // 在这里解一次（与 `tools_schema` 同一个 `conversation.agent()`）。
        let agent_state = pi_durable::session::commands::agent_state(&self.session, conversation)
            .await
            .map_err(|error| error.to_string())?;
        let callable = self.runtime.tools.callable_for(&agent_state);
        let tool_backend: Arc<dyn pi_durable::tasks::tool::ToolBackend> =
            match self.tool_backend_override.clone() {
                Some(backend) => backend,
                None => Arc::new(crate::tool_backend::SessionToolBackend::new(
                    self.session.clone(),
                    self.runtime.clone(),
                    self.materials.clone(),
                    live,
                    conversation,
                    callable,
                    self.ext_tools.clone(),
                )
                .with_db(self.db_id.clone())),
            };
        // #161 2a：装了 Code Mode 就包上驱动（codemode 进状态机，其余原样转内层）。
        let tool_backend = match self.codemode.clone() {
            Some(spawner) => Arc::new(crate::codemode::CodeModeBackend::new(
                tool_backend,
                spawner,
            )) as Arc<dyn pi_durable::tasks::tool::ToolBackend>,
            None => tool_backend,
        };
        // #161 窗口 8：开 Code Mode 时装上释放闸门 —— 调度器在预留 owned nested 之前读
        // 父任务的持久 `pi.codemode.run.deadline`（超时就不放跑子任务），并按上游上限
        // 限制在飞的模型调用。没开 Code Mode 就没有闸门（行为不变）。
        let release_gate: Option<Arc<dyn pi_durable::tasks::ReleaseGate>> =
            self.codemode.clone().map(|_| {
                crate::codemode::CodemodeReleaseGate::arc()
                    as Arc<dyn pi_durable::tasks::ReleaseGate>
            });
        let machinery = ToolMachinery {
            backend: tool_backend,
            hooks: self
                .tool_hooks
                .clone()
                .unwrap_or_else(|| Arc::new(NoToolHooks)),
            release_gate,
        };
        let outcome = generation::run_generation_with_tools(
            self.session.clone(),
            self.runtime.clock.clone(),
            Arc::new(backend),
            // #159：进程外扩展的 generation hook 帧路由（未装配 = 不问 hook，行为同接线前）。
            self.runtime
                .generation_hooks
                .clone()
                .unwrap_or_else(|| Arc::new(NoGenerationHooks)),
            machinery,
            input,
        )
        .await?;

        let status = outcome
            .outcome
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if outcome.parked {
            // 睡在非就绪态：不失败、不结算 —— run 还在，宿主循环续跑（§5.6）。
            // 空消息只是给 SSE 的占位（正文在 live 的 partial 里，由唤醒点续跑）。
            let assistant = AssistantMessage::empty(
                model.api,
                model.provider.clone(),
                model.id.clone(),
                0,
            );
            return Ok(TurnOutcome {
                submission,
                assistant,
                terminal: TerminalReason::Done,
                tool_calls: Vec::new(),
                entry: serde_json::Value::Null,
                parked: true,
            });
        }
        if status != "completed" {
            if status == "aborted" {
                return Err(
                    "aborted turn must be settled through cancel(), not a normal commit".into(),
                );
            }
            let message = outcome
                .outcome
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("generation did not complete");
            return Err(message.to_string());
        }

        // 答上的那条 entry：从已提交转录里按 outcome 的 entryId 取（不是从任务内存里猜）。
        let entry_id = outcome
            .entry_id
            .ok_or_else(|| "completed generation has no answer entry".to_string())?;
        let entries = pi_durable::session::transcript::entries_in(
            &self.session,
            conversation,
            TRANSCRIPT_ENTRY_LIMIT,
        )
        .await
        .map_err(|error| error.to_string())?;
        let entry = entries
            .iter()
            .find(|entry| entry.id == entry_id)
            .ok_or_else(|| format!("answer entry {entry_id} is not in the transcript"))?;
        let message = entry
            .model
            .as_ref()
            .and_then(|messages| messages.last())
            .cloned()
            .ok_or_else(|| format!("answer entry {entry_id} has no model message"))?;
        let assistant: AssistantMessage = serde_json::from_value(message)
            .map_err(|error| format!("answer entry {entry_id} is not an assistant message: {error}"))?;
        let value = serde_json::to_value(entry)
            .map_err(|error| format!("answer entry {entry_id} is not serializable: {error}"))?;
        let tool_calls = tool_calls_of(&entries, entry_id);

        // 终态 entry 的帧：生产路径的 partial / 工具帧由 `CommitObserver → project` 出，
        // 这里补的是轮次自己那条终态（测试的 sink 与生产的 hub 走同一份 `entry_events`）。
        for event in crate::project::entry_events(entry) {
            (self.on_event)(&event);
        }

        Ok(TurnOutcome {
            submission,
            assistant,
            terminal: TerminalReason::Done,
            tool_calls,
            entry: value,
            parked: false,
        })
    }
}

/// 一条消息 JSON 的正文文本（续写基线交给 provider 时用它）。
fn prefill_text(partial: &serde_json::Value) -> String {
    partial
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

/// 这一轮（从最后一条 user entry 到答案 entry 之间）出现过的 tool call id，按出现顺序。
///
/// `EntryRecord` 不保留 `submissionId`（那是记录上的透传字段，不是类型面），所以按**区间**认：
/// 答案 entry 之前最近一条 `pi.user` 是本轮输入，之后的 assistant / tool-result 都属于这一轮。
fn tool_calls_of(entries: &[pi_durable::types::EntryRecord], answer: Id) -> Vec<String> {
    let Some(answer_at) = entries.iter().position(|entry| entry.id == answer) else {
        return Vec::new();
    };
    let start = entries[..answer_at]
        .iter()
        .rposition(|entry| entry.kind == "pi.user")
        .map(|index| index + 1)
        .unwrap_or(0);
    let mut calls = Vec::new();
    for entry in &entries[start..answer_at] {
        let Some(messages) = &entry.model else {
            continue;
        };
        for message in messages {
            let Some(blocks) = message.get("content").and_then(serde_json::Value::as_array) else {
                continue;
            };
            for block in blocks {
                if block.get("type").and_then(serde_json::Value::as_str) == Some("toolCall") {
                    if let Some(id) = block.get("id").and_then(serde_json::Value::as_str) {
                        calls.push(id.to_string());
                    }
                }
            }
        }
    }
    calls
}

use tokio_util::sync::CancellationToken;

/// 客户端 abort / 内核超时 / 扩展进程死三源共用的 token 观察点。
pub struct AbortWatcher {
    token: tokio_util::sync::CancellationToken,
}

/// fixspec ⑤ / #178：宿主循环要知道「**哪个库的哪个会话**」现在有活轮次在驱动，
/// 才不会在到点唤醒时又起一条并发轮次去抢同一份 `pi.generation`。
///
/// 键是 `(dbId, conversation)` 而不是裸 `conversation`：两库可以有同 id 的会话
/// （各自 `next_id` 从 1 起），只按会话 id 记会串号 —— 库 A 的一轮结束会把库 B 同 id
/// 会话从「有轮次在跑」里抹掉 / 反过来让库 B 误以为有人在跑而跳过唤醒。见
/// `docs/decisions.md` 2026-12 #178「INFLIGHT 键」。
static INFLIGHT: std::sync::Mutex<Vec<(String, i64)>> = std::sync::Mutex::new(Vec::new());

/// 一条轮次（messages / 接管 / 宿主唤醒续跑）开始驱动**某库某会话**。
pub fn mark_turn_started(db: &str, conversation: i64) {
    let mut inflight = INFLIGHT.lock().expect("inflight poisoned");
    let key = (db.to_string(), conversation);
    if !inflight.contains(&key) {
        inflight.push(key);
    }
}

/// 一条轮次结束驱动**某库某会话**（成功 / 失败 / parked 都算）。
pub fn mark_turn_finished(db: &str, conversation: i64) {
    let mut inflight = INFLIGHT.lock().expect("inflight poisoned");
    inflight.retain(|(d, id)| !(d == db && *id == conversation));
}

/// 某库某会话有没有活轮次在驱动（宿主唤醒前查）。
pub fn has_inflight_turn(db: &str, conversation: i64) -> bool {
    INFLIGHT
        .lock()
        .expect("inflight poisoned")
        .iter()
        .any(|(d, id)| d == db && *id == conversation)
}

impl AbortWatcher {
    pub fn new(token: tokio_util::sync::CancellationToken) -> Self {
        Self { token }
    }
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
    pub fn cancelled(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.token.cancelled()
    }
}

#[cfg(test)]
mod inflight_tests {
    use super::{has_inflight_turn, mark_turn_finished, mark_turn_started};

    /// #178 判据：库 A 停止一轮不影响库 B 同 id 会话的 in-flight 登记。
    ///
    /// 两库可以有同 id 会话（各自 `next_id` 从 1 起）。进程级 `Vec<i64>` 时代，
    /// `mark_turn_finished(A=1)` 会把全局里的 1 抹掉，于是库 B 的会话 1 被误判成
    /// 「没人在跑」—— 宿主唤醒可能再起一条去抢同一份 `pi.generation`。改成
    /// `(dbId, id)` 后，两库的 1 互不影响。
    #[test]
    fn stopping_database_a_does_not_touch_database_b_with_the_same_id() {
        // 用带前缀的库名，避免与其它并行判据在同一个静态表上撞键。
        let db_a = "inflight-test-db-a";
        let db_b = "inflight-test-db-b";
        mark_turn_started(db_a, 7);
        mark_turn_started(db_b, 7);

        assert!(has_inflight_turn(db_a, 7), "A 的 7 应在飞");
        assert!(has_inflight_turn(db_b, 7), "B 的 7 应在飞");

        // 停掉库 A 的这一轮。
        mark_turn_finished(db_a, 7);
        assert!(!has_inflight_turn(db_a, 7), "A 停完 7 之后不该还在飞");
        assert!(
            has_inflight_turn(db_b, 7),
            "库 A 停止不许抹掉库 B 同 id 会话的 in-flight 登记"
        );

        // 收尾，别在静态表里留脏。
        mark_turn_finished(db_b, 7);
        assert!(!has_inflight_turn(db_b, 7));
    }
}
