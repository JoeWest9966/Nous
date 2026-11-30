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
use pi_durable::session::{CommitOptions, Session};
use pi_durable::types::TerminalReason;

use pi_durable::{DocumentContent, Id, StorageWrite};
use tokio_util::sync::CancellationToken;

/// 一轮的输入。
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub conversation: i64,
    /// 终态 assistant entry 的 id（调用方从 submission 的 user entry 派生）。
    pub entry_id: Id,
    /// 这一轮的受理 id，写进终态 entry 的 `submissionId`。
    pub submission: pi_durable::Id,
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
#[derive(Clone)]
pub struct TurnRuntime {
    pub providers: Arc<dyn Provider>,
    pub tools: Arc<BTreeMap<String, Arc<dyn AgentTool>>>,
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

/// 生产时钟：app 层才允许等真定时器（kernel 不读时钟，时间一律注入）。
///
/// #113 之前驱动器给 `stream_response` 的是一块**冻结**的 `ManualClock::new(0)` ——
/// 谁来 `advance` 它？没人，于是 `interval_ms` 就算调成 100 也不会 flush 一次（`wait_until`
/// 永不返回）。partial 落库是两件事：节拍常量 + 真会走的表，缺一样都还是没断点。
#[derive(Debug)]
pub struct WallClock;

#[async_trait]
impl pi_durable::harness::clock::Clock for WallClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    async fn wait_until(&self, at_ms: u64) {
        let now = self.now_ms();
        if at_ms > now {
            tokio::time::sleep(std::time::Duration::from_millis(at_ms - now)).await;
        }
    }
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
    /// 节拍闸用的表。默认真时钟；判据可换虚拟时钟。
    clock: Arc<dyn pi_durable::harness::clock::Clock>,
}

impl HarnessTurnDriver {
    pub fn new(session: Arc<Session>, runtime: TurnRuntime) -> Self {
        Self {
            on_event: Arc::new(|_| {}),
            interval_ms: PARTIAL_INTERVAL_MS,
            clock: Arc::new(WallClock),
            session,
            runtime,
            actor: Actor::system("nous-app"),
        }
    }

    /// 换 partial 节拍。**只给判据用**：生产路径不读 env、不读设置，就是
    /// [`PARTIAL_INTERVAL_MS`]（调大等于把「中途」又变回没有断点，那正是 #113 要修的病）。
    pub fn with_partial_interval_ms(mut self, interval_ms: u64) -> Self {
        self.interval_ms = interval_ms.max(1);
        self
    }

