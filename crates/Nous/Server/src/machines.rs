//! 机器编目装配（#172 §3.2）：`element-ssh` 元素组 **优先**，`NOUS_MACHINES_FILE` 只读兼容，
//! 内置两台是最后的兜底。
//!
//! 三条规矩：
//!
//! - **一份解析结果**：`/v1/machines` 与 `GET /v1/fs/dirs?machine=` 都从 [`catalog`] 取，
//!   不再各读各的（`env-ssh` 不自己摸环境变量找机器）。机器表只有这一张。
//! - **同名冲突显式报**：两个来源都有 `name` 时元素赢（它是盘上真相），但冲突进
//!   `diagnostics[]` —— 不静默挑一份，也不随扫描顺序漂。
//! - **私钥只存引用**：`privateKeyRef: "credential://<id>"` 在 [`resolve`] 里当场解成
//!   内存中的 PEM；值不进响应、不进日志、不进编目。

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::AppState;

/// 机器编目的兼容文件（只读；`element-ssh` 组存在时元素优先）。
pub const MACHINES_FILE_ENV: &str = "NOUS_MACHINES_FILE";

/// 私钥引用的唯一前缀（与 `element_core::machines::KEY_REF_SCHEME` 同一份字面量）。
const KEY_REF_SCHEME: &str = "credential://";

/// 远程 SSH 兜底的私钥环境变量（#78 的旧路径；元素 `privateKeyRef` 优先）。
pub const SSH_KEY_ENV: &str = "NOUS_SSH_KEY";

/// 解出来的一台机器：连接参数 + 内存里的私钥（`None` = 走 agent / `keyPath`）。
#[derive(Debug, Clone)]
pub struct Resolved {
    pub machine: nous_env_ssh::Machine,
    pub pem: Option<String>,
}

/// 解析失败的四类，映射状态码的地方在 [`crate::plugins`]（这里只说清是什么）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// 编目里没有这个名字 → 404。
    Unknown,
    /// 机器条目自己标红（形状不对）→ 409，带原因。
    Problem(String),
    /// 连接参数解不出来（缺 user / addr 之类）→ 409。
    Unreadable(String),
    /// `privateKeyRef` 指不到值 → 409（不是「没有这台机器」）。
    CredentialMissing(String),
    /// 引用到的值不是 SSH 私钥（比如 userpass 对象）→ 409。
    CredentialInvalid(String),
}

impl ResolveError {
    pub fn message(&self) -> String {
        match self {
            Self::Unknown => "机器不在编目里".to_string(),
            Self::Problem(detail) => format!("机器配置有问题：{detail}"),
            Self::Unreadable(detail) => format!("机器连接参数解不出来：{detail}"),
            Self::CredentialMissing(id) => {
                format!("机器的 privateKeyRef 没有对应的凭证值：{KEY_REF_SCHEME}{id}")
            }
            Self::CredentialInvalid(id) => {
                format!("凭证 {KEY_REF_SCHEME}{id} 不是 SSH 私钥（形状不对）")
            }
        }
    }
}

/// 当前机器编目（`GET /v1/machines` 与机器查找共用这一份）。
pub fn catalog(state: &AppState) -> Value {
    let mut diagnostics = Vec::new();
    let elements = match state.repo(element_core::routes::REPO_KEY) {
        Some(repo) => match element_core::machines::projection(repo.as_ref()) {
            Ok(view) => Some(view),
            Err(problem) => {
                diagnostics.push(json!({
                    "code": "machine_elements_unreadable",
                    "message": problem,
                }));
                None
            }
        },
        None => None,
    };
    let file = file_catalog(&mut diagnostics);
    merge(elements, file, diagnostics)
}

fn file_catalog(diagnostics: &mut Vec<Value>) -> Option<Value> {
    let path = std::env::var(MACHINES_FILE_ENV)
        .ok()
        .filter(|text| !text.trim().is_empty())
        .map(std::path::PathBuf::from)?;
    if !path.is_file() {
        return None;
    }
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value) => Some(value),
            Err(error) => {
                diagnostics.push(json!({
                    "code": "machine_file_unreadable",
                    "path": path.to_string_lossy(),
                    "message": format!("{MACHINES_FILE_ENV} 不是合法 JSON：{error}"),
                }));
                None
            }
        },
        Err(error) => {
            diagnostics.push(json!({
                "code": "machine_file_unreadable",
                "path": path.to_string_lossy(),
                "message": format!("{MACHINES_FILE_ENV} 读不出来：{error}"),
            }));
            None
        }
    }
}

