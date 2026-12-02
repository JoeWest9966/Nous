//! 进程内扩展注册表（spec §7.1，票 #143 / C0）。
//!
//! 上游把「扩展代码怎么到达 Harness」收成**一个应用持有的进程内 registry**：
//! 命名的一束工具 / 提示词段 / hook / 工具与段 wrapper / 任务定义。它**进程本地、可以比
//! Harness 长寿、不持久化**（durable 状态只在会话 / entry / 任务 / 文档里）；会话在 `pi.agent`
//! 文档里按**名字**选扩展。
//!
//! 这个模块就是那份 registry 的**纯数据**实现：没有任何进程、网络、时钟，只有一张不可变的
//! 快照 + 一小块可变指针。它把上游 §7.1 的六条 Rules 逐条落成可验证的不变量：
//!
//! 1. **内置任务永远在场、不是扩展**：[`Registry::new`] 收进来的内置任务进 [`RegistrySnapshot::tasks`]，
//!    [`Registry::uninstall`] 只动扩展、动不到它们；装一个带同名任务的扩展会被拒。
//! 2. **名字唯一性**：工具名 / section key 在**一个扩展内**唯一（跨扩展可重复）；section key 匹配
//!    `^[a-z][a-z0-9_-]*$`，`instructions` 留给 agent 的 instructions；任务名在**内置任务与所有已装
//!    扩展之间**唯一。
//! 3. **先验证后发布**：[`Registry::install`] 按**替换之后的整个 registry** 验，不合法就
//!    [`Err`] 且**什么都不发布**（旧快照原样还在）。
//! 4. **发布同步、不调扩展回调、通知订阅者；没有批量**：扩展是重载单位，重装同名扩展是
//!    **一次发布**里在原安装位置原位替换它的工具 / 段 / hook / wrapper / 任务。
//! 5. **不可变**：[`ExtensionSpec`] / [`ToolDecl`] / 任务定义一旦发布就只读；wrapper 是
//!    **纯函数**（[`ToolWrap`] / [`SectionWrap`] 的签名 `Fn(&T) -> T` 只交还新对象，不改入参）。
//!    wrapper 的**本体**归 C6 #149，C0 只先立这个类型约束。
//! 6. **按名解析**：拿一个**旧扩展对象**当选择或 wrapper 目标，解析为当前同名的那份已装扩展
//!    （[`RegistrySnapshot::resolve_extension`]）；选择里**没装的名字被静默跳过**
//!    （[`RegistrySnapshot::resolve_selection`]）—— 名字比代码长寿，卸载只是「不再得到」。
//!
//! 快照是普通不可变值（`Arc<RegistrySnapshot>`），无需释放；调度器每个 phase handler 取一份
//! 贯穿该相位即可。订阅者（[`Registry::subscribe`]）在每次发布后被**同步**唤醒，用来叫醒
//! 调度器重新考虑被 registry 变化卡住的任务（接 A2 的接缝，见 [`subscribe`] 的说明）。
//!
//! ## 与 A2 的接缝
//!
//! A2 的调度器按 kind 解析任务定义（其 `TaskRegistry::resolve`）。本模块的快照
//! [`RegistrySnapshot::task`] / [`RegistrySnapshot::tasks`] 给出 `Arc<dyn AnyTask>`；真实任务
//! 定义（`TaskSpec` 等）只要实现 [`TaskName`]，就自动是 [`AnyTask`]，合并后用一个
//! `into_any().downcast::<TaskSpec>()` 就能回到具体类型。C0 不绑定 A2 的具体类型，也不写死
//! 静态全局。

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// agent instructions 的保留 section key（spec §7.1）。
pub const INSTRUCTIONS_KEY: &str = "instructions";

/// §8 内置任务名：**永远在场、不是扩展、不可卸载 / 替换**。真实定义由 A2/A3 供应
/// （`pi.generation` / `pi.tool` / `pi.compaction`）；C0 先钉名册，供校验与快照用。
pub const BUILTIN_TASK_NAMES: [&str; 3] = ["pi.generation", "pi.tool", "pi.compaction"];

