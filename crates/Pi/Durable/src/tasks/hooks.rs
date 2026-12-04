//! **Tool hooks**：`beforeTool` / `afterTool` 两类 hook 的语义内核（spec §7.2 Hooks + Gates，
//! 票 #146 / C3）。
//!
//! 上游 §7.2 第一句：**A hook is a typed question asked by a task before it commits a decision.**
//! hook 挂在任务上，由任务在 phase 边界 commit 决策，不是由轮次驱动器手拼 entry。本模块只落
//! `beforeTool` / `afterTool` 这两种（其余 7 种归 C4 #147）。
//!
//! ## 这一层是什么、不是什么
//!
//! 这里**只有纯类型 + 组合函数 + 一个宿主侧的 hook 接缝**（[`ToolHook`] / [`ToolHookRegistry`]）：
//!
//! - [`Decision`]：`beforeTool` 的回答——改参数 / `block(文本)` / `sleep(GateSleep)` / 通过。
//! - [`run_before_chain`]：按扩展顺序跑一条 `beforeTool` 链。参数替换按序生效；**第一个 `block`
//!   或 `sleep` 短路整条链**，之后不再问后面的扩展。`beforeTool` 的普通 throw = `block` 该工具。
//! - [`run_after_chain`]：`afterTool` 的结果替换链；普通 throw = `onReport` 后继续；abort 错误永远传播。
//!
//! 真正「谁在这一轮是扩展、按什么顺序问」是宿主的扩展编排（上游 §7.1 registry 的 `hooks.each`）。
//! 本仓把扩展外置成进程，宿主用 [`ToolHook`] 接住一个扩展的 hook 答案；进程外怎么把帧送到扩展
//! 由 `library-extend` 那一层落（本模块只认 trait）。判据用 [`StaticToolHooks`] 注入。
//!
//! ## fail-open / fail-closed（本仓独有的新决策，上游同进程没有这一维）
//!
//! 扩展外置成进程后，熔断的扩展 = hook 不可用，但工具本身可能还能跑。上游同进程里不存在
//! 「hook 不可用但工具可用」，所以这是本仓引入的新维度：
//!
//! - **gate 类（能 `block` / `sleep` 的）fail-closed**：熔断时危险工具**不能**放行，返回
//!   `block("审批扩展不可用…")`。宁可挡住，也不能在审批者缺席时静默认可。
//! - **section / observer 类 fail-open**：熔断时跳过，保留 `shown` 零增量，不影响别的段 / 工具。
//!
//! 判定写在 [`ToolHook::class`]（[`HookClass`]），[`run_before_chain`] / [`run_after_chain`] 按它分流。
//! 见 `docs/decisions.md` 的 2026-12-14 条目。

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};

use crate::tasks::effect::ToolResultEntry;
use crate::tasks::signals::{SignalKey, SignalState, SignalToken};
use crate::Id;

/// fail-closed 时给人看的固定前缀。判据里 `grep -F "审批扩展不可用"` 命中。
pub const APPROVAL_UNAVAILABLE: &str = "审批扩展不可用";

/// 一个审批 / gate 扩展熔断时的 `block` 文案：**明说「审批扩展不可用」**，不静默放行。
pub fn approval_unavailable(name: &str) -> String {
    format!(
        "{APPROVAL_UNAVAILABLE}（扩展 {name} 已熔断）；为避免在审批缺席时放行，本次工具调用被拒绝"
    )
}

/// 一次嵌套调用的父身份（spec §7.2 `ToolHookCall.parent`）。模型发起的调用没有它。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ParentCall {
    pub task_id: Id,
    pub call_id: String,
}

/// `beforeTool` / `afterTool` 拿到的调用形状。上游 `ToolHookCall = ToolCall & { parent? }`。
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub parent: Option<ParentCall>,
}

impl ToolCall {
    pub fn new(
        call_id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            arguments,
            parent: None,
        }
    }
}

