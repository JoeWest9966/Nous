//! 读路径直查的判据（2026-12-01）：按会话查询 ≡ 全库导出，但成本只跟**这条会话**有关。
//!
//! ## 为什么要有这一条
//!
//! `ImportedStore::read` 是**导入器**的读法（九张表全读进内存），被 nous-server 拿来当
//! 端点读路径之后，一次 `/v1/sessions/:id/entries` 要全库导出两遍（`exists()` + 取页）。
//! 线上 13 万行调度器心跳把它拖到了 5 秒，桌面端 10 秒超时 → 「拉历史失败」。
//!
//! 这两条新路子（[`render_entries_query`] / [`render_entries_page_query`] /
//! [`conversation_exists`]）必须给出**逐字节相同的 JSON**，否则客户端会看到「换了个读法
//! 历史就变了」。形状对齐由这个文件守着；成本对齐靠 SQL 里的 `WHERE conversation_id = ?`。
use std::path::{Path, PathBuf};

use pi_durable::storage::import::ImportedStore;
use pi_durable::storage::sessions::{
    conversation_exists, render_entries, render_entries_page, render_entries_page_query,
    render_entries_query,
};
use pi_durable::{LocalDatabase, SqliteSchema};

fn fixture() -> PathBuf {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/agent.small.sqlite");
    assert!(path.exists(), "小样本 fixture 应在仓里：{}", path.display());
    path
}

#[test]
fn entries_query_matches_the_import_projection_row_for_row() {
    let path = fixture();
    let store = ImportedStore::read(&path).expect("老库读得出来");
    let db = LocalDatabase::open_read_only(&path).expect("只读打开");
    let schema = SqliteSchema::unprefixed();

    let conversations: Vec<i64> = store
        .conversations
        .iter()
        .filter_map(|row| row.get("id").and_then(|cell| cell.as_i64()))
        .collect();
    assert!(!conversations.is_empty(), "fixture 里要有会话");

    let mut checked = 0;
    for id in conversations {
        let exported = render_entries(&store, id).expect("导出版渲染");
        let queried = render_entries_query(&db, &schema, id).expect("直查版渲染");
        assert_eq!(queried, exported, "会话 {id} 两条读法的 JSON 必须一模一样");
        checked += 1;
    }
    assert!(checked > 0);
}

#[test]
fn entries_page_query_pages_like_the_import_projection() {
    let path = fixture();
    let store = ImportedStore::read(&path).expect("老库读得出来");
    let db = LocalDatabase::open_read_only(&path).expect("只读打开");
    let schema = SqliteSchema::unprefixed();

    // 找一个真有历史的会话（fixture 里会话 2 是老判据用的那条）。
    let with_entries = store
        .conversations
        .iter()
        .filter_map(|row| row.get("id").and_then(|cell| cell.as_i64()))
        .find(|id| {
            render_entries(&store, *id)
                .map(|items| items.len() > 5)
                .unwrap_or(false)
        })
        .expect("fixture 里要有一个超过 5 条历史的会话");

    let (exported, exported_next) =
        render_entries_page(&store, with_entries, 5, None).expect("导出版第一页");
    let (queried, queried_next) =
        render_entries_page_query(&db, &schema, with_entries, 5, None).expect("直查版第一页");
    assert_eq!(queried, exported, "第一页逐条相同");
    assert_eq!(
        queried_next.map(|cursor| cursor.after),
        exported_next.map(|cursor| cursor.after),
        "游标的落点相同"
    );

    // 第二页接着第一页的游标：不许重复、不许漏。
    let (exported2, _) =
        render_entries_page(&store, with_entries, 5, exported_next.as_ref()).expect("导出版第二页");
    let (queried2, _) = render_entries_page_query(&db, &schema, with_entries, 5, queried_next.as_ref())
        .expect("直查版第二页");
    assert_eq!(queried2, exported2, "第二页逐条相同");
    assert!(
        queried2.iter().all(|item| item["id"].as_i64().unwrap()
            < queried.last().unwrap()["id"].as_i64().unwrap()),
        "第二页的 id 必须全部小于第一页的最后一条（降序翻页）"
    );
}

