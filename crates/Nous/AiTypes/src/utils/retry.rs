//! 错误消息的重试分类（#160 B1）。移植上游 `packages/ai/src/utils/retry.ts` 的
//! `isRetryableAssistantError`：判「这条 assistant 错误消息像不像瞬态 provider / 传输故障」。
//!
//! 只做分类，不做重试策略（预算 / 退避由调用方管 —— 生产侧是 `pi.generation` 的
//! retry policy）。两份模式串与上游同源：
//! - 不可重试（配额 / 订阅 / 账单类限额）优先；
//! - 可重试（过载 / 限流 / 5xx / 传输中断）其次。
//!
//! Rust `regex` 不支持 lookbehind：上游 `(?<![a-z0-9])` / `(?<![a-z0-9_])` 的
//! 「不能嵌在更长的词里」用边界字符类改写（`(?:^|[^a-z0-9])…(?:[^a-z0-9]|$)`），
//! 语义一致（匹配组位置不影响 `is_match`）。

use crate::types::{AssistantMessage, StopReason};

fn non_retryable_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| compile(&[
        // OpenCode Go/free-tier 的订阅 / 账户限额（429 JSON error type）。
        "GoUsageLimitError",
        "FreeUsageLimitError",
        "Monthly usage limit reached",
        "available balance",
        // 配额 / 预算 / 账单耗尽：`insufficient_quota` 是 OpenAI 的码，其余是网关措辞。
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
        // ChatGPT 订阅的共享用量上限（数小时才重置，不是秒级瞬态）。
        "subscription_sharing_usage_limit_exceeded",
        "subscription_sharing_workplace_individual_usage_limit_exceeded",
        // Zhipu/Z.ai 错误码 1308（套餐用量到顶，HTTP 429）。
        r#""code"\s*:\s*"?1308(?:[^0-9]|$)"#,
    ]))
}

fn retryable_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| compile(&[
        // provider 过载 / 高负载 / 排队上限。
        "overloaded",
        "server_busy",
        "servers are currently busy",
        "currently experiencing high demand",
        "model is at capacity",
        "admission ceiling",
        // 限流。
        "rate.?limit",
        "too many requests",
        "^throttling error:",
        "rate increased too quickly",
        // 状态码（不能是更长词 / 数字的一部分；520/524/525 是 Cloudflare 的）。
        r"(?:^|[^a-z0-9])(?:429|500|502|503|504|520|524|525)(?:[^a-z0-9]|$)",
        // 服务暂时不可用（"temporarily" 必须在：光 "provider unavailable" 常是持久的路由错误）。
        r"service.?(?:is.?)?(?:temporarily.?)?unavailable",
        r"provider.?(?:is.?)?temporarily.?unavailable",
        "server.?error",
        "internal.?error",
        // 网关转述上游失败。
        r"provider.?returned.?(?:an.?)?error",
        r#""type"\s*:\s*"api_error""#,
        "exceeded request buffer limit while retrying upstream",
        "unable to forward upstream",
        "upstream.?request.?failed",
        "upstream_stream_read_error",
        "stream was interrupted",
        "http/?2 stream failed",
        "upstream.?sse.?stream.?failed",
        // 网络 / 代理 / fetch 传输失败。
        "network.?error",
        "connection.?error",
        "connection.?refused",
        "connection.?lost",
        "connection.?closed",
        "other side closed",
        "fetch failed",
        r"request to \S+ failed, reason:",
        "getaddrinfo",
        // 裸 socket 错误码（不能是更长标识符的一部分）。
        r"(?:^|[^a-z0-9_])(?:ECONNRESET|ECONNABORTED|ECONNREFUSED|ETIMEDOUT|EPIPE)(?:[^a-z0-9_]|$)",
        "connection reset by peer",
        "ENOTFOUND",
        "EAI_AGAIN",
        "upstream.?connect",
        "reset before headers",
        "socket hang up",
        "socket connection was closed",
        "timed? out",
        "timeout",
        "terminated",
        // WebSocket 传输。
        "websocket.?closed",
        "websocket.?error",
        "websocket.?connection.?limit.?reached",
        // 流提前结束（SDK / 传输的各种措辞）。
        "ended without",
        "stream ended before message_stop",
        "stream ended before a terminal response event",
        "http2 request did not get a response",
        "provider finish_reason: error",
        "provider stopped with: error",
        "provider stopped with: malformed_response",
        "returned an empty response",
        "stopped before completing the response",
        "stream disconnected before completion",
        "cut short after the reply had begun",
        "ended the response before it was complete",
        "connection to the provider was reset",
        "reported a failure while generating the response",
        "pending stream has been canceled",
        // provider 明说可以重试。
        "retry delay",
        "you can retry your request",
        "try your request again",
        "please retry your request",
        "repeat the request later",
        // gRPC provider（NVIDIA NIM）。
        "ResourceExhausted",
        // ChatGPT 订阅的用量 / 用户数据暂时不可用（流中不带 503）。
        "subscription_sharing_usage_unavailable",
        "subscription_sharing_user_unavailable",
    ]))
}

