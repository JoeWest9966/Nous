//! 私有仓库的 **git 出网凭证注入**（#103 的注入端）。
//!
//! 元数据（host / ckind）在元素库的 `packages/<id>.json`，值在 `data/credentials.json`
//! （0600）—— 本模块只做「把一份凭证变成一次 git 调用的环境」，不认识 UI、不认识 HTTP。
//!
//! 两条线共用这一份：
//!
//! - [`crate::Upstream`]：订阅源显式写了 `credential: <包 id>`，按 id 取；
//! - 私库自身（发布 / 推送 / 拉取）：远端 URL 上没有凭证字段，按 **host 匹配**取
//!   （[`for_url`]）。私有仓库对 `push` / `fetch` / `ls-remote` 全都要求认证，
//!   没有这一层的话 j1900 上一句 `could not read Username` 就是必然结果。
//!
//! 值不进 argv：https 走 `GIT_ASKPASS` 脚本（脚本从 env 读），ssh 走临时 key 文件。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::credentials::{CredentialKind, Spec};
use crate::error::{RepoError, Result};

/// 一次 git 调用要带的凭证：`-c` 配置 + 环境变量 + 临时文件的寿命。
///
/// `_dir` 是所有权：askpass / key / known_hosts 都落在这个目录里，`Drop` 即删。
pub(crate) struct GitAuth {
    /// 追加给 git 的 `-c` 配置（自签证书按域放行）。
    pub(crate) config: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    _dir: Option<TempFiles>,
}

impl GitAuth {
    /// 拼好完整参数：`-c <配置>… <args>`（配置必须排在子命令前）。
    pub(crate) fn args(&self, args: &[String]) -> Vec<String> {
        let mut full: Vec<String> = Vec::with_capacity(self.config.len() * 2 + args.len());
        for item in &self.config {
            full.push("-c".to_string());
            full.push(item.clone());
        }
        full.extend_from_slice(args);
        full
    }
}

/// 按 host 找一条凭证：私有仓库自己用（发布 / 推送）。
///
/// 找不到 = `Ok(None)`（匿名仓库，老行为一个字节都不变）；找得到但值缺了 = `Err`
/// —— 那是配置坏了，静默降级成「匿名推送」只会得到一句难懂的 `could not read Username`。
pub(crate) fn for_url(url: &str, data: &Path, elements: &Path) -> Result<Option<GitAuth>> {
    let Some(wanted) = url_host(url) else { return Ok(None) };
    let Some((id, spec)) = find_by_host(elements, &wanted)? else { return Ok(None) };
    let Some(secret) = crate::credentials::Store::at(data).get(&id) else {
        return Err(RepoError::Io(format!(
            "凭证包 {id} 的元数据在（host {wanted}），但值不在 data/credentials.json 里"
        )));
    };
    build(&spec, &secret, data).map(Some)
}

/// 元素库里 `kind: "credential"` 且 host 命中的第一条（按 id 排序，确定性的）。
fn find_by_host(elements: &Path, wanted: &str) -> Result<Option<(String, Spec)>> {
    let dir = elements.join("packages");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        // 没有元素库根 = 没有凭证包：匿名，不是错误。
        Err(_) => return Ok(None),
    };
    let mut ids: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                return None;
            }
            path.file_stem().and_then(|s| s.to_str()).map(str::to_string)
        })
        .collect();
    ids.sort();
    for id in ids {
        let Ok(text) = fs::read_to_string(dir.join(format!("{id}.json"))) else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
        if value.get("kind").and_then(Value::as_str) != Some("credential") {
            continue;
        }
        let Ok(spec) = Spec::from_package(&value) else { continue };
        if same_host(&spec.host, wanted) {
            return Ok(Some((id, spec)));
        }
    }
    Ok(None)
}

