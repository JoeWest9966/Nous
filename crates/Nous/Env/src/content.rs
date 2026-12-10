//! 私库路径：进程环境 → 库根 + 其余配置。
//!
//! 2026-12-08 合仓（`decisions.md`）：技能 / 提示词 / 扩展不再是三个 git 仓、三个
//! 环境变量，而是**一个内容仓** `<NOUS_LIBRARY>/<kind 目录>`。变量名和默认值仍然
//! 只有这一处真相（#63）；这里只解析路径，**不碰盘、不建目录、不 spawn**。
//!
//! - 库根：`NOUS_LIBRARY`，默认 `/opt/Nous-Library`。
//! - kind 目录名从库根的 `library.json` 读（仓自描述）；读不到就用内置默认。
//! - `NOUS_SKILLS` / `NOUS_PROMPTS` / `NOUS_EXTEND` 已删除，不做双名兼容。
//! - `NOUS_PRESETS`（`Nous-Template`）**不属于这个仓**，保持独立（拍板：绝不并入）。

use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;
use std::sync::OnceLock;

/// 内容仓根（一个 git 仓装三种内容）。
pub const LIBRARY_VAR: &str = "NOUS_LIBRARY";
pub const LIBRARY_DEFAULT: &str = "/opt/Nous-Library";

/// 内核私有数据根（上游镜像、头像、凭证、变体表、扩展垃圾站）。
///
/// 内容仓里**只放内容**：这里的东西删了能重建，不进 git。
pub const DATA_VAR: &str = "NOUS_DATA";

/// 模板私库（#60 的数据根；旧部署里写死的 presets 目录不再是事实源）。
pub const PRESETS_VAR: &str = "NOUS_PRESETS";
pub const PRESETS_DEFAULT: &str = "/opt/Nous-Template";
/// 触发器工程仓（n8qkkj 时代的 `/opt/Nous-Trigger`：一个触发器一个 cargo 项目）。
pub const TRIGGERS_VAR: &str = "NOUS_TRIGGERS";
pub const TRIGGERS_DEFAULT: &str = "/opt/Nous-Trigger";
/// 元素库（组 / 包，一份 JSON 一个元素；旧面板 `k3skws` 块的私库）。
pub const ELEMENTS_VAR: &str = "NOUS_ELEMENTS";
pub const ELEMENTS_DEFAULT: &str = "/opt/Nous-Elements";

/// 一条私库路径的配置：环境变量名 + 默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentPath {
    pub var: &'static str,
    pub default: &'static str,
}

impl ContentPath {
    /// 环境变量给了就用它（包括空串 —— 那是调用方显式说"根就是这里"），没给就用默认值。
    pub fn resolve(self) -> PathBuf {
        env::var_os(self.var)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(self.default))
    }
}

/// 内容仓里的一种内容。`key` 是 `library.json` 的键，也是 `/v1/*` 里的仓库名；
/// `dir` 是内置目录名（`library.json` 不在或没声明时兜底）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LibKind {
    pub key: &'static str,
    pub dir: &'static str,
}

pub const SKILLS: LibKind = LibKind { key: "skills", dir: "Skill" };
pub const PROMPTS: LibKind = LibKind { key: "prompts", dir: "Prompt" };
pub const EXTEND: LibKind = LibKind { key: "extend", dir: "Extension" };

/// 三种内容；顺序固定（文档、测试与装配共用这一份）。
pub const LIBRARY_KINDS: &[LibKind] = &[SKILLS, PROMPTS, EXTEND];

/// 不随内容仓走的私库（模板 / 触发器 / 元素）。
pub const OTHER_PATHS: &[ContentPath] = &[PRESETS, TRIGGERS, ELEMENTS];

pub const PRESETS: ContentPath = ContentPath { var: PRESETS_VAR, default: PRESETS_DEFAULT };
pub const TRIGGERS: ContentPath = ContentPath { var: TRIGGERS_VAR, default: TRIGGERS_DEFAULT };
pub const ELEMENTS: ContentPath = ContentPath { var: ELEMENTS_VAR, default: ELEMENTS_DEFAULT };

