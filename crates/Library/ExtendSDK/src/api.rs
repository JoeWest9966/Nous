//! 扩展作者面：注册 section / tool / 名牌，然后 [`run`]。
//!
//! 进程的 fd 契约（spec ch7 / EX-71）：`0/1/2` 是标准三件，`3` 是 host→ext 管道的读端，
//! `4` 是 ext→host 管道的写端。除这五个之外一个 fd 都不许有。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::content::Handles;
use crate::frame::{read_frame, write_frame, FrameError, PROTOCOL};
use crate::hooks::{
    parse_hook_call, BeforeToolHook, BeforeRequestHook, BeforeProviderRequestHook,
    AfterResponseHook, OnYieldHook, AfterHooksTasks, BeforeCompactHook, AfterToolHook, FnHandler,
    HookContext, HookDecl, YieldAnswer, CompactDecision,
};

/// 一次 section 调用的入参。
///
/// 上游 `PromptInput`（spec §7.1）在进程外的投影：
///
/// | 上游 | 这里 |
/// |---|---|
/// | `conversationId` | `conversation_id` |
/// | `agent.tools` | `agent`（`{tools: [名字…]}`） |
/// | `env` | `env`（准备期环境投影，今天只有 `{cwd}`） |
/// | `shown` | `shown`（宿主从**已提交** `pi.system` 重放出的段表） |
/// | `read` | **不进帧**（`DocumentReader` 是函数，过不了进程边界；EX-12） |
///
/// `extensions` 是**本会话选中的名字**，不是装载名：`skill:<名>` / `prompt:<名>`，顺序即
/// 选中顺序。内核从会话的 `pi.agent` 文档里拼（技能清单 + 模板名），扩展只按名字挑自己
/// 那几条 —— 装载名（`skills` / `prompts` 这种进程名）对扩展没有信息量，它自己就是其中之一。
///
/// **没有任何进程内历史**：`shown` / `state` / `snapshot` 全是宿主投影的已提交事实
/// （C5 #148）。上一轮渲染出来的文本不驻在扩展进程里，也不驻在宿主的内存里。
#[derive(Debug, Clone)]
pub struct SectionInput {
    pub conversation_id: i64,
    pub cwd: String,
    pub extensions: Vec<String>,
    /// 装载时代读的内容。section 只许从这里读数据 —— 碰盘就破坏纯度。
    pub handles: Handles,
    /// 宿主喂的**已提交**扩展状态（`pi.ext` 的全量 `{version, state}`），没有就是 `None`。
    /// 扩展只读它，不持跨调用可变状态（C2 #145）。
    pub state: Option<Value>,
    /// 等价 `api.snapshot()`：`{ now（注入钟）, agent: { selected }, state }`。
    pub snapshot: Value,
    /// **已生效**的段表（有序 `key → text`，宿主从已提交 `pi.system` 重放得到）。
    /// 失败时要「保留上一轮」就读这里，别指望进程里还有什么缓存。
    pub shown: Vec<(String, String)>,
    /// 本次请求解析出的工具表（`B4` 的 `agent.tools`）：`{ "tools": [名字…] }`。
    pub agent: Value,
    /// 本次准备构建的环境投影（`B5` 的 `CallMaterials`）：今天只有 `{ "cwd" }`。
    pub env: Value,
    /// 任务自己的 memos（与 hook memo 共享命名空间，hook 作者加前缀）。
    pub memo: Value,
}

impl SectionInput {
    /// 把 `probe` 句柄（样例用的场景开关）当一行文本读出来。正式扩展不该用它。
    pub fn probe(&self) -> Option<&str> {
        self.handles.get("probe").and_then(|content| content.first_text())
    }

    /// 某个段现在生效的文本（宿主重放出来的那份）；没有就是 `None`。
    pub fn shown_text(&self, key: &str) -> Option<&str> {
        self.shown
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, text)| text.as_str())
    }

    /// 本次请求可用的工具名（`agent.tools`）。
    pub fn tools(&self) -> Vec<&str> {
        self.agent
            .get("tools")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    /// 准备期环境的 cwd（`env.cwd`）；没有就是空串。
    pub fn env_cwd(&self) -> &str {
        self.env.get("cwd").and_then(Value::as_str).unwrap_or("")
    }
}

