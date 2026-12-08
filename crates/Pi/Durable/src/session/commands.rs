//! `#22` 端点背后的三条**命令**：发消息 / 中止 / fork。
//!
//! ## 为什么住在 `session` 的子模块
//!
//! 三条命令都要「铸 id + 一次提交 + 把 publication 交给观察者」，而 id 分配器与提交锁都在
//! [`Session`] 里（`Storage::mint_id` 不落盘，必须和下一次提交在同一个事务里推进）。
//! 把这三步拆到端点层，等于让 `nous-server` 自己重做一遍提交语义 —— 那正是 `AGENTS.md`
//! §二 要避免的事。子模块能碰父模块的私有字段（`storage` / `observers`），但**不动
//! `Session` 的五个方法公开面**（`tests/session.rs` 扫源码钉着那张表）。
//!
//! ## 幂等不是「返回同一个 202 就行」
//!
//! `requestId` 的语义是**库里只有一条** submission。第二次打进来必须查到第一次那条，
//! 而不是又写一条再回同一个 id（那会让提交计数、未读、重放全部漂）。查找按
//! `conversationId + requestId`，走 [`Storage::submissions`]。
//!
//! ## 这些函数**不**做传输
//!
//! 返回值是给 `nous-server` 的普通结构；HTTP 状态码映射在端点层（404 / 409 / 400）。
//! 中止与 fork 的前置条件（会话存在、没有活跃任务）在这里判，因为它们是会话语义，
//! 不是 HTTP 语义。

use std::collections::{BTreeMap, BTreeSet};

use pi_chord::context::Context;
use pi_chord::watch::WatchEnd;
use serde_json::{json, Value};

use crate::actor::Actor;
use crate::harness::agent::AgentState;
use crate::harness::edits::{effective_edits, head_start};
use crate::harness::generation::LIVE_KIND;
use crate::storage::writes::{CopySource, StorageWrite};
use crate::tasks::generation::TRANSCRIPT_ENTRY_LIMIT;
use crate::types::{EntryRecord, TerminalReason};
use crate::{DocumentContent, DocumentPoint, DocumentQuery, Id, Storage, StorageError};

use super::session_document::{merge_session_document, session_scope_document, upsert_session_document};
use super::{publication_of, CommitPublication, Session, SessionEnd, SessionError};

/// 工具组不闭合时的一条缺口（#165 第 5 条）。**结构化**，不把 id 拼进中文串：
/// `callId` 是 provider 的调用 id，`selectedEntryId` 是这一批里选了的那一半，
/// `missingEntryId` 是同组必须一起选、但这一批缺的那一半。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolGroupGap {
    pub call_id: String,
    pub selected_entry_id: Id,
    pub missing_entry_id: Id,
}

impl std::fmt::Display for ToolGroupGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "entry {} (tool call {}) needs entry {} in the same batch",
            self.selected_entry_id, self.call_id, self.missing_entry_id
        )
    }
}

/// 命令失败。`Session` 是「会话已经不能用了」，另外四条是调用方要看到的语义错误。
#[derive(Debug)]
pub enum CommandError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    /// 400：工具调用组只选了一半（#165 第 5 条）。`gaps` 给机器读（Desk / #167 的 400 体），
    /// 不塞进 message 字符串里。
    IncompleteToolGroup { gaps: Vec<ToolGroupGap> },
    Session(SessionError),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandError::BadRequest(message)
            | CommandError::NotFound(message)
            | CommandError::Conflict(message) => f.write_str(message),
            CommandError::IncompleteToolGroup { gaps } => {
                write!(f, "tool call groups must be excluded or restored together: ")?;
                for (index, gap) in gaps.iter().enumerate() {
                    if index > 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{gap}")?;
                }
                Ok(())
            }
            CommandError::Session(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CommandError {}

impl From<StorageError> for CommandError {
    fn from(error: StorageError) -> Self {
        CommandError::Session(SessionError::Storage(error))
    }
}

impl From<SessionError> for CommandError {
    fn from(error: SessionError) -> Self {
        CommandError::Session(error)
    }
}

/// `POST /v1/sessions/:id/messages` 的入参。`content` 原样存（字符串或段落数组都行）。
#[derive(Debug, Clone)]
pub struct SubmitRequest {
    pub conversation: Id,
    pub content: Value,
    pub request_id: Option<String>,
}

/// 受理结果。`status` 现在是 `"queued"` —— 真正的生成由 harness 接手，端点只负责受理。
///
/// `assistant_entry_id` / `live_id` / `system_entry_id` 是**这一次受理为接下来那一轮预留的号**
/// （见 [`SubmitIds`]）。调用方按名字取，**不许再做 `entry_id + 2` 这种算术** —— 那套算术在
/// `#159` 之前是「没人认账的保留」，并发下必被下一条受理铸走。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitOutcome {
    pub submission_id: Id,
    /// 这条 submission 的 user entry。幂等命中且那条 submission 还没放置时是 `0`
    /// （`input/queued` 的合法形状里没有 `entry`，见下面的注释）—— 但整块保留照旧可用。
    pub entry_id: Id,
    /// 答案 entry 的候选号（`+2`）。工具轮 / 续跑仍由边界自己铸，取的是块外的号。
    pub assistant_entry_id: Id,
    /// `pi.live` 的候选号（`+3`）：起轮 `resolve_live_document` 直接用它建，库里保证是空的。
    pub live_id: Id,
    /// 本轮 `pi.system` 的第一条号（`+4`；段表重排时第二条是 `+5`）。
    pub system_entry_id: Id,
    pub status: String,
}

/// 一次受理在 id 序列上占的**整块**（`#159`）。
///
/// 偏移就是契约（`wire.md` 的 `pi.system` 那条写着 `entry id = entry_id + 4`）：
///
/// | 偏移 | 用途 |
/// |---|---|
/// | `+0` | user entry（`entry`） |
/// | `+1` | submission（`submission`） |
/// | `+2` | 答案 entry 的候选（`assistant_entry`） |
/// | `+3` | `pi.live` 的候选（`live`） |
/// | `+4` / `+5` | `pi.system`（段表重排时两条，`system_entry` 起的连续号） |
///
/// **为什么整块取号、只写两个**：`+2` 到 `+5` 的消费者都不在准入里（答案 entry 由 generation
/// 的边界铸，`pi.live` 由 [`resolve_live_document`] 建，`pi.system` 由端点层写）。从前它们是
/// **算术保留**：调用方自己算 `entry_id + 2`，库里没人认账，下一条受理正好把号铸走 —— 32 条并发
/// 对话下必然 `IdAlreadyBelongs`（`docs/pitfalls.md` 2026-12-17）。现在整块先取号，准入那一次提交
/// 把水位推过整块（[`Storage::reserve_ids`]），号就真是这一轮的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmitIds {
    pub entry: Id,
    pub submission: Id,
    pub assistant_entry: Id,
    pub live: Id,
    pub system_entry: Id,
}

impl SubmitIds {
    /// 一块占几个号：`+0..+5`（`system_entry` 之后还留一格给重排的第二条 `pi.system`）。
    pub const LEN: usize = 6;
    pub const ASSISTANT_OFFSET: Id = 2;
    pub const LIVE_OFFSET: Id = 3;
    pub const SYSTEM_OFFSET: Id = 4;

    /// 从 user entry 的 id 推出整块（偏移即契约）。**不给分配器动账**：调用方要么是刚取完号，
    /// 要么是在回一个已经保留过的号（幂等命中）。
    pub fn of_entry(entry: Id) -> Self {
        Self {
            entry,
            submission: entry + 1,
            assistant_entry: entry + Self::ASSISTANT_OFFSET,
            live: entry + Self::LIVE_OFFSET,
            system_entry: entry + Self::SYSTEM_OFFSET,
        }
    }

    /// 新受理：从 id 序列**一次取整块**。落库靠同一次提交（`Storage::reserve_ids` 的注释）。
    pub fn reserve(storage: &mut Storage) -> Result<Self, StorageError> {
        let first = storage.reserve_ids(Self::LEN)?.start;
        Ok(Self::of_entry(first))
    }
}

/// 受理一条输入：写一条 `pi.user` entry + 一条 `queued` submission，并**一次取走整轮要用的
/// id 块**（见 [`SubmitIds`]）。
///
/// `now` 是**注入的钟**（调用方的 `Clock::now_ms`）：真相层不读挂钟，user entry 的
/// 时间戳从这里进来（判据：同一口钟拨到不同毫秒，两条 entry 的时间戳跟着变）。
pub async fn submit_message(
    session: &Session,
    request: SubmitRequest,
    actor: &Actor,
    now: i64,
) -> Result<SubmitOutcome, CommandError> {
    if !valid_content(&request.content) {
        return Err(CommandError::BadRequest(
            "content must be a string or an array of content parts".to_string(),
        ));
    }
    let mut guard = session.storage.lock().await;
    let ids = {
        let storage = storage_mut(&mut guard)?;
        if storage.conversation(request.conversation)?.is_none() {
            return Err(CommandError::NotFound(format!(
                "session {} not found",
                request.conversation
            )));
        }

        // 幂等：同一条 requestId 已经受理过就原样返回它，**不再写第二条**。
        if let Some(request_id) = request.request_id.as_deref() {
            // 反向唯一：context edit 的回执锚不在 submissions 表里（与 `admit_locked` 同一条
            // `wire.md` 契约，见 #163 评审 P-2）。
            if context_edit_receipt_for(storage, request.conversation, request_id)?.is_some() {
                return Err(CommandError::BadRequest(format!(
                    "request {request_id} already identifies a submission of type context-edit"
                )));
            }
            if let Some(existing) = storage
                .submissions(request.conversation)?
                .into_iter()
                .find(|record| record.get("requestId").and_then(Value::as_str) == Some(request_id))
            {
                let entry = existing
                    .get("entry")
                    .and_then(Value::as_i64)
                    .unwrap_or_default();
                // 整块也回**第一次那一套**：id 不回收，那几号仍只为它留着。只有「还没放置」
                // （`input/queued` 没有 `entry`，见下面的注释）时不知道第一块从哪起 —— 这一轮
                // 现取一块（仍是一次取号 + 下一次提交落库，与新建那条路同一条规矩）。
                let ids = if entry != 0 {
                    SubmitIds::of_entry(entry)
                } else {
                    SubmitIds::reserve(storage)?
                };
                return Ok(SubmitOutcome {
                    submission_id: id_of(&existing)?,
                    entry_id: entry,
                    assistant_entry_id: ids.assistant_entry,
                    live_id: ids.live,
                    system_entry_id: ids.system_entry,
                    status: existing
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("queued")
                        .to_string(),
                });
            }
        }

        // 新受理：**一整块**一次取完（user entry / submission / 答案 entry / pi.live /
        // 两条 pi.system）。下面只写前两个，但同一次提交把水位推过整块 —— 剩下四个号不会
        // 被别的受理铸到（`#159`）。
        SubmitIds::reserve(storage)?
    };
    let SubmitIds {
        entry: entry_id,
        submission: submission_id,
        ..
    } = ids;

    let entry = json!({
        "id": entry_id,
        "conversationId": request.conversation,
        "kind": "pi.user",
        "model": [{
            "role": "user",
            "content": request.content,
            "timestamp": now,
        }],
        "actor": actor,
    });
    // `input/queued` 的合法形状里**没有** `entry`（`types::SubmissionFields::validate` 的
    // 矩阵：entry 要等 `placed` 才出现）。这里写 `entry` 会被提交拒绝 —— 那不是类型啰嗦，
    // 是「还没进转录」这个事实。
    let mut submission = json!({
        "id": submission_id,
        "conversationId": request.conversation,
        "type": "input",
        "status": "queued",
        "actor": actor,
    });
    if let Some(request_id) = request.request_id {
        submission["requestId"] = Value::String(request_id);
    }

    commit_and_publish(
        session,
        &mut guard,
        vec![
            StorageWrite::Entry(entry),
            StorageWrite::Submission(submission),
        ],
    )
    .await?;

    Ok(SubmitOutcome {
        submission_id,
        entry_id,
        assistant_entry_id: ids.assistant_entry,
        live_id: ids.live,
        system_entry_id: ids.system_entry,
        status: "queued".to_string(),
    })
}

/// `reset()` 的入参。
#[derive(Debug, Clone)]
pub struct ResetRequest {
    pub conversation: Id,
    /// 交接文本：`None` = 从零开始；`Some` = 带一段用户消息起新上下文。
    pub handoff: Option<String>,
    pub request_id: Option<String>,
}

/// `reset()` 的结果。空闲时直接落地（`done`），忙时排队（`queued`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetOutcome {
    pub submission_id: Id,
    /// 空闲落地时是新建的 `pi.reset` entry；排队时为 `None`。
    pub entry_id: Option<Id>,
    pub status: String,
}

/// `reset(handoff)`：开一个新上下文（spec §6 / README「Reset and Handoff」）。
///
/// - 空闲且没有排队项：直接追加一条 `head="self"` 的 `pi.reset` entry，submission 结算 `done`。
/// - 忙（`pi.live.run` 在）或已有排队项：写一条 `write/queued` submission 并把它排进 `pi.inbox`；
///   真正落地由 `pi.generation` 在工具轮的边界上做（当前 run 以 `reset` 结算）。
///
/// reset 是**一条 write**，不是一次生成：它本身不触发 run。
///
/// `now` 同 [`submit_message`]：注入的钟，handoff entry 的时间戳与准入共用的那一口。
pub async fn reset(
    session: &Session,
    request: ResetRequest,
    actor: &Actor,
    now: i64,
) -> Result<ResetOutcome, CommandError> {
    // reset 是**一条 write**（`head: "self"`），不是一次生成：走统一的 `admit` 准入。空闲且
    // 没有排队项时直接落地（`done`）；忙、或已有排队项时排进 `pi.inbox`，真正落地由
    // `pi.generation` 在工具轮 / final 边界上做（当前 run 以 `reset` 结算）。这条路径 A4 已经
    // 走通过，D1 把它的落地逻辑统一到 `admit` / `plan_boundary` 上，不再自开一套。
    let mut entry = json!({
        "kind": "pi.reset",
        "head": "self",
        "actor": actor,
    });
    if let Some(handoff) = request.handoff.as_deref() {
        entry["model"] = json!([{
            "role": "user",
            "content": handoff,
            "timestamp": now,
        }]);
    }
    let draft = crate::types::SubmissionDraft::Write {
        entry,
        request_id: request.request_id,
        notify: None,
    };
    let outcome = crate::harness::submissions::admit(session, request.conversation, &draft, now as u64)
        .await
        .map_err(reset_admission_error)?;
    Ok(ResetOutcome {
        submission_id: outcome.id,
        entry_id: outcome.entry,
        status: match outcome.status {
            crate::types::SubmissionStatus::Done => "done",
            crate::types::SubmissionStatus::Queued => "queued",
            crate::types::SubmissionStatus::Placed => "placed",
            crate::types::SubmissionStatus::Unanswered => "unanswered",
        }
        .to_string(),
    })
}

