//! `repo` 模块自己的端点：`/v1/repos/{repo}/*` 那 39 条（#75 / #76 / #77 / #101 / #104 / #105 / #106 / #116 / #125）。
//!
//! handler 住在插件里（Magento 2 那种「模块自带 controller」）。插件不认识
//! `server` 的 `AppState`，只声明它需要什么（[`Host`]），由宿主实现并注入。
//!
//! 这里只做 HTTP ↔ 本 crate 的翻译：错误码映射、查询参数、JSON 形状。
//! 文件 CRUD、git 语义、变体绑定全在本 crate 的其它模块里，这里**不碰进程**。
//!
//! 三组端点共用同一个 `:repo` 前缀，`REPO_KINDS` 是那六个值的唯一真相：
//!
//! - 前 20 条是私库本体（status / pending / history / archive / variants / rollback /
//!   categories）；
//! - 后 19 条是上游追踪（sources / upstream/*），只挂在 `skills` 上。

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use nous_routes::HttpRefusal;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{Refusal, Repo, RepoError, Source, Upstream, VariantFamily};

/// 模块名（规则 12 的全名是小写 `repo`）：`/v1/capabilities` 的 `modules[].name`、
/// `/v1/_routes` 的 `module` 标签都用它。
pub const MODULE: &str = "Repo";

/// 六套私库的名字。`:repo` 不是任意字符串，未知值必须 400。
pub const REPO_KINDS: &[&str] = &["presets", "skills", "prompts", "extend", "triggers", "elements"];

/// 宿主能力：这个插件只认识四件事。
///
/// 每个 `Option` 返回 `None` 都是「宿主没装配」（目录不存在 / 没配 data 根），
/// 端点据此诚实回 409/500，**不退回空 200**。
pub trait Host {
    /// 某套私库的仓库句柄（`None` = 那套没装配）。
    fn repo(&self, kind: &str) -> Option<Arc<Repo>>;

    /// 变体绑定表的落盘路径（只有 `skills` / `extend` 有）。
    fn variant_table(&self, kind: &str) -> Option<PathBuf>;

    /// 上游镜像的 `data/` 根（`NOUS_DATA`）。没有它上游无处落盘。
    fn upstream_data(&self) -> Option<PathBuf>;

    /// 头像上游的基地址（#101）：`None` = 生产的 `https://github.com`。
    ///
    /// 只有测试会实现成别的值（一个本地假上游）—— 判据要能在不出网的情况下
    /// 验「取到就落缓存 / 取不到回 404」。
    fn avatar_base(&self) -> Option<String> {
        None
    }

    /// #103：元素库根 —— 凭证包的元数据（`ckind` / `host` / `insecure_tls`）在那里。
    /// `None` = 没装配：带 `credential` 的源回 `auth-failed`（不猜 ckind）。
    fn elements_root(&self) -> Option<PathBuf> {
        None
    }

    /// `variants/usage` 的反查：谁在引用这个变体。会话记录归 durable，插件不自己开库。
    fn source_usage(&self, field: &str) -> Result<Value, HttpRefusal>;
}

/// `Arc<T>` 也是宿主：路由装进 `Router<Arc<AppState>>` 时不用再写一层转发。
impl<T: Host + ?Sized> Host for Arc<T> {
    fn repo(&self, kind: &str) -> Option<Arc<Repo>> {
        (**self).repo(kind)
    }
    fn variant_table(&self, kind: &str) -> Option<PathBuf> {
        (**self).variant_table(kind)
    }
    fn upstream_data(&self) -> Option<PathBuf> {
        (**self).upstream_data()
    }
    fn avatar_base(&self) -> Option<String> {
        (**self).avatar_base()
    }
    fn elements_root(&self) -> Option<PathBuf> {
        (**self).elements_root()
    }
    fn source_usage(&self, field: &str) -> Result<Value, HttpRefusal> {
        (**self).source_usage(field)
    }
}

type EndpointResult = std::result::Result<Json<Value>, HttpRefusal>;

/// `RepoError` → HTTP 回包：先由本 crate 的 [`Refusal`] 判语义，再两格搬运。
///
/// **搬家前后逐字一致**：409 的 `{content, etag}` 富化就在 `Refusal::body()` 里。
fn http(error: RepoError) -> HttpRefusal {
    let refusal = Refusal::from_repo(error);
    HttpRefusal::new(refusal.status, refusal.body())
}

