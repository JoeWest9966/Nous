//! `sessions` 模块自己的端点：`/v1/sessions*` 那 18 条（#22 / #70 / #61 / #85 / #167）。
//!
//! handler 住在插件里（Magento 2 那种「模块自带 controller」）。插件不认识
//! `server` 的 `AppState`，只声明它需要什么（[`Host`]），由宿主实现并注入。
//!
//! 这 18 条分四种接缝，全部落在本 crate 已经拥有（或已下沉）的三层上：
//!
//! - **读投影**（`sessions` / `unread` / `selection` / `search` / `origins` / `entries`）：
//!   走 [`Host::source`]；`entries` 的游标编解码在 `pi-durable`，这里只做参数校验。
//! - **写命令**（`create` / `rename` / `pin` / `config` / `purge` / `abort` / `fork` /
//!   `messages` / `read` / `write_selection`）：走 [`Host::commands`]；`messages` 是唯一
//!   会 `wait` 的一条，`waitMs` 的语义在 `CommandSource::submit` 里。
//! - **SSE**（`events`）：走 [`Host::hub`]。顺序是契约：**先 `snapshot`，再增量**，
//!   订阅在算快照**之前**做 —— 否则算快照那几毫秒里发出的帧会掉在地上。
//! - **血缘反查**（`origins`）：走 [`Host::durable_session`]；没有 durable 写后端时
//!   诚实回空表，不 409（与其它只读列表端点一致）。
//!
//! ## 错误形状只有一种
//!
//! 所有失败走 [`crate::SessionError`]：`{ error: string }` + 语义状态码。路径里的 `:id`
//! 用字符串接再自己 parse —— 让 axum 的 `Path<i64>` 拒掉会吐一段纯文本，破坏 `{error}`。

use std::convert::Infallible;
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Json;
use futures::{Stream, StreamExt};
use pi_durable::session::Session;
use pi_durable::storage::cursor::{Cursor, ScanOrder};
use pi_durable::storage::sessions::ENTRIES_MAX_LIMIT;
use nous_wire::{Frame, RemoteEvent};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use crate::coalesce::{self, Framing};
use crate::commands::{CommandSource, SubmitResult};
use crate::error::{Result, SessionError};
use crate::hub::Hub;
use crate::records::CreateSessionRequest;
use crate::source::SessionSource;

/// 模块名（规则 12 的全名是小写 `sessions`）。
///
/// **18 条端点里 17 条在这里，`POST /v1/sessions/{id}/messages` 留在 `server`** ——
/// 它要的是宿主组装根（`AssembledRuntime` 的 driver / completions）与提示词注入
/// （`nous-prompts` / skills 库），都是 app 层的装配物，不是会话语义。它注册时仍报
/// `MODULE`，所以 `/v1/capabilities` 上 sessions 还是 18 条。
pub const MODULE: &str = "Sessions";

/// 宿主能力：这个插件只认识四件事。
pub trait Host {
    /// 读投影（会话树 / entry 历史 / 搜索 / 选中态 / 引用反查）。
    fn source(&self) -> Arc<dyn SessionSource>;

    /// 写命令（建会话 / 提交 / 中止 / 分叉 / 改名 / 置顶 / 配置 / 清理 / 已读）。
    fn commands(&self) -> Arc<dyn CommandSource>;

    /// 血缘反查用的活库句柄。只读装配没有，`None` 就诚实回空表。
    fn durable_session(&self) -> Option<Arc<Session>>;

    /// SSE 扇出通道。
    fn hub(&self) -> Arc<Hub>;

    /// 当前编目（`/v1/models` 那份）。`config` 换模型时按新模型的表夹档位。
    fn models(&self) -> nous_device::ModelsResponse;

    /// 运行时装配好的编目（有 provider 注入时优先）；`None` 就退回 [`Host::models`]。
    fn assembled_models(&self) -> Option<nous_device::ModelsResponse>;

    /// 附件库（#123）。`None` = 这个进程没装配存储（只读装配 / 没 data 根），
    /// 那时 `/v1/resources*` 回 503 而不是假装成功，`capabilities.resources.upload` 也是 false。
    fn resources(&self) -> Option<Arc<crate::resources::ResourceStore>>;

    /// 当前时钟（epoch 毫秒，#123 review K5）：附件 `createdAt` 与 `/v1/device` 的 `startedAt`
    /// 同一口径 —— 由宿主注入，插件（app 层）不自己读墙钟，测试可控。
    fn now_ms(&self) -> u64;

    /// 任务提交点（signal 投递走它，`#139 B2`）。`None` = 只读 / 未装配存储。
    /// 宿主每次现造一个（`TaskHost::new` 只是包一层 `Arc<Session>` + 钟，很轻）。
    fn task_host(&self) -> Option<Arc<pi_durable::session::tasks::TaskHost>>;

    /// signal 定义表（`#160 C`，spec §5.7）：名字 / 版本 / schema / `migrate` / 归属的**唯一
    /// 解析来源**。`None` = 这个装配没接注册表，`POST /v1/tasks/:id/signal` 退回请求体自带的
    /// version / schema（wire 里写明的扩展外置形态）。
    fn signal_registry(&self) -> Option<Arc<dyn pi_durable::tasks::signals::SignalRegistry>> {
        None
    }
}