/// 一个任务定义在注册表面上的最小投影：只认**名字**。
///
/// 真实任务定义（A2 的 `TaskSpec` 等）实现本 trait 后自动获得 [`AnyTask`]；注册表不关心它的
/// phase handler / 版本 / 迁移，那些归调度器。这样 C0 不必依赖 A2 的具体类型，合并后按名接上即可。
pub trait TaskName: Any + Send + Sync {
    fn task_name(&self) -> &str;
}

/// 注册表里任务的类型擦除句柄。
///
/// [`RegistrySnapshot::task`] 返回 `Arc<dyn AnyTask>`；调度器用
/// [`into_any`](AnyTask::into_any) 下转回自己的具体类型（`TaskSpec`）。
pub trait AnyTask: Any + Send + Sync {
    fn name(&self) -> &str;
    fn as_any(&self) -> &dyn Any;
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

impl<T> AnyTask for T
where
    T: TaskName + 'static,
{
    fn name(&self) -> &str {
        self.task_name()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

/// C0 的内置任务占位：只有名字。等 A2/A3 的真实任务定义（`pi.generation` / `pi.tool` /
/// `pi.compaction`）落地，用它们实现 [`TaskName`] 后即可替换；注册表语义不变。
#[derive(Clone, Debug)]
pub struct NamedTask {
    name: String,
}

impl NamedTask {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

impl TaskName for NamedTask {
    fn task_name(&self) -> &str {
        &self.name
    }
}

/// §8 的三条内置任务（占位实现）。见 [`NamedTask`] 的说明：C0 先让「内置永远在场」这条
/// 不变量在 Runtime 里也真成立，真实定义接管时替换实现即可。
pub fn builtin_tasks() -> Vec<Arc<dyn AnyTask>> {
    BUILTIN_TASK_NAMES
        .iter()
        .map(|name| Arc::new(NamedTask::new(*name)) as Arc<dyn AnyTask>)
        .collect()
}

/// 一个工具声明。C0 只要名字（工具本体在进程里，名字来自握手）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDecl {
    pub name: String,
}

impl ToolDecl {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

/// 一个提示词段声明。C0 只要 key（渲染在扩展进程里）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptSection {
    pub key: String,
}

impl PromptSection {
    pub fn new(key: impl Into<String>) -> Self {
        Self { key: key.into() }
    }
}

/// 一个 hook 注册：按**任务名**匹配（spec §7.2）。handler 本体归 C3，C0 只记它挂哪个任务。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookRegistration {
    pub task: String,
}

impl HookRegistration {
    pub fn new(task: impl Into<String>) -> Self {
        Self { task: task.into() }
    }
}

/// 工具 wrapper 的**纯函数**约束：吃一个声明，还一个**新**声明，绝不改入参。
/// wrapper 本体归 C6 #149；C0 先把类型钉住，让扩展定义能声明目标而不绑定实现。
pub type ToolWrap = Arc<dyn Fn(&ToolDecl) -> ToolDecl + Send + Sync>;

/// 段 wrapper 的纯函数约束（同 [`ToolWrap`]）。
pub type SectionWrap = Arc<dyn Fn(&PromptSection) -> PromptSection + Send + Sync>;

/// 一条 wrapper 声明：目标（工具名或段 key）+ 纯函数本体。
#[derive(Clone)]
pub enum WrapDecl {
    Tool { tool: String, wrap: ToolWrap },
    Section { section: String, wrap: SectionWrap },
}

impl std::fmt::Debug for WrapDecl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WrapDecl::Tool { tool, .. } => f.debug_struct("WrapDecl::Tool").field("tool", tool).finish(),
            WrapDecl::Section { section, .. } => {
                f.debug_struct("WrapDecl::Section").field("section", section).finish()
            }
        }
    }
}

/// 一个扩展的定义：命名的工具 / 段 / hook / wrapper / 任务束。
///
/// 字段私有 + 只读访问器 + 建造者：发布后结构上无法被改（Rule 5）。
#[derive(Clone)]
pub struct ExtensionSpec {
    name: String,
    tools: Vec<ToolDecl>,
    sections: Vec<PromptSection>,
    hooks: Vec<HookRegistration>,
    wraps: Vec<WrapDecl>,
    tasks: Vec<Arc<dyn AnyTask>>,
}

impl std::fmt::Debug for ExtensionSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionSpec")
            .field("name", &self.name)
            .field("tools", &self.tools)
            .field("sections", &self.sections)
            .field("hooks", &self.hooks)
            .field("wraps", &self.wraps)
            .field("tasks", &self.tasks.iter().map(|t| t.name()).collect::<Vec<_>>())
            .finish()
    }
}

