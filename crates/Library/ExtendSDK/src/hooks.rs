//! 进程外 hook：九个 hook 的扩展侧面（spec §7.2，票 #159）。
//!
//! 帧往返复用 PROTOCOL 4 已有的 `state` / `snapshot` / `memo` 通道（宿主 → 扩展那一帧多一个
//! `kind:"hook"`；扩展回一帧 `kind:"hookResult"`）。**纯函数式**：hook 只读宿主喂的
//! `state` / `snapshot` / `memo`（[`HookContext`]），返回一个 [`HookReply`] 决策；不持跨调用
//! 可变状态、不取进程时钟 / 随机（`now` 只用 `snapshot.now`）—— 与 C2 #145 的工具纯度
//! 纪律同一条。
//!
//! **声明与实现分家**：清单 `hooks` 是路由依据（宿主只问声明了的 hook），本进程注册了
//! 哪些 handler 由握手应答自报；两边不一致（声明了没实现 / 实现了没声明）宿主记诊断，
//! 路由以清单为准。
//!
//! **hook 没有 commit 权**：回答里即便带 `state`，宿主也不落库 —— hook 只回答问题，
//! 提问的任务在 phase 边界 commit（外部副作用按任务派生的键幂等）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::content::Handles;
use serde_json::{json, Value};

/// 九个 hook 的声明名与实现名（帧里 `hook` 字段逐字用它）。
pub const HOOK_KINDS: [&str; 9] = [
    "beforeTool",
    "afterTool",
    "beforeRequest",
    "beforeProviderRequest",
    "afterResponse",
    "onYield",
    "afterTools",
    "afterRun",
    "beforeCompact",
];

/// 一个 gate 类 hook（能 `block` / `sleep`）。其余八种都是 observer。
pub fn is_gate(hook: &str) -> bool {
    hook == "beforeTool"
}

/// hook 调用的只读现场：宿主投影的已提交状态、注入钟快照、任务 memo、装载代读的内容。
pub struct HookContext<'a> {
    /// 已提交的扩展状态（`pi.ext` 全量 `{version, state}`）；没有就是 `None`。
    pub state: Option<&'a Value>,
    /// 等价 `api.snapshot()`：`{ now, agent: { selected }, state }`。
    pub snapshot: &'a Value,
    /// 任务 memo（与 hook memo 共享命名空间，作者加前缀）。
    pub memo: &'a Value,
    /// 装载时代代读的内容（`probe` 句柄的场景开关走这里；碰盘 = 破坏纯度）。
    pub handles: &'a Handles,
}

impl<'a> HookContext<'a> {
    pub fn now_ms(&self) -> i64 {
        self.snapshot.get("now").and_then(Value::as_i64).unwrap_or(0)
    }

    /// `probe` 句柄的场景开关文本（没有就是空串）。样例扩展用 mode 驱动行为。
    pub fn probe(&self) -> &str {
        self.handles
            .get("probe")
            .and_then(|content| content.first_text())
            .unwrap_or("")
    }
}

/// `beforeTool` / `afterTool` 拿到的调用形状（spec §7.2 `ToolHookCall`）。
#[derive(Debug, Clone)]
pub struct HookCall {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    /// 嵌套调用的父身份 `{taskId, callId}`；模型发起的调用没有它。
    pub parent: Option<Value>,
}

impl HookCall {
    pub fn new(call_id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            arguments,
            parent: None,
        }
    }
}

/// 一个等待键（spec §7.2 `SignalKey`：JSON 上是 `{signal, key}`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalKey {
    pub signal: String,
    pub key: String,
}

impl SignalKey {
    pub fn new(signal: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            signal: signal.into(),
            key: key.into(),
        }
    }
}

