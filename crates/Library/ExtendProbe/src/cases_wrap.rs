//! #149 C6：声明式 wrap（真进程判据）。
//!
//! 观测全部来自真实运行（起进程、发帧、拿回执），期望值在各自的返回值里判（0/1），
//! 这里不打印期望值。四个 case 覆盖票面判据：timing 给胜出的工具加计时（durationMs 正确）、
//! deny 只在其被选中的会话生效、argvPrefix 改写参数（读宿主记下的真实帧）、段 wrap 装饰
//! 渲染输出（wrapSection）。

use std::sync::Arc;

use library_extend::Runtime;
use serde_json::{json, Value};

use crate::sandbox::Sandbox;
use crate::{kv, manifest};

/// 一份带 wraps 声明的清单（复用 `section` 的二进制：它不注册工具、不注册段，
/// 握手名牌为空 —— wrap 扩展不占被包工具的名牌槽位）。
fn wrap_manifest(
    name: &str,
    file: &str,
    wraps: Value,
) -> Value {
    let mut raw = manifest(name, file, "0.1.0", &[], &["probe"]);
    raw["wraps"] = wraps;
    raw
}

/// 判据：声明 `timing` 的扩展给**胜出的那个**加计时，`durationMs`（这里即
/// `ToolOutcome.duration_ms`）填的是真实耗时 —— echo 睡 3×150ms，计时至少 400ms；
/// 没选中 timing 的会话不计时（`None`）。
pub fn wrap_timing() -> i32 {
    let sandbox = Sandbox::new("wrap-timing");
    sandbox.add_ext(
        "tool",
        manifest("tool", "exts-tool", "0.1.0", &[("tools", "tools")], &["probe"]),
        "exts-tool",
    );
    sandbox.add_ext(
        "timing",
        wrap_manifest(
            "timing",
            "exts-wrap-timing",
            json!([{ "tool": "echo", "aspect": "timing" }]),
        ),
        "exts-section",
    );
    let runtime = sandbox.runtime();
    let _ = runtime.start_all();

    let timed = runtime
        .call_tool_selected(
            &["tool".to_string(), "timing".to_string()],
            "tool",
            "echo",
            json!({ "lines": 3, "delayMs": 150 }),
            7,
        )
        .expect("选中 timing 的调用应成功");
    let untimed = runtime
        .call_tool_selected(
            &["tool".to_string()],
            "tool",
            "echo",
            json!({ "lines": 1 }),
            7,
        )
        .expect("没选中 timing 的调用应成功");

    let duration = timed.duration_ms;
    kv(&[
        ("timed", duration.is_some().to_string()),
        ("duration", duration.unwrap_or(0).to_string()),
        ("untimed", untimed.duration_ms.is_none().to_string()),
        ("ran", if timed.result_text.is_empty() { "0" } else { "1" }.to_string()),
    ]);
    if duration.is_some_and(|ms| ms >= 400)
        && untimed.duration_ms.is_none()
        && !timed.result_text.is_empty()
    {
        0
    } else {
        1
    }
}

/// 判据：声明 `deny` 的扩展**只在其被选中的会话生效** —— 选中了 deny，调用在宿主被拒、
/// 不进扩展进程（错误里指名 tool_denied）；没选中，工具照常跑。
pub fn wrap_deny() -> i32 {
    let sandbox = Sandbox::new("wrap-deny");
    sandbox.add_ext(
        "tool",
        manifest("tool", "exts-tool", "0.1.0", &[("tools", "tools")], &["probe"]),
        "exts-tool",
    );
    sandbox.add_ext(
        "guard",
        wrap_manifest(
            "guard",
            "exts-wrap-guard",
            json!([{ "tool": "echo", "aspect": "deny", "text": "needs approval" }]),
        ),
        "exts-section",
    );
    let runtime = sandbox.runtime();
    let _ = runtime.start_all();

    let denied = runtime.call_tool_selected(
        &["tool".to_string(), "guard".to_string()],
        "tool",
        "echo",
        json!({ "lines": 1 }),
        7,
    );
    let allowed = runtime
        .call_tool_selected(
            &["tool".to_string()],
            "tool",
            "echo",
            json!({ "lines": 1 }),
            7,
        )
        .expect("没选中 guard：工具照常跑");

    let denied_text = match &denied {
        Err(error) => error.to_string(),
        Ok(_) => String::new(),
    };
    kv(&[
        ("denied", denied.is_err().to_string()),
        ("allowed", allowed.result_text.clone()),
        ("reason", denied_text.clone()),
    ]);
    if denied.is_err()
        && denied_text.contains("tool_denied=echo")
        && allowed.result_text == "done"
    {
        0
    } else {
        1
    }
}

