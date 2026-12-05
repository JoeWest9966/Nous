//! 票 #147（C4）的判据：其余七种 generation hook。
//!
//! 上游示例（`26-plan-mode` … `46-after-tools-terminate`）在本仓的对应形状逐个跑：每条判据都
//! 走**真的** `pi.generation` TaskSpec + A2 调度器的 `run_task_now`，hook 走宿主侧注册表
//! （[`pi_durable::tasks::GenerationHookRegistry`]，与 C3 的 `ToolHookRegistry` 同一条接缝）。
//!
//! 崩溃用「同一 storage 上丢掉内存态再开 / 重放同一个 checkpoint」模拟（协议 §3）；时间一律走
//! [`ManualClock`]；provider 用假 backend。判据名带 `c4_` 前缀。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::harness::generation::RetryPolicy;
use pi_durable::session::tasks::NewTask;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::defs::{FnAbort, FnPhase, HandlerFut, PhaseHandler};
use pi_durable::tasks::generation::{
    self, GenerationBackend, GenerationInput, ToolExecution,
};
use pi_durable::tasks::generation_hooks::{
    hook_task, GenerationHook, GenerationHookRegistry, HookName, HookTask,
    StaticGenerationHooks, YieldAnswer,
};
use pi_durable::tasks::hooks::{HookApi, HookError};
use pi_durable::tasks::{
    EntryDraft, InvocationMode, NextState, Scheduler, TaskDefinition, TaskRuntime, TaskSpec,
    TaskStatus,
};
use pi_durable::types::{SubmissionDraft, TaskRecord, WhenBusy};
use pi_durable::StorageWrite;
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-c4-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

// ── 假 backend ────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum Step {
    Text(String),
    Tools(Vec<(String, Value)>),
}

struct FakeBackend {
    streams: AtomicU64,
    tools: AtomicU64,
    script: Mutex<VecDeque<Step>>,
    max_turns: Option<u64>,
    /// 每次请求真正发出去的 messages（`beforeRequest` 之后的）。
    requests: Mutex<Vec<Vec<Value>>>,
    /// 每次请求真正发出去的 provider body（`beforeProviderRequest` 之后的）。
    bodies: Mutex<Vec<Value>>,
}

impl FakeBackend {
    fn new(script: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            streams: AtomicU64::new(0),
            tools: AtomicU64::new(0),
            script: Mutex::new(script.into_iter().collect()),
            max_turns: None,
            requests: Mutex::new(Vec::new()),
            bodies: Mutex::new(Vec::new()),
        })
    }

    fn with_max_turns(self: &Arc<Self>, max: u64) -> Arc<Self> {
        Arc::new(Self {
            streams: AtomicU64::new(0),
            tools: AtomicU64::new(0),
            script: Mutex::new(self.script.lock().unwrap().clone()),
            max_turns: Some(max),
            requests: Mutex::new(Vec::new()),
            bodies: Mutex::new(Vec::new()),
        })
    }

    fn stream_count(&self) -> u64 {
        self.streams.load(Ordering::SeqCst)
    }

    fn tool_count(&self) -> u64 {
        self.tools.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<Vec<Value>> {
        self.requests.lock().unwrap().clone()
    }

    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }

    fn next(&self) -> Step {
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Step::Text("default answer".to_string()))
    }
}

fn tool_message(calls: &[(String, Value)]) -> Value {
    let content: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            json!({
                "type": "toolCall",
                "id": format!("call-{index}"),
                "name": name,
                "arguments": arguments,
            })
        })
        .collect();
    json!({
        "role": "assistant",
        "content": content,
        "stopReason": "toolUse",
    })
}

#[async_trait]
impl GenerationBackend for FakeBackend {
    fn resolve_model(&self, _model: &Value) -> Option<Value> {
        Some(json!({ "provider": "fake", "modelId": "m" }))
    }

    async fn stream(
        &self,
        _model: &Value,
        messages: Vec<Value>,
        _prefill: Option<String>,
    ) -> Result<Value, String> {
        self.streams.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(messages);
        Ok(match self.next() {
            Step::Text(text) => json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": text }],
                "stopReason": "stop",
            }),
            Step::Tools(calls) => tool_message(&calls),
        })
    }

    async fn fetch_deferred(&self, _model: &Value, _handle: Value) -> Result<Value, String> {
        Ok(json!({
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": "no deferred response in this test",
        }))
    }

    async fn execute_tool(&self, name: &str, arguments: Value) -> ToolExecution {
        self.tools.fetch_add(1, Ordering::SeqCst);
        ToolExecution::text(format!("ran {name} {}", arguments))
    }

    fn max_turns(&self) -> Option<u64> {
        self.max_turns
    }

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::default()
    }

    fn build_provider_request(&self, model: &Value, messages: &[Value]) -> Value {
        json!({ "model": model, "messages": messages, "provider": { "temperature": 1.0 } })
    }

    async fn stream_body(
        &self,
        model: &Value,
        body: Value,
        prefill: Option<String>,
    ) -> Result<Value, String> {
        self.bodies.lock().unwrap().push(body.clone());
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.stream(model, messages, prefill).await
    }
}

// ── 可编排的 hook ─────────────────────────────────────────────────────

#[derive(Default)]
struct HookState {
    before_request: Vec<Option<Vec<Value>>>,
    before_provider: Vec<Option<Value>>,
    on_yield: Vec<Option<YieldAnswer>>,
    after_tools: Vec<Option<Vec<HookTask>>>,
    after_run: Vec<Option<Vec<HookTask>>>,
    /// `afterResponse` 看见的每条终态消息。
    observed: Vec<Value>,
    /// 被问过的 hook 名（按顺序）。
    asked: Vec<&'static str>,
    /// `afterRun` 里按 entry id 区间读到的 `kind` 列表（example 32 的判据）。
    ranges: Vec<Vec<String>>,
}

struct TestHook {
    name: &'static str,
    declares: Vec<HookName>,
    state: Mutex<HookState>,
    /// `afterRun` 用区间扫描「有没有 edit 的 toolResult」来决定请求任务（example 32）。
    scan_edits: bool,
    edit_task: Option<HookTask>,
}

impl TestHook {
    fn new(name: &'static str, declares: Vec<HookName>) -> Arc<Self> {
        Arc::new(Self {
            name,
            declares,
            state: Mutex::new(HookState::default()),
            scan_edits: false,
            edit_task: None,
        })
    }

    fn before_request(self: &Arc<Self>, answers: Vec<Option<Vec<Value>>>) -> Arc<Self> {
        self.state.lock().unwrap().before_request = answers;
        self.clone()
    }

    fn before_provider(self: &Arc<Self>, answers: Vec<Option<Value>>) -> Arc<Self> {
        self.state.lock().unwrap().before_provider = answers;
        self.clone()
    }

    fn on_yield(self: &Arc<Self>, answers: Vec<Option<YieldAnswer>>) -> Arc<Self> {
        self.state.lock().unwrap().on_yield = answers;
        self.clone()
    }

    fn after_run(self: &Arc<Self>, answers: Vec<Option<Vec<HookTask>>>) -> Arc<Self> {
        self.state.lock().unwrap().after_run = answers;
        self.clone()
    }

    fn scan_edits(self: &Arc<Self>, task: HookTask) -> Arc<Self> {
        Arc::new(Self {
            name: self.name,
            declares: self.declares.clone(),
            state: Mutex::new(std::mem::take(&mut *self.state.lock().unwrap())),
            scan_edits: true,
            edit_task: Some(task),
        })
    }

    fn observed(&self) -> Vec<Value> {
        self.state.lock().unwrap().observed.clone()
    }

    fn asked(&self) -> Vec<&'static str> {
        self.state.lock().unwrap().asked.clone()
    }

    fn ranges(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().ranges.clone()
    }

    /// 记下被问过，并取一条脚本答案。
    fn ask(&self, hook: &'static str) {
        let mut state = self.state.lock().unwrap();
        state.asked.push(hook);
    }
}

#[async_trait]
impl GenerationHook for TestHook {
    fn name(&self) -> &str {
        self.name
    }

    fn declares(&self, hook: HookName) -> bool {
        self.declares.contains(&hook)
    }

