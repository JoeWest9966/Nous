//! fixspec 修复票的端到端判据（评审 ①⑤：「1 与 5 要有端到端味道」）。
//!
//! - ① `whenBusy=queue` 忙时**排队**而不是并发起第二条轮次（真 router + 真 Session +
//!    可控 provider：持有 gate 期间第二条消息只排队，轮次结束后才答）；
//! - ⑤ 生产启动路径真的 `Scheduler::open` + Harness 宿主循环：崩溃留下的 `running`
//!    任务重启时被对账成 `pending` + `restarts`；睡着的 generation 在唤醒点被续跑
//!    （真起 `nous-app`，真 HTTP / 真库）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use pi_ai::provider::Provider;
use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::{Api, AssistantMessage, Model};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::{DocumentContent, StorageWrite};
use nous_server::{router, AppState};
use serde_json::{json, Value};
use tokio::sync::Mutex as TokioMutex;
use tower::ServiceExt;

// ── ① whenBusy 排队（进程内 router + 可控 provider） ─────────────────────────────

/// 第一条流持 gate（测试不放行就不结束）；第二条只能在第一条**结束后**才开始。
/// 统计并发流数与「第二条是否抢跑」。
struct GateProvider {
    inner: Arc<dyn Provider>,
    release: Arc<tokio::sync::Notify>,
    streams: AtomicUsize,
    concurrent: AtomicUsize,
    max_concurrent: AtomicUsize,
    /// 第一条流结束没（第二条 stream_simple 必须等它）。
    first_done: Mutex<bool>,
    /// 第二条流在第一条结束前就开始了 = 并发双驱（fixspec ① 判据）。
    raced: AtomicUsize,
}

#[async_trait]
impl Provider for GateProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn models(&self) -> &[Model] {
        self.inner.models()
    }

    async fn stream_simple(
        &self,
        model: &Model,
        context: &pi_ai::Context,
        options: &pi_ai::SimpleStreamOptions,
    ) -> pi_ai::AssistantMessageEventStream {
        let concurrent = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent.fetch_max(concurrent, Ordering::SeqCst);
        self.streams.fetch_add(1, Ordering::SeqCst);
        let first = !*self.first_done.lock().expect("first_done poisoned");
        if first {
            // 持有 gate：第二条消息打进来时这一条还在飞 = 会话 busy。
            self.release.notified().await;
        } else if !*self.first_done.lock().expect("first_done poisoned") {
            // 第二条在第一条结束前就开始了 —— 并发双驱，记下来让断言红。
            self.raced.fetch_add(1, Ordering::SeqCst);
        }
        let stream = self.inner.stream_simple(model, context, options).await;
        if first {
            *self.first_done.lock().expect("first_done poisoned") = true;
        }
        self.concurrent.fetch_sub(1, Ordering::SeqCst);
        stream
    }
}

fn gate_provider(release: Arc<tokio::sync::Notify>) -> Arc<GateProvider> {
    let inner: Arc<dyn Provider> = FauxProvider::new(FauxScript::new().with_text("reply"));
    Arc::new(GateProvider {
        inner,
        release,
        streams: AtomicUsize::new(0),
        concurrent: AtomicUsize::new(0),
        max_concurrent: AtomicUsize::new(0),
        first_done: Mutex::new(false),
        raced: AtomicUsize::new(0),
    })
}

impl GateProvider {
    fn raced(&self) -> usize {
        self.raced.load(Ordering::SeqCst)
    }

