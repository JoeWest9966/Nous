//! `GenerationBackend` 的真 provider 适配器（票 #136 / A3 的生产侧；#158 接进 `turn.rs`）。
//!
//! `pi-durable` 的 `pi.generation` 任务只认识 JSON 面；这里把它落到 [`TurnRuntime`] 的 provider /
//! 工具 / 时钟上：`stream` 走 `generation::stream_response`（于是 partial 仍然节流落 `pi.live`，
//! #113 的断点不变），工具环走装配时那张表 / [`CallMaterials`]，`pi.live.tools` 的入场、
//! running、进度、done、删槽仍按 D4 #153 的「每状态转换一次提交」落在这一层。
//!
//! 这是把「生成 = 任务定义」接到生产 provider 的唯一一处转译。`HarnessTurnDriver::run` 现在
//! 只建 [`GenerationInput`](pi_durable::tasks::generation::GenerationInput) 并驱动任务。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_ai::provider::SimpleStreamOptions;
use pi_ai::tool::ToolResultPartial;
use pi_ai::types::DeferredHandle;
use pi_ai::{Context, Message, Model, TextContentOrImage};
use pi_durable::harness::clock::Clock;
use pi_durable::harness::generation::{self, StreamRequest};
use pi_durable::harness::live::{
    self, admit_tool_slots, append_tool_output, end_tool_slots, set_tool_output,
    SlotProgress, ToolSlot, ToolStatus,
};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation::{GenerationBackend, ToolExecution};
use pi_durable::{Id, StorageWrite, StoredDocument};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::turn::{abort_token, CallMaterials, TurnRuntime};

/// 把 [`TurnRuntime`] 包成 [`GenerationBackend`]。一次 run 一个（带 live / attempt / prefill）。
pub struct ProviderBackend {
    session: Arc<Session>,
    runtime: TurnRuntime,
    model: Model,
    live: Id,
    conversation: Id,
    attempt: u64,
    interval_ms: u64,
    prefill: Option<String>,
    /// 起轮前注入的系统段（`TurnRequest.context`，尚未落成 entry）。
    extra_messages: Vec<Message>,
    max_turns: Option<u64>,
    /// 每调用环境工厂（B5 #142）。`None` = 沿用 `TurnRuntime.tools` 那张固定表。
    materials: Option<Arc<dyn CallMaterials>>,
}

