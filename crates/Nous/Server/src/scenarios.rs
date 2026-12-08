//! `#156` §6：确定性的 faux / 状态场景 —— 让 NousDesk 跑**真实 HTTP + SSE**。
//!
//! ## 两种来源，分开说清楚
//!
//! - `Provider`：faux provider 的脚本驱动（多消息、慢流）。真轮次、真提交、真 SSE。
//! - `State`：**状态夹具** —— 启动时把 `pi.live` / `tasks` / `submissions` / `entries` /
//!   会话文档写成目标状态。这些状态对应的**功能本体**属于 #133–#155（本票不改它们），
//!   但客户端要画的状态机今天就得有确定形状可跑。夹具只写库，之后照样是真 HTTP + SSE。
//! - `Both`：两者都要（状态 + 脚本）。
//!
//! 每条场景另有一个 [`Evidence`]（`#160` F5）：**真行为驱动**（轮次 / 准入 / abort 真跑过）
//! 还是**静态状态布景**（只证明形状）。布景不能当「功能本体或恢复语义通过」的证据；这一列
//! 在 `docs/faux-scenarios.md` 的表里与 [`CATALOG`] 逐字对照（有判据守着）。
//!
//! 入口是一个环境变量：`NOUS_FAUX_SCENARIO=<name>`（名字见 [`CATALOG`]）。不设 = 零行为变化。
//! 场景**不是产品功能**：它只在验收进程里开，判据是 `crates/Nous/Server/tests/faux_scenarios.rs`。
//!
//! ## 为什么场景要有名字而不是命令行开关
//!
//! NousDesk 的判据与人工验收要能各自独立启动同一份场景；名字是稳定接口，写进
//! `docs/faux-scenarios.md`。新增场景 = 往 [`CATALOG`] 加一行 + 一个 `seed_*` 分支。

use pi_durable::session::{CommitOptions, Session};
use pi_durable::types::{OnAbort, SubmissionDraft, WhenBusy};
use pi_durable::{DocumentContent, StorageWrite};
use serde_json::{json, Value};

/// 场景 7 的名字：它比别的场景多一步 —— inbox 走真准入写（[`seed_steer_followup`]）。
const STEER_FOLLOWUP: &str = "steer-followup";
/// 夹具里固定的「现在」（epoch ms）。
const NOW_MS: i64 = 1_700_000_000_000;

/// 场景数据从哪来。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// faux provider 脚本驱动（真轮次）。
    Provider,
    /// 启动时写库的状态夹具。
    State,
    /// 两者都要。
    Both,
}

/// 这条场景的证据强度（`#160` F5）：验收时它是「真行为驱动」还是「静态状态布景」。
///
/// 两者**不能混为一谈**：布景只证明「客户端要画的那个形状存在」，不证明状态机的转移动本身
/// （那些由 #133–#155 各自的判据 + `scripts/verify.sh` 的 kill -9 矩阵负责）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// 真轮次 / 真准入 / 真 abort 跑出来的：断言的是**引擎行为**。
    Driven,
    /// 启动时写库的布景：只证明形状。
    Fixture,
    /// 有些是布景、关键那一半由真路径驱动（场景 7）。
    Mixed,
}

impl Evidence {
    /// 场景文档里用的那个词（`docs/faux-scenarios.md` 的「证据」列逐字用它）。
    pub fn label(self) -> &'static str {
        match self {
            Evidence::Driven => "真行为驱动",
            Evidence::Fixture => "静态状态布景",
            Evidence::Mixed => "布景 + 真行为驱动",
        }
    }
}

