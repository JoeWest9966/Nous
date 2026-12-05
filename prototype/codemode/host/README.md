# Code Mode JS 宿主（#161 阶段 1）

**不是生产代码**：不进 crate、不改主 Cargo、不接 Nous Rust 路径。它把阶段 0 的
harness（上一级目录）升级成「独立 Node 进程 + length-prefixed 帧协议」的宿主骨架，
为阶段 2（durable 主链接生产 `pi.tool`）铺路。

- 它是什么：Code Mode JS 宿主。唯一 import `@earendil-works/djs`（精确锁 0.3.1）
  的地方；负责 WASM 实例、host-driven run、快照编解码（SHA-256 + 字节数）、
  fuel/heap/deadline/output 预算闸与结构化审计。
- 什么时候用：跑判据 `npm test`（= `node run-tests.mjs`）；或当参考实现看
  「宿主该怎么驱动 djs 而不执行工具」。帧协议、预算表、安全负向见 `PROTOCOL.md`。
- 不负责什么：不执行工具（只登记 open call，结果从 `settle` 帧进来）、不碰
  SQLite、不落业务副作用、不管 durable 任务语义/journal/提交边界（阶段 2 归
  Rust 适配层）。测试驱动方 `tests/driver.mjs` 扮演那个未来的 Rust adapter。

跑法（依赖已锁 `package.json`；node_modules 不入库）：

```bash
cd prototype/codemode/host
npm install          # 只装 @earendil-works/djs@0.3.1
npm test             # 四类场景 + 安全负向 + budget-phase1.json
```

判据四类（全部走帧、宿主是独立子进程）：顺序调用、Promise.all 并发、
跨进程恢复（snapshot+sha256+deliveries+output 落盘，第二个宿主 loadSnapshot 续跑）、
版本拒绝重放（协议版本 v=0 → 退出 78；快照拒载 → deliveries 零副作用重放）。
