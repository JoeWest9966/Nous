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
//! - `pi.codemode.store`（conversation scope，key 无）：`history:"rewindable"`、
//!   `fork:"asOf"`。2a 是**占位**：启动时读它并把 `values` 快照进 run 文档；脚本的
//!   `store`/`load` sync 函数与 rewind/fork 行为归阶段 3（见 [`apply_store_writes`]
//!   的 TODO 与 `docs/decisions.md`）。

use pi_durable::{DocumentContent, Id, StorageWrite};
use serde_json::{json, Value};

/// run 文档的 kind（任务作用域，key [`RUN_KEY`]）。
pub const RUN_KIND: &str = "pi.codemode.run";
/// journal 文档的 kind（任务作用域，key [`JOURNAL_KEY`]）。
pub const JOURNAL_KIND: &str = "pi.codemode.journal";
pub const RUN_KEY: &str = "run";
pub const JOURNAL_KEY: &str = "journal";
/// store 文档的 kind（conversation scope；阶段 3 的脚本 store/load 面共用它）。
pub const STORE_KIND: &str = "pi.codemode.store";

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
    /// 启动时工具面快照（重放看到同一工具面，票 §5）。阶段 4 起是结构化对象
    /// （`face::entries` 的形状）；旧文档里的字符串由 `face::from_persisted` 升级。
    pub face: crate::codemode::face::FaceSnapshot,
    pub snapshot: Option<SnapshotRef>,
    /// 缓冲 output（text/console；随提交窗口走，票 §6.2）。
    pub output: Vec<Value>,
    pub open_calls: Vec<OpenCall>,
    /// 启动时 `pi.codemode.store` 的 values 快照（票 §5：start.store；阶段 3 的
    /// `load()` 看这一份，保证重跑看到同一 store）。
    pub store: Value,
    /// 尚未提交到 store 的缓冲写入（`{set:{}, delete:[]}`）；随每个提交窗口持久化，
    /// 只有**成功的终态**才应用（失败执行无写入，票 §5）。
    pub store_writes: Value,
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
    face: &crate::codemode::face::FaceSnapshot,
    snapshot: Option<&SnapshotRef>,
    output: &[Value],
    open_calls: &[OpenCall],
    store: &Value,
    store_writes: &Value,
    outcome: &Value,
) -> Value {
    json!({
        "version": 1,
        "semantics": { "codemode": 1, "djs": "0.3.1", "protocol": 1 },
        "code": code,
        "startedAt": started_at,
        "seed": seed,
        "deadline": deadline,
        // 启动面快照：结构化工具面 + namespace + 声明预算 + 能力位（票 §5）。
        "toolFace": face.tools,
        "namespaces": face.namespaces,
        "declarations": face.declarations,
        "capabilities": face.capabilities,
        "snapshot": snapshot.map(|s| json!({
            "payloadB64": s.payload_b64,
            "bytes": s.bytes,
            "sha256": s.sha256,
            "fuelUsed": s.fuel_used,
        })),
        "output": output,
        "store": store,
        "storeWrites": store_writes,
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

/// 新建 `pi.codemode.store` 文档的写（conversation scope；初始 `values: {}`）。
pub fn store_create(id: Id, conversation: Id) -> StorageWrite {
    store_create_with(id, conversation, &json!({}))
}

/// 新建 store 文档并带一份 values（只有「首次 store 写入发生在本次 run」才会用到）。
pub fn store_create_with(id: Id, conversation: Id, values: &Value) -> StorageWrite {
    StorageWrite::DocumentCreate {
        id,
        record: json!({
            "id": id,
            "kind": STORE_KIND,
            "scope": { "kind": "conversation", "conversationId": conversation },
            "history": "rewindable",
            "fork": "asOf",
        }),
        content: DocumentContent::Base {
            version: 1,
            value: json!({ "version": 1, "values": values }),
        },
    }
}

/// 空的 store 写入缓冲（`set` / `delete` 都有，避免两种缺省形状）。
pub fn empty_store_writes() -> Value {
    json!({ "set": {}, "delete": [] })
}

/// 把一次成功脚本的 store 写入应用到 values 上（票 §5：delete 先、set 后，逐 key）。
///
/// #161 阶段 3：脚本面的 `store()`/`load()` 已由宿主提供（`prototype/codemode/host/store.mjs`，
/// 判据 `tests/store.mjs`），这里只负责**提交**：成功终态与结果同批应用，失败不写。
/// 仍未做完（durable 侧）：rewind / fork-asOf 的存储层可见性判据（文档已声明
/// `history:"rewindable"` / `fork:"asOf"`，但跨 fork 的读值矩阵还没测）。
pub fn apply_store_writes(values: &Value, writes: &Value) -> Result<Value, String> {
    let mut values = values
        .as_object()
        .cloned()
        .ok_or_else(|| format!("pi.codemode.store values 不是对象: {values}"))?;
    if let Some(deleted) = writes.get("delete").and_then(Value::as_array) {
        for key in deleted {
            let key = key
                .as_str()
                .ok_or_else(|| format!("pi.codemode.store delete 里有非字符串: {key}"))?;
            values.remove(key);
        }
    }
    if let Some(set) = writes.get("set") {
        let set = set
            .as_object()
            .ok_or_else(|| format!("pi.codemode.store set 不是对象: {set}"))?;
        for (key, value) in set {
            values.insert(key.clone(), value.clone());
        }
    }
    Ok(Value::Object(values))
}

/// 这批 store 写入是否为空（空 = 不碰 store 文档）。
pub fn store_writes_empty(writes: &Value) -> bool {
    let no_set = writes
        .get("set")
        .and_then(Value::as_object)
        .is_none_or(serde_json::Map::is_empty);
    let no_delete = writes
        .get("delete")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    no_set && no_delete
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
        face: crate::codemode::face::FaceSnapshot::from_run(value),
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
        store: value.get("store").cloned().unwrap_or_else(|| json!({})),
        store_writes: value
            .get("storeWrites")
            .cloned()
            .unwrap_or_else(empty_store_writes),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c161_store_writes_delete_before_set_and_keep_other_keys() {
        let values = json!({ "keep": 1, "drop": 2 });
        let writes = json!({ "delete": ["drop"], "set": { "keep": 3, "new": { "n": 4 } } });
        assert_eq!(
            apply_store_writes(&values, &writes).unwrap(),
            json!({ "keep": 3, "new": { "n": 4 } })
        );
    }

    #[test]
    fn c161_empty_store_writes_do_not_touch_the_document() {
        assert!(store_writes_empty(&empty_store_writes()));
        assert!(store_writes_empty(&json!({})));
        assert!(!store_writes_empty(&json!({ "set": { "k": null } })));
        assert!(!store_writes_empty(&json!({ "delete": ["k"] })));
    }

    #[test]
    fn c161_store_writes_reject_malformed_shapes() {
        assert!(apply_store_writes(&json!({}), &json!({ "set": [] })).is_err());
        assert!(apply_store_writes(&json!({}), &json!({ "delete": [1] })).is_err());
        assert!(apply_store_writes(&json!([]), &json!({})).is_err());
    }
}
