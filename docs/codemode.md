# Code Mode（#161）：依赖边界、升级策略与限制

> **真相分工**：本文件写**口径**（djs 怎么用、怎么升级、哪些差异合法、预算/快照限制是什么）；
> **当前做到哪一层**只认 `docs/spec-from-pi-durable.md` §1.1 的四层表与阶段表。
> 不把「设计已定」写成「实现已落」：凡标「阶段 2/3」的，都是设计口径，证据待代码车道回填。

## 0. 一句话与当前状态

Nous 要完整 Code Mode，**VM 用官方 `@earendil-works/djs`（精确锁 0.3.1），不 fork、不 vendor、
不自研引擎、不维护 QuickJS/djs 双生产后端**；Nous 自己做 durable adapter、嵌套 `pi.tool`、
文档/提交/恢复与扩展 IPC。

| 阶段 | 状态 | 证据 |
|---|---|---|
| 0 纵向原型 | ✅ | `prototype/codemode/`（`npm test`） |
| 1 宿主与协议 | ✅ | `prototype/codemode/host/` + `PROTOCOL.md`（`npm test`） |
| 2 durable 主链 | ✅（2a） | `Nous/Sessions/src/codemode/` + `c161_codemode_mainchain.rs` 已合 main；§10.2 全窗口 kill -9 矩阵仍归阶段 4 |
| 3 上游完整功能面 | ◐ 宿主侧已落 | `prototype/codemode/host/`（`node run-tests.mjs` 17 组）+ 本文件 §4/§5；durable 侧的 store 可见性矩阵 / `ToolDecl` 描述面 / 声明段内联未做 |
| 4 发布与恢复验收 | ◐ 文档在写 | 本文件 + `spec-from-pi-durable.md` §1.1；宿主侧 §10.1 的语言差异台账与夹具已落（§5），§10.2 全窗口 kill -9 仍归其他车道 |
| 3 上游完整功能面 | ◐ 宿主侧已落 | `prototype/codemode/host/`（`node run-tests.mjs` 15 组）+ 本文件 §4；durable 侧的 store 可见性矩阵 / 声明段渲染 / `ToolDecl` 描述面未做 |
| 4 发布与恢复验收 | ◐ 矩阵已落、升级夹具已签入 | 本文件 §8.1 的覆盖表：§10.2 全窗口（`c161_codemode_chaos.rs`）+ §10.1 差分（宿主 15 组）+ 旧版 djs 真实 snapshot fixture（`prototype/codemode/host/fixtures/`）；剩余「待阶段」项在覆盖表里点名 |

**阶段 0/1 的绿色只证明宿主 + djs 语义可用，不证明生产可用**；阶段 2 分支上的判据也不会
因为「跑绿了」就变成 ✅——未合 main、未过 `scripts/verify.sh` 之前按 ◐/⏳ 记。

## 1. 依赖边界：官方包与 Nous 适配层分开

| 组件 | 归谁 | 负责什么 | 明确不负责什么 |
|---|---|---|---|
| **Code Mode JS 宿主**（独立 Node 进程，Node >= 20） | Nous（`prototype/codemode/host/`，阶段 2 再定 `exts/` 还是独立分发） | 唯一 import `@earendil-works/djs` 的地方：WASM 实例、host-driven run、snapshot 编解码 + 完整性、fuel/clock/abort、结构化帧与审计 | 不执行工具、不碰 SQLite、不落业务副作用、不伪造 entry、不绕过扩展权限；不承担 durable 任务语义 |
| **Nous durable adapter**（Rust） | Nous | `pi.codemode.run` / `.journal` / `.store` 文档；嵌套调用准入；与通用工具管道同一事务提交；恢复、store、审计、错误映射 | 不实现 JS 引擎；不改 djs 内部；不在 Node 内存里保存可恢复状态 |
| **通用工具管道** | 内核（#159/#160 已落） | `pi.tool`、`NestedCallHost`、beforeTool/afterTool、park、replay policy | Code Mode 只能**消费**，不能旁路；不因 codemode 另造第二套工具管道 |

