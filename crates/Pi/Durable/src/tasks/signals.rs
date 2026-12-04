//! **Signals**：外部世界打进活任务的 typed JSON 值（upstream spec §5.7，票 #139 / B2）。
//!
//! 这一层是**纯函数 + 类型**：`SignalToken`（`defineSignal` 的对应物）、等待键、投递与
//! 唤醒的判定。提交点、存储扫描、钟在 [`crate::session::tasks::TaskHost`] 与
//! [`crate::session::harness::Harness`]。本模块不碰库、不读 `SystemTime`。
//!
//! ## 值住在任务 record 里
//!
//! 一个 key 的状态存在任务 `memos` 的 `pi.signal.<signal 名>/<key>`：`{ version, value }`，
//! 被一次唤醒消费后加 `consumed: true`；过期则 `{ expired: true }`。signal 名不含 `/`，
//! 所以名字不会互相撞；`pi.` 前缀归 Harness。值跟 memos 走同一条寿命（跨 checkpoint /
//! 对账 / 交接 / 迁移都在，进 `terminal` / `completing` 才消失）。
//!
//! ## 投递的结果域（逐字对齐）
//!
//! `delivered` / `duplicate` / `invalid` / `closed` / `not_found`。**不检查谁在发**。
//!
//! ## 一个 key 只等一次
//!
//! 消费它的那次唤醒把 memo 标 `consumed`；第二次在同 key 上睡，[`crate::tasks::machine::commit_state`]
//! 会拒绝。同种 signal 的第二次等待用新 key（`ci-1` / `ci-2`）。webhook 重试打同一个 key 得
//! `duplicate`，不重复唤醒。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::types::TaskRecord;

use super::state::{self, sleep_deadline, TaskError, TaskStatus};

/// signal memo 名的前缀。`pi.` 归 Harness（spec §5.7 Storage）。
pub const SIGNAL_MEMO_PREFIX: &str = "pi.signal.";

/// `defineSignal()` 的失败。schema / 名字 / 版本不合法时抛。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalError {
    /// 名字为空或含 `/`。
    BadName(String),
    /// 版本不是正整数。
    BadVersion(i64),
    /// schema 编不过（不是合法 JSON Schema）。
    BadSchema(String),
    /// `key()` 收了空键。
    EmptyKey,
}

impl std::fmt::Display for SignalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadName(name) => write!(
                f,
                "signal name must be non-empty and contain no '/': {name:?}"
            ),
            Self::BadVersion(version) => {
                write!(f, "signal version must be a positive integer: {version}")
            }
            Self::BadSchema(message) => write!(f, "signal schema is not valid JSON Schema: {message}"),
            Self::EmptyKey => f.write_str("signal key must be non-empty"),
        }
    }
}

impl std::error::Error for SignalError {}

/// 旧版本值的迁移回调（上游 `migrate: (value, fromVersion) => Static<S>`，#160 C）。
///
/// 把 `from_version` 存下的值迁到 token 当前版本的形状。`Err` = 上游的 throw
/// （spec §5.7 Reading：a missing or throwing `migrate` … throws）。
pub trait SignalMigrator: Send + Sync {
    fn migrate(&self, value: &Value, from_version: i64) -> Result<Value, String>;
}

/// 函数形态的 [`SignalMigrator`]（判据与扩展侧用）。
pub fn signal_migrator(
    f: impl Fn(&Value, i64) -> Result<Value, String> + Send + Sync + 'static,
) -> Arc<dyn SignalMigrator> {
    type MigrateFn = dyn Fn(&Value, i64) -> Result<Value, String> + Send + Sync;
    // 闭包装箱：包一层捕获环境的适配器（`Box<dyn Fn>` 没法直接当 trait 对象用）。
    struct Boxed(std::sync::Mutex<Box<MigrateFn>>);
    impl SignalMigrator for Boxed {
        fn migrate(&self, value: &Value, from_version: i64) -> Result<Value, String> {
            (self.0.lock().expect("migrator poisoned"))(value, from_version)
        }
    }
    Arc::new(Boxed(std::sync::Mutex::new(Box::new(f))))
}

