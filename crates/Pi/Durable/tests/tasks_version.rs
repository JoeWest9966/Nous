//! 票 #133（A1）判据 4/5：`task_too_old` 拒载、只走相邻迁移链、不静默降级。
//!
//! 纯函数测试：不需要库、不需要 tokio。判据名带 `a1_` 前缀。

use serde_json::{json, Value};

use pi_durable::tasks::{
    self, check_migrated, BlockedReason, MigratedTask, Resolution, TaskDefinition, TaskMigrator,
    TaskStatus,
};
use pi_durable::types::TaskRecord;

fn record(version: i64, checkpoint: Value) -> TaskRecord {
    TaskRecord {
        id: 11,
        conversation_id: 2,
        kind: "ext.task".to_string(),
        version,
        input: json!({ "seed": version }),
        owner: None,
        background: false,
        abort_requested: false,
        abort_reason: None,
        abandon_on_restart: None,
        started_at: None,
        ended_at: None,
        restarts: None,
        state: json!({ "status": "pending", "checkpoint": checkpoint }),
        memos: Some(json!({ "kept": true })),
    }
}

fn definition(version: i64) -> TaskDefinition {
    TaskDefinition::new("ext.task", version)
}

/// 记录下每一次被问到的 `from`，并给每一步一个可辨认的产物。
struct Steps {
    known: Vec<i64>,
    calls: std::sync::Arc<std::sync::Mutex<Vec<i64>>>,
    fail_at: Option<i64>,
}

impl Steps {
    fn new(known: &[i64]) -> Self {
        Self {
            known: known.to_vec(),
            calls: Default::default(),
            fail_at: None,
        }
    }

    fn failing_at(known: &[i64], fail_at: i64) -> Self {
        Self {
            known: known.to_vec(),
            calls: Default::default(),
            fail_at: Some(fail_at),
        }
    }
}

impl TaskMigrator for Steps {
    fn step(&self, from: i64, input: &Value, checkpoint: &Value) -> Option<Result<MigratedTask, String>> {
        self.calls.lock().unwrap().push(from);
        if !self.known.contains(&from) {
            return None;
        }
        if self.fail_at == Some(from) {
            return Some(Err("boom".to_string()));
        }
        Some(Ok(MigratedTask {
            input: json!({ "from": from, "was": input }),
            checkpoint: json!({ "from": from, "was": checkpoint }),
        }))
    }
}

// ── 判据 4：旧版本号读新版本写的任务 → 拒绝，文案与上游同构 ────────────────────────

#[test]
fn a1_a_definition_older_than_the_record_is_task_too_old_and_never_downgrades() {
    let stored = record(3, json!({ "phase": "effect" }));
    let resolution = tasks::resolve(&stored, Some(&definition(2)), None);
    match resolution {
        Resolution::Blocked { reason, message } => {
            assert_eq!(reason, BlockedReason::TaskTooOld);
            // 上游 `BlockedReason` 的字面量：`task_too_old`。诊断码是判据，不是散文。
            assert_eq!(reason.as_str(), "task_too_old");
            assert!(message.contains("version 2"), "{message}");
            // `TaskError` 的 Display 把码放在前面，客户端按码分类。
            let error = pi_durable::tasks::TaskError::blocked_with(reason, message);
            assert!(error.to_string().starts_with("task_too_old:"), "{error}");
        }
        other => panic!("旧定义必须被拒，得到 {other:?}"),
    }
    // 「不静默降级」：记录本身（含版本号）没法被这个纯函数改小。
    assert_eq!(stored.version, 3);
}

#[test]
fn a1_a_missing_definition_is_missing_task() {
    let stored = record(1, json!({}));
    match tasks::resolve(&stored, None, None) {
        Resolution::Blocked { reason, .. } => assert_eq!(reason, BlockedReason::MissingTask),
        other => panic!("{other:?}"),
    }
}

// ── 判据 5：只走相邻链，不跳版、不静默 ──────────────────────────────────────────────

#[test]
fn a1_migration_walks_every_adjacent_step_and_only_those() {
    let stored = record(1, json!({ "phase": "prepare" }));
    let steps = Steps::new(&[1, 2]);
    let resolution = tasks::resolve(&stored, Some(&definition(3)), Some(&steps));
    let Resolution::Ready(migrated) = resolution else {
        panic!("相邻链齐全必须 Ready：{resolution:?}");
    };
    assert_eq!(*steps.calls.lock().unwrap(), vec![1, 2], "只有相邻的两步");
    assert_eq!(migrated.version, 3);
    assert_eq!(
        migrated.input,
        json!({ "from": 2, "was": { "from": 1, "was": { "seed": 1 } } })
    );
    assert_eq!(
        tasks::checkpoint(&migrated),
        Some(&json!({ "from": 2, "was": { "from": 1, "was": { "phase": "prepare" } } }))
    );
    assert_eq!(tasks::status(&migrated).unwrap(), TaskStatus::Pending, "迁移不改状态");
    assert_eq!(
        migrated.memos,
        Some(json!({ "kept": true })),
        "迁移不动 memos"
    );
    check_migrated(&stored, &migrated).expect("迁移不许改身份、不许降版本");
}

#[test]
fn a1_a_jump_without_the_adjacent_step_is_migration_failed_with_the_upstream_message() {
    let stored = record(1, json!({ "phase": "prepare" }));
    // 只实现了 1 → 2，没有 2 → 3：跳版不许「一步到位」。
    let steps = Steps::new(&[1]);
    match tasks::resolve(&stored, Some(&definition(3)), Some(&steps)) {
        Resolution::Blocked { reason, message } => {
            assert_eq!(reason, BlockedReason::MigrationFailed);
            assert_eq!(
                message,
                "Task ext.task version 3 has no migration from 2",
                "上游 missingMigration() 的原文"
            );
        }
        other => panic!("缺相邻步必须 Blocked，得到 {other:?}"),
    }
}

#[test]
fn a1_a_newer_definition_without_any_migrator_is_migration_failed_from_the_stored_version() {
    let stored = record(1, json!({}));
    match tasks::resolve(&stored, Some(&definition(2)), None) {
        Resolution::Blocked { reason, message } => {
            assert_eq!(reason, BlockedReason::MigrationFailed);
            assert_eq!(message, "Task ext.task version 2 has no migration from 1");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a1_a_failing_step_blocks_with_its_error_and_never_returns_a_half_migration() {
    let stored = record(1, json!({ "phase": "prepare" }));
    let steps = Steps::failing_at(&[1, 2], 2);
    match tasks::resolve(&stored, Some(&definition(3)), Some(&steps)) {
        Resolution::Blocked { reason, message } => {
            assert_eq!(reason, BlockedReason::MigrationFailed);
            assert!(message.contains("migration from version 2 failed: boom"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    // 两次都被问到（1 成功、2 失败），但没有「迁移一半」的 Returned 记录。
    assert_eq!(*steps.calls.lock().unwrap(), vec![1, 2]);
}

#[test]
fn a1_an_equal_version_needs_no_migration_and_is_ready_unchanged() {
    let stored = record(4, json!({ "phase": "charge" }));
    match tasks::resolve(&stored, Some(&definition(4)), None) {
        Resolution::Ready(ready) => assert_eq!(*ready, stored),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a1_check_migrated_refuses_a_downgrade_or_a_changed_identity() {
    let stored = record(3, json!({}));
    let mut downgraded = stored.clone();
    downgraded.version = 2;
    assert!(check_migrated(&stored, &downgraded).is_err());

    let mut other_task = stored.clone();
    other_task.id = 99;
    assert!(check_migrated(&stored, &other_task).is_err());
}