impl LibKind {
    /// `<NOUS_LIBRARY>/<library.json 里声明的目录名 || 内置默认>`。
    pub fn resolve(self) -> PathBuf {
        library().join(self.directory())
    }

    /// 目录名：`library.json` 的 `kinds.<key>.dir` 优先，读不到退回内置默认。
    pub fn directory(self) -> String {
        manifest()
            .kinds
            .get(self.key)
            .map(|kind| kind.dir.clone())
            .filter(|dir| !dir.is_empty())
            .unwrap_or_else(|| self.dir.to_string())
    }
}

/// 内容仓根（不校验存在性 —— 存在性由读取方判断）。
pub fn library() -> PathBuf {
    ContentPath { var: LIBRARY_VAR, default: LIBRARY_DEFAULT }.resolve()
}

/// 内核数据根。没设 `NOUS_DATA` 时回 `None`（上游镜像 / 凭证 / 变体表都无处落盘）。
pub fn data_root() -> Option<PathBuf> {
    env::var_os(DATA_VAR).map(PathBuf::from)
}

/// 类别路径最多几段（`工程/事故` = 2）；`library.json` 可覆盖。
pub fn max_category_depth() -> usize {
    manifest().categories.max_depth.unwrap_or(2)
}

/// `library.json` 里本仓知道的字段（其余原样忽略 —— 未知字段不许让内核起不来）。
#[derive(Debug, Default, serde::Deserialize)]
struct Manifest {
    #[serde(default)]
    kinds: BTreeMap<String, KindDecl>,
    #[serde(default)]
    categories: Categories,
}

#[derive(Debug, Default, serde::Deserialize)]
struct KindDecl {
    #[serde(default)]
    dir: String,
    /// 条目主文件名（`SKILL.md` / `PROMPT.md` / `index.js`）。
    ///
    /// 内核的扫描器目前按 kind 内置主文件，这里先收着，供 `GET /v1/library` 透传；
    /// 等扫描器参数化（`docs/spec` 里那一步）再真正消费它。
    #[serde(default)]
    primary: String,
    #[serde(default)]
    upstream: bool,
}

#[derive(Debug, Default, serde::Deserialize)]
struct Categories {
    #[serde(default)]
    max_depth: Option<usize>,
}

/// 读一次 `library.json` 并缓存。读不到 / 读坏 → 全默认（**不拒绝启动**：
/// 老部署没有这个文件也要能跑起来，只是拿内置目录名）。
fn manifest() -> &'static Manifest {
    static MANIFEST: OnceLock<Manifest> = OnceLock::new();
    MANIFEST.get_or_init(|| {
        let path = library().join("library.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Manifest::default();
        };
        match serde_json::from_str(&text) {
            Ok(manifest) => manifest,
            Err(error) => {
                // 这里没有 `log` 依赖（契约层不做 IO）；坏清单一句话打到 stderr，
                // 端点侧会把真实目录回给客户端，界面照样能开。
                eprintln!("library.json 不是合法 JSON（{}）：{error}", path.display());
                Manifest::default()
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_have_builtin_dirs() {
        assert_eq!(SKILLS.directory(), "Skill");
        assert_eq!(PROMPTS.directory(), "Prompt");
        assert_eq!(EXTEND.directory(), "Extension");
        assert_eq!(LIBRARY_KINDS.len(), 3);
    }

    #[test]
    fn library_root_defaults_when_env_is_unset() {
        // 测试进程里不许残留这几个变量（别的用例可能设过）。
        std::env::remove_var(LIBRARY_VAR);
        assert_eq!(library(), PathBuf::from(LIBRARY_DEFAULT));
        assert_eq!(SKILLS.resolve(), PathBuf::from("/opt/Nous-Library/Skill"));
    }

    #[test]
    fn template_is_not_part_of_the_library() {
        assert_eq!(PRESETS.default, "/opt/Nous-Template");
        assert!(OTHER_PATHS.iter().any(|path| path.default == PRESETS_DEFAULT));
        assert!(!OTHER_PATHS.iter().any(|path| path.default.contains("Library")));
    }
}
