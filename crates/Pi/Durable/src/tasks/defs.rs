//! 任务定义与注册表（spec §5.1 `TaskDefinition` / §5.4 的按 kind 解析，票 #135 / A2）。
//!
//! 上游 `defineTask` 给出一张 `phases` 映射（phase 名 → handler）、一个 `abort` handler、一个
//! `initial` 与可选 `migrate`。本模块落成 [`TaskSpec`]；registry（C0 #143）落之前在
//! [`TaskRegistry`] 后面先给一个静态实现 [`StaticRegistry`]，A2 的判据用它注入。
//!
//! ## 边界
//!
//! 这里只放**结构**（handler trait + registry），不放执行：跑 phase、abort、step 规则、gate 都在
//! [`super::scheduler`]。`Definition` 的版本闸复用 A1 的 [`super::version`]，不另造。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use crate::types::TaskRecord;

use super::runtime::TaskRuntime;
use super::version::{TaskDefinition, TaskMigrator};

/// 一个 phase 的 handler。`task` 是它这一相位开始时的已提交记录；`runtime` 是带 gate 的运行时。
#[async_trait]
pub trait PhaseHandler: Send + Sync {
    async fn handle(&self, task: &TaskRecord, runtime: &TaskRuntime) -> Result<(), String>;
}

/// abort handler：跑一次，负责提交终态。返回却没提交终态 = faulted。
#[async_trait]
pub trait AbortHandler: Send + Sync {
    async fn abort(&self, task: &TaskRecord, runtime: &TaskRuntime) -> Result<(), String>;
}

/// 一个任务定义。上游 `TaskDefinition`。
pub struct TaskSpec {
    pub name: String,
    pub version: i64,
    pub phases: BTreeMap<String, Arc<dyn PhaseHandler>>,
    pub abort: Arc<dyn AbortHandler>,
    /// 相邻一步的迁移（复用 A1 的 [`TaskMigrator`]）。没有就不迁移。
    pub migrator: Option<Arc<dyn TaskMigrator + Send + Sync>>,
    /// 上游 `initial(input)`：新建这条任务时的起始 checkpoint。
    ///
    /// `hookTask` 的校验面（spec §8.3：安装的定义的 `initial()` 必须返回它某个相位的
    /// checkpoint）要它；built-in `pi.*` 任务与判据里的假任务可以不提供。
    pub initial: Option<InitialFn>,
}

/// `initial(input)` 闭包（C4 #147 的 `hookTask` 校验面）。
pub type InitialFn = Arc<dyn Fn(Value) -> Result<Value, String> + Send + Sync>;

impl TaskSpec {
    pub fn new(
        name: impl Into<String>,
        version: i64,
        phases: impl IntoIterator<Item = (String, Arc<dyn PhaseHandler>)>,
        abort: Arc<dyn AbortHandler>,
    ) -> Self {
        Self {
            name: name.into(),
            version,
            phases: phases.into_iter().collect(),
            abort,
            migrator: None,
            initial: None,
        }
    }

    /// 给定义装上 `initial(input)`。
    pub fn with_initial<F>(mut self, initial: F) -> Self
    where
        F: Fn(Value) -> Result<Value, String> + Send + Sync + 'static,
    {
        self.initial = Some(Arc::new(initial));
        self
    }

    pub fn with_migrator(mut self, migrator: Arc<dyn TaskMigrator + Send + Sync>) -> Self {
        self.migrator = Some(migrator);
        self
    }

    /// 交给 A1 版本闸的投影（只 `name` / `version`）。
    pub fn projection(&self) -> TaskDefinition {
        TaskDefinition::new(self.name.clone(), self.version)
    }

    pub fn phase(&self, phase: &str) -> Option<Arc<dyn PhaseHandler>> {
        self.phases.get(phase).cloned()
    }
}

