//! 路由：`wire.md` 的 `/v1/*`。
//!
//! 这一版落的六条（`#22` 票面）：
//!
//! - `GET  /v1/sessions` —— 会话树快照；
//! - `GET  /v1/sessions/:id/entries` —— 分页历史（不透明游标，上限 1000）；
//! - `POST /v1/sessions/:id/messages` —— 受理输入，202 `{submissionId, status}`；
//! - `GET  /v1/sessions/:id/events` —— SSE：先 `snapshot`，再合帧后的增量；
//! - `POST /v1/sessions/:id/abort` —— 200 `{status:"aborted"}`；
//! - `POST /v1/sessions/:id/fork` —— 201 `{id, at}`。
//!
//! 别的端点（`rename` / `archive` / `device` / `models` …）不在这里「顺手」加：每条都有
//! 自己的票面语义，先开票。加一个空壳 Handler 只会让客户端以为它通了。
//!
//! ## 错误形状只有一种
//!
//! 所有失败走 [`ServerError`]：`{ error: string }` + 语义状态码。路径里的 `:id` 用字符串
//! 接再自己 parse —— 让 axum 的 `Path<i64>` 拒掉会吐一段纯文本，破坏 `{error}`。

use std::convert::Infallible;
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures::{Stream, StreamExt};
use pi_durable::storage::cursor::{Cursor, ScanOrder};
use pi_durable::storage::sessions::{ENTRIES_MAX_LIMIT};
use nous_sessions::turn::TurnRequest;
use nous_wire::{Generation, RemoteEvent};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};
// #180：scoped 派发把请求交给同一张按库 `Route` 表（`Router::oneshot`）。
use tower::ServiceExt;

use crate::app::AppState;
use crate::coalesce::{self, Framing};
use crate::error::{Result, ServerError};
// `messages` 留在 server，但会话 id 的解析口径归插件（一处判）。
use nous_sessions::routes::parse_session;
use nous_device::ModelsResponse;
use crate::records::CreateSessionRequest;
use crate::source::SessionSource;

/// 装配路由。`state` 里的 `source` 决定数据从哪来，`commands` 决定写往哪去，
/// `hub` 决定事件往哪扇。
///
/// 多库（#177/#180）：一张按库 `Route` 表（[`crate::plugins::per_db_routing_routes`]）挂两遍 ——
/// 原 `/v1/...` 绑默认库（旧客户端的兼容别名）、`/v1/databases/<id>/...` 走**一条**派发
/// 路由（`#180` 把「启动时按库枚举」换成「请求时现解析」：库表运行期可变 ——
/// `POST /v1/databases` 建完就能路由，`DELETE` 立即下线，都不要求重启）。
/// 全局件端点只挂一次。`:db` 不存在 / 不可用的负向回包在 [`database_refusal`]。
pub fn router(state: Arc<AppState>) -> Router {
    let mut app: Router<()> = Router::new();

    // 全局件（设备 / 模型 / 库清单 CRUD / 元素 / 私库 / 组合 / 扩展 / 仓库 / 自省）挂一次。
    let mut global: Router<Arc<AppState>> = Router::new();
    for route in crate::plugins::global_routing_routes() {
        global = route.mount(global);
    }
    app = app.merge(global.with_state(state.clone()));

    // default 兼容别名：同一张按库 Route 表、原 `/v1/...` 路径，绑默认库（就是 `state`）。
    app = app.merge(per_db_router(state.clone(), None));

    // scoped：一条通配派发路由。
    //
    // 为什么不是启动时对每个库各挂一份：#180 建库即开即用 / 删库即下线，库集合是**运行期
    // 可变的**；在启动时枚举会在新库上留一段 503 窗口（#177 的缺口）。这里 `:db` 现场解成
    // 该库的 `AppState` 视图，再把路径还原成 `/v1/...` 交给**同一张**按库 Route 表 ——
    // handler 一行不改，也不是第二套真相。
    //
    // 它是**一条真路由**（不是 fallback）：`route_layer` 的认证 / 模块开关对它照常生效。
    let mut scoped: Router<Arc<AppState>> = Router::new();
    scoped = scoped.route(
        "/v1/databases/{db}/{*rest}",
        axum::routing::any(scoped_dispatch),
    );
    app = app.merge(scoped.with_state(state.clone()));

    // 没有 rest 段的 `/v1/databases/<db>` 落到这里（与既有 404 / 503 形状一致）。
    let fallback_state = state.clone();
    app = app.fallback(move |request: axum::extract::Request| {
        let state = fallback_state.clone();
        async move { database_fallback(state, request).await }
    });

    // L2：middleware 只查启动期折好的归属表，不重建 router、不停后台循环。
    app.route_layer(axum::middleware::from_fn_with_state(
        state.clone(),
        crate::module_toggles::reject_disabled_modules,
    ))
}