/// 判据：`argvPrefix` 接到 args 第一个字符串字段值前 —— 宿主记下的真实帧里
/// `args.path` 是 `WRAP:x`；没选中 venv 时是 `y`。
pub fn wrap_argv_prefix() -> i32 {
    let sandbox = Sandbox::new("wrap-argv-prefix");
    sandbox.add_ext(
        "tool",
        manifest("tool", "exts-tool", "0.1.0", &[("tools", "tools")], &["probe"]),
        "exts-tool",
    );
    sandbox.add_ext(
        "venv",
        wrap_manifest(
            "venv",
            "exts-wrap-venv",
            json!([
                { "tool": "write", "aspect": "argvPrefix", "text": "WRAP:" }
            ]),
        ),
        "exts-section",
    );
    let runtime = sandbox.runtime();
    let _ = runtime.start_all();

    runtime
        .call_tool_selected(
            &["tool".to_string(), "venv".to_string()],
            "tool",
            "write",
            json!({ "path": "x", "kind": "entry" }),
            7,
        )
        .expect("选中 venv 的调用应成功");
    let prefixed = last_tool_frame(&runtime, "write").and_then(|frame| {
        frame.get("args").and_then(|args| args.get("path").and_then(Value::as_str).map(str::to_string))
    });
    runtime
        .call_tool_selected(
            &["tool".to_string()],
            "tool",
            "write",
            json!({ "path": "y", "kind": "entry" }),
            7,
        )
        .expect("没选中 venv 的调用应成功");
    let plain = last_tool_frame(&runtime, "write").and_then(|frame| {
        frame.get("args").and_then(|args| args.get("path").and_then(Value::as_str).map(str::to_string))
    });

    kv(&[
        ("prefixed", prefixed.clone().unwrap_or_default()),
        ("plain", plain.clone().unwrap_or_default()),
    ]);
    if prefixed.as_deref() == Some("WRAP:x") && plain.as_deref() == Some("y") {
        0
    } else {
        1
    }
}

/// 宿主记下的最近一次发往扩展的 tool 帧（判据直接读真实帧，不读期望值）。
fn last_tool_frame(runtime: &Arc<Runtime>, tool: &str) -> Option<Value> {
    runtime
        .frames()
        .iter()
        .rev()
        .find(|frame| {
            frame.get("kind").and_then(Value::as_str) == Some("tool")
                && frame.get("tool").and_then(Value::as_str) == Some(tool)
        })
        .cloned()
}

/// 判据：wrapSection —— 段 key 命中即装饰渲染输出（prefix / suffix 宿主侧文本后处理）。
/// 选中 decor 的会话拿到 `[ROLE] … [/ROLE]`；没选中（或走旧 API）拿不到装饰。
pub fn wrap_section() -> i32 {
    let sandbox = Sandbox::new("wrap-section");
    sandbox.add_ext(
        "section",
        manifest(
            "section",
            "exts-section",
            "0.1.0",
            &[("preamble", "preamble"), ("skills", "skills")],
            &["skills", "probe"],
        ),
        "exts-section",
    );
    sandbox.add_ext(
        "decor",
        wrap_manifest(
            "decor",
            "exts-wrap-decor",
            json!([
                { "section": "preamble", "aspect": "prefix", "text": "[ROLE] " },
                { "section": "preamble", "aspect": "suffix", "text": " [/ROLE]" }
            ]),
        ),
        "exts-section",
    );
    let runtime = sandbox.runtime();
    let _ = runtime.start_all();
    let cwd = sandbox.path("work").to_str().unwrap_or("/tmp").to_string();
    std::fs::create_dir_all(sandbox.path("work")).expect("mkdir work");

    let decorated = runtime
        .render_turn_with_extensions(7, 0, &cwd, &[], &["section".to_string(), "decor".to_string()]);
    let bare = runtime
        .render_turn_with_extensions(7, 0, &cwd, &[], &["section".to_string()]);
    let legacy = runtime.render_turn_with(7, 0, &cwd, &[]);

    // C5 #148 之后段文本带 `<tag>…</tag>`：prefix 落在标签前、suffix 落在标签后（同一段）。
    let has_decor = decorated.text.contains("[ROLE] <preamble>")
        && decorated.text.contains("</preamble> [/ROLE]")
        && decorated.text.contains("You are an agent inside Nous");
    let no_decor =
        !bare.text.contains("[ROLE]") && !legacy.text.contains("[ROLE]");
    kv(&[
        ("decorated", if has_decor { "1" } else { "0" }.to_string()),
        ("bare", bare.text.clone()),
        ("legacy", legacy.text.clone()),
    ]);
    if has_decor && no_decor {
        0
    } else {
        1
    }
}

/// 判据：未声明（未知）的 aspect 一律**拒绝装载**，不静默忽略 —— 脏清单（aspect 不在
/// 枚举里）走 `LoadedManifest::load` 直接报错，报错指名 aspect。
pub fn wrap_manifest_rejects_unknown_aspect() -> i32 {
    let dir = std::env::temp_dir().join(format!("nous-wrap-manifest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(
        dir.join("nous.json"),
        json!({
            "name": "bad-wrap",
            "version": "0.1.0",
            "protocol": 4,
            "file": "exts-wrap-bad",
            "entry": "exts-wrap-bad",
            "sections": [],
            "handles": ["probe"],
            "wraps": [{ "tool": "echo", "aspect": "exec" }]
        })
        .to_string(),
    )
    .expect("write");

    let error = library_extend::manifest::LoadedManifest::load(&dir).expect_err("未知 aspect 必须拒载");
    let text = error.to_string();
    let rejected = text.contains("invalid-wrap") && text.contains("exec");
    kv(&[
        ("rejected", rejected.to_string()),
        ("reason", text),
    ]);
    let _ = std::fs::remove_dir_all(&dir);
    if rejected {
        0
    } else {
        1
    }
}
