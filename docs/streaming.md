# 流式与提交节奏（#14 提货留档）

这份文件记 **`#14` 那轮从上游 `harness/generation.ts` / `live.ts` 提货时写下的规则与更正**。
它是留档，不是当前设计图：**当前 agent 的目标形态是上游 `packages/durable` 的完整重写**，
见总票 #132 与 `docs/spec-from-pi-durable.md`。下面任何一条与那组票冲突时，**以票为准**。

读法：

- §1 是当时「取哪三段、不取什么」的边界（现在 A3 #136 会把七相位任务补齐）。
- §2 的提交节奏五件事**仍是现行规则**（deferred 不做、每次状态转换自带提交）。
- §3 是当时三条要拍的结论，已全部拍完，留档备查。

---

## 1. 提货边界（#14 当时）

- 上游 `generation.ts`（1,197 行）**不是一个模块**：它是一个 `defineTask` 状态机，7 个
  checkpoint phase（`prepare` / `request` / `retry` / `poll` / `tools` / `finish` / `drain`），
  跑在 `scheduler.ts`（3,193 行）+ `task-graph.ts`（313）之上。当时只取三段（节流单飞 /
  abort 落库 / 分类），**不取 checkpoint 机器** —— 这条已被总票 #132 推翻：调度器（预留循环 /
  ownership / abort 级联 / 结构化并发）由 A2 #135 补齐，七相位 generation 由 A3 #136 补齐。
- 上游没有 `harness/abort.ts`：abort 是三处（`runtime.signal`、`generation.ts` 的 abort 钩子、
  `convertPartial`）。本库的 `harness/abort.rs` 是自写，只做 `convertPartial`。
- `MessageChange` 在 `pi@v1.5.1` 已被上游删除（`durable/CHANGELOG.md:76`，理由是「渲染器渲染
  状态，不是拿事件拼状态」）。`nous-wire` 的 8 个变体已提货冻结，但**投影逻辑没有上游源码可抄**，
  是自写，规则在 `docs/projection.md`。
- `live.ts` 取 `:139-236` + `:250-410` 的类型面与九个 draft 变更函数 + `checkpoint_when`；
  不取 `settleSchedulerOutcome`（入参是调度器的 `TaskOutcome`）。落点
  `pi-durable/src/harness/live.rs`。刻意不落：`LiveDoc.version` 的 migrate（本库文档记录没有
  per-document 版本号）、`defineDoc` 自动地址盖章（显式建文档，地址在 `generation::live_record`
  一处生成）、`RUN_TASK_KINDS` / `cutOffTooOften`（属调度层判定）。

### `pi-ai` 里两个「streaming json」，别删错

| | `json_parse::parse_streaming_json` | `utils::streaming_json::StreamingJsonParser` |
|---|---|---|
| 输入 | 一段前缀文本，每次整段重解 | 增量片段，一次读一遍 |
| 输出 | 当前快照 | 快照 **+ 这一段造成的 `JsonChange`** |
| 成本 | 每个前缀 O(n)，整条流 O(n²) | 整条流 O(n) |
| 谁在用 | `frames.rs` / provider mapper（要合法 JSON 的当前值） | `ToolCallArgumentsStream`、`harness/partial.rs`（要增量改了哪里） |

判据：任意前缀给出快照且不 panic；`changes` 依次 apply 到空值 == 同时刻 snapshot。

## 2. 提交节奏的五条事实（现行规则）

1. **deferred 不做 ⇒ 走 immediate + 时间闸。** 上游 partial 用 `PROGRESS_COMMIT`
   （deferred），本库 `#13` 的 `CommitPersistence::Deferred` 明确拒绝
   （`docs/decisions.md`「2026-11-17 · deferred 持久化：不做（永久）」）。每次 partial 都是
   一次真提交，节拍只由 100ms 时间闸与单飞决定。上游三个数：`partialIntervalMs = 100`、
   `outputIntervalMs = 100`（工具输出另按 `PROGRESS_BYTES_PER_SECOND = 100 KiB/s` 配速）、
   `persistWithinMs = 1_000`（deferred 的最长窗口，不是节拍）。**`pi.live` 没有「每 N 毫秒一个
   revision」这种节拍**——revision 只有两个来源：partial 闸与调用方自己的提交。
2. **尾帧必交是错的——上游故意丢最后一批增量。** `finally` 只做三件：`stopped = true`、
   取消定时器、等在飞，**不提交 pending**。
3. **partial 与终态的竞争**：`classify` 与在飞的 partial 提交要按同一节拍收敛，半截正文走
   `convertPartial` 落成 `stopReason: "aborted"` 的 assistant entry。
4. **idle / 交接 / 两个工具之间必须是完整 base**（`checkpoint_when` 是条真规则，上游注释写死
   「不要加 delta 计数上限」，工具输出基准在测它）。
5. **书签类变更：每次状态转换自带一次提交，不许攒。** 上游靠 deferred 的 1 秒窗口兜住低频
   变更；本库没有窗口。一个跑 60 秒的 `bash` 期间没有别的事件，攒就等于客户端 60 秒看不见
   这张卡片。判据见 `pi-durable/tests/harness_live.rs` 与 `harness_projection.rs`。

## 3. 三条要拍的（已全部拍完，留档）

1. **deferred：已拍：不做 deferred，见 `docs/decisions.md` 该条（只做 immediate，永久不做）。**
   代价是长回答的存储事务数从 ~1/秒变 ~10/秒（上游注释给的量级 5.7x 事务、2.9x 磁盘写），
   语义不变只是贵。数字见 `docs/bench-commit.md`。早期「我倾向 (b)」是拍板前措辞，别再当悬案读。
2. **`streaming-json.ts`：已定提货**，落点 `pi-ai/src/utils/streaming_json.rs`，只取四个导出
   `JsonPath` / `JsonChange` / `StreamingJsonParser` / `ToolCallArgumentsStream`。
   两条当时写错的更正：①「上游零命中」不对——真话是**有实现、无测试**（6 个 provider +
   faux 引用 `ToolCallArgumentsStream`，`StreamingJsonParser` 只被它内部用，没有任何测试文件）；
   ② `rpi-ai` 确实无等价物，提货是新东西不是重写旧的。自建判据三条：完整输入 snapshot ==
   `serde_json` 结果；`JsonChange` 依次应用 == 同时刻 snapshot；任意前缀不 panic、快照只增不减。
3. **投影表的 3 条 delta 变体用构造数据**：认，见 `docs/projection.md` 的判据格。

## 4. 当时不做（留档，多数已由 #132 的票接管）

7 个 checkpoint phase、`runtime.commit` / `runtime.hooks` 那层、`beforeRequest` / `afterRun`
钩子链、`startRun` / `handOver`（`createTask` 属调度器）、`settleSchedulerOutcome`。
这些**当时的理由**是「不搬调度器」；现在调度器在 A2 #135，钩子链在 C3 #146 / C4 #147。
EOF
