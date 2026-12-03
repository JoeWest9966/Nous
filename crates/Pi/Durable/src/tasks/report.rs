//! 任务报告：调度器自己发现、又没人能替它上报的那两件事（spec §10.1 的 `Report`，
//! `migration_failed` / `task_outdated`，票 #157）。
//!
//! 上游把报告收在一个 `onReport(report)` 回调里，`ReportInfo` 带 `kind`、`task`（id / kind /
//! conversationId）、可选的 `extension`，外加 `error`。本模块只落与任务调度有关的那两种：
//!
//! | kind | 何时 | 归属（`extension`） |
//! |---|---|---|
//! | `migration_failed` | 定义的 `migrate` 抛错 / 没有相邻步，任务因此 blocked | 装出这个定义的扩展 |
//! | `task_outdated` | 运行中的调用继续用旧定义（新快照缺失 / 太旧 / 迁移不了），每次解析到的定义报一次 | 同上 |
//!
//! 报告**不是**状态：blocked 的原因仍然由 registry + 记录派生（[`super::state::BlockedReason`]），
//! 报告只是给宿主一个「按 kind 数熔断 / 打日志」的入口（spec §10.1 末段）。内置任务
//! （`pi.*`）没有归属扩展，`extension` 为 `None`。

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::Id;

use super::state::BlockedReason;

/// 报告里的任务三元组。上游 `ReportTask`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportTask {
    pub id: Id,
    pub kind: String,
    pub conversation_id: Id,
}

impl ReportTask {
    pub fn of(record: &crate::types::TaskRecord) -> Self {
        Self {
            id: record.id,
            kind: record.kind.clone(),
            conversation_id: record.conversation_id,
        }
    }

    pub fn as_value(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "conversationId": self.conversation_id,
        })
    }
}

/// 报告的种类。上游 `ReportInfo` 里属于任务调度的那两个分支。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskReportKind {
    /// 迁移失败，任务被 blocked（一个定义身份只报一次）。
    MigrationFailed,
    /// 运行中的任务继续用旧定义（`reason` 是当前快照为什么接不下它）。
    TaskOutdated { reason: BlockedReason },
}

impl TaskReportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MigrationFailed => "migration_failed",
            Self::TaskOutdated { .. } => "task_outdated",
        }
    }
}

/// 一条报告。`error` 是给人看的那句话（上游 `Report.error`）。
#[derive(Clone, Debug, PartialEq)]
pub struct TaskReport {
    pub kind: TaskReportKind,
    pub task: ReportTask,
    /// 装出这个定义的扩展名；内置任务为 `None`。
    pub extension: Option<String>,
    pub error: String,
}

impl TaskReport {
    /// 线格式：与上游 `ReportInfo & { error }` 同形，Desk 直接读（`conversationId` 驼峰）。
    pub fn as_value(&self) -> Value {
        let mut value = json!({
            "kind": self.kind.as_str(),
            "task": self.task.as_value(),
            "error": self.error,
        });
        if let Some(extension) = &self.extension {
            value["extension"] = json!(extension);
        }
        if let TaskReportKind::TaskOutdated { reason } = self.kind {
            value["reason"] = json!(reason.as_str());
        }
        value
    }
}

/// 报告的去处。宿主实现它（打日志 / 按 kind 数熔断，spec §10.1 末段）。
///
/// 实现**不许**把错误抛回去：报告是一条旁路（上游「a throwing `onReport` is dropped」）。
pub trait ReportSink: Send + Sync {
    fn report(&self, report: TaskReport);
}

/// 不收报告（默认）。
pub struct NoReports;

impl ReportSink for NoReports {
    fn report(&self, _report: TaskReport) {}
}

/// 判据用：把报告收在内存里。生产别用它（报告不进库、不持久）。
#[derive(Default)]
pub struct RecordingReports {
    reports: Mutex<Vec<TaskReport>>,
}

impl RecordingReports {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn reports(&self) -> Vec<TaskReport> {
        self.reports.lock().expect("reports poisoned").clone()
    }

    pub fn values(&self) -> Vec<Value> {
        self.reports().iter().map(TaskReport::as_value).collect()
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        self.reports().iter().map(|report| report.kind.as_str()).collect()
    }

    pub fn clear(&self) {
        self.reports.lock().expect("reports poisoned").clear();
    }
}

impl ReportSink for RecordingReports {
    fn report(&self, report: TaskReport) {
        self.reports.lock().expect("reports poisoned").push(report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s157_report_wire_shape_carries_the_blocked_reason() {
        let report = TaskReport {
            kind: TaskReportKind::TaskOutdated {
                reason: BlockedReason::TaskTooOld,
            },
            task: ReportTask {
                id: 7,
                kind: "demo".to_string(),
                conversation_id: 2,
            },
            extension: Some("demo-ext".to_string()),
            error: "old".to_string(),
        };
        assert_eq!(
            report.as_value(),
            json!({
                "kind": "task_outdated",
                "task": { "id": 7, "kind": "demo", "conversationId": 2 },
                "extension": "demo-ext",
                "reason": "task_too_old",
                "error": "old",
            })
        );
    }
}
