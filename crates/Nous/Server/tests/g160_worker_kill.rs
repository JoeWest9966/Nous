//! #160 G：扩展 worker kill -9 全矩阵格（Server 层，真进程、真 kill）。
//!
//! 票面 G 的杀法后两格，落在这里（`exts/*` 真进程 + 真 `kill -9`）：
//!
//! - **扩展 worker kill -9（调用中）**：`echo` 带 `delayMs` 挂在调用中，杀 worker →
//!   宿主调用失败，库里**零**半状态（无 tool-result、无 pi.ext revision）；
//!   worker 由 `ensure_process` 换代后同一 call id 重发 → 副作用恰好一次。
//! - **引擎 + 扩展 worker 同时 kill -9**：杀 worker 的同帧丢掉宿主全部内存态（drop
//!   Runtime / AppState），重开后：崩溃前已提交的调用按幂等键**重放**（不重跑、不涨
//!   revision）；崩溃中未提交的调用重新执行（恰好一条结果）。
//!
//! 六条断言按格面对齐：①未提交调用续跑 ②已提交调用不重跑（replayed）③调用回执不丢
//! 不重 ④副作用恰好一次 ⑤无互相矛盾的半状态（pi.ext / entries / revisions 对账）
//! ⑥快照对账（两条只读连接 + `At(最后 revision)`）。
//!
//! 装配线与 `main` 同一个函数（`assemble_extensions_with`），只是关掉 uid 隔离
//! （判据跑在 root 下）；判据名带 `g160_` 前缀。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use nous_server::AppState;
use pi_durable::{DocumentPoint, EntryQuery, ScanOrder, Storage};
use serde_json::{json, Value};

fn workspace_root() -> PathBuf {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop(); // crates/Nous/Server
    root.pop(); // crates/Nous
    root.pop(); // crates
    root
}

/// 样例扩展 `exts-tool` 的二进制（问 cargo，不猜固定路径）。
fn sample_ext_bin() -> PathBuf {
    let built = Command::new("cargo")
        .args(["build", "--quiet", "-p", "exts-tool", "--bin", "exts-tool"])
        .current_dir(workspace_root())
        .output()
        .expect("cargo build exts-tool");
    assert!(
        built.status.success(),
        "样例扩展编译失败：{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let path = PathBuf::from(env!("CARGO_BIN_EXE_nous-app"))
        .parent()
        .expect("nous-app binary has a parent")
        .join("exts-tool");
    assert!(path.exists(), "样例扩展二进制不存在：{}", path.display());
    path
}

struct Sandbox {
    base: PathBuf,
    db: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "nous-g160w-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        for dir in ["exts/tool", "artifacts"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        std::fs::write(
            base.join("exts/tool/nous.json"),
            json!({
                "name": "tool", "version": "0.1.0", "protocol": 4,
                "file": "exts-tool", "entry": "exts-tool",
                "sections": [{ "key": "tools", "tag": "tools" }],
                "handles": [],
                "summary": "#160 G 判据载体", "category": "sample"
            })
            .to_string(),
        )
        .unwrap();
        Self { db: base.join("nous.db"), base }
    }

    fn install(&self, binary: &Path) {
        let target = self.base.join("artifacts/exts-tool");
        std::fs::copy(binary, &target).unwrap();
        let meta = Command::new("sha256sum").arg(&target).output().unwrap();
        let hash = String::from_utf8(meta.stdout)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        std::fs::write(
            self.base.join("artifacts/exts-tool.json"),
            json!({
                "hash": hash, "builtFrom": "t160g", "buildMachine": "container",
                "protocol": 4,
                "triple": format!("{}-unknown-linux-gnu", std::env::consts::ARCH)
            })
            .to_string(),
        )
        .unwrap();
    }

    /// 生产装配：与 `main` 同一个函数；只关掉 uid 隔离（测试跑在 root 下）。
    fn open(&self) -> Arc<AppState> {
        let db = self.db.to_string_lossy().to_string();
        let state = AppState::durable(&self.db).expect("open app state");
        nous_server::extensions::assemble_extensions_with(
            state,
            self.base.join("exts"),
            &db,
            |config| config.isolation.enabled = false,
        )
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn create_conversation(state: &Arc<AppState>) -> i64 {
    let session = state.durable_session().expect("durable session");
    let created = futures::executor::block_on(
        session.create_conversation(json!({ "name": "g160-worker-kill" })),
    )
    .expect("create conversation");
    created["id"].as_i64().expect("conversation id")
}

fn entries(storage: &Storage, conversation: i64) -> Vec<Value> {
    let query = EntryQuery {
        conversation_id: conversation,
        min_entry_id: None,
        max_entry_id: None,
        order: Some(ScanOrder::Ascending),
    };
    let page = storage
        .scan_entries(&query, 100_000, None)
        .expect("scan entries")
        .expect("scan not refused");
    page.items
}

fn call_results(storage: &Storage, conversation: i64, call: u64) -> usize {
    entries(storage, conversation)
        .into_iter()
        .filter(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some("pi.tool-result")
                && entry
                    .get("data")
                    .and_then(|data| data.get("call"))
                    .and_then(Value::as_u64)
                    == Some(call)
        })
        .count()
}

