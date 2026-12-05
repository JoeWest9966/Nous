//! #161 2a：Code Mode 的驱动状态机 + [`CodeModeBackend`]。
//!
//! [`CodeModeBackend`] 是 `ToolBackend` 的**包装**：`codemode` 进本模块的状态机，
//! 其余工具原样转内层（生产内层是 `SessionToolBackend`；判据可注入假内层）。
//!
//! ## 状态机（票 §6 的原子边界是本文件的灵魂）
//!
//! ```text
//! execute(request)
//!   ├─ run 文档不在 → fresh：起宿主 → begin(code, 工具面) → 首个 idle → snapshot
//!   │    → 【提交窗口 0：run 文档 + journal + open-call→nested 子任务 + 槽，
//!   │       同一个 storage transaction】→ park 等这批 nested
//!   │    （begin 直接 done/threw → 终态结果 + 文档，一次提交）
//!   └─ run 文档在 → resume（恢复证据只有已提交文档，票 §10.3 ⑤）：
//!        ├─ 还有未结算的 nested → park（不需要宿主）
//!        └─ 全部结算 → 起宿主 → loadSnapshot（拒载则 begin+deliveries 重放，§7.2）
//!             → divergence 比对（§7.4）→ settle（VM id 升序）→ advance
//!             → idle → snapshot → 【提交窗口 k：同上原子】→ park
//!             → done/threw → 【终态：outcome + journal + 工具结果，一次提交】
//! ```
//!
//! 每次宿主往返都是**新进程**（park 期间没有活宿主）：宿主死亡 / 帧超时不是脚本结局
//! （§6.3），从最后提交点重试（[`HOST_ATTEMPTS`] 次内）—— 重试是已提交事实的确定性
//! 重放，不重发任何已完成副作用。
//!
//! **不直接调任何工具实现**（票 §10.3 ②）：嵌套调用只以 `pi.tool` 子任务存在，
//! gate / park / NestedCallDoc / replay 全走通用任务机器；本模块只做准入、交付与提交。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pi_durable::harness::generation::LIVE_KIND;
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::tool::{
    nested_child_task, nested_member_writes, NestedCalls, NestedToolExecutionResult, ResolvedTool,
    ToolBackend, ToolExecutionResult, ToolRun, ToolRunRequest, ToolTx,
};
use pi_durable::Id;
use serde_json::{json, Value};

use crate::codemode::docs::{self, JournalDoc, OpenCall, RunDoc, SnapshotRef};
use crate::codemode::face::{self, FaceSnapshot};
use crate::codemode::host::{HostFailure, HostProcess, HostSpawner, CODEMODE_PROTOCOL};

/// codemode 工具名（`ToolSet` 里的注册名；`callers:["model"]`、`replay:"safe"`）。
pub const CODEMODE_TOOL: &str = "codemode";

/// 没有 `// @options: timeout_ms` 时的兜底 deadline（注入钟的 ms；与宿主默认
/// `deadlineMs` 同数，PROTOCOL §4）。有 `timeout_ms` 时以宿主 `state`/`snapshotData` 帧
/// 报回的**持久 deadline** 为准（`face::FALLBACK_DEADLINE_MS` 只是本次 begin 的预算）。
const DEADLINE_MS: i64 = face::FALLBACK_DEADLINE_MS;
/// 宿主死亡的重试上限：每次都从最后提交点重来，超限结算 `tool_error`。
const HOST_ATTEMPTS: usize = 3;
/// `idle` 且没有 open call 的推进上限（防呆循环）。
const MAX_EMPTY_ADVANCES: usize = 8;

// ── 一次 attempt 的失败分类 ────────────────────────────────────────────────

/// 一次驱动尝试的失败：`Gone`（宿主死，从最后提交点重试）/ `Fatal`（结算失败）。
enum Attempt {
    Gone(String),
    Fatal(String),
}

impl Attempt {
    fn fatal(message: impl Into<String>) -> Self {
        Self::Fatal(message.into())
    }

    /// 宿主帧失败 → Gone（协议错误也算：宿主已 kill，重试是全新进程）。
    fn from_host(failure: HostFailure) -> Self {
        Self::Gone(failure.message().to_string())
    }
}

/// 一次 run 的持久化参数（第一次提交时定形，之后不变；恢复时从 run 文档读回）。
#[derive(Clone)]
struct RunParams {
    code: String,
    started_at: Value,
    seed: Value,
    /// 持久 deadline（epoch ms，注入钟）：窗口 0 的 `// @options: timeout_ms` 由宿主报回，
    /// 之后每次恢复从 run 文档读回（重启不让超时无限延长，票 §7.5）。
    deadline: i64,
    /// 启动面快照（结构化工具面 + namespace + 声明预算 + 能力位）。
    face: FaceSnapshot,
    /// 启动时 `pi.codemode.store.values` 快照（阶段 3 的 `load()` 看这一份）。
    store: Value,
}

/// 宿主 `state` 帧的解析面。
struct VmState {
    state: String,
    calls: Vec<VmCall>,
    fuel_used: i64,
    output: Vec<Value>,
    value: Option<Value>,
    /// `done` 来自脚本 `exit()`（正常提前结束，不是 threw）。
    exited: bool,
    error: Option<Value>,
    dropped: Vec<i64>,
    /// 尚未落到 store 的缓冲写入（见 [`SnapshotData::store_writes`]）。
    store_writes: Value,
    /// 宿主报回的持久 deadline（`startedAt + timeout_ms`；没有 options 时缺席）。
    deadline: Option<i64>,
}

/// 一个 open call（VM 侧）。
#[derive(Clone)]
struct VmCall {
    vm: i64,
    fn_name: String,
    args: Value,
}

/// 宿主 `snapshotData` 帧的解析面。
#[derive(Clone)]
struct SnapshotData {
    payload_b64: String,
    bytes: i64,
    sha256: String,
    deliveries: Vec<Value>,
    open_calls: Vec<VmCall>,
    fuel_used: i64,
    output: Vec<Value>,
    /// 尚未落到 store 的脚本写入缓冲（阶段 3 的 `store()`；2a 宿主没有这个 sync
    /// 函数，帧里缺席 = 空）。随提交窗口持久化，成功终态才应用（票 §5）。
    store_writes: Value,
    /// 宿主报回的持久 deadline（`snapshotData` 的交叉校验用；窗口 0 已定形时不再覆盖）。
    deadline: Option<i64>,
}

/// `state` 帧或 `error` 帧（error 是脚本级结局：预算 / 引擎，不是宿主死亡）。
enum FrameOutcome {
    State(Box<VmState>),
    Error { code: String, message: String },
}

