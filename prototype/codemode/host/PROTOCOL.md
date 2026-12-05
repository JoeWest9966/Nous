# Code Mode JS 宿主帧协议（阶段 1 定型，#161 阶段 3 扩功能面）

宿主是独立 Node 进程（`host.mjs`），进/出走 **stdio 上一对管道**：
**4 字节大端长度前缀 + JSON payload**（与仓内扩展帧 `crates/Library/ExtendSDK/src/frame.rs`
同形状、不同协议族）。单帧上限 **1MB，双向各算各的**；声明超限时宿主**在读入
payload 之前**就退出（退出码 1）。管道断开即进程死亡，无心跳。

- 引擎：官方 npm 包 `@earendil-works/djs` **精确锁 0.3.1**（不 fork / 不 vendor）。
- 驱动方是阶段 2 的 Rust durable adapter（判据里由 `tests/driver.mjs` 扮演）；
  **宿主不执行任何工具**——async 工具函数只是注册进沙箱的名字占位，
  host-driven run 永不调用它们（djs 契约），被调用即触发 `host_boundary_violation`
  负向哨兵并作废宿主。工具结果只能从 `settle` 帧进来。
- 每帧一个 `begin`/`loadSnapshot` 建一个**独立 djs Sandbox**（§3.2：不靠
  globalThis 共享会话状态）。

## 1. 帧封套

每个帧（双向）都是 JSON 对象：

```jsonc
{
  "v": 1,          // 协议版本（CODEMODE_PROTOCOL，当前 1）
  "type": "...",   // 帧类型（下表）
  "req": "...",    // 请求标识：驱动方给，宿主原样回显，用于配对
  "run": "...",    // run 标识（durable 身份）：驱动方给，宿主原样回显
  ...              // type 自己的载荷
}
```

**未知字段透传**（照 #159① 的扩展帧规矩）：请求帧里不属于已知 schema 的键，
宿主**原样合并回对应的响应帧**。已知键集合见 `host.mjs` 的 `KNOWN_KEYS`。
宿主不做 `deny_unknown_fields`——引擎每加一个字段，这里不许跟着断。

**协议版本**：任何帧的 `v` ≠ 1，宿主回 `error` 帧（`code:"version_mismatch"`，
带 `hostV`/`peerV`）后**退出码 78**（拒绝启动语义，EX_CONFIG 同族）。

## 2. 帧类型

| 方向 | type | 载荷 | 回应 |
|---|---|---|---|
| →宿主 | `hello` | （握手，可带任意透传字段） | `ready`：`hostV`、`djs`（包版本）、`node`、`maxFrameBytes`、`defaultBudgets`、`defaultMaxOutputTokens`、`maxStoreValueChars`、`maxStoreTotalChars`、`outputDir`、`tools`（阶段 1 默认面）、`features`（阶段 3 功能面名字数组） |
| →宿主 | `begin` | `code`、`params`?、`deliveries`?（拒绝快照后的重放）、`startedAt`?、`seed`?、`filename`?、`budgets`?、`tools`?、`namespaces`?、`store`?、`storeWrites`?、`capabilities`?、`models`?、`output`?、`outputDir`? | `state` 或 `error` |
| →宿主 | `settle` | `callId`（数字）、`ok`、`value`、`properties`?、`now`?、`toolError`? | `ack`（`settled:true/false`；对未知/重复 id 是 no-op 但审计留痕） |
| →宿主 | `advance` | — | `state` 或 `error` |
| →宿主 | `snapshot` | — | `snapshotData` |
| →宿主 | `loadSnapshot` | `payloadB64`、`sha256`、`bytes`、`code`?（原脚本，重读 options）、`output`?（恢复输出缓冲）、`store`?、`storeWrites`?、`startedAt`?、`seed`?（**原**确定性参数）、`tools`?/`namespaces`?/`capabilities`?/`models`?（**原**面）、`outputDir`?、`budgets`? | `state` 或 `error` |
| →宿主 | `abort` | — | `ack`（`aborted:true`） |
| →宿主 | `end` | — | `bye`，宿主退出 0 |
| ←宿主 | `state` | `state`、`calls`（durable 视图，见 §6）、`fuelUsed`、`heapBytes`、`output`（条目数组）、`outputBytes`、`options`（`{maxOutputTokens,timeoutMs}`）、`deadline`（给驱动方持久化）、`storeWrites`（`{set,delete}`；threw 时为空）；done：`value`/`exited`/`dropped`；threw：`error`/`dropped`；`budget`?（预算违规码）；终止时 `result`（排版后的 content 数组）与 `details`（`{calls, fullOutputPath?}`） | |
| ←宿主 | `snapshotData` | `payloadB64`、`bytes`、`sha256`（宿主算）、`deliveries`（`takeDeliveries()`）、`openCalls`（durable 视图）、`fuelUsed`、`output`/`outputBytes`、`storeWrites`、`options`、`deadline` | |
| ←宿主 | `error` | `code`、`message`、`fatal`、`djsKind`?（djs 错误 kind） | |