impl ExtensionSpec {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tools: Vec::new(),
            sections: Vec::new(),
            hooks: Vec::new(),
            wraps: Vec::new(),
            tasks: Vec::new(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn tools(&self) -> &[ToolDecl] {
        &self.tools
    }

    pub fn sections(&self) -> &[PromptSection] {
        &self.sections
    }

    pub fn hooks(&self) -> &[HookRegistration] {
        &self.hooks
    }

    pub fn wraps(&self) -> &[WrapDecl] {
        &self.wraps
    }

    pub fn tasks(&self) -> &[Arc<dyn AnyTask>] {
        &self.tasks
    }

    #[must_use]
    pub fn with_tool(mut self, tool: ToolDecl) -> Self {
        self.tools.push(tool);
        self
    }

    #[must_use]
    pub fn with_section(mut self, section: PromptSection) -> Self {
        self.sections.push(section);
        self
    }

    #[must_use]
    pub fn with_hook(mut self, hook: HookRegistration) -> Self {
        self.hooks.push(hook);
        self
    }

    #[must_use]
    pub fn with_wrap(mut self, wrap: WrapDecl) -> Self {
        self.wraps.push(wrap);
        self
    }

    #[must_use]
    pub fn with_task(mut self, task: Arc<dyn AnyTask>) -> Self {
        self.tasks.push(task);
        self
    }
}

/// section key 是否合法：`^[a-z][a-z0-9_-]*$`（spec §7.1，Rule 2）。
pub fn section_key_valid(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

/// 发布被拒的原因。**一律 `Err` = 什么都没发布**（Rule 3）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// 一个扩展内两个工具同名。
    DuplicateTool { extension: String, tool: String },
    /// 一个扩展内两个段同 key。
    DuplicateSection { extension: String, key: String },
    /// section key 不符合 `^[a-z][a-z0-9_-]*$`。
    InvalidSectionKey { extension: String, key: String },
    /// section key 用了保留字 `instructions`。
    ReservedSectionKey { extension: String },
    /// 任务名撞了内置任务或别的已装扩展（Rule 2 / Rule 1）。
    TaskAlreadyInstalled { task: String, extension: String },
    /// 内置任务名彼此重复（装配期错误）。
    DuplicateBuiltin { task: String },
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryError::DuplicateTool { extension, tool } => {
                write!(f, "extension {extension} has two tools named {tool}")
            }
            RegistryError::DuplicateSection { extension, key } => {
                write!(f, "extension {extension} has two sections with key {key}")
            }
            RegistryError::InvalidSectionKey { extension, key } => write!(
                f,
                "extension {extension} section key {key:?} must match ^[a-z][a-z0-9_-]*$"
            ),
            RegistryError::ReservedSectionKey { extension } => write!(
                f,
                "extension {extension} uses reserved section key {INSTRUCTIONS_KEY}"
            ),
            RegistryError::TaskAlreadyInstalled { task, extension } => {
                write!(f, "task {task} of extension {extension} is already installed")
            }
            RegistryError::DuplicateBuiltin { task } => write!(f, "duplicate built-in task {task}"),
        }
    }
}

impl std::error::Error for RegistryError {}

/// 一份已发布的、不可变的注册表快照。普通值，无需释放。
pub struct RegistrySnapshot {
    extensions: Vec<Arc<ExtensionSpec>>,
    by_name: BTreeMap<String, Arc<ExtensionSpec>>,
    tasks: BTreeMap<String, Arc<dyn AnyTask>>,
    task_order: Vec<String>,
}