    async fn before_request(
        &self,
        _request: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Vec<Value>>, HookError> {
        self.ask("beforeRequest");
        let mut state = self.state.lock().unwrap();
        if state.before_request.is_empty() {
            Ok(None)
        } else {
            Ok(state.before_request.remove(0))
        }
    }

    async fn before_provider_request(
        &self,
        _request: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Value>, HookError> {
        self.ask("beforeProviderRequest");
        let mut state = self.state.lock().unwrap();
        if state.before_provider.is_empty() {
            Ok(None)
        } else {
            Ok(state.before_provider.remove(0))
        }
    }

    async fn after_response(
        &self,
        message: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<(), HookError> {
        self.ask("afterResponse");
        self.state.lock().unwrap().observed.push(message.clone());
        Ok(())
    }

    async fn on_yield(
        &self,
        _answer: &Value,
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<YieldAnswer>, HookError> {
        self.ask("onYield");
        let mut state = self.state.lock().unwrap();
        if state.on_yield.is_empty() {
            Ok(None)
        } else {
            Ok(state.on_yield.remove(0))
        }
    }

    async fn after_tools(
        &self,
        _assistant: i64,
        _results: &[i64],
        _snapshot: &Value,
        _api: &dyn HookApi,
    ) -> Result<Option<Vec<HookTask>>, HookError> {
        self.ask("afterTools");
        let mut state = self.state.lock().unwrap();
        if state.after_tools.is_empty() {
            Ok(None)
        } else {
            Ok(state.after_tools.remove(0))
        }
    }

    async fn after_run(
        &self,
        run: &Value,
        _snapshot: &Value,
        api: &dyn HookApi,
    ) -> Result<Option<Vec<HookTask>>, HookError> {
        self.ask("afterRun");
        if self.scan_edits {
            let first = run.get("first").and_then(Value::as_i64).unwrap_or(0);
            let last = run.get("last").and_then(Value::as_i64).unwrap_or(first);
            // 按 entry id 界的区间：压缩前后、重跑中读到的一样（`HookApi` 没有 `context()`）。
            let entries = api.entries(first, last, 1000).await.map_err(HookError::Ordinary)?;
            let kinds: Vec<String> = entries
                .iter()
                .map(|entry| {
                    entry
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                        .to_string()
                })
                .collect();
            self.state.lock().unwrap().ranges.push(kinds);
            let edited = entries.iter().any(|entry| {
                entry
                    .get("model")
                    .and_then(Value::as_array)
                    .and_then(|messages| messages.first())
                    .is_some_and(|message| {
                        message.get("role").and_then(Value::as_str) == Some("toolResult")
                            && message.get("toolName").and_then(Value::as_str) == Some("edit")
                    })
            });
            if edited {
                return Ok(Some(vec![self.edit_task.clone().expect("edit task")]));
            }
            return Ok(None);
        }
        let mut state = self.state.lock().unwrap();
        if state.after_run.is_empty() {
            Ok(None)
        } else {
            Ok(state.after_run.remove(0))
        }
    }
}

// ── 判据用的 hook 任务 ────────────────────────────────────────────────

/// 一个「看一眼 run.yield.answer 再决定」的评审任务（example 45）。
fn review_task(
    decisions: Arc<Mutex<VecDeque<Option<Value>>>>,
    seen: Arc<Mutex<Vec<String>>>,
    live: i64,
) -> Arc<TaskSpec> {
    let phase = Arc::new(FnPhase(move |_task: TaskRecord, rt: TaskRuntime| {
        let decisions = decisions.clone();
        let seen = seen.clone();
        Box::pin(async move {
            let live = rt
                .snapshot(live)
                .await
                .map_err(|error| error.to_string())?;
            let answer = live
                .as_ref()
                .and_then(|value| value.pointer("/run/yield/answer"))
                .and_then(Value::as_i64);
            let text = match answer {
                Some(answer) => {
                    let entry = rt
                        .entries(rt.conversation_id(), 1000)
                        .await
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .find(|entry| entry.get("id").and_then(Value::as_i64) == Some(answer));
                    entry
                        .and_then(|entry| {
                            entry
                                .get("model")
                                .and_then(Value::as_array)
                                .and_then(|messages| messages.first())
                                .and_then(|message| message.get("content"))
                                .and_then(Value::as_array)
                                .and_then(|blocks| blocks.first())
                                .and_then(|block| block.get("text"))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_default()
                }
                None => String::new(),
            };
            seen.lock().unwrap().push(text);
            let decision = decisions
                .lock()
                .unwrap()
                .pop_front()
                .flatten()
                .unwrap_or_else(|| json!({}));
            rt.commit_state(NextState::Terminal {
                outcome: json!({ "status": "completed", "result": decision }),
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    Arc::new(
        TaskSpec::new(
            "app.review",
            1,
            vec![("review".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, rt: TaskRuntime| {
                Box::pin(async move {
                    rt.commit_state(NextState::Terminal {
                        outcome: json!({ "status": "aborted" }),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                    Ok(())
                }) as HandlerFut
            })),
        )
        .with_initial(|_| Ok(json!({ "phase": "review" }))),
    )
}

/// 一个「记录一次运行、再按脚本结束」的任务（afterRun / afterTools 用）。
///
/// 相位里读到的东西记进 `seen`，方便判据断言「任务在 run 结束之前跑」「回答先于任务可查」。
fn probe_task(
    name: &'static str,
    seen: Arc<Mutex<Vec<Value>>>,
    result: Value,
) -> Arc<TaskSpec> {
    let phase = Arc::new(FnPhase(move |_task: TaskRecord, rt: TaskRuntime| {
        let seen = seen.clone();
        let result = result.clone();
        let name = name.to_string();
        Box::pin(async move {
            let submission = rt
                .submission(200)
                .await
                .map_err(|error| error.to_string())?
                .unwrap_or(Value::Null);
            let live = rt
                .snapshot(100)
                .await
                .map_err(|error| error.to_string())?
                .unwrap_or(Value::Null);
            seen.lock().unwrap().push(json!({
                "task": name,
                "submission": submission,
                "run": live.get("run").cloned().unwrap_or(Value::Null),
            }));
            // 任务自己追加一条 entry（afterRun 的「跑 durable work」那一半）。
            rt.commit_with(
                None,
                vec![EntryDraft::new(
                    "app.tests",
                    json!({ "data": { "passed": true } }),
                )],
                Vec::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
            rt.commit_state(NextState::Terminal {
                outcome: json!({ "status": "completed", "result": result }),
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    Arc::new(
        TaskSpec::new(
            name,
            1,
            vec![("run".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, rt: TaskRuntime| {
                Box::pin(async move {
                    rt.commit_state(NextState::Terminal {
                        outcome: json!({ "status": "aborted" }),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                    Ok(())
                }) as HandlerFut
            })),
        )
        .with_initial(|_| Ok(json!({ "phase": "run" }))),
    )
}

/// 一个**在自己的相位里放输入**的任务（#158）：`rt.admit` 是 D1 的 `admit` 在 TaskRuntime 上的
/// 投影 —— hook 任务拿不到 `Session`，但能借同一把写锁把 write / steer / follow-up 排进 inbox。
fn admit_task(name: &'static str, content: &'static str) -> Arc<TaskSpec> {
    admit_task_with(name, content, Some(WhenBusy::FollowUp), None)
}

/// 同 [`admit_task`]，但能指定忙时的处置与「和准入同批提交的额外写」（`extra`）。
///
/// `extra_kind` 有值时，任务先在自己的 id 锁里铸一个 id、写一条该 kind 的 entry，再与准入一起
/// 提交 —— 这是 `admit(draft, extra)` 的「同一批」那一半的判据面。
fn admit_task_with(
    name: &'static str,
    content: &'static str,
    when_busy: Option<WhenBusy>,
    extra_kind: Option<&'static str>,
) -> Arc<TaskSpec> {
    let phase = Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
        Box::pin(async move {
            let draft = SubmissionDraft::Input {
                content: json!(content),
                when_busy,
                when_idle: None,
                on_abort: None,
                entry: None,
                request_id: Some(format!("{name}-follow-up")),
                notify: None,
            };
            let extra = match extra_kind {
                Some(kind) => {
                    let id = rt.mint_id().await.map_err(|error| error.to_string())?;
                    vec![StorageWrite::Entry(json!({
                        "id": id,
                        "conversationId": task.conversation_id,
                        "kind": kind,
                    }))]
                }
                None => Vec::new(),
            };
            rt.admit(&draft, extra)
                .await
                .map_err(|error| error.to_string())?;
            rt.commit_state(NextState::Terminal {
                outcome: json!({ "status": "completed", "result": null }),
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    Arc::new(
        TaskSpec::new(
            name,
            1,
            vec![("run".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, rt: TaskRuntime| {
                Box::pin(async move {
                    rt.commit_state(NextState::Terminal {
                        outcome: json!({ "status": "aborted" }),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                    Ok(())
                }) as HandlerFut
            })),
        )
        .with_initial(|_| Ok(json!({ "phase": "run" }))),
    )
}

/// `initial()` 会抛的定义（坏 `hookTask` 的一支）。
fn throwing_task() -> Arc<TaskSpec> {
    let phase = Arc::new(FnPhase(|_task: TaskRecord, _rt: TaskRuntime| {
        Box::pin(async move { Ok(()) }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    Arc::new(
        TaskSpec::new(
            "app.throws",
            1,
            vec![("run".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, _rt: TaskRuntime| Box::pin(async move { Ok(()) }) as HandlerFut)),
        )
        .with_initial(|_| Err("boom in initial()".to_string())),
    )
}

/// 一个把自己登记成「内置」名字的假定义（`pi.*` 一律拒绝）。
fn builtin_like_task() -> Arc<TaskSpec> {
    let phase = Arc::new(FnPhase(|_task: TaskRecord, _rt: TaskRuntime| {
        Box::pin(async move { Ok(()) }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    Arc::new(
        TaskSpec::new(
            "pi.fake-hook-task",
            1,
            vec![("run".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, _rt: TaskRuntime| Box::pin(async move { Ok(()) }) as HandlerFut)),
        )
        .with_initial(|_| Ok(json!({ "phase": "run" }))),
    )
}

// ── 装载 / 驱动 helper ────────────────────────────────────────────────

fn input_at(entry_id: i64) -> GenerationInput {
    GenerationInput {
        conversation: 2,
        live: 100,
        submission: 200,
        inputs: vec![200],
        entry_id,
        model: json!({ "provider": "fake", "modelId": "m" }),
        attempt: 1,
        prefill: None,
        actor: None,
    }
}

async fn seed_base(session: &Session) {
    session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 2 })),
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": 2,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "hello", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 200,
                    "conversationId": 2,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ],
            CommitOptions::default(),
        )
        .await
        .unwrap();
}

/// 在「崩溃前」把一条 generation 任务置到给定 checkpoint 并进入 running，然后丢内存态。
async fn seed_running(path: &PathBuf, input: &GenerationInput, checkpoint: Value) {
    let session = Arc::new(Session::open(path).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let host = pi_durable::session::tasks::TaskHost::new(session.clone(), clock);
    let task = host
        .create(NewTask {
            conversation_id: input.conversation,
            kind: "pi.generation".to_string(),
            version: 3,
            input: serde_json::to_value(input).unwrap(),
            owner: None,
            background: false,
            abandon_on_restart: false,
            checkpoint,
        })
        .await
        .unwrap();
    host.reserve(task.id, Some(&TaskDefinition::new("pi.generation", 3)), None)
        .await
        .unwrap();
    drop(host);
    drop(session);
}

async fn open_scheduler(
    path: &PathBuf,
    clock: Arc<ManualClock>,
    backend: Arc<dyn GenerationBackend>,
    hooks: Arc<dyn GenerationHookRegistry>,
) -> (Arc<Session>, Arc<Scheduler>) {
    let session = Arc::new(Session::open(path).unwrap());
    let registry = generation::generation_registry_with_hooks(backend, hooks);
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock,
        registry,
        pi_durable::tasks::RestartLimit::default(),
    )
    .await
    .unwrap();
    (session, scheduler)
}

fn status_of(record: &TaskRecord) -> TaskStatus {
    pi_durable::tasks::status(record).unwrap()
}

/// 只驱动 generation 本身：`waiting` 就停（子任务留给判据自己决定是否跑）。
async fn pump_generation(scheduler: &Arc<Scheduler>, clock: &ManualClock, task_id: i64) -> TaskRecord {
    loop {
        let record = scheduler.host().load(task_id).await.unwrap().expect("task");
        if status_of(&record) == TaskStatus::Waiting {
            // `waiting` 只在子任务全部终态时才会被预留：没到就停在这里，到了就往下跑。
            let on = pi_durable::tasks::waiting_on(&record).unwrap_or_default();
            let mut all_terminal = !on.is_empty();
            for child in on {
                if let Some(child) = scheduler.host().load(child).await.unwrap() {
                    if status_of(&child) != TaskStatus::Terminal {
                        all_terminal = false;
                    }
                }
            }
            if !all_terminal {
                return record;
            }
            scheduler
                .run_task_now(task_id, InvocationMode::Run)
                .await
                .unwrap();
            continue;
        }
        match status_of(&record) {
            TaskStatus::Terminal => return record,
            TaskStatus::Sleeping => {
                if let Some(until) = pi_durable::tasks::sleep_deadline(&record) {
                    if until > clock.now_ms() {
                        clock.advance(until - clock.now_ms());
                    }
                }
                scheduler
                    .run_task_now(task_id, InvocationMode::Run)
                    .await
                    .unwrap();
            }
            _ => {
                scheduler
                    .run_task_now(task_id, InvocationMode::Run)
                    .await
                    .unwrap();
            }
        }
    }
}

fn submissions(path: &PathBuf) -> Vec<Value> {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    storage.submissions(2).unwrap()
}

fn submission(path: &PathBuf) -> Value {
    submissions(path)
        .into_iter()
        .find(|record| record["id"] == json!(200))
        .unwrap_or(Value::Null)
}

fn entries(path: &PathBuf) -> Vec<Value> {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: Some(pi_durable::ScanOrder::Ascending),
            },
            200,
            None,
        )
        .unwrap()
        .unwrap();
    page.items
}

fn tasks(path: &PathBuf) -> Vec<TaskRecord> {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    let page = storage
        .scan_tasks(&pi_durable::TaskQuery::default(), 200, None)
        .unwrap()
        .unwrap();
    page.items
        .iter()
        .map(|value| serde_json::from_value(value.clone()).unwrap())
        .collect()
}

fn live(path: &PathBuf) -> Value {
    let storage = pi_durable::Storage::open_read_only(path).unwrap();
    storage
        .materialize(100, pi_durable::DocumentPoint::Current)
        .unwrap()
        .map(|document| document.value)
        .unwrap_or(Value::Null)
}

fn assistant_text(entry: &Value) -> String {
    entry
        .get("model")
        .and_then(Value::as_array)
        .and_then(|messages| messages.first())
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .unwrap_or_default()
}

// ── 判据 1：beforeRequest / beforeProviderRequest 只对那一次请求生效 ─────────

#[tokio::test]
async fn c4_before_request_replaces_the_messages_of_that_request_only() {
    let path = temp_db("beforereq");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    // 两次请求：第一次回答 + 一次 onYield 续跑。
    let backend = FakeBackend::new(vec![
        Step::Text("first answer".into()),
        Step::Text("second answer".into()),
    ]);
    let rewritten = json!({ "role": "user", "content": "rewritten by hook", "timestamp": 0 });
    let hook = TestHook::new(
        "rewriter",
        vec![HookName::BeforeRequest, HookName::OnYield],
    )
    .before_request(vec![Some(vec![rewritten.clone()]), Some(vec![rewritten.clone()])])
    .on_yield(vec![Some(YieldAnswer::Continue(json!("go on"))), None]);
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks.clone(),
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    let requests = backend.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(
            request,
            &vec![rewritten.clone()],
            "每一次请求都用 hook 替换后的 messages（只对那一次生效）"
        );
        assert!(
            !request.iter().any(|message| message["content"] == json!("hello")),
            "替换只对那一次请求生效，原始用户消息没有进请求"
        );
    }
    // 转录里的原始 user entry 没被改：替换只用在那次请求上。
    let all = entries(&path);
    assert!(all.iter().any(|entry| entry["id"] == json!(5)));
    assert_eq!(hook.asked().iter().filter(|name| **name == "beforeRequest").count(), 2);
}

#[tokio::test]
async fn c4_before_provider_request_replaces_the_body_of_that_request_only() {
    let path = temp_db("providerreq");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Text("first answer".into()),
        Step::Text("second answer".into()),
    ]);
    let hook = TestHook::new(
        "provider-flags",
        vec![HookName::BeforeProviderRequest, HookName::OnYield],
    )
    .before_provider(vec![
        Some(json!({
            "model": { "provider": "fake", "modelId": "m" },
            "messages": [{ "role": "user", "content": "body one" }],
            "provider": { "temperature": 0.2 },
        })),
        Some(json!({
            "model": { "provider": "fake", "modelId": "m" },
            "messages": [{ "role": "user", "content": "body two" }],
            "provider": { "temperature": 0.3 },
        })),
    ])
    .on_yield(vec![Some(YieldAnswer::Continue(json!("go on"))), None]);
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]);
    generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    let bodies = backend.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["provider"]["temperature"], json!(0.2));
    assert_eq!(bodies[1]["provider"]["temperature"], json!(0.3));
    assert_eq!(bodies[0]["messages"][0]["content"], json!("body one"));
    // provider 专有字段不落库：转录里没有 temperature。
    let all = entries(&path);
    assert!(!serde_json::to_string(&all).unwrap().contains("temperature"));
    assert_eq!(hook.asked().iter().filter(|n| **n == "beforeProviderRequest").count(), 2);
}

// ── 判据 2：afterResponse 观察每条终态消息，延后响应不算 ──────────────────

#[tokio::test]
async fn c4_after_response_observes_every_terminal_message_before_classification() {
    let path = temp_db("afterresp");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    // 两个终态消息、两次请求（工具轮 + 回答）；不用可重试错误，免得撞上退避睡眠。
    let backend = FakeBackend::new(vec![
        Step::Tools(vec![("step".into(), json!({}))]),
        Step::Text("ok".into()),
    ]);
    let hook = TestHook::new("observer", vec![HookName::AfterResponse]);
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    let observed = hook.observed();
    assert_eq!(observed.len(), 2, "两次终态消息都被看见：{observed:?}");
    assert_eq!(observed[0]["stopReason"], json!("toolUse"));
    assert_eq!(observed[1]["stopReason"], json!("stop"));
}

// ── 判据 3：onYield 续跑 / 排队用户消息优先 / 任务决定回答 ────────────────

#[tokio::test]
async fn c4_on_yield_continuation_keeps_inputs_open_and_answers_the_last_stretch() {
    let path = temp_db("continue");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Text("short".into()),
        Step::Text("long enough to stand".into()),
    ]);
    let hook = TestHook::new("reviewer", vec![HookName::OnYield]).on_yield(vec![
        Some(YieldAnswer::Continue(json!("Look again."))),
        None,
    ]);
    let hooks = StaticGenerationHooks::new(vec![hook]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(backend.stream_count(), 2, "续跑一轮：两次请求");
    let all = entries(&path);
    let assistants: Vec<_> = all.iter().filter(|e| e["kind"] == json!("pi.assistant")).collect();
    assert_eq!(assistants.len(), 2, "每一段一条答案：{all:?}");
    assert_eq!(assistant_text(assistants[0]), "short");
    assert_eq!(assistant_text(assistants[1]), "long enough to stand");
    assert_ne!(assistants[0]["id"], assistants[1]["id"], "两段各有自己的 entry id");
    // 续跑以一条 pi.user entry 接上，但不是用户提交（没有 submissionId）。
    let continuation = all
        .iter()
        .find(|entry| entry["kind"] == json!("pi.user") && entry["id"] != json!(5))
        .expect("continuation user entry");
    assert_eq!(
        continuation["model"][0]["content"], json!("Look again."),
        "续跑内容进转录"
    );
    assert!(continuation.get("submissionId").is_none());
    // 输入在最后一段答完时结算成第二个答案。
    assert_eq!(submission(&path)["status"], json!("done"));
    assert_eq!(submission(&path)["answer"], assistants[1]["id"]);
    assert_eq!(outcome.entry_id, assistants[1]["id"].as_i64());
}

#[tokio::test]
async fn c4_queued_user_input_wins_over_the_on_yield_continuation() {
    let path = temp_db("queued");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    // 排队的 steer：inbox 里有东西 → 续跑不生效。
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: 101,
                record: pi_durable::harness::inbox::inbox_record(101, 2),
                content: pi_durable::DocumentContent::Base {
                    version: 0,
                    value: json!({
                        "items": [{
                            "mode": "steer",
                            "id": 201,
                            "content": "wait, answer this instead",
                        }],
                    }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("the only answer".into())]);
    let hook = TestHook::new("reviewer", vec![HookName::OnYield])
        .on_yield(vec![Some(YieldAnswer::Continue(json!("Look again.")))]);
    let hooks = StaticGenerationHooks::new(vec![hook]);
    generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(backend.stream_count(), 1, "排队的用户消息优先：续跑不被执行");
    let all = entries(&path);
    assert_eq!(
        all.iter().filter(|entry| entry["kind"] == json!("pi.assistant")).count(),
        1
    );
    assert!(!all
        .iter()
        .any(|entry| entry["kind"] == json!("pi.user")
            && entry["model"][0]["content"] == json!("Look again.")));
    assert_eq!(submission(&path)["status"], json!("done"));
}

#[tokio::test]
async fn c4_on_yield_task_decides_the_answer_while_inputs_stay_open() {
    let path = temp_db("yieldtask");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let decisions = Arc::new(Mutex::new(VecDeque::from(vec![
        Some(json!({ "continue": "Too short: explain your reasoning." })),
        None,
    ])));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let review = review_task(decisions, seen.clone(), 100);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Text("Yes.".into()),
        Step::Text("Yes: the build passed and the tests are green.".into()),
    ]);
    let hook = TestHook::new("reviewer", vec![HookName::OnYield]).on_yield(vec![
        Some(YieldAnswer::Tasks(vec![hook_task("app.review", Value::Null)])),
        Some(YieldAnswer::Tasks(vec![hook_task("app.review", Value::Null)])),
    ]);
    let hooks = StaticGenerationHooks::new(vec![hook])
        .with_tasks(vec![review, probe_task("app.tests", Arc::new(Mutex::new(Vec::new())), json!(true))]);
    let (session, scheduler) = open_scheduler(
        &path,
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks.clone(),
    )
    .await;
    let task_id = generation::start(&session, &scheduler, &input_at(300)).await.unwrap();

    // 走到 `yield`：答案已经进转录，输入还开着（评审没跑完）。
    let record = pump_generation(&scheduler, &clock, task_id).await;
    assert_eq!(status_of(&record), TaskStatus::Waiting, "hook 永不 park generation");
    assert_eq!(
        record.state["checkpoint"]["phase"],
        json!("yield"),
        "等在 yield 相位：{}",
        record.state
    );
    let answer_id = record.state["checkpoint"]["answer"].as_i64().unwrap();
    let all = entries(&path);
    let answer = all
        .iter()
        .find(|entry| entry["id"] == json!(answer_id))
        .expect("答案 entry 已在转录里");
    assert_eq!(assistant_text(answer), "Yes.");
    assert_ne!(
        submission(&path)["status"],
        json!("done"),
        "答案还没被任务放行，输入保持打开"
    );
    // 任务能读到 `pi.live.run.yield.answer`（hook 在答案存在之前就跑了）。
    assert_eq!(live(&path)["run"]["yield"]["answer"], json!(answer_id));
    // #159 第 3 条：等待期 live 要列出被等的子任务。
    let waiting_on = pi_durable::tasks::waiting_on(&record).unwrap_or_default();
    assert_eq!(
        live(&path)["generation"]["waiting"]["on"],
        json!(waiting_on),
        "generation.waiting 列出被等的子任务"
    );
    assert_eq!(
        live(&path)["generation"]["waiting"]["policy"],
        json!("allSettled")
    );

    // 跑评审任务 → 「太短，继续」；#160 E：旧任务收尾，run 交给 successor，它再问一次。
    let tasks_now = tasks(&path);
    let review_id = tasks_now
        .iter()
        .find(|task| task.kind == "app.review")
        .expect("a review task")
        .id;
    scheduler
        .run_task_now(review_id, InvocationMode::Run)
        .await
        .unwrap();
    let record = pump_generation(&scheduler, &clock, task_id).await;
    assert_eq!(
        status_of(&record),
        TaskStatus::Terminal,
        "续跑不只交出 run：旧 generation 自己也收尾（spec §8.3）"
    );
    let successor = generation::current_run_task(&session, 100)
        .await
        .expect("`pi.live.run` 指向 successor");
    assert_ne!(successor, task_id, "续跑是另一条 generation 任务");
    let record = pump_generation(&scheduler, &clock, successor).await;
    assert_eq!(status_of(&record), TaskStatus::Waiting, "successor 停在 yield 等评审");
    assert_eq!(backend.stream_count(), 2, "评审说继续 → 同一条 run 里再问一次");
    let review_id = tasks(&path)
        .iter()
        .filter(|task| task.kind == "app.review")
        .map(|task| task.id)
        .max()
        .unwrap();
    scheduler
        .run_task_now(review_id, InvocationMode::Run)
        .await
        .unwrap();
    let record = pump_generation(&scheduler, &clock, successor).await;
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    assert!(
        live(&path)
            .get("generation")
            .and_then(|generation| generation.get("waiting"))
            .is_none(),
        "全部终态后 waiting 槽要清掉：{}",
        live(&path)
    );
    let outcome = generation::GenerationOutcome {
        outcome: record.state["outcome"].clone(),
        entry_id: record.state["outcome"]["result"]["entryId"].as_i64(),
        parked: false,
    };
    generation::settle_outcome(&session, 200, &outcome).await.unwrap();
    // 两段答案都在；输入结算到第二段。
    let all = entries(&path);
    let assistants: Vec<_> = all.iter().filter(|e| e["kind"] == json!("pi.assistant")).collect();
    assert_eq!(assistants.len(), 2);
    assert_eq!(
        submission(&path)["answer"],
        assistants[1]["id"],
        "输入只看到被放行的回答"
    );
    // 评审任务读到的正是 `run.yield.answer` 指的那条。
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen, vec!["Yes.".to_string(), "Yes: the build passed and the tests are green.".to_string()]);
    drop(scheduler);
}

// ── #160 E：`onYield` 续跑 = successor generation（spec §8.3）────────────

/// 造一个「续跑刚交接完」的现场：只驱动旧 generation，不跟着 successor 往下跑。
///
/// 返 `(旧任务记录, successor 记录, 续跑那条 user entry)`。
async fn handover_fixture(
    path: &PathBuf,
    script: Vec<Step>,
    with_tool_round: bool,
) -> (TaskRecord, TaskRecord, Value) {
    let session = Arc::new(Session::open(path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(script);
    let hook = TestHook::new("reviewer", vec![HookName::OnYield])
        .on_yield(vec![Some(YieldAnswer::Continue(json!("Look again.")))]);
    let hooks = StaticGenerationHooks::new(vec![hook]);
    let (session, scheduler) = open_scheduler(
        path,
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
    )
    .await;
    let first = generation::start(&session, &scheduler, &input_at(300))
        .await
        .unwrap();
    let record = pump_generation(&scheduler, &clock, first).await;
    assert_eq!(
        status_of(&record),
        TaskStatus::Terminal,
        "续跑之后旧任务自己收尾（§8.3「removes `generation`」）"
    );
    let all = tasks(path);
    let generations: Vec<_> = all
        .into_iter()
        .filter(|task| task.kind == "pi.generation")
        .collect();
    assert_eq!(generations.len(), 2, "续跑起 successor generation");
    let successor = generations
        .into_iter()
        .find(|task| task.id != first)
        .expect("successor");
    let continuation = entries(path)
        .into_iter()
        .find(|entry| entry["kind"] == json!("pi.user") && entry["id"] != json!(5))
        .expect("续跑那条 pi.user entry");
    drop(scheduler);
    if with_tool_round {
        // 工具轮把 `run.turns` 推到 1；续跑要把它归 0（每段一整份预算）。
        assert_eq!(live(path)["run"]["turns"], json!(0));
    }
    (record, successor, continuation)
}

/// E-1：续跑**新建** successor generation 任务，旧任务收尾并交出 `pi.live.run`。
#[tokio::test]
async fn e160_on_yield_continuation_starts_a_successor_generation_and_hands_over_the_run() {
    let path = temp_db("e160successor");
    // 一轮工具（turns→1）之后答一个短回答，`onYield` 说继续。
    let (record, successor, continuation) = handover_fixture(
        &path,
        vec![
            Step::Tools(vec![("lookup".into(), json!({}))]),
            Step::Text("short".into()),
        ],
        true,
    )
    .await;

    // 旧任务：`completed` + 第一段答案的 entry id。
    assert_eq!(record.state["outcome"]["status"], json!("completed"));
    let answer = record.state["outcome"]["result"]["entryId"]
        .as_i64()
        .expect("旧任务答上的 entryId");
    assert_eq!(assistant_text(
        entries(&path)
            .iter()
            .find(|entry| entry["id"] == json!(answer))
            .expect("旧任务的答案在转录里")
    ), "short");

    // successor：会话-owned、`pending` / `prepare` / `attempt: 1`、答案 id 留 0 哨兵。
    assert_eq!(status_of(&successor), TaskStatus::Pending);
    assert_eq!(successor.owner, None, "successor 归会话（不是旧任务的子任务）");
    assert_eq!(successor.state["checkpoint"]["phase"], json!("prepare"));
    assert_eq!(successor.state["checkpoint"]["attempt"], json!(1));
    assert_eq!(successor.version, 3);
    assert_eq!(
        successor.input["entryId"],
        json!(0),
        "答案 id 由它自己那次提交铸（0 = 提交点 mint 的哨兵）"
    );
    assert_eq!(successor.input["submission"], json!(200));
    assert_eq!(successor.input["inputs"], json!([200]), "run 的输入跟着走");

    // run 交接：`taskId` 换、`turns` 归 0、`inputs` 原样、不再有 generation/tools。
    let live_now = live(&path);
    assert_eq!(live_now["run"]["taskId"], json!(successor.id));
    assert_eq!(live_now["run"]["turns"], json!(0), "每段一整份 maxTurns 预算");
    assert_eq!(live_now["run"]["inputs"], json!([200]));
    assert!(
        live_now.get("generation").is_none(),
        "交接后不在跑：{live_now}"
    );
    assert!(live_now.get("tools").is_none());

    // 转录：答案先、续跑 user 后（上下文最后一条必须是 user）。
    assert_eq!(continuation["model"][0]["content"], json!("Look again."));
    assert!(
        continuation.get("submissionId").is_none(),
        "续跑不是用户提交"
    );
    assert!(
        continuation["id"].as_i64().unwrap() > answer,
        "续跑 entry 必须排在答案之后"
    );

    // 输入还开着：结算落在最终 successor（spec §8.3 / §6）。
    assert_eq!(submission(&path)["status"], json!("placed"), "旧任务不许结算别人的输入");
}

/// E-2：崩溃窗口 —— 交接落库后 kill -9，重开从 successor 链续跑，不重跑已 yield 的那一段。
#[tokio::test]
async fn e160_a_crash_after_the_handover_resumes_the_successor_without_redoing_the_stretch() {
    let path = temp_db("e160crash");
    let (first, successor, _) = handover_fixture(
        &path,
        vec![Step::Text("short".into())],
        false,
    )
    .await;
    let first_answer = first.state["outcome"]["result"]["entryId"]
        .as_i64()
        .unwrap();

    // 「kill -9」= 丢掉全部内存态、同一份库重开；这一轮只有 successor 会发请求。
    let clock = Arc::new(ManualClock::new(1_000));
    let resumed = FakeBackend::new(vec![Step::Text("resumed answer".into())]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        resumed.clone() as Arc<dyn GenerationBackend>,
        StaticGenerationHooks::new(Vec::new()),
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(
        resumed.stream_count(),
        1,
        "只续跑 successor：已经 yield 的那一段不重发请求"
    );
    let request = resumed.requests().remove(0);
    assert_eq!(
        request.last().unwrap()["content"],
        json!("Look again."),
        "续跑的上下文接在续跑 entry 之后：{request:#?}"
    );
    let all = entries(&path);
    let assistants: Vec<_> = all
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(assistants.len(), 2, "一共两段答案，没有重跑：{all:#?}");
    assert_eq!(assistant_text(assistants[0]), "short");
    assert_eq!(assistant_text(assistants[1]), "resumed answer");
    assert_eq!(assistants[0]["id"], json!(first_answer), "第一段答案原地不动");

    // 结算落在最终 successor 的答案上。
    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(submission(&path)["status"], json!("done"));
    assert_eq!(submission(&path)["answer"], assistants[1]["id"]);
    assert_eq!(outcome.entry_id, assistants[1]["id"].as_i64());
    // 两条 generation 都终态；旧的 outcome 仍是第一段答案。
    let generations: Vec<_> = tasks(&path)
        .into_iter()
        .filter(|task| task.kind == "pi.generation")
        .collect();
    assert_eq!(generations.len(), 2);
    for task in &generations {
        assert_eq!(status_of(task), TaskStatus::Terminal);
    }
    assert_eq!(generations[1].id, successor.id);
    assert_eq!(
        generations[0].state["outcome"]["result"]["entryId"],
        json!(first_answer)
    );
    assert_eq!(
        generations[1].state["outcome"]["result"]["entryId"],
        assistants[1]["id"]
    );
    assert!(
        live(&path).get("run").is_none(),
        "最终 successor 的 final 边界把 run 收了"
    );
}

/// E-3：abort 的范围 = successor 链上**活着**的那个（旧任务已终态，不被重开、不被再 abort）。
#[tokio::test]
async fn e160_abort_after_the_handover_reaches_only_the_live_successor() {
    let path = temp_db("e160abort");
    let (first, successor, _) = handover_fixture(&path, vec![Step::Text("short".into())], false)
        .await;
    let first_answer = first.state["outcome"]["result"]["entryId"]
        .as_i64()
        .unwrap();

    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("never arrives".into())]);
    let (_, scheduler) = open_scheduler(
        &path,
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        StaticGenerationHooks::new(Vec::new()),
    )
    .await;
    // 范围：链上**活着**的只有 successor（旧任务已终态 —— abort 不再追进去）。
    let live_ids: Vec<i64> = tasks(&path)
        .into_iter()
        .filter(|task| status_of(task) != TaskStatus::Terminal)
        .map(|task| task.id)
        .collect();
    assert_eq!(live_ids, vec![successor.id], "abort 的范围只有 successor 链上活的那个");

    // 生产 abort（spec §5.4 `Conversation.abort()`）：mark + 收尾。
    scheduler.abort_conversation(2, false).await.unwrap();
    generation::drive_to_end(&scheduler, successor.id, clock.clone())
        .await
        .unwrap();
    let record = scheduler
        .host()
        .load(successor.id)
        .await
        .unwrap()
        .expect("successor");
    assert_eq!(status_of(&record), TaskStatus::Terminal);
    assert_eq!(record.state["outcome"]["status"], json!("aborted"));
    let after = tasks(&path);
    let old = after.iter().find(|task| task.id == first.id).unwrap();
    assert!(!old.abort_requested, "旧任务已终态：abort 不再追进去");
    assert_eq!(backend.stream_count(), 0, "abort 之后不许再发请求");
    assert_eq!(submission(&path)["status"], json!("unanswered"));
    assert_eq!(submission(&path)["reason"], json!("aborted"));
    let assistants: Vec<_> = entries(&path)
        .into_iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(assistants.len(), 1, "abort 不用伪造一条假答案");
    assert_eq!(assistants[0]["id"], json!(first_answer));
    assert!(
        live(&path).get("run").is_none(),
        "abort 收敛之后 run 要收掉：{}",
        live(&path)
    );
    drop(scheduler);
}

// ── 判据 4：afterTools 在轮结束前跑任务；{terminate:true} 结束 run ─────────

#[tokio::test]
async fn c4_after_tools_task_runs_before_the_round_ends_and_terminate_stops_the_run() {
    let path = temp_db("aftertools");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    // 轮次检查任务：第 2 轮之后说 terminate。
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_phase = seen.clone();
    let phase = Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
        let seen = seen_phase.clone();
        Box::pin(async move {
            let round = task.input.get("round").and_then(Value::as_i64).unwrap_or(0);
            seen.lock().unwrap().push(round);
            let result = if round >= 2 {
                json!({ "terminate": true })
            } else {
                Value::Null
            };
            rt.commit_state(NextState::Terminal {
                outcome: json!({ "status": "completed", "result": result }),
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    let checkpoints = Arc::new(
        TaskSpec::new(
            "app.step-check",
            1,
            vec![("run".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, rt: TaskRuntime| {
                Box::pin(async move {
                    rt.commit_state(NextState::Terminal {
                        outcome: json!({ "status": "aborted" }),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                    Ok(())
                }) as HandlerFut
            })),
        )
        .with_initial(|_| Ok(json!({ "phase": "run" }))),
    );
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Tools(vec![("step".into(), json!({ "n": 1 }))]),
        Step::Tools(vec![("step".into(), json!({ "n": 2 }))]),
        Step::Text("not reached".into()),
    ]);
    let hook = TestHook::new("checkpoints", vec![HookName::AfterTools]);
    hook.state.lock().unwrap().after_tools = vec![
        Some(vec![hook_task("app.step-check", json!({ "round": 1 }))]),
        Some(vec![hook_task("app.step-check", json!({ "round": 2 }))]),
    ];
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]).with_tasks(vec![checkpoints]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 2, "第二轮 terminate 之后不再发请求");
    assert_eq!(backend.tool_count(), 2, "两轮各跑了一次工具");
    assert_eq!(*seen.lock().unwrap(), vec![1, 2], "afterTools 任务按轮次跑过");
    assert_eq!(submission(&path)["status"], json!("done"));
    // run 的答案是第二轮（terminate 轮）的工具调用 assistant。
    let all = entries(&path);
    let assistant_ids: Vec<_> = all
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .map(|entry| entry["id"].as_i64().unwrap())
        .collect();
    assert_eq!(outcome.entry_id, assistant_ids.last().copied());
}

#[tokio::test]
async fn c4_after_tools_task_receives_this_rounds_result_entries_in_call_order() {
    let path = temp_db("aftertools-results");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    // 一个跑完就结束的任务；判据看 hook 拿到的 results（顺序）。
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_phase = recorded.clone();
    let phase = Arc::new(FnPhase(move |task: TaskRecord, rt: TaskRuntime| {
        let recorded = recorded_phase.clone();
        Box::pin(async move {
            recorded.lock().unwrap().push(task.input.clone());
            rt.commit_state(NextState::Terminal {
                outcome: json!({ "status": "completed", "result": null }),
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok(())
        }) as HandlerFut
    })) as Arc<dyn PhaseHandler>;
    let spec = Arc::new(
        TaskSpec::new(
            "app.round",
            1,
            vec![("run".to_string(), phase)],
            Arc::new(FnAbort(|_task: TaskRecord, rt: TaskRuntime| {
                Box::pin(async move {
                    rt.commit_state(NextState::Terminal {
                        outcome: json!({ "status": "aborted" }),
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                    Ok(())
                }) as HandlerFut
            })),
        )
        .with_initial(|_| Ok(json!({ "phase": "run" }))),
    );
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Tools(vec![
        ("first".into(), json!({})),
        ("second".into(), json!({})),
    ])]);
    let hook = TestHook::new("rounds", vec![HookName::AfterTools]);
    hook.state.lock().unwrap().after_tools = vec![
        Some(vec![hook_task("app.round", json!({ "round": 1 }))]),
        None,
    ];
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]).with_tasks(vec![spec]);
    let (session, scheduler) = open_scheduler(
        &path,
        clock.clone(),
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
    )
    .await;
    let task_id = generation::start(&session, &scheduler, &input_at(300)).await.unwrap();
    // 走到 waiting（afterTools 任务还没跑）。
    let record = pump_generation(&scheduler, &clock, task_id).await;
    assert_eq!(record.state["checkpoint"]["phase"], json!("afterTools"));
    let results: Vec<i64> = record.state["checkpoint"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert_eq!(results.len(), 2, "本轮两个结果都记在 checkpoint 里");
    let all = entries(&path);
    let kinds: Vec<_> = results
        .iter()
        .map(|id| {
            all.iter()
                .find(|entry| entry["id"] == json!(id))
                .map(|entry| entry["kind"].clone())
                .unwrap()
        })
        .collect();
    assert_eq!(kinds, vec![json!("pi.tool-result"), json!("pi.tool-result")]);
    // 结果按调用序：第一个是 first 工具，第二个是 second。
    let names: Vec<_> = results
        .iter()
        .map(|id| {
            all.iter()
                .find(|entry| entry["id"] == json!(id))
                .map(|entry| entry["model"][0]["toolName"].clone())
                .unwrap()
        })
        .collect();
    assert_eq!(names, vec![json!("first"), json!("second")]);
    drop(scheduler);
}

// ── 判据 5：afterRun —— 回答先可见、任务后结算（example 32） ──────────────

#[tokio::test]
async fn c4_example_32_tests_run_after_the_answer_and_settle_afterwards() {
    let path = temp_db("tests-after-edits");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tests = probe_task("app.run-tests", seen.clone(), json!(true));
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Tools(vec![("edit".into(), json!({ "path": "math.ts" }))]),
        Step::Text("I cleaned up add.".into()),
    ]);
    let hook = TestHook::new(
        "tests-after-edits",
        vec![HookName::AfterRun],
    )
    .scan_edits(hook_task("app.run-tests", json!({ "attempt": 1 })));
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]).with_tasks(vec![tests]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    // 任务的相位里：回答 entry 已经在转录里（answer 已分配），submission 还没结算。
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "edit 轮之后跑了一次测试任务：{seen:?}");
    assert_eq!(
        seen[0]["submission"]["status"],
        json!("done"),
        "回答先落库、输入先结算：任务跑的时候输入已经按答案结算"
    );
    assert!(
        seen[0]["submission"]["answer"].as_i64().is_some(),
        "结算指向答案 entry：{}",
        seen[0]["submission"]
    );
    // hook 用 entry id 区间读到了这一轮：edit 的 toolResult 在区间里。
    let ranges = hook.ranges();
    assert_eq!(ranges.len(), 1);
    assert!(ranges[0].contains(&"pi.tool-result".to_string()), "区间里应有工具结果：{:?}", ranges[0]);
    // 任务自己追加的 entry 在 run 的答案之后。
    let all = entries(&path);
    assert!(all.iter().any(|entry| entry["kind"] == json!("app.tests")));
    // 最后输入结算到答案。
    assert_eq!(submission(&path)["status"], json!("done"));
    assert_eq!(
        submission(&path)["answer"],
        json!(all
            .iter()
            .filter(|entry| entry["kind"] == json!("pi.assistant"))
            .map(|entry| entry["id"].as_i64().unwrap())
            .next_back()
            .unwrap())
    );
    // run 已经收摊。
    assert!(live(&path).get("run").is_none());
}

// ── 判据 6：afterRun 任务的崩溃语义（建之前重问一次；建之后绝不重复） ─────

#[tokio::test]
async fn c4_crash_before_after_run_tasks_asks_again_created_tasks_are_never_recreated() {
    // 崩溃点 = 「finish 相位，一个任务都还没建」。同一个 checkpoint 驱动两次，每次都重新问。
    for round in 0..2 {
        let path = temp_db(&format!("finish-crash-{round}"));
        let session = Arc::new(Session::open(&path).unwrap());
        seed_base(&session).await;
        drop(session);
        let input = input_at(300);
        seed_running(
            &path,
            &input,
            json!({
                "phase": "finish",
                "answer": 300,
                "run": { "reason": "answer", "first": 5, "answer": 300, "last": 300 },
            }),
        )
        .await;
        // 答案 entry 已经落库（finish 的前置条件）。
        {
            let session = Arc::new(Session::open(&path).unwrap());
            session
                .commit(
                    vec![StorageWrite::Entry(json!({
                        "id": 300,
                        "conversationId": 2,
                        "kind": "pi.assistant",
                        "model": [{ "role": "assistant", "content": [{ "type": "text", "text": "done" }] }],
                        "reason": "done",
                    }))],
                    CommitOptions::default(),
                )
                .await
                .unwrap();
        }
        let task_id = tasks(&path).first().unwrap().id;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tests = probe_task("app.run-tests", seen.clone(), json!(true));
        let hook = TestHook::new("tests-after-edits", vec![HookName::AfterRun]).after_run(vec![
            Some(vec![hook_task("app.run-tests", json!({ "attempt": 1 }))]),
        ]);
        let hooks = StaticGenerationHooks::new(vec![hook.clone()]).with_tasks(vec![tests]);
        let clock = Arc::new(ManualClock::new(1_000));
        let backend = FakeBackend::new(vec![Step::Text("never".into())]);
        let (session, scheduler) = open_scheduler(
            &path,
            clock.clone(),
            backend.clone() as Arc<dyn GenerationBackend>,
            hooks.clone(),
        )
        .await;
        scheduler.reconcile_task(task_id).await.unwrap();

        // 第一次驱动：问到一次、建一个任务、waiting 在 drain（模拟「建完就崩」）。
        let record = pump_generation(&scheduler, &clock, task_id).await;
        assert_eq!(status_of(&record), TaskStatus::Waiting);
        assert_eq!(record.state["checkpoint"]["phase"], json!("drain"));
        assert_eq!(
            record.state["checkpoint"]["run"]["reason"],
            json!("answer"),
            "afterRun 的 RunSummary 记在 checkpoint 里"
        );
        let created: Vec<_> = tasks(&path)
            .into_iter()
            .filter(|task| task.kind == "app.run-tests")
            .collect();
        assert_eq!(created.len(), 1, "一次提交建一个任务");
        assert_eq!(
            created[0].owner,
            Some(task_id),
            "afterRun 任务是 generation 的子孙（run 等它们）"
        );
        assert_eq!(
            hook.asked(),
            vec!["afterRun"],
            "第 {round} 轮：建之前问一次"
        );
        assert!(live(&path)["run"].get("afterRun").is_some(), "pi.live.run 保留（会话还忙）");
        drop(scheduler);
        drop(session);

        // 崩溃后重开：任务已建 → 不再问、不重复建，直接续等 / 收尾。
        let clock = Arc::new(ManualClock::new(1_000));
        let (session, scheduler) = open_scheduler(
            &path,
            clock.clone(),
            backend.clone() as Arc<dyn GenerationBackend>,
            hooks.clone(),
        )
        .await;
        scheduler.reconcile_task(task_id).await.unwrap();
        let outcome = generation::drive_to_end(&scheduler, task_id, clock.clone())
            .await
            .unwrap();
        assert_eq!(outcome.outcome["status"], json!("completed"));
        assert_eq!(
            hook.asked(),
            vec!["afterRun"],
            "已创建之后绝不再问：{:?}",
            hook.asked()
        );
        assert_eq!(
            tasks(&path)
                .into_iter()
                .filter(|task| task.kind == "app.run-tests")
                .count(),
            1,
            "任务绝不重复创建"
        );
        assert_eq!(seen.lock().unwrap().len(), 1, "任务只跑一次");
        drop(scheduler);
        drop(session);
    }
}

// ── 判据 7：坏 hookTask 记到扩展后跳过，run 照常结束 ─────────────────────

#[tokio::test]
async fn c4_bad_hook_tasks_are_reported_and_the_run_still_ends() {
    let path = temp_db("bad-hooktask");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let good = probe_task("app.good", Arc::new(Mutex::new(Vec::new())), json!(true));
    let hook = TestHook::new("bad-requests", vec![HookName::AfterRun]).after_run(vec![Some(vec![
        hook_task("app.missing", Value::Null),
        hook_task("pi.generation", Value::Null),
        hook_task("app.throws", Value::Null),
        hook_task("app.bad-phase", Value::Null),
        hook_task("app.good", json!({ "ok": true })),
    ])]);
    // 只有 initial() 返回一个未知相位的定义。
    let bad_phase = {
        let phase = Arc::new(FnPhase(|_task: TaskRecord, _rt: TaskRuntime| {
            Box::pin(async move { Ok(()) }) as HandlerFut
        })) as Arc<dyn PhaseHandler>;
        Arc::new(
            TaskSpec::new(
                "app.bad-phase",
                1,
                vec![("run".to_string(), phase)],
                Arc::new(FnAbort(|_task: TaskRecord, _rt: TaskRuntime| Box::pin(async move { Ok(()) }) as HandlerFut)),
            )
            .with_initial(|_| Ok(json!({ "phase": "nope" }))),
        )
    };
    let hooks = StaticGenerationHooks::new(vec![hook.clone()])
        .with_tasks(vec![good, throwing_task(), builtin_like_task(), bad_phase]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks.clone(),
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"), "坏请求不让 run 失败");
    let reports = hooks.reports();
    for expected in ["app.missing", "is a built-in task", "initial() threw", "unknown phase"] {
        assert!(
            reports.iter().any(|report| report.contains(expected)),
            "诊断里应有 {expected}: {reports:?}"
        );
    }
    // 好的那个照跑。
    assert_eq!(
        tasks(&path)
            .into_iter()
            .filter(|task| task.kind == "app.good")
            .count(),
        1
    );
    assert_eq!(submission(&path)["status"], json!("done"));
}

// ── 判据 8：turn limit 与续跑的新预算（example 33） ──────────────────────

#[tokio::test]
async fn c4_example_33_turn_limit_and_continue_gets_a_fresh_budget() {
    let path = temp_db("turns");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    // 两轮工具，一次续跑（turns 从 0 重数），最后答上。
    let backend = FakeBackend::new(vec![
        Step::Tools(vec![("step".into(), json!({ "n": 1 }))]),
        Step::Text("first answer".into()),
        Step::Tools(vec![("step".into(), json!({ "n": 2 }))]),
        Step::Text("answer after the continue".into()),
    ])
    .with_max_turns(2);
    let hook = TestHook::new("reviewer", vec![HookName::OnYield]).on_yield(vec![
        Some(YieldAnswer::Continue(json!("go on"))),
        None,
    ]);
    let hooks = StaticGenerationHooks::new(vec![hook]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(backend.stream_count(), 4, "续跑拿到新预算（每段从 0 重数 turns）");
    assert_eq!(backend.tool_count(), 2);
    assert_eq!(submission(&path)["status"], json!("done"));
}

#[tokio::test]
async fn c4_turn_limit_ends_the_run_unanswered_without_asking_after_run() {
    let path = temp_db("turn-limit");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Tools(vec![("step".into(), json!({}))])])
        .with_max_turns(1);
    let hook = TestHook::new("after-run", vec![HookName::AfterRun])
        .after_run(vec![Some(vec![hook_task("app.good", Value::Null)])]);
    let hooks =
        StaticGenerationHooks::new(vec![hook.clone()]).with_tasks(vec![probe_task(
            "app.good",
            Arc::new(Mutex::new(Vec::new())),
            json!(true),
        )]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("failed"));
    assert_eq!(outcome.outcome["error"]["detail"]["reason"], json!("turn_limit"));
    assert!(
        hook.asked().is_empty(),
        "没答上的 run 不问 afterRun：{:?}",
        hook.asked()
    );
    assert_eq!(submission(&path)["status"], json!("unanswered"));
}

// ── 判据 9：HookApi 没有 context()；按 entry id 界的区间混着别人的 entry ──

#[tokio::test]
async fn c4_hook_reads_an_entry_id_range_and_filters_by_kind() {
    let path = temp_db("range");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Tools(vec![("edit".into(), json!({}))]),
        Step::Text("done".into()),
    ]);
    // 一条「别人的 entry」：由一个 afterTools 任务写下的展示用 entry（落在 run 的区间里）。
    let display = {
        let phase = Arc::new(FnPhase(|_task: TaskRecord, rt: TaskRuntime| {
            Box::pin(async move {
                rt.commit_with(
                    None,
                    vec![EntryDraft::new(
                        "app.display",
                        json!({ "data": { "text": "hi" } }),
                    )],
                    Vec::new(),
                )
                .await
                .map_err(|error| error.to_string())?;
                rt.commit_state(NextState::Terminal {
                    outcome: json!({ "status": "completed", "result": null }),
                })
                .await
                .map_err(|error| error.to_string())?;
                Ok(())
            }) as HandlerFut
        })) as Arc<dyn PhaseHandler>;
        Arc::new(
            TaskSpec::new(
                "app.display",
                1,
                vec![("run".to_string(), phase)],
                Arc::new(FnAbort(|_task: TaskRecord, rt: TaskRuntime| {
                    Box::pin(async move {
                        rt.commit_state(NextState::Terminal {
                            outcome: json!({ "status": "aborted" }),
                        })
                        .await
                        .map_err(|error| error.to_string())?;
                        Ok(())
                    }) as HandlerFut
                })),
            )
            .with_initial(|_| Ok(json!({ "phase": "run" }))),
        )
    };
    let tests_seen = Arc::new(Mutex::new(Vec::new()));
    let hook = TestHook::new(
        "ranges",
        vec![HookName::AfterTools, HookName::AfterRun],
    )
    .scan_edits(hook_task("app.run-tests", Value::Null));
    hook.state.lock().unwrap().after_tools = vec![Some(vec![hook_task("app.display", Value::Null)])];
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]).with_tasks(vec![
        display,
        probe_task("app.run-tests", tests_seen.clone(), json!(true)),
    ]);
    generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    // `afterRun` 用 run.first..run.last 读区间：里面混着别人的 app.display entry，按 kind 过滤后
    // 仍然找到了 edit 的 toolResult。
    let ranges = hook.ranges();
    assert_eq!(ranges.len(), 1, "只问了一次 afterRun");
    assert!(
        ranges[0].iter().any(|kind| kind == "pi.tool-result"),
        "{:?}",
        ranges[0]
    );
    assert!(
        ranges[0].iter().any(|kind| kind == "app.display"),
        "区间里混着别人的 entry：{:?}",
        ranges[0]
    );
    // 过滤之后仍然按 edit 触发了任务。
    assert_eq!(tests_seen.lock().unwrap().len(), 1);
}

// ── 判据 10：beforeCompact 只有接缝（D2 #151 落地后一行接线） ─────────────

#[tokio::test]
async fn c4_before_compact_seam_is_first_decision_wins() {
    // 组合语义在 `tasks::generation_hooks` 的单元判据里（`c4_before_compact_first_decision_wins`）；
    // 这里钉「相位还没接线」这件事实：压缩落地前不会问它。
    let path = temp_db("compact-seam");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("answer".into())]);
    let hook = TestHook::new("compactor", vec![HookName::BeforeCompact]);
    let hooks = StaticGenerationHooks::new(vec![hook.clone()]);
    generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();
    assert!(
        hook.asked().is_empty(),
        "D2（#151）落地前 generation 不问 beforeCompact"
    );
}

// ── #158：hook 任务在自己的相位里放输入 ────────────────────────────────

/// D1 的 `admit` 当时只在 `Session` 级；`afterRun` / `afterTools` 任务拿不到 `Session`。
/// #158 把它投影成 `TaskRuntime::admit(draft, extra)`：任务在自己的提交锁里排队，drain 的
/// final 边界再把这条 follow-up 当成后继 run 的输入（上游 example 32 的 fix run）。
#[tokio::test]
async fn wiring_after_run_task_admits_a_follow_up_that_the_drain_boundary_starts() {
    let path = temp_db("hook-admit");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    drop(session);
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Text("first answer".into()),
        Step::Text("fix answer".into()),
    ]);
    let hook = TestHook::new("fixer", vec![HookName::AfterRun])
        .after_run(vec![Some(vec![hook_task("app.admit", Value::Null)])]);
    let hooks = StaticGenerationHooks::new(vec![hook])
        .with_tasks(vec![admit_task("app.admit", "fix it")]);
    let outcome = generation::run_generation_with(
        Arc::new(Session::open(&path).unwrap()),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(
        backend.stream_count(),
        2,
        "afterRun 任务放下的 follow-up 要在 drain 边界起后继 run"
    );
    let all = entries(&path);
    assert!(
        all.iter().any(|entry| {
            entry["kind"] == json!("pi.user") && entry["model"][0]["content"] == json!("fix it")
        }),
        "准入的输入要真的落成 user entry：{all:?}"
    );
    let assistants: Vec<_> = all
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(assistants.len(), 2, "后继 run 也答上：{assistants:?}");
    assert_eq!(
        assistants[1]["model"][0]["content"][0]["text"],
        json!("fix answer")
    );
}

/// 提交观察者：按 `seq` 收下每一批改动，好让判据问「这两条是不是同一批」。
#[derive(Clone, Default)]
struct SeqRecorder {
    seen: Arc<Mutex<Vec<pi_durable::session::CommitPublication>>>,
}

impl pi_durable::session::CommitObserver for SeqRecorder {
    fn advance(
        &self,
        publication: &pi_durable::session::CommitPublication,
        _context: &pi_chord::context::Context,
    ) {
        self.seen.lock().unwrap().push(publication.clone());
    }
    fn end(&self, _end: &pi_chord::watch::WatchEnd) {}
}

/// `admit(draft, extra)` 的「同一批提交」是可查的：观察者按 `seq` 收到的那一批里，任务自己的
/// `extra` entry 与准入的写（submission + `pi.inbox` 里那条排队项）**同一个 seq**。分成两次
/// 提交就会是两批（#158 (b)）。忙时 `followUp` 的 `pi.user` 要到 drain 边界才落地，所以这里不
/// 拿它当「同批」的证据 —— 那是边界的事，见上一条判据。
#[tokio::test]
async fn wiring_runtime_admit_puts_extra_in_the_same_commit_as_the_admitted_input() {
    let path = temp_db("hook-admit-extra");
    let registry = pi_durable::session::ObserverRegistry::new();
    let recorder = SeqRecorder::default();
    let _observation = registry.attach(Arc::new(recorder.clone()));
    let session = Arc::new(Session::with_observers(
        pi_durable::Storage::open(&path).unwrap(),
        registry,
    ));
    seed_base(&session).await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Text("first answer".into()),
        Step::Text("fix answer".into()),
    ]);
    let hook = TestHook::new("fixer", vec![HookName::AfterRun])
        .after_run(vec![Some(vec![hook_task("app.admit-extra", Value::Null)])]);
    let hooks =
        StaticGenerationHooks::new(vec![hook]).with_tasks(vec![admit_task_with(
            "app.admit-extra",
            "fix it",
            Some(WhenBusy::FollowUp),
            Some("app.marker"),
        )]);
    let outcome = generation::run_generation_with(
        session.clone(),
        clock,
        backend as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"));

    let publications = recorder.seen.lock().unwrap().clone();
    let value_of = |publication: &pi_durable::session::CommitPublication| {
        serde_json::to_value(publication).unwrap()
    };
    let dumped: Vec<Value> = publications.iter().map(value_of).collect();
    // 忙时 `followUp` 不落 user entry（它在 `pi.inbox` 里排队，等边界才落地），所以「同一批」
    // 要看的是：extra entry + 这条 submission + `pi.inbox` 里那个 item —— 三样同一个 seq。
    let batch = publications
        .iter()
        .find(|publication| {
            let value = value_of(publication);
            value["changes"].as_array().is_some_and(|changes| {
                changes.iter().any(|change| {
                    change["type"] == json!("entry")
                        && change["value"]["kind"] == json!("app.marker")
                })
            })
        })
        .unwrap_or_else(|| panic!("extra 那条 entry 要真的落库：{dumped:?}"))
        .clone();
    let value = value_of(&batch);
    let changes = value["changes"].as_array().expect("一批改动是数组");
    let has_marker = changes.iter().any(|change| {
        change["type"] == json!("entry") && change["value"]["kind"] == json!("app.marker")
    });
    let has_submission = changes.iter().any(|change| {
        change["type"] == json!("submission")
            && change["value"]["requestId"] == json!("app.admit-extra-follow-up")
    });
    let has_queued_input = changes.iter().any(|change| {
        change["type"] == json!("document")
            && change["record"]["kind"] == json!("pi.inbox")
            && change["value"]["items"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item["content"] == json!("fix it"))
            })
    });
    assert!(
        has_marker && has_submission && has_queued_input,
        "准入的 submission / pi.inbox item 与 extra 必须在同一个 seq（seq {}）：{value:?}",
        batch.seq
    );
}

/// 被拒（忙 + `whenBusy: reject`）时**一条也不落**：准入的 `pi.user` 与同一批的 `extra` 都不在，
/// 而 drain 照常收尾（任务 faulted 是终态，不拖垮这一轮）。
#[tokio::test]
async fn wiring_runtime_admit_rejection_writes_neither_the_input_nor_the_extra() {
    let path = temp_db("hook-admit-reject");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![Step::Text("first answer".into())]);
    let hook = TestHook::new("rejecter", vec![HookName::AfterRun])
        .after_run(vec![Some(vec![hook_task("app.admit-reject", Value::Null)])]);
    let hooks =
        StaticGenerationHooks::new(vec![hook]).with_tasks(vec![admit_task_with(
            "app.admit-reject",
            "spicy",
            Some(WhenBusy::Reject),
            Some("app.marker"),
        )]);
    let outcome = generation::run_generation_with(
        session.clone(),
        clock,
        backend,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.outcome["status"],
        json!("completed"),
        "子任务自己的结局不影响 run 的收尾（JoinPolicy::AllSettled）"
    );
    let all = entries(&path);
    assert!(
        !all.iter().any(|entry| {
            entry["kind"] == json!("pi.user") && entry["model"][0]["content"] == json!("spicy")
        }),
        "被拒的输入不许落库：{all:?}"
    );
    assert!(
        !all.iter().any(|entry| entry["kind"] == json!("app.marker")),
        "同一批的 extra 也必须一条不落：{all:?}"
    );
    assert!(
        !submissions(&path)
            .iter()
            .any(|record| record["requestId"] == json!("app.admit-reject-follow-up")),
        "被拒的准入连 submission 记录都不许留：{:?}",
        submissions(&path)
    );
    // 负向哨兵：任务真的跑过、真的被拒（faulted）。不看这一条，「什么也没发生」也能让上面两条绿。
    let child = tasks(&path)
        .into_iter()
        .find(|task| task.kind == "app.admit-reject")
        .map(|task| serde_json::to_value(&task).unwrap())
        .expect("afterRun 任务要真的被建出来");
    assert_eq!(
        child["state"]["outcome"]["status"],
        json!("faulted"),
        "忙 + whenBusy=reject 要让任务看到 Busy 并收敛成 faulted：{child:?}"
    );
}

/// 上游 example 46 的「改向」形状：`afterRun` 任务用 `whenBusy: steer` 放一条输入，drain 边界
/// 把它当后继 run 的输入（与 follow-up 走同一个 `admit`，区别只是 `pi.inbox` 里的 `mode`，
/// 那是 D1 的三态语义，见 `inbox_submissions.rs`）。
#[tokio::test]
async fn wiring_after_run_task_can_steer_the_successor_run() {
    let path = temp_db("hook-steer");
    let session = Arc::new(Session::open(&path).unwrap());
    seed_base(&session).await;
    let clock = Arc::new(ManualClock::new(1_000));
    let backend = FakeBackend::new(vec![
        Step::Text("first answer".into()),
        Step::Text("steered answer".into()),
    ]);
    let hook = TestHook::new("steerer", vec![HookName::AfterRun])
        .after_run(vec![Some(vec![hook_task("app.admit-steer", Value::Null)])]);
    let hooks =
        StaticGenerationHooks::new(vec![hook]).with_tasks(vec![admit_task_with(
            "app.admit-steer",
            "turn left",
            Some(WhenBusy::Steer),
            None,
        )]);
    let outcome = generation::run_generation_with(
        session.clone(),
        clock,
        backend.clone() as Arc<dyn GenerationBackend>,
        hooks,
        input_at(300),
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(
        backend.stream_count(),
        2,
        "steer 放下的输入要在 drain 边界起后继 run"
    );
    let all = entries(&path);
    assert!(
        all.iter().any(|entry| {
            entry["kind"] == json!("pi.user") && entry["model"][0]["content"] == json!("turn left")
        }),
        "steer 的输入要真的落成 user entry：{all:?}"
    );
    assert!(
        all.iter().any(|entry| {
            entry["kind"] == json!("pi.assistant")
                && entry["model"][0]["content"][0]["text"] == json!("steered answer")
        }),
        "后继 run 要用改向后的输入答上：{all:?}"
    );
}