// ── 后端包装 ───────────────────────────────────────────────────────────────

/// `codemode` 的 `ToolBackend` 包装：codemode 进状态机，其余原样转内层。
pub struct CodeModeBackend {
    inner: Arc<dyn ToolBackend>,
    spawner: Arc<dyn HostSpawner>,
}

impl CodeModeBackend {
    pub fn new(inner: Arc<dyn ToolBackend>, spawner: Arc<dyn HostSpawner>) -> Self {
        Self { inner, spawner }
    }

    /// 启动时工具面（票 §5：快照进 run 文档，恢复/重放看到同一工具面）。
    /// `agent.callable`（工具之间能调谁）—— codemode 自己是 `callers:["model"]`，
    /// 不在面上：脚本递归调 `tools.codemode` 是 JS 错误，不是嵌套调用。
    /// 名字是 djs 的点号命名（`tools.<name>`：沙箱按点号拆出 `tools` 命名空间，
    /// 票 §3.2「稳定命名的 async host functions」）。
    fn tool_face(&self, conversation: Id) -> Result<FaceSnapshot, Attempt> {
        let callable = self
            .inner
            .callable(conversation)
            .ok_or_else(|| Attempt::fatal("codemode needs the callable face (agent.callable)"))?;
        Ok(face::snapshot(&callable))
    }

    fn spawn_host(&self) -> Result<Box<dyn HostProcess>, Attempt> {
        self.spawner
            .spawn()
            .map_err(|error| Attempt::fatal(format!("spawn codemode host: {error}")))
    }

    /// 剩余 deadline 与这一帧的超时（下限 1s 防瞬断，上限 60s 防挂死）。
    fn budget(&self, tx: &Arc<dyn ToolTx>, deadline: i64) -> (i64, Duration) {
        let remaining = (deadline - tx.now_ms()).max(1);
        (
            remaining,
            Duration::from_millis(remaining.clamp(1_000, 60_000) as u64),
        )
    }

    async fn drive(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        let Some(tx) = request.tx.clone() else {
            return Err("codemode needs the ToolTx seam (#161 2a)".to_string());
        };
        let Some(nested) = request.nested.clone() else {
            return Err("codemode needs the nested host (agent.callable)".to_string());
        };
        let code = request
            .arguments
            .get("code")
            .and_then(Value::as_str)
            .ok_or("codemode requires a string `code` argument")?
            .to_string();
        let mut spent = 0;
        loop {
            if tx.is_ended() {
                return Err(
                    "codemode invocation was ended (abort) before it could settle".to_string(),
                );
            }
            match self.attempt(&tx, &nested, &request, &code).await {
                Ok(run) => return Ok(run),
                Err(Attempt::Gone(message)) => {
                    spent += 1;
                    if spent >= HOST_ATTEMPTS {
                        return Err(format!(
                            "codemode host kept dying ({HOST_ATTEMPTS} attempts): {message}"
                        ));
                    }
                    // 宿主死亡不是脚本结局（§6.3）：从最后提交点重试。
                }
                Err(Attempt::Fatal(message)) => return Err(message),
            }
        }
    }

    async fn attempt(
        &self,
        tx: &Arc<dyn ToolTx>,
        nested: &Arc<dyn NestedCalls>,
        request: &ToolRunRequest,
        code: &str,
    ) -> Result<ToolRun, Attempt> {
        let run_doc = tx
            .task_document(tx.task_id(), docs::RUN_KIND, docs::RUN_KEY)
            .await
            .map_err(Attempt::fatal)?;
        match run_doc {
            // 已提交的 run：从它恢复。崩在「窗口已提交、park 未提交」的窗口里时，
            // 这保证不重复准入、不重发已完成副作用（窗口 2 的 kill -9 判据）。
            Some(stored) => self.resume(tx, nested, request, stored).await,
            None => self.fresh(tx, request, code).await,
        }
    }

    // ── fresh：begin → 首个 idle → 原子准入（§6.1） ──────────────────────────

    async fn fresh(
        &self,
        tx: &Arc<dyn ToolTx>,
        request: &ToolRunRequest,
        code: &str,
    ) -> Result<ToolRun, Attempt> {
        let now = tx.now_ms();
        // 兜底 deadline（没有 `// @options: timeout_ms` 时用）。宿主报回的持久 deadline 会
        // 覆盖它 —— 见下面 `FrameOutcome::State` 分支（票 §7.5）。
        //
        // `budgets.deadlineMs` 是宿主 deadline 的上限（PROTOCOL §4 的 min）：如果把 30s 固定
        // 发下去，`timeout_ms: 120000` 会被削成 30s，持久 deadline 就永远不是声明的那个。
        let granted_deadline_ms = face::declared_timeout_ms(code)
            .unwrap_or(DEADLINE_MS)
            .max(DEADLINE_MS);
        let fallback_deadline = now + granted_deadline_ms;
        // 确定性参数从 durable 任务身份派生（同一任务重试 = 同一参数），随窗口 0 持久化。
        // store 是 conversation 文档：第一次 codemode 运行时建（与 run/journal 同一批），
        // 之后每次 run 只读 `values` 快照进 run 文档（票 §5 的 start.store）。
        let store_doc = tx
            .conversation_document(docs::STORE_KIND)
            .await
            .map_err(Attempt::fatal)?;
        let store_new_id = match &store_doc {
            Some(_) => None,
            None => Some(tx.mint_id().await.map_err(Attempt::fatal)?),
        };
        let store = store_doc
            .as_ref()
            .and_then(|doc| doc.value.get("values").cloned())
            .unwrap_or_else(|| json!({}));
        let mut params = RunParams {
            code: code.to_string(),
            started_at: json!(now),
            seed: json!(derive_seed(tx.task_id()).to_string()),
            deadline: fallback_deadline,
            face: self.tool_face(tx.conversation_id())?,
            store,
        };
        let host = self.spawn_host()?;
        self.hello(tx, host.as_ref(), &params)?;
        let (remaining, timeout) = self.budget(tx, fallback_deadline);
        let frame = host
            .request(begin_frame(request, &params, remaining, None), timeout)
            .map_err(Attempt::from_host)?;
        match parse_state_frame(&frame)? {
            // begin 就失败（语法 / 预算 / 引擎）：run 没到过 idle 点，没有可恢复的东西，
            // 不建文档（失败执行无写入），错误结果直接回模型。
            FrameOutcome::Error { code, message } => Ok(ToolRun::Result(error_result(&code, &message))),
            FrameOutcome::State(mut vm) => {
                // `// @options: timeout_ms`（票 §7.5）：宿主报回的 deadline 才是持久 deadline，
                // 兜底 30s 只在没有 options 时成立。窗口 0 提交之后重启读的就是这一个值。
                if let Some(deadline) = vm.deadline {
                    params.deadline = deadline;
                }
                if vm.state == "idle" && vm.calls.is_empty() {
                    *vm = self.empty_advances(tx, host.as_ref(), request, &params, *vm)?;
                }
                match vm.state.as_str() {
                    "idle" => {
                        let snap = self.snapshot(tx, host.as_ref(), request, params.deadline)?;
                        // 两份帧都报 deadline；快照这份更晚、更权威（同一次 begin 的 options）。
                        if let Some(deadline) = snap.deadline {
                            params.deadline = deadline;
                        }
                        self.commit_window(
                            tx,
                            request,
                            &params,
                            None,
                            &snap,
                            0,
                            &[],
                            store_new_id,
                        )
                        .await
                    }
                    "done" => self.finish(
                        tx, None, None,
                        done_outcome(&vm),
                        done_result(&vm), &vm.output, &[], vm.fuel_used, &vm.store_writes,
                    ).await,
                    "threw" => self.finish(
                        tx, None, None,
                        json!({ "status": "threw", "error": vm.error.clone(), "dropped": vm.dropped.clone() }),
                        threw_result(&vm), &vm.output, &[], vm.fuel_used, &docs::empty_store_writes(),
                    ).await,
                    other => Err(Attempt::fatal(format!("codemode host reported state {other:?}"))),
                }
            }
        }
    }

