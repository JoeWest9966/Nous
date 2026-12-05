# 从 pi-durable 采纳什么、不采纳什么

上游 `packages/durable/docs/spec.md`（7,351 行）是 **agent 部分的唯一语义真相**。

> **2026-12-10 改向：agent 部分 = 上游的完整 Rust 重写。**
> 总票 **#132**，20 张子票（#133–#155）覆盖 spec 的全部章节；本文件不再是「挑着采纳」的清单，
> 而是**对齐状态表 + 偏离登记**。以前「第一版够用」那类理由全部作废（park / signals / 钩子链 /
> 任务机器都在票上）。

## 0. 范围与唯一结构性偏离

- **对齐范围**：`pi-durable` / `nous-sessions` / `nous-extend` / `nous-ext-sdk` —— 即 agent 本体。
- **外围不对齐**：模型插件、触发器、元素库、NousDesk 等是 agent 之外的宿主自由度。上游
  spec §7.1 明说 registry「process-local, not persisted」、§4 允许宿主自接 breaker，我们的
  隔离 / 预算 / 熔断 / 审计属于这一层，保留。
- **唯一结构性偏离：扩展进程外置**（一扩展一进程 + 帧协议）。由此产生两条特殊纪律：
  1. **状态搬进提交，进程留在外面**：扩展状态落 `pi.ext` 文档、与结果同一 commit，hook 只读
     宿主投影的 snapshot、只返回新状态（C2 #145）。
  2. **wraps 走声明式**（C6 #149 已拍板方案 1）：同进程装饰对象这件事进程外做不到，
     `nous.json` 的 `wraps` 声明 aspect 枚举（timing / argvPrefix / deny / prefix / suffix），
     解析在 registry、应用在宿主（见 decisions 2026-12-15）。

## 1. 对齐状态表（spec 章节 → 四层状态 / 票 / 判据）

> **每行分四层给状态（#160 H）**：库层（`crates/Pi/Durable`）/ 生产路径（Sessions / Server 真链路）/
> HTTP+SSE（wire / 投影）/ kill -9 chaos。标记：✅ 有判据 · ◐ 部分（详情列写缺口与归票）·
> ➖ 该层无直接暴露 · ⏳ 待做 · ⊘ 不采纳。**逐格证据（测试名 / 文件名 / 客户端夹具）在
> `docs/alignment-matrix.md`**；kill -9 的窗口矩阵在 `docs/chaos-matrix-160g.md`。
> 不接受单一「已落」覆盖所有层。

