//! #77 接缝 A · 上游追踪的公共 API：sources / mirror / check / pin / sync / tree / file / copy / adopt。
//!
//! 测试用两个本地临时 git 仓模拟「上游」与「我们」；唯一的远端动作是显式的
//! `refresh` / `check` / `sync`，打开概览端点只认已存在的镜像缓存，不联网。

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::error::{RepoError, Result};
use crate::files::safe_path;
use crate::git;

const CHECK_FILE: &str = ".git/nous-check.json";
const SOURCES_FILE: &str = "sources.json";

/// 一条订阅。`version` 是「认的 commit」，只由 pin / sync（及首拉基线）写。
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<SourceVersion>,
}

/// 人认的版本：commit 是主键，at 是钉住时刻（ISO-8601）。
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct SourceVersion {
    pub commit: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize)]
struct SourcesFile {
    v: u32,
    sources: Vec<Source>,
}

/// 概览的一行：三个版本（远端 / 镜像 / 认的）分开摆，不合并成一个。
#[derive(Debug, Clone, Serialize)]
pub struct UpstreamStatus {
    #[serde(flatten)]
    pub source: Source,
    pub mirror: &'static str,
    pub mirror_head: Option<String>,
    #[serde(rename = "pinned")]
    pub pinned_commit: Option<String>,
    pub newer: bool,
    pub drift: bool,
    pub bytes: u64,
    pub entries: usize,
    pub check: Option<CheckCache>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct CheckCache {
    pub head: String,
    pub at: String,
    /// 这一次检查里，**每条导入过的技能**相对远端 HEAD 变没变。
    /// 空表 = 没比（镜像没拉 / 拉不到那个 commit / 老版本的内核写的缓存）。
    #[serde(default)]
    pub skills: Vec<CheckSkill>,
}

/// 一条导入过的技能在「这次检查」里的结论。**逐条口径**，不是按源。
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct CheckSkill {
    /// 本地技能目录名（仓根下那一个）。
    pub name: String,
    /// 上游仓内路径（含 prefix）。
    pub path: String,
    /// `same` = 远端那一版和本地逐文件一样；`changed` = 至少一个文件不一样。
    pub state: String,
}

/// `GET …/upstream/states` 的一行：这条技能现在到底什么状态。
///
/// 这是列表行挂 chip 的唯一依据 —— 别拿「源有新提交」冒充「这条变了」。
#[derive(Debug, Clone, Serialize)]
pub struct SkillState {
    pub name: String,
    pub source: String,
    pub path: String,
    /// 本地 vs 镜像里那一版：`same` / `drift` / `unknown`（没镜像、路径对不上）。
    pub local: String,
    /// 本地 vs **远端最新**：`changed` / `same` / `unknown`（还没检查过，或拉不到那个 commit）/
    /// `orphan`（脚标指向的源已经不在订阅表里）。
    ///
    /// `orphan` 不是错误，是**这一条还躺在技能库里、但没人给它比了**。它必须照常出现在
    /// `skills[]` 里：静默蒸发 = 界面没 chip、治理页看不见，手改过 `nous.json` 的孤儿永远不修。
    pub remote: String,
}

/// `POST …/upstream/purge` 的回执：删掉镜像目录，**订阅表与已导入技能都不动**。
#[derive(Debug, Clone, Serialize)]
pub struct PurgeResult {
    pub name: String,
    /// `false` = 本来就没有镜像（第二次 purge、或从来没 refresh 过）。也是成功。
    pub removed: bool,
    /// 这次真的删掉的字节数；`removed:false` 时是 0。
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeItem {
    pub path: String,
    pub sha: String,
    pub mode: String,
    pub size: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpstreamFile {
    pub path: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ComparedFile {
    pub path: String,
    pub state: &'static str,
    pub size: usize,
}

/// `POST /v1/repos/skills/upstream/preview` 的回包：**订之前先看货**。
///
/// 只读一次远端：`git clone --depth=1 --no-checkout` 进 `data/preview/`，数完就删 ——
/// 不订阅、不写 `sources.json`、不占盘。目录里有几个 `SKILL.md`、多大，就这些。
#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub url: String,
    pub branch: String,
    pub head: String,
    pub prefix: String,
    /// 含 `SKILL.md` 的目录数（= 能导入几条）。
    pub entries: usize,
    /// 这些目录的文件总字节数。
    pub bytes: u64,
    pub homes: Vec<PreviewHome>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewHome {
    /// 仓内相对路径（含 prefix），如 `skills/research`。
    pub home: String,
    pub files: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdoptResult {
    pub name: String,
    pub files: Vec<String>,
    pub foot: Option<String>,
}

pub struct Upstream {
    /// 技能私库根：`sources.json` 住在这里，是内容，不进内核库。
    root: PathBuf,
    /// `data/upstream/<name>/` 镜像根：缓存，删了下次 refresh 重建。
    data: PathBuf,
}

/// 目录名用的短指纹：只做「同址同分支落同一个槽」的去重，不是安全边界。
fn short_hash(value: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn clean_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > 32
        || !name.as_bytes()[0].is_ascii_lowercase()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(RepoError::BadRequest(format!("上游名只认小写字母、数字、点、下划线、连字符，≤32 字：{name}")));
    }
    Ok(name)
}

fn clean_git_arg(label: &str, value: Option<&str>) -> Result<Option<String>> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => {
            if !v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'+' | b'@' | b':' | b'~'))
                || v.contains("..")
            {
                return Err(RepoError::BadRequest(format!("{label} 不合法：{v}")));
            }
            Ok(Some(v.to_string()))
        }
    }
}