/// 合并两个来源（纯函数，测试不碰环境变量）。
///
/// 优先级：元素 > 文件 > 内置。内置表只在**两个来源都是空**时出现（与搬家前一致）。
pub fn merge(elements: Option<Value>, file: Option<Value>, extra: Vec<Value>) -> Value {
    let mut diagnostics = extra;
    let mut problems: Vec<Value> = Vec::new();
    let mut element_items: Vec<Value> = Vec::new();
    if let Some(elements) = &elements {
        element_items = items_of(elements);
        if let Some(list) = elements.get("problems").and_then(Value::as_array) {
            problems.extend(list.iter().cloned());
        }
        if let Some(list) = elements.get("diagnostics").and_then(Value::as_array) {
            diagnostics.extend(list.iter().cloned());
        }
    }

    let file_items = file.as_ref().map(items_of).unwrap_or_default();
    if element_items.is_empty() {
        if !file_items.is_empty() {
            let items: Vec<Value> =
                file_items.iter().map(|item| with_source(item, "file")).collect();
            // 文件那份原本是「原样透传」：额外顶层键照旧带过去，只补 source / 两套条目键。
            let mut map = match file.as_ref() {
                Some(Value::Object(map)) => map.clone(),
                _ => Map::new(),
            };
            if map.get("at").is_none() {
                map.insert("at".into(), Value::String(host_at()));
            }
            map.insert("source".into(), Value::String("file".into()));
            map.insert("machines".into(), Value::Array(items.clone()));
            map.insert("items".into(), Value::Array(items));
            map.insert("diagnostics".into(), Value::Array(diagnostics));
            map.insert("problems".into(), Value::Array(problems));
            return Value::Object(map);
        }
        // 两个来源都空：内置两台是最后的兜底（来源标出来，别让它冒充盘上真相）。
        let builtin = nous_device::machines(None);
        let at = builtin.get("at").and_then(Value::as_str).unwrap_or_default().to_string();
        let items: Vec<Value> = items_of(&builtin)
            .iter()
            .map(|item| with_source(item, "builtin"))
            .collect();
        return body(at, items, "builtin", diagnostics, problems);
    }

    let mut items = element_items;
    let mut taken: BTreeSet<String> = items
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    for item in file_items {
        let name = item.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        if name.is_empty() {
            continue;
        }
        if !taken.insert(name.clone()) {
            diagnostics.push(json!({
                "code": "machine_name_conflict",
                "name": name,
                "sources": ["elements", "file"],
                "message": format!(
                    "机器名 {name} 同时出现在 element-ssh 与 {MACHINES_FILE_ENV} 里；按元素为准（文件那份不生效）"
                ),
            }));
            continue;
        }
        items.push(with_source(&item, "file"));
    }
    body(host_at(), items, "elements", diagnostics, problems)
}

fn body(
    at: String,
    items: Vec<Value>,
    source: &str,
    diagnostics: Vec<Value>,
    problems: Vec<Value>,
) -> Value {
    json!({
        "at": at,
        "source": source,
        "machines": items.clone(),
        "items": items,
        "diagnostics": diagnostics,
        "problems": problems,
    })
}

fn with_source(item: &Value, source: &str) -> Value {
    let mut map = item.as_object().cloned().unwrap_or_else(Map::new);
    map.insert("source".into(), Value::String(source.to_string()));
    // 旧文件 / 内置表里的条目没有 `state`，补 `ok` 让客户端只需判一个键。
    map.entry("state").or_insert_with(|| Value::String("ok".into()));
    Value::Object(map)
}

fn items_of(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::Object(map) => map
            .get("machines")
            .or_else(|| map.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn host_at() -> String {
    std::env::var("NOUS_SELF")
        .ok()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| "local".to_string())
}

fn find_item<'a>(catalog: &'a Value, name: &str) -> Option<&'a Value> {
    catalog
        .get("items")
        .or_else(|| catalog.get("machines"))
        .and_then(Value::as_array)?
        .iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some(name))
}

/// 按名字解出连接参数与私钥。`?machine=` 与（#172）会话执行都走这一条。
pub fn resolve(state: &AppState, name: &str) -> std::result::Result<Resolved, ResolveError> {
    let elements = state
        .repo(element_core::routes::REPO_KEY)
        .map(|repo| repo.root().to_path_buf());
    resolve_in(elements.as_deref(), state.upstream_data().as_deref(), name)
}