fn json_result<T: serde::Serialize>(result: std::result::Result<T, RepoError>) -> EndpointResult {
    Ok(Json(serde_json::to_value(result.map_err(http)?).unwrap_or(Value::Null)))
}

/// 校验 `:repo` 并取句柄。未知值 400，未装配 500 —— 两件事分开。
fn select<H: Host>(host: &H, kind: &str) -> std::result::Result<Arc<Repo>, HttpRefusal> {
    if !REPO_KINDS.contains(&kind) {
        return Err(HttpRefusal::bad_request(format!("未知私库：{kind}")));
    }
    host.repo(kind)
        .ok_or_else(|| HttpRefusal::internal(format!("私库未装配：{kind}")))
}

// ---------------------------------------------------------------- 请求体

#[derive(Debug, Clone, Deserialize)]
pub struct CommitBody {
    pub paths: Vec<String>,
    pub message: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NameBody {
    pub name: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

/// 类别目录动作的请求体（`POST /v1/repos/{repo}/categories`）。
///
/// `op` 是 `add` / `rename` / `remove`；`from` 是类别路径（`工程/事故`），
/// `rename` 时 `to` 必填。合仓后类别是目录，`from` 为空一律 400。
#[derive(Debug, Clone, Deserialize)]
pub struct CategoryBody {
    pub op: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DiffQuery {
    pub path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CommitQuery {
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct HistoryQuery {
    pub name: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct HistoryDiffQuery {
    pub name: Option<String>,
    pub hash: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantIdBody {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantBindBody {
    pub id: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantBranchBody {
    pub id: String,
    pub branch: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantPublishBody {
    pub id: String,
    pub message: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantPruneBody {
    pub id: String,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantUsageQuery {
    pub id: String,
}

/// `POST /v1/repos/extend/rollback` 的入参（#116）。
///
/// 没有 `requestId`：同一 hash checkout 两次结果相同，天然幂等。
#[derive(Debug, Clone, Deserialize)]
pub struct RollbackBody {
    pub name: String,
    pub hash: String,
}

// ---------------------------------------------------------------- 私库本体

/// 变体只给技能 / 扩展；其余私库（presets / prompts）回 400。
fn variant_kind(kind: &str) -> std::result::Result<(&'static str, VariantFamily), HttpRefusal> {
    match kind {
        "skills" => Ok(("skills", VariantFamily::Skill)),
        "extend" => Ok(("extend", VariantFamily::Extension)),
        other if REPO_KINDS.contains(&other) => {
            Err(HttpRefusal::bad_request(format!("私库 {other} 没有变体")))
        }
        other => Err(HttpRefusal::bad_request(format!("未知私库：{other}"))),
    }
}

fn table_path<H: Host>(host: &H, kind: &str) -> std::result::Result<PathBuf, HttpRefusal> {
    host.variant_table(kind)
        .ok_or_else(|| HttpRefusal::conflict("变体绑定表未装配"))
}

async fn variants<H: Host>(State(host): State<H>, AxumPath(kind): AxumPath<String>) -> EndpointResult {
    let (kind, _) = variant_kind(&kind)?;
    let repo = select(&host, kind)?;
    json_result(repo.variants(&table_path(&host, kind)?))
}

async fn variant_bind<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<VariantBindBody>,
) -> EndpointResult {
    let (kind, family) = variant_kind(&kind)?;
    let repo = select(&host, kind)?;
    let paths: Vec<&str> = body.paths.iter().map(String::as_str).collect();
    json_result(repo.bind(family, &table_path(&host, kind)?, crate::BindVariant {
        id: &body.id,
        paths: &paths,
    }))
}

async fn variant_unbind<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<VariantIdBody>,
) -> EndpointResult {
    let (kind, family) = variant_kind(&kind)?;
    let repo = select(&host, kind)?;
    repo.unbind(family, &table_path(&host, kind)?, &body.id).map_err(http)?;
    Ok(Json(json!({ "id": body.id, "removed": true })))
}

async fn variant_branch<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<VariantBranchBody>,
) -> EndpointResult {
    let (kind, family) = variant_kind(&kind)?;
    let repo = select(&host, kind)?;
    let table = table_path(&host, kind)?;
    let branch = repo.switch_branch(family, &table, &body.id, &body.branch).map_err(http)?;
    let root = repo
        .variants(&table)
        .ok()
        .and_then(|v| v["variants"][family_key(family)][&body.id]["root"].as_str().map(str::to_string))
        .unwrap_or_default();
    Ok(Json(json!({ "id": body.id, "branch": branch, "root": root })))
}

fn family_key(family: VariantFamily) -> &'static str {
    // 与私库名一致（同 `VariantFamily::key`）：`skills` / `extend`。
    match family {
        VariantFamily::Skill => "skills",
        VariantFamily::Extension => "extend",
    }
}

async fn variant_publish<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<VariantPublishBody>,
) -> EndpointResult {
    let (kind, family) = variant_kind(&kind)?;
    let repo = select(&host, kind)?;
    json_result(repo.publish(
        family,
        &table_path(&host, kind)?,
        &body.id,
        &body.message,
        body.request_id.as_deref(),
    ))
}

async fn variant_prune<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<VariantPruneBody>,
) -> EndpointResult {
    let (kind, family) = variant_kind(&kind)?;
    let repo = select(&host, kind)?;
    let result = repo
        .prune(family, &table_path(&host, kind)?, &body.id, crate::PruneVariant { force: body.force })
        .map_err(http)?;
    Ok(Json(json!({
        "unmerged": result.unmerged,
        "remoteBranch": result.remote_branch,
        "removed": true,
    })))
}

async fn variant_usage<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<VariantUsageQuery>,
) -> EndpointResult {
    let (kind, _) = variant_kind(&kind)?;
    let _ = select(&host, kind)?;
    let _ = table_path(&host, kind)?;
    let field = if kind == "skills" { "skills" } else { "extensions" };
    let usage = host.source_usage(field)?;
    Ok(Json(
        usage
            .get(&q.id)
            .cloned()
            .unwrap_or(Value::Null)
            .as_array()
            .map(|ids| json!(ids))
            .unwrap_or(json!([])),
    ))
}

async fn status<H: Host>(State(host): State<H>, AxumPath(kind): AxumPath<String>) -> EndpointResult {
    let repo = select(&host, &kind)?;
    json_result(repo.status())
}

async fn pending<H: Host>(State(host): State<H>, AxumPath(kind): AxumPath<String>) -> EndpointResult {
    let repo = select(&host, &kind)?;
    let units = repo.pending().map_err(http)?;
    Ok(Json(json!({ "units": units })))
}

/// `GET /v1/repos/{repo}/archive`：`.archive/` 里的单元名（归档区的读面）。
///
/// 写面早在（`archive` / `restore` / `purge`）：没有这条，客户端只能「猜着恢复」。
async fn archived<H: Host>(State(host): State<H>, AxumPath(kind): AxumPath<String>) -> EndpointResult {
    let repo = select(&host, &kind)?;
    let items = repo.archived().map_err(http)?;
    Ok(Json(json!({ "items": items })))
}

async fn pending_diff<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<DiffQuery>,
) -> EndpointResult {
    let repo = select(&host, &kind)?;
    json_result(repo.pending_diff(&q.path.unwrap_or_default()))
}

async fn pending_commit<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<CommitQuery>,
) -> EndpointResult {
    let repo = select(&host, &kind)?;
    let hash = q.hash.unwrap_or_default();
    json_result(repo.pending_commit(&hash))
}

async fn commit<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<CommitBody>,
) -> EndpointResult {
    let repo = select(&host, &kind)?;
    json_result(repo.commit(&body.paths, &body.message, body.request_id.as_deref()))
}

async fn history<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<HistoryQuery>,
) -> EndpointResult {
    let repo = select(&host, &kind)?;
    let items = repo
        .history(&q.name.unwrap_or_default(), q.limit.unwrap_or(50))
        .map_err(http)?;
    Ok(Json(json!({ "items": items })))
}

async fn history_diff<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<HistoryDiffQuery>,
) -> EndpointResult {
    let repo = select(&host, &kind)?;
    json_result(repo.history_diff(
        &q.name.unwrap_or_default(),
        &q.hash.unwrap_or_default(),
        &q.path.unwrap_or_default(),
    ))
}