**结构性哨兵**：async 工具函数注册进沙箱但实现只会触发 `host_boundary_violation` 并作废宿主；
host-driven run 下 djs 本就不调用它们。工具结果只能从 `settle` 帧进来。

**部署含义**：Node >= 20 是外部运行时依赖，发布/打包必须明确声明（j1900 上不能假设已有）。
具体形态（`exts/` 内还是独立分发）归阶段 2；**不得在实施中擅自改成另一套内嵌引擎**来绕开
这个依赖（票面 §1）。

## 2. 固定版本与完整性

- 引擎唯一来源：`@earendil-works/djs`。首版基线 **0.3.1**，研究 commit
  `21eda41a0258f8a9501971e0ecf0936f5e5fecdc`（票面 §1）。
- `package.json` 写**精确版本**（`"0.3.1"`，无 `^` / `~` / `latest`），`package-lock.json`
  锁 `lockfileVersion: 3` 与 tarball integrity：
  `sha512-Vs1dKr7NSgVvyqdhyJgyuJVxk02BEL4Yw7QLhxZvObKQ1SstA4O6K62mCR6dwfnHtiqzaSAvSFUnb2G+nbdUtA==`，
  resolved 为 `https://registry.npmjs.org/@earendil-works/djs/-/djs-0.3.1.tgz`。
- **不 floating 跟踪 GitHub `main`**，不把包源码拷进仓（不 vendor）。djs 只提供 VM；
  durable 语义不属于官方包承诺，官方不发版我们也不擅自改引擎。
- 每个已发布 Nous 版本都要能回答：**当时用的 djs 版本 / snapshot format / build 指纹**。
  这些字段写进 `pi.codemode.run`（阶段 2），并在发布说明里留一行映射。

## 3. 升级策略（长期维护，票面 §11）

### 3.1 升级是单独 PR

- 升级 PR **只做**：djs 版本 + lockfile/integrity + 必要的适配层改动；不与其他功能混改。
- PR 正文必须记录：**旧版→新版**、tarball integrity 变化、build hash/指纹变化、
  **上一版本签入的真实 snapshot fixture** 的加载结果、deliveries 重放结果。
- 自动跑（缺一不可）：阶段 0/1 宿主判据、上游差分（§10.1）、旧 snapshot fixture、
  deliveries fallback、kill -9 子矩阵、性能/内存基准。
- **旧 snapshot fixture 必测**：不能只测「新版本写的新快照能被新版本读」。每个 djs bump
  都要拿上一版签入的 fixture 真加载；fixture 与「Nous 发布版本 → djs 版本」映射一起入库。
  现行夹具：`prototype/codemode/host/fixtures/snapshot-djs-0.3.0-window{0,1}.json`（上一版
  官方包跑本仓宿主导出的真实 payload，`fixtures/make.mjs` 可重造），读者：
  `tests/old-snapshot.mjs`（接受路径）、`tests/fallback.mjs`（两类真实拒绝 + 重放）、
  `crates/Nous/Sessions/tests/c161_codemode_chaos.rs` 的 `c161_w9b_*`（durable 主链上的
  升级续跑）。

### 3.2 加载失败时的顺序

1. 优先 `loadSnapshot`：兼容则从 idle point 继续，`fuelUsed`、clock、random state、
   open call ids 连续。
2. djs 因 waiting function bytecode、builtin/host name 等变化**拒绝快照**时，用
   原脚本 + persisted deliveries 从头重放到最后 idle point；重放期间**零新 nested 副作用**：
   已记录调用按 key 关联 `NestedCallDoc`，globals 从 journal 回答，output/store sync 函数用
   无副作用桩。