/// `Arc<T>` 也是宿主：路由装进 `Router<Arc<AppState>>` 时不用再写一层转发。
impl<T: Host + ?Sized> Host for Arc<T> {
    fn source(&self) -> Arc<dyn SessionSource> {
        (**self).source()
    }
    fn commands(&self) -> Arc<dyn CommandSource> {
        (**self).commands()
    }
    fn durable_session(&self) -> Option<Arc<Session>> {
        (**self).durable_session()
    }
    fn hub(&self) -> Arc<Hub> {
        (**self).hub()
    }
    fn models(&self) -> nous_device::ModelsResponse {
        (**self).models()
    }
    fn assembled_models(&self) -> Option<nous_device::ModelsResponse> {
        (**self).assembled_models()
    }
    fn resources(&self) -> Option<Arc<crate::resources::ResourceStore>> {
        (**self).resources()
    }
    fn now_ms(&self) -> u64 {
        (**self).now_ms()
    }
    fn task_host(&self) -> Option<Arc<pi_durable::session::tasks::TaskHost>> {
        (**self).task_host()
    }
    fn signal_registry(&self) -> Option<Arc<dyn pi_durable::tasks::signals::SignalRegistry>> {
        (**self).signal_registry()
    }
}

async fn sessions<H: Host>(State(host): State<H>) -> Result<Json<Value>> {
    let items = host.source().sessions()?;
    Ok(Json(json!({ "items": items })))
}

/// `POST /v1/sessions`：建会话，201 带生效配置。字段形状由 `tests/wire_shapes.rs` 钉住。
async fn create_session<H: Host>(
    State(host): State<H>,
    Json(body): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<Value>)> {
    let created = host.commands().create(body).await?;
    Ok((StatusCode::CREATED, Json(serde_json::to_value(created).unwrap())))
}

/// `POST /v1/tasks/:id/signal`（`#139 B2`）：投递一个 signal 给一条活任务。
///
/// 回包 `{ "result": <五值之一> }`，HTTP 状态码是结果的镜像（`wire.md` 那张表）。
/// 请求体本身不合法（缺字段 / 名字带 `/` / 版本非正）才回 400 `{error}`。
#[derive(Debug, Deserialize)]
struct SignalBody {
    signal: String,
    #[serde(default = "default_signal_version")]
    version: i64,
    key: String,
    value: Value,
    /// 可选 JSON Schema / 版本：**只在宿主没有这个名字的注册定义时**兜底（扩展外置形态）。
    /// 注册表里有的名字以注册表为准（`#160 C`，wire 里写明）。
    #[serde(default)]
    schema: Option<Value>,
}

fn default_signal_version() -> i64 {
    1
}

async fn post_signal<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    Json(body): Json<SignalBody>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match deliver_signal(host, &id, body).await {
        Ok(result) => {
            use pi_durable::tasks::signals::SignalResult;
            let status = match result {
                SignalResult::Delivered | SignalResult::Duplicate => StatusCode::OK,
                SignalResult::Invalid => StatusCode::BAD_REQUEST,
                SignalResult::Closed => StatusCode::CONFLICT,
                SignalResult::NotFound => StatusCode::NOT_FOUND,
            };
            (status, Json(json!({ "result": result.as_str() }))).into_response()
        }
        Err(error) => error.into_response(),
    }
}

async fn deliver_signal<H: Host>(
    host: H,
    raw_id: &str,
    body: SignalBody,
) -> Result<pi_durable::tasks::signals::SignalResult> {
    let task_id = raw_id.parse::<i64>().map_err(|_| {
        SessionError::BadRequest(format!("task id is not a number: {raw_id:?}"))
    })?;
    // #160 C：注册表里有的名字，**版本 / schema / migrate / 归属都只看它**；请求体自带的
    // version / schema 只在「宿主还没装载这个名字」时兜底（扩展进程外置、宿主没有定义）。
    let registered = host
        .signal_registry()
        .and_then(|registry| registry.token(&body.signal));
    let token = match registered {
        Some(token) => token,
        None => pi_durable::tasks::signals::define_signal(
            body.signal,
            body.version,
            body.schema.unwrap_or_else(|| json!({})),
        )
        .map_err(|error| SessionError::BadRequest(error.to_string()))?,
    };
    let task_host = host.task_host().ok_or_else(|| {
        SessionError::ServiceUnavailable("signals need a durable session".to_string())
    })?;
    task_host
        .signal(task_id, &token, &body.key, body.value)
        .await
        .map_err(|error| SessionError::Internal(format!("signal: {error}")))
}

/// `GET /v1/unread`：平铺 map（`{"id": {unread, readAt}}`），覆盖所有会话。
async fn unread<H: Host>(State(host): State<H>) -> Result<Json<Value>> {
    Ok(Json(host.commands().unread().await?))
}

