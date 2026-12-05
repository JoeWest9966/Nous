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
//!    **纯函数**（声明式 wrap：数据进、数据出，[`WrapDecl`] 不带可执行体，只带目标 + aspect
//!    枚举）。wrapper 的**解释**在宿主（#149 C6 已落：timing / argvPrefix / deny / 段前后缀）。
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

/// 谁可以调这个工具（spec §7.3 `callers`）：模型，或别的工具（`executeTool()`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Caller {
    /// 模型发起的调用（请求里提供的工具表）。
    Model,
    /// 工具内部发起的嵌套调用（`executeTool()`）。
    Tools,
}

impl Caller {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Tools => "tools",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "model" => Some(Self::Model),
            "tools" => Some(Self::Tools),
            _ => None,
        }
    }
}

impl std::fmt::Display for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个工具的「谁能调它」集合（spec §7.3）。
///
/// 上游把「不写」与「空数组」分开：不写 = 两者都行（默认），写 `["model"]` = 只有模型，
/// 写 `[]` 则**谁都不能调**。所以内部用 `Option<Vec<Caller>>`，`None` 才是缺省。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Callers(Option<Vec<Caller>>);

impl Callers {
    /// 缺省：模型与工具都能调。
    pub fn both() -> Self {
        Self(None)
    }

    pub fn model_only() -> Self {
        Self(Some(vec![Caller::Model]))
    }

    pub fn tools_only() -> Self {
        Self(Some(vec![Caller::Tools]))
    }

    pub fn from_list(list: impl IntoIterator<Item = Caller>) -> Self {
        Self(Some(list.into_iter().collect()))
    }

    /// 从声明面（`nous.json` / 扩展握手）的名字串解析。未知名字 = 错（声明面 fail-fast，
    /// 与「协议是哑的」不冲突：这是本地配置）。
    pub fn parse_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        let mut out = Vec::new();
        for name in names {
            let caller = Caller::parse(name)
                .ok_or_else(|| format!("unknown tool caller {name:?}: only `model` and `tools`"))?;
            if !out.contains(&caller) {
                out.push(caller);
            }
        }
        Ok(Self(Some(out)))
    }

    /// 从 JSON 解析：缺席 = 缺省（两者都行）；数组原样解析。
    pub fn parse(value: Option<&serde_json::Value>) -> Result<Self, String> {
        let Some(value) = value else {
            return Ok(Self::both());
        };
        let Some(items) = value.as_array() else {
            return Err(format!("tool callers must be an array, got {value}"));
        };
        let mut names = Vec::with_capacity(items.len());
        for item in items {
            let name = item
                .as_str()
                .ok_or_else(|| format!("tool caller is not a string: {item}"))?;
            names.push(name);
        }
        Self::parse_names(names)
    }

    /// 这个调用者能不能调它。
    pub fn allows(&self, caller: Caller) -> bool {
        match &self.0 {
            None => true,
            Some(list) => list.contains(&caller),
        }
    }

    /// 声明面的 JSON：缺省（两者都行）写成 `null`，由调用方决定省不省这个键。
    pub fn as_json(&self) -> serde_json::Value {
        match &self.0 {
            None => serde_json::Value::Null,
            Some(list) => serde_json::Value::Array(
                list.iter()
                    .map(|caller| serde_json::Value::String(caller.as_str().to_string()))
                    .collect(),
            ),
        }
    }
}

