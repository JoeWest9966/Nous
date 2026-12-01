//! 接管旋钮：**只有装配根**（`main.rs`）读 env，kernel 只收参数（#122）。
//!
//! 为什么不是产品旋钮：`TAKEOVER_WINDOW_MS` / `TAKEOVER_MAX_ATTEMPTS` 的口径是
//! 「多久以前的断点还算这一辈子 / 同一个会话最多救几次」，改它们 = 改产品语义
//! （写 `decisions.md` 的反悔点）。这里存在的唯一理由是**验收**：
//! `deploy-check.sh` 判据 16 要验「续写是接着写、不是从头重跑」，而 j1900 上那个 provider
//! 在重启前要 thinking 几分钟，脚本等正文会把重启推到 10 分钟窗口外 —— 引擎**按设计**
//! 把断点定稿成 `abandoned`，判据于是假红（2026-12-01 实测：`abandoned 1 条，待接管 0 条`）。
//!
//! 形状照 `crates/Trigger/Dispatcher/src/scheduler.rs` 的 `interval_from_env()`：
//! 读一次、解析失败或 ≤0 就退回默认、绝不 panic。**两处分开解析**：只给窗口不给上限
//! （或反过来）是允许的，各自回落到自己的默认值。

use pi_durable::session::commands::{
    TakeoverLimits, TAKEOVER_MAX_ATTEMPTS, TAKEOVER_WINDOW_MS,
};

/// 接管窗口（毫秒）。缺省 = `TAKEOVER_WINDOW_MS`（10 分钟）。
pub const WINDOW_ENV: &str = "NOUS_TAKEOVER_WINDOW_MS";

/// 同一会话最多接管几次（含第一次）。缺省 = `TAKEOVER_MAX_ATTEMPTS`（3）。
pub const MAX_ATTEMPTS_ENV: &str = "NOUS_TAKEOVER_MAX_ATTEMPTS";

/// 从真实环境读一次。
pub fn limits_from_env() -> TakeoverLimits {
    limits_from(|name| std::env::var(name).ok())
}

/// 从任意取值函数读（测试用；真实路径只有 [`limits_from_env`]）。
pub fn limits_from(get: impl Fn(&str) -> Option<String>) -> TakeoverLimits {
    let default = TakeoverLimits::default();
    TakeoverLimits {
        window_ms: get(WINDOW_ENV)
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default.window_ms),
        max_attempts: get(MAX_ATTEMPTS_ENV)
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default.max_attempts),
        takeover_limit: default.takeover_limit,
    }
}

/// 只在**非默认**时打一行日志：验收脚本靠它确认 env 真被读到了（默认值一声不吭）。
pub fn announce(limits: &TakeoverLimits) {
    let default = TakeoverLimits::default();
    if limits.window_ms != default.window_ms {
        eprintln!(
            "nous-server: 接管窗口 {WINDOW_ENV}={}（验收旋钮；默认 {}）",
            limits.window_ms, default.window_ms
        );
    }
    if limits.max_attempts != default.max_attempts {
        eprintln!(
            "nous-server: 接管上限 {MAX_ATTEMPTS_ENV}={}（验收旋钮；默认 {}）",
            limits.max_attempts, default.max_attempts
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name: &str| {
            owned.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn defaults_when_nothing_is_set() {
        let limits = limits_from(table(&[]));
        assert_eq!(limits, TakeoverLimits::default());
        assert_eq!(limits.window_ms, TAKEOVER_WINDOW_MS);
        assert_eq!(limits.max_attempts, TAKEOVER_MAX_ATTEMPTS);
    }

    #[test]
    fn reads_both_knobs_independently() {
        let only_window = limits_from(table(&[(WINDOW_ENV, "30000")]));
        assert_eq!(only_window.window_ms, 30_000);
        assert_eq!(only_window.max_attempts, TAKEOVER_MAX_ATTEMPTS);

        let only_attempts = limits_from(table(&[(MAX_ATTEMPTS_ENV, "1")]));
        assert_eq!(only_attempts.max_attempts, 1);
        assert_eq!(only_attempts.window_ms, TAKEOVER_WINDOW_MS);
    }

    /// 垃圾输入不许 panic、也不许把窗口变成 0（0 会让所有断点都在窗口外 = 静默全 abandoned）。
    #[test]
    fn garbage_falls_back_instead_of_zero() {
        for bad in ["", " ", "abc", "0", "-5", "1.5", "600000ms"] {
            let limits = limits_from(table(&[(WINDOW_ENV, bad), (MAX_ATTEMPTS_ENV, bad)]));
            assert_eq!(limits, TakeoverLimits::default(), "输入 {bad:?} 必须退回默认");
        }
        // 首尾空白是 shell/unit 文件里常见的，照收。
        let trimmed = limits_from(table(&[(WINDOW_ENV, " 30000 ")])).window_ms;
        assert_eq!(trimmed, 30_000);
    }

    #[test]
    fn takeover_limit_is_not_injectable() {
        // 每次启动最多接几条仍走常量：它不是验收要动的那两个旋钮（动了就是改产品语义）。
        let limits = limits_from(table(&[(WINDOW_ENV, "30000"), (MAX_ATTEMPTS_ENV, "1")]));
        assert_eq!(limits.takeover_limit, TakeoverLimits::default().takeover_limit);
    }
}