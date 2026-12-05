# 对齐矩阵（#160 H）：spec → 代码 → 生产测试 → 客户端夹具

> 本文件是 `docs/spec-from-pi-durable.md` §1 状态表四层标记（**库层 / 生产路径 / HTTP+SSE /
> kill-9 chaos**）的**逐格证据**：每行给出对应代码、每层的判据测试名（或文档名）、客户端
>（NousDesk / wire）能拿到的夹具。不接受「全部对齐」这类总结语；哪一格是 ◐ / ⏳，
> 就在哪一格写清缺什么、归哪张票。
>
> 标记：✅ 已落且有判据 · ◐ 部分落（写明缺口）· ➖ 该层无直接暴露（不适用）· ⏳ 待做。
> kill-9 的完整窗口矩阵在 `docs/chaos-matrix-160g.md`（本文件只引它的测试名，不复述）。
> 客户端夹具两类：`NOUS_FAUX_SCENARIO` 场景（`docs/faux-scenarios.md` 目录）与
> `fixtures/desk-79/`（真进程产出的首帧 / 帧序列，`scripts/capture-desk-frames.sh` 生成）。

## §2 Core records / entries / submissions

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `crates/Pi/Durable/tests/{records_domains,records_fixture,entries_query,session}.rs`（含 `fixtures/agent.sqlite` 只读回放） |
| 生产路径 | ✅ | `Nous/Server/tests/sessions_write_endpoints.rs`、`turn_real_provider.rs`（真 provider 产 entry） |
| HTTP+SSE | ✅ | `wire.md` 首帧 `entries[]`（唯一时间源）；`projection.rs` / `snapshots/`；`entry_appended` 帧族 |
| kill-9 | ✅ | `g160_chaos_generation.rs` 各窗口断言 ③⑤（entry / 文档不残留半状态） |
| 客户端夹具 | ✅ | 场景 `multi-message`（两条 `message_end`，`entryId` 不同）；`fixtures/desk-79/multi-message.*` |

## §3 Documents（文档域 / rewind / fork asOf）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/documents.rs`、`storage_roundtrip.rs`；`pi.ext` / `pi.context-edit` 新增 kind 见 decisions 2026-12-22 / 2026-12-22(#164) |
| 生产路径 | ✅ | `documents_off.rs`（可关）、`session_document_address.rs` |
| HTTP+SSE | ✅ | `wire.md` 首帧 `documents[]` / `signals` 块；`context_edit_sse.rs`（零新增事件族，#168） |
| kill-9 | ✅ | `g160_chaos_generation.rs` ⑤；`pi_ext_production.rs::…survive_restart`（`pi.ext` 与结果同 commit） |
| 客户端夹具 | ✅ | 场景 `context-edit`（#168：`contextExcluded` / `contextExcludedBy` 重连对账） |

## §4 / §4.1 事务（immediate 提交线；deferred 永久不做）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/{commit_semantics,commit_throughput,commit_with}.rs`；`Session::commit` 对 deferred 报 `DeferredUnsupported`（有测试证未写） |
| 生产路径 | ✅ | 全部生产提交走同一条 `Session` 线（`b160_deferred.rs` / `a160_pi_tool_tasks.rs`） |
| HTTP+SSE | ✅ | partial 按帧合流（`wire.md` SSE 表 `partial` / `message_update`，`docs/streaming.md` §2 节拍） |
| kill-9 | ✅ | chaos 矩阵全部窗口的前提（每次状态转换一次提交） |

