//! 进程外 hook 的宿主侧适配（票 #159）：把 [`pi_durable`] 的 `ToolHook` /
//! `GenerationHook` 接缝实现成「发帧 + 等回包」，并按清单声明路由。
//!
//! ## 路由（清单说了算）
//!
//! - 扩展的 `nous.json` `hooks` 声明「提供哪些 hook」；握手应答自报「实现了哪些」。
//!   **路由以清单为准**，两边不一致（声明了没实现 / 实现了没声明）装载时记诊断，
//!   那个 hook 不被调用 —— 不静默忽略。
//! - 未声明的 hook 扩展也不会收到帧（[`RuntimeToolHooks::hooks_for`] 只收声明了的）。
//!
//! ## 失败分流（gate fail-closed / observer fail-open，C3 的进程外新维度）
//!
//! 问一次 hook = 一帧往返。超时 / 崩溃 / 写失败时按 [`HookClass`] 分流：
//!
//! - **gate 类**（`beforeTool`，能 `block` / `sleep`）：fail-closed —— 返回
//!   `block("审批扩展不可用…")`，审批者缺席时宁可不放行；
//! - **observer 类**（`afterTool` 与七种 generation hook）：fail-open —— 跳过这次，
//!   run 照常继续。
//!
//! 两种都记一次失败（`note_failure(段="hook")`）：连续到阈值进段熔断，之后
//! `tripped()` 直接短路（gate 仍 fail-closed，observer 直接不路由）。
//!
//! ## 纪律
//!
//! - **hook 无 commit 权**：扩展回答里的 `state` 宿主不落库；hook 只回答问题，
//!   提问的任务在 phase 边界 commit（外部副作用按任务派生的键幂等，C3 决定 7）。
//! - **组合语义不在这一层**：参数替换链 / 第一个 block/sleep 短路 / afterTool 吃每个
//!   结果…… 全在 `pi-durable` 的 `run_before_chain` / `run_after_chain` /
//!   `HookAsk` 组合函数里；这里只把「问一次」变成一帧往返。

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use pi_durable::tasks::effect::ToolResultEntry;
use pi_durable::tasks::generation_hooks::{
    CompactDecision, GenerationHook, GenerationHookRegistry, HookName, HookTask, YieldAnswer,
};
use pi_durable::tasks::hooks::{
    approval_unavailable, Decision, GateSleep, HookApi, HookClass, HookError, ToolCall, ToolHook,
    ToolHookRegistry,
};
use pi_durable::tasks::signals::SignalKey;
use serde_json::{json, Value};

use crate::runtime::Runtime;

/// 一次 hook 询问的回包（[`Runtime::ask_hook`] 的返回）。
#[derive(Debug)]
pub enum HookAsk {
    /// 决策 JSON（`None` = 通过 / 观察者无动作）。
    Decision(Option<Value>),
    /// 扩展普通 throw：宿主记 onReport 后继续（`beforeTool` 的 throw = block）。
    Ordinary(String),
    /// abort 错误：永远传播。
    Aborted,
}

/// 一个扩展声明的 hook 名集合（路由依据）。
fn declared_hooks(ext: &crate::runtime::Extension) -> BTreeSet<String> {
    ext.hooks_declared.iter().cloned().collect()
}

/// 这个扩展实现并声明了这个 hook 吗（两边都要 —— 清单是路由依据，握手是实现事实）。
fn provides(ext: &crate::runtime::Extension, hook: &str) -> bool {
    declared_hooks(ext).contains(hook) && ext.hooks_impl.iter().any(|h| h == hook)
}

/// 扩展现在问得动吗（熔断 / 禁用时 `tripped()` 短路，不发帧）。
fn callable(ext: &crate::runtime::Extension) -> bool {
    ext.state.callable()
}

// ── 工具类 hook（`beforeTool` / `afterTool`） ─────────────────────────────