/// 一个任务定义在注册表里的**稳定身份**：种类 + 版本 + 它被发布的那一代。
///
/// 上游拿「解析到的定义对象是否同一个」判断要不要重试失败过的 `migrate`（spec §5.4）；
/// 进程外 / Rust 这边没有可比的 JS 对象，所以把同一件事落成**发布代次**：
///
/// - 同一个 `Arc<TaskSpec>` 被再次发布（内容没变的重装）代次**不动** —— 身份不变；
/// - 换了一个定义对象（重装同名扩展、改版本、换 handler）代次 +1 —— 身份变了。
///
/// **不能**拿进程 pid / worker 句柄当身份：扩展进程被杀不等于定义变了（票 #157
/// 「不同定义对象在 Rust/进程外 Registry 中应由稳定的定义身份/发布代次表达」）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DefinitionIdentity {
    /// 注册名（`pi.generation` / 扩展给的任务名）。
    pub kind: String,
    /// 定义版本。
    pub version: i64,
    /// 发布代次：同一个定义对象跨发布不变，换了对象才前进。
    pub publication: u64,
}

impl DefinitionIdentity {
    pub fn new(kind: impl Into<String>, version: i64, publication: u64) -> Self {
        Self {
            kind: kind.into(),
            version,
            publication,
        }
    }

    /// 一个定义在「第 0 代」上的身份（默认实现用：实现者不提供代次时）。
    pub fn of_spec(spec: &TaskSpec) -> Self {
        Self::new(spec.name.clone(), spec.version, 0)
    }
}

/// 按 kind 解析定义。C0 #143 会用真正的 registry 替换实现；A2 先用 [`StaticRegistry`]。
pub trait TaskRegistry: Send + Sync {
    fn resolve(&self, kind: &str) -> Option<Arc<TaskSpec>>;

    /// 该 kind 当前解析到的定义身份（见 [`DefinitionIdentity`]）。
    ///
    /// 默认实现只给 `(kind, version, 0)`：不提供发布代次的 registry 只会在**换了版本**时
    /// 被当成不同身份。要「同版本换对象也重试」的实现覆盖它。
    fn identity(&self, kind: &str) -> Option<DefinitionIdentity> {
        self.resolve(kind).map(|spec| DefinitionIdentity::of_spec(&spec))
    }

    /// 装出这个定义的扩展名（报告的 `extension` 归属，spec §10.1）。内置任务没有。
    fn extension_of(&self, _kind: &str) -> Option<String> {
        None
    }

    /// #161 窗口 8：任务被**释放**（run invocation 预留）之前的闸门。
    ///
    /// 默认没有闸门（`None`）。有闸门时调度器在预留前问一次，见 [`ReleaseGate`]。
    fn release_gate(&self) -> Option<Arc<dyn ReleaseGate>> {
        None
    }
}

/// 一条待跑任务「现在放不放」的判决（[`ReleaseGate::release`]）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Release {
    /// 放行（照常预留 + 跑）。
    Allow,
    /// 现在还不到释放的时候：保持 `pending`，下一次调度 pass 再问。
    /// **不是失败**（不写标记、不结终态）—— 用于并发上限这类「等别人腾位」的情况。
    Defer,
    /// 不释放：父级已经放弃这条任务（超时 / 取消）。调度器给它打 abort 标记，
    /// 由 abort handler 按通用语义收敛（写 `aborted` outcome）。
    Refuse(String),
}

/// **release 闸门**：调度器在把一条 `pending` 任务预留成 `running`（起 run invocation）之前
/// 问它一次。
///
/// 动机（票 #161 §7.5）：重启不能让超时无限延长 —— 已准入但没跑过的 owned nested 不能先被
/// 放跑、再让父级在 resume 里发现 deadline 过期。闸门拿得到 `Storage`（读父任务的持久
/// `pi.codemode.run.deadline`）与注入钟的 `now_ms`，所以判定只看**已提交事实**。
///
/// 边界：闸门只影响「放不放」这一个点。它不推进状态、不写库；`Defer` 不改变任何记录，
/// `Refuse` 由调度器写 abort 标记（与 `abort_task` 同一条路）。
pub trait ReleaseGate: Send + Sync {
    fn release(&self, storage: &crate::Storage, record: &TaskRecord, now_ms: i64) -> Release;
}

