//! 票 #133（A1）判据 6：重启上限（spec §5.4 + §7.2 的 `afterTool` 例外）。
//!
//! 纯函数测试：上限的判定、话术、`afterTool` 例外、run 的 `runFailure` 结算形状。

use serde_json::json;

use pi_durable::harness::live::{end_run, LiveRun, LiveState, RunEnd, RunFailureReason};
use pi_durable::tasks::{
    self, after_tool_runs, cut_off_count, generation_cut_off_message, restart_limit_run_failure,
    task_cut_off_message, tool_cut_off_message, RestartLimit, DEFAULT_RESTART_LIMIT,
    LIMITS_RESTARTS,
};
use pi_durable::types::TaskRecord;

fn record(restarts: Option<i64>, kind: &str) -> TaskRecord {
    TaskRecord {
        id: 12,
        conversation_id: 2,
        kind: kind.to_string(),
        version: 1,
        input: json!({}),
        owner: None,
        background: false,
        abort_requested: false,
        abort_reason: None,
        abandon_on_restart: None,
        started_at: None,
        ended_at: None,
        restarts,
        state: json!({ "status": "running", "checkpoint": { "phase": "tools" } }),
        memos: None,
    }
}

#[test]
fn a1_the_default_limit_is_five_and_unlimited_never_reaches_it() {
    assert_eq!(DEFAULT_RESTART_LIMIT, 5);
    assert_eq!(RestartLimit::default(), RestartLimit::At(5));

    let five = record(Some(5), "pi.agent");
    assert!(RestartLimit::At(5).reached(&five));
    assert!(!RestartLimit::Unlimited.reached(&record(Some(999), "pi.agent")));

    // `restarts` 缺席 = 从没被掐断。
    assert!(!RestartLimit::At(5).reached(&record(None, "pi.agent")));
    assert!(!tasks::cut_off_too_often(RestartLimit::At(5), &record(None, "pi.agent")));
}

#[test]
fn a1_at_the_limit_the_cleanup_still_runs_and_past_it_after_tool_no_longer_runs() {
    let limit = RestartLimit::At(5);
    // 正好在上限：清理还可以做（上游 `salvageable` 的 `<=`）。
    assert!(limit.salvageable(&record(Some(5), "pi.tool")));
    assert!(after_tool_runs(limit, &record(Some(5), "pi.tool")));
    // 超过上限：`afterTool` 链不再跑 —— 它可能正是把任务掐断的原因（spec §7.2）。
    assert!(!limit.salvageable(&record(Some(6), "pi.tool")));
    assert!(!after_tool_runs(limit, &record(Some(6), "pi.tool")));
    // 没被掐断过的正常路径不受影响。
    assert!(after_tool_runs(limit, &record(None, "pi.tool")));
    assert!(after_tool_runs(RestartLimit::Unlimited, &record(Some(1_000), "pi.tool")));
}

#[test]
fn a1_builtin_kinds_end_themselves_and_extension_kinds_are_faulted() {
    let limit = RestartLimit::default();
    for kind in LIMITS_RESTARTS {
        assert!(limit.ends_itself(kind), "{kind} 是内置任务，自己结束");
        assert!(
            tasks::RestartLimit::At(0).ends_itself(kind),
            "判定与具体上限无关"
        );
    }
    assert!(!limit.ends_itself("ext.task"), "扩展的 kind 由调度器 faulted");
    assert!(!limit.ends_itself("nous.dispatcher.tick"));
}

#[test]
fn a1_the_cut_off_messages_match_the_upstream_wording() {
    assert_eq!(cut_off_count(None), "0 times in a row");
    assert_eq!(cut_off_count(Some(1)), "once");
    assert_eq!(cut_off_count(Some(3)), "3 times in a row");

    let task = record(Some(3), "pi.agent");
    assert_eq!(
        task_cut_off_message(&task),
        "Task 12 (pi.agent) was cut off 3 times without progress"
    );

    let tool = record(Some(1), "pi.tool");
    assert_eq!(
        tool_cut_off_message("bash", &tool),
        "Tool bash was interrupted once; it is not run again"
    );
    let tool = record(Some(3), "pi.tool");
    assert_eq!(
        tool_cut_off_message("bash", &tool),
        "Tool bash was interrupted 3 times in a row; it is not run again"
    );

    let generation = record(Some(3), "pi.generation");
    assert_eq!(
        generation_cut_off_message(&generation, "tools"),
        "The generation was interrupted 3 times in a row in its tools phase"
    );

    assert_eq!(
        tasks::abort_handler_cut_off_message(&record(Some(5), "ext.task")),
        "Abort handler of task 12 (ext.task) was cut off 5 times"
    );
}