    // ── resume：从最后提交点恢复（§6.2/§6.3/§7） ────────────────────────────

    async fn resume(
        &self,
        tx: &Arc<dyn ToolTx>,
        nested: &Arc<dyn NestedCalls>,
        request: &ToolRunRequest,
        stored: pi_durable::StoredDocument,
    ) -> Result<ToolRun, Attempt> {
        let run = docs::parse_run(&stored).map_err(Attempt::fatal)?;
        if !run.outcome.is_null() {
            return Err(Attempt::fatal(
                "pi.codemode.run already has an outcome (settled twice?)",
            ));
        }
        let journal_stored = tx
            .task_document(tx.task_id(), docs::JOURNAL_KIND, docs::JOURNAL_KEY)
            .await
            .map_err(Attempt::fatal)?
            .ok_or_else(|| {
                Attempt::fatal("pi.codemode.journal is missing while its run exists (bad storage)")
            })?;
        let journal = docs::parse_journal(&journal_stored).map_err(Attempt::fatal)?;
        let params = RunParams {
            code: run.code.clone(),
            started_at: run.started_at.clone(),
            seed: run.seed.clone(),
            deadline: run.deadline,
            face: run.face.clone(),
            store: run.store.clone(),
        };

        // 持久化 deadline：重启不让超时无限延长（§7.5）。
        if run.deadline <= tx.now_ms() {
            return self
                .finish(
                    tx, Some(&run), Some(&journal),
                    json!({ "status": "deadline" }),
                    error_result("budget_deadline", "codemode run exceeded its deadline"),
                    &run.output, &[], run.snapshot.as_ref().map(|s| s.fuel_used).unwrap_or(0),
                    &docs::empty_store_writes(),
                )
                .await;
        }

        // 已结算的 nested（NestedCallDoc 是结果权威；journal 只存关联）。
        let mut results: Vec<Option<NestedToolExecutionResult>> =
            Vec::with_capacity(run.open_calls.len());
        for call in &run.open_calls {
            results.push(nested.result(&call.key).await.map_err(Attempt::fatal)?);
        }
        if results.iter().any(Option::is_none) {
            // 还有在飞的：继续等（不需要宿主 —— 状态全在已提交 snapshot 里）。
            let on: Vec<Id> = run
                .open_calls
                .iter()
                .zip(&results)
                .filter_map(|(call, result)| result.is_none().then_some(call.task))
                .collect();
            return Ok(wait_park(&on));
        }

        // 全部结算：起宿主 → loadSnapshot（拒载则重放）→ settle → advance。
        let host = self.spawn_host()?;
        self.hello(tx, host.as_ref(), &params)?;
        let vm = self.restore(tx, host.as_ref(), request, &run, &journal).await?;
        // divergence（§7.4）：恢复后的 open calls 必须与 run 文档一致 —— 不一致就结算
        // `diverged`，在飞 nested 由通用结算的 abort-mark 级联清理，不再释放新调用。
        check_calls_match(&vm, &run.open_calls)?;
        let (_, timeout) = self.budget(tx, run.deadline);
        // settle：VM call id 升序（djs 的 promise 位置不依赖 settle 顺序 —— 阶段 1
        // promise-all 判据；固定顺序让重试的 deliveries 台账稳定）。
        let mut ordered: Vec<_> = run
            .open_calls
            .iter()
            .cloned()
            .zip(results.into_iter().map(Option::unwrap))
            .collect();
        ordered.sort_by_key(|(call, _)| call.vm);
        let mut settled = Vec::new();
        for (call, result) in &ordered {
            let ok = !result.is_error;
            host.request(
                json!({
                    "type": "settle",
                    "run": request.call_id,
                    "callId": call.vm,
                    "ok": ok,
                    "value": settle_value(result),
                }),
                timeout,
            )
            .map_err(Attempt::from_host)?;
            settled.push(json!({ "vm": call.vm, "ok": ok }));
        }
        let frame = host
            .request(json!({ "type": "advance", "run": request.call_id }), timeout)
            .map_err(Attempt::from_host)?;
        match parse_state_frame(&frame)? {
            FrameOutcome::Error { code, message } => {
                self.finish(
                    tx, Some(&run), Some(&journal),
                    json!({ "status": "error", "code": code, "message": message }),
                    error_result(&code, &message), &run.output, &settled, vm.fuel_used,
                    &docs::empty_store_writes(),
                )
                .await
            }
            FrameOutcome::State(mut state) => {
                if state.state == "idle" && state.calls.is_empty() {
                    *state = self.empty_advances(tx, host.as_ref(), request, &params, *state)?;
                }
                match state.state.as_str() {
                    "idle" => {
                        let snap =
                            self.snapshot(tx, host.as_ref(), request, run.deadline)?;
                        let seq = journal.windows.len() as i64;
                        self.commit_window(
                            tx, request, &params,
                            Some((&run, &journal)),
                            &snap, seq, &settled,
                            None,
                        )
                        .await
                    }
                    "done" => self.finish(
                        tx, Some(&run), Some(&journal),
                        done_outcome(&state),
                        done_result(&state), &state.output, &settled, state.fuel_used,
                        &state.store_writes,
                    ).await,
                    "threw" => self.finish(
                        tx, Some(&run), Some(&journal),
                        json!({ "status": "threw", "error": state.error.clone(), "dropped": state.dropped.clone() }),
                        threw_result(&state), &state.output, &settled, state.fuel_used,
                        &docs::empty_store_writes(),
                    ).await,
                    other => Err(Attempt::fatal(format!("codemode host reported state {other:?}"))),
                }
            }
        }
    }