struct StaticState {
    specs: Vec<Arc<TaskSpec>>,
    /// 每个 kind 当前定义对象的发布代次。
    publications: BTreeMap<String, u64>,
    /// 装出这个定义的扩展名。
    owners: BTreeMap<String, String>,
    next_publication: u64,
}

/// 一个把固定一批 [`TaskSpec`] 收着的 registry。
///
/// 可重发（[`publish`](Self::publish)）：换了定义对象的 kind 代次 +1，没换的不动。
pub struct StaticRegistry {
    state: Mutex<StaticState>,
    /// #161 窗口 8：释放闸门（可选；没有 = 一律放行）。
    release_gate: Option<Arc<dyn ReleaseGate>>,
}

impl StaticRegistry {
    pub fn new(specs: impl IntoIterator<Item = Arc<TaskSpec>>) -> Self {
        let registry = Self {
            state: Mutex::new(StaticState {
                specs: Vec::new(),
                publications: BTreeMap::new(),
                owners: BTreeMap::new(),
                next_publication: 0,
            }),
            release_gate: None,
        };
        registry.publish(specs);
        registry
    }

    /// 装上释放闸门（链式；同一个 registry 只一个）。
    #[must_use]
    pub fn with_release_gate(mut self, gate: Arc<dyn ReleaseGate>) -> Self {
        self.release_gate = Some(gate);
        self
    }

    /// 重新发布一批定义。**只给换了对象的 kind 前进代次**：同一个 `Arc` 再发布一次，
    /// 身份不变（无变化的发布不会让失败过的 `migrate` 重跑，spec §5.4）。
    pub fn publish(&self, specs: impl IntoIterator<Item = Arc<TaskSpec>>) {
        let specs: Vec<Arc<TaskSpec>> = specs.into_iter().collect();
        let mut state = self.state.lock().expect("registry poisoned");
        let mut publications = BTreeMap::new();
        for spec in &specs {
            let previous = state
                .specs
                .iter()
                .find(|previous| previous.name == spec.name)
                .cloned();
            let unchanged = previous
                .map(|previous| Arc::ptr_eq(&previous, spec))
                .unwrap_or(false);
            let publication = if unchanged {
                state
                    .publications
                    .get(&spec.name)
                    .copied()
                    .unwrap_or(0)
            } else {
                state.next_publication += 1;
                state.next_publication
            };
            publications.insert(spec.name.clone(), publication);
        }
        state.specs = specs;
        state.publications = publications;
    }

    /// 给一个 kind 记「装出它的扩展名」（报告归属）。链式构造用。
    pub fn with_owner(self, kind: impl Into<String>, extension: impl Into<String>) -> Self {
        self.state
            .lock()
            .expect("registry poisoned")
            .owners
            .insert(kind.into(), extension.into());
        self
    }

    pub fn specs(&self) -> Vec<Arc<TaskSpec>> {
        self.state.lock().expect("registry poisoned").specs.clone()
    }
}

impl TaskRegistry for StaticRegistry {
    fn resolve(&self, kind: &str) -> Option<Arc<TaskSpec>> {
        self.state
            .lock()
            .expect("registry poisoned")
            .specs
            .iter()
            .find(|spec| spec.name == kind)
            .cloned()
    }

    fn identity(&self, kind: &str) -> Option<DefinitionIdentity> {
        let state = self.state.lock().expect("registry poisoned");
        let spec = state.specs.iter().find(|spec| spec.name == kind)?;
        let publication = state.publications.get(kind).copied().unwrap_or(0);
        Some(DefinitionIdentity::new(
            spec.name.clone(),
            spec.version,
            publication,
        ))
    }