#[test]
fn a1_a_faulted_terminal_at_the_limit_has_the_restart_limit_diagnostic() {
    let outcome = tasks::restart_limit_outcome(&record(Some(5), "ext.task"));
    assert_eq!(outcome["status"], json!("failed"));
    assert_eq!(outcome["error"]["detail"]["reason"], json!("restart_limit"));
    assert_eq!(
        outcome["error"]["message"],
        json!("Task 12 (ext.task) was cut off 5 times without progress")
    );
    // `faulted_outcome` 是同一个形状（A2 的 abort 上限也用它）。
    assert_eq!(
        tasks::faulted_outcome("boom")["error"]["detail"]["reason"],
        json!("restart_limit")
    );
}

#[test]
fn a1_the_restart_limit_settles_a_run_as_a_run_failure() {
    let task = record(Some(3), "pi.generation");
    let detail = generation_cut_off_message(&task, "tools");
    let mut live = LiveState {
        run: Some(LiveRun {
            task_id: 12,
            inputs: vec![21, 22],
            turns: 2,
            first: Some(31),
            after_run: None,
            yield_: None,
        }),
        ..Default::default()
    };

    let settlements = end_run(
        &mut live,
        12,
        &RunEnd::Unanswered {
            reason: RunFailureReason::RestartLimit,
            detail: Some(detail.clone()),
            settlement: None,
        },
    );
    // 这一轮的输入按 `unanswered` + `restart_limit` 结算。
    assert_eq!(settlements.len(), 2);
    for (_, settlement) in &settlements {
        assert_eq!(
            serde_json::to_value(settlement).unwrap()["status"],
            json!("unanswered")
        );
        assert_eq!(
            serde_json::to_value(settlement).unwrap()["reason"],
            json!("restart_limit")
        );
    }
    // run 本身按失败结算。
    let failure = live.run_failure.expect("runFailure 要写上");
    assert_eq!(failure.reason, RunFailureReason::RestartLimit);
    assert_eq!(failure.task_id, 12);
    assert_eq!(failure.inputs, vec![21, 22]);
    assert_eq!(failure.first, Some(31));
    assert_eq!(failure.detail.as_deref(), Some(detail.as_str()));
    assert!(live.run.is_none(), "结束的轮不再占着 run");

    // 同一形状的独立构造器（A3 生成任务用）。
    let failure = restart_limit_run_failure(12, vec![21, 22], Some(31), detail.clone());
    assert_eq!(failure.reason, RunFailureReason::RestartLimit);
    assert_eq!(failure.detail.as_deref(), Some(detail.as_str()));
}

#[test]
fn a1_a_generation_that_answered_before_the_limit_records_no_failure() {
    // 答完之后只跑 afterRun 任务的一轮：不管怎么结束都不记失败（spec §5.3/§8.3 的例外）。
    let mut live = LiveState {
        run: Some(LiveRun {
            task_id: 12,
            inputs: vec![21],
            turns: 3,
            first: None,
            after_run: Some(pi_durable::harness::live::AfterRun {
                tasks: Some(vec![41]),
            }),
            yield_: None,
        }),
        ..Default::default()
    };
    let settlements = end_run(
        &mut live,
        12,
        &RunEnd::Unanswered {
            reason: RunFailureReason::RestartLimit,
            detail: Some("The generation was interrupted 3 times in a row in its finish phase".into()),
            settlement: None,
        },
    );
    assert!(settlements.is_empty(), "答过的一轮结算不了输入");
    assert!(live.run_failure.is_none(), "答过的一轮不记 runFailure");
}

#[test]
fn a1_a_terminal_replacement_keeps_the_restart_limit_outcome_and_drops_the_state() {
    // A1 的记录形状：终态 = outcome + 无 checkpoint / 无 memos / 无 restarts。
    let stalled = TaskRecord {
        memos: Some(json!({ "kept": true })),
        ..record(Some(5), "ext.task")
    };
    let terminal = tasks::with_state(
        &stalled,
        json!({
            "status": "terminal",
            "outcome": tasks::restart_limit_outcome(&stalled),
        }),
    )
    .unwrap();
    assert_eq!(
        tasks::status(&terminal).unwrap(),
        pi_durable::tasks::TaskStatus::Terminal
    );
    assert!(tasks::checkpoint(&terminal).is_none());
    assert!(terminal.memos.is_none());
    assert!(terminal.restarts.is_none());
    assert_eq!(
        terminal.state["outcome"]["error"]["detail"]["reason"],
        json!("restart_limit")
    );
}