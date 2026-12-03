//! 任务定义的**版本闸**（spec §5.4 的那张表，票 #133 / A1）。
//!
//! ```text
//! 定义缺失              -> stay pending, blocked: missing_task
//! 定义比记录旧           -> stay pending, blocked: task_too_old
//! 定义比记录新           -> migrate(input, checkpoint, 旧版本)；失败 -> migration_failed
//! 版本相等               -> 直接跑
//! ```
//!
//! 三条纪律：
//!
//! 1. **不静默降级**。记录版本高于定义版本时一律 `task_too_old`，绝不拿旧定义去跑新记录，
//!    也绝不把库里的版本号改小。这是「新版写的库旧版不打开」在任务记录上的同构。
//! 2. **只走相邻链**。从 `record.version` 到 `definition.version` 的每一步都要有自己的迁移；
//!    跳版（1 → 3 却没有 2 → 3）是 `migration_failed`，不是「一步到位」。
//! 3. **迁移与 `running` 同一次提交**。这里只算新记录（纯函数）；落库由
//!    [`super::super::session::tasks::TaskHost::reserve`] 在同一个事务里写「迁移后的记录 +
//!    running」。失败时记录**一个字都不写**（保持 `pending` / `waiting` / `sleeping`）。

use serde_json::Value;

use crate::types::TaskRecord;

use super::state::{BlockedReason, TaskError};

/// 注册表里的任务定义在**版本面**上的投影。这一票只需要 `name` / `version` /
/// 「有没有迁移」；phase 处理器属 A3（#136）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskDefinition {
    pub name: String,
    pub version: i64,
}

impl TaskDefinition {
    pub fn new(name: impl Into<String>, version: i64) -> Self {
        Self {
            name: name.into(),
            version,
        }
    }
}

/// 迁移一步的产物。上游 `migrate()` 返回 `{input, checkpoint}`。
#[derive(Clone, Debug, PartialEq)]
pub struct MigratedTask {
    pub input: Value,
    pub checkpoint: Value,
}

/// 相邻一步的迁移。上游是一个 `migrate(input, checkpoint, fromVersion)` 回调（自己处理所有旧
/// 版本）；我们把它拆成「一步一次 [`step`](Self::step)」，`reserve` 负责沿链调用 ——
/// 这样跳版在链上直接断掉，而不是在某个回调的 `match from` 里静默返回原值。
pub trait TaskMigrator: Send + Sync {
    /// 从 `from` 迁到 `from + 1`。`None` = 没有这一步（→ `migration_failed`）。
    fn step(&self, from: i64, input: &Value, checkpoint: &Value) -> Option<Result<MigratedTask, String>>;
}

/// 定义接不接得下这条记录。上游 `#fit` / `canReserve`。
#[derive(Clone, Debug, PartialEq)]
pub enum Resolution {
    /// 可以直接跑：版本相等，或沿链迁移成功（`record` 是迁移后的样子）。
    ///
    /// 装箱是因为 `TaskRecord` 比 `Blocked` 大一个数量级，而 `Resolution` 每次预留只活在栈上
    /// 一瞬间 —— 让枚举大小跟着 `Blocked` 走。
    Ready(Box<TaskRecord>),
    /// 跑不了：`BlockedReason` 与给人看的那句话。**记录保持原样**，一个字都不写。
    Blocked {
        reason: BlockedReason,
        message: String,
    },
}

impl Resolution {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }
}

/// 上游 `missingMigration()` 的原话：`Task ${kind} version ${version} has no migration from ${from}`。
pub fn missing_migration_message(record: &TaskRecord, definition: &TaskDefinition, from: i64) -> String {
    format!(
        "Task {} version {} has no migration from {from}",
        record.kind, definition.version
    )
}