/// `POST /v1/repos/extend/rollback` `{name, hash}` → `{name, hash, head, filesChanged}`（#116）。
///
/// **checkout 到工作区就停**：不 commit、不 push、HEAD 不变。想让它生效得再点
/// `POST /v1/extensions/publish` —— 同「保存 ≠ 发布」。
///
/// 只接受 `repo = extend`（技能 / 提示词没有这条需求）：其它仓（含未知仓名）回 404
/// `该仓不支持回滚`，而不是 400 —— 客户端拼错了仓名与「这个仓就是不支持」不是同一件事。
///
/// 409 只有一种含义：**这个私库的写锁被占**（有发布在飞）。锁是整仓粒度、不分名字 ——
/// 扩展的发布一次提交所有 pending unit，回滚改的盘正是那次提交要扫的面，
/// 理由写在 `docs/decisions.md` 2026-12-06「#116 回滚的 409 是整仓写锁」那条。
async fn rollback<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<RollbackBody>,
) -> EndpointResult {
    if kind != "extend" {
        return Err(HttpRefusal::not_found("该仓不支持回滚"));
    }
    let repo = select(&host, &kind)?;
    json_result(repo.rollback_extend(&body.name, &body.hash))
}

async fn archive<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<NameBody>,
) -> EndpointResult {
    lifecycle(select(&host, &kind)?, |r| r.archive(&body.name, body.request_id.as_deref()))
}

