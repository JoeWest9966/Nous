//! 组装根：server 构造 ProviderRegistry / ToolRegistry，交给 sessions。
//!
//! 这里只做「装配 + 传参」：provider 的认证/模型绑定在 `nous-runtime`，工具实现在
//! `nous-tools`，轮次编排在 `nous-sessions`。server 不实现任何一家的业务状态。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi_ai::tool::AgentTool;
use pi_ai::{Api, Model};
use pi_durable::actor::Actor;
use nous_runtime::{ProviderRegistry, ValueSource};
use nous_sessions::turn::{
    AbortWatcher, CallMaterials, HarnessTurnDriver, ToolCallEnv, TurnDriver, TurnRuntime,
};
use nous_tools::tools::tool_context::ExecutionToolContext as ToolsExecutionToolContext;
use nous_tools::{EnvBridge, OsExecutionEnv};

use crate::error::Result;
use nous_device::{ModelItem, ModelRef, ModelsResponse};

/// #51 钉死的假回复。测试与生产共用同一个常量，避免两边各写一份然后漂移。
///
/// 模型 id 的**定义**搬到了 `pi-ai`（`FauxProvider` 在那里，点火路径也要用同一个
/// id）；这里只转出去，让既有调用点一个字都不用改。
pub use pi_ai::FAUX_MODEL_ID;
pub const FAUX_REPLY: &str = "provider=faux model=echo（假回复，别当真）";

/// `NOUS_PROVIDER` 的取值。除 `faux` 外一律走真装配。
pub fn provider_kind(values: &dyn ValueSource) -> &'static str {
    match values.env("NOUS_PROVIDER").as_deref() {
        Some("faux") => "faux",
        _ => "real",
    }
}

/// #70：模型解析的**唯一顺序**：请求体 → 会话 → 编目 default → 503。
///
/// 会话里的 model 是 wire 的字符串（`<provider>/<modelId>`，第一个 `/` 切开）；
/// 请求体与编目 default 是 `{provider, modelId}`。解析结果只描述「是谁」，
/// 真正的 provider 绑定由组装根持有（这里是 `assemble_with_provider` 注入的那一个）。
pub fn resolve_model_ref(
    body: Option<&nous_device::ModelRef>,
    session: Option<&str>,
    catalog: &ModelsResponse,
) -> Option<nous_device::ModelRef> {
    if let Some(model) = body {
        if !model.provider.is_empty() && !model.model_id.is_empty() {
            return Some(model.clone());
        }
    }
    if let Some(text) = session {
        if let Some((provider, id)) = text.split_once('/') {
            if !provider.is_empty() && !id.is_empty() {
                return Some(nous_device::ModelRef {
                    provider: provider.to_string(),
                    model_id: id.to_string(),
                });
            }
        }
    }
    catalog.default.clone()
}

/// 把 wire 的模型引用变成轮次用的 `pi_ai::Model`。
/// faux 用 `Api::Faux`，真 provider 用 `Api::OpenaiCompletions` 作为协议占位：
/// 本票只决定「用哪个模型」，凭证/端点绑定由组装根的 provider 完成。
pub fn model_from_ref(reference: &nous_device::ModelRef) -> pi_ai::Model {
    let (api, base_url) = if reference.provider == "faux" {
        (pi_ai::Api::Faux, "http://localhost:0")
    } else {
        (pi_ai::Api::OpenaiCompletions, "http://localhost:1")
    };
    pi_ai::Model::new(
        &reference.model_id,
        &reference.model_id,
        api,
        &reference.provider,
        base_url,
    )
}

/// 只给 faux 用的编目：一个 `faux/echo` 模型，没有凭证要求。
pub fn faux_catalog() -> ModelsResponse {
    ModelsResponse {
        default: Some(ModelRef {
            provider: "faux".into(),
            model_id: FAUX_MODEL_ID.into(),
        }),
        items: vec![ModelItem {
            provider: "faux".into(),
            model_id: FAUX_MODEL_ID.into(),
            name: "Faux Echo".into(),
            thinking_levels: Vec::new(),
            context_window: Some(128_000),
            max_tokens: Some(16_384),
            // #129：faux 编目**形状不变** —— 故意留空（不写 `input` 键），与 #129 之前
            // 逐字一致；`input` 只属于真装配那条线。
            input: Vec::new(),
        }],
        catalog: nous_device::CatalogDiagnostics {
            state: "ok",
            source: None,
            path: PathBuf::from(nous_device::DEFAULT_MODELS_FILE),
            fetched_at: None,
            error: None,
        },
    }
}

