//! 审计：四种事件（装 / 卸 / 禁用 / 熔断）各落一条 `pi.extension` 提交。
//!
//! 三条规矩（spec 8.5 / 7.3）：
//!
//! - **审计是提交**，不加端点；可见性靠 `entries` 面按 `kind` 过滤；
//! - **幂等**：同一份清单重放 10 次只多一条；
//! - `result` 与 `mutations`（以及扩展返回的新 `pi.ext` 状态）在**同一次提交**里（EX-20 / C2 #145），
//!   同一组 mutation 重放只落一次（EX-21）。
//!
//! ## C2 #145：状态搬进提交，进程留在外面
//!
//! 扩展私有状态不再走 `pi.extension.<key>` latest/current 那份 side channel，而是落 `pi.ext`
//! 文档（每会话每扩展一份，`history: rewindable` / `fork: asOf`，值 `{version, state}`），
//! 与本次 `pi.tool-result` **同一个 commit**。扩展只读宿主投影的已提交状态、只返回新状态。
//!
//! ## #159 ②：写提交走宿主注入的 sink
//!
//! 「写提交」不在本文件里自己开库（那是给 probe / 独立进程的 `config.db` 那条路），而是走
//! [`sink::CommitSink`]：生产装配注入 `Session::commit`（与 `pi.system` 段、`pi.tool-result`
//! 同一把写锁、同一次提交），读写优先于自己的库 —— 不给 `nous.db` 开第二个写者。
//! 装 / 卸 / 禁用 / 熔断的 `pi.extension` 审计**留在会话回放域之外**（C5 #148 决定 4），
//! 仍走 probe 那条路。

use std::path::Path;
use std::sync::Arc;

use pi_durable::{DocumentContent, DocumentPoint, EntryQuery, ScanOrder, Storage, StorageWrite};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{ExtError, ExtResult};
use crate::sink::{CommitKey, CommitReceipt, SessionSinkFactory, StoredDocumentView};

/// 扩展状态文档的 kind（#145 C2）。每会话每扩展一份，`key` = 扩展名。
///
/// 与 `pi.agent` 同级：都是 conversation 作用域文档。区别只在 `history` / `fork`：
/// 扩展状态是 `rewindable` / `asOf`（分叉拿分叉点的状态），`pi.agent` 是 `latest` / `current`。
pub const EXT_DOC_KIND: &str = "pi.ext";
/// 会话选中的 `pi.agent` 文档 kind（读它的选中项进 Snapshot）。
pub const AGENT_DOC_KIND: &str = "pi.agent";

/// 一份扩展状态文档的全量值：`{ version, state }`。
///
/// `version` 是**扩展自己声明的状态 schema 版本**（不是文档 revision base 版本）；
/// `state` 是全量状态（不是 delta —— delta 需要宿主可执行的 apply 函数，那是第二层解释器）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionState {
    pub version: i64,
    pub state: Value,
}

impl ExtensionState {
    pub fn new(version: i64, state: Value) -> Self {
        Self { version, state }
    }

    /// 从一份 `{version, state}` 文档值解析；形状不对给 `None`（不静默编一个空状态）。
    pub fn parse(value: &Value) -> Option<Self> {
        let version = value.get("version").and_then(Value::as_i64)?;
        let state = value.get("state")?.clone();
        Some(Self { version, state })
    }

    pub fn to_json(&self) -> Value {
        json!({ "version": self.version, "state": self.state })
    }
}

/// 审计事件。字符串就是判据里的 `kinds=`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditEvent {
    Install,
    Uninstall,
    Disable,
    Breaker,
}

impl AuditEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditEvent::Install => "install",
            AuditEvent::Uninstall => "uninstall",
            AuditEvent::Disable => "disable",
            AuditEvent::Breaker => "breaker",
        }
    }
}

/// 产物来源：哈希只证明"内容没变"，**不证明"谁做的"**（spec 8.1）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
    pub hash: String,
    pub built_from: String,
    pub build_machine: String,
}

impl Provenance {
    pub fn to_json(&self) -> Value {
        json!({
            "hash": self.hash,
            "builtFrom": self.built_from,
            "buildMachine": self.build_machine,
        })
    }
}

/// 一次工具提交的回执。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolReceipt {
    pub entry_id: i64,
    pub commit_seq: i64,
    pub replayed: bool,
}

/// 审计库。**一个连接、单写者**（probe / 独立进程那条路）。
///
/// #159 ② 起持两个面：
/// - `storage`：`config.db` 自己开的库（probe / 独立进程；生产不设）；
/// - `host`：宿主注入的会话提交线（生产：`Session::commit`，与 `pi.system` 段 /
///   `pi.tool-result` 同一把写锁、同一次提交）。
///
/// 读写优先走 `host`，没有才走 `storage` —— 生产上 `pi.ext` 文档与 tool-result 的
/// 提交因此进会话的提交线，而不是给 `nous.db` 开第二个写者。
pub struct Audit {
    /// probe / 独立进程：自己开的写库。生产为 `None`。
    storage: Option<Storage>,
    /// 宿主注入的会话提交线（生产）。
    host: Option<Arc<dyn SessionSinkFactory>>,
    /// 审计 entry 住在哪个会话里（应用层配置；v1 固定用 1）。
    pub conversation: i64,
}