## §5.1 Task 记录 / 状态机 / memos / restarts / version 拒载

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/{tasks_lifecycle,tasks_version,tasks_limit}.rs`（a1 系：`a1_a_crashed_running_task_reopens_as_pending…`） |
| 生产路径 | ✅ | `Scheduler::open` 生产接线（fixspec，判据 `fixspec_e2e.rs`） |
| HTTP+SSE | ✅ | `GET /v1/stats/tasks`（`GROUP BY status` 现算）；首帧 `tasks[]`（活任务）；`task_failed` 事件 |
| kill-9 | ✅ | `tasks_lifecycle.rs`（crashed running → pending +1 restart）；`g160_chaos_tasks.rs` |
| 客户端夹具 | ✅ | 场景 `afterrun`（活 `pi.afterRun` 任务 + `tasks[]` 形状） |

## §5.2–5.3 Effect sandwich / Terminal

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/{effect_sandwich,adoption,cancel}.rs`；`session::tasks::TaskHost` 的 `commit_intent`/`finish_tool`/`finalize_completing` |
| 生产路径 | ✅ | 生产 `pi.tool` 链逐调用走 sandwich（`a160_pi_tool_tasks.rs`） |
| HTTP+SSE | ➖ | intent→副作用→outcome 不上 wire；结果经 `pi.tool-result` entry 呈现 |
| kill-9 | ✅ | `g160_chaos_tasks.rs::g160_kill9_at_completing_finalizes_the_held_outcome_and_never_runs_abort`（六条全） |

## §5.4–5.5 调度器 / 结构化并发 / derived blocked / orphaned

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/{tasks_scheduler,tasks_derived_blocked}.rs`（a2 / s157 系） |
| 生产路径 | ✅ | `turn_resume_orphans.rs`（孤儿轮次收口）；`fixspec_e2e.rs` |
| HTTP+SSE | ✅ | 首帧 `tasks[]` 的 `blocked` 按当前 Registry 重算；`task_failed` |
| kill-9 | ✅ | `tasks_scheduler.rs::a2_crash_and_reopen_resumes_a_running_task_from_its_last_checkpoint`；`s157_blocked_is_never_persisted_and_reopen_recomputes_it…` |
| 客户端夹具 | ✅ | 场景 `recovered`（kill -9 后收尾现场：`generation` 已清、历史一个气泡） |

## §5.6 Sleeping / timers

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/tasks_sleep.rs`（`b1_a_sleep_survives_kill9…`）；`session::harness::Harness` 宿主循环 |
| 生产路径 | ✅ | fixspec 生产唤醒点续跑（`fixspec_e2e.rs`：不热自旋） |
| HTTP+SSE | ✅ | `GET /v1/stats/tasks` 的 `sleeping` 计数；`--active-tasks` CLI |
| kill-9 | ✅ | `b1_a_sleep_survives_kill9_holds_no_process_and_resumes_from_its_checkpoint_at_the_deadline` |
| 客户端夹具 | ✅ | 场景 `park` / `approval`（工具槽 `sleeping` / `waiting` 形状） |

## §5.7 Signals（注册表 / 迁移）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/tasks_signals.rs`（b2 / c160 系：deadline、重复、迁移幂等、`no_definition` 等五类结算不混 `missing_task`） |
| 生产路径 | ◐ | 宿主进程内注册已落（`SignalRegistry`）；**缺**：`migrate` 回调经进程外扩展 IPC 路由（扩展清单还没有 signal 声明，归后续票） |
| HTTP+SSE | ✅ | `POST /v1/tasks/:id/signal`（`signal_endpoint.rs`）；首帧 `signals` 块 |
| kill-9 | ✅ | `c160_migration_does_not_rewake_or_double_deliver`、`b2_a_late_answer_after_the_deadline_is_closed_and_the_wake_is_expired`（值跨重开存活） |
| 客户端夹具 | ✅ | 场景 `approval`（等着的键 / 已到未消费的键 / 过期值不进快照） |

