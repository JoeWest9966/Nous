//! `Data_Databases` 应用层模块（#175）：多库执行面的「库清单」。
//!
//! 这一份是**库的全局真相**：每份物理库的 id / 显示名 / 修订号记在
//! `<data root>/databases/manifest.json`，建 / 列 / 改显示名 / 物理改名 / 删都从这里过。
//! 每库的 `Storage` 由 [`provider::StorageProvider`] 打开 —— 今天只有本地文件实现，
//! 协议不写死文件路径（未来 Cloudflare Durable Object 换这里）。
//!
//! ## 判据的接缝
//!
//! - 插件内：`routes.rs`（四条端点声明 + 状态码 + 幂等回包）、`databases.rs`（
//!   清单对账 / 改名 intent / 删库顺序）、`manifest.rs`（原子写 + 名字闸）。
//! - 宿主级（#176）：每库 `DatabaseRuntime` 束、启动全开 + `resume()`、把真实的
//!   `DatabaseUsage` 填进 [`routes::Host`]。
//! - 库维度路由（#177）：`/v1/databases/:db/*` 不在这里。
//! - 归档路径策略（#179）：本票只留目录结构，不动 `archives/` 的新策略。

pub mod databases;
pub mod error;
pub mod manifest;
pub mod provider;
pub mod routes;

pub use databases::{
    row_value, CreateOutcome, DatabaseUsage, Databases, PatchOutcome, RemoveOutcome,
};
pub use error::DatabasesError;
pub use manifest::{DatabaseEntry, Manifest};
pub use provider::{LocalStorageProvider, StorageProvider};
pub use routes::MODULE;