/// faux 的 provider 实例：固定文本 + 无节流的多帧流，终态 stop。
/// 用 factory 每次现造一条脚本，连发多条消息也都是同一句固定回复（不是一次性队列）。
///
/// `#156`：`NOUS_FAUX_SCENARIO` 换脚本（只认 `docs/faux-scenarios.md` 里那 11 个名字）。
/// 默认一字不变；场景只是验收入口，不进任何产品路径。
fn faux_provider() -> Arc<dyn pi_ai::Provider> {
    use pi_ai::providers::faux::{
        faux_assistant_message, FauxProvider, FauxScript, FauxStep,
    };
    let model = Model::new(
        FAUX_MODEL_ID,
        "Faux Echo",
        Api::Faux,
        "faux",
        "http://localhost:0",
    );
    let script = FauxScript::new();
    match crate::scenarios::from_env().as_deref() {
        // 两条各答一次：客户端要能画「多 assistant message」的先后。
        Some("multi-message") => script.append_responses(vec![
            FauxStep::text("first reply（场景一：第一条 assistant message）"),
            FauxStep::text("second reply（场景一：第二条 assistant message）"),
        ]),
        // 慢流：让「只连不读的客户端」在可观察的时间里把广播缓冲顶满。
        Some("slow-stream") => {
            script.append_responses(vec![FauxStep::factory(|_| {
                faux_assistant_message(
                    "slow stream 场景：一长串字，按 40 token/s 吐出来。".repeat(20),
                    pi_ai::StopReason::Stop,
                )
            })]);
            script.append_responses(vec![FauxStep::factory(|_| {
                faux_assistant_message(FAUX_REPLY, pi_ai::StopReason::Stop)
            })]);
        }
        _ => script.append_responses(vec![FauxStep::factory(|_| {
            faux_assistant_message(FAUX_REPLY, pi_ai::StopReason::Stop)
        })]),
    }
    let script = if crate::scenarios::from_env().as_deref() == Some("slow-stream") {
        FauxScript::with_tokens_per_second(script, 40.0)
    } else {
        script
    };
    FauxProvider::with_models(script, vec![model])
}

/// server 构造好的轮次驱动器，备给路由/命令层使用。
pub struct AssembledRuntime {
    /// 这一台组装根写进 entry / submission 的 actor。
    /// 默认 `system("nous-app")`；将来认证落地只在这里换成 principal 派生的值。
    pub actor: Actor,
    pub driver: Arc<dyn TurnDriver>,
    pub driver_with_sink: Arc<dyn Fn(Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>) -> Arc<dyn TurnDriver> + Send + Sync>,
    pub provider_registry: ProviderRegistry,
    pub watcher: Arc<AbortWatcher>,
    pub tool_names: Vec<String>,
    /// #51：只影响 `/v1/models` 与 capabilities，不参与轮次语义。
    pub models: ModelsResponse,
    pub provider_kind: &'static str,
    /// #171：这个进程**现在真的能发消息**（faux，或至少绑上了一个带模型的真供应商）。
    /// 不是「这段代码存在」：没装配运行时 / 密钥全解不出来时是 `false`。
    pub provider_configured: bool,
    /// #70：一轮结束时广播它的 submission id。waitMs 等的是这个信号，不是 sleep 轮询。
    pub completions: tokio::sync::broadcast::Sender<(i64, serde_json::Value)>,
}

/// 从宿主配置和环境变量构造注册表。
///
/// - `ProviderRegistry::default()` 装四种内置协议工厂；
/// - `ToolRegistry` 是工具名 → `AgentTool` 的具名槽，用本地文件系统执行环境；
/// - `TurnRuntime` 把两张表交给 sessions，轮次循环只在那里。
pub fn assemble(
    cwd: impl AsRef<Path>,
    values: &dyn ValueSource,
    session: Arc<pi_durable::session::Session>,
    // #159：扩展运行时（组装根在 `main` 里先装配扩展再调这里；`None` = 不接 hook 帧）。
    ext: Option<Arc<library_extend::Runtime>>,
) -> Result<AssembledRuntime> {
    assemble_in(cwd, values, session, nous_env::ELEMENTS.resolve(), ext)
}