    /// 把 run 恢复到最后提交的 idle 点：优先 `loadSnapshot`；djs 拒载（升级 /
    /// bytecode 变化）则 `begin(code, deliveries)` 从头重放（§7.2 —— 重放期间
    /// text/console 是桩、async 工具零执行，宿主侧阶段 1 已保证）。
    async fn restore(
        &self,
        tx: &Arc<dyn ToolTx>,
        host: &dyn HostProcess,
        request: &ToolRunRequest,
        run: &RunDoc,
        journal: &JournalDoc,
    ) -> Result<VmState, Attempt> {
        let Some(snapshot) = &run.snapshot else {
            return Err(Attempt::fatal(
                "pi.codemode.run has no snapshot (broken window-0 commit)",
            ));
        };
        let (remaining, timeout) = self.budget(tx, run.deadline);
        let frame = host
            .request(
                {
                    let mut frame = json!({
                        "type": "loadSnapshot",
                        "run": request.call_id,
                        "payloadB64": snapshot.payload_b64,
                        "sha256": snapshot.sha256,
                        "bytes": snapshot.bytes,
                        "output": run.output,
                        "startedAt": run.started_at,
                        "seed": run.seed,
                        // 阶段 3：恢复要带回**原脚本**（宿主重读 `// @options:`，截断预算不能变）
                        // 和尚未提交的 store 写入（脚本 `load()` 在恢复后必须看到它们）。
                        "code": run.code,
                        "storeWrites": run.store_writes,
                        "budgets": { "deadlineMs": remaining },
                    });
                    frame_with_face(&mut frame, &run.face);
                    frame
                },
                timeout,
            )
            .map_err(Attempt::from_host)?;
        match parse_state_frame(&frame)? {
            FrameOutcome::State(vm) => Ok(*vm),
            FrameOutcome::Error { code, message } => {
                if code != "snapshot_rejected" {
                    // integrity（我们自己的数据坏了）/ budget_snapshot：不可恢复。
                    return Err(Attempt::fatal(format!("loadSnapshot failed: {code}: {message}")));
                }
                let deliveries = docs::all_deliveries(journal);
                // 重放 begin 用**run 文档**的参数（原脚本 / 原确定性参数 / 原面），不是当前内存里的。
                let mut frame = json!({
                    "type": "begin",
                    "run": request.call_id,
                    "code": run.code,
                    "startedAt": run.started_at,
                    "seed": run.seed,
                    "deliveries": deliveries,
                    // 已持久化的缓冲要回灌：重放桩不重记 text/console，窗口提交会用这份缓冲
                    // 覆盖 run 文档的 output（不回灌 = 丢输出）。
                    "output": run.output,
                    "storeWrites": run.store_writes,
                    "budgets": { "deadlineMs": remaining },
                });
                frame_with_face(&mut frame, &run.face);
                let frame = host
                    .request(frame, timeout)
                    .map_err(Attempt::from_host)?;
                match parse_state_frame(&frame)? {
                    FrameOutcome::State(vm) => Ok(*vm),
                    FrameOutcome::Error { code, message } => Err(Attempt::fatal(format!(
                        "codemode replay (begin+deliveries) failed: {code}: {message}"
                    ))),
                }
            }
        }
    }

    // ── 宿主往返的小件 ─────────────────────────────────────────────────────

    fn hello(&self, tx: &Arc<dyn ToolTx>, host: &dyn HostProcess, params: &RunParams) -> Result<(), Attempt> {
        let (_, timeout) = self.budget(tx, params.deadline);
        let ready = host
            .request(json!({ "type": "hello" }), timeout)
            .map_err(Attempt::from_host)?;
        if ready.get("type").and_then(Value::as_str) != Some("ready") {
            return Err(Attempt::fatal(format!(
                "codemode host answered hello with {ready}"
            )));
        }
        let host_v = ready.get("hostV").and_then(Value::as_i64).unwrap_or(0);
        if host_v != CODEMODE_PROTOCOL as i64 {
            return Err(Attempt::fatal(format!(
                "codemode host protocol {host_v} != {CODEMODE_PROTOCOL}"
            )));
        }
        Ok(())
    }

    /// `snapshot` 帧 → `snapshotData`（只在 idle；宿主算 SHA-256，先于 djs）。
    fn snapshot(
        &self,
        tx: &Arc<dyn ToolTx>,
        host: &dyn HostProcess,
        request: &ToolRunRequest,
        deadline: i64,
    ) -> Result<SnapshotData, Attempt> {
        let (_, timeout) = self.budget(tx, deadline);
        let frame = host
            .request(json!({ "type": "snapshot", "run": request.call_id }), timeout)
            .map_err(Attempt::from_host)?;
        if frame.get("type").and_then(Value::as_str) != Some("snapshotData") {
            return Err(Attempt::fatal(format!(
                "codemode host answered snapshot with {frame}"
            )));
        }
        parse_snapshot(&frame)
    }

    /// `idle` 且没有 open call：推进几拍（防呆循环上限内）。
    fn empty_advances(
        &self,
        tx: &Arc<dyn ToolTx>,
        host: &dyn HostProcess,
        request: &ToolRunRequest,
        params: &RunParams,
        mut vm: VmState,
    ) -> Result<VmState, Attempt> {
        for _ in 0..MAX_EMPTY_ADVANCES {
            if vm.state != "idle" || !vm.calls.is_empty() {
                return Ok(vm);
            }
            let (_, timeout) = self.budget(tx, params.deadline);
            let frame = host
                .request(json!({ "type": "advance", "run": request.call_id }), timeout)
                .map_err(Attempt::from_host)?;
            vm = match parse_state_frame(&frame)? {
                FrameOutcome::State(vm) => *vm,
                FrameOutcome::Error { code, message } => {
                    return Err(Attempt::fatal(format!("advance failed: {code}: {message}")))
                }
            };
        }
        Err(Attempt::fatal(
            "codemode run stayed idle with no open calls (stalled)",
        ))
    }