| 上游章节 | 内容 | 库层 | 生产路径 | HTTP+SSE | kill-9 | 详情（票 / 判据 / 余量） |
|---|---|---|
| §2 Core records / entries / submissions | 会话、entry、fork、submission | ✅ | ✅ | ✅ | ✅ | 已落（`pi.context-edit` 是新增 kind，见 #164 / `docs/decisions.md` 2026-12-22） |
| §3 Documents | 文档域、rewind、fork-asOf | ✅ | ✅ | ✅ | ✅ | 已落（`pi.ext` 是新增 kind，见 C2 #145） |
| §4 / §4.1 事务 / deferred commit | 提交线、延后落库 | ✅ | ✅ | ✅ | ✅ | 提交线已落；**deferred 不做**（永久，见 §3） |
| §5.1 Task 定义 / 记录 | 任务状态机、memos、restarts、version 拒载 | ✅ | ✅ | ✅ | ✅ | 已落（A1 #133：`pi_durable::tasks` + `session::tasks::TaskHost`；调度循环仍在 A2） |
| §5.2–5.3 Effect sandwich / Terminal | intent→副作用→outcome；终态原子四件事 | ✅ | ✅ | ➖ | ✅ | 已落（A5 #134：`pi_durable::tasks::effect` + `session::tasks::TaskHost` 的 `commit_intent` / `recover_tool` / `finish_tool` / `finalize_completing`；接线到 turn 工具环等 A2 调度器与 B3 park） |
| §5.4–5.5 调度器 / 结构化并发 | 预留循环、abort 级联、ownership；derived blocked 三原因 / abort → `orphaned` / 内置任务收尾 | ✅ | ✅ | ✅ | ✅ | 已落（A2 #135；#157 补派生 blocked、`orphaned` 与 `settle_builtin`；**fixspec** 补 abort/级联撤排队输入、partial → aborted entry、task 文档退役） |
| §5.6 Sleeping / timers | 睡眠落库、`onWake` 宿主契约 | ✅ | ✅ | ✅ | ✅ | 已落（B1 #138：`NextState::Sleeping` + `TaskHost::sleep_until` / `sleep_for` + `tasks::sleep` + `session::harness::Harness`；A2 落内存版 `wake()`；**fixspec** 生产启动路径接上 `Scheduler::open` + Harness 宿主循环，睡着的任务不再热自旋、由唤醒点续跑） |
| §5.7 Signals | 等外部世界、`harness.signal()` | ✅ | ◐ | ✅ | ✅ | 已落（B2 #139：`pi_durable::tasks::signals` + `TaskHost::signal` / `signal_writes` / `read_signal`，`NextState::Sleeping` 带 `signals`、预留写 `wake`，`/v1/tasks/:id/signal`；**#160 C**：signal 定义表 `SignalRegistry` / `StaticSignalRegistry`（名字 / 版本 / schema / `migrate` / 扩展归属的唯一解析来源）+ 旧版本值的读时迁移，`no_definition` / `owner_unavailable` / `no_migrator` / `migration_failed` / `migrated_invalid` / `newer_stored` 各自结算、都不混 `missing_task`；HTTP 端点注册表优先。**未做**：`migrate` 回调经进程外扩展 IPC 路由（今天由宿主进程内注册，扩展清单还没有 signal 声明） |
| §6 Submissions / inbox | steer / followUp / admit / `SubmissionSettled` | ✅ | ✅ | ✅ | ✅ | 已落（D1 #150：`harness::submissions` 准入 / wait / withdraw + `harness::inbox` 三态边界 + `pi.generation` postTools/final 边界与后继 run。判据 `inbox_submissions.rs`。**生产 `turn.rs` 已切成 `pi.generation` 薄壳**（#158；`TaskRuntime::admit` 让 hook 任务也能放输入，见 decisions 2026-12-17；**fixspec** `/v1/messages` 改走 `admit`：忙时排队不起轮） |
| §7.1 Registry / agent 解析 | 进程内注册表、六条 Rules | ✅ | ✅ | ➖ | ➖ | 已落（C0 #143：`pi_durable::harness::registry`）；`PromptInput` 的 `agent` / `env` / `shown` 进 section 帧在 C5 #148 |
| §7.1 wraps | 工具 / 段装饰 | ✅ | ✅ | ➖ | ◐ | 已落（C6 #149 方案 1 声明式 wrap：清单 `wraps` 声明 + registry `resolve_tool` / `resolve_section` + 宿主解释 aspect；进程外扩展不执行 wrap 代码） |
| §7.2 Hooks（9 种） | beforeTool / afterTool | ✅ | ✅ | ✅ | ✅ | 已落（C3 #146：`tasks::hooks` 链 + `tasks::tool` 的 `pi.tool`；gate park / fail-closed，见 decisions 2026-12-14） |
| §7.2 其余七种 | beforeRequest / beforeProviderRequest / afterResponse / onYield / afterTools / afterRun | ✅ | ✅ | ✅ | ✅ | 已落（C4 #147：`tasks::generation_hooks` 的 7 种组合函数 + `pi.generation` 的 `afterTools` / `yield` 相位与 `finish` / `drain` 的 `afterRun`；`hookTask` 子任务与报告；见 decisions 2026-12-15） |
| §7.2 `beforeCompact` | 范围选定后、摘要前的第一个决策 | ✅ | ✅ | ➖ | ✅ | 已落（D2 #151 接的线：`pi.compaction` 的 `select` 相位在范围选定后先问 `HookAsk::before_compact`，第一个决策获胜；没有 hook 表时退回 `GenerationBackend::before_compact` 接缝） |
| §7.3 工具管道 | callers / modelTools / deferred / 嵌套 / `tool_unavailable` 全分支 | ✅ | ✅ | ✅ | ✅ | 已落（B4 #141：`harness::agent` 把 `pi.agent` 的 `tools` / `modelTools` × 声明面（`ToolDecl.callers` / `deferred`）解成三张表 `enabled` / `tools` / `callable` / `deferred`；`tool_set::ToolSet` 配上声明面、`generation_backend` 读它，模型可见声明只留 pi-ai `Tool` 的字段；嵌套 `executeTool()` 落 `tasks::tool` 的 `NestedCallHost`——子任务 + `NestedCallDoc`（`pi.tool.nested-call`）+ `pi.live.nestedTools` 槽**一次提交**，回执 `{kind:"nested"}`、不追加 entry；子任务 faulted / 孤儿给合成错误结果。判据 `tasks_tool_nested.rs` / `tool_pipeline.rs` / `harness::agent` 单测；**#157** 补 `unoffered` / 解析消失 / park 醒来消失 / 崩在 execute 四分支，判据 `tasks_tool_unavailable.rs`）。**不采纳**：`tool_search` 本体（codemode 归 #161，见 §7.6 行） |
| §7.3 park | 工具挂起、cancel、invalid_park | ✅ | ✅ | ✅ | ✅ | 已落（B3 #140：`tasks::tool` 的 `pi.tool` 三相位任务 `call` / `execute` / `parked` + `ToolBackend` 注入；park 的 checkpoint 由宿主落 `parked` checkpoint、唤醒注入 `wake`/`checkpoint`；`cancel` / `invalid_park` / replay 策略；判据 `tasks_tool_park.rs` + SDK `park_frame.rs`）。嵌套槽位已落（B4 #141：park 的 `sleeping` / `waiting` 状态、唤醒回 `running`）；生产 `ToolBackend` 适配器已落（#160 A：`tool_backend::SessionToolBackend` 接 `call_tool_resumed`，park 映射 `ToolRun::Park`）；`replay` 已在 `ToolDecl` 声明面（`with_replay`） |
| §7.4 系统提示词 / 段 / §2.1 context | 段进系统提示词、请求上下文裁剪 | ✅ | ✅ | ◐ | ◐ | 已落（11-23；C5 #148：段按 section key 进 `sections`、`shown` 由已提交 `pi.system` 重放、`tag` 包裹与 key 校验在渲染侧、`pi.system` 收敛到一个写入口；**#160 D**：`system::desired_sections` 把 agent `instructions` 放在段表最后、带 tag、扩展不可占用（`pi.agent.instructions` 经 `POST /config` 设置），段顺序变化 / 同名就地覆盖 / 删除 / `instructions` 组合逐项有判据，`shown` ↔ 模型 system ↔ 已提交 `pi.system` 同源且 fork / 重放不漂；§2.1 步骤 6–10 在 `generation::active_messages` 落地（工具结果按 call 顺序紧跟、缺结果补 `missing_result` error、无前驱的结果丢弃、`aborted`/`error`/`deferred` assistant 不进请求、baseline 的第一条 system 提前）。**未做**：head rebaseline 的 `ContextEdit` 批量 omit、`toolsAdded`/`toolsRemoved` 的请求工具表 diff（各自归 #160 H 之后的票） |
| §7.5 reload | 扩展级重载 | ✅ | ✅ | ✅ | ✅ | 已落（#81）；发布语义归 C0 |
| §7.6 codemode / tool-search | 模型写脚本调工具 | ◐ | ◐ | ◐ | ⏳ | **2a 主链已落**（#161）：`Nous/Sessions/src/codemode/` 的 `CodeModeBackend` 把 `codemode` 接进生产 `pi.tool` 主链；`ToolTx::commit_batch` 做「run+journal+snapshot+open-call→nested+槽」同事务准入，delivery/settle 升序，终态 `ResultWithWrites` 与结果同批；`exit()`/dropped、宿主死亡从最后提交点恢复、`pi.codemode.store` 占位（rewindable/asOf）都有判据 `c161_codemode_mainchain.rs`（10 条）+ `tasks_tool_tx.rs` + `frame_proc.rs`。**阶段 3（宿主侧）已落**：`// @options:`、`store`/`load`（缓冲 + 大小限制 + 成功才写 + exit 保留）、`text`/`image`/`console` 内容类型与结果排版（token 截断 + `output.txt`/`image-N.*`）、工具发现（`searchTools`/`describeTool`/`describeNamespace` + namespaces + deferred/hidden 规则）、`structuredOutput` 特例、`models.*`（catalog / 内部工具 durable 视图 / 能力闸门 / 真实错误）；判据 `prototype/codemode/host/tests/*.mjs`（`node run-tests.mjs` 15 组）。**阶段 4 矩阵已落**：§10.2 全窗口（`c161_codemode_chaos.rs` 20 条，六条断言统一收口）、§10.1 差分（含脚本 throw/syntax/stalled、旧版 djs 真实 snapshot fixture 的升级续跑与两类真实拒载的 deliveries 重放）、覆盖表 `docs/codemode.md` §8.1。**还没做**：durable 侧 rewind/fork 存储层判据、`timeout_ms` 并入 run 文档 deadline、TypeScript 声明段渲染（inline 预算）、`ToolDecl` 的 structured/deferred/namespace 面与内部模型工具注册、模型并发串行、constrained sampling、真实 faux/HTTP/SSE 证据；tool-search / images 仍不采纳；四层逐格与阶段表见 `docs/codemode.md`。 |
| §8.2 `pi.live` | 类型面 + 提交纪律（每状态转换一次提交；工具槽全生命周期 + 节流发布） | ✅ | ✅ | ✅ | ✅ | 已落（D4 #153；C4 #147 加了 `run.yield` 这个加法字段；B4 #141 补齐 `nestedTools` 的全生命周期：建任务那次追加、intent 换 `running`（+实参）、park 换 `sleeping` / `waiting`、终态 `done` + `summary`、调用方结算传递删除；#159 第 3 条补 `generation.sleeping` / `generation.waiting` 与 `tools[].entry`（与 `pi.tool-result` 同一次提交，崩溃重开凭它不重跑）） |
| §8.3 Generation | 九相位任务 | ✅ | ✅ | ✅ | ✅ | 已落（A3 #136 七相位 + C4 #147 的 `afterTools` / `yield`；`runtime_commit_then` / `runtime_spawn_then` 让「子任务 id」能在一次提交里写进 `pi.live.run` / `waiting.on`；答案 entry id 用 D1 的 `TaskRuntime::mint_id` 先铸；判据 `generation_task.rs` / `generation_hooks.rs` / `generation_adapter.rs`）。`turn.rs` 已是薄壳（#158：1086 → 384 行，旧循环零残留，resume.rs 退役）。**#160 B**：真 provider 的 deferred 轮询接进生产（`ProviderBackend::fetch_deferred`/`cancel_deferred` 走 `pi-ai::DeferredProvider`；`isRetryableAssistantError` 移植到 `nous-ai-types/src/utils/retry.rs` 补 `retryable` 分类；睡着的 abort mark 立即收敛；判据 `nous-sessions/tests/b160_deferred.rs`）。**#160 E**：`onYield` 续跑改成上游的 **successor generation**（一次提交：答案 + `pi.user` 续跑 entry + 新任务 + `pi.live.run` 交接 + `turns` 归 0；旧任务 `completed` 收尾，输入结算到最后一个 successor；`stretch` 退役；判据 `pi-durable/tests/generation_hooks.rs` 的 `e160_*`） |
| §8.4 Tool 任务 | call / execute / parked 相位 | ✅ | ✅ | ✅ | ✅ | 已落（B3 #140：`pi.tool` version 4 三相位 `call` / `execute` / `parked` + abort handler；`call` / `execute` 在 C3 #146 上带 `beforeTool` / `afterTool` 链与 gate park；调用身份 **C1 #144**）。**生产路径已接**（#160 A）：`ToolMachinery` 进 generation 注册表，`tools` 相位为每个调用建 `pi.tool` 子任务（顺序轮，一次提交建下一个）、从回执读 `entryId`/`control`；`ProviderBackend::execute_tool_with` 直执行旁路关闭（负向哨兵 `a160_pi_tool_tasks.rs`）；生产 `ToolBackend` = `SessionToolBackend`（内置走 `AgentTool`，扩展接 `call_tool_resumed`）；faulted/orphaned 子任务按上下文错误合成 `pi.tool-result`（回放锚按调用 id）；槽 `done`+`entry`、名下嵌套槽删除、usage 记账与结果 entry 同一终态提交 |
| §8.5 工具轮 / maxTurns | 回合上限与结算 | ✅ | ✅ | ✅ | ✅ | 已落（A3：`tools` 相位就地跑工具、`run.turns` 落 `pi.live`、到 `maxTurns` 结算 `unanswered`/`turn_limit`） |
| §8.6 `pi.usage` | 用量入文档域 | ✅ | ✅ | ✅ | ✅ | 已落（D3 #152：每会话一份 `pi.usage`，`crates/Pi/Durable/src/usage_ledger.rs`；记账点 = 提交点（模型请求 / 工具结果 / 嵌套调用 / 摘要），`fork: initial` 从零起算、`history: rewindable` 支持 as-of 读；DataManager 只剩投影，`/v1/stats/*` 从文档读。摘要把 D2 的临时记账口收进 `usage_ledger`。与上游的偏离与回填政策见 decisions 2026-12-19） |
| §8.7 Compaction | 手动 / 阈值 / 溢出、modelOverrides | ✅ | ✅ | ✅ | ✅ | 已落（D2 #151：`harness::compaction` 纯半（四层取值 / `selectCut` / token 估算 / 摘要提示）+ `tasks::compaction` 的 `pi.compaction` 三相位任务；`compact(instructions?)` 手动、阈值阻塞 / 后台、溢出后重试一次；摘要放置走 D1 的 `admit`（忙则排队、切点过旧结算 `stale`）；`pi.live.compactions` / `compactionFailure`、摘要花费记 `pi.usage`（记账口在 D3 #152 收口）。判据 `tests/compaction.rs` 的 `d2_*` 与上游 `24-compaction` 改写） |
| §9 watch / ConversationView | 状态视图 | ⊘ | ⊘ | ✅ | ⊘ | **不采纳**（我们走 SSE 事件流），见 §3 |
| §9.4 task graph | 活任务的结构值 | ✅ | ✅ | ✅ | ✅ | 已落（#157：`tasks::graph` 纯投影 + `Scheduler::task_graph()`；`blocked` 按当前 Registry 重算）。Desk 只消费它，不另推一份 |
| §10 / §11 存储契约与后端 | SQLite + 一致性套件 | ✅ | ✅ | ➖ | ✅ | 已落；多后端不采纳 |
| Reset / Handoff（§6 + README） | 开新上下文、工具 handoff | ✅ | ✅ | ✅ | ✅ | 已落（A4 #137：`reset()` 命令 + `pi.inbox` 最小队列；`pi.generation` 在工具轮边界落地 reset、`control.handoff` 继续 run、`control.terminate` 结束；`context` 按 head 标记切新上下文。判据 `generation_reset.rs`。**生产 `turn.rs` 已走同一条 `pi.generation` 路径**（#158） |
| ExecutionEnv（§2.2 / §8.4） | 每会话执行环境 | ✅ | ✅ | ➖ | ➖ | **B5 #142** |
| group-commit（`docs/group-commit.md`） | 提交合批 | ⊘ | ⊘ | ⊘ | ⊘ | **D6 #155：暂缓（有数据）** —— 我们的往返是本地一次函数调用（`Storage::commit` 中位数 0.082 ms），线上真实节拍下写线只占 1.1-1.5%；注入 4 ms 才撞线（23-25 runs/s，与上游改前 26.8 一致）。决定 / 反悔点见 `docs/decisions.md` 2026-12-17，数字与跑法见 `docs/bench-commit.md` |

