//! 扩展监管：把 spec ch1–ch9 的应用层那一半落成一个可以真起进程的运行时。
//!
//! 这不是一份"接口草稿"：每一项能力都对应附录 A 里至少一条判据，且判据只读这里产生的
//! 观测（pid / fd / environ / 帧 / 提交）。所以这里**不打印期望值**，只产生事实。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nous_ext_sdk::content::Handles;
use nous_ext_sdk::frame::PROTOCOL;
use nous_ext_sdk::manifest::Manifest;
use pi_durable::harness::clock::Clock;
use pi_durable::harness::registry::{
    builtin_tasks, ExtensionSpec, HookRegistration, PromptSection, Registry, SectionAspect,
    ToolAspect, ToolDecl, WrapDecl,
};
use pi_durable::tasks::generation_hooks::GenerationHookRegistry;
use pi_durable::tasks::hooks::ToolHookRegistry;
use serde_json::{json, Value};

use crate::audit::{Audit, AuditEvent, ExtensionState, Provenance, ToolReceipt};
use crate::clock::SystemClock;
use crate::config::RuntimeConfig;
use crate::error::{ExtError, ExtResult, FailureClass};
use crate::handle;
use crate::hooks::{self, HookAsk};
use crate::manifest::{self, Artifact, LoadedManifest};
use crate::nameplate::Nameplates;
use crate::spawn::{ProcExt, SpawnSpec};
use crate::state::{Diagnostics, ExtState};

/// 一次状态转换的推送（熔断必须推到客户端，spec 4.3）。
#[derive(Debug, Clone)]
pub struct StateCommit {
    pub conversation: i64,
    pub entry_id: i64,
    pub commit_seq: i64,
    pub name: String,
    pub event: AuditEvent,
    pub state: String,
}

/// 推送钩子：拿到一条已落库的 `pi.extension` 提交。
pub type PushHook = Arc<dyn Fn(&StateCommit) + Send + Sync>;

/// 一个已装载的扩展。
pub struct Extension {
    pub loaded: LoadedManifest,
    pub artifact: Artifact,
    pub process: Option<Arc<ProcExt>>,
    pub state: ExtState,
    /// 装载时代读的内容。
    pub content: Handles,
    pub nameplates: Vec<String>,
    pub crash_count: u32,
    /// 装载的版本（重载后变）。
    pub version: String,
    /// 扩展自报的状态 schema 版本（C2 #145；来自握手回复的 `stateVersion`）。
    pub state_version: u32,
    /// #159：清单声明的 hook（路由依据）与握手自报实现的 hook（实现事实）。
    /// 两边不一致时记诊断；**路由以清单为准**。
    pub hooks_declared: Vec<String>,
    pub hooks_impl: Vec<String>,
    pub uid: Option<u32>,
}

impl Extension {
    pub fn name(&self) -> &str {
        &self.loaded.manifest.name
    }
}

/// 把一个已装载的扩展投影成注册表条目（C0 #143）。
///
/// 进程外模型下，段来自清单的 section key；wrap 来自清单的 `wraps` 声明（#149 C6：
/// aspect 已在清单装载时校验过枚举，这里只做字符串 → 枚举的映射）。工具束目前为空 ——
/// 握手只自报内容派生的名牌（skill:<名>），**不广播工具名**；工具归属由调用方给
/// （`call_tool_selected(extension, …)`），注册表的工具束留给 agent 侧解析
/// （[`RegistrySnapshot::resolve_tool`]）接线时填。hook 来自清单的 `hooks` 声明
/// （#159：九个名字 → HookRegistration，按 hook 归的任务：beforeTool / afterTool →
/// `pi.tool`，其余七种 → `pi.generation`，beforeCompact → `pi.compaction`）。
/// 这是**纯函数**：只读 `loaded` / `nameplates`，不碰进程。
pub(crate) fn project_extension(
    loaded: &LoadedManifest,
    nameplates: &[String],
) -> ExtensionSpec {
    let mut spec = ExtensionSpec::new(loaded.manifest.name.clone());
    for name in nameplates {
        spec = spec.with_tool(ToolDecl::new(name.clone()));
    }
    for section in &loaded.manifest.sections {
        spec = spec.with_section(PromptSection::new(section.key.clone()));
    }
    // #159：声明的 hook 进注册表（未声明的不路由；未知名字在清单装载时已拒）。
    for hook in loaded.manifest.hook_names() {
        let task = hook_task_of(hook);
        spec = spec.with_hook(HookRegistration::for_hook(task, hook));
    }
    for wrap in &loaded.manifest.wraps {
        // 清单装载时已校验：目标恰好一个、aspect 在枚举里、text 按 aspect 要求。名字 ↔ 枚举
        // 的映射走 registry 的 `from_decl`（单一来源），不在这里再 match 一遍字符串；未知名 =
        // 装载校验漏了，硬失败，不猜默认。
        let decl = if let Some(tool) = &wrap.tool {
            let aspect = ToolAspect::from_decl(wrap.aspect.as_str(), wrap.text.as_deref())
                .expect("清单装载时已校验 aspect 枚举");
            WrapDecl::Tool {
                tool: tool.clone(),
                aspect,
            }
        } else {
            let aspect = SectionAspect::from_decl(wrap.aspect.as_str(), wrap.text.as_deref())
                .expect("清单装载时已校验 aspect 枚举");
            WrapDecl::Section {
                section: wrap.section.clone().expect("清单校验过二选一"),
                aspect,
            }
        };
        spec = spec.with_wrap(decl);
    }
    spec
}

/// 一个 hook 名归哪个任务（spec §7.2：hook 按任务分发；进程外模型按清单声明路由）。
fn hook_task_of(hook: &str) -> &'static str {
    match hook {
        "beforeCompact" => "pi.compaction",
        // beforeTool / afterTool → pi.tool；其余七种 → pi.generation。
        "beforeTool" | "afterTool" => "pi.tool",
        _ => "pi.generation",
    }
}

/// 一轮 section 装配的产物。
#[derive(Debug, Clone, Default)]
pub struct Turn {
    /// 拼好的系统提示词（按期望段序）。
    pub text: String,
    /// 每个扩展贡献的文本（按装载顺序）。
    pub per_ext: Vec<(String, String)>,
    /// 本轮**期望生效**的段表（有序 `key → text`）。同名段由后装的扩展就地替换。
    /// 宿主拿它算 `pi.system` 增量（C5 #148）；段文本本身不存进程内。
    pub sections: Vec<(String, String)>,
    /// 每个扩展这一轮被调了几次（EX-09）。
    pub calls: BTreeMap<String, u32>,
}

/// 一次段装配的入参：**全部由宿主投影**（C5 #148 / spec §7.1 的 `PromptInput`）。
///
/// 这里**没有**「上一轮渲染出来的文本」：失败时保留的那份段文本由宿主从**已提交**
/// `pi.system` 重放得到（[`SectionRequest::shown`]），不从进程内读。
#[derive(Debug, Clone)]
pub struct SectionRequest {
    pub conversation: i64,
    pub generation: i64,
    pub cwd: String,
    /// 本会话选中的名字（`skill:<名>` / `prompt:<名>`）。
    pub selected: Vec<String>,
    /// 本会话选中的**扩展名**（#149 C6）：段 wrap 按它生效。空 = 不应用 wrap。
    pub extensions: Vec<String>,
    /// 已生效段表（宿主从已提交 `pi.system` 重放）。`None` = 从自己的审计库读；
    /// 没有审计库 = 空表。
    pub shown: Option<Vec<(String, String)>>,
    /// 本次请求解析出的工具表（`agent.tools`）。
    pub tools: Vec<String>,
    /// 本次准备构建的环境投影（`env`）；今天只有 `{cwd}`。
    pub env: Value,
}

impl SectionRequest {
    /// 最小入参：什么都不选、没有已提交段（探针 / 测试用）。
    pub fn new(conversation: i64, generation: i64, cwd: &str) -> Self {
        Self {
            conversation,
            generation,
            cwd: cwd.to_string(),
            selected: Vec::new(),
            extensions: Vec::new(),
            shown: None,
            tools: Vec::new(),
            env: json!({ "cwd": cwd }),
        }
    }
}

/// 一次工具调用的产物。
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub call_id: u64,
    pub receipt: Option<ToolReceipt>,
    pub lines: Vec<String>,
    /// 终帧 `result.content`（工具自己的文本）。
    pub result_text: String,
    pub cancelled: bool,
    /// 被拒的晚期输出（EX-19）。
    pub rejected_late_output: bool,
    pub replayed: bool,
    /// park（B3 #140）：扩展返回了 `{kind:"park", park}` 而不是终帧。`Some` 时本次调用没有结果、
    /// 没有提交（checkpoint 由宿主的任务层落库），`receipt` / `result_text` 都空。
    pub park: Option<Value>,
    /// #149 C6：`timing` wrap 量出的这次工具执行耗时（毫秒）。没有声明 timing wrap 时是
    /// `None`。将来接 durable 结果时写进 `durationMs`；任务层自己的 `durationMs`（startedAt →
    /// 结果提交，含 park 整段）是另一个数，两者不互相覆盖。
    pub duration_ms: Option<u64>,
}

/// 审计面怎么建（#159 ②）：probe / 独立进程走 `config.db` 自己开库；
/// 生产走宿主注入的会话提交线（`Session::commit`，不给 `nous.db` 开第二写者）。
fn make_audit(config: &RuntimeConfig) -> Option<Arc<Mutex<Audit>>> {
    // 宿主注入的提交线优先：生产只走这一条（`Session::commit`，同一把写锁）。
    // `config.db` 是 probe / 独立进程自己开库的路 —— 两个都设时也**不许**再开第二个
    // 写者，所以它排在后面，且只在宿主没给时才用。
    if let Some(factory) = &config.session_sinks {
        return Some(Arc::new(Mutex::new(Audit::with_host(factory.clone()))));
    }
    if let Some(path) = &config.db {
        return Some(Arc::new(Mutex::new(Audit::open(path).expect("open audit db"))));
    }
    None
}

/// 并发闸（16 在飞 / 超出排队并点名，EX-34）。
struct Gate {
    inflight: usize,
    queued: usize,
    max: usize,
    last_queue_message: Option<String>,
}

struct GateGuard<'a> {
    runtime: &'a Runtime,
    released: bool,
}

impl GateGuard<'_> {
    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut gate = self.runtime.gate.lock().expect("gate");
        gate.inflight = gate.inflight.saturating_sub(1);
    }
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// 一次装载失败发生在哪一段：探针靠阶段定 `step`（manifest 之后的 spawn / handshake），
/// 不从 `ExtError` 的文案里反推字眼。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadStage {
    Spawn,
    Handshake,
}

/// 运行时。
pub struct Runtime {
    pub config: RuntimeConfig,
    exts: Mutex<BTreeMap<String, Arc<Mutex<Extension>>>>,
    order: Mutex<Vec<String>>,
    pub nameplates: Mutex<Nameplates>,
    pub diagnostics: Mutex<Diagnostics>,
    audit: Option<Arc<Mutex<Audit>>>,
    push: Option<PushHook>,
    call_counter: AtomicU64,
    uid_counter: AtomicU32,
    gate: Mutex<Gate>,
    /// 最近的 host→ext 帧（EX-08 / EX-12 直接读它）。
    last_frames: Mutex<Vec<Value>>,
    /// 每个扩展的重载次数（EX-64 / EX-65）。
    reloads: Mutex<BTreeMap<String, u32>>,
    /// watch 的待装载队列：扩展名 → 第一次看到变化的时间。
    pending: Mutex<BTreeMap<String, u64>>,
    /// 上一轮看到的变化签名。
    signatures: Mutex<BTreeMap<String, String>>,
    /// 已取消的调用（晚期输出要拒，EX-19）。
    cancelled: Mutex<BTreeSet<u64>>,
    /// 本次启动的 id（重启后变，EX-61）。
    boot_id: u64,
    /// 审计 entry 住在哪个会话（push 时**不能**再锁审计库：调用方正拿着锁）。
    audit_conversation: i64,
    /// 注入的 Harness 钟（C2 #145：`Snapshot.now` 必须来自它，不是 `SystemTime`）。
    clock: Arc<dyn Clock>,
    /// 进程内扩展注册表（C0 #143）：Runtime 只做**发布**，进程监管仍在上面那几个字段。
    /// 观测仍从 `items()` 走 Runtime 自己的事实，不从注册表另造第二张表。
    registry: Arc<Registry>,
}

