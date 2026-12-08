//! #180 C：kill -9 矩阵（**按库**）—— 五个相位 × 两库。
//!
//! 风格照 `crates/Pi/Durable/tests/g160_chaos_*`：崩溃 = **不 `close()` 直接丢内存态**
//! （协议 §3 的「同一 storage 上丢掉全部内存态再开」），不是真发信号 —— CI 里真 `kill -9`
//! 要么带超时与清理、要么把 flaky 带进来；这里用「丢内存态」等价的那一半，并**逐库**验。
//!
//! 五个相位（票面 C）：
//! 1. **提交中** → 已提交的批次不能丢、每库 `next_id` / seq 不回退不重号（两库各自独立）；
//! 2. **SSE 推送中** → 内存里的帧随进程没了；重开后的基线只从**已提交**状态重建（无幻影帧）；
//! 3. **归档复印中** → `write_generation` 的临时件（`gen-*.db.tmp`）不许留下，已就位世代还在；
//! 4. **清单写入中** → `manifest.json` 的临时件清掉、清单仍是上一版，清单 ↔ 磁盘目录一致；
//! 5. **改名 rename 中** → intent 对账：目录已搬 → 补完；目录没搬 → 当作没改过。
//!
//! 每个相位都跑两库（`default` / `work`）：不是「有库能开就算过」。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use data_databases::manifest::RenameIntent;
use data_databases::{Databases, DatabaseEntry};
use nous_sessions::hub::Hub;
use nous_sessions::source::{ImportedSource, SessionSource};
use nous_wire::RemoteEvent;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{Storage, StorageWrite};
use serde_json::json;

const DATABASES: [&str; 2] = ["default", "work"];

fn durable_of(root: &Path, id: &str) -> PathBuf {
    root.join("databases").join(id).join("nous.db")
}

fn archives_of(root: &Path, id: &str) -> PathBuf {
    root.join("databases").join(id).join("archives")
}

/// 建一个有两份库的数据根（`default` + `work`）。
fn root_with_two_databases() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Databases::open(dir.path()).expect("open databases");
    engine
        .create(Some("work"), "工作", "create-work", 0)
        .expect("create work");
    drop(engine);
    dir
}

/// 清单里的 id（升序）与磁盘上的库目录必须**互为同一个集合**（无幽灵库、无孤儿目录）。
fn assert_manifest_and_disk_agree(root: &Path) {
    let engine = Databases::open(root).expect("reopen databases");
    let mut ids: Vec<String> = engine.list().into_iter().map(|entry| entry.id).collect();
    ids.sort();

    let mut dirs: Vec<String> = std::fs::read_dir(root.join("databases"))
        .expect("databases 目录在")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name != "intents" && !name.starts_with('.'))
        .collect();
    dirs.sort();

    assert_eq!(ids, dirs, "清单与磁盘目录不一致（幽灵库 / 孤儿目录）");
    assert_eq!(
        ids,
        DATABASES.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
        "所有库都要恢复"
    );
}

/// 往一份库里写一批（会话 1 + 三条 entry），不 `close()` 直接丢内存态 = kill -9。
async fn commit_and_drop(path: &Path, entries: u64) {
    let session = Session::open(path).expect("open session");
    let mut writes = vec![
        StorageWrite::Conversation(json!({ "id": 1 })),
        StorageWrite::Entry(json!({
            "id": 10, "conversationId": 1, "kind": "pi.user",
            "model": [{ "role": "user", "content": "one", "timestamp": 1 }],
        })),
    ];
    for offset in 0..entries {
        writes.push(StorageWrite::Entry(json!({
            "id": 11 + offset as i64,
            "conversationId": 1,
            "kind": "pi.assistant",
            "model": [{ "role": "assistant", "timestamp": 2,
                        "content": [{ "type": "text", "text": format!("reply {offset}") }] }],
            "reason": "done",
        })));
    }
    session
        .commit(writes, CommitOptions::default())
        .await
        .expect("commit");
    // kill -9：不 close / 不 flush，内存态（含 hub / world 缓存）直接消失。
    drop(session);
}

