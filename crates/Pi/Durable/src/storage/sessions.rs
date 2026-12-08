//! 会话树：`ImportStore` 的行 → `wire.md` 的 `GET /v1/sessions` 形状。
//!
//! ## 这一层认的是**旧引擎**的文档种类
//!
//! 名字和模型这两样在 fixture 里不住在会话记录里，而是住在文档里：
//!
//! | 想要的字段 | fixture 里的来源 | 说明 |
//! |---|---|---|
//! | `name` | `qrd3wh.sessions`（session 作用域）最新 base 的 `names` 表 | 旧引擎把全部名字放这张表里，key 是会话 id 的十进制文本 |
//! | `model` | `pi.agent`（conversation 作用域）最新 base 的 `model.provider` + `.modelId` | `"provider/modelId"` |
//! | `thinkingLevel` | 同上，`thinkingLevel` | |
//!
//! 这两个 kind 是**导入期**的知识，不是 Nous 的文档契约：Nous 自己的名字/模型走 12c 落地的
//! 文档（`pi.agent` / `pi.session`）。所以这里的常量带 `LEGACY_` 前缀，别在别处引用。
//!
//! ## 这一层**不**填的字段
//!
//! `thinkingLevels` / `skills` / `template` / `readOnly` / `archived` / `updatedAt` 在旧库里
//! 没有可读的来源：它们是生效值/墓碑，得等 12b（归档拆除）与 12c（文档契约）落地。
//! 这里给 `[]` / `null` / `false`，`wire.md` 允许这些值（`name` 给 `""` 也有明文规矩：
//! **本库不生成默认名**）。
//!
//! ## delta 不静默忽略
//!
//! 一份**旧引擎**文档最新一条 revision 如果是 `delta`，说明有人写过增量 —— 这些文档
//! （名字 / 模型）没有重放规则（12c），于是**明确失败**（[`StorageError::UndecodedDelta`]），
//! 不拿旧 base 冒充当前值。
//!
//! 例外只有一处，而且是必须的：`pi.live` 是**我们自己**写的文档，`#113` 之后 partial 就是
//! delta（`generation.message` 每 100ms 一个增量）。SSE 快照要从它里取 `generation.message`
//! —— 不重放的话，客户端在生成中途**重连就 500**（`delta replay is not wired`）。
//! 重放用的是同一个 `pi_chord` 编解码：写的人与读的人是同一份实现，不是两套约定。

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use super::import::ImportedStore;
use super::sqlite::rows::decode_indexed_string;
use crate::error::{Result, StorageError};

/// 旧引擎放会话名的文档种类（session 作用域）。
pub const LEGACY_NAMES_DOCUMENT_KIND: &str = "qrd3wh.sessions";
/// 放模型与思考档位的文档种类（conversation 作用域）。
pub const AGENT_DOCUMENT_KIND: &str = "pi.agent";
/// 放运行态（`generation.message` / `tools` …）的文档种类（conversation 作用域）。
/// 名称与 `harness::generation::LIVE_KIND` 一致；这一层是导入期的只读知识，不反向依赖 harness。
pub const LIVE_DOCUMENT_KIND: &str = "pi.live";

/// `GET /v1/sessions` 的一条。字段名照 `wire.md`（`camelCase`，`null` 照样输出）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionItem {
    pub id: i64,
    pub name: String,
    pub parent: Option<SessionParent>,
    pub owner: Option<SessionOwner>,
    pub model: Option<String>,
    pub thinking_level: Option<String>,
    pub thinking_levels: Vec<String>,
    pub skills: Vec<String>,
    pub template: Option<String>,
    /// 会话执行在哪台机器上（`pi.agent.machine`）；`None` = 本机。
    pub machine: Option<String>,
    /// 会话工作目录（`pi.agent.cwd`）；`None` = 装配根。
    pub cwd: Option<String>,
    pub read_only: bool,
    pub busy: Option<String>,
    pub updated_at: Option<i64>,
    pub last: Option<SessionLast>,
    pub archived: Option<SessionArchived>,
    /// 置顶投影：从 `qrd3wh.sessions` 的 `pins.ids` 合并，不另存一份状态。
    pub pinned: bool,
}

/// `parent: {id, at}`：fork 来源与会话内的父 entry。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionParent {
    pub id: i64,
    pub at: i64,
}

/// `owner: {conversationId, taskId}`：创建者边（归属/子树中止用）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOwner {
    pub conversation_id: i64,
    pub task_id: i64,
}

/// `last: {id, kind, text}`：最后一条 entry 的摘要。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionLast {
    pub id: i64,
    pub kind: String,
    pub text: String,
}

/// `archived: {at, gen, purged}`：归档墓碑。本层永远是 `None`（12b 落地）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionArchived {
    pub at: i64,
    pub gen: String,
    pub purged: bool,
}

/// 把全部会话渲染成会话树，**新的在前**（`wire.md`）。
///
/// 没有模型编目时的入口：档位表诚实给 `[]`。
pub fn render_sessions(store: &ImportedStore) -> Result<Vec<SessionItem>> {
    render_sessions_with_levels(store, &BTreeMap::new())
}