    fn max_concurrent(&self) -> usize {
        self.max_concurrent.load(Ordering::SeqCst)
    }
}

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-fixspec-inproc-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(serde_json::to_vec(&value).unwrap()),
            None => Body::empty(),
        })
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn fixture(tag: &str, provider: Arc<dyn Provider>) -> (Router, i64, PathBuf) {
    let db = temp_db(tag);
    let session = Arc::new(Session::open(&db).unwrap());
    let tools: Arc<BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>>> = Arc::new(BTreeMap::new());
    let runtime = nous_server::runtime::assemble_with_provider(provider, tools, session.clone());
    let state = AppState::durable(&db)
        .unwrap()
        .with_models(nous_server::runtime::faux_catalog())
        .with_runtime(Arc::new(runtime));
    let app = router(state);
    let (status, created) = call(
        &app,
        "POST",
        "/v1/sessions",
        Some(json!({"name": "", "skills": [], "template": null})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    (app, created["id"].as_i64().unwrap(), db)
}

/// ①：忙时第二条消息**排队**（不起第二条轮次），轮次结束后才答。
#[tokio::test]
async fn fixspec_when_busy_queue_answers_after_the_turn_not_concurrently() {
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = gate_provider(release.clone());
    let (app, id, db) = fixture("when-busy", gate.clone()).await;

    let (status, first) = call(
        &app,
        "POST",
        &format!("/v1/sessions/{id}/messages"),
        Some(json!({"content": "first"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");

    // 等第一条真的在飞（pi.live.run 出现 = busy，由它定义）——只看 user entry 不够：
    // run 是起轮后的 prepare 提交才写的。
    let mut busy = false;
    for _ in 0..200 {
        let storage = pi_durable::Storage::open_read_only(&db).unwrap();
        let address = json!({
            "kind": "pi.live",
            "scope": { "kind": "conversation", "conversationId": id },
        });
        let found = storage
            .find_document(&address, pi_durable::storage::documents::DocumentPoint::Current)
            .unwrap();
        if let Some(record) = found {
            let doc = storage
                .materialize(
                    record["id"].as_i64().unwrap(),
                    pi_durable::storage::documents::DocumentPoint::Current,
                )
                .unwrap()
                .unwrap();
            if doc.value.get("run").is_some_and(|run| !run.is_null()) {
                busy = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(busy, "第一条的 run 落库后才算忙（pi.live.run 定义 busy）");

    // busy 期间第二条（默认 whenBusy=queue）：排队 —— **不落 entry**（还没进转录）。
    let (status, second) = call(
        &app,
        "POST",
        &format!("/v1/sessions/{id}/messages"),
        Some(json!({"content": "second"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{second}");
    let (_, entries) = call(
        &app,
        "GET",
        &format!("/v1/sessions/{id}/entries?limit=100"),
        None,
    )
    .await;
    let user_entries: Vec<&Value> = entries["items"]
        .as_array()
        .expect("items 是数组")
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.user"))
        .collect();
    assert_eq!(
        user_entries.len(),
        1,
        "忙时第二条只排队，user entry 尚未落地（fixspec ①：不是并发起第二条轮次）"
    );
    // 放行第一条 → 轮次结束 → final 边界放置第二条 → 第二条也答。
    release.notify_waiters();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (_, entries) = call(
            &app,
            "GET",
            &format!("/v1/sessions/{id}/entries?limit=100"),
            None,
        )
        .await;
        let assistants = entries["items"]
            .as_array()
            .expect("items 是数组")
            .iter()
            .filter(|entry| entry["kind"] == json!("pi.assistant"))
            .count();
        let users = entries["items"]
            .as_array()
            .expect("items 是数组")
            .iter()
            .filter(|entry| entry["kind"] == json!("pi.user"))
            .count();
        if assistants == 2 && users == 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "两条都答完才算过：assistants={assistants} users={users}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // ① 的核心断言：第二条轮次**没有**与第一条并发驱动同一份 pi.generation。
    assert_eq!(
        gate.raced(),
        0,
        "第二条流在第一条结束前就开始了 = 并发双驱（fixspec ①）"
    );
    assert_eq!(
        gate.max_concurrent(),
        1,
        "任何时刻只有一条流在飞（串行，不是并发第二条 generation）"
    );
}

// ── ⑤ 宿主循环（真起 nous-app） ─────────────────────────────────────────────────

struct Server {
    child: Child,
    addr: String,
    db: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nous-app"))
}

impl Server {
    fn start(tag: &str, db: &Path) -> Self {
        let dir = db.parent().expect("库在目录里");
        let out = dir.join("stdout.log");
        let err = dir.join("stderr.log");
        let mut cmd = Command::new(bin());
        cmd.current_dir(dir)
            .env("HOME", dir)
            .env("NOUS_TOKEN_FILE", dir.join("no-token"))
            .env("NOUS_LISTEN", "127.0.0.1:0")
            .env("NOUS_DB", db)
            .env("NOUS_PROVIDER", "faux")
            .stdout(Stdio::from(std::fs::File::create(&out).unwrap()))
            .stderr(Stdio::from(std::fs::File::create(&err).unwrap()));
        let child = cmd.spawn().expect("nous-app 起得来");
        let deadline = Instant::now() + Duration::from_secs(10);
        let addr = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            if let Some(line) = text
                .lines()
                .find_map(|line| line.strip_prefix("listening on "))
            {
                break line.trim().to_string();
            }
            assert!(
                Instant::now() < deadline,
                "启动超时：stderr={}",
                std::fs::read_to_string(&err).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        Self { child, addr, db: db.to_path_buf() }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

fn curl(args: &[&str]) -> String {
    let output = Command::new("curl")
        .args(["-sS", "--max-time", "5"])
        .args(args)
        .output()
        .expect("curl 可用");
    assert!(output.status.success(), "curl 失败：{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("HTTP 响应是 UTF-8")
}

/// ⑤-1：启动时 `Scheduler::open` 把崩溃留下的 `running` 对账成 `pending` + `restarts`。
#[tokio::test]
async fn fixspec_host_loop_reconciles_running_tasks_on_start() {
    let dir = std::env::temp_dir().join(format!(
        "nous-fixspec-reconcile-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("nous.db");

    // 崩在半路：一条 running 的扩展任务（进程重启后没有它的定义）。
    let session = Session::open(&db).unwrap();
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Task(json!({
                    "id": 900,
                    "conversationId": 1,
                    "kind": "pi.extension.demo",
                    "version": 1,
                    "input": {},
                    "background": false,
                    "abortRequested": false,
                    "state": { "status": "running" },
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    drop(session);

    let server = Server::start("reconcile", &db);
    // 给宿主循环一拍的时间（它对账在 open() 里，同步完成 —— 这里只是保险）。
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(server);

    let storage = pi_durable::Storage::open_read_only(&db).unwrap();
    let task = storage
        .task(900)
        .unwrap()
        .expect("任务还在");
    assert_eq!(
        task["status"], json!("pending"),
        "启动对账：running → pending（§5.4 Restarts）"
    );
    assert_eq!(task["restarts"], json!(1), "崩溃记了一次重启");
}

/// ⑤-2：睡着的 generation 在唤醒点被宿主循环续跑（kill -9 落在退避睡眠里 → 重启续跑）。
#[tokio::test]
async fn fixspec_host_loop_resumes_a_sleeping_generation_after_restart() {
    let dir = std::env::temp_dir().join(format!(
        "nous-fixspec-sleep-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("nous.db");

    let session = Session::open(&db).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": 1,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hi", "timestamp": now }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": 1,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
                StorageWrite::DocumentCreate {
                    id: 300,
                    record: pi_durable::harness::generation::live_record(300, 1),
                    content: DocumentContent::Base {
                        version: 0,
                        value: json!({
                            "run": { "taskId": 900, "inputs": [200], "turns": 0 },
                            "generation": {
                                "attempt": 1,
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": "半截回答" }],
                                    "stopReason": "stop",
                                },
                    },
                        }),
                    },
                },
                StorageWrite::Task(json!({
                    "id": 900,
                    "conversationId": 1,
                    "kind": "pi.generation",
                    "version": 3,
                    "input": {
                        "conversation": 1,
                        "live": 300,
                        "inputs": [],
                        "submission": 200,
                        "entry_id": 0,
                        "model": { "provider": "faux", "modelId": "echo" },
                        "attempt": 1,
                        "prefill": {
                            "role": "assistant",
                            "content": [{ "type": "text", "text": "半截回答" }],
                            "stopReason": "stop",
                        },
                    },
                    "background": false,
                    "abortRequested": false,
                    "state": {
                        "status": "sleeping",
                        "checkpoint": {
                            "phase": "retry",
                            "attempt": 1,
                            "until": now + 500,
                        },
                    },
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    drop(session);

    let server = Server::start("sleep", &db);
    // 退避点（now+500ms）过后，宿主循环应把这条 generation 交给 driver 续跑。
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let storage = pi_durable::Storage::open_read_only(&db).unwrap();
        let has_answer = storage
            .scan_entries(
                &pi_durable::EntryQuery {
                    conversation_id: 1,
                    min_entry_id: None,
                    max_entry_id: None,
                    order: Some(pi_durable::ScanOrder::Ascending),
                },
                100,
                None,
            )
            .unwrap()
            .unwrap()
            .items
            .iter()
            .any(|entry| entry["kind"] == json!("pi.assistant"));
        if has_answer {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "宿主循环没在唤醒点续跑这条睡着的 generation"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(server);
}
