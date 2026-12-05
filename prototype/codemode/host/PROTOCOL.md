# Code Mode JS 宿主帧协议（阶段 1，#161）

阶段 1 的宿主是独立 Node 进程（`host.mjs`），进/出走 **stdio 上一对管道**：
**4 字节大端长度前缀 + JSON payload**（与仓内扩展帧 `crates/Library/ExtendSDK/src/frame.rs`
同形状、不同协议族）。单帧上限 **1MB，双向各算各的**；声明超限时宿主**在读入
payload 之前**就退出（退出码 1）。管道断开即进程死亡，无心跳。

- 引擎：官方 npm 包 `@earendil-works/djs` **精确锁 0.3.1**（不 fork / 不 vendor）。
- 阶段 1 驱动方是测试（`tests/driver.mjs`，扮演阶段 2 的 Rust durable adapter）；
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
| →宿主 | `hello` | （握手，可带任意透传字段） | `ready`：`hostV`、`djs`（包版本）、`node`、`maxFrameBytes`、`defaultBudgets`、`tools`（工具面名字） |
| →宿主 | `begin` | `code`、`params`?、`deliveries`?（拒绝快照后的重放）、`startedAt`?、`seed`?、`filename`?、`budgets`?（覆盖默认预算）、`tools`?（#161 2a：工具面名字，生产由 Rust 适配层下发 `agent.callable`；缺席 = 阶段 1 默认面） | `state` 或 `error` |
| →宿主 | `settle` | `callId`（数字）、`ok`、`value` | `ack`（`settled:true/false`；对未知/重复 id 是 no-op 但审计留痕） |
| →宿主 | `advance` | — | `state` 或 `error` |
| →宿主 | `snapshot` | — | `snapshotData` |
| →宿主 | `loadSnapshot` | `payloadB64`、`sha256`、`bytes`、`output`?（恢复输出缓冲）、`startedAt`?、`seed`?（#161 2a：**原**确定性参数，恢复的沙箱不得换种子）、`tools`?（#161 2a：**原**工具面 —— 快照引用 host function 名字，面不一致 djs 直接拒载）、`budgets`? | `state` 或 `error` |
| →宿主 | `abort` | — | `ack`（`aborted:true`） |
| →宿主 | `end` | — | `bye`，宿主退出 0 |
| ←宿主 | `state` | `state`（`ready`/`idle`/`done`/`threw`）、`calls`（open call：`id`/`fn`/`args`）、`fuelUsed`、`heapBytes`、`output`（缓冲）、`outputBytes`、`value`?/`exited`?/`dropped`?（done；`exited` = 脚本 `exit()` 的正常提前结束）、`error`?/`dropped`?（threw）、`budget`?（预算违规码） | |
| ←宿主 | `snapshotData` | `payloadB64`、`bytes`、`sha256`（宿主算）、`deliveries`（`takeDeliveries()`）、`openCalls`、`fuelUsed`、`output`/`outputBytes`（缓冲随提交窗口走） | |
| ←宿主 | `error` | `code`、`message`、`fatal`、`djsKind`?（djs 错误 kind） | |

错误码（`error.code`）：

- `version_mismatch`、`unknown_type`、`bad_request`、`unknown_run`、`run_exists`
- `snapshot_integrity`（sha256/字节数不符——**先于 djs 拒**，阶段 0 发现 djs 自身无校验和）
- `snapshot_rejected`（djs 拒载，`djsKind` 阶段 0 实测为 `misuse`；非宿主死亡，驱动方走 begin+deliveries 重放）
- `budget_fuel` / `budget_heap` / `budget_deadline` / `budget_output` / `budget_snapshot` / `budget_deliveries`
- `result_oversized`（结果值超 1MB 帧上限；阶段 2 的 token/输出预算会先拦）
- `engine_threw` / `engine_syntax` / `engine_trap` / …（`engine_<djs kind>`）
- `host_boundary_violation`（负向哨兵：async 工具函数被调用）
- `host_error` / `engine_error`（兜底）

## 3. run 生命周期（对 §6 的映射）

```
驱动方                                宿主
  │ begin(code, params) ─────────────→ Sandbox.create（独立沙箱，预算注入）
  │ ←──── state(idle, calls=[…])      run = sb.begin(...)   ← 首个 idle 点
  │        ↑ 此后新工具不执行，只登记 open call
  │ settle(callId, outcome) ─────────→ run.settle（run.calls 是活视图：先拷贝再 settle）
  │ advance ─────────────────────────→ await run.advance() ← 交付结果、跑到下个 idle/done
  │ ←──── state(idle|done|threw, …)
  │ snapshot ────────────────────────→ run.snapshot() + takeDeliveries()
  │ ←──── snapshotData(payload+sha256+deliveries+output)
  │ （跨进程/重启后）
  │ loadSnapshot(payload+sha256+output) → 完整性闸 → fresh Sandbox.loadSnapshot
  │ ←──── state(idle, 同一 open call ids/参数, fuelUsed 累计)
  │ （快照被拒时）
  │ begin(code, {deliveries}) ───────→ 重放：text/console 是无副作用桩，async 工具零执行
```

关键边界（做死）：

1. **宿主不直接执行工具**：`begin`/`advance` 期间 async host function 从不被调；
   工具调用只以 `calls[]` 登记，等 `settle` 帧。
   **`exit()` 是正常提前结束**（#161 2a）：sync 宿主函数抛 djs `RunExit`，run 以
   `done + exited:true` 收尾（脚本不可捕获），未 await 的 open call 进 `dropped`；
   驱动方按 ownership 收掉/取消它们，不把它当成 threw。
