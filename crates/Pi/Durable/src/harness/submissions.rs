//! 提交（submission）的准入、放置、结算与撤回（spec §6 / §2.2）。
//!
//! 上游 `packages/durable/src/harness/submissions.ts` 的 `admitSubmission` + `Submissions` 门面。
//! 本库没有 `Tx`（`#13`：提交是一批 [`StorageWrite`]），所以这里把「读快照 → 算下一版 →
//! 一次提交 → 发布」照 [`crate::session::commands`] 的老路走；`admit_with` 允许调用方把**自己的**
//! 一批写并进同一次提交（「在宿主自己的 commit 里准入」）。
//!
//! ## 归位
//!
//! 上游把准入放在 `harness/submissions.ts`：它既读 `pi.live`（忙不忙）、`pi.inbox`（队列）、
//! submissions 表（requestId），又**可能起一轮 run**。本库的 run 由 [`crate::tasks::generation`]
//! 驱动，所以这里的准入只**决定**要不要起一轮，并把 `StartRun` 交回调用方（app 层 / 测试）——
//! 开任务、写 `pi.live.run` 仍归 generation 的 `start`。这是本库「kernel 无调度循环」的有意偏离。
//!
//! ## 三态
//!
//! `input`（`whenBusy` steer/followUp/reject、`whenIdle` reject、`onAbort` withdraw/keep）·
//! `write`（落 entry、不产生回答，display-only 的忙闲都立即 `done`）· `continue`（无 entry、
//! 只在空闲受理、从不排队）。
//!
//! `wait` 是一个宿主侧的轮询便利（上游 `Submission.wait()`）：结算在别的提交里发生，这里只
//! 读终态；丢掉 future 只取消等待，不动已提交的工作。

use serde_json::{json, Value};

use crate::harness::generation::live_fields_change;
use crate::harness::inbox::{self, BoundaryAt, InboxItem, QueueMode};
use crate::session::commands::commit_and_publish;
use crate::session::{Session, SessionError};
use crate::storage::documents::DocumentPoint;
use crate::tasks::signals::{self, SignalToken};
use crate::types::{
    OnAbort, SubmissionDraft, SubmissionSettlement, SubmissionStatus, SubmissionType, TaskRecord,
    WhenBusy, WhenIdle,
};
use crate::{DocumentContent, Id, Storage, StorageError};

/// 内建 signal 的名字与版本（上游 `SubmissionSettled`，`signals.ts`）。
pub const SUBMISSION_SETTLED_NAME: &str = "pi.submission-settled";
/// 内建 `SubmissionSettled` 的版本。
pub const SUBMISSION_SETTLED_VERSION: i64 = 1;

/// 内建 `SubmissionSettled` 的 token：结算一条 submission 时把「结算后的记录」投给 `notify` 指定的
/// 任务的 key。schema 收任意 JSON（本库 `read_signal` 不做结构校验，调用方自己按 `SettledSubmission` 解）。
pub fn submission_settled() -> SignalToken {
    signals::define_signal(SUBMISSION_SETTLED_NAME, SUBMISSION_SETTLED_VERSION, json!({}))
        .expect("pi.submission-settled is a valid signal")
}

/// 准入要求起的一轮 run：`inputs` 是要放进 `pi.live.run.inputs` 的 submission id（占位/续跑用），
/// `first` 是这一轮的第一条 entry（run 的 `first`）。
#[derive(Clone, Debug, PartialEq)]
pub struct StartRun {
    pub inputs: Vec<Id>,
    pub first: Option<Id>,
}

/// 一次准入的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct AdmissionOutcome {
    /// submission id。
    pub id: Id,
    /// 受理后的状态。
    pub status: SubmissionStatus,
    /// 被放置 entry 的 id（`input`/`write` 落地时才有）。
    pub entry: Option<Id>,
    /// 需要起的一轮 run（`input`/`continue` 真正落地时才有；忙时排队 / write 没有）。
    pub run: Option<StartRun>,
}