fn compile(patterns: &[&str]) -> regex::Regex {
    // 上游 `join("|")` + `i` 标志。多行错误文本里 `^` 只锚整串开头（与上游同为不带 `m` 的
    // 行为）；`(?i)` 内联，避免对每条单独设标志。
    regex::RegexBuilder::new(&patterns.join("|"))
        .case_insensitive(true)
        .build()
        .expect("retry classifier patterns must compile")
}

/// 判「一条失败的 assistant 消息像不像瞬态 provider / 传输错误」。
///
/// 与上游同一条纪律：`stopReason` 不是 `error`、没有 `errorMessage` → `false`；
/// 先排除配额 / 订阅类**限额**（它们 429 也是不可重试），再看瞬态模式。
pub fn is_retryable_assistant_error(message: &AssistantMessage) -> bool {
    if message.stop_reason != StopReason::Error {
        return false;
    }
    let Some(error) = message.error_message.as_deref() else {
        return false;
    };
    if non_retryable_pattern().is_match(error) {
        return false;
    }
    retryable_pattern().is_match(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AssistantMessage;

    fn error_message(error: &str) -> AssistantMessage {
        let mut message = AssistantMessage::empty(
            crate::types::Api::Faux,
            "faux",
            "faux-1",
            0,
        );
        message.stop_reason = StopReason::Error;
        message.error_message = Some(error.to_string());
        message
    }

    #[test]
    fn transient_provider_errors_are_retryable() {
        for text in [
            "Overloaded",
            "Rate limit exceeded",
            "HTTP 503 Service Unavailable",
            "Connection reset by peer",
            "read ECONNRESET",
            "stream ended before message_stop",
        ] {
            assert!(
                is_retryable_assistant_error(&error_message(text)),
                "{text} 应判可重试"
            );
        }
    }

    #[test]
    fn quota_and_subscription_limits_are_not_retryable() {
        for text in [
            "insufficient_quota: check your plan",
            "You have exceeded your quota",
            "Monthly usage limit reached",
            "HTTP 429: billing issue",
        ] {
            assert!(
                !is_retryable_assistant_error(&error_message(text)),
                "{text} 是限额类，不重试"
            );
        }
    }

    #[test]
    fn status_codes_do_not_match_inside_words() {
        // 请求 id / 字节数里嵌着 429 不算 429（上游 #11057）。
        assert!(!is_retryable_assistant_error(&error_message("request 142937 failed")));
        assert!(is_retryable_assistant_error(&error_message("failed with 429")));
    }

    #[test]
    fn non_error_messages_and_missing_text_are_not_retryable() {
        let mut stop = error_message("overloaded");
        stop.stop_reason = StopReason::Stop;
        assert!(!is_retryable_assistant_error(&stop));
        let mut missing = error_message("overloaded");
        missing.error_message = None;
        assert!(!is_retryable_assistant_error(&missing));
    }
}