/// 一条场景的目录项。`covers` 直接对票面第 6 节的 11 条编号（`0` = 后续票追加的场景，不属那张编号表）。
#[derive(Clone, Copy, Debug)]
pub struct Scenario {
    pub name: &'static str,
    pub title: &'static str,
    /// 票面第 6 节的第几条（1..=11）。
    pub covers: u8,
    pub source: Source,
    /// 这条场景能证明到哪一层（`#160` F5）。
    pub evidence: Evidence,
    /// #180：这条场景**声明要哪几个库**（空 = 只要 `default`）。
    /// 启动装配先按这里建清单 / 目录、再 `open_all` —— 场景不需要「重启一次才多出库」。
    pub databases: &'static [&'static str],
}

/// 11 条场景（`#156` §6）+ `#168` 追加的 `context-edit`（`covers: 0`）+ `#180` 的 `multi-db`
/// （`covers: 12`，多库场景不在 §6 的两张表里）。顺序就是票面第 6 节的顺序，追加项排最后。
pub const CATALOG: &[Scenario] = &[
    Scenario { name: "multi-message", title: "多 assistant message / onYield 续跑", covers: 1, source: Source::Provider, evidence: Evidence::Driven, databases: &[] },
    Scenario { name: "afterrun", title: "afterRun 任务成功与失败", covers: 2, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "retry-poll-limit", title: "retry / deferred poll / turn_limit", covers: 3, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "park", title: "sleeping / waiting / park / interrupted", covers: 4, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "approval", title: "审批 allow / deny / expire / duplicate / closed", covers: 5, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "nested", title: "nested tools 与输出 append / set", covers: 6, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "steer-followup", title: "steer / followUp + abort keep/withdraw", covers: 7, source: Source::Both, evidence: Evidence::Mixed, databases: &[] },
    Scenario { name: "reset-handoff", title: "reset / handoff", covers: 8, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "compaction", title: "compaction 成功 / 失败 / overflow / stale", covers: 9, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "recovered", title: "引擎与扩展 kill -9 后恢复", covers: 10, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    Scenario { name: "slow-stream", title: "慢消费者 Lagged / resync", covers: 11, source: Source::Provider, evidence: Evidence::Driven, databases: &[] },
    // #168：上下文排除 / 恢复的**可写**现场（会话空闲、三段带 `model` 的历史）。
    // 判据在 `tests/faux_scenarios.rs` + `tests/context_edit_sse.rs`：客户端自己 POST
    // `/context/exclusions`，看 `entry_appended` 与重连 `snapshot` 的灰态。
    Scenario { name: "context-edit", title: "上下文排除 / 恢复（exclude / restore）", covers: 0, source: Source::State, evidence: Evidence::Fixture, databases: &[] },
    // #180：多库 faux 场景 —— 启动就有 **两** 个库（`default` / `work`），各有一份会话 / entries /
    // 首帧基线，库维度路由全通。起法：`NOUS_FAUX_SCENARIO=multi-db`（无需先建库、无需重启）。
    // 判据：`tests/multidb_faux_scenario.rs`；HTTP 段在 `scripts/check-desk.sh`。
    Scenario { name: "multi-db", title: "多库：两库各有会话 / entries / SSE 基线", covers: 12, source: Source::Both, evidence: Evidence::Mixed, databases: &["default", "work"] },
];

/// 多库场景的名字（声明了 ≥2 个库的那个）。
const MULTI_DB: &str = "multi-db";

/// 场景声明的库（含 `default`）：空声明 = 只要 `default`。
///
/// 未知名字回 `Err` —— 启动方拿它**拒绝启动**，绝不静默跑空场景。
pub fn databases_for(name: &str) -> Result<Vec<String>, String> {
    let Some(scenario) = lookup(name) else {
        return Err(format!(
            "unknown NOUS_FAUX_SCENARIO={name}（可选：{}）",
            CATALOG.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
        ));
    };
    if scenario.databases.is_empty() {
        return Ok(vec!["default".to_string()]);
    }
    Ok(scenario.databases.iter().map(|id| id.to_string()).collect())
}

/// `NOUS_FAUX_SCENARIO` 的读取口（空串 = 没设）。只给组装根用。
pub fn from_env() -> Option<String> {
    std::env::var("NOUS_FAUX_SCENARIO")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// 名字 → 目录项。空串 / 未知名字回 `None`（启动方自己决定是拒绝还是忽略）。
pub fn lookup(name: &str) -> Option<&'static Scenario> {
    CATALOG.iter().find(|scenario| scenario.name == name)
}

/// 会话 id 固定为 1：场景是一次性的临时库，id 从 1 起最省事，也让判据能直接写地址。
pub const SESSION: i64 = 1;
/// `pi.live` 文档 id（固定，判据不必扫库）。
pub const LIVE: i64 = 100;

fn live_write(value: Value) -> StorageWrite {
    StorageWrite::DocumentCreate {
        id: LIVE,
        record: pi_durable::harness::generation::live_record(LIVE, SESSION),
        content: DocumentContent::Base { version: 0, value },
    }
}

fn task(id: i64, kind: &str, state: Value, memos: Option<Value>) -> StorageWrite {
    let mut record = json!({
        "id": id,
        "conversationId": SESSION,
        "kind": kind,
        "version": 1,
        "input": {},
        "background": kind != "pi.generation",
        "abortRequested": false,
        "state": state,
    });
    if let Some(memos) = memos {
        record["memos"] = memos;
    }
    StorageWrite::Task(record)
}

fn entry(id: i64, kind: &str, model: Value, extra: Value) -> StorageWrite {
    let mut value = json!({
        "id": id,
        "conversationId": SESSION,
        "kind": kind,
        "model": model,
    });
    if let Value::Object(fields) = extra {
        for (key, field) in fields {
            value_into(&mut value, key, field);
        }
    }
    StorageWrite::Entry(value)
}

fn value_into(target: &mut Value, key: String, value: Value) {
    if let Value::Object(object) = target {
        object.insert(key, value);
    }
}

fn user_entry(id: i64, text: &str, at: i64) -> StorageWrite {
    entry(
        id,
        "pi.user",
        json!([{ "role": "user", "content": text, "timestamp": at }]),
        json!({}),
    )
}

/// `placed` 的 input 必须带它那条 entry（提交矩阵）；`queued` 不能带。
fn placed_submission(id: i64, entry: i64, request_id: &str) -> StorageWrite {
    StorageWrite::Submission(json!({
        "id": id,
        "conversationId": SESSION,
        "type": "input",
        "status": "placed",
        "entry": entry,
        "requestId": request_id,
    }))
}

/// 一个场景的整批写：会话 + （可选）状态 + 一条提交。
///
/// 幂等：`pi.live` 已经在库里的库（同一个 `NOUS_DB` 重启）直接跳过，不重复建。
/// 返回 `true` = 这次真写了。
/// 单库场景种到 `default`；多库场景用 [`seed_in`]。
pub async fn seed(session: &Session, name: &str) -> Result<bool, String> {
    seed_in(session, name, "default").await
}

/// #180：把场景种到**指定的库**。多库场景每份声明的库各调一次。
///
/// 幂等是按库的（每库自己的 `pi.live` 文档）：同一个库重启不重复写，另一个库不受影响。
pub async fn seed_in(session: &Session, name: &str, db_id: &str) -> Result<bool, String> {
    let Some(scenario) = lookup(name) else {
        return Err(format!(
            "unknown NOUS_FAUX_SCENARIO={name}（可选：{}）",
            CATALOG.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
        ));
    };
    if session
        .snapshot(LIVE)
        .await
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Ok(false);
    }
    let writes = writes_for(scenario.name, db_id);
    let outcome = session
        .commit(writes, CommitOptions::default())
        .await
        .map_err(|error| format!("seed {} in {db_id}: {error}", scenario.name))?;
    // 拒绝是**安静的**（`CommitOutcome::refused`，不是 `Err`）：漏掉这一条，一条被拒的种子
    // 会留下一个空场景 —— 那正是「空跑的绿」。
    if let Some(refusal) = outcome.refused {
        return Err(format!("seed {} in {db_id}: {refusal:?}", scenario.name));
    }
    // `#160` F3：`pi.inbox` **由生产准入路径写出来**（`harness::submissions::admit`，与
    // `POST /messages` 同一条路），不是启动时手写一张目标状态。
    if scenario.name == STEER_FOLLOWUP {
        seed_steer_followup(session).await?;
    }
    Ok(true)
}

