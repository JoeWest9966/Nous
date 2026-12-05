//! #161 阶段 4（p4a）：Code Mode 的**释放闸门**（调度器在预留 owned nested 之前问一次）。
//!
//! 两件事都必须在「放跑子任务之前」判定，用已提交事实算：
//!
//! 1. **父任务的持久 deadline**（票 §7.5：重启不能让超时无限延长）。重开后父 codemode 任务
//!    还在 `waiting`，它名下已准入但没跑过的 nested 仍是 `pending`；如果调度器先放跑子任务，
//!    父任务只能等子任务跑完才在 resume 里发现 deadline 过期 —— 已过期的 run 又产生了一次
//!    不该有的工具副作用。闸门在释放前读 `pi.codemode.run.deadline`，过期就 `Refuse`
//!    （调度器打 abort 标记，子任务按通用语义收敛成 `aborted`，父任务随后结算
//!    `budget_deadline`）。
//! 2. **模型调用的并发上限**（票 §4.9：上游最多 4 个在飞）。到顶就 `Defer` —— 保持
//!    `pending`、不 abort、不丢弃，等前一批落终态后下一次调度 pass 再放。
//!
//! 判定只看 `TaskRecord` / 文档，不看内存计数器：崩溃重开后同一条上限、同一条 deadline 照样
//! 成立（票 §10.3「不把 Node/进程内存当恢复证据」的同一条纪律）。

use pi_durable::harness::registry::to_script_identifier;
use pi_durable::tasks::{Release, ReleaseGate};
use pi_durable::types::TaskRecord;
use pi_durable::{DocumentPoint, Storage};
use serde_json::{json, Value};

use crate::codemode::docs::{RUN_KEY, RUN_KIND};
use crate::codemode::models::{self, MAX_CONCURRENT_MODEL_CALLS};

/// 生产与判据共用的释放闸门。
#[derive(Debug, Default, Clone, Copy)]
pub struct CodemodeReleaseGate;

impl CodemodeReleaseGate {
    pub fn arc() -> std::sync::Arc<dyn ReleaseGate> {
        std::sync::Arc::new(Self)
    }
}

impl ReleaseGate for CodemodeReleaseGate {
    fn release(&self, storage: &Storage, record: &TaskRecord, now_ms: i64) -> Release {
        // 只对「owned 子任务」立规矩：会话自带的任务没有父 codemode，也没并发关系。
        let Some(owner) = record.owner else {
            return Release::Allow;
        };
        if let Some(deadline) = run_deadline(storage, owner) {
            if deadline <= now_ms {
                return Release::Refuse(format!(
                    "codemode run {owner} deadline {deadline} expired before releasing task {}",
                    record.id
                ));
            }
        }
        let tool = record
            .input
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if models::is_model_tool(tool) {
            let in_flight = storage
                .tasks(record.conversation_id)
                .map(|tasks| models::model_calls_in_flight(&tasks, owner))
                .unwrap_or(0);
            if in_flight >= MAX_CONCURRENT_MODEL_CALLS {
                return Release::Defer;
            }
        }
        Release::Allow
    }
}

/// 父任务（codemode）在 `pi.codemode.run` 里持久化的 deadline（epoch ms，注入钟）。
/// 文档不在（还没窗口 0 提交 / 已退役）= `None`。
fn run_deadline(storage: &Storage, task: i64) -> Option<i64> {
    let record = storage
        .find_document(
            &json!({
                "kind": RUN_KIND,
                "scope": { "kind": "task", "taskId": task },
                "key": RUN_KEY,
            }),
            DocumentPoint::Current,
        )
        .ok()??;
    let id = record.get("id").and_then(Value::as_i64)?;
    let doc = storage.materialize(id, DocumentPoint::Current).ok()??;
    doc.value.get("deadline").and_then(Value::as_i64)
}

/// 声明段里的脚本名（给宿主渲染 TS 签名；与 `ToolDecl::js_name` 同一个规则）。
pub fn script_name(name: &str) -> String {
    to_script_identifier(name)
}