/// 一件能力：一段提示词。**纯函数**：同输入 → 同字节输出。
///
/// **纯度纪律（C2 #145）**：只读宿主喂的 `input.state` / `input.snapshot` 与 `input.handles`；
/// 不许持跟调用可变状态、不许取进程时钟 / 随机 / 环境变量（`now` 只能用 `input.snapshot.now`）。
pub trait Section: Send {
    /// 清单里声明的键。
    fn key(&self) -> &'static str;
    /// 渲染这一段。不许碰盘、不许看时钟、不许发网络。
    fn render(&self, input: &SectionInput) -> String;
}

/// 一件能力：一个工具。唯一会**产生副作用**的一件。
///
/// **纯度纪律（C2 #145）**：状态搬进提交、进程留在外面 —— 工具只读宿主的已提交状态
/// （[`ToolCtx::state`]）与注入的 snapshot（[`ToolCtx::snapshot`]），把新全量状态放进 `result.state`
/// 交宿主与结果同一 commit；不持跟调用可变状态，不取进程时钟 / 随机 / 环境变量。
pub trait Tool: Send {
    fn name(&self) -> &'static str;
    /// 参数的 JSON Schema（展示用）。
    fn schema(&self) -> Value {
        json!({ "type": "object" })
    }
    /// 跑一次。输出用 [`ToolCtx::output`] 分帧发；返回终态 `result`。
    ///
    /// 取消不是错误：看到 [`ToolCtx::cancelled`] 就返回
    /// `Err(Cancel::as_str().to_string())`，SDK 会补一帧 `final{cancelled:true}`。
    fn call(&mut self, ctx: &mut ToolCtx, args: &Value) -> Result<Value, String>;
}

/// 取消的约定返回值。工具在取消后返回它，SDK 就发 `final{cancelled:true}`。
pub struct Cancel;

impl Cancel {
    pub fn as_str() -> &'static str {
        "\u{1}cancelled"
    }
}

/// "我已经自己发过终帧了"：SDK 不再补 `final`。
///
/// 只在样例里模拟"取消之后又发一条 output"（EX-19 的晚期输出）时用。
pub struct Finished;

impl Finished {
    pub fn as_str() -> &'static str {
        "\u{1}finished"
    }
}

/// "我把这次调用 park 了"：工具调 [`ToolCtx::finish_park`] 发一帧 `kind:"park"` 后返回它，
/// SDK 不再补 `final`。宿主把 park 转成任务睡眠，checkpoint 由宿主落库（B3 #140）。
pub struct Parked;

impl Parked {
    pub fn as_str() -> &'static str {
        "\u{1}parked"
    }
}

/// 名牌规则：扫哪个句柄的内容、加什么前缀。
///
/// 名字是**扫盘后才知道的**（`skill:<名>` / `prompt:<名>`），清单里写不出来 ——
/// 所以由扩展在应答里自报（spec 3.3）。
#[derive(Debug, Clone)]
pub struct Nameplate {
    pub handle: String,
    pub prefix: String,
}

/// 扩展进程能干的事的集合。
pub struct Extension {
    pub name: String,
    pub sections: Vec<Box<dyn Section>>,
    pub tools: Vec<Arc<Mutex<Box<dyn Tool>>>>,
    pub nameplates: Vec<Nameplate>,
    /// 扩展自己声明的状态 schema 版本（C2 #145）。已提交 `pi.ext` 的 `version` 比它新时，
    /// 宿主拒绝调用（`task_too_old` 同构），不静默降级。默认 1。
    pub state_version: u32,
    /// 本进程注册的 hook handler（#159：握手应答自报，宿主据此路由）。
    hooks: Vec<Arc<HookDecl>>,
}

