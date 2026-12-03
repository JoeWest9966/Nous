//! **D6 #155 第一步：group commit 的前置基线**（数字进 `docs/bench-commit.md`）。
//!
//! 上游 `packages/durable/docs/group-commit.md` §1 的测法：一个 Harness、faux 模型、
//! MemoryStorage **每次调用注入一次往返延迟**、32 条并发会话 —— 4 ms 下 26.8 runs/s，
//! 0 ms 下 895 runs/s（CPU 天花板）。本库的对应物是：**一条 `Session`（一条写线）+ 32 条
//! 并发会话**，每条会话跑同样的「一次工具调用的 run」，往返延迟由
//! [`Storage::set_commit_latency`] 注入（本地 SQLite 没有网络往返，只能注入）。
//!
//! 为什么是这一条而不是 `commit_throughput.rs`：那个量的是**单次提交多少钱**（0.2 ms，
//! `docs/bench-commit.md`）。这一条量的是**一条写线每秒能跑几个 run** —— 中间还差两件事：
//! 一个 run 有几次提交、以及写线之外还剩多少 CPU。
//!
//! ## 跑法
//!
//! ```text
//! cargo test --release -p nous-sessions --test group_commit_bench -- --ignored --nocapture
//! NOUS_BENCH_DIR=/some/ext4/dir cargo test ...            # 改基准库落点（默认 /var/tmp）
//! ```
//!
//! 单独跑一条（三条延迟各一条测试，互不干扰）：
//!
//! ```text
//! cargo test --release -p nous-sessions --test group_commit_bench -- --ignored --nocapture zero
//! ```
//!
//! ## 为什么是 `#[ignore]`
//!
//! 同 `commit_throughput.rs`：墙上时间在共享机器上有噪声，钉进 `verify.sh` 只会变成假红或
//! 没有意义的预算。**测试产出数字，人来判**，判据写在这份文件与 `docs/bench-commit.md` 里。
//!
//! ## 它量什么，不量什么
//!
//! - 量：`runs/s`、单次提交中位数（同一条会话、无并发）、每次 run 的提交条数、
//!   run 墙钟的 p50/p95、写线占用率（提交总耗时 / 墙钟）。
//! - 不量：真实模型延迟（faux 是零延迟）、扩展 IPC（这一条完全不跑扩展）、真 fsync
//!   （基准库走 `synchronous=NORMAL`，前提条件由 `commit_throughput.rs` 的另一条钉着）。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pi_ai::providers::faux::{FauxProvider, FauxScript};
use pi_ai::tool::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use pi_ai::{Context as AiContext, Schema, Tool};
use pi_durable::session::publish::{Context as PublishContext, WatchEnd};
use pi_durable::session::{
    CommitObserver, CommitOptions, CommitPublication, ObserverRegistry, Session,
};
use pi_durable::{Storage, StorageWrite};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use nous_sessions::turn::{HarnessTurnDriver, TurnDriver, TurnRequest, TurnRuntime};

/// 并发会话数：与上游同条件（32）。
const CONVERSATIONS: usize = 32;
/// 每条会话跑几个 run。32 × 6 = 192 个 run；4 ms 那条约 7 秒，够采样又不至于占着机器。
const RUNS_PER_CONVERSATION: usize = 6;
/// 单次提交中位数采样条数（无并发，单独一段）。
const COMMIT_SAMPLES: usize = 40;
/// 注入的往返延迟（毫秒）。`0` = 不注入（本地 SQLite 的真实形状）。
const LATENCIES_MS: [u64; 3] = [0, 1, 4];
/// 生产节拍里「一次 run 的模型时间」（毫秒）。3-20 秒是线上常见区间，取低端（更不利）。
const MODEL_LATENCY_MS: u64 = 2_000;
/// 生产节拍里每条会话跑几个 run（32 × 3 × 2 秒 ≈ 6 秒墙钟）。
const PRODUCTION_RUNS: usize = 3;

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