impl ProviderBackend {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session: Arc<Session>,
        runtime: TurnRuntime,
        model: Model,
        live: Id,
        conversation: Id,
        attempt: u64,
        interval_ms: u64,
        prefill: Option<String>,
        extra_messages: Vec<Message>,
        max_turns: Option<u64>,
    ) -> Self {
        Self {
            session,
            runtime,
            model,
            live,
            conversation,
            attempt,
            interval_ms,
            prefill,
            extra_messages,
            max_turns,
            materials: None,
        }
    }

    /// 装上「每调用环境 + 绑定工具」的工厂（`HarnessOptions.env`）。
    pub fn with_materials(mut self, materials: Arc<dyn CallMaterials>) -> Self {
        self.materials = Some(materials);
        self
    }

    /// `conversation.agent()` 的工具面（spec §2.2 / §7.3）：存储选择（`pi.agent` 的 `tools` /
    /// `modelTools`）× 目录声明 → 三张表。模型可见的声明只留 pi-ai `Tool` 的字段
    /// （`callers` / `deferred` 是应用元数据，结构性不进转录）。
    async fn agent(&self) -> Result<pi_durable::harness::agent::Agent, String> {
        let state = pi_durable::session::commands::agent_state(&self.session, self.conversation)
            .await
            .map_err(|error| error.to_string())?;
        Ok(self.runtime.tools.resolve(&state))
    }

    /// 模型可见的工具表（spec §2.2 / §7.3）：`agent.tools`。
    async fn tools_schema(&self) -> Result<Vec<pi_ai::Tool>, String> {
        let agent = self.agent().await?;
        Ok(agent
            .tools
            .iter()
            .filter_map(|decl| {
                self.runtime
                    .tools
                    .get(&decl.name)
                    .map(|tool| pi_durable::harness::agent::to_tool_declaration(decl, tool.schema()))
            })
            .collect())
    }

    /// 真正发一次请求：系统段（body 外）+ 消息数组（可能被 hook 替换）+ 工具表。
    /// [`GenerationBackend::stream`] 与 [`GenerationBackend::stream_body`] 的公共后半段。
    async fn stream_messages(
        &self,
        messages: Vec<Value>,
        prefill: Option<String>,
    ) -> Result<Value, String> {
        let mut context = Context::new(self.extra_messages.clone());
        for message in messages {
            // 解析失败必须显式失败（当可重试错误处置），不能静默丢消息 —— 否则
            // `beforeProviderRequest` 递一份坏 body 会被吞成空上下文发出去（#160 B）。
            let message: Message = serde_json::from_value(message).map_err(|error| {
                format!("provider request message is not a Message: {error}")
            })?;
            context.messages.push(message);
        }
        context.tools = self.tools_schema().await?;
        let opts = SimpleStreamOptions::new().with_signal(abort_token(&self.session));
        let stream = self
            .runtime
            .providers
            .stream_simple(&self.model, &context, &opts)
            .await;
        let request = StreamRequest {
            live: self.live,
            conversation: self.conversation,
            attempt: self.attempt,
            interval_ms: self.interval_ms.max(1),
            prefill: prefill.or_else(|| self.prefill.clone()),
        };
        let assistant = generation::stream_response(
            &self.session,
            &request,
            stream,
            None,
            self.runtime.clock.clone(),
        )
        .await
        .map_err(|error| error.to_string())?;
        assistant_value(assistant)
    }
}

/// 终态 assistant 消息转 JSON（`pi.generation` 的消息面）。
///
/// #160 B1 错误分类：provider 侧的错误消息在这里补上 `errorMessage`（faux 只把错误写进
/// 正文）与 `retryable`（上游 `isRetryableAssistantError` 的分类，`pi_ai::utils::retry`）。
/// `pi.generation` 的 classify 只认 `stopReason:"error" + retryable`，不补这层的话生产路径的
/// 瞬态 provider 错误（overloaded / 限流 / 传输断）永远走不进重试。
fn assistant_value(mut assistant: pi_ai::types::AssistantMessage) -> Result<Value, String> {
    if assistant.stop_reason == pi_ai::types::StopReason::Error {
        if assistant.error_message.is_none() {
            let text = assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    pi_ai::types::Content::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assistant.error_message = Some(text);
        }
        let retryable = pi_ai::utils::retry::is_retryable_assistant_error(&assistant);
        let mut value = serde_json::to_value(&assistant).map_err(|error| error.to_string())?;
        value["retryable"] = json!(retryable);
        return Ok(value);
    }
    serde_json::to_value(&assistant).map_err(|error| error.to_string())
}

#[async_trait]
impl GenerationBackend for ProviderBackend {
    fn resolve_model(&self, _model: &Value) -> Option<Value> {
        Some(json!({ "provider": self.model.provider, "modelId": self.model.id }))
    }

    /// 模型窗口 `(contextWindow, maxTokens)`，从编目里带来的 [`Model`] 读。
    ///
    /// 这条接上之后自动压缩的阈值判定才真有分母（库层默认 `None` = 「这个 backend 不参与
    /// 自动压缩」，见 [`GenerationBackend::model_window`]）。`contextWindow == 0`（编目没写
    /// 窗口）仍然不参与：生成侧只认 `> 0`。
    fn model_window(&self, _model: &Value) -> Option<(u64, u64)> {
        Some((self.model.context_window, self.model.max_tokens))
    }

