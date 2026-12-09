//! 盒子的形状：目录树 + 每个盒子的资料段。
//!
//! ## 层级是无限的，靠两个不变量
//!
//! 每个盒子只有一个 `parent`，所以「一级、二级、三级……」不是一张表，是一条链：
//! 第 n 级的 id = 往上走 n−1 次父指针。链要能一直走下去，只有两条规则不许破：
//!
//! 1. **不能改自己的根**：移动一个盒子时，目标不能是自己，也不能是自己的后代
//!    （否则把 3 级搬到它自己里面的 7 级，那一段就成了环，整棵树再也读不完）。
//! 2. **父链不许成环**：[`is_descendant`] 从目标往上走，遇到自己就是拒绝。
//!    判定时从**短的那头**出发其实是更好的做法，但今天的深度是人的组织深度
//!    （几十级封顶），先保持最简单的写法：一行一句，读懂比省几毫秒重要。
//!
//! ## 资料段（section）为什么是盒子里的一张表
//!
//! 盒子是「一个工作空间」，同一个盒子里的东西是同一件事的几面：笔记、约定、清单……
//! 它们是**盒子的属性**，不是另一种树。所以 section 挂在盒子上、名字在盒子内唯一，
//! 删盒子一并删掉（没有孤儿段）。
//!
//! ## 不是文件系统
//!
//! 这里只有名字与正文，不碰盘、不解析路径、不建目录。要落文件是 `Repo` 那一层的事；
//! 本模块只负责「这棵树长什么样」这一条真相。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 一个盒子：`id` 由存储分配，`parent` 决定它是第几级（根为 `None`）。
///
/// 名字**不要求全局唯一**：两个不同分支下各有一个「前端」是正常的。唯一的是 `id`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoxNode {
    pub id: u64,
    pub parent: Option<u64>,
    pub name: String,
    /// 人看的一句话说明；空串就是没有。
    #[serde(default)]
    pub description: String,
    /// epoch 毫秒。时间由调用方传，本 crate 不读时钟。
    pub created_at: i64,
    pub updated_at: i64,
}

impl BoxNode {
    /// 从根到它自己的那串祖先（含自己），第 0 项是根。
    ///
    /// 父指针缺失（树被写坏了）就在断处停下，不 panic：读口在坏树上照样要能回答。
    pub fn path_to<'a>(&'a self, all: &'a [BoxNode]) -> Vec<&'a BoxNode> {
        let by_id: BTreeMap<u64, &BoxNode> = all.iter().map(|node| (node.id, node)).collect();
        let mut chain = Vec::new();
        let mut current = Some(self);
        // 深度上限不是「最多这么多层级」，而是「沿父链走不会超过节点总数」：
        // 真出现环时最多绕一圈就停，不会死循环。
        for _ in 0..=all.len() {
            let Some(node) = current else { break };
            chain.push(node);
            current = node.parent.and_then(|id| by_id.get(&id).copied());
        }
        chain.reverse();
        chain
    }
}

/// 一个盒子里的一段资料：名字在盒子内唯一，`kind` 是开放的标签（不枚举）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Section {
    pub box_id: u64,
    pub name: String,
    /// 开放的标签（`note` / `list` / `link` …）。本层不校验取值：新标签不该要改引擎。
    #[serde(default)]
    pub kind: String,
    pub body: String,
    pub updated_at: i64,
}

/// 整棵树的快照：盒子按 id 升序、段按 (盒子, 名字) 排。
///
/// 排序是契约的一部分：同一个 workspace 两次序列化必须逐字节相同，
/// 否则「客户端比 diff」和「服务端比 sha」都会假红。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub boxes: Vec<BoxNode>,
    pub sections: Vec<Section>,
}

impl Snapshot {
    /// 根盒子（父为 `None` 的那些），按 id 升序。
    pub fn roots(&self) -> Vec<&BoxNode> {
        self.boxes
            .iter()
            .filter(|node| node.parent.is_none())
            .collect()
    }

    /// 某一个盒子的直接子节点，按 id 升序。
    pub fn children_of(&self, id: u64) -> Vec<&BoxNode> {
        self.boxes
            .iter()
            .filter(|node| node.parent == Some(id))
            .collect()
    }

    /// 某一个盒子的段，按名字升序。
    pub fn sections_of(&self, id: u64) -> Vec<&Section> {
        self.sections
            .iter()
            .filter(|section| section.box_id == id)
            .collect()
    }

