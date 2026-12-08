//! 存储门面：提交、id 分配、会话与 entry 的扫描（上游 `storage/sqlite/storage.ts` 的 12b 部分）。
//!
//! ## 一次提交的四步
//!
//! 1. 在**一个** `BEGIN IMMEDIATE` 事务里读 `durable_metadata`（`next_id` / `next_seq`）；
//! 2. 校验 seq 单调：`next_seq` 必须大于库里已有的最大 seq（会话的 `commit_seq`、文档修订的
//!    `seq`）。倒退 = 明确失败，绝不「接着用一个旧号」（见 [`StorageError::SeqRegression`]）；
//! 3. 逐批检查（[`CommitState`]），通过的批盖 seq、攒进 [`PendingWrites`]；
//! 4. 一次写出去，**同一事务**里把 `durable_metadata.next_seq` / `next_id` 推上去。
//!
//! ## 回执在 `COMMIT` 之后
//!
//! `receive(index, seq)` 在事务提交**之后**才被调用 —— 上游同一条规矩：回执的语义是「已落盘」，
//! 在事务里回调会让调用方看到还没提交的东西。
//!
//! ## id 分配器
//!
//! [`Storage::mint_id`] 只在内存里推进，随**下一次**提交一起落盘（上游 `mintId` 就是这样）。
//! 于是「分配出去又没用」的 id 可能被再用一次 —— 但那个 id 从没离开过本进程，用它是安全的。
//! 一旦某个 id 进了 `record_ids`（哪怕记录后来被删），它**永远不会**再被分配：`next_id` 只会
//! 往前推，而且和 `record_ids` 的插入在同一个事务里。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};

use pi_chord::sqlite::{SqliteDatabase, SqliteExecutor, SqliteValue as Cell};

use super::commit::{
    resolve_copies, stored_batch, CommitResult, CommitState, ConversationQuery, PendingWrites,
    StoredBatch,
};
use super::documents::{materialize_cached, DocumentCache, DocumentPoint, StoredDocument};
use super::cursor::{cut_page, scan_start, Cursor, Page, ScanOrder};
use super::sqlite::rows::{parse_json, required_i64};
use super::sqlite::schema::SqliteSchema;
use super::writes::{DocumentContent, Refusal, Seq, StorageWrite};
use super::SqliteStore;

/// 提交事务的产出：新 seq 序列、第一处拒绝、候选 next_id、成批写入、会话级印章的推进
///（见 [`ConversationWorlds`]：哪一批写碰了哪条会话，摸不准就全作废）。
type CommitTxn = (
    Vec<Seq>,
    Option<Refusal>,
    i64,
    Vec<StoredBatch>,
    Vec<(super::commit::ConversationBump, Seq)>,
);
use crate::error::{Result, StorageError};
use crate::Id;

/// 一条 entry 扫描的过滤条件。
#[derive(Debug, Clone, Copy)]
pub struct EntryQuery {
    pub conversation_id: i64,
    pub min_entry_id: Option<i64>,
    pub max_entry_id: Option<i64>,
    pub order: Option<ScanOrder>,
}

/// 一份 nous 自己的库 + 提交语义。
pub struct Storage {
    store: SqliteStore,
    /// 内存里的下一个 id（提交时才落盘）。
    next_id: i64,
    /// 本次调用里已经取走的 id 的下界 —— 提交时 `next_id` 取它和库里的较大者。
    base_next_id: i64,
    /// `materialize(Current)` 的结果，按文档 id 存（`#25`）。有效性每次提交都在事务里对着库校准：
    /// 库是真相，缓存只是「上次算过的值」，不是第二份真相。
    cache: Mutex<DocumentCache>,
    /// `close()` 之后为 true。**这就是「关了」的全部状态**：没有连接池、没有重连、没有后台任务，
    /// 只有一个门闩（理由见 [`Storage::close`]）。
    closed: bool,
    /// 模拟一次「存储往返」要多久，见 [`Storage::set_commit_latency`]。默认 `None` = 不模拟。
    commit_latency: Option<std::time::Duration>,
    /// **世界印章**：最近一次真落库的 seq（没有提交过就是 0）。
    ///
    /// 决策区（[`crate::session::Session::commit_with`]）拿它当乐观并发的前置条件：
    /// 决策读世界时记下它，提交时比对 —— 不相等就说明这中间有别的提交落了库，
    /// 决策基于的世界已经不存在，整条决策作废（一个字都不写）。
    ///
    /// 只在 `commit` 真写了批（`seqs` 非空）之后推进：被拒的批 / 空批不改变世界。
    world: Seq,
    /// **会话级世界印章**：[`WorldStamp`] 的会话范围版（`#160` E 收尾）。
    ///
    /// `world` 是全库的：**任何**提交都会作废所有在飞决策的印章。多会话并发时（32 条轮次同
    /// 时收尾），彼此无关的提交会把对方的重试预算烧光，把本来能完成的轮次判死。这张表只记
    /// 「哪条会话被哪一批碰过」：决策区（final 边界 / 工具 gate）拿会话级印章，跨会话的提交
    /// 不再作废它。碰不到单条会话的写（会话域 / 任务域文档、解析不出的记录）作废**全部**
    /// 会话级印章（epoch 前进）—— 保守退化回全库语义，不丢失任何一致性。
    ///
    /// 与 `world` 一样只在内存里（进程内乐观并发的前置条件，不是持久事实）：印章只活在
    /// 一个进程的决策窗口内，重开进程后没有在飞决策，空表就是对的。
    conversation_worlds: RefCell<ConversationWorlds>,
}