/// `defineSignal({name, version, schema, migrate})` 的产物。上游 `SignalToken<T>`。
///
/// `T`（值的静态类型）在 Rust 里由调用点自己的类型承担，不塞进这个 token；token 持
/// 名字 / 版本 / schema / 可选 `migrate` —— 投递、读取（含迁移）真正用得着的四样。
///
/// 相等性只比名字 / 版本 / schema：两个同形但换了 migrator 的 token 视为相等
/// （migrator 是行为，不是身份；上游对象相等在这里没有对应物）。
#[derive(Clone)]
pub struct SignalToken {
    name: String,
    version: i64,
    schema: Value,
    migrate: Option<Arc<dyn SignalMigrator>>,
    /// 装出这个定义的扩展名（内置 / 直接 `define_signal` 是 `None`）。
    owner: Option<String>,
    /// 归属扩展的进程当前可达吗。不可达时**迁移跑不了**（migrate 是扩展代码），
    /// 但同版本的值照旧可读 —— 见 [#160 C]「扩展进程不可达」那一格。
    owner_available: bool,
}

impl std::fmt::Debug for SignalToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalToken")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("schema", &self.schema)
            .field("migrate", &self.migrate.is_some())
            .field("owner", &self.owner)
            .field("owner_available", &self.owner_available)
            .finish()
    }
}

impl PartialEq for SignalToken {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.version == other.version && self.schema == other.schema
    }
}

impl SignalToken {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> i64 {
        self.version
    }

    pub fn schema(&self) -> &Value {
        &self.schema
    }

    /// 一次等待的键。空键抛（spec §5.7「`key(key)` throws for an empty key」）。
    pub fn key(&self, key: &str) -> Result<SignalKey, SignalError> {
        if key.is_empty() {
            return Err(SignalError::EmptyKey);
        }
        Ok(SignalKey {
            signal: self.name.clone(),
            key: key.to_string(),
        })
    }

    /// 这个 key 的 memo 名：`pi.signal.<name>/<key>`。
    pub fn memo_name(&self, key: &str) -> String {
        memo_name(&self.name, key)
    }

    /// 读取时能不能迁移旧版本的值。
    ///
    /// 归属扩展不可达时**不能**：`migrate` 是扩展代码，进程不在就没法跑。同版本的值不受影响。
    pub fn has_migrator(&self) -> bool {
        self.migrate.is_some() && self.owner_available
    }

    /// 装出它的扩展名（内置 / 直接 `define_signal` 是 `None`）。
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// 归属扩展的进程当前可达吗。没有归属恒 `true`（内置 signal 不依赖扩展进程）。
    pub fn owner_available(&self) -> bool {
        self.owner_available
    }

    /// 装上迁移回调（上游 `defineSignal({..., migrate})` 的可选项）。
    pub fn with_migrator(mut self, migrator: Arc<dyn SignalMigrator>) -> Self {
        self.migrate = Some(migrator);
        self
    }

    /// 从注册表定义构造（名字 / 版本 / schema / migrate / 归属一次到位）。
    ///
    /// 归属扩展**不可达**时把 `migrate` 摘掉：留着一个永远跑不了的回调只会把
    /// 「进程不在」误报成「迁移失败」。
    pub fn from_definition(definition: &SignalDefinition, owner_available: bool) -> Self {
        Self {
            name: definition.name.clone(),
            version: definition.version,
            schema: definition.schema.clone(),
            migrate: if owner_available {
                definition.migrate.clone()
            } else {
                None
            },
            owner: definition.extension.clone(),
            owner_available,
        }
    }
}

/// 构造一个 `SignalToken`。上游 `defineSignal()`。
///
/// 抛：名字为空或含 `/`；版本不是正整数；schema 编不过（不是合法 JSON Schema）。
/// pi-schema 的 `bigint()` / `bytes()` 会承认非 JSON 值，但我们收的是 JSON Schema
/// （`serde_json::Value`），非 JSON 值根本表达不出来 —— 这条检查在类型层就满足了。
pub fn define_signal(
    name: impl Into<String>,
    version: i64,
    schema: Value,
) -> Result<SignalToken, SignalError> {
    let name = name.into();
    if name.is_empty() || name.contains('/') {
        return Err(SignalError::BadName(name));
    }
    if version <= 0 {
        return Err(SignalError::BadVersion(version));
    }
    // 空对象 / true / null 都当「接受任意 JSON」；其余必须能编译成一个 validator。
    if !schema_accepts_anything(&schema) {
        jsonschema::JSONSchema::compile(&schema)
            .map_err(|error| SignalError::BadSchema(error.to_string()))?;
    }
    Ok(SignalToken {
        name,
        version,
        schema,
        migrate: None,
        owner: None,
        owner_available: true,
    })
}

