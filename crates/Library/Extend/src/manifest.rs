//! 清单装载与产物校验（spec ch8）。
//!
//! 装载前四项一次跑完：**哈希**（改一字节即拒，EX-48）、**target triple**（在兼容列表里即通过，
//! 不是相等，EX-50）、**protocol**（握手时对，EX-06）、**清单字段**（EX-02 / EX-03 / EX-05）。

use std::path::{Path, PathBuf};

use nous_ext_sdk::manifest::Manifest;
use serde_json::Value;

use crate::config::RuntimeConfig;
use crate::error::{ExtError, ExtResult};
use crate::sha256;

/// 一份加载好的清单。
#[derive(Debug, Clone)]
pub struct LoadedManifest {
    pub manifest: Manifest,
    pub raw: Value,
    pub dir: PathBuf,
    /// 清单文件的 SHA-256（审计里的 `manifestHash`）。
    pub hash: String,
}

/// 产物的来源三项 + 装载校验要的字段。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactMeta {
    pub hash: String,
    pub built_from: String,
    pub build_machine: String,
    pub protocol: u32,
    pub triple: String,
}

impl ArtifactMeta {
    pub fn parse(raw: &Value) -> Option<Self> {
        Some(Self {
            hash: raw.get("hash")?.as_str()?.to_string(),
            built_from: raw
                .get("builtFrom")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            build_machine: raw
                .get("buildMachine")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            protocol: raw.get("protocol").and_then(Value::as_u64).unwrap_or(0) as u32,
            triple: raw
                .get("triple")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }
}

impl LoadedManifest {
    /// 从扩展目录读 `nous.json` 并校验。
    pub fn load(dir: &Path) -> ExtResult<Self> {
        let path = dir.join("nous.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|error| ExtError::Spawn(format!("read {}: {error}", path.display())))?;
        let raw: Value = serde_json::from_str(&text)
            .map_err(|error| ExtError::Spawn(format!("parse {}: {error}", path.display())))?;
        let manifest = match Manifest::parse(&raw) {
            Ok(manifest) => manifest,
            Err(problems) => {
                // 先问「是不是 TS 时代的 JS 插件」再报字段问题：后者会把读者引向
                // 「改 JSON」，而 JS 插件根本不在新运行时的装载形态里。
                return Err(if nous_ext_sdk::manifest::legacy_js_shape(&raw) {
                    ExtError::LegacyJsExtension
                } else {
                    ExtError::Manifest(problems)
                });
            }
        };
        if manifest.is_empty() {
            return Err(ExtError::EmptyExtension);
        }
        Ok(Self {
            manifest,
            raw,
            dir: dir.to_path_buf(),
            hash: sha256::hex(text.as_bytes()),
        })
    }
}

/// 扫一个根目录：一个子目录一个扩展。顺序按目录名（确定性）。
/// 私库根下**不是扩展**的目录名（运行时自己要用）。
///
/// `data/` / `trash` 尤其要紧：老部署把变体绑定表放在 `<ext-root>/data/extensions.local.json`、
/// 垃圾站放在 `data/` 下（见 `server::repos::variant_tables_from_env`）。2026-12-08 合仓后
/// 状态都搬到 `NOUS_DATA`，但升级前的目录还在盘上；不排除它，页面上会凭空多一条
/// 「加载失败：read …/data/nous.json: No such file」——把运行时的数据目录当成坏插件，
/// 最容易把人引去查插件本身。
pub const RESERVED_DIRS: &[&str] = &["data", "artifacts", "trash"];

pub fn scan(root: &Path) -> Vec<(PathBuf, ExtResult<LoadedManifest>)> {
    let mut out = Vec::new();
    walk(root, 0, nous_env::max_category_depth(), &mut out);
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

/// 合仓后扩展可以住在类别目录里（`工具/搜索/<name>`）：有 `nous.json` 的目录
/// = 一条扩展；没有的就是类别目录，最多再下 `max` 层。点开头目录 / 保留目录跳过。
fn walk(dir: &Path, depth: usize, max: usize, out: &mut Vec<(PathBuf, ExtResult<LoadedManifest>)>) {
    let Ok(read_dir) = std::fs::read_dir(dir) else { return };
    let mut dirs: Vec<PathBuf> = read_dir
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        // 私库根的 .git（以及其它点开头目录）不是扩展，不许当装载失败项上报。
        .filter(|path| !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.')))
        .filter(|path| {
            !path
                .file_name()
                .is_some_and(|name| RESERVED_DIRS.contains(&name.to_string_lossy().as_ref()))
        })
        .collect();
    dirs.sort();
    for path in dirs {
        if path.join("nous.json").is_file() {
            let loaded = LoadedManifest::load(&path);
            out.push((path, loaded));
        } else if depth < max {
            walk(&path, depth + 1, max, out);
        }
    }
}

/// 装载后的产物：二进制路径 + 元数据。
#[derive(Debug, Clone)]
pub struct Artifact {
    pub path: PathBuf,
    pub meta: ArtifactMeta,
}

/// 按清单里的产物名解析并校验产物。
///
/// 目录形状两种都认：
/// - `<artifacts>/<file>` —— 直接把二进制放在那里（样例/开发）；
/// - `<artifacts>/<file>/current -> versions/<version>` —— 原子切换装出来的（spec 8.3）。
pub fn resolve_artifact(config: &RuntimeConfig, manifest: &Manifest) -> ExtResult<Artifact> {
    let base = config.artifacts_dir.join(&manifest.file);
    let (path, meta_path) = if base.is_dir() {
        let current = base.join("current");
        let resolved = std::fs::read_link(&current).unwrap_or_else(|_| PathBuf::from("current"));
        let path = if resolved.is_absolute() {
            resolved
        } else {
            base.join(resolved)
        };
        (path.join(&manifest.file), path.join("meta.json"))
    } else {
        (base, config.artifacts_dir.join(format!("{}.json", manifest.file)))
    };

    let meta_text = std::fs::read_to_string(&meta_path)
        .map_err(|error| ExtError::Spawn(format!("read {}: {error}", meta_path.display())))?;
    let meta_value: Value = serde_json::from_str(&meta_text)
        .map_err(|error| ExtError::Spawn(format!("parse {}: {error}", meta_path.display())))?;
    let meta = ArtifactMeta::parse(&meta_value)
        .ok_or_else(|| ExtError::Spawn(format!("{} 缺 hash", meta_path.display())))?;

    // ① 哈希：改一字节就拒，不重试、不降级。
    let bytes = std::fs::read(&path)
        .map_err(|error| ExtError::Spawn(format!("read {}: {error}", path.display())))?;
    let actual = sha256::hex(&bytes);
    if actual != meta.hash {
        return Err(ExtError::HashMismatch {
            expected: meta.hash.clone(),
            actual,
        });
    }

    // ② target triple：在兼容列表里即通过（不是相等）。
    if !meta.triple.is_empty()
        && !config
            .host_triples
            .iter()
            .any(|triple| triple == &meta.triple)
    {
        return Err(ExtError::TripleNotCompatible {
            triple: meta.triple.clone(),
            accepted: config.host_triples.clone(),
        });
    }

    Ok(Artifact { path, meta })
}

#[cfg(test)]
mod loader_tests {
    use super::*;
    use crate::error::ExtError;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nous-ext-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// 盘上真实的 TS 时代清单：load 必须报 `LegacyJsExtension`，不是 `Manifest(..)`。
    /// 报错文案要把「JS 插件」和「需按 SDK 重写」都说到，别只说缺字段。
    #[test]
    fn legacy_js_manifest_reports_legacy_not_missing_field() {
        let dir = scratch("legacy");
        std::fs::write(
            dir.join("nous.json"),
            r#"{"name":"skills","version":"0.2.0","file":"index.js","entry":"createSkills","sections":["skills"],"default":true,"summary":"s","category":["工具"]}"#,
        )
        .expect("write");
        let error = LoadedManifest::load(&dir).expect_err("老 JS 清单必须拒载");
        assert!(
            matches!(error, ExtError::LegacyJsExtension),
            "报成 Manifest(..) 会把人引去改 JSON：{error:?}"
        );
        let text = error.to_string();
        assert!(text.contains("legacy-js"), "{text}");
        assert!(text.contains("nous-ext-sdk"), "要指出重写方向：{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 运行时的数据目录（`data/` 放变体绑定表）不许被当成一条扩展 ——
    /// 它会以「读不到 nous.json」的样子冒充坏插件。合仓后扩展还可以住在类别目录
    /// （`工具/搜索/x`）：扫描得下两层，否则类别目录里的扩展永远装不上。
    #[test]
    fn runtime_data_dir_is_not_an_extension_and_category_dirs_are_walked() {
        let root = scratch("scan-reserved");
        std::fs::create_dir_all(root.join("data")).expect("mkdir data");
        std::fs::write(root.join("data/extensions.local.json"), "{}").expect("write");
        std::fs::create_dir_all(root.join("real")).expect("mkdir real");
        std::fs::write(
            root.join("real/nous.json"),
            r#"{"name":"real","version":"0.1.0","protocol":1,"file":"real","entry":"real","sections":[{"key":"a","tag":"a"}]}"#,
        )
        .expect("write");
        // 两层类别目录里的扩展：`工具/搜索/x`。
        std::fs::create_dir_all(root.join("工具/搜索/x")).expect("mkdir nested");
        std::fs::write(
            root.join("工具/搜索/x/nous.json"),
            r#"{"name":"x","version":"0.1.0","protocol":1,"file":"x","entry":"x","sections":[{"key":"a","tag":"a"}]}"#,
        )
        .expect("write");
        let mut rels: Vec<String> = scan(&root)
            .into_iter()
            .map(|(dir, _)| {
                dir.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        rels.sort();
        assert_eq!(
            rels,
            vec!["real".to_string(), "工具/搜索/x".to_string()],
            "data/ 不是扩展；类别目录里的扩展扫得出来"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 缺字段但不是老形状（比如漏了 protocol 的普通笔误）仍按清单问题报。
    #[test]
    fn plain_missing_field_stays_manifest_error() {
        let dir = scratch("plain");
        std::fs::write(
            dir.join("nous.json"),
            r#"{"name":"x","version":"0.1.0","file":"bin","entry":"x","sections":[{"key":"a","tag":"a"}]}"#,
        )
        .expect("write");
        let error = LoadedManifest::load(&dir).expect_err("缺 protocol 必须拒载");
        assert!(matches!(error, ExtError::Manifest(_)), "{error:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