impl Extension {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            sections: Vec::new(),
            tools: Vec::new(),
            nameplates: Vec::new(),
            state_version: 1,
            hooks: Vec::new(),
        }
    }

    /// 声明扩展状态 schema 版本。
    pub fn state_version(mut self, version: u32) -> Self {
        self.state_version = version;
        self
    }

    pub fn section(mut self, section: impl Section + 'static) -> Self {
        self.sections.push(Box::new(section));
        self
    }

    pub fn tool(mut self, tool: impl Tool + 'static) -> Self {
        self.tools
            .push(Arc::new(Mutex::new(Box::new(tool) as Box<dyn Tool>)));
        self
    }

    pub fn nameplates(mut self, handle: &str, prefix: &str) -> Self {
        self.nameplates.push(Nameplate {
            handle: handle.to_string(),
            prefix: prefix.to_string(),
        });
        self
    }

    // ── hook（#159：进程外 hook 帧）──────────────────────────────────────
    //
    // 每个方法注册一种 hook；**纯函数式**：只读 `HookContext`（宿主投影的 state /
    // snapshot / memo），返回决策，不持跨调用可变状态。清单里的 `hooks` 声明是路由依据，
    // 这里注册的是实现 —— 两边不一致时宿主记诊断、路由以清单为准。

    /// `beforeTool`：改参数 / block / sleep gate / 通过（spec §7.2 Gates）。
    pub fn hook_before_tool(mut self, hook: impl BeforeToolHook + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |input: &Value, ctx: &HookContext| {
            let call = parse_hook_call(input);
            Ok(hook.before_tool(&call, ctx).to_json())
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "beforeTool",
            handler,
        }));
        self
    }

    /// `afterTool`：替换工具结果（ToolExecutionResult 的 JSON 形态）。
    pub fn hook_after_tool(mut self, hook: impl AfterToolHook + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |input: &Value, ctx: &HookContext| {
            let call = parse_hook_call(input);
            let result = input.get("result").cloned().unwrap_or_else(|| json!({}));
            Ok(Some(hook.after_tool(&call, &result, ctx)))
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "afterTool",
            handler,
        }));
        self
    }

    /// `beforeRequest`：替换这次请求的 messages（只对这一次生效）。
    pub fn hook_before_request(mut self, hook: impl BeforeRequestHook + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |input: &Value, ctx: &HookContext| {
            let messages = input
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(hook
                .before_request(&messages, ctx)
                .map(|messages| json!({ "messages": messages })))
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "beforeRequest",
            handler,
        }));
        self
    }

    /// `beforeProviderRequest`：替换 provider 请求体（只对这一次生效）。
    pub fn hook_before_provider_request(
        mut self,
        hook: impl BeforeProviderRequestHook + 'static,
    ) -> Self {
        let handler = Arc::new(FnHandler(move |input: &Value, ctx: &HookContext| {
            let payload = input.get("payload").cloned().unwrap_or_else(|| json!({}));
            Ok(hook
                .before_provider_request(&payload, ctx)
                .map(|payload| json!({ "payload": payload })))
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "beforeProviderRequest",
            handler,
        }));
        self
    }

    /// `afterResponse`：每条终态 provider 消息、分类之前（全观察者）。
    pub fn hook_after_response(mut self, hook: impl AfterResponseHook + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |input: &Value, ctx: &HookContext| {
            let message = input.get("message").cloned().unwrap_or_else(|| json!({}));
            hook.after_response(&message, ctx);
            Ok(None)
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "afterResponse",
            handler,
        }));
        self
    }

    /// `onYield`：第一个结果获胜 —— 续跑或请求任务。
    pub fn hook_on_yield(mut self, hook: impl OnYieldHook + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |input: &Value, ctx: &HookContext| {
            let answer = input.get("answer").cloned().unwrap_or_else(|| json!({}));
            Ok(hook.on_yield(&answer, ctx).map(|answer| match answer {
                YieldAnswer::Continue(continuation) => json!({
                    "kind": "continue", "continue": continuation
                }),
                YieldAnswer::Tasks(tasks) => json!({
                    "kind": "tasks", "tasks": tasks
                }),
            }))
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "onYield",
            handler,
        }));
        self
    }

    /// `afterTools`：一轮工具终态后请求的任务（按扩展序拼接）。
    pub fn hook_after_tools(mut self, hook: impl AfterHooksTasks + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |_input: &Value, ctx: &HookContext| {
            Ok(hook.after_tasks(ctx).map(|tasks| json!({ "tasks": tasks })))
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "afterTools",
            handler,
        }));
        self
    }

    /// `afterRun`：run 回答之后请求的任务（只起新工作）。
    pub fn hook_after_run(mut self, hook: impl AfterHooksTasks + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |_input: &Value, ctx: &HookContext| {
            Ok(hook.after_tasks(ctx).map(|tasks| json!({ "tasks": tasks })))
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "afterRun",
            handler,
        }));
        self
    }

    /// `beforeCompact`：范围选定之后、摘要之前（第一个决策获胜）。
    pub fn hook_before_compact(mut self, hook: impl BeforeCompactHook + 'static) -> Self {
        let handler = Arc::new(FnHandler(move |input: &Value, ctx: &HookContext| {
            let compaction = input.get("compaction").cloned().unwrap_or_else(|| json!({}));
            Ok(hook.before_compact(&compaction, ctx).map(|decision| match decision {
                CompactDecision::Decline => json!({ "kind": "decline" }),
                CompactDecision::Summary(summary) => json!({
                    "kind": "summary", "summary": summary
                }),
            }))
        }));
        self.hooks.push(Arc::new(HookDecl {
            kind: "beforeCompact",
            handler,
        }));
        self
    }

    /// 本进程注册的 hook kind（握手应答自报；宿主拿它和清单 `hooks` 声明比对）。
    pub fn declared_hooks(&self) -> Vec<&'static str> {
        self.hooks.iter().map(|decl| decl.kind).collect()
    }
}

