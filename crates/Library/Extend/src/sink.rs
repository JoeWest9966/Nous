//! 宿主注入的会话提交线（#159 ② / C2 #145）。
//!
//! ## 为什么要有这一层
//!
//! `pi.ext` 文档（扩展私有状态）与 `pi.tool-result` 必须在**同一个 commit** 里落库
//! （C2 #145：禁止先写 entry 后补 state），而生产上全库唯一的写者是
//! `pi_durable::Session`（一把写锁、同一次提交，`pi.system` 段与 `pi.tool-result`
//! 走的就是它）。扩展运行时自己开库（`config.db` 那条路）会给 `nous.db` 开**第二个
//! 写者** —— 所以「写提交」从 [`Audit`](crate::audit::Audit) 里抽出来，交给宿主注入的
//! [`CommitSink`]：
//!
//! - **probe / 独立进程**：`Audit::open` 自己开库（那条路原样保留）；
//! - **生产**：宿主（`nous-sessions` 的 `SessionCommitSink`）走 `Session::commit`，
//!   与会话提交线同一把锁、同一次提交。
//!
//! ## 幂等
//!
//! tool 调用的幂等键是 `(会话, 调用)`：同一键重放 → 复用既有回执，不写第二次
//! （C1 #144：扫库判重，重启后仍成立）。段提交的零增量由 `system` planner 判定，
//! 不带键。装 / 卸 / 禁用 / 熔断的 `pi.extension` 审计**留在会话回放域之外**
//! （C5 #148 决定 4），不走这条线。

use std::sync::Arc;

use pi_durable::StorageError;
use pi_durable::StorageWrite;
use serde_json::Value;

/// 一次提交的幂等键。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitKey {
    /// tool 调用：同一 `(会话, call)` 重放 → 复用回执，不写第二次。
    ToolCall { call: u64 },
    /// 无判重（段：零增量由 planner 判定）。
    None,
}

/// 一次幂等提交的回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitReceipt {
    /// 结果 entry 的 id（tool 提交的第一条 entry）。
    pub entry_id: i64,
    /// 这次提交落库的 `commit_seq`。
    pub commit_seq: i64,
    /// 同一幂等键的重放（既有提交被复用，没有新写）。
    pub replayed: bool,
}

/// 一份文档的当前值（`find_document` + `materialize(Current)` 的投影）。
#[derive(Debug, Clone)]
pub struct StoredDocumentView {
    pub record: Value,
    pub value: Value,
}

/// 宿主注入的会话读写面。生产实现 = `pi_durable::Session::commit`（写）+ 每调用现开
/// 的只读 `Storage`（读）；probe 实现 = 扩展运行时自己开的那份库。
///
/// 同步面：扩展运行时的工具调用跑在它自己的线程上（不占 tokio 执行器），所以 trait
/// 不 async —— 生产实现在内部桥到 `Session::commit`（`Session` 的锁是 tokio 锁，
/// 纯 future，任何执行器都能驱动）。
pub trait CommitSink: Send + Sync {
    /// 幂等提交一批写。命中既有提交（tool 键）→ 复用回执，不写。
    fn commit(
        &self,
        conversation: i64,
        key: &CommitKey,
        writes: Vec<StorageWrite>,
        result_entry_id: i64,
    ) -> Result<CommitReceipt, StorageError>;

    /// 某会话已提交的 entry（升序）：幂等扫描与段重放的读口。
    fn entries(&self, conversation: i64) -> Result<Vec<Value>, StorageError>;

    /// 一条 entry 与它落库时的 `commit_seq`。
    fn entry(&self, id: i64) -> Result<Option<(Value, i64)>, StorageError>;

    /// 一份文档的当前值（`pi.ext` / `pi.agent` 投影的读口）。
    fn document(&self, address: &Value) -> Result<Option<StoredDocumentView>, StorageError>;

    /// 铸一个 durable id（调用身份的下限来源；调用方有准的 durable 事实时优先
    /// 用自己的，本方法只是「别拿进程内计数器当身份」的下限，C1 #144）。
    fn mint_id(&self) -> Result<i64, StorageError>;
}

/// 会话级提交线的工厂：`session_id -> CommitSink`。
///
/// 今天全库一个 `Session`（所有会话共用同一把写锁），工厂对全部会话返回同一个
/// sink；将来若改成「一会话一个 Session」，只改工厂这一处。
pub trait SessionSinkFactory: Send + Sync {
    fn sink_for(&self, conversation: i64) -> Option<Arc<dyn CommitSink>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 契约自检：trait 对象可用（生产实现要按 `Arc<dyn CommitSink>` 注入）。
    #[test]
    fn traits_are_object_safe() {
        fn assert_object_safe(_: &dyn CommitSink, _: &dyn SessionSinkFactory) {}
        // 编译得过就是绿（object safe 判据）。
        let _ = assert_object_safe as for<'a> fn(&'a dyn CommitSink, &'a dyn SessionSinkFactory);
    }
}
