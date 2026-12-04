# faux 场景（`#156` §6）

一套**确定性**的场景，让 NousDesk 用真进程 / 真 HTTP / 真 SSE 跑 agent 的 11 种状态，
而不是自己编一套语义。

```bash
NOUS_PROVIDER=faux NOUS_FAUX_SCENARIO=<name> NOUS_DB=/tmp/nous-demo.db nous-app
```

- 场景名不在目录里 → 进程**拒绝启动**（不静默跑空场景）。
- 场景只写一次库（幂等）：同一个 `NOUS_DB` 重启不会重复 seed。
- `NOUS_FAUX_SCENARIO` 只给验收；不设 = 零行为变化。

## 目录（票面第 6 节的 11 条 + `#168` 追加的 1 条）

| # | 名字 | 来源 | 能画什么 |
|---|---|---|---|
| 1 | `multi-message` | provider | 连发两条消息，两条 `message_end`（`entryId` 不同） |
| 2 | `afterrun` | 状态 | `pi.live.run.afterRun.tasks` + 活 `pi.afterRun` 任务；答已经落库、会话仍忙 |
| 3 | `retry-poll-limit` | 状态 | `generation.retry` / `deferred.pollAt` / `run.turns=5` / `runFailure.reason=turn_limit` |
| 4 | `park` | 状态 | 工具槽 `sleeping` / `waiting`；任务 `sleeping`（带 signal 键）与 `waiting`（`policy:any`） |
| 5 | `approval` | 状态 | 审批门：等着的键、已到未消费的键、过期值（不进快照）；工具槽 `sleeping` |
| 6 | `nested` | 状态 | 父工具 + 两个嵌套槽（`parentCallId` / `taskId` / `output` / `summary`） |
| 7 | `steer-followup` | 状态 | `pi.inbox` 的 steer / followUp 顺序、`run.inputs`、`submissions` 的 `requestId` |
| 8 | `reset-handoff` | 状态 | `context.startEntryId` 落在 `pi.reset`（handoff 正文在 entry 里），旧 entry 仍在 |
| 9 | `compaction` | 状态 | `live.compactions` / `compactionFailure` / `pi.compaction` entry 与 `firstKept` 边界 |
| 10 | `recovered` | 状态 | kill -9 之后**收尾的**现场：历史里只有一个 assistant 气泡，`generation` 已清（扩展那一半看 `pi.ext` 文档 / `/v1/extensions`，本场景不伪造扩展进程） |
| 11 | `slow-stream` | provider | 40 token/s 的长回答：多帧 `message_update`，客户端可自己验慢消费者 |
| — | `context-edit` | 状态 | `#168` 追加（不在 §6 编号里）：**空闲**会话 + 三段带 `model` 的历史（10 / 11 / 12），**起点没有任何排除**。客户端自己 POST `/v1/sessions/1/context/exclusions`（`exclude` / `restore`），看 `entry_appended`（`kind: pi.context-edit`，全量 `edits`）与重连 `snapshot` 的 `contextExcluded` / `contextExcludedBy` |

**诚实边界**：`状态` 场景给的是**形状**，不是引擎把状态跑过去的过程（park / 审批 / 压缩 /
steer / reset 的转移动本体在 `#133–#155`）。真崩溃中间态（半截正文 + 未收尾提交）由
`crates/Nous/Sessions/tests/turn_resume_orphans.rs` 在真重启上验，不在这里伪造。

## 收尾一句：场景里**不能**证明的那一半

`context-edit` 场景证明的是「SSE / 快照 / 能力门」这条客户端可见的链路。**「exclude 之后模型取材
真的变了」不在 faux 里证明** —— faux provider 不记录请求。那一半在内核的 `FakeBackend` 判据：
`crates/Pi/Durable/tests/context_edit_generation.rs`（`ctx168_` 前缀，读每次 provider 请求的
`messages` 全量）。两层各管一半，别拿场景的绿当成取证的绿。

## 判据

- `crates/Nous/Server/tests/faux_scenarios.rs`：逐条起真进程、读 SSE 首帧、按场景断言；
  `multi-message` / `slow-stream` 还断言帧序列；`context-edit` 还断言「一次 exclude 恰一帧
  `entry_appended`、重连快照灰态一致、restore 帧带原始 `messages`」（`#168`）；未知名字断言拒绝启动。
- `nous_server::scenarios::CATALOG` 的 11 条与票面编号一一对应；`covers: 0` 是后续票追加的场景
  （`context-edit`），单元测试显式列出它，不许悄悄多一条。
- 能力块（`/v1/capabilities.agent`）说明这些场景对应的功能是否已实现 —— 场景不改变能力声明。