#[test]
fn exists_is_a_point_query_not_a_full_export() {
    let path = fixture();
    let store = ImportedStore::read(&path).expect("老库读得出来");
    let db = LocalDatabase::open_read_only(&path).expect("只读打开");
    let schema = SqliteSchema::unprefixed();

    let existing = store.conversations[0]
        .get("id")
        .and_then(|cell| cell.as_i64())
        .expect("会话有 id");
    assert!(conversation_exists(&db, &schema, existing).expect("查存在"));
    assert!(
        !conversation_exists(&db, &schema, i64::MAX).expect("查不存在"),
        "不存在的会话不许报 true（端点靠它给 404）"
    );
}

#[test]
fn an_empty_conversation_renders_as_no_entries() {
    let path = fixture();
    let db = LocalDatabase::open_read_only(&path).expect("只读打开");
    let schema = SqliteSchema::unprefixed();
    // 一个不存在的会话：空历史、无游标，不是报错。
    assert!(render_entries_query(&db, &schema, i64::MAX)
        .expect("空历史不报错")
        .is_empty());
    let (page, next) =
        render_entries_page_query(&db, &schema, i64::MAX, 10, None).expect("空页不报错");
    assert!(page.is_empty());
    assert!(next.is_none());
}
#[test]
fn sessions_query_matches_the_import_projection_item_for_item() {
    use std::collections::BTreeMap;
    use pi_durable::storage::sessions::{render_sessions_query, render_sessions_with_levels};

    let path = fixture();
    let store = ImportedStore::read(&path).expect("老库读得出来");
    let db = LocalDatabase::open_read_only(&path).expect("只读打开");
    let schema = SqliteSchema::unprefixed();

    let exported = render_sessions_with_levels(&store, &BTreeMap::new()).expect("导出版渲染");
    let queried = render_sessions_query(&db, &schema, &BTreeMap::new()).expect("直查版渲染");
    assert_eq!(
        serde_json::to_value(&queried).unwrap(),
        serde_json::to_value(&exported).unwrap(),
        "两条读法渲染出的会话树必须逐字节相同"
    );
    assert!(!queried.is_empty(), "fixture 里要有会话");
}

#[test]
fn sessions_query_injects_model_levels_like_the_import_projection() {
    use std::collections::BTreeMap;
    use pi_durable::storage::sessions::render_sessions_query;

    let path = fixture();
    let db = LocalDatabase::open_read_only(&path).expect("只读打开");
    let schema = SqliteSchema::unprefixed();

    // 档位注入的键是 "provider/modelId"：找一个真有 pi.agent 模型的会话，喂它一个编目。
    let items = render_sessions_query(&db, &schema, &BTreeMap::new()).expect("渲染");
    let Some(model) = items.iter().find_map(|item| item.model.clone()) else {
        return; // fixture 没有 agent 文档时不判注入（导出版同样的空路径）
    };
    let levels: BTreeMap<String, Vec<String>> =
        [(model.clone(), vec!["high".to_string(), "low".to_string()])]
            .into_iter()
            .collect();
    let with = render_sessions_query(&db, &schema, &levels).expect("带档位渲染");
    assert!(
        with.iter()
            .any(|item| item.model.as_deref() == Some(model.as_str())
                && item.thinking_levels == vec!["high".to_string(), "low".to_string()]),
        "该会话必须带上注入的档位表"
    );
}

#[test]
fn live_message_query_matches_the_import_projection() {
    use pi_durable::storage::sessions::{render_live_message, render_live_message_query};

    let path = fixture();
    let store = ImportedStore::read(&path).expect("老库读得出来");
    let db = LocalDatabase::open_read_only(&path).expect("只读打开");
    let schema = SqliteSchema::unprefixed();

    let conversations: Vec<i64> = store
        .conversations
        .iter()
        .filter_map(|row| row.get("id").and_then(|cell| cell.as_i64()))
        .collect();
    for id in conversations {
        let exported = render_live_message(&store, id).expect("导出版 live message");
        let queried =
            render_live_message_query(&db, &schema, id).expect("直查版 live message");
        assert_eq!(queried, exported, "会话 {id} 的 live message 两条读法必须相同");
    }
}
