//! #159 ②：`pi.ext` 的生产提交线 —— 真 `AppState` / 真 `Session` / 真扩展进程 / 真 SQLite。
//!
//! 判据（票面第 2 条）：
//!
//! 1. 扩展改状态 → 库里**恰好一条** `pi.ext` 文档提交，值 `{version,state}`，且与本次
//!    `pi.tool-result` **同一个 commit**（`pi.ext` 的 `createdAt == result` 的 `commit_seq`）；
//! 2. 同一调用 id 重放 → `replayed`，文档 revision / entry 条数都不涨；
//! 3. `kill -9` 扩展进程 + 丢掉宿主内存后重开 → 扩展读到的是**已提交**的 `pi.ext`；
//! 4. 装 / 卸 / 禁用 / 熔断的 `pi.extension` 审计**不进**会话域（库里 0 条）。
//!
//! 为什么不是「起 `nous-app` 再发一轮 HTTP」：生产 agent 的工具表里还没有扩展工具
//! （那根线属于 #159 第 3 条 / `nestedTools`），HTTP 上没有「调一次扩展工具」的入口。
//! 这里用的是 `main` 调的**同一个装配函数**（`extensions::assemble_extensions_with`），
//! 宿主 `Session` 与扩展进程都是真的，只是把「触发一次调用」放在进程内 —— 装配线本身
//! 没有被判据复制成第二份。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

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
            "nous-pi-ext-{tag}-{}-{:?}",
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
                "summary": "#159 ② 判据载体", "category": "sample"
            })
            .to_string(),
        )
        .unwrap();
        Self {
            db: base.join("nous.db"),
            base,
        }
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
                "hash": hash, "builtFrom": "t159", "buildMachine": "container",
                "protocol": 4,
                "triple": format!("{}-unknown-linux-gnu", std::env::consts::ARCH)
            })
            .to_string(),
        )
        .unwrap();
    }

    /// 生产装配：与 `main` 同一个函数；只关掉 uid 隔离（判据跑在 root 下，临时目录对
    /// 降权后的 uid 不可读 —— 那是测试环境的事实，不是生产配置）。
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
        session.create_conversation(json!({ "name": "pi-ext-criterion" })),
    )
    .expect("create conversation");
    created["id"].as_i64().expect("conversation id")
}

fn state_address(conversation: i64) -> Value {
    json!({
        "kind": "pi.ext",
        "scope": { "kind": "conversation", "conversationId": conversation },
        "key": "tool",
    })
}

fn find_state_doc(storage: &Storage, conversation: i64) -> Value {
    storage
        .find_document(&state_address(conversation), DocumentPoint::Current)
        .expect("find pi.ext")
        .expect("pi.ext 文档必须存在")
}