/// 一个 `beforeTool` 睡在哪里（spec §7.2 `GateSleep`）：等一个外部信号，或等时间，或两者都等。
#[derive(Clone, Debug, PartialEq)]
pub struct GateSleep {
    /// epoch ms（注入钟）。`None` 表示只等信号。
    pub until: Option<u64>,
    /// 等的 signal key 列表。空表示只等时间。
    pub signals: Vec<SignalKey>,
}

impl GateSleep {
    /// 至少要等一样东西，否则不是一次合法的 park。
    pub fn is_valid(&self) -> bool {
        self.until.is_some() || !self.signals.is_empty()
    }
}

/// 一个 `beforeTool` 的回答（spec §7.2 `beforeTool` 的返回形状）。
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// 通过（可能只是把参数原样交还）。
    Pass,
    /// 改参数：后面按扩展顺序继续问。
    ReplaceArguments(Value),
    /// 挡住这个工具，`String` 是给人的错误文本。
    Block(String),
    /// 在该工具的 gate 上挂起：任务 `sleeping`、checkpoint `{phase:"call"}`，唤醒后整条链重跑。
    Sleep(GateSleep),
}

/// hook 抛出的错误。区分「普通 throw」与「abort 错误」——后者永远传播。
#[derive(Clone, Debug, PartialEq)]
pub enum HookError {
    /// 普通 throw：`beforeTool` → block 该工具；`afterTool` → onReport 后继续。
    Ordinary(String),
    /// abort 错误：不管哪条链都直接传播（spec §7.2「Abort errors always propagate」）。
    Aborted(String),
}

impl HookError {
    pub fn is_aborted(&self) -> bool {
        matches!(self, Self::Aborted(_))
    }
}

impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ordinary(message) => write!(f, "{message}"),
            Self::Aborted(message) => write!(f, "aborted: {message}"),
        }
    }
}

/// hook 的类别：决定熔断时 fail-closed 还是 fail-open。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookClass {
    /// 能 `block` / `sleep` 的 gate（审批 / 计划模式）。熔断 → fail-closed。
    Gate,
    /// 只观察 / 改写、不挡的 observer（审计 / 改写 / section）。熔断 → fail-open。
    Observer,
}

/// hook 能用的运行时面（spec §7.2 `HookApi` 的子集）。**只读已提交状态、只写自己的 memo**。
///
/// 由 [`crate::tasks::runtime::TaskRuntime`] 在宿主侧实现；进程外扩展拿到的是宿主投影好的
/// `snapshot` / `memo` 帧（C2 #145），本 trait 是同一份数据的 Rust 面。
#[async_trait]
pub trait HookApi: Send + Sync {
    fn task_id(&self) -> Id;
    fn conversation_id(&self) -> Id;
    /// Harness 钟（注入的）。
    fn now_ms(&self) -> i64;
    /// 读一个 signal key 的已提交状态：`None`（还没有）/ `Value`（有值）/ `Expired`（过 deadline）。
    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
    ) -> Result<Option<SignalState>, String>;
    /// first-writer-wins 的 memo。首次写下的 deadline 跨 wake / 重启都复用。
    async fn memo(&self, name: &str, candidate: Value) -> Result<Value, String>;
    async fn read_memo(&self, name: &str) -> Result<Option<Value>, String>;
    /// 宿主投影给 hook 的快照（`{ now, taskId, conversationId }`；扩展状态经 C2 的 `pi.ext` 读）。
    async fn snapshot(&self) -> Result<Value, String>;

    /// 读一条**会话域**文档（spec §7.2：`HookApi extends DocumentReader`；`plan-mode` 这类扩展
    /// 把行为状态放在自己的文档里）。缺省 `None`。
    async fn doc(&self, _kind: &str) -> Result<Option<Value>, String> {
        Ok(None)
    }

    /// 读一条已提交 entry（spec §7.2 `HookApi.entry`）。缺省 `None`：不给历史的装配方不必实现。
    async fn entry(&self, _id: Id) -> Result<Option<Value>, String> {
        Ok(None)
    }

    /// 读一段**按 entry id 界**的历史区间（升序，含两端，最多 `limit` 条）。
    ///
    /// spec §7.2：`HookApi` 没有 `context()` —— run 中途活跃转录会变；问「这轮干了什么」读历史。
    /// entry 不可变、压缩不删 entry，所以同一个区间在压缩前后 / 重跑中读到的一样。区间里可能
    /// 混着别人的 entry（展示用写入、压缩摘要、其它任务的），hook 按 `kind` 过滤。
    async fn entries(&self, _min: Id, _max: Id, _limit: usize) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }
}