/// 一个等待键。上游 `SignalKey<T>`：JSON 上是 `{signal, key}`（`~value` 是幻影类型、不落库）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalKey {
    pub signal: String,
    pub key: String,
}

/// key 的状态：一个值，或因 deadline 先到而过期。上游 `SignalState<T>`。
#[derive(Clone, Debug, PartialEq)]
pub enum SignalState {
    Value(Value),
    Expired,
}

/// 投递结果。上游 `SignalResult`，**逐字**是这五个词。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalResult {
    Delivered,
    Duplicate,
    Invalid,
    Closed,
    NotFound,
}

impl SignalResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Duplicate => "duplicate",
            Self::Invalid => "invalid",
            Self::Closed => "closed",
            Self::NotFound => "not_found",
        }
    }
}

/// 一次投递的判定结果：结果词 + 需要落库的记录（没有改变时为 `None`）。
#[derive(Clone, Debug, PartialEq)]
pub struct Delivery {
    pub result: SignalResult,
    pub record: Option<TaskRecord>,
}

/// `tx.signal()` 的纯判定（spec §5.7 Delivery 的顺序）：
///
/// 1. `closed`：终态 / `completing` / 已标 abort；
/// 2. `invalid`：空 key，或值不符 schema；
/// 3. `duplicate`：key 上已有值（消费没消费都算）；`closed`：key 已 expired；
/// 4. `closed`：任务正睡在这个 key 上且它的 `until` 已过（同一次提交把 key 标 expired）；
/// 5. 否则 `delivered`：把值连同 token 的版本存进 memos。
///
/// 任务**不必已经睡在这个 key 上**：跑着时 / 睡在别的 key 上时投进来的值会留着，之后睡在这个
/// key 上立即醒。`delivered` 只表示 durable 收下了，不表示被消费。
pub fn deliver(
    record: &TaskRecord,
    token: &SignalToken,
    key: &str,
    value: &Value,
    now_ms: u64,
) -> Result<Delivery, TaskError> {
    let status = state::status(record)?;
    if status.is_terminal() || status == TaskStatus::Completing || record.abort_requested {
        return Ok(Delivery {
            result: SignalResult::Closed,
            record: None,
        });
    }
    if key.is_empty() || !matches_schema(&token.schema, value) {
        return Ok(Delivery {
            result: SignalResult::Invalid,
            record: None,
        });
    }
    let name = token.memo_name(key);
    match state::memo(record, &name) {
        Some(entry) if memo_expired(entry) => {
            return Ok(Delivery {
                result: SignalResult::Closed,
                record: None,
            });
        }
        Some(entry) if entry_has_value(entry) => {
            return Ok(Delivery {
                result: SignalResult::Duplicate,
                record: None,
            });
        }
        _ => {}
    }
    // 步骤 4：正睡在这个 key 上，且 deadline 先到了。
    if status == TaskStatus::Sleeping && sleeping_on(record, &token.name, key) {
        if let Some(until) = sleep_deadline(record) {
            if until <= now_ms {
                let mut memos = memos_map(record)?;
                memos.insert(name, json!({ "expired": true }));
                return Ok(Delivery {
                    result: SignalResult::Closed,
                    record: Some(with_memos(record, memos)),
                });
            }
        }
    }
    // 步骤 5：存值。
    let mut memos = memos_map(record)?;
    memos.insert(
        name,
        json!({ "version": token.version, "value": value }),
    );
    Ok(Delivery {
        result: SignalResult::Delivered,
        record: Some(with_memos(record, memos)),
    })
}

/// 预留一条 `sleeping` 记录时算出的唤醒 + 需要合进 memos 的 `consumed` / `expired` 标记。
#[derive(Clone, Debug, PartialEq)]
pub struct WokenSleep {
    /// 写进 `task.state.wake`：`{reason:"signal",signal,key}` / `{reason:"expired"}` / `{reason:"time"}`。
    pub wake: Value,
    /// 要合进记录的最新 memos；没有改变时为 `None`。
    pub memos: Option<Value>,
}