/// 同 [`assemble`]，但元素库的位置由调用方给定（测试用临时库，生产走 `NOUS_ELEMENTS`）。
pub fn assemble_with_elements(
    cwd: impl AsRef<Path>,
    values: &dyn ValueSource,
    session: Arc<pi_durable::session::Session>,
    elements: impl AsRef<Path>,
    // #159：扩展运行时（`None` = 不接 hook 帧）。
    ext: Option<Arc<library_extend::Runtime>>,
) -> Result<AssembledRuntime> {
    assemble_in(cwd, values, session, elements.as_ref().to_path_buf(), ext)
}

fn assemble_in(
    cwd: impl AsRef<Path>,
    values: &dyn ValueSource,
    session: Arc<pi_durable::session::Session>,
    elements: PathBuf,
    // #159：扩展运行时 —— generation hook 帧路由从它建（`None` = `NoGenerationHooks`，
    // 行为同接线前）。
    ext: Option<Arc<library_extend::Runtime>>,
) -> Result<AssembledRuntime> {
    // 构造点：模型注册表从宿主配置解析，工具注册表从本地执行环境装箱。
    // 轮次运行时拿走这两张表，server 保留句柄供编目/诊断使用。
    let mut registry: ProviderRegistry = nous_runtime::ProviderRegistry::default();
    // 模型入口组优先：元素库里有 `element-models` 组就用它的组/包投影当宿主配置
    // （provider 键 / baseUrl / apiKey 引用 / models[]）；没有组就退回空配置，
    // 行为与没有这条线时一致（编目空表 + 凭证链只认 auth.json / env）。
    //
    // #129：读一次盘拿到**整份投影**（`config` + `default` + `items`）。编目、
    // 盘上那只眼、供应商配置三者同源 —— 不许为了一个 `default` 再扫一遍元素库。
    let (config, elements_note, elements_default, elements_items) =
        elements_projection_at(elements.clone());
    let config = config.unwrap_or_else(nous_runtime::RuntimeConfig::default);
    if let Some(note) = elements_note {
        eprintln!("nous-server: model catalog: {note}");
    }
    // `NOUS_PROVIDER=faux` 时进入验收模式：跳过真凭证解析，用一个固定脚本的 provider。
    // 只在 runtime 的组装根里做一次，路由和消息层完全不认识 provider。
    let kind = provider_kind(values);
    let (models, diagnostics) = if kind == "faux" {
        // 显式入口：不看凭证、不解析真供应商；只挂一个 faux/echo。
        let model = Model::new(
            FAUX_MODEL_ID,
            "Faux Echo",
            Api::Faux,
            "faux",
            "http://localhost:0",
        );
        registry.declare(nous_runtime::ProviderDeclaration {
            id: "faux".into(),
            models: vec![model],
            api_key_env: None,
            requires_auth: false,
        });
        eprintln!("nous-server: {FAUX_REPLY}");
        (Vec::<Model>::new(), Vec::<String>::new())
    } else {
        config.catalog(&registry, values)
    };
    for note in diagnostics {
        eprintln!("nous-server: model catalog: {note}");
    }
    let base_cwd = cwd.as_ref().to_path_buf();
    // #172：会话级执行面（`machine` / `cwd`）从 durable 读；组装根只需要元素库根与
    // data 根（元素里的 `privateKeyRef` → `credentials.json`）。
    let data_root = values
        .env("NOUS_DATA")
        .filter(|root| !root.trim().is_empty())
        .map(PathBuf::from);
    let env = Arc::new(OsExecutionEnv::with_cwd(base_cwd.clone()));
    let tool_ctx = ToolsExecutionToolContext::new(
        env.clone(),
        Some(env.clone() as Arc<dyn nous_tools::file_mutation_queue::MutatingEnv>),
    );
    let mut tools: BTreeMap<String, Arc<dyn AgentTool>> = BTreeMap::new();
    tools.insert(
        "read".into(),
        nous_tools::tools::create_read_tool(&tool_ctx, None),
    );
    tools.insert(
        "bash".into(),
        nous_tools::tools::create_bash_tool(&tool_ctx, None),
    );
    tools.insert(
        "grep".into(),
        nous_tools::tools::create_grep_tool(&tool_ctx, None),
    );
    tools.insert(
        "find".into(),
        nous_tools::tools::create_find_tool(&tool_ctx, None),
    );
    tools.insert(
        "ls".into(),
        nous_tools::tools::create_ls_tool(&tool_ctx, None),
    );
    // #161 2a：Code Mode（`codemode` 工具，callers=model、replay=safe）。只在
    // `NOUS_CODEMODE_HOST` 指到宿主脚本时注册（没配 = 功能关着，模型看不见它）。
    // 真执行走 `CodeModeBackend` 状态机（with_codemode），这里的占位只提供声明面。
    let codemode_spawner: Option<Arc<dyn nous_sessions::codemode::HostSpawner>> = values
        .env("NOUS_CODEMODE_HOST")
        .filter(|host| !host.is_empty())
        .map(|host| {
            let node = values
                .env("NOUS_CODEMODE_NODE")
                .filter(|node| !node.is_empty())
                .unwrap_or_else(|| "node".to_string());
            Arc::new(nous_sessions::codemode::NodeHostSpawner::new(
                PathBuf::from(node),
                PathBuf::from(host),
            )) as Arc<dyn nous_sessions::codemode::HostSpawner>
        });
    if codemode_spawner.is_some() {
        tools.insert(
            nous_sessions::codemode::CODEMODE_TOOL.to_string(),
            nous_sessions::codemode::CodemodeStubTool::arc(),
        );
    }
    let actor = Actor::system("nous-app");
    let tool_names: Vec<String> = tools.keys().cloned().collect();
    let driver_session = session.clone();
    // #161 2a：codemode 的声明面（callers=model、replay=safe）在这里进 ToolSet ——
    // `ToolSet::from` 只给缺省声明（both/unsafe），对 codemode 是错的。
    let mut driver_tools = nous_sessions::turn::ToolSet::from(tools);
    if let Some(spawner) = &codemode_spawner {
        driver_tools.insert_declared(
            nous_sessions::codemode::CODEMODE_TOOL,
            nous_sessions::codemode::CodemodeStubTool::arc(),
            pi_durable::harness::registry::ToolDecl::new(
                nous_sessions::codemode::CODEMODE_TOOL,
            )
            .with_callers(pi_durable::harness::registry::Callers::model_only())
            .with_replay(pi_durable::tasks::effect::Replay::Safe),
        );
        // #161 阶段 4：`models.*` 的内部工具（`pi.codemode.models.classify` /
        // `…generateImages`）——`callers:["tools"]`、隐藏声明，模型面看不见；
        // Code Mode 的嵌套调用按名字解析到它们。能力缺席时执行返回真实错误
        // （`unsupported_capability`），不伪造。
        nous_sessions::codemode::models::register(&mut driver_tools);
        let _ = spawner;
    }
    let driver_tools = Arc::new(driver_tools);
    // 真装配的供应商从元素组的投影里建：密钥引用在这里解成值，解不出来的供应商
    // 被跳选（日志点名），一个都没成就退回离线 provider（轮次会失败，不假装有回答）。
    let (real_provider, provider_notes) = if kind == "faux" {
        (None, Vec::new())
    } else {
        crate::providers::build(&config, &registry, values)
    };
    for note in provider_notes {
        eprintln!("nous-server: provider: {note}");
    }
    let faux_or_offline: Arc<dyn pi_ai::Provider> = if kind == "faux" {
        faux_provider()
    } else {
        real_provider.clone().unwrap_or_else(|| {
            eprintln!(
                "nous-server: provider: 没有可用的真供应商（元素包的 apiKey 引用都解不出来），\
                 轮次会走离线 provider，不会有回答"
            );
            crate::runtime::offline_provider()
        })
    };
    // #129：真装配的清单 = **元素组投影 ∩ 已绑定供应商**。
    //
    // 两个方向都不能少：
    // - 用已绑定集合过滤 —— 解不出密钥被跳选的供应商不在清单里（点了也 503，
    //   清单不许骗人）。
    // - 字段取自元素组投影 —— `input` / `thinkingLevels` / `contextWindow` 与
    //   `GET /v1/models/elements` 同一个出处（同一个模型在两条数据面上不会给出两套能力位）。
    //
    // 反悔点：`PUT /v1/default` 设一个「在场但没密钥」的模型时 `/v1/models` 里看不见它。
    // 要「全集可见 + 密钥状态标注」是给 `items[]` 加 `credentialState` 字段的新票，本票不预支。
    //
    // **一条供应商都没绑上时必须回诚实空表**：这时 `faux_or_offline` 是离线 provider
    // （`FauxProvider::new()`），拿它的 `models()` 当清单会凭空造出一个 faux 模型，
    // 而那台机器根本答不了。
    //
    // `default` 是元素组写在盘上的那个（盘上真相），但**必须真的在清单里** —— 否则回
    // `null`：一个指向不可用供应商的 `default` 被客户端当默认模型发下去就是一次必定的 503。
    let catalog = if kind == "faux" {
        let _ = models;
        faux_catalog()
    } else {
        let bound: Vec<String> = real_provider
            .as_deref()
            .map(|provider| {
                provider
                    .models()
                    .iter()
                    .map(|model| format!("{}/{}", model.provider, model.id))
                    .collect()
            })
            .unwrap_or_default();
        crate::providers::catalog_of_bound_models(
            &elements_items,
            &bound,
            elements_default,
            elements.join("groups"),
        )
    };
    // #171：capabilities 的 `configured` 必须回答「现在能不能答」，不是「kind 是不是
    // faux」。真装配下「有绑定的供应商 + 编目里至少一条可选模型」才叫能答；否则
    // `/messages` 会在受理前 503（没有可用模型）。
    let provider_configured = kind == "faux" || (real_provider.is_some() && !catalog.items.is_empty());
    // #54：actor 从组装根显式传进每一条 driver（包括带 SSE sink 的那条），
    // 不经全局/线程局部。#51 的 provider 工厂语义原样保留：factory 每次现造脚本，
    // 连发多条消息都是同一句固定回复，不是一次性队列。
    let driver_actor = actor.clone();
    // 生产时钟**唯一**的实现（`crates/Nous/Server/src/clock.rs`）；sessions 只消费注入的
    // `Clock`，自己不实现（`scripts/check-dispatcher-clock.sh` 钉着这一点）。
    let driver_clock = crate::clock::system_clock();
    // B5 #142：工具任务每次执行前用 `CallMaterials` 现造环境（`HarnessOptions.env` 的接缝）。
    // 默认 agent cwd 就是装配时的 cwd（行为不变）；换成「每会话一个目录 / 容器」只改这一处。
    let materials: Arc<dyn CallMaterials> = Arc::new(SessionMaterials {
        session: session.clone(),
        cwd: base_cwd.clone(),
        elements: elements.clone(),
        data: data_root,
    });
    let make_driver = Arc::new({
        let providers = faux_or_offline.clone();
        let clock = driver_clock.clone();
        let materials = materials.clone();
        let codemode = codemode_spawner.clone();
        move |sink: Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>| {
            let mut driver = HarnessTurnDriver::new(
                driver_session.clone(),
                TurnRuntime {
                    providers: providers.clone(),
                    tools: driver_tools.clone(),
                    clock: clock.clone(),
                    // #159：进程外扩展的 generation hook 帧路由（未装配 = 不问 hook）。
                    generation_hooks: ext.as_ref().map(|rt| rt.generation_hooks()),
                },
            )
            .with_actor(driver_actor.clone())
            .with_event_sink(sink)
            .with_materials(materials.clone())
            // #160 A：工具链上的 hook 帧（beforeTool gate fail-closed / afterTool）
            // 与扩展工具执行（call_tool_resumed）都从同一个扩展运行时走。
            .with_ext(ext.clone());
            // #161 2a：Code Mode（NOUS_CODEMODE_HOST 已解析成宿主面）。
            if let Some(spawner) = &codemode {
                driver = driver.with_codemode(spawner.clone());
            }
            Arc::new(driver) as Arc<dyn TurnDriver>
        }
    }) as Arc<dyn Fn(Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync>) -> Arc<dyn TurnDriver> + Send + Sync>;
    let driver = make_driver(Arc::new(|_| {}));
    Ok(AssembledRuntime {
        actor,
        driver,
        driver_with_sink: make_driver,
        provider_registry: registry,
        watcher: Arc::new(AbortWatcher::new(nous_sessions::turn::abort_token(&session))),
        tool_names,
        models: catalog,
        provider_kind: kind,
        provider_configured,
        completions: tokio::sync::broadcast::channel(64).0,
    })
}

