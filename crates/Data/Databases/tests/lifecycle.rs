//! #175 的生命周期与崩溃安全判据：真临时目录、无网络、无固定端口。
//!
//! kill -9 不可在测试里真发，所以把「中断点」做成磁盘上的状态再 `Databases::open`：
//! 清单半截 = 残留临时文件；改名半截 = 目录已 rename 但清单没跟上 + intent 在。

use std::fs;
use std::path::Path;

use data_databases::{
    DatabaseUsage, Databases, DatabasesError, LocalStorageProvider, StorageProvider,
};
use pi_durable::{Storage, StorageWrite};
use serde_json::json;

/// 在根上造一份「WAL 里有已提交、未 checkpoint 的事务」的旧单库。
///
/// **故意不 drop** `Storage`：drop 会触发 WAL checkpoint，把事务并进主库，
/// 就不再是测试要钉的那个窗口了。`mem::forget` = 镜像 kill -9 后留下的活连接。
fn seed_committed_wal(root: &Path) {
    let mut storage = Storage::open(root.join("nous.db")).expect("open legacy db");
    storage
        .commit(
            &[vec![StorageWrite::Conversation(json!({ "id": 2 }))]],
            |_, _| {},
        )
        .expect("commit into WAL");
    std::mem::forget(storage);
}

fn open(dir: &tempfile::TempDir) -> Databases {
    Databases::open(dir.path()).expect("open databases")
}

fn ids(db: &Databases) -> Vec<String> {
    db.list().into_iter().map(|entry| entry.id).collect()
}

fn write_intent(dir: &tempfile::TempDir, from: &str, to: &str, request_id: &str) {
    let intent = json!({
        "from": from,
        "to": to,
        "requestId": request_id,
        "at": 1,
    });
    fs::write(
        dir.path().join("databases/intents/rename.json"),
        serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();
}

/// 建 / 列 / 改 / 删在重启后仍是同一份清单（落盘了，不是内存里的）。
#[test]
fn lifecycle_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    let patched = db
        .patch(
            "work",
            Some("工作室"),
            None,
            0,
            "patch-1",
            DatabaseUsage::default(),
            20,
        )
        .unwrap();
    assert_eq!(patched.entry.display_name, "工作室");
    assert_eq!(patched.entry.version, 1);
    drop(db);

    let db = open(&dir);
    let work = db.get("work").expect("work 还在清单里");
    assert_eq!(work.display_name, "工作室");
    assert_eq!(work.version, 1);
    assert_eq!(work.request_id.as_deref(), Some("patch-1"));
}

/// 同 `requestId` 跨重启重放：不产生第二次变更（displayName 保持第一次的值）。
#[test]
fn patch_replay_is_idempotent_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    db.patch(
        "work",
        Some("第一次"),
        None,
        0,
        "patch-1",
        DatabaseUsage::default(),
        20,
    )
    .unwrap();
    drop(db);

    let mut db = open(&dir);
    let replay = db
        .patch(
            "work",
            Some("第二次"),
            None,
            0,
            "patch-1",
            DatabaseUsage::default(),
            30,
        )
        .unwrap();
    assert!(replay.replay);
    assert_eq!(replay.entry.display_name, "第一次");
    assert_eq!(replay.entry.version, 1);
}

/// kill -9 于清单写半截：`manifest.json` 是旧的，旁边留有临时文件。重启后清临时文件、
/// 旧清单照读（无幽灵库、无丢库）。
#[test]
fn half_written_manifest_tmp_is_purged_and_old_manifest_survives() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    drop(db);

    let tmp = dir.path().join("databases/.manifest.json.tmp-999");
    fs::write(&tmp, b"{\"databases\":[{\"id\":\"ghost\"").unwrap();

    let db = open(&dir);
    assert!(!tmp.exists(), "残留临时文件该被清掉");
    assert_eq!(ids(&db), vec!["default".to_string(), "work".to_string()]);
    assert_eq!(db.repairs(), &[] as &[String]);
}

/// kill -9 于改名半截（目录已 rename、清单还是旧 id、intent 在）：重启补完。
#[test]
fn intent_after_rename_finishes_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    drop(db);

    fs::rename(
        dir.path().join("databases/work"),
        dir.path().join("databases/team"),
    )
    .unwrap();
    write_intent(&dir, "work", "team", "rename-1");

    let db = open(&dir);
    assert!(db.get("work").is_none());
    let team = db.get("team").expect("team 已补完");
    assert_eq!(team.request_id.as_deref(), Some("rename-1"));
    assert!(dir.path().join("databases/team").is_dir());
    assert!(!dir.path().join("databases/intents/rename.json").exists());
}

/// kill -9 于改名半截（intent 已落盘、目录还没 rename）：重启后当作没改过。
#[test]
fn intent_without_rename_keeps_the_old_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    drop(db);

    write_intent(&dir, "work", "team", "rename-1");

    let db = open(&dir);
    assert!(db.get("work").is_some(), "目录没 rename，清单保持原样");
    assert!(db.get("team").is_none());
    assert!(!dir.path().join("databases/intents/rename.json").exists());
}

