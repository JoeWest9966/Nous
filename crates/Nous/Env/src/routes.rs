//! 本插件自己的端点：`GET /v1/fs/dirs`（#68 本机 / #78 远端）。
//!
//! Magento 2 那种「模块自带 controller」：handler 住在插件里，插件不认识 `server` 的
//! `AppState`，只声明它需要什么（[`Host`]：一条远端浏览命令），由宿主实现并注入。
//!
//! ## 为什么远端是宿主能力
//!
//! `nous-env-ssh` 的 `requires` 里就有 `nous-env`（它要实现这里的 `ExecutionEnv`），
//! 所以本 crate 直接调它会成环。远端那条分支只能反过来由宿主注入 —— 这也是它本来就
//! 该有的方向：本 crate 是契约层，不知道有几个实现，更不知道远端用什么连。
//!
//! ## 搬家前后一字未改的几条
//!
//! - **路径规则只在这里**：缺省起点取 `NOUS_START_DIRS` 第一段（[`crate::start_dir`]），
//!   `~` 一律 400，符号链接不算目录，点开头默认跳过。
//! - **状态码跟着语义走**：相对路径 400、不存在 404、没权限 403、不是目录 400、
//!   连不上远端 502、编目里没有这台机器 404。**绝不静默退回本机目录。**
//! - **回包形状**：`{path, dirs:[{name, path, hidden}], truncated}`，最多 500 条。

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::routing::get;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use nous_routes::HttpRefusal;

use crate::dirs::{is_local_machine, list_subdirs, BrowseDirs, BrowseError};

/// 这个插件在注册表里的模块名（`docs/plugins.md` 的 module 列）。
pub const MODULE: &str = "env";

/// 目录浏览上限。超出的项不计入 `dirs`，只把 `truncated` 翻成 true。
pub const FS_DIRS_LIMIT: usize = 500;

/// 宿主能力：远端目录浏览。**一个方法一个能力**。
///
/// 只有 `?machine=` 指向**别的机器**时才被调用；本机名 / 省略 / 空串一律走本地分支，
/// 宿主不会看到这些请求。远端实现的 `requires` 里有本 crate，所以只能由宿主注入。
#[async_trait]
pub trait Host: Send + Sync {
    async fn remote_subdirs(
        &self,
        machine: &str,
        path: &str,
        include_hidden: bool,
        limit: usize,
    ) -> Result<BrowseDirs, HttpRefusal>;

    /// #172：这台 Nous 能提供的执行环境（本机 / SSH / Gondolin）。
    /// 默认空表 —— 注入本方法之前的老 impl 不因新端点编译不过。
    fn environment_catalog(&self) -> Value {
        json!({"items": [], "diagnostics": []})
    }

    /// #172：只读探测一个环境。默认说「这个宿主没接探测」，不伪造可用。
    async fn probe_environment(
        &self,
        _kind: &str,
        _machine: Option<&str>,
    ) -> Result<Value, HttpRefusal> {
        Err(HttpRefusal::new(
            501,
            json!({"error": "this host does not implement environment probing"}),
        ))
    }
}

/// `Arc<T>` 也是宿主：路由装进 `Router<Arc<AppState>>` 时不用再写一层转发。
#[async_trait]
impl<T: Host + ?Sized> Host for Arc<T> {
    async fn remote_subdirs(
        &self,
        machine: &str,
        path: &str,
        include_hidden: bool,
        limit: usize,
    ) -> Result<BrowseDirs, HttpRefusal> {
        (**self)
            .remote_subdirs(machine, path, include_hidden, limit)
            .await
    }

    fn environment_catalog(&self) -> Value {
        (**self).environment_catalog()
    }

    async fn probe_environment(
        &self,
        kind: &str,
        machine: Option<&str>,
    ) -> Result<Value, HttpRefusal> {
        (**self).probe_environment(kind, machine).await
    }
}

impl From<BrowseError> for HttpRefusal {
    /// 本地分支的五种失败。文案与搬家前 `server::routes::fs_dirs_error` 逐字一致。
    fn from(error: BrowseError) -> Self {
        let refused = |status: u16, message: &str| {
            Self::new(status, serde_json::json!({ "error": message }))
        };
        match error {
            BrowseError::RelativePath => refused(400, "path 必须是绝对路径"),
            BrowseError::NotFound => refused(404, "目录不存在"),
            BrowseError::PermissionDenied => refused(403, "没有权限读这个目录"),
            BrowseError::NotDirectory => refused(400, "path 不是目录"),
            BrowseError::Other => refused(500, "目录读不出来"),
        }
    }
}

type EndpointResult = std::result::Result<Json<Value>, HttpRefusal>;

/// 本插件的端点表。
pub fn routes<H>() -> Vec<nous_routes::Route<H>>
where
    H: Host + Clone + Send + Sync + 'static,
{
    vec![
        nous_routes::Route::new("GET", "/v1/fs/dirs", MODULE, || get(browse::<H>)),
        // #172：执行环境目录与只读探测。两个端点都归 `env`（执行环境契约层）：
        // 它不知道机器怎么连，也不知道 Gondolin 怎么起 —— 宿主注入。
        nous_routes::Route::new(
            "GET",
            "/v1/environments",
            MODULE,
            || get(environments::<H>),
        ),
        nous_routes::Route::new(
            "POST",
            "/v1/environments/probe",
            MODULE,
            || axum::routing::post(probe::<H>),
        ),
    ]
}

