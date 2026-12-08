//! 进程内的装配点：数据源 + 广播通道，以及「一次提交 → 这个会话的订阅者」这一跳。
//!
//! 生产里 `advance` 由 `pi_durable::session::Session` 的 `CommitObserver` 同步调用。
//! 那一层不许 await（上游契约），所以这里整条路径是同步的：投影 → `broadcast::send`。
//! 合帧在连接侧（[`crate::coalesce`]），不在提交侧 —— 提交侧攒帧会让「工具启动」晚到。

use std::sync::Arc;

use pi_durable::session::publish::{CommitChange, CommitPublication, DocumentCommitChange};
use nous_wire::RemoteEvent;

use crate::commands::{CommandSource, DurableCommands, ReadOnlyCommands};
use crate::runtime::AssembledRuntime;
use crate::error::Result;
use crate::hub::Hub;
use crate::observer::SessionObserver;
use crate::project;
use crate::source::{ImportedSource, SessionSource};

/// 插件库路径（启动与 #110 只读 refs 共用这一份推导，不许两处漂移）。
/// `NOUS_PLUGINS_DB` 显式给；缺省和 `NOUS_DB` 同目录（systemd 的 WorkingDirectory 是
/// /srv/nous/work，落 cwd 会把数据写到工作目录而不是数据目录）。
pub fn plugins_db_path(db: &str) -> std::path::PathBuf {
    match std::env::var("NOUS_PLUGINS_DB") {
        Ok(path) if !path.trim().is_empty() => std::path::PathBuf::from(path),
        _ => {
            let path = std::path::Path::new(db);
            match path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                Some(parent) => parent.join("nous-plugins.db"),
                None => std::path::PathBuf::from("nous-plugins.db"),
            }
        }
    }
}