错误码（`error.code`）：

- `version_mismatch`、`unknown_type`、`bad_request`、`unknown_run`、`run_exists`
- `bad_options`（`// @options:` 解析错误 / 空脚本 / options 不在首行 —— 与上游
  `CodemodeSourceError` 同一批文案，见 §4）
- `snapshot_integrity`（sha256/字节数不符——**先于 djs 拒**，阶段 0 发现 djs 自身无校验和）
- `snapshot_rejected`（djs 拒载，`djsKind` 阶段 0 实测为 `misuse`；非宿主死亡，驱动方走 begin+deliveries 重放）
- `budget_fuel` / `budget_heap` / `budget_deadline` / `budget_output` / `budget_snapshot` / `budget_deliveries`
- `result_oversized`（结果值超 1MB 帧上限；token/输出预算会先拦）
- `engine_threw` / `engine_syntax` / `engine_trap` / …（`engine_<djs kind>`）
- `host_boundary_violation`（负向哨兵：async 工具函数被调用）
- `host_error` / `engine_error`（兜底）

## 3. run 生命周期（对票 §6 的映射）

```
驱动方                                宿主
  │ begin(code, params, 面, store) ──→ parse options → Sandbox.create → run = sb.begin
  │ ←──── state(idle, calls=[…])      ← 首个 idle 点（期间模型调用被本地闸门拒的当场结算）
  │        ↑ 此后新工具不执行，只登记 open call
  │ settle(callId, outcome) ─────────→ run.settle（run.calls 是活视图：先拷贝再 settle）
  │ advance ─────────────────────────→ await run.advance() ← 交付结果、跑到下个 idle/done
  │ ←──── state(idle|done|threw, …)
  │ snapshot ────────────────────────→ run.snapshot() + takeDeliveries()
  │ ←──── snapshotData(payload+sha256+deliveries+output+storeWrites)
  │ （跨进程/重启后）
  │ loadSnapshot(payload+sha256+code+output+store+storeWrites) → 完整性闸 → fresh Sandbox.loadSnapshot
  │ ←──── state(idle, 同一 open call ids/参数, fuelUsed 累计)
  │ （快照被拒时）
  │ begin(code, {deliveries, output, store, storeWrites}) ─→ 重放：text/image/console 是无副作用桩，
  │                                                   async 工具零执行；`output` 回灌已持久化缓冲
```

关键边界（做死）：

1. **宿主不直接执行工具**：`begin`/`advance` 期间 async host function 从不被调；
   工具调用只以 `calls[]` 登记，等 `settle` 帧。
   **`exit()` 是正常提前结束**：sync 宿主函数抛 djs `RunExit`，run 以
   `done + exited:true` 收尾（脚本不可捕获），未 await 的 open call 进 `dropped`；
   驱动方按 ownership 收掉/取消它们，不把它当成 threw。store 写入在 done 时保留。
