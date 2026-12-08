//! pending / status / diff 的读视图。counts 从 git 现算，不在内存留第二份事实。

use std::path::Path;

use serde::Serialize;

use crate::error::Result;
use crate::git;

#[derive(Debug, Clone, Serialize)]
pub struct RepoStatus {
    pub root: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub dirty: bool,
    pub locked: bool,
    /// `origin` 的 URL；没配远端给 `None`（本地单用户也是合法用法）。
    /// 与 `PresetsAdmin::repo_view` 同口径 —— 客户端靠它决定「在浏览器打开」这个按钮画不画。
    pub remote: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingUnit {
    pub name: String,
    pub state: String,
    pub ahead_commits: usize,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Diff {
    pub before: String,
    pub after: String,
}


/// 已 commit 未 push 的条数。bare remote / 未设 upstream 时回退到 origin 的远端跟踪引用。
fn ahead_count(root: &Path) -> usize {
    for range in ["@{upstream}..HEAD", "HEAD..refs/remotes/origin/main", "HEAD..refs/remotes/origin/master"] {
        if let Ok(out) = git::git_ok(root, &["rev-list", "--count", range]) {
            if let Ok(n) = out.trim().parse() { return n; }
        }
    }
    0
}

fn unpushed_names(root: &Path) -> String {
    for range in ["@{upstream}..HEAD", "refs/remotes/origin/main..HEAD", "refs/remotes/origin/master..HEAD"] {
        if let Ok(out) = git::git_ok(root, &["log", "--name-only", "--pretty=format:", range, "--", "."]) {
            if !out.trim().is_empty() { return out; }
        }
    }
    String::new()
}

fn unit_of(rels: &[(String, String)], path: &str) -> String {
    for (rel, name) in rels {
        if path == rel || path.starts_with(&format!("{rel}/")) {
            return name.clone();
        }
    }
    path.split('/').next().unwrap_or(path).to_string()
}

pub fn status(root: &Path) -> Result<RepoStatus> {
    let head = git::git_ok(root, &["rev-parse", "HEAD"]).ok().map(|s| s.trim().to_string());
    let branch = git::git_ok(root, &["symbolic-ref", "--short", "HEAD"]).ok().map(|s| s.trim().to_string());
    let ahead = ahead_count(root);
    let behind = git::git_ok(root, &["rev-list", "--count", "HEAD..@{upstream}"])
        .ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let dirty = git::git_ok(root, &["status", "--porcelain"]).map(|s| !s.trim().is_empty()).unwrap_or(false);
    // 读不到 remote 不是错误：没配 origin 和「git 命令炸了」在这里都是「没有远端」。
    let remote = remote_url(root).ok().flatten();
    Ok(RepoStatus {
        root: root.to_string_lossy().into_owned(),
        head, branch, ahead, behind, dirty, locked: false, remote,
    })
}

/// tracked 未提交 / 未跟踪 / 已提交没推（`aheadCommits`）三种状态，按单元（顶层目录）分组。
pub fn pending(root: &Path) -> Result<Vec<PendingUnit>> {
    // `--untracked-files=all`：默认会把未跟踪目录折叠成 `工程/`，按条目分组就只剩
    // 一个类别名；publish 也会把整类目录当成一条提交。要每个文件都列出来。
    // `-- .`：只报**这个 kind 目录**里的改动。合仓后三种内容共用一个 git 仓，
    // 从 `Skill/` 里跑 status 会看见 `Prompt/`、`Extension/` 的脏文件；
    // 不限制的话某一个 kind 的「发布」会把别的 kind 的路径也拿去 `git add`。
    let porcelain = git::git_ok(root, &["status", "--porcelain", "--untracked-files=all", "--", "."])?;
    let ahead = ahead_count(root);
    let rels = crate::entries::entry_rels(root);
    let mut units: std::collections::BTreeMap<String, PendingUnit> = Default::default();
    for line in porcelain.lines() {
        // 行解析只留一份（`git::porcelain_entry`）：重命名取新路径、空路径跳过。
        let Some((code, path)) = git::porcelain_entry(line) else { continue };
        // `status --porcelain` 的路径是**仓库根**相对的（`Skill/工程/x`）：去掉 kind 前缀，
        // 再按条目分组，回给客户端的才是仓根相对路径。
        let path = git::strip_prefix(root, path);
        let name = unit_of(&rels, &path);
        let state = if code.starts_with("??") { "untracked" } else { "tracked" };
        let entry = units.entry(name.clone()).or_insert_with(|| PendingUnit {
            name: name.clone(), state: state.to_string(), ahead_commits: 0, paths: Vec::new(),
        });
        if entry.state == "untracked" && state == "tracked" { entry.state = state.to_string(); }
        entry.paths.push(path.clone());
    }
    if ahead > 0 {
        let names = unpushed_names(root);
        let mut seen = std::collections::BTreeSet::new();
        for line in names.lines() {
            let line = &git::strip_prefix(root, line);
            let name = unit_of(&rels, line);
            if name.is_empty() { continue; }
            seen.insert(name.clone());
            let entry = units.entry(name.clone()).or_insert_with(|| PendingUnit {
                name: name.clone(), state: "unpushed".into(), ahead_commits: 0, paths: Vec::new(),
            });
            entry.state = "unpushed".into();
            entry.ahead_commits = ahead;
            entry.paths.push(line.clone());
        }
        if seen.is_empty() {
            units.insert("<repo>".into(), PendingUnit {
                name: "<repo>".into(), state: "unpushed".into(), ahead_commits: ahead, paths: Vec::new(),
            });
        }
    }
    let mut out: Vec<_> = units.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// HEAD 里带这个前缀的路径。前缀按**段内口径**给（`<段>/<名>`），
/// 名册用它算 `tracked`：盘上有、仓里没 → 未发布。
pub fn tracked_paths(root: &Path, prefix: &str) -> Result<Vec<String>> {
    let prefix = prefix.trim().trim_matches('/');
    if prefix.is_empty() || prefix.contains("..") {
        return Err(crate::error::RepoError::BadRequest(format!("前缀非法：{prefix}")));
    }
    let needle = format!("{prefix}/");
    let out = git::git_ok(root, &["ls-files", "--", prefix])?;
    Ok(out
        .lines()
        .filter(|line| *line == prefix || line.starts_with(&needle))
        .map(str::to_string)
        .collect())
}

/// #112：一个条目比「已发布快照」差了几处文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EntryDraft {
    /// 新建 / 删除 / 同路径内容变了，各算一处（按路径去重）。
    pub files: usize,
    /// 条目目录超过 [`crate::MAX_FILES`]：`files` 只是下限，别当成精确值。
    pub truncated: bool,
}

/// 已发布快照用哪个 rev 读：发布端点（[`crate::publish_entry`]）把 dirty 路径
/// commit 再**推**到上游 —— 所以「真的发布出去了」的真相是上游跟踪引用，
/// 不是 HEAD（HEAD 还包含没推出去的本地提交）。
///
/// 没有远端 / 没设 upstream 时退到 `origin` 的远端跟踪引用；本地单用户仓
/// （完全没远端）才退到 HEAD：那里的 publish 就是一次本地 commit。
fn published_rev(root: &Path) -> Option<&'static str> {
    for candidate in ["@{upstream}", "refs/remotes/origin/main", "refs/remotes/origin/master"] {
        if git::git_ok(root, &["rev-parse", "--verify", "--quiet", candidate]).is_ok() {
            return Some(candidate);
        }
    }
    if git::git_ok(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok() {
        return Some("HEAD");
    }
    None
}

/// #112：一批条目比已发布快照各差几处文件（一次 GET 只起两个 git 子进程）。
///
/// 只读：一次 `ls-tree -r -z <published>` 拿快照里的 `(path, blob sha)`，一次
/// `hash-object --stdin-paths` 拿**所有条目**盘上文件的指纹，再按路径集合比一遍。
/// 不建缓存、不读索引区、不碰工作树。
///
/// 为什么保留内容指纹而不只比路径集合：同路径改正文也是「一处待发布」，
/// 只比路径集合会把「改了正文」静默算成 0 —— 那是判据失真，不是省一次 git。
/// 拍板记在 `docs/decisions.md`（2026-12-06 #112 一条）。
/// 文件集合的口径与 [`crate::list_entry_files`] 同一份遍历（[`crate::entries::walk`]）。
pub fn entry_draft_counts(
    root: &Path,
    names: &[String],
) -> Result<std::collections::BTreeMap<String, EntryDraft>> {
    let mut wanted = std::collections::BTreeSet::new();
    for name in names {
        // 清单里的名字是扩展自己报的；不合法（或根本不是目录名）就跳过这一条，
        // 不为一条坏名字把整批 draft 判死。
        if let Ok(name) = crate::check_name(name) {
            wanted.insert(name);
        }
    }

    // 快照（一个子进程，整个仓的树）。
    //
    // 合仓后路径第一段是类别（`工程/code-review/...`），不是条目名 —— 先算出每个
    // 条目的真实相对目录，再用「等于 rel 或以 `rel/` 开头」判断归属。
    let rels: std::collections::BTreeMap<String, String> = wanted
        .iter()
        .filter_map(|name| crate::entries::entry_rel(root, name).map(|rel| (name.clone(), rel)))
        .collect();
    let mut published: std::collections::BTreeMap<String, String> = Default::default();
    if let Some(rev) = published_rev(root) {
        if let Ok(listed) = git::git_ok(root, &["ls-tree", "-r", "-z", rev]) {
            for record in listed.split('\0') {
                // 形如 `100644 blob <sha>\t<path>`。
                let Some((left, path)) = record.split_once('\t') else { continue };
                let mut fields = left.split_whitespace();
                let Some(_mode) = fields.next() else { continue };
                let Some(_kind) = fields.next() else { continue };
                let Some(sha) = fields.next() else { continue };
                let path = &git::strip_prefix(root, path);
                if rels.values().any(|rel| path == rel || path.starts_with(&format!("{rel}/"))) {
                    published.insert(path.to_string(), sha.to_string());
                }
            }
        }
    }

    // 盘上：与 /files 共用的那一份遍历。
    let mut paths = Vec::new();
    let mut truncated: std::collections::BTreeMap<String, bool> = Default::default();
    for name in &wanted {
        let Some(rel) = rels.get(name) else { continue };
        let cut = crate::entries::walk(&root.join(rel), rel, &mut paths);
        truncated.insert(name.clone(), cut);
    }
    let disk_hashes = if paths.is_empty() {
        Vec::new()
    } else {
        let all: Vec<String> = paths.iter().map(|file| file.path.clone()).collect();
        git::hash_object_paths(root, &all)?
    };
    let mut disk: std::collections::BTreeMap<String, String> = Default::default();
    for (file, sha) in paths.iter().zip(disk_hashes) {
        disk.insert(file.path.clone(), sha);
    }

    let mut counts: std::collections::BTreeMap<String, EntryDraft> =
        wanted.iter().map(|name| (name.clone(), EntryDraft::default())).collect();
    let mut all: std::collections::BTreeSet<&str> =
        published.keys().map(String::as_str).collect();
    all.extend(disk.keys().map(String::as_str));
    for path in all {
        // 路径 → 条目：取「最长的那个 rel 前缀」（类别名可能和条目名重名，只按第一段
        // 切会在合仓后把一个类别算成一条条目）。
        let Some((unit, _)) = rels
            .iter()
            .filter(|(_, rel)| path == rel.as_str() || path.starts_with(&format!("{rel}/")))
            .max_by_key(|(_, rel)| rel.len())
        else { continue };
        let Some(entry) = counts.get_mut(unit.as_str()) else { continue };
        if published.get(path).map(String::as_str) != disk.get(path).map(String::as_str) {
            entry.files += 1;
        }
    }
    // 盘上被 MAX_FILES 截断时 `files` 只是下限 —— 如实标出来，不静默当真值。
    for (name, cut) in truncated {
        if let Some(entry) = counts.get_mut(&name) {
            entry.truncated = cut;
        }
    }
    Ok(counts)
}

/// `origin` 的 URL；没配远端给 `None`（本地单用户也是合法用法）。
pub fn remote_url(root: &Path) -> Result<Option<String>> {
    let out = git::git_ok(root, &["remote", "get-url", "origin"])?;
    let url = out.trim();
    Ok((!url.is_empty()).then(|| url.to_string()))
}

pub fn pending_diff(root: &Path, path: &str) -> Result<Diff> {
    let safe = crate::files::safe_path(root, path)?;
    // 契约里 `before` 是字符串（`wire.md`：`{before, after}` 全文）：HEAD 里没有就是空串。
    let before = git::content_at(root, "HEAD", &git::repo_path(root, path)).unwrap_or_default();
    let after = std::fs::read_to_string(safe).unwrap_or_default();
    Ok(Diff { before, after })
}

pub fn history_diff(root: &Path, name: &str, hash: &str, path: &str) -> Result<Diff> {
    for part in [name, path] {
        let part = part.trim().trim_matches('/');
        if part.is_empty() || part.contains("..") || part.starts_with('/') {
            return Err(crate::RepoError::BadRequest("history/diff 的 name/path 非法".into()));
        }
    }
    if !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(crate::RepoError::BadRequest("hash 非法".into()));
    }
    let rel = crate::entries::entry_rel(root, name.trim().trim_matches('/'))
        .ok_or_else(|| crate::RepoError::NotFound(format!("仓库里没有这个条目：{name}")))?;
    let full = git::repo_path(root, &format!("{rel}/{path}"));
    let before = git::content_at(root, &format!("{hash}^"), &full).unwrap_or_default();
    let after = git::content_at(root, hash, &full).unwrap_or_default();
    Ok(Diff { before, after })
}

/// 归档区里的一个单元。**只有名字**：`.archive/` 里没有清单、没有版本 ——
/// 想知道它是什么，恢复回来再读。多编的字段就是又一份会说谎的账。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedUnit {
    pub name: String,
}

