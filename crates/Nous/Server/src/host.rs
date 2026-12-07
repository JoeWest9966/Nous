//! 引擎宿主循环（fixspec ⑤，spec §5.6）：生产启动路径第一次真的接上调度器。
//!
//! 之前生产只调 `Scheduler::open_scoped`（每轮一次、不扫全库），于是：
//!
//! - 启动没有全库 `running` 对账（`running` 记录永远留在库里，`restarts` 不涨）；
//! - 没有 `abandonOnRestart` 的首轮 pass；
//! - `session::harness::Harness`（`onWake` / `wait_for_due`）在 src 外零引用 ——
//!   睡眠 / signal 只在一轮 turn 内被唤醒，进程闲时睡着的任务没人叫。
//!
//! 本模块补上两件：
//!
//! 1. **`Scheduler::open`**：全库 `running` → `pending` + `restarts+1`（§5.4 Restarts），
//!    第一次调度 pass 标 `abandonOnRestart`（纯 open 不标记，只读的 open 不标任何任务）。
//! 2. **宿主循环**：`Harness` 的唤醒契约 —— `wake()` 说「现在要不要进程」，`at` 是最早
//!    睡眠点。有活能跑就跑一轮（reconcile + 驱动）；到点 / signal-ready 的**睡着的
//!    generation** 交给 driver 续跑（driver 拥有 provider backend —— 宿主循环不自己
//!    驱动 generation，避免与在飞的轮次双驱同一份 `pi.generation`，评审 fixspec ① 的
//!    并发病不在这里重演）。只等 signal 的睡眠没有 alarm，靠短轮询（§5.6 允许
//!    onWake 或轮询两种宿主形态）。
//!
//! 「kill -9 → 重启续跑」在真引擎上成立的前提就是这两件：崩溃留下的 `running` 在重启时
//! 被对账成 `pending`（接管 / 宿主循环续跑），睡着的任务在唤醒点被续跑。

use std::sync::{Arc, Mutex};

use pi_durable::harness::clock::Clock;
use pi_durable::session::harness::Harness;
use pi_durable::session::Session;
use pi_durable::tasks::generation::GenerationInput;
use pi_durable::tasks::{signals, RestartLimit, Scheduler, StaticRegistry, TaskStatus};
use nous_sessions::turn::{mark_turn_started, mark_turn_finished, TurnDriver};
use nous_sessions::commands::CommandSource;
use serde_json::Value;

/// 只等 signal 的睡眠的轮询间隔（§5.6 的轮询宿主形态；没有更早的 alarm 才走它）。
const SIGNAL_POLL_MS: std::time::Duration = std::time::Duration::from_millis(500);

/// 宿主循环的句柄（`main` 持有；进程生命周期与 server 同长）。
pub struct HostHandle {
    scheduler: Arc<Scheduler>,
    driver: Arc<dyn TurnDriver>,
    commands: Arc<dyn CommandSource>,
    clock: Arc<dyn Clock>,
    /// #178：本宿主循环服务的库 id —— in-flight 登记按 `(dbId, conversation)` 键，
    /// 两库同 id 会话才不串号。
    db_id: String,
}

/// 启动：`Scheduler::open` + 拉起宿主循环。返回句柄（错误 = 打开失败，进程不该装作没事）。
pub async fn spawn(
    session: Arc<Session>,
    driver: Arc<dyn TurnDriver>,
    commands: Arc<dyn CommandSource>,
    clock: Arc<dyn Clock>,
    db_id: impl Into<String>,
) -> Result<Arc<HostHandle>, String> {
    // 注册表故意留空：内置任务在这里一律 **blocked**（定义缺失），宿主循环不驱动它们 ——
    // `pi.generation` 归 driver 轮次（它持有 provider backend），`pi.tool` / `pi.compaction`
    // 的定义随各自票接进 driver 的 scoped registry。对账 / 首轮 pass / `wake()` /
    // `inspect()` 都不看注册表（blocked 是派生态，不写库）。
    let scheduler = Scheduler::open(
        session.clone(),
        clock.clone(),
        Arc::new(StaticRegistry::new(Vec::new())),
        RestartLimit::default(),
    )
    .await
    .map_err(|error| error.to_string())?;
    let handle = Arc::new(HostHandle {
        scheduler,
        driver,
        commands,
        clock,
        db_id: db_id.into(),
    });
    tokio::spawn(host_loop(handle.clone()));
    Ok(handle)
}

/// 常驻循环：一拍 = 唤醒检查 + 驱动；睡到最早睡眠点（§5.6 的 alarm）或轮询间隔。
async fn host_loop(handle: Arc<HostHandle>) {
    loop {
        if let Err(error) = handle.tick().await {
            eprintln!("nous-server: 宿主循环一拍失败：{error}");
        }
        let at = match handle.scheduler.wake().await {
            Ok(wake) => wake.at,
            Err(error) => {
                eprintln!("nous-server: 宿主循环读唤醒点失败：{error}");
                None
            }
        };
        match at {
            Some(at) => handle.clock.wait_until(at).await,
            None => tokio::time::sleep(SIGNAL_POLL_MS).await,
        }
    }
}