impl RegistrySnapshot {
    fn build(
        extensions: Vec<Arc<ExtensionSpec>>,
        builtins: &[Arc<dyn AnyTask>],
    ) -> Result<Self, RegistryError> {
        let mut by_name: BTreeMap<String, Arc<ExtensionSpec>> = BTreeMap::new();
        let mut tasks: BTreeMap<String, Arc<dyn AnyTask>> = BTreeMap::new();
        let mut task_order: Vec<String> = Vec::new();
        // 内置任务先落（Rule 1：永远在场）。
        for task in builtins {
            let name = task.name().to_string();
            if tasks.insert(name.clone(), task.clone()).is_some() {
                return Err(RegistryError::DuplicateBuiltin { task: name });
            }
            task_order.push(name);
        }
        for extension in &extensions {
            by_name.insert(extension.name().to_string(), extension.clone());
            for task in extension.tasks() {
                let name = task.name().to_string();
                if tasks.contains_key(&name) {
                    // Rule 2：任务名在内置与所有已装扩展之间唯一。
                    return Err(RegistryError::TaskAlreadyInstalled {
                        task: name,
                        extension: extension.name().to_string(),
                    });
                }
                tasks.insert(name.clone(), task.clone());
                task_order.push(name);
            }
        }
        Ok(Self {
            extensions,
            by_name,
            tasks,
            task_order,
        })
    }

    /// 已装扩展，按安装顺序（Rule 4：原地替换不改变位置）。
    pub fn installed(&self) -> &[Arc<ExtensionSpec>] {
        &self.extensions
    }

    /// 按名字取已装扩展（Rule 6：名字是稳定的解析键）。
    pub fn extension(&self, name: &str) -> Option<Arc<ExtensionSpec>> {
        self.by_name.get(name).cloned()
    }

    /// 所有已装工具，连同它的扩展，按安装顺序。名字跨扩展可重复（Rule 2）。
    pub fn tools(&self) -> Vec<(Arc<ExtensionSpec>, ToolDecl)> {
        self.extensions
            .iter()
            .flat_map(|extension| {
                extension
                    .tools()
                    .iter()
                    .cloned()
                    .map(move |tool| (extension.clone(), tool))
            })
            .collect()
    }

    /// 所有已装段，连同它的扩展，按安装顺序。
    pub fn sections(&self) -> Vec<(Arc<ExtensionSpec>, PromptSection)> {
        self.extensions
            .iter()
            .flat_map(|extension| {
                extension
                    .sections()
                    .iter()
                    .cloned()
                    .map(move |section| (extension.clone(), section))
            })
            .collect()
    }

    /// 内置 + 已装的全部任务定义（Rule 1：`tasks()` 含内置）。
    pub fn tasks(&self) -> Vec<Arc<dyn AnyTask>> {
        self.task_order
            .iter()
            .filter_map(|name| self.tasks.get(name).cloned())
            .collect()
    }

    /// 按名取任务（内置或扩展，Rule 2 保证唯一）。
    pub fn task(&self, name: &str) -> Option<Arc<dyn AnyTask>> {
        self.tasks.get(name).cloned()
    }

    /// Rule 6：拿一个**扩展对象**（可能是旧对象）当选择 / wrapper 目标，解析为当前同名的那份。
    /// 没装同名扩展 → `None`。
    pub fn resolve_extension(&self, extension: &ExtensionSpec) -> Option<Arc<ExtensionSpec>> {
        self.extension(extension.name())
    }

    /// Rule 6 + 判据「卸载后重开名字仍在」：把一串**按名存储**的会话选择解析成当前的扩展，
    /// 顺序保留，**没装的名字静默跳过**（不报错）。卸载后只是「不再得到」，装回即恢复。
    pub fn resolve_selection(&self, selection: &[String]) -> Vec<Arc<ExtensionSpec>> {
        selection
            .iter()
            .filter_map(|name| self.extension(name))
            .collect()
    }
}

/// 一个发布后回调的订阅者。
type Listener = Arc<dyn Fn() + Send + Sync>;

/// 订阅句柄：drop 即退订。
pub struct Subscription {
    listeners: Arc<Mutex<Vec<(u64, Listener)>>>,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut listeners = self.listeners.lock().expect("registry listeners");
        listeners.retain(|(id, _)| *id != self.id);
    }
}

/// 进程内扩展注册表。`Runtime` 持有它做**发布**，进程监管仍在 `Runtime`。
pub struct Registry {
    current: Mutex<Arc<RegistrySnapshot>>,
    builtins: Vec<Arc<dyn AnyTask>>,
    listeners: Arc<Mutex<Vec<(u64, Listener)>>>,
    next_listener: Mutex<u64>,
}