3. 新 build / 脚本 / 适配版本产生**不同调用、参数或顺序** → 返回明确 `diverged` 错误并
   按规定清理在飞 nested calls；**不得继续释放新工具调用**，不得把 divergence 当普通重试。
4. 不允许为了「升级顺利」静默改 snapshot 语义、伪造 deliveries 或跳过旧 fixture。

### 3.3 反悔条件

- 官方若发布**可复用的 djs durable adapter**，另开评审决定是否替换 Nous 适配层；在那之前
  不假设官方替我们维护任务语义。
- 官方包若停止维护或出现安全问题，**先由用户拍板**（换版本 / 换引擎 / fork 都是新决定），
  实施者不得私自 fork 或引入第二引擎。
- 升级造成的语言/调度差异：合法与否按 §5 台账判，不按「新版默认就对」判。

## 4. 上游完整功能面清单（阶段 3）

以下十项来自票面 §4。状态分「宿主侧」与「durable 侧」两栏：宿主侧（沙箱里的脚本面）
已在 `prototype/codemode/host/` 落地并有判据；durable 侧还没接的项在「验收要点」里点名。

| # | 功能面 | 宿主侧 | durable 侧 | 验收要点 |
|---|---|---|---|---|
| 1 | `codemode` 工具注册 | ➖ | ✅ 2a | `callers:["model"]`、`replay:"safe"`；脚本不能递归启动 codemode（判据 `c161_script_cannot_recurse_into_codemode`） |
| 2 | `tools.<name>(args)` | ✅ | ◐ | 非法标识符映射/alias、`ALL_TOOLS`、错误 reject、`structuredOutput` 特例（`tests/discovery.mjs` / `tests/structured-output.mjs`）。**durable 缺**：`ToolDecl` 没有 `structuredOutputSchema`，Rust 现在发的是字符串面 |
| 3 | `text` / `image` / `console.*` / `exit` | ✅ | ◐ | 顶层 `await/return`、`Promise.all`、dropped-call 清理、内容类型与图片文件（`tests/output.mjs` / `tests/exit.mjs`）。**durable 缺**：结果排版仍只用 `text` 字段（图片/截断路径未接 `state.result`） |
| 4 | 首行 `// @options:` | ✅ | ◐ | `max_output_tokens`、`timeout_ms`；解析错误/未知字段/空脚本规则与上游一致（`tests/options.mjs`）。**durable 缺**：`timeout_ms` 未并进 run 文档 deadline（现在仍固定 30s 兜底） |
| 5 | `store` / `load` | ✅ | ◐ | 每会话 JSON store、256K/1M 字符、成功才写、失败不写、exit 保留、重放幂等、fork-asOf 起点（`tests/store.mjs`）。**durable 缺**：rewind / fork-asOf 的存储层读值矩阵 |
| 6 | codemode system section | ✅ | ⏳ | TS 声明段 + inline token 预算（`declarations.mjs`；判据 `tests/declarations.mjs`，含上游规则下的逐字节差分）；namespaces 归组、deferred/hidden 排除、放不下明说用 `searchTools()`。**durable 缺**：把 `state.declaration.text` 内联进 system 段 |
| 7 | 工具发现 | ✅ | ➖ | `searchTools()` / `describeTool()` / `describeNamespace()`（BM25、namespace 过滤、hidden/deferred 规则，`tests/discovery.mjs`）；**不等于**移植独立 `tool-search` 扩展 |
| 8 | 输出与展示 | ✅ | ◐ | 输出格式、错误中已完成 calls 摘要、token 截断、完整输出临时文件（`tests/output.mjs`）。`pi.live.nestedTools` 运行中展示归 durable/桌面（不新增桌面外观） |
| 9 | `models.*` | ✅ | ⏳ | catalog / classify / generateImages 的 durable 视图、能力闸门、真实错误（`tests/models.mjs`）；付费调用**真排队串行**：`calls` 最多 4 个、其余进 `queuedCalls`（无 nested 任务身份），FIFO 放行，越权 settle 是 no-op + 审计（`tests/model-serial.mjs`）。**durable 缺**：内部工具 `pi.codemode.models.*` 还没在工具表注册（`callers:["tools"]`） |
| 10 | constrained sampling grammar | ✅ | ⏳ | grammar 声明（`{type:"grammar",variants:{openai_lark:…}}`，与上游逐字一致）+ `capabilities.constrainedSampling` 能力位；只有驱动方声明 provider 支持才报 `applied:true`，否则普通参数校验（`tests/constrained-sampling.mjs`）。**不宣称 provider 已支持**：provider 侧应用归 pi-ai/durable |