fn clean_rel(label: &str, value: &str) -> Result<String> {
    let value = value.trim().trim_matches('/');
    if value.is_empty() {
        return Ok(String::new());
    }
    for part in value.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(RepoError::BadRequest(format!("{label} 只能是仓内相对路径：{value}")));
        }
    }
    Ok(value.to_string())
}

fn validate_source(raw: &Source) -> Result<Source> {
    let name = clean_name(&raw.name)?.to_string();
    let url = raw.url.trim().to_string();
    if url.is_empty() || url.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(RepoError::BadRequest(format!("{name}: url 不能空，也不能有空白")));
    }
    let local = url.starts_with('/');
    if !local
        && !["https://", "http://", "ssh://", "git://", "file://"]
            .iter()
            .any(|p| url.starts_with(p))
        && !url.contains('@')
    {
        return Err(RepoError::BadRequest(format!("{name}: 认不出这个地址：{url}")));
    }
    let branch = clean_git_arg("branch", raw.branch.as_deref())?;
    let prefix = clean_git_arg("prefix", raw.prefix.as_deref())?;
    let version = match &raw.version {
        None => None,
        Some(v) => {
            let commit = clean_git_arg("version.commit", Some(&v.commit))?.unwrap_or_default();
            if !(7..=40).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(RepoError::BadRequest(format!("{name}: version 要是一个 7-40 位 commit sha")));
            }
            Some(SourceVersion { commit, at: v.at.clone() })
        }
    };
    Ok(Source { name, url, branch, prefix, version })
}

impl Upstream {
    pub fn open(root: impl AsRef<Path>, data: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().canonicalize().map_err(|e| RepoError::InvalidPath(e.to_string()))?;
        let data = data.as_ref().canonicalize().map_err(|e| RepoError::InvalidPath(e.to_string()))?;
        if !root.is_dir() || !data.is_dir() {
            return Err(RepoError::InvalidPath("私库根与 data 根都必须是目录".into()));
        }
        Ok(Self { root, data })
    }

