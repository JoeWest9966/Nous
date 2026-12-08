//! 本插件自己的四条端点：`GET/POST /v1/databases`、`PATCH/DELETE /v1/databases/{db}`。
//!
//! Magento 2 那种「模块自带 controller」：handler 住在插件里，插件不认识 `server` 的
//! `AppState`，只声明它需要什么（[`Host`]：清单引擎句柄 + 每库用量），由宿主实现并注入。
//!
//! 口径（本票新增的契约，`wire.md`「库生命周期」）：
//!
//! - **状态码跟着语义走**：参数 / 名字不合法 = 400；库不在 = 404；重名 / 修订号不符 /
//!   库忙 / 非空库没带 `force` = 409；清单 IO / JSON = 500。不在这一层降级。
//! - **幂等**：`POST` 与 `PATCH` 都带 `requestId`；同一个 `requestId` 重放原样返回
//!   （`replay: true`），不产生第二次变更。`PATCH` 的 `version` 与 pin 同口径。
//! - **物理改名走 PATCH 的 `id`**：`displayName` 只改显示名；带 `id` 且不同 = 库迁移
//!   （intent → 目录 rename → 更新清单 → reopen），库忙 409。

use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch as patch_route, post};
use axum::Json;
use nous_routes::{HttpRefusal, Route};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::databases::{row_value, DatabaseUsage, Databases};
use crate::error::DatabasesError;

/// 这个插件在注册表里的模块名（`docs/plugins.md` 的 module 列）。
pub const MODULE: &str = "Data_Databases";

/// 宿主能力：库清单引擎 + 每库用量。**一个方法一个能力**，不多给。
///
/// 引擎句柄由宿主装配（`Databases::open(<data root>)`）；插件不读环境变量、不拼根路径。
/// `database_usage` 的默认实现是「一个会话 / 任务都没有」—— #175 自己没有会话运行时，
/// #176 的 `DatabaseRuntime` 会把真实数字填进来。
pub trait Host {
    fn databases(&self) -> Option<Arc<Mutex<Databases>>>;

    fn database_usage(&self, _db_id: &str) -> DatabaseUsage {
        DatabaseUsage::default()
    }

    /// #180：建库之后把新库接进宿主库表（`databases_map`），让 scoped 路由**立刻**可服务。
    ///
    /// 默认是空实现：只读装配 / 测试 router 没有开库器，那时 scoped 路由按 503 如实报
    /// 「库在清单里但没打开」，不假装空数据。
    fn database_created<'a>(
        &'a self,
        _db_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    /// #180：删库之后把它从宿主库表下线 —— 紧接着打它会 404，而不是继续拿空数据冒充。
    fn database_removed<'a>(
        &'a self,
        _db_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    /// #180：物理改名之后旧 id 下线、新 id 接上（`PATCH` 带 `id` 的那条路）。
    fn database_renamed<'a>(
        &'a self,
        _from: &'a str,
        _to: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

/// `Arc<T>` 也是宿主：路由装进 `Router<Arc<AppState>>` 时不用再写一层转发。
impl<T: Host + ?Sized> Host for Arc<T> {
    fn databases(&self) -> Option<Arc<Mutex<Databases>>> {
        (**self).databases()
    }

    fn database_usage(&self, db_id: &str) -> DatabaseUsage {
        (**self).database_usage(db_id)
    }

    fn database_created<'a>(
        &'a self,
        db_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        (**self).database_created(db_id)
    }

    fn database_removed<'a>(
        &'a self,
        db_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        (**self).database_removed(db_id)
    }

    fn database_renamed<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        (**self).database_renamed(from, to)
    }
}

type EndpointResult = std::result::Result<Json<Value>, HttpRefusal>;
type CreatedResult = std::result::Result<(StatusCode, Json<Value>), HttpRefusal>;

fn engine<H: Host>(host: &H) -> std::result::Result<Arc<Mutex<Databases>>, HttpRefusal> {
    host.databases().ok_or_else(|| {
        HttpRefusal::conflict("数据库清单未装配（宿主没给 databases 根；#176 负责装配）")
    })
}

fn lock(
    engine: &Arc<Mutex<Databases>>,
) -> std::result::Result<MutexGuard<'_, Databases>, HttpRefusal> {
    engine
        .lock()
        .map_err(|_| HttpRefusal::internal("数据库清单锁中毒（前一个写者 panic 了）"))
}