/// 把准入失败翻译成命令层的错误码（HTTP 映射在端点层）。
fn reset_admission_error(error: crate::harness::submissions::AdmissionError) -> CommandError {
    use crate::harness::submissions::AdmissionError;
    match error {
        AdmissionError::NotFound(id) => CommandError::NotFound(format!("session {id} not found")),
        AdmissionError::Busy(id) | AdmissionError::Idle(id) => {
            CommandError::Conflict(format!("conversation {id} is busy or idle"))
        }
        AdmissionError::BadRequest(message) => CommandError::BadRequest(message),
        AdmissionError::Session(error) => CommandError::Session(error),
    }
}

/// 按**地址**取这个会话当前在世的 `pi.live` 文档 id；没有在世的返回 `None`。
///
/// live 是会话级**单例**（上游 `tx.doc(LiveDoc, conversation)` 的语义）：每轮收尾只清
/// `generation`，**从不退役**，所以从第二轮起必须复用同一份文档 —— 再拿新 id 去
/// `DocumentCreate` 会被 `AddressAlreadyCurrent` 拒（那是「一个会话只能成功跑一轮」的根因）。
/// 这条读就是 get-or-create 的「get」半边，只读、不锁写者之外的任何状态。生产起轮走
/// [`resolve_live_document`]（get-or-create 一整跳、同一次提交里建），这里是诊断 / 只读视图用的
/// 同一个地址读，两条读的是同一份 `pi.live`。
pub async fn current_live_document(
    session: &Session,
    conversation: Id,
) -> Result<Option<Id>, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard
        .as_ref()
        .ok_or_else(|| CommandError::Conflict("session is closed".to_string()))?;
    let address = serde_json::json!({
        "kind": LIVE_KIND,
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let record = storage.find_document(&address, DocumentPoint::Current)?;
    Ok(record
        .as_ref()
        .and_then(|record| record.get("id"))
        .and_then(serde_json::Value::as_i64))
}

/// 取（或建）这条会话的 `pi.live` 文档 id：地址里有在世化身就复用；没有就在**同一次提交**里
/// 建一份，候选 id 已被占用时铸一个新 id。
///
/// `candidate == 0` 表示「没给候选」：直接铸一个新的（`0` 不是合法记录 id，也永不会被铸到）。
/// 触发器与 `#158` 之后的生产轮次走`0` 或准入保留的 `live_id`，两条都安全。
///
/// 为什么不是「调用方拿 `entry_id + 3` 当候选、轮次自己建」：起轮前还可能写系统段
/// （`pi.system`）和 generation 任务，它们会占掉候选 id；`DocumentCreate` 撞上已有记录会
/// 直接拒绝并把会话关掉。这里先把地址与 id 分配收敛到一个入口。
pub async fn resolve_live_document(
    session: &Session,
    conversation: Id,
    candidate: Id,
) -> Result<Id, CommandError> {
    let mut guard = session.storage.lock().await;
    let address = serde_json::json!({
        "kind": LIVE_KIND,
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let existing = {
        let storage = storage_mut(&mut guard)?;
        storage
            .find_document(&address, DocumentPoint::Current)?
            .and_then(|record| record.get("id").and_then(serde_json::Value::as_i64))
    };
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = {
        let storage = storage_mut(&mut guard)?;
        if candidate == 0 || storage.id_in_use(candidate)? {
            storage.mint_id()?
        } else {
            candidate
        }
    };
    let record = crate::harness::generation::live_record(id, conversation);
    commit_and_publish(
        session,
        &mut guard,
        vec![StorageWrite::DocumentCreate {
            id,
            record,
            content: crate::DocumentContent::Base {
                version: 0,
                value: serde_json::json!({}),
            },
        }],
    )
    .await?;
    Ok(id)
}

/// 读一条会话的 `pi.agent` 工具选择（`tools` / `modelTools`），spec §2.2 的工具面。
///
/// 这是 `conversation.agent()` 解出 `tools` / `callable` 的前半：存储选择读这里，注册表在
/// 调用方（`ToolSet` / `harness::agent::resolve`）。没有文档 = 全缺省（不是错）。
/// 只读：不建文档、不改任何东西。
pub async fn agent_state(session: &Session, conversation: Id) -> Result<AgentState, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard
        .as_ref()
        .ok_or_else(|| CommandError::Conflict("session is closed".to_string()))?;
    let address = json!({
        "kind": crate::harness::agent::AGENT_DOC_KIND,
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let Some(record) = storage.find_document(&address, DocumentPoint::Current)? else {
        return Ok(AgentState::default());
    };
    let Some(id) = record.get("id").and_then(Value::as_i64) else {
        return Ok(AgentState::default());
    };
    let Some(stored) = storage.materialize(id, DocumentPoint::Current)? else {
        return Ok(AgentState::default());
    };
    AgentState::from_json(&stored.value).map_err(CommandError::BadRequest)
}

/// 按 `(kind, key)` 取一个任务作用域里**在世**的文档（B4 #141 的 `NestedCallDoc` 读面）。
///
/// 只读。任务一终态它的任务域文档就退役了，所以调用方要在结算前读；`None` = 没有这份文档
/// （还没建 / 已经退役 / 这个任务没发过这次嵌套调用）。
pub async fn task_document(
    session: &Session,
    task: Id,
    kind: &str,
    key: &str,
) -> Result<Option<crate::StoredDocument>, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard
        .as_ref()
        .ok_or_else(|| CommandError::Conflict("session is closed".to_string()))?;
    let address = json!({
        "kind": kind,
        "scope": { "kind": "task", "taskId": task },
        "key": key,
    });
    let Some(record) = storage.find_document(&address, DocumentPoint::Current)? else {
        return Ok(None);
    };
    let Some(id) = record.get("id").and_then(Value::as_i64) else {
        return Ok(None);
    };
    storage
        .materialize(id, DocumentPoint::Current)
        .map_err(CommandError::from)
}

/// 取消结果。`tasks` 是这次被打上 `abortRequested` 的任务；`terminal_entry` 是终态那条 entry。
///
/// 两次取消返回**同一个结构**（同任务、同 entry id、同 reason），所以响应逐字节相等。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelOutcome {
    pub tasks: Vec<Id>,
    pub terminal_entry: Option<Id>,
}

/// 终止的形状对调用方（abort / 超时 / 扩展死）暴露的只有这三个字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelRequest {
    pub conversation: Id,
    pub reason: TerminalReason,
}

/// 唯一的取消实现：客户端 abort、内核超时、扩展进程死都调这里。
///
/// ## 一条通道、一个实现（S7）
///
/// 触发源只造 `CancelRequest`。token 的 `cancel()` 由本函数发起，落库也只在这里。
/// 全库唯一的 `abortRequested` 写点是 [`mark_abort_requested`]。
///
/// ## 事务与终态
///
/// 取消不打断事务：它**在事务结束之后**作为一条新提交落下。终态与它的正文写在
/// 同一条 entry、同一次提交里 —— 否则 kill -9 会切出「有正文无终态」。
///
/// ## 幂等
///
/// 已经有终态 entry 就原样返回（第一个写下的归因赢），不报错、不改写。
pub async fn cancel(
    session: &Session,
    request: CancelRequest,
) -> Result<CancelOutcome, CommandError> {
    // 唯一的取消动作：三个触发源共用这一个 handle（clone 出去仍是同一个 token）。
    // 后面落库的终态 entry 是这次取消的可见事实，不是第二套「取消实现」。
    session.cancellation.cancel();

    let mut guard = session.storage.lock().await;
    let (outcome, writes) = {
        let storage = storage_mut(&mut guard)?;
        if storage.conversation(request.conversation)?.is_none() {
            return Err(CommandError::NotFound(format!(
                "session {} not found",
                request.conversation
            )));
        }
        if let Some(existing) = terminal_entry(storage, request.conversation)? {
            return Ok(existing);
        }

        let tasks = live_task_ids(storage, request.conversation)?;
        // #70：真 provider 的轮次不建 task（它只在 durable 的 live 文档里留痕），
        // 所以「没有 task」不等于「没有正在跑的轮次」——有未收敛的 input submission
        // 就说明有一轮还活着，abort 必须停 token 并落终态，不能回 409 假装没事。
        let live_submissions = if tasks.is_empty() {
            let pending: Vec<Value> = storage
                .submissions(request.conversation)?
                .into_iter()
                .filter(|record| {
                    record.get("type").and_then(Value::as_str) == Some("input")
                        && matches!(
                            record.get("status").and_then(Value::as_str),
                            Some("queued") | Some("placed")
                        )
                })
                .collect();
            if pending.is_empty() {
                return Err(CommandError::Conflict(
                    "session has no running task to abort".to_string(),
                ));
            }
            pending
        } else {
            Vec::new()
        };
        let entry_id = storage.mint_id()?;
        // 终态与正文同一条 entry、同一次提交。若 pi.live 里已有落库的 partial，
        // 把它搬进来（并清 generation）—— 重连看到的是「有结局的一段文本」。
        let (body, clear) = terminal_body(storage, request.conversation)?;
        let mut writes = vec![StorageWrite::Entry(json!({
            "id": entry_id,
            "conversationId": request.conversation,
            "kind": "pi.assistant",
            "model": [body],
            "reason": request.reason.as_str(),
        }))];
        if let Some(write) = clear {
            writes.push(write);
        }
        for id in &tasks {
            let Some(mut task) = storage.task(*id)? else {
                continue;
            };
            mark_abort_requested(&mut task);
            writes.push(StorageWrite::Task(task));
        }
        // #70：submission 也必须跟着收敛，不能停在 queued。
        for record in &live_submissions {
            let mut record = record.clone();
            record["status"] = Value::String("unanswered".to_string());
            record["reason"] = Value::String(request.reason.as_str().to_string());
            writes.push(StorageWrite::Submission(record));
        }
        // D1 #150：会话 abort（Stop）撤回排队的用户输入 —— `onAbort: "keep"` 的留着，
        // 排队 write 一律留着等之后的边界（spec §6）。超时 / 扩展死 / 孤儿不是会话 abort，
        // 只让失败的那一轮结算自己的输入，inbox 原样留着。
        if request.reason == TerminalReason::UserCancel && !tasks.is_empty() {
            let (_, inbox_withdrawn) = crate::harness::submissions::withdraw_locked(
                storage,
                request.conversation,
                "aborted",
                true,
                0,
            )
            .map_err(|error| match error {
                crate::harness::submissions::AdmissionError::Session(error) => {
                    CommandError::Session(error)
                }
                other => CommandError::BadRequest(other.to_string()),
            })?;
            writes.extend(inbox_withdrawn);
        }
        (
            CancelOutcome {
                tasks,
                terminal_entry: Some(entry_id),
            },
            writes,
        )
    };
    commit_and_publish(session, &mut guard, writes).await?;
    Ok(outcome)
}

/// `POST /v1/sessions/:id/abort`：客户端触发源，只把语义翻成 `user_cancel` 后调 [`cancel`]。
pub async fn abort(session: &Session, conversation: Id) -> Result<CancelOutcome, CommandError> {
    cancel(
        session,
        CancelRequest {
            conversation,
            reason: TerminalReason::UserCancel,
        },
    )
    .await
}

/// 全库**唯一**的 `abortRequested` 写点。任务状态机是不透明 JSON（docs/storage.md §12.5），
/// 所以只改这一个标记，不碰 `state`。
fn mark_abort_requested(task: &mut Value) {
    task["abortRequested"] = Value::Bool(true);
}

/// 从 `pi.live.generation.message` 取已落库的正文，并生成一条清掉 `generation` 的写。
/// 没有 live / 没有 partial 时给一条空的 assistant 消息，不清任何文档。
fn terminal_body(
    storage: &Storage,
    conversation: Id,
) -> Result<(Value, Option<StorageWrite>), CommandError> {
    let documents = storage
        .scan_documents(
            &crate::DocumentQuery {
                scope: json!({ "kind": "conversation", "conversationId": conversation }),
                kind: Some(LIVE_KIND.to_string()),
                at: crate::DocumentPoint::Current,
            },
            10_000,
            None,
        )?
        .map_err(|refusal| CommandError::BadRequest(refusal.to_string()))?;
    for record in documents.items {
        let document_id = id_of(&record)?;
        let Some(doc) = storage.materialize(document_id, crate::DocumentPoint::Current)? else {
            continue;
        };
        let Some(message) = doc.value.get("generation").and_then(|g| g.get("message")) else {
            continue;
        };
        if message.is_null() {
            continue;
        }
        let mut body = message.clone();
        if let Some(object) = body.as_object_mut() {
            object.insert("stopReason".to_string(), json!("aborted"));
        }
        let current = pi_chord::delta::Revision::new(doc.version as u64);
        let mut draft = pi_chord::delta::draft::Draft::new(&doc.value, current);
        draft
            .remove(&[pi_chord::delta::Seg::key("generation")])
            .map_err(|error| CommandError::Session(SessionError::Shape(error.to_string())))?;
        let trusted = draft
            .prepare(current)
            .map_err(|error| CommandError::Session(SessionError::Shape(error.to_string())))?;
        let clear = StorageWrite::DocumentChange {
            id: document_id,
            content: DocumentContent::Delta {
                version: doc.version,
                ops: Value::Array(pi_chord::delta::codec::Encoder::new().encode(&trusted.into_ops())),
            },
        };
        return Ok((body, Some(clear)));
    }
    Ok((
        // #160 B：这条合成消息会进转录、被下一轮请求当上下文解析 —— 必须是完整的
        // `AssistantMessage` 形状（`api`/`provider`/`model`/`usage`/`timestamp` 缺一个，
        // 生产侧的请求装配就解析失败）。没有 partial 可搬时用零值占位。
        json!({
            "role": "assistant",
            "content": [],
            "api": "pi-messages",
            "provider": "",
            "model": "",
            "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                       "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 } },
            "stopReason": "aborted",
            "timestamp": 0,
        }),
        None,
    ))
}