impl Runtime {
    /// 建一个运行时。**不启动扩展**；`start_all()` 才是装载。
    pub fn new(config: RuntimeConfig) -> Arc<Self> {
        let audit = make_audit(&config);
        let audit_conversation = audit
            .as_ref()
            .map(|audit| audit.lock().expect("audit").conversation)
            .unwrap_or(1);
        let max = config.limits.concurrency;
        Arc::new(Self {
            config,
            exts: Mutex::new(BTreeMap::new()),
            order: Mutex::new(Vec::new()),
            nameplates: Mutex::new(Nameplates::default()),
            diagnostics: Mutex::new(Diagnostics::new(0)),
            audit,
            push: None,
            call_counter: AtomicU64::new(1001),
            uid_counter: AtomicU32::new(0),
            gate: Mutex::new(Gate {
                inflight: 0,
                queued: 0,
                max,
                last_queue_message: None,
            }),
            last_frames: Mutex::new(Vec::new()),
            reloads: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(BTreeMap::new()),
            signatures: Mutex::new(BTreeMap::new()),
            cancelled: Mutex::new(BTreeSet::new()),
            boot_id: now_ms(),
            audit_conversation,
            clock: Arc::new(SystemClock),
            registry: Arc::new(Registry::new(builtin_tasks())),
        })
    }

    /// 带推送钩子的构造。
    pub fn new_with_push(config: RuntimeConfig, push: Option<PushHook>) -> Arc<Self> {
        let audit = make_audit(&config);
        let audit_conversation = audit
            .as_ref()
            .map(|audit| audit.lock().expect("audit").conversation)
            .unwrap_or(1);
        let max = config.limits.concurrency;
        let dedup = config.limits.diag_dedup_ms;
        Arc::new(Self {
            config,
            exts: Mutex::new(BTreeMap::new()),
            order: Mutex::new(Vec::new()),
            nameplates: Mutex::new(Nameplates::default()),
            diagnostics: Mutex::new(Diagnostics::new(dedup)),
            audit,
            push,
            call_counter: AtomicU64::new(1001),
            uid_counter: AtomicU32::new(0),
            gate: Mutex::new(Gate {
                inflight: 0,
                queued: 0,
                max,
                last_queue_message: None,
            }),
            last_frames: Mutex::new(Vec::new()),
            reloads: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(BTreeMap::new()),
            signatures: Mutex::new(BTreeMap::new()),
            cancelled: Mutex::new(BTreeSet::new()),
            boot_id: now_ms(),
            audit_conversation,
            clock: Arc::new(SystemClock),
            registry: Arc::new(Registry::new(builtin_tasks())),
        })
    }

    /// 带注入钟的构造（测试用 `ManualClock` 验 `Snapshot.now` 只跟注入钟走）。
    pub fn new_with_clock(
        config: RuntimeConfig,
        push: Option<PushHook>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        let mut runtime = Self::new_with_push(config, push);
        // 只有唯一一处写这个字段：重建一份（Arc 已分配但还没交出去，安全）。
        let inner = Arc::get_mut(&mut runtime).expect("fresh runtime is uniquely owned");
        inner.clock = clock;
        runtime
    }

    pub fn set_clock_dedup(&self, dedup_ms: u64) {
        *self.diagnostics.lock().expect("diag") = Diagnostics::new(dedup_ms);
    }

    /// 全部扩展名（装载顺序）。
    pub fn names(&self) -> Vec<String> {
        self.order.lock().expect("order").clone()
    }

    pub fn extension(&self, name: &str) -> Option<Arc<Mutex<Extension>>> {
        self.exts.lock().expect("exts").get(name).cloned()
    }

    /// 进程内扩展注册表（C0 #143）。调度器 / hook 分发（A2 / C3）从这里取快照、订阅唤醒。
    pub fn registry(&self) -> Arc<Registry> {
        self.registry.clone()
    }

    /// 工具类 hook 注册表（#159）：`pi.tool` 的 `beforeTool` / `afterTool` 帧路由。
    /// 按装载序收声明了工具类 hook 且实现了它们的扩展；未声明的不被调用。
    /// 要 `Arc<Runtime>` 的调用点（组装根 / 判据）才调它 —— 注册表持有进程的 Arc。
    pub fn tool_hooks(self: &Arc<Self>) -> Arc<dyn ToolHookRegistry> {
        hooks::RuntimeToolHooks::new(self.clone())
    }

    /// generation hook 注册表（#159）：七种 hook 的帧路由 + `hookTask` 任务面。
    pub fn generation_hooks(self: &Arc<Self>) -> Arc<dyn GenerationHookRegistry> {
        hooks::RuntimeGenerationHooks::new(self.clone())
    }

    pub fn state_of(&self, name: &str) -> Option<ExtState> {
        self.extension(name)
            .and_then(|ext| ext.lock().ok().map(|ext| ext.state))
    }

