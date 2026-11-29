//! `GET /v1/plugins/{name}/readme`：插件「人话 README」的只读口。
//!
//! 文档**不进二进制**：源码里的 `crates/<vendor>/<module>/README.md` 由 `scripts/deploy.sh`
//! 随产物发布到 `<产物目录>/docs/plugins/<module>.md`，这里运行时读盘（mtime + 长度做缓存
//! 键）。于是改文档只要同步这一个目录，不用重编译、不用发版 —— 取向见 `docs/plugins.md`
//! 规则 7 与 `decisions.md` 2026-11-24 那条。
//!
//! 目录顺序：`NOUS_DOCS_DIR`（部署脚本/运维显式指定）→ `<exe 所在目录>/docs/plugins`
//! （跟着版本目录走，回退旧版本时文档也一起回退）。
//!
//! 名字只认**盘上 `plugin.toml` 全集**（构建期生成，含依赖层的库）：不是白名单里的名字
//! 一律 404，顺带把 `..` / 绝对路径这类路径穿越挡在门外（文件名由我们拼，不接用户输入）。
//!
//! 白名单与版本都从宿主交出来的两份表里拿：
//! - [`crate::routes::Host::plugin_directory`] —— 盘上全集的 `(名字, 版本)`（端点模块与库）；
//! - [`crate::routes::Host::manifest`] —— 端点模块的清单行，只用来兜底「版本回退发行版号」。
//! 本 crate 不自己扫盘，也不自己抄名单。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::routes::ManifestLine;

/// 一页 README 的缓存：mtime + 长度没变就不重读。
struct Cached {
    stamp: (Option<SystemTime>, u64),
    markdown: String,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Cached>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 文档根目录。`NOUS_DOCS_DIR` 优先，否则跟着产物走。
pub fn docs_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("NOUS_DOCS_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("docs/plugins")))
        .unwrap_or_else(|| PathBuf::from("docs/plugins"))
}

/// 这个名字的 `(version, version_from_release)`；不在全集里 → `None`（= 404）。
///
/// 先问盘上全集（端点模块与库都在里面），再回落清单行：生成表读不到版本
/// （清单写坏了）时才走清单那份，并把「回退发行版号」如实带出去。
fn catalog_entry(
    directory: &[(&str, &str)],
    manifest: &[ManifestLine],
    module: &str,
) -> Option<(String, bool)> {
    if let Some((_, version)) = directory.iter().find(|(name, _)| *name == module) {
        return Some(((*version).to_string(), false));
    }
    manifest
        .iter()
        .find(|line| line.name == module)
        .map(|line| (line.version.clone(), line.version_from_release))
}

/// 读一页文档（带缓存）。返回 `None` = 文件不在或读不出来，由调用方决定 404 的措辞。
fn read_doc(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp = (meta.modified().ok(), meta.len());
    if let Some(cached) = cache().lock().ok()?.get(path) {
        if cached.stamp == stamp {
            return Some(cached.markdown.clone());
        }
    }
    let markdown = std::fs::read_to_string(path).ok()?;
    cache().lock().ok()?.insert(
        path.to_path_buf(),
        Cached {
            stamp,
            markdown: markdown.clone(),
        },
    );
    Some(markdown)
}

/// `GET /v1/plugins/{name}/readme`
///
/// 200：`{ module, version, markdown, bytes }`（取不到插件版本时另带 `versionSource: "release"`）。
/// 404 `unknown_module`：名字不在盘上 `plugin.toml` 全集（拼错、或不是插件）。
/// 404 `readme_not_installed`：全集里有，但产物里没带这份文档（部署漏同步 / 老产物）。
pub fn readme(directory: &[(&str, &str)], manifest: &[ManifestLine], name: &str) -> Response {
    let root = docs_root();
    let Some((version, fallback)) = catalog_entry(directory, manifest, name) else {
        return not_found(
            "unknown_module",
            name,
            format!("`{name}` 不在盘上 plugin.toml 全集里"),
        );
    };
    let path = root.join(format!("{name}.md"));
    let Some(markdown) = read_doc(&path) else {
        return not_found(
            "readme_not_installed",
            name,
            format!(
                "产物里没有这份文档：{}（跑 scripts/deploy.sh --docs-only 同步）",
                path.display()
            ),
        );
    };
    let mut body = serde_json::json!({
        "module": name,
        // #93：与 `/v1/capabilities` 同一张生成表 —— 文档所属的也是**这个插件自己的**版本。
        "version": version,
        "markdown": markdown,
        "bytes": markdown.len(),
    });
    // 回退不静默：与 capabilities 一样把「这个数是发行版号」说出来。
    if fallback {
        body["versionSource"] = serde_json::json!("release");
    }
    Json(body).into_response()
}

fn not_found(code: &str, module: &str, hint: String) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "error": code,
            "module": module,
            "hint": hint,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::catalog_entry;
    use crate::routes::ManifestLine;

    fn line(name: &'static str, version: &str, fallback: bool) -> ManifestLine {
        ManifestLine {
            name,
            reason: None,
            layer: "app",
            kind: "编译期",
            required: false,
            crate_name: "—",
            description: "",
            version: version.to_string(),
            vendor: None,
            version_from_release: fallback,
        }
    }

    /// 盘上全集优先：端点模块和库都从这里拿版本，且**不是**「回退发行版号」。
    #[test]
    fn directory_entry_wins_and_is_not_a_release_fallback() {
        let dir = [("sessions", "0.4.0"), ("durable", "0.2.0")];
        assert_eq!(
            catalog_entry(&dir, &[], "durable"),
            Some(("0.2.0".to_string(), false)),
            "库也在盘上全集里 —— 这正是 #97 任务 A 要放开的那一段"
        );
    }

    /// 生成表读不到（清单写坏了）才回落清单行，并把回退如实带出去。
    #[test]
    fn manifest_line_is_only_a_fallback_and_keeps_the_flag() {
        let dir: [(&str, &str); 0] = [];
        assert_eq!(
            catalog_entry(&dir, &[line("sessions", "0.1.99", true)], "sessions"),
            Some(("0.1.99".to_string(), true))
        );
    }

    #[test]
    fn unknown_name_has_no_entry() {
        let dir = [("sessions", "0.4.0")];
        assert_eq!(catalog_entry(&dir, &[], "not-a-plugin"), None);
        assert_eq!(catalog_entry(&dir, &[], ""), None);
    }
}
