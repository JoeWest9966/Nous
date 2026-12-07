//! #179 多库归档 / 备份 / `--check` 判据（bundle + CLI 层，不起 HTTP）。
//!
//! 覆盖票面验收：
//! 1. 两库各建会话各归档 → gen 文件落各自 `databases/<id>/archives/`、互不可见、同日不撞名；
//! 2. 整库目录拷走 → 另一 id `open` 成功且数据完整（物理隔离的正向证明）；
//! 3. 备份/恢复演练覆盖 `nous.db` + `nous-plugins.db` + `archives/` + `resources/`，
//!    且「临时写完、rename 之前」中断不留半份；
//! 4. `--check-all` / `--backup-all` 按库跑（含 CLI 的 `NOUS_DB` 父目录 = 数据根）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use data_databases::{Databases, LocalStorageProvider, StorageProvider};
use nous_server::backup;
use nous_sessions::source::{ImportedSource, SessionSource};
use pi_durable::session::commands::archive_conversation;
use pi_durable::session::{CommitOptions, ObserverRegistry, Session};
use pi_durable::StorageWrite;
use serde_json::json;

fn open_session(provider: &LocalStorageProvider, id: &str) -> Arc<Session> {
    let storage = provider.open(id).expect("open storage");
    Arc::new(Session::with_observers(storage, ObserverRegistry::new()))
}

/// 建一个临时数据根，带 `default` + `work` 两份库（各有一份 plugins 库）。
fn two_databases() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let mut engine = Databases::open(root.clone()).expect("open databases");
    engine
        .create(Some("work"), "工作", "create-work", 0)
        .expect("create work");
    drop(engine);
    // 每库一份 plugins 库（备份必须带上它）。
    for id in ["default", "work"] {
        let dir = root.join("databases").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = nous_store::Store::open(dir.join("nous-plugins.db")).unwrap();
    }
    (dir, root)
}

/// 往一份库里种一条会话 + 一条 entry。
async fn seed_conversation(session: &Session, id: i64, text: &str) {
    let writes = vec![
        StorageWrite::Conversation(json!({ "id": id, "name": text })),
        StorageWrite::Entry(json!({
            "id": id + 1,
            "conversationId": id,
            "kind": "pi.user",
            "data": { "text": text },
        })),
    ];
    let outcome = session
        .commit(writes, CommitOptions::default())
        .await
        .unwrap();
    assert!(outcome.refused.is_none(), "{:?}", outcome.refused);
}

fn gen_file(root: &Path, db: &str, gen: &str) -> PathBuf {
    root.join("databases")
        .join(db)
        .join("archives")
        .join(format!("gen-{gen}.db"))
}

/// gen 文件里的 conversations id（独立 rusqlite 只读连接，不同源）。
fn gen_conversation_ids(path: &Path) -> Vec<i64> {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut stmt = conn
        .prepare("SELECT id FROM conversations ORDER BY id")
        .unwrap();
    let ids = stmt
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    ids
}

#[tokio::test]
async fn two_databases_archive_into_their_own_archives_without_collision() {
    let (_dir, root) = two_databases();
    let provider = LocalStorageProvider::new(root.clone());
    let default = open_session(&provider, "default");
    let work = open_session(&provider, "work");
    seed_conversation(&default, 100, "默认库会话").await;
    seed_conversation(&work, 200, "工作库会话").await;

    // 同一天同一代名：两库都写 gen-20261210.db，必须各落各自 archives/。
    let gen = "20261210";
    let d = archive_conversation(&default, 100, 0, Some(gen.to_string()))
        .await
        .unwrap();
    let w = archive_conversation(&work, 200, 0, Some(gen.to_string()))
        .await
        .unwrap();
    assert_eq!(d.gen, gen);
    assert_eq!(w.gen, gen);

    let default_gen = gen_file(&root, "default", gen);
    let work_gen = gen_file(&root, "work", gen);
    assert!(
        default_gen.exists(),
        "default 归档落 databases/default/archives/"
    );
    assert!(work_gen.exists(), "work 归档落 databases/work/archives/");
    // 互不可见：各自的 gen 只含自己的会话 id。
    assert_eq!(gen_conversation_ids(&default_gen), vec![100]);
    assert_eq!(gen_conversation_ids(&work_gen), vec![200]);

    // 活库各自的归档列表只列出自己那一代、自己那条。
    let default_gens = pi_durable::session::commands::list_archives(&default).unwrap();
    let work_gens = pi_durable::session::commands::list_archives(&work).unwrap();
    let default_ids: Vec<i64> = default_gens
        .iter()
        .flat_map(|g| g.items.iter().map(|i| i.id))
        .collect();
    let work_ids: Vec<i64> = work_gens
        .iter()
        .flat_map(|g| g.items.iter().map(|i| i.id))
        .collect();
    assert_eq!(default_ids, vec![100]);
    assert_eq!(work_ids, vec![200]);
    // 数据根上不再有跨库共用的 archives/（#179 的路径策略）。
    assert!(
        !root.join("archives").exists(),
        "数据根上不该再出现共享 archives/"
    );
}