    /// `sources.json` 不存在 = 没订阅任何人（不是错误）；读坏 = 400，不装作空清单。
    pub fn sources(&self) -> Result<Vec<Source>> {
        let path = self.root.join(SOURCES_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(RepoError::Io(e.to_string())),
        };
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| RepoError::BadRequest(format!("sources.json 不是合法 JSON：{e}")))?;
        let list = value.get("sources").and_then(|v| v.as_array()).ok_or_else(|| {
            RepoError::BadRequest("sources.json 缺 sources 数组".into())
        })?;
        let mut sources = Vec::new();
        for item in list {
            let raw: Source = serde_json::from_value(item.clone())
                .map_err(|e| RepoError::BadRequest(format!("sources.json 的一条订阅不合法：{e}")))?;
            sources.push(validate_source(&raw)?);
        }
        Self::check_duplicates(&sources)?;
        Ok(sources)
    }

    /// 读整份 `sources.json`（`{v, sources}`）——GET 端点原样吐出，不吞 `v`。
    pub fn sources_doc(&self) -> Result<serde_json::Value> {
        let sources = self.sources()?;
        Ok(serde_json::json!({ "v": 1u32, "sources": sources }))
    }

    /// 整份替换。写盘不提交：加一个上游也是内容，得走 `/commit` 才进历史。
    pub fn write_sources(&self, sources: &[Source]) -> Result<Vec<Source>> {
        let sources: Vec<Source> = sources.iter().map(validate_source).collect::<Result<_>>()?;
        Self::check_duplicates(&sources)?;
        let path = safe_path(&self.root, SOURCES_FILE)?;
        let body = serde_json::to_string_pretty(&SourcesFile { v: 1, sources: sources.clone() })
            .map_err(|e| RepoError::Io(e.to_string()))?;
        let tmp = self.root.join(format!(".sources-tmp-{}", std::process::id()));
        fs::write(&tmp, format!("{body}\n")).map_err(|e| RepoError::Io(e.to_string()))?;
        fs::rename(&tmp, &path).map_err(|e| RepoError::Io(e.to_string()))?;
        Ok(sources)
    }

    fn check_duplicates(sources: &[Source]) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for source in sources {
            if !seen.insert(source.name.as_str()) {
                return Err(RepoError::BadRequest(format!("sources.json 里 {} 出现了两次", source.name)));
            }
        }
        Ok(())
    }

    fn source(&self, name: &str) -> Result<Source> {
        let name = clean_name(name)?;
        self.sources()?
            .into_iter()
            .find(|s| s.name == name)
            .ok_or_else(|| RepoError::BadRequest(format!("没有订阅「{name}」这个上游")))
    }

    fn mirror(&self, name: &str) -> Result<PathBuf> {
        let root = self.data.join("upstream").join(clean_name(name)?);
        if root.join(".git").is_dir() {
            Ok(root)
        } else {
            Err(RepoError::BadRequest(format!("{name}: 还没拉过镜像 —— 先 refresh")))
        }
    }

    /// 只拉已有镜像；没有就 clone 一份带 sparse checkout 的工作树。不改 `version`。
    pub fn refresh(&self, name: &str) -> Result<String> {
        let source = self.source(name)?;
        let dir = self.data.join("upstream").join(&source.name);
        if !dir.join(".git").is_dir() {
            if dir.exists() {
                fs::remove_dir_all(&dir).map_err(|e| RepoError::Io(e.to_string()))?;
            }
            fs::create_dir_all(dir.parent().unwrap()).map_err(|e| RepoError::Io(e.to_string()))?;
            git::git_ok(&self.data, &["clone", "--quiet", "--depth=1", "--no-checkout", &source.url, dir.to_str().unwrap()])?;
        }
        let branch = {
            let candidates = [source.branch.as_deref(), Some("main"), Some("master")];
            let mut found = None;
            for candidate in candidates.into_iter().flatten() {
                if git::git_ok(&dir, &["show-ref", "--verify", &format!("refs/remotes/origin/{candidate}")]).is_ok() {
                    found = Some(candidate.to_string());
                    break;
                }
            }
            found.ok_or_else(|| RepoError::BadRequest(format!("{}: 镜像里没有可用分支", source.name)))?
        };
        git::git_ok(&dir, &["fetch", "--quiet", "--prune", "origin", "+refs/heads/*:refs/remotes/origin/*"])?;
        git::git_ok(&dir, &["checkout", "--quiet", "--force", &branch])?;
        git::git_ok(&dir, &["reset", "--hard", "--quiet", &format!("origin/{branch}")])?;
        self.sparse(&dir, &source)?;
        // 首拉顺手记基线：这是唯一一次非 pin 写 version。
        if source.version.is_none() {
            let head = self.head(&dir, &source)?;
            self.write_version(&source.name, &head)?;
        }
        self.head(&dir, &source)
    }

    fn sparse(&self, dir: &Path, source: &Source) -> Result<()> {
        let head = self.head(dir, source)?;
        let out = git::git_ok(dir, &["ls-tree", "-r", "-z", &head])?;
        let mut homes = std::collections::BTreeSet::new();
        for row in out.split('\0').filter(|r| !r.is_empty()) {
            let path = row.split_once('\t').map(|(_, p)| p).unwrap_or(row);
            if !path.ends_with("/SKILL.md") {
                continue;
            }
            let home = &path[..path.len() - "/SKILL.md".len()];
            if home.is_empty() || home.split('/').any(|p| p.starts_with('.')) {
                continue;
            }
            if let Some(prefix) = &source.prefix {
                if home != prefix && !home.starts_with(&format!("{prefix}/")) {
                    continue;
                }
            }
            homes.insert(home.to_string());
        }
        let mut args = vec!["sparse-checkout", "set", "--no-cone"];
        let patterns: Vec<String> = if homes.is_empty() {
            vec!["/.nous-no-skills/".into()]
        } else {
            homes.iter().map(|h| format!("/{h}/")).collect()
        };
        args.extend(patterns.iter().map(String::as_str));
        git::git_ok(dir, &args)?;
        Ok(())
    }

    fn head(&self, dir: &Path, source: &Source) -> Result<String> {
        let mut refs = vec!["HEAD".to_string()];
        if let Some(branch) = &source.branch {
            refs.insert(0, format!("refs/heads/{branch}"));
        }
        for reference in refs {
            if let Ok(out) = git::git_ok(dir, &["rev-parse", &format!("{reference}^{{commit}}")]) {
                if let Some(head) = as_commit(&out) {
                    return Ok(head);
                }
            }
        }
        Err(RepoError::BadRequest(format!("{}: 找不到镜像 HEAD", source.name)))
    }

    fn write_version(&self, name: &str, commit: &str) -> Result<String> {
        let mut sources = self.sources()?;
        let target = sources.iter_mut().find(|s| s.name == name).ok_or_else(|| {
            RepoError::BadRequest(format!("没有订阅「{name}」这个上游"))
        })?;
        target.version = Some(SourceVersion {
            commit: commit.to_string(),
            at: chrono_like_now(),
        });
        self.write_sources(&sources)?;
        Ok(commit.to_string())
    }

    /// `pin` 是日常唯一写 `version` 的入口（首拉基线除外）。
    pub fn pin(&self, name: &str, commit: Option<&str>) -> Result<String> {
        let source = self.source(name)?;
        let commit = match clean_git_arg("commit", commit)? {
            Some(commit) => commit.to_lowercase(),
            None => self.head(&self.mirror(name)?, &source)?,
        };
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RepoError::BadRequest("pin 的 commit 必须是 40 位 sha".into()));
        }
        self.write_version(name, &commit)
    }

    /// `check` 只问 refs 并写缓存，不下载任何对象、不改镜像文件。
    pub fn check(&self, name: Option<&str>) -> Result<Vec<CheckCache>> {
        let sources = match name {
            Some(name) => vec![self.source(name)?],
            None => self.sources()?,
        };
        let mut out = Vec::new();
        for source in sources {
            let dir = self.mirror(&source.name)?;
            let raw = git::git_ok(&self.root, &["ls-remote", &source.url])?;
            let head = remote_head(&raw, source.branch.as_deref()).ok_or_else(|| {
                RepoError::BadRequest(format!("{}: 远端一个 ref 都没读出来", source.name))
            })?;
            let cache = CheckCache { head: head.clone(), at: chrono_like_now(), skills: self.states_against(&source.name, &dir, &head) };
            let path = dir.join(CHECK_FILE);
            fs::write(&path, serde_json::to_string_pretty(&cache).unwrap_or_default())
                .map_err(|e| RepoError::Io(e.to_string()))?;
            out.push(cache);
        }
        Ok(out)
    }

    /// 技能仓根下**导入过**的那些技能：`(本地目录名, 源名, 上游路径)`。
    ///
    /// 判据只有一个：它自己的 `nous.json` 里有 `upstream` 脚标。自建技能没有，不该进这张表
    /// （「没导入过」和「导入过但没变」在界面上长得不一样）。
    fn adopted_skills(&self) -> Vec<(String, String, String)> {
        let Ok(entries) = fs::read_dir(&self.root) else { return Vec::new() };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !path.is_dir() || dir_name.starts_with('.') {
                continue;
            }
            let Some(foot) = fs::read_to_string(path.join("nous.json")).ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .and_then(|v| v.get("upstream").and_then(|s| s.as_str()).map(str::to_string))
            else {
                continue;
            };
            // 脚标长这样：`mattpocock/research@7f3a1c2`（源名里不允许 `/`，所以先切第一个 `/`）。
            let Some((source, rest)) = foot.split_once('/') else { continue };
            let home = rest.split('@').next().unwrap_or(rest).to_string();
            if source.is_empty() || home.is_empty() {
                continue;
            }
            out.push((dir_name.to_string(), source.to_string(), home));
        }
        out.sort();
        out
    }

    /// 逐条比「**我们这一版**（镜像 HEAD 那棵树）vs 远端最新那棵树」。
    ///
    /// 为什么不是比本地：本地的改动是 `local` 那一列的事。拿本地比远端，
    /// 你在技能里加一句笔记，引擎就会报「上游有新提交」—— 那是假警报。
    fn states_against(&self, source: &str, dir: &Path, head: &str) -> Vec<CheckSkill> {
        let Some(ours) = self.source(source).ok().and_then(|s| self.head(dir, &s).ok()) else {
            return Vec::new();
        };
        // 远端那个 commit 的树不在盘上就拉一次（只抓对象，不动工作树 / HEAD）。
        if dir.join(".git").is_dir()
            && git::git_ok(dir, &["cat-file", "-e", &format!("{head}^{{commit}}")]).is_err()
        {
            let _ = git::git_ok(dir, &["fetch", "--quiet", "--depth=1", "origin", head]);
        }
        let mut out = Vec::new();
        for (name, skill_source, path) in self.adopted_skills() {
            if skill_source != source {
                continue;
            }
            let (Ok(a), Ok(b)) = (self.tree_at(dir, &ours, &path), self.tree_at(dir, head, &path)) else {
                continue;
            };
            if a.is_empty() && b.is_empty() {
                continue;
            }
            // 只比「路径 + blob sha」：两棵树里同一个文件同一个内容才算没变。
            let sig = |items: &[TreeItem]| -> Vec<(String, String)> {
                items.iter().map(|i| (i.path.clone(), i.sha.clone())).collect()
            };
            let state = if sig(&a) == sig(&b) { "same" } else { "changed" };
            out.push(CheckSkill { name, path, state: state.to_string() });
        }
        out
    }

    /// `GET …/upstream/states`：列表行挂 chip 的唯一依据。
    ///
    /// - `local`：本地 vs 镜像里那一版（`compare`，离线；没镜像 = `unknown`）
    /// - `remote`：本地 vs 远端最新（读最近一次 `check` 的缓存；没检查过 = `unknown`）
    ///
    /// 两个维度分开返回，界面对应两颗 chip：`drift` → 「本地改过」，
    /// `remote=changed` → 「上游有新提交」。**不合成一个布尔** —— 那会丢掉「本地也改过」。
    pub fn states(&self) -> Result<Vec<SkillState>> {
        // 订阅表只读一次：源名不在表里的技能就是孤儿（`nous.json` 的脚标还在，源被删了）。
        // 读坏 `sources.json` 也不让整张表消失 —— 全当孤儿列出来，比静默蒸发诚实。
        let sources = self.sources().unwrap_or_default();
        let adopted = self.adopted_skills();
        let mut out = Vec::new();
        for (name, source, path) in adopted {
            let pinned_source = sources.iter().find(|s| s.name == source);
            let mirror = self.mirror(&source).ok();
            // 孤儿没有 `Source` 可用（订阅行没了），镜像 HEAD 就退回 `HEAD` ——
            // 早先 sync/refresh 留下的工作树还指着它，`local` 那一列照旧有意义。
            let head = match (&mirror, pinned_source) {
                (Some(dir), Some(pinned)) => self.head(dir, pinned).ok(),
                (Some(dir), None) => self.head_any(dir),
                _ => None,
            };
            let local = match (&mirror, &head) {
                (Some(dir), Some(head)) => match self.tree_at(dir, head, &path) {
                    Ok(items) if items.is_empty() => "unknown",
                    // `compare` 只走「上游有、本地怎样」；本地**多出来**的文件它看不见。
                    // 只看它会把「本地加了一份笔记」报成 same —— 那也是本地改过。
                    Ok(items) => match self.compare_at(&source, &path, dir, head, &items) {
                        Ok(files)
                            if files.iter().all(|f| f.state == "same")
                                && !self.has_local_extras(&name, dir, head, &path) =>
                        {
                            "same"
                        }
                        Ok(_) => "drift",
                        Err(_) => "unknown",
                    },
                    Err(_) => "unknown",
                },
                _ => "unknown",
            };
            // 远端最新 == 镜像 HEAD 时，不必查缓存里那条：此时「本地 vs 远端」就是
            // 「本地 vs 镜像」，答案现成（sync / 刚 refresh 完都是这一档）。
            // 只有远端领先（check.head != 镜像 HEAD）才需要 check 记下的逐条结论。
            let remote = if pinned_source.is_none() {
                "orphan".to_string()
            } else {
                match self.check_cache(&source) {
                    Some(cache) => match self.mirror_head(&source) {
                        // 远端 HEAD == 镜像 HEAD：上游自从我们抓到这一版就没动过，
                        // 所以 `remote` 必然是 same —— 本地改没改是 `local` 那一列的事，
                        // 别把「本地改过」说成「上游有新提交」（真机上是这么发现写反的）。
                        Some(head) if head == cache.head => "same".to_string(),
                        _ => cache
                            .skills
                            .into_iter()
                            .find(|s| s.name == name)
                            .map(|s| s.state)
                            .unwrap_or_else(|| "unknown".to_string()),
                    },
                    None => "unknown".to_string(),
                }
            };
            out.push(SkillState { name, source, path, local: local.to_string(), remote });
        }
        Ok(out)
    }

    /// 本地这个技能目录里有没有**上游那一版没有**的文件（`nous.json` 不算 —— 那是我们的清单）。
    ///
    /// 为什么必须问这一句：`compare()` 的循环走的是上游的树，本地多出来的文件它一条都看不见，
    /// 于是「加了一篇笔记」会被判成 `same`（真机验收里撞出来的）。
    fn has_local_extras(&self, dir_name: &str, dir: &Path, head: &str, home: &str) -> bool {
        let Ok(items) = self.tree_at(dir, head, home) else { return false };
        let prefix = format!("{home}/");
        let upstream: std::collections::BTreeSet<String> = items
            .iter()
            .map(|i| i.path.strip_prefix(&prefix).unwrap_or(&i.path).to_string())
            .collect();
        let root = self.root.join(dir_name);
        let mut stack = vec![(root.clone(), String::new())];
        while let Some((dir, rel_base)) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == ".git" || (rel_base.is_empty() && name == "nous.json") {
                    continue;
                }
                let rel = if rel_base.is_empty() { name.clone() } else { format!("{rel_base}/{name}") };
                let path = entry.path();
                if path.is_dir() {
                    stack.push((path, rel));
                } else if !upstream.contains(&rel) {
                    return true;
                }
            }
        }
        false
    }

    /// 镜像当前 HEAD，**不看订阅表**（孤儿也能问）。只读盘，不联网。
    fn head_any(&self, dir: &Path) -> Option<String> {
        as_commit(&git::git_ok(dir, &["rev-parse", "HEAD^{commit}"]).ok()?)
    }

    /// 镜像当前 HEAD（没镜像 = `None`）。只读盘，不联网。
    fn mirror_head(&self, name: &str) -> Option<String> {
        let source = self.source(name).ok()?;
        let dir = self.mirror(name).ok()?;
        if !dir.join(".git").is_dir() {
            return None;
        }
        self.head(&dir, &source).ok()
    }

    fn check_cache(&self, name: &str) -> Option<CheckCache> {
        let dir = self.data.join("upstream").join(name).join(CHECK_FILE);
        fs::read_to_string(dir).ok().and_then(|s| serde_json::from_str(&s).ok())
    }

    /// `purge`：删 `data/upstream/<name>` 整个目录，**`sources.json` 与已导入技能一律不动**。
    ///
    /// 源不在订阅表里 → `NotFound`(404)，不是 200 —— 和 pin 同款：宁可响得明显。
    /// 幂等：第二次调用回同一个回执（`removed:false`），不写任何东西。
    pub fn purge(&self, name: &str) -> Result<PurgeResult> {
        let name = clean_name(name)?.to_string();
        if !self.sources()?.iter().any(|s| s.name == name) {
            return Err(RepoError::NotFound(format!("没有订阅「{name}」这个上游")));
        }
        let dir = self.data.join("upstream").join(&name);
        if !dir.exists() {
            return Ok(PurgeResult { name, removed: false, bytes: 0 });
        }
        let bytes = dir_size(&dir);
        fs::remove_dir_all(&dir).map_err(|e| RepoError::Io(e.to_string()))?;
        Ok(PurgeResult { name, removed: true, bytes })
    }

    /// `sync` = refresh + pin 到远端 HEAD（一步；唯一与 pin 同样写 version 的入口）。
    pub fn sync(&self, name: &str) -> Result<String> {
        self.refresh(name)?;
        self.pin(name, None)
    }

    /// 概览：远端 HEAD 来自 check 缓存；镜像 HEAD 现算；bytes / entries 只在镜像里现算。
    /// 单条订阅的树坏了不该让整个面板白屏 —— 用 `status_with_errors` 把它记进 errors。
    pub fn status(&self) -> Result<Vec<UpstreamStatus>> {
        let (rows, errors) = self.status_with_errors();
        if let Some(err) = errors.first() {
            return Err(RepoError::BadRequest(format!(
                "{}: {}",
                err["source"].as_str().unwrap_or("*"),
                err["error"].as_str().unwrap_or_default(),
            )));
        }
        Ok(rows)
    }

    /// 逐条采集概览；每条订阅独立兜底，坏的那条进 `errors`，其余照常显示。
    /// 打开面板只读盘，不联网。
    pub fn status_with_errors(&self) -> (Vec<UpstreamStatus>, Vec<serde_json::Value>) {
        let mut out = Vec::new();
        let mut errors = Vec::new();
        let sources = match self.sources() {
            Ok(s) => s,
            Err(e) => {
                errors.push(serde_json::json!({ "source": "*", "error": e.to_string() }));
                return (out, errors);
            }
        };
        for source in sources {
            let dir = self.data.join("upstream").join(&source.name);
            let ready = dir.join(".git").is_dir();
            let head = if ready { self.head(&dir, &source).ok() } else { None };
            let pinned = source.version.as_ref().map(|v| v.commit.as_str());
            let check = if ready { self.check_cache(&source.name) } else { None };
            let (bytes, entries) = if ready {
                (
                    dir_size(&dir),
                    match self.tree(&source.name, "") {
                        Ok(t) => t.len(),
                        Err(e) => {
                            errors.push(serde_json::json!({ "source": source.name, "error": e.to_string() }));
                            0
                        }
                    },
                )
            } else {
                (0, 0)
            };
            // drift 是「镜像里看到的已经不是我们认的那一版」：HEAD 动过，或工作区有手改。
            let dirty = if ready {
                git::git_ok(&dir, &["status", "--porcelain"])
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
            } else {
                false
            };
            out.push(UpstreamStatus {
                mirror: if ready { "ready" } else { "missing" },
                mirror_head: head.clone(),
                pinned_commit: pinned.map(str::to_string),
                newer: check.as_ref().is_some_and(|c| pinned.is_some_and(|p| c.head != p)),
                drift: head.as_ref().is_some_and(|h| pinned.is_some_and(|p| h != p)) || dirty,
                bytes,
                entries,
                check,
                source,
            });
        }
        (out, errors)
    }

    /// 订前看货：拉一次浅克隆进临时目录，数完就删。
    ///
    /// **不订阅、不写 sources.json、不留盘。** 它回答的只有一个问题：
    /// 「这个地址里有几条含 SKILL.md 的目录、多大」—— 决定要不要订。
    pub fn preview(&self, url: &str, branch: Option<&str>, prefix: Option<&str>) -> Result<Preview> {
        let url = url.trim();
        if url.is_empty() {
            return Err(RepoError::BadRequest("url 不能空".into()));
        }
        // 只认这几种写法：https / http / ssh / git 的仓，外加 `git@host:owner/repo`。
        // 别的（`file://`、本地路径）一律拒 —— 预览会真的执行 git，别让它成为任意路径读取。
        if !(url.starts_with("https://") || url.starts_with("http://") || url.starts_with("ssh://") || url.starts_with("git://") || url.starts_with("git@")) {
            return Err(RepoError::BadRequest(format!("只认 http(s) / ssh / git 的仓地址：{url}")));
        }
        let prefix = clean_rel("prefix", prefix.unwrap_or(""))?;
        let branch = clean_git_arg("branch", branch)?.unwrap_or_else(|| "main".to_string());

        // 临时目录按「地址 + 分支」定名：同一个仓反复预览只占一份，用完删。
        let slot = format!("{}-{}", short_hash(url), short_hash(&branch));
        let dir = self.data.join("preview").join(&slot);
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| RepoError::Io(e.to_string()))?;
        }
        fs::create_dir_all(dir.parent().unwrap()).map_err(|e| RepoError::Io(e.to_string()))?;

        let clone = git::git_ok(
            &self.data,
            &[
                "clone", "--quiet", "--depth=1", "--no-checkout", "--branch", &branch, url,
                dir.to_str().unwrap_or(""),
            ],
        );
        if let Err(error) = clone {
            let _ = fs::remove_dir_all(&dir);
            return Err(RepoError::BadRequest(format!(
                "拉不下来（分支 {branch}？）：{error}"
            )));
        }

        let counted = self.preview_count(&dir, &prefix);
        // 数完就删：预览不是缓存，盘上不该攒东西（连空的 data/preview/ 也收掉）。
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir(&self.data.join("preview"));
        let (head, homes, bytes) = counted?;
        Ok(Preview {
            url: url.to_string(),
            branch,
            head,
            prefix,
            entries: homes.len(),
            bytes,
            homes,
        })
    }

    /// 只给测试：走 `preview` 的同一份算术，但允许**本地路径**当上游。
    ///
    /// `preview()` 会拒绝本地路径（它会真的执行 git，不能变成任意路径读取）；
    /// 集成测试没有可连的远端，所以这条口子单独开，函数体与生产路径共用 `preview_count`。
    #[doc(hidden)]
    pub fn preview_count_for_test(&self, local: &Path, prefix: &str) -> Result<Preview> {
        let dir = self.data.join("preview").join("selftest");
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(dir.parent().unwrap()).map_err(|e| RepoError::Io(e.to_string()))?;
        let clone = git::git_ok(
            &self.data,
            &["clone", "--quiet", "--depth=1", "--no-checkout", local.to_str().unwrap_or(""), dir.to_str().unwrap_or("")],
        );
        let counted = clone.as_ref().map(|_| ()).map_err(|e| e.clone()).and_then(|_| self.preview_count(&dir, prefix));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir(&self.data.join("preview"));
        let (head, homes, bytes) = counted?;
        Ok(Preview {
            url: local.to_string_lossy().into_owned(),
            branch: String::from("main"),
            head,
            prefix: prefix.to_string(),
            entries: homes.len(),
            bytes,
            homes,
        })
    }

    /// `preview` 的算术部分：`ls-tree -r -l <HEAD>` 里挑出含 `SKILL.md` 的目录。
    fn preview_count(
        &self,
        dir: &Path,
        prefix: &str,
    ) -> Result<(String, Vec<PreviewHome>, u64)> {
        let head = git::git_ok(dir, &["rev-parse", "HEAD"])?.trim().to_string();
        let out = git::git_ok(dir, &["ls-tree", "-r", "-l", &head])?;
        let mut rows: Vec<(String, u64)> = Vec::new();
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            let Some((left, path)) = line.split_once('\t') else { continue };
            let fields: Vec<&str> = left.split_whitespace().collect();
            if fields.len() < 4 {
                continue;
            }
            rows.push((path.to_string(), fields[3].parse().unwrap_or(0)));
        }
        let under_prefix = |path: &str| -> Option<String> {
            if prefix.is_empty() {
                return Some(path.to_string());
            }
            path.strip_prefix(&format!("{prefix}/")).map(str::to_string)
        };
        // 目录 = 那一层的 `SKILL.md` 所在目录；隐藏目录和 node_modules 不算（和 scan 一档）。
        let mut homes: Vec<String> = rows
            .iter()
            .filter_map(|(path, _)| {
                let rel = under_prefix(path)?;
                let home = rel.strip_suffix("SKILL.md")?.trim_end_matches('/').to_string();
                if home.is_empty() || home.split('/').any(|p| p.starts_with('.') || p == "node_modules") {
                    return None;
                }
                Some(home)
            })
            .collect();
        homes.sort();
        homes.dedup();
        let mut bytes = 0u64;
        let mut listed = Vec::new();
        for home in &homes {
            let mut files = 0usize;
            let mut home_bytes = 0u64;
            for (path, size) in &rows {
                let Some(rel) = under_prefix(path) else { continue };
                if rel == format!("{home}/SKILL.md") || rel.starts_with(&format!("{home}/")) {
                    files += 1;
                    home_bytes += size;
                }
            }
            bytes += home_bytes;
            listed.push(PreviewHome {
                home: if prefix.is_empty() {
                    home.clone()
                } else {
                    format!("{prefix}/{home}")
                },
                files,
                bytes: home_bytes,
            });
        }
        Ok((head, listed, bytes))
    }

    fn tree(&self, name: &str, path: &str) -> Result<Vec<TreeItem>> {
        let source = self.source(name)?;
        let dir = self.mirror(name)?;
        let head = self.head(&dir, &source)?;
        self.tree_at(&dir, &head, path)
    }

    /// 在**给定 commit**上列目录（不 checkout）。`check` 拿它比「远端最新那一版」。
    fn tree_at(&self, dir: &Path, head: &str, path: &str) -> Result<Vec<TreeItem>> {
        let path = clean_rel("path", path)?;
        let spec = if path.is_empty() { head.to_string() } else { format!("{head}:{path}") };
        let out = git::git_ok(dir, &["ls-tree", "-r", "-l", &spec])?;
        let mut items = Vec::new();
        for row in out.lines().filter(|l| !l.trim().is_empty()) {
            let (left, name_part) = match row.split_once('\t') {
                Some(v) => v,
                None => continue,
            };
            let fields: Vec<&str> = left.split_whitespace().collect();
            if fields.len() < 4 {
                continue;
            }
            items.push(TreeItem {
                mode: fields[0].into(),
                path: format!("{}{}", if path.is_empty() { String::new() } else { format!("{path}/") }, name_part),
                sha: fields[2].into(),
                size: fields[3].parse().unwrap_or(0),
            });
        }
        items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(items)
    }

    pub fn tree_items(&self, name: &str, path: &str) -> Result<Vec<TreeItem>> {
        self.tree(name, path)
    }

    pub fn file(&self, name: &str, path: &str) -> Result<UpstreamFile> {
        let source = self.source(name)?;
        let dir = self.mirror(name)?;
        let head = self.head(&dir, &source)?;
        let path = clean_rel("path", path)?;
        if path.is_empty() {
            return Err(RepoError::BadRequest("file 的 path 不能空".into()));
        }
        let text = git::git_ok(&dir, &["show", &format!("{head}:{path}")])?;
        Ok(UpstreamFile { path, text })
    }

    /// 本地正文与上游 blob sha 逐个比：`same` / `diff` / `missing`。
    pub fn compare(&self, name: &str, path: &str) -> Result<Vec<ComparedFile>> {
        let source = self.source(name)?;
        let home = clean_rel("path", path)?;
        let dir = self.mirror(&source.name)?;
        let head = self.head(&dir, &source)?;
        self.compare_at(&source.name, &home, &dir, &head, &self.tree(&source.name, &home)?)
    }

    /// 同一套算术，但树是**给定的 commit** —— `check` 用它比「本地 vs 远端最新」，
    /// 不必先把镜像 checkout 到那个 commit（那是 refresh 的活儿）。
    fn compare_at(
        &self,
        source: &str,
        home: &str,
        _dir: &Path,
        head: &str,
        upstream_items: &[TreeItem],
    ) -> Result<Vec<ComparedFile>> {
        if home.is_empty() {
            return Err(RepoError::BadRequest("compare 的 path 不能空".into()));
        }
        let adopted = self.find_adopted(source, home);
        let local_dir = adopted.unwrap_or_else(|| PathBuf::from(Path::new(home).file_name().unwrap_or_default()));
        let mut out = Vec::new();
        for item in upstream_items.iter() {
            let rel = item.path.strip_prefix(&format!("{home}/")).unwrap_or(&item.path);
            let local = self.root.join(&local_dir).join(rel);
            let state = if !local.is_file() {
                "missing"
            } else {
                let rel_to_root = local.strip_prefix(&self.root).unwrap_or(&local);
                let local_sha = git::git_ok(
                    &self.root,
                    &["hash-object", "--no-filters", "--", local_to_str(rel_to_root)],
                )
                .unwrap_or_default();
                if local_sha.trim() == item.sha { "same" } else { "diff" }
            };
            out.push(ComparedFile { path: rel.to_string(), state, size: item.size });
        }
        Ok(out)
    }

    fn find_adopted(&self, source: &str, home: &str) -> Option<PathBuf> {
        let entries = fs::read_dir(&self.root).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || path.file_name().and_then(|n| n.to_str()) == Some(".git") {
                continue;
            }
            let foot = fs::read_to_string(path.join("nous.json")).ok().and_then(|text| {
                serde_json::from_str::<serde_json::Value>(&text).ok()
            }).and_then(|v| v.get("upstream").and_then(|s| s.as_str()).map(str::to_string));
            if foot.as_deref().is_some_and(|f| f.starts_with(&format!("{source}/{home}@"))) {
                return Some(path);
            }
        }
        None
    }

    /// `adopt` 写 foot 标记（`copy` 只写 `copiedFrom`，不写 foot）。
    pub fn adopt(&self, name: &str, path: &str, to: Option<&str>, foot: bool) -> Result<AdoptResult> {
        let source = self.source(name)?;
        let home = clean_rel("path", path)?;
        if home.is_empty() {
            return Err(RepoError::BadRequest("path 不能空".into()));
        }
        let target_name = match to {
            Some(to) => clean_name(to)?.to_string(),
            None => Path::new(&home).file_name().and_then(|n| n.to_str()).unwrap_or("").to_string(),
        };
        if target_name.is_empty() {
            return Err(RepoError::BadRequest("目标技能名不能空".into()));
        }
        let target = self.root.join(&target_name);
        if target.exists() {
            return Err(RepoError::Conflict {
                message: format!("{target_name}/ 已经在了 —— 换个名字或先归档本地这条"),
                current: None,
                etag: None,
            });
        }
        let items = self.tree(&source.name, &home)?;
        let commit = self.head(&self.mirror(&source.name)?, &source)?;
        let skill_sha = git::git_ok(&self.mirror(name)?, &["rev-parse", &format!("{commit}:{home}")])
            .unwrap_or_else(|_| commit.clone());
        let skill_sha = skill_sha.trim().to_string();
        fs::create_dir_all(&target).map_err(|e| RepoError::Io(e.to_string()))?;
        let mut written = Vec::new();
        for item in items {
            let rel = item.path.strip_prefix(&format!("{home}/")).unwrap_or(&item.path);
            let rel_path = Path::new(rel);
            if rel_path.components().any(|c| !matches!(c, Component::Normal(_))) {
                return Err(RepoError::BadRequest(format!("上游路径不合法：{rel}")));
            }
            let dir = self.mirror(name)?;
            let content = git::git_bytes(&dir, &["cat-file", "blob", &item.sha])?;
            let out = target.join(rel);
            fs::create_dir_all(out.parent().unwrap()).map_err(|e| RepoError::Io(e.to_string()))?;
            fs::write(&out, content).map_err(|e| RepoError::Io(e.to_string()))?;
            written.push(rel.to_string());
        }
        let mark = format!("{}/{}@{}", source.name, home, skill_sha);
        let mut manifest = serde_json::Map::new();
        manifest.insert("name".into(), serde_json::Value::String(target_name.clone()));
        if foot {
            manifest.insert("upstream".into(), serde_json::Value::String(mark.clone()));
        } else {
            manifest.insert("copiedFrom".into(), serde_json::Value::String(format!("{}/{}", source.name, home)));
        }
        fs::write(
            target.join("nous.json"),
            format!("{}\n", serde_json::to_string_pretty(&serde_json::Value::Object(manifest)).unwrap_or_default()),
        )
        .map_err(|e| RepoError::Io(e.to_string()))?;
        Ok(AdoptResult {
            name: target_name,
            files: written,
            foot: foot.then_some(mark),
        })
    }
}