/// `GET /v1/origins`：会话血缘反查，`?trigger=<code>` 按触发器过滤。
/// 数据在 durable 的 session 作用域文档里（与 names / pins 同一份），只读。
async fn origins<H: Host>(State(host): State<H>, Query(query): Query<OriginsQuery>) -> Result<Json<Value>> {
    // 没有 durable 写后端的只读装配：诚实回空表，不 409（与其它只读列表端点一致）。
    let Some(session) = host.durable_session() else {
        return Ok(Json(json!({ "items": [] })));
    };
    Ok(Json(pi_durable::session::commands::origins_map(
        &session,
        query.trigger.as_deref(),
    ).await.map_err(|error| SessionError::Internal(error.to_string()))?))
}

#[derive(Debug, Deserialize)]
struct OriginsQuery {
    trigger: Option<String>,
}

/// `POST /v1/read/:id`：把水位推到最新，回 `{id, readAt, unread: 0}`。
async fn mark_read<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let id = parse_session(&id)?;
    let result = host.commands().read(id).await?;
    Ok(Json(json!({
        "id": result.id,
        "readAt": result.read_at,
        "unread": result.unread,
    })))
}

#[derive(Debug, Deserialize)]
struct RenameBody {
    name: String,
}

/// `POST /v1/sessions/:id/rename`：trim、空 → 400；回生效的 `{id, name}`。
async fn rename<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let id = parse_session(&id)?;
    let body: RenameBody = if body.is_empty() {
        return Err(SessionError::BadRequest("name is required".to_string()));
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| SessionError::BadRequest(format!("rename body: {error}")))?
    };
    let result = host.commands().rename(id, body.name).await?;
    Ok(Json(json!({ "id": result.id, "name": result.name })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PinBody {
    pinned: bool,
    request_id: Option<String>,
}

/// `POST /v1/sessions/:id/pin`：置顶写穿。`requestId` 必填，重放回第一次的回执。
async fn pin<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let id = parse_session(&id)?;
    let body: PinBody = if body.is_empty() {
        return Err(SessionError::BadRequest(
            "pinned and requestId are required".to_string(),
        ));
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| SessionError::BadRequest(format!("pin body: {error}")))?
    };
    let request_id = body
        .request_id
        .filter(|value| !value.is_empty())
        .ok_or_else(|| SessionError::BadRequest("requestId is required".to_string()))?;
    let result = host.commands().pin(id, body.pinned, request_id).await?;
    Ok(Json(serde_json::to_value(result).map_err(|error| {
        SessionError::Internal(format!("serialize pin receipt: {error}"))
    })?))
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResetBody {
    /// 交接文本：省略 / `null` = 从零开始；`"…"` = 带这段用户消息起新上下文。
    #[serde(default)]
    handoff: Option<String>,
    /// 幂等锚：同一个锚重放回第一次的回执（与 pin / context-exclusions 同一条口径）。
    #[serde(default)]
    request_id: Option<String>,
}

/// `POST /v1/sessions/:id/reset`（`#137`）：开一个新上下文。
///
/// 回包是 **202 + submission 形状**，不是 200「已重置」：
/// - 空闲且没有排队项 → `{submissionId, entryId: N, status:"done"}`，`pi.reset` entry 已落地；
/// - 忙或已有排队项 → `{submissionId, entryId: null, status:"queued"}`，真落地由
///   `pi.generation` 在工具轮 / final 边界上做（当前 run 以 `reset` 结算）。
///
/// **不用 409**：reset 的语义本来就是「下一轮起新上下文」，排队是正常路径而不是拒绝；
/// 客户端看到 `entryId:null` 就该等 `pi.reset` 帧，不许自己把边界画出来。
///
/// 空 body 与 `{}` 等价（`handoff` / `requestId` 都可省）；坏 JSON 才 400。
async fn reset<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse> {
    let session = parse_session(&id)?;
    let body: ResetBody = if body.is_empty() {
        ResetBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| SessionError::BadRequest(format!("reset body: {error}")))?
    };
    let request_id = body.request_id.filter(|value| !value.is_empty());
    let result = host
        .commands()
        .reset(session, body.handoff, request_id)
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "submissionId": result.submission_id,
            "entryId": result.entry_id,
            "status": result.status,
        })),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextExclusionsBody {
    /// `exclude` / `restore`（封闭两值，durable 的 `ContextEditAction` 就是 wire 形状）。
    action: pi_durable::session::commands::ContextEditAction,
    /// 目标 entry id；乱序 / 重复都收，命令按升序去重。
    entry_ids: Vec<i64>,
    request_id: Option<String>,
}

