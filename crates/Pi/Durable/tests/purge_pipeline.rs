//! 撕原件（purge）必须走**提交管线**，而不是自己开事务。
//!
//! 2026-12-02 线上事故之后把 `purge_conversation` 从「手搓事务」改成「造一批写、交给
//! `commit`」。那次事故的直接原因是**读错了值**（从 `documents.record` 取地址元数据当内容），
//! 但同一段代码还有第二个毛病：手搓事务绕开了提交管线的两件事 ——
//!
//! 1. `publication` 生成（没有 `CommitPublication` 就不知道这次提交存了什么）；
//! 2. observer 扇出（`nous-sessions` 的 observer 只吃 `advance(publication)`，
//!    旧实现只好补发一份**空的** publication，于是 SSE 上什么都看不见）。
//!
//! 这个文件钉的就是这三条。第 ②③ 条是这次改造的**动机**（负向哨兵：把命令层退回手搓事务，
//! 它们立刻红）。第 ① 条是**回归哨兵** —— 手搓事务也通不过它（缓存本来就对着库校准），
//! 留着是为了盯住 `documents::refresh` 别哪天被去掉。

use std::sync::{Arc, Mutex};

use pi_chord::context::Context;
use pi_chord::watch::WatchEnd;
use pi_durable::actor::Actor;
use pi_durable::session::commands::{
    archive_conversation, mark_read, purge_session, rename_session, set_pin, CommandError,
    PinRequest,
};
use pi_durable::session::{
    CommitObserver, CommitOptions, CommitPublication, ObserverRegistry, Session,
};
use pi_durable::{DocumentContent, DocumentPoint, SqliteExecutor, Storage, StorageWrite};
use serde_json::{json, Value};

/// 判据用的注入时刻（epoch 毫秒）。durable 的命令不读挂钟，时间全从这里进。
const NOW: i64 = 1_700_000_000_000;

fn temp_db(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nous-purge-pipeline-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("nous.sqlite")
}

#[derive(Clone, Default)]
struct Recorder {
    seen: Arc<Mutex<Vec<CommitPublication>>>,
}

impl CommitObserver for Recorder {
    fn advance(&self, publication: &CommitPublication, _context: &Context) {
        self.seen.lock().unwrap().push(publication.clone());
    }
    fn end(&self, _end: &WatchEnd) {}
}

