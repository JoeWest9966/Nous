//! #161 2a：Code Mode 的持久化文档（票 §5 的 run + journal；store 是阶段 3 功能面，
//! 2a 不建 —— 脚本没有 `store` sync 函数，没有写者就不建空文档假装语义在）。
//!
//! 两类都是**任务作用域**文档（scope = 发起 codemode 的那个 `pi.tool` 任务）：
//!
//! - `pi.codemode.run`（key `run`）：原脚本、确定性参数（startedAt/seed）、deadline、
//!   启动时工具面快照、最新 snapshot（base64 + 字节数 + SHA-256）、缓冲 output、
//!   open-call→nested 映射（durable 身份的**唯一**来源）、最终 outcome（只写一次 ——
//!   与 codemode 工具结果同一次提交，票 §6.3）。
//! - `pi.codemode.journal`（key `journal`）：按提交窗口追加 —— 实际交付顺序（settle
//!   了谁）、该窗口的 deliveries（供 djs 升级拒快照后从头重放，票 §7.2）、虚拟时钟
//!   （fuelUsed）、缓冲 output。嵌套工具结果的**权威内容**仍是 `NestedCallDoc`，
//!   journal 只存关联与交付信息（票 §5：不搞两份会漂移的结果真相）。

use pi_durable::{DocumentContent, Id, StorageWrite};
use serde_json::{json, Value};

/// run 文档的 kind（任务作用域，key [`RUN_KEY`]）。
pub const RUN_KIND: &str = "pi.codemode.run";
/// journal 文档的 kind（任务作用域，key [`JOURNAL_KEY`]）。
pub const JOURNAL_KIND: &str = "pi.codemode.journal";
pub const RUN_KEY: &str = "run";
pub const JOURNAL_KEY: &str = "journal";

/// 一个 open call 在 run 文档上的映射项：VM call id → 嵌套 `pi.tool` 任务。
///
/// `vm` 是 djs 的宿主调用序号（sync 调用如 `text` 也占号，不假设连续 —— 阶段 1 实测）；
/// `key` 是 `c<vm>`，嵌套身份 `<codemodeCallId>/c<vm>`。**不得**用 pid / 进程内计数 /
/// 数组下标 / 到达顺序当 durable identity（票 §6）。
#[derive(Clone, Debug, PartialEq)]
pub struct OpenCall {
    pub vm: i64,
    /// VM 里的函数名（`tools.read`）。
    pub fn_name: String,
    /// VM 侧实参数组（原样保存，供 divergence 比对）。
    pub args: Value,
    /// 嵌套调用 key（`c<vm>`）。
    pub key: String,
    /// 嵌套 `pi.tool` 任务的 id。
    pub task: Id,
}

/// 已提交的 run 文档（解析面）。`raw` 是文档的原始 value（终态改写用它，保留未知字段）。
#[derive(Clone, Debug)]
pub struct RunDoc {
    pub id: Id,
    /// 文档内容版本（构造 `DocumentChange` 用）。
    pub version: i64,
    pub raw: Value,
    pub code: String,
    pub started_at: Value,
    pub seed: Value,
    /// 持久化 deadline（epoch ms，注入钟；重启不让超时无限延长，票 §7.5）。
    pub deadline: i64,
    /// 启动时工具面快照（重放看到同一工具面，票 §5）。
    pub tool_face: Vec<String>,
    pub snapshot: Option<SnapshotRef>,
    /// 缓冲 output（text/console；随提交窗口走，票 §6.2）。
    pub output: Vec<Value>,
    pub open_calls: Vec<OpenCall>,
    /// 最终 outcome（`null` = 还没终态；只写一次）。
    pub outcome: Value,
}

/// run 文档里的最新 snapshot 引用。
#[derive(Clone, Debug)]
pub struct SnapshotRef {
    pub payload_b64: String,
    pub bytes: i64,
    pub sha256: String,
    pub fuel_used: i64,
}

/// 已提交的 journal 文档（解析面）。
#[derive(Clone, Debug)]
pub struct JournalDoc {
    pub id: Id,
    pub version: i64,
    /// 按提交窗口追加的台账。
    pub windows: Vec<Value>,
}

fn task_scope_record(id: Id, kind: &str, key: &str, task: Id) -> Value {
    json!({
        "id": id,
        "kind": kind,
        "key": key,
        "scope": { "kind": "task", "taskId": task },
    })
}

/// run 文档的 value（`outcome` 为 `null` 的在跑形态；终态由 [`run_outcome_change`] 改写）。
#[allow(clippy::too_many_arguments)]
pub fn run_value(
    code: &str,
    started_at: &Value,
    seed: &Value,
    deadline: i64,
    tool_face: &[String],
    snapshot: Option<&SnapshotRef>,
    output: &[Value],
    open_calls: &[OpenCall],
    outcome: &Value,
) -> Value {
    json!({
        "version": 1,
        "semantics": { "codemode": 1, "djs": "0.3.1", "protocol": 1 },
        "code": code,
        "startedAt": started_at,
        "seed": seed,
        "deadline": deadline,
        "toolFace": tool_face,
        "snapshot": snapshot.map(|s| json!({
            "payloadB64": s.payload_b64,
            "bytes": s.bytes,
            "sha256": s.sha256,
            "fuelUsed": s.fuel_used,
        })),
        "output": output,
        "openCalls": open_calls.iter().map(|c| json!({
            "vm": c.vm,
            "fn": c.fn_name,
            "args": c.args,
            "key": c.key,
            "task": c.task,
        })).collect::<Vec<_>>(),
        "outcome": outcome,
    })
}