/// 相位 1「提交中」：已提交的批次留得住，每库 `next_id` / seq 不回退、不重号，两库各自独立。
#[tokio::test]
async fn kill9_during_commit_keeps_every_database_and_its_id_watermarks() {
    let dir = root_with_two_databases();
    let root = dir.path();

    // 两库写**不同条数**：`next_id` 各自推进（若共享一个计数器，两份水位会一样）。
    commit_and_drop(&durable_of(root, "default"), 2).await;
    commit_and_drop(&durable_of(root, "work"), 4).await;

    let mut watermarks: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
    for id in DATABASES {
        let path = durable_of(root, id);
        let expected = if id == "default" { 12 } else { 14 };

        // 读回：已提交的 entry 一条不少。
        let source = ImportedSource::open(&path).expect("open source");
        let entries = source.entries(1).expect("entries");
        assert_eq!(entries.len() as u64, if id == "default" { 3 } else { 5 }, "{id}");
        assert!(source.sessions().expect("sessions").len() == 1, "{id}: 会话还在");

        // 重开写者：`next_id` 从已提交水位接着走（不回退），再 mint 一个不与历史重号。
        let mut storage = Storage::open(&path).expect("reopen storage");
        let next_id = storage.next_id();
        assert!(
            next_id > expected,
            "{id}: next_id {next_id} 回退了（已写到 {expected}）"
        );
        let minted = storage.mint_id().expect("mint");
        assert!(minted > expected, "{id}: mint 重号 {minted}");
        let world = storage.world();
        assert!(world >= 1, "{id}: seq 回退了（world={world}）");
        drop(storage);
        watermarks.insert(id.to_string(), (next_id, world, minted));

        // 另一份口的读：重开后的基线 seq 至少到已提交的那个水位（不回退）。
        let source = ImportedSource::open(&path).expect("open source");
        let view = source.snapshot_view(1).expect("snapshot view");
        assert!(
            view.seq.unwrap_or(0) >= world,
            "{id}: 重开后的基线 seq 退到了 {}（已提交 {world}）",
            view.seq.unwrap_or(0)
        );
    }

    // 两库的计数器各自独立：写的条数不同 → 水位不同（不是共享一个 next_id）。
    assert_ne!(
        watermarks["default"].0, watermarks["work"].0,
        "两库的 next_id 不该是同一个计数器：{watermarks:?}"
    );
    assert_manifest_and_disk_agree(root);
}

/// 相位 2「SSE 推送中」：内存里的帧随进程消失；重开后的基线只从已提交状态重建（无幻影帧）。
#[tokio::test]
async fn kill9_during_sse_push_rebuilds_the_baseline_from_committed_state_only() {
    let dir = root_with_two_databases();
    let root = dir.path();

    for id in DATABASES {
        let path = durable_of(root, id);
        let session = Session::open(&path).expect("open session");
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::Entry(json!({
                        "id": 10, "conversationId": 1, "kind": "pi.user",
                        "model": [{ "role": "user", "content": "one", "timestamp": 1 }],
                    })),
                ],
                CommitOptions::default(),
            )
            .await
            .expect("commit");

        // 订阅 + 推一帧「在飞」的增量：这一帧只在内存里（还没入库）。
        let hub = Hub::new();
        let mut subscriber = hub.subscribe(1);
        hub.publish(
            1,
            RemoteEvent::EntryAppended {
                entry: json!({ "id": 999, "kind": "pi.assistant", "text": "in-flight" }),
            },
        );
        assert!(subscriber.recv().await.is_ok(), "{id}: 帧应在飞（内存通道）");

        // kill -9：订阅者 / Hub / 写者一起没。
        drop(session);
        drop(subscriber);
        drop(hub);

        // 重开：基线只由已提交的东西拼出来。
        let source = ImportedSource::open(&path).expect("open source");
        let view = source.snapshot_view(1).expect("snapshot view");
        assert!(
            view.seq.unwrap_or(0) >= 1,
            "{id}: 重开的基线要有已提交的切点"
        );
        let entries = source.entries(1).expect("entries");
        assert!(
            !entries
                .iter()
                .any(|entry| entry.get("id").and_then(serde_json::Value::as_i64) == Some(999)),
            "{id}: 只存在于内存的帧不许出现在重开的基线里"
        );
        assert_eq!(entries.len(), 1, "{id}: 基线里只有已提交的那条 entry");
    }
    assert_manifest_and_disk_agree(root);
}

/// 相位 3「归档复印中」：半截临时件不许留，已就位的世代还在（每库各自一份 `archives/`）。
#[tokio::test]
async fn kill9_during_archive_copy_leaves_no_half_generation() {
    let dir = root_with_two_databases();
    let root = dir.path();

    for id in DATABASES {
        let path = durable_of(root, id);
        let session = Session::open(&path).expect("open session");
        session
            .commit(
                vec![
                    StorageWrite::Conversation(json!({ "id": 1 })),
                    StorageWrite::Entry(json!({
                        "id": 10, "conversationId": 1, "kind": "pi.user",
                        "model": [{ "role": "user", "content": "one", "timestamp": 1 }],
                    })),
                ],
                CommitOptions::default(),
            )
            .await
            .expect("commit");
        // 真归档：临时件 + rename 就位。
        pi_durable::session::commands::archive_conversation(
            &session,
            1,
            1_000,
            Some("20240101".to_string()),
        )
        .await
        .expect("archive");

        // 模拟「复印到一半被 kill -9」：临时件写好了，rename 还没发生。
        let archives = archives_of(root, id);
        std::fs::write(archives.join("gen-20240102.db.tmp"), b"half a generation").unwrap();

        // kill -9：不 close 直接丢内存态。
        drop(session);

        // 重开：装配点（`open_core`）顺手清半截临时件 —— 生产的每库装配走的就是这条。
        let provider = data_databases::LocalStorageProvider::new(root);
        let entry = DatabaseEntry {
            id: id.to_string(),
            display_name: id.to_string(),
            created_at: 0,
            version: 0,
            request_id: None,
        };
        let core = nous_server::databases::open_core(
            &provider,
            &entry,
            root,
            1_000,
            pi_durable::session::commands::TakeoverLimits::default(),
        )
        .await
        .expect("reopen core");
        drop(core);

        assert!(
            !archives.join("gen-20240102.db.tmp").exists(),
            "{id}: 半截归档复印件不许留"
        );
        assert!(
            archives.join("gen-20240101.db").exists(),
            "{id}: 已就位的世代不该被误删"
        );
    }
    assert_manifest_and_disk_agree(root);
}