/// 一个工具声明。C0 只要名字（工具本体在进程里，名字来自握手）；B4 #141 加上应用元数据面：
/// `callers`（谁能调）与 `deferred`（装载前不给模型）。**这些都不进转录** —— 模型只看见
/// pi-ai `Tool` 的字段（`toToolDeclaration`）。
///
/// #161 阶段 4（p4a）：Code Mode 的声明段与发现面需要**结构化**的工具面，于是补上
/// `description` / `namespace` / `structured` / `hidden` / `input_schema`。它们同样只是
/// 应用元数据：宿主拿它渲染 TypeScript declarations、分组与 hidden 排除；模型面不变。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolDecl {
    pub name: String,
    pub callers: Callers,
    pub deferred: bool,
    /// 重放策略（#160 A，spec §7.3 `ToolRegistration.replay`）：`safe` = 崩溃后可重跑
    /// （副作用靠幂等键去重）；`unsafe` = 绝不重跑，恢复时记 `interrupted`。缺省 unsafe。
    pub replay: crate::tasks::effect::Replay,
    /// 一句话描述（`Tool.description`；声明段与 `describeTool()` 的正文）。
    pub description: Option<String>,
    /// 工具自报的 namespace（同一个扩展/模块的一组工具；上游 `Extension.namespace`）。
    pub namespace: Option<String>,
    /// 声明了 `structuredOutputSchema`：脚本调用在错误结果带值时也拿到 `structuredOutput`
    /// （票 §4.9 / PROTOCOL §9）。本仓的 `pi_ai::Tool` 还没有输出 schema 字段，这里先记布尔。
    pub structured: bool,
    /// 内部工具（`models.*` 这类由 Code Mode 自己发起的调用）：不进 `tools` / `ALL_TOOLS` /
    /// 搜索面，也不在声明段里列出（票 §4.9「隐藏声明」）。
    pub hidden: bool,
    /// 参数 schema（`Tool.parameters` 的原样值；声明段渲染 TS 签名用）。
    pub input_schema: Option<serde_json::Value>,
}

impl ToolDecl {
    /// 缺省声明：两者都能调、不延后、replay=unsafe、无描述/namespace、非结构化、非隐藏。
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            callers: Callers::both(),
            deferred: false,
            replay: crate::tasks::effect::Replay::Unsafe,
            description: None,
            namespace: None,
            structured: false,
            hidden: false,
            input_schema: None,
        }
    }

    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    #[must_use]
    pub fn with_structured(mut self, structured: bool) -> Self {
        self.structured = structured;
        self
    }

    #[must_use]
    pub fn with_hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }

    #[must_use]
    pub fn with_input_schema(mut self, schema: serde_json::Value) -> Self {
        self.input_schema = Some(schema);
        self
    }

    /// 声明段里的**脚本名**：非法标识符字符换成 `_`（PROTOCOL §6 的 `tools.<jsName>`）。
    /// 单点在这里算，宿主与驱动方各自再算一份就会漂移。
    pub fn js_name(&self) -> String {
        to_script_identifier(&self.name)
    }

    /// 声明重放策略（`safe` 工具崩溃后由任务机器重跑，副作用自己用幂等键去重）。
    #[must_use]
    pub fn with_replay(mut self, replay: crate::tasks::effect::Replay) -> Self {
        self.replay = replay;
        self
    }

    #[must_use]
    pub fn with_callers(mut self, callers: Callers) -> Self {
        self.callers = callers;
        self
    }

    #[must_use]
    pub fn with_deferred(mut self, deferred: bool) -> Self {
        self.deferred = deferred;
        self
    }

    /// 模型能不能调它（`tools` 表的一半）。
    pub fn model_callable(&self) -> bool {
        self.callers.allows(Caller::Model)
    }

    /// 别的工具能不能调它（`callable` 表的一半）。
    pub fn tools_callable(&self) -> bool {
        self.callers.allows(Caller::Tools)
    }
}

