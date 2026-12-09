//! D13 运维动作的进程级判据：临时 DB 上 backup → check、active-tasks、--version 自哈希。
//! D12 的拒绝启动也在这里按真进程验一次（cwd=/ → 78 + `refuse: workdir-missing`）。

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

fn app() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nous-app"))
}

fn source_db(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("source.db");
    let _storage = pi_durable::Storage::open(&path).unwrap();
    path
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn version_line_uses_the_running_binary_hash() {
    let output = app().arg("--version").output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let line = stdout(&output);
    // 版本号从 crate 自身读，不写死：写死的话每升一次版本就要改一次测试
    // （两处真相 -> 迟早有一条红得莫名其妙）。
    let expected_prefix = concat!("nous-app ", env!("CARGO_PKG_VERSION"), " (build ");
    assert!(
        line.starts_with(expected_prefix) && line.ends_with(")\n"),
        "unexpected version line: {line}（期望以 {expected_prefix} 开头）"
    );
    let build = line
        .split("build ")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .trim();
    assert_eq!(build.len(), 8, "build 必须是 sha256 前 8 位");
    assert!(build.chars().all(|c| c.is_ascii_hexdigit()));

    // 磁盘字节 / 进程自哈希：同一份二进制必须同值。
    let bytes = std::fs::read(env!("CARGO_BIN_EXE_nous-app")).unwrap();
    let expected = {
        let encoded = bash_sha256(&bytes);
        encoded[..8].to_string()
    };
    assert_eq!(build, expected);
}

/// 用系统 `sha256sum` 算同一个文件的哈希：这里只是测试对第三方实现的独立核对。
fn bash_sha256(bytes: &[u8]) -> String {
    use std::io::Write;
    let mut child = Command::new("sha256sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("sha256sum 必须可用");
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace().next().unwrap().to_string()
}

#[test]
fn backup_then_check_prints_exactly_two_lines() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_db(dir.path());
    let backup = dir.path().join("backup.db");

    let output = app()
        .arg("--backup")
        .arg(&backup)
        .env("NOUS_DB", &source)
        .output()
        .unwrap();
    assert!(output.status.success(), "backup failed: {}", stderr(&output));
    assert!(backup.exists());

    let output = app().arg("--check").arg(&backup).output().unwrap();
    assert!(output.status.success(), "check failed: {}", stderr(&output));
    let text = stdout(&output);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 2, "check 固定两行: {lines:?}");
    assert_eq!(lines[0], "quick_check=ok");
    assert!(
        lines[1].strip_prefix("schema=").unwrap().parse::<u32>().unwrap() >= 1,
        "schema 必须是数字: {lines:?}"
    );
}

#[test]
fn active_tasks_uses_terminal_gate() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_db(dir.path());
    let output = app()
        .arg("--active-tasks")
        .env("NOUS_DB", &source)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "0", "新库没有未收尾的任务");
}

/// #91 判据 2：闸门只数**在飞**的任务。
///
/// `sleeping` 是触发器排队（库里 7,805 条的历史就是这么来的），`terminal` 已收尾 ——
/// 两者都不算"有活"。把 `sleeping` 算进去会让升级永久被拒（2026-11-22 实测）。
#[test]
fn active_tasks_ignores_sleeping_and_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gated.db");
    let session = pi_durable::session::Session::open(&path).unwrap();
    let task = |id: i64, status: &str| {
        pi_durable::StorageWrite::Task(json!({
            "id": id,
            "conversationId": 1,
            "kind": "pi.generation",
            "version": 1,
            "input": {},
            "background": false,
            "abortRequested": false,
            "state": { "status": status },
        }))
    };
    // 六个状态各一条：只有 pending / running / waiting / completing 在飞。
    let writes = vec![
        pi_durable::StorageWrite::Conversation(json!({ "id": 1 })),
        task(10, "pending"),
        task(11, "running"),
        task(12, "waiting"),
        task(13, "sleeping"),
        task(14, "completing"),
        task(15, "terminal"),
    ];
    futures::executor::block_on(session.commit(
        writes,
        pi_durable::session::CommitOptions::default(),
    ))
    .expect("种子提交失败");

    let output = app()
        .arg("--active-tasks")
        .env("NOUS_DB", &path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output).trim(),
        "4",
        "六条任务里只有 4 条在飞（pending/running/waiting/completing）；sleeping 与 terminal 不算"
    );

    // 只剩 sleeping 时必须是 0 —— 这正是 j1900 升级被拒的那一库。
    let only_sleeping = dir.path().join("only-sleeping.db");
    let session = pi_durable::session::Session::open(&only_sleeping).unwrap();
    futures::executor::block_on(session.commit(
        vec![
            pi_durable::StorageWrite::Conversation(json!({ "id": 1 })),
            task(10, "sleeping"),
            task(11, "sleeping"),
        ],
        pi_durable::session::CommitOptions::default(),
    ))
    .unwrap();
    let output = app()
        .arg("--active-tasks")
        .env("NOUS_DB", &only_sleeping)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output).trim(),
        "0",
        "只有 sleeping（触发器排队）时不许拦住升级"
    );
}