/// 同上，但把 `device` 编目的档位表按 `"provider/modelId"` 注入。
///
/// durable 是 kernel，不依赖 app 层的 `nous-device`；编目只以纯数据传进来。
pub fn render_sessions_with_levels(
    store: &ImportedStore,
    model_levels: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<SessionItem>> {
    let (names, pins, archived, templates) = legacy_session_state(store)?;
    let mut items = Vec::with_capacity(store.conversations.len());
    for row in &store.conversations {
        let id = integer(row, "id")?;
        let record: Value = record_of(row)?;
        let agent = agent_state(store, id)?;
        items.push(SessionItem {
            id,
            name: names.get(&id).cloned().unwrap_or_default(),
            parent: record.get("parent").and_then(|parent| {
                Some(SessionParent {
                    id: parent.get("conversationId")?.as_i64()?,
                    at: parent.get("at")?.as_i64()?,
                })
            }),
            owner: record.get("owner").and_then(|owner| {
                Some(SessionOwner {
                    conversation_id: owner.get("conversationId")?.as_i64()?,
                    task_id: owner.get("taskId")?.as_i64()?,
                })
            }),
            model: agent.model.clone(),
            thinking_level: agent.thinking_level,
            thinking_levels: agent.model.as_ref()
                .and_then(|model| model_levels.get(model))
                .cloned()
                .unwrap_or_default(),
            skills: agent.skills.clone(),
            template: templates.get(&id).cloned(),
            machine: agent.machine.clone(),
            cwd: agent.cwd.clone(),
            read_only: false,
            busy: busy(store, id)?,
            updated_at: latest_entry_timestamp(store, id)?,
            last: last_entry(store, id)?,
            // 墓碑是 qrd3wh.sessions 的 archived 键；没有键就是 null。
            archived: archived.get(&id).cloned(),
            pinned: pins.iter().any(|pin| pin.parse::<i64>() == Ok(id)),
        });
    }
    // 新的在前。
    items.sort_by_key(|item| std::cmp::Reverse(item.id));
    // 置顶按 `pins.ids` 的先后顺序；未置顶保持原顺序（新的在前）。
    items.sort_by_key(|item| {
        pins.iter()
            .position(|pin| pin.parse::<i64>() == Ok(item.id))
            .unwrap_or(pins.len())
    });
    Ok(items)
}

/// `GET /v1/sessions/:id/entries` 的形状，**新的在前**。
///
/// `{id, kind, text, parent, model}`：
///
/// - `id` / `kind` / `text` / `parent` 是 `wire.md` 点名依赖的四个；`parent` 取 entry 记录里的
///   `head`（entry 的父指针，和会话树的 `parent` 不是一回事）。
/// - `model` 原样透传（**不裁**）：`/v1/entries` 不给时间，`snapshot.entries[].model[].timestamp`
///   是 SSE 客户端唯一的时间源（`wire.md`）。裁掉它，客户端就没法按天分组。
///
/// 没有分页：`#22` 的 snapshot 要整份历史；`?limit=` 的游标留给 `/v1/entries` 那张票。
pub fn render_entries(store: &ImportedStore, conversation_id: i64) -> Result<Vec<Value>> {
    Ok(entry_items(store, conversation_id)?
        .into_iter()
        .map(|(_, item)| item)
        .collect())
}

/// `GET /v1/sessions/:id/entries` 的一页：`(items, next)`，新的在前。
///
/// `limit` 由调用方夹到 `1..=`[`ENTRIES_MAX_LIMIT`]；`cursor` 只带 `id` 与方向（不透明，
/// 客户端原样回传）。`next` 只在后面还有东西时出现。
pub fn render_entries_page(
    store: &ImportedStore,
    conversation_id: i64,
    limit: usize,
    cursor: Option<&crate::storage::cursor::Cursor>,
) -> Result<(Vec<Value>, Option<crate::storage::cursor::Cursor>)> {
    use crate::storage::cursor::{Cursor, ScanOrder};
    let after = cursor.map(|cursor| cursor.after).unwrap_or(i64::MAX);
    let mut items: Vec<(i64, Value)> = entry_items(store, conversation_id)?
        .into_iter()
        .filter(|(id, _)| *id < after)
        .collect();
    let next = if items.len() > limit {
        items.truncate(limit);
        items
            .last()
            .map(|(id, _)| Cursor::new(*id, ScanOrder::Descending))
    } else {
        None
    };
    Ok((items.into_iter().map(|(_, item)| item).collect(), next))
}

/// `wire.md` 的 `/v1/entries` 单条上限。超了**截断不报错**。
pub const ENTRIES_MAX_LIMIT: usize = 1000;

/// 一条会话里的**有效 edit 表**：`target entry id → (决定它的 entry id, edit 原文)`。
///
/// 折表本身是 `crate::harness::edits::effective_edits` 的**唯一实现**（与
/// `active_messages` / `context_view` / 写面窗口同一份规则）：按 entry id 升序走，后出现的
/// 覆盖先出现的；同一个 entry 的 `edits` 数组内部也按数组顺序覆盖。投影只是把这张表读成两个
/// 字段，不另立一套规则。
type EditTable<'a> = crate::harness::edits::EffectiveEdits<'a>;

/// 把 `(entry id, record)` 折成有效 edit 表。
///
/// 条件只看「这条 entry 有没有 `edits`」，**不看 `kind`**：引擎的 latest-wins 也不看
/// kind，投影要是只认 `pi.context-edit`，就会和模型实际收到的上下文说两套话。
fn fold_edits<'a>(rows: impl IntoIterator<Item = (i64, &'a Value)>) -> EditTable<'a> {
    crate::harness::edits::effective_edits(rows)
}

/// 投影用的排除集：`target → 那条 `omit` 的 entry id`。
///
/// `replace`（restore 的写法）意味「没有排除」，所以它不出现在这里 —— 投影给客户端的是
/// `false` / `null`，而不是「谁取消过」。
fn exclusions(table: &EditTable<'_>) -> BTreeMap<i64, i64> {
    table
        .iter()
        .filter(|(_, (_, edit))| edit.get("action").and_then(Value::as_str) == Some("omit"))
        .map(|(target, (by, _))| (*target, *by))
        .collect()
}

/// 一条 entry 行 → `wire.md` 的形状（两条读法共用同一份投影）。
///
/// 导出（[`entry_items`]）与按会话查询（[`render_entries_query`]）**必须**走同一个函数：
/// 否则两条路会悄悄漂成两种 JSON，而这种漂移只有在客户端上才看得出来。
///
/// `excluded` 是**整条会话**的有效排除集（[`fold_edits`] / [`exclusions`]），不是这一页的：
/// 一页只装被排除的那条时，投影也必须说得出它被谁排除。调用者负责先算出来再传进来 ——
/// **不许**在路由层补字段（`#166`）。
fn entry_item(id: i64, record: &Value, excluded: &BTreeMap<i64, i64>) -> Value {
    let mut item = serde_json::Map::new();
    item.insert("id".into(), Value::from(id));
    item.insert(
        "kind".into(),
        Value::from(record.get("kind").and_then(Value::as_str).unwrap_or_default()),
    );
    item.insert("text".into(), Value::from(entry_text(record)));
    item.insert(
        "parent".into(),
        record.get("head").cloned().unwrap_or(Value::Null),
    );
    match excluded.get(&id) {
        Some(by) => {
            item.insert("contextExcluded".into(), Value::Bool(true));
            item.insert("contextExcludedBy".into(), Value::from(*by));
        }
        None => {
            item.insert("contextExcluded".into(), Value::Bool(false));
            item.insert("contextExcludedBy".into(), Value::Null);
        }
    }
    if let Some(model) = record.get("model") {
        item.insert("model".into(), model.clone());
    }
    Value::Object(item)
}

