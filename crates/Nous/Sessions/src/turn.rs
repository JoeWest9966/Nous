//! 最小轮次：pi 本体。
//!
//! 一轮 = `provider stream → 工具调用 → 唯一写者 {result, mutations} → 一条提交`。
//! durable 的 harness 是唯一写库者；本模块只定义轮次的公共面与终态语义。
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use pi_ai::provider::{Provider, SimpleStreamOptions};
use pi_ai::tool::AgentTool;
use pi_ai::{AssistantMessage, Context, Message, Model, StopReason};
use pi_durable::actor::Actor;
use pi_durable::harness::generation::{
    self, assistant_entry, generation_change, live_record, ClassifyRequest, RetryPolicy,
    StreamRequest,
};
use pi_durable::harness::live;
use pi_durable::harness::live::{
    admit_tool_slots, append_tool_output, end_tool_slots, finish_tool_slot, set_tool_output,
    start_tool_slot, unoffer_tool_slot, SlotProgress, ToolSlot, ToolStatus,
};
use pi_durable::harness::agent::{to_tool_declaration, Agent, AgentState};
use pi_durable::harness::clock::Clock;
use pi_durable::harness::registry::ToolDecl;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::types::TerminalReason;

use pi_durable::{DocumentContent, Id, StorageWrite, StoredDocument};
use nous_env::ExecutionEnv;
use pi_ai::TextContentOrImage;
use pi_ai::tool::ToolResultPartial;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// 一轮的输入。
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub conversation: i64,
    /// 终态 assistant entry 的 id（调用方从 submission 的 user entry 派生）。
    pub entry_id: Id,
    /// 这一轮的受理 id，写进终态 entry 的 `submissionId`。
    pub submission: pi_durable::Id,
    /// live 文档的**候选** id：地址里没有在世 `pi.live` 时才用它新建（live 是会话级
    /// 单例，`seed_live` 会按地址解析出实际要用的那份并返回，见那里）。
    pub live: i64,
    pub model: Model,
    pub context: Context,
    pub attempt: u64,
    /// #113：接管续写时库里的半截回答（`pi.live.generation.message` 的原文）。
    /// `None` = 普通首轮。非 `None` 时它既作为 assistant prefill 交给 provider，
    /// 也在终态里与这次续写的正文拼成一条完整消息（`merge_prefill`）。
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
    /// 工具目录：实现 + 声明（`callers` / `deferred`）。**每轮按会话的 `pi.agent` 再解析**
    /// （`modelTools` 只收窄模型面，见 [`ToolSet::resolve`]）。
    pub tools: Arc<ToolSet>,
    /// 这一轮用的时钟：partial 节拍闸与 `generation.startedAt` 都读它。
    pub clock: Arc<dyn pi_durable::harness::clock::Clock>,
}

/// 宿主交给一轮的**工具目录**：工具实现 + 声明面（spec §7.3 的 `callers` / `deferred`）。
///
/// 为什么实现与声明分开放：`Arc<dyn AgentTool>` 只有 pi-ai 的 schema，`callers` / `deferred`
/// 是应用元数据（`nous.json` / 扩展握手给的），模型永远不该看见它们。目录把它们配起来，
/// [`resolve`](Self::resolve) 再把「这一轮给模型什么、嵌套调用能解析什么」算成三张表。
#[derive(Clone, Default)]
pub struct ToolSet {
    tools: BTreeMap<String, Arc<dyn AgentTool>>,
    declarations: BTreeMap<String, ToolDecl>,
}