/// `DatabasesError` → HTTP。语义由引擎判，这里只搬状态码。
fn http(error: DatabasesError) -> HttpRefusal {
    match error {
        DatabasesError::InvalidId(message)
        | DatabasesError::InvalidDisplayName(message)
        | DatabasesError::InvalidRequestId(message) => HttpRefusal::bad_request(message),
        DatabasesError::NotFound(message) => HttpRefusal::not_found(message),
        DatabasesError::AlreadyExists(message) => {
            HttpRefusal::conflict(format!("库已存在: {message}"))
        }
        DatabasesError::RequestIdConflict(message) => {
            HttpRefusal::conflict(format!("requestId 冲突: {message}"))
        }
        DatabasesError::VersionMismatch { expected, found } => HttpRefusal::conflict(format!(
            "库清单修订号不符：清单里是 {expected}，请求带 {found}"
        )),
        DatabasesError::Busy(message) => HttpRefusal::conflict(message),
        DatabasesError::NotEmpty {
            id,
            sessions,
            tasks,
        } => HttpRefusal::conflict(format!(
            "库 {id} 非空（会话 {sessions} / 任务 {tasks}）；要删请显式 force"
        )),
        DatabasesError::Io(error) => HttpRefusal::internal(format!("库清单 io: {error}")),
        DatabasesError::Json(message) => HttpRefusal::internal(format!("库清单 json: {message}")),
        DatabasesError::Storage(message) => HttpRefusal::internal(format!("库打开失败: {message}")),
        DatabasesError::SchemaTooNew(message) => HttpRefusal::internal(format!(
            "库 schema 比代码新（拒绝服务，需升级引擎）: {message}"
        )),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// `GET /v1/databases`：列库（id / 显示名 / 会话数 / busy / 大小）。
async fn list<H: Host + Clone + Send + Sync + 'static>(State(host): State<H>) -> EndpointResult {
    let engine = engine(&host)?;
    let guard = lock(&engine)?;
    let rows = guard
        .list()
        .iter()
        .map(|entry| {
            let usage = host.database_usage(&entry.id);
            row_value(entry, &usage, guard.size(&entry.id))
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({ "databases": rows })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateBody {
    #[serde(default)]
    id: Option<String>,
    display_name: String,
    request_id: String,
}

/// `POST /v1/databases`：建库。`id` 缺省由引擎铸；幂等键是 `requestId`。
async fn create<H: Host + Clone + Send + Sync + 'static>(
    State(host): State<H>,
    Json(body): Json<CreateBody>,
) -> CreatedResult {
    let engine = engine(&host)?;
    let outcome = {
        let mut guard = lock(&engine)?;
        guard
            .create(
                body.id.as_deref(),
                &body.display_name,
                &body.request_id,
                now_ms(),
            )
            .map_err(http)?
    };
    // #180：**建库即开即用** —— 清单落盘之后立刻把库接进宿主库表（不要求重启）。
    host.database_created(&outcome.entry.id).await;
    let guard = lock(&engine)?;
    let usage = host.database_usage(&outcome.entry.id);
    let row = row_value(&outcome.entry, &usage, guard.size(&outcome.entry.id));
    let status = if outcome.replay {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        Json(json!({
            "database": row,
            "created": !outcome.replay,
            "replay": outcome.replay,
        })),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchBody {
    version: i64,
    request_id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

/// `PATCH /v1/databases/{db}`：改显示名 / 物理改名（带 `version` + `requestId`）。
async fn patch<H: Host + Clone + Send + Sync + 'static>(
    State(host): State<H>,
    Path(db): Path<String>,
    Json(body): Json<PatchBody>,
) -> EndpointResult {
    let engine = engine(&host)?;
    let usage = host.database_usage(&db);
    let outcome = {
        let mut guard = lock(&engine)?;
        guard
            .patch(
                &db,
                body.display_name.as_deref(),
                body.id.as_deref(),
                body.version,
                &body.request_id,
                usage,
                now_ms(),
            )
            .map_err(http)?
    };
    // #180：物理改名（`id` 变了）之后旧 id 下线、新 id 接上 —— 与建库同一条「不重启」口径。
    if outcome.renamed {
        host.database_renamed(&db, &outcome.entry.id).await;
    }
    let guard = lock(&engine)?;
    let row = row_value(&outcome.entry, &usage, guard.size(&outcome.entry.id));
    Ok(Json(json!({
        "database": row,
        "renamed": outcome.renamed,
        "replay": outcome.replay,
    })))
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RemoveQuery {
    #[serde(default)]
    force: Option<bool>,
}

/// `DELETE /v1/databases/{db}`：删库（空库或 `?force=true`；活会话 / 活任务 409）。
async fn remove<H: Host + Clone + Send + Sync + 'static>(
    State(host): State<H>,
    Path(db): Path<String>,
    Query(query): Query<RemoveQuery>,
) -> EndpointResult {
    let engine = engine(&host)?;
    let usage = host.database_usage(&db);
    let outcome = {
        let mut guard = lock(&engine)?;
        guard
            .remove(&db, usage, query.force.unwrap_or(false))
            .map_err(http)?
    };
    // #180：删库即下线 —— 之后打这个库的 scoped 路由回 404（不拿空数据冒充）。
    host.database_removed(&outcome.id).await;
    Ok(Json(
        json!({ "id": outcome.id, "deleted": outcome.deleted }),
    ))
}

/// 本插件的端点表。路径只写在这里（axum 的 `{db}` 形式），`nous-routes` 折成 `:db`。
pub fn routes<H>() -> Vec<Route<H>>
where
    H: Host + Clone + Send + Sync + 'static,
{
    vec![
        Route::new("GET", "/v1/databases", MODULE, || get(list::<H>)),
        Route::new("POST", "/v1/databases", MODULE, || post(create::<H>)),
        Route::new("PATCH", "/v1/databases/{db}", MODULE, || {
            patch_route(patch::<H>)
        }),
        Route::new("DELETE", "/v1/databases/{db}", MODULE, || {
            delete(remove::<H>)
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 假宿主：一份真引擎（tempdir）+ 可配置用量。
    #[derive(Clone)]
    struct FakeHost {
        databases: Option<Arc<Mutex<Databases>>>,
        usage: DatabaseUsage,
    }

    impl Host for FakeHost {
        fn databases(&self) -> Option<Arc<Mutex<Databases>>> {
            self.databases.clone()
        }

        fn database_usage(&self, _db_id: &str) -> DatabaseUsage {
            self.usage
        }
    }

    fn host(dir: &tempfile::TempDir) -> FakeHost {
        FakeHost {
            databases: Some(Arc::new(Mutex::new(
                Databases::open(dir.path()).expect("open databases"),
            ))),
            usage: DatabaseUsage::default(),
        }
    }

    fn create_body(id: Option<&str>, display: &str, request: &str) -> CreateBody {
        CreateBody {
            id: id.map(str::to_string),
            display_name: display.to_string(),
            request_id: request.to_string(),
        }
    }

    async fn ids(host: FakeHost) -> Vec<String> {
        let body = list(State(host)).await.unwrap().0;
        body["databases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// 注册表里的形状：4 条、路径与模块名都对得上（`:db` 写法由 `nous-routes` 折）。
    #[test]
    fn routes_declare_the_four_database_endpoints_under_this_module() {
        let declared: Vec<String> = routes::<FakeHost>()
            .iter()
            .map(|route| format!("{} [{}]", route.declared(), route.module()))
            .collect();
        assert_eq!(
            declared,
            vec![
                "GET /v1/databases [Data_Databases]",
                "POST /v1/databases [Data_Databases]",
                "PATCH /v1/databases/:db [Data_Databases]",
                "DELETE /v1/databases/:db [Data_Databases]",
            ]
        );
    }

    /// 空根：对账后清单里有一份 `default`，磁盘上也有 `databases/default/`。
    #[tokio::test]
    async fn a_fresh_root_bootstraps_the_default_database() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(ids(host(&dir)).await, vec!["default".to_string()]);
        assert!(dir.path().join("databases/default").is_dir());
    }

    /// 建库 → 列出 → `requestId` 重放不建第二份（回 200 + replay）。
    #[tokio::test]
    async fn create_is_idempotent_by_request_id() {
        let dir = tempfile::tempdir().unwrap();
        let first = create(
            State(host(&dir)),
            Json(create_body(Some("work"), "工作", "create-1")),
        )
        .await
        .unwrap();
        assert_eq!(first.0, StatusCode::CREATED);
        let (_, Json(body)) = first;
        assert_eq!(body["database"]["id"], json!("work"));

        let second = create(
            State(host(&dir)),
            Json(create_body(Some("work"), "工作", "create-1")),
        )
        .await
        .unwrap();
        assert_eq!(second.0, StatusCode::OK);
        let (_, Json(body)) = second;
        assert_eq!(body["replay"], json!(true));

        let mut got = ids(host(&dir)).await;
        got.sort();
        assert_eq!(got, vec!["default".to_string(), "work".to_string()]);
    }

    /// 改显示名：带 version + requestId；重放同 requestId 不改第二次；版本不符 409。
    #[tokio::test]
    async fn patch_display_name_is_versioned_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(&dir);
        create(
            State(host.clone()),
            Json(create_body(Some("work"), "工作", "create-1")),
        )
        .await
        .unwrap();

        let body = PatchBody {
            version: 0,
            request_id: "patch-1".to_string(),
            display_name: Some("工作室".to_string()),
            id: None,
        };
        let first = patch(State(host.clone()), Path("work".to_string()), Json(body))
            .await
            .unwrap()
            .0;
        assert_eq!(first["database"]["displayName"], json!("工作室"));
        assert_eq!(first["database"]["version"], json!(1));

        let replay = PatchBody {
            version: 0,
            request_id: "patch-1".to_string(),
            display_name: Some("工作室".to_string()),
            id: None,
        };
        let second = patch(State(host.clone()), Path("work".to_string()), Json(replay))
            .await
            .unwrap()
            .0;
        assert_eq!(second["replay"], json!(true));
        assert_eq!(second["database"]["version"], json!(1));

        let stale = PatchBody {
            version: 0,
            request_id: "patch-2".to_string(),
            display_name: Some("另一个".to_string()),
            id: None,
        };
        let refusal = patch(State(host), Path("work".to_string()), Json(stale))
            .await
            .unwrap_err();
        assert_eq!(refusal.split().0, 409);
    }

    /// 物理改名：目录跟着搬，回包 `renamed: true`；旧 id 再读 404。
    #[tokio::test]
    async fn patch_can_physically_move_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(&dir);
        create(
            State(host.clone()),
            Json(create_body(Some("work"), "工作", "create-1")),
        )
        .await
        .unwrap();

        let body = PatchBody {
            version: 0,
            request_id: "rename-1".to_string(),
            display_name: None,
            id: Some("team".to_string()),
        };
        let outcome = patch(State(host.clone()), Path("work".to_string()), Json(body))
            .await
            .unwrap()
            .0;
        assert_eq!(outcome["renamed"], json!(true));
        assert_eq!(outcome["database"]["id"], json!("team"));
        assert!(dir.path().join("databases/team").is_dir());
        assert!(!dir.path().join("databases/work").exists());

        let missing = patch(
            State(host),
            Path("work".to_string()),
            Json(PatchBody {
                version: 1,
                request_id: "rename-2".to_string(),
                display_name: Some("x".to_string()),
                id: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(missing.split().0, 404);
    }

    /// 路径穿越 / 大写 id → 400（负向哨兵）。
    #[tokio::test]
    async fn bad_ids_are_rejected_before_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(&dir);
        for bad in ["../evil", "a/b", "Work"] {
            let refusal = create(
                State(host.clone()),
                Json(create_body(Some(bad), "坏", "bad-1")),
            )
            .await
            .unwrap_err();
            assert_eq!(refusal.split().0, 400, "{bad:?} 不该过");
            assert!(!dir.path().join("databases").join(bad).exists());
        }
    }

    /// 删库：非空库不带 force → 409；带 force → 200；库忙 → 409（force 也不放行）。
    #[tokio::test]
    async fn delete_requires_empty_or_force_and_refuses_a_busy_database() {
        let dir = tempfile::tempdir().unwrap();
        let plain = host(&dir);
        create(
            State(plain.clone()),
            Json(create_body(Some("work"), "工作", "create-1")),
        )
        .await
        .unwrap();

        let usage = DatabaseUsage {
            sessions: 2,
            tasks: 0,
            live_sessions: 0,
            live_tasks: 0,
        };
        let occupied = FakeHost {
            databases: plain.databases.clone(),
            usage,
        };
        let not_empty = remove(
            State(occupied),
            Path("work".to_string()),
            Query(RemoveQuery { force: None }),
        )
        .await
        .unwrap_err();
        assert_eq!(not_empty.split().0, 409);
        assert!(dir.path().join("databases/work").is_dir());

        let forced = FakeHost {
            databases: plain.databases.clone(),
            usage,
        };
        let deleted = remove(
            State(forced),
            Path("work".to_string()),
            Query(RemoveQuery { force: Some(true) }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(deleted["deleted"], json!(true));
        assert!(!dir.path().join("databases/work").exists());

        let busy = FakeHost {
            databases: plain.databases.clone(),
            usage: DatabaseUsage {
                live_sessions: 1,
                ..DatabaseUsage::default()
            },
        };
        create(
            State(plain),
            Json(create_body(Some("live"), "活", "create-2")),
        )
        .await
        .unwrap();
        let refusal = remove(
            State(busy),
            Path("live".to_string()),
            Query(RemoveQuery { force: Some(true) }),
        )
        .await
        .unwrap_err();
        assert_eq!(refusal.split().0, 409);
    }
}