/// 一条会话里**带 `edits` 的 entry**：`(id, record)`，按 id 升序。
///
/// `entries` 表没有 `kind` 列（`docs/storage.md` 只拆了查询用的那几列），所以只能
/// `json_extract`；条件用「有 `edits`」而不是 `kind = 'pi.context-edit'`，理由见 [`fold_edits`]。
/// 扫描限定在 `conversation_id`（`entries_by_conversation` 索引）—— 与两条 entry 读面
/// **同一个可见范围**：fork 祖先不在这条读面里，投影也不替它编一份。
fn edit_rows_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Vec<(i64, Value)>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let rows = db.all(
        &format!(
            "SELECT id, record FROM {} WHERE conversation_id = ? \
             AND json_extract(record, '$.edits') IS NOT NULL ORDER BY id",
            schema.table("entries")
        ),
        &[Cell::Integer(conversation_id)],
    )?;
    rows.iter()
        .map(|row| Ok((integer(row, "id")?, record_of(row)?)))
        .collect()
}

/// 直查版的有效排除集。额外一次扫描（只回带 `edits` 的行），不把整条会话读进内存。
fn exclusions_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<BTreeMap<i64, i64>> {
    let rows = edit_rows_query(db, schema, conversation_id)?;
    Ok(exclusions(&fold_edits(
        rows.iter().map(|(id, record)| (*id, record)),
    )))
}

/// 一份会话的**整段**历史，新的在前 —— 按 `conversation_id` 直查。
///
/// ## 为什么要有这条路
///
/// 直查版：从库渲染全部会话树，**与 [`render_sessions_with_levels`] 同一形状**，
/// 但每张表都把过滤下推到 SQL —— 成本只跟会话数和它们自己的行数有关，
/// 跟库里堆了多少 `document_revisions`（partial 100ms 一条）全都无关。
///
/// 差别在 `pi.live` 的当前值：导出版用 [`replayed_content`]（整张 revisions 表逐行筛）；
/// 这里按 `document_id` 下推，只读本文档的 base + delta 尾巴 ——
/// 与 `storage/documents.rs` 的 `materialize_inner` 同一条重放规则，不是两套约定。
pub fn render_sessions_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    model_levels: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<SessionItem>> {

    let conversations: Vec<(i64, Value)> = db
        .all(&format!(
            "SELECT id, record FROM {} ORDER BY id",
            schema.table("conversations")
        ), &[])?
        .iter()
        .map(|row| Ok((integer(row, "id")?, record_of(row)?)))
        .collect::<Result<_>>()?;

    // 名字/置顶/归档/模板：同一份 session 作用域单例文档。
    let (names, pins, archived, templates) =
        legacy_session_state_query(db, schema)?;

    let mut items = Vec::with_capacity(conversations.len());
    for (id, record) in &conversations {
        let agent = agent_state_query(db, schema, *id)?;
        items.push(SessionItem {
            id: *id,
            name: names.get(id).cloned().unwrap_or_default(),
            parent: record.get("parent").and_then(|parent| {
                Some(SessionParent {
                    id: parent.get("conversationId")?.as_i64()?,
                    at: parent.get("at")?.as_i64()?,
                })
            }),
            owner: record.get("owner").and_then(|owner| {
                Some(SessionOwner {
                    conversation_id: owner.get("conversationId")?.as_i64()?,
                    task_id: owner.get("taskId")?.as_i64()?,
                })
            }),
            model: agent.model.clone(),
            thinking_level: agent.thinking_level,
            thinking_levels: agent.model.as_ref()
                .and_then(|model| model_levels.get(model))
                .cloned()
                .unwrap_or_default(),
            skills: agent.skills.clone(),
            template: templates.get(id).cloned(),
            machine: agent.machine.clone(),
            cwd: agent.cwd.clone(),
            read_only: false,
            busy: busy_query(db, schema, *id)?,
            updated_at: latest_entry_timestamp_query(db, schema, *id)?,
            last: last_entry_query(db, schema, *id)?,
            archived: archived.get(id).cloned(),
            pinned: pins.iter().any(|pin| pin.parse::<i64>() == Ok(*id)),
        });
    }
    items.sort_by_key(|item| std::cmp::Reverse(item.id));
    items.sort_by_key(|item| {
        pins.iter()
            .position(|pin| pin.parse::<i64>() == Ok(item.id))
            .unwrap_or(pins.len())
    });
    Ok(items)
}

/// [`legacy_session_state`] 的直查版：只读 `qrd3wh.sessions` 那一份文档，
/// 旧引擎会话状态的四元组：id → 名字、置顶顺序、id → 归档墓碑、id → #72 模板。
type LegacySessionState =
    (BTreeMap<i64, String>, Vec<String>, BTreeMap<i64, SessionArchived>, BTreeMap<i64, String>);

/// 过滤下推到 `kind` / `scope` 列。
fn legacy_session_state_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
) -> Result<LegacySessionState> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let mut names = BTreeMap::new();
    let mut pins = Vec::new();
    let mut archived = BTreeMap::new();
    let mut templates = BTreeMap::new();
    for row in db.all(
        &format!(
            "SELECT id FROM {} WHERE kind = ? AND scope_kind = 'session'",
            schema.table("documents")
        ),
        &[Cell::Text(super::sqlite::rows::encode_indexed_string(
            LEGACY_NAMES_DOCUMENT_KIND,
        ))],
    )? {
        let id = integer(&row, "id")?;
        let Some(content) = latest_base_content_query(db, schema, id)? else {
            continue;
        };
        if let Some(map) = content.get("names").and_then(Value::as_object) {
            for (key, value) in map {
                if let (Ok(id), Some(name)) = (key.parse::<i64>(), value.as_str()) {
                    names.insert(id, name.to_string());
                }
            }
        }
        if let Some(ids) = content
            .get("pins")
            .and_then(|pins| pins.get("ids"))
            .and_then(Value::as_array)
        {
            pins.extend(ids.iter().filter_map(Value::as_str).map(str::to_string));
        }
        if let Some(tombstones) = content.get("archived").and_then(Value::as_object) {
            for (key, value) in tombstones {
                let Ok(id) = key.parse::<i64>() else { continue };
                let Some(at) = value.get("at").and_then(Value::as_i64) else { continue };
                let Some(gen) = value.get("gen").and_then(Value::as_str) else { continue };
                let Some(purged) = value.get("purged").and_then(Value::as_bool) else { continue };
                archived.insert(id, SessionArchived { at, gen: gen.to_string(), purged });
            }
        }
        if let Some(map) = content.get("templates").and_then(Value::as_object) {
            for (key, value) in map {
                if let (Ok(id), Some(template)) = (key.parse::<i64>(), value.as_str()) {
                    templates.insert(id, template.to_string());
                }
            }
        }
    }
    Ok((names, pins, archived, templates))
}