    /// 换节拍闸的表（判据用虚拟时钟；生产不调）。
    pub fn with_clock(mut self, clock: Arc<dyn pi_durable::harness::clock::Clock>) -> Self {
        self.clock = clock;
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

    /// 确保这一轮的 `pi.live` 已经存在（`{}` 的 base）。已存在就什么都不写。
    ///
    /// #113：从「收尾那次提交负责建」提到「流式之前建」。位置是被逼的：`generation::flush`
    /// 只写已存在的文档（`harness_generation.rs` 的 `MissingDocument`），所以 live 不在，
    /// partial 就无处可落。
    async fn ensure_live(&self, live: Id, conversation: i64) -> Result<(), String> {
        let existing = self
            .session
            .snapshot(live)
            .await
            .map_err(|error| error.to_string())?;
        if existing.is_some() {
            return Ok(());
        }
        let committed = self
            .session
            .commit(
                vec![StorageWrite::DocumentCreate {
                    id: live,
                    record: serde_json::to_value(live_record(live, conversation))
                        .map_err(|error| error.to_string())?,
                    content: DocumentContent::Base {
                        version: 0,
                        value: serde_json::json!({}),
                    },
                }],
                CommitOptions::default(),
            )
            .await
            .map_err(|error| error.to_string())?;
        if committed.stored == 0 {
            return Err(format!("live commit refused: {:?}", committed.refused));
        }
        Ok(())
    }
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
        for entry in transcript {
            if let Some(messages) = entry.model {
                for message in messages {
                    if let Ok(message) = serde_json::from_value::<Message>(message) {
                        context.messages.push(message);
                    }
                }
            }
        }
        // #113：半截回答作为 **assistant prefill** 交给 provider —— 让它「接着写」，
        // 而不是从头重生成（那会让客户端看到字被清空重来）。转录里没有它（partial 不落
        // entry），所以它天然是最后一条消息。
        if let Some(partial) = &prefill {
            if let Ok(message) = serde_json::from_value::<Message>(partial.clone()) {
                context.messages.push(message);
            }
        }
        let tool_list: Vec<pi_ai::Tool> = self
            .runtime
            .tools
            .values()
            .map(|tool| tool.schema().clone())
            .collect();
        context.tools = tool_list;

        // #113：让「中途」有断点。流式开始**之前**先把 `pi.live` 建出来（值 `{}`，与收尾那次
        // 提交同一个形状）—— 没有这份文档 `flush` 拿不到快照（`MissingDocument`），半截回答就
        // 一个字节都不会落库，重启后「续写」没有断点可接。这一步单独就会开始发
        // `message_update` 帧（partial 提交 → 投影），对桌面端是正面变化。
        self.ensure_live(live, conversation).await?;

        let clock = self.clock.clone();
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
        for call in tool_blocks {
            tool_calls.push(call.id.clone());
            let tool = self
                .runtime
                .tools
                .get(&call.name)
                .ok_or_else(|| format!("unknown tool: {}", call.name))?;
            let result = tool
                .execute(
                    &call.id,
                    call.arguments.clone(),
                    abort_token(&self.session),
                    std::sync::Arc::new(|_| {}),
                )
                .await
                .map_err(|error| error.to_string())?;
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
            Some(partial) => merge_prefill(partial, assistant),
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
        // live 已在流式之前建好（`ensure_live`）；这里的 `snapshot.is_none()` 分支是
        // 「万一有人绕过驱动器预建」的兼底，不再是一轮的主路径。
        let snapshot = self
            .session
            .snapshot(live)
            .await
            .map_err(|error| error.to_string())?;
        let entry_id: Id = entry_id;
        let mut writes = Vec::new();
        if snapshot.is_none() {
            writes.push(StorageWrite::DocumentCreate {
                id: live,
                record: serde_json::to_value(live_record(live, conversation)).unwrap(),
                content: DocumentContent::Base {
                    version: 0,
                    value: serde_json::json!({}),
                },
            });
        }
        let live_existed = snapshot.is_some();
        let live_snapshot = snapshot.unwrap_or(pi_durable::StoredDocument {
            record: serde_json::to_value(live_record(live, conversation)).unwrap(),
            version: 0,
            value: serde_json::json!({}),
            deltas_since_base: 0,
        });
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
        if live_existed
            && live_snapshot
                .value
                .get("generation")
                .is_some_and(|generation| !generation.is_null())
        {
            // 只在真有 `generation` 时才写一条清除：空 ops 的 delta 也会长一条 revision，
            // 而短答案（一帧 partial 都没落）每轮都白长一条 —— 那是 storage 的账，不是语义。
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

/// 把「库里的半截回答」与「这次续写的正文」拼成一条完整消息。
///
/// 两个分支，都不许「静默拼两段」（`docs/decisions.md` 2026-11-30 的 R1）：
///
/// - provider 从**头**重写（新正文以半截开头，说明它没吃 prefill 或自己重写了）→
///   用它的全文，不叠两遍；
/// - provider 接着写（新正文是后半段）→ 半截的文本块在前，这一轮的块在后。
///
/// **只搬文本块**：thinking / toolCall 属于「哪一次生成」，把上一辈子的工具调用抄进这一轮
/// 的终态，会在历史里留一张永远没有结果的工具卡片。
fn merge_prefill(partial: &serde_json::Value, message: AssistantMessage) -> AssistantMessage {
    let prefix_blocks = text_blocks(partial);
    if prefix_blocks.is_empty() {
        return message;
    }
    let Ok(mut value) = serde_json::to_value(&message) else {
        return message;
    };
    let prefix = blocks_text(&prefix_blocks);
    let continuation = blocks_text(&text_blocks(&value));
    if continuation.trim_start().starts_with(prefix.trim()) {
        // provider 从头写了：它已经包含半截，别叠。
        return message;
    }
    let mut merged = prefix_blocks;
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
