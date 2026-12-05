//! #161 2a 内核接缝的判据：`ToolTx`（事务性「子任务 + 文档」一批提交）与
//! `ToolRun::ResultWithWrites`（终态结果 + 额外写**同一次提交**）。
//!
//! 红的起点：接缝不存在时（改前），Code Mode 的「snapshot + open-call→nested 准入」
//! 只能先提交 snapshot 再单独建 nested（非原子），或先跑工具后补身份 —— 这两条都是
//! 票 #161 §6.1 明令禁止的。这里用假后端证明接缝本身：子任务、任务域文档、结果 entry
//! 都从**落库事实**断言，不 grep 方法名。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::tool::{
    self, drive_to_stable, nested_child_task, start, ToolBackend, ToolCallSpec,
    ToolExecutionResult, ToolRun, ToolRunRequest,
};
use pi_durable::tasks::{Scheduler, TaskStatus};
use pi_durable::{StorageWrite, TaskQuery};
use serde_json::{json, Value};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nous-c161tx-{tag}-{}-{}.sqlite",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::SeqCst)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

async fn conversation(session: &Session, id: i64) {
    session
        .commit(
            vec![StorageWrite::Conversation(json!({ "id": id }))],
            CommitOptions::default(),
        )
        .await
        .expect("建会话");
}

/// 用 `tx.commit_batch` 建「一个任务域文档 + 一个嵌套子任务」（同一个 storage
/// transaction），再用 `ResultWithWrites` 把另一个文档写随结果 entry 同批提交。
struct TxBackend;

#[async_trait]
impl ToolBackend for TxBackend {
    fn replay(&self, _tool: &str) -> Replay {
        Replay::Safe
    }

    async fn execute(&self, request: ToolRunRequest) -> Result<ToolRun, String> {
        if request.tool != "codemode" {
            return Ok(ToolRun::Result(ToolExecutionResult::text("inner tool")));
        }
        let tx = request
            .tx
            .as_ref()
            .ok_or("codemode needs the ToolTx seam (#161 2a)")?
            .clone();
        let doc_id = tx.mint_id().await?;
        let final_doc_id = tx.mint_id().await?;
        let task = tx.task_id();
        let conversation = tx.conversation_id();
        let child = nested_child_task(
            conversation,
            task,
            &request.call_id,
            Replay::Safe,
            "read",
            json!({ "path": "/tmp/x" }),
            "c3",
            true,
        );
        // 「文档 + 子任务」一批：文档内容引用子任务 id（writes_of 拿到铸好的 id 才拼）。
        let ids = tx
            .commit_batch(
                vec![child],
                Vec::new(),
                Box::new(move |minted| {
                    let child = minted.children.first().copied().unwrap_or_default();
                    Ok(vec![StorageWrite::DocumentCreate {
                        id: doc_id,
                        record: json!({
                            "id": doc_id,
                            "kind": "pi.codemode.run",
                            "key": "run",
                            "scope": { "kind": "task", "taskId": task },
                        }),
                        content: pi_durable::DocumentContent::Base {
                            version: 1,
                            value: json!({ "openCalls": [{ "vm": 3, "task": child }] }),
                        },
                    }])
                }),
            )
            .await?;
        assert_eq!(ids.len(), 1, "commit_batch 返回子任务 id");
        // 终态结果 + 另一个文档写，同一次提交（ToolFinishPlan::extra）。
        Ok(ToolRun::ResultWithWrites {
            result: ToolExecutionResult::text("script output"),
            writes: vec![StorageWrite::DocumentCreate {
                id: final_doc_id,
                record: json!({
                    "id": final_doc_id,
                    "kind": "pi.codemode.journal",
                    "key": "journal",
                    "scope": { "kind": "task", "taskId": task },
                }),
                content: pi_durable::DocumentContent::Base {
                    version: 1,
                    value: json!({ "windows": [] }),
                },
            }],
        })
    }
}

fn scan_pi_tool(storage: &pi_durable::Storage, conversation: i64) -> Vec<Value> {
    storage
        .scan_tasks(
            &TaskQuery {
                conversation_id: Some(conversation),
                kind: Some("pi.tool".to_string()),
                ..Default::default()
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items
}

#[tokio::test]
async fn c161_tx_commit_batch_and_result_with_writes_are_one_transaction() {
    let path = temp_db("tx-seam");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_000));
    let session = Arc::new(Session::open(&path).unwrap());
    conversation(&session, 2).await;
    let scheduler = Scheduler::open_scoped(
        session.clone(),
        clock,
        tool::tool_registry(
            Arc::new(TxBackend) as Arc<dyn ToolBackend>,
            Arc::new(pi_durable::tasks::NoToolHooks),
        ),
        pi_durable::tasks::limit::RestartLimit::default(),
    )
    .await
    .unwrap();

    let id = start(
        &scheduler,
        2,
        &ToolCallSpec::new("codemode", json!({ "code": "return 1" }), "call-cm"),
    )
    .await
    .unwrap();
    let record = drive_to_stable(&scheduler, id, clock).await.unwrap();
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal,
        "codemode 任务必须终态：{record:?}"
    );
    let entry_id = record.state["outcome"]["result"]["entryId"].as_i64().unwrap();
    drop(scheduler);
    drop(session);
    let storage = pi_durable::Storage::open_read_only(&path).unwrap();

    // ① commit_batch：嵌套子任务落库（owner = codemode 任务，嵌套身份 <callId>/c3）。
    let tasks = scan_pi_tool(&storage, 2);
    let child = tasks
        .iter()
        .find(|task| task["input"]["kind"] == json!("nested"))
        .expect("commit_batch 建的嵌套子任务必须在库里");
    assert_eq!(child["input"]["callId"], json!("call-cm/c3"));
    assert_eq!(child["input"]["tool"], json!("read"));
    assert_eq!(child["owner"], json!(id), "子任务 owner = 调用方任务");
    let child_id = child["id"].as_i64().unwrap();

    // ② 同批的任务域文档：内容引用同批铸出的子任务 id（映射与子任务同一个事务）。
    let run_record = storage
        .find_document(
            &json!({
                "kind": "pi.codemode.run",
                "scope": { "kind": "task", "taskId": id },
                "key": "run",
            }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .expect("run 文档必须与子任务同批落库");
    let run_doc = storage
        .materialize(
            run_record["id"].as_i64().unwrap(),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .expect("run 文档可物化");
    assert_eq!(
        run_doc.value["openCalls"][0]["task"], json!(child_id),
        "run 文档的 open-call→nested 映射必须指向同批铸出的子任务"
    );

    // ③ ResultWithWrites：journal 文档与结果 entry 同一次提交（都在库里）。
    let journal = storage
        .find_document(
            &json!({
                "kind": "pi.codemode.journal",
                "scope": { "kind": "task", "taskId": id },
                "key": "journal",
            }),
            pi_durable::DocumentPoint::Current,
        )
        .unwrap()
        .expect("journal 文档必须随结果 entry 同批落库");
    assert!(journal["id"].as_i64().is_some());

    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                ..Default::default()
            },
            100,
            None,
        )
        .unwrap()
        .unwrap()
        .items;
    let result_entry = entries
        .iter()
        .find(|entry| entry["id"].as_i64() == Some(entry_id))
        .expect("结果 entry 在转录里");
    assert_eq!(result_entry["kind"], json!("pi.tool-result"));
}