2. **text/image/console 只积累缓冲**：随 `snapshotData` 帧交驱动方持久化（§6.2 的
   「缓冲 output 随提交窗口走」）；宿主自己不落任何业务副作用（审计与结果临时文件除外）。
3. **store 也只缓冲**：脚本 `store()`/`load()` 改的是宿主内存里的会话快照，
   写入攒成 `{set,delete}` 随 `state`/`snapshotData` 交驱动方；**成功终态（含 exit）
   才由 durable 在结果同一批提交**，`threw` 的 state 帧 `storeWrites` 为空。
   重放期间 store 照常写缓冲（阶段 2a 的重放路径不带回已缓存写入，重跑是唯一真相；
   确定性保证逐字相同），output/console 才是桩。
4. **durable call id 是 djs 的 VM call id**（注意：sync host 调用如 `text` 也占号，
   连续 async 调用的 id 不保证是 n+1；跨 snapshot/load/replay 稳定才是要义）。

## 4. `// @options:` 首行（阶段 3）

`source.mjs` 逐条对齐上游 `parseCodemodeSource`：

- 只认首行（允许前导空白/CRLF）；options 行出现在后面是 `bad_options`，**不许静默忽略**。
- 字段只有 `max_output_tokens`（非负安全整数）与 `timeout_ms`
  （1 … 2147483647 的整数）；未知字段、坏 JSON、非对象、空 options、只有 options
  没有代码、空脚本，全部 `bad_options`，文案与上游一致。
- `max_output_tokens` → 结果排版预算（默认 10000，§8）；`timeout_ms` →
  本次调用的 deadline（与 `budgets.deadlineMs` 取较小者，死循环在 timeout 处被打断），
  并在 `state` 帧报 `options` 与 `deadline`（`startedAt + timeout_ms`）给驱动方持久化。
  **持久化 deadline 的判定归 durable**（票 §7.5：重启不能让超时无限延长）；宿主只
  执行「这次调用拿到的剩余预算」。

## 5. 脚本面：`text` / `image` / `console` / `exit` / `store` / `load`

- `text(value)`：字符串原样，其他值紧凑 JSON；进输出缓冲（`{type:"text",text}`）。
- `image(urlOrBlock)`：只收 base64 `data:` URI / `{image_url}` / image block；**远程 URL
  拒绝**；数据按字节签名认 PNG/JPEG/GIF/WebP（声明类型不算数）；进缓冲
  （`{type:"image",data,mimeType}`）。**没有图片能力时**（`capabilities.image:false`）
  抛带 `code:"unsupported_capability"` 的 TypeError——结构化「不支持」，绝不伪造。
- `console.{log,info,warn,error,debug}(...)`：参数按「字符串原样 / Error 为
  `Name: message` / 其余 JSON」格式化，进缓冲（`{type:"text",text,console:true}`）。
- `exit(value)`：djs `RunExit`（§3.1）。
- `store(key, value)` / `load(key)`：见 `store.mjs`。值必须是 JSON；单值 256K 字符、
  总量 1MiB（**字符**数，与上游一致）；`store(key, undefined)` 删除；超限是脚本可捕获
  的 RangeError。fork-asOf 的起点是帧里的 `store` 快照，重放拿到同一份。

## 6. 工具面、调用视图与工具发现（阶段 3）

`tools` 帧字段两种形状：

```jsonc
["tools.read", "tools.echo"]                                   // 阶段 1/2 形状
[{ "name": "read",            // 也接受 "tools.read"
   "description": "Read a file",
   "structured": true,        // 声明了 structuredOutputSchema（§9）
   "deferred": false,         // 不在声明段列出（仍可搜索/可调）
   "hidden": false,           // 本扩展内部工具：不进 tools/ALL_TOOLS/搜索
   "namespace": "fs" }]
```

`namespaces`：`[{name, description?, instructions?}]`（同名先到先得；被工具引用但没声明
的 namespace 自动补一个空壳）。

