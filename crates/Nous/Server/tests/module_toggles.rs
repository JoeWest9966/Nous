//! #95 模块运行时启停：真 Router + 假数据源，打 HTTP 端点与三处自省视图。
//!
//! 判据一律打命中行：关掉 `Element_Core` 后，它的端点在 `_routes` / `capabilities` /
//! `openapi.json` 三处必须同时消失，curl 那一条得到 `module_disabled` 404（不是 axum 空 404）。
//! `requestId` 重放回第一次的回执，version 不重复涨。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use nous_server::{router, AppState};
use serde_json::{json, Value};
use tower::ServiceExt;

fn app() -> Router {
    router(AppState::with_source(common::FakeSource::two_sessions()))
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(serde_json::to_vec(&value).unwrap()),
            None => Body::empty(),
        })
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, body)
}

fn endpoint_in(view: &Value, path: &str) -> bool {
    // `_routes` 的 route 是对象（比 `path` 字段）；`capabilities` 的 endpoints 是
    // "GET /v1/elements" 这样的 `方法 路径` 串 —— 两种形状都得认，别只比裸路径。
    view["routes"]
        .as_array()
        .is_some_and(|routes| routes.iter().any(|route| route["path"] == path))
        || view["modules"]
            .as_array()
            .is_some_and(|modules| modules.iter().any(|module| {
                module["endpoints"]
                    .as_array()
                    .is_some_and(|endpoints| {
                        endpoints.iter().any(|e| {
                            e.as_str().is_some_and(|e| {
                                e == path || e.ends_with(&format!(" {path}"))
                            })
                        })
                    })
            }))
}

#[tokio::test]
async fn disabling_a_module_hides_its_endpoints_everywhere_and_returns_module_disabled() {
    let app = app();

    // 起点：Element_Core 的端点在三处都看得到。
    let (_, routes) = call(&app, "GET", "/v1/_routes", None).await;
    assert!(endpoint_in(&routes, "/v1/elements"), "{routes}");
    let (_, caps_before) = call(&app, "GET", "/v1/capabilities", None).await;
    assert!(endpoint_in(&caps_before, "/v1/elements"));
    let element = caps_before["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["name"] == json!("Element_Core"))
        .unwrap()
        .clone();
    assert_eq!(element["enabledSource"], json!("manifest"));
    let (_, openapi_before) = call(&app, "GET", "/v1/openapi.json", None).await;
    assert!(openapi_before["paths"].get("/v1/elements").is_some());

    // 关掉：回包字段齐全，requestId 是幂等锚。
    let (status, first) = call(
        &app,
        "POST",
        "/v1/modules/Element_Core/enabled",
        Some(json!({ "enabled": false, "requestId": "off-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["name"], json!("Element_Core"));
    assert_eq!(first["enabled"], json!(false));
    assert_eq!(first["changed"], json!(true));
    assert_eq!(first["version"], json!(1));
    assert_eq!(first["requestId"], json!("off-1"));
    assert!(first["appliedAt"].is_string());
    assert_eq!(first["routes"]["total"].as_u64().unwrap() > 0, true);
    assert_eq!(first["routes"]["enabled"], json!(0), "{first}");

    // 重放同锚：逐字一致，连 appliedAt 与 routes 都不重算。
    let (status, replay) = call(
        &app,
        "POST",
        "/v1/modules/Element_Core/enabled",
        Some(json!({ "enabled": true, "requestId": "off-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay, first, "重放回第一次回执");

    // 三处视图一起少掉它的端点，enabledSource 如实变 override。
    let (_, routes_after) = call(&app, "GET", "/v1/_routes", None).await;
    assert!(!endpoint_in(&routes_after, "/v1/elements"), "{routes_after}");
    let (_, caps_after) = call(&app, "GET", "/v1/capabilities", None).await;
    assert!(!endpoint_in(&caps_after, "/v1/elements"));
    let element_after = caps_after["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["name"] == json!("Element_Core"))
        .unwrap();
    assert_eq!(element_after["enabled"], json!(false));
    assert_eq!(element_after["enabledSource"], json!("override"));
    let (_, openapi_after) = call(&app, "GET", "/v1/openapi.json", None).await;
    assert!(openapi_after["paths"].get("/v1/elements").is_none());

    // 真 404 且带可区分的错误体。
    let (status, disabled) = call(&app, "GET", "/v1/elements", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(disabled["error"], json!("module_disabled"));
    assert_eq!(disabled["module"], json!("Element_Core"));

    // 未知路径仍是 axum 空 404（没有我们这个 JSON 体）。
    let (status, unknown) = call(&app, "GET", "/v1/definitely-not-a-route", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_ne!(unknown["error"], json!("module_disabled"));
}

#[tokio::test]
async fn toggles_survive_the_with_chain_and_land_on_disk() {
    // 回归：run() 里 with_module_toggles 之后还有一串 with_models / with_presets /
    // with_triggers / with_stats —— 任何一个把 module_toggles 重置成 default，
    // 落盘路径就没了：内存好使、盘永远不写、重启即丢（2026-11-28 真机抓到）。
    let dir = std::env::temp_dir().join(format!(
        "nous-toggle-chain-{}-{:?}", std::process::id(), std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let toggles = nous_device::toggles::ModuleToggles::open(Some(&dir)).unwrap();
    let base = AppState::with_source(common::FakeSource::two_sessions());
    let state = base
        .with_module_toggles(toggles)
        .with_models(nous_server::runtime::faux_catalog());
    let app = router(state);
    let (status, body) = call(
        &app,
        "POST",
        "/v1/modules/Element_Core/enabled",
        Some(json!({ "enabled": false, "requestId": "chain-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = std::fs::read_to_string(dir.join("module-toggles.toml")).unwrap();
    assert!(text.contains("\"Element_Core\" = false"), "落盘必须在 with_* 链之后仍然连着：{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unknown_module_required_module_and_missing_request_id() {
    let app = app();

    let (status, body) = call(
        &app,
        "POST",
        "/v1/modules/No_Such_Module/enabled",
        Some(json!({ "enabled": false, "requestId": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].as_str().unwrap().contains("unknown_module"));

    // Device 自己 required：关了就没有自省。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/modules/Device/enabled",
        Some(json!({ "enabled": false, "requestId": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"].as_str().unwrap().contains("module_required"));

    let (status, body) = call(
        &app,
        "POST",
        "/v1/modules/Element_Core/enabled",
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 未知字段透传：serde 不 deny_unknown_fields，带额外字段照旧生效。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/modules/Element_Core/enabled",
        Some(json!({ "enabled": false, "requestId": "extra-1", "futureField": { "x": 1 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["requestId"], json!("extra-1"));
}