/// `POST /v1/repos/{repo}/categories`：类别目录的增 / 改名 / 删。
///
/// 与 create / duplicate 一样**只动工作区**：回执带 `moved`（被挪目录的条目）和
/// 改完之后盘上真有的 `categories`，发布仍走 `POST /v1/{kind}/publish`。
async fn categories<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<CategoryBody>,
) -> EndpointResult {
    let repo = select(&host, &kind)?;
    json_result(repo.category_op(&body.op, &body.from, body.to.as_deref()))
}

async fn restore<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<NameBody>,
) -> EndpointResult {
    lifecycle(select(&host, &kind)?, |r| r.restore(&body.name, body.request_id.as_deref()))
}

async fn purge<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<NameBody>,
) -> EndpointResult {
    let repo = select(&host, &kind)?;
    // #106：删除腿收尾 —— 删之前读归档目录里的脚标，删成功才补 `removed_at`。
    let foot = if kind == "skills" { archived_upstream_foot(&repo, &body.name) } else { None };
    let result = repo.purge(&body.name, body.request_id.as_deref());
    if result.is_ok() {
        if let (Some(foot), Ok(up)) = (foot, upstream(&host, &kind)) {
            // 账本写不进去不该让已经删掉的技能「看起来没删」。
            let _ = up.record_removal(&foot);
        }
    }
    json_result(result)
}

/// 归档区里的那条技能还带不带 `upstream` 脚标；名字不合法就当没有。
fn archived_upstream_foot(repo: &Repo, name: &str) -> Option<String> {
    let name = crate::check_name(name).ok()?;
    let path = repo.root().join(".archive").join(name).join("nous.json");
    let text = std::fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    doc.get("upstream").and_then(Value::as_str).map(str::to_string)
}

fn lifecycle<F>(repo: Arc<Repo>, f: F) -> EndpointResult
where
    F: FnOnce(&Repo) -> std::result::Result<crate::LifecycleResult, RepoError>,
{
    json_result(f(&repo))
}

// ---------------------------------------------------------------- 上游追踪（#77）