/// [`agent_state`] 的直查版：`pi.agent` 按地址（kind + 作用域）下推。
fn agent_state_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<AgentState> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let rows = db.all(
        &format!(
            "SELECT id FROM {} WHERE kind = ? AND scope_kind = 'conversation' AND owner_id = ?",
            schema.table("documents")
        ),
        &[
            Cell::Text(super::sqlite::rows::encode_indexed_string(AGENT_DOCUMENT_KIND)),
            Cell::Integer(conversation_id),
        ],
    )?;
    for row in rows {
        let Some(content) =
            latest_base_content_query(db, schema, integer(&row, "id")?)?
        else {
            continue;
        };
        let model = content.get("model").and_then(|model| {
            let provider = model.get("provider")?.as_str()?;
            let model_id = model.get("modelId")?.as_str()?;
            Some(format!("{provider}/{model_id}"))
        });
        let thinking_level = content
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .map(str::to_string);
        let machine = content
            .get("machine")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|machine| !machine.is_empty())
            .map(str::to_string);
        let cwd = content
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_string);
        let skills = content
            .get("skills")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        return Ok(AgentState {
            model,
            thinking_level,
            machine,
            cwd,
            skills,
        });
    }
    Ok(AgentState::default())
}

/// [`latest_base_content`] 的直查版：只读本文档最新一条 revision，
/// 按 `document_id` 下推。最新是 delta 时同样**明确失败**（同一条规矩，不拿旧 base 冒充）。
fn latest_base_content_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    document_id: i64,
) -> Result<Option<Value>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let row = db.get(
        &format!(
            "SELECT kind, content FROM {} WHERE document_id = ? ORDER BY seq DESC LIMIT 1",
            schema.table("document_revisions")
        ),
        &[Cell::Integer(document_id)],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let kind = text(&row, "kind")?.to_string();
    if kind != "base" {
        return Err(StorageError::UndecodedDelta { document_id });
    }
    Ok(Some(serde_json::from_str(text(&row, "content")?)?))
}

/// [`busy`] 的直查版。
fn busy_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Option<String>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let row = db.get(
        &format!(
            "SELECT status FROM {} WHERE conversation_id = ? AND status != 'terminal' \
             ORDER BY id DESC LIMIT 1",
            schema.table("tasks")
        ),
        &[Cell::Integer(conversation_id)],
    )?;
    row.map(|row| text(&row, "status").map(str::to_string)).transpose()
}

/// [`latest_entry_timestamp`] 的直查版：最新一条带时间戳的 entry。
fn latest_entry_timestamp_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Option<i64>> {
    // 时间戳在 record 里，不能在 SQL 里筛；取最新若干条逐条向后找（极小概率要回退几条）。
    for row in db.all(
        &format!(
            "SELECT id, record FROM {} WHERE conversation_id = ? ORDER BY id DESC LIMIT 32",
            schema.table("entries")
        ),
        &[pi_chord::sqlite::SqliteValue::Integer(conversation_id)],
    )? {
        let record = record_of(&row)?;
        if let Some(timestamp) = record
            .get("model")
            .and_then(Value::as_array)
            .and_then(|model| model.first())
            .and_then(|message| message.get("timestamp"))
            .and_then(Value::as_i64)
        {
            return Ok(Some(timestamp));
        }
    }
    Ok(None)
}

/// [`last_entry`] 的直查版：id 最大的那条 entry 的摘要。
fn last_entry_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Option<SessionLast>> {
    let row = db.get(
        &format!(
            "SELECT id, record FROM {} WHERE conversation_id = ? ORDER BY id DESC LIMIT 1",
            schema.table("entries")
        ),
        &[pi_chord::sqlite::SqliteValue::Integer(conversation_id)],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id = integer(&row, "id")?;
    let record = record_of(&row)?;
    Ok(Some(SessionLast {
        id,
        kind: record
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        text: entry_text(&record),
    }))
}

/// [`render_entries`] 是**导入器**的读法：它拿到的是一份已经全库读进内存的
/// [`ImportedStore`]，只能逐行过滤。拿它当端点读路径，成本就是「整库 × 每次请求」——
/// 线上 13 万行心跳把 `/v1/sessions/:id/entries` 拖到了 5 秒（客户端 10 秒超时 →
/// 「拉历史失败」）。这里走 `entries(conversation_id)` 的索引，成本只跟**这一条会话**
/// 的历史行数有关，跟别的会话、跟库里堆了多少东西全都无关。
///
/// `entries` 表有 `conversation_id` 上的索引（见 `docs/storage.md` §2 的拆列约定）。
pub fn render_entries_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Vec<Value>> {
    let rows = db.all(
        &format!(
            "SELECT id, record FROM {} WHERE conversation_id = ? ORDER BY id DESC",
            schema.table("entries")
        ),
        &[pi_chord::sqlite::SqliteValue::Integer(conversation_id)],
    )?;
    let excluded = exclusions_query(db, schema, conversation_id)?;
    rows.iter()
        .map(|row| Ok(entry_item(integer(row, "id")?, &record_of(row)?, &excluded)))
        .collect()
}

/// `GET /v1/sessions/:id/entries` 的一页，直查版：新的在前，`limit + 1` 取一条探底。
pub fn render_entries_page_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
    limit: usize,
    cursor: Option<&crate::storage::cursor::Cursor>,
) -> Result<(Vec<Value>, Option<crate::storage::cursor::Cursor>)> {
    use crate::storage::cursor::{Cursor, ScanOrder};
    use pi_chord::sqlite::SqliteValue as Cell;
    let after = cursor.map(|cursor| cursor.after).unwrap_or(i64::MAX);
    let rows = db.all(
        &format!(
            "SELECT id, record FROM {} WHERE conversation_id = ? AND id < ? \
             ORDER BY id DESC LIMIT ?",
            schema.table("entries")
        ),
        &[
            Cell::Integer(conversation_id),
            Cell::Integer(after),
            Cell::Integer(limit as i64 + 1),
        ],
    )?;
    let mut items: Vec<(i64, Value)> = Vec::with_capacity(rows.len());
    let excluded = exclusions_query(db, schema, conversation_id)?;
    for row in &rows {
        let id = integer(row, "id")?;
        items.push((id, entry_item(id, &record_of(row)?, &excluded)));
    }
    let next = if items.len() > limit {
        items.truncate(limit);
        items
            .last()
            .map(|(id, _)| Cursor::new(*id, ScanOrder::Descending))
    } else {
        None
    };
    Ok((items.into_iter().map(|(_, item)| item).collect(), next))
}

