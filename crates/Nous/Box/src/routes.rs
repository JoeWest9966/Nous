//! `Box` 插件自己的端点：`/v1/boxes*` 七条（工作空间）。
//!
//! handler 住在插件里（Magento 2 那种「模块自带 controller」）。插件不认识
//! `server` 的 `AppState`，只声明它需要什么（[`Host`]：一份盒子库 + 一个时钟），
//! 由宿主实现并注入。
//!
//! ## 七条
//!
//! | 方法 | 路径 | 干什么 |
//! |---|---|---|
//! | GET | `/v1/boxes` | 整棵树 + 每个叶子的权重（Treemap 的原料） |
//! | GET | `/v1/boxes/{id}` | 一个盒子连同它下面整棵子树 |
//! | POST | `/v1/boxes` | 建盒子（`parent` 任意一级，或不给 = 新根） |
//! | PATCH | `/v1/boxes/{id}` | 改名 / 改说明 / 搬家（成环 = 400） |
//! | DELETE | `/v1/boxes/{id}` | 删盒子（子树与段级联） |
//! | PUT | `/v1/boxes/{id}/sections/{name}` | 写一段资料（没有就建、有就覆盖） |
//! | DELETE | `/v1/boxes/{id}/sections/{name}` | 删一段 |
//!
//! ## 时间从哪来
//!
//! `createdAt` / `updatedAt` 是宿主注入的时钟（[`Host::now_ms`]），本插件不读墙钟
//! （`kernel` 层零时钟那条的同一精神：能传就传，才能穷举测）。
//!
//! ## 错误形状只有一种
//!
//! 所有失败是 `{error}` + 语义状态码：请求不合法 400、找不到 404、库没装配 409、
//! 库自己坏了 500。路径里的 `:id` 用字符串接再自己 parse，别让 axum 的 `Path<u64>`
//! 吐一段纯文本。

use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::{Path, State};
use axum::routing::{delete, get, patch, post, put};
use axum::Json;
use nous_routes::HttpRefusal;
use serde_json::{json, Value};

use crate::spec::{BoxNode, EditBox, NewBox, Refusal, SectionWrite, Snapshot};
use crate::store::{BoxStore, StoreError};

/// 这个插件在注册表里的模块名（`docs/plugins.md` 的 module 列）。
pub const MODULE: &str = "Box";

/// 宿主能力：一个方法一个能力。
///
/// 今天只有一件事：盒子库在哪。`None` = 没装配（端点回 409 + 一句人话，不假装成功）。
pub trait Host {
    /// 盒子库。进程内共享一份（`BoxStore::shared`），端点各拿一个守卫。
    fn boxes(&self) -> Option<&Arc<Mutex<BoxStore>>>;

    /// epoch 毫秒。宿主给时钟，插件不读墙钟。
    fn now_ms(&self) -> i64;
}

/// `Arc<T>` 也是宿主：路由装进 `Router<Arc<AppState>>` 时不用再写一层转发。
impl<T: Host + ?Sized> Host for Arc<T> {
    fn boxes(&self) -> Option<&Arc<Mutex<BoxStore>>> {
        (**self).boxes()
    }

    fn now_ms(&self) -> i64 {
        (**self).now_ms()
    }
}

/// 七条端点。顺序即注册顺序，`_routes` / capabilities / openapi 三处自动跟上。
pub fn routes<H>() -> Vec<nous_routes::Route<H>>
where
    H: Host + Clone + Send + Sync + 'static,
{
    vec![
        nous_routes::Route::new("GET", "/v1/boxes", MODULE, || get(list::<H>)),
        nous_routes::Route::new("GET", "/v1/boxes/{id}", MODULE, || get(subtree::<H>)),
        nous_routes::Route::new("POST", "/v1/boxes", MODULE, || post(create::<H>)),
        nous_routes::Route::new("PATCH", "/v1/boxes/{id}", MODULE, || patch(edit::<H>)),
        nous_routes::Route::new("DELETE", "/v1/boxes/{id}", MODULE, || delete(remove::<H>)),
        nous_routes::Route::new("PUT", "/v1/boxes/{id}/sections/{name}", MODULE, || {
            put(write_section::<H>)
        }),
        nous_routes::Route::new("DELETE", "/v1/boxes/{id}/sections/{name}", MODULE, || {
            delete(remove_section::<H>)
        }),
    ]
}

// ── 库与错误 ────────────────────────────────────────────────────────

