//! #103 凭证：**元数据进元素库（git 跟着版本走），值进 `data/credentials.json`（0600）**。
//!
//! 元素库永远搜不到真值：`packages/<id>.json` 里没有 `value` 键，`GET /v1/elements*`
//! 回包对 credential 包的 `value` 一律打码 `***`。这一层是那条线的**唯一**实现：
//!
//! - [`Store`]：值文件的读写（原子写、0600、缺文件 = 空表）；
//! - [`clean_secret`]：按 `ckind` 校验值的形状（token / api-key / ssh-key 是字符串，
//!   userpass 是 `{user, pass}`）；
//! - [`probe`]：保存前的 5s 试探（认证通不通、主机在不在），探不过就别存
//!   —— 存一颗「以为能用」的钥匙比不存更坏；
//! - [`sources_referencing`]：删凭证包时告诉客户端「哪些订阅源会跟着 401」。
//!
//! 本模块不认识元素库：包元数据由调用方（`element-core` / [`crate::Upstream`]）读出来，
//! 这里只收 [`Spec`]（host + ckind + insecure_tls）。
//!
//! **为什么住在 `nous-repo`**：它和 [`crate::avatar`] 是同一个形状 —— data 根下的缓存 /
//! 密件，服务的是同一件事（出网与 git 面）。放进 `element-core` 会让「注入凭证」反向
//! 依赖 UI 插件，放进 `nous-env` 会把 IO / 网络塞进只认路径的契约层。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{RepoError, Result};

/// 值文件在 data 根下的文件名。**只有这一处真相**（宿主、插件、测试都从这里取）。
pub const FILE: &str = "credentials.json";

/// 回包里代替真值的那个字符串。写入照收真值，回读永远是它。
pub const MASK: &str = "***";

/// 探不过的门槛：5s 拿不到答案就当「不可用」（与 `wire.md` 的票面一致）。
pub const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 凭证类型（元素包里 `ckind` 的四个合法值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialKind {
    /// HTTPS token（GitHub PAT 这一路）。
    Token,
    /// SSH 私钥（只读用途）。
    SshKey,
    /// 用户 + 密码。
    UserPass,
    /// API key（`Authorization: Bearer` 那一路）。
    ApiKey,
}

impl CredentialKind {
    /// 只认这四个字面量；别的一律不猜（`HTTPS` / `ssh_key` 都是 400）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "token" => Some(Self::Token),
            "ssh-key" => Some(Self::SshKey),
            "userpass" => Some(Self::UserPass),
            "api-key" => Some(Self::ApiKey),
            _ => None,
        }
    }

    /// 给人看的类型标签（Desk 的包行末那一格就用它）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Token => "HTTPS token",
            Self::SshKey => "SSH key",
            Self::UserPass => "用户+密码",
            Self::ApiKey => "API key",
        }
    }

    /// 值是不是 `{user, pass}` 那种对象（其余三种都是单个字符串）。
    pub fn is_pair(self) -> bool {
        matches!(self, Self::UserPass)
    }
}

/// 一份凭证包元数据里与值/注入有关的那三格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// 组名即 host：`github.com` / `gitlab.acme.internal` / `api.example.com`。
    /// 允许带 `http://` 前缀（内网明文）与端口。
    pub host: String,
    pub kind: CredentialKind,
    /// 按域信任自签证书（不是全局关 TLS）。
    pub insecure_tls: bool,
}

/// 一份凭证包元数据里某格不合法：`field` 是 JSON 里的键（给 400 的 `{field, problem}`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecProblem {
    pub field: &'static str,
    pub problem: String,
}

impl Spec {
    /// 从元素包 JSON 里取那三格。**唯一一处**解析规矩 —— `element-core`（写前校验）
    /// 与 `nous-repo`（出网注入）都走它，不各抄一份。
    pub fn from_package(fields: &Value) -> std::result::Result<Self, SpecProblem> {
        let host = fields
            .get("host")
            .and_then(Value::as_str)
            .ok_or_else(|| SpecProblem {
                field: "host",
                problem: "凭证包必须写 host（组名即 host，如 github.com）".into(),
            })
            .and_then(|host| {
                clean_host(host).map_err(|problem| SpecProblem { field: "host", problem })
            })?;
        let kind = fields
            .get("ckind")
            .and_then(Value::as_str)
            .and_then(CredentialKind::parse)
            .ok_or_else(|| SpecProblem {
                field: "ckind",
                problem: "凭证包必须写 ckind（token / ssh-key / userpass / api-key）".into(),
            })?;
        let insecure_tls = fields.get("insecure_tls").and_then(Value::as_bool).unwrap_or(false);
        Ok(Self { host, kind, insecure_tls })
    }
}

