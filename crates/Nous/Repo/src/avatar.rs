//! #101 订阅源头像：GitHub owner 的取图与缓存（`data/avatars/<owner>.png`）。
//!
//! 两处用它：订阅（[`crate::Upstream::subscribe`]）时顺手取一张落盘，以及
//! `GET …/upstream/avatar?owner=` 代理回字节。
//!
//! **取失败不是错误**：没头像的技能源照常订阅，只是 `sources.json` 那行没有 `avatar` 键；
//! 客户端之后问端点还有机会补上。
//!
//! SSRF 防线也在这一层：请求地址永远只有 `{base}/<owner>.png?size=64` 这一个模板，
//! owner 先过 [`clean_owner`] 白名单，**永远不进域名 / 协议位**。base 只有测试会改
//! （宿主注入），生产恒为 `https://github.com`。

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{RepoError, Result};

/// 生产唯一的头像上游。GitHub 会 302 到 `avatars.githubusercontent.com`，客户端跟随。
const DEFAULT_BASE: &str = "https://github.com";

/// `git@host:owner/repo` 那种写法；https 那半用 [`DEFAULT_BASE`]，同一处事实不写两遍。
const DEFAULT_SSH_PREFIX: &str = "git@github.com:";

/// 一张头像别拖住请求队列：5s 拿不到就当作「没有头像」。
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// 64px 的 PNG 撑死几 KB；超过这个数回来的不是头像（广告页 / 错误页），不落盘。
const MAX_BYTES: usize = 1024 * 1024;

/// 回包的缓存有效期（秒）：一周。客户端拿一次就别天天问。
pub const CACHE_CONTROL: &str = "max-age=604800";

/// GitHub 的 owner 名：字母数字 + 连字符，最长 39，不许以连字符开头。
///
/// 这是 **SSRF 白名单**，不是格式洁癖里的一条：过了这一关，owner 只可能出现在
/// 路径的最后一段，拼不进域名和协议。
pub fn clean_owner(owner: &str) -> Result<&str> {
    let owner = owner.trim();
    if owner.is_empty()
        || owner.len() > 39
        || owner.starts_with('-')
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(RepoError::BadRequest(format!(
            "头像的 owner 只能是字母、数字、连字符（≤39 字）：{owner}"
        )));
    }
    Ok(owner)
}

/// 从订阅地址里认出 GitHub owner。**只认两种写法**：
/// `https://github.com/<owner>/<repo>` 与 `git@github.com:<owner>/<repo>`。
///
/// 内网 http(s) / ssh 地址一律 `None` —— 那种源没有头像可谈，也不该让引擎去出网。
pub fn owner_from_url(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url
        .strip_prefix(DEFAULT_BASE)
        .and_then(|rest| rest.strip_prefix('/'))
        .or_else(|| url.strip_prefix(DEFAULT_SSH_PREFIX))?;
    // 必须是 `<owner>/<repo>` 两个段：`https://github.com/owner` 是主页，不是源。
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    if parts.next().is_none_or(str::is_empty) {
        return None;
    }
    clean_owner(owner).ok().map(str::to_string)
}

/// `data/avatars/`：头像缓存的落点（跟 `data/upstream/` 同一个 data 根）。
pub fn dir(data: &Path) -> PathBuf {
    data.join("avatars")
}

fn cache_path(data: &Path, owner: &str) -> PathBuf {
    // 文件名用小写：GitHub 的 owner 不区分大小写，同一个 owner 只该攒一份文件。
    dir(data).join(format!("{}.png", owner.to_ascii_lowercase()))
}

/// 缓存命中：盘上有就直接给字节（**不出网**）。
pub fn cached(data: &Path, owner: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(cache_path(data, owner)).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

/// 头像字节：**缓存优先**，没有就去取一次并落盘；取不到给 `None`（调用方回 404）。
pub async fn bytes(data: &Path, base: Option<&str>, owner: &str) -> Option<Vec<u8>> {
    if let Some(bytes) = cached(data, owner) {
        return Some(bytes);
    }
    let bytes = fetch(base, owner).await?;
    // 落盘失败不影响这一次回包（缓存是加速，不是真相）；下次再取也就是多一次出网。
    let _ = write_cache(data, owner, &bytes);
    Some(bytes)
}

async fn fetch(base: Option<&str>, owner: &str) -> Option<Vec<u8>> {
    let base = base.unwrap_or(DEFAULT_BASE).trim_end_matches('/');
    let url = format!("{base}/{owner}.png?size=64");
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .user_agent("nous-app")
        .build()
        .ok()?;
    let response = client.get(&url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return None;
    }
    Some(bytes.to_vec())
}

/// 写到 `data/avatars/<owner>.png`：先写临时文件再改名，半个文件不会被当缓存读走。
fn write_cache(data: &Path, owner: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir(data))?;
    let path = cache_path(data, owner);
    let tmp = dir(data).join(format!(
        ".{}.png-tmp-{}",
        owner.to_ascii_lowercase(),
        std::process::id()
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_only_from_github_urls() {
        assert_eq!(
            owner_from_url("https://github.com/mattpocock/skills").as_deref(),
            Some("mattpocock")
        );
        assert_eq!(
            owner_from_url("https://github.com/obaiz/skills.git").as_deref(),
            Some("obaiz")
        );
        assert_eq!(
            owner_from_url("git@github.com:JoeWest9966/Nous.git").as_deref(),
            Some("JoeWest9966")
        );
        // 内网 / 别的托管 / 本地路径都不算：没有头像可谈，也不该出网。
        assert_eq!(owner_from_url("http://192.168.1.7/skills.git"), None);
        assert_eq!(owner_from_url("https://gitlab.com/owner/repo"), None);
        assert_eq!(owner_from_url("ssh://git@github.com/owner/repo"), None);
        // 少了 repo 段的是主页，不是源；这种地址没有 owner 可谈。
        assert_eq!(owner_from_url("https://github.com/owner"), None);
        assert_eq!(owner_from_url("https://github.com/owner/"), None);
        assert_eq!(owner_from_url("/opt/Nous-skills"), None);
    }

    #[test]
    fn clean_owner_is_the_ssrf_whitelist() {
        assert!(clean_owner("mattpocock").is_ok());
        for bad in [
            "",
            " ",
            "a/b",
            "a@b",
            "../../etc/passwd",
            "a.b",
            "-owner",
            "x".repeat(40).as_str(),
        ] {
            assert!(clean_owner(bad).is_err(), "{bad:?} 必须挡掉");
        }
    }
}
