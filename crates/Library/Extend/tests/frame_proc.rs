//! #161 2a 判据：`FrameProc`（Code Mode 的 Node 宿主进程创建点）—— 隔离与帧通道。
//!
//! 与扩展进程（`ProcExt`）同一创建点、同一隔离机制，差别只在布局（0/1 是帧管道）。
//! 这里用真子进程断言三件事，不 grep 实现名：
//! 1. **fd 表恰好 0/1/2**（EX-71 同构）：父进程里开多少 sqlite 句柄都漏不进去；
//! 2. **env 白名单**：`env_clear` 之后子进程只剩白名单（EX-46 同构）；
//! 3. **帧往返**：stdin/stdout 管道上的 length-prefixed JSON 一去一回（用 `cat` 当回声，
//!    不依赖 Node）；进程死亡后 `recv` 是 `Err`（管道断开即死亡，无心跳）。

use std::collections::BTreeMap;
use std::time::Duration;

use library_extend::spawn::{FrameChildSpec, FrameProc};
use serde_json::json;

fn spec(program: &str, args: &[&str], env: BTreeMap<String, String>, rss_limit: u64) -> FrameChildSpec {
    FrameChildSpec {
        program: program.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        env_allow: env,
        rss_limit,
    }
}

/// 等子进程的 fd 表稳定下来（exec 之后才有 /proc/<pid>/fd 可读）。
fn wait_for_fds(pid: u32) {
    for _ in 0..100 {
        let fds = library_extend::spawn::read_fds(pid);
        if fds == vec![0, 1, 2] {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn c161_frame_proc_fd_table_is_exactly_stdin_stdout_stderr() {
    // 父进程先开一个普通文件（模拟 sqlite 句柄）：CLOEXEC 之后子进程看不见它。
    let leak = tempfile::NamedTempFile::new().unwrap();
    let proc = FrameProc::spawn_frame_process(&spec("sleep", &["2"], BTreeMap::new(), 0)).unwrap();
    wait_for_fds(proc.pid);
    assert_eq!(
        library_extend::spawn::read_fds(proc.pid),
        vec![0, 1, 2],
        "帧子进程的 fd 表必须恰好 0/1/2（父进程的句柄漏不进去）"
    );
    drop(leak);
    proc.kill();
}

#[test]
fn c161_frame_proc_env_is_exactly_the_allowlist() {
    let mut env = BTreeMap::new();
    env.insert("CODEMODE_AUDIT_FILE".to_string(), "/dev/null".to_string());
    let proc = FrameProc::spawn_frame_process(&spec("sleep", &["2"], env.clone(), 0)).unwrap();
    wait_for_fds(proc.pid);
    let mut keys = library_extend::spawn::read_environ_keys(proc.pid);
    keys.sort();
    let mut expected: Vec<String> = env.keys().cloned().collect();
    expected.sort();
    assert_eq!(keys, expected, "env_clear 之后子进程只剩白名单");
    proc.kill();
}

#[test]
fn c161_frame_proc_round_trips_a_frame_and_reports_death() {
    // `cat` 当回声：stdin 的字节原样回 stdout —— 一条 length-prefixed JSON 一去一回。
    let proc = FrameProc::spawn_frame_process(&spec("cat", &[], BTreeMap::new(), 0)).unwrap();
    let frame = json!({ "v": 1, "type": "hello", "req": "r-1" });
    proc.send(&frame).unwrap();
    let echoed = proc.recv(Duration::from_secs(5)).unwrap();
    assert_eq!(echoed, frame, "cat 必须原样回这一帧");

    // 进程死亡：recv 变 Err（管道断开即死亡），is_alive 翻 false。
    proc.kill();
    assert!(proc.recv(Duration::from_secs(5)).is_err(), "死了就收不到帧");
    assert!(!proc.is_alive());
}

#[test]
fn c161_frame_proc_rss_limit_kills_the_process() {
    // RSS 硬顶：撞顶就杀（与 ProcExt 同一条），flags 上留痕。
    let proc = FrameProc::spawn_frame_process(&spec("sleep", &["30"], BTreeMap::new(), 1024)).unwrap();
    for _ in 0..200 {
        if proc.flags.rss_killed.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        proc.flags.rss_killed.load(std::sync::atomic::Ordering::SeqCst),
        "1KB 的 RSS 顶必须把 sleep 杀掉（监控线程生效）"
    );
    assert!(!proc.is_alive());
}