/// #160 A：一次性装上扩展的工具面（tool hook 链 + 扩展工具执行）。
trait WithExt {
    fn with_ext(self, ext: Option<Arc<library_extend::Runtime>>) -> Self;
}

impl WithExt for HarnessTurnDriver {
    fn with_ext(self, ext: Option<Arc<library_extend::Runtime>>) -> Self {
        match ext {
            Some(ext) => self
                .with_tool_hooks(ext.tool_hooks())
                .with_extension_tools(ext),
            None => self,
        }
    }
}

/// 每调用环境工厂（#172）：会话在 `pi.agent` 里选了哪台机器，工具就在哪台机器上跑。
///
/// 以前这里只有装配时的本地 cwd —— `POST /v1/sessions {machine}` 回包正确、会话行也带
/// 机器名，但 `read/bash` 仍然在本机跑。现在每次执行前读 durable 的 `machine`：
///
/// - `None` = 本机（`LocalExecutionEnv`，行为同接线前）；
/// - `Some(machine)` = `element-ssh` 编目里的机器（`SshExecutionEnv`，私钥引用解成内存
///   PEM）。解析失败 / 编目里没有 → 返回 `Err`，这次调用结算成工具错误；**绝不静默
///   回退本机**。
struct SessionMaterials {
    session: Arc<pi_durable::session::Session>,
    cwd: PathBuf,
    elements: PathBuf,
    data: Option<PathBuf>,
}