/// 一条 sleeping 任务能不能醒、醒来的原因（spec §5.6 Wakes）。
///
/// - 第一个「列出的 key 上有未被消费的值」→ `signal`，同一次提交把该 key 标 `consumed`；
/// - 否则 `until` 到了：有 signals → `expired`，同一次提交把**所有没有值的 listed key** 标
///   `expired`；没有 signals → `time`；
/// - 都没到 → `None`（这条睡眠还不能被预留）。
pub fn wake_sleeping(
    record: &TaskRecord,
    now_ms: u64,
) -> Result<Option<WokenSleep>, TaskError> {
    let keys = signal_keys(record);
    let mut memos = memos_map(record)?;
    for sk in &keys {
        let name = memo_name(&sk.signal, &sk.key);
        if let Some(entry) = memos.get(&name).cloned() {
            if entry_has_value(&entry) && !memo_consumed(&entry) {
                let mut marked = entry;
                if let Some(obj) = marked.as_object_mut() {
                    obj.insert("consumed".to_string(), json!(true));
                }
                memos.insert(name, marked);
                return Ok(Some(WokenSleep {
                    wake: json!({
                        "reason": "signal",
                        "signal": sk.signal,
                        "key": sk.key,
                    }),
                    memos: Some(Value::Object(memos)),
                }));
            }
        }
    }
    if let Some(until) = sleep_deadline(record) {
        if until <= now_ms {
            if keys.is_empty() {
                return Ok(Some(WokenSleep {
                    wake: json!({ "reason": "time" }),
                    memos: None,
                }));
            }
            for sk in &keys {
                let name = memo_name(&sk.signal, &sk.key);
                let has_value = memos
                    .get(&name)
                    .map(entry_has_value)
                    .unwrap_or(false);
                if !has_value {
                    memos.insert(name, json!({ "expired": true }));
                }
            }
            return Ok(Some(WokenSleep {
                wake: json!({ "reason": "expired" }),
                memos: Some(Value::Object(memos)),
            }));
        }
    }
    Ok(None)
}

/// 一条睡眠里列出的、第一个「有未被消费的值」的 key（`wake_of` 用它判 active）。纯读。
pub fn ready_signal(record: &TaskRecord) -> Option<SignalKey> {
    for sk in signal_keys(record) {
        let name = memo_name(&sk.signal, &sk.key);
        if let Some(entry) = state::memo(record, &name) {
            if entry_has_value(entry) && !memo_consumed(entry) {
                return Some(sk);
            }
        }
    }
    None
}