/// 工具名 → 脚本里的标识符（非法字符换成 `_`；空名给 `_`）。与宿主
/// `prototype/codemode/host/tools.mjs` 的 `toCodemodeIdentifier` 同一个规则：
/// `mcp__docs__search` 不变，`my-tool` → `my_tool`。
///
/// 为什么要在 Rust 侧也算：发下去的声明数据得自己带 `jsName`（宿主渲染 TS 签名用），
/// 两边各自算一份迟早漂移（PROTOCOL §6：`fn` 始终是**原名**，`tools.<jsName>` 才是脚本名）。
pub fn to_script_identifier(name: &str) -> String {
    fn ident_start(c: char) -> bool {
        c.is_ascii_alphabetic() || c == '_' || c == '$'
    }
    fn ident_char(c: char) -> bool {
        ident_start(c) || c.is_ascii_digit()
    }
    let mut out = String::new();
    for ch in name.chars() {
        let valid = if out.is_empty() {
            ident_start(ch)
        } else {
            ident_char(ch)
        };
        out.push(if valid { ch } else { '_' });
    }
    if out.is_empty() {
        out.push('_');
    }
    out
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
///
/// #159 进程外 hook 帧：扩展在清单里声明提供哪些 hook（九个名字之一），注册表按它路由
/// —— **未声明的 hook 不被调用**（不静默忽略）。`hook` 为空表示「该任务的全部 hook」
/// （内置注册 / 判据里的旧形状），非空时必须是 [`hook_names`] 里的一个。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookRegistration {
    pub task: String,
    pub hook: String,
}

/// 九个 hook 的声明名（spec §7.2 Hooks 表；单一来源，SDK 镜像这份由跨 crate 判据钉住）。
pub const HOOK_NAMES: [&str; 9] = [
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

/// 九个 hook 名（规范序；SDK 镜像由跨 crate 判据比对逐字一致）。
pub fn hook_names() -> Vec<&'static str> {
    HOOK_NAMES.to_vec()
}

impl HookRegistration {
    pub fn new(task: impl Into<String>) -> Self {
        Self {
            task: task.into(),
            hook: String::new(),
        }
    }

    /// 注册某一个具体的 hook（扩展清单声明的九个名字之一）。
    pub fn for_hook(task: impl Into<String>, hook: impl Into<String>) -> Self {
        Self {
            task: task.into(),
            hook: hook.into(),
        }
    }
}

/// 工具 wrap 的 aspect（#149 C6 声明式 wrap）。本体由宿主按枚举实现，进程外扩展不执行代码。
///
/// **名字 ↔ 枚举的权威在这里**：`declared_names` / `from_decl` / `as_str` 是清单声明与
/// 宿主解释的唯一交汇点（ExtendSDK 的作者面镜像那份由 `library-extend` 的跨 crate 判据
/// 钉住两边一致）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolAspect {
    /// 计时：宿主量出这次调用的耗时，写进结果的 `durationMs`。
    Timing,
    /// 参数前缀改写：前缀接到 args 第一个字符串字段值前（bash 的 `command` 就是它）。
    ArgvPrefix(String),
    /// 拒绝：宿主直接拒掉这次调用，不进扩展进程。理由文本来自清单（可省，有默认）。
    Deny(String),
}

impl ToolAspect {
    /// 声明名（`timing` / `argvPrefix` / `deny`）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Timing => "timing",
            Self::ArgvPrefix(_) => "argvPrefix",
            Self::Deny(_) => "deny",
        }
    }

    /// 合法声明名清单（单一来源）。
    pub fn declared_names() -> &'static [&'static str] {
        &["timing", "argvPrefix", "deny"]
    }

    /// 声明名 → 枚举。未知名 → `None`（调用方拒载，不静默忽略）。
    /// `text` 是清单里的数据：argvPrefix 的前缀 / deny 的理由；deny 可省（用默认）。
    pub fn from_decl(name: &str, text: Option<&str>) -> Option<Self> {
        match name {
            "timing" => Some(Self::Timing),
            "argvPrefix" => Some(Self::ArgvPrefix(text.map(str::to_string).unwrap_or_default())),
            "deny" => Some(Self::Deny(text.map(str::to_string).unwrap_or_else(|| {
                DENY_DEFAULT_REASON.to_string()
            }))),
            _ => None,
        }
    }
}

