//! 类别目录动作（`POST /v1/repos/{repo}/categories`）：合仓后类别就是目录。
//!
//! 验四件事：改名连子类别一起改前缀、条目的 `nous.json` 跟着改、文件真的挪了目录、
//! 删除把条目清成未分类（不删内容）且不撞名。

use std::path::{Path, PathBuf};
use std::process::Command;

use nous_repo::Repo;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("skills");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.email", "t@e"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("README.md"), "init\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(&root, &["commit", "-qm", "init"]);
    Fixture { _tmp: tmp, root }
}

fn entry(root: &Path, rel: &str, name: &str, category: Option<&str>) {
    let dir = root.join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\ndescription: d\n---\n")).unwrap();
    let manifest = match category {
        Some(c) => format!("{{\n  \"name\": \"{name}\",\n  \"category\": [\"{c}\"]\n}}\n"),
        None => format!("{{\n  \"name\": \"{name}\"\n}}\n"),
    };
    std::fs::write(dir.join("nous.json"), manifest).unwrap();
}

fn category_of(root: &Path, rel: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(root.join(rel).join("nous.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v.get("category")
        .and_then(|c| c.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
}

/// 改名：子类别跟着改前缀，条目真挪目录，清单里的 category 也改。
#[test]
fn rename_moves_entries_and_rewrites_prefix() {
    let f = fixture();
    entry(&f.root, "写作/weekly", "weekly", Some("写作"));
    entry(&f.root, "写作/长文/deep", "deep", Some("写作/长文"));
    git(&f.root, &["add", "-A"]);
    git(&f.root, &["commit", "-qm", "content"]);
    let repo = Repo::open(&f.root).unwrap();

    let out = repo.category_op("rename", "写作", Some("文字")).unwrap();
    assert_eq!(out.moved, vec!["deep".to_string(), "weekly".to_string()]);
    assert!(!f.root.join("写作").exists(), "旧目录要真的没了");
    assert!(f.root.join("文字/weekly").is_dir());
    assert!(f.root.join("文字/长文/deep").is_dir(), "子类别跟着改前缀");
    assert_eq!(category_of(&f.root, "文字/weekly"), Some(vec!["文字".into()]));
    assert_eq!(category_of(&f.root, "文字/长文/deep"), Some(vec!["文字/长文".into()]));
    assert_eq!(out.categories, vec!["文字".to_string(), "文字/长文".to_string()]);
}

/// 删除：条目挪回 kind 根、清单里没有 category 了，目录整棵没了。
#[test]
fn remove_clears_category_but_keeps_content() {
    let f = fixture();
    entry(&f.root, "工程/review", "review", Some("工程"));
    entry(&f.root, "工程/事故/post", "post", Some("工程/事故"));
    git(&f.root, &["add", "-A"]);
    git(&f.root, &["commit", "-qm", "content"]);
    let repo = Repo::open(&f.root).unwrap();

    let out = repo.category_op("remove", "工程", None).unwrap();
    assert_eq!(out.moved, vec!["post".to_string(), "review".to_string()]);
    assert!(!f.root.join("工程").exists());
    assert!(f.root.join("review/SKILL.md").is_file(), "内容不删，挪回根");
    assert!(f.root.join("post/SKILL.md").is_file());
    assert_eq!(category_of(&f.root, "review"), None);
    assert_eq!(category_of(&f.root, "post"), None);
}

/// 删除撞名：根下已有同名条目时落 `name-2`，不覆盖。
#[test]
fn remove_does_not_overwrite_a_namesake() {
    let f = fixture();
    entry(&f.root, "review", "review", None);
    entry(&f.root, "工程/review", "review", Some("工程"));
    git(&f.root, &["add", "-A"]);
    git(&f.root, &["commit", "-qm", "content"]);
    let repo = Repo::open(&f.root).unwrap();

    repo.category_op("remove", "工程", None).unwrap();
    assert!(f.root.join("review").is_dir());
    assert!(f.root.join("review-2").is_dir(), "撞名的落 -2");
}

/// 加类别：建目录；已有的报冲突；空名报 400。
///
/// 顺带钉住 2026-12-10 那条真机 bug：**空类别必须出现在回包的 `categories` 里**。
/// 类别清单曾是「按条目反推」的，刚建出来一条条目都没有的类别于是从清单里消失 ——
/// 界面上点完「加类别」什么都没发生，用户以为创建失败。
#[test]
fn add_creates_dir_and_refuses_duplicates() {
    let f = fixture();
    let repo = Repo::open(&f.root).unwrap();
    let out = repo.category_op("add", "工具/搜索", None).unwrap();
    assert_eq!(out.categories, vec!["工具".to_string(), "工具/搜索".to_string()], "空类别也要在清单里（含父级）");
    assert!(f.root.join("工具/搜索").is_dir());
    assert!(repo.category_op("add", "工具/搜索", None).is_err(), "已有的类别要拒绝");
    assert!(repo.category_op("add", "", None).is_err(), "空名要拒绝");
}

/// 未知 op：400，不是静默成功。
#[test]
fn unknown_op_is_refused() {
    let f = fixture();
    let repo = Repo::open(&f.root).unwrap();
    assert!(repo.category_op("move", "a", Some("b")).is_err());
}
