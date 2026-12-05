# Code Mode JS 宿主（#161 阶段 1 定型，阶段 3 补功能面，阶段 4 收口）

**不是生产代码**：不进 crate、不改主 Cargo、不接 Nous Rust 路径。它把阶段 0 的
harness 升级成「独立 Node 进程 + length-prefixed 帧协议」的宿主，并把上游 Code Mode
的脚本面补齐到能独立判据的程度。

- 它是什么：Code Mode JS 宿主。唯一 import `@earendil-works/djs`（精确锁 0.3.1）
  的地方；负责 WASM 实例、host-driven run、快照编解码（SHA-256 + 字节数）、
  fuel/heap/deadline/output 预算闸与结构化审计。阶段 3 加的脚本面：
  `// @options:`（`source.mjs`）、`store`/`load`（`store.mjs`）、`text`/`image`/
  `console`/`exit` 与结果排版、token 截断 + 完整输出临时文件（`output.mjs`）、
  工具发现与 `ALL_TOOLS`/namespaces（`tools.mjs`、`search.mjs`）、`models.*`
  （`models.mjs`）、`structuredOutput` 特例的结局语义（`outcome.mjs`，驱动方用）。
  阶段 4 收口的四件事：**TS 声明段 + inline token 预算**（`declarations.mjs`，上游
  `describe.ts`/`declarations.ts` 的同一语义，不装 quickjs）、**constrained sampling
  grammar 能力位**（`source.mjs` 的 `CODEMODE_SOURCE_GRAMMAR`）、**`models.*` 真排队串行**
  （`calls` 最多 4 个，其余进 `queuedCalls`，FIFO 放行）、**截断的 token/字节/行数边界**
  （`output.mjs` 的 `outputLimits`）。
- 什么时候用：跑判据 `npm test`（= `node run-tests.mjs`）；或当参考实现看
  「宿主该怎么驱动 djs 而不执行工具」。帧协议、预算表、负向清单见 `PROTOCOL.md`；
  阶段 3 的诚实缺口见 `PROTOCOL.md` §14。
- 语言差异：djs 不是 QuickJS（永远 strict、`eval` 恒间接、没有 `Intl`/`Temporal`/timers、
  Annex B 大多缺、内建比 QuickJS 新、错误文案按 QuickJS 对齐）。台账与逐行证据在
  `docs/codemode.md` §5（宿主小节）↔ `tests/language.mjs`；差异不隐瞒也不当 bug。
- 不负责什么：不执行工具（只登记 open call，结果从 `settle` 帧进来）、不碰
  SQLite、不落业务副作用（审计和结果临时文件除外）、不管 durable 任务语义/
  journal/提交边界（归 Rust 适配层）。`store` 只在内存里缓冲，落库由 durable 在
  成功终态同批提交（`storeWrites`）。

跑法（依赖已锁 `package.json`；node_modules 不入库）：

```bash
cd prototype/codemode/host
npm install          # 只装 @earendil-works/djs@0.3.1
npm test             # 17 组判据 + budget-phase1.json
```

判据分组（全部走帧、宿主是独立子进程）：顺序调用、Promise.all 并发、跨进程恢复、
版本拒绝重放、`exit()`、安全负向；阶段 3 的 options、store、输出/截断、工具发现、
structuredOutput、`models.*`；阶段 4 的 `declarations`（声明段 + 上游逐字节差分）、
`constrained-sampling`、`model-serial`（真排队 FIFO）、`truncation`（三类上限边界）、
`language`（djs/QJS 差异台账的夹具）。测试驱动方 `tests/driver.mjs` 扮演那个未来的
Rust adapter。

在编译机/干净 checkout 上跑（先按锁文件装依赖，再 `node run-tests.mjs`）：

```bash
bash prototype/codemode/host/run-remote.sh
```