/// 一条场景的整批写：`default` 以外的场景自带一条 `Conversation`。
fn writes_for(name: &str, db_id: &str) -> Vec<StorageWrite> {
    if name == MULTI_DB {
        // 多库场景的会话写在夹具里（每库不同的会话 id / 名字 / 正文）。
        return multi_db_writes(db_id);
    }
    let mut writes = vec![StorageWrite::Conversation(json!({ "id": SESSION }))];
    writes.extend(state_writes(name));
    writes
}

/// #180：多库场景的每库夹具：**自己的一条会话**（`default` = 1，`work` = 2）+ 两条 entry
/// + 一份 `pi.live` 基线。
///
/// 会话 id 特意不同（不是两库都 1）：隔离判据要能说「库 A 的 id 在库 B 的路由下 404」，
/// 同 id 的话「串库」根本看不出来。
fn multi_db_writes(db_id: &str) -> Vec<StorageWrite> {
    let now = NOW_MS;
    let conversation = multi_db_conversation(db_id);
    // entry id 也逐库不同（`default` 10/11，`work` 20/21）：跨库 parent 的负向哨兵需要一个
    // 「另一个库的 entry id」，否则两库同 id 就根本分不出串不串库。
    let first = multi_db_entry_base(db_id);
    let second = first + 1;
    // 会话名住在 `qrd3wh.sessions` 单例文档的 `names` 键里（`GET /v1/sessions` 的 `name`
    // 就是从这份文档读的；conversation 记录上的 `name` 不算数）。两库各写一份。
    let mut names = serde_json::Map::new();
    names.insert(conversation.to_string(), Value::String(db_id.to_string()));
    vec![
        StorageWrite::Conversation(json!({ "id": conversation, "name": db_id })),
        StorageWrite::DocumentCreate {
            id: 90,
            record: json!({
                "id": 90,
                "kind": pi_durable::storage::sessions::LEGACY_NAMES_DOCUMENT_KIND,
                "scope": { "kind": "session" },
            }),
            content: DocumentContent::Base {
                version: 0,
                value: json!({ "names": names }),
            },
        },
        StorageWrite::Entry(json!({
            "id": first,
            "conversationId": conversation,
            "kind": "pi.user",
            "model": [{ "role": "user", "content": format!("hello from {db_id}"), "timestamp": now }],
        })),
        StorageWrite::Entry(json!({
            "id": second,
            "conversationId": conversation,
            "kind": "pi.assistant",
            "model": [{ "role": "assistant", "timestamp": now + 1,
                        "content": [{ "type": "text", "text": format!("reply from {db_id}") }] }],
            "reason": "done",
        })),
        StorageWrite::DocumentCreate {
            id: LIVE,
            record: pi_durable::harness::generation::live_record(LIVE, conversation),
            content: DocumentContent::Base {
                version: 0,
                value: json!({
                    "run": { "taskId": 70, "inputs": [first], "turns": 1 }
                }),
            },
        },
    ]
}