/// host 的校验：非空、无空白、无路径、无 `@`。
///
/// 它会被拼进探测地址、写进 `git -c http.<url>.sslVerify=false`，所以不能带
/// `/`、`?`、`#` 这类能把「域」变成「路径」的字符。
pub fn clean_host(raw: &str) -> std::result::Result<String, String> {
    let host = raw.trim().trim_end_matches('/');
    if host.is_empty() {
        return Err("host 必填（组名即 host，如 github.com）".into());
    }
    if host.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!("host 不能有空白：{host}"));
    }
    let bare = host
        .strip_prefix("https://")
        .or_else(|| host.strip_prefix("http://"))
        .unwrap_or(host);
    if bare.is_empty() || bare.contains('/') || bare.contains('@') || bare.contains(['?', '#']) {
        return Err(format!("host 只能是一个域（可带端口），不能带路径：{host}"));
    }
    Ok(host.to_string())
}

/// id 规则与元素 id 同一套（字母数字开头，小写字母/数字/连字符，≤64）。
pub fn clean_id(raw: &str) -> std::result::Result<String, String> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 64 {
        return Err(format!("凭证包 id 不合法：{id}"));
    }
    let first = id.as_bytes()[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(format!("凭证包 id 必须以小写字母或数字开头：{id}"));
    }
    if !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err(format!("凭证包 id 只认小写字母、数字、连字符：{id}"));
    }
    Ok(id.to_string())
}

/// 按 `ckind` 校验一份值，返回**要落盘的那一份**（不带多余键）。
///
/// - token / api-key：单行字符串，不能有换行（那会被 git / HTTP 头截断）；
/// - ssh-key：字符串，必须有 `PRIVATE KEY` 头（粘贴成公钥或路径是常见错误）；
/// - userpass：对象，`user` / `pass` 都是非空字符串。
pub fn clean_secret(kind: CredentialKind, raw: &Value) -> std::result::Result<Value, String> {
    if kind.is_pair() {
        let Some(object) = raw.as_object() else {
            return Err("userpass 的值必须是 {user, pass} 对象".into());
        };
        let user = object.get("user").and_then(Value::as_str).unwrap_or_default();
        let pass = object.get("pass").and_then(Value::as_str).unwrap_or_default();
        if user.trim().is_empty() || pass.is_empty() {
            return Err("userpass 的 user / pass 都不能空".into());
        }
        if user.contains('\n') || pass.contains('\n') {
            return Err("userpass 的 user / pass 不能带换行".into());
        }
        return Ok(serde_json::json!({ "user": user, "pass": pass }));
    }
    let Some(text) = raw.as_str() else {
        return Err(format!("{} 的值必须是一个字符串", kind.label()));
    };
    if text.trim().is_empty() {
        return Err(format!("{} 的值不能空", kind.label()));
    }
    if text.contains('\0') {
        return Err("值里不能有 NUL".into());
    }
    match kind {
        CredentialKind::SshKey => {
            if !text.contains("PRIVATE KEY") {
                return Err("ssh-key 的值必须是一份私钥（含 `PRIVATE KEY` 头）".into());
            }
            if !text.contains('\n') {
                return Err("ssh-key 的值必须是多行私钥正文".into());
            }
        }
        _ => {
            if text.contains('\n') || text.contains('\r') {
                return Err(format!("{} 的值必须是单行", kind.label()));
            }
        }
    }
    Ok(Value::String(text.to_string()))
}

/// 一次试探的结论。探不过时**不落盘**，把原因原样交给客户端。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeFailure {
    /// 主机根本不可用（DNS / 连不上 / 5xx）。
    Unreachable(String),
    /// 认证没过（401 / 403）—— 值不对或过期。
    Auth(String),
    /// 5s 没答话。
    Timeout(String),
    /// 证书不被信任（自签），包上开 `insecure_tls` 或换一份受信的证书。
    Tls(String),
}