/// 会话在不在 —— 一条 `SELECT 1`，不是「把全部会话渲染出来再找」。
///
/// 端点层用它判 404（`routes.rs` 的 `entries` / `messages`）。早先的实现走
/// [`SessionSource::sessions`](crate::storage::sessions)，于是每个 `entries` 请求
/// 都把整库读两遍（一次 exists、一次取页）—— 实测 5 秒里有 2.5 秒是这条布尔值。
pub fn conversation_exists(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<bool> {
    use pi_chord::sqlite::SqliteValue as Cell;
    Ok(db
        .get(
            &format!("SELECT 1 AS present FROM {} WHERE id = ?", schema.table("conversations")),
            &[Cell::Integer(conversation_id)],
        )?
        .is_some())
}

fn entry_items(store: &ImportedStore, conversation_id: i64) -> Result<Vec<(i64, Value)>> {
    // 导入器手里是「全库已读进内存」的行：过滤与排序都在内存里做，但规则与直查版
    // （[`edit_rows_query`]）**同一条**：只看 `conversation_id`，按 id 升序折 latest-wins。
    let mut rows: Vec<(i64, Value)> = Vec::new();
    for row in &store.entries {
        if integer(row, "conversation_id")? != conversation_id {
            continue;
        }
        rows.push((integer(row, "id")?, record_of(row)?));
    }
    rows.sort_by_key(|(id, _)| *id);
    let excluded = exclusions(&fold_edits(
        rows.iter().map(|(id, record)| (*id, record)),
    ));
    let mut items: Vec<(i64, Value)> = rows
        .iter()
        .map(|(id, record)| (*id, entry_item(*id, record, &excluded)))
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse(item.0));
    Ok(items)
}

/// `snapshot.generation.message`：会话里正在生成的那条消息（没有就是 `None`）。
///
/// 来源是 `pi.live` 文档（conversation 作用域）最新 base 的 `generation.message`。旧 fixture
/// 的 revision 全是 `base`；最新一条是 `delta` 时 [`latest_base_content`] 会明确失败（同
/// [`render_sessions`] 的规矩：不拿旧 base 冒充当前值）。
pub fn render_live_message(store: &ImportedStore, conversation_id: i64) -> Result<Option<Value>> {
    for row in &store.documents {
        let kind = decode_indexed_string(text(row, "kind")?)?;
        if kind != LIVE_DOCUMENT_KIND || integer(row, "owner_id")? != conversation_id {
            continue;
        }
        let Some(content) = replayed_content(store, integer(row, "id")?)? else {
            continue;
        };
        let message = content
            .get("generation")
            .and_then(|generation| generation.get("message"))
            .cloned();
        if message.is_some() {
            return Ok(message);
        }
    }
    Ok(None)
}

/// [`render_live_message`] 的直查版：`pi.live` 按地址下推到 `documents` 表，
/// 重放只读本文档的 revision（按 `document_id` 下推，`ORDER BY seq`）。
///
/// 重放规则与导出版（[`replayed_content`]）、与 `storage/documents.rs` 的
/// `materialize_inner` 是同一条：base + 按 seq 升序的 delta，不是两套约定。
pub fn render_live_message_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Option<Value>> {
    let live = conversation_live_query(db, schema, conversation_id)?;
    Ok(live.and_then(|content| {
        content
            .get("generation")
            .and_then(|generation| generation.get("message"))
            .cloned()
    }))
}

/// 一条会话**完整的** `pi.live` 值（`#156`：SSE 首帧的基线不能只有
/// `generation.message`）。没有文档或没读过任何 revision 时是 `None`。
///
/// 重放与 [`render_live_message_query`] 同一段实现 —— 两条查询读同一份事实，
/// 不许各自拼一棵树。
pub fn conversation_live_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Option<Value>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let rows = db.all(
        &format!(
            "SELECT id FROM {} WHERE kind = ? AND scope_kind = 'conversation' AND owner_id = ? \
             AND retired_at IS NULL ORDER BY id",
            schema.table("documents")
        ),
        &[
            Cell::Text(super::sqlite::rows::encode_indexed_string(
                LIVE_DOCUMENT_KIND,
            )),
            Cell::Integer(conversation_id),
        ],
    )?;
    for row in rows {
        let document_id = integer(&row, "id")?;
        if let Some(value) = replay_document_query(db, schema, document_id)? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// 一份文档在当前点上的完整值：最新 base + 之后按 seq 升序的全部 delta。
///
/// 与 [`conversation_live_query`] 同一段重放；也用于会话作用域的 `pi.inbox` /
/// `pi.agent` 等文档（`#156` 的快照）。
pub fn replay_document_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    document_id: i64,
) -> Result<Option<Value>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let mut value: Option<Value> = None;
    let tail = db.all(
        &format!(
            "SELECT kind, content FROM {} WHERE document_id = ? ORDER BY seq",
            schema.table("document_revisions")
        ),
        &[Cell::Integer(document_id)],
    )?;
    let mut saw_any = false;
    for revision in tail {
        saw_any = true;
        let kind = text(&revision, "kind")?;
        let content = text(&revision, "content")?;
        if kind == "base" {
            value = Some(serde_json::from_str(content)?);
            continue;
        }
        let Some(current) = value.as_mut() else {
            return Err(StorageError::UndecodedDelta { document_id });
        };
        let wire: Vec<Value> = serde_json::from_str(content)?;
        let mut decoder = pi_chord::delta::codec::Decoder::new();
        let ops = decoder
            .decode(&wire)
            .map_err(|error| StorageError::Shape(format!("delta decode: {error:?}")))?;
        pi_chord::delta::apply::apply_in_place(current, &ops)
            .map_err(|error| StorageError::Shape(format!("delta apply: {error:?}")))?;
    }
    Ok(if saw_any { value } else { None })
}

/// 提交线的当前切点：**已经落库的最后一个 `seq`**。
///
/// `durable_metadata.next_seq` 是「下一个要分配的」，每次真提交推进一格
/// （`storage::storage::commit`），被拒绝的批不推进。空库 = `0`（对齐
/// `next_seq` 的初始值 1）。
pub fn current_seq_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
) -> Result<i64> {
    let row = db
        .get(
            &format!(
                "SELECT next_seq FROM {} WHERE singleton = 1",
                schema.table("durable_metadata")
            ),
            &[],
        )?
        .ok_or_else(|| StorageError::Shape("durable_metadata has no singleton row".into()))?;
    let next_seq = integer(&row, "next_seq")?;
    Ok(next_seq.saturating_sub(1))
}

/// 会话的活任务（`status != 'terminal'`，按 id 升序）。
///
/// 终态任务不进快照：它们的结果已经在 entry / 提交里，塞进首帧只会随库龄增长
/// （线上调度器心跳有十几万行）。`taskId` 仍然是稳定身份。
pub fn conversation_tasks_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Vec<Value>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let rows = db.all(
        &format!(
            "SELECT record FROM {} WHERE conversation_id = ? AND status != 'terminal' ORDER BY id",
            schema.table("tasks")
        ),
        &[Cell::Integer(conversation_id)],
    )?;
    rows.iter().map(record_of).collect()
}