## §6 Submissions / inbox

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/inbox_submissions.rs`（d1 系：steer / followUp / keep / withdraw / unanswered） |
| 生产路径 | ✅ | `/v1/messages` 走 `admit`（忙时排队，#158 + fixspec）；final 边界进决策区（#160 F，`ConversationStamp`） |
| HTTP+SSE | ✅ | `wire.md` 首帧 `submissions[]` + `InboxItem` 字段表；**队列顺序唯一真相是 `pi.inbox.items[]` 数组顺序**（decisions 2026-12-24 F） |
| kill-9 | ✅ | `g160_chaos_generation.rs` 全窗口断言 ③（不丢、不重、不跨任务错结算） |
| 客户端夹具 | ✅ | 场景 `steer-followup`（布景 + 真准入真 abort）；`fixtures/desk-79/steer-followup.*` |

## §7.1 Registry / agent 解析（六条 Rules）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `crates/Pi/Durable/src/harness/registry.rs`（C0 #143）；`harness_generation.rs` |
| 生产路径 | ✅ | 生产注册表组装（`ToolMachinery` 进 generation 注册表，#160 A） |
| HTTP+SSE | ➖ | 注册表进程内（spec §7.1 原文「process-local, not persisted」），无 wire 面 |
| kill-9 | ➖ | 同上：不持久化，重开后按清单重装（`c5_sections_restart.rs` 验证重开等价） |

## §7.1 wraps（声明式）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `harness/registry.rs` 的 `resolve_tool` / `resolve_section`（C6 #149 方案 1） |
| 生产路径 | ✅ | `nous.json` `wraps` 声明 → registry 解析 → 宿主解释 aspect |
| HTTP+SSE | ➖ | wrap 是宿主侧行为，无投影；被 wrap 的行为经 `pi.tool-result` / 段文本呈现 |
| kill-9 | ◐ | 无定点 kill 窗口；wrap 声明非状态，崩溃后由清单重装恢复（同 registry） |
| 客户端夹具 | ➖ | 声明在 `nous.json`，不经 wire |

## §7.2 Hooks（beforeTool / afterTool + gate / fail-closed）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/tool_hooks.rs`（gate park / fail-closed） |
| 生产路径 | ✅ | 进程外 hook 帧接生产链（#159 ①，`extension_hook_frames.rs`）；`a160_gate_block_fails_closed_through_the_production_tool_chain` |
| HTTP+SSE | ✅ | hook 帧协议（`docs/plugins.md` 帧协议段 / `exts/*`）；`pi.live` 工具槽状态即投影 |
| kill-9 | ✅ | `g160_worker_kill.rs::g160_worker_kill9_mid_call_leaves_no_half_state_and_the_call_is_repeatable` |
| 客户端夹具 | ➖ | hook 帧是扩展进程 ↔ 宿主协议，客户端只见结果 |

## §7.2 其余七种 hooks + beforeCompact

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/generation_hooks.rs`（c4 / e160 系；`onYield` = successor，见 §8.3 行） |
| 生产路径 | ✅ | `provider deferred` 请求链消费 `beforeProviderRequest` 替换 body（#160 B，`b160_deferred.rs`）；compaction 的 `before_compact` 第一决策（`compaction.rs::d2_before_compact_summary_is_placed_without_model_summary`） |
| HTTP+SSE | ✅ | `pi.live.run.yield` / `afterRun.tasks` 投影（`wire.md` live 块） |
| kill-9 | ✅ | `g160_kill9_at_{aftertools,yield,finish,drain}_full_window`；`e160_a_crash_after_the_handover_resumes_the_successor…` |
| 客户端夹具 | ✅ | 场景 `afterrun`（`afterRun.tasks` + 活任务）、`retry-poll-limit`（`run.yield` / retry 形状） |

## §7.3 工具管道（callers / deferred / nested / tool_unavailable）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/{tasks_tool_nested,tasks_tool_unavailable}.rs`（b4 / s157 系）+ `harness::agent` 单测 + `Nous/Sessions/tests/tool_pipeline.rs` |
| 生产路径 | ✅ | `ToolMachinery` + `SessionToolBackend`（#160 A）：`a160_pi_tool_tasks.rs`、`a160_nested_execute_tool_uses_nested_call_host_in_production` |
| HTTP+SSE | ✅ | 模型可见声明只留 pi-ai `Tool` 字段；`pi.tool-result` entry + `pi.live.tools[].entry` 同一提交 |
| kill-9 | ✅ | `a160_crash_during_execute_recovers_without_duplicate_side_effects`；`s157_a_crash_in_execute_with_the_implementation_gone_yields_interrupted` |
| 客户端夹具 | ✅ | 场景 `nested`（`parentCallId` / `taskId` / `summary` 形状）；`fixtures/desk-79/nested.*` |
| 备注 | — | **不采纳**：`tool_search` 本体、`images`（见 `not-ported.md`）；codemode 已采纳（#161），分层状态见 §7.6 / `spec-from-pi-durable.md` §1.1 |