impl Audit {
    /// 打开（或新建）审计库（probe / 独立进程那条路）。
    pub fn open(path: impl AsRef<Path>) -> ExtResult<Self> {
        let storage = Storage::open(path.as_ref())
            .map_err(|error| ExtError::Spawn(format!("open db: {error}")))?;
        let mut audit = Self {
            storage: Some(storage),
            host: None,
            conversation: 1,
        };
        audit.ensure_conversation()?;
        Ok(audit)
    }

    /// 宿主注入的会话提交线（#159 ②：生产装配走这条）。
    ///
    /// 不带自己的库：读写全走宿主（`Session::commit` + 只读投影），`nous.db` 不因此
    /// 出现第二个写者。
    pub fn with_host(factory: Arc<dyn SessionSinkFactory>) -> Self {
        Self {
            storage: None,
            host: Some(factory),
            conversation: 1,
        }
    }

    /// 这次提交用哪个面：宿主优先（生产），否则自己的库（probe）。
    fn sink(&self, conversation: i64) -> Option<Arc<dyn crate::sink::CommitSink>> {
        self.host
            .as_ref()
            .and_then(|factory| factory.sink_for(conversation))
    }

    /// 分配一个 **durable** 的调用身份（C1 #144）：取自库的持久 id 序列，跨重启不归零。
    ///
    /// 一次性调用用得到；调用方有更准的 durable 事实（任务 id + attempt + 调用序号，或
    /// assistant entry id）时优先用自己的，本方法只是“别拿进程内原子计数器当身份”的下限。
    pub fn next_call_id(&mut self) -> ExtResult<u64> {
        if let Some(sink) = self.sink(self.conversation) {
            return Ok(sink.mint_id().map_err(host)? as u64);
        }
        Ok(self
            .storage
            .as_mut()
            .expect("probe 路径必有库")
            .mint_id()
            .map_err(storage_error)? as u64)
    }

    fn ensure_conversation(&mut self) -> ExtResult<()> {
        // 宿主路径：会话存在性由宿主的提交线保证（生产上会话由端点层建）。
        if self.host.is_some() {
            return Ok(());
        }
        let storage = self.storage.as_mut().expect("probe 路径必有库");
        if storage.conversation(self.conversation).map_err(storage_error)?.is_some() {
            return Ok(());
        }
        let record = json!({ "id": self.conversation });
        storage
            .commit(&[vec![StorageWrite::Conversation(record)]], |_, _| {})
            .map_err(storage_error)?;
        Ok(())
    }

    /// 确保一个会话存在（判据的场景会话）。
    pub fn ensure_session(&mut self, id: i64) -> ExtResult<()> {
        // 宿主路径：同上。
        if self.host.is_some() {
            return Ok(());
        }
        let storage = self.storage.as_mut().expect("probe 路径必有库");
        if storage.conversation(id).map_err(storage_error)?.is_some() {
            return Ok(());
        }
        let record = json!({ "id": id });
        storage
            .commit(&[vec![StorageWrite::Conversation(record)]], |_, _| {})
            .map_err(storage_error)?;
        Ok(())
    }

    /// 库本身（probe 场景要读 commit_seq 这类东西时）。生产没有库 —— 走宿主。
    pub fn storage(&self) -> Option<&Storage> {
        self.storage.as_ref()
    }

    /// 一条 entry 的 `commit_seq`。
    pub fn commit_seq(&self, entry_id: i64) -> ExtResult<i64> {
        match self.sink(self.conversation) {
            Some(sink) => sink
                .entry(entry_id)
                .map_err(host)?
                .map(|(_, seq)| seq)
                .ok_or_else(|| ExtError::Spawn(format!("entry {entry_id} vanished"))),
            None => self
                .storage
                .as_ref()
                .expect("probe 路径必有库")
                .entry(entry_id)
                .map_err(storage_error)?
                .map(|(_, seq)| seq)
                .ok_or_else(|| ExtError::Spawn(format!("entry {entry_id} vanished"))),
        }
    }

    /// 这个 kind 的 entry 数量。
    pub fn count_kind(&self, conversation: i64, kind: &str) -> ExtResult<usize> {
        Ok(self
            .entries_of(conversation)?
            .into_iter()
            .filter(|entry| entry.get("kind").and_then(Value::as_str) == Some(kind))
            .count())
    }

    /// 列出某会话的全部 entry（场景用；小库）。宿主路径走注入的读口。
    pub fn entries_of(&self, conversation: i64) -> ExtResult<Vec<Value>> {
        if let Some(sink) = self.sink(conversation) {
            return sink.entries(conversation).map_err(host);
        }
        let query = EntryQuery {
            conversation_id: conversation,
            min_entry_id: None,
            max_entry_id: None,
            order: Some(ScanOrder::Ascending),
        };
        let page = self
            .storage
            .as_ref()
            .expect("probe 路径必有库")
            .scan_entries(&query, 100_000, None)
            .map_err(storage_error)?;
        match page {
            Ok(page) => Ok(page.items),
            Err(refusal) => Err(ExtError::Spawn(format!("scan refused: {refusal:?}"))),
        }
    }

