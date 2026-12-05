//! #161 2a 内核接缝的判据：`ToolTx`（事务性「子任务 + 文档」一批提交）与
//! `ToolRun::ResultWithWrites`（终态结果 + 额外写**同一次提交**）。
//!
//! 红的起点：接缝不存在时（改前），Code Mode 的「snapshot + open-call→nested 准入」
//! 只能先提交 snapshot 再单独建 nested（非原子），或先跑工具后补身份 —— 这两条都是
//! 票 #161 §6.1 明令禁止的。这里用假后端证明接缝本身：子任务、任务域文档、结果 entry
//! 都从**落库事实**断言，不 grep 方法名。
//!
//! 两段式（与生产 Code Mode 的窗口节奏同构）：
//! 1. 第一趟 execute：`commit_batch`（run 文档 + 嵌套子任务，**同一个 storage
//!    transaction**）→ park 在子任务上 —— 此时任务在世，读得到任务域文档；
//! 2. 第二趟 execute（唤醒）：`ResultWithWrites`（journal 文档随结果 entry 同批）→
//!    终态 —— 任务域文档随终态退役（spec §5，task 作用域 current-only）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use pi_durable::harness::clock::{Clock, ManualClock};
use pi_durable::session::{CommitOptions, Session};
use pi_durable::tasks::effect::Replay;
use pi_durable::tasks::tool::{
    self, nested_child_task, start, ToolBackend, ToolCallSpec, ToolExecutionResult, ToolRun,
    ToolRunRequest,
};
use pi_durable::tasks::{Scheduler, TaskStatus};
use pi_durable::{DocumentPoint, Storage, StorageWrite, TaskQuery};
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

/// 两段式假后端：第一趟（全新）用 `tx.commit_batch` 建「任务域文档 + 嵌套子任务」
/// （同一个 storage transaction）然后 park 等子任务；第二趟（唤醒）用
/// `ResultWithWrites` 把另一个文档写随结果 entry 同批提交。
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
        let task = tx.task_id();
        let conversation = tx.conversation_id();
        if request.wake.is_some() {
            // 第二趟（子任务已终态）：终态结果 + 另一个文档写，同一次提交。
            let final_doc_id = tx.mint_id().await?;
            return Ok(ToolRun::ResultWithWrites {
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
            });
        }
        let doc_id = tx.mint_id().await?;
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
        Ok(ToolRun::Park {
            park: json!({ "kind": "wait", "on": ids, "policy": "allSettled" }),
            details: None,
            diagnostics: None,
        })
    }
}

fn scan_pi_tool(storage: &Storage, conversation: i64) -> Vec<Value> {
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
        clock.clone(),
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

    // ── 第一趟：commit_batch（文档 + 子任务同一批）→ park ─────────────────────
    let parked = tool::drive_to_stable(&scheduler, id, clock.clone())
        .await
        .unwrap();
    assert_eq!(
        pi_durable::tasks::status(&parked).unwrap(),
        TaskStatus::Waiting,
        "commit_batch 之后任务 park 在子任务上：{parked:?}"
    );

    // 任务在世：任务域文档读得到，内容引用**同批**铸出的子任务 id —— 映射与子任务
    // 同一个事务（#161 2a 的原子准入）。WAL 允许并行只读连接，不必关 Session。
    {
        let storage = Storage::open_read_only(&path).unwrap();
        let run_record = storage
            .find_document(
                &json!({
                    "kind": "pi.codemode.run",
                    "scope": { "kind": "task", "taskId": id },
                    "key": "run",
                }),
                DocumentPoint::Current,
            )
            .unwrap()
            .expect("run 文档必须与子任务同批落库");
        let run = storage
            .materialize(
                run_record["id"].as_i64().unwrap(),
                DocumentPoint::Current,
            )
            .unwrap()
            .expect("run 文档可物化");
        let tasks = scan_pi_tool(&storage, 2);
        let child = tasks
            .iter()
            .find(|task| task["input"]["kind"] == json!("nested"))
            .expect("commit_batch 建的嵌套子任务必须在库里");
        assert_eq!(child["input"]["callId"], json!("call-cm/c3"));
        assert_eq!(child["input"]["tool"], json!("read"));
        assert_eq!(child["owner"], json!(id), "子任务 owner = 调用方任务");
        assert_eq!(
            run.value["openCalls"][0]["task"],
            json!(child["id"].as_i64().unwrap()),
            "run 文档的 open-call→nested 映射必须指向同批铸出的子任务"
        );
    }

    // ── 第二趟：唤醒 → ResultWithWrites（journal 随结果 entry 同批）→ 终态 ──────
    let record = scheduler
        .wait_for_task(id)
        .await
        .expect("codemode 任务到终态（owned 排干后 finalize）");
    assert_eq!(
        pi_durable::tasks::status(&record).unwrap(),
        TaskStatus::Terminal,
        "codemode 任务必须终态：{record:?}"
    );
    let entry_id = record.state["outcome"]["result"]["entryId"].as_i64().unwrap();
    drop(scheduler);
    drop(session);
    let storage = Storage::open_read_only(&path).unwrap();

    // ResultWithWrites 的 journal 与结果 entry **同一次提交**（都在库里）。
    // 注意：终态那批里新建的任务域文档会躲过退役清单（retire 读的是已落库的行）——
    // 所以它还在；窗口提交里建的文档（run）则随终态正常退役。
    let journal = storage
        .find_document(
            &json!({
                "kind": "pi.codemode.journal",
                "scope": { "kind": "task", "taskId": id },
                "key": "journal",
            }),
            DocumentPoint::Current,
        )
        .unwrap()
        .expect("journal 必须随结果 entry 同批落库（ResultWithWrites）");
    assert!(journal["id"].as_i64().is_some());
    let run_gone = storage
        .find_document(
            &json!({
                "kind": "pi.codemode.run",
                "scope": { "kind": "task", "taskId": id },
                "key": "run",
            }),
            DocumentPoint::Current,
        )
        .unwrap()
        .is_none();
    assert!(run_gone, "窗口里建的 run 文档随任务终态退役（spec §5）");

    let entries = storage
        .scan_entries(
            &pi_durable::EntryQuery {
                conversation_id: 2,
                min_entry_id: None,
                max_entry_id: None,
                order: None,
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
    assert_eq!(
        result_entry["model"][0]["content"][0]["text"], json!("script output"),
        "结果 entry 的内容来自 ResultWithWrites 的 result：{result_entry:?}"
    );
}