    // ── 提交窗口（§6.1/§6.2 的原子提交）与终态（§6.3） ──────────────────────

    /// 一个提交窗口：run 文档（新 snapshot + open-call→nested 映射 + 缓冲 output）+
    /// journal 窗口 + 新 nested 准入（子任务 + 成员文档 + 槽）—— **同一个 storage
    /// transaction**（[`ToolTx::commit_batch`]）；提交成功后返回 park，scheduler
    /// 这才可能执行 nested。`existing = None` 是窗口 0（create），`Some` 是更新。
    #[allow(clippy::too_many_arguments)]
    async fn commit_window(
        &self,
        tx: &Arc<dyn ToolTx>,
        request: &ToolRunRequest,
        params: &RunParams,
        existing: Option<(&RunDoc, &JournalDoc)>,
        snap: &SnapshotData,
        window_seq: i64,
        settled: &[Value],
        store_new_id: Option<Id>,
    ) -> Result<ToolRun, Attempt> {
        // divergence 防线：新窗口的 VM call id 必须都是新的（旧的已随 advance 消费）。
        if let Some((run, _)) = &existing {
            let old: Vec<i64> = run.open_calls.iter().map(|c| c.vm).collect();
            if snap.open_calls.iter().any(|c| old.contains(&c.vm)) {
                return Err(Attempt::fatal(format!(
                    "codemode run diverged: window {window_seq} reuses a settled VM call id"
                )));
            }
        }
        let live = tx
            .conversation_document(LIVE_KIND)
            .await
            .map_err(Attempt::fatal)?
            .ok_or_else(|| {
                Attempt::fatal("nested calls need the conversation's pi.live: start the run first")
            })?;
        let conversation = tx.conversation_id();
        let task = tx.task_id();
        let run_doc_id = match existing {
            Some(_) => None,
            None => Some(tx.mint_id().await.map_err(Attempt::fatal)?),
        };
        let journal_doc_id = match existing {
            Some(_) => None,
            None => Some(tx.mint_id().await.map_err(Attempt::fatal)?),
        };
        let mut member_ids = Vec::with_capacity(snap.open_calls.len());
        for _ in &snap.open_calls {
            member_ids.push(tx.mint_id().await.map_err(Attempt::fatal)?);
        }
        // 子任务（owner = codemode 任务；嵌套身份 <codemodeCallId>/c<vm>）。
        let mut children = Vec::with_capacity(snap.open_calls.len());
        for call in &snap.open_calls {
            let (tool, arguments) =
                split_tool_call(&call.fn_name, &call.args).map_err(Attempt::fatal)?;
            children.push(nested_child_task(
                conversation,
                task,
                &request.call_id,
                // codemode 是 replay-safe：nested 不 abandonOnRestart（spec §5.4）。
                Replay::Safe,
                &tool,
                arguments,
                &format!("c{}", call.vm),
                true,
            ));
        }
        // writes_of：拿到铸好的子任务 id 之后才拼 run/journal 文档（映射引用它们）与
        // 成员文档 / 槽 —— 全部与子任务**同一批**。
        let params = params.clone();
        let snap = snap.clone();
        let settled = settled.to_vec();
        let existing = existing.map(|(run, journal)| (run.clone(), journal.clone()));
        let call_id = request.call_id.clone();
        let live = live;
        let child_ids = tx
            .commit_batch(
                children,
                Vec::new(),
                Box::new(move |ids| window_writes(
                    &ids.children,
                    &member_ids,
                    &params,
                    &snap,
                    settled,
                    window_seq,
                    &call_id,
                    task,
                    conversation,
                    &live,
                    run_doc_id,
                    journal_doc_id,
                    store_new_id,
                    existing.as_ref().map(|(r, j)| (r, j)),
                )),
            )
            .await
            .map_err(Attempt::fatal)?;
        if child_ids.is_empty() {
            return Err(Attempt::fatal(
                "codemode window has no open calls to wait on (stalled at an empty idle)",
            ));
        }
        Ok(wait_park(&child_ids))
    }

    /// 终态：最终 outcome + journal 收尾 + codemode 工具结果**一次原子提交**
    /// （§6.3；[`ToolRun::ResultWithWrites`] → `ToolFinishPlan::extra`）。
    /// `existing = None`：begin 就 done/threw（没有任何窗口提交过 —— 这是第一次也是
    /// 唯一一次提交）。
    #[allow(clippy::too_many_arguments)]
    async fn finish(
        &self,
        tx: &Arc<dyn ToolTx>,
        run: Option<&RunDoc>,
        journal: Option<&JournalDoc>,
        outcome: Value,
        result: ToolExecutionResult,
        output: &[Value],
        settled: &[Value],
        fuel_used: i64,
        store_writes: &Value,
    ) -> Result<ToolRun, Attempt> {
        let mut writes = Vec::new();
        match (run, journal) {
            (Some(run), Some(journal)) => {
                let mut value = run.raw.clone();
                value["outcome"] = outcome.clone();
                value["output"] = json!(output);
                // 成功终态把缓冲写入应用掉；失败/abort 的写入随任务域文档退役丢弃。
                if outcome.get("status").and_then(Value::as_str) == Some("done") {
                    value["storeWrites"] = docs::empty_store_writes();
                }
                writes.push(docs::run_change(run.id, run.version, value));
                let mut windows = journal.windows.clone();
                windows.push(docs::journal_window(
                    journal.windows.len() as i64,
                    settled,
                    &[],
                    fuel_used,
                    output,
                ));
                writes.push(docs::journal_change(journal.id, journal.version, windows));
            }
            (None, None) => {
                // begin 就 done/threw：run 从未 park，没有可恢复状态 —— 不建文档。
                // （终态那批里新建的任务域文档会躲过退役清单 = 泄漏；持久真相是
                // 任务 outcome + 结果 entry。）
            }
            _ => {
                return Err(Attempt::fatal(
                    "pi.codemode.run and pi.codemode.journal must both exist or both not",
                ))
            }
        }
        // store 写入与最终成功结果**同一次提交**（票 §5/§6.3）；失败执行不应用。
        if outcome.get("status").and_then(Value::as_str) == Some("done")
            && !docs::store_writes_empty(store_writes)
        {
            let existing = tx
                .conversation_document(docs::STORE_KIND)
                .await
                .map_err(Attempt::fatal)?;
            match existing {
                Some(doc) => {
                    let values = doc.value.get("values").cloned().unwrap_or_else(|| json!({}));
                    let next = docs::apply_store_writes(&values, store_writes)
                        .map_err(Attempt::fatal)?;
                    writes.push(pi_durable::StorageWrite::DocumentChange {
                        id: doc
                            .record
                            .get("id")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| Attempt::fatal("pi.codemode.store has no id"))?,
                        content: pi_durable::DocumentContent::Base {
                            version: doc.version + 1,
                            value: json!({ "version": 1, "values": next }),
                        },
                    });
                }
                None => {
                    let id = tx.mint_id().await.map_err(Attempt::fatal)?;
                    let next = docs::apply_store_writes(&json!({}), store_writes)
                        .map_err(Attempt::fatal)?;
                    writes.push(docs::store_create_with(id, tx.conversation_id(), &next));
                }
            }
        }
        Ok(ToolRun::ResultWithWrites { result, writes })
    }
}

