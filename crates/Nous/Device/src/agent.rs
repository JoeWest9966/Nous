//! `#156`：`/v1/capabilities` 的 `agent` 块 —— **能力粒度**的声明。
//!
//! 模块级的 `enabled` 只能回答「这个进程装没装 Sessions 插件」，回答不了「能不能 steer」
//! 「审批门在哪」「慢客户端会怎样」。桌面端只读这一块（`capability.rs`），不许靠 404 猜。
//!
//! ## 这张表是契约数据，不是运行时探测
//!
//! 每一格都对应 `wire.md` 的一段（`agent` 一节逐条抄这里）。功能票落地时改这一处 + 文档，
//! 判据（`crates/Nous/Server/tests/client_contract.rs`）逐个值比对文档与线上形状。
//! **不按路由注册表推断**：有端点 ≠ 语义可用（例如 `/v1/sessions/:id/config` 收
//! `compaction` 配置，不等于跑得动一次手动压缩）。
//!
//! ## `features` 的三态
//!
//! - `true` / `false`：整块可用 / 不可用；
//! - 对象：**同一能力里分几件**（压缩的配置 / 手动 / 自动；嵌套工具的 snapshot / 事件），
//!   每一件单独给值。客户端不要拿对象当 truthy —— 读具体的子键。

use serde_json::{json, Map, Value};

/// `whenBusy` 的封闭清单（wire.md §「`/v1/capabilities` 的 `agent` 块」）。
///
/// **单一来源**：能力声明的三张表（`accepted` / `aliases` / `unsupported`）全从这里拼。
/// 端点层的接受集也该消费这里 —— Server 那份手写 match 随 D1 #150 接线删除（另一条
/// 修复线），删掉后加值只改这一处，声明与消费者自动一致。
/// 判据：`when_busy_lists_have_one_source`。
pub mod when_busy {
    /// 收的值（含别名）：`queue` / `interrupt` / `followUp`。
    pub const ACCEPTED: &[&str] = &["queue", "interrupt", "followUp"];
    /// 「收下但映射到另一个行为」：`followUp` 按 `queue` 排队（上游同名语义）。
    pub const ALIASES: &[(&str, &str)] = &[("followUp", "queue")];
    /// 明确不支持：400 并指向能力声明，**不静默换成排队**。
    pub const UNSUPPORTED: &[&str] = &["steer", "reject"];
}

/// `agent` 块。字段名与 `wire.md` §「`/v1/capabilities` 的 `agent` 块」逐字一致。
pub fn declaration() -> Value {
    json!({
        // 客户端契约的版本。`whenBusy` 加 `followUp` 别名时从 1 升到 2（见 decisions.md）。
        "contract": 2,
        "snapshot": {
            // 首帧的切点字段，以及它内嵌了哪些数据。内嵌 = 客户端不必再发第二个 GET
            // 去对账（票面 §1：不允许「快照到 N，另一个读口读到 N+10」）。
            "cut": "seq",
            "fields": [
                "session", "generation", "live", "entries", "tasks",
                "submissions", "documents", "signals", "context"
            ],
        },
        "events": {
            // 每帧都带得出来、可以当**身份**用的键。数组下标 / 到达顺序 / 正文都不是身份。
            "identity": [
                "sessionId", "seq", "taskId", "submissionId", "requestId",
                "callId", "parentCallId", "messageId", "entryId"
            ],
            // run 没有单独的 `runId`：它由 `pi.live.run.taskId` 标识（与 generation 同一个任务）。
            "runIdentity": "live.run.taskId",
            // 合帧的 seq 表示法：`seq` = 最后一条，`seqFrom` = 第一条（只在跨提交时出现）。
            "seq": { "last": "seq", "first": "seqFrom", "gapsAreLossless": true },
            // 慢消费者：不发补丁重放，**关闭这条流**让客户端重连拿新 snapshot。
            "slowConsumer": "disconnect",
        },
        "features": {
            // B2 #139：signal 投递端点与 sleeping 等待。
            "signals": true,
            // C3 #146：beforeTool / afterTool 的审批门（可以 block 的 gate）。
            "approvals": false,
            // D1 #150：HTTP 侧的 steer / reject 还没接（只有库面）。`followUp` 走 `queue` 别名。
            "steer": false,
            "followUp": true,
            // A4 #137：reset 的 HTTP 入口（`POST /v1/sessions/:id/reset`，202 + submission
            // 形状）。`handoff` 走同一个请求体的 `handoff` 字段，所以它与 reset 同一个开关；
            // 库面的 handoff（`pi.reset` 带 `model`）早就在，缺的只是这一层壳。
            "reset": true,
            "handoff": true,
            // D2 #151：配置层可用；手动 / 自动压缩还没接到任何入口。
            "compaction": { "configure": true, "manual": false, "auto": false, "triggers": [] },
            // #167：`POST /v1/sessions/:id/context/exclusions`（exclude / restore），
            // 读面见 `/v1/entries` 的 `contextExcluded` / `contextExcludedBy`。
            "contextExclusions": true,
            // B4 #141：`pi.live.nestedTools` 进快照；事件还没投影（顶层 `tools` 才有卡片）。
            "nestedTools": { "snapshot": true, "events": false },
            // 后台任务：快照看得见、signal 投得进；没有逐任务 abort 端点。
            "backgroundTasks": { "observe": true, "signal": true, "abort": false },
        },
        // `POST /v1/sessions/:id/messages` 的 `whenBusy` 取值。`accepted` 是**收**的值，
        // `aliases` 是「收下但映射到另一个行为」的值，`unsupported` 是明确 400 的值
        // （不静默换值）。三张表全由 [`when_busy`] 拼出，加值只改那一处。旧客户端读不到
        // 这块时按 `queue` / `interrupt` 继续工作。
        "whenBusy": when_busy_block(),
        // C2 #145：扩展运行时是可观察状态（`pi.ext` 文档），reload 后注册表刷新。
        "extensions": {
            "protocol": 4,
            "stateDocument": "pi.ext",
            "reload": true,
            "probe": true,
            "registryRefresh": "reload",
        },
    })
}

