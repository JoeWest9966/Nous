//! 票 #136（A3）生产侧判据：真 `Provider` 经 [`ProviderBackend`] 驱动 `pi.generation` 任务。
//!
//! 接缝就是票面点名的 `TurnRuntime.providers` 注入点：这里塞一个**数请求次数**的包装 provider，
//! 走的是与生产同一份 `pi.generation` TaskSpec + `ProviderBackend` + 真 SQLite。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use pi_ai::provider::{Provider, SimpleStreamOptions};
use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::tool::AgentTool;
use pi_ai::{AssistantMessageEventStream, Context, Model};
use pi_durable::harness::clock::Clock;
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::generation::{self, GenerationInput};
use pi_durable::{StorageWrite};
use nous_sessions::generation_backend::ProviderBackend;
use nous_sessions::turn::TurnRuntime;
use serde_json::json;

#[derive(Debug)]
struct TickingClock;
#[async_trait]
impl Clock for TickingClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
    async fn wait_until(&self, at_ms: u64) {
        let now = self.now_ms();
        if at_ms > now {
            tokio::time::sleep(std::time::Duration::from_millis(at_ms - now)).await;
        }
    }
}

/// 数请求次数的 provider 包装。
struct CountingProvider {
    inner: Arc<dyn Provider>,
    calls: Arc<AtomicU64>,
}

#[async_trait]
impl Provider for CountingProvider {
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
        self.inner.stream_simple(model, ctx, opts).await
    }
}

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-a3-adapter-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

#[tokio::test]
async fn a3_provider_backend_answers_and_counts_exactly_one_request() {
    let path = temp_db("answer");
    let session = Arc::new(Session::open(&path).unwrap());
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": 1 }))],
            CommitOptions::default(),
        )
        .await
        .unwrap();
    let submitted = pi_durable::session::commands::submit_message(
        &session,
        pi_durable::session::commands::SubmitRequest {
            conversation: 1,
            content: json!("hello"),
            request_id: Some("a3-adapter-1".into()),
        },
        &pi_durable::actor::Actor::system("nous-app"),
    )
    .await
    .unwrap();

    let faux = FauxProvider::new(FauxScript::new().with_text("hi from the generation task"));
    let calls = Arc::new(AtomicU64::new(0));
    let counting: Arc<dyn Provider> = Arc::new(CountingProvider {
        inner: faux.clone(),
        calls: calls.clone(),
    });
    let tools: Arc<BTreeMap<String, Arc<dyn AgentTool>>> = Arc::new(BTreeMap::new());
    let runtime = TurnRuntime {
        providers: counting,
        tools,
        clock: Arc::new(TickingClock),
    };
    let backend = Arc::new(ProviderBackend::new(
        session.clone(),
        runtime,
        faux.default_model().clone(),
        100,
        1,
        1,
        100,
        None,
        Vec::new(),
        None,
    ));
    let input = GenerationInput {
        conversation: 1,
        live: 100,
        inputs: vec![],
        submission: submitted.submission_id,
        entry_id: 1000,
        model: json!({ "provider": "faux", "modelId": "echo" }),
        attempt: 1,
        prefill: None,
        actor: None,
    };
    let outcome = generation::run_generation(
        session.clone(),
        Arc::new(TickingClock) as Arc<dyn Clock>,
        backend,
        input,
    )
    .await
    .unwrap();

    assert_eq!(outcome.outcome["status"], json!("completed"));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "一条用户消息只发一次模型请求");

    drop(session);
    let storage = pi_durable::Storage::open_read_only(&path).unwrap();
    let page = storage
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
        .unwrap();
    let assistants: Vec<_> = page
        .items
        .iter()
        .filter(|entry| entry["kind"] == json!("pi.assistant"))
        .collect();
    assert_eq!(assistants.len(), 1, "一轮一条 assistant entry");
    assert_eq!(assistants[0]["reason"], json!("done"));
    assert_eq!(
        assistants[0]["model"][0]["content"][0]["text"],
        json!("hi from the generation task")
    );
}
