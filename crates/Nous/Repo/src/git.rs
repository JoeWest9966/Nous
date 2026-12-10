//! 唯一的 git 进程调用面。所有调用都带超时与 `GIT_TERMINAL_PROMPT=0`；
//! push 失败绝不伪装成功（返回 `pushed: false` 且不回滚工作树）。

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::error::{RepoError, Result};

/// 出网命令（push / fetch / ls-remote）的**兜底**上限。
///
/// 它不该是第一个失败点：真正决定「网络不通」的是下面那对
/// `http.lowSpeedLimit` / `http.lowSpeedTime` —— git 自己会在 60 秒低速率后
/// 带着一句可读的报错退出。这里只是防一个彻底卡死的子进程。
///
/// 踩过（2026-12-10 j1900）：以前只有 25 秒硬杀，于是「私有仓库没有凭证」这种
/// 立刻能说清的事，表现成「等 25 秒、然后静默 `pushed:false`」—— 客户端那边
/// 10 秒就超时了，用户连这句都看不到。
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// 出网命令的公共参数：HTTP/1.1 + 低速即失败（让 git 自己报错，而不是被我们砍掉）。
pub(crate) fn network_args(args: &[&str]) -> Vec<String> {
    let mut full: Vec<String> = [
        "-c",
        "http.version=HTTP/1.1",
        // 60 秒内低于 1KB/s 就放弃 —— 这是「卡在 TLS 握手 / 服务器不理人」的
        // 唯一可读出口，比杀进程多一句原因。
        "-c",
        "http.lowSpeedLimit=1000",
        "-c",
        "http.lowSpeedTime=60",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    full.extend(args.iter().map(|s| s.to_string()));
    full
}

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<Output> {
    git_with(root, args, &[])
}

/// #103：要往子进程里加环境变量的那些调用（凭证注入的 askpass / ssh key）。
///
/// 额外环境由调用方给，**值只能走 env**（不进 argv —— `ps` 里看不见）。
/// 其余九条环境变量照旧：这条函数是唯一 spawned git 的出口。
pub(crate) fn git_with(root: &Path, args: &[&str], extra: &[(String, String)]) -> Result<Output> {
    let mut command = Command::new("git");
    command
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
        // 路径原样输出：默认 `core.quotepath=true` 会把中文类别目录写成
        // `"\345\267\245\347\250\213/"`（带引号 + 八进制），`porcelain_entry`
        // 解出来就是一条不存在的路径 —— 合仓后类别全是中文，pending / publish 必踩。
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.quotepath")
        .env("GIT_CONFIG_VALUE_0", "false");
    for (key, value) in extra {
        command.env(key, value);
    }
    let output = command
        .output()
        .map_err(|e| RepoError::Io(format!("git {:?}: {e}", args.first())))?;
    Ok(output)
}

/// 这个仓根在它所属 git 工作树里的前缀（`Skill/` / `Prompt/`；仓根就是工作树根时是空串）。
///
/// 合仓后三种内容共用一个 git 仓：`Repo::root` 是 kind 目录，而 git 的输出路径
/// （`status --porcelain` / `ls-tree` / `show --name-only`）默认是**仓库根**相对的，
/// `git show <rev>:<path>` 的 path 也必须是仓库根相对。这两类地方都要过这一层，
/// 否则会写出 `Skill/Skill/工程/...` 这种不存在的路径（真撞过）。
pub(crate) fn prefix(root: &Path) -> String {
    git_ok(root, &["rev-parse", "--show-prefix"])
        .map(|out| out.trim_end_matches('\n').to_string())
        .unwrap_or_default()
}

/// 把仓根相对的路径换成**仓库根**相对的路径（`工程/x` → `Skill/工程/x`）。
/// 已经带前缀（老调用点传全路径）时原样返回。
pub(crate) fn repo_path(root: &Path, rel: &str) -> String {
    let prefix = prefix(root);
    if prefix.is_empty() || rel.starts_with(&prefix) {
        rel.to_string()
    } else {
        format!("{prefix}{rel}")
    }
}

/// 把 git 输出的仓库根相对路径换成仓根相对路径（`Skill/工程/x` → `工程/x`）。
pub(crate) fn strip_prefix(root: &Path, path: &str) -> String {
    let prefix = prefix(root);
    path.strip_prefix(&prefix).unwrap_or(path).to_string()
}

pub(crate) fn git_ok(root: &Path, args: &[&str]) -> Result<String> {
    git_ok_with(root, args, &[])
}

/// #103：带凭证环境的一次 git（只用于出网的那几个动作）。
pub(crate) fn git_ok_with(root: &Path, args: &[&str], extra: &[(String, String)]) -> Result<String> {
    let out = git_with(root, args, extra)?;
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

/// `<rev>:<path>` 处的文件正文。**「某个提交里那一版」只有这一处写法**。
///
/// #124：以前 `views::pending_diff` 写的是 `&["HEAD:<path>"]`（少一个子命令），git
/// 把它当子命令名报错，`unwrap_or_default()` 又吞成空串 —— 「HEAD 里有这个文件」恒
/// 判成「没有」。取不到时这里也回 `None`，但**口径**只剩一种：`cat-file -p`，与
/// `history_diff` / `history` 同一个读法（路径不存在、不是文件、git 炸了都回 `None`，
/// 由调用方决定当空串还是当缺失）。
pub(crate) fn content_at(root: &Path, rev: &str, path: &str) -> Option<String> {
    git_ok(root, &["cat-file", "-p", &format!("{rev}:{path}")]).ok()
}

/// `git status --porcelain` 的一行 → `(两位状态码, 相对仓根的路径)`。
///
/// 格式是 `XY <path>`（第 3 个字节起是路径）；重命名 / 复制是 `XY old -> new`，取**新**
/// 路径（盘上现在叫这个）。空路径 / 太短的行 → `None`。
///
/// 这个解析**只许有一份**：`views::pending`（按单元分组）用它，#116 的回滚以前也各写一遍。
/// 两处各写一遍时一处取 `split(" -> ")` 首段、另一处取 `rsplit` 末段，遇到路径里带
/// ` -> ` 就是两个答案 —— 那种绿比红更难查。
pub(crate) fn porcelain_entry(line: &str) -> Option<(&str, &str)> {
    let code = line.get(..2)?;
    let rest = line.get(3..)?;
    let path = rest.rsplit(" -> ").next().unwrap_or(rest).trim();
    (!path.is_empty()).then_some((code, path))
}

/// 把某个目录落回某个提交（#107 回滚的第一步）。只认完整/短 hex 与相对路径，
/// 不认 `..` / 绝对路径 —— 目录边界由调用方先过 `check_name`，这里再守一道。
pub fn checkout_path(root: &Path, hash: &str, path: &str) -> Result<()> {
    let hash = hash.trim();
    if hash.len() < 4 || hash.len() > 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(RepoError::BadRequest(format!("commit 非法：{hash}")));
    }
    let path = path.trim().trim_matches('/');
    if path.is_empty()
        || path.starts_with('/')
        || path.split('/').any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(RepoError::BadRequest(format!("路径非法：{path}")));
    }
    git_ok(root, &["checkout", hash, "--", path])?;
    Ok(())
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

/// 带兜底超时的 push（poll 子进程，超时 kill；不把控制权交给外部 shell）。
///
/// `auth` 是**私有仓库的唯一出路**：给了就注入 askpass / ssh key（见 `git_auth`），
/// 没给就是匿名推送 —— 匿名推私有仓库会停在 `could not read Username` 上等，
/// 现在由 `http.lowSpeedTime` 把它在 60 秒内变成一条可读的错误。
///
/// `Unknown`（wire null）留给没有配置远端的情况；**失败不再静默**：`No` 之前先把
/// git 的 stderr 写进日志，超时直接回 `Err`（客户端能说「推送超时」而不是「没推」）。
pub(crate) fn git_push(root: &Path, auth: Option<&crate::git_auth::GitAuth>) -> Result<crate::Pushed> {
    use std::thread;
    use std::time::Instant;

    if !has_push_target(root) {
        return Ok(crate::Pushed::Unknown);
    }

    let args = network_args(&["push", "--porcelain"]);
    let args = match auth {
        Some(auth) => auth.args(&args),
        None => args,
    };
    let mut command = Command::new("git");
    command
        .args(args.iter().map(String::as_str))
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(auth) = auth {
        // 值只走 env（askpass 脚本从环境读），不进 argv —— `ps` / 日志里都不该出现。
        command.envs(auth.env.iter().map(|(key, value)| (key.as_str(), value.as_str())));
    }
    let mut child = command
        .spawn()
        .map_err(|e| RepoError::Io(format!("git push 启动失败：{e}")))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let out = child.wait_with_output().map_err(|e| RepoError::Io(e.to_string()))?;
                if out.status.success() {
                    return Ok(crate::Pushed::Yes);
                }
                // `No` 只是「没推上去」，原因（凭证 / 冲突 / 断网）必须留痕：
                // 这一句以前是没有的（2026-12-10 j1900 排查时，日志里只有
                // `pushed:false`，看不出是没凭证还是网络断）。本 crate 没有日志设施，
                // 也不该为一行引一个 —— stderr 直接进进程 stderr（systemd → journald）。
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!(
                    "nous-repo: git push 没推上去：{}",
                    crate::git_auth::redact(stderr.trim())
                );
                return Ok(crate::Pushed::No);
            }
            Ok(None) if started.elapsed() < GIT_TIMEOUT => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RepoError::Io(format!(
                    "推送超时：{} 秒内 git push 没有结束",
                    GIT_TIMEOUT.as_secs()
                )));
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

#[cfg(test)]
mod porcelain_tests {
    use super::*;

    #[test]
    fn 普通行取第3字节起的路径() {
        assert_eq!(porcelain_entry("?? alpha/nous.json"), Some(("??", "alpha/nous.json")));
        assert_eq!(porcelain_entry(" M alpha/index.js"), Some((" M", "alpha/index.js")));
    }

    #[test]
    fn 重命名取新路径() {
        assert_eq!(porcelain_entry("R  alpha/a.js -> alpha/b.js"), Some(("R ", "alpha/b.js")));
        // 路径里本身带 ` -> `（git 不会转义）：取**末段**，这是 `views::pending` 一直以来的口径，
        // 两处共用同一个函数就不会一边取首段一边取末段。
        assert_eq!(porcelain_entry("R  alpha/a.js -> alpha/a -> b.js"), Some(("R ", "b.js")));
    }

    #[test]
    fn 空路径与太短的行是_none() {
        assert_eq!(porcelain_entry(""), None);
        assert_eq!(porcelain_entry("??"), None);
        assert_eq!(porcelain_entry("?? "), None);
    }
}