// ── 纯函数 ────────────────────────────────────────────────────────────────

/// 窗口的全部写（commit_batch 的 writes_of）：run/journal 文档 + 每个新调用的
/// 成员文档与槽。子任务 id 是**同批**铸的 —— 映射、成员、槽与子任务同一个事务。
#[allow(clippy::too_many_arguments)]
fn window_writes(
    child_ids: &[Id],
    member_ids: &[Id],
    params: &RunParams,
    snap: &SnapshotData,
    settled: Vec<Value>,
    window_seq: i64,
    call_id: &str,
    task: Id,
    conversation: Id,
    live: &pi_durable::StoredDocument,
    run_doc_id: Option<Id>,
    journal_doc_id: Option<Id>,
    store_new_id: Option<Id>,
    existing: Option<(&RunDoc, &JournalDoc)>,
) -> Result<Vec<pi_durable::StorageWrite>, String> {
    let mut writes = Vec::new();
    let open_calls: Vec<OpenCall> = snap
        .open_calls
        .iter()
        .zip(child_ids.iter())
        .map(|(call, child)| OpenCall {
            vm: call.vm,
            fn_name: call.fn_name.clone(),
            args: call.args.clone(),
            key: format!("c{}", call.vm),
            task: *child,
        })
        .collect();
    let snapshot_ref = SnapshotRef {
        payload_b64: snap.payload_b64.clone(),
        bytes: snap.bytes,
        sha256: snap.sha256.clone(),
        fuel_used: snap.fuel_used,
    };
    let window = docs::journal_window(
        window_seq,
        &settled,
        &snap.deliveries,
        snap.fuel_used,
        &snap.output,
    );
    match existing {
        Some((run, journal)) => {
            let mut value = run.raw.clone();
            value["snapshot"] = json!({
                "payloadB64": snapshot_ref.payload_b64,
                "bytes": snapshot_ref.bytes,
                "sha256": snapshot_ref.sha256,
                "fuelUsed": snapshot_ref.fuel_used,
            });
            value["output"] = json!(snap.output);
            value["storeWrites"] = snap.store_writes.clone();
            value["openCalls"] = json!(open_calls.iter().map(|c| json!({
                "vm": c.vm, "fn": c.fn_name, "args": c.args, "key": c.key, "task": c.task,
            })).collect::<Vec<_>>());
            writes.push(docs::run_change(run.id, run.version, value));
            let mut windows = journal.windows.clone();
            windows.push(window);
            writes.push(docs::journal_change(journal.id, journal.version, windows));
        }
        None => {
            writes.push(docs::run_create(
                run_doc_id.ok_or("window 0 needs a minted run doc id")?,
                task,
                docs::run_value(
                    &params.code,
                    &params.started_at,
                    &params.seed,
                    params.deadline,
                    &params.face,
                    Some(&snapshot_ref),
                    &snap.output,
                    &open_calls,
                    &params.store,
                    &snap.store_writes,
                    &Value::Null,
                ),
            ));
            writes.push(docs::journal_create(
                journal_doc_id.ok_or("window 0 needs a minted journal doc id")?,
                task,
                vec![window],
            ));
            // 第一次 codemode 运行时建 store 文档（conversation scope）——与 run/journal
            // 同一个事务；values 是 start 快照（本窗口不应用任何写入）。
            if let Some(id) = store_new_id {
                writes.push(docs::store_create(id, conversation));
            }
        }
    }
    // 成员文档 × N + 槽 × 一条（批量：同一份 live 快照出多条 delta 会撞版本接续）。
    // 先收 owned（key/tool/arguments），再借给 NestedMember —— members 的生命周期
    // 得盖过 nested_member_writes 的调用。
    let mut owned = Vec::with_capacity(snap.open_calls.len());
    for ((call, child), member) in snap
        .open_calls
        .iter()
        .zip(child_ids.iter())
        .zip(member_ids.iter())
    {
        let (tool, arguments) = split_tool_call(&call.fn_name, &call.args)?;
        owned.push((
            *member,
            *child,
            format!("c{}", call.vm),
            tool,
            arguments,
        ));
    }
    let members: Vec<pi_durable::tasks::tool::NestedMember> = owned
        .iter()
        .map(|(member, child, key, tool, arguments)| {
            pi_durable::tasks::tool::NestedMember {
                member_document_id: *member,
                child: *child,
                key,
                name: tool,
                arguments,
            }
        })
        .collect();
    writes.extend(nested_member_writes(&members, live, task, call_id)?);
    Ok(writes)
}

/// `begin` 帧：脚本 + 确定性参数 + **结构化工具面** + namespace / 声明预算 / 能力位。
/// `deliveries` 只在拒载重放路径给（`begin(deliveries)`）。
fn begin_frame(
    request: &ToolRunRequest,
    params: &RunParams,
    remaining_ms: i64,
    deliveries: Option<Vec<Value>>,
) -> Value {
    let mut frame = json!({
        "type": "begin",
        "run": request.call_id,
        "code": params.code,
        "startedAt": params.started_at,
        "seed": params.seed,
        "budgets": { "deadlineMs": remaining_ms },
    });
    if let Some(deliveries) = deliveries {
        frame["deliveries"] = json!(deliveries);
    }
    frame_with_face(&mut frame, &params.face);
    frame
}

/// 把启动面快照写进 `begin` / `loadSnapshot` 帧（两份帧的字段必须同形：快照里按名字引用的
/// host function 才与恢复时的面一致）。
fn frame_with_face(frame: &mut Value, face: &FaceSnapshot) {
    frame["tools"] = json!(face.tools);
    frame["namespaces"] = json!(face.namespaces);
    frame["declarations"] = face.declarations.clone();
    frame["capabilities"] = face.capabilities.clone();
}