    /// 最近一次状态转换（用于重启后恢复：计数归零，状态仍在，EX-61）。
    ///
    /// 读的是 `pi.extension` 条目 —— 装 / 卸 / 禁用 / 熔断的审计留在会话回放域之外
    /// （C5 #148 决定 4），生产装配不落这些条目，所以宿主路径上它恒空（状态从
    /// `pi.ext` 文档投影，见 `Runtime::committed_state`）。
    pub fn latest_states(&self) -> ExtResult<Vec<(String, String)>> {
        // 生产（宿主提交线）没有 `pi.extension` 审计：那些记录留在会话回放域之外，
        // 进程内也不重建。别拿会话 entry 去猜全局生命周期状态。
        if self.storage.is_none() {
            return Ok(Vec::new());
        }
        let mut latest: std::collections::BTreeMap<String, String> = Default::default();
        for entry in self.entries_of(self.conversation)? {
            if entry.get("kind").and_then(Value::as_str) != Some("pi.extension") {
                continue;
            }
            let Some(data) = entry.get("data") else { continue };
            let (Some(name), Some(state)) = (
                data.get("name").and_then(Value::as_str),
                data.get("state").and_then(Value::as_str),
            ) else {
                continue;
            };
            latest.insert(name.to_string(), state.to_string());
        }
        Ok(latest.into_iter().collect())
    }

    /// probe 路径的写库（#159 ②：生产装配没有它）。
    ///
    /// `pi.extension` 装 / 卸 / 禁用 / 熔断的审计留在会话回放域之外（C5 #148 决定 4），
    /// 生产装配不落这些条目 —— 走这里会拿不到库，明确报错而不是静默吞。
    fn probe_storage(&mut self) -> ExtResult<&mut Storage> {
        self.storage.as_mut().ok_or_else(|| {
            ExtError::Spawn(
                "reason=pi.extension 审计只在 probe / 独立进程的私库里（会话回放域之外）".to_string(),
            )
        })
    }

    /// 只判「有没有私库」，不长期持 `&mut`（之后还要读 `entries_of`）。
    fn require_probe(&self) -> ExtResult<()> {
        if self.storage.is_some() {
            return Ok(());
        }
        Err(ExtError::Spawn(
            "reason=pi.extension 审计只在 probe / 独立进程的私库里（会话回放域之外）".to_string(),
        ))
    }

    /// 落一条 `pi.extension` 提交。幂等键 = `(event, name, manifestHash)`。
    ///
    /// 返回 `(entry_id, commit_seq)`。重复事件返回既有那一条的 id/seq（`replayed=true`）。
    /// **probe / 独立进程路径**：生产装配不落 `pi.extension`（会话回放域之外）。
    pub fn commit_event(
        &mut self,
        event: AuditEvent,
        name: &str,
        state: &str,
        manifest_hash: &str,
        handles: &[String],
        provenance: Option<&Provenance>,
    ) -> ExtResult<(i64, i64)> {
        // C5 #148 决定 4：装 / 卸 / 禁用 / 熔断**不属于会话回放域**。生产装配
        // （`with_host`）没有私库 → 明确报错，也不去扫会话的 entry（那条扫描会读
        // 生产库，既慢又给「这条线写过会话」的错觉）。
        self.require_probe()?;
        // 幂等：同 (event, name, hash) 已在库里 → 不写。
        for entry in self.entries_of(self.conversation)? {
            if entry.get("kind").and_then(Value::as_str) != Some("pi.extension") {
                continue;
            }
            let Some(data) = entry.get("data") else { continue };
            let matches = data.get("event").and_then(Value::as_str) == Some(event.as_str())
                && data.get("name").and_then(Value::as_str) == Some(name)
                && data.get("manifestHash").and_then(Value::as_str) == Some(manifest_hash);
            if matches {
                let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
                return Ok((id, self.commit_seq(id)?));
            }
        }
        let mut data = json!({
            "event": event.as_str(),
            "name": name,
            "state": state,
            "manifestHash": manifest_hash,
            "handles": handles,
        });
        if let Some(provenance) = provenance {
            data["provenance"] = provenance.to_json();
        }
        let conversation = self.conversation;
        let storage = self.probe_storage()?;
        let id = storage.mint_id().map_err(storage_error)?;
        let record = json!({
            "id": id,
            "conversationId": conversation,
            "kind": "pi.extension",
            "data": data,
        });
        storage
            .commit(&[vec![StorageWrite::Entry(record)]], |_, _| {})
            .map_err(storage_error)?;
        let seq = self.commit_seq(id)?;
        Ok((id, seq))
    }

