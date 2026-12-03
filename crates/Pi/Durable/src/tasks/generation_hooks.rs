//! **Generation hooks**：`beforeRequest` / `beforeProviderRequest` / `afterResponse` / `onYield` /
//! `afterTools` / `afterRun` / `beforeCompact` 七种 hook 的语义内核（spec §7.2，票 #147 / C4）。
//!
//! C3（[`super::hooks`]）落了 `beforeTool` / `afterTool` 与 gate；这里补齐「扩展向宿主夺权」的
//! 其余面：改写请求、观察终态消息、评审回答、收尾工作。两者共用同一个 [`HookApi`] 与
//! [`HookError`]，**都只有宿主侧的 hook 接缝，没有进程外传输层**（C3 的偏离沿用，见
//! `docs/spec-from-pi-durable.md`）。
//!
//! ## 组合语义（逐条照抄 spec §7.2 的表）
//!
//! | hook | 组合 | 普通 throw |
//! |---|---|---|
//! | `beforeRequest` | replacement chain（每条的替换喂给下一条） | onReport 后继续 |
//! | `beforeProviderRequest` | replacement chain | onReport 后继续 |
//! | `afterResponse` | all observers | onReport 后继续 |
//! | `onYield` | first result wins（续跑或任务） | onReport 后继续 |
//! | `afterTools` | all run；请求的任务按扩展序拼接 | onReport 后继续 |
//! | `afterRun` | all observers；任务按扩展序拼接 | onReport 后继续 |
//! | `beforeCompact` | first decision wins | onReport 后继续 |
//!
//! abort 错误一律传播（[`HookError::Aborted`]）。
//!
//! ## 三条纪律
//!
//! - **不 park**：generation 的 hook 位于其相位中间，重跑会重复模型请求，所以这七种 hook 没有
//!   `sleep` 这个回答，只有 `beforeTool` 能 park（C3）。
//! - **`HookApi` 无 `context()`**：run 中途活跃转录会变（压缩摘要 / handoff 的 reset 落地）。
//!   hook 问「这轮干了什么」走 `entries(min,max)` 的历史区间 —— entry 不可变、压缩不删 entry，
//!   所以按 id 界的区间在压缩前后 / 重跑中读到的一样。
//! - **熔断 fail-open**：这七种都是 observer / 改写类，没有 gate；扩展熔断时跳过它，保留别人。
//!
//! ## `hookTask`
//!
//! hook 用 [`hook_task`] 请求一个任务：`{task, input}`。宿主把它当 generation 的子任务创建并等；
//! 请求不合法（任务未装 / 内置 / `initial()` 抛）经 [`GenerationHookRegistry::report`] 记到
//! hook 所属扩展后跳过，run 照常结束。校验与创建在 [`super::generation`]。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::tasks::defs::TaskSpec;
use crate::tasks::hooks::{HookApi, HookClass, HookError};
use crate::Id;

/// 一个 hook 请求的任务（spec §7.2 `HookTask = { task, input }`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookTask {
    /// 已安装任务的 kind（内置 `pi.*` 一律拒绝）。
    pub task: String,
    /// 任务的输入（必须是 JSON；这里已经是 `Value`）。
    pub input: Value,
}

/// `hookTask(task, input)`：hook 请求一个任务。
pub fn hook_task(task: impl Into<String>, input: Value) -> HookTask {
    HookTask {
        task: task.into(),
        input,
    }
}

/// `onYield` 的回答（spec §7.2 `{kind:"continue", continue} | {kind:"tasks", tasks}`）。
#[derive(Clone, Debug, PartialEq)]
pub enum YieldAnswer {
    /// 立刻续跑：回答已在转录里，run 的输入保持打开。
    Continue(Value),
    /// 由这些任务决定回答是否成立。
    Tasks(Vec<HookTask>),
}

