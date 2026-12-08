//! `element-ssh` 组约定（#172 §3）：SSH 机器是**元素包**，不是新端点、不是新表。
//!
//! 组 id 固定 `element-ssh`；组里 `packages[]` 引用 `kind:"machine"` 的包。包的形状：
//!
//! ```jsonc
//! { "id": "build-host", "name": "构建机", "kind": "machine",
//!   "user": "builder", "host": "…", "port": 22, "defaultCwd": "/workspace",
//!   "privateKeyRef": "credential://ssh-build-host" }
//! ```
//!
//! - **机器键是包 id**（`build-host`）：会话 / 模板 / 环境里写的 `machine` 与它对得上，
//!   改元素名（`name`）不动机器键 —— 数组下标那种会漂的键这里没有。
//! - **私钥只存引用**：`privateKeyRef` 只认 `credential://<id>`，值在 `data/credentials.json`
//!   （#103 的家）。元素正文里出现 `PRIVATE KEY` / `privateKey` / `keyPath` 一律 400 ——
//!   私钥进 git 一次就擦不掉。
//! - **未知字段原样透传**：投影只补规范化字段，不删客户端写的键。
//! - **缺什么说什么**：组不在 / 组引用了不存在的包 / 包读不出来，分别进
//!   `missing[]` / `problems[]` / `diagnostics[]`，不吞掉同一组里其它机器。
//!
//! 这一层是**纯函数**：只读仓库、不联网、不看时钟、不写盘。HTTP 形状在
//! `GET /v1/machines`（`Device` 插件，宿主装配时把这里的投影合并成猫）。

use serde_json::{json, Map, Value};

use crate::{scan, ElementItem, Kind, Scan};
use nous_repo::Repo;

/// 这台引擎只认这一个机器组（与 `element-models` 同一个约定风格）。
pub const GROUP_ID: &str = "element-ssh";

/// 组里被投影成机器的包 `kind`。
pub const KIND: &str = "machine";

/// 私钥引用的唯一前缀（值落在 `data/credentials.json`）。
pub const KEY_REF_SCHEME: &str = "credential://";

/// 一台解析干净、能直接拿去连的机器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// 机器键（= 元素包 id）。会话 / 模板里的 `machine` 就是它。
    pub id: String,
    /// 显示名（元素包的 `name`），只给人看。
    pub label: String,
    pub user: String,
    /// 地址（元素包的 `host`；旧编目的 `addr` / `hostname` 只在读投影时兜底）。
    pub host: String,
    pub port: u16,
    pub default_cwd: Option<String>,
    /// `credential://<id>`：只存引用，值不在元素库里。
    pub key_ref: Option<String>,
    pub note: Option<String>,
    pub tags: Vec<String>,
}

/// 一份读不干净的机器包：`field` 指到那个键，`problem` 说人话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineProblem {
    pub element: String,
    pub field: String,
    pub problem: String,
}

impl Machine {
    /// 投影成 `GET /v1/machines` 的一条（与旧编目条目同形，加规范化字段）。
    ///
    /// `raw` 是元素包原文：先铺原文，再覆盖规范化键 —— 未知字段因此原样透传。
    pub fn item(&self, raw: &Value) -> Value {
        let mut item = raw.as_object().cloned().unwrap_or_else(Map::new);
        item.insert("name".into(), Value::String(self.id.clone()));
        item.insert("label".into(), Value::String(self.label.clone()));
        item.insert("kind".into(), Value::String(KIND.into()));
        item.insert("user".into(), Value::String(self.user.clone()));
        item.insert("host".into(), Value::String(self.host.clone()));
        // 旧客户端读 `addr`，`host` 是元素里的键名；两个都给，含义相同。
        item.insert("addr".into(), Value::String(self.host.clone()));
        item.insert("port".into(), json!(self.port));
        item.insert("ips".into(), Value::Array(Vec::new()));
        item.insert("at".into(), Value::Null);
        item.insert(
            "note".into(),
            self.note.clone().map(Value::String).unwrap_or(Value::Null),
        );
        item.insert("tags".into(), Value::Array(self.tags.iter().cloned().map(Value::String).collect()));
        item.insert(
            "defaultCwd".into(),
            self.default_cwd.clone().map(Value::String).unwrap_or(Value::Null),
        );
        // 连接参数用 `cwd`（`env-ssh` 只认这个键）。
        item.insert(
            "cwd".into(),
            self.default_cwd.clone().map(Value::String).unwrap_or(Value::Null),
        );
        item.insert(
            "privateKeyRef".into(),
            self.key_ref.clone().map(Value::String).unwrap_or(Value::Null),
        );
        item.insert("source".into(), Value::String("elements".into()));
        item.insert(
            "sourceElement".into(),
            Value::String(format!("{GROUP_ID}/{KIND}/{}", self.id)),
        );
        item.insert("state".into(), Value::String("ok".into()));
        Value::Object(item)
    }
}