/// 一条记录里 `state.signals` 的键集合。形状不对（比如旧测试里的 `{k:true}`）按空处理。
pub fn signal_keys(record: &TaskRecord) -> Vec<SignalKey> {
    record
        .state
        .get("signals")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// 这条记录里有没有一个 memo，`pi.signal.<name>/<key>` 上有值（不管消费没消费）。给判据读。
pub fn has_value(record: &TaskRecord, signal: &str, key: &str) -> bool {
    state::memo(record, &memo_name(signal, key))
        .map(entry_has_value)
        .unwrap_or(false)
}

/// 这条记录里某个 key 的 memo 是否已被消费。
pub fn is_consumed(record: &TaskRecord, signal: &str, key: &str) -> bool {
    state::memo(record, &memo_name(signal, key))
        .map(memo_consumed)
        .unwrap_or(false)
}

/// 这条记录里某个 key 的 memo 是否已过期。
pub fn is_expired(record: &TaskRecord, signal: &str, key: &str) -> bool {
    state::memo(record, &memo_name(signal, key))
        .map(memo_expired)
        .unwrap_or(false)
}

/// memo 名 → `(signal 名, key)`。不以前缀开头或没有 `/` 分隔 → `None`。
///
/// [`memo_name`] 的逆；前缀与分隔规则只有这一处（快照投影等 JSON 面的调用方用它拆名，
/// 不自己再抄一遍 `"pi.signal."`）。
pub fn parse_memo_name(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix(SIGNAL_MEMO_PREFIX)
        .and_then(|rest| rest.split_once('/'))
}

pub fn memo_name(signal: &str, key: &str) -> String {
    format!("{SIGNAL_MEMO_PREFIX}{signal}/{key}")
}

fn memos_map(record: &TaskRecord) -> Result<Map<String, Value>, TaskError> {
    match &record.memos {
        None => Ok(Map::new()),
        Some(Value::Object(memos)) => Ok(memos.clone()),
        Some(other) => Err(TaskError::Shape(format!(
            "task {} has memos that are not an object: {other}",
            record.id
        ))),
    }
}

fn with_memos(record: &TaskRecord, memos: Map<String, Value>) -> TaskRecord {
    let mut next = record.clone();
    next.memos = Some(Value::Object(memos));
    next
}

/// memo 里有值（`value` 键在）。
pub fn entry_has_value(entry: &Value) -> bool {
    entry
        .as_object()
        .map(|obj| obj.contains_key("value"))
        .unwrap_or(false)
}

/// memo 的 `consumed` 键（单一来源：写入与读取都用它）。
pub fn memo_consumed(entry: &Value) -> bool {
    entry.get("consumed").and_then(Value::as_bool).unwrap_or(false)
}

/// memo 的 `expired` 键（单一来源：写入与读取都用它）。
pub fn memo_expired(entry: &Value) -> bool {
    entry.get("expired").and_then(Value::as_bool).unwrap_or(false)
}

fn sleeping_on(record: &TaskRecord, signal: &str, key: &str) -> bool {
    signal_keys(record)
        .iter()
        .any(|sk| sk.signal == signal && sk.key == key)
}

/// schema 是不是「接受任意 JSON」：`{}` / `true` / `null` 都算。
fn schema_accepts_anything(schema: &Value) -> bool {
    match schema {
        Value::Null => true,
        Value::Bool(true) => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// 值符不符合 schema。schema 是「接受任意」时恒真；编不过的 schema 当不匹配（投递 `invalid`）。
fn matches_schema(schema: &Value, value: &Value) -> bool {
    if schema_accepts_anything(schema) {
        return true;
    }
    match jsonschema::JSONSchema::compile(schema) {
        Ok(validator) => validator.is_valid(value),
        Err(_) => false,
    }
}

/// 公开给 `read_signal` 的 schema 校验口（与投递同一个校验器）。
pub fn value_matches_schema(token: &SignalToken, value: &Value) -> bool {
    matches_schema(&token.schema, value)
}

// ── 旧版本值的读取与迁移（#160 C，spec §5.7 Reading） ─────────────────────────────

/// `readSignal()` / 按名字解析 signal 的失败（#160 C）。
///
/// 逐字对齐上游「a missing or throwing `migrate`, an invalid result, or a stored version
/// newer than the token's throws」的四种情况 + 同版本不合 schema；另加两个**解析期**的
/// 情况（名字没注册、归属扩展不可达），它们也不许混成 `missing_task` —— 那是「任务记录
/// 不存在」的意思，与 signal 定义无关。
///
/// 错误落在哪由调用方决定（spec：任务 phase fault / `execute()` 的 `tool_error` /
/// `beforeTool` 拒）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalAccessError {
    /// 名字没有注册的定义（上游里就是「token 不存在」）。
    NoDefinition {
        signal: String,
    },
    /// 定义在，但装出它的扩展进程不可达：旧版本的值迁不动（`migrate` 是扩展代码）。
    OwnerUnavailable {
        signal: String,
        extension: String,
    },
    /// 存的版本比 token 新。
    NewerStored {
        signal: String,
        stored: i64,
        token: i64,
    },
    /// 旧版本的值，但定义没带 `migrate`。
    NoMigrator {
        signal: String,
        stored: i64,
        token: i64,
    },
    /// `migrate` 回调抛了。
    MigrationFailed {
        signal: String,
        from: i64,
        message: String,
    },
    /// 迁移结果不合当前版本的 schema。
    MigratedInvalid {
        signal: String,
        from: i64,
    },
    /// 同版本的值不合 schema。
    SchemaMismatch {
        signal: String,
    },
    /// 存的 memo 形状坏（没 `version` 之类）。不是迁移失败，是存储形状错。
    MalformedMemo {
        signal: String,
        detail: String,
    },
}

impl SignalAccessError {
    /// 稳定短码（判据与日志用）：与变体一一对应。
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoDefinition { .. } => "no_definition",
            Self::OwnerUnavailable { .. } => "owner_unavailable",
            Self::NewerStored { .. } => "newer_stored",
            Self::NoMigrator { .. } => "no_migrator",
            Self::MigrationFailed { .. } => "migration_failed",
            Self::MigratedInvalid { .. } => "migrated_invalid",
            Self::SchemaMismatch { .. } => "schema_mismatch",
            Self::MalformedMemo { .. } => "malformed_memo",
        }
    }
}

