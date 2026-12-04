//! `pi.system` 的唯一写入口（C5 #148）。
//!
//! ## 为什么要有这个模块
//!
//! 在 #148 之前 `pi.system` 有两条互不认识的写路径：端点层（`Nous/Server/src/routes.rs`，
//! 写 `{kind, model:[SystemMessage]}`）与扩展运行时（`library-extend` 的
//! `audit.rs::ensure_system`，写 `{kind, data:{text, generation}}`）。两条路径的形状都不一样，
//! 于是「已提交的段文本」有两份互相看不见的真相，而扩展手里还有第三份（进程内的
//! `Extension.shown`）。现在**记录只在 [`records`] 里造**、**增量只在 [`plan_patches`] 里算**，
//! 两条提交线（`Session::commit` / 探针自己的 `Storage::commit`）都调用同一对纯函数。
//!
//! ## 段表的重放规则（spec §7.4，与上游 `replaySections` 逐条对齐）
//!
//! - 按 entry id 升序（转录顺序）走 `pi.system`；
//! - 每条 entry 的 `model[]` 里 `role: "system"` 的消息，`sections` 按对象顺序应用；
//! - 同名 → **就地替换**（不挪位置）；`null` → 删除；删掉再加 → 落到末尾。
//!
//! 顺序是数据，不是排版：`BTreeMap` 会把名字排序、改变模型读到的位置，所以这里用
//! `Vec<(String, String)>` 表示「有序映射」，不用 `BTreeMap`。
//!
//! ## 零增量
//!
//! 期望段表与已生效段表逐值逐序相等时 [`plan_patches`] 返回空，调用方**不提交**。这就是
//! EX-14「同轮两次 = 零增量」的实现处 —— 判据不再依赖任何进程内缓存。

use serde_json::{json, Value};

use crate::session::entries::SYSTEM;
use crate::{Id, StorageWrite};

/// 这条 entry 是不是 `pi.system`（kind 字面量只在本模块出现，C5 判据按这一点扫）。
pub fn is_system_entry(entry: &Value) -> bool {
    entry.get("kind").and_then(Value::as_str) == Some(SYSTEM.kind())
}

/// 一条 `pi.system` entry 自己带来的段补丁：`key → Some(text)` 或 `key → None`（删除）。
pub type Patch = Vec<(String, Option<String>)>;

/// agent `instructions` 的保留段 key（spec §7.1 Rule 2 / §7.4）。扩展不能声明它 ——
/// 注册表 [`crate::harness::registry::INSTRUCTIONS_KEY`] 是唯一来源，这里只是别名。
pub const INSTRUCTIONS: &str = crate::harness::registry::INSTRUCTIONS_KEY;

/// 段文本的 tag 包装（spec §7.4：`tag` 缺省或 `true` 时 `<key>\n...\n</key>`）。
///
/// 渲染本身在扩展进程里（`section(key, render, { tag })`）；本库只管**写进转录的最终
/// 字符串**这一半，所以包装函数与重放 / diff 放在同一处。
pub fn tagged(key: &str, text: &str) -> String {
    format!("<{key}>\n{text}\n</{key}>")
}

/// **期望段表**（spec §7.4 步骤 3）：扩展段按**解析顺序**排，`instructions` 永远最后。
///
/// 规则只有这一处：
///
/// - `extension_sections` 是扩展（含模板 / 技能那类宿主段）**已经渲染好**的文本，按扩展序
///   → 声明序；同名后者**就地替换**（不挪位置）；
/// - 保留 key `instructions` 由 agent 独占：扩展段里出现的那个被丢掉（注册表本来也拒装），
///   由 `instructions` 参数补在**末尾**；
/// - `instructions` 带 tag（`<instructions>\n...\n</instructions>`），且**不参与段 wrapper**
///   （wrapper 只装饰扩展段；agent 的 instructions 加在最后，没有目标可装饰）。
///
/// `None` = agent 没设 instructions：段表里也不该有它（不是「空值」，是「不出现」）。
pub fn desired_sections(
    extension_sections: &[(String, String)],
    instructions: Option<&str>,
) -> Vec<(String, String)> {
    let mut desired: Vec<(String, String)> = Vec::with_capacity(extension_sections.len() + 1);
    for (key, text) in extension_sections {
        if key == INSTRUCTIONS {
            // 保留 key：扩展段让位给 agent 的 instructions（注册表已拒装，这里是纵深防御）。
            continue;
        }
        match desired.iter_mut().find(|(name, _)| name == key) {
            Some(slot) => slot.1 = text.clone(),
            None => desired.push((key.clone(), text.clone())),
        }
    }
    if let Some(text) = instructions {
        desired.push((INSTRUCTIONS.to_string(), tagged(INSTRUCTIONS, text)));
    }
    desired
}