/// [`Storage::world`] 的会话范围版：每条会话最后被碰的 seq + 一个「全作废」的 epoch。
///
/// epoch 只前进（取作废那一批的 seq）：任何拿过旧 epoch 印章的决策，提交时都会失配，
/// 与「这条会话被碰过」同一张表就能表达两种作废。
#[derive(Debug, Default)]
struct ConversationWorlds {
    epoch: Seq,
    seqs: HashMap<Id, Seq>,
}

impl Storage {
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path.as_ref();
        // #180：清掉杀在归档复印中途留下的半截临时件（`archives/gen-*.db.tmp`）。
        // 放在单写者拿到手之后、读元数据之前：此刻不可能还有人在写这一库。
        super::archive::purge_temps(path);
        let store = SqliteStore::open_writer(path)?;
        let (next_id, next_seq) = store.metadata()?;
        let next_id = next_id.parse::<i64>().map_err(|_| {
            StorageError::Shape(format!("durable_metadata.next_id is not a number: {next_id:?}"))
        })?;
        Ok(Self {
            store,
            next_id,
            base_next_id: next_id,
            cache: Mutex::new(DocumentCache::new()),
            closed: false,
            commit_latency: None,
            // `next_seq` 是「下一个要分配」的，所以「已提交的最后一个」是它减一。
            world: next_seq.saturating_sub(1),
            conversation_worlds: RefCell::new(ConversationWorlds::default()),
        })
    }

    pub fn open_read_only(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let store = SqliteStore::open_read_only(path)?;
        let (next_id, next_seq) = store
            .metadata()
            .map(|(next_id, next_seq)| (next_id.parse::<i64>().unwrap_or(1), next_seq))
            .unwrap_or((1, 0));
        Ok(Self {
            store,
            next_id,
            base_next_id: next_id,
            cache: Mutex::new(DocumentCache::new()),
            closed: false,
            commit_latency: None,
            world: next_seq.saturating_sub(1),
            conversation_worlds: RefCell::new(ConversationWorlds::default()),
        })
    }

    /// 给基准用：**模拟一次存储往返的延迟**（默认 `None`，即本地 SQLite 的真实代价）。
    ///
    /// 存在的理由只有一个：`docs/bench-commit.md` 的「group commit 前置基线」要回答
    /// 「如果一次提交的往返是 1 / 4 ms（远地后端），这条单写线每秒能跑几个 run」。本地
    /// SQLite 没有网络往返，`docs/bench-commit.md` 量到的单次提交是 0.08-0.2 ms 量级 ——
    /// 所以那组数字只能注入，不能等它自己出现。
    ///
    /// 位置是**提交整段之前**：设了之后每次 [`commit`](Self::commit) 先阻塞这么久再开事务。
    /// 与真实后端一致（往返与事务都在写线里，别人排队等），所以注入出来的就是「线被往返
    /// 占住」的效果。它**不是**语义开关：不改任何落库结果、不改 seq、不改回执时机；唯一
    /// 的用途是把「远地存储」这个假设变成可测量的数字。执行期间阻塞线程（真 SQLite 也是
    /// 阻塞调用，同一个形状）。
    pub fn set_commit_latency(&mut self, latency: Option<std::time::Duration>) {
        self.commit_latency = latency;
    }

    pub fn store(&self) -> &SqliteStore {
        &self.store
    }

    /// 活库路径。归档目录是它的同级 `archives/`（归位制见 docs/plugins.md）。
    pub fn db_path(&self) -> std::path::PathBuf {
        self.store.db_path()
    }

    /// #67：拿到同一个写连接，给归档的跨表 restore 用一个事务。
    pub(crate) fn store_mut(&mut self) -> &mut SqliteStore {
        &mut self.store
    }

    /// #64 + #67：真删一条会话及其全部从属行，墓碑改写成 `archived[id].purged=true`。
    /// 调用方（`purge_session`）必须先确认 `archived[id]` 存在（先归档）。
    ///
    /// 墓碑住在 session 作用域的单例文档里（和 names / pins / templates / selection /
    /// origins 同一份）。`record_ids` 不删：id 一旦铸出就永不复用（见模块顶部规矩），
    /// 删掉会让 `next_id` 重新分配同一个 id，撞上别处对旧 id 的引用。
    ///
    /// ## 两件事：只改自己那个键 + 走提交管线
    ///
    /// **① 墓碑只改 `archived` 与 `pins`。** 早先这里从 `documents.record`（**地址元数据**，
    /// 只有 `{id, kind, scope, createdAt}`）里读值，塞个 `archived` 再整份覆盖
    /// `document_revisions` —— 于是撕一条会话就把同一份文档里的 `names` / `pins` /
    /// `templates` / `selection` / `origins` 一起抹掉（线上事故：撕完原件，所有会话都没名字）。
    /// 现在和 `archive` / `restore` / `rename` / `pin` 同一条路：先把**当前值** materialize
    /// 出来，只改自己管的键，整份写回；`documents` 那行（含真实 `createdAt`）不动。
    ///
    /// **② 删行不自己开事务。** 这里只**造写**（[`StorageWrite::ConversationPurge`] +
    /// 墓碑 `DocumentChange`），落库交给 [`commit`](Self::commit) —— 事务边界、`DocumentCache`
    /// 失效、`publication` 与 observer 扇出本来就归它管。早先手搓事务时这三样都绕过去了：
    /// 撕掉的会话在缓存里还读得到，SSE 上也没有墓碑变化。
    pub fn purge_conversation(&mut self, id: Id, at: i64, gen: &str) -> Result<()> {
        let writes = self.purge_writes(id, at, gen)?;
        let result = self.commit(&[writes], |_, _| {})?;
        if let Some(refusal) = result.refused {
            return Err(StorageError::Shape(refusal.to_string()));
        }
        Ok(())
    }

    /// [`purge_conversation`](Self::purge_conversation) 的「造写」那一半：**只读不写**。
    ///
    /// 命令层要在同一个 `commit` 里带上别的写（比如以后要一起发通知），所以造写与落库分开。
    /// 返回的一批写是：
    ///
    /// - [`StorageWrite::ConversationPurge`]：真删活库行；
    /// - 墓碑 `DocumentChange`（`qrd3wh.sessions`：`archived[id]` 翻 `purged=true`、去掉置顶）；
    /// - 未读水位 `DocumentChange`（`qrd3wh.unread`：只删这一条 `marks` 键）。
    pub fn purge_writes(&mut self, id: Id, at: i64, gen: &str) -> Result<Vec<StorageWrite>> {
        self.ensure_open()?;
        // 当前值（base + delta 重放），不是 `documents.record` 那份地址元数据。
        let (existing_id, mut value) = super::archive::session_document(self)?;
        if !value.is_object() {
            value = json!({});
        }
        // #67：墓碑统一成 `archived[id] = {at, gen, purged:true}`。
        // 归档先写 purged:false，purge 只翻这一位（四态判据只看这一份墓碑）。
        let mut archived = value.get("archived").cloned().unwrap_or_else(|| json!({}));
        if !archived.is_object() { archived = json!({}); }
        archived[&id.to_string()] = json!({ "at": at, "gen": gen, "purged": true });
        value["archived"] = archived;
        if let Some(pins) = value.get_mut("pins") {
            if let Some(ids) = pins.get_mut("ids").and_then(Value::as_array_mut) {
                let key = id.to_string();
                ids.retain(|item| item.as_str() != Some(key.as_str()));
            }
            if let Some(requests) = pins.get_mut("requests").and_then(Value::as_object_mut) {
                requests.retain(|_, outcome| outcome.get("id").and_then(Value::as_i64) != Some(id));
            }
        }
        let mut writes = vec![StorageWrite::ConversationPurge { id }];
        writes.push(match existing_id {
            Some(doc_id) => StorageWrite::DocumentChange {
                id: doc_id,
                content: DocumentContent::Base { version: 1, value },
            },
            None => StorageWrite::DocumentCreate {
                id: self.mint_id()?,
                record: json!({
                    "id": self.next_id - 1,
                    "kind": "qrd3wh.sessions",
                    "scope": { "kind": "session" },
                }),
                content: DocumentContent::Base { version: 1, value },
            },
        });

        // 未读水位：同样读**值**，只删这一个键。
        let (unread_id, unread) = super::archive::session_document_of(self, "qrd3wh.unread")?;
        let mut unread = unread.unwrap_or_else(|| json!({}));
        if !unread.is_object() {
            unread = json!({});
        }
        if let Some(marks) = unread.get_mut("marks").and_then(Value::as_object_mut) {
            marks.remove(&id.to_string());
        }
        writes.push(match unread_id {
            Some(doc_id) => StorageWrite::DocumentChange {
                id: doc_id,
                content: DocumentContent::Base { version: 1, value: unread },
            },
            None => StorageWrite::DocumentCreate {
                id: self.mint_id()?,
                record: json!({
                    "id": self.next_id - 1,
                    "kind": "qrd3wh.unread",
                    "scope": { "kind": "session" },
                }),
                content: DocumentContent::Base { version: 1, value: unread },
            },
        });
        Ok(writes)
    }

    /// 这个 id 是否已经在 `record_ids` 里（entry / task / submission / document / revision 共用
    /// 一个命名空间，且删记录也不回收）。
    ///
    /// 起轮建 `pi.live` 时用它避开调用方给的候选 id —— 那个候选可能已经被同一轮早些时候写的
    /// 系统段 / 任务占掉了（`#159` 之后生产路径的候选来自准入时的整块保留，通常就在世）。
    pub fn id_in_use(&self, id: Id) -> Result<bool> {
        self.ensure_open()?;
        let row = self.store.db().get(
            &format!(
                "SELECT id FROM {} WHERE id = ?",
                self.store.schema().table("record_ids")
            ),
            &[Cell::Integer(id)],
        )?;
        Ok(row.is_some())
    }

    pub fn next_id(&self) -> i64 {
        self.next_id
    }

    /// 世界印章：最近一次真落库的 seq。决策区用它做乐观并发的前置条件
    /// （见 [`crate::session::Session::commit_with`]）。
    pub fn world(&self) -> Seq {
        self.world
    }

    /// 会话级世界印章（`#160` E 收尾）：返回 `(epoch, seq)`。`epoch` 一前进，所有旧印章全部
    /// 失配；`seq` 是这条会话最后被碰的那一批。没被碰过的会话是 `(0, 0)` —— 与拿印章时一样，
    /// 不会误杀。
    pub fn conversation_world(&self, conversation: Id) -> (Seq, Seq) {
        let worlds = self.conversation_worlds.borrow();
        (worlds.epoch, worlds.seqs.get(&conversation).copied().unwrap_or(0))
    }

    /// 取一**块**连续 id，返回首个（块是 `first .. first + count`）。
    ///
    /// 与 [`mint_id`](Self::mint_id) 同一条序列、同样**不落盘**：下一次 [`commit`](Self::commit)
    /// 会把水位推过整块（提交时候选水位从内存里的 `next_id` 起算），所以「先取号、再在同一次
    /// 提交里只写其中几个」就是一次**落库的保留** —— 库里别的写者拿不到块里剩下的号。
    /// `submit_message` 用它预留一整轮要用的 id（`#159`）。
    pub fn reserve_ids(&mut self, count: usize) -> Result<std::ops::Range<Id>> {
        self.ensure_open()?;
        // 同一份库可能被另一个 `Storage` 句柄写过（判据里的「两条会话共用一份库」、以及
        // 只读观察与写者并存的形状）：先把内存分配器抬到库里记的值，否则会铸出已经属于
        // 别人（entry / task / document）的 id。提交后台账仍取两边较大者。
        let (stored, _) = self.store.metadata()?;
        if let Ok(stored) = stored.parse::<i64>() {
            self.next_id = self.next_id.max(stored);
        }
        let first = self.next_id;
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        let end = first
            .checked_add(count)
            .filter(|end| *end < i64::MAX)
            .ok_or_else(|| StorageError::Shape("ID space is exhausted".to_string()))?;
        self.next_id = end;
        Ok(first..end)
    }

    /// 取一个 id。**不落盘**：跟着下一次 [`commit`](Self::commit) 一起推上去。
    pub fn mint_id(&mut self) -> Result<i64> {
        Ok(self.reserve_ids(1)?.start)
    }

    /// 关库：**之后每一次调用都明确失败**（[`StorageError::Closed`]），包括提交与取 id。
    ///
    /// ## 这里只有一个门闩，不是生命周期管理
    ///
    /// 上游 `StoreStorage.close()` 做三件事：拒绝新调用、等正在飞的提交走完、放掉声明。本库是
    /// **单进程 + 单写者**，flight 的等待由调用方本来的 `&mut self` 借阅保证（一次只能有一个提交
    /// 在跑），所以这里只剩第一件：置 [`Storage::closed`]，随后每个入口 `ensure_open()`。
    ///
    /// **`Drop` 仍然是收尾的正路**：不开 `close()` 时连接由 [`SqliteStore`] 的析构关掉，语义与这里
    /// 一样（SQLite 会自己关）。`close()` 存在的理由是「关掉之后还拿着这个值的代码必须报错」——
    /// 例如一个已经收摊的 `Session` 手里漏出来的 `Storage`，它的下一次提交该失败，而不是悄悄写进
    /// 一份已经交给别人的库。所以它**不消费 `self`**：消费掉 `self` 的写法根本测不到这条语义
    /// （上游那条案 `rejects every operation after close` 就是关完之后再调三个入口）。
    ///
    /// **重复调用返回 `Ok(())`**：已经关了就不是错误。
    pub fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.store.db_mut().close()?;
        Ok(())
    }

    /// 关过之后一切入口都走这里。`Ok` 之后调用方才继续。
    fn ensure_open(&self) -> Result<()> {
        if self.closed {
            return Err(StorageError::Closed);
        }
        Ok(())
    }

    /// 一次提交若干批，每批盖自己的 seq。第一段被拒的批到此为止，**前面通过的照常提交**。
    pub fn commit<F>(&mut self, batches: &[Vec<StorageWrite>], mut receive: F) -> Result<CommitResult>
    where
        F: FnMut(usize, Seq),
    {
        self.ensure_open()?;
        // 基准的往返注入（`set_commit_latency`）：在事务之前、在写线之内。默认是 `None`，
        // 这一行在线上就是一次分支预测。
        if let Some(latency) = self.commit_latency {
            std::thread::sleep(latency);
        }
        let schema = self.store.schema().clone();
        let base_next_id = self.next_id;

        let (seqs, refused, candidate_next_id, batches, conversation_bumps) =
            self.store.db_mut().transaction(
            |tx| -> Result<CommitTxn> {
                let (stored_next_id, mut next_seq) = read_metadata(tx, &schema)?;
                let floor = seq_floor(tx, &schema)?;
                // 负例二：seq 绝不倒退、绝不复用。
                if next_seq <= floor {
                    return Err(StorageError::SeqRegression { next_seq, floor });
                }
                let mut state = CommitState::read(tx, &schema, batches)?;
                let mut pending = PendingWrites::default();
                let mut seqs: Vec<Seq> = Vec::new();
                let mut stored: Vec<StoredBatch> = Vec::new();
                let mut refused: Option<Refusal> = None;
                let mut conversation_bumps: Vec<(super::commit::ConversationBump, Seq)> = Vec::new();
                let mut candidate_next_id = base_next_id.max(stored_next_id);
                for writes in batches {
                    let actions = match super::commit::prepare(writes)? {
                        Ok(actions) => actions,
                        Err(refusal) => {
                            refused = Some(refusal);
                            break;
                        }
                    };
                    if let Some(refusal) = state.check(writes, &actions)? {
                        refused = Some(refusal);
                        break;
                    }
                    let mut actions = actions;
                    // 复制要读源文档：每批结束都会 flush，所以此刻前面几批已经在库里了（上游
                    // `checkBatch` 的顺序：先写前面的，再解复制）。
                    if actions.values().any(|action| action.needs_copy()) {
                        if let Some(refusal) = resolve_copies(tx, &schema, &mut actions)? {
                            refused = Some(refusal);
                            break;
                        }
                    }
                    let seq = next_seq;
                    next_seq += 1;
                    // 会话级印章的推进必须看**落库前**的文档行（DocumentChange / Retire 只有
                    // id，会话要从行里的 scope 解；行马上就被本批写掉）。
                    let bump = super::commit::conversation_bump(tx, &schema, writes)?;
                    state.apply(writes, &actions, seq)?;
                    pending.add(writes, &actions, seq, &state)?;
                    // 这批要碰的文档：把缓存对着库校准（写锁在手上，校准与使用之间没人能插进来），
                    // 于是 delta 的「批前值」通常直接来自缓存，不必重放整条链（`#25`）。
                    let before =
                        super::documents::refresh(tx, &schema, &self.cache, &touched_documents(writes))?;
                    pending.flush(tx, &schema)?;
                    // 这批之后的值（publication 的 `value`）：缓存 + 本批 ops，同一条 apply。
                    let values =
                        super::documents::values_after_batch(tx, &schema, &self.cache, &actions, seq, &before)?;
                    seqs.push(seq);
                    stored.push(stored_batch(tx, &schema, writes, &actions, seq, &state, &values)?);
                    candidate_next_id = candidate_next_id.max(candidate_next_id_of(writes, base_next_id)?);
                    conversation_bumps.push((bump, seq));
                }
                pending.flush(tx, &schema)?;
                if !seqs.is_empty() {
                    write_metadata(tx, &schema, candidate_next_id.max(stored_next_id), next_seq)?;
                }
                Ok((seqs, refused, candidate_next_id, stored, conversation_bumps))
            },
        )?;

        self.base_next_id = self.base_next_id.max(candidate_next_id);
        self.next_id = self.next_id.max(candidate_next_id);
        if let Some(last) = seqs.last() {
            self.world = self.world.max(*last);
        }
        // 会话级印章只在真落库之后推进（与世界印章同一条纪律：被拒的批 / 空批不改变世界）。
        {
            let mut worlds = self.conversation_worlds.borrow_mut();
            for (bump, seq) in conversation_bumps {
                match bump {
                    super::commit::ConversationBump::One(conversation) => {
                        let slot = worlds.seqs.entry(conversation).or_insert(0);
                        *slot = (*slot).max(seq);
                    }
                    super::commit::ConversationBump::All => worlds.epoch = worlds.epoch.max(seq),
                }
            }
        }
        // `COMMIT` 已经返回：现在叫回执，落盘的东西才是「已落盘」。
        for (index, seq) in seqs.iter().enumerate() {
            receive(index, *seq);
        }
        Ok(CommitResult {
            stored: seqs.len(),
            refused,
            batches,
        })
    }

    /// 一条会话的记录。
    pub fn conversation(&self, id: i64) -> Result<Option<Value>> {
        self.ensure_open()?;
        let row = self.store.db().get(
            &format!("SELECT record FROM {} WHERE id = ?", self.schema().table("conversations")),
            &[Cell::Integer(id)],
        )?;
        row.as_ref().map(record_of).transpose()
    }

    /// 按 id 升/降序扫描会话，游标不透明。
    pub fn scan_conversations(
        &self,
        query: &ConversationQuery,
        limit: usize,
        cursor: Option<&Cursor>,
    ) -> Result<std::result::Result<Page<Value>, Refusal>> {
        self.ensure_open()?;
        let (order, after) = match scan_start(query.order, cursor, ScanOrder::Ascending) {
            Ok(start) => start,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let mut clauses = vec![match order {
            ScanOrder::Ascending => "id > ?",
            ScanOrder::Descending => "id < ?",
        }
        .to_string()];
        let mut params: Vec<Cell> = vec![Cell::Integer(after.unwrap_or(match order {
            ScanOrder::Ascending => -1,
            ScanOrder::Descending => i64::MAX,
        }))];
        if let Some(owner) = query.owner_conversation_id {
            clauses.push("owner_conversation_id = ?".to_string());
            params.push(Cell::Integer(owner));
        }
        if let Some(owner) = query.owner_task_id {
            clauses.push("owner_task_id = ?".to_string());
            params.push(Cell::Integer(owner));
        }
        params.push(Cell::Integer(limit as i64 + 1));
        let rows = self.store.db().all(
            &format!(
                "SELECT record FROM {} WHERE {} ORDER BY id {} LIMIT ?",
                self.schema().table("conversations"),
                clauses.join(" AND "),
                order.direction()
            ),
            &params,
        )?;
        let records = rows
            .iter()
            .map(record_of)
            .collect::<Result<Vec<Value>>>()?;
        Ok(Ok(cut_page(records, limit, order, |record| {
            record.get("id").and_then(Value::as_i64).unwrap_or(0)
        })))
    }

    /// 一条 entry 与它的 `commit_seq`。
    pub fn entry(&self, id: i64) -> Result<Option<(Value, Seq)>> {
        self.ensure_open()?;
        let row = self.store.db().get(
            &format!(
                "SELECT record, commit_seq FROM {} WHERE id = ?",
                self.schema().table("entries")
            ),
            &[Cell::Integer(id)],
        )?;
        let Some(row) = row else { return Ok(None) };
        let record = parse_json(row.get("record").and_then(Cell::as_str).unwrap_or("null"))?;
        let seq = row
            .get("commit_seq")
            .and_then(Cell::as_i64)
            .ok_or_else(|| StorageError::Shape("entry has no commit_seq".to_string()))?;
        Ok(Some((record, seq)))
    }

    /// 这个会话最新的一条**带终态**的 entry（`record.reason` 非 null）。
    ///
    /// 走 `entry_terminals_by_conversation` 这个 partial expression index：
    /// `... WHERE json_extract(record,'$.reason') IS NOT NULL ORDER BY id DESC LIMIT 1`。
    /// 只命中带 reason 的行，普通 entry 不进索引 —— abort 热路径上不再 O(n) 扫全会话。
    pub fn terminal_entry_in(&self, conversation_id: i64) -> Result<Option<Value>> {
        self.ensure_open()?;
        let row = self.store.db().get(
            &format!(
                "SELECT record FROM {} WHERE conversation_id = ? \
                 AND json_extract(record, '$.reason') IS NOT NULL \
                 ORDER BY id DESC LIMIT 1",
                self.schema().table("entries")
            ),
            &[Cell::Integer(conversation_id)],
        )?;
        let Some(row) = row else { return Ok(None) };
        let text = row
            .get("record")
            .and_then(Cell::as_str)
            .ok_or_else(|| StorageError::Shape("entry has no record".to_string()))?;
        parse_json(text).map(Some)
    }

    /// 一条 entry，**只在它于这个会话的 fork 链上看得见时**返回。
    ///
    /// 与 [`entry`](Self::entry) 的差别是「可见性」：`entry(id)` 是全局按 id 取（导入器与测试要它），
    /// 这一条问的是「这个会话的历史里有没有它」—— fork 点之后写在别的分支上的 entry 不在其中。
    /// 会话不存在 → [`StorageError::UnknownConversation`]。
    pub fn entry_in_conversation(&self, conversation_id: i64, id: i64) -> Result<Option<(Value, Seq)>> {
        self.ensure_open()?;
        let found = super::scans::visible_entry(self.store.db(), self.schema(), conversation_id, id)?;
        Ok(found.map(|(record, seq)| (record, seq as Seq)))
    }

    /// 这个会话的 fork 链上最新的、带 `head` 的那条 entry —— 一段历史的**真实下界**。
    ///
    /// `at_or_before` 给了就在那个 id（含）以下找。压缩/重置留下的 `head` 标记就是靠它定位的：
    /// 调用方拿 `minEntryId = marker.head` 去扫，才不会把已经压缩掉的正文再读一遍。
    pub fn find_latest_head_marker(
        &self,
        conversation_id: i64,
        at_or_before: Option<i64>,
    ) -> Result<Option<Value>> {
        self.ensure_open()?;
        super::scans::latest_head_marker(self.store.db(), self.schema(), conversation_id, at_or_before)
    }

    /// 一条会话（含它的 fork 祖先链）的 entry，按 id 升/降序，游标不透明。
    ///
    /// **不只是一条会话**：fork 出来的会话只存自己那一段，之前的历史住在父会话里。链怎么走、
    /// 两条方向为什么不对称，见 [`super::scans::scan_entry_chain`] 的模块文档。
    pub fn scan_entries(
        &self,
        query: &EntryQuery,
        limit: usize,
        cursor: Option<&Cursor>,
    ) -> Result<std::result::Result<Page<Value>, Refusal>> {
        self.ensure_open()?;
        super::scans::scan_entry_chain(self.store.db(), self.schema(), query, limit, cursor)
    }

    /// 一个会话的提交记录（`submissions.record`），按 id 升序。
    ///
    /// `request_id` 的幂等查找要走这条：`#22` 的 `POST /messages` 同一个 `requestId` 打两次
    /// 必须拿到同一条 submission（表里不建唯一索引的理由见 `docs/storage.md`）。
    pub fn submissions(&self, conversation_id: i64) -> Result<Vec<Value>> {
        self.ensure_open()?;
        let rows = self.store.db().all(
            &format!(
                "SELECT record FROM {} WHERE conversation_id = ? ORDER BY id",
                self.schema().table("submissions")
            ),
            &[Cell::Integer(conversation_id)],
        )?;
        rows.iter().map(record_of).collect()
    }

    /// 一个会话的任务记录（`tasks.record`），按 id 升序。状态是不透明 JSON，这里不解释。
    pub fn tasks(&self, conversation_id: i64) -> Result<Vec<Value>> {
        self.ensure_open()?;
        let rows = self.store.db().all(
            &format!(
                "SELECT record FROM {} WHERE conversation_id = ? ORDER BY id",
                self.schema().table("tasks")
            ),
            &[Cell::Integer(conversation_id)],
        )?;
        rows.iter().map(record_of).collect()
    }

    /// 会话里 id 最大的那条 entry（fork 不给 `entryId` 时用）。
    pub fn latest_entry_id(&self, conversation_id: i64) -> Result<Option<i64>> {
        self.ensure_open()?;
        latest_entry_id(self.store.db(), self.schema(), conversation_id)
    }

    /// 一份文档在 `at` 上的值。不存在 / 不在世 → `None`。
    ///
    /// `Current` 走缓存（[`materialize_cached`]）：命中与否**只看库里这份文档最新一条 revision
    /// 的 `seq`**，所以外部连接写过的文档会当场失效。`At(seq)` 永远重放，不缓存。
    pub fn materialize(&self, id: i64, at: DocumentPoint) -> Result<Option<StoredDocument>> {
        self.ensure_open()?;
        materialize_cached(self.store.db(), self.schema(), &self.cache, id, at)
    }

    /// 缓存里现在留了几份文档。**给判据用**：`#25` 要求上限机器可判（`tests/materialize_cache.rs`），
    /// 不然「不会永不释放」只能靠读代码。上限本身是 [`super::documents::CACHED_DOCUMENTS`]。
    pub fn cached_documents(&self) -> usize {
        super::documents::cache_len(&self.cache)
    }

    /// 这份文档现在在缓存里吗。**给判据用**：`#25` 的淘汰策略是 LRU，而 LRU 与 FIFO 只差一句
    /// 「命中是否推时间戳」—— 差别只有读得到它才能判。
    pub fn caches_document(&self, id: i64) -> bool {
        super::documents::caches_document(&self.cache, id)
    }

    /// 一条任务记录。`state` 是不透明 JSON：这一层不解释它，状态机的语义在调用方。
    pub fn task(&self, id: i64) -> Result<Option<Value>> {
        self.ensure_open()?;
        super::scans::task(self.store.db(), self.schema(), id)
    }

    /// 一条提交记录。
    pub fn submission(&self, id: i64) -> Result<Option<Value>> {
        self.ensure_open()?;
        super::scans::submission(self.store.db(), self.schema(), id)
    }

    /// `(conversationId, requestId)` 的幂等查找 —— `POST /messages` 的幂等键。
    pub fn submission_by_request(&self, conversation_id: i64, request_id: &str) -> Result<Option<Value>> {
        self.ensure_open()?;
        super::scans::submission_by_request(self.store.db(), self.schema(), conversation_id, request_id)
    }

    /// 按 id 升/降扫任务。过滤条件全是拆出来的索引列（`kind` 与 `request_id` 是编码体）。
    pub fn scan_tasks(
        &self,
        query: &super::scans::TaskQuery,
        limit: usize,
        cursor: Option<&Cursor>,
    ) -> Result<std::result::Result<Page<Value>, Refusal>> {
        self.ensure_open()?;
        super::scans::scan_tasks(self.store.db(), self.schema(), query, limit, cursor)
    }

    /// 按 id 升/降扫提交记录。
    pub fn scan_submissions(
        &self,
        query: &super::scans::SubmissionQuery,
        limit: usize,
        cursor: Option<&Cursor>,
    ) -> Result<std::result::Result<Page<Value>, Refusal>> {
        self.ensure_open()?;
        super::scans::scan_submissions(self.store.db(), self.schema(), query, limit, cursor)
    }

    /// 按**作用域**扫在世的文档（`key` 不参与）。
    pub fn scan_documents(
        &self,
        query: &super::scans::DocumentQuery,
        limit: usize,
        cursor: Option<&Cursor>,
    ) -> Result<std::result::Result<Page<Value>, Refusal>> {
        self.ensure_open()?;
        super::scans::scan_documents(self.store.db(), self.schema(), query, limit, cursor)
    }

    /// 按**地址**（`kind` + `scope` + `key`）精确找一份在世的文档。
    ///
    /// 与 [`scan_documents`](Self::scan_documents) 是两条独立的路：一个比五个索引列，一个比作用域
    /// 三列。混成一条就会出现「按地址找」返回一串候选，调用方还得自己挑。
    pub fn find_document(&self, address: &Value, at: DocumentPoint) -> Result<Option<Value>> {
        self.ensure_open()?;
        super::scans::find_document(self.store.db(), self.schema(), address, at)
    }

    /// 某个 revision 上的全文值（含 base + 到那个 seq 为止的 delta），只读。
    ///
    /// 与 [`materialize`](Self::materialize) 的 `At` 不同：这里允许 current-only 文档
    /// 读已经落库的 revision，给上层 documents 的 history/diff 用。
    pub fn revision_value(&self, id: i64, seq: Seq) -> Result<Option<StoredDocument>> {
        self.ensure_open()?;
        super::documents::revision_value(self.store.db(), self.schema(), id, seq)
    }

    /// 一份文档的修订序列：`(seq, revision_kind)`，seq 升序。
    ///
    /// 只读查询，给上层算历史 / 差异用；`kind` 只有 durable 自己的 `base` / `delta`，
    /// 不认识产品词。看某个 seq 上的值仍走 [`materialize`](Self::materialize)。
    pub fn revisions(&self, id: i64) -> Result<Vec<(Seq, String)>> {
        self.ensure_open()?;
        let rows = self.store.db().all(
            &format!(
                "SELECT seq, kind FROM {} WHERE document_id = ? ORDER BY seq ASC",
                self.schema().table("document_revisions")
            ),
            &[Cell::Integer(id)],
        )?;
        rows.iter()
            .map(|row| {
                let seq = row.get("seq").and_then(Cell::as_i64).ok_or_else(|| {
                    crate::StorageError::Shape("document_revisions.seq is not an integer".into())
                })?;
                let kind = row.get("kind").and_then(Cell::as_str).ok_or_else(|| {
                    crate::StorageError::Shape("document_revisions.kind is not text".into())
                })?;
                Ok((seq, kind.to_string()))
            })
            .collect()
    }

    /// 一份文档的记录（不重放内容）。
    pub fn document(&self, id: i64) -> Result<Option<Value>> {
        self.ensure_open()?;
        let row = self.store.db().get(
            &format!("SELECT record FROM {} WHERE id = ?", self.schema().table("documents")),
            &[Cell::Integer(id)],
        )?;
        row.as_ref().map(record_of).transpose()
    }

    fn schema(&self) -> &SqliteSchema {
        self.store.schema()
    }
}