impl std::fmt::Display for SignalAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDefinition { signal } => {
                write!(f, "no_definition: signal {signal} is not registered")
            }
            Self::OwnerUnavailable { signal, extension } => write!(
                f,
                "owner_unavailable: signal {signal} is owned by extension {extension}, whose process is not reachable"
            ),
            Self::NewerStored { signal, stored, token } => write!(
                f,
                "newer_stored: signal {signal} is stored at version {stored}, newer than token version {token}"
            ),
            Self::NoMigrator { signal, stored, token } => write!(
                f,
                "no_migrator: signal {signal} is stored at version {stored}; token is version {token} and defines no migrator"
            ),
            Self::MigrationFailed { signal, from, message } => {
                write!(f, "migration_failed: signal {signal} migration from version {from} failed: {message}")
            }
            Self::MigratedInvalid { signal, from } => write!(
                f,
                "migrated_invalid: signal {signal} migrated from version {from} does not match the current schema"
            ),
            Self::SchemaMismatch { signal } => {
                write!(f, "schema_mismatch: signal {signal} value does not match its schema")
            }
            Self::MalformedMemo { signal, detail } => {
                write!(f, "malformed_memo: signal {signal} memo is malformed: {detail}")
            }
        }
    }
}

impl std::error::Error for SignalAccessError {}

/// `readSignal()` 的纯判定（spec §5.7 Reading）：读一个 key 已提交的状态，不等。
///
/// - 没东西来 → `None`；`expired` → [`SignalState::Expired`]；
/// - 版本相同：schema 过 → [`SignalState::Value`]，不过 → [`SignalAccessError::SchemaMismatch`]；
/// - 版本更旧（`stored < token`）：定义带 `migrate` 才迁；迁移是**读时行为**，不回写
///   memo（spec：值读到任务结束为止都在；重开 / 重放每次读都按当前 token 版本恢复，
///   不重复投递也不重复唤醒 —— 投递 / 唤醒只看「key 上有没有值」）；
/// - 版本更新（`stored > token`）： [`SignalAccessError::NewerStored`]。
///
/// 存的 memo 形状坏 → [`TaskError::Shape`]。
pub fn read_state(
    record: &TaskRecord,
    token: &SignalToken,
    key: &str,
) -> Result<Option<SignalState>, SignalAccessError> {
    let entry = state::memo(record, &token.memo_name(key)).cloned();
    read_entry(entry, token)
}

/// [`read_state`] 的入口：把 memo 值解出来。定义缺失（名字没注册）由调用方在拿 token
/// 时先拒绝，不足读错误。
fn read_entry(
    entry: Option<Value>,
    token: &SignalToken,
) -> Result<Option<SignalState>, SignalAccessError> {
    let Some(entry) = entry else {
        return Ok(None);
    };
    if entry.get("expired").and_then(Value::as_bool) == Some(true) {
        return Ok(Some(SignalState::Expired));
    }
    let Some(value) = entry.get("value").cloned() else {
        return Ok(None);
    };
    let version = match entry.get("version").and_then(Value::as_i64) {
        Some(version) => version,
        None => {
            return Err(SignalAccessError::MalformedMemo {
                signal: token.name().to_string(),
                detail: format!("no version: {entry}"),
            })
        }
    };
    let check = |value: &Value| {
        if matches_schema(&token.schema, value) {
            Ok(SignalState::Value(value.clone()))
        } else {
            Err(SignalAccessError::SchemaMismatch {
                signal: token.name().to_string(),
            })
        }
    };
    if version == token.version() {
        return check(&value).map(Some);
    }
    if version > token.version() {
        return Err(SignalAccessError::NewerStored {
            signal: token.name().to_string(),
            stored: version,
            token: token.version(),
        });
    }
    // 旧版本：迁移。归属扩展不可达时迁移跑不了 —— 与「定义没带 migrate」分开报，
    // 前者是宿主事实（进程不在），后者是代码事实（没写迁移）。
    if !token.owner_available() {
        if let Some(extension) = token.owner() {
            return Err(SignalAccessError::OwnerUnavailable {
                signal: token.name().to_string(),
                extension: extension.to_string(),
            });
        }
    }
    let Some(migrator) = token.migrate.as_ref() else {
        return Err(SignalAccessError::NoMigrator {
            signal: token.name().to_string(),
            stored: version,
            token: token.version(),
        });
    };
    let migrated = migrator
        .migrate(&value, version)
        .map_err(|message| SignalAccessError::MigrationFailed {
            signal: token.name().to_string(),
            from: version,
            message,
        })?;
    if !matches_schema(&token.schema, &migrated) {
        return Err(SignalAccessError::MigratedInvalid {
            signal: token.name().to_string(),
            from: version,
        });
    }
    Ok(Some(SignalState::Value(migrated)))
}

