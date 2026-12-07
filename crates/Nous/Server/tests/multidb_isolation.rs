//! #176 多库验收（bundle 层）：两库并存 / ID 独立 / 互不可见 / audit 按库隔离 / 重开一致。
//!
//! 不起 HTTP、不联网、无固定端口：真临时目录 + 真 `Session` + 真 `ImportedSource` 读回。
//! audit 隔离走**生产同一条**提交线（`nous_sessions::ext_store::SessionSinks`）与**生产同一个**
//! 库上下文入口（`library_extend::with_database`，`Runtime::call_tool_resumed_in_db` 就用它）。

use std::sync::Arc;

use data_databases::{Databases, LocalStorageProvider, StorageProvider};
use library_extend::{with_database, CommitSink, SessionSinkFactory};
use nous_sessions::ext_store::SessionSinks;
use nous_sessions::source::{ImportedSource, SessionSource};
use pi_durable::session::{CommitOptions, ObserverRegistry, Session};
use pi_durable::StorageWrite;
use serde_json::json;

fn open_session(provider: &LocalStorageProvider, id: &str) -> Arc<Session> {
    let storage = provider.open(id).expect("open storage");
    Arc::new(Session::with_observers(storage, ObserverRegistry::new()))
}

/// 两库并存：各自有 conversation 1（root=1），ID 空间独立，条目互不可见。
#[tokio::test]
async fn two_databases_have_independent_roots_and_are_invisible_to_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Databases::open(dir.path()).expect("open databases");
    engine
        .create(Some("work"), "工作", "create-1", 0)
        .expect("create work");
    drop(engine);

    let provider = LocalStorageProvider::new(dir.path());
    let default_path = provider.durable_path("default");
    let work_path = provider.durable_path("work");
    let default = open_session(&provider, "default");
    let work = open_session(&provider, "work");

    // 两个库各自建 conversation 1：**两份文件各自的 next_id 都从 1 起**。
    for session in [&default, &work] {
        session
            .commit(
                vec![StorageWrite::Conversation(json!({ "id": 1 }))],
                CommitOptions::default(),
            )
            .await
            .unwrap();
    }
    // 只在 work 里写一条 entry。
    work.commit(
        vec![StorageWrite::Entry(json!({
            "id": 2, "conversationId": 1, "kind": "pi.user", "data": {}
        }))],
        CommitOptions::default(),
    )
    .await
    .unwrap();

    let src_default = ImportedSource::open(&default_path).unwrap();
    let src_work = ImportedSource::open(&work_path).unwrap();

    // root = 1（各自的第一条会话 id 都是 1）。
    assert_eq!(src_default.sessions().unwrap()[0].id, 1);
    assert_eq!(src_work.sessions().unwrap()[0].id, 1);
    // 互不可见：default 的会话 1 看不到 work 写的那条 entry。
    assert!(
        src_default.entries(1).unwrap().is_empty(),
        "default 不该看见 work 的 entry"
    );
    assert_eq!(src_work.entries(1).unwrap().len(), 1);
}

/// audit 隔离：库 A（work）的会话上跑扩展工具调用 → 审计只落 A；B（default）的提交线不动。
///
/// `SessionSinks::with_databases` 是生产工厂；扩展工具调用携带库 id（`with_database`，
/// `Runtime::call_tool_resumed_in_db` 的同一个入口），提交线据此选本库的 `Session::commit`。
#[tokio::test]
async fn ext_audit_lands_only_in_the_calling_database() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Databases::open(dir.path()).expect("open databases");
    engine
        .create(Some("work"), "工作", "create-1", 0)
        .expect("create work");
    drop(engine);

    let provider = LocalStorageProvider::new(dir.path());
    let default_path = provider.durable_path("default");
    let work_path = provider.durable_path("work");
    let default = open_session(&provider, "default");
    let work = open_session(&provider, "work");
    for session in [&default, &work] {
        session
            .commit(
                vec![StorageWrite::Conversation(json!({ "id": 1 }))],
                CommitOptions::default(),
            )
            .await
            .unwrap();
    }

    let sinks = SessionSinks::with_databases(
        "default",
        vec![
            ("default".to_string(), default.clone(), default_path.clone()),
            ("work".to_string(), work.clone(), work_path.clone()),
        ],
    );

    // 模拟「work 库的会话 1 上跑了一次扩展工具调用」：在 work 上下文里取提交线并落 pi.tool-result。
    let sink = with_database(Some("work"), || sinks.sink_for(1)).expect("sink for work");
    let id = sink.mint_id().expect("mint id");
    sink.commit(
        1,
        &library_extend::CommitKey::None,
        vec![StorageWrite::Entry(json!({
            "id": id, "conversationId": 1, "kind": "pi.tool-result", "data": { "call": 7 }
        }))],
        id,
    )
    .expect("commit audit to work");

    let src_work = ImportedSource::open(&work_path).unwrap();
    let src_default = ImportedSource::open(&default_path).unwrap();
    let has_tool_result = |src: &ImportedSource| {
        src.entries(1)
            .unwrap()
            .into_iter()
            .any(|entry| entry.get("kind").and_then(|k| k.as_str()) == Some("pi.tool-result"))
    };
    assert!(has_tool_result(&src_work), "audit 必须落 work");
    assert!(
        !has_tool_result(&src_default),
        "default 的提交线不许被 work 的扩展调用污染"
    );

    // 没带库 id（老调用）→ 回落到默认库。
    let fallback = sinks.sink_for(1).expect("default sink");
    let fallback_id = fallback.mint_id().expect("mint id");
    fallback
        .commit(
            1,
            &library_extend::CommitKey::None,
            vec![StorageWrite::Entry(json!({
                "id": fallback_id, "conversationId": 1, "kind": "pi.tool-result", "data": { "call": 8 }
            }))],
            fallback_id,
        )
        .expect("commit to default");
    let src_default2 = ImportedSource::open(&default_path).unwrap();
    assert!(
        has_tool_result(&src_default2),
        "不带库 id 的调用应回落到默认库"
    );

    drop((default, work));
}

/// 崩溃对账：直接丢内存态（不 close）再 `Databases::open`，清单与磁盘一致（不丢库、不添幽灵）。
#[tokio::test]
async fn reopening_after_crash_keeps_manifest_and_disk_in_sync() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut engine = Databases::open(dir.path()).expect("open databases");
        engine
            .create(Some("work"), "工作", "create-1", 0)
            .expect("create work");
        // 模拟 kill -9：不 close、不 flush，直接丢 engine（返回）。
    }
    let engine = Databases::open(dir.path()).expect("reopen databases");
    let ids: Vec<String> = engine.list().into_iter().map(|entry| entry.id).collect();
    assert!(ids.contains(&"default".to_string()), "default 必须还在");
    assert!(ids.contains(&"work".to_string()), "work 必须还在（不丢库）");
    assert_eq!(ids.len(), 2, "不多不少两份（无幽灵库）");
    assert!(dir.path().join("databases/default").is_dir());
    assert!(dir.path().join("databases/work").is_dir());
}