脚本侧：`tools.<jsName>`（非法标识符字符换成 `_`），原名不是标识符时用 djs `aliases`
补 `tools["原名"]`；`ALL_TOOLS` 是宿主数据（`values`，深冻结的 `{name,description}` 列表）。
`searchTools(query, {limit, namespace?})`（BM25，`search.mjs`）、`describeTool(name)`、
`describeNamespace(name)` 都是同步宿主函数，答案**只来自本次 run 的工具面**（重放/恢复
看到同一份，不需要网络）。hidden 对脚本完全不可见；deferred 可搜索、可调用，只是不在
「声明段该列出的集合」里（`declaredTools()`；TypeScript declarations 的 token 预算渲染
是阶段 4 的差分项）。

`calls[]`（`state` / `snapshotData.openCalls`）是**durable 视图**，驱动方照它建 nested
任务：

```jsonc
{ "id": 3, "fn": "tools.read", "name": "read", "target": "tool",
  "args": [{...}], "structured": true, "deferred": false }
```

`fn` 是 **`tools.<原名>`**（不是 jsName——nested 任务名是原名），驱动方 `split_tool_call`
照旧。`structured` 决定 §9 的 outcome 语义。`models.classify` / `generateImages` 是内部
工具（§7），以 `fn: "tools.pi.codemode.models.classify"` 出现。

## 7. `models.*`（阶段 3）

- catalog：`models.getModelsOfType` / `getAvailableOfType` / `getModelOfType` 是宿主
  global，答案来自 `begin`/`loadSnapshot` 帧的 `models` 快照
  （`{chat:[...], image:[...], classifier:[...], available?:{...}}`）；`headers` 永不出给
  脚本，`available` 只列配置了 auth 的模型。
- `models.classify(model, context)` / `models.generateImages(model, context)` 是**付费
  副作用**，呈现为内部工具 `pi.codemode.models.classify` / `…generateImages`
  （`callers:["tools"]`，对脚本隐藏），`args = [{ model: {provider,id}, context }]`
  —— 脚本伪造的 headers/baseUrl 不外传。
- **宿主侧闸门**在起 nested 任务之前：没有 catalog、能力被 `capabilities.models` 关掉、
  模型不在对应类型里 / 没 auth、context 形状不对，都在宿主当场结算成真实错误
  （脚本的 promise reject + 结果行 error），不落空任务、不伪造成功；审计
  `model_refused`。provider 自己的失败是内部工具结果的一部分
  （`stopReason` + `errorMessage` 的值，`toolError:true` 的行状态），如实回传。
- 同时最多 4 个在飞模型调用的第 5 个起标 `waiting:true`（启动方据此串行；宿主不启动调用）。

## 8. 结果排版：token 截断 + 完整输出临时文件（阶段 3）

`state.result`（终止时）是 `formatResult` 的 content 数组：

- header：`Script completed|failed`、`Wall time X.X seconds`、`Output:`；
- 多段 text 各带 `==> text N/M <==`；console 行集中在最后一个 `<console_output>` 块；
- 超 `max_output_tokens`（字符数 / 4，且不超 `OUTPUT_LIMITS.maxBytes/4`）→ 保留首尾、
  写明截掉的 token 数，完整文本由注入的 writer 写 `output.txt`，结果里给路径；
  `state.details.fullOutputPath` / `state.fullOutputPath` 同步给驱动方；
- 图片逐张写 `image-N.ext`（同图只写一次），结果里给 `[Image saved to … (mime, bytes)]`；
- 失败时附 `Script error:` 与「失败前做过的调用（未撤销）」摘要（行状态来自
  `settle` 的 ok / `toolError`）；
- 文件能力可关（`capabilities.outputFiles:false` 或没有执行环境）→ 如实写
  「could not be saved / Could not save」，不伪造路径。默认写 `os.tmpdir()`，可给
  `--output-dir` / `CODEMODE_OUTPUT_DIR` / 帧里的 `outputDir`。

## 9. `structuredOutput` 特例（驱动方语义，`outcome.mjs`）

宿主只给 `structured` 标志；nested 结果 → 脚本 outcome 的规则（与上游 `outcomeOf` 同形，
判据 `tests/structured-output.mjs`）：