/// `https://user@github.com:443/x.git` → `github.com:443`。
fn url_host(url: &str) -> Option<String> {
    // 没有 scheme 的（`git@github.com:a/b.git` 那种 scp 形状）不是 https，别猜。
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

/// host 之间的比较：去掉 scheme 与默认端口后再比。
///
/// 凭证包写 `github.com`、远端写 `github.com:443`、或者反过来，都是同一个域。
fn same_host(spec_host: &str, url_host: &str) -> bool {
    fn bare(raw: &str) -> (String, Option<String>) {
        let lower = raw.trim().trim_end_matches('/').to_ascii_lowercase();
        let lower = lower
            .strip_prefix("https://")
            .or_else(|| lower.strip_prefix("http://"))
            .unwrap_or(&lower)
            .to_string();
        match lower.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) && !port.is_empty() => {
                (host.to_string(), Some(port.to_string()))
            }
            _ => (lower, None),
        }
    }
    let (spec_name, spec_port) = bare(spec_host);
    let (url_name, url_port) = bare(url_host);
    if spec_name != url_name {
        return false;
    }
    let default = |port: &Option<String>| match port.as_deref() {
        None | Some("443") | Some("80") => None,
        Some(other) => Some(other.to_string()),
    };
    default(&spec_port) == default(&url_port)
}

