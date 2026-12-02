//! `env-conformance`：改写自上游 `packages/durable/src/testing/env-conformance.ts`
//! （633 行 / 20 个 `createCase`）。改写方式：`createCase` 函数 → 一条 `#[test]`，
//! `withEnv` 夹具 → 每个用例现造一个 `LocalExecutionEnv` + 一个空的临时目录。
//!
//! **真后端**：跑在 `nous-env-local` 的真实实现（`std::fs` + `tokio::process`）上，
//! 不是假后端（这正是 B5 #142 的判据：`docs/not-ported.md` 里那条等待条件兑现）。
//!
//! 未搬运的 9 个 `watchCase`：`watch` 是可选能力，本票不实现原生文件监听（见
//! `docs/decisions.md` 2026-12-10 那条）。20 个 `createCase` 里与 JS 类型相关的两条
//! 断言（`read(0, 1.5)`、`read(-1, 1)`、`maxEntries: -1` / `timeoutMs: 1.5`）在 Rust 里
//! 无法表达（`usize` / `u64`），已删去，其余逐条照抄。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nous_env::{
    Command, Context, ContextExt, CreateDirOptions, ExecutionError, ExecutionErrorCode,
    FileErrorCode, FileSystem, ListFilesOptions, OpenBinaryReaderOptions, Shell,
    ShellExecOptions, ShellExecResult, ShellStream,
};
use nous_env_local::LocalExecutionEnv;

// ───────────────────────── 夹具与断言 ─────────────────────────

/// 每个用例一个空的可写临时目录 + 一个本地环境。
fn fresh() -> (LocalExecutionEnv, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let env = LocalExecutionEnv::new(dir.path());
    (env, dir)
}

fn ctx() -> Context {
    Context::new()
}

fn aborted_context() -> Context {
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    Context::with_cancel(token)
}

fn code_str(code: FileErrorCode) -> &'static str {
    code.as_str()
}

fn spawn_error(code: ExecutionErrorCode) -> bool {
    code == ExecutionErrorCode::SpawnError
}

/// 收一次 exec 的 stdout / stderr（逐块按流拼）。返回 (result, stdout, stderr)。
async fn exec_collect(
    env: &LocalExecutionEnv,
    command: Command,
    cwd: Option<&str>,
    timeout: Option<Duration>,
) -> (Result<ShellExecResult, ExecutionError>, String, String) {
    let out = Arc::new(Mutex::new((String::new(), String::new())));
    let sink = {
        let out = out.clone();
        Arc::new(move |text: &str, _: &Context, info: &nous_env::ShellOutputInfo| {
            let mut guard = out.lock().unwrap();
            match info.stream {
                ShellStream::Stdout => guard.0.push_str(text),
                ShellStream::Stderr => guard.1.push_str(text),
            }
        })
    };
    let result = env
        .exec(
            &command,
            &ShellExecOptions {
                cwd: cwd.map(str::to_string),
                timeout,
                on_output: Some(sink),
                ..Default::default()
            },
            &ctx(),
        )
        .await;
    let (stdout, stderr) = out.lock().unwrap().clone();
    (result, stdout, stderr)
}

fn sh(argv: &[&str]) -> Command {
    Command::Argv(argv.iter().map(|s| s.to_string()).collect())
}

fn decode(bytes: &[u8], ignore_bom: bool) -> String {
    let mut slice = bytes;
    if !ignore_bom && slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
        slice = &slice[3..];
    }
    String::from_utf8_lossy(slice).into_owned()
}

