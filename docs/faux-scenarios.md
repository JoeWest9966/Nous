# faux 场景（`#156` §6）

一套**确定性**的场景，让 NousDesk 用真进程 / 真 HTTP / 真 SSE 跑 agent 的 11 种状态，
而不是自己编一套语义。

```bash
NOUS_PROVIDER=faux NOUS_FAUX_SCENARIO=<name> NOUS_DB=/tmp/nous-demo.db nous-app
```

- 场景名不在目录里 → 进程**拒绝启动**（不静默跑空场景）。
- 场景只写一次库（幂等）：同一个 `NOUS_DB` 重启不会重复 seed。
- `NOUS_FAUX_SCENARIO` 只给验收；不设 = 零行为变化。

## 目录（票面第 6 节的 11 条 + `#168` / `#180` 追加的 2 条）

| # | 名字 | 来源 | 证据 | 能画什么 |
|---|---|---|---|---|
| 1 | `multi-message` | provider | 真行为驱动 | 连发两条消息，两条 `message_end`（`entryId` 不同） |
| 2 | `afterrun` | 状态 | 静态状态布景 | `pi.live.run.afterRun.tasks` + 活 `pi.afterRun` 任务；答已经落库、会话仍忙 |
| 3 | `retry-poll-limit` | 状态 | 静态状态布景 | `generation.retry` / `deferred.pollAt` / `run.turns=5` / `runFailure.reason=turn_limit` |
| 4 | `park` | 状态 | 静态状态布景 | 工具槽 `sleeping` / `waiting`；任务 `sleeping`（带 signal 键）与 `waiting`（`policy:any`） |
| 5 | `approval` | 状态 | 静态状态布景 | 审批门：等着的键、已到未消费的键、过期值（不进快照）；工具槽 `sleeping` |
| 6 | `nested` | 状态 | 静态状态布景 | 父工具 + 两个嵌套槽（`parentCallId` / `taskId` / `output` / `summary`） |
| 7 | `steer-followup` | 状态 + provider | 布景 + 真行为驱动 | `pi.inbox` 的 steer / followUp 顺序、`run.inputs`、`submissions` 的 `requestId`；`POST /messages`（忙 → 排队）与 `POST /abort`（keep 留着 / 其余撤）**真跑** |
| 8 | `reset-handoff` | 状态 | 静态状态布景 | `context.startEntryId` 落在 `pi.reset`（handoff 正文在 entry 里），旧 entry 仍在 |
| 9 | `compaction` | 状态 | 静态状态布景 | `live.compactions` / `compactionFailure` / `pi.compaction` entry 与 `firstKept` 边界 |
| 10 | `recovered` | 状态 | 静态状态布景 | kill -9 之后**收尾的**现场：历史里只有一个 assistant 气泡，`generation` 已清（扩展那一半看 `pi.ext` 文档 / `/v1/extensions`，本场景不伪造扩展进程） |
| 11 | `slow-stream` | provider | 真行为驱动 | 40 token/s 的长回答：多帧 `message_update`，客户端可自己验慢消费者 |
| 0 | `context-edit` | 状态 | 静态状态布景 | `#168` 追加（不在 §6 编号里，`covers: 0`）：**空闲**会话 + 三段带 `model` 的历史（10 / 11 / 12），**起点没有任何排除**。客户端自己 POST `/v1/sessions/1/context/exclusions`（`exclude` / `restore`），看 `entry_appended`（`kind: pi.context-edit`，全量 `edits`）与重连 `snapshot` 的 `contextExcluded` / `contextExcludedBy` |
| 12 | `multi-db` | 状态 + provider | 布景 + 真行为驱动 | `#180` 追加（不在 §6 编号里，`covers: 12`）：**启动就有两库**（`default` / `work`，场景自己声明，不需要先建库、不需要重启）。每库各有自己的一条会话（id 1 / 2，名字 = 库 id）+ 两条 entry + 一份 `pi.live` 基线，所以 `GET /v1/databases/<db>/sessions`、`…/entries`、`…/events` 三个面逐库不同。faux provider 在这条场景下连答两次（与 `multi-message` 同脚本），脚本 `check-desk.sh` 用它收 SSE 多帧 |