    /// 装载所有扩展。**一个扩展坏了不许把宿主拖死**（EX-66）：其余照常，进程不退。
    pub fn start_all(&self) -> BTreeMap<String, ExtResult<()>> {
        let mut results = BTreeMap::new();
        for (dir, loaded) in crate::admin::scan_active(&self.config.exts_root) {
            let loaded = match loaded {
                Ok(loaded) => loaded,
                Err(error) => {
                    let name = dir
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| dir.display().to_string());
                    if let Some(audit) = &self.audit {
                        let mut audit = audit.lock().expect("audit");
                        let _ = audit.commit_event(
                            AuditEvent::Breaker,
                            &name,
                            "load_failed",
                            "",
                            &[],
                            None,
                        );
                    }
                    results.insert(name, Err(error));
                    continue;
                }
            };
            let name = loaded.manifest.name.clone();
            let hash = loaded.hash.clone();
            let handles = loaded.manifest.handles.clone();
            let result = self.start_one(loaded);
            if let Err(error) = &result {
                // 开机装载失败必须可见（EX-66）：落一条提交，其余扩展照常，进程不退。
                eprintln!("nous-ext: {name}: {error}");
                if let Some(audit) = &self.audit {
                    let mut audit = audit.lock().expect("audit");
                    let _ = audit.commit_event(
                        AuditEvent::Breaker,
                        &name,
                        "load_failed",
                        &hash,
                        &handles,
                        None,
                    );
                }
            }
            results.insert(name, result);
        }
        results
    }

    /// 装载一个扩展：校验产物 → 代读内容 → spawn → 握手 → 装名牌。
    pub fn start_one(&self, loaded: LoadedManifest) -> ExtResult<()> {
        self.start_one_staged(loaded).map_err(|(_, error)| error)
    }

    /// 同 [`Runtime::start_one`]，但失败时带**阶段**：探针靠它定 `step`，
    /// 不从错误文案里反推 `handshake` / `protocol` 之类的字眼。
    pub fn start_one_staged(
        &self,
        loaded: LoadedManifest,
    ) -> std::result::Result<(), (LoadStage, ExtError)> {
        let name = loaded.manifest.name.clone();
        let artifact = manifest::resolve_artifact(&self.config, &loaded.manifest)
            .map_err(|error| (LoadStage::Spawn, error))?;

        // 缺句柄 ⇒ 拒载并指名（EX-02）。
        let delivery = handle::deliver(
            &loaded.manifest.handles,
            &self.config.handles,
            self.config.limits.handle_bytes,
        )
        .map_err(|error| (LoadStage::Spawn, ExtError::MissingHandle(error)))?;
        for note in &delivery.diagnostics {
            eprintln!("nous-ext: {name}: {note}");
        }
        if !delivery.diagnostics.is_empty() {
            self.diagnostics.lock().expect("diag").record(
                &name,
                "handle",
                "read",
                &delivery.diagnostics.join("; "),
                now_ms(),
            );
        }

        let process = self
            .spawn_one(&loaded, &artifact, &delivery.handles)
            .map_err(|error| (LoadStage::Spawn, error))?;
        let handshake = process
            .handshake(
                PROTOCOL,
                &loaded.hash,
                &delivery.handles,
                Duration::from_millis(self.config.limits.handshake_timeout_ms),
            )
            .map_err(|error| {
                process.kill();
                (LoadStage::Handshake, error)
            })?;
        let names = handshake.names;
        let state_version = handshake.state_version;
        // #159：清单声明 vs 握手自报 —— 路由以清单为准，两边不一致都记诊断（不静默）：
        // - 声明了但没实现：那个 hook 不路由（没有 handler 可问）；
        // - 实现了但没声明：同样不路由（清单是路由依据）。
        let hooks_declared = loaded.manifest.hooks.clone();
        let hooks_impl = handshake
            .hooks
            .iter()
            .filter(|hook| pi_durable::harness::registry::HOOK_NAMES.contains(&hook.as_str()))
            .cloned()
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect::<Vec<String>>();
        let declared: BTreeSet<String> = hooks_declared.iter().cloned().collect();
        for hook in &hooks_declared {
            if !hooks_impl.contains(hook) {
                self.diagnostics.lock().expect("diag").record(
                    &name,
                    "hook",
                    "declared-missing",
                    &format!("清单声明了 hook {hook}，但扩展握手未自报实现 —— 该 hook 不被路由"),
                    now_ms(),
                );
            }
        }
        for hook in &hooks_impl {
            if !declared.contains(hook) {
                self.diagnostics.lock().expect("diag").record(
                    &name,
                    "hook",
                    "undeclared",
                    &format!("扩展实现了 hook {hook}，但清单未声明 —— 未声明的 hook 不被调用"),
                    now_ms(),
                );
            }
        }

        // 名牌冲突：后装载的拒载并指名双方，先装的照常工作（EX-59）。
        if let Err(conflict) = self
            .nameplates
            .lock()
            .expect("nameplates")
            .install(&name, &names, false)
        {
            process.kill();
            return Err((
                LoadStage::Handshake,
                ExtError::NameplateConflict {
                    name: conflict.name,
                    winner: conflict.winner,
                    loser: conflict.loser,
                },
            ));
        }

        // C0 #143：把装载好的扩展投影成注册表条目（工具=名牌，段=清单段）。发布失败只记诊断，
        // 不影响进程监管（监管与注册表分家: 一个坏清单不许把已起来的进程拖死）。
        let registry_spec = project_extension(&loaded, &names);
        let mut extension = Extension {
            version: loaded.manifest.version.clone(),
            uid: process.uid,
            loaded,
            artifact,
            process: Some(process),
            state: ExtState::Normal,
            content: delivery.handles,
            nameplates: names,
            crash_count: 0,
            state_version,
            hooks_declared,
            hooks_impl,
        };
        // 重启后状态来自提交（计数归零，状态仍在，EX-61）。
        if let Some(audit) = &self.audit {
            let audit = audit.lock().expect("audit");
            let states = audit.latest_states().unwrap_or_default();
            if let Some((_, state)) = states.into_iter().find(|(ext, _)| ext == &name) {
                if let Some(state) = ExtState::parse(&state) {
                    extension.state = state;
                }
            }
        }

        let name_for_audit = extension.name().to_string();
        let hash = extension.loaded.hash.clone();
        let handles = extension.loaded.manifest.handles.clone();
        let provenance = Provenance {
            hash: extension.artifact.meta.hash.clone(),
            built_from: extension.artifact.meta.built_from.clone(),
            build_machine: extension.artifact.meta.build_machine.clone(),
        };
        let state = extension.state;

        self.exts
            .lock()
            .expect("exts")
            .insert(name.clone(), Arc::new(Mutex::new(extension)));
        self.order.lock().expect("order").push(name.clone());

        // C0 #143：装入注册表（同步发布、通知订阅者）。同名重装由 `reload` 走这里原位替换。
        if let Err(error) = self.registry.install(registry_spec) {
            self.diagnostics.lock().expect("diag").record(
                &name,
                "registry",
                "reject",
                &error.to_string(),
                now_ms(),
            );
        }

        // 审计：装（含清单哈希、授予的句柄、来源三项）。
        if let Some(audit) = &self.audit {
            let mut audit = audit.lock().expect("audit");
            if let Ok(commit) =
                audit.commit_event(AuditEvent::Install, &name_for_audit, state.as_str(), &hash, &handles, Some(&provenance))
            {
                self.push_state(&name_for_audit, AuditEvent::Install, state, commit);
            }
        }
        Ok(())
    }

    fn spawn_one(
        &self,
        loaded: &LoadedManifest,
        artifact: &Artifact,
        content: &Handles,
    ) -> ExtResult<Arc<ProcExt>> {
        // 专用 uid 只有在**能降权**的时候才有意义：非 root 的宿主（部署时它就是
        // `nous` 用户）调 setuid 一定 EPERM，spawn 直接失败 —— 扩展一个都起不来，
        // 报出来的还是「Operation not permitted」，看起来像文件权限问题。
        // spec 7.1 要的是「三种可验证的隔离形式之一」：这里退到 fd 表 + environ 白名单，
        // 是**降级**不是取消（close_fds 照旧）。
        if self.config.isolation.enabled && !crate::spawn::can_drop_privileges() {
            eprintln!(
                "nous-ext: {}: uid 隔离不可用（宿主不是 root）—— 退到 fd 表 + environ 白名单",
                loaded.manifest.name
            );
        }
        let uid = if self.config.isolation.enabled && crate::spawn::can_drop_privileges() {
            let index = self.uid_counter.fetch_add(1, Ordering::SeqCst);
            Some(self.config.isolation.base_uid + index)
        } else {
            None
        };
        let spec = SpawnSpec {
            program: artifact.path.clone(),
            ext_dir: loaded.dir.clone(),
            uid,
            isolation: self.config.isolation.clone(),
            rss_limit: self.config.limits.rss_bytes,
        };
        let process = ProcExt::spawn(&spec)?;
        let _ = content;
        Ok(Arc::new(process))
    }

    fn push_state(&self, name: &str, event: AuditEvent, state: ExtState, commit: (i64, i64)) {
        if let Some(hook) = &self.push {
            hook(&StateCommit {
                conversation: self.audit_conversation,
                entry_id: commit.0,
                commit_seq: commit.1,
                name: name.to_string(),
                event,
                state: state.as_str().to_string(),
            });
        }
    }

    /// 记一次失败并推进状态机。返回是否发生了状态转换（转换才落提交，spec 4.2）。
    pub fn note_failure(&self, name: &str, segment: &str, class: FailureClass) -> Option<ExtState> {
        let now = now_ms();
        let logged = self.diagnostics.lock().expect("diag").record(
            name,
            segment,
            class.as_str(),
            class.as_str(),
            now,
        );
        if logged {
            eprintln!("nous-ext: {name}/{segment}: {class}");
        }

        let Some(arc) = self.extension(name) else {
            return None;
        };
        let mut ext = arc.lock().expect("ext");
        let before = ext.state;
        if !before.callable() {
            return None;
        }
        let transition = if class.is_crash() {
            ext.crash_count += 1;
            // 重启一次：第一次崩 = degraded；第二次崩 = 进程熔断（无自动恢复）。
            if ext.crash_count >= 2 {
                ext.state = ExtState::TrippedProcess;
            } else {
                ext.state = ExtState::Degraded;
            }
            if let Some(process) = ext.process.take() {
                process.kill();
            }
            true
        } else {
            let threshold = self.config.limits.failure_threshold;
            let reached = self
                .diagnostics
                .lock()
                .expect("diag")
                .reached(name, segment, threshold);
            if reached {
                ext.state = ExtState::TrippedSection;
                true
            } else {
                false
            }
        };
        if !transition || ext.state == before {
            return None;
        }
        let state = ext.state;
        let hash = ext.loaded.hash.clone();
        let handles = ext.loaded.manifest.handles.clone();
        drop(ext);

        if let Some(audit) = &self.audit {
            let mut audit = audit.lock().expect("audit");
            if state == ExtState::TrippedSection {
                let _ = audit.commit_section_removal(name, segment);
            }
            if let Ok(commit) = audit.commit_event(
                AuditEvent::Breaker,
                name,
                state.as_str(),
                &hash,
                &handles,
                None,
            ) {
                self.push_state(name, AuditEvent::Breaker, state, commit);
            }
        }
        Some(state)
    }

    /// 一次 section 装配：并发取段，整轮合计 1s 预算。
    ///
    /// 不知道本会话选了什么（探测 / 判据）时用它 —— 帧里的 `extensions` 是空的。
    pub fn render_turn(&self, conversation: i64, generation: i64, cwd: &str) -> Turn {
        self.render_turn_for(SectionRequest::new(conversation, generation, cwd))
    }

    /// 同上，但把**本会话选中的名字**（`skill:<名>` / `prompt:<名>`）原样递进帧的
    /// `input.extensions`（EX-08 的三样之一）。
    ///
    /// 为什么不是装载名：扩展自己就是那些名字的其中一个，列出来对扩展没有信息量；
    /// 它真正需要知道的是「这条会话要哪几条技能 / 哪个提示词」。名字由内核拼（内容真相
    /// 在会话的 `pi.agent` 文档里），扩展只按名字挑自己那几条。
    pub fn render_turn_with(
        &self,
        conversation: i64,
        generation: i64,
        cwd: &str,
        selected: &[String],
    ) -> Turn {
        let mut request = SectionRequest::new(conversation, generation, cwd);
        request.selected = selected.to_vec();
        self.render_turn_for(request)
    }

    /// 同 [`render_turn_with`]，但带上**本会话选中的扩展名**（#149 C6 的 wrap 入口）。
    ///
    /// 段 wrap 从选中的扩展按**选中序 → 声明序**应用：`prefix` / `suffix` 在渲染装配后
    /// 做文本后处理（宿主侧，进程外扩展不执行代码）；工具 wrap 走
    /// [`Runtime::call_tool_selected`]。同 key 跨扩展的段先定胜负（装载序里后者替换前者），
    /// wrap 装饰的是胜出的那份。空 = 不应用 wrap（行为同 C5）。
    pub fn render_turn_with_extensions(
        &self,
        conversation: i64,
        generation: i64,
        cwd: &str,
        selected: &[String],
        extensions: &[String],
    ) -> Turn {
        let mut request = SectionRequest::new(conversation, generation, cwd);
        request.selected = selected.to_vec();
        request.extensions = extensions.to_vec();
        self.render_turn_for(request)
    }

    /// 真正的段装配入口（C5 #148）：`shown` / `tools` / `env` 全由宿主投影，
    /// 扩展与宿主都**不持**上一轮的段文本。
    ///
    /// 失败轮的「保留 shown、零增量」是这里落地的：某扩展这一段调不通 → 它声明的每个段
    /// 用宿主给的 `shown`（已提交 `pi.system` 重放出来的那份）顶上，一个字节都不编。
    pub fn render_turn_for(&self, request: SectionRequest) -> Turn {
        let _ = request.generation;
        let names = self.names();
        let shown = request
            .shown
            .clone()
            .unwrap_or_else(|| self.committed_sections(request.conversation));
        let shown = Arc::new(shown);
        let request = Arc::new(request);
        let deadline = Instant::now() + Duration::from_millis(self.config.limits.section_budget_ms);
        let (tx, rx) = std::sync::mpsc::channel::<(String, ExtResult<Vec<Value>>)>();
        let mut calls = BTreeMap::new();

        std::thread::scope(|scope| {
            for name in &names {
                let Some(arc) = self.extension(name) else {
                    continue;
                };
                let (state, process, section_decls) = {
                    let ext = arc.lock().expect("ext");
                    (
                        ext.state,
                        ext.process.clone(),
                        ext.loaded.manifest.sections.clone(),
                    )
                };
                if !state.callable() || section_decls.is_empty() {
                    continue;
                }
                *calls.entry(name.clone()).or_insert(0) += 1;
                // 段熔断：该段不出现，其余段照常。
                if state == ExtState::TrippedSection {
                    let _ = tx.send((name.clone(), Ok(Vec::new())));
                    continue;
                }
                let _ = process;
                let sender = tx.clone();
                let name = name.clone();
                let request = request.clone();
                scope.spawn(move || {
                    let result = match self.ensure_process(&name) {
                        Ok(process) => self.call_section(&name, &process, &request, deadline),
                        Err(error) => Err(error),
                    };
                    let _ = sender.send((name, result));
                });
            }
        });
        drop(tx);

        // 收包顺序 = 完成顺序，**不是**扩展顺序：先把结果按名字收下，再按装载顺序装配。
        // 拿 mpsc 的迭代序直接拼段，会让提示词的段序随调度抖动（EX-13「两次同字节」就会间歇红）。
        let mut turn = Turn {
            calls,
            ..Default::default()
        };
        let mut results: BTreeMap<String, ExtResult<Vec<Value>>> = rx.into_iter().collect();
        let mut rendered: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        // 这一轮没调通的扩展：它的段文本来自**已提交**的 shown，不再二次装饰。
        let mut failed: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for name in &names {
            let Some(result) = results.remove(name) else {
                continue;
            };
            let name = name.clone();
            let sections = match result {
                Ok(sections) => self.render_sections(&name, &sections),
                Err(error) => {
                    let segment = self.segment_of(&name);
                    let class = match error {
                        ExtError::HardLimit { class, .. } => class,
                        ExtError::ProtocolMismatch { .. } => FailureClass::Crash,
                        _ => FailureClass::Timeout,
                    };
                    self.note_failure(&name, &segment, class);
                    // 失败的那一轮：保留 shown（已提交的那份），零增量。
                    failed.insert(name.clone());
                    self.shown_fallback(&name, &shown)
                }
            };
            rendered.insert(name, sections);
        }

        // #149 C6：同 key 跨扩展定胜负 —— 装载序里后渲染的替换先渲染的（spec §7.1 的段
        // 解析在装配时落地）。wrap 装饰**胜出的那份**；失败轮拿的是已提交文本（上一轮已经
        // 装饰过），跳过，避免二次装饰。
        let mut owners: BTreeMap<String, String> = BTreeMap::new();
        for name in &names {
            if let Some(sections) = rendered.get(name) {
                for (key, _) in sections {
                    owners.insert(key.clone(), name.clone());
                }
            }
        }
        let selected_extensions = self.registry.snapshot().resolve_selection(&request.extensions);
        for extension in &selected_extensions {
            for wrap in extension.wraps() {
                let WrapDecl::Section { section: key, .. } = wrap else {
                    continue;
                };
                let Some(owner) = owners.get(key) else {
                    // wrap 找不到目标时什么都不做（Timing 可以被选中而那里没有 bash）。
                    continue;
                };
                if failed.contains(owner) {
                    continue;
                }
                let Some(sections) = rendered.get_mut(owner) else {
                    continue;
                };
                let Some(slot) = sections.iter_mut().find(|(name, _)| name == key) else {
                    continue;
                };
                if let Some(decorated) = crate::wraps::apply_section_wrap(&slot.1, wrap) {
                    slot.1 = decorated;
                }
            }
        }

        // 按装载序装配：每个扩展只交它这一轮的段；同 key 的后来者经 `merge_sections` 就地替换。
        for name in &names {
            let Some(sections) = rendered.remove(name) else {
                continue;
            };
            let text = sections
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            merge_sections(&mut turn.sections, &sections);
            turn.per_ext.push((name.clone(), text));
        }
        turn.text = turn
            .sections
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        turn
    }
    /// 这次调不通的扩展：它声明的每个段都拿**已提交**的 shown 顶上（没有就不出现）。
    fn shown_fallback(
        &self,
        name: &str,
        shown: &[(String, String)],
    ) -> Vec<(String, String)> {
        let decls = self
            .extension(name)
            .and_then(|arc| arc.lock().ok().map(|ext| ext.loaded.manifest.sections.clone()))
            .unwrap_or_default();
        decls
            .into_iter()
            .filter(|decl| section_key_allowed(&decl.key))
            .filter_map(|decl| {
                shown
                    .iter()
                    .find(|(key, _)| key == &decl.key)
                    .map(|(key, text)| (key.clone(), text.clone()))
            })
            .collect()
    }

    /// 已提交的段表（审计库在时有值；精简装配 / 探针没库时是空表）。
    pub fn committed_sections(&self, conversation: i64) -> Vec<(String, String)> {
        let Some(audit) = &self.audit else {
            return Vec::new();
        };
        let audit = audit.lock().expect("audit");
        audit
            .entries_of(conversation)
            .map(|entries| pi_durable::session::system::replay_sections(&entries))
            .unwrap_or_default()
    }

    fn segment_of(&self, name: &str) -> String {
        self.extension(name)
            .and_then(|arc| {
                arc.lock().ok().map(|ext| {
                    ext.loaded
                        .manifest
                        .sections
                        .first()
                        .map(|section| section.key.clone())
                        .unwrap_or_else(|| "section".to_string())
                })
            })
            .unwrap_or_else(|| "section".to_string())
    }

    /// 崩一次之后**自动重启一次**（spec 4.0）。第二次崩由状态机拦下。
    fn ensure_process(&self, name: &str) -> ExtResult<Arc<ProcExt>> {
        let arc = self
            .extension(name)
            .ok_or_else(|| ExtError::Spawn(format!("unknown extension {name}")))?;
        let existing = {
            let ext = arc.lock().expect("ext");
            if !ext.state.callable() {
                return Err(ExtError::HardLimit {
                    class: FailureClass::Error,
                    detail: format!("reason=state={}", ext.state.as_str()),
                });
            }
            ext.process.clone()
        };
        if let Some(process) = existing {
            if !process.flags.crashed.load(Ordering::SeqCst) {
                return Ok(process);
            }
        }
        let (loaded, artifact, content) = {
            let mut ext = arc.lock().expect("ext");
            ext.process = None;
            (
                ext.loaded.clone(),
                ext.artifact.clone(),
                ext.content.clone(),
            )
        };
        let process = self.spawn_one(&loaded, &artifact, &content)?;
        let handshake = process.handshake(
            PROTOCOL,
            &loaded.hash,
            &content,
            Duration::from_millis(self.config.limits.handshake_timeout_ms),
        )?;
        let names = handshake.names;
        let _ = self.nameplates.lock().expect("nameplates").install(name, &names, false);
        let mut ext = arc.lock().expect("ext");
        ext.process = Some(process.clone());
        ext.nameplates = names;
        ext.state_version = handshake.state_version;
        ext.hooks_impl = handshake
            .hooks
            .iter()
            .filter(|hook| {
                pi_durable::harness::registry::HOOK_NAMES.contains(&hook.as_str())
            })
            .cloned()
            .collect();
        Ok(process)
    }

    /// 探针用的一次真调用：向**清单声明的第一个 section** 发一帧，共用调用方的 deadline。
    ///
    /// 清单里没有 sections 时回明确错误（工具名不在契约里 —— 清单只声明
    /// sections / handles，宿主无从知道扩展有哪些工具名）。
    pub fn probe_section(
        &self,
        name: &str,
        cwd: &str,
        deadline: Instant,
    ) -> ExtResult<Vec<Value>> {
        let section = self
            .manifest_of(name)
            .and_then(|manifest| manifest.sections.first().map(|section| section.key.clone()))
            .ok_or_else(|| ExtError::HardLimit {
                class: FailureClass::Error,
                detail: "清单没有声明 sections".to_string(),
            })?;
        let _ = section;
        let process = self.ensure_process(name)?;
        let request = SectionRequest::new(0, 0, cwd);
        self.call_section(name, &process, &request, deadline)
    }

    fn call_section(
        &self,
        name: &str,
        process: &Arc<ProcExt>,
        request: &SectionRequest,
        deadline: Instant,
    ) -> ExtResult<Vec<Value>> {
        let call = self.next_call();
        let rx = process.register(call);
        // C2 #145：帧里带上已提交 state / 注入钟的 snapshot（section 只读，不返回新状态）。
        let committed = self.committed_state(request.conversation, name);
        self.check_state_version(name, committed.as_ref())?;
        let state = committed.map(|state| state.to_json()).unwrap_or(Value::Null);
        let snapshot = self.snapshot_for(request.conversation, name);
        // C5 #148：已生效段表由宿主投影进帧（`shown`）—— `null` 不出现，扩展读到的就是文本。
        let shown: serde_json::Map<String, Value> = request
            .shown
            .clone()
            .unwrap_or_else(|| self.committed_sections(request.conversation))
            .into_iter()
            .map(|(key, text)| (key, Value::String(text)))
            .collect();
        let frame = json!({
            "call": call,
            "kind": "section",
            // EX-08 的三样就是这三样（`input` 只装它们）—— 别的东西不往这里塞。
            "input": {
                "conversationId": request.conversation,
                "cwd": request.cwd,
                // 本会话选中的名字，不是装载名（见 `render_turn_with`）。
                "extensions": request.selected,
            },
            // spec §7.1 的 `PromptInput.agent` / `.env` / `.shown`：本次请求的工具表、
            // 准备期环境投影、宿主从已提交 `pi.system` 重放出来的段表（有序）。
            "agent": { "tools": request.tools },
            "env": request.env,
            "shown": Value::Object(shown),
            // C2 #145：状态搬进提交、进程留在外面 —— 扩展只读宿主喂的已提交 state。
            "state": state,
            "snapshot": snapshot,
            "memo": {},
        });
        self.record_frame(&frame);
        process.send(&frame)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let result = match rx.recv_timeout(remaining) {
            Ok(Ok(response)) => {
                if let Some(error) = response.get("error").and_then(Value::as_str) {
                    Err(ExtError::HardLimit {
                        class: FailureClass::Error,
                        detail: format!("reason={error}"),
                    })
                } else {
                    Ok(response
                        .get("sections")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default())
                }
            }
            Ok(Err(message)) => Err(ExtError::HardLimit {
                class: FailureClass::Crash,
                detail: format!("reason={message}"),
            }),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(ExtError::HardLimit {
                class: FailureClass::Crash,
                detail: "reason=进程死了且没回段".to_string(),
            }),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(ExtError::HardLimit {
                class: FailureClass::Timeout,
                detail: format!("reason=section budget {name}"),
            }),
        };
        process.unregister(call);
        result
    }

    /// 按**清单**的顺序与 `tag` 渲染（应答里的顺序与 `tag` 一律不算数）。
    ///
    /// C5 #148 在渲染侧儿现 C0 的两条规矩：
    /// - key 必须匹配 `^[a-z][a-z0-9_-]*$`，`instructions` 保留 —— 不合规的段**不渲染**
    ///   （注册表已经会在装载时拒；这里是第二道，且是真正拼字符串的那一道）。
    /// - `tag` 非空 = 包成 `<tag>\n…\n</tag>`（上游 `tag: true` 的默认行为）；空 = 不加标签。
    ///   标签名不合规的当不标签（不把清单里的字符串原样拼进提示词）。
    /// - 空文本的段不出现：Rust 的 `Section::render` 返回 `String`，整不出上游的 `undefined`，
    ///   所以「空串」就是「这一段没有」的等价物。
    fn render_sections(&self, name: &str, reply: &[Value]) -> Vec<(String, String)> {
        let Some(arc) = self.extension(name) else {
            return Vec::new();
        };
        let decls = arc.lock().expect("ext").loaded.manifest.sections.clone();
        let by_key: BTreeMap<&str, &Value> = reply
            .iter()
            .filter_map(|section| {
                section
                    .get("key")
                    .and_then(Value::as_str)
                    .map(|key| (key, section))
            })
            .collect();
        let mut sections = Vec::new();
        for decl in decls {
            if !section_key_allowed(&decl.key) {
                self.diagnostics.lock().expect("diag").record(
                    name,
                    &decl.key,
                    "invalid-key",
                    "段 key 必须匹配 ^[a-z][a-z0-9_-]*$，且不许用保留 key instructions",
                    now_ms(),
                );
                continue;
            }
            let Some(chunk) = by_key
                .get(decl.key.as_str())
                .and_then(|value| value.get("text"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let chunk = chunk.trim_end();
            if chunk.is_empty() {
                continue;
            }
            let text = if !decl.tag.is_empty() && section_key_allowed(&decl.tag) {
                format!("<{}>\n{}\n</{}>", decl.tag, chunk, decl.tag)
            } else {
                chunk.to_string()
            };
            sections.push((decl.key.clone(), text));
        }
        sections
    }

    fn next_call(&self) -> u64 {
        self.call_counter.fetch_add(1, Ordering::SeqCst)
    }

    fn record_frame(&self, frame: &Value) {
        if let Ok(mut frames) = self.last_frames.lock() {
            frames.push(frame.clone());
            if frames.len() > 256 {
                frames.remove(0);
            }
        }
    }

    /// 最近的 host→ext 帧（判据直接读）。
    pub fn frames(&self) -> Vec<Value> {
        self.last_frames.lock().expect("frames").clone()
    }

    /// 调一次扩展工具（流式 + 取消 + 输出硬顶 + 并发闸）。
    ///
    /// 调用身份（写进 `pi.tool-result` 的 `data.call`）由运行时的**持久 id 序列**分配
    /// （`Audit::next_call_id`），不是进程内原子计数器 —— 这是“一次性调用”的下限；要跨进程
    /// 重放同一逻辑调用，用 [`Runtime::call_tool_with_id`] 显式给 durable 身份。
    pub fn call_tool(
        &self,
        name: &str,
        tool: &str,
        args: Value,
        conversation: i64,
    ) -> ExtResult<ToolOutcome> {
        self.call_tool_with_id(name, tool, args, conversation, None)
    }

    /// 按**会话选中的扩展**调一次工具（#149 C6 声明式 wrap 的应用入口）。
    ///
    /// `extension` 是提供这个工具的扩展名，由调用方解析（spec §7.1 的工具解析在 agent 侧：
    /// 注册表 [`pi_durable::harness::registry::resolve_tool`] 按选中序定同名胜负；握手不广播
    /// 工具名，运行时按调用方给的扩展名路由）。wrap 从**选中的扩展**按选中序 → 声明序收
    /// （[`pi_durable::harness::registry::tool_wraps`]），宿主解释 aspect —— 进程外扩展
    /// 不执行任何新代码：
    /// - `deny` —— 直接拒掉这次调用，**不进扩展进程**，错误结果回给模型；
    /// - `argvPrefix` —— 改写参数（前缀接到第一个字符串字段值前，见 [`crate::wraps`]）；
    /// - `timing` —— 量出这次工具执行的耗时，写进 [`ToolOutcome::duration_ms`]。
    ///
    /// 纯（不改注册表、不产生新副作用面，官方第二条）。park 语义不动：wrap 不碰 park 路径，
    /// base 的 park 原样回传（官方第三条）。
    pub fn call_tool_selected(
        &self,
        extensions: &[String],
        extension: &str,
        tool: &str,
        args: Value,
        conversation: i64,
    ) -> ExtResult<ToolOutcome> {
        let wraps = {
            let snapshot = self.registry.snapshot();
            pi_durable::harness::registry::tool_wraps(&snapshot, extensions, tool)
        };
        let mut args = args;
        let mut timing = false;
        for (owner, wrap) in &wraps {
            match wrap {
                WrapDecl::Tool {
                    aspect: ToolAspect::Deny(reason),
                    ..
                } => {
                    // deny 在宿主拦下：调用不进扩展进程。诊断可见，不进熔断状态机
                    // （拒绝是声明的行为，不是扩展的故障）。
                    self.diagnostics.lock().expect("diag").record(
                        owner,
                        "wrap",
                        "deny",
                        &format!("tool={tool} reason={reason}"),
                        now_ms(),
                    );
                    return Err(ExtError::ToolDenied {
                        tool: tool.to_string(),
                        reason: reason.clone(),
                    });
                }
                WrapDecl::Tool {
                    aspect: ToolAspect::ArgvPrefix(prefix),
                    ..
                } => match crate::wraps::apply_argv_prefix(&args, prefix) {
                    Some(rewritten) => args = rewritten,
                    None => {
                        // 没有字符串可前缀：记诊断，不静默吞掉，也不拿没改的参数假装改过。
                        self.diagnostics.lock().expect("diag").record(
                            owner,
                            "wrap",
                            "argvPrefix",
                            &format!("args 里没有字符串可前缀，args 未改（tool={tool}）"),
                            now_ms(),
                        );
                    }
                },
                WrapDecl::Tool {
                    aspect: ToolAspect::Timing,
                    ..
                } => timing = true,
                WrapDecl::Section { .. } => {}
            }
        }
        let started = Instant::now();
        let mut outcome = self.call_tool(extension, tool, args, conversation)?;
        if timing {
            // timing 量的是这次工具执行的跨度（park 整段由任务层的 startedAt → 结果提交另算）。
            outcome.duration_ms = Some(started.elapsed().as_millis() as u64);
        }
        Ok(outcome)
    }

    /// 用**调用方给的 durable 调用身份**调一次扩展工具（C1 #144）。
    ///
    /// `durable_call_id = Some(id)`：`id` 由调用方从 durable 事实派生（任务 id + attempt +
    /// 调用序号，或直接 entry id）。同一 `id` 重放 → `commit_tool` 扫库命中既有 result，
    /// 复用回执、`entry_id` 不涨、`replayed: true`、不重复写 mutation（spec §5.2 first-writer-wins）。
    /// `None`：见 [`Runtime::call_tool`]。
    pub fn call_tool_with_id(
        &self,
        name: &str,
        tool: &str,
        args: Value,
        conversation: i64,
        durable_call_id: Option<u64>,
    ) -> ExtResult<ToolOutcome> {
        self.call_tool_resumed(name, tool, args, conversation, durable_call_id, None, None)
    }

    /// 同 [`call_tool_with_id`](Self::call_tool_with_id)，但带上唤醒原因与上次 park 的 checkpoint
    /// 进帧（B3 #140）：工具从 `ToolCtx::wake()` / `ToolCtx::checkpoint()` 读到它们，读完后可能
    /// 返回 result，也可能再次 park。`wake` / `checkpoint` 为 `None` 时帧里是 `null`（全新调用）。
    #[allow(clippy::too_many_arguments)]
    pub fn call_tool_resumed(
        &self,
        name: &str,
        tool: &str,
        args: Value,
        conversation: i64,
        durable_call_id: Option<u64>,
        wake: Option<Value>,
        checkpoint: Option<Value>,
    ) -> ExtResult<ToolOutcome> {
        let mut guard = self.enter_gate(name);
        let resume = match (wake, checkpoint) {
            (None, None) => None,
            (wake, checkpoint) => Some((
                wake.unwrap_or(Value::Null),
                checkpoint.unwrap_or(Value::Null),
            )),
        };
        let result = self.call_tool_inner(name, tool, args, conversation, durable_call_id, resume);
        guard.release();
        result
    }

    /// 同 [`call_tool_resumed`](Self::call_tool_resumed)，但把「这次调用属于哪个库」带下去
    ///（#176）：扩展运行时全局一份，审计 / `pi.ext` 提交要落到**对应库**的提交线。
    ///
    /// `db = None` 时等价于 `call_tool_resumed`（上下文不设，提交线回落到默认库）。库 id
    /// 只在这次同步调用期间挂在 thread-local 上（见 [`crate::callscope`]）。
    #[allow(clippy::too_many_arguments)]
    pub fn call_tool_resumed_in_db(
        &self,
        name: &str,
        tool: &str,
        args: Value,
        db: Option<&str>,
        conversation: i64,
        durable_call_id: Option<u64>,
        wake: Option<Value>,
        checkpoint: Option<Value>,
    ) -> ExtResult<ToolOutcome> {
        crate::callscope::with_database(db, || {
            self.call_tool_resumed(name, tool, args, conversation, durable_call_id, wake, checkpoint)
        })
    }

    fn call_tool_inner(
        &self,
        name: &str,
        tool: &str,
        args: Value,
        conversation: i64,
        durable_call_id: Option<u64>,
        resume: Option<(Value, Value)>,
    ) -> ExtResult<ToolOutcome> {
        let arc = self
            .extension(name)
            .ok_or_else(|| ExtError::UnknownTool(name.to_string()))?;
        let process = self.ensure_process(name)?;
        let _ = &arc;

        // 传输用 id：进程内帧路由（`register` / `cancel` / 帧里的 `call`），不是 durable 身份。
        let call_id = self.next_call();
        let rx = process.register(call_id);
        let cwd = self
            .extension(name)
            .and_then(|arc| arc.lock().ok().map(|ext| ext.loaded.dir.display().to_string()))
            .unwrap_or_default();
        // C2 #145：已提交 state + 注入钟 snapshot 进帧；版本不符先拒（不把新状态喂旧代码）。
        let committed = self.committed_state(conversation, name);
        self.check_state_version(name, committed.as_ref())?;
        let state = committed.map(|state| state.to_json()).unwrap_or(Value::Null);
        let snapshot = self.snapshot_for(conversation, name);
        let (wake, checkpoint) = match &resume {
            Some((wake, checkpoint)) => (wake.clone(), checkpoint.clone()),
            None => (Value::Null, Value::Null),
        };
        let frame = json!({
            "call": call_id,
            "kind": "tool",
            "tool": tool,
            "args": args,
            "cwd": cwd,
            "state": state,
            "snapshot": snapshot,
            "memo": {},
            // B3 #140：唤醒原因 / 上次 park 的 checkpoint 注入给工具。
            "wake": wake,
            "checkpoint": checkpoint,
        });
        self.record_frame(&frame);
        process.send(&frame)?;

        let mut outcome = ToolOutcome {
            call_id,
            receipt: None,
            lines: Vec::new(),
            result_text: String::new(),
            cancelled: false,
            rejected_late_output: false,
            replayed: false,
            park: None,
            duration_ms: None,
        };
        let mut bytes = 0usize;
        let mut final_frame: Option<Value> = None;
        let started = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(Ok(frame)) => {
                    let kind = frame.get("kind").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "output" => {
                            let text = frame.get("text").and_then(Value::as_str).unwrap_or("");
                            bytes += text.len();
                            if bytes > self.config.limits.output_bytes {
                                process.kill();
                                process.unregister(call_id);
                                self.note_failure(name, tool, FailureClass::Crash);
                                return Err(ExtError::HardLimit {
                                    class: FailureClass::Crash,
                                    detail: format!(
                                        "detail=单次调用输出 bytes={}",
                                        self.config.limits.output_bytes
                                    ),
                                });
                            }
                            if self.is_cancelled(call_id) {
                                // 取消之后只许发 final（EX-19）。
                                outcome.rejected_late_output = true;
                            } else {
                                outcome.lines.push(text.to_string());
                            }
                        }
                        "final" => {
                            final_frame = Some(frame);
                            break;
                        }
                        // B3 #140：工具 park 了。没有结果、没有提交，把 park 描述交回去。
                        "park" => {
                            outcome.park = Some(
                                frame.get("park").cloned().unwrap_or_else(|| json!({})),
                            );
                            break;
                        }
                        _ => {}
                    }
                }
                Ok(Err(message)) => {
                    process.unregister(call_id);
                    self.note_failure(name, tool, FailureClass::Crash);
                    return Err(ExtError::HardLimit {
                        class: FailureClass::Crash,
                        detail: format!("reason={message}"),
                    });
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(limit) = self.config.limits.tool_timeout_ms {
                        if started.elapsed() >= Duration::from_millis(limit) {
                            process.kill();
                            process.unregister(call_id);
                            self.note_failure(name, tool, FailureClass::Timeout);
                            return Err(ExtError::HardLimit {
                                class: FailureClass::Timeout,
                                detail: format!("reason=tool timeout {limit}"),
                            });
                        }
                    }
                    if !process.is_alive() {
                        process.unregister(call_id);
                        self.note_failure(name, tool, FailureClass::Crash);
                        return Err(ExtError::HardLimit {
                            class: FailureClass::Crash,
                            detail: "reason=进程死了且没回终帧".to_string(),
                        });
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    process.unregister(call_id);
                    self.note_failure(name, tool, FailureClass::Crash);
                    return Err(ExtError::HardLimit {
                        class: FailureClass::Crash,
                        detail: "reason=channel closed".to_string(),
                    });
                }
            }
        }
        // 取消之后可能还有一帧 output 在路上：给它一个很短的窗口，再判"拒了"。
        if self.is_cancelled(call_id) {
            let deadline = Instant::now() + Duration::from_millis(80);
            while Instant::now() < deadline {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(Ok(frame)) if frame.get("kind").and_then(Value::as_str) == Some("output") => {
                        outcome.rejected_late_output = true;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            if process.late_frames(call_id) {
                outcome.rejected_late_output = true;
            }
        }
        process.unregister(call_id);

        // park：没有终帧正常路径、没有提交，直接把 park 描述交给调用方（checkpoint 由任务层落库）。
        if outcome.park.is_some() {
            self.clear_cancelled(call_id);
            return Ok(outcome);
        }

        let Some(final_frame) = final_frame else {
            self.note_failure(name, tool, FailureClass::Crash);
            return Err(ExtError::HardLimit {
                class: FailureClass::Crash,
                detail: "reason=没有终帧".to_string(),
            });
        };

        if let Some(error) = final_frame.get("error").and_then(Value::as_str) {
            // 明确错误：一条 error 工具结果回给模型，继续（不是崩溃）。
            self.note_failure(name, tool, FailureClass::Error);
            return Err(ExtError::HardLimit {
                class: FailureClass::Error,
                detail: format!("reason={error}"),
            });
        }

        outcome.cancelled = final_frame
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let result = final_frame.get("result").cloned().unwrap_or_else(|| json!({}));
        let text = result
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        outcome.result_text = text.clone();
        let mutations: Vec<Value> = result
            .get("mutations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // C2 #145：扩展返回的新全量状态（`result.state`）。`version` 用扩展自报的
        // state schema 版本；新状态与本次 entry 在同一个 commit（见 `commit_tool`）。
        let new_state = result.get("state").map(|value| {
            let version = result
                .get("stateVersion")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    self.extension(name)
                        .and_then(|arc| arc.lock().ok().map(|ext| ext.state_version as i64))
                        .unwrap_or(1)
                });
            ExtensionState::new(version, value.clone())
        });

        if !outcome.cancelled {
            if let Some(audit) = &self.audit {
                let mut audit = audit.lock().expect("audit");
                // durable 调用身份：调用方给（C2/C3 从任务派生），否则用库的持久 id 序列
                // 分配（C1 #144：禁止拿进程内原子计数器当调用身份）。
                let commit_id = match durable_call_id {
                    Some(id) => id,
                    None => match audit.next_call_id() {
                        Ok(id) => id,
                        Err(error) => {
                            self.note_failure(name, tool, FailureClass::Error);
                            return Err(error);
                        }
                    },
                };
                match audit.commit_tool(conversation, commit_id, name, &text, &mutations, new_state.as_ref()) {
                    Ok(receipt) => {
                        outcome.replayed = receipt.replayed;
                        outcome.receipt = Some(receipt);
                    }
                    Err(error) => {
                        // 拒绝的 mutation = 一条 error result 回给模型（EX-22）。
                        self.note_failure(name, tool, FailureClass::Error);
                        return Err(error);
                    }
                }
            }
        }
        self.clear_cancelled(call_id);
        Ok(outcome)
    }

    /// 问一次扩展 hook（#159）：发一帧 `kind:"hook"`，等一帧 `kind:"hookResult"`。
    ///
    /// 复用 PROTOCOL 4 的 state / snapshot / memo 通道（同 section / tool 帧）；hook 只读
    /// 它们，不返回新状态（**hook 无 commit 权**，回答里的 state 宿主不落库）。回包：
    /// [`HookAsk::Decision`]（决策 JSON；`None` = 通过 / 观察者无动作）、
    /// [`HookAsk::Ordinary`]（扩展普通 throw，宿主记 onReport 后继续）、
    /// [`HookAsk::Aborted`]（abort 错误永远传播）。
    /// [`ExtError`] = 超时 / 崩溃 / 写失败 —— 由调用方按 [`HookClass`] 分流
    /// （gate fail-closed / observer fail-open）。
    pub fn ask_hook(
        &self,
        name: &str,
        hook: &str,
        conversation: i64,
        input: Value,
    ) -> ExtResult<HookAsk> {
        let arc = self
            .extension(name)
            .ok_or_else(|| ExtError::Spawn(format!("unknown extension {name}")))?;
        let _ = arc;
        let process = self.ensure_process(name)?;
        let call = self.next_call();
        let rx = process.register(call);
        // C2 #145：已提交 state + 注入钟 snapshot 进帧（同 tool 帧）。
        let committed = self.committed_state(conversation, name);
        self.check_state_version(name, committed.as_ref())?;
        let state = committed.map(|state| state.to_json()).unwrap_or(Value::Null);
        let snapshot = self.snapshot_for(conversation, name);
        let frame = json!({
            "call": call,
            "kind": "hook",
            "hook": hook,
            "input": input,
            "state": state,
            "snapshot": snapshot,
            "memo": {},
        });
        self.record_frame(&frame);
        process.send(&frame)?;
        let timeout = Duration::from_millis(self.config.limits.hook_timeout_ms);
        let reply = match rx.recv_timeout(timeout) {
            Ok(Ok(frame)) => frame,
            Ok(Err(message)) => {
                process.unregister(call);
                return Err(ExtError::HardLimit {
                    class: FailureClass::Crash,
                    detail: format!("reason={message}"),
                });
            }
            Err(RecvTimeoutError::Disconnected) => {
                process.unregister(call);
                return Err(ExtError::HardLimit {
                    class: FailureClass::Crash,
                    detail: "reason=进程死了且没回 hook 应答".to_string(),
                });
            }
            Err(RecvTimeoutError::Timeout) => {
                process.unregister(call);
                return Err(ExtError::HardLimit {
                    class: FailureClass::Timeout,
                    detail: format!("reason=hook timeout {hook}"),
                });
            }
        };
        process.unregister(call);
        if reply.get("kind").and_then(Value::as_str) != Some("hookResult") {
            return Err(ExtError::HardLimit {
                class: FailureClass::Error,
                detail: format!("reason=unexpected hook reply: {reply}"),
            });
        }
        if reply.get("abort").and_then(Value::as_bool) == Some(true) {
            return Ok(HookAsk::Aborted);
        }
        if let Some(message) = reply.get("error").and_then(Value::as_str) {
            return Ok(HookAsk::Ordinary(message.to_string()));
        }
        Ok(HookAsk::Decision(reply.get("decision").cloned()))
    }

    /// 取消一次调用（走**同一条** host→ext 管道，不是第二个通道）。
    pub fn cancel(&self, name: &str, call_id: u64) -> ExtResult<()> {
        let process = self
            .extension(name)
            .and_then(|arc| arc.lock().ok().and_then(|ext| ext.process.clone()))
            .ok_or_else(|| ExtError::Spawn("no process".into()))?;
        self.cancelled.lock().expect("cancelled").insert(call_id);
        let frame = json!({ "call": call_id, "kind": "cancel" });
        self.record_frame(&frame);
        process.send(&frame)
    }

    fn is_cancelled(&self, call: u64) -> bool {
        self.cancelled.lock().expect("cancelled").contains(&call)
    }

    fn clear_cancelled(&self, call: u64) {
        self.cancelled.lock().expect("cancelled").remove(&call);
    }

    fn enter_gate<'a>(&'a self, name: &str) -> GateGuard<'a> {
        let mut queued = false;
        loop {
            let mut gate = self.gate.lock().expect("gate");
            if gate.inflight < gate.max {
                gate.inflight += 1;
                if queued {
                    gate.queued = gate.queued.saturating_sub(1);
                }
                drop(gate);
                return GateGuard {
                    runtime: self,
                    released: false,
                };
            }
            if !queued {
                gate.queued += 1;
                let message = format!("排队中，等 {} 次", gate.queued);
                gate.last_queue_message = Some(message.clone());
                drop(gate);
                queued = true;
                self.diagnostics.lock().expect("diag").record(
                    name,
                    "tool",
                    "concurrency",
                    &message,
                    now_ms(),
                );
                eprintln!("nous-ext: {name}: {message}");
            } else {
                drop(gate);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// 并发闸的观测（EX-34）。
    pub fn gate_stats(&self) -> (usize, usize, Option<String>) {
        let gate = self.gate.lock().expect("gate");
        (gate.inflight, gate.queued, gate.last_queue_message.clone())
    }

    /// `GET /v1/extensions` 的真清单投影（#81）。
    ///
    /// 观测只来自运行时自己持有的事实：清单、进程 pid、状态机、最近一次错误。
    /// 装载失败的那一项也留在这里（`loaded=false` + `error`），不许静默消失。
    ///
    /// 字段语义：
    /// - `kind`：**装载形态**（`native` / `legacy-js` / `invalid`）。以前这里塞的是
    ///   清单的 `category`，把「是什么」和「挂在哪类」混成一个字段，翻页时两边都对不上。
    /// - `category` / `summary`：清单原文。界面画分类树、列表副标题要这两样，
    ///   以前只能空着。只有清单合法时才有值。
    /// - `core`：核心三条（`nous` / `skills` / `prompts`）—— 卸载会 403。以前这条信息
    ///   只在 403 的文案里，界面只能等用户点一次才知道。
    pub fn items(&self) -> Vec<Value> {
        let mut items = Vec::new();
        for (dir, loaded) in crate::admin::scan_active(&self.config.exts_root) {
            let dirname = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.display().to_string());
            // 三种形态用一次匹配定下来：清单合法 / 老 JS 插件 / 其它不合法。
            let (name, version, category, summary, kind, load_error) = match &loaded {
                Ok(manifest) => (
                    manifest.manifest.name.clone(),
                    manifest.manifest.version.clone(),
                    manifest.manifest.category.clone(),
                    manifest.manifest.summary.clone(),
                    "native",
                    None,
                ),
                Err(error) => (
                    dirname.clone(),
                    String::new(),
                    None,
                    None,
                    if matches!(error, ExtError::LegacyJsExtension) {
                        "legacy-js"
                    } else {
                        "invalid"
                    },
                    Some(error.to_string()),
                ),
            };
            let loaded_ok = loaded.is_ok();
            let (pid, state, error) = match self.extension(&name) {
                Some(arc) => {
                    let ext = arc.lock().expect("ext");
                    let pid = ext.process.as_ref().map(|process| process.pid);
                    let crashed = ext
                        .process
                        .as_ref()
                        .is_some_and(|process| process.flags.crashed.load(Ordering::SeqCst));
                    let state = if crashed {
                        // 进程死了但状态机还没推进：wire 层如实说崩了。
                        "crashed".to_string()
                    } else if ext.state == ExtState::Normal {
                        // 五态的 normal 在 wire 上叫 running（票面 #81 的判据名）。
                        "running".to_string()
                    } else {
                        ext.state.as_str().to_string()
                    };
                    let error = if crashed {
                        Some(format!("extension process {pid:?} exited"))
                    } else if ext.state == ExtState::Normal && pid.is_none() {
                        Some(format!("extension {name} has no process"))
                    } else {
                        None
                    };
                    (pid, state, error)
                }
                None => {
                    let error = load_error
                        .or_else(|| Some(format!("extension {name} is not running")));
                    (None, "crashed".to_string(), error)
                }
            };
            items.push(json!({
                "name": name,
                "version": version,
                "kind": kind,
                "category": category,
                "summary": summary,
                "core": crate::admin::CORE_EXTENSIONS.contains(&name.as_str()),
                "loaded": loaded_ok,
                "pid": pid,
                "state": state,
                "error": error,
            }));
        }
        // 卸载过的扩展不在源码根里（目录被搬进 `<data>/extend-trash`），但删除名单记着名字。
        // 不把它们列出来，界面上就永远没有「安装」这个入口 —— 装过又卸掉的东西等于消失，
        // 而「装回来」正是卸载的另一半。`kind`/`state` 都叫 `absent`：它不是坏，是不在。
        for name in crate::admin::deleted_names(&self.config.exts_root) {
            if items.iter().any(|item| item["name"] == name.as_str()) {
                continue;
            }
            items.push(json!({
                "name": name,
                "version": "",
                "kind": "absent",
                "category": null,
                "summary": null,
                "core": crate::admin::CORE_EXTENSIONS.contains(&name.as_str()),
                "loaded": false,
                "pid": null,
                "state": "absent",
                "error": null,
            }));
        }
        items
    }

    /// 一次「按盘上现状重装」（#81）：每个已装载的扩展打一次真重载。
    ///
    /// 返回真重载成功的扩展名；失败的保留旧进程与旧状态，错误进诊断。
    pub fn reload_all(&self) -> Vec<String> {
        self.names()
            .into_iter()
            .filter(|name| self.reload(name).is_ok())
            .collect()
    }

    /// 禁用 / 取消禁用（配置，不是崩溃；下游必须显式失败，EX-76）。
    pub fn set_disabled(&self, name: &str, disabled: bool) -> ExtResult<()> {
        let arc = self
            .extension(name)
            .ok_or_else(|| ExtError::Spawn(format!("unknown extension {name}")))?;
        let (hash, handles) = {
            let mut ext = arc.lock().expect("ext");
            if disabled {
                if let Some(process) = ext.process.take() {
                    process.kill();
                }
                ext.state = ExtState::Disabled;
            } else {
                ext.state = ExtState::Normal;
            }
            let hash = ext.loaded.hash.clone();
            let handles = ext.loaded.manifest.handles.clone();
            (hash, handles)
        };
        if disabled {
            self.nameplates.lock().expect("nameplates").remove_extension(name);
            self.diagnostics.lock().expect("diag").record(
                name,
                "disable",
                "disabled",
                "已禁用",
                now_ms(),
            );
        }
        if let Some(audit) = &self.audit {
            let mut audit = audit.lock().expect("audit");
            if let Ok(commit) = audit.commit_event(
                if disabled {
                    AuditEvent::Disable
                } else {
                    AuditEvent::Install
                },
                name,
                if disabled { "disabled" } else { "normal" },
                &hash,
                &handles,
                None,
            ) {
                self.push_state(
                    name,
                    if disabled {
                        AuditEvent::Disable
                    } else {
                        AuditEvent::Install
                    },
                    if disabled {
                        ExtState::Disabled
                    } else {
                        ExtState::Normal
                    },
                    commit,
                );
            }
        }
        Ok(())
    }

    /// 卸载。
    pub fn uninstall(&self, name: &str) -> ExtResult<()> {
        let Some(arc) = self.exts.lock().expect("exts").remove(name) else {
            return Err(ExtError::Spawn(format!("unknown extension {name}")));
        };
        self.order.lock().expect("order").retain(|item| item != name);
        self.nameplates.lock().expect("nameplates").remove_extension(name);
        // C0 #143：注册表同步移除（同名再装 = 追加到末尾）。卸载后会话里存的名字不动，
        // 只是按名解析时「不再得到」，不报错（见 registry 的 resolve_selection 判据）。
        self.registry.uninstall(name);
        let (hash, handles) = {
            let mut ext = arc.lock().expect("ext");
            if let Some(process) = ext.process.take() {
                process.kill();
            }
            (ext.loaded.hash.clone(), ext.loaded.manifest.handles.clone())
        };
        if let Some(audit) = &self.audit {
            let mut audit = audit.lock().expect("audit");
            if let Ok(commit) = audit.commit_event(
                AuditEvent::Uninstall,
                name,
                "uninstalled",
                &hash,
                &handles,
                None,
            ) {
                self.push_state(name, AuditEvent::Uninstall, ExtState::Normal, commit);
            }
        }
        Ok(())
    }

    /// **唯一**的重载入口（EX-37 / EX-38）：watch / git HEAD / 显式命令都打这里。
    ///
    /// 重载是**扩展级**的：一次只影响一个扩展；失败时旧的继续服务（EX-41）。
    pub fn reload(&self, name: &str) -> ExtResult<()> {
        let Some(arc) = self.extension(name) else {
            return Err(ExtError::Spawn(format!("unknown extension {name}")));
        };
        let dir = arc.lock().expect("ext").loaded.dir.clone();
        let loaded = LoadedManifest::load(&dir).map_err(|error| {
            self.diagnostics
                .lock()
                .expect("diag")
                .record(name, "reload", "error", &error.to_string(), now_ms());
            ExtError::ReloadFailed(error.to_string())
        })?;

        let artifact = manifest::resolve_artifact(&self.config, &loaded.manifest)?;
        let delivery = handle::deliver(
            &loaded.manifest.handles,
            &self.config.handles,
            self.config.limits.handle_bytes,
        )
        .map_err(ExtError::MissingHandle)?;
        // 新内容解析失败 → 旧的继续服务 + 一条诊断（EX-44）。
        let problems = handle::validate(&delivery.handles);
        if !problems.is_empty() {
            self.diagnostics.lock().expect("diag").record(
                name,
                "reload",
                "error",
                &problems.join("; "),
                now_ms(),
            );
            return Err(ExtError::ReloadFailed(problems.join("; ")));
        }
        let process = self
            .spawn_one(&loaded, &artifact, &delivery.handles)
            .map_err(|error| {
                self.diagnostics
                    .lock()
                    .expect("diag")
                    .record(name, "reload", "error", &error.to_string(), now_ms());
                ExtError::ReloadFailed(error.to_string())
            })?;
        let handshake = match process.handshake(
            PROTOCOL,
            &loaded.hash,
            &delivery.handles,
            Duration::from_millis(self.config.limits.handshake_timeout_ms),
        ) {
            Ok(handshake) => handshake,
            Err(error) => {
                process.kill();
                self.diagnostics
                    .lock()
                    .expect("diag")
                    .record(name, "reload", "error", &error.to_string(), now_ms());
                return Err(ExtError::ReloadFailed(error.to_string()));
            }
        };
        let names = handshake.names;
        // 名牌冲突同样拒载；旧进程继续服务。
        if let Err(conflict) = self
            .nameplates
            .lock()
            .expect("nameplates")
            .install(name, &names, false)
        {
            process.kill();
            return Err(ExtError::NameplateConflict {
                name: conflict.name,
                winner: conflict.winner,
                loser: conflict.loser,
            });
        }

        let mut ext = arc.lock().expect("ext");
        if let Some(old) = ext.process.replace(process) {
            // 在飞调用仍握着旧的 Arc（call id 路由），这里只把新调用指过去。
            if old.is_alive() {
                // 旧进程在飞调用收完后自己 drop；这里不强杀。
            }
        }
        // 老进程贡献的名字清掉，再装新的。
        let old_names = ext.nameplates.clone();
        for nameplate in &old_names {
            if !names.contains(nameplate) {
                self.nameplates
                    .lock()
                    .expect("nameplates")
                    .remove_extension(name);
            }
        }
        for nameplate in &names {
            let _ = self
                .nameplates
                .lock()
                .expect("nameplates")
                .install(name, std::slice::from_ref(nameplate), false);
        }
        // C0 #143：重载成功 → 在同一次发布里原位替换注册表条目（同名扩展不挪位置）。
        let registry_spec = project_extension(&loaded, &names);
        ext.loaded = loaded;
        ext.artifact = artifact;
        ext.content = delivery.handles;
        ext.nameplates = names;
        ext.state = ExtState::Normal;
        ext.crash_count = 0;
        ext.version = ext.loaded.manifest.version.clone();
        ext.state_version = handshake.state_version;
        ext.hooks_declared = ext.loaded.manifest.hooks.clone();
        ext.hooks_impl = handshake
            .hooks
            .iter()
            .filter(|hook| {
                pi_durable::harness::registry::HOOK_NAMES.contains(&hook.as_str())
            })
            .cloned()
            .collect();
        let hash = ext.loaded.hash.clone();
        let handles = ext.loaded.manifest.handles.clone();
        drop(ext);

        self.diagnostics.lock().expect("diag").clear();

        // C0 #143：同步发布新定义，通知订阅者（叫醒调度器重审被卡的任务）。放在
        // `clear()` 之后，失败时的 `registry/reject` 诊断才不会被这次重载清掉。
        if let Err(error) = self.registry.install(registry_spec) {
            self.diagnostics.lock().expect("diag").record(
                name,
                "registry",
                "reject",
                &error.to_string(),
                now_ms(),
            );
        }
        {
            let mut reloads = self.reloads.lock().expect("reloads");
            *reloads.entry(name.to_string()).or_insert(0) += 1;
        }
        if let Some(audit) = &self.audit {
            let mut audit = audit.lock().expect("audit");
            if let Ok(commit) = audit.commit_event(
                AuditEvent::Install,
                name,
                "normal",
                &hash,
                &handles,
                None,
            ) {
                self.push_state(name, AuditEvent::Install, ExtState::Normal, commit);
            }
        }
        Ok(())
    }

    pub fn count_reloads(&self, name: &str) -> u32 {
        self.reloads
            .lock()
            .expect("reloads")
            .get(name)
            .copied()
            .unwrap_or(0)
    }

    /// watch 触发源：看到目录变化就登记；**窗口内合并**，窗口后只重载一次。
    pub fn watch_tick(&self) -> Vec<String> {
        let now = now_ms();
        let names = self.names();
        let mut changed = Vec::new();
        {
            let mut signatures = self.signatures.lock().expect("signatures");
            for name in &names {
                let Some(arc) = self.extension(name) else {
                    continue;
                };
                let dir = arc.lock().expect("ext").loaded.dir.clone();
                let signature = dir_signature(&dir);
                let previous = signatures.insert(name.clone(), signature.clone());
                if previous.as_deref() != Some(signature.as_str()) {
                    changed.push(name.clone());
                }
            }
        }
        {
            let mut pending = self.pending.lock().expect("pending");
            for name in changed {
                pending.entry(name).or_insert(now);
            }
        }
        let debounce = self.config.limits.reload_debounce_ms;
        let due: Vec<String> = {
            let pending = self.pending.lock().expect("pending");
            pending
                .iter()
                .filter(|(_, since)| now.saturating_sub(**since) >= debounce)
                .map(|(name, _)| name.clone())
                .collect()
        };
        let mut reloaded = Vec::new();
        for name in due {
            self.pending.lock().expect("pending").remove(&name);
            if self.reload(&name).is_ok() {
                reloaded.push(name);
            }
        }
        reloaded
    }

    /// 显式命令触发源。与 watch / git HEAD 打的是**同一个**入口。
    pub fn explicit_reload(&self, name: &str) -> ExtResult<()> {
        self.reload(name)
    }

    /// git HEAD 触发源：HEAD 变了就重载全部（同一入口）。
    pub fn git_head_tick(&self) -> Vec<String> {
        let head = std::fs::read_to_string(self.config.exts_root.join("../.git/HEAD"))
            .unwrap_or_default();
        let mut seen = self
            .signatures
            .lock()
            .expect("signatures")
            .get("<git>")
            .cloned();
        if seen.as_deref() == Some(head.as_str()) {
            return Vec::new();
        }
        self.signatures
            .lock()
            .expect("signatures")
            .insert("<git>".to_string(), head.clone());
        seen = None;
        let _ = seen;
        self.names()
            .into_iter()
            .filter(|name| self.reload(name).is_ok())
            .collect()
    }

    /// 会话选中的名牌，提供它的扩展被禁用 / 没了 → 明确失败并指名（EX-76）。
    pub fn check_selection(&self, selected: &[String]) -> ExtResult<()> {
        let missing = self
            .nameplates
            .lock()
            .expect("nameplates")
            .missing(selected);
        if missing.is_empty() {
            return Ok(());
        }
        for name in &missing {
            let disabled = self.names().into_iter().find(|ext| {
                self.state_of(ext) == Some(ExtState::Disabled)
                    && self
                        .extension(ext)
                        .and_then(|arc| arc.lock().ok().map(|ext| ext.nameplates.clone()))
                        .map(|names| names.contains(name))
                        .unwrap_or(false)
            });
            if let Some(ext) = disabled {
                return Err(ExtError::HardLimit {
                    class: FailureClass::Error,
                    detail: format!("error=会话选了 {name}，提供它的扩展已被禁用"),
                });
            }
        }
        Err(ExtError::HardLimit {
            class: FailureClass::Error,
            detail: format!("error=会话选了 {}，提供它的扩展不在了", missing.join(",")),
        })
    }

    /// 写系统提示词的段：**唯一入口**（C5 #148）。
    ///
    /// 与端点层走的是**同一个** planner（`pi_durable::session::system`）：内容与顺序都没变
    /// = 零增量，不新增 `pi.system`（EX-14）。以前这里直写 `data.text`，与
    /// `Nous/Server/src/routes.rs:175` 形成两个形状不同的写入口 —— 现在只剩一个。
    pub fn ensure_system(
        &self,
        conversation: i64,
        generation: i64,
        sections: &[(String, String)],
    ) -> Option<(i64, bool)> {
        let audit = self.audit.as_ref()?;
        let mut audit = audit.lock().expect("audit");
        audit.ensure_system(conversation, generation, sections).ok()
    }

    pub fn audit(&self) -> Option<std::sync::MutexGuard<'_, Audit>> {
        self.audit.as_ref().map(|audit| audit.lock().expect("audit"))
    }

    /// 审计库的共享句柄（场景要铺底时用）。
    pub fn audit_arc(&self) -> Option<Arc<Mutex<Audit>>> {
        self.audit.clone()
    }

    /// 注入钟此刻的毫秒（C2 #145：`Snapshot.now` 的唯一来源）。
    pub fn clock_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// 宿主从**已提交文档**投影的 `Snapshot`（C2 #145）。
    ///
    /// 没有审计库（精简装配 / 探针）时给一个空 agent + 空 state，`now` 仍来自注入钟。
    pub fn snapshot_for(&self, conversation: i64, name: &str) -> Value {
        let now = self.clock.now_ms();
        match &self.audit {
            Some(audit) => {
                let audit = audit.lock().expect("audit");
                audit
                    .snapshot_json(conversation, name, now)
                    .unwrap_or_else(|_| json!({ "now": now, "agent": { "selected": [] }, "state": null }))
            }
            None => json!({ "now": now, "agent": { "selected": [] }, "state": null }),
        }
    }

    /// 已提交的扩展状态（C2 #145；喂给扩展前先投影）。
    pub fn committed_state(&self, conversation: i64, name: &str) -> Option<ExtensionState> {
        let audit = self.audit.as_ref()?;
        let audit = audit.lock().expect("audit");
        audit.ext_state(conversation, name).ok().flatten()
    }

    /// schema 版本闸：已提交状态的 `version` 比扩展自报的还新 → 拒（`task_too_old` 同构）。
    fn check_state_version(&self, name: &str, committed: Option<&ExtensionState>) -> ExtResult<()> {
        let Some(state) = committed else { return Ok(()) };
        let supported = self
            .extension(name)
            .and_then(|arc| arc.lock().ok().map(|ext| ext.state_version as i64))
            .unwrap_or(state.version);
        state_version_gate(state.version, supported)
    }

    /// 某个扩展的（计数, 段, 错误类）列表。
    pub fn diagnostics_for(&self, name: &str) -> Vec<(u32, String, String)> {
        self.diagnostics
            .lock()
            .expect("diag")
            .counts_for(name)
    }

    /// 某个扩展进程的退码。
    pub fn exit_code_of(&self, name: &str) -> Option<i32> {
        self.extension(name).and_then(|arc| {
            arc.lock()
                .ok()
                .and_then(|ext| ext.process.as_ref().and_then(|process| *process.flags.exit_code.lock().ok()?))
        })
    }

    pub fn diagnostics_snapshot(&self) -> (u32, usize) {
        let diagnostics = self.diagnostics.lock().expect("diag");
        let total: u32 = self
            .names()
            .iter()
            .map(|name| diagnostics.memory_count(name))
            .sum();
        (total, diagnostics.log_lines())
    }

    pub fn count_kind(&self, conversation: i64, kind: &str) -> usize {
        self.audit
            .as_ref()
            .and_then(|audit| audit.lock().expect("audit").count_kind(conversation, kind).ok())
            .unwrap_or(0)
    }

    /// 给场景用：直接跑一次工具（不登记 gate 的那个版本已在 `call_tool` 里）。
    pub fn tool_receipt(&self, name: &str) -> Option<Arc<ProcExt>> {
        self.extension(name)
            .and_then(|arc| arc.lock().ok().and_then(|ext| ext.process.clone()))
    }

    /// 本次启动的 id（重启后不同）。
    pub fn boot_id(&self) -> u64 {
        self.boot_id
    }

    /// 进程死没死。
    pub fn crashed_of(&self, name: &str) -> bool {
        self.extension(name)
            .and_then(|arc| {
                arc.lock()
                    .ok()
                    .and_then(|ext| ext.process.as_ref().map(|process| process.flags.crashed.load(Ordering::SeqCst)))
            })
            .unwrap_or(true)
    }

    /// 直接杀掉一个扩展的进程（名牌随之消失，EX-23）。
    pub fn kill_process(&self, name: &str) {
        if let Some(arc) = self.extension(name) {
            let mut ext = arc.lock().expect("ext");
            if let Some(process) = ext.process.take() {
                process.kill();
            }
            ext.state = ExtState::Degraded;
        }
        self.nameplates.lock().expect("nameplates").remove_extension(name);
    }

    /// 这个扩展崩过几次（内存计数，重启归零）。
    pub fn crash_count(&self, name: &str) -> u32 {
        self.extension(name)
            .and_then(|arc| arc.lock().ok().map(|ext| ext.crash_count))
            .unwrap_or(0)
    }

    /// 一个扩展的进程 pid（判据读 /proc 用）。
    pub fn pid_of(&self, name: &str) -> Option<u32> {
        self.extension(name)
            .and_then(|arc| arc.lock().ok().and_then(|ext| ext.process.as_ref().map(|p| p.pid)))
    }

    /// 一个扩展的 uid（判据读它两两不同）。
    pub fn uid_of(&self, name: &str) -> Option<u32> {
        self.extension(name).and_then(|arc| arc.lock().ok().and_then(|ext| ext.uid))
    }

    /// 扩展的目录（canary / cwd 检查用）。
    pub fn dir_of(&self, name: &str) -> Option<PathBuf> {
        self.extension(name).and_then(|arc| arc.lock().ok().map(|ext| ext.loaded.dir.clone()))
    }

    /// 清单（判据读 sections / handles / version）。
    pub fn manifest_of(&self, name: &str) -> Option<Manifest> {
        self.extension(name).and_then(|arc| arc.lock().ok().map(|ext| ext.loaded.manifest.clone()))
    }

    /// 最后一次写的系统提示词（场景读回）。**从已提交的 `pi.system` 重放**，不读内存。
    pub fn system_text(&self, conversation: i64) -> Option<String> {
        let shown = self.committed_sections(conversation);
        if shown.is_empty() {
            return None;
        }
        Some(pi_durable::session::system::sections_text(&shown))
    }
}