### 1.1 codemode（#161）分层真实状态

> **反转登记**：codemode 原在 §3「不采纳」，已由 #161 正式反转（VM 用官方
> `@earendil-works/djs` **0.3.1**，不 fork、不 vendor）。这里只写**当前真实状态**，不把
> 「未做」写成「已落」；旧结论保留在 §3 的决策史行，冲突两边都留。

**四层（与 §1 同口径）**

| 层 | 状态 | 证据 / 缺口（归票） |
|---|---|---|
| 库层（`pi.codemode.*` + Rust 适配层） | ✅ | 阶段 2 主链已合 main `1ca49df5`：`crates/Nous/Sessions/src/codemode/{docs,driver,host}.rs`、判据 `tests/c161_codemode_mainchain.rs`（10 条）。阶段 3 宿主侧已落（见下）；**durable 侧仍缺**：rewind/fork 存储层读值矩阵、TS 声明段渲染、`ToolDecl` 描述面、`pi.codemode.models.*` 生产注册 |
| 生产路径（真引擎 / `pi.tool` / `NestedCallHost`） | ✅ | 原子准入/交付（`ToolTx::commit_batch`）、终态/abort/进程恢复都在生产链上；判据 `c161_codemode_mainchain.rs` + `tasks_tool_tx.rs` + `frame_proc.rs` |
| HTTP+SSE | ⏳ | 尚无 codemode 专属投影；脚本输出与 nested 槽目前只有通用 `pi.live` 形状，脚本结果面与输出的 wire 口径未定（票面 §4.8，未排票） |
| kill-9 | ◐ | 票面 §10.2 的十个窗口：九项有判据（`c161_codemode_chaos.rs` 20 条，含 w3b/w7b/w8b/w9b/w9c），窗口 10 的 deadline-before-release 仍是 `#[ignore]`（归发布车道）；「分别杀 Node / 同时杀」在存储上与「杀 nous-app」同一件事（宿主现起现死，窗口 1/2 用只读库事实证明） |