/// `POST /v1/sessions/:id/context/exclusions`（#167）：让模型看不见 / 重新看见若干 entry。
///
/// 回执 `{requestId, status:"done", entryId, entryIds}`；同 `requestId` 重放**原样**回第一次
/// 的回执（幂等锚在 durable 的会话作用域文档里），不新增 entry。
///
/// 状态码：200 / 400（body 不合法、目标不在活动窗口、工具组不闭合 —— 后者另带 `gaps`）/
/// 404（会话不存在）/ 409（会话正忙：**不排队**，等这轮跑完再发）。
async fn context_exclusions<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let id = parse_session(&id)?;
    // 空 body 与 `{}` 不同：`action` / `entryIds` 都是必填，空 body 直接 400（`Json<T>` 会
    // 把空 body 也当 400，但文案是框架的口味 —— 这里自己给一句人话）。
    let body: ContextExclusionsBody = if body.is_empty() {
        return Err(SessionError::BadRequest(
            "action, entryIds and requestId are required".to_string(),
        ));
    } else {
        serde_json::from_slice(&body).map_err(|error| {
            SessionError::BadRequest(format!("context exclusions body: {error}"))
        })?
    };
    let request_id = body
        .request_id
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| SessionError::BadRequest("requestId is required".to_string()))?;
    let result = host
        .commands()
        .context_exclusions(id, body.action, body.entry_ids, request_id)
        .await?;
    Ok(Json(serde_json::to_value(result).map_err(|error| {
        SessionError::Internal(format!("serialize context exclusions receipt: {error}"))
    })?))
}

/// `GET /v1/selection`：当前选中的会话 id（`null` = 没选）。
async fn selection<H: Host>(State(host): State<H>) -> Result<Json<Value>> {
    let result = host.commands().selection().await?;
    Ok(Json(json!({ "id": result.id })))
}

/// `POST /v1/selection {id}`：写选中的会话；`{id:null}` 清空。
async fn write_selection<H: Host>(
    State(host): State<H>,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let body: SelectionBody = if body.is_empty() {
        return Err(SessionError::BadRequest("id is required".to_string()));
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| SessionError::BadRequest(format!("selection body: {error}")))?
    };
    let result = host.commands().select(body.id).await?;
    Ok(Json(json!({ "id": result.id })))
}

#[derive(Debug, Deserialize)]
struct SelectionBody {
    id: Option<i64>,
}

/// `POST /v1/sessions/{id}/config`：逐键覆盖，回 `{ id, ...生效值 }`。
///
/// `id` 必须回：`ConfigResult` 一直带着它（会话语义锚），客户端按「回包覆盖这条会话」消费时
/// 也得知道自己覆盖的是哪条。`id` 放最前，与 `purge` / `selection` 同一写法（#130）。
/// 生效值逐键原样铺在顶层 —— 加这一格不改「回包是生效值」这条语义。
async fn config<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>> {
    let id = parse_session(&id)?;
    let patch: Value = if body.is_empty() {
        return Err(SessionError::BadRequest("config patch is required".to_string()));
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| SessionError::BadRequest(format!("config body: {error}")))?
    };
    // 档位表来自 /v1/models 的编目，不是请求体：换模型时按新模型的表夹档位。
    let mut patch = patch;
    if let Some(model) = patch.get("model") {
        let wanted = model
            .get("provider")
            .and_then(Value::as_str)
            .zip(model.get("modelId").and_then(Value::as_str));
        if let Some((provider, model_id)) = wanted {
            if let Some(item) = host
                .assembled_models()
                .unwrap_or_else(|| host.models().clone())
                .items
                .iter()
                .find(|item| item.provider == provider && item.model_id == model_id)
            {
                patch["thinkingLevels"] = json!(item.thinking_levels);
            }
        }
    }
    let result = host.commands().configure(id, patch).await?;
    let body = match result.value {
        // 生效值是对象：`id` 插到最前（`preserve_order` 下顺序即回包顺序），其余键一字不动。
        Value::Object(map) => {
            let mut ordered = serde_json::Map::with_capacity(map.len() + 1);
            ordered.insert("id".to_string(), Value::from(result.id));
            ordered.extend(map);
            Value::Object(ordered)
        }
        // 生效值不是对象（正常路径不会）—— 不把它压成空：整份塞在 `value` 里，别吞。
        other => json!({ "id": result.id, "value": other }),
    };
    Ok(Json(body))
}

/// `POST /v1/sessions/{id}/purge`：真删 + 墓碑；第二次 409。
async fn purge<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let id = parse_session(&id)?;
    let result = host.commands().purge(id).await?;
    Ok(Json(json!({
        "id": result.id,
        "purged": true,
        "at": result.at,
    })))
}



/// `GET /v1/search?q=&kind=&limit=`（#85）：服务端扫一次会话正文 / 文档，
/// `q` 少于两个字符 → 400，`limit` 上限 100 且 `truncated` 明确。
#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: Option<String>,
    kind: Option<String>,
    limit: Option<usize>,
}