- `structured:true`（声明了 schema）：resolve 成 `structuredOutput`；**错误结果带值时也
  resolve**（`bash` 非零退出的 `{output, exitCode}` 是脚本该读的值），结果行仍标 error。
- 没声明：resolve 成文本输出（image block 丢掉）；错误一律 reject，message 优先取文本
  输出，否则取 severity=error 的 diagnostics；reject 的 Error 上挂 `structuredOutput`。
- `settle` 帧：成功 `{ok:true, value}`；失败 `{ok:false, value:<message 字符串>}`，附加
  属性走 `properties`（宿主把它们挂到脚本的 Error 上——djs 对**对象值**只给
  `[object Object]`，所以 message 必须单独给）。

## 10. 资源预算（保守默认 + 依据）

`budgets.mjs` 的默认值；`begin`/`loadSnapshot` 帧可用 `budgets` 覆盖（判据与
生产同一形状，Rust 适配层下发）：

| 预算 | 默认 | 依据 |
|---|---|---|
| `maxFuel` | 2,000,000 | 阶段 0/1 实测微脚本 < 1,000；死循环在 5 万内秒杀，2M 是 3 个量级余量 |
| `fuelSlice` | 100,000 | 引擎默认 1M；缩小到 100K 让 interrupt（deadline）粒度更细 |
| `memoryLimit` | 32 MiB | 微脚本 heap ~190KB；32MiB 覆盖中等 JSON，`while(true) push` 数秒内撞死 |
| `deadlineMs` | 30,000 | 单拍 advance 亚毫秒；30s 是驱动方失联的兜底（interrupt → aborted） |
| `maxOutputBytes` | 1 MiB | 与扩展帧/SSE 未发送上限同数（spec 4.5），text/image/console 合计 |
| `maxSnapshotBytes` | 2 MiB | 实测 snapshot ~2.2KB |
| `maxDeliveriesBytes` | 2 MiB | 同上量级 |
| `defaultMaxOutputTokens` | 10,000 | 上游 `DEFAULT_MAX_OUTPUT_TOKENS`（脚本可用 options 行改） |
| store 单值 / 总量 | 256K / 1M 字符 | 上游 `MAX_STORE_VALUE_CHARS` / `MAX_STORE_TOTAL_CHARS` |

预算命中 → `error` 帧 `budget_*`（该 run 报废；trap 后沙箱不复用）。输出超顶即使被
脚本 catch，run 仍以 `budget_output` 结束（interrupt 兜底，违规码优先上报）。

## 11. 安全负向（`tests/security.mjs`，全绿）

| 检查 | 结果 |
|---|---|
| 无 I/O 面（fetch/XMLHttpRequest/process/require/setTimeout×3/fs/Deno/Bun/module/__dirname） | 全 undefined |
| 死循环 `while(true){}` | `budget_fuel` |
| 超大分配（对象数组循环） | `budget_heap`（djs 堆顶 InternalError 归一） |
| 巨型结果（`"x".repeat(64MB)` 惰性 rope） | `result_oversized`（帧上限先拦；**不要**开 djs `jsonBoundary`，否则 VM 里的 JSON 往返先烧完 fuel，这条判据改道） |
| 深递归 | `budget_fuel`（trap/fuel/heap 任一都算拦） |
| 输出超顶（text 单发超 maxOutputBytes） | `budget_output` |
| deadline（fuel 放大 + 150ms deadline） | `budget_deadline`（interrupt→aborted） |
| 篡改快照（改字节留原 sha） | `snapshot_integrity`（先于 djs） |
| 超限帧（声明 2MB 不写 payload） | 宿主读入前死亡（退出码非 0） |
| 协议版本不符（v=0） | `version_mismatch` + 退出 78 |
| async 工具函数被调用 | `host_boundary_violation` 哨兵（正常路径零触发） |
| `image()` 无能力 | `unsupported_capability`（不伪造图片） |
| `models.*` 能力缺席/模型不存在 | 真实错误 + 审计 `model_refused`（不落 nested 任务） |