/// 多库场景的主 entry 基号：`default` = 10，其余库从 20 起（与会话 id 同一口径）。
pub fn multi_db_entry_base(db_id: &str) -> i64 {
    if db_id == "default" {
        10
    } else {
        20
    }
}

/// 多库场景里的会话 id：`default` 是 1，其余库从 2 起（声明的库很少，两库够用）。
pub fn multi_db_conversation(db_id: &str) -> i64 {
    if db_id == "default" {
        SESSION
    } else {
        SESSION + 1
    }
}

/// 场景 7 的 inbox 由**真准入**写：会话先是一轮在跑的 run（`pi.live.run` 指着 70），
/// 两条输入因此排队 —— 一条 `steer` 且 `onAbort: keep`，一条默认（`withdraw`）。
///
/// 为什么不在夹具里手写 `{kind, submissionId, requestId}`：那不是 `InboxItem` 的形状
/// （`{mode, id, content, entry?, onAbort?}`），客户端照它写就会与真引擎分叉。
async fn seed_steer_followup(session: &Session) -> Result<(), String> {
    let now = NOW_MS.unsigned_abs();
    for (request_id, content, when_busy, on_abort) in [
        (
            "req-steer",
            "wait, answer this instead",
            WhenBusy::Steer,
            Some(OnAbort::Keep),
        ),
        ("req-follow", "then summarise the diff", WhenBusy::FollowUp, None),
    ] {
        let draft = SubmissionDraft::Input {
            content: json!(content),
            when_busy: Some(when_busy),
            when_idle: None,
            on_abort,
            entry: None,
            request_id: Some(request_id.to_string()),
            notify: None,
        };
        let outcome = pi_durable::harness::submissions::admit(session, SESSION, &draft, now)
            .await
            .map_err(|error| format!("seed {STEER_FOLLOWUP} ({request_id}): {error}"))?;
        debug_assert_eq!(
            outcome.status,
            pi_durable::types::SubmissionStatus::Queued,
            "忙会话上的输入只能进队列"
        );
    }
    Ok(())
}