**禁止**：为了复用 `parseCodemodeSource` 或 declarations 把 `quickjs-wasi` 装回生产依赖。
需要薄适配的部分按上游行为实现并做差分一致：`prototype/codemode/host/declarations.mjs`
是 `declarations.ts`/`describe.ts` 渲染规则的薄适配，判据用上游规则下的写死期望文本逐字节
比对（`tests/declarations.mjs`），不引入 pi-codemode/quickjs。

## 5. 语言差异台账：哪些合法、哪些是 bug

**唯一合法来源**：固定版本 djs 的 `docs/guide/language.md`（随锁定的 0.3.1 / commit）
+ 本文件台账。**未登记的差异不许叫「合法差异」，也不许当 bug 糊过去**——先登记，
再判它是否影响 Code Mode 的可观察语义。

**判定线**：差异合法 ⇔ 不改变①脚本源码语义中模型可依赖的部分、②工具调用的身份/参数/顺序、
③输出与 store 的可观察结果、④snapshot/load/replay 的确定性。越过这条线就是 `diverged` 或 bug。

### 5.1 宿主/引擎契约差异（阶段 0/1 实测，均带判据）

| 差异 | 结论 | Code Mode 预期 / 后果 | 证据 |
|---|---|---|---|
| 默认无 I/O 面：`fetch` / `XMLHttpRequest` / `process` / `require` / `setTimeout` / `fs` / `Deno` / `Bun` / `module` / `__dirname` 全 `undefined` | **合法**（能力缺席，不是语言残缺） | 脚本只能经注入的 `tools.*` 产生副作用；不得补默认 I/O | `prototype/codemode/host/tests/security.mjs` |
| 字符串拼接/展开是惰性 rope，`"x".repeat(64MB)` 的长度不等于已分配堆 | **合法**（引擎内存行为） | 内存预算不按长度拦；巨型返回值另由帧/输出上限拦（`result_oversized`） | `docs/pitfalls.md` 2026-12-05；`security.mjs` |
| VM call id 是**宿主调用序号**（sync `text()` 也占号），不是「工具调用序号」 | **合法**（host 契约） | 嵌套身份用 `<codemodeCallId>/c<n>` + open-call 表，**不得假设 `n+1`**；判据只断言跨 snapshot/load/replay 稳定 | `docs/pitfalls.md` 2026-12-05；阶段 1 判据 |

### 5.2 djs vs QuickJS（阶段 4 逐条实测，夹具 `tests/language.mjs`）

QuickJS 指的是上游 `pi-codemode` 的宿主语义（`pi@v1.5.2` 参考基线）；djs 是固定 0.3.1。
每行都有断言，**缺的没补、多的没删**；判定线见本节开头。

