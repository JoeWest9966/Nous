# SSE 投影表（`#14` / `#22` 共用）

这份文件是 **`CommitPublication` → `nous_wire::RemoteEvent` 的唯一规则表**：一条提交能产出哪些帧、
每格什么时候是 0 帧、delta 怎么拼。`pi-durable/src/harness/project.rs` 与
`nous-sessions/src/{hub,project}.rs` 逐格对齐这里；`SOURCES.md` 把 `project.rs` 标为「自写」，
因为上游 1.5.0 已删事件流（`watchEvents` / `MessageChange`），没有可提货的源文件。

铁律：**补丁流不是可独立应用的快照**。慢客户端收到 `Lagged` 必须重连拿 `snapshot`，
不替它重放缓冲（补一段旧帧只会拼出错位的气泡）。

## 0 帧信封（`#156`）

每一格投影出来的 `RemoteEvent` 在扇形分发时被包进 `nous_wire::Frame`：

| 信封字段 | 值 | 说明 |
|---|---|---|
| `sessionId` | `project::session_of(change)` | 判不出会话的改动本来就 0 帧 |
| `seq` | `CommitPublication.seq` | 同一批改动里的**每一帧**同 `seq` |
| `seqFrom` | 合帧跨提交时的第一条 | 只由 `coalesce` 写；单提交帧不出现 |

推论：`docs/projection.md` 的「0 帧」格子意味着 `seq` 会跳号。**跳号不是丢帧**，客户端不许
假设 `seq + 1`（`wire.md` 的 SSE 一节）。慢消费者的唯一信号是**连接被关**：`forward` 收到
`Lagged` 立即返回（`hub.rs` 模块纪律），不 `continue`、不重放。

---


**输入**是 `CommitPublication`（`crates/pi-durable/src/session/publish.rs`，形状逐字段照抄上游
`types.ts:936-982`）：

```rust
CommitPublication { seq: Seq, changes: Vec<CommitChange> }
CommitChange::{ Conversation{..}, Entry{..}, Task{..}, Submission{..}, Document(DocumentCommitChange) }
DocumentCommitChange::{ Change{record, conversation_id, version, value, ops}, Retire{record, conversation_id}, Copy{record, conversation_id, source} }
```

**输出**是 `Vec<nous_wire::MessageChange>`（8 个变体，`#8` 已冻结）。

## 1 每一格产出什么（含「不产出」）

| `CommitChange` 格 | 产出 | 为什么 |
|---|---|---|
| `Document::Change`，`record.kind == "pi.live"`，`ops` 触及 `generation.message` | **0..N**，按 §2 逐条 op 生成 | **唯一**产出 `MessageChange` 的格子 |
| `Document::Change`，`pi.live`，`ops` 只触及 `run` / `tools` / `nestedTools` / `compactions` / `retry` / `deferred` | **0** | 工具卡片、重试提示走各自的 SSE 事件（`tool_execution_*`、`auto_retry_*`），不是 `message_update.changes[]` |
| `Document::Change`，其它 `record.kind`（`pi.transcript` / `pi.agent` / `pi.usage` / `pi.inbox` …） | **0** | 没有消息语义 |
| `Document::Retire` | **0** | 退役后客户端只能读到「没有值了」；`wire.md` 没有「文档退役」帧，硬发一条 `message` 会让气泡凭空清空 |
| `Document::Copy` | **0** | 复制产生一条新 base，客户端首次拿到的就是值，不回放 ops（`#13` 12d 已定：复制结果是一条 base） |
| `Entry`（任何 `kind`） | **0** | entry 是「定稿」。`message_end` / `entry_appended` 是 `#22` 从 entry 变化生成的**另一类帧**，不在 `changes[]` 里 |
| `Conversation`（含 `unread` 计数、`parent`、`owner`） | **0** | `wire.md` 没有会话元数据帧；未读数是 `/v1/sessions` 快照字段 |
| `Task` / `Submission` | **0** | 任务与提交不是消息。`submission` 帧由 `#22` 从 `Submission` 变化生成，形状也不同 |

**这一节的意义**：`#22` 不能假设「每条 commit 都有 `message_update`」。绝大多数 commit **不发消息帧**，
只有 `pi.live.generation.message` 那一路发。

`Entry` 那一格的具体落点（`nous-sessions/src/project.rs::entry_events`）：`pi.user` → `message_start`
+ `entry_appended`，`pi.assistant` → `message_end`，**其余 kind（含 `pi.context-edit`）→ 单条
`entry_appended`**，载荷是库里的原始 record。所以上下文排除不新增事件族，也不需要改这张表。

反过来，`#22` 也不能根据 `changes.is_empty()` 判断
「安静」—— `Entry` 变化照样要发 `message_end` / `entry_appended`。

## 2 op → `MessageChange`（实现在 `crates/pi-durable/src/harness/project.rs`）