/// 一个扩展的进程外 `beforeTool` / `afterTool`（发帧 + 等回包）。
struct ExtToolHook {
    runtime: Arc<Runtime>,
    name: String,
    class: HookClass,
}

#[async_trait]
impl ToolHook for ExtToolHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn class(&self) -> HookClass {
        self.class
    }

    fn tripped(&self) -> bool {
        // 熔断 / 禁用：不发帧（gate fail-closed 由链直接 block，observer 直接跳过）。
        self.runtime
            .extension(&self.name)
            .map(|arc| !callable(&arc.lock().expect("ext")))
            .unwrap_or(true)
    }

    async fn before_tool(
        &self,
        call: &ToolCall,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Decision, HookError> {
        let conversation = api.conversation_id();
        let input = json!({
            "callId": call.call_id,
            "name": call.name,
            "arguments": call.arguments,
            "parent": call.parent,
        });
        match self.runtime.ask_hook(&self.name, "beforeTool", conversation, input) {

            Ok(HookAsk::Decision(decision)) => match decision {
                Some(decision) => {
                    if let Some(text) = decision.get("block").and_then(Value::as_str) {
                        return Ok(Decision::Block(text.to_string()));
                    }
                    if decision.get("sleep").is_some() {
                        let until = decision
                            .pointer("/sleep/until")
                            .and_then(Value::as_u64);
                        let signals: Vec<SignalKey> = decision
                            .pointer("/sleep/signals")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|item| {
                                        serde_json::from_value(item.clone()).ok()
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        return Ok(Decision::Sleep(GateSleep {
                            until,
                            signals,
                        }));
                    }
                    if let Some(arguments) = decision.get("arguments").cloned() {
                        return Ok(Decision::ReplaceArguments(arguments));
                    }
                    Ok(Decision::Pass)
                }
                None => Ok(Decision::Pass),
            },
            Ok(HookAsk::Ordinary(message)) => Err(HookError::Ordinary(message)),
            Ok(HookAsk::Aborted) => Err(HookError::Aborted("extension hook aborted".into())),
            Err(error) => self.failure(error, "beforeTool"),
        }
    }

    async fn after_tool(
        &self,
        call: &ToolCall,
        result: &ToolResultEntry,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<ToolResultEntry, HookError> {
        let conversation = api.conversation_id();
        let input = json!({
            "callId": call.call_id,
            "name": call.name,
            "arguments": call.arguments,
            "parent": call.parent,
            "result": result,
        });
        match self.runtime.ask_hook(&self.name, "afterTool", conversation, input) {

            Ok(HookAsk::Decision(Some(decision))) => {
                // SDK 的 afterTool 回答就是替换后的结果本体（不是包一层的 `result` 字段）。
                match serde_json::from_value(decision) {
                    Ok(replaced) => Ok(replaced),
                    // 形状不对 = 扩展写坏结果：按普通 throw 处置（onReport 后继续）。
                    Err(_) => Ok(result.clone()),
                }
            }
            Ok(HookAsk::Decision(None)) => Ok(result.clone()),
            Ok(HookAsk::Ordinary(_message)) => {
                // afterTool 的普通 throw = onReport 后继续（observer fail-open）。
                Ok(result.clone())
            }
            Ok(HookAsk::Aborted) => Err(HookError::Aborted("extension hook aborted".into())),
            Err(error) => {
                let _ = error;
                Ok(result.clone())
            }
        }
    }
}

impl ExtToolHook {
    /// 超时 / 崩溃 / 写失败的分流（observer fail-open / gate fail-closed）。
    fn failure(&self, error: crate::error::ExtError, _hook: &str) -> Result<Decision, HookError> {
        self.runtime.note_failure(&self.name, "hook", class_of(&error));
        if self.class == HookClass::Gate {
            // gate fail-closed：审批者缺席时宁可不放行（文案明说「审批扩展不可用」）。
            Err(HookError::Ordinary(approval_unavailable(&self.name)))
        } else {
            // observer fail-open：跳过这次调用，run 照常继续。
            Ok(Decision::Pass)
        }
    }
}

/// `Runtime` 的 [`ToolHookRegistry`] 实现：按装载序收声明了 `beforeTool` / `afterTool`
/// 且实现了它们的扩展。未声明的 hook 不被调用（不静默忽略 —— 装载时记诊断）。
pub struct RuntimeToolHooks {
    runtime: Arc<Runtime>,
}

impl RuntimeToolHooks {
    pub fn new(runtime: Arc<Runtime>) -> Arc<Self> {
        Arc::new(Self { runtime })
    }
}

impl ToolHookRegistry for RuntimeToolHooks {
    fn hooks_for(&self, _conversation_id: pi_durable::Id) -> Vec<Arc<dyn ToolHook>> {
        let mut hooks: Vec<Arc<dyn ToolHook>> = Vec::new();
        for name in self.runtime.names() {
            let Some(arc) = self.runtime.extension(&name) else {
                continue;
            };
            let ext = arc.lock().expect("ext");
            if !callable(&ext) {
                continue;
            }
            if !provides(&ext, "beforeTool") && !provides(&ext, "afterTool") {
                continue;
            }
            drop(ext);
            hooks.push(Arc::new(ExtToolHook {
                runtime: self.runtime.clone(),
                name: name.clone(),
                class: HookClass::Gate, // beforeTool 能 block / sleep；afterTool 走 observer 分支
            }));
        }
        hooks
    }
}

// ── generation hook（七种） ────────────────────────────────────────────────

/// 一个扩展的进程外 generation hook（发帧 + 等回包；纯 observer，fail-open）。
struct ExtGenerationHook {
    runtime: Arc<Runtime>,
    name: String,
    declared: BTreeSet<String>,
}

#[async_trait]
impl GenerationHook for ExtGenerationHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn declares(&self, hook: HookName) -> bool {
        // 清单声明 + 握手实现，两边都要（未声明的一律不路由）。
        let name = hook_name_of(hook);
        if !self.declared.contains(&name) {
            return false;
        }
        self.runtime
            .extension(&self.name)
            .is_some_and(|arc| arc.lock().expect("ext").hooks_impl.contains(&name))
    }

    fn tripped(&self) -> bool {
        self.runtime
            .extension(&self.name)
            .map(|arc| !callable(&arc.lock().expect("ext")))
            .unwrap_or(true)
    }

    async fn before_request(
        &self,
        request: &Value,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Option<Vec<Value>>, HookError> {
        let conversation = api.conversation_id();
        let input = json!({ "messages": request.get("messages").cloned().unwrap_or_default() });
        self.ask(conversation, "beforeRequest", input)
            .map(|decision| {
                decision
                    .and_then(|decision| decision.get("messages").and_then(Value::as_array).cloned())
            })
    }

    async fn before_provider_request(
        &self,
        request: &Value,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Option<Value>, HookError> {
        let conversation = api.conversation_id();
        let input = json!({
            "model": request.get("model").cloned().unwrap_or(Value::Null),
            "payload": request.get("payload").cloned().unwrap_or(Value::Null),
        });
        self.ask(conversation, "beforeProviderRequest", input)
            .map(|decision| {
                decision.and_then(|decision| decision.get("payload").cloned())
            })
    }

    async fn after_response(
        &self,
        message: &Value,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<(), HookError> {
        let conversation = api.conversation_id();
        let input = json!({ "message": message });
        self.ask(conversation, "afterResponse", input)?;
        Ok(())
    }

    async fn on_yield(
        &self,
        answer: &Value,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Option<YieldAnswer>, HookError> {
        let conversation = api.conversation_id();
        let input = json!({ "answer": answer });
        let decision = self.ask(conversation, "onYield", input)?;
        let Some(decision) = decision else {
            return Ok(None);
        };
        match decision.get("kind").and_then(Value::as_str) {
            Some("continue") => Ok(Some(YieldAnswer::Continue(
                decision.get("continue").cloned().unwrap_or(Value::Null),
            ))),
            Some("tasks") => Ok(Some(YieldAnswer::Tasks(
                decision
                    .get("tasks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|task| HookTask {
                        task: task.get("task").and_then(Value::as_str).unwrap_or("").to_string(),
                        input: task.get("input").cloned().unwrap_or(Value::Null),
                    })
                    .collect(),
            ))),
            _ => Ok(None),
        }
    }

    async fn after_tools(
        &self,
        _assistant: pi_durable::Id,
        results: &[pi_durable::Id],
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Option<Vec<HookTask>>, HookError> {
        let conversation = api.conversation_id();
        let input = json!({
            "assistant": _assistant,
            "results": results,
        });
        self.ask(conversation, "afterTools", input)
            .map(|decision| {
                decision
                    .and_then(|decision| decision.get("tasks").cloned())
                    .and_then(|tasks| {
                        tasks
                            .as_array()
                            .cloned()
                            .map(|items| {
                                items
                                    .into_iter()
                                    .map(|task| HookTask {
                                        task: task.get("task").and_then(Value::as_str).unwrap_or("").to_string(),
                                        input: task.get("input").cloned().unwrap_or(Value::Null),
                                    })
                                    .collect()
                            })
                    })
            })
    }

    async fn after_run(
        &self,
        run: &Value,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Option<Vec<HookTask>>, HookError> {
        let conversation = api.conversation_id();
        let input = json!({ "run": run });
        self.ask(conversation, "afterRun", input)
            .map(|decision| {
                decision
                    .and_then(|decision| decision.get("tasks").cloned())
                    .and_then(|tasks| {
                        tasks
                            .as_array()
                            .cloned()
                            .map(|items| {
                                items
                                    .into_iter()
                                    .map(|task| HookTask {
                                        task: task.get("task").and_then(Value::as_str).unwrap_or("").to_string(),
                                        input: task.get("input").cloned().unwrap_or(Value::Null),
                                    })
                                    .collect()
                            })
                    })
            })
    }

    async fn before_compact(
        &self,
        compaction: &Value,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Option<CompactDecision>, HookError> {
        let conversation = api.conversation_id();
        let input = json!({ "compaction": compaction });
        let decision = self.ask(conversation, "beforeCompact", input)?;
        let Some(decision) = decision else {
            return Ok(None);
        };
        match decision.get("kind").and_then(Value::as_str) {
            Some("decline") => Ok(Some(CompactDecision::Decline)),
            Some("summary") => Ok(Some(CompactDecision::Summary(
                decision.get("summary").and_then(Value::as_str).unwrap_or("").to_string(),
            ))),
            _ => Ok(None),
        }
    }
}

impl ExtGenerationHook {
    /// 问一次（observer：超时 / 崩溃 / throw 一律 fail-open 跳过 + 记失败）。
    fn ask(
        &self,
        conversation: i64,
        hook: &str,
        input: Value,
    ) -> Result<Option<Value>, HookError> {
        match self.runtime.ask_hook(&self.name, hook, conversation, input) {
            Ok(HookAsk::Decision(decision)) => Ok(decision),
            Ok(HookAsk::Ordinary(_message)) => {
                // observer 的普通 throw = onReport 后继续（组合函数记诊断）。
                Ok(None)
            }
            Ok(HookAsk::Aborted) => Err(HookError::Aborted("extension hook aborted".into())),
            Err(error) => {
                self.runtime.note_failure(&self.name, "hook", class_of(&error));
                // observer fail-open：跳过这次，run 照常继续。
                Ok(None)
            }
        }
    }
}

/// ask 失败的错误类（`HardLimit` 自带；其余当崩溃）。
fn class_of(error: &crate::error::ExtError) -> crate::error::FailureClass {
    match error {
        crate::error::ExtError::HardLimit { class, .. } => *class,
        _ => crate::error::FailureClass::Crash,
    }
}

/// `HookName` → 帧里的声明名（逐字一致）。
fn hook_name_of(hook: HookName) -> String {
    match hook {
        HookName::BeforeRequest => "beforeRequest".to_string(),
        HookName::BeforeProviderRequest => "beforeProviderRequest".to_string(),
        HookName::AfterResponse => "afterResponse".to_string(),
        HookName::OnYield => "onYield".to_string(),
        HookName::AfterTools => "afterTools".to_string(),
        HookName::AfterRun => "afterRun".to_string(),
        HookName::BeforeCompact => "beforeCompact".to_string(),
    }
}

/// `Runtime` 的 [`GenerationHookRegistry`] 实现：按装载序收声明了七种之一且实现了
/// 它的扩展；`hookTask` 的任务面交给 C0 的进程内注册表（`Runtime::registry()`）。
pub struct RuntimeGenerationHooks {
    runtime: Arc<Runtime>,
}

impl RuntimeGenerationHooks {
    pub fn new(runtime: Arc<Runtime>) -> Arc<Self> {
        Arc::new(Self { runtime })
    }
}

impl GenerationHookRegistry for RuntimeGenerationHooks {
    fn hooks_for(&self, _conversation_id: pi_durable::Id) -> Vec<Arc<dyn GenerationHook>> {
        let mut hooks: Vec<Arc<dyn GenerationHook>> = Vec::new();
        for name in self.runtime.names() {
            let Some(arc) = self.runtime.extension(&name) else {
                continue;
            };
            let ext = arc.lock().expect("ext");
            if !callable(&ext) {
                continue;
            }
            let declared = declared_hooks(&ext);
            if declared.is_empty() {
                continue;
            }
            drop(ext);
            hooks.push(Arc::new(ExtGenerationHook {
                runtime: self.runtime.clone(),
                name: name.clone(),
                declared,
            }));
        }
        hooks
    }

    fn task(&self, kind: &str) -> Option<Arc<pi_durable::tasks::defs::TaskSpec>> {
        // C0 注册表存 `Arc<dyn AnyTask>`；TaskSpec 实现 AnyTask，下转回具体类型。
        self.runtime
            .registry()
            .snapshot()
            .task(kind)?
            .into_any()
            .downcast::<pi_durable::tasks::defs::TaskSpec>()
            .ok()
    }

    fn task_specs(&self) -> Vec<Arc<pi_durable::tasks::defs::TaskSpec>> {
        self.runtime
            .registry()
            .snapshot()
            .tasks()
            .into_iter()
            .filter_map(|task| {
                task.into_any()
                    .downcast::<pi_durable::tasks::defs::TaskSpec>()
                    .ok()
            })
            .collect()
    }

    fn report(&self, _conversation_id: pi_durable::Id, hook: &str, message: &str) {
        // onReport 记到 hook 所属扩展的诊断（扩展名从帧上不知道 —— 记到运行时级，
        // 文案带 hook 名；装载级的不一致诊断在装载时已记）。
        self.runtime
            .diagnostics
            .lock()
            .expect("diag")
            .record("runtime", hook, "hook-report", message, crate::runtime::now_ms());
    }
}

/// 九个声明名与内核枚举一致（跨 crate 判据：SDK 镜像的 `HOOK_NAMES` 必须逐字等于这份）。
#[cfg(test)]
mod name_tests {
    #[test]
    fn hook_names_match_the_kernel_enums() {
        let sdk: Vec<&str> = nous_ext_sdk::HOOK_NAMES.to_vec();
        let kernel: Vec<&str> = pi_durable::harness::registry::hook_names();
        assert_eq!(sdk, kernel, "SDK 与内核的九个 hook 名必须逐字一致");
    }
}