/// `/v1/databases/{db}/{*rest}` 的派发：解库 → 还原路径 → 交给同一张按库 Route 表。
///
/// 失败两种（与 `wire.md` 一致）：清单里**没有**这个库 → 404；清单里**有**但没打开 /
/// 打开失败 → 503（不拿空会话保住 200）。
async fn scoped_dispatch(
    State(state): State<Arc<AppState>>,
    Path((db, rest)): Path<(String, String)>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let Some(db_state) = database_state(&state, &db) else {
        return database_refusal(&state, &db);
    };

    // `/v1/databases/<db>sessions/1` → `/v1/sessions/1`（query 原样带过去）。
    let query = request
        .uri()
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let target = format!("/v1/{rest}{query}");
    let Ok(uri) = target.parse::<axum::http::Uri>() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("非法路径: {target}") })),
        )
            .into_response();
    };

    // 换一个新请求：**丢掉外层路径参数**（`db` / `rest` 不该污染 handler 的 `Path` 提取器），
    // 只搬 method / uri / version / headers 与同一个 body。
    let (parts, body) = request.into_parts();
    let mut inner = axum::extract::Request::new(body);
    *inner.method_mut() = parts.method;
    *inner.uri_mut() = uri;
    *inner.version_mut() = parts.version;
    *inner.headers_mut() = parts.headers;

    match per_db_router(db_state, None).oneshot(inner).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// `:db` → 该库的 `AppState` 视图（`default` 就是宿主自身，保证别名逐字节等价）。
fn database_state(state: &Arc<AppState>, db: &str) -> Option<Arc<AppState>> {
    if db == state.default_db() {
        return Some(state.clone());
    }
    if let Some(view) = state.database_views().get(db) {
        return Some(view.clone());
    }
    state.database(db).map(|runtime| state.for_database(&runtime))
}

/// `:db` 负向回包：清单里有的库（还没 open）→ 503；没有 → 404。两者形状都是 `{error}`。
fn database_refusal(state: &Arc<AppState>, db: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let known = state.databases_engine().is_some_and(|engine| {
        engine
            .lock()
            .map(|guard| guard.list().iter().any(|entry| entry.id == db))
            .unwrap_or(false)
    });
    if known {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": format!("库 {db} 打开中或不可用") })),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("库不存在: {db}") })),
        )
            .into_response()
    }
}

/// 同一张按库 `Route` 表，挂到一个具体库的 `AppState` 上。
///
/// `prefix = None` → 原 `/v1/...`（default 兼容别名）；`Some("/v1/databases/<id>")` → 把
/// `/v1` 换成该前缀（scoped，判据 / 兼容用）。生产 scoped 路径走 [`scoped_dispatch`]，
/// 不让库集合在 router 构建期定死。
fn per_db_router(db_state: Arc<AppState>, prefix: Option<&str>) -> Router<()> {
    let mut router: Router<Arc<AppState>> = Router::new();
    for route in crate::plugins::per_db_routing_routes() {
        let path = match prefix {
            None => route.path().to_string(),
            Some(prefix) => format!(
                "{prefix}{}",
                route.path().strip_prefix("/v1").unwrap_or(route.path())
            ),
        };
        router = route.mount_at(router, &path);
    }
    router.with_state(db_state)
}