/// 基准库要落在**真文件系统**上（`docs/pitfalls-from-pi.md` 的 S3：基准必须打印落点）。
/// `std::env::temp_dir()` 在不少机器上是 tmpfs，那里 `fsync` 是空操作。
fn bench_dir() -> std::path::PathBuf {
    let dir = std::env::var_os("NOUS_BENCH_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/var/tmp"));
    if dir.is_dir() {
        dir
    } else {
        std::env::temp_dir()
    }
}

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = bench_dir().join(format!(
        "nous-bench-group-commit-{tag}-{}.sqlite",
        std::process::id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

/// 判据用时钟：**十行夹具，不是第二份生产实现**（生产时钟只在 app 装配处，见
/// `docs/decisions.md` 2026-11-23）。partial 节拍闸读它，这里只需要「会走的表」。
#[derive(Debug)]
struct TickingClock;

#[async_trait]
impl pi_durable::harness::clock::Clock for TickingClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    async fn wait_until(&self, at_ms: u64) {
        let now = self.now_ms();
        if at_ms > now {
            tokio::time::sleep(Duration::from_millis(at_ms - now)).await;
        }
    }
}

/// 一个**零延迟、零 IO** 的 echo 工具：上游那条基线也是「一次工具调用」，工具本身不是
/// 被测对象。它只吐一帧进度（真实的 bash/read 也会吐），让 `ToolSlotPublisher` 那条
/// 节流路径被走到 —— 否则量出来的提交条数比线上少。
struct EchoTool {
    schema: Tool,
}

impl EchoTool {
    fn new() -> Self {
        Self {
            schema: Tool {
                name: "echo".to_string(),
                description: "echo the arguments back".to_string(),
                parameters: Schema(json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                })),
                constrained_sampling: None,
            },
        }
    }
}

#[async_trait]
impl AgentTool for EchoTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "echo"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        on_update(AgentToolResult::text("partial"));
        Ok(AgentToolResult::text(format!(
            "echo: {}",
            params.get("text").and_then(|value| value.as_str()).unwrap_or("")
        )))
    }
}

/// 数提交条数：**别的口子数不出来**（`Session` 不暴露提交计数），而 publication 恰好是
/// 「一次逻辑提交一条」。它同时是一致性检查：观察者在写线内被调，计数不会与落库脱节。
struct CountingObserver {
    commits: AtomicUsize,
}

impl CommitObserver for CountingObserver {
    fn advance(&self, _publication: &CommitPublication, _context: &PublishContext) {
        self.commits.fetch_add(1, Ordering::Relaxed);
    }

    fn end(&self, _end: &WatchEnd) {}
}

/// 分位数：**取实测样本，不插值**（`round((n-1)·fraction)`）。0.50 就是中位数。
///
/// 不取均值：WAL 的自动 checkpoint 会恰好落进某个窗口里（`docs/bench-commit.md` 的量法纪律第 1 条）。
fn percentile(mut values: Vec<f64>, fraction: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    if values.is_empty() {
        return f64::NAN;
    }
    let index = ((values.len() - 1) as f64 * fraction).round() as usize;
    values[index]
}

/// 一条延迟档的完整测量结果（打印 + 汇总）。
struct Row {
    /// 注入的存储往返延迟（毫秒）。
    latency_ms: u64,
    /// 注入的模型延迟（毫秒）：每个 run 之前等这么久，模拟「真模型在说话」。
    model_latency_ms: u64,
    runs: f64,
    wall_s: f64,
    runs_per_second: f64,
    commit_median_ms: f64,
    commits_per_run: f64,
    run_p50_ms: f64,
    run_p95_ms: f64,
    line_busy: f64,
}

