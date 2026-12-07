//! 扩展运行时（应用层）。
//!
//! spec：`docs/spec/ext-runtime.md`。这一层拥有扩展的**进程**（spec Q7）：内核只认 trait，
//! 不认识进程。全仓进程创建点恰好两个，扩展子进程的那一处在 [`spawn`]。
//!
//! | 模块 | 负责 |
//! |---|---|
//! | [`config`] | 三个预算数、两个硬顶、一个并发上限、隔离参数 |
//! | [`manifest`] | 清单装载 + 哈希 / triple / protocol 校验 |
//! | [`handle`] | 值 → 内容的三条硬边界 |
//! | [`spawn`] | 一扩展一进程、fd 表、uid、帧通道 |
//! | [`nameplate`] | 具名槽位与冲突 |
//! | [`state`] | 五个状态 + 诊断去重 |
//! | [`runtime`] | 监管：装配、调用、熔断、重载、禁用 |
//! | [`hooks`] | 进程外 hook 帧：ToolHook / GenerationHook 的「发帧 + 等回包」适配（#159） |
//! | [`audit`] | 四种事件落提交、结果与 mutation 同一次提交（写提交走 [`sink`] 注入的宿主线） |
//! | [`sink`] | 宿主注入的会话提交线（#159 ②：生产 = `Session::commit`，probe = 自己的库） |
//! | [`install`] | 原子切换与产物来源 |
//! | [`admin`] | 扩展源码的管理动作（create / duplicate / trash / 类别词表，#84） |

pub mod admin;
pub mod audit;
pub mod callscope;
pub mod clock;
pub mod config;
pub mod error;
pub mod handle;
pub mod hooks;
pub mod install;
pub mod manifest;
pub mod nameplate;
pub mod probe;
pub mod routes;
pub mod runtime;
pub mod sha256;
pub mod sink;
pub mod spawn;
pub mod state;
pub mod wraps;

pub use admin::{AdminStore, CreateOptions, DuplicateOptions, HeadRestore, REPO_DELETED_FILE};
pub use audit::{ExtensionState, EXT_DOC_KIND};
pub use clock::SystemClock;
pub use config::{HandleValue, Isolation, Limits, RuntimeConfig};
pub use error::{ExtError, ExtResult, FailureClass};
pub use install::Installer;
pub use manifest::{Artifact, ArtifactMeta, LoadedManifest};
pub use runtime::{
    LoadStage, PushHook, Runtime, SectionRequest, StateCommit, ToolOutcome, Turn,
};
pub use hooks::{HookAsk, RuntimeGenerationHooks, RuntimeToolHooks};
pub use sink::{CommitKey, CommitReceipt, CommitSink, SessionSinkFactory, StoredDocumentView};
pub use state::ExtState;
pub use callscope::{current_database, with_database};