impl ToolSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// 装一个工具，声明取缺省（`callers` = 两者都行、不 `deferred`）。
    pub fn insert(&mut self, name: impl Into<String>, tool: Arc<dyn AgentTool>) {
        self.insert_declared(name, tool, ToolDecl::new(""));
    }

    /// 装一个工具，连同它的声明（`callers` / `deferred`）。声明里的 `name` 会被工具名覆盖。
    pub fn insert_declared(
        &mut self,
        name: impl Into<String>,
        tool: Arc<dyn AgentTool>,
        mut decl: ToolDecl,
    ) {
        let name = name.into();
        decl.name = name.clone();
        self.declarations.insert(name.clone(), decl);
        self.tools.insert(name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        self.tools.get(name).cloned()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 目录里的工具名（按名字序）。装配点用它填 `plugin` / `tool_names` 这类清单。
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// 实现表的副本（没有每调用环境时，一轮直接用目录里的工具跑）。
    pub fn to_map(&self) -> BTreeMap<String, Arc<dyn AgentTool>> {
        self.tools.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// 目录里的全部声明，按名字序（缺省声明的补上 `ToolDecl::new`）。
    pub fn declarations(&self) -> Vec<ToolDecl> {
        self.tools
            .keys()
            .map(|name| {
                self.declarations
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| ToolDecl::new(name.clone()))
            })
            .collect()
    }

    /// `conversation.agent()` 的工具面：存储选择 × 目录 → 三张表。
    pub fn resolve(&self, state: &AgentState) -> Agent {
        pi_durable::harness::agent::resolve_declarations(state, self.declarations())
    }

    /// 嵌套调用（`executeTool()`）的解析面（`agent.callable`）：生产 `ToolBackend::callable`
    /// 就是拿它回答「这条会话里工具之间能调谁」。
    pub fn callable_for(&self, state: &AgentState) -> Vec<ToolDecl> {
        self.resolve(state).callable
    }
}

impl From<BTreeMap<String, Arc<dyn AgentTool>>> for ToolSet {
    fn from(tools: BTreeMap<String, Arc<dyn AgentTool>>) -> Self {
        let mut set = Self::new();
        for (name, tool) in tools {
            set.insert(name, tool);
        }
        set
    }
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

/// 一个具体的轮次驱动器：provider 流 → 工具调用 → durable harness 一次提交。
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

    /// 起轮的第一件事：把 `pi.live.generation` 摆成这一轮的**起点**，返回实际使用的
    /// live 文档 id（地址里已有在世化身时与传入的候选 id 不同 —— 见函数体里的单例注释）。
    ///
    /// 三件事，一次提交：
    ///
    /// 1. **文档在**：`generation::flush` 只写已存在的文档（`MissingDocument`），live 不在，
    ///    partial 就无处可落（#113 的全部前提）；
    /// 2. **`startedAt`**：这一轮**开始生成**的墙钟（加法字段）。启动扫描用它算「死了多久」，
    ///    不再用用户提问那条 entry 的时间戳 —— 否则一次超过 10 分钟的长生成被重启就必判
    ///    `abandoned`。它还有一个用途：接管路径的屏障就等这个键（见 `resume_orphan`）；
    /// 3. **续写的基线**：`prefill` 存在时把 `generation.message` 归一成「一条文本块 = 半截
    ///    正文」。**这是 P0 的那条修法**：flush 的 diff 从这份基线起算，于是续写的每一片都是
    ///    `a`（追加）→ `text_delta` 帧；不然 diff 是「半截 → 只剩续写片段」，投影出的是
    ///    `Block`（整块替换），客户端上的正文会被抹掉再从零长回来，中途再崩就永久只剩片段。
    async fn seed_live(
        &self,
        candidate: Id,
        conversation: i64,
        attempt: u64,
        prefill: Option<&str>,
        started_at: u64,
    ) -> Result<Id, String> {
        // get-or-create 的「get」半边：地址里有在世化身就复用它，没有才走候选 id。
        // live 是会话级单例（上游 `tx.doc(LiveDoc, conversation)`）：每轮收尾只清
        // `generation`、从不退役，所以从第二轮起必须复用同一份文档 —— 再拿新 id 去
        // `DocumentCreate` 会被 `AddressAlreadyCurrent` 拒（那曾让一个会话只能成功跑
        // 一轮：第二轮起 `live commit refused` → submission 全收敛成 `model_error`）。
        let live = pi_durable::session::commands::current_live_document(&self.session, conversation)
            .await
            .map_err(|error| error.to_string())?
            .unwrap_or(candidate);
        let existing = self
            .session
            .snapshot(live)
            .await
            .map_err(|error| error.to_string())?;
        // 半截正文缺席（首轮 / 世界 B）或只有非文本块时不碰消息，别把库里已有的东西删掉。
        //
        // 归一化**只换 `content`**（其它字段原样留着）：`usage` / `timestamp` / `api` 这些
        // 是那次生成本来的元数据，重写它们会让这次提交多出一帧整条 `message`（对客户端是
        // 一次无谓的整条替换）。内容恰好已经是一条文本块时，这次提交完全不碰消息 ——
        // 续写的第一帧就只会是追加。
        let existing_message = existing
            .as_ref()
            .and_then(|snapshot| snapshot.value.get("generation"))
            .and_then(|generation| generation.get("message"))
            .cloned();
        let baseline = match prefill {
            Some(prefix) if !prefix.trim().is_empty() => {
                let mut message = existing_message
                    .filter(serde_json::Value::is_object)
                    .unwrap_or_else(|| baseline_message(prefix));
                message["content"] = serde_json::json!([{ "type": "text", "text": prefix }]);
                Some(message)
            }
            _ => existing_message,
        };
        let generation = pi_durable::harness::live::LiveGeneration {
            attempt,
            started_at: Some(started_at),
            message: baseline,
            retry: None,
            deferred: None,
        };
        let writes = match &existing {
            None => vec![StorageWrite::DocumentCreate {
                id: live,
                record: serde_json::to_value(live_record(live, conversation))
                    .map_err(|error| error.to_string())?,
                content: DocumentContent::Base {
                    version: 0,
                    value: serde_json::json!({
                        "generation": serde_json::to_value(&generation)
                            .map_err(|error| error.to_string())?,
                    }),
                },
            }],
            Some(snapshot) => vec![generation_change(live, snapshot, Some(&generation))
                .map_err(|error| error.to_string())?],
        };
        let committed = self
            .session
            .commit(writes, CommitOptions::default())
            .await
            .map_err(|error| error.to_string())?;
        if committed.stored == 0 {
            return Err(format!("live commit refused: {:?}", committed.refused));
        }
        Ok(live)
    }
}

/// 读快照 → 造一条 `pi.live` 写 → 提交。**每次状态转换各调一次**（D4 #153 的纪律：
/// 书签类变更没有自家节拍，不许攒到下一次别的事件）。构造器返回 `None` = 这次转换无写
/// （槽不在、轮里没有调用），不提交空批。
async fn commit_live_change(
    session: &Session,
    live: Id,
    build: impl Fn(&StoredDocument) -> Result<Option<StorageWrite>, pi_durable::harness::HarnessError>,
) -> Result<(), String> {
    let snapshot = session
        .snapshot(live)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("pi.live {live} 不在：起轮那次提交没落库"))?;
    let Some(write) = build(&snapshot).map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let committed = session
        .commit(vec![write], CommitOptions::default())
        .await
        .map_err(|error| error.to_string())?;
    if committed.stored == 0 {
        return Err(format!("live commit refused: {:?}", committed.refused));
    }
    Ok(())
}