/// #58 判据 4：`nous-app --triggers` 与 HTTP 端点**逐字节相同**（同一函数、同一序列化）。
///
/// CLI 的 lastTickAt 恒为 null（CLI 里没有调度循环），now_ms 也随时间漂 —— 所以把
/// HTTP 侧的比对面固定在同一口径：两边都从同一份库文件出发，走同一个
/// `observation_report`，直接比函数输出与 CLI stdout 的 JSON。
#[test]
fn triggers_cli_prints_the_same_json_as_the_endpoint_reader() {
    let dir = tempfile::tempdir().unwrap();
    let durable_db = dir.path().join("nous.db");
    let _storage = pi_durable::Storage::open(&durable_db).unwrap();
    let trigger_db = dir.path().join("nous-plugins.db");
    let store = nous_store::Store::open(&trigger_db).unwrap();

    // 造一个真触发器 + 两笔账（done + skipped）。
    let trigger = nous_store::Trigger::new(
        nous_store::NewTriggerDefinition {
            code: "nightly_digest",
            name: "夜报",
            spec: r#"{"spec_version":1,"schedule":null,"on":null}"#,
            template_ref: r#"{"kind":"preset","ref":"nightly"}"#,
            fires_allowed_by: r#"[{"kind":"system","id":"cron"},{"kind":"system","id":"local"}]"#,
            target: r#"{"kind":"new"}"#,
            policy: "serial",
        },
        1_000,
        Some(&store),
    )
    .unwrap();
    store.update_definition(trigger.code(), &trigger.definition_json()).unwrap();
    store.record_fire("nightly_digest", 7_000, &nous_store::FireRecord::default()).unwrap();
    store.mark_done("nightly_digest", 7_000).unwrap();
    store.record_fire("nightly_digest", 8_000, &nous_store::FireRecord::default()).unwrap();
    store.mark_skipped("nightly_digest", 8_000).unwrap();

    let output = app()
        .arg("--triggers")
        .env("NOUS_DB", &durable_db)
        .env("NOUS_PLUGINS_DB", &trigger_db)
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let cli_json: Value = serde_json::from_str(stdout(&output).trim()).expect("CLI 输出必须是合法 JSON");

    // 同一份库 + 同一个函数：triggers 数组与端点读口**逐字节**相同（判据 4）。
    // scheduler 段不比：CLI 用真时钟、HTTP 侧测试用固定 0 —— 计时字段本来就随时刻漂。
    let store = nous_store::Store::open(&trigger_db).unwrap();
    let definitions = trigger_core::TriggerRuntime::open_definitions_only(&store).unwrap();
    let endpoint_reader =
        trigger_core::observation_report(&store, &definitions, None, 0).unwrap();
    // **逐字节**：比 stdout 原文，不是比解析后的 Value —— 比 Value 的话，CLI 换成
    // `to_string_pretty` 也照样绿（实测：故意弄脏成 pretty，这条判据不红），
    // 而票面要的正是「同一份序列化」。字段顺序、键名、缩进任何一处漂都要红。
    // CLI 侧没有调度循环：lastTickAt=null、lagMs=0，两个时刻下的 body 因此完全相同，
    // 可以直接比整段 —— 不用挖掉 scheduler 段。
    let expected = serde_json::to_string(&endpoint_reader).unwrap();
    assert_eq!(
        stdout(&output).trim_end_matches('\n'),
        expected,
        "CLI 与端点读口必须逐字节相同（#58 判据 4）"
    );
    assert_eq!(cli_json["triggers"][0]["counts"]["done"], json!(1));
    assert_eq!(cli_json["triggers"][0]["counts"]["skipped"], json!(1));
    assert_eq!(cli_json["triggers"][0]["lastFire"]["state"], json!("skipped"));
}

#[test]
fn missing_workdir_refuses_with_78_and_slug() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_db(dir.path());
    let output = app()
        .current_dir("/")
        .env("NOUS_DB", &source)
        .env_remove("NOUS_LISTEN")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(78), "stderr: {}", stderr(&output));
    let message = stderr(&output);
    assert!(message.contains("refuse: workdir-missing"), "{message}");
    assert!(message.contains("WorkingDirectory="), "{message}");
}

#[test]
fn refusal_exit_code_is_refused_not_generic() {
    // 与源码常量同值；判据 2b 也在 verify.sh 里做文本级核对。
    assert_eq!(nous_server::refusal::EXIT_REFUSED, 78);
}

/// 工作空间（Box 插件）：`nous-app --boxes` 与 `nous_box::routes::snapshot_value`
/// **逐字节相同**（同一个视图函数，CLI 不另写 SQL）。
#[test]
fn boxes_cli_prints_the_same_json_as_the_endpoint_reader() {
    let dir = tempfile::tempdir().unwrap();
    let durable_db = dir.path().join("nous.db");
    let _storage = pi_durable::Storage::open(&durable_db).unwrap();
    let plugins_db = dir.path().join("nous-plugins.db");
    let store = nous_box::BoxStore::open(&plugins_db).unwrap();
    let root = store
        .create(
            nous_box::NewBox { parent: None, name: "工作台".into(), description: String::new() },
            1_000,
        )
        .unwrap();
    let child = store
        .create(
            nous_box::NewBox { parent: Some(root.id), name: "前端".into(), description: String::new() },
            2_000,
        )
        .unwrap();
    store
        .write_section(
            child.id,
            "笔记",
            nous_box::SectionWrite { body: Some("最深一层".into()), ..Default::default() },
            3_000,
        )
        .unwrap();

    let output = app()
        .arg("--boxes")
        .env("NOUS_DB", &durable_db)
        .env("NOUS_PLUGINS_DB", &plugins_db)
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    // 同一个函数：比 stdout 原文，不是比解析后的 Value。
    let expected = serde_json::to_string(
        &nous_box::routes::snapshot_value(&store.snapshot().unwrap()),
    )
    .unwrap();
    assert_eq!(stdout(&output).trim_end_matches('\n'), expected);

    // 父不存在 = 404 语义，CLI 也一样拒绝（不是悄悄建成根）。
    let missing = store.create(
        nous_box::NewBox { parent: Some(999), name: "孤儿".into(), description: String::new() },
        4_000,
    );
    assert!(missing.is_err());
}