## 12. 审计

`--audit <file>`（或 `CODEMODE_AUDIT_FILE`）→ JSONL，每行
`{ts, run, event, …}`；事件：`begin`、`settle`/`settle_unknown`、`model_refused`、
`snapshot`、`loadSnapshot`、`abort`、`budget_violation`、`error`、`end`。
没配文件时审计走 stderr（仍是结构化 JSONL）；**审计写失败视为致命**。
阶段 2 换 Rust 适配层自己的审计通道，事件面保持不变。

## 13. 阶段 2 接入点与注意点

- 接线顺序照票 §6：begin → state(calls) → Rust 构造 nested `pi.tool` 准入 →
  同一 storage transaction 提交 → 才允许执行工具 → settle 帧交付 → advance →
  新 snapshotData + journal + 缓冲 output/store 原子提交。
- **durable 身份**：帧里的 `run` 由 Rust 给（`<codemodeCallId>` 一级）；
  VM call id（`calls[].id`）映射嵌套身份 `<codemodeCallId>/c<n>`（§6 的 n）。
  注意 n 是 djs 的 host 调用序号（text 也占号），映射表以 `run` 文档里
  open-call→nested-call 为准，别假设连续。
- `snapshotData.output` + `storeWrites` + `deliveries` 必须与 snapshot payload
  **同事务**持久化（`pi.codemode.run` 文档）；恢复时 `loadSnapshot` 帧带
  `code` / `output` / `store` / `storeWrites` 回灌（`driver.rs` 已带）。
- 快照拒绝分支：`snapshot_rejected` → `begin(code, {deliveries, output, store, storeWrites})` 重放
  （宿主已保证重放期间 text/image/console 是桩、async 工具与模型调用零执行）；
  重放后 divergence 判定归 Rust（比对 call 序列/参数）。
- `settle` 顺序：djs 一次只应用一个 delivery，位置不依赖 settle 顺序（promise-all
  场景验证）；但 Rust 侧仍应按 NestedCallDoc 完成顺序 settle，别重放乱序。

## 14. 阶段 3 做完了什么、还差什么（诚实清单）

做完（本阶段，判据都在 `tests/`）：options 行、`store`/`load` 宿主侧语义、`exit()`
保留输出与写入、`text`/`image`/`console` 内容类型与图片文件、工具发现
（`searchTools`/`describeTool`/`describeNamespace` + namespace + deferred/hidden 规则）、
token 截断 + 完整输出临时文件、`structuredOutput` 特例（驱动方语义 + 宿主标志）、
`models.*`（catalog / 内部工具视图 / 能力闸门 / 真实错误）、结果排版与失败调用摘要。

还没做（有意留给后续票/阶段，别把它们当成本阶段完成）：

1. **durable 侧的 store 可见性矩阵**：rewind / fork-asOf 的跨 fork 读值判据
   （文档声明早就落库；需要 storage 层的 asOf 读取与 fork 测试）。
2. **`// @options:` 的持久化 deadline**：宿主执行剩余预算；durable 需要把
   `timeout_ms` 并进 run 文档 deadline（现在固定 30s 兜底）。
3. **声明段渲染**：TypeScript declarations + inline token 预算（阶段 4 差分项）；
   `deferred` 排除的集合已由 `declaredTools()` 做死。
4. **durable 的 `structured`/`deferred`/`namespace` 面**：`ToolDecl` 还没有
   `structuredOutputSchema`/描述/namespace 字段，Rust 现在发字符串面（宿主兼容）；
   `models.*` 的内部工具也还没在产品工具表里注册（`pi.codemode.models.classify` /
   `…generateImages`，`callers:["tools"]`）。
5. **模型调用的并发上限**：宿主只标 `waiting`，串行执行归启动方。
6. **constrained sampling grammar**、上游差分矩阵、§10.2 全窗口 kill -9：
   阶段 4；`models.classify` 的 provider 级能力探测也归 durable（宿主只能判 catalog/声明）。
