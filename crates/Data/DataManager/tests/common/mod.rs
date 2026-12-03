//! 判据辅助：造一份最小 durable 库（真 sqlite，schema 与本库一致），再插入真 entry/task。
//! 测试从 entry JSON 自己手算期望值，不靠 stats 端点自证。

use std::path::PathBuf;

use pi_durable::{Storage, StorageWrite};
use serde_json::{json, Value};

pub struct Db {
    pub path: PathBuf,
}

/// `documents.kind` 列存 JSON 字符串（索引列一律 `JSON.stringify`）。
const KIND: &str = "\"pi.usage\"";

impl Db {
    /// 新空库：`Storage::open` 跑本库迁移（durable_schema v2）。
    pub fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "data-data-manager62-{tag}-{}-{:?}.sqlite",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
        let mut storage = Storage::open(&path).unwrap();
        storage.close().unwrap();
        Self { path }
    }

    /// 在会话的 `pi.usage` 文档里记一笔模型花费，落在 `seq` 这个提交上（#152 / D3）。
    ///
    /// 真运行时花费与产生它的 entry 同一个 commit（spec §8.6）；这里也一样：调用方传
    /// entry 的 `commit_seq`。累加用内核的真账本原语 `changed_value` —— fixture 与运行时
    /// 共用同一份算术，不是测试自己再写一遍。
    pub fn usage_revision(&self, conversation: i64, seq: i64, model_key: &str, usage: Value) {
        self.usage_contribution(
            conversation,
            seq,
            pi_durable::UsageContribution::model(model_key, usage),
        );
    }

    /// 同上，但是工具结果 / 嵌套调用自报的花费（按工具名进 `tools` 桶）。
    pub fn tool_usage_revision(&self, conversation: i64, seq: i64, tool_name: &str, usage: Value) {
        self.usage_contribution(
            conversation,
            seq,
            pi_durable::UsageContribution::tool(tool_name, usage),
        );
    }

    fn usage_contribution(
        &self,
        conversation: i64,
        seq: i64,
        contribution: pi_durable::UsageContribution,
    ) {
        use pi_durable::usage_ledger::changed_value;
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        let document_id = self.usage_document_id(&conn, conversation, seq);
        let previous: Option<Value> = conn
            .query_row(
                "SELECT content FROM document_revisions WHERE document_id = ?1 \
                 ORDER BY seq DESC LIMIT 1",
                [document_id],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .map(|text| serde_json::from_str(&text).unwrap());
        let value = changed_value(previous.as_ref(), &[contribution]);
        conn.execute(
            "INSERT INTO document_revisions (document_id, seq, kind, version, content) \
             VALUES (?1, ?2, 'base', 1, ?3)",
            rusqlite::params![document_id, seq, value.to_string()],
        )
        .unwrap();
    }

    /// 会话的 `pi.usage` 文档行（没有就造一份：`history: rewindable` / `fork: initial`）。
    ///
    /// fixture 的文档 id 用固定高位段：测试里 entry id 是手写的（1..190），不走同一个
    /// 分配器，也不必为此动 `durable_metadata`。
    fn usage_document_id(&self, conn: &rusqlite::Connection, conversation: i64, seq: i64) -> i64 {
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM documents WHERE kind = ?2 \
                 AND scope_kind = 'conversation' AND owner_id = ?1",
                rusqlite::params![conversation, KIND],
                |row| row.get(0),
            )
            .ok();
        if let Some(id) = existing {
            return id;
        }
        let id = 7_000_000 + conversation;
        let record = json!({
            "id": id,
            "kind": "pi.usage",
            "scope": { "kind": "conversation", "conversationId": conversation },
            "history": "rewindable",
            "fork": "initial",
            "createdAt": seq,
        });
        conn.execute(
            "INSERT INTO documents \
             (id, kind, family, key_value, scope_kind, owner_id, created_at, retired_at, record) \
             VALUES (?1, ?2, 0, '\"\"', 'conversation', ?3, ?4, NULL, ?5)",
            rusqlite::params![id, KIND, conversation, seq, record.to_string()],
        )
        .unwrap();
        id
    }

    /// 插一条 assistant entry：跟真实 entry JSON 同形（kind/model[]/usage/cost），
    /// 并在同一个 `commit_seq` 上记一笔 `pi.usage` —— 花费的真相在文档域（#152）。
    pub fn assistant(
        &self,
        id: i64,
        conversation: i64,
        at_ms: i64,
        provider: &str,
        model_id: &str,
        tokens: i64,
        cost: i64,
        error: bool,
    ) {
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        let record = json!({
            "id": id,
            "conversationId": conversation,
            "kind": "pi.assistant",
            "model": [{
                "role": "assistant",
                "provider": provider,
                "modelId": model_id,
                "timestamp": at_ms,
                "stopReason": if error { "error" } else { "stop" },
                "usage": {
                    "totalTokens": tokens,
                    "cost": { "total": cost },
                },
            }],
        });
        let next_seq: i64 = conn.query_row(
            "SELECT next_seq FROM durable_metadata WHERE singleton = 1",
            [],
            |row| row.get(0),
        ).unwrap();
        conn.execute(
            "INSERT INTO record_ids (id, record_type) VALUES (?1, 'entry')",
            [id],
        ).unwrap();
        conn.execute(
            "INSERT INTO entries (id, conversation_id, head, commit_seq, record) VALUES (?1, ?2, NULL, ?3, ?4)",
            rusqlite::params![id, conversation, next_seq, record.to_string()],
        ).unwrap();
        conn.execute(
            "UPDATE durable_metadata SET next_seq = ?1, next_id = ?2 WHERE singleton = 1",
            rusqlite::params![next_seq + 1, (id + 1).to_string()],
        ).unwrap();
        drop(conn);
        self.usage_revision(
            conversation,
            next_seq,
            &format!("{provider}/{model_id}"),
            json!({
                "totalTokens": tokens,
                "cost": { "total": cost },
            }),
        );
    }

    /// 插一条 tool-result entry，并在同一个提交上把工具自报的 usage 记进 `pi.usage.tools`
    /// （spec §8.4 / §8.6：工具结果与它的花费同一个 commit）。
    pub fn tool_result(
        &self,
        id: i64,
        conversation: i64,
        at_ms: i64,
        tool_name: &str,
        tokens: i64,
        cost: f64,
    ) {
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        let record = json!({
            "id": id,
            "conversationId": conversation,
            "kind": "pi.tool-result",
            "model": [{
                "role": "toolResult",
                "toolName": tool_name,
                "timestamp": at_ms,
                "content": [{ "type": "text", "text": "result" }],
                "usage": { "totalTokens": tokens, "cost": { "total": cost } },
            }],
        });
        let next_seq: i64 = conn.query_row(
            "SELECT next_seq FROM durable_metadata WHERE singleton = 1",
            [],
            |row| row.get(0),
        ).unwrap();
        conn.execute(
            "INSERT INTO record_ids (id, record_type) VALUES (?1, 'entry')",
            [id],
        ).unwrap();
        conn.execute(
            "INSERT INTO entries (id, conversation_id, head, commit_seq, record) VALUES (?1, ?2, NULL, ?3, ?4)",
            rusqlite::params![id, conversation, next_seq, record.to_string()],
        ).unwrap();
        conn.execute(
            "UPDATE durable_metadata SET next_seq = ?1, next_id = ?2 WHERE singleton = 1",
            rusqlite::params![next_seq + 1, (id + 1).to_string()],
        ).unwrap();
        drop(conn);
        self.tool_usage_revision(
            conversation,
            next_seq,
            tool_name,
            json!({
                "totalTokens": tokens,
                "cost": { "total": cost },
            }),
        );
    }

    /// 插一条会话行（`/v1/stats/conversations` 按它一行一条）。
    pub fn conversation(&self, id: i64, owner_conversation: Option<i64>) {
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        conn.execute(
            "INSERT INTO conversations (id, owner_conversation_id, owner_task_id, record) \
             VALUES (?1, ?2, NULL, ?3)",
            rusqlite::params![id, owner_conversation, json!({ "id": id }).to_string()],
        )
        .unwrap();
    }

    /// 插一条 task，status 是六态之一。
    pub fn task(&self, id: i64, conversation: i64, status: &str) {
        let conn = rusqlite::Connection::open(&self.path).unwrap();
        let record: Value = json!({
            "id": id, "conversationId": conversation, "kind": "pi.agent", "status": status,
        });
        conn.execute(
            "INSERT INTO tasks (id, conversation_id, kind, status, abort_requested, background, record) VALUES (?1, ?2, '\"pi.agent\"', ?3, 0, 0, ?4)",
            rusqlite::params![id, conversation, status, record.to_string()],
        ).unwrap();
        drop(conn);
    }

    /// `/v1/sessions/:id/entries` 同形投影：客户端从它逐条手算 totals。
    pub fn entries_projection(&self) -> Vec<Value> {
        let conn = rusqlite::Connection::open_with_flags(
            &self.path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ).unwrap();
        let mut stmt = conn.prepare("SELECT id, record FROM entries ORDER BY id").unwrap();
        let rows = stmt.query_map([], |row| {
            let text: String = row.get(1)?;
            Ok(serde_json::from_str::<Value>(&text).unwrap())
        }).unwrap();
        rows.map(Result::unwrap).collect()
    }
}

/// 测试自己从 entries 手算：只认有 timestamp 的 pi.assistant（与 wire.md 同规矩）。
pub fn hand_totals(entries: &[Value]) -> (i64, i64, i64, i64) {
    let mut tokens = 0;
    let mut cost = 0;
    let mut requests = 0;
    let mut errors = 0;
    for entry in entries {
        if entry["kind"] != json!("pi.assistant") { continue; }
        let Some(usage) = entry["model"][0].get("usage") else { continue };
        if entry["model"][0].get("timestamp").and_then(Value::as_i64).unwrap_or(0) == 0 { continue; }
        tokens += usage["totalTokens"].as_i64().unwrap_or(0);
        cost += usage["cost"]["total"].as_i64().unwrap_or(0);
        requests += 1;
        if entry["model"][0]["stopReason"] == json!("error") { errors += 1; }
    }
    (tokens, cost, requests, errors)
}

/// 保留 StorageWrite 的导入，方便将来扩展 fixture。
#[allow(dead_code)]
fn _assert_storage_write_type(_: Option<StorageWrite>) {}