/// 会话里**还没收场**的提交（`queued` / `placed` / `unanswered`），按 id 升序。
///
/// 这个顺序**不是**队列顺序（`#160` F1：唯一真相是 `pi.inbox.items[]` 的数组顺序）；
/// 这里只保证稳定可断言，客户端按 `id` 与队列项 / run 的 `inputs` 关联。
pub fn conversation_submissions_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Vec<Value>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let rows = db.all(
        &format!(
            "SELECT record FROM {} WHERE conversation_id = ? AND status != 'done' ORDER BY id",
            schema.table("submissions")
        ),
        &[Cell::Integer(conversation_id)],
    )?;
    rows.iter().map(record_of).collect()
}

/// 会话作用域的文档（活着的），每条带 `{documentId, kind, key, value}`。
///
/// `value` 是**当前点的完整值**（不是 delta）：`pi.inbox` 的队列顺序、`pi.agent` 的
/// 选中项、`pi.ext` 的扩展状态都靠它，客户端不该自己去重放 revision。
pub fn conversation_documents_query(
    db: &dyn pi_chord::sqlite::SqliteExecutor,
    schema: &super::sqlite::schema::SqliteSchema,
    conversation_id: i64,
) -> Result<Vec<Value>> {
    use pi_chord::sqlite::SqliteValue as Cell;
    let rows = db.all(
        &format!(
            "SELECT id, kind, key_value FROM {} WHERE scope_kind = 'conversation' AND owner_id = ? \
             AND retired_at IS NULL ORDER BY id",
            schema.table("documents")
        ),
        &[Cell::Integer(conversation_id)],
    )?;
    let mut documents = Vec::with_capacity(rows.len());
    for row in rows {
        let document_id = integer(&row, "id")?;
        let kind = decode_indexed_string(text(&row, "kind")?)?;
        let key = text(&row, "key_value")?;
        if let Some(value) = replay_document_query(db, schema, document_id)? {
            documents.push(serde_json::json!({
                "documentId": document_id,
                "kind": kind,
                // 地址里的 `key`：空串是合法地址（`key` 缺席与 `key: ""` 不同，见 scans.rs），
                // 这里原样给出，不替客户端猜。
                "key": key,
                "value": value,
            }));
        }
    }
    Ok(documents)
}


/// 旧引擎的 `names` 表：会话 id → 名字，外加同一份文档里的置顶 id 顺序、归档墓碑与 #72 模板。
pub(crate) fn legacy_session_state(
    store: &ImportedStore,
) -> Result<LegacySessionState> {
    let mut names = BTreeMap::new();
    let mut pins = Vec::new();
    let mut archived = BTreeMap::new();
    let mut templates = BTreeMap::new();
    for row in &store.documents {
        let kind = decode_indexed_string(text(row, "kind")?)?;
        if kind != LEGACY_NAMES_DOCUMENT_KIND {
            continue;
        }
        let Some(content) = latest_base_content(store, integer(row, "id")?)? else {
            continue;
        };
        if let Some(map) = content.get("names").and_then(Value::as_object) {
            for (key, value) in map {
                if let (Ok(id), Some(name)) = (key.parse::<i64>(), value.as_str()) {
                    names.insert(id, name.to_string());
                }
            }
        }
        if let Some(ids) = content
            .get("pins")
            .and_then(|pins| pins.get("ids"))
            .and_then(Value::as_array)
        {
            pins.extend(ids.iter().filter_map(Value::as_str).map(str::to_string));
        }
        if let Some(tombstones) = content.get("archived").and_then(Value::as_object) {
            for (key, value) in tombstones {
                let Ok(id) = key.parse::<i64>() else { continue };
                let Some(at) = value.get("at").and_then(Value::as_i64) else { continue };
                let Some(gen) = value.get("gen").and_then(Value::as_str) else { continue };
                let Some(purged) = value.get("purged").and_then(Value::as_bool) else { continue };
                archived.insert(id, SessionArchived { at, gen: gen.to_string(), purged });
            }
        }
        // #72：template 是单值，和 names / archived 住同一份文档。
        if let Some(map) = content.get("templates").and_then(Value::as_object) {
            for (key, value) in map {
                if let (Ok(id), Some(template)) = (key.parse::<i64>(), value.as_str()) {
                    templates.insert(id, template.to_string());
                }
            }
        }
    }
    Ok((names, pins, archived, templates))
}

/// 一份会话的 `pi.agent` 快照：模型、思考档位、执行环境与选中的技能。
#[derive(Default)]
struct AgentState {
    model: Option<String>,
    thinking_level: Option<String>,
    machine: Option<String>,
    cwd: Option<String>,
    skills: Vec<String>,
}

fn agent_state(store: &ImportedStore, conversation_id: i64) -> Result<AgentState> {
    for row in &store.documents {
        let kind = decode_indexed_string(text(row, "kind")?)?;
        if kind != AGENT_DOCUMENT_KIND || integer(row, "owner_id")? != conversation_id {
            continue;
        }
        let Some(content) = latest_base_content(store, integer(row, "id")?)? else {
            continue;
        };
        let model = content.get("model").and_then(|model| {
            let provider = model.get("provider")?.as_str()?;
            let model_id = model.get("modelId")?.as_str()?;
            Some(format!("{provider}/{model_id}"))
        });
        let thinking_level = content
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .map(str::to_string);
        let machine = content
            .get("machine")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|machine| !machine.is_empty())
            .map(str::to_string);
        let cwd = content
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_string);
        let skills = content
            .get("skills")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        return Ok(AgentState {
            model,
            thinking_level,
            machine,
            cwd,
            skills,
        });
    }
    Ok(AgentState::default())
}

