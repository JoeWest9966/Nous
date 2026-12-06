//! #161 2a：Code Mode 宿主进程面。
//!
//! 生产 [`NodeHostSpawner`] 用 `library_extend::spawn::FrameProc`（与扩展进程同一
//! 创建点与隔离机制：fd 表恰好 0/1/2、env 白名单、PDEATHSIG、RSS 顶）起
//! `node host.mjs`，帧通道走 stdin/stdout 管道上的 length-prefixed JSON（协议 v1，
//! `prototype/codemode/host/PROTOCOL.md`）。
//!
//! **宿主进程每次 invocation 现起现死**：park 期间没有活宿主，恢复只靠已提交的
//! snapshot（票 §6.3「宿主进程死亡不是脚本结局」由这条结构性保证 —— 没有跨
//! invocation 的进程状态可丢）。判据用 [`HostSpawner`] 注入会死 / 会拒载的假宿主。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use library_extend::spawn::{FrameChildSpec, FrameProc};
use serde_json::{json, Value};

/// Code Mode 宿主帧协议版本（与扩展协议 v4 是两个进程族，版本号独立）。
pub const CODEMODE_PROTOCOL: u64 = 1;

/// 一次宿主帧往返的失败。
#[derive(Debug)]
pub enum HostFailure {
    /// 宿主进程死亡 / 通道断开 / 帧超时：**不是脚本结局**（票 §6.3）—— 驱动方从最后
    /// 提交点重试（重起宿主、loadSnapshot、重 settle，全是已提交事实的确定性重放）。
    Gone(String),
    /// 协议形状错误（版本不符 / 响应配不上请求 / ready 缺字段）：配置或实现问题，不重试。
    Protocol(String),
}

impl HostFailure {
    /// 都带原文，判据能断言「死在哪一步」。
    pub fn message(&self) -> &str {
        match self {
            Self::Gone(message) | Self::Protocol(message) => message,
        }
    }
}

/// 一个宿主进程的帧面：一问一答串行，`req` 配对（帧协议 §1）。
pub trait HostProcess: Send + Sync {
    /// 发一帧、等同 `req` 的响应帧。`timeout` 由驱动方按剩余 deadline 给。
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure>;
    /// 杀进程（幂等；Drop 也会杀）。
    fn kill(&self);
}

/// 怎么起一个宿主进程。判据注入会死 / 会拒载的假实现；生产是 [`NodeHostSpawner`]。
pub trait HostSpawner: Send + Sync {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String>;
}

/// 生产实现：`node <host.mjs>`（路径由组装根按 `NOUS_CODEMODE_HOST` /
/// `NOUS_CODEMODE_NODE` 解析后传入 —— 地址/路径单来源，本模块不读 env）。
pub struct NodeHostSpawner {
    /// node 可执行（缺省 `node`）。
    pub node: PathBuf,
    /// `host.mjs` 的路径（`NOUS_CODEMODE_HOST`）。
    pub host: PathBuf,
    /// Node 进程的 RSS 硬顶（字节；0 = 不监控）。VM 堆预算由帧协议下发，这里管进程总量。
    pub rss_limit: u64,
}

impl NodeHostSpawner {
    pub fn new(node: PathBuf, host: PathBuf) -> Self {
        Self {
            node,
            host,
            // 保守值：Node + WASM 基线 ~100–200MB；恶意脚本由宿主自己的
            // memoryLimit（32MiB）管，这里只兜 Node 进程级的失控。
            rss_limit: 512 * 1024 * 1024,
        }
    }

    /// 帧子进程是 `env_clear()` 起来的（隔离要求，见 `FrameProc::spawn_frame_process`），
    /// 所以 `"node"` 这种裸名字**必须在这里按父进程的 PATH 解析成绝对路径**：
    /// 否则 execvp 在空环境里查不到 PATH，宿主根本起不来（症状是每条 codemode 判据
    /// 都 `run 文档不在库` / `index out of bounds`，而 node 明明装了）。
    ///
    /// 带路径分隔符的值原样用（`NOUS_CODEMODE_NODE` 可以显式给绝对路径）；
    /// 父进程 PATH 里也找不到就保留原值，让 spawn 报出可读的 `ENOENT`。
    fn resolved_program(&self) -> PathBuf {
        let is_bare_name = self.node.components().count() == 1;
        if !is_bare_name {
            return self.node.clone();
        }
        let Some(path) = std::env::var_os("PATH") else {
            return self.node.clone();
        };
        std::env::split_paths(&path)
            .map(|dir| dir.join(&self.node))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| self.node.clone())
    }
}

impl HostSpawner for NodeHostSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        let spec = FrameChildSpec {
            program: self.resolved_program(),
            args: vec![self.host.display().to_string()],
            env_allow: BTreeMap::new(),
            rss_limit: self.rss_limit,
        };
        let proc = FrameProc::spawn_frame_process(&spec).map_err(|error| error.to_string())?;
        Ok(Box::new(NodeHost {
            proc,
            next_req: AtomicU64::new(0),
        }))
    }
}

/// 一个真的 Node 宿主进程（`FrameProc` 之上的 `req` 配对）。
struct NodeHost {
    proc: FrameProc,
    next_req: AtomicU64,
}

impl HostProcess for NodeHost {
    fn request(&self, frame: Value, timeout: Duration) -> Result<Value, HostFailure> {
        let req = self.next_req.fetch_add(1, Ordering::SeqCst).to_string();
        let mut full = frame;
        full["v"] = json!(CODEMODE_PROTOCOL);
        full["req"] = json!(req);
        self.proc
            .send(&full)
            .map_err(|error| HostFailure::Gone(format!("send: {error}")))?;
        let response = self
            .proc
            .recv(timeout)
            .map_err(|error| HostFailure::Gone(format!("recv: {error}")))?;
        // 一问一答串行：响应必须配对这一帧（帧协议 §1 的 `req` 回显）。
        if response.get("req").and_then(Value::as_str) != Some(req.as_str()) {
            self.proc.kill();
            return Err(HostFailure::Protocol(format!(
                "host response {response} does not echo request {req}"
            )));
        }
        Ok(response)
    }

    fn kill(&self) {
        self.proc.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 帧子进程 `env_clear()`，裸名字在空环境里 execvp 不到 —— 必须解析成绝对路径。
    /// 症状（2026-12-06）：node 明明装了，每条 codemode 判据都 `run 文档不在库`。
    #[test]
    fn bare_node_name_resolves_against_the_parent_path() {
        let host = PathBuf::from("/nonexistent/host.mjs");
        let resolved = NodeHostSpawner::new(PathBuf::from("sh"), host).resolved_program();
        assert!(resolved.is_absolute(), "裸名字必须解析成绝对路径：{resolved:?}");
        assert!(resolved.is_file(), "解析出来的必须是真实存在的可执行：{resolved:?}");

        // 带分隔符的值原样用（`NOUS_CODEMODE_NODE=/usr/local/bin/node` 这条路）。
        let explicit = PathBuf::from("/usr/local/bin/node");
        let kept = NodeHostSpawner::new(explicit.clone(), PathBuf::from("/h.mjs")).resolved_program();
        assert_eq!(kept, explicit, "带路径的值不许被改写");

        // 父进程 PATH 里也没有：保留原值，让 spawn 报 ENOENT（不静默换成别的东西）。
        let missing = NodeHostSpawner::new(
            PathBuf::from("definitely-not-a-real-program-xyz"),
            PathBuf::from("/h.mjs"),
        )
        .resolved_program();
        assert_eq!(missing, PathBuf::from("definitely-not-a-real-program-xyz"));
    }
}