/// 一个工具槽的进度发布器（`on_update` 收 partial → 节流提交进 `pi.live.tools`）。
///
/// 纪律（D4 #153）：节流**只管进度、不管状态** ——
/// [`commit_live_change`] 的每次状态转换提交都不经过时间闸；只有输出增量按
/// [`live::output_pause_ms`]（100 ms 最小间隔 + 100 KiB/s 配速）节流，且任何时刻至多一次
/// 提交在飞（单飞：期间到达的 partial 合并进下一次）。上游用 `Progress` + deferred commit，
/// 本库 deferred 不做（decisions 永久），所以每次都是真提交。
struct ToolSlotPublisher {
    live: Id,
    session: Arc<Session>,
    clock: Arc<dyn Clock>,
    call_id: String,
    inner: Arc<PublisherInner>,
}

impl Clone for ToolSlotPublisher {
    fn clone(&self) -> Self {
        Self {
            live: self.live,
            session: self.session.clone(),
            clock: self.clock.clone(),
            call_id: self.call_id.clone(),
            inner: self.inner.clone(),
        }
    }
}

/// 发布器共享的那一半（闭包与驱动方同一个状态；`Clone` 只是 `Arc` 的克隆）。
struct PublisherInner {
    state: Mutex<PublisherState>,
    /// 单飞：一次提交在飞时不另起（期间的变化合并进下一次）。
    in_flight: AtomicBool,
    /// 最后一次提交的任务（`stop_and_flush` 等它落定，再做终局 flush）。
    last_handle: Mutex<Option<JoinHandle<()>>>,
}

/// 发布器攒着的那一截：工具交来的**全量**输出（bash 每次给全量）vs 已提交的。
struct PublisherState {
    /// 工具交来的最新全文。
    latest: String,
    /// 已提交进 `pi.live` 的前缀（追加配准；配不上就整段覆盖）。
    published: String,
    dirty: bool,
    /// 下一次进度提交最早的时刻（`None` = 还没提交过，下一个 partial 立刻提交）。
    next_at: Option<u64>,
}

impl ToolSlotPublisher {
    fn new(live: Id, session: Arc<Session>, clock: Arc<dyn Clock>, call_id: String) -> Self {
        Self {
            live,
            session,
            clock,
            call_id,
            inner: Arc::new(PublisherInner {
                state: Mutex::new(PublisherState {
                    latest: String::new(),
                    published: String::new(),
                    dirty: false,
                    next_at: None,
                }),
                in_flight: AtomicBool::new(false),
                last_handle: Mutex::new(None),
            }),
        }
    }

    /// 交给 `AgentTool::execute` 的 `on_update`：**同步**回调，只攒 + 排提交。
    /// 每次调用现造一份闭包（Arc 克隆共享同一个状态），工具整个 `execute` 只拿一份。
    fn on_update(&self) -> Arc<dyn Fn(ToolResultPartial) + Send + Sync> {
        let publisher = self.clone();
        Arc::new(move |partial| publisher.observe(partial))
    }

    fn observe(&self, partial: ToolResultPartial) {
        let text = partial_text(&partial);
        let mut state = self.inner.state.lock().expect("not poisoned");
        if text.is_empty() {
            return;
        }
        state.latest = text;
        state.dirty = true;
        let due = state.next_at.is_none_or(|at| self.clock.now_ms() >= at);
        drop(state);
        if !due {
            return;
        }
        // 单飞：在飞就让 dirty 留着（终局 flush 收走）。
        if self
            .inner
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let publisher = self.clone();
        let handle = tokio::spawn(async move { publisher.publish().await; });
        *self.inner.last_handle.lock().expect("not poisoned") = Some(handle);
    }