/// 一份**由我们自己的写者写出来的**文档的当前值：最新 base + 它之后的 delta，按 seq
/// 升序逐个重放。
///
/// 与 [`latest_base_content`] 的分工：那个读的是旧引擎文档（最新一条是 delta 就一律当脏数据
/// 报错）；这个读 `pi.live`（partial 就是 delta）。链首不是 base（没有 base 可重放）仍然报错
/// —— 那是坏库，不是空值。
///
/// **已知代价**：这里为了重放把**整张 `document_revisions`** 走一遍再筛本文档（`render_live_message`
/// 的循环里每份 live 文档一次）。partial 100ms 一条之后，快照成本是 O(文档 × revision)。
/// 今天一次重连只算一次，够用；要优化就按 `document_id` 把过滤下推到 SQL，再只重放最后一段
/// （`docs/decisions.md` 2026-12-01 那条的「已知代价」与反悔点）。
fn replayed_content(store: &ImportedStore, document_id: i64) -> Result<Option<Value>> {
    let mut revisions: Vec<(i64, String, String)> = Vec::new();
    for row in &store.document_revisions {
        if integer(row, "document_id")? != document_id {
            continue;
        }
        revisions.push((
            integer(row, "seq")?,
            text(row, "kind")?.to_string(),
            text(row, "content")?.to_string(),
        ));
    }
    revisions.sort_by_key(|(seq, _, _)| *seq);
    let mut value: Option<Value> = None;
    for (_, kind, content) in revisions {
        if kind == "base" {
            value = Some(serde_json::from_str(&content)?);
            continue;
        }
        let Some(current) = value.as_mut() else {
            return Err(StorageError::UndecodedDelta { document_id });
        };
        let wire: Vec<Value> = serde_json::from_str(&content)?;
        let mut decoder = pi_chord::delta::codec::Decoder::new();
        let ops = decoder
            .decode(&wire)
            .map_err(|error| StorageError::Shape(format!("delta decode: {error:?}")))?;
        pi_chord::delta::apply::apply_in_place(current, &ops)
            .map_err(|error| StorageError::Shape(format!("delta apply: {error:?}")))?;
    }
    Ok(value)
}

/// 一篇**旧引擎**文档最新一条 `base` revision 的内容。
///
/// 最新 revision 是 `delta` 时**明确失败**（不拿旧 base 冒充当前值）；没有 revision 时返回
/// `None`（文档还没写过值）。我们自己写的文档（`pi.live`）不要走这里 —— 见 [`replayed_content`]。
pub(crate) fn latest_base_content(store: &ImportedStore, document_id: i64) -> Result<Option<Value>> {
    let mut newest: Option<(i64, &str, &str)> = None;
    for row in &store.document_revisions {
        if integer(row, "document_id")? != document_id {
            continue;
        }
        let seq = integer(row, "seq")?;
        let kind = text(row, "kind")?;
        let content = text(row, "content")?;
        match newest {
            Some((current, _, _)) if seq <= current => {}
            _ => newest = Some((seq, kind, content)),
        }
    }
    let Some((_, kind, content)) = newest else {
        return Ok(None);
    };
    if kind != "base" {
        return Err(StorageError::UndecodedDelta { document_id });
    }
    Ok(Some(serde_json::from_str(content)?))
}

/// 会话的活跃任务状态（`wire.md` 的 `busy`）；没有任何活跃任务就是 `None`。
fn busy(store: &ImportedStore, conversation_id: i64) -> Result<Option<String>> {
    let mut live: Option<(i64, String)> = None;
    for row in &store.tasks {
        if integer(row, "conversation_id")? != conversation_id {
            continue;
        }
        let status = text(row, "status")?;
        if status == "terminal" {
            continue;
        }
        let id = integer(row, "id")?;
        if live.as_ref().is_none_or(|(current, _)| id > *current) {
            live = Some((id, status.to_string()));
        }
    }
    Ok(live.map(|(_, status)| status))
}

/// `updatedAt`：该会话最新 entry 的 `model[0].timestamp`（epoch 毫秒）。
///
/// 时间源是 `entries[].record`（`wire.md` 声明的唯一时间源），不是文件 mtime、
/// 也不是进程时钟。没有 entry 就是 `None` —— 诚实空值，不填 0。
fn latest_entry_timestamp(store: &ImportedStore, conversation_id: i64) -> Result<Option<i64>> {
    let mut newest: Option<(i64, i64)> = None;
    for row in &store.entries {
        if integer(row, "conversation_id")? != conversation_id {
            continue;
        }
        let id = integer(row, "id")?;
        let record = record_of(row)?;
        let timestamp = record
            .get("model")
            .and_then(Value::as_array)
            .and_then(|model| model.first())
            .and_then(|message| message.get("timestamp"))
            .and_then(Value::as_i64);
        if let Some(timestamp) = timestamp {
            if newest.as_ref().is_none_or(|(current, _)| id > *current) {
                newest = Some((id, timestamp));
            }
        }
    }
    Ok(newest.map(|(_, timestamp)| timestamp))
}

/// 会话里 id 最大的那条 entry 的摘要。
fn last_entry(store: &ImportedStore, conversation_id: i64) -> Result<Option<SessionLast>> {
    let mut newest: Option<(i64, Value)> = None;
    for row in &store.entries {
        if integer(row, "conversation_id")? != conversation_id {
            continue;
        }
        let id = integer(row, "id")?;
        if newest.as_ref().is_none_or(|(current, _)| id > *current) {
            newest = Some((id, record_of(row)?));
        }
    }
    let Some((id, record)) = newest else {
        return Ok(None);
    };
    Ok(Some(SessionLast {
        id,
        kind: record
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        text: entry_text(&record),
    }))
}

