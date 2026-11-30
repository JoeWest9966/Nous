//! #113：启动续写 —— 把上一辈子断在半轮的生成接着写完。
//!
//! 分工是硬的（`AGENTS.md` 的 `layer` 四值）：
//!
//! - **durable** 只做扫描，出 [`TakeoverPlan`]（谁断了、断在哪、半截文本是什么），
//!   不写 entry、不清 `generation`；
//! - **这里**（app 层）才起轮：它要 provider、工具表与 driver，那些东西 `assemble` 之后才存在；
//! - 续写**不写第二条 `pi.user`**、**复用原来那条 submission**、终态 entry 的 `reason` 仍是
//!   `done`、`settle_submission` 用原 submission id —— 否则 `queued` 那条永远留着，
//!   `busy()` 永远是 true（那正是 #113 之前的状态）。
//!
//! ## 为什么在 `main` 里放在 dispatcher 之前
//!
//! provider 是**同一个** `Arc<dyn Provider>`，dispatcher 点火也抢同一把 `Session` 写锁。
//! 先接管、后起 dispatcher，两条写路径就不会交错（`docs/decisions.md` 2026-11-28 R7）。
//!
//! ## 半截文本走哪条路
//!
//! 它留在 `pi.live.generation.message` 里，作为 **assistant prefill** 交给 provider，
//! 终态 entry 里是「半截 + 续写」拼起来的全文（`nous_sessions::turn` 的 `merge_prefill`）。
//! 历史里仍只有一个 assistant 气泡 —— 不选「先把半截落成一条 entry 再重跑」那条路，
//! 那会在桌面端多出一个气泡（协议里没有按 `submissionId` 合并这回事）。

use std::sync::Arc;

use pi_durable::session::commands::TakeoverPlan;

use crate::app::AppState;
use crate::routes::{start_turn, turn_model, TurnStart};

/// 逐条接管：解析模型 → 起轮（复用原 submission / 原 attempt+1 / 半截作 prefill）。
///
/// 起不来的那一条（没有可用模型、会话已被删）**当场收敛 submission**：留一条 `queued`
/// 等于对外说「还在跑」，而实际上永远不会有人接着写。
pub async fn resume_orphans(state: &Arc<AppState>, plans: Vec<TakeoverPlan>) {
    for plan in plans {
        let model = match turn_model(state, plan.conversation, None) {
            Ok(model) => model,
            Err(error) => {
                eprintln!(
                    "nous-server: 续写会话 {} 起不来（{error}），把 submission {} 收敛成未答",
                    plan.conversation, plan.submission
                );
                if let Err(fail) = state
                    .commands()
                    .fail_submission(plan.conversation, plan.submission, "model_error")
                    .await
                {
                    eprintln!("nous-server: submission 收敛失败：{fail}");
                }
                continue;
            }
        };
        eprintln!(
            "nous-server: 接管会话 {} 的断点：submission {}，attempt {} → {}，{}",
            plan.conversation,
            plan.submission,
            plan.attempt,
            plan.attempt.saturating_add(1),
            match plan.partial {
                // 「重跑整轮」不是错：那是世界 B（一个字都没生成），语义写在 decisions 里（R9）。
                Some(_) => "从半截回答接着写",
                None => "一个字都没生成，重跑整轮",
            }
        );
        start_turn(
            state,
            plan.conversation,
            TurnStart {
                submission: plan.submission,
                entry_id: plan.entry_id,
                live: plan.live,
                model,
                attempt: plan.attempt.saturating_add(1),
                prefill: plan.partial,
            },
            // 不重注入 `pi.system` 段：`?system=1` 按段名合并，重注入只会多两条 entry。
            None,
        )
        .await;
    }
}
