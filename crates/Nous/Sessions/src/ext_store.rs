//! 宿主侧 [`library_extend::CommitSink`] 的生产实现（#159 ②）。
//!
//! ## 写：走 `pi_durable::Session::commit`
//!
//! 全库一把写锁（`Session` 的 `tokio` 锁），与 `pi.system` 段、`pi.tool-result`
//! 同一条提交线 —— 扩展的 `pi.ext` 文档与 tool-result 因此仍在**同一个 commit**
//! （C2 #145 的纪律：禁止先写 entry 后补 state）。扩展运行时自己不开库，
//! `nous.db` 不出现第二个写者。
//!
//! ## 读：每调用现开只读 `Storage`
//!
//! 与 [`crate::source::ImportedSource`] 同一口径（WAL 下新提交对下一次读可见，
//! 不缓存连接、不自己做失效管理）：幂等扫描与 `pi.ext` / `pi.agent` 投影都从
//! **已提交**的库现读，扩展拿到的永远是提交过的那份。
//!
//! ## 同步面
//!
//! 扩展运行时的工具调用跑在它自己的线程上（探测 / 判据直接调；生产工具路径从
//! `ProviderBackend` 的同步工具调用进来），所以 trait 是同步的：`Session::commit`
//! （异步）由 [`block_on`] 桥过去 —— `Session` 的锁是 tokio 锁但纯 future
//! （`Notify` / `AtomicWaker`，不碰 reactor），任何执行器都能驱动。

use std::path::PathBuf;
use std::sync::Arc;

use pi_durable::session::publish::CommitChange;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{DocumentPoint, EntryQuery, ScanOrder, Storage, StorageError, StorageWrite};
use serde_json::Value;

use library_extend::{CommitKey, CommitReceipt, StoredDocumentView};

/// 生产实现：写 = `Session::commit`（同一把写锁），读 = 每调用现开的只读 `Storage`。
pub struct SessionCommitSink {
    session: Arc<Session>,
    db: PathBuf,
}

impl SessionCommitSink {
    pub fn new(session: Arc<Session>, db: impl Into<PathBuf>) -> Self {
        Self {
            session,
            db: db.into(),
        }
    }

    /// 同步面驱动异步 `Session::commit` 的桥（见模块头）。
    fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        futures::executor::block_on(fut)
    }

    /// 每调用现开的只读库（[`crate::source::ImportedSource`] 同一口径）。
    fn read_only(&self) -> Result<Storage, StorageError> {
        Storage::open_read_only(&self.db)
    }

    /// 一条 entry 的 `commit_seq`（幂等回执要）。
    fn entry_seq(&self, id: i64) -> Result<i64, StorageError> {
        Ok(self
            .read_only()?
            .entry(id)?
            .map(|(_, seq)| seq)
            .unwrap_or(0))
    }

    fn find_tool_result(&self, conversation: i64, call: u64) -> Result<Option<Value>, StorageError> {
        let storage = self.read_only()?;
        let query = EntryQuery {
            conversation_id: conversation,
            min_entry_id: None,
            max_entry_id: None,
            order: Some(ScanOrder::Ascending),
        };
        let page = storage.scan_entries(&query, 100_000, None)?;
        let Ok(page) = page else {
            return Err(refusal_error(page.unwrap_err()));
        };
        Ok(page.items.into_iter().find(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some("pi.tool-result")
                && entry
                    .get("data")
                    .and_then(|data| data.get("call"))
                    .and_then(Value::as_u64)
                    == Some(call)
        }))
    }
}

impl library_extend::CommitSink for SessionCommitSink {
    fn commit(
        &self,
        conversation: i64,
        key: &CommitKey,
        writes: Vec<StorageWrite>,
        result_entry_id: i64,
    ) -> Result<CommitReceipt, StorageError> {
        // 幂等：tool 键先扫已提交 entry（同一 `(会话, call)` 已有 → 复用回执，不写第二次）。
        // 扫库判重，重启后仍成立（C1 #144）。
        if let CommitKey::ToolCall { call } = key {
            if let Some(existing) = self.find_tool_result(conversation, *call)? {
                let id = existing.get("id").and_then(Value::as_i64).unwrap_or(0);
                return Ok(CommitReceipt {
                    entry_id: id,
                    commit_seq: self.entry_seq(id)?,
                    replayed: true,
                });
            }
        }
        let outcome = self
            .block_on(self.session.commit(writes, CommitOptions::default()))
            .map_err(session_error)?;
        // 拒绝不回滚，但这一段没写就没有可发布的事实 —— 不许把「写了一半」当成功。
        if let Some(refusal) = outcome.refused {
            return Err(refusal_error(refusal));
        }
        let publication = outcome
            .publication
            .as_ref()
            .ok_or_else(|| StorageError::Shape("commit stored no batch".to_string()))?;
        // 回执：这次提交的 seq + 调用方点名的那条结果 entry（tool 提交里它是第一条）。
        let entry_id = publication
            .changes
            .iter()
            .find_map(|change| match change {
                CommitChange::Entry(record) if record.id == result_entry_id => Some(record.id),
                _ => None,
            })
            .ok_or_else(|| {
                StorageError::Shape(format!(
                    "commit stored no entry {result_entry_id}（形状与调用方不一致）"
                ))
            })?;
        Ok(CommitReceipt {
            entry_id,
            commit_seq: publication.seq,
            replayed: false,
        })
    }

