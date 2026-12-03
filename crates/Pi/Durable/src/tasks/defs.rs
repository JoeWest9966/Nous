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
use std::sync::Arc;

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

/// 按 kind 解析定义。C0 #143 会用真正的 registry 替换实现；A2 先用 [`StaticRegistry`]。
pub trait TaskRegistry: Send + Sync {
    fn resolve(&self, kind: &str) -> Option<Arc<TaskSpec>>;
}

/// 一个把固定一批 [`TaskSpec`] 收着的 registry。
pub struct StaticRegistry {
    specs: Vec<Arc<TaskSpec>>,
}

impl StaticRegistry {
    pub fn new(specs: impl IntoIterator<Item = Arc<TaskSpec>>) -> Self {
        Self {
            specs: specs.into_iter().collect(),
        }
    }
}

impl TaskRegistry for StaticRegistry {
    fn resolve(&self, kind: &str) -> Option<Arc<TaskSpec>> {
        self.specs.iter().find(|spec| spec.name == kind).cloned()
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
