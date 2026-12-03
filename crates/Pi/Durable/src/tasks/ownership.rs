//! Ownership 树与普通遍历（spec §5.4 / §5.5，票 #135 / A2）。
//!
//! 任务与会话构成**一棵** ownership 树：任务挂在它的 owner 任务下（会话自带的任务挂在会话下），
//! 会话挂在拥有它的任务下。这一层只读一批已提交的记录 / 会话，回答四类问题：
//!
//! | 问题 | 入口 | 用在哪 |
//! |---|---|---|
//! | 一个任务下**普通的活的子工作** 还有没有 / 是哪些 | [`OwnershipIndex::has_owned_live`] / [`OwnershipIndex::owned_live`] | `completing` hold、abort 自底向上 |
//! | 从一条会话普通遍历能到哪些活任务 | [`OwnershipIndex::scope_live`] | 会话 abort / idle |
//! | 一个任务头上最近的那个**有取消意图的活 owner** | [`OwnershipIndex::cancelling_owner`] | abort 级联 / 压住下面不跑 run |
//! | 一个取消 owner 该把 mark 打给谁 | [`OwnershipIndex::mark_cascade`] | reconcile 的级联标记 |
//!
//! ## 三条纪律（票面原话）
//!
//! 1. **background 任务是边界**：向下遍历跳过它**及整棵子树**；直接 abort 一个活后台任务才包含它
//!    自己与它的普通子树。向上遍历撞到一个没有意图的 background owner 就停（它挡住了级联）。
//! 2. **历史父子关系与 ownership 无关**：这里只看 `owner` 边与 `conversation.owner` 边。
//! 3. **普通遍历从一条会话起**：会话自带任务 → 每个非后台任务拥有的任务 → 每个非后台任务拥有的
//!    会话…… `background` 任务不进、它的子树也不进。
//!
//! 这一层**每次决策重建**（扫全部任务 + 全部会话）。判据不看性能；惰性装载 / overlay / sweep
//! 是上游为了少扫，属性能件，A2 先不抄（笔记 §4.1 允许）。

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::types::TaskRecord;
use crate::{Id, Storage, StorageError};

use super::state::{outcome, status, TaskStatus};

/// ownership 树里的一个节点：一个任务，或一条会话（`Conversation`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Node {
    Task(Id),
    Conv(Id),
}

/// 从一批已提交记录建出来的只读 ownership 视图。
pub struct OwnershipIndex {
    tasks: HashMap<Id, TaskRecord>,
    /// 会话 → 拥有它的任务（没有 owner 就不在表里）。
    conv_owner: HashMap<Id, Id>,
    /// owner 任务 → 它直接拥有的任务 id（`owner == Some(task)`）。
    owned_tasks: HashMap<Id, Vec<Id>>,
    /// owner 任务 → 它拥有的会话 id。
    owned_convs: HashMap<Id, Vec<Id>>,
    /// 会话 → 它的会话自带任务（`owner == None`）。
    conv_tasks: HashMap<Id, Vec<Id>>,
}

impl OwnershipIndex {
    /// 扫全部任务 + 全部会话，建一份索引。两条扫描都在同一个只读存储上。
    pub fn load(storage: &Storage) -> Result<Self, StorageError> {
        let mut tasks = HashMap::new();
        for record in scan_all_tasks(storage)? {
            tasks.insert(record.id, record);
        }
        let mut conv_owner = HashMap::new();
        for (id, owner) in scan_all_conversations(storage)? {
            if let Some(owner) = owner {
                conv_owner.insert(id, owner);
            }
        }
        let mut owned_tasks: HashMap<Id, Vec<Id>> = HashMap::new();
        let mut owned_convs: HashMap<Id, Vec<Id>> = HashMap::new();
        let mut conv_tasks: HashMap<Id, Vec<Id>> = HashMap::new();
        // 会话的自带任务先归位（`owner == None`）。
        let mut task_ids: Vec<Id> = tasks.keys().copied().collect();
        task_ids.sort_unstable();
        for id in &task_ids {
            let record = &tasks[id];
            match record.owner {
                Some(owner) => owned_tasks.entry(owner).or_default().push(*id),
                None => conv_tasks.entry(record.conversation_id).or_default().push(*id),
            }
        }
        let mut conv_ids: Vec<Id> = conv_owner.keys().copied().collect();
        conv_ids.sort_unstable();
        for id in conv_ids {
            owned_convs.entry(conv_owner[&id]).or_default().push(id);
        }
        Ok(Self {
            tasks,
            conv_owner,
            owned_tasks,
            owned_convs,
            conv_tasks,
        })
    }