| # | 差异 | djs 文档条款 | 结论 | Code Mode 预期 / 后果 | 夹具 |
|---|---|---|---|---|---|
| 1 | **永远 strict**：隐式全局 `ReferenceError`，裸函数 `this` 是 `undefined`，`with` 是语法错误，写冻结内建抛 `TypeError`（`Function` 构造器是唯一例外：无 `"use strict"` 时 `this` 绑全局） | `language.md` §Always strict | **合法**（djs 只有一套 scope/this/赋值语义，快照与确定性都要它） | 脚本按 strict 写；**不为兼容 sloppy 加开关**；老的 sloppy 片段会抛错，按真实错误回模型 | `always-strict` |
| 2 | `eval` **永远是间接 eval**：看不见调用者的局部变量；`Function` 构造器仍可用 | `language.md` §What is left out | **合法**（直接 eval 要求每个函数的局部变量按名字保留，与快照冲突） | 脚本不能用 `eval` 摸宿主注入的闭包变量；表达式照常求值 | `indirect-eval` |
| 3 | 没有 `Intl` / `Temporal`；`toLocaleString` 用固定、与 locale 无关的格式 | 同上 | **合法**（locale 数据是 MB 级；脚本不需要） | 格式化自己写；不要依赖 locale（换 locale 参数也不变） | `locale-independent` |
| 4 | 没有 `SharedArrayBuffer` / `Atomics` / `ShadowRealm` | 同上 | **合法**（一个沙箱一个线程一个 realm） | 并发只能靠 Promise，不共享内存 | `absent-host-surface` |
| 5 | 没有 timers / `fetch` / 文件 / `structuredClone`（引擎无 I/O、无事件循环） | 同上 | **合法**（与 Code Mode「默认无 I/O」同向） | 只能经注入的 `tools.*` 产生副作用；`performance.now()` 是宿主给的时钟 | `absent-host-surface`、`present-host-globals` |
| 6 | Annex B 大多缺（`__defineGetter__`、`RegExp.$1`、`"".anchor()`），但 `escape` / `unescape` / `substr` / `getYear` 在 | 同上 | **合法**（web 兼容附录只留了少数） | 老的 Annex B 代码会 `TypeError`/`undefined`；按标准 API 写 | `present-host-globals`、`absent-host-surface` |
| 7 | 内建**比 QuickJS 新**：`toSorted`/`with`、`Object.groupBy`、`Iterator` helpers、`using`/`await using`、`Float16Array`、resizable ArrayBuffer、`JSON.rawJSON`、`RegExp.escape`、`Error.isError` | `language.md` §The builtins | **合法**（差异方向是 djs 更多，不是更少） | 脚本可用新 API；**不得为「兼容旧 QuickJS」删掉**；快照仍可（frozen builtins 名字化） | `newer-builtins` |
| 8 | `performance.now()` 是**宿主给的**时钟：每 fuel slice / host call 才动，不是墙钟 | `language.md`、`determinism.md` | **合法**（引擎不读时钟；确定性与快照要求） | 脚本内计时不是高精度真实时间；durable 的 deadline 仍由宿主 deadline 判，不靠脚本时钟 | `present-host-globals`（`now` 是 number） |
| 9 | `frozenBuiltins`：写内建抛 `TypeError`，但 `globalThis` 仍是普通对象（`obj.toString = f` 定义自有属性） | `language.md` §Frozen builtins | **合法**（保护宿主助手；快照要求内建未变，否则快照被拒） | 脚本改内建当场失败（而不是快照时才被拒）；加全局变量仍可以 | `always-strict` |
| 10 | 模块 I/O：body 只能 import host modules；`import()` 返回 rejected promise | `language.md` §Imports in a body / Modules | **合法**（Code Mode 不给脚本模块面） | 脚本不得靠模块 I/O；要开 host modules 是新决定，不在本票 | `no-module-io` |
| 11 | 规范留白处的内建行为与**错误文案按 QuickJS**（例：`TypeError: cannot read property 'x' of null`） | `language.md` §The builtins | **不是差异**（刻意对齐） | 模型读到的错误文案与上游 QuickJS 宿主同形，差分时不要把它当 djs 的怪癖 | `quickjs-error-shape` |