#[tokio::test]
async fn a_whole_database_directory_can_be_copied_and_opened_under_another_id() {
    let (_dir, root) = two_databases();
    let provider = LocalStorageProvider::new(root.clone());
    {
        let work = open_session(&provider, "work");
        seed_conversation(&work, 7, "整库拷贝").await;
    }

    // 整库目录拷走 → 另一 id。
    let src = root.join("databases").join("work");
    let other = tempfile::tempdir().unwrap();
    let dst_id = "workcopy";
    let dst = other.path().join("databases").join(dst_id);
    std::fs::create_dir_all(&dst).unwrap();
    copy_tree(&src, &dst);

    // 另一台机器的清单对账会把 workcopy 领养进来；再 open 读数据。
    let engine = Databases::open(other.path()).expect("open copied root");
    assert!(
        engine.list().iter().any(|entry| entry.id == dst_id),
        "拷贝过来的目录应被对账领养"
    );
    let provider2 = LocalStorageProvider::new(other.path());
    provider2.open(dst_id).expect("open copied database");
    let source = ImportedSource::open(provider2.durable_path(dst_id)).unwrap();
    let sessions = source.sessions().unwrap();
    assert_eq!(sessions.len(), 1, "会话随整库一起拷走");
    assert_eq!(sessions[0].id, 7);
    assert_eq!(source.entries(7).unwrap().len(), 1, "entry 也完整");
}

fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap();
        }
    }
}

#[tokio::test]
async fn backup_all_covers_every_part_and_interrupted_backup_leaves_no_partial() {
    let (_dir, root) = two_databases();
    let provider = LocalStorageProvider::new(root.clone());
    {
        let default = open_session(&provider, "default");
        seed_conversation(&default, 11, "备份默认库").await;
        // 归档出一份 gen（archives/ 必须进备份）。
        archive_conversation(&default, 11, 0, Some("20261211".to_string()))
            .await
            .unwrap();
    }
    // resources/（附件）也必须进备份。
    let resources = root.join("databases").join("default").join("resources");
    std::fs::create_dir_all(&resources).unwrap();
    std::fs::write(resources.join("note.txt"), b"attachment").unwrap();
    // 给 work 种点数据（先关会话再备份，避免备份时同文件双写者）。
    {
        let work = open_session(&provider, "work");
        seed_conversation(&work, 22, "工作库").await;
    }

    let backup_root = tempfile::tempdir().unwrap();
    let outcomes = backup::backup_all(&root, backup_root.path()).unwrap();
    let ids: Vec<&str> = outcomes.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, vec!["default", "work"], "按清单逐库备份");

    let bd = backup_root.path().join("default");
    assert!(bd.join("nous.db").exists(), "durable 进备份");
    assert!(bd.join("nous-plugins.db").exists(), "plugins 进备份");
    assert!(
        bd.join("archives").join("gen-20261211.db").exists(),
        "archives 进备份"
    );
    assert_eq!(
        std::fs::read(bd.join("resources").join("note.txt")).unwrap(),
        b"attachment"
    );

    // 备份出来的 durable 能过 --check（不同源：走 ops::check）。
    let schema = pi_durable::ops::check(&bd.join("nous.db")).unwrap();
    assert!(schema >= 1);

    // 恢复演练：把备份的 work 拷回一个全新根的另一 id，数据完整。
    let restored_root = tempfile::tempdir().unwrap();
    let restored_dir = restored_root.path().join("databases").join("work");
    std::fs::create_dir_all(&restored_dir).unwrap();
    copy_tree(&backup_root.path().join("work"), &restored_dir);
    Databases::open(restored_root.path()).expect("open restored root");
    let restored = ImportedSource::open(restored_dir.join("nous.db")).unwrap();
    assert_eq!(restored.sessions().unwrap()[0].id, 22, "恢复后会话完整");

    // kill -9 中断模拟：临时写完、rename 之前失败 → 最终目录不存在（没有半份）。
    let interrupted = tempfile::tempdir().unwrap();
    let err = backup::backup_all_inner(&root, interrupted.path(), Some("work")).unwrap_err();
    assert!(err.contains("injected backup failure"), "{err}");
    assert!(
        !interrupted.path().join("work").exists(),
        "中断的库不许留下半份最终目录"
    );
    // 先处理的 default 已完整落盘（这正是原子就位的意义：每库彼此独立）。
    assert!(interrupted.path().join("default").join("nous.db").exists());
}

#[test]
fn check_all_reports_every_database() {
    let (_dir, root) = two_databases();
    let provider = LocalStorageProvider::new(root.clone());
    let _default = open_session(&provider, "default");
    let _work = open_session(&provider, "work");
    let reports = backup::check_all(&root).unwrap();
    let ids: Vec<&str> = reports.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["default", "work"]);
    for report in &reports {
        assert_eq!(
            report.durable_schema,
            Some(2),
            "{} durable schema",
            report.id
        );
        assert!(
            report.plugins_schema.is_some(),
            "{} plugins schema",
            report.id
        );
    }
}

#[test]
fn cli_backup_all_and_check_all_use_nous_db_parent_as_data_root() {
    let (_dir, root) = two_databases();
    let provider = LocalStorageProvider::new(root.clone());
    // 让两份库真有 nous.db。
    drop(open_session(&provider, "default"));
    drop(open_session(&provider, "work"));

    let dest = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nous-app"))
        .arg("--backup-all")
        .arg(dest.path())
        .env("NOUS_DB", root.join("nous.db"))
        .env_remove("NOUS_DATA")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(ids, vec!["default", "work"], "CLI 逐库打 id");
    assert!(dest.path().join("default").join("nous.db").exists());
    assert!(dest.path().join("work").join("nous.db").exists());

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nous-app"))
        .arg("--check-all")
        .env("NOUS_DB", root.join("nous.db"))
        .env_remove("NOUS_DATA")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("default quick_check=ok schema=2"), "{text}");
    assert!(text.contains("work quick_check=ok schema=2"), "{text}");
}
