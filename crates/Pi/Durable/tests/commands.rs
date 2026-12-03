//! `session::commands` 的判据：幂等、中止、fork。三条都在真 sqlite 上跑。

use pi_chord::sqlite::SqliteExecutor;
use pi_durable::actor::Actor;
use pi_durable::session::commands::{
    abort, fork, mark_read, submit_message, CommandError, ForkRequest, SubmitRequest,
};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{Storage, StorageWrite};
use serde_json::{json, Value};

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-durable-commands-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    path
}

async fn seeded(tag: &str) -> (Session, std::path::PathBuf) {
    let path = temp_db(tag);
    let session = Session::open(&path).unwrap();
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    (session, path)
}

fn request(content: Value, request_id: Option<&str>) -> SubmitRequest {
    SubmitRequest {
        conversation: 1,
        content,
        request_id: request_id.map(str::to_string),
    }
}

/// 判据用的注入时刻（epoch 毫秒）。durable 的命令不读挂钟，时间全从这里进。
const NOW: i64 = 1_700_000_000_000;

#[tokio::test]
async fn current_live_document_resolves_the_singleton_by_address() {
    let (session, path) = seeded("live-by-address").await;

    // 空库：地址里没有在世化身。
    assert!(
        pi_durable::session::commands::current_live_document(&session, 1)
            .await
            .unwrap()
            .is_none(),
        "还没有 pi.live 时必须是 None"
    );

    // 第一轮建的那份（live_record 是起轮 DocumentCreate 的真形状）。
    let record = pi_durable::harness::generation::live_record(20, 1);
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 20,
                record: record.clone(),
                content: pi_durable::DocumentContent::Base {
                    version: 0,
                    value: json!({}),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        pi_durable::session::commands::current_live_document(&session, 1).await.unwrap(),
        Some(20),
        "在世的 pi.live 按地址解析出它的 id"
    );

    // 别的会话、别的 kind 都不受影响（地址五列里 kind/owner 都参与）。
    assert_eq!(
        pi_durable::session::commands::current_live_document(&session, 2).await.unwrap(),
        None,
        "另一个会话的 live 地址是空的"
    );

    drop(session);
    let _ = path;
}