/// `agent.whenBusy` 那一块：三张封闭表从 [`when_busy`] 拼（单一来源）。
fn when_busy_block() -> Value {
    let aliases = Map::from_iter(
        when_busy::ALIASES
            .iter()
            .map(|(from, to)| (from.to_string(), Value::String(to.to_string()))),
    );
    json!({
        "accepted": when_busy::ACCEPTED,
        "aliases": aliases,
        "unsupported": when_busy::UNSUPPORTED,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_declaration_names_the_contract_fields() {
        let agent = declaration();
        assert_eq!(agent["contract"], json!(2));
        assert_eq!(agent["snapshot"]["cut"], json!("seq"));
        let identity = agent["events"]["identity"].as_array().unwrap();
        for key in ["sessionId", "seq", "taskId", "callId", "parentCallId"] {
            assert!(
                identity.iter().any(|value| value == &json!(key)),
                "{key} 必须能当身份：{identity:?}"
            );
        }
        assert_eq!(agent["events"]["slowConsumer"], json!("disconnect"));
        // #167：上下文排除的端点落地了，这一格必须是 true（未实现的分支一律显式 false）。
        assert_eq!(agent["features"]["contextExclusions"], json!(true));
        // `whenBusy` 的别名与不支持项是封闭的两个清单：静默换值会在这里红。
        assert_eq!(agent["whenBusy"]["aliases"]["followUp"], json!("queue"));
        assert_eq!(agent["whenBusy"]["unsupported"], json!(["steer", "reject"]));
    }

    /// 硬违规判据（review-standards）：`whenBusy` 封闭清单的单一来源。声明的三张表
    /// 逐格等于 [`when_busy`] 的常量 —— 往常量里加一个值，声明自动跟上；两处手写
    /// 会在这里红（另一处是 Server 端点层的接受集，随 D1 接线删除）。
    #[test]
    fn when_busy_lists_have_one_source() {
        let agent = declaration();
        assert_eq!(
            agent["whenBusy"]["accepted"],
            json!(super::when_busy::ACCEPTED),
            "accepted 表由常量拼出"
        );
        assert_eq!(
            agent["whenBusy"]["unsupported"],
            json!(super::when_busy::UNSUPPORTED),
            "unsupported 表由常量拼出"
        );
        let aliases = agent["whenBusy"]["aliases"]
            .as_object()
            .expect("aliases 是对象");
        for (from, to) in super::when_busy::ALIASES.iter().copied() {
            assert_eq!(
                aliases[from],
                json!(to),
                "别名 {from} → {to} 由常量拼出"
            );
        }
    }
}