/// 路由共享的状态。
pub struct AppState {
    source: Arc<dyn SessionSource>,
    commands: Arc<dyn CommandSource>,
    hub: Arc<Hub>,
    models: nous_device::ModelsResponse,
    /// #79：最近一次远端刷新的编目（成功时才写，失败保留旧表）。
    refreshed: std::sync::Mutex<Option<nous_device::ModelsResponse>>,
    /// #65：模型编目的来源快照（`NOUS_MODELS` / `NOUS_MODELS_FILE`），由入口读一次。
    catalog_env: nous_device::CatalogEnvironment,
    /// 显式注入的编目（faux 验收 / 测试快照）优先于文件来源。
    injected_models: bool,
    runtime: std::sync::Mutex<Option<Arc<AssembledRuntime>>>,
    /// `capabilities.services[engine].base` 的单一来源：环境变量优先，绑定后由 `main` 覆盖。
    origin: String,
    /// #57：点火路径的装配（store + 同一个 Session + 模板读取）。未装配的测试路由回 503。
    /// 多库（#176）：默认库那份（`Arc`，与 `DatabaseRuntime.triggers` 同一份）。
    triggers: Option<Arc<trigger_core::TriggerRuntime>>,
    /// #77：镜像缓存根（`data/upstream/<name>/`）。`None` = 没有 data 根，上游路由如实报错。
    /// **全局**（头像 / 上游镜像）：与凭证值文件分家（#178 边界）。
    upstream_data: Option<std::path::PathBuf>,
    /// #103 / #178：元素凭证值文件的家（`<dir>/credentials.json`）。
    /// 每库一份（`databases/<id>/`），`main` 设成默认库的目录；`None` = 回落 `upstream_data`
    /// （旧测试 / 只读装配仍按 `NOUS_DATA/credentials.json`）。
    credentials_data: Option<std::path::PathBuf>,
    /// #101：头像上游基地址。`None` = 生产的 `https://github.com`；测试注入本地假上游。
    avatar_base: Option<String>,
    /// #75：四套私库（presets / skills / prompts / extend）的读写与发布面。
    repos: std::collections::BTreeMap<String, std::sync::Arc<nous_repo::Repo>>,
    /// #76：变体绑定表路径（skills / extend）。
    variant_tables: std::collections::BTreeMap<String, std::path::PathBuf>,
    /// #60：模板私库 + 修订表的装配来源（整段串行锁在插件里）。按 env 的路径解析，进程内不留 map。
    presets: Option<nous_presets_admin::routes::Sources>,
    /// #62：stats 的只读句柄（两个库路径）。没有装配时端点回 409，不假装空数据。
    /// #62/搬家：data-manager 插件的只读句柄（两个库路径）。
    stats: Option<data_data_manager::routes::Paths>,
    /// #110：插件库路径（只读 refs 用；真正的写者仍是 `TriggerRuntime` 持有的 Store）。
    plugins_db: Option<std::path::PathBuf>,
    /// #81：扩展运行时。只有一个入口可 spawn 扩展子进程，装配一次后由端点读观测。
    ext: Option<Arc<library_extend::Runtime>>,
    /// #84：扩展源码管理面（私库根 + 垃圾站）。运行时装配时一并注入。
    ext_admin: Option<library_extend::AdminStore>,
    /// #61：组合名册的盘面根 + 触发器名册根。未装配的测试路由回 409（不是空 200）。
    combos: Option<nous_combos::ComboStore>,
    /// #82：试跑判定用的注入时钟与「时钟许可」这一外部事实，生产由 `main` 装配一次。
    combo_action: Option<nous_combos::Clock>,
    /// #123：附件库（`<data>/resources/`）。`None` = 这个进程没装配存储：
    /// `/v1/resources*` 回 503、`capabilities.resources.upload` 为 false（不说谎）。
    resources: Option<Arc<nous_sessions::resources::ResourceStore>>,
    /// #160 C：signal 定义表（名字 / 版本 / schema / `migrate` / 归属的唯一解析来源）。
    /// 默认是空表：`POST /v1/tasks/:id/signal` 对没注册的名字退回请求体自带的 version / schema
    /// （扩展外置形态）；宿主 / 判据装配定义后按名字查表。
    signals: Arc<pi_durable::tasks::signals::StaticSignalRegistry>,
    /// 模块运行时覆盖集（L2）：一份 RwLock，启动读一次盘，所有 handler 共享。
    module_toggles: Arc<nous_device::toggles::ModuleToggles>,
    /// 启动期折好的 (method, path) → module 表，middleware 请求期只查它。
    route_owners: Arc<crate::module_toggles::RouteOwners>,
    /// 多库（#176/#180）：`dbId → DatabaseRuntime`。**运行期可变**（建库即开即用 / 删库
    /// 下线）：用 `RwLock` 而不是整份换 `Arc<BTreeMap>`，因为 `for_database` 造的按库视图只
    /// `clone` 这一个 `Arc` 就与宿主共享同一张库表。
    databases:
        Arc<std::sync::RwLock<std::collections::BTreeMap<String, Arc<crate::databases::DatabaseRuntime>>>>,
    /// #180：运行期开库器（建库 / 改名后的新 id 要在**不重启**的情况下接进库表）。
    /// `None` = 只读装配 / 测试 router：那时建库只进清单，scoped 路由如实回 503。
    opener: Option<Arc<crate::databases::DatabaseOpener>>,
    /// 库清单引擎（`data-databases`，一份进程一份）。`GET/POST/PATCH/DELETE /v1/databases`
    /// 的宿主句柄；`None` = 未装配（测试 router / 只读装配）。
    databases_engine: Option<Arc<std::sync::Mutex<data_databases::Databases>>>,
    /// 默认库 id（旧路由的别名解析目标）。多库装配后是 `default`；未装配也是 `default`。
    default_db: String,
    /// 多库（#177）：判据注入的「库 id → 一份按库解析好的 `AppState` 视图」。
    /// 生产路径不用它（路由从 `databases` 的 `DatabaseRuntime` 现造视图）；只有
    /// `router()` 的等价性 / 隔离判据需要两份**轻量**的库状态（真 `durable` / 假源），
    /// 不想为了测路由去装一套真 `AssembledRuntime`。`rebuild` 会带上它；`for_database`
    /// 造的视图把这一栏清空（视图里不再挂库表，避免自引用）。
    db_views: std::collections::BTreeMap<String, Arc<AppState>>,
}

impl AppState {
    /// 从一个已装配的 `AppState` 派生出只改一个（或几个）字段的新值。
    ///
    /// #123 review K8：原来的 `with_*` 各有 20 行字段复制，加一个字段要在每处各补一行；
    /// 这里把「逐个 clone 到新值」收成唯一一处。`refreshed` / `runtime` 是 `Mutex`，
    /// **先拿锁 clone 里面那份内容**（不是 clone 锁本身），这样两边状态一致、不共享锁。
    /// `route_owners` 按原来每一个调用点的语义保持（默认重建或沿用）。
    fn rebuild(&self, f: impl FnOnce(&mut Self)) -> Arc<Self> {
        let mut next = Self {
            source: self.source.clone(),
            commands: self.commands.clone(),
            hub: self.hub.clone(),
            models: self.models.clone(),
            refreshed: std::sync::Mutex::new(
                self.refreshed.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            ),
            catalog_env: self.catalog_env.clone(),
            injected_models: self.injected_models,
            runtime: std::sync::Mutex::new(
                self.runtime.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            ),
            origin: self.origin.clone(),
            triggers: self.triggers.clone(),
            upstream_data: self.upstream_data.clone(),
            credentials_data: self.credentials_data.clone(),
            avatar_base: self.avatar_base.clone(),
            repos: self.repos.clone(),
            variant_tables: self.variant_tables.clone(),
            presets: self.presets.clone(),
            stats: self.stats.clone(),
            plugins_db: self.plugins_db.clone(),
            ext: self.ext.clone(),
            ext_admin: self.ext_admin.clone(),
            combos: self.combos.clone(),
            combo_action: self.combo_action.clone(),
            resources: self.resources.clone(),
            signals: self.signals.clone(),
            module_toggles: self.module_toggles.clone(),
            route_owners: self.route_owners.clone(),
            databases: self.databases.clone(),
            opener: self.opener.clone(),
            databases_engine: self.databases_engine.clone(),
            default_db: self.default_db.clone(),
            db_views: self.db_views.clone(),
        };
        f(&mut next);
        Arc::new(next)
    }