fn state_value(storage: &Storage, conversation: i64) -> Value {
    let record = find_state_doc(storage, conversation);
    let id = record["id"].as_i64().expect("pi.ext id");
    storage
        .materialize(id, DocumentPoint::Current)
        .expect("materialize")
        .expect("pi.ext value")
        .value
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

#[test]
fn pi_ext_state_and_tool_result_share_one_commit_and_survive_restart() {
    let binary = sample_ext_bin();
    let sandbox = Sandbox::new("commit");
    sandbox.install(&binary);

    let state = sandbox.open();
    let runtime = state.ext().cloned().expect("extension runtime");
    assert_eq!(
        runtime.state_of("tool").map(|state| state.as_str()),
        Some("normal"),
        "样例扩展要先真装载起来，判据才算数（names={:?}）",
        runtime.names()
    );
    let conversation = create_conversation(&state);

    let outcome = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k", "next": { "n": 1 } }),
            conversation,
            Some(4001),
        )
        .expect("write state");
    let receipt = outcome.receipt.expect("tool receipt");
    assert!(!receipt.replayed, "第一次不是重放");

    let storage = Storage::open_read_only(&sandbox.db).expect("read-only storage");
    let record = find_state_doc(&storage, conversation);
    let doc_id = record["id"].as_i64().expect("pi.ext id");
    let doc_seq = record["createdAt"].as_i64().expect("pi.ext createdAt");
    assert_eq!(
        doc_seq, receipt.commit_seq,
        "pi.ext 文档必须与 tool-result 落在同一个 commit"
    );
    assert_eq!(
        state_value(&storage, conversation),
        json!({ "version": 1, "state": { "n": 1 } }),
        "pi.ext 是全量 `{{version,state}}`（不是 delta）"
    );
    let (result, result_seq) = storage
        .entry(receipt.entry_id)
        .expect("entry")
        .expect("tool-result entry");
    assert_eq!(result["kind"], json!("pi.tool-result"));
    assert_eq!(result["data"]["call"], json!(4001));
    assert_eq!(result_seq, receipt.commit_seq, "result 的 seq 就是这次提交");
    assert_eq!(
        storage.revisions(doc_id).expect("revisions").len(),
        1,
        "一次状态推进只该有一条 revision"
    );
    assert_eq!(call_results(&storage, conversation, 4001), 1);
    assert_eq!(
        entries(&storage, conversation)
            .into_iter()
            .filter(|entry| entry.get("kind").and_then(Value::as_str) == Some("pi.extension"))
            .count(),
        0,
        "装 / 卸 / 禁用 / 熔断的 pi.extension 审计不进会话回放域（C5 #148 决定 4）"
    );

    // 同一调用 id 重放：不涨版本、不落第二条（幂等键 `(会话, call)` 走 Session 后仍成立）。
    let replay = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k", "next": { "n": 99 } }),
            conversation,
            Some(4001),
        )
        .expect("replay");
    assert!(replay.replayed, "同一调用 id 必须命中既有提交");
    let replay_receipt = replay.receipt.expect("replay receipt");
    assert_eq!(replay_receipt.entry_id, receipt.entry_id, "回执复用同一条 result");
    assert_eq!(replay_receipt.commit_seq, receipt.commit_seq, "commit_seq 不涨");
    let storage = Storage::open_read_only(&sandbox.db).expect("read-only storage");
    assert_eq!(
        state_value(&storage, conversation),
        json!({ "version": 1, "state": { "n": 1 } }),
        "重放不许改已提交状态"
    );
    assert_eq!(
        storage.revisions(doc_id).expect("revisions").len(),
        1,
        "重放不许涨 revision"
    );
    assert_eq!(call_results(&storage, conversation, 4001), 1, "重放不许落第二条");

    // kill -9 扩展进程 + 丢掉宿主内存（Runtime / Session 全部重开）：状态只能来自已提交的库。
    let pid = runtime.pid_of("tool").expect("扩展进程在");
    let killed = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill -9");
    assert!(killed.success(), "kill -9 {pid} 失败");
    drop(runtime);
    drop(state);

    let state = sandbox.open();
    let runtime = state.ext().cloned().expect("second runtime");
    assert_eq!(
        runtime.state_of("tool").map(|state| state.as_str()),
        Some("normal"),
        "第二代要重新装上（进程状态归零，提交状态仍在）"
    );
    let resumed = runtime
        .call_tool_with_id(
            "tool",
            "state_echo",
            json!({ "decisionKey": "k" }),
            conversation,
            Some(4002),
        )
        .expect("resume");
    let decision: Value = serde_json::from_str(&resumed.result_text).expect("decision json");
    assert_eq!(
        decision["committed"],
        json!({ "version": 1, "state": { "n": 1 } }),
        "kill -9 之后扩展读到的是已提交的 pi.ext，不是内存"
    );
    assert_eq!(
        call_results(&Storage::open_read_only(&sandbox.db).unwrap(), conversation, 4002),
        1,
        "续跑是一条新调用，正常落一条 result"
    );
}