    /// 写系统提示词的段（C5 #148：**同一入口**）。
    ///
    /// 以前这里直接写 `data: {text, generation}`，与端点层的 `model[0].sections` 是两种形状。
    /// 现在增量与记录形状全部交给 [`pi_durable::session::system`]（与 `routes.rs` 同一个
    /// planner），这条只剩“拿自己的 storage 提交”这一层传输。内容与顺序都没变 → 零增量。
    ///
    /// 返回 `(entry_id, committed)`：零增量时 `entry_id` 是最后一条已提交 `pi.system` 的 id。
    pub fn ensure_system(
        &mut self,
        conversation: i64,
        generation: i64,
        sections: &[(String, String)],
    ) -> ExtResult<(i64, bool)> {
        let _ = generation;
        self.ensure_session(conversation)?;
        let entries = self.entries_of(conversation)?;
        let shown = pi_durable::session::system::replay_sections(&entries);
        let last_id = entries
            .iter()
            .filter(|entry| entry.get("kind").and_then(Value::as_str) == Some("pi.system"))
            .filter_map(|entry| entry.get("id").and_then(Value::as_i64))
            .max()
            .unwrap_or(0);
        let patches = pi_durable::session::system::plan_patches(&shown, sections);
        if patches.is_empty() {
            return Ok((last_id, false));
        }
        // id 由提交面铸（宿主：`Session::mint_id`；probe：自己的库）。逐条铸，
        // **不做算术保留**（#159 评审：`base + i` 会在别的提交并发取号时相撞）。
        let mut writes = Vec::with_capacity(patches.len());
        let mut last_id = last_id;
        for patch in &patches {
            let id = self.next_id()?;
            last_id = id;
            writes.push(StorageWrite::Entry(pi_durable::session::system::record(
                conversation,
                id,
                patch,
                "extensions",
            )));
        }
        self.commit_batch(conversation, &CommitKey::None, writes, last_id)?;
        Ok((last_id, true))
    }

