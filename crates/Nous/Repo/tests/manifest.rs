//! #115：清单判据（`manifest_issues`）—— 一次回**全部**问题，且每个问题带草稿行号。
//!
//! 判据单一来源：发布闸 `validate_manifest` 就是这条函数的第一句（草稿说行，发布就必须行）。

use std::path::Path;

use nous_repo::{manifest_issues, validate_manifest, ManifestIssue};
use serde_json::json;

/// 一份「五个毛病同框」的草稿：`summary` 缺、`name` ≠ 目录名、`params[0].type` 不认识、
/// `params[1].default` 与 type 打架、顶层多一个 `retries`。
///
/// 行号是**手数的**（独立于实现）：这份文本原样喂给 `manifest_issues`。
const DRAFT: &str = r#"{
  "name": "other-name",
  "version": "0.1.13",
  "category": ["事件"],
  "params": [
    {
      "name": "mode",
      "type": "enum"
    },
    {
      "name": "max_events",
      "type": "number",
      "default": "10"
    }
  ],
  "retries": 3
}
"#;

fn fields(issues: &[ManifestIssue]) -> Vec<&str> {
    issues.iter().map(|issue| issue.field.as_str()).collect()
}

#[test]
fn reports_every_problem_at_once_with_draft_lines() {
    let manifest: serde_json::Value = serde_json::from_str(DRAFT).unwrap();
    let issues = manifest_issues("repo-watch", &manifest, Some(DRAFT));

    // 一次回全：不是遇到第一个就停。
    assert_eq!(
        fields(&issues),
        vec![
            "summary",
            "name",
            "params[0].type",
            "params[1].default",
            "retries"
        ],
        "{issues:#?}"
    );
    // 行号对上草稿文本（1 起）。缺字段定位不到自己那一行，退到它所属的对象（顶层 → 1）。
    let line = |field: &str| {
        issues
            .iter()
            .find(|issue| issue.field == field)
            .map(|issue| issue.line)
            .unwrap_or(0)
    };
    assert_eq!(line("summary"), 1, "缺字段退到顶层对象那一行");
    assert_eq!(line("name"), 2);
    assert_eq!(line("params[0].type"), 8);
    assert_eq!(line("params[1].default"), 13);
    assert_eq!(line("retries"), 16);
    // 话要说得像人话（不是空串 / 不是 Debug）。
    assert!(issues.iter().all(|issue| !issue.problem.is_empty()));
    assert_eq!(
        issues
            .iter()
            .find(|issue| issue.field == "params[1].default")
            .unwrap()
            .problem,
        "default 与 type 打架：number 的默认值不能是字符串"
    );
}

#[test]
fn missing_name_does_not_also_report_the_directory_mismatch() {
    let manifest = json!({ "version": "0.1.0", "summary": "没名字", "category": [] });
    let issues = manifest_issues("repo-watch", &manifest, None);
    assert_eq!(fields(&issues), vec!["name"], "{issues:#?}");
    assert_eq!(issues[0].problem, "缺字段或为空：name");
    assert_eq!(issues[0].line, 1, "重新序列化时根对象在第 1 行");
}

#[test]
fn a_good_draft_has_no_issues() {
    let manifest = json!({
        "name": "repo-watch",
        "version": "0.1.13",
        "summary": "仓库有新 commit 时开会话",
        "category": ["事件", "git"],
        "binary": "repo-watch",
        "params": [
            { "name": "mode", "type": "select", "options": ["single-shot", "持续"], "default": "持续" },
            { "name": "max_events", "type": "number", "default": 10 },
            { "name": "dry", "type": "boolean", "default": false },
            { "name": "at", "type": "epoch", "required": true }
        ]
    });
    assert!(manifest_issues("repo-watch", &manifest, None).is_empty());
}

/// 行号跟着**传进来的文本**走：同一份清单，紧凑写法和缩进写法行号不同。
#[test]
fn lines_follow_the_text_that_was_sent() {
    let compact =
        r#"{"name":"other-name","version":"0.1.0","summary":"x","category":[],"retries":3}"#;
    let manifest: serde_json::Value = serde_json::from_str(compact).unwrap();
    let issues = manifest_issues("repo-watch", &manifest, Some(compact));
    assert_eq!(fields(&issues), vec!["name", "retries"], "{issues:#?}");
    assert!(issues.iter().all(|issue| issue.line == 1), "{issues:#?}");
}

// ── 发布闸：同一份判据，只说第一句（旧行为不变） ────────────────────────

fn project(root: &Path, name: &str, manifest: &str) -> std::path::PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("nous.json"), manifest).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    dir
}

#[test]
fn publish_gate_says_the_first_issue_in_the_old_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = project(tmp.path(), "repo-watch", DRAFT);
    assert_eq!(
        validate_manifest(&dir).as_deref(),
        Some("summary：缺字段或为空：summary"),
        "发布闸还是第一句，形状还是「field：problem」"
    );
}

#[test]
fn publish_gate_still_requires_the_skeleton() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = project(
        tmp.path(),
        "repo-watch",
        r#"{"name":"repo-watch","version":"0.1.0","summary":"x","category":[]}"#,
    );
    std::fs::remove_file(dir.join("Cargo.toml")).unwrap();
    assert_eq!(
        validate_manifest(&dir).as_deref(),
        Some("Cargo.toml：缺 Cargo.toml")
    );

    let dir = project(
        tmp.path(),
        "other",
        r#"{"name":"other","version":"0.1.0","summary":"x","category":[]}"#,
    );
    std::fs::remove_file(dir.join("src/main.rs")).unwrap();
    assert_eq!(
        validate_manifest(&dir).as_deref(),
        Some("src/main.rs：缺 src/main.rs")
    );

    let dir = project(
        tmp.path(),
        "ok",
        r#"{"name":"ok","version":"0.1.0","summary":"x","category":[]}"#,
    );
    assert_eq!(validate_manifest(&dir), None, "干净清单不该有第一句");
}

/// 类型判据只有一处（`PARAM_TYPES` / `param_value_ok`）：`epoch` 是**非负**整数秒。
/// 发布闸判 `default`，`affected` 判组合传的值 —— 两边都得说「-1 / 浮点都不是 epoch 秒」。
#[test]
fn epoch_defaults_must_be_non_negative_integers() {
    let manifest = json!({
        "name": "repo-watch",
        "version": "0.1.0",
        "summary": "x",
        "category": [],
        "params": [
            { "name": "at", "type": "epoch", "default": -1 },
            { "name": "exact", "type": "epoch", "default": 1_800_000_060.5 },
            { "name": "ok", "type": "epoch", "default": 1_800_000_060 }
        ]
    });
    let issues = manifest_issues("repo-watch", &manifest, None);
    let fields: Vec<&str> = issues.iter().map(|issue| issue.field.as_str()).collect();
    assert_eq!(fields, vec!["params[0].default", "params[1].default"], "{issues:#?}");
    assert!(
        nous_repo::PARAM_TYPES.contains(&"epoch"),
        "词表只有一处，`affected` 读的就是它"
    );
    assert!(nous_repo::param_value_ok("epoch", &json!(1_800_000_060)));
    assert!(!nous_repo::param_value_ok("epoch", &json!(-1)));
    assert!(!nous_repo::param_value_ok("epoch", &json!(1_800_000_060.5)));
}
