//! #159 判据：`beforeProviderRequest` 在**真 provider 适配器**（`ProviderBackend`）下
//! 生效 —— 扩展改过的 body 真的送到 provider（假 provider 校验收到的消息数组）。
//!
//! 进程外扩展是 `exts/hooks` 的真进程（mode=replaceBody：beforeProviderRequest 在
//! `payload.messages` 前插一条 marker）。载体与 `extension_runtime_endpoints.rs` 同一条：
//! `cargo build -p exts-hooks` 编出产物，锚点 `CARGO_BIN_EXE_nous-app` 同目录取 sibling。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nous_sessions::turn::{HarnessTurnDriver, TurnRequest, TurnRuntime, TurnDriver};
use pi_ai::provider::{Provider, SimpleStreamOptions};
use pi_ai::tool::AgentTool;
use pi_ai::{AssistantMessageEventStream, Context, Model};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation_hooks::GenerationHookRegistry;
use pi_durable::StorageWrite;
use serde_json::{json, Value};

/// 样例扩展二进制（与 judge.sh 同一条生产路径）。
fn sample_bin() -> PathBuf {
    let lock = std::env::temp_dir().join("nous-p159-build.lock");
    while std::fs::create_dir(&lock).is_err() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent() // crates/Nous/Server
        .and_then(|p| p.parent()) // crates
        .and_then(|p| p.parent()) // 仓根
        .expect("仓根");
    let built = Command::new("cargo")
        .args(["build", "--quiet", "-p", "exts-hooks", "--bin", "exts-hooks"])
        .current_dir(&root)
        .stdout(Stdio::null())
        .output()
        .expect("cargo build 样例扩展");
    let _ = std::fs::remove_dir(&lock);
    assert!(built.status.success(), "样例扩展编译失败");
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let path = target.join("debug").join("exts-hooks");
    assert!(path.exists(), "样例扩展二进制不存在：{}", path.display());
    path
}

/// 记录每次请求收到的 Context 消息数组的 provider（包 FauxProvider）。
struct RecordingProvider {
    inner: Arc<dyn Provider>,
    /// 每次 `stream_simple` 收到的 messages（JSON 形态，按调用序）。
    captured: Arc<Mutex<Vec<Value>>>,
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for RecordingProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn models(&self) -> &[Model] {
        self.inner.models()
    }
    async fn stream_simple(
        &self,
        model: &Model,
        ctx: &Context,
        opts: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.captured.lock().unwrap().push(
            serde_json::to_value(&ctx.messages).expect("context 消息可序列化"),
        );
        self.inner.stream_simple(model, ctx, opts).await
    }
}

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("nous-p159-{tag}-{}.sqlite", std::process::id()));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 装一份 hooks 样例扩展的运行时（真进程；probe mode=replaceBody）。
fn ext_runtime(mode: &str) -> Arc<library_extend::Runtime> {
    let root = std::env::temp_dir().join(format!("nous-p159-ext-{}-{}", mode, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let exts = root.join("exts/hooks");
    let artifacts = root.join("artifacts");
    let probe = root.join("probe");
    for dir in [&exts, &artifacts, &probe] {
        std::fs::create_dir_all(dir).expect("mkdir");
    }
    std::fs::write(
        exts.join("nous.json"),
        json!({
            "name": "hooks", "version": "0.1.0", "protocol": 4,
            "file": "exts-hooks", "entry": "exts-hooks",
            "sections": [{ "key": "hooks", "tag": "hooks" }],
            "handles": ["probe"],
            "hooks": ["beforeProviderRequest"]
        })
        .to_string(),
    )
    .expect("写清单");
    std::fs::write(probe.join("mode"), mode).expect("写 mode");
    let bin = sample_bin();
    let target = artifacts.join("exts-hooks");
    std::fs::copy(&bin, &target).expect("拷产物");
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755));
    let bytes = std::fs::read(&target).expect("读产物");
    let meta = json!({
        "hash": library_extend::sha256::hex(&bytes),
        "builtFrom": "test", "buildMachine": "test", "protocol": 4,
        "triple": "x86_64-unknown-linux-gnu",
    });
    std::fs::write(
        artifacts.join("exts-hooks.json"),
        serde_json::to_string_pretty(&meta).expect("meta"),
    )
    .expect("写元数据");

    let mut config = library_extend::RuntimeConfig::new(
        exts.parent().expect("exts 根"),
        artifacts.clone(),
    );
    config.handles.insert("probe".to_string(), library_extend::HandleValue::dir(probe));
    let runtime = library_extend::Runtime::new(config);
    let _ = runtime.start_all();
    assert!(runtime.names().contains(&"hooks".to_string()), "样例扩展装载成功");
    runtime
}

#[tokio::test]
async fn p159_before_provider_request_reaches_the_real_provider_adapter() {
    let path = temp_db("body");
    let session = Arc::new(Session::open(&path).unwrap());
    // submission + user entry（prepare 要读提交；形状照 generation_task.rs 的 seed_base）。
    let committed_seed = session
        .commit(
            vec![
                StorageWrite::Conversation(json!({ "id": 1 })),
                StorageWrite::Entry(json!({
                    "id": 5,
                    "conversationId": 1,
                    "kind": "pi.user",
                    "model": [{ "role": "user", "content": "ping", "timestamp": 0 }],
                })),
                StorageWrite::Submission(json!({
                    "id": 7,
                    "conversationId": 1,
                    "type": "input",
                    "status": "placed",
                    "entry": 5,
                })),
            ],
            CommitOptions::default(),
        )
        .await;

    // 假 provider：脚本答一句 "ok"，同时记下每次请求收到的消息数组。
    let inner = pi_ai::providers::faux::FauxProvider::new({
        let script = pi_ai::providers::faux::FauxScript::new();
        script.append_responses(vec![pi_ai::providers::faux::FauxStep::text("ok")]);
        script
    });
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let providers: Arc<dyn Provider> = Arc::new(RecordingProvider {
        inner,
        captured: captured.clone(),
        calls: AtomicUsize::new(0),
    });

    // 进程外扩展（真进程，mode=replaceBody）+ 真 provider 适配器。
    let ext = ext_runtime("replaceBody");
    let hooks: Arc<dyn GenerationHookRegistry> = ext.generation_hooks();
    let model = providers.models()[0].clone();
    let driver = Arc::new(HarnessTurnDriver::new(
        session.clone(),
        TurnRuntime {
            providers,
            tools: Arc::new(nous_sessions::turn::ToolSet::new()),
            clock: nous_server::clock::system_clock(),
            generation_hooks: Some(hooks),
        },
    ));

    let outcome = driver
        .run(TurnRequest {
            conversation: 1,
            submission: 7,
            entry_id: 0,
            live: 0,
            model: model.clone(),
            context: Context::new(Vec::new()),
            attempt: 1,
            prefill: None,
        })
        .await
        .expect("一轮跑完");

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 1, "模型请求恰好一次");
    eprintln!("DEBUG captured: {captured:?}");
    let messages = captured[0]
        .as_array()
        .expect("消息数组");
    assert_eq!(
        messages[0]["content"],
        json!("[body-replaced-by-hooks]"),
        "beforeProviderRequest 改过的 body 真的送到了 provider（真适配器下生效）"
    );
    assert!(
        messages.iter().any(|m| m["content"] == json!("ping")),
        "原消息仍在：{messages:?}"
    );
}