/// `:db` 负向回包：既没有 rest 段的 `/v1/databases/<db>`，以及任何其他没命中的路径。
///
/// 清单里**有的库**回 503（打开中 / 不可用，不假装空数据）；清单里**没有的库**回 404
/// （形状与现有 404 一致：`{error}`）。
async fn database_fallback(
    state: Arc<AppState>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = request.uri().path().to_string();
    if let Some(rest) = path.strip_prefix("/v1/databases/") {
        if let Some(db) = rest.split('/').next().filter(|segment| !segment.is_empty()) {
            return database_refusal(&state, db);
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

/// `POST /v1/sessions/{id}/messages` 的声明（留给按库路由表挂，也保持旧别名路径）。
pub fn messages_route() -> nous_routes::Route<Arc<AppState>> {
    nous_routes::Route::new("POST", "/v1/sessions/{id}/messages", "Sessions", || {
        post(messages)
    })
}

/// 起轮前把这一段系统提示词写进会话的 commit 线。
///
/// **这是全仓唯一写 `pi.system` 的地方**（C5 #148）：记录形状与增量都在
/// `pi_durable::session::system`，这里只做三件应用层的事：
///
/// 1. 拼出**扩展段**：扩展渲染的段（按扩展顺序）+ 模板/技能正文（`prompts`，接在扩展段
///    之后）。**agent 的 `instructions` 不在这里拼** —— 它由
///    [`system::desired_sections`](pi_durable::session::system::desired_sections) 统一放到
///    段表**最后**、带 tag、不参与扩展段 wrapper（上游 §7.4 只有这一套规则）；
/// 2. 从**已提交**的 `pi.system` 重放出 `shown`（同一个重放函数也喂给扩展的 `input.shown`）；
/// 3. 算增量：内容与顺序都没变 → **零增量**，不新增 entry；变了 → 一条（重排时两条）。
///
/// 正文进 `sections.<key>`（不是 `content`）：`?system=1` 回放按 sections 合并，后续系统
/// 消息能按名字覆盖这一段；名字本身就是诊断位（`template: missing` / `skill: problem`）。
/// #83：技能是提示词不是工具，所以这里不查 `readOnly` —— 只读会话照样注入技能。
///
/// 什么时候什么都不做：期望段表为空（没装扩展运行时、也没模板/技能）。
/// **不因为「没选任何东西」就跳过扩展** —— `nous` 那条扩展产出的正是基础 preamble。
async fn inject_system_sections(
    state: &Arc<AppState>,
    session_id: i64,
    entry_id: i64,
) -> Option<pi_ai::Message> {
    // 1. 已提交的段表（宿主投影：扩展与增量算都读这一份）。
    let entries = state.source().entries(session_id).ok()?;
    let shown = pi_durable::session::system::replay_sections(&entries);
    let skills = state.commands().skills(session_id).await.ok().unwrap_or_default();
    let template = state.commands().template(session_id).await.ok().flatten();
    let selected = session_selection(skills.clone(), template.clone());

    // 2. 扩展渲染（`shown` / `agent.tools` / `env` 全由宿主投影，扩展不持历史）。
    let mut desired = extension_sections(state, session_id, shown.clone(), selected).await;

    // 3. 模板 / 技能正文（#72 / #83）。同名段就地替换（内核这段是权威，扩展的同名段让位）。
    if let Some(text) = prompts_text(template, &skills) {
        match desired.iter_mut().find(|(key, _)| key == "prompts") {
            Some(slot) => slot.1 = text,
            None => desired.push(("prompts".to_string(), text)),
        }
    }
    // 3b. agent `instructions`（#160 D1）：段表最后、带 tag、扩展段 wrapper 碰不到它。
    //     位置与优先级的规则只在 `system::desired_sections` 一处，这里不另立一条。
    let instructions = match state.commands().instructions(session_id).await {
        Ok(instructions) => instructions,
        // 读不到（装配没有这条）按「没设」处理：不是「空值」。别把一轮提示词卡死。
        Err(_) => None,
    };
    let desired = pi_durable::session::system::desired_sections(&desired, instructions.as_deref());
    if desired.is_empty() {
        return None;
    }

    // 4. 唯一写入口：同一份 shown / desired 交给 planner；空 = 零增量。
    //    这里的 `entry_id` 是受理时**整块预留**的那条 system entry 号（#159 评审：
    //    wire.md 不再承诺 entry_id + 4，端点层只认预留号）。
    let writes = pi_durable::session::system::writes(
        session_id,
        entry_id,
        &shown,
        &desired,
        "extensions",
    );
    if !writes.is_empty() {
        let durable = state.durable_session()?;
        let _ = durable
            .commit(writes, pi_durable::session::CommitOptions::default())
            .await;
    }

    // 5. 本轮的 context 用**完整期望段表**（不是增量）：模型看到的永远是生效值。
    let pairs: Vec<(&str, Option<&str>)> = desired
        .iter()
        .map(|(key, text)| (key.as_str(), Some(text.as_str())))
        .collect();
    Some(pi_ai::Message::System(Box::new(
        pi_ai::transform::system::section_patch(&pairs, 0),
    )))
}

/// 扩展的段（EX-08 那一侧的落地）：`render_turn_for`，1s 总预算。
///
/// 宿主把**已提交的 `shown`**、本次请求的工具表（B4 的 `agent.tools`）与准备期环境
/// （B5 的 `CallMaterials` 投影）一起递进帧。没装运行时（测试 / 精简装配）就是空表。
async fn extension_sections(
    state: &Arc<AppState>,
    session_id: i64,
    shown: Vec<(String, String)>,
    selected: Vec<String>,
) -> Vec<(String, String)> {
    let Some(runtime) = state.ext().cloned() else {
        return Vec::new();
    };
    // cwd 取进程 cwd（跟工具执行环境同一个）—— 扩展不许碰盘，但要能说「你在哪个目录」。
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let tools = state
        .runtime()
        .map(|runtime| runtime.tool_names.clone())
        .unwrap_or_default();
    let request = library_extend::SectionRequest {
        conversation: session_id,
        generation: 0,
        cwd: cwd.clone(),
        selected,
        // #149 C6：会话选中的扩展名还没接线（`pi.agent` 的 extensions 归后续票）；空 = 不应用 wrap。
        extensions: Vec::new(),
        shown: Some(shown),
        tools,
        env: serde_json::json!({ "cwd": cwd }),
    };
    // `render_turn_for` 会起线程等子进程（最多 1s），不许占着异步执行器。
    tokio::task::spawn_blocking(move || runtime.render_turn_for(request))
        .await
        .map(|turn| turn.sections)
        .unwrap_or_default()
}

/// 会话 template 正文 + 选中的技能正文（合成一段 `prompts`）。
fn prompts_text(template: Option<String>, skills: &[String]) -> Option<String> {
    let prompts_root = nous_env::PROMPTS.resolve();
    let template_text = template.map(|template_name| {
        if let Some(template) = nous_prompts::read_template(&prompts_root, &template_name) {
            nous_prompts::render(&template.body, &Default::default())
        } else {
            format!("template: missing ({template_name})")
        }
    });
    let skills_text = library_skill::assemble_prompts(&nous_env::SKILLS.resolve(), skills);
    match (template_text, skills_text.is_empty()) {
        (Some(head), false) => Some(format!("{head}\n\n{skills_text}")),
        (Some(head), true) => Some(head),
        (None, false) => Some(skills_text),
        (None, true) => None,
    }
}

/// 本会话的选中项 → 帧里的名字（`skill:<名>` / `prompt:<名>`，顺序即选中顺序）。
///
/// 名字是**内容的身份**，不是扩展的身份：`skills` 扩展靠 `skill:` 前缀挑自己要渲染的几条，
/// `prompts` 扩展靠 `prompt:` 前缀认模板。装载名（`skills` / `prompts` 这种进程名）
/// 不进这条清单 —— 扩展自己就是其中之一，列出来对它没有信息量。
fn session_selection(skills: Vec<String>, template: Option<String>) -> Vec<String> {
    let mut selected: Vec<String> = skills.into_iter().map(|name| format!("skill:{name}")).collect();
    if let Some(template) = template {
        selected.push(format!("prompt:{template}"));
    }
    selected
}

/// 这一轮用哪个模型：请求体指定 → 会话的 `model` → 编目默认。
///
/// #70 的规矩：解析在**受理之前**，没有来源就 503（不许先 202 再沉默）。首轮与 #113 的
/// 续写共用这一处 —— 续写没有请求体，于是自然落到「会话 model → 编目默认」。
pub(crate) fn turn_model(
    state: &Arc<AppState>,
    session: i64,
    request: Option<&nous_device::ModelRef>,
) -> Result<pi_ai::Model> {
    let catalog = nous_device::routes::current_catalog(state)
        .map_err(ServerError::ServiceUnavailable)?;
    turn_model_from(
        state.source().as_ref(),
        &catalog,
        state.provider_kind(),
        session,
        request,
    )
}

/// [`turn_model`] 的装配无依赖内核：读投影（找会话 model）、编目、provider 种类都由调用方给。
///
/// 多库（#176）下每个库用自己的 `SessionSource` 找会话 model，编目 / provider 种类是全局一份。
pub(crate) fn turn_model_from(
    source: &dyn SessionSource,
    catalog: &nous_device::ModelsResponse,
    provider_kind: &str,
    session: i64,
    request: Option<&nous_device::ModelRef>,
) -> Result<pi_ai::Model> {
    let session_model = source
        .sessions()?
        .into_iter()
        .find(|item| item.id == session)
        .and_then(|item| item.model);
    let reference = crate::runtime::resolve_model_ref(request, session_model.as_deref(), catalog)
        .ok_or_else(|| ServerError::ServiceUnavailable("没有可用模型".to_string()))?;
    // #51：faux 验收模式没显式指定模型时仍用固定 echo 模型；否则用解析出的引用构造。
    if provider_kind == "faux" && request.is_none() {
        return Ok(pi_ai::Model::new(
            crate::runtime::FAUX_MODEL_ID,
            "Faux Echo",
            pi_ai::Api::Faux,
            "faux",
            "http://localhost:0",
        ));
    }
    Ok(crate::runtime::model_from_ref(&reference))
}

/// 起一轮的入参。**`messages`（首轮）与启动续写共用一套骨架**，差别全在这个结构里。
pub(crate) struct TurnStart {
    pub submission: i64,
    pub entry_id: i64,
    pub live: i64,
    pub model: pi_ai::Model,
    pub attempt: u64,
    /// #113：续写时库里的半截回答（assistant prefill）。首轮是 `None`。
    pub prefill: Option<Value>,
}

/// 起一轮：注入系统段（可选）→ 建 context → `spawn(driver.run)` →
/// 成功送 `completions` / 失败把 submission 收敛成 `unanswered`。
///
/// **没有 runtime 就什么都不做**（只读装配 / 测试 router 起不了轮）：调用方自己决定
/// 是回 503（`/messages`）还是跳过（启动续写）。
pub(crate) async fn start_turn(
    state: &Arc<AppState>,
    db_id: &str,
    session: i64,
    start: TurnStart,
    inject_entry: Option<i64>,
) {
    let Some(runtime) = state.runtime() else {
        return;
    };
    let driver = runtime.driver.clone();
    let completions = runtime.completions.clone();
    let commands = state.commands().clone();
    let mut turn_context = pi_ai::Context::new(Vec::new());
    if let Some(entry_id) = inject_entry {
        // #72 / #83 / #148：模板、技能、扩展的段合成**一条** `pi.system`（唯一写入口）。
        // 缺模板只记诊断，不阻断轮次。注入失败也照跑（诊断可查，不让用户卡住）。
        if let Some(message) = inject_system_sections(state, session, entry_id).await {
            turn_context.messages.push(message);
        }
    }
    // #178：in-flight 按 `(dbId, conversation)` 记 —— 库 A / 库 B 同 id 会话不串号。
    let db_key = db_id.to_string();
    nous_sessions::turn::mark_turn_started(&db_key, session);
    let TurnStart {
        submission,
        entry_id,
        live,
        model,
        attempt,
        prefill,
    } = start;
    tokio::spawn(async move {
        let outcome = driver
            .run(TurnRequest {
                conversation: session,
                submission,
                entry_id,
                live,
                model,
                context: turn_context,
                attempt,
                prefill,
            })
            .await;
        match outcome {
            Ok(outcome) => {
                if !outcome.parked {
                    let _ = completions.send((submission, outcome.entry));
                }
                // parked：run 还在睡，宿主循环续跑（§5.6）；不结算、不失败。
            }
            Err(error) => {
                // #70：失败也必须收敛 submission，不能停在 queued 假装受理。
                eprintln!("nous-server: 轮次失败：{error}");
                if let Err(fail_error) = commands
                    .fail_submission(session, submission, "model_error")
                    .await
                {
                    eprintln!("nous-server: submission 收敛失败：{fail_error}");
                }
            }
        }
        nous_sessions::turn::mark_turn_finished(&db_key, session);
    });
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubmitBody {
    content: Value,
    #[serde(default)]
    request_id: Option<String>,
    /// #70：请求体显式指定的模型（优先级最高）。
    #[serde(default)]
    model: Option<nous_device::ModelRef>,
    /// `0`/省略 = 立即 202；`>0` = 最多等这么久，拿到答案回 200，超时回 202。
    #[serde(default)]
    wait_ms: Option<Value>,
    /// 忙时行为（`#156` 的契约见 `wire.md` / `capabilities.agent.whenBusy`）：
    /// `queue`（默认）/ `interrupt`；`followUp` 是 `queue` 的**别名**（上游同名语义）。
    #[serde(default)]
    when_busy: Option<Value>,
}

/// `POST /v1/sessions/:id/messages`：不传 `waitMs` 时立即 202。
///
/// `requestId` 是幂等锚：同一个值打两次返回同一个 `submissionId`，库里也只多一条 submission
/// （判据在 `tests/commands.rs` 与 `tests/endpoints.rs`）。
async fn messages(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<SubmitBody>,
) -> Result<impl IntoResponse> {
    let session = parse_session(&id)?;
    let wait_ms = match &body.wait_ms {
        None | Some(Value::Null) => 0u64,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| ServerError::BadRequest("waitMs must be a non-negative integer".to_string()))?,
    };
    // #156：取值封闭（`wire.md` / `capabilities.agent.whenBusy`）：`queue`（默认）与
    // `followUp`（`queue` 的有界别名）走 D1 的 inbox/submission 准入；`steer` / `reject`
    // **明确不支持** —— 400 并指向能力声明，绝不静默换成排队；非法值 400。
    //
    // fixspec ①：忙时行为**不在 server 手判** —— 路由只做 wire 层的取值封闭（这份清单与
    // `Device/src/agent.rs` 的能力声明同源，改一处要改两处）。忙不忙、排队还是落地由
    // `submissions::admit` 按 `pi.live` 决定：忙 → 排进 `pi.inbox`、202、不起轮（轮次
    // 结束时的 final 边界答它）；空闲 → 落地并起轮。`whenBusy` 的三态（steer / followUp /
    // reject）与 `onAbort` 的判定本体在 `pi-durable`（D1 #150 库面已全语义，HTTP 只开
    // followUp 这一态 —— steer / reject 的 400 见 wire.md 与能力声明）。
    let when_busy = match &body.when_busy {
        None | Some(Value::Null) => pi_durable::types::WhenBusy::FollowUp,
        Some(Value::String(value)) => match value.as_str() {
            "queue" | "followUp" => pi_durable::types::WhenBusy::FollowUp,
            "steer" | "reject" => {
                return Err(ServerError::BadRequest(format!(
                    "whenBusy={value} 还没实现；本进程收 queue / interrupt / followUp \
                 （见 /v1/capabilities 的 agent.whenBusy）"
                )))
            }
            "interrupt" => {
                // #70：先停当前轮次（abort 会 cancel 同一个 token、写 user_cancel 终态），
                // 再受理新的一条。停不掉就报错，不许「假装打断」。
                if state.commands().busy(session).await? {
                    state.commands().abort(session).await?;
                }
                pi_durable::types::WhenBusy::FollowUp
            }
            _ => {
                return Err(ServerError::BadRequest(
                    "whenBusy must be queue, interrupt or followUp".to_string(),
                ))
            }
        },
        _ => {
            return Err(ServerError::BadRequest(
                "whenBusy must be a string".to_string(),
            ))
        }
    };
    // #70：模型解析在**受理之前**。没有来源就 503，不许先 202 再沉默。
    let model = turn_model(&state, session, body.model.as_ref())?;
    // D1 #150 的准入：写 entry / submission / inbox 一次提交决定；忙时只是排队。
    let admission = state
        .commands()
        .submit_input(session, body.content, when_busy, body.request_id)
        .await?;

    // 受理后**只有真的起了一轮**才 spawn（空闲落地 / interrupt 停完当前轮）。忙时排队 ——
    // 当前轮次的 final 边界会把排队的 followUp 放置并起后继 run（§6），同一次轮次内驱动，
    // 绝不并发第二条轮次去抢同一份 `pi.generation`（评审 fixspec ①）。
    // 事件只用 wire 已有的类型：user entry 的 message_start/entry_appended 由
    // durable 的 CommitObserver → project 投影发出，assistant 由轮次的投影发；
    // 这里不再手工补帧（之前补的假 entry 是重复且形状不对的）。
    let completion_rx = if wait_ms > 0 {
        state.runtime().map(|runtime| runtime.completions.subscribe())
    } else {
        None
    };
    if let Some(entry_id) = admission.entry_id {
        start_turn(
            &state,
            state.default_db(),
            session,
            TurnStart {
                submission: admission.submission_id,
                entry_id,
                live: admission.live_id,
                model,
                attempt: 1,
                prefill: None,
            },
            Some(admission.system_entry_id),
        )
        .await;
    }

    if wait_ms > 0 {
        if let Some(mut rx) = completion_rx {
            let deadline = tokio::time::Duration::from_millis(wait_ms);
            loop {
                match tokio::time::timeout(deadline, rx.recv()).await {
                    Ok(Ok((id, answer))) if id == admission.submission_id => {
                        return Ok((StatusCode::OK, Json(answer)));
                    }
                    Ok(Ok(_)) => continue,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Closed))
                    | Err(_) => break,
                }
            }
        }
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "submissionId": admission.submission_id,
                "status": "running",
            })),
        ));
    }

    Ok((
        StatusCode::ACCEPTED,
        // wire.md 的 202 形状固定 `status: "queued"`（受理了、流还没到）；忙闲都一样。
        Json(json!({
            "submissionId": admission.submission_id,
            "status": "queued",
        })),
    ))
}