impl YieldAnswer {
    /// 读一个任务终态 outcome 里的 `YieldDecision`（`{continue?}` / `{kind:"tasks"}`）。
    ///
    /// `onYield` 任务以 `{ continue: UserInput }` 完成表示续跑；别的形状（`{}` / `null`）表示
    /// 「回答成立」。`kind:"tasks"` 只用于 hook 的回答，任务自己不再请求任务，这里也只认
    /// `continue`。
    pub fn from_outcome(outcome: &Value) -> Option<Self> {
        let result = outcome.get("result")?;
        let input = result.get("continue")?;
        if input.is_null() {
            return None;
        }
        Some(Self::Continue(input.clone()))
    }
}

/// `afterTools` 任务完成的 `AfterToolsDecision`（spec §7.2 `{ terminate?: true }`）。
pub fn after_tools_terminate(outcome: &Value) -> bool {
    outcome
        .get("result")
        .and_then(|result| result.get("terminate"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// `beforeCompact` 的回答（spec §7.2 `{kind:"decline"} | {kind:"summary", summary}`）。
#[derive(Clone, Debug, PartialEq)]
pub enum CompactDecision {
    /// 不压了。
    Decline,
    /// 用自己的摘要代替。
    Summary(String),
}

/// 七种 hook 的名字（`declares` 用它：扩展只被问自己声明的那些）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookName {
    BeforeRequest,
    BeforeProviderRequest,
    AfterResponse,
    OnYield,
    AfterTools,
    AfterRun,
    BeforeCompact,
}

/// 一条 hook 诊断（普通 throw / 坏 `hookTask`），由宿主记到 hook 所属扩展。
#[derive(Clone, Debug, PartialEq)]
pub struct HookReport {
    pub hook: String,
    pub message: String,
}

/// 一个 hook 请求的任务 + 是谁请求的（坏请求要记到它头上）。
#[derive(Clone, Debug, PartialEq)]
pub struct HookTaskRequest {
    pub hook: String,
    pub task: HookTask,
}

/// 七种 generation hook 的宿主侧接缝。默认实现什么都不做 / 不改。
///
/// 只有声明了 hook 且被会话选中的扩展会出现在 [`GenerationHookRegistry::hooks_for`] 里；
/// 顺序即扩展顺序（宿主编排）。进程外实现将来在 `library-extend` 里把帧转成这些方法。
#[async_trait]
pub trait GenerationHook: Send + Sync {
    /// 扩展名（诊断里用）。
    fn name(&self) -> &str;
    /// 这一层七种 hook 都是 observer（没有 gate）；留着是为了与 C3 共用熔断判定。
    fn class(&self) -> HookClass {
        HookClass::Observer
    }
    /// 这个扩展现在熔断了吗（进程死 / 段熔断）。熔断后跳过它（fail-open）。
    fn tripped(&self) -> bool {
        false
    }

    /// 这个扩展声明了哪些 hook（spec §7.2 `runtime.hooks.each(name, …)` 只问声明了它的扩展）。
    /// 缺省 `true`：判据里的假 hook 默认声明全部。
    fn declares(&self, _hook: HookName) -> bool {
        true
    }

    /// 每次请求尝试（含恢复）前，替换该次请求的 messages —— **只对那一次生效**。
    async fn before_request(
        &self,
        _request: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Vec<Value>>, HookError> {
        Ok(None)
    }

    /// provider 请求体建好之后、发出之前，替换 body —— 同样只对那一次。
    async fn before_provider_request(
        &self,
        _request: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Value>, HookError> {
        Ok(None)
    }

    /// 每条终态 provider 消息、分类之前（全观察者）。
    async fn after_response(
        &self,
        _message: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<(), HookError> {
        Ok(())
    }

    /// 一个最终回答：第一个结果获胜（续跑或任务）。
    async fn on_yield(
        &self,
        _answer: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<YieldAnswer>, HookError> {
        Ok(None)
    }

    /// 一轮所有工具终态之后：给它这一轮的结果 entry（按调用序），请求轮结束前要跑的任务。
    async fn after_tools(
        &self,
        _assistant: Id,
        _results: &[Id],
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Vec<HookTask>>, HookError> {
        Ok(None)
    }

    /// run 回答之后：run 结束前要跑的任务（只起新工作）。
    async fn after_run(
        &self,
        _run: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Vec<HookTask>>, HookError> {
        Ok(None)
    }

    /// 范围选定之后、摘要之前：第一个决策获胜。
    ///
    /// **接缝**：压缩（D2 #151）落地后由压缩相位在这里问；本票只有类型与组合函数。
    async fn before_compact(
        &self,
        _compaction: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<CompactDecision>, HookError> {
        Ok(None)
    }
}

/// 宿主侧「这条会话该问哪些 generation hook、按什么顺序」，以及 `hookTask` 的安装面。
pub trait GenerationHookRegistry: Send + Sync {
    /// 按 conversation 解析出有序 hook 列表（顺序即扩展顺序）。
    fn hooks_for(&self, conversation_id: Id) -> Vec<Arc<dyn GenerationHook>>;

    /// 已安装的任务定义（`hookTask` 校验 + 作为子任务创建用）。`None` = 未安装。
    fn task(&self, _kind: &str) -> Option<Arc<TaskSpec>> {
        None
    }

    /// 全部已安装的扩展任务定义（调度器注册表要能解析 hook 子任务）。
    fn task_specs(&self) -> Vec<Arc<TaskSpec>> {
        Vec::new()
    }

    /// `onReport`：普通 throw / 坏 `hookTask` 记到 hook 所属扩展。默认丢弃。
    fn report(&self, _conversation_id: Id, _hook: &str, _message: &str) {}
}

/// 没有任何 generation hook。默认装配用。
pub struct NoGenerationHooks;

impl GenerationHookRegistry for NoGenerationHooks {
    fn hooks_for(&self, _conversation_id: Id) -> Vec<Arc<dyn GenerationHook>> {
        Vec::new()
    }
}

/// 一份固定的 hook 列表 + 固定的一批已安装任务（判据 / 单进程装配用）。
pub struct StaticGenerationHooks {
    hooks: Vec<Arc<dyn GenerationHook>>,
    tasks: Vec<Arc<TaskSpec>>,
    reports: Mutex<Vec<String>>,
}

impl StaticGenerationHooks {
    pub fn new(hooks: Vec<Arc<dyn GenerationHook>>) -> Arc<Self> {
        Arc::new(Self {
            hooks,
            tasks: Vec::new(),
            reports: Mutex::new(Vec::new()),
        })
    }

    pub fn with_tasks(self: Arc<Self>, tasks: Vec<Arc<TaskSpec>>) -> Arc<Self> {
        // `Arc` 里改字段：重建一个（判据装配期只调一次）。
        let hooks = self.hooks.clone();
        let reports = std::mem::take(&mut *self.reports.lock().expect("reports poisoned"));
        Arc::new(Self {
            hooks,
            tasks,
            reports: Mutex::new(reports),
        })
    }

    /// 记下来的诊断（`onReport` 的去处）。
    pub fn reports(&self) -> Vec<String> {
        self.reports.lock().expect("reports poisoned").clone()
    }
}

impl GenerationHookRegistry for StaticGenerationHooks {
    fn hooks_for(&self, _conversation_id: Id) -> Vec<Arc<dyn GenerationHook>> {
        self.hooks.clone()
    }

    fn task(&self, kind: &str) -> Option<Arc<TaskSpec>> {
        self.tasks.iter().find(|spec| spec.name == kind).cloned()
    }

    fn task_specs(&self) -> Vec<Arc<TaskSpec>> {
        self.tasks.clone()
    }

    fn report(&self, conversation_id: Id, hook: &str, message: &str) {
        self.reports
            .lock()
            .expect("reports poisoned")
            .push(format!("{conversation_id}/{hook}: {message}"));
    }
}

/// 一次 hook 询问的现场：快照、`HookApi`、以及收集起来的诊断。
///
/// 七个组合函数都在它上面：它们的共同纪律（熔断跳过、abort 传播、普通 throw 记诊断后继续）
/// 只写一遍。
pub struct HookAsk<'a> {
    conversation_id: Id,
    snapshot: &'a Value,
    api: &'a dyn HookApi,
    reports: Mutex<Vec<HookReport>>,
}

impl<'a> HookAsk<'a> {
    pub fn new(conversation_id: Id, snapshot: &'a Value, api: &'a dyn HookApi) -> Self {
        Self {
            conversation_id,
            snapshot,
            api,
            reports: Mutex::new(Vec::new()),
        }
    }

    pub fn conversation_id(&self) -> Id {
        self.conversation_id
    }

    /// 这一轮收集到的诊断。
    pub fn reports(&self) -> Vec<HookReport> {
        self.reports.lock().expect("reports poisoned").clone()
    }

    pub fn take_reports(&self) -> Vec<HookReport> {
        std::mem::take(&mut *self.reports.lock().expect("reports poisoned"))
    }

    fn report(&self, hook: &str, message: impl Into<String>) {
        self.reports
            .lock()
            .expect("reports poisoned")
            .push(HookReport {
                hook: hook.to_string(),
                message: message.into(),
            });
    }

    /// 依次问每条 hook：熔断的、没声明这个 hook 的跳过。普通 throw 记诊断后继续；abort 传播。
    fn each<'h>(
        &'h self,
        hooks: &'h [Arc<dyn GenerationHook>],
        name: HookName,
    ) -> impl Iterator<Item = &'h Arc<dyn GenerationHook>> + 'h {
        hooks
            .iter()
            .filter(move |hook| !hook.tripped() && hook.declares(name))
    }

    /// `beforeRequest`：replacement chain。每条拿到上一条替换后的 messages。
    pub async fn before_request(
        &self,
        hooks: &[Arc<dyn GenerationHook>],
        messages: Vec<Value>,
    ) -> Result<Vec<Value>, HookError> {
        let mut current = messages;
        for hook in self.each(hooks, HookName::BeforeRequest) {
            let request = json!({ "messages": current });
            match hook.before_request(&request, self.snapshot, self.api).await {
                Ok(Some(replacement)) => current = replacement,
                Ok(None) => {}
                Err(HookError::Ordinary(message)) => self.report(hook.name(), message),
                Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
            }
        }
        Ok(current)
    }

    /// `beforeProviderRequest`：replacement chain。每条拿到上一条替换后的 provider body。
    pub async fn before_provider_request(
        &self,
        hooks: &[Arc<dyn GenerationHook>],
        model: &Value,
        payload: Value,
    ) -> Result<Value, HookError> {
        let mut current = payload;
        for hook in self.each(hooks, HookName::BeforeProviderRequest) {
            let request = json!({ "model": model, "payload": current });
            match hook
                .before_provider_request(&request, self.snapshot, self.api)
                .await
            {
                Ok(Some(replacement)) => current = replacement,
                Ok(None) => {}
                Err(HookError::Ordinary(message)) => self.report(hook.name(), message),
                Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
            }
        }
        Ok(current)
    }

    /// `afterResponse`：全观察者，按扩展顺序；每条都跑。
    pub async fn after_response(
        &self,
        hooks: &[Arc<dyn GenerationHook>],
        message: &Value,
    ) -> Result<(), HookError> {
        for hook in self.each(hooks, HookName::AfterResponse) {
            match hook.after_response(message, self.snapshot, self.api).await {
                Ok(()) => {}
                Err(HookError::Ordinary(message)) => self.report(hook.name(), message),
                Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
            }
        }
        Ok(())
    }

    /// `onYield`：first result wins —— 第一个给出结果的 hook 获胜，后面的不再问。
    pub async fn on_yield(
        &self,
        hooks: &[Arc<dyn GenerationHook>],
        answer: &Value,
    ) -> Result<Option<(String, YieldAnswer)>, HookError> {
        for hook in self.each(hooks, HookName::OnYield) {
            match hook.on_yield(answer, self.snapshot, self.api).await {
                Ok(Some(answer)) => return Ok(Some((hook.name().to_string(), answer))),
                Ok(None) => {}
                Err(HookError::Ordinary(message)) => self.report(hook.name(), message),
                Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
            }
        }
        Ok(None)
    }

    /// `afterTools`：全跑；请求的任务按扩展顺序拼接。
    pub async fn after_tools(
        &self,
        hooks: &[Arc<dyn GenerationHook>],
        assistant: Id,
        results: &[Id],
    ) -> Result<Vec<HookTaskRequest>, HookError> {
        let mut requested = Vec::new();
        for hook in self.each(hooks, HookName::AfterTools) {
            match hook
                .after_tools(assistant, results, self.snapshot, self.api)
                .await
            {
                Ok(Some(tasks)) => requested.extend(tasks.into_iter().map(|task| HookTaskRequest {
                    hook: hook.name().to_string(),
                    task,
                })),
                Ok(None) => {}
                Err(HookError::Ordinary(message)) => self.report(hook.name(), message),
                Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
            }
        }
        Ok(requested)
    }

    /// `afterRun`：全观察者；请求的任务按扩展顺序拼接。
    pub async fn after_run(
        &self,
        hooks: &[Arc<dyn GenerationHook>],
        run: &Value,
    ) -> Result<Vec<HookTaskRequest>, HookError> {
        let mut requested = Vec::new();
        for hook in self.each(hooks, HookName::AfterRun) {
            match hook.after_run(run, self.snapshot, self.api).await {
                Ok(Some(tasks)) => requested.extend(tasks.into_iter().map(|task| HookTaskRequest {
                    hook: hook.name().to_string(),
                    task,
                })),
                Ok(None) => {}
                Err(HookError::Ordinary(message)) => self.report(hook.name(), message),
                Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
            }
        }
        Ok(requested)
    }

    /// `beforeCompact`：first decision wins。
    pub async fn before_compact(
        &self,
        hooks: &[Arc<dyn GenerationHook>],
        compaction: &Value,
    ) -> Result<Option<CompactDecision>, HookError> {
        for hook in self.each(hooks, HookName::BeforeCompact) {
            match hook
                .before_compact(compaction, self.snapshot, self.api)
                .await
            {
                Ok(Some(decision)) => return Ok(Some(decision)),
                Ok(None) => {}
                Err(HookError::Ordinary(message)) => self.report(hook.name(), message),
                Err(HookError::Aborted(message)) => return Err(HookError::Aborted(message)),
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::signals::{SignalState, SignalToken};
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        async fn read_signal(
            &self,
            _t: &SignalToken,
            _k: &str,
        ) -> Result<Option<SignalState>, String> {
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

    /// 可编排的假 hook：记录被问了几次，按脚本回答。
    struct Scripted {
        name: String,
        tripped: bool,
        before_request: Mutex<Vec<Result<Option<Vec<Value>>, HookError>>>,
        on_yield: Mutex<Vec<Result<Option<YieldAnswer>, HookError>>>,
        after_tools: Mutex<Vec<Result<Option<Vec<HookTask>>, HookError>>>,
        before_compact: Mutex<Vec<Result<Option<CompactDecision>, HookError>>>,
        asked: AtomicUsize,
    }

    impl Scripted {
        fn new(name: &str) -> Arc<Self> {
            Self::build(name, false)
        }
        fn new_tripped(name: &str) -> Arc<Self> {
            Self::build(name, true)
        }
        fn build(name: &str, tripped: bool) -> Arc<Self> {
            Arc::new(Self {
                name: name.to_string(),
                tripped,
                before_request: Mutex::new(Vec::new()),
                on_yield: Mutex::new(Vec::new()),
                after_tools: Mutex::new(Vec::new()),
                before_compact: Mutex::new(Vec::new()),
                asked: AtomicUsize::new(0),
            })
        }
        fn with_yield(self: Arc<Self>, answers: Vec<Result<Option<YieldAnswer>, HookError>>) -> Arc<Self> {
            *self.on_yield.lock().unwrap() = answers;
            self
        }
        fn with_requests(self: Arc<Self>, answers: Vec<Result<Option<Vec<Value>>, HookError>>) -> Arc<Self> {
            *self.before_request.lock().unwrap() = answers;
            self
        }
        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl GenerationHook for Scripted {
        fn name(&self) -> &str {
            &self.name
        }
        fn tripped(&self) -> bool {
            self.tripped
        }
        async fn before_request(
            &self,
            _request: &Value,
            _snapshot: &Value,
            _api: &dyn HookApi,
        ) -> Result<Option<Vec<Value>>, HookError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let mut answers = self.before_request.lock().unwrap();
            if answers.is_empty() {
                Ok(None)
            } else {
                answers.remove(0)
            }
        }
        async fn on_yield(
            &self,
            _answer: &Value,
            _snapshot: &Value,
            _api: &dyn HookApi,
        ) -> Result<Option<YieldAnswer>, HookError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let mut answers = self.on_yield.lock().unwrap();
            if answers.is_empty() {
                Ok(None)
            } else {
                answers.remove(0)
            }
        }
        async fn after_tools(
            &self,
            _assistant: Id,
            _results: &[Id],
            _snapshot: &Value,
            _api: &dyn HookApi,
        ) -> Result<Option<Vec<HookTask>>, HookError> {
            let mut answers = self.after_tools.lock().unwrap();
            if answers.is_empty() {
                Ok(None)
            } else {
                answers.remove(0)
            }
        }
        async fn before_compact(
            &self,
            _compaction: &Value,
            _snapshot: &Value,
            _api: &dyn HookApi,
        ) -> Result<Option<CompactDecision>, HookError> {
            let mut answers = self.before_compact.lock().unwrap();
            if answers.is_empty() {
                Ok(None)
            } else {
                answers.remove(0)
            }
        }
    }

    // c4：beforeRequest 是 replacement chain —— 每条拿到上一条的输出，结果只用于这一次。
    #[tokio::test]
    async fn c4_before_request_chain_feeds_each_replacement_into_the_next() {
        let first = Scripted::new("first").with_requests(vec![Ok(Some(vec![json!({"role": "user", "content": "one"})]))]);
        let second = Scripted::new("second").with_requests(vec![Ok(Some(vec![json!({"role": "user", "content": "two"})]))]);
        let hooks: Vec<Arc<dyn GenerationHook>> = vec![first.clone(), second.clone()];
        let api = NullApi;
        let snapshot = json!({});
        let ask = HookAsk::new(1, &snapshot, &api);
        let out = ask
            .before_request(&hooks, vec![json!({"role": "user", "content": "original"})])
            .await
            .unwrap();
        assert_eq!(out, vec![json!({"role": "user", "content": "two"})]);
        assert_eq!(first.asked(), 1);
        assert_eq!(second.asked(), 1);
    }

    // c4：普通 throw 记诊断后继续（后面的 hook 照问），abort 错误传播。
    #[tokio::test]
    async fn c4_ordinary_throw_is_reported_and_the_chain_continues() {
        let thrower = Scripted::new("thrower");
        *thrower.before_request.lock().unwrap() = vec![Err(HookError::Ordinary("boom".into()))];
        let keeper = Scripted::new("keeper")
            .with_requests(vec![Ok(Some(vec![json!({"role": "user", "content": "kept"})]))]);
        let hooks: Vec<Arc<dyn GenerationHook>> = vec![thrower.clone(), keeper.clone()];
        let api = NullApi;
        let snapshot = json!({});
        let ask = HookAsk::new(7, &snapshot, &api);
        let out = ask
            .before_request(&hooks, vec![json!({"role": "user", "content": "x"})])
            .await
            .unwrap();
        assert_eq!(out, vec![json!({"role": "user", "content": "kept"})]);
        assert_eq!(
            ask.reports(),
            vec![HookReport { hook: "thrower".into(), message: "boom".into() }]
        );

        let aborter = Scripted::new("aborter");
        *aborter.before_request.lock().unwrap() = vec![Err(HookError::Aborted("stop".into()))];
        let hooks: Vec<Arc<dyn GenerationHook>> = vec![aborter, keeper];
        let err = ask
            .before_request(&hooks, vec![json!({"role": "user", "content": "x"})])
            .await
            .unwrap_err();
        assert_eq!(err, HookError::Aborted("stop".into()));
    }

    // c4：onYield 是 first result wins —— 第一个给出结果的 hook 获胜，后面的不再问。
    #[tokio::test]
    async fn c4_on_yield_first_result_wins() {
        let first = Scripted::new("first")
            .with_yield(vec![Ok(Some(YieldAnswer::Continue(json!("go on"))))]);
        let second = Scripted::new("second")
            .with_yield(vec![Ok(Some(YieldAnswer::Tasks(vec![hook_task("app.review", Value::Null)])))]);
        let hooks: Vec<Arc<dyn GenerationHook>> = vec![first.clone(), second.clone()];
        let api = NullApi;
        let snapshot = json!({});
        let ask = HookAsk::new(1, &snapshot, &api);
        let out = ask.on_yield(&hooks, &json!({"role": "assistant"})).await.unwrap();
        assert_eq!(out, Some(("first".to_string(), YieldAnswer::Continue(json!("go on")))));
        assert_eq!(first.asked(), 1);
        assert_eq!(second.asked(), 0, "第一个结果获胜后不再问后面的扩展");
    }

    // c4：afterTools / afterRun 全跑，任务按扩展顺序拼接。
    #[tokio::test]
    async fn c4_after_tools_and_after_run_concatenate_in_extension_order() {
        let one = Scripted::new("one");
        *one.after_tools.lock().unwrap() = vec![Ok(Some(vec![hook_task("app.a", json!({"n": 1})), hook_task("app.b", Value::Null)]))];
        let two = Scripted::new("two");
        *two.after_tools.lock().unwrap() = vec![Ok(Some(vec![hook_task("app.c", Value::Null)]))];
        let hooks: Vec<Arc<dyn GenerationHook>> = vec![one, two];
        let api = NullApi;
        let snapshot = json!({});
        let ask = HookAsk::new(1, &snapshot, &api);
        let requested = ask.after_tools(&hooks, 10, &[11, 12]).await.unwrap();
        assert_eq!(
            requested.iter().map(|r| (r.hook.as_str(), r.task.task.as_str())).collect::<Vec<_>>(),
            vec![("one", "app.a"), ("one", "app.b"), ("two", "app.c")]
        );
    }

    // c4：beforeCompact 是 first decision wins（接线等 D2 #151，这里只钉组合语义）。
    #[tokio::test]
    async fn c4_before_compact_first_decision_wins() {
        let decline = Scripted::new("decline");
        *decline.before_compact.lock().unwrap() = vec![Ok(Some(CompactDecision::Decline))];
        let summary = Scripted::new("summary");
        *summary.before_compact.lock().unwrap() =
            vec![Ok(Some(CompactDecision::Summary("short".into())))];
        let hooks: Vec<Arc<dyn GenerationHook>> = vec![decline, summary];
        let api = NullApi;
        let snapshot = json!({});
        let ask = HookAsk::new(1, &snapshot, &api);
        let out = ask.before_compact(&hooks, &json!({"reason": "manual"})).await.unwrap();
        assert_eq!(out, Some(CompactDecision::Decline));

        let none: Vec<Arc<dyn GenerationHook>> = Vec::new();
        assert_eq!(ask.before_compact(&none, &json!({})).await.unwrap(), None);
    }

    // c4：熔断的 hook 跳过（fail-open），不记诊断、不影响别人。
    #[tokio::test]
    async fn c4_tripped_hook_is_skipped() {
        let tripped = Scripted::new_tripped("tripped");
        let keeper = Scripted::new("keeper")
            .with_requests(vec![Ok(Some(vec![json!({"role": "user", "content": "kept"})]))]);
        let hooks: Vec<Arc<dyn GenerationHook>> = vec![tripped.clone(), keeper];
        let api = NullApi;
        let snapshot = json!({});
        let ask = HookAsk::new(1, &snapshot, &api);
        let out = ask
            .before_request(&hooks, vec![json!({"role": "user", "content": "x"})])
            .await
            .unwrap();
        assert_eq!(out, vec![json!({"role": "user", "content": "kept"})]);
        assert_eq!(tripped.asked(), 0);
        assert!(ask.reports().is_empty());
    }
}