**证据那一列怎么读（`#160` F5）**：只有「真行为驱动」能当**功能本体 / 恢复语义通过**的证据；
「静态状态布景」只证明「客户端要画的那个形状存在」，转移动本身由 #133–#155 各自的判据与
`scripts/verify.sh` 的 kill -9 矩阵负责。这一列与 `nous_server::scenarios::CATALOG` 的
`Evidence` 逐字对照，有判据守着（`every_scenario_labels_its_evidence_and_the_doc_agrees`）。

## 场景 7 的 inbox 由真准入写（`#160` F2 / F3）

`pi.inbox` 的项**不是**手写的目标状态：种子先放「会话正在跑」的布景（`pi.live.run` 与一条活
`pi.generation`），然后走 `harness::submissions::admit` —— 与 `POST /messages` 同一条生产准入
路径 —— 写两条排队输入：

- 一条 `{"mode":"steer","onAbort":"keep"}`（abort 时留着）；
- 一条 `{"mode":"followUp"}`（默认 `withdraw`，abort 时撤回）。

客户端据此能跑的两条真链路（`crates/Nous/Server/tests/faux_scenarios.rs` 里都有）：

1. `POST /v1/sessions/1/messages`（`whenBusy: "queue"`，忙时）→ 202 `queued`，新项进
   `pi.inbox.items[]` **队尾**；
2. `POST /v1/sessions/1/abort` → job：`onAbort:"keep"` 的那条还留在 `items[]` 里，另外两条的
   submission 结算成 `unanswered` / `reason:"aborted"`。

**队列顺序的唯一真相是 `pi.inbox.items[]` 的数组顺序**（`wire.md` 首帧那一节）：`submissions[]`
按 id 升序只是稳定顺序，客户端按 `id` 关联，不从它的下标推「下一条会答谁」。`pi.inbox` 没有
增量帧 —— 队列变了就重连拿一份新 `snapshot`（替换基线）再画。

## 首帧与 SSE 帧的夹具（`#160` F4）

`fixtures/desk-79/` 里是**真进程产出的**首帧（每个场景一份 `*.first-frame.json`）与
provider/驱动场景的帧序列（`*.frames.jsonl`）。生成器是
`scripts/capture-desk-frames.sh`（起真进程、真 HTTP、真 SSE，跑完 kill 掉），判据在
`crates/Nous/Server/tests/desk_frames.rs`：既校验夹具本身的形状，也真起进程比对**键集**——
夹具与引擎漂了就是红。Desk 侧只读这些 JSON 与 `wire.md`，不需要读 Rust 类型。

## 收尾一句：场景里**不能**证明的那一半

`context-edit` 场景证明的是「SSE / 快照 / 能力门」这条客户端可见的链路。**「exclude 之后模型取材
真的变了」不在 faux 里证明** —— faux provider 不记录请求。那一半在内核的 `FakeBackend` 判据：
`crates/Pi/Durable/tests/context_edit_generation.rs`（`ctx168_` 前缀，读每次 provider 请求的
`messages` 全量）。两层各管一半，别拿场景的绿当成取证的绿。

## 判据

- `crates/Nous/Server/tests/faux_scenarios.rs`：逐条起真进程、读 SSE 首帧、按场景断言；
  `multi-message` / `slow-stream` 还断言帧序列；`steer-followup` 断言准入 / abort 的真链路；
  `context-edit` 还断言「一次 exclude 恰一帧
  `entry_appended`、重连快照灰态一致、restore 帧带原始 `messages`」（`#168`）；未知名字断言拒绝启动。
- `nous_server::scenarios::CATALOG` 的 11 条与票面编号一一对应，`Evidence` 与本文表一致
  （单元测试）；`covers: 0` 是后续票追加的场景
  （`context-edit`），单元测试显式列出它，不许悄悄多一条。
- 能力块（`/v1/capabilities.agent`）说明这些场景对应的功能是否已实现 —— 场景不改变能力声明。