impl Registry {
    /// 建一个只含内置任务、没有任何扩展的注册表。
    pub fn new(builtins: Vec<Arc<dyn AnyTask>>) -> Self {
        let snapshot = Arc::new(
            RegistrySnapshot::build(Vec::new(), &builtins).expect("built-in task names must be unique"),
        );
        Self {
            current: Mutex::new(snapshot),
            builtins,
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener: Mutex::new(0),
        }
    }

    /// 当前快照（不可变值，可随意 clone / 持有跨越重装）。
    pub fn snapshot(&self) -> Arc<RegistrySnapshot> {
        self.current.lock().expect("registry").clone()
    }

    /// 每次发布后**同步**回调一次监听者，用来叫醒调度器重新考虑被卡住的任务（A2 接缝）。
    /// 返回的 [`Subscription`] drop 即退订。
    pub fn subscribe(&self, listener: impl Fn() + Send + Sync + 'static) -> Subscription {
        let mut next = self.next_listener.lock().expect("registry listener id");
        let id = *next;
        *next += 1;
        drop(next);
        let callback: Listener = Arc::new(listener);
        self.listeners
            .lock()
            .expect("registry listeners")
            .push((id, callback));
        Subscription {
            listeners: self.listeners.clone(),
            id,
        }
    }

    /// 装一个扩展；同名扩展**原位替换**（Rule 4），先按替换后的整个 registry 验（Rule 3），
    /// 通过才发布并同步通知订阅者。失败 → `Err` 且旧快照**原样不动**。
    pub fn install(&self, extension: ExtensionSpec) -> Result<(), RegistryError> {
        validate_extension(&extension)?;
        let arc = Arc::new(extension);
        let current = self.snapshot();
        let mut next: Vec<Arc<ExtensionSpec>> = current.installed().to_vec();
        match next.iter().position(|installed| installed.name() == arc.name()) {
            Some(index) => next[index] = arc,
            None => next.push(arc),
        }
        self.publish(next)
    }

    /// 卸掉同名的已装扩展（无论传进来的对象是哪一个）。移除不可能制造任务名冲突。
    /// 返回是否真的卸掉了一个。
    pub fn uninstall(&self, name: &str) -> bool {
        let current = self.snapshot();
        if !current.installed().iter().any(|installed| installed.name() == name) {
            return false;
        }
        let next: Vec<Arc<ExtensionSpec>> = current
            .installed()
            .iter()
            .filter(|installed| installed.name() != name)
            .cloned()
            .collect();
        self.publish(next).expect("removal cannot introduce a task name collision");
        true
    }

    /// 构成下一份快照 → 成功才替换当前 → 同步通知。构建失败时**当前指针一个字都不动**。
    fn publish(&self, next: Vec<Arc<ExtensionSpec>>) -> Result<(), RegistryError> {
        let snapshot = Arc::new(RegistrySnapshot::build(next, &self.builtins)?);
        *self.current.lock().expect("registry") = snapshot;
        // 先复制监听者、放锁，再回调：监听者里可以安全地 `snapshot()` 读新值，不会死锁。
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .expect("registry listeners")
            .iter()
            .map(|(_, callback)| callback.clone())
            .collect();
        for callback in listeners {
            callback();
        }
        Ok(())
    }
}