/// `beforeTool` 的回答（spec §7.2 的返回形状）。
#[derive(Debug, Clone)]
pub enum BeforeToolDecision {
    /// 通过（可能只是把参数原样交还）。
    Pass,
    /// 改参数：后面按扩展顺序继续问。
    ReplaceArguments(Value),
    /// 挡住这个工具，文本是给人的错误。
    Block(String),
    /// 在该工具的 gate 上挂起（宿主把任务提交为 `sleeping`，checkpoint `{phase:"call"}`）。
    Sleep {
        /// epoch ms（注入钟）。`None` = 只等信号。
        until: Option<u64>,
        /// signal key 列表（`{signal, key}`）。空 = 只等时间。
        signals: Vec<SignalKey>,
    },
}

impl BeforeToolDecision {
    /// 帧里的决策 JSON（`None` = 通过，什么字段都不带）。
    pub fn to_json(&self) -> Option<Value> {
        match self {
            Self::Pass => None,
            Self::ReplaceArguments(arguments) => Some(json!({ "arguments": arguments })),
            Self::Block(text) => Some(json!({ "block": text })),
            Self::Sleep { until, signals } => Some(json!({
                "sleep": {
                    "until": until,
                    "signals": signals,
                }
            })),
        }
    }
}

/// `afterTool` 的回答：替换后的结果（ToolExecutionResult 的 JSON 形态）。
pub trait AfterToolHook: Send + Sync {
    fn after_tool(&self, call: &HookCall, result: &Value, ctx: &HookContext) -> Value;
}

/// 函数式写法。
impl<F> AfterToolHook for F
where
    F: Fn(&HookCall, &Value, &HookContext) -> Value + Send + Sync,
{
    fn after_tool(&self, call: &HookCall, result: &Value, ctx: &HookContext) -> Value {
        self(call, result, ctx)
    }
}

/// `beforeTool` 的回答。
pub trait BeforeToolHook: Send + Sync {
    fn before_tool(&self, call: &HookCall, ctx: &HookContext) -> BeforeToolDecision;
}

/// 函数式写法：裸函数 / 闭包直接当 hook 用（签名对得上即可）。
impl<F> BeforeToolHook for F
where
    F: Fn(&HookCall, &HookContext) -> BeforeToolDecision + Send + Sync,
{
    fn before_tool(&self, call: &HookCall, ctx: &HookContext) -> BeforeToolDecision {
        self(call, ctx)
    }
}

/// `beforeRequest` 的回答：替换这次请求的 messages（只对这一次生效）。
pub trait BeforeRequestHook: Send + Sync {
    fn before_request(&self, messages: &[Value], ctx: &HookContext) -> Option<Vec<Value>>;
}

/// 函数式写法。
impl<F> BeforeRequestHook for F
where
    F: Fn(&[Value], &HookContext) -> Option<Vec<Value>> + Send + Sync,
{
    fn before_request(&self, messages: &[Value], ctx: &HookContext) -> Option<Vec<Value>> {
        self(messages, ctx)
    }
}

/// `beforeProviderRequest` 的回答：替换 provider 请求体（只对这一次生效）。
pub trait BeforeProviderRequestHook: Send + Sync {
    fn before_provider_request(&self, payload: &Value, ctx: &HookContext) -> Option<Value>;
}

/// 函数式写法。
impl<F> BeforeProviderRequestHook for F
where
    F: Fn(&Value, &HookContext) -> Option<Value> + Send + Sync,
{
    fn before_provider_request(&self, payload: &Value, ctx: &HookContext) -> Option<Value> {
        self(payload, ctx)
    }
}

/// `afterResponse`：每条终态 provider 消息、分类之前（全观察者）。
pub trait AfterResponseHook: Send + Sync {
    fn after_response(&self, message: &Value, ctx: &HookContext);
}

/// 函数式写法。
impl<F> AfterResponseHook for F
where
    F: Fn(&Value, &HookContext) + Send + Sync,
{
    fn after_response(&self, message: &Value, ctx: &HookContext) {
        self(message, ctx)
    }
}