// ── Signal 注册表（#160 C §5.7：名字 / 版本 / schema / 归属的唯一解析来源） ──────────

/// 一个 signal 的注册定义：`defineSignal` 的四样（migrate 可选）+ 归属它的扩展名。
#[derive(Clone)]
pub struct SignalDefinition {
    pub name: String,
    pub version: i64,
    pub schema: Value,
    pub migrate: Option<Arc<dyn SignalMigrator>>,
    /// 装出这个定义的扩展名（内置 signal 是 `None`，如 `pi.submission-settled`）。
    pub extension: Option<String>,
}

impl SignalDefinition {
    pub fn new(name: impl Into<String>, version: i64, schema: Value) -> Self {
        Self {
            name: name.into(),
            version,
            schema,
            migrate: None,
            extension: None,
        }
    }

    pub fn with_migrator(mut self, migrator: Arc<dyn SignalMigrator>) -> Self {
        self.migrate = Some(migrator);
        self
    }

    pub fn from_extension(mut self, extension: impl Into<String>) -> Self {
        self.extension = Some(extension.into());
        self
    }
}

/// 注册表装载期校验的失败（`StaticSignalRegistry::publish` 抛的）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// 定义本身不合法（名字 / 版本 / schema，复用 [`define_signal`] 的判据）。
    BadDefinition(SignalError),
    /// 同名重复注册（名字是唯一解析键，不允许多义）。
    Duplicate(String),
    /// 归属字段不合法（空名）。
    BadExtension(String),
    /// 这个注册表不可重发（只读实现）。
    ReadOnly,
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadDefinition(error) => write!(f, "invalid signal definition: {error}"),
            Self::Duplicate(name) => write!(f, "signal {name} is already registered"),
            Self::BadExtension(name) => write!(f, "signal owner extension must be a non-empty name: {name:?}"),
            Self::ReadOnly => f.write_str("this signal registry is read-only"),
        }
    }
}

impl std::error::Error for RegistryError {}

/// 按 name 解析 signal 定义（与 `TaskRegistry` 同构）：投递 / 读取用的 token 从这里出。
///
/// **唯一解析来源**：名字 / 版本 / schema / `migrate` / 归属扩展全从这张表来；宿主与
/// 传输层（wire 的 `POST /v1/tasks/:id/signal`）不自己另立一份。
pub trait SignalRegistry: Send + Sync {
    fn resolve(&self, name: &str) -> Option<Arc<SignalDefinition>>;

    /// 装出这个 signal 的扩展名（报告归属；内置是 `None`）。
    fn extension_of(&self, name: &str) -> Option<String> {
        self.resolve(name).and_then(|def| def.extension.clone())
    }

    /// 归属扩展的进程当前可达吗？没有归属（内置 / 直接 `define_signal`）恒 `true`。
    ///
    /// 缺省实现对「有归属」也回 `true`：只读注册表不追踪进程，就不该假装它不可达。
    fn owner_available(&self, _name: &str) -> bool {
        true
    }

    /// 解析成可投递 / 可读的 token。定义缺失（名字没注册）时 `None` —— 上游里这就是
    /// “token 不存在”，调用方不得把它当任务错误（更不是 `missing_task`）。
    fn token(&self, name: &str) -> Option<SignalToken> {
        self.resolve(name)
            .map(|def| SignalToken::from_definition(&def, self.owner_available(name)))
    }

