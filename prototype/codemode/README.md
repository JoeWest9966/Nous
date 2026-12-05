# Code Mode 阶段 0 纵向原型（issue #161）

**这不是生产代码。** 独立于 Nous Rust 内核，不进任何 crate、不改主 Cargo 依赖。
目的：用官方 `@earendil-works/djs`（精确锁 0.3.1）在 Node >= 20 里验证
host-driven 语义、快照跨进程恢复、与拒绝快照后的 deliveries 重放，并采集预算数据。

## 怎么跑

```bash
cd prototype/codemode
npm install        # 只装 @earendil-works/djs@0.3.1（无传递依赖）
npm test           # = node run-tests.mjs，四类场景 + budget.json
```

## 结构

- `harness.mjs` —— 最小 host-driven harness：确定性 sandbox（`deterministic:{startedAt,seed}`）、
  假工具面 `tools.double/concat`、副作用台账 `Effects`（落盘 JSON，唯一真相）、
  工具执行器 `executeTool`（模拟嵌套工具任务真正跑一次）。
  关键形态与生产一致：`begin`/`advance` 从不直接调用 async 工具，
  副作用只由宿主执行器产生并先落盘，再 `settle` 交付 VM。
- `scenarios/sequential.mjs` —— 顺序调用：begin → settle(1) → advance → settle(2) → advance → done；
  断言 call id 序列（1、2）、参数依赖链、副作用各一次。
- `scenarios/promise-all.mjs` —— `Promise.all` 三路并发：一拍 3 个 open call，
  乱序 settle，一次 advance 全部应用，结果位置正确、无重复副作用。
- `scenarios/restore-phase1.mjs` / `restore-phase2.mjs` —— **真跨进程恢复**：
  两个独立 Node 子进程。进程 A 交付 call 1 后把 snapshot（含 open call 2 与宿主自定义
  state）、`takeDeliveries()`、副作用台账落盘并退出；进程 B `loadSnapshot` 恢复同一
  durable call id / 参数 / 宿主 state，旧结果不重交付、旧工具不重执行，续跑至 done。
- `scenarios/reject-replay.mjs` —— 快照不兼容：截断快照与缺 host 函数均以 `misuse`
  拒绝；随后用原脚本 + persisted deliveries `begin(code, params, {deliveries})` 从头
  重放到最后 idle 点（零新副作用），续跑后与基线结果一致。

## 预算数据（单次运行，j1900 同级硬件再标定）

| 场景 | fuelUsed | heapSize | snapshot 字节 | begin/重放 ms | 单次 advance ms |
| --- | --- | --- | --- | --- | --- |
| sequential | 183 | 189,648 B | — | 8.5 | 2.9 / 0.8 |
| promise-all（3 并发） | 848 | 191,248 B | — | 1.4 | 0.6 |
| reject-replay | 183（重放） | 189,640 B | 2,205 B | 0.5（重放） | — |
| restore 跨进程 | 278（累计） | — | 2,281 B | load 12.6 | — |

微脚本下 heap ~190 KB、snapshot ~2.2 KB、单拍 advance 亚毫秒；数值仅证明量级，
生产预算须按票面 §8 用本地基准 + 恶意脚本校准。`budget.json` 每次测试重写。

## 发现（阶段 1 注意点）

1. **djs snapshot 无校验和**：随机单字节翻转约 20/315 个位点不会被 `loadSnapshot`
   拒绝（截断、结构损坏、缺 host 值都会 `misuse` 拒绝）。票面 §5 要求宿主存
   SHA-256 + 原始字节数是**必须项**，不是可选项。
2. `run.calls` 是**活视图**：settle 后该 call 立即从列表移除，宿主代码必须先拷贝
   再逐个 settle（生产 adapter 一样要防这个坑）。
3. deliveries 是纯 JSON（`{id,fn,args,ok,value,now}`），可直接持久化；重放路径
   `begin(..., {deliveries})` 期间确实不调用任何 async host 函数，与文档一致。
4. `loadSnapshot` 恢复 open call 的 durable id、参数与宿主自定义 `states` 完整；
   `fuelUsed` 跨进程累计。跨进程 load ~12 ms（含 WASM 实例化）。
5. 拒绝路径的错误 `kind` 是可识别的 `misuse`，足以驱动「拒绝 → 重放」分支决策。

## 结论

djs 0.3.1 的 `begin/calls/settle/advance/snapshot/loadSnapshot/deliveries` 语义
满足 Nous Code Mode 阶段 0 的全部四类验证（顺序 / 并发 / 跨进程恢复 / 拒绝重放），
可以进入阶段 1（扩展宿主与协议）。不满足或需自补的：快照完整性校验（宿主侧
SHA-256）、以及一切 durable 任务语义（journal/文档/提交边界）——本来就归 Nous 适配层。