async fn search<H: Host>(
    State(host): State<H>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Value>> {
    let q = query.q.unwrap_or_default().trim().to_string();
    if q.chars().count() < 2 {
        return Err(SessionError::BadRequest("q must be at least 2 characters".into()));
    }
    let kind = query.kind.as_deref().unwrap_or("all");
    if !matches!(kind, "all" | "sessions" | "documents") {
        return Err(SessionError::BadRequest("kind must be all/sessions/documents".into()));
    }
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let all = host.source().search(&q, kind)?;
    let total = all.len();
    let truncated = total > limit;
    let items: Vec<Value> = all
        .into_iter()
        .take(limit)
        .map(|item| serde_json::to_value(item).expect("SearchItem is serializable"))
        .collect();
    Ok(Json(json!({ "items": items, "total": total, "truncated": truncated })))
}

/// `GET /v1/capabilities`：desk 按 modules 显示/隐藏功能面。
/// #51 只改 `runtime.provider` 一段：kind 由装配决定，不另造一张能力表。

#[derive(Debug, Deserialize)]
struct EntriesQuery {
    limit: Option<String>,
    cursor: Option<String>,
    /// 按 entry 的 `kind` 过滤（审计可见性靠它，不加新端点，spec 8.5）。
    kind: Option<String>,
    /// `system=1` 时额外回 `items[].delta` 与回放后的 `system`，且不过滤 `pi.system`。
    system: Option<String>,
}

/// `GET /v1/sessions/:id/entries`：`{ items, next }`，新的在前。
///
/// `next` 是**不透明**游标（`d<base36>`），客户端只许原样回传。`limit` 超 1000 **截断不报错**；
/// 0 / 非数字 / 伪造的游标才是 400。
async fn entries<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    Query(query): Query<EntriesQuery>,
) -> Result<Json<Value>> {
    let session = parse_session(&id)?;
    let limit = match query.limit.as_deref() {
        None => ENTRIES_MAX_LIMIT,
        Some(text) => text
            .parse::<usize>()
            .map_err(|_| SessionError::BadRequest(format!("limit is not a number: {text:?}")))?,
    };
    if limit == 0 {
        return Err(SessionError::BadRequest(
            "limit must be at least 1".to_string(),
        ));
    }
    let limit = limit.min(ENTRIES_MAX_LIMIT);
    let cursor = match query.cursor.as_deref() {
        None => None,
        Some(text) => {
            let cursor = Cursor::decode(text)
                .map_err(|_| SessionError::BadRequest(format!("invalid cursor: {text:?}")))?;
            if cursor.order != ScanOrder::Descending {
                return Err(SessionError::BadRequest(
                    "cursor was issued for another order".to_string(),
                ));
            }
            Some(cursor)
        }
    };
    if !host.source().exists(session)? {
        return Err(SessionError::NotFound(format!(
            "session {session} not found"
        )));
    }
    let (mut items, next) = host
        .source()
        .entries_page(session, limit, cursor.as_ref())?;
    if let Some(kind) = query.kind.as_deref() {
        items.retain(|entry| entry.get("kind").and_then(Value::as_str) == Some(kind));
    }
    let with_system = query.system.as_deref() == Some("1");
    if with_system {
        for item in &mut items {
            if item.get("kind").and_then(Value::as_str) == Some("pi.system") {
                item["delta"] = json!(pi_durable::session::system::entry_text(item));
            }
        }
    } else {
        items.retain(|entry| entry.get("kind").and_then(Value::as_str) != Some("pi.system"));
    }
    let mut response = json!({
        "items": items,
        "next": next.map(|cursor| cursor.encode()),
    });
    if with_system {
        // 回放：`pi.system` 的 `sections` 按 entry id 升序就地合并（`null` 删除）——
        // 与宿主喂给扩展的 `shown` 是**同一个重放函数**（`pi_durable::session::system`，
        // C5 #148）。以前这里只读 `model[].content`，而引擎写的段在 `sections` 里，
        // 于是 `?system=1` 永远回空串。
        let all = host.source().entries(session)?;
        response["system"] = json!(pi_durable::session::system::replay_text(&all));
    }
    Ok(Json(response))
}

/// `POST /v1/sessions/:id/abort`：没有活跃任务时 409（不是 200「假装停了」）。
async fn abort<H: Host>(State(host): State<H>, Path(id): Path<String>) -> Result<Json<Value>> {
    let session = parse_session(&id)?;
    host.commands().abort(session).await?;
    Ok(Json(json!({ "status": "aborted" })))
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ForkBody {
    #[serde(default)]
    entry_id: Option<i64>,
    #[serde(default)]
    name: Option<String>,
}

/// `POST /v1/sessions/:id/fork`：201 `{ id, at }`。body 可省（= 从最后一条分叉、不带名字）。
async fn fork<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse> {
    let session = parse_session(&id)?;
    // 空 body 与 `{}` 等价（`wire.md`：`entryId` / `name` 都可省）。用 `Bytes` 自己解，
    // 因为 `Json<T>` 会把空 body 当成 400 —— 那是提取器的口味，不是契约。
    let body: ForkBody = if body.is_empty() {
        ForkBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| SessionError::BadRequest(format!("fork body: {error}")))?
    };
    let result = host
        .commands()
        .fork(session, body.entry_id, body.name)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": result.id, "at": result.at })),
    ))
}