## §7.3 park

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/tasks_tool_park.rs`（b3 系：park / cancel 恰一次 / invalid_park / webhook resume） |
| 生产路径 | ✅ | `SessionToolBackend` 接 `call_tool_resumed`（#160 A） |
| HTTP+SSE | ✅ | 工具槽 `sleeping` / `waiting` 投影（`wire.md` live 块） |
| kill-9 | ✅ | `b3_ci_tool_parks_then_a_restart_runs_no_tool_code_and_the_webhook_resumes_it` |
| 客户端夹具 | ✅ | 场景 `park` |

## §7.4 系统提示词 / 段 / 请求上下文

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/{system_sections,system_context,context_projection}.rs`（#160 D：`desired_sections`、`shown` 同源、fork / 重放不漂） |
| 生产路径 | ✅ | `c5_sections_restart.rs`、`prompt_injection.rs` / `skill_injection.rs`（段零增量、重放等价） |
| HTTP+SSE | ◐ | `pi.system` / `pi.context-edit` 投影已落（`context_edit_sse.rs`，#168）；**缺**：head rebaseline 的 `ContextEdit` 批量 omit、`toolsAdded`/`toolsRemoved` 请求工具表 diff（归 #160 H 之后的票） |
| kill-9 | ◐ | 无定点 kill 窗口；`shown` 由已提交 `pi.system` 重放（`system_sections.rs` 的重放判据覆盖「重开不漂」） |
| 客户端夹具 | ✅ | 场景 `context-edit`（`edits` 全量帧 + 重连 `contextExcluded`） |

## §7.5 reload

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 / 生产 | ✅ | #81 解冻；`catalog_refresh.rs` / `ext_rollback_endpoints.rs` |
| HTTP+SSE | ✅ | `/v1/extensions` 管理面（`extension_admin_endpoints.rs`） |
| kill-9 | ✅ | `pi_ext_production.rs::…survive_restart`（扩展态与结果同 commit，重开重装） |

## §7.6 codemode / tool-search

**codemode 已由 #161 正式反转（官方 `@earendil-works/djs` 0.3.1，不 fork）**。总状态与阶段表只认
`docs/spec-from-pi-durable.md` §1.1；口径/升级策略见 `docs/codemode.md`。

| 层 | 状态 | 证据 / 缺口 |
|---|---|---|
| 库层（Rust 适配层） | ◐ | 阶段 2 主链在本地分支 `feat/issue-161-phase2-mainchain`（wip `9edf7c66`）：`crates/Nous/Sessions/src/codemode/{docs,driver,host}.rs`、`tests/c161_codemode_mainchain.rs` 草稿，**未合 main、未过发布门**；阶段 3 功能面 ⏳ |
| 生产路径 | ⏳ | 阶段 2 未合入；原子准入/交付、终态/abort/恢复未接生产 `pi.tool`（票面 §6） |
| HTTP+SSE | ⏳ | 无 codemode 专属投影；脚本输出与 nested 槽只有通用 `pi.live` 形状（票面 §4.8） |
| kill-9 | ⏳ | 票面 §10.2 十个窗口未跑 |
| 原型（不接生产） | ✅ | 阶段 0 `prototype/codemode/`（顺序 / Promise.all / 跨进程恢复 / 拒绝重放）；阶段 1 `prototype/codemode/host/`（帧协议 v1 / 预算 / 审计 / 安全负向） |
| tool-search / images | ✅ 不采纳 | `not-ported.md`（决定 #132，带反悔点） |

