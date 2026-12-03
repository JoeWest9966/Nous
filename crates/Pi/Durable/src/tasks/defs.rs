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
        };
        registry.publish(specs);
        registry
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
