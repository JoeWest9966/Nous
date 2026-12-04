//! 票 #160（B 部分）判据：**真 provider deferred polling 与请求链**。
//!
//! 载体与 `a160_pi_tool_tasks.rs` 同一条：真 `HarnessTurnDriver` + 真 provider（faux 的
//! deferred long-poll 面）+ 真 SQLite。#159① 的 `build_provider_request` / `stream_body`
//! 适配也在这里验收（替换 body 必须真到 provider）。
//!
//! 红的起点：`ProviderBackend::fetch_deferred` 未接线时，第一个场景（deferred → poll →
//! 答案）会在轮询相位拿到传输层错误，重试耗尽后以 `model_error` 收场 —— 断言「完成 +
//! 答案 entry」直接红。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_ai::providers::faux::{
    faux_assistant_message, DeferredPoll, FauxProvider, FauxScript, FauxStep,
};
use pi_ai::types::{DeferredHandle, StopReason};
use pi_ai::{Context, Message, Model};
use pi_durable::actor::Actor;
use pi_durable::session::commands::{SubmitRequest, submit_message};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation_hooks::{GenerationHook, GenerationHookRegistry, HookName};
use pi_durable::tasks::hooks::{HookApi, HookError};
use pi_durable::{Id, ScanOrder, Storage, StorageWrite, SubmissionQuery, TaskQuery};
use nous_sessions::turn::{HarnessTurnDriver, TurnDriver, TurnOutcome, TurnRequest, TurnRuntime};
use serde_json::{json, Value};

// ── 夹具 ──────────────────────────────────────────────────────────────────

/// 手推的表：判据自己决定「睡到什么时候算到点」，不真睡。`wait_until` 立即返回
/// （生产时钟的纪律不变：这里只是判据注入的另一块表）。
#[derive(Debug, Default)]
struct ManualClock(Mutex<u64>);

impl ManualClock {
    fn new(start: u64) -> Arc<Self> {
        Arc::new(Self(Mutex::new(start)))
    }
    fn advance(&self, ms: u64) {
        *self.0.lock().unwrap() += ms;
    }
}

#[async_trait]
impl pi_durable::harness::clock::Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        *self.0.lock().unwrap()
    }
    async fn wait_until(&self, _at_ms: u64) {}
}

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-b160-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn read_tool() -> BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>> {
    let env = Arc::new(nous_tools::OsExecutionEnv::with_cwd(std::env::temp_dir()));
    let ctx = nous_tools::ExecutionToolContext::new(
        env.clone(),
        Some(env.clone() as Arc<dyn nous_tools::file_mutation_queue::MutatingEnv>),
    );
    let mut tools = BTreeMap::new();
    tools.insert("read".to_string(), nous_tools::create_read_tool(&ctx, None));
    tools
}

async fn open_session(tag: &str) -> (Arc<Session>, PathBuf, Id, Id) {
    let path = temp_db(tag);
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submitted = submit_message(
        &session,
        SubmitRequest {
            conversation: 1,
            content: json!("defer me"),
            request_id: Some(format!("b160-{tag}")),
        },
        &Actor::system("nous-app"),
        1_700_000_000_000,
    )
    .await
    .unwrap();
    (
        session,
        path,
        submitted.submission_id,
        submitted.live_id,
    )
}

/// 一条「provider 把这次请求延后了」的脚本步：`stopReason: deferred` + handle。
fn deferred_step(poll_after_ms: i64, id: &str) -> FauxStep {
    let mut message = faux_assistant_message("", StopReason::Deferred);
    message.deferred = Some(deferred_handle(poll_after_ms, id));
    FauxStep::Message(message)
}

fn deferred_handle(poll_after_ms: i64, id: &str) -> DeferredHandle {
    DeferredHandle {
        provider: "faux".to_string(),
        model_id: "faux-1".to_string(),
        api: "faux".to_string(),
        id: id.to_string(),
        expires_at: None,
        poll_after_ms: Some(poll_after_ms),
        data: None,
    }
}

fn error_step(message: &str) -> FauxStep {
    let mut step = faux_assistant_message(message, StopReason::Error);
    step.error_message = Some(message.to_string());
    FauxStep::Message(step)
}