`ops` 是**这次提交**的那批 `pi_chord::delta::Op`，`value` 是**批后**的完整文档值。表里的路径
都省略了 `generation.message` 前缀（`P = ["generation","message"]`）。

| op（`Op` 变体 + 路径） | 产出 | 规则/理由 |
|---|---|---|
| `Append`，`[P, "content", i, "text"]` | `TextDelta { content_index: i, delta }` | 节流提交的主力：`PartialChanges::take` 的 `AssignPlan::Append` 就落在这一条 |
| `Append`，`[P, "content", i, "thinking"]` | `ThinkingDelta { content_index: i, delta }` | 思考不是正文，客户端不要塞气泡（`wire.md:112`） |
| `Append`，`[P, "content", i, "arguments", …]` | `ToolcallDelta { content_index: i, path: "arguments.…", delta }` | 增量**只**来自 `StreamingJsonParser`（`harness/partial.rs::apply_change` 落到 `arguments` 上的 `a`）。**不许自己切字符串**：切出来的每一帧都合法，拼起来不是合法 JSON |
| `Set`，`[P, "content", i]`，`i == 本批第一个可能创建块的下标`（**新块**） | `TextStart` / `ThinkingStart` / `ToolcallStart`（按 `block.type`），`block` 取**该 op 的值** | `*_start` 带全文，**跳过它等于把第一段吞掉** |
| `Set`，`[P, "content", i]`，`i` 更靠后（**已有块**） | `Block { i, 该 op 的 block }` | 整块替换，取 op 自己的值 —— 后面同一批的追加还能接上 |
| `Splice`，`[P, "content"]`，`delete == 0` | 每个插入的块一条 `Block { start + k, items[k] }`，`content_index` 用**应用这条 op 时**的下标 | 真实流里「新块出现」就是这条形状（`assign_json` 的 `splice`）。整块替换对客户端永远成立 |
| `Set` 落在块**内部**（`content[i].text` / `content[i].arguments.x`）、`Append` 落在块内部但字段认不出、`Splice` 在块内部 | `Block { i, **批后**块 }`，然后**停下** | 表达不了单字段更新；整块永远对。停下见下面第 ① 条 |
| `Set` / `Remove` 落在 `[P]` 之上（`["generation"]`、`[P]` 本身）、或 `Replace(v)` | `Message { message: 批后的消息 }`，然后**停下** | 整条替换，「以 `message` 为准」 |
| `Remove` 落在 `[P]` 之上、或 `Set(…, null)` | **0 帧**，然后停下 | `wire.md` 没有「消息消失」帧；硬发一条空 `message` 会让气泡凭空清空。终态靠 `message_end` 收场 |
| `Set`，`[P, "content", i]`，`i > 下标`（中间缺块） | `Message`，然后停下 | 客户端没有 `下标..i` 这些块，只给它一个会静默丢字 |
| `Remove` / `Move` / `Truncate` 在块或 `["content"]` 上（删块、置换、截断整段） | `Message`，然后停下 | `MessageChange` 里没有「删掉第 i 个」 |
| 路径在 `generation.message` **之外**（`run.*` / `tools.*` / `compactions.*` / `generation.attempt`） | 0 | 见 §1 第二行 |
| `AssignPlan::Keep`（上游「arguments 由 changes 写，不整块重写」） | 0 | 它的效果已经体现在同一批的 `Append` 上 |

**三条配套规则**（都在代码注释里，别只写在这儿）：

① **`Message` / `Block(批后)` 之后要停下。** 这些帧带的是**批后**的值，同一批里后面的 op 已经
算在它里面；再发那些增量，客户端会把同一段文本追加两次。停下是"不重复"的唯一做法 ——
`Set(content[i])` 与 `Splice(content)` 那两行取的是 **op 自己的值**，所以它们可以继续（后面接
`TextDelta` 正好接上，这正是用户点名的那条判据）。

② **"新块"的下标从哪来。** 只有顶层 `Set([P,"content",i])` 与 `Splice([P,"content"], start…)`
**可能创建**块；落在块内部的 op 说明块一定已经存在。长度取「批后长度」与「所有创建候选下标」
里的最小值，然后按 op 顺序推进。用**批后的长度**当"应用时的长度"会漏掉新块那一帧，客户端就拿到
一个它还没创建的块号 —— 然后静默丢字。

③ **一处诚实的含糊。** 某个实现若用顶层 `s` 重写一个**已存在**的块，这里会读成新块，发
`*_start`。两种帧都带全文，客户端重置累加器后接着收增量仍然正确；更精确的推断做不到 ——
op 里没有 base 长度。

**一条铁律**（写进代码注释，别只写在文档里）：**`Set` 永远不编码成 `*_delta`。**
`toolcall_delta` 的语义是「追加文本」，用 `set` 去表达「设值」会让客户端拼出坏 JSON，
而且不会报错 —— 就是那种「谁都查不出来」的降级。`set` 一律落 `Block` / `Message`。