/// 这个会话里最新的一条带终态的 entry；顺便还原当时的 tasks（幂等返回值）。
///
/// 热路径：SQL 直接走 partial index，`LIMIT 1`，不反序列化整条会话的 entry。
fn terminal_entry(
    storage: &Storage,
    conversation: Id,
) -> Result<Option<CancelOutcome>, CommandError> {
    let Some(record) = storage.terminal_entry_in(conversation)? else {
        return Ok(None);
    };
    let entry: EntryRecord = serde_json::from_value(record)
        .map_err(|error| CommandError::Session(SessionError::Shape(error.to_string())))?;
    // 幂等返回值不读 `abortRequested`：那个字段全库只有一处能碰（S7）。
    // 同一个会话第二次取消时，第一次打过标记的任务还在，按「还活着的」报回去
    // 与第一次逐字节相等（状态机由任务自己走，读它的标记就是第二处写语义）。
    let tasks = live_task_ids(storage, conversation)?;
    Ok(Some(CancelOutcome {
        tasks,
        terminal_entry: Some(entry.id),
    }))
}

fn live_task_ids(storage: &Storage, conversation: Id) -> Result<Vec<Id>, CommandError> {
    storage
        .tasks(conversation)?
        .into_iter()
        .filter(|task| !is_terminal(task))
        .map(|task| id_of(&task))
        .collect()
}

/// 接管窗口：**这一轮生成死了多久**（断点锚）距今超过它就是「上一辈子的事了」，
/// 按 `abandoned` 定稿。与「卡住 10 分钟」同口径（`DataManager/health.rs` 的 `STUCK_MS`，
/// 两层各自一个常量：kernel 不许依赖 app 层，抄的是**口径**不是代码）：
/// 太短 —— 一次慢重启（换盘、等网络）就把本可以续写的半截答案定稿成废弃；
/// 太长 —— 用户早就忘掉那次提问了，引擎却在开机时替它打字（还会白烧一次 provider 调用）。
///
/// 「死了多久」的锚是 live 文档的 `generation.startedAt`（起轮时写的墙钟），**不是**
/// 用户提问那条 entry 的时间戳：一次超过窗口的长生成在重启后会被后者误判成旧事。
/// 老文档（#113 之前写的 live）没有 `startedAt`，才回退到 entry 时间戳。
pub const TAKEOVER_WINDOW_MS: u64 = 10 * 60 * 1000;

/// 每次启动最多接管几条。超出的仍走 `abandoned`：启动时同时轰 N 个 provider 请求
/// 会把「开机」变成「开机 + 并发跑满」的雪崩（`docs/decisions.md` 2026-11-30 的 R7）。
pub const TAKEOVER_LIMIT: usize = 3;

/// 同一个会话最多接管几次（**含第一次接管**）。
///
/// 计数器的语义：`generation.attempt` 在接管时被写回 `attempt + 1`。原轮次是 `attempt = 1`，
/// 所以「已接管 k 次」等价于 `attempt == 1 + k`；允许再接管的判据是 `k < 3`，即
/// **`attempt <= 3`**（写成 `attempt < 3` 只能续 2 次，注释说 3 次 —— 那正是 review 抓到的
/// off-by-one）。到 3 还断，说明这一轮每次续写都崩在同一点（毒会话）—— 定稿 `abandoned`，
/// 否则每次开机都拿它去撞一次 provider。判据：`tests/cancel.rs` 的
/// `takeovers_are_capped_at_three_then_the_orphan_is_abandoned`。
pub const TAKEOVER_MAX_ATTEMPTS: u64 = 3;

/// 接管的三个旋钮：窗口、每次启动最多接几条、同一会话最多接管几次。
///
/// **默认值就是上面那三个常量**，`Default` 逐字等于产品语义 —— 装配根不给值就是今天的行为。
/// 存在的理由不是「做成设置项」，而是验收（#122）：判据 16 要验「续写接着写、不是从头重跑」，
/// 而慢 provider 会让重启落在 10 分钟窗口外，引擎**按设计**把断点定稿成 `abandoned`。
/// 把窗口做成可注入的，验收脚本才能让「重启」落在窗口里，而不必去等一个更快的 provider。
///
/// 边界：**只有装配根（`nous-server` 的 `main`）从环境读**，kernel 不读 env（与 `Clock` 同理）。
/// 它不许被当成产品旋钮 —— 用户侧没有这个配置项（`docs/decisions.md` 的反悔点）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakeoverLimits {
    pub window_ms: u64,
    pub takeover_limit: usize,
    pub max_attempts: u64,
}

impl Default for TakeoverLimits {
    fn default() -> Self {
        Self {
            window_ms: TAKEOVER_WINDOW_MS,
            takeover_limit: TAKEOVER_LIMIT,
            max_attempts: TAKEOVER_MAX_ATTEMPTS,
        }
    }
}

/// 启动扫描一页取多少条（会话 / 文档 / entry 三处同一个数）。
///
/// 撞到上限**必须打印**：截断不吭声的扫描就是「重启三次只多一条」这类假绿的温床。
const SCAN_LIMIT: usize = 10_000;

/// 一条「该接管」的断点。**只描述，不落 entry、不清 `generation`** —— 续写要 provider、
/// 要工具表，那是 app 层的事（kernel 零进程、零网络）。
#[derive(Debug, Clone, PartialEq)]
pub struct TakeoverPlan {
    pub conversation: Id,
    /// 原来那条 `input/queued` submission：续写复用它，`submissionId` 不变。
    pub submission: Id,
    /// `pi.live` 的文档 id（一个字都没生成时是新铸的，由轮次自己建文档）。
    pub live: Id,
    /// 终态 assistant entry 的 id。**现铸**，不是 `entry_id + 2` 那套隐式算术（R2）。
    pub entry_id: Id,
    /// 库里的半截回答（`pi.live.generation.message`）。`None` = 一个字都没生成（重跑整轮）。
    pub partial: Option<Value>,
    /// 原来那次的 attempt；续写用 `attempt + 1`。
    pub attempt: u64,
}

/// 一次启动扫描的账。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanOutcome {
    /// 这次补写了几条 `abandoned` 终态。
    pub abandoned: usize,
    /// 这次该接管的断点（窗口内、未超上限、不是毒会话）。
    pub takeover: Vec<TakeoverPlan>,
}

/// 启动扫描：整机崩 / 重启留下的孤儿。
///
/// 两条分支（#113）：
///
/// 1. **窗口内 + 未超上限 + 不是毒会话** → 只出 [`TakeoverPlan`]（不改 entry、不清
///    `generation`，把 live 原样留给续写那一轮）；顺手把 `generation.attempt` 写回
///    `attempt + 1` 当防抖计数器（这是唯一的写，且**不动半截回答**）。
/// 2. 其余 → 保持今天的语义：补一条 `reason:"abandoned"` 的终态 entry 并清 `generation`。
///
/// **幂等**：分支 2 先写终态 entry（first-wins）再清 `generation`，下次启动看不到
/// 「有正文无终态」的 live，就不会再补。连重启三次只多一条。
/// 分支 1 不写 entry，所以同一份断点会被**下一次启动**再看一次 —— 那正是 `attempt`
/// 计数器存在的理由（接管 [`TAKEOVER_MAX_ATTEMPTS`] 次之后转成 abandoned；旋钮见
/// [`TakeoverLimits`] —— 默认值就是这些常量，验收可注入）。
///
/// **世界 B**（没有 `generation.message`：`pi.live` 不存在，或它在但还没落过半截）也走
/// 接管：`partial = None`，等于重跑整轮（R9）。这里**不看**这个会话有没有 assistant 历史 ——
/// 「有历史 + submission 还 queued」曾经被一条 `!has_assistant` 判据整个跳过，于是既没人
/// 接管也没有人收敛，`busy()` 永远 true（review 抓到的洞）。
///
/// 进程熔断**不调这里** —— 那是 `extension_crash`，两件事（S6）。
///
/// ## 一条额外的收敛：状态 D
///
/// 「终态 entry 已落库、submission 还 `queued`」（重启落在两次提交之间）在库里长得像
/// 正常会话（有 `reason` 就跳过），今天永远不会被修。这里**只补一次 `settle_submission`**：
/// 不重跑、不写第二条 entry。它自己会加锁（不可重入），所以放在放锁之后做。
pub async fn scan_orphans(
    session: &Session,
    now_ms: u64,
    limits: TakeoverLimits,
) -> Result<ScanOutcome, CommandError> {
    let window_ms = limits.window_ms;
    let takeover_limit = limits.takeover_limit;
    let mut guard = session.storage.lock().await;
    let (writes, abandoned, takeover, settles) = {
        let storage = storage_mut(&mut guard)?;
        let conversations = storage
            .scan_conversations(
                &crate::ConversationQuery {
                    owner_conversation_id: None,
                    owner_task_id: None,
                    order: None,
                },
                SCAN_LIMIT,
                None,
            )?
            .map_err(|refusal| CommandError::BadRequest(refusal.to_string()))?;
        if conversations.next.is_some() {
            eprintln!(
                "pi-durable: 启动扫描被 {SCAN_LIMIT} 条会话截断，可能漏了更多会话的孤儿"
            );
        }
        let mut writes = Vec::new();
        let mut abandoned = 0usize;
        let mut takeover: Vec<TakeoverPlan> = Vec::new();
        let mut settles: Vec<(Id, Id)> = Vec::new();
        for conversation in conversations.items {
            let conversation_id = id_of(&conversation)?;
            // 候选的另一半：还没收敛的 input submission（没有它就没有「要续的那一轮」）。
            let pending = pending_input_submission(storage, conversation_id)?;
            if let Some(terminal) = terminal_entry(storage, conversation_id)? {
                // 状态 D：终态已经落了，只差把 submission 收口。
                if let (Some(entry), Some(submission)) = (terminal.terminal_entry, pending) {
                    if terminal_reason(storage, conversation_id)?.as_deref() == Some("done") {
                        settles.push((submission, entry));
                    }
                }
                continue;
            }
            let documents = storage
                .scan_documents(
                    &crate::DocumentQuery {
                        scope: json!({ "kind": "conversation", "conversationId": conversation_id }),
                        kind: Some(LIVE_KIND.to_string()),
                        at: crate::DocumentPoint::Current,
                    },
                    SCAN_LIMIT,
                    None,
                )?
                .map_err(|refusal| CommandError::BadRequest(refusal.to_string()))?;
            if documents.next.is_some() {
                eprintln!(
                    "pi-durable: 启动扫描被 {SCAN_LIMIT} 份 pi.live 文档截断，会话 {conversation_id} 可能漏了孤儿"
                );
            }
            // 断点的时间锚只能是墙钟：`documents.created_at` 是提交 seq（不是时间）。
            // 两个候选，**优先**后者：
            //
            // 1. 最新一条 entry 的 `model[].timestamp`（= 用户提问时刻，老语义，回退用）；
            // 2. live 文档的 `generation.startedAt`（= 这一轮**开始生成**的时刻，起轮时写）。
            //
            // 只看 1 的话，一次超过窗口（10 分钟）的长生成被重启就必判 abandoned ——
            // 那正是 #113 要接管的场景。entry 锚只在 `startedAt` 缺席（#113 之前写的
            // live）时才用；查询只在**有未收敛 submission** 时做，不是每个会话都扫。
            let entry_anchor = match pending {
                Some(_) => entry_time_anchor(storage, conversation_id)?,
                None => None,
            };
            let mut taken = false;
            let mut live_seen = false;
            for record in documents.items {
                let document_id = id_of(&record)?;
                let Some(doc) = storage.materialize(document_id, crate::DocumentPoint::Current)?
                else {
                    continue;
                };
                let Some(message) = doc.value.get("generation").and_then(|g| g.get("message"))
                else {
                    continue;
                };
                if message.is_null() {
                    continue;
                }
                live_seen = true;
                let attempt = doc
                    .value
                    .get("generation")
                    .and_then(|generation| generation.get("attempt"))
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
                let anchor = doc
                    .value
                    .get("generation")
                    .and_then(|generation| generation.get("startedAt"))
                    .and_then(Value::as_u64)
                    .or(entry_anchor);
                let in_window = anchor.is_some_and(|at| window_allows(at, now_ms, window_ms));
                let eligible = !taken
                    && in_window
                    && attempt <= limits.max_attempts
                    && takeover.len() < takeover_limit;
                // `in_window` 只有在算过锚时为真，而锚只在 `pending` 存在时算 —— 所以这里
                // 的 `Some` 是结构保证，不靠 `expect("checked above")` 那种非局部不变量
                // （review 的坏味道那一栏）。真没有 submission 时落下去走 `abandoned`。
                if let (true, Some(submission)) = (eligible, pending) {
                    taken = true;
                    takeover.push(TakeoverPlan {
                        conversation: conversation_id,
                        submission,
                        live: document_id,
                        entry_id: storage.mint_id()?,
                        partial: Some(message.clone()),
                        attempt,
                    });
                    if let Some(write) = attempt_bump(document_id, &doc, attempt)? {
                        writes.push(write);
                    }
                    continue;
                }
                let entry_id = storage.mint_id()?;
                let (body, clear) = terminal_body(storage, conversation_id)?;
                writes.push(StorageWrite::Entry(json!({
                    "id": entry_id,
                    "conversationId": conversation_id,
                    "kind": "pi.assistant",
                    "model": [body],
                    "reason": TerminalReason::Abandoned.as_str(),
                })));
                if let Some(write) = clear {
                    writes.push(write);
                }
                abandoned += 1;
            }
            // 世界 B：一个字都没生成（`pi.live` 不存在，或它在但没有 `generation.message`）。
            // 续写 = 重跑整轮（R9）：上下文就是转录，历史里有没有 assistant entry 不影响
            // 「这轮还没答」这个事实。
            //
            // **不要**再加「这个会话还没有 assistant entry」那道判据（review 抓到的洞）：
            // 有历史轮次、submission 却仍是 `queued` 的会话于是既不接管也不收敛，开机之后
            // 永远挂在 `queued`（`busy()` 永远 true）。道上的两种收敛互斥且已各就各位：
            // 终态已落库的走状态 D 的 `settle_submission`（上面那条），没有终态的走这里。
            let in_window = entry_anchor.is_some_and(|at| window_allows(at, now_ms, window_ms));
            let world_b = !live_seen && !taken && in_window && takeover.len() < takeover_limit;
            if let (true, Some(submission)) = (world_b, pending) {
                takeover.push(TakeoverPlan {
                    conversation: conversation_id,
                    submission,
                    live: storage.mint_id()?,
                    entry_id: storage.mint_id()?,
                    partial: None,
                    attempt: 1,
                });
            }
        }
        (writes, abandoned, takeover, settles)
    };
    if !writes.is_empty() {
        commit_and_publish(session, &mut guard, writes).await?;
    }
    drop(guard);
    // 状态 D 的收敛：`settle_submission` 自己加锁（不可重入），所以只能在放锁之后。
    for (submission, answer) in settles {
        settle_submission(session, submission, answer).await?;
    }
    Ok(ScanOutcome {
        abandoned,
        takeover,
    })
}