/// 一条 `pi.system` entry 里 `role: "system"` 的消息（消息可以不止一条）。
fn system_messages(entry: &Value) -> impl Iterator<Item = &Value> {
    entry
        .get("model")
        .and_then(Value::as_array)
        .map(|messages| messages.as_slice())
        .unwrap_or(&[])
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
}

/// 一组 `pi.system` entry 按 entry id 升序（转录顺序）。
fn ordered(entries: &[Value]) -> Vec<&Value> {
    let mut ordered: Vec<&Value> = entries.iter().filter(|entry| is_system_entry(entry)).collect();
    ordered.sort_by_key(|entry| entry.get("id").and_then(Value::as_i64).unwrap_or(0));
    ordered
}

/// 已提交 `pi.system` 重放出的**当前生效段表**（有序：`key → text`）。
pub fn replay_sections(entries: &[Value]) -> Vec<(String, String)> {
    let mut shown: Vec<(String, String)> = Vec::new();
    for entry in ordered(entries) {
        for (key, value) in entry_patch(entry) {
            match value {
                Some(text) => match shown.iter_mut().find(|(name, _)| *name == key) {
                    Some(slot) => slot.1 = text,
                    None => shown.push((key, text)),
                },
                None => shown.retain(|(name, _)| *name != key),
            }
        }
    }
    shown
}

