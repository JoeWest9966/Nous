//! 库清单层的失败。调用方按变体分流，不靠读消息。
//!
//! `pi_durable::StorageError` 是 kernel 的错误类型：这里不把它当自己的变体搬来搬去，
//! 只在真正 `open` 一份库时折成消息（`Storage` 变体）—— 本模块的错误面只有清单与目录。

use std::fmt;

/// 库清单 / 生命周期操作能出的错。
#[derive(Debug)]
pub enum DatabasesError {
    /// 文件系统（目录建不出来、rename 失败、清单读不出来）。
    Io(std::io::Error),
    /// 清单不是合法 JSON / 序列化失败。
    Json(String),
    /// 库 id 不是合法文件名 / 路由 key（路径穿越、大小写、非法字符）。
    InvalidId(String),
    /// 显示名空、超长或带换行。
    InvalidDisplayName(String),
    /// 幂等键空 / 超长 / 带非法字符。
    InvalidRequestId(String),
    /// 要操作的那份库不在清单里。
    NotFound(String),
    /// 同名库已经在清单里（含大小写冲突）。
    AlreadyExists(String),
    /// `requestId` 已经被另一个库 / 另一个变更用过。
    RequestIdConflict(String),
    /// PATCH 的 `version` 与清单里的当前修订号不符。
    VersionMismatch { expected: i64, found: i64 },
    /// 库忙（有活会话 / 活任务），现在不能改名 / 删除。
    Busy(String),
    /// 删库要求空库：还有一个以上会话 / 任务。
    NotEmpty {
        id: String,
        sessions: u64,
        tasks: u64,
    },
    /// `pi_durable` 打开库失败。
    Storage(String),
    /// 库的 schema 比本代码新（上游 v2 或更高）：**不想起**（78），不是普通打开失败。
    /// #176：装配层据此走 `refuse: schema-too-new`。
    SchemaTooNew(String),
}

impl From<std::io::Error> for DatabasesError {
    fn from(error: std::io::Error) -> Self {
        DatabasesError::Io(error)
    }
}

impl From<serde_json::Error> for DatabasesError {
    fn from(error: serde_json::Error) -> Self {
        DatabasesError::Json(error.to_string())
    }
}

impl fmt::Display for DatabasesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DatabasesError::Io(error) => write!(f, "库清单 io: {error}"),
            DatabasesError::Json(message) => write!(f, "库清单 json: {message}"),
            DatabasesError::InvalidId(message) => write!(f, "库 id 不合法: {message}"),
            DatabasesError::InvalidDisplayName(message) => {
                write!(f, "库显示名不合法: {message}")
            }
            DatabasesError::InvalidRequestId(message) => write!(f, "requestId 不合法: {message}"),
            DatabasesError::NotFound(message) => write!(f, "库不存在: {message}"),
            DatabasesError::AlreadyExists(message) => write!(f, "库已存在: {message}"),
            DatabasesError::RequestIdConflict(message) => write!(f, "requestId 冲突: {message}"),
            DatabasesError::VersionMismatch { expected, found } => {
                write!(f, "库清单修订号不符：清单里是 {expected}，请求带 {found}")
            }
            DatabasesError::Busy(message) => write!(f, "库忙: {message}"),
            DatabasesError::NotEmpty {
                id,
                sessions,
                tasks,
            } => write!(
                f,
                "库 {id} 非空（会话 {sessions} / 任务 {tasks}）；要删请显式 force"
            ),
            DatabasesError::Storage(message) => write!(f, "库打开失败: {message}"),
            DatabasesError::SchemaTooNew(message) => {
                write!(f, "库 schema 比代码新: {message}")
            }
        }
    }
}

impl std::error::Error for DatabasesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DatabasesError::Io(error) => Some(error),
            _ => None,
        }
    }
}
