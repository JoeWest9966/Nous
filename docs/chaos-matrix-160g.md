# #160 G：任意 checkpoint 的 kill -9 全矩阵（覆盖表）

每个格子给出「对应代码与测试名」。约定：

- **杀法一（引擎 kill -9）**：同一 storage 上丢掉全部内存态（不 `close()` 直接 drop
  Session / Scheduler / AppState）再开 —— 协议 §3 认可的 kill -9 模拟，恢复由真调度器 /
  真任务 spec 从最后已提交 checkpoint 续跑，不是状态布景。
- **杀法二（扩展 worker kill -9）**：真 `kill -9` 扩展进程（`exts/*`，Server 层测试）。
- **杀法三（两者同时）**：杀 worker 的同帧丢掉宿主内存态，再重开。
- 六条断言的编号沿用票面：①续跑不重跑 ②已终态不重跑 ③submission 不丢不重不错结算
  ④副作用不重复 ⑤无半状态 ⑥快照对账。

`g160_*` 是本票新增；其余为既有判据（前缀即来源票：a1/a2/a3/b1/b2/b3/b4/c4/d1/d2/
d3/d4/s157/s159/e160/b160/fixspec/pi_ext）。

## generation（`crates/Pi/Durable/src/tasks/generation.rs`）

| 相位 | 引擎 kill -9 | 证据 |
|---|---|---|
| prepare | `g160_chaos_generation.rs::g160_kill9_at_prepare_full_window`（六条全） | 另有 `generation_task.rs::a3_crash_at_prepare_resumes_and_sends_exactly_one_request`、`a3_half_text_resumes_in_prepare…`（半截正文续写） |
| request | `g160_kill9_at_request_full_window` | `a3_crash_at_request_charges_one_failed_attempt_then_retries_once`；deferred 生产链：`Nous/Sessions/tests/b160_deferred.rs::b160_kill9_during_deferred_resumes_from_checkpoint` |
| retry | `g160_kill9_at_retry_full_window`（含「未到退避点不发请求」） | `a3_crash_at_retry_sleeps_again_then_resumes_without_sending_before_due` |
| poll | `g160_kill9_at_poll_full_window` | `a3_crash_at_poll_charges_failed_attempt_then_retries`；`b160_deferred_poll_success…`/`b160_abort_during_deferred_poll…` |
| tools | `g160_kill9_at_tools_full_window` | `a3_crash_at_tools_runs_tools_then_sends_the_next_request_once`；重放复用：`generation_task.rs::s159_a_replayed_tool_result_is_reused_from_the_slot_entry_without_executing` |
| afterTools | `g160_kill9_at_aftertools_full_window`（真管线 → Waiting@afterTools → 杀） | `generation_hooks.rs::c4_*`（afterTools 语义本体） |
| yield | `g160_kill9_at_yield_full_window`（真管线 → 交接 → 杀 → 续跑 successor） | `generation_hooks.rs::e160_a_crash_after_the_handover_resumes_the_successor_without_redoing_the_stretch`、`e160_abort_after_the_handover_reaches_only_the_live_successor` |
| finish | `g160_kill9_at_finish_full_window` | `a3_crash_at_finish_does_not_send_a_request` |
| drain | `g160_kill9_at_drain_full_window` | `a3_crash_at_drain_does_not_send_a_request` |

## tool（`crates/Pi/Durable/src/tasks/tool.rs` + 生产 `Nous/Sessions`）

