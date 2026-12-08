//! #172：会话执行面（`machine` / `cwd`）必须真的落进 `pi.agent`，并在工具执行前读回来。
//!
//! 这条曾经是空的：`POST /v1/sessions {machine}` 的 201 回包正确、会话行也带机器名，
//! 但工具仍在本机跑。判据钉在「写进去」与「读回来」两端，中间不依赖界面。

use pi_durable::session::Session;
use serde_json::json;

fn temp_db(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-session-env-{tag}-{}-{:?}.sqlite",
        std::process::id(),
        std::thread::current().id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

#[tokio::test]
async fn created_machine_and_cwd_are_read_back_for_tool_execution() {
    let session = Session::open(&temp_db("created")).unwrap();
    let created: serde_json::Value = session
        .create_conversation(json!({
            "name": "远端",
            "machine": "build-host",
            "cwd": "/workspace/project",
        }))
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();

    let environment = pi_durable::session::commands::session_environment(&session, id)
        .await
        .unwrap();
    assert_eq!(environment.machine.as_deref(), Some("build-host"));
    assert_eq!(environment.cwd.as_deref(), Some("/workspace/project"));
    session.close().await.unwrap();
}

#[tokio::test]
async fn configuring_machine_moves_the_next_tool_call_not_only_the_reply() {
    let session = Session::open(&temp_db("patched")).unwrap();
    let created: serde_json::Value = session
        .create_conversation(json!({ "name": "" }))
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    assert_eq!(
        pi_durable::session::commands::session_environment(&session, id)
            .await
            .unwrap(),
        pi_durable::session::commands::SessionEnvironment::default(),
        "没选机器 = 本机"
    );

    let result = pi_durable::session::commands::configure_session(
        &session,
        id,
        json!({ "machine": "build-host", "cwd": "/srv/checkout" }),
    )
    .await
    .unwrap();
    assert_eq!(result.value["machine"], json!("build-host"));
    assert_eq!(result.value["cwd"], json!("/srv/checkout"));

    let environment = pi_durable::session::commands::session_environment(&session, id)
        .await
        .unwrap();
    assert_eq!(environment.machine.as_deref(), Some("build-host"));
    assert_eq!(environment.cwd.as_deref(), Some("/srv/checkout"));
    session.close().await.unwrap();
}

#[tokio::test]
async fn an_empty_machine_string_means_local_not_a_machine_named_blank() {
    let session = Session::open(&temp_db("blank")).unwrap();
    let created: serde_json::Value = session
        .create_conversation(json!({ "name": "", "machine": "   ", "cwd": "  " }))
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    let environment = pi_durable::session::commands::session_environment(&session, id)
        .await
        .unwrap();
    assert_eq!(environment.machine, None);
    assert_eq!(environment.cwd, None);
    session.close().await.unwrap();
}