    /// 每个盒子的深度（根 = 1），从根往下走一遍。
    ///
    /// 父指针断在半路（指向一个不存在的盒子）的盒子**不在表里**：它接不回任何根，
    /// 老实说「不知道」比硬给它安一个层级好。成环的那一圈也只走一次（`contains_key` 挡的）。
    pub fn depths(&self) -> std::collections::BTreeMap<u64, usize> {
        let mut children: BTreeMap<Option<u64>, Vec<&BoxNode>> = BTreeMap::new();
        for node in &self.boxes {
            children.entry(node.parent).or_default().push(node);
        }
        let mut depths = std::collections::BTreeMap::new();
        let mut queue: Vec<(u64, usize)> = children
            .get(&None)
            .map(|roots| roots.iter().map(|node| (node.id, 1)).collect())
            .unwrap_or_default();
        while let Some((id, depth)) = queue.pop() {
            if depths.contains_key(&id) {
                continue;
            }
            depths.insert(id, depth);
            if let Some(kids) = children.get(&Some(id)) {
                for kid in kids {
                    queue.push((kid.id, depth + 1));
                }
            }
        }
        depths
    }

    /// 深度：根是第 1 级；断链的盒子读成 0（见 [`Snapshot::depths`]）。
    pub fn depth_of(&self, id: u64) -> usize {
        self.depths().get(&id).copied().unwrap_or(0)
    }

    /// 每个叶子盒子带上它的段数，给 Treemap 用：叶子的面积 = 段数（最少 1，不然看不见）。
    ///
    /// 只收叶子：有子节点的盒子在图上是一层容器，面积由孩子决定，自己不占块。
    /// 返回 `(id, 路径名, 段数)`，顺序跟 `boxes` 一致。
    pub fn leaves_with_weights(&self) -> Vec<(u64, String, usize)> {
        let parents: std::collections::BTreeSet<u64> =
            self.boxes.iter().filter_map(|node| node.parent).collect();
        self.boxes
            .iter()
            .filter(|node| !parents.contains(&node.id))
            .map(|node| {
                let path = node
                    .path_to(&self.boxes)
                    .iter()
                    .map(|step| step.name.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ");
                let weight = self.sections_of(node.id).len().max(1);
                (node.id, path, weight)
            })
            .collect()
    }
}

/// 建一个盒子时的输入：父可以是任意一级，或 `None`（新根）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewBox {
    #[serde(default)]
    pub parent: Option<u64>,
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// 改一个盒子：三个字段都可选，`None` = 这个字段不动（不是「清空」）。
///
/// `parent` 是三态：不写这个键 = 不动；`"parent": null` = 搬到根；`"parent": 5` = 搬到他下面。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditBox {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent: Option<Option<u64>>,
}

/// `Option<Option<T>>` 的三态：键不出现 → `None`；`null` → `Some(None)`；值 → `Some(Some(v))`。
///
/// serde 自己的 `Option` 把 `null` 和「没有这个键」都解成 `None`，两种意思就分不开了；
/// 「搬到根」需要 `Some(None)`，所以这一处自己解一行。
fn double_option<'de, D, T>(de: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(de).map(Some)
}

/// 写一段资料。`kind`/`body` 都可选：只改名的话其余不动。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SectionWrite {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

/// 拒绝的理由。每一种都对应一条不许破的规则，文案是给人看的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// 名字空、或只有空白。
    EmptyName,
    /// 要动的东西不在树里。
    NotFound,
    /// 盒子里已经有同名的段。
    DuplicateSection,
    /// 把自己挂到自己下面（或挂到自己身上）。
    Cycle,
}

impl Refusal {
    /// HTTP 状态码：找不到 404，其余都是请求本身不合法 400。
    pub fn status(&self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::EmptyName | Self::DuplicateSection | Self::Cycle => 400,
        }
    }

    /// 一句人话（回包 `{error}` 的正文）。
    pub fn message(&self) -> &'static str {
        match self {
            Self::EmptyName => "名字不能为空",
            Self::NotFound => "盒子或资料段不存在",
            Self::DuplicateSection => "这个盒子里已经有同名的资料段",
            Self::Cycle => "不能把盒子搬到它自己或它的后代下面",
        }
    }
}