/// 定义**能不能接**这条记录，只看结构、**不跑迁移**（上游 `canReserve`）。
///
/// 调度器的 phase 边界用它判「换定义后能不能交接」：`Ok(())` = 版本相等，或者定义更新且
/// 有 `migrate`；版本更旧 / 无迁移 = `Err(BlockedReason)`。这与 [`resolve`] 的区别是
/// **不调用** 用户的 `migrate`：边界上的判断不能带副作用（spec §5.4 的 handover 条件）。
pub fn reservable(record: &TaskRecord, definition: &TaskDefinition, has_migrator: bool) -> Result<(), BlockedReason> {
    if definition.version == record.version {
        return Ok(());
    }
    if definition.version < record.version {
        return Err(BlockedReason::TaskTooOld);
    }
    if has_migrator {
        Ok(())
    } else {
        Err(BlockedReason::MigrationFailed)
    }
}

/// 解析定义能否接这条记录。等于 `#fit` + `#resolve` 的纯部分：版本相等直接 Ready；定义更新则
/// 沿相邻链迁移；定义更旧 / 缺失 / 链路断掉 = Blocked。
///
/// `migrator` 为 `None` 而定义又比记录新：`migration_failed` + 上游那句原文。
pub fn resolve(
    record: &TaskRecord,
    definition: Option<&TaskDefinition>,
    migrator: Option<&dyn TaskMigrator>,
) -> Resolution {
    let Some(definition) = definition else {
        return Resolution::Blocked {
            reason: BlockedReason::MissingTask,
            message: format!(
                "task {} has no registered definition for kind {}",
                record.id, record.kind
            ),
        };
    };
    if definition.version == record.version {
        return Resolution::Ready(Box::new(record.clone()));
    }
    if definition.version < record.version {
        // 不静默降级：旧定义不接新记录，也不把库里的版本号改小。
        return Resolution::Blocked {
            reason: BlockedReason::TaskTooOld,
            message: format!(
                "task {} is stored at {} version {}; the registered definition is version {}",
                record.id, record.kind, record.version, definition.version
            ),
        };
    }
    let Some(migrator) = migrator else {
        return Resolution::Blocked {
            reason: BlockedReason::MigrationFailed,
            message: missing_migration_message(record, definition, record.version),
        };
    };
    let Some(checkpoint) = super::state::checkpoint(record).cloned() else {
        return Resolution::Blocked {
            reason: BlockedReason::MigrationFailed,
            message: format!(
                "Task {} version {} has no checkpoint to migrate",
                record.kind, definition.version
            ),
        };
    };

    let mut input = record.input.clone();
    let mut checkpoint = checkpoint;
    // 相邻链：record.version -> record.version + 1 -> ... -> definition.version。
    for from in record.version..definition.version {
        match migrator.step(from, &input, &checkpoint) {
            Some(Ok(migrated)) => {
                input = migrated.input;
                checkpoint = migrated.checkpoint;
            }
            Some(Err(error)) => {
                return Resolution::Blocked {
                    reason: BlockedReason::MigrationFailed,
                    message: format!(
                        "Task {} migration from version {from} failed: {error}",
                        record.kind
                    ),
                }
            }
            None => {
                return Resolution::Blocked {
                    reason: BlockedReason::MigrationFailed,
                    message: missing_migration_message(record, definition, from),
                }
            }
        }
    }

    let mut migrated = record.clone();
    migrated.version = definition.version;
    migrated.input = input;
    // 上游 `{...record.state, checkpoint: migrated.checkpoint}`：状态本身（pending / waiting /
    // sleeping）不因为迁移而改，只有 checkpoint 与 input 换成新定义认识的样子。
    if let Some(state) = migrated.state.as_object_mut() {
        state.insert("checkpoint".to_string(), checkpoint);
    }
    Resolution::Ready(Box::new(migrated))
}

/// 迁移后的记录再走一遍形状校验（版本必须真的被升上去）。给判据用：`resolve` 的成功路径
/// 不该留下「版本没变但 checkpoint 换了」这种半迁移记录。
pub fn check_migrated(original: &TaskRecord, migrated: &TaskRecord) -> Result<(), TaskError> {
    if migrated.id != original.id || migrated.kind != original.kind {
        return Err(TaskError::Shape(
            "migration changed the task identity".to_string(),
        ));
    }
    if migrated.version < original.version {
        return Err(TaskError::Shape(format!(
            "migration downgraded task {} from {} to {}",
            original.id, original.version, migrated.version
        )));
    }
    Ok(())
}