/// 写元素时的机器包内容闸。`Err((field, problem))` 由调用方翻成 400。
///
/// 只校验**机器包**（`kind:"machine"`）；别的包一概不碰。
pub fn validate(fields: &Value) -> std::result::Result<(), (String, String)> {
    let object = fields.as_object().ok_or_else(|| {
        ("body".to_string(), "body 必须是一个 JSON 对象".to_string())
    })?;
    if object.get("kind").and_then(Value::as_str) != Some(KIND) {
        return Ok(());
    }
    let deny = |field: &str, problem: &str| -> std::result::Result<(), (String, String)> {
        Err((field.to_string(), problem.to_string()))
    };

    // 私钥（值）永远不进元素库：引用可以，内容不行。
    for key in ["privateKey", "privateKeyPem", "keyPath", "key_path"] {
        if object.contains_key(key) {
            return deny(
                key,
                "私钥值不能进元素库：包上只写 privateKeyRef（credential://<id>），值落 data/credentials.json",
            );
        }
    }
    if object.values().filter_map(Value::as_str).any(|text| text.contains("PRIVATE KEY")) {
        return deny(
            "body",
            "元素正文里出现了私钥：只写 privateKeyRef（credential://<id>），值落 data/credentials.json",
        );
    }

    match object.get("user").and_then(Value::as_str) {
        Some(user) if !user.trim().is_empty() => {
            if let Err(problem) = check_user(user.trim()) {
                return deny("user", &problem);
            }
        }
        _ => return deny("user", "user 必填，且必须是非空字符串（SSH 登录用户）"),
    }
    match object.get("host").or_else(|| object.get("addr")).and_then(Value::as_str) {
        Some(host) if !host.trim().is_empty() => {
            if let Err(problem) = check_host(host.trim()) {
                return deny("host", &problem);
            }
        }
        _ => {
            return deny(
                "host",
                "host 必填，且必须是非空字符串（机器地址；不要带协议与路径）",
            )
        }
    }
    if let Some(port) = object.get("port") {
        if !port.is_null() {
            match port.as_u64() {
                Some(port) if (1..=65535).contains(&port) => {}
                _ => return deny("port", "port 必须是 1..65535 的整数"),
            }
        }
    }
    if let Some(cwd) = object.get("defaultCwd").or_else(|| object.get("cwd")) {
        if !cwd.is_null() {
            match cwd.as_str() {
                Some(cwd) if cwd.starts_with('/') && !cwd.contains('\n') && !cwd.contains('\0') => {}
                _ => return deny("defaultCwd", "defaultCwd 必须是以 / 开头的绝对路径"),
            }
        }
    }
    if let Some(reference) = object.get("privateKeyRef") {
        if !reference.is_null() {
            match reference.as_str() {
                Some(reference) => {
                    if let Err(problem) = check_key_ref(reference) {
                        return deny("privateKeyRef", &problem);
                    }
                }
                None => return deny("privateKeyRef", "privateKeyRef 必须是字符串"),
            }
        }
    }
    Ok(())
}

/// `credential://<id>`，其余一律不认（明文路径 / 环境变量名 / 值本身都不行）。
pub fn check_key_ref(raw: &str) -> std::result::Result<String, String> {
    let Some(id) = raw.trim().strip_prefix(KEY_REF_SCHEME) else {
        return Err(format!(
            "私钥只写引用：{KEY_REF_SCHEME}<凭证 id>（明文路径与值都不进元素库）"
        ));
    };
    crate::check_id(id).map_err(|problem| format!("privateKeyRef 里的凭证 id 不合法：{problem}"))?;
    Ok(format!("{KEY_REF_SCHEME}{id}"))
}

fn check_user(raw: &str) -> std::result::Result<(), String> {
    let ok = !raw.starts_with('-')
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err("user 只认字母数字与 . _ -（且不能以 - 开头）".into())
    }
}

fn check_host(raw: &str) -> std::result::Result<(), String> {
    if raw.contains("://") {
        return Err("host 只写地址，不带协议（http:// / ssh:// 都不要）".into());
    }
    if raw.contains('/') || raw.contains('@') {
        return Err("host 只写地址，不带路径或用户（user 有单独的键）".into());
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("host 里不许有空白或控制字符".into());
    }
    let ok = raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']' | '%'));
    if ok {
        Ok(())
    } else {
        Err("host 只认字母数字与 . - _ : [ ] %（IPv6 用方括号）".into())
    }
}