/// 一个扩展的 `beforeTool` / `afterTool` 答案。宿主侧接缝；进程外实现见 `library-extend`。
///
/// 只有声明了 hook 的扩展会出现在轮次选中的 hook 列表里；顺序即扩展顺序（宿主编排）。
#[async_trait]
pub trait ToolHook: Send + Sync {
    /// 扩展名（错误文案里用）。
    fn name(&self) -> &str;
    /// gate 还是 observer，决定熔断时 fail-closed / fail-open。
    fn class(&self) -> HookClass;
    /// 这个扩展现在熔断了吗（进程死 / 段熔断）。熔断后按 [`HookClass`] 分流。
    fn tripped(&self) -> bool {
        false
    }
    /// 问一次 `beforeTool`。默认通过。
    async fn before_tool(
        &self,
        _call: &ToolCall,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Decision, HookError> {
        Ok(Decision::Pass)
    }
    /// 问一次 `afterTool`，可替换结果。默认原样交还。
    async fn after_tool(
        &self,
        _call: &ToolCall,
        result: &ToolResultEntry,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<ToolResultEntry, HookError> {
        Ok(result.clone())
    }
}

/// 宿主侧「这一轮该问哪些 hook、按什么顺序」。上游 `runtime.hooks.each(name, …)` 的解析面。
///
/// 选择（哪些扩展被会话选中）是宿主的扩展编排；本 trait 把「按 conversation 解析出有序 hook
/// 列表」这件事交给装配方。判据用 [`StaticToolHooks`]。
pub trait ToolHookRegistry: Send + Sync {
    fn hooks_for(&self, conversation_id: Id) -> Vec<Arc<dyn ToolHook>>;
}

/// 一份固定的 hook 列表（判据 / 单进程装配用）。顺序即扩展顺序。
pub struct StaticToolHooks {
    hooks: Vec<Arc<dyn ToolHook>>,
}

impl StaticToolHooks {
    pub fn new(hooks: Vec<Arc<dyn ToolHook>>) -> Arc<Self> {
        Arc::new(Self { hooks })
    }
}

impl ToolHookRegistry for StaticToolHooks {
    fn hooks_for(&self, _conversation_id: Id) -> Vec<Arc<dyn ToolHook>> {
        self.hooks.clone()
    }
}

/// 没有任何 hook。默认装配用。
pub struct NoToolHooks;

impl ToolHookRegistry for NoToolHooks {
    fn hooks_for(&self, _conversation_id: Id) -> Vec<Arc<dyn ToolHook>> {
        Vec::new()
    }
}

/// 跑一条 `beforeTool` 链的结果：最终决策 + 截至短路点累积后的调用（参数）。
#[derive(Clone, Debug, PartialEq)]
pub struct BeforeOutcome {
    pub decision: Decision,
    pub call: ToolCall,
}

/// **顺序**跑 `beforeTool` 链（spec §7.2 Gates）：
///
/// - 参数替换按扩展顺序累积；
/// - **第一个 `block` 或 `sleep` 短路整条链**，之后不再问；
/// - 普通 throw = `block` 该工具（错误文本就是 block 文本）；
/// - abort 错误直接返回 [`HookError::Aborted`]；
/// - gate 类扩展熔断 → `block(审批扩展不可用…)`；observer 类熔断 → 跳过。
pub async fn run_before_chain(
    hooks: &[Arc<dyn ToolHook>],
    mut call: ToolCall,
    snapshot: &Value,
    api: &dyn HookApi,
) -> Result<BeforeOutcome, HookError> {
    for hook in hooks {
        if hook.tripped() {
            match hook.class() {
                HookClass::Gate => {
                    return Ok(BeforeOutcome {
                        decision: Decision::Block(approval_unavailable(hook.name())),
                        call,
                    });
                }
                HookClass::Observer => continue,
            }
        }
        match hook.before_tool(&call, snapshot, api).await {
            Ok(Decision::Pass) => {}
            Ok(Decision::ReplaceArguments(arguments)) => {
                call.arguments = arguments;
            }
            Ok(Decision::Block(text)) => {
                return Ok(BeforeOutcome {
                    decision: Decision::Block(text),
                    call,
                });
            }
            Ok(Decision::Sleep(gate)) => {
                return Ok(BeforeOutcome {
                    decision: Decision::Sleep(gate),
                    call,
                });
            }
            Err(HookError::Ordinary(text)) => {
                // spec §7.2 表：beforeTool 的普通 throw = block tool with error text。
                return Ok(BeforeOutcome {
                    decision: Decision::Block(text),
                    call,
                });
            }
            Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
        }
    }
    Ok(BeforeOutcome {
        decision: Decision::Pass,
        call,
    })
}

/// **顺序**跑 `afterTool` 链（结果替换链）：
///
/// - 每个 hook 拿到上一条替换后的结果，返回新结果；
/// - 普通 throw = `onReport` 后继续下一条（这里静默吞掉，宿主在真进程侧记诊断）；
/// - abort 错误直接返回；
/// - 任意 hook 熔断 → 跳过（`afterTool` 不挡工具，按 fail-open）。
pub async fn run_after_chain(
    hooks: &[Arc<dyn ToolHook>],
    call: &ToolCall,
    result: ToolResultEntry,
    snapshot: &Value,
    api: &dyn HookApi,
) -> Result<ToolResultEntry, HookError> {
    let mut result = result;
    for hook in hooks {
        if hook.tripped() {
            continue;
        }
        match hook.after_tool(call, &result, snapshot, api).await {
            Ok(next) => result = next,
            Err(HookError::Ordinary(_message)) => continue,
            Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
        }
    }
    Ok(result)
}

/// 给 hook 的宿主快照。真扩展的 `pi.ext` 状态经 C2 的文档域读，这里只投影钟与身份。
pub fn hook_snapshot(task_id: Id, conversation_id: Id, now_ms: i64) -> Value {
    json!({
        "now": now_ms,
        "taskId": task_id,
        "conversationId": conversation_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 一个可编排的假 hook：记录被问了几次，按脚本回答。
    struct Scripted {
        name: String,
        class: HookClass,
        tripped: bool,
        answers: std::sync::Mutex<Vec<Result<Decision, HookError>>>,
        asked: AtomicUsize,
    }

    impl Scripted {
        fn new(name: &str, class: HookClass, tripped: bool, answers: Vec<Result<Decision, HookError>>) -> Arc<Self> {
            Arc::new(Self {
                name: name.to_string(),
                class,
                tripped,
                answers: std::sync::Mutex::new(answers),
                asked: AtomicUsize::new(0),
            })
        }
        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ToolHook for Scripted {
        fn name(&self) -> &str {
            &self.name
        }
        fn class(&self) -> HookClass {
            self.class
        }
        fn tripped(&self) -> bool {
            self.tripped
        }
        async fn before_tool(
            &self,
            _call: &ToolCall,
            _snapshot: &Value,
            _api: &dyn HookApi,
        ) -> Result<Decision, HookError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                Ok(Decision::Pass)
            } else {
                answers.remove(0)
            }
        }
    }

    struct NullApi;
    #[async_trait]
    impl HookApi for NullApi {
        fn task_id(&self) -> Id {
            1
        }
        fn conversation_id(&self) -> Id {
            1
        }
        fn now_ms(&self) -> i64 {
            0
        }
        async fn read_signal(&self, _t: &SignalToken, _k: &str) -> Result<Option<SignalState>, String> {
            Ok(None)
        }
        async fn memo(&self, _n: &str, candidate: Value) -> Result<Value, String> {
            Ok(candidate)
        }
        async fn read_memo(&self, _n: &str) -> Result<Option<Value>, String> {
            Ok(None)
        }
        async fn snapshot(&self) -> Result<Value, String> {
            Ok(json!({}))
        }
    }

    fn call() -> ToolCall {
        ToolCall::new("c1", "bash", json!({ "command": "ls" }))
    }

    // c3：参数替换按扩展顺序累积，第一个 block 短路整条链（后面的不再问）。
    #[tokio::test]
    async fn c3_before_chain_replaces_in_order_and_first_block_short_circuits() {
        let rewrite1 = Scripted::new(
            "rewrite1",
            HookClass::Observer,
            false,
            vec![Ok(Decision::ReplaceArguments(json!({ "command": "one" })))],
        );
        let blocker = Scripted::new(
            "blocker",
            HookClass::Gate,
            false,
            vec![Ok(Decision::Block("no".into()))],
        );
        let after = Scripted::new("after", HookClass::Gate, false, vec![Ok(Decision::Pass)]);
        let hooks: Vec<Arc<dyn ToolHook>> = vec![rewrite1.clone(), blocker.clone(), after.clone()];
        let out = run_before_chain(&hooks, call(), &json!({}), &NullApi)
            .await
            .unwrap();
        assert_eq!(out.decision, Decision::Block("no".into()));
        assert_eq!(out.call.arguments, json!({ "command": "one" }));
        assert_eq!(rewrite1.asked(), 1);
        assert_eq!(blocker.asked(), 1);
        assert_eq!(after.asked(), 0, "block 之后不再问后面的扩展");
    }

    // c3：beforeTool 的普通 throw = block 该工具（错误文本就是 block 文本）。
    #[tokio::test]
    async fn c3_before_throw_blocks_the_tool() {
        let thrower = Scripted::new(
            "thrower",
            HookClass::Gate,
            false,
            vec![Err(HookError::Ordinary("boom".into()))],
        );
        let hooks: Vec<Arc<dyn ToolHook>> = vec![thrower];
        let out = run_before_chain(&hooks, call(), &json!({}), &NullApi)
            .await
            .unwrap();
        assert_eq!(out.decision, Decision::Block("boom".into()));
    }

    // c3：gate 熔断 → fail-closed（block 文案明说「审批扩展不可用」）；observer 熔断 → 跳过。
    #[tokio::test]
    async fn c3_gate_breaker_fails_closed_observer_breaker_is_skipped() {
        let observer = Scripted::new("obs", HookClass::Observer, true, vec![Ok(Decision::Block("never".into()))]);
        let gate = Scripted::new("approval", HookClass::Gate, true, vec![Ok(Decision::Pass)]);
        let hooks: Vec<Arc<dyn ToolHook>> = vec![observer.clone(), gate.clone()];
        let out = run_before_chain(&hooks, call(), &json!({}), &NullApi)
            .await
            .unwrap();
        match out.decision {
            Decision::Block(text) => assert!(
                text.contains(APPROVAL_UNAVAILABLE),
                "gate 熔断必须 fail-closed 且文案明说审批扩展不可用：{text}"
            ),
            other => panic!("gate 熔断必须 block，得到 {other:?}"),
        }
        assert_eq!(observer.asked(), 0, "observer 熔断直接跳过，不问");
        assert_eq!(gate.asked(), 0, "gate 熔断不调用本体，直接 block");
    }

    // c3：abort 错误永远传播（哪怕发生在 beforeTool）。
    #[tokio::test]
    async fn c3_abort_error_propagates() {
        let aborter = Scripted::new(
            "aborter",
            HookClass::Gate,
            false,
            vec![Err(HookError::Aborted("stop".into()))],
        );
        let hooks: Vec<Arc<dyn ToolHook>> = vec![aborter];
        let err = run_before_chain(&hooks, call(), &json!({}), &NullApi)
            .await
            .unwrap_err();
        assert_eq!(err, HookError::Aborted("stop".into()));
    }
}