/// 准入失败。`Busy` / `Idle` 是 spec §6 的两个具名拒绝；`NotFound` / `BadRequest` 是入参问题。
#[derive(Debug)]
pub enum AdmissionError {
    /// 忙时 `whenBusy: "reject"`（`ConversationBusy`）。
    Busy(Id),
    /// 空闲时 `whenIdle: "reject"`（`ConversationIdle`）。
    Idle(Id),
    /// 会话不存在。
    NotFound(Id),
    /// 入参不合法（例如 input entry 的 kind 以 `pi.` 开头）。
    BadRequest(String),
    /// 会话层失败。
    Session(SessionError),
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdmissionError::Busy(id) => write!(f, "conversation {id} is busy"),
            AdmissionError::Idle(id) => write!(f, "conversation {id} is idle"),
            AdmissionError::NotFound(id) => write!(f, "conversation {id} not found"),
            AdmissionError::BadRequest(message) => f.write_str(message),
            AdmissionError::Session(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for AdmissionError {}

impl From<SessionError> for AdmissionError {
    fn from(error: SessionError) -> Self {
        AdmissionError::Session(error)
    }
}

impl From<StorageError> for AdmissionError {
    fn from(error: StorageError) -> Self {
        AdmissionError::Session(SessionError::Storage(error))
    }
}

impl From<crate::session::commands::CommandError> for AdmissionError {
    fn from(error: crate::session::commands::CommandError) -> Self {
        use crate::session::commands::CommandError;
        match error {
            CommandError::Session(error) => AdmissionError::Session(error),
            other => AdmissionError::BadRequest(other.to_string()),
        }
    }
}

/// 准入一条草稿并在它自己的一次提交里落库。等于 `admit_with(draft, vec![], now)`。
///
/// `now` 是**注入的钟**（调用方的 `Clock::now_ms`）：真相层不读挂钟，entry 的时间戳
/// 从这里进来。
pub async fn admit(
    session: &Session,
    conversation: Id,
    draft: &SubmissionDraft,
    now: u64,
) -> Result<AdmissionOutcome, AdmissionError> {
    admit_with(session, conversation, draft, Vec::new(), now).await
}

/// 在**宿主自己的提交**里准入一条草稿：`extra` 是宿主自己的一批写，和准入的写同一次事务提交
/// （任何一条被拒，整批不落）。这是本库对上游 `Conversation.admit(tx, draft)` 的转译。
///
/// 「准入必须先于提交的第一条表写」在本库由 `admit_with` 内部一次性完成读快照 + 写，天然满足。
///
/// `now` 同 [`admit`]：注入的钟毫秒，entry 时间戳的唯一来源。
pub async fn admit_with(
    session: &Session,
    conversation: Id,
    draft: &SubmissionDraft,
    extra: Vec<crate::StorageWrite>,
    now: u64,
) -> Result<AdmissionOutcome, AdmissionError> {
    let mut guard = session.storage.lock().await;
    let (outcome, mut writes) = {
        let storage = guard
            .as_mut()
            .ok_or(AdmissionError::Session(SessionError::Closed))?;
        admit_locked(storage, conversation, draft, now)?
    };
    writes.extend(extra);
    if !writes.is_empty() {
        commit_and_publish(session, &mut guard, writes).await?;
    }
    Ok(outcome)
}

/// 任务运行时里的准入错误：准入拒绝（Busy / Idle …）与那次同批提交失败是两件事。
#[derive(Debug)]
pub enum RuntimeAdmissionError {
    Admission(AdmissionError),
    Commit(crate::tasks::state::CommitError),
}

impl std::fmt::Display for RuntimeAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeAdmissionError::Admission(error) => write!(f, "{error}"),
            RuntimeAdmissionError::Commit(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for RuntimeAdmissionError {}

impl From<AdmissionError> for RuntimeAdmissionError {
    fn from(error: AdmissionError) -> Self {
        RuntimeAdmissionError::Admission(error)
    }
}

impl From<crate::tasks::state::CommitError> for RuntimeAdmissionError {
    fn from(error: crate::tasks::state::CommitError) -> Self {
        RuntimeAdmissionError::Commit(error)
    }
}

/// 准入的核心（纯记录 + 写列表，不提交）。镜像上游 `admitSubmission`。
///
/// `pub(crate)`：`TaskHost::runtime_admit` 要在**任务自己的提交锁里**复用它，这样 hook 任务
/// 能把「放一条 write / steer / follow-up」与自己的写写成同一批（#158）。
pub(crate) fn admit_locked(
    storage: &mut Storage,
    conversation: Id,
    draft: &SubmissionDraft,
    now: u64,
) -> Result<(AdmissionOutcome, Vec<crate::StorageWrite>), AdmissionError> {
    if storage.conversation(conversation)?.is_none() {
        return Err(AdmissionError::NotFound(conversation));
    }
    if let SubmissionDraft::Input {
        entry: Some(entry), ..
    } = draft
    {
        check_input_entry(entry)?;
    }
    // requestId 去重（会话内、任何写之前）。
    if let Some(request_id) = draft.request_id() {
        // 反向唯一：context edit 的回执锚不在 submissions 表里，单独查一次。
        // `wire.md` 的「与 POST /messages 共用同一个名字空间」要求两个方向都拒（#163 评审 P-2）。
        if crate::session::commands::context_edit_receipt_for(storage, conversation, request_id)?
            .is_some()
        {
            return Err(AdmissionError::BadRequest(format!(
                "request {request_id} already identifies a submission of type context-edit"
            )));
        }
        if let Some(existing) = storage
            .submissions(conversation)?
            .into_iter()
            .find(|record| record.get("requestId").and_then(Value::as_str) == Some(request_id))
        {
            let existing_type = existing.get("type").and_then(Value::as_str).unwrap_or("");
            if existing_type != draft.kind_str() {
                return Err(AdmissionError::BadRequest(format!(
                    "request {request_id} already identifies a submission of type {existing_type}"
                )));
            }
            let id = existing.get("id").and_then(Value::as_i64).unwrap_or_default();
            let status = existing
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("queued");
            let status = if status == "unanswered" {
                SubmissionStatus::Done
            } else {
                status_of(status)
            };
            return Ok((
                AdmissionOutcome {
                    id,
                    status,
                    entry: existing.get("entry").and_then(Value::as_i64),
                    run: None,
                },
                Vec::new(),
            ));
        }
    }

    let inbox_doc = read_conversation_doc(storage, conversation, inbox::INBOX_KIND)?;
    let inbox_items = inbox_doc
        .as_ref()
        .map(|doc| inbox::items_of(&doc.value))
        .unwrap_or_default();
    let head = latest_head(storage, conversation)?;

    // display-only write：忙闲都立即落库 + done（除非前面排着 reset）。
    if let SubmissionDraft::Write { entry, notify, request_id } = draft {
        if inbox::is_display_only(entry) && !inbox::has_queued_reset(&inbox_items) {
            let id = storage.mint_id()?;
            let (entry_id, entry_record) = build_entry(storage, conversation, entry, now)?;
            let mut record = submission_record(
                id,
                conversation,
                SubmissionType::Write,
                SubmissionStatus::Done,
                Some(entry_id),
                None,
                request_id.clone(),
                notify.as_ref(),
            );
            record["entry"] = json!(entry_id);
            return Ok((
                AdmissionOutcome {
                    id,
                    status: SubmissionStatus::Done,
                    entry: Some(entry_id),
                    run: None,
                },
                vec![
                    crate::StorageWrite::Entry(entry_record),
                    crate::StorageWrite::Submission(record),
                ],
            ));
        }
    }

    let live = read_conversation_doc(storage, conversation, crate::harness::generation::LIVE_KIND)?;
    let busy = live
        .as_ref()
        .is_some_and(|doc| doc.value.get("run").is_some_and(|run| !run.is_null()));

    match draft {
        SubmissionDraft::Input {
            when_busy,
            when_idle,
            ..
        } => {
            if busy && when_busy == &Some(WhenBusy::Reject) {
                return Err(AdmissionError::Busy(conversation));
            }
            if !busy && when_idle == &Some(WhenIdle::Reject) {
                return Err(AdmissionError::Idle(conversation));
            }
        }
        SubmissionDraft::Continue { .. } => {
            if busy {
                return Err(AdmissionError::Busy(conversation));
            }
        }
        SubmissionDraft::Write { .. } => {}
    }

    // continue：空闲时先把排队项落下来，再起一轮（inputs = 已放置 user + 它自己）。
    if matches!(draft, SubmissionDraft::Continue { .. }) {
        let id = storage.mint_id()?;
        let mut writes = Vec::new();
        let plan = inbox::plan_boundary(
            &inbox_items,
            BoundaryAt::Final,
            QueueMode::default(),
            QueueMode::default(),
            head,
        );
        let (mut boundary_writes, users, first) =
            apply_boundary(storage, conversation, &plan, &inbox_doc, now, &[])?;
        writes.append(&mut boundary_writes);
        writes.push(crate::StorageWrite::Submission(submission_record(
            id,
            conversation,
            SubmissionType::Continue,
            SubmissionStatus::Placed,
            None,
            None,
            draft.request_id().map(str::to_string),
            draft.notify(),
        )));
        let mut inputs = users;
        inputs.push(id);
        return Ok((
            AdmissionOutcome {
                id,
                status: SubmissionStatus::Placed,
                entry: None,
                run: Some(StartRun { inputs, first }),
            },
            writes,
        ));
    }

    // 其余：忙 或 空闲但 inbox 非空 → 排队。
    if busy || !inbox_items.is_empty() {
        let id = storage.mint_id()?;
        let mut items = inbox_items.clone();
        items.push(match draft {
            SubmissionDraft::Write { entry, .. } => InboxItem::Write {
                id,
                entry: entry.clone(),
            },
            SubmissionDraft::Input {
                content,
                when_busy,
                on_abort,
                entry,
                ..
            } => {
                let mode = if when_busy == &Some(WhenBusy::Steer) {
                    InboxItem::Steer {
                        id,
                        content: content.clone(),
                        entry: entry.as_ref().map(inbox::pick_input_entry),
                        on_abort: keep_flag(on_abort),
                    }
                } else {
                    InboxItem::FollowUp {
                        id,
                        content: content.clone(),
                        entry: entry.as_ref().map(inbox::pick_input_entry),
                        on_abort: keep_flag(on_abort),
                    }
                };
                mode
            }
            SubmissionDraft::Continue { .. } => unreachable!("continue handled above"),
        });
        let record = submission_record(
            id,
            conversation,
            draft_type(draft),
            SubmissionStatus::Queued,
            None,
            None,
            draft.request_id().map(str::to_string),
            draft.notify(),
        );
        // 忙：只排队，到此为止。
        if busy {
            let mut writes = vec![crate::StorageWrite::Submission(record)];
            writes.extend(inbox_writes(storage, conversation, &inbox_doc, &items)?);
            return Ok((
                AdmissionOutcome {
                    id,
                    status: SubmissionStatus::Queued,
                    entry: None,
                    run: None,
                },
                writes,
            ));
        }
        // 空闲但 inbox 非空：把自己排进去，再在 final 边界把能落的落下来（可能起一轮）。
        let plan = inbox::plan_boundary(
            &items,
            BoundaryAt::Final,
            QueueMode::default(),
            QueueMode::default(),
            head,
        );
        // 刚造的这条 submission 还没提交，边界放置时要在 staged 里找它（读库读不到）。
        let (mut boundary_writes, users, first) = apply_boundary(
            storage,
            conversation,
            &plan,
            &inbox_doc,
            now,
            std::slice::from_ref(&record),
        )?;
        // 边界选中了它 → 只写放置后的那条；没选中 → 写 queued 那条（同一次提交里不写两遍）。
        let selected = plan.appends.iter().any(|(selected, _)| *selected == id);
        let mut writes = Vec::new();
        if !selected {
            writes.push(crate::StorageWrite::Submission(record));
        }
        writes.append(&mut boundary_writes);
        let status = if matches!(draft, SubmissionDraft::Write { .. }) {
            SubmissionStatus::Done
        } else if users.last() == Some(&id) {
            SubmissionStatus::Placed
        } else {
            SubmissionStatus::Queued
        };
        let run = if users.is_empty() {
            None
        } else {
            Some(StartRun { inputs: users, first })
        };
        return Ok((
            AdmissionOutcome {
                id,
                status,
                entry: None,
                run,
            },
            writes,
        ));
    }

    // 空闲 + 空 inbox：直接落地。
    match draft {
        SubmissionDraft::Write { entry, request_id, notify } => {
            let id = storage.mint_id()?;
            if inbox::is_display_only(entry) {
                // 已在上面的快路径处理；走到这里说明前面排过 reset（不会，因为 items 空）。
            }
            // stale 判定：目标 head 早于活动范围。
            if entry
                .get("head")
                .and_then(Value::as_i64)
                .is_some_and(|target| head.is_some_and(|range| target < range))
            {
                let record = submission_record(
                    id,
                    conversation,
                    SubmissionType::Write,
                    SubmissionStatus::Unanswered,
                    None,
                    Some(("stale".to_string(), None)),
                    request_id.clone(),
                    notify.as_ref(),
                );
                let mut writes = vec![crate::StorageWrite::Submission(record.clone())];
                if let Some(task_write) = record
                    .get("notify")
                    .map(|notify| notify_writes(storage, notify, &record, now))
                    .transpose()?
                    .flatten()
                {
                    writes.push(task_write);
                }
                return Ok((
                    AdmissionOutcome {
                        id,
                        status: SubmissionStatus::Done,
                        entry: None,
                        run: None,
                    },
                    writes,
                ));
            }
            let (entry_id, entry_record) = build_entry(storage, conversation, entry, now)?;
            let record = submission_record(
                id,
                conversation,
                SubmissionType::Write,
                SubmissionStatus::Done,
                Some(entry_id),
                None,
                request_id.clone(),
                notify.as_ref(),
            );
            Ok((
                AdmissionOutcome {
                    id,
                    status: SubmissionStatus::Done,
                    entry: Some(entry_id),
                    run: None,
                },
                vec![
                    crate::StorageWrite::Entry(entry_record),
                    crate::StorageWrite::Submission(record),
                ],
            ))
        }
        SubmissionDraft::Input {
            content,
            entry,
            request_id,
            notify,
            ..
        } => {
            let id = storage.mint_id()?;
            let (entry_id, entry_record) =
                build_input_entry(storage, conversation, content, entry.as_ref(), now)?;
            let record = submission_record(
                id,
                conversation,
                SubmissionType::Input,
                SubmissionStatus::Placed,
                Some(entry_id),
                None,
                request_id.clone(),
                notify.as_ref(),
            );
            Ok((
                AdmissionOutcome {
                    id,
                    status: SubmissionStatus::Placed,
                    entry: Some(entry_id),
                    run: Some(StartRun {
                        inputs: vec![id],
                        first: Some(entry_id),
                    }),
                },
                vec![
                    crate::StorageWrite::Entry(entry_record),
                    crate::StorageWrite::Submission(record),
                ],
            ))
        }
        SubmissionDraft::Continue { .. } => unreachable!("continue handled above"),
    }
}

fn check_input_entry(entry: &Value) -> Result<(), AdmissionError> {
    let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind.is_empty() || kind.starts_with("pi.") {
        return Err(AdmissionError::BadRequest(format!(
            "an input entry's kind must be a non-empty string not starting with \"pi.\", got {kind:?}"
        )));
    }
    Ok(())
}

fn keep_flag(on_abort: &Option<OnAbort>) -> Option<String> {
    match on_abort {
        Some(OnAbort::Keep) => Some("keep".to_string()),
        _ => None,
    }
}

fn draft_type(draft: &SubmissionDraft) -> SubmissionType {
    match draft {
        SubmissionDraft::Input { .. } => SubmissionType::Input,
        SubmissionDraft::Write { .. } => SubmissionType::Write,
        SubmissionDraft::Continue { .. } => SubmissionType::Continue,
    }
}

fn status_of(status: &str) -> SubmissionStatus {
    match status {
        "placed" => SubmissionStatus::Placed,
        "done" => SubmissionStatus::Done,
        "unanswered" => SubmissionStatus::Unanswered,
        _ => SubmissionStatus::Queued,
    }
}

/// 构造一条 submission 记录（原始 JSON；`notify` 原样存，结算时读出来投 signal）。
#[allow(clippy::too_many_arguments)]
fn submission_record(
    id: Id,
    conversation: Id,
    kind: SubmissionType,
    status: SubmissionStatus,
    entry: Option<Id>,
    unanswered: Option<(String, Option<Value>)>,
    request_id: Option<String>,
    notify: Option<&crate::types::SubmissionNotify>,
) -> Value {
    let mut record = json!({
        "id": id,
        "conversationId": conversation,
        "type": kind,
        "status": status,
    });
    if let Some(entry) = entry {
        record["entry"] = json!(entry);
    }
    if let Some((reason, detail)) = unanswered {
        record["status"] = json!("unanswered");
        record["reason"] = json!(reason);
        if let Some(detail) = detail {
            record["detail"] = detail;
        }
    }
    if let Some(request_id) = request_id {
        record["requestId"] = json!(request_id);
    }
    if let Some(notify) = notify {
        record["notify"] = serde_json::to_value(notify).unwrap_or(Value::Null);
    }
    record
}

/// 在存储锁内读一份会话作用域文档（带版本）。
fn read_conversation_doc(
    storage: &Storage,
    conversation: Id,
    kind: &str,
) -> Result<Option<crate::StoredDocument>, AdmissionError> {
    let address = json!({
        "kind": kind,
        "scope": { "kind": "conversation", "conversationId": conversation },
    });
    let Some(record) = storage.find_document(&address, DocumentPoint::Current)? else {
        return Ok(None);
    };
    let Some(id) = record.get("id").and_then(Value::as_i64) else {
        return Ok(None);
    };
    Ok(storage.materialize(id, DocumentPoint::Current)?)
}

/// 活动范围起点：最新一条带 `head` 的 entry 的 `head`。
fn latest_head(storage: &Storage, conversation: Id) -> Result<Option<Id>, AdmissionError> {
    let page = storage.scan_entries(
        &crate::EntryQuery {
            conversation_id: conversation,
            min_entry_id: None,
            max_entry_id: None,
            order: Some(crate::ScanOrder::Ascending),
        },
        1000,
        None,
    )?;
    let page = page.map_err(|refusal| {
        AdmissionError::BadRequest(format!("scan refused while reading head: {refusal:?}"))
    })?;
    Ok(page
        .items
        .iter()
        .rev()
        .find_map(|entry| entry.get("head").and_then(Value::as_i64)))
}

/// 把一条 entry 草稿 append 成记录（mint id、翻译 `head: "self"`、给缺 timestamp 的 user 消息补上）。
fn build_entry(
    storage: &mut Storage,
    conversation: Id,
    draft: &Value,
    now: u64,
) -> Result<(Id, Value), AdmissionError> {
    let entry_id = storage.mint_id()?;
    let object = draft.as_object().cloned().unwrap_or_default();
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("pi.user")
        .to_string();
    let mut entry = serde_json::Map::new();
    entry.insert("id".to_string(), json!(entry_id));
    entry.insert("conversationId".to_string(), json!(conversation));
    entry.insert("kind".to_string(), json!(kind));
    for (key, value) in object {
        if key == "kind" {
            continue;
        }
        if key == "head" && value.as_str() == Some("self") {
            entry.insert("head".to_string(), json!(entry_id));
            continue;
        }
        if key == "model" {
            entry.insert("model".to_string(), stamp_timestamps(&value, now));
            continue;
        }
        entry.insert(key, value);
    }
    Ok((entry_id, Value::Object(entry)))
}

/// append 一条用户输入 entry（`entry` 只取 kind/data，`model` 是用户消息）。
fn build_input_entry(
    storage: &mut Storage,
    conversation: Id,
    content: &Value,
    entry: Option<&Value>,
    now: u64,
) -> Result<(Id, Value), AdmissionError> {
    let draft = match entry {
        Some(entry) => {
            let mut picked = inbox::pick_input_entry(entry);
            picked["model"] = json!([{ "role": "user", "content": content, "timestamp": now }]);
            picked
        }
        None => json!({
            "kind": "pi.user",
            "model": [{ "role": "user", "content": content, "timestamp": now }],
        }),
    };
    build_entry(storage, conversation, &draft, now)
}

/// 给 model 里缺 timestamp 的 message 补上时间戳（用户消息）。
fn stamp_timestamps(model: &Value, now: u64) -> Value {
    let Some(messages) = model.as_array() else {
        return model.clone();
    };
    let mut out = Vec::with_capacity(messages.len());
    for message in messages {
        let mut message = message.clone();
        if message.get("timestamp").is_none() {
            if let Some(object) = message.as_object_mut() {
                object.insert("timestamp".to_string(), json!(now));
            }
        }
        out.push(message);
    }
    Value::Array(out)
}

/// 把一份 inbox item 表写回文档（有文档改字段，没有就 DocumentCreate）。
fn inbox_writes(
    storage: &mut Storage,
    conversation: Id,
    doc: &Option<crate::StoredDocument>,
    items: &[InboxItem],
) -> Result<Vec<crate::StorageWrite>, AdmissionError> {
    let value = serde_json::to_value(items)
        .map_err(|error| AdmissionError::BadRequest(format!("inbox items: {error}")))?;
    match doc {
        Some(doc) => {
            let id = doc
                .record
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| AdmissionError::BadRequest("pi.inbox record has no id".to_string()))?;
            Ok(vec![live_fields_change(id, doc, &[("items", Some(value))])
                .map_err(|error| AdmissionError::BadRequest(error.to_string()))?])
        }
        None => {
            let id = storage.mint_id()?;
            Ok(vec![crate::StorageWrite::DocumentCreate {
                id,
                record: inbox::inbox_record(id, conversation),
                content: DocumentContent::Base {
                    version: 0,
                    value: json!({ "items": value }),
                },
            }])
        }
    }
}

/// `apply_boundary` 的产物：要写的批、已放置的 user submission、第一条 entry。
type BoundaryWrites = (Vec<crate::StorageWrite>, Vec<Id>, Option<Id>);

/// 把一次边界选择落到存储：append 选中的 entry（mint id），放置对应 submission，结算 stale，
/// 写回剩余 inbox。返回 `(writes, users, first)`：`users` 是已放置的用户 submission，`first`
/// 是这一轮的第一条 entry。
///
/// `staged` 是**本次准入里刚造、还没提交**的 submission 记录：边界可能选中它（空 inbox 之外
/// 的 final 边界总要把新 write 放进同一次提交），读库读不到，只能在 staged 里找。
#[allow(clippy::too_many_arguments)]
fn apply_boundary(
    storage: &mut Storage,
    conversation: Id,
    plan: &inbox::BoundaryPlan,
    inbox_doc: &Option<crate::StoredDocument>,
    now: u64,
    staged: &[Value],
) -> Result<BoundaryWrites, AdmissionError> {
    let mut writes = Vec::new();
    let mut first: Option<Id> = None;
    // appends 顺序：先 write、后 user；对应 plan.appends 里每个 (submission id, draft)。
    for (submission_id, draft) in &plan.appends {
        let (entry_id, entry_record) = build_entry(storage, conversation, draft, now)?;
        writes.push(crate::StorageWrite::Entry(entry_record));
        if first.is_none() {
            first = Some(entry_id);
        }
        let is_user = plan.users.contains(submission_id);
        let status = if is_user {
            SubmissionStatus::Placed
        } else {
            SubmissionStatus::Done
        };
        let record = placement_record(storage, staged, *submission_id, status, entry_id)?;
        // 排队 write 在边界上才 `done`：它就是在这里结算的，通知与记录同一批写。
        if !is_user {
            if let Some(notify) = record.get("notify").cloned() {
                if let Some(task_write) = notify_writes(storage, &notify, &record, now)? {
                    writes.push(task_write);
                }
            }
        }
        writes.push(crate::StorageWrite::Submission(record));
    }
    for submission_id in &plan.stale {
        let record = settle_record(
            storage,
            staged,
            *submission_id,
            SubmissionSettlement::Unanswered {
                reason: "stale".to_string(),
                detail: None,
            },
        )?;
        if let Some(notify) = record.get("notify").cloned() {
            if let Some(task_write) = notify_writes(storage, &notify, &record, now)? {
                writes.push(task_write);
            }
        }
        writes.push(crate::StorageWrite::Submission(record));
    }
    writes.extend(inbox_writes(storage, conversation, inbox_doc, &plan.remaining)?);
    Ok((writes, plan.users.clone(), first))
}

/// 取一条 submission 记录：先看本次准入的 staged，再看库。
fn record_of(storage: &Storage, staged: &[Value], submission: Id) -> Result<Value, AdmissionError> {
    if let Some(record) = staged
        .iter()
        .find(|record| record.get("id").and_then(Value::as_i64) == Some(submission))
    {
        return Ok(record.clone());
    }
    storage
        .submission(submission)?
        .ok_or(AdmissionError::NotFound(submission))
}

/// 一条「放置」写：把 submission 记录改成 placed/done + entry。
fn placement_record(
    storage: &Storage,
    staged: &[Value],
    submission: Id,
    status: SubmissionStatus,
    entry: Id,
) -> Result<Value, AdmissionError> {
    let mut record = record_of(storage, staged, submission)?;
    record["status"] = json!(status);
    record["entry"] = json!(entry);
    Ok(record)
}

/// 一条「结算」写：把 submission 记录改成终态。
fn settle_record(
    storage: &Storage,
    staged: &[Value],
    submission: Id,
    settlement: SubmissionSettlement,
) -> Result<Value, AdmissionError> {
    let mut record = record_of(storage, staged, submission)?;
    apply_settlement(&mut record, &settlement);
    Ok(record)
}

/// 把结算写进记录（不改 id/type/requestId/notify）。
fn apply_settlement(record: &mut Value, settlement: &SubmissionSettlement) {
    match settlement {
        SubmissionSettlement::Done { answer } => {
            record["status"] = json!("done");
            record["answer"] = json!(answer);
            record["entry"] = json!(answer);
        }
        SubmissionSettlement::Unanswered { reason, detail } => {
            record["status"] = json!("unanswered");
            record["reason"] = json!(reason);
            if let Some(detail) = detail {
                record["detail"] = detail.clone();
            }
        }
    }
}

/// 结算一条 submission，**在结算它的那次提交里**投 `SubmissionSettled`（若它带 `notify`）。
///
/// 与 [`crate::session::commands::settle_submission`] / `fail_submission` 的分工：那两个只改
/// submission；这个额外读 `notify`、把结算后的记录投给目标任务的 key。幂等（已终态直接返回）。
/// `now` 同 [`admit`]：注入的钟（`SubmissionSettled` 的 version / 时间戳用）。
pub async fn settle(
    session: &Session,
    submission: Id,
    settlement: SubmissionSettlement,
    now: u64,
) -> Result<(), AdmissionError> {
    let mut guard = session.storage.lock().await;
    let writes = {
        let storage = guard
            .as_mut()
            .ok_or(AdmissionError::Session(SessionError::Closed))?;
        settle_writes(storage, submission, &settlement, now)?
    };
    if !writes.is_empty() {
        commit_and_publish(session, &mut guard, writes).await?;
    }
    Ok(())
}

/// 只构造结算写（调用方已在锁内）：settlement 记录 + 若带 notify 的 `SubmissionSettled` 任务写。
pub(crate) fn settle_writes(
    storage: &Storage,
    submission: Id,
    settlement: &SubmissionSettlement,
    now: u64,
) -> Result<Vec<crate::StorageWrite>, AdmissionError> {
    let Some(mut record) = storage.submission(submission)? else {
        return Err(AdmissionError::NotFound(submission));
    };
    let status = record.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "done" || status == "unanswered" {
        return Ok(Vec::new());
    }
    apply_settlement(&mut record, settlement);
    let mut writes = vec![crate::StorageWrite::Submission(record.clone())];
    if let Some(notify) = record.get("notify") {
        if let Some(task_write) = notify_writes(storage, notify, &record, now)? {
            writes.push(task_write);
        }
    }
    Ok(writes)
}

/// 投递内建 `SubmissionSettled` 给 `notify` 指定的任务/key，返回要写的任务记录（没有变化就没有）。
fn notify_writes(
    storage: &Storage,
    notify: &Value,
    settled: &Value,
    now: u64,
) -> Result<Option<crate::StorageWrite>, AdmissionError> {
    let Some(task_id) = notify.get("taskId").and_then(Value::as_i64) else {
        return Ok(None);
    };
    let Some(key) = notify.get("key").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(record_value) = storage.task(task_id)? else {
        return Ok(None);
    };
    let record: TaskRecord = serde_json::from_value(record_value)
        .map_err(|error| AdmissionError::BadRequest(format!("task {task_id}: {error}")))?;
    let token = submission_settled();
    let delivery = signals::deliver(&record, &token, key, settled, now)
        .map_err(|error| AdmissionError::BadRequest(error.to_string()))?;
    Ok(delivery
        .record
        .map(|record| crate::StorageWrite::Task(serde_json::to_value(record).unwrap_or(Value::Null))))
}

// ── 等待 / 撤回（abort / withdraw） ─────────────────────────────────────────

/// 读一条 submission 的当前记录。
pub async fn status(session: &Session, submission: Id) -> Result<Value, AdmissionError> {
    let guard = session.storage.lock().await;
    let storage = guard
        .as_ref()
        .ok_or(AdmissionError::Session(SessionError::Closed))?;
    storage.submission(submission)?.ok_or(AdmissionError::NotFound(submission))
}

/// 等到 submission `done` 或 `unanswered` 为止，返回终态记录（上游 `Submission.wait()`）。
///
/// 取消等待 = 丢掉这个 future：它不碰库、不撤回任何工作。",
pub async fn wait(session: &Session, submission: Id) -> Result<Value, AdmissionError> {
    loop {
        {
            let guard = session.storage.lock().await;
            let storage = guard
                .as_ref()
                .ok_or(AdmissionError::Session(SessionError::Closed))?;
            let record = storage
                .submission(submission)?
                .ok_or(AdmissionError::NotFound(submission))?;
            match record.get("status").and_then(Value::as_str) {
                Some("done") | Some("unanswered") => return Ok(record),
                _ => {}
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

// ── withdrawal (abort / withdraw) ─────────────────────────────────────────

/// 撤回会话里**排队的用户输入**：`keep_kept` 为真时保留 `onAbort: "keep"` 的项（会话 abort），
/// 为假时连它们也撤（显式 `Submission.abort()` / `afterFailedRun: "withdraw"`）。写 submission
/// 排在队列里的 write 一律保留，等之后的边界。返回被撤回的 submission id（升序）。
/// `now` 同 [`admit`]。
pub async fn withdraw_queued_inputs(
    session: &Session,
    conversation: Id,
    reason: &str,
    keep_kept: bool,
    now: u64,
) -> Result<Vec<Id>, AdmissionError> {
    let mut guard = session.storage.lock().await;
    let (withdrawn, writes) = {
        let storage = guard
            .as_mut()
            .ok_or(AdmissionError::Session(SessionError::Closed))?;
        withdraw_locked(storage, conversation, reason, keep_kept, now)?
    };
    if !writes.is_empty() {
        commit_and_publish(session, &mut guard, writes).await?;
    }
    Ok(withdrawn)
}

pub(crate) fn withdraw_locked(
    storage: &mut Storage,
    conversation: Id,
    reason: &str,
    keep_kept: bool,
    _now: u64,
) -> Result<(Vec<Id>, Vec<crate::StorageWrite>), AdmissionError> {
    let doc = read_conversation_doc(storage, conversation, inbox::INBOX_KIND)?;
    let items = doc
        .as_ref()
        .map(|doc| inbox::items_of(&doc.value))
        .unwrap_or_default();
    let mut remaining = Vec::new();
    let mut withdrawn = Vec::new();
    let mut writes = Vec::new();
    for item in items {
        let keep = match &item {
            InboxItem::Steer { on_abort, .. } | InboxItem::FollowUp { on_abort, .. } => {
                keep_kept && on_abort.as_deref() == Some("keep")
            }
            InboxItem::Write { .. } => true, // 排队 write 一律留着等边界
        };
        if keep || !item.is_input() {
            remaining.push(item);
            continue;
        }
        let id = item.id();
        let mut record = storage
            .submission(id)?
            .ok_or_else(|| AdmissionError::NotFound(id))?;
        let status = record.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "queued" {
            apply_settlement(
                &mut record,
                &SubmissionSettlement::Unanswered {
                    reason: reason.to_string(),
                    detail: None,
                },
            );
            writes.push(crate::StorageWrite::Submission(record));
            withdrawn.push(id);
        } else {
            // 已不是 queued（比如已被放置）—— 不动它。
            remaining.push(item);
        }
    }
    if !withdrawn.is_empty() {
        writes.extend(inbox_writes(storage, conversation, &doc, &remaining)?);
    }
    Ok((withdrawn, writes))
}

/// 显式撤回**一条**排队 submission（`Submission.abort()`）：无论 `onAbort` 是什么都撤；已放置
/// `now` 同 [`admit`]。
pub async fn abort_submission(
    session: &Session,
    id: Id,
    now: u64,
) -> Result<&'static str, AdmissionError> {
    let mut guard = session.storage.lock().await;
    let (result, writes) = {
        let storage = guard
            .as_mut()
            .ok_or(AdmissionError::Session(SessionError::Closed))?;
        abort_submission_locked(storage, id, now)?
    };
    if !writes.is_empty() {
        commit_and_publish(session, &mut guard, writes).await?;
    }
    Ok(result)
}

fn abort_submission_locked(
    storage: &mut Storage,
    id: Id,
    _now: u64,
) -> Result<(&'static str, Vec<crate::StorageWrite>), AdmissionError> {
    let Some(record) = storage.submission(id)? else {
        return Err(AdmissionError::NotFound(id));
    };
    let status = record.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "queued" => {
            let conversation = record
                .get("conversationId")
                .and_then(Value::as_i64)
                .ok_or_else(|| AdmissionError::BadRequest("submission has no conversationId".to_string()))?;
            let doc = read_conversation_doc(storage, conversation, inbox::INBOX_KIND)?;
            let items = doc
                .as_ref()
                .map(|doc| inbox::items_of(&doc.value))
                .unwrap_or_default();
            let remaining: Vec<InboxItem> = items.into_iter().filter(|item| item.id() != id).collect();
            let mut writes = vec![crate::StorageWrite::Submission(settle_record(
                storage,
                &[],
                id,
                SubmissionSettlement::Unanswered {
                    reason: "aborted".to_string(),
                    detail: None,
                },
            )?)];
            writes.extend(inbox_writes(storage, conversation, &doc, &remaining)?);
            Ok(("aborted", writes))
        }
        "placed" => Ok(("already_placed", Vec::new())),
        _ => Ok(("settled", Vec::new())),
    }
}
