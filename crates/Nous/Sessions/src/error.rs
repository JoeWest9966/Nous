//! `sessions` 模块自己的错误：端点、命令面、数据源三层共用同一种。
//!
//! ## 为什么不复用 `server::ServerError`
//!
//! 端点住在插件里（Magento 2「模块自带 controller」），插件不许 `use nous_server::…`。
//! 而这个错误要穿过三层（`SessionSource` / `CommandSource` / handler），三层的返回类型必须
//! 是同一个，所以它得住在**拥有这三层**的地方 —— 本 crate。
//!
//! ## 变体是照抄，不是重新设计
//!
//! 十一个变体与 `ServerError` 一对一（搬家前后状态码与文案逐字不变）；`server` 侧有一层
//! `From<SessionError> for ServerError` 把老调用点接住，等 18 条端点全搬完就只剩
//! `into_refusal()` 一个出口。
//!
//! 第十二个变体 [`SessionError::IncompleteToolGroup`] 是**新的**：`ServerError` 没有对应的
//! 结构化 400（`Validation` 只能带 `{field, problem}` 两格），而 #165 的校验要回一张缺口表。
//! 它只在本 crate 的 `IntoResponse` 里成形；`server` 那层过渡用的 `From` 把它降成 `BadRequest`
//! 文案（那条路上没有 handler 会产出它）。

use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    BadRequest(String),
    /// 远端机器不可达（ssh 连不上 / 超时）：502，不是退回本机的 200。
    BadGateway(String),
    /// 没有权限读目标资源：403，不是 500。
    Forbidden(String),
    NotFound(String),
    /// 状态冲突：会话已关闭、正在跑、没有可中止的任务。**不许降级成 400**。
    Conflict(String),
    /// 内容闸未过：400 + `{field, problem}`（私库发布前校验）。
    Validation { field: String, problem: String },
    /// 工具调用组只选了一半（#165 校验 / #167 回包体）：400 + `{error, gaps}`。
    ///
    /// `gaps` 是**机器可读**的缺口表（`{callId, selectedEntryId, missingEntryId}`），
    /// 不把 id 拼进 `error` 字符串里 —— Desk 与判据都解析这个数组。
    IncompleteToolGroup {
        gaps: Vec<pi_durable::session::commands::ToolGroupGap>,
    },
    /// HTTP 412：If-Match 乐观锁不匹配。409 是「现在不行」，412 是「你手里的版本过期了」。
    PreconditionFailed(String),
    /// HTTP 423：目标被锁定。不是 403 —— 403 是「你没权限」，锁是「谁都得先解锁」。
    Locked(String),
    /// 没有任何可用资源（#70：一个模型来源都没有），503。
    ServiceUnavailable(String),
    /// HTTP 413：请求体超过上限（#123 附件 10 MB / 总字节上限）。**不是** 400 ——
    /// 400 是「这份请求本身不对」（名字穿越、字段缺），413 是「对但太大」。
    TooLarge(String),
    Internal(String),
}

impl SessionError {
    /// 状态码的数值（本 crate 不引入 HTTP 框架的类型，只给数）。
    pub fn status(&self) -> u16 {
        match self {
            SessionError::BadRequest(_) => 400,
            SessionError::BadGateway(_) => 502,
            SessionError::Forbidden(_) => 403,
            SessionError::NotFound(_) => 404,
            SessionError::Conflict(_) => 409,
            SessionError::Validation { .. } => 400,
            SessionError::IncompleteToolGroup { .. } => 400,
            SessionError::PreconditionFailed(_) => 412,
            SessionError::Locked(_) => 423,
            SessionError::ServiceUnavailable(_) => 503,
            SessionError::TooLarge(_) => 413,
            SessionError::Internal(_) => 500,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            SessionError::BadRequest(message)
            | SessionError::BadGateway(message)
            | SessionError::Forbidden(message)
            | SessionError::NotFound(message)
            | SessionError::Conflict(message)
            | SessionError::PreconditionFailed(message)
            | SessionError::Locked(message)
            | SessionError::ServiceUnavailable(message)
            | SessionError::TooLarge(message)
            | SessionError::Internal(message) => message,
            SessionError::Validation { .. } => "内容闸未过",
            SessionError::IncompleteToolGroup { .. } => {
                "tool call groups must be excluded or restored together"
            }
        }
    }

    /// 回包体：`{"error": …}`（+ 可选 `{field, problem}`）。与 `ServerError` 的
    /// `IntoResponse` 逐字一致。
    pub fn body(&self) -> serde_json::Value {
        let mut body = json!({ "error": self.message() });
        match self {
            SessionError::Validation { field, problem } => {
                body["field"] = json!(field);
                body["problem"] = json!(problem);
            }
            // #167：`gaps` 是 400 体里的机器可读部分（一格里一条缺口）。
            SessionError::IncompleteToolGroup { gaps } => {
                body["gaps"] = serde_json::to_value(gaps).unwrap_or_else(|_| json!([]));
            }
            _ => {}
        }
        body
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for SessionError {}

pub type Result<T> = std::result::Result<T, SessionError>;

/// 会话层的存储错误（`pi_durable::session::SessionError`）→ 本层的 409/500。
///
/// 逐字照抄搬家前 `commands.rs` 的那两个分支：`Closed` 是「现在不行」（409），
/// 其余是「后端出问题了」（500）。
pub fn from_session(error: pi_durable::session::SessionError) -> SessionError {
    match error {
        pi_durable::session::SessionError::Closed => {
            SessionError::Conflict("session is closed".to_string())
        }
        other => SessionError::Internal(other.to_string()),
    }
}

/// 写命令错误（`pi_durable::session::commands::CommandError`）→ 本层。
///
/// 逐字照抄搬家前 `commands.rs` 的 `command_error`：`Busy` 与 `Closed` 都是 409
/// （「正在跑」/「已关闭」），不是 400。
pub fn from_command(error: pi_durable::session::commands::CommandError) -> SessionError {
    use pi_durable::session::commands::CommandError;
    match error {
        CommandError::BadRequest(message) => SessionError::BadRequest(message),
        CommandError::NotFound(message) => SessionError::NotFound(message),
        CommandError::Conflict(message) => SessionError::Conflict(message),
        // #165 的校验在 durable 里结构化给出；#167 把 `gaps` 原样搬进 400 回包体。
        CommandError::IncompleteToolGroup { gaps } => {
            SessionError::IncompleteToolGroup { gaps }
        }
        CommandError::Session(pi_durable::session::SessionError::Closed) => {
            SessionError::Conflict("session is closed".to_string())
        }
        CommandError::Session(other) => SessionError::Internal(other.to_string()),
    }
}

impl axum::response::IntoResponse for SessionError {
    fn into_response(self) -> axum::response::Response {
        let status = axum::http::StatusCode::from_u16(self.status())
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        (status, axum::Json(self.body())).into_response()
    }
}
