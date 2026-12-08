# 决策台账（含**反悔点**）

这份文件只记「本库选了另一边，而上游/直觉在另一边」的决定。每条两段：

- **决定 / 理由** —— 现在凭什么。
- **反悔点** —— 什么信号出现时这条要翻，翻的时候动哪里。**没有反悔点的决定不许进这张表**：
  那不是决定，是习惯。

时间一律写「谁定的」。判据改动同样要记「谁改的、为什么、旧判据是什么」。

---

## 2026-12-05 · 开源合规整改：根 LICENSE + README + 第三方声明

**决定**：本仓补根 `LICENSE`（MIT，© 2025–2026 JoeWest9966）、`README.md`、`THIRD-PARTY.md`、
`SECURITY.md`、`CONTRIBUTING.md`；上游 pi / pi-rust 的两份许可原文从根目录挪到
`third-party/pi/LICENSE`、`third-party/pi-rust/LICENSE`；`node_modules` 悬空符号链接移出版本库；
`package.yml` 的每个产物附一份 `<name>.licenses.tar.gz`（LICENSE + THIRD-PARTY + SOURCES + third-party）。

**为什么**：此前 GitHub 侧栏显示的 MIT 是**从 `LICENSE.pi` 猜的**（那份 `Copyright` 写的是
Mario Zechner），本仓自己没有声明；根目录也没有 README，对外第一屏等于空白。`vendor/pi-env-daemon/**`
与 `crates/Pi/*` 里是逐字节提货的上游代码，MIT 要求「版权声明与许可声明随所有副本」，
而 `SOURCES.md` 是提货台账、不是许可证声明，两者不能互相顶替。

**不换 Apache-2.0**：本仓与依赖树（gpui-kit / gpui-pre = Apache-2.0）已双向兼容，换协议只换来
历史 release 与新代码的协议分裂；专利条款的收益在这个项目上很低（真正的护城河在扩展市场与数据，
不在许可）。

**反悔点**：真要专利防护时，不改主协议 —— 另加 `PATENTS` 或 CLA；要改成 Apache-2.0 时，
**只换内核仓**、桌面端继续 MIT，且必须同时改 `Cargo.toml` 的 `license`、本文件与 README。

---

## 2026-12-10 · Agent 部分全面对齐上游 pi-durable（总票 #132，20 张票）

**决定**：Nous 的 **agent 部分**（`pi-durable` / `nous-sessions` / `nous-extend` / `nous-ext-sdk`）
= 上游 `packages/durable` 的完整 Rust 重写，不再是「挑着采纳」。任务机器、effect sandwich、
调度器、睡眠 / signal / park、九种 hook、inbox、compaction、reset/handoff、ExecutionEnv、
`pi.usage` 入文档域、`pi.live` 提交纪律、group commit 全部开票（#133–#155），
对齐状态表见 `docs/spec-from-pi-durable.md`。

**为什么**：之前几轮只提了存储与 generation 的三段，把 park / signals / hooks / 调度器划进
「第一版够用」。后果是扩展只能是 capability provider（`sections` / `tools` / `nameplates`），
没有 `hooks` / `wraps` 就没有「改行为」的自由；而没有任务机器，`beforeTool` 的 gate 连
「醒来从 phase 顶部重跑」都无处安放。这次把地基先补齐，hook 是地基上的住户。

**保留的结构性偏离**：扩展进程外置（一扩展一进程 + 帧协议 + 隔离 + 预算 + 熔断 + 审计）。
配套纪律是「状态搬进提交，进程留在外面」：扩展状态落 `pi.ext` 文档、与结果同一 commit，
hook 只读宿主投影的 snapshot、只返回新状态（C2 #145）。上游 spec §7.1「registry 不持久化」
与 §4「宿主可自接 breaker」给这层留了位置。唯一真冲突是 `wraps`（同进程装饰对象），
三选一在 C6 #149 拍板。

**文档随之整理**：`docs/harness.md`（429 行，#14 的提货单 + 投影表 + 依赖图混装）拆成
`docs/streaming.md`（留档 + 提交节奏）、`docs/projection.md`（SSE 投影表）、
`docs/dependency-graph.md`（依赖图人读版）三份，原文件删除；`docs/to-build.md` 里已废弃的
「8 章双语 md」草案删（118 → 48 行）；`docs/spec-from-pi-durable.md` 从采纳清单改写为对齐状态表。

**反悔点**：若上游发布 2.0 且 spec 结构大改，重估「逐章对齐」是否仍是正确的跟踪方式；
若进程外置被证明无法承载 gate 的延迟预算（C3 #146 的实测），回到「hook 内嵌宿主进程」的
混合形态，但 `pi.ext` 的状态纪律不变。

---


## 2026-11-26 · 自省三件套：**原料归宿主，视图归插件**

**决定**：`/v1/_routes`、`/v1/capabilities`、`/v1/openapi.json` 搬进 `Device` 插件，但
「注册表」本身不进插件 —— 走宿主能力 `Host::manifest()` + `Host::registered()` 两份原料。
`enabled` / `reason` / `not_implemented` 的判定、JSON 键名、OpenAPI 的 paths 折叠，**全在
插件里**（`crates/Nous/Device/src/routes.rs` 的 `capabilities_body` / `routes_body` /
`openapi_body`，纯函数，5 条单测）。

**为什么不是「注册表也搬进插件」**：注册表 = 静态表 ∪ **所有**插件的 `routes()` 声明。
它天然是「谁看得见全部」的角色 —— 只有宿主。让 `Device` 去 collect 别的插件等于让
`Device` 依赖 15 个 crate（其中一个 `Sessions` 还反过来依赖 `Device`，直接成环）。

**为什么不是「视图也留在宿主」**：那样 `Device` 只是转发宿主算好的 JSON，
「端点的家」还是空的 —— 判据 12 会过，但搬家等于没搬。分界线画在**数据 vs 形状**：
宿主给「有哪些模块、每个模块有哪些端点」，插件决定「这些怎么变成一个响应体」。
依据是这三条端点的**形状是它们的语义**：`enabled` 的判定规则、`reason.code` 的四个值、
OpenAPI 的 `operationId` 拼法，任何一条改口径都是这三条端点的契约变更，不是宿主的事。

**副产品**：`meta::route_enabled` / `meta::endpoints` 变成两行转发（`line_enabled` /
`enabled_endpoints` 由插件导出），宿主侧判据（`capabilities_shapes.rs` 的负向哨兵）
调的还是同一份实现，不会漂。

**反悔点**：如果第三个插件也要读注册表（目前只有 `Device`），说明「注册表」该提成
`nous-routes` 里的一等公民（一个 `Registry` 类型，宿主构造一次、各插件只读）。
判据：`grep -rn 'fn registered(&self)' crates/*/*/src/` 数到 2 就该翻。

## 2026-11-26 · `messages` 留在宿主侧，不当「一票全搬」的牺牲品

**决定**：`/v1/sessions*` 十七条里十六条搬进 `nous-sessions`，`POST /v1/sessions/{id}/messages`
留在 `server/src/routes.rs`，归属仍报 `MODULE = "sessions"`（所以 capabilities 上还是 17 条）。

**理由**：这条 handler 要的不是会话语义，是**组装根**——`AssembledRuntime` 的 `driver` /
`completions`（起一轮、等一轮）与提示词注入（`nous-prompts` / skills 库 / `nous-env` 的两个根）。
把 `AssembledRuntime` 搬进插件等于让插件认识 `nous-runtime` + `nous-tools` + provider 装配，
那是「进程怎么组装」而不是「会话是什么」。**搬端点是为了让归属诚实，不是为了把目录搬空** ——
把组装根硬塞进会话语义里，换来的是 17/17 的整数，代价是一条永远解释不清的依赖边。

**反悔点**：如果 `AssembledRuntime` 被第三个插件需要（目前 `Nous_Extend` 也摸运行时），
那说明「跑一轮」应该是一层**独立的宿主能力**（`Host::run_turn(...)` 返回一个 future），
而不是每个插件各自摸 driver。判据：`grep -rn 'AssembledRuntime' crates/Nous/*/src/` 数到 2 就该翻。

## 2026-11-26 · 插件的错误类型就地定义，不做「公共 `AppError`」

**决定**：`nous-sessions` 自带 `SessionError`（十个变体照抄 `ServerError`），`server` 侧写一层
`From<SessionError> for ServerError` 接住过渡期的老调用点。

**理由**：`SessionSource` / `CommandSource` / handler 三层必须共用同一种错误，而这三层都要搬进插件。
「共用」有两个方向：要么把 `ServerError` 公共化（`nous-routes` 或新 crate），要么让拥有三层的
那个 crate 自己定义。前者会让每个插件都有第二个「我该用哪个错误」的问题，而且 `ServerError`
带着 `Validation{field, problem}` / `PreconditionFailed` / `Locked` 这些**私库与元素库**才有的语义 ——
会话用不上，却要被迫认识。后者多一层 `From`，但每个插件只认识自己的那十个变体。

**反悔点**：如果第三个插件的错误类型与 `ServerError` 逐字一致（十个变体一个不多一个不少），
那就是三份重复，该提成 `nous_routes` 里的共用枚举（`HttpRefusal` 加上 `Conversion` 就行）。
判据：`grep -c 'pub enum .*Error' crates/Nous/*/src/error.rs` 数到 3 就该翻。

## 2026-11-26 · `Refusal` 的富化格跟语义走，不跟 HTTP 壳走

**决定**：`RepoError::Conflict` 的 `{content, etag}` 两格补进 `nous_repo::Refusal::body()`，
**不放**在 `nous_routes::HttpRefusal` 里自动推导。

**理由**：`HttpRefusal` 只认识 `(status: u16, body: Value)` 两格，它的契约就是「传输壳，
不认领域错误类型」—— 让它去推 `content` 就得认出 `RepoError`，那一层立刻多一条 `nous-repo`
依赖，而成环判定（`env → routes → repo → env`）当初正是为了躲这个才把语义层放进 `nous-repo`。
富化格是**语义**（「409 时该给客户端看什么」），归拥有 `RepoError` 的那一层。

**反悔点**：如果第二个「非 `RepoError` 来源」的拒绝也需要带富化格（比如 `triggers` 的
`If-Match` 冲突也要回盘上当前正文），那就说明富化格的形状是跨领域的，该把它提成
`HttpRefusal::with_field(key, value)` 这种通用构造器 —— 但**仍然不推**，只让插件显式给。

---

## 2026-11-17 · `message_update.changes[]` 的 8 个变体（上游已把它整条事件流砍掉）

**决定**：保留 `wire.md` 的 `message_update.changes[]` 与 `nous-wire` 的 8 个
`MessageChange` 变体（`text_start` / `thinking_start` / `toolcall_start` / `text_delta` /
`thinking_delta` / `toolcall_delta` / `block` / `message`），`#14` 自己写投影（上游源码不可抄），
`#22` 按它发 SSE 帧。

**理由**：这 8 个变体**不是从 pi 源码抄来的**，是从真流量（NousDesk ↔ 真引擎）的 SSE 帧里抄的。
pi 删不删不影响合同 —— 它删的是**它自己**的渲染路径。

**上游事实**（2026-11-17 核）：`packages/durable/CHANGELOG.md:76`

> Removed `watchEvents()` and its types `AgentEvent`, `AgentEventStream`, `SnapshotEvent`,
> `MessageChange`, and `ToolEventCall`, and spec §9.4 … A renderer renders state instead of
> assembling it from events.

`grep -rn MessageChange packages/` 全仓零命中；`wire.md` 里那条
「changes[] 全集来自 `pi-durable` 的 `dist/harness/events.d.ts`」的出处**已经过时**（旧 dist）。

**架构分歧的实质**：pi 认为「渲染器应该渲状态，不该拿事件拼状态」；我们反过来，因为
NousDesk 要的是**流式增量**（16 ms 合帧、按 contentIndex 拼文本），拿整帧状态做 diff 会把
客户端变成一个重放器，而且 diff 出来的 block 归属要靠猜。这是**客户端形态**的差异，不是对错。

**反悔点**：如果真引擎哪天也改成整帧状态（snapshot-diff，即一次 `message_update` 直接带整条
`message` 而不带 `changes`），`wire.md` 的 `changes[]` 那一段**整段作废**，`#22` 的投影换成
「状态差分」，`MessageChange` 8 个变体退役。

**判断依据（唯一的）**：连一次真引擎，看帧里还有没有 `changes`。不是看 pi 的仓库，也不是看
`wire.md` 自己的描述 —— 合同描述的是真引擎的行为，不是我们的偏好。

**这条为什么没有机器判据**：真引擎不在本仓，任何 `grep`/测试都只能看我们自己的代码，必然假红。
所以它是**人工哨兵**，写在 `docs/pitfalls-from-pi.md` 末尾（每轮动 `#22` 前连一次真引擎）。

---

## 2026-11-17 · deferred 持久化：不做（永久）

**决定**：不补 `session/transaction.rs` 的 `plans` / `holds`，`Session::commit` 继续对
`CommitPersistence::Deferred` 报 `SessionError::DeferredUnsupported`。harness 的 partial 一律
immediate 落库。上游的 `PROGRESS_COMMIT = { persistence: deferred }`（`live.ts:236`）**不提**。

**理由**：数字（`docs/bench-commit.md`）。真实节流是 100 ms 一次，16 秒流式输出 = 160 次提交，
ext4 + `synchronous=NORMAL` 下 **110 ms**；deferred 能省的只是把这 110 ms 摊薄，代价却是补一套
并行提交状态机 + 改 `#13` 的关闭语义（关会话时 hold 里的东西要落）。

**前提**：`synchronous=NORMAL` 已落进 `SqliteStore::open_writer`（同一天同一个数：ext4 上
默认 FULL 是 11,200 ms / 1,000 次提交，NORMAL 1,890 ms）。

**反悔点**：出现下面任一情况时重开：

1. 提交节奏从 100 ms 提到 16 ms（例如 `#22` 决定 partial 也按 SSE 合帧节拍落库）；
2. 单次提交的固定开销从 ~0.7 ms 涨到 >5 ms（再量一次 `commit_throughput`）；
3. 需要「一次事务里落多条 partial」（批量回放、导入）。

翻的时候先看 `docs/bench-commit.md` 的三条测试，**别凭印象**。

---

## 2026-11-17 · 提货 `packages/ai/src/utils/streaming-json.ts`

**决定**：从 `pi@v1.5.2` 提货 `streaming-json.ts`（559 行）进
`crates/nous-ai/src/utils/streaming_json.rs`，**只取四个导出**：`JsonPath` / `JsonChange` /
`StreamingJsonParser` / `ToolCallArgumentsStream`。`AGENTS.md` §一 的契约面据此从
「只有 google-generative-ai.ts」改为「+ utils/streaming-json.ts」（用户 `223cf61` 改的）。

**理由**：它是唯一能产出 `toolcall_delta` 的东西 —— 没有它，partial 提交只能整块重写
`arguments`，「提交成本跟着新文本走」这条性质在工具调用上就失效了。`rpi-ai` 里没有等价物
（`crates/rpi-ai/src/` 全仓零命中 `StreamingJsonParser`）。

**反悔点**：若 `nous-ai` 将来换成「整块 `arguments` 一次写」的协议（或者 provider 不再流式给
工具参数），这四个导出就没人用；那时删文件、删台账行，并把 §一 那行改回去。

---

## 2026-11-17 · 3 个 delta 变体的判据用构造数据

**决定**：`MessageChange` 的 8 个变体里，`text_start` / `thinking_start` / `toolcall_start` /
`block` / `message` 用 fixture 真数据驱动；`text_delta` / `thinking_delta` / `toolcall_delta`
用**构造**输入驱动，测试名带 `_constructed_`。

**理由**：fixture 的 `document_revisions` **969 行全是 `base`，0 条 delta**（
`python3 -c` + `sqlite3.connect('file:…?mode=ro', uri=True)` 查的，2026-11-17）。真库里读不出
一个 delta op，硬要「8 条全 fixture 驱动」只能造假数据还叫它 fixture —— 那是假绿。

**约束**（防止「构造」变成「随便写」）：构造的输入 op 必须来自 `PartialChanges::take()` 的
真产出；测试注释里带上那条 969/0 的查询，半年后有人看到 `_constructed_` 时知道为什么。

**反悔点**：等库里出现第一条 delta 修订（真跑起来一段流式之后），把这 3 条改成从库读；那时
`_constructed_` 后缀要一起删掉。

---

## 2026-11-17 · 成本类判据先说清测的是「输出的哪一面」

**决定**（两句）：

1. 凡判据的目的是成本 / 体积 / 延迟而非正确性，**必须说清它测的是输出的哪一面**：字节、
   账本、还是墙钟。选了错的面 = 假判据。
2. 配一条「把优化关掉就红」的负向；若实测出**关掉也不红**，说明判据测的不是这条优化 ——
   **改判据，不改说法**。

**留痕（老规矩三行）**：

- **谁刀的**：**助理起草、用户 2026-11-17 批准**（`64025bd` 之后那一轮）。压进 `AGENTS.md`
  §五 守卫表一行，全文留在这里。**「起草」不许省**：只写「用户」会让后来看台账的人以为这条是
  用户自己写的，而这条纪律的价值全在「谁做了什么能查出可追责的人」—— 省掉起草人这一层，
  就是在自己拆这条纪律的效力。
- **旧的说法**：「体积/性能判据必须配一条『把优化关掉就红』的负向对照」——**已证伪**，
  见下面那段反例。
- **为什么改**：漏了反例条件。反例一出现，旧说法只能靠「改说法」圆场，而这正是第 2 条要禁的
  事；新说法把「先选对面的」放在前面，反例就成了判据选错的信号，而不是规矩的例外。

**反例（这条规矩的来历，必须连着读）**：`#14` 落 `partial.rs` 时，原以为「把
`AssignPlan::Append` 换回整块 `set`，体积断言就会红」。实测**不红**，根因在
`crates/nous-chord/src/delta/draft.rs:164`：

```rust
// prepare() 永远先跑 diff
let diff = diff_revisions(&self.base, &self.value).into_ops();
if self.appends.is_empty() { return Ok(TrustedOps::unchecked(diff)); }
// 账本只是**覆写** diff 的 op（append_override），不产生 op
```

所以**账本省的是 CPU，不是字节**：它免掉的是 diff 里那条
`after.slice(0, before.len()) === before` 的 O(len) 前缀比较和 `overlap()` 最多 65,536 的
扫描。值相等时「逐叶写」与「整块写」的字节必然一样 —— 旧判据暗中假设了「计划被用上 ⇒ 输出
不同」，而计划的作用恰恰是**不重新推导**，不改变结果。

**实测证据**（`64025bd`）：把 `take()` 里的 `Append` 换成 `Keep`，7 条判据里**只有账本那条
红**，其余 6 条全绿。于是那条判据的正向断言改成「字节 + 追加账本」两面都测，负向对照拆两段：
(a) 整块写 → 断言「字节判据分辨不出」（把这条假判据钉在原地，防止下一个人又去指望字节）；
(b) 手搭「每次带整段正文」的 op → 判据必须抓住（证明**度量本身**不是空转）。

**同一条规矩的第二个数据点（用户 2026-11-17 指出、助理落实）**：`#14` 的节拍判据原来断言
「partial 提交次数在 `2..=5` 之间」。这是**同一种错**的另一种长相 —— 不是选了错的面，而是
**把还能收紧的判据放宽**。`start_paused` 下虚拟时钟精确，次数算得出来（40 片 × 10 ms、闸
100 ms ⇒ 恰好 3 次），区间 `2..=5` 恰好给「在 `finally` 里补一帧」（4 次）留了位置。改成
`assert_eq!(3)` + 逐个钉住 110 / 210 / 310 ms 之后，补一帧实测变红（4 ≠ 3）。**区间只有一个
正当理由：时钟抖动；虚拟时钟不抖，就没有理由。** 收紧后连「闸第一次在哪一刻触发」
（110 ms 还是 10 ms）也一起钉住了。

**同一类的第三面（同一天补记）**：这种「放宽」还有第三种长相 —— 判据写的面**对**，但**阈值
挑在噪声里**（`commit_throughput` 那 3,000 ms 预算刻意留了两倍余量，那是另一种取舍：宁可漏报
也不假红，且那里有散布区间记录）。三面的分野：选错面 → 改面；能收紧没收紧 → 收紧；阈值容噪 →
写下容噪的理由。第三种**不**适用于虚拟时钟。

**反悔点**：若哪天 `Draft::prepare` 不再用 diff 兜底（改成只信调用方记的 op），这个反例作废
——账本那时才真的决定字节，负向对照要回到「换回整块 `set`」那种最直白的写法。

---

## 2026-11-17 · `PRAGMA synchronous=NORMAL`

**决定**：`SqliteStore::open_writer` 设 `synchronous=NORMAL`。

**理由**：数字（`docs/bench-commit.md`）。ext4 上 1,000 次提交默认 FULL 11,200 ms、NORMAL
1,890 ms —— 82% 的时间在等 fsync。代价是掉电丢最近若干个提交（库不会坏）。

**反悔点**：若本库开始承载「掉电也不能丢最后一笔」的东西（例如账务类写入，或用户明确要求
durable-until-acked），把这条 pragma 去掉，同时重跑 `commit_throughput` —— 那时 deferred 的
决策要跟着重看（见上一条的反悔点 1）。

## 2026-11-17 · 冷启动判据的对象写死成 `nous-server`

**决定**：`verify.sh` 第 3 段不再从 `cargo metadata` 里取第一个 bin target，直接 `BIN=nous-server`；
`nous-fixture` 的逻辑测试留在第 1 段（`cargo test --workspace`），不占这一格。

**留痕（老规矩三行）**：

- **谁刀的**：用户，2026-11-17（`#22` 合并后那一轮），助理起草改动。
- **旧判据**：`BIN=$(cargo metadata … next((t["name"] … if t["kind"]==["bin"])))` —— 取第一个 bin target。
  单 bin 时期（只有 `nous-fixture`）这是对的，也因为只有那一个。
- **为什么改**：`#22` 加了 `nous-server`，第二个 bin 一出现，这一格取到谁**取决于包名遍历顺序**。
  实测它碰巧取到了 server（rc=124，一直活着），于是判据看起来「验了服务端」——但那是运气，不是判据。
  加一个 crate 就可能静默换对象，而这一格照旧绿。**判据不许依赖顺序。**

**反悔点**：哪天真的需要同时验两个 bin（例如给 `nous-fixture` 单独做退出码判据），就写成显式列表
`for BIN in nous-server nous-fixture`，每个对象一条断言——仍然不许回到「取第一个」。

**同一条判据的第二次修正（同日晚，假红逼出来的）**：改完立刻撞上一个假红 —— 我为了给你演示把服务
挂在 `0.0.0.0:4789` 上，于是 `verify.sh` 第 3 段报 `Address already in use (os error 98)`。
**那不是代码坏了，是判据挑了个会和真实服务抢的端口。** 改成 `NOUS_SERVER_ADDR=127.0.0.1:0`（临时端口），
并把「到底 bind 上了没有」变成断言：日志里必须出现 `listening on 127.0.0.1:`。
旧写法只看 `rc`，起不来但退出码是 0 也算过 —— 那是判据的另一半漏洞，一起补了。

---

## 2026-11-17 · `Draft` 的克隆成本过线 → 开 `overlay` 树，不做 `piece tree`

**决定**：`crates/nous-chord/src/delta/tracker.rs`（上游 `tracker.ts` 的 overlay 节点树）从
「不做」改为「#12 之后的阻塞项」；**不同时做** piece tree。

**理由**：数字（`docs/bench-delta-clone.md`）。20,000 次追加：N=100 时 p99 0.31 ms、N=1,000 时
0.47 ms、N=10,000（1 MB）时 **8.07 ms** —— 闸是 2 ms，过线点约 2,300 条消息 / 240 KiB。
形状判据（同样 1 MB，1 万节点 vs 1 节点）p50 差 12–13 倍（3,985 vs 338 µs）⇒ 成本跟**节点数**走；
1 MB 字符串整段 memcpy 只要 ~340 µs，本身就在闸线内。所以 piece tree 治的不是这里的瓶颈 ——
「两个都做」或「先做 piece tree」都是没看数字。

**反悔点**：某天出现单段 >5 MB 的正文，或 overlay 树落地后 N=10,000 的 p99 仍 >2 ms 且形状判据
翻到胖摆法那边，就重开 piece tree。判据已经写进 `delta_clone_cost_shape`，重跑一次比值会自己说出来，
不用凭感觉翻案。


## 2026-11-17 · 模块位置 `crates/<vendor>/<module>`，分层看清单不看路径

**决定**：目录只表达所有权（vendor），层写在 `docs/plugins.md` 的 `layer` 列，取值
`kernel` / `platform` / `app` / `dev`。所有判据的"内核层 / 应用层 / 要排除的夹具"都由
`scripts/layer-paths.sh` 从这一列算出来，**判据正文不写死模块名或目录名**。边界基线与
依赖允许边表只在本仓存在一份（`docs/boundary-baseline.txt` + `verify.sh` §4），spec 仓只留
指针。

**理由**：#14 之前同一个 crate 在不同判据里被三种写法点名，搬一次目录要改一遍判据；清单是
唯一可执行的真相，改名/搬家只动一行。`dev` 是给探针和夹具的第四个值——它是**信号源**
（哨兵要它命中），不是要放宽的对象，所以"减 dev 层"必须留下排除了哪些行的输出。

**反悔点**：出现「同一个模块同时属于两层」（例如一个 crate 既是平台又是夹具），或清单里
`layer` 列开始需要条件表达式 —— 说明四值不够，先改清单语义，别在判据里加特例。

## 2026-11-17 · 判据的排除必须可观测；关票前跑全量 verify

**决定**：凡是"排掉一些行再看是否为空"的判据，必须打印「排掉了 N 行，来自 <文件×次数>」并
断言 `N > 0`；凡是关票，必须跑一次**全量** `./scripts/verify.sh`，不是只跑自己那几条。

**理由**：排除会以两种方式骗人——路径拼错排掉 0 行（和排对了长得一样），或多写一个 `_`
少排一个文件（集合数字变了，看着像数据变）。不打印来源就分不清。而 `#18`（T2 拆包）关票时
只验了自己那几条，漏了 §4 依赖允许边表，导致 main 上至今红着两条——**一条红没人认领，就会
变成背景噪音**。

**反悔点**：某条判据的"排除量"本身不稳定（依赖环境、依赖网络）→ 那就不是排除，是环境依赖，
要改成 SKIP 并写明依赖什么；别为了 `N > 0` 去凑一个固定值。

---

## 2026-11-18 · `Session` 公开面从 5 改 6：建会话进 `Session`，不开第二条写通道

**决定**：`nous-durable::session::Session` 加第六个 async 方法 `create_conversation(req)`；
`POST /v1/sessions` 经它建会话，`DurableCommands` 只持一条 `Session`。判据
`tests/session.rs::session_public_face_is_exactly_the_a3_table` 的 `A3_METHODS` 从 5 条改 6 条，
理由在票面（#42）与本条同时签字。

**理由**：#42 起初为绕开「`Session` 公开面恰好五个方法」这条判据，在 `DurableCommands` 里
开了第二条裸 `Storage`（`create_storage`）。那不只是风格问题：裸 `Storage` 不挂
`ObserverRegistry`，建会话不广播任何帧，多客户端下别人看不到新会话。用架构迁就判据，
和禁掉的「单行豁免」是同一类东西。**建会话是写**（改库、要广播），和 `commit` / `fork`
同类，本就该走 `Session` 的同一把写锁与同一份 publication。请求/响应形状
（`CreateConversationRequest` / `CreatedConversation` / `ModelRef`）下沉到 durable 的
`session::commands`，端点层复用，不让 `Session` 的签名反向依赖 `nous-server`。

**反悔点**：如果 `create_conversation` 哪天退化成只写一条元数据、和 entry/task 提交
不共享同一个写者与观察者（即建会话不再需要广播帧），就把它从 `Session` 挪出去，
并把公开面判据改回 5 条 —— 同样要在这里签字、同时改票面，不许再偷偷开第二条通道。

---

## 验收修复 · `qrd3wh.sessions` 是 session 作用域单例：建会话合并、不新建

**决定**：session 作用域的 `{kind:"qrd3wh.sessions", scope:{kind:"session"}}` 地址只允许一份
在世化身。`create_conversation` / `rename_session` / `set_pin` 共用 `session::session_document`
的 `session_scope_document` + `upsert_session_document`（`find_document` → `materialize` → 一次
`DocumentChange`；只有一份都没有才 `DocumentCreate`）。每次只改自己管的那个键（`names` 的
一条 / `pins` / `marks`），整份旧值写回；rename 不再用 `{"names": ...}` 覆盖掉 pins/archived。

配置字段：`create_conversation` 不再写顶层 `config` —— 全仓 grep 没有读者，写进单例文档只会
给第二份会话制造覆盖与歧义（既没有 `configs` 的消费方，就不假装有）。端点层 201 回包仍原样
带出 `config` 的生效值；`GET /v1/sessions` 仍只读 `names` / `pins`，旧 fixture 兼容不受影响。

**理由**：storage 按地址保证当前化身唯一，第二次 `DocumentCreate` 直接 500
（`Document address already has a current incarnation`）。名字表本来就是整个 session 一份，
不是「每条会话一份」；`fork` 带名字时也走同一条 `merge_session_document` —— 分出来的是一条
新会话，不是新地址。若以后真有人读配置，按 id 建 `configs` map 并合并写，别回到顶层单键。

**反悔点**：若将来 12c 给会话配置正式落文档契约（例如新的 kind 或 conversation 作用域），
这里只保留 names/pins 的兼容读取，新配置写新文档；不要在 `qrd3wh.sessions` 里复活 `config`。

## 2026-11-18 · 存储分离 = 两个文件：`nous.db` 走自己的迁移链（#56）

**决定**：触发器与触发账（`triggers` / `fires`）进**第二个库** `nous.db`，由新 crate
`crates/Nous/Store`（`nous-store`，layer = `platform`）独占所有权；`durable.db` 一个字节都不碰。
store 的迁移链是**自己的**：版本表叫 `schema_version`、`CURRENT_VERSION = 1`，跟 durable 的
`durable_schema`（= 2）各走各的。依赖面上 `nous-store` **只依赖 `rusqlite`**，不依赖 `nous-durable`。

**理由**：触发器是**我们自己的插件**造出来的实体，pi 的语义层（session / entry / document /
submission / task）里不该存在这个概念 —— 就像 Magento 2 的「商品」存在 Magento 的库，而不是
PHP 运行时的类型表里。表放同一个文件也不是不行，但那样「谁的实体」就没有物理边界了：
durable 的迁移一改，触发器的数据跟着承担风险。两个文件把这条边界变成可判的（判据 1/2）。

**为什么只能「幂等 + 补偿」**：WAL 下 `ATTACH` 跨库事务**不原子**（SQLite 文档：只有非 WAL 才保证），
所以「一个事务写两个库」这条路不存在。顺序因此写死：① 先插 `fires(state='pending')`（唯一键
`(trigger_code, fire_at)` 去重）→ ② 再调 durable 的 `submit_message(requestId = trigger:<code>:<fire_at>)`
→ 成功 `done`，失败/崩溃留在 `pending`，超宽限期扫成 `orphaned` 后重放 ②（幂等，安全）。
**反过来写不安全**：先提交后记账会留下「durable 里有 entry、Nous 不知道谁触发的」。

**文件名还没定死**：本票不接线，`Store::open(path)` 只收路径，代码里不认任何文件名。
今天 `deploy.sh`（#52）把它部署的那个库叫 `nous.db`（= durable 的库）；接线那天得把两个名字
理顺（durable 的叫 `durable.db`、store 的叫 `nous.db`，或者 store 直接叫 `triggers.db`），
在那之前任何一边写死文件名都会让部署脚本说两件事。

**一处额外选择**：`reclaim` 也重放**已经** `orphaned` 的行（不只 `pending` 超期的）。只认 `pending`
会在「标了 orphaned、还没重放就崩了」那个窗口把一次触发永远丢掉 —— 重放是幂等的，多补一次比丢掉便宜。

**反悔点**：如果哪天要「一个事务同时写触发器与 entry」（例如触发器状态必须和消息严格一致），
那得先把两个库合成一个文件，并把这个 crate 并回 `durable` 的迁移链 —— 同时删掉判据 1/2/7，
票面签字；合并之后日志/审计的边界也要跟着重画。反方向（把 `reclaim` 收回成只认 `pending`）
可以随时做，只要调度循环自己记「已重放过」。

## 2026-11-18 · 判据改动：数据面入口从「唯一」改成「**可数的**」（#56）

**决定**：`verify.sh` 判据 5 的标题与实现从「数据面唯一入口」改成「数据面入口**可数**」。
入口集合 = `$K`（内核层）∪ `[package.metadata.nous] sqlite-entry = true` 的 crate（今天只有
`crates/Nous/Store`）。名单从 `cargo metadata` 读，脚本里不点名目录；每一条入口都必须出现在
「排掉了 N 行」的清单里（豁免规则活着才绿）。

**留痕（老规矩三行）**：

- **谁刀的**：用户，2026-11-18（#56 票面「依赖分离 = 两个库」），助理起草改动。
- **旧判据**：`$K` 之外不许出现 `rusqlite|Connection::open|.sqlite|PRAGMA|BEGIN IMMEDIATE`。
  单库时期这是对的，也因为只有 `durable` 一个库。
- **为什么改**：第二个库（`nous.db`）一落地，旧判据必然红 —— 而它红的原因**不是**代码错了，
  是判据把「只有一个数据面」写死成了「只能有一个入口」。要么这条判据挡住第二张票，要么
  有人图省事把触发器塞进 durable（正是本票要防的）。所以判据跟着改口径，而不是代码跟着判据走。

同时收窄了 `scripts/check-separation.sh` 判据 1 的 grep：票面写的是
`grep -rn "trigger|fires|plugin_snapshot" == 0`，但 `crates/Nous/Durable/src/harness/live.rs`
里有一个 pi 自己的字段 `trigger: CompactionReason`（压缩触发，跟我们无关）。照票面字面扫，
判据一落地就假红；要它绿就得去改 pi 的字段名 —— **判据不许指挥代码**。所以实际 pattern 是
`trigger_code|triggers|fires|plugin_snapshot|nous_store`，并用「同一 pattern 在 store 里必须命中
≥ 1 行」当正向对照（pattern 写错就红）。

**反悔点**：第三个数据面入口出现时（比如审计自己的库），**先问它该不该是
`sqlite-entry`**；如果三个以上入口让「数据面可数」失去意义，就把这条判据改成
「每个入口一个 crate、每个 crate 一行 metadata」的清单体检，别再靠 `$K ∪ metadata` 的并集。

---

## 2026-11-18 · 收口：判据 4e 的契约图扩边 + `NOUS_TOKEN_FILE` 真的读

**背景**：`#47`–`#56` 十张票全在 `integration/desk-connect` 上，`origin/main` 一条都没有。
收口前先在 integration 上跑全量判据，抓出两件事：

**① 判据 4e 那张 allow 表是旧的，而且 main 早就红着。** `origin/main` 上实测 4 条越界边
（`nous-server → nous-ai / nous-runtime / nous-sessions / nous-tools`），integration 上 5 条
（多一条 `nous-documents`，来自 `#48`）。也就是说 `#44/#49` 合进 main 那天起 4e 就在红，
只是没人跑。这不是 #56 造成的（它的提交没碰 `nous-server/Cargo.toml`）。

**决定：给 `nous-server` 扩边**，理由是它现在是**组装根**（拼 HTTP 面就必须摸到这些层）。
要守的是「内核层不依赖应用层」（判据 2），那条没动。**判据段落只有人能改**，这次由用户签字。

```rust
'nous-server': {'nous-durable','nous-wire','nous-telemetry',
                'nous-ai','nous-runtime','nous-sessions','nous-tools','nous-documents'}
```

**学到的**：判据红着没人看 = 判据不存在。`verify.sh` 的退出码必须在 CI 里，否则这类红会躺一个月。

**② `deploy/nous-app.service` 说 token 在 `/etc/nous/token`，代码却读 `$HOME/.config/nous/token`。**
`NOUS_TOKEN_FILE` 只写在 unit 里，`auth.rs` 从来没读过。真部署的后果：`deploy.sh --rotate-token`
轮转的钥匙**根本没生效**，进程按"没有 token"回环放行 —— 认证静默失效。
（这个洞是被 `#51` 的 faux 测试抓出来的：它在我这台机器上 401，因为 `/root/.config/nous/token` 存在。）

**决定**：`auth::token_path()` = `NOUS_TOKEN_FILE` 优先，否则 `default_token_path()`。
`scripts/deploy.sh` 生成钥匙、unit 指路、代码只读 —— **三处一个路径，不许各猜一个**。
判据 `crates/Nous/Server/tests/token_path.rs`：`NOUS_TOKEN_FILE` 那把能用、`$HOME` 那把**不认**、
不带 header 401。负向哨兵验过（把 `token_path()` 换回 `default_token_path()` → 红）。

**反悔线**：如果哪天要做多把钥匙（按主体分权），先换 `auth.rs` 这一个文件，
别在 unit 里堆 `NOUS_TOKEN_FILE_2`。
## 2026-11-18 · `Session` 公开面 6 → 8：`mint_id` / `entries`（轮次要的两个原语）

**决定**：`Session` 加两个方法 —— `mint_id()`（取一个 entry/文档 id，随下一次 `commit` 落盘）和
`entries(conversation, limit)`（按 fork 链 + `head` 标记读历史，最老的在前）。
`tests/session.rs` 的 `A3_METHODS` 从 6 条改 8 条，签字在此。

**为什么**：轮次要两样东西，别处都拿不到 ——

- **id**：终态 assistant entry、`pi.live` 文档、每条 `pi.tool-result` 都有自己的 id，而这套 id
  必须由**同一个写者**发（`storage.mint_id` 在 `Session` 的锁里）。绕过去的唯一办法是应用层自己
  编号，那就是第二条写通道。
- **历史**：喂给模型的上下文必须包含 fork 祖先链上的 entry。按 id 硬扫
  （`for id in 1..100_000 { get_entry(id) }`，上一版交付就是这么写的）有两个后果：每轮最多
  10 万次加锁查询，且总条目超过 10 万之后**静默丢历史**。`Storage::scan_entries` 早就有正确实现，
  只是没从 `Session` 出去。

两条都是**读 / 取号**，不是写：写仍然只走 `commit`。

**反悔点**：如果哪天 `entries` 被用来做"窗口裁剪"（按 token 数截断），它就不再是薄封装 ——
那时该把裁剪放进单独的模块（`head` / 压缩），而不是让 `entries` 悄悄少返回几条。

## 2026-11-18 · 组装根的语义：解析不出 provider 就 503，不许"先受理再假装"

**决定**：`/v1/sessions/:id/messages` 的顺序是 **先解析 provider → 再受理 → 再 spawn 轮次**。
解析不出来（没配凭证、会话没有 `model`）返回 **503**，**不写 `pi.user` entry**。

**理由**：上一版交付把 `offline_provider()`（空脚本 faux）当生产 provider，`/messages` 里只有
`let _driver = runtime.driver.clone();` 一行 —— 受理照给 202，回复永远不会来。用户看到的是
"发出去了、没反应"，比直接报错难查一个量级。三种诚实做法里最容易做对的是**受理前就失败**：

- 409 不行：那不是状态冲突；
- 500 不行：我们没写错，是宿主没配；
- 503 = "现在起不来"，客户端该把入口灰掉，而不是重试到天黑。

配套的两条：

- `nous_sessions::turn::TurnHandle::faux` 是**离线一等公民**（生产装配走 `TurnHandle::new`），
  端到端判据靠它不联网地跑完整条链；
- `nous-server` 的库不依赖 `nous-ai`：句柄由 sessions 给，测试通过 `TurnFactory` 接缝注入 faux。
  `scripts/verify.sh` 4e 的依赖表**只算 normal/build 边**（dev 边不进产物），否则"给端点写一条
  端到端判据"和"依赖方向判据"会互相打死。

**反悔点**：如果哪天需要"离线/回放模式"给用户选（比如没有凭证时用 faux 演示），那就得**显式**
打开一个开关并在 `/v1/capabilities` 里声明 `provider: "offline"` —— 绝不能是默认行为。

## 2026-11-18 · capabilities 的 `name` 强制等于清单的 `module` 列

**决定**：`GET /v1/capabilities` 的 `modules[].name` **逐字**用 `docs/plugins.md` 的 `module` 列
（`ext` 就是 `ext`，不是 `extensions`）。`enabled` = **清单 ∩ 代码**：清单关掉 → `disabled_by_manifest`、
清单开但没实现 → `not_implemented`、冻结 → `frozen`、两者都有 → `enabled:true` + `endpoints`。
`reason` 是 `{code, message}`，`code` 四值封闭，**客户端只许按 `code` 分支**。

**为什么**：`AGENTS.md` 说"NOUS 不是代码，是一张清单"。表管**装什么**、注册表管**有哪些端点**，
capabilities 是交集 —— 这正是"一个发行版 = 一张清单"能被客户端看见的那一面。名字一旦各起一套
（表里 `ext`、协议里 `extensions`），两边迟早各按自己的叫法写分支，那就是两套真相的起点。
代价是：**新增功能面必须先加表行，再写端点**（不许先出端点后补行 —— `#46` 就是对着记忆里的
端点表开的票，票面数字本身是错的）。

**落地**：`#47` 的 11 个 `name` 已在 `docs/plugins.md` 补齐 8 行（`documents` `presets` `skills`
`archive` `combos` `triggers` `device` `selection`）。UI 文案（"扩展"）不算名字。

**反悔点**：如果哪天同一个端点族要按租户/发行版给不同名字，那就说明 `name` 被当成显示名用了 ——
那时该在响应里加 `label` 字段，不是让 `name` 变。

## 2026-11-18 · 文档双语 = **单文件两段**；API 章节是**生成物**

**决定**：每个插件（= 一个 crate）带 `plugin.toml`（清单）与一份 md；md **同一个文件里**中文在上、
英文在下，顶部两个锚点 `[中文](#zh) · [English](#en)`。`## 3 清单` 与 `## 4 API` 两章由
`scripts/gen-plugin-docs.sh` 从注册表（`/v1/_routes`）+ `plugin.toml` **生成**，其余章节手写。

**为什么不拆成两个文件**：`README.md` / `README.zh.md` 那种写法，**必然只更新一份** —— 这不是洁癖，
是稳赔：改代码的人只改一半，半年后两份文档说的是两套东西。单文件两段至少让"改一处"是默认行为。

**为什么 API 表必须生成**：「文档里有这个端点、实际没有」**比没有文档更坏** —— 读文档的人（尤其 agent）
会照着做，然后撞一个不存在的接口。这跟 `#47`/`#48` 里「capabilities 的 endpoints 由注册表生成、
不许手抄字面量」是同一条规矩，只是延伸到文档。

**为什么新格式双语起步、旧文档按需迁移**：`docs/` 几十份全是中文。一次性全译，译完代码一动就开始过期，
而"过期译文"比"没有译文"更容易骗人（读的人以为权威）。

**落地**：`#55`（`plugin.toml` × 15 + 校验脚本 + 模板）；`## 4 API` 的生成器在 `#48` 的 `_routes`
落地之后单独接（在那之前第 4 章只写一行「待生成」，**禁止手写占位表格**）。

**反悔点**：如果哪天要给文档做站（点一下切语言），源文件**仍然是这一份**；生成 HTML 时再拆。
一旦发现有人开了第二个语言文件，就地合并回单文件，别两边并行。

## 2026-11-18 · 存储分离：**两个 SQLite 文件**，Nous 的东西不进 pi 的库

**决定**：两个文件、两个域，各自一条迁移链。

```
/var/lib/nous/
  durable.db   ← pi 的地盘：session / entry / document / submission / task（语义照抄上游，不加我们的概念）
  nous.db      ← Nous 的地盘：triggers / fires / plugin 清单快照 / 审计
  logs/*.jsonl ← 观测日志：只追加、按天轮转（不进任何库）
```

**为什么**（原话保留）：触发器是**我们自己开发的插件**造出来的东西，跟 pi 无关。就像 Magento 2 里
「商品」是 Magento 的实体、存在 Magento 的库 —— 触发器是 Nous 的实体，存在 Nous 的库。
pi durable 眼里**不该存在**触发器这个概念。分清楚域，才好维护、好扩展；将来 Nous 侧真要换 MySQL，
只换那一半，pi 那半边一动不动。

**为什么不 MySQL**：不是因为占资源（用户明确说不在乎），是因为**对当前形态没有收益**、且会把
`#52` 的整套"一个文件"设计（备份 / 回退 / schema 闸门）拆成两套运维动作。
日志也不是 MySQL 的活（行存 + 二级索引写放大）。

**技术硬事实（决定实现方式）**：SQLite 的 `ATTACH` 跨库事务原子**仅在非 WAL 时成立**，而我们是 WAL
（`storage/mod.rs:59`）。所以「一个事务同时写两个库」**这条路不存在**。跨库只能靠**幂等 + 补偿**。

**四条铁律**：
1. **独立迁移链**：`nous.db` 自己的 `CURRENT_VERSION`，与 durable 的 `2` 各走各的。
2. **单向依赖**：Nous 侧可以调 pi 的提交接口；**pi 侧永远不知道 Nous 侧存在**（不 import、不反向 ATTACH、不跨库 JOIN）。
3. **跨库只有一处，顺序写死**：先写 `nous.db` 的 `fires(trigger_code, fire_at)`（唯一键，天然去重），
   再调 `submit_message(requestId = trigger:<code>:<fireAt>)`；第二步失败留 `orphaned`，补偿扫描重放（幂等，安全）。
   **反过来写不安全**：会留下"durable 有条 entry、Nous 不知道谁触发的"。
4. **第二个写者要签字**：Nous 侧有自己的连接、自己的 `Storage` 语义，这是**明确允许**的第二写通道
   （跟 `#38`/`#42` 的处理方式一致：签字而不是绕），但它**只写 `nous.db`**，一个字节不碰 `durable.db`。

**命名**：`#52` 原来的 `nous.db`（实指 durable）改叫 `durable.db`，Nous 自己的才叫 `nous.db`。
「`nous.db` 里放的是 Nous 自己的东西」一眼就懂，省掉以后每一次误读。

**反悔点**（任一触发就重开）：① 出现第二个**进程**写库；② 单个库 > 10 GB 或写事务 p99 > 50ms（实测）；
③ 要跨多台机器**共享写**（不是多点读）。到那天**先换 Nous 侧那一个库**，durable 最后才动。

---

## 2026-11-18 · 收口合并：`#44` 存在**两份实现**，取 integration 那份

**事实**：`crates/Nous/Sessions` / `server` 在两条线上各被写了一遍 —— `main` 上的 `63f476a`
与 `integration/desk-connect` 上的 `f7e1ed5`。同一个目录、同一个目的、不同实现（`turn.rs` 各自
300+ 行），所以两边合并时每一处都是「添加/添加」冲突，`git` 没法替我们选。

**决定：整个 `crates/` 取 integration 那份**。理由不是谁写得好，而是 integration 是**十张票
一起跑绿**的那条线（`verify.sh` 55 条全绿、`cargo test --workspace` 1134 条全绿）；
main 那份只被 #44 一张票验过，合并进十票的实现里没人验过。

**代价（写清，别装作没有）**：main 那份的**时钟注入**（`sessions/src/clock.rs` + `with_clock`）没保留，
integration 用 `chrono_millis` 直接取时间。也就意味着 `nous-sessions` 那一层暂时无法用假时钟穷举测。
**这条列成待办**：把时钟注入补回 sessions（一个 `Clock` trait + 一处注入 + 一条判据），
不做就会在某次"时间相关 bug"上付出比现在更贵的代价。

**同时删掉的两个文件**：`crates/Nous/Server/tests/turn_end_to_end.rs`、`crates/Nous/Sessions/src/clock.rs`
—— 它们测/提供的是**已经不存在的 API**（`TurnHandle` / `TurnFactory`），留着会编译不过。
端到端覆盖没丢：integration 自己那份 `sessions/tests/turn_end_to_end.rs` 还在。

**反悔点**：如果哪天发现 integration 那份 #44 缺了 main 那份的某个能力（例如历史重放 `load_history`），
用 `git show 63f476a:crates/Nous/Sessions/src/turn.rs` 取回来当参照 —— 两份都还在 git 里，没有真丢。

---

## 2026-11-18 · 两个库的文件名定稿：`nous.db`（durable）+ `nous-plugins.db`（store）

`#56` 那条「存储分离」留了一句**文件名还没定死**，今天定掉，理由如下：

- **durable 的库继续叫 `nous.db`**：真机上已经在跑，而且 `deploy.sh` / 备份 manifest / `--check` /
  `--active-tasks` / 升级闸门全都引用这个名字。改名 = 数据迁移 + 备份链断一次，换不到任何好处。
- **store 的库改叫 `nous-plugins.db`**（原来是 `trigger-core.db`）：这张库的所有者是
  `nous-store`（插件侧），触发只是它**第一个住户**；往后审计、别的插件数据还进这张库。
  **名字跟所有者走，不跟第一个用户走** —— 叫 `triggers` 的话第二个住户落地就得再改一次名，
  而改数据文件名是迁移，不是重命名。
- **环境变量与文件名同字**：`NOUS_PLUGINS_DB` / `nous-plugins.db`（原来 `NOUS_TRIGGER_DB`）。
  一条规则，少一次「变量叫 A、文件叫 B」的对照。

**落地面**：`crates/Nous/Server/src/main.rs` 的默认路径与变量名、`scripts/deploy-check.sh`
判据 12 的白名单（两个库都认，清单外任何文件仍然红）。

**反悔点**：如果哪天要「一个插件一个库」（真隔离），那是把 `nous-plugins.db` 拆成
`plugins/<module>.db`，判据 12 的白名单改成扫目录；别一个个加白名单条目 —— 那会变成
「数据目录里有什么都不奇怪」。

---

## 2026-11-18 · 旧面板下线完成（①–⑤），`content/` 从仓库移除

当初那条 ①–⑤ 的第 ⑤ 步写的是「只删壳、**保留 `content/`**」，前提是**引擎当时就住在
`content/new1/map/qrd3wh/`**（Node 版）。今天这个前提没了：引擎换成 `nous-app`（Rust，
`/opt/nous-app/current/nous-app`，数据 `/var/lib/nous/nous.db`），`content/` 只剩旧面板自己读。

所以按 ①–⑤ 做完最后两步：

1. **归档**：`/var/backups/nous-panel/content-20261118T094929Z.tar.gz`（6.2 MB，含
   `qrd3wh/data/agent.sqlite` 等旧引擎数据）。
2. **停用**：`systemctl stop + disable nous-panel`（unit 文件**保留**在原地，随时可回）；
   4790 不再监听，`nous-app` 全程 active 未受影响。
3. **移出仓库**：`content/`（8.1 MB、316 个文件）从版本控制里删除。**不是抹掉历史** ——
   任何一个 RFC 之前的提交里都还在。

**顺带**：GitHub 的语言占比此前是 Rust 71% / JS 18% / HTML 5%，因为按字节算 `content/` 比
Rust 还大。删掉之后这个仓就是它实际的样子（Rust 为主）。`.gitattributes` 里那条
`content/** linguist-vendored` 一起删了 —— 不删文件只把它标成「不算」是自欺。

**反悔点**：旧引擎的历史会话如果要迁进 `nous.db`，从那个 tar 里取 `agent.sqlite`
（`fixtures/agent.small.sqlite` 就是它的抽样）。别从 git 历史里翻 `content/` —— 那只是同一份。

---

## 2026-11-18 · tag 改用语义化版本，与 `Cargo.toml` 同源

**决定**：从这一版起 tag 用 `vMAJOR.MINOR.PATCH`（今天打的是 **`v0.1.0`**），**不再新增**日期编号的 tag。
旧的 `v2026.11.14` 留着当历史，不改名、不删。

**理由**：日期 tag 说得出「哪一天」，说不出「能不能升级」——`deploy.sh` 判幂等、`--check` 比 schema、
客户端显示版本，靠的都是**可比大小**的版本号。两套编号并存 = 两处真相，同一个提交有两个名字，
迟早有一天要回答「v2026.11.18 和 v0.2.0 哪个新」。

**唯一真相**：tag 的版本 == `Cargo.toml` 的 `[workspace.package] version` == `nous-app --version` 里那个。
升版本就三处一起动，tag 只打在这一个数上。

**反悔点**：真要按日期发（像发行版那样每天一版），就把 `Cargo.toml` 的版本也改成日期串 ——
**只许有一套**，别一边 semver 一边日期。

---

## 2026-11-18 · 绑非回环（0.0.0.0:4789）：Desk 永远不和 Nous 同机

**决定**：`deploy/nous-app.service` 的 `NOUS_LISTEN` 从 `127.0.0.1:4789` 改成 **`0.0.0.0:4789`**。

**理由**：这条从一开始就是计划里写死的先后顺序 ——「改 0.0.0.0 是 `#50` 落地 + Desk `#8` 注入
header 之后的**显式动作**」。今天两个前置都到位了：

- `#50`：Bearer token + 非回环必须有 token（`refuse: no-token-on-non-loopback`，退出码 78）；
- Desk `#8`：token 一处注入、capabilities gate 已合入。

**判据 9b 的口径跟着换**（旧口径是「#50 前不许 0.0.0.0」，今天变成「绑非回环就必须有钥匙」）：

- 静态（`verify.sh`）：unit 里 `NOUS_LISTEN=0.0.0.0:4789` 与 `NOUS_TOKEN_FILE=/etc/nous/token`
  **必须成对出现**，缺一个就红。
- 部署前（`deploy.sh`）：同样成对检查，缺了直接拒绝部署（不等进程起来才 refuse）。
- 运行时（`deploy-check.sh`）：用**局域网地址**打一次，未认证必须 **401**，token 文件必须在。
  只听回环时跳过裸奔检查（回环本来就不需要钥匙）。

**实测**（从另一台机器打 `192.168.1.7:4789`）：不带 token → 401；错 token → 401；正确 token → 200；
`/health` → 404；`capabilities` 正常返回。

**另外修掉一个部署链的坑**：`deploy.sh` 的幂等判据原来只看**二进制 sha**，于是「只改 unit
（比如这次改监听地址）」会被判成"同 sha 已部署"直接退出，配置改动静默不生效。现在幂等 =
产物 + unit 两样都一样。

**反悔点**：回到只绑回环，就是改这一行 + 把判据 9b 的口径改回来；如果要做「只允许指定网段」，
别在应用层加白名单（那会变成第二套认证），交给 nftables/防火墙。

---

## 2026-11-24 · 客户端不留「模块名 → 中文名」对照表（模块名只有一处真相）

**现象**：NousDesk 的 `capability.rs` 里有一张 `模块名 → 中文` 的表（`stats` → 「数据监控」）。
引擎的 `/v1/capabilities` 只给 `{name, enabled}` —— 中文名是客户端自己存的第二份名字。
加一个新插件，客户端不改就显示半中半英；改了就是两处漂。

**决定**：客户端只显示**引擎报的英文模块名**，不存任何模块名常量、不做任何名字映射：
引擎报什么就显示什么，新插件自动出现在「关于 → 插件」列表里。中文只准活在模块自己的
`README.md`（规则 7）与 `docs/plugins.md` 的描述列里 —— 那是散文，不是名字的第二份拷贝。
Magento 2 同理：模块名永远是 `Magento_Catalog`，中文在 `i18n/zh_Hans.csv`。

> 注意区分两类中文：**页面名**（Desk 左列的「数据监控」「会话」）是客户端自己的导航，留着；
> **模块名**才是本决定要收掉的东西。

**理由**：这条用户只有一个（本人），看得懂 `stats`；两套名字的唯一收益（"给非开发者解释"）
不存在，成本（每加一个插件改两处、必然漂）一直在。

**反悔点**：哪天真的面向非开发者发行，**不许**把常量表加回客户端，而是走 i18n
（`i18n/zh_Hans.<csv|json>`，缺失回退英文），并且翻译文件的 key 就是模块名；
那时客户端仍是"英文名 + 可缺的翻译"，不是第二套名字。

---

## 2026-11-24 · `plugin.toml` 的 `version` 与发行版号**解绑**（推翻 2026-11-18 第 2 点）

**现象**：14 个插件的版本号永远是同一个数 —— 因为 `check-plugins.sh` 要求
`plugin.toml.version == Cargo.toml.version`，而 `Cargo.toml` 用的是 `version.workspace = true`。
一个仓一个号，机器上就再也不会出现「这个模块上次动是哪一版」。

**决定**：插件版本是**这个插件自己的** semver，独立演进。判据只剩两条机械规则
（合法 `X.Y.Z`、不比 `git show HEAD:` 里的低 = 只增不减）；跨度要求写进
`docs/plugins.md` 规则 8（端点契约 → minor，实现/文档 → patch）。
Magento 2 的模块也是各走各的版本线，根仓不压一个数 —— 这条是往 Magento 2 靠，不是背离。

**反悔点**：若某个插件真要独立发包（crates.io / 单独 tag / 客户端按版本协商能力），
现在的「不倒退」就不够了，要换成「发布记录逐条对得上」；那时判据改成读
`plugin.toml` 的 changelog 段，而不是比 HEAD。

---

## 2026-11-18 · tag 版本步长：默认 **+0.0.1**（patch 加一），除非用户另行说明

**规则**：每次打 tag，版本号默认 **patch +1**（`0.1.0` → `0.1.1` → `0.1.2` …），
不自动升 minor/major —— **升 minor/major 必须用户明确说**。

**一处真相，三处同步**（缺一处就红，`check-plugins.sh` 会拦）：

1. 根 `Cargo.toml` 的 `[workspace.package] version`
2. 17 个 `crates/*/*/plugin.toml` 的 `version`（构建期校验：必须等于第 1 项）
3. `git tag v<版本>` —— tag 只打在这一个数上

**顺带修掉一处两处真相**：`crates/Nous/ExtSdk/Cargo.toml` 是唯一一个把版本写成字面量的 crate
（其他都是 `version.workspace = true`）。升版本时它不会跟着动，`check-plugins.sh` 立刻报
`ext-sdk: version='0.1.1'（Cargo.toml 是 '0.1.0'）`。改成 workspace 继承 —— 外部消费者要的
是**一个能验的版本号**，不是「每个 crate 自己记一份」。

**反悔点**：如果 ext-sdk 真要独立发布（crates.io），它就得有自己的版本线；那时候
`check-plugins.sh` 的这条校验要改成「允许 `[package] publish = true` 的 crate 自持版本」，
而不是现在的一律相等。
## 2026-11-19（JoeWest9966 定的）· 旧面板的壳子退场：删 `server/` / `templates/` / Node 构建配置 / 旧 unit

**决定**：从编码仓删掉旧面板剩下的全部壳子：`server/*.ts` + `server/blank.mjs`（10 个文件）、
`templates/{agent-block,conversations,models}/`（10 个文件）、`vite.config.ts`、`tsconfig.json`、
`package.json` / `package-lock.json`、`.env.example`、`deploy/nous-panel.service`。
`.gitignore` 里的 `content/**/*.sqlite-shm` / `-wal` 两行**保留**，理由改成实话：主线上
`content/` 已于 2026-11-18 移出仓库（见上一条），这两行只对**本机 / j1900 上还没删的旧工作树**有用
—— 那儿跑着真 sqlite，去掉只会让边车变成 `??` 噪声。`fixtures/*.sqlite-wal` / `-shm` 同理。

**为什么现在能删**：前提有两条，都已经是事实 —— ① 引擎换成 Rust（`crates/Nous/*`，
`cargo test --workspace` 是唯一的"做完了"定义）；② 面板下线，`vite preview` 不再被任何
systemd unit 拉起，`NOUS_HOST` 全仓 0 处读取。这些文件不参与 cargo 构建、不被任何 Rust
代码读，只占着名字让新人（和 agent）以为 `server/` 里还有 `/v1` 的实现、`templates/` 里还有
模板、`package.json` 里还有构建脚本。删掉它们是把"仓里有什么"和"系统是什么"对齐，
不是顺手清垃圾。

**怎么确认不是巧合**：正反两个方向都试过（issue #59 判据 5）。反向哨兵：临时留回
`tsconfig.json` 再删，CI 判据不变红 —— 说明没人读它；正向哨兵：把 `server/tree.ts` 挪进
`crates/Nous/Server/src/`，CI 也不变红 —— 说明它本来就不参与编译。两个方向都确认
"删了没影响"不是因为测试瞎了。

**判据**：`git ls-files` 里上述路径 0 条；`cargo metadata --no-deps` 的 workspace members
仍是 23；`./scripts/verify.sh` 56 ✓、`./scripts/check-plugins.sh` `checked=17 mismatched=0`；
`git grep -nE "vite|tsconfig|nous-panel\.service" -- ':!docs' ':!*.md'` 的旧壳引用零命中
（`crates/Nous/Tools/shell_output.rs` 里的 `vite v6.4.3` 是日志清洗的**测试样本**；
`vendor/pi-env-daemon` 的 `tsconfig.build.json` 是 vendor 自己的构建配置；
以及 `invite` 里的 `vite` 子串误命中 —— 三处都与旧壳无关）。
**判据 4 的口径据此收窄**：判的是「旧壳的**路径**还有没有人引用」，不是「文件里出现过 `vite` 这个词」，
所以按路径名匹配（`vite\.config\.ts` / `tsconfig\.json` / `nous-panel\.service`），
并排除 `vendor`（第三方树）、`:!docs`、`:!*.md`。

**反悔点**：要回旧面板 —— unit 在 j1900 的 `/etc/systemd/system/nous-panel.service` 原地留着
（本票只删编码仓那份副本），代码和配置在 git 历史里（`git show HEAD~1:server/api.ts` 之类），
`npm ci` 照 `package-lock.json` 的旧内容还原依赖（本票提交 `abf1c0a`，用
`git show abf1c0a^:server/api.ts` 之类内容寻址的写法，不要用会随提交漂移的 `HEAD~1`）。
真要恢复之前先回答一个问题：
恢复的是面板本身，还是只是想找某个旧实现做参照？后者直接从历史读，不用把壳子请回来。

## 2026-11-20（票 #65）· device 从 server 里长成插件：编目有来源，默认模型有写者

**决定**：把 `meta.rs` 的 device/machines/models 段和 `machines.rs` / `models.rs` 搬进新插件
`crates/Nous/Device`（app 层，`nous-device`）；`server → device` 单向依赖，device 不认识 server。
`/v1/models` 的来源优先级是「装配注入的编目（faux 验收 / 快照测试）> `NOUS_MODELS` 内联 >
`NOUS_MODELS_FILE` 文件 > 诚实空表 + `catalog.state="missing"`」。
`PUT /v1/default` 只写文件编目（临时文件 + rename，先校验模型在 items 里），内联编目没有可写路径 → 400。

**为什么**：旧 `/v1/models` 永远 `{default:null, items:[]}` 而 `models.rs` 注释说「宿主会填」——
本仓里没有宿主，空表是死的。给它文件与内联两个来源 + 可诊断的 `catalog` 块，才让「没编目」
从「忘了填」变成一条能贴进 issue 的事实。默认模型必须能写回，且不许写一个 items 之外的
模型（写假模型比不写更坏）。机器编目同样：`NOUS_MACHINES_FILE` 优先，内置两台只是退化兜底。

**反悔点**：真接上远端 provider 编目（Anthropic/OpenAI）时，把来源换成「远端拉取 + 本地缓存」，
`catalog.source` 加一个 `"remote"` 值、`PUT /v1/default` 改为写缓存那一份；`state/source/path`
三字段的形状和「missing 就是诚实空表」不改。faux 注入优先是验收模式的特例，真 provider
装配不该再注入 catalog —— 否则 `NOUS_MODELS_FILE` 会被静默吞掉。

## 2026-11-20 · 四条私库路径的默认值回到 TS 版，缺目录不等于不知道在哪（#63）

**症状**：Desk 的资源页三处全 0；`/v1/skills` / `/v1/prompts` 回 `root: null`，
j1900 上其实还留着 940K 的技能副本。插件机制在跑，内容进不来 —— null 把
"没装" 和 "不知道数据根在哪" 混成同一个形状。

**决定**：变量名和默认值照 `Nous-ts` `server.js:77-83` 净移植，四个入口收进
`crates/Nous/Env/src/content.rs` 一处解析；旧变量名删除、不做兼容（查过没有任何
部署设过）。`root` 从此恒为字符串，目录在不在由 `present` 说；`missing` 只在
`present=false` 给一句人话。服务只读：不建目录、不写、不 spawn —— 写回是
`skills-admin` / `presets-admin` 的事。模板数据根走 `NOUS_PRESETS`，与 #60 的
端点实现共用，不再写死别的目录。

**为什么不做双名兼容**：一个路径只能有一个来源。同时认新旧两个名字，迟早会出现
"unit 设了旧的、代码读新的"却都显示绿的假象；而迁移成本此刻为零。

**反悔点**：只有在确认有部署真的设了旧变量名时才加兼容层 —— 那时候必须让两个
变量同时可读、且有一处判据断言"两者同时给出时谁赢"，不许默默 fallback。

## 2026-11-20 · 远端编目刷新失败留旧表，密钥只在内存（#79）

**症状**：TS 版靠 `NW_BASE/NW_TOKEN` 自动拉编目，Rust 侧 `/v1/models` 靠手填文件；
模型表要么空、要么是人肉维护的过期副本。`POST /v1/catalog/refresh` 缺失意味着密钥轮换后
只能重启进程。

**决定**：`NOUS_CATALOG_BASE` + `NOUS_CATALOG_TOKEN` 拉 `{base}/models.json`，成功原子写
`NOUS_MODELS_FILE`（无该变量则默认路径），回 `{default, items, fetchedAt}`；失败回 200 +
`error`，items 保持上一份（内存优先、否则从文件读回），不清空。token 只以 Bearer 头在内存里
过一手，不进缓存文件、不进日志、不进 HTTP 响应。诊断块从 `catalog: null` 变成 device 自己
交代的 `{state, source, path, fetchedAt, error}`。

**为什么**：失败时清空表等于把「这次没拉到」误报成「上游一个模型都没有」——客户端会据此
把模型选择整个抹掉，比旧表过期更坏。token 落盘一次就再也不能靠「别看那个文件」收回。

**反悔点**：若远端返回的是 TS 版 `/api/model?models=full` 的 envelope（`{ok, data.models}`），
在 `refresh_with_client` 里加一层展开即可；当前票面写的是 `models.json` 一类结构，不在这里
猜方言。若将来要支持多远端源，`source` 要从 `Option<&'static str>` 换成枚举/字符串，
判据要跟着加一条并列来源优先级。
## 2026-11-20 · #86 盘面形态：文档真相留在 `documents`，树语义另立实现票（已被 2026-11-21 #90 取代）

**决定**：v1 的文档真相继续是数据库里的 `documents`（`kind` / `section` / `name` + base/delta
修订），**不复活** `content/<board>/tree.json` 与 `content/<board>/map/<node>/*.md` 这套文件形态，
回收站也进数据库而不是 `.trash/`。TS 时代的「一个节点 = 一个文件夹」在 v1 里没有对应物：
`GLOSSARY.md` 已写明「块」这个概念消失，一个块要么是扩展、要么是内容、要么被删；
`#59` 又把 `content/` 移出仓库并归档，旧面板已停用（unit 留在 j1900 可回）。

**为什么**：`content/` 是旧面板自己读的那一层，引擎早已换成 `nous-app` + `/var/lib/nous/nous.db`。
再建第二套文件形态会让同一条文档有两个真相：一边是数据库文档（`#48` 的 12 条泛型端点，
`Desk#16` 已接），一边是盘上目录；而 `docs/decisions.md` 的两库分离已经把「谁是写者」钉死，
绑定资料只许有一处。树形结构不是非得用文件表达 —— 用 `documents` 的 `kind` 表达即可，
这只是投影形状的变化，不需要第二写通道。

**反悔点**：若出现下面任一事实，重开文件形态并先改 `wire.md` 与 `docs/plugins.md`：
① 用户要求文档能脱离 `nous-app` 直接用编辑器/git 管理、且必须看到真实目录；
② 需要把旧 `content/<board>/map/` 的文件夹结构原样迁进来（从 2026-11-18 的归档 tar 取）；
③ 数据库文档承受不了某个具体需求（如单文档 >512KB、需要 git diff/逐文件提交）。
反悔时先回答「数据库文档那 12 条端点怎么办」——过渡期只能双读单写，不许两个写者。

**后续开发票**：树 / 文件夹语义的契约、端点与迁移由 GitHub issue **#87**
（`documents`：盘面树/文件夹语义）实现，正文写明 `blocked_by #86`、与 Desk#16 / #69 的关系；
本票不写实现。

> **2026-11-21 #90 复核**：本条的「文档真相留在 `documents`」与「#87 树语义」已被
> 下方「内容真相只有四个私库」那条取代（两条冲突时保留历史，以后者为当前决定）。

## 2026-11-20 · #86 节点锁：单用户场景不复活服务端锁

**决定**：v1 **不复活** `.nous/locks.json` + `audit.log` 的服务端节点锁，也不在 `/v1/*` 加
lock/unlock 端点。单用户桌面端的替代是**单用户 + 无并发写**：同一时刻只有一个客户端写
盘面，冲突交给文档修订（`base` / `delta` + 版本号）与 `409` 自然拒绝，不另起一套锁文件。

**为什么**：锁解决的是「多人同盘编辑防手滑」。v1 没有多人盘面：`nous-app` 是单用户进程，
`Desk#16` 接的是数据库文档，修订本身已有单写者边界；再加一套 `.nous/locks.json` 会多出
一个必须和数据库同事务的写者，违反「不为过判据开第二条写通道」。锁文件还不是租约 ——
进程崩了会留下陈旧锁，反而增加恢复路径。

**反悔点**：一旦出现**多人同盘编辑**（两个客户端同时改同一份盘面、或一台机器上多个用户
共享同一 `NOUS_DB`），或出现「合并冲突把用户内容弄丢」的具体事故，就必须重开：
届时加的是**带租约与心跳的服务端锁**（不是把 `locks.json` 搬回来），锁状态进 `decisions.md`
的新条目并配过期回收判据。

## 2026-11-20 · #86 反代：块进程的路由由 `ext` 承担，不另起 `/p/:board/:id/*`

**决定**：v1 **不复活** `/p/:board/:id/<任意>` 这条按 board/node 反代到块进程的 Node 宿主路由，
也不在 `nous-app` 里加第二套「按盘面节点路由到子进程」的实现。需要挂进程时走 `ext` 插件：
扩展由清单装载，按 `名牌`（`skill:<名>` / `prompt:<名>`）加入会话，通过 `接缝` 帧协议调用；
`#81` 负责把这条运行时解冻（真清单 / 装载 / 熔断 / 热重载）。

**为什么**：TS 的反代绑在「块 = 目录兼进程单位」上，而 `GLOSSARY.md` 已定 v1 没有块的概念：
一个块要么是扩展、要么是内容、要么被删。反代同时引入未经鉴权的任意路径转发面（`/p/*`
不在 `wire.md` 的 `/v1/*` 契约里），与「客户端只转发 `/v1/*`」和 token 中间件覆盖全部端点的
现状冲突。`ext` 已经提供进程监管、熔断、帧协议与可观测状态，再起一条按 node 的路由就是
第二个进程面。

**反悔点**：若某个扩展确实需要 HTTP 入口（而不是帧协议），或出现必须按盘面节点寻址的
运行时（例如远端块进程、Desk 直接渲染块页面），重开时只能是 **`ext` 内部的一种传输适配**：
在 `/v1/extensions/{name}/proxy/*` 下按扩展名转发，沿用 token 与熔断、带路径白名单，
并先改 `wire.md`；不许恢复 `/p/:board/:id/*` 的裸反代。

## 2026-11-20 · #86 总账：恢复的是语义，不是旧宿主的形态

**决定**：`#69` 的恢复总账以「语义等价」判完成：盘面树 / 文件夹语义（**#87**）走 documents
的 `kind`，锁与反代的反悔条件分别写在上面三条里，`#81` 管扩展运行时。
`#86` 自身只产出决策与后续票号，不改 `.rs`、不改 `wire.md` 的端点形状。

**为什么**：TS 宿主是 Node 时代的形态（文件树 + 锁文件 + 反代），Rust 侧已经有数据库文档、
两库分离、`ext` 帧协议三个更窄的对应物。照搬形态会同时引入两套真相与第二个进程面，
照搬「不用」又会把能力从总账里抹掉。写成「语义在 #87/#81，形态不复活」两边都不丢。

**反悔点**：若 `#87` 的实现票证明 `documents` 的 `kind` 无法表达树（引用完整性、循环、
移动原子性三者有一样落不下去），就按上面第一条的反悔点重开文件形态，并同步改 `wire.md`、
`docs/plugins.md` 与 `GLOSSARY.md` 的「块」词条。

## 2026-11-20 · #64 purge 不删 record_ids（id 永不复用）

**决定**：`POST /v1/sessions/:id/purge` 的一次事务里删 conversations / entries / tasks /
submissions / documents / document_revisions 与该会话的 pins / unread 条目；**不删
`record_ids` 里这些 id 的行**，只写墓碑到 `qrd3wh.sessions`。

**为什么**：`record_ids` 是全库单调 id 的注册表（`storage/commit.rs` 用它拒绝重复铸造），
删掉这些行会让 `next_id` 下一次铸出同一个 id，撞上其它会话/文档里还活着的旧引用。票面列了
`record_ids`，但删它会破坏「id 一旦铸出永不复用」的硬规矩；墓碑让派生视图认得这条会话已死。

**反悔点**：若另票引入 id 命名空间（每段 id 带会话前缀，重铸不撞旧引用），可改成连
`record_ids` 一起删；那时必须同时改 `commit.rs` 的重复检查与本票的 purge 事务。

## 2026-11-21 · #73 的 PATCH 用 version 乐观锁，dispatcher 不自己起异步循环

**决定**：`PATCH /v1/triggers/{code}` 是稀疏覆盖（`schedule`/`params`/`enabled`），
请求体带当前 `version`，每次成功改动原子 `version+1`；可选 `requestId` 只回第一次回执。
调度侧只提供 `arm_next_tick(session, clock, …)`：把下一拍写成 durable 的 `sleeping` 任务行，
等待交给注入的 `Clock`。**现状（review #12 校正）**：`main.rs` 的 app 装配处已
`tokio::spawn(nous_dispatcher::run_dispatcher(...))` 常驻这条节拍（详见 2026-11-23 条）；
「生产进程何时拉起这条循环不在本票常驻产物里」是 #73 当时的范围说明，不是今天的进程形态。

**为什么**：`code` 是触发器身份，改它相当于把历史账本改挂到另一个商品上；库里的物理
触发器已经挡住，HTTP 不能留第二个入口。`version` 让 PATCH 和既有 `If-Match` PATCH 端点
同一口径；`requestId` 让网络重放不产生第二次定义变更。durable 的 `tasks` 表只存不跑，
把待办写成任务行而不是内存计时器，重启后才读得回「下一拍」；不自己写循环是 AGENTS.md
的铁律，也避免 app 层出现第二个时间源。

**反悔点**：若将来要在进程里常驻节拍，必须由新的装配票显式调用 `arm_next_tick` 并注入
生产 `Clock`，不得在 dispatcher 里藏 `tokio::time::interval`；若发现客户端需要整份替换
触发器定义，另开带 `If-Match` 的 PUT，不把 PATCH 悄悄改成覆盖语义。
## 2026-11-20 · #67 世代归档：独立 SQLite 文件（选项甲），不进 active 库

**决定**：`archive` 把会话闭包复印到活库同目录下的
`archives/gen-YYYYMMDD.db`（可配置目录由装配注入；测试走临时目录），源文件用 durable
自己的迁移链初始化并以**只读**方式取行；活库只写一个墓碑 `archived[id] =
{at,gen,purged:false}`。`restore{gen}` 从那份文件读回并写活库，抹掉墓碑；`purge`
必须先有墓碑。归档库**不进** durable 的迁移链、备份/`--check` 只认 `NOUS_DB` 那一份。
同日重复归档按会话 id 先清后写，不产生重复行。

**为什么**：归档的价值是「原件被撕了也能回来」；选项乙把复印件放在活库里，会跟活库
一起滚进备份、一起丢，正好丢掉这份价值。甲把 durable 的建表语句与读法复用为生成物
（`migrations()` 是唯一真相），代价只是一次按会话的闭包复制；不新增第二写者。

**反悔点**：若出现「归档库与活库 schema 分叉导致恢复失败」的实证（具体：同一份 generation
在新版 durable 的迁移链下打不开或丢行），或备份策略改成整目录快照且要求单文件可恢复，
就翻到选项乙（活库 `archived` 表 + generation 列，一次 v3 迁移）；翻的时候改本段、
`docs/storage.md`、`wire.md` 的 generation 语义与三条端点的存储实现，保留墓碑对外形状不变。
## 2026-11-20 · 变体绑定表落在私库根的 `data/` 下，不另设全局目录

**决定**：`skills` 用 `<NOUS_SKILLS>/data/skills.local.json`，`extend` 用
`<NOUS_EXTEND>/data/extensions.local.json`；表里只有 `{v:1, variants:{family:{id:{root,branch}}}}`。
**为什么**：TS 时代就是这个形状与位置；绑定是本地状态，不应进私库发布，也不该散在 `~` 里。
**反悔点**：若要把本地状态集中进 `/var/lib/nous/`，改 `repos::variant_tables_from_env` 一处即可；
现有表的 `root` 是绝对路径，搬家后要么迁移路径、要么重绑。

## 2026-11-21 · ext 运行时解冻：观测走运行时自己，不另造注册中心（#81）

**决定**：`GET /v1/extensions` 的清单直接投影 `nous_ext::Runtime` 持有的事实（清单、
进程 pid、状态机、错误），失败项也留一行；`POST /v1/extensions/reload` 打同一个实例的
`reload_all()`（扩展级 `reload` 的唯一入口）。server 只装配一次并读观测，不维护第二张表。
装配入口在 `main.rs`：源码根走 `nous_env::EXTEND`（#63 的四根之一），产物固定在根下
`artifacts/`，句柄只给 skills / prompts 的值（扩展拿到的是代读后的内容，不是路径）。

**为什么**：清单里的 `ext` 曾经 `frozen` 而代码完整在 —— 能力被藏起来不是没做。
再起一张 "extensions registry" 会跟运行时的状态机分叉（谁先看到崩溃、谁记 pid），
而且客户端会拿两张真相吵起来。`ext-probe` 的沙盒已经是同一形状（exts/ + artifacts/ +
句柄目录），照它装配比新发明一个数据目录安全。父进程退出兜底用 `PR_SET_PDEATHSIG`
（pre_exec 里装，另看一眼 ppid 关掉 spawn 竞态），与 kill/Drop 构成三级。

**反悔点**：若 #84 的管理面需要「装了但没启用 / 被禁用」这种配置态，不要往这个清单里塞
第二份状态：给 `Runtime` 加配置态并让 `state` 成为它的投影，先改 wire.md 再改代码。
若产物不放在源码根下（例如统一发行到 `/opt/nous-ext/`），只改 `assemble_extensions`
的 `artifacts_dir` 推导，不动清单形状。

## 2026-11-22 · 卸载是移动到垃圾站 + 删除名单，不是 git rm

**决定**：`POST /v1/extensions/uninstall` 把源码 `rename` 到 `data/extend-trash/<name>-<ms>/`，并在私库根写 `deleted-extensions.json`；scan 认名单跳过，install 从垃圾站最新一份装回。核心 `nous`/`skills`/`prompts` 一律 400。
**理由**：私库是 git pull 的；只删本地目录，下一次 pull 会把扩展复活。名单随私库发布，重启后仍生效；垃圾站在 data 下不随发布走，是 install 的回退来源。核心扩展是引擎自己装配的，删掉等于自残。
**反悔点**：若将来引入真正的包管理器（带 lockfile 与远端 registry），删除名单应当退役，改由 registry 声明已删除；那时 `deleted-extensions.json` 与 scan 的跳过分支一起删。
## 2026-11-22 · 触发器真删：账随定义一起销毁，行留 purged 墓碑占 code（#80）

**决定**：`POST /v1/triggers/{code}/purge` 先要求归档态，然后在一个事务里删光该 code 的
全部 `fires` 行，把 `triggers` 行标 `purged_at`（`deleted_at` 也填上），`code` 永不复用。
归档 / 捞回只翻墓碑、`version` 不动；整份改定义（PUT）才 +1。
**为什么**：触发器的定义只有 `triggers` 一行，不像会话另有 `gen-*.db` 复印件；留行只为
占住 code（requestId / actor.id / 审计都挂着它），账留成孤儿表没有任何读口。
**反悔点**：若将来要给已删触发器出审计报告，不能靠留 `fires`（它已删），得另开不可变
事件表并经签字 —— 那会是第二条写通道，先改 wire.md 再动库。

## 2026-11-23 · #73 常驻节拍在 app 装配处 spawn，零时钟判据限定调度逻辑

**决定**：`main.rs` 的 app 装配处 `tokio::spawn(nous_dispatcher::run_dispatcher(...))`，
注入 dispatcher 的 `RealClock` 与 `NOUS_DISPATCHER_INTERVAL_MS`（默认 60000）；令牌和
`Session::closed()` 都能让它收敛。dispatcher 暴露的 `RealClock` 是唯一的真实时钟实现，
`run_dispatcher` / `evaluate` / `arm_next_tick` 一律只认注入的 `Clock`，判据用 `ManualClock`。

**为什么**：#69 要「真实恢复」，只提供函数没人调用等于能力被藏起来。生产时钟总要有
一个地方实现；放在 dispatcher 的具名 `RealClock` 而不是让 server 自己读 `SystemTime`，
保持「调度逻辑零直接时钟」的判据能精确打在注入路径上，也让进程级判据真起 nous-app
就能验到 60s 节拍的可配置短间隔。

**反悔点**：若将来把节拍挪进专门的 daemon，不能复制一份时钟实现或再起第二条任务循环；
只把这一处 spawn 移到新入口，仍用同一个 `run_dispatcher`，并保留进程级判据。
## 2026-11-21 · #89 边界判据归位：搬 SQL，补基线，不放松判据

**决定**：presets 的回执/修订 SQL 与 stats 的插件库体检收进 `nous-store`
（`preset_receipt` / `append_preset_revision` / `quick_check`），app 层只调 API；
`rusqlite` 只留在 server / stats 的 dev-dependencies（判据自己开独立连接做正向哨兵）。
S8 词表 15 行逐行判定为 #72 template 与 #83 skills 的正当写面，按行附票号补基线；
spawn 集合 2→5，补 #78 的 env-ssh mux/remote 与 #75 的 repo git（都是 platform 层）。
§4e 图表改为脚本读 `docs/dependency-graph.toml`；阈值和断言未动。
**理由**：判据是唯一真相；红要么来自越界实现（搬走），要么来自基线漏收（补基线并写明票号），
不能靠放宽断言消红。`use rusqlite` 本身不改变 Cargo 依赖图——§1.1 看 normal 依赖、
§1.5 看源码，两条从不同源取数，哨兵要分别注入。
**反悔点**：若 #73 dispatcher / #84 ext-admin 之后又引入新的 `nous-*` 直接依赖，
只在 `docs/dependency-graph.toml` 与 `docs/streaming.md` §7 两处同步补边并重跑全量判据；
不许把新边塞进「排除项」或关掉 §4e。

## 2026-11-24 · review #10：幂等回执与变更同提交，失败整体回滚

**决定**：`PATCH /v1/triggers/{code}` 的定义变更与 `trigger_patch_receipts` 行放进
`Store::patch_with_receipt` 的同一 `BEGIN IMMEDIATE`；`PATCH /v1/combos` 先把回执原子写就位、
再替换 `preset.json`，任一步失败就删回执，盘面回到变更前的字节。**重放回第一次回执；
第一次整体失败时盘/库未变，重放按全新请求执行**（已写进 `wire.md`）。

**为什么**：旧顺序先改盘/库再记回执，回执写失败会让重放拿到 412（改已发生却说没发生），
或反过来留下假回执。把两件事绑成一个提交边界，不需要第二写者，也不改两库分离的顺序。

**反悔点**：若将来某个端点的变更跨库（durable + store）无法同提交，必须先在 `wire.md`
定义「变更与回执分离」的补偿协议（重放语义、412/200 的判定），再动代码；
不许用「先写回执」的盘上技巧掩盖跨库不一致。

## 2026-11-24 · review #4：归档的 generation 与墓碑不是同一次 durable 提交，用补偿代替

**决定**：generation 是独立 SQLite 文件、墓碑是活库里的文档写，两者**不在同一个 durable 事务**；
用严格的顺序 + 补偿达到"失败不留半截状态"：先写 `gen-*.db.tmp` → rename 就位 → 写墓碑提交；
generation 写失败就删临时文件（库未动），墓碑提交失败就删已就位的 generation。
restore 方向相反：闭包先写回活库，抹墓碑失败时**保留 generation**（那是恢复的唯一来源）。

**为什么**：durable 的提交框架（`StorageWrite` / seq / 文档 revision / 观察者广播）只认活库事务，
把跨文件的 generation 字节搬进同一事务要给 `Storage::commit` 开专门的 hook，等于为归档造第二套提交边界。
判据按"外部可见状态"判定：注入失败后库里 generations / archived 标记都不变、盘上无孤儿文件。

**反悔点**：若将来 generation 改成活库里的表（不再是独立文件），必须把复制闭包与墓碑并进
`Storage::commit` 的同一批写，并删掉这里的补偿分支；那时 `docs/storage.md` 的表数与迁移链一起改。

---

## 2026-11-21（JoeWest9966 拍板）· 取代 2026-11-20「#86 documents 为真相」：内容真相只有四个私库（#90）

**决定**：内容（模板 / 提示词 / 技能 / 扩展）的真相只有四个私库的文件（`#63` 的四个根、`#75` 的 repo 层）。
引擎里的 `documents`（数据库文档 + 泛型端点）在 v1 没有产品面，从发行面下线：`MANIFEST` / `ROUTES` /
`capabilities` 不再声明它，`wire.md` 只留「v1 不提供」，crate 保留在 workspace 但 `nous-server` 不再依赖。
桌面端同步删协议层与 12 条登记（Desk#16 关闭时写明）。

**为什么**：`#60` 的实现写明「盘是唯一真相」，`#72` 的 prompts 同样读私库文件。保留 `documents` 会让
同一批模板有两条修订链（`document_revisions` vs `presets_revisions`）和两个写通道；用户在私库里改内容、
能 git 回滚，引擎不持有第二份。

**取代范围**：2026-11-20 的 `#86 盘面形态` 中「文档真相留在 documents」与「#87 树语义」作废；
「锁不复活」「反代不复活」仍有效。

**反悔点**：出现下列事实时重开 documents 并先改 `wire.md`：① 没有 git 私库却要编辑内容
（便携包 / 只读介质）；② 引擎必须持有半成品草稿而私库里不能出现；③ 私库文件被外部改坏，
需要引擎侧第二副本恢复。反悔时先回答「两个写者谁签字」——只能双读单写，不许两条链同时写。

## 2026-11-22 · combos 只认 `Ultimate-Template` 一段

**选了**：`combos::SECTIONS` 从 `["Session-Template", "Ultimate-Template"]` 收窄成只剩
`Ultimate-Template`；传别的段一律 `400`（不静默返回空清单）。`session_names()` 不再走
`section_path`，改成直接扫 `<root>/Session-Template`（它是组合的**引用目标**，不是组合段）。

**为什么**：`Session-Template` 的条目是「开一条会话用什么」，没有触发器可言。以前两段都扫，
结果 5 条会话模板全带「这条没钉触发器；这条没钉会话模板」的假 `problem`、`enabled` 恒 false ——
一个从定义上就不可能是组合的东西被报成「组合坏了」。Desk 只在终极模板段画开关，所以界面上
看不到这堆噪音，但它会污染 API 消费者与将来的任何前端。

**反悔点**：如果会话模板真的要带「默认触发器」（比如新建会话时自动跑一次），先改 `wire.md`
把那段语义写清，再放开白名单 —— 放开的同时必须让 `problem` 能区分「不是组合」与「组合坏了」。

## 2026-11-22 · 资源仓管理面（三个编辑页）落在 server 翻译层，文件与 git 全部复用 `nous-repo`

**决定**：`/v1/{skills,prompts,extensions}/{files,file,create,publish}` 由
`crates/Nous/Server/src/resource_admin.rs` 做 HTTP ↔ 盘面翻译（三仓共用一副骨架），
不新建 `library-skill-admin` crate；文件读写 / etag 撞闸 / 提交 / push
一律走 `nous_repo::Repo`（`/v1/repos/skills/*` 的同一套）。publish 先问 `pending()` 拿
dirty 路径再 `commit()`，不自己拼 `git add`。

**为什么**：`skills-admin` 那张表行剩的是「装/卸/variant」，编辑页要的四件事只是把既有
`repo` 能力按条目目录切片；另建 crate 会造第二套路径校验与第二个 git 调用面
（`AGENTS.md` 红线：`nous-repo` 是唯一的 git 进程调用面）。名字 / 路径规则沿用旧面板
`skills-api.js` 的 `checkName` / `resolveInside`，不发明第二套。

**反悔点**：出现「技能管理要走变体的独立 worktree / 独立分支」或「编辑页要的东西 repo 层
表达不了（例如目录级原子改名）」时，把写面提成 `library-skill-admin` crate，并在
`docs/plugins.md` 把该行从 `(待建)` 改成真 crate；那时 `skills` 模块只留只读投影。

## 2026-11-22 · 模板面回到 TS 内核同形，判定归 `nous-presets-admin`

**决定**：`/v1/presets` 的契约以 TS 内核（`presets.js` 750 + `presets-api.js` 947）为准：
`preset.json` 是**扁平**配置（`model` / `thinkingLevel` / `skills` / … 在顶层，不再包一层
`spec`），roster 回 `{ section, title, root, repo, presets, archived, categories }`，每行带
`spec` / `specError` / `tracked` / `dir` / `resolved`；段清单读 `<root>/sections.json`
（`manifest` / `checker` 决定 `preset.json` 还是 `ultimate.json`）。形状闸、引用解析、
名册投影落进新 crate `nous-presets-admin`（`docs/plugins.md` 里登记了很久的待建行），
server 只做 HTTP ↔ 盘面翻译。归档改成 TS 的**搬目录**（`<段>/<名>` ↔ `<段>/.archive/<名>`），
不再用 `archived.json`。

**为什么**：`#60`/Desk#11 把契约收窄成 13 条端点时，顺手把 `resolved` 与扁平 `spec` 丢了 ——
桌面端模板页因此画不出关系图，「开一条新对话」对引用失效的模板也照亮（判据没了）。
判定必须由引擎给（要查 skills / extensions / prompts / 模型编目，客户端查不了），所以
不是「客户端补算」，而是把 TS 时代的解析层归位。

**反悔点**：如果 `resolved` 的逐条查盘在 j1900 上成为 roster 的性能瓶颈（每段 N 条 × 4 个根），
先加按段缓存 + 写盘失效，别退化成「客户端自己算」。`sections.json` 若被证明是过度设计
（永远只有两段），可以退回目录名硬编码，但 `manifest` / `checker` 两列要保留在代码里的同一处。

## 2026-11-23 · 产物 triple 按架构收、隔离在非 root 下降级到 fd 表

**决定**：
1. `RuntimeConfig.host_triples` 默认给**同架构**的 `-musl` 与 `-gnu` 两条，别人架构照拒。
2. `spawn_one` 只在 `euid == 0` 时要求专用 uid；不是 root 就退到 fd 表 +
   `environ` 白名单，并打一行「uid 隔离不可用（宿主不是 root）」。

**为什么**：部署的内核是 `x86_64-unknown-linux-musl` 编的、跑在 `nous` 用户下。
`host_triples` 写死只认 `-gnu` 时，现成的静态扩展一个都装不上（`triple=…-musl` 被拒）；
就算 triple 放行，`pre_exec` 里的 `setuid(60001)` 也必然 EPERM，报出来是
`spawn: Operation not permitted`，看着像文件权限问题。两条都是「在 j1900 上真撞到」的。

**代价 / 反悔点**：非 root 宿主上扩展与内核同 uid，隔离只剩 fd 表与 `environ` ——
够挡「顺着 `/proc/self/fd` 写库」，挡不住「扩展自己去读别的文件」。要真 hardening 的做法是
给内核 `CAP_SETUID` 或改用 user namespace；那时把这段降级删掉、恢复「必须降权」即可。

**另一条**：句柄代读现在跳过 `.git` / `node_modules` / `target` / `artifacts`
（`handle::skipped_dir`）。不跳的话技能仓库的 `.git` 一动就是几 MB，
64 KiB 的句柄预算被它吃光，扩展拿到的 `files` 里一条 `SKILL.md` 都没有。
## 2026-11-23 · 元素库 = 第六套私库（不是 ext 插件），写一次提交一次

**决定**：旧面板 `k3skws` 的元素库（组 / 包）在 Rust 侧落成 `crates/Nous/Elements`
（app 层）+ 第六套私库 `NOUS_ELEMENTS`（默认 `/opt/Nous-Elements`）。盘上真相仍是
`groups/<id>.json` / `packages/<id>.json`，一份 JSON 一个元素；`/v1/elements*` 由
`server::elements` 只做 HTTP 翻译，写事务在 `nous-repo`：新增 `write_and_commit`
（一次持锁完成原子写 → 提交 → 尽力推）与 `find_request_id`（幂等回执）。同一个
`requestId` 只提交一次，重放回 `replay:true`、`commit:null`，一个字节都不写。

**为什么**：元素是**内容**，不是进程 —— `ext` 是「一扩展一进程 + 帧协议」，把一份 JSON
做成 ext 等于让它变成要编译、要监管的二进制；而旧面板的「块」这一层在 #49 已经砍了，
`content/` 块目录不是 Rust 侧的落点。做成第六套私库后，`/v1/repos/elements/*` 的文件面、
`pending` / `history` / 变体都不必重写，`capabilities` 由注册表自动带出。`write_and_commit`
放在 repo 层，是因为「唯一 git 进程调用面」必须在那一处；幂等靠提交信息里的
`Request-Id:` trailer，不引入第二个回执库（`nous.db` 是会话与触发器的事，元素库的历史
在 git 里，客户端重拉一次 `GET /v1/elements` 就是真相）。

**反悔点**：如果元素库真的需要「运行」（包里的 body 被注入会话或被执行），先看看是不是
该做成技能 / 提示词的内容（现有私库已覆盖那种用法），再考虑 ext；无论如何不要在
elements 里 spawn。若 `find_request_id` 的 1000 条窗口被证明不够（提交量远超预期），
改成按 trailer 建索引的本地缓存，窗口常量留在 `nous-repo`。

## 扩展的段进系统提示词：段名 `extensions`、entry id 先于模板/技能（2026-11-23）

**背景**：`runtime.render_turn` 之前只有 `ext-probe` 在调，轮次驱动器没调 —— 扩展跑得稳，
模型一个字看不到。现在 `routes.rs::messages` 组装轮次时调它。

**形状决定**：

- 段名 `extensions`（不复用 `prompts`）：模板/技能已经住在 `sections.prompts` 里，
  混在一起就分不清「哪段是扩展渲染的」，回放时也没法单独换。
- entry id `entry_id + 4`（模板/技能顺延到 `+5`）：段按 entry 顺序合并，扩展那条先合并
  → `nous` 扩展的 preamble 排在技能正文前面。反过来会得到「技能正文、然后 You are an agent
  inside Nous」这种前言后置的读法。
- `spawn_blocking` 里调 `render_turn_with`：它起线程等子进程（段预算 1s），占着异步执行器
  会让整个服务在这一秒里对其他请求变慢。
- **不按「有没有选中项」跳过**：`nous` 那条扩展产出的就是基础 preamble，它跟选中无关；
  跳过判据是「没装运行时」或「渲染出来是空串」。

**代价**：每轮多一次 `spawn_blocking` + 最多 1s 的段预算等待（并发取段、合计预算，实测
三个内置扩展常在 10ms 内回来）。

**反悔点**：哪天轮次要跑几十个扩展，1s 预算会让首 token 变慢 —— 那时把段渲染挪到
「会话创建时渲染一次、选中的东西变了才重渲」，而不是砍掉这条线。

## 2026-11-24 · 插件 README = 300 字人话；正文**不进二进制**，随产物发布

**决定**：每个插件 crate 带一份 `README.md`，中文 ≤300 汉字，只回答三件事 —— 它是什么 /
什么时候用 / 不负责什么（`docs/plugins.md` 规则 7，判据是 `check-plugins.sh` 的
`README_MISSING` / `README_TOO_LONG`）。桌面端「关于 → 插件」读的就是这份正文。

**它取代 2026-11-18「插件 md = 8 章双语 + 生成 API 表」那一版**：那份模板要求 8 章、双语、
API 表，与「300 字说清是什么」互斥；API 面已经由 `capabilities` 的六列 + `/v1/_routes`
覆盖，不需要在 README 里再抄一遍。旧的 8 章正文进 git 历史，模板 `docs/plugin-md-template.md`
已按新形状重写。

**正文不进二进制**：源文件随产物发布到 `<产物目录>/docs/plugins/<module>.md`
（`deploy.sh` 收集，`--docs-only` 只同步文档、不重编译），引擎端点
`GET /v1/plugins/:name/readme` 运行时读盘（mtime + 长度缓存）。
**为什么不 `include_str!`**：j1900 只跑产物，为一句话改文档要重编译 + 重发版，成本远高于
同步一个目录；文档跟着版本目录走，回退旧产物时文档一起回退，不会出现「二进制旧版、文档新版」。

**归属 `device`，不是 `server`**：`/v1/_routes` 与 `capabilities` 只吐**清单里开着的模块**，
`server` 不在 `meta::MANIFEST` 的 14 条里 —— 归它等于这条端点永远不出现在路由表，客户端会
一直报「路由漂移」（真踩过：第一版写 `module: "server"`，`_routes` 162 条里找不到它，
Desk 的关于页挂着「漂移 1 条」）。`device` 是 0.1.25 里唯一的「宿主级只读」模块。

**代价**：多一条部署路径（`docs/` 目录）；文件漏同步靠 404 `readme_not_installed` 说话
（客户端按「暂无文档」展示，不是错误弹窗）。源码侧由 `check-plugins.sh` 判，线上有没有装
由 `deploy-check.sh` 的 readme 判据报。

**反悔点**：如果文档涨到几十份、`docs/` 同步成为部署痛点，或者要支持「用户自己往插件页
写笔记」，那说明它该进可写存储（`nous.db` / 私库），而不是继续加文件。

---

## 2026-11-25 · 插件版本线从 git 痕迹机械推（`#93`），capabilities 报插件自己的版本

**现象**：规则 8 把 `plugin.toml` 的 `version` 与发行版号解绑之后，28 份 `plugin.toml`
全都停在 `0.1.26` —— 那是旧规则的残留，不是任何插件的经历。`telemetry` 只动过三次，
`sessions` 动过十几次，它们不该是同一个数。而且 `meta.rs` 报的 `modules[].version` 仍是
`env!("CARGO_PKG_VERSION")`：即便把清单推开，桌面端「关于 → 插件」里照样 14 行同一个数，
**这次考古在界面上等于没发生**。

**决定**（三件事，一起落）：

1. **版本线机械推**，不人工判读：`scripts/plugin-versions.py` 从
   `git log --name-status -M40%` 现算，起点 `0.1.0`，minor 只认两种痕迹（清单身份删改、
   `ROUTES` 里本模块的端点行增删改），其余 patch。表与口径写进 `docs/plugin-versions.md`，
   28 份 `plugin.toml` 一次性落盘。为什么机械：可复核 —— 每个数都能指到一段 `git log`；
   人工判读更"诚实"但也更不可反驳，评审时无从下嘴。
2. **`server/` 里还没搬进插件的 handler 提交算这个插件的经历**：端点属于模块（`ROUTES` 就是
   归属的唯一真相），起点取「目录入库」与「`ROUTES` 首次登记本模块」中更早的那个。
   搬家票（`#14` / `#75` 一族）往后照这个口径记账，端点先于目录不重复计。
3. **`/v1/capabilities` 报插件自己的版本**：`crates/Nous/Server/build.rs` 扫
   `crates/*/*/plugin.toml` 生成 `模块名 → version` 静态表（`include!` 进
   `src/plugin_versions.rs`），`meta.rs` 从表里取；取不到才回退发行版号并加
   `versionSource: "release"` 如实说明（回退不静默）。`build.rs` 对每份 `plugin.toml` 与
   `crates/` 两层目录都挂了 `cargo:rerun-if-changed` —— 少了这条，改版本不重编 = 假绿。

**为什么不用 `include_str!` 解析 TOML**：`plugin.toml` 的行格式就那几种（`version = "X.Y.Z"`），
`build.rs` 里一个十行的扫描器足够，不值得为它引 `toml` 依赖进 `nous-server` 的构建链
（那一层是唯一允许依赖 axum 的 crate，构建依赖也该一样克制）。

**代价**：`build.rs` 多跑一遍目录扫描（毫秒级）；`plugin-versions.py` 依赖完整 git 历史
（浅克隆上会算少 —— 所以 `.github/workflows/verify.yml` 的 checkout 显式写了 `fetch-depth: 0`，
这条不加就等着 CI 上「版本线全绿但其实只看到最近几条」）。

**破了谁（规则 8 要求写清）**：`#93` 这次重推里只有两处形状变化，其余全是加法 ——

- `documents` 的 `#90`（`705d1490`：从 `MANIFEST` / `ROUTES` / `capabilities` / 依赖里整体下线，
  17 行端点声明删掉）是**破坏性**的：破 NousDesk（`/v1/documents/*` 已无调用点，但「关于 →
  插件」会少一行）与旧面板调用方（2026-11-18 已下线，无活体）。
- `modules[].version` 的含义变了（发行版号 → 插件自己的版本），并新增 `versionSource`。
  这是**加法**：老桌面端只读 `name` / `enabled` / `endpoints` / `reason`，照旧能解析；
  新客户端按「有 `versionSource` 就是回退值」分支。破的是**任何拿 `modules[].version`
  当发行版号做比较的脚本**（仓里 0 处，`NousDesk` 只拿来显示）。

**反悔点**：如果哪天要「按版本协商能力」（客户端要求 `ext >= 0.6`），机械推的版本线就不够了，
得换成发布记录逐条对得上 —— 那时 `check-plugins.sh` 该读 `plugin.toml` 的 changelog 段，
而不是比 HEAD。已知低估也写在 `docs/plugin-versions.md` 里：端点只改回包形状 / 状态码
这类变更机械判据抓不到，minor 是下界不是完整清单。

## 2026-11-25 会话归档搬进插件（`crates/Data/Archive`，vendor=`data`）

**背景**：搬家票（`docs/magento2-migration.md`）按 §3.4 的标杆逐个插件推进。`archive` 是
第 4 个，3 条端点：`POST /v1/sessions/{id}/archive` · `GET /v1/archive` ·
`POST /v1/archive/{id}/restore`。同时它还是「换出品方」的第一个非 `data-manager` 例子。

**决定**：

- **宿主能力是「命令面」，不是库路径。** `Host::{archive_session, archive_generations,
  restore_session}` 三个方法各一个能力，实现只在 `server/src/plugins.rs`，全部落在同一个
  `CommandSource`（同一个 `Session` 写者）上 —— 插件不另开写通道，也就不会出现第二份
  gen 文件 / 墓碑口径。
- **状态码不在插件里重算。** `command_error` 已经把 `CommandError` 翻成
  `ServerError`（409 是「现在不行」、400 是「这么写不行」、404 是「没有这条」）；
  `plugins.rs` 只把 `ServerError` 的 `status()` + `message()` 原样装进
  `data_archive::routes::Refusal`。插件只补自己那两条 400（id 不是数字 / restore body 坏）。
- **供应商换 `data`。** 目录 `crates/Data/Archive`、包名 `data-archive`、`plugin.toml`
  的 `vendor = "data"` / `capability = "archive"`（规则 10 + 规则 11）。模块名保持
  `archive` —— `docs/plugins.md` 的 module 列、`capabilities` 的 `name`、NousDesk 的
  `Feature::Archive` 都按这个名字判能力，改它等于跨仓改契约，不在这一票里。
- **`wire.md` 一个字没动。** 三条路径与回包形状（`{gen,ids,rows}` /
  `{gens:[{gen,items}]}` / `{restored,gen,rows}`）逐字保留，所以客户端（NousDesk
  `nous-engine`）零改动 —— 已核：`client.rs` 只按路径拼 URL、按 `serde_json::Value` 收包。

**为什么**：`archive` 存量只有 3 条，但它是**第一个写面插件**。`data-manager` 证明的是
「只读聚合能搬」，这里要证明「写命令也能搬，且不破坏单写者」。选它而不是 `elements`（8 条、
零新接缝），是因为 `sessions`（17 条）、`triggers`（24 条）都要走同一类命令面接缝，
先把这条缝立起来，后面两票是抄。

**代价**：`Host` 是 `#[async_trait]`（命令是 async），插件因此多了 `async-trait` 依赖；
`data-manager` 那套 `Refusal` 枚举带语义分支，这里换成「状态码 + 文案」的窄结构 ——
插件不重算语义，但也不再拥有「哪些状态码合法」的知识。

**反悔点**：如果后面搬 `sessions` 时发现每个插件都要各写一份 `Refusal` → `ServerError`
的翻译，就把这对映射提到 `nous-routes`（契约层）里做一次；现在只有两个插件，提前抽会
造出一个只有一个实现的 trait。另外：真机上「归档 → 归档库页刷新 → 打捞」那一眼还没验
（见 `docs/` 的部署判据），部署后要补。

---

## 2026-11-26 · 三份私有 `Refusal` 归档进 `nous_routes::HttpRefusal`（第五个插件之后）

**背景**：`decisions.md` 在 `archive` / `elements` 那两票各记了一次反悔点 ——「等第三个插件也要
`RepoError → 状态码` 这套翻议时，提到公共层做一次」。`prompts` 那票踩中了，并且实测出落点不是
`nous-routes`：`env` 插件自带 `GET /v1/fs/dirs` 之后有了 `env → routes` 这条边，而
`repo → env` 已经在，把语义层放 `routes` 会成环 `env → routes → repo → env`。正解是
`nous_repo::Refusal`（拥有 `RepoError` 的那层），`nous-routes` 只出传输壳。

**这一步做的是什么**：把 `env` / `combos` / `archive` 三个插件各自的私有 `Refusal`
（形状都是「状态码 + 文案」，其中 `env` / `archive` 用 `StatusCode`，`combos` 用 `StatusCode`）
统一换成公共壳 `nous_routes::HttpRefusal`（`u16` + JSON 体）。

**为什么不全走 `nous_repo::Refusal`**：那层是给 `RepoError` 用的语义翻译，而这三个插件的
拒绝理由分别来自 `BrowseError`、`RemoteDirsError`、`ServerError`、盘面校验 —— 它们跟 git
无关。硬套 `nous_repo::Refusal` 会让插件为了一个回包形状去依赖 `nous-repo`，方向反了。

**两个新构造子留在插件里**：`HttpRefusal` 只有 400 / 404 / 409 / 423 / 500 五个现成构造子。
`combos` 需要 412（`If-Match` 版本不匹配）和 503（触发器运行时未装配），这两个**语义只在
`combos` 里**，所以放在 `combos` 而不是公共壳：
`precondition_refusal` / `service_unavailable_refusal`（`pub`，宿主的 `impl` 也要用）。

**代价**：`HttpRefusal` 的 `status` 是 `u16` 而不是 `StatusCode`；`IntoResponse` 里
`from_u16().unwrap_or(500)`。这意味着写错一个状态码数字不会在编译期被抓到。可接受：
新增状态码时必须穿过这层，而这里每个数字都有现成语义构造子可用。

**反悔点**：如果第四个插件也要 412 或 503，就把这两个构造子提到 `HttpRefusal` 里（那时
它们是公共语义了）；如果 `HttpRefusal` 的 `u16` 导致一次真实的状态码写错事故，就改回
`StatusCode`（代价是 `nous-routes` 仍然只依赖 axum，没有额外耦合）。

## 2026-11-25 元素库 8 条端点搬进插件（`nous-elements`，零新增接缝）

**背景**：搬家票第 5 个插件。`elements` 与前面四个都不同 —— 它**早就是一个独立 crate**
（`crates/Nous/Elements`，602 行），盘上真相、id 校验、锁语义、「写一次提交一次」的事务
全在里面；不搬的只有 8 条端点（`server/src/elements.rs`，377 行纯翻译层）。

**决定**：

- **宿主能力只有一个方法**：`Host::elements_repo() -> Option<Arc<Repo>>`。比 `data-manager`
  的 `stats_paths`（两个路径）还窄 —— 因为元素库要的不是路径，是那个已经开好的仓库句柄
  （写锁、`requestId` 回执、git 提交都在里面）。给路径等于让插件自己 `Repo::open` 第二份，
  两份写锁 = 两条提交线。
- **`RepoError → 状态码` 的翻译搬进插件**（`Refusal::from_repo`），不再留一份在
  `server/src/repos.rs` 旁边。搬家前后逐字一致：`BadRequest` / `InvalidPath` → 400、
  `Validation` → 400 + `{field, problem}`、`NotFound` → 404、`Conflict` → 409（那句
  「先重新打开这个文件，再存一次」原样保留）、`Busy` → 409、`Locked` → 423、`Io` → 500。
  分界只在一处判，8 个 handler 都走它。
- **`REPO_KEY` 跟着插件走**：`nous_elements::routes::REPO_KEY` 是「元素库在
  `AppState.repos` 里叫什么」的唯一真相。`models.rs`（编目适配）也改成读它 —— 于是
  插件、`element-models`、`models.rs` 三处看到的是同一个键，不可能有人另开一份 `NOUS_ELEMENTS`。
- **`wire.md` 一个字没动**：8 条路径与全部回包形状逐字保留，NousDesk 零改动。

**为什么**：这票的价值不是「又搬了 8 条」，而是证明**接缝可以有多窄**。`data-manager`
要两个路径、`archive` 要三条命令，`elements` 只要一个句柄 —— 三种接缝摆在一起，
后面搬 `skills` / `prompts`（同样是「领域逻辑已在 crate 里、只缺端点」）时直接照抄第三种。

**代价**：`Refusal` 从枚举变成「状态码 + 文案 + 可选 `{field, problem}`」的结构体 ——
插件不再拥有「哪些状态码合法」的知识，只搬运。这是刻意的：`Locked`(423) 这种码是
`nous-repo` 的语义，插件抄一遍就是第二份真相。

**反悔点**：如果第三个插件也开始需要「`RepoError` → 状态码」这套翻译（`skills` / `prompts`
很可能），就把 `Refusal::from_repo` 提到 `nous-routes` 里做一次共享实现；现在只有这一个
插件要，提前抽会造出一个只有一份实现的公共函数。另外：注册表写法从 `{kind}` 变成
`:kind`（`nous-routes` 折的），`capabilities` 的 `endpoints[]` 快照跟着变 —— 如果哪天
Desk 端有代码按 `{kind}` 字面比字符串，那处要改成认两种写法（现在只 `normalize_path`
折 `:`，已核 `capability.rs:108`）。

---

## 2026-11-26 技能六端点搬进插件（`library-skill`）—— 骨架先下沉，再搬端点

**背景**：搬家票第 6 个插件。`skills` 与前面五个都不同：6 条端点里 **5 条不住在自己的文件里**，
而是和 `prompts` / `extensions` 挤在 `server/src/resource_admin.rs` 那一副**三仓共用骨架**里
（一个 `Kind` 枚举 + 一套 `files/file/create/publish` handler）。

**决定**：

- **先下沉，再搬家。** 把骨架里的盘面规矩（`check_name` / `check_path` / 递归清单 /
  骨架落盘 / 发布）提到 `nous_repo::entries`（platform 层，本来就是「私库文件 CRUD + git 发布」
  那一层），三仓共用同一份；然后 `skills` 插件拿走自己那 6 条，`resource_admin.rs` 只剩
  prompts / extensions（522 → 309 行）。
- **不把整副骨架塞给一个插件。** 如果为了「搬 skills」把 `Kind::Prompts` / `Kind::Extensions`
  也搬进 `library-skill`，那 `skills` 插件就得依赖 `nous-ext`（运行时）—— 一个只读解析插件
  被迫背上扩展运行时，依赖图当场破。所以切分线画在「盘面规矩（共用）」与「HTTP 翻译（各仓各的）」之间。
- **宿主能力三个方法**：`skills_repo()`（写面要仓库句柄：写锁、etag、git 提交都在里面）、
  `skills_root()`（只读投影要路径：`library_skill::scan` 只吃 `&Path`）、
  `skills_usage()`（`?usage=1` 反查归 `SessionSource`，插件不自己开库）。
  前两个是同一份私库的两种取法，不是一个能力拆两半。
- **`meta::skills()` 整份删除**（投影逻辑搬进插件的 `skills` handler），静态表删 6 行
  （143 → 137）。
- **`publish` 的回包形状逐字不变**：`{commit, pushed, refs}`，`commit` 是 hash **字符串**
  （只推没提交时 `null`）。我第一版把它塞成了对象，`resource_admin_endpoints` 当场打红 ——
  这条形状是三仓共用的，改一处三个仓一起坏。

**为什么**：`elements` 证明的是「接缝可以只有一个句柄」，`skills` 证明的是
**「端点不在自己的文件里也能搬」** —— 前提是先把共用部分放到它该在的层，而不是让插件互相依赖。
后面 `prompts`（同样 5 条在骨架里）和 `ext`（4 条）是抄这一票：骨架已经下沉，它们只需
拿走自己的 HTTP 翻译。

**代价**：`nous-repo` 多了 `entries` 这一层（约 380 行），`library-skill` 从「零 IO 的只读解析」
变成「app 层的插件」—— 它的 `plugin.toml` `layer` 仍是 `app`（本来也是），但 `requires` 从空
变成三条。`resource_admin.rs` 里 `Kind::Skills` 那一支整支消失，`MAX_FILES` / `RESERVED` 等
常量也只剩一份（在 `nous_repo`）。

**反悔点**：如果 `prompts` 搬的时候发现骨架还剩「只有 skills 用」的分支（例如技能独有的
frontmatter 校验），那说明切分线画错了 —— 应当把那条分支挪回插件，而不是在 `nous_repo`
里加 `if kind == Skills`。另外：`nous_repo::entries` 现在同时服务「HTTP 端点」和「插件」，
如果哪天它开始需要知道 HTTP 状态码，那就说明它越界了（它只回 `RepoError`，状态码翻译在
各插件/`resource_admin` 的 `from_repo` / `repo_error`）。

---

## 2026-11-26 模板六端点搬进插件（`Nous_Prompts`）—— 第三次抄 `Refusal`，就该提上来了

**背景**：`skills` 那票把盘面规矩下沉到 `nous_repo::entries`，`resource_admin.rs` 从三仓
（skills / prompts / extensions）缩到两仓。这票搬走 `prompts`，那个文件只剩扩展一支。

**决定**：

- **照抄 `skills` 的接缝，一个字不改**：`Host::prompts_repo()`（写面要仓库句柄）+
  `Host::prompts_root()`（只读投影要路径 —— `nous_prompts::catalog_value` 只吃 `&Path`）。
  没有第三个方法：模板没有 `?usage=1` 那种反查。
- **`GET /v1/prompts` 跟着端点走**：它原来住在 `meta::prompts()`（静态元数据），现在由插件
  自己投影。`root` / `present` / `missing` 三格是 `#63` 的形状，`catalog_value` 的键原样透传。
- **`RepoError → 状态码` 提到 `nous-repo`**（`Refusal::from_repo`），不是提到
  `nous-routes`。`decisions.md` 在 `elements` 那票写的反悔点说「提上去」，但**放哪一层
  是这次才定的**：先试了 `nous-routes`，编译直接报环 ——
  `nous-env → nous-routes`（`env` 插件自带 `GET /v1/fs/dirs`，上一票刚加的边）
  而 `nous-repo → nous-env`，于是 `env → routes → repo → env` 成环。
  正解是**放到拥有 `RepoError` 的那一层**：`nous_repo::Refusal` 翻译自己家的错误，
  依赖方向永远对，不可能再成环。
- **`nous-routes` 保持零 `nous-*` 依赖**，只出 HTTP 回包壳 `HttpRefusal`（状态码数值 +
  JSON 体，不认领域错误类型）。插件做一次 `Refusal → HttpRefusal` 的搬运（`fn http(...)`，
  一个 crate 四行）。这样 `nous-env` 那条边可以继续存在，两边都不动。
- **`resource_admin.rs` 的 `create` handler 整块删除**：它只为 prompts 存在（扩展的 create
  在 `ext_admin`，带骨架与运行时）。`Kind` 枚举只剩 `Extensions` 一支，`CreateBody` 一并消失。
- **`wire.md` 一个字没动**：6 条路径与全部回包形状逐字保留，NousDesk 零改动。

**为什么**：这票本身没什么新东西 —— 它的价值是**验证「第三次就该抽象」这条判断**。
前两票各抄一份 `Refusal` 是对的（两份 = 还没定型），第三份出现时提上来也是对的（三份 =
形状稳了）。提前抽会造出一个只有一份实现的公共函数；拖到第四份就是四份拷贝要一起改。

**代价**：`Refusal` 与 `HttpRefusal` 分了两层 —— 一个语义、一个回包，插件里多一个四行的
`fn http(...)`。这是环逼出来的：`nous-routes` 必须保持零 `nous-*` 依赖（`nous-env` 依赖它），
而状态码语义必须住在拥有 `RepoError` 的地方。分成两层反而更干净：`nous-repo` 不需要
认识 axum，`nous-routes` 不需要认识 `RepoError`。

**反悔点**：如果哪天有插件只想要 `HttpRefusal` 的结构体、不想要 `nous-repo`（例如纯内存
端点），它直接用 `nous_routes::HttpRefusal` 就行，不必摸 `nous_repo::Refusal` —— 两层的
拆分正好让这件事免费。另外：`Refusal.status` 是 `u16` 而不是 `StatusCode`，是为了让
`nous-repo` 不依赖 axum；如果哪天 `nous-repo` 需要 HTTP 类型（不太可能），再换。
另外：`resource_admin.rs` 只剩扩展一仓了，`ext` 搬走时这个文件应当**整份删除**，
`Kind` 枚举随之消失 —— 如果那时有人选择「留着给未来的仓用」，那就是第四份拷贝的开始。

**同票顺带改名**：模块全名 `prompts` → `Nous_Prompts`（规则 12「老模块的小写连字符全名…
逐个改成全名」）。只有三处跟着变 —— `plugin.toml` 的 `name`、`MODULE` 常量
（`/v1/_routes` 的 `module` 标签、`capabilities.modules[].name`、
`GET /v1/plugins/:name/readme` 都按全名说话）、`meta::MANIFEST` 的那一行。
**目录 / 包名 / capability / URL 一个字没动**：`crates/Nous/Prompts`、`nous-prompts`、
`prompts`、`/v1/prompts*` 都是小写世界，跟全名是两回事（规则 12 的三套写法）。

代价：`docs/plugins/` 下的产物文档文件名跟着从 `prompts.md` 变成 `Nous_Prompts.md`
（`deploy.sh` 按全名落盘），**旧产物里那份 `prompts.md` 要重新同步一次**，否则
`GET /v1/plugins/Nous_Prompts/readme` 会回 404 `readme_not_installed`。这是改名的
可观测代价，记在这里免得当成 bug。

## 2026-11-26 扩展十五端点搬进插件（`Library_Extend`）+ 改名 `ext` → `Extend`

**为什么搬到插件里**：`ext` 早就是清单里的模块、crate 也一直在（`nous-ext`），
只有端点在 `server` 里当转发层 —— 那是「模块存在、端点不归它」的最后几个漏网之一。
搬完 `server/src/resource_admin.rs`（三仓共用骨架的最后一支）与 `ext_admin.rs`
**两个文件整份消失**，扩展系统的「运行时 + HTTP 面」终于是同一个 crate。

**接缝为什么比前几票厚（4 条宿主能力，不是 2 条）**：

| 端点组 | 条数 | 要什么 | 为什么不能合并成一条能力 |
|---|---|---|---|
| 编辑页 `files`/`file`/`publish` | 4 | `nous_repo::Repo`（键 `extend`） | 写锁 / etag / git 提交都在 `nous-repo` 里，插件不许自己 spawn git |
| 管理面 `create`/`duplicate`/`install`/`uninstall`/`categories`/`category`/`trash` | 9 | `AdminStore` 盘面 + `Runtime` | 目录动作在盘面、进程动作在运行时，**本来就是两件事**（`install` 两条都要） |
| 清单 / 重载 | 2 | `Runtime` | 只读投影 + 按盘上现状重装 |
| `?usage=1` | — | `Result<Value, HttpRefusal>` | 见下 |

**`ext_usage` 返回 `Result` 而不是像 `skills_usage` 那样 `Option`**：搬前是
`state.source().usage("extensions")?` —— 直传状态码（反查失败是 500）。折成 `None`
会把 500 说成「未装配」，那是一句假话。Trait 方法返回插件的 `HttpRefusal` 是可行的，
因为 `Host` 由宿主实现，宿主本来就有 `nous-routes`。

**改名（规则 12）：`ext` → `Library_Extend`，这是真改名，不是「改成全名」**。
`prompts` 那次只动全名（目录/包名/capability 本来就对）；这次全名、vendor 之外的
三套写法都要跟着变：

- 目录 `crates/Nous/Ext` → `crates/Library/Extend`
- 包名 `nous-ext` → `library-extend`，crate 标识 `nous_ext` → `library_extend`
- capability `ext` → `extend`（`check-plugins.sh` 要求它 == 目录名的小写机器名）
- **URL 段 `/v1/extensions*` 和私库键 `extend` 一个字没动** —— 它们是「小写世界」，
  跟全名不是一回事；`decisions.md` 2026-11-19 那条（`ext` 就是 `ext`，不是 `extensions`）
  说的是清单/协议两处的命名分歧，改名不推翻它。

**代价 / 反悔点**：

1. `docs/plugin-versions.md` 的考古会因目录改名重算一次档案（规则 8 把「目录改名」
   算身份变更 = minor，所以 `ext` 0.6.6 → `Library_Extend` 0.8.0：改名一个 minor、
   端点数一个 minor）。**别把它当 bug 修回 0.6.x。**
2. `docs/plugins.md` 的 module 列从 `ext` 变成 `Library_Extend`，NousDesk 的
   `capability::module_matches` 认「全名」或「`_` 之后的尾段」—— `Feature::Ext`
   登记的短名是 `ext`，**对不上 `Library_Extend` 的尾段 `Extend`**。所以 Desk 侧要同步
   把 `Feature::Ext::module_name()` 改成 `extend`（同票，Desk 分支）。不改的表现是
   「功能页整块灰掉、理由是未登记」，不是崩 —— 但一样是 bug。
3. 产物文档名从 `ext.md` 变成 `Library_Extend.md`（`deploy.sh` 按全名落盘）。

## 2026-11-26：新建 `Library` vendor，迁 `Library_Extend` 与 `Skill`（本票）

选择：把扩展运行时与技能插件从 `Nous` 出品方迁到新 vendor `Library`：
`Nous_Extend` → `Library_Extend`（目录 `crates/Library/Extend`、包 `library-extend`、
capability `extend` 不变、版本 0.8.0 → 0.9.0）；`skills` → `Skill`（单段 PascalCase，
目录 `crates/Library/Skill`、包 `library-skill`、capability `skills` → `skill`、
版本 0.3.1 → 0.4.0）。`git mv` 保住历史。

为什么：规则 10（vendor 是出品方）与规则 12（三套写法由全名推导）；规则 8 明写
capability 改名 = minor、身份/目录改名按最大跨度涨一次。单段 PascalCase 是规则 12
允许的形状（`Models` 是先例），因此同步修 `plugin_versions.rs` 的 `module_name_ok()`
让它认这一支，否则版本判据会跳过 `Skill` / `Models` 空转。

破坏的是谁（规则 8 要求写明）：`/v1/capabilities` 的 `modules[].name` 与 `vendor`
分别变成 `Skill` / `Library`、`Library_Extend` / `Library`；`GET /v1/plugins/:name/readme`
的旧 URL `/v1/plugins/skills/readme` 会 404 `unknown_module`（不做别名，先例见 `Models`）；
产物文档名变 `Skill.md` / `Library_Extend.md`。**端点路径 `/v1/skills*` / `/v1/extensions*`、
会话字段 `skills`、私库键、环境变量 `NOUS_SKILLS` / `NOUS_EXTEND`、数据根
`/opt/Nous-skills` / `/opt/Nous-extend`、`exts/` 外挂目录、`nous-ext-sdk` 全部不动** ——
它们是数据/URL 世界，不是模块身份；要改得另开契约票并迁移线上数据。
Desk 侧按 `module_matches` 的尾段匹配：`Skill` 对 `want="skill"` 成立；
`Library_Extend` 的尾段 `Extend` 与 Desk 的 `Feature::Ext` 短名 `ext` 不匹配，
Desk 需另票把 `module_name()` 改为 `extend`（与上一决定同口径）。

反悔条件：若客户端不能接受 `/v1/plugins/skills/readme` 404 与 capabilities 名字变化，
则回退整票（含 vendor 目录），而不是只回退 README 文件名。

3. 产物文档名从 `ext.md` 变成 `Nous_Extend.md`（`deploy.sh` 按全名落盘）。

## 2026-11-26 · `Trigger_Core`：24 条端点搬进新插件，两条宿主能力

**搬什么**：`/v1/triggers*`（11）+ `/v1/trigger-projects*`（13），合计 24 条，
落在新 crate `crates/Nous/Triggers`（包 `trigger-core`，capability `triggers`）。
（2026-11-26 后续：换供应商 Trigger、改名 `Trigger_Core`、目录迁到 `crates/Trigger/Core`、
capability 改成 `core` —— 见本文件最后一条。）
源文件 `server/src/triggers.rs`（950 行）+ `server/src/trigger_projects.rs`（1074 行）
整份消失，静态表 79 → 55 行。

**为什么新开 crate 而不是塞进现有插件**：`triggers` 在 `docs/plugins.md` 里本来就是个
app 层模块（还是两行：`triggers` 运行时外挂 + `trigger-catalog`），只是没有自己的 crate。
搬家票做的就是「补上那个 crate」—— 于是两行并成一行，形态从「运行时外挂」变「编译期」。

**接缝判断：为什么是两条能力、不是一条**。这是本票唯一值得争的地方。

24 条端点看着是同一个人家的，但它们操作的是**两种不同的东西**：

- `/v1/triggers*` = 库里的一行定义（`nous-store` 的 `triggers`/`fires`）+ 点火账 + 调度健康。
- `/v1/trigger-projects*` = 盘上的一个 cargo 项目目录（源码、能编译、能发布）。

合成一个「触发器宿主」大对象（`triggers_host() -> Trait` 之类）会更整齐，但那等于说
「能点火的人自然也拿到了 git 写锁、也能起 cargo」—— 假的。两条就两条：
`triggers_runtime()` 与 `triggers_repo()`。

`triggers_runtime` 返回 `Option<&TriggerRuntime>`（借用）而不是 `Option<Arc<..>>`：
`TriggerRuntime` 本来就住在 `AppState` 里（搬家前就是 `Option<TriggerRuntime>`），
handler 拿到手只读——`store.lock()` / `definitions()` / `fire()`，没有一个要所有权。
顺手加一层 `Arc` 只会让 `plugins.rs` 的 `impl Host` 多一次 clone。

**`FAUX_MODEL_ID` 下沉到 `nous-ai`**：点火成功后的 faux 轮次要构造
`TurnRequest.model`，用的是 `server::runtime::FAUX_MODEL_ID`（`"echo"`）。插件不能
依赖 `server`，但也不该抄一份字面量（faux 的回复正文里带着这个 id，抄一份就会漂）。
它本来就该归拥有 `FauxProvider` 的那一层 —— 落在 `nous-ai`（0.2.1），
`server/src/runtime.rs` 用 `pub use` 转出去，既有调用点一个字都不用改。

**`HttpRefusal` 补 `Display` + `Error`**：CLI `nous-app --triggers` 与
`GET /v1/triggers` 是**同一个函数**（#58 判据 4），搬走之后 CLI 那一侧 `?` 需要能转换。
不补这两个 impl 就得在 CLI 里包一层「同一份 JSON 的再装配」——那正是搬运票要消灭的东西。
`nous-routes` 0.2.1 → 0.2.2（纯加法，patch）。

**行为唯一的改动**：`RepoError::Conflict` 的回包文案统一了。
`trigger_projects.rs` 原来自己写「……—— 文件被别处改过了，先重新读盘再存」，
现在跟三套私库一样走 `nous_repo::Refusal::from_repo`（「……—— 先重新打开这个文件，
再存一次」）。两句话说的是同一件事，四处各写一份才是 bug；没有测试钉旧文案。

**代价 / 反悔点**：

1. 新 crate 出生即全名（规则 12），**没有改名那趟** —— 这是 `prompts`/`ext` 两次
   改名得出的结论：新东西直接叫对名字，比事后改便宜。
2. 静态表只剩 `repo`(30) / `sessions`(17) / `Nous_Device`(8)。`repo` 那 30 条是
   下一个，也是「`nous-repo` 该不该自带 HTTP」这个决定的最后机会 —— 现在它还是
   platform 层、零 axum，选择「宿主注入根路径」的话这条线能保住。
3. Desk 侧不用动：`Feature` 表里没有「触发器」这一项，`Trigger_Core` 只在
   `capabilities.modules` 里多一行（改名窗口的问题在 `Nous_Extend` 那次已经踩过）。

## 2026-11-27 模块全名 `Element_Models` → `Models`

**决定**：`crates/Element/Models/plugin.toml` 的 `name` 改成 `Models`，插件版本 `0.2.0` →
`0.3.0`（规则 8：身份行改了就是 minor —— `plugin-versions.py` 的 `MANIFEST_KEYS` 也认这一条）。

**只动了全名。** 目录 `crates/Element/Models`、包名 `element-models`、capability `models`、
元素库组 id `GROUP_ID = "element-models"`（`wire.md` 1016 规定固定）一个字没动。规则 12 的
三套写法各自独立，所以全名改变不影响磁盘、不影响 cargo、不影响盘上数据 —— 只影响
`/v1/capabilities` 的 `modules[].name`、`/v1/_routes` 的 `module` 标签、`/v1/plugins/:name/readme`
的路由名，以及桌面端插件页那一行（客户端只透传 `name`，不改代码、不存对照表，规则 9）。

**为什么**：全名 `Element_Models` 里 `Element` 是 vendor 段，模块段是 `Models`，读起来重复；
`Nous_Device` 那种两段式是为了 Magento 的 `Vendor_Module` 长相，但这里模块段本身就是
完整语义（「模型」），vendor 已经由 `modules[].vendor` 与目录第一段表达。

**代价**：旧的 URL 名字直接 404 `unknown_module` —— 不做别名、不保留兼容名。理由是「名字是
身份」（规则 12）：留一个别名就等于插件有两个名字，`/v1/_routes` 的 `module` 标签、
`docs/plugins.md`、`plugin.toml` 三处都得能对上一个，别名会立刻把这个不变量破掉。
桌面端没有硬编码，跟着引擎报的名字走，所以这一改动对它零成本。

**反悔点**：如果哪天发现全名第一段必须与 vendor 一致这条规则要被机器判据强制（目前
`check-plugins.sh` 只在 `_` 存在时比对第一段与 vendor），那 `Models` 这种无 vendor 段的全名
就会成为「老式小写连字符名」之外的第三种形态，判据得再补一档 —— 那时要么改成
`Element_Models`（本决定作废），要么把「全名可省略 vendor 段」写进规则 12。

## 2026-11-26 · 换供应商：`Nous_Triggers` → `Trigger_Core`

**做了什么**：触发器插件整份换出品方。按 `docs/plugins.md` 规则 10/12，**三套写法一起动**：

| 东西 | 之前 | 之后 |
|---|---|---|
| 目录 | `crates/Nous/Triggers` | `crates/Trigger/Core` |
| 包名（Cargo） | `nous-triggers` | `trigger-core` |
| crate 标识 | `nous_triggers` | `trigger_core` |
| 全名（清单 / `_routes` / readme） | `Nous_Triggers` | `Trigger_Core` |
| `vendor` 列 | `Nous` | `Trigger` |
| capability | `triggers` | `core` |
| **URL 段** | `/v1/triggers*`、`/v1/trigger-projects*` | **一个字没动** |
| **私库键** | `triggers`（`NOUS_TRIGGERS` 的根） | **一个字没动** |

**为什么 capability 跟着变成 `core`**：`check-plugins.sh` 要求 capability == 目录名的
小写机器名（`Core` → `core`）。这条不是装饰 —— capability 是「模块在 cargo 世界里叫什么」，
和 URL（协议世界）、私库键（数据世界）本来就是三套写法。前两次搬家已经在
`Nous_Extend` 上踩过同一条线（私库键 `extend` ≠ URL 段 `extensions`）。

**为什么这是「真换供应商」，不是改个名字**：`Nous` 现在是多数派，但规则 10 明写
「同一个装里可以有多家 vendor 并列」。触发器这一块有它自己的出品方语义（用户自己写
`/opt/Nous-Trigger` 里的 cargo 项目、自己发版），归到 `Trigger` 比塞在 `Nous` 底下更诚实。
代价是它得单独记账：`docs/plugin-versions.md` 的考古因为目录挪动会重算一次档案（0.1.0 → 0.2.0，
身份变更 = minor，规则 8），**别当 bug 修回去**。

**代价 / 反悔点**：

1. **版本 0.1.0 → 0.2.0**（身份变更 minor）。考古只看得见「目录挪了 + 全名变了」这一件，
   看不见「换了出品方」——两者在这张表上是同一个 minor，不再多加一档。
2. **桌面端要跟一条**：`Feature::Triggers` 的 `module_name` 从 `triggers` 改成 `core`
   （引擎 `capabilities` 报的全名尾段是 `Core`），并留 `triggers` 别名 —— 引擎与桌面两条
   发布线，谁先升级都不许把「触发器」整块灰掉（与 `Nous_Extend` 那次同形）。
   不改的表现是「功能页整块灰、理由未登记」，不是崩。
3. **产物文档改名**：`deploy.sh` 按 `plugin.toml` 的 `name` 落盘，部署后
   `docs/plugins/` 里是 `Trigger_Core.md`；旧 `Nous_Triggers.md` 会 404 `readme_not_installed`
   直到跑一次 `deploy.sh --docs-only`。
4. **`core` 这个尾段偏通用**：Desk 的匹配规则是「全名」或「`_` 之后的尾段」，
   以后真出现 `Foo_Core` 就会撞。撞之前把 Desk 的匹配改成「全名优先、尾段只在唯一时用」——
   现在只有一个 `_Core`，先不动。

## 2026-11-26 全名 `Library_Extend` → `Extend`

**决定**：`crates/Library/Extend/plugin.toml` 的 `name` 改成 `Extend`，插件版本 `0.9.0` →
`0.10.0`（规则 8：身份行改了就是 minor）。**目录、包名、vendor、capability 一律不动** ——
仍是 `crates/Library/Extend`、`library-extend`、`vendor = "Library"`、`capability = "extend"`。

**为什么**：`Library_Extend` 把出品方名字塞进了模块名里，读起来重复；`Extend` 本身就够清楚，
出品方由 `modules[].vendor` 与目录第一段表达（和 `Models` 同一个形态 —— 单段 PascalCase 全名，
`vendor` 是 `Element` / `Library`）。规则 12 允许这样：判断「全名第一段 == vendor」只在全名里
有 `_` 时做，无 `_` 的单段全名由 `modules[].vendor` 说清楚。

**代价**：`/v1/plugins/Library_Extend/readme` 从此 404 `unknown_module`（名字是身份，不给别名），
产物文档名从 `Library_Extend.md` 变成 `Extend.md`。桌面端零改动：它只透传 `name`，扩展页认的是
短名 `extend`，`Extend` 的尾段正好是 `extend`（`module_matches` 的 flatten 比对），不用改。

**反悔点**：如果哪天机器判据要求「全名必须带 vendor 段」（即 `Vendor_Module` 是唯一合法形态），
`Extend` / `Skill` / `Models` 三个单段名要一起补成 `Library_Extend` / `Library_Skill` /
`Element_Models` —— 那时改的就是规则 12 本身，不是这三个模块。

## 模块全名 elements → Element_Core（规则 12 逐个改成全名）

**什么时候**：2026-11，跟着 Nous_Prompts / Nous_Device 之后轮到元素库。
**什么**：全名选出 `Element_Core`（跟 `Models` 同一家 —— 那个模块原叫 `Element_Models`，
先被另一票只改全名改成 `Models`，目录 `crates/Element/Models` 与包名 `element-models` 没动），
所以规则 12 由全名推出的是一整套：vendor `Nous` → **`Element`**、目录 `crates/Nous/Elements` →
**`crates/Element/Core`**、包名 `nous-elements` → **`element-core`**、capability
`elements` → **`core`**（都是 check-plugins.sh 推出来判的，不另存第二份）。只有
三处是手改的身份：`plugin.toml` 的 `name`、`routes.rs` 的 `MODULE` 常量、`meta.rs`
的 manifest 行。REPO_KEY `elements`、URL `/v1/elements*`、`NOUS_ELEMENTS`
数据根、私库键 `REPO_KINDS` 一个字没动（规则 12 的三套写法：全名 / 包名 / URL
各归各；URL 与私库键是小写世界）。包名联动改了：workspace `Cargo.toml`、`server`
与 `element-models` 的依赖 + `plugin.toml [requires]`、全部 `use nous_elements`。
**与 `Models` 那一票的区别**：那票只动全名（目录/包名/capability/组 id 全不动），这票动的是
**整套**（vendor 段变了，目录跟着换）。判据是 `check-plugins.sh` 由全名推的那一列，不靠人记住。
**代价**：同 Nous_Prompts 那票 —— 产物文档名变 `Element_Core.md`，旧产物要重新
同步一次 docs，否则 `GET /v1/plugins/Element_Core/readme` 回 404 `readme_not_installed`。
`models.rs` 的 `catalog.source = "elements"` 与 `REPO_KINDS` 里的 `elements` 是
私库键，不是模块名，不改。

## 2026-11-26：`archive` / `data-manager` 补 vendor 段（`Data_Archive` / `Data_DataManager`）

**背景**：规则 12 明写「逐个改成全名，不做一次性改名」。`Data` 这两个模块是清单里仅剩的两行
「老式小写连字符全名」，但它们的目录（`crates/Data/Archive`）、包名（`data-archive`）、
vendor（`Data`）都已经是规则 12 的形状 —— 差的只有全名本身没有 vendor 段。

**决定**：`plugin.toml` 的 `name` 改成 `Data_Archive` / `Data_DataManager`，插件版本
`0.2.1` → `0.3.0`、`0.4.0` → `0.5.0`（规则 8：身份行改了 = minor）。capability 仍是
`archive` / `data-manager`：它由 module 段推到 kebab，全名加前缀不改变它。

**和 `Models` 那票方向相反，两票都要立着**：那票是**去掉** vendor 段（`Element_Models` →
`Models`，理由是模块段本身已是完整语义）；这票是**补上** vendor 段。分歧点是「全名首段是否
必须等于 vendor」——`check-plugins.sh` 目前在 `name_vendor is None` 时不比对，那一档的用途是
给存量过渡，不是一种长期形态。存量一旦清完，这一档就只剩 `sessions` / `env` / `repo` 这类。

**代价**：`/v1/capabilities` 的 `modules[].name`、`/v1/_routes` 的 `module` 标签、
`GET /v1/plugins/Data_Archive/readme` 的路由名都换名，旧名直接 404、不做别名（理由同 `Models`
那票：别名等于插件有两个名字，三处同源立刻破）。URL 一个字没动（`/v1/archive*`、
`/v1/stats/*`），盘上数据没动，NousDesk 没动（客户端只透传 `name`）。部署后要重同步 `docs/`，
否则 readme 走 `readme_not_installed`。

**反悔点**：`Data_DataManager` 这种「vendor 段与模块段同词」读起来最别扭。如果实践中发现这类
重复比「首段缺失」更糟，就退回 `Models` 判例（模块段自足时不带 vendor 段），但那时必须把
「vendor 段可省略」写进规则 12，并让 `check-plugins.sh` 的 `None` 分支从「存量豁免」升级成
「合法形态」——不能靠豁免条款长期遮着。
## 2026-11-26 · 模块关系网：**构建期抄清单 + 只表达 crate 边**

**决定**：新增插件 `AboutME_ModuleRelationshipNetwork`（vendor `AboutME`，目录
`crates/AboutME/ModuleRelationshipNetwork`，包 `aboutme-module-relationship-network`），
一条端点 `GET /v1/modules/graph` —— 把各插件 `plugin.toml [requires]` 投影成模块级依赖图。

三条具体选择：

1. **原料是 `plugin.toml [requires]`，不是运行时探测。** 那份字段由 `scripts/check-plugins.sh`
   与 `cargo metadata` **双向逐条比对**（少写 / 多写都红），所以它已经是「插件真依赖了谁」的
   可信抄本。运行时扫源码 / 动态挂载探测会给出不确定的结果，还在 `j1900` 上白烧启动时间。
2. **生成放在 `build.rs`（`include!`），不放仓库里的 JSON。** 与 `crates/Nous/Server/build.rs`
   （#93 的 `PLUGIN_VERSIONS`）同一套模式：编译期抄一次，图与产物同一份，启动零 IO；也不像
   `build.rs` 里跑 `cargo metadata` 那样递归调 cargo（增量构建会锁）。进仓的 JSON 需要一条 CI
   生成校验才不漂，那是多一个机制，收益只是「不重编译也能看到图变化」—— 现在不需要。
3. **只表达 crate 边，语义依赖不进图。** 「`Extend` 干活得靠 `env` 给路径」这类判断
   内核里一个字段都没有（`Extend` 自己调标准库拿 `temp_dir`，`[requires]` 里没有 `nous-env`）。
   本插件不替任何人编：缺的就不在图上，被依赖却没有对应模块的包名进 `unmapped`（不静默丢弃）。

**为什么不挂在 `Device` 上**：`Device` 管的是「模型 / 机器编目 + 自省视图」，依赖图是另一件事；
塞进去会让插件版本、README、归属声明都开始回答两个问题。

**命名**：全名 `AboutME_ModuleRelationshipNetwork` —— `check-plugins.sh` 的 `NAME_OK` 只允许
**一个**下划线（`Vendor_Module`），所以 `Module_Relationship_Network` 那种多段下划线写法过不了
判据；`Module` 作为模块段的第一个词保留，不是被删掉的。

**反悔点**：① 如果图的边开始被用来做**功能判定**（比如「依赖没启用就灰入口」），那它就不能是
只读投影，得先在内核里给语义依赖一个手写字段并对它做判据 —— 那时这条「只表达 crate 边」作废。
② 如果要求「不重编译就更新图」，改成读盘 + mtime 缓存（照 `GET /v1/plugins/{name}/readme`），
`generatedFor` 随之失去意义。③ 如果模块数涨到几百、图超过 1MB，一次给全会变成启动负担，
那时改分页 / 按模块取（客户端已经在按模块渲染）。

## 2026-11-27 · #90 收尾：documents crate 与 `spec-documents.md` 一并删除

**背景**：2026-11-21 的 #90（JoeWest9966 拍板）只把 `documents` 从发行面摘掉（`MANIFEST` /
`ROUTES` / `capabilities` 不声明、`nous-server` 不再依赖），crate 按「保留在 workspace 但不再是
产品面」留在盘上。结果是库里躺着一具**孤岛**：17 条 `RouteInfo` 模板、`DocumentWriter` /
`DocumentReader` 两个 trait、`service.rs` 的泛型服务，**零 handler、零依赖、零注册**，而
`docs/spec-documents.md` 顶部还写着「#48 已落地」。文档与实情相反，比没有文档更坏。

**决定**：把 `crates/Nous/Documents` 整个目录、`docs/spec-documents.md`、workspace `Cargo.toml`
里的 `nous-documents` 依赖、`docs/plugins.md` 的 `documents` 行与目录计数一并删除。
`documents_off.rs` **保留**，改写成回归守卫：将来谁把 `/v1/documents/*` 加回来，它立刻红。

**为什么**：内容真相只有四个 git 私库（#90 已定），`documents` 若活成产品面就会有第二条修订链
（`document_revisions` vs `presets_revisions`）和两个写通道。删干净让「盘是唯一真相」在代码结构
上也成立，不再靠一行 `frozen` 备注遮着。

**不动的东西**：`nous-durable` 的 `documents` 表与 `scan_documents` / `write_document` 是**数据库
存储层**，被 sessions 与 `Data_DataManager` 的统计用着，和这个应用层端点模块同名不同物，一个字
没动。`docs/decisions.md` 里 2026-11-20/21 的 #86/#90 历史叙述也原样保留。

**反悔点**：与 #90 的同一个反悔点（没有 git 私库却要编辑内容 / 引擎必须持有半成品草稿 / 私库被
外部改坏需要第二副本）。真到那天，重开 documents 要**先把 crate 从 git 历史里捞回来**，并先改
`wire.md`、回答「两个写者谁签字」——不能悄悄把 `documents_off.rs` 删了当没事。

**成品按提交号挂在滚动预发布 `ci` 上：CI 自动出一份，开发机可以补一份同名覆盖**（2026-11-27）

**决定**：能部署的最小单位是整仓链接出的那一个 `nous-app`，所以产物只能**按提交**取，不能按
模块取。落法是**一个**滚动预发布 `ci`：文件名 `nous-app-<sha8>-x86_64-unknown-linux-musl`
（带 `.sha256`），只留最近 5 份；打 `v*` tag 时另发永久 Release，正式版本号仍由 `v*` 决定。

**谁来编 —— 两条路，同一个名字**：
- **自动**：`.github/workflows/package.yml` 每次推 main 编一份（4 核 runner，15–25 分钟）。
  它**不在任何人的等待路径上** —— 推完就走，成品迟早在那里。
- **快通道**：`./scripts/publish-ci.sh`（开发机上编好，增量 30 秒 / 冷编译 3–5 分钟）。
  名字、校验码、清理规则与自动那份完全一致，所以**后到的覆盖先到的**，不会出现两个版本。

**为什么不用「每个 sha 一个 Release」**：几百个 release 之后 `gh release list` 没法看，而且每个
都带 tag。滚动一个 pre-release + 文件名带 sha，既能按 sha 取货，也不污染 tag 空间。
**为什么不把产物进仓**：静态二进制几十兆，进 git 会让 clone 永久变重，历史也无法清理。

**为什么不把 CI 当主要出包手段**：GitHub 标准 runner 4 vCPU / 16 GB，编这个 workspace 的 musl
release 要十几分钟；开发机 32 核同一件事是分钟级。所以 CI 只负责「任何提交都有货」这个保证，
真要马上拿到手就走快通道。**这两件事分开，不要让日常开发循环去等 CI。**

**`publish-ci.sh` 的守卫**（都是为了「按 sha 取货」这句话是真的）：产物不是 64 位 ELF 拒发；
`ldd` 里有动态依赖拒发（j1900 只跑静态）；工作树脏拒发（产物对应不了任何提交），真要用得加
`--dirty`，名字里带 `-dirty`，取货的人一眼看得出。

**反悔点**：① 如果 `ci` 那个 tag 碍事（`git describe` 变脏），换成不用 tag 的存储，资产名规则
不动；② 5 份不够回滚就改大保留数或改按天保留；③ 如果自动那份从此没人取（大家都走快通道），
把 `push: branches: [main]` 从工作流里删掉，只留 `workflow_dispatch`，`publish-ci.sh` 一行不用改；
④ 如果开发机不可用，退路是自动那份 —— 这也是保留 CI 那条线的主要理由。

## 2026-12-02 · 模块版本对照：**扩关系网插件 + 一次请求拿全 + 不做比较**

**决定**：`AboutME_ModuleRelationshipNetwork` 加第二条端点 `GET /v1/modules/updates`，把
「这个产物里各模块的版本」与「仓库 `main` 上各模块的版本」并排放出去。Desk 的插件页据此增益
「有没有新版」。

五条具体选择：

1. **扩老插件，不新建。** 它已经在 `build.rs` 里扫过每份 `plugin.toml`，握着「模块全名 ↔ 包名」
   这份唯一对应关系；新建插件就得再拉一份模块清单 = 第二个真相。
2. **`current` 走编译期内嵌。** `build.rs` 顺手把 `version` 也抄进静态表（`PLUGIN_VERSIONS`）。
   这条端点要回答「**这个二进制装着什么**」，运行期读盘会得到「盘上此刻有什么」——
   `j1900` 只跑产物、源码不在，两个问题的答案本来就会分叉。
3. **`latest` 走一份生成物清单，一次请求。** 仓库根 `plugin-versions.json`
   （`scripts/plugin-versions.py --write-json`，`verify.sh` 0e 段用 `--json-check` 钉住不漂）。
   端点只拉这一个文件。**不做 per-module GitHub API**：31 个模块 = 31 次请求，未认证 60 次/小时/IP，
   进一次设置页就把预算打满，私有仓还要 PAT。
4. **内核不做 semver 比较。** 回包里没有 `outdated` 这类状态位，只有 `current` / `latest` /
   `currentSource` / `missing` / `onlyInManifest`。比较是展示层纯函数（预发布、build metadata、
   非 semver 字符串都要处理）；同一件事两个算法迟早分叉。
5. **上游失败永远 200。** `available` / `stale` / `error` 三个字段说清楚，5xx 会被客户端当成
   「端点坏了」而整块消失。`available:false` 明确不等于「全都是最新」。

**`currentSource: "release"` 这件事单列**：模块 `plugin.toml` 没写（或写错）版本时，`current: null`
+ `currentSource:"release"`。现有 `/v1/capabilities` 对这种情况回落成发行版号并标 `versionSource`；
版本对照里**不许**照着回落 —— 拿发行版号跟模块清单比，会把「某个模块落后」说成「引擎落后」，
那是假结论。

**为什么不是 Desk 直连 GitHub**：客户端会多出第二个网络目的地、第二个 token、第二条失败面，
而「一个地址、一个 token」是这套架构最值钱的约束。同理也不让 Desk 建 module→repo 映射表。

**反悔点**：① 要把 `latest` 定义成「最新 release tag」，只换 `NOUS_UPDATES_SOURCE` 与解析层，
回包形状不动，但要同步改 `wire.md` 那一节的语义；② 仓库挪到私有托管 / 需要鉴权，用
`NOUS_UPDATES_TOKEN`，形状仍不变；③ 如果模块数涨到几百，`modules` 一次给全仍远小于 1MB，
不必分页；④ 如果哪天要在客户端做「一键升级」，那是另一条链（需要写盘 / 重启），
本端点不承担。

## 2026-11-28 · 资源条目「复制」：`POST /v1/{skills,prompts}/duplicate` 整目录复制

**选了什么**：给 `Skill` / `Nous_Prompts` 各加一条 `POST /v1/{skills,prompts}/duplicate`，
body `{name, to}` → 201 `{name, to, files}`；整目录复制（含子目录 / 附件），跳过点开头与
`node_modules`，把 `nous.json` 的 `name`（技能另改 `SKILL.md` frontmatter 的 `name:`）改成 `to`，
**不 commit**（落盘归它，提交归 publish）。共用实现落在 `nous_repo::duplicate_entry`。

**为什么另开一条端点，而不是让客户端「读原文 + `create`」**：`create` 只收骨架字段
（技能 `description` / 提示词单 `body`），带 `references/` 子目录和二进制附件的技能根本拷不全，
拼出来就是一条缺附件的残废技能；`PUT /file` 只收文本，也补不了。整目录复制必须在盘面层做。
扩展早有 `POST /v1/extensions/duplicate`（`ext_admin`），这次把技能 / 提示词补齐，三种仓同一个动词
同一个回包形状，客户端一个 `resource_op(kind, "duplicate", {name,to})` 全吃。

**为什么 `to` 必填、客户端给默认值**：与扩展的 duplicate 一致（`to` 必填、重名 409 原话照登）；
「复制成 `<名字>-copy`」是客户端决定，内核不替它猜名字。

**版本**：规则 8「端点契约新增 = minor」，`Skill` / `Nous_Prompts` 0.4.0 → 0.5.0。
`plugin-versions.py` 的考古按 `meta::ROUTES` 判端点增删，**抓不到插件 `routes()` 里新增的端点**，
所以这两条是**手改 minor**（不是脚本推出来的）—— 这也是为什么要写进这里。

**反悔点**：① 若以后要「复制时改一下 description / summary」，给 duplicate 加可选覆盖字段，
或客户端复制完再 `PUT /file`，别把 duplicate 做成半个 create；② 若扩展也想改成「不动 `file`/`entry`
句柄」的纯拷贝，把 `unbind` 从默认 true 调到统一口径时，三仓一起看，别只改一边。
## 2026-12-02 · 模块运行时启停做到 L2：端点真 404，后台循环不停（Nous#95）

**决定**：`Device` 插件持有唯一的运行时覆盖集（内存 `RwLock` + `$NOUS_DATA/module-toggles.toml`），
`Server` 只装配一次、建一张启动期 `(method, path) → module` 表，请求期 middleware 查覆盖集。
关掉的模块让 `/v1/_routes`、`/v1/capabilities`、`/v1/openapi.json` 三处一起消失，端点回
`404 {"error":"module_disabled","module":"…"}`（与 axum 空 404 可区分）。**不停后台循环**：
dispatcher 的节拍与在途轮次照旧；已经在跑的 SSE 不硬断，自然收尾。界面要不要标注「循环还在」由客户端负责。

**为什么 L2 不是「关了就等于卸载」**：清单（`docs/plugins.md` / `plugin.toml`）是发行版的身份，
运行时覆盖只是进程里的一层开关；重建 router 会打断在途请求，停 dispatcher 等于把「端点不可见」
偷偷升级成「任务不再跑」——那是 L3，要另开契约票。L2 只承诺三件事：新请求 404、三处视图同源、
`requestId` 幂等可重放。

**为什么 required 模块也关不得**：`Device` 自己 required；它一关，自省三件套和开关端点一起消失，
客户端再也不知道「关了什么」。写端 422 挡住，`line_enabled` 里还有一道防御闸（手工改 TOML 也不生效）。

**为什么 middleware 不重建 router**：插件的 `routes()` 是端点的唯一真相；router 只在启动时装一次。
再建一份「按开关重新 mount」的 router 等于让端点归属出现第二份实现，而且会切断正在跑的 SSE。
查找表从同一份 `routes()` 声明折出，只回答「这个路径归谁」，不回答「怎么回包」。

**反悔点**：若需求升级到「关模块 = 停它的后台任务/释放进程」，那要重新定义模块生命周期
（启动/停止/重启的状态机、任务收敛语义与跨重启的覆盖顺序），并在 `wire.md` 改 L2 的措辞；
不许在 middleware 里顺手 `abort` 任务。若模块数涨到需要热插拔编译，清单那一层也要跟着改成可重装。

## 2026-11-29 · #97 vendor 重划与改名：包名只在 Pi 三件上跟着换

**拍板**：`ai` / `chord` / `durable` 归 `Pi` 且包名跟着换（`pi-ai` / `pi-chord` / `pi-durable`）；
`Dispatcher` 归 `Trigger`、`Extend-Probe` / `Extend-SDK` 归 `Library`，**包名保留 `nous-*`**。
其余改名（`Routes` / `Runtime` / `Server` / `Store` / `Telemetry` / `Tools` / `Wire` / `Fixture`）
只动 `plugin.toml` 的 `name` 与目录，包名不动。

**为什么**：包名进 `Cargo.toml` 依赖键与 `use` 路径，换一个要跟 237 个文件；Pi 三件的语义
（上游 `rpi@v0.24.2` / `pi@v1.5.2` 出身）值得这份代价，其余只是命名空间归位。判据
`check-plugins.sh` 的包名检查因此改成与清单 `crate` 列同源，不再现推 `<vendor>-<module>`。

**连字符**：`Extend-Probe` / `Extend-SDK` 是本仓第一次出现「大写段内带 `-`」的全名。
`check-plugins.sh` 的 `NAME_OK` 放开；`_words`（`check-plugins.sh` 与 `layer-paths.sh` 两份实现）
保留连续大写缩写，`Extend-SDK` 不再拆成 `extend-s-d-k`。`provides.capability` 跟着模块派生
（`extend-probe` / `extend-sdk`），不保留旧值。

**反悔点**：若真要让非 Pi 模块也换包名（或 `ai-providers` 拆出来），那是一次全仓
`cargo rename`，得单独一票、单独判据（`cargo metadata` 全量 + `Cargo.lock` 重建），
不在 #97 里顺手做。

## 2026-11-29 · #98 presets 补身体：版本从 0.2.1 起，不按新目录从 0.1.0

**决定**：新建 `crates/Nous/Presets`（包 `nous-presets`），但 `plugin.toml` 的 `version`
填 **0.2.1**，不是 0.1.0。

**为什么**：规则 8 的版本按仓库痕迹机械推（`scripts/plugin-versions.py`），端点先于目录：
#60 搬家时 `presets` 那 13 条已在 `meta.rs` 的 ROUTES 里登记（`9e109e3a` 与 `31116532` 两轮
minor），加目录的这次算 patch。考古推出 0.2.1、`--check` 要求不低于它；填 0.1.0 会被判
「版本倒退」。文档表的起点因此是 `9e109e3a`（不是本票的提交）。

**反悔点**：若将来规定「模块出生前不计端点经历」，先改 `plugin-versions.py` 与
`docs/plugin-versions.md` 的口径，再回头统一降版；单独降 `presets` 会让 `--check` 红。

**#118 补记（依赖边）**：上面只说了版本口径，没说 `plugin.toml` 的
`[requires] nous-presets-admin` 是怎么回事 —— 那是**薄壳转发的暂时形态，不是真实语义依赖**。
那 13 条读端点要的是模板私库根与名册投影，不需要管理面的形状闸 / 引用解析 / 写面；
`/v1/modules/graph` 把这条边画出来，会让读图的人以为读面依赖写面（实际正好相反）。
拆 handler 的方案 `crates/Template/Presets/src/lib.rs` 头注释里已经写着「把那 13 条拆出来
是另一票」，口径以那条为准，这里不重复第二套。

**为什么不能顺手删这一条边**：它被两处咬住 —— `scripts/check-plugins.sh` 把 `[requires]`
与 `cargo metadata` **双向逐条比对**（真实 Cargo 依赖必须写在 requires 里，少写多写都红）；
`docs/dependency-graph.toml` 里也有 `nous-presets = ["nous-presets-admin"]`（`scripts/verify.sh`
§4e 只许契约图里那几条边，图里没有就红）。只删 `[requires]` 让 check-plugins 红，
只删图里的边让 verify 红，只删 Cargo 依赖让两边一起红 —— 三处是同一条边的三个写法。

**反悔点（真拆 handler 那天）**：四步按顺序走，别跳、别并 ——
① 删 `crates/Template/Presets/Cargo.toml` 对 `nous-presets-admin` 的依赖（handler 搬进本 crate）；
② 删 `crates/Template/Presets/plugin.toml` 的 `[requires]` 那行；
③ 删 `docs/dependency-graph.toml` 的 `nous-presets = ["nous-presets-admin"]` 边，并同步
`docs/streaming.md` §7 的人读版（两处逐行相等，只改一处 = 空跑的绿）；
④ **端点归属（13/19）不动** —— 拆的是实现，不是账：那 13 条仍归 `Presets`、19 条仍归
`Presets-Admin`，URL 一格不改。
判据是 `check-plugins.sh` 与 `verify.sh` §4e **两条同时绿**（任一红 = 顺序做错了），
不是「删干净了就算完」。

**破的是谁**：只有读 `GET /v1/modules/graph` 的人（少一条边、图更准）；协议形状、URL、
`capability`、客户端都不动。

## 2026-11-29 · #99 端点模块整理：Template / Settings 两家 vendor，7 个模块改名

**决定**：`Sessions` / `Repo` / `Prompts`（原 `Nous_Prompts`）/ `Presets` / `Presets-Admin` /
`Combos` / `About_Modules`（原 `AboutME_ModuleRelationshipNetwork`）改成这些全名；
预设 / 模板域整体迁到 `Template`，设置 / 信息页域迁到 `Settings`（`AboutME` vendor 删除），
`Prompts` 归 `Library`。**包名一律不动**（`nous-sessions` / `nous-repo` / `nous-prompts` /
`nous-presets` / `nous-presets-admin` / `nous-combos` / `aboutme-module-relationship-network`），
只有目录与全名换 —— 跟 #97 的 Pi 三件不同，这次不给 cargo 加改名面。

**为什么**：vendor 是出品方（规则 10），不是功能分类；但 #98 之后 `Presets` 已经是一个有
身体的模块，`presets` / `presets-admin` / `combos` 同用 `NOUS_PRESETS` 数据根，却分别挂在
`Nous` 下，看不出它们是一家。`Template` 让「同一份模板数据的三张脸」归到同一出品方；
`Settings` 让 About 面板不再是孤零零的 `AboutME` vendor。`About_Modules` 是短名（第一段
`About` 不是 vendor），目录按 #99 票面写成 `crates/Settings/About_Modules`，不做 PascalCase
折叠 —— 这是规则 12 唯一的「带 `_` 却不以 vendor 开头」例，判据按「第一段是不是任何已知
vendor」区分，不再一律剥第一段。

**版本**：7 个模块各涨 minor（身份变更，规则 8）：`Sessions` 0.9.0、`Repo` 0.8.0、`Presets`
0.3.0、`Presets-Admin` 0.4.0、`Combos` 0.3.0、`Prompts` 0.6.0、`About_Modules` 0.4.0。
端点归属、URL、capability（除 `About_Modules` 的 `module-relationship-network` →
`about-modules`）都不动；协议形状不变。

**破的是谁**：客户端（NousDesk）按模块全名对能力表，7 个名字变了要跟（`NousDesk#28`）；
旧产物仍报旧名，客户端按 `module_aliases` 过渡。服务端调用方只认 `/v1/*` 路径，路径一格未动。

**反悔点**：若以后要把包名也改成 `<vendor>-<module>`，那是一次全仓 `cargo rename`，得单独
一票、单独判据（`cargo metadata` 全量 + `Cargo.lock` 重建），不在本票里顺手做。

## 2026-12-04 · #102 上游死链：证据落在镜像目录**之外**，成功一次就清零

**决定**：`dead` 只由 `refresh` / `check` 出网后 git 的错误分类产生，四种证据存
`data/upstream/.health/<name>.json`；`refresh` 或 `check` 成功一次就整份删掉（连败计数清零）。
分类顺序是 `gone` → `auth` → `moved` → `unreachable`；错误回包状态码是 **502**，
形状 `{error, source, kind}`，老字段 `error` 保留。

**为什么**：

- 证据放镜像 `.git/` 里不行：首拉就 404 时镜像目录根本不存在，`mirror()` 以
  `.git/` 是否存在判 ready —— 为了存证据去建空 `.git` 会把「没拉过」谎报成「ready」。
  放兄弟目录 `.health/` 就没这层耦合。票面建议「计数进 `CheckCache`」，但 `CheckCache`
  的 `head` 是必填的成功侧产物（`check` 失败时根本没有 head），硬塞会把「没检查过」
  和「检查失败」混成一份；所以计数单独落盘，口径仍是「连续 `unreachable` 三次才判死」。
- 空仓（`ls-remote` 一个 ref 都没有）算 `repo-gone`：git 自己会跟重定向，分不出
  「改名后空仓」还是「被清空」；两者都不再有远端更新，按票面并进同一档。
- 成功一次就清零，而不是只在 `refresh` 清：`check` 的 `ls-remote` 也是一次真实出网，
  能答上话就证明远端活着；网络抖过来的源不该红一星期。
- `gone` 排在 `auth` 前：私有仓在 https 下就是回 404，而
  `Could not read from remote repository` 在「仓没了」和「ssh 拒认」里都会出现；
  前者更可能是地址问题，后者需要用户补凭证 —— 反过来排会把删仓说成「要凭证」。
  真分不出来的（私有仓 404）就按票面归 `repo-gone`。
- 502 而不是 500：死的是网关那头的仓库，不是我们算错；也用 500 会跟本地错误（盘满、
  镜像目录坏了）混成同一档，而那一档**不**标 dead。

**反悔点**：若客户端开始依赖「错误里直接带 `dead:true`」而不是重拉概览，得给
`RepoError::Upstream` 加一格并用它做 502 回包；`unreachable` 的三振阈值若要按源配置，
`DEAD_STRIKES` 就得从常量挪进 `sources.json`（现在是一个全局常量）。

## 2026-11-29 · #100 删订阅的两个语义：purge 只删镜像；孤儿是 `orphan` 不是消失

**决定**：① `POST …/upstream/purge` 只删 `data/upstream/<name>` 目录 —— **`sources.json` 不动、
已导入技能不动**，「摘脚标 / 删订阅行」是客户端自己的事（两个动作本来就不是一件事：
删缓存可逆、删订阅不可逆）。源不在订阅表 → 404，不是 200（和 pin 同款，宁可响得明显）。
② `states` 的 `remote` 多一档 `orphan`：脚标指向的源已不在订阅表时，那条技能**照常出现在
`skills[]`** 里，`remote:"orphan"`（`local` 口径不变：本地 vs 镜像，镜像没了就是 `unknown`）。

**为什么**：删订阅是三个动作（摘脚标 → 删订阅行 → 删镜像），顺序不同、失败点不同。内核只做
最钝的那一个：删盘上缓存。订阅行由客户端整份替换 `sources.json`（已有端点），脚标由客户端改
`nous.json` —— 谁也不在一次 HTTP 里顺手替另一个人做决定。
孤儿必须显形：`states_against` 原来 `self.source(..).ok()` 失败就整条清空，手改 `nous.json`
造出的孤儿于是没 chip、不进带子、治理页看不见，永远不会被修。一档 `orphan` 让界面能说
「这条的源没了」，而不是假装它不存在。

**破的是谁**：`/v1/repos/:repo/upstream/states` 的 `remote` 值域多一个；客户端如果对 `remote`
做过穷举匹配（NousDesk #29 的 chip）要认 `orphan`。其余字段、路径、状态码不变；`purge` 是新
端点，谁都不破。

**反悔点**：若「删订阅」要变成一次原子操作（客户端只发一条请求、内核全包），那是 `#29` 走完
之后的事 —— 到时要加的是「purge 同时删订阅行」的**另一个**端点（带 `requestId` 幂等锚），
不是把语义偷偷塞进现在这个（它现在是无状态、幂等、只管盘）。

## 2026-11-29 · #101 订阅源头像：取图只在新订阅那一刻，端点是缓存优先的字节流

**决定**：① 取图只发生在 `POST …/sources` 的**新增**源上（`Upstream::subscribe`）；内部写者
（`pin` / 首拉基线 / `write_sources`）一律不出网，`write_sources` 仍是纯盘面。② `sources.json`
那行只存 **owner 名**（`avatar:"<owner>"`），文件按 owner 定位 `data/avatars/<owner>.png` ——
换缓存目录不用改表。③ `GET …/upstream/avatar?owner=` 是 **cache-first 字节流**
（`image/png` + `max-age=604800`）；命中不出网，取不到一律 **404**（不是 500），客户端当
「没有头像」处理。④ 失败不写 `avatar` 键、订阅照常成功，之后问端点还有机会补。⑤ owner 过
GitHub 白名单（字母/数字/连字符 ≤39），只拼 `https://github.com/<owner>.png?size=64` 一个固定
模板 —— 白名单同时是 **SSRF 防线**，owner 不进域名/协议位。

**为什么**：

- 取图是 IO，塞进 `write_sources` 会让 pin / 基线这类「只改盘上版本」的写入也去出网，失败还得
  决定要不要回滚。拆出 `subscribe`（async）后：出网只收在订阅这一个入口，内部写者保持纯。
- 已存在同名源「不动」：客户端没有理由改写 `avatar`，而它决定头像端点认不认这个 owner；
  听盘上的才不会因为一次整份替换把好头像抹掉。
- 存 owner 不存路径：路径是缓存位置（可换、可清），owner 是订阅的身份。缓存删了还能再取，
  表不用跟着搬。
- 404 而不是 500：没有头像不是服务器故障；客户端本来就要把「没图」当常态（列表行回落字母块）。
- 5s 超时 + 单次 GET：一张头像不该拖住别的请求。

**破的是谁**：`sources.json` 的一行多一个可选键（老文件 `#[serde(default)]` 照样解析）；
`GET …/upstream/avatar` 是新端点，谁都不破。`plugin.toml` 0.9.0 → 0.10.0（新公开面，minor）。

**反悔点**：若「给已存在的源补头像 / 换代头像」要变成用户动作，加一条显式端点
（`POST …/upstream/avatar/refresh?owner=`），不要把取图重新塞回整份替换；若要客户端自己做缓存
失效，`Cache-Control` 从一周改成 `no-cache` 即可，端点形状不变。头像源若从 GitHub 扩到别的
托管（GitLab 等），`avatar::owner_from_url` 的两种写法要按域名拆表，白名单也要按平台各自给。

## 2026-11-30 · #106 导入历史与依赖邻居：账本在 data、历史单独一条读端点、删除只认 purge

**决定**：① 导入历史落在**内核 data**（`data/adopt_history.json`），不进用户技能仓：它是账本，
不是用户内容；追加式只记 `{skill,source,sha,adopted_at,removed_at}`，不记原因、不自动清理。
② 历史并进 `GET …/upstream/tree` 的回包（多一个 `history` 字段，最近在前，空数组 = 没导过），
不新开端点、也不塞进 `adopt` 回包（那时已经导完了，确认层要的是**导之前**能看见）。
确认层本来就问 tree 拿文件清单，顺手带上历史 = 零额外往返；根目录不是一条技能，history 恒空。③ `removed_at` 只在 **purge**
（真删除）时补：archive/restore 是归档往返，不是「删了又导」。④ 邻居在内核按镜像 HEAD 的
已知技能名做**词边界**匹配（`grill` 不命中 `grilling`/`grill-based`），只报
`{skill,present}`，不代做批量；扫不动就当没有，绝不让一次 adopt 失败。

**为什么**：账本属于内核，放用户仓会让「历史」跟着技能目录一起被删、被提交、被 Desk 误当内容；
在 data 根下则随 NOUS_DATA 一起备份/清理，语义清楚。历史必须在确认层出现，因此不能只在
adopt 回包里给。归档可恢复，补 `removed_at` 会制造假事实；purge 不可恢复才是事实上的删除。
邻居是提示，false negative 可以接受，false positive 会吓用户，所以宁可只在边界明确时命中。

**破的是谁**：`adopt` 回包多一个 `neighbors` 字段（老客户端按未知字段透传，不破）；
`tree` 回包多一个 `history` 字段（老客户端按未知字段透传，不破）；没有新端点。
`Repo` 插件 0.11.0（#103 先到）→ 0.12.0（本条，回包新增公开字段，minor）。
老仓没有历史文件 → 空历史、删除腿零变化。

**反悔点**：若客户端需要「一键恢复」或「跨源按技能名聚合历史」，就单独开一条读端点，
不要让 tree 越来越胖；若要记录订阅级操作史，另开账本，别把 adopt 的账本撑成审计日志。
## 2026-11-30 · #103 凭证住进元素页：元数据进 git，值进 `data/credentials.json`

**决定**：凭证是**元素包的一种 `kind`**（`kind:"credential"`），不是新页面也不是新端点。
① 元数据（`host` / `ckind` / `scope` / `tags`）随着包 JSON 进元素仓，跟版本走、可导出、可回滚；
② **值只住 `data/credentials.json`**（`$NOUS_DATA` 下，0600，原子写）；元素 JSON 里**永不出现
`value` 键**（`nous-repo` 的 `put` 深处挡一道，不只靠 routes）；③ `GET /v1/elements*` 对
credential 包的 `value` 一律回 `"***"`，并多一块 `credential:{state,ckind,host}` —— **状态是内核
现算的**，不进 JSON；④ 带 `value` 的保存先对 host 做一次 **5s 最小请求**，401/403/超时/证书
一律 **400 + 原因**、**两份都不落盘**；不带 `value` 的保存只改元数据，值原样留着；⑤ 删包联动删值，
回执带 `references`（哪些订阅源会跟着 401），**不拦删除**；⑥ `sources.json` 加可选键
`credential:"<包 id>"`，缺省 = 匿名；注入用临时 `GIT_ASKPASS` / 临时 key 文件 + `GIT_SSH_COMMAND`，
**值只走 env、不进 argv**；`insecure_tls` 翻成按域 `-c http.<host>/.sslVerify=false`。

**为什么**：

- **元素页是用户已经会操作的地方**：新开「设置 → 凭证」等于让人再学一遍列表/组/包/表单/JSON
  双视图。凭证与提示词、清单一样是「一份可复用的东西」，形状相同就该住在同一处。
- **值不能进 git**：元素仓会被导出、会被 `git log` 翻、会被 Desk 整份拉。值进了仓就是永久泄漏。
  分成两份文件后，「`rg ghp_ elements/` 无命中」是可以写进验收的硬判据。
- **回包打码 + 状态现算**：客户端拿不到值，「已保存 · 值在内核」才是一句真话；`ready/missing`
  只能由内核判（值文件归内核），让客户端猜就等于两份真相。
- **保存前试探**：存一颗「以为能用」的钥匙比不存更坏 —— 401 当场说，比下次 refresh 才红强。
- **临时文件注入而不是 URL 里塞 token**：URL 会进 `git remote -v`、进 `.git/config`、进日志、
  进 `ps`。askpass 脚本读 env，用完即删，三条泄漏面一起堵。
- **缺值 / 缺包 = `auth-failed`**：那是凭证问题，不会自愈；归 `unreachable` 会诱人「等三天」。
  `#102` 的 `DEAD_STRIKES` 只给网络抖，凭证不给宽限期。
- **组名 = 域**（demo 形式① 用户已拍板）：用途表达在包的 `tags` 上，不靠组名；组名与 host
  不一致标 `mismatch`，让用户自己搬，不替他猜。

**破的是谁**：`sources.json` 的一行多一个可选键（老文件照常解析，不迁移）；`/v1/elements*`
的回包对 credential 包多 `credential` 块与 `fields.value:"***"`、`DELETE` 回执多
`valueRemoved` / `references`、`resolved` 多 `mismatch` 与 `mismatched` —— 都是**加字段**，
老客户端把不认识的键透传即可。端点表一条没新增（`capabilities` / `_routes` 快照不变）。

**没有跟的一条**：票面写「自签证书按域信任（credential 包**或**组上一个 `insecure_tls`）」——
只做了**包上**那一个。理由：信任的对象是那一把钥匙（同一个域下也可以新旧两份凭证，一份走公网
一份走自签内网），组只是分类格；两处开关等于两处真相。组级若真成刚需，加的是「包没有就取组的」
一层回落，不是第二张表。

**反悔点**：若「一个凭证给多个域用」成为常态（同一个 token 服务 GitHub 与内网镜像），
`host` 单值就要变成 `hosts[]`，`groups` 的「组名 = host」校验也得跟着放宽 —— 那是数据形状变更，
要迁移老包，不是加个开关。若 `data/credentials.json` 需要跨机共享（多台引擎跑同一份配置），
这份文件的「内核独占、0600」就自相矛盾，届时得换成外部密钥服务（Vault / SOPS）并让
`Store` 只剩一个适配层 —— 注入路径不必动。若 ssh-key 也要支持 push（现在只给只读用途），
`GIT_SSH_COMMAND` 之外还要处理 `known_hosts` 的首次确认策略，`BatchMode=yes` 那条要重审。

## 2026-11-30 · #107 发布历史是 git 的投影；回滚是「checkout + 再发布」而不是 revert

**决定**：① `GET /v1/trigger-projects/history?name=` 不建 journal / SQLite —— 每条 = 碰过
该项目目录的提交，`version` / `summary` 取那一版提交里的 `nous.json`，`time` 是提交时间。
② `POST …/rollback` 先 `git checkout <commit> -- <name>/`，再走**同一段** publish
（check → build → index → commit → push）；失败照旧 422 + `stage`，一个字节都没提交。
③ `requestId` 必填：先查提交 trailer 的 `Request-Id`，同锚重放回第一次的回执、不再落提交。
④ 发布锁按 `(仓根, 名字)` 分格：同名 409，别的名字 / 别的仓不排队。

**为什么**：历史若另存一份，就必须回答「谁先写、失败了怎么补」—— 而 git 已经回答了。
回滚不 revert：revert 会抵消旧提交，历史读起来像「从没发过那版」；checkout + 再发布留下
一条真实的新提交，客户端看到的仍是「发布了一次」。面数据（`order.json` / `categories.json`）
与内容版本是两码事，回滚只碰项目目录与 `index.json`。

**破的是谁**：两个新端点，谁都不破；`plugin.toml` 0.4.0 → 0.5.0（新公开面，minor）。
重放回执仍是 `TriggerPublish` 那六格（`committed/pushed/pushError/head/branch/ahead`），
不额外塞 `version` / `note` —— 「同锚回第一次回执」的形状必须和第一次一样。

**反悔点**：若「重放回第一次回执」需要逐字节相等（现在 `pushed` 只能回 `null`，因为推没推
不记在提交里），就得把回执也写进提交 trailer 或另存；那会引入一份「回执账本」，先问
「它比 git 多提供了什么」再动手。若历史要跨版本聚合（同 version 多条压成一条），那是在
投影层做的事，不要改 git 的口径。

## 2026-11-30 · #104 版本管理：锚与门面分两格，tag 只从镜像读

**决定**：① `sources.json` 的**锚**继续是 `version.commit`（老字段、老文件、Desk 的
`SourceVersion` 都不动），只**新增**一个可选顶层 `tag` 当门面；外部写者用顶层 `pin` 当锚的，
读进来折进 `version.commit`，写出去只写 `version` —— 不迁移、不造两份真相。② `pin` 请求体
同时收 `pin` 与 `commit`（老客户端零变化），`tag` 可选；给了 tag 就必须在镜像 tag 清单里
**且指向这一版的 commit**，否则 400，回包带 `{tag,tags:[{t,sha,date}]}`。③ pin 会把镜像
**checkout 到目标 commit**（`checked_out` 回执诚实报有没有动），`version` 是每条订阅自己的
幂等序号（`data/upstream/<name>/.git/nous-pin.json`），同一个 `requestId` 重放回第一次的
回执、序号不涨、盘一个字节不碰。④ tag 清单只有一处：**镜像里的 `for-each-ref refs/tags`**
（`refresh` 用显式 refspec `fetch --depth=1 --force --prune origin '+refs/tags/*:refs/tags/*'` 维护；`--prune-tags` 配默认 refspec 在实机不生效），按版本号自然序新→旧；列表的
`tag_orphan` 两种失效都算（tag 被删 **或** 改指向别的 commit，锚还在）；
`latest` / `behind` 也只读镜像（打开面板不联网）。⑤ 新的轻量 `check` 只 `ls-remote --tags`，
**不落盘、不动镜像、不动 pin**（成功失败都不写 cache / Health；判死证据只归 refresh 与 POST check）；出网失败回 200 `unreachable:true`。

**为什么**：

- **锚与门面分家**：tag 是给人看的（UI 胶囊），commit 是给 git 用的（checkout 锚）。上游删 tag /
  改指向时门面失效（`tag_orphan`）但锚还在 —— 回退永远有路。把 tag 也当锚会把「上游改了 tag」
  变成「我们钉的版本凭空消失」。
- **锚名不换**：`version.commit` 已经在 `wire.md`、Desk 的 `SourceVersion`、每一份老
  `sources.json` 里。换成 `pin` 要么迁移（违背「老数据不动」），要么双读双写（两份真相）。
  收顶层 `pin` 只是**读**的兼容口，不是第二份写。
- **pin 必须 checkout**：不 checkout 时「认的版本」和「镜像里看到的那棵树」会分叉（老行为里
  drift 就是这个分叉），版本胶囊切过去后预览到的却还是分支最新版 —— 用户会以为切失败。
- **幂等序号落在镜像 `.git/` 里**：跟镜像同生共死；purge 掉镜像，旧的 requestId 也就没有
  replay 的意义了（没有镜像是另一条错误，不该假装成功）。`requestId` 不带时照常钉，只是没有重放保护。
- **tag 只在镜像里查**：新存储就是第二个真相。代价是 refresh 要抓 tag（见反悔点），换来
  `tags` / `latest` / `behind` 全部离线、可复现。

**破的是谁**：`Source` 多两个可选键（`tag` / 读侧 `pin`）；`UpstreamStatus` 加
`cur/cur_sha/latest/latest_sha/behind/tag_orphan`；pin 回执加 `pin/tag/version/checked_out/requestId`
（`commit` 保留）；两条新端点 `GET …/upstream/:id/{tags,check}`。老调用 `{name,commit?}` 一字不改
照样 200。`Repo` 0.10.0 → 0.11.0（新端点，minor）。

**反悔点**：① 如果 tag 抓取在真实大户仓上把镜像撑到不可接受（`fetch --depth=1 --tags` 每个 tag
一份浅树），换成「tags 端点在请求时 `ls-remote` + 只对当前 tag 取日期」，但那时 `tags` 不再离线，
`latest` 要改从 check 缓存读 —— 先把这条写进 wire 再动。② 如果 Desk 需要「按 tag 排序看全部
commit 历史」（无 tag 仓），不要往 tags 端点硬塞 commit 列表；另开 `…/commits`，形状单独定。
③ 幂等序号若以后要跨 purge 存活，把 journal 移到 `data/upstream/.pins/<name>.json`
（与 #102 的 `.health/` 同款），代价是「镜像没了却回执说钉过」的错位要单独处理。

**#104 补记（评审自纠）**：pin 的幂等回执按 wire「幂等回执的提交边界」写 —— **回执先就位，
再改 `sources.json`**；后者失败就把旧回执放回（没有就删），锚与盘面都不变，重放当全新请求。
两个文件不能同一事务，崩溃窗口仍在（回执落了、sources 没落），所以不把这条当“原子”宣传。
锚允许 7-39 位前缀：`tag_orphan` / `behind` 与 tag 的完整 sha 比对用前缀匹配（老数据不迁移）。

## 2026-11-30 · #105 License 识别：只在 refresh 判一次、只给 adopt 拷声明

**决定**：① 判定发生在 `refresh` 的 checkout 之后，**每次 refresh 重判**（上游可能换协议），
结果写 `sources.json` 的可选键 `license` / `license_file`；缺键 = 老数据没判过（读端点不补键、
不迁移）。② 只看 **git HEAD 根树**里的 `LICENSE` / `LICENSE.*` / `COPYING` / `COPYING.*`
（不区分大小写）—— 镜像开了 sparse checkout，根目录文件本来就不落工作树。③ 文件头扫前 8KB，
只认五个常见家族（MIT / Apache / GNU GPL 系 / Mozilla / BSD），认不出回 `custom`；没有文件回 `none`。
④ `adopt` 时 `license != "none"` 且有 `license_file`，把那份声明逐字节拷成
`packages/<skill>/LICENSE.upstream`；不写进 `nous.json`、不进 `AdoptResult.files`
（伴随文件，引擎 read 包时不解析）。上游那个 commit 里已经取不到文件 → 跳过；
但**写盘失败要报错**，不静默少一份声明（MIT 的硬要求）。⑤ 概览每行显式回 `license`（老数据 `null`、
判过没文件 `"none"`）+ 有文件时的 `license_file` —— `Source` 自己的 serde 对这两个键
仍是 `skip_serializing_if = None`，`null` 在 routes 那一层补。

**为什么**：

- 只有 **adopt（拷进用户元素仓）** 构成再分发；订阅 / 钉版本（镜像在 `data/upstream`，不进
  用户 git 仓）不构成。所以识别只服务 adopt 这一步，面积极小 —— 不拦、不判合规、不解析全文。
- 每次 refresh 重判而不在读取时现算：`sources.json` 是订阅的身份，判过的结论要能离线看；
  现算会把「打开面板」变成读盘 + git 操作（现在概览只读盘不联网）。
- 只认文件头常见串：这是给 Desk 确认层亮一行提示，不是律师。认不出给 `custom` 比硬猜诚实。
- `none` 不拷也不拦：内核不是执法的，「自行确认」的黄字归 Desk 确认层。

**破的是谁**：`sources.json` 一行多两个可选键（老文件 `#[serde(default)]` 照样解析）；
概览回包多两个字段（老客户端忽略未知键）。不加端点，`plugin.toml` 版本不变。

**反悔点**：若要更准的 SPDX（`GPL-2.0-or-later`、双协议），得在判定里加全文结构解析，
而不是继续加字符串；若 `LICENSE.upstream` 将来要进 `nous.json` 元数据，先确认 Desk 的包
读取不会把它当正文；若要拦住 `none` 的 adopt，那是产品决策（内核加 `allow_none` 入参），
不要偷偷在现有 `adopt` 里改语义。

## 2026-11-30 · #109 发布锁补完：409 带 `stage:"lock"`，cargo 每步进/出各一行日志

**前提**：#107 落地时已经把「同名发布互斥」做了（`publish_gate`，`publish` 与 `rollback`
共用 `publish_locked`，`try_lock` 的 guard 天然覆盖所有退出路径含 panic）。本票**不新造
第二把锁** —— 那会让同一件事有两份真相。本票只补 #107 没做的三件。

**决定**：① 409 的 body 从 `{error}` 补成 `{error, stage: "lock"}` —— `stage` 与失败那
422 的 `stage` 是**同一个词表**（`check`/`build`/`index`/`commit`）多一个 `lock`，
客户端不用给「现在不行」单开一条分支。`error` 文案不变（`触发器正在发布：<name>`）。
② `run_cargo` 每步**进/出各打一行**日志（`nous-trigger: 发布 <name> → cargo check 开始 /
通过（Ns）/ 失败（退出码 N，Ns）`），部署侧 `journalctl -u nous-app` 就能看进度，不用等
这个同步长请求回包。日志不属于回包契约。③ 补齐 **publish 侧**的三条验收测试（#107 只测了
「rollback 被在飞的 publish 挡住」，没测「publish 被在飞的 publish 挡住」），
并补一条「不同名字互不挡」—— 那条**轮询到 cargo 真起跑**（target 目录出现）才打第二次，
不用固定 sleep（固定时长在慢机器上等于空跑的绿）。
⑤ `409` 的构造收进 `refusal.rs` 的 `conflict_at(stage, msg)`：`refusal.rs` 是「哪一种失败
回哪个状态码」的唯一一处，在 `projects.rs` 里直接 `HttpRefusal::new(409, json!)` 等于长
第二份映射。
④ job 化（jobId + 轮询/SSE）**明确不做**：五步里用户没有任何可做的动作，失败已带 `stage`；
批量发布 / 超 10 分钟 / 要可取消时再上 job 骨架（那时 #107 / #108 搭同一条）。

**为什么**：

- 409 加 `stage` 而不是新开一个错误形状：客户端已经在按 `stage` 分支（422 那条路），
  多一个值比多一条 `if status == 409` 便宜；也让「为什么没发出去」在日志/回包里同构。
- 日志按 `name` 而不是只按 `step`：并发时两条 `cargo check 开始` 分不清谁是谁，
  而这正是本票要解决的场景。
- 不持久化锁：引擎重启锁自然清零，发布反正从头再跑；落盘就要处理「上次没释放」的陈旧锁。
- 锁粒度是 `(仓根, name)`：不同触发器、不同私库互不挡，没有理由互相排队。

**破的是谁**：`POST /v1/trigger-projects/publish` 的 409 多一个 `stage` 字段（只增不改，
老客户端读 `error` 不受影响）；`POST …/rollback` 的 409 同样。成功路径、回执形状、
其余端点一个字没动。`plugin.toml` 0.5.0 → **0.6.0**（规则 8：**改回包形状 = minor** —— 409 的 body 从
`{error}` 变成 `{error, stage}` 就是形状变化，不是 patch）。

**反悔点**：若要「发布进度条」（真需要中间进度而不是一行日志），那才是 job 骨架 —— 加
`POST publish` 回 `{jobId}` + `GET /v1/trigger-projects/publish/:jobId`，把现在这把
`publish_gate` 换成 job 表里的 `running` 行；不要在这条同步端点上叠 SSE。若同一触发器
要允许**排队**（点两次等于发两次），把 409 换成队列 + 请求体带 `requestId` 幂等锚，
那是另一个端点（发布现在**没有**锚，回滚有）。

## 2026-12-04 · #114 账本补「谁敲的 / 什么参数」：`fired_by` 存 actor id 原样，`params` 在写入路径截 4KB

**决定**：`fires` 加四列（`fired_by` / `event` / `params` / `params_truncated`），迁移只
`ALTER TABLE ADD COLUMN`、**不回填**；`GET /v1/triggers/{code}/fires` 在同一路径上扩三件事
（每行带这三样 + 截断标记、回包并进 `counts`、`since` 当 `fire_at` 游标）。

**为什么**：

- **`fired_by` 存 actor 的 id 原样，不拼 `kind:id`。** 账本要回答的是「谁敲的」
  （`webhook:github` / `tick:09:00` / 用户 id），而 kind 的三值语义已经记在 durable 的
  entry 上。拼成 `system:webhook:github` 就是第二份真相，两边迟早对不上；而且排障的人
  读的是 slug，不是 kind 前缀。
- **`event` / `params` 存 JSON 原文，不解析。** 账本只负责记。存原文意味着我们哪天改了
  解析规则，历史账不会被读成另一个意思。
- **4KB 截断在写入路径上（`record_fire` 里），不在读的时候。** `event` 与 `params` 两列
  **各算各的**（票面：事件本身可能很大），`params_truncated` 是「任一被截」—— 字段名不改，
  只是语义扩到两列；截断与标记
  同一次 INSERT 落盘，两者不可能对不上；反过来（读时截）会让「库里多大」和「回包多大」
  变成两个数，备份也照样被撑大。按字节截、退到 `char_boundary` —— 上限是「别让账本变成
  附件库」，不是「保证截断后是合法 JSON」。
- **`since` 是 `fire_at` 严格上界，不是 offset。** 翻页期间账本还在长（新触发不断插到最前），
  offset 会让第二页漏行或重复；时间戳是账本自己的顺序键，插新行不影响旧页。
- **`counts` 永远是整个账本的**，不随 `limit` / `since` 缩水。否则「共 N 条」会跟着翻页变，
  Desk 就没法判断翻到头了没有。它和 `GET /v1/triggers` 的 `counts` 是同一份 `GROUP BY state`
  （同一个 `fire_counts`），不是第二套计数器。
- **老账不回填。** 补列之前那批行三列为 `null`，读成「当时没记」，不是「没人敲」。
  回填要么编造（假数据进排障台），要么留一个「猜的」标记 —— 两种都比空更坏。

**破的是谁**：`GET /v1/triggers/{code}/fires` 的回包形状（`counts` 新键、每行四个新键），
所以 `Trigger_Core` 涨 minor（0.6.0 → 0.7.0）；`Store` 只是内部签名与列（0.3.0 → 0.3.1）。
客户端（NousDesk `feat/trigger-history`）按「老引擎回 null 字段照收」写的，所以旧引擎配新
客户端仍然能画；新引擎配旧客户端时旧客户端忽略未知键 —— 两个方向都不用改客户端。

**#114 review 补的两件（同一票的收尾）**：① `POST /v1/triggers/{code}/fire` 收可选 body
`{event, params}` 并走 `fire_with` 落账（请求契约扩展 = minor，`Trigger_Core` 0.9.0 →
**0.10.0**）—— 真实点火路径（这条与将来的 webhook / tick）必须记 actor 与收到的参数，
不许只有测试里的 `fire_with` 会记。② `event` 与 `params` 各有各的 4KB 上限、
`params_truncated` = **任一被截**（字段名不改，`Store` 0.3.1 → **0.3.2**）：事件本身也可能很大。

**反悔点**：如果以后要给 `params` 存**完整**正文（比如「点这一行重放那次 webhook」），
4KB 上限就得挪到一张单独的 `fire_payloads` 表、账本只留摘要与长度 —— 不要在 `fires` 上加
一列 `params_full`：那会让每一次 `SELECT * FROM fires` 都可能拖出附件。若 `since` 翻页在
真机上出现「翻到一半账本被 purge」，得让回包带一个「更早的账已被删」的信号，而不是让
客户端一直按空页往下点。

## 2026-12-04 · #115 草稿清单校验：判据单一来源 `manifest_issues`，端点只做投影

**前提**：发布闸 `nous_repo::validate_manifest` 已经是触发器清单的唯一判据（`wire.md` 169 行），
但它只回**第一句** `Option<(field, problem)>`，且读盘 —— 编辑器要的是「没保存的草稿，
一次回全部问题，每条带行号」。Desk 半边已选 C（行内气泡 + 头部计数，见 NousDesk
`demo/trigger-validate/`）。

**决定**：
① 判据抽成 `nous_repo::manifest_issues(dir_name, manifest, text) -> Vec<ManifestIssue>`，
**一次算全部问题**（不是遇到第一个就停），每条带 `line`。`validate_manifest` 改成取这份的
第一句（`field：problem` 形状不变）—— 「编辑器说行，发布就必须行」靠的是两处**同一份函数**，
不是两份长得像的判据。**发布闸行为是有意收紧的**：判据里新增了「未知顶层键 / `default` 与
`type` 打架 / `category` 必须全字符串」三条，原来能过的坏清单现在会被拦（这正是票面点名的
缺口）。反悔点：若某条新判据在真实清单上误伤，先改 `manifest_issues` 那一处（validate 与发布
同时松），不许在发布侧单开豁免；若只是想「警告不拦」，那要新增 `warnings[]`，不是把判据删掉。
② 行号来自 `text`（草稿原文），做法是顺着 JSON 文本单遍扫描、每个键/数组元素记起始行；
缺字段定位不到自己那一行，退到它所属对象（顶层 → 第 1 行）。行号**不参与判据**：文本与
`manifest` 对不上时最坏只是行号不准，不会多报/少报一条问题。
③ 新端点 `POST /v1/trigger-projects/validate`，body `{name, manifest}`，与 `publish` 平级
（同款路径拓扑）。`manifest` 收对象或原文 JSON 字符串：编辑器手里本来就是一段文本，
**给了原文才数得出行号**；给对象时行号一律 1，不假装知道。**不读盘、不碰 git、不编译**。
④ 补上票面点名而原来缺的两条：`params[i].default` 与 `type` 打架（epoch/number/boolean/
string/text/select 六种，认不出的不猜）、未知顶层键（`retries` 这类「参数写成顶层键」）。
⑤ 编译诊断**不进** validate：`cargo check` 10–90s 付不起「保存前」的延迟；执行层由 #108
沙箱试跑覆盖。三层阶梯写进 `wire.md`：validate（毫秒）→ test（秒级）→ publish（分钟级）。

**为什么**：
- 抽出函数而不是在 handler 里重写一套：票面点名「判据单一来源」，两套判据漂移就是
  编辑器放行、发布 422 的那种最难查的 bug。
- 端点收 `manifest` 而不是 `{name, path}`（读盘版）：草稿的意义就是「盘上还没有」。
  与 presets 的 `POST /validate`（body `{spec}`）同一模式。
- `ok` = `issues` 为空（与 presets 的 `ok` 同义），不另造 `valid`。

**破的是谁**：只增不改。`validate_manifest` 的回包形状不变（仍是 `field：problem`），
只是判据里多了「default 打架 / 未知顶层键」两条 —— 原来能过的坏清单现在会被拦，
这正是票面点名的缺口。`Trigger_Core` 0.6.0 → **0.7.0**（新端点 = minor）；
`Repo` 0.14.0 → **0.15.0**（公开 API 新增 `manifest_issues` / `ManifestIssue` = minor）。

**反悔点**：若编辑器要「按字段给出修复动作」（quick fix），那是 `issues[]` 加 `fix` 对象，
不是客户端猜；若要校验 `Cargo.toml` / 源码，那是 test 阶梯（#108），别塞进 validate。

## 2026-12-04 · #117 引用面：`affected` 一处实现两个时刻，反向面不新增端点

**前提**：发布和回滚都是**制造坏参数**的时刻（参数声明一改，钉着这个触发器的组合可能就传错了），
而 #107 的回滚回执只说了「committed / head」，没说「谁会坏」。Desk 半边（NousDesk#69）
要在回滚确认屏和「引用 ›」宽层里显示同一份清单，还要求「不许自己算 diff」。

**决定**：
① 判据只有一处：`crates/Trigger/Core/src/affected.rs::affected(combos, code, before, after)`。
   `before` / `after` 是两份 `params[]` 声明（`nous.json` 的 `params`），`combos` 是
   `GET /v1/combos/Ultimate-Template` 的回包原样（只读 `name` / `trigger` / `params`）。
   三条坏因：老参数没了、新必填没人给、传着的值在新类型下不合格；**组合传了、两边都没声明**
   的参数不算（那是它本来就有的毛病，组合页的 `problem` 会显形）。
② 两个时刻只是「凑哪两份声明」不同，判定同一个函数：
   - `GET /v1/trigger-projects/{name}/preflight`（发布前）：HEAD 里那一版 vs 盘上草稿；
   - `POST /v1/trigger-projects/rollback` 回包的 `affected`（回滚前）：盘上的声明 vs 目标版本那份。
   回滚的影响面在 `checkout_path` **之前**算（落盘后「旧的那份」就没了）。
③ 反向面**不新增端点**：拿既有 combos 回包按 `trigger == code` 过滤，纯投影、不缓存。
   正向面两格（`templateRef` / `firesAllowedBy`）加在 `GET /v1/trigger-projects` 与
   `GET /v1/triggers` 的条目上，取法是同一个函数（`runtime::template_ref_json` /
   `fires_allowed_by_json`，吃领域定义），**不是**两处各拼一套。
④ 判不了就说判不了：组合根没装配 → `affected: null`（不是 `[]`）；清单读不出来 / `params`
   不是数组 → 400。空数组是一句「没人坏」的结论，不许拿来冒充「没看」。

**为什么**：
- 两份判据一定会漂：发布说行、回滚说坏，是最难查的一类 bug（#115 的 `manifest_issues`
  已经吃过这一课）。所以 `affected` 是函数不是端点。
- 不新增反向端点：`combos` 回包本来就是「谁钉着谁」的唯一真相，再开一条就会有两份名单
  要同步；Desk 那条票也明确写了「纯投影，不算状态、不缓存」。
- `preflight` 是 `GET` 不是 `POST`：它**只读**（不编译、不碰 git 写面），body 里的草稿不是它的
  输入 —— 「这次要发什么」就是盘上的 `nous.json`，这也是 `publish` 会读的那一份。

**破的是谁**：只增不改。`/v1/trigger-projects` 与 `/v1/triggers` 的条目多两格（老客户端忽略）；
`rollback` 回执多一格 `affected`（形状与 #107 一字不差，`committed:false` 那条路径也带）。
`Trigger_Core` 0.7.0 → **0.8.0**（新端点 + 回包形状 = minor）；`Combos` 0.3.0 → **0.3.1**
（`roster()` 从 `pub(crate)` 开成 `pub`，只是读口，patch）；`Server` 0.6.0 → **0.6.1**
（装配第三条宿主能力，patch）。

**顺手记一条既有坑**（不在本票范围，没改）：`nous_repo` 的 `pending_diff` 里 `before` 走的是
`git HEAD:<path>`（少一个 `show`），git 把 `HEAD:...` 当子命令，`git_ok` 失败被 `unwrap_or_default()`
吞成空串 —— 于是「HEAD 里有没有这个文件」永远读成「没有」。`preflight` 的 HEAD 基线因此
走 `status().head` + `history_diff`（`cat-file -p <hash>:<path>`），**不用** `pending_diff`。
要修它得另开票（会动到文件面的 `base` 语义）。

**反悔点**：若组合侧要「按 `problem` 也报一条」（组合自己就坏着），那是 combos 回包的 `problem`
在客户端渲染，不要塞进 `affected`（那会让「这次发布弄坏了谁」说不清）；若要按字段给修复动作，
那是 `affected[].fix`，不是客户端猜。

## 2026-12-04 · #108 沙箱试跑：复制工作区到临时目录再 `cargo run`

**背景**：`POST /v1/trigger-projects/test` 要「改完不用发布后才知道坏了」——喂一段假事件 +
参数取值，引擎把**工作区版**跑一遍，回 stdout / stderr / 退出码。

**决定**：
① **跑法 = 复制 → `cargo run`**：把项目目录（跳过 `target` / `.git` / 隐藏项）复制到
`${TMPDIR}/nous-trigger-test-<pid>-<nanos>/<name>`，在那份拷贝上 `cargo run --manifest-path
… --target-dir ${TMPDIR}/nous-trigger-build/<name>`。复制出来的就是**当前工作区**的内容
（不是 HEAD），所以「跑工作区版」成立；而 `cargo` 写的 `Cargo.lock`、`build.rs` 落的东西
全落在拷贝里，工作区一个字节不被碰（票面第 3 条「不落盘」）。
**项目属于 cargo workspace 时按 workspace 整棵复制**（往上找第一个带 `[workspace]` 的
`Cargo.toml`，保留相对布局）：`version.workspace = true` / 相对路径依赖需要根清单与兄弟成员，
只复制项目目录会让发布能过、试跑假红。复制仍是「当前工作区」的内容，不是 HEAD。
② **不做「上次 publish 的产物 + 覆盖源码重跑」**：那条路要复刻 cargo 的增量指纹，
源码路径一变就得重编，反而更慢、更脆；`cargo run` 自己就只重编本地 crate，依赖产物靠
共享 `--target-dir` 复用（几秒）。工作区版编译的**唯一**保证来自「拷贝里就是工作区源码」。
③ **stdin = 一行 JSON `{event, params}`**：事件形状以引擎事件总线（`nous_wire::RemoteEvent`，
`{"type": …}`）为 schema，不另造「测试事件格式」；`params` 形状与触发器 `spec.params`
同一道闸（标量），值不是标量 → **400**（不编译）。
④ **沙箱标记**：`NOUS_TRIGGER_SANDBOX=1`、`NOUS_DB` / `NOUS_PLUGINS_DB` 指到一次性临时目录
（跑完连目录删）、`NOUS_TRIGGER_SCRATCH` 指同一目录。产物据此知道「我在试跑」，不开真会话、
不写 inbox。**这不是安全沙箱**（没有 uid / 命名空间）：真隔离归 `ext`（#81），这条只保证
「默认别碰真库、别碰工作区」。
⑤ **回包 200 + `ok:false`**：产物失败（退出码非零 / 起不来 / 超时）都是**试跑结果**，不是
协议错；`exitCode` / `stderr` 原样透出，`result` = stdout 最后一行的 JSON（没有则 `null`）。
超时上限 **60s**（票面），超了 kill 并按失败回。
⑥ **与发布共用那把锁**：`publish_gate` 同名 `try_lock`，进行中 → **409 + `stage:"lock"`**
（`conflict_at`，与 publish / rollback 同一套词）。理由：两件事碰的是同一份源码与
`target/`，同时跑只会互相踩；不新造第二把锁。

**破的是谁**：只增不改。新端点 = `Trigger_Core` 0.6.0 → **0.9.0**（本票与 #114 / #115 的
端点契约变更合流，按规则 8 取最大跨度一次涨）；`Tools` 0.3.2 → **0.3.4**（执行面多一个
`run_capture_async_with`：喂 stdin + 逐条 env，进程创建点仍在 `os_env.rs` 一处，patch 档）。

**反悔点**：① 若试跑开始被用来跑「带网络 / 带凭据」的产物，那就得换成真隔离（uid + 命名
空间），不是再加环境变量；② 若 60s 不够（大依赖首次编译），应该让调用方先 `publish` 一次
把依赖烘进 `target/`，而不是把上限抬到和 `BUILD_TIMEOUT` 一样 —— 试跑的语义是「快反馈」。

## 2026-12-06 探针判定只落一处（#111）

**决定**：`POST /v1/extensions/probe` 的五步判定放在 `library-extend/src/probe.rs`，
端点自己不判任何一步（只做 HTTP 分类：注册表里没有 → 404、legacy-js → 422）。
dev 的 `nous-ext-probe` 是**场景判据**（每个 EX-nn 一个 case），它复用同一批真动作
（`LoadedManifest::load` / `Runtime::start_one` / `call_tool` / `kill_process`），
但**不调用**这个五步合成 —— 那个合成是端点的产品行为，不是判据场景；仓库里也
没有 `Runtime::probe_once` 这种东西（之前这条文档写错了，已改）。判定的唯一性靠
「五步只写在 probe.rs、每一步都调真动作」，不靠 dev 与 app 互相 import。

**为什么**：

- 层规矩：dev 不进产品产物，app 不能依赖 dev；判定若住在 dev 里，产物要么缺它要么破层。
- 一步一真动作：`probe.rs` 直接调 `LoadedManifest::load` / `Runtime::start_one_staged` /
  `Runtime::probe_section` / `Runtime::kill_process`，没有第二份状态机。
- 阶段由类型给出：`start_one_staged` 返回 `(LoadStage, ExtError)`，探针不靠
  「错误文案里有没有 handshake / protocol」反推 step。
- invoke 打的是**清单里真有的东西**：工具名不在清单契约里（`nous.json` 只声明
  sections / handles），硬编码 `echo` 是撞运气。所以 invoke = 向清单声明的**第一个
  section** 发一次真帧；清单没有 sections 时这一步红，并如实写「没有可发起的调用」。
- teardown 是真判据：装载成功后先记 pid，kill 后再读 `/proc/<pid>` 确认进程真退了
  —— 不是「kill 后 `pid_of` 变 None」那种恒真判据（同步 kill 之后它必为 None）。
- 只读靠 `RuntimeConfig::db = None`（探针 runtime 不接审计库），不是靠 handler 不写库：
  即便以后有人给 runtime 加写入口，探针这条路径仍然没库可写。
- 30s 是**一份全局 deadline**：握手与 invoke 都从同一个 deadline 里取剩余时间，
  不是每步各给 30s（那会变成最坏 60s+）。
- 坏清单不是 404：停在 `manifest` 步红（`200 {ok:false}`）；只有名字不在注册表才 404
  （`ext_known`，与 refs 同口径），legacy 是 422。

**反悔点**：若探针要跑「正常服务里那个扩展进程」而不是独立只读进程，得先解决
「探针 teardown 不能杀掉在线进程」这个矛盾；那时改成只读投影现有 pid 的观测，
不要在同一个 runtime 里既探又杀。若扩展协议以后在握手时自报工具名，invoke 可以
从 tool 改成第一个工具；在那之前用 section 是唯一不猜的调用。

## 2026-12-06 · #112 draft 的基准与成本：已发布 = 推上去的快照，内容指纹保留但批量算

**决定**：① `draft` 的基准是**发布端点推上去的那个快照**：私库的上游跟踪引用
（`@{upstream}`，退到 `refs/remotes/origin/{main,master}`），完全没远端的本地单用户仓
才退到 HEAD。不是无条件拿 HEAD —— install / uninstall / 本地 commit 都会推进 HEAD，
那会把「还没发布」算成「已发布」。② 仍然比**内容指纹**（每文件 blob sha），不只比
路径集合：同路径改正文也是「一处待发布」，只比路径集合会把它静默算成 0，那是判据失真。
③ 为了不「每文件两个 git 子进程」，一次 `GET /v1/extensions` 把 on 档位的名字收齐后
批量算：一次 `ls-tree -r` + 一次 `hash-object --stdin-paths`（固定两个子进程，
不随条目数增长）。④ 文件集合与 `/files` 共用一个遍历（`entries::walk`），
超过 200 文件上限时结果里如实带 `truncated`（draft 是下限），不静默截断。

**为什么**：

- 「已发布」在发布流里的唯一事实是它 push 成功的那条 ref；commit 本身不是发布。
- 内容指纹是发现「改了正文」的唯一准确方式（`git status` 会看索引区，且不能按条目切片）。
- 子进程数按「每次 GET」收敛，而不是按条目：条目数增长不该让清单端点线性变慢。
- 截断静默 = 用户以为「只剩这些」，实际是「只数了这些」；`truncated` 把这个假话拆掉。

**破的是谁**：`GET /v1/extensions` 的 `draft` 数值在「有远端且推过」的仓里会变小
（未推送的本地提交不再算已发布）—— 这是修正，不是破契约；`GET /v1/extensions/files`
多一个可选 `truncated` 字段（仅 true 时出现），老客户端忽略即可。`Extend` 0.12.0 → 0.13.0。

**反悔点**：若以后发布改成「只写本地不推」（离线模式成为常态），基准要跟着发布流改，
别在这里硬编码 upstream；若 `hash-object --stdin-paths` 在超大仓上仍嫌慢，
可加一份只读缓存（但必须先有第二写者签字，见 `docs/storage.md`）。

## 2026-12-06 · #110 引用扫描：名字只认一处注册表，触发器只扫 params，会话只看生效值

**决定**：① `ext_known` 只走 `AdminStore::known`（core ∪ 启用中 ∪ 删除名单 ∪ 垃圾站），
不再从 env 二次推一个私库根、也不拿 `runtime.items()` 拼第二套口径。② 触发器引用只扫
`spec.params` 的**字符串值**（含嵌套），不扫 `spec_version` / `schedule` / `on`：
后三者是封闭数字 / cron / 事件 slug，与扩展名碰巧相同不是引用。③ 会话引用只看
`settings.extensions`（生效值），不回落会话记录顶层的 `extensions`（建会话时的请求值）。

**为什么**：三处「看起来也一样」的口径正是漂移的温床；引用扫描误报会让人不敢卸载，
漏报会让人卸掉还在用的东西 —— 两边都得按同一个注册表和同一份生效值说话。

**反悔点**：若触发器以后支持在 `on` 或新字段里写扩展名（协议扩展），把那个字段加进
`params_reference` 的白名单，别重新退回「递归整份 spec」。

**破的是谁**：`GET /v1/extensions/refs` 在「触发器只有 on 同名」时不再误报（少一条引用）；
其余形状不变。

## 2026-12-06 · #116 扩展回滚：checkout 停在盘上，history 的 version/summary 读提交里的清单

**决定**：① `POST /v1/repos/extend/rollback` 只做 `git checkout <hash> -- <name>/`，
**不 commit、不 push、不动 HEAD**，回 `{name, hash, head, filesChanged[]}`；`filesChanged`
用 `git status --porcelain -- <name>/` 收（与用户自己跑 `git status` 看到的一致）。
② 与 #107 的触发器回滚**刻意分家**：那边是 checkout + 同段发布（cargo check/build/index/commit/push），
这边停在盘上，等用户再点 `POST /v1/extensions/publish`。
③ 只接受 `repo = extend`，其它仓 404 `该仓不支持回滚`；`hash` 非 `[0-9a-f]+` → 400；
提交不存在（或那条提交里没有 `<name>/`）→ 404 `该版本不存在`；同名 unit 正在发布 → 409。
④ `GET /v1/repos/:repo/history` 每条多 `version?` / `summary?`：读**该提交里**的
`<name>/nous.json`，清单没这个键就整个省略（`skip_serializing_if`），不是空串。
⑤ 锁用 `try_lock`：409 的语义是「现在不行」，挂在那儿等它跑完就成了静默排队。

**为什么**：

- 发布搞砸时「自动生效」正是危险的那一半 —— 与「保存 ≠ 发布」同一条铁律。回滚是编辑动作，
  不是发布动作；两个动作一个按钮，用户就没机会在旧版落盘之后先看一眼。
- 历史是「发生过什么」，不是「盘上现在写着什么」：version/summary 必须取自提交里的清单，
  否则「改了没发布」会让历史第一行谎报版本（验收第 1 条）。
- 天然幂等（同一 hash checkout 两次结果相同），所以**不收** `requestId`；#107 那边要它是因为
  它落提交。多一个用不上的幂等锚就是多一处会漂的账。
- 409 只锁同名 unit：别的扩展同时在发布不该拦住这次回滚。

**破的是谁**：`HistoryItem` 新增两个**可选**字段（老客户端忽略即可，NousDesk #67 已经按
`Option` 解析）；新增一条端点。没有删改任何既有字段 / 状态码。`Repo` 0.14.0 → 0.15.0（minor）。

**反悔点**：若以后要求「回滚即生效」，别直接在这儿补发布 —— 那是把两条铁律换一条，
要先在票面写清破的是谁（Desk 的确认层文案与「再点发布」这一步都要一起改）。

## 2026-12-06 · #116 回滚的 409 是**整仓**写锁，不是 `(仓根, 名字)` 分格

**决定**：扩展回滚（`POST /v1/repos/extend/rollback`）的 409 只有一种含义 —— **这个私库的
写锁被占**（有发布在飞）。**不**照 2026-11-30 #107 那条 ④「发布锁按 `(仓根, 名字)` 分格」
做，也不为此改锁实现（`Repo::write_lock` 仍是每仓一把 `Mutex`，回滚走 `try_lock`）。

**为什么**：分格的判据是「两个写者改的是不同的东西，所以互斥是多余的」。触发器成立：
`POST /v1/trigger-projects/publish` 只提交那一个项目目录（`<name>/` + 它自己的
`index.json` 条目），两个名字的发布落在互不重叠的 pathspec 上。
**扩展这边不成立**：发布端点是 `publish_entry(&repo, message)` —— 它问一次
`Repo::pending()`，把**所有** pending unit 的路径收齐，再交给一次
`Repo::commit(paths, …)`。也就是说一次扩展发布是**整仓**的一笔提交，覆盖的 pathspec
是「仓里所有 dirty 目录」。回滚只碰 `<name>/`，但它的落点（工作树 + 索引）正是那次整仓
提交要扫的面 —— 分格锁会让「A 在发布、B 回滚」同时进行，B 改的盘正好在 A 的提交里，
A 的回执与盘上内容就对不上了。

第二条理由：**锁的对象是仓，不是名字**。`write_lock` 保护的是 `git` 的索引区与工作树这
一份共享状态；`git checkout -- <path>` 与 `git commit -- <pathspec>` 都会写索引，而 git 的
索引是**整个仓一个文件**（`.git/index`），没有「按目录分格」这回事。要真分格，得给每个
名字一把锁 + 把 commit 也按名字拆开 —— 那是改发布语义（一次发布变成 N 次提交），不是改锁。

**破的是谁**：谁都没破。回滚是 #116 新增的端点；它拿的是同一把本来就存在的仓写锁，
只是 409 的文案（`正在发布：<name>，稍后再回滚`）与 wire 的判据写清楚了。
`Repo` 0.14.0 → 0.15.0 那次已经算过端点新增，本次只补文案与文档。

**反悔点**：发布改成**按名字**时（`publish_entry` 只提交 `<name>/` 而不是整仓 pending，
触发器那边已经是这个形状），分格锁才成立 —— 那时把 `Repo::write_lock` 换成
`HashMap<name, Mutex>` 并把回滚的 `try_lock` 换成取自己那一格。判据：
`grep -n 'fn publish_entry' -A20 crates/Nous/Repo/src/entries.rs` 里出现按名字的 pathspec
（不是 `repo.pending()` 全集）就是该翻的信号。在那之前，「回滚撞上 409」= 有发布在飞，
用户该等的是那一次发布，不是「别的名字」。

## 2026-11-30 · #113 重启续写：半截回答作为 assistant prefill，不落 entry

**决定**：引擎重启后，把上一辈子断在半轮的生成**接着写完**，形状是：

1. **durable 只出计划**（`scan_orphans` → `ScanOutcome { abandoned, takeover }`）。窗口内
   （该会话最新 entry 的时间戳距今 ≤ `TAKEOVER_WINDOW_MS` = 10 分钟）+ 本次启动未超
   `TAKEOVER_LIMIT` = 3 + `generation.attempt < TAKEOVER_MAX_ATTEMPTS` = 3 → 一条
   `TakeoverPlan`，**不写 entry、不清 `generation`**；其余保持今天的 `abandoned`。
   时间从参数注入（kernel 不读墙钟），窗口取值与「卡住 10 分钟」同口径（`STUCK_MS`）。
2. **半截回答留在 `pi.live.generation.message`，作为 assistant prefill 交给 provider**；
   终态 entry（`reason:"done"`）里是「半截 + 续写」拼成的一条消息，历史里仍只有一个
   assistant 气泡。**不选「半截先落成一条无 reason 的 `pi.assistant` entry 再重跑」** ——
   那会让桌面端出现两个气泡（协议里没有按 `submissionId` 合并这回事，加那条等于偷偷扩协议）。
3. **不写第二条 `pi.user`**，**复用原来那条 `input/queued` submission**，终态用原 submission
   做的 `settle_submission`。id（终态 entry / live）**现铸**（`Storage::mint_id`），
   不复用 `entry_id+2/+3` 那套隐式算术 —— 那套的 +4/+5 早被两次 `pi.system` 注入用了。
4. **状态 D**（终态 entry 已落库、submission 还 `queued`：重启卡在两次提交之间）只补一次
   `settle_submission`，不重跑、不写第二条 entry。
5. 能力位 `GET /v1/capabilities.resumeOrphans` 的语义是「**这个进程**会接管」，判据是
   `Host::resume_orphans()` = 有装配运行时；只读装配 / `--check` 回 `false`（不说假话）。
6. **防守抖计数器**：接管时把 `generation.attempt + 1` 写回 live。同一份断点续到第 3 次还断
   （毒会话：每次都崩在同一点）就转成 `abandoned` —— 否则每次开机都拿它撞一次 provider。

**为什么**：demo 01-A 要的是「重启之后字接着跳」。而今天（#113 之前）**库里根本没有半截文本**：
`turn.rs` 用 `interval_ms = u64::MAX` 关掉了 partial，`pi.live` 只在终态那次提交里建，
半截回答只活在进程内存里。所以这一票先补地基（起轮先建 `pi.live`、partial 节拍 100ms、
换掉那块冻结的 `ManualClock`），再谈接管。

**R1（反悔点，写死）**：把半截文本当 assistant prefill 塞回 `context.messages`，「模型接着写」
只在部分 provider / 部分模型上成立。若某个 provider 不吃 prefill（把前半段重写一遍），
`merge_prefill` 已经有一道防线：新正文以半截开头时**用它的全文、不叠两遍**；
再不行（重写的内容与半截不一致）就**退化成「整轮重生成并覆盖 live」**，客户端会看到字闪一下。
**不许静默拼接两段** —— 那会造出读起来通顺但语义断掉的回答。

**R9（反悔点，写死）**：世界 B（`pi.live` 还不存在 = 一个字都没生成）的「续写」等于**重跑整轮**，
用户看到的是「等一会儿之后从头吐字」。这是**允许但不完美**的语义，不是 bug；
所以判据不许把「无缝」当成对所有重启都成立。`pi.live` 存在且 `generation.message` 非空
才是「从断点续」。世界 B 目前没有防抖计数器（没有 live 可写 attempt）：如果将来出现
「每个 provider 请求都会带崩进程」的毒库，得把计数搬到 submission 记录上（那是新的一张列，
先改 `wire.md` 与 `docs/storage.md`，别在 scan 里偷偷加）。

**R7（位置是硬的）**：接管必须在 `assemble` 之后（要 driver / provider / 工具表）、
dispatcher 之前（两者抢同一把 `Session` 写锁）。上限 3 条也是为了启动时的 provider 并发冲击。

**顺带修掉的一个洞**：SSE 快照读 `pi.live` 走的是旧引擎读法（只认 base），最新一条是 delta
就 500（`delta replay is not wired`）。#113 之后 partial 就是 delta，于是「生成中途重连」必然
500 —— 所以 `render_live_message` 改走 `replayed_content`（同一套 `pi_chord` 编解码按 seq
重放）。旧引擎文档（名字 / 模型）仍保持「delta 一律报错」的 12c 规矩。

**破的是谁**：`scan_orphans` 签名（durable 内部 API）、`CommandSource` 两条 trait 方法、
`TurnRequest` 多一个 `prefill` 字段；`GET /v1/capabilities` 多一个顶层布尔（加法）。
**不加新端点、不加 SSE 事件、不加产品 env 旋钮**（窗口 / 上限是 `pub const`，判据直接传参）。

**反悔条件**：① 若真机上发现 provider 大面积不吃 prefill（字频繁闪），把 `merge_prefill` 的
第一分支改成「整轮重生成 + 覆盖 live」并在 `wire.md` 说明语义变化；② 若 10 分钟窗口在
「换盘 / 慢重启」上误杀（用户抱怨续写太容易放弃），改 `TAKEOVER_WINDOW_MS` 一个常量，
不要加 env；③ 若某天要「多设备同库」并发接管，先解决「谁有资格写这一轮」，那是锁的问题，
不是把 `TAKEOVER_LIMIT` 调大的问题。

## 2026-12-01 · #113 评审收口：续写基线、窗口锚、接管入口与三条退化路径

**决定**（逐条对应 `notes/review-kernel.md` 的编号）：

1. **续写不许把 live 覆盖成只剩片段（spec (c) 第一条）**。起轮第一步 `seed_live` 把库里的
   半截正文写成 `pi.live.generation.message` 的**基线**（归一成一条文本块），`StreamRequest`
   带着这段正文，`generation::attach_prefill` 把它拼进每一帧再算 diff —— 于是这次提交是
   `a`（追加）→ `text_delta` 帧，而不是整块 `s`（替换）→ `Block` 帧。终态 entry 仍是
   「半截 + 续写」一条消息（`merge_prefill`）。判据两条：`turn_resume_orphans.rs` 的
   「第一帧不是抹掉 0 号块的 block」+「续写中途崩溃后库里正文仍以半截开头」。
2. **不许静默拼接（R1）**。`turn.rs` 的 prefill **解析失败改成显式失败**：这一轮按「无法续写」
   收敛（`start_turn` 的失败路径把 submission 判 `unanswered`），不再悄悄退化成「首轮重跑」。
   `merge_prefill` 的重写判定看**输出开头**（前 24 字等于半截开头 = provider 回显了 prefill
   或自己重写了一遍）→ **整轮用它的全文（replacement）+ `eprintln!` 留一行**。
   **偏离评审字面的一处**（写清楚，别装作照办了）：评审说「provider 输出**没有**以半截开头
   时必须走整轮重写」，但那种输出通常就是**正常的续写**（真的吃掉 prefill 的 provider 只回
   后半段）；照字面做会把半截从历史里删掉 —— 那正是第 1 条要修的病。所以：以半截开头 → 整轮
   重写；不以半截开头 → 接着写，且这条不是「在这里拼两段」，而是流那侧基线的终态镜像
   （客户端在 SSE 上看到的就是追加）。**反悔点**：若真机上观察到「provider 不吃 prefill、
   重写内容开头又恰好与半截不同」造成的双段，判据得加一条（比较长度/整体相似度）或改成
   整轮重写并接受丢半截 —— 那时先改 `wire.md` 的语义说明，再改 `merge_prefill`。
3. **世界 B 不看 assistant 历史**。`scan_orphans` 去掉 `!has_assistant` 那道判据：有历史轮次、
   submission 还是 `queued`、没有终态 entry 的会话现在**接管 = 重跑整轮**（`partial: None`）。
   终态已落库的仍走状态 D 的 `settle_submission`（两条互斥，不可能悬在 `queued`）。
4. **接管窗口的锚 = 这一轮死了多久**。`pi.live.generation` 加**加法字段** `startedAt`（epoch ms，
   camelCase，`Option` + `default`，老文档缺省不报错）：起轮时写一次，`scan_orphans` 用它算窗口；
   没有这个键（#113 之前写的 live）才回退到 entry 时间戳。`wire.md` 的启动续写一节已补。
5. **接管次数上限 = 3 次（含第一次接管）**。`generation.attempt` 从 1 起、每次接管 +1，所以
   「已接管 k 次」= `attempt == 1 + k`；判据从 `attempt < 3`（只能续 2 次）改成
   `attempt <= TAKEOVER_MAX_ATTEMPTS`，判据 `takeovers_are_capped_at_three_then_the_orphan_is_abandoned`。
6. **R7 的屏障是真的**：`resume_orphan` 返回前等 `generation.startedAt >= 扫描时刻`（= 这一轮的
   第一次提交落库，5 秒超时）。它保证「扫描 → 起轮」不与 dispatcher 点火交错；**不保证**这一轮
   跑完（那要等 provider，启动不可能等）。`main.rs` / `resume.rs` 的说法照这条改。
7. **续写入口归位 sessions（票面第 2 条的偏离收口）**：`nous_sessions::commands::resume_orphan`
   起轮（`TurnRequest` / `attempt + 1` / prefill / 失败收敛都在会话这一层），server 的
   `resume.rs` 只逐条调它 —— 因为起轮必须要 `TurnDriver`、provider 与工具表，而那些东西
   `assemble` 之后才存在，durable 不该知道它们；**改的是「谁写这个函数」，不是语义**。
   `Session` 的公开面没动（`tests/session.rs` 钉的那六个 `pub async fn` 一个没加）。
8. **时钟只留一份**：删掉 `turn.rs` 的 `WallClock`（逐字抄了 `SystemClock`），
   `TurnRuntime` 加必填的 `clock` 字段，生产实现唯一在 `crates/Nous/Server/src/clock.rs`
   （`scripts/check-dispatcher-clock.sh` 钉着）。sessions 的判据用一个十行夹具时钟，
   不构成第二份生产实现。必填而不是「有默认值」：默认值一旦是冻结的虚拟表，partial 就永不出帧。

**已知代价（写清，别装作没有）**：

- `replayed_content` 对每份 live 文档**全量重扫** `document_revisions`（`render_live_message`
  的循环里），partial 100ms/条之后快照是 O(文档 × revision)。今天可接受（一次重连一次）；
  **反悔点**：给它加一条「按 `document_id` 过滤下推到 SQL + 只重放最后一段」的优化，
  判据用「同一份库的 snapshot 延迟」而不是「代码里有没有那个循环」。
- `scripts/deploy-check.sh` 的判据 16 每次在线上库**新建探针会话、不 purge**：它跑完留着
  （名字带 `deploy-check-113`），因为撕原件要先进归档，验收脚本不该顺手做。**反悔点**：
  要清就单独一条运维步骤（`POST /v1/sessions/:id/archive` 再 purge），别塞进判据。
- 接管窗口与「卡住 10 分钟」（`Data/DataManager/src/health.rs` 的 `STUCK_MS`）口径相同但
  **不能共享常量**：kernel 不许依赖 app 层。两处各一个 `10 * 60 * 1000`，改一个必须手改另一个；
  **反悔点**：真出现漂移时用脚本比两处字面量（不是在 kernel 里开一条到 app 的依赖）。

**破的是谁**：`TurnRuntime` 多一个必填 `clock` 字段（内部 API，构造点五处）、
`StreamRequest` 多一个 `prefill` 字段、`PartialChanges::take/commit` 多一个偏移量、
`nous_sessions::commands::resume_orphan` 新公开面、`scan_orphans` 的窗口锚换源。
**不加新端点、不加 SSE 事件、不加产品 env 旋钮；协议侧只有 `pi.live.generation.startedAt`
一个加法键（老桌面端忽略）。**


## 2026-12-07 · #119 文档随版本目录走：铺历史版本，不只 current

**决定**：完整部署与 `--docs-only` 都把 `docs/plugins/` 铺到盘上**每个** `nous-app-*`
版本目录（不只 `current`），overlay 而非替换（旧名 README 留着，不反向清理），
`current` 链接不动。回滚任意历史 build 无需重跑 `--docs-only`，文档随版本目录走。

**为什么**：产物目录按 build 命名，`--docs-only` 原先只铺 `current`；回滚后上一版的
`docs/` 还是它部署时的旧版（或者干脆没有），`GET /v1/plugins/{name}/readme` 就 404
`readme_not_installed`（2026-11-29 j1900 同款）。盘上只有 current + 上一版，成本忽略不计。

**只救旧 build 认识的模块**：旧 build 的 readme 白名单来自它自己内嵌的版本表（#97 之前的
build 只认 MANIFEST 16 条），回滚到老 build 时新名字（`Presets`、`About_Modules`）会 404
`unknown_module` —— 预期、无解也不该解，改名本来就该随 build 走。

**反悔点**：若版本目录数量以后不再由 `prune` 收敛到 2，改成「只铺 current + 上一版」；
若铺文档开始需要清理（旧名文件造成误命中），先回到票面确认 overlay 这条边界。

## 2026-12-07 · #122 接管窗口 / 次数上限做成验收旋钮（env），不是产品设置

**决定**：`TAKEOVER_WINDOW_MS`（10 分钟）与 `TAKEOVER_MAX_ATTEMPTS`（3）收进
`pi_durable::session::commands::TakeoverLimits`（`Default` 逐字等于今天的常量），由装配根
`crates/Nous/Server/src/main.rs` 从 `NOUS_TAKEOVER_WINDOW_MS` / `NOUS_TAKEOVER_MAX_ATTEMPTS`
读一次注入。读法照 `Trigger/Dispatcher` 的 `interval_from_env()`：解析失败、≤0、缺省 → 退回默认，
绝不 panic；`takeover_limit`（每次启动最多接几条）**不**开放（动了就是改产品语义）。

**为什么不是产品旋钮**：这两个值的口径是「多久以前的断点还算这一辈子」「同一个会话最多救几次」。
改成用户可配 = 让用户自己决定「重启后要不要替他把话打完」，那是产品决策，不是配置项；
客户端也不读这两个 env（只有一个来源：装配根）。

**为什么还是要留注入口**：判据 16 要验「续写是接着写、不是从头重跑」。j1900 上那个 provider
在重启前会 thinking 几分钟才吐第一段正文，脚本为了等正文会把重启推到 10 分钟窗口之外 ——
引擎**按设计**把断点定稿成 `abandoned`，于是判据假红（2026-12-01 实测 `abandoned 1 条，待接管 0 条`）。
两条路：换更快的 provider（要真模型预算），或让验收把窗口放宽。选后者：`deploy-check.sh`
判据 16 用 systemd drop-in 临时把窗口放宽到 30 分钟、跑完摘掉并重启回默认；放宽没生效
（老产物不认这个 env）就退回 90 秒等正文，并在输出里说明，不静默。

**反悔点**：若这两个 env 出现在 `desktop.toml` / 客户端配置 / 文档的「设置项」里，立刻删 ——
那说明它被当成产品旋钮了。若将来有更快的验收 provider，判据 16 里那段 drop-in 应当删掉，
不是留着当默认。

## 2026-12-07 · #123 附件：裸字节上传 + 元数据旁挂 + 住在 `Sessions` 行

**决定**（三条，各有反悔点）：

1. **传输是裸字节 + query 里的 `name`**，不是 multipart。桌面端是本进程自己写的客户端，
   multipart 要多一层 boundary 解析，还会让「文件名里有逗号 / 引号 / 中文」这种正常输入变成
   转义练习题。代价：一次只能传一个附件 —— 客户端「转附件」本来也是一次一个，够了。
2. **元数据旁挂，不进 `nous.db`**：正文落 `<data>/resources/<id>.bin`，元数据落
   `<id>.json`。进库会把「一个写者 + 单库事务 + 备份/schema 闸门」那条设计撑破（正文是
   二进制、几十 MB）。写入顺序 = **先正文后元数据**（都 `tmp` + `rename`）：`.json` 存在就
   一定意味着 `.bin` 存在；反过来残留的 `.bin` 由启动扫描清掉。id 的序号在 `.seq`（原子替换），
   打开时抬到盘上最大值 —— 所以「重启后引用仍可解析」是结构保证，不是重放。
3. **端点住在 `Sessions` 这一行**，不另开插件。附件没有独立语义：它存在的唯一理由是被会话里
   的一条消息引用。另开插件要再抄一份清单行 / 端点表 / README / 版本线，收益为零。

**上线即接受的能力位**：`capabilities.resources.upload` 只在**装配了存储**的进程里为真
（只读装配 / 没有 `NOUS_DATA` → false，端点回 503）—— 与 `resumeOrphans` 同一口径，不靠猜。

**反悔点**：如果附件将来要参与检索、去重（同一 sha256 只存一份）、或者有生命周期（跟会话一起
被 purge 撕掉），那就得改成有索引的存储（`nous.db` 一张表 or 独立索引文件）——**那时先改
`wire.md` 的形状再说**，别在原地加「隐式单例」；如果一次要传多个，再上 multipart（现在不用）。

## 2026-12-08 · 上游路径漂移：404 + `kind:"path-gone"`，归一判定只在 `upstream.rs` 一处（#126）

**决定**：`upstream/tree|file|files` 的 `path` 不在镜像 HEAD 的树里时回 **404**，
body 是那句人话（「这条技能在当前上游版本里不存在（可能已删除或改名）」）+ 封闭枚举
`kind:"path-gone"`（命名照 #102 的 `dead_reason`：kebab-case、不放进程细节）。

**为什么不是改 `git_ok_with`**：那条出口是**所有** git 调用的通用面，盘满 / 镜像对象库坏了 /
盘只读都从那里冒出来，必须仍是 500（「服务端算错了」）。判定收在一个白名单函数
`classify_path_gone`：只认 `Not a valid object name` / `does not exist in` /
`exists on disk, but not in` 三种句子（`git.rs` 已把 stderr 钉成 C locale，中文机同口径）。

**为什么 404 不是 409**：「这个路径现在没有」是资源不存在，客户端据此走「换地址 / 删除」，
不是「你先改改再重试」。

**反悔点**：Desk 若开始把 `path-gone` 当「上游整仓死了」用，立刻收回 —— 整仓死链那条腿是
`dead_reason`（502 / 概览的 `dead:true`）。这两个 kind 不许合并。

**#123 review 补充（K1/K2/K5/K8/K9，同一条票）**：

- **K1 额度与序号同一把锁**：原实现的 `total_bytes()` 在 `seq` 锁外算，两个并发上传各自读到
  「还剩 12 MB」都能过闸。现在 `ResourceStore` 用一把 `Mutex<Reservation>` 同时护
  「已占字节 / 件数 / 将发的 id」：算预留 → 判字节/件数闸 → 占额度 → 铸 id 全在锁内；
  落盘 IO 在锁外，失败要 `release()` 还回额度。判据是多线程并发哨兵（8 个 2 MB 并发打
  511 MB 已占用的库，最多成功 1 条），不是串行过闸。反悔点：若将来把索引搬进 `nous.db`
  并用 SQLite 事务做闸，这把进程内锁就该删，别留两道账。
- **K2 件数上限 5000**：小文件再多也有 inode / `read_dir` 成本，与字节上限同档 413；边界
  「正好 N 件允许、N+1 拒」钉在单测里。反悔点：若真出现「 millions of tiny attachments 」
  的使用形态，改上限要连带改 `wire.md` 的边界段。
- **K5 时钟注入**：`createdAt` 走 `Host::now_ms()`（与 `/v1/device` 的 `startedAt` 同一装配根），
  app 层 plugin 不再自己读 `SystemTime::now()`。反悔点：若哪个只读装配的 Host 实现给不出时钟，
  就由那个 Host 自己决定回退值，不把读墙钟写回插件。
- **K8 `AppState::rebuild`**：20 处 `with_*` 的整份字段复制收成一处私有 `rebuild()`，`Mutex`
  字段取锁 clone 内容（不是 clone 句柄）。反悔点：若新增字段需要在不同 `with_*` 里做不同的
  跨字段联动，就别塞进 rebuild 的默认 clone，显式在闭包里写。
- **K9 加法键不升 minor**：规则 8 原文是「端点契约（新增 / 改形状 / 改状态码 / 改字段名）、
  `capability` 或 `layer` 改名、删端点 → minor；只改内部实现 / 日志 / 性能 / 错误文案 /
  README / 测试 → patch」。`resources` 是 capabilities 顶层新增的加法键，既有端点路径、
  字段、状态码一个没改，也没有 capability 改名，所以 Device / Server 都按 patch（0.14.1 /
  0.6.3）。反悔点：若以后给这个键加子端点或改 `upload` 字段名/语义，那才是改形状 → minor。

## 2026-12-09 · #129 真装配的 `GET /v1/models` 从**已绑定供应商运行时**投影

**选了什么**：真装配（`NOUS_PROVIDER` 不是 `faux`）下，`items[]` 的唯一来源是
`providers::build` 绑出来的 `ProviderSet::models()`（即「这台机器真能发请求的那些模型」），
不是元素库全集。`current_catalog` 的读取顺序插进一格：注入 → 远端刷新 → **装配出来的**
→ 元素组投影 → 文件/内联。

**为什么**：两条数据面原本没接 —— 元素组的供应商已经绑成真 provider 了，`/v1/models` 却回
空编目（`ModelsResponse::default()`）。而「元素库全集」会把没密钥被跳选的供应商也列出来：
用户点了就 503。清单不许骗人（同 #70「没有可用模型 503 不静默」）。

**连带决定**：`default` 必须真的在 `items` 里，否则回 `null`。理由同上 —— 一个指向
「在场但没密钥」供应商的 `default` 被客户端当默认模型发下去，就是一次必定的 503。

**反悔点**：`PUT /v1/default` 设一个「在场但没密钥」的模型时，`/v1/models` 里看不见它。
若产品要「全集可见 + 密钥状态标注」，那是给 `items[]` 加 `credentialState` 字段的新票，
本票不预支。反悔信号：有客户端开始抱怨「配了默认模型但清单里找不到」。

**破的是谁（wire 可见行为变更，规则 8）**：一条供应商都绑不上时，`POST /v1/sessions/:id/messages`
从「202 受理 → submission 收敛成 `failed`」变成**当场 503 `没有可用模型`**。原因同上：
`default` 不在清单里就回 `null`，`resolve_model_ref` 于是没有来源。#70 早就定了「没有可用模型
503 不静默」，这里只是把那条规矩提前到了受理之前 —— 客户端看到的错误更早、更准，
但确实是一次 wire 可见的行为变更。`tests/providers_elements.rs::a_turn_fails_loudly_when_the_provider_has_no_key`
的断言跟着改了。

## 2026-12-09 · #130 `POST /v1/sessions/:id/config` 的回包带上 `id`（不是删掉 `ConfigResult.id`）

**前提**：`configure_session` 一直返回 `ConfigResult { id, value }`，但端点层只
`Ok(Json(result.value))` —— `id` 在把端点搬进插件时丢了（Desk 侧 `SessionConfig.id` 原本必填，
撞上真引擎整份解析 `missing field \`id\``）。

**决定**：回 `{ id, ...生效值 }`，`id` 放**最前**（`serde_json` 开了 `preserve_order`，插入顺序
即回包顺序，与 `purge` / `selection` 同一写法），其余键一字不动 —— 「回包是生效值」这条语义
不变，只多一格。生效值不是对象时（正常路径到不了）整份塞进 `value`，不吞。

**为什么是「补上」而不是「删掉 `ConfigResult.id`」**：票面给了两条路，选补。理由：客户端拿
回包**覆盖本地这条会话**是既定消费方式（换模型后档位被重夹，结果只能从回包拿），它必须知道
覆盖的是哪条；「客户端本来就知道自己改哪条」在单条请求里成立，但回包是异步链路上唯一的
自证材料 —— 多一个 i64 比让调用方凭上下文猜便宜。删字段那条路的收益只是省 8 字节。

**为什么算 patch（`Sessions` 0.12.0 → 0.12.1）**：规则 8 的 minor 档是「新增端点 / 改形状 /
改状态码 / 改字段名 / 删端点」。这里是**加一个加法键**，既有字段名、类型、状态码、错误形状
全不变；老客户端按未知字段透传照旧解析。与 #123 的 `resources` 顶层键同一口径（K9）。

**破的是谁**：只有「把回包当整份生效值原样存库」的消费方 —— 它会多存一个 `id` 键。已知消费方
NousDesk 的 `SessionConfig` 本来就带 `id` 字段（且已 `#[serde(default)]` 兜底），补上正好；
Desk 侧可以把那个 `default` 去掉（另一张票，不在本票范围）。

**反悔点**：若将来出现「一次改多条会话」的批量端点，回包的 `id` 就从「会话锚」退化成「单条
回执」的噪音 —— 那时改成回 `{ items: [{ id, value }] }`，不要在这里塞数组。


## 2026-12-02 · `pi.live` 复用单例化身（第二轮起轮的 get-or-create）

**背景**：同一会话只能成功跑一轮 —— 第二轮起轮 `DocumentCreate` 撞
`AddressAlreadyCurrent`，submission 全收敛成 `model_error`（j1900 会话 138864：
1 done + 5 unanswered）。备选是「收尾退役 live、下一轮再建」，查了上游
（pi 官方 `packages/durable`）后弃掉。

**决定**：照上游做 —— live 是会话级**单例**，起轮 get-or-create：

- durable 加 `session::commands::current_live_document`（按地址查在世化身，
  走现成的 `find_document`，不加 `Session` 的第七个方法，A3 判据不破）；
- `seed_live` 先问地址：有在世化身就**复用**（返回实际 id，run() 后续全用它），
  没有才用候选 id 新建；`TurnRequest.live` 降格为「候选 id」；
- 收尾语义不变：只清 `generation`、**从不退役**。

**为什么不是「每轮退役+新建」**：上游从不退役（`retireDoc` 是显式独立操作，live
不走）；`history:"latest"` + 空闲 base 快照（`checkpointWhen`）本来就设计成单例上
delta 链不跨轮累积；退役方案还要重对孤儿扫描、`fork:"initial"` 语义，且每轮多一倍
文档行。

**反悔点**：若哪天要给 live 加「多代并存」（例如会话级并行轮次、每轮一份 live 的
世界），这里的单例假设就破了 —— 那时地址要带 key（family），本条连同
`current_live_document` 一起重写，不要在单例上打补丁。

## 2026-12-10 · #144 C1：工具调用身份 durable 化 + 幂等去内存化

**背景**：`crates/Library/Extend/src/runtime.rs` 的 `call_tool` 用进程内 `AtomicU64`
（`next_call()`）当调用身份，`audit.rs` 的 `commit_tool` 幂等靠内存里的
`committed_calls: BTreeSet<u64>`。重启后计数器归零、集合清空 —— 同一逻辑调用拿到全新 id，
EX-21「同一组重放只落一次」从「内存成立」退回「重启后失效」。上游对应物：调用身份来自
durable 任务（`taskId` + `callId`），幂等来自 memo 的 first-writer-wins（spec §5.2 / §8.4）。

**决定**：

1. **幂等改成读库**：`commit_tool` 不再用内存集合，改为扫已有 entry 判重（与 `commit_event`
   同一路子）：按会话找 `kind == "pi.tool-result"` 且 `data.call == call_id` 的那条 result，
   命中就复用它的回执（`entry_id` / `commit_seq` 不变、`replayed: true`），**不写第二次**。
   这就是 spec §5.2 的 first-writer-wins：先写的赢，后来的候选只拿到先写的值。
2. **调用身份 durable 化**：写进 `pi.tool-result.data.call` 的值不再取自 `next_call()`。
   - 一次性调用（`Runtime::call_tool`）：由 `Audit::next_call_id()` 分配 —— 取自库的**持久
     id 序列**（`Storage::mint_id`），跨重启不归零，不是进程内计数器。
   - 需要跨进程重放同一逻辑调用（C2/C3 的工具任务）：用 `Runtime::call_tool_with_id`
     显式传 `durable_call_id`，由调用方从 durable 事实派生（任务 id + attempt + 调用序号，
     或直接 assistant entry id）。
3. **传输 id 与提交身份解耦**：帧路由（`register` / 帧里的 `call` / `cancel`）仍用进程内
   `next_call()`，它只保证**进程内**唯一（EX-18/19/39 依赖这个语义），**不再**当幂等键。

**`data.call` 形状为什么不变（wire.md 不改）**：`wire.md` 的 `/v1/sessions/:id/entries` 只暴露
`{id, kind, text, parent}`，`data.call` 是库内字段、不进客户端契约。改成字符串会波及尚未对齐的
C2/C3 与既有 EX-21 载体（用 `u64` 101），收益为零。这里只换**值的来源**，不换形状。

**为什么 `next_call_id` 用 `mint_id` 而不是「每会话 max(data.call)+1」**：并发调用下 `max+1`
会撞号把不同调用并成一条（EX-34 的 20 并发直接翻车）；`mint_id` 是单写者下的持久原子序列，
唯一且跨重启单调。

**反悔点**：当前单写者假设下扫库判重够用；若将来出现跨进程并发写同一会话，扫库判重会退化，
届时按调用身份建唯一索引 `(conversation, data.call)`，并把 `mint` 换成事务内分配。C2/C3 真正
把工具任务接上时，`call_tool_with_id` 是唯一入口，**别绕过它用 counter 当身份**。

---

## 2026-12-10 · deferred commit 不采纳（#154 正式登记，锚定 #13 决定）

**决定**：不采纳上游 §4.1 的 deferred commit（`PROGRESS_COMMIT = { persistence: deferred }`，
`persistWithinMs` 默认 1,000 ms）。`#13` 的 `CommitPersistence::Deferred` 继续报
`SessionError::DeferredUnsupported`，有测试证明它什么都没写；每次 partial 都是真提交，节拍
只由 100 ms 时间闸与单飞决定。本票（#154）**只补文档、不动代码**，把 `2026-11-17 · deferred
持久化：不做（永久）` 那条正式登记到对齐总票 #132 的台账里，两条一起读。

**理由**：提交线简单、崩溃窗口为零 —— 没有「延迟落库」那层，任何时刻 `kill -9` 都最多丢一个
尚无提交的 partial（语义上等于没发生），不会丢「已接受但延后写盘」的约 1 秒流式内容。

**代价**：写盘次数由 100 ms 时间闸与单飞扛，长回答的存储事务数从 ~1/秒升到 ~10/秒（上游注释
给的量级 5.7x 事务、2.9x 磁盘写），语义不变只是贵。实测见 `docs/bench-commit.md`：真实节流
（100 ms/次、16 秒流式）**160 次提交 = 110 ms**；`#25` 缓存落定后，链长 200 / 400 / 800 的
**单次提交中位数约 0.18–0.27 ms，与链长无关**（1,000 次不断长链总额 292–328 ms）。

**反悔点**：写盘成为实测瓶颈时回到上游 §4.1。具体触发同 `2026-11-17` 条目：① 提交节奏从
100 ms 提到 16 ms（例如 `#22` 决定 partial 也按 SSE 合帧节拍落库）；② 单次提交固定开销从
~0.7 ms 涨到 >5 ms；③ 需要「一次事务里落多条 partial」。翻的时候先量 `docs/bench-commit.md`
的三条测试，别凭印象。

**引用**：决定票 `#13`（`DeferredUnsupported` 的行为与测试）· 本票 `#154`（D5/6，文档闭环）
· 总票 `#132`（agent 对齐 pi-durable）。数据指向 `docs/bench-commit.md`。

---

## 2026-12-05 · 扩展状态搬进提交 + 帧协议 v3 → v4（#145 C2）

**决定**：`pi.ext` 文档成为扩展私有状态的唯一落点（每会话每扩展一份，`key` = 扩展名，
`history: "rewindable"`、`fork: "asOf"`、值是全量 `{version, state}`）；新状态与本次
`pi.tool-result` 在**同一个 commit**（禁止先写 entry 后补 state）。帧协议 `PROTOCOL` 从 3 升到 4：
host→ext 的 `section` / `tool` 帧多带 `state` / `snapshot`（`now` 来自注入的 Harness 钟）/
`memo` 三条通道，握手回复多带 `stateVersion`。

**为什么不是沿用旧的 `pi.extension.<key>` latest/current**：那是 side channel —— 扩展状态落在
Harness 的提交序列之外，违反「nothing is shown before its commit is stored」。`pi.ext` 与
`pi.agent` 同级（都是 conversation 作用域文档），但用 `rewindable` / `asOf` 让 fork 拿到分叉
点的状态；`latest` / `current` 做不到 as-of 读，也留不住历史。

**为什么全量值不是 delta**：delta 需要宿主能执行一个 apply 函数，那是第二层解释器；全量值是
`f(已提交状态, 事件) -> (决定, 新状态)` 的直接产物，宿主只负责原子写。状态没变就不重写文档
（连 revision 都不涨），所以「同输入连调两次」是幂等查询。

**升级路径（已装扩展要重编）**：协议版本是帧握手两侧比对的硬闸。旧扩展二进制（SDK 编进 v3）
在 v4 宿主上握手即拒，报 `reason=protocol_host=4 protocol_ext=3`，不静默降级。现场升级 =
用 v4 SDK 重编扩展产物、`POST /v1/extensions/reload`（或重启）。`nous.json` 的 `protocol` 是
清单元数据、不当帧协议用；真闸在握手帧。

**schema 版本闸**：已提交 `pi.ext.version` 比扩展自报 `stateVersion` 新 → 拒绝（
`reason=task_too_old stored=… supported=…`，与任务定义比记录旧时的 `task_too_old` 同构）。
不拿新状态喂旧代码，也不静默丢字段。

**fork 复制**：`session::commands::fork` 现在按每份 conversation 文档的 `fork` 策略复制
（`asOf` = 分叉点 entry 所属提交处的值、`current` = 父当前值、`initial` = 不复制）。读不到源的
跳过，不硬塞进复制批次（否则整批被 `DocumentCopy` 的源校验拒掉）。

**反悔点**：① 若扩展状态普遍很大、全量重写成本成问题，再评估在 `pi.ext` 上叠 delta（需要宿主
内建 apply 或让扩展声明一个纯 apply 函数）；② 若出现跨进程并发写同一会话，`commit_tool` 的
扫库判重会退化，届时按 `(conversation, 扩展名)` 建唯一索引并在事务内判重；③ proto 加字段的
纪律不变：先改 `wire.md` 再改类型。

**引用**：总票 `#132` · 本票 `#145`（C2）· 依赖 `#144`（C1：工具调用身份 durable 化）·
`docs/spec-from-pi-durable.md` §3 / §5.2 / §7.2。
## 2026-12-11 · A1（#133）：任务记录的机器住在 `pi_durable::tasks`，钟在 `TaskHost`

**背景**：上游 §2/§5.1/§5.3/§5.4 的任务记录语义（状态机 / memos / restarts / 生命周期章 /
版本闸）在 A1 落地；调度循环仍是 A2（#135）。`TaskRecord.state` 在存储层是不透明 JSON
（§12.5），语义得有个新家。

**决定**：

1. **纯机器放 `pi_durable::tasks`**（`state` / `machine` / `version` / `limit`），全是纯函数：
   输入一条已提交记录（加「同事务里被替换的那条」），输出下一版。提交点放
   `session::tasks::TaskHost`（异步、拿 `Session` 的存储锁）。分层理由是可判性：
   语义判据不需要库，提交判据（打开 / 关闭 / 预留 / memo）才碰 SQLite。
2. **生命周期章的口袋钟在 `TaskHost`，不放 `Session` 构造器**。`Session` 的同步公开面被
   `tests/session.rs` 钉成 `open` / `with_observers` 两条（#13/#42 签字）；往里加第三个构造器
   会破那条判据。`TaskHost::new(session, clock)` 就是「这条会话打开时的那口钟」，A2 的
   scheduler 把 harness 钟原样传进来，纪律仍是「一个会话一个钟」，且**不读 `SystemTime`**。
3. **memo 的读改写必须在同一把存储锁里**。先读、放锁、再提交，会让两个并发候选都写，
   first-writer-wins 退化成 last-writer-wins。`TaskHost::memo` 与 `Session::commit` 共用
   `storage` 的 async 锁，所以并发候选拿到的是同一个 durable 赢家。
4. **迁移只走相邻链**（`TaskMigrator::step(from)`）。上游是一个回调自己 `match from`，
   Rust 里拆成一步一次，跳版直接 `migration_failed`；定义比记录旧一律 `task_too_old`，
   不静默降级、不把记录版本改小。
5. **restartLimit 落成 `RestartLimit::At(n) | Unlimited`**（默认 `At(5)`）；`afterTool` 的
   例外用上游 `salvageable`（`restarts <= limit`）：正好在上限还跑，超过上限不跑。

**不做什么**（票面边界）：预留循环 / ownership / abort 级联 / wake 的写入归 A2；effect
sandwich 归 A5；sleep / signal 归 B1/B2。`NextState` 里因此没有 `pending` 与 `sleeping`。

**反悔点**：A2 把 `TaskHost` 搬进 scheduler 之后，若发现需要「读改写横跨多个任务」
（例如 ownership 图上的级联标记），那把锁的粒度要重议 —— 现在假设一次读改写只动一条任务
记录。若宿主需要「每个会话不同的钟」，把钟从 `TaskHost` 提到 `HarnessOptions` 即可，
`Session` 公开面仍不必动。

## 2026-12-11 · B1（#138）：睡眠落库、注入钟的 deadline、`onWake` 宿主接缝

**背景**：上游 spec §5.6 用「睡着」结束一个 phase 来等时间：睡眠落库、跨重启存活、Harness
钟到点即从 checkpoint 恢复。B1 只做「等时间」（signal 属 B2、工具 park 属 B3）。

**决定**：

1. **`sleeping` 进 `NextState`，且只能从 `running` 提交**。`machine::commit_state` 对
   `NextState::Sleeping` 要求当前状态是 `running`（`pending` / `waiting` / `sleeping` /
   `completing` 一律 `Shape` 报错）。这把「phase 中间不许睡」落成记录面判据：phase 在
   `running` 下跑，重开后 phase 从顶部重跑，等待之后的活进下一个 phase，需要的东西进
   checkpoint。`sleeping` 只带 `until`（B2 才带 `signals`）。
2. **deadline 存注入钟的值**。`TaskHost::sleep_until(id, until, checkpoint)` 原样落
   `{status:"sleeping", until, checkpoint}`；`sleep_for(id, ms, checkpoint)` 用
   `now_ms()+ms` 算 `until`。`TaskHost` 的钟就是打开会话时的 `Clock`（A1 落的口袋钟），
   全库不读 `SystemTime`。所有打开同一存储的进程必须用同一个钟 —— 这是上游「sleep
   deadlines are stored on `now`」的同一条纪律。
3. **`Wake` 与定时器是纯函数 + 一条驱动接缝**。`tasks::sleep` 给 `Wake{active, at}` /
   `wake_of` / `due_sleeps` / `wakeup_at`（宿主的 `min(now+heartbeat, at)`），全从**已提交
   记录**算，不碰库、不读墙钟。`session::harness::Harness` 包 `TaskHost` + 钟 + 宿主选项：
   `wake()` 给唤醒点，`next_alarm()` 给 Harness 该上的定时器，`resume()` 把到点的睡眠列给
   调度。
4. **`onWake` 是可驱逐宿主的接缝**：`HarnessOptions::evictable(on_wake)` 一旦给了回调，
   `next_alarm()` 恒 `None`（Harness **自己不上定时器**），`wake()` 变化时回调宿主；宿主
   自己保持 alarm、到点调 `resume()`。`polling()`（无 `onWake`）下 `next_alarm()` 给最早
   睡眠点。判据 `b1_under_onwake_the_harness_arms_no_timer_...` 钉这条。
5. **sleeping 可与同一批其它写一起提交**：`TaskHost::commit_state_with(id, next, extra)`
   把任务记录与 `extra` 写放进同一个 `commit_and_publish` 事务（对应 `runtime.commit()`
   返回 `sleeping` 时「与其它写一批」）。`commit_state` 是它的空 `extra` 退化。

**边界**：不做 signal（`signals` 字段、`wake` 的写入归 B2 #139）、不做工具 park（B3 #140）、
不做调度循环（A2 #135）。`resume()` 只列出到点的睡眠，真正的预留 / 跑 phase 由 A2 接手；
B1 判据用 `TaskHost::reserve` 续跑证明「到点从 checkpoint 恢复」。

**反悔点**：A2 落调度器后，`Harness::wake()` 应从内存（invocations / registry / 对账 pass）
算、而不是每次扫库；`wake_of` 的「`pending` 一律 active」也要收窄成「没被定义挡住才算」。
届时 `Wake` / `due_sleeps` / `wakeup_at` 三条纯函数照用，只是喂进来的记录来源从扫描换成
内存视图。若某天要求「睡眠用墙钟而非会话钟」，先推翻的是本条第 2 点（并要重议跨进程一致）。

## 2026-12-10 · B5 #142：ExecutionEnv 接入工具执行（每会话环境 + env-conformance）

**拍了什么**

1. **真后端落成独立 crate `nous-env-local`**（`crates/Nous/EnvLocal`），实现
   `nous_env::FileSystem` + `nous_env::Shell`：真实 `std::fs` + `tokio::process`，含
   `open_binary_reader`（字节区间 / `scan_lines` 的 BOM 口径）、`open_dir_reader`（分页）、
   `exec`（`Line` 走 `sh -c`、`Argv` 直接 exec，逐块标流）、可选 `list_files`（任意深度、
   跳 git ignore、到界 `truncated`）。`watch` 仍 `not_supported`（可选能力）。
2. **每次工具执行前用 `CallMaterials` 现造环境**（上游 `HarnessOptions.env` 的接缝，
   spec §2.2 / §8.4）。`HarnessTurnDriver::with_materials` 装上后，工具循环对每个 tool call
   先 `build` 一次；`Err` 或 `Ok(None)` → **该调用收敛成错误结果**（模型收到），run 不崩。
   没装 `materials` 时沿用装配时那张固定工具表（老调用点零改动）。
3. **`id` 语义靠 `EnvBridge` + 进程内按 id 共享的写队列**：内置工具收的是旧的
   `LegacyExecutionEnv`/`MutatingEnv`，`EnvBridge` 把 `nous_env::ExecutionEnv` 翻译过去；
   `edit`/`write` 的写队列按 `env.id()`（本地 = 绝对 cwd）共享，于是 fresh-per-call 也串行化
   同一文件的修改。
4. **组装根默认行为不变**：`LocalMaterials` 的 cwd = 装配时的 cwd；「每会话一个目录 /
   容器」只需改这一处（按 `conversation` 派生 dir），是 28-sandbox 的形态。
5. **env-conformance 兑现**：上游 20 个 `createCase` 改写进
   `crates/Nous/EnvLocal/conformance/env_conformance.rs`，在 `nous-env-local` 真后端上跑绿。

**边界 / 偏离**

- 9 个 `watchCase` 不搬：`watch` 是可选能力，本票不做原生文件监听（`not-ported.md` 记一条）。
- `exec` 的 `window`（只留尾巴、按速率限速）本票未做真实丢弃：`on_output` 逐块全量送出
  （`skipped` 恒 `None`）。一致性套件对总量的断言通过，但「内存有界地丢中段」留后续。
- “section 渲染与 `runtime.env()` 同一个函数”只落了**接缝**：本仓的段渲染器尚未存在
  （吃文档与写路径合并归 C5 #148），故先只统一了工具执行侧的 env 构造。

**反悔点**：若某天 `nous-env-local` 需要和 `os_env.rs` 合流（后者仍服务旧工具路径），
把两个真后端合成一处、`os_env` 改为 `LocalExecutionEnv` 的实现体；在那之前两套并存是
「新旧契约各一份」的过渡，不是长期形态。`window` 的真实丢弃一旦被下游需要，回到上游
`env-conformance` 的 `windowed exec` 语义实现采样与 `skipped` 计数。
## 2026-12-12 · A5（#134）：effect sandwich 与终态原子四件事落在 `tasks::effect` + `TaskHost`

**背景**：上游 §5.2 的 effect sandwich（commit intent → 外部副作用 → commit outcome）与 §5.3 的
终态原子四件事（写终态 task record + 追加 result entry + 退役任务域文档 + 结算 submission）在
A5 落地；调度循环仍是 A2（#135）、park 仍是 B3（#140）。

**决定**：

1. **纯层放 `pi_durable::tasks::effect`**：`Replay` / `ToolPhase` / `Recovery` 与 intent
   checkpoint、结果 entry、终态 outcome、**一次提交的批次**都是纯函数。提交点与存储扫描放
   `session::tasks::TaskHost`，与 A1 同一条分层（语义可单测、提交才碰 SQLite）。
2. **intent / outcome 分离用同一份任务写路径**：`commit_intent` 走 `machine::commit_state` 把
   checkpoint 换成 `{ phase: execute, arguments, replay, idempotencyKey }`；`finish_tool` 复用
   `machine::with_state` + `stamp_lifecycle` + `commit_and_publish`，不另造第二条任务写路径。
3. **终态四件事一次事务**：`tool_finish_batch` 把 task / entry / 文档退役 / submission 拼成**一批**
   写，`finish_tool` 一次 `commit_and_publish` 提交。判据用 `CommitObserver` 断言「只多一份
   publication，且它同时带四类改动」，用失败注入（非法 status 让 tasks 表 CHECK 在 flush 抛错）
   断言整批回滚——四者要么都在、要么都不在。
4. **`completing` hold 的拆分点按 spec §5.5 rule 4**：任务自有普通工作还活着时，hold 提交
   结果 entry + submission（`completing` 记录带 outcome）；终态记录、任务域文档退役留到
   `finalize_completing`。`owned_work_live` 沿 owner 边 + 自有会话普通遍历（`background` 是边界）。
5. **`durationMs` 取工具任务 `startedAt` 到结果提交的跨度**（`effect::tool_result_entry`），含
   park / 睡眠整段；没有 `startedAt` 记 0。章来自注入的钟，不读 `SystemTime`。
6. **recovery 的决定在库里**：`recover_tool` 读 checkpoint 的阶段与 replay——`call` → 重来，
   `execute`+safe → 重跑（幂等键去重），`execute`+unsafe → `interrupted` 且不重跑。`unsafe`
   的重跑禁止由 `resume_tool_task` 保证（它根本不在该分支调用 exec）。

**不做什么**（票面边界）：调度循环 / ownership 图 / abort 级联归 A2；park 本身归 B3；sleep /
signal 归 B1/B2。**接线到 `turn.rs` 工具环、`library-extend::Runtime::call_tool_with_id` 等 A2
调度器与 B3 park 就位**——现在没有 durable 工具任务在跑那两处，提前接线只会造出一套没人驱动的
相位。C1 的 durable 调用身份（`call_tool_with_id`）届时从工具任务 id + attempt + 调用序号派生。

**反悔点**：若 A2 发现 `finish_tool` 需要在同一事务里同时写别的东西（例如 generation 的 live
文档），把 `tool_finish_batch` 扩成接受额外写即可，事务边界不变。若 park 需要把 `parked`
checkpoint 的 wake 也参与恢复判定，`effect::recover` 里补一条分支，别把 park 逻辑塞进 `finish_tool`。

## 2026-12-03 #143 C0：进程内扩展注册表落在 `pi-durable`，与进程监管分家

**背景**：上游 spec §7.1 的 registry 是「应用持有的进程内值」——命名的一束工具 / 段 / hook /
wrapper / 任务，进程本地、可比 Harness 长寿、不持久化。我们原来的 `library-extend::Runtime`
是半个 registry，但把清单、进程、状态机、`shown` 缓存焊在同一个 `HashMap<name, Arc<Mutex<Extension>>>`，
六条 Rules 一条都没有显式成立。

**决定**：

1. **纯 registry 落 `pi_durable::harness::registry`（kernel）**，不是 `library-extend`。理由：
   §7.1 是 pi-durable 的语义；任务定义与调度器（A2）也在 kernel；registry 是纯数据（Mutex +
   Arc，无进程 / 网络 / 时钟），符合 kernel「零 IO」；`library-extend`（app 层）依赖 pi-durable，
   `Runtime` 能以 `Arc<Registry>` 持有它，反向不行。这样 A2 的 `TaskRegistry` 能**直接**接上：
   快照 `task(name) -> Arc<dyn AnyTask>`，真实任务定义只要实现 `TaskName` 即可下转回具体类型。
2. **`Runtime` 只做发布，不改进程监管**：`start_one` / `reload` / `uninstall` 把进程扩展**投影**成
   `ExtensionSpec`（工具=握手名牌、段=清单 section key）后 `install` / `uninstall` 注册表。发布失败
   **只记诊断、不失败装载**——一个坏清单不许把已起来的进程拖死（监管与注册表分家）。
3. **观测仍从 Runtime 投影**（#81 不变）：`GET /v1/extensions` 走 `Runtime::items()` 扫源码根 + 读
   进程事实，**不从注册表另造第二张表**；注册表是调度器 / hook 分发（A2 / C3）读的那一份。
4. **`BUILTIN_TASK_NAMES` + `NamedTask` 占位**：C0 先把 §8 三条内置任务（`pi.generation` /
   `pi.tool` / `pi.compaction`）以名字占位钉进 `Registry::new`，让「内置永远在场、不可卸载 / 替换」
   在 Runtime 里也真成立；真实任务定义由 A2/A3 实现 `TaskName` 后替换实现，注册表语义不变。

**边界**：不做 wraps 本体（C6 #149，C0 只先立 `ToolWrap`/`SectionWrap` 的纯函数类型约束）；
不改进程监管语义（隔离 / 预算 / 熔断全部保留）；hook 分发本体归 C3 #146。

**反悔点**：若 A2 发现需要的不只是任务的「名字」而是按 kind 之外的东西（例如按 phase 预取），
在 `AnyTask` 上加默认方法，别把调度器类型塞进 registry。若将来注册表需要跨 Harness 持久化
（与上游「不持久化」相反），那是重新评估整个 §7.1 的时刻，不是给 registry 加一张表。
## 2026-12-12 · A2（#135）：调度器 / abort 级联 / 结构化并发落在 `tasks::{ownership,scheduler,runtime,defs}`

**背景**：上游 `scheduler.ts`（3,401 行）是任务机器的驱动。A1 落了记录机器（`TaskHost`），A5 落了
effect sandwich；缺的是**驱动**：预留循环、phase 边界、abort 四步、ownership 遍历、结构化并发。
票 #135 把这一层补上；总票 #132 已推翻「不取 checkpoint 机器」。

**决定**：

1. **不新建 crate**：四个文件放 `crates/Pi/Durable/src/tasks/`（A1 已开的目录）。`ownership` 只读
   一批记录，`scheduler` 只持 `Session` + `TaskHost` + 注入 `Clock` + `TaskRegistry`，`runtime` 是
   handler 手里带 gate 的运行时，`defs` 是 `TaskSpec` / `TaskRegistry`（C0 #143 来替换实现）。
2. **驱动是串行的（本票的已知弱化）**：`run_once` 一次跑一轮，同一时刻至多一个写者；invocation
   在 `run_task` 里「同步跑到停」。**不**用常驻 tokio task + `signal/join`。这样做的代价是
   「上游决策区读到未发布写就等它重跑」与「abort 时 join 一个真并发的 run」在本库退化成「串行，
   窗口观察不到」。**四步 abort 协议仍然成立**：mark 先落 → run 循环每个 phase 前重读、见 mark 就
   `signal.end()` 不再提交 → owned 工作排干后才起 abort invocation；结构性 gate 在
   `TaskHost::runtime_commit`（run 模式带 mark → `CommitError::AbortMarked`），不靠调用方自觉。
3. **ownership 每次决策重建**（扫全部任务 + 全部会话），不抄上游的惰性装载 / overlay / sweep /
   group commit。判据不看性能（笔记 §4.1 明说「最小实现可以每次决策重建」）。
4. **`completing` hold 复用 A5 的判据**：`TaskHost::runtime_commit` 收到 `Terminal` 而
   `OwnershipIndex::has_owned_live` 为真时改写成 `Completing`；`reconcile` 每次都重评、排干后
   `finalize_completing`。scheduler 自写的 `faulted` / `orphaned` 走 `commit_outcome`，同样 hold。
5. **`abandonOnRestart` 由第一次调度 pass 标 `restart`**（`open` 只对账、不标任何任务）；定义在时
   abort handler 才跑（restart 标记等定义），定义缺失时保持 blocked / `orphaned`。owner 是 `pi.tool`
   且 checkpoint 在 `call` / `parked` 时保住子任务（不标）。
6. **`wake()` 收窄 blocked**：`Scheduler::wake` 从记录 + registry 算，`pending` 但被定义挡住的
   不算 active（B1 的 `wake_of` 一律算 active）。**尚未**把 B1 `Harness::wake` 改成读这个内存视图
   ——Harness 仍是旧扫库版；接线留给「B1 / A2 合并后收口」或后续票。

**不做什么**（票面边界）：不做 sleep / signal 的驱动（B1 已落睡眠，B2 做 signal；本层只让到点的
sleeping 可跑），不驱动生成（A3 把 generation 落成任务定义）。`turn.rs` 的生成循环仍归 A3。

**反悔点**：写者变多（C0 registry 订阅、A3 的 `pi.live` 写者、D4 的投影提交）后，「串行 + 每次
重建」会开始丢语义（mark 与在飞 checkpoint 提交之间的窗口可见）。那时要补
`Session::commit_with`（`pub(crate)`，决策与写同一把锁），并把 `Scheduler` 的决策函数改成决策区；
`tests/session.rs` 的公开面判据保持不变（`pub(crate)` 不动公开面）。

## 2026-12-13 · A3：`pi.generation` 落在 pi-durable（backend 注入），生产接线暂留 turn.rs

**背景**：票 #136 要把 `turn.rs` 的手写循环降级成 `pi.generation` 七相位任务。约束是
`pi-durable` 的生产代码**不依赖 provider 半**（AGENTS.md：kernel 只拿 `nous-ai-types` 的纯半）。

**决定**：

1. **任务定义放 `crates/Pi/Durable/src/tasks/generation.rs`**，模型/工具经 `GenerationBackend`
   trait 注入（JSON 面）。真 provider 适配器 `ProviderBackend` 在
   `crates/Nous/Sessions/src/generation_backend.rs`，用 `generation::stream_response` 复用既有
   partial 节流落 `pi.live`。判据用假 backend 数请求次数；另有一条真 `FauxProvider` 走适配器的
   判据（`crates/Nous/Sessions/tests/generation_adapter.rs`）。
2. **7 个相位 + abort**：`prepare` / `request` / `retry` / `poll` / `tools` / `finish` / `drain`。
   `afterTools` / `yield` 是 spec v3 的第 8/9 变体，属 C4 #147，本票**不落 handler**（checkpoint
   形状留给 C4），与笔记风险 2 一致。
3. **相位跑在 A2 调度器的单任务子上**：`Scheduler::open_scoped` + `run_task_now` 只驱动「这一条」
   generation 任务（不扫全库），复用 `run_loop` 的相位边界 / gate / 「同 checkpoint 无进度 → fault」。
   这样 A3 是 A2 的第一个生产消费者，又不把一个常驻调度器塞进 AppState（那是 C2 / 后续票的形态）。
4. **entry id 在提交锁内 mint**：新增 `EntryDraft` + `TaskRuntime::commit_with` / `TaskHost::
   runtime_commit_with`，把 assistant / tool-result entry 与那次状态转换写成**同一事务**（撞 id
   的结构性问题一处解决）。
5. **工具轮就地执行**（工具任务相位属 A4 #137）：`tools` 相位按调用顺序跑 backend.execute_tool、
   落 `pi.tool-result` entry，再回 `request`；`run.turns` 在开轮那次提交 +1，到 `maxTurns` 那轮
   工具照跑、run 以 `unanswered` + `turn_limit` 结束。

**不做什么（票面边界）**：不实现压缩本身（D2 #151，只在 `prepare` 留 overflow 检查与等待点）、
不实现 hook（C3/C4）、不做 inbox steer（D1）。

**已知偏离 / 待接**：`HarnessTurnDriver::run`（turn.rs）**仍是手写循环**作为生产路径——本票交付的是
`pi.generation` 任务定义 + 真 provider 适配器 + 判据，但**尚未把 `run` 切成薄壳**。原因：手写循环还
同时拥有 SSE 事件投影（`message_end` / `partial`）、actor 盖章、以及 `commands::abort` 这条独立的
中止路径，这些与 A4（工具任务）/ C4（hook）/ D1（inbox）耦合；在没有那些相位时强行替换会让既有
`turn_end_to_end` / `turn_resume_orphans` / `turn_real_provider` 判据退化。**反悔点**：A4 + C4 + D1
落齐后，把 `run` 改成「建 `GenerationInput` → `generation::run_generation` → 把 outcome 映射回
`TurnOutcome` 并补发事件」，`resume.rs` 的半截基线逻辑随之并入 `prepare`（判据已在
`generation_task.rs::a3_half_text_*` 先钉住）。

## 2026-12-13 · B2（#139）：Signals 落在 `tasks::signals` + `TaskHost::signal` + `/v1/tasks/:id/signal`

**背景**：上游 §5.7 Signals（等外部世界的唯一通道）+ §5.6 Wakes 的 signal/expired 两支 + §2.2
`SubmissionNotify` 都指向同一个原语：值先落库、睡在该 key 上的人被唤醒、key 只等一次。B2 立原语
与 `/v1` 接缝；工具 park（B3 #140）与 hook gate（C3 #146）不碰。

**决定**：

1. **值住任务 record 的 memos**：`pi.signal.<signal 名>/<key>` = `{version, value}`，唤醒消费后加
   `consumed: true`，过期则 `{expired: true}`。signal 名不含 `/`，所以名字不撞；`pi.` 前缀归
   Harness。值与 memos 同寿命（跨 checkpoint / 对账 / 交接 / 迁移都在，终态/`completing` 才丢）。
   这直接复用了 A1 的 `TaskRecord.memos`，不新增表、不新增列。
2. **纯判定在 `tasks::signals`**：`define_signal` / `SignalToken` / `SignalKey` / `deliver` /
   `wake_sleeping` / `ready_signal`。schema 用仓里已有的 `jsonschema`（与 pi-ai / nous-tools 同一份，
   不新引校验器）。投递结果域逐字对齐：`delivered` / `duplicate` / `invalid` / `closed` / `not_found`。
   `deliver` 的顺序完全照 spec：终态/abort → invalid → duplicate/expired → deadline 到 → delivered。
3. **`NextState::Sleeping` 带 `signals` + 可选 `until`**：`signals` 为空且 `until` 为 `None` 的睡眠由
   `commit_state` 拒；睡在**已消费 / 已过期**的 key 也拒（一个 key 只等一次；同种 signal 第二次等
   用新 key `ci-1` / `ci-2`）。这条拒绝放在 `machine::commit_state`，与「phase 中间不许睡」同一个口。
4. **唤醒由预留写 `wake`**：`TaskHost::reserve` 对 `sleeping` 调 `signals::wake_sleeping`（signal /
   expired / time），对 `waiting` 按 `on` 的终态算 `{reason:"tasks",ended}`；`machine::reserve_parked`
   把 `wake` 与 consumed/expired 标记**一次提交**落库。这是 spec §5.6「reservation commit writes wake」。
5. **`tx.signal()` 与 `harness.signal()` 分开**：`TaskHost::signal` 在自己的 commit 落一条任务写
   （Harness 调它 + `refresh()`）；`TaskHost::signal_writes` 只构造那条写、交回给调用点放在该 commit
   的**第一个表写之前**（对应上游 `tx.signal()` 与 `ReadAfterWrite`）。本票没有「同事务投递」的调用点，
   这一条留给 D1 的 submission settle 复用。
6. **`/v1` 接缝**：`POST /v1/tasks/:id/signal`（归 `Sessions` 模块），Bearer token 鉴权与其它 `/v1/*`
   一样走 `auth.rs`；`pi-durable` 的 `Harness.signal()` 只认 task id、**不检查谁在发**（鉴权是宿主的事）。
   回包 `{ "result": <五值之一> }`；HTTP 码是这张表的镜像（delivered/duplicate=200、invalid=400、
   closed=409、not_found=404），请求体本身不合法才走 `{error}`。
   **本票没有进程内 signal 注册表**（扩展在进程外，signal 由宿主转投），所以 `schema` 由已鉴权的宿主
   随请求给出；注册表落地后改为按 `signal` 名查表、不再从请求取 schema。
7. **`readSignal` 只做同版本**：值版本 != token 版本时抛（这一票没有 `migrate` 回调，spec 的跨版本
   迁移留给后续），合 schema 才返回。值在唤醒后仍可读到任务结束。

**边界**：不做工具 park（B3）、不做 hook gate（C3）、不做 submission settle 的同事务投递（D1）。
migrate 回调与 signal 注册表不在本票。

**反悔点**：signal 注册表落地时，第 6 点的「schema 从请求取」要改成「按名字查表」，`/v1` 请求体
去掉 `schema`（或忽略它）。若某天要限制「一个任务最多存多少 signal」，加在 `deliver` 的 memos 写入前。
A2 调度器接管后，`resume()` / `wake()` 应把「signal-ready 的睡眠」与「到点的睡眠」一视同仁地列给
预留，别再靠调用点手算。

## 2026-12-13 · B3（#140）：工具 park 落在 `tasks::tool` 的三相位 `pi.tool`，checkpoint 由宿主落库

1. **park 是任务相位，不是进程内循环**：`pi.tool` version 4 三个相位 `call` / `execute` / `parked`
   加 abort handler，全走 A2 的 `Scheduler`。`execute()` 返回 park 后，本模块把 park 转成
   `NextState::Sleeping` / `Waiting`，`parked` checkpoint（参数 + replay + 幂等键 + park 自己的
   checkpoint + 累积的 details/diagnostics）写进**任务 record**——扩展本身不存任何 checkpoint。
   唤醒那次预留写 `wake`，`parked` 相位把它与上次的 checkpoint 注入 `ToolRunRequest`。
2. **工具经 `ToolBackend` 注入**（与 A3 的 `GenerationBackend` 同构）：`pi-durable` 不认识帧协议，
   只认识一张 JSON 面（`execute` → result 或 raw park，`cancel`，`after_tool`）。生产适配器
   （把 `nous-extend::call_tool_resumed` 包成 `ToolBackend`）与嵌套槽位归 **B4 #141**；本票判据用
   假 backend 钉 park / cancel / invalid_park / replay 语义。
3. **park 的形状校验与语义校验分开**：形状（`kind` 是 sleep/wait、不带 result 字段、不同时 sleep+wait）
   在 `tasks::tool` 里做；睡眠规则（`until`/`signals` 至少一个、一个 key 只等一次）复用
   `machine::commit_state`；`wait.on` 的归属在本层用 `get_task` 判。任一不过 = `invalid_park` 错误结果，
   **过 `after_tool` 链**、任务 `failed`（spec §7.3）。
4. **`after_tool` 只留注入点**：C3 #146 才落真正的 hook 链；本票给 `ToolBackend::after_tool` 一个缝，
   让 `invalid_park` / `tool_error` 能「被链看到」（判据断言的就是它）。
5. **cancel 的触发点**：abort handler 在 `parked`（或 `execute`+`wake`）时跑一次 `cancel`，带上次
   park 的 checkpoint、`api.wake` 为 `Null`；第一次跑在 park 前被掐断（`call` / `execute` 无 wake）不跑。
   park 的 commit 因期间被 abort 标记而拒绝时，用**那份从未存储的** park checkpoint 先跑一次 `cancel`
   （spec §8.4 尾段）；这一次可能和随后 abort handler 的 cancel 叠加（规范允许 cancel 幂等多次），
   但「park 期间 Stop」这条只有 abort handler 一次。
6. **SDK / 帧协议**：扩展工具调 `ToolCtx::finish_park` 发 `kind:"park"` 帧后返回 `Parked` 哨兵；宿主帧
   里多带 `wake` / `checkpoint`，工具用 `ToolCtx::wake()` / `checkpoint()` 读。`Runtime::call_tool_resumed`
   返回的 `ToolOutcome.park` 为 `Some` 时表示这一跑 park 了、没有 result、没有提交。

**边界**：不做 hook 本体（C3）、不做嵌套 `executeTool` / `NestedCallDoc` / `pi.live` 槽位（B4）。
`cancel` 里禁止起嵌套调用或任务：本票没有嵌套调用的入口，天然满足；B4 落 `execute_tool` 时要显式拒绝。

**反悔点**：B4 落嵌套调用时，`parked` checkpoint 要加 `NestedCallDoc` 成员与 `pi.live.nestedTools` 槽位，
`ToolBackend` 要让工具拿到 `TaskRuntime`（现在的 `ToolRunRequest` 只有 JSON 面）。生产适配器接进
`turn.rs` 的工具环时，把 `ToolBackend` 换成 `nous-extend::call_tool_resumed` 的真实现，并给每个工具的
`replay` 从清单/注册表解析（现在由 backend 的 `replay(tool)` 决定）。若某天 park 的 commit 拒绝与 abort
handler 的 cancel 叠加被实测成问题，给 `cancel` 加一个 per-attempt 去重键（现状按 spec 允许多次）。
## 2026-12-13 · A4（#137）：Reset / Handoff 落在 `pi.generation` + 最小 `pi.inbox`

**背景**：上游 README「Reset and Handoff」+ spec §6 / §8.3 / §8.5。`reset()` 开一个新上下文：
模型不再看见旧 entry（head 标记下界），旧 entry 留在库里，rewind / fork 语义不变。工具也能用
`control: { handoff }` 起新上下文并让 run 继续，用 `control: { terminate }` 结束 run。

**决定**：

1. **两条落点**：`session::commands::reset()` 负责**受理**（空闲直接写一条 `head="self"` 的
   `pi.reset` + `write/done` submission；忙时写 `write/queued` 并排进 `pi.inbox`）；
   `tasks::generation::phase_tools` 在工具轮边界负责**落地**（排队 reset 胜出：追加 reset entry、
   当前 run 以 `unanswered` + reason `reset` 结算、旧 entry 不动）。
2. **`ToolControl` 进 `GenerationBackend` 的 JSON 面**：`ToolExecution.control = { terminate?,
   handoff?, addTools? }`。`ProviderBackend` 把 `AgentToolResult.terminate` 映射成
   `control.terminate`；`handoff` 暂无生产工具来源（`AgentToolResult` 没有该字段），判据用假 backend
   覆盖，等 C4 的扩展 `control` 通道。
3. **上下文按 head 标记切**：新增 `tasks::generation::active_messages()` —— 最新一条带 `head` 的
   entry 是区间下界，之前的模型不再看见；`edits` 同 target 取最新（omit/replace）。`turn.rs` 的
   转录装配也改用它（**只换装配，不碰手写循环**，既有判据不退化）。这就是「下一次请求只见 handoff
   文本 + 之后 entry」的实现。
4. **`run.last`**：terminate+handoff 轮的终态 outcome 里带 `result.last = handoff 的 reset id`
   （对应 spec §7.2 `RunSummary.last`）。`finish` 相位落 `RunSummary` 归 C4；本票先在 outcome 里
   可观测，不去给 `LiveRun` 加字段（避免动一堆现有 struct literal）。
5. **`pi.inbox` 是 A4 的最小形状**：只支持 `write`（reset）与 `input`（steer/followUp 形状占位）。
   **完整三态 / admit / SubmissionSettled 归 D1 #150**。本票不接生产 `turn.rs`。

**边界 / 已知偏离**：`turn.rs` 的手写循环**仍是生产路径**，它不读 `pi.inbox`，所以「忙时
`reset()` 排队并落地」只在 `pi.generation` 驱动的路径上成立；生产的 `pi.live.run` 也还不由
`turn.rs` 维护（它只写 `generation`），`reset()` 在真机上会误判空闲。这两条都随 A4+C4+D1 的
薄壳接线（decisions 2026-12-13 A3 的反悔点）一并解决。不做压缩（D2 #151）。

**反悔点**：D1 落真 inbox 时，把 `harness::inbox` 的两种 item 扩成上游三态（steer/followUp/
write）并补边界选择（`prepareBoundary`/`applyBoundary` 的 one-at-a-time / all），`commands::reset`
改为走 `admit`；`turn.rs` 切成薄壳后删掉它自建 `pi.live.generation` 的那段，让 `run` 由
`generation::start` 统一维护。

## 2026-12-13 · D4（#153）：`pi.live` 提交纪律 —— 每状态转换一次提交

**拍板**：工具槽 `pending → running → done`、nested slot、`sleeping` / `waiting` 状态、
generation 的 attempt / retry / deferred、压缩的每次状态变化，**各自带一次提交**，不许攒到
下一次别的事件（`live.rs` 模块注释那条纪律，`turn.rs` 此前没兑现）。`checkpoint_when`
照抄不改，不加 delta 计数上限。节流（100 ms 时间闸 + 单飞 + 100 KiB/s 配速）**只管进度、
不管状态**。

**落地**：

1. `harness/live.rs` 补六个 draft 变更形状（提交点在调用方）：`admit_tool_slots`（一轮全部
   `pending` 槽一次入场）、`start_tool_slot` / `finish_tool_slot` / `append_tool_output` /
   `set_tool_output` / `end_tool_slots`；`ToolStatus` 补齐上游五值（`sleeping` / `waiting`
   随工具 park 接线落写入点）；`output_pause_ms` 把上游 `PROGRESS_BYTES_PER_SECOND`
   （100 KiB/s）+ 100 ms 最小间隔的配速公式落在 durable 层。
2. `turn.rs` 工具环按纪律逐次提交：入场一次 → 每调用 running 一次 → 节流进度若干次 →
   done 一次 → 轮结束删 `tools` 一次。进度发布器（`ToolSlotPublisher`）吃 `on_update`
   全量输出，追加配准、配不上整段覆盖；`stop_and_flush` 在 `execute` 返回后等在飞的那次、
   再终局 flush（上游：终态提交前的最后一次 flush）。
3. `harness/project.rs` 的工具投影认批量入场两种形状（整数组 `Set` / `Splice`），且
   `Start` **只在 `running`**：入场那批是 `pending`，卡片在进 running 的那次提交里开
   （否则每个 pending 槽都开一张空卡片）。

**边界 / 已知偏离**：

- 最小轮次**没有每调用结果 entry**（一轮一条终态 entry，工具结果在它的 `data` 里），
  所以 `ToolSlot.entry` 恒缺席（同 faulted / 孤儿那样不写这个键）。
- `sleeping` / `waiting` 只补了类型面与 `checkpoint_when` 断言；写入点随 B4 #141（嵌套
  槽）与工具 park 接线落，B3 的 `pi.tool` 相位按票面边界不碰 `pi.live`。
- 配速**对齐规则、不对齐类型**：`pi_chord::output::Progress` 的同步定时器 API 接不进
  `turn.rs` 的异步发布路径，节流在发布器里按同一公式实现（100 ms 闸 + 单飞 + 100 KiB/s）。
- 未知工具仍按既有行为**报错结束这一轮**（不改成 `tool_unavailable` 错误结果），但槽先
  收尾成 `done`，不把 `tools` 留在 live 里。
- 压缩的状态提交点（`add/remove/fail_compaction_status` 的调用方）随 D2 #151 落。

**反悔点**：B4 落嵌套调用时，`NestedToolSlot` 的写入点直接复用本票的 `tool_slot` /
`finish_slot` 与 draft 形状；`turn.rs` 切成薄壳（generation 任务驱动）后，工具环的提交点
从 `commit_live_change` 换成 `tasks::generation` 的相位提交，纪律不变。

## 2026-12-14 · C3（#146）：`beforeTool` / `afterTool` 落在 `tasks::{hooks,tool}`，熔断 fail-closed

**背景**：上游 §7.2 的 Hooks 表与 Gates 全节：hook 是任务在提交决策前问的一个 typed question，
由任务在 phase 边界 commit；`beforeTool` 是参数替换链（第一个 block/sleep 短路），`afterTool` 是结果
替换链。本仓把扩展进程外置后多出一个上游没有的维度：**hook 不可用但工具仍可用**。

**决定**：

1. **语义在 `pi-durable`、传输在 `library-extend`**。`tasks::hooks` 只放纯类型（`Decision` /
   `GateSleep` / `ToolCall` / `HookClass` / `HookError`）与组合函数（`run_before_chain` /
   `run_after_chain`）；`tasks::tool` 是 `pi.tool` 任务（`call` / `execute` 两相位 + abort），把
   `resolve → repair → validate → beforeTool 链 → 再 validate → intent → execute → afterTool` 串起来。
   hook 的真正来源是宿主侧的 `ToolHook` / `ToolHookRegistry` 接缝；进程外怎么把帧送到扩展是
   `library-extend` 那一层的事（`ToolHook` 的进程外实现留待扩展 handshake 声明 hook 之后再接）。
2. **gate park = 睡眠落库 + 每次 wake 从顶部重跑整个 `call` phase**。`sleep` 提交 `sleeping`、
   checkpoint 仍 `{phase:"call"}`、槽位 `sleeping`；预留把 `wake` 写下来，`call` 重跑解析 / 校验 /
   每条 `beforeTool` / 再校验。**intent 落库后 `beforeTool` 永不再跑**（checkpoint 换 `execute`，只由
   恢复到达）。deadline 用 hook 自己的 `api.memo()` first-writer-wins 固定一次，跨 wake / 重启 / 注册表
   变更都复用（判据 `c3_deadline_is_fixed_across_wakes_by_memo`）。
3. **注册表说了算**：`Scheduler::publish_gates()`（注册表发布 / 快照替换）与 open 首轮把 parked 的
   `pi.tool` gate 调用（`gatedCall`：`sleeping` + `{phase:"call"}`）放成可跑，让**现在装着的 gate**
   重审；`until` 已过走 deadline 路径（`expired`）。这是 spec §7.2「The gates installed now decide」。
4. **fail-open / fail-closed（本仓独有，上游没有）**：扩展熔断时 gate 不可用。**gate 类
   （`HookClass::Gate`，能 block/sleep 的）fail-closed**，返回 `block("审批扩展不可用…")`——审批者缺席
   时宁可不放行；**section / observer 类（`HookClass::Observer`）fail-open**，跳过、保留 `shown`
   零增量、不影响别的段或工具。判据 `c3_gate_breaker_fails_closed` / `c3_observer_breaker_is_fail_open`。
   反悔点：若将来能便宜地判断「这个 gate 本来会不会挡这条调用」，可收窄成「只挡它本来会挡的」，
   避免熔断时连无害工具也挡。
5. **审批绑定参数 + 参数修改类扩展排在审批类之前**：审批的 key 由它**看到的参数**派生；后面的 hook
   改参数会让调用以没人批过的参数执行。所以**宿主的扩展编排**把「参数修改类」排在「审批类」之前，
   让审批看到的是最终参数（判据 `c3_approval_sees_replaced_arguments`：用原参数 key 不解锁、用替换后
   参数 key 解锁且工具按替换后参数执行）。这条组合策略是宿主的事，不是单个 hook 能自保的。
6. **`afterTool` 吃每一个结果**：`call` 拒绝（`tool_unavailable` / `invalid` / `blocked` /
   `invalid_park`）与 `execute` 的 `interrupted` / `restart_limit` / abort 都构造成带 diagnostic `code`
   的 Harness 错误结果，**同样过 `afterTool` 链**；过了 `restartLimit` 链不再跑
   （`limit::after_tool_runs`）；abort 在 abort handler 里跑链。harness 错误结果仍 `completed`
   （isError 结果照 spec「An isError result still completes」），`execute()` 抛错才 `failed`。
7. **hook 没有 commit 权**：hook 只回答 `Decision`，任务在 phase 边界 commit；hook 的外部副作用随
   phase 重跑，必须按任务派生的键幂等，预留资源由 `afterTool` 在结果里释放。

**边界**：只做 `beforeTool` / `afterTool`；其余 7 种 hook 归 C4 #147。`parked`（工具内部 park，`execute()`
返回 `ToolPark`）归 B3 #140，本票的 gate park 用的是 `{phase:"call"}` 睡眠，不是 `parked`。
**未接**：扩展进程的 `beforeTool` / `afterTool` 帧（需 handshake 先声明扩展提供哪些 hook；C0 的
`HookRegistration` 目前只记任务名）。判据用 `StaticToolHooks` 注入进程内假实现。
## 2026-12-15 · C6（#149）：wraps 走**方案 1 声明式 wrap**（进程外置下唯一能落地的形态）

**背景**：上游 `wrapTool(bash, b => ({ ...b, execute: timed(b.execute) }))` / `wrapSection(key, …)`
同进程拿到工具 / 段对象、返回新对象；跨扩展同名工具后者替换前者，`wrapTool()` 装饰的是
**胜出的那个**；wrapper 纯函数、永不 park、原样返回 base 的 park（spec §7.1 / §7.3）。
进程外扩展两样都拿不到：宿主内存里的对象看不见，别的扩展注册了什么也看不见 —— 这是**信息面
问题**，不是 IPC 预算问题（多贵的帧往返也换不来「看见 base 对象」）。票面三条出路里，
方案 2（wrap 帧往返）仍只能包参数与结果、每次调用两跳 IPC；方案 3（放弃）把最常见的三类
横切一起扔掉。

**决定**：走**方案 1「声明式 wrap」**。

1. **`nous.json` 增 `wraps` 声明，aspect 是枚举**：工具 `timing` / `argvPrefix` / `deny`；
   段 `prefix` / `suffix`（文本后处理）。不接受任意代码 —— 清单无权声明预算（E7）的
   哲学一致：能声明的只有「包什么」，不能声明「怎么包」。`PROTOCOL` 不变（纯清单层，
   帧协议一字不动）。argvPrefix 的前缀文本 / deny 的理由 / 段的先后缀文本都是清单里的
   **数据**（`text` 字段），不是代码。
2. **能力窄但可审计**：枚举 aspect 覆盖最常见的三类横切（计时 / 参数或前缀改写 / 拒绝），
   每个声明都能在清单里逐条读出来；宿主按枚举实现，进程外扩展不执行任何新代码。
3. **解析在 registry、应用在宿主**：`pi-durable` 的 `RegistrySnapshot::resolve_tool` /
   `resolve_section` 按 spec §7.1 落「选中的扩展按序 → 同名后者胜 → wrap 装饰胜出的那个」
   （纯数据，可单测）；`library-extend` 在调用时解释 aspect：deny 直接拒（调用不进扩展
   进程）、argvPrefix 改写 args、timing 量出耗时写进 `ToolOutcome.duration_ms`（将来
   接 durable 结果时进 `durationMs`）、段 wrap 在渲染装配后做文本前后缀。
   **工具归属的真相在调用方**：握手只自报内容派生的名牌（`skill:<名>`），**不广播工具名**
   （C0 注释「工具名来自握手的名牌」与实现不符，#149 顺手纠正）——注册表的工具束为空，
   `call_tool_selected` 收调用方解析好的扩展名（agent 侧解析时按注册表规则定胜负），
   wrap 声明（清单里写的）走注册表按选中序收。agent 侧把 `resolve_tool` 接进工具解析
   时，工具束要从 durable 侧的真值填（后续接线票）。
4. **官方三条保留**：按选中扩展顺序应用（扩展序 → 声明序）；纯（声明式天然纯：数据进、
   数据出，不改入参、不产生新副作用面）；永不改变 park 语义（wrap 层不碰 park 路径，
   base park 原样回传）。

**边界 / 已知偏离**：

- **argvPrefix 的语义钉死**：args 是对象时前缀接到**第一个字符串字段值**前面（bash 的
  `command` 就是它，venv 场景 `source .venv/bin/activate ls`）；args 是字符串时直接前缀；
  数组取第一个字符串元素；其它（无字符串可前缀）不改参数并记一条诊断 —— 不静默吞掉。
- **同名工具跨扩展在真机上的定胜负时机**：本运行时的名牌是全局唯一槽位（EX-59），两个
  扩展声明同一工具名时**后装载的直接拒载**，到不了解析层；registry 的「后者胜」规则在
  注册表层成立（重装、换序、将来若名牌放开时），真机演示用「wrap 扩展不占工具名」的
  形态（timing / deny / venv 都不提供被包工具）。
- **没有「wrapper 抛错 / 改名」这条路**：上游 wrapper 抛错或换了目标名会让目标在那次解析里消失
  （`tool_unavailable`）；声明式 wrap 没有可执行体，自然也不会抛错、不会改名。`deny` 的语义
  因此定在**调用**而不是解析：工具仍在清单 / 工具表里，宿主拒掉调用（`tool_denied`），
  调用不进扩展进程 —— 这是「可见但不可用」，与上游「目标消失」是有意差别。
- **wrap-only 扩展仍要有一件自足能力**：上游 `Timing` 只声明 `wraps`；本仓 EX-03 拒绝
  空能力扩展（`Manifest::is_empty` 只看 sections / handles），所以 timing / deny / venv 这类
  样例都带一个 `probe` 句柄才装得上。wrap 只装饰别人的工具 / 段，不算自足能力。
- **失败轮不二次装饰**：某扩展这一轮调不通时，它的段文本来自已提交 `pi.system`（C5 #148 的
  `shown`，上一轮已含 wrap 装饰）；wrap 只装饰本轮新渲染的文本，失败轮跳过 —— 否则每失败
  一次就多一层前缀。
- **会话选中的扩展名还没接线**：`pi.agent` 的 `extensions` 字段、宿主按会话解析选中项
  归后续票；本票的运行时 API（`call_tool_selected` / `render_turn_with_extensions`）
  收显式选中项列表，服务端现接线处传空 = 不应用 wrap（行为同今天）。

**反悔点**：出现枚举覆盖不了的真实横切需求时，回到方案 2（wrap 帧往返）：每次调用两跳
IPC、仍只能包参数与结果，且要新增往返帧 schema；届时在本文追加条目写清代价。

## 2026-12-16 · D1（#150）：Inbox 三态、`admit`、final 后继 run 与 `SubmissionSettled`

**背景**：spec §6 全章 + §2.2 的 `SubmissionDraft` + README「Busy Conversations」+ 示例 `19-inbox`
/ `34-submit-in-commit` / `43-subagent-waits`。A4 只落了 `pi.inbox` 的 write / reset 一半。

**决定**：

1. **准入是一批写，不是 `Tx`**：`harness::submissions::admit` / `admit_with(session, draft, extra)`
   在存储锁内读快照（requestId 去重、`pi.live` busy、`pi.inbox`、活动范围 head），算好下一版后
   与宿主的 `extra` **一次提交**。被拒（`Busy` / `Idle`）时宿主的写一条不落。上游要求「准入先于
   提交的第一条表写」；本库把读快照与写放在同一个 `admit_with` 里，天然满足。
2. **边界是纯函数 + 一次提交**：`harness::inbox::plan_boundary` 只算 appends / users / stale /
   remaining。`apply_boundary`（准入内）与 `generation::finish_answer` / `apply_post_tools_boundary`
   （run 内）各自 mint entry id、拼 placement / stale / notify 写，**一次 commit 落全批**。
3. **final 边界在同一提交里起后继 generation**：答案 entry 先 mint，边界选中的 user entry 后 mint
   （保证「答案在前、下一轮输入在后」），同时写后继 `TaskRecord`(pending) 与 `pi.live.run`。
   `run_generation` 驱动完一条任务后读 `pi.live.run.taskId`，是未终态的新任务就继续驱动 ——
   这就是「followUp 排到 run 之后」在本库的落点。`entry_id == 0` 表示调用方没预铸答案 entry，
   在该提交里 mint（`TaskRuntime::mint_id`）。
4. **`SubmissionSettled` 与结算同批**：结算一条带 `notify` 的 submission 时，用
   `signals::deliver` 把**结算后的记录**投给 `notify.taskId` 的 `notify.key`，任务记录写与
   submission 终态写在同一批；generation 的 `settle_run_inputs` 与准入 / 边界的 write 放置都走它。
5. **abort**：`commands::cancel` 在 `reason == user_cancel` 且这条会话有活任务时，同一提交撤回排队
   user 输入（`onAbort: "keep"` 留着、排队 write 留着）；超时 / 扩展死 / 孤儿只让失败那轮结算自己的
   输入，inbox 原样留。`Submission.abort()`（`submissions::abort_submission`）连 keep 也撤。
6. **`wait()` 是宿主侧轮询**：`submissions::wait` 读终态（done / unanswered+reason），丢掉 future
   只取消等待；结算发生在别的提交里，不需要额外等待通道。
7. **`drive_to_end` 跟 abort mark**：带 `abortRequested` 的任务用 `InvocationMode::Abort` 驱动；
   否则 `run_loop` 规则 3 直接停，drive 会空转。
8. **`TaskMigrator: Send + Sync`**：D1 的并发判据（忙时准入）要把 `run_generation` 放进
   `tokio::spawn`，而 `run_task` 的 future 会持有 `Option<&dyn TaskMigrator>`；给 trait 加这两个
   自动 trait 边界（实现者本来就都是纯值）。

**边界 / 已知偏离**：

- 不做 afterRun 任务与 `run.afterRun` 的 `[]` 阶段（C4 #147）；successor 是**普通后继 run**。
- `runFailure.first`（continue 从失败 run 的 first 续起）未落；`start()` 不写 `pi.live.run.first`，
  只有 final 后继 run 的 run 值带 `first`。
- 生产 `turn.rs` 薄壳仍未接线（A3/A4 记过的同一条）；本票判据都走 `pi.generation` + `submissions`。
- `rust` 侧没有 `Tx`，`admit_with` 的 `extra` 写只保证「同提交 / 被拒全不落」，不保证准入读不到
  调用方在 `extra` 里的写（上游的 `ReadAfterWrite` 反例）；调用方应把读放在 `extra` 之前。

**反悔点**：真需要「宿主读自己的写之后还能准入」时，给 `Session` 加事务对象（`#13` 的决定反过来）；
afterRun 落地时把 `finish_answer` 的 successor 分支换成 C4 的 afterRun 任务，并让 `run.inputs=[]`
的 busy 阶段走同一处结算；多写者争 `mint_id` 成为瓶颈时把 `TaskRuntime::mint_id` 并进提交点。

## 2026-12-15 · C5（#148）：`pi.system` 收敛到一个写入口；会话内事实与全局生命周期分家

**决定**：

1. **记录形状与增量只有一处**：`pi_durable::session::system`（`replay_sections` / `plan_patches`
   / `record` / `writes`）。端点层 `Nous/Server/src/routes.rs::inject_system_sections` 走
   `Session::commit`；探针那条 `library_extend::audit::ensure_system` 改成调用同一个 planner，
   只保留自己的 `Storage::commit` 传输。改之前是两条形状不同、互不可见的写路径
   （`model[0].sections` 与 `data.{text, generation}`），于是「已提交的段文本」有两份真相，
   扩展手里还有第三份（`Extension.shown`）。
2. **段按 section key 进 `sections`**（wire 改了：合并的 `sections.extensions` → 每段一键，
   值是按清单 `tag` 包好的 `<tag>\n…\n</tag>`）。理由：失败回退、零增量比较、顺序重排都得按段算；
   一个合并键做不到。上游 `replaySections` 本来就是按名字合并、同名就地替换、`null` 删除。
   模板/技能的 `prompts` 段永远排最后（上游把 agent instructions 放最后是同一条规矩）；
   扩展也用 `prompts` 这个 key 时，内核那段就地覆盖它（内核是权威）。
3. **内存 `Extension.shown` 删除**：失败轮「保留 shown、零增量」= 宿主从**已提交**的 `pi.system`
   重放（`SectionRequest.shown`；探针不给就从自己的审计库读）。扩展与宿主都不持上一轮文本，
   所以 `kill -9` 重开之后的段文本与崩溃前一致（判据
   `crates/Nous/Server/tests/c5_sections_restart.rs`）。
4. **分家**（本票只写清，不动存储位置）：
   - **会话内**——hook 决策、`pi.ext` state、`pi.tool-result`、段文本 → 会话 commit 线，
     随 rewind / fork；
   - **全局生命周期**——装 / 卸 / 禁用 / 熔断的 `pi.extension` 审计、崩溃计数、进程内注册表 →
     自己的存储 / 进程内，**不属于会话回放域**。`pi.ext` rewind 不重放它们。
   理由：上游 registry「process-local, not persisted」；把装/卸历史搬进会话文档，等于让
   fork/rewind 重新定义「这个扩展装过没有」——那是两件不同的事实。
5. **渲染侧兑现 C0 的 key 规矩**：key 不合 `^[a-z][a-z0-9_-]*$` 或用了保留字 `instructions`
   的段**不渲染**（并落 `invalid-key` 诊断，不静默吞）；`tag` 非空 = 包 `<tag>\n…\n</tag>`，
   空 = 不加标签；**空文本段不出现**（Rust 的 `Section::render` 返回 `String`，整不出上游的
   `undefined`，「空串」就是它的等价物）。清单里的 `tag` 是标签名（字符串）；应答里的 `tag`
   仍然不算数（EX-16）。标签名不合规时按「不加标签」处理，不把清单字符串原样拼进提示词。
6. **`PromptInput` 的 `agent` / `env`**：段帧顶层带 `agent: {tools}`（本次请求解析出的工具表，
   来自组装根的 `tool_names`）与 `env: {cwd}`（准备期环境投影）。`ExecutionEnv` 是 trait 对象、
   过不了进程边界，所以今天只投影 cwd；段渲染真正需要的是「准备期环境是什么」。
7. **帧形状**：`shown` / `agent` / `env` 走帧**顶层**（与 C2 的 `state` / `snapshot` / `memo` 同层），
   `input` 仍是 EX-08 的三样（`conversationId` / `cwd` / `extensions`）—— 少改一条判据。
   **判据改动**：EX-12 把 `shown` 移出禁入列表（进程外模型下它就是 `PromptInput.shown`），
   `read` / `model` 仍禁；EX-08 的键集不变。

**反悔点**：

- 段数涨到几十个、或 `pi.system` 每轮都在重排（`writes` 返回两条）→ 该把段表换成 conversation
  作用域的一份文档 + revision，而不是继续 append entry；动 `system::plan_patches` 一处。
- `ExecutionEnv` 真需要过进程边界（段要读远端 / 容器描述）→ 给 `env` 加可序列化投影字段，
  别把 trait 塞进帧。
- `tests/system_sections.rs` 的扫描口径是「生产段（`#[cfg(test)]` 之前）+ 去掉 `tests/` 与 dev 层
  `ExtendProbe`」。新增 dev 层 crate 时要一起加进排除名单；它红的时候先看是不是又有人造记录。
## 2026-12-15 · C4（#147）：其余七种 hook 落在 `tasks::generation_hooks` + `pi.generation` 的 `afterTools` / `yield`

**背景**：上游 §7.2 还剩七种 generation hook（`beforeRequest` / `beforeProviderRequest` /
`afterResponse` / `onYield` / `afterTools` / `afterRun` / `beforeCompact`）。§8.3 把
`afterTools` / `yield` 两个相位算在 `pi.generation` version 3 里，`finish` / `drain` 承载
`afterRun`。C3 已经落过 `beforeTool` / `afterTool` 与 gate。

**决定**：

1. **语义在 `pi-durable`、传输在 `library-extend`（沿用 C3）**。`tasks::generation_hooks` 只放
   纯类型（`HookTask` / `YieldAnswer` / `CompactDecision` / `HookReport`）、七个组合函数
   （`HookAsk` 上的方法）与宿主接缝 `GenerationHook` / `GenerationHookRegistry`。进程外扩
   展怎么把帧送到这里仍未接（与 C3 同一条偏离）；判据用 `StaticGenerationHooks` 注入。
2. **组合语义逐条照抄 spec §7.2 的表**：`beforeRequest` / `beforeProviderRequest` 是替换链
   （上一条的替换喂给下一条，只对那一次请求生效）；`afterResponse` 全观察者（延后响应不是终
   态，不观察）；`onYield` 第一个结果获胜；`afterTools` / `afterRun` 全跑、任务按扩展序拼接；
   `beforeCompact` 第一个决策获胜。普通 throw 经 `onReport` 记到 hook 所属扩展后继续，abort
   错误传播。熔断的 hook 跳过（七种都是 observer，没有 gate 语义 → fail-open）。
3. **`HookApi` 有 `doc` / `entry` / `entries`，没有 `context()`**：run 中途活跃转录会变（压缩
   摘要 / handoff 的 reset 落地），hook 问「这轮干了什么」读**按 entry id 界**的历史区间 ——
   entry 不可变、压缩不删 entry，所以同一区间在压缩前后 / 重跑中一样。`doc(kind)` 是
   `DocumentReader` 那一半（`26-plan-mode` 把状态放在自己的会话文档里）。
4. **`beforeProviderRequest` 的接缝在 `GenerationBackend`**：pi-durable 不依赖 provider 半，
   所以 `build_provider_request(model, messages)`（默认 `{model, messages}`）+ `stream_body(model, body, prefill)`
   （默认从 body 取 messages 后走 `stream`）。真适配器覆盖这两个方法即为「pi-ai 建好 body 之后」。
5. **续跑用同一条 generation 任务，不新起 successor 任务**（偏离上游 §8.3「creates a successor
   generation」）：checkpoint 加 `stretch`（续跑段数），`onYield` 的 `{continue}` 追加一条
   `pi.user` entry、`run.turns` 归 0（每段一整份 `maxTurns` 预算）、回到 `prepare`；输入
   （submission）保持打开，直到最后一段答完。**反悔点**：需要「旧 generation 完成、`pi.live.run`
   交给新任务」这种归属（比如宿主按任务 id 展示进度 / 旧任务要独立 abort）时，改成真 successor。
6. **`onYield` 续跑段的答案 entry 由提交点铸 id**：第一段沿用调用方铸的 `input.entry_id`
   （A3 判据钉住），续跑段用 `TaskRuntime::mint_id()`（D1 #150 引入）**先铸答案、再铸续跑
   `pi.user` entry**，两者在同一次提交里落库 —— 上下文的顺序按 entry id，续跑 entry 必须在
   答案之后，否则下一次 `prepare` 看到最后一条是 assistant（`nothing_to_answer`）。见
   `docs/pitfalls.md` 2026-12-15。
7. **`hookTask` 与 fallback 面一起**：`GenerationHookRegistry` 同时给「这条会话问哪些 hook」与
   「已安装的扩展任务定义」。校验 = 已安装 + 非内置（`pi.*`）+ `initial()` 成功且返回的
   checkpoint 相位存在；坏请求经 `onReport` 记到 hook 所属扩展后跳过，run 照常结束。`TaskSpec`
   因此多了一个可选的 `initial`（`with_initial`），built-in `pi.*` 任务不提供。
8. **一次提交建子任务 + 记下它们 + `waiting`**：`TaskHost::runtime_spawn_then` 在锁内先铸
   entry id 与子任务 id，再把「下一状态 / 额外写」交给闭包算 —— 于是 `run.afterRun.tasks`、
   `run.yield`、`waiting.on` 都能与子任务同批落库。崩溃只会落在「建了」或「没建」两侧：
   `finish` 崩溃重进会**再问一次 hook**（什么都没建）；建了之后只会续 `drain` 的等待。
9. **`drain` / `yield` / `finish` 到重启上限时按已答收尾**：删 `run`、不记 `runFailure`、
   `completed` + 答案（inputs `done`），与 spec §8.3 一致；`afterTools` 到限仍按 `tools` 那一
   支结算 `restart_limit`。

**与 D1 #150（Inbox）的合并**：final 边界不再自己写终态，而是走 D1 的 `apply_final_boundary`
（答案 entry + 结算 `run.inputs` + 放排队项 + 有选中 user 时同提交起后继 generation）；postTools
边界（write / steer / followUp 选择）放在 `end_round` 里、**afterTools 任务之后**（spec §8.3：
afterTools「ends the round as the tools phase ends it」）；terminate 轮选中 `afterRun` 时先进
`finish`（`run.inputs = []`、输入先结算），否则直接放边界（`RunSummary.last` 仍写进 outcome）。
`onYield` 的续跑判据用 D1 的 `inbox::plan_boundary(Final)`：边界会选中任何项（user / write /
reset）就不续跑。D1 决策里「不做 afterRun 任务」与「successor 分支换成 C4」这两条由本条接管。

**边界 / 未接**：

- **`beforeCompact` 只留接缝**（`GenerationHook::before_compact` + `HookAsk::before_compact`）。
  D2 #151 落地后，压缩相位在「范围选定、摘要之前」调一次 `ask.before_compact(&hooks, &compaction)`，
  `Decline` 就跳过、`Summary(text)` 就用它当摘要即可（判据 `c4_before_compact_first_decision_wins`）。
- **`admit(tx, draft)` 从任务里够不到**（票据第 6 条）：D1 #150 落了
  `harness::submissions::admit` / `admit_with`（**Session 级**），但 `TaskRuntime` 手里没有
  `Session`，所以 `afterRun` / `afterTools` 任务能自己 `commit_with` 追加 entry（判据里就是这么做
  的），却不能在终态 commit 里准入 write / follow-up / steer。接头接法：给 `TaskHost` /
  `TaskRuntime` 加一个 `admit(draft, extra)` 投影（内部拿 `Session` 的锁），任务侧即可把
  「失败起 fix run」「用 steer 改向」写成上游那样。
- `pi.live.run.yield` 是 §8.2 的加法字段（`RunYield { answer, tasks }`），没有 SSE 投影变化。

## 2026-12-17 · B4（#141）：工具管道四层 —— `callers` / `modelTools` / `deferred` / 嵌套 `executeTool`

**拍板**：§7.3 的四层是**解析**（纯函数）+ **任务**（`pi.tool` 的嵌套路径）两件事，中间不夹第三套状态。

1. **`agent` 解析是纯函数**（`harness::agent::resolve_declarations` / `resolve`）：输入是
   `pi.agent` 的 `tools` / `modelTools` + 已启用声明（带 `callers` / `deferred`），输出四张表
   `enabled` / `tools`（给模型）/ `callable`（嵌套解析面）/ `deferred`（模型可调但没装载）。
   `modelTools` **只收窄 `tools`**，绝不进 `callable`；谁都不能加宽 `tools`（点到一个没启用的名字
   无声消失）；`deferred` 只是「不给模型」，其它工具随时可调，`modelTools` 的数组或 `add` 点名
   即装载。`AgentState` 从 `pi.agent` 文档读（`session::commands::agent_state`，只读、不建文档）。
2. **声明面与实现面分开**：`ToolSet`（`crates/Nous/Sessions/src/tool_set.rs`）把
   `Arc<dyn AgentTool>` 与 `ToolDecl` 配对，`generation_backend` 读 `resolve()`（#158 把 `turn.rs`
   切成 `pi.generation` 薄壳后，给模型的 schema 与工具执行都在后端适配器里）；模型可见的声明只经 `to_tool_declaration`
   （pi-ai `Tool` 的字段），`callers` / `deferred` 是应用元数据，结构性不进转录。生产 5 个内置
   工具没有声明来源（全部缺省 = 两者都行）；扩展清单给 `callers` / `deferred` 是后续票的事。
3. **`callers` 的缺省与空数组不同**：不写 = 两者都行（`Callers::both`），写 `[]` = 谁都不能调。
   内部用 `Option<Vec<Caller>>` 表达，别改成 `Vec`（否则缺省会变成「谁都不能调」）。
4. **嵌套调用 = 一次普通 `pi.tool` 任务 + 三个同批写**：子任务（owner = 调用方）、
   `NestedCallDoc` 成员（`pi.tool.nested-call`，task 作用域，key = 嵌套 key）、
   `pi.live.nestedTools` 槽。三样缺一不可：只建任务不写槽，「有调用在跑」没人看得见、
   `checkpoint_when` 也永远为假。重放（同一趟 / replay-safe 重跑 / 唤醒后）先找成员文档，
   同工具同参数就复用任务，不同就 `Err`（spec：throws），**不重跑子调用**。
5. **`wait: true` 在本库不是「阻塞 await」**：调度器串行，handler 里不能重入调度循环，所以
   `NestedCalls::execute_tool` 只建任务/返回句柄；要等就 park 在 B3 的
   `{kind:"wait", on:[taskId], policy}` 上，醒来带同一个 key 再 `result(key)`。`result()` 在子任务
   还活着时返回 `None`（上游是 await）—— 这是**结构性偏离**，换来的是一条不会死锁的串行调度线。
   缺省 key 是「这次 invocation 里的位置」（`1`,`2`,…）；唤醒后位置不稳定，必须显式 key；显式 key
   的规则逐字对齐上游 `/^[1-9][0-9]*$/`（`0` / `007` 是合法 key）。
6. **嵌套结果的落点**：回执恒为 `{kind:"nested"}`（不追加 entry，模型只看见调用方自己写的那条）；
   终态提交把 `NestedToolExecutionResult`（无 `output`、无 `control`）写进调用方成员文档的
   `result`，槽同批 `done` + `summary`。调用方结算时把名下（含更深）的嵌套槽**传递删掉**，并在
   **同一批**给它还活着的嵌套调用打 abort 标记（spec §7.3「结算前先 abort 自己名下的活调用」）；
   自有工作没排干时走 `completing` hold（spec §5.5 rule 4），成员文档因此还在，子调用的 aborted
   结果仍能落进去，直到调用方终态才随任务域文档退役。
7. **子任务 faulted / 孤儿时给合成错误**（`fallbackResult`）：`result()` 在成员文档没有 `result`
   且子任务已终态时合一个 `isError` 结果（诊断码就是 outcome 的 `faulted` / `orphaned`），不让
   调用方永远等一份不会落库的结果。没有它，调度器的「终态提交没跑成」会变成调用方的死等。
8. **`pi.live` 槽的状态转换**：`nestedTools` 槽在 intent 提交里进 `running`（并换成实参）、park 时
   换 `sleeping` / `waiting`、唤醒回 `running`、终态 `done` + `summary`。这条补上 D4 #153 留给
   「工具 park 接线」的写入点（`ToolStatus::{Sleeping,Waiting}` 此前只有值、没有写入者）。
9. **`unoffered` 走同一条门**：模型点到一个请求里没提供的名字（`modelTools` 收窄或
   `callers:["tools"]`），`generation_backend` 不跑工具：入场那次提交给槽带 `unoffered`，执行口
   再标 `done` 并回 `tool_unavailable` 错误结果。工具之间的调用不走这条门（它们解析在
   `callable`）。

**边界 / 未做**：

- 不做 codemode、不做 `tool_search` 本体（合法不采纳项）；`deferred` 只立声明语义，装载动作
  （`control.addTools` 写回 `modelTools`）等 §8.5 的真装配。
- 生产 `ToolBackend` 适配器（把 `nous-extend::call_tool_resumed` 包成 `ToolBackend`、并按清单
  解析每个工具的 `replay`）仍待 A2 的调度器薄壳接线（服务端还没有 `Scheduler` 实例），B4 的判据
  用假 backend 钉语义。
- `usage` 只**带在结果上**（`ToolExecutionResult.usage` → `NestedToolExecutionResult.usage` →
  `summary.usage`），没有写 `pi.usage`：D3 #152 正在并行落，合并时在同一个结算口接上（先按现有
  记账口写，别在这里自建第二个账）。
- 嵌套调用的 `arguments` 结构比较走 `serde_json::Value` 的相等（对象键序无关），不另写 jsonEqual。

**反悔点**：若将来并行调度落地（多个 tool invocation 真并发），把 `result()` 的「返回 None」改成
真正的等待（或 `execute_tool` 的 `wait:true` 直接在调度器里等），并让结算前的 abort + 等待
（wait children settle）落在 `settle` 之外的一次驱动里；那时 §7.3 的「调用方永远不早于自己的嵌套
调用终态」可以用真等待表达，不必再靠 `completing` hold。若 `pi.agent` 的 `modelTools` 需要
`control.addTools` 的写入口，加在 `tasks::generation` 的 `tools` 相位，不要加在 `turn.rs`。

## 2026-12-17 · 接线 #158：`turn.rs` 切成 `pi.generation` 薄壳；`TaskRuntime::admit`；mint 跨句柄同步

**背景**：A3/A4/D1/C4 的能力都已经落在 `pi-durable`，但生产 `HarnessTurnDriver::run` 仍是手写循环
（SSE 投影、actor 盖章、工具环、自建 `pi.live.generation`），且 `TaskRuntime` 拿不到 `Session`，
hook 任务放不了输入。本票把这两条接缝收口（只做 #158 的 (a)(b)）。

**决定**：

1. **`turn.rs` 只做「建输入 → 驱动 → 映射」**：`run` 构造 `GenerationInput`，调
   `generation::run_generation`，从已提交转录里取答案 entry，映射回 `TurnOutcome`，并用
   `project::entry_events` 补发终态 entry 的帧。手写循环、`seed_live`、工具环与
   `ToolSlotPublisher` 全部删掉/搬走；partial 与工具帧仍由 `CommitObserver → project` 出。
2. **actor 进 `GenerationInput`**：`answer_entry`、工具轮的 assistant / tool-result、
   `onYield` 续跑的 `pi.user`、handoff 的 `pi.reset` 都盖上组装根的 actor；旧任务缺这个键时
   不盖章（`Option`），不伪造。
3. **起轮的两件事落 `prepare`**：`generation.startedAt`（接管屏障读它）与续写基线（半截正文
   归一成一条文本块，partial 从它起算）。`resume.rs` 保留为薄壳：扫描 → 解析模型 →
   `resume_orphan`；半截文本 / 原 submission / attempt+1 / settle 用原 id 的语义不变。
4. **答案 entry id 改由边界提交 mint**：起轮先铸 generation 任务 id，工具轮还会先铸 assistant /
   tool-result。`turn.rs` 传 `entry_id: 0`（`AnswerEntry::of` 把 0 当 Mint），答案 id 在
   final boundary 与 answer entry 同批铸出；调用方按 `entry_id + 2` 推出的候选不再安全。
5. **`TaskRuntime::admit(draft, extra)`**：`TaskHost::runtime_admit` 在任务自己的存储锁里复用
   `submissions::admit_locked`，准入写与 `extra` 同一批提交（被拒全不落）；任务记录不变。
   hook 任务因此在 `afterRun` / `afterTools` 相位里能放 write / steer / follow-up。
6. **`Storage::mint_id` 先对齐库里的 `next_id`**：同一份库可能被第二个 `Storage` 句柄写过
   （判据里的双句柄形状），只靠打开时的内存分配器会铸出已属于 entry/task 的 id。提交时的
   `next_id` 仍取两边较大者。

**边界 / 未做**：不接 `pi.live` 槽位（#158 第 4 条）与 `Session::commit_with` 真并发
（第 5 条）；`GenerationBackend` 仍以 JSON 面交流。

**反悔点**：若以后必须保留调用方预铸的答案 id，需要给任务 id 单独的命名空间（或先预留答案 id），
不能再从同一个 `next_id` 序列里铸；若 hook 任务需要「终态 + 准入」严格同一次提交，给
`TaskRuntime::admit` 补一个带 `NextState` 的变体（现在准入与任务结束是两次提交）。

## 2026-12-17 · 接线 #158 收尾：`resume.rs` 只留一跳；`admit` 加「同批 / 拒绝全不落」判据；check-desk 对到现行 `wire.md`

**背景**：`turn.rs` 已切成薄壳（同日上一条），剩下的两件事要各自钉住：接管语义不许有两份实现；
`TaskRuntime::admit` 的「同一批提交」要有可查的判据，而不是只看「输入最终出现了」。

**决定**：

1. **`resume.rs` 不重复实现接管语义**：`prepare` 拥有 `generation.startedAt` 与续写基线，
   `run_generation` 用 `input.submission` 结算，半截文本经 `GenerationInput.prefill` 交给 provider。
   本文件只剩「扫描结果 → 解析模型 → `resume_orphan`」这一跳；模块文档不再声称自己是基线 / 预填的
   另一半（那句 `merge_prefill` 已随薄壳一起消失）。判据仍是 `turn_resume_orphans.rs` 的三条不同源
   断言：entries（一条 `pi.user`、正文是半截 + 续写）、submissions（原 id 变 `done`、`answer` 指向
   答案 entry）、SSE（`message_update` / `message_end`）。
2. **`admit(draft, extra)` 两条新判据**（`generation_hooks.rs`）：
   `wiring_runtime_admit_puts_extra_in_the_same_commit_as_the_admitted_input` 用提交观察者按 `seq`
   断言「extra entry + 准入的 submission + `pi.inbox` 里那条排队项」同一批；
   `wiring_runtime_admit_rejection_writes_neither_the_input_nor_the_extra` 断言 Busy 时一条不落，
   并且任务真的跑过、真的 `faulted`（负向哨兵：不建任务也能让「没有写」变绿）。
   忙时 `followUp` 的 `pi.user` 要到 drain 边界才落地，所以「同批」不拿它当证据 —— 那是边界的事，
   由 `wiring_after_run_task_admits_a_follow_up_that_the_drain_boundary_starts` 钉。
3. **`scripts/check-desk.sh` 对齐 `wire.md`**（`Presets` 模块名 / 扁平 preset body / `presets` 键 /
   `Ultimate-Template` 段）：它在基线上就是红的（不在 `verify.sh` 里，烂了三周没人发现，记进
   `docs/pitfalls.md`）。改完跑了负向哨兵：把一条期望值改成 599 必须变红。

**边界**：本票仍不做 (c) `pi.live` 槽位与 (d) `Session::commit_with` 真并发。

**反悔点**：`resume.rs` 若将来扫描也搬进 sessions（模型进会话配置），就能整个删掉，`main` 直接调
`nous_sessions::commands::resume_orphan`；`check-desk.sh` 若再被新载荷甩开，说明它该挂进 `verify.sh`
（或者干脆删掉 —— 一个没人跑的判据脚本就是假绿）。
## 2026-12-17 · D6（#155）：group commit **暂缓**（benchmark 先行的结论）

**决定**：不实现上游 `docs/group-commit.md`（design revision 2）的提交合批。本票以「暂缓 + 数据」
收口；`Storage` 侧只留一个基准用的往返注入开关（`Storage::set_commit_latency`，默认 `None`，
语义零变化）。数字与跑法在 `docs/bench-commit.md` 的「`#155` D6：group commit 的前置基线」。

**理由**（四条，都能复现）：

1. **上游那个 4 ms 往返在我们这儿没有对应物。** 上游的基线是 `MemoryStorage` + 每次调用注入一次
   往返（远地存储的形状）。我们的存储是本地一份 SQLite 文件：`Storage::commit` 实测中位数
   **0.082 ms**（32 条会话并发下同一条写线，9 次提交/run）。多后端（memory / jsonl / IndexedDB /
   Cloudflare）在 `docs/spec-from-pi-durable.md` §3 已明确**不采纳**，复评点写的是「出现第二宿主
   形态时再评」—— 合批要解决的那个延迟，今天没有出处。
2. **注入 4 ms 时我们确实撞线（写线占用 90-93%、20-25 runs/s，上游改前 26.8）**，说明模型成立；
   但那是**假想后端**的数字，不是本库的数字。注入 0 ms 时写线只占 9-27%，瓶颈在别处（32 条会话
   挤 8 个 worker 的 CPU：JSON 投影、转录扫描、文档 diff）—— 合批买不到那 70-90%。
3. **按线上真实节拍，写线只占 1.1-1.5%。** 32 条会话全部在生成、每个 run 等 2 秒模型：到站
   15.5 runs/s ≈ 140 次提交/秒，而这条线一秒能做约 12,000 次（`1 / 0.082 ms`）。合批能省掉的
   等待量在噪声里；`run` 的墙钟由模型决定，不由提交决定。
4. **代价是整套发布/栅栏语义。** 上游要 `Storage.commit(batches, receive)`（前缀落库 + 逐批回执）、
   未发布写集（每 key 最新写者）、gate、按线序的结局栅栏、`MAX_OUTSTANDING`、逐 part 的
   结局矩阵（§3.4）与发布线序（§5.3）。我们是「没有 `Tx` 回调」的 Rust 面，但这套东西照样要落在
   `Session::commit` / `publish` / `ObserverRegistry` 上 —— 用语义面换一个还没出现的性能需求，不值。

**顺带记下本票量出来的两条事实**（不属于决定，但影响将来重跑）：

- 一次带工具的回答 = **9 次提交**（上游 12），`snapshot()` 另有 4-5 次写线读（本基准不注入读的往返）。
  合批之后上游的收益模型（26.8 → ~250）在我们的形状下大致成立，只是前提不成立。
- `submit_message` 的 `assistant_entry_id = entry_id + 2` / `live_id = entry_id + 3` 是**算术保留**，
  不落库：两条会话在任一 turn 的第一次提交之前先后受理，第二条会拿走第一条的保留位
  （实测 `IdAlreadyBelongs { table: Submission }`）。判据与复现在 `docs/pitfalls.md` 2026-12-17 ——
  这是**既有缺陷**，与 group commit 无关，另开票修（不在这张纯性能票里动）。

**反悔点**：出现下面任一条就回来做，按上游 §3.1 / §4 / §5 逐条落，并用本票的 bench 前后对比
（`crates/Nous/Sessions/tests/group_commit_bench.rs` 四档，跑法见 `docs/bench-commit.md`）：

- **存储搬到另一个进程 / 另一台机器**（第二宿主形态、远地 store、网络文件系统上的库）：一次往返
  进入 1 ms 以上量级，写线立刻变 80-93% 占用 —— 那时合批的收益就是 4 ms 那档从 23 爬到 ~250 runs/s。
- **线上出现写线排队**：判据不是「感觉慢」，而是 `Storage::commit` 的中位数或写线占用被测量出来
  接近饱和（本票的 `line_busy` 口径：`提交次数 × 单次中位数 / 墙钟`，生产节拍下超过 ~50%）。
  出现这种负载的第一个信号是 run 的 p95 被提交排队拖长，而不是模型慢。
- **一次 run 的提交次数涨到几十**（例如每个 token 一次提交、或工具输出按 16 ms 合帧真落库）：
  那时 `9 次/run` 这个前提不成立，重算这张表。

## 2026-12-18 · D2（#151）：Compaction —— 三相位任务、两个归属、摘要走 `admit`

**决定**：

1. **压缩是 `pi.compaction` 三相位任务**（`select` / `summarize` / `retry` + abort handler），
   纯函数半在 `harness::compaction`（四层取值、`selectCut`、token 估算、摘要序列化与提示），
   任务半在 `tasks::compaction`。**不新建 crate**：它属于 `Pi/Durable` 的既有任务面。
   选摘要范围、算 token 都照上游 `packages/durable/src/harness/compaction.ts` 与
   `packages/ai/src/utils/estimate.ts`（`CHARS_PER_TOKEN = 3.5`；已测量的 assistant 用
   `Usage::context_tokens()`，**不动 `pi-ai` 的计数器本身**）。
2. **两个归属，同一任务**：`owner` 有值 = 阻塞（生成在等它），摘要**直接 append**；没有
   owner = 会话自有（`compact()` 手动 / 阈值后台），摘要走 **D1 的 `admit`**（`SubmissionDraft::Write`
   with `requestId = compaction:<taskId>`）。于是「空闲立即放置 / 忙则下一回合边界 / 切点早于
   活动范围起点结算 `stale`」**一条都不用重写** —— D1 的 `admit` 与 `plan_boundary` 已经是这套语义，
   多个摘要同时在飞时由 `plan_boundary` 的 `is_stale`（target < 已放置的 head）判，**切得最远的那条
   生效**（spec §8.7）。`requestId` 让崩溃重进的第二次准入幂等（上游同一条）。
3. **阻塞压缩与 `waiting` 一次提交**：`spawn_blocking()` 用 C4 的 `TaskRuntime::spawn_children`
   把「建子任务 + `waiting.on` + `pi.live.compactions` + checkpoint 里的 `compacted`」
   写在同一批里。否则崩溃会落在「建了任务、生成还没等它」之间，重进 `prepare` 会再建一条、
   两条都直接 append 摘要。
4. **摘要的准入走 C4 决策里点名的接法**：`harness::submissions::admit` 是 Session 级，
   任务侧拿到的是 `TaskRuntime`。D2 动手时还没有任务侧投影，本票先加了一个会话级
   `TaskRuntime::admit(conversation, draft)`；合并集成线时 **#158 落了更好的那版**
   `admit(draft, extra)`（准入写与任务自己的一批 `extra` 同一次提交、且过 run 的 abort 门），
   于是删掉本票那份、压缩改用 #158 的（`place` 的「删状态 / 清失败 / 记账」与准入同批）。
5. **四层取值逐字照抄**上游 `compactionPolicy`：会话 `modelOverrides[key]` → 全局
   `modelOverrides[key]` → 会话字段 → 全局；同层会话胜全局；例外是会话自己的 `enabled: false`
   也胜过全局 model override。`configure()` 对非整数 / 负数 token 抛 400（上游 `RangeError` 的
   对应物，**整份 patch 不落**）。子会话与 fork 继承（fork 拷 `pi.agent.compaction`）。
6. **`beforeCompact` 接线**：`select` 相位在范围选定、摘要之前先问 C4 的
   `HookAsk::before_compact`（第一个决策获胜，普通 throw 记诊断后继续、abort 传播），
   没有 hook 表时退回 `GenerationBackend::before_compact` 这条接缝（判据的假 backend 用它）。
   扩展进程侧协议仍归 C4。
7. **溢出永远不直接重试**：provider 报上下文过长 → 压缩一次 → 重试一次；第二次仍溢出即
   `model_error`。阻塞压缩失败 → 生成**不发请求**、输入结算 `unanswered` + `model_error` +
   detail `Compaction failed: <error>`（`Compaction was aborted` 是它的 aborted 变体）；
   没东西可压 / 被 `decline` → 请求照常发。
8. **错误别一律报成 `Closed`**：`commit_from_host` / `host_commit` 以前把任何
   `TaskHostError::Command(_)` 映射成 `CommitError::Closed`，于是任何提交被拒在任务里都显示
   「session is closed」。现在只有真 `SessionError::Closed` 是 `Closed`，其余带原消息
   （`TaskError::Shape`）。改这一条的直接收益：本票排查一个 id 冲突时不用猜。

**偏离 / 未做（老实记）**：

- **溢出错误的那条 assistant entry 不落库**：上游在开压缩前 `appendAssistant(tx, …, message)`。
  本库 `prepare` 要求上下文以 `user` / `toolResult` 结尾，把一条空的 error assistant 留在
  活动范围里会让重试直接 `nothing_to_answer`；所以这里不落（`pi.live.runFailure` 照旧记）。
  等「上下文尾部约束」换个位置时再对齐。
- **阈值估算没把「本次请求计划的 `pi.system` 段」算进去**（上游 `estimateContext(view, planned)`）。
  段渲染在 C5 的宿主层，`prepare` 这里拿不到 `planned`；差值是每轮段文本的估算量。判据里窗口
  都留了余量，不会因此抖动。
- **摘要花费的记账口是临时的**：写 `pi.usage.models["provider/modelId"]`（与上游
  `recordUsage` 同形），但 `pi.usage` 文档不在时**跳过**（没有 id 可建）。D3 #152 落地后按它的
  写入口对齐，这一段就该只剩「调一个函数」。
- `pi.compaction` 手动压缩**没有 `/v1/*` 端点**：端点归插件模块（`docs/magento2-migration.md`），
  本票只落库面 `tasks::compaction::compact(instructions?)`。
- **会话自有摘要的「准入 + 终态」仍分两次提交**：`rt.admit(draft, extra)` 一次（含删状态 / 清失败
  / 记账），`rt.finish(outcome)` 再一次。崩溃落在中间时靠 `requestId = compaction:<taskId>` 的
  准入幂等 + 重跑 `select`/`summarize` 收敛，不会重复落 entry。等 #158 决策里那条
  「`admit` 带 `NextState` 的变体」落地后合成一次（阻塞压缩已经是同一次：`spawn_blocking`）。

**反悔点**：

- 出现**多个写者**能在忙会话里 append（现在是单写者 + `admit` 准入）→ 摘要的放置改为上游那种
  强制准入（本库已经是准入，无需改）。
- `estimateContext` 的偏差让阈值压缩在真实会话里频繁误触发 / 不触发 → 把 `planned` 段算进去，
  或改成「上次请求的实测 usage 直接当估算」。
- D3 #152 决定 `pi.usage` 的文档 id / 形状与本票不同 → 只改 `tasks::compaction::record_usage`
  一处，别在两处记账。

## 2026-12-18 `#156` Agent 客户端契约：帧信封 / 完整快照 / 能力块 / `whenBusy` 别名

**背景**：`#132` 的 20 张票各自加 `/v1` 语义，但没人规定「重连第一帧够不够当基线」「每帧怎么挂回
提交」「慢客户端会怎样」。NousDesk 只能猜；`Lagged(_) => continue` 这种实现还能悄悄跳过一段。

**决定 1：帧信封是加法，`sessionId` + `seq` 每帧都带。**
事件体一个字段不改；信封由 `nous_wire::Frame` 手写序列化（不是 `#[serde(flatten)]`，那会给
`#[serde(other)]` 的 `Unknown` 变体添无意义字段）。`seq` 是「这一帧最后一个来源提交」，
合帧跨提交时另带 `seqFrom`（第一个）。**`seq` 跳号不是丢帧**（一次提交可以 0 帧），客户端唯一
的丢帧判据是连接被关。run 没有单独的 `runId` —— 就是 `pi.live.run.taskId`（与 generation
同一个任务），不再造第二个身份。

**决定 2：首帧快照在同一个读事务里取全量，`seq` 是切点。**
`live`（完整 `pi.live`）、`tasks`（只含活任务）、`submissions`（`!= done`，id 升序 —— **不是**队列顺序，见 #160 F1 的追改）、
`documents`（会话作用域当前值）、`signals`（等待键 + early signal）、`context`（reset/handoff/
compaction 边界）全部内嵌。不内嵌任何要靠第二个 GET 去对账的东西。终态任务不进快照：线上调度器
心跳有十几万行，按库龄增长的首帧不是一个客户端基线。

**决定 3：慢消费者关流，不发 `resync_required`。**
广播 `Lagged` 与「未发送字节撞 1MB」走同一条路：关掉这条 SSE。客户端重连拿新 `snapshot`
（替换基线，不是叠加）。少一种客户端必须解释的帧；补丁流不是可独立应用的快照
（`docs/streaming.md` §2.2）。

**决定 4：`whenBusy` 的契约升到 2，`followUp ≡ queue` 是有界别名，`steer` / `reject` 400。**
旧值 `queue` / `interrupt` 一字不变。`followUp`（上游「排在 run 之后」）与今天的 `queue` 行为
相同，收下并写进 `capabilities.agent.whenBusy.aliases`。`steer` / `reject` 在 D1 的 HTTP 接入
之前**明确 400**，错误文本指向能力块 —— **不静默换成排队**，否则一句插话会变成另一种行为。
契约从 1 升到 2（`/v1/capabilities.contract` 与 `agent.contract` 两处同值）。

**决定 5：能力粒度进 `/v1/capabilities.agent`，不在模块 `enabled` 里猜。**
`signals` / `approvals` / `steer` / `followUp` / `reset` / `handoff` / `compaction`
（configure/manual/auto/triggers 分开）/ `nestedTools`（snapshot/events 分开）/
`backgroundTasks`（observe/signal/abort 分开）/ `extensions`（PROTOCOL 4、`pi.ext`、reload、
probe、registryRefresh）。未实现写 `false`。`wire.md` 里那段 JSON 与
`nous_device::agent::declaration()` 由测试逐字段比对（文档不是散文）。

**决定 6：11 条 faux 场景落成可跑的名字（`NOUS_FAUX_SCENARIO`），状态夹具与真轮次分开。**
`Provider` 场景（multi-message / slow-stream）由 faux 脚本驱动真轮次；`State` 场景在启动时把
`pi.live` / `tasks` / `submissions` / `entries` / 会话文档写成目标状态 —— 功能本体仍归
`#133–#155`，本票只保证客户端今天就有确定形状可跑。目录见 `docs/faux-scenarios.md`。

**反悔点**：

- D1 的 HTTP 接入落地时：`steer` / `reject` 变成真值，`followUp` 与 `queue` 若语义分叉
  （例如 `queue` 保留「先 abort 再排队」的旧含义）→ 再升契约，并把别名写进同一张表。
- 若客户端确实需要「补丁流重放」而不是重连（例如移动端断线续传）→ 先证明补丁流可独立应用，
  再加 `resync_required`；今天的关流语义不许改。
- 终态任务进快照的诉求出现（例如「最近失败的任务」）→ 加**有界**窗口（最近 N 条），
  不许把整表塞进首帧。

## 2026-12-18 · #157：derived blocked（三原因）/ abort → orphaned / 内置任务收尾 / `tool_unavailable` 补分支

**背景**：A1（#133）的版本闸只看「记录 vs 定义」，A2（#135）的 abort 五步法假设「定义总能接这
条任务」，B4（#141）只落了 `tool_unavailable` 的两条来路。票 #157 把上游 §5.4 / §8.3–8.5 的三
处差异补上：blocked 是**派生**的三种原因、abort 接不下时终态是 `orphaned`（不是 `aborted`）、
调度器自己写 `faulted`/`orphaned` 时必须把内置任务在 `pi.live` 上那一半一起收掉。

**决定**：

1. **blocked 仍不是状态**。`tasks.status` 的 CHECK、`TaskStatus`、`NextState` 一个都没加
   `blocked`；`Scheduler::blocked_derived` 用「当前 Registry 快照 + 记录」现算，
   `inspect()` / `task_graph()` / `wake()` 都走它。库里的检查用 SQL 断言（`status='blocked'`
   既查不到、CHECK 也拒写），reopen 后 reason 随 Registry 重算而记录一字不动。
2. **定义身份 = 发布代次，不是 pid**。`TaskRegistry::identity(kind)` 返回
   `DefinitionIdentity {kind, version, publication}`；`StaticRegistry::publish` 只给**换了对象**
   （`Arc::ptr_eq` 为假）的 kind 前进代次。失败的 `migrate` 记在这条身份上：同一身份不再重跑、
   不再报；只有新身份才重试一次。进程 / worker 的可用性与定义身份无关（崩溃 ≠ `missing_task`）。
3. **`TaskOutcome` 补 `orphaned`**：`state::OutcomeStatus` 五值 + `outcome_status(record)` 读口；
   `aborted` = 任务自己的 abort handler 真跑过，`orphaned` = 没有任务代码能跑，`reason` 就是
   blocked 原因。orphaned **永不进 `completing` hold**：`abort_task()` 在没有活 invocation、
   没有活自有工作、当前快照接不下时，**mark + 终态同一次提交**（`TaskHost::commit_orphaned`）。
   `restart` 标记不 orphan（等定义跑 abort handler），只有真请求 / 级联才换标记并 orphan。
4. **调度器自写结局的收尾在同一个事务里**（`session::tasks::settle_builtin`）：`pi.generation`
   结算 `pi.live.run.inputs`（`unanswered` + faulted / orphan reason）、删 `run`/`generation`/
   `tools`、写 `runFailure`；`pi.tool` 把槽标 `done`、清跑动输出、**不伪造 `entry`**；
   `pi.compaction` 删状态并按 §8.7 写 `compactionFailure`（fault 的 message / orphan 的 reason）。
   已答的 run（`run.afterRun` / `run.yield` 或输入已全 `done`）**不** retroactively 改成失败。
5. **`task_outdated` + 交接**：phase 边界重取 Registry；新定义接得下（同版本 / 更高版本且有
   `migrate`，`version::reservable` 纯判断、不跑迁移）就 `TaskHost::hand_over` 写回 `pending`
   并结束这次 invocation；接不下就继续用旧定义、**每个解析到的定义身份报一次** `task_outdated`。
6. **报告是旁路**（`tasks::report`）：`ReportSink`（默认 `NoReports`），两种 kind 的线格式与上游
   `ReportInfo` 同形，`extension` 取 `TaskRegistry::extension_of`（内置 `pi.*` 没有）。
7. **`tool_unavailable` 四条补分支**：`unoffered: true` 的调用在 `call` 直接就 `tool_unavailable`
   ——即使当前表里有同名实现也不解析、不执行；`parked` 醒来解析不到实现 → `tool_unavailable`
   **且不跑 `cancel`**、任务 `failed`；`execute` 恢复时「当前策略」按解析面算，解析不到 = 不可知
   = 按 unsafe → `interrupted`（**不**改写成 `tool_unavailable`）；`tool_unavailable` 与
   `invalid` / `blocked` 三个诊断码不合并。
8. **任务图投影在引擎侧**（`tasks::graph`，spec §9.4）：纯函数（活记录 + 会话 owner 边 + 派生
   blocked 进，值出），`Scheduler::task_graph()` 提供读口。Desk 只消费它，不另推 Registry。

**偏离 / 未做（老实记）**：

- **committed partial 的转换没有对象**：上游「fault / orphan 把已提交 partial 转成 aborted
  assistant entry」；本库 A3 至今**不落 partial**（`partial_interval_ms` 只是注入面）。收尾函数
  里留了位置（`settle_builtin` 的 generation 分支），等真正提交 partial 的票接上。
- **工具缺失结果的上下文合成**（spec §2.1）不在本票：槽标 `done` 没有 `entry`，合成归生成侧
  的上下文派生（#158 之后的薄壳）。
- **没有生产 `Scheduler` 实例**：`migration_failed` / `task_outdated` 的宿主接线（打到遥测）仍
  等 A2 帷幕那条接线票；本票只落 `ReportSink` 接缝与 fake sink 判据。

**反悔点**：

- 如果将来 Registry 的发布代次需要跨进程稳定（多进程共用一个 registry），`DefinitionIdentity`
  要换成持久化清单的 sha，而不是进程内计数器 —— 只改 `identity()` 一处。
- 如果出现并行调度（多个 invocation 真并发），`abort_task` 的「没有活 invocation」判断要改成
  查在飞表，而不是「记录不是 `running`」；那一条写在 `abort_task` 的注释里。

## 2026-12-19 · D3（#152）：`pi.usage` 迁文档域，DataManager 只剩投影

**背景**：spec §8.6 —— 用量是**会话文档**，随会话走、随 fork / rewind；§8.4 嵌套调用的结果提交
也记 `usage`；§8.7 摘要的花费计入 `pi.usage`。此前用量在 `crates/Data/DataManager/src/cost.rs`，
是管理库的独立账：fork 之后子会话继承多少无法表达，rewind 不回溯。

**决定**：

1. **真相在文档域，每会话一份 `pi.usage`**，值形状 `{models: {"provider/modelId": Usage},
   tools: {toolName: Usage}}`（字段名照上游 camelCase，`Usage` 原样 JSON 逐计数器累加，不引
   强类型 —— 见 `crates/Pi/Durable/src/usage_ledger.rs` 头）。`models` 收 assistant 消息与压缩
   摘要（后者没有 entry）的 `usage`；`tools` 收工具结果（含嵌套调用）自报的 `usage`，按工具名
   归桶（工具的花费没有模型身份）。
2. **记账点 = 提交点**：`TaskRuntime::record_usage` 在同一把存储锁里找到（或铸出）这份文档、
   累加、产出写，调用方把写并进**产生它的那次 commit**（模型请求的 assistant entry、工具结果的
   `pi.tool-result`、摘要的分类提交）。不允许事后补账：读侧靠「相邻两份 base 的差」摊明细，
   补账会让一笔花费落在错误的提交时间上。
3. **每次变更写整份 base**（§8.6 `checkpoint: () => true`）：读侧只要相邻 base 相减就能归桶，
   不必另建明细表（票面约束：不建表、不改 durable schema）。
4. **与上游的一处刻意偏离**：`history` 用 `rewindable`（上游 §8.6 写的是 `latest`）。理由：
   「用量随文档回到该点」这条判据要能用 as-of 读验证，`latest` 会把旧 revision 丢掉；代价是修订链
   变长（每笔花费一条 base），由 DataManager 侧只读摊平，不影响写路径。反悔点：修订链被实测成
   写入瓶颈（每天上万笔）时改回 `latest` + 一张派生汇总表，判据改成「派生表随文档一起回滚」。
5. **`fork: initial`**：fork 出来的子会话**从零起算**（§8.6「A fork starts at zero」），父会话
   已有的花费不复制进子；父后续的花费也进不了子（各写各的文档）。子会话首次记账时才铸第一份文档。
6. **迁移只向前**：本票落地前 DataManager 从 entry 现算的历史账目**保留只读、不回填**
   （`entries.record` 一行没动，历史仍能按旧口径读出）；本票之后的新花费只进文档，`/v1/stats/*`
   的用量与账单**只从文档读**。于是旧会话在本票之后读数从 0 起 —— 这是明说的代价，见 `wire.md`
   的 `/v1/stats/cost` 段。反悔点：需要一致的历史曲线时，写一个一次性的回填器把 entry 的 usage
   摊成 `pi.usage` 的 base（本事票据不做的理由：回填会把「当时的价格」与「回填时刻」混在一起，
   且票面要求「不强行回填」）。
7. **端点形状不变、只是换数据源**：`/v1/stats/{usage,cost,conversations}` 的 JSON 字段一个不改
   （`cost.totals.entries` 仍叫 `entries`，值是模型请求数；会话树的 `cost` 仍是整数）；`errors`
   仍从 assistant entry 的 `stopReason` 数（文档不记请求结局）。`cost.byConv` 的 label 仍是
   `#<id>`。
8. **零花费不写 base**：一笔全零 usage（provider 报 0 的重试、没有正文的续跑）不往修订链里塞
   一条「什么都没变」的 base；反过来说，一个**首次出现**的全零桶仍算一次请求（`diff_values` 只
   删「上一份 base 里已有、这回减完是零」的桶条）。这条同时钉住 `/v1/stats/usage` 的 `requests`
   口径：一次模型请求一条 `models` 变更。

9. **摘要记账收口**：D2 #151 落地时在 `tasks/compaction.rs` 自己写过一个临时记账口（只认固定几个
   计数器、缺文档时直接跳过、base 版本号用 `max(1)`）。本票把它换成 `usage_ledger` 那一套：
   响应里的 `usage` 原样累加（provider 多给的计数器不丢）、缺文档时顺手铸一份、`version + 1`。
   `tests/compaction.rs::d2_summary_usage_goes_into_pi_usage` 仍是端到端那条判据。
10. **懒铸 vs 建会话时就铸**：上游 §8.6 写「created with every Harness conversation」。本库把
   `fork: initial` 的文档在**第一次记账时**才铸 —— 与 fork 的 `initial` 复制策略（`fork_document_writes`
   不复制，子会话首次访问时按定义造）是同一件事，值上等价，且不给「建了从不花」的会话留空文档。
   反悔点：真需要「每会话恒有一份」时，在 `create` / `fork` 的同一批写里加一条 `DocumentCreate`。

**边界**：不做定价表本身（沿用 DataManager 现有价格数据）；不改 `/v1` 端点形状。

**反悔点**：若「按提交时间归桶」被证明不够（同一提交里有跨天的时间戳），把时间归属改成「entry
自己的时间戳优先，缺了才用提交时间」—— 现在是提交内取最小 entry 时间戳，规则集中在
`doc_usage::scan_entries`。

## 2026-12-20 · fixspec：独立评审 5 条规格轴的修复（whenBusy 排队 / 睡眠唤醒 / abort 撤输入 / 结算两件 / 生产接 Scheduler::open）

**背景**：一轮 20 票的实现里独立评审查出 5 个真问题（`prompt-fixspec.md` 评审原文），全部修掉。
每条先写红判据再修实现。

1. **`whenBusy` 忙时排队（最严重）**：`routes.rs` 只对 `interrupt` 判忙，其余直接 `submit` + spawn
   第二条轮次 —— 忙时两条轮次同时驱动同一份 `pi.generation`、同写 `pi.live`，`reconcile_task`
   把 `running` 改回 `pending` 并 `restarts+1`。修法：`POST /messages` 改走 D1 的
   `submissions::admit`（新 `CommandSource::submit_input`）：忙 → 排进 `pi.inbox`、202、
   **不起轮**；空闲 → 落地并起轮；`interrupt` 先 `abort` 再受理。Server 里那份 `whenBusy`
   封闭清单的手判删掉（`Device/src/agent.rs` 的能力声明是另一份，留在那）；`steer` / `reject`
   的 400 仍在路由层（wire 契约）。后继 run 由当前轮次的 final 边界在同一次轮次内驱动。
2. **睡眠热自旋**：`drive_task` 的 `Sleeping` 分支对 signals-only 睡眠立刻 `run_task_now`
   （相位再睡，热自旋），有 `until` 则 `clock.wait_until` 阻塞整轮（绕过 §5.6 的 onWake /
   轮询契约）。修法：睡着的任务**不进「现在可跑」集合** —— 只有 `ready_signal`（B2）或
   deadline 到期才续跑；否则返回 `parked`（`GenerationOutcome::parked` / `TurnOutcome::parked`），
   submission 保持 `placed` 不结算，交给宿主循环唤醒。
3. **abort 撤排队输入**：`Scheduler::abort_conversation` 不撤排队输入，
   `withdraw_queued_inputs` 零调用者，`onAbort:"keep"` 从不被读。修法：`abort_conversation`
   （含 `background:true` 的遍历到达会话）与 reconcile 的级联都撤排队输入（`onAbort:"keep"`
   留着、排队 write 留着；级联从取消任务自己之下开始，它的会话不撤）。`OwnershipIndex`
   加 `scope_conversations` / `cascade_conversations`。
4. **孤儿/故障结算漏两件**：`settle_builtin` 只清 inputs+run。补上 §5.4 末段的两件：已提交
   partial → aborted `pi.assistant` entry（与 abort handler 同规矩）；task-scoped documents
   retire（`commit_outcome_full` 已在非 hold 路径做，判据钉住）。
5. **生产从不 `Scheduler::open`**：启动无全库 `running` 对账、无 `abandonOnRestart` 首轮
   pass；`session::Harness` 在 src 外零引用。修法：新增 `nous-server::host` —— 启动时
   `Scheduler::open`（对账 + 首轮 pass）+ Harness 宿主循环（`wake()` / `due_sleeps()` /
   `ready_signal`）。睡着的 `pi.generation` 到点 / signal-ready 时交给 driver 续跑（driver
   持有 provider backend，宿主循环不自己驱动 generation；`nous_sessions::turn` 的在飞
   登记表防并发第二条轮次）。

**判据**：`crates/Pi/Durable/tests/fixspec_abort_settle.rs`（③④ 六条）、
`generation_task.rs` 的 `fixspec_signals_only_sleep_parks_*` / `fixspec_sleep_with_future_deadline_*`（②）、
`crates/Nous/Server/tests/fixspec_e2e.rs`（① 进程内 router + ⑤ 真起 `nous-app`：running
对账、睡着的 generation 重启续跑）。

**反悔点**：宿主循环以 500ms 轮询只等 signal 的睡眠（§5.6 允许 onWake 或轮询两种宿主形态）；
真要可驱逐宿主时给 `HarnessOptions::evictable` 接一条 onWake（进程外 alarm），轮询改事件。
## 2026-12-20 · review-standards（修复票）：三条硬违规收口 + 技术债登记

本轮修独立评审在 20 票实现里查出的三条硬违规与三条坏味道。决定与反悔点：

1. **真相层的时间全走注入参数**：`session::commands` 的 `submit_message` / `reset` /
   `mark_read` / `purge_session` 与 `harness::submissions` 的 `admit` / `admit_with` 收
   `now`（epoch 毫秒）参数，kernel 内 `SystemTime` 清零（判据
   `record_times_follow_the_injected_now_not_the_wall_clock`：钟拨到不同毫秒，库里时间戳跟着变）。
   挂钟留在 app 层（`nous-sessions` 的 `wall_now_ms`、Server 的 `SystemClock`）。
   反悔点：若哪条命令被证明必须「不受调用方控制的现在」（目前没有），给它注入 `Clock` 而不是
   读挂钟 —— `TaskHost::clock()` 已是现成接缝。
2. **`whenBusy` 封闭清单单一来源**：`nous-device::agent::when_busy`（`ACCEPTED` / `ALIASES` /
   `UNSUPPORTED` 三个常量）拼能力声明；Server 端点层那份手写 match **随 D1 #150 接线删除**
   （另一条修复线负责），删掉后加值只改一处。ExtendSDK 的 `aspects_for_*` 是内核枚举的镜像
   （SDK 不许依赖内核），一致由 `library-extend` 的跨 crate 判据钉住。
3. **`generation.rs` 的相位拆分登记为技术债（本轮不做）**：3735 行装 20+ 相位 handler
   （Divergent Change）。拆分方案：按相位拆成 `tasks/generation/` 子模块 ——
   `prepare.rs`（系统提示词 / 段装配）、`request.rs`（模型请求与流）、`tools.rs`（工具轮）、
   `hooks.rs`（hook 宿主现场）、`boundary.rs`（final / postTools 边界，已提 `settle_boundary`）、
   `yield.rs`、`park.rs`（wait/sleep）、`usage.rs`（花费记账）；`generation.rs` 只剩相位调度表。
   **触发条件**（满足其一再做，避免在语义未稳时大搬家）：(a) 再有 ≥3 张票要动不同相位 handler，
   冲突开始出现在同一片区域；(b) clippy 的 `too_many_lines` / `type_complexity` 在本文件
   转红；(c) 有人要为单个相位写超过 200 行的判据、而子 crate 的测试装载成本已付清。
   同级技术债同批登记：`tool.rs` 2150、`session/tasks.rs` 2155、`scheduler.rs` 1603
   （触发条件同 (a)：跨相位改动频率）。

**边界**：不动 `routes.rs`（另一条修复线正在改它的 whenBusy 语义）；`pi-ai` 三个 provider 的
`now_ms` 属 platform 层挂钟，不在「kernel 零时钟」范围（顺手收口是另一张票的活，本轮不动）。
## 2026-12-19 · #159：`submit_message` 的 id 改成**准入时整块取号**（算术保留 → 真保留）

**决定**：走票面 (a)。`submit_message` 一次从 `Storage::reserve_ids` 取一整块 6 个连续 id
（`SubmitIds`：`+0` user entry / `+1` submission / `+2` 答案 entry / `+3` `pi.live` /
`+4`+`+5` `pi.system`），只写前两个，**同一次提交把水位推过整块**。`SubmitOutcome` 按名字报出
整块（`assistant_entry_id` / `live_id` / `system_entry_id`），端点层与触发器不再算偏移 ——
`inject_system_sections` 用 `system_entry_id`，触发器起轮用 `live: 0`（「没给候选，由
`resolve_live_document` 铸」）。

**为什么不选 (b)「在 turn 的第一次提交里铸」**：

1. **契约已经写着 (a) 这条路**。`docs/storage.md`「id 分配器」：`mint_id` 只在内存里推进，
   随下一次提交落盘（判据：分 5 个 → 删 3 条 → 不复用）。整块取号是同一句话的批量版，
   不需要 reservation 表、不需要新语义，只多一个 `reserve_ids(n)`。
2. **偏移是既有契约**。`wire.md` 的 `pi.system` 那条写着 `entry id = entry_id + 4`，端点层
   早按它写。选 (a) 只是让这些偏移**成真**；选 (b) 要把 `pi.system` 的写改成「自己铸 + 自己
   提交」，等于在端点层开第二段提交语义，与 `#148`「`pi.system` 单一写入口」和「命令层才是
   铸 id + 提交的地方」（`docs/spec-from-pi-durable.md` §5）两条都相反。`#158` 已经把
   `turn.rs` 里的两个消费者换成 `resolve_live_document` + 边界 mint，选的正是 (b) 的方向；
   留着 `+2`/`+4` 的调用方还按偏移读，所以本轮补的是「让偏移成真」而不是再搬一次。
3. **正常路径零换号**：`resolve_live_document` 拿到的候选就是块里的号，库里保证是空的
   （判据钉住「首轮建在保留的那一格上」），换号只剩「旧库 / 手工写了同号」这种异常。

**代价与取舍**（都写进判据了）：

- 一次受理占 6 个号；只有一次受理、之后不再有任何写时，最坏留 4 个空号。id 是 `i64` 单向前进，
  **不复用是存储契约本身**，空号不是泄漏（`record_ids` 台账都不记它们）。
- 「落库保留」靠同一次提交推水位：提交被**拒绝**时水位不落库（内存已推过），而本库是单写者，
  重启后那块号随下一次提交再落库 —— 没有任何记录用过它们，所以安全。失败路径（`NotFound`）
  一个号都不取，判据 `s159a_a_failed_accept_burns_no_ids…` 钉住。
- 幂等命中两种：submission 已放置（有 `entry`）→ 回第一次那一块（id 不回收）；还没放置
  （`input/queued` 的形状里没有 `entry`）→ 这一轮现取一块（它仍要写 `pi.system`）。升级前的旧
  submission 命中时回的是老块：`pi.live` 由 `resolve_live_document` 换号，`pi.system` 那条会
  被拒（端点层今天的写法是记诊断、不阻断），所以**旧库重放旧 requestId 可能丢一次系统段注入**。

**判据**：`crates/Nous/Sessions/tests/submit_reservation.rs`（判据 1：32 并发受理 → 96 处保留位
一格不失；判据 2：32 并发首轮全 `done`，`pi.live` 就在保留那一格；判据 3：失败不铸号、成功推过
整块；判据 4：`SubmitIds` 的偏移与字面偏移一致、幂等命中不重发上一块）。修前 3 红 1 编译不过，
修后 4 绿。

**反悔点**：出现下面任一条就回来改成「谁写谁铸」（每个提交点自己 `mint_id`，回执里不再给块）：

- 空号率被当成运维指标（`record_ids` 密度 / id 逼近 `i64` 上限的告警）；
- 存储按 id 段计费或按 id 段分配（远端 store 的常见形状）；
- `wire.md` 不再承诺 `entry_id + 4`（那时端点层自己 `mint_id` + `commit` 才是唯一形状）。


## 2026-12-21 · #159 ①：进程外 hook 帧（C3/C4 的共同偏离落地）

**背景**：C3 #146 / C4 #147 都记着「进程外 hook 帧未接」——语义与组合全在 `pi-durable`
（`ToolHook` / `GenerationHook` 接缝），传输层没把帧送到扩展进程。本票把九种 hook 的
帧往返接上：清单声明 → 注册表路由 → 发帧等回包 → 组合函数照旧。

**决定**：

1. **能力声明分两层，路由以清单为准**：`nous.json` 新增 `hooks: [九个名字之一…]`
   （SDK `Manifest` + 装载校验：未知名字 / 重复声明一律拒载，不静默忽略）。握手应答
   自报「本进程实现了哪些」（SDK `Extension::declared_hooks()`）。两边都要才路由：
   声明了没实现 → 装载时记 `declared-missing` 诊断、该 hook 不路由；实现了没声明 →
   记 `undeclared` 诊断、同样不路由（未声明的 hook 不得被调用）。名字权威在
   `pi_durable::harness::registry::HOOK_NAMES`，SDK 镜像由跨 crate 判据钉住逐字一致。
2. **帧形状**：PROTOCOL 不动（4）。host→ext 一帧 `{call, kind:"hook", hook, input,
   state, snapshot, memo}`，ext→host 一帧 `{call, kind:"hookResult", decision}`；
   `error` = 普通 throw（宿主 onReport 后继续），`abort:true` = abort 错误（永远传播）。
   `state` / `snapshot` / `memo` 通道复用 tool / section 帧的投影（注入钟、已提交
   `pi.ext`、任务 memo；memo 今天为空 —— hook 的 `api.memo()` / `readSignal()` /
   `entry()` 往返通道未投影，按任务派生键的幂等纪律留给后续票）。**hook 无 commit 权**：
   回答里的 `state` 宿主不落库。
3. **SDK 是纯函数式**：每种 hook 一个 trait（`BeforeToolHook` / `AfterToolHook` /
   七种 generation），裸函数 / 闭包直接可用；只读 `HookContext`（state / snapshot /
   memo / 代读内容），返回决策，不持跨调用可变状态、不取进程时钟。决策形状照 spec
   §7.2：beforeTool 改参数 / block / sleep（`{signal, key}` 数组）；beforeRequest /
   beforeProviderRequest 替换链；afterResponse 全观察；onYield first-result-wins；
   afterTools / afterRun 拼接任务；beforeCompact first-decision-wins。
4. **组合语义零改动**：参数替换链、第一个 block/sleep 短路、afterTool 吃每个结果、
   fail-closed/分、abort 传播全在 `pi-durable` 的组合函数里；进程外实现只是把
   `ToolHook` / `GenerationHook` 的实现换成「发帧 + 等回包」（`library-extend` 的
   `RuntimeToolHooks` / `RuntimeGenerationHooks`，按装载序收声明且实现的扩展）。
5. **失败分流照 C3**：超时（`Limits.hook_timeout_ms`，默认 2s）/ 崩溃 / 写失败按
   `HookClass` 分流 —— gate 类（beforeTool）fail-closed（block「审批扩展不可用…」），
   observer 类 fail-open（跳过、run 继续）；两种都记一次失败（段 `hook`），连续到阈值
   进段熔断，之后 `tripped()` 短路不发帧。
6. **C4 偏离 2 补齐**：`ProviderBackend` 覆写 `build_provider_request`（把 pi-ai 的
   请求体投影成 `{model, messages}` —— 消息数组是可替换区，系统段与工具表在 body 外）
   与 `stream_body`（替换后的 messages 原样进 provider）。`beforeProviderRequest`
   于是真 provider 下生效（判据：假 provider 收到改后 body）。
7. **生产接线**：`TurnRuntime.generation_hooks`（`None` = `NoGenerationHooks`，行为
   同接线前）；组装根 `main` 把扩展运行时装配提前到 `assemble` 之前并注入。工具类
   hook 经 `Runtime::tool_hooks()` 给 `pi.tool` 任务路径（生产轮次的工具仍走后端直执行，
   嵌套 / park 路径走任务）。

**边界 / 已知偏离**：

- `HookApi` 的 `readSignal` / `memo` / `doc` / `entry` / `entries` 在进程外模型下未投影
  （帧里 `memo` 恒空）—— gate 的 signal 读取在 durable 任务侧重跑链时用宿主 api，
  扩展侧读 signal 值要另起往返帧（后续票）。
- 段 / observer 类熔断的 fail-open 复用 C3 的既有语义；hook 段熔断的阈值与段熔断共用
  `failure_threshold`。
- 样例扩展 `exts/hooks`（probe 驱动 mode）随产物编进 workspace；`judge.sh` 的 exts
  编译名单加了 `-p exts-hooks`。

**反悔点**：帧往返若成为热路径（每消息一次扩展问）且延迟预算不够，回到「宿主侧缓存
hook 决策」或把 gate 类 hook 收敛为装载期声明（deny 清单，#149 C6 的同一条思路）。

## 2026-12-21 · #159 ②：`pi.ext` 的生产提交线 = 宿主 `Session`（C2 #145 偏离落地）

**决定**：扩展的「写提交」从 `library_extend::audit` 里抽成宿主注入的
`CommitSink`（`crates/Library/Extend/src/sink.rs`），`Audit` 只调它：

1. **生产**（`nous_server::extensions::assemble_extensions`）注入
   `nous_sessions::ext_store::SessionSinks` —— 写走 `pi_durable::Session::commit`，
   与 `pi.system` 段、`pi.tool-result` **同一把写锁、同一次提交**；`pi.ext` 文档与
   tool-result 仍在一个 commit（C2 纪律）。扩展运行时不再给 `nous.db` 开第二个写者。
2. **probe / 独立进程**（`RuntimeConfig::db`）保留自己开库那条路，形状不变；
   两个都设时**宿主优先**（宁可不开库，也不出现第二个写者）。
3. 读投影每调用现开 `Storage::open_read_only`（与 `ImportedSource` 同口径）：幂等扫描与
   `pi.ext` / `pi.agent` 读到的永远是**已提交**的那份，`kill -9` 后也一致。
4. **装 / 卸 / 禁用 / 熔断的 `pi.extension` 审计不进会话回放域**（C5 #148 决定 4）：
   宿主路径没有私库，`commit_event` / `commit_section_removal` 明确报错，调用点忽略错误；
   `latest_states()` 在宿主路径恒空。生产上这些生命周期事实留在进程内（崩溃计数、注册表），
   不搬进 `pi.ext` 边上的 entry。
5. 幂等：Session 路径的键是 `(会话, call)`（C2/C1）—— 同一次调用重放复用既有 result，
   不涨 `commit_seq`、不涨文档 revision、不落第二条。`(event, name, manifestHash)`
   仍是 probe 路径 `pi.extension` 审计的键，未受这条接线影响。
6. **id 逐条 `mint_id`**，不做 `base + i` 算术保留（`ensure_system` 的多段写也一样）：
   并发提交会在两次取号之间拿走中间号，算术保留会和别的会话撞 id（#159 第 5 条的同一教训）。

**为什么不是直接把 `nous.db` 路径塞进 `RuntimeConfig::db`**：那正是这条偏离的形状 ——
扩展运行时自己 `Storage::open` 同一份库，等于两个写连接。`Session` 是全库唯一写者
（`docs/storage.md`），要接的是「写」这件事，不是文件路径。

**判据**：`crates/Nous/Server/tests/pi_ext_production.rs`（真 `AppState` + 真 `Session` +
真扩展进程 + 真 SQLite：同 commit / 重放 / kill -9 重开 / `pi.extension` 0 条）与
`crates/Nous/Server/tests/pi_ext_single_writer.rs`（源码扫描：`library-extend` 生产段
只有 `Audit::open` 一处开库、宿主 sink 只 `open_read_only`、装配点只注入
`session_sinks` 不设 `config.db`）。

**反悔点**：① 生命周期审计需要跨重启（熔断状态要留）时，接一份**独立**的审计库
（不是 `nous.db`，也不是会话文档），`Audit` 再长一个 `lifecycle: Option<Storage>` 面；
② 若扩展到「一会话一个 `Session`」，只改 `SessionSinkFactory::sink_for` 一处；
③ HTTP 上出现「调一次扩展工具」的入口（#159 第 3 条 / `nestedTools`）之后，
`pi_ext_production` 应从进程内调用升级成真 `nous-app` + HTTP 的判据（装配函数已经是同一个，
不需要再复制配置）。

## 2026-12-21 · #159 第 3 条：`pi.live` 的 sleeping / waiting 槽与 `ToolSlot.entry`

**拍板**：`pi.live` 这一层只加**加法字段**，不改老键语义：

1. `generation.sleeping = {until?, reason}`：生成任务自己的睡眠（`retry` / `deferred`）。写入点
   在 `pi.generation` 提交 `NextState::Sleeping` 的**同一次提交**；醒来那次提交删掉。旧文档
   没有这个键，`Option + default` 读成「没在睡」，不是坏数据。
2. `generation.waiting = {on: [taskId], policy?}`：生成任务在等 hook 子任务（`yield` /
   `afterTools` / `afterRun`）。`on` 与 `NextState::Waiting` 同一次提交写入；全部终态或 run
   收尾时删掉。它不替代工具槽的 `status`：工具 park 仍写 `tools[].status` /
   `nestedTools[].status` 的 `sleeping` / `waiting`。
3. `tools[].entry`：每调用结果 entry 的 id。**与 `pi.tool-result` 同一次提交**写入（`phase_tools`
   的 `commit_then` 里把结果 entry 的 id 回填到槽），不再由 backend 的 `execute_tool_with` 先
   把槽收尾。这样「槽说 done」与「库里有结果」不可分割。
4. 回放：`phase_tools` 先读 `tools[].entry`，找到那条已提交的 `pi.tool-result`（id / kind /
   `toolCallId` 三者都对）就复用它，不调 backend；找不到就重跑一次（replay-safe 的幂等键兜住
   副作用）。`begin_tool_round` 对已有槽按 `callId` 去重，崩溃重开不会长出第二排槽。
5. 读口：SSE 首帧的 `snapshot.live`（与 `conversation_live_query` 的同一套 `pi_chord` 重放）
   自动带出新键 —— 不为新槽另开查询，也不新增 SSE 事件。桌面端据 `sleeping.until` /
   `waiting.on` 显示「睡到什么时候 / 在等谁」。

**为什么**：B3/B4 已把工具槽的生命周期落在 live 上，但生成层的 park 只写任务记录；「正在等
评审任务」「等退避」在 live 上不可见。`ToolSlot.entry` 则把 A4 的「最小轮次没有每调用 entry」
这件事补成真的每调用结果 entry，让崩溃重开有可复用的锚。

**反悔点**：若将来的并行调度让「生成等工具任务」成为常态，`waiting.on` 会同时列工具任务；
那时把 `tools[]` 与 `waiting.on` 的对应关系写进 `wire.md`，不要在客户端算。若 `reason` 需要
更多值（例如 `compaction`），只加值、不改形状。

## 2026-12-22 · #159 第 4 条：`Session::commit_with` 决策区 + invocation 的 `signal + join`（兑现 A2 的反悔点）

**背景**：A2（#135）签字时明确记了偏离 ——「invocation 在 `run_task` 里同步跑到停；不补
`commit_with`；写者变多之后再补」。C0 注册表订阅、A3 的 `pi.live` 写者、D4 的投影提交都已在，
写者确实变多了（扩展进程、信号投递、HTTP abort 三条线都能在一条 Decide→Write 之间插进来）。
本票把这个反悔点兑现。

**决定**：

1. **决策区的形态是「乐观并发」，不是上游的 `Tx` overlay**。`Session::commit_with(key, decide)`
   分两段：`decide` 在写线**外**跑（可 await 外部世界），拿一个 [`WorldStamp`]（= 最近一次真落库
   的 `seq`，`Storage` 在每次真提交后推进一格）；`Decision::apply` 在写线**内**跑一次：印章不等
   就整条作废（`Applied::Retry`，一个写都不落），相等就把「检查前置条件 + 应用决策」做成一次
   提交。`Session` 的公开面不动（`pub(crate)`，`tests/session.rs` 的七条不变）。
2. **不做按 key 的读集**。上游的决策区按 key 记读集（任务记录 / 所有权节点下的活工作 / 取消意图
   集合），本库的决策几乎全是**扫一遍**（`OwnershipIndex` 就是上游那类宽 key），按 key 的表在这里
   会退化成一张随写随改的表。全局印章 + 重试在语义上是它的**超集**（上游「读了某个未发布的写就
   重跑」→ 这里「任何写落了库就重跑」）；代价是无关提交让决策多跑一次，而决策本来就必须幂等
   （spec §5.4 / §7.2 对 region 与 hook 的要求）。`key` 只当决策区的名字（诊断），不当 gate。
3. **哪些决策进了决策区**：`Scheduler::run_task` 的预留（`TaskHost::reserve_plan` 抽成纯决策）、
   `reconcile` 的 abandon / 级联 / failFast 标记**加**级联到达会话的撤排队输入（同一批）、
   `abort_conversation` 的撤输入 + 标记、`pi.tool` `call` 相位的 `beforeTool` 链
   （`TaskRuntime::world` + `commit_if_unchanged`；世界变了就重跑一次链 —— 审批读到的是「它跑的
   时候的世界」，最多 `GATE_DECISION_ATTEMPTS` 次后明确失败）。
   **没进**的：`finalize_completing` / `commit_orphaned` / `finish_tool` / `memo` —— 它们本来就
   是「一把锁里重读 + 重判 + 一次提交」，结构上已经是决策区，再包一层只会重复那份判据。
4. **invocation 仍是「调用方 await 的内联执行」，但登记在一张在飞表里**（`InFlight`：
   mode / signal / finished）。这样不需要把 handler future 变成 `Send`（现在也不是），却拿到了
   `signal + join`：`abort_task` / `abort_conversation` 先落 mark（不等 handler），再
   `stop_invocation` 通知它收尾、**在锁外**等 handler 返回，然后才起 abort invocation；
   `close()` 通知所有在飞的 invocation（不等：挂着的 handler 不该挂住 close）。
   顺带钉住一条一直缺的判据：**同一任务同一时刻只有一条驱动线**（两个并发的 `run_once` 不会把
   同一个 handler 跑两遍）。
5. **abort 赢的三种「丢弃」都算数**：`AbortMarked`（mark 已落库）、`Retry`（世界变了但 mark 还没
   被这条记录看到）、`Ended`（`signal.end()` 已经把这次 invocation 结束）。三者都**一个字不写**；
   `TaskRuntime::commit_if_unchanged` 先判记录面的硬 gate，再判印章 —— 已经被掐断的任务拿不到
   `Retry`（否则调用方会对着一条 abort 过的记录反复重决策）。

**判据**：`crates/Pi/Durable/tests/commit_with.rs`（四条：慢 handler 期间 abort 不被挡 + 真的
join、世界变了重决策、悬挂 invocation 重启收敛、两条驱动线只跑一遍 handler）；
`src/session/mod.rs` 的 `decision_tests`（慢决策不挡提交、两并发决策只生效一条、不半提交）。

**反悔点**：① 若某个决策真的需要「按 key 的细粒度 gate」（例如两个不同任务的决策被无关提交
拖着重试到不可接受），先给 `Storage` 加一张 `key → 最后写 seq` 的表，再扩大读集 —— 不要改成
「决策拿着锁等外部世界」。② 若 handler future 需要跨线程 spawn（真常驻调度器），先解决
`&dyn TaskMigrator` 等非 `Send` 借用，再把这层换成 `tokio::spawn` + 真 `AbortHandle`；现在
内联 + 表是**语义等价**的，换的时候 `InFlight` 的 signal/finished 就是那个接口。
③ 若某天要做「决策期间读到未发布写就等它发布」，那是存储层 group commit 的事（`docs/bench-commit.md`），
不要在 `commit_with` 上再叠一层。

## 2026-12-22 · #160 A：生产工具调用统一切到 `pi.tool` 任务机器

1. **装了 `ToolMachinery` 的 `pi.generation` 工具轮不再直执行**：每个未结算的调用建一条
   `pi.tool` 子任务（owner = generation），`waiting(AllSettled)` 等它终态，唤醒后从子任务回执
   读 `entryId` / `control`。`ProviderBackend::execute_tool_with` 的直执行旁路**关闭**（返回
   显式错误）；负向哨兵 = `nous-sessions/tests/a160_pi_tool_tasks.rs` 第一条（生产调工具而库里
   没有 `pi.tool` TaskRecord = 红，用真 `read` 工具的真读盘副作用证明，不是 grep 方法名）。
2. **顺序轮**（spec §8.5）：一次提交建**下一个**调用的任务并等它 —— 与旧就地路径的顺序行为
   逐字一致（d4 判据「A done 才 B running」保持绿）。并行轮（`executionMode` 声明面）是后续票，
   这里不预支。回放锚三层：checkpoint `results`、槽上的 `entry`、转录里按调用 id 已在的结果
   （合成错误结果不重复合成）。
3. **结果提交的形状**（spec §8.4）：`pi.tool-result` entry、槽 `done` + `entry`、名下嵌套槽
   删除、`pi.usage.tools` 记账 —— 全在工具任务的**终态提交**里一批落（`ToolFinishPlan.slot`，
   entry id 铸出来之后由提交点拼写；`finish_tool_slot_with_nested` 合成一份 draft，因为一个
   live 文档一次只收一条 content 命令）。`control`（terminate / handoff）进回执
   `outcome.result.control`，只 completed 落。
4. **工具后端叶子**：生产是 `SessionToolBackend`（内置工具走 `AgentTool` + `ToolSlotPublisher`
   节流；扩展工具走 `call_tool_resumed`，`park` 映射 `ToolRun::Park`）。`HarnessTurnDriver::
   with_tool_backend` 是判据注入缝 —— 换叶子不换机器（嵌套 / 崩溃恢复判据用它走**同一条**
   生产驱动线）。

**判据**：`crates/Nou/Sessions/tests/a160_pi_tool_tasks.rs`（TaskRecord + entry + 回执对得上 /
gate block fail-closed / 嵌套两槽父子 identity 不追加顶层 entry / execute 中途 kill-9 重开
副作用=1 / unoffered → tool_unavailable）+ 既有 d4 / s159 / turn_end_to_end 全绿。

**反悔点**：① 若要并行工具轮，先在 `ToolDecl` 加 `executionMode` 声明面（上游 spec §7.3），
   spawn 处把 `take(1)` 换成按声明分组；② 若扩展工具要进模型工具表，得先定「扩展工具名 →
   模型可见声明」的装载投影（现在生产 ToolSet 只有内置工具，扩展经 `with_extension_tools`
   只在解析 / 执行面接进任务语义）；③ `with_tool_backend` 若被生产误用会绕开
   `SessionToolBackend` —— 它只该出现在判据里（文档钉死）。

## 2026-12-22 · #160 B：真 provider deferred polling 与请求链接进生产

1. **`ProviderBackend::fetch_deferred` / `cancel_deferred` 接线**：durable 面的 handle JSON
   还原成 `pi_ai::DeferredHandle`，走 `Provider::deferred()` 的 `stream_deferred`（与请求同一
   条事件流 / 同一个 abort token），再经 `generation::stream_response` 收敛 —— partial 节拍、
   终态纪律与请求相位完全同一条。`cancel_deferred` 在 abort handler 收敛时调（失败只记不改
   结局，上游同语义）。pi-ai 的 `DeferredProvider` 面已存在（faux 也有 long-poll 脚本面），
   本票没加 provider trait 扩展，只加了 faux 的 `pending_deferred_polls()` 观测口。
2. **错误分类落生产**：`isRetryableAssistantError`（上游 `packages/ai/src/utils/retry.ts` 的
   移植，`nous-ai-types/src/utils/retry.rs`，lookbehind 用边界字符类改写）在
   `assistant_value` 里把 `stopReason:"error"` 的消息补上 `errorMessage` + `retryable`。
   不补这层，生产路径的瞬态 provider 错误（overloaded / 限流 / 传输断）永远进不了
   `pi.generation` 的重试。同时请求消息解析从「静默丢」改为「显式失败（按可重试处置）」。
3. **睡着的 abort 也要收敛**：`drive_task` 的唤醒条件加 `abort_requested` —— spec §5.4
   「abort mark 让 pending 工作到达它的 abort handler」，睡在 deferred pollAt 上的任务被取消
   时不能等睡醒。判据：`b160_abort_during_deferred_poll_stops_polling`（轮询停、任务
   `aborted`、submission `unanswered`/`reason:"aborted"`）。
4. **合成 abort 消息补全形状**：`commands::terminal_body` 没有 partial 可搬时的兜底消息
   从 `{role, content, stopReason}` 补成完整 `AssistantMessage`（api/provider/model/usage/
   timestamp 零值）—— 它会进转录、被下一轮请求解析，缺字段在 2 的严格解析下会让取消后的
   每次重试都失败。
5. **`HarnessTurnDriver::with_max_turns`**：判据注入缝（生产 maxTurns 由 `pi.agent` 设置决定，
   当前生产装配不设上限）。

**判据**：`crates/Nou/Sessions/tests/b160_deferred.rs` 八条（poll 成功 / still-deferred 再睡 /
retry 后成功 / 耗尽 4 次封顶 / turn_limit / kill-9 重开续跑不重发 / abort 停轮询 /
beforeProviderRequest 替换 body 真到 provider）+ retry 分类器单测（`nous-ai-types` lib）。

**反悔点**：① `is_retryable_assistant_error` 的模式串是**判据级**移植（覆盖上游两大类主
   干，非逐条 100% 对齐；新增措辞随上游 retry.ts 演进再补）；② classify 的 retry 分支目前
   **不落** error entry（库层 #136 既有行为，spec §8.3 说「append the error entry and sleep」）
   —— 归 durable 层后续票，不在 B 的生产接缝里顺手改；③ `with_max_turns` 同
   `with_tool_backend`，只该出现在判据里。

## 2026-12-23 · #160 C/D：signal 注册表与 `instructions` / 请求上下文余量

1. **signal 定义表是唯一解析来源**（§5.7）：`SignalRegistry` / `StaticSignalRegistry` 持名字 /
   版本 / schema / `migrate` / 归属扩展，`TaskHost` / `Harness` 加 `signal_named` /
   `read_signal_named` / `resolve_signal`，`POST /v1/tasks/:id/signal` 注册表优先、未注册才
   退回请求体（wire.md 同步）。「归属扩展进程不可达」与「定义缺失」是注册表的事实，不是读
   错误：进程不在时 `migrate` 直接摘掉，旧版本值读报 `owner_unavailable`，同版本值照读
   （迁移是扩展代码，读同一版本不需要它）。两种都不混成 `missing_task` —— 那是「任务记录
   不存在」。
2. **迁移是读时行为，不回写 memo**：`readSignal` 每次按当前 token 版本迁，投递 / 唤醒只看
   「key 上有没有值」，所以重开 / 重放不重复投递、不重复唤醒。反悔点：若将来要缓存迁移结果，
   必须先证明「memo 版本前进」不会让一个仍在等旧版本的读者拿到 `newer_stored`。
3. **`instructions` 是 agent 独占的段**（§7.1 / §7.4）：`system::desired_sections` 是段表顺序
   的唯一实现 —— 扩展段（同名就地替换）→ 模板/技能 `prompts` → `instructions` 最后，带 tag，
   扩展段 wrapper 不适用。`pi.agent.instructions` 经 `POST /config` 落库（`null` 删除）。
   没有另立「模板/技能就是 instructions」的第二套规则：`prompts` 留在原 key（wire 既有契约），
   agent 的 `instructions` 与它是两段。
4. **§2.1 步骤 6–10 在 `generation::active_messages` 里落地**：工具结果按 call 顺序紧跟调用、
   缺结果补 `missing_result` error 结果、无前驱的结果丢弃、`aborted`/`error`/`deferred`
   assistant 不进请求、baseline 的第一条 system 消息提到最前（其它 system 原地不动）。
   baseline 的身份用**值相等**近似上游的对象身份；被 edit 改写的 `pi.system` 不算 baseline
   （与上游「贡献出来的不是那条消息」同一条路）。
5. **没做的另一半（留给后续票，别读成已对齐）**：head rebaseline 的 `ContextEdit` 批量
   omit；`toolsAdded` / `toolsRemoved` 的请求工具表 diff（本仓 `pi.system` 只有 sections）；
   扩展进程起落时 `set_extension_available` 的生产调用点（今天只有判据与宿主装配会调）。

**反悔点**：① `owner_available` 的缺省实现是「有归属也回可达」，只读注册表不追踪进程就不
该假装不可达；接真扩展 worker 时在起落处调 `StaticSignalRegistry::set_extension_available`；
② `instructions` 的 `Some("")` 按上游照常出现（`<instructions>\n\n</instructions>`），若产品
觉得空段是噪音，改 `desired_sections` 一处即可；③ baseline 「值相等」在
「replace 成逐字相同消息」的极端情形会与上游对象身份判断分叉，判据钉的是常见路径。

## 2026-12-24 · #160 E：`onYield` 续跑 = successor generation（推翻 2026-12-15 第 5 条）

**背景**：#147 的 2026-12-15 决定让续跑留在**同一条** generation 任务里（checkpoint 加
`stretch`、回到 `prepare`）。上游 §8.3 写的是「creates a successor generation」，于是那条成了
「唯一结构性偏离只有扩展进程外置」之外的第二项语义分歧，且没经用户批准。#160 E 要求默认按
上游改回来（保留同任务实现必须由用户明确批准为第二项分歧 —— 没有批准，所以改）。

**决定**：续跑（`onYield` 的 `{continue}`，以及 `yield` 相位里任务给出的续跑）**新建 successor
generation 任务**，语义逐条对齐 spec §8.3：

1. **一次提交四件事**：这一段的答案 entry → 一条 `pi.user` 续跑 entry（不是用户提交，没有
   `submissionId`）→ successor `pi.generation` 任务（`pending` / `prepare` / `attempt: 1`，
   owner = 会话，不是旧任务的子任务）→ `pi.live.run` 交给它（`taskId` 换、`inputs` 原样带走、
   `turns` 归 0，删 `generation` / `tools`）。旧任务在**同一次提交**里 `completed`，`outcome`
   是 `{entryId: 这一段的答案}`。
2. **回答 / 续跑输入**：续跑内容只进那条 `pi.user` entry（`{role:"user", content}`），**不**进
   `run.inputs`、不造 submission —— 上游 `handOver` 只搬 `run.taskId`，输入列表不动。
3. **ownership**：`pi.live.run.inputs` 跟着 `pi.live.run` 走，只有最后一个 successor 的 final
   边界才把它们结算 `done`；`settle_run_inputs` 本来就按 `run.taskId == 自己` 守卫，所以旧任务
   交接之后再也结算不到别人的输入。
4. **abort 范围**：旧任务已终态 → 会话 abort（`live_task_ids` / `Conversation.abort()`）只找得到
   链上活着的那个。`finish` / `drain` / `yield` 的「已答」abort handler 不变（它们本来就在
   答完之后）。
5. **turns 重置**：每段一整份 `maxTurns` 预算（上游同一句：bounding `onYield` loops is the
   extension's job，扩展读 `pi.live.run.turns` 与 `pi.agent.maxTurns` 自己收敛）。
6. **submission 结算落在最终 successor**：`run_generation_with` 的驱动循环本来就跟着
   `pi.live.run.taskId` 换任务（final 边界起后继那条路径早就用它），现在续跑也走同一条。
7. **答案 entry id 由提交点铸**（`TaskRuntime::mint_id`）：上下文按 entry id 排序，答案必须排在
   那条 `pi.user` **之前**，而那条的 id 只能在提交锁里定。successor 的 `input.entry_id` 用 `0`
   哨兵表示「自己答上时再铸」。非续跑的普通轮次仍沿用调用方预铸的候选号（A3 判据不动）。
8. **`stretch` 退役**：新记录不再写 `stretch`。旧记录（升级瞬间正卡在续跑段里的那一条）仍按
   「有 `stretch` → 由提交点铸答案 id」兼容读，见 `AnswerEntry::of`。

**判据**：`crates/Pi/Durable/tests/generation_hooks.rs`
`e160_on_yield_continuation_starts_a_successor_generation_and_hands_over_the_run`（结构 / 交接 /
turns / 输入仍打开）、`e160_a_crash_after_the_handover_resumes_the_successor_without_redoing_the_stretch`
（kill -9 窗口，只重发 successor 那一次请求）、`e160_abort_after_the_handover_reaches_only_the_live_successor`
（abort 范围与收敛）、`c4_on_yield_continuation_keeps_inputs_open_and_answers_the_last_stretch`
（用户可见结果不变：两段答案、输入结算到最后一段）。

**反悔点**：① 想再回到同任务续跑，必须由用户明确批准，并把上面第 3–6 条的可观察差异写清；
② successor 任务在库里是**只增**的：长 `onYield` 循环会按段数留下 `pi.generation` 记录
（旧实现只有一条）—— 客户端的任务列表要能接受这一点；
③ `pi.live.run.first` 沿用第一段的值（上游同样只搬 `taskId`）。

## 2026-12-24 · #160 F：队列顺序的唯一真相是 `pi.inbox.items[]`，final 边界进决策区

1. **队列顺序不来自 `submissions` 的数组**（推翻 #156 的写法）。`snapshot.submissions[]` 按
   `id` 升序，只是稳定顺序；客户端按 `id` 与 `pi.inbox.items[]`（= submission id）**关联**，
   顺序一律读那份文档的**数组顺序**。`wire.md` 首帧一节补了 `InboxItem` 的字段表
   （`{mode, id, content, entry?, onAbort?}`）与「没有增量帧、重连拿替换基线」。
2. **faux 场景 7 的 inbox 由真准入写**：种子只放「会话正在跑」的布景（`pi.live.run` + 一条活
   `pi.generation`），排队项走 `harness::submissions::admit`（与 `POST /messages` 同一条路）；
   验收侧再真发一条（忙 → 排队）与一次 `POST /abort`（`onAbort: "keep"` 留着、其余撤成
   `unanswered`/`aborted`）。旧的 `{kind, submissionId, requestId}` 手写形状删除 —— 那不是
   `InboxItem`，客户端照它写会与真引擎分叉。
3. **每条场景标注「真行为驱动 / 静态状态布景」**（`scenarios::Evidence` + `docs/faux-scenarios.md`
   的表，两边逐字对照有判据守着）。布景不是功能本体 / 恢复语义的证据。
4. **final 边界进决策区**（顺带修掉一个输入可能丢失的竞态）：边界原先「先读 `pi.inbox` 与活动
   范围、再提交」，而准入是**另一条提交** —— 它能在两者之间插进来一条排队输入，于是边界照旧
   按「inbox 空」提交，那条输入永远留在 `pi.inbox` 里没人放。现在先取 `WorldStamp`、写时
   `commit_if_unchanged`，世界变了就重读重算（最多 5 次，重试只烧 id 不落写）。
   **可观察差异**：`faux_scenarios` 的 `multi-message` 连发两条不再是「第二条丢在 inbox 里」
   （修前必现，修后两条各一条 `message_end`）。

**反悔点**：① `submissions[]` 的 id 升序仍是契约（稳定顺序不能改成任意序）；② 边界重试用尽
会让 run faulted（带 `final boundary kept racing …` 文本）—— 真出现说明有第三个写者在同一会话
上高频率提交，先查那条线；③ **`postTools` 边界（steer 的落点）同一个形状的竞态还在**：
HTTP 今天没有 steer 入口（`#159` 拥有 wire steer），接上之前它不可达，接的人必须把它也搬进
决策区。

## 2026-12-24 · #160 E 收尾：决策区印章细化到**会话级**（`ConversationStamp`）

**背景**：F 那条把 final 边界搬进决策区时用的是**全库** `WorldStamp`（「任何提交都作废所有
在飞决策」）。32 条并发首轮（`s159a_32`）复现了它的代价：每条轮次的边界都在烧别人的重试
预算，5 次用尽后**本来能完成的轮次被判死**（`final boundary kept racing … 5 times`）。这不是
判据过敏——生产里多会话并发收尾就是同一个形状。

**决定**：`Storage` 增**会话级世界印章**（每会话一个 seq + 一个「全作废」epoch），提交时从
写里解「这批碰了哪条会话」：`entry` / `task` / `submission` / `conversation` 记录自带
`conversationId`；文档从 `record.scope`（Create/Copy）或库里的文档行（Change/Retire）解；
摸不准（会话域 / 任务域文档、解析不出）→ epoch 前进，**全部**会话级印章作废——保守退化回
全库语义，不丢一致性。final 边界与工具 gate 两处决策区切到 `ConversationStamp`；
跨会话扫的决策（`Session::commit_with`）仍用全库印章。

**可观察差异**：跨会话的提交不再触发彼此的边界/gate 重试；同一会话的准入/abort/信号照旧
作废（`multi-message` 判据不变绿不红）。判据：`s160e_conversation_stamp_ignores_other_
conversations` / `…retries_when_own_conversation_moves` / `…retries_on_session_scoped_write`；
`s159a_32_concurrent_first_turns_all_complete` 五连跑绿。

**反悔点**：① 会话级印章是**进程内**的（与全库印章同一性质）：跨 `Storage` 句柄的并发写两边
都看不见，那条本来就是既有边界；② 「摸不准就全作废」意味着会话域文档（signal 定义）写一次
就作废所有会话的「有第三个写者在高频率提交」的信号。

## 2026-12-22 · #164：`pi.context-edit` 的写命令与 requestId 幂等锚

**背景**：#163 的 ①。`EntryRecord.edits`（`omit` / `replace`）早已被 `active_messages` 与
compaction 的 `context_view` 消费，但生产写侧没有入口；#164 补写命令、`pi.context-edit` kind
与 requestId 幂等。#165 / #166 / #167 / #168 分别做窗口校验、读面投影、HTTP、SSE 对接。

**决定**：

1. **第七个 kind，不新增表、不改 schema**：`pi.context-edit` 进 `session/entries.rs` 的 `ALL`
   （长度 6 → 7）；记录只有 `{id, conversationId, kind, edits}`，**没有 `model`、没有 `head`**
   —— 它不是一轮对话，也不是上下文边界（`context.startEntryId` 仍只表达 reset / compaction）。
2. **restore 的内容只由引擎给**：命令读目标 entry 的原始 `model` 数组，逐字段塞进
   `replace.messages`，客户端不回传内容（#163 三条已确认约束之一）。没有 `model` 的展示 /
   控制 entry（纯 `pi.reset`、`pi.context-edit` 自己…）不是内容来源 → 400。
3. **一次请求只追加一条 entry**：不删历史、不记 usage、不碰 `pi.usage` 文档。
4. **幂等锚住会话作用域单例文档 `qrd3wh.context-edits` 的 `requests` 键**（与
   `qrd3wh.unread` 同形状、同一条写者线；不重写 `qrd3wh.sessions` 的 `names` / `pins`）。
   `requests` 按**会话 id** 分桶，幂等键与会话级 submissions 的 `requestId` 同作用域
   （两个会话各用 `r1` 互不相干）。
   理由：回执是四字段 `{requestId, status, entryId, entryIds}`，而 submissions 行的
   `SubmissionFields` 没有放 `entryIds` 的地方；本命令也不产生 submission（它不是一个
   `input` / `write` / `continue` 的生命周期），硬塞一条会让 reset 之类的 `write` 重放错回执。
   锚与新 entry **同一批提交**（同一事务 / 同一 publication），重放不写任何东西。
5. **跨 submission type 冲突照抄 `admit_locked` 的判定与文案**：同一 `requestId` 已在
   submissions 里属于别的 type → 400 `request {id} already identifies a submission of type {t}`。
   方向是「别的提交先占了这个锚」→ 命令拒；命令自己的锚不写进 submissions（反向唯一性见反悔点）。
6. **规范顺序 = 去重后升序**：回执的 `entryIds` 与 `edits[].target` 共用同一份，重放才可能
   逐字段相等；批量请求因此与请求顺序无关。
7. **本票只校验「目标在本会话存在」**（不存在 / 跨会话 → 400；会话不存在 → 404）。
   活动窗口（最新 head ∩ 最新 1000 条 ∩ fork 可见链）、批量原子与工具组闭合是 #165 的判据，
   读面投影是 #166，HTTP 是 #167 —— 本票完成后功能**不算对外开放**。

**判据**：`crates/Pi/Durable/tests/context_edit.rs`（`ctx164_` 前缀：单条 / 批量 / 规范顺序 /
restore 逐字段复原 / latest-wins / 重放与重启后重放 / 跨 type 400 / 空数组 / 空 requestId /
跨会话与不存在目标 / 缺 model 的 restore 源 / usage 与 entry 数不变的负向哨兵）；
`tests/publication.rs` 的 kind 名单同步到七个。

**反悔点**：① 若 #167 要求「`input` / `write` 提交也拒用 context-edit 已占的 requestId」
（双向唯一），先把锚并进 submissions（新增 type 或一张 `request_ids` 表），再让
`admit_locked` 查同一处；**不要**在两处各写一份查重。② 若锚文档随请求数膨胀到不可接受，
按 `entryId` 淘汰旧回执，并把「重放保证的保留窗口」写进 `wire.md`（现在不设上限，契约是
「重放原样回第一次回执」）。③ 若首版「忙时也不拒」在实践中破坏 provider 配对的假设，
把忙判定挪进本命令的读锁（`pi.live.run` 存在 → 409），与 #165 的窗口校验同一临界区。

## 2026-12-23 · #165：context-edit 的活动窗口、批量原子与工具组闭合

承接 #164 的写命令。本票只改 durable 命令面：活动窗口 = **最新 head ∩ 最新 1000 条 ∩ fork
可见链**（与 `generation::active_messages` 同源的 `scan_entries` + 降序截断，不用 `/v1/entries`
的 `WHERE conversation_id` 读面）；全部目标先校验、再在同一把写锁里一次提交。读面投影仍是
#166，HTTP / 忙时 409 仍是 #167。

**决定**：

1. **窗口在写锁里现算**：`active_window` 用 `scan_entries(Descending, TRANSCRIPT_ENTRY_LIMIT)` +
   `head` 过滤 + `edits` latest-wins；工具组从同一批 entry 的 `content[].toolCall.id` 与
   `pi.tool-result` 的 `model[].toolCallId` 建。校验读完不 `drop` 写锁，直接
   `commit_and_publish(session, &mut guard, …)`。
2. **活动窗口外一律 400（会话不存在仍 404）**，文案分三种：fork 不可见 / 超出最新 1000 条 /
   早于最新 head。边界 entry（`pi.reset` / `pi.compaction`）与无 `model`（含空数组）的展示 /
   控制 entry 不作为目标。
3. **工具组整组同态**：只检查这一批碰到的组（两半都在活动窗口里）。结果集里 assistant 与
   `pi.tool-result` 一边 omit 一边可见 → `CommandError::IncompleteToolGroup { gaps }`；
   `gaps` 是结构化的 `{callId, selectedEntryId, missingEntryId}`，**不静默扩大选择**。
   #167 把 `gaps` 搬进 400 回包体（当前先降成 `SessionError::BadRequest` 文案）。
4. **restore 只针对当前被 omit 的活动 entry**（否则 400）；**重复 exclude 已排除目标不写冗余
   edit**：这一批没有状态变化时不铸 `pi.context-edit` entry，只写幂等锚，回执
   `{entryId: 0, entryIds: <请求规范顺序>}`。回执的 `entryIds` 回请求全集，`edits` 只覆盖真正
   改变状态的子集 —— 这是对 #164「回执与 edits 共用同一份」的收窄：**有变化时**仍同一份。
5. **批量原子**：全部校验通过后才 `mint_id` / 造写；一个请求 = 一个提交（一条 entry + 幂等锚），
   失败时 entry 数、submission 数、锚状态都不变。

**判据**：`crates/Pi/Durable/tests/context_edit_window.rs`（`ctx165_` 前缀：pre-head / 超 1000 /
fork 不可见 / reset 与 compaction 边界 / 无 model / 工具组半选与整组 / restore 前置 / 重复
exclude 不追加 / 失败三不变 / 一次提交 / 并发），#164 的 `tests/context_edit.rs` 继续绿。

**反悔点**：① 若 #166 的读面口径与本命令的 `active_window` 出现分歧，把窗口抽成公共函数，
**不要**让读面另算一份。② 若 #167 要求 restore 非 omit 目标返回 200 + 稳定回执（而不是 400），
把第 4 条改成 no-op 回执；工具组仍必须整组校验。③ 忙时 409 仍归 #167，但判定必须放进本命令
这把写锁（不要放在 handler 里先查后写）。

## 2026-12-24 · #166：entry 投影的 `contextExcluded` / `contextExcludedBy`（读面一份真相）

承接 #165。本票只改读面投影（`crates/Pi/Durable/src/storage/sessions.rs::entry_item`），HTTP 端点
仍归 #167。

**决定**：

1. **投影吃整条会话的有效 edit 表，不是这一页**：`entry_item(id, record, excluded)` 的第三个参数
   由 `render_entries_query` / `render_entries_page_query` / `entry_items` 先算好再传
   （`exclusions_query` / `fold_edits` / `exclusions`）。`render_entries_page_query` 因此多一次
   会话级扫描（`json_extract(record,'$.edits') IS NOT NULL`，命中 `entries_by_conversation` 索引，
   只回带 `edits` 的行）。判据：一页只装被排除的那条时，投影仍然说得出它被谁排除。
2. **只看字段不看 kind**：有效 edit 表的条件是「这条 entry 有 `edits`」，不是
   `kind = 'pi.context-edit'`。引擎的 latest-wins（`active_messages` / `context_view`）也不看 kind，
   投影要是更窄，两边对「模型看见什么」会说两套话。代价是 SQL 不能靠 kind 少扫（仍然是索引内的
   这条会话的行）。
3. **latest-wins 的规则照抄 `active_messages`**：按 entry id 升序折，后来的覆盖先来的；只有 `omit`
   进排除集，`replace`（restore 的写法）让目标回到 `false` / `null` —— 不是「谁取消过」。
4. **两个键总是出现**（`false` / `null`），不搞「键缺席 = 没排除」：Desk 只消费引擎投影，不本地推导。
5. **读面口径仍是 `WHERE conversation_id = ?`**（fork 祖先不在这条读面里），排除表也只算这条会话
   的行。子会话的 edit 不回写父会话的投影；父会话的 edit 也不会伪装成子会话的行（那些行本来就不在
   `items` 里）。fork 的「继承」由 durable 的 `active_messages` 证明，「不泄漏」由两边投影各说各的。

**判据**：`crates/Pi/Durable/tests/context_projection.rs`（`ctx166_`：omit / restore / 同 target 最新
赢 / 三条读面逐字段相同 / 单条页也带投影 / 重连 / fork 继承与不泄漏 / 带 `edits` 的非
context-edit entry）；`crates/Nous/Sessions/tests/context_projection.rs`（真源：`snapshot.entries` ==
`/v1/entries` 那一页，重连后仍同形，且 `context.startEntryId` 不冒出第二个边界）。

**反悔点**：① 若会话级 edit 扫描成为瓶颈（会话里有大量带 `edits` 的行），在 entries 表加
`has_edits` 拆列并与 `conversation_id` 同索引；**别**在读面里缓存一份排除表。② 若 Desk 需要「谁取消
的」审计灰态，再讨论让 restore 也带 `contextExcludedBy`（当前契约写死 `null`）。③ 若 fork 子会话
开始展示父会话的行，排除表必须跟着扩到 fork 链 —— 那是契约改动，先改 `wire.md`。

## 2026-12-24 · #167：context-edit 首版「忙时 409、不排队」

承接 #166。本票把 #164–#166 的库面接上 HTTP：`POST /v1/sessions/:id/context/exclusions`、
`agent.features.contextExclusions`、wire 与判据。

**决定**：

1. **忙就拒，不排队**。判定口径是 `pi.live.run` 非 null（与 `submissions::admit_locked` 同一句），
   **不是** fork 那种「有非 terminal task」。理由：排除动作改变的是**下一轮**的取材；轮到一半
   排进队里，等这一轮结束再无声生效，用户看到的是「我刚点了排除，这一轮的答案却还是旧上下文」——
   比明确拒绝更糟。反悔信号：若 Desk 的真实需求是「这一轮结束后自动应用」，再讨论排进
   `pi.inbox`（那要连带 `whenBusy` 三态与 `display-only` 判定一起改，见下一条）。
2. **判忙在命令的写锁里**（`set_context_exclusions` → `conversation_is_busy`），**不在 handler**
   （先查后写会留缝隙）。这同时是不走 `admit` 的原因：`admit` 对带 `edits` 的 write 判成
   「非 display-only」，忙时必然排队 —— 那正是第 1 条要避免的。
3. **重放先于判忙**。同 `requestId` 的重放是「这件事已经做完了」的证明；先判忙会把一次成功的写
   换成 409，客户端只能无限重试。顺序：会话存在 → 幂等锚命中（直接回执）→ 判忙 → 跨 type 冲突 →
   窗口 / 工具组校验 → 铸 id → 一次提交。
4. **`gaps` 进 400 回包体**（`SessionError::IncompleteToolGroup`）。`ServerError` 没有对应的结构化
   格子，所以这个变体只在本 crate 的 `IntoResponse` 里成形；`Server` 那层过渡 `From` 把它降成文案
   （那条路上没有 handler 会产出它）。**不许**把 id 拼进中文 `error` 串里 —— Desk 与判据都解析
   `gaps`。
5. **端点、能力、文档同源**：`routes()` 一行 → `_routes` / capabilities / openapi 三处自动跟上；
   `agent.features.contextExclusions` 与 `wire.md` 的 `<!-- agent-capabilities -->` 段逐字段相等
   （`client_contract.rs` 守着）。

**反悔点**：① 若「不排队」被用户否掉，改法只有一条：让 context-edit 也走 `admit`，并给它一个
显式的「忙时 409」开关 —— **不要**顺手把 `is_display_only` 改宽（它现在说「有空 `edits` 就带上下文
语义」，改它会波及 inbox 的所有排队判定）。② 若 400 的 `gaps` 上要加「建议一起选」的 id 全集，
先改 `wire.md` 与 `ToolGroupGap`，再让 Desk 跟。③ 若读面要「谁排除的」（审计人），那是
`pi.context-edit` entry 的 `actor`，不是新字段。

## 2026-12-25 · #168：context-edit 的 SSE 面「零新增事件族」、一帧算灰态、取材取证走 FakeBackend

承接 #164–#167。本票只做**验证面**（内核半边）：SSE 帧、重连快照、能力门、faux 场景，
以及「排除后模型取材真的变了」的端到端判据。

**决定**：

1. **`pi.context-edit` 复用现有 `entry_appended`，不新增事件族**。`project::entry_events` 的
   `_ =>` 分支本来就把「其余 kind」投影成单条 `entry_appended`，载荷是**库里的原始 record**
   （所以 `edits` 一定完整：`omit` 只有 `target`，`replace` 连 `messages` 一起）。
   新增一族事件等于让每个客户端都要多一条 fixture、多一次兼容分支，而它承载的语义
   （「history 里多了一条定稿 entry」）跟别的 entry 完全一样。判据：
   `crates/Nous/Server/tests/context_edit_sse.rs::ctx168_the_exclusion_rides_the_existing_entry_appended_frame`
   （断言这一批**恰一帧**、类型封闭、`edits` 逐字节）。
2. **一帧足够画灰态；`snapshot` 只负责重连 / resync**。客户端拿 `entry_appended.entry.edits`
   的 `omit` target 集合就能算出与重连快照相同的 `contextExcluded` 集（latest-wins 在客户端
   同样是「后到覆盖先到」）。**不允许**为了画灰态再发一次 `GET /v1/entries` —— 那会让
   「帧到了但状态没到」变成常态。判据：`ctx168_one_frame_paints_the_same_gray_state_as_a_reconnect`
   把「帧算出的集」与「重连快照的集」逐 id 比较。
3. **合帧纪律不动**：`entry_appended` 不是增量帧，`coalesce` 只合 `message_update`，
   遇到状态转换帧先冲刷缓冲。这一条不新写实现，只靠「一次 POST 恰一帧」的断言 +
   既有 `sse_backpressure` / `client_contract` 判据不回归。
4. **「取材变了」只在 `FakeBackend` 层取证**，不在 faux 场景里。`NOUS_PROVIDER=faux` 的假 provider
   不记录请求（只有脚本队列），拿它证明「模型没看见那条 message」是空转。所以
   `crates/Pi/Durable/tests/context_edit_generation.rs` 用真 `generation` 任务 +
   `FakeBackend::requests()`（每次请求的 `messages` 全量留档）断言 exclude 后正文缺席、
   restore 后逐字回来；faux 场景（`context-edit`）只覆盖客户端可见的 SSE / 快照 / 能力门。
5. **faux 场景追加一条 `context-edit`（`covers: 0`）**，不挤进 #156 §6 的 11 条编号：
   那张表是那张票的验收清单，追加场景显式标 `0` 并在单元测试里列名，防止「悄悄多一条」。

**反悔点**：① 若客户端真实需要「帧里直接带 `contextExcluded`」（省掉本地 edit 表），那是
`entry_appended` 载荷换投影面的契约变更 —— 先改 `wire.md` 与 Desk 夹具，别在 Server 里
给这一帧补字段。② 若将来要让服务端在帧上「合并多次 exclude」，必须先证明客户端能接受
一条帧里出现多个 `edits` 段（现在一帧一 entry，`edits` 属于那个 entry）。③ 若 faux 场景
需要演「忙时 409」，得先在场景夹具里造 `pi.live.run`，再走 `park` 那条路；本票不伪造。

## 2026-12-26 · #163 评审修复：compaction 判据、requestId 双向唯一、latest-wins 抽公共实现

承接 `integration/issue-163-context-edit` 的 code-review（`/opt/_notes/issue-163/review-kernel.md`）。
本票只改评审指出的缺口，不扩功能面。

**决定**：

1. **compaction 摘要的 exclude 判据落到端到端**（评审 P-1）：`tests/compaction.rs` 的
   `ctx168_compaction_summary_omits_excluded_content` / `…_uses_restored_content` 不给
   `context_view` 打桩，而是真起 `pi.compaction` 任务、用 `FakeBackend::summary_inputs()` 留档
   `summarize` 收到的整批消息，断言被 omit 的正文缺席、未排除正文仍在；restore 用跨 entry 的
   `omit` → `replace` 证明 latest-wins 与 replace 分支。删掉 `contribution` 的 omit / replace
   分支会直接变红（文件头已写入负向哨兵）。
2. **`requestId` 名字空间改成双向唯一**（评审 P-2）：`wire.md` 说的是「与 `/messages` 共用同一个
   名字空间」，所以 `admit_locked`（以及同为公开命令面的 `submit_message`）在查 submissions
   之前补一次 `qrd3wh.context-edits` 锚读
   （`session::commands::context_edit_receipt_for`）。先 context edit 再用同一个 `requestId`
   发 `/messages` 现在也是 400；没有新增表，也没有第二份写通道。反方向判据
   `ctx164_a_request_id_owned_by_a_context_edit_is_a_bad_request`。
3. **纯 schema 校验先于判忙**（评审 P-3）：`entryIds` 空在抢写锁后、判忙前返回 400，避免
   忙时把 body 错误说成 409。目标校验仍在判忙之后，`wire.md` 的错误表补了这条优先级。
4. **窗口上限多取一条判溢出**（评审 P-4）：`active_window` 用 `TRANSCRIPT_ENTRY_LIMIT + 1`
   扫描再截断，`capped` 不再把「恰好 1000 条」当成超窗。
5. **不写假的临界区判据**（评审 P-5）：并发测试改名为
   `ctx165_concurrent_half_group_batches_leave_no_half_product`，它证明的是「两条半组批量并发
   也不留半成品」，不是「校验与提交同一把锁」——后者没有确定性接缝可插，硬写只会得到一个
   必然绿的假判据。
6. **latest-wins 抽成唯一实现**（评审 S-5）：新增 `harness::edits`（`effective_edits` +
   `head_start`），模型取材 / 压缩取材 / 读面投影 / 写面窗口四处调用同一份。四份各写一遍时
   改一处忘三处不会有任何判据变红；这与 #166 反悔点 ①「若两边出现分歧，把窗口抽成公共函数」
   同向，提前结掉。投影仍保留自己的 `fold_edits` 包装（只为了那一段的文档与调用点局部性）。
7. **`entryId: 0` 保留为唯一非真实 id 哨兵**（评审 P-7）：`wire.md` 已写明「0 = 没有状态变化」，
   这里再补一句「其余情况一定是真实 entry id」，不改形状。
8. **能力门 `false` 归 Desk 夹具**（评审 P-8）：内核造不出「老引擎缺这一格」的现场
   （`wire.md` 已写缺省即关），`#168` 的 `true` 判据留在内核，`false` 由 Desk 端夹具覆盖。
9. **Device 版本补涨**（评审 S-1）：`0.15.1 = #167 capabilities 加法键 contextExclusions`
   （加法键 → patch，K9 判例）；`plugin-versions.json` 由 `--write-json` 重生成。

**判据**：`cargo test --workspace`（远端编译机）；新增 `ctx164_a_request_id_owned_by_a_context_edit_is_a_bad_request`、
`ctx168_compaction_summary_omits_excluded_content`、`ctx168_compaction_summary_uses_restored_content`，
`ctx165_concurrent_half_group_batches_leave_no_half_product` 为改名不删判据。

**反悔点**：① 若 `admit_locked` 的这次反向文档读成为提交热点，把锚并进 submissions（新增 type
或 `request_ids` 表）——**不要**在两个方向各缓存一份。② 若将来给锚加保留窗口，先改 `wire.md`
（那里现在明确写「不淘汰」），再加淘汰实现。

## 2026-12-26 · #160 H：分歧总清点（收口「唯一结构性偏离」的说法）

**背景**：#160 收口。此前各票的决策里散落着「偏离」「不采纳」的说法，与 §0
「唯一结构性偏离 = 扩展进程外置」的口径不完全一致（#160 E 已把最大的那处——onYield 同任务
续跑——改回上游 successor，见 2026-12-24 两条）。本条把**当前仍然成立的分歧**清点成一份
封闭清单；清单之外的旧说法一律以「已对齐」为准，旧条目不删（追加式），由本条盖「已被
对齐收口」的章。

**分歧清单（经票面 / 用户拍板，全部带反悔点）**：

1. **扩展进程外置**（一扩展一进程 + 帧协议）——**唯一结构性偏离**（2026-12-10 #132 拍板）。
   由此派生两条纪律，**都不是独立的第二项偏离**：
   - 状态搬进提交、进程留在外面（C2 #145 / #159 ②）；
   - **wraps 走声明式**（C6 #149 方案 1）：同进程装饰对象在进程外做不到，声明 + 宿主解释是
     外置的必然形态，不是「wrap 语义的分歧」——上游 aspect 语义逐条保留。
2. **deferred commit 永久不做**（#13 / #154，值级：只做 immediate；数据见 `docs/bench-commit.md`）。
3. **`pi.usage` 的 `history: rewindable`**（D3 #152 第 4 条，值级，非结构）。
4. **SSE 事件流取代 watch / ConversationView**（外围：传输层在 agent 对齐范围之外，
   `wire.md` 按事件钉住；`not-ported.md` 有反悔点）。
5. **单 SQLite 后端 / 不做多 provider 方言**（#12 / `not-ported.md`，外围）。

**已闭合的「伪分歧」**（旧条目保留、不再算分歧）：

- **onYield 续跑**：2026-12-15 的「同任务 + stretch」已被 #160 E 推翻（2026-12-24），
  现为上游 successor generation，逐条对齐，不残留可观察差异。
- **codemode**：原「不采纳」由 #161 正式反转，是排期（待做）不是分歧；`not-ported.md`
  的那一行已改成墓碑。
- 群组提交（group commit）：不是对齐分歧，是 benchmark 先行的性能决策（D6 #155）。

**规矩**：今后任何人想登记**新**分歧，必须写清「用户在哪一轮拍板」；实现者默认无权把
「缺实现」写成「分歧」——缺就是缺，归票（对照 `docs/alignment-matrix.md` 的 ⏳ 行）。

**判据**：`docs/alignment-matrix.md`（#160 H5：spec → 代码 → 生产测试 → 客户端夹具的逐条
映射，四层状态逐格给证据）；`docs/spec-from-pi-durable.md` §1 表已按四层改造；发布门
（`cargo test --workspace --no-fail-fast` / clippy / `verify.sh` / `check-plugins.sh`）在
编译机全绿，`check-plugins.sh` 本机恒红 1 的根因见 pitfalls 2026-12-26。

**反悔点**：本条只是清点，不改任何行为；某条分歧要反转时按各自原条目的反悔点走。

## 2026-12-26 · #160 H 追记：发布门判据重签（词表基线 / spawn 基线 / 7b 契约锚）

**背景**：H4 复核发现 `scripts/verify.sh` 第 5 段在集成线上**并非全绿**，三类根因各不相同：

1. **判据 3（S8 词表）真红**：基线停在 #127 签字（2026-12-01，99 行），agent 完整重写
   （#133–#160）把命中推到 244 行 —— 新增 145 行全是 `block` / `resolve` / `prompt` /
   `template` 四个既有词在 kernel 的新用法（`skill` / `preset` / `board` 仍零命中）。
   按基线文件自己的惯例**重签**：`docs/boundary-baseline.txt` 追加「#160 H 签字」段逐行
   判定；pattern 与「只减不增」规则一字未动。
2. **判据 6（spawn 集合）真红**：B5 #142 给 `crates/Nous/EnvLocal/src/lib.rs` 加了
   `tokio::process::Command` 构造点，基线没跟（spawn_files 5→6，按 #89 先例签字追加，
   platform 层，判据 6 内核零进程 / 判据 12 app 唯一 spawn 不受影响）。
3. **判据 7b 恒红 30+ 提交**：其前提「wire.md 只是端点索引、不写字段清单」自 #156
   （Agent 客户端契约进 wire.md）起被宪法推翻 —— 字段示例就是 wire.md 的正文。
   恒红的判据等于没有判据，按「先修判据」重签为**契约锚唯一**：wire.md 的
   `<!-- agent-capabilities:start/end -->` 块恰好一份且带 json 栅栏；块内容的漂移由
   `client_contract.rs` 的 capabilities 判据守（生成物对源码），7b 只守锚。

**环境根因（另记 pitfalls）**：编译机同步不含 `.git`，全部 `git grep` / `git ls-files`
判据在第 5 段变空集（假红 + 假绿）；跑法见 pitfalls 2026-12-26 第二条。

**反悔点**：① 词表重签若误收了真业务词（discovery 回潮），下一轮 c3 比对会立即再红 ——
重签没有豁免权；② 7b 改判据若想回到「wire.md 无字段清单」，必须同时把 agent 契约示例
搬出 wire.md 并改 AGENTS.md 的宪法条款，那是大动作，不是本条的反悔方向；③ spawn 基线
以后每加一个 platform 构造点仍须签字，不许静默改数。
---
---

## 2026-12-05 · #161 阶段 1：Code Mode 宿主定型为「独立 Node 进程 + 自有帧协议 v1」

1. **宿主放 `prototype/codemode/host/`，不进 crate**：阶段 1 明确不接生产路径
   （票面 §9），目录形态沿用阶段 0 的 prototype；阶段 2 接线时再决定它归 `exts/`
   还是独立分发（Node 运行时依赖是既定拍板）。
2. **帧协议独立于扩展协议 v4**：形状同（4 字节大端长度 + JSON、1MB 双向、
   拒于读入之前、未知字段透传、版本不符拒载），但版本号独立（`CODEMODE_PROTOCOL=1`）。
   两个进程族语义不同步演进，硬绑版本号只会制造假耦合。
3. **「宿主不执行工具」做成结构性哨兵**：async 工具函数注册进沙箱但实现只会抛
   `host_boundary_violation` 并作废宿主——host-driven run 下 djs 本就不调用它们，
   万一语义变化（或误接 `runAsync`）这条哨兵立刻红，比文档管用。
4. **快照完整性由宿主负责**（阶段 0 发现 djs snapshot 无校验和）：`snapshotData`
   帧带 SHA-256 + 字节数，`loadSnapshot` 先过完整性闸再交给 djs；改字节留原 sha
   必须 `snapshot_integrity`，先于 djs 拒载。
5. **缓冲 output 随 snapshotData 帧走**（§6.2 的提交窗口语义）：text/console 只进
   宿主缓冲，快照时随帧交驱动方持久化，恢复时 `loadSnapshot` 带 `output` 回灌；
   重放（`begin+deliveries`）期间 text/console 是无副作用桩。

**反悔点**：① 若阶段 2 发现一问一答的串行帧不够（并发 nested 完成乱序交付），
   先在协议加 req 配对语义而不是开第二条通道；② 预算默认值以
   `tests/security.mjs` 的恶意脚本矩阵为准校准，别照抄宣传数字。
---

## 2026-12-05 · #161 阶段 2a：Code Mode 接进生产主链（原子准入 / 交付 / 终态的落法）

1. **驱动放 `Nous/Sessions/src/codemode/`，不新建 crate**：`CodeModeBackend` 是
   `ToolBackend` 的包装（`codemode` 进状态机，其余原样转 `SessionToolBackend`），
   所以工具轮、gate/park、`NestedCallDoc`、`pi.live.nestedTools`、replay 策略都还是
   #160 A–G 那一套 —— Code Mode 不复制工具管道，也不直接调工具实现。
2. **宿主进程每次 invocation 现起现死**：park 期间没有活宿主（`NodeHostSpawner` 用
   `library_extend::spawn::FrameProc`，与扩展进程同一创建点/隔离）。因此「宿主死亡
   不是脚本结局」是**结构性**保证：恢复只可能来自已提交的 `pi.codemode.run`，Node
   内存里的 run 永远不是证据（票 §10.3 ⑤）。宿主死亡/帧超时按 `HOST_ATTEMPTS`
   从最后提交点重试；只有 abort/deadline/divergence 才结算失败。
3. **原子边界靠 `ToolTx::commit_batch`**（新增内核接缝）：`run` + `journal` + 新
   nested 子任务 + `NestedCallDoc` 成员 + `pi.live` 槽在**同一个 storage transaction**
   提交；子任务 id 在同批 `mint`，映射/成员/槽用 `writes_of` 拿到 id 后才拼。绝不允许
   「先提交 snapshot 再非原子建 nested」或「先跑工具后补身份」（票 §6.1）。终态用
   `ToolRun::ResultWithWrites` 把 outcome/journal 与 `pi.tool-result`、任务终态放进
   同一次提交（票 §6.3；`ToolFinishPlan::extra`）。
4. **settle 顺序按 VM call id 升序**：djs 的 promise 位置不依赖 settle 顺序（阶段 1
   promise-all 判据），固定顺序让 deliveries 台账与重试稳定；`n` 不是连续序号
   （`text` 也占号），映射只信 run 文档的 open-call 表。
5. **`pi.codemode.store` 本阶段只做占位**：文档在窗口 0 与 run/journal 同批建
   （`history:"rewindable"` / `fork:"asOf"`），`values` 快照进 run 文档的 `store`
   字段；`storeWrites` 缓冲随窗口持久化，但只有成功终态才应用（失败不写）。脚本的
   `store()` / `load()` sync 函数、rewind 与 fork-asOf 的可见性判据归阶段 3
   （#161 §9 阶段 3），**不是** 2a 的完成声明。反悔点：若阶段 3 发现 store 写入要在
   中间窗口就对外可见（而不是只随终态），必须先在 wire/协议里加提交语义，不能偷偷
   把 2a 的「终态应用」改宽。
6. **`exit()` 补进宿主**：sync 宿主函数抛 djs `RunExit`，state 帧以 `done +
   exited:true` 收尾（脚本不可捕获），未 await 的 open call 进 `dropped`。它们从未被
   准入成 nested 任务；已准入的在飞 nested 由任务机器结算时的 abort-mark 按 ownership
   收掉（abort/dropped 的级联同一条路）。

**2a 明确未做（阶段 3/4 接手）**：`// @options:`、`text/image` 完整输出格式、token
截断与完整输出文件、`store/load` 脚本面、discovery（searchTools/describeTool）、
`models.*`、namespaces、constrained sampling、上游差分、§10.2 全窗口 kill -9 矩阵。

## 2026-12-05 · #161 阶段 3：功能面放宿主，durable 只带两样东西

1. **范围**：阶段 3 的十条功能面里，凡是不需要 storage 事务的都在
   `prototype/codemode/host/` 做死（options / store 缓冲语义 / exit 保留写入 /
   text-image-console / 工具发现 / token 截断与完整输出文件 / structuredOutput 结局 /
   models.* 的 catalog 与内部工具视图），判据是 `node run-tests.mjs` 的 12 组场景。
   durable 侧本阶段**只改两处协议载荷**：`loadSnapshot` 带 `code` 与 `storeWrites`、
   快照续跑（恢复后 `load()` 必须看到快照前缓冲的写入；`// @options:` 的截断预算
   不能在恢复后变）。
2. **`store` 在重放期间照常写缓冲**（上游 prelude 对 store 是重放桩）：阶段 2a 的重放
   路径 `begin(code,{deliveries})` 不带回已缓存的 `storeWrites`，若这里也做桩，重放
   会把之前缓冲的写入丢掉。确定性保证重跑产出的写入逐字相同，且只有成功终态才提交。
   反悔点：等 durable 把 `storeWrites` 也回灌进重放帧（现在只回灌 loadSnapshot），
   可以改成上游那种纯桩并加一条「重放零写入」判据。
3. **不开 djs `jsonBoundary`**：它把脚本的 return 值在 VM 里 JSON 往返，巨型结果的
   负向哨兵会从 `result_oversized` 改道成 `budget_fuel`（见 pitfalls）。JSON 契约在
   宿主跨界处兑现（sync 助手各自 stringify，工具参数/结果本来就是帧里的 JSON）。
   反悔点：如果以后要承认真实对象/Maps 跨 sync 助手（而不是 JSON），再开它并重写那条判据。
4. **`models.*` 的两半分开**：catalog 是宿主 global（答案来自 run 启动时的 catalog
   快照）；`classify`/`generateImages` 呈现成内部工具
   `pi.codemode.models.classify` / `…generateImages` 的 durable 视图（`args` 只带
   `{provider,id}` + context，脚本伪造的 headers/baseUrl 不外传）。能力缺席 / 模型不存在
   / context 形状不对，在**起 nested 任务之前**由宿主结算成真实错误（审计
   `model_refused`，结果行 error），不落空任务、不伪造成功；provider 级失败仍由内部
   工具结果如实回传（`stopReason`/`errorMessage`）。反悔点：若产品工具表把内部工具注册
   好之后发现「宿主先拒」与「任务先建后失败」的可观测性不一致，可以把闸门降级成
   `waiting` 提示，让任务机器统一失败。
5. **结果排版与文件在宿主做**（`formatResult` + 注入 writer）：文件能力由
   `capabilities.outputFiles` 与 `outputDir` 给，关掉就如实写「无法保存」。durable 现在
   仍用自己的 `output_text` 拼结果（只读 `text` 字段）；等它改用 `state.result` 后，
   token 截断与图片路径才对模型生效 —— 这是阶段 4 的接线项，不是本阶段能悄悄改宽的。

**阶段 3 宿主侧做完的**：options 行、store/load（缓冲 + 大小限制 + 成功才写 + rewind/
fork-asOf 的宿主侧可见性）、exit 保留输出/写入、text/image/console 内容类型（无图片
能力给 `unsupported_capability`）、工具发现（BM25 + namespaces + deferred/hidden 规则）、
token 截断 + `output.txt`/`image-N.*`、structuredOutput 特例、models.* 的 catalog/内部
工具视图/能力闸门、失败时的已做调用摘要。**仍未做**：durable 侧的 rewind/fork 存储层
判据、`timeout_ms` 并入 run 文档 deadline、TypeScript 声明段渲染（inline 预算）、
`ToolDecl` 的 structured/deferred/namespace 描述面、内部模型工具在工具表里注册、
模型调用并发上限的实际串行、constrained sampling 与上游差分矩阵。

---

## 2026-12-26 · #161 阶段 4：Code Mode 用户拍板——官方 djs 不 fork + 适配层与宿主外置 + 帧协议独立版本

**背景**：`not-ported.md` 的 codemode「不采纳」由 #161 正式反转（原判据「旧面板一行都没
import」作废）。阶段 0（纵向原型）与阶段 1（宿主 + 帧协议）已并入 main；本条只记**用户级拍板
与理由**，不宣布阶段 2 之后任何实现已落。阶段 1 的五条工程决定见 2026-12-05 条目，本条不重复、
不覆盖。

**用户拍板（用官方 djs，不 fork）**：

1. **引擎唯一来源是官方 `@earendil-works/djs`，首版精确锁 0.3.1**（研究 commit
   `21eda41a0258f8a9501971e0ecf0936f5e5fecdc`）。不 fork、不 vendor 引擎源码、不自研 JS 引擎、
   不修改官方包内部实现，也不维护 QuickJS / djs 双生产后端。理由：QuickJS 宿主只是上游的
   行为参考；先移植 QuickJS 再二次迁移等于同一件事做两遍，且会把引擎维护责任揽到自己身上。
   官方引擎只负责 VM，durable 语义仍归 Nous。
2. **宿主进程外置**（阶段 1 已定型）：独立 Node >= 20 进程，经 stdio 上的 length-prefixed
   帧与 Nous 通信，与 `nous-app` / NousDesk 隔离。理由：JS/WASM 引擎崩溃、内存与预算
   不能污染内核进程；扩展外置是 #132 的「唯一结构性偏离」，Code Mode 宿主沿用同一条纪律，
   不另造内嵌引擎。Node 运行时是**已声明**的外部依赖，发布说明必须写清。
3. **帧协议独立版本 `CODEMODE_PROTOCOL=1`**（阶段 1 已定型，本条记依据）：形状照扩展帧
   （4 字节大端长度 + JSON、1MB/方向、未知字段透传、版本不符拒载），但**版本号不跟扩展协议
   v4 绑定**。理由：两个进程族语义不同步演进，硬绑版本只会制造假耦合；版本不符回
   `version_mismatch` 并退出码 78。

**阶段 2 原子边界的占位（不在本条替代码车道宣布落地）**：按票面 §6，初始 run、snapshot、
open-call→nested-call 映射与嵌套 `pi.tool` 的创建必须**同一次 Nous storage transaction**
提交，提交成功后才执行 nested；settle/advance 后的新 snapshot + journal + 缓冲 output/store，
以及新嵌套准入，同样一次提交。代码车道在本地分支 `feat/issue-161-phase2-mainchain` 做的
`ToolTx` / `ResultWithWrites` 等接缝**尚未合 main**，本条只留位置：合并后由该车道回填
**具体类型名、事务边界、负向哨兵测试名**，不得用本条的「设计已定」冒充「实现已落」。

**判据**：`docs/spec-from-pi-durable.md` §1.1（四层与阶段真实状态）、`docs/codemode.md`
（升级策略 / 适配层职责 / 合法语言差异 / 预算与快照限制）、`docs/not-ported.md` 的 codemode
墓碑行；阶段 0/1 证据为 `prototype/codemode/` 与 `prototype/codemode/host/` 的 `npm test`。

**反悔点**：① 官方包若停止维护或出现安全问题，先由用户重新拍板（换版本 / 换引擎 / fork
   都是新决定），实施者不得私自 fork 或引第二引擎；② 官方若发布可复用的 durable adapter，
   另开评审决定是否替换 Nous 适配层，之前不假设官方维护任务语义；③ 阶段 2 若发现串行帧不够，
   按 2026-12-05 反悔点先加 req 配对，不开第二条通道；④ 预算与 store/snapshot 上限按本地
   基准 + 恶意脚本校准，数值改动不回写成语言差异。

## 2026-12-05 · #161 阶段 2：§10.2 全窗口 kill -9 矩阵的落点与一条已知空隙

1. **矩阵放新文件 `crates/Nous/Sessions/tests/c161_codemode_chaos.rs`**（15 条 + 1 条
   `#[ignore]`），判据载体与主链同一条（真 Node 宿主 / 真 SQLite / 真调度器）。「kill -9」
   一律是丢掉全部句柄（Session / Scheduler / backend / 宿主进程）后同库重开；宿主每次
   invocation 现起现死，所以「杀 Node」与「二者同时杀」在存储上同一件事；窗口 1/2 的
   「杀 nous-app」用杀点上的只读库事实证明（`run` 文档不在、nested 为 0），不是散文。
2. **窗口 8（终态边界前）不引入生产钩子**：测试侧 `ToolBackend` 包装在
   `ToolRun::ResultWithWrites` 返回后 `pending`，abort 掉驱动 future = 「终态结果已算、
   提交没发生」；`dropped` 的断言读这份未提交写里的 run 文档 outcome。
3. **已知空隙（待阶段 3）**：重开时 run 的持久 deadline 已过，但「已准入、没跑过」的
   owned nested 会先被调度器放跑，之后 codemode 才在 resume 里看到 deadline 过期。
   §7.5 严格读法应先是父的 deadline 判定、再决定是否 release 子任务；2a 没有
   「release 前读 parent 的持久 deadline」这条接缝。按理想行为钉成
   `c161_w10_deadline_expired_before_releasing_an_admitted_child` 的 `#[ignore]`。
4. **余量**：`// @options:`、`store()/load` 脚本面、discovery / `models.*` / 人工审批
   parked 归阶段 3；本矩阵的 parked 用 gate sleep（慢工具），不是人工审批。
   `text/image` 完整输出格式与 token 截断同理。

**反悔点**：① 阶段 3 在 release 前加 deadline 闸时，那条 `#[ignore]` 必须**翻绿**而不是
删掉（它是这条语义的判据）；② `ArmedSpawner` / `HoldFinal` 只是判据载体，不许被生产
拿去当 feature flag；③ 若在 2a 之后给 codemode 加「窗口提交前可观察」的新文档，窗口 1
的「杀点无提交」断言要跟着改，不能靠注释放宽。

## 2026-12-05 · #161 阶段 4（p4a）：Rust 侧的五个收口点与两条已知边界

1. **工具面是结构化数据，不是字符串数组**：`ToolDecl` 补 `description` / `namespace` /
   `structured` / `hidden` / `input_schema`；驱动方 `begin` / `loadSnapshot` 帧发对象
   （PROTOCOL §6 的形状，宿主两种都收），并同时下发 `namespaces` 与
   `declarations: {budgetTokens: 3000, charsPerToken: 4}`。TS 文本渲染归宿主车道（p4b），
   Rust 只产出数据 —— 两边各自算一份声明成本才会漂移。
   工具面**同时**是 run 文档的启动快照（`toolFace` / `namespaces` / `declarations` /
   `capabilities`），恢复时原样读回；旧文档的字符串面由 `face::from_persisted` 升级，
   不丢已有 run 的可恢复性。
2. **`timeout_ms` 是持久 deadline**（票 §7.5）：`begin` 帧的 `budgets.deadlineMs` 是宿主
   deadline 的**上限**（PROTOCOL §4 的 min），所以 Rust 侧先读首行 `// @options:` 的
   `timeout_ms` 再决定给多少预算（否则固定 30s 会把 120s 削成 30s）；窗口 0 以宿主
   `state`/`snapshotData` 帧报回的 `deadline` 落库，之后每次恢复只读这一个值。
   解析只取 `timeout_ms` 一项，完整校验与错误文案仍归宿主 `parseCodemodeSource`。
3. **release 闸门**（窗口 8）：`pi_durable::tasks::ReleaseGate` 挂在 `TaskRegistry` 上，
   调度器在预留 **run** invocation 前问一次（`Allow` / `Defer` / `Refuse`）。
   Code Mode 的实现（`CodemodeReleaseGate`）用已提交事实判两件事：父任务
   `pi.codemode.run.deadline` 过期 → `Refuse`（子任务按通用 abort 收敛，父任务随后
   结算 `budget_deadline`）；同一 owner 下 `running` 的模型调用到 4 条 → `Defer`
   （保持 `pending`，不 abort、不丢）。`Refuse` 的原因写 `memos.releaseRefusal` 再打
   abort 标记，不另造一条 terminal 捷径。反悔点：闸门只影响「放不放」，不许在里面写状态。
4. **`models.*` 内部工具**：`pi.codemode.models.classify` / `…generateImages` 进生产
   `ToolSet`（`callers:["tools"]` + hidden + structured），模型面看不见、codemode 工具面
   带 `hidden:true` 交给宿主。**本仓没有按模型类型解析的 catalog / `Models` 面**
   （`pi_ai::Provider` 只按 id 给 chat 模型），所以 `capabilities.models` 如实关掉、
   执行返回真实错误 `unsupported_capability`，不伪造 `structuredOutput`、不落空任务。
   接真 catalog 是「`pi_ai` 出 `Models` 面」之后的新票，不在本票里假装做到。
5. **结构化工具不做文本折叠**：nested 结果原来对任何工具都把错误文本折成
   `structuredOutput`；对声明了 `structuredOutputSchema` 的工具这是伪造值（上游 §7.6：
   错误结果**不带值就没有** `structuredOutput`）。现在 `nested_result_of` 收 `structured`
   标志，结构化工具只用真实 `structured_output`。schema-less 工具照旧折叠。

**反悔点**：① `models` 的并发上限按上游是 4（不是 1）；宿主侧真串行后，Rust 闸门只做
   上限兜底，别改成「一次只放一条」；② 声明数据里 `outputSchema` 只在 schema-less 时写
   `{type:"string"}`，结构化工具的输出 schema 等 `pi_ai::Tool` 有字段再补，不许先编；
   ③ 旧 run 文档的字符串面升级是单向兼容，删掉 `from_persisted` 就等于让阶段 2 的在飞
   run 不可恢复。
## 2026-12-05 · #161 阶段 4（宿主车道）：声明段薄适配、`models.*` 真排队、constrained grammar 只给能力位

1. **声明段在宿主侧自渲染，不装 pi-codemode/quickjs**：`prototype/codemode/host/declarations.mjs`
   按上游 `pi-codemode/src/declarations.ts` + `pi-durable/src/codemode/describe.ts` 的规则实现
   （JSON Schema→TS、inline 预算轮流放、deferred/hidden 排除），差分判据用上游规则下写死的
   期望文本逐字节比对。理由：票面禁止为复用 `declarations` 把 quickjs-wasi 装回生产依赖；
   剩下的是纯字符串处理，搬进 Rust 只是重复实现。
2. **`models.*` 付费调用改成宿主侧 4 槽 FIFO 真排队**：只有前 4 个进 `calls`（有 nested 任务
   身份），其余进 `queuedCalls`；槽空后下一次 `advance` 放一个，越权 `settle` 是 no-op +
   审计 `settle_unknown(reason:"queued")`。理由：阶段 3 只打 `waiting` 标记，把串行责任甩给
   启动方；宿主不真扣住队列，nested 准入与费用上限就做不死（上游同数：同时最多 4 个）。
   没有降到 1 串行的原因：上游语义是「最多四个」，减到 1 是不必要的行为差。
3. **constrained sampling 只给声明与能力位**：宿主暴露
   `{type:"grammar",variants:{openai_lark:…}}`（与上游逐字一致）+ 每 run 的
   `capabilities.constrainedSampling`；只有驱动方声明 provider 支持才报 `applied:true`，
   否则普通参数校验。理由：约束解码是 pi-ai/provider 层的事，宿主不能假装 provider 已支持。

**反悔点**：① 若 durable 侧要自己渲染声明段（system 段缓存/差分），让宿主只回
`declared` + schema 数据、`text` 变可选，别两边各渲染一份；② 若上游改并发上限，宿主
`MAX_CONCURRENT_MODEL_CALLS` 跟着改，别让队列语义与上游漂移；③ 若 pi-ai 的 grammar
variant 名不再是 `openai_lark`，先改 `tests/constrained-sampling.mjs` 的上游夹具，再改实现。
## 2026-12-05 · #161 阶段 4：djs 0.3.0 的真实快照在 0.3.1 上**可加载**，拒载要用真拒绝

1. **旧版 fixture 用「上一版官方包跑本仓宿主」造**：`prototype/codemode/host/fixtures/`
   签入 `@earendil-works/djs@0.3.0` 导出的 window0 / window1 两份真实 payload（`make.mjs`
   可逐字重造；宿主版本等于当前锁定时拒绝产出）。这样「升级验收」验的是 djs 的兼容性，
   不是我们自己重写一遍 JSON。
2. **实测：0.3.1 接受 0.3.0 的 snapshot**（格式未变）—— 从同一 idle 点续跑，open call
   的 id/函数/实参逐字相同、`fuelUsed` 连续、续跑结果与同版本新跑一致。所以 §7.1 的
   「优先 loadSnapshot」是**现行**路径，不是待验设计；§7.2 的拒载分支必须用**真的拒载**
   验：截断 payload（完整性闸按截断后重算）与缺失 host 函数（工具面里没有 `tools.echo`）
   都由 djs 以 `kind=misuse` 拒绝，两类在宿主层都映射 `snapshot_rejected`。
3. **fallback 子矩阵落到两处**：宿主侧 `tests/fallback.mjs`（零新副作用 / 同一 idle 点 /
   结果同基线 / output 不重复 / 丢 deliveries 时差异可见）；durable 侧 `c161_w9c_*`
   把拒载挪到**第二个交付窗口之后**，验「后来窗口的 deliveries + 缓冲 output + 未提交
   store 写入」一次性回灌仍然幂等，且 store 只应用一次。
4. **§10.2 的剩余窗口补齐形态**：`w3b`（第二波 execute 中途）、`w7b`（人工审批 = gate
   sleep 在 signal 上，重开后投递 durable signal 才放行）、`w8b`（终态边界**之后**：
   不启动宿主、store 只应用一次）。三条都走统一的六条断言 `assert_window_invariants`。

**反悔点**：① 下次 djs bump 时，若新版本**拒绝** 0.3.0 fixture，这是合法升级结果 —— 把
fixture 留着（不许删）、把 `old-snapshot.mjs` 的期望改成「拒绝 → 重放 → 结果一致」，并在
PR 正文写旧→新与 build 指纹；② `make.mjs` 拒绝用当前锁定版本造 fixture 的闸不许放宽；
③ 内部工具（`pi.codemode.models.*`）与 TS 声明段仍未接生产工具表，别把宿主侧判据当
durable 侧已完成。

## Release 正文用 tag 注释 + `scripts/tag-release.sh`（2026-12-06）

**症状**：v0.1.49–v0.1.51 的 GitHub Release 页面只有一行「musl 静态产物。部署：…」。
对比 pi 的 Release（完整中文清单）就能看出：我们的页面从来不是「发布说明」，只是下载页。

**根因**：`package.yml` 的「发正式 Release」写死了 `--notes "musl 静态产物。部署：…"`，
没有任何地方从提交/PR/tag 生成正文。而这个仓的提交几乎都直接进 `main`（本地 `--no-ff`
合并，AGENTS.md「做完就停」），GitHub 的 `--generate-notes` 只认 PR 标题，对我们没用。

**改为**：
1. `package.yml` 的 Release 正文 = **annotated tag 的注释**（`git tag -l --format='%(contents)'`）
   + 一段固定的部署尾巴（`NOUS_APP_BIN=<产物> scripts/deploy.sh`）。tag 注释为空时退回
   `git log -1` 并打 `::warning::`。`checkout` 加 `fetch-tags: true`（默认 `fetch-depth: 1`
   不拉 tag，`%(contents)` 读不到）。
2. 新增 `scripts/tag-release.sh`：算下一个 patch 版本 → 把 `PREV..HEAD` 的提交按 type 分组
   → 抓 `验证.md` 的验收数字 → 草稿丢 `$EDITOR` → 打 annotated tag。六道闸：工作树干净 /
   在 `main` / 与 `origin/main` 同步 / tag 不存在 / 范围有提交 / 正文非空且占位符已改。

**三个这个仓特有的坑（脚本里都处理了）**：
- **「上一版」不能按版本号最大取**：仓里有 `v2026.11.14`（基线归档 tag）这种看着像版本号的
  杂 tag，`--sort=-v:refname` 会把它排到 `v0.1.51` 前面，推出 `2026.11.15`。改成
  「按 tag 的提交日期倒序，只认 `x.y.z` 形状 + 是 HEAD 祖先的第一个」。
- **版本号三处**：`Cargo.toml` 的 `workspace.package.version`、`plugin-versions.json` 的
  `release`、tag 本身。`verify.sh` 的 0e 判据逐字比对前两者 —— 脚本发现不一致会**警告并
  指出补哪条命令**（`python3 scripts/plugin-versions.py --write-json`），但不改文件。
  （现状：`plugin-versions.json` 的 `release` 还是 0.1.50，`Cargo.toml` 已是 0.1.51，
  下一次 verify 会红 —— 发 v0.1.52 时必须一起补。）
- **一版之间提交太多**（v0.1.44..HEAD 有 363 个）：全列出来就不是发布说明而是 `git log`。
  默认只逐条列 `feat/fix/perf/refactor`，每组超 12 条（`TAG_RELEASE_CAP`）截断 + 报总数，
  `test/docs/chore/style/ci` 只给一行计数；`--full` 全列。

**反悔点**：① 如果以后改成「所有改动走 PR」（仓库没有 branch protection，技术上没阻碍），
可以退回 `--generate-notes` + `.github/release.yml` 按 label 分组，那时删脚本、别两头都开。
② 如果 `plugin-versions.json` 的 `release` 干脆由 CI 生成（`--write-json` 后自动提交），
脚本里那条警告就可以删掉 —— 但别在 CI 里自动提交 tag 内容，那是另一个脆点。
③ 分组函数 `group_of` 依赖提交标题的 `type(scope): subject` 约定；约定变了它会把所有条目
丢进「其它」，那时先改约定文档再改脚本。

## 2026-12 · 删除 scripts/deploy-check.sh（部署后不再跑验收脚本）

**选了什么**：删掉 `scripts/deploy-check.sh`，部署后的验收只留探针
（`GET /v1/device` 带 token 回读 build 号；无/错 token 401）。
`deploy.sh` 里的 `bash -n` 守卫、AGENTS.md / docs/deploy.md / package.yml 的
引用同步清掉；历史记录（坑 / 验证 / 部署记录）按追加式规矩原样保留。

**为什么**：CI（package.yml + verify.yml）已经对每个产物跑过构建、静态 ELF
校验和测试；每次部署再在 j1900 上跑一遍 12 条判据（含真重启、真等待 300 秒、
往线上库塞探针会话）成本高、还占停机窗口。用户拍板：装完探针绿即算部署完成。

**反悔点**：线上出过一次「CI 绿但装上就坏」（比如 unit 改动 / 环境变量 / 库
schema 与产物不匹配）的回归，就把这个脚本从 git 历史里捡回来
（`git log --diff-filter=D -- scripts/deploy-check.sh`），别重写。

## 2026-12 · #170：轮内终态信号选「run 离场补推一帧 snapshot」，不新增事件族

**选了什么**：`pi.live` 的 `run` 被拿掉的那次提交，`SessionObserver` 在这份 publication
自己的帧之后、同一条 SSE 连接上补推一帧 `snapshot`（切点 = 那次提交；
`pi_durable::harness::project::run_left` 判定，批后 `value.run` 非空不解 op）。

**为什么**：票面三选一。选 ①（快照）而不是 ②（`run_end` 新事件）是因为 `snapshot` 是
替换基线，**老客户端本来就处理它**（重连第一帧就是它），`wire.md` 不加事件、Desk 不用
等新版本就能收场；② 要动协议表、`nous-wire` 加变体、客户端逐版本跟进，成本全在下游。
③（心跳）已在 `routes.rs`（15s KeepAlive），且注释行对客户端的「读流 60 秒一帧没有」
看门狗无效 —— 它数的是帧，不是字节。快照在 `advance` 里同步读：发布点在存储锁内、
sqlite 提交之后（`session/mod.rs`「在释放锁之前发布」），`ImportedSource` 每次新开只读
连接 —— 顺序就是落库顺序，不会出现「旧基线盖新增量」。

**反悔点**：① 快照是全量基线，超长会话的补帧可能撞 1MB 未发送硬顶 —— 撞了就断连重连
（行为退回现状，不会更糟）；真嫌大就把 ②（`run_end` 瘦帧）捡起来，`wire.md` 事件表
加一行即可。② 如果以后快照组装变贵（会话树扫描改流式），把补帧挪到 tokio 任务时要
重新论证帧序 —— 现在的「同步读 = 落库顺序」就不成立了。

## 2026-12 · #175：库清单的根与旧单库**迁入** `databases/default/`

**选了什么**：`Data_Databases` 的根是**数据根**（`NOUS_DB` 的上一级，将来由 #176 装配），
清单落 `<root>/databases/manifest.json`，每库目录 `<root>/databases/<dbId>/`。首次启动若
数据根上只有旧单库 `nous.db`（连同 `nous-plugins.db` / `archives/` / `resources/`），
**领养式迁移**：建 `databases/default/`、把这几样原样 `rename` 进去、清单补一行 `default`
（displayName 也是 `default`）。选「迁入新目录」而不是「保留原路径并在清单里指认」：
后者会让清单里出现一个没有目录前缀的 id，`StorageProvider` 就得开一个特例，
未来 Cloudflare DO 那一版更没法照抄。

**只搬不改格式**：`archives/` 的**新路径策略**归 #179，本票只是把旧目录整体挪进
`default/`；`credentials.json` 也一并迁入（父票 #174 的每库目录结构；#103 今天是全局
实现，边界由 #178 改）。**SQLite 的 WAL / 侧车文件（`nous.db-wal` / `-shm` / `-journal`、
`nous-plugins.db-*`）必须跟主库一起搬**：`journal_mode=WAL` 下提交先落 WAL，只搬主库会
把「已提交但未 checkpoint」的事务留在旧根（重启后凭空消失）。顺序是主库 → 它的侧车；
搬一半被 kill -9，下次启动按「根上剩下的那个文件」接着搬（`LEGACY_FILES` 覆盖全部侧车，
侧车只在主库源/目标至少一边在时才搬，孤立侧车不造库）。

**反悔点**：若 #179 决定归档库必须留在数据根（跨库共用一个 `archives/`），迁入的
`default/archives/` 要再搬回去；那时先改 #179 的路径表，再改 `LEGACY_FILES` 一行。
若线上出现「数据根同时是 NAS 挂载点、rename 跨设备失败」，改成「复制 + 原子清单更新 +
标记旧文件待清理」，领养分支要重新签名。

## 2026-12 · #175：清单崩溃对账 —— 清单有目录无 = 摘除，目录有清单无 = 领养

**选了什么**：`Databases::open` 每次对账：

- **清单有、目录没有 → 从清单摘除（幽灵库）并报告**。manifest 是库身份的真相；目录不在
  这台盘上，留着清单只会让每个读口都失败。
- **目录有、清单没有 → 领养进清单**（displayName = id，version = 0）并报告。理由：建库的
  崩溃窗口是「目录已建、清单还没写」—— 多一行清单比丢一份库好。**删除的顺序因此定为
  「先删目录、后改清单」**：kill -9 落在两次写之间时，目录已经没了，清单行按上一条摘除。
- **物理改名**：intent 先落盘（`intents/rename.json`，固定名 —— 用户给的 `requestId`
  不进文件名，天然免疫路径穿越），再目录 `rename`，再改清单，最后删 intent。重启时
  新目录在、清单元 id 还在 → 补完改名；新目录不在 → 当作没改过；两端目录都在 → 异常，
  两边各自成库（不合并、不猜哪边是新的）并报告。
- **清单原子写**：同目录临时文件 → `fsync` → `rename`；重启时清掉残留
  `.manifest.json.tmp-<pid>`。「清单写半截」在盘上只能表现为残留临时文件。

**反悔点**：若「摘除幽灵库」在真实运维里被证明太狠（比如用户把库目录临时挂着没挂上，
一启动就把清单行删了），改成「保留行并标 `state:"missing"`，写操作 409」，读口仍诚实；
那时 `GET /v1/databases` 的回包要加一列，`wire.md` 先改。若一个根上要支持并发改名
（不止一个 intent），固定文件名的 intent 要先改成「一 intent 一文件 + 目录锁」，再谈并行。

## 2026-12 · #175：删库 = 目录整体下线（直接删，不先归档）

**选了什么**：`DELETE /v1/databases/:db` 通过空库 / `force` 闸后**直接
`remove_dir_all` + 摘清单行**，不搬到 `.trash/`、不先复制进 `archives/`。
活会话 / 活任务一律 409（`force` 也不放行）；非空库要 `force`。物理改名的入口是
`PATCH /v1/databases/:db` 的 `id`（与显示名同一套 `version` + `requestId`），
改名与删库都先看宿主报的 `DatabaseUsage`。

**为什么**：删除是不可逆动作，但**前置闸已经保证它不是「误删活数据」**（活会话/任务
在运行时里挡着，非空库要 force）；删除时的归档策略属于 #179（每库 `archives/` 的
世代命名与清理），本票先不造第二套归档格式。`force` 的语义只是「允许删非空库」，
不是「允许删正在跑的库」。

**反悔点**：若用户要求「删库可恢复」，改成先 `rename` 到 `databases/trash/<id>-<at>/`
再摘清单行，并给 trash 加保留期清理；那时 `DELETE` 的回包要加 `trash` 字段，
`wire.md` 与 Desk 一起动。

## 2026-12 · #176：`DatabaseRuntime` 束放 `nous-server`，不放 `data-databases`

**选了什么**：一个库运行起来需要的一切（`Storage` + `Session`（单 owner）+ `Hub` +
读投影 / 写命令 + 本库 `nous-plugins.db`（`TriggerRuntime`）+ `resources/` + 凭证 / 归档 /
stats 路径 + 本库 `AssembledRuntime`（driver 绑本库 Session）+ `host::spawn` 句柄）收拢成
`crates/Nous/Server/src/databases.rs` 的 `DatabaseRuntime`。库清单 / 生命周期仍在
`data-databases`（`Databases` / `StorageProvider`），宿主只消费它们。

**为什么**：束里全是宿主装配物（`Session` / `Hub` / `TriggerRuntime` / `AssembledRuntime` /
`ResourceStore`）。放进 `data-databases` 会让那个插件反依赖 `trigger-core` / `nous-sessions` /
`nous-server`，与「插件不认识 server、`cargo tree` 判据不许反向依赖」的边界直接打架。
`data-databases` 只该知道「库清单 + 怎么开一份 Storage」，不该知道「怎么把它跑起来」。

**反悔点**：若以后要把「每库 runtime 的生命周期（打开 / 关闭 / 迁移 drain）」也搬进
`data-databases`，先把它拆成纯接口（`trait DatabaseRunner`），由 `nous-server` 实现、
`data-databases` 只持有 trait 对象 —— 不要直接把 `Session` / `TriggerRuntime` 塞进插件。

## 2026-12 · #176：打开任一库失败 = 拒绝启动（退出 78），不跳过

**选了什么**：启动时读清单、逐个打开所有库。任一库打开失败 → 进程拒绝启动（`EXIT_REFUSED`
=78，配 unit 的 `RestartPreventExitStatus=78` 停在 failed）。分三种 slug：
- `schema-too-new`：库的 schema 比本代码新（沿用既有理由表）；
- `database-open-failed`：其它打开失败（目录 / 磁盘 / 权限）；
- 上游 v2 副本：给出可操作的 `NOUS_ADOPT_LEGACY` 提示，仍走一般失败（2，与旧行为一致）；
- `duplicate-database`：同一物理目录被两个库 id 指到（见下条）。

**为什么**：半开引擎比不开更难解释 —— 一部分库的后台任务停摆，用户却以为服务整体在跑。
「打开所有库 + 各自 `resume()`」是用户拍板的前提（父票 #174），跳过就等于偷偷降级。

**反悔点**：若线上出现「某库目录临时不可用（NAS 没挂上）就整机起不来」，改成「保留清单行、
标 `state:"missing"`、读写该库 503，其它库照跑」，并把这一条从「拒绝启动」降为「部分可用」；
那时 `GET /v1/databases` 的回包要先加 `state` 列（`wire.md` 先改）。

## 2026-12 · #176：同一物理文件不许被两个 runtime 打开（装配层负向哨兵）

**选了什么**：`main` 打开每个库前，先把它的 `databases/<id>/` 规范化（`canonicalize`）放进
一个内存集合；同一物理目录出现两次（清单里两个 id 指向同一目录，比如符号链接）→
`refuse: duplicate-database`。这是上游 #11497 的「同一份 Storage 只能一个 owner，第二个
owner 会 mint 重号 ID」在装配层的硬闸，不依赖 `Storage::open` 自己报错（SQLite 允许第二个
连接，重号是**逻辑**死法，不报错）。

**为什么**：`pi-durable` 零改动；一个进程可以开多份**不同**的 Storage，但同一份文件只能一个
写 owner。重号只会在跑到一半时以「id 冲突 / 数据串库」暴露，越晚越难查 —— 挡在装配层最便宜。

**反悔点**：若未来库 id 允许指向**同一份** Storage 的别名（例如两个显示视图共享一份物理库），
这条哨兵就要改成「共享同一 runtime / 同一个 `Arc<Session>`」，而不是各自开一份；那时
`map<dbId, Arc<DatabaseRuntime>>` 要允许一个 `DatabaseRuntime` 挂多个 id。

## 2026-12 · #176：dispatcher 一条循环遍历各库；driver / 编目每库一份

**选了什么**：
- **dispatcher**：新增 `nous_dispatcher::run_dispatcher_multi(Vec<Arc<Session>>, …)`，**一条**
  `tokio` 循环、一个常驻 task，每拍对每个库调一次 `arm_next_tick`。`run_dispatcher`（单库）
  保留为 `…_multi(vec![session])` 的薄壳，老调用一字不改。**不按库乘常驻任务。**
- **driver**：每库调一次 `runtime::assemble_for_database(...)`，driver 绑**本库** `Session`
  （`HarnessTurnDriver::with_db`），并把库 id 带进 driver。代价是每库各建一份 `ProviderRegistry`
  / 元素投影（N 很小，典型 1–3）。`AppState` 的全局 `runtime` = 默认库那份。
- **编目 / 扩展运行时**：全局一份（`AppState.models` / `ext` 只装配/暴露默认库那份的语义）。

**为什么**：上游 `runtime::assemble(session)` 产出的 `driver` 与**一条** `Session` 绑定（轮次
写回那条库）——「一套全局 driver + N 条 session」会让轮次写错库，这是方案 B 的核心改造点。
每库一份 driver 是最不容易写错的形态；dispatcher 单循环则是票面硬要求（不得按库乘常驻任务）。

**反悔点**：① 若库数上去后「N 份 provider 注册表 / 元素投影」成为瓶颈（每次都读一遍盘、
解一遍凭证），把 `assemble_in` 拆成「共享 core（provider / tools / 元素投影 / ext）+ 每库
bind(session)」，driver 仍绑本库 Session，只是共享不可变部分。② 若 dispatcher 单循环在某库
`Session` 关闭时**拖停**其它库成为问题（当前实现：任一库关闭即收敛整条循环），改成「摘掉关闭
的库、其余继续」，但那就得按库记录关闭位、而不是 `select_all` 一把收敛。

## 2026-12 · #178：边界表落实现 —— 全局件 vs 每库件（照用户 2026-12-07 确认的表，不重新发明）

**选了什么**：`DatabaseRuntime`/`AppState` 的字段划分逐行照票面边界表落：
- **每库**：`Storage`/`Session`/`Hub`、`nous-plugins.db`（triggers/fires + **模板修订表**）、
  `resources/` 附件、凭证值文件、归档目录。都收在 `DatabaseRuntime`（`paths` / `session` /
  `hub` / `resources` / `triggers` / `stats`）；凭证与归档的路径由 `DatabasePaths::for_id`
  从 `<root>/databases/<id>/` 推出。
- **全局**：模型编目（`AppState.models`）、私库（`presets/skills/prompts/extend` 的 `Sources` /
  `repos`，路径走 `nous_env::*`）、扩展运行时（`AppState.ext` 一份子进程集）、dispatcher
  （`run_dispatcher_multi` 一条循环）。

**为什么**：库 = 一个世界。触发器烧哪个库的会话就在哪个库记账；附件、凭证、归档都是这份
世界的产物，跟着库走才能「删库 = 目录整体下线」。而 provider 配置、共享素材、扩展进程是
**整机**的资源，按库乘只会让配置漂移、进程翻倍。

**判据**：`crates/Nous/Server/tests/multidb_boundaries.rs`（每库/全局字段逐行）、
`multidb_private_lib.rs`（私库全局）、既有 `multidb_isolation.rs`（audit 按库）与
`crates/Trigger/Dispatcher/tests/multi.rs`（dispatcher 单循环）。

**反悔点**：若线上出现「用户希望每个库有独立模型编目 / 独立扩展集」，这两条就从全局翻成每库
（`AppState.models` → 每库 `DatabaseRuntime.models`，`ext` → 每库一份）；翻之前先改 `wire.md`
的 capabilities 面（编目是否带 db 维度），再动装配。

## 2026-12 · #178：`presets::Sources.db` = 本库 `nous-plugins.db`（模板修订表每库）

**选了什么**：模板**私库根**（`Sources.root` / skills / prompts / extensions）是**全局**，但
**修订表**落在 `Sources.db` 指向的那一本 `nous-plugins.db` —— 按票面「模板修订每库」。生产
`main` 把这一份设成**默认库**的 `plugins_db`（`default_runtime.paths.plugins_db`）：全局
presets 管理面（旧路由）写修订都记在默认库这一本；将来 #177 的 per-db presets 路由各自
用本库的 `plugins_db`。

**为什么**：修订是「这份库的模板写入历史」，属于库而非私库内容；而私库内容（git 仓）是整机
共享素材，按库复制会分叉。global admin 只有一个绑定目标，选 default 与「旧路由仍服务 default」
一致。修订表在 `nous-plugins.db`（与 triggers/fires 同一本），不新开文件。

**反悔点**：若模板修订被要求「跟私库一起跨库共享」（一个库改模板，别的库看到同一段历史），
那就把修订表挪进私库仓或单独一本全局库，`Sources.db` 改指全局路径；那时 `presets` 的
`PresetAdmin` 读口要按「全局 vs 每库」分成两条，`wire.md` 的回包加 `scope` 字段。

## 2026-12 · #178：`INFLIGHT` 键 = `(dbId, conversation)`，不是每库一份

**选了什么**：`nous_sessions::turn` 的进程级在飞登记从 `Vec<i64>`（仅会话 id）改成
`Vec<(String, i64)>`（库 id + 会话 id）；`mark_turn_started/finished` / `has_inflight_turn`
都多一个 `db: &str` 参数。宿主循环（每库一个 `HostHandle`）带自己的 `db_id`；旧路由 / 旧
接管入口传默认库 id。

**为什么**：两库可以有同 id 会话（各自 `next_id` 从 1 起）。只按会话 id 记时：库 A 一轮结束
会把全局里的 id 抹掉，库 B 同 id 会话被误判成「没人在跑」→ 宿主唤醒可能再起一条去抢同一份
`pi.generation`（双驱）；反过来 A 在飞会让 B 的到点唤醒被跳过。改成 `(dbId, id)` 最直白
（一个静态表、一个比较键），不引入「每库一个全局变量」那种没法在单进程里安全初始化的形态。

**判据**：`crates/Nous/Sessions/src/turn.rs::inflight_tests::
stopping_database_a_does_not_touch_database_b_with_the_same_id`（库 A 停 7 不影响库 B 的 7）。

**反悔点**：若将来 `dbId` 会被改名（PATCH id 物理 rename），在飞登记里存的是改名前后的哪个 id
要统一 —— 目前 rename 前会 drain（库忙 409），进程内不该有该库的在飞轮次，所以现实现安全；
若允许热改名，`INFLIGHT` 要跟着改写键。

## 2026-12 · #178：凭证值文件按库读，实际读点是 `AppState::elements_data`

**选了什么**：元素凭证值文件从全局 `NOUS_DATA/credentials.json` 改成每库
`databases/<id>/credentials.json`。落点：`element_core::routes::Host::elements_data()` 改为
返回 `AppState::elements_data` —— 它先取 `credentials_data`（`main` 用
`with_credentials_data(default_runtime.paths.dir)` 接成默认库目录），没设时回落
`upstream_data`（旧测试 / 只读装配仍按 `NOUS_DATA`）。`upstream_data`（头像 / 上游镜像）
仍是全局 `NOUS_DATA`，与凭证值文件分家。

**为什么**：#175 的领养式迁移已经把旧的 `credentials.json` 搬进 `databases/default/`；若读点
还指 `NOUS_DATA/credentials.json`，迁移后凭证就**读不到了**（值还在库里那份，但没人读）。
票面要求「凭证路径要真按 `<db>/credentials.json` 用，不是只算出来没人用」——这里把
`DatabasePaths.credentials` 与 `credential_store` 的真实读点接上。

**反悔点**：`elements` 路由仍是全局（旧路由），所以现在读到的是**默认库**那份；#177 出
per-db `elements` 路由时，`elements_data` 要按请求的库解析（`database(id).paths.dir`），否则
非默认库的凭证值仍会落到默认库。判据 `multidb_boundaries.rs::
resources_and_credentials_are_per_database` 已把「`Store::at(dir).path() == <dir>/credentials.json`」
钉住，per-db 路由只需换 dir 来源。
## 2026-12 · #177：路由按库实例化 —— 同一张 Route 表喂「按库 AppState 视图」

**选了什么**：不复制 handler、也不引入「按 `:db` 现场解析 Host」的中间层，而是让
`AppState` 多一个 `for_database(&DatabaseRuntime) -> Arc<AppState>`：把每库字段
（`source`/`commands`/`hub`/`resources`/`triggers`/`stats`/`plugins_db`/`runtime`）换成该库的，
全局件原样复制。`router()` 把**同一张** `per_db_routing_routes()`（sessions/archive/stats/
triggers + 留在宿主的 `messages`）对每个打开的库各挂一份，`State<Arc<AppState>>` 就是「这个库」。
全局件端点（设备/模型/库清单 CRUD/私库/组合/扩展/仓库）只挂一次。

**为什么**：
- handler 签名零改动（`messages` 这种吃 `Arc<AppState>` 的端点自动按库拿到 commands/source/
  driver），不用给插件开 `&AppState` 后门，也不改 161 条端点里任何一条。
- 备选方案都更差：① 把 `{db}` 塞进 axum 路径参数会**污染** handler 的 `Path` 提取器
  （`Path<String>` 在多参数下取错 / 报错）；② 用 task-local 传库 id 要中间件 scope，SSE 流
  在中间件 future 结束后才被 poll，语义脆弱；③ 每库一份手抄路由表 = 第二套真相，必漂。
- **按库视图在启动时只为「已打开的库」各建一份**：符合 #176「启动全开」的口径。

**反悔点**：若未来 `databases_map` 频繁变动（运行期建库立刻可服务），每个请求现造视图会变成
每请求克隆一份 `AppState`（含 `repos` / `models` 等全局件）—— 那时改成 `Arc<DbView>` 缓存、
或让 `AppState` 存「全局件 `Arc` + 库表」两段，按 `dbId` 现解，而不是整份 `AppState` 克隆。

## 2026-12 · #177：别名不是第二套表（同一 handler、同一库解析、逐字节等价）

**选了什么**：旧 `/v1/sessions`、`/v1/stats*`、`/v1/archive*` 等由**同一张**按库 `Route` 表
挂在原路径上实现，绑定 `default` 库（就是宿主 `AppState` 自身；生产里它等于默认库那份 runtime
字段）。scoped 版本把同一张表按 `/v1/databases/<id>` 前缀再挂一份。等价性判据：同一请求打两个
前缀，响应（列表 / entries / SSE 首帧）**逐字节相等**。

**为什么**：别名必须是「薄别名」而不是第二套路由表，否则两套表面迟早漂移。让别名和 scoped
default 共用**同一个 `Arc<AppState>`**，逐字节等价是结构上保证的，不靠人肉对齐。

**反悔点**：若某天需要给「别名」单独加一层（比如旧路径要保留已废弃字段、scoped 路径用新形状），
那就退化成「同一 handler + 请求级差异」，逐字节等价不再成立，这条判据要改成「字段超集」并写进
`wire.md`。

## 2026-12 · #177：`:db` 404 与 503 的分界（不假装空数据）

**选了什么**：没命中任何 scoped 路由的 `/v1/databases/<db>/...` 落到一个 fallback：
- 清单里**没有**这个 id → `404 {"error": …}`（形状与既有 404 一致）；
- 清单里**有**这个 id、但 `databases_map` 里没有它的 runtime（还没 open / 不可用）→
  `503 {"error": …}`，绝不用空会话 / 空统计冒充。

**为什么**：`404` 和 `503` 是两种事实（「没这个库」vs「库在但此刻服务不了」）。混成一种会让
Desk 把「暂时打不开」画成「库没了」。新库经 `POST /v1/databases` 建后要等**重启**（启动全开）
才进 `databases_map`，窗口内打它就是 503 —— 这是如实的「还没打开」，不是丢库。

**反悔点**：若 #178/#179 让「运行期建库即开即用」，503 窗口会消失，这条分界只剩 404；
但 fallback 仍要在（防拼错 id / 防未装配的库）。
## 2026-12 · #179：归档目录按库 —— `databases/<dbId>/archives/`（不跨库共用）

**选了什么**：`archive_dir(db)` 仍按活库路径的父目录推，但口径钉死为
**「活库所在目录的同级 `archives/`」**。多库布局下活库是
`<data root>/databases/<dbId>/nous.db`，于是归档落 `<data root>/databases/<dbId>/archives/`
（= `databases/<dbId>/archives`）。`gen-YYYYMMDD.db` 两个库同日各落各自目录，**不再跨库撞名**。
#175 已把旧数据根上的 `archives/` 整体 `rename` 进 `databases/default/`；本票不改归档格式
（仍是每代一份 `gen-YYYYMMDD.db`），只钉路径策略与清理口径（删库 = 目录整体下线，archives 随之）。

**为什么**：多库若共用一个 `archives/`，`gen-YYYYMMDD.db` 就是同一文件名，次日归档会互相覆盖 /
串库；而且 `GET /v1/archive` 只该看到本库的世代。

**反悔点**：若将来要求「归档可跨库统一浏览 / 跨库打捞」，需要一份**全局**归档索引（而不是
把 archives 搬回数据根）；那时先加索引表/清单，再改 `archive_dir` 的读者，不要退回复用一个目录。

## 2026-12 · #179：`--backup` / `--check` 按库 —— `--database <id>` + `--backup-all` / `--check-all`

**选了什么**：
- CLI 形状二选一取 **`--backup-all`**（而不是让旧 `--backup` 自己猜是文件还是目录）：
  - `--backup <file>`：**旧单库口径不变**（SQLite backup API 写单个 durable 文件；判据与老
    deploy 快照都靠它）。
  - `--backup <dir> --database <id>`：按库整库备份到 `<dir>/<id>/`。
  - `--backup-all <dir>`：按 `<data root>/databases/manifest.json` 逐库整库备份，stdout 每行一个库 id。
  - `--check <file>`：旧单库两行（`quick_check=ok` / `schema=<n>`）不变。
  - `--check --database <id>` / `--check-all`：按库跑，durable 走 `pi_durable::ops::check`、
    plugins 走 `nous_store::presets::quick_check`。
- **整库覆盖**：每库备份 `nous.db` + `nous-plugins.db` + `archives/` + `resources/` +
  `credentials.json`（`resources/`、`archives/`、`credentials.json` 递归原样拷；两份 SQLite
  用各自的原子快照读口，WAL 已提交事务一并带走）。
- **崩溃语义**：每库先写 `dest/.<id>.tmp-<pid>/`，全部写完再 `rename` 成 `dest/<id>/`；
  「写完临时、rename 之前」被 kill -9 只会得到「上一份完整备份」或「不存在」，**绝无半份**。

**为什么**：旧 `--backup` 只备 durable 一个文件，恢复出来没有 plugins（触发器/fires/模板修订）、
没有 archives、没有附件 —— 那不是「整库可恢复」。`--backup-all` 是显式命令，不会让旧
`--backup <file>` 的语义随环境漂移（旧调用/判据一个字不改）。

**反悔点**：若备份要在线（服务不停）跑：现路径对 durable 用 SQLite backup API、对 plugins 用
`VACUUM INTO` 只读快照，本可在线；但 `resources/` 的普通文件复制与在线写有竞态，届时改成
「每库短暂 drain / 快照目录一致点」，或在应用内做带屏障的备份。

## 2026-12 · #179：systemd `NOUS_DB` 语义 —— 父目录=数据根；deploy 按清单备份

**选了什么**：`NOUS_DB` 仍是「**旧单库 durable 文件路径**」（默认 `./nous.db`），但多库后它只
承担两件事：① **它的父目录就是数据根**（含 `databases/` 与 `databases/manifest.json` 的那一级）；
② 首次启动把数据根上的旧 `nous.db` 族领养进 `databases/default/`（#175）。生产 unit 因此保持
`NOUS_DB=/var/lib/nous/nous.db` → 数据根 `/var/lib/nous` → 各库 `/var/lib/nous/databases/<id>/`。
`NOUS_DATA` **不再是数据库根**，只作上游镜像 / 头像 / 凭证根的锚点（值与语义都不动）。

`main.rs` 的数据根推导随之钉为：**`NOUS_DB` 显式给了取它的父目录**；没给则退回 `NOUS_DATA`
（验收 / 测试只设 `NOUS_DATA` 就能把 `databases/` 落到临时目录，不污染 cwd）；都没有 → `.`。
（这修了 #176「`NOUS_DATA` 优先」与 #175「数据根 = `NOUS_DB` 上一级」两处口径打架：线上
unit 同时给了 `NOUS_DB=/var/lib/nous/nous.db` 与 `NOUS_DATA=/var/lib/nous/data`，若按 `NOUS_DATA`
优先，旧库 `/var/lib/nous/nous.db` 会被漏掉、数据库还会落进 `data/` 下。）

deploy 的 `backup_and_manifest` 不再认单 `NOUS_DB`，改按 `<数据根>/databases/manifest.json`
逐库 `--backup-all` + 每库 `--check`；manifest 记 `databases[]`（每库 `durable_sha8/bytes`、
`plugins_sha8/bytes`）。`remote_state` 的「库在不在」也改看清单 / `databases/default/`
（兼容升级前旧 `nous.db`），active-tasks 闸门逐库跑。备份目录从 `nous-<ts>.db` 变成
`nous-<ts>/<id>/…` + `nous-<ts>.json`（prune 按 `nous-*.json` 与 `nous-*Z` 各留两份）。

**为什么**：数据根必须是「旧库所在、`databases/` 所在」的那一级，才能让 #175 的领养式迁移找得到
旧库、让 deploy 的备份/回退按同一份清单走；`NOUS_DATA` 单独管上游/凭证，职责不再混。

**反悔点**：若某天把 `databases/` 挪到别处（例如独立挂载盘），要新增一个**显式**数据根变量
（`NOUS_DATA_ROOT`）并让 deploy 跟着改，而不是再借 `NOUS_DB` / `NOUS_DATA` 的父目录推。

## 2026-12 · #180：建库即开即用 —— 库表 `RwLock` + 请求期派发（scoped 路由不再启动期枚举）

**选了什么**：
- `AppState.databases` 从 `Arc<BTreeMap<…>>` 改成 `Arc<RwLock<BTreeMap<…>>>`（整份换 `Arc`
  也能用，但 `for_database` 造的按库视图只 `clone` 一个 `Arc` 就共享同一张库表 —— 换 `Arc`
  会让每个视图抱一份旧快照）。
- `router()` **不再**对每个打开的库各挂一份 `/v1/databases/<id>/...`，改成**一条真路由**
  `/v1/databases/{db}/{*rest}`（`axum::routing::any`）：请求期解 `:db` → 该库的 `AppState`
  视图 → 把路径还原成 `/v1/<rest>` 交给**同一张**按库 `Route` 表（`Router::oneshot`）。
  `nous-server` 因此多一个 `tower` 依赖，只借 `ServiceExt::oneshot`。
- `Data_Databases::Host` 新增三条钩子 `database_created` / `database_removed` /
  `database_renamed`（默认空实现）。宿主实现 = `AppState::open_database` /
  `close_database`，开库器 `DatabaseOpener`（`nous-server/src/databases.rs`）与启动全开
  共用 `open_core` + `finish` 和**同一份**组装根工厂（`RuntimeFactory`）。

**为什么**：
- #177 留的 503 窗口（建库后要等重启）是缺口：库集合在运行期可变，启动期枚举必然过时。
- 为什么不把 `{db}` 塞进每条路由：那会污染 handler 的 `Path` 提取器（`Path<String>` 在多参数
  下取错/报错），#177 已论证过。
- 为什么用**真路由**而不是 `fallback` 派发：`route_layer` 的认证 / 模块开关只裹匹配到的
  路由；走 `fallback` 就等于把新库的数据面变成未认证入口。

**判据**：`tests/multidb_open_on_create.rs::a_database_created_over_http_is_immediately_routable_and_deletion_unroutes_it`
（建库 201 → 立刻 200；删库 200 → 立刻 404）；`tests/multidb_routing.rs` 的等价性 / 404 / 503
三条照旧（`:db` 负向的分界没变：清单里没有 = 404，清单里有但没打开 = 503）。

**反悔点**：
- 每请求现造一份 `AppState` 视图（clone 全局件）**并**现造一次按库 Route 表（~60 条）。
  scoped 请求量上来时改成缓存 `Arc<AppState>` 视图 + `Router<()>`（库表变更时失效），
  这正是 #177 那条反悔点说的形态。
- `open_database` 开库失败只记日志（清单已落盘，`POST` 仍是 201，随后 scoped 请求 503）。
  若要求「开不起来就不许建」，得给 `Databases::create` 加回滚（删清单行 + 目录），
  那是另一条写路径，别在没有第二写者签字的现在做。
- `close_database` 只把库从**路由表**下线，**不**停本库宿主循环：`host::spawn` 的循环持有
  自己的 `Arc<Session>`，句柄丢了它也活着。删库是「目录整体下线」，旧写者指向的文件已
  unlink。若将来要求「删库即释放写者 / 文件句柄」，要给 `HostHandle` 加取消令牌。

## 2026-12 · #180：kill -9 矩阵按库 —— 归档复印临时件在 `Storage::open` 清掉

**选了什么**：`write_generation` 本来就是「临时文件 `gen-*.db.tmp` → rename 就位」；本票补上
**启动时清残留**：新增 `pi_durable::storage::archive::purge_temps(db)`，在 `Storage::open`
里（拿到单写者之后、读元数据之前）调用，只删 `archives/gen-*.db.tmp`。kill -9 矩阵
（提交中 / SSE 推送中 / 归档复印中 / 清单写入中 / 改名 rename 中）由
`crates/Nous/Server/tests/multidb_kill9.rs` **逐库**跑，手法照 `g160_chaos_*`：崩溃 =
不 `close()` 直接丢内存态。

**为什么**：半截 `gen-*.db.tmp` 不会被 `list()` 看见（扩展名不是 `.db`），所以它不会被当成
一个世代显示；但它会留在盘上，下一次同日归档开始前就是一块脏底。`Storage::open` 是单写者
入口，此刻不可能还有人在写这一库 —— 这是最安全、也最省一条新路径的清理点。

**判据**：`tests/multidb_kill9.rs::kill9_during_archive_copy_leaves_no_half_generation`
（两库各留一个临时件 → 重开后临时件没了、已就位世代还在）。

**反悔点**：若将来归档改成「多进程 / 多写者并发写同一 `archives/`」，按扩展名扫临时件会误删
别人正在写的文件 —— 那时按 pid / 租约挑文件名，而不是按后缀扫。

## 2026-12 · #180：跨库 parent 拒绝在**路由层**判（fork 的 `entryId`）

**选了什么**：`POST /v1/sessions/:id/fork` 带显式 `entryId` 时，handler 先在**本库**的读投影里
确认这条 entry 属于本会话；不在 → 400 `{error}`。`entryId` 省略（= 从最后一条分叉）不做这个
检查。

**为什么**：每库 `next_id` 各自从 1 起，entry id 会重号。durable 的 `fork` 不校验 `at` 存在，
只把数字写进 `parent.at` —— 跨库的 id 会生成一个**两边都解析不出来**的 parent（子会话的
分叉点 / `fork_document_writes` 会静默取错点）。在路由层判一次，durable 的语义
（`fork` 只负责写）不变，也不需要动 kernel 的接口。

**判据**：`tests/multidb_open_on_create.rs::fork_refuses_a_parent_entry_that_does_not_belong_to_this_database`
（本库 entry 10 → 201；本库没有的 4242 → 400）；`tests/multidb_faux_scenario.rs` 里两库的
会话 id / entry id 都不同，才验得出「串库」。

**反悔点**：若将来允许「从已归档 / 已 purge 的旧 entry 分叉」或需要跨库迁移血缘，这条会挡路；
那时把判据改成「本库或本库归档世代里存在」，并把无法解析的父指针显式报错，而不是退回 400。

## 2026-12 · #180：faux 多库场景 —— 场景声明库，先建清单/目录再 open_all

**选了什么**：`scenarios::Scenario` 多一列 `databases: &[&str]`；新增 `multi-db`（`covers: 12`，
不在 §6 的编号表里）声明 `["default", "work"]`。`main` 在 `open_all` **之前**读场景、按声明
建清单 / 目录（`requestId = scenario-<name>-<id>`，幂等：重启重放 200 不建第二份），再逐库
`seed_in(&session, name, db_id)`。每库的会话 id（1 / 2）与 entry id（10-11 / 20-21）都不同。

**为什么**：`scenarios::seed` 只写一条 `Session`；多库场景要 seed 到非 default 库，而
「先建库再开」不能靠重启 —— 场景声明 + 启动期建库是同一件事的两半。会话 id / entry id 逐库
不同是**判据的前提**：两库同 id 的话，「库 A 的会话在库 B 下 404」「跨库 parent 拒绝」根本
分不出串不串库。

**判据**：`tests/multidb_faux_scenario.rs`（场景声明、逐库会话 / entries / SSE 首帧、跨库 404、
SSE 不串库）；`scripts/check-desk.sh` 的多库段用真进程 `NOUS_FAUX_SCENARIO=multi-db` 跑
「建库即开即用 → 非 default 库建会话 → SSE 三帧 → 归档 → 删库」。

**反悔点**：`databases` 这一列是**场景数据**，不是产品配置。若将来要 `NOUS_FAUX_SCENARIO`
支持外部清单（如 `multi-db:work,team`），把这一列换成解析出来的 `Vec<String>`，别在 env 里
再开第二套语法。