/// 一条延迟档：**同一份库、同一条 Session**（一条写线），先量单次提交，再量 32 并发。
///
/// 顺序不是随便的：单次提交那条必须**在没有排队的时候**量，否则它量的是排队，不是往返。
async fn measure(latency_ms: u64, model_latency_ms: u64, runs_per_conversation: usize) -> Row {
    let tag = format!("lat{latency_ms}-model{model_latency_ms}");
    let path = temp_db(&tag);
    println!("… 基准库: {}", path.display());

    // 落定两秒再开量：上一档（上一个进程）留下的脏页回写会落进**这一档的第一个探针窗口**里。
    // 实测：紧跟满负荷那档跑 1 ms 档，单次提交中位数从 1.16 ms 变成 2.5-3.9 ms（同一档单独跑是
    // 1.16）。两秒是「让内核把上一档的 WAL 落完」，不是调结果 —— 它发生在任何计时之前。
    std::thread::sleep(Duration::from_secs(2));

    let mut storage = Storage::open(&path).expect("打开");
    storage.set_commit_latency(
        (latency_ms > 0).then(|| Duration::from_millis(latency_ms)),
    );
    let observers = ObserverRegistry::new();
    let counter = Arc::new(CountingObserver {
        commits: AtomicUsize::new(0),
    });
    let _observation = observers.attach(counter.clone());
    let session = Arc::new(Session::with_observers(storage, observers.clone()));

    // 32 条会话：一次提交建完（建会话不是被测对象，别算进采样）。
    let conversations: Vec<serde_json::Value> = (1..=CONVERSATIONS as i64)
        .map(|id| json!({ "id": id }))
        .collect();
    session
        .commit(
            conversations
                .into_iter()
                .map(StorageWrite::Conversation)
                .collect(),
            CommitOptions::default(),
        )
        .await
        .expect("建会话");

    // ---- ① 单次提交中位数（无并发） ----
    // 探针的形状照生产最忙的那条路：`pi.live` 上一次 partial 的 delta 追加
    // （`turn.rs` 的 `commit_live_change` / 工具进度）。base + delta 是 `#25` 之后 O(1) 的那条。
    //
    // **负 id 是夹具手艺，不是语义**：`Storage::mint_id` 只向前走，负 id 永远不会被铸到，
    // 于是下面 32 条并发会话各自拿的 id 不会互相偷。为什么不直接用生产那句
    // `entry_id + 2`：`submit_message` 只铸 2 个 id，`+2/+3` 是**算术保留**（不落库），
    // 而写进去发生在半秒之后 —— 32 条并发会话下一定会互相踩（本票的发现，见回报）。
    // 夹具只关心**一次 run 提交几次**，不关心 id 从哪来，所以用负 id 绕开这个既有缺陷。
    let probe_live = -1;
    session
        .commit(
            vec![StorageWrite::DocumentCreate {
                id: probe_live,
                record: json!({
                    "id": probe_live,
                    "kind": "pi.live",
                    "scope": { "kind": "conversation", "conversationId": 1 },
                    "history": "latest",
                    "fork": "initial",
                }),
                content: pi_durable::DocumentContent::Base {
                    version: 1,
                    value: json!({
                        "generation": {
                            "attempt": 1,
                            "message": { "content": [{ "type": "text", "text": "" }] },
                        },
                    }),
                },
            }],
            CommitOptions::default(),
        )
        .await
        .expect("建 live");
    let mut commit_times = Vec::with_capacity(COMMIT_SAMPLES);
    for i in 0..COMMIT_SAMPLES {
        let chunk = format!("probe{i:05}{}", "x".repeat(23));
        let write = StorageWrite::DocumentChange {
            id: probe_live,
            content: pi_durable::DocumentContent::Delta {
                version: 1,
                ops: json!([["a", ["generation", "message", "content", 0, "text"], chunk]]),
            },
        };
        let started = Instant::now();
        session
            .commit(vec![write], CommitOptions::default())
            .await
            .expect("探针提交");
        commit_times.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let commit_median_ms = percentile(commit_times, 0.50);
    let before = counter.commits.load(Ordering::Relaxed);

    // ---- ② 32 并发 × RUNS_PER_CONVERSATION 个 run ----
    let tools = Arc::new(nous_sessions::turn::ToolSet::from(BTreeMap::from([(
        "echo".to_string(),
        Arc::new(EchoTool::new()) as Arc<dyn AgentTool>,
    )])));
    // 每条会话一份 provider：脚本队列是**有状态的**（faux 的 steps 是一个队列），共享一份
    // 会让「工具调用 → 文本」两步按到达顺序乱配，量出来的 run 就不是同一个形状了。
    let drivers: Vec<HarnessTurnDriver> = (0..CONVERSATIONS)
        .map(|_| {
            let mut script = FauxScript::new();
            for _ in 0..runs_per_conversation {
                script = script
                    .with_tool_call("echo", json!({ "text": "x" }))
                    .with_text("done");
            }
            let provider = FauxProvider::new(script);
            let runtime = TurnRuntime {
                providers: provider.clone(),
                tools: tools.clone(),
                clock: Arc::new(TickingClock),
            };
            HarnessTurnDriver::new(session.clone(), runtime)
        })
        .collect();
    let drivers = Arc::new(
        drivers
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<Arc<HarnessTurnDriver>>>(),
    );
    let models: Vec<pi_ai::Model> =
        vec![FauxProvider::new(FauxScript::new()).default_model().clone(); CONVERSATIONS];
    let models = Arc::new(models);

    let started = Instant::now();
    let mut handles = Vec::with_capacity(CONVERSATIONS);
    for conversation in 0..CONVERSATIONS {
        let session = session.clone();
        let driver = drivers[conversation].clone();
        let model = models[conversation].clone();
        handles.push(tokio::spawn(async move {
            let mut run_times = Vec::with_capacity(runs_per_conversation);
            let conversation_id = conversation as i64 + 1;
            for run in 0..runs_per_conversation {
                // 生产节拍：真模型一次 run 要几秒，这里用 sleep 代替（不然量的就是
                // 「32 条会话全都零延迟对话」这种不存在的负载）。
                if model_latency_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(model_latency_ms)).await;
                }
                let submitted = pi_durable::session::commands::submit_message(
                    &session,
                    pi_durable::session::commands::SubmitRequest {
                        conversation: conversation_id,
                        content: json!("hello"),
                        request_id: None,
                    },
                    &pi_durable::actor::Actor::system("nous-app"),
                    1_700_000_000_000,
                )
                .await
                .expect("受理");
                let started = Instant::now();
                driver
                    .run(TurnRequest {
                        conversation: conversation_id,
                        submission: submitted.submission_id,
                        // 负 id：见上面「负 id 是夹具手艺」。`live` 只在第一次生效，
                        // 之后 `seed_live` 按地址解析到会话里那份在世文档。
                        entry_id: -1_000_000 - (conversation as i64 * 100) - run as i64,
                        live: -2_000_000 - (conversation as i64 * 100) - run as i64,
                        model: model.clone(),
                        context: AiContext::new(Vec::new()),
                        attempt: 1,
                        prefill: None,
                    })
                    .await
                    .expect("run");
                run_times.push(started.elapsed().as_secs_f64() * 1000.0);
            }
            run_times
        }));
    }
    let mut run_times = Vec::with_capacity(CONVERSATIONS * runs_per_conversation);
    for handle in handles {
        run_times.extend(handle.await.expect("并发任务"));
    }
    let wall = started.elapsed().as_secs_f64();
    let commits = counter.commits.load(Ordering::Relaxed) - before;
    let runs = (CONVERSATIONS * runs_per_conversation) as f64;

    Row {
        latency_ms,
        model_latency_ms,
        runs,
        wall_s: wall,
        runs_per_second: runs / wall,
        commit_median_ms,
        commits_per_run: commits as f64 / runs,
        run_p50_ms: percentile(run_times.clone(), 0.50),
        run_p95_ms: percentile(run_times, 0.95),
        line_busy: commits as f64 * commit_median_ms / (wall * 1000.0),
    }
}