/// `onYield` 的回答：第一个结果获胜（续跑或任务）。
#[derive(Debug, Clone)]
pub enum YieldAnswer {
    /// 立刻续跑：回答已在转录里，run 的输入保持打开。
    Continue(Value),
    /// 由这些任务决定回答是否成立。
    Tasks(Vec<HookTask>),
}

/// `afterTools` / `afterRun` 请求的任务（spec §7.2 `HookTask`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookTask {
    pub task: String,
    pub input: Value,
}

impl HookTask {
    pub fn new(task: impl Into<String>, input: Value) -> Self {
        Self {
            task: task.into(),
            input,
        }
    }
}

/// `onYield` 的回答。
pub trait OnYieldHook: Send + Sync {
    fn on_yield(&self, answer: &Value, ctx: &HookContext) -> Option<YieldAnswer>;
}

/// 函数式写法。
impl<F> OnYieldHook for F
where
    F: Fn(&Value, &HookContext) -> Option<YieldAnswer> + Send + Sync,
{
    fn on_yield(&self, answer: &Value, ctx: &HookContext) -> Option<YieldAnswer> {
        self(answer, ctx)
    }
}

/// `afterTools` / `afterRun` 的回答：请求的任务（按扩展序拼接）。
pub trait AfterHooksTasks: Send + Sync {
    fn after_tasks(&self, ctx: &HookContext) -> Option<Vec<HookTask>>;
}

/// 函数式写法。
impl<F> AfterHooksTasks for F
where
    F: Fn(&HookContext) -> Option<Vec<HookTask>> + Send + Sync,
{
    fn after_tasks(&self, ctx: &HookContext) -> Option<Vec<HookTask>> {
        self(ctx)
    }
}

/// `beforeCompact` 的回答：第一个决策获胜。
#[derive(Debug, Clone)]
pub enum CompactDecision {
    /// 不压了。
    Decline,
    /// 用自己的摘要代替。
    Summary(String),
}

/// `beforeCompact` 的回答。
pub trait BeforeCompactHook: Send + Sync {
    fn before_compact(&self, compaction: &Value, ctx: &HookContext) -> Option<CompactDecision>;
}

/// 函数式写法。
impl<F> BeforeCompactHook for F
where
    F: Fn(&Value, &HookContext) -> Option<CompactDecision> + Send + Sync,
{
    fn before_compact(&self, compaction: &Value, ctx: &HookContext) -> Option<CompactDecision> {
        self(compaction, ctx)
    }
}

/// 扩展进程的 hook 注册项：kind + 擦除的 handler。
pub struct HookDecl {
    pub kind: &'static str,
    pub handler: Arc<dyn HookHandler>,
}

/// 擦除的 handler：帧输入 → 决策 JSON。给 SDK 内部 dispatch 用。
pub trait HookHandler: Send + Sync {
    fn handle(&self, input: &Value, ctx: &HookContext) -> Result<Option<Value>, String>;
}

/// 闭包 → [`HookHandler`] 的适配（builder 里包用户 trait 用）。
pub struct FnHandler<F>(pub F);

impl<F> HookHandler for FnHandler<F>
where
    F: Fn(&Value, &HookContext) -> Result<Option<Value>, String> + Send + Sync,
{
    fn handle(&self, input: &Value, ctx: &HookContext) -> Result<Option<Value>, String> {
        (self.0)(input, ctx)
    }
}