fn record_of(row: &pi_chord::sqlite::SqliteRow) -> Result<Value> {
    parse_json(
        row.get("record")
            .and_then(Cell::as_str)
            .ok_or_else(|| StorageError::Shape("row has no record".to_string()))?,
    )
}

fn read_metadata(executor: &dyn SqliteExecutor, schema: &SqliteSchema) -> Result<(i64, Seq)> {
    let row = executor
        .get(
            &format!(
                "SELECT next_id, next_seq FROM {} WHERE singleton = 1",
                schema.table("durable_metadata")
            ),
            &[],
        )?
        .ok_or(StorageError::MissingMetadata)?;
    let next_id = row
        .get("next_id")
        .and_then(Cell::as_str)
        .ok_or(StorageError::MissingMetadata)?
        .parse::<i64>()
        .map_err(|_| StorageError::MissingMetadata)?;
    let next_seq = row
        .get("next_seq")
        .and_then(Cell::as_i64)
        .ok_or(StorageError::MissingMetadata)?;
    Ok((next_id, next_seq))
}

fn write_metadata(
    executor: &dyn SqliteExecutor,
    schema: &SqliteSchema,
    next_id: i64,
    next_seq: Seq,
) -> Result<()> {
    executor.run(
        &format!(
            "UPDATE {} SET next_id = ?, next_seq = ? WHERE singleton = 1",
            schema.table("durable_metadata")
        ),
        &[Cell::Text(next_id.to_string()), Cell::Integer(next_seq)],
    )?;
    Ok(())
}