/// park 在一批 nested 上（policy `allSettled`：全终态才醒，错误也是一次交付）。
fn wait_park(on: &[Id]) -> ToolRun {
    ToolRun::Park {
        park: json!({
            "kind": "wait",
            "on": on,
            "policy": "allSettled",
            "checkpoint": { "phase": "codemode" },
        }),
        details: None,
        diagnostics: None,
    }
}

/// VM 调用 → (工具名, 工具实参)。`fn` 是 `tools.<name>`；实参取 VM args 的第一个
/// （脚本按 `tools.read({...})` 的形状调用）；不是对象也照传 —— 工具自己的 validate
/// 会拒，错误结果回脚本（「不可用 / 不合法」也是一次调用，不是宿主异常）。
fn split_tool_call(fn_name: &str, args: &Value) -> Result<(String, Value), String> {
    let Some(tool) = fn_name.strip_prefix("tools.") else {
        return Err(format!(
            "codemode VM called a non-tool host function {fn_name:?}"
        ));
    };
    let arguments = args
        .as_array()
        .and_then(|items| items.first().cloned())
        .unwrap_or(Value::Null);
    Ok((tool.to_string(), arguments))
}

/// divergence 比对（§7.4）：恢复后的 open calls 与 run 文档的映射必须逐项一致
/// （VM call id / 函数名 / 实参）。
fn check_calls_match(vm: &VmState, open_calls: &[OpenCall]) -> Result<(), Attempt> {
    if vm.calls.len() != open_calls.len() {
        return Err(Attempt::fatal(format!(
            "codemode run diverged: restored {} open calls, run doc has {}",
            vm.calls.len(),
            open_calls.len()
        )));
    }
    for (call, open) in vm.calls.iter().zip(open_calls) {
        let same = call.vm == open.vm && call.fn_name == open.fn_name && call.args == open.args;
        if !same {
            return Err(Attempt::fatal(format!(
                "codemode run diverged: restored call {} ({}) != run doc call {} ({})",
                call.vm, call.fn_name, open.vm, open.fn_name
            )));
        }
    }
    Ok(())
}

/// settle 帧的 value：成功 = 程序可读值（`structuredOutput`；schema-less 工具的
/// 有界输出）；失败 = `{message}`（诊断的第一条，回脚本当 rejection 值）。
fn settle_value(result: &NestedToolExecutionResult) -> Value {
    if result.is_error {
        let message = result
            .diagnostics
            .iter()
            .find_map(|d| d.get("message").and_then(Value::as_str))
            .unwrap_or("tool error")
            .to_string();
        json!({ "message": message })
    } else {
        result.structured_output.clone().unwrap_or(Value::Null)
    }
}

/// done 的 outcome：`exit()` 的正常提前结束要留痕（不是 threw）；`dropped` 是脚本
/// 结束时仍未 await 的 open call —— 它们从未被准入成 nested 任务，但要按 ownership
/// 交代（任务机器在同一批结算里会 abort-mark 任何在世 descendant，票 §6.3）。
fn done_outcome(vm: &VmState) -> Value {
    let mut outcome = json!({ "status": "done", "value": vm.value.clone() });
    if vm.exited {
        outcome["exited"] = json!(true);
    }
    if !vm.dropped.is_empty() {
        outcome["dropped"] = json!(vm.dropped);
    }
    outcome
}

/// done 的结果：缓冲 output + 返回值（模型只看见脚本输出，票 §4.8 的完整输出
/// 格式是阶段 3；2a 是「output 行 + JSON 序列化的返回值」）。
fn done_result(vm: &VmState) -> ToolExecutionResult {
    let mut text = output_text(&vm.output);
    if let Some(value) = &vm.value {
        if let Ok(rendered) = serde_json::to_string(value) {
            if rendered != "null" {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&rendered);
            }
        }
    }
    ToolExecutionResult::text(text)
}

/// threw 的结果：缓冲 output + 脚本错误 + dropped 摘要。
fn threw_result(vm: &VmState) -> ToolExecutionResult {
    let mut text = output_text(&vm.output);
    let message = vm
        .error
        .as_ref()
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("script threw");
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&format!("codemode script threw: {message}"));
    if !vm.dropped.is_empty() {
        text.push_str(&format!(" (dropped calls: {:?})", vm.dropped));
    }
    ToolExecutionResult::error(text)
}

fn error_result(code: &str, message: &str) -> ToolExecutionResult {
    ToolExecutionResult::error_with_code(code, format!("codemode run failed: {message}"))
}