/// 同名段就地替换（后装的扩展赢）、新 key 追加到末尾 —— spec §7.4 的重放在渲染侧同构。
fn merge_sections(target: &mut Vec<(String, String)>, incoming: &[(String, String)]) {
    for (key, text) in incoming {
        match target.iter_mut().find(|(name, _)| name == key) {
            Some(slot) => slot.1 = text.clone(),
            None => target.push((key.clone(), text.clone())),
        }
    }
}

/// C0 的段 key 规矩（spec §7.1 Rule 2）：`^[a-z][a-z0-9_-]*$`，`instructions` 保留。
///
/// 注册表在装载时就验；真正的拼接在 [`Runtime::render_sections`]，所以那里再验一道。
pub fn section_key_allowed(key: &str) -> bool {
    pi_durable::harness::registry::section_key_valid(key)
        && key != pi_durable::harness::registry::INSTRUCTIONS_KEY
}

/// 目录签名：排序后的 (相对路径, 大小, mtime)。够判"变了没有"，且确定性。
pub fn dir_signature(dir: &std::path::Path) -> String {
    let mut rows: Vec<String> = Vec::new();
    walk_signature(dir, dir, &mut rows);
    rows.sort();
    crate::sha256::hex(rows.join("\n").as_bytes())
}

fn walk_signature(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|entry| entry.ok().map(|item| item.path())).collect();
    paths.sort();
    for path in paths {
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let relative = path
            .strip_prefix(root)
            .map(|rel| rel.to_string_lossy().to_string())
            .unwrap_or_default();
        if metadata.is_dir() {
            walk_signature(root, &path, out);
        } else {
            let mtime = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            out.push(format!("{relative}:{}:{mtime}", metadata.len()));
        }
    }
}