2. **text/console 只积累缓冲**：随 `snapshotData` 帧交驱动方持久化（§6.2 的
   「缓冲 output 随提交窗口走」）；宿主自己不落任何业务副作用（审计除外）。
3. **durable call id 是 djs 的 VM call id**（注意：sync host 调用如 `text` 也占号，
   连续 async 调用的 id 不保证是 n+1；跨 snapshot/load/replay 稳定才是要义）。

## 4. 资源预算（保守默认 + 依据）

`budgets.mjs` 的默认值；`begin`/`loadSnapshot` 帧可用 `budgets` 覆盖（判据与
生产同一形状，Rust 适配层下发）：

| 预算 | 默认 | 依据 |
|---|---|---|
| `maxFuel` | 2,000,000 | 阶段 0/1 实测微脚本 < 1,000；死循环在 5 万内秒杀，2M 是 3 个量级余量 |
| `fuelSlice` | 100,000 | 引擎默认 1M；缩小到 100K 让 interrupt（deadline）粒度更细 |
| `memoryLimit` | 32 MiB | 微脚本 heap ~190KB；32MiB 覆盖中等 JSON，`while(true) push` 数秒内撞死 |
| `deadlineMs` | 30,000 | 单拍 advance 亚毫秒；30s 是驱动方失联的兜底（interrupt → aborted） |
| `maxOutputBytes` | 1 MiB | 与扩展帧/SSE 未发送上限同数（spec 4.5），text+console 合计 |
| `maxSnapshotBytes` | 2 MiB | 实测 snapshot ~2.2KB |
| `maxDeliveriesBytes` | 2 MiB | 同上量级 |

预算命中 → `error` 帧 `budget_*`（该 run 报废；trap 后沙箱不复用）。最终数值
按票面 §8 由本地基准 + 恶意脚本校准（`tests/security.mjs` 就是那组恶意脚本）。

## 5. 安全负向（`tests/security.mjs`，全绿）

| 检查 | 结果 |
|---|---|
| 无 I/O 面（fetch/XMLHttpRequest/process/require/setTimeout×3/fs/Deno/Bun/module/__dirname） | 全 undefined |
| 死循环 `while(true){}` | `budget_fuel` |
| 超大分配（对象数组循环） | `budget_heap`（djs 堆顶 InternalError 归一） |
| 巨型结果（`"x".repeat(64MB)` 惰性 rope） | `result_oversized`（帧上限先拦） |
| 深递归 | `budget_fuel`（trap/fuel/heap 任一都算拦） |
| 输出超顶（text 单发超 maxOutputBytes） | `budget_output` |
| deadline（fuel 放大 + 150ms deadline） | `budget_deadline`（interrupt→aborted） |
| 篡改快照（改字节留原 sha） | `snapshot_integrity`（先于 djs） |
| 超限帧（声明 2MB 不写 payload） | 宿主读入前死亡（退出码非 0） |
| 协议版本不符（v=0） | `version_mismatch` + 退出 78 |
| async 工具函数被调用 | `host_boundary_violation` 哨兵（正常路径零触发） |

## 6. 审计

`--audit <file>`（或 `CODEMODE_AUDIT_FILE`）→ JSONL，每行
`{ts, run, event, …}`；事件：`begin`、`settle`/`settle_unknown`、`snapshot`、
`loadSnapshot`、`abort`、`budget_violation`、`error`、`end`。
没配文件时审计走 stderr（仍是结构化 JSONL）；**审计写失败视为致命**。
阶段 2 换 Rust 适配层自己的审计通道，事件面保持不变。

## 7. 阶段 2 接入点与注意点

- 接线顺序照票面 §6：begin → state(calls) → Rust 构造 nested `pi.tool` 准入 →
  同一 storage transaction 提交 → 才允许执行工具 → settle 帧交付 → advance →
  新 snapshotData + journal + 缓冲 output 原子提交。
- **durable 身份**：帧里的 `run` 由 Rust 给（`<codemodeCallId>` 一级）；
  VM call id（`calls[].id`）映射嵌套身份 `<codemodeCallId>/c<n>`（§6 的 n）。
  注意 n 是 djs 的 host 调用序号（text 也占号），映射表以 `run` 文档里
  open-call→nested-call 为准，别假设连续。
- `snapshotData.output` + `deliveries` 必须与 snapshot payload **同事务**持久化
  （`pi.codemode.run` 文档）；恢复时 `loadSnapshot` 帧带 `output` 回灌缓冲。
- 快照拒绝分支：`snapshot_rejected` → `begin(code, {deliveries})` 重放（宿主已
  保证重放期间 text/console 是桩、async 工具零执行）；重放后 divergence 判定归
  Rust（比对 call 序列/参数）。
- `settle` 顺序：djs 一次只应用一个 delivery，位置不依赖 settle 顺序（promise-all
  场景验证）；但 Rust 侧仍应按 NestedCallDoc 完成顺序 settle，别重放乱序。
- kill -9 矩阵（票面 §10.2）落在提交窗口边界上，属阶段 2 的 durable 主链，本阶段
  只提供了宿主侧的对应能力（snapshot 幂等、deliveries 重放、id 稳定）。
- 已知缺口（本阶段没做，阶段 2+）：`store`/`load` sync 函数（阶段 3 功能面）、
  `image`/options 行、token 截断；`exit()` 已在 2a 补上；审计只落文件不进库；宿主单驱动串行
  （多 run 并存但一问一答，无并发帧交织）。