#[derive(Debug, Deserialize)]
pub struct SourcesBody {
    pub sources: Vec<Source>,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpstreamNameQuery {
    pub name: Option<String>,
    pub path: Option<String>,
}

/// `GET …/upstream/diff` 的查询参数（#125）：`from` 必给，`to` 缺省 = 镜像 HEAD。
#[derive(Debug, Deserialize, Default)]
pub struct UpstreamDiffQuery {
    pub name: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpstreamBody {
    pub name: String,
    /// 老字段：认的 commit（`pin` 的别名，两个都收）。
    #[serde(default)]
    pub commit: Option<String>,
    /// #104：任意 tag 指向的 commit（7-40 位 sha）。缺省 = 镜像 HEAD。
    #[serde(default)]
    pub pin: Option<String>,
    /// #104：门面 tag；必须在镜像 tag 清单里且指向这一版。
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    /// 幂等锚（#104 起 pin 真的用它）：同一个值重放回第一次的回执。
    /// 老客户端写 `request_id`、新客户端写 `requestId`，两个都收。
    #[serde(default, alias = "requestId")]
    pub request_id: Option<String>,
}

/// `POST …/upstream/preview` 的入参：**还没订阅的**地址。
#[derive(Debug, Deserialize)]
pub struct PreviewBody {
    pub url: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub prefix: Option<String>,
}

/// 上游只挂在 `skills` 私库上：sources.json 住技能仓，镜像来自 data/upstream。
fn upstream<H: Host>(host: &H, kind: &str) -> std::result::Result<Upstream, HttpRefusal> {
    if kind != "skills" {
        return Err(HttpRefusal::bad_request(format!("上游追踪只支持 skills，不支持 {kind}")));
    }
    let repo = select(host, kind)?;
    let data = host.upstream_data().ok_or_else(|| {
        HttpRefusal::conflict("没有 data 根：上游镜像无处落盘（设 NOUS_DATA）")
    })?;
    std::fs::create_dir_all(&data).map_err(|e| HttpRefusal::internal(e.to_string()))?;
    Upstream::open(repo.root(), data)
        .map_err(http)
        .map(|up| up.with_avatar_base(host.avatar_base()).with_elements_root(host.elements_root()))
}

async fn sources<H: Host>(State(host): State<H>, AxumPath(kind): AxumPath<String>) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    Ok(Json(up.sources_doc().map_err(http)?))
}

async fn write_sources<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<SourcesBody>,
) -> EndpointResult {
    if !REPO_KINDS.contains(&kind.as_str()) {
        return Err(HttpRefusal::bad_request(format!("未知私库：{kind}")));
    }
    let up = upstream(&host, &kind)?;
    let sources = up.subscribe(&body.sources).await.map_err(http)?;
    Ok(Json(json!({ "ok": true, "sources": sources })))
}

/// `GET …/upstream/avatar?owner=` 的查询参数。
#[derive(Debug, Deserialize, Default)]
pub struct AvatarQuery {
    pub owner: Option<String>,
}

/// `GET …/upstream/avatar?owner=` → `image/png` 字节流（#101）。
///
/// 这是 repo 端点里**第一个非 JSON 回包**：没头像一律 404，客户端据此当「没有头像」
/// 处理，不必解析错误体。缓存命中不出网，同一 owner 反复 GET 回同一份字节。
async fn avatar<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(query): Query<AvatarQuery>,
) -> std::result::Result<Response, HttpRefusal> {
    let up = upstream(&host, &kind)?;
    let bytes = up.avatar(query.owner.as_deref().unwrap_or_default()).await.map_err(http)?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, crate::avatar::CACHE_CONTROL),
        ],
        bytes,
    )
        .into_response())
}

async fn overview<H: Host>(State(host): State<H>, AxumPath(kind): AxumPath<String>) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let (sources, errors) = up.status_with_errors();
    let rows: Vec<Value> = sources
        .iter()
        .map(upstream_row)
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| HttpRefusal::internal(e.to_string()))?;
    Ok(Json(json!({ "sources": rows, "errors": errors })))
}

/// #105：概览每行都显式带 `license`（`null` = 老数据没判过）+ 有文件时的 `license_file`。
///
/// `Source` 自己的 serde 对这两个键是 `skip_serializing_if = None`（`sources.json`
/// 里老数据保持缺键），而回包需要 `license: null` 这一语义 —— 所以在这一层补。
fn upstream_row(row: &crate::UpstreamStatus) -> std::result::Result<Value, serde_json::Error> {
    let mut value = serde_json::to_value(row)?;
    if let Some(map) = value.as_object_mut() {
        map.insert("license".into(), json!(row.source.license));
        if let Some(file) = &row.source.license_file {
            map.insert("license_file".into(), json!(file));
        }
    }
    Ok(value)
}

async fn refresh<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<UpstreamBody>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let head = up.refresh(&body.name).map_err(http)?;
    Ok(Json(json!({ "ok": true, "name": body.name, "head": head })))
}