    /// 一次进度提交：快照 → 追加（或整段覆盖）→ 提交。返回写入的字节数（配速用）。
    async fn publish(&self) -> usize {
        let (chunk, whole) = {
            let mut state = self.inner.state.lock().expect("not poisoned");
            if !state.dirty || state.latest.is_empty() {
                state.dirty = false;
                self.inner.in_flight.store(false, Ordering::SeqCst);
                return 0;
            }
            state.dirty = false;
            let aligned = state.latest.starts_with(&state.published);
            let chunk = if aligned {
                state.latest[state.published.len()..].to_string()
            } else {
                state.published.clear();
                state.latest.clone()
            };
            (chunk, !aligned)
        };
        if chunk.is_empty() {
            self.inner.in_flight.store(false, Ordering::SeqCst);
            return 0;
        }
        let written = match self.write_output(&chunk, whole).await {
            Ok(bytes) => bytes,
            Err(error) => {
                // 进度提交失败不拖垮这一轮：输出回到「未提交」，终局 flush 再试一次。
                eprintln!("nous-sessions: 工具 {} 进度提交失败（{error}），终局 flush 重试", self.call_id);
                self.inner.in_flight.store(false, Ordering::SeqCst);
                return 0;
            }
        };
        {
            let mut state = self.inner.state.lock().expect("not poisoned");
            if whole {
                state.published = chunk.clone();
            } else {
                state.published.push_str(&chunk);
            }
            state.next_at = Some(self.clock.now_ms() + live::output_pause_ms(written));
        }
        self.inner.in_flight.store(false, Ordering::SeqCst);
        written
    }

    /// 快照 → 追加 / 覆盖 → 一次提交。
    async fn write_output(&self, chunk: &str, whole: bool) -> Result<usize, String> {
        let snapshot = self
            .session
            .snapshot(self.live)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("pi.live {} 不在：起轮那次提交没落库", self.live))?;
        let write = if whole {
            set_tool_output(self.live, &snapshot, &self.call_id, chunk)
        } else {
            append_tool_output(self.live, &snapshot, &self.call_id, chunk)
        }
        .map_err(|error| error.to_string())?;
        let Some(write) = write else {
            return Ok(0);
        };
        let committed = self
            .session
            .commit(vec![write], CommitOptions::default())
            .await
            .map_err(|error| error.to_string())?;
        if committed.stored == 0 {
            return Err(format!("live commit refused: {:?}", committed.refused));
        }
        Ok(utf8_len(chunk))
    }

    /// 工具 `execute` 返回之后：等在飞的那次落定，再做**终局 flush**（上游：终态提交前的
    /// 最后一次 flush）。dirty 还在就再提交一次。
    async fn stop_and_flush(&self) {
        let handle = self
            .inner
            .last_handle
            .lock()
            .expect("not poisoned")
            .take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        while self.inner.state.lock().expect("not poisoned").dirty {
            self.publish().await;
        }
    }
}