**边界（谁负责哪些差异）**：这里登记的是**宿主运行脚本时模型可观察**的差异；引擎内部一致性
（test262 的 expected-failures、wasm 构建、GC 细节）不在 Code Mode 的判定线上，也不由
Nous 预处理——djs 的 `tests/test262/expected-failures.txt` 是那份清单的权威。反过来说，
**未登记又跨过判定线**的行为（源码语义、调用身份/参数/顺序、输出/store、快照确定性）
一律按 bug 处理，不许拿「语言差异」当挡箭牌：先登记、加夹具，再判合法。

## 6. 预算与快照限制

### 6.1 默认预算与帧上限（阶段 1 `budgets.mjs`；生产由 Rust 适配层下发同形状）

| 预算 | 默认 | 依据 |
|---|---|---|
| `maxFuel` | 2,000,000 | 阶段 0 微脚本单 run < 1,000；死循环 5 万内秒杀，2M 留三个量级余量 |
| `fuelSlice` | 100,000 | 引擎默认 1M；缩小让 deadline interrupt 粒度更细 |
| `memoryLimit` | 32 MiB | 微脚本 heap ~190 KB；覆盖中等 JSON，`while(true) push` 数秒撞死 |
| `deadlineMs` | 30,000 | 单拍 advance 亚毫秒；30s 是驱动方失联兜底（interrupt → aborted） |
| `maxOutputBytes` | 1 MiB | 与扩展帧 / SSE 未发送上限同数；text + console 合计 |
| `maxSnapshotBytes` | 2 MiB | 阶段 0 实测 snapshot ~2.2 KB |
| `maxDeliveriesBytes` | 2 MiB | 同上量级 |
| `maxFrameBytes`（帧协议，不在 `budgets` 覆盖表） | 1 MiB / 方向 | 4 字节大端长度前缀；双向各算各的，声明超限在**读入前**退出 |
| `outputLimits`（Harness 输出上限，帧里 `outputLimits`） | 4 MiB / 100,000 行 | 生产工具声明的 `outputLimits`（票 §8）；按帧可覆盖，非法 → `bad_limits`；与脚本的 `max_output_tokens` 取小 |
| `inlineBudget`（声明段，帧里 `inlineBudget`） | 3,000 token | 上游 `DEFAULT_CODEMODE_INLINE_BUDGET`；估算 = 字符数 / 4，按帧可覆盖 |

命中预算 → `error` 帧 `budget_*`，该 run 报废，**trap 后沙箱不复用**。这些是保守默认值，
发布前必须用本地基准 + `security.mjs` 恶意矩阵校准；**不许照抄宣传数字**。

### 6.2 快照硬限制与完整性

- **djs snapshot 没有校验和**（阶段 0：315 个随机单字节翻转里约 20 个不会被拒）。
  宿主必须存 **SHA-256 + 原始字节数**，`loadSnapshot` 先过完整性闸再交给 djs；改字节留原 sha
  → `snapshot_integrity`，先于 djs 拒载。这是**必须项**，不是可选项。
- 快照只加载 **Nous 自己写入且校验通过**的数据。djs 文档明说 snapshot 不是对外不可信输入的
  安全边界，**不得接受客户端直接上传 snapshot**。
- snapshot payload、deliveries、缓冲 output 与 open-call 映射**同一事务**持久化（阶段 2）；
  恢复时 `loadSnapshot` 带 `output` 回灌。
- `timeout_ms` 用**持久化 deadline**，重启不能让超时无限延长；fuel 预算跨 snapshot 累计。
- run 终结后按 task-scope 规则退役 run/journal；conversation 的 store 按文档生命周期保留。

### 6.3 store 限制（#161 阶段 3 宿主侧定值）

- 单值 **256K 字符**、整库 **1M 字符**（key + JSON 文本，与上游
  `MAX_STORE_VALUE_CHARS` / `MAX_STORE_TOTAL_CHARS` 同数）；超限是脚本可捕获的
  `RangeError`，被拒的值不进写入批次（`prototype/codemode/host/store.mjs`，
  判据 `tests/store.mjs`）。
- `store(key, undefined)` 删除；写入只缓冲成 `{set,delete}`，**成功终态**（含 `exit()`）
  才与结果同批提交，`threw` 不带写入。