/// 握手前就能定的行为。只给样例/恶意样例用；真扩展保持默认。
#[derive(Debug, Clone)]
pub struct Behavior {
    /// 自报的协议版本（默认 [`PROTOCOL`]）。不符即拒载（EX-06）。
    pub protocol: u32,
    /// 收到 hello 后立刻退出（开机装载失败 / 重载失败用）。
    pub exit_after_hello: bool,
    /// 握手完成后写一个 2MB 的帧（EX-58）。
    pub oversize_frame: bool,
    /// 握手完成后吃这么多 RSS（EX-36）。
    pub rss_bytes: u64,
    /// 收到 section 调用就退出（崩溃一次，EX-28）。
    pub crash_on_section: bool,
    /// section 调用前睡这么久（撞 1s 总预算，EX-29）。
    pub slow_section_ms: u64,
    /// 额外自报的名牌（冲突用，EX-59）。
    pub extra_nameplates: Vec<String>,
    /// 不报任何名牌（EX-23）。
    pub skip_nameplates: bool,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            protocol: PROTOCOL,
            exit_after_hello: false,
            oversize_frame: false,
            rss_bytes: 0,
            crash_on_section: false,
            slow_section_ms: 0,
            extra_nameplates: Vec::new(),
            skip_nameplates: false,
        }
    }
}

/// 扩展的入口。读完 fd 3/4 上的协议，然后不返回。
pub fn run(extension: Extension) -> ! {
    run_with_behavior(extension, Behavior::default())
}

/// 带行为的入口（样例/恶意样例）。
pub fn run_with_behavior(extension: Extension, behavior: Behavior) -> ! {
    let input = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(3) };
    let output = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(4) };
    let code = run_on(input, output, extension, behavior);
    std::process::exit(code);
}