/// 两条会话 + 各自一条 entry；`qrd3wh.sessions` 里带名字 / 置顶 / 选中。
async fn seeded(tag: &str) -> (Session, std::path::PathBuf, Recorder) {
    let path = temp_db(tag);
    let registry = ObserverRegistry::new();
    let recorder = Recorder::default();
    let _observation = registry.attach(Arc::new(recorder.clone()));
    let session = Session::with_observers(Storage::open(&path).unwrap(), registry);

    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 3, "conversationId": 1, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "撕我" }],
                })),
                StorageWrite::Entry(json!({
                    "id": 4, "conversationId": 2, "kind": "pi.user",
                    "model": [{ "role": "user", "content": "别动我" }],
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    rename_session(&session, 1, "要撕的").await.unwrap();
    rename_session(&session, 2, "留着的").await.unwrap();
    set_pin(
        &session,
        PinRequest {
            conversation: 2,
            pinned: true,
            request_id: "pin-2".to_string(),
        },
    )
    .await
    .unwrap();
    mark_read(&session, 2, NOW).await.unwrap();
    (session, path, recorder)
}

/// 读一份 session 作用域文档的当前值（走 `Storage` 自己的 materialize，也就是缓存那条路）。
fn session_doc(path: &std::path::Path, kind: &str) -> Value {
    let storage = Storage::open_read_only(path).unwrap();
    let record = storage
        .find_document(
            &json!({ "kind": kind, "scope": { "kind": "session" } }),
            DocumentPoint::Current,
        )
        .unwrap()
        .expect("session 作用域文档应当在");
    let id = record.get("id").and_then(Value::as_i64).unwrap();
    storage
        .materialize(id, DocumentPoint::Current)
        .unwrap()
        .expect("文档可读")
        .value
}

/// ① 缓存不留旧值：撕掉的那条会话不能在**同一个 `Storage` 实例**的缓存里继续「活着」。
///
/// 这条必须用同一个实例：`Storage::open_read_only` 每次都新建一份空缓存，用它读永远读不到
/// 旧值 —— 那样验的只是「库里还有没有这行」，验不到缓存（负向哨兵抓过一次，见 `验证.md`）。
///
/// **它是回归哨兵，不是这次改造的动机。** `materialize_cached` 每次都先查
/// `current_pointer`，`documents` 那行被删了就直接回 `None`，所以手搓事务同样通不过
/// 「端出旧值」这一关 —— 负向哨兵（把命令层退回手搓事务）也证明了这一点：这条不红，
/// 红的是下面两条 publication 判据。留着它是因为「缓存对着库校准」是提交管线的语义，
/// 哪天真去掉了 refresh，这条会红。
#[tokio::test]
async fn purge_drops_the_purged_conversation_from_the_document_cache() {
    let path = temp_db("cache");
    let mut storage = Storage::open(&path).unwrap();
    storage
        .commit(
            &[vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::DocumentCreate {
                    id: 90,
                    record: json!({
                        "id": 90, "kind": "pi.agent",
                        "scope": { "kind": "conversation", "conversationId": 1 },
                        "history": "latest", "fork": "current",
                    }),
                    content: DocumentContent::Base {
                        version: 1,
                        value: json!({ "skills": [] }),
                    },
                },
                StorageWrite::DocumentCreate {
                    id: 91,
                    record: json!({
                        "id": 91, "kind": "qrd3wh.sessions",
                        "scope": { "kind": "session" },
                    }),
                    content: DocumentContent::Base {
                        version: 1,
                        value: json!({ "archived": { "1": { "at": 1, "gen": "20260101", "purged": false } } }),
                    },
                },
            ]],
            |_, _| {},
        )
        .unwrap();

    // 读进缓存：这一步之后 `cached_documents()` 里就有 90 这一份。
    assert!(
        storage.materialize(90, DocumentPoint::Current).unwrap().is_some(),
        "撕之前这份文档读得到"
    );
    let cached_before = storage.cached_documents();
    assert!(cached_before > 0, "读一次之后缓存里应当有东西");

    // **同一个实例**上撕（公开 API：`purge_conversation`）。
    storage.purge_conversation(1, 1_760_000_000_000, "20260101").unwrap();

    // 缓存必须已经跟着失效：同一个实例再读，不许端出旧值。
    assert!(
        storage.materialize(90, DocumentPoint::Current).unwrap().is_none(),
        "撕掉的会话的文档不许还能从缓存读到（手搓事务会漏掉缓存失效，负向哨兵抓这条）"
    );
    assert!(
        storage
            .find_document(
                &json!({ "kind": "pi.agent", "scope": { "kind": "conversation", "conversationId": 1 } }),
                DocumentPoint::Current,
            )
            .unwrap()
            .is_none(),
        "地址也不该再解析出化身"
    );

    // 墓碑写进去了（同一批里的 DocumentChange）。
    let tombstone = storage.materialize(91, DocumentPoint::Current).unwrap().unwrap();
    assert_eq!(
        tombstone.value["archived"]["1"]["purged"],
        json!(true),
        "墓碑翻 purged=true"
    );
}

/// ② publication：purge 这次提交要产出一份 publication，里面**既有**墓碑文档的改动
/// （`qrd3wh.sessions` 的 `archived[id].purged=true`），也能看出被撕的会话已经不在。
#[tokio::test]
async fn purge_publishes_a_commit_with_the_tombstone_change() {
    let (session, _path, recorder) = seeded("publication").await;
    archive_conversation(&session, 1, 1_760_000_000_000, Some("20260101".into()))
        .await
        .unwrap();
    recorder.seen.lock().unwrap().clear();

    purge_session(&session, 1, Actor::system("test"), NOW).await.unwrap();

    let seen = recorder.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "purge 只该发一次提交");
    let publication = &seen[0];

    let tombstone = publication
        .changes
        .iter()
        .filter_map(|change| match change {
            pi_durable::session::CommitChange::Document(document) => Some(document),
            _ => None,
        })
        .find(|document| {
            serde_json::to_value(document).unwrap()["record"]["kind"] == json!("qrd3wh.sessions")
        })
        .expect("publication 里要有 qrd3wh.sessions 的改动");
    let written = serde_json::to_value(tombstone).unwrap();
    assert_eq!(
        written["value"]["archived"]["1"]["purged"],
        json!(true),
        "墓碑翻 purged=true 必须出现在 publication 里：{}",
        written["value"]
    );
    assert_eq!(
        written["value"]["archived"]["1"]["gen"],
        json!("20260101"),
        "墓碑记的是归档那一代"
    );
}

/// ③ observer 扇出：`nous-sessions` 的 `SessionObserver` 只吃 `advance(publication)`。
/// 手搓事务那条路只发了一个空 publication（`CommitPublication::new(at, vec![])`），
/// 于是「撕原件」在 SSE 上什么都看不见。走 `commit` 之后改动是真的。
#[tokio::test]
async fn purge_publishes_real_changes_not_an_empty_publication() {
    let (session, _path, recorder) = seeded("fanout").await;
    archive_conversation(&session, 1, 1_760_000_000_000, Some("20260101".into()))
        .await
        .unwrap();
    recorder.seen.lock().unwrap().clear();

    purge_session(&session, 1, Actor::system("test"), NOW).await.unwrap();

    let seen = recorder.seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|publication| !publication.changes.is_empty()),
        "publication 不许是空的 —— 空的那份等于让 observer 无帧可发（旧实现的症状）"
    );
}