/// `candidate` 是不是 `root` 的后代（按父链往上走）。
///
/// 断链、成环、找不到父节点，都只让这一趟停下，不 panic：
/// 判定的结论是「是不是」，「树坏了」是读口另外要说的事。
pub fn is_descendant(all: &[BoxNode], root: u64, candidate: u64) -> bool {
    let by_id: BTreeMap<u64, &BoxNode> = all.iter().map(|node| (node.id, node)).collect();
    let mut current = by_id.get(&candidate).and_then(|node| node.parent);
    for _ in 0..=all.len() {
        match current {
            Some(id) if id == root => return true,
            Some(id) => current = by_id.get(&id).and_then(|node| node.parent),
            None => return false,
        }
    }
    false
}

/// 名字有效：去两端空白后非空。返回整理后的名字（存的就是整理后的）。
pub fn clean_name(name: &str) -> Result<String, Refusal> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        Err(Refusal::EmptyName)
    } else {
        Ok(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u64, parent: Option<u64>, name: &str) -> BoxNode {
        BoxNode {
            id,
            parent,
            name: name.to_string(),
            description: String::new(),
            created_at: 0,
            updated_at: 0,
        }
    }

    /// 无限层级：随便多深，深度就是从根数到的长度。
    #[test]
    fn depth_is_unbounded_and_counts_from_one() {
        let mut all = vec![node(1, None, "根")];
        for id in 2..=200u64 {
            all.push(node(id, Some(id - 1), "盒"));
        }
        let snapshot = Snapshot {
            boxes: all,
            sections: vec![],
        };
        assert_eq!(snapshot.depth_of(1), 1);
        assert_eq!(snapshot.depth_of(2), 2);
        assert_eq!(snapshot.depth_of(200), 200);
        // 断链的 id 不存在 → 0，不是 panic
        assert_eq!(snapshot.depth_of(999), 0);
    }

    /// 父链里有环也不能死循环：读口最多绕节点总数一圈就停。
    #[test]
    fn a_cycle_does_not_hang_the_walk() {
        let all = vec![node(1, Some(2), "a"), node(2, Some(1), "b")];
        let path = all[0].path_to(&all);
        assert!(path.len() <= all.len() + 1);
        assert!(is_descendant(&all, 1, 2));
        assert!(is_descendant(&all, 2, 1));
        assert!(!is_descendant(&all, 3, 1));
    }

    /// 搬家判定：后代 True，自己 True（由调用方一起拒），旁支 False。
    #[test]
    fn descendant_check_follows_the_parent_chain() {
        let all = vec![
            node(1, None, "根"),
            node(2, Some(1), "前端"),
            node(3, Some(2), "组件"),
            node(4, None, "另一个根"),
        ];
        assert!(is_descendant(&all, 2, 3));
        assert!(!is_descendant(&all, 4, 3));
        assert!(!is_descendant(&all, 3, 2));
    }

    /// 叶子权重：有孩子的盒子不占块，叶子面积 = 段数（最少 1）。
    #[test]
    fn leaves_are_boxes_without_children_and_weight_is_section_count() {
        let snapshot = Snapshot {
            boxes: vec![
                node(1, None, "根"),
                node(2, Some(1), "a"),
                node(3, Some(1), "b"),
            ],
            sections: vec![
                Section {
                    box_id: 2,
                    name: "n1".into(),
                    kind: String::new(),
                    body: String::new(),
                    updated_at: 0,
                },
                Section {
                    box_id: 2,
                    name: "n2".into(),
                    kind: String::new(),
                    body: String::new(),
                    updated_at: 0,
                },
            ],
        };
        let leaves = snapshot.leaves_with_weights();
        assert_eq!(
            leaves,
            vec![(2, "根 / a".to_string(), 2), (3, "根 / b".to_string(), 1)]
        );
    }

    /// `parent` 的三态：缺键 ≠ null。缺键是「不动」，null 才是「搬到根」。
    #[test]
    fn edit_box_parent_has_three_states() {
        let untouched: EditBox = serde_json::from_str("{}").unwrap();
        assert_eq!(untouched.parent, None);
        let to_root: EditBox = serde_json::from_str(r#"{"parent":null}"#).unwrap();
        assert_eq!(to_root.parent, Some(None));
        let moved: EditBox = serde_json::from_str(r#"{"parent":5}"#).unwrap();
        assert_eq!(moved.parent, Some(Some(5)));
    }

    #[test]
    fn names_are_trimmed_and_blank_is_refused() {
        assert_eq!(clean_name("  前端 "), Ok("前端".to_string()));
        assert_eq!(clean_name("   "), Err(Refusal::EmptyName));
    }
}