    /// 段熔断：写**一次**删除增量（仅该段），幂等。
    ///
    /// 返回是否真的写了（`delta=1` 只在第一次）。
    pub fn commit_section_removal(&mut self, extension: &str, segment: &str) -> ExtResult<bool> {
        // 段熔断的审计同理：全局生命周期，不进会话回放域（C5 #148 决定 4）。
        self.require_probe()?;
        let kind = "pi.extension.sections";
        let exists = self.entries_of(self.conversation)?.iter().any(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some(kind)
                && entry
                    .get("data")
                    .and_then(|data| data.get("extension"))
                    .and_then(Value::as_str)
                    == Some(extension)
                && entry
                    .get("data")
                    .and_then(|data| data.get("segment"))
                    .and_then(Value::as_str)
                    == Some(segment)
        });
        if exists {
            return Ok(false);
        }
        let conversation = self.conversation;
        let storage = self.probe_storage()?;
        let id = storage.mint_id().map_err(storage_error)?;
        let record = json!({
            "id": id,
            "conversationId": conversation,
            "kind": kind,
            "data": { "extension": extension, "segment": segment, "removed": true },
        });
        storage
            .commit(&[vec![StorageWrite::Entry(record)]], |_, _| {})
            .map_err(storage_error)?;
        Ok(true)
    }

    /// 一条普通 entry（用户 / 助手 / 工具结果），给场景铺底。
    /// 一条普通 entry（场景铺底）。**probe / 独立进程专用**：生产会话的 entry
    /// 只能由 `Session` 的提交线写（经 [`CommitSink`](crate::sink::CommitSink)）。
    pub fn commit_entry(&mut self, conversation: i64, kind: &str, data: Value) -> ExtResult<i64> {
        self.ensure_session(conversation)?;
        let storage = self.probe_storage()?;
        let id = storage.mint_id().map_err(storage_error)?;
        let record = json!({
            "id": id,
            "conversationId": conversation,
            "kind": kind,
            "data": data,
        });
        storage
            .commit(&[vec![StorageWrite::Entry(record)]], |_, _| {})
            .map_err(storage_error)?;
        Ok(id)
    }

    /// 铸下一个 id（probe：自己的库；宿主：注入的 durable 序列，C1 #144）。
    fn next_id(&mut self) -> ExtResult<i64> {
        if let Some(sink) = self.sink(self.conversation) {
            return sink.mint_id().map_err(host);
        }
        self.storage
            .as_mut()
            .expect("probe 路径必有库")
            .mint_id()
            .map_err(storage_error)
    }

    /// 提交一批写并回回执（#159 ②：宿主路径走 `Session::commit`，与 `pi.tool-result`
    /// 同一次提交；probe 路径走自己的库）。
    ///
    /// `result_entry_id` 是这批写里「结果 entry」的 id —— probe 路径提交后从自己的库
    /// 读 seq；宿主路径回执自带（来自提交的 publication）。
    fn commit_batch(
        &mut self,
        conversation: i64,
        key: &CommitKey,
        writes: Vec<StorageWrite>,
        result_entry_id: i64,
    ) -> ExtResult<CommitReceipt> {
        match self.sink(conversation) {
            Some(sink) => sink
                .commit(conversation, key, writes, result_entry_id)
                .map_err(host),
            None => {
                let outcome = self
                    .storage
                    .as_mut()
                    .expect("probe 路径必有库")
                    .commit(&[writes], |_, _| {})
                    .map_err(storage_error)?;
                if let Some(refusal) = outcome.refused {
                    return Err(ExtError::Spawn(format!("commit refused: {refusal:?}")));
                }
                let commit_seq = self.commit_seq(result_entry_id)?;
                Ok(CommitReceipt {
                    entry_id: result_entry_id,
                    commit_seq,
                    replayed: false,
                })
            }
        }
    }

    /// 读一份文档的当前值（宿主投影或自己的库）。
    fn document_view(&self, address: &Value) -> ExtResult<Option<StoredDocumentView>> {
        if let Some(sink) = self.sink(self.conversation) {
            return sink.document(address).map_err(host);
        }
        let storage = self.storage.as_ref().expect("probe 路径必有库");
        let record = storage.find_document(address, DocumentPoint::Current).map_err(storage_error)?;
        let Some(record) = record else { return Ok(None) };
        let Some(id) = record.get("id").and_then(Value::as_i64) else {
            return Ok(None);
        };
        let Some(stored) = storage.materialize(id, DocumentPoint::Current).map_err(storage_error)? else {
            return Ok(None);
        };
        Ok(Some(StoredDocumentView { record, value: stored.value }))
    }

    /// 读一份扩展状态文档的 `(文档 id, 值)`；没有就是 `None`。
    fn ext_doc(&self, conversation: i64, extension: &str) -> ExtResult<Option<(i64, ExtensionState)>> {
        let address = json!({
            "kind": EXT_DOC_KIND,
            "scope": { "kind": "conversation", "conversationId": conversation },
            "key": extension,
        });
        let Some(view) = self.document_view(&address)? else {
            return Ok(None);
        };
        let id = view
            .record
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| ExtError::Spawn("pi.ext 文档记录没有 id".to_string()))?;
        Ok(ExtensionState::parse(&view.value).map(|state| (id, state)))
    }

    /// 已提交的扩展状态（宿主投影，`Snapshot.state`）。没有文档就是 `None`。
    pub fn ext_state(&self, conversation: i64, extension: &str) -> ExtResult<Option<ExtensionState>> {
        Ok(self.ext_doc(conversation, extension)?.map(|(_, state)| state))
    }

    /// 已提交的 `pi.agent` 选中项（会话选中的 `skill:<名>` / `prompt:<名>`，按选中顺序）。
    ///
    /// 读的是 conversation 作用域的 `pi.agent` 文档的 `skills` 字段；没有文档就是空。
    pub fn agent_selection(&self, conversation: i64) -> ExtResult<Vec<String>> {
        let address = json!({
            "kind": AGENT_DOC_KIND,
            "scope": { "kind": "conversation", "conversationId": conversation },
        });
        let Some(view) = self.document_view(&address)? else {
            return Ok(Vec::new());
        };
        Ok(view
            .value
            .get("skills")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect())
    }

    /// `Snapshot`：从已提交文档投影的等价物（`api.snapshot()`）。
    ///
    /// `now` **必须**是注入的 Harness 钟（`Clock::now_ms`），不是 `SystemTime`；调用方传进来。
    /// `agent` 是 `pi.agent` 的选中项；`state` 是本扩展已提交的全量状态（没有就是 `null`）。
    pub fn snapshot_json(
        &self,
        conversation: i64,
        extension: &str,
        now_ms: u64,
    ) -> ExtResult<Value> {
        let agent = self.agent_selection(conversation)?;
        let state = self.ext_state(conversation, extension)?;
        Ok(json!({
            "now": now_ms,
            "agent": { "selected": agent },
            "state": state.map(|state| state.to_json()),
        }))
    }

    /// `result` 与 `mutations` 的**同一次提交**（EX-20）。
    ///
    /// `mutations` 只认一种原语：`entry`（追加 entry）。别的形状是**明确错误**，调用方要把它
    /// 变成一条 error result 回给模型（EX-22），不许静默丢弃。
    ///
    /// `state`（#145 C2）：扩展返回的新全量状态。它和本次 tool-result 在同一批
    /// `storage.commit` 里写入 `pi.ext` 文档（`key` = 扩展名，`history: rewindable`，
    /// `fork: asOf`）—— 禁止先写 entry 后补 state。状态没变就不重写文档（幂等查询）。
    pub fn commit_tool(
        &mut self,
        conversation: i64,
        call_id: u64,
        extension: &str,
        text: &str,
        mutations: &[Value],
        state: Option<&ExtensionState>,
    ) -> ExtResult<ToolReceipt> {
        self.ensure_session(conversation)?;
        // 幂等：**扫库判重**（像 `commit_event` 那样），不靠进程内存集合 —— 重启后仍成立
        // （C1 #144，spec §5.2 first-writer-wins）。同一 `data.call` 已在库里 → 复用既有回执，
        // 不写第二次（EX-21 从“内存成立”升为“重启后成立”）。`next()` 取最早那条（result 先写）。
        let existing = self
            .entries_of(conversation)?
            .into_iter()
            .find(|entry| {
                entry.get("kind").and_then(Value::as_str) == Some("pi.tool-result")
                    && entry
                        .get("data")
                        .and_then(|data| data.get("call"))
                        .and_then(Value::as_u64)
                        == Some(call_id)
            });
        if let Some(entry) = existing {
            let id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
            return Ok(ToolReceipt {
                entry_id: id,
                commit_seq: self.commit_seq(id)?,
                replayed: true,
            });
        }

        // mutations 只认 entry（EX-22）：别的形状是明确错误，在造任何写之前拒。
        for mutation in mutations {
            match mutation.get("kind").and_then(Value::as_str) {
                Some("entry") => {}
                other => {
                    return Err(ExtError::HardLimit {
                        class: crate::error::FailureClass::Error,
                        detail: format!(
                            "reason=mutations 必须有 kind（收到 {:?}，只认 entry）",
                            other.unwrap_or("<missing>")
                        ),
                    });
                }
            }
        }

        let mut writes = Vec::new();
        let result_id = self.next_id()?;
        writes.push(StorageWrite::Entry(json!({
            "id": result_id,
            "conversationId": conversation,
            "kind": "pi.tool-result",
            "data": { "text": text, "call": call_id, "mutations": mutations },
        })));

        for mutation in mutations {
            if mutation.get("kind").and_then(Value::as_str) == Some("entry") {
                let template = mutation.get("entry").cloned().unwrap_or_else(|| json!({}));
                let id = self.next_id()?;
                let mut record = template;
                record["id"] = json!(id);
                record["conversationId"] = json!(conversation);
                writes.push(StorageWrite::Entry(record));
            }
        }

        // #145：扩展状态与本次结果在**同一个 commit**。状态没变就不写（幂等查询）。
        if let Some(state) = state {
            match self.ext_doc(conversation, extension)? {
                Some((id, current)) if current == *state => {
                    // 值没变：不重写文档（连 revision 都不涨）。
                    let _ = id;
                }
                Some((id, _)) => {
                    let value = state.to_json();
                    writes.push(StorageWrite::DocumentChange {
                        id,
                        content: DocumentContent::Base { version: 1, value },
                    });
                }
                None => {
                    let id = self.next_id()?;
                    let record = json!({
                        "id": id,
                        "kind": EXT_DOC_KIND,
                        "key": extension,
                        "scope": { "kind": "conversation", "conversationId": conversation },
                        "history": "rewindable",
                        "fork": "asOf",
                    });
                    let value = state.to_json();
                    writes.push(StorageWrite::DocumentCreate {
                        id,
                        record,
                        content: DocumentContent::Base { version: 1, value },
                    });
                }
            }
        }

        // #159 ②：提交走宿主注入的 sink（生产 = Session 的同一把写锁、同一次提交），
        // probe 路径仍是自己的库。幂等键 `(会话, call)` 在 Session 提交后仍然成立：
        // sink 重放时扫已提交 entry 判重，不落第二条。
        let receipt = self.commit_batch(
            conversation,
            &CommitKey::ToolCall { call: call_id },
            writes,
            result_id,
        )?;
        Ok(ToolReceipt {
            entry_id: receipt.entry_id,
            commit_seq: receipt.commit_seq,
            replayed: receipt.replayed,
        })
    }
}

