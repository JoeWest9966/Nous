//! C5 #148 的仓级判据：`pi.system` 只有一个写入口。
//!
//! 票面判据第三条要的是「`rg` 可判」那种事实，所以这里直接扫源码，而不是读注释：
//!
//! - **谁造 `pi.system` 记录**：全仓只许 `crates/Pi/Durable/src/session/system.rs` 一处。
//!   扫描口径 —— `crates/**`（去掉 `tests/` 与 dev 层的 `ExtendProbe`）+ **生产段**
//!   （文件里第一处 `#[cfg(test)]` 之前）不许再出现 `"kind": "pi.system"` 这种 JSON 字面量；
//!   `SYSTEM.kind()` 只许出现在那一个文件里。
//! - **形状**：写出来的记录就是 wire 说的那样（`{id, conversationId, kind, model:[SystemMessage],
//!   actor}`），段在 `model[0].sections` 里，`timestamp` 恒 `0`。

use std::path::{Path, PathBuf};

use pi_durable::session::system;
use serde_json::json;

fn repo_root() -> PathBuf {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop();
    root.pop();
    root.pop();
    root
}

/// 全仓的 `.rs` 文件（去掉 `tests/` 与 `ExtendProbe` 这个 dev 层 crate —— 整块排除）。
fn production_sources(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.join("crates")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            let name = path.file_name().map(|name| name.to_string_lossy().into_owned());
            if path.is_dir() {
                if name.as_deref() == Some("tests") || name.as_deref() == Some("ExtendProbe") {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// 生产段（`#[cfg(test)]` 之前的部分）。
fn production_part(source: &str) -> &str {
    match source.find("#[cfg(test)]") {
        Some(index) => &source[..index],
        None => source,
    }
}

#[test]
fn c5_only_one_pi_system_write_entry() {
    let root = repo_root();
    let mut writers: Vec<String> = Vec::new();
    let mut literals: Vec<String> = Vec::new();
    for path in production_sources(&root) {
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        let production = production_part(&source);
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string();
        if production.contains("SYSTEM.kind()") {
            writers.push(relative.clone());
        }
        // `"kind": "pi.system"`（允许空白差异）：造记录的 JSON 字面量只能出现在唯一入口。
        let compact: String = production.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("\"kind\":\"pi.system\"") {
            literals.push(relative);
        }
    }

    assert_eq!(
        writers,
        vec!["crates/Pi/Durable/src/session/system.rs".to_string()],
        "`pi.system` 的记录只许由 session/system.rs 造；别处又出现了写入口：{writers:?}"
    );
    assert!(
        literals.is_empty(),
        "记录形状必须走 `system::record`（或经 `SYSTEM.kind()`），别处硬写了字面量：{literals:?}"
    );
}

/// 记录形状就是 wire 的形状；段在 `sections` 里，`null` 表示删除，`timestamp` 恒 0。
#[test]
fn c5_record_shape_is_the_wire_shape() {
    let patch = vec![
        ("preamble".to_string(), Some("<preamble>\nhi\n</preamble>".to_string())),
        ("gone".to_string(), None),
    ];
    let record = system::record(7, 42, &patch, "extensions");
    assert_eq!(record["id"], json!(42));
    assert_eq!(record["conversationId"], json!(7));
    assert_eq!(record["kind"], json!("pi.system"));
    assert_eq!(record["actor"], json!({ "kind": "system", "id": "extensions" }));
    let message = &record["model"][0];
    assert_eq!(message["role"], json!("system"));
    assert_eq!(message["content"], json!(""));
    assert_eq!(message["timestamp"], json!(0));
    assert_eq!(
        message["sections"],
        json!({ "preamble": "<preamble>\nhi\n</preamble>", "gone": null })
    );
    // 顺序是数据：`preamble` 必须排在 `gone` 前（serde_json 开了 preserve_order）。
    let keys: Vec<&String> = message["sections"].as_object().unwrap().keys().collect();
    assert_eq!(keys, vec!["preamble", "gone"]);
}

/// 端到端的一进一出：写一条 → 重放等于它；再写同样内容 → 零增量。
#[test]
fn c5_writes_then_replays_then_plans_nothing() {
    let desired = vec![
        ("preamble".to_string(), "P".to_string()),
        ("prompts".to_string(), "Q".to_string()),
    ];
    let writes = system::writes(7, 100, &[], &desired, "extensions");
    assert_eq!(writes.len(), 1);

    let pi_durable::StorageWrite::Entry(record) = &writes[0] else {
        panic!("应该是 entry");
    };
    let entries = vec![record.clone()];
    assert_eq!(system::replay_sections(&entries), desired);
    assert_eq!(system::entry_text(record), "P\n\nQ");
    assert_eq!(system::sections_text(&desired), "P\n\nQ");

    let again = system::writes(7, 101, &desired, &desired, "extensions");
    assert!(again.is_empty(), "同内容 = 零增量（不新增 pi.system）");
}