#[async_trait::async_trait]
impl CallMaterials for SessionMaterials {
    async fn build(
        &self,
        conversation: i64,
        cwd: Option<&str>,
    ) -> std::result::Result<Option<ToolCallEnv>, String> {
        let spec = pi_durable::session::commands::session_environment(&self.session, conversation)
            .await
            .map_err(|error| format!("读会话执行面失败：{error}"))?;
        let requested_cwd = cwd.map(str::to_string).or(spec.cwd);
        let env: Arc<dyn nous_env::ExecutionEnv> = match spec.machine {
            None => {
                let dir = requested_cwd
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.cwd.clone());
                std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
                Arc::new(nous_env_local::LocalExecutionEnv::new(dir))
            }
            Some(machine) => {
                let resolved = crate::machines::resolve_in(
                    Some(self.elements.as_path()),
                    self.data.as_deref(),
                    &machine,
                )
                .map_err(|error| error.message())?;
                let mut connection = resolved.machine;
                if let Some(cwd) = requested_cwd.as_deref() {
                    connection.cwd = cwd.to_string();
                }
                Arc::new(
                    nous_env_ssh::SshExecutionEnv::new(connection, resolved.pem.as_deref())
                        .map_err(|error| format!("SSH 执行环境起不来：{error}"))?,
                )
            }
        };
        Ok(Some(bound_tools(env)))
    }
}