/// 这个会话**有没有未收敛的 input submission**，有就给出它的 id。
///
/// 与 [`has_pending_submission`] 同一条判据，但**不自己加锁**（R4：`scan_orphans` 已经
/// 持着那把不可重入的锁，调那个函数会当场挂住）。
fn pending_input_submission(
    storage: &Storage,
    conversation: Id,
) -> Result<Option<Id>, CommandError> {
    for record in storage.submissions(conversation)? {
        if record.get("type").and_then(Value::as_str) != Some("input") {
            continue;
        }
        if matches!(
            record.get("status").and_then(Value::as_str),
            Some("queued") | Some("placed")
        ) {
            return id_of(&record).map(Some);
        }
    }
    Ok(None)
}

/// 最新一条 entry 的时间戳（epoch ms）—— 接管窗口的**回退锚**（见 [`TAKEOVER_WINDOW_MS`]）。
///
/// 只在 live 文档没有 `generation.startedAt` 时用。**不能用 `transcript::entries_in`**：
/// 它自己会加锁（R4）。
fn entry_time_anchor(storage: &Storage, conversation: Id) -> Result<Option<u64>, CommandError> {
    let page = storage
        .scan_entries(
            &crate::EntryQuery {
                conversation_id: conversation,
                min_entry_id: None,
                max_entry_id: None,
                order: Some(crate::storage::cursor::ScanOrder::Descending),
            },
            SCAN_LIMIT,
            None,
        )?
        .map_err(|refusal| CommandError::BadRequest(refusal.to_string()))?;
    if page.next.is_some() {
        eprintln!(
            "pi-durable: 断点锚只看了最近 {SCAN_LIMIT} 条 entry（会话 {conversation}），更早的时间戳没读到"
        );
    }
    Ok(page.items.iter().find_map(|entry| {
        entry
            .get("model")
            .and_then(Value::as_array)
            .and_then(|models| models.last())
            .and_then(|model| model.get("timestamp"))
            .and_then(Value::as_u64)
    }))
}

/// 窗口判定：锚（这一轮开始生成 / 用户提问的时刻）距今有没有超过窗口。
///
/// **没有时间锚就不接管** —— 那条判断在调用点（`is_some_and`）：判不了的事按 `abandoned`
/// 走，不猜。
fn window_allows(anchor_ms: u64, now_ms: u64, window_ms: u64) -> bool {
    now_ms.saturating_sub(anchor_ms) <= window_ms
}

/// 接管前把 `generation.attempt + 1` 写回 live —— 防抖计数器（不动 `message`）。
fn attempt_bump(
    document_id: Id,
    doc: &crate::StoredDocument,
    attempt: u64,
) -> Result<Option<StorageWrite>, CommandError> {
    let Some(generation) = doc.value.get("generation") else {
        return Ok(None);
    };
    let mut next: crate::harness::live::LiveGeneration =
        serde_json::from_value(generation.clone())
            .map_err(|error| CommandError::Session(SessionError::Shape(error.to_string())))?;
    next.attempt = attempt.saturating_add(1);
    let write = crate::harness::generation::generation_change(document_id, doc, Some(&next))
    .map_err(|error| CommandError::Session(SessionError::Shape(error.to_string())))?;
    Ok(Some(write))
}

/// 终态 entry 的 `reason`（只有 `done` 才补 settle：别的原因可能本来就没答上）。
fn terminal_reason(
    storage: &Storage,
    conversation: Id,
) -> Result<Option<String>, CommandError> {
    Ok(storage
        .terminal_entry_in(conversation)?
        .and_then(|record| record.get("reason").and_then(Value::as_str).map(str::to_string)))
}

/// `POST /v1/sessions/:id/fork` 的入参。`at == None` 表示从最后一条 entry 分叉。
#[derive(Debug, Clone)]
pub struct ForkRequest {
    pub conversation: Id,
    pub at: Option<Id>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkOutcome {
    pub id: Id,
    pub at: Id,
}

/// `POST /v1/sessions/:id/fork`：开一条带 `parent: {conversationId, at}` 的新会话。
///
/// **名字不给就是空串**（`wire.md`：本库不生成默认名）。给了名字就并进 session 作用域
/// 那份单例 `qrd3wh.sessions` 的 `names` 表（和 create/rename 同一条路）：该地址只允许一个
/// 在世化身，再 DocumentCreate 会以地址冲突失败。空闲才允许分叉：正在跑的会话分出去，
/// 两个会话会共享同一条还在写的生成态。
pub async fn fork(session: &Session, request: ForkRequest) -> Result<ForkOutcome, CommandError> {
    let mut guard = session.storage.lock().await;
    let (id, at, writes) = {
        let storage = storage_mut(&mut guard)?;
        if storage.conversation(request.conversation)?.is_none() {
            return Err(CommandError::NotFound(format!(
                "session {} not found",
                request.conversation
            )));
        }
        if storage
            .tasks(request.conversation)?
            .iter()
            .any(|task| !is_terminal(task))
        {
            return Err(CommandError::Conflict(
                "session is busy; fork after it settles".to_string(),
            ));
        }

        let at = match request.at {
            Some(at) => at,
            None => storage
                .latest_entry_id(request.conversation)?
                .unwrap_or_default(),
        };
        let id = storage.mint_id()?;
        let record = json!({
            "id": id,
            "parent": { "conversationId": request.conversation, "at": at },
        });

        let mut writes = vec![StorageWrite::Conversation(record)];
        // #145（C2）：父会话的 conversation 文档按各自的 fork 策略复制到子会话。
        // `asOf` 拿分叉点那条 entry 所属提交处的值（spec §3.7），`current` 拿父当前值，
        // `initial` 不复制（子会话首次访问时才由定义造）。`pi.ext`（扩展状态）就是靠这条
        // 让子会话从分叉点的状态起走、父后续改动不泄漏。
        let mut document_copies = fork_document_writes(storage, request.conversation, id, at)?;
        writes.append(&mut document_copies);
        let name = request.name.unwrap_or_default();
        if !name.is_empty() {
            // 同 create/rename：改单例文档的 names 一个键，pins / origins 等别的键原样留着。
            let mut document_writes =
                merge_session_document(storage, NAMES_KIND, "names", |names| {
                    names[id.to_string()] = json!(name);
                })?;
            writes.append(&mut document_writes);
        }
        (id, at, writes)
    };

    commit_and_publish(session, &mut guard, writes).await?;
    Ok(ForkOutcome { id, at })
}

/// 分叉时的文档复制写（spec §3.7）。
///
/// 只碰父会话**当前在世**的 conversation 作用域文档；每份按记录里的 `fork` 策略：
/// - `asOf`：复制父在该 `at` entry 所属提交处（`DocumentPoint::At(seq)`）的值；
/// - `current`：复制父当前的值；
/// - `initial`：不复制（子会话首次访问时由定义造）。
///
/// 源在该点读不到（已退役 / 尚无历史）就跳过 —— 不拿一个读不到的值硬塞进复制批次，
/// 那会让整批被 `resolve_copies` 拒掉。子记录保留 `kind` / `key` / `history` / `fork`，
/// 只换 `id` 与 `scope`，`createdAt` / `retiredAt` 交给提交盖章。
fn fork_document_writes(
    storage: &mut Storage,
    parent: Id,
    child: Id,
    at: Id,
) -> Result<Vec<StorageWrite>, CommandError> {
    let query = DocumentQuery {
        scope: json!({ "kind": "conversation", "conversationId": parent }),
        kind: None,
        at: DocumentPoint::Current,
    };
    let page = storage
        .scan_documents(&query, 100_000, None)?
        .map_err(|refusal| CommandError::Conflict(format!("scan refused: {refusal:?}")))?;

    // `asOf` 的点是 `at` 那条 entry 所属提交的 seq（文档状态在“包含 E 的提交”末尾）。
    let at_seq = if at > 0 {
        storage.entry(at)?.map(|(_, seq)| seq)
    } else {
        None
    };

    let mut writes = Vec::new();
    for record in page.items {
        let Some(fork) = record.get("fork").and_then(Value::as_str) else {
            continue;
        };
        let point = match fork {
            "initial" => continue,
            "current" => DocumentPoint::Current,
            "asOf" => {
                let Some(seq) = at_seq else { continue };
                DocumentPoint::At(seq)
            }
            _ => continue,
        };
        let Some(source_id) = record.get("id").and_then(Value::as_i64) else {
            continue;
        };
        // 源在该点读不到就不复制（退役 / 尚无 base）。读不到硬复制会让整批被拒。
        if storage.materialize(source_id, point)?.is_none()
        {
            continue;
        }
        let new_id = storage.mint_id()?;
        let mut child_record = record.clone();
        child_record["id"] = json!(new_id);
        child_record["scope"] = json!({ "kind": "conversation", "conversationId": child });
        if let Some(object) = child_record.as_object_mut() {
            object.remove("createdAt");
            object.remove("retiredAt");
        }
        writes.push(StorageWrite::DocumentCopy {
            id: new_id,
            record: child_record,
            source: CopySource {
                id: source_id,
                at: point,
            },
        });
    }
    Ok(writes)
}

// ---------------------------------------------------------------------------
// #47：rename / read / unread；#74：origins
//
// 四种读写都走 `commit_and_publish` / 同一 Session 的存储引用（只读扫描），不另开第二条
// Storage。名字 / 置顶 / 血缘住在同一份 `qrd3wh.sessions` 文档里，水位单独一份；键是会话 id。
// ---------------------------------------------------------------------------

const NAMES_KIND: &str = "qrd3wh.sessions";
const UNREAD_KIND: &str = "qrd3wh.unread";

/// `POST /v1/sessions/:id/pin` 的入参。`request_id` 是必填的幂等锚。
#[derive(Debug, Clone)]
pub struct PinRequest {
    pub conversation: Id,
    pub pinned: bool,
    pub request_id: String,
}

/// 置顶回执，同时也是存进 `pins.requests` 的锚值。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinOutcome {
    pub id: Id,
    pub pinned: bool,
    pub changed: bool,
    pub request_id: String,
    pub version: i64,
}

/// 每个会话保留的最近锚数。按 version 淘汰旧的。
const PIN_ANCHOR_LIMIT: usize = 50;

/// 置顶/取消置顶：读 pins → 判幂等 → 算回执 → 一次提交 + 广播。
///
/// 状态住在 `qrd3wh.sessions` 的 `pins` 键里：`{ ids, requests }`。整份文档用 base
/// 覆盖写（同 rename 的 `upsert_session_document`），`names` 必须原样保留。
pub async fn set_pin(session: &Session, request: PinRequest) -> Result<PinOutcome, CommandError> {
    let mut guard = session.storage.lock().await;
    let (writes, outcome) = {
        let storage = storage_mut(&mut guard)?;
        if storage.conversation(request.conversation)?.is_none() {
            return Err(CommandError::NotFound(format!(
                "session {} not found",
                request.conversation
            )));
        }
        let (existing_id, existing) = session_scope_document(storage, NAMES_KIND)?;
        let mut value = existing.unwrap_or_else(|| json!({}));
        if !value.is_object() {
            value = json!({});
        }
        let mut pins = value.get("pins").cloned().unwrap_or_else(|| json!({}));
        if !pins.is_object() {
            pins = json!({});
        }
        let mut ids: Vec<String> = pins
            .get("ids")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let mut requests = pins
            .get("requests")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        // 幂等锚：重放第一次的回包，不落新提交、不涨版本。
        if let Some(previous) = requests.get(&request.request_id) {
            if let Ok(outcome) = serde_json::from_value::<PinOutcome>(previous.clone()) {
                return Ok(outcome);
            }
        }

        let version = requests
            .values()
            .filter_map(|value| value.get("version").and_then(Value::as_i64))
            .max()
            .unwrap_or_default()
            + 1;
        let key = request.conversation.to_string();
        let present = ids.iter().any(|id| id == &key);
        let changed = if request.pinned {
            if present {
                false
            } else {
                ids.insert(0, key);
                true
            }
        } else if present {
            ids.retain(|id| id != &key);
            true
        } else {
            false
        };
        let outcome = PinOutcome {
            id: request.conversation,
            pinned: request.pinned,
            changed,
            request_id: request.request_id.clone(),
            version,
        };
        let stored = serde_json::to_value(&outcome).map_err(|error| {
            CommandError::Session(SessionError::Shape(error.to_string()))
        })?;
        requests.insert(request.request_id.clone(), stored);
        while requests.len() > PIN_ANCHOR_LIMIT {
            let oldest = requests
                .iter()
                .filter_map(|(id, value)| {
                    value
                        .get("version")
                        .and_then(Value::as_i64)
                        .map(|version| (version, id.clone()))
                })
                .min()
                .map(|(_, id)| id);
            let Some(oldest) = oldest else { break };
            requests.remove(&oldest);
        }
        pins["ids"] = json!(ids);
        pins["requests"] = Value::Object(requests);
        value["pins"] = pins;
        let writes = upsert_session_document(storage, NAMES_KIND, existing_id, value)?;
        (writes, outcome)
    };
    drop(guard);
    commit_and_publish_with_new_guard(session, writes).await?;
    Ok(outcome)
}
const NAME_MAX_LEN: usize = 120;