/// 库里已有的最大 seq：会话的 `commit_seq` 与文档修订的 `seq` 取大者。
fn seq_floor(executor: &dyn SqliteExecutor, schema: &SqliteSchema) -> Result<Seq> {
    let row = executor
        .get(
            &format!(
                "SELECT
                    (SELECT COALESCE(MAX(commit_seq), 0) FROM {entries}) AS entry_floor,
                    (SELECT COALESCE(MAX(seq), 0) FROM {revisions}) AS revision_floor",
                entries = schema.table("entries"),
                revisions = schema.table("document_revisions")
            ),
            &[],
        )?
        .ok_or(StorageError::MissingMetadata)?;
    let entry_floor = row.get("entry_floor").and_then(Cell::as_i64).unwrap_or(0);
    let revision_floor = row.get("revision_floor").and_then(Cell::as_i64).unwrap_or(0);
    Ok(entry_floor.max(revision_floor))
}

/// 一批写碰到的文档 id（去重）：缓存只用得着这些。
fn touched_documents(writes: &[StorageWrite]) -> Vec<i64> {
    let mut ids: Vec<i64> = writes
        .iter()
        .filter_map(|write| match write {
            StorageWrite::DocumentCreate { id, .. }
            | StorageWrite::DocumentCopy { id, .. }
            | StorageWrite::DocumentChange { id, .. }
            | StorageWrite::DocumentRetire { id } => Some(*id),
            _ => None,
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// 一批写里最大的 id + 1，和库里的 `next_id` 取大者。
fn candidate_next_id_of(writes: &[StorageWrite], base: i64) -> Result<i64> {
    let mut candidate = base;
    for write in writes {
        if let Some((id, _)) = write.claim()? {
            candidate = candidate.max(id + 1);
        }
    }
    Ok(candidate)
}

/// 只读查询用得上的一条 helper：会话下的 entry id 上界。
pub fn latest_entry_id(executor: &dyn SqliteExecutor, schema: &SqliteSchema, conversation_id: i64) -> Result<Option<i64>> {
    let row = executor.get(
        &format!(
            "SELECT MAX(id) AS id FROM {} WHERE conversation_id = ?",
            schema.table("entries")
        ),
        &[Cell::Integer(conversation_id)],
    )?;
    Ok(row.and_then(|row| row.get("id").and_then(Cell::as_i64)))
}

/// `Value` 的 `id`（测试与调用方都要，别各自写一遍）。
pub fn id_of(record: &Value) -> Result<i64> {
    required_i64(record, "id")
}