/// 相位 4「清单写入中」：临时件清掉、清单仍是上一版；清单 ↔ 磁盘一致（含对账两条）。
#[tokio::test]
async fn kill9_during_manifest_write_keeps_manifest_and_disk_in_sync() {
    let dir = root_with_two_databases();
    let root = dir.path();
    let databases = root.join("databases");

    // 「写到一半」：同目录临时件（`.<名>.tmp-<pid>`）在，`manifest.json` 还是上一版。
    let temp = databases.join(format!(".manifest.json.tmp-{}", std::process::id()));
    std::fs::write(&temp, b"{\"databases\":[{\"id\":\"wor").unwrap();

    // 重启（kill -9 之后的第一次启动）。
    let engine = Databases::open(root).expect("reopen databases");
    assert!(!temp.exists(), "清单临时件必须清掉（不许半截留在盘上）");
    let mut ids: Vec<String> = engine.list().into_iter().map(|entry| entry.id).collect();
    ids.sort();
    assert_eq!(ids, DATABASES.iter().map(|id| id.to_string()).collect::<Vec<_>>());
    drop(engine);

    // 对账两条（崩溃窗口的两种半截）：
    // (a) 目录已建、清单还没写 → 领养进清单（丢数据比多一行更糟）。
    std::fs::create_dir_all(databases.join("orphan")).unwrap();
    // (b) 清单里有、目录没有 → 从清单摘除（幽灵库）。
    let mut manifest = data_databases::manifest::read_manifest(root).expect("read manifest");
    manifest.databases.push(DatabaseEntry {
        id: "ghost".to_string(),
        display_name: "ghost".to_string(),
        created_at: 0,
        version: 0,
        request_id: None,
    });
    data_databases::manifest::write_manifest(root, &manifest).expect("write manifest");

    let engine = Databases::open(root).expect("reopen after reconcile");
    let mut ids: Vec<String> = engine.list().into_iter().map(|entry| entry.id).collect();
    ids.sort();
    assert!(
        ids.contains(&"orphan".to_string()),
        "目录有、清单没有 → 领养：{ids:?}"
    );
    assert!(
        !ids.contains(&"ghost".to_string()),
        "清单有、目录没有 → 摘除：{ids:?}"
    );
    assert!(databases.join("orphan").is_dir());
}

/// 相位 5「改名 rename 中」：intent 对账 —— 目录已搬 → 补完；目录没搬 → 当作没改过。
#[tokio::test]
async fn kill9_during_rename_is_reconciled_by_the_intent() {
    let dir = root_with_two_databases();
    let root = dir.path();
    let databases = root.join("databases");

    // (a) intent 落盘 + 目录已 rename + 清单还是旧 id（kill 在「改清单」之前）。
    data_databases::manifest::write_intent(
        root,
        &RenameIntent {
            from: "work".to_string(),
            to: "team".to_string(),
            request_id: "rename-1".to_string(),
            at: 1,
        },
    )
    .expect("write intent");
    std::fs::rename(databases.join("work"), databases.join("team")).expect("rename dir");

    let engine = Databases::open(root).expect("reopen after half rename");
    let ids: Vec<String> = engine.list().into_iter().map(|entry| entry.id).collect();
    assert!(ids.contains(&"team".to_string()), "改名要补完：{ids:?}");
    assert!(!ids.contains(&"work".to_string()), "旧 id 不许留着：{ids:?}");
    assert!(
        !data_databases::databases::intent_file(root).exists(),
        "对账完 intent 要清掉"
    );
    drop(engine);

    // (b) intent 落盘、目录**没** rename（kill 在 rename 之前）→ 清单保持原样。
    data_databases::manifest::write_intent(
        root,
        &RenameIntent {
            from: "team".to_string(),
            to: "team2".to_string(),
            request_id: "rename-2".to_string(),
            at: 2,
        },
    )
    .expect("write intent");
    let engine = Databases::open(root).expect("reopen after aborted rename");
    let ids: Vec<String> = engine.list().into_iter().map(|entry| entry.id).collect();
    assert!(ids.contains(&"team".to_string()), "目录没搬 → 当作没改过：{ids:?}");
    assert!(!ids.contains(&"team2".to_string()), "{ids:?}");
    assert!(
        !data_databases::databases::intent_file(root).exists(),
        "对账完 intent 要清掉"
    );
    drop(engine);

    assert!(databases.join("team").is_dir());
    assert!(!databases.join("work").exists());
    let mut ids: Vec<String> = Databases::open(root)
        .expect("final reopen")
        .list()
        .into_iter()
        .map(|entry| entry.id)
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["default".to_string(), "team".to_string()]);
}