/// 把内置工具绑定到一份 `ExecutionEnv`（本机 / SSH 同一条装配）。
fn bound_tools(env: Arc<dyn nous_env::ExecutionEnv>) -> ToolCallEnv {
    let bridge = Arc::new(EnvBridge::new(env.clone()));
    let tool_ctx = ToolsExecutionToolContext::new(bridge.clone(), Some(bridge.clone()));
    let mut tools: BTreeMap<String, Arc<dyn AgentTool>> = BTreeMap::new();
    tools.insert("read".into(), nous_tools::tools::create_read_tool(&tool_ctx, None));
    tools.insert("bash".into(), nous_tools::tools::create_bash_tool(&tool_ctx, None));
    tools.insert("grep".into(), nous_tools::tools::create_grep_tool(&tool_ctx, None));
    tools.insert("find".into(), nous_tools::tools::create_find_tool(&tool_ctx, None));
    tools.insert("ls".into(), nous_tools::tools::create_ls_tool(&tool_ctx, None));
    ToolCallEnv { env, tools }
}

/// 用一个 faux provider 组装一套可跑的轮次（测试/离线用）。
pub fn assemble_with_provider(
    providers: Arc<dyn pi_ai::Provider>,
    tools: Arc<BTreeMap<String, Arc<dyn AgentTool>>>,
    session: Arc<pi_durable::session::Session>,
) -> AssembledRuntime {
    let registry = ProviderRegistry::default();
    let runtime = TurnRuntime {
        providers,
        tools: Arc::new(nous_sessions::turn::ToolSet::from((*tools).clone())),
        // 判据也用生产那份时钟：partial 的节拍要真的走（虚拟表会让「星在跳」永远不发生）。
        clock: crate::clock::system_clock(),
        // 假 provider 判据不接扩展运行时（避免依赖 exts 产物）；hook 帧的进程级判据在
        // `tests/extension_hook_frames.rs` 里从真运行时走。
        generation_hooks: None,
    };
    let tool_names = runtime.tools.names();
    let watcher = Arc::new(AbortWatcher::new(nous_sessions::turn::abort_token(&session)));
    AssembledRuntime {
        actor: Actor::system("nous-app"),
        driver: Arc::new(HarnessTurnDriver::new(session.clone(), runtime.clone()).with_actor(Actor::system("nous-app"))),
        driver_with_sink: Arc::new(move |sink| {
            Arc::new(HarnessTurnDriver::new(session.clone(), runtime.clone())
                .with_actor(Actor::system("nous-app"))
                .with_event_sink(sink)) as Arc<dyn TurnDriver>
        }),
        provider_registry: registry,
        watcher,
        tool_names,
        models: faux_catalog(),
        provider_kind: "faux",
        provider_configured: true,
        completions: tokio::sync::broadcast::channel(64).0,
    }
}