- rewind / fork-asOf 的**宿主侧**语义已判据（fork 点 = 帧里给的 store 快照，重放产出
  同一批写入）；durable 的存储层读值矩阵（跨 fork 读旧值）仍未做。

## 7. 持久化模型（设计口径，阶段 2 落）

| 文档 | scope | 至少保存 | 纪律 |
|---|---|---|---|
| `pi.codemode.run` | task | codemode 语义版本、djs 版本/build/指纹、原脚本、compile options、确定 `startedAt/seed/timeZone`、deadline、启动时工具/namespace/global 描述快照、版本化 snapshot（base64 + 原始字节数 + SHA-256）、delivery 游标与 open calls、最终 outcome | outcome 只写一次；任务终结后退役 |
| `pi.codemode.journal` | task | VM call id、settlement 顺序、虚拟时钟、ack/issued-after、globals outcome、重放所需 deliveries | 工具结果的权威内容仍在 `NestedCallDoc`，journal 只存关联/交付，避免两份结果真相 |
| `pi.codemode.store` | conversation | 每会话 JSON store | `history:"rewindable"`、`fork:"asOf"`；与成功结果同事务，失败执行无写入 |

**原子边界**（票面 §6）：新 snapshot + delivery/journal + 缓冲 output/store 决策 +
新 nested admissions **同一次提交**，提交成功后才允许执行 nested tasks；嵌套身份是
`<codemodeCallId>/c<n>`，不用 pid / 进程内计数器 / 到达顺序。settle 后、提交前崩溃：
从上一份已提交 snapshot 重交付同一 `NestedCallDoc` 结果，不得重跑副作用。

> **阶段 2 事务接缝（已合 main）**：`ToolTx::commit_batch`（窗口的 run + journal +
> snapshot + open-call→nested 子任务 + `NestedCallDoc` 成员 + `pi.live` 槽同一事务）、
> 终态 `ToolRun::ResultWithWrites`（outcome/journal 与 `pi.tool-result`、任务终态同批）、
> 准入/交付/恢复/divergence 在 `Nous/Sessions/src/codemode/driver.rs`；判据
> `c161_codemode_mainchain.rs`（10 条）+ `tasks_tool_tx.rs` + `frame_proc.rs`。
> 阶段 3 只补两处宿主载荷（`loadSnapshot` 的 `code` / `storeWrites`），边界不变。

## 8. 证据怎么跑

### 8.1 阶段 4 覆盖表（§10.1 差分项 / §10.2 窗口 → 判据）

`✅` = 有判据且绿；`◐` = 宿主侧有、durable 侧待阶段；`⏳` = 待阶段（原因写在行内）。

| 项 | 判据 | 状态 |
|---|---|---|
| 单调用 | `host/tests/sequential.mjs`；`c161_w1_*` | ✅ |
| 顺序多调用 | `host/tests/sequential.mjs`；`c161_w5_*` | ✅ |
| Promise.all | `host/tests/promise-all.mjs`；`c161_promise_all_*` | ✅ |
| 嵌套工具错误（reject 可捕获） | `host/tests/structured-output.mjs`、`errors.mjs` | ✅ |
| bash 非零带 `structuredOutput` | `host/tests/structured-output.mjs` | ✅ |
| `text`/`image`/`console`/`return`/`exit` | `host/tests/output.mjs`、`exit.mjs`；`c161_exit_is_a_normal_early_end_*` | ◐ durable 侧结果排版只接 `text` |
| 脚本 `throw` / syntax / stalled | `host/tests/errors.mjs`（`threw` / `engine_syntax` / `engine_stalled`） | ✅ |
| `// @options:` 解析一族 | `host/tests/options.mjs` | ◐ `timeout_ms` 未并进 run 文档 deadline |
| 输出截断 + 完整输出临时文件 | `host/tests/output.mjs` | ✅ |
| store 成功/失败/rewind/fork | `host/tests/store.mjs`；`c161_store_doc_is_rewindable_*`、`c161_w8b_*`、`c161_w9c_*` | ◐ 存储层跨 fork/rewind 读值矩阵待阶段 |
| 工具发现 / deferred 排除 / namespace / 非法工具名 | `host/tests/discovery.mjs` | ✅（宿主侧） |
| `models.*` | `host/tests/models.mjs` | ◐ `pi.codemode.models.*` 未在工具表注册 |
| TS 声明段渲染 / inline token 预算 | — | ⏳ 阶段 4 未排（`ToolDecl` 描述面一起做） |
| 语言差异台账 | 本文件 §5 | ◐ 三条已登记，其余待差分补齐 |