fn state_doc(storage: &Storage, conversation: i64) -> Option<Value> {
    storage
        .find_document(
            &json!({
                "kind": "pi.ext",
                "scope": { "kind": "conversation", "conversationId": conversation },
                "key": "tool",
            }),
            DocumentPoint::Current,
        )
        .expect("find pi.ext")
}

fn state_value(storage: &Storage, conversation: i64) -> Option<Value> {
    let record = state_doc(storage, conversation)?;
    let id = record["id"].as_i64().expect("pi.ext id");
    storage
        .materialize(id, DocumentPoint::Current)
        .expect("materialize")
        .map(|document| document.value)
}

fn state_revisions(storage: &Storage, conversation: i64) -> usize {
    match state_doc(storage, conversation) {
        Some(record) => {
            let id = record["id"].as_i64().expect("pi.ext id");
            storage.revisions(id).expect("revisions").len()
        }
        None => 0,
    }
}

/// ⑥：两条独立只读连接 materialize 同一份 `pi.ext` 必须一字不差。
fn assert_snapshot_reconciles(sandbox: &Sandbox, conversation: i64) {
    let a = state_value(&Storage::open_read_only(&sandbox.db).unwrap(), conversation);
    let b = state_value(&Storage::open_read_only(&sandbox.db).unwrap(), conversation);
    assert_eq!(a, b, "⑥ 两条只读连接读同一份 pi.ext 必须一致");
    if let Some(record) = state_doc(
        &Storage::open_read_only(&sandbox.db).unwrap(),
        conversation,
    ) {
        let id = record["id"].as_i64().expect("pi.ext id");
        let a = Storage::open_read_only(&sandbox.db).unwrap();
        let revisions = a.revisions(id).expect("revisions");
        let last = revisions.last().expect("至少一条 revision").0;
        let at_point = a
            .materialize(id, DocumentPoint::At(last))
            .unwrap()
            .map(|document| document.value);
        assert_eq!(
            a.materialize(id, DocumentPoint::Current).unwrap().map(|d| d.value),
            at_point,
            "⑥ Current == At(最后 revision)"
        );
    }
}