/// `POST /v1/sessions/:id/rename` 的结果（回包就是生效值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamedOutcome {
    pub id: Id,
    pub name: String,
}

/// `POST /v1/read/:id` 的回执。`read_at` 是 epoch 毫秒；水位只进不退。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkReadOutcome {
    pub id: Id,
    pub read_at: i64,
    pub unread: u64,
}

/// 会话改名：trim、空串拒绝、最长 120（旧引擎语义）。
///
/// 名字住在 `qrd3wh.sessions` 的 `names` 表里 —— `render_sessions` 合并所有这种文档的
/// names。session 作用域的同地址文档只有一份在世化身，内容用整份 base 覆盖。
pub async fn rename_session(
    session: &Session,
    id: Id,
    raw_name: &str,
) -> Result<RenamedOutcome, CommandError> {
    let name = raw_name.trim();
    if name.is_empty() {
        return Err(CommandError::BadRequest("name 是空的".to_string()));
    }
    let name = name.chars().take(NAME_MAX_LEN).collect::<String>();
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    if storage.conversation(id)?.is_none() {
        return Err(CommandError::NotFound(format!("session {id} not found")));
    }
    // 只替换 names 的一个键，整份值（pins / archived / 旧键）原样写回。
    let writes = merge_session_document(storage, NAMES_KIND, "names", |names| {
        names[id.to_string()] = json!(name);
    })?;
    drop(guard);
    commit_and_publish_with_new_guard(session, writes).await?;
    Ok(RenamedOutcome { id, name })
}

/// 一次触发器点火的血缘。住在 `qrd3wh.sessions` 的 `origins` 键里，键是会话 id
/// （与 names / pins 同一份文档，同一条写者）。`forced` 只记手动 launch —— 本库不写它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginRecord {
    pub id: Id,
    pub ultimate: String,
    pub trigger: String,
    pub at: i64,
    pub forced: bool,
}

/// 记一次点火的血缘：**与点火时的 conversation 创建 / submit 经同一个 `Session`**，
/// 这里只产出一批写；调用方把它并进同一批提交（跨库补偿由应用层负责顺序）。
pub fn origin_writes(storage: &mut Storage, origin: &OriginRecord) -> Result<Vec<crate::StorageWrite>, CommandError> {
    let value = json!({
        "id": origin.id,
        "ultimate": origin.ultimate,
        "trigger": origin.trigger,
        "at": origin.at,
        "forced": origin.forced,
    });
    Ok(merge_session_document(storage, NAMES_KIND, "origins", |origins| {
        origins[origin.id.to_string()] = value;
    })?)
}

/// 经同一个 `Session` 记一次血缘（独立提交；点火已经成功落账，这一步只是补投影）。
pub async fn record_origin(session: &Session, origin: OriginRecord) -> Result<(), CommandError> {
    let mut guard = session.storage.lock().await;
    let writes = origin_writes(storage_mut(&mut guard)?, &origin)?;
    drop(guard);
    commit_and_publish_with_new_guard(session, writes).await?;
    Ok(())
}

/// 调度器一拍：把「下一拍」的等待写成一条 `sleeping` 任务（`kind = nous.dispatcher.tick`）。
///
/// **同一台调度器只有一行**（对齐上游 `sleepUntil` → `tx.setTask` 的形状）：找到自己那条
/// tick 记录就**原地改**（`tasks.id` 的 upsert 语义，行数不涨），没有才铸一个新 id。
///
/// 早先每拍 `mint_id` 插一条新行：5 秒一拍、只增不删 —— 线上 7.5 天积了 13 万行 / 28 MB，
/// 而读路径是全库导出（`ImportedStore::read`），于是接口从毫秒级涨到 5 秒。心跳只该是
/// 「一个固定的位置」，不该是「一本流水账」。
///
/// 铸新 id 的规矩照旧：**id 必须由 `Storage::mint_id` 铸造**（`record_ids` 全库唯一，拿拍号
/// 当 id 会撞上真实会话 / 文档 / entry）。拍号住在调用方给的 `input.seq` 里，不占 id。
pub async fn arm_sleeping_tick(session: &Session, mut record: Value) -> Result<Id, CommandError> {
    const TICK_KIND: &str = "nous.dispatcher.tick";
    let mut guard = session.storage.lock().await;
    let existing = {
        let storage = storage_mut(&mut guard)?;
        let query = crate::storage::scans::TaskQuery {
            conversation_id: Some(0),
            kind: Some(TICK_KIND.to_string()),
            // 取**最新**那条（id 降序）：旧库里可能还躺着单行化之前的历史心跳，
            // 挑最老的那条等于把「当前位置」钉在陈年记录上（线上真踩过：seq 冻住不动）。
            order: Some(crate::storage::cursor::ScanOrder::Descending),
            ..Default::default()
        };
        match storage.scan_tasks(&query, 1, None)? {
            Ok(page) => page
                .items
                .first()
                .and_then(|task| task.get("id"))
                .and_then(Value::as_i64),
            // 扫描被拒（形状/游标）不是心跳能糊过去的事：如实报错，别退化成「每拍新建」。
            Err(refusal) => {
                return Err(CommandError::Session(SessionError::Storage(
                    StorageError::Shape(format!("scan tick task: {refusal}")),
                )))
            }
        }
    };
    let id = match existing {
        Some(id) => id,
        None => storage_mut(&mut guard)?.mint_id()?,
    };
    record["id"] = json!(id);
    commit_and_publish(session, &mut guard, vec![StorageWrite::Task(record)]).await?;
    Ok(id)
}

/// 一条会话当前挂的模板名（#72：建会话时记下的单值，重启后仍在）。
/// 放在 commands 面而不是 `Session`：后者的 async 公共面被 A3 判据钉死六条。
pub async fn session_template(session: &Session, id: Id) -> Result<Option<String>, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard.as_ref().ok_or(CommandError::Session(SessionError::Closed))?;
    let Some(value) = session_scope_document(storage, NAMES_KIND)?.1 else {
        return Ok(None);
    };
    Ok(value.get("templates")
        .and_then(|map| map.get(id.to_string()))
        .and_then(Value::as_str)
        .map(str::to_string))
}

/// 一条会话选中的技能名（#83：conversation 作用域的 `pi.agent` 文档，顺序即选中顺序）。
/// 和 template 一样放在 commands 面，不动 `Session` 的 A3 六方法表。
pub async fn session_skills(session: &Session, id: Id) -> Result<Vec<String>, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard.as_ref().ok_or(CommandError::Session(SessionError::Closed))?;
    let Some(document_id) = storage.find_document(
        &json!({
            "kind": "pi.agent",
            "scope": { "kind": "conversation", "conversationId": id },
        }),
        DocumentPoint::Current,
    )?.and_then(|record| record.get("id").and_then(Value::as_i64)) else {
        return Ok(Vec::new());
    };
    let Some(document) = storage.materialize(document_id, DocumentPoint::Current)? else {
        return Ok(Vec::new());
    };
    Ok(document.value.get("skills")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect())
}

/// 一条会话的执行面（#172）：建会话 / PATCH 时落的 `machine` 与 `cwd`。
///
/// 工具执行面（`CallMaterials`）必须在**每次调用前**读这一份，而不是读装配时的
/// 默认 cwd —— 否则界面上选了远端机器，命令仍然在本机跑（线上一直如此）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionEnvironment {
    /// `None` = 本机。
    pub machine: Option<String>,
    /// `None` = 装配根的 cwd。
    pub cwd: Option<String>,
}

pub async fn session_environment(
    session: &Session,
    id: Id,
) -> Result<SessionEnvironment, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard.as_ref().ok_or(CommandError::Session(SessionError::Closed))?;
    let Some(document_id) = storage.find_document(
        &json!({
            "kind": "pi.agent",
            "scope": { "kind": "conversation", "conversationId": id },
        }),
        DocumentPoint::Current,
    )?.and_then(|record| record.get("id").and_then(Value::as_i64)) else {
        return Ok(SessionEnvironment::default());
    };
    let Some(document) = storage.materialize(document_id, DocumentPoint::Current)? else {
        return Ok(SessionEnvironment::default());
    };
    let machine = document
        .value
        .get("machine")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|machine| !machine.is_empty())
        .map(str::to_string);
    let cwd = document
        .value
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.trim().is_empty())
        .map(str::to_string);
    Ok(SessionEnvironment { machine, cwd })
}

/// 血缘反查：`{items: [...]}`，按 `trigger` 过滤（`None` = 不过滤）。只读扫描，不另开写者。
pub async fn origins_map(session: &Session, trigger: Option<&str>) -> Result<Value, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard.as_ref().ok_or(CommandError::Session(SessionError::Closed))?;
    let origins = session_scope_document(storage, NAMES_KIND)?
        .1
        .and_then(|value| value.get("origins").cloned())
        .unwrap_or_else(|| json!({}));
    let mut items = origins
        .as_object()
        .map(|map| map.values().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if let Some(trigger) = trigger {
        items.retain(|item| item.get("trigger").and_then(Value::as_str) == Some(trigger));
    }
    Ok(json!({ "items": items }))
}

/// 全部会话的未读状态：`{"id": {"unread": N, "readAt": ms|null}}`。
///
/// `unread` = 「水位 entry id 之后还有几条 entry」；水位文档缺席给 `{0, null}`。
pub async fn unread_map(session: &Session) -> Result<Value, CommandError> {
    let guard = session.storage.lock().await;
    let storage = guard.as_ref().ok_or(CommandError::Session(SessionError::Closed))?;
    let conversations = storage
        .scan_conversations(
            &crate::ConversationQuery {
                owner_conversation_id: None,
                owner_task_id: None,
                order: None,
            },
            10_000,
            None,
        )?
        .map_err(|refusal| CommandError::BadRequest(refusal.to_string()))?;
    let marks = session_scope_document(storage, UNREAD_KIND)?
        .1
        .and_then(|value| value.get("marks").cloned())
        .unwrap_or_else(|| json!({}));
    let mut result = serde_json::Map::new();
    for conversation in conversations.items {
        let id = id_of(&conversation)?;
        let mark = marks.get(id.to_string());
        let watermark = mark
            .and_then(|entry| entry.get("entryId"))
            .and_then(Value::as_i64)
            .unwrap_or_default();
        // 没有水位 = 引擎种的 0（wire.md：没标过已读也给 0，不是把全部 history 算成未读）。
        let unread = if mark.is_none() {
            0
        } else {
            let entries = storage.scan_entries(
                &crate::storage::storage::EntryQuery {
                    conversation_id: id,
                    min_entry_id: Some(watermark.saturating_add(1)),
                    max_entry_id: None,
                    order: None,
                },
                10_000,
                None,
            )?
            .map_err(|refusal| CommandError::BadRequest(refusal.to_string()))?;
            entries.items.len() as u64
        };
        result.insert(
            id.to_string(),
            json!({
                "unread": unread,
                "readAt": mark.and_then(|entry| entry.get("readAt")).cloned().unwrap_or(Value::Null),
            }),
        );
    }
    Ok(Value::Object(result))
}

/// 标已读：水位推到该会话当前最新 entry id（只进不退），并广播。
///
/// `now` 同 [`submit_message`]：注入的钟，`readAt` 的唯一来源。
pub async fn mark_read(
    session: &Session,
    id: Id,
    now: i64,
) -> Result<MarkReadOutcome, CommandError> {
    let read_at = now;
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    if storage.conversation(id)?.is_none() {
        return Err(CommandError::NotFound(format!("session {id} not found")));
    }
    let latest = storage.latest_entry_id(id)?.unwrap_or_default();
    let (existing_id, existing) = session_scope_document(storage, UNREAD_KIND)?;
    let mut marks = existing
        .as_ref()
        .and_then(|value| value.get("marks").cloned())
        .unwrap_or_else(|| json!({}));
    let previous = marks
        .get(id.to_string())
        .and_then(|entry| entry.get("entryId"))
        .and_then(Value::as_i64)
        .unwrap_or(i64::MIN);
    let effective_watermark = previous.max(latest);
    let effective_read_at = marks
        .get(id.to_string())
        .and_then(|entry| entry.get("readAt"))
        .and_then(Value::as_i64)
        .unwrap_or(read_at)
        .max(read_at);
    marks[id.to_string()] =
        json!({ "entryId": effective_watermark, "readAt": effective_read_at });

    let writes = upsert_session_document(storage, UNREAD_KIND, existing_id, json!({ "marks": marks }))?;
    drop(guard);
    commit_and_publish_with_new_guard(session, writes).await?;
    Ok(MarkReadOutcome {
        id,
        read_at: effective_read_at,
        unread: 0,
    })
}

// ---------------------------------------------------------------------------
// 提交：与 `Session::commit` 同一条路径（同一把锁、同一个事务、同一份 publication）
// ---------------------------------------------------------------------------

/// 与 [`commit_and_publish`] 同一条提交/广播路径，只是自己拿锁。
/// 用在「先只读扫描 + mint_id，再放开锁提交」的命令里（rename / read）。
async fn commit_and_publish_with_new_guard(
    session: &Session,
    batch: Vec<StorageWrite>,
) -> Result<CommitPublication, CommandError> {
    let mut guard = session.storage.lock().await;
    commit_and_publish(session, &mut guard, batch).await
}

pub(crate) async fn commit_and_publish(
    session: &Session,
    guard: &mut Option<Storage>,
    batch: Vec<StorageWrite>,
) -> Result<CommitPublication, CommandError> {
    let committed = {
        let storage = guard.as_mut().expect("checked by the caller");
        storage.commit(&[batch], |_, _| {})
    };
    let result = match committed {
        Ok(result) => result,
        Err(error) => {
            // 存储失败 → 会话自己关掉（与 `Session::commit` 同一条语义）。先把存储从槽里取出来，
            // 关掉的存储之后每次调用都失败（`StorageError::Closed`）；`settle` 用的是另一个 mutex，
            // 不会撞锁。
            let message = error.to_string();
            if let Some(mut storage) = guard.take() {
                let _ = storage.close();
            }
            session.end_all(&WatchEnd::Failed {
                error: message.clone(),
            });
            session.settle(SessionEnd::Failed { error: message }).await;
            return Err(CommandError::Session(SessionError::Storage(error)));
        }
    };
    if let Some(refusal) = result.refused {
        return Err(CommandError::BadRequest(refusal.to_string()));
    }
    let Some(batch) = result.batches.first() else {
        return Err(CommandError::Conflict(
            "nothing was stored for this command".to_string(),
        ));
    };
    let publication = publication_of(batch)
        .map_err(|error| CommandError::Session(SessionError::Shape(error.to_string())))?;
    session.observers.publish(&publication, &Context::new());
    Ok(publication)
}