/// entry 的摘要文本：最后一条 model 消息的文本；没有就空串。
///
/// `content` 既可能是字符串（user/system），也可能是段落数组（assistant 的 `[{type:"text",text}]`）。
pub(crate) fn entry_text(record: &Value) -> String {
    let Some(messages) = record.get("model").and_then(Value::as_array) else {
        return String::new();
    };
    let Some(content) = messages.last().and_then(|message| message.get("content")) else {
        return String::new();
    };
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

pub(crate) fn record_of(row: &pi_chord::sqlite::SqliteRow) -> Result<Value> {
    Ok(serde_json::from_str(text(row, "record")?)?)
}

pub(crate) fn integer(row: &pi_chord::sqlite::SqliteRow, column: &str) -> Result<i64> {
    row.get(column)
        .and_then(|value| value.as_i64())
        .ok_or_else(|| StorageError::Shape(format!("column {column} is missing or not an integer")))
}

pub(crate) fn text<'a>(row: &'a pi_chord::sqlite::SqliteRow, column: &str) -> Result<&'a str> {
    row.get(column)
        .and_then(|value| value.as_str())
        .ok_or_else(|| StorageError::Shape(format!("column {column} is missing or not text")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_chord::sqlite::{SqliteRow, SqliteValue as Cell};
    use serde_json::json;

    fn row(pairs: Vec<(&str, Cell)>) -> SqliteRow {
        pairs.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
    }

    fn store_with_one_delta() -> ImportedStore {
        ImportedStore {
            schema_version: 1,
            next_id: "2".into(),
            next_seq: 1,
            record_ids: vec![],
            conversations: vec![row(vec![
                ("id", Cell::Integer(2)),
                ("owner_conversation_id", Cell::Integer(0)),
                ("owner_task_id", Cell::Integer(0)),
                ("record", Cell::Text("{\"id\":2}".into())),
            ])],
            entries: vec![],
            tasks: vec![],
            submissions: vec![],
            documents: vec![row(vec![
                ("id", Cell::Integer(3)),
                ("kind", Cell::Text("\"pi.agent\"".into())),
                ("family", Cell::Integer(0)),
                ("key_value", Cell::Text("\"\"".into())),
                ("scope_kind", Cell::Text("conversation".into())),
                ("owner_id", Cell::Integer(2)),
                ("created_at", Cell::Integer(1)),
                ("retired_at", Cell::Null),
                ("record", Cell::Text("{\"id\":3}".into())),
            ])],
            document_revisions: vec![
                row(vec![
                    ("document_id", Cell::Integer(3)),
                    ("seq", Cell::Integer(1)),
                    ("kind", Cell::Text("base".into())),
                    ("version", Cell::Integer(1)),
                    ("content", Cell::Text("{\"model\":{\"provider\":\"p\",\"modelId\":\"m\"}}".into())),
                ]),
                row(vec![
                    ("document_id", Cell::Integer(3)),
                    ("seq", Cell::Integer(2)),
                    ("kind", Cell::Text("delta".into())),
                    ("version", Cell::Integer(1)),
                    ("content", Cell::Text("[]".into())),
                ]),
            ],
        }
    }

    /// #113：`pi.live` 的 partial 是 delta。SSE 快照要读得出**当前**消息，
    /// 否则客户端在生成中途一重连就是 500（这条判据就是那个洞的反证）。
    #[test]
    fn a_live_document_replays_its_partial_deltas_instead_of_failing() {
        let base = json!({ "generation": { "attempt": 1 } });
        let partial = json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "half" }],
            "stopReason": "pending"
        });
        // 用**写者那一套**编码（同一个 Encoder），不手抄 wire op 的元组形状。
        let revision = pi_chord::delta::Revision::new(1);
        let mut draft = pi_chord::delta::draft::Draft::new(&base, revision);
        draft
            .set(
                &[pi_chord::delta::Seg::key("generation"), pi_chord::delta::Seg::key("message")],
                partial.clone(),
            )
            .unwrap();
        let ops = pi_chord::delta::codec::Encoder::new()
            .encode(&draft.prepare(revision).unwrap().into_ops());

        let store = ImportedStore {
            schema_version: 1,
            next_id: "14".into(),
            next_seq: 3,
            record_ids: vec![],
            conversations: vec![],
            entries: vec![],
            tasks: vec![],
            submissions: vec![],
            documents: vec![row(vec![
                ("id", Cell::Integer(13)),
                ("kind", Cell::Text("\"pi.live\"".into())),
                ("family", Cell::Integer(0)),
                ("key_value", Cell::Text("\"\"".into())),
                ("scope_kind", Cell::Text("conversation".into())),
                ("owner_id", Cell::Integer(1)),
                ("created_at", Cell::Integer(1)),
                ("retired_at", Cell::Null),
                ("record", Cell::Text("{\"id\":13}".into())),
            ])],
            document_revisions: vec![
                row(vec![
                    ("document_id", Cell::Integer(13)),
                    ("seq", Cell::Integer(1)),
                    ("kind", Cell::Text("base".into())),
                    ("version", Cell::Integer(1)),
                    ("content", Cell::Text(base.to_string())),
                ]),
                row(vec![
                    ("document_id", Cell::Integer(13)),
                    ("seq", Cell::Integer(2)),
                    ("kind", Cell::Text("delta".into())),
                    ("version", Cell::Integer(2)),
                    ("content", Cell::Text(serde_json::to_string(&ops).unwrap())),
                ]),
            ],
        };

        let message = render_live_message(&store, 1).expect("delta 要能重放");
        assert_eq!(message, Some(partial), "读回来必须是 base+delta 的当前值");
    }

    #[test]
    fn a_delta_after_the_newest_base_is_a_loud_failure_not_a_stale_value() {
        let error = render_sessions(&store_with_one_delta()).unwrap_err();
        assert_eq!(error, StorageError::UndecodedDelta { document_id: 3 });
    }

    #[test]
    fn a_session_without_entries_or_names_renders_wire_shaped_nulls_and_empty_name() {
        let mut store = store_with_one_delta();
        // 去掉那条 delta：base 就是最新。
        store.document_revisions.pop();
        let items = render_sessions(&store).unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.id, 2);
        assert_eq!(item.name, "", "没命名就是空串，本库不造默认名");
        assert_eq!(item.model.as_deref(), Some("p/m"));
        assert_eq!(item.last, None);
        assert_eq!(item.busy, None);
        assert_eq!(item.archived, None);
        assert!(item.thinking_levels.is_empty() && item.skills.is_empty());
        assert_eq!(item.template, None);
        assert!(!item.read_only);
    }

    #[test]
    fn pins_are_merged_into_session_items_and_reordered_first() {
        let mut store = store_with_one_delta();
        // 同一份 `qrd3wh.sessions` 文档同时带 names 与 pins；新的 base 取代那条 delta。
        store.documents[0].insert("kind".into(), Cell::Text("\"qrd3wh.sessions\"".into()));
        store.document_revisions = vec![row(vec![
            ("document_id", Cell::Integer(3)),
            ("seq", Cell::Integer(3)),
            ("kind", Cell::Text("base".into())),
            ("version", Cell::Integer(1)),
            ("content", Cell::Text(
                r#"{"names":{"2":"named"},"pins":{"ids":["2"],"requests":{}}}"#.into()
            )),
        ])];
        store.conversations.insert(0, row(vec![
            ("id", Cell::Integer(1)),
            ("owner_conversation_id", Cell::Integer(0)),
            ("owner_task_id", Cell::Integer(0)),
            ("record", Cell::Text("{\"id\":1}".into())),
        ]));
        let items = render_sessions(&store).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, 2, "置顶的会话排最前");
        assert!(items[0].pinned, "置顶项 pinned=true");
        assert_eq!(items[0].name, "named", "同一份文档里的 names 不能被 pins 覆盖");
        assert_eq!(items[1].id, 1);
        assert!(!items[1].pinned, "没置顶的 pinned=false");
    }

    #[test]
    fn entry_text_reads_a_string_content_or_text_parts() {
        let string_content = json!({"model": [{"role": "user", "content": "收到"}]});
        assert_eq!(entry_text(&string_content), "收到");
        let parts = json!({"model": [{"role": "assistant", "content": [{"type": "text", "text": "收到"}]}]});
        assert_eq!(entry_text(&parts), "收到");
        assert_eq!(entry_text(&json!({"kind": "pi.system"})), "");
    }
}