    pub fn get(&self, id: Id) -> Option<&TaskRecord> {
        self.tasks.get(&id)
    }

    /// 全部活着的任务（`status != terminal`），按 id 升序。
    pub fn live(&self) -> Vec<&TaskRecord> {
        let mut live: Vec<&TaskRecord> = self
            .tasks
            .values()
            .filter(|record| matches!(status(record), Ok(s) if !s.is_terminal()))
            .collect();
        live.sort_by_key(|record| record.id);
        live
    }

    /// 这个任务下面**普通自有工作**里还有活着的吗（`completing` hold 与 abort 自底向上的判据）。
    pub fn has_owned_live(&self, owner: Id) -> bool {
        self.walk_down(Node::Task(owner), false, |_| true)
            .into_iter()
            .any(|(id, record)| {
                !record.background && matches!(status(record), Ok(s) if !s.is_terminal()) && id != owner
            })
    }

    /// 这个任务下面普通自有工作里活着的任务 id（升序）。
    pub fn owned_live(&self, owner: Id) -> Vec<Id> {
        let mut found: Vec<Id> = self
            .walk_down(Node::Task(owner), false, |_| true)
            .into_iter()
            .filter(|(id, record)| {
                !record.background && matches!(status(record), Ok(s) if !s.is_terminal()) && *id != owner
            })
            .map(|(id, _)| id)
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// 从一条会话普通遍历能到的活任务（`background` 是边界，除非 `cross_background`）。
    /// 只返回非后台活任务；`cross_background` 时连后台的也返回（含后台子树）。
    pub fn scope_live(&self, conversation: Id, cross_background: bool) -> Vec<Id> {
        let mut found: Vec<Id> = self
            .walk_down(Node::Conv(conversation), cross_background, |record| {
                // 普通遍历不进 background；跨背景时进。
                cross_background || !record.background
            })
            .into_iter()
            .filter(|(_, record)| matches!(status(record), Ok(s) if !s.is_terminal()))
            .filter(|(_, record)| cross_background || !record.background)
            .map(|(id, _)| id)
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// 从一条会话普通遍历能到的**会话**（含它自己；§5.4 会话 abort 的撤输入面）。
    /// `cross_background` 时跨过后台边界（与 [`scope_live`](Self::scope_live) 同一条遍历）。
    pub fn scope_conversations(&self, conversation: Id, cross_background: bool) -> Vec<Id> {
        let mut found = vec![conversation];
        for (id, _record) in self.walk_down(Node::Conv(conversation), cross_background, |record| {
            cross_background || !record.background
        }) {
            if let Some(convs) = self.owned_convs.get(&id) {
                found.extend(convs);
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// 一个取消 owner 的级联**到达的会话**（§5.4：级联之下的每个会话都像
    /// `Conversation.abort()` 一样撤排队输入）。与 [`mark_cascade`](Self::mark_cascade)
    /// 同一条遍历（非后台、不进别的意图 owner），但收的是遍历**到达**的会话（含被拥有
    /// 的会话及其下再挂的会话）；取消任务**自己**的会话不在其中 —— 级联从它之下开始
    /// （所以起点是 owner 的**子节点**，不是 owner 本身：owner 自己带取消意图，
    /// 从它本身出发会连它自己的会话一起扫进去）。
    pub fn cascade_conversations(&self, owner: Id) -> Vec<Id> {
        let mut found: Vec<Id> = Vec::new();
        let mut seen: HashSet<Node> = HashSet::new();
        let mut pending: Vec<Node> = Vec::new();
        for conversation in self.owned_convs.get(&owner).cloned().unwrap_or_default() {
            found.push(conversation);
            pending.push(Node::Conv(conversation));
        }
        for child in self.owned_tasks.get(&owner).cloned().unwrap_or_default() {
            pending.push(Node::Task(child));
        }
        while let Some(node) = pending.pop() {
            if !seen.insert(node) {
                continue;
            }
            match node {
                Node::Task(task) => {
                    let Some(record) = self.tasks.get(&task) else {
                        continue;
                    };
                    if record.background || has_intent(record) {
                        continue;
                    }
                    if let Some(convs) = self.owned_convs.get(&task) {
                        for conversation in convs {
                            found.push(*conversation);
                            pending.push(Node::Conv(*conversation));
                        }
                    }
                    for child in self.owned_tasks.get(&task).cloned().unwrap_or_default() {
                        pending.push(Node::Task(child));
                    }
                }
                Node::Conv(conversation) => {
                    for child in self.conv_tasks.get(&conversation).cloned().unwrap_or_default() {
                        pending.push(Node::Task(child));
                    }
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// 一个任务头上最近的那个**有取消意图的活 owner**（穿过 owning task 与 owning conversation）。
    /// 撞到一个没有意图的 background owner 就停（background 挡住级联）。终态 owner 永不上报。
    pub fn cancelling_owner(&self, task_id: Id) -> Option<Id> {
        let record = self.tasks.get(&task_id)?;
        let mut node = self.parent_node(record);
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 1024 {
                return None;
            }
            match node {
                Node::Task(task) => {
                    let record = self.tasks.get(&task)?;
                    if has_intent(record) {
                        return Some(task);
                    }
                    if record.background {
                        return None;
                    }
                    node = self.parent_node(record);
                }
                Node::Conv(conversation) => {
                    let owner = self.conv_owner.get(&conversation)?;
                    node = Node::Task(*owner);
                }
            }
        }
    }

    /// 一个取消 owner 该打 mark 的活任务：向下遍历（不进别的意图 owner、不进 background），
    /// 收活着的非后台后代。
    pub fn mark_cascade(&self, owner: Id) -> Vec<Id> {
        let mut found: Vec<Id> = self
            .walk_down(Node::Task(owner), false, |record| !has_intent(record))
            .into_iter()
            .filter(|(id, record)| {
                *id != owner
                    && !record.background
                    && matches!(status(record), Ok(s) if !s.is_terminal())
            })
            .map(|(id, _)| id)
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// 一个任务是否在某个 background 边界之下（往上走撞到 background owner）。
    pub fn under_background(&self, task_id: Id) -> bool {
        let Some(record) = self.tasks.get(&task_id) else {
            return false;
        };
        let mut node = self.parent_node(record);
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 1024 {
                return false;
            }
            match node {
                Node::Task(task) => {
                    let Some(record) = self.tasks.get(&task) else {
                        return false;
                    };
                    if record.background {
                        return true;
                    }
                    node = self.parent_node(record);
                }
                Node::Conv(conversation) => match self.conv_owner.get(&conversation) {
                    Some(owner) => node = Node::Task(*owner),
                    None => return false,
                },
            }
        }
    }

    /// 普通遍历（从一条会话，或从全部 ownerless 根）里还有没有活着的非后台任务。
    pub fn is_idle(&self, conversation: Option<Id>) -> bool {
        match conversation {
            Some(conversation) => self.scope_live(conversation, false).is_empty(),
            None => self
                .live()
                .into_iter()
                .filter(|record| !record.background)
                .all(|record| self.under_background(record.id)),
        }
    }

    fn parent_node(&self, record: &TaskRecord) -> Node {
        match record.owner {
            Some(owner) => Node::Task(owner),
            None => Node::Conv(record.conversation_id),
        }
    }

    /// 一个节点的直接子节点（任务 id）。
    fn children(&self, node: Node) -> Vec<Id> {
        match node {
            Node::Task(task) => {
                let mut children = self.owned_tasks.get(&task).cloned().unwrap_or_default();
                if let Some(conversations) = self.owned_convs.get(&task) {
                    for conversation in conversations {
                        if let Some(tasks) = self.conv_tasks.get(conversation) {
                            children.extend(tasks.iter().copied());
                        }
                    }
                }
                children
            }
            Node::Conv(conversation) => {
                self.conv_tasks.get(&conversation).cloned().unwrap_or_default()
            }
        }
    }

    /// 向下遍历。`enter(record)` 决定要不要进入某个（非 background 或跨背景的）任务继续走。
    /// 返回从 `start` 之下能到达的任务（不含 `start` 本身；`start` 是会话时自然是它的自带任务）。
    fn walk_down<F>(
        &self,
        start: Node,
        cross_background: bool,
        enter: F,
    ) -> Vec<(Id, &TaskRecord)>
    where
        F: Fn(&TaskRecord) -> bool,
    {
        let mut out: Vec<(Id, &TaskRecord)> = Vec::new();
        let mut seen: HashSet<Id> = HashSet::new();
        let mut pending: Vec<Node> = vec![start];
        while let Some(node) = pending.pop() {
            for child in self.children(node) {
                if !seen.insert(child) {
                    continue;
                }
                let Some(record) = self.tasks.get(&child) else {
                    continue;
                };
                out.push((child, record));
                let can_enter = (cross_background || !record.background) && enter(record);
                if can_enter {
                    pending.push(Node::Task(child));
                }
            }
        }
        out
    }
}

/// 一条记录是否带**取消意图**（活 owner 自己的 abort mark，或 held 且非 `completed` 的结局）。
pub fn has_intent(record: &TaskRecord) -> bool {
    if matches!(status(record), Ok(TaskStatus::Terminal)) {
        return false;
    }
    if record.abort_requested {
        return true;
    }
    if matches!(status(record), Ok(TaskStatus::Completing)) {
        if let Some(value) = outcome(record) {
            if let Some(kind) = value.get("status").and_then(Value::as_str) {
                return matches!(kind, "failed" | "faulted" | "orphaned" | "aborted");
            }
        }
    }
    false
}

fn scan_all_tasks(storage: &Storage) -> Result<Vec<TaskRecord>, StorageError> {
    use crate::TaskQuery;
    let mut records = Vec::new();
    let mut cursor = None;
    loop {
        let page = storage
            .scan_tasks(&TaskQuery::default(), 256, cursor.as_ref())?
            .map_err(|refusal| StorageError::Shape(format!("scan tasks: {refusal}")))?;
        for value in &page.items {
            let record: TaskRecord = serde_json::from_value(value.clone()).map_err(|error| {
                StorageError::Shape(format!("task record does not fit its type: {error}"))
            })?;
            records.push(record);
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(records)
}

fn scan_all_conversations(storage: &Storage) -> Result<Vec<(Id, Option<Id>)>, StorageError> {
    use crate::ConversationQuery;
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page = storage
            .scan_conversations(&ConversationQuery::default(), 256, cursor.as_ref())?
            .map_err(|refusal| StorageError::Shape(format!("scan conversations: {refusal}")))?;
        for value in &page.items {
            let id = value.get("id").and_then(Value::as_i64).ok_or_else(|| {
                StorageError::Shape(format!("conversation row has no id: {value}"))
            })?;
            let owner = value
                .get("owner")
                .and_then(|owner| owner.get("taskId"))
                .and_then(Value::as_i64);
            out.push((id, owner));
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(out)
}