/// 新建 run 文档的写。
pub fn run_create(id: Id, task: Id, value: Value) -> StorageWrite {
    StorageWrite::DocumentCreate {
        id,
        record: task_scope_record(id, RUN_KIND, RUN_KEY, task),
        content: DocumentContent::Base { version: 1, value },
    }
}

/// 改写 run 文档（`version + 1`，乐观并发：读到的那份必须是当前的）。
pub fn run_change(id: Id, version: i64, value: Value) -> StorageWrite {
    StorageWrite::DocumentChange {
        id,
        content: DocumentContent::Base {
            version: version + 1,
            value,
        },
    }
}

/// 新建 journal 文档的写。
pub fn journal_create(id: Id, task: Id, windows: Vec<Value>) -> StorageWrite {
    StorageWrite::DocumentCreate {
        id,
        record: task_scope_record(id, JOURNAL_KIND, JOURNAL_KEY, task),
        content: DocumentContent::Base {
            version: 1,
            value: json!({ "version": 1, "windows": windows }),
        },
    }
}

/// 追加 journal 窗口（`version + 1`）。
pub fn journal_change(id: Id, version: i64, windows: Vec<Value>) -> StorageWrite {
    StorageWrite::DocumentChange {
        id,
        content: DocumentContent::Base {
            version: version + 1,
            value: json!({ "version": 1, "windows": windows }),
        },
    }
}

/// 一个提交窗口的 journal 台账项。
pub fn journal_window(
    seq: i64,
    settled: &[Value],
    deliveries: &[Value],
    fuel_used: i64,
    output: &[Value],
) -> Value {
    json!({
        "seq": seq,
        // 实际交付顺序（本窗口 settle 了谁、成败）—— Rust 侧按 VM call id 升序交付，
        // 位置不依赖 nested 完成顺序（阶段 1 promise-all 判据：djs 位置与 settle 顺序无关）。
        "settled": settled,
        // 本窗口的 deliveries（takeDeliveries）：djs 升级拒快照后从头重放的原料（票 §7.2）。
        "deliveries": deliveries,
        "fuelUsed": fuel_used,
        "output": output,
    })
}

/// 解析已提交的 run 文档。
pub fn parse_run(doc: &pi_durable::StoredDocument) -> Result<RunDoc, String> {
    let value = &doc.value;
    let bad = |what: &str| format!("pi.codemode.run 文档缺 {what}: {value}");
    Ok(RunDoc {
        id: doc
            .record
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| bad("id"))?,
        version: doc.version,
        raw: doc.value.clone(),
        code: value
            .get("code")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("code"))?
            .to_string(),
        started_at: value.get("startedAt").cloned().unwrap_or(Value::Null),
        seed: value.get("seed").cloned().unwrap_or(Value::Null),
        deadline: value
            .get("deadline")
            .and_then(Value::as_i64)
            .ok_or_else(|| bad("deadline"))?,
        tool_face: value
            .get("toolFace")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        snapshot: value.get("snapshot").and_then(|s| {
            if s.is_null() {
                return None;
            }
            Some(SnapshotRef {
                payload_b64: s
                    .get("payloadB64")
                    .and_then(Value::as_str)?
                    .to_string(),
                bytes: s.get("bytes").and_then(Value::as_i64)?,
                sha256: s.get("sha256").and_then(Value::as_str)?.to_string(),
                fuel_used: s.get("fuelUsed").and_then(Value::as_i64).unwrap_or(0),
            })
        }),
        output: value
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        open_calls: value
            .get("openCalls")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|c| {
                        Ok(OpenCall {
                            vm: c
                                .get("vm")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| bad("openCalls[].vm"))?,
                            fn_name: c
                                .get("fn")
                                .and_then(Value::as_str)
                                .ok_or_else(|| bad("openCalls[].fn"))?
                                .to_string(),
                            args: c.get("args").cloned().unwrap_or(Value::Null),
                            key: c
                                .get("key")
                                .and_then(Value::as_str)
                                .ok_or_else(|| bad("openCalls[].key"))?
                                .to_string(),
                            task: c
                                .get("task")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| bad("openCalls[].task"))?,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
            })
            .transpose()?
            .unwrap_or_default(),
        outcome: value.get("outcome").cloned().unwrap_or(Value::Null),
    })
}

/// 解析已提交的 journal 文档。
pub fn parse_journal(doc: &pi_durable::StoredDocument) -> Result<JournalDoc, String> {
    Ok(JournalDoc {
        id: doc
            .record
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("pi.codemode.journal 文档缺 id: {}", doc.record))?,
        version: doc.version,
        windows: doc
            .value
            .get("windows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    })
}

/// journal 全量 deliveries（按窗口 seq 顺序拼接）：djs 升级拒快照后从头重放的原料。
pub fn all_deliveries(journal: &JournalDoc) -> Vec<Value> {
    let mut windows = journal.windows.clone();
    windows.sort_by_key(|w| w.get("seq").and_then(Value::as_i64).unwrap_or(0));
    windows
        .iter()
        .filter_map(|w| w.get("deliveries").and_then(Value::as_array))
        .flatten()
        .cloned()
        .collect()
}