**阶段进度（同一件事的另一把尺）**

| 阶段 | 状态 | 证据 / 余量 |
|---|---|---|
| 0 纵向原型 | ✅ | `prototype/codemode/`：顺序 / `Promise.all` / 跨进程 snapshot 恢复 / 拒绝后 deliveries 重放 + `budget.json`；`npm test` |
| 1 宿主与协议 | ✅ | `prototype/codemode/host/`：独立 Node 进程、`CODEMODE_PROTOCOL=1`、SHA-256+字节数快照闸、预算/审计/安全负向；`PROTOCOL.md` / `npm test` |
| 2 durable 主链 | ✅ | 已合 main `1ca49df5`（`Nous/Sessions/src/codemode/` + `c161_codemode_mainchain.rs` 10 条） |
| 3 上游完整功能面 | ◐ | 宿主侧十项全落并有判据（`prototype/codemode/host/`，`node run-tests.mjs` 15 组）；durable 侧缺项与「待阶段」原因见 `docs/codemode.md` §4 / §8.1 |
| 4 发布与恢复验收 | ◐ | 矩阵已落：`c161_codemode_chaos.rs`（§10.2，20 条 + 1 `#[ignore]`）、§10.1 差分（宿主 15 组 + `docs/codemode.md` §8.1 覆盖表）、旧版 djs 真实 snapshot fixture（`prototype/codemode/host/fixtures/`，`c161_w9b_*`）。**待阶段**：真实 faux/HTTP/SSE 证据、`// @options:` 并进 run 文档 deadline、TS 声明段 |

