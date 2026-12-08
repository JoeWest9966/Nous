//! #77 接缝 A · 上游追踪的公共 API：sources / mirror / check / pin / sync / tree / file / copy / adopt。
//!
//! 测试用两个本地临时 git 仓模拟「上游」与「我们」；唯一的远端动作是显式的
//! `refresh` / `check` / `sync`，打开概览端点只认已存在的镜像缓存，不联网。

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{RepoError, Result};
use crate::files::safe_path;
use crate::git;

const CHECK_FILE: &str = ".git/nous-check.json";
/// #104：pin 的幂等锚 + 钉版本序号（住在镜像 `.git/` 里，跟镜像同生共死）。
const PIN_FILE: &str = ".git/nous-pin.json";
const SOURCES_FILE: &str = "sources.json";
/// #106：导入历史是**内核账本**，不进用户的元素仓（`data/adopt_history.json`）。
const HISTORY_FILE: &str = "adopt_history.json";
/// #102：连续失败证据的落点。放在镜像目录**之外**（`data/upstream/.health/`），
/// 因为首拉就失败时镜像目录根本不存在 —— 那口气也得记住。
const HEALTH_DIR: &str = "upstream/.health";
/// `unreachable` 连续几次才升级成 `dead`：一次抖动不该让左栏红一星期。
pub const DEAD_STRIKES: u32 = 3;

/// #125：`upstream/diff` 单个回包最多列多少条文件；超了就截断（`summary` 仍给全量）。
const DIFF_MAX_FILES: usize = 500;

/// 上游死链的**封闭**四种证据（wire 上就是 `repo-gone` / `auth-failed` /
/// `unreachable` / `moved`）。
///
/// 判死只认 `refresh` / `check` 实际出网后 git 吐出来的错误分类：
/// 纯本地错误（镜像目录坏了、盘满）不进这个枚举，也就不会标 dead。
#[derive(Debug, Clone, Copy, Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DeadReason {
    /// 404 / not found：仓库被删、改名、或改成了私有仓（https 下两者分不开）。
    RepoGone,
    /// 401 / 403 / ssh 拒认：没凭证 —— 凭证问题不会自愈，一次就判死。
    AuthFailed,
    /// 超时 / DNS / 连不上：可能只是网络抖，要连着 `DEAD_STRIKES` 次才算。
    Unreachable,
    /// 410 或重定向到空仓；分不出来就并进 `RepoGone`。
    Moved,
}

impl DeadReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepoGone => "repo-gone",
            Self::AuthFailed => "auth-failed",
            Self::Unreachable => "unreachable",
            Self::Moved => "moved",
        }
    }

    /// 一次失败之后算不算「死了」。
    fn deadly(self, strikes: u32) -> bool {
        match self {
            Self::Unreachable => strikes >= DEAD_STRIKES,
            _ => true,
        }
    }
}

/// 一次检查 / 刷新失败留下的证据（成功一次就整份删掉）。
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct Health {
    kind: DeadReason,
    #[serde(default)]
    strikes: u32,
    at: String,
}

/// 一批源里某一条出网失败的回执：`error` 是人话（老字段），`kind` 是能判的那一类
/// 证据（#102）。判不出来的本地错误不进这张表 —— 它走普通 5xx。
#[derive(Debug, Clone, Serialize)]
pub struct UpstreamFailure {
    pub source: String,
    pub error: String,
    pub kind: DeadReason,
}

/// `check` 的批量回执：能问到的进 `checks`，坏的那条进 `errors` 并带上 `kind`。
#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    pub checks: Vec<CheckCache>,
    pub errors: Vec<UpstreamFailure>,
}

/// 一条订阅。`version` 是「认的 commit」，只由 pin / sync（及首拉基线）写。
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// #104：钉的是哪个**门面**版本（tag 名）。锚仍然是 [`SourceVersion::commit`] ——
    /// 上游删 tag / 改指向时锚还在退路就在（`tag_orphan` 只标门面失效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// #104：外部写者的锚键别名（`{"pin": "<sha>"}`）。读进来折进 `version`，
    /// 写出去只写 `version`（老文件不动、不迁移）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<SourceVersion>,
    /// #101：这一行有没有头像。值就是 **owner 名**（文件按 owner 定位
    /// `data/avatars/<owner>.png`），不存路径 —— 换缓存目录不用改表。
    ///
    /// 老文件没有这个键：`#[serde(default)]` 照样反序列化。取图失败不写键，
    /// 客户端下次问 `GET …/upstream/avatar` 还有机会补。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// #103：这一行用哪个凭证包（元素库里 `kind: "credential"` 的包 id）。
    ///
    /// **缺省 = 匿名**，行为与加这个键之前逐字一致（老文件不迁移）。值不在
    /// `sources.json` 里、也不在元素库里：值的家是 `data/credentials.json`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// #105：refresh 时看一眼根目录判出来的协议。值是 `MIT` / `Apache-2.0` /
    /// `none`（看过、没文件）/ `custom`（有文件但认不出）。
    ///
    /// **缺键 = 老数据没判过**（回包 `license: null`）；有键 `none` 是判过的结论。
    /// 写盘时 `None` 不落键，老 `sources.json` 不会因为一次无关写入被迁移。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// #105：判定依据的那个文件名（`LICENSE`、`COPYING` 或它们的变体）。
    /// 没有文件时无键；`license: "none"` 时必然是 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_file: Option<String>,
}

/// 人认的版本：commit 是主键，at 是钉住时刻（ISO-8601）。
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct SourceVersion {
    pub commit: String,
    pub at: String,
}

/// 镜像里的一条 tag（#104）：`t` 名字、`sha` **提交**哈希（annotated tag 已剥壳）、
/// `date` 作者日期（`creatordate:short`）。
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Tag {
    pub t: String,
    pub sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
}

/// `GET …/upstream/:id/tags` 的回包：tag 清单 + 镜像状态（没镜像不是错误）。
#[derive(Debug, Clone, Serialize)]
pub struct TagList {
    pub mirror: &'static str,
    pub mirror_head: Option<String>,
    pub tags: Vec<Tag>,
}

/// `GET …/upstream/:id/check` 的回包：只问远端、不拉不 checkout。
#[derive(Debug, Clone, Serialize)]
pub struct VersionCheck {
    pub latest: Option<String>,
    pub latest_sha: Option<String>,
    /// 认的这一版后面还有几个 tag（0 = 最新；算不出来也是 0）。
    pub behind: u64,
    pub checked_at: String,
    /// 出网失败（语义与 #102 dead-link 一致：只是「没问到」，不在这一条腿上判死）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreachable: Option<bool>,
}

/// `POST …/upstream/pin` 的回执。
///
/// `version` 是这条订阅的**钉版本序号**（每次真的钉成功 +1；重放同一个
/// `requestId` 不涨）—— 给「这次到底有没有落第二条」一个可数的证据。
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PinReceipt {
    pub name: String,
    /// 锚（= `commit`；新字段名，老客户端读 `commit`）。
    pub pin: String,
    /// 老客户端读的那一格（与 `pin` 同值，不重复两次真相）。
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub version: u64,
    /// 这次真的把镜像 checkout 过去了（已经在目标 commit 上就是 false）。
    pub checked_out: bool,
    #[serde(rename = "requestId", default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// 幂等锚的落点（住在镜像 `.git/` 里，跟镜像同生共死）。
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct PinJournal {
    version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    receipt: PinReceipt,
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
    /// #104：门面版本 = 钉的 tag（没 tag → null）。
    pub cur: Option<String>,
    /// #104：锚 = 钉的 commit（老字段 `pinned` 是同一件事）。
    pub cur_sha: Option<String>,
    /// #104：镜像 tag 清单里最新的那个 tag（没 tag / 没镜像 → null）。
    pub latest: Option<String>,
    pub latest_sha: Option<String>,
    /// #104：认的这一版后面还有几个 tag（0 = 最新 / 算不出来）。
    pub behind: u64,
    /// #104：钉的 tag 已经不在上游 tag 清单里（上游删了 / 改了名）。锚还在。
    pub tag_orphan: bool,
    pub newer: bool,
    pub drift: bool,
    pub bytes: u64,
    pub entries: usize,
    pub check: Option<CheckCache>,
    /// #102：这条订阅的远端是不是已经死了。镜像还在也照常报 `dead:true` ——
    /// 死的是「远端更新」，不是本地库存（`tree` / `adopt` 照旧能走）。
    pub dead: bool,
    pub dead_reason: Option<DeadReason>,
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

/// #125：版本间 diff 的一个 ref（`from` / `to`）。`ref` 是用户给的原文（tag / 短 sha / 分支名），
/// `sha` 是解析出的完整 40 位 commit。
#[derive(Debug, Clone, Serialize)]
pub struct VersionDiffRef {
    pub r#ref: String,
    pub sha: String,
}

/// #125：版本间 diff 里的一条文件。
///
/// `state ∈ added|deleted|modified|renamed`；`renamed` 带 `from_path`。
/// 二进制文件 `binary:true`、**不带** `added`/`deleted`（`git --numstat` 的 `-` 就是「没有行数」，
/// 不是 0 —— 所以用 `Option`，别编成 0）。
#[derive(Debug, Clone, Serialize)]
pub struct VersionDiffFile {
    pub path: String,
    pub state: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<bool>,
}

/// #125：diff 的汇总（`files` 是**全量**文件数，截断只砍 `files[]` 数组，不动这里）。
#[derive(Debug, Clone, Serialize)]
pub struct VersionDiffSummary {
    pub files: usize,
    pub added: u64,
    pub deleted: u64,
}

/// `GET …/upstream/diff` 的回包。
#[derive(Debug, Clone, Serialize)]
pub struct VersionDiff {
    pub name: String,
    pub from: VersionDiffRef,
    pub to: VersionDiffRef,
    pub summary: VersionDiffSummary,
    pub files: Vec<VersionDiffFile>,
    pub truncated: bool,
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

/// #106：一条导入历史。只记事实（谁、哪一版、什么时候进来 / 删掉），
/// 不记「为什么删」，也不自动清理 —— 它是提示，不是门禁。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdoptRecord {
    /// 上游仓内路径（含 prefix），如 `skills/research`。
    pub skill: String,
    /// 订阅名。
    pub source: String,
    /// adopt 那一刻钉住的技能树 sha。
    pub sha: String,
    pub adopted_at: String,
    /// 删除（purge）时补；还在仓里就是 `None`。
    #[serde(default)]
    pub removed_at: Option<String>,
}

/// `data/adopt_history.json` 的形状：追加式、只记事实。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct AdoptHistoryFile {
    #[serde(default)]
    v: u32,
    #[serde(default)]
    records: Vec<AdoptRecord>,
}

/// #106：adopt 回包里的邻居。`present=false` = 用户技能仓里还没有这条。
///
/// 只报不代做：批量导入由客户端逐条走既有 adopt 腿，内核不提供批量端点。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AdoptNeighbor {
    pub skill: String,
    pub present: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdoptResult {
    pub name: String,
    pub files: Vec<String>,
    pub foot: Option<String>,
    /// #106：正文里引用的同仓邻居；只报不代做。
    pub neighbors: Vec<AdoptNeighbor>,
}

pub struct Upstream {
    /// 技能私库根：`sources.json` 住在这里，是内容，不进内核库。
    root: PathBuf,
    /// `data/upstream/<name>/` 镜像根：缓存，删了下次 refresh 重建。
    data: PathBuf,
    /// 头像上游基地址（#101）。`None` = 生产的 `https://github.com`；
    /// 只有测试会注入一个本地假上游（判据不出网）。
    avatar_base: Option<String>,
    /// #103：元素库根 —— 凭证包的元数据（`ckind` / `host` / `insecure_tls`）在那里。
    /// `None` = 没装配：带 `credential` 的源会回 `auth-failed`（不猜 ckind）。
    elements: Option<PathBuf>,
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
    let tag = clean_git_arg("tag", raw.tag.as_deref())?;
    // `version.commit` 是既有锚；#104 允许外部写者用顶层 `pin`。两者都在时 `version` 优先，
    // 写出去只写 `version`（不迁移、不两份真相）。
    let version = match (&raw.version, raw.pin.as_deref()) {
        (Some(v), _) => Some(SourceVersion { commit: clean_commit("version.commit", &v.commit, &name)?, at: v.at.clone() }),
        (None, Some(pin)) => Some(SourceVersion { commit: clean_commit("pin", pin, &name)?, at: String::new() }),
        (None, None) => None,
    };
    // #103：`credential` 只是一个**包 id**；存不存在由 refresh 判（缺值 → auth-failed）。
    let credential = match raw.credential.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        None => None,
        Some(id) => Some(
            crate::credentials::clean_id(id)
                .map_err(|problem| RepoError::BadRequest(format!("{name}: credential {problem}")))?,
        ),
    };
    Ok(Source {
        name,
        url,
        branch,
        prefix,
        tag,
        pin: None,
        version,
        avatar: raw.avatar.clone(),
        credential,
        license: raw.license.clone(),
        license_file: raw.license_file.clone(),
    })
}