impl HostHandle {
    /// 一拍：对账 + 驱动；把到点 / signal-ready 的睡着的 generation 交给 driver。
    async fn tick(&self) -> Result<(), String> {
        // §5.6 的唤醒契约（`session::harness::Harness`）：`wake()` 说现在要不要进程，
        // `due_sleeps()` 列出到点的睡眠。调度器的 `wake()` 比它多收窄一层（注册表挡住
        // 的 pending 不算能跑）——空注册表下两者等价。
        let harness = Harness::polling(self.scheduler.host().clone());
        let wake = self
            .scheduler
            .wake()
            .await
            .map_err(|error| error.to_string())?;
        if !wake.active {
            return Ok(());
        }
        // 对账 pass（级联 mark / abandonOnRestart 首轮 / finalize hold）+ 驱动非 blocked
        // 任务（空注册表下内置 kind 全部 skipped，只跑对账）。
        if let Err(error) = self.scheduler.run_once().await {
            eprintln!("nous-server: 宿主循环驱动失败：{error}");
        }
        // 到点的睡眠（B1 `due_sleeps`）：睡着的 generation 交给 driver 续跑。
        for task_id in harness.due_sleeps().await.map_err(|error| error.to_string())? {
            let Some(record) = self
                .scheduler
                .host()
                .load(task_id)
                .await
                .map_err(|error| error.to_string())?
            else {
                continue;
            };
            if record.kind != "pi.generation" {
                continue;
            }
            if nous_sessions::turn::has_inflight_turn(&self.db_id, record.conversation_id) {
                continue; // 已有轮次在驱动这条会话 —— 不并发第二条（fixspec ①）。
            }
            self.resume_sleeping(record).await?;
        }
        // signal-ready 但未到点的睡眠（B2 `ready_signal`）：只有列出的 key 上有未消费
        // 值才算；`due_sleeps` 不含它们，这里补上（`Harness::wake` 的 active 已经算过）。
        for task in self
            .scheduler
            .inspect()
            .await
            .map_err(|error| error.to_string())?
        {
            if task.status != TaskStatus::Sleeping || task.kind != "pi.generation" {
                continue;
            }
            if nous_sessions::turn::has_inflight_turn(&self.db_id, task.conversation_id) {
                continue;
            }
            let Some(record) = self
                .scheduler
                .host()
                .load(task.id)
                .await
                .map_err(|error| error.to_string())?
            else {
                continue;
            };
            if signals::ready_signal(&record).is_none() {
                continue;
            }
            self.resume_sleeping(record).await?;
        }
        Ok(())
    }

    /// 把一条睡着的 `pi.generation` 交给 driver 续跑（§5.6 的唤醒点）。
    async fn resume_sleeping(&self, record: pi_durable::types::TaskRecord) -> Result<(), String> {
        let input: GenerationInput = serde_json::from_value(record.input.clone())
            .map_err(|error| format!("generation task {} 的 input 解不开：{error}", record.id))?;
        let model = crate::runtime::model_from_ref(&nous_device::ModelRef {
            provider: input
                .model
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("faux")
                .to_string(),
            model_id: input
                .model
                .get("modelId")
                .and_then(Value::as_str)
                .unwrap_or("echo")
                .to_string(),
        });
        let attempt = record
            .state
            .get("checkpoint")
            .and_then(|checkpoint| checkpoint.get("attempt"))
            .and_then(Value::as_u64)
            .unwrap_or(input.attempt);
        let conversation = input.conversation;
        let submission = input.submission;
        let request = nous_sessions::turn::TurnRequest {
            conversation,
            submission,
            entry_id: 0,
            live: input.live,
            model,
            context: pi_ai::Context::new(Vec::new()),
            attempt,
            prefill: input.prefill.clone(),
        };
        let driver = self.driver.clone();
        let commands = self.commands.clone();
        // 先登记再 spawn：否则循环的下一拍（在 spawn 的 future 第一次被 poll 之前）会
        // 以为没有轮次在跑，又起一条 —— 双驱同一份 `pi.generation`。
        let db_id = self.db_id.clone();
        mark_turn_started(&db_id, conversation);
        tokio::spawn(async move {
            if let Err(error) = driver.run(request).await {
                eprintln!(
                    "nous-server: 宿主唤醒的续跑失败（会话 {conversation}，submission {submission}）：{error}"
                );
                if let Err(fail) = commands
                    .fail_submission(conversation, submission, "model_error")
                    .await
                {
                    eprintln!("nous-server: submission 收敛失败：{fail}");
                }
            }
            mark_turn_finished(&db_id, conversation);
        });
        Ok(())
    }
}