/// deny 无理由文本时的默认（单一来源；清单侧可省）。
pub const DENY_DEFAULT_REASON: &str = "declined by wrap";

/// 段 wrap 的 aspect：渲染输出的文本后处理（宿主侧）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionAspect {
    Prefix(String),
    Suffix(String),
}

impl SectionAspect {
    /// 声明名（`prefix` / `suffix`）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Prefix(_) => "prefix",
            Self::Suffix(_) => "suffix",
        }
    }

    /// 合法声明名清单（单一来源）。
    pub fn declared_names() -> &'static [&'static str] {
        &["prefix", "suffix"]
    }

    /// 声明名 → 枚举。未知名 → `None`。
    pub fn from_decl(name: &str, text: Option<&str>) -> Option<Self> {
        match name {
            "prefix" => Some(Self::Prefix(text.map(str::to_string).unwrap_or_default())),
            "suffix" => Some(Self::Suffix(text.map(str::to_string).unwrap_or_default())),
            _ => None,
        }
    }
}

/// 一条 wrapper 声明：目标（工具名或段 key）+ aspect 枚举。纯数据，无可执行体。
#[derive(Clone)]
pub enum WrapDecl {
    Tool { tool: String, aspect: ToolAspect },
    Section { section: String, aspect: SectionAspect },
}

impl WrapDecl {
    /// 目标名（工具名或段 key）。
    pub fn target(&self) -> &str {
        match self {
            WrapDecl::Tool { tool, .. } => tool,
            WrapDecl::Section { section, .. } => section,
        }
    }
}

