//! 唯一的 git 进程调用面。所有调用都带超时与 `GIT_TERMINAL_PROMPT=0`；
//! push 失败绝不伪装成功（返回 `pushed: false` 且不回滚工作树）。

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::error::{RepoError, Result};

pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(25);

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        // git 的报错文案跟着用户 locale 走（zh 下是「仓库 '…' 未找到」），
        // 而 dead/dead_reason 的证据分类只认英文句子 —— 出口统一钉死 C locale，
        // 让 classify_failure 的输入语言可预期（坑：#102 合并后在中文机上死链判不出）。
        .env("LC_ALL", "C")
        // 隔离系统/全局配置（可复现），所以身份也只能自己给：不给的话 `git commit`
        // 在服务账号下会「作者身份未知」直接失败（j1900 实测，nous 没有 ~/.gitconfig）。
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "nous")
        .env("GIT_AUTHOR_EMAIL", "nous@nous.local")
        .env("GIT_COMMITTER_NAME", "nous")
        .env("GIT_COMMITTER_EMAIL", "nous@nous.local")
        .output()
        .map_err(|e| RepoError::Io(format!("git {:?}: {e}", args.first())))?;
    Ok(output)
}

pub(crate) fn git_ok(root: &Path, args: &[&str]) -> Result<String> {
    let out = git(root, args)?;
    if !out.status.success() {
        return Err(RepoError::Io(format!(
            "git {} 失败：{}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) fn git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git(root, args)?;
    if !out.status.success() {
        return Err(RepoError::Io(format!(
            "git {} 失败：{}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

/// #112：盘上文件的 git blob 指纹，按给定相对路径的顺序返回。
///
/// `hash-object --stdin-paths` 算的是 git blob sha，与 `ls-tree` 的 HEAD 指纹同口径，
/// 因此两边逐路径比较即可判断文件级差异；不写索引、不建缓存。
pub(crate) fn hash_object_paths(root: &Path, paths: &[String]) -> Result<Vec<String>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin-paths"])
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| RepoError::Io(format!("git hash-object: {e}")))?;
    {
        use std::io::Write as _;
        let mut stdin = child.stdin.take().ok_or_else(|| RepoError::Io("git hash-object 没有 stdin".into()))?;
        for path in paths {
            writeln!(stdin, "{path}").map_err(|e| RepoError::Io(e.to_string()))?;
        }
    }
    let out = child.wait_with_output().map_err(|e| RepoError::Io(e.to_string()))?;
    if !out.status.success() {
        return Err(RepoError::Io(format!(
            "git hash-object 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// 仓是否配了可用的 push 目标。没有 origin → `Unknown`（wire null）。
pub fn has_push_target(root: &Path) -> bool {
    git_ok(root, &["remote"])
        .map(|out| out.lines().any(|line| !line.trim().is_empty()))
        .unwrap_or(false)
}

/// 带 25s 软超时的 push（poll 子进程，超时 kill；不把控制权交给外部 shell）。
///
/// `Unknown`（wire null）留给没有配置远端的情况；失败是 `No`，绝不报成功。
pub(crate) fn git_push(root: &Path) -> Result<crate::Pushed> {
    use std::thread;
    use std::time::Instant;

    if !has_push_target(root) {
        return Ok(crate::Pushed::Unknown);
    }

    let mut child = Command::new("git")
        .args(["-c", "http.version=HTTP/1.1", "push", "--porcelain"])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| RepoError::Io(format!("git push 启动失败：{e}")))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = child.wait_with_output().map_err(|e| RepoError::Io(e.to_string()))?;
                let _ = status;
                return Ok(if out.status.success() { crate::Pushed::Yes } else { crate::Pushed::No });
            }
            Ok(None) if started.elapsed() < GIT_TIMEOUT => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(crate::Pushed::No);
            }
            Err(e) => return Err(RepoError::Io(format!("git push 等待失败：{e}"))),
        }
    }
}

/// #84：把私库 HEAD 里的一个目录原样物化到工作树（install 的 HEAD 回退）。
/// 只用本模块唯一的 git 调用面；不往外冒 `git`，也不改 HEAD/索引。
pub fn materialize_head_dir(root: &Path, name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == ".." || name == "." {
        return Err(RepoError::InvalidPath(format!("非法的扩展名：{name}")));
    }
    let listed = git_ok(root, &["ls-tree", "-r", "--name-only", "HEAD", "--", name])?;
    let paths: Vec<&str> = listed.lines().filter(|line| !line.trim().is_empty()).collect();
    if paths.is_empty() {
        return Err(RepoError::NotFound(format!("HEAD 里没有扩展 {name}")));
    }
    for rel in paths {
        let blob = git_bytes(root, &["show", &format!("HEAD:{rel}")])?;
        let target = root.join(rel);
        std::fs::create_dir_all(target.parent().ok_or_else(|| RepoError::InvalidPath(rel.into()))?)
            .map_err(|e| RepoError::Io(format!("mkdir {}: {e}", target.display())))?;
        std::fs::write(&target, blob)
            .map_err(|e| RepoError::Io(format!("write {}: {e}", target.display())))?;
    }
    Ok(())
}
