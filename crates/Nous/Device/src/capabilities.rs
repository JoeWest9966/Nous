//! `GET /v1/capabilities` 的 `databases` 能力位（多库 #177）。
//!
//! 形状（钉在 `wire.md`「多库」一节）：列库 / 建库 / 改名 / 删库**各自一个 gate**，
//! 每个 gate 是 `{ "enabled": bool, "reason": string? }`。`enabled:true` 时不带 `reason`；
//! `enabled:false` 时带一句人话原因。Desk 的 `capability.rs` 只消费这一块，**不从 404 猜**。
//!
//! 语义与 `resumeOrphans` / `resources.upload` 同一口径：说的是「**本进程**现在能不能做」，
//! 不是「这个发行版有这段代码」。宿主没装配 `Databases` 引擎（只读装配 / 测试 router）时
//! 四门全 false + 原因，绝不谎报。

use serde_json::{json, Value};

/// 单个 gate：开着就 `{"enabled": true}`；关着带原因。
fn gate(enabled: bool, reason: Option<&str>) -> Value {
    if enabled {
        json!({ "enabled": true })
    } else {
        json!({
            "enabled": false,
            "reason": reason.unwrap_or("数据库能力不可用"),
        })
    }
}

/// 四个 gate 各取一值。`reason` 只在对应 gate 关闭时出现。
pub fn databases_gates(
    list: bool,
    create: bool,
    rename: bool,
    delete: bool,
    reason: Option<&str>,
) -> Value {
    json!({
        "list": gate(list, reason),
        "create": gate(create, reason),
        "rename": gate(rename, reason),
        "delete": gate(delete, reason),
    })
}

/// 未装配（无引擎）时的整块：四门全 false + 同一原因。
pub fn databases_unavailable(reason: &str) -> Value {
    databases_gates(false, false, false, false, Some(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unassembled_backend_reports_four_false_gates_with_a_reason() {
        let body = databases_unavailable("没装");
        for key in ["list", "create", "rename", "delete"] {
            assert_eq!(body[key]["enabled"], json!(false), "{key}");
            assert_eq!(body[key]["reason"], json!("没装"), "{key}");
        }
    }

    #[test]
    fn an_assembled_backend_reports_true_gates_without_reason() {
        let body = databases_gates(true, true, true, true, None);
        for key in ["list", "create", "rename", "delete"] {
            assert_eq!(body[key]["enabled"], json!(true), "{key}");
            assert!(body[key].get("reason").is_none(), "{key} 开着不该带 reason");
        }
    }
}