/// 每条场景的状态夹具。`Provider` 场景只有空的会话，轮次由 faux 脚本驱动。
fn state_writes(name: &str) -> Vec<StorageWrite> {
    let now = NOW_MS;
    match name {
        // 1 / 11：真轮次，不需要状态。
        "multi-message" | "slow-stream" => Vec::new(),

        // 2：答完还在跑 afterRun 任务；另有一个失败的中途任务（终态不进快照，但 entry 在）。
        "afterrun" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [], "turns": 1,
                         "afterRun": { "tasks": [701] } },
            })),
            task(
                701,
                "pi.afterRun",
                json!({ "status": "running", "checkpoint": { "phase": "run" } }),
                None,
            ),
            user_entry(10, "run the checks", now),
            entry(
                11,
                "pi.assistant",
                json!([{ "role": "assistant", "timestamp": now + 1,
                         "content": [{ "type": "text", "text": "done, hooks still running" }] }]),
                json!({ "reason": "done" }),
            ),
            // `done` 的 input 必须带 entry + answer（矩阵）；这里只演 afterRun，不给终态提交。
        ],

        // 3：重试退避 + 延后轮询 + turns 到上限的 runFailure。
        "retry-poll-limit" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [11], "turns": 5, "first": 12 },
                "generation": {
                    "attempt": 3,
                    "startedAt": now,
                    "retry": { "at": now + 5_000, "error": "rate limited" },
                    "deferred": { "pollAt": now + 9_000 }
                },
                "runFailure": { "taskId": 70, "inputs": [11], "reason": "turn_limit" }
            })),
            task(
                70,
                "pi.generation",
                json!({ "status": "sleeping", "until": now + 5_000,
                         "checkpoint": { "phase": "retry" } }),
                None,
            ),
            user_entry(11, "keep going", now),
        ],

        // 4：工具槽 sleeping / waiting（park 的两种），任务里也各有一个。
        "park" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [11], "turns": 1 },
                "generation": { "attempt": 1, "startedAt": now },
                "tools": [
                    { "callId": "call-sleep", "name": "wait", "status": "sleeping", "taskId": 71 },
                    { "callId": "call-join", "name": "join", "status": "waiting", "taskId": 72 }
                ]
            })),
            task(
                71,
                "pi.tool",
                json!({ "status": "sleeping", "until": now + 60_000,
                         "signals": [{ "signal": "ci.done", "key": "ci-1" }],
                         "checkpoint": { "phase": "call" } }),
                None,
            ),
            task(
                72,
                "pi.tool",
                json!({ "status": "waiting", "on": [71], "policy": "any",
                         "checkpoint": { "phase": "call" } }),
                None,
            ),
            user_entry(11, "wait for ci", now),
        ],

        // 5：审批门 —— 等的那个、已到还没消费的、以及一个过期值（closed 的视觉）。
        "approval" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [11], "turns": 1 },
                "tools": [{ "callId": "call-approve", "name": "bash", "status": "sleeping", "taskId": 73 }]
            })),
            task(
                73,
                "pi.tool",
                json!({ "status": "sleeping", "until": now + 86_400_000,
                         "signals": [{ "signal": "app.approval", "key": "approve" }],
                         "checkpoint": { "phase": "call" } }),
                Some(json!({
                    "pi.signal.app.approval/approve": { "version": 1, "value": { "allow": true } },
                    "pi.signal.app.approval/old": { "version": 1, "expired": true }
                })),
            ),
            user_entry(11, "rm -rf build", now),
        ],

        // 6：父工具 + 两个嵌套槽（一个 append 输出、一个已结算的 set 输出）。
        "nested" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [11], "turns": 1 },
                "tools": [{ "callId": "call-1", "name": "script", "status": "running", "taskId": 71,
                            "output": "step 1\n" }],
                "nestedTools": [
                    { "callId": "call-1/a", "parentCallId": "call-1", "parentTaskId": 71, "taskId": 72,
                      "name": "search", "status": "running", "arguments": { "q": "x" },
                      "output": "partial" },
                    { "callId": "call-1/b", "parentCallId": "call-1", "parentTaskId": 71, "taskId": 73,
                      "name": "read", "status": "done", "arguments": { "path": "a" },
                      "output": "whole", "summary": { "isError": false, "durationMs": 3 } }
                ]
            })),
            task(71, "pi.tool", json!({ "status": "running", "checkpoint": { "phase": "call" } }), None),
            user_entry(11, "run the script", now),
        ],

        // 7：**inbox 走真准入写**（见 [`seed_steer_followup`]）。这里只放「会话正在跑」的布景：
        // `pi.live.run` 指着 70，于是两条提交在准入时都只能排队；一条 `onAbort: keep`。
        // 排队项本身**不**在这里写 —— 手写 `{kind, submissionId, requestId}` 是旧形状
        // （`#160` F2）。abi 行为：`POST /v1/sessions/1/messages`（忙 → 排队）与
        // `POST /v1/sessions/1/abort`（keep 留着 / 其余撤）都是生产的真路径。
        "steer-followup" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [12], "turns": 1, "first": 11 },
                "generation": { "attempt": 1, "startedAt": now }
            })),
            task(
                70,
                "pi.generation",
                json!({ "status": "running", "checkpoint": { "phase": "request" } }),
                None,
            ),
            placed_submission(12, 11, "req-first"),
            user_entry(11, "first", now),
        ],

        // 8：上下文的切点 = 那条 `pi.reset`（带 handoff 正文）；旧 entry 仍在历史里。
        "reset-handoff" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [], "turns": 1, "first": 12 }
            })),
            user_entry(10, "before the handoff", now),
            entry(
                12,
                "pi.reset",
                json!([{ "role": "user", "content": "handoff: continue from here", "timestamp": now + 1 }]),
                // 落库时 `head: "self"` 一定被翻成这条 entry 自己的 id（`submissions.rs`），
                // 夹具直接写翻好的形状。
                json!({ "head": 12 }),
            ),
        ],

        // 9：一个在跑的压缩 + 上一次 overflow 的失败；历史里有一条摘要 entry。
        "compaction" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [11], "turns": 1 },
                "compactions": [{ "taskId": 80, "trigger": "threshold", "attempt": 1 }],
                "compactionFailure": { "taskId": 81, "trigger": "overflow", "error": "context too long" }
            })),
            task(80, "pi.compaction", json!({ "status": "running", "checkpoint": { "phase": "summarize" } }), None),
            user_entry(10, "old context", now),
            entry(
                20,
                "pi.compaction",
                json!([{ "role": "user", "timestamp": now + 1,
                         "content": [{ "type": "text", "text": "<summary>old context</summary>" }] }]),
                json!({ "head": 10 }),
            ),
            user_entry(21, "new context", now + 2),
        ],

        // 10：kill -9 之后**恢复完**的现场：历史里只有一个 assistant 气泡（半截 + 续写），
        // `pi.live` 里没有 generation（那一轮已经收尾）。启动扫描不会碰它 —— 现场是稳定的，
        // 而「半截正文还没收尾」那个中间态由 `turn_resume_orphans.rs` 在真重启上验。
        "recovered" => vec![
            live_write(json!({
                "run": { "taskId": 70, "inputs": [], "turns": 1 }
            })),
            user_entry(11, "say something", now),
            entry(
                12,
                "pi.assistant",
                json!([{ "role": "assistant", "timestamp": now + 1,
                         "content": [{ "type": "text", "text": "half an answer + rest" }] }]),
                json!({ "reason": "done" }),
            ),
        ],

        // 追加（#168，`covers: 0`）：上下文排除 / 恢复的可写现场 —— 会话**空闲**（没有 `pi.live.run`），
        // 三段带 `model` 的历史都可以当排除目标。客户端 POST 之后由引擎追加
        // `pi.context-edit`、发 `entry_appended`、并在重连快照里给出灰态。
        "context-edit" => vec![
            user_entry(10, "one", now),
            entry(
                11,
                "pi.assistant",
                json!([{ "role": "assistant", "timestamp": now + 1,
                         "content": [{ "type": "text", "text": "two" }] }]),
                json!({ "reason": "done" }),
            ),
            user_entry(12, "three", now + 2),
        ],

        // #180：多库场景（`default` 那份；`work` 由 `seed_in` 逐库写）。
        "multi-db" => multi_db_writes("default"),

        other => {
            // 目录与分支必须一一对应：漏一条就是判据空转。
            debug_assert!(false, "scenario {other} has no state fixture");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_covers_the_tickets_eleven_scenarios_with_unique_names() {
        let mut names: Vec<_> = CATALOG.iter().map(|scenario| scenario.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), CATALOG.len(), "场景名不许重复");
        // #156 §6 的 11 条一条不少（`covers` 1..=11）；`covers: 0` 是追加场景
        // （`#168` 的 `context-edit`），不算进那张编号表。
        let mut covers: Vec<_> = CATALOG
            .iter()
            .map(|scenario| scenario.covers)
            .filter(|covers| *covers != 0 && *covers <= 11)
            .collect();
        covers.sort_unstable();
        assert_eq!(covers, (1..=11).collect::<Vec<u8>>(), "票面 11 条一条不少");
        let appended: Vec<_> = CATALOG
            .iter()
            .filter(|scenario| scenario.covers == 0)
            .map(|scenario| scenario.name)
            .collect();
        assert_eq!(appended, ["context-edit"], "追加场景要显式列在这里");
        // #180：声明多库的场景只能有一个（它自己的库由 `databases_for` 给）。
        let multi: Vec<_> = CATALOG
            .iter()
            .filter(|scenario| !scenario.databases.is_empty())
            .map(|scenario| scenario.name)
            .collect();
        assert_eq!(multi, [MULTI_DB], "多库场景要显式列在这里");
        assert_eq!(lookup(MULTI_DB).unwrap().covers, 12, "多库场景不在 §6 的编号表里");
    }

    /// #180：多库场景声明两库；其余场景只写 `default`；未知名字 → 拒绝启动的理由。
    #[test]
    fn databases_for_declares_the_scenario_databases_and_rejects_unknown_names() {
        assert_eq!(
            databases_for(MULTI_DB).unwrap(),
            vec!["default".to_string(), "work".to_string()]
        );
        assert_eq!(databases_for("park").unwrap(), vec!["default".to_string()]);
        assert!(databases_for("nope").is_err(), "未知场景名不许静默放过");
        // 两库的会话 id 不同（隔离判据靠它区分「串库」）。
        assert_ne!(
            multi_db_conversation("default"),
            multi_db_conversation("work")
        );
    }

    #[test]
    fn every_catalog_entry_has_a_state_branch_or_is_provider_driven() {
        for scenario in CATALOG {
            // `debug_assert!(false)` 的兜底分支会被这条测试抓住：Provider 场景之外，
            // 每条都必须有夹具（否则真实场景启动后只有一个空会话）。
            let writes = state_writes(scenario.name);
            if scenario.source == Source::Provider {
                assert!(writes.is_empty(), "{} 是纯 provider 场景", scenario.name);
            } else {
                assert!(!writes.is_empty(), "{} 缺状态夹具", scenario.name);
            }
        }
    }

    /// `#160` F5：11 条逐条标注「真行为驱动 / 静态状态布景」，且**文档表与目录一致**。
    ///
    /// 为什么拿 `include_str!` 比：这一列是给 Desk 与验收看的结论，最容易在改场景时只说一半
    /// （布景被当成「功能本体通过」）。文档与代码有一边漂了，这条就红。
    #[test]
    fn every_scenario_labels_its_evidence_and_the_doc_agrees() {
        let doc = include_str!("../../../../docs/faux-scenarios.md");
        for scenario in CATALOG {
            let row = doc
                .lines()
                .find(|line| line.starts_with(&format!("| {}", scenario.covers)))
                .unwrap_or_else(|| panic!("文档缺场景 {} 那一行", scenario.covers));
            assert!(row.contains(scenario.name), "第 {} 行的名字不对：{row}", scenario.covers);
            assert!(
                row.contains(scenario.evidence.label()),
                "第 {} 行（{}）要把证据写成「{}」：{row}",
                scenario.covers,
                scenario.name,
                scenario.evidence.label()
            );
        }
        // 布景不许自称「真行为驱动」：来源与证据不能自相矛盾。
        for scenario in CATALOG {
            if scenario.evidence == Evidence::Driven {
                assert_eq!(
                    scenario.source,
                    Source::Provider,
                    "{} 说是真行为驱动，来源却是状态夹具",
                    scenario.name
                );
            }
        }
    }

    #[test]
    fn an_unknown_name_says_what_is_available() {
        assert!(lookup("nope").is_none());
        assert!(lookup("multi-message").is_some());
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use nous_sessions::source::{ImportedSource, SessionSource};

    #[tokio::test]
    async fn a_seeded_scenario_is_visible_through_the_read_projection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nous.db");
        let session = Session::open(&path).unwrap();
        assert!(seed(&session, "park").await.unwrap(), "首次 seed 真写库");
        assert!(!seed(&session, "park").await.unwrap(), "第二次 seed 幂等");
        drop(session);

        let source = ImportedSource::open(&path).unwrap();
        let sessions = source.sessions().unwrap();
        assert_eq!(sessions.len(), 1, "会话要出现在 /v1/sessions");
        assert_eq!(sessions[0].id, SESSION);
        let view = source.snapshot_view(SESSION).unwrap();
        assert!(view.seq.unwrap() >= 1);
        assert_eq!(view.tasks.len(), 2, "park 场景两个活任务：{:?}", view.tasks);
        assert!(view.live.as_ref().unwrap()["tools"].is_array());
    }
}