/// `GET /v1/repos/{repo}/archive` 的投影：`.archive/` 下的目录名，按名字排序。
///
/// 点开头的跳过（`.git` 之类混进来过一次），不是目录的也跳过 —— 归档物一定是目录，
/// 恢复端点要的是 `git mv .archive/<name> <name>`，散落文件恢复不了。
pub fn archived(root: &Path) -> Result<Vec<ArchivedUnit>> {
    let dir = root.join(".archive");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|error| crate::RepoError::Io(error.to_string()))? {
        let entry = entry.map_err(|error| crate::RepoError::Io(error.to_string()))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name() else { continue };
        let name = name.to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        out.push(ArchivedUnit { name });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[cfg(test)]
mod archived_tests {
    use super::*;

    fn 临时仓() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "repo-archived-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".archive").join("b")).expect("mkdir b");
        std::fs::create_dir_all(dir.join(".archive").join("a")).expect("mkdir a");
        std::fs::create_dir_all(dir.join(".archive").join(".inner")).expect("mkdir .inner");
        std::fs::write(dir.join(".archive").join("散件.md"), "x").expect("write");
        dir
    }

    #[test]
    fn 只列目录_按名字排序_点开头的跳过() {
        let dir = 临时仓();
        let names: Vec<String> = archived(&dir).expect("archived").into_iter().map(|u| u.name).collect();
        assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 没有归档区就是空表不是错误() {
        let dir = std::env::temp_dir().join(format!("repo-noarchive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(archived(&dir).expect("archived").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod draft_tests {
    use super::*;

    /// 测试夹具用的 git：**走生产的那个出口**（`git::git_with`），不自己 `Command::new`。
    ///
    /// 自己起进程会多出一个「进程创建点」文件，`docs/boundary-baseline.txt` 的
    /// `spawn_files` 就得为一段测试夹具签字（#110/#112 落地后判据 6 就是这么红的）。
    /// 生产的 `git_with` 已经隔离了系统/全局配置并钉了作者身份，测试要的那几样它都有。
    fn git(root: &Path, args: &[&str]) {
        let out = crate::git::git_with(root, args, &[])
            .unwrap_or_else(|error| panic!("git {args:?}: {error}"));
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "repo-draft-{}-{:?}-{tag}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        git(&dir, &["init", "-q", "-b", "main"]);
        dir
    }


    /// 单个条目的 draft（只给测试用；生产走批量 `entry_draft_counts`）。
    fn draft(root: &Path, name: &str) -> usize {
        entry_draft_counts(root, &[name.to_string()])
            .unwrap()
            .get(name)
            .copied()
            .unwrap_or_default()
            .files
    }

    /// 合仓后类别是中文目录：`git status --porcelain` 默认会把路径写成
    /// `"\345\267\245\347\250\213/"`（带引号 + 八进制）。这条钉住「路径是原样的 UTF-8」，
    /// 否则 pending 会报一条不存在的 `"工程/`，publish 的 `git add` 直接失败。
    #[test]
    fn 中文类别路径不会被_git_转义() {
        let root = scratch("cjk");
        std::fs::create_dir_all(root.join("工程/事故")).unwrap();
        std::fs::write(root.join("工程/事故/nous.json"), "{}").unwrap();
        let units = pending(&root).expect("pending");
        assert!(
            units.iter().any(|unit| unit.paths.iter().any(|path| path == "工程/事故/nous.json")),
            "pending 的路径必须是原样中文：{units:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 未发布的新建条目所有文件都算草稿() {
        let root = scratch("new");
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(root.join("alpha/nous.json"), "{}").unwrap();
        std::fs::write(root.join("alpha/README.md"), "hello").unwrap();
        assert_eq!(draft(&root, "alpha"), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 发布归零改一个文件算一处() {
        let root = scratch("changed");
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(root.join("alpha/nous.json"), "{}").unwrap();
        std::fs::write(root.join("alpha/README.md"), "hello").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "publish"]);
        assert_eq!(draft(&root, "alpha"), 0);
        std::fs::write(root.join("alpha/README.md"), "hello world").unwrap();
        assert_eq!(draft(&root, "alpha"), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 文件集合增减各算一处() {
        let root = scratch("added");
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(root.join("alpha/nous.json"), "{}").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "publish"]);
        std::fs::write(root.join("alpha/README.md"), "new").unwrap();
        assert_eq!(draft(&root, "alpha"), 1);
        std::fs::write(root.join("alpha/second.md"), "new2").unwrap();
        assert_eq!(draft(&root, "alpha"), 2, "再来一个新文件 = 又一处");
        // 删掉新加的那个（**保留 nous.json**：目录得有清单或主文件才认得出是条目；
        // 只剩 README 的目录与「空类别目录」在盘上无法区分）。
        std::fs::remove_file(root.join("alpha/second.md")).unwrap();
        assert_eq!(draft(&root, "alpha"), 1, "删一个已发布过的文件 = 一处");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 已发布快照是**推上去的那个 ref**，不是 HEAD：本地 commit 还没 push 时
    /// 盘上已提交但未发布的改动仍算待发布（发布端点「推」才算发布）。
    #[test]
    fn 本地提交未推送仍算待发布() {
        let root = scratch("unpushed");
        let remote = root.join(".remote.git");
        git(&root, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(root.join("alpha/nous.json"), "{}").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "publish"]);
        git(&root, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&root, &["push", "-q", "-u", "origin", "main"]);
        assert_eq!(draft(&root, "alpha"), 0, "推上去之后归零");
        std::fs::write(root.join("alpha/README.md"), "next").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "unpushed"]);
        assert_eq!(draft(&root, "alpha"), 1, "只 commit 没 push，仍算待发布");
        let _ = std::fs::remove_dir_all(&root);
    }
}