/// 不持有 `AppState` 的解析入口（#172：组装根造 `SessionMaterials` 时只有元素库根
/// 与 data 根，没有整个 server state）。
///
pub fn resolve_in(
    elements: Option<&std::path::Path>,
    data: Option<&std::path::Path>,
    name: &str,
) -> std::result::Result<Resolved, ResolveError> {
    let mut diagnostics = Vec::new();
    let elements_value = elements.and_then(|root| {
        match nous_repo::Repo::open(root) {
            Ok(repo) => match element_core::machines::projection(&repo) {
                Ok(view) => Some(view),
                Err(problem) => {
                    diagnostics.push(json!({
                        "kind": "machine_elements_unreadable",
                        "message": problem,
                    }));
                    None
                }
            },
            Err(problem) => {
                diagnostics.push(json!({
                    "kind": "machine_elements_unreadable",
                    "message": problem.to_string(),
                }));
                None
            }
        }
    });
    let catalog = merge(elements_value, file_catalog(&mut diagnostics), diagnostics);
    let item = find_item(&catalog, name).ok_or(ResolveError::Unknown)?;
    if item.get("state").and_then(Value::as_str) == Some("problem") {
        let detail = item
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("机器条目标红，见 /v1/machines 的 problems");
        return Err(ResolveError::Problem(detail.to_string()));
    }
    let machine = nous_env_ssh::machine_from_value(item)
        .map_err(|_| ResolveError::Unreadable(format!("{name} 缺可用的 user / 地址")))?;
    let pem = match item.get("privateKeyRef").and_then(Value::as_str) {
        Some(reference) => {
            let id = reference
                .strip_prefix(KEY_REF_SCHEME)
                .ok_or_else(|| ResolveError::Unreadable("privateKeyRef 不是 credential:// 引用".into()))?;
            Some(credential_pem_in(data, id)?)
        }
        None => std::env::var(SSH_KEY_ENV).ok().filter(|text| !text.trim().is_empty()),
    };
    Ok(Resolved { machine, pem })
}

fn credential_pem_in(
    data: Option<&std::path::Path>,
    id: &str,
) -> std::result::Result<String, ResolveError> {
    let data = data.ok_or_else(|| ResolveError::CredentialMissing(id.to_string()))?;
    let value = nous_repo::credentials::Store::at(data)
        .get(id)
        .ok_or_else(|| ResolveError::CredentialMissing(id.to_string()))?;
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ResolveError::CredentialInvalid(id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elements(items: Vec<Value>) -> Value {
        json!({ "state": "ok", "items": items, "problems": [], "diagnostics": [] })
    }

    fn machine(id: &str) -> Value {
        json!({
            "name": id,
            "label": id,
            "user": "builder",
            "host": "10.0.0.9",
            "port": 22,
            "source": "elements",
            "sourceElement": format!("element-ssh/machine/{id}"),
            "state": "ok",
        })
    }

    #[test]
    fn elements_win_over_the_legacy_file() {
        let merged = merge(
            Some(elements(vec![machine("build-host")])),
            Some(json!({ "machines": [{ "name": "build-host", "addr": "10.9.9.9" }] })),
            Vec::new(),
        );
        assert_eq!(merged["items"].as_array().unwrap().len(), 1);
        assert_eq!(merged["items"][0]["host"], json!("10.0.0.9"));
        assert_eq!(merged["source"], json!("elements"));
        assert_eq!(merged["diagnostics"][0]["code"], json!("machine_name_conflict"));
        assert_eq!(merged["diagnostics"][0]["sources"], json!(["elements", "file"]));
    }

    #[test]
    fn file_only_keeps_its_own_shape_and_is_marked() {
        let merged = merge(
            None,
            Some(json!({ "at": "j1900", "machines": [{ "name": "j1900", "addr": "10.0.0.7" }] })),
            Vec::new(),
        );
        assert_eq!(merged["at"], json!("j1900"));
        assert_eq!(merged["source"], json!("file"));
        assert_eq!(merged["items"][0]["source"], json!("file"));
        assert_eq!(merged["items"][0]["state"], json!("ok"));
    }

    #[test]
    fn both_empty_falls_back_to_the_builtin_two() {
        let merged = merge(None, None, Vec::new());
        assert_eq!(merged["source"], json!("builtin"));
        assert!(!merged["items"].as_array().unwrap().is_empty());
        assert_eq!(merged["items"][0]["source"], json!("builtin"));
    }

    #[test]
    fn an_empty_element_group_does_not_hide_the_file_or_builtin() {
        // 元素投影自己在 `diagnostics[]` 里说过「组不在」；这里照抄那份真形状（不是空数组）。
        let merged = merge(
            Some(json!({
                "state": "missing",
                "items": [],
                "missing": ["element-ssh"],
                "diagnostics": [{ "code": "machine_group_missing", "message": "没有 element-ssh 这个组" }],
            })),
            Some(json!({ "machines": [{ "name": "j1900", "addr": "10.0.0.7" }] })),
            Vec::new(),
        );
        assert_eq!(merged["source"], json!("file"));
        assert_eq!(merged["diagnostics"][0]["code"], json!("machine_group_missing"));
    }

    #[test]
    fn element_problems_are_carried_not_dropped() {
        let merged = merge(
            Some(json!({
                "state": "problem",
                "items": [machine("build-host")],
                "problems": [{ "element": "element-ssh/machine/build-host", "field": "host", "problem": "x" }],
                "diagnostics": [],
            })),
            None,
            Vec::new(),
        );
        assert_eq!(merged["problems"][0]["field"], json!("host"));
    }

    #[test]
    fn a_broken_file_is_a_diagnostic_not_a_silent_fallback() {
        let merged = merge(None, None, vec![json!({ "code": "machine_file_unreadable" })]);
        assert_eq!(merged["source"], json!("builtin"));
        assert_eq!(merged["diagnostics"][0]["code"], json!("machine_file_unreadable"));
    }
}