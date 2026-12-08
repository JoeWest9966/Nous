//! #72 判据 1/2/3：真读 PROMPT.md + settings.default，render 是纯函数。
//!
//! 2026-12-08 合仓：**类别是目录**（`写作/complete`）；`nous.json` 里的 `category` 不再
//! 当真相，条目还多一个相对 kind 根的 `rel`（客户端开文件/画树用它）。

use std::collections::BTreeMap;
use std::fs;

use nous_prompts::{catalog_value, read_catalog, read_template, render};
use serde_json::json;

fn temp_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("nous-prompts-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn listing_reports_the_missing_prompt_file_on_the_second_template() {
    let root = temp_root("listing");
    fs::create_dir_all(root.join("写作/complete")).unwrap();
    fs::write(root.join("写作/complete/PROMPT.md"), "你是一名助手").unwrap();
    // 清单里的 `category` 故意写别的：目录才是唯一真相。
    fs::write(root.join("写作/complete/nous.json"), json!({"description": "完整模板", "category": ["别的"]}).to_string()).unwrap();
    // 有清单、缺正文：这是条目（problem），不是类别目录 —— 空目录才会被当类别跳过。
    fs::create_dir_all(root.join("broken")).unwrap();
    fs::write(root.join("broken/nous.json"), json!({"summary": "缺正文"}).to_string()).unwrap();

    let body = catalog_value(&root);
    let items = body["prompts"].as_array().expect("prompts 是数组");
    assert_eq!(items.len(), 2, "两个目录两条：{body}");
    let complete = items.iter().find(|item| item["name"] == json!("complete")).expect("complete 在列表里");
    assert_eq!(complete["category"], json!(["写作"]), "类别是目录，不是 nous.json 的 category：{body}");
    assert_eq!(
        complete["path"],
        json!(root.join("写作/complete").display().to_string()),
        "path 是条目的绝对目录：{body}"
    );
    let catalog = read_catalog(&root);
    let entry = catalog.entries.iter().find(|entry| entry.name == "complete").expect("complete 扫得出来");
    assert_eq!(entry.rel, "写作/complete", "rel = 条目相对 kind 根的目录");
    assert_eq!(entry.category, vec!["写作".to_string()], "类别单值，父级由路径推导");
    let broken = items.iter().find(|item| item["name"] == json!("broken")).expect("broken 在列表里");
    let problem = broken["problem"].as_str().unwrap_or_default();
    assert!(problem.contains("PROMPT.md"), "缺文件要说清是哪个：{problem}");
    assert_eq!(broken["category"], json!([]), "kind 根直下 = 未分类");
}

#[test]
fn settings_default_names_a_missing_template_instead_of_returning_null() {
    let root = temp_root("default");
    fs::write(root.join("settings.json"), json!({"default": "ghost"}).to_string()).unwrap();
    let body = catalog_value(&root);
    assert_eq!(body["default"], json!("ghost"), "配置错了也要如实回名字");
    let problem = body["problem"].as_str().unwrap_or_default();
    assert!(problem.contains("不存在"), "要点名配置指向不存在的模板：{problem}");
}

#[test]
fn render_is_pure_and_deterministic() {
    let mut vars = BTreeMap::new();
    vars.insert("name".to_string(), "小 nous".to_string());
    let body = "你好 {{name}}，请保持 {{name}} 的风格。";
    let first = render(body, &vars);
    let second = render(body, &vars);
    assert_eq!(first, second, "同输入两次调用逐字相同");
    assert_eq!(first, "你好 小 nous，请保持 小 nous 的风格。", "变量被替换");
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/render.rs").exists());
    let source = fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/render.rs")).unwrap();
    for needle in ["std::fs", "std::env", "SystemTime"] {
        assert!(!source.contains(needle), "render.rs 不许出现 {needle}");
    }
    let _ = read_template(&root_never_read(), "x");
}

fn root_never_read() -> std::path::PathBuf {
    std::path::PathBuf::from("/nonexistent-render-test")
}