/// `on_update` 载荷里的正文（文本块拼起来；图片等非文本块不计入工具输出）。
fn partial_text(partial: &ToolResultPartial) -> String {
    partial
        .content
        .iter()
        .filter_map(|block| match block {
            TextContentOrImage::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

/// chunk 的 UTF-8 字节数（配速按字节算，与上游 `utf8ByteLength` 同一条）。
fn utf8_len(text: &str) -> usize {
    text.len()
}

/// 续写基线：库里的半截正文收成**一条** assistant 消息。
///
/// 为什么归一成一条文本块：`flush` 的 `attach_prefill` 要能在同一个块上追加（`a` 而不是
/// `s`）。半截原文可能有多个文本块（老形状 / provider 分段），先拼平才不会在第一次 diff
/// 时整个数组换一遍。
fn baseline_message(prefix: &str) -> serde_json::Value {
    serde_json::json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": prefix }],
        "stopReason": "pending",
    })
}

#[async_trait]
impl TurnDriver for HarnessTurnDriver {
    async fn run(&self, request: TurnRequest) -> Result<TurnOutcome, String> {
        let TurnRequest {
            conversation,
            submission,
            entry_id,
            live,
            model,
            mut context,
            attempt,
            prefill,
        } = request;

        // 转录 → 上下文。**按会话查，不按 id 猜**：id 是全局单调的，从 1 往上扫第一个
        // 缺失就断（真机上那一断等于把整段对话丢了，供应商只收到工具清单）。
        let transcript = pi_durable::session::transcript::entries_in(
            &self.session,
            conversation,
            TRANSCRIPT_ENTRY_LIMIT,
        )
        .await
        .map_err(|error| error.to_string())?;
        // A4：按 head 标记折出**当前活动上下文**（reset / compaction 之后的旧 entry 模型不再看见）。
        // 不自己拼 model 数组：那份语义与 `pi.generation` 共用 `active_messages`，两处各写一遍
        // 迟早会一边记住 head、一边忘。
        let transcript_values: Vec<serde_json::Value> = transcript
            .iter()
            .filter_map(|entry| serde_json::to_value(entry).ok())
            .collect();
        for message in pi_durable::tasks::generation::active_messages(&transcript_values) {
            if let Ok(message) = serde_json::from_value::<Message>(message) {
                context.messages.push(message);
            }
        }
        // #113：半截回答作为 **assistant prefill** 交给 provider —— 让它「接着写」，
        // 而不是从头重生成（那会让客户端看到字被清空重来）。转录里没有它（partial 不落
        // entry），所以它天然是最后一条消息。
        //
        // **解析失败不许静默吞掉**（review 抓到的 R1 违纪）：`if let Err(_)` 会让这一轮悄悄
        // 退化成「没有 prefill 的首轮」——provider 从头写一遍，而半截还留在库里被拼在后面，
        // 两条完整的回答连成一段，读起来通顺、语义断掉。这里显式失败：这一轮按「无法续写」
        // 收敛（`start_turn` 的失败路径把 submission 判 `unanswered`），不要把坏数据写进历史。
        let prefill_message = match prefill.as_ref() {
            None => None,
            Some(partial) => match serde_json::from_value::<Message>(partial.clone()) {
                Ok(Message::Assistant(message)) => Some(message),
                Ok(_) => {
                    return Err(
                        "#113 续写：库里的半截回答不是 assistant 消息（generation.message 只该放                          assistant prefill）"
                            .to_string(),
                    )
                }
                Err(error) => {
                    return Err(format!(
                        "#113 续写：库里的半截回答解析失败（{error}）—— 这一轮按「无法续写」收敛，                         不许静默当成首轮重跑"
                    ))
                }
            },
        };
        let prefill_text = prefill_message
            .as_ref()
            .map(|message| content_text(&message.content))
            .unwrap_or_default();
        if let Some(message) = &prefill_message {
            context.messages.push(Message::Assistant(message.clone()));
        }
        // `conversation.agent()` 的工具面（spec §2.2 / §7.3）：存储选择（`pi.agent` 的 `tools` /
        // `modelTools`）× 目录声明 → 给模型的 `tools`（已启用、`callers` 含 model、被 `modelTools`
        // 选中）与嵌套调用解析用的 `callable`。**`modelTools` 只收窄模型面**，不动 `callable`。
        let agent_state = pi_durable::session::commands::agent_state(&self.session, conversation)
            .await
            .map_err(|error| error.to_string())?;
        let agent = self.runtime.tools.resolve(&agent_state);
        // 模型可见的声明只留 pi-ai `Tool` 的字段：`callers` / `deferred` 是应用元数据，不进转录。
        let tool_list: Vec<pi_ai::Tool> = agent
            .tools
            .iter()
            .filter_map(|decl| {
                self.runtime
                    .tools
                    .get(&decl.name)
                    .map(|tool| to_tool_declaration(decl, tool.schema()))
            })
            .collect();
        context.tools = tool_list;

        // #113：让「中途」有断点。流式开始**之前**先把 `pi.live` 摆成这一轮的起点
        // （文档 + `startedAt` + 续写基线，见 `seed_live`）。没有这份文档 `flush` 拿不到快照
        // （`MissingDocument`），半截回答就一个字节都不会落库，重启后「续写」没有断点可接。
        let clock = self.runtime.clock.clone();
        // `seed_live` 返回实际使用的 live 文档 id：地址里有在世化身（第二轮起）时它
        // 与 `live` 不同，后续 flush / 终态 / 清 generation 都必须用这份。
        let live = self
            .seed_live(
                live,
                conversation,
                attempt,
                Some(prefill_text.as_str()),
                clock.now_ms(),
            )
            .await?;

        let opts = SimpleStreamOptions::new().with_signal(abort_token(&self.session));
        let stream = self
            .runtime
            .providers
            .stream_simple(&model, &context, &opts)
            .await;
        let stream_request = StreamRequest {
            live,
            conversation,
            attempt,
            // 节拍是策略默认值（100ms）。续写靠的就是这些 partial 落在 `pi.live.generation`。
            interval_ms: self.interval_ms,
            // 续写的半截正文是**流的基线**：每次 partial 都拼在正文前面再算 diff，于是
            // 提交出来的是 `a`（追加）→ `text_delta` 帧，客户端的正文接着长，不被抹掉。
            prefill: if prefill_text.is_empty() {
                None
            } else {
                Some(prefill_text.clone())
            },
        };
        let mut assistant = generation::stream_response(
            &self.session,
            &stream_request,
            stream,
            None,
            clock.clone(),
        )
        .await
        .map_err(|error| error.to_string())?;

        let mut tool_calls = Vec::new();
        let tool_blocks: Vec<_> = assistant
            .content
            .iter()
            .filter_map(|block| match block {
                pi_ai::Content::ToolCall(call) => Some(call.clone()),
                _ => None,
            })
            .collect();

        // D4 #153：工具轮开始 —— 全部槽 `pending`，**一次提交**（上游在「追加工具调用那条
        // assistant」的提交里建全部槽；本库最小轮次没有那条 entry，提交点就是开跑前这一次）。
        // 纪律：每次状态转换自带一次提交，不许攒到下一次别的事件。
        let slots: Vec<ToolSlot> = tool_blocks
            .iter()
            .map(|call| ToolSlot {
                progress: SlotProgress {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    status: ToolStatus::Pending,
                    output: None,
                    dropped_bytes: None,
                    dropped_lines: None,
                    details: None,
                    diagnostics: None,
                },
                task_id: None,
                unoffered: false,
                entry: None,
            })
            .collect();
        if !slots.is_empty() {
            commit_live_change(&self.session, live, |snapshot| {
                admit_tool_slots(live, snapshot, &slots)
            })
            .await?;
        }

        for call in tool_blocks.iter() {
            tool_calls.push(call.id.clone());

            // 请求里没提供这个工具（spec §7.3）：任务不跑，槽标 `unoffered`，错误结果回给模型。
            // 这一条同时兜住 `modelTools` 收窄与 `callers:["tools"]`：模型点得到一个它没被给的
            // 名字，也只能拿到 `tool_unavailable` —— 工具之间的调用不走这条门。
            if !agent.offers(&call.name) {
                commit_live_change(&self.session, live, |snapshot| {
                    unoffer_tool_slot(live, snapshot, &call.id)
                })
                .await?;
                context.messages.push(Message::ToolResult(Box::new(
                    pi_ai::types::ToolResultMessage {
                        role: Default::default(),
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: pi_ai::tool::AgentToolResult::text(format!(
                            "Tool {} is not available",
                            call.name
                        ))
                        .into_content(),
                        details: None,
                        usage: None,
                        added_tool_names: Vec::new(),
                        is_error: true,
                        timestamp: chrono_millis() as i64,
                    },
                )));
                continue;
            }

            // spec §8.4：**每次执行前**用 `HarnessOptions.env` 造一次环境，并在它上面跑工具。
            // fresh per call 是允许的（`edit` / `write` 按 env 的 id + 路径串行化）。env 抛错
            // 或没有环境 → 这次调用收敛成错误结果（模型收到），run 不崩。
            let mut env_error: Option<String> = None;
            let tools: BTreeMap<String, Arc<dyn AgentTool>> = match &self.materials {
                Some(materials) => match materials.build(conversation, None) {
                    Ok(Some(setup)) => setup.tools,
                    Ok(None) => {
                        env_error = Some("没有执行环境（HarnessOptions.env 返回 None）".to_string());
                        BTreeMap::new()
                    }
                    Err(error) => {
                        env_error = Some(error);
                        BTreeMap::new()
                    }
                },
                None => self.runtime.tools.to_map(),
            };
            if let Some(error) = env_error {
                // 槽没跑过（pending → done，不进 running）：状态转换照样自带一次提交。
                commit_live_change(&self.session, live, |snapshot| {
                    finish_tool_slot(live, snapshot, &call.id, None)
                })
                .await?;
                context.messages.push(Message::ToolResult(Box::new(
                    pi_ai::types::ToolResultMessage {
                        role: Default::default(),
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: pi_ai::tool::AgentToolResult::text(format!(
                            "environment error: {error}"
                        ))
                        .into_content(),
                        details: None,
                        usage: None,
                        added_tool_names: Vec::new(),
                        is_error: true,
                        timestamp: chrono_millis() as i64,
                    },
                )));
                continue;
            }
            let tool = match tools.get(&call.name) {
                Some(tool) => tool,
                None => {
                    // 未知工具：槽先收尾（done），再按既有行为报错 —— 不把 `tools` 留在
                    // live 里（下一次提交 `checkpoint_when` 就永远为假）。
                    commit_live_change(&self.session, live, |snapshot| {
                        finish_tool_slot(live, snapshot, &call.id, None)
                    })
                    .await?;
                    return Err(format!("unknown tool: {}", call.name));
                }
            };
            // pending → running：**一次提交，不被节流闸住**（节流只管进度，ticket D4）。
            // 客户端在这一次提交里就看到 `running` —— 不等工具结束。
            commit_live_change(&self.session, live, |snapshot| {
                start_tool_slot(live, snapshot, &call.id)
            })
            .await?;
            // 跑工具：进度经 `on_update` 收，节流后提交进槽（见 `ToolSlotPublisher`）。
            let publisher =
                ToolSlotPublisher::new(live, self.session.clone(), clock.clone(), call.id.clone());
            let executed = tool
                .execute(
                    &call.id,
                    call.arguments.clone(),
                    abort_token(&self.session),
                    publisher.on_update(),
                )
                .await;
            // 终局 flush（等在飞的那次落定，再补最后一截），然后 running → done。
            publisher.stop_and_flush().await;
            commit_live_change(&self.session, live, |snapshot| {
                finish_tool_slot(live, snapshot, &call.id, None)
            })
            .await?;
            let result = executed.map_err(|error| error.to_string())?;
            context.messages.push(Message::ToolResult(Box::new(
                pi_ai::types::ToolResultMessage {
                    role: Default::default(),
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    content: result.into_content(),
                    details: None,
                    usage: None,
                    added_tool_names: Vec::new(),
                    is_error: false,
                    timestamp: chrono_millis() as i64,
                },
            )));
        }

        // 工具轮结束：整键删 `tools`（生成回到 request 的那次提交；之后 live 是完整 base，
        // delta 链最多跨一次生成或一轮工具的重叠执行 —— 上游 checkpoint_when 那条 REMINDER）。
        if !tool_blocks.is_empty() {
            commit_live_change(&self.session, live, |snapshot| {
                end_tool_slots(live, snapshot)
            })
            .await?;
        }

        if !tool_calls.is_empty() {
            let stream = self
                .runtime
                .providers
                .stream_simple(&model, &context, &opts)
                .await;
            assistant =
                generation::stream_response(&self.session, &stream_request, stream, None, clock)
                    .await
                    .map_err(|error| error.to_string())?;
        }

        // #113：续写的终态是「半截 + 续写」一条消息（历史里仍只有一个 assistant 气泡）。
        let assistant = match &prefill {
            Some(partial) => {
                let prefix_blocks = text_blocks(partial);
                merge_prefill(&prefix_blocks, assistant)
            }
            None => assistant,
        };

        let terminal = if assistant.stop_reason == StopReason::Aborted {
            return Err("aborted turn must be settled through cancel(), not a normal commit".into());
        } else if assistant.stop_reason == StopReason::Error {
            return Err(assistant
                .error_message
                .clone()
                .unwrap_or_else(|| "provider returned an error".to_string()));
        } else {
            pi_durable::types::TerminalReason::Done
        };
        // 一轮的所有写一次提交：终态 entry、清 live、submission done。
        // live 一定在：起轮时 `seed_live` 建/写过它（这也是接管路径的屏障等的那次提交）。
        // 不在就不是「首轮」，而是那一步的提交被拒了 —— 明确报错，不在这里补建。
        let live_snapshot = self
            .session
            .snapshot(live)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("pi.live {live} 不在：起轮那次提交没落库"))?;
        let entry_id: Id = entry_id;
        let mut writes = Vec::new();
        // 终态 entry 同时记下工具调用与结果（同一个 submissionId），不再另造 id。
        let mut final_entry = assistant_entry(
                &ClassifyRequest {
                    live,
                    conversation,
                    attempt,
                    entry_id,
                    retry: RetryPolicy::default(),
                    retryable: false,
                    overflow: None,
                    reason: terminal,
                    actor: self.actor.clone(),
                },
                &assistant,
                &self.actor,
            )
            .map_err(|error| error.to_string())?;
        final_entry["submissionId"] = serde_json::json!(submission);
        if !tool_calls.is_empty() {
            final_entry["data"] = serde_json::json!({
                "toolCalls": tool_calls,
                "toolResults": assistant.content.iter().filter_map(|block| match block {
                    pi_ai::Content::Text(text) => Some(text.text.clone()),
                    _ => None,
                }).collect::<Vec<_>>(),
            });
        }
        writes.push(pi_durable::StorageWrite::Entry(final_entry.clone()));
        if live_snapshot
            .value
            .get("generation")
            .is_some_and(|generation| !generation.is_null())
        {
            // 起轮已经写过 `generation`（`startedAt` + 续写基线），所以这一条清除是必须的：
            // 留着它，下次启动会把这条已经答完的 live 当成孤儿，`checkpoint_when` 也永远为假。
            writes.push(
                generation_change(live, &live_snapshot, None).map_err(|error| error.to_string())?,
            );
        }
        // 一轮只有这一个写者：建 live、写终态、清 live、关 submission 全在这一条里。
        let committed = self
            .session
            .commit(writes, CommitOptions::default())
            .await
            .map_err(|error| error.to_string())?;
        if committed.stored == 0 {
            return Err(format!("turn commit refused: {:?}", committed.refused));
        }

        if let Some(publication) = committed.publication {
            for change in publication.changes {
                match change {
                    pi_durable::session::CommitChange::Entry(entry) => {
                        // 终态/工具 entry 都是定性事件：按 wire 的形状交给出口，
                        // 不让 SSE 投影长在会话层里（投影仍在 server）。
                        let value = serde_json::to_value(&entry).unwrap_or_default();
                        let event = match entry.kind.as_str() {
                            "pi.user" => nous_wire::RemoteEvent::MessageStart {
                                message: entry
                                    .model
                                    .as_ref()
                                    .and_then(|m| m.last())
                                    .cloned()
                                    .unwrap_or(value.clone()),
                                message_id: Some(entry.id.to_string()),
                            },
                            "pi.assistant" => nous_wire::RemoteEvent::MessageEnd {
                                entry: Some(value.clone()),
                                message: None,
                                message_id: None,
                            },
                            _ => nous_wire::RemoteEvent::EntryAppended {
                                entry: value.clone(),
                            },
                        };
                        (self.on_event)(&event);
                        if entry.kind == "pi.user" {
                            (self.on_event)(&nous_wire::RemoteEvent::EntryAppended {
                                entry: value,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        // #70：assistant entry 落库后把 submission 从 queued 推到 done。
        // 这是第二次提交（entry 与 submission 分表），但都在同一个 Session 写者里。
        pi_durable::session::commands::settle_submission(
            &self.session,
            submission,
            entry_id,
        )
        .await
        .map_err(|error| error.to_string())?;

        Ok(TurnOutcome {
            submission,
            assistant,
            terminal,
            tool_calls,
            entry: final_entry,
        })
    }
}

/// 把「库里的半截回答」与「这次续写的正文」收成一条终态消息。
///
/// 两条路，**都不许静默**（`docs/decisions.md` 2026-11-30 的 R1；review 的原话是
/// 「不许静默拼接两段」）：
///
/// - **provider 从头重写**：新正文的**开头**就是半截的开头（回显了 prefill，或者压根没吃
///   它、自己重写了一遍整轮）→ 用它的全文，**不叠两遍**，并在日志里留一行；
/// - **接着写**（常态）：新正文是后半段 → 半截的文本块在前，这一轮的块在后。
///
/// 第二条不是「偷偷拼两段」：客户端在 SSE 上看到的就是同一段文本的追加
/// （`pi.live.generation.message` 的基线 + `a` 操作），终态只是它的最后一帧；
/// 真正被禁的是「没有 prefill 却把两段完整的回答粘起来」—— 那种情况第一条会把它认出来
/// 并**整轮重写**（`docs/decisions.md` 2026-12-01「续写基线与退化路径」）。
///
/// **只搬文本块**：thinking / toolCall 属于「哪一次生成」，把上一辈子的工具调用抄进这一轮
/// 的终态，会在历史里留一张永远没有结果的工具卡片。
fn merge_prefill(
    prefix_blocks: &[serde_json::Value],
    message: AssistantMessage,
) -> AssistantMessage {
    let prefix = blocks_text(prefix_blocks);
    if prefix.trim().is_empty() {
        return message;
    }
    let Ok(mut value) = serde_json::to_value(&message) else {
        eprintln!(
            "nous-sessions: 续写：终态消息序列化失败，这一轮只能保留 provider 的正文（半截留在 \
             pi.live 的那份基线里）"
        );
        return message;
    };
    let continuation = blocks_text(&text_blocks(&value));
    if continuation.trim_start().starts_with(prefix.trim())
        || looks_like_a_rewrite(&continuation, &prefix)
    {
        // provider 从头写了（回显 prefill 或自己重写）：正文里已经有半截，别叠第二遍。
        eprintln!(
            "nous-sessions: 续写：provider 输出以半截开头（重写/回显了 prefill），终态用它的全文、\
             不拼接（decisions 2026-11-30 R1）"
        );
        return message;
    }
    let mut merged = prefix_blocks.to_vec();
    if let Some(rest) = value.get("content").and_then(serde_json::Value::as_array) {
        merged.extend(rest.iter().cloned());
    }
    value["content"] = serde_json::Value::Array(merged);
    match serde_json::from_value(value) {
        Ok(merged) => merged,
        // 拼出来的形状不合法（不该发生）：宁可用这一轮的正文，也不发一条坏消息。
        Err(_) => message,
    }
}

/// 「这段输出不是续写，而是从头重写了一遍」。
///
/// 判据只有一条，且**故意短**：续写从半截的**末尾**接话，开头不该等于半截的**开头**；
/// 重写从第一句开始，前二十来个字通常与半截同源（同一个问题、同一个模型、同一段开头）。
/// 之所以不拿整段前缀比：回显 prefill 的 provider 会带全文，而自己重写的 provider 往往在
/// 第一句的后半就换措辞 —— 比全文会漏掉后者，比开头才不会。
fn looks_like_a_rewrite(continuation: &str, prefix: &str) -> bool {
    const HEAD_CHARS: usize = 24;
    let head: String = prefix.trim_start().chars().take(HEAD_CHARS).collect();
    if head.chars().count() < 8 {
        // 半截太短，判断没有意义（"好的"这种开头到处都是）。
        return false;
    }
    continuation.trim_start().starts_with(&head)
}

/// 一条消息的正文（各文本块拼起来）。续写基线、prefill 交给 provider 都用它。
fn content_text(content: &[pi_ai::Content]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            pi_ai::Content::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

/// 一条消息 JSON 里的文本块（`{type:"text", text}` 且文本非空）。
fn text_blocks(value: &serde_json::Value) -> Vec<serde_json::Value> {
    value
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                        && block
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|text| !text.is_empty())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn blocks_text(blocks: &[serde_json::Value]) -> String {
    blocks
        .iter()
        .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
        .collect()
}

fn chrono_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 客户端 abort / 内核超时 / 扩展进程死三源共用的 token 观察点。
pub struct AbortWatcher {
    token: tokio_util::sync::CancellationToken,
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
