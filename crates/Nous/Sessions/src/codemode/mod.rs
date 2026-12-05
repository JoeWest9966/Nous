//! #161 2a：Code Mode 的 Rust durable adapter —— 把阶段 1 的独立 Node 宿主
//! （`prototype/codemode/host/`）接进生产 `pi.tool` 主链，跑通「脚本调工具」的
//! 完整竖直路径。
//!
//! 分层（票 §3.1）：
//! - [`host`]：宿主进程面（[`HostSpawner`] / [`HostProcess`]；生产 [`NodeHostSpawner`]
//!   走 `library_extend::spawn::FrameProc` —— 与扩展进程同一创建点与隔离机制；
//!   判据注入会死 / 会拒载的假宿主）；
//! - [`docs`]：`pi.codemode.run` / `pi.codemode.journal` 两类任务域文档的构造与解析
//!   （票 §5；`pi.codemode.store` 是阶段 3 功能面，2a 不建）；
//! - [`driver`]：[`CodeModeBackend`]（`ToolBackend` 的包装：`codemode` 进状态机，
//!   其余原样转内层）+ 状态机本身 —— begin → **原子准入** → park；
//!   settle → advance → snapshot → **原子提交** → park / 终态（票 §6）。
//!
//! 边界（票 §3.2 / §6 / §10.3）：
//! - **宿主不执行工具**（结构性哨兵在宿主侧，阶段 1）：工具结果只能从 `settle` 帧进；
//! - **嵌套调用一律走 `pi.tool` 任务机器**（gate / park / NestedCallDoc / replay），
//!   本模块不直接调任何工具实现；
//! - **durable 身份**：VM call id `n` → 嵌套身份 `<codemodeCallId>/c<n>`，映射以
//!   run 文档的 open-call 表为准（`n` 是 djs 的宿主调用序号，text 也占号，不假设连续）；
//! - **恢复证据只有已提交文档**：宿主进程每次 invocation 现起现死，Node 内存里的
//!   run 从不当恢复证据（票 §10.3 ⑤）。

pub mod docs;
pub mod driver;
pub mod face;
pub mod gate;
pub mod host;
pub mod models;

pub use driver::{CodeModeBackend, CodemodeStubTool, CODEMODE_TOOL};
pub use gate::CodemodeReleaseGate;
pub use host::{HostFailure, HostProcess, HostSpawner, NodeHostSpawner};
pub use models::{
    is_model_tool, ModelCallTool, CLASSIFY_TOOL, GENERATE_IMAGES_TOOL, INTERNAL_PREFIX,
    MAX_CONCURRENT_MODEL_CALLS,
};
