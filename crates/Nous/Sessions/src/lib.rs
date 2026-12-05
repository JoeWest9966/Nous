#![forbid(unsafe_code)]

//! `sessions` 模块：会话的读投影（[`source`]）、写命令（[`commands`]）、
//! `POST /v1/sessions` 的形状（[`records`]）与三者共用的错误（[`error`]）。
//!
//! 端点（`/v1/sessions*` 那 18 条）住在 [`routes`]（Magento 2「模块自带 controller」）；
//! 宿主只实现 [`routes::Host`]。这三层先于端点搬进来 —— 它们本来就是会话的语义，
//! 留在 `server` 里会让「会话是谁的」这个问题没有答案。

pub mod coalesce;
pub mod codemode;
pub mod commands;
pub mod error;
pub mod ext_store;
pub mod generation_backend;
pub mod hub;
pub mod observer;
pub mod project;
pub mod records;
pub mod resources;
pub mod routes;
pub mod snapshot;
pub mod source;
pub mod tool_backend;
pub mod tool_set;
pub mod turn;

pub use error::{Result, SessionError};
pub use records::{CreateSessionRequest, CreatedSession};
pub use coalesce::{Framing, FRAME_INTERVAL};
pub use hub::Hub;
pub use observer::SessionObserver;
pub use source::SessionSource;