fn storage_error(error: pi_durable::StorageError) -> ExtError {
    ExtError::Spawn(format!("storage: {error}"))
}

fn host(error: pi_durable::StorageError) -> ExtError {
    ExtError::Spawn(format!("session store: {error}"))
}

#[cfg(test)]
mod c1_tests {
    use super::*;
    use serde_json::json;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nous-audit-c1-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir.join("nous.db")
    }

    fn mutation_list() -> Vec<Value> {
        vec![
            json!({ "kind": "entry", "entry": { "kind": "pi.tool-result", "data": { "text": "m1" } } }),
            json!({ "kind": "entry", "entry": { "kind": "pi.tool-result", "data": { "text": "m2" } } }),
        ]
    }

    /// #144 判据：重启后重放同一调用 → `entry_id` 不涨、回执复用、不重复写 mutation。
    /// 用「同一 storage 上开两个 Audit」模拟进程重启（不真的 kill 进程）。
    #[test]
    fn c1_tool_replay_survives_restart() {
        let db = scratch("replay");
        let mutations = mutation_list();
        let (first, entries_before) = {
            let mut audit = Audit::open(&db).expect("open");
            let first = audit
                .commit_tool(7, 101, "tool", "done", &mutations, None)
                .expect("first commit");
            let count = audit.entries_of(7).expect("entries").len();
            (first, count)
        };
        assert!(!first.replayed, "第一次不是重放");

        // 新进程：计数器 / 内存集合全清零，只剩同一份 storage。
        let mut audit = Audit::open(&db).expect("reopen");
        let second = audit
            .commit_tool(7, 101, "tool", "done", &mutations, None)
            .expect("second commit");
        let entries_after = audit.entries_of(7).expect("entries").len();

        assert!(second.replayed, "重启后重放必须复用回执");
        assert_eq!(second.entry_id, first.entry_id, "entry_id 不许涨");
        assert_eq!(second.commit_seq, first.commit_seq, "commit_seq 不许变");
        assert_eq!(
            entries_before, entries_after,
            "重启后重放不许重复写 mutation"
        );

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// #144：first-writer-wins（spec §5.2）跨重启成立 —— 第二次带不同内容也回第一次的回执，
    /// 存进库的仍是第一次写的内容。
    #[test]
    fn c1_first_writer_wins_across_restart() {
        let db = scratch("fww");
        let first_id = {
            let mut audit = Audit::open(&db).expect("open");
            audit
                .commit_tool(7, 202, "tool", "first", &[], None)
                .expect("first")
                .entry_id
        };
        let mut audit = Audit::open(&db).expect("reopen");
        let second = audit.commit_tool(7, 202, "tool", "second", &[], None).expect("second");
        assert!(second.replayed);
        assert_eq!(second.entry_id, first_id);
        let stored = audit
            .entries_of(7)
            .expect("entries")
            .into_iter()
            .find(|entry| {
                entry.get("kind").and_then(Value::as_str) == Some("pi.tool-result")
                    && entry
                        .get("data")
                        .and_then(|data| data.get("call"))
                        .and_then(Value::as_u64)
                        == Some(202)
            })
            .expect("result entry");
        assert_eq!(
            stored
                .get("data")
                .and_then(|data| data.get("text"))
                .and_then(Value::as_str),
            Some("first"),
            "first-writer-wins：先写的赢"
        );
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// #145 C2：`pi.ext` 文档与 tool-result 在**同一个 commit**，形状是
    /// conversation 作用域、key=扩展名、history=rewindable、fork=asOf、value=`{version,state}`。
    #[test]
    fn c2_pi_ext_doc_is_atomic_with_result() {
        let db = scratch("ext-atomic");
        let state = ExtensionState::new(3, json!({ "todos": ["a", "b"] }));
        let mut audit = Audit::open(&db).expect("open");
        let receipt = audit
            .commit_tool(7, 401, "todo", "added", &[], Some(&state))
            .expect("commit");

        let record = audit
            .storage()
            .expect("probe 路径必有库")
            .find_document(
                &json!({
                    "kind": EXT_DOC_KIND,
                    "scope": { "kind": "conversation", "conversationId": 7 },
                    "key": "todo",
                }),
                DocumentPoint::Current,
            )
            .expect("find")
            .expect("pi.ext doc 存在");
        assert_eq!(record["kind"], json!(EXT_DOC_KIND));
        assert_eq!(record["history"], json!("rewindable"));
        assert_eq!(record["fork"], json!("asOf"));
        assert_eq!(record["scope"]["kind"], json!("conversation"));
        assert_eq!(record["scope"]["conversationId"], json!(7));

        // 同一 commit：文档 created_at seq == result entry 的 commit_seq。
        let doc_seq = record["createdAt"].as_i64().expect("createdAt");
        assert_eq!(doc_seq, receipt.commit_seq, "state 与 result 必须同一提交");

        // 值是全量 `{version, state}`。
        let got = audit.ext_state(7, "todo").expect("read").expect("state");
        assert_eq!(got.version, 3);
        assert_eq!(got.state, json!({ "todos": ["a", "b"] }));

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// #145 C2：同输入连调两次，第二次重放同一 durable 调用身份 → 状态不变、文档 id 不换。
    #[test]
    fn c2_state_is_stable_across_replay() {
        let db = scratch("ext-replay");
        let state = ExtensionState::new(1, json!({ "n": 1 }));
        let mut audit = Audit::open(&db).expect("open");
        let first = audit
            .commit_tool(7, 500, "todo", "x", &[], Some(&state))
            .expect("first");
        let doc_id_first = audit_doc_id(&audit, 7, "todo");
        drop(audit);

        let mut audit = Audit::open(&db).expect("reopen");
        let second = audit
            .commit_tool(7, 500, "todo", "x", &[], Some(&state))
            .expect("second");
        assert!(second.replayed, "同一 durable 调用重放必须复用回执");
        assert_eq!(second.entry_id, first.entry_id);
        assert_eq!(audit_doc_id(&audit, 7, "todo"), doc_id_first, "状态文档 id 不换");
        let got = audit.ext_state(7, "todo").expect("read").expect("state");
        assert_eq!(got, state, "状态不变");

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// #145 C2：状态没变时不重写文档（幂等查询：连新调用也不涨 revision）。
    #[test]
    fn c2_unchanged_state_is_not_rewritten() {
        let db = scratch("ext-noop");
        let state = ExtensionState::new(1, json!({ "n": 1 }));
        let mut audit = Audit::open(&db).expect("open");
        audit
            .commit_tool(7, 600, "todo", "x", &[], Some(&state))
            .expect("first");
        let doc_id = audit.ext_state(7, "todo").expect("read").is_some();
        assert!(doc_id);
        let revisions_before = doc_revisions(&audit, 7, "todo");
        // 新调用（不同 durable id）带同样的状态：文档不重写。
        audit
            .commit_tool(7, 601, "todo", "x", &[], Some(&state))
            .expect("second");
        let revisions_after = doc_revisions(&audit, 7, "todo");
        assert_eq!(revisions_before, revisions_after, "状态没变就不写 revision");
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    fn audit_doc_id(audit: &Audit, conversation: i64, extension: &str) -> Option<i64> {
        audit
            .storage()?
            .find_document(
                &json!({
                    "kind": EXT_DOC_KIND,
                    "scope": { "kind": "conversation", "conversationId": conversation },
                    "key": extension,
                }),
                DocumentPoint::Current,
            )
            .ok()
            .flatten()
            .and_then(|record| record.get("id").and_then(Value::as_i64))
    }

    fn doc_revisions(audit: &Audit, conversation: i64, extension: &str) -> usize {
        let Some(id) = audit_doc_id(audit, conversation, extension) else {
            return 0;
        };
        match audit.storage() {
            Some(storage) => storage.revisions(id).map(|rows| rows.len()).unwrap_or(0),
            None => 0,
        }
    }

    /// #145 C2：Decision 的输入集 ⊆ 已提交 Entry ∪ 已提交 Document。
    /// 用纯函数模拟 f(已提交状态, 事件) -> (决定, 新状态)：在“同一 storage 重开”前后，
    /// 同一输入产出同一决定，且决定只引用已提交的 `pi.ext` 状态与 `pi.agent` 选中项。
    #[test]
    fn c2_decision_inputs_are_committed_only() {
        let db = scratch("ext-decide");
        let state = ExtensionState::new(1, json!({ "count": 2 }));
        {
            let mut audit = Audit::open(&db).expect("open");
            audit
                .commit_tool(7, 700, "todo", "x", &[], Some(&state))
                .expect("commit");
        }
        // 进程死亡后重开：只读已提交文档 + 注入的 now。
        let audit = Audit::open(&db).expect("reopen");
        let snapshot = audit.snapshot_json(7, "todo", 1234).expect("snapshot");
        // 决定：计数为偶数则 allow。只读 snapshot.state 与 snapshot.now。
        let decide = |snapshot: &Value| -> Value {
            let count = snapshot["state"]["state"]["count"].as_i64().unwrap_or(0);
            json!({ "allow": count % 2 == 0, "now": snapshot["now"] })
        };
        let first = decide(&snapshot);
        let snapshot2 = Audit::open(&db)
            .expect("reopen2")
            .snapshot_json(7, "todo", 1234)
            .expect("snapshot2");
        assert_eq!(first, decide(&snapshot2), "同输入同决定（重启模拟）");
        assert_eq!(snapshot["state"]["state"]["count"], json!(2));
        assert_eq!(snapshot["now"], json!(1234));

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    /// #159 ② / C5 #148 决定 4：宿主提交线上的 `Audit` **没有** `pi.extension` 那条路。
    ///
    /// 装 / 卸 / 禁用 / 熔断的审计留在会话回放域之外：宿主路径必须明确报错（调用点
    /// 忽略错误也不许悄悄写进会话），而不是把生命周期历史搬进 `pi.ext` 旁边的 entry。
    #[test]
    fn c5_lifecycle_audit_is_not_written_through_the_host_sink() {
        struct RefuseSink;
        impl crate::sink::CommitSink for RefuseSink {
            fn commit(
                &self,
                _conversation: i64,
                _key: &CommitKey,
                _writes: Vec<StorageWrite>,
                _result_entry_id: i64,
            ) -> Result<CommitReceipt, pi_durable::StorageError> {
                panic!("生命周期审计不许走宿主提交线");
            }
            fn entries(&self, _conversation: i64) -> Result<Vec<Value>, pi_durable::StorageError> {
                Ok(Vec::new())
            }
            fn entry(&self, _id: i64) -> Result<Option<(Value, i64)>, pi_durable::StorageError> {
                Ok(None)
            }
            fn document(
                &self,
                _address: &Value,
            ) -> Result<Option<crate::sink::StoredDocumentView>, pi_durable::StorageError> {
                Ok(None)
            }
            fn mint_id(&self) -> Result<i64, pi_durable::StorageError> {
                Ok(1)
            }
        }
        struct RefuseFactory;
        impl crate::sink::SessionSinkFactory for RefuseFactory {
            fn sink_for(
                &self,
                _conversation: i64,
            ) -> Option<Arc<dyn crate::sink::CommitSink>> {
                Some(Arc::new(RefuseSink))
            }
        }

        let mut audit = Audit::with_host(Arc::new(RefuseFactory));
        assert!(
            audit
                .commit_event(AuditEvent::Install, "tool", "normal", "hash", &[], None)
                .is_err(),
            "宿主路径不许落 pi.extension"
        );
        assert!(
            audit.commit_section_removal("tool", "tools").is_err(),
            "宿主路径不许落 pi.extension.sections"
        );
        assert!(audit.latest_states().expect("states").is_empty());
    }
}