## 3 判据：5 条真数据 + 3 条构造 + 2 条（`tests/harness_projection.rs`，10 条）

fixture 机器查证（`python3` + `sqlite3.connect('file:…?mode=ro', uri=True)`）：

- `document_revisions` **969 行，全部 `kind = 'base'`，`0` 条 delta** —— 真库里没有一个 delta op 可读。
- `entries.record.model[0].content` 的块类型：`text` 88、`thinking` 76、`toolCall` 36。

| 判据 | 证据档 | 钉住什么 |
|---|---|---|
| `the_three_start_variants_come_from_the_real_blocks_of_fixture_messages` | **真数据**（遍历全部 assistant 消息） | 三种 `*_start` 按真块类型选，一帧不少；顺带证明三种块在 fixture 里都真出现过 |
| `an_existing_block_is_replaced_whole_when_one_of_its_fields_is_set` | **真数据** | 块内 `s` → 整块 `Block`（真形状是 provider 换掉整段文本） |
| `a_root_replace_yields_one_message_frame_with_the_real_message` | **真数据** | `r` → 一条 `Message`，且 `r` 之后的 op 不再发 |
| `a_real_text_append_becomes_one_text_delta` | **真数据** | 真中文文本按字符边界追加 → 一条 `TextDelta` |
| `a_terminal_commit_that_removes_the_generation_produces_no_frames` | **真数据** | 终态删 `generation` → 0 帧 |
| `_constructed_a_thinking_append_becomes_one_thinking_delta` | 构造 | `thinking` 字段的追加 |
| `_constructed_toolcall_deltas_are_the_parser_increments_not_sliced_text` | 构造（走 `PartialChanges` + `Draft` 真路径） | 增量**逐条等于** `StreamingJsonParser` 的 `Append`；把这些帧按客户端规则应用回去正好是最终参数 |
| `_constructed_a_splice_and_a_growing_text_in_one_batch_keep_the_apply_time_index` | 构造（op 手写，但先重放证明这批合法） | **应用时下标**：`[Block(i), TextDelta(i)]`，顺序与下标都不许错 |
| `a_live_change_that_misses_the_message_produces_no_frames` | 负向 | 触及 `run` / `tools` / `attempt` 的提交 → 0 帧（不能"反正有 changes 就发一帧"） |
| `the_dispatch_table_yields_no_frames_outside_a_live_document_change` | 分派表 | `Retire` / `Copy` / 非 `pi.live` → 0 帧；同一份 ops 在 `pi.live` 上会发（反证上面不是空转） |

**四条实测可红的变异**（跑过，改回去才提交）：① `Splice` 不认 → 下标那条红；② `toolcall_delta`
自己切字符串（取首字符）→ 增量那条红；③ 长度用**批后**值 → `*_start` 那条红；④ "只要这一批有
op 就发一帧" → 0 帧负向红。

---

## 4 基线变了但没有事件 → 补一帧 `snapshot`（#170 / #84）

`pi.live` 的改动除了 §2 的 `message_update` 与工具帧，还有一条**观察者级**的规则：
**这次提交改变了客户端必须看见、却没有专属事件族的基线**时，
`nous-sessions/src/observer.rs` 在这份 publication 自己的帧之后、**同一条 SSE 连接上**补推
一帧 `snapshot`（切点 = 那次提交）。同一次提交指向同一条会话只补一帧。

四种触发（`publish_baseline_snapshots` 的 `needs_baseline`）：

| 触发 | 判定 | 为什么需要 |
|---|---|---|
| run 离场 | `run_left`：`d ["run"]` / `s ["run"] null` / 整根换掉后没有 `run` | 「这一轮跑完了」的轮内终态信号（#170） |
| run 写入 / 改写 | `run_written`：批后 `run` 非空，且 ops 整键写 `run`（或 `DocumentCreate` 的空 ops） | 开轮 / `afterRun` / `inputs` / `yield` —— 订阅快照是发送**之前**算的，客户端整轮都看不到「停止范围」 |
| task 状态转换 | `CommitChange::Task` 的每一次提交 | `abortRequested` 与 pending / running 只存在于快照 `tasks[]`；`task_failed` 只覆盖失败终态 |
| `pi.inbox` 变化 | 文档 kind == `pi.inbox` 的 Change / Retire | 排队输入的 `onAbort: keep / withdraw` 没有事件族 |

- run 还在、只动 `generation` 的提交不补：流式热路径每 16ms 一发，消息增量有自己的帧。
- `run` 的子路径（`run.inputs` 一类）**单看**不算；整键 `s ["run"]` 才算（`afterRun` /
  `yield` 走整键写）。
- 判据：`pi-durable` 的 `run_left` / `run_written` 真值表（`tests/harness_projection.rs`）+
  观察者帧序（`nous-sessions/tests/run_exit_snapshot.rs`）+
  端到端真 SSE 流（`nous-server/tests/turn_real_provider.rs`）。