/// 缓冲 output（text/console 行）拼成一段文本。
fn output_text(output: &[Value]) -> String {
    output
        .iter()
        .filter_map(|line| line.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 从 durable 任务 id 派生 seed（splitmix64）：同一任务的每次 fresh begin 得到
/// 同一 seed（重试不换随机序列），跨任务不同；不用墙钟 / pid（票 §6 的身份规矩）。
fn derive_seed(task: Id) -> u64 {
    let mut z = (task as u64).wrapping_add(0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

/// `state` / `error` 帧的解析（协议 §2）。形状不对 = 协议错误（Fatal）。
fn parse_state_frame(frame: &Value) -> Result<FrameOutcome, Attempt> {
    match frame.get("type").and_then(Value::as_str) {
        Some("state") => Ok(FrameOutcome::State(Box::new(VmState {
            state: frame
                .get("state")
                .and_then(Value::as_str)
                .ok_or_else(|| Attempt::fatal(format!("state frame has no state: {frame}")))?
                .to_string(),
            calls: parse_vm_calls(frame.get("calls"))?,
            fuel_used: frame.get("fuelUsed").and_then(Value::as_i64).unwrap_or(0),
            output: frame
                .get("output")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            value: frame.get("value").cloned().filter(|v| !v.is_null()),
            exited: frame.get("exited").and_then(Value::as_bool).unwrap_or(false),
            error: frame.get("error").cloned().filter(|v| !v.is_null()),
            dropped: frame
                .get("dropped")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default(),
            store_writes: frame
                .get("storeWrites")
                .cloned()
                .unwrap_or_else(docs::empty_store_writes),
            deadline: frame.get("deadline").and_then(Value::as_i64),
        }))),
        Some("error") => Ok(FrameOutcome::Error {
            code: frame
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("host_error")
                .to_string(),
            message: frame
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("codemode host reported an error")
                .to_string(),
        }),
        other => Err(Attempt::fatal(format!(
            "codemode host frame is not state/error: {other:?} ({frame})"
        ))),
    }
}

fn parse_vm_calls(value: Option<&Value>) -> Result<Vec<VmCall>, Attempt> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .map(|call| {
            Ok(VmCall {
                vm: call
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| Attempt::fatal(format!("open call has no id: {call}")))?,
                fn_name: call
                    .get("fn")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Attempt::fatal(format!("open call has no fn: {call}")))?
                    .to_string(),
                args: call.get("args").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

fn parse_snapshot(frame: &Value) -> Result<SnapshotData, Attempt> {
    let bad = |what: &str| Attempt::fatal(format!("snapshotData frame has no {what}: {frame}"));
    Ok(SnapshotData {
        payload_b64: frame
            .get("payloadB64")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("payloadB64"))?
            .to_string(),
        bytes: frame
            .get("bytes")
            .and_then(Value::as_i64)
            .ok_or_else(|| bad("bytes"))?,
        sha256: frame
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("sha256"))?
            .to_string(),
        deliveries: frame
            .get("deliveries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        open_calls: parse_vm_calls(frame.get("openCalls"))?,
        fuel_used: frame.get("fuelUsed").and_then(Value::as_i64).unwrap_or(0),
        output: frame
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        store_writes: frame
            .get("storeWrites")
            .cloned()
            .unwrap_or_else(docs::empty_store_writes),
        // snapshotData 也报 deadline（面向「快照比 begin 更晚」的路径；只用于第一次提交前的
        // 交叉校验，run 文档的 deadline 已经在窗口 0 定形）。
        deadline: frame.get("deadline").and_then(Value::as_i64),
    })
}

// ── ToolBackend：codemode 进状态机，其余原样转内层 ──────────────────────────

#[async_trait]
impl ToolBackend for CodeModeBackend {
    fn replay(&self, tool: &str) -> Replay {
        // codemode 是 replay-safe（票 §4.1）：崩溃在 execute 中途时整个驱动从已提交
        // 文档重放（fresh begin / loadSnapshot + 重 settle），不丢也不重发副作用。
        if tool == CODEMODE_TOOL {
            Replay::Safe
        } else {
            self.inner.replay(tool)
        }
    }

    fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        self.inner.resolve(name)
    }

    fn validate(&self, tool: &ResolvedTool, arguments: &Value) -> Result<Value, String> {
        if tool.name == CODEMODE_TOOL {
            if arguments.get("code").and_then(Value::as_str).is_none() {
                return Err("codemode requires a string `code` argument".to_string());
            }
            return Ok(arguments.clone());
        }
        // #161 阶段 4：`models.*` 内部工具的参数形状（票 §4.9）。provider 能力是执行期的事，
        // 这里只拒「连形状都不对」的调用 —— 与上游 `ModelCallParameters` 同形。
        if crate::codemode::models::is_model_tool(&tool.name) {
            if !arguments.get("model").is_some_and(Value::is_object) {
                return Err(format!(
                    "{} expects `model` as an object {{ provider, id }}",
                    tool.name
                ));
            }
            if !arguments.get("context").is_some_and(Value::is_object) {
                return Err(format!("{} expects `context` as an object", tool.name));
            }
            return Ok(arguments.clone());
        }
        self.inner.validate(tool, arguments)
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        if request.tool == CODEMODE_TOOL {
            return self.drive(request).await;
        }
        // #161 阶段 4：模型内部工具在这里结算成**真实工具错误**（票 §4.9）：本仓没有按模型
        // 类型解析的 catalog / provider 面，所以不发给任何 provider、不伪造 structuredOutput。
        // 给诊断打 `unsupported_capability`，而不是笼统的 `tool_error`。
        if crate::codemode::models::is_model_tool(&request.tool) {
            return Ok(ToolRun::Result(ToolExecutionResult::error_with_code(
                "unsupported_capability",
                crate::codemode::models::unsupported_message(&request.tool),
            )));
        }
        self.inner.execute(request).await
    }

    async fn cancel(
        &self,
        tool: &str,
        arguments: &Value,
        checkpoint: Option<Value>,
    ) -> Result<(), String> {
        if tool == CODEMODE_TOOL {
            // 没有跨 invocation 的外部工作可清：宿主进程每次 invocation 现起现死
            //（随这次调用一起被 Drop / PDEATHSIG 收掉）；在飞的 owned nested 由
            // abort 级联按各自 onAbort 收敛（mark 由任务机器落）。
            return Ok(());
        }
        self.inner.cancel(tool, arguments, checkpoint).await
    }

    async fn after_tool(&self, tool: &str, result: ToolExecutionResult) -> ToolExecutionResult {
        self.inner.after_tool(tool, result).await
    }

    fn callable(&self, conversation: Id) -> Option<Vec<pi_durable::harness::registry::ToolDecl>> {
        self.inner.callable(conversation)
    }
}

// ── 占位工具（`ToolSet` 的注册面） ────────────────────────────────────────

/// `codemode` 在 `ToolSet` 里的占位实现：只提供 schema（模型可见的声明）。
/// 真执行**必须**走 [`CodeModeBackend`] 的状态机 —— 这个实现被调到就是绕过了
/// codemode 驱动（负向哨兵：结果文本点名它）。
pub struct CodemodeStubTool {
    schema: pi_ai::Tool,
}

impl CodemodeStubTool {
    pub fn arc() -> Arc<dyn pi_ai::tool::AgentTool> {
        Arc::new(Self {
            schema: pi_ai::Tool {
                name: CODEMODE_TOOL.to_string(),
                description: "Run a JavaScript script (Code Mode). The script can call the \
                    conversation's tools via `tools.<name>(...)`; only the script's output is \
                    returned. Durable across restarts."
                    .to_string(),
                parameters: pi_ai::types::Schema::new(json!({
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "The JavaScript source. Top-level await is allowed; \
                                return a value to end the run."
                        }
                    },
                    "required": ["code"],
                })),
                constrained_sampling: None,
            },
        })
    }
}

#[async_trait]
impl pi_ai::tool::AgentTool for CodemodeStubTool {
    fn schema(&self) -> &pi_ai::Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        CODEMODE_TOOL
    }

    async fn execute(
        &self,
        _id: &str,
        _params: Value,
        _signal: tokio_util::sync::CancellationToken,
        _on_update: Arc<dyn Fn(pi_ai::tool::ToolResultPartial) + Send + Sync>,
    ) -> Result<pi_ai::tool::AgentToolResult, pi_ai::tool::AgentError> {
        // 负向哨兵（票 §10.3 ② 的另一半）：生产路径必须经 CodeModeBackend 的状态机
        //（嵌套 pi.tool + 原子提交）；这个占位被调到 = 路由丢了。
        Ok(pi_ai::tool::AgentToolResult::text(
            "codemode must run through the CodeModeBackend driver (#161 2a); \
                this stub execution means the routing was bypassed",
        ))
    }
}