async fn pin<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<UpstreamBody>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let commit = body.pin.clone().or_else(|| body.commit.clone());
    let receipt = up
        .pin_version(
            &body.name,
            commit.as_deref(),
            body.tag.as_deref(),
            body.request_id.as_deref(),
        )
        .map_err(http)?;
    Ok(Json(json!({
        "ok": true,
        "name": receipt.name,
        // `commit` 是老客户端的字段；`pin` / `tag` / `version` 是 #104 的新形状。
        "commit": receipt.commit,
        "pin": receipt.pin,
        "tag": receipt.tag,
        "version": receipt.version,
        "checked_out": receipt.checked_out,
        "requestId": receipt.request_id,
    })))
}

/// `GET …/upstream/:id/tags`：镜像里 `git tag` 现查。没镜像 / 没 tag → 空数组。
async fn tags<H: Host>(
    State(host): State<H>,
    AxumPath((kind, id)): AxumPath<(String, String)>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let list = up.tags(&id).map_err(http)?;
    Ok(Json(json!({
        "mirror": list.mirror,
        "mirror_head": list.mirror_head,
        "tags": list.tags,
    })))
}

/// `GET …/upstream/:id/check`：轻量探测最新 tag（只 `ls-remote`，不拉不 checkout）。
async fn check_latest<H: Host>(
    State(host): State<H>,
    AxumPath((kind, id)): AxumPath<(String, String)>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let check = up.check_latest(&id).map_err(http)?;
    Ok(Json(serde_json::to_value(check).unwrap_or(Value::Null)))
}

async fn check<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    body: Option<Json<UpstreamBody>>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let name = body.and_then(|Json(body)| if body.name.is_empty() { None } else { Some(body.name) });
    let checks = up.check(name.as_deref()).map_err(http)?;
    // `errors` 是后加的（#102）：一条死链不该让批量 check 整个失败，
    // 错误对象形如 `{source, error, kind}`。
    Ok(Json(json!({ "ok": true, "checks": checks.checks, "errors": checks.errors })))
}

async fn sync<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<UpstreamBody>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let head = up.sync(&body.name).map_err(http)?;
    Ok(Json(json!({ "ok": true, "name": body.name, "head": head })))
}

async fn tree<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<UpstreamNameQuery>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let name = q.name.as_deref().unwrap_or_default();
    let path = q.path.as_deref().unwrap_or_default();
    let items = up.tree_items(name, path).map_err(http)?;
    // #106：这条技能的导入历史并进 tree 回包（确认层本来就问 tree 拿文件清单，
    // 不再多开一个端点）。根目录不是一条技能，history 就是空数组。
    let history = if path.trim().is_empty() {
        Vec::new()
    } else {
        up.history(name, path).map_err(http)?
    };
    Ok(Json(json!({ "items": items, "history": history })))
}

async fn file<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<UpstreamNameQuery>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    json_result(up.file(
        q.name.as_deref().unwrap_or_default(),
        q.path.as_deref().unwrap_or_default(),
    ))
}

async fn files<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<UpstreamNameQuery>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let files = up
        .compare(
            q.name.as_deref().unwrap_or_default(),
            q.path.as_deref().unwrap_or_default(),
        )
        .map_err(http)?;
    Ok(Json(json!({ "files": files })))
}

/// `GET …/upstream/diff?name=&from=&to=`：两个版本之间差了多少（#125，只读、不出网）。
async fn upstream_diff<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Query(q): Query<UpstreamDiffQuery>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let diff = up
        .diff(
            q.name.as_deref().unwrap_or_default(),
            q.from.as_deref(),
            q.to.as_deref(),
        )
        .map_err(http)?;
    Ok(Json(serde_json::to_value(diff).unwrap_or(Value::Null)))
}

async fn copy<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<UpstreamBody>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    json_result(up.adopt(
        &body.name,
        body.path.as_deref().unwrap_or_default(),
        body.to.as_deref(),
        false,
    ))
}

async fn adopt<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<UpstreamBody>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    json_result(up.adopt(
        &body.name,
        body.path.as_deref().unwrap_or_default(),
        body.to.as_deref(),
        true,
    ))
}

/// `GET …/upstream/states`：**逐条**技能的上游状态（列表行挂 chip 的唯一依据）。
async fn states<H: Host>(State(host): State<H>, AxumPath(kind): AxumPath<String>) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    // `{ skills: [...] }`，和别的清单端点一个形状（裸数组会让客户端各处判断两份）。
    let rows = up.states().map_err(http)?;
    Ok(Json(serde_json::json!({ "skills": rows })))
}