/// 在一对读写端上跑协议。给单测用（真进程用 [`run`]）。
pub fn run_on<R, W>(mut input: R, output: W, mut extension: Extension, behavior: Behavior) -> i32
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let writer: SharedWriter = Arc::new(Mutex::new(Box::new(output)));

    // 读端独立一条线程：工具执行期间也要能收到 cancel（取消走**同一条** host→ext 管道）。
    let (tx, rx) = mpsc::channel::<Result<Value, FrameError>>();
    std::thread::spawn(move || loop {
        match read_frame(&mut input) {
            Ok(frame) => {
                if tx.send(Ok(frame)).is_err() {
                    return;
                }
            }
            Err(error) => {
                let _ = tx.send(Err(error));
                return;
            }
        }
    });

    // ① hello
    let first = match rx.recv() {
        Ok(Ok(frame)) => frame,
        _ => return 2,
    };
    if first.get("kind").and_then(Value::as_str) != Some("hello") {
        return 2;
    }
    if behavior.exit_after_hello {
        return 1;
    }
    send(
        &writer,
        &json!({
            "kind": "hello",
            "protocol": behavior.protocol,
            // C2 #145：自报状态 schema 版本，宿主拿它和已提交 `pi.ext.version` 比。
            "stateVersion": extension.state_version,
            // #159：握手自报本进程注册了哪些 hook（清单 `hooks` 是路由依据，这里是实现事实；
            // 两边不一致宿主记诊断，路由以清单为准）。
            "hooks": extension.declared_hooks(),
        }),
    );
    if behavior.oversize_frame {
        // 2MB 单帧：先写长度前缀，再写 payload。宿主必须在**读入之前**就拒（EX-58）。
        let payload = vec![b'x'; 2 * 1024 * 1024];
        let mut guard = writer.lock().expect("writer");
        let _ = guard.write_all(&(payload.len() as u32).to_be_bytes());
        let _ = guard.write_all(&payload);
        let _ = guard.flush();
        drop(guard);
        // 宿主会杀我们；自己先睡住，别让进程提前退出掩盖被杀这件事。
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    if behavior.rss_bytes > 0 {
        let mut ballast = vec![0u8; behavior.rss_bytes as usize];
        // 逐页触一遍，RSS 才真的涨上去。
        for page in ballast.chunks_mut(4096) {
            page[0] = 1;
        }
        // 拿着不放手，等宿主按 RSS 硬顶来杀。
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
        #[allow(unreachable_code)]
        drop(ballast);
    }

    // ② 内容（内核对句柄值的代读结果）
    let handles: Handles = match rx.recv() {
        Ok(Ok(frame)) if frame.get("kind").and_then(Value::as_str) == Some("content") => frame
            .get("handles")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default(),
        _ => return 2,
    };

    // ③ 名牌：由扩展自报（扫内容里的文件名）
    let mut names = Vec::new();
    if !behavior.skip_nameplates {
        for rule in &extension.nameplates {
            if let Some(content) = handles.get(&rule.handle) {
                for stem in content.stems() {
                    names.push(format!("{}{}", rule.prefix, stem));
                }
            }
        }
        names.extend(behavior.extra_nameplates.iter().cloned());
    }
    names.sort();
    names.dedup();
    send(&writer, &json!({ "kind": "nameplates", "names": names }));

    // ④ 调用循环
    for incoming in rx {
        let frame = match incoming {
            Ok(frame) => frame,
            Err(_) => return 0,
        };
        match frame.get("kind").and_then(Value::as_str) {
            Some("section") => {
                let call = frame.get("call").and_then(Value::as_u64).unwrap_or(0);
                if behavior.crash_on_section {
                    return 1;
                }
                if behavior.slow_section_ms > 0 {
                    std::thread::sleep(Duration::from_millis(behavior.slow_section_ms));
                }
                let input = section_input(&frame, &handles);
                let sections = render_sections(&mut extension, &input);
                send(
                    &writer,
                    &json!({ "call": call, "kind": "result", "sections": sections }),
                );
            }
            Some("tool") => {
                let call = frame.get("call").and_then(Value::as_u64).unwrap_or(0);
                let tool = frame
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let args = frame.get("args").cloned().unwrap_or_else(|| json!({}));
                let Some(index) = extension
                    .tools
                    .iter()
                    .position(|item| item.lock().expect("tool").name() == tool)
                else {
                    send(
                        &writer,
                        &json!({ "call": call, "kind": "result", "error": format!("unknown tool {tool}") }),
                    );
                    continue;
                };
                // 工具搬进自己的线程：主循环继续收 cancel（同一条管道）。
                let tool_box = extension.tools[index].clone();
                let writer = writer.clone();
                let cancelled = Arc::new(AtomicBool::new(false));
                // C2 #145：已提交 state / 注入钟 snapshot / memo 随帧进工具。
                let state = frame.get("state").cloned().filter(|value| !value.is_null());
                let snapshot = frame.get("snapshot").cloned().unwrap_or(Value::Null);
                let memo = frame.get("memo").cloned().unwrap_or_else(|| json!({}));
                // B3 #140：唤醒原因 / 上次 park 的 checkpoint 由宿主注入。
                let wake = frame.get("wake").cloned().unwrap_or(Value::Null);
                let checkpoint = frame.get("checkpoint").cloned().unwrap_or(Value::Null);
                // 把取消标志塞进一张表，主循环收到 cancel 时置位。
                CANCELS.lock().expect("cancels").insert(call, cancelled.clone());
                std::thread::spawn(move || {
                    let mut ctx = ToolCtx {
                        call,
                        writer,
                        seq: AtomicU64::new(0),
                        cancelled,
                        state,
                        snapshot,
                        memo,
                        wake,
                        checkpoint,
                    };
                    let mut guard = tool_box.lock().expect("tool");
                    match guard.call(&mut ctx, &args) {
                        Ok(result) => ctx.finish_ok(result),
                        Err(message) if message == Cancel::as_str() => ctx.finish_cancelled(),
                        Err(message) if message == Finished::as_str() => {}
                        Err(message) if message == Parked::as_str() => {}
                        Err(message) => ctx.finish_error(&message),
                    }
                });
            }
            Some("cancel") => {
                let call = frame.get("call").and_then(Value::as_u64).unwrap_or(0);
                if let Some(flag) = CANCELS.lock().expect("cancels").get(&call) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            // #159：进程外 hook 帧 —— 宿主问一次，扩展回一帧决策。复用 state /
            // snapshot / memo 通道（PROTOCOL 4）；纯函数式，只读不写。
            Some("hook") => {
                let call = frame.get("call").and_then(Value::as_u64).unwrap_or(0);
                let kind = frame
                    .get("hook")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let Some(decl) = extension
                    .hooks
                    .iter()
                    .find(|decl| decl.kind == kind.as_str())
                else {
                    send(
                        &writer,
                        &json!({
                            "call": call,
                            "kind": "hookResult",
                            "error": format!("unknown hook {kind}"),
                        }),
                    );
                    continue;
                };
                let state = frame.get("state").cloned().filter(|value| !value.is_null());
                let snapshot = frame.get("snapshot").cloned().unwrap_or(Value::Null);
                let memo = frame.get("memo").cloned().unwrap_or_else(|| json!({}));
                let ctx = HookContext {
                    state: state.as_ref(),
                    snapshot: &snapshot,
                    memo: &memo,
                    handles: &handles,
                };
                let input = frame.get("input").cloned().unwrap_or_else(|| json!({}));
                match decl.handler.handle(&input, &ctx) {
                    // `decision` 缺省 = 通过 / 观察者无动作（不带字段）。
                    Ok(decision) => send(
                        &writer,
                        &json!({
                            "call": call,
                            "kind": "hookResult",
                            "decision": decision.unwrap_or_else(|| json!({})),
                        }),
                    ),
                    // 普通 throw：宿主记 onReport 后继续（abort 错误永远传播）。
                    Err(message) => send(
                        &writer,
                        &json!({
                            "call": call,
                            "kind": "hookResult",
                            "error": message,
                        }),
                    ),
                }
            }
            _ => {}
        }
    }
    0
}

/// 在飞调用的取消标志。**按 call id 路由，不靠 pid**（spec 2.2）。
static CANCELS: Mutex<BTreeMap<u64, Arc<AtomicBool>>> = Mutex::new(BTreeMap::new());

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

fn send(writer: &SharedWriter, frame: &Value) {
    let mut guard = writer.lock().expect("writer");
    let _ = write_frame(&mut **guard, frame);
}

fn section_input(frame: &Value, handles: &Handles) -> SectionInput {
    let input = frame.get("input").cloned().unwrap_or_else(|| json!({}));
    // `shown` 按对象顺序读回成有序表：顺序就是段的顺序，排序会改模型读到的位置。
    let shown = frame
        .get("shown")
        .and_then(Value::as_object)
        .map(|sections| {
            sections
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    SectionInput {
        conversation_id: input
            .get("conversationId")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        cwd: input
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        extensions: input
            .get("extensions")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        handles: handles.clone(),
        state: frame.get("state").cloned().filter(|value| !value.is_null()),
        snapshot: frame.get("snapshot").cloned().unwrap_or(Value::Null),
        shown,
        agent: frame.get("agent").cloned().unwrap_or(Value::Null),
        env: frame.get("env").cloned().unwrap_or(Value::Null),
        memo: frame.get("memo").cloned().unwrap_or_else(|| json!({})),
    }
}

/// 按清单顺序产出；应答里的顺序与 `tag` 只认清单。
///
/// 样例开关（`probe` 句柄里的 `mode` 文件）：`shuffle` = 故意打乱应答顺序（EX-15），
/// `wrong-tag` = 故意写错 `tag`（EX-16）。
fn render_sections(extension: &mut Extension, input: &SectionInput) -> Vec<Value> {
    let mode = input.probe().unwrap_or("").to_string();
    let mut sections: Vec<Value> = extension
        .sections
        .iter()
        .map(|section| {
            json!({
                "key": section.key(),
                "text": section.render(input),
                "tag": section.key(),
            })
        })
        .collect();
    if mode.contains("shuffle") {
        sections.reverse();
    }
    if mode.contains("wrong-tag") {
        for section in &mut sections {
            if let Some(tag) = section.get_mut("tag") {
                *tag = json!("wrong");
            }
        }
    }
    sections
}

/// 工具执行时的上下文：分帧输出 + 取消 + 宿主喂的已提交 state / snapshot / memo。
pub struct ToolCtx {
    call: u64,
    writer: SharedWriter,
    seq: AtomicU64,
    cancelled: Arc<AtomicBool>,
    state: Option<Value>,
    snapshot: Value,
    memo: Value,
    /// 宿主导入的唤醒原因（`api.wake`）：全新调用 / `cancel` 里是 `Null`。
    wake: Value,
    /// 宿主导入的上次 park 的 checkpoint（`api.checkpoint`）。
    checkpoint: Value,
}

impl ToolCtx {
    /// 已提交的扩展状态（`pi.ext` 全量 `{version, state}`）；没有就是 `None`。
    /// 工具只读它，不持跨调用可变状态（C2 #145 纯度纪律）。
    pub fn state(&self) -> Option<&Value> {
        self.state.as_ref()
    }

    /// 等价 `api.snapshot()`：`{ now（注入钟）, agent: { selected }, state }`。
    /// **不许**拿它当借口去读进程时钟 / 随机 / 环境变量。
    pub fn snapshot(&self) -> &Value {
        &self.snapshot
    }

    /// 任务自己的备忘录（first-writer-wins）。与 hook memo 共享命名空间。
    pub fn memo(&self, name: &str) -> Option<&Value> {
        self.memo.get(name)
    }

    /// `api.wake`：这一跑为什么开始（`{reason:"signal"|"time"|"expired"|"tasks"}`）。
    /// 全新调用与 `cancel` 里是 `Null`（宿主注入，B3 #140）。
    pub fn wake(&self) -> &Value {
        &self.wake
    }

    /// `api.checkpoint`：上次 park 存的那份（全新调用 / 没带 checkpoint 的 park 是 `Null`）。
    pub fn checkpoint(&self) -> &Value {
        &self.checkpoint
    }

    /// 发一段输出。`seq` 单调、无缺号、不重排（EX-17）。
    pub fn output(&mut self, text: &str) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        send(
            &self.writer,
            &json!({ "call": self.call, "seq": seq, "kind": "output", "text": text }),
        );
    }

    /// 查询是否被取消。工具应在每个可中断点检查它。
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// 阻塞等待取消或被唤醒（样例的 `delayMs` 用它，而不是忙等）。
    pub fn sleep_unless_cancelled(&self, total: Duration) {
        let step = Duration::from_millis(10);
        let mut waited = Duration::ZERO;
        while waited < total {
            if self.cancelled() {
                return;
            }
            std::thread::sleep(step);
            waited += step;
        }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst)
    }

    /// 成功终态：`result` 与 `mutations` 在**同一帧**里（宿主会把它们放进同一次提交）。
    pub fn finish_ok(&self, result: Value) {
        let seq = self.next_seq();
        send(
            &self.writer,
            &json!({ "call": self.call, "seq": seq, "kind": "final", "result": result }),
        );
    }

    /// 取消终态：`final{cancelled:true}`。
    pub fn finish_cancelled(&self) {
        let seq = self.next_seq();
        send(
            &self.writer,
            &json!({ "call": self.call, "seq": seq, "kind": "final", "cancelled": true }),
        );
    }

    /// 明确错误：宿主把这条变成一条 error 工具结果回给模型（不是崩溃）。
    pub fn finish_error(&self, message: &str) {
        let seq = self.next_seq();
        send(
            &self.writer,
            &json!({ "call": self.call, "seq": seq, "kind": "final", "error": message }),
        );
    }

    /// park 这次调用：发一帧 `kind:"park"`，宿主把它转成任务睡眠（checkpoint 由宿主落库）。
    /// 发完要返回 [`Parked::as_str()`] 让 SDK 不再补 `final`。
    pub fn finish_park(&self, park: Value) {
        let seq = self.next_seq();
        send(
            &self.writer,
            &json!({ "call": self.call, "seq": seq, "kind": "park", "park": park }),
        );
    }
}