fn driver(
    session: Arc<Session>,
    provider: Arc<FauxProvider>,
    clock: Arc<ManualClock>,
    tools: BTreeMap<String, Arc<dyn pi_ai::tool::AgentTool>>,
    hooks: Option<Arc<dyn GenerationHookRegistry>>,
) -> HarnessTurnDriver {
    let runtime = TurnRuntime {
        providers: provider,
        tools: Arc::new(nous_sessions::turn::ToolSet::from(tools)),
        clock,
        generation_hooks: hooks,
    };
    HarnessTurnDriver::new(session, runtime)
}

fn faux_model() -> Model {
    FauxProvider::new(FauxScript::new()).default_model().clone()
}

fn turn_request(live: Id, submission: Id) -> TurnRequest {
    TurnRequest {
        conversation: 1,
        submission,
        entry_id: 210,
        live,
        model: faux_model(),
        context: Context::new(Vec::new()),
        attempt: 1,
        prefill: None,
    }
}

/// 驱到终态：parked（睡在 retry / deferred）就推表再来一轮，最多 8 拍。
async fn drive_to_end(
    driver: &HarnessTurnDriver,
    clock: &ManualClock,
    live: Id,
    submission: Id,
) -> Result<TurnOutcome, String> {
    for _ in 0..8 {
        match driver.run(turn_request(live, submission)).await {
            Ok(outcome) if outcome.parked => clock.advance(60_000),
            other => return other,
        }
    }
    Err("drive loop ran out without a terminal outcome".to_string())
}