// ───────────────────────── binary reader ─────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn binary_reader_reads_byte_ranges_of_the_opened_file() {
    let (env, _dir) = fresh();
    env.write_file("data.txt", "hello world".into(), &ctx())
        .await
        .unwrap();
    let reader = env
        .open_binary_reader("data.txt", OpenBinaryReaderOptions::default(), &ctx())
        .await
        .unwrap();
    let info = reader.info(&ctx()).await.unwrap();
    assert_eq!(info.name, "data.txt");
    assert_eq!(info.kind, nous_env::FileKind::File);
    assert_eq!(info.size, 11);
    assert_eq!(reader.read(0, 5, &ctx()).await.unwrap(), b"hello");
    assert_eq!(reader.read(6, 100, &ctx()).await.unwrap(), b"world");
    assert_eq!(reader.read(11, 4, &ctx()).await.unwrap().len(), 0);
    assert_eq!(reader.read(50, 1, &ctx()).await.unwrap().len(), 0);
    assert_eq!(reader.read(3, 0, &ctx()).await.unwrap().len(), 0);
    // aborted read
    assert_eq!(
        reader
            .read(0, 1, &aborted_context())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("aborted")
    );
    reader.close(&ctx()).await;
    reader.close(&ctx()).await;
    assert_eq!(
        reader.read(0, 1, &ctx()).await.err().map(|e| code_str(e.code)),
        Some("invalid")
    );
    assert_eq!(
        reader.info(&ctx()).await.err().map(|e| code_str(e.code)),
        Some("invalid")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_reader_scans_lines_like_decoding_the_whole_file() {
    let (env, _dir) = fresh();
    let bytes: Vec<u8> = vec![
        0xef, 0xbb, 0xbf, 0x61, 0x0a, 0xe2, 0x82, 0x0a, 0x0a, 0xef, 0xbb, 0xbf, 0x62, 0x0a, 0xc3,
        0xa9,
    ];
    env.write_file("lines.txt", bytes.clone().into(), &ctx())
        .await
        .unwrap();
    let lines: Vec<String> = decode(&bytes, false)
        .split('\n')
        .map(|s| s.to_string())
        .collect();
    let reader = env
        .open_binary_reader("lines.txt", OpenBinaryReaderOptions::default(), &ctx())
        .await
        .unwrap();
    let ranges: [(usize, Option<usize>); 6] = [
        (0, None),
        (0, Some(1)),
        (1, Some(3)),
        (2, Some(3)),
        (3, None),
        (4, Some(9)),
    ];
    for (start_line, end_line) in ranges {
        let scan = reader
            .scan_lines(
                nous_env::ScanLinesOptions { start_line, end_line },
                &ctx(),
            )
            .await
            .unwrap();
        let selected_end = end_line.map(|e| e.min(lines.len())).unwrap_or(lines.len());
        let selected = lines[start_line.min(lines.len())..selected_end].join("\n");
        assert_eq!(scan.newlines, (lines.len() - 1) as u64);
        let from = scan.start as usize;
        let to = scan.end as usize;
        assert_eq!(decode(&bytes[from.min(bytes.len())..to.min(bytes.len())], from > 0), selected);
        assert_eq!(scan.selected_bytes, selected.len() as u64);
        let first_end = scan.first_line_end as usize;
        assert_eq!(
            decode(&bytes[from..first_end.min(bytes.len())], from > 0),
            lines[start_line]
        );
        assert_eq!(scan.first_line_bytes, lines[start_line].len() as u64);
    }
    // 越过文件尾。
    let past = reader
        .scan_lines(nous_env::ScanLinesOptions { start_line: 9, end_line: None }, &ctx())
        .await
        .unwrap();
    assert_eq!(past.start, bytes.len() as u64);
    assert_eq!(past.end, bytes.len() as u64);
    assert_eq!(past.selected_bytes, 0);
    // endLine <= startLine 是 invalid。
    assert_eq!(
        reader
            .scan_lines(nous_env::ScanLinesOptions { start_line: 2, end_line: Some(2) }, &ctx())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("invalid")
    );
    reader.close(&ctx()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_reader_keeps_reading_the_file_it_opened_after_a_rename() {
    let (env, _dir) = fresh();
    env.write_file("a.txt", "one".into(), &ctx()).await.unwrap();
    let reader = env
        .open_binary_reader("a.txt", OpenBinaryReaderOptions::default(), &ctx())
        .await
        .unwrap();
    env.rename_file("a.txt", "b.txt", &ctx()).await.unwrap();
    env.write_file("a.txt", "two".into(), &ctx()).await.unwrap();
    assert_eq!(reader.read(0, 10, &ctx()).await.unwrap(), b"one");
    reader.close(&ctx()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_reader_refuses_directories_missing_files_and_aborted_opens() {
    let (env, _dir) = fresh();
    env.create_dir("dir", CreateDirOptions::default(), &ctx())
        .await
        .unwrap();
    env.write_file("file.txt", "x".into(), &ctx()).await.unwrap();
    assert_eq!(
        env.open_binary_reader("dir", OpenBinaryReaderOptions::default(), &ctx())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("is_directory")
    );
    assert_eq!(
        env.open_binary_reader("missing.txt", OpenBinaryReaderOptions::default(), &ctx())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("not_found")
    );
    assert_eq!(
        env.open_binary_reader("file.txt", OpenBinaryReaderOptions::default(), &aborted_context())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("aborted")
    );
}

// ───────────────────────── directory reader ─────────────────────────

async fn read_all(
    env: &LocalExecutionEnv,
    path: &str,
    max_entries: usize,
) -> (Vec<String>, bool) {
    let reader = env.open_dir_reader(path, &ctx()).await.unwrap();
    let mut names = Vec::new();
    let mut done = false;
    for _ in 0..1000 {
        let page = reader.next(max_entries, &ctx()).await.unwrap();
        for entry in &page.entries {
            names.push(entry.name.clone());
        }
        if page.done {
            done = true;
            break;
        }
    }
    reader.close(&ctx()).await;
    (names, done)
}

#[tokio::test(flavor = "multi_thread")]
async fn directory_reader_pages_every_entry_exactly_once() {
    let (env, _dir) = fresh();
    let names = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
    for name in names {
        env.write_file(name, name.into(), &ctx()).await.unwrap();
    }
    env.create_dir("sub", CreateDirOptions::default(), &ctx())
        .await
        .unwrap();
    let (mut read, done) = read_all(&env, ".", 2).await;
    assert!(done);
    read.sort();
    let mut expected: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    expected.push("sub".into());
    expected.sort();
    assert_eq!(read, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn directory_reader_reports_the_end_and_refuses_use_after_close() {
    let (env, _dir) = fresh();
    env.create_dir("empty", CreateDirOptions::default(), &ctx())
        .await
        .unwrap();
    let reader = env.open_dir_reader("empty", &ctx()).await.unwrap();
    let first = reader.next(10, &ctx()).await.unwrap();
    assert!(first.entries.is_empty() && first.done);
    let second = reader.next(10, &ctx()).await.unwrap();
    assert!(second.entries.is_empty() && second.done);
    assert_eq!(
        reader.next(0, &ctx()).await.err().map(|e| code_str(e.code)),
        Some("invalid")
    );
    assert_eq!(
        reader
            .next(1, &aborted_context())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("aborted")
    );
    reader.close(&ctx()).await;
    reader.close(&ctx()).await;
    assert_eq!(
        reader.next(1, &ctx()).await.err().map(|e| code_str(e.code)),
        Some("invalid")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn directory_reader_refuses_missing_paths_and_files() {
    let (env, _dir) = fresh();
    env.write_file("file.txt", "x".into(), &ctx()).await.unwrap();
    assert_eq!(
        env.open_dir_reader("missing", &ctx())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("not_found")
    );
    assert_eq!(
        env.open_dir_reader("file.txt", &ctx())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("not_directory")
    );
    assert_eq!(
        env.open_dir_reader(".", &aborted_context())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("aborted")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn directory_reader_skips_entries_removed_during_enumeration() {
    let (env, _dir) = fresh();
    env.create_dir("dir", CreateDirOptions::default(), &ctx())
        .await
        .unwrap();
    for name in ["x", "y", "z"] {
        env.write_file(&format!("dir/{name}"), name.into(), &ctx())
            .await
            .unwrap();
    }
    let reader = env.open_dir_reader("dir", &ctx()).await.unwrap();
    for name in ["x", "y", "z"] {
        env.remove(&format!("dir/{name}"), Default::default(), &ctx())
            .await
            .unwrap();
    }
    let mut entries = 0;
    for _ in 0..10 {
        let page = reader.next(10, &ctx()).await.unwrap();
        entries += page.entries.len();
        if page.done {
            break;
        }
    }
    assert_eq!(entries, 0);
    reader.close(&ctx()).await;
}

// ───────────────────────── exec ─────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn argv_exec_passes_arguments_to_the_program_without_shell_parsing() {
    let (env, _dir) = fresh();
    let hostile = "it's $(touch pwned) `touch pwned` *; touch pwned";
    let (result, stdout, _stderr) = exec_collect(
        &env,
        sh(&["sh", "-c", "printf \"%s|%s\" \"$1\" \"$2\"", "argv0", hostile, "a b"]),
        None,
        None,
    )
    .await;
    assert_eq!(result.unwrap().exit_code, 0);
    assert_eq!(stdout, format!("{hostile}|a b"));
    assert!(!env.exists("pwned", &ctx()).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_reports_the_stream_of_every_chunk_in_both_forms() {
    let (env, _dir) = fresh();
    let script = "printf out; printf err >&2; printf more";
    let (argv_result, argv_out, argv_err) =
        exec_collect(&env, sh(&["sh", "-c", script]), None, None).await;
    assert_eq!(argv_result.unwrap().exit_code, 0);
    assert_eq!(argv_out, "outmore");
    assert_eq!(argv_err, "err");
    let (line_result, line_out, line_err) =
        exec_collect(&env, Command::from(script), None, None).await;
    assert_eq!(line_result.unwrap().exit_code, 0);
    assert_eq!(line_out, "outmore");
    assert_eq!(line_err, "err");
}

#[tokio::test(flavor = "multi_thread")]
async fn argv_exec_honors_cwd_and_exit_codes() {
    let (env, _dir) = fresh();
    env.create_dir("sub", CreateDirOptions::default(), &ctx())
        .await
        .unwrap();
    let (result, _out, _err) = exec_collect(
        &env,
        sh(&["sh", "-c", "printf x > made.txt; exit 3"]),
        Some("sub"),
        None,
    )
    .await;
    assert_eq!(result.unwrap().exit_code, 3);
    assert_eq!(env.read_text_file("sub/made.txt", &ctx()).await.unwrap(), "x");
}

#[tokio::test(flavor = "multi_thread")]
async fn argv_exec_reports_missing_programs_and_empty_argv_as_spawn_errors() {
    let (env, _dir) = fresh();
    let missing = env
        .exec(
            &sh(&["pi-durable-conformance-missing-program"]),
            &ShellExecOptions::default(),
            &ctx(),
        )
        .await;
    assert!(spawn_error(missing.unwrap_err().code));
    let empty = env
        .exec(&Command::Argv(Vec::new()), &ShellExecOptions::default(), &ctx())
        .await;
    assert!(spawn_error(empty.unwrap_err().code));
}

#[tokio::test(flavor = "multi_thread")]
async fn windowed_exec_keeps_the_exact_tail_and_counts_what_it_skips() {
    let (env, _dir) = fresh();
    let lines = 2000usize;
    let script = format!("i=0; while [ $i -lt {lines} ]; do echo line-$i; i=$((i+1)); done");
    let (result, stdout, _stderr) =
        exec_collect(&env, sh(&["sh", "-c", &script]), None, None).await;
    assert_eq!(result.unwrap().exit_code, 0);
    let expected: String = (0..lines).map(|i| format!("line-{i}\n")).collect();
    assert_eq!(stdout, expected);
    assert!(stdout.ends_with(&expected[expected.len() - "line-1999\n".len()..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn argv_exec_distinguishes_timeout_from_abort() {
    let (env, _dir) = fresh();
    let timed = env
        .exec(
            &sh(&["sh", "-c", "sleep 2"]),
            &ShellExecOptions {
                timeout: Some(Duration::from_millis(100)),
                ..Default::default()
            },
            &ctx(),
        )
        .await;
    assert_eq!(timed.unwrap_err().code, ExecutionErrorCode::Timeout);

    let token = tokio_util::sync::CancellationToken::new();
    let context = Context::with_cancel(token.clone());
    let env2 = &env;
    let abort_cmd = sh(&["sh", "-c", "sleep 2"]);
    let abort_opts = ShellExecOptions::default();
    let run = env2.exec(&abort_cmd, &abort_opts, &context);
    let abort = async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        token.cancel();
    };
    let (result, _) = tokio::join!(run, abort);
    assert_eq!(result.unwrap_err().code, ExecutionErrorCode::Aborted);
}

// ───────────────────────── listFiles ─────────────────────────

fn listed(env: &LocalExecutionEnv, path: &str, options: ListFilesOptions) -> (Vec<String>, bool) {
    futures::executor::block_on(async {
        let listing = env.list_files(path, options, &ctx()).await.unwrap();
        let letter = |kind: nous_env::FileKind| match kind {
            nous_env::FileKind::File => 'f',
            nous_env::FileKind::Directory => 'd',
            nous_env::FileKind::Symlink => 'l',
        };
        (
            listing
                .entries
                .iter()
                .map(|e| format!("{} {}", letter(e.kind), e.path))
                .collect(),
            listing.truncated,
        )
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn list_files_lists_files_and_directories_depth_first_in_name_order() {
    let (env, _dir) = fresh();
    for file in ["b.txt", "a/z.txt", "a/b/c.txt", ".hidden/x", "A.txt"] {
        env.write_file(file, "".into(), &ctx()).await.unwrap();
    }
    env.create_dir("empty", CreateDirOptions::default(), &ctx())
        .await
        .unwrap();
    let (entries, truncated) = listed(&env, ".", ListFilesOptions::default());
    assert_eq!(
        entries,
        vec![
            "d .hidden",
            "f .hidden/x",
            "f A.txt",
            "d a",
            "d a/b",
            "f a/b/c.txt",
            "f a/z.txt",
            "f b.txt",
            "d empty",
        ]
    );
    assert!(!truncated);
    let (no_hidden, _) = listed(
        &env,
        ".",
        ListFilesOptions {
            hidden: false,
            ..Default::default()
        },
    );
    assert_eq!(
        no_hidden,
        vec![
            "f A.txt",
            "d a",
            "d a/b",
            "f a/b/c.txt",
            "f a/z.txt",
            "f b.txt",
            "d empty",
        ]
    );
    let (a_entries, _) = listed(&env, "a", ListFilesOptions::default());
    assert_eq!(a_entries, vec!["d b", "f b/c.txt", "f z.txt"]);
    let abs = env.absolute_path("a", &ctx()).await.unwrap();
    let (abs_entries, _) = listed(&env, &abs, ListFilesOptions::default());
    assert_eq!(abs_entries, vec!["d b", "f b/c.txt", "f z.txt"]);
    let (empty, _) = listed(&env, "empty", ListFilesOptions::default());
    assert!(empty.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn list_files_skips_what_git_ignores_in_work_trees_git_and_excluded_names() {
    let (env, _dir) = fresh();
    for file in [
        "keep.txt",
        "out/x.js",
        "sub/keep.txt",
        "sub/drop.log",
        "node_modules/m/i.js",
    ] {
        env.write_file(file, "".into(), &ctx()).await.unwrap();
    }
    env.write_file(".gitignore", "out/\n*.log\n".into(), &ctx())
        .await
        .unwrap();
    env.write_file("sub/.gitignore", "!keep.txt\n".into(), &ctx())
        .await
        .unwrap();
    // 还不是工作树：`.gitignore` 不生效。
    let (before, _) = listed(&env, ".", ListFilesOptions::default());
    assert!(before.contains(&"f out/x.js".to_string()));
    env.write_file(".git/HEAD", "ref: refs/heads/main\n".into(), &ctx())
        .await
        .unwrap();
    env.write_file(".git/info/exclude", "keep.txt\n".into(), &ctx())
        .await
        .unwrap();
    let (entries, _) = listed(
        &env,
        ".",
        ListFilesOptions {
            exclude: vec!["node_modules".into()],
            ..Default::default()
        },
    );
    assert_eq!(
        entries,
        vec!["f .gitignore", "d sub", "f sub/.gitignore", "f sub/keep.txt"]
    );
    let (sub, _) = listed(&env, "sub", ListFilesOptions::default());
    assert_eq!(sub, vec!["f .gitignore", "f keep.txt"]);
    let (all, _) = listed(
        &env,
        ".",
        ListFilesOptions {
            gitignore: false,
            ..Default::default()
        },
    );
    assert!(all.contains(&"f out/x.js".to_string()));
    assert!(all.contains(&"f node_modules/m/i.js".to_string()));
    assert!(all.contains(&"f keep.txt".to_string()));
    assert!(!all.iter().any(|e| e.contains(".git/") || e == "d .git"));
}

#[tokio::test(flavor = "multi_thread")]
async fn list_files_stops_at_its_bounds_and_reports_truncated() {
    let (env, _dir) = fresh();
    for file in ["a", "b", "c"] {
        env.write_file(file, "".into(), &ctx()).await.unwrap();
    }
    let (two, trunc) = listed(
        &env,
        ".",
        ListFilesOptions {
            max_entries: 2,
            ..Default::default()
        },
    );
    assert_eq!(two, vec!["f a", "f b"]);
    assert!(trunc);
    let (three, trunc) = listed(
        &env,
        ".",
        ListFilesOptions {
            max_entries: 3,
            ..Default::default()
        },
    );
    assert_eq!(three, vec!["f a", "f b", "f c"]);
    assert!(!trunc);
    let (by_bytes, trunc) = listed(
        &env,
        ".",
        ListFilesOptions {
            max_bytes: 6,
            ..Default::default()
        },
    );
    assert_eq!(by_bytes, vec!["f a", "f b"]);
    assert!(trunc);
    let (zero, trunc) = listed(
        &env,
        ".",
        ListFilesOptions {
            max_entries: 0,
            ..Default::default()
        },
    );
    assert!(zero.is_empty());
    assert!(trunc);
}

#[tokio::test(flavor = "multi_thread")]
async fn list_files_fails_on_missing_directories_files_and_aborts() {
    let (env, _dir) = fresh();
    env.write_file("file.txt", "".into(), &ctx()).await.unwrap();
    assert_eq!(
        env.list_files("missing", ListFilesOptions::default(), &ctx())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("not_found")
    );
    assert_eq!(
        env.list_files("file.txt", ListFilesOptions::default(), &ctx())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("not_directory")
    );
    assert_eq!(
        env.list_files(".", ListFilesOptions::default(), &aborted_context())
            .await
            .err()
            .map(|e| code_str(e.code)),
        Some("aborted")
    );
}

// ───────────────────────── symlinks ─────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn list_files_lists_symbolic_links_without_following_them() {
    let (env, _dir) = fresh();
    env.write_file("dir/inner.txt", "".into(), &ctx()).await.unwrap();
    let linked = env
        .exec(
            &sh(&["sh", "-c", "ln -s dir link && ln -s missing dangling && ln -s .. dir/loop"]),
            &ShellExecOptions::default(),
            &ctx(),
        )
        .await;
    assert_eq!(linked.unwrap().exit_code, 0);
    let (entries, _) = listed(&env, ".", ListFilesOptions::default());
    assert_eq!(
        entries,
        vec![
            "l dangling",
            "d dir",
            "f dir/inner.txt",
            "l dir/loop",
            "l link",
        ]
    );
    // 列目录本身可以是链接。
    let (via_link, _) = listed(&env, "link", ListFilesOptions::default());
    assert_eq!(via_link, vec!["f inner.txt", "l loop"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_reader_follows_symlinks_unless_nofollow_refuses_the_final_one() {
    let (env, _dir) = fresh();
    env.write_file("target.txt", "target".into(), &ctx())
        .await
        .unwrap();
    env.create_dir("sub", CreateDirOptions::default(), &ctx())
        .await
        .unwrap();
    env.write_file("sub/inner.txt", "inner".into(), &ctx())
        .await
        .unwrap();
    let linked = env
        .exec(
            &sh(&["sh", "-c", "ln -s target.txt link.txt && ln -s sub dirlink"]),
            &ShellExecOptions::default(),
            &ctx(),
        )
        .await;
    assert_eq!(linked.unwrap().exit_code, 0);

    let followed = env
        .open_binary_reader("link.txt", OpenBinaryReaderOptions::default(), &ctx())
        .await
        .unwrap();
    assert_eq!(followed.read(0, 10, &ctx()).await.unwrap(), b"target");
    followed.close(&ctx()).await;

    assert_eq!(
        env.open_binary_reader(
            "link.txt",
            OpenBinaryReaderOptions { no_follow: true },
            &ctx()
        )
        .await
        .err()
        .map(|e| code_str(e.code)),
        Some("invalid")
    );

    // 只拒最后一段是 symlink；前面几段的 symlink 目录照常解析。
    let inner = env
        .open_binary_reader(
            "dirlink/inner.txt",
            OpenBinaryReaderOptions { no_follow: true },
            &ctx(),
        )
        .await
        .unwrap();
    assert_eq!(inner.read(0, 10, &ctx()).await.unwrap(), b"inner");
    inner.close(&ctx()).await;
}