/// 锚只认 7-40 位十六进制（短 sha 在 pin 时才解析成完整 40 位）。
fn clean_commit(label: &str, value: &str, name: &str) -> Result<String> {
    let commit = clean_git_arg(label, Some(value))?.unwrap_or_default().to_lowercase();
    if !(7..=40).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RepoError::BadRequest(format!("{name}: {label} 要是一个 7-40 位 commit sha")));
    }
    Ok(commit)
}

impl Upstream {
    pub fn open(root: impl AsRef<Path>, data: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().canonicalize().map_err(|e| RepoError::InvalidPath(e.to_string()))?;
        let data = data.as_ref().canonicalize().map_err(|e| RepoError::InvalidPath(e.to_string()))?;
        if !root.is_dir() || !data.is_dir() {
            return Err(RepoError::InvalidPath("私库根与 data 根都必须是目录".into()));
        }
        Ok(Self { root, data, avatar_base: None, elements: None })
    }

    /// 头像上游基地址（#101）。**只有测试会改**：真机永远是 `https://github.com`。
    #[doc(hidden)]
    pub fn with_avatar_base(mut self, base: Option<String>) -> Self {
        self.avatar_base = base;
        self
    }

    /// #103：元素库根（凭证包的元数据）。宿主装配时注入，插件不读环境变量。
    pub fn with_elements_root(mut self, root: Option<PathBuf>) -> Self {
        self.elements = root;
        self
    }