    fn extension_of(&self, kind: &str) -> Option<String> {
        self.state
            .lock()
            .expect("registry poisoned")
            .owners
            .get(kind)
            .cloned()
    }

    fn release_gate(&self) -> Option<Arc<dyn ReleaseGate>> {
        self.release_gate.clone()
    }
}

/// 一个恒为空的 registry（缺定义：`missing_task`）。
pub struct EmptyRegistry;

impl TaskRegistry for EmptyRegistry {
    fn resolve(&self, _kind: &str) -> Option<Arc<TaskSpec>> {
        None
    }
}

/// 方便测试：把一个闭包包成 phase handler。
///
/// 闭包拿 `(task: TaskRecord, runtime: TaskRuntime)`，返回一个 boxed future。测试里用它拼定义，
/// 不必为每个相位写一个具名 struct。
pub struct FnPhase<F>(pub F);

/// phase / abort handler 的 boxed future 别名。
pub type HandlerFut = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'static>,
>;

#[async_trait]
impl<F> PhaseHandler for FnPhase<F>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync,
{
    async fn handle(&self, task: &TaskRecord, runtime: &TaskRuntime) -> Result<(), String> {
        (self.0)(task.clone(), runtime.clone()).await
    }
}

/// 方便测试：把一个闭包包成 abort handler。
pub struct FnAbort<F>(pub F);

#[async_trait]
impl<F> AbortHandler for FnAbort<F>
where
    F: Fn(TaskRecord, TaskRuntime) -> HandlerFut + Send + Sync,
{
    async fn abort(&self, task: &TaskRecord, runtime: &TaskRuntime) -> Result<(), String> {
        (self.0)(task.clone(), runtime.clone()).await
    }
}

/// 读一条记录的 checkpoint 的 `phase` 名（缺 `phase` 返回 `None`）。
pub fn phase_of(task: &TaskRecord) -> Option<String> {
    task.state
        .get("checkpoint")
        .and_then(|checkpoint| checkpoint.get("phase"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 闸门是 registry 的附加面：默认没有（调度行为不变），装上才被问到。
    #[test]
    fn c161_p4a_release_gate_is_optional_and_carried_by_the_registry() {
        let registry = StaticRegistry::new(Vec::new());
        assert!(registry.release_gate().is_none(), "默认没有闸门 = 一律放行");
        assert!(EmptyRegistry.release_gate().is_none());

        struct AllowAll;
        impl ReleaseGate for AllowAll {
            fn release(
                &self,
                _storage: &crate::Storage,
                _record: &TaskRecord,
                _now_ms: i64,
            ) -> Release {
                Release::Defer
            }
        }
        let registry = StaticRegistry::new(Vec::new()).with_release_gate(Arc::new(AllowAll));
        let gate = registry.release_gate().expect("装上的闸门必须能取回");
        // 闸门判决的三个值是封闭的：Allow / Defer / Refuse(原因)。
        assert_eq!(
            gate.release(
                // 这个测试不真读存储；`release` 的实现自己决定用不用它。
                &crate::Storage::open(std::env::temp_dir().join(format!(
                    "nous-p4a-gate-{}-{}.sqlite",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                )))
                .expect("打开临时库"),
                &TaskRecord {
                    id: 1,
                    conversation_id: 1,
                    kind: "pi.tool".to_string(),
                    version: 1,
                    input: serde_json::json!({}),
                    owner: None,
                    background: false,
                    abort_requested: false,
                    abort_reason: None,
                    abandon_on_restart: None,
                    started_at: None,
                    ended_at: None,
                    restarts: None,
                    state: serde_json::json!({}),
                    memos: None,
                },
                0,
            ),
            Release::Defer
        );
        assert_eq!(Release::Refuse("deadline".into()), Release::Refuse("deadline".into()));
    }
}
