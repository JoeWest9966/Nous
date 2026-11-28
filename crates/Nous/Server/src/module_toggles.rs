//! 启动期建好的 (method, path) → module 表 + 请求期拦截 middleware。
//!
//! **不重建 router**：`router()` 照常把每条插件声明 mount 一次；这里另外从同一份
//! `plugins::declarations()` 折出一张只读查找表，请求进来时只查覆盖集。关掉的模块回
//! `404 {"error":"module_disabled","module":"<name>"}` —— 这个错误体跟 axum 自己的空
//! 404（没有 JSON body）能区分开，客户端据此显示「模块已关闭」而不是「端点不存在」。
//!
//! 已在跑的 SSE 不硬断：middleware 只看新请求，旧连接自然收尾（L2 的边界）。

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::app::AppState;

/// 启动期一次折出的查找表：key 是 `(大写 method, wire 写法 path)`。
#[derive(Debug, Clone, Default)]
pub struct RouteOwners {
    owners: HashMap<(String, String), String>,
}

impl RouteOwners {
    pub fn from_declarations(declarations: &[nous_routes::Declaration]) -> Self {
        let owners = declarations
            .iter()
            .map(|route| {
                (
                    (route.method.to_ascii_uppercase(), route.path.clone()),
                    route.module.to_string(),
                )
            })
            .collect();
        Self { owners }
    }

    pub fn owner(&self, method: &Method, path: &str) -> Option<&str> {
        let method = method.as_str().to_ascii_uppercase();
        if let Some(owner) = self.owners.get(&(method.clone(), path.to_string())) {
            return Some(owner.as_str());
        }
        // 带参数的路由：启动表里存的是 `:id` 模板，请求路径里是真实值。
        // 逐段比，模板段以 `:` 开头就认任意一段（不在这里引入第二套路由匹配器）。
        let actual: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        self.owners.iter().find_map(|((m, template), owner)| {
            if m != &method {
                return None;
            }
            let parts: Vec<&str> = template.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() != actual.len() {
                return None;
            }
            parts.iter().zip(actual.iter()).all(|(pattern, value)| {
                pattern.starts_with(':') || pattern == value
            }).then_some(owner.as_str())
        })
    }

    pub fn len(&self) -> usize {
        self.owners.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }
}

/// 请求期中间件：只认匹配上的路由，未知路径照旧 404（不带我们这个 JSON 体）。
pub async fn reject_disabled_modules(
    State(state): State<Arc<AppState>>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let owners = state.route_owners();
    if let Some(owner) = owners.owner(&method, &path) {
        if !nous_device::routes::line_enabled(
            &crate::meta::manifest_lines(),
            owner,
            &state.module_toggles().overridden(),
        ) {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "module_disabled", "module": owner })),
            )
                .into_response();
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_table_is_built_from_a_method_path_pair() {
        let declarations = vec![nous_routes::Declaration {
            method: "GET",
            path: "/v1/models".into(),
            module: "Device",
        }];
        let owners = RouteOwners::from_declarations(&declarations);
        assert_eq!(owners.len(), 1);
        assert_eq!(owners.owner(&Method::GET, "/v1/models"), Some("Device"));
        assert_eq!(owners.owner(&Method::POST, "/v1/models"), None);

        let with_param = vec![nous_routes::Declaration {
            method: "GET",
            path: "/v1/stats/conversation/:id".into(),
            module: "Data_DataManager",
        }];
        let owners = RouteOwners::from_declarations(&with_param);
        assert_eq!(owners.owner(&Method::GET, "/v1/stats/conversation/42"), Some("Data_DataManager"));
        assert_eq!(owners.owner(&Method::GET, "/v1/stats/conversation/42/extra"), None);
    }
}