fn scan_tasks(storage: &Storage, kind: &str) -> Vec<Value> {
    storage
        .scan_tasks(
            &TaskQuery {
                conversation_id: Some(1),
                kind: Some(kind.to_string()),
                order: Some(ScanOrder::Ascending),
                ..Default::default()
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items
}

fn submissions(storage: &Storage) -> Vec<Value> {
    storage
        .scan_submissions(
            &SubmissionQuery {
                conversation_id: Some(1),
                status: None,
                order: Some(ScanOrder::Ascending),
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items
}

fn scan_entries(storage: &Storage) -> Vec<Value> {
    storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 1,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items
}

/// 落库的 `pi.live` 当前值（generation 的 deferred / retry / sleeping 都从这里读）。
async fn live_value(session: &Session, live: Id) -> Value {
    session
        .snapshot(live)
        .await
        .unwrap()
        .expect("pi.live 在")
        .value
}

fn answer_text(outcome: &TurnOutcome) -> String {
    outcome
        .assistant
        .content
        .iter()
        .filter_map(|block| match block {
            pi_ai::types::Content::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn stored_answer_text(entries: &[Value]) -> String {
    entries
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .flat_map(|entry| entry["model"].as_array().cloned().unwrap_or_default())
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == json!("text"))
        .map(|block| block["text"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn calls(provider: &FauxProvider) -> usize {
    provider.state().call_count.load(Ordering::Relaxed)
}

// ── 判据 1：deferred → poll → 答案（改前红：fetch_deferred 未接线） ────────

#[tokio::test]
async fn b160_deferred_poll_success_completes_the_run() {
    let (session, path, submission, live) = open_session("poll-success").await;
    let script = FauxScript::new();
    script.set_responses(vec![deferred_step(1, "dh-1")]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv = driver(session.clone(), provider.clone(), clock.clone(), BTreeMap::new(), None);

    let first = drv.run(turn_request(live, submission)).await.unwrap();
    assert!(first.parked, "第一轮必须睡在 deferred 上（pollAt 在未来）");

    // 睡在 deferred 上：handle 已落任务 checkpoint，`pi.live` 说得出 pollAt（#159 第 3 条）。
    let parked_live = live_value(&session, live).await;
    let poll_at = parked_live
        .pointer("/generation/deferred/pollAt")
        .and_then(Value::as_u64)
        .expect("pi.live.generation.deferred.pollAt 在");
    assert!(poll_at > 0);
    let parked_task = scan_tasks(&Storage::open_read_only(&path).unwrap(), "pi.generation")
        .into_iter()
        .find(|task| task["state"]["status"] == json!("sleeping"))
        .expect("deferred 期间任务睡在任务记录里");
    assert!(
        parked_task["state"]["checkpoint"]["handle"].is_object(),
        "deferred handle 落了任务记录：{parked_task:?}"
    );

    // 到点：轮询拿到答案，run 完成。
    provider.push_deferred_poll(DeferredPoll::Message(faux_assistant_message(
        "the deferred answer",
        StopReason::Stop,
    )));
    clock.advance(60_000);
    let outcome = drv
        .run(turn_request(live, submission))
        .await
        .expect("poll 之后 run 完成");
    assert!(!outcome.parked);
    assert_eq!(answer_text(&outcome), "the deferred answer");
    // 轮询期间不重发请求：provider 只见过一次 stream_simple。
    assert_eq!(calls(&provider), 1);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    assert_eq!(
        submissions(&storage)[0]["status"],
        json!("done"),
        "submission 结算成 done"
    );
    assert!(
        stored_answer_text(&scan_entries(&storage)).contains("the deferred answer"),
        "答案 entry 落库"
    );
}

// ── 判据 2：still deferred → 再睡 → 到点成功 ─────────────────────────────

#[tokio::test]
async fn b160_still_deferred_polls_again_then_answers() {
    let (session, _path, submission, live) = open_session("still-deferred").await;
    let script = FauxScript::new();
    script.set_responses(vec![deferred_step(1, "dh-a")]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv = driver(session.clone(), provider.clone(), clock.clone(), BTreeMap::new(), None);

    let first = drv.run(turn_request(live, submission)).await.unwrap();
    assert!(first.parked);

    // 第一次轮询：还延后（新 handle）→ 再睡。
    provider.push_deferred_poll(DeferredPoll::StillDeferred(deferred_handle(1, "dh-b")));
    clock.advance(60_000);
    let second = drv.run(turn_request(live, submission)).await.unwrap();
    assert!(second.parked, "still deferred → 再睡一轮");
    let after_first_poll = live_value(&session, live).await;
    assert!(
        after_first_poll
            .pointer("/generation/deferred/pollAt")
            .and_then(Value::as_u64)
            .is_some(),
        "第二次睡眠仍带 pollAt"
    );

    // 第二次轮询：答案。
    provider.push_deferred_poll(DeferredPoll::Message(faux_assistant_message(
        "after two polls",
        StopReason::Stop,
    )));
    clock.advance(60_000);
    let outcome = drv
        .run(turn_request(live, submission))
        .await
        .expect("第二次轮询后完成");
    assert_eq!(answer_text(&outcome), "after two polls");
    assert_eq!(provider.pending_deferred_polls(), 0);
    assert_eq!(calls(&provider), 1, "两次轮询都不重发请求");
}

// ── 判据 3：retry 后成功（request 相位的瞬态错误分类） ────────────────────

#[tokio::test]
async fn b160_retryable_request_error_retries_then_answers() {
    let (session, path, submission, live) = open_session("retry-success").await;
    let script = FauxScript::new();
    script.set_responses(vec![
        error_step("provider is overloaded, try again"),
        FauxStep::text("recovered answer"),
    ]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv = driver(session.clone(), provider.clone(), clock.clone(), BTreeMap::new(), None);

    let first = drv.run(turn_request(live, submission)).await.unwrap();
    assert!(
        first.parked,
        "可重试错误先睡退避（改前：没有 retryable 分类，直接 model_error —— 这条红）"
    );
    // 失败尝试留在 `pi.live.generation.retry`（睡在哪、为什么，#159 第 3 条）。
    let parked_live = live_value(&session, live).await;
    let retry_error = parked_live
        .pointer("/generation/retry/error")
        .and_then(Value::as_str)
        .expect("可重试错误要在 pi.live 里留下退避与原因");
    assert!(retry_error.contains("overloaded"), "错误文本落了：{retry_error}");

    clock.advance(60_000);
    let outcome = drv
        .run(turn_request(live, submission))
        .await
        .expect("重试后完成");
    assert_eq!(answer_text(&outcome), "recovered answer");

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    assert_eq!(submissions(&storage)[0]["status"], json!("done"));
    assert_eq!(calls(&provider), 2);
    assert!(
        stored_answer_text(&scan_entries(&storage)).contains("recovered answer"),
        "重试后的答案 entry 落库"
    );
}

// ── 判据 4：重试耗尽（不无限轮询） ────────────────────────────────────────

#[tokio::test]
async fn b160_retry_exhaustion_settles_model_error() {
    let (session, path, submission, live) = open_session("retry-exhaust").await;
    let script = FauxScript::new();
    script.set_responses(vec![
        error_step("overloaded"),
        error_step("overloaded"),
        error_step("overloaded"),
        error_step("overloaded"),
    ]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv = driver(session.clone(), provider.clone(), clock.clone(), BTreeMap::new(), None);

    let error = drive_to_end(&drv, &clock, live, submission)
        .await
        .expect_err("重试耗尽必须失败，不无限轮询");
    assert!(error.contains("overloaded"), "错误信息带最后一条：{error}");
    // attempt 上限：默认 maxRetries=3 → 一共 4 次请求（1 + 3 重试），不是 5、不是 ∞。
    assert_eq!(calls(&provider), 4);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    assert_eq!(
        submissions(&storage)[0]["status"],
        json!("unanswered"),
        "耗尽后 submission 以 unanswered 收敛"
    );
}

// ── 判据 5：turn_limit（到限那轮工具照跑，run 以 turn_limit 结算） ─────────

#[tokio::test]
async fn b160_turn_limit_settles_unanswered_after_running_tools() {
    let (session, path, submission, live) = open_session("turn-limit").await;
    let fixture = PathBuf::from(format!("{}.txt", temp_db("fixture").display()));
    std::fs::write(&fixture, "b160 turn limit\n").unwrap();
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::tool_call("read", json!({ "path": fixture.to_string_lossy() })),
        FauxStep::text("never reached"),
    ]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv =
        driver(session.clone(), provider, clock.clone(), read_tool(), None).with_max_turns(Some(1));

    let error = drive_to_end(&drv, &clock, live, submission)
        .await
        .expect_err("maxTurns 到限必须结束 run");
    assert!(
        error.contains("maxTurns"),
        "错误信息点名 turn_limit：{error}"
    );

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let entries = scan_entries(&storage);
    assert!(
        entries.iter().any(|entry| entry["kind"] == json!("pi.tool-result")),
        "到限那轮工具照跑（spec §8.5）"
    );
    assert_eq!(submissions(&storage)[0]["status"], json!("unanswered"));
}

// ── 判据 6：deferred 中途 kill -9（同一 storage 重开续跑，不重发副作用） ────

#[tokio::test]
async fn b160_kill9_during_deferred_resumes_from_checkpoint() {
    let (session, path, submission, live) = open_session("kill9").await;
    let script = FauxScript::new();
    script.set_responses(vec![deferred_step(1, "dh-k9")]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv = driver(session.clone(), provider.clone(), clock, BTreeMap::new(), None);
    let first = drv.run(turn_request(live, submission)).await.unwrap();
    assert!(first.parked, "宿主死前睡在 deferred 上");

    // kill -9：进程（会话句柄 / 驱动器）整个没了，只剩盘上的库。
    drop(drv);
    drop(session);

    // 重开：新进程、同一 storage；provider 是同一个实例（请求侧作用可观测 ——
    // 它的脚本队列已空，重发请求只会拿到 "No more faux responses queued"）。
    let session = Arc::new(Session::open(&path).unwrap());
    let clock = ManualClock::new(2_000_000);
    let drv = driver(session.clone(), provider.clone(), clock.clone(), BTreeMap::new(), None);

    provider.push_deferred_poll(DeferredPoll::Message(faux_assistant_message(
        "resumed after kill -9",
        StopReason::Stop,
    )));
    let outcome = drv
        .run(turn_request(live, submission))
        .await
        .expect("重开后从 deferred checkpoint 续跑（不重发请求）");
    assert!(!outcome.parked);
    assert_eq!(answer_text(&outcome), "resumed after kill -9");

    // 已提交的副作用不重复：请求只发过一次（重发 = call_count 变 2 / 或空队列报错）。
    assert_eq!(calls(&provider), 1);

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    assert_eq!(submissions(&storage)[0]["status"], json!("done"));
    let texts = stored_answer_text(&scan_entries(&storage));
    assert_eq!(
        texts.matches("resumed after kill -9").count(),
        1,
        "答案 entry 只落一条：{texts:?}"
    );
}

// ── 判据 7：poll 期间 abort（轮询停、按 abort 语义收敛） ──────────────────

#[tokio::test]
async fn b160_abort_during_deferred_poll_stops_polling() {
    let (session, path, submission, live) = open_session("abort-poll").await;
    let script = FauxScript::new();
    script.set_responses(vec![deferred_step(60_000, "dh-abort")]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv = driver(session.clone(), provider.clone(), clock, BTreeMap::new(), None);
    let first = drv.run(turn_request(live, submission)).await.unwrap();
    assert!(first.parked);

    // 轮询还排着队（没被消费）：abort 之后它必须原样留着 —— 轮询停了。
    provider.push_deferred_poll(DeferredPoll::Message(faux_assistant_message(
        "must not be fetched",
        StopReason::Stop,
    )));

    pi_durable::session::commands::abort(&session, 1).await.unwrap();

    let result = drv.run(turn_request(live, submission)).await;
    assert!(result.is_err(), "aborted 轮不走正常提交路径：{result:?}");

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    let record = scan_tasks(&storage, "pi.generation")
        .into_iter()
        .find(|task| task["state"]["status"] == json!("terminal"))
        .expect("generation 以终态收敛");
    assert_eq!(record["state"]["outcome"]["status"], json!("aborted"));
    let submission = &submissions(&storage)[0];
    assert_eq!(submission["status"], json!("unanswered"));
    assert_eq!(submission["reason"], json!("aborted"), "abort 语义收敛（reason=aborted）");
    assert_eq!(
        provider.pending_deferred_polls(),
        1,
        "abort 之后 deferred 轮询必须停（排队的 poll 没被消费）"
    );
    assert_eq!(calls(&provider), 1, "abort 不重发请求");
    assert!(
        !stored_answer_text(&scan_entries(&storage)).contains("must not be fetched"),
        "被取消的延后响应不落库"
    );
}

// ── 判据 8：beforeProviderRequest 替换的 body 真到 provider（#159① 验收） ──

struct ReplacingHook;

#[async_trait]
impl GenerationHook for ReplacingHook {
    fn name(&self) -> &str {
        "b160-replacing"
    }
    fn declares(&self, hook: HookName) -> bool {
        hook == HookName::BeforeProviderRequest
    }
    async fn before_provider_request(
        &self,
        request: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Value>, HookError> {
        Ok(Some(json!({
            "model": request.get("model").cloned().unwrap_or(Value::Null),
            "messages": [
                { "role": "user", "content": "hook-replaced body", "timestamp": 0 }
            ]
        })))
    }
}

struct SingleHook(Arc<dyn GenerationHook>);

impl GenerationHookRegistry for SingleHook {
    fn hooks_for(&self, _conversation_id: Id) -> Vec<Arc<dyn GenerationHook>> {
        vec![self.0.clone()]
    }
}

#[tokio::test]
async fn b160_before_provider_request_body_reaches_provider() {
    let (session, path, submission, live) = open_session("hook-body").await;
    let script = FauxScript::new();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    script.set_responses(vec![FauxStep::factory(move |ctx| {
        let texts = ctx
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::User(user) => user.content.as_text().map(str::to_string),
                _ => None,
            })
            .collect::<Vec<_>>();
        *captured.lock().unwrap() = texts;
        faux_assistant_message("hooked answer", StopReason::Stop)
    })]);
    let provider = FauxProvider::new(script);
    let clock = ManualClock::new(1_000_000);
    let drv = driver(
        session.clone(),
        provider,
        clock,
        BTreeMap::new(),
        Some(Arc::new(SingleHook(Arc::new(ReplacingHook)))),
    );

    let outcome = drv
        .run(turn_request(live, submission))
        .await
        .expect("hook 替换 body 后正常回答");
    assert_eq!(answer_text(&outcome), "hooked answer");

    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|text| text.contains("hook-replaced body")),
        "替换后的 body 必须真进 provider 请求：{seen:?}"
    );
    assert!(
        !seen.iter().any(|text| text.contains("defer me")),
        "原始消息不该再出现（body 是替换，不是追加）：{seen:?}"
    );

    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();
    assert_eq!(submissions(&storage)[0]["status"], json!("done"));
}