    async fn stream(
        &self,
        _model: &Value,
        messages: Vec<Value>,
        prefill: Option<String>,
    ) -> Result<Value, String> {
        self.stream_messages(messages, prefill).await
    }

    /// C4 偏离 2 / #159：`beforeProviderRequest` 的真 provider 接缝 —— 把「pi-ai 建好
    /// 请求体」投影成 JSON body（`{model, messages}`：消息数组是可替换区，系统段与工具表
    /// 在 body 外、由 [`stream_body`](Self::stream_body) 在发出时注入）。组合函数在建好之后、
    /// 发出之前问这条链，替换只对这一次请求生效。
    fn build_provider_request(&self, model: &Value, messages: &[Value]) -> Value {
        json!({ "model": model, "messages": messages })
    }

    /// 发一次请求。`body` 已经过 `beforeProviderRequest` 链（`messages` 可能被扩展替换）
    /// —— 替换后的数组原样进 provider，系统段与工具表仍由宿主注入。
    async fn stream_body(
        &self,
        model: &Value,
        body: Value,
        prefill: Option<String>,
    ) -> Result<Value, String> {
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let _ = model;
        self.stream_messages(messages, prefill).await
    }

    /// 轮询一个延后响应（#160 B1）：把 durable 面上的 handle 还原成 [`DeferredHandle`]，
    /// 走 provider 的 `stream_deferred`（与请求同一条事件流 / 中断 token 面），再经
    /// `stream_response` 收敛（partial 节拍与终态纪律不变）。`Err` = 传输层失败，
    /// 由 `pi.generation` 按「可重试错误」处置。
    async fn fetch_deferred(&self, _model: &Value, handle: Value) -> Result<Value, String> {
        let handle: DeferredHandle = serde_json::from_value(handle)
            .map_err(|error| format!("malformed deferred handle: {error}"))?;
        let deferred = self.runtime.providers.deferred().ok_or_else(|| {
            format!(
                "provider {} does not support deferred responses",
                self.model.provider
            )
        })?;
        let opts = SimpleStreamOptions::new().with_signal(abort_token(&self.session));
        let stream = deferred
            .stream_deferred(&self.model, &handle, &opts)
            .await;
        let request = StreamRequest {
            live: self.live,
            conversation: self.conversation,
            attempt: self.attempt,
            interval_ms: self.interval_ms.max(1),
            prefill: None,
        };
        let assistant = generation::stream_response(
            &self.session,
            &request,
            stream,
            None,
            self.runtime.clock.clone(),
        )
        .await
        .map_err(|error| error.to_string())?;
        assistant_value(assistant)
    }

    /// 取消一个不会再被轮询的延后响应（#160 B1）：abort handler 收敛时调。handle 解不开
    /// 或 provider 没有 deferred 面 → 无事可做（上游同语义：取消失败只记不改结局）。
    async fn cancel_deferred(&self, _model: &Value, handle: Value) -> Result<(), String> {
        let Ok(handle) = serde_json::from_value::<DeferredHandle>(handle) else {
            return Ok(());
        };
        match self.runtime.providers.deferred() {
            Some(deferred) => deferred.cancel_deferred(&self.model, &handle).await,
            None => Ok(()),
        }
    }

    async fn execute_tool(&self, name: &str, _arguments: Value) -> ToolExecution {
        // #160 A：生产路径的直执行旁路已关 —— 工具调用一律走 `pi.tool` 任务机器
        // （`ToolMachinery`，见 `turn.rs`）。这里只剩 trait 的必填形状。
        ToolExecution::error(format!(
            "tool {name} must run through a pi.tool task (#160 A); the direct path is closed"
        ))
    }