/// 格：扩展 worker kill -9（调用中）——零半状态，换代号重发恰好一次副作用。
#[test]
fn g160_worker_kill9_mid_call_leaves_no_half_state_and_the_call_is_repeatable() {
    let binary = sample_ext_bin();
    let sandbox = Sandbox::new("midcall");
    sandbox.install(&binary);

    let state = sandbox.open();
    let runtime = state.ext().cloned().expect("extension runtime");
    let conversation = create_conversation(&state);
    // 先拿 pid（同一个 runtime，不是第二代）。
    let pid = runtime.pid_of("tool").expect("扩展进程在");

    // 挂在调用中的慢工具（delayMs 60s，永远等不完）。
    let (tx, rx) = mpsc::channel();
    let call_runtime = runtime.clone();
    let conversation_id = conversation;
    let worker = std::thread::spawn(move || {
        let outcome = call_runtime.call_tool_with_id(
            "tool",
            "echo",
            json!({ "lines": 5, "delayMs": 60_000 }),
            conversation_id,
            Some(6001),
        );
        let _ = tx.send(());
        outcome
    });
    // 等调用真正进到扩展进程里（第一行 output 已发、宿主在等第二行）。
    std::thread::sleep(Duration::from_millis(800));

    // kill -9 扩展 worker。
    let killed = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill -9");
    assert!(killed.success(), "kill -9 {pid} 失败");
    let _ = rx.recv_timeout(Duration::from_secs(10));
    let result = worker.join().expect("join");
    // 调用以失败收场（worker 死了）——不许是「成功但没落库」的假象。
    assert!(result.is_err(), "worker 被 kill -9 后调用不该成功：{result:?}");

    // ⑤ 零半状态：无 tool-result、无 pi.ext、无 revision。
    {
        let storage = Storage::open_read_only(&sandbox.db).unwrap();
        assert_eq!(
            call_results(&storage, conversation, 6001),
            0,
            "⑤ 崩溃中的调用不许留半条 result"
        );
        assert!(state_doc(&storage, conversation).is_none(), "⑤ 没有半份 pi.ext");
    }
    // 引擎内存态也丢掉（宿主侧与下一格分开验证）。
    drop(runtime);
    drop(state);

    // ① 换代 worker + 同一 call id 重发：这次会真执行。
    let state = sandbox.open();
    let runtime = state.ext().cloned().expect("second runtime");
    let outcome = runtime
        .call_tool_with_id(
            "tool",
            "echo",
            json!({ "lines": 2, "delayMs": 0 }),
            conversation,
            Some(6001),
        )
        .expect("换代后重发成功");
    let receipt = outcome.receipt.expect("receipt");
    assert!(!receipt.replayed, "未提交过的调用重发是真执行");
    // ③/④ 副作用恰好一次：一条 result、且再重发一次也不涨。
    let storage = Storage::open_read_only(&sandbox.db).unwrap();
    assert_eq!(call_results(&storage, conversation, 6001), 1, "④ 恰好一条 result");
    assert_snapshot_reconciles(&sandbox, conversation);
    // ② 已终态的调用重发 = 重放：entry 与 commit_seq 都不动。
    let replay = runtime
        .call_tool_with_id(
            "tool",
            "echo",
            json!({ "lines": 2, "delayMs": 0 }),
            conversation,
            Some(6001),
        )
        .expect("replay");
    assert!(replay.replayed, "已提交的调用重发必须命中既有提交");
    let replay_receipt = replay.receipt.expect("replay receipt");
    assert_eq!(replay_receipt.entry_id, receipt.entry_id);
    assert_eq!(replay_receipt.commit_seq, receipt.commit_seq, "② commit_seq 不涨");
    let storage = Storage::open_read_only(&sandbox.db).unwrap();
    assert_eq!(call_results(&storage, conversation, 6001), 1, "② 重放不落第二条");
}