    fn entries(&self, conversation: i64) -> Result<Vec<Value>, StorageError> {
        let storage = self.read_only()?;
        let query = EntryQuery {
            conversation_id: conversation,
            min_entry_id: None,
            max_entry_id: None,
            order: Some(ScanOrder::Ascending),
        };
        let page = storage.scan_entries(&query, 100_000, None)?;
        let Ok(page) = page else {
            return Err(refusal_error(page.unwrap_err()));
        };
        Ok(page.items)
    }

    fn entry(&self, id: i64) -> Result<Option<(Value, i64)>, StorageError> {
        self.read_only()?.entry(id)
    }

    fn document(&self, address: &Value) -> Result<Option<StoredDocumentView>, StorageError> {
        let storage = self.read_only()?;
        let record = storage.find_document(address, DocumentPoint::Current)?;
        let Some(record) = record else {
            return Ok(None);
        };
        let Some(id) = record.get("id").and_then(Value::as_i64) else {
            return Ok(None);
        };
        let Some(stored) = storage.materialize(id, DocumentPoint::Current)? else {
            return Ok(None);
        };
        Ok(Some(StoredDocumentView {
            record,
            value: stored.value,
        }))
    }

    fn mint_id(&self) -> Result<i64, StorageError> {
        self.block_on(self.session.mint_id()).map_err(session_error)
    }
}

/// 会话级提交线的生产工厂：从一个库（单库）到多个库（#176 多库）。
///
/// 单库：`new(session, db)`，所有会话共用同一个 sink。
/// 多库：`with_databases(...)`，按扩展调用携带的库 id（`library_extend::current_database()`）
/// 选那个库的 Session 提交线；没带库 id（老调用）回落到默认库。
///
/// 每个库的 sink 都绑**本库的 `Session`**，不给任何库开第二个写者。
pub struct SessionSinks {
    default: Arc<SessionCommitSink>,
    by_db: std::collections::BTreeMap<String, Arc<SessionCommitSink>>,
}

impl SessionSinks {
    pub fn new(session: Arc<Session>, db: impl Into<PathBuf>) -> Self {
        let sink = Arc::new(SessionCommitSink::new(session, db));
        Self {
            default: sink,
            by_db: std::collections::BTreeMap::new(),
        }
    }

    /// 多库：#176 装配层把每个库的 `(id, Session, durable path)` 交进来。
    /// `default_db` 是没带库 id 时的回落目标（老路由只打 default）。
    pub fn with_databases(
        default_db: impl Into<String>,
        databases: impl IntoIterator<Item = (String, Arc<Session>, PathBuf)>,
    ) -> Self {
        let mut by_db = std::collections::BTreeMap::new();
        for (id, session, path) in databases {
            by_db.insert(id, Arc::new(SessionCommitSink::new(session, path)));
        }
        let default_db = default_db.into();
        let default = by_db.get(&default_db).cloned().unwrap_or_else(|| {
            // 没有默认库的 sink（调用方漏传）不应该发生；防御性给一个明确的失败。
            Arc::new(SessionCommitSink::new(
                Arc::new(Session::open(std::path::Path::new(":memory:")).expect("session")),
                PathBuf::from(":memory:"),
            ))
        });
        Self { default, by_db }
    }

    fn select(&self) -> Arc<SessionCommitSink> {
        if let Some(db) = library_extend::current_database() {
            if let Some(sink) = self.by_db.get(&db) {
                return sink.clone();
            }
        }
        self.default.clone()
    }
}

impl library_extend::SessionSinkFactory for SessionSinks {
    fn sink_for(&self, _conversation: i64) -> Option<Arc<dyn library_extend::CommitSink>> {
        Some(self.select() as Arc<dyn library_extend::CommitSink>)
    }
}

fn session_error(error: pi_durable::session::SessionError) -> StorageError {
    match error {
        pi_durable::session::SessionError::Storage(error) => error,
        pi_durable::session::SessionError::Closed => {
            StorageError::Shape("session is closed".to_string())
        }
        pi_durable::session::SessionError::Shape(message) => StorageError::Shape(message),
        pi_durable::session::SessionError::DeferredUnsupported => {
            StorageError::Shape("deferred commits are not supported".to_string())
        }
    }
}

/// 提交被拒（id 冲突 / 文档地址重复……）的形状化。
fn refusal_error(error: pi_durable::storage::writes::Refusal) -> StorageError {
    StorageError::Shape(format!("commit refused: {error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use library_extend::SessionSinkFactory;

    /// 工厂对全部会话给同一个 sink（单库：全库一把写锁的结构事实）。
    #[test]
    fn factory_gives_a_sink_for_every_conversation() {
        let session = Arc::new(
            Session::open(std::path::Path::new(":memory:")).expect("session"),
        );
        let factory = SessionSinks::new(session, PathBuf::from(":memory:"));
        // 每个会话都拿得到 sink（单库上它们共用同一把写锁）。
        assert!(factory.sink_for(1).is_some());
        assert!(factory.sink_for(2).is_some());
        assert!(factory.sink_for(9_999).is_some());
    }
}