impl ProbeFailure {
    /// `wire.md` 里那一格原因（Desk 原样显示）。
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Unreachable(_) => "unreachable",
            Self::Auth(_) => "auth",
            Self::Timeout(_) => "timeout",
            Self::Tls(_) => "tls",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Unreachable(m) | Self::Auth(m) | Self::Timeout(m) | Self::Tls(m) => m.clone(),
        }
    }
}

/// 保存前的一次最小请求：**认证通不通、主机在不在**，5s 超时。
///
/// - token / api-key → `Authorization: Bearer <值>` 的 HEAD；
/// - userpass → Basic 认证的 HEAD；
/// - ssh-key → 只探 `host:22` 的 TCP（SSH 登录验不了，不拿假证据骗人）。
///
/// `host` 带 `http://` 前缀就是明文（内网 / 判据的假上游），否则走 https。
/// `insecure_tls` 只对这一次请求关校验，不污染全局。
pub async fn probe(spec: &Spec, secret: &Value) -> std::result::Result<(), ProbeFailure> {
    if spec.kind == CredentialKind::SshKey {
        return probe_ssh(spec).await;
    }
    let url = probe_url(spec);
    let client = reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .danger_accept_invalid_certs(spec.insecure_tls)
        .build()
        .map_err(|e| ProbeFailure::Unreachable(format!("试不通：{e}")))?;
    let mut request = client.head(&url);
    request = match spec.kind {
        CredentialKind::UserPass => {
            let user = secret.get("user").and_then(Value::as_str).unwrap_or_default();
            let pass = secret.get("pass").and_then(Value::as_str).unwrap_or_default();
            request.basic_auth(user, Some(pass))
        }
        _ => {
            let token = secret.as_str().unwrap_or_default();
            request.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        }
    };
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return Err(classify(&error, &url)),
    };
    let status = response.status();
    if status.as_u16() == 405 || status.as_u16() == 501 {
        // 有的服务不认 HEAD：再问一次 GET（不要正文）。
        let mut retry = client.get(&url);
        retry = match spec.kind {
            CredentialKind::UserPass => {
                let user = secret.get("user").and_then(Value::as_str).unwrap_or_default();
                let pass = secret.get("pass").and_then(Value::as_str).unwrap_or_default();
                retry.basic_auth(user, Some(pass))
            }
            _ => retry.header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", secret.as_str().unwrap_or_default()),
            ),
        };
        let response = match retry.send().await {
            Ok(response) => response,
            Err(error) => return Err(classify(&error, &url)),
        };
        return verdict(response.status(), &url);
    }
    verdict(status, &url)
}

fn verdict(status: reqwest::StatusCode, url: &str) -> std::result::Result<(), ProbeFailure> {
    let code = status.as_u16();
    if code == 401 || code == 403 {
        return Err(ProbeFailure::Auth(format!(
            "{url} 回 {code}：认证没过 —— 值不对或已过期"
        )));
    }
    if code >= 500 {
        return Err(ProbeFailure::Unreachable(format!("{url} 回 {code}：主机在，但服务端出错了")));
    }
    Ok(())
}

fn classify(error: &reqwest::Error, url: &str) -> ProbeFailure {
    if error.is_timeout() {
        return ProbeFailure::Timeout(format!("{url} 5s 内没答话"));
    }
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("certificate") || lower.contains("tls") || lower.contains("ssl") {
        return ProbeFailure::Tls(format!("{url} 的证书不被信任：{text}"));
    }
    ProbeFailure::Unreachable(format!("{url} 连不上：{text}"))
}

/// 探测地址：只由 host 拼出来，永远不带路径（SSRF 防线与头像那条同款）。
fn probe_url(spec: &Spec) -> String {
    if spec.host.starts_with("http://") || spec.host.starts_with("https://") {
        format!("{}/", spec.host.trim_end_matches('/'))
    } else {
        format!("https://{}/", spec.host)
    }
}