/// 格：引擎 + 扩展 worker **同时** kill -9 —— 已提交的重放、未提交的续跑。
#[test]
fn g160_engine_and_worker_kill9_simultaneously_replay_committed_and_rerun_uncommitted() {
    let binary = sample_ext_bin();
    let sandbox = Sandbox::new("both");
    sandbox.install(&binary);

    // 崩溃前：一次已提交的 state_echo（写 pi.ext + result 同一 commit），
    // 一次挂在调用中的慢 echo（未提交）。
    let state = sandbox.open();
    let runtime = state.ext().cloned().expect("extension runtime");
    let conversation = create_conversation(&state);
    let committed = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k", "next": { "n": 1 } }),
            conversation,
            Some(7001),
        )
        .expect("committed call");
    assert!(!committed.replayed);
    let committed_receipt = committed.receipt.expect("committed receipt");
    {
        let storage = Storage::open_read_only(&sandbox.db).unwrap();
        assert_eq!(call_results(&storage, conversation, 7001), 1);
        assert_eq!(
            state_value(&storage, conversation),
            Some(json!({ "version": 1, "state": { "n": 1 } }))
        );
    }

    // 慢调用（未提交）挂在进程里。
    let (tx, rx) = mpsc::channel();
    let slow = {
        let runtime = runtime.clone();
        let conversation = conversation;
        std::thread::spawn(move || {
            let outcome = runtime.call_tool_with_id(
                "tool",
                "echo",
                json!({ "lines": 5, "delayMs": 60_000 }),
                conversation,
                Some(7002),
            );
            let _ = tx.send(());
            outcome
        })
    };
    std::thread::sleep(Duration::from_millis(800));

    // 同时杀：worker kill -9 + 宿主内存态全丢（Runtime / AppState drop）。
    let pid = runtime.pid_of("tool").expect("扩展进程在");
    let killed = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill -9");
    assert!(killed.success(), "kill -9 {pid} 失败");
    drop(runtime);
    drop(state);
    let _ = rx.recv_timeout(Duration::from_secs(10));
    let _ = slow.join().expect("join slow call");

    // 崩溃时刻的库：已提交的还在、未提交的零半状态。
    {
        let storage = Storage::open_read_only(&sandbox.db).unwrap();
        assert_eq!(call_results(&storage, conversation, 7001), 1, "③ 已提交的不丢");
        assert_eq!(call_results(&storage, conversation, 7002), 0, "⑤ 未提交的零半状态");
        assert_eq!(state_revisions(&storage, conversation), 1, "⑤ revision 不多不少");
    }

    // 重开（第二代宿主 + 换代 worker）。
    let state = sandbox.open();
    let runtime = state.ext().cloned().expect("second runtime");
    assert_eq!(
        runtime.state_of("tool").map(|state| state.as_str()),
        Some("normal"),
        "第二代重新装上"
    );

    // ② 已提交的调用：重放，不涨 revision、不落第二条。
    let replay = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k", "next": { "n": 99 } }),
            conversation,
            Some(7001),
        )
        .expect("replay committed");
    assert!(replay.replayed, "已提交调用必须命中幂等键");
    let replay_receipt = replay.receipt.expect("replay receipt");
    assert_eq!(replay_receipt.entry_id, committed_receipt.entry_id);
    assert_eq!(replay_receipt.commit_seq, committed_receipt.commit_seq);

    // ①/④ 未提交的调用：真执行，恰好一条 result；读到的是已提交的 pi.ext。
    let rerun = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k2" }),
            conversation,
            Some(7002),
        )
        .expect("rerun uncommitted");
    assert!(!rerun.replayed);
    let decision: Value = serde_json::from_str(&rerun.result_text).expect("decision json");
    assert_eq!(
        decision["committed"],
        json!({ "version": 1, "state": { "n": 1 } }),
        "① 换代 worker 读到的是已提交的 pi.ext，不是内存"
    );

    let storage = Storage::open_read_only(&sandbox.db).unwrap();
    assert_eq!(call_results(&storage, conversation, 7001), 1, "② 重放不落第二条");
    assert_eq!(call_results(&storage, conversation, 7002), 1, "④ 续跑恰好一条 result");
    assert_eq!(
        state_value(&storage, conversation),
        Some(json!({ "version": 1, "state": { "n": 1 } })),
        "② 重放不许改已提交状态"
    );
    assert_eq!(state_revisions(&storage, conversation), 1, "⑤ revision 不涨");
    assert_snapshot_reconciles(&sandbox, conversation);
    drop(state);
}