// ---------------------------------------------------------------------------
// #64：selection / config / purge
//
// 三条都走 `commit_and_publish`：同一把写锁、同一个事务、同一份广播。
// ---------------------------------------------------------------------------

/// `POST /v1/selection` 的入参语义：`None` 表示清空（文档里记 `null`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionRequest {
    pub id: Option<Id>,
}

/// selection 的回包：`{id}`，和 `wire.md` 一条字段。
pub type SelectionResult = SelectionRequest;

/// 读 selection：不存在就是 `null`；指向已删会话时顺手清掉死指针（同一条 `Session` 写者）。
pub async fn read_selection(session: &Session) -> Result<SelectionResult, CommandError> {
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    let (_, value) = session_scope_document(storage, NAMES_KIND)?;
    let id = value
        .as_ref()
        .and_then(|value| value.get("selection"))
        .and_then(Value::as_i64)
        .filter(|id| storage.conversation(*id).ok().flatten().is_some());
    let alive = id.is_some();
    let stale = value
        .as_ref()
        .and_then(|value| value.get("selection"))
        .and_then(Value::as_i64)
        .is_some()
        && !alive;
    drop(guard);
    if stale {
        let mut guard = session.storage.lock().await;
        let storage = storage_mut(&mut guard)?;
        let (existing, value) = session_scope_document(storage, NAMES_KIND)?;
        let mut value = value.unwrap_or_else(|| json!({}));
        if !value.is_object() {
            value = json!({});
        }
        value["selection"] = Value::Null;
        let writes = upsert_session_document(storage, NAMES_KIND, existing, value)?;
        commit_and_publish(session, &mut guard, writes).await?;
    }
    Ok(SelectionResult { id })
}

/// 写 selection：非空 id 必须存在，否则 404；写进 `qrd3wh.sessions.selection`，经同一写者广播。
pub async fn set_selection(
    session: &Session,
    id: Option<Id>,
) -> Result<SelectionResult, CommandError> {
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    if let Some(id) = id {
        if storage.conversation(id)?.is_none() {
            return Err(CommandError::NotFound(format!("session {id} not found")));
        }
    }
    let (existing, value) = session_scope_document(storage, NAMES_KIND)?;
    let mut value = value.unwrap_or_else(|| json!({}));
    if !value.is_object() {
        value = json!({});
    }
    value["selection"] = id.map(Value::from).unwrap_or(Value::Null);
    let writes = upsert_session_document(storage, NAMES_KIND, existing, value)?;
    commit_and_publish(session, &mut guard, writes).await?;
    Ok(SelectionResult { id })
}

/// `POST /v1/sessions/:id/config` 的结果：生效值逐键回包。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigResult {
    pub id: Id,
    pub value: Value,
}

/// 逐键覆盖会话配置。只改请求里出现的键：`readOnly` / `model` / `thinkingLevel` /
/// `skills` / `extensions` / `template` / `machine` / `cwd`；`skills` / `extensions`
/// 是相对增删（patch 里的 `add` / `remove` 数组）。换模型后按新模型的档位表夹档位，
/// 应用层填的 `thinkingLevels` 随配置一起落库（durable 不认识模型目录，只执行规则）。
pub async fn configure_session(
    session: &Session,
    id: Id,
    patch: Value,
) -> Result<ConfigResult, CommandError> {
    let patch = patch.as_object().cloned().unwrap_or_default();
    if patch.is_empty() {
        return Err(CommandError::BadRequest("config patch is empty".to_string()));
    }
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    if storage.conversation(id)?.is_none() {
        return Err(CommandError::NotFound(format!("session {id} not found")));
    }
    let agent_id = storage
        .find_document(
            &json!({
                "kind": "pi.agent",
                "scope": { "kind": "conversation", "conversationId": id },
            }),
            DocumentPoint::Current,
        )?
        .and_then(|record| record.get("id").and_then(Value::as_i64));
    let mut value = agent_id
        .and_then(|agent_id| storage.materialize(agent_id, DocumentPoint::Current).ok().flatten())
        .map(|document| document.value)
        .unwrap_or_else(|| json!({}));
    if !value.is_object() {
        value = json!({});
    }
    // `#160 D1`：`instructions` 只收字符串或 `null`（上游 `AgentState.instructions?: string | null`）。
    // 坏了就整份拒：读的人（提示词注入）不能把「类型错」静默当成「没设」。
    if let Some(next) = patch.get("instructions") {
        if !next.is_null() && !next.is_string() {
            return Err(CommandError::BadRequest(
                "instructions must be a string or null".to_string(),
            ));
        }
    }
    // `compaction` 的 token 数在这里 fail-fast：上游 `configure()` 对非整数 / 负数抛 `RangeError`，
    // 对应物就是 400（`BadRequest`）。不是整数的 JSON 在反序列化那一步就挂，不会静默变 0。
    if let Some(next) = patch.get("compaction") {
        crate::harness::compaction::CompactionSettings::from_value(next.clone())
            .map_err(|error| CommandError::BadRequest(error.to_string()))?;
    }
    for key in [
        "readOnly",
        "model",
        "thinkingLevel",
        "thinkingLevels",
        "skills",
        "extensions",
        "template",
        "machine",
        "cwd",
        "instructions",
        "compaction",
    ] {
        // #83：`skills` / `extensions` 的请求值是 {add,remove} patch，不是生效值本身；
        // 必须在下面单独做相对增删，不能被这一段整份覆盖掉（否则第二次 config 只剩 add 项）。
        if key == "skills" || key == "extensions" {
            continue;
        }
        if let Some(next) = patch.get(key) {
            value[key] = next.clone();
        }
    }
    // `skills` / `extensions` 是相对增删：{add:[...], remove:[...]}，从当前集合出发。
    for key in ["skills", "extensions"] {
        if let Some(change) = patch.get(key).filter(|value| value.is_object()) {
            let mut current = value[key].as_array().cloned().unwrap_or_default();
            if let Some(add) = change.get("add").and_then(Value::as_array) {
                for item in add {
                    if !current.contains(item) {
                        current.push(item.clone());
                    }
                }
            }
            if let Some(remove) = change.get("remove").and_then(Value::as_array) {
                current.retain(|item| !remove.contains(item));
            }
            value[key] = Value::Array(current);
        }
    }
    // 换模型：档位表随之换。请求没带 thinkingLevel 就取新表的第二档（off 之后第一档），
    // 带了就按新表夹；没有表就退成 off。
    if patch.contains_key("model") {
        let levels = value
            .get("thinkingLevels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| vec![json!("off")]);
        let fallback = json!("off");
        let level = value.get("thinkingLevel").cloned().unwrap_or(fallback.clone());
        let effective = levels
            .iter()
            .find(|candidate| **candidate == level)
            .cloned()
            .or_else(|| levels.get(1).cloned())
            .or_else(|| levels.first().cloned())
            .unwrap_or(fallback);
        value["thinkingLevel"] = effective;
    }
    let mut writes = match agent_id {
        Some(id) => vec![StorageWrite::DocumentChange {
            id,
            content: DocumentContent::Base {
                version: 1,
                value: value.clone(),
            },
        }],
        None => {
            let document_id = storage.mint_id()?;
            vec![StorageWrite::DocumentCreate {
                id: document_id,
                record: json!({
                    "id": document_id,
                    "kind": "pi.agent",
                    "scope": { "kind": "conversation", "conversationId": id },
                    "history": "latest", "fork": "current",
                }),
                content: DocumentContent::Base {
                    version: 1,
                    value: value.clone(),
                },
            }]
        }
    };
    // `template` 有**两份住处**，这里必须同时写：
    //
    // - `pi.agent.template`（上面那份 value，会话自己的配置，`session_skills` 之类读它）；
    // - `qrd3wh.sessions.templates[id]`（**列表投影**：`render_sessions` 与
    //   [`session_template`] 只读这一处）。
    //
    // 早先这里只写前者，于是 `POST /config {"template":…}` 回包正确、`GET /v1/sessions`
    // 却永远看不到新模板（2026-12-02 恢复线上数据时发现）。建会话（`create_conversation`）
    // 一条路写后者，改模板得跟着写，否则两份真相各说各话。
    //
    // 写 `null` 与「删键」在投影上等价（`legacy_session_state` 只收 `as_str`），所以
    // 统一按 `create_conversation` 的写法：`templates[id] = template`。
    if let Some(template) = patch.get("template") {
        let projections = merge_session_document(storage, NAMES_KIND, "templates", |templates| {
            if !templates.is_object() {
                *templates = json!({});
            }
            templates[id.to_string()] = template.clone();
        })?;
        writes.extend(projections);
    }
    commit_and_publish(session, &mut guard, writes).await?;
    Ok(ConfigResult { id, value })
}

/// `POST /v1/sessions/:id/purge` 的回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeResult {
    pub id: Id,
    pub at: i64,
}

/// 真删一条会话：一次事务删干净九张表里属于它的行，墓碑翻 purged=true。
/// 会话不存在 → 404；未归档 / 已 purged → 409（#67：purge 必须先有墓碑）。
///
/// **走 `commit_and_publish`**（和 `rename` / `pin` / `archive` 同一条）：删行是一条
/// [`StorageWrite::ConversationPurge`]，墓碑与未读水位是同一批里的 `DocumentChange`。
/// 于是事务边界、`DocumentCache` 失效、`publication` 与 observer 扇出都由提交管线负责 ——
/// 早先手搓事务时这三样全被绕过去了（撕掉的会话在缓存里还读得到，SSE 收不到墓碑变化）。
///
/// `now` 同 [`submit_message`]：注入的钟，purge 时间戳的唯一来源。
pub async fn purge_session(
    session: &Session,
    id: Id,
    _actor: Actor,
    now: i64,
) -> Result<PurgeResult, CommandError> {
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    let (_, value) = session_scope_document(storage, NAMES_KIND)?;
    let tomb = generations::tombstone(value.as_ref().unwrap_or(&json!({})), id);
    // 顺序要紧：已撕过的第二次永远 409（不是因为会话没了的 404）；
    // 从没归档过的活会话也想撕 → 409；不存在的 id → 404。
    if tomb.as_ref().is_some_and(|t| t.purged) {
        return Err(CommandError::Conflict(format!("session {id} already purged")));
    }
    if storage.conversation(id)?.is_none() {
        return Err(CommandError::NotFound(format!("session {id} not found")));
    }
    if tomb.is_none() {
        return Err(CommandError::Conflict(format!(
            "session {id} 还没有归档墓碑，先 archive 再 purge"
        )));
    }
    let gen = tomb.map(|t| t.gen).unwrap_or_default();
    let at = now;
    // 造写（只读）→ 同一把写锁下的一个事务 → 发布。`purge_writes` 不再自己落盘。
    let writes = storage.purge_writes(id, at, &gen)?;
    commit_and_publish(session, &mut guard, writes).await?;
    Ok(PurgeResult { id, at })
}

/// 一次通用的文档写入。应用层（#48 的 `documents`）用它写任何 kind 的文档：
/// durable 只认 `StorageWrite`，产品词只留在应用层。
///
/// [`DocumentMutation::Create`] 的 id 由**同一把写锁下**的分配器铸出，和写一起落库；
/// 调用方不需要（也不许）自己猜一个 id —— 那是第二条写者才需要的做法。
///
/// 和 [`submit_message`](super::commands::submit_message) / [`fork`](super::commands::fork)
/// 走**同一条** `commit_and_publish`：同一把写锁、同一个事务、同一个 `ObserverRegistry`。
#[derive(Debug, Clone)]
pub enum DocumentMutation {
    /// 新建一份文档。`kind` 是 opaque 字符串（例如 `"presets.Session-Template"`）。
    Create { kind: String, key: String, value: Value },
    /// 改一份已有文档的内容。`base_version` 是当前 base 的版本（乐观锁），
    /// `value` 是新的整份值；durable 自己 diff 出 delta，历史因此逐次累积。
    Change { id: Id, base_version: i64, value: Value },
    /// 追加一批 delta 操作（中性 op 数组，durable 不解释内容）。
    Delta { id: Id, version: i64, ops: Value },
    /// 退役一份文档（名字改动 = 旧名退役 + 新名创建，同一批里）。
    Retire { id: Id },
}

impl DocumentMutation {
    /// 聚成一批 `StorageWrite`。只有 `Create` 需要 id 分配器。
    fn into_write(self, storage: &mut Storage) -> Result<StorageWrite, CommandError> {
        Ok(match self {
            DocumentMutation::Create { kind, key, value } => {
                let id = storage.mint_id()?;
                StorageWrite::DocumentCreate {
                    id,
                    record: json!({
                        "id": id, "kind": kind, "key": key,
                        "scope": { "kind": "session" },
                    }),
                    content: DocumentContent::Base { version: 1, value },
                }
            }
            DocumentMutation::Change { id, base_version, value } => {
                let before = storage.materialize(id, DocumentPoint::Current)?
                    .ok_or_else(|| CommandError::NotFound(format!("document {id} not found")))?;
                if before.version != base_version {
                    return Err(CommandError::Conflict(format!(
                        "document {id} version changed: expected {base_version}, found {}", before.version
                    )));
                }
                let trusted = pi_chord::delta::diff::diff_revisions(&before.value, &value);
                let ops = Value::Array(pi_chord::delta::codec::Encoder::new().encode(trusted.as_ops()));
                StorageWrite::DocumentChange {
                    id,
                    content: DocumentContent::Delta { version: before.version, ops },
                }
            }
            DocumentMutation::Delta { id, version, ops } => StorageWrite::DocumentChange {
                id,
                content: DocumentContent::Delta { version, ops },
            },
            DocumentMutation::Retire { id } => StorageWrite::DocumentRetire { id },
        })
    }
}