## §8.2 `pi.live`（类型面 + 提交纪律 + 槽全生命周期）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/harness_live.rs` + d4 提交纪律（`d4_tool_commit_discipline.rs`：running 1s 内可见、两工具之间是完整 base） |
| 生产路径 | ✅ | `s159_the_tool_slot_entry_is_committed_with_its_pi_tool_result`（#159 ③） |
| HTTP+SSE | ✅ | `wire.md` live 块逐字段；`projection.rs` / `snapshots/`；慢消费者 Lagged 关流（#160 F，`sse_backpressure.rs`） |
| kill-9 | ✅ | chaos 全窗口断言 ⑤⑥（无半状态、快照对账） |
| 客户端夹具 | ✅ | 场景 `park` / `nested` / `compaction` / `retry-poll-limit`；`fixtures/desk-79/*` |

## §8.3 Generation（九相位；onYield = successor）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/generation_task.rs`（a3 / s159 系，九相位逐个 crash 窗口）；`generation_hooks.rs` 的 `e160_*`（successor：结构 / 交接 / turns / abort 范围） |
| 生产路径 | ✅ | `turn.rs` 薄壳（#158）+ deferred 真轮询（#160 B，`Nous/Sessions/tests/b160_deferred.rs`：成功 / retry / poll / 耗尽 / turn_limit / kill-9 / poll 中 abort 七判据） |
| HTTP+SSE | ✅ | `message_update` / `message_end` / `partial` 帧族；`pi.live.run` 投影 |
| kill-9 | ✅ | `g160_chaos_generation.rs`：prepare / request / retry / poll / tools / afterTools / yield / finish / drain 九窗口全六条 |
| 客户端夹具 | ✅ | 场景 `multi-message` / `slow-stream`（40 token/s 多帧）/ `retry-poll-limit`；`fixtures/desk-79/slow-stream.frames.jsonl` |

## §8.4 Tool 任务（call / execute / parked）

见 §7.3 工具管道与 park 两行（同一批判据）；嵌套槽全生命周期：`tasks_tool_nested.rs`（建 / running / sleeping / waiting / done+summary / 结算删除一次提交）。

## §8.5 工具轮 / maxTurns

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `generation_task.rs`（`run.turns` 落 `pi.live`；`maxTurns` 结算 `unanswered`/`turn_limit`） |
| 生产路径 | ✅ | `b160_deferred.rs::b160_turn_limit…`（#160 B 判据集） |
| HTTP+SSE | ✅ | `run.turns` / `runFailure.reason=turn_limit` 投影 |
| kill-9 | ✅ | `g160_kill9_at_tools_full_window` |
| 客户端夹具 | ✅ | 场景 `retry-poll-limit`（`run.turns=5`） |

## §8.6 `pi.usage`

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `crates/Pi/Durable/src/usage_ledger.rs` + `tests/usage_document.rs`（d3 系：记账点 = 提交点、零花费不写 base、`fork: initial`） |
| 生产路径 | ✅ | `/v1/stats/*` 只从文档读（`stats_endpoints.rs`）；摘要花费走同一口（`d2_summary_usage_goes_into_pi_usage`） |
| HTTP+SSE | ✅ | `wire.md` `/v1/stats/{usage,cost,conversations}` |
| kill-9 | ✅ | chaos 全窗口断言 ⑤（usage 不残留互相矛盾的半状态；每次变更整份 base，重开即对账） |
| 偏离登记 | — | `history: rewindable`（上游 `latest`）是**值级**刻意偏离，带反悔点，见 decisions 2026-12-19 D3 第 4 条 |