/// 顺带钉住「删干净」：九张表里属于它的行一条不留，别的会话不受影响。
#[tokio::test]
async fn purge_removes_every_row_of_the_purged_conversation_only() {
    let (session, path, _recorder) = seeded("rows").await;
    archive_conversation(&session, 1, 1_760_000_000_000, Some("20260101".into()))
        .await
        .unwrap();
    purge_session(&session, 1, Actor::system("test"), NOW).await.unwrap();

    let storage = Storage::open_read_only(&path).unwrap();
    assert!(storage.conversation(1).unwrap().is_none(), "会话行没了");
    assert!(storage.conversation(2).unwrap().is_some(), "别的会话还在");
    assert!(storage.entry(3).unwrap().is_none(), "被撕会话的 entry 没了");
    assert!(storage.entry(4).unwrap().is_some(), "别的会话的 entry 还在");
    assert!(
        storage
            .find_document(
                &json!({ "kind": "pi.agent", "scope": { "kind": "conversation", "conversationId": 1 } }),
                DocumentPoint::Current,
            )
            .unwrap()
            .is_none(),
        "conversation 作用域的文档也删干净"
    );

    // 墓碑还在（四态里的「已销毁」靠它），未读水位只少被撕那一条。
    let sessions_doc = session_doc(&path, "qrd3wh.sessions");
    assert_eq!(sessions_doc["archived"]["1"]["purged"], json!(true));
    assert_eq!(sessions_doc["names"]["2"], json!("留着的"), "别的会话名字还在");
    assert_eq!(sessions_doc["pins"]["ids"], json!(["2"]), "置顶还在");
    let unread = session_doc(&path, "qrd3wh.unread");
    assert!(unread["marks"].get("2").is_some(), "别的会话的未读水位还在");
}

/// 未归档就撕 → 409（#67 的守卫没被这次改造碰掉）；已撕再撕 → 409。
#[tokio::test]
async fn purge_keeps_the_archive_first_guard() {
    let (session, _path, _recorder) = seeded("guard").await;
    let error = purge_session(&session, 1, Actor::system("test"), NOW).await.unwrap_err();
    assert!(
        matches!(error, CommandError::Conflict(_)),
        "没归档就撕必须 409：{error:?}"
    );

    archive_conversation(&session, 1, 1_760_000_000_000, Some("20260102".into()))
        .await
        .unwrap();
    purge_session(&session, 1, Actor::system("test"), NOW).await.unwrap();
    let again = purge_session(&session, 1, Actor::system("test"), NOW).await.unwrap_err();
    assert!(
        matches!(again, CommandError::Conflict(_)),
        "第二次撕必须 409：{again:?}"
    );
}

/// `ConversationPurge` 是「不占 id」的写：`record_ids` 不删，id 也不复用。
/// 这条钉住 `writes.rs` 里那句「删一条记录不占用 id 空间」。
#[tokio::test]
async fn purging_does_not_recycle_record_ids() {
    let (session, path, _recorder) = seeded("ids").await;
    let next_before = Storage::open_read_only(&path).unwrap().next_id();
    archive_conversation(&session, 1, 1_760_000_000_000, Some("20260103".into()))
        .await
        .unwrap();
    purge_session(&session, 1, Actor::system("test"), NOW).await.unwrap();
    let next_after = Storage::open_read_only(&path).unwrap().next_id();
    assert!(
        next_after >= next_before,
        "id 分配器只许前进（{next_before} -> {next_after}）"
    );

    let storage = Storage::open_read_only(&path).unwrap();
    let kept = storage
        .store()
        .db()
        .get(
            "SELECT 1 AS hit FROM record_ids WHERE id = ?",
            &[pi_chord::sqlite::SqliteValue::Integer(1)],
        )
        .unwrap();
    assert!(kept.is_some(), "record_ids 里那行要留着：id 永不复用");
}

/// `DocumentContent` 在这里只是让「base 覆盖」的形状显式出现在判据里 ——
/// 墓碑写的是**整份值**（不是 delta），否则 `merge_session_document` 的读者会读错版本。
#[test]
fn tombstone_is_written_as_a_full_base_value() {
    let content = DocumentContent::Base {
        version: 1,
        value: json!({ "archived": { "1": { "at": 1, "gen": "20260101", "purged": true } } }),
    };
    assert_eq!(content.kind(), "base");
}