pub async fn write_document(
    session: &Session,
    mutations: Vec<DocumentMutation>,
) -> Result<CommitPublication, CommandError> {
    let mut guard = session.storage.lock().await;
    let writes = {
        let storage = storage_mut(&mut guard)?;
        mutations.into_iter()
            .map(|mutation| mutation.into_write(storage))
            .collect::<Result<Vec<_>, _>>()?
    };
    commit_and_publish(session, &mut guard, writes).await
}

/// 会话已经关了（或在排队期间关的）→ 409。
fn storage_mut(guard: &mut Option<Storage>) -> Result<&mut Storage, CommandError> {
    guard
        .as_mut()
        .ok_or_else(|| CommandError::Conflict("session is closed".to_string()))
}

fn is_terminal(task: &Value) -> bool {
    task.get("state")
        .and_then(|state| state.get("status"))
        .and_then(Value::as_str)
        == Some("terminal")
}

fn valid_content(content: &Value) -> bool {
    content.is_string()
        || content
            .as_array()
            .is_some_and(|parts| parts.iter().all(Value::is_object))
}

fn id_of(record: &Value) -> Result<Id, CommandError> {
    record
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| CommandError::Session(SessionError::Shape("record has no id".to_string())))
}

/// 会话取消 token 的只读视图。不是 `Session` 的公开方法（A3 面不许动），
/// 应用层停 provider 流时用它；落库终态仍只走 [`cancel`]。
pub fn cancel_token(session: &Session) -> tokio_util::sync::CancellationToken {
    session.cancellation.token().clone()
}

/// #70：把一条 `input/queued` 或 `input/placed` 的 submission 推到 `done`。
///
/// 只改 `status` 与 `answer` 两个键，其余字段（requestId / actor / trace）原样保留；
/// 与 assistant entry 分开提交（entry 提交成功才算答上）。重复调用是幂等的：
/// 已经是 `done` 就直接返回。
pub async fn settle_submission(
    session: &Session,
    submission: Id,
    answer: Id,
) -> Result<(), CommandError> {
    let mut guard = session.storage.lock().await;
    let record = {
        let storage = storage_mut(&mut guard)?;
        storage
            .submission(submission)?
            .ok_or_else(|| CommandError::NotFound(format!("submission {submission} not found")))?
    };
    let mut record = record;
    let status = record.get("status").and_then(Value::as_str).unwrap_or_default();
    if status == "done" || status == "unanswered" {
        return Ok(());
    }
    record["status"] = Value::String("done".to_string());
    record["answer"] = json!(answer);
    record["entry"] = json!(answer);
    commit_and_publish(session, &mut guard, vec![StorageWrite::Submission(record)]).await?;
    Ok(())
}

/// #70：轮次失败（没有可用模型 / provider 出错 / 用户取消）时把 submission 收敛到
/// `unanswered`，让 `queued` 不留在库里。reason 是五值终态的语义串。
pub async fn fail_submission(
    session: &Session,
    submission: Id,
    reason: &str,
    detail: Option<Value>,
) -> Result<(), CommandError> {
    let mut guard = session.storage.lock().await;
    let record = {
        let storage = storage_mut(&mut guard)?;
        storage
            .submission(submission)?
            .ok_or_else(|| CommandError::NotFound(format!("submission {submission} not found")))?
    };
    let mut record = record;
    let status = record.get("status").and_then(Value::as_str).unwrap_or_default();
    if status == "done" || status == "unanswered" {
        return Ok(());
    }
    record["status"] = Value::String("unanswered".to_string());
    record["reason"] = Value::String(reason.to_string());
    if let Some(detail) = detail {
        record["detail"] = detail;
    }
    commit_and_publish(session, &mut guard, vec![StorageWrite::Submission(record)]).await?;
    Ok(())
}

/// #70：这个会话有没有未收敛的 input submission（= 还有一轮在跑）。
/// 只读，不另开写者；`whenBusy=interrupt` 用它判定是否需要先停当前轮次。
pub async fn has_pending_submission(session: &Session, conversation: Id) -> Result<bool, CommandError> {
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    Ok(storage.submissions(conversation)?.into_iter().any(|record| {
        record.get("type").and_then(Value::as_str) == Some("input")
            && matches!(
                record.get("status").and_then(Value::as_str),
                Some("queued") | Some("placed")
            )
    }))
}

// ---------------------------------------------------------------------------
// #67：世代归档（archive / archive_list / restore）
//
// 与 rename / pin / purge 同一条写者：墓碑经 `commit_and_publish` 落库并广播；
// generation 文件的读写是 storage 的能力，调用方只拿写锁串行化。
// ---------------------------------------------------------------------------

use crate::storage::archive as generations;

fn archive_error(error: generations::ArchiveError) -> CommandError {
    match error {
        generations::ArchiveError::NotFound(id) => CommandError::NotFound(format!("session {id} not found")),
        generations::ArchiveError::Busy(_) | generations::ArchiveError::LiveDescendants(..)
        | generations::ArchiveError::AlreadyLive(_) => CommandError::Conflict(error.to_string()),
        generations::ArchiveError::MissingGeneration { .. } => CommandError::NotFound(error.to_string()),
        generations::ArchiveError::Storage(storage) => CommandError::Session(SessionError::Storage(storage)),
    }
}

/// `POST /v1/sessions/:id/archive` 的回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveResult {
    pub gen: String,
    pub ids: Vec<i64>,
    pub rows: usize,
}

/// `POST /v1/archive/:id/restore` 的回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreResult {
    pub restored: Vec<i64>,
    pub gen: String,
    pub rows: usize,
}

/// 归档：闭包复印进 gen 文件 + 写墓碑。忙/活后代冲突 → 409。
pub async fn archive_conversation(
    session: &Session,
    id: Id,
    at: i64,
    gen: Option<String>,
) -> Result<ArchiveResult, CommandError> {
    let gen = gen.unwrap_or_else(|| generations::gen_for(at));
    generations::read_gen(&gen).map_err(archive_error)?;
    let db_path = {
        let guard = session.storage.lock().await;
        guard.as_ref().ok_or(CommandError::Conflict("session is closed".into()))?.db_path()
    };
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    generations::check_archive(storage, id).map_err(archive_error)?;
    let closure = generations::read_live_closure(storage, id).map_err(archive_error)?;
    let rows = closure.rows;
    // gen 文件在活库写锁下写：同日二次归档不会和别的会话写撞在一起。
    generations::write_generation(&db_path, &gen, &closure).map_err(archive_error)?;
    let write = generations::tombstone_write(storage, id, at, &gen, false, false).map_err(archive_error)?;
    if std::env::var("NOUS_TEST_ARCHIVE_FAIL_BEFORE_TOMBSTONE").as_deref() == Ok(gen.as_str()) {
        let _ = std::fs::remove_file(generations::generation_path(&db_path, &gen));
        return Err(CommandError::Conflict("injected tombstone failure".into()));
    }
    if let Err(error) = commit_and_publish(session, &mut guard, vec![write]).await {
        // 墓碑提交失败 → 抹掉刚写的 generation，绝不留「有复印件、没墓碑」的孤儿。
        let _ = std::fs::remove_file(generations::generation_path(&db_path, &gen));
        return Err(error);
    }
    Ok(ArchiveResult { gen, ids: vec![id], rows })
}

/// `GET /v1/archive`：世代列表 + 墓碑 + live。
pub fn list_archives(session: &Session) -> Result<Vec<generations::Generation>, CommandError> {
    // 只读快路径：拿不到写锁就返回 409，而不是在 async 上下文里阻塞等待。
    let guard = session.storage.try_lock().map_err(|_| {
        CommandError::Conflict("session is busy".to_string())
    })?;
    let storage = guard.as_ref().ok_or(CommandError::Conflict("session is closed".into()))?;
    generations::list(storage).map_err(archive_error)
}

/// 打捞：从 gen 文件读回闭包、写进活库、抹墓碑。原件还在 → 409。
pub async fn restore_conversation(
    session: &Session,
    id: Id,
    gen: String,
    at: i64,
) -> Result<RestoreResult, CommandError> {
    generations::read_gen(&gen).map_err(archive_error)?;
    let db_path = {
        let guard = session.storage.lock().await;
        guard.as_ref().ok_or(CommandError::Conflict("session is closed".into()))?.db_path()
    };
    let mut guard = session.storage.lock().await;
    let storage = storage_mut(&mut guard)?;
    if storage.conversation(id)?.is_some() {
        return Err(archive_error(generations::ArchiveError::AlreadyLive(id)));
    }
    let closure = generations::read_generation_closure(&db_path, id, &gen).map_err(archive_error)?;
    let rows = closure.rows;
    generations::restore_into(storage, &closure).map_err(archive_error)?;
    let write = generations::tombstone_write(storage, id, at, &gen, false, true).map_err(archive_error)?;
    // 抹墓碑失败 → 库里行已写回、墓碑还在（下次可重试）；generation 文件是恢复的
    // 唯一来源，**必须保留**，不能删 —— 与 archive 的补偿方向相反。
    commit_and_publish(session, &mut guard, vec![write]).await?;
    Ok(RestoreResult { restored: vec![id], gen, rows })
}

// ---------------------------------------------------------------------------
// #164：entry 级上下文遮罩的**写命令**（`pi.context-edit`）
//
// `EntryRecord.edits` 早已被 `active_messages` 与 compaction 的 `context_view` 消费（`omit` /
// `replace`，latest-wins），但生产写侧没有入口。本命令补的就是那半条：
//
// - `exclude` 写 `omit` 数组；
// - `restore` 由**引擎**读目标 entry 的原始 `model` 构造 `replace`，客户端不回传内容
//   （避免内容与时间戳漂移，见 #163 的三条已确认约束之一）；
// - 一次请求只追加**一条**无 `model` 的 `pi.context-edit` entry；不删历史、不记 usage。
//
// 幂等锚**不是** submissions 表：本命令不产生 submission（它不是一个 `input` / `write` /
// `continue` 的生命周期），重放要回的是一份四字段回执（含 `entryIds`，submissions 的行里没有
// 地方放）。回执落在会话作用域的单例文档 `qrd3wh.context-edits` 的 `requests` 键里 —— 与
// `qrd3wh.unread` 同一形状、同一条写者线；`qrd3wh.sessions` 里的 `names` / `pins` 不跟着重写。
// `requests` 按**会话 id** 分桶：幂等键是会话级的（与 submissions 的 `requestId` 同作用域），
// 两个会话各用同一个 `r1` 互不相干。
//
// **跨 submission type 冲突照抄 `admit_locked` 的规则与文案**：同一个 `requestId` 已经在
// submissions 里属于别的 type → 400。方向是「别的提交占了这个锚」→ 命令拒；命令自己的回执
// 不写进 submissions（那是 #167 的 HTTP 面要统一的事）。
//
// 边界：读面投影在 #166，HTTP 在 #167。活动窗口 / 批量原子 / 工具组闭合由 #165 落在本命令里
// （同一把写锁内校验，校验失败不落任何写）。
// ---------------------------------------------------------------------------

/// 会话作用域的单例文档：`pi.context-edit` 的回执锚。
const CONTEXT_EDITS_KIND: &str = "qrd3wh.context-edits";

/// `POST /v1/sessions/:id/context/exclusions` 的动作。封闭两值（`#163` 报告 §四）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContextEditAction {
    /// 让模型看不见这些 entry 的 `model`（追加 `omit`）。
    Exclude,
    /// 恢复原始 `model`（追加 `replace`，内容由引擎从库里读）。
    Restore,
}

/// 写命令的入参。`entry_ids` 允许乱序与重复：命令去重后按**升序**（规范顺序）落库与回执。
#[derive(Debug, Clone)]
pub struct ContextEditRequest {
    pub conversation: Id,
    pub action: ContextEditAction,
    pub entry_ids: Vec<Id>,
    /// 会话级幂等锚（必填；跨 submission type 也共用这个名字空间）。
    pub request_id: String,
}

/// 回执：重放时**原样**返回这一份（不重新推导）。
///
/// `entry_id` 是这次追加的 `pi.context-edit` entry；`0` 表示这一批没有改变任何状态
/// （例如重复 exclude 已排除的目标），因此没有铸新 entry。
/// `entry_ids` 是请求去重后的规范顺序（升序），重放与回执都按它；`edits` 只覆盖其中
/// **真正改变状态**的子集（见 #165 第 6 条）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEditOutcome {
    pub request_id: String,
    pub status: String,
    pub entry_id: Id,
    pub entry_ids: Vec<Id>,
}

/// `requestId` 是否已经被本会话的一次 context edit 占着（#164 反向跨 type 冲突）。
///
/// `POST /messages` 的准入只查 submissions 表，而本命令的回执不写进那里；`wire.md` 说两边
/// 「共用同一个名字空间」，所以准入要补这一次会话作用域文档读。**两个方向都查**才是同
/// 一个名字空间（#163 评审 P-2）。解析不出来的回执与正向重放同口径：当作不存在。
pub(crate) fn context_edit_receipt_for(
    storage: &Storage,
    conversation: Id,
    request_id: &str,
) -> Result<Option<ContextEditOutcome>, SessionError> {
    let (_, anchor) = session_scope_document(storage, CONTEXT_EDITS_KIND)?;
    let Some(value) = anchor else {
        return Ok(None);
    };
    let Some(record) = value
        .get("requests")
        .and_then(Value::as_object)
        .and_then(|requests| requests.get(&conversation.to_string()))
        .and_then(Value::as_object)
        .and_then(|requests| requests.get(request_id))
    else {
        return Ok(None);
    };
    Ok(serde_json::from_value(record.clone()).ok())
}