/// 库没装配：诚实 409（和「树里没有」的 404 是两件事）。
fn store<H: Host>(host: &H) -> std::result::Result<MutexGuard<'_, BoxStore>, HttpRefusal> {
    host.boxes()
        .ok_or_else(|| {
            HttpRefusal::conflict("工作空间库未装配（NOUS_PLUGINS_DB 指向的库打不开？）")
        })?
        .lock()
        .map_err(|_| HttpRefusal::internal("工作空间库的锁被别的请求弄坏了（poisoned）"))
}

/// 存储错误 → HTTP：业务拒绝按语义给码，SQLite 自己的失败是 500。
fn http(error: StoreError) -> HttpRefusal {
    match error {
        StoreError::Refused(refusal) => refusal_http(&refusal),
        StoreError::SchemaTooNew { found, supported } => HttpRefusal::conflict(format!(
            "工作空间库版本 {found} 比代码支持的 {supported} 新（升级引擎，或先从备份恢复）"
        )),
        other => HttpRefusal::internal(format!("工作空间库：{other}")),
    }
}

fn refusal_http(refusal: &Refusal) -> HttpRefusal {
    HttpRefusal::new(refusal.status(), json!({ "error": refusal.message() }))
}

fn parse_id(raw: &str) -> std::result::Result<u64, HttpRefusal> {
    raw.parse::<u64>()
        .map_err(|_| HttpRefusal::bad_request(format!("盒子 id 必须是数字：{raw}")))
}

// ── 回包 ────────────────────────────────────────────────────────────

/// 一段资料的 JSON 形状（与 `Section` 的 wire 形状同一份字段）。
fn section_json(section: &crate::spec::Section) -> Value {
    json!({
        "boxId": section.box_id,
        "name": section.name,
        "kind": section.kind,
        "body": section.body,
        "updatedAt": section.updated_at,
    })
}

/// 一个盒子的 JSON：`BoxNode` 的字段 + 它自己的段（`children` 不嵌套，客户端按 `parent` 自己拼树）。
fn box_json(node: &BoxNode, snapshot: &Snapshot) -> Value {
    let mut value = serde_json::to_value(node).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "sections".to_string(),
            Value::Array(
                snapshot
                    .sections_of(node.id)
                    .iter()
                    .map(|s| section_json(s))
                    .collect(),
            ),
        );
        object.insert("depth".to_string(), json!(snapshot.depth_of(node.id)));
    }
    value
}

/// 整棵树的 JSON：盒子按 id、段按名字；`leaves` 是 Treemap 的原料 `(id, 路径, 权重)`。
///
/// 公开是因为 `nous-app --boxes` 和这个端点必须是**同一份序列化**（判据比 stdout 原文，
/// 不是比解析后的值）：CLI 另写一份 JSON 的话，字段顺序、键名、缩进任何一处都能悄悄分叉。
pub fn snapshot_value(snapshot: &Snapshot) -> Value {
    json!({
        "boxes": snapshot.boxes.iter().map(|node| box_json(node, snapshot)).collect::<Vec<_>>(),
        "leaves": snapshot
            .leaves_with_weights()
            .iter()
            .map(|(id, path, weight)| json!({ "id": id, "path": path, "weight": weight }))
            .collect::<Vec<_>>(),
        "count": snapshot.boxes.len(),
    })
}

// ── 七条 handler ────────────────────────────────────────────────────

async fn list<H: Host>(State(host): State<H>) -> std::result::Result<Json<Value>, HttpRefusal> {
    let store = store(&host)?;
    let snapshot = store.snapshot().map_err(http)?;
    Ok(Json(snapshot_value(&snapshot)))
}

async fn subtree<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, HttpRefusal> {
    let id = parse_id(&id)?;
    let store = store(&host)?;
    let snapshot = store.subtree(id).map_err(http)?;
    Ok(Json(snapshot_value(&snapshot)))
}

async fn create<H: Host>(
    State(host): State<H>,
    Json(new): Json<NewBox>,
) -> std::result::Result<Json<Value>, HttpRefusal> {
    let store = store(&host)?;
    let node = store.create(new, host.now_ms()).map_err(http)?;
    let snapshot = store.snapshot().map_err(http)?;
    Ok(Json(json!({ "box": box_json(&node, &snapshot) })))
}

async fn edit<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
    Json(edit): Json<EditBox>,
) -> std::result::Result<Json<Value>, HttpRefusal> {
    let id = parse_id(&id)?;
    let store = store(&host)?;
    let node = store.edit(id, edit, host.now_ms()).map_err(http)?;
    let snapshot = store.snapshot().map_err(http)?;
    Ok(Json(json!({ "box": box_json(&node, &snapshot) })))
}