fn remote_head(raw: &str, branch: Option<&str>) -> Option<String> {
    let mut fallback = None;
    let mut symbolic_head = None;
    let mut branch_head = None;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some(sha) = parts.next() else { continue };
        let reference = match parts.next() {
            Some(r) => r,
            None => continue,
        };
        if reference == "HEAD" {
            symbolic_head = Some(sha.to_string());
        }
        if branch.is_some_and(|b| reference == format!("refs/heads/{b}")) {
            branch_head = Some(sha.to_string());
        }
        if fallback.is_none() && reference.starts_with("refs/heads/") {
            fallback = Some(sha.to_string());
        }
    }
    branch_head.or(symbolic_head).or(fallback)
}

fn local_to_str(path: &Path) -> &str {
    path.to_str().unwrap_or_default()
}

/// 一行 git 输出里取出一个 40 位 commit sha；不是就 `None`（不拿 `HEAD` 这种字面当 sha）。
fn as_commit(raw: &str) -> Option<String> {
    let head = raw.trim().to_string();
    (head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit())).then_some(head)
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    total += meta.len();
                } else if meta.is_dir() {
                    total += dir_size(&path);
                }
            }
        }
    }
    total
}

/// 只给 version.at 用：进程内不需要时钟抽象（platform 层允许），但格式保持 ISO-8601。
fn chrono_like_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // 不引 chrono：用 civil-from-days 把秒折成 UTC 日历时间，够写一个人能读的时刻。
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem / 60) % 60, rem % 60)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m, d)
}