/// 追加一条 `pi.context-edit`：`exclude` → 多个 `omit`，`restore` → 多个 `replace`。
///
/// 一次调用 = 一次提交：新 entry 与回执锚同批落库 / 同批广播。重放不写任何东西。
pub async fn set_context_exclusions(
    session: &Session,
    request: ContextEditRequest,
) -> Result<ContextEditOutcome, CommandError> {
    let request_id = request.request_id.trim().to_string();
    if request_id.is_empty() {
        return Err(CommandError::BadRequest("requestId is required".to_string()));
    }
    let mut guard = session.storage.lock().await;
    let (writes, outcome) = {
        let storage = storage_mut(&mut guard)?;
        if storage.conversation(request.conversation)?.is_none() {
            return Err(CommandError::NotFound(format!(
                "session {} not found",
                request.conversation
            )));
        }

        // 幂等：任何写入前先查锚。命中就原样回第一次的回执，不新增 entry、不碰 submissions。
        let (anchor_id, anchor) = session_scope_document(storage, CONTEXT_EDITS_KIND)?;
        let mut anchor_value = anchor.unwrap_or_else(|| json!({}));
        if !anchor_value.is_object() {
            anchor_value = json!({});
        }
        let conversation_key = request.conversation.to_string();
        let mut anchors = anchor_value
            .get("requests")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut requests = anchors
            .get(&conversation_key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(previous) = requests.get(&request_id) {
            if let Ok(previous) = serde_json::from_value::<ContextEditOutcome>(previous.clone()) {
                return Ok(previous);
            }
        }

        // 纯 schema 校验先于判忙：`entryIds` 空是 body 不合法（400），不该因为会话正忙
        // 变成 409（`wire.md` 的错误表按码列，优先级也要写清）。重放仍在它之前 ——
        // 一次已经成功的写本来就带着合法的 body。
        // 规范顺序 = 升序（去重后）。回执回的是请求全集；edits 只覆盖真正改变状态的子集。
        let mut targets = request.entry_ids.clone();
        targets.sort_unstable();
        targets.dedup();
        if targets.is_empty() {
            return Err(CommandError::BadRequest(
                "entryIds must be a non-empty array".to_string(),
            ));
        }

        // #167：**忙时 409，不排队**。口径是 `pi.live.run` 非 null（与 `admit_locked` 同一句
        // 判定；不是 fork 那种「有非 terminal task」）。判在读锁里、与校验同一个临界区：
        // 判完到提交之间没有缝隙，别的写者插不进来。
        //
        // 顺序上**重放在判忙之前**：一次已经成功的写不该因为客户端重试时会话正忙被换成 409
        // —— 那会让客户端一直重试一件早就做完的事。
        if conversation_is_busy(storage, request.conversation)? {
            return Err(CommandError::Conflict(format!(
                "conversation {} is busy: context edits are only accepted while it is idle",
                request.conversation
            )));
        }

        // 跨 submission type 冲突：沿用 `admit_locked` 的判定与文案（同一句话，不另立规则）。
        if let Some(existing) = storage
            .submissions(request.conversation)?
            .into_iter()
            .find(|record| record.get("requestId").and_then(Value::as_str) == Some(request_id.as_str()))
        {
            let existing_type = existing.get("type").and_then(Value::as_str).unwrap_or("");
            return Err(CommandError::BadRequest(format!(
                "request {request_id} already identifies a submission of type {existing_type}"
            )));
        }

        // #165：活动窗口 + 边界 / 展示 entry + 工具组闭合。全部在**这把写锁里**做完、
        // 全部通过之后才铸 id / 造写，所以批量不会部分成功，并发写也插不进来。
        let window = active_window(storage, request.conversation)?;
        let edits = plan_context_edits(
            storage,
            request.conversation,
            &window,
            request.action,
            &targets,
        )?;
        let entry_id = if edits.is_empty() {
            0
        } else {
            storage.mint_id()?
        };
        let receipt = ContextEditOutcome {
            request_id: request_id.clone(),
            status: "done".to_string(),
            entry_id,
            entry_ids: targets,
        };
        let stored = serde_json::to_value(&receipt)
            .map_err(|error| CommandError::Session(SessionError::Shape(error.to_string())))?;
        requests.insert(request_id.clone(), stored);
        anchors.insert(conversation_key, Value::Object(requests));
        anchor_value["requests"] = Value::Object(anchors);

        // 没有状态变化时只写幂等锚（不追加冗余 edit）；有变化时 entry 与锚同批提交。
        let mut writes = Vec::new();
        if entry_id != 0 {
            writes.push(StorageWrite::Entry(json!({
                "id": entry_id,
                "conversationId": request.conversation,
                "kind": super::entries::CONTEXT_EDIT.kind(),
                "edits": edits,
            })));
        }
        writes.extend(upsert_session_document(
            storage,
            CONTEXT_EDITS_KIND,
            anchor_id,
            anchor_value,
        )?);
        (writes, receipt)
    };
    // **不 drop 写锁**：校验读到的就是这次提交的状态。先放锁再抢锁会让别的写者
    // 在中间改掉窗口 / 工具组（#165 判据「并发状态变化不能绕过校验」）。
    commit_and_publish(session, &mut guard, writes).await?;
    Ok(outcome)
}

/// 会话正忙 = `pi.live.run` 存在且非 null（`#167`；与 `submissions::admit_locked` 同一口径）。
///
/// 读的是**库里的文档**，不是内存变量：另一个进程 / 另一次装配写的 run 也看得见。
fn conversation_is_busy(storage: &Storage, conversation: Id) -> Result<bool, CommandError> {
    let address = json!({
        "kind": LIVE_KIND,
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let Some(record) = storage.find_document(&address, DocumentPoint::Current)? else {
        return Ok(false);
    };
    let Some(id) = record.get("id").and_then(Value::as_i64) else {
        return Ok(false);
    };
    let Some(document) = storage.materialize(id, DocumentPoint::Current)? else {
        return Ok(false);
    };
    Ok(document
        .value
        .get("run")
        .is_some_and(|run| !run.is_null()))
}

// ---------------------------------------------------------------------------
// #165：活动窗口与工具组校验
//
// 窗口定义与模型取材同源：`scan_entries` 的 **fork 链**（不是 `/v1/entries` 的
// `WHERE conversation_id = ?`），降序截 `TRANSCRIPT_ENTRY_LIMIT` 条，再按最新 `head`
// 收窄；`edits` 的 latest-wins 与 `active_messages` 一致。
// ---------------------------------------------------------------------------

/// 一次校验看到的活动窗口。
struct ActiveWindow {
    /// 模型看得见的 entry（含 head 标记本身），按 id 升序。
    active: BTreeMap<Id, Value>,
    /// 是否被 `TRANSCRIPT_ENTRY_LIMIT` 截过；截过时 `floor` 是最老那条的 id。
    capped: bool,
    floor: Option<Id>,
    /// 有效 edit 的 latest-wins 结果：目标当前是否处于 `omit`。
    omitted: BTreeSet<Id>,
    /// 工具组：`callId` → (`assistant` entry, `pi.tool-result` entry)。
    groups: BTreeMap<String, (Option<Id>, Option<Id>)>,
}

/// 有内容的 `model`；缺席与空数组都算「没有 model 消息」（纯展示 / 控制 entry）。
fn model_messages(entry: &Value) -> Option<&Vec<Value>> {
    entry
        .get("model")
        .and_then(Value::as_array)
        .filter(|messages| !messages.is_empty())
}

/// **最新 head ∩ 最新 1000 条 ∩ fork 可见链**。
fn active_window(storage: &Storage, conversation: Id) -> Result<ActiveWindow, CommandError> {
    let query = crate::storage::storage::EntryQuery {
        conversation_id: conversation,
        min_entry_id: None,
        max_entry_id: None,
        order: Some(crate::storage::cursor::ScanOrder::Descending),
    };
    // 取 `LIMIT + 1` 才能分辨「恰好 LIMIT 条」与「被截过」：只按 `len == LIMIT` 判，会话
    // 正好 1000 条时会把 pre-head 的目标误报成「超窗」（#163 评审 P-4）。
    let page = storage
        .scan_entries(&query, TRANSCRIPT_ENTRY_LIMIT + 1, None)?
        .map_err(|refusal| CommandError::BadRequest(format!("scan entries: {refusal}")))?;
    // 降序拿到的是「最新的一批」；窗口判定与 `active_messages` 一样按升序走。
    let mut slice = page.items;
    let capped = slice.len() > TRANSCRIPT_ENTRY_LIMIT;
    if capped {
        slice.truncate(TRANSCRIPT_ENTRY_LIMIT);
    }
    let floor = slice
        .last()
        .and_then(|entry| entry.get("id"))
        .and_then(Value::as_i64);
    slice.reverse();

    // 第 1 步：最新 head 标记（升序遍历，最后一个带 `head` 的赢）。
    let marker = slice.iter().rev().find(|entry| entry.get("head").is_some());
    let start = marker.and_then(head_start);
    let marker_id = marker.and_then(|entry| entry.get("id")).and_then(Value::as_i64);

    let mut active: BTreeMap<Id, Value> = BTreeMap::new();
    if let Some(marker) = marker {
        if let Some(id) = marker_id {
            active.insert(id, marker.clone());
        }
    }
    for entry in &slice {
        let Ok(id) = id_of(entry) else { continue };
        if Some(id) == marker_id {
            continue;
        }
        if start.is_some_and(|start| id < start) {
            continue;
        }
        active.insert(id, entry.clone());
    }

    // 第 2 步：edits 的 latest-wins（与 `active_messages` / `context_view` 同一份实现，
    // `harness::edits::effective_edits`）。
    let edits = effective_edits(slice.iter().map(|entry| {
        (
            entry.get("id").and_then(Value::as_i64).unwrap_or(0),
            entry,
        )
    }));
    let omitted: BTreeSet<Id> = edits
        .iter()
        .filter(|(_, (_, edit))| edit.get("action").and_then(Value::as_str) == Some("omit"))
        .map(|(target, _)| *target)
        .collect();

    // 第 3 步：工具组配对（assistant 的 `content[].toolCall.id` ↔ `pi.tool-result` 的
    // `model[].toolCallId`）。写侧不猜配对，两侧都从同一次扫描里取。
    let mut groups: BTreeMap<String, (Option<Id>, Option<Id>)> = BTreeMap::new();
    for entry in &slice {
        let Ok(id) = id_of(entry) else { continue };
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        let Some(model) = entry.get("model").and_then(Value::as_array) else {
            continue;
        };
        if kind == super::entries::ASSISTANT.kind() {
            for message in model {
                let Some(content) = message.get("content").and_then(Value::as_array) else {
                    continue;
                };
                for block in content {
                    if block.get("type").and_then(Value::as_str) != Some("toolCall") {
                        continue;
                    }
                    if let Some(call) = block.get("id").and_then(Value::as_str) {
                        groups.entry(call.to_string()).or_default().0 = Some(id);
                    }
                }
            }
        }
        if kind == super::entries::TOOL_RESULT.kind() {
            for message in model {
                if let Some(call) = message.get("toolCallId").and_then(Value::as_str) {
                    groups.entry(call.to_string()).or_default().1 = Some(id);
                }
            }
        }
    }

    Ok(ActiveWindow {
        active,
        capped,
        floor,
        omitted,
        groups,
    })
}

/// 全部目标先校验，再给出要写的 `edits`（只覆盖真正改变状态的目标）。
///
/// 返回空 = 这一批没有状态变化（重复 exclude 已排除目标）：调用方不铸 entry、只写幂等锚。
fn plan_context_edits(
    storage: &Storage,
    conversation: Id,
    window: &ActiveWindow,
    action: ContextEditAction,
    targets: &[Id],
) -> Result<Vec<Value>, CommandError> {
    for &target in targets {
        let Some(entry) = window.active.get(&target) else {
            // 不在活动窗口里再分三种：fork 不可见 / 超出最新 1000 条 / pre-head。
            let visible = storage.entry_in_conversation(conversation, target)?;
            let message = if visible.is_none() {
                format!("entry {target} is not visible in session {conversation}'s fork chain")
            } else if window.capped && window.floor.is_some_and(|floor| target < floor) {
                format!("entry {target} is outside the latest {TRANSCRIPT_ENTRY_LIMIT} entries window")
            } else {
                format!(
                    "entry {target} is before the latest head marker and no longer in the active context"
                )
            };
            return Err(CommandError::BadRequest(message));
        };
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == super::entries::RESET.kind() || kind == super::entries::COMPACTION.kind() {
            return Err(CommandError::BadRequest(format!(
                "entry {target} is a {kind} context boundary and cannot be a context edit target"
            )));
        }
        if model_messages(entry).is_none() {
            return Err(CommandError::BadRequest(format!(
                "entry {target} has no model messages and cannot be a context edit target"
            )));
        }
        if action == ContextEditAction::Restore && !window.omitted.contains(&target) {
            return Err(CommandError::BadRequest(format!(
                "entry {target} is not currently excluded and cannot be restored"
            )));
        }
    }

    // 操作后的排除集：同一个 toolCall 的两半必须同态。只检查这一批碰到的组 ——
    // 历史遗留的不一致不该阻塞无关的编辑。
    let mut after = window.omitted.clone();
    match action {
        ContextEditAction::Exclude => after.extend(targets.iter().copied()),
        ContextEditAction::Restore => {
            for target in targets {
                after.remove(target);
            }
        }
    }
    let requested: BTreeSet<Id> = targets.iter().copied().collect();
    let mut gaps = Vec::new();
    for (call_id, (assistant, tool_result)) in &window.groups {
        let (Some(assistant), Some(tool_result)) = (assistant, tool_result) else {
            continue;
        };
        // 两半都要在活动窗口里，才谈得上「模型请求里的配对」。
        if !window.active.contains_key(assistant) || !window.active.contains_key(tool_result) {
            continue;
        }
        if !requested.contains(assistant) && !requested.contains(tool_result) {
            continue;
        }
        if after.contains(assistant) != after.contains(tool_result) {
            let (selected, missing) = if requested.contains(assistant) {
                (*assistant, *tool_result)
            } else {
                (*tool_result, *assistant)
            };
            gaps.push(ToolGroupGap {
                call_id: call_id.clone(),
                selected_entry_id: selected,
                missing_entry_id: missing,
            });
        }
    }
    if !gaps.is_empty() {
        return Err(CommandError::IncompleteToolGroup { gaps });
    }

    let effective: Vec<Id> = match action {
        ContextEditAction::Exclude => targets
            .iter()
            .copied()
            .filter(|target| !window.omitted.contains(target))
            .collect(),
        ContextEditAction::Restore => targets.to_vec(),
    };
    let mut edits = Vec::with_capacity(effective.len());
    for target in effective {
        match action {
            ContextEditAction::Exclude => {
                edits.push(json!({ "action": "omit", "target": target }));
            }
            ContextEditAction::Restore => {
                let entry = window
                    .active
                    .get(&target)
                    .expect("validated in the loop above");
                let model = model_messages(entry).expect("validated in the loop above");
                edits.push(json!({
                    "action": "replace",
                    "target": target,
                    "messages": model,
                }));
            }
        }
    }
    Ok(edits)
}