async fn remove<H: Host>(
    State(host): State<H>,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, HttpRefusal> {
    let id = parse_id(&id)?;
    let store = store(&host)?;
    store.delete(id).map_err(http)?;
    Ok(Json(json!({ "status": "deleted", "id": id })))
}

async fn write_section<H: Host>(
    State(host): State<H>,
    Path((id, name)): Path<(String, String)>,
    Json(write): Json<SectionWrite>,
) -> std::result::Result<Json<Value>, HttpRefusal> {
    let id = parse_id(&id)?;
    let store = store(&host)?;
    let section = store
        .write_section(id, &name, write, host.now_ms())
        .map_err(http)?;
    Ok(Json(json!({ "section": section_json(&section) })))
}

async fn remove_section<H: Host>(
    State(host): State<H>,
    Path((id, name)): Path<(String, String)>,
) -> std::result::Result<Json<Value>, HttpRefusal> {
    let id = parse_id(&id)?;
    let store = store(&host)?;
    store.delete_section(id, &name).map_err(http)?;
    Ok(Json(
        json!({ "status": "deleted", "boxId": id, "name": name }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    /// 一个只有内存库的宿主：时钟固定，判据才能断言时间。
    /// `Clone` 是 `routes()` 的约束（路由表装进 Router 时状态要能克隆）。
    #[derive(Clone)]
    struct FakeHost {
        store: Option<Arc<Mutex<BoxStore>>>,
    }

    impl Host for FakeHost {
        fn boxes(&self) -> Option<&Arc<Mutex<BoxStore>>> {
            self.store.as_ref()
        }

        fn now_ms(&self) -> i64 {
            7
        }
    }

    /// 声明就是注册：七条，路径是 axum 写法。
    #[test]
    fn seven_routes_are_declared() {
        let declared: Vec<String> = routes::<FakeHost>()
            .iter()
            .map(|route| route.declared())
            .collect();
        assert_eq!(
            declared,
            vec![
                "GET /v1/boxes",
                "GET /v1/boxes/:id",
                "POST /v1/boxes",
                "PATCH /v1/boxes/:id",
                "DELETE /v1/boxes/:id",
                "PUT /v1/boxes/:id/sections/:name",
                "DELETE /v1/boxes/:id/sections/:name",
            ]
        );
    }

    /// 没装配 = 409 + 点名环境变量（不是空 200，也不是 404）。
    #[test]
    fn an_unassembled_store_is_a_409_that_names_the_env_var() {
        let host = FakeHost { store: None };
        let (status, body) = store(&host).unwrap_err().split();
        assert_eq!(status, StatusCode::CONFLICT.as_u16());
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("工作空间库未装配"), "{message}");
        assert!(message.contains("NOUS_PLUGINS_DB"), "{message}");
    }

    /// 业务拒绝按语义给码：找不到 404、成环 400。
    #[test]
    fn refusals_keep_their_semantics() {
        assert_eq!(refusal_http(&Refusal::NotFound).split().0, 404);
        assert_eq!(refusal_http(&Refusal::Cycle).split().0, 400);
        assert_eq!(refusal_http(&Refusal::DuplicateSection).split().0, 400);
        assert_eq!(refusal_http(&Refusal::EmptyName).split().0, 400);
    }

    /// 非数字 id 是 400，不是 404，也不是 axum 的纯文本。
    #[test]
    fn a_non_numeric_id_is_a_400() {
        let (status, body) = parse_id("abc").unwrap_err().split();
        assert_eq!(status, 400);
        assert_eq!(body, json!({ "error": "盒子 id 必须是数字：abc" }));
    }

    /// 回包形状：盒子带 sections / depth，leaves 的权重 = 段数。
    #[test]
    fn snapshot_value_carries_sections_depth_and_leaves() {
        let store = BoxStore::open_in_memory().unwrap();
        let root = store
            .create(
                NewBox {
                    parent: None,
                    name: "根".into(),
                    description: String::new(),
                },
                1,
            )
            .unwrap();
        let child = store
            .create(
                NewBox {
                    parent: Some(root.id),
                    name: "子".into(),
                    description: String::new(),
                },
                2,
            )
            .unwrap();
        store
            .write_section(
                child.id,
                "笔记",
                SectionWrite {
                    body: Some("x".into()),
                    ..Default::default()
                },
                3,
            )
            .unwrap();
        let value = snapshot_value(&store.snapshot().unwrap());
        assert_eq!(value["count"], json!(2));
        assert_eq!(value["boxes"][1]["depth"], json!(2));
        assert_eq!(value["boxes"][1]["sections"][0]["name"], json!("笔记"));
        assert_eq!(
            value["leaves"],
            json!([{ "id": child.id, "path": "根 / 子", "weight": 1 }])
        );
    }
}