**判据口径**：阶段 0/1 的 ✅ 只证明「宿主 + djs 语义」可用，不等于生产可用；阶段 2 的分支
判据再多也不等于 ✅——未合 main、未过 `scripts/verify.sh` 之前一律按 ◐/⏳ 记。

## 2. 总验收判据

**任意时刻 `kill -9` 整个引擎进程 → 重启 → 所有非终态 Task 从最后 checkpoint 续跑，
submission 结算语义不变，replay-safe 工具不重复执行副作用（memo 幂等键）。**

fixspec ⑤ 起这条在真引擎上成立：启动 `Scheduler::open` 对账 running → pending，
睡着的任务由 Harness 宿主循环在唤醒点续跑（判据 `fixspec_e2e.rs`）。

这条过了，才算拿到 pi-durable 的时间轴。hooks 只是它露在外面的接口。

## 3. 不采纳（合法分歧，逐条带反悔点）

| 不采纳 | 上游的东西 | 理由 | 反悔点 |
|---|---|---|---|
| **状态视图取代事件流** | 1.5.0 删 `watchEvents`，改 `Conversation.watch()` + `ConversationView` | 客户端（桌面 / 手机）是事件驱动 + SSE 合帧，`wire.md` 整张表按事件钉住；改视图 = 三端重写 | 做「纯渲染客户端」（无本地状态）时再评 |
| **watch 那套语义** | `WatchHandle` / 变更折叠 / 超一万条根替换 | 事件流 + `chord::watch` 已够 | 长会话（>10k 条）渲染出问题时回来看 |
| **`codemode`（~~原「不采纳」~~） | `packages/codemode` + `durable/src/codemode` | **已移出本表，不是不采纳项**：**已反转（#161）**，VM 用官方 `@earendil-works/djs` 0.3.1，**排期非分歧**；当前真实状态见 §1.1 / `docs/codemode.md`。本行只留决策史（决定：#132 → 反转：#161） | 2026-12-26 |
| **`images` / `tool-search`** | `durable/src/{images,tool-search}` | 未使用（`deferred` 工具的声明语义在 B4，不含 tool_search 本体） | 支持图片输入 / 超大工具集时才评 |
| **`plans` / 多 provider SDK** | `packages/ai` 的 6 家 SDK | `pi-ai` 只留 4 方言 | 出现新方言时按 `AGENTS.md` 加 |
| **memory / jsonl / cloudflare 后端** | `storage/{memory,jsonl,indexeddb,sqlite/cloudflare}` | 单 SQLite 后端（#12） | 出现第二宿主形态时再评 |
| **deferred commit** | §4.1，`persistWithinMs = 1000` | **永久不做**（2026-11-17 拍板）：每次 partial 真提交，100ms 时间闸 + 单飞；代价是事务数 ~10/秒，语义不变 | 写盘成为实测瓶颈时回到上游 §4.1；数据见 `docs/bench-commit.md` |
| **上游 per-document `migrate` 链** | `LiveDoc.version` / `migrate` | 本库文档记录没有 per-document 版本号，也从没写过 v1/v2，迁移无对象 | 真需要时按 `docs/storage.md` 的迁移链走，不单开一套 |