| # | §10.2 窗口 | 判据 |
|---|---|---|
| 1 | begin 后、初始提交前 | `c161_w1_kill_after_begin_before_the_initial_commit`、`c161_w1_kill_at_snapshot_before_the_initial_commit` |
| 2 | snapshot+calls 已提交、nested 未执行 | `c161_w2_*` |
| 3 | nested execute 中途 | `c161_w3_*`、`c161_w3b_*`（第二波） |
| 4 | nested 结果已提交、未交付 VM | `c161_w4_*` |
| 5 | settle/advance 后、新 snapshot 未提交 | `c161_w5_*` |
| 6 | 新 snapshot+calls 已提交、下一批未执行 | `c161_w6_*` |
| 7 | parked / 慢工具 / 人工审批 | `c161_w7_*`（时间门）、`c161_w7b_*`（signal 审批门） |
| 8 | 最终 outcome 已提交、终态边界前后 | `c161_w8_*`（边界前）、`c161_w8b_*`（边界后 + store 只应用一次） |
| 9 | 升级拒载 / deliveries 重放 / divergence | `c161_w9_*`、`c161_w9b_*`（真实旧 fixture）、`c161_w9c_*`（后一窗口拒载） |
| 10 | abort / dropped / trap / deadline | `c161_w10_*`（4 条；窗口 8 的 deadline-before-release `#[ignore]` 归发布车道） |

每个窗口的六条断言（不丢 / 不重复 / 身份不变 / 无双重 store-output / 无重复结果 /
无泄漏槽且只结算一次）在 `c161_codemode_chaos.rs` 的 `assert_window_invariants` 里统一收口。

### 8.2 跑法

```bash
cd prototype/codemode && npm install && npm test                     # 阶段 0
cd prototype/codemode/host && npm install && npm test                # 宿主 17 组判据
bash prototype/codemode/host/run-remote.sh                           # 干净 checkout：装锁文件依赖 + 跑判据
# 编译机车道：/opt/_notes/pidualign/build.sh <key> run bash prototype/codemode/host/run-remote.sh
```

生产侧判据（阶段 2+）走 `scripts/c161-check.sh`（代码车道分支上新增，**未合 main**）与
`env -u CARGO_TARGET_DIR ./scripts/verify.sh`；SKIP 不算通过。完整矩阵：
`cargo test -p nous-sessions --test c161_codemode_chaos`（§10.2，20 条 + 1 `#[ignore]`）。

## 9. 相关文档

- `docs/spec-from-pi-durable.md` §1.1 —— codemode 四层真实状态与阶段表（状态只认这里）
- `docs/alignment-matrix.md` §7.6 —— 逐格证据（随阶段 2/3 更新）
- `docs/not-ported.md` —— codemode 行已改墓碑（#161 正式反转）
- `docs/decisions.md` 2026-12-26 —— 用户拍板（官方 djs 不 fork）、宿主进程外置、帧协议独立版本
- `prototype/codemode/host/PROTOCOL.md` —— 帧协议 v1、错误码、预算与安全负向
- `docs/pitfalls.md` 2026-12-05 —— djs rope 与 VM call id 两个坑