/// `POST …/upstream/purge`：删镜像目录（`data/upstream/<name>`），不改订阅表、不动已导入技能。
///
/// 名字先过 `clean_name`（不合法 400）；源不在订阅表里 404 —— 不猜、不当成功。
async fn purge_upstream<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<UpstreamBody>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    let purged = up.purge(&body.name).map_err(http)?;
    Ok(Json(json!({
        "ok": true,
        "name": purged.name,
        "removed": purged.removed,
        "bytes": purged.bytes,
    })))
}

/// `POST …/upstream/preview`：订之前先看货。不写 sources.json、不留镜像。
async fn preview_source<H: Host>(
    State(host): State<H>,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<PreviewBody>,
) -> EndpointResult {
    let up = upstream(&host, &kind)?;
    json_result(up.preview(&body.url, body.branch.as_deref(), body.prefix.as_deref()))
}

// ---------------------------------------------------------------- 声明

/// 端点唯一真相：`/v1/_routes`、`/v1/capabilities`、`docs/plugin-versions.md`
/// 三处都从这里读，`plugin.toml` 里**没有**端点表（规则 11）。
pub fn routes<H>() -> Vec<nous_routes::Route<H>>
where
    H: Host + Clone + Send + Sync + 'static,
{
    vec![
        // 私库本体（19 条）
        nous_routes::Route::new("GET", "/v1/repos/{repo}/status", MODULE, || get(status::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/pending", MODULE, || get(pending::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/pending/diff", MODULE, || get(pending_diff::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/pending/commit", MODULE, || get(pending_commit::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/history", MODULE, || get(history::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/history/diff", MODULE, || get(history_diff::<H>)),
        // #116：扩展回滚（checkout 停在盘上，不发布）。
        nous_routes::Route::new("POST", "/v1/repos/{repo}/rollback", MODULE, || post(rollback::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/commit", MODULE, || post(commit::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/archive", MODULE, || get(archived::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/categories", MODULE, || post(categories::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/archive", MODULE, || post(archive::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/restore", MODULE, || post(restore::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/purge", MODULE, || post(purge::<H>)),
        // #76：变体（只给 skills / extend；其余四值回 400）。
        nous_routes::Route::new("GET", "/v1/repos/{repo}/variants", MODULE, || get(variants::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/variants/bind", MODULE, || post(variant_bind::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/variants/unbind", MODULE, || post(variant_unbind::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/variants/branch", MODULE, || post(variant_branch::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/variants/publish", MODULE, || post(variant_publish::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/variants/prune", MODULE, || post(variant_prune::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/variants/usage", MODULE, || get(variant_usage::<H>)),
        // 上游追踪（#77 / #100 / #101 / #104，#125 版本间 diff，19 条；#105 协议判定 / #106 历史并进 tree 回包）
        nous_routes::Route::new("GET", "/v1/repos/{repo}/sources", MODULE, || get(sources::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/sources", MODULE, || post(write_sources::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream", MODULE, || get(overview::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/refresh", MODULE, || post(refresh::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/pin", MODULE, || post(pin::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/check", MODULE, || post(check::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/sync", MODULE, || post(sync::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/tree", MODULE, || get(tree::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/file", MODULE, || get(file::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/files", MODULE, || get(files::<H>)),
        // #125：版本间 diff（只读镜像 git 对象，不出网）。
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/diff", MODULE, || get(upstream_diff::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/preview", MODULE, || post(preview_source::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/states", MODULE, || get(states::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/copy", MODULE, || post(copy::<H>)),
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/adopt", MODULE, || post(adopt::<H>)),
        // #100：删订阅的内核半边 —— 删镜像不动订阅表；states 把孤儿报成 `orphan`。
        nous_routes::Route::new("POST", "/v1/repos/{repo}/upstream/purge", MODULE, || post(purge_upstream::<H>)),
        // #101：头像（字节流）。订阅表里没有这个 owner 的 GitHub 源 → 404。
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/avatar", MODULE, || get(avatar::<H>)),
        // #104：版本管理三个（pin 是放宽，tags 是只读现查，check 是 ls-remote 一条腿）。
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/{id}/tags", MODULE, || get(tags::<H>)),
        nous_routes::Route::new("GET", "/v1/repos/{repo}/upstream/{id}/check", MODULE, || get(check_latest::<H>)),
    ]
}