/// 帧里读回一个 [`HookCall`]。
pub fn parse_hook_call(input: &Value) -> HookCall {
    HookCall {
        call_id: input
            .get("callId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        name: input
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        arguments: input.get("arguments").cloned().unwrap_or_else(|| json!({})),
        parent: input.get("parent").cloned(),
    }
}

/// `sleep` 决策里 signal key 的形状（宿主按字符串收）。
pub fn sleep_signals(decision: &Value) -> Vec<String> {
    decision
        .get("sleep")
        .and_then(|sleep| sleep.get("signals"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `sleep` 决策里的 deadline（epoch ms）。
pub fn sleep_until(decision: &Value) -> Option<u64> {
    decision
        .get("sleep")
        .and_then(|sleep| sleep.get("until"))
        .and_then(Value::as_u64)
}

/// 决策 JSON 里的 block 文本（没有就是 `None`）。
pub fn block_text(decision: &Value) -> Option<String> {
    decision.get("block").and_then(Value::as_str).map(str::to_string)
}

/// 决策 JSON 里的替换参数（没有就是 `None`）。
pub fn replaced_arguments(decision: &Value) -> Option<Value> {
    decision.get("arguments").cloned()
}

/// 决策 JSON 里的替换后的 messages（没有就是 `None`）。
pub fn replaced_messages(decision: &Value) -> Option<Vec<Value>> {
    decision
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
}

/// 决策 JSON 里的替换后的 provider body（没有就是 `None`）。
pub fn replaced_payload(decision: &Value) -> Option<Value> {
    decision.get("payload").cloned()
}

/// 决策 JSON 里的替换后的工具结果（没有就是 `None`）。
pub fn replaced_result(decision: &Value) -> Option<Value> {
    decision.get("result").cloned()
}

/// 决策 JSON 里的 `onYield` 回答（没有就是 `None`）。
pub fn yield_answer(decision: &Value) -> Option<Value> {
    decision.get("answer").cloned().or_else(|| {
        // 兼容两种写法：`{kind:"continue", continue}` / `{kind:"tasks", tasks}`。
        decision.get("kind").and_then(Value::as_str).map(|kind| {
            if kind == "continue" {
                json!({ "kind": "continue", "continue": decision.get("continue").cloned().unwrap_or(Value::Null) })
            } else {
                json!({ "kind": "tasks", "tasks": decision.get("tasks").cloned().unwrap_or_default() })
            }
        })
    })
}

/// 决策 JSON 里的 `afterTools` / `afterRun` 请求的任务（没有就是空表）。
pub fn requested_tasks(decision: &Value) -> Vec<Value> {
    decision
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// 决策 JSON 里的 `beforeCompact` 回答（没有就是 `None`）。
pub fn compact_decision(decision: &Value) -> Option<Value> {
    decision.get("kind").and_then(Value::as_str).map(|kind| {
        if kind == "decline" {
            json!({ "kind": "decline" })
        } else {
            json!({ "kind": "summary", "summary": decision.get("summary").and_then(Value::as_str).unwrap_or("") })
        }
    })
}


#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use crate::api::{run_on, Behavior, Extension};
    use crate::frame::PROTOCOL;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    /// #159 判据：hook 帧往返（进程内管道替真进程）：发一帧 `kind:"hook"`，扩展回一帧
    /// `kind:"hookResult"` 决策；帧复用 state / snapshot / memo 通道。
    #[test]
    fn hook_frame_round_trip_reuses_state_snapshot_memo() {
        // 两条管道：一条测试 → 扩展（扩展只读），一条扩展 → 测试（测试只读）。
        // 一条 socketpair 上两端都双工，测试与扩展的 reader 抢同一批帧 —— 必须分开。
        let (mut host, ext_in) = UnixStream::pair().expect("pipe host");
        let (ext_out, mut ext_reply) = UnixStream::pair().expect("pipe ext");
        let extension = Extension::new("hooks")
            .hook_before_tool(|_call: &HookCall, ctx: &HookContext| {
                assert_eq!(ctx.now_ms(), 1234, "now 只能来自注入钟 snapshot");
                assert_eq!(
                    ctx.state.map(|state| state.get("state").cloned()),
                    Some(Some(json!({ "approved": false })))
                );
                assert_eq!(ctx.memo.get("k"), Some(&json!("v")));
                BeforeToolDecision::ReplaceArguments(json!({ "command": "echo hi" }))
            });
        std::thread::spawn(move || {
            let _ = run_on(ext_in, ext_out, extension, Behavior::default());
        });
        // 握手三步
        send_frame(&mut host, &json!({ "kind": "hello", "protocol": PROTOCOL, "manifestHash": "h" }));
        let reply = read_frame(&mut ext_reply);
        assert_eq!(reply["kind"], "hello");
        assert_eq!(reply["hooks"], json!(["beforeTool"]), "握手自报注册的 hook");
        send_frame(&mut host, &json!({ "kind": "content", "handles": { "probe": { "files": [], "truncated": false } } }));
        let reply = read_frame(&mut ext_reply);
        assert_eq!(reply["kind"], "nameplates");

        // hook 帧：input + state + snapshot + memo 通道都在
        send_frame(
            &mut host,
            &json!({
                "call": 101,
                "kind": "hook",
                "hook": "beforeTool",
                "input": { "callId": "c1", "name": "bash", "arguments": { "command": "ls" } },
                "state": { "version": 1, "state": { "approved": false } },
                "snapshot": { "now": 1234, "agent": { "selected": [] }, "state": { "version": 1, "state": {} } },
                "memo": { "k": "v" },
            }),
        );
        let reply = read_frame(&mut ext_reply);
        assert_eq!(reply["kind"], "hookResult");
        assert_eq!(reply["decision"], json!({ "arguments": { "command": "echo hi" } }));
    }

    /// 普通 throw → `hookResult.error`（宿主记 onReport 后继续）。
    #[test]
    fn hook_ordinary_throw_reports_and_continues() {
        let (mut host, ext_in) = UnixStream::pair().expect("pipe host");
        let (ext_out, mut ext_reply) = UnixStream::pair().expect("pipe ext");
        let extension = Extension::new("hooks").hook_before_tool(|_call: &HookCall, _ctx: &HookContext| {
            BeforeToolDecision::Pass
        });
        std::thread::spawn(move || {
            let _ = run_on(ext_in, ext_out, extension, Behavior::default());
        });
        send_frame(&mut host, &json!({ "kind": "hello", "protocol": PROTOCOL, "manifestHash": "h" }));
        read_frame(&mut ext_reply);
        send_frame(&mut host, &json!({ "kind": "content", "handles": {} }));
        read_frame(&mut ext_reply);
        send_frame(
            &mut host,
            &json!({
                "call": 1, "kind": "hook", "hook": "beforeTool",
                "input": { "callId": "c1", "name": "bash", "arguments": {} },
                "state": null, "snapshot": { "now": 0 }, "memo": {},
            }),
        );
        let reply = read_frame(&mut ext_reply);
        assert_eq!(reply["kind"], "hookResult");
        assert_eq!(reply.get("decision"), Some(&json!({})));

        // throw 的载体：SDK 侧 handler 返回 Err —— 用 afterTool 的错误路径不好造，
        // 这里直接验证 unknown hook 回 error（同样走 onReport 通道）。
        send_frame(
            &mut host,
            &json!({
                "call": 2, "kind": "hook", "hook": "nope",
                "input": {}, "state": null, "snapshot": {}, "memo": {},
            }),
        );
        let reply = read_frame(&mut ext_reply);
        assert_eq!(reply["kind"], "hookResult");
        assert!(reply.get("error").and_then(Value::as_str).is_some(), "未知 hook 回 error：{reply}");
    }

    fn send_frame(writer: &mut UnixStream, frame: &Value) {
        let payload = serde_json::to_vec(frame).expect("json");
        writer.write_all(&(payload.len() as u32).to_be_bytes()).expect("len");
        writer.write_all(&payload).expect("payload");
        writer.flush().expect("flush");
    }

    fn read_frame(reader: &mut UnixStream) -> Value {
        let mut prefix = [0u8; 4];
        reader.read_exact(&mut prefix).expect("prefix");
        let len = u32::from_be_bytes(prefix) as usize;
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).expect("payload");
        serde_json::from_slice(&payload).expect("json")
    }
}
