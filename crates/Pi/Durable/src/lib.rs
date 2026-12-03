//! `durable` 的语义自己写（`AGENTS.md` §一：**只借语义和坑，不借结构**）。
//!
//! 已落地：`storage`（只读导入、九张表的行/语句、会话树渲染、提交语义、文档修订重放、
//! 一致性套件）、`types`（记录与草稿的形状）、`session`（#13）。
//! `harness`（#14）已落齐：`json` / `partial` / `live`（类型、九个 draft 变更函数、
//! `checkpoint_when`）/ `generation` / `abort` / `project`（8 类 `MessageChange` 的投影，`#22`
//! 与它共用 `docs/streaming.md` §2 那张表）。
//!
//! ## 契约面（AGENTS.md §二）
//!
//! `pi-durable → chord, ai, wire, telemetry, env`。工具靠 `pi-ai::Tool` trait 注入，
//! 所以 `cargo tree -p pi-durable` 里**永远不该出现 `nous-tools`**。

pub mod actor;
pub mod error;
pub mod harness;
pub mod ops;
pub mod session;
pub mod storage;
pub mod tasks;
pub mod types;
pub mod usage_ledger;

pub use error::{Result, StorageError};
pub use storage::commit::{
    CommitResult, CommitState, ConversationQuery, PendingWrites, StoredBatch, StoredChange,
    StoredDocumentChange,
};
pub use storage::cursor::{Cursor, Page, ScanOrder};
pub use storage::scans::{DocumentQuery, SubmissionQuery, TaskQuery};
pub use storage::search::{ext_refs, search_documents, search_sessions, usage, SearchItem};
pub use storage::storage::{EntryQuery, Storage};
pub use storage::documents::{DocumentPoint, StoredDocument};
/// `pi.usage` 的花费账本原语（spec §8.6）：类型、记录、累加与写。
pub use usage_ledger::{diff_values, model_key, UsageContribution};
/// 只读直查的共用面（`nous-sessions` 的 `ImportedSource` 用它）：库、schema、查询版渲染。
pub use pi_chord::sqlite::{LocalDatabase, SqliteExecutor, SqliteValue};
pub use storage::sqlite::schema::SqliteSchema;
pub use storage::writes::{
    CopySource, DocumentAction, DocumentContent, Id, Refusal, Seq, StorageWrite, TableName,
};