/// 从一份元素包里解析机器。`Err` 说明**哪个键**不对（投影里只标红这一条）。
pub fn parse(item: &ElementItem) -> std::result::Result<Machine, MachineProblem> {
    let id = item.id.clone();
    validate(&item.fields).map_err(|(field, problem)| problem_for(&id, &field, problem))?;

    let fields = &item.fields;
    let label = fields
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&item.id)
        .to_string();
    let user = fields
        .get("user")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let host = fields
        .get("host")
        .or_else(|| fields.get("addr"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let port = fields
        .get("port")
        .and_then(Value::as_u64)
        .map(|port| port as u16)
        .unwrap_or(22);
    let default_cwd = fields
        .get("defaultCwd")
        .or_else(|| fields.get("cwd"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|cwd| !cwd.is_empty());
    let key_ref = fields
        .get("privateKeyRef")
        .and_then(Value::as_str)
        .map(str::to_string);
    let note = fields.get("note").and_then(Value::as_str).map(str::to_string);
    let tags = fields
        .get("tags")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Machine { id, label, user, host, port, default_cwd, key_ref, note, tags })
}

fn problem_for(id: &str, field: &str, problem: String) -> MachineProblem {
    MachineProblem { element: format!("{GROUP_ID}/{KIND}/{id}"), field: field.to_string(), problem }
}

/// 元素库 → 机器投影。扫不动是宿主的问题（`Err`），没有组不是错误（`state:"missing"`）。
pub fn projection(repo: &Repo) -> Result<Value, String> {
    let groups = scan(repo, Kind::Groups).map_err(|error| format!("扫元素库失败：{error}"))?;
    let packages = scan(repo, Kind::Packages).map_err(|error| format!("扫元素库失败：{error}"))?;
    Ok(project(&groups, &packages))
}

/// 纯投影：组 + 包两段扫描结果 → `{state, group, items, missing, problems, diagnostics}`。
pub fn project(groups: &Scan, packages: &Scan) -> Value {
    let mut problems: Vec<Value> = Vec::new();
    let mut diagnostics: Vec<Value> = Vec::new();
    let mut missing: Vec<String> = Vec::new();

    for broken in groups.broken.iter().filter(|broken| broken.id == GROUP_ID) {
        problems.push(json!({
            "element": GROUP_ID,
            "field": "file",
            "problem": broken.detail,
        }));
    }
    let Some(group) = groups.items.iter().find(|item| item.id == GROUP_ID) else {
        let message = if problems.is_empty() {
            format!("没有 {GROUP_ID} 这个组：SSH 机器还没建（机器编目只认这一个组）")
        } else {
            format!("{GROUP_ID} 这份组读不出来（见 problems）")
        };
        diagnostics.push(json!({ "code": "machine_group_missing", "message": message }));
        missing.push(GROUP_ID.to_string());
        return json!({
            "state": "missing",
            "group": Value::Null,
            "items": [],
            "missing": missing,
            "problems": problems,
            "diagnostics": diagnostics,
        });
    };

    let mut machines: Vec<Value> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut listed = Vec::new();
    match group.fields.get("packages").and_then(Value::as_array) {
        Some(items) => {
            for item in items {
                let Some(id) = item.as_str() else { continue };
                if !seen.insert(id.to_string()) {
                    continue;
                }
                listed.push(id.to_string());
            }
        }
        None => {
            problems.push(json!({
                "element": GROUP_ID,
                "field": "packages",
                "problem": "组里没有 packages 数组：它引用了哪几台机器说不出来",
            }));
        }
    }

    for id in &listed {
        let id = id.as_str();
        // 盘上那份包（读得出来 / 读不出来分开报）。
        if packages.broken.iter().any(|broken| broken.id == id) {
            let detail = packages
                .broken
                .iter()
                .find(|broken| broken.id == id)
                .map(|broken| broken.detail.clone())
                .unwrap_or_default();
            problems.push(json!({
                "element": format!("{GROUP_ID}/{KIND}/{id}"),
                "field": "file",
                "problem": detail,
            }));
            machines.push(problem_item(id, "machine_package_broken", &detail));
            continue;
        }
        let Some(item) = packages.items.iter().find(|item| item.id == id) else {
            let element = format!("{GROUP_ID}/{KIND}/{id}");
            missing.push(element.clone());
            diagnostics.push(json!({
                "code": "machine_package_missing",
                "element": element,
                "message": format!("组引用了不存在的包：{element}"),
            }));
            continue;
        };
        if item.fields.get("kind").and_then(Value::as_str) != Some(KIND) {
            problems.push(json!({
                "element": format!("{GROUP_ID}/{KIND}/{id}"),
                "field": "kind",
                "problem": format!("组里的机器包 kind 必须是 \"{KIND}\"，现在是 {:?}", item.fields.get("kind")),
            }));
            machines.push(problem_item(
                id,
                "machine_package_kind",
                &format!("组里的机器包 kind 必须是 \"{KIND}\""),
            ));
            continue;
        }
        match parse(item) {
            Ok(machine) => machines.push(machine.item(&item.fields)),
            Err(problem) => {
                problems.push(json!({
                    "element": problem.element,
                    "field": problem.field,
                    "problem": problem.problem,
                }));
                let label = item
                    .fields
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                let mut row = Map::new();
                row.insert("name".into(), Value::String(id.to_string()));
                row.insert("label".into(), Value::String(label.to_string()));
                row.insert("source".into(), Value::String("elements".into()));
                row.insert(
                    "sourceElement".into(),
                    Value::String(format!("{GROUP_ID}/{KIND}/{id}")),
                );
                row.insert("state".into(), Value::String("problem".into()));
                row.insert("detail".into(), Value::String(problem.problem));
                machines.push(Value::Object(row));
            }
        }
    }

    let state = if problems.is_empty() { "ok" } else { "problem" };
    json!({
        "state": state,
        "group": json!({
            "id": GROUP_ID,
            "name": group.fields.get("name").and_then(Value::as_str).unwrap_or(GROUP_ID),
            "packages": listed,
        }),
        "items": machines,
        "missing": missing,
        "problems": problems,
        "diagnostics": diagnostics,
    })
}

/// 读不干净的机器包：列表里留一条红条，`detail` 指到原因（不吞掉同一组里的其它机器）。
fn problem_item(id: &str, code: &str, detail: &str) -> Value {
    json!({
        "name": id,
        "label": id,
        "source": "elements",
        "sourceElement": format!("{GROUP_ID}/{KIND}/{id}"),
        "state": "problem",
        "code": code,
        "detail": detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BrokenFile;

    fn item(id: &str, fields: Value) -> ElementItem {
        ElementItem { id: id.into(), fields, etag: "e".into() }
    }

    fn machine_fields() -> Value {
        json!({
            "id": "build-host",
            "name": "构建机",
            "kind": "machine",
            "user": "builder",
            "host": "10.0.0.9",
            "port": 2222,
            "defaultCwd": "/workspace",
            "privateKeyRef": "credential://ssh-build-host",
            "tags": ["build"]
        })
    }

    fn scan_of(items: Vec<ElementItem>) -> Scan {
        Scan { items, broken: Vec::new() }
    }

    #[test]
    fn projection_names_machines_by_package_id_not_by_index() {
        let group = item(GROUP_ID, json!({ "id": GROUP_ID, "name": "机器", "packages": ["build-host"] }));
        let pack = item("build-host", machine_fields());
        let view = project(&scan_of(vec![group]), &scan_of(vec![pack]));
        assert_eq!(view["state"], json!("ok"));
        assert_eq!(view["items"][0]["name"], json!("build-host"));
        assert_eq!(view["items"][0]["label"], json!("构建机"));
        assert_eq!(view["items"][0]["port"], json!(2222));
        assert_eq!(view["items"][0]["defaultCwd"], json!("/workspace"));
        assert_eq!(view["items"][0]["privateKeyRef"], json!("credential://ssh-build-host"));
        assert_eq!(view["items"][0]["sourceElement"], json!("element-ssh/machine/build-host"));
        assert_eq!(view["items"][0]["source"], json!("elements"));
    }

    #[test]
    fn unknown_fields_pass_through_the_projection() {
        let mut fields = machine_fields();
        fields["futureField"] = json!({ "nested": [1, 2] });
        let group = item(GROUP_ID, json!({ "id": GROUP_ID, "name": "机器", "packages": ["build-host"] }));
        let view = project(&scan_of(vec![group]), &scan_of(vec![item("build-host", fields)]));
        assert_eq!(view["items"][0]["futureField"], json!({ "nested": [1, 2] }));
    }

    #[test]
    fn a_missing_group_is_missing_not_a_crash() {
        let view = project(&Scan::default(), &Scan::default());
        assert_eq!(view["state"], json!("missing"));
        assert_eq!(view["missing"], json!([GROUP_ID]));
        assert_eq!(view["items"], json!([]));
        assert_eq!(view["diagnostics"][0]["code"], json!("machine_group_missing"));
    }

    #[test]
    fn a_missing_package_is_named_and_does_not_eat_its_siblings() {
        let group = item(
            GROUP_ID,
            json!({ "id": GROUP_ID, "name": "机器", "packages": ["gone", "build-host"] }),
        );
        let view = project(&scan_of(vec![group]), &scan_of(vec![item("build-host", machine_fields())]));
        assert_eq!(view["items"].as_array().unwrap().len(), 1);
        assert_eq!(view["missing"], json!(["element-ssh/machine/gone"]));
        assert_eq!(view["problems"], json!([]));
        assert_eq!(view["state"], json!("ok"));
    }

    #[test]
    fn a_bad_machine_is_red_but_listed_with_its_reason() {
        let mut fields = machine_fields();
        fields["host"] = json!("ssh://builder@10.0.0.9/");
        let group = item(GROUP_ID, json!({ "id": GROUP_ID, "name": "机器", "packages": ["build-host"] }));
        let view = project(&scan_of(vec![group]), &scan_of(vec![item("build-host", fields)]));
        assert_eq!(view["state"], json!("problem"));
        assert_eq!(view["items"][0]["state"], json!("problem"));
        assert!(view["items"][0]["detail"].as_str().unwrap().contains("协议"));
        assert_eq!(view["problems"][0]["field"], json!("host"));
    }

    #[test]
    fn a_broken_package_file_is_reported_without_dropping_the_group() {
        let group = item(GROUP_ID, json!({ "id": GROUP_ID, "name": "机器", "packages": ["build-host"] }));
        let packages = Scan {
            items: Vec::new(),
            broken: vec![BrokenFile {
                id: "build-host".into(),
                path: "packages/build-host.json".into(),
                detail: "JSON 坏了".into(),
            }],
        };
        let view = project(&scan_of(vec![group]), &packages);
        assert_eq!(view["state"], json!("problem"));
        assert_eq!(view["items"][0]["state"], json!("problem"));
        assert_eq!(view["problems"][0]["field"], json!("file"));
    }

    #[test]
    fn the_group_package_list_is_deduped() {
        let group = item(
            GROUP_ID,
            json!({ "id": GROUP_ID, "name": "机器", "packages": ["build-host", "build-host"] }),
        );
        let view = project(&scan_of(vec![group]), &scan_of(vec![item("build-host", machine_fields())]));
        assert_eq!(view["items"].as_array().unwrap().len(), 1);
        assert_eq!(view["group"]["packages"], json!(["build-host"]));
    }

    #[test]
    fn keys_are_references_not_values() {
        let mut fields = machine_fields();
        fields["privateKey"] = json!("-----BEGIN OPENSSH PRIVATE KEY-----");
        let problem = validate(&fields).unwrap_err();
        assert_eq!(problem.0, "privateKey");

        let mut fields = machine_fields();
        fields["body"] = json!("-----BEGIN OPENSSH PRIVATE KEY-----\nabc");
        let problem = validate(&fields).unwrap_err();
        assert_eq!(problem.0, "body");

        let mut fields = machine_fields();
        fields["privateKeyRef"] = json!("/home/me/.ssh/id_ed25519");
        let problem = validate(&fields).unwrap_err();
        assert_eq!(problem.0, "privateKeyRef");
    }

    #[test]
    fn host_user_port_and_cwd_are_checked() {
        for (field, value, needle) in [
            ("host", json!("https://x"), "协议"),
            ("host", json!("builder@x"), "用户"),
            ("host", json!("x y"), "空白"),
            ("user", json!("-oProxyCommand"), "-"),
            ("user", json!("root;rm"), "字母数字"),
            ("defaultCwd", json!("relative/dir"), "绝对路径"),
            ("port", json!(70000), "65535"),
        ] {
            let mut fields = machine_fields();
            fields[field] = value;
            let problem = validate(&fields).unwrap_err();
            assert_eq!(problem.0, field);
            assert!(problem.1.contains(needle), "{} 里没有「{needle}」：{}", field, problem.1);
        }
    }

    #[test]
    fn legacy_addr_and_cwd_keys_are_accepted_on_read() {
        let fields = json!({
            "id": "old-host", "name": "旧机器", "kind": "machine",
            "user": "deploy", "addr": "10.0.0.2", "cwd": "/srv"
        });
        let parsed = parse(&item("old-host", fields)).unwrap();
        assert_eq!(parsed.host, "10.0.0.2");
        assert_eq!(parsed.default_cwd.as_deref(), Some("/srv"));
        assert_eq!(parsed.port, 22);
    }
}