/// 目录有、清单没有 → 领养；清单有、目录没有 → 摘除。两条都报告。
#[test]
fn reconcile_adopts_orphan_dirs_and_prunes_ghost_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    drop(db);

    fs::remove_dir_all(dir.path().join("databases/work")).unwrap();
    fs::create_dir_all(dir.path().join("databases/adopted")).unwrap();

    let db = open(&dir);
    assert_eq!(ids(&db), vec!["adopted".to_string(), "default".to_string()]);
    assert!(db.get("work").is_none());
    assert!(db.repairs().iter().any(|line| line.contains("幽灵")));
    assert!(db.repairs().iter().any(|line| line.contains("领养")));
}

/// 旧单库领养：数据根上的 `nous.db` 一族搬进 `databases/default/`，清单补 default。
#[test]
fn legacy_single_db_is_adopted_into_default() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("nous.db"), b"legacy").unwrap();
    fs::write(dir.path().join("nous-plugins.db"), b"legacy").unwrap();

    let db = open(&dir);
    assert!(db.get("default").is_some());
    assert!(dir.path().join("databases/default/nous.db").is_file());
    assert!(dir
        .path()
        .join("databases/default/nous-plugins.db")
        .is_file());
    assert!(!dir.path().join("nous.db").exists());
    assert!(db.repairs().iter().any(|line| line.contains("领养")));
}

/// 删库：目录与清单一起消失，重启后不复活。
#[test]
fn delete_removes_directory_and_manifest_entry() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    db.remove("work", DatabaseUsage::default(), false).unwrap();
    assert!(!dir.path().join("databases/work").exists());
    drop(db);

    let db = open(&dir);
    assert!(db.get("work").is_none());
    assert!(!dir.path().join("databases/work").exists());
}

/// 路径穿越 / 大小写：引擎层就拒，磁盘一根毛都不动。
#[test]
fn traversal_and_uppercase_ids_never_touch_disk() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    for bad in ["../evil", "a/b", "a\\b", "Work", ".hidden"] {
        let error = db.create(Some(bad), "坏", "create-bad", 10).unwrap_err();
        assert!(matches!(error, DatabasesError::InvalidId(_)), "{bad:?}");
        assert!(!dir.path().join("databases").join(bad).exists());
    }
}

/// `StorageProvider` 缝：只认 id，不认路径；负向 id 在碰文件前被拒。
#[test]
fn storage_provider_resolves_by_id_and_rejects_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let provider = LocalStorageProvider::new(dir.path());
    assert_eq!(
        provider.durable_path("work"),
        dir.path().join("databases/work/nous.db")
    );
    assert!(provider.open("../evil").is_err());
}

/// 新建的空库也能被 `StorageProvider` 打开（写模式会建 `nous.db`）。
#[test]
fn storage_provider_opens_a_freshly_created_database() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.create(Some("work"), "工作", "create-1", 10).unwrap();
    drop(db);

    let provider = LocalStorageProvider::new(dir.path());
    let storage = provider.open("work").expect("open fresh database");
    drop(storage);
    assert!(dir.path().join("databases/work/nous.db").is_file());
}

/// 领养必须把 SQLite 的侧车文件一起搬：`nous.db-wal` 里有已提交但未 checkpoint 的事务。
/// 只搬主库的话，`Storage::open(default/nous.db)` 会读不到那条会话。
#[test]
fn adoption_carries_the_wal_sidecar_and_committed_rows_survive() {
    let dir = tempfile::tempdir().unwrap();
    seed_committed_wal(dir.path());
    assert!(
        dir.path().join("nous.db-wal").is_file(),
        "测试前提：WAL 侧车还在（没被 checkpoint 掉）"
    );

    let db = open(&dir);
    assert!(db.get("default").is_some());
    for name in ["nous.db", "nous.db-wal", "nous.db-shm"] {
        assert!(!dir.path().join(name).exists(), "{name} 没从旧根搬走");
        assert!(
            dir.path().join("databases/default").join(name).exists(),
            "{name} 没搬进 databases/default/"
        );
    }

    let adopted =
        Storage::open(dir.path().join("databases/default/nous.db")).expect("open adopted db");
    assert!(
        adopted.conversation(2).unwrap().is_some(),
        "WAL 里已提交的会话必须在领养后读得到"
    );
}

/// 「搬了一半就崩」：主库已经进了 `default/`，WAL / SHM 还留在旧根。下次 `open` 接着搬，
/// 搬完仍要读得到 WAL 里那条已提交事务。
#[test]
fn a_half_moved_legacy_adoption_finishes_the_sidecars_on_next_open() {
    let dir = tempfile::tempdir().unwrap();
    seed_committed_wal(dir.path());
    fs::create_dir_all(dir.path().join("databases/default")).unwrap();
    fs::rename(
        dir.path().join("nous.db"),
        dir.path().join("databases/default/nous.db"),
    )
    .unwrap();
    assert!(
        dir.path().join("nous.db-wal").is_file(),
        "测试前提：模拟崩溃后 WAL 留在了旧根"
    );

    let db = open(&dir);
    assert!(db.get("default").is_some(), "续搬后清单里要有 default");
    assert!(
        !dir.path().join("nous.db-wal").exists(),
        "WAL 在下次 open 时该被搬走"
    );
    assert!(
        dir.path().join("databases/default/nous.db-wal").exists(),
        "WAL 该落到 default/ 里"
    );

    let adopted =
        Storage::open(dir.path().join("databases/default/nous.db")).expect("open adopted db");
    assert!(
        adopted.conversation(2).unwrap().is_some(),
        "半搬续搬不能丢 WAL 里已提交的事务"
    );
}