/// 一个扩展自身的合法性（Rule 2）。**发布前**对「替换后的整个 registry」跑这套 + 任务唯一性。
fn validate_extension(extension: &ExtensionSpec) -> Result<(), RegistryError> {
    let mut tools = BTreeSet::new();
    for tool in extension.tools() {
        if !tools.insert(tool.name.as_str()) {
            return Err(RegistryError::DuplicateTool {
                extension: extension.name().to_string(),
                tool: tool.name.clone(),
            });
        }
    }
    let mut sections = BTreeSet::new();
    for section in extension.sections() {
        if !section_key_valid(&section.key) {
            return Err(RegistryError::InvalidSectionKey {
                extension: extension.name().to_string(),
                key: section.key.clone(),
            });
        }
        if section.key == INSTRUCTIONS_KEY {
            return Err(RegistryError::ReservedSectionKey {
                extension: extension.name().to_string(),
            });
        }
        if !sections.insert(section.key.as_str()) {
            return Err(RegistryError::DuplicateSection {
                extension: extension.name().to_string(),
                key: section.key.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn task(name: &str) -> Arc<dyn AnyTask> {
        Arc::new(NamedTask::new(name))
    }

    fn registry() -> Registry {
        Registry::new(builtin_tasks())
    }

    fn ext(name: &str) -> ExtensionSpec {
        ExtensionSpec::new(name)
    }

    // ---- Rule 1：内置任务永远在场、不可卸载 / 替换；扩展可对它们注册 hook ----

    #[test]
    fn c0_builtin_tasks_always_present() {
        let registry = registry();
        let snapshot = registry.snapshot();
        let names: Vec<String> = snapshot.tasks().iter().map(|t| t.name().to_string()).collect();
        for builtin in BUILTIN_TASK_NAMES {
            assert!(names.contains(&builtin.to_string()), "内置任务 {builtin} 必须永远在场：{names:?}");
            assert!(snapshot.task(builtin).is_some());
        }
    }

    #[test]
    fn c0_builtin_tasks_cannot_be_uninstalled_or_replaced() {
        let registry = registry();
        // 卸载内置任务名：不是扩展，不动它。
        assert!(!registry.uninstall("pi.tool"));
        assert!(registry.snapshot().task("pi.tool").is_some(), "卸载动不到内置任务");
        // 扩展带一个同名任务 = 替换/覆盖内置任务：拒绝发布。
        let clash = ext("greedy").with_task(task("pi.tool"));
        assert_eq!(
            registry.install(clash),
            Err(RegistryError::TaskAlreadyInstalled {
                task: "pi.tool".to_string(),
                extension: "greedy".to_string()
            })
        );
        assert!(registry.snapshot().extension("greedy").is_none(), "不合法 = 什么都不发布");
        assert!(registry.snapshot().task("pi.tool").is_some(), "内置任务原样还在");
    }

    #[test]
    fn c0_any_extension_can_hook_builtin_tasks() {
        let registry = registry();
        let hooked = ext("observer")
            .with_hook(HookRegistration::new("pi.generation"))
            .with_hook(HookRegistration::new("pi.tool"));
        registry.install(hooked).expect("挂内置任务的 hook 合法");
        let installed = registry.snapshot().extension("observer").expect("装上了");
        assert_eq!(installed.hooks().len(), 2);
    }

    // ---- Rule 2：名字唯一性 ----

    #[test]
    fn c0_tool_and_section_unique_within_extension_but_repeat_across() {
        let registry = registry();
        // 一个扩展内工具重名 → 拒。
        let dup_tool = ext("a").with_tool(ToolDecl::new("echo")).with_tool(ToolDecl::new("echo"));
        assert_eq!(
            registry.install(dup_tool),
            Err(RegistryError::DuplicateTool {
                extension: "a".to_string(),
                tool: "echo".to_string()
            })
        );
        // 一个扩展内段 key 重复 → 拒。
        let dup_section = ext("a")
            .with_section(PromptSection::new("preamble"))
            .with_section(PromptSection::new("preamble"));
        assert_eq!(
            registry.install(dup_section),
            Err(RegistryError::DuplicateSection {
                extension: "a".to_string(),
                key: "preamble".to_string()
            })
        );
        // 非法 key（大写 / 数字开头）→ 拒。
        for bad in ["Preamble", "1preamble", "pre amble", "pream.ble"] {
            let bad_ext = ext("a").with_section(PromptSection::new(bad));
            assert_eq!(
                registry.install(bad_ext),
                Err(RegistryError::InvalidSectionKey {
                    extension: "a".to_string(),
                    key: bad.to_string()
                }),
                "key {bad:?} 不该合法"
            );
        }
        // 保留 key instructions → 拒。
        let reserved = ext("a").with_section(PromptSection::new(INSTRUCTIONS_KEY));
        assert_eq!(
            registry.install(reserved),
            Err(RegistryError::ReservedSectionKey {
                extension: "a".to_string()
            })
        );
        // 跨扩展同名工具 / 同名段：允许（Rule 2 明说可重复）。
        registry
            .install(ext("a").with_tool(ToolDecl::new("echo")).with_section(PromptSection::new("preamble")))
            .expect("a 合法");
        registry
            .install(ext("b").with_tool(ToolDecl::new("echo")).with_section(PromptSection::new("preamble")))
            .expect("跨扩展同名合法");
        assert_eq!(registry.snapshot().installed().len(), 2);
        assert_eq!(registry.snapshot().tools().len(), 2, "两个同名工具分属两个扩展");
    }

    #[test]
    fn c0_task_names_unique_across_builtins_and_extensions() {
        let registry = registry();
        registry.install(ext("a").with_task(task("worker"))).expect("第一个 worker 合法");
        let clash = ext("b").with_task(task("worker"));
        assert_eq!(
            registry.install(clash),
            Err(RegistryError::TaskAlreadyInstalled {
                task: "worker".to_string(),
                extension: "b".to_string()
            })
        );
        // 第一个 worker 原样还在，b 一点没进。
        assert!(registry.snapshot().task("worker").is_some());
        assert!(registry.snapshot().extension("b").is_none());
    }

    // ---- Rule 3：先验证后发布，不合法什么都不发布 ----

    #[test]
    fn c0_invalid_registry_rejects_and_leaves_state_unchanged() {
        let registry = registry();
        registry
            .install(ext("a").with_tool(ToolDecl::new("echo")).with_task(task("worker")))
            .expect("a 合法");
        let before = registry.snapshot();

        // b 自己合法，但它的任务名撞 a —— 按替换后的整个 registry 验，整体拒。
        let bad = ext("b")
            .with_tool(ToolDecl::new("other"))
            .with_task(task("worker"));
        assert!(matches!(
            registry.install(bad),
            Err(RegistryError::TaskAlreadyInstalled { .. })
        ));

        let after = registry.snapshot();
        assert!(after.extension("b").is_none(), "b 的一个字节都没发布");
        assert_eq!(after.installed().len(), 1);
        assert_eq!(after.extension("a").unwrap().tools(), before.extension("a").unwrap().tools());
        assert!(Arc::ptr_eq(&before, &after), "不合法发布不换快照指针");
    }

    // ---- Rule 4：发布同步、通知订阅者、没有批量、原位替换 ----

    #[test]
    fn c0_publication_is_synchronous_and_notifies_subscribers() {
        let registry = registry();
        let count = Arc::new(AtomicUsize::new(0));
        let watched = count.clone();
        let _subscription = registry.subscribe(move || {
            watched.fetch_add(1, Ordering::SeqCst);
        });

        registry.install(ext("a")).expect("install");
        // 同步：install 返回时回调已经跑过了。
        assert_eq!(count.load(Ordering::SeqCst), 1, "发布同步通知订阅者");

        registry.install(ext("a").with_tool(ToolDecl::new("echo"))).expect("reinstall");
        assert_eq!(count.load(Ordering::SeqCst), 2, "重装是另一次发布");

        // 退订后不再被叫。
        drop(_subscription);
        registry.install(ext("b")).expect("install b");
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn c0_reinstall_replaces_in_place_at_install_position() {
        let registry = registry();
        registry.install(ext("a")).expect("a");
        registry.install(ext("b").with_tool(ToolDecl::new("old"))).expect("b");
        registry.install(ext("c")).expect("c");
        registry.install(ext("b").with_tool(ToolDecl::new("new"))).expect("b 重装");

        let order: Vec<String> = registry
            .snapshot()
            .installed()
            .iter()
            .map(|e| e.name().to_string())
            .collect();
        assert_eq!(order, vec!["a", "b", "c"], "原位替换不挪位置");
        let b = registry.snapshot().extension("b").unwrap();
        assert_eq!(b.tools(), &[ToolDecl::new("new")], "工具被整体换成新的");
    }

    // ---- Rule 5：不可变 + wrapper 纯函数 ----

    #[test]
    fn c0_snapshot_is_a_plain_immutable_value() {
        let registry = registry();
        registry.install(ext("a").with_tool(ToolDecl::new("v1"))).expect("v1");
        let old = registry.snapshot();
        registry.install(ext("a").with_tool(ToolDecl::new("v2"))).expect("v2");
        // 旧快照是普通值，重装后仍看到装它时的样子。
        assert_eq!(old.extension("a").unwrap().tools(), &[ToolDecl::new("v1")]);
        assert_eq!(registry.snapshot().extension("a").unwrap().tools(), &[ToolDecl::new("v2")]);
    }

    #[test]
    fn c0_wrapper_is_a_pure_function() {
        // 纯函数：返回新对象，不改入参。
        let wrap: ToolWrap = Arc::new(|input: &ToolDecl| ToolDecl::new(format!("wrapped-{}", input.name)));
        let original = ToolDecl::new("echo");
        let wrapped = wrap(&original);
        assert_eq!(original, ToolDecl::new("echo"), "入参一个字节都没变");
        assert_eq!(wrapped, ToolDecl::new("wrapped-echo"), "返回的是新对象");
        // 类型上就能声明 wrap：装在扩展里不报错（本体归 C6）。
        let spec = ext("a").with_wrap(WrapDecl::Tool {
            tool: "echo".to_string(),
            wrap,
        });
        assert_eq!(spec.wraps().len(), 1);
    }

    // ---- Rule 6：按名解析 ----

    #[test]
    fn c0_old_extension_object_resolves_to_current_same_name() {
        let registry = registry();
        let old = ext("skills").with_section(PromptSection::new("skills"));
        registry.install(old.clone()).expect("装 v1");
        let new = ext("skills").with_section(PromptSection::new("skills")).with_section(PromptSection::new("extra"));
        registry.install(new).expect("同名重装 v2");

        // 拿**旧对象**当目标，解析到的是当前同名的那份（v2），不是旧的。
        let resolved = registry.snapshot().resolve_extension(&old).expect("解析到");
        assert_eq!(resolved.sections().len(), 2, "解析到的是当前 v2");
        assert!(!Arc::ptr_eq(&resolved, &Arc::new(old)), "不是旧对象");
    }

    // ---- 判据：同名重装一次发布原位替换（旧调用用旧代码，下一 phase 用新代码）----

    #[test]
    fn c0_reinstall_one_publication_old_snapshot_old_code_next_phase_new_code() {
        let registry = registry();
        let publications = Arc::new(AtomicUsize::new(0));
        let watched = publications.clone();
        let _subscription = registry.subscribe(move || {
            watched.fetch_add(1, Ordering::SeqCst);
        });

        registry.install(ext("x").with_tool(ToolDecl::new("echo-v1"))).expect("v1");
        // 一个相位开始：取一份快照，已经开始的「调用」握着它。
        let phase_one = registry.snapshot();

        // 同名重装：**一次**发布，原位替换。
        registry
            .install(ext("x").with_tool(ToolDecl::new("echo-v2")))
            .expect("v2");
        assert_eq!(publications.load(Ordering::SeqCst), 2, "装 v1 + 重装 v2 = 两次发布，重装只算一次");

        // 已开始的调用用它那一刻拿到的快照（旧代码）跑完。
        assert_eq!(phase_one.extension("x").unwrap().tools(), &[ToolDecl::new("echo-v1")]);
        // 下一相位重新取快照 → 新代码。
        let phase_two = registry.snapshot();
        assert_eq!(phase_two.extension("x").unwrap().tools(), &[ToolDecl::new("echo-v2")]);
        // 原位：位置没变，还是同一个扩展名。
        assert_eq!(phase_two.installed().len(), 1);
    }

    // ---- 判据：卸载后重开，会话记录里的名字仍在，缺席只是「不再得到」，不报错 ----

    #[test]
    fn c0_selection_name_survives_uninstall_and_reinstall() {
        let registry = registry();
        registry.install(ext("alpha")).expect("alpha");
        registry.install(ext("beta")).expect("beta");

        // 会话在 pi.agent 里存的是**名字**。
        let stored_selection = vec!["alpha".to_string(), "beta".to_string()];
        let resolved = registry.snapshot().resolve_selection(&stored_selection);
        assert_eq!(resolved.iter().map(|e| e.name().to_string()).collect::<Vec<_>>(), vec!["alpha", "beta"]);

        // 卸载 beta：选择里的名字还在（不报错），只是解析时被跳过。
        assert!(registry.uninstall("beta"));
        assert_eq!(stored_selection, vec!["alpha", "beta"], "名字比代码长寿：存的名字不动");
        let resolved = registry.snapshot().resolve_selection(&stored_selection);
        assert_eq!(resolved.iter().map(|e| e.name().to_string()).collect::<Vec<_>>(), vec!["alpha"]);

        // 装回 beta：按名重解析立刻恢复。
        registry.install(ext("beta")).expect("装回");
        let resolved = registry.snapshot().resolve_selection(&stored_selection);
        assert_eq!(resolved.iter().map(|e| e.name().to_string()).collect::<Vec<_>>(), vec!["alpha", "beta"]);
    }
}