## 4. 读上游的正确姿势

1. 先读 `CHANGELOG.md` 的 **`### Breaking Changes`**——上游自己承认的语义变更，最值钱。
2. 再读 **`### Fixed`**——每条都问「我们有没有同一个毛病」，结论写进 `docs/pitfalls-from-pi.md`。
3. `spec.md` 当**规范**读（现在是全面对齐，不再是问题清单）；实现侧的提货记录进 `SOURCES.md`，
   决定不做的东西进 `docs/not-ported.md`（判据由 `verify.sh` 第 4 段机器执行）。

## 5. 相关文档

- `docs/streaming.md` —— #14 提货的留档与提交节奏五件事（现行规则在 §2）
- `docs/projection.md` —— SSE 投影表（`#14` / `#22` 共用）
- `docs/dependency-graph.md` —— 依赖契约图人读版（机器版 `dependency-graph.toml`）
- `docs/codemode.md` —— Code Mode（#161）的依赖边界、djs 升级策略、合法语言差异台账、预算与快照限制
- `docs/not-ported.md` —— 决定不提货的上游文件台账
- `docs/alignment-matrix.md` —— §1 四层标记的逐格证据（spec → 代码 → 生产测试 → 客户端夹具，#160 H）
- `docs/chaos-matrix-160g.md` —— kill -9 全窗口矩阵（#160 G）