/// 扩展状态 schema 版本闸（C2 #145）：存的版本比扩展支持的还新 → 拒绝。
/// 与任务的 `task_too_old` 同构：不静默降级，不拿新状态喂旧代码。
pub fn state_version_gate(stored: i64, supported: i64) -> ExtResult<()> {
    if stored > supported {
        Err(ExtError::TaskTooOld { stored, supported })
    } else {
        Ok(())
    }
}

/// 墙上时钟（毫秒）。**内核层零时钟**；这是应用层，可以读。
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod items_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nous-ext-items-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// 卸载过的那条要留在清单里、`kind/state = absent`：不然界面上没有「安装」入口，
    /// 卸掉就等于消失（装回来的路在 `install`，它会从垃圾站取回目录）。
    #[test]
    fn uninstalled_shows_up_as_absent() {
        let root = scratch("absent");
        std::fs::create_dir_all(root.join("old-card")).expect("mkdir");
        std::fs::write(
            root.join("old-card/nous.json"),
            r#"{"name":"old-card","version":"0.1.0","protocol":1,"file":"old-card","entry":"old-card","sections":[{"key":"a","tag":"a"}]}"#,
        )
        .expect("write");
        // 删除名单 + 源码根里没有这个目录 = 装过又卸掉了
        std::fs::write(root.join("deleted-extensions.json"), r#"["gone-one"]"#).expect("write");

        let config = crate::config::RuntimeConfig::new(root.clone(), root.join("artifacts"));
        let runtime = Runtime::new(config);
        let items = runtime.items();

        let absent = items
            .iter()
            .find(|item| item["name"] == "gone-one")
            .expect("卸载过的也要在清单里");
        assert_eq!(absent["kind"], "absent");
        assert_eq!(absent["state"], "absent");
        assert_eq!(absent["loaded"], false);
        assert!(items.iter().any(|item| item["name"] == "old-card"), "根里那条不受影响");
    }

    /// `items()` 是 Desk 画扩展页的唯一数据源：`summary` / `category` 必须在，
    /// `kind` 说的是装载形态而不是分类。老 JS 插件单列成 `legacy-js`，别混进 `invalid`。
    #[test]
    fn items_carry_summary_category_and_kind() {
        let root = scratch("mixed");
        // 一份合法的新清单
        std::fs::create_dir_all(root.join("native-one")).expect("mkdir");
        std::fs::write(
            root.join("native-one/nous.json"),
            r#"{"name":"native-one","version":"0.1.0","protocol":1,"file":"native-one","entry":"native-one","sections":[{"key":"a","tag":"a"}],"summary":"原生那条","category":"工具"}"#,
        )
        .expect("write");
        // 一份 TS 时代的老清单
        std::fs::create_dir_all(root.join("old-js")).expect("mkdir");
        std::fs::write(
            root.join("old-js/nous.json"),
            r#"{"name":"old-js","version":"0.1.0","file":"index.js","entry":"default","sections":["preamble"]}"#,
        )
        .expect("write");

        let config = crate::config::RuntimeConfig::new(root.clone(), root.join("artifacts"));
        let runtime = Runtime::new(config);
        let items = runtime.items();

        let native = items
            .iter()
            .find(|item| item["name"] == "native-one")
            .expect("合法清单要在清单里");
        assert_eq!(native["kind"], "native");
        assert_eq!(native["summary"], "原生那条");
        assert_eq!(native["category"], "工具");
        assert_eq!(native["loaded"], true);

        let legacy = items
            .iter()
            .find(|item| item["name"] == "old-js")
            .expect("老 JS 插件也要出现在清单里，不许静默消失");
        assert_eq!(legacy["kind"], "legacy-js", "{}", legacy["error"]);
        assert_eq!(legacy["loaded"], false);
        assert!(
            legacy["error"].as_str().unwrap_or_default().contains("legacy-js"),
            "{}",
            legacy["error"]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 「内置」那一档的判据：核心三条在源码根里也照样存在，只能靠 `core` 区分。
    /// 没这个字段，界面要么把核心三条当普通条目画（卸载点下去 403），要么硬编码三个名字。
    #[test]
    fn core_is_flagged_on_the_three_engine_extensions() {
        let root = scratch("core");
        for name in ["nous", "mine"] {
            std::fs::create_dir_all(root.join(name)).expect("mkdir");
            std::fs::write(
                root.join(name).join("nous.json"),
                format!(
                    r#"{{"name":"{name}","version":"0.1.0","protocol":1,"file":"{name}","entry":"{name}","sections":[{{"key":"a","tag":"a"}}]}}"#
                ),
            )
            .expect("write");
        }

        let config = crate::config::RuntimeConfig::new(root.clone(), root.join("artifacts"));
        let runtime = Runtime::new(config);
        let items = runtime.items();

        let core = items.iter().find(|item| item["name"] == "nous").expect("nous");
        assert_eq!(core["core"], true);
        let mine = items.iter().find(|item| item["name"] == "mine").expect("mine");
        assert_eq!(mine["core"], false);

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod c1_durable_tests {
    use super::*;

    fn scratch_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nous-ext-c1-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("exts")).expect("mkdir exts");
        std::fs::create_dir_all(dir.join("artifacts")).expect("mkdir artifacts");
        dir.join("nous.db")
    }

    fn config_with_db(db: &std::path::Path) -> RuntimeConfig {
        let root = db.parent().expect("root");
        let mut config = RuntimeConfig::new(root.join("exts"), root.join("artifacts"));
        config.db = Some(db.to_path_buf());
        config
    }

    /// #144 判据（runtime 层）：同一 storage 上先后建两个 Runtime（模拟接管），
    /// 用同一 durable call id 重放同一提交 → 第二次只拿到第一次的回执，不重复写 mutation。
    #[test]
    fn c1_commit_replay_across_runtime_restart() {
        let db = scratch_db("commit");
        let mutations = vec![serde_json::json!({
            "kind": "entry",
            "entry": { "kind": "pi.tool-result", "data": { "text": "m" } }
        })];

        let (first, before) = {
            let runtime = Runtime::new(config_with_db(&db));
            let mut audit = runtime.audit().expect("audit");
            let receipt = audit
                .commit_tool(7, 900, "tool", "done", &mutations, None)
                .expect("first commit");
            let count = audit.entries_of(7).expect("entries").len();
            assert!(!receipt.replayed);
            (receipt, count)
        };

        // 模拟进程接管：新 Runtime 的进程内状态（计数器 / 内存集合）全清零，只剩 storage。
        let runtime = Runtime::new(config_with_db(&db));
        let mut audit = runtime.audit().expect("audit");
        let second = audit
            .commit_tool(7, 900, "tool", "done", &mutations, None)
            .expect("second commit");
        let after = audit.entries_of(7).expect("entries").len();

        assert!(second.replayed, "接管后重放必须复用回执");
        assert_eq!(second.entry_id, first.entry_id, "entry_id 不许涨");
        assert_eq!(second.commit_seq, first.commit_seq, "commit_seq 不许变");
        assert_eq!(before, after, "不重复写 mutation");

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }
}

#[cfg(test)]
mod c2_state_tests {
    use super::*;
    use pi_durable::harness::clock::ManualClock;

    fn scratch_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nous-ext-c2-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("exts")).expect("mkdir exts");
        std::fs::create_dir_all(dir.join("artifacts")).expect("mkdir artifacts");
        dir.join("nous.db")
    }

    fn config_with_db(db: &std::path::Path) -> RuntimeConfig {
        let root = db.parent().expect("root");
        let mut config = RuntimeConfig::new(root.join("exts"), root.join("artifacts"));
        config.db = Some(db.to_path_buf());
        config
    }

    /// #145 C2：`Snapshot.now` 只跟**注入的 Harness 钟**走，不跟进程时钟走。
    #[test]
    fn c2_snapshot_now_comes_from_injected_clock() {
        let db = scratch_db("now");
        let clock = Arc::new(ManualClock::new(1_000));
        let runtime = Runtime::new_with_clock(
            config_with_db(&db),
            None,
            clock.clone() as Arc<dyn Clock>,
        );
        // 先提交一份状态。
        {
            let mut audit = runtime.audit().expect("audit");
            audit
                .commit_tool(
                    7,
                    1,
                    "todo",
                    "x",
                    &[],
                    Some(&ExtensionState::new(1, serde_json::json!({ "n": 1 }))),
                )
                .expect("commit");
        }

        let snapshot = runtime.snapshot_for(7, "todo");
        assert_eq!(snapshot["now"], serde_json::json!(1_000), "now 来自注入钟");
        assert_eq!(snapshot["state"]["state"]["n"], serde_json::json!(1), "state 来自已提交文档");

        // 只推进注入钟：now 变，其他不变。
        clock.advance(500);
        let snapshot2 = runtime.snapshot_for(7, "todo");
        assert_eq!(snapshot2["now"], serde_json::json!(1_500));
        assert_eq!(snapshot2["state"], snapshot["state"], "now 之外不许因进程时钟而变");

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// #145 C2：schema 版本闸 —— 存的比支持的新就拒（`task_too_old` 同构），旧的不拒。
    #[test]
    fn c2_state_version_gate_rejects_newer_stored() {
        assert!(state_version_gate(1, 1).is_ok());
        assert!(state_version_gate(1, 2).is_ok(), "扩展比状态新：允许（迁移/重写）");
        let error = state_version_gate(2, 1).expect_err("存的比支持的新必须拒");
        let text = error.to_string();
        assert!(text.contains("task_too_old"), "错误要同构 task_too_old：{text}");
        assert!(text.contains("stored=2") && text.contains("supported=1"), "{text}");
    }
}

#[cfg(test)]
mod c0_registry_tests {
    use super::*;
    use nous_ext_sdk::manifest::{Manifest, SectionDecl};

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nous-ext-c0-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn loaded(name: &str, sections: &[&str]) -> LoadedManifest {
        let manifest = Manifest {
            name: name.to_string(),
            version: "0.1.0".to_string(),
            protocol: 4,
            file: name.to_string(),
            entry: name.to_string(),
            sections: sections
                .iter()
                .map(|key| SectionDecl { key: (*key).to_string(), tag: (*key).to_string() })
                .collect(),
            handles: Vec::new(),
            wraps: Vec::new(),
            hooks: Vec::new(),
            summary: None,
            category: None,
        };
        LoadedManifest {
            manifest,
            raw: json!({}),
            dir: PathBuf::from(format!("/tmp/{name}")),
            hash: "h".to_string(),
        }
    }

    /// C0 #143：Runtime 持有注册表，且启动时就有 §8 三条内置任务（永远在场）。
    #[test]
    fn c0_runtime_holds_registry_with_builtin_tasks() {
        let root = scratch("holds");
        let runtime = Runtime::new(RuntimeConfig::new(root.clone(), root.join("artifacts")));
        let snapshot = runtime.registry().snapshot();
        for name in pi_durable::harness::registry::BUILTIN_TASK_NAMES {
            assert!(snapshot.task(name).is_some(), "内置任务 {name} 必须在 Runtime 的注册表里");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// C0 #143：进程扩展 → 注册表条目的投影是纯函数：工具=名牌、段=清单 section key。
    #[test]
    fn c0_project_extension_maps_nameplates_and_sections() {
        let spec = project_extension(
            &loaded("demo", &["preamble", "skills"]),
            &["echo".to_string(), "tool:foo".to_string()],
        );
        assert_eq!(spec.name(), "demo");
        assert_eq!(
            spec.tools().iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            vec!["echo", "tool:foo"],
            "工具来自握手名牌"
        );
        assert_eq!(
            spec.sections().iter().map(|s| s.key.clone()).collect::<Vec<_>>(),
            vec!["preamble", "skills"],
            "段来自清单 section key"
        );
    }
}

/// aspect 声明名的单一来源判据（review-standards 坏味道 5）。
///
/// 作者面（ExtendSDK 的 `aspects_for_*`）与内核枚举（registry 的 `declared_names`）是
/// 同一份清单的两面；进程外 SDK 不许依赖内核，所以镜像留在 SDK 侧 —— 这条判据钉住两边
/// 一致：内核加一个 aspect，这里必须红。
#[cfg(test)]
mod aspect_source_tests {
    use nous_ext_sdk::manifest::ManifestWrap;
    use pi_durable::harness::registry::{SectionAspect, ToolAspect};

    #[test]
    fn aspect_names_match_the_kernel_enums() {
        assert_eq!(
            ManifestWrap::aspects_for_tool(),
            ToolAspect::declared_names(),
            "工具 aspect 清单与内核枚举一致"
        );
        assert_eq!(
            ManifestWrap::aspects_for_section(),
            SectionAspect::declared_names(),
            "段 aspect 清单与内核枚举一致"
        );
    }

    /// 名字 ↔ 枚举往返：`from_decl(declared_names)` 全中，`as_str` 指回去；未知名拒。
    #[test]
    fn declared_names_round_trip() {
        for name in ToolAspect::declared_names() {
            let aspect = ToolAspect::from_decl(name, None).expect("已知名可解析");
            assert_eq!(aspect.as_str(), *name);
        }
        for name in SectionAspect::declared_names() {
            let aspect = SectionAspect::from_decl(name, None).expect("已知名可解析");
            assert_eq!(aspect.as_str(), *name);
        }
        assert!(ToolAspect::from_decl("bogus", None).is_none());
        assert!(SectionAspect::from_decl("bogus", None).is_none());
    }
}