/// 元素库的模型入口组 → 宿主 `RuntimeConfig`。组不存在 / 私库打不开 → `(None, None)`。
/// 密钥只在这里保持 `$ENV` / `!cmd` 引用字符串；展开发生在 runtime 的凭证链里。
///
/// #129：一次扫盘同时交出三样 —— 供应商配置、盘上那只眼（`default`）、以及元素组的
/// `items[]` 投影（`/v1/models` 的字段就取它，与 `/v1/models/elements` 同源）。
/// 为了一个 `default` 再扫一遍元素库是两条真相。
fn elements_projection_at(
    root: PathBuf,
) -> (
    Option<nous_runtime::RuntimeConfig>,
    Option<String>,
    Option<nous_device::ModelRef>,
    Vec<element_models::ModelItem>,
) {
    let empty = (None, None, None, Vec::new());
    let Ok(repo) = nous_repo::Repo::open(root) else {
        return empty;
    };
    let (Ok(groups), Ok(packages)) = (
        element_core::scan(&repo, element_core::Kind::Groups),
        element_core::scan(&repo, element_core::Kind::Packages),
    ) else {
        return empty;
    };
    let Some(group) = element_models::find_group(&groups.items) else {
        return empty;
    };
    let snapshot = element_models::load(group, &packages.items);
    let models_config = element_models::runtime_config(group, &packages.items);
    let note = format!(
        "elements group `{}`: {} providers / {} models",
        group.id,
        models_config.providers.len(),
        models_config.providers.values().map(|p| p.models.len()).sum::<usize>(),
    );
    let default = snapshot.default.map(|model| nous_device::ModelRef {
        provider: model.provider,
        model_id: model.model_id,
    });
    (
        Some(nous_runtime::RuntimeConfig {
            models: models_config,
            credentials: Default::default(),
            settings: Default::default(),
        }),
        Some(note),
        default,
        snapshot.items,
    )
}

/// 进程环境变量的只读视图。宿主显式传进来，runtime 自己不读环境。
pub struct ProcessEnvValues;
impl ValueSource for ProcessEnvValues {
    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

/// 离线/测试用的 provider。生产走 [`crate::providers::build`] 绑定真实供应商。
pub fn offline_provider() -> Arc<dyn pi_ai::Provider> {
    pi_ai::providers::faux::FauxProvider::new(pi_ai::providers::faux::FauxScript::new())
}