| 格 | 证据 |
|---|---|
| call（TaskRecord / 结算） | `a160_pi_tool_tasks.rs::a160_every_model_tool_call_leaves_a_pi_tool_task_record`；`generation_task.rs::s159_a_checkpoint_result_without_its_entry_reruns_and_finishes_with_one`、`s159_a_done_slot_without_an_entry_reruns…` |
| execute 中途 kill -9 | `a160_pi_tool_tasks.rs::a160_crash_during_execute_recovers_without_duplicate_side_effects`（生产链、幂等键去重）；durable 层：`tasks_tool_unavailable.rs::s157_a_crash_in_execute_with_the_implementation_gone_yields_interrupted` |
| parked（含 wake/restart） | `tasks_tool_park.rs::b3_ci_tool_parks_then_a_restart_runs_no_tool_code_and_the_webhook_resumes_it`、`b3_stopping_a_parked_tool_runs_cancel_exactly_once` |
| gate | `a160_pi_tool_tasks.rs::a160_gate_block_fails_closed_through_the_production_tool_chain`；hook 帧：`tool_hooks.rs`（fail-closed） |
| nested | `tasks_tool_nested.rs::b4_a_crash_reconnects_nested_calls_by_key`；生产：`a160_nested_execute_tool_uses_nested_call_host_in_production` |
| append/set（输出提交纪律） | `d4_tool_commit_discipline.rs::d4_a_60s_tool_shows_running_within_1s_and_grows_output_while_it_runs`、`d4_between_two_tools_the_live_document_is_a_complete_base`、`s159_the_tool_slot_entry_is_committed_with_its_pi_tool_result`。**余量**：append 流中途的定点 kill -9 窗口没有单列格（纪律由上述提交纪律判据覆盖），需要的话后续票补。 |
| unoffered / 消失 | `a160_unoffered_call_settles_tool_unavailable_without_running_the_tool`、`s157_a_tool_that_no_longer_resolves_settles_tool_unavailable…`、`s157_a_parked_tool_whose_implementation_disappeared…` |

## compaction（`crates/Pi/Durable/src/tasks/compaction.rs`）

| 格 | 证据 |
|---|---|
| select / summarize × kill -9 | `compaction.rs::g160_kill9_at_summarize_places_exactly_one_summary_and_keeps_the_submission`（六条全） |
| 放置（放置边界） | `d2_manual_compaction_when_idle_places_immediately`、`d2_manual_compaction_while_busy_queues_then_boundary_places`、`d2_before_compact_summary_is_placed_without_model_summary` |
| stale | `d2_multiple_in_flight_farther_cut_wins`（杀内存态后重开、切得远者生效） |
| failure | `d2_failure_sets_live_failure_and_usage_is_recorded`、`d2_blocking_compaction_failure_fails_generation_without_request` |
| retry | `d2_summary_retry_backoff_shows_in_live`、`d2_overflow_retries_only_once_then_fails` |

## afterRun

| 格 | 证据 |
|---|---|
| 成功 / 失败 | `generation_hooks.rs::c4_*`（afterRun 任务读 run 区间）；`d2_failure…`（压缩失败） |
| 答案已提交后 orphan | `tasks_derived_blocked.rs::s157_an_orphaned_generation_settles_inputs_and_clears_run_with_a_run_failure` |
| 答案已提交后 fault | `s157_a_faulted_generation_does_not_retroactively_fail_an_answered_run` |
| orphan 工具 / 压缩 | `s157_an_orphaned_tool_marks_its_slot_done_without_faking_a_result_entry`、`s157_an_orphaned_compaction_leaves_no_running_status` |

## 自定义扩展任务（A2 调度器通用语义）

