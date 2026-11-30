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
        if let Ok(out) = git::git_ok(root, &["log", "--name-only", "--pretty=format:", range]) {
            if !out.trim().is_empty() { return out; }
        }
    }
    String::new()
}

fn unit_of(path: &str) -> String {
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
    let porcelain = git::git_ok(root, &["status", "--porcelain"])?;
    let ahead = ahead_count(root);
    let mut units: std::collections::BTreeMap<String, PendingUnit> = Default::default();
    for line in porcelain.lines() {
        let path = line.get(3..).unwrap_or("");
        let path = path.split(" -> ").last().unwrap_or(path);
        if path.is_empty() { continue; }
        let name = unit_of(path);
        let state = if line.starts_with("??") { "untracked" } else { "tracked" };
        let entry = units.entry(name.clone()).or_insert_with(|| PendingUnit {
            name: name.clone(), state: state.to_string(), ahead_commits: 0, paths: Vec::new(),
        });
        if entry.state == "untracked" && state == "tracked" { entry.state = state.to_string(); }
        entry.paths.push(path.to_string());
    }
    if ahead > 0 {
        let names = unpushed_names(root);
        let mut seen = std::collections::BTreeSet::new();
        for line in names.lines() {
            let name = unit_of(line);
            if name.is_empty() { continue; }
            seen.insert(name.clone());
            let entry = units.entry(name.clone()).or_insert_with(|| PendingUnit {
                name: name.clone(), state: "unpushed".into(), ahead_commits: 0, paths: Vec::new(),
            });
            entry.state = "unpushed".into();
            entry.ahead_commits = ahead;
            entry.paths.push(line.to_string());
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

/// #112：一个条目比已发布快照（git HEAD）多了几个文件不同。
///
/// 只读：一次 `ls-tree` 拿 HEAD 的 `(path, blob sha)`，一次 `hash-object --stdin-paths`
/// 拿盘上同样的指纹，再按路径集合比一遍。不建缓存、不读索引区、不碰工作树。
/// HEAD 不存在（新仓 / 没发布过）时快照为空 → 盘上所有文件都算 draft。
/// 文件集合的口径与 [`crate::list_entry_files`] 一致（跳过点开头、node_modules、符号链接、
/// 超过 512KB 的文件，最多 200 个）—— 编辑器看不见的文件不该算进用户的「待发布」。
pub fn entry_draft_count(root: &Path, name: &str) -> Result<usize> {
    let name = crate::check_name(name)?;
    let mut head: std::collections::BTreeMap<String, String> = Default::default();
    if let Ok(listed) = git::git_ok(root, &["ls-tree", "-r", "-z", "HEAD", "--", &name]) {
        for record in listed.split('\0') {
            // 形如 `100644 blob <sha>\t<path>`。
            let Some((left, path)) = record.split_once('\t') else { continue };
            let mut fields = left.split_whitespace();
            let Some(_mode) = fields.next() else { continue };
            let Some(_kind) = fields.next() else { continue };
            let Some(sha) = fields.next() else { continue };
            if path.starts_with(&format!("{name}/")) {
                head.insert(path.to_string(), sha.to_string());
            }
        }
    }

    let mut paths = Vec::new();
    collect_draft_files(&root.join(&name), &name, &mut paths);
    let disk_hashes = if paths.is_empty() {
        Vec::new()
    } else {
        git::hash_object_paths(root, &paths)?
    };
    let disk: std::collections::BTreeMap<&str, &str> = paths
        .iter()
        .zip(disk_hashes.iter())
        .map(|(path, sha)| (path.as_str(), sha.as_str()))
        .collect();
    let mut all: std::collections::BTreeSet<&str> = head.keys().map(String::as_str).collect();
    all.extend(disk.keys().copied());
    let mut count = 0usize;
    for path in all {
        if head.get(path).map(String::as_str) != disk.get(path).copied() {
            count += 1;
        }
    }
    // 按路径去重后，HEAD 与盘上同名的路径只算一次（内容变了也只算一处）。
    Ok(count)
}

fn collect_draft_files(dir: &Path, rel: &str, out: &mut Vec<String>) {
    if out.len() >= crate::MAX_FILES {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= crate::MAX_FILES {
            return;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name.starts_with('.') || file_name == "node_modules" {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        let child = if rel.is_empty() { file_name } else { format!("{rel}/{file_name}") };
        if kind.is_dir() {
            collect_draft_files(&entry.path(), &child, out);
        } else if kind.is_file() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() <= crate::MAX_FILE_BYTES as u64 {
                out.push(child);
            }
        }
    }
}

/// `origin` 的 URL；没配远端给 `None`（本地单用户也是合法用法）。
pub fn remote_url(root: &Path) -> Result<Option<String>> {
    let out = git::git_ok(root, &["remote", "get-url", "origin"])?;
    let url = out.trim();
    Ok((!url.is_empty()).then(|| url.to_string()))
}

pub fn pending_diff(root: &Path, path: &str) -> Result<Diff> {
    let safe = crate::files::safe_path(root, path)?;
    let before = git::git_ok(root, &[&format!("HEAD:{path}")]).unwrap_or_default();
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
    let full = format!("{name}/{path}");
    let before_ref = format!("{hash}^:{full}");
    let after_ref = format!("{hash}:{full}");
    let before = git::git_ok(root, &["cat-file", "-p", &before_ref]).unwrap_or_default();
    let after = git::git_ok(root, &["cat-file", "-p", &after_ref]).unwrap_or_default();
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

    fn git(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .expect("git");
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

    #[test]
    fn 未发布的新建条目所有文件都算草稿() {
        let root = scratch("new");
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(root.join("alpha/nous.json"), "{}").unwrap();
        std::fs::write(root.join("alpha/README.md"), "hello").unwrap();
        assert_eq!(entry_draft_count(&root, "alpha").unwrap(), 2);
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
        assert_eq!(entry_draft_count(&root, "alpha").unwrap(), 0);
        std::fs::write(root.join("alpha/README.md"), "hello world").unwrap();
        assert_eq!(entry_draft_count(&root, "alpha").unwrap(), 1);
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
        assert_eq!(entry_draft_count(&root, "alpha").unwrap(), 1);
        std::fs::remove_file(root.join("alpha/nous.json")).unwrap();
        assert_eq!(entry_draft_count(&root, "alpha").unwrap(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