/// 每条 SSE 连接的未发送字节硬顶（spec ch6 建议 1MB，本实现把它钉死为硬顶的一部分）。
/// 它和 `ext-sdk` 的单帧上限同数，但两者是**独立上限、各自生效**：帧层管单条 RPC 帧，
/// 这里管一条 SSE 连接的全部未发送字节；谁都不许调另一个的数。超了就断这条连接，
/// 让客户端重连拿新 snapshot。不是帧数：一条大帧自己就能把内存打穿。
const SSE_UNSENT_LIMIT: usize = 1024 * 1024;

/// `GET /v1/sessions/:id/events` —— SSE。
///
/// 顺序是契约：**先 `snapshot`**，再增量。订阅在算快照**之前**做：否则算快照那几毫秒里
/// 发出的帧会掉在地上，客户端要等到下一次生成才知道。
async fn events<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
) -> Result<Sse<impl Stream<Item = std::result::Result<Event, Infallible>>>> {
    let id = parse_session(&id)?;
    let source = host.source().clone();
    if !source.exists(id)? {
        return Err(SessionError::NotFound(format!("session {id} not found")));
    }
    let subscription = host.hub().subscribe(id);
    let snapshot = crate::snapshot::frame(&*source, id)?;

    let (raw_tx, raw_rx) = mpsc::channel(256);
    tokio::spawn(forward(subscription, raw_tx));
    let (framed_tx, framed_rx) = mpsc::channel(64);
    coalesce::spawn(Framing::Windowed, raw_rx, framed_tx);

    // 背压计的是**未发送字节**：生产端把帧编码进队列时记账，消费端取走后销账。
    // 快读客户端的 outstanding 始终接近 0，不会被累计发送量误伤。
    let outstanding = Arc::new(AtomicUsize::new(0));
    let (encoded_tx, encoded_rx) = mpsc::channel::<PendingFrame>(8);
    tokio::spawn(encode_with_backpressure(
        id,
        framed_rx,
        encoded_tx,
        outstanding.clone(),
    ));

    // `#156`：首帧的信封就是切点 —— `sessionId` + `seq`（快照读事务算出来的那条提交）。
    let snapshot_seq = snapshot.seq;
    let snapshot_frame = Frame::at(snapshot.event, id, snapshot_seq);
    let Some(snapshot_data) = encode_data(&snapshot_frame, SSE_UNSENT_LIMIT) else {
        return Err(SessionError::Internal(
            "snapshot frame exceeds SSE limit".into(),
        ));
    };
    let first = futures::stream::once(async move { Ok(Event::default().data(snapshot_data)) });
    let rest = futures::stream::unfold(
        (encoded_rx, outstanding, None::<UnsentGuard>),
        |(mut rx, outstanding, previous)| async move {
            // 上一轮的守卫在这一 poll 开始时被 drop（销账）；即便上次返回的帧
            // 从未交给 socket，也会被回收。
            drop(previous);
            let Some(frame) = rx.recv().await else {
                return None;
            };
            // 销账交给守卫的 `Drop`，不在这一行手工 `fetch_sub`：客户端断开会取消
            // 这个 future，手工那行就不会跑，配额永久泄漏。守卫跟着帧一起生命周期。
            let PendingFrame { data, guard } = frame;
            Some((
                Ok(Event::default().data(data)),
                (rx, outstanding, Some(guard)),
            ))
        },
    );
    // 心跳：`wire.md` 没规定间隔，15 s 足够穿过常见反代的 60 s 空闲超时。
    Ok(Sse::new(first.chain(rest)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// `wire.md` 的帧形状是**数据里带 `type`**，不是 SSE 的 `event:` 名 —— 这里只编码
/// `data:` 负载。
///
/// 序列化直接写进**受预算约束的 writer**：超限就中止，不先生成完整字符串再检查。
/// "拒绝发生在分配之前" 的判据就在这一层 —— 不会为了丢掉一帧而先分配它的全尺寸副本。
fn encode_data(frame: &Frame, limit: usize) -> Option<String> {
    let mut writer = LimitedWriter {
        buf: Vec::new(),
        limit,
    };
    // `RemoteEvent` / `Frame` 全是 `Serialize`；序列化失败只可能是 `Unknown`（不产出）。
    serde_json::to_writer(&mut writer, frame).ok()?;
    String::from_utf8(writer.buf).ok()
}

/// 有硬上限的 `Write`：写满 `limit` 字节后立刻报错，不再延长缓冲区。
struct LimitedWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl Write for LimitedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.buf.len() + bytes.len() > self.limit {
            return Err(io::Error::other("SSE frame exceeds unsent byte limit"));
        }
        self.buf.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 一条已编码、尚未交给客户端的 SSE 帧。`guard` 在帧被消费/丢弃时销账。
struct PendingFrame {
    data: String,
    guard: UnsentGuard,
}

/// 未发送字节的 RAII 销账守卫。`Drop` 一定跑：正常消费、future 被取消、客户端断开
/// 都走同一条路。没有它，取消一次连接就永久泄漏那几字节配额。
struct UnsentGuard {
    outstanding: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for UnsentGuard {
    fn drop(&mut self) {
        self.outstanding.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// 把合帧后的事件编码入队，并维护「未发送字节」。
///
/// 检查在 `send().await` **之前**：撞顶时不再把帧交给队列，任务退出、下游流关闭，
/// 客户端重连拿 `snapshot`。这是 `Lagged` 那条断流路径在字节维度的对应物。
async fn encode_with_backpressure(
    session_id: i64,
    mut framed: mpsc::Receiver<Frame>,
    tx: mpsc::Sender<PendingFrame>,
    outstanding: Arc<AtomicUsize>,
) {
    while let Some(frame) = framed.recv().await {
        let Some(data) = encode_data(&frame, SSE_UNSENT_LIMIT) else {
            return;
        };
        let bytes = data.len();
        let queued = outstanding.load(Ordering::Relaxed) + bytes;
        if queued > SSE_UNSENT_LIMIT {
            // 协议哑：不加事件类型，留一行服务端日志给事后排查。
            eprintln!(
                "nous-server: sse backpressure: session={session_id} bytes={queued} reason=backpressure"
            );
            return;
        }
        outstanding.fetch_add(bytes, Ordering::Relaxed);
        let guard = UnsentGuard {
            outstanding: outstanding.clone(),
            bytes,
        };
        if tx.send(PendingFrame { data, guard }).await.is_err() {
            return;
        }
    }
}

/// 广播 → mpsc。`Lagged` 表示客户端落后超过缓冲：补丁流已断，**断开连接**让客户端
/// 重连拿新 `snapshot`。不补旧帧（补丁流不是可独立应用的快照）。
async fn forward(
    mut subscription: broadcast::Receiver<Frame>,
    tx: mpsc::Sender<Frame>,
) {
    loop {
        match subscription.recv().await {
            Ok(event) => {
                if tx.send(event).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => return,
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// 路径里的 `:id` 用字符串接再自己 parse —— 让 axum 的 `Path<i64>` 拒掉会吐纯文本。
/// `messages` 还留在 `server`，所以它也得是 `pub`。
pub fn parse_session(raw: &str) -> Result<i64> {
    raw.parse::<i64>()
        .map_err(|_| SessionError::BadRequest(format!("session id is not a number: {raw:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #156：慢消费者（广播 `Lagged`）必须**关流**，不是 `continue` 跳帧。
    ///
    /// 判据看下游：`forward` 返回后发送端被 drop，接收端读到 `None`（= 流关闭）。
    /// 退回 `continue` 的实现会一直活着并继续转发。
    #[tokio::test]
    async fn a_lagged_subscription_closes_the_stream_instead_of_skipping() {
        let hub = crate::hub::Hub::new();
        let subscription = hub.subscribe(1);
        // 没人读这条订阅：超过通道容量之后 `recv` 必然 `Lagged`。
        for seq in 0..600 {
            hub.publish_at(
                1,
                Some(seq),
                RemoteEvent::EntryAppended {
                    entry: json!({ "id": seq }),
                },
            );
        }
        let (tx, mut rx) = mpsc::channel(4);
        forward(subscription, tx).await;
        assert!(
            rx.recv().await.is_none(),
            "`forward` 返回后下游必须看到流关闭（`None`），而不是继续等下一帧"
        );
    }

    /// 超限帧在序列化途中就中止：没有先分配它的全尺寸副本。
    #[test]
    fn an_oversized_frame_is_refused_before_it_is_fully_materialized() {
        let event = RemoteEvent::EntryAppended {
            entry: json!({ "blob": "x".repeat(4 * SSE_UNSENT_LIMIT) }),
        };
        let mut writer = LimitedWriter {
            buf: Vec::new(),
            limit: SSE_UNSENT_LIMIT,
        };
        let error = serde_json::to_writer(&mut writer, &Frame::new(event.clone())).unwrap_err();
        assert!(error.is_io(), "应当是 writer 在超限处中止：{error}");
        assert!(
            writer.buf.len() <= SSE_UNSENT_LIMIT,
            "中止时缓冲区不该膨胀到全尺寸：{}",
            writer.buf.len()
        );
        assert!(encode_data(&Frame::new(event), SSE_UNSENT_LIMIT).is_none());
    }
}
/// `POST /v1/resources?name=<原名>`：正文是裸字节，`content-type` 记成 mime。
///
/// 回 `201 {id,name,bytes,sha256,createdAt}`。超上限 413、名字不合法 400（不静默改名）、
/// 没装配存储 503（不假装成功）。
async fn put_resource<H: Host>(
    State(host): State<H>,
    Query(query): Query<ResourceQuery>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse> {
    let store = host
        .resources()
        .ok_or_else(|| SessionError::ServiceUnavailable("这个进程没有装配附件存储".to_string()))?;
    let name = query
        .name
        .ok_or_else(|| SessionError::BadRequest("name query 必填（原文件名）".to_string()))?;
    let mime = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let meta = store.put(&name, mime.as_deref(), &body, host.now_ms())?;
    Ok((StatusCode::CREATED, Json(meta.to_json())))
}

/// `GET /v1/resources/:id`：元数据（含 mime —— 下载要用它，引用不需要）。
async fn get_resource<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse> {
    let store = host
        .resources()
        .ok_or_else(|| SessionError::ServiceUnavailable("这个进程没有装配附件存储".to_string()))?;
    Ok(Json(store.meta(&id)?.mime_json()))
}

/// `GET /v1/resources/:id/content`：正文。`content-type` 用存下来的 mime。
async fn resource_body<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse> {
    let store = host
        .resources()
        .ok_or_else(|| SessionError::ServiceUnavailable("这个进程没有装配附件存储".to_string()))?;
    let meta = store.meta(&id)?;
    let body = store.body(&id)?;
    let mime = meta
        .mime
        .parse::<axum::http::HeaderValue>()
        .unwrap_or_else(|_| axum::http::HeaderValue::from_static("application/octet-stream"));
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(axum::http::header::CONTENT_TYPE, mime);
    Ok(response)
}

#[derive(Debug, Deserialize)]
struct ResourceQuery {
    #[serde(default)]
    name: Option<String>,
}

/// 端点唯一真相：`/v1/_routes`、`/v1/capabilities`、`docs/plugin-versions.md`
/// 三处都从这里读，`plugin.toml` 里**没有**端点表（规则 11）。
pub fn routes<H>() -> Vec<nous_routes::Route<H>>
where
    H: Host + Clone + Send + Sync + 'static,
{
    vec![
        nous_routes::Route::new("GET", "/v1/sessions", MODULE, || get(sessions::<H>)),
        nous_routes::Route::new("POST", "/v1/sessions", MODULE, || post(create_session::<H>)),
        nous_routes::Route::new("GET", "/v1/sessions/{id}/entries", MODULE, || get(entries::<H>)),
        nous_routes::Route::new("GET", "/v1/sessions/{id}/events", MODULE, || get(events::<H>)),
        nous_routes::Route::new("POST", "/v1/sessions/{id}/abort", MODULE, || post(abort::<H>)),
        nous_routes::Route::new("POST", "/v1/sessions/{id}/fork", MODULE, || post(fork::<H>)),
        // #137 的 HTTP 入口（库面早就有，缺的是这一层壳）。声明在这里，`_routes` /
        // capabilities / openapi 三处自动跟上 —— 别在任何一处手写这条路径。
        nous_routes::Route::new("POST", "/v1/sessions/{id}/reset", MODULE, || post(reset::<H>)),
        nous_routes::Route::new("POST", "/v1/sessions/{id}/rename", MODULE, || post(rename::<H>)),
        nous_routes::Route::new("POST", "/v1/sessions/{id}/pin", MODULE, || post(pin::<H>)),
        // #167：上下文排除 / 恢复（`pi.context-edit`）。声明在这里，`_routes` / capabilities /
        // openapi 三处自动跟上 —— 别在任何一处手写这条路径。
        nous_routes::Route::new("POST", "/v1/sessions/{id}/context/exclusions", MODULE, || {
            post(context_exclusions::<H>)
        }),
        nous_routes::Route::new("POST", "/v1/sessions/{id}/config", MODULE, || post(config::<H>)),
        // #139 B2：signal 投递。任务 id 全局唯一，所以不带会话段。
        nous_routes::Route::new("POST", "/v1/tasks/{id}/signal", MODULE, || post(post_signal::<H>)),
        nous_routes::Route::new("POST", "/v1/sessions/{id}/purge", MODULE, || post(purge::<H>)),
        nous_routes::Route::new("GET", "/v1/unread", MODULE, || get(unread::<H>)),
        nous_routes::Route::new("GET", "/v1/origins", MODULE, || get(origins::<H>)),
        nous_routes::Route::new("POST", "/v1/read/{id}", MODULE, || post(mark_read::<H>)),
        nous_routes::Route::new("GET", "/v1/selection", MODULE, || get(selection::<H>)),
        nous_routes::Route::new("POST", "/v1/selection", MODULE, || post(write_selection::<H>)),
        nous_routes::Route::new("GET", "/v1/search", MODULE, || get(search::<H>)),
        // #123：附件。上传走 query 的 `name`，正文是裸字节（不是 multipart：客户端是
        // 桌面端，裸字节最少一层解析，也最容易把「名字里有逗号」这种事做对）。
        // 请求体上限由本模块自己判（`resources::MAX_BYTES`，回 `{error}` 的 413），所以把
        // axum 的默认 2 MB 抬到「比我们的上限宽一截」：抬到 4 倍是为了让**超限的请求也能进
        // handler**，回包才有那句人话；只抬到 +1 字节的话，再大一点就由框架吐一个空 413。
        nous_routes::Route::new("POST", "/v1/resources", MODULE, || {
            post(put_resource::<H>).layer(axum::extract::DefaultBodyLimit::max(
                crate::resources::MAX_BYTES * 4,
            ))
        }),
        nous_routes::Route::new("GET", "/v1/resources/{id}", MODULE, || get(get_resource::<H>)),
        nous_routes::Route::new("GET", "/v1/resources/{id}/content", MODULE, || get(resource_body::<H>)),
    ]
}
