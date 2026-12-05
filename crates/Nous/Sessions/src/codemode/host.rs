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
}

impl HostSpawner for NodeHostSpawner {
    fn spawn(&self) -> Result<Box<dyn HostProcess>, String> {
        let spec = FrameChildSpec {
            program: self.node.clone(),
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