/// 已提交 `pi.system` 重放出的**当前生效提示词**（spec §7.4：`content` 按转录顺序累积，
/// 段值按生效顺序跟随；两段都用空行连接）。`?system=1` 的 `system` 就是它。
pub fn replay_text(entries: &[Value]) -> String {
    let mut content: Vec<String> = Vec::new();
    let mut shown: Vec<(String, String)> = Vec::new();
    for entry in ordered(entries) {
        for message in system_messages(entry) {
            let text = message_text(message.get("content"));
            if !text.is_empty() {
                content.push(text);
            }
        }
        for (key, value) in entry_patch(entry) {
            match value {
                Some(text) => match shown.iter_mut().find(|(name, _)| *name == key) {
                    Some(slot) => slot.1 = text,
                    None => shown.push((key, text)),
                },
                None => shown.retain(|(name, _)| *name != key),
            }
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if !content.is_empty() {
        parts.push(content.join("\n\n"));
    }
    for (_, text) in &shown {
        if !text.is_empty() {
            parts.push(text.clone());
        }
    }
    parts.join("\n\n")
}

/// 一条 `pi.system` entry 的段补丁（`null` 保留为 `None`）。
///
/// 只读 `model[]` 里 `role: "system"` 的消息：`pi.system` 的 `model` 是 `[SystemMessage]`，
/// `data` 上的旧形状（`{text, generation}`）不是段表，不参与重放。
pub fn entry_patch(entry: &Value) -> Patch {
    let mut patch = Vec::new();
    for message in system_messages(entry) {
        let Some(sections) = message.get("sections").and_then(Value::as_object) else {
            continue;
        };
        for (key, value) in sections {
            patch.push((key.clone(), value.as_str().map(str::to_string)));
        }
    }
    patch
}

/// 一条 `pi.system` entry 自己带来的提示词文本（`?system=1` 的 `delta`）。
///
/// `content` 里非空的字符串 / 文本块，加上这一条自己的 `sections` 值（`null` 不算文本），
/// 用空行连接 —— 与 `SystemMessage::text` 同一口径。
pub fn entry_text(entry: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in system_messages(entry) {
        let content = message_text(message.get("content"));
        if !content.is_empty() {
            parts.push(content);
        }
    }
    for (_, value) in entry_patch(entry) {
        if let Some(text) = value {
            if !text.is_empty() {
                parts.push(text);
            }
        }
    }
    parts.join("\n\n")
}

/// 生效段表的纯文本投影（`?system=1` 的 `system`）。
pub fn sections_text(shown: &[(String, String)]) -> String {
    shown
        .iter()
        .map(|(_, text)| text.as_str())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 期望段表 vs 已生效段表 → 段补丁列表。
///
/// - 空列表 = **零增量**（不提交）；
/// - 一条 = 最小补丁（改值 / `null` 删除 / 追加）；
/// - 两条 = 顺序变了：先 `null` 掉全部已生效段，再按期望顺序全量重加（spec §7.4：
///   只重述相等值修不回顺序）。
pub fn plan_patches(shown: &[(String, String)], desired: &[(String, String)]) -> Vec<Patch> {
    let patched_order: Vec<&str> = shown
        .iter()
        .filter(|(key, _)| desired.iter().any(|(want, _)| want == key))
        .map(|(key, _)| key.as_str())
        .chain(
            desired
                .iter()
                .filter(|(key, _)| !shown.iter().any(|(have, _)| have == key))
                .map(|(key, _)| key.as_str()),
        )
        .collect();
    if patched_order
        .iter()
        .zip(desired.iter())
        .any(|(have, (want, _))| *have != want)
        || patched_order.len() != desired.len()
    {
        let mut patches = Vec::new();
        if !shown.is_empty() {
            patches.push(shown.iter().map(|(key, _)| (key.clone(), None)).collect());
        }
        let readd: Patch = desired
            .iter()
            .map(|(key, text)| (key.clone(), Some(text.clone())))
            .collect();
        if !readd.is_empty() || !patches.is_empty() {
            patches.push(readd);
        }
        return patches;
    }

    let mut patch: Patch = Vec::new();
    for (key, text) in shown {
        let next = desired.iter().find(|(want, _)| want == key).map(|(_, text)| text);
        if next != Some(text) {
            patch.push((key.clone(), next.cloned()));
        }
    }
    for (key, text) in desired {
        if !shown.iter().any(|(have, _)| have == key) {
            patch.push((key.clone(), Some(text.clone())));
        }
    }
    if patch.is_empty() {
        Vec::new()
    } else {
        vec![patch]
    }
}

/// 唯一造 `pi.system` 记录的地方。
///
/// 形状就是 wire 的形状：`{id, conversationId, kind, model: [SystemMessage], actor}`。
/// `timestamp` 恒 `0`：段文本是纯函数产物，不嵌时间（spec §7.4：renderer 对相同输入必须
/// deterministic，嵌时间会每轮追加一条 delta 并废掉 provider 的 prompt cache）。
pub fn record(conversation: Id, id: Id, patch: &Patch, actor: &str) -> Value {
    let mut sections = serde_json::Map::new();
    for (key, value) in patch {
        sections.insert(
            key.clone(),
            match value {
                Some(text) => json!(text),
                None => Value::Null,
            },
        );
    }
    json!({
        "id": id,
        "conversationId": conversation,
        "kind": SYSTEM.kind(),
        "model": [{
            "role": "system",
            "content": "",
            "sections": Value::Object(sections),
            "timestamp": 0,
        }],
        "actor": { "kind": "system", "id": actor },
    })
}

/// 算增量并造记录：零增量返回空，否则返回 1–2 条 `StorageWrite::Entry`。
///
/// `first_id` 起按序分配（重排的第二条是 `first_id + 1`），与提交线的 id 算术一致。
pub fn writes(
    conversation: Id,
    first_id: Id,
    shown: &[(String, String)],
    desired: &[(String, String)],
    actor: &str,
) -> Vec<StorageWrite> {
    plan_patches(shown, desired)
        .iter()
        .enumerate()
        .map(|(index, patch)| {
            StorageWrite::Entry(record(conversation, first_id + index as Id, patch, actor))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, sections: Value) -> Value {
        json!({
            "id": id,
            "conversationId": 7,
            "kind": "pi.system",
            "model": [{ "role": "system", "content": "", "sections": sections, "timestamp": 0 }],
        })
    }

    /// 重放规则：就地替换、`null` 删除、删掉再加落末尾 —— 三条各测一次，顺序当数据。
    #[test]
    fn replay_applies_in_place_delete_and_append() {
        let entries = vec![
            entry(10, json!({ "a": "A", "b": "B", "c": "C" })),
            entry(11, json!({ "b": "B2", "c": null })),
            entry(12, json!({ "c": "C2" })),
        ];
        assert_eq!(
            replay_sections(&entries),
            vec![
                ("a".to_string(), "A".to_string()),
                ("b".to_string(), "B2".to_string()),
                ("c".to_string(), "C2".to_string()),
            ],
            "b 就地替换、c 删了再加回落到末尾"
        );
    }

    /// 相等的期望 = 零增量（EX-14 的实现处）。
    #[test]
    fn equal_desired_plans_nothing() {
        let shown = vec![("a".to_string(), "A".to_string())];
        assert!(plan_patches(&shown, &shown).is_empty());
        assert!(writes(7, 100, &shown, &shown, "system").is_empty());
    }

    /// 只改一个值 → 一条最小补丁，只带改动的键。
    #[test]
    fn changed_value_is_a_minimal_patch() {
        let shown = vec![
            ("a".to_string(), "A".to_string()),
            ("b".to_string(), "B".to_string()),
        ];
        let desired = vec![
            ("a".to_string(), "A".to_string()),
            ("b".to_string(), "B2".to_string()),
        ];
        let patches = plan_patches(&shown, &desired);
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0], vec![("b".to_string(), Some("B2".to_string()))]);
    }

    /// 顺序变了：两条（先全删、再按期望顺序全加），一条修不回来。
    #[test]
    fn order_change_is_a_remove_then_readd_pair() {
        let shown = vec![
            ("a".to_string(), "A".to_string()),
            ("b".to_string(), "B".to_string()),
        ];
        let desired = vec![
            ("b".to_string(), "B".to_string()),
            ("a".to_string(), "A".to_string()),
        ];
        let patches = plan_patches(&shown, &desired);
        assert_eq!(patches.len(), 2, "{patches:?}");
        assert_eq!(
            patches[0],
            vec![("a".to_string(), None), ("b".to_string(), None)]
        );
        assert_eq!(
            patches[1],
            vec![
                ("b".to_string(), Some("B".to_string())),
                ("a".to_string(), Some("A".to_string())),
            ]
        );
        // 两条记录 id 连续（提交线的 id 算术）。
        let writes = writes(7, 100, &shown, &desired, "system");
        assert_eq!(writes.len(), 2);
        match (&writes[0], &writes[1]) {
            (StorageWrite::Entry(first), StorageWrite::Entry(second)) => {
                assert_eq!(first["id"], json!(100));
                assert_eq!(second["id"], json!(101));
            }
            other => panic!("形状不对：{other:?}"),
        }
    }

    /// `?system=1` 的 `delta` / `system`：只算这一条自己的段，按空行连接。
    #[test]
    fn entry_text_reads_content_then_own_sections() {
        let entry = entry(10, json!({ "a": "A", "gone": null }));
        assert_eq!(entry_text(&entry), "A", "null 不是文本");
        let shown = vec![
            ("a".to_string(), "A".to_string()),
            ("b".to_string(), "B".to_string()),
        ];
        assert_eq!(sections_text(&shown), "A\n\nB");
    }

    /// 生效提示词的重放：`content` 累积（spec §7.4），段值随后，转录用空行连接。
    #[test]
    fn replay_text_accumulates_content_then_sections() {
        let entries = vec![
            json!({
                "id": 10, "kind": "pi.system",
                "model": [{ "role": "system", "content": "one", "timestamp": 1 }],
            }),
            entry(11, json!({ "preamble": "P" })),
            json!({
                "id": 12, "kind": "pi.system",
                "model": [{ "role": "system", "content": "two", "timestamp": 1 }],
            }),
            entry(13, json!({ "preamble": "P2" })),
        ];
        assert_eq!(replay_text(&entries), "one\n\ntwo\n\nP2");
        assert_eq!(
            replay_sections(&entries),
            vec![("preamble".to_string(), "P2".to_string())],
            "content 不进段表：instructions 不是扩展的段"
        );
    }
}