## §8.7 Compaction

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/compaction.rs`（d2 系：四层取值 / selectCut / 手动 / 阈值 / 溢出重试一次 / stale / failure） |
| 生产路径 | ✅ | 摘要放置走 `admit`（忙则排队、切点过旧 `stale`） |
| HTTP+SSE | ✅ | `pi.live.compactions` / `compactionFailure` 投影 |
| kill-9 | ✅ | `g160_kill9_at_summarize_places_exactly_one_summary_and_keeps_the_submission`（六条全） |
| 客户端夹具 | ✅ | 场景 `compaction`（`firstKept` 边界形状） |

## §9 watch / ConversationView

**不采纳（外围分歧）**：客户端走 SSE 事件流 + 合帧（`wire.md` 按事件钉住），不做上游状态视图。
证据：`projection.rs` / `sse_backpressure.rs` / `snapshots/`。反悔点见 `not-ported.md`。

## §9.4 task graph

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tasks::graph` 纯投影 + `Scheduler::task_graph()`（#157；`blocked` 重开重算） |
| 生产路径 | ✅ | Desk 只消费投影，不另推一份 |
| HTTP+SSE | ✅ | 首帧 `tasks[]`（id / kind / status / 会话 / 结局） |
| kill-9 | ✅ | `s157_blocked_is_never_persisted_and_reopen_recomputes_it_from_the_registry` |

## §10 / §11 存储契约与后端

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `conformance/storage_conformance.rs`（上游 32 案中可移植的 29 案）；`storage_roundtrip.rs` |
| 生产路径 | ✅ | 单 SQLite 后端 + 独立迁移链（`docs/storage.md`）；CLI `--backup`/`--check`（`cli_actions.rs`） |
| HTTP+SSE | ➖ | 存储无 wire 面；对账经 snapshot 同一读事务（首帧 `seq` 切点） |
| kill-9 | ✅ | 同一 storage 重开是 chaos 矩阵全部判据的载体 |
| 客户端夹具 | ✅ | `fixtures/agent.sqlite`（上游真库只读回放，`records_fixture.rs`） |

## Reset / Handoff

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | `tests/generation_reset.rs`（`reset()` 命令 / `pi.inbox` 最小队列 / 边界落地） |
| 生产路径 | ✅ | 生产 `turn.rs` 走同一条 `pi.generation` 路径（#158） |
| HTTP+SSE | ✅ | `pi.reset` entry 投影；`context.startEntryId` |
| kill-9 | ✅ | reset 边界在 chaos 矩阵的 submission / generation 窗口断言 ③ 内 |
| 客户端夹具 | ✅ | 场景 `reset-handoff`（`context.startEntryId` 落在 `pi.reset`，旧 entry 仍在） |

## ExecutionEnv（§2.2 / §8.4）

| 层 | 状态 | 证据 |
|---|---|---|
| 库层 | ✅ | B5 #142：`crates/Nous/EnvLocal/conformance/env_conformance.rs`（20 个 `createCase` 真后端绿；`watch` 九案 `not_supported`，登记在 `not-ported.md`） |
| 生产路径 | ✅ | `nous-env-local` 是生产环境实现 |
| HTTP+SSE / kill-9 | ➖ | 环境无 wire 面；进程内能力，随任务恢复 |

## group-commit

**暂缓（有数据）**：D6 #155，benchmark 先行（`docs/bench-commit.md`、decisions 2026-12-17）。
这不是对齐分歧，是性能决策，带反悔点。

## 余量总账（◐ / ⏳ 的归票）

| 余量 | 归属 |
|---|---|
| signal `migrate` 经扩展 IPC 路由 | 后续票（扩展清单加 signal 声明时） |
| head rebaseline 的 `ContextEdit` 批量 omit、`toolsAdded`/`toolsRemoved` 工具表 diff | #160 H 之后的票（spec §7.4 行已注） |
| 工具 append 流中途的定点 kill -9 窗口 | chaos 矩阵「诚实的余量」段；纪律由 d4 / s159 覆盖 |
| codemode 全套 | #161（已拍板官方 djs 0.3.1）：阶段 2 代码车道本地分支未合 → 3 功能面 → 4 发布/恢复验收；状态见 `spec-from-pi-durable.md` §1.1 |