async fn probe_ssh(spec: &Spec) -> std::result::Result<(), ProbeFailure> {
    let bare = spec
        .host
        .strip_prefix("ssh://")
        .or_else(|| spec.host.strip_prefix("https://"))
        .or_else(|| spec.host.strip_prefix("http://"))
        .unwrap_or(&spec.host);
    let host = bare.rsplit_once(':').map(|(h, p)| {
        if p.bytes().all(|b| b.is_ascii_digit()) {
            (h, Some(p))
        } else {
            (bare, None)
        }
    });
    let (host, port) = match host {
        Some((h, Some(p))) => (h.to_string(), p.parse::<u16>().unwrap_or(22)),
        Some((h, None)) => (h.to_string(), 22),
        None => (bare.to_string(), 22),
    };
    let target = format!("{host}:{port}");
    match tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(&target)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(ProbeFailure::Unreachable(format!("{target} 连不上：{error}"))),
        Err(_) => Err(ProbeFailure::Timeout(format!("{target} 5s 内没答话"))),
    }
}

/// **`data` 根下那一份值文件**。路径只有这一处真相：`<data>/credentials.json`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn at(data_root: impl AsRef<Path>) -> Self {
        Self { path: data_root.as_ref().join(FILE) }
    }

    /// 测试 / 回执用的完整路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 整份读出来。文件不存在 = 没存过任何值（空表，不是错误）；
    /// 读坏 = 400（不装作空表 —— 那会让下一次写把别人的值全抹掉）。
    pub fn read_all(&self) -> Result<BTreeMap<String, Value>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(error) => return Err(RepoError::Io(error.to_string())),
        };
        self.warn_loose_permissions();
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| RepoError::BadRequest(format!("{FILE} 不是合法 JSON：{e}")))?;
        let Some(object) = value.as_object() else {
            return Err(RepoError::BadRequest(format!("{FILE} 顶层必须是一个对象")));
        };
        Ok(object.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    /// 一个包的值（没有 = `None`）。
    pub fn get(&self, id: &str) -> Option<Value> {
        self.read_all().ok().and_then(|all| all.get(id).cloned())
    }

    pub fn has(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    /// 写一个包的值（原子写 + 0600）。其它包的值原样保留。
    pub fn set(&self, id: &str, value: Value) -> Result<()> {
        let mut all = self.read_all()?;
        all.insert(id.to_string(), value);
        self.write_all(&all)
    }

    /// 删一个包的值；返回「本来有没有」。
    pub fn remove(&self, id: &str) -> Result<bool> {
        let mut all = self.read_all()?;
        let existed = all.remove(id).is_some();
        if existed {
            self.write_all(&all)?;
        }
        Ok(existed)
    }

    fn write_all(&self, all: &BTreeMap<String, Value>) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| RepoError::Io(e.to_string()))?;
        }
        let body = serde_json::to_string_pretty(all)
            .map_err(|e| RepoError::Io(e.to_string()))?;
        let tmp = self.path.with_extension(format!("tmp-{}", std::process::id()));
        {
            let mut file = std::fs::File::create(&tmp)
                .map_err(|e| RepoError::Io(format!("{FILE} 写不了：{e}")))?;
            file.write_all(body.as_bytes())
                .map_err(|e| RepoError::Io(format!("{FILE} 写不了：{e}")))?;
            file.write_all(b"\n").map_err(|e| RepoError::Io(e.to_string()))?;
            file.sync_all().map_err(|e| RepoError::Io(e.to_string()))?;
        }
        // 权限先落 0600 再 rename：任何一刻盘上都不该有一份 0644 的真值。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            RepoError::Io(format!("{FILE} 写不了：{e}"))
        })
    }

    /// 非 0600 只警告、不拦（与 token 文件同一条规矩：便携包那份可能挂只读盘）。
    fn warn_loose_permissions(&self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&self.path) {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    eprintln!(
                        "警告：{} 的权限是 {:o}，不是 0600 —— 值文件不该让同组/其他人读",
                        self.path.display(),
                        mode
                    );
                }
            }
        }
    }
}