| 格 | 证据 |
|---|---|
| pending / running × kill -9 | `tasks_lifecycle.rs::a1_a_crashed_running_task_reopens_as_pending_with_one_more_restart_and_the_same_checkpoint`、`tasks_scheduler.rs::a2_crash_and_reopen_resumes_a_running_task_from_its_last_checkpoint`、`a2_crash_and_reopen_does_not_run_an_aborted_task_again` |
| waiting × kill -9 | `g160_chaos_tasks.rs::g160_kill9_at_waiting_resumes_the_parent_without_rerunning_work`（六条全） |
| sleeping × kill -9 | `tasks_sleep.rs::b1_a_sleep_survives_kill9_holds_no_process_and_resumes_from_its_checkpoint_at_the_deadline` |
| completing × kill -9 | `g160_chaos_tasks.rs::g160_kill9_at_completing_finalizes_the_held_outcome_and_never_runs_abort`（六条全）；hold 语义：`a2_completing_hold_defers_terminal_until_owned_work_drains` |
| abort / restart | `a2_abandon_on_restart_settles_with_restart_and_runs_the_abort_handler_exactly_once`、`a1_an_abort_mark_starts_the_restart_count_over…` |
| derived blocked 三原因 | `s157_missing_definition_keeps_the_task_pending_blocked…`、`s157_task_too_old_blocks_only_that_task…`、`s157_failed_migration_reports_once_and_retries_only_for_a_new_definition_identity`；重开重算：`s157_blocked_is_never_persisted_and_reopen_recomputes_it_from_the_registry` |
| orphaned | `s157_aborting_a_blocked_task_settles_orphaned_in_the_marking_commit_without_a_handler`、`s157_restart_mark_does_not_orphan_but_a_real_abort_does`、`s157_abort_waits_for_owned_work_to_drain_before_settling_orphaned` |

## signal

| 格 | 证据 |
|---|---|
| 到期 / 终端关闭 | `tasks_signals.rs::c160_deadline_paths_are_closed_and_marked_expired`、`b2_a_late_answer_after_the_deadline_is_closed_and_the_wake_is_expired`、`c160_delivery_results_combine_with_deadline_abort_and_terminal` |
| 投递 | `b2_a_persons_answer_wakes_a_sleeping_task_and_the_value_survives`（值跨重开存活） |
| 重复 | `b2_a_duplicate_delivery_on_the_same_key_does_not_wake_twice` |
| 迁移 | `c160_an_old_version_value_migrates_on_read_and_is_idempotent`、`c160_migration_does_not_rewake_or_double_deliver`、`c160_migration_outcomes_are_distinct_not_missing_task` |

## submission

| 格 | 证据 |
|---|---|
| queued / placed / done / unanswered / aborted | `inbox_submissions.rs::d1_inbox_steer_followup_write_and_withdraw_while_busy`、`d1_write_is_done_without_a_run_and_continue_is_placed_without_an_entry`、`d1_wait_resolves_on_done_and_unanswered…`；引擎 kill 后结算不丢：`g160_chaos_generation.rs` 全部窗口（③ 每格断言） |
| onAbort keep / withdraw | `d1_abort_withdraws_default_inputs_and_keeps_keep_for_the_next_run`、`fixspec_abort_settle.rs::fixspec_conversation_abort_withdraws_queued_inputs_but_keeps_on_abort_keep`、`fixspec_background_abort…`、`fixspec_cascade…` |

## 三种杀法的落点

| 杀法 | 测试 |
|---|---|
| 引擎 kill -9 | 上表全部（drop 内存态 + 同一 storage 重开，真调度器续跑） |
| 扩展 worker kill -9 | `Nous/Server/tests/pi_ext_production.rs::pi_ext_state_and_tool_result_share_one_commit_and_survive_restart`（稳定期）；`Nous/Server/tests/g160_worker_kill.rs::g160_worker_kill9_mid_call_leaves_no_half_state_and_the_call_is_repeatable`（**调用中**：零半状态 + 换代重发恰好一次） |
| 两者同时 | `g160_worker_kill.rs::g160_engine_and_worker_kill9_simultaneously_replay_committed_and_rerun_uncommitted`（已提交→重放；未提交→续跑一次；pi.ext / revisions 对账） |

## 诚实的余量（不冒充已覆盖）

- **工具 append 流中途**的定点 kill -9 窗口未单列（提交纪律由 d4 / s159 覆盖，见 tool 表）。
- durable 层没有「扩展 worker」进程，杀法二/三只在真扩展进程存在的 Server 层成立；
  durable 层的等价物是 orphan / 定义缺失语义（s157 系列），两者在表中各归各位。
- 慢消费者 Lagged / SSE 帧级负向判据属 #160 F（`snapshots` / `faux` 场景），不在 G 矩阵内。
