//! B3 #140：扩展工具 park 的帧往返（SDK 侧）。
//!
//! 工具调 `finish_park` 后返回 [`Parked`]，SDK 发一帧 `kind:"park"` 而不是 `final`；宿主注入的
//! `api.wake` / `api.checkpoint`（帧里的 `wake` / `checkpoint`）由工具读到。这个测试用一个进程内
//! 的 socket 对驱动 `run_on`，不碰真进程。

use std::os::unix::net::UnixStream;
use std::thread;

use nous_ext_sdk::api::{run_on, Behavior, Extension, Parked, Tool, ToolCtx};
use nous_ext_sdk::{read_frame, write_frame};
use serde_json::{json, Value};

struct ParkTool;

impl Tool for ParkTool {
    fn name(&self) -> &'static str {
        "wait"
    }

    fn call(&mut self, ctx: &mut ToolCtx, _args: &Value) -> Result<Value, String> {
        // 把宿主注入的 wake / checkpoint 原样带回 park，供宿主侧断言。
        ctx.finish_park(json!({
            "kind": "sleep",
            "signals": [{ "signal": "app.ci-result", "key": "done" }],
            "checkpoint": { "buildId": "b-9" },
            "echoWake": ctx.wake().clone(),
            "echoCheckpoint": ctx.checkpoint().clone(),
        }));
        Err(Parked::as_str().to_string())
    }
}

#[test]
fn a_tool_that_parks_emits_a_park_frame_carrying_the_injected_wake_and_checkpoint() {
    let (host_side, ext_side) = UnixStream::pair().expect("socket pair");
    let ext_read = ext_side.try_clone().expect("clone read");
    let ext_write = ext_side;

    let handle = thread::spawn(move || {
        let mut extension = Extension::new("park");
        extension.tools.push(std::sync::Arc::new(std::sync::Mutex::new(
            Box::new(ParkTool) as Box<dyn Tool>
        )));
        run_on(ext_read, ext_write, extension, Behavior::default())
    });

    let mut host = host_side;

    // ① hello
    write_frame(&mut host, &json!({ "kind": "hello" })).unwrap();
    let hello = read_frame(&mut host).unwrap();
    assert_eq!(hello.get("kind").and_then(Value::as_str), Some("hello"));

    // ② content（空句柄）
    write_frame(&mut host, &json!({ "kind": "content", "handles": {} })).unwrap();
    let nameplates = read_frame(&mut host).unwrap();
    assert_eq!(
        nameplates.get("kind").and_then(Value::as_str),
        Some("nameplates")
    );

    // ③ tool：注入 wake / checkpoint。
    write_frame(
        &mut host,
        &json!({
            "call": 7,
            "kind": "tool",
            "tool": "wait",
            "args": {},
            "state": Value::Null,
            "snapshot": {},
            "memo": {},
            "wake": { "reason": "signal", "signal": "app.ci-result", "key": "done" },
            "checkpoint": { "buildId": "b-9" },
        }),
    )
    .unwrap();

    // 读到一帧 park，而不是 final。
    let frame = read_frame(&mut host).unwrap();
    assert_eq!(frame.get("kind").and_then(Value::as_str), Some("park"));
    let park = frame.get("park").expect("park 描述");
    assert_eq!(park.get("kind").and_then(Value::as_str), Some("sleep"));
    assert_eq!(
        park.get("echoWake").and_then(|w| w.get("reason")).and_then(Value::as_str),
        Some("signal"),
        "工具读到了宿主注入的 api.wake"
    );
    assert_eq!(
        park.get("echoCheckpoint"),
        Some(&json!({ "buildId": "b-9" })),
        "工具读到了宿主注入的 api.checkpoint"
    );

    drop(host);
    let code = handle.join().expect("join");
    assert_eq!(code, 0);
}