/// 删凭证包时的那一问：**哪些订阅源引用了它**（`sources.json` 里 `credential` 那一格）。
///
/// 不拦删除（用户自己决定），但要让他看见代价：这些源下次 `refresh` 会 401。
/// 读不到 `sources.json` 就是空表 —— 删除不该因为清单读不出来而失败。
pub fn sources_referencing(skills_root: &Path, credential: &str) -> Vec<String> {
    let text = match std::fs::read_to_string(skills_root.join("sources.json")) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    let Some(list) = doc.get("sources").and_then(Value::as_array) else { return Vec::new() };
    let mut out: Vec<String> = list
        .iter()
        .filter(|item| item.get("credential").and_then(Value::as_str) == Some(credential))
        .filter_map(|item| item.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kinds_parse_only_the_four_literals() {
        assert_eq!(CredentialKind::parse("token"), Some(CredentialKind::Token));
        assert_eq!(CredentialKind::parse("ssh-key"), Some(CredentialKind::SshKey));
        assert_eq!(CredentialKind::parse("userpass"), Some(CredentialKind::UserPass));
        assert_eq!(CredentialKind::parse("api-key"), Some(CredentialKind::ApiKey));
        assert_eq!(CredentialKind::parse("token "), Some(CredentialKind::Token));
        for bad in ["HTTPS", "ssh_key", "password", ""] {
            assert_eq!(CredentialKind::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn host_must_be_a_bare_domain() {
        assert_eq!(clean_host("github.com").unwrap(), "github.com");
        assert_eq!(clean_host(" http://127.0.0.1:8080/ ").unwrap(), "http://127.0.0.1:8080");
        for bad in ["", "git hub.com", "https://github.com/owner/repo", "git@github.com"] {
            assert!(clean_host(bad).is_err(), "{bad} 应该被拒");
        }
    }

    #[test]
    fn secrets_are_checked_by_ckind() {
        assert_eq!(
            clean_secret(CredentialKind::Token, &json!("ghp_x")).unwrap(),
            json!("ghp_x")
        );
        assert!(clean_secret(CredentialKind::Token, &json!("a\nb")).is_err(), "token 不许换行");
        assert!(clean_secret(CredentialKind::Token, &json!(3)).is_err());
        assert!(
            clean_secret(CredentialKind::SshKey, &json!("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n"))
                .is_ok()
        );
        assert!(clean_secret(CredentialKind::SshKey, &json!("ssh-ed25519 AAAA")).is_err(), "公钥不是私钥");
        assert_eq!(
            clean_secret(CredentialKind::UserPass, &json!({"user": "ci", "pass": "p", "extra": 1}))
                .unwrap(),
            json!({"user": "ci", "pass": "p"})
        );
        assert!(clean_secret(CredentialKind::UserPass, &json!({"user": "ci"})).is_err());
        assert!(clean_secret(CredentialKind::UserPass, &json!("plain")).is_err());
    }

    #[test]
    fn store_round_trips_and_is_0600() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path());
        assert!(store.get("gh").is_none(), "缺文件 = 空表");

        store.set("gh", json!("tok")).unwrap();
        store.set("acme", json!({"user": "ci", "pass": "p"})).unwrap();
        assert_eq!(store.get("gh"), Some(json!("tok")));
        assert_eq!(store.read_all().unwrap().len(), 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "值文件必须是 0600");
        }

        assert!(store.remove("gh").unwrap());
        assert!(!store.remove("gh").unwrap(), "第二次没有可删的");
        assert!(store.get("acme").is_some(), "别的包不受影响");
    }

    #[test]
    fn a_broken_value_file_is_a_400_not_an_empty_table() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(FILE), "{ 不是 JSON").unwrap();
        let store = Store::at(tmp.path());
        assert!(matches!(store.read_all(), Err(RepoError::BadRequest(_))));
        assert!(store.get("gh").is_none());
    }

    #[test]
    fn referencing_sources_come_from_sources_json() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("sources.json"),
            json!({ "v": 1, "sources": [
                { "name": "genui", "url": "https://github.com/a/b", "credential": "gh-pat" },
                { "name": "other", "url": "https://github.com/a/c" },
            ]})
            .to_string(),
        )
        .unwrap();
        assert_eq!(sources_referencing(tmp.path(), "gh-pat"), vec!["genui".to_string()]);
        assert!(sources_referencing(tmp.path(), "nobody").is_empty());
        assert!(sources_referencing(&tmp.path().join("nope"), "gh-pat").is_empty());
    }

    #[test]
    fn probe_url_never_gets_a_path() {
        let spec = Spec {
            host: "github.com".into(),
            kind: CredentialKind::Token,
            insecure_tls: false,
        };
        assert_eq!(probe_url(&spec), "https://github.com/");
        let plain = Spec { host: "http://127.0.0.1:9".into(), ..spec };
        assert_eq!(probe_url(&plain), "http://127.0.0.1:9/");
    }
}