fn report(row: &Row) {
    println!(
        "… 往返 {latency} ms / 模型 {model} ms：{rps:.1} runs/s（{runs:.0} run / {wall:.2} s）| \
         单次提交中位数 {commit:.3} ms | 每次 run {per_run:.1} 次提交 | \
         run p50 {p50:.0} ms / p95 {p95:.0} ms | 写线占用 {busy:.1}%",
        latency = row.latency_ms,
        model = row.model_latency_ms,
        rps = row.runs_per_second,
        runs = row.runs,
        wall = row.wall_s,
        commit = row.commit_median_ms,
        per_run = row.commits_per_run,
        p50 = row.run_p50_ms,
        p95 = row.run_p95_ms,
        busy = row.line_busy * 100.0,
    );
}

fn summary_line(rows: &[Row]) {
    for row in rows {
        println!(
            "… 汇总 | 往返 {} ms | 模型 {} ms | {:.1} runs/s | {:.1} 次提交/run | 提交 {:.3} ms | 写线 {:.1}%",
            row.latency_ms,
            row.model_latency_ms,
            row.runs_per_second,
            row.commits_per_run,
            row.commit_median_ms,
            row.line_busy * 100.0,
        );
    }
}

// ---------------------------------------------------------------------------
// 三条判据（每条一档延迟；跑法见模块头）
// ---------------------------------------------------------------------------

/// 0 ms：**本地 SQLite 的真实形状**。这一条是「我们的写线到底有多快」的答案 ——
/// 上游同一条线在 0 ms 下是 895 runs/s（那是纯 CPU 的 MemoryStorage）。
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: 手工跑，数字进 docs/bench-commit.md"]
async fn zero_latency_is_the_local_sqlite_shape() {
    let row = measure(0, 0, RUNS_PER_CONVERSATION).await;
    report(&row);
    summary_line(&[row]);
}

/// 1 ms：**近地后端**（同机另一进程 / 同机服务）。
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: 手工跑，数字进 docs/bench-commit.md"]
async fn one_millisecond_is_a_nearby_backend() {
    let row = measure(1, 0, RUNS_PER_CONVERSATION).await;
    report(&row);
    summary_line(&[row]);
}

/// 4 ms：**上游 group-commit.md 的那个条件**（远地存储）。上游改前 26.8 runs/s、改后 ~250。
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: 手工跑，数字进 docs/bench-commit.md"]
async fn four_milliseconds_is_the_upstream_condition() {
    let row = measure(LATENCIES_MS[2], 0, RUNS_PER_CONVERSATION).await;
    report(&row);
    summary_line(&[row]);
}

/// **生产节拍**：存储就是本地 SQLite（0 ms 注入），但每个 run 之前等 2 秒模拟真模型。
///
/// 这一条回答的是决定性的那个问题：「按线上真实的请求节奏，这条写线忙吗」。前三条都是
/// 「32 条会话全部零延迟对话」的满负荷压力测试 —— 那种负载线上不存在（模流一次要几秒）。
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: 手工跑，数字进 docs/bench-commit.md"]
async fn production_pace_leaves_the_write_line_idle() {
    let row = measure(0, MODEL_LATENCY_MS, PRODUCTION_RUNS).await;
    report(&row);
    summary_line(&[row]);
}
