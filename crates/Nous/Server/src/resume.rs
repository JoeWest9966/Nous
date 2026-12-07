//! #113：启动续写 —— 把上一辈子断在半轮的生成接着写完。
//!
//! 分工是硬的（`AGENTS.md` 的 `layer` 四值）：
//!
//! - **durable** 只做扫描，出 [`TakeoverPlan`]（谁断了、断在哪、半截正文是什么），
//!   不写 entry、不清 `generation`；
//! - **sessions** 起这一轮（`nous_sessions::commands::resume_orphan`）：`TurnRequest`、
//!   驱动、失败收敛都是会话自己的面（票面第 2 条本来就写在 sessions）；
//! - **sessions 的 `pi.generation` 任务**拥有起轮语义（`prepare` 写 `generation.startedAt`
//!   与续写基线；`run_generation` 用原 submission id 结算）。本文件不重复实现那些。
//! - **这里**（app 层）只做它才做得了的两件：注入时钟、解析模型（要编目与会话配置）。
//!
//! 续写**不写第二条 `pi.user`**、**复用原来那条 submission**、终态 entry 的 `reason` 仍是
//! `done`、`settle_submission` 用原 submission id —— 否则 `queued` 那条永远留着，
//! `busy()` 永远是 true（那正是 #113 之前的状态）。
//!
//! ## 为什么在 `main` 里放在 dispatcher 之前
//!
//! provider 是**同一个** `Arc<dyn Provider>`，dispatcher 点火也抢同一把 `Session` 写锁。
//! 「先接管、后点火」靠的不是函数调用顺序（那只是 `spawn`），而是每条接管**返回前**都等到
//! 这一轮的第一次提交落库（屏障在 `resume_orphan` 里，见那里的注释）。
//!
//! ## 半截文本走哪条路
//!
//! 它留在 `pi.live.generation.message` 里：起轮时由 `pi.generation` 的 **`prepare`** 写成
//! live 的基线（一条文本块），于是续写期间的每次 partial 提交都是「基线 + 增量」→
//! `text_delta` 帧（客户端上的正文接着长，不被抹掉）。同时它作为 **assistant prefill**
//! 交给 provider（`GenerationInput.prefill` → `stream_response`）；终态 entry 里是
//! 「半截 + 续写」拼起来的全文（`harness::generation` 的 `attach_prefill`）。
//! 历史里仍只有一个 assistant 气泡 —— 不选「先把半截落成一条 entry 再重跑」那条路，
//! 那会在桌面端多出一个气泡（协议里没有按 `submissionId` 合并这回事）。
//!
//! 这四条语义（半截基线 / prefill / 不写第二条 `pi.user` / 复用原 submission、settle 用原 id）
//! 现在**都在 `pi.generation` 的 `prepare` 与 `run_generation` 收尾里**；本文件不再是它们的
//! 另一半实现，只剩「扫出来 → 解析模型 → 把计划交给 sessions 起轮」这一跳。

use std::sync::Arc;

use pi_durable::session::commands::TakeoverPlan;

use crate::app::AppState;
use crate::routes::{turn_model, turn_model_from};
use nous_sessions::commands::CommandSource;
use nous_sessions::source::SessionSource;
use nous_sessions::turn::TurnDriver;

/// 多库（#176）：为**一个库**接管断点。
///
/// 与 [`resume_orphans`] 同一套语义，只是本库的 `Session` / `source` / `driver` / `commands`
/// 由装配层直接给（不经过单一 `AppState`），这样每个库都能拿自己的会话 model。编目 / provider
/// 种类是全局——`catalog` 用本库 `AssembledRuntime.models`（各库一致）。
#[allow(clippy::too_many_arguments)]
pub async fn resume_orphans_for(
    session: Arc<pi_durable::session::Session>,
    driver: Arc<dyn TurnDriver>,
    commands: Arc<dyn CommandSource>,
    source: Arc<dyn SessionSource>,
    catalog: &nous_device::ModelsResponse,
    provider_kind: &str,
    plans: Vec<TakeoverPlan>,
    since_ms: u64,
    db_id: &str,
) -> usize {
    let mut started = 0usize;
    for plan in plans {
        let model = match turn_model_from(
            source.as_ref(),
            catalog,
            provider_kind,
            plan.conversation,
            None,
        ) {
            Ok(model) => model,
            Err(error) => {
                eprintln!(
                    "nous-server: 续写会话 {} 起不来（{error}），把 submission {} 收敛成未答",
                    plan.conversation, plan.submission
                );
                if let Err(fail) = commands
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
                Some(_) => "从半截回答接着写",
                None => "一个字都没生成，重跑整轮",
            }
        );
        match nous_sessions::commands::resume_orphan(
            session.clone(),
            driver.clone(),
            commands.clone(),
            plan,
            model,
            since_ms,
            db_id,
        )
        .await
        {
            Ok(()) => started += 1,
            Err(error) => eprintln!("nous-server: 接管没接上：{error}"),
        }
    }
    started
}

/// 逐条接管：解析模型 → 交给 sessions 起轮（复用原 submission / 原 attempt+1 / 半截作 prefill）。
///
/// 起不来的那一条（没有可用模型、会话已被删）**当场收敛 submission**：留一条 `queued`
/// 等于对外说「还在跑」，而实际上永远不会有人接着写。
///
/// 返回真正起来了的条数（起轮的第一次提交落库才算），供 `main` 打印。
pub async fn resume_orphans(
    state: &Arc<AppState>,
    plans: Vec<TakeoverPlan>,
    since_ms: u64,
) -> usize {
    let Some(session) = state.commands().session() else {
        // 只读装配 / 没运行时的进程：`/v1/capabilities` 那边也回 `resumeOrphans:false`，
        // 这里就没有「接管」这回事（不装样子）。
        return 0;
    };
    let Some(runtime) = state.runtime() else {
        return 0;
    };
    let mut started = 0usize;
    // 旧单库入口：路由仍只服务默认库，接管按默认库的 in-flight 键登记。
    let default_db = state.default_db().to_string();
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
        // 起轮的形状（`TurnRequest` / `attempt + 1` / prefill）在 sessions 那侧拼：
        // 这里只交 model 与时钟的锚。
        match nous_sessions::commands::resume_orphan(
            session.clone(),
            runtime.driver.clone(),
            state.commands().clone(),
            plan,
            model,
            since_ms,
            &default_db,
        )
        .await
        {
            Ok(()) => started += 1,
            Err(error) => eprintln!("nous-server: 接管没接上：{error}"),
        }
    }
    started
}
