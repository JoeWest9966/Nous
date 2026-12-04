//! #159 ② 的仓级判据：`library-extend` 的**生产路径**不再自己开库写。
//!
//! 真引擎判据（`pi_ext_production.rs`）证明这一次装配走对了；这条扫源码，证明**没有
//! 留下第二条路**：只要有人以后在 `runtime.rs` / `sink.rs` 里再写一次 `Storage::open`
//! 或 `storage.commit`，这条就红。
//!
//! 口径照 `crates/Pi/Durable/tests/system_sections.rs`（C5 的单一写入口扫描）：
//! `crates/**` 的生产段 = 文件里第一处 `#[cfg(test)]` 之前，`tests/` 与 dev 层
//! `ExtendProbe` 整块排除。

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop(); // crates/Nous/Server
    root.pop(); // crates/Nous
    root.pop(); // crates
    root
}

fn production_part(source: &str) -> &str {
    match source.find("#[cfg(test)]") {
        Some(index) => &source[..index],
        None => source,
    }
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// 某个位置所在的函数名（只看同一文件里最近的 `fn ` 定义行）。
fn enclosing_fn(source: &str, index: usize) -> Option<&str> {
    let head = &source[..index];
    let line = head
        .lines()
        .rev()
        .find(|line| {
            let line = line.trim_start();
            line.starts_with("pub fn ") || line.starts_with("fn ")
        })?;
    let line = line.trim_start();
    let rest = line
        .strip_prefix("pub fn ")
        .or_else(|| line.strip_prefix("fn "))?;
    rest.split(|c: char| !(c.is_alphanumeric() || c == '_')).next()
}

fn count(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

#[test]
fn pi_ext_production_opens_no_second_storage_writer() {
    let root = repo_root();
    let extend_src = root.join("crates/Library/Extend/src");

    let mut opens: Vec<(String, Option<String>)> = Vec::new();
    for path in rust_files(&extend_src) {
        let source = std::fs::read_to_string(&path).expect("read source");
        let production = production_part(&source);
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string();
        for (index, _) in production.match_indices("Storage::open(") {
            opens.push((relative.clone(), enclosing_fn(production, index).map(str::to_string)));
        }
    }

    // 唯一允许的写库入口是 `Audit::open`（probe / 独立进程那条路）。
    assert_eq!(
        opens,
        vec![(
            "crates/Library/Extend/src/audit.rs".to_string(),
            Some("open".to_string())
        )],
        "library-extend 的生产路径只许 Audit::open 自己开库（probe）；别处又开了第二个写者：{opens:?}"
    );

    // sink 只有 trait 与类型，不许出现任何开库 / 提交。
    let sink = std::fs::read_to_string(extend_src.join("sink.rs")).expect("sink.rs");
    let production = production_part(&sink);
    assert_eq!(count(production, "Storage::open"), 0, "sink.rs 不许开库");
    assert_eq!(count(production, ".commit("), 0, "sink.rs 不许自己提交");

    // Runtime 的两条构造器只经 `make_audit`；宿主注入优先于 `config.db`。
    let runtime = std::fs::read_to_string(extend_src.join("runtime.rs")).expect("runtime.rs");
    let production = production_part(&runtime);
    for needle in ["Audit::open(", "Audit::with_host("] {
        assert_eq!(
            count(production, needle),
            1,
            "`{needle}` 只许出现在 make_audit（别处再造一条审计面）"
        );
        let index = production.find(needle).unwrap();
        assert_eq!(
            enclosing_fn(production, index),
            Some("make_audit"),
            "`{needle}` 必须住在 make_audit 里"
        );
    }
    // 只看函数体：`make_audit` 的文档注释里也提到 `config.db`，拿整段源码比会误判。
    let start = production.find("fn make_audit").expect("make_audit");
    let body = &production[start..];
    let body = &body[..body.find("\n}\n").map(|end| end + 1).unwrap_or(body.len())];
    let host_branch = body
        .find("if let Some(factory) = &config.session_sinks")
        .expect("make_audit 看 session_sinks");
    let probe_branch = body
        .find("if let Some(path) = &config.db")
        .expect("make_audit 看 config.db");
    assert!(
        host_branch < probe_branch,
        "make_audit 必须先看宿主注入的 session_sinks，再看自己开库的 config.db"
    );
}

#[test]
fn pi_ext_session_sink_is_the_only_write_implementation() {
    let root = repo_root();

    let sink = std::fs::read_to_string(root.join("crates/Nous/Sessions/src/ext_store.rs"))
        .expect("ext_store.rs");
    let production = production_part(&sink);
    assert!(
        production.contains("self.session.commit("),
        "生产 sink 的写必须走 Session::commit（同一把写锁）"
    );
    assert_eq!(
        count(production, "Storage::open("),
        0,
        "宿主侧 sink 只许 open_read_only，不许再开一个写连接"
    );

    // 生产装配点：注入 session_sinks，绝不设 config.db（那会给 nous.db 开第二个写者）。
    let assemble = std::fs::read_to_string(root.join("crates/Nous/Server/src/extensions.rs"))
        .expect("extensions.rs");
    let production = production_part(&assemble);
    assert!(
        production.contains("session_sinks = Some("),
        "生产装配必须把宿主提交线注入扩展运行时"
    );
    assert!(
        !production.contains("config.db ="),
        "生产装配不许设置 config.db（probe / 独立进程才用自己开库那条路）"
    );
}