/// 把一份值变成「只管这一次 git」的临时候命目录 + 环境变量。
pub(crate) fn build(spec: &Spec, secret: &Value, data: &Path) -> Result<GitAuth> {
    let mut config = Vec::new();
    if spec.insecure_tls && !spec.host.starts_with("http://") {
        // 按域信任自签证书：只对这一条 `https://<host>/` 关校验，不是全局关 TLS
        //（明文 `http://` 的 host 没有证书可关，别写一条没意义的 `-c`）。
        let host = spec.host.trim_end_matches('/');
        let base = if host.starts_with("http://") || host.starts_with("https://") {
            format!("{host}/")
        } else {
            format!("https://{host}/")
        };
        config.push(format!("http.{base}.sslVerify=false"));
    }
    if spec.kind == CredentialKind::SshKey {
        let dir = TempFiles::new(data)?;
        let key = dir.0.join("id_key");
        let mut text = secret.as_str().unwrap_or_default().to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        fs::write(&key, text).map_err(|e| RepoError::Io(format!("临时 key 写不了：{e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&key, fs::Permissions::from_mode(0o600))
                .map_err(|e| RepoError::Io(format!("临时 key 权限设不了：{e}")))?;
        }
        let known_hosts = dir.0.join("known_hosts");
        fs::write(&known_hosts, "").map_err(|e| RepoError::Io(e.to_string()))?;
        let command = format!(
            "ssh -i {} -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile={}",
            sh_quote(&key.to_string_lossy()),
            sh_quote(&known_hosts.to_string_lossy()),
        );
        return Ok(GitAuth {
            config,
            env: vec![("GIT_SSH_COMMAND".to_string(), command)],
            _dir: Some(dir),
        });
    }

    let (username, password) = match spec.kind {
        CredentialKind::UserPass => (
            secret.get("user").and_then(Value::as_str).unwrap_or_default(),
            secret.get("pass").and_then(Value::as_str).unwrap_or_default(),
        ),
        // GitHub 这一路认任意非空 user + token 当密码；API 源的 token 也走同一个形状。
        _ => ("x-access-token", secret.as_str().unwrap_or_default()),
    };
    let dir = TempFiles::new(data)?;
    let askpass = dir.0.join("askpass.sh");
    fs::write(
        &askpass,
        "#!/bin/sh\n\
         # nous credential（每次出网临时生成，用完即删）。值只从环境变量读，不进 argv、不进日志。\n\
         case \"$1\" in *ser*|*Ser*) printf '%s\\n' \"$NOUS_GIT_USERNAME\" ;; *) printf '%s\\n' \"$NOUS_GIT_PASSWORD\" ;; esac\n",
    )
    .map_err(|e| RepoError::Io(format!("临时 askpass 写不了：{e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&askpass, fs::Permissions::from_mode(0o700))
            .map_err(|e| RepoError::Io(format!("临时 askpass 权限设不了：{e}")))?;
    }
    Ok(GitAuth {
        config,
        env: vec![
            ("GIT_ASKPASS".to_string(), askpass.to_string_lossy().into_owned()),
            ("NOUS_GIT_USERNAME".to_string(), username.to_string()),
            ("NOUS_GIT_PASSWORD".to_string(), password.to_string()),
        ],
        _dir: Some(dir),
    })
}

/// 一个用完即删的目录（不引 `tempfile` 作为运行依赖）。
struct TempFiles(PathBuf);

impl TempFiles {
    fn new(data: &Path) -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = data.join(".auth").join(format!("p{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| RepoError::Io(format!("凭证临时目录建不了：{e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Self(dir))
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 把文本里 URL 的 userinfo 抹掉（`https://user:tok@host/…` → `https://***@host/…`）。
///
/// 私有仓库的 token 会出现在 git 的报错里（`remote: Invalid username or password`、
/// `fatal: Authentication failed for 'https://ghp_xxx@github.com/…'`），而报错要进
/// 日志、要回给客户端 —— 那里是最容易把凭据漏出去的地方。
pub(crate) fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        // authority 到下一个 `/`、空白或行尾为止。
        let end = tail
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(tail.len());
        let (authority, after) = tail.split_at(end);
        match authority.rsplit_once('@') {
            Some((_, host)) => {
                out.push_str("***@");
                out.push_str(host);
            }
            None => out.push_str(authority),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `GIT_SSH_COMMAND` 是 shell 串：路径里有空格 / 引号得先包起来。
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 远端写没写 scheme、写没写默认端口，都要认成同一个域 —— 否则用户在凭证包里
    /// 填 `github.com`、远端是 `https://github.com/...`，注入就悄悄失效了。
    #[test]
    fn 域比较忽略_scheme_与默认端口() {
        // 真实调用形状：URL 先过 `url_host`（剥掉路径 / userinfo），再和凭证包的 host 比。
        let github = url_host("https://github.com/JoeWest9966/Nous-Library.git").unwrap();
        assert_eq!(github, "github.com");
        assert!(same_host("github.com", &github));
        assert!(same_host("https://github.com", "github.com:443"));
        assert!(same_host("GitHub.com", "github.com"));
        assert!(same_host("github.com:443", "github.com"));
        let acme = url_host("https://git.acme.internal:8443/x.git").unwrap();
        assert!(same_host("git.acme.internal:8443", &acme));
        assert!(!same_host("github.com", "gitlab.com"));
        // 非默认端口是两个不同的服务端点，不能混用凭证。
        assert!(!same_host("git.acme.internal:8443", "git.acme.internal"));
    }

    /// 私库自己那条线：远端只有 URL，凭证包按 **host** 命中。
    #[test]
    fn 私有仓库按_host_找到凭证包并生成_askpass() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let elements = tmp.path().join("elements");
        fs::create_dir_all(elements.join("packages")).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(
            elements.join("packages").join("github.json"),
            r#"{"kind":"credential","host":"github.com","ckind":"token"}"#,
        )
        .unwrap();
        crate::credentials::Store::at(&data)
            .set("github", serde_json::json!("ghp_test_token"))
            .unwrap();

        let auth = for_url("https://github.com/JoeWest9966/Nous-Library.git", &data, &elements)
            .unwrap()
            .expect("github.com 有凭证包，必须命中");
        assert!(auth.env.iter().any(|(key, _)| key == "GIT_ASKPASS"));
        assert!(auth
            .env
            .iter()
            .any(|(key, value)| key == "NOUS_GIT_PASSWORD" && value == "ghp_test_token"));

        // 没有对应 host 的包 = 匿名（老行为），不是错误。
        assert!(for_url("https://gitlab.com/o/r.git", &data, &elements).unwrap().is_none());
        // 元素库根不存在（单机本地仓）= 匿名。
        assert!(for_url("https://github.com/o/r.git", &data, &tmp.path().join("nope"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn 报错里的_凭据要打码() {
        let raw = "fatal: Authentication failed for 'https://ghp_abc123@github.com/o/r.git/'";
        let redacted = redact(raw);
        assert!(!redacted.contains("ghp_abc123"), "{redacted}");
        assert!(redacted.contains("github.com/o/r.git"), "{redacted}");
        // 没有 userinfo 的 URL 原样保留。
        assert_eq!(redact("see https://github.com/a/b"), "see https://github.com/a/b");
    }

    #[test]
    fn 从_url_里取出_host() {
        assert_eq!(url_host("https://github.com/a/b.git").as_deref(), Some("github.com"));
        assert_eq!(url_host("https://user@github.com:443/a.git").as_deref(), Some("github.com:443"));
        assert_eq!(url_host("git@github.com:a/b.git"), None);
    }
}