/// `GET /v1/fs/dirs` 的查询参数。未知字段由 axum 忽略，协议保持哑的。
#[derive(Debug, Deserialize)]
pub struct FsDirsQuery {
    pub path: Option<String>,
    pub machine: Option<String>,
    pub hidden: Option<String>,
}

/// `GET /v1/fs/dirs`：只读列子目录。
///
/// 显式远端 `machine` 走宿主能力；编目里没有 → 404，连不上 → 502，
/// **绝不静默退回本机**。
async fn browse<H>(State(host): State<H>, Query(query): Query<FsDirsQuery>) -> EndpointResult
where
    H: Host + Clone + Send + Sync + 'static,
{
    let hidden = query.hidden.as_deref() == Some("1");
    if let Some(machine) = query.machine.as_deref().filter(|name| !name.is_empty()) {
        if !is_local_machine(Some(machine)) {
            let result = host
                .remote_subdirs(
                    machine,
                    query.path.as_deref().unwrap_or(""),
                    hidden,
                    FS_DIRS_LIMIT,
                )
                .await?;
            return Ok(Json(serde_json::to_value(result).unwrap_or(Value::Null)));
        }
    }
    let result = list_subdirs(query.path.as_deref().unwrap_or(""), hidden, FS_DIRS_LIMIT)?;
    Ok(Json(serde_json::to_value(result).unwrap_or(Value::Null)))
}

/// `GET /v1/environments`：本机 / SSH / Gondolin 的目录。
///
/// 只列「这台 Nous 知道的」：不跨服务器、不集中管理别的 Nous。未知字段原样透传。
async fn environments<H>(State(host): State<H>) -> EndpointResult
where
    H: Host + Clone + Send + Sync + 'static,
{
    Ok(Json(host.environment_catalog()))
}

/// `POST /v1/environments/probe` 的请求体。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeBody {
    pub kind: String,
    pub machine: Option<String>,
}

/// `POST /v1/environments/probe`：**只读**探测。不装包、不启动持久 VM、不改配置。
async fn probe<H>(
    State(host): State<H>,
    Json(body): Json<ProbeBody>,
) -> EndpointResult
where
    H: Host + Clone + Send + Sync + 'static,
{
    let kind = body.kind.trim();
    if !matches!(kind, "local" | "ssh" | "gondolin") {
        return Err(HttpRefusal::new(
            400,
            json!({"error": "kind 只认 local / ssh / gondolin"}),
        ));
    }
    let machine = body
        .machine
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if kind == "ssh" && machine.is_none() {
        return Err(HttpRefusal::new(
            400,
            json!({"error": "ssh 探测必须给 machine"}),
        ));
    }
    if kind == "local" && machine.is_some() {
        return Err(HttpRefusal::new(
            400,
            json!({"error": "local 探测不接受 machine"}),
        ));
    }
    Ok(Json(host.probe_environment(kind, machine).await?))
}

#[cfg(test)]
mod environment_tests {
    use super::*;

    /// 只实现环境两件事；远端浏览不该被这两个判据碰到。
    #[derive(Clone)]
    struct FakeHost;

    #[async_trait]
    impl Host for FakeHost {
        async fn remote_subdirs(
            &self,
            _: &str,
            _: &str,
            _: bool,
            _: usize,
        ) -> Result<BrowseDirs, HttpRefusal> {
            panic!("环境端点不该调远端目录浏览")
        }

        fn environment_catalog(&self) -> Value {
            json!({
                "items": [
                    {"id": "local", "kind": "local", "machine": null,
                     "status": "available", "reasons": []},
                    {"id": "gondolin:build", "kind": "gondolin", "machine": "build",
                     "status": "unavailable",
                     "reasons": [{"code": "gondolin_bridge_unwired", "message": "x"}]}
                ],
                "diagnostics": []
            })
        }

        async fn probe_environment(
            &self,
            kind: &str,
            machine: Option<&str>,
        ) -> Result<Value, HttpRefusal> {
            Ok(json!({
                "kind": kind,
                "machine": machine,
                "status": "unknown",
                "checks": [],
                "reasons": [],
                "probedAt": 1
            }))
        }
    }

    #[tokio::test]
    async fn catalog_and_probe_pass_through_without_faking_availability() {
        let catalog = environments(State(FakeHost)).await.unwrap().0;
        assert_eq!(catalog["items"][0]["status"], json!("available"));
        assert_eq!(catalog["items"][1]["status"], json!("unavailable"));
        assert_eq!(
            catalog["items"][1]["reasons"][0]["code"],
            json!("gondolin_bridge_unwired")
        );

        let probed = probe(
            State(FakeHost),
            Json(ProbeBody { kind: "ssh".into(), machine: Some("build".into()) }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(probed["kind"], json!("ssh"));
        assert_eq!(probed["machine"], json!("build"));
        assert_eq!(probed["status"], json!("unknown"), "probe 不会替宿主改成 available");
    }

    #[tokio::test]
    async fn invalid_probe_requests_are_400_before_the_host_is_asked() {
        for body in [
            ProbeBody { kind: "docker".into(), machine: None },
            ProbeBody { kind: "ssh".into(), machine: None },
            ProbeBody { kind: "local".into(), machine: Some("build".into()) },
        ] {
            let refused = probe(State(FakeHost), Json(body)).await.err().unwrap();
            assert_eq!(refused.status, 400);
        }
    }
}