impl std::fmt::Debug for WrapDecl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WrapDecl::Tool { tool, aspect } => f
                .debug_struct("WrapDecl::Tool")
                .field("tool", tool)
                .field("aspect", aspect)
                .finish(),
            WrapDecl::Section { section, aspect } => f
                .debug_struct("WrapDecl::Section")
                .field("section", section)
                .field("aspect", aspect)
                .finish(),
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
    /// #159：hook 声明名不在九个里（未声明的 hook 不得被路由，未知名字直接拒）。
    InvalidHookName { extension: String, hook: String },
    /// #159：同一 (task, hook) 重复声明。
    DuplicateHook { extension: String, task: String, hook: String },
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
            RegistryError::InvalidHookName { extension, hook } => write!(
                f,
                "hook {hook:?} of extension {extension} is not one of the nine hook names"
            ),
            RegistryError::DuplicateHook { extension, task, hook } => write!(
                f,
                "extension {extension} registers hook {hook:?} of task {task} twice"
            ),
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

    /// 选中的扩展按选中序解析出**已启用的工具声明**（spec §7.1 + §7.3）：同名后者替换前者，
    /// 位置留在**首次出现**处（上游 `composed.set` 的 Map 语义 —— 替换不挪位置）。
    ///
    /// 这是 `agent.tools` / `agent.callable` 的输入面：`callers` / `deferred` 随声明走，
    /// 所以「谁被启用」在解析前是确定的，与模型看见什么（`modelTools`）分开。
    pub fn tool_declarations(&self, selection: &[String]) -> Vec<ToolDecl> {
        let selected = self.resolve_selection(selection);
        let mut order: Vec<String> = Vec::new();
        let mut by_name: BTreeMap<String, ToolDecl> = BTreeMap::new();
        for extension in &selected {
            for tool in extension.tools() {
                if !by_name.contains_key(&tool.name) {
                    order.push(tool.name.clone());
                }
                by_name.insert(tool.name.clone(), tool.clone());
            }
        }
        order
            .into_iter()
            .filter_map(|name| by_name.remove(&name))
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

    /// spec §7.1 的工具解析（#149 C6）：**选中的扩展**按序 → 同名后者胜（替换在原位）→
    /// 每个选中扩展的 tool wrap 按**扩展序 → 声明序**装饰胜出的那个。
    /// 没选中任何提供该工具的扩展 → `None`（工具不出现）；**wrapper 找不到目标时什么都不做**
    /// （Timing 可以被选中而那里没有 bash）。
    pub fn resolve_tool(&self, selection: &[String], name: &str) -> Option<ResolvedTool> {
        let selected = self.resolve_selection(selection);
        let mut winner: Option<(&Arc<ExtensionSpec>, &ToolDecl)> = None;
        for extension in &selected {
            for tool in extension.tools() {
                if tool.name == name {
                    // 后选中的同名工具替换先选中的（Rule 2 允许跨扩展重名）。
                    winner = Some((extension, tool));
                }
            }
        }
        let (extension, tool) = winner?;
        let mut wraps = Vec::new();
        for extension in &selected {
            for wrap in extension.wraps() {
                if let WrapDecl::Tool { tool: target, .. } = wrap {
                    if target == name {
                        wraps.push(wrap.clone());
                    }
                }
            }
        }
        Some(ResolvedTool {
            extension: extension.clone(),
            tool: tool.clone(),
            wraps,
        })
    }

    /// spec §7.1 的段解析（#149 C6）：同 [`resolve_tool`] 的规则，目标是段 key。
    pub fn resolve_section(&self, selection: &[String], key: &str) -> Option<ResolvedSection> {
        let selected = self.resolve_selection(selection);
        let mut winner: Option<(&Arc<ExtensionSpec>, &PromptSection)> = None;
        for extension in &selected {
            for section in extension.sections() {
                if section.key == key {
                    winner = Some((extension, section));
                }
            }
        }
        let (extension, section) = winner?;
        let mut wraps = Vec::new();
        for extension in &selected {
            for wrap in extension.wraps() {
                if let WrapDecl::Section { section: target, .. } = wrap {
                    if target == key {
                        wraps.push(wrap.clone());
                    }
                }
            }
        }
        Some(ResolvedSection {
            extension: extension.clone(),
            section: section.clone(),
            wraps,
        })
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

/// 一次工具解析的结果：胜出声明 + 按序适用的 wrap（#149 C6）。纯值。
#[derive(Clone, Debug)]
pub struct ResolvedTool {
    /// 提供胜出的那个工具的扩展。
    pub extension: Arc<ExtensionSpec>,
    pub tool: ToolDecl,
    /// 按扩展序 → 声明序排列的、适用于该工具的 wrap。
    pub wraps: Vec<WrapDecl>,
}

/// 只收 wrap、不判胜负（#149 C6 运行时的应用入口）：工具束的真值在调用方（握手不广播
/// 工具名，运行时按调用方给的扩展名路由），wrap 声明在注册表里 —— 选中扩展里针对
/// 该工具名的 wrap 按选中序 → 声明序收出来，连**声明它的扩展名**一起（诊断要能指名）。
pub fn tool_wraps(
    registry: &RegistrySnapshot,
    selection: &[String],
    name: &str,
) -> Vec<(String, WrapDecl)> {
    let selected = registry.resolve_selection(selection);
    selected
        .iter()
        .flat_map(|extension| {
            extension
                .wraps()
                .iter()
                .map(move |wrap| (extension.name().to_string(), wrap.clone()))
        })
        .filter(|(_, wrap)| matches!(wrap, WrapDecl::Tool { tool, .. } if tool == name))
        .collect()
}

/// 一次段解析的结果（同 [`ResolvedTool`]，目标是段 key）。
#[derive(Clone, Debug)]
pub struct ResolvedSection {
    /// 提供胜出段的扩展。
    pub extension: Arc<ExtensionSpec>,
    pub section: PromptSection,
    /// 按扩展序 → 声明序排列的、适用于该段的 wrap。
    pub wraps: Vec<WrapDecl>,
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
    // #159：hook 声明名必须是九个之一（空 = 该任务全部 hook，旧形状）；同一 (task, hook)
    // 重复 = duplicate。未知名字在这里拒，**不静默忽略**。
    let mut seen_hooks = BTreeSet::new();
    for registration in extension.hooks() {
        if !registration.hook.is_empty() && !HOOK_NAMES.contains(&registration.hook.as_str()) {
            return Err(RegistryError::InvalidHookName {
                extension: extension.name().to_string(),
                hook: registration.hook.clone(),
            });
        }
        if !seen_hooks.insert((registration.task.clone(), registration.hook.clone())) {
            return Err(RegistryError::DuplicateHook {
                extension: extension.name().to_string(),
                task: registration.task.clone(),
                hook: registration.hook.clone(),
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

    // ---- #161 阶段 4：ToolDecl 的结构化声明面（codemode 的 TS 声明 / 发现面用） ----

    #[test]
    fn c161_p4a_tool_decl_defaults_are_plain_and_builders_pin_every_field() {
        let plain = ToolDecl::new("read");
        assert_eq!(plain.description, None);
        assert_eq!(plain.namespace, None);
        assert!(!plain.structured);
        assert!(!plain.hidden);
        assert_eq!(plain.input_schema, None);
        assert_eq!(plain.js_name(), "read");

        let rich = ToolDecl::new("my-tool")
            .with_description("reads a file")
            .with_namespace("fs")
            .with_structured(true)
            .with_hidden(true)
            .with_input_schema(serde_json::json!({ "type": "object" }));
        assert_eq!(rich.description.as_deref(), Some("reads a file"));
        assert_eq!(rich.namespace.as_deref(), Some("fs"));
        assert!(rich.structured);
        assert!(rich.hidden);
        assert_eq!(
            rich.input_schema,
            Some(serde_json::json!({ "type": "object" }))
        );
        // `fn` 上报原名，脚本名把非法标识符字符换成 `_`（与宿主 toCodemodeIdentifier 同规则）。
        assert_eq!(rich.name, "my-tool");
        assert_eq!(rich.js_name(), "my_tool");
        assert_eq!(to_script_identifier("mcp__docs__search"), "mcp__docs__search");
        assert_eq!(to_script_identifier("1st"), "_st");
        assert_eq!(to_script_identifier(""), "_");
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
        // 声明式 wrap（#149 C6）：WrapDecl 是纯数据 —— 目标 + aspect 枚举，无可执行体；
        // 解析产出新结构，不改任何入参。
        let provider = ext("tool").with_tool(ToolDecl::new("echo"));
        let wrapper = ext("timing").with_wrap(WrapDecl::Tool {
            tool: "echo".to_string(),
            aspect: ToolAspect::Timing,
        });
        let registry = registry();
        registry.install(provider).expect("tool");
        registry.install(wrapper).expect("timing");

        let resolved = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "timing".to_string()], "echo")
            .expect("echo");
        // 解析不改注册表：扩展 spec 原样；两次解析结果相等。
        assert_eq!(registry.snapshot().extension("timing").unwrap().tools(), &[]);
        let again = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "timing".to_string()], "echo")
            .expect("echo");
        assert_eq!(resolved.extension.name(), "tool", "wrap 装饰的是胜出的那个");
        assert_eq!(resolved.tool, ToolDecl::new("echo"));
        assert_eq!(resolved.wraps.len(), 1, "timing 的 wrap 适用");
        assert_eq!(format!("{:?}", resolved.wraps), format!("{:?}", again.wraps), "纯函数：同输入同输出");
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
    // ---- #149 C6：声明式 wrap 的解析（spec §7.1 官方三条）----

    fn provider(name: &str) -> ExtensionSpec {
        ext(name).with_tool(ToolDecl::new("echo"))
    }

    /// 判据：同名工具跨扩展**后者胜出**（spec §7.1「a later same-name tool replaces an
    /// earlier one in place」）。胜负由选中顺序定，不是安装顺序。
    #[test]
    fn c6_same_name_tool_later_extension_wins() {
        let registry = registry();
        registry.install(provider("alpha")).expect("alpha");
        registry.install(provider("beta")).expect("beta");

        let winner = |selection: Vec<&str>| {
            registry
                .snapshot()
                .resolve_tool(&selection.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "echo")
                .expect("echo")
                .extension
                .name()
                .to_string()
        };
        assert_eq!(winner(vec!["alpha", "beta"]), "beta", "后选中的胜出");
        assert_eq!(winner(vec!["beta", "alpha"]), "alpha", "选中顺序定胜负");
        assert_eq!(winner(vec!["alpha"]), "alpha", "只选一个就是它");
        // 都没选中 → 不提供。
        assert!(registry
            .snapshot()
            .resolve_tool(&["gamma".to_string()], "echo")
            .is_none());
    }

    /// 判据：声明 timing 的扩展给**胜出的那个**加计时；wrap 按选中扩展序 → 声明序应用。
    #[test]
    fn c6_timing_wrap_decorates_winner_in_order() {
        let registry = registry();
        registry.install(provider("tool")).expect("tool");
        registry.install(ext("timing").with_wrap(WrapDecl::Tool {
            tool: "echo".to_string(),
            aspect: ToolAspect::Timing,
        }))
        .expect("timing");
        registry.install(ext("venv").with_wrap(WrapDecl::Tool {
            tool: "echo".to_string(),
            aspect: ToolAspect::ArgvPrefix("source .venv/bin/activate".to_string()),
        }))
        .expect("venv");

        let resolved = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "timing".to_string(), "venv".to_string()], "echo")
            .expect("echo");
        assert_eq!(resolved.extension.name(), "tool", "wrap 装饰胜出的那个");
        let aspects: Vec<String> = resolved
            .wraps
            .iter()
            .map(|wrap| format!("{:?}", wrap))
            .collect();
        assert_eq!(
            aspects,
            vec![
                "WrapDecl::Tool { tool: \"echo\", aspect: Timing }".to_string(),
                "WrapDecl::Tool { tool: \"echo\", aspect: ArgvPrefix(\"source .venv/bin/activate\") }".to_string(),
            ],
            "按选中扩展序应用：timing 在前"
        );

        // 选中顺序反过来 → wrap 顺序跟着反过来（官方第一条：按选中扩展顺序应用）。
        let resolved = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "venv".to_string(), "timing".to_string()], "echo")
            .expect("echo");
        let aspects: Vec<String> = resolved
            .wraps
            .iter()
            .map(|wrap| format!("{:?}", wrap))
            .collect();
        assert_eq!(
            aspects[0],
            "WrapDecl::Tool { tool: \"echo\", aspect: ArgvPrefix(\"source .venv/bin/activate\") }".to_string(),
            "venv 先选中 → argvPrefix 在前"
        );
    }

    /// 判据：声明 deny 的扩展**只在其被选中的会话生效** —— 装上了但没选中，wrap 不适用。
    #[test]
    fn c6_deny_wrap_only_applies_when_selected() {
        let registry = registry();
        registry.install(provider("tool")).expect("tool");
        registry.install(ext("guard").with_wrap(WrapDecl::Tool {
            tool: "echo".to_string(),
            aspect: ToolAspect::Deny("needs approval".to_string()),
        }))
        .expect("guard");

        // 没选中 guard：deny 不适用，echo 可用。
        let resolved = registry
            .snapshot()
            .resolve_tool(&["tool".to_string()], "echo")
            .expect("echo");
        assert!(resolved.wraps.is_empty(), "没选中的扩展的 wrap 不生效");

        // 选中 guard：deny 适用（宿主据此拒掉调用）。
        let resolved = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "guard".to_string()], "echo")
            .expect("echo");
        assert_eq!(resolved.wraps.len(), 1);
        assert!(matches!(resolved.wraps[0], WrapDecl::Tool { aspect: ToolAspect::Deny(_), .. }));

        // guard 被卸载：选择里的名字仍在，但按名解析时跳过 → deny 不再生效。
        assert!(registry.uninstall("guard"));
        let resolved = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "guard".to_string()], "echo")
            .expect("echo");
        assert!(resolved.wraps.is_empty(), "卸载 = 不再得到");
    }

    /// spec §7.1：wrapper 找不到目标时什么都不做（工具不出现，不报错）。
    /// Timing 可以被选中而那里没有 bash。
    #[test]
    fn c6_wrapper_finding_no_target_does_nothing() {
        let registry = registry();
        registry.install(ext("timing").with_wrap(WrapDecl::Tool {
            tool: "bash".to_string(),
            aspect: ToolAspect::Timing,
        }))
        .expect("timing");

        // 没人提供 bash → bash 不出现，timing 的 wrap 不产生任何效果。
        assert!(registry
            .snapshot()
            .resolve_tool(&["timing".to_string()], "bash")
            .is_none());
        // echo 也没人提供。
        assert!(registry
            .snapshot()
            .resolve_tool(&["timing".to_string()], "echo")
            .is_none());
    }

    /// wrapSection 同理：段 key 命中即装饰胜出的那个；按选中扩展序应用。
    #[test]
    fn c6_section_wrap_decorates_winner_in_order() {
        let registry = registry();
        registry.install(ext("base").with_section(PromptSection::new("preamble"))).expect("base");
        registry.install(ext("decor").with_wrap(WrapDecl::Section {
            section: "preamble".to_string(),
            aspect: SectionAspect::Prefix("[ROLE] ".to_string()),
        }))
        .expect("decor");
        registry.install(ext("decor2").with_wrap(WrapDecl::Section {
            section: "preamble".to_string(),
            aspect: SectionAspect::Suffix(" [/ROLE]".to_string()),
        }))
        .expect("decor2");

        let resolved = registry
            .snapshot()
            .resolve_section(&["base".to_string(), "decor".to_string(), "decor2".to_string()], "preamble")
            .expect("preamble");
        assert_eq!(resolved.extension.name(), "base", "装饰胜出的段");
        assert_eq!(resolved.section, PromptSection::new("preamble"));
        assert_eq!(resolved.wraps.len(), 2, "prefix 在前 suffix 在后（选中序）");

        // 段 key 没命中 → 不提供。
        assert!(registry
            .snapshot()
            .resolve_section(&["base".to_string()], "missing")
            .is_none());
    }

    /// wrap 是纯数据：解析不排序、不去重、不改注册表 —— 重装 wraps 的扩展后，
    /// 旧解析结果仍是旧值（快照是普通值，Rule 5）。
    #[test]
    fn c6_wrap_declarations_are_immutable_data() {
        let registry = registry();
        registry.install(provider("tool")).expect("tool");
        registry.install(ext("timing").with_wrap(WrapDecl::Tool {
            tool: "echo".to_string(),
            aspect: ToolAspect::Timing,
        }))
        .expect("timing");
        let before = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "timing".to_string()], "echo")
            .expect("echo");

        // 重装 timing（多一条 wrap）：旧解析结果原样（不可变），新解析看到两条。
        registry
            .install(ext("timing").with_wrap(WrapDecl::Tool {
                tool: "echo".to_string(),
                aspect: ToolAspect::Timing,
            })
            .with_wrap(WrapDecl::Tool {
                tool: "echo".to_string(),
                aspect: ToolAspect::Deny("declined".to_string()),
            }))
            .expect("reinstall");
        assert_eq!(before.wraps.len(), 1, "旧解析结果不受重装影响");
        let after = registry
            .snapshot()
            .resolve_tool(&["tool".to_string(), "timing".to_string()], "echo")
            .expect("echo");
        assert_eq!(after.wraps.len(), 2, "新解析看到重装后的声明");
    }
}