    pub fn new(
        source: Arc<dyn SessionSource>,
        commands: Arc<dyn CommandSource>,
        hub: Arc<Hub>,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            commands,
            hub,
            models: nous_device::ModelsResponse::default(),
            refreshed: std::sync::Mutex::new(None),
            catalog_env: nous_device::CatalogEnvironment::from_env(),
            injected_models: false,
            runtime: std::sync::Mutex::new(None),
            origin: std::env::var("NOUS_ORIGIN")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "http://127.0.0.1:4789".to_string()),
            triggers: None,
            upstream_data: std::env::var_os("NOUS_DATA").map(std::path::PathBuf::from),
            credentials_data: None,
            avatar_base: None,
            repos: crate::repos::from_env(),
            variant_tables: crate::repos::variant_tables_from_env(),
            presets: None,
            stats: None,
            plugins_db: None,
            ext: None,
            ext_admin: None,
            combos: None,
            combo_action: None,
            resources: None,
            signals: Arc::new(pi_durable::tasks::signals::StaticSignalRegistry::empty()),
            module_toggles: Arc::new(nous_device::toggles::ModuleToggles::default()),
            route_owners: Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations())),
            databases: Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::new())),
            opener: None,
            databases_engine: None,
            default_db: "default".to_string(),
            db_views: std::collections::BTreeMap::new(),
        })
    }

    /// 把 presets 写者接上（main 装配一次；测试按临时目录注入）。
    pub fn with_presets(self: Arc<Self>, sources: nous_presets_admin::routes::Sources) -> Arc<Self> {
        self.rebuild(|this| {
            this.presets = Some(sources);
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    pub fn presets(&self) -> Option<&nous_presets_admin::routes::Sources> {
        self.presets.as_ref()
    }

    /// 只读装配：读端点可用，写端点一律 409（不假装能写）。
    pub fn read_only(source: Arc<dyn SessionSource>) -> Arc<Self> {
        Self::new(source.clone(), ReadOnlyCommands::new(source), Hub::new())
    }

    /// 读 + 写都接在**同一份库**上。写走 `Session`，`CommitObserver` 挂到同一个 hub ——
    /// 提交落库后帧立刻进 SSE，端点不用自己补发。
    pub fn durable_with_commands(
        source: Arc<dyn SessionSource>,
        commands: Arc<dyn CommandSource>,
    ) -> Arc<Self> {
        Self::new(source, commands, Hub::new())
    }

    pub fn durable(path: impl AsRef<std::path::Path>) -> Result<Arc<Self>> {
        let path = path.as_ref();
        // 先开写后端：空路径由它的迁移建表（`ImportedSource::open` 会立刻读一次，
        // 文件还不存在时先读会报 "unable to open database file"）。
        let commands = DurableCommands::open(path)?;
        let source = ImportedSource::open(path)?;
        let state = Arc::new(Self {
            source,
            commands: commands.clone(),
            hub: Hub::new(),
            models: nous_device::ModelsResponse::default(),
            refreshed: std::sync::Mutex::new(None),
            catalog_env: nous_device::CatalogEnvironment::from_env(),
            injected_models: false,
            runtime: std::sync::Mutex::new(None),
            origin: std::env::var("NOUS_ORIGIN")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "http://127.0.0.1:4789".to_string()),
            triggers: None,
            upstream_data: std::env::var_os("NOUS_DATA").map(std::path::PathBuf::from),
            credentials_data: None,
            avatar_base: None,
            repos: crate::repos::from_env(),
            variant_tables: crate::repos::variant_tables_from_env(),
            presets: None,
            stats: None,
            plugins_db: None,
            ext: None,
            ext_admin: None,
            combos: None,
            combo_action: None,
            resources: None,
            signals: Arc::new(pi_durable::tasks::signals::StaticSignalRegistry::empty()),
            module_toggles: Arc::new(nous_device::toggles::ModuleToggles::default()),
            route_owners: Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations())),
            databases: Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::new())),
            opener: None,
            databases_engine: None,
            default_db: "default".to_string(),
            db_views: std::collections::BTreeMap::new(),
        });
        commands.attach(SessionObserver::new(state.hub.clone(), state.source.clone()));
        Ok(state)
    }

    /// 用默认 `Hub` 的只读装配（判据里读快照/SSE 用）。
    pub fn with_source(source: Arc<dyn SessionSource>) -> Arc<Self> {
        Self::read_only(source)
    }

    pub fn source(&self) -> &Arc<dyn SessionSource> {
        &self.source
    }

    pub fn commands(&self) -> &Arc<dyn CommandSource> {
        &self.commands
    }

    /// 只读投影（origins / unread）用的 `Session`：只读装配没有。
    pub fn durable_session(&self) -> Option<Arc<pi_durable::session::Session>> {
        self.commands.session()
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// 多库（#176）：用本库同一个 `Hub`（观察者与 SSE 订阅必须同一份，否则帧分叉）。
    pub fn with_hub(self: Arc<Self>, hub: Arc<Hub>) -> Arc<Self> {
        self.rebuild(|this| this.hub = hub.clone())
    }

    /// #160 C：signal 定义表。装配根 / 判据往里装定义，`POST /v1/tasks/:id/signal` 按名查它。
    pub fn signals(&self) -> &Arc<pi_durable::tasks::signals::StaticSignalRegistry> {
        &self.signals
    }

    /// 换入一份 signal 定义表（宿主装配一次；判据注入带 `migrate` 的定义）。
    pub fn with_signal_registry(
        self: Arc<Self>,
        registry: Arc<pi_durable::tasks::signals::StaticSignalRegistry>,
    ) -> Arc<Self> {
        self.rebuild(|this| this.signals = registry.clone())
    }

    /// 换入真编目：默认 catalog 是空的，宿主填进来才有内容。
    pub fn with_models(self: Arc<Self>, models: nous_device::ModelsResponse) -> Arc<Self> {
        self.source.set_model_levels(&models);
        self.rebuild(|this| {
            this.models = models;
            this.injected_models = true;
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// 最近一次远端刷新的编目优先；没有就回静态来源的那份。
    pub fn models(&self) -> nous_device::ModelsResponse {
        self.refreshed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .unwrap_or_else(|| self.models.clone())
    }

    /// 只看远端刷新那一份（没有就是 None），给路由判断要不要读文件来源。
    pub fn refreshed_models(&self) -> Option<nous_device::ModelsResponse> {
        self.refreshed.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 远端刷新成功后换入新编目；失败不调用，旧表原样保留。
    pub fn set_models(&self, models: nous_device::ModelsResponse) {
        *self.refreshed.lock().unwrap_or_else(|p| p.into_inner()) = Some(models);
    }

    pub fn injected_models(&self) -> bool {
        self.injected_models
    }

    /// 换入编目来源快照（测试/入口一次性注入；运行时不读全局环境）。
    pub fn with_catalog_env(self: Arc<Self>, catalog_env: nous_device::CatalogEnvironment) -> Arc<Self> {
        self.rebuild(|this| {
            this.catalog_env = catalog_env;
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    pub fn catalog_env(&self) -> &nous_device::CatalogEnvironment {
        &self.catalog_env
    }

    /// `NOUS_ORIGIN` 优先；绑到实际端口后由 `main` 用真地址覆盖。
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// 绑定完成后把实际监听地址告诉 state；返回新的 `Arc` 供 router 使用。
    pub fn with_origin(self: Arc<Self>, origin: impl Into<String>) -> Arc<Self> {
        let origin = origin.into();
        if origin == self.origin { return self; }
        self.rebuild(|this| {
            this.origin = origin;
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// 启动时处理孤儿：走**已经持有的那个写者**，不另开 `Session`。
    ///
    /// #113：回 [`nous_sessions::commands::ScanOutcome`]（abandoned 数 + 接管清单）；
    /// `now_ms` 由 `main` 注入（这里不读时钟）。
    pub async fn reclaim_orphans(
        &self,
        now_ms: u64,
        limits: pi_durable::session::commands::TakeoverLimits,
    ) -> Result<pi_durable::session::commands::ScanOutcome> {
        self.commands.reclaim_orphans(now_ms, limits).await.map_err(Into::into)
    }

    /// #113：只列「现在启动会接管谁」（同一次扫描的诊断视图；启动路径不用它）。
    pub async fn takeover_orphans(
        &self,
        now_ms: u64,
        limits: pi_durable::session::commands::TakeoverLimits,
    ) -> Result<Vec<pi_durable::session::commands::TakeoverPlan>> {
        self.commands.takeover_orphans(now_ms, limits).await.map_err(Into::into)
    }

    /// 装上组装根（provider / tool 注册表），只在 `main` 里做一次。
    pub fn with_runtime(self: Arc<Self>, runtime: Arc<AssembledRuntime>) -> Arc<Self> {
        *self.runtime.lock().unwrap_or_else(|p| p.into_inner()) = Some(runtime);
        self
    }

    pub fn runtime(&self) -> Option<Arc<AssembledRuntime>> {
        self.runtime.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 清单级读口用的空覆盖集：无状态的 `meta::endpoints()` / `route_enabled()` 调它。
    /// 这些只读函数回答的是「注册表里有什么」，不回答「此刻能不能打」（那是 middleware 的事）。
    pub fn runtime_overrides() -> std::collections::BTreeMap<String, bool> {
        std::collections::BTreeMap::new()
    }

    /// 模块运行时开关（L2）：由 `main` 在监听前换入带盘面的那一份。
    pub fn module_toggles(&self) -> &nous_device::toggles::ModuleToggles {
        &self.module_toggles
    }

    /// 启动期折好的路由归属表，请求期 middleware 只读它，不重建 router。
    pub fn route_owners(&self) -> &crate::module_toggles::RouteOwners {
        &self.route_owners
    }

    /// #95：换入带数据根的覆盖集（生产装配只调一次）。
    pub fn with_module_toggles(
        self: Arc<Self>,
        toggles: nous_device::toggles::ModuleToggles,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.module_toggles = Arc::new(toggles);
        })
    }

    /// faux 轮次用的帧出口：把驱动器产出的状态帧送进**本进程唯一**的 Hub。
    /// 会话 id 由调用点给出，不让事件自己猜路由。
    pub fn turn_event_sink(
        self: &Arc<Self>,
        session: i64,
    ) -> Arc<dyn Fn(&nous_wire::RemoteEvent) + Send + Sync> {
        let state = self.clone();
        Arc::new(move |event| state.publish_event(session, event.clone()))
    }

    /// faux 装配的 provider 种类（`"faux"` / `"real"`）。只读诊断，不参与轮次。
    pub fn provider_kind(&self) -> &'static str {
        self.runtime()
            .map(|runtime| runtime.provider_kind)
            .unwrap_or("real")
    }

    /// #171：这个进程能不能真发消息（faux，或至少绑上了一个带模型的真供应商）。
    /// 没装运行时（只读装配 / 测试 router）回 `false` —— 那种进程连轮次都起不了。
    pub fn provider_configured(&self) -> bool {
        self.runtime()
            .map(|runtime| runtime.provider_configured)
            .unwrap_or(false)
    }

    /// 装配出来的编目（`#129`：真装配下是**已绑定供应商**的模型清单）。
    ///
    /// 没有装配（只读/测试 router）时是 `None` —— 那时编目走文件/内联/元素组投影，
    /// 与没这条线时一字不差。
    pub fn assembled_models(&self) -> Option<nous_device::ModelsResponse> {
        self.runtime().map(|runtime| runtime.models.clone())
    }

    /// #75：按私库名取 repository（未装配返回 None，由路由报 400/500）。
    pub fn repo(&self, kind: &str) -> Option<std::sync::Arc<nous_repo::Repo>> {
        self.repos.get(kind).cloned()
    }

    /// #123：接上附件库（main 装配一次；测试按临时目录注入）。
    ///
    /// 走 [`Self::rebuild`]：换一个装配字段就是一次明确的 `this.resources = …`，
    /// 不再复制一整份字段清单；`Mutex` 字段由 rebuild 取锁 clone 内容。
    pub fn with_resources(
        self: Arc<Self>,
        store: Arc<nous_sessions::resources::ResourceStore>,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.resources = Some(store);
        })
    }

    /// #123：附件库句柄（没装配就是 `None`）。
    pub fn resources(&self) -> Option<Arc<nous_sessions::resources::ResourceStore>> {
        self.resources.clone()
    }

    /// #77：镜像缓存根；测试显式注入，生产从 `NOUS_DATA` 读一次。
    pub fn upstream_data(&self) -> Option<std::path::PathBuf> {
        self.upstream_data.clone()
    }

    /// #103 / #178：元素凭证**值文件的家**（`<dir>/credentials.json`）。
    ///
    /// 每库一份（`databases/<id>/`，`main` 设成默认库目录）；未设（旧测试 / 只读装配）时
    /// 回落全局 `upstream_data`（等价旧的 `NOUS_DATA/credentials.json`）。
    pub fn elements_data(&self) -> Option<std::path::PathBuf> {
        self.credentials_data
            .clone()
            .or_else(|| self.upstream_data.clone())
    }

    /// #178：接上每库的凭证值目录（`main` 装配一次：默认库的 `databases/<id>/`）。
    pub fn with_credentials_data(
        self: Arc<Self>,
        dir: impl Into<std::path::PathBuf>,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.credentials_data = Some(dir.into());
        })
    }

    /// #101：头像上游基地址；`None` = 生产的 `https://github.com`。
    pub fn avatar_base(&self) -> Option<String> {
        self.avatar_base.clone()
    }

    /// #101：测试注入头像上游基地址（只用于进程内 Router 测试；真机不改）。
    pub fn with_avatar_base_for_test(self: Arc<Self>, base: impl Into<String>) -> Arc<Self> {
        self.rebuild(|this| {
            this.avatar_base = Some(base.into());
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// #77：测试注入 data 根（只用于进程内 Router 测试）。
    pub fn with_upstream_data_for_test(self: Arc<Self>, data: impl AsRef<std::path::Path>) -> Arc<Self> {
        self.rebuild(|this| {
            this.upstream_data = Some(data.as_ref().to_path_buf());
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// #75：测试注入指定私库根（只用于进程内 Router 测试）。
    ///
    /// 可链式调用：同名私库被替换、别的照留（#103 的判据要同时挂 `skills` 与 `elements`）。
    pub fn with_repos_for_test(self: Arc<Self>, kind: &str, root: impl AsRef<std::path::Path>) -> Arc<Self> {
        let mut repos = self.repos.clone();
        for (name, repo) in crate::repos::from_path(kind, root.as_ref()) {
            repos.insert(name, repo);
        }
        self.rebuild(|this| {
            this.repos = repos;
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// #76：测试注入变体绑定表路径（只用于进程内 Router 测试）。
    pub fn with_variant_table_for_test(
        self: Arc<Self>,
        path: impl AsRef<std::path::Path>,
    ) -> Arc<Self> {
        let mut tables = self.variant_tables.clone();
        tables.insert("skills".into(), path.as_ref().to_path_buf());
        tables.insert("extend".into(), path.as_ref().to_path_buf());
        self.rebuild(|this| {
            this.variant_tables = tables;
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// #76：变体绑定表路径（未装配返回 None，由路由回 409）。
    pub fn variant_table(&self, kind: &str) -> Option<std::path::PathBuf> {
        self.variant_tables.get(kind).cloned()
    }

    /// #110：插件库路径（只读 refs 用；生产由 main 与触发器共用同一份推导）。
    pub fn with_plugins_db(self: Arc<Self>, path: impl Into<std::path::PathBuf>) -> Arc<Self> {
        self.rebuild(|this| {
            this.plugins_db = Some(path.into());
        })
    }

    pub fn plugins_db(&self) -> Option<&std::path::PathBuf> {
        self.plugins_db.as_ref()
    }

    /// #57 的点火装配（只有 main 注入一次）。
    pub fn with_triggers(self: Arc<Self>, triggers: trigger_core::TriggerRuntime) -> Arc<Self> {
        self.rebuild(|this| {
            this.triggers = Some(Arc::new(triggers));
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// 多库（#176）：把默认库那份触发器 `Arc` 接上（与 `DatabaseRuntime.triggers` 同一份）。
    pub fn with_triggers_arc(
        self: Arc<Self>,
        triggers: Arc<trigger_core::TriggerRuntime>,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.triggers = Some(triggers.clone());
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// #61：装配组合名册的两个盘面根（生产由 main 注入一次）。
    pub fn with_combos_root(self: Arc<Self>, root: impl Into<std::path::PathBuf>) -> Arc<Self> {
        self.with_combos_roots(root, std::path::PathBuf::from("/opt/Nous-Trigger"))
    }

    /// 同上，但触发器根可显式指定（判据要能改名触发器的目录）。
    pub fn with_combos_roots(
        self: Arc<Self>,
        root: impl Into<std::path::PathBuf>,
        triggers: impl Into<std::path::PathBuf>,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.combos = Some(nous_combos::ComboStore::new(root, triggers));
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    /// #82：注入试跑判定的时钟与时钟许可（生产在 `main` 装配一次，测试用假时钟）。
    pub fn with_combos_action_clock(
        self: Arc<Self>,
        clock: Arc<dyn pi_durable::harness::clock::Clock>,
        clock_allowed: bool,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.combo_action = Some(nous_combos::Clock { clock, clock_allowed });
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    pub fn triggers(&self) -> Option<&trigger_core::TriggerRuntime> {
        self.triggers.as_deref()
    }

    /// 多库（#176/#180）：`dbId → DatabaseRuntime` 的**现快照**。
    ///
    /// 运行期建库 / 删库会改库表，所以回的是副本（只用于列 id / 诊断）；路由请用
    /// [`Self::database`] 现取，别拿一份旧快照。
    pub fn databases_map(
        &self,
    ) -> std::collections::BTreeMap<String, Arc<crate::databases::DatabaseRuntime>> {
        self.databases
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 已打开的库 id（升序）。
    pub fn database_ids(&self) -> Vec<String> {
        self.databases
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// 某个库的运行时束（没打开就是 `None`）。
    pub fn database(&self, db_id: &str) -> Option<Arc<crate::databases::DatabaseRuntime>> {
        self.databases
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(db_id)
            .cloned()
    }

    /// 默认库 id（旧路由的别名解析目标）。
    pub fn default_db(&self) -> &str {
        &self.default_db
    }

    /// 库清单引擎句柄（宿主 `Data_Databases` 的 `databases()` 交出去）。
    pub fn databases_engine(&self) -> Option<Arc<std::sync::Mutex<data_databases::Databases>>> {
        self.databases_engine.clone()
    }

    /// 某库的真实用量（`Data_Databases::Host::database_usage`）。没打开的库 = 零。
    pub fn database_usage(&self, db_id: &str) -> data_databases::DatabaseUsage {
        self.database(db_id)
            .map(|runtime| runtime.usage())
            .unwrap_or_default()
    }

    /// #178：按库取该库的触发器运行时（`DatabaseRuntime.triggers`）。
    /// 旧路由仍走 [`Self::triggers`]（默认库）；`#177` 的 scoped 路由与判据用它直接取本库。
    pub fn triggers_for(&self, db_id: &str) -> Option<Arc<trigger_core::TriggerRuntime>> {
        self.database(db_id).map(|runtime| runtime.triggers.clone())
    }

    /// #178：按库取 stats 的两条只读路径（durable + plugins 同属这一库）。
    /// 旧 `/v1/stats/db` 仍走 [`Self::stats`]（默认库）；per-db 报告在 #177 的 scoped 路由落地。
    pub fn stats_for(&self, db_id: &str) -> Option<data_data_manager::routes::Paths> {
        self.database(db_id).map(|runtime| runtime.stats.clone())
    }

    /// #180：装运行期开库器（`main` 装配一次）。不装 = 建库只进清单，scoped 路由如实 503。
    pub fn with_opener(
        self: Arc<Self>,
        opener: Arc<crate::databases::DatabaseOpener>,
    ) -> Arc<Self> {
        self.rebuild(|this| this.opener = Some(opener))
    }

    pub fn opener(&self) -> Option<&Arc<crate::databases::DatabaseOpener>> {
        self.opener.as_ref()
    }

    /// #180：**建库即开即用** —— 把一份库接进库表，不要求重启。
    ///
    /// 已在表里 = 什么都不做（幂等）。没装开库器 = 明确报错（调用方如实记日志，
    /// scoped 路由随后回 503，不假装空数据）。
    pub async fn open_database(&self, db_id: &str) -> std::result::Result<(), String> {
        if self.database(db_id).is_some() {
            return Ok(());
        }
        let Some(opener) = self.opener.clone() else {
            return Err(format!(
                "宿主没装配开库器：{db_id} 只进了清单，scoped 路由会回 503"
            ));
        };
        let runtime = opener.open(db_id).await.map_err(|error| error.to_string())?;
        self.databases
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(db_id.to_string(), runtime);
        Ok(())
    }

    /// #180：把一份库从库表下线（删库 / 改名后的旧 id）。
    ///
    /// **不**停本库的宿主循环：`host::spawn` 的循环持有自己的 `Arc<Session>`，句柄丢了它也
    /// 活着（见 `docs/decisions.md` 2026-12 #180 的反悔点）。这里只保证**路由层**不再服务它。
    pub fn close_database(&self, db_id: &str) {
        self.databases
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(db_id);
    }

    /// 多库（#176）：装上库表 + 清单引擎 + 默认库 id（main 装配一次）。
    pub fn with_databases(
        self: Arc<Self>,
        databases: std::collections::BTreeMap<String, Arc<crate::databases::DatabaseRuntime>>,
        engine: Arc<std::sync::Mutex<data_databases::Databases>>,
        default_db: impl Into<String>,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.databases = Arc::new(std::sync::RwLock::new(databases));
            this.databases_engine = Some(engine);
            this.default_db = default_db.into();
        })
    }

    /// 多库（#177）：从本库的 `DatabaseRuntime` 派生一份**按库解析**的 `AppState` 视图。
    ///
    /// 除每库字段（`source` / `commands` / `hub` / `resources` / `triggers` / `stats` /
    /// `plugins_db` / `runtime`）取自该库之外，其余全局件（编目 / 扩展 / 私库 / 开关 / 时钟…）
    /// 都从宿主复制。`router()` 用它给每个库建同一张 `Route` 表的实例：handler 一行不改，
    /// 只是 `State<Arc<AppState>>` 拿到的是「这个库」的字段。
    pub fn for_database(
        &self,
        runtime: &Arc<crate::databases::DatabaseRuntime>,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.source = runtime.source.clone();
            this.commands = runtime.commands.clone();
            this.hub = runtime.hub.clone();
            this.resources = Some(runtime.resources.clone());
            this.triggers = Some(runtime.triggers.clone());
            this.plugins_db = Some(runtime.paths.plugins_db.clone());
            this.stats = Some(runtime.stats.clone());
            *this.runtime.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(runtime.runtime.clone());
            // 视图不再挂库表（避免 AppState 自引用）；路由只用它的每库字段。
            this.db_views = std::collections::BTreeMap::new();
        })
    }

    /// 判据缝：注入「库 id → 按库 AppState 视图」，让路由的等价性 / 隔离判据
    /// 不必装真 `AssembledRuntime`。（与 `with_upstream_data_for_test` 同一惯例。）
    pub fn with_database_views_for_test(
        self: Arc<Self>,
        views: std::collections::BTreeMap<String, Arc<AppState>>,
    ) -> Arc<Self> {
        self.rebuild(|this| this.db_views = views.clone())
    }

    /// 判据缝的读口（生产为空）。
    pub fn database_views(&self) -> &std::collections::BTreeMap<String, Arc<AppState>> {
        &self.db_views
    }

    /// #82：试跑判定的装配（未装配时动作端点回 503，不假装判定过）。
    pub fn combo_action(&self) -> Option<&nous_combos::Clock> {
        self.combo_action.as_ref()
    }

    pub fn stats(&self) -> Option<&data_data_manager::routes::Paths> {
        self.stats.as_ref()
    }

    /// #81：把扩展运行时接到端点层（生产入口只调一次）。
    pub fn with_ext(self: Arc<Self>, runtime: Arc<library_extend::Runtime>) -> Arc<Self> {
        self.rebuild(|this| {
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
            this.ext = Some(runtime);
        })
    }

    pub fn ext(&self) -> Option<&Arc<library_extend::Runtime>> {
        self.ext.as_ref()
    }

    /// #84：装配扩展管理面的盘面根（生产由 main 注入一次，测试用临时目录）。
    pub fn with_ext_admin(
        self: Arc<Self>,
        root: impl Into<std::path::PathBuf>,
        trash: impl Into<std::path::PathBuf>,
    ) -> Arc<Self> {
        self.rebuild(|this| {
            this.ext_admin = Some({
                let mut admin = library_extend::AdminStore::new(root, trash);
                admin.head_restore = Some(library_extend::HeadRestore(std::sync::Arc::new(|root: &std::path::Path, name: &str| {
                    nous_repo::materialize_head_dir(root, name).map_err(|e| e.to_string())
                })));
                admin
            });
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    pub fn ext_admin(&self) -> Option<&library_extend::AdminStore> {
        self.ext_admin.as_ref()
    }

    /// 装上 stats 的只读句柄（生产装配只调一次；测试用它打真 Router）。
    pub fn with_stats(self: Arc<Self>, runtime: data_data_manager::routes::Paths) -> Arc<Self> {
        self.rebuild(|this| {
            this.stats = Some(runtime);
            this.route_owners = Arc::new(crate::module_toggles::RouteOwners::from_declarations(&crate::plugins::declarations()));
        })
    }

    pub fn combos(&self) -> Option<&nous_combos::ComboStore> {
        self.combos.as_ref()
    }

    /// 一次提交 → 帧，发给**每个改动自己所属**的会话。
    ///
    /// 不是「整个 AppState 一个会话」：`Session` 不绑会话，一次提交里的 `Entry` / `Document`
    /// 各自带 `conversationId`（session 作用域的文档在 `record.scope` 里）。按改动分派，
    /// 免得把 A 会话的 delta 推到 B 会话的 SSE 上。
    pub fn publish_publication(&self, publication: &CommitPublication) -> Result<()> {
        nous_sessions::observer::publish_publication(&self.hub, publication).map_err(Into::into)
    }

    /// 把一个已投成帧的事件直接发给会话。判据用这条注入**合帧器的真实输入**。
    pub fn publish_event(&self, session: i64, event: RemoteEvent) {
        self.hub.publish(session, event);
    }
}