/// #158：起轮建 `pi.live` 之前先问地址；候选 id 已被占（系统段 / 任务先写过）时铸新的，
/// 不能拿一个已属于 entry 的 id 去 `DocumentCreate`（那会拒绝并关掉会话）。
#[tokio::test]
async fn resolve_live_document_bumps_a_taken_candidate_and_then_reuses_the_address() {
    let (session, _path) = seeded("live-resolve").await;
    session
        .commit(
            vec![StorageWrite::Entry(json!({
                "id": 20,
                "conversationId": 1,
                "kind": "pi.system",
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let id = pi_durable::session::commands::resolve_live_document(&session, 1, 20)
        .await
        .unwrap();
    assert_ne!(id, 20, "候选 20 已经属于 entry：必须换一个 id");
    assert!(
        session.snapshot(id).await.unwrap().is_some(),
        "resolve 要在同一次提交里把 pi.live 建出来"
    );

    let again = pi_durable::session::commands::resolve_live_document(&session, 1, 30)
        .await
        .unwrap();
    assert_eq!(again, id, "地址里有在世化身时忽略候选、复用同一份");
}

#[tokio::test]
async fn the_same_request_id_yields_one_submission_not_two() {
    let (session, path) = seeded("idempotent").await;

    let actor = Actor::human("joe");
    let first = submit_message(&session, request(json!("hello"), Some("req-1")), &actor, NOW)
        .await
        .expect("第一次受理");
    let second = submit_message(&session, request(json!("hello again"), Some("req-1")), &actor, NOW)
        .await
        .expect("第二次受理");
    assert_eq!(second.submission_id, first.submission_id, "同一个 requestId → 同一条 submission");
    assert_eq!(second.status, "queued");

    // 不同 requestId 才会再写一条。
    let third = submit_message(&session, request(json!("third"), Some("req-2")), &actor, NOW)
        .await
        .expect("第三次受理");
    assert_ne!(third.submission_id, first.submission_id);

    session.close().await.unwrap();
    let storage = Storage::open_read_only(&path).unwrap();
    let submissions = storage.submissions(1).unwrap();
    assert_eq!(submissions.len(), 2, "两次同 requestId 只该落一条；第三次才加一条");
    assert_eq!(
        submissions
            .iter()
            .filter(|record| record["requestId"] == json!("req-1"))
            .count(),
        1
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn content_that_is_neither_text_nor_parts_is_a_bad_request() {
    let (session, path) = seeded("bad-content").await;
    let error = submit_message(&session, request(json!(42), None), &Actor::system("test"), NOW)
        .await
        .expect_err("数字不是 content");
    assert!(matches!(error, CommandError::BadRequest(_)), "实测 {error:?}");
    // 不存在的会话是 404 那一类，不是 400。
    let error = submit_message(
        &session,
        SubmitRequest {
            conversation: 99,
            content: json!("hi"),
            request_id: None,
        },
        &Actor::system("test"),
        NOW,
    )
    .await
    .expect_err("会话不存在");
    assert!(matches!(error, CommandError::NotFound(_)), "实测 {error:?}");
    session.close().await.unwrap();
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn abort_marks_every_live_task_and_refuses_when_idle() {
    let (session, path) = seeded("abort").await;
    assert!(
        matches!(abort(&session, 1).await, Err(CommandError::Conflict(_))),
        "没有活跃任务时中止是冲突，不是成功"
    );

    session
        .commit(
            vec![
                StorageWrite::Task(json!({
                    "id": 10,
                    "conversationId": 1,
                    "kind": "pi.generation",
                    "version": 1,
                    "input": {},
                    "background": false,
                    "abortRequested": false,
                    "state": { "status": "running" },
                })),
                StorageWrite::Task(json!({
                    "id": 11,
                    "conversationId": 1,
                    "kind": "pi.generation",
                    "version": 1,
                    "input": {},
                    "background": false,
                    "abortRequested": false,
                    "state": { "status": "terminal" },
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let outcome = abort(&session, 1).await.expect("有活跃任务");
    assert_eq!(outcome.tasks, vec![10], "终态任务不碰");

    session.close().await.unwrap();
    let storage = Storage::open_read_only(&path).unwrap();
    let tasks = storage.tasks(1).unwrap();
    let live = tasks.iter().find(|task| task["id"] == json!(10)).unwrap();
    assert_eq!(live["abortRequested"], json!(true));
    assert_eq!(live["state"]["status"], json!("running"), "状态机不解释、不伪造");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn fork_stores_the_parent_and_only_names_when_a_name_was_given() {
    let (session, path) = seeded("fork").await;
    session
        .commit(
            vec![StorageWrite::Entry(json!({
                "id": 5,
                "conversationId": 1,
                "kind": "pi.user",
                "model": [{ "role": "user", "content": "hi", "timestamp": 1 }],
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let anonymous = fork(
        &session,
        ForkRequest {
            conversation: 1,
            at: None,
            name: None,
        },
    )
    .await
    .expect("空闲可以分叉");
    assert_eq!(anonymous.at, 5, "不给 entryId 就从最后一条分叉");

    let named = fork(
        &session,
        ForkRequest {
            conversation: 1,
            at: Some(5),
            name: Some("分支".to_string()),
        },
    )
    .await
    .expect("再分一条");
    assert_eq!(named.at, 5);

    session.close().await.unwrap();
    let storage = Storage::open_read_only(&path).unwrap();
    let record = storage.conversation(anonymous.id).unwrap().expect("新会话在");
    assert_eq!(record["parent"]["conversationId"], json!(1));
    assert_eq!(record["parent"]["at"], json!(5));

    // 名字住在 `qrd3wh.sessions` 文档里，会话树合并它。
    let store = pi_durable::storage::import::ImportedStore::read(&path).unwrap();
    let items = pi_durable::storage::sessions::render_sessions(&store).unwrap();
    let anonymous_item = items.iter().find(|item| item.id == anonymous.id).unwrap();
    assert_eq!(anonymous_item.name, "", "没给名字就是空串，不生成默认名");
    let named_item = items.iter().find(|item| item.id == named.id).unwrap();
    assert_eq!(named_item.name, "分支");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn fork_is_refused_while_the_session_is_busy() {
    let (session, path) = seeded("fork-busy").await;
    session
        .commit(
            vec![StorageWrite::Task(json!({
                "id": 20,
                "conversationId": 1,
                "kind": "pi.generation",
                "version": 1,
                "input": {},
                "background": false,
                "abortRequested": false,
                "state": { "status": "running" },
            }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    assert!(matches!(
        fork(
            &session,
            ForkRequest {
                conversation: 1,
                at: None,
                name: None,
            }
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    session.close().await.unwrap();
    let _ = std::fs::remove_file(&path);
}

// ── review 4：归档闭包 + 墓碑同一次提交 ────────────────────────────────────

/// 只读看一眼。**别在这里用 `Storage::open`**：它会再开一条写连接，和还活着的
/// `Session` 抢 WAL，后面的 `commit` 会回 `disk I/O error`。
fn count(path: &std::path::Path, table: &str) -> i64 {
    let storage = Storage::open_read_only(path).unwrap();
    let table = match table {
        "conversations" => "conversations",
        "entries" => "entries",
        other => panic!("未知表 {other}"),
    };
    let row = storage.store().db().get(&format!("SELECT count(*) AS n FROM {table}"), &[]).unwrap().unwrap();
    match row.get("n").unwrap() {
        pi_chord::sqlite::SqliteValue::Integer(n) => *n,
        other => panic!("count 不是整数：{other:?}"),
    }
}

fn archived_tombstone(path: &std::path::Path, id: i64) -> bool {
    let storage = Storage::open_read_only(path).unwrap();
    storage.store().db().get(
        "SELECT 1 AS hit FROM document_revisions WHERE content LIKE ?",
        &[pi_chord::sqlite::SqliteValue::Text(format!("%\"archived\":{{\"{id}\"%"))],
    ).map(|r| r.is_some()).unwrap_or(false)
}

#[tokio::test]
async fn archive_writes_the_tombstone_in_the_same_commit_as_the_generation() {
    let (session, path) = seeded("archive-atomic").await;
    session.commit(
        vec![StorageWrite::Entry(json!({
            "id": 2, "conversationId": 1, "kind": "pi.user",
            "model": [{ "role": "user", "content": "hello" }],
        }))],
        Default::default(),
    ).await.unwrap();
    let before_entries = count(&path, "entries");
    let before_tombstone = archived_tombstone(&path, 1);

    let result = pi_durable::session::commands::archive_conversation(&session, 1, 1_760_000_000_000, Some("20260101".into())).await.unwrap();
    assert_eq!(result.rows, 4, "闭包含会话 + entry + 两份 record_ids");
    assert_eq!(count(&path, "entries"), before_entries, "归档不删活库行");
    assert!(archived_tombstone(&path, 1), "墓碑与 generation 一次提交可见");
    assert!(!before_tombstone, "归档前不该有墓碑");
    // 真删原件后走 restore（wire.md：原件还在时 restore 必须 500，这里只测打捞路径）。
    pi_durable::session::commands::purge_session(&session, 1, Actor::system("test"), NOW)
        .await
        .unwrap();
    assert_eq!(count(&path, "entries"), 0, "purge 撕掉活库行");

    // 恢复同理：一行提交把闭包写回 + 抹墓碑。
    let restored = pi_durable::session::commands::restore_conversation(&session, 1, "20260101".into(), 1_760_000_010_000).await.unwrap();
    assert_eq!(restored.rows, 4);
    assert_eq!(count(&path, "entries"), before_entries, "捞回的 entries 与归档前一致");
    assert!(!archived_tombstone(&path, 1), "恢复后墓碑抹掉");
}

/// review 4 负向哨兵：墓碑提交前 generation 写入失败 → 库里墓碑 / entries 不变。
/// 注入点只在 #[cfg(test)] 下由环境变量开；失败时 generation 文件也不许留下半截。
#[tokio::test]
async fn failed_generation_write_leaves_no_tombstone_and_no_orphan_file() {
    let dir = std::env::temp_dir().join(format!("nous-archive-fail-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    let session = Session::open(&path).unwrap();
    session.commit(vec![StorageWrite::Conversation(json!({"id": 9}))], Default::default()).await.unwrap();
    let before_entries = count(&path, "conversations");
    assert!(!archived_tombstone(&path, 9));

    std::env::set_var("NOUS_TEST_ARCHIVE_FAIL_AFTER_WRITE", "20260102");
    let result = pi_durable::session::commands::archive_conversation(&session, 9, 1_760_000_000_000, Some("20260102".into())).await;
    std::env::remove_var("NOUS_TEST_ARCHIVE_FAIL_AFTER_WRITE");

    assert!(result.is_err(), "注入失败后 archive 必须报错：{result:?}");
    assert_eq!(count(&path, "conversations"), before_entries, "失败不许动活库行");
    assert!(!archived_tombstone(&path, 9), "失败不许留墓碑");
    let gen = path.parent().unwrap().join("archives/gen-20260102.db");
    assert!(!gen.exists(), "失败不许留半截 generation 文件");
    assert!(!gen.with_extension("db.tmp").exists(), "失败也不许留 .db.tmp 半截文件");
}

#[tokio::test]
async fn tombstone_failure_after_generation_write_removes_the_orphan() {
    let dir = std::env::temp_dir().join(format!("nous-archive-tomb-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    let session = Session::open(&path).unwrap();
    session.commit(vec![StorageWrite::Conversation(json!({"id": 7}))], Default::default()).await.unwrap();

    std::env::set_var("NOUS_TEST_ARCHIVE_FAIL_BEFORE_TOMBSTONE", "20260103");
    let result = pi_durable::session::commands::archive_conversation(&session, 7, 1_760_000_000_000, Some("20260103".into())).await;
    std::env::remove_var("NOUS_TEST_ARCHIVE_FAIL_BEFORE_TOMBSTONE");
    assert!(result.is_err(), "墓碑前失败必须报错：{result:?}");
    assert!(!archived_tombstone(&path, 7));
    assert!(!path.parent().unwrap().join("archives/gen-20260103.db").exists(), "孤儿 generation 必须删掉");
}

// ── 2026-12-02：purge 只改墓碑，不许动同一份文档里的别的键 ──────────────────
//
// 线上事故：撕一条会话，整份 `qrd3wh.sessions` 被覆盖成 `{archived}`，于是
// `names` / `pins` / `templates` / `selection` / `origins` 一起没了 ——
// 桌面端表现为「所有会话都没名字了」。判据钉两件事：
// ① 撕完，别的键逐键不变；② 文档行（`documents.record`）的 `createdAt` 不被改写。
//
// 注意 gen 日期**必须各用各的**：`archives/gen-<日期>.db` 落在 db 的父目录（这里是 /tmp），
// 同一天的两个测试并发写同一份 gen 文件会互相踩（`write_generation` 的 .db.tmp 也是同一个路径）。

fn session_document_value(path: &std::path::Path, kind: &str) -> Value {
    let storage = Storage::open_read_only(path).unwrap();
    let record = storage
        .find_document(
            &json!({ "kind": kind, "scope": { "kind": "session" } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .expect("session 作用域文档应当在");
    let id = record.get("id").and_then(Value::as_i64).unwrap();
    storage
        .materialize(id, pi_durable::DocumentPoint::Current)
        .unwrap()
        .expect("文档应当可读")
        .value
}

fn document_row_record(path: &std::path::Path, id: i64) -> Value {
    let storage = Storage::open_read_only(path).unwrap();
    let row = storage
        .store()
        .db()
        .get(
            "SELECT record FROM documents WHERE id = ?",
            &[pi_chord::sqlite::SqliteValue::Integer(id)],
        )
        .unwrap()
        .expect("documents 行应当在");
    match row.get("record").unwrap() {
        pi_chord::sqlite::SqliteValue::Text(text) => serde_json::from_str(text).unwrap(),
        other => panic!("record 不是文本：{other:?}"),
    }
}

#[tokio::test]
async fn purge_keeps_every_other_key_of_the_session_document() {
    let (session, path) = seeded("purge-keeps-keys").await;
    // 再来一条会话 + 名字 / 模板 / 置顶 / 未读 / 选中，全住同一份文档。
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 3, "conversationId": 1, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hi" }],
                })),
            ],
            Default::default(),
        )
        .await
        .unwrap();
    pi_durable::session::commands::rename_session(&session, 1, "早会")
        .await
        .unwrap();
    pi_durable::session::commands::rename_session(&session, 2, "别动我")
        .await
        .unwrap();
    pi_durable::session::commands::set_pin(
        &session,
        pi_durable::session::commands::PinRequest {
            conversation: 2,
            pinned: true,
            request_id: "pin-2".to_string(),
        },
    )
    .await
    .unwrap();
    pi_durable::session::commands::mark_read(&session, 2, NOW)
        .await
        .unwrap();

    let before = session_document_value(&path, "qrd3wh.sessions");
    let before_unread = session_document_value(&path, "qrd3wh.unread");
    assert_eq!(before["names"]["1"], json!("早会"), "改名前提起点");
    assert_eq!(before["names"]["2"], json!("别动我"));
    assert_eq!(before["pins"]["ids"], json!(["2"]), "置顶在");

    // 归档 → 撕（wire.md：purge 必须先有墓碑）。
    pi_durable::session::commands::archive_conversation(&session, 1, 1_760_000_000_000, Some("20260202".into()))
        .await
        .unwrap();
    pi_durable::session::commands::purge_session(&session, 1, Actor::system("test"), NOW)
        .await
        .unwrap();

    let after = session_document_value(&path, "qrd3wh.sessions");
    assert_eq!(after["names"], before["names"], "名字表一个键都不许丢（线上事故）");
    assert_eq!(after["pins"], before["pins"], "置顶不许被撕掉");
    assert_eq!(after["templates"], before["templates"], "模板挂载不许丢");
    assert_eq!(after["selection"], before["selection"], "选中态不许丢");
    assert_eq!(after["origins"], before["origins"], "血缘不许丢");
    assert_eq!(
        after["archived"]["1"]["purged"],
        json!(true),
        "墓碑翻 purged=true"
    );
    assert_eq!(
        after["archived"]["1"]["gen"],
        json!("20260202"),
        "墓碑记的是归档那一代"
    );

    // 未读水位同理：只删被撕那条，别的键不动。
    let after_unread = session_document_value(&path, "qrd3wh.unread");
    assert_eq!(after_unread["marks"], before_unread["marks"], "未读水位不许整份被顶掉");
}

/// 文档行的 `createdAt` 是 `alive_at(At(seq))` 的可见区间起点：purge 不许改写它。
/// 改写成新 seq 会让这份文档的「过去」读成不存在（历史 diff / rollback 全部失效）。
#[tokio::test]
async fn purge_does_not_rewrite_the_document_rows_created_at() {
    let (session, path) = seeded("purge-keeps-created-at").await;
    pi_durable::session::commands::rename_session(&session, 1, "早会")
        .await
        .unwrap();
    let doc_id = Storage::open_read_only(&path)
        .unwrap()
        .find_document(
            &json!({ "kind": "qrd3wh.sessions", "scope": { "kind": "session" } }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .unwrap()
        .get("id")
        .and_then(Value::as_i64)
        .unwrap();
    let created_before = document_row_record(&path, doc_id)["createdAt"].clone();

    pi_durable::session::commands::archive_conversation(&session, 1, 1_760_000_000_000, Some("20260303".into()))
        .await
        .unwrap();
    pi_durable::session::commands::purge_session(&session, 1, Actor::system("test"), NOW)
        .await
        .unwrap();

    let created_after = document_row_record(&path, doc_id)["createdAt"].clone();
    assert_eq!(created_after, created_before, "documents.record.createdAt 不许被改写");
    assert!(created_before.is_i64(), "真库上的 createdAt 是数字：{created_before:?}");
}

/// #145 C2：fork 按 `fork: asOf` 把父的 `pi.ext` 状态复制到子会话 —— 子从分叉点的状态起走，
/// 父后续对同一文档的改动不泄漏到子。
#[tokio::test]
async fn fork_copies_pi_ext_state_as_of_the_fork_point() {
    let (session, path) = seeded("fork-pi-ext").await;

    // 分叉点 entry id=5 与父状态 `{n:1}` 在**同一个提交**：这样文档状态在 E 的提交末尾。
    session
        .commit(
            vec![
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": 1,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hi", "timestamp": 1 }],
                })),
                StorageWrite::DocumentCreate {
                    id: 10,
                    record: json!({
                        "id": 10,
                        "kind": "pi.ext",
                        "key": "todo",
                        "scope": { "kind": "conversation", "conversationId": 1 },
                        "history": "rewindable",
                        "fork": "asOf",
                    }),
                    content: pi_durable::DocumentContent::Base {
                        version: 1,
                        value: json!({ "version": 1, "state": { "n": 1 } }),
                    },
                },
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    let child = fork(
        &session,
        ForkRequest {
            conversation: 1,
            at: Some(5),
            name: None,
        },
    )
    .await
    .expect("fork");
    assert_eq!(child.at, 5);

    // 分叉之后父再改状态：子不该看见。
    session
        .commit(
            vec![StorageWrite::DocumentChange {
                id: 10,
                content: pi_durable::DocumentContent::Base {
                    version: 1,
                    value: json!({ "version": 1, "state": { "n": 2 } }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();

    session.close().await.unwrap();
    let storage = Storage::open_read_only(&path).unwrap();

    // 父现在是 n=2。
    let parent_value = storage.materialize(10, pi_durable::DocumentPoint::Current).unwrap().unwrap().value;
    assert_eq!(parent_value["state"]["n"], json!(2), "父后续改动生效");

    // 子会话里有一份独立的 pi.ext 文档（新 id），值是分叉点的 n=1。
    let page = storage
        .scan_documents(
            &pi_durable::DocumentQuery {
                scope: json!({ "kind": "conversation", "conversationId": child.id }),
                kind: Some("pi.ext".to_string()),
                at: pi_durable::DocumentPoint::Current,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.items.len(), 1, "子会话应有一份 pi.ext 副本");
    let child_record = &page.items[0];
    assert_eq!(child_record["key"], json!("todo"));
    assert_eq!(child_record["fork"], json!("asOf"));
    assert_eq!(child_record["history"], json!("rewindable"));
    let child_id = child_record["id"].as_i64().unwrap();
    assert_ne!(child_id, 10, "子文档是新化身，id 不复用");
    let child_value = storage
        .materialize(child_id, pi_durable::DocumentPoint::Current)
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(child_value["state"]["n"], json!(1), "子从分叉点状态起走，父后续改动不泄漏");
}

/// 硬违规判据（review-standards）：真相层不读挂钟 —— `submit_message` / `mark_read` 的
/// 时间戳全随**注入的 now** 走。同一口钟拨到不同毫秒，库里记的时间跟着变；要是读了
/// `SystemTime`，这条在假环境下无法成立（挂钟只会往前走，且不受测试控制）。
#[tokio::test]
async fn record_times_follow_the_injected_now_not_the_wall_clock() {
    let (session, path) = seeded("injected-clock").await;
    let actor = Actor::human("joe");

    let first = submit_message(&session, request(json!("first"), None), &actor, 1_000)
        .await
        .expect("第一次受理");
    let second = submit_message(&session, request(json!("second"), None), &actor, 2_000)
        .await
        .expect("第二次受理");

    let storage = Storage::open_read_only(&path).unwrap();
    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: Some(first.entry_id),
                max_entry_id: Some(second.entry_id),
                order: Some(pi_durable::ScanOrder::Ascending),
            },
            10,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    let timestamps: Vec<i64> = entries
        .iter()
        .map(|entry| entry["model"][0]["timestamp"].as_i64().unwrap())
        .collect();
    assert_eq!(timestamps, vec![1_000, 2_000], "user entry 时间戳随注入的钟变");

    // mark_read 的 readAt 同一条纪律：钟拨到 5_000 就记 5_000。
    let read = mark_read(&session, 1, 5_000).await.unwrap();
    assert_eq!(read.read_at, 5_000, "readAt 来自注入的钟");
    let _ = std::fs::remove_file(&path);
}
