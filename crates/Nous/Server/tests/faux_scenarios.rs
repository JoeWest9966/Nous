//! `#156` §6：11 条 faux 场景跑**真进程 + 真 HTTP + 真 SSE**。
//!
//! 每条场景一个进程：`NOUS_PROVIDER=faux NOUS_FAUX_SCENARIO=<name>`，临时 `NOUS_DB`。
//! 判据读两处：SSE 首帧（完整快照）与（provider 场景）POST 之后的帧序列。
//!
//! 这些场景**不是产品功能**：`State` 类型的场景只写库（功能本体在 #133–#155），
//! 目的正是让 NousDesk 在这些功能落地之前就有确定的状态形状可跑。目录见
//! `docs/faux-scenarios.md` 与 `nous_server::scenarios::CATALOG`。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Server {
    child: Child,
    addr: String,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(self.dir());
    }
}

impl Server {
    fn dir(&self) -> &Path {
        &self.dir
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn start(scenario: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "nous-scenario-{scenario}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("stdout.log");
        let err = dir.join("stderr.log");
        let child = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_nous-app")))
            .current_dir(&dir)
            .env("HOME", &dir)
            .env("NOUS_DB", dir.join("nous.db"))
            .env("NOUS_TOKEN_FILE", dir.join("no-token"))
            .env("NOUS_LISTEN", "127.0.0.1:0")
            .env("NOUS_PROVIDER", "faux")
            .env("NOUS_FAUX_SCENARIO", scenario)
            .stdout(Stdio::from(std::fs::File::create(&out).unwrap()))
            .stderr(Stdio::from(std::fs::File::create(&err).unwrap()))
            .spawn()
            .expect("nous-app 起得来");
        let deadline = Instant::now() + Duration::from_secs(15);
        let addr = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            if let Some(line) = text.lines().find_map(|line| line.strip_prefix("listening on ")) {
                break line.trim().to_string();
            }
            if Instant::now() >= deadline {
                panic!(
                    "{scenario} 启动超时：{}",
                    std::fs::read_to_string(&err).unwrap_or_default()
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        Self { child, addr, dir }
    }
}

fn curl(args: &[&str]) -> String {
    let output = Command::new("curl")
        .args(["-sS", "--max-time", "5"])
        .args(args)
        .output()
        .expect("curl 可用");
    assert!(
        output.status.success(),
        "curl 失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("HTTP 响应是 UTF-8")
}

fn post_json(url: &str, body: Value) -> (String, Value) {
    let body = serde_json::to_string(&body).unwrap();
    let out = curl(&[
        "-w",
        "\n%{http_code}",
        "-H",
        "content-type: application/json",
        "-d",
        &body,
        url,
    ]);
    let (payload, code) = out.rsplit_once('\n').expect("curl 带 http_code");
    (code.trim().to_string(), serde_json::from_str(payload).unwrap_or(Value::Null))
}

fn frames(raw: &str) -> Vec<Value> {
    raw.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect()
}

/// 首帧里 `pi.inbox` 的 `items[]`（队列顺序 = 数组顺序，`#160` F1）。
fn inbox_items(snapshot: &Value) -> Vec<Value> {
    snapshot["documents"]
        .as_array()
        .map(|documents| documents.as_slice())
        .unwrap_or_default()
        .iter()
        .find(|document| document["kind"] == json!("pi.inbox"))
        .map(|document| {
            document["value"]["items"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

/// 不带 body 的 POST（`POST /v1/sessions/:id/abort` 的契约就是无 body）。
fn post_empty(url: &str) -> (String, String) {
    let out = curl(&["-w", "\n%{http_code}", "-X", "POST", url]);
    let (payload, code) = out.rsplit_once('\n').expect("curl 带 http_code");
    (code.trim().to_string(), payload.to_string())
}

/// 读 1 秒 SSE（snapshot 立刻到；场景状态不许等轮次）。
fn snapshot(server: &Server, session: i64) -> (Value, Vec<Value>) {
    let path = server.dir().join("sse.json");
    let output = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "1",
            "-N",
            &server.url(&format!("/v1/sessions/{session}/events")),
        ])
        .output()
        .expect("curl 可用");
    let raw = String::from_utf8_lossy(&output.stdout).to_string();
    std::fs::write(&path, &raw).ok();
    let frames = frames(&raw);
    let first = frames.first().cloned().expect("SSE 首帧");
    (first, frames)
}

fn session_of(server: &Server) -> i64 {
    let raw = curl(&[&server.url("/v1/sessions")]);
    let sessions: Value = serde_json::from_str(&raw).expect("GET /v1/sessions 回 JSON");
    sessions["items"][0]["id"].as_i64().unwrap_or_else(|| {
        let stderr = std::fs::read_to_string(server.dir().join("stderr.log"))
            .unwrap_or_else(|_| "<no stderr>".into());
        let stdout = std::fs::read_to_string(server.dir().join("stdout.log"))
            .unwrap_or_else(|_| "<no stdout>".into());
        panic!("场景会话不存在：{raw}\n--- stderr ---\n{stderr}\n--- stdout ---\n{stdout}")
    })
}

/// 每条场景只看它自己那条判据（票面 §6 的编号）。
fn check(scenario: &str, snapshot: &Value) {
    assert_eq!(snapshot["type"], json!("snapshot"), "{scenario}");
    assert_eq!(snapshot["sessionId"], json!(1), "{scenario}: 首帧挂会话");
    assert!(snapshot["seq"].as_i64().unwrap_or(0) >= 1, "{scenario}: 切点 seq");
    match scenario {
        "multi-message" | "slow-stream" => {
            assert!(snapshot["live"].is_null(), "{scenario}: 轮次还没开始");
        }
        "afterrun" => {
            assert_eq!(
                snapshot["live"]["run"]["afterRun"]["tasks"],
                json!([701]),
                "afterRun 任务在 run 上可见"
            );
            assert!(snapshot["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|task| task["id"] == json!(701)));
        }
        "retry-poll-limit" => {
            let generation = &snapshot["live"]["generation"];
            assert_eq!(generation["attempt"], json!(3));
            assert_eq!(generation["retry"]["error"], json!("rate limited"));
            assert!(generation["deferred"]["pollAt"].as_i64().is_some());
            assert_eq!(snapshot["live"]["run"]["turns"], json!(5));
            assert_eq!(snapshot["live"]["runFailure"]["reason"], json!("turn_limit"));
        }
        "park" => {
            let statuses: Vec<_> = snapshot["live"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|slot| slot["status"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(statuses, ["sleeping", "waiting"]);
            assert_eq!(snapshot["tasks"].as_array().unwrap().len(), 2);
            assert_eq!(snapshot["tasks"][0]["state"]["status"], json!("sleeping"));
            assert_eq!(snapshot["tasks"][1]["state"]["policy"], json!("any"));
        }
        "approval" => {
            let signals = snapshot["signals"].as_array().unwrap();
            // 等着的那个 + 已到还没消费的那个；过期值不进快照。
            assert!(
                signals.iter().any(|signal| signal["signal"] == json!("app.approval")
                    && signal["arrived"] == json!(true)
                    && signal["version"] == json!(1)),
                "{signals:?}"
            );
            assert!(
                !signals.iter().any(|signal| signal["key"] == json!("old")),
                "过期值不该被画成还在等：{signals:?}"
            );
            assert_eq!(snapshot["live"]["tools"][0]["status"], json!("sleeping"));
        }
        "nested" => {
            let nested = snapshot["live"]["nestedTools"].as_array().unwrap();
            assert_eq!(nested.len(), 2);
            assert_eq!(nested[0]["parentCallId"], json!("call-1"));
            assert_eq!(nested[0]["taskId"], json!(72));
            assert_eq!(nested[1]["summary"]["isError"], json!(false));
            assert_eq!(nested[1]["status"], json!("done"));
        }
        "steer-followup" => {
            // `#160` F2：inbox 项是**真 `InboxItem` 形状** `{mode, id, content, entry?, onAbort?}`；
            // 旧夹具手写的 `{kind, submissionId, requestId}` 一个键都不许留。
            let items = inbox_items(snapshot);
            assert_eq!(items.len(), 2, "两条排队输入：{items:#?}");
            assert_eq!(items[0]["mode"], json!("steer"));
            assert_eq!(items[0]["content"], json!("wait, answer this instead"));
            assert_eq!(items[0]["onAbort"], json!("keep"), "abort 时要留下来的那条");
            assert!(items[0]["id"].is_i64(), "队列项的身份是 id");
            assert_eq!(items[1]["mode"], json!("followUp"));
            assert!(
                items[1].get("onAbort").is_none(),
                "默认是 withdraw，不写这个键：{}",
                items[1]
            );
            for item in &items {
                for wrong in ["kind", "submissionId", "requestId"] {
                    assert!(
                        item.get(wrong).is_none(),
                        "`{wrong}` 不是 InboxItem 的字段：{item}"
                    );
                }
            }
            // 队列顺序 = 数组顺序；submissions 按 id 关联（不是靠数组顺序推队列）。
            let submissions = snapshot["submissions"].as_array().unwrap();
            let by_request = |request: &str| {
                submissions
                    .iter()
                    .find(|record| record["requestId"] == json!(request))
                    .unwrap_or_else(|| panic!("submission {request}：{submissions:?}"))
            };
            assert_eq!(items[0]["id"], by_request("req-steer")["id"]);
            assert_eq!(items[1]["id"], by_request("req-follow")["id"]);
            assert_eq!(by_request("req-steer")["status"], json!("queued"));
            assert_eq!(by_request("req-follow")["status"], json!("queued"));
            assert_eq!(snapshot["live"]["run"]["inputs"], json!([12]), "run 的输入是那条 placed 提交");
        }
        "reset-handoff" => {
            assert_eq!(snapshot["context"]["boundary"]["kind"], json!("pi.reset"));
            assert_eq!(snapshot["context"]["startEntryId"], json!(12));
        }
        "compaction" => {
            assert_eq!(snapshot["live"]["compactions"][0]["trigger"], json!("threshold"));
            assert_eq!(
                snapshot["live"]["compactionFailure"]["error"],
                json!("context too long")
            );
            // 摘要的 `head` 是第一条保留的 entry。
            assert_eq!(
                snapshot["context"]["startEntryId"],
                json!(10),
                "context={} entries={}",
                snapshot["context"],
                snapshot["entries"]
            );
            assert_eq!(snapshot["context"]["boundary"]["kind"], json!("pi.compaction"));
        }
        "recovered" => {
            let assistants: Vec<_> = snapshot["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["kind"] == json!("pi.assistant"))
                .collect();
            assert_eq!(assistants.len(), 1, "恢复后历史里仍只有一个 assistant 气泡");
            assert_eq!(
                assistants[0]["model"][0]["content"][0]["text"],
                json!("half an answer + rest")
            );
            assert!(
                snapshot["live"].get("generation").is_none()
                    || snapshot["live"]["generation"].is_null(),
                "收尾的那一轮不许再留 generation：{}",
                snapshot["live"]
            );
            assert_eq!(
                snapshot["submissions"].as_array().unwrap().len(),
                0,
                "收尾的提交不该还在队列里"
            );
        }
        // #168：上下文排除 / 恢复的可写现场 —— 空闲会话 + 三段带 `model` 的历史，
        // 没有任何已生效的编辑（客户端自己 POST）。
        "context-edit" => {
            assert!(
                snapshot["live"].is_null() || snapshot["live"]["run"].is_null(),
                "上下文排除只在空闲被接受：{}",
                snapshot["live"]
            );
            let entries = snapshot["entries"].as_array().unwrap();
            assert_eq!(entries.len(), 3, "三段历史（10 / 11 / 12）：{entries:?}");
            for entry in entries {
                assert_eq!(
                    entry["contextExcluded"],
                    json!(false),
                    "场景起点没有已生效的排除：{entry}"
                );
                assert!(entry["contextExcludedBy"].is_null());
            }
        }
        other => panic!("未知场景 {other}"),
    }
}

#[test]
fn every_state_scenario_serves_its_shape_over_real_sse() {
    for scenario in nous_server::scenarios::CATALOG.iter().filter(|scenario| {
        scenario.source != nous_server::scenarios::Source::Provider
            // #180：声明了多库的场景不在这条**单库**形状判据里 —— 它有两份库，
            // 每库各自的会话 / entries / 首帧在 `tests/multidb_faux_scenario.rs`。
            && scenario.databases.is_empty()
    }) {
        let server = Server::start(scenario.name);
        let session = session_of(&server);
        let (first, _) = snapshot(&server, session);
        check(scenario.name, &first);
    }
}

/// 场景 7（`#160` F3）：inbox 与 abort 的 keep/withdraw 都由**生产路径**驱动 ——
/// 准入写队列（`POST /messages`）、abort 撤队（`POST /abort`），不是启动时预写一张目标状态。
#[test]
fn the_steer_followup_scenario_is_driven_by_admission_and_abort() {
    let server = Server::start("steer-followup");
    let session = session_of(&server);
    let (first, _) = snapshot(&server, session);
    let items = inbox_items(&first);
    assert_eq!(items.len(), 2, "种子里的两条排队输入：{items:#?}");

    // 1. 忙时会话再接一条：真 HTTP 准入把它排到**队尾**（顺序 = 数组顺序）。
    let (code, body) = post_json(
        &server.url(&format!("/v1/sessions/{session}/messages")),
        json!({ "content": "one more", "requestId": "req-http", "whenBusy": "queue" }),
    );
    assert_eq!(code, "202", "忙时受理：{body}");
    assert_eq!(body["status"], json!("queued"), "{body}");
    let (second, _) = snapshot(&server, session);
    let items = inbox_items(&second);
    assert_eq!(items.len(), 3, "准入真把项写进 pi.inbox：{items:#?}");
    assert_eq!(items[2]["id"], body["submissionId"], "队尾 = 刚受理的那条");
    assert_eq!(items[2]["mode"], json!("followUp"));
    assert_eq!(items[2]["content"], json!("one more"));

    // 2. abort（生产路径）：`onAbort: "keep"` 的那条留着，其余撤成 unanswered/aborted。
    let (code, _) = post_empty(&server.url(&format!("/v1/sessions/{session}/abort")));
    assert_eq!(code, "200");
    let (third, _) = snapshot(&server, session);
    let items = inbox_items(&third);
    assert_eq!(items.len(), 1, "只留 onAbort:keep 的那条：{items:#?}");
    assert_eq!(items[0]["mode"], json!("steer"));
    assert_eq!(items[0]["content"], json!("wait, answer this instead"));
    let submissions = third["submissions"].as_array().unwrap().clone();
    let by_request = |request: &str| {
        submissions
            .iter()
            .find(|record| record["requestId"] == json!(request))
            .unwrap_or_else(|| panic!("submission {request}：{submissions:?}"))
    };
    assert_eq!(by_request("req-steer")["status"], json!("queued"), "keep 的留着");
    for withdrawn in ["req-follow", "req-http"] {
        assert_eq!(
            by_request(withdrawn)["status"],
            json!("unanswered"),
            "{withdrawn} 被 abort 撤回"
        );
        assert_eq!(by_request(withdrawn)["reason"], json!("aborted"));
    }
}

/// 场景 1：多 assistant message —— 两轮各一条 `message_end`。
#[test]
fn the_multi_message_scenario_streams_two_assistant_messages() {
    let server = Server::start("multi-message");
    let session = session_of(&server);
    let sse_path = server.dir().join("stream.json");
    let sse_url = server.url(&format!("/v1/sessions/{session}/events"));
    let frames_file = std::fs::File::create(&sse_path).unwrap();
    let sse = std::thread::spawn(move || {
        Command::new("curl")
            .args(["-sS", "--max-time", "8", "-N", &sse_url])
            .stdout(Stdio::from(frames_file))
            .stderr(Stdio::null())
            .status()
            .expect("SSE 客户端可起");
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&sse_path)
        .unwrap_or_default()
        .contains("\"snapshot\"")
    {
        assert!(Instant::now() < deadline, "snapshot 该在 5 秒内到");
        std::thread::sleep(Duration::from_millis(25));
    }
    for request in ["req-1", "req-2"] {
        let (code, body) = post_json(
            &server.url(&format!("/v1/sessions/{session}/messages")),
            json!({ "content": request, "requestId": request }),
        );
        assert_eq!(code, "202", "受理 {request}：{body}");
    }
    let _ = sse.join();
    let raw = std::fs::read_to_string(&sse_path).unwrap_or_default();
    let all = frames(&raw);
    let ends = all
        .iter()
        .filter(|frame| frame["type"] == json!("message_end"))
        .filter(|frame| frame["entry"]["kind"] == json!("pi.assistant"))
        .count();
    assert_eq!(ends, 2, "两条 assistant message：{all:#?}");
    let entries: Vec<_> = all
        .iter()
        .filter(|frame| frame["type"] == json!("message_end"))
        .filter_map(|frame| frame["entry"]["id"].as_i64())
        .collect();
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0], entries[1], "两条消息的 entryId 不同（稳定身份）");
}

/// 场景 11：慢流 —— 客户端能看到多帧 `message_update` 再收尾。
#[test]
fn the_slow_stream_scenario_emits_incremental_frames_before_the_end() {
    let server = Server::start("slow-stream");
    let session = session_of(&server);
    let sse_path = server.dir().join("stream.json");
    let sse_url = server.url(&format!("/v1/sessions/{session}/events"));
    let frames_file = std::fs::File::create(&sse_path).unwrap();
    std::thread::spawn(move || {
        Command::new("curl")
            .args(["-sS", "--max-time", "10", "-N", &sse_url])
            .stdout(Stdio::from(frames_file))
            .stderr(Stdio::null())
            .status()
            .expect("SSE 客户端可起");
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&sse_path)
        .unwrap_or_default()
        .contains("\"snapshot\"")
    {
        assert!(Instant::now() < deadline, "snapshot 该在 5 秒内到");
        std::thread::sleep(Duration::from_millis(25));
    }
    let (code, body) = post_json(
        &server.url(&format!("/v1/sessions/{session}/messages")),
        json!({ "content": "slow", "requestId": "req-slow" }),
    );
    assert_eq!(code, "202", "{body}");
    let deadline = Instant::now() + Duration::from_secs(9);
    let mut updates = 0;
    let mut ended = false;
    while Instant::now() < deadline && !ended {
        let all = frames(&std::fs::read_to_string(&sse_path).unwrap_or_default());
        updates = all
            .iter()
            .filter(|frame| frame["type"] == json!("message_update"))
            .count();
        ended = all
            .iter()
            .any(|frame| frame["type"] == json!("message_end"));
        if !ended {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    assert!(updates >= 2, "慢流要多帧增量（实测 {updates}）");
    assert!(ended, "慢流最终要收尾（message_end）");
}

// ── `#160` F4：Desk #79 的真首帧 / 帧序列夹具 ─────────────────────────

/// `fixtures/desk-79/` 的绝对路径（生成器：`scripts/capture-desk-frames.sh`）。
fn desk_fixture(name: &str, suffix: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/desk-79")
        .join(format!("{name}.{suffix}"))
}

fn desk_first_frame(name: &str) -> Value {
    let path = desk_fixture(name, "first-frame.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} 读不出来（{error}）；先跑 scripts/capture-desk-frames.sh",
            path.display()
        )
    });
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{} 不是 JSON：{error}", path.display()))
}

fn desk_frames(name: &str) -> Vec<Value> {
    let path = desk_fixture(name, "frames.jsonl");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} 读不出来（{error}）", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("帧是 JSON"))
        .collect()
}

fn object_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort_unstable();
    keys
}

/// 夹具本身必须是**真快照基线**：信封 + 稳定身份 + `entries` 唯一且新的在前。
#[test]
fn every_desk_fixture_is_a_snapshot_baseline_with_stable_identities() {
    for scenario in nous_server::scenarios::CATALOG.iter().filter(|scenario| {
        // #180：多库场景的首帧是「某一份库」的，不是单库快照；它的基线在
        // `tests/multidb_faux_scenario.rs` 逐库验。
        scenario.databases.is_empty()
    }) {
        let name = scenario.name;
        let frame = desk_first_frame(name);
        assert_eq!(frame["type"], json!("snapshot"), "{name}: 首帧是 snapshot");
        assert_eq!(frame["sessionId"], json!(1), "{name}: 每帧挂会话");
        assert!(frame["seq"].as_i64().unwrap_or(0) >= 1, "{name}: 切点 seq");
        assert_eq!(frame["session"]["id"], json!(1), "{name}: session 是那一条");
        for key in ["entries", "tasks", "submissions", "documents"] {
            assert!(frame[key].is_array(), "{name}: 基线要有 {key} 数组");
        }

        let entries = frame["entries"].as_array().unwrap();
        let ids: Vec<i64> = entries
            .iter()
            .map(|entry| entry["id"].as_i64().expect("entry.id 是数字"))
            .collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "{name}: 基线里 entry id 不许重复");
        assert!(
            ids.windows(2).all(|pair| pair[0] > pair[1]),
            "{name}: entries 是新的在前（id 降序）：{ids:?}"
        );
        for task in frame["tasks"].as_array().unwrap() {
            assert!(task["id"].is_i64(), "{name}: 任务身份是 taskId：{task}");
        }
        for submission in frame["submissions"].as_array().unwrap() {
            assert!(
                submission["id"].is_i64(),
                "{name}: 提交身份是 submissionId：{submission}"
            );
        }
        for document in frame["documents"].as_array().unwrap() {
            assert!(document["kind"].is_string(), "{name}: 文档要有 kind");
            assert!(
                document.get("value").is_some(),
                "{name}: 文档给的是当前值（不是 delta）：{document}"
            );
        }

        let frames = desk_frames(name);
        assert_eq!(frames[0]["type"], json!("snapshot"), "{name}: 帧序列以快照开头");
        assert!(!frames.is_empty(), "{name}: 帧序列不许空");
        for frame in &frames {
            assert_eq!(frame["sessionId"], json!(1), "{name}: 每帧挂会话");
            assert!(frame["seq"].as_i64().unwrap_or(0) >= 1, "{name}: 每帧挂 seq");
        }
        // provider 驱动的场景必须真出过答案帧；慢流还要有增量帧。
        if scenario.evidence == nous_server::scenarios::Evidence::Driven {
            assert!(
                frames
                    .iter()
                    .any(|frame| frame["type"] == json!("message_end")),
                "{name}: 真行为驱动却连一条 message_end 都没有"
            );
        }
        if name == "slow-stream" {
            assert!(
                frames
                    .iter()
                    .any(|frame| frame["type"] == json!("message_update")),
                "慢流场景要有 message_update"
            );
        }
    }
}

/// 夹具与引擎漂了就是红：真起进程，比首帧的**键集**。
#[test]
fn the_checked_in_desk_fixtures_still_match_the_engine() {
    for name in ["park", "steer-followup"] {
        let fixture = desk_first_frame(name);
        let server = Server::start(name);
        let session = session_of(&server);
        let (live, _) = snapshot(&server, session);
        assert_eq!(
            object_keys(&fixture),
            object_keys(&live),
            "{name}: 首帧的顶层键集与 fixtures/desk-79 不一致 —— 重新跑 scripts/capture-desk-frames.sh"
        );
    }
}

/// 场景名写错时进程**拒绝启动**，不许静默跑一个空场景。
#[test]
fn an_unknown_scenario_refuses_to_start() {
    let dir = std::env::temp_dir().join(format!(
        "nous-scenario-bad-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let err = dir.join("stderr.log");
    let status = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_nous-app")))
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("NOUS_DB", dir.join("nous.db"))
        .env("NOUS_TOKEN_FILE", dir.join("no-token"))
        .env("NOUS_LISTEN", "127.0.0.1:0")
        .env("NOUS_PROVIDER", "faux")
        .env("NOUS_FAUX_SCENARIO", "not-a-scenario")
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&err).unwrap()))
        .status()
        .expect("nous-app 可起");
    assert!(!status.success(), "未知场景必须拒绝启动");
    let text = std::fs::read_to_string(&err).unwrap_or_default();
    assert!(text.contains("unknown NOUS_FAUX_SCENARIO"), "{text}");
    assert!(text.contains("multi-message"), "错误要列出可选场景：{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 开一条 SSE 后台流，等 `snapshot` 到，返回（帧文件路径，客户端线程）。
///
/// 用法与 `multi-message` / `slow-stream` 一致：真 `curl -N`，判据读文件里的 `data:` 行。
/// `seconds` 是 curl 的 `--max-time`（测试结束就丢连接）。
fn open_stream(server: &Server, name: &str, seconds: u32) -> PathBuf {
    let path = server.dir().join(name);
    let url = server.url("/v1/sessions/1/events");
    let file = std::fs::File::create(&path).unwrap();
    let seconds = seconds.to_string();
    std::thread::spawn(move || {
        let _ = Command::new("curl")
            .args(["-sS", "--max-time", &seconds, "-N", &url])
            .stdout(Stdio::from(file))
            .stderr(Stdio::null())
            .status();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&path)
        .unwrap_or_default()
        .contains("\"snapshot\"")
    {
        assert!(Instant::now() < deadline, "snapshot 该在 5 秒内到");
        std::thread::sleep(Duration::from_millis(25));
    }
    path
}

/// 等到 `predicate` 命中的那一帧（含此前全部帧），超时就带着现场失败。
fn wait_frames(path: &Path, what: &str, predicate: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let all = frames(&std::fs::read_to_string(path).unwrap_or_default());
        if predicate(&all) {
            return all;
        }
        assert!(
            Instant::now() < deadline,
            "6 秒内没等到 {what}：{all:#?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn is_context_edit(frame: &Value) -> bool {
    frame["type"] == json!("entry_appended") && frame["entry"]["kind"] == json!("pi.context-edit")
}

/// #168：`context-edit` 场景跑**真进程 + 真 HTTP + 真 SSE**。
///
/// 判据（票面「判据」与「要做」两条对齐）：
///
/// 1. exclude 落库只产生**一帧** `entry_appended`（现有事件族），`edits` 是完整数组；
/// 2. 能力门 `agent.features.contextExclusions === true`（Desk 凭它开入口）；
/// 3. 重连的 `snapshot` 是权威恢复面：目标 `contextExcluded: true` + `contextExcludedBy`；
/// 4. restore 的帧带 `replace` 的原始 `messages`，再重连回到 `false` / `null`。
///
/// 「exclude 后模型取材真的变了」用内核的 `FakeBackend` 判据
/// （`crates/Pi/Durable/tests/context_edit_generation.rs`）—— faux provider 不记录请求，
/// 这一层不假装能证明取材。
#[test]
fn the_context_edit_scenario_streams_the_edit_frame_and_the_reconnect_snapshot() {
    let server = Server::start("context-edit");
    let session = session_of(&server);
    assert_eq!(session, 1, "场景会话固定 id 1");

    // 能力门：这一格是布尔且为 true，Desk 才显示排除 / 恢复入口。
    let capabilities: Value = serde_json::from_str(&curl(&[&server.url("/v1/capabilities")]))
        .expect("capabilities 是 JSON");
    let gate = &capabilities["agent"]["features"]["contextExclusions"];
    assert_eq!(gate, &json!(true), "引擎实现了 → 入口开：{capabilities}");
    assert!(gate.is_boolean(), "必须是布尔（缺省 = 关）：{gate}");

    let stream = open_stream(&server, "exclude.json", 8);

    // ── 1：exclude 只来一帧，且是现有事件族 ──────────────────────────
    let (code, receipt) = post_json(
        &server.url(&format!("/v1/sessions/{session}/context/exclusions")),
        json!({ "action": "exclude", "entryIds": [11], "requestId": "scene-1" }),
    );
    assert_eq!(code, "200", "exclude 200：{receipt}");
    let entry_id = receipt["entryId"].as_i64().expect("回执带 entryId");
    assert_ne!(entry_id, 0, "有状态变化就铸一条审计 entry");

    let all = wait_frames(&stream, "pi.context-edit 的 entry_appended", |frames| {
        frames.iter().any(is_context_edit)
    });
    let edits: Vec<&Value> = all.iter().filter(|frame| is_context_edit(frame)).collect();
    assert_eq!(edits.len(), 1, "一次 exclude 恰一帧：{all:#?}");
    let frame = edits[0];
    assert_eq!(frame["sessionId"], json!(1), "帧挂会话：{frame}");
    assert!(frame["seq"].as_i64().unwrap_or(0) >= 1, "帧挂提交线：{frame}");
    assert_eq!(frame["entry"]["id"], json!(entry_id), "帧里的就是回执那条");
    assert_eq!(
        frame["entry"]["edits"],
        json!([{ "action": "omit", "target": 11 }]),
        "帧内 edits 完整：{frame}"
    );
    assert!(frame["entry"].get("model").is_none(), "审计 entry 没有 model");
    // 不新增事件族：这期间出现的类型全在 `wire.md` 的表里。
    let known = [
        "snapshot", "message_start", "message_update", "message_end", "entry_appended",
        "submission", "task_failed", "tool_execution_start", "tool_execution_update",
    ];
    for frame in &all {
        let kind = frame["type"].as_str().unwrap_or_default();
        assert!(known.contains(&kind), "未知事件族 {kind}：{frame}");
    }

    // ── 3：重连 snapshot 是权威恢复面 ────────────────────────────────
    let (reconnected, _) = snapshot(&server, session);
    let target = reconnected["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == json!(11))
        .expect("快照里有目标 entry");
    assert_eq!(target["contextExcluded"], json!(true), "{target}");
    assert_eq!(
        target["contextExcludedBy"],
        json!(entry_id),
        "灰态指向那条审计 entry：{target}"
    );
    assert!(
        reconnected["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["kind"] == json!("pi.context-edit")),
        "审计 entry 留在 entries 里：{}",
        reconnected["entries"]
    );

    // ── 4：restore 带原始 messages，再重连回到 false / null ──────────
    let restore_stream = open_stream(&server, "restore.json", 8);
    let (code, restored) = post_json(
        &server.url(&format!("/v1/sessions/{session}/context/exclusions")),
        json!({ "action": "restore", "entryIds": [11], "requestId": "scene-2" }),
    );
    assert_eq!(code, "200", "restore 200：{restored}");
    let all = wait_frames(&restore_stream, "restore 的 entry_appended", |frames| {
        frames.iter().any(is_context_edit)
    });
    let frame = all.iter().find(|frame| is_context_edit(frame)).unwrap();
    assert_eq!(
        frame["entry"]["edits"],
        json!([{
            "action": "replace",
            "target": 11,
            "messages": [{
                "role": "assistant",
                "timestamp": 1_700_000_000_001_i64,
                "content": [{ "type": "text", "text": "two" }],
            }],
        }]),
        "restore 从库里读原始 model（逐字节）：{frame}"
    );

    let (after_restore, _) = snapshot(&server, session);
    let target = after_restore["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == json!(11))
        .expect("快照里有目标 entry");
    assert_eq!(target["contextExcluded"], json!(false), "恢复后灰态清掉：{target}");
    assert!(target["contextExcludedBy"].is_null(), "{target}");
}
