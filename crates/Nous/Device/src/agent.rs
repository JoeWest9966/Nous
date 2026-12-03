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

use serde_json::{json, Value};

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
            // A4 #137：reset / handoff 只有库面，没有 /v1 入口。
            "reset": false,
            "handoff": false,
            // D2 #151：配置层可用；手动 / 自动压缩还没接到任何入口。
            "compaction": { "configure": true, "manual": false, "auto": false, "triggers": [] },
            // B4 #141：`pi.live.nestedTools` 进快照；事件还没投影（顶层 `tools` 才有卡片）。
            "nestedTools": { "snapshot": true, "events": false },
            // 后台任务：快照看得见、signal 投得进；没有逐任务 abort 端点。
            "backgroundTasks": { "observe": true, "signal": true, "abort": false },
        },
        // `POST /v1/sessions/:id/messages` 的 `whenBusy` 取值。`accepted` 是**收**的值，
        // `aliases` 是「收下但映射到另一个行为」的值，`unsupported` 是明确 400 的值
        // （不静默换值）。旧客户端读不到这块时按 `queue` / `interrupt` 继续工作。
        "whenBusy": {
            "accepted": ["queue", "interrupt", "followUp"],
            "aliases": { "followUp": "queue" },
            "unsupported": ["steer", "reject"],
        },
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
        // `whenBusy` 的别名与不支持项是封闭的两个清单：静默换值会在这里红。
        assert_eq!(agent["whenBusy"]["aliases"]["followUp"], json!("queue"));
        assert_eq!(agent["whenBusy"]["unsupported"], json!(["steer", "reject"]));
    }
}