    /// 值文件（`data/credentials.json`）。路径解析只有一处真相（[`Store::at`]）。
    fn credentials(&self) -> crate::credentials::Store {
        crate::credentials::Store::at(&self.data)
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
    ///
    /// **不联网**（头像在 [`Self::subscribe`] 里取）：内部写者（`write_version` / pin /
    /// 首拉基线）也走这条。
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

    /// `POST …/sources` 的写入口：整份替换 + **新增的 GitHub 源顺手取 owner 头像**。
    ///
    /// 已存在同名源不动（也不出网）：连 `avatar` 都听盘上的，不听这次提交的 ——
    /// 客户端没有理由改写这一格，而它决定的是头像端点认不认这个 owner。
    /// 新增的源取图失败**不算错误** —— 订阅照常成功，只是没有 `avatar` 键。
    ///
    /// 为什么不在 [`Self::write_sources`] 里：那条路是纯盘面（`write_version` 等内部
    /// 写者也走它），而取图是 IO；出网只发生在这一个入口。
    pub async fn subscribe(&self, sources: &[Source]) -> Result<Vec<Source>> {
        let existing = self.sources()?;
        let mut next = Vec::with_capacity(sources.len());
        for raw in sources {
            let mut source = validate_source(raw)?;
            match existing.iter().find(|s| s.name == source.name) {
                Some(old) => {
                    source.avatar = old.avatar.clone();
                    // #105：判定只由 refresh 写。整份替换（Desk 把 GET 回来的表原样提交）
                    // 不许改写 license / license_file —— 否则客户端能伪造 verdict 决定 adopt 拷什么。
                    source.license = old.license.clone();
                    source.license_file = old.license_file.clone();
                }
                None => {
                    // 新增的源：这一格只由「真的取到了」写，提交里自带的值不作数。
                    source.avatar = crate::avatar::owner_from_url(&source.url);
                    if let Some(owner) = source.avatar.clone() {
                        if crate::avatar::bytes(&self.data, self.avatar_base.as_deref(), &owner)
                            .await
                            .is_none()
                        {
                            source.avatar = None;
                        }
                    }
                    // 新源还没判过：等第一次 refresh。
                    source.license = None;
                    source.license_file = None;
                }
            }
            next.push(source);
        }
        self.write_sources(&next)
    }

    /// `GET …/upstream/avatar?owner=`：#101 的头像字节。
    ///
    /// 三道门，各自一个状态码：owner 不合法 → 400；订阅表里**没有**这个 owner 的
    /// GitHub 源（内网源也在这一档）→ 404；缓存没有又取不到 → 404。
    /// 有缓存就不出网，同一个 owner 反复 GET 回的是同一份字节。
    pub async fn avatar(&self, owner: &str) -> Result<Vec<u8>> {
        let owner = crate::avatar::clean_owner(owner)?;
        let subscribed = self.sources()?.iter().any(|s| {
            crate::avatar::owner_from_url(&s.url)
                .is_some_and(|o| o.eq_ignore_ascii_case(owner))
        });
        if !subscribed {
            return Err(RepoError::NotFound(format!(
                "{owner}: 订阅表里没有这个 GitHub 源（内网源没有头像）"
            )));
        }
        crate::avatar::bytes(&self.data, self.avatar_base.as_deref(), owner)
            .await
            .ok_or_else(|| RepoError::NotFound(format!("{owner}: 取不到头像（上游 404 或超时）")))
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
    ///
    /// #102：出网失败会被分类记进健康记录（`data/upstream/.health/<name>.json`），
    /// 并在错误里带上 `kind`；成功一次就把连败计数清零。
    pub fn refresh(&self, name: &str) -> Result<String> {
        match self.refresh_inner(name) {
            Ok(head) => {
                self.clear_health(name);
                Ok(head)
            }
            Err(error) => Err(self.note_failure(name, error)),
        }
    }

    fn refresh_inner(&self, name: &str) -> Result<String> {
        let source = self.source(name)?;
        // #103：凭证缺值 / 包不在 / ckind 读不出来 → `auth-failed`（不是 unreachable）。
        // 匿名源（没写 `credential`）这一句就返回 `None`，行为与以前逐字一致。
        let auth = self.auth_for(&source)?;
        let dir = self.data.join("upstream").join(&source.name);
        if !dir.join(".git").is_dir() {
            if dir.exists() {
                fs::remove_dir_all(&dir).map_err(|e| RepoError::Io(e.to_string()))?;
            }
            fs::create_dir_all(dir.parent().unwrap()).map_err(|e| RepoError::Io(e.to_string()))?;
            self.git_ok_auth(
                auth.as_ref(),
                &self.data,
                &["clone", "--quiet", "--depth=1", "--no-checkout", &source.url, dir.to_str().unwrap()],
            )?;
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
        self.git_ok_auth(
            auth.as_ref(),
            &dir,
            &["fetch", "--quiet", "--prune", "origin", "+refs/heads/*:refs/remotes/origin/*"],
        )?;
        // #104：tag 清单要能离线现查（tags 端点 / 列表的 latest·behind），所以 refresh
        // 顺手把 tag 也抓到镜像里。代价是每个 tag 的提交都按 `--depth=1` 浅拉一份；
        // 不抓的话「无 tag 仓」和「有 tag 仓」在盘上长得一模一样。
        self.fetch_tags(&dir, auth.as_ref(), true)?;
        git::git_ok(&dir, &["checkout", "--quiet", "--force", &branch])?;
        git::git_ok(&dir, &["reset", "--hard", "--quiet", &format!("origin/{branch}")])?;
        self.sparse(&dir, &source)?;
        let head = self.head(&dir, &source)?;
        // #105：每次 refresh 重判一次根目录协议（上游可能加/换 LICENSE）。
        // #104：首拉顺带记基线（唯一一次非 pin 写 version）+ 门面 tag 能对上就记上。
        let (license, license_file) = self.judge_license(&dir, &head)?;
        let baseline = source.version.is_none();
        let changed = source.license.as_deref() != Some(license.as_str())
            || source.license_file.as_deref() != license_file.as_deref();
        if baseline || changed {
            let tag = baseline.then(|| self.matching_tag(&dir, &head)).flatten();
            self.update_source(&source.name, |row| {
                if baseline {
                    row.version = Some(SourceVersion { commit: head.clone(), at: chrono_like_now() });
                    row.tag = tag.clone();
                    row.pin = None;
                }
                row.license = Some(license.clone());
                row.license_file = license_file.clone();
            })?;
        }
        Ok(head)
    }

    /// #105：根目录的协议文件 → `(license, license_file)`。
    ///
    /// 只看 **git HEAD 的根树**，不看工作区：镜像开了 sparse checkout，根目录的
    /// `LICENSE` 本来就不落到盘上。没有候选文件 → `("none", None)`。
    fn judge_license(&self, dir: &Path, head: &str) -> Result<(String, Option<String>)> {
        // `ls-tree <head>`（不带 -r）= 根树一层。只认 blob：同名目录（`LICENSE/`）不是声明 ——
        // `git show HEAD:LICENSE` 对目录会成功（吐出树清单），不能拿它当文件读。
        let listing = git::git_ok(dir, &["ls-tree", head])?;
        let mut names: Vec<&str> = listing
            .lines()
            .filter_map(|line| {
                let (meta, name) = line.split_once('\t')?;
                let kind = meta.split_whitespace().nth(1)?;
                (kind == "blob" && is_license_name(name)).then_some(name)
            })
            .collect();
        names.sort_by_key(|name| license_name_rank(name));
        for name in names {
            // 坏掉的文件（非 UTF-8 / 读不出）不该让 refresh 死：跳过，继续看下一个候选。
            let Ok(bytes) = git::git_bytes(dir, &["show", &format!("{head}:{name}")]) else { continue };
            let text = String::from_utf8_lossy(&bytes);
            let kind = detect_license(&text);
            return Ok((kind.to_string(), Some(name.to_string())));
        }
        Ok((String::from("none"), None))
    }

    /// 从 origin 抓 tag（#104）。**唯一一份参数**：显式 refspec + `--prune` 才会删掉
    /// 上游已经删了的本地 tag（`--prune-tags` 配默认 refspec 在实测里不生效）。
    ///
    /// **无 tag 的仓在 `--depth=1` 下会静默退 1**（本地/部分 git 版本，无 stderr）——
    /// 那一支退回非深度再补一次；两条都失败才算真失败。depth 只在有 tag 时才需要限流，
    /// 没有 tag 时非深度 fetch 本来就不拉历史。
    fn fetch_tags(&self, dir: &Path, auth: Option<&GitAuth>, prune: bool) -> Result<()> {
        let run = |depth: bool| -> Result<()> {
            let mut args = vec!["fetch", "--quiet"];
            if depth {
                args.push("--depth=1");
            }
            args.push("--force");
            if prune {
                args.push("--prune");
            }
            args.extend(["origin", "+refs/tags/*:refs/tags/*"]);
            self.git_ok_auth(auth, dir, &args).map(|_| ())
        };
        match run(true) {
            Ok(()) => Ok(()),
            Err(_) => run(false),
        }
    }

    fn sparse(&self, dir: &Path, source: &Source) -> Result<()> {
        // 用 **HEAD** 而不是分支 ref：pin 会把镜像 checkout 到任意 commit（detached），
        // 此时 `refs/heads/<branch>` 还指着分支最新版 —— 拿它算稀疏模式会算错一棵树。
        let head = self
            .head_any(dir)
            .ok_or_else(|| RepoError::BadRequest(format!("{}: 找不到镜像 HEAD", source.name)))?;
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
        // **HEAD 优先**：pin 会把镜像 checkout 到任意 commit（detached），那时
        // `refs/heads/<branch>` 还指着分支最新版 —— 拿它当“镜像里的那一版”会把
        // 浏览 / drift / states 全算到别的树上。分支 ref 只是 HEAD 读不出来时的兵底。
        let mut refs = vec!["HEAD".to_string()];
        if let Some(branch) = &source.branch {
            refs.push(format!("refs/heads/{branch}"));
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

    fn write_version(&self, name: &str, commit: &str, tag: Option<&str>) -> Result<String> {
        self.update_source(name, |source| {
            source.version = Some(SourceVersion { commit: commit.to_string(), at: chrono_like_now() });
            source.tag = tag.map(str::to_string);
            source.pin = None;
        })?;
        Ok(commit.to_string())
    }

    /// 改**一条**订阅行并整份写回（`write_sources` 仍然是唯一的写盘面）。
    fn update_source(&self, name: &str, change: impl FnOnce(&mut Source)) -> Result<()> {
        let mut sources = self.sources()?;
        let target = sources.iter_mut().find(|s| s.name == name).ok_or_else(|| {
            RepoError::BadRequest(format!("没有订阅「{name}」这个上游"))
        })?;
        change(target);
        self.write_sources(&sources)?;
        Ok(())
    }

    /// `pin` 是日常唯一写 `version` 的入口（首拉基线除外）。
    ///
    /// 老形态（只有 commit）：钉到那个 commit（缺省 = 镜像 HEAD），顺手把能对上的
    /// tag 当门面记下；镜像 checkout 过去（#104 起「认的版本」与「看到的版本」不再分叉）。
    pub fn pin(&self, name: &str, commit: Option<&str>) -> Result<String> {
        self.pin_version(name, commit, None, None).map(|receipt| receipt.pin)
    }

    /// #104 的完整 pin：`pin` 任意 tag/commit + `tag` 门面 + `requestId` 幂等锚。
    ///
    /// 1. `requestId` 与上次相同 → 原样回执，一个字节都不碰（幂等锚）；
    /// 2. `pin` 缺省 = 镜像 HEAD（现状）；给了就校验 7-40 位 sha，盘上没有就浅拉一次；
    /// 3. `tag` 可带：必须在镜像 tag 清单里，且必须指向这个 commit（防手滑钉错版本），
    ///    不在 → 400 且回包带现有 tag 清单；
    /// 4. 镜像 checkout 到目标 commit（稀疏模式重算），写 `sources.json` 的门面 + 锚；
    /// 5. 回执的 `version` +1。
    pub fn pin_version(
        &self,
        name: &str,
        pin: Option<&str>,
        tag: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<PinReceipt> {
        let source = self.source(name)?;
        let dir = self.mirror(name)?;
        // #103：带凭证的源，pin 时的浅拉 / tag 补拉也要用同一套凭证。
        let auth = self.auth_for(&source)?;
        // 幂等：重放同一个 requestId = 第一次的回执，version 不涨、盘不重写。
        let journal = self.pin_journal(&dir);
        if let (Some(rid), Some(journal)) = (request_id, journal.as_ref()) {
            if journal.request_id.as_deref() == Some(rid) {
                return Ok(journal.receipt.clone());
            }
        }
        let commit = match clean_git_arg("pin", pin)? {
            Some(raw) => self.resolve_commit(&dir, &raw, auth.as_ref())?,
            None => self.head(&dir, &source)?,
        };
        let provided = clean_git_arg("tag", tag)?;
        let mut tags = self.mirror_tags(&dir)?;
        // 门面 tag 可能是刚发布的（Desk 从 check 拿到），镜像里还没有：先补一次 tag 清单
        // 再判生死。补完还不存在 / 指向别的 commit 才算用户钉错。
        if let Some(t) = &provided {
            if !tags.iter().any(|row| &row.t == t && row.sha == commit) {
                let _ = self.fetch_tags(&dir, auth.as_ref(), true);
                tags = self.mirror_tags(&dir)?;
            }
        }
        let resolved_tag = match provided {
            Some(t) => {
                // 先取成 owned 的 Option<Tag>，再决定：None 那支要把 `tags` 原样搬进错误里，
                // 还借着 `tags.iter()` 的话就搬不动了。
                match tags.iter().find(|row| row.t == t).cloned() {
                    Some(row) if row.sha == commit => Some(t),
                    Some(row) => {
                        return Err(RepoError::BadTag {
                            source: source.name.clone(),
                            tag: t,
                            problem: format!(
                                "指向 {}，不是这一版 {commit}",
                                &row.sha[..row.sha.len().min(7)]
                            ),
                            tags,
                        })
                    }
                    None => {
                        return Err(RepoError::BadTag {
                            source: source.name.clone(),
                            tag: t,
                            problem: "不在镜像 tag 清单里（先 refresh 拉一遍清单）".into(),
                            tags,
                        })
                    }
                }
            }
            None => tags.iter().find(|row| row.sha == commit).map(|row| row.t.clone()),
        };
        let current = self.head_any(&dir);
        let mut checked_out = false;
        if current.as_deref() != Some(commit.as_str()) {
            git::git_ok(&dir, &["checkout", "--quiet", "--force", &commit])?;
            self.sparse(&dir, &source)?;
            checked_out = true;
        }
        let version = journal.as_ref().map(|j| j.version).unwrap_or(0) + 1;
        let receipt = PinReceipt {
            name: source.name.clone(),
            pin: commit.clone(),
            commit: commit.clone(),
            tag: resolved_tag.clone(),
            version,
            checked_out,
            request_id: request_id.map(str::to_string),
        };
        // 盘上「幂等回执」的规矩（wire「幂等回执的提交边界」）：回执先就位，再改变更；
        // 变更失败就把回执退回上一份（没有上一份就删掉），盘面/锚都不变，重放当全新请求。
        let next = PinJournal {
            version,
            request_id: request_id.map(str::to_string),
            receipt: receipt.clone(),
        };
        self.write_pin_journal(&dir, &next)?;
        if let Err(error) = self.write_version(&source.name, &commit, resolved_tag.as_deref()) {
            match &journal {
                Some(previous) => {
                    let _ = self.write_pin_journal(&dir, previous);
                }
                None => {
                    let _ = fs::remove_file(dir.join(PIN_FILE));
                }
            }
            return Err(error);
        }
        Ok(receipt)
    }

    /// pin 的目标 commit：盘上有就解析；没有就浅拉一次（commit 要完整 40 位才能按 sha 拉，
    /// tag 名先补一次 tag 清单）。
    ///
    /// `pin` 字段既收 sha 也收 tag/ref：Desk 的正常形状是 `tag` + `pin` 两个都给，
    /// 但“只给 pin”的调用（老客户端 / 脚本）不该被拒。
    fn resolve_commit(&self, dir: &Path, raw: &str, auth: Option<&GitAuth>) -> Result<String> {
        let raw = raw.trim().to_string();
        let rev = |value: &str| -> Option<String> {
            as_commit(&git::git_ok(dir, &["rev-parse", "--verify", &format!("{value}^{{commit}}")]).ok()?)
        };
        if let Some(commit) = rev(&raw) {
            return Ok(commit);
        }
        let hex = (7..=40).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_hexdigit());
        if hex && raw.len() == 40 {
            let _ = self.git_ok_auth(auth, dir, &["fetch", "--quiet", "--depth=1", "origin", &raw]);
            if let Some(commit) = rev(&raw) {
                return Ok(commit);
            }
        }
        // tag 名：镜像可能还没抓这一条，先补一次 tag 清单再试。
        let _ = self.fetch_tags(dir, auth, false);
        if let Some(commit) = rev(&raw) {
            return Ok(commit);
        }
        Err(RepoError::BadRequest(format!(
            "镜像里没有这个 commit / tag：{raw}（先 refresh，或钉完整 40 位 sha）"
        )))
    }

    fn matching_tag(&self, dir: &Path, commit: &str) -> Option<String> {
        self.mirror_tags(dir)
            .ok()?
            .into_iter()
            .find(|row| row.sha == commit)
            .map(|row| row.t)
    }

    /// 镜像里的 tag 清单，**只读盘**（`for-each-ref refs/tags`，不联网、不新增存储）。
    fn mirror_tags(&self, dir: &Path) -> Result<Vec<Tag>> {
        let out = git::git_ok(
            dir,
            &[
                "for-each-ref",
                "refs/tags",
                "--format=%(refname:short)%09%(objecttype)%09%(objectname)%09%(*objectname)%09%(creatordate:short)",
            ],
        )?;
        let mut tags = Vec::new();
        for line in out.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 5 {
                continue;
            }
            // annotated tag 的 `objectname` 是 tag 对象；`*objectname` 才是它指向的 commit。
            let sha = if fields[1] == "tag" && !fields[3].is_empty() { fields[3] } else { fields[2] };
            if sha.is_empty() {
                continue;
            }
            tags.push(Tag {
                t: fields[0].to_string(),
                sha: sha.to_string(),
                date: (!fields[4].is_empty()).then(|| fields[4].to_string()),
            });
        }
        tags.sort_by(|a, b| natural_cmp(&b.t, &a.t));
        Ok(tags)
    }

    /// `GET …/upstream/:id/tags`：镜像 tag 清单 + 镜像状态。没镜像/没 tag → 空数组，不 500。
    pub fn tags(&self, name: &str) -> Result<TagList> {
        let name = clean_name(name)?.to_string();
        self.source(&name)?;
        let dir = self.data.join("upstream").join(&name);
        if !dir.join(".git").is_dir() {
            return Ok(TagList { mirror: "missing", mirror_head: None, tags: Vec::new() });
        }
        Ok(TagList {
            mirror: "ready",
            mirror_head: self.head_any(&dir),
            tags: self.mirror_tags(&dir)?,
        })
    }

    /// `GET …/upstream/diff?name=&from=&to=`（#125）：两个版本之间差了多少、动了哪些文件。
    ///
    /// **纯只读、不出网**：只读 `data/upstream/<name>/` 镜像的 git 对象（`rev-parse` 解析 ref +
    /// `git diff --numstat/--name-status`），绝不 fetch / clone。
    ///
    /// - 镜像不存在 → `NotFound`（404，「先 refresh」）；
    /// - `from` 解析不出来 → `BadTag`（400 + 现有 tag 清单，与 #104 的 pin 400 同口径）；
    /// - `to` 缺省 = 镜像当前 HEAD；`from == to` → 空数组 + 全 0（不是错）；
    /// - 文件条目 > 500 → 截到 500、`truncated:true`（`summary` 仍给全量总数）。
    pub fn diff(&self, name: &str, from: Option<&str>, to: Option<&str>) -> Result<VersionDiff> {
        let name = clean_name(name)?.to_string();
        let source = self.source(&name)?;
        let from_raw = clean_git_arg("from", from)?
            .ok_or_else(|| RepoError::BadRequest("diff 需要 from（tag / sha / 分支名）".into()))?;
        let to_raw = clean_git_arg("to", to)?;
        let to_label = to_raw.clone().unwrap_or_else(|| "HEAD".to_string());

        let dir = self.data.join("upstream").join(&name);
        if !dir.join(".git").is_dir() {
            return Err(RepoError::NotFound(format!("{name}: 还没拉过镜像 —— 先 refresh")));
        }
        // 解析 ref → 完整 sha（与 pin 的 resolve_commit 同一套 `rev-parse --verify <ref>^{commit}`），
        // 但**不触发任何拉取**：只认镜像里已经存在的对象。
        let resolve = |raw: &str| -> Option<String> {
            as_commit(&git::git_ok(&dir, &["rev-parse", "--verify", &format!("{raw}^{{commit}}")]).ok()?)
        };
        let tagged = |raw: &str| -> Result<String> {
            match resolve(raw) {
                Some(sha) => Ok(sha),
                None => Err(RepoError::BadTag {
                    source: source.name.clone(),
                    tag: raw.to_string(),
                    problem: "解析不出来（from / to 得是镜像里真实存在的 tag / sha / 分支名）".into(),
                    tags: self.mirror_tags(&dir)?,
                }),
            }
        };
        let from_sha = tagged(&from_raw)?;
        let to_sha = match &to_raw {
            Some(raw) => tagged(raw)?,
            None => self.head_any(&dir).ok_or_else(|| {
                RepoError::NotFound(format!("{name}: 镜像里找不到 HEAD —— 先 refresh"))
            })?,
        };

        if from_sha == to_sha {
            return Ok(VersionDiff {
                name: source.name.clone(),
                from: VersionDiffRef { r#ref: from_raw, sha: from_sha },
                to: VersionDiffRef { r#ref: to_label, sha: to_sha },
                summary: VersionDiffSummary { files: 0, added: 0, deleted: 0 },
                files: Vec::new(),
                truncated: false,
            });
        }

        // 两个提交都用完整 sha 传给 git，避免 ref 歧义 / 参数注入；`-M` 开重命名检测。
        let name_status = git::git_ok(
            &dir,
            &["diff", "--name-status", "-z", "-M", &from_sha, &to_sha],
        )?;
        let numstat = git::git_ok(
            &dir,
            &["diff", "--numstat", "-z", "-M", &from_sha, &to_sha],
        )?;
        let counts = parse_numstat_z(&numstat);
        // 遍历时只保留前 DIFF_MAX_FILES 条，别为了列全部文件把整份 diff 都 push 进内存
        // （票面动机：确认层只取前几条 + 总数，不该吃满内存）；summary 用累加计数器算全量，
        // `summary.files` 仍是全量总数。
        let mut files = Vec::new();
        let mut total: usize = 0;
        let mut added_total: u64 = 0;
        let mut deleted_total: u64 = 0;
        for (code, from_path, path) in parse_name_status_z(&name_status) {
            total += 1;
            // numstat 与 name-status 是同一次 diff 的两条输出，理论上逐条对得上（rename 的
            // numstat key 是新路径）。对不上时**不拿 0 冒充「没变化」**——那会把「行数未知」
            // 谎报成「改 0 行」。留 None 让 added/deleted 走「未知」，`binary` 也不硬判 true
            // （缺条目 ≠ 二进制；二进制只认 numstat 明确给的 `-`）。
            let (added, deleted, binary) = match counts.get(&path).copied() {
                Some((a, d)) => {
                    let binary = (a.is_none() || d.is_none()).then_some(true);
                    (a, d, binary)
                }
                None => (None, None, None),
            };
            added_total += added.unwrap_or(0);
            deleted_total += deleted.unwrap_or(0);
            let state = match code {
                'A' => "added",
                'D' => "deleted",
                'R' => "renamed",
                // 复制默认关，真出现就当「新增」报（别造一个票面没有的 state）。
                'C' => "added",
                _ => "modified",
            };
            if files.len() < DIFF_MAX_FILES {
                files.push(VersionDiffFile {
                    path,
                    state,
                    from_path: (code == 'R').then_some(from_path).flatten(),
                    added,
                    deleted,
                    binary,
                });
            }
        }
        // summary 是全量：确认层要的是「总共差了多少」，不是「列出来这几条」。
        let summary = VersionDiffSummary {
            files: total,
            added: added_total,
            deleted: deleted_total,
        };
        let truncated = total > DIFF_MAX_FILES;
        Ok(VersionDiff {
            name: source.name.clone(),
            from: VersionDiffRef { r#ref: from_raw, sha: from_sha },
            to: VersionDiffRef { r#ref: to_label, sha: to_sha },
            summary,
            files,
            truncated,
        })
    }

    /// `GET …/upstream/:id/check`：`git ls-remote --tags` 比对最新 tag，**只查不拉**。
    ///
    /// **不落盘**（成功失败都不写 cache / Health）、不动镜像、不动 pin；出网失败回
    /// `unreachable:true`，只影响这一条探测，不在这条腿上判死、不阻塞 Desk 的定时探测。
    pub fn check_latest(&self, name: &str) -> Result<VersionCheck> {
        let source = self.source(name)?;
        let checked_at = chrono_like_now();
        // 这条腿是 Desk 的定时探测：**成功失败都不落盘**（不写 check 缓存、不写 Health、
        // 不清连败计数）。判死证据只归 refresh / POST check —— 一个 GET 不该改任何状态。
        let auth = self.auth_for(&source)?;
        let raw = match self.git_ok_auth(auth.as_ref(), &self.root, &["ls-remote", "--tags", &source.url]) {
            Ok(raw) => raw,
            Err(_) => {
                return Ok(VersionCheck {
                    latest: None,
                    latest_sha: None,
                    behind: 0,
                    checked_at,
                    unreachable: Some(true),
                });
            }
        };
        let tags = remote_tags(&raw);
        let latest = tags.first().cloned();
        let behind = behind_count(&tags, source.tag.as_deref(), source.version.as_ref().map(|v| v.commit.as_str()));
        Ok(VersionCheck {
            latest: latest.as_ref().map(|row| row.t.clone()),
            latest_sha: latest.map(|row| row.sha),
            behind,
            checked_at,
            unreachable: None,
        })
    }

    fn pin_journal(&self, dir: &Path) -> Option<PinJournal> {
        fs::read_to_string(dir.join(PIN_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
    }

    /// 回执 + 幂等锚落盘。**写失败必须冒出去**：吞掉就等于「变更落了、回执没落」，
    /// 下一次同 requestId 的重放会重新钉一遍、version 再涨。
    fn write_pin_journal(&self, dir: &Path, journal: &PinJournal) -> Result<()> {
        let body = serde_json::to_string_pretty(journal).map_err(|e| RepoError::Io(e.to_string()))?;
        fs::write(dir.join(PIN_FILE), format!("{body}\n")).map_err(|e| RepoError::Io(e.to_string()))
    }

    /// `check` 只问 refs 并写缓存，不下载任何对象、不改镜像文件。
    ///
    /// #102：单条查询失败 → 带 `kind` 的错误；批量查询里坏的那条进 `errors`，
    /// 其余照常回 `checks`（一条死链不该让整个面板问不了）。
    pub fn check(&self, name: Option<&str>) -> Result<CheckReport> {
        let single = name.is_some();
        let sources = match name {
            Some(name) => vec![self.source(name)?],
            None => self.sources()?,
        };
        let mut report = CheckReport::default();
        for source in sources {
            match self.check_one(&source) {
                Ok(cache) => {
                    // 一次成功的出网就是「远端还活着」的证据：连抖三次的计数到此为止。
                    self.clear_health(&source.name);
                    report.checks.push(cache);
                }
                Err(error) => {
                    let error = self.note_failure(&source.name, error);
                    if single {
                        return Err(error);
                    }
                    match error {
                        RepoError::Upstream { source, kind, message } => {
                            report.errors.push(UpstreamFailure { source, error: message, kind });
                        }
                        other => return Err(other),
                    }
                }
            }
        }
        Ok(report)
    }

    fn check_one(&self, source: &Source) -> Result<CheckCache> {
        let dir = self.mirror(&source.name)?;
        let auth = self.auth_for(source)?;
        let raw = self.git_ok_auth(auth.as_ref(), &self.root, &["ls-remote", &source.url])?;
        let Some(head) = remote_head(&raw, source.branch.as_deref()) else {
            // 远端答了话却一个 ref 都没有：仓被清空 / 被重定向到空仓。
            // 分不出是哪种（git 会自己跟重定向），按票面并进 `repo-gone`；
            // 这同样是出网之后拿到的证据，不是猜的。先记证据再回错，别让调用方
            // 再判一次（`note_failure` 认不出这句话，不会重复计数）。
            let message = format!("{}: 远端一个 ref 都没读出来（仓被清空或重定向到空仓）", source.name);
            self.record_failure(&source.name, DeadReason::RepoGone);
            return Err(RepoError::Upstream { source: source.name.clone(), kind: DeadReason::RepoGone, message });
        };
        let cache = CheckCache {
            head: head.clone(),
            at: chrono_like_now(),
            skills: self.states_against(&source.name, &dir, &head),
        };
        let path = dir.join(CHECK_FILE);
        fs::write(&path, serde_json::to_string_pretty(&cache).unwrap_or_default())
            .map_err(|e| RepoError::Io(e.to_string()))?;
        Ok(cache)
    }

    // ------------------------------------------------------------ #103 凭证注入

    /// 一份凭证包的元数据（`elements/packages/<id>.json`）。
    ///
    /// 值不在那里（也永远不许在那里）：这里只取 `ckind` / `host` / `insecure_tls` 三格。
    fn credential_spec(&self, id: &str, source: &str) -> Result<crate::credentials::Spec> {
        let Some(root) = &self.elements else {
            return Err(self.auth_error(source, format!("凭证包 {id} 的元数据读不到（没有元素库根）")));
        };
        let path = root.join("packages").join(format!("{id}.json"));
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => {
                return Err(self.auth_error(source, format!("凭证包 {id} 不在元素库里")));
            }
        };
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| self.auth_error(source, format!("凭证包 {id} 的 JSON 读不出来：{e}")))?;
        if value.get("kind").and_then(serde_json::Value::as_str) != Some("credential") {
            return Err(self.auth_error(source, format!("凭证包 {id} 不是 credential（kind 不对）")));
        }
        crate::credentials::Spec::from_package(&value).map_err(|problem| {
            self.auth_error(source, format!("凭证包 {id} 的 {}：{}", problem.field, problem.problem))
        })
    }

    /// 带 `credential` 的源 → 注入上下文；匿名源 → `None`（老行为，一个字节都不变）。
    ///
    /// 包的**值**缺了、包不在、元数据坏了，一律 `auth-failed`：那是凭证问题，不会自愈。
    fn auth_for(&self, source: &Source) -> Result<Option<GitAuth>> {
        let Some(id) = source.credential.as_deref() else { return Ok(None) };
        let Some(secret) = self.credentials().get(id) else {
            return Err(self.auth_error(
                source.name.as_str(),
                format!("凭证包 {id} 没有值 —— 打开元素页填一次（缺值不是匿名）"),
            ));
        };
        let spec = self.credential_spec(id, &source.name)?;
        Ok(Some(self.auth_env(&spec, &secret)?))
    }

    /// 把一份值变成一个「只管这一次 git」的临时候命目录 + 环境变量。
    ///
    /// **值不进 argv**：https 走 `GIT_ASKPASS` 脚本（脚本从 env 读），ssh 走临时 key 文件
    /// （路径进 `GIT_SSH_COMMAND`，key 内容不进去）。Drop 即删。
    fn auth_env(
        &self,
        spec: &crate::credentials::Spec,
        secret: &serde_json::Value,
    ) -> Result<GitAuth> {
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
        if spec.kind == crate::credentials::CredentialKind::SshKey {
            let dir = TempFiles::new(&self.data)?;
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
            crate::credentials::CredentialKind::UserPass => (
                secret.get("user").and_then(serde_json::Value::as_str).unwrap_or_default(),
                secret.get("pass").and_then(serde_json::Value::as_str).unwrap_or_default(),
            ),
            // GitHub 这一路认任意非空 user + token 当密码；API 源的 token 也走同一个形状。
            _ => ("x-access-token", secret.as_str().unwrap_or_default()),
        };
        let dir = TempFiles::new(&self.data)?;
        let askpass = dir.0.join("askpass.sh");
        fs::write(
            &askpass,
            "#!/bin/sh\n\
             # nous credential（每次出网临时生成，用完即删）。\
             值只从环境变量读，不进 argv、不进日志。\n\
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

    /// 一次「可能带凭证」的 git 调用：`-c` 配置拼在参数前面，环境变量交给 `git_with`。
    fn git_ok_auth(&self, auth: Option<&GitAuth>, root: &Path, args: &[&str]) -> Result<String> {
        let Some(auth) = auth else { return git::git_ok(root, args) };
        let mut full: Vec<&str> = Vec::with_capacity(auth.config.len() * 2 + args.len());
        for item in &auth.config {
            full.push("-c");
            full.push(item);
        }
        full.extend_from_slice(args);
        git::git_ok_with(root, &full, &auth.env)
    }

    /// 凭证问题的统一出口：`auth-failed` + 记一次健康证据（不会自愈，一次就判死；
    /// 成功跑通一次 refresh / check 会 `clear_health` 把它清掉）。
    fn auth_error(&self, source: &str, message: String) -> RepoError {
        self.record_failure(source, DeadReason::AuthFailed);
        RepoError::Upstream {
            source: source.to_string(),
            kind: DeadReason::AuthFailed,
            message
        }
    }

    // ------------------------------------------------------------ #102 死链证据

    fn health_path(&self, name: &str) -> Result<PathBuf> {
        Ok(self.data.join(HEALTH_DIR).join(format!("{}.json", clean_name(name)?)))
    }

    fn health(&self, name: &str) -> Option<Health> {
        let path = self.health_path(name).ok()?;
        fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok())
    }

    /// 记一次失败：同一种错误累加，换了种类从 1 重数。
    fn record_failure(&self, name: &str, kind: DeadReason) -> Option<Health> {
        let strikes = match self.health(name) {
            Some(prev) if prev.kind == kind => prev.strikes.saturating_add(1),
            _ => 1,
        };
        let health = Health { kind, strikes, at: chrono_like_now() };
        let path = self.health_path(name).ok()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).ok()?;
        }
        let body = serde_json::to_string_pretty(&health).ok()?;
        fs::write(path, body).ok()?;
        Some(health)
    }

    fn clear_health(&self, name: &str) {
        if let Ok(path) = self.health_path(name) {
            let _ = fs::remove_file(path);
        }
    }

    /// 现在判死吗？`unreachable` 要连着 `DEAD_STRIKES` 次；其余一次就够。
    fn dead_reason(&self, name: &str) -> Option<DeadReason> {
        let health = self.health(name)?;
        health.kind.deadly(health.strikes).then_some(health.kind)
    }

    /// 把一次失败翻成带 `kind` 的错误，并把证据记下来。
    /// 认得出的只有出网那几种；本地错误（盘满、镜像目录坏了）原样返回，不判死。
    fn note_failure(&self, name: &str, error: RepoError) -> RepoError {
        // 已经是判过类的（凭证缺值 / 元素库读不到 …）：别再按文案猜一次。
        if matches!(error, RepoError::Upstream { .. }) {
            return error;
        }
        let Some(kind) = classify_failure(&error.to_string()) else { return error };
        self.record_failure(name, kind);
        RepoError::Upstream { source: name.to_string(), kind, message: error.to_string() }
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
            // 脚标在 `nous.json` 里（用户可以手改）：这里是**唯一**先过 `clean_rel` 的边界 ——
            // 下游的 `tree_at` 假定入参已清，坏路径在这一步就按「这条跳过」处理（与旧行为一致）。
            let Ok(home) = clean_rel("path", &home) else { continue };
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
            // 上游死了就**不知道**远端是哪一版了：不许拿上次 check 的缓存冒充 same
            //（#102：死链源下已导入技能的 remote 一律 unknown）。
            // 孤儿（#100）优先于死链：源都不在订阅表里了，谈不上「死链」。
            let remote = if pinned_source.is_none() {
                "orphan".to_string()
            } else if self.dead_reason(&source).is_some() {
                "unknown".to_string()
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
        // 合仓后条目可能住在类别目录里（`工程/code-review`）：从真实相对目录开始走。
        let local_rel = crate::entries::entry_rel(&self.root, dir_name)
            .unwrap_or_else(|| dir_name.to_string());
        let root = self.root.join(local_rel);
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
            // #104：tag 清单只在镜像里现查（不联网、不新增存储）。没镜像 / 没 tag = 空。
            let tags = if ready {
                self.mirror_tags(&dir).unwrap_or_default()
            } else {
                Vec::new()
            };
            let latest = tags.first().cloned();
            // 门面失效有两种：tag 被删，或 tag 被改指向别的 commit（#104 票面两种都算）。
            let tag_orphan = source.tag.as_ref().is_some_and(|t| {
                tags.iter()
                    .find(|row| &row.t == t)
                    // 老数据可能存的是短 sha：锚是前缀也算同一版。
                    .is_none_or(|row| !anchor_matches(&row.sha, pinned))
            });
            let behind = behind_count(&tags, source.tag.as_deref(), pinned);
            let check = if ready { self.check_cache(&source.name) } else { None };
            // 死的是「远端更新」，不是库存：镜像还在就照常报 ready / bytes / entries。
            let dead_reason = self.dead_reason(&source.name);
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
                cur: source.tag.clone(),
                cur_sha: pinned.map(str::to_string),
                latest: latest.as_ref().map(|row| row.t.clone()),
                latest_sha: latest.map(|row| row.sha),
                behind,
                tag_orphan,
                newer: check.as_ref().is_some_and(|c| pinned.is_some_and(|p| c.head != p)),
                drift: head.as_ref().is_some_and(|h| pinned.is_some_and(|p| h != p)) || dirty,
                bytes,
                entries,
                check,
                dead: dead_reason.is_some(),
                dead_reason,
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
        // 端点上清一次就够：往里传的都是已清过的路径。
        let path = clean_rel("path", path)?;
        self.tree_clean(name, &path)
    }

    /// `path` **已过 [`clean_rel`]** 时的 tree 本体：`tree` / `compare` / `adopt` 共用，
    /// 各自在入口清一次，这里不再清第二遍。
    fn tree_clean(&self, name: &str, path: &str) -> Result<Vec<TreeItem>> {
        let source = self.source(name)?;
        let dir = self.mirror(name)?;
        let head = self.head(&dir, &source)?;
        self.tree_at(&dir, &head, path)
            .map_err(|error| path_gone(&source.name, path, error))
    }

    /// 在**给定 commit**上列目录（不 checkout）。`check` 拿它比「远端最新那一版」。
    ///
    /// **前提**：`path` 必须已过 [`clean_rel`]（空串 = 仓根）。清洗只发生在入口那一次，
    /// 这里不再重复。
    fn tree_at(&self, dir: &Path, head: &str, path: &str) -> Result<Vec<TreeItem>> {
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
        let text = git::git_ok(&dir, &["show", &format!("{head}:{path}")])
            .map_err(|error| path_gone(&source.name, &path, error))?;
        Ok(UpstreamFile { path, text })
    }

    /// 本地正文与上游 blob sha 逐个比：`same` / `diff` / `missing`。
    pub fn compare(&self, name: &str, path: &str) -> Result<Vec<ComparedFile>> {
        let source = self.source(name)?;
        let home = clean_rel("path", path)?;
        let dir = self.mirror(&source.name)?;
        let head = self.head(&dir, &source)?;
        self.compare_at(&source.name, &home, &dir, &head, &self.tree_clean(&source.name, &home)?)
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
        // 本地这条住在哪个相对目录（类别化后不再等于条目名）。
        let adopted = self.find_adopted(source, home);
        let local_name = adopted.unwrap_or_else(|| {
            Path::new(home).file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string()
        });
        let local_dir = crate::entries::entry_rel(&self.root, &local_name)
            .unwrap_or(local_name.clone());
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
        // 合仓后同名条目可能在某个类别目录里 —— 只查根下会放过重名。
        if target.exists() || crate::entries::entry_rel(&self.root, &target_name).is_some() {
            return Err(RepoError::Conflict {
                message: format!("{target_name}/ 已经在了 —— 换个名字或先归档本地这条"),
                current: None,
                etag: None,
            });
        }
        let items = self.tree_clean(&source.name, &home)?;
        let mirror = self.mirror(&source.name)?;
        let commit = self.head(&mirror, &source)?;
        let skill_sha = git::git_ok(&mirror, &["rev-parse", &format!("{commit}:{home}")])
            .unwrap_or_else(|_| commit.clone());
        let skill_sha = skill_sha.trim().to_string();
        // 邻居是**提示性质**：扫不动就当没有，绝不能因为它让一次 adopt 失败。
        let neighbors = if foot {
            self.neighbors_for(&mirror, &commit, &home, &items).unwrap_or_default()
        } else {
            Vec::new()
        };
        fs::create_dir_all(&target).map_err(|e| RepoError::Io(e.to_string()))?;
        let mut written = Vec::new();
        for item in items {
            let rel = item.path.strip_prefix(&format!("{home}/")).unwrap_or(&item.path);
            let rel_path = Path::new(rel);
            if rel_path.components().any(|c| !matches!(c, Component::Normal(_))) {
                return Err(RepoError::BadRequest(format!("上游路径不合法：{rel}")));
            }
            let content = git::git_bytes(&mirror, &["cat-file", "blob", &item.sha])?;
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
        if foot {
            // 历史是账本，不是 adopt 的前置条件：落盘失败不回滚已经导入的技能
            // （回错会让客户端重试，撞上「目标已存在」的 409）。
            let _ = self.record_adopt(&source.name, &home, &skill_sha);
        }
        // #105：adopt 才构成再分发 —— 把上游声明原样随包带一份。
        // `none`（看过、没文件）不拷也不拦；`custom`（有文件但认不出）照拷。
        // 老数据缺 `license` 键 = 没判过，也就没有 `license_file` 可拷（等下次 refresh 判）。
        // 取不到 blob（上游在那个 commit 里已删）→ 跳过，不拖垮导入；写盘失败 → 报错。
        if source.license.as_deref() != Some("none") {
            if let Some(file) = source.license_file.as_deref() {
                if let Ok(rel) = clean_rel("license_file", file) {
                    if !rel.is_empty() && !rel.contains('/') {
                        let dir = self.mirror(name)?;
                        if let Ok(content) = git::git_bytes(&dir, &["show", &format!("{commit}:{rel}")]) {
                            // 上游在那个 commit 里已经没有这份文件 → 跳过（声明取不到不是错）。
                            // 但**写盘失败必须报错**：静默少一份版权声明，比导入失败更坏（MIT 的硬要求）。
                            fs::write(target.join("LICENSE.upstream"), content)
                                .map_err(|e| RepoError::Io(e.to_string()))?;
                        }
                    }
                }
            }
        }
        Ok(AdoptResult {
            name: target_name,
            files: written,
            foot: foot.then_some(mark),
            neighbors,
        })
    }

    // ------------------------------------------------------------ #106 导入历史

    fn history_path(&self) -> PathBuf {
        self.data.join(HISTORY_FILE)
    }

    fn read_history(&self) -> Result<AdoptHistoryFile> {
        match fs::read_to_string(self.history_path()) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| RepoError::BadRequest(format!("{HISTORY_FILE} 不是合法 JSON：{e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AdoptHistoryFile::default()),
            Err(e) => Err(RepoError::Io(e.to_string())),
        }
    }

    fn write_history(&self, doc: &AdoptHistoryFile) -> Result<()> {
        let path = self.history_path();
        let body = serde_json::to_string_pretty(doc).map_err(|e| RepoError::Io(e.to_string()))?;
        let tmp = self.data.join(format!(".{HISTORY_FILE}-tmp-{}", std::process::id()));
        fs::write(&tmp, format!("{body}\n")).map_err(|e| RepoError::Io(e.to_string()))?;
        fs::rename(&tmp, &path).map_err(|e| RepoError::Io(e.to_string()))?;
        Ok(())
    }

    /// 该技能（`source` + 上游路径）的导入历史，最近在前；没导过 = 空数组。
    ///
    /// **不要求这个源现在还在 `sources.json` 里**：删了订阅又回来时，账本仍要看得见。
    pub fn history(&self, source: &str, skill: &str) -> Result<Vec<AdoptRecord>> {
        let source = clean_name(source)?;
        let skill = clean_rel("path", skill)?;
        if skill.is_empty() {
            return Err(RepoError::BadRequest("path 不能空".into()));
        }
        Ok(self
            .read_history()?
            .records
            .into_iter()
            .rev()
            .filter(|r| r.source == source && r.skill == skill)
            .collect())
    }

    fn record_adopt(&self, source: &str, skill: &str, sha: &str) -> Result<()> {
        let mut doc = self.read_history()?;
        doc.v = 1;
        doc.records.push(AdoptRecord {
            skill: skill.to_string(),
            source: source.to_string(),
            sha: sha.to_string(),
            adopted_at: chrono_like_now(),
            removed_at: None,
        });
        self.write_history(&doc)
    }

    /// 删除腿的收尾：把最近一条还没补 `removed_at` 的同技能记录补上。
    ///
    /// `foot` 是 `nous.json` 的 `upstream` 脚标（`<source>/<path>@<sha>`）。没有对应历史
    /// （老版本 adopt 过）就什么都不做 —— 老仓零变化。
    pub fn record_removal(&self, foot: &str) -> Result<bool> {
        let Some((left, sha)) = foot.rsplit_once('@') else { return Ok(false) };
        let Some((source, skill)) = left.split_once('/') else { return Ok(false) };
        let source = clean_name(source)?;
        let skill = clean_rel("path", skill)?;
        if skill.is_empty() {
            return Ok(false);
        }
        let mut doc = self.read_history()?;
        // 同一条技能可以用不同 `to` 导入多份；删哪份认脚标里的 sha。老账本里没有
        // 能对上的 sha（比如同一 sha 重导过）就退回最近一条还在仓里的记录。
        let live = |r: &AdoptRecord| {
            r.source == source && r.skill == skill && r.removed_at.is_none()
        };
        let found = doc
            .records
            .iter()
            .rposition(|r| live(r) && r.sha == sha)
            .or_else(|| doc.records.iter().rposition(live));
        let Some(at) = found else { return Ok(false) };
        doc.records[at].removed_at = Some(chrono_like_now());
        self.write_history(&doc)?;
        Ok(true)
    }

    // ------------------------------------------------------------ #106 依赖邻居

    /// 扫目标技能正文里提到的**同仓已知技能名**，按词边界匹配。
    ///
    /// 只报不代做；认不准宁可漏报（宁缺勿滥），`present` = 用户技能仓里有没有这个目录。
    fn neighbors_for(
        &self,
        dir: &Path,
        head: &str,
        home: &str,
        items: &[TreeItem],
    ) -> Result<Vec<AdoptNeighbor>> {
        let all = self.tree_at(dir, head, "")?;
        let mut known = std::collections::BTreeSet::new();
        for item in all {
            let Some(home) = item.path.strip_suffix("SKILL.md") else { continue };
            let Some(name) = Path::new(home.trim_end_matches('/')).file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.is_empty() && !name.starts_with('.') {
                known.insert(name.to_string());
            }
        }
        let mut text = String::new();
        for item in items {
            // 只扫正文；图片 / 压缩包这类二进制跳过（宁可漏报，别让字节串撞出邻居）。
            if item.size > 2 * 1024 * 1024 || is_binary_path(&item.path) {
                continue;
            }
            let Ok(bytes) = git::git_bytes(dir, &["cat-file", "blob", &item.sha]) else { continue };
            text.push_str(&String::from_utf8_lossy(&bytes));
            text.push('\n');
        }
        let self_name = Path::new(home).file_name().and_then(|n| n.to_str()).unwrap_or("");
        Ok(known
            .into_iter()
            .filter(|name| name != self_name && mentions_word(&text, name))
            .map(|skill| AdoptNeighbor { present: crate::entries::entry_rel(&self.root, &skill).is_some(), skill })
            .collect())
    }
}

/// 附件类扩展名不算正文。未知扩展名按文本处理 —— 宁可多扫，也不漏掉不带后缀的正文。
fn is_binary_path(path: &str) -> bool {
    const BINARY: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "pdf", "zip", "gz", "tgz", "bz2",
        "xz", "7z", "rar", "woff", "woff2", "ttf", "otf", "wasm", "so", "dll", "dylib",
        "mp3", "mp4", "mov", "webm", "wav", "ogg", "class", "jar", "bin",
    ];
    let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else { return false };
    BINARY.iter().any(|b| ext.eq_ignore_ascii_case(b))
}

/// #106：词边界匹配 —— `grill` 不能命中 `grilling` / `grill-based`。
///
/// 边界字符是 ASCII 字母数字、下划线、连字符：技能名本身可以带连字符，
/// 所以 `code-review` 只在整词出现时才算。中文包着英文名时按边界算（`用 grill 时`）。
fn mentions_word(text: &str, word: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let word = word.to_ascii_lowercase();
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    text.match_indices(&word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// #103：一次出网 git 的凭证上下文。临时文件都在 `data/.auth/` 下，最后一份引用消失即删。
struct GitAuth {
    /// 追加给 git 的 `-c` 配置（自签证书按域放行）。
    config: Vec<String>,
    env: Vec<(String, String)>,
    /// 临时目录的所有权：删掉 askpass / key / known_hosts。
    _dir: Option<TempFiles>,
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

/// `GIT_SSH_COMMAND` 是 shell 串：路径里有空格 / 引号得先包起来。
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// #105：根目录的协议文件候选（不区分大小写，只看文件名不看位置）。
fn is_license_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper == "LICENSE"
        || upper.starts_with("LICENSE.")
        || upper == "COPYING"
        || upper.starts_with("COPYING.")
}

/// 多个候选同时存在时的确定性顺序：`LICENSE` → `LICENSE.*` → `COPYING` → `COPYING.*`，
/// 同一档按名字排。别让「磁盘枚举顺序」决定我们认哪一份。
fn license_name_rank(name: &str) -> (u8, String) {
    let upper = name.to_ascii_uppercase();
    let rank = if upper == "LICENSE" {
        0
    } else if upper.starts_with("LICENSE.") {
        1
    } else if upper == "COPYING" {
        2
    } else {
        3
    };
    (rank, upper)
}

/// #105：只认文件头里的常见串，认不出就是 `custom`（有文件 != 认得出协议）。
///
/// 不解析全文、不做合规判断：这一格是给 Desk 亮一行提示用的，不是律师。
/// 顺序要紧：`Affero` / `Lesser` 都含 `GNU GENERAL PUBLIC LICENSE`，得先判。
fn detect_license(text: &str) -> &'static str {
    // 只扫头部：真 LICENSE 的判定信息都在开头；也避免把一整个大文件搬进内存比较。
    let head: String = text.chars().take(8192).collect::<String>().to_ascii_lowercase();
    let has = |needle: &str| head.contains(needle);
    // 值域是封闭的（wire.md）：认出版本才报具体名字，认出版本结构但读不出版本 → custom。
    if has("gnu affero general public license") {
        return if has("version 3") { "AGPL-3.0" } else { "custom" };
    }
    if has("gnu lesser general public license") {
        return if has("version 3") {
            "LGPL-3.0"
        } else if has("version 2.1") {
            "LGPL-2.1"
        } else {
            "custom"
        };
    }
    if has("gnu general public license") {
        return if has("version 3") {
            "GPL-3.0"
        } else if has("version 2") {
            "GPL-2.0"
        } else {
            "custom"
        };
    }
    if has("apache license") {
        return "Apache-2.0";
    }
    if has("mozilla public license") {
        return "MPL-2.0";
    }
    if has("redistribution and use in source and binary forms") {
        return if has("neither the name") { "BSD-3-Clause" } else { "BSD-2-Clause" };
    }
    if has("mit license") || has("permission is hereby granted, free of charge") {
        return "MIT";
    }
    "custom"
}

/// #126：把「git 说这个对象不在 HEAD 的树里」归一成 `PathGone`（404），其余原样冒出去。
///
/// **判定只在这一处**（三个端点共用）：`tree` 覆盖 `tree` 与 `files`（`compare` 走它），
/// `file` 是另一条 git 出口。`git_ok_with` 那条通用出口不吞错 —— 盘满 / 镜像坏了 / git
/// 起不来仍走 `Io` → 500（那才是「服务端算错了」）。
///
/// 自由函数而不是方法：它不读 `self`，挂进 `impl Upstream` 里是个假的方法。
fn path_gone(source: &str, path: &str, error: RepoError) -> RepoError {
    if classify_path_gone(&error.to_string()) {
        RepoError::PathGone { source: source.to_string(), path: path.to_string() }
    } else {
        error
    }
}

/// #126：「这个对象不在当前 HEAD 的树里」的归一判据（`tree` / `file` / `files` 三处共用）。
///
/// 认的只有 git 自己吐的这几种句子（stderr 已被 `git.rs` 钉成 C locale，中文机也一致）：
///
/// - `fatal: Not a valid object name <head>:<path>` —— `ls-tree` 找不到这个树对象；
/// - `fatal: path '<p>' does not exist in '<head>'` / `exists on disk, but not in` —— `show` 找不到 blob。
///
/// **不认的太多，所以只能白名单**：盘满（`No space left on device`）、镜像对象库坏了
/// （`not a tree object` / `bad object` / `Could not read`）、git 起不来 —— 那些是 `Io`，
/// 仍是 500。`Not a valid object name` 归我们也不怕误判：`head` 是刚从镜像 `rev-parse`
/// 出来的完整 sha，能指错的只剩 `:<path>` 这一段。
fn classify_path_gone(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("not a valid object name")
        || text.contains("does not exist in")
        || text.contains("exists on disk, but not in")
}

/// 出网失败的分类：**只按 git 自己吐出来的那行文本判** —— 那是我们拿得到的唯一证据，
/// 不猜、不按地址猜。认不出来的一律 `None`（本地错误：盘满、镜像目录不可写、分支不存在）。
///
/// 顺序要紧：`gone` 在 `auth` 前面 —— 私有仓在 https 下就是回 404，而
/// `Could not read from remote repository` 在「仓没了」和「ssh 拒认」里都会出现。
fn classify_failure(text: &str) -> Option<DeadReason> {
    let text = unquote(&text.to_ascii_lowercase());
    // 只用 `returned error: 404` 这种整句匹配：地址里带 :4040 的端口号不能算了。
    const GONE: &[&str] = &[
        "returned error: 404",
        "404 not found",
        // git 对 404 的经典说法：`fatal: repository '<url>' not found`。
        "not found",
        "repository not found",
        "does not appear to be a git repository",
        "does not exist",
    ];
    const AUTH: &[&str] = &[
        "returned error: 401",
        "returned error: 403",
        "authentication failed",
        "permission denied",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "invalid username or password",
        "access denied",
        "could not read from remote repository",
    ];
    const MOVED: &[&str] = &["returned error: 410", "moved permanently", "has been moved"];
    const UNREACHABLE: &[&str] = &[
        "could not resolve host",
        "temporary failure in name resolution",
        "connection refused",
        "connection timed out",
        "operation timed out",
        "timed out",
        "network is unreachable",
        "no route to host",
        "failed to connect",
        "connection reset",
        "early eof",
        "remote end hung up unexpectedly",
        "could not resolve hostname",
    ];
    let hit = |patterns: &[&str]| patterns.iter().any(|p| text.contains(p));
    if hit(GONE) {
        return Some(DeadReason::RepoGone);
    }
    if hit(AUTH) {
        return Some(DeadReason::AuthFailed);
    }
    if hit(MOVED) {
        return Some(DeadReason::Moved);
    }
    if hit(UNREACHABLE) {
        return Some(DeadReason::Unreachable);
    }
    None
}

/// 把 `'…'` / `"…"` 里的内容剔掉：那是用户给的地址，里面可以有 `not-found` / `404`
/// 之类的字样。证据只能来自 git 自己的话，不能来自我们传进去的参数。
fn unquote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => {}
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None => out.push(ch),
        }
    }
    out
}

/// `git ls-remote --tags` 的输出 → tag 清单（annotated tag 剥壳成 commit，按版本号新→旧）。
///
/// `ls-remote` 不给日期，所以这里的 `date` 恒为 `None`；日期只有镜像里现查才有
///（`mirror_tags`）。顺序在本地用 `natural_cmp` 排，不依赖 git 的 `--sort`：
/// 镜像清单与远端清单必须用同一把尺，否则 `behind` 会在两个端点里差一个。
fn remote_tags(raw: &str) -> Vec<Tag> {
    let mut order: Vec<String> = Vec::new();
    let mut map: std::collections::HashMap<String, Tag> = std::collections::HashMap::new();
    for line in raw.lines() {
        let Some((sha, reference)) = line.split_once('\t') else { continue };
        let Some(rest) = reference.strip_prefix("refs/tags/") else { continue };
        if let Some(name) = rest.strip_suffix("^{}") {
            if let Some(tag) = map.get_mut(name) {
                tag.sha = sha.to_string();
            } else {
                order.push(name.to_string());
                map.insert(name.to_string(), Tag { t: name.to_string(), sha: sha.to_string(), date: None });
            }
            continue;
        }
        if map.contains_key(rest) {
            continue;
        }
        order.push(rest.to_string());
        map.insert(rest.to_string(), Tag { t: rest.to_string(), sha: sha.to_string(), date: None });
    }
    // `order` 里可能有被剥壳行提前建档的名字：按 `map` 收一遍，避免重复。
    let mut tags: Vec<Tag> = order.into_iter().filter_map(|name| map.remove(&name)).collect();
    tags.sort_by(|a, b| natural_cmp(&b.t, &a.t));
    tags
}

/// 认的这一版在 `tags`（新→旧）里的位置 = 后面还有几个 tag。
///
/// 先认门面 tag、再认锚：上游删了 tag 时锚还能对上别的 tag 就算得出来（`tag_orphan` 时不丢）。
/// 都对不上 / 没钉过 → 0（“算不出来” 与 “最新” 同一个数，界面上两者都不报落后）。
fn behind_count(tags: &[Tag], cur: Option<&str>, cur_sha: Option<&str>) -> u64 {
    let Some(cur_sha) = cur_sha else { return 0 };
    for (index, tag) in tags.iter().enumerate() {
        if cur.is_some_and(|name| name == tag.t) || anchor_matches(&tag.sha, Some(cur_sha)) {
            return index as u64;
        }
    }
    0
}

/// 锚对上一版 tag 没有：tag 的 sha 是完整 40 位，老数据里的锚可能是 7-39 位前缀。
fn anchor_matches(tag_sha: &str, anchor: Option<&str>) -> bool {
    let Some(anchor) = anchor else { return false };
    tag_sha == anchor || tag_sha.starts_with(anchor)
}

/// 版本号的自然序（`v1.10.0` > `v1.9.0`）：数字段按数值比，其余按字节比。
///
/// 只用来说明「谁是新的」，不当作 semver —— 前缀里那些预发布标记按字面排序就够了。
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.is_empty(), b.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (false, false) => {}
        }
        let a_digit = a[0].is_ascii_digit();
        let b_digit = b[0].is_ascii_digit();
        if a_digit && b_digit {
            let ae = a.iter().position(|c| !c.is_ascii_digit()).unwrap_or(a.len());
            let be = b.iter().position(|c| !c.is_ascii_digit()).unwrap_or(b.len());
            let at = trim_zeros(&a[..ae]);
            let bt = trim_zeros(&b[..be]);
            let ord = at.len().cmp(&bt.len()).then_with(|| at.cmp(bt));
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[ae..];
            b = &b[be..];
        } else if !a_digit && !b_digit {
            let ae = a.iter().position(u8::is_ascii_digit).unwrap_or(a.len());
            let be = b.iter().position(u8::is_ascii_digit).unwrap_or(b.len());
            let ord = a[..ae].cmp(&b[..be]);
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[ae..];
            b = &b[be..];
        } else {
            // 一边是数字段、一边不是：按字节定序，保证比较是全序。
            return a.cmp(b);
        }
    }
}

fn trim_zeros(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| *b != b'0').unwrap_or(bytes.len());
    &bytes[start..]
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

/// `git diff --name-status -z -M` 的输出 → `[(状态字母, 旧路径?, 新路径)]`。
///
/// `-z` 下每条记录以 NUL 分隔：普通是 `X\0path\0`，重命名/复制是 `R<score>\0old\0new\0`。
fn parse_name_status_z(raw: &str) -> Vec<(char, Option<String>, String)> {
    let mut out = Vec::new();
    let mut it = raw.split('\0');
    while let Some(status) = it.next() {
        let status = status.trim();
        if status.is_empty() {
            continue;
        }
        let Some(code) = status.chars().next() else { continue };
        if code == 'R' || code == 'C' {
            let old = it.next().unwrap_or("");
            let new = it.next().unwrap_or("");
            if new.is_empty() {
                continue;
            }
            out.push((code, Some(old.to_string()), new.to_string()));
        } else {
            let path = it.next().unwrap_or("");
            if path.is_empty() {
                continue;
            }
            out.push((code, None, path.to_string()));
        }
    }
    out
}

/// `git diff --numstat -z -M` 的输出 → `新路径 -> (added, deleted)`。
///
/// `-z` 下普通行是 `added\tdeleted\tpath\0`；重命名行的路径位是空，
/// 接着两段 NUL 分别是旧路径、新路径。`-`（二进制）解析成 `None` —— 就是「没有行数」。
fn parse_numstat_z(raw: &str) -> std::collections::HashMap<String, (Option<u64>, Option<u64>)> {
    let mut out = std::collections::HashMap::new();
    let mut it = raw.split('\0');
    while let Some(header) = it.next() {
        if header.is_empty() {
            continue;
        }
        let mut parts = header.splitn(3, '\t');
        let add = parts.next().unwrap_or("");
        let del = parts.next().unwrap_or("");
        let third = parts.next().unwrap_or("");
        let path = if third.is_empty() {
            // 重命名：先旧路径、再新路径。
            let _old = it.next().unwrap_or("");
            it.next().unwrap_or("").to_string()
        } else {
            third.to_string()
        };
        if path.is_empty() {
            continue;
        }
        let count = |v: &str| v.parse::<u64>().ok();
        out.insert(path, (count(add), count(del)));
    }
    out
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

#[cfg(test)]
mod tests {
    use super::{
        anchor_matches, behind_count, classify_failure, classify_path_gone, detect_license,
        is_license_name, license_name_rank, natural_cmp, remote_tags, DeadReason, Tag,
    };

    /// 分类只认 git 吐出来的原文：这些串是实测敲出来的（见 坑.md）。
    #[test]
    fn failure_text_maps_to_the_closed_enum() {
        let cases = [
            ("fatal: repository 'https://x/y.git/' not found", DeadReason::RepoGone),
            ("The requested URL returned error: 404", DeadReason::RepoGone),
            ("git@github.com: Permission denied (publickey).", DeadReason::AuthFailed),
            ("fatal: could not read Username for 'https://x': terminal prompts disabled", DeadReason::AuthFailed),
            ("fatal: unable to access 'https://x/': The requested URL returned error: 403", DeadReason::AuthFailed),
            ("fatal: unable to access 'https://x/': The requested URL returned error: 410", DeadReason::Moved),
            ("fatal: unable to access 'https://x/': Could not resolve host: x", DeadReason::Unreachable),
            ("fatal: unable to access 'https://x/': Failed to connect to 127.0.0.1 port 1: Connection refused", DeadReason::Unreachable),
        ];
        for (text, want) in cases {
            assert_eq!(classify_failure(text), Some(want), "{text}");
        }
    }

    /// 地址里的字样不算证据：`https://x/not-found` 回 403 时要报 auth-failed。
    #[test]
    fn quoted_urls_do_not_leak_into_the_classification() {
        assert_eq!(
            classify_failure("fatal: unable to access 'https://x/not-found': The requested URL returned error: 403"),
            Some(DeadReason::AuthFailed)
        );
        assert_eq!(
            classify_failure("fatal: unable to access 'https://x/does-not-exist': The requested URL returned error: 401"),
            Some(DeadReason::AuthFailed)
        );
    }

    /// #105：文件头里的常见串 → 封闭的几种值；认不出就 `custom`。
    #[test]
    fn license_header_recognizes_common_kinds() {
        let cases = [
            ("MIT License\n\nCopyright (c) 2026 x\n\nPermission is hereby granted, free of charge…", "MIT"),
            ("Apache License\nVersion 2.0, January 2004\n", "Apache-2.0"),
            ("GNU GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007\n", "GPL-3.0"),
            ("GNU GENERAL PUBLIC LICENSE\nVersion 2, June 1991\n", "GPL-2.0"),
            ("GNU LESSER GENERAL PUBLIC LICENSE\nVersion 2.1, February 1999\n", "LGPL-2.1"),
            ("GNU AFFERO GENERAL PUBLIC LICENSE\nVersion 3, 19 November 2007\n", "AGPL-3.0"),
            ("GNU GENERAL PUBLIC LICENSE\nCopyright (c) someone\n", "custom"),
            ("Mozilla Public License Version 2.0\n", "MPL-2.0"),
            ("Redistribution and use in source and binary forms, with or without\nmodification, are permitted provided that the following conditions are met:\n\n1. …\n3. Neither the name of the copyright holder…", "BSD-3-Clause"),
            ("Redistribution and use in source and binary forms…", "BSD-2-Clause"),
            // 只认 spec 列的五个家族；ISC / Unlicense 不在里面 → custom（有文件 != 认得出）。
            ("ISC License\n\nCopyright (c) 2026 x\n", "custom"),
            ("This is free and unencumbered software released into the public domain.", "custom"),
            ("All rights reserved. Ask the author.\n", "custom"),
        ];
        for (text, want) in cases {
            assert_eq!(detect_license(text), want, "{text}");
        }
    }

    /// #105：候选只认根目录那几种写法（不区分大小写），目录名里的不算。
    #[test]
    fn license_candidates_match_case_insensitively() {
        for name in ["LICENSE", "license", "LICENSE.md", "License.txt", "COPYING", "copying.LESSER"] {
            assert!(is_license_name(name), "{name}");
        }
        for name in ["LICENSES", "COPYING2", "LICENSE2", "README.md", "SKILL.md", "licenses/LICENSE"] {
            assert!(!is_license_name(name), "{name}");
        }
        // 同一档按名字排；LICENSE 永远先于 COPYING。
        assert!(license_name_rank("LICENSE") < license_name_rank("LICENSE.md"));
        assert!(license_name_rank("LICENSE.md") < license_name_rank("COPYING"));
    }

    /// 本地错误不是死链证据：盘满、镜像目录坏了都不许标 dead。
    #[test]
    fn local_failures_are_not_evidence() {
        let cases = [
            "git clone 失败：fatal: could not create work tree dir 'x': No space left on device",
            "镜像里没有可用分支",
            "git fetch 失败：error: unable to write new index file",
            // 端口号里的 404 / 401 不能当状态码（只认 `returned error: NNN`）。
            "fatal: unable to access 'http://127.0.0.1:4040/x/': The requested URL returned error: 500",
        ];
        for text in cases {
            assert_eq!(classify_failure(text), None, "{text}");
        }
    }

    /// #126：上游漂移的句子 → path-gone；盘满 / 镜像对象库坏了 → 仍是本地错误（500）。
    #[test]
    fn object_missing_text_is_narrowly_classified_as_path_gone() {
        // 下面这几行是 C locale 下实测敲出来的（`ls-tree` / `show` 的两个出口）。
        let gone = [
            "git ls-tree 失败：fatal: Not a valid object name 4b825dc642cb6eb9a060e54bf8d69288fbee4904:ask-matt",
            "git ls-tree 失败：fatal: Not a valid object name HEAD:empty",
            "git show 失败：fatal: path 'demo/SKILL.md' does not exist in '4b825dc642cb6eb9a060e54bf8d69288fbee4904'",
            "git show 失败：fatal: path 'empty' exists on disk, but not in '4b825dc642cb6eb9a060e54bf8d69288fbee4904'",
        ];
        for text in gone {
            assert!(classify_path_gone(text), "{text}");
        }

        // 负面：这些是「服务端真的出了事」，不许被归一成 404。
        let io = [
            "git ls-tree 失败：fatal: not a tree object",
            "git show 失败：fatal: bad object 689fc6dfe0ed6a4b6e785cb2291b13352d520f38:demo/SKILL.md",
            "git ls-tree 失败：error: Could not read 4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "git clone 失败：fatal: could not create work tree dir 'x': No space left on device",
            "git ls-tree 失败：fatal: not a git repository (or any of the parent directories): .git",
            "镜像里没有可用分支",
        ];
        for text in io {
            assert!(!classify_path_gone(text), "{text}");
        }
    }

    #[test]
    fn version_tags_sort_naturally_not_lexically() {
        use std::cmp::Ordering;
        assert_eq!(natural_cmp("v1.10.0", "v1.9.0"), Ordering::Greater);
        assert_eq!(natural_cmp("v2.4.0", "v2.4.0"), Ordering::Equal);
        assert_eq!(natural_cmp("v2.4.0", "v2.4.0-rc1"), Ordering::Less);
        assert_eq!(natural_cmp("v0.9.0", "v0.10.0"), Ordering::Less);
        // 前导零不当数值（001 == 1）。
        assert_eq!(natural_cmp("v1.01.0", "v1.1.0"), Ordering::Equal);
    }

    #[test]
    fn behind_counts_tags_newer_than_the_anchor() {
        let tags = vec![
            Tag { t: "v3.0.0".into(), sha: "c".into(), date: None },
            Tag { t: "v2.0.0".into(), sha: "b".into(), date: None },
            Tag { t: "v1.0.0".into(), sha: "a".into(), date: None },
        ];
        assert_eq!(behind_count(&tags, Some("v1.0.0"), Some("a")), 2);
        assert_eq!(behind_count(&tags, Some("v3.0.0"), Some("c")), 0, "最新 = 0");
        assert_eq!(behind_count(&tags, None, Some("b")), 1, "只认锚也能算");
        assert_eq!(behind_count(&tags, Some("v9.9.9"), Some("z")), 0, "对不上 = 0（算不出来）");
        assert_eq!(behind_count(&tags, None, None), 0, "没钉过 = 0");
        // 老数据存短 sha：锚是 tag 完整 sha 的前缀也算同一版。
        assert_eq!(behind_count(&tags, None, Some("c0")), 0, "短锚 c0 对不上 c");
        assert_eq!(behind_count(&tags, None, Some("b")), 1, "短锚 b 命中 v2.0.0");
    }

    #[test]
    fn short_anchor_matches_tag_sha_prefix() {
        assert!(anchor_matches("abcdef0123", Some("abcdef0")));
        assert!(anchor_matches("abcdef0123", Some("abcdef0123")));
        assert!(!anchor_matches("abcdef0123", Some("bcdef01")));
        assert!(!anchor_matches("abcdef0123", None));
    }

    #[test]
    fn ls_remote_tags_peel_annotated_tags() {
        // annotated tag：`refs/tags/v2` 是 tag 对象，`^{}` 才是 commit —— sha 必须取剥壳后的。
        let raw = "aaaa\trefs/tags/v1\nbbbb\trefs/tags/v2\ncccc\trefs/tags/v2^{}\n";
        let tags = remote_tags(raw);
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].t, "v2");
        assert_eq!(tags[0].sha, "cccc", "剥壳成 commit");
        assert_eq!(tags[1].t, "v1");
        assert_eq!(tags[1].sha, "aaaa", "轻量 tag 就是 commit");
        assert!(tags.iter().all(|row| row.date.is_none()), "ls-remote 不给日期");
    }
}