    async fn begin_tool_round(&self, calls: &[Value]) -> Result<(), String> {
        // 请求里没提供的调用在**入场那次提交**里就带 `unoffered`（spec §8.2）：客户端立刻看见
        // 「这次调用没被提供」，而不是先 `pending` 再消失。
        let agent = self.agent().await?;
        let slots: Vec<ToolSlot> = calls
            .iter()
            .map(|call| {
                let name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                ToolSlot {
                    progress: SlotProgress {
                        call_id: call
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        name: name.clone(),
                        status: ToolStatus::Pending,
                        output: None,
                        dropped_bytes: None,
                        dropped_lines: None,
                        details: None,
                        diagnostics: None,
                    },
                    task_id: None,
                    unoffered: !agent.offers(&name),
                    entry: None,
                }
            })
            .collect();
        if slots.is_empty() {
            return Ok(());
        }
        commit_live_change(&self.session, self.live, |snapshot| {
            // 崩溃重开会再次走到 `tools` 相位：已有的槽按 `callId` 认，不重复入场
            // （`#159` 第 3 条：槽上的 `entry` 是复用已提交结果的锚）。
            let existing: Vec<&str> = snapshot
                .value
                .get("tools")
                .and_then(Value::as_array)
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|slot| slot.get("callId").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            let missing: Vec<ToolSlot> = slots
                .iter()
                .filter(|slot| !existing.contains(&slot.progress.call_id.as_str()))
                .cloned()
                .collect();
            admit_tool_slots(self.live, snapshot, &missing)
        })
        .await
    }

    async fn execute_tool_with(
        &self,
        _call_id: &str,
        _name: &str,
        _arguments: Value,
    ) -> ToolExecution {
        // #160 A：直执行旁路已关。生产 `pi.generation` 的 `tools` 相位装了
        // [`ToolMachinery`](pi_durable::tasks::generation::ToolMachinery)（`turn.rs`），
        // 每个调用建 `pi.tool` 子任务；这个方法不再是执行入口。
        // 负向哨兵：`nous-sessions/tests/a160_pi_tool_tasks.rs`（没有 TaskRecord = 红）。
        ToolExecution::error(
            "tool calls run through pi.tool tasks (#160 A); the direct path is closed".to_string(),
        )
    }

    /// #160 A：请求里没提供的调用（spec §8.2 `unoffered`）—— 装了 `ToolMachinery` 的
    /// 工具轮用它把 unoffered 标进 `pi.tool` 任务的 input（任务机器 settle
    /// `tool_unavailable`、不解析名字）。
    async fn unoffered_tool_calls(&self, calls: &[Value]) -> Result<Vec<bool>, String> {
        let agent = self.agent().await?;
        Ok(calls
            .iter()
            .map(|call| {
                let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                !agent.offers(name)
            })
            .collect())
    }

    async fn end_tool_round(&self) -> Result<(), String> {
        commit_live_change(&self.session, self.live, |snapshot| {
            end_tool_slots(self.live, snapshot)
        })
        .await
    }

    fn max_turns(&self) -> Option<u64> {
        self.max_turns
    }

    fn partial_interval_ms(&self) -> u64 {
        self.interval_ms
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
/// 纪律（D4 #153）：节流**只管进度、不管状态** —— [`commit_live_change`] 的每次状态转换提交
/// 都不经过时间闸；只有输出增量按 [`live::output_pause_ms`]（100 ms 最小间隔 + 100 KiB/s
/// 配速）节流，且任何时刻至多一次提交在飞（单飞：期间到达的 partial 合并进下一次）。
pub(crate) struct ToolSlotPublisher {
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
    pub(crate) fn new(live: Id, session: Arc<Session>, clock: Arc<dyn Clock>, call_id: String) -> Self {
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
    pub(crate) fn on_update(&self) -> Arc<dyn Fn(ToolResultPartial) + Send + Sync> {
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
                eprintln!(
                    "nous-sessions: 工具 {} 进度提交失败（{error}），终局 flush 重试",
                    self.call_id
                );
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
        Ok(chunk.len())
    }

    /// 工具 `execute` 返回之后：等在飞的那次落定，再做**终局 flush**。
    pub(crate) async fn stop_and_flush(&self) {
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
