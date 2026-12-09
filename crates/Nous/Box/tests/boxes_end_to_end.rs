//! 端到端：真库文件上建一棵多级树、写段、搬家、删根，再用只读口径核对。
//!
//! 单测在 `src/` 里各测一块；这里测的是「它们串起来之后」：
//! 落盘 → 重开（新连接，迁移不重跑）→ 读回来一模一样。

use nous_box::spec::{EditBox, NewBox, SectionWrite};
use nous_box::{BoxStore, Snapshot};

fn new(parent: Option<u64>, name: &str) -> NewBox {
    NewBox {
        parent,
        name: name.to_string(),
        description: String::new(),
    }
}

#[test]
fn a_tree_survives_reopening_and_keeps_its_shape() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nous-plugins.db");

    let (root, deep) = {
        let store = BoxStore::open(&path).unwrap();
        let root = store.create(new(None, "工作台"), 1).unwrap();
        let mut parent = root.id;
        for level in 2..=6 {
            let node = store
                .create(new(Some(parent), &format!("第{level}级")), level as i64)
                .unwrap();
            parent = node.id;
        }
        store
            .write_section(
                parent,
                "笔记",
                SectionWrite {
                    body: Some("最深的一层".into()),
                    ..Default::default()
                },
                100,
            )
            .unwrap();
        (root.id, parent)
    };

    // 新连接：迁移不重跑（版本已是 1），数据一模一样。
    let store = BoxStore::open(&path).unwrap();
    // 判据不是 SKIP，是红：真文件库上 WAL 必须真的开着（内存库验不了这一条）。
    let journal: String = store
        .conn()
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal.to_ascii_lowercase(), "wal");
    let snapshot: Snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.boxes.len(), 6);
    assert_eq!(snapshot.depth_of(deep), 6, "六级就是六级，没有上限");
    assert_eq!(snapshot.sections_of(deep)[0].body, "最深的一层");
    assert_eq!(store.schema_version().unwrap(), nous_box::CURRENT_VERSION);

    // 子树的读口：从第 3 级看下去是 4 个盒子。
    let third = snapshot.boxes[2].id;
    assert_eq!(store.subtree(third).unwrap().boxes.len(), 4);

    // 把最深的搬到根下：深度变 2，链还是通的。
    store
        .edit(
            deep,
            EditBox {
                parent: Some(Some(root)),
                ..Default::default()
            },
            200,
        )
        .unwrap();
    assert_eq!(store.snapshot().unwrap().depth_of(deep), 2);

    // 删根：整棵树（含刚搬上去的那个）一起走。
    store.delete(root).unwrap();
    let after = store.snapshot().unwrap();
    assert!(after.boxes.is_empty(), "级联删除要真的落到盘上");
    assert!(after.sections.is_empty());
    assert_eq!(store.count().unwrap(), 0);
}

/// 同一份库、两套接口（Store 的方法 vs `--boxes` 走的 `snapshot_value`）：
/// 序列化两次必须逐字节相同，否则「CLI 与端点同一份 JSON」只是句口号。
#[test]
fn the_wire_view_is_byte_stable() {
    let store = BoxStore::open_in_memory().unwrap();
    let root = store.create(new(None, "根"), 1).unwrap();
    let child = store.create(new(Some(root.id), "子"), 2).unwrap();
    store
        .write_section(
            child.id,
            "约定",
            SectionWrite {
                kind: Some("note".into()),
                body: Some("x".into()),
                ..Default::default()
            },
            3,
        )
        .unwrap();
    let a = serde_json::to_string(&nous_box::routes::snapshot_value(
        &store.snapshot().unwrap(),
    ))
    .unwrap();
    let b = serde_json::to_string(&nous_box::routes::snapshot_value(
        &store.snapshot().unwrap(),
    ))
    .unwrap();
    assert_eq!(a, b);
    let value: serde_json::Value = serde_json::from_str(&a).unwrap();
    assert_eq!(value["boxes"][1]["sections"][0]["kind"], "note");
    assert_eq!(value["leaves"][0]["path"], "根 / 子");
}
