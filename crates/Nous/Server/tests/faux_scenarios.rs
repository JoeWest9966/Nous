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
            let inbox = snapshot["documents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|document| document["kind"] == json!("pi.inbox"))
                .expect("pi.inbox");
            assert_eq!(inbox["value"]["items"][0]["kind"], json!("steer"));
            assert_eq!(inbox["value"]["items"][1]["kind"], json!("followUp"));
            let submissions = snapshot["submissions"].as_array().unwrap();
            assert_eq!(submissions[0]["requestId"], json!("req-steer"));
            assert_eq!(submissions[1]["requestId"], json!("req-follow"));
            assert_eq!(snapshot["live"]["run"]["inputs"], json!([51, 52]));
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
        other => panic!("未知场景 {other}"),
    }
}

#[test]
fn every_state_scenario_serves_its_shape_over_real_sse() {
    for scenario in nous_server::scenarios::CATALOG
        .iter()
        .filter(|scenario| scenario.source != nous_server::scenarios::Source::Provider)
    {
        let server = Server::start(scenario.name);
        let session = session_of(&server);
        let (first, _) = snapshot(&server, session);
        check(scenario.name, &first);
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