    /// [`token`](Self::token) 的报错版：名字没注册 → [`SignalAccessError::NoDefinition`]。
    fn token_or_error(&self, name: &str) -> Result<SignalToken, SignalAccessError> {
        self.token(name).ok_or_else(|| SignalAccessError::NoDefinition {
            signal: name.to_string(),
        })
    }

    /// 装一批定义（扩展重载的单位是它自己的一束定义）。只读实现回 [`RegistryError::ReadOnly`]。
    fn publish(&self, _definitions: Vec<SignalDefinition>) -> Result<(), RegistryError> {
        Err(RegistryError::ReadOnly)
    }
}

/// 一批固定 / 可重发的 signal 注册表（与 `StaticRegistry` 同构的装载期校验）。
///
/// **装载期校验**（`publish` 一进来就做，不合法整批拒、什么都不发布）：
/// 名字 / 版本 / schema 走 [`define_signal`] 的判据；同名只许一份；归属名非空。
pub struct StaticSignalRegistry {
    definitions: std::sync::Mutex<std::collections::BTreeMap<String, Arc<SignalDefinition>>>,
    /// 进程当前不可达的扩展名（扩展进程外置的宿主事实，不是定义的一部分）。
    unavailable: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl StaticSignalRegistry {
    /// 空注册表（宿主还没装任何 signal 定义）。
    pub fn empty() -> Self {
        Self {
            definitions: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            unavailable: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }
    }

    pub fn new(
        definitions: impl IntoIterator<Item = SignalDefinition>,
    ) -> Result<Self, RegistryError> {
        let registry = Self::empty();
        registry.publish(definitions)?;
        Ok(registry)
    }

    /// 记「这个扩展的进程现在（不）可达」。扩展 worker 起落时由宿主调用；与定义发布分开，
    /// 因为**进程生死不是定义变化**（重装同名扩展不改定义身份，见 `DefinitionIdentity`）。
    pub fn set_extension_available(&self, extension: &str, available: bool) {
        let mut unavailable = self.unavailable.lock().expect("signal registry poisoned");
        if available {
            unavailable.remove(extension);
        } else {
            unavailable.insert(extension.to_string());
        }
    }

    /// 当前记着的不可达扩展名（诊断 / 判据）。
    pub fn unavailable_extensions(&self) -> Vec<String> {
        self.unavailable
            .lock()
            .expect("signal registry poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// 装一批定义：逐个校验，同名重复即拒（整批不落地）。
    pub fn publish(
        &self,
        definitions: impl IntoIterator<Item = SignalDefinition>,
    ) -> Result<(), RegistryError> {
        let definitions: Vec<SignalDefinition> = definitions.into_iter().collect();
        let mut staged: std::collections::BTreeMap<String, Arc<SignalDefinition>> =
            std::collections::BTreeMap::new();
        for definition in definitions {
            if let Some(extension) = &definition.extension {
                if extension.is_empty() {
                    return Err(RegistryError::BadExtension(definition.name.clone()));
                }
            }
            // define_signal 的三样判据：名字 / 版本 / schema。
            define_signal(definition.name.clone(), definition.version, definition.schema.clone())
                .map_err(RegistryError::BadDefinition)?;
            if staged.contains_key(&definition.name) {
                return Err(RegistryError::Duplicate(definition.name.clone()));
            }
            staged.insert(definition.name.clone(), Arc::new(definition));
        }
        let mut live = self.definitions.lock().expect("signal registry poisoned");
        // 同名重发 = 替换（扩展重载的单位是它自己的一束定义）。
        for (name, definition) in staged {
            live.insert(name, definition);
        }
        Ok(())
    }
}

impl SignalRegistry for StaticSignalRegistry {
    fn resolve(&self, name: &str) -> Option<Arc<SignalDefinition>> {
        self.definitions
            .lock()
            .expect("signal registry poisoned")
            .get(name)
            .cloned()
    }

    fn owner_available(&self, name: &str) -> bool {
        let extension = self.extension_of(name);
        let Some(extension) = extension else {
            return true;
        };
        !self
            .unavailable
            .lock()
            .expect("signal registry poisoned")
            .contains(&extension)
    }

    fn publish(&self, definitions: Vec<SignalDefinition>) -> Result<(), RegistryError> {
        StaticSignalRegistry::publish(self, definitions)
    }
}
