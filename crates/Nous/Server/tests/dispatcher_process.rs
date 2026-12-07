//! #73 的进程级判据：真起 nous-app 子进程，用短间隔驱动常驻节拍。
//!
//! 接缝是进程的外部面：`listening on` 行、`GET /v1/triggers` 与 durable 库里的 tick 行。
//! 这里故意不直接调 dispatcher 的库函数 —— 只验证「装配处真的起了节拍」这一件事。

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

fn app() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nous-app"))
}

fn spawn_app(dir: &std::path::Path, port: u16) -> Child {
    let mut child = app()
        .env("NOUS_LISTEN", format!("127.0.0.1:{port}"))
        .env("NOUS_DB", dir.join("nous.db"))
        .env("NOUS_PLUGINS_DB", dir.join("nous-plugins.db"))
        // token 文件指到临时目录里一个不存在的路径：否则会读到 `$HOME/.config/nous/token`
        // （开发机上真有），/v1/triggers 直接 401 —— 判据就变成「这台机器有没有 token 文件」。
        .env("NOUS_TOKEN_FILE", dir.join("no-token"))
        .env("NOUS_DISPATCHER_INTERVAL_MS", "40")
        .env("NOUS_ORIGIN", format!("http://127.0.0.1:{port}"))
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("nous-app 子进程起得来");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout piped"));
    let mut stderr = BufReader::new(child.stderr.take().expect("stderr piped"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let startup = loop {
        let mut line = String::new();
        if stdout.read_line(&mut line).expect("读得到 stdout") > 0 {
            assert!(
                line.starts_with("listening on "),
                "启动行应该是 listening on ...，实得：{line}"
            );
            break line;
        }
        let mut error_line = String::new();
        let _ = stderr.read_line(&mut error_line);
        if Instant::now() >= deadline {
            panic!("5 秒内没读到 listening on；stderr：{error_line}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = startup;
    child
}

fn get_scheduler(port: u16) -> Value {
    let body = std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "2",
            &format!("http://127.0.0.1:{port}/v1/triggers"),
        ])
        .output()
        .expect("curl 可用");
    assert!(
        body.status.success(),
        "GET /v1/triggers 失败：{}",
        String::from_utf8_lossy(&body.stderr)
    );
    serde_json::from_slice::<Value>(&body.stdout)
        .expect("返回合法 JSON")
        .get("scheduler")
        .cloned()
        .expect("scheduler 段存在")
}

fn tick_count(dir: &std::path::Path) -> i64 {
    let conn = rusqlite::Connection::open_with_flags(
        dir.join("databases/default/nous.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("临时库可读");
    // `kind` 是 SQLite 里的索引编码字符串（带引号），不拿字面量猜；按 record 原文数。
    conn.query_row(
        "SELECT count(*) FROM tasks WHERE record LIKE '%nous.dispatcher.tick%'",
        [],
        |row| row.get(0),
    )
    .expect("tick 行可数")
}

fn tick_seq(dir: &std::path::Path) -> Option<i64> {
    let conn = rusqlite::Connection::open_with_flags(
        dir.join("databases/default/nous.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("临时库可读");
    conn.query_row(
        "SELECT json_extract(record, '$.input.seq') FROM tasks \
         WHERE record LIKE '%nous.dispatcher.tick%' LIMIT 1",
        [],
        |row| row.get(0),
    )
    .ok()
}

/// 等「拍号往前走到至少 want」——心跳是**一行在推进**，不是一堆行在堆。
///
/// （旧实现每拍插一条新行，所以当年这条判据等的是 `count(*) >= 2`；单行化之后
/// 行数恒定 1，能证明「循环真的在跑」的只有 `input.seq` 在涨。）
fn wait_for_seq_at_least(dir: &std::path::Path, want: i64, timeout: Duration) -> i64 {
    let deadline = Instant::now() + timeout;
    let mut seen = -1;
    while Instant::now() < deadline {
        match tick_seq(dir) {
            Some(seq) if seq >= want => return seq,
            Some(seq) => seen = seq,
            None => {}
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{} 内拍号只走到 {seen}，期望至少 {want}", timeout.as_secs_f64());
}

#[test]
fn production_process_runs_a_real_dispatcher_tick_loop() {
    let dir = tempfile::tempdir().unwrap();
    // 先建库（#176：默认库已住在 databases/default/ 下），让进程启动前 lastTickAt 诚实地是 null。
    // 建完即关（不能留一个还开着的写者）。直接建在 databases/default/ —— 启动的对账会领养它。
    let default_dir = dir.path().join("databases/default");
    std::fs::create_dir_all(&default_dir).unwrap();
    drop(pi_durable::Storage::open(default_dir.join("nous.db")).unwrap());
    drop(nous_store::Store::open(default_dir.join("nous-plugins.db")).unwrap());
    assert_eq!(tick_count(dir.path()), 0);

    let port = 47_900 + (std::process::id() % 500) as u16;
    let mut child = spawn_app(dir.path(), port);

    // 等拍号至少走到 1：证明是常驻循环，而不是启动时写死的一条。
    let seq = wait_for_seq_at_least(dir.path(), 1, Duration::from_secs(5));
    let scheduler = get_scheduler(port);
    assert!(
        scheduler["lastTickAt"].is_i64(),
        "lastTickAt 必须从 null 变成真时刻：{scheduler}"
    );
    assert!(seq >= 1, "拍号必须已经推进：{seq}");
    // 2026-12-01：心跳是**一个固定的位置**，不是流水账 —— 跑多久都只许一行。
    assert_eq!(tick_count(dir.path()), 1, "tick 行数必须恒定 1（原地更新，不追加历史）");

    // 停进程后 tick 不再增长（任务随 runtime 收敛，不留孤儿）。
    child.kill().expect("子进程可杀");
    let _ = child.wait();
    std::thread::sleep(Duration::from_millis(200));
    let stopped = tick_count(dir.path());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(tick_count(dir.path()), stopped, "进程停了 tick 不许继续增长");
}
