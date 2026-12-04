//! 样例扩展 `hooks`：进程外 hook 帧（#159）的真实载体。
//!
//! 行为由 `probe` 句柄的 `mode` 文件驱动（`ctx.probe()` 读；碰盘 = 破坏纯度，样例走句柄）：
//!
//! | mode | 行为 |
//! |---|---|
//! | `replaceArgs` | `beforeTool` 把 `command` 改写成 `echo replaced:<原命令>`（参数替换链生效） |
//! | `block` | `beforeTool` block 这个调用（文本给模型看） |
//! | `sleep` | `beforeTool` gate park：等 signal `gate:approve`（宿主把任务提交为 sleeping） |
//! | `approve` | `afterTool` 在结果文本后追加 `[approved-by-hooks]`（结果替换链生效） |
//! | `crashBefore` | `beforeTool` 里进程退出（gate 类 fail-closed 判据） |
//! | `slowBefore` | `beforeTool` 睡 5 秒（超时 → gate fail-closed 判据） |
//! | `crashBeforeRequest` | `beforeRequest` 里进程退出（observer 类 fail-open 判据） |
//! | `replaceBody` | `beforeProviderRequest` 在 `payload.messages` 前插一条 marker 消息 |
//! | `replaceRequest` | `beforeRequest` 替换 messages（整条数组换掉） |
//!
//! 清单 `hooks` 声明提供哪几种；握手自报实现了哪几种 —— 两边不一致时宿主记诊断、
//! 路由以清单为准（未声明的不被调用）。

use nous_ext_sdk::hooks::{BeforeToolDecision, SignalKey};
use nous_ext_sdk::{run, Extension, HookCall, HookContext, Section, SectionInput};
use serde_json::{json, Value};

struct Roster;

impl Section for Roster {
    fn key(&self) -> &'static str {
        "hooks"
    }

    fn render(&self, _input: &SectionInput) -> String {
        "Hooks extension loaded (probe-driven hook sample).\n".to_string()
    }
}

fn mode(ctx: &HookContext) -> String {
    ctx.probe().to_string()
}

/// `beforeTool`：按 mode 改参数 / block / gate sleep / 崩溃 / 慢。
fn before_tool(call: &HookCall, ctx: &HookContext) -> BeforeToolDecision {
    match mode(ctx).as_str() {
        // 参数替换链生效：宿主拿到的调用按改写后的参数执行。
        "replaceArgs" => {
            let mut arguments = call.arguments.clone();
            let replaced = match arguments.get("command").and_then(Value::as_str) {
                Some(command) => json!(format!("echo replaced:{command}")),
                None => arguments.clone(),
            };
            if let Some(object) = arguments.as_object_mut() {
                object.insert("command".to_string(), replaced);
            }
            BeforeToolDecision::ReplaceArguments(arguments)
        }
        // block 生效：错误文本回给模型，工具不执行。
        "block" => BeforeToolDecision::Block("blocked by the hooks extension".to_string()),
        // gate park：任务提交为 sleeping，signal `gate:approve` 送达后整条链重跑。
        "sleep" => BeforeToolDecision::Sleep {
            until: None,
            signals: vec![SignalKey::new("gate", "approve")],
        },
        // gate 类崩溃：宿主按 fail-closed 处置（危险工具被拒）。
        "crashBefore" => {
            let _ = call;
            std::process::exit(1);
        }
        // gate 类超时：等回包超时，宿主按 fail-closed 处置。
        "slowBefore" => {
            std::thread::sleep(std::time::Duration::from_secs(5));
            BeforeToolDecision::Pass
        }
        _ => BeforeToolDecision::Pass,
    }
}

/// `afterTool`：结果替换链生效（追加标记）。
fn after_tool(call: &HookCall, result: &Value, ctx: &HookContext) -> Value {
    let _ = call;
    if mode(ctx) != "approve" {
        return result.clone();
    }
    let mut replaced = result.clone();
    if let Some(content) = replaced.get_mut("content").and_then(Value::as_array_mut) {
        content.push(json!({ "type": "text", "text": "[approved-by-hooks]" }));
    }
    replaced
}

/// `beforeRequest`：替换这次请求的 messages（只对这一次生效）。
fn before_request(_messages: &[Value], ctx: &HookContext) -> Option<Vec<Value>> {
    match mode(ctx).as_str() {
        // observer 类崩溃：宿主按 fail-open 处置（run 继续，不记失败终结）。
        "crashBeforeRequest" => std::process::exit(1),
        "replaceRequest" => Some(vec![json!({ "role": "user", "content": "[replaced-by-hooks]", "timestamp": 0 })]),
        _ => None,
    }
}

/// `beforeProviderRequest`：替换 provider 请求体（只对这一次生效）。
fn before_provider_request(payload: &Value, ctx: &HookContext) -> Option<Value> {
    if mode(ctx) != "replaceBody" {
        return None;
    }
    let mut replaced = payload.clone();
    let marker = json!({ "role": "user", "content": "[body-replaced-by-hooks]", "timestamp": 0 });
    if let Some(messages) = replaced.get_mut("messages").and_then(Value::as_array_mut) {
        messages.insert(0, marker);
    } else {
        replaced["messages"] = json!([marker]);
    }
    Some(replaced)
}

fn main() {
    let extension = Extension::new("hooks")
        .section(Roster)
        .hook_before_tool(before_tool)
        .hook_after_tool(after_tool)
        .hook_before_request(before_request)
        .hook_before_provider_request(before_provider_request);
    run(extension)
}
