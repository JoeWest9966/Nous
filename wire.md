# wire — 本库的对外契约（宪法）

**这一份是权威版本。** 改契约只改这里；本文件就住在 Nous 仓根。

- 描述的是本库对 Nous 客户端（桌面 / 手机）暴露的 `/v1/*`。
  宿主那层 `__nous/*`（`resolve` / `doc` / `ctx`）随旧面板 2026-11-18 下线，本库不提供。
- 端点分两层：**内核端点**由 `pi-durable` 提供，**领域端点**（归档 / 模板 / 技能 / 提示词 / 机器 / 目录）由 Nous 的服务层提供 —— 但契约只有这一份。
- 字段只写"我们依赖的"；其余一律 `serde_json::Value` 收着透传，不 `deny_unknown_fields`。

---

# 契约正文（自 NousDesk `wire.md` 迁入，2026-11-16）

引擎是 `qrd3wh`（Nous 的 session 块）。这份抄的是**此刻**的协议，
字段是从引擎 `server.js` 和真实消费方 `bjes6b` 里读出来的，不是文档里的。

**这一份会漂。** 引擎加字段是常态。我们只依赖下面「我们依赖」列出来的字段，
其余字段一律 `serde_json::Value` 收着透传，不碰、不 `deny_unknown_fields`。

---

## 通用

### 配置：四条私库路径（#63）

路径解析只有一处真相（`crates/Nous/Env/src/content.rs`），别在各端点里自己
`std::env::var`。**2026-12-08 合仓**：技能 / 提示词 / 扩展不再是三个仓、三个变量，
而是一个内容仓下的三个目录：

| 变量 | 默认值 | 指向 |
|---|---|---|
| `NOUS_LIBRARY` | `/opt/Nous-Library` | 内容仓根（一个 git 仓） |
| ↳ `Skill/` | | 技能条目（`SKILL.md` + `nous.json`；上游订阅表 `Skill/sources.json`） |
| ↳ `Prompt/` | | 提示词条目（`PROMPT.md` + `nous.json` + `settings.json`） |
| ↳ `Extension/` | | 自研扩展源码（`index.js` + `nous.json`） |
| `NOUS_PRESETS` | `/opt/Nous-Template` | 模板条目（#60 的数据根；不得写死别的目录，**不并入内容仓**） |

- 三个旧变量 `NOUS_SKILLS` / `NOUS_PROMPTS` / `NOUS_EXTEND` **已删除**，不做双名兼容。
- 目录名可被内容仓根的 `library.json`（`kinds.<key>.dir`）覆盖；读不到就用内置默认。
- 内部数据（上游镜像 / 头像 / 凭证 / 变体表 / 扩展垃圾站）在 `NOUS_DATA`，**不进内容仓**。

- 会话 id 是 **数字**（不是字符串）。`GET /v1/sessions/:id/...` 里的 `:id` 是数字。
- 列表里 `busy` 是 `"queued" | "running" | <task state kind> | null`，不是布尔。
- 错误形状统一 `{ error: string }`，状态码跟着语义走（400 / 404 / 409 / 500…）。

## 我们用到的端点

### 调度节拍（#73）

生产进程在 app 装配处起一条常驻节拍：默认 60s 一拍，每拍写一条 durable tick 记录；
`scheduler.lastTickAt` 从库里的 tick 记录读，不从内存读。测试可用
`NOUS_DISPATCHER_INTERVAL_MS` 缩短间隔（默认 60000，毫秒），不改产品默认值。
进程退出时节拍任务随 Tokio runtime 收敛，不留下孤儿 tick。

### 接管旋钮（#122，只给验收）

启动扫描接管断点（`#113`）的两个旋钮可在 env 里注入，**只由装配根读一次**
（`crates/Nous/Server/src/takeover.rs`，kernel 不读 env），缺省就是产品语义：

| env | 默认 | 作用 |
| --- | --- | --- |
| `NOUS_TAKEOVER_WINDOW_MS` | `600000`（10 分钟） | 断点「死了多久」超过它 → 定稿 `abandoned`，不再续写 |
| `NOUS_TAKEOVER_MAX_ATTEMPTS` | `3` | 同一会话最多接管几次（含第一次） |

**它们不是产品旋钮**：用户侧没有这两个配置项，客户端也不许读（理由与反悔点见
`docs/decisions.md` 2026-12-01 条）。`deploy-check.sh` 判据 16 靠窗口那个把「重启」落进
窗口里 —— provider thinking 几分钟时，等正文会把重启推到 10 分钟之外，引擎按设计把断点
定稿成 `abandoned`，判据就会假红。非默认值会在启动日志里打一行
`nous-server: 接管窗口 NOUS_TAKEOVER_WINDOW_MS=…（验收旋钮；默认 600000）`。

### 附件（#123：`/v1/resources*`）

附件是**被消息引用的一次性字节**（Desk 把长粘贴转成 `resource #r-12` 写进正文）。内核只负责
收下、存住、按 id 取回；**消息格式不变**（`pi.user` 的语义不改，引用是一段普通正文）。

- `POST /v1/resources?name=<原文件名>` —— 请求体是**裸字节**，`content-type` 记成 mime。
  ``name`` 走 query（不做 multipart：桌面端发裸字节少一层解析，名字里的逗号也不用转义）。
  回 `201`，五个字段：`id`（`r-<n>`，盘上单调序号，**重启后不回退**）、`name`（原名原样）、
  `bytes`（字节数）、`sha256`（正文的十六进制摘要）、`createdAt`（毫秒）。
- `GET /v1/resources/{id}` —— 元数据，比上传回包多一个 `mime`（下载要用，引用不需要）。
- `GET /v1/resources/{id}/content` —— 正文原样，`content-type` 用存下来的 mime。

**边界**（都是「拒绝就拒绝」，不静默处理）：单文件上限 10 MB、盘上总量上限 512 MB、
最多 5000 件 —— 超了回 `413` 与 `{error}`；`name` 含 `/`、`\`、控制字符、空串，或整名是
`.` / `..` → `400`，**不静默改名**，盘上一个字节都不落。`a..b.log` 这类名字里的点不是
路径穿越，照常收。进程没装配存储（只读装配 / 没有 `NOUS_DATA`）→ `503`，不假装成功。

**名字不是唯一键**：附件按 `id` 寻址，`name` 只是回显给人的元数据。同名上传两次会拿到两个
不同的 `r-<n>`，这不是冲突，也不回 400 —— 票面「名字冲突必须拒」指路径穿越/静默改名这类
会撞盘上路径的情况；这里盘上路径只由 id 决定，名字不参与寻址。

**能力位**：`GET /v1/capabilities` 多一个 `resources` 对象，里面是 `upload` 布尔的真假 ——
只有真的装配了存储才是真（与 `resumeOrphans` 同一口径：问的是**这个进程**，不是这个发行版）。
老客户端忽略这个加法键。

## 幂等回执的提交边界（review #10）

`requestId` 的回执必须与它描述的变更在**同一提交 / 同一临界区**：
- 库上（trigger PATCH）：定义变更与 receipt 行同一 `BEGIN IMMEDIATE`；回执写失败 → 整批回滚，`version` 不涨。
- 盘上（combos PATCH）：回执先原子写就位，再改 `preset.json`；后者失败 → 删回执，盘面不变。

**选定语义：重放回第一次回执；若第一次整体失败，则盘/库未变，重放当作全新请求执行。**
不许出现「变更落了、回执没落 → 重放 412」或「回执落了、变更没落 → 重放假成功」。
反悔点见 `docs/decisions.md` 2026-11-24 条。

### PATCH /v1/triggers/{code}

#73：改触发器自己的 `schedule` / `params` / `enabled`。`code` 是不可变 slug（`nous-store`
的库级触发器挡着），请求体里出现 `code` 就 400。

- body 是逐键覆盖的稀疏对象：出现的键才改，未出现的键不动。`schedule` 是五段 cron 字符串
  或 `null`（取消定时），`params` 是字符串/数字/布尔组成的对象，`enabled` 是布尔。
  `schedule`/`params` 归 `spec` 管，`enabled` 是触发器行上的列，不是 `spec` 里的一个键。
- `version` 是触发器行上的 ETag（整数），改动一次加 1；请求体必带当前 `version`（字符串
  形式也认），不匹配 → 412。请求另带 `If-Match` 时，它也必须和 `version` 一致。
  回包是改后的生效定义 + 新 `version`。
- `requestId` 是可选幂等锚：重放回第一次回执，`version` 不涨、库不再改。回包里的
  `definition` 是从库里读回的生效值，不是把请求体原样吐回来。
- 不存在 / 已墓碑的 `code` → 404；坏 body（未知键、错类型、坏 cron、空对象、改 `code`）→ 400。

### 触发器管理面（#80：trigger-catalog）

`PATCH /v1/triggers/{code}` 见上（#73，本票不重做）。#80 补新建 / 整份改定义 / 归档 / 捞回 / 真删 / 类别。
实现在 `Trigger_Core` 插件（`crates/Trigger/Core`，模块全名 `Trigger_Core`；
搬家票之前写作「`nous-server` 的 `triggers` 面」），定义与账仍只在 `nous-store` 的
`triggers` / `fires` 两张表；协议形状与状态码一个字没变。不新增数据目录、不另开写通道。

| 方法 + 路径 | 语义 |
|---|---|
| `POST /v1/triggers` | 新建。201 回 `{code, name, category, spec, version, enabled, definition}`。 |
| `PUT /v1/triggers/{code}` | 整份改定义：稀疏覆盖 `schedule` / `on` / `params` / `session` / `enabled`。 |
| `POST /v1/triggers/{code}/archive` | 归档墓碑；账不动。回 `{code, archivedAt}`。 |
| `POST /v1/triggers/{code}/restore` | 抹掉归档墓碑；回 `{code, restoredAt}`。 |
| `POST /v1/triggers/{code}/purge` | 真删：先归档才能 purge。回 `{code, purgedAt, fires}`（`fires` 是删掉的账行数）。 |
| `GET /v1/triggers/categories` | 类别词表：`{categories: [...]}`（词表 ∪ 在用的，排序）。 |
| `POST /v1/triggers/category` | body `{code, category}`；`null` 清除。回 `{code, category}`。 |

- `code` 必须匹配 `^[a-z][a-z0-9_]{2,63}$`，且创建后不可变。**写死**：改端点（PUT）
  body 里出现 `code` 键一律 **400**（不是忽略）—— 静默忽略会让人以为改名成功。
  POST 用 body 的 `code` 建、路径不带 `code`；重名 / 墓碑占用的 `code` 回 409。
- `schedule` 是五段 cron（`分 时 日 月 周`，数字或 `*` / `*/n`）或 `null`。`on` 是 `null`
  或 `kind` / `kind:ref` 形式的 slug（`kind ∈ cron|clock|event|agent|human|ext`）。
  **发布闸**：两者在写入时校验，坏定义 → 400 且库里一行都不写（负向哨兵见票面判据 4）。
- `params` 是字符串 / 数字 / 布尔组成的对象；`session`（整数字节 id 或 `null`）是落点简写，
  `null` = 新会话；也接受显式 `target: {kind:"new"|"conversation", id?}`。两者同时出现 → 400。
- PUT 是**逐键覆盖**：出现的键才改，未出现的键不动；显式 `null` 能清掉 `schedule` / `on` /
  `session`。`version` 是 ETag：出现必须与当前一致（不一致 412），每次有效写入 +1。
  改定义 / 归档 / 捞回 / 真删都由 `version` 守着；归档与捞回不改 `version`（ETag 只描述定义）。
- `GET /v1/triggers` 的 `triggers[]` **不含**已归档 / 已真删的触发器，但 `fires` 账仍在；
  每条多一个 `category`（字符串或 `null`）。archive → restore → 原样回来。
  每条还带 `templateRef` / `firesAllowedBy`（#117，与 `GET /v1/trigger-projects` 同一份取法，
  见「触发器工程面」末的「引用面」）。
- **purge 的账怎么处理（拍板）**：真删该 `code` 的**全部 `fires` 行**（账随触发器一起销毁，
  不留在孤儿表里），触发器行留墓碑并带 `purgedAt`，`code` 永不复用；对已真删的行再 purge → 409。
  未归档先 purge → 409（与会话归档同规矩）。这与会话「撕原件」不同：会话的 gen 复印件是
  独立文件，触发器的定义只有 `triggers` 一行，留行只为占住 `code`。
- 类别词表是字符串数组，**没有 id**。`POST category` 给一个触发器挂单值类别；类别不在词表里
  时自动登记（与 skills 的「词表 ∪ 在用」同规矩），`null` 只清该行的挂值、不删词表条目。

### POST /v1/triggers/{code}/fire（#57 出生，#114 补 body）

手动点火（actor 从 token 派生，#50 之前是 `system:local`）。body **可省略**；
给了就是这次点火要落账的假事件与参数，两个键：`event` 是事件对象（类型字段的取值见下面
「SSE」那节的「事件类型」表；假事件用哪个 slug 由调用方定，例如 `git.push`），`params` 是参数对象。

- `event` / `params` 都是任意 JSON，原样序列化成一行 JSON 落账本的两列（#114）；
  缺省 / `null` = 这次没有。其它未知键忽略（传输层不 `deny_unknown_fields`）。
- 回包是点火结果：`{status: "fired", session, submission, entry}` /
  `{status: "already_fired"}` / `{status: "skipped"}` / `{status: "denied", slug}` /
  `{status: "template_missing_orphaned"}`。不存在的 `code` → **404**；没装配触发器运行时 → 409。

### GET /v1/triggers/{code}/fires（#58 出生，#114 补排障三样）

一个触发器的点火账，**时间倒序**（`fire_at` 降序）。路径没新增，形状只做扩展。

查询参数：`limit`（默认 50，上限 1000）与 `since`（#114）。`since` 是 `fire_at` 的**严格上界**
（只回比它更早的账）—— 翻更早的账靠它，不靠 offset：翻页期间账本还在长，offset 会让第二页
漏行或重复。两页因此不可能重叠。缺省 `since` == 老端点的 `limit` 语义。

回包三件：

- `code`：原样回路径里的 slug。
- `counts`：#114 并进来的四格统计（成 / 跳过 / 坏 / 跑着），与 `GET /v1/triggers` 的
  `counts` **同一份 `GROUP BY state`**。它永远是**整个账本**的，不随 `limit` / `since` 缩水 ——
  否则「共 N 条」会跟着翻页变，读的人没法判断翻到头了没有。
- `fires`：一页账行，时间倒序。

每条账行在 #58 的 `fireAt` / `state` / `requestId` / `note` 之外多四个键（#114）：

- `firedBy` —— **谁敲的**，actor 的 id 原样（`webhook:github` / `tick:09:00` / 用户 id）。
  不拼 `kind:id`：kind 的三值语义记在 durable 的 entry 上，账本再拼一份就是第二份真相。
- `event` —— 点火事件的**短标签**（`git.push`，或 `{"kind":"event","ref":"git.push"}` 这种
  一行 JSON）。它是「哪一类事件」，不是 payload —— 大的东西走 `params`，这样 4KB 上限
  才有明确的适用对象。定时点火是 `null`。
- `params` —— 收到的参数 JSON 原文。**落库前截到 4KB**（超了砍尾巴、不改写正文）——
  一条大 webhook 的 body 能有几百 KB，账本是排障用的索引，不是请求体存档。
- `paramsTruncated` —— 恒在的布尔：`event` / `params` **任一**落库时被砍过（两列各有各的
  4KB 上限）。**`false` 不等于「没参数」**，那看 `params` 是不是 `null`。

**老账**（补列之前写下的行）：`firedBy` / `event` / `params` 都是 `null`，`paramsTruncated` 是
`false`。不回填、不报错 —— 老账就当没记，从 #114 起记全。

不存在的 `code` → **404**（不许空 200），错误形状还是 `{error}`。

### 触发器工程面（#95：trigger-projects）

> 语义备忘（j1900 真机验过）：`repo.dirty` 只说**工作树**脏（含未跟踪）；`ahead` 是
> 「提交了没推」，两者不混。`tracked` 看 HEAD 里有没有这个项目的文件。发布是幂等的：
> 没有新改动时回 `committed:false`（200），不报 422。`git` 身份由内核注入
> （`nous` / `nous@nous.local`），服务账号不需要 `~/.gitconfig`；push 失败回
> `pushed:false` + `pushError`，本地提交保留。

**和上面那层不是一回事。** `/v1/triggers` 是「库里一行定义 + 调度 + 点火账」；
`/v1/trigger-projects` 是 **n8qkkj 的宿主**：盘上一个触发器 = 一个独立 cargo 项目，
有 `nous.json` / `Cargo.toml` / `src/main.rs`，能编译、能发布、能归档。两层共用同一个
地址和 token，路径分开，互不改写对方的数据。

- 数据根：`NOUS_TRIGGERS`，默认 `/opt/Nous-Trigger`（必须是 git 工作树）。目录形状：
  `<root>/<name>/…`、`<root>/categories.json`、`<root>/index.json`、`<root>/.archive/<name>/`。
- 文件读写 / etag / git / 归档三代全部走 `nous-repo`（唯一 git 进程面），这一层只做翻译。

| 方法 + 路径 | 语义 |
|---|---|
| `GET /v1/trigger-projects` | 清单：`{triggers, repo, categories, archived}`。坏清单不 500，进 `error` 字段。每条还带正向引用面两格 `templateRef` / `firesAllowedBy`（#117，见下）。 |
| `GET /v1/trigger-projects/files?name=` | 项目文件清单（路径相对项目目录），带 size / changed / added / removed。 |
| `GET /v1/trigger-projects/file?name=&path=` | 正文 + `etag` + `base`（HEAD 版本，未跟踪为 null）。 |
| `PUT /v1/trigger-projects/file` | 保存：body `{name, path, text, base}`；`base` 是上次的 etag，不符 → **409**，不落盘。 |
| `POST /v1/trigger-projects/create` | body `{name, summary, category[]}`；生成骨架，**不提交**（建完是「未发布」）。 |
| `POST /v1/trigger-projects/publish` | 五步同步长请求；成功 200，失败 **422 + `stage`**（`check`/`build`/`index`/`commit`）；同名触发器正在发布 → **409 + `stage:"lock"`**（#109）。 |
| `POST /v1/trigger-projects/validate` | 草稿清单校验（#115）：body `{name, manifest}`，`manifest` 是**没保存**的 `nous.json`（对象，或它的原文 JSON 字符串——给原文才数得出行号）。回 `{ok, issues:[{field, problem, line}]}`，**一次回全部问题**，`line` 是草稿文本里的行号（1 起；缺字段退到它所属对象那一行）。**`manifest` 传对象（不是原文 JSON 字符串）时 `line` 恒为 1**：没有原文就数不出行号，不假装知道；要真行号就传原文。`manifest` 不是对象 → 400。**不读盘、不碰 git、不编译**（毫秒级），判据与 `publish` 同一份（`nous_repo::manifest_issues`）。 |
| `GET /v1/trigger-projects/history?name=` | 发布历史：`{history:[{version, commit, time, summary}]}`，新在前。来源是 git log 碰过该项目目录的提交，`version`/`summary` 取那一版提交里的 `nous.json`；**不另建 journal**。 |
| `GET /v1/trigger-projects/{name}/preflight` | **发布前**的影响面（#117）：`{name, affected:[{combo, params, reason}]}`。比的是 HEAD 里那一版 `nous.json`（已发布）与盘上草稿（这次要发的）：`affected` 说这次参数变化会把哪些组合弄坏。`affected` 为空 = 没人坏；组合根没装配 → `null`（判不了 ≠ 没人坏）。工程不存在 → 404；清单读不出来 / `params` 不是数组 → 400。**只读**：不编译、不碰 git 写面、不提交。 |
| `POST /v1/trigger-projects/rollback` | body 三件 `name` / `toVersion` / `requestId`；`git checkout <commit> -- <name>/` 后走**同一段**发布，回 `TriggerPublish` 同形状 `{committed, pushed, pushError, head, branch, ahead}`，**外加 `affected`**（#117，与 `/preflight` 同一份判据：盘上的声明对比目标版本那份）。`toVersion` 不存在 → **404**；同名触发器正在发布 → **409 + `stage:"lock"`**（不锁别的名字 / 别的仓）。`requestId` 必填，同锚重放回第一次的回执、不落第二条提交。**不**重排 `order.json`、**不**动 `categories.json`。 |
| `POST /v1/trigger-projects/test` | 沙箱试跑：body `{name, event, params}`，`event` 是任意 JSON（引擎事件总线的那个事件对象，类型字段见「SSE」那节的「事件类型」表），`params` 是名→标量。回六格：`ok` / `exitCode` / `stdout` / `stderr` / `result` / `elapsedMs`。**跑工作区版**（不是 HEAD）：项目目录（属于 cargo workspace 时是整个 workspace 的必要部分，跳过 `target`/`.git`/隐藏项）复制到临时目录再 `cargo run`，`{event, params}` 以一行 JSON 走 stdin。**不落盘 · 不提交 · 不开会话 · 不写 inbox**（`NOUS_DB` / `NOUS_PLUGINS_DB` 指向一次性临时目录，跑完连目录删）。`ok` = 退出码为零，`result` = stdout 最后一行的 JSON（没有则 `null`），`stderr`/`exitCode` 原样透出。超时上限 60s（超时也回 200 + `ok:false`，`stderr` 说明原因）。`params` 值不是标量 → **400**；trigger 不存在 → **404**；同名触发器正在发布（publish/rollback 进行中）→ **409 + `stage:"lock"`**（共用发布锁）。注入给产物的环境变量（**契约的一部分**）：`NOUS_TRIGGER_SANDBOX=1`（知道自己跑在试跑里）、`NOUS_TRIGGER_SCRATCH=<一次性沙箱目录>`（可写的临时落点，跑完删）、`NOUS_DB` / `NOUS_PLUGINS_DB`（指到同一临时目录）。 |
| `POST /v1/trigger-projects/archive` | `git mv` 进 `.archive/`，提交 + 推送。 |
| `POST /v1/trigger-projects/restore` | 从 `.archive/` 搬回，提交 + 推送。 |
| `POST /v1/trigger-projects/purge` | 真删备份；**先归档才能 purge**，否则 404。 |
| `GET /v1/trigger-projects/categories` | 词表：`{categories: [...]}`（`categories.json`，两种历史写法都认）。 |
| `POST /v1/trigger-projects/categories` | body `{op: add|rename|remove, name, to?}`；改词表并重写各 `nous.json`，**不提交**。 |
| `POST /v1/trigger-projects/category` | body `{name, category[]}`；给一条挂类别，回 `{catalog, categories}`。 |
| `GET /v1/trigger-projects/order` | 生效顺序：`{order: [name...]}`。表里认得且盘上还在的按表排，其余按名字补在后面；`order.json` 坏了当没排过，不 500。 |
| `PUT /v1/trigger-projects/order` | body `{order[]}`；整段写 `<root>/order.json`（`{"v":1,"order":[...]}`）。不认的名字丢掉、漏掉的按名字补在后面，**不提交**（等 sync/publish）。语义照 `/v1/presets/:section/order`。 |
| `POST /v1/trigger-projects/sync` | 只提交词表 / 清单（`categories.json`、`index.json`、各 `nous.json`），不碰 `.rs`。 |

- **试跑 ≠ 发布**：`POST test` 只跑一遍工作区版给 stdout/stderr/退出码，不编译到 `index.json`、不提交；
  它和发布共用同一把锁（同名互斥），因为它俩碰的是同一份源码与 `target/`。
- **保存 ≠ 发布**：`PUT file` 只落盘；`POST publish` 才
  `cargo check → cargo build → index.json → commit（只 add 这一个项目 + index.json）→ push`。
  构建在系统临时目录（`${TMPDIR}/nous-trigger-build/<name>`），`target/` 永不进提交。
- **历史 = 提交的投影，不是账本**：`history` 每个提交一条（没换 version 的提交也出现）；
  回滚不是 `git revert`，是把旧版源码 checkout 落盘后再正常发布一次，所以历史里多一条
  新提交，而不是抵消旧提交。排序 / 类别是面数据，与内容版本两码事，回滚不碰。
- 发布失败停在出错那一步：422 `{error, stage}`，后面的步骤不跑、不提交。push 被拒时提交已在本地，
  回包 `pushed:false` + `pushError`，客户端提示「拉一下再点一次」。
- **同名发布互斥**（#109）：同一个 `name` 同时只允许一次发布（含回滚），进行中再发（publish 或 rollback 都一样）→ **409**
  `{error: "触发器正在发布：<name>", stage: "lock"}` —— `stage` 与 422 那套是同一个词表，多一个
  `lock`，客户端不用给「现在不行」单开分支。锁是引擎进程内的一把（重启自然清零，不持久化），
  粒度是 `name`：不同触发器、不同私库互不挡。成功 / 没有改动 / 各 stage 失败 / panic 四条路径
  都会释放，所以失败后立刻重试不会 409。**客户端拿 409 的语义是「现在别动，等第一次回包」，
  不要重试**；回包不是幂等回执，别当第一次的结果用（回滚那条有 `requestId` 锚，发布没有）。
- 每一步 cargo 进/出各写一行日志（`nous-trigger: 发布 <name> → cargo check 开始 / 通过（Ns）`），
  部署侧 `journalctl -u nous-app` 能看进度；日志不属于回包契约。
- 名字 `^[a-z][a-z0-9._-]{2,63}$`，目录名 = `nous.json.name` = 二进制名，**建完不可变**；
  目录 / 归档里已有同名 → 409，`code` 永不复用。
- 发布闸（`nous-repo` 的 `validate_manifest`）：`name/version/summary` 非空、`name` 等于目录名、
  `category` 是字符串数组、`params[].type ∈ epoch|number|string|text|boolean|select`、
  `select` 必须有非空 `options`、`params[].default` 与 `type` 同型、顶层不许有不认识的键、
  `Cargo.toml` 与 `src/main.rs` 存在。坏清单在清单里标 `error`，不挡列表。
  判据本体是 `nous_repo::manifest_issues`（一次算**全部**问题，每条带草稿行号）；发布闸只取第一句，
  `POST /v1/trigger-projects/validate` 取全部 —— 两处同一份，编辑器说行发布就必须行（#115）。
- 三层阶梯：**validate**（毫秒，清单层，不编译）→ **test**（秒级，沙箱试跑，#108）→
  **publish**（分钟级，cargo check + build + 提交）。编译诊断不进 validate：`cargo check` 10–90s，
  付不起「保存前」的延迟。
- **引用面（#117）**：发布和回滚都是**制造坏参数**的时刻，所以两处都要先说影响面。
  - 正向：`GET /v1/trigger-projects` 每条 + `GET /v1/triggers` 每条的 `templateRef`
    （`{kind:"preset", ref}`，读不出来是 `null`）与 `firesAllowedBy`（`["system:cron", "human:joe"]`，
    顺序即定义里的顺序，缺字段是 `[]`）。两处同一份取法（触发器插件里的一个函数）。
  - 反向：**不新增「谁钉着我」的端点** —— 拿既有 `GET /v1/combos/Ultimate-Template` 的
    `combos[]` 按 `trigger == code` 过滤，纯投影、不缓存。`preflight` / `rollback` 的 `affected`
    就是这么算的（`combo` / `params` 原样回传 / `reason` 是人话），判据本体只有一处
    （`crates/Trigger/Core/src/affected.rs`），不许写第二份。
  - `affected` 只报**这次变化**弄坏的：组合传的某个参数两边都没声明，是它本来就有的毛病
    （组合页的 `problem` 会显形），不算在这次头上。

### GET /v1/sessions

会话**树**（不是列表）。返回 `{ items: [...] }`，**新的在前**。

我们依赖：`id` `name` `parent` `model` `thinkingLevel` `readOnly` `busy` `updatedAt` `last` `archived`。

字段形状以 `crates/Nous/Server/tests/endpoints.rs::get_sessions_returns_the_wire_shape_newest_first` 为准（本文件只索引端点与约束）。

- `archived` 是**归档墓碑**，`null` = 没归档过（捞回之后也回到 `null`），对象 = `{at, gen, purged}`，
  `at` 是 epoch **毫秒**。老引擎整个字段缺席时也是 `null` —— 别当布尔用，也别拿它判断
  「这一行要不要显示」（那个由引擎默认藏掉，见下面 `archive`）。

- `updatedAt` 是这条会话**最后一次落库**的时刻，epoch **毫秒**，可能是 `null`。
  `null` 不是 bug：引擎只记「自己看着它写的那些」，重启前的老会话就是空的 ——
  显示相对年龄（5m / 3h / 2d）就用它，**别用 `last.id` 假装时间**，也别拿文件 mtime 冒充
  （拷贝一份盘会让每条会话都变成「刚刚」）。

- `parent != null` = 这是一条 **fork 分支**。bjes6b 手机端把它全滤掉，只认主线。
  桌面端要不要显示分支是产品决定，别在客户端里猜 —— 真要做 fork 走 `POST /v1/sessions/:id/fork`。
- `last` 是最后一条 entry 的摘要（`{id, kind, text}`），用来画列表预览。它可能为 null。
- `name` 是会话名，**可能是空串 `""`** —— 含义是「这条会话从没被命名过」，不是错误。
  **本库不生成默认名**，没有「对话 44」这种东西：目录里没这个名字就是 `""`。
  要显示占位就客户端自己拼（「对话 12」），**别把占位写回库里** —— 写回等于把「没命名」
  变成「命名为『对话 12』」，改名历史从此脏掉。
  这是本库与旧引擎的**故意差别**（旧 `qrd3wh` 会给「对话 N」），依据见 `docs/fixture-map.md`：
  fixture 的 `names` 覆盖全部 189 条活会话，`""` 只出现在建了没命名那一段。
- `skills` / `template` / `thinkingLevels` / `extensions` 是**生效值**，不是请求值 —— 拿来画勾，
  别自己猜。引擎改这些字段，列表预览不受影响，只有详情面板受影响。

### GET /v1/stats/usage?from=&to=&group_by=day|model|conversation

用量与账本。`totals` 与 `rows[]` 的四元组完全相同：`totalTokens` / `costTotal` /
`requests` / `errors`；额外 `rows[].key`（桶名）与 `rows[].label`（可直接上屏）。
**值来自每会话一份的 `pi.usage` 文档**（spec §8.6，见「用量文档 `pi.usage`」），不是从 entry 现算。
`group_by=day` 用 UTC 日期 `YYYY-MM-DD`（按**记录这笔花费的提交**里 entry 的 `model[].timestamp`
归桶）；`model` 用 `provider/<modelId>`（文档的桶键：assistant 消息的 `provider` + `modelId`，
只有 `model` 字段的方言就取它；工具的花费没有模型身份，归 `unknown`）；
`conversation` 用会话 id 字符串。
- `from` / `to` 都是 **epoch 毫秒**，闭开区间 `[from, to)` —— `from` 命中、`to` 不命中。
  缺省 `from` = 全量起点、缺省 `to` = 全量终点；**没有提交时间戳的变更**（只可能来自没带时间戳
  entry 的提交）不进任何桶、也不进 totals。
- `requests` 计文档 `models` 桶有内容的变更（一次模型请求一条；压缩摘要那笔没有 entry 也算），
  `errors` 计 `model[].stopReason == "error"` 的 assistant entry（文档不记请求结局）。
- 只聚合 durable 库里现存的文档；归档/fixture 副本不在内。只读，无分页。

### GET /v1/stats/tasks

任务计数：`{byState, active}`。`byState` 的键全集是 `pending` / `running` / `waiting` /
`sleeping` / `completing` / `terminal`，值从 `tasks` 表 `GROUP BY status` 现算（与 triggers 的
`counts` 同规矩，**不许内存计数器**）；`active = byState` 中除 `terminal` 外之和。

### GET /v1/stats/db

两个库各一份读数：`{ durable: {...}, plugins: {...} }`，每份含 `bytes`（主文件长度）、
`rows`（关键表计数对象）、`quickCheck`（`"ok"` 或诊断串）、`schema`（整数版本）。
durable 这一份与 `nous-app --check` 共用 `pi_durable::ops::check` 的读口；
plugins 这一份与 `nous-app --check` 之后那条插件库检查共用 `Store` 的只读读口。
`nous-plugins.db` 不存在时按空插件库读（schema/rows 为 0），不 404/500。

### GET /v1/stats/overview

数据监控室「解剖」屏：durable 库的一整份 X 光片。字段族与 TS 面板 `d6s4v1/api/overview` 对齐：

- 库身份：库文件名与路径。
- 文件：主文件 + `-wal` / `-shm` 旁件的字节与 mtime。
- pragma 读数：页大小、页数、freelist、日志模式、schema 版本（取 `durable_schema.version`）。
- 字节账：主库 / WAL / SHM 各占多少，空闲页、已用页、落盘总量。
- 表行数：`sqlite_master` 里所有非 `sqlite_` 表，表名 → 行数。
- 表账：每表的字节、页数、行数；字节 / 页数来自 `dbstat`（**真页数**），按字节降序。
- 索引账：每索引的字节、页数、所属表（`dbstat` + `sqlite_master`）。
- 条目分布：按 `json_extract(record,'$.kind')` 分组的条数与字节。
- 完整性：是否跑过、是否 ok、消息（库 < 64 MiB 才跑 `PRAGMA integrity_check`）。
- 提示：WAL 大 / 空闲页多 / schema 旧，人读的一句话。
- `dbstat` 可用性：不可用时表账的字节 / 页数为 0，并带一句原因。

只读：不建索引、不 VACUUM、不写库。

### GET /v1/stats/conversations

数据监控室「会话树」屏：总数、每会话一行、一份合计。每会话给的是会话 id、所属会话与任务、
entry 条数、tokens 与 cost、工具调用数、用过的模型集合、首末时间、标题。

`tokens` = 该会话 `pi.usage` 文档的合计（`models` + `tools`），`cost` 同源、仍是整数；
`models` = 文档 `models` 桶的键去掉 `provider/` 前缀后去重；
`title` 取首条 `pi.user` 的正文（无用户输入时 `(没有用户输入)`）。

### GET /v1/stats/conversation/:id

数据监控室「回放」屏：一条会话的明细，含 prompt 重建。

- `entries[]`：形状对齐 TS 面板 `shapeEntry`，按时间正序（id、会话、序号、head、kind、字节、
  时间、role/model/provider、tokens/cost/usage、工具与工具调用、是否出错、耗时、stopReason、
  追加的工具、字符数、正文）。
- `tasks[]`：任务的 id / kind / status / 起止时间 / 耗时 / 会话 / 结局（`kind` 去 JSON 引号）。
- `documents[]`：会话作用域文档的 id / kind / key / 修订数 / 字节 / 创建时间 / 是否退役。
- `submissions[]`：提交的 id / 状态 / requestId。
- `prompt`：**此刻模型看到了什么** —— 逐条消息的 id、label、kind、字节、字符、tokens、cost、
  head、正文，加一份合计（消息数、字符、工具字符、估算 tokens、真实输入 tokens）。

会话不存在时 404（不假装空会话）。

### GET /v1/stats/cost

数据监控室「账单」屏：合计、按天 / 按小时 / 按模型 / 按会话四组桶，外加一句备注。

- 合计：模型请求数（JSON 字段名仍是 `entries`）、tokens，以及 input / output / cacheRead /
cacheWrite / reasoning 分项和 cost。
- 四组桶每桶：label、tokens、cost、调用数，以及 input / output / cacheRead 分项；
  按模型 / 按会话两组按 tokens 降序。
- 备注固定一句「cost 为 0 不代表免费」—— provider 不回 price 时 `cost` 记 0，`tokens` 才是真数。

值同 `/v1/stats/usage`：来自 `pi.usage` 文档；`byDay` / `byHour` 按记录花费的提交时间归桶；
工具结果 / 嵌套调用的花费进 tokens / cost / 分项，不进 `calls`（它没有模型身份）也不进 `byModel`。
**本票落地前没有 `pi.usage` 文档的会话，历史读数从 0 起**（不强行回填，见 decisions 2026-12-19）。

`/v1/stats/usage` 是**单** `group_by` 四元组；`cost` 是**四组一起**带 usage 分项 + 按小时，两者不重复。

### GET /v1/stats/health

数据监控室「维修」屏：任务、提交、文档、WAL 字节、freelist、维修命令六块。

- 任务：总数、按状态分组（每组带样本）、卡住数、休眠数、平均与 p95 耗时、最慢一条。
  `stuck` = 超过 10 分钟仍未终态的 `running/completing/waiting`；时钟由端点注入（`data-data-manager` 零时钟）。
- 提交：总数、按状态分组、尚未回执的那几条（id / 会话 / 状态）。
- 文档：文档数、按 kind 分组、修订数、base / delta 与比例。
- WAL 与 freelist：各自的空闲量与字节数。
- 维修命令：label / 原因 / 命令 / 危险级别 —— **只给文本不执行**（这页只读）。

### GET /v1/sessions/:id/entries

历史。返回 `{ items: [{id, kind, text, parent, contextExcluded, contextExcludedBy}], next }`，
**新的在前**，客户端要翻正。

- `kind` 有 `pi.user` / `pi.assistant` / `pi.system` / `pi.tool-result` / `pi.reset` /
  `pi.compaction` / `pi.context-edit` 等。桌面端至少处理 `pi.user`（右气泡）和 `pi.assistant`
  （左气泡），其余降级显示，别崩。`pi.compaction` 是压缩摘要（见「压缩」一节），`pi.reset`
  是上下文切点。
- `parent` 是 entry 的父指针，和会话树的 `parent` 不是一回事。
- `contextExcluded`（布尔）/ `contextExcludedBy`（entry id 或 `null`）：这条 entry 是否被
  **当前有效**的 context edit 从模型上下文里排除。`true` 时 `contextExcludedBy` 是决定它的那条
  entry 的 id；`false` 时是 `null`。两个键**总是出现**（不存在「键缺席 = 没排除」的写法）。
  同一 target 有多条 edit 时只有**最新**一条算数（latest-wins，与引擎 `active_messages` 同一份
  规则），restore 之后回到 `false` / `null`。**客户端不许自己推一份排除真相**：重连、fork、
  多客户端都只看这两个字段。判据：`crates/Pi/Durable/tests/context_projection.rs`（`ctx166_`）、
  `crates/Nous/Sessions/tests/context_projection.rs`。
- `pi.context-edit` 是排除的审计记录：一条**没有 `model`** 的 entry（`text` 是空串），`edits` 是
  `[{action: "omit" | "replace", target, messages?}]`。它自己永远作为历史出现在 `items` 里
  （`?system=1` 也不过掉它），客户端可以折叠显示。
- **这两条读法共用一份投影**：本端点与 SSE 首帧的 `snapshot.entries` 走同一个函数
  （`storage/sessions.rs::entry_item`）。别在一个端点里补字段 —— 那会让两条路漂成两种 JSON。
- `next` 是分页游标，`?limit=` 上限 1000。
- `?system=1` 是回放开关：额外回 `system`（回放全部 `pi.system` 后**当前生效**的提示词，
  可能为空串），并给每条 `pi.system` 的 `items[]` 补 `delta`（它自己带来的文本）。
  不传时仍过滤 `pi.system`，且**没有** `system` 键。
- 回放的合并规则（C5 #148，与引擎喂给扩展的 `shown` **同一个函数**）：按 entry id 升序走
  `pi.system`，`model[0].sections` 逐键应用 —— 同名就地替换、`null` 删除、删掉再加落到末尾；
  `system` = 生效值的纯文本（`content` 与各段值按空行连接），`delta` = 这一条自己的 `content`
  与 `sections` 值（`null` 不算文本）。以前只读 `model[].content`，而引擎写的段在 `sections` 里，
  于是这个开关永远回空串。

### POST /v1/sessions/:id/messages

消息 body 的字段形状暂无测试背书（现有测试只钉关键字段的语义，不钉完整 body）；
这里只留语义，不带形状，也不假装有权威测试指针。

- `requestId` 是幂等锚：重连重发同一句拿到同一次提交，不会答两遍。**桌面端一定要传**。
- 不传 `waitMs` 时立即回 `202 { submissionId, status: "queued" }`，真正的流走 SSE。
  桌面端就按这条来：发消息 → 拿 202 → 靠 SSE 收内容。别用 `waitMs` 等同步。
- #70：任何 202 之后都会起一轮（真 provider 与 faux 一样），submission 必须离开 `queued`
  并收敛到 `done` 或 `unanswered`。模型解析顺序写死：请求体 `model` → 会话当前的
  `model` → 编目 `default` → 都没有就 **503 `{error:"没有可用模型"}`**，不许静默受理。
- `waitMs`：`0`（或省略）回 202；`>0` 最多等这么久，轮次完成回 **200 且带答案 entry**，
  超时回 202（答案仍走 SSE）。真实等待绑在轮次完成信号上，不是 sleep 轮询。
- `whenBusy`：三个可收的值 + 一个明确不支持的清单（`#156`，契约升到 2）。
  - `queue`（默认）：忙时排队，轮次结束后答。
  - `interrupt`：先停当前轮次再受理（旧语义，一字不变）。
  - `followUp`：**`queue` 的有界别名**（上游 `followUp` 就是「排在 run 之后」）。
  - `steer` / `reject`：**明确不支持**，回 **400**，错误文本指向
    `/v1/capabilities` 的 `agent.whenBusy`。**不静默换成排队** —— 那会把一句插话变成
    另一种行为。功能本体在 D1 #150 的 HTTP 接入票，落地时先改这一节与 `agent` 块。
  - 非法值 400。忙时判定以服务端会话状态为准，客户端不自己猜。
- 起轮时**一条** `pi.system` 承载本轮的系统提示词（C5 #148 起只有一个写入口）：模板/技能正文
  在 `sections.prompts`，扩展渲染的段**按 section key** 放进 `sections.<key>`（不是合并过的
  `sections.extensions`），值已按清单的 `tag` 包成 `<tag>\n…\n</tag>`（`tag` 为空则原样）。
  同名段由后写者就地替换。
- **`instructions` 永远最后**（#160 D1，契约加法）：`POST /config` 的 `instructions`（字符串或
  `null` 删除）落在 `pi.agent.instructions`，起轮时作为段表**最后一段** `sections.instructions`，
  值带 tag（`<instructions>\n…\n</instructions>`）。顺序是：扩展段（按扩展序，同名就地替换）→
  模板/技能 `prompts` → `instructions`。扩展不能声明这个 key（`instructions` 保留给 agent，
  扩展运行时拒装）；它也不吃扩展段的 wrapper。`null` 之后段表里**没有**这一段（不是空值）。
  entry id = `entry_id + 4`；顺序变了要「先全删再全加」时是 `+4` / `+5` 两条。
  （整块 `+0..+5` 由 `submit_message` 在**受理时一次取号并落库**，调用方不许自己算偏移，
  见 `docs/decisions.md` 2026-12-19 / `#159`。）
  **内容与顺序都没变 = 零增量**：不新增 entry（`pi.system` 条数不随轮次涨）。
  扩展进程拿到的帧里 `input.extensions` 是**本会话选中的名字**（`skill:<名>` / `prompt:<名>`，
  顺序即选中顺序），不是装载名；帧顶层另有 `shown`（已生效段表，`key → text`）、
  `agent`（`{tools}`）、`env`（准备期环境投影，今天只有 `{cwd}`）。
  没有扩展运行时（精简装配）时这一条只剩模板/技能（都没有就整条不出现），轮次照跑。判据：
  `crates/Nous/Server/tests/extension_injection.rs`、`crates/Nous/Server/tests/c5_sections_restart.rs`、
  `nous-ext-probe frame-selection`。

### POST /v1/sessions/:id/context/exclusions（#167）

让模型**看不见**若干条 entry，或把看见的权利还回去。只写一条审计 entry
（`pi.context-edit`），不改老 entry 一个字节。

请求：

```json
{ "action": "exclude", "entryIds": [42, 43], "requestId": "ctx-8f21" }
```

- `action` 封闭两值：`exclude`（追加 `omit`）/ `restore`（追加 `replace`）。别的值 **400**。
- `entryIds` 必填、非空；乱序 / 重复都收，服务端去重后按**升序**（规范顺序）落库与回执。
- `requestId` **必填**（会话级幂等锚，与 `POST /messages` **共用同一个名字空间**：两个方向都查
  —— `/messages` 的准入也拒一个已经属于 context edit 的 `requestId`，反之亦然）。
- 加法字段可带：未知键一律忽略（协议哑，服务端不加 `deny_unknown_fields`）。

成功 **200**：

```json
{ "requestId": "ctx-8f21", "status": "done", "entryId": 57, "entryIds": [42, 43] }
```

- `entryId` 是这次追加的 `pi.context-edit` entry；`0` = 这一批没有任何状态变化
  （例如重复 exclude 已排除的目标），因此没有铸 entry，只有幂等锚更新。`0` 是本端点唯一
  的非真实 id 哨兵值；其余情况一定是库里真实存在的 entry id。
- `entryIds` 是**请求**去重后的规范顺序；真正改变的子集藏在 entry 的 `edits` 里
  （`/v1/entries` 的 `items[]` 不带 `edits`，要读审计原文就走 SSE 的 `entry_appended`，
  或看目标的 `contextExcluded` / `contextExcludedBy`）。

幂等：同 `requestId` 重放**原样**返回第一次的这份回执，不新增 entry（`## 幂等回执的提交边界`
那条总口径，本端点不另立规则）。重放**先于判忙**：一次已经成功的写不会因为重试时会话正忙
被换成 409。锚**不淘汰**（没有过期窗口）：同一会话里的旧 `requestId` 永远可重放；将来要加
保留窗口就是破坏性变更，先改这一句。

错误：

| 码 | 什么时候 | 回包体 |
|---|---|---|
| 400 | body 不合法（缺 `action` / `entryIds` / `requestId`、`entryIds` 空、action 不封闭） | `{error}` |
| 400 | 目标不合法：不在本会话 fork 可见链 / 超出最新 1000 条窗口 / 在最新 head 标记之前 / 是 `pi.reset` / `pi.compaction` 边界 / 没有 `model` / restore 一个当前没被排除的目标 | `{error}` |
| 400 | 工具调用组只选了一半（assistant 的 `toolCall.id` 与 `pi.tool-result` 的 `toolCallId` 必须同批同态） | `{error, gaps}` |
| 404 | 会话不存在 | `{error}` |
| 409 | **会话正忙**（`pi.live.run` 非 null）：**不排队**，等这一轮跑完再发 | `{error}` |

- `gaps` 是机器可读的缺口表，一条一格：
  `[{callId, selectedEntryId, missingEntryId}]` —— 这一批选了谁、同组还缺谁。**不要**去解析
  `error` 字符串里的 id。
- **优先级**：body 的纯 schema 错误（含 `entryIds` 空）在判忙之前返回 400；目标校验在判忙
  之后，所以一个 body 合法但目标不合法、且会话正忙的请求拿到的是 409。
- 409 的判定与 `POST /messages` 的 `whenBusy` **不是**同一套：那一套是「忙就排队」，
  这里是「忙就拒绝」。理由：排除动作改变的是**下一轮**的取材，轮到一半改它只会让人看不懂
  这一轮的答案。要反悔很简单 —— 这一轮结束后重发（`requestId` 仍可复用来判重）。
- 一次请求 = 一次提交：entry 与幂等锚同批落库、同批广播；校验全在**同一把写锁**里做完，
  所以批量**要么全成、要么一条都不落**，不会有半成品。

语义边界（与另外三件事的关系）：

- **entry 字段**：被排除的目标在 `/v1/entries` 上仍是 `contextExcluded: true` +
  `contextExcludedBy: <审计 entry 的 id>`；restore 之后回到 `false` / `null`。
  `pi.context-edit` 自己**永远**出现在 `items` 里（审计可见性）。
- **SSE**：不新增事件族。这条写就是一次普通提交 → `entry_appended`，`entry` 是库里的原始
  record（`kind: "pi.context-edit"`，`edits` 是**完整数组**，`replace` 带 `messages`）。
  别指望这帧里有 `/v1/entries` 那些投影字段（`text` / `parent` / `contextExcluded`）——
  重连拿 `snapshot` 才是权威面。
- **fork**：不复制 entry，只写 `parent.at`。所以排在 fork 点**之后**的 context edit 在子会话
  读不到，排在 fork 点**之前**（含 fork 点本身）的照旧生效 —— 没有额外规则，也没有新端点。
- **compaction**：摘要取材与 `active_messages` 用**同一份** omit / replace（latest-wins），
  所以被排除的内容不会进下一次摘要；`restore` 之后原文重新进上下文。`pi.context-edit`
  **不是**上下文边界（边界只有 `pi.reset` / `pi.compaction`）。
- **usage**：不记账。排除 / 恢复不产生 token，也不动 `usage` 文档。
- **`nothing_to_answer`**：如果把当前活动窗口里的 entry **全部**排除，下一轮模型手里就没有
  可回答的内容，那一轮可能收敛成 `unanswered`（`reason: "nothing_to_answer"`）。
  这是调用方自己的选择，不是引擎的 bug；客户端应当把这条终态当成「没内容可答」而不是
  「引擎坏了」（`unanswered` 的定义见 `POST /v1/sessions/:id/messages` 一节与 SSE 的
  `submission` 帧）。

判据：`crates/Nous/Server/tests/context_exclusions_endpoints.rs`（`ctx167_`：200 / 幂等 /
400+`gaps` / 404 / 409 / 三处声明同源）、`crates/Pi/Durable/tests/context_edit.rs`（`ctx167_`：
忙时拒且不留锚）。能力门：`/v1/capabilities` 的 `agent.features.contextExclusions`。

### GET /v1/sessions/:id/events —— SSE

连上先推一帧 `snapshot`，然后是增量事件。**这是桌面的心跳，也是最容易写坏的一层。**

事件类型（`event.type`）：

| type | 我们依赖什么 | 备注 |
|---|---|---|
| `snapshot` | `generation?.message`；`entries[].model[].timestamp`；另有 `live` / `tasks` / `submissions` / `documents` / `signals` / `context`（见下面「首帧」一节） | 重连第一帧 + **完整基线**（同一读事务、同一 `seq` 切点）；**run 离场 / run 写入 / task 状态转换 / `pi.inbox` 变化的那次提交也会在同一条连接上补推一帧**（#170 / #84，见下面「轮内基线信号」）。**`entries` 是唯一的时间源**：`/v1/entries` 不给时间（引擎的 `activity.json` 只按会话记一个时刻），按天分组目录读这里 |
| `message_start` | `message.role === "assistant"` | user/system 也发，只有 assistant 该开口一个气泡 |
| `message_update` | `changes[]` | 见下 |
| `message_end` | `entry.kind === "pi.assistant"` 时收尾 | 助手气泡结束，把攒的字定稿 |
| `entry_appended` | `entry.kind` | 别的标签页 / 客户端加的东西；`pi.user` `pi.tool-result` 才补。`pi.context-edit` 也走这一帧（全量 `edits`，没有投影字段） |
| `submission` | `record.status === "unanswered"` 时弹错误 | `record.reason` / `record.detail` 是「没答上来」的原因 |
| `task_failed` | `message` `taskId` | 只在任务进入终态且 `outcome.status == "failed"` 时发；中途状态与成功的终态都不发 |
| `tool_execution_start` | `toolCallId` `toolName` | 开一个工具卡片 |
| `tool_execution_update` | `toolCallId` `output` | `output.append` / `output.set` 追加 / 覆盖 |

#### 轮内基线信号（#170 / #84）

**没有专属事件族、但客户端必须看见的基线变化**，服务端在这份提交自己的帧之后、
**同一条连接上**再推一帧 `snapshot`，切点就是那次提交（`seq` 与增量帧同源）。四种：

- **run 离场**（正常答完 / abort / 失败收场都算）—— 客户端不用重连、不用等读流超时，
  就能认「这一轮跑完了」：快照里 `live.run` 已不在（#170）。
- **run 写入 / 改写**（开轮、`inputs`、`afterRun`、`yield`）—— 订阅那帧快照是发送**之前**
  算的，没有这一帧客户端整轮都拿不到「停止范围」（#84）。
- **task 状态转换** —— `abortRequested` 与 pending / running 只在快照 `tasks[]` 里；
  `task_failed` 只覆盖失败终态（#84）。
- **`pi.inbox` 变化** —— 排队输入的 `onAbort: keep / withdraw` 只写在这份文档里（#84）。

同一次提交指向同一条会话只补一帧。它是替换基线，老客户端按普通 `snapshot` 处理即可，
不新增事件族；也不改变「seq 跳号不是丢帧」的规则。消息增量（`message_update`）与工具
输出本身有帧，**不会**触发补帧（流式期间每 16ms 都有提交，别每帧都刷基线）。

#### 帧信封：`sessionId` + `seq`（#156）

每一帧都带两个**信封**字段（加法，事件体一个字段都不改）：

- `sessionId`（数字）：这一帧属于哪条会话。
- `seq`（数字）：这一帧对应的**提交序**。快照帧的 `seq` 是**切点**。
- `seqFrom`（数字，**只在合帧跨提交时出现**）：这一帧合并的第一条提交；`seq` 是最后一条。
  单提交帧不带它，客户端别把它当「总是有」。

规则：

- **`seq` 跳号不是丢帧。** 一条提交可以产 0 帧（`docs/projection.md` §1 的「0 帧」格子），
  客户端**不许**假设 `seq + 1`。唯一认丢帧的方式是连接被关。
- **同一份提交重放 = 逐字节相同的帧。** 客户端按身份（`seq` + 对象 id）去重，不按到达顺序。
- **状态转换不被文本合帧压住**：只有 `message_update` 参与 16ms 合帧；遇到别的帧先把缓冲
  冲掉再发它（`tool_execution_start` 不许等工具结束）。
- group commit（D6 #155）不改变逐提交的 `seq` 与发布线序。

稳定身份（能挂对象的键，**不许**用数组下标 / 进程内计数 / 正文 / 到达顺序）：

| 对象 | 身份键 |
|---|---|
| 会话 / 提交 | `sessionId`、`seq` |
| run | `pi.live.run.taskId`（generation 的任务；**没有**单独的 `runId`） |
| 任务 | `taskId`（`task_failed.taskId`、快照 `tasks[].id`、`live.compactions[].taskId` …） |
| 提交 / 输入 | `submissionId`、`requestId`（幂等锚） |
| 队列项 | `pi.inbox.items[].id`（= submission id）；**顺序 = 数组顺序**，不是 id |
| 工具调用 | `callId`；嵌套调用再加 `parentCallId`（=`<父 callId>/<key>` 的前缀） |
| 消息 / entry | `messageId`（= entry id）、`entryId`（`entry.id`） |

**流式中的那条消息还没有 entry id**：`message_update` 靠 `sessionId` + `seq` 关联（一条会话
同一刻只有一条 live generation；`pi.live.generation.startedAt` 是它的开始时刻）。它收尾时才
变成 entry，`message_start` / `message_end` 带 `messageId` / `entryId`。**`contentIndex` 是块
下标，不是消息身份** —— 别拿它当 key 去重。

#### 首帧 `snapshot`：完整基线（#156）

`snapshot` 是**替换基线**，不是叠加。它在**同一个读事务**里取下面这些，信封上的 `seq`
就是那个切点（不存在「快照到 N、另一个 GET 读到 N+10」）：

| 字段 | 内容 | 老客户端 |
|---|---|---|
| `session` | `GET /v1/sessions` 里那一条 | 同前 |
| `generation.message` | 正在生成的半截消息（= `live.generation.message`） | 同前 |
| `entries` | entry 历史，**新的在前**；唯一的时间源。每条带 `contextExcluded` / `contextExcludedBy`（与 `/v1/entries` 同一份投影，`#166`） | 同前（加法键） |
| `live` | **完整 `pi.live`**：`run`（`taskId` / `inputs` / `turns` / `first` / `afterRun` / `yield`）、`generation`（`attempt` / `startedAt` / `message` / `retry` / `deferred`）、`tools`、`nestedTools`、`compactions`、`compactionFailure`、`contextUsage`（见「压缩」一节）、`runFailure` | 加法键 |
| `tasks` | 活的 `tasks` 记录（`status != "terminal"`），id 升序 | 加法键 |
| `submissions` | 还没收场的提交（`queued` / `placed` / `unanswered`），按 id 升序（**只是稳定顺序**：队列顺序不看这个数组，见下） | 加法键 |
| `documents` | 会话作用域文档的当前值 `[{documentId, kind, key, value}]`（`pi.inbox` / `pi.agent` …） | 加法键 |
| `signals` | 还没消费 / 没过期的等待键：`{taskId, signal, version?, key, deadline?, arrived}`。`arrived:true` = 值已到、任务还没消费（early signal） | 加法键 |
| `context` | 当前上下文起点：`{startEntryId, boundary:{entryId, kind, head}}`。`pi.reset` 的 `head` 是自己；`pi.compaction` 的 `head` 是第一条保留的 entry（库里渲染成 `parent`）；两者都没有 = `startEntryId:null`（从第一条起） | 加法键 |

**队列顺序的唯一真相是 `pi.inbox.items[]` 的数组顺序**（`#160` F1）。`documents` 里
`kind == "pi.inbox"` 的那份是排队项的**有序数组**，客户端按数组顺序画「接下来会答哪几条」：

```json
{ "documentId": 110, "kind": "pi.inbox", "value": { "items": [
  { "mode": "steer",    "id": 51, "content": "wait, answer this instead", "onAbort": "keep" },
  { "mode": "followUp", "id": 52, "content": "then summarise the diff" }
] } }
```

- `mode`：`steer`（插进当前 run 的下一步，工具轮边界放）/ `followUp`（排在 run 之后，final
  边界放）/ `write`（被动写一条 entry，`entry` 是草稿）。
- `id`：这一项的**身份**，= 对应的 `submissionId`。用 `submissions[]` 里的记录做**按 id
  关联**（拿 `status` / `requestId` / 错误原因），**不要**用 `submissions[]` 的数组顺序推队列
  顺序 —— 那个数组按 id 升序，只是稳定顺序。
- `content`：用户输入（字符串，或 `pi-ai` 的段落数组）。
- `entry`（可选）：被放置 entry 的 `{kind, data}`（缺席 = `pi.user`）。
- `onAbort`（可选）：只有 `"keep"` 会出现 —— 会话 abort 时这一项**留着**排队；缺席 = `withdraw`
  （abort 时撤回，对应 submission 结算 `unanswered` / reason `aborted`）。

未知键原样透传（协议是哑的）。这份文档**没有**增量帧：队列变化在 SSE 上不可见，重连拿一份
新 `snapshot`（它是替换基线）就是读到它的唯一方式。

**`pi.live` 的 park / 结果槽（`#159` 第 3 条，全部是加法键）**：

- `generation.sleeping`（对象，缺席 = 没在睡）：`{ until?, reason }`。`until` 是唤醒时刻
  （epoch ms）；`reason` 是为什么睡，今天两个值 `retry`（等退避）/ `deferred`（等 provider
  的延后响应）。睡的那一刻与任务记录的 `sleeping` 同一次提交，醒来 / 收尾的那次提交删掉。
- `generation.waiting`（对象，缺席 = 没在等）：`{ on: [taskId], policy? }`。`on` 是还没终态的
  子任务 id（按创建序），`policy` 今天只有 `allSettled`，缺省也按它解释。全部终态或 run
  结束时删掉。**工具调用自己的 `sleeping` / `waiting` 仍在 `live.tools[].status` 上**；这一对
  回答的是「这一轮生成在睡 / 在等谁」。
- `live.tools[].entry`（数字，缺席 = 工具任务 faulted / 孤儿 / 还没结果）：这次调用的
  `pi.tool-result` entry id。它与那条 entry **同一次提交**写入；崩溃重开后引擎凭它复用已提交
  的结果，不重跑 replay-safe 工具。槽变成 `done` 而没有 `entry`（旧半截态）会被重跑并补上，
  不会留下「说完成、库里没结果」的槽。
- `live.tools[].taskId`（数字，缺席 = 这条调用还没建 `pi.tool` 任务 / 旧库）：这次调用背后的
  `pi.tool` 任务 id（#160 A：生产工具调用一律是任务，槽与任务在**建任务的那次提交**里同时
  写）。加法键：老客户端忽略即可；新客户端可以从槽跳到 `tasks[]` 里的记录。
- `live.nestedTools[]` 是 B4 的嵌套调用槽（`parentCallId` / `parentTaskId` / `taskId` /
  `arguments` / `summary`），父子关系与状态（含 `sleeping` / `waiting`）都在这张表里；它只有
  `snapshot`，没有 SSE 增量帧。

客户端只显示不解释：老客户端读到未知键不会坏，新客户端也别把 `sleeping` / `waiting` 当成
「这一轮已经结束」的信号 —— 它们只是说这一轮暂时不产字。

**慢消费者：`broadcast::Lagged` 后关流，不 `continue`。** 服务端不替客户端重放补丁流
（`docs/streaming.md` §2.2：补丁流不是可独立应用的快照）。落后超过通道容量、或未发送
字节撞 1MB 硬顶，这条 SSE 连接就被关闭；客户端重连拿一份新 `snapshot`。没有
`resync_required` 事件 —— 关流本身就是信号，少一种客户端必须解释的帧。

`message_update` 的 `changes[]` —— **全集来自 pi-durable 的 `MessageChange`**
（`node_modules/@earendil-works/pi-durable/dist/harness/events.d.ts`），不是猜的：

```
{ type: "text_start" | "thinking_start" | "toolcall_start", contentIndex, block }
{ type: "text_delta" | "thinking_delta", contentIndex, delta }
{ type: "toolcall_delta", contentIndex, path, delta }
{ type: "block", contentIndex, block }     → 整块替换，该块后续变化都在这一批里
{ type: "message", message }               → 整条替换，以它为准
```

**只在 `text_delta` 上动字符串是不够的**：块的开头走 `text_start`（`block.text` 已有全文），
跳过它就等于把第一段吞掉。`thinking_*` 是思考不是正文，别往气泡里塞。

其他事件的全集（同一个 d.ts 里的 `AgentEvent`）还有 `run_start` / `run_end` / `turn_start` /
`turn_end` / `inbox_update` / `agent_changed` / `usage_changed` / `auto_retry_start` /
`auto_retry_end` / `deferred_poll` / `tool_execution_end` / `compaction_start` / `compaction_end`。
我们不认识的走 `Other`（`#[serde(other)]`），加事件不该让我们编译失败。

**合帧铁律**：`text_delta` 只改内存里的 `Map<contentIndex, String>`，16ms 定时器读一次再
`cx.notify()`。一个 token 一次 notify 会在 `Entity<T>` 不匹配报错之前，先把 CPU 烧穿。

### POST /v1/sessions/:id/abort

返回 `{ status: "aborted" }`。当前这轮生成停下。

### POST /v1/tasks/:id/signal —— 投递 signal（#139 B2）

把一个 typed JSON 值投给一条活任务，任务在某个 key 上睡着等它（upstream spec §5.7）。这是
「外围工具 ↔ agent」的正式接缝：触发器插件、桌面审批都走这里。**发送方鉴权归宿主** —— 这条端点
与其他 `/v1/*` 一样受 Bearer token 保护（`auth.rs`），而 `pi-durable` 的 `Harness.signal()` 只认
任务 id、不检查谁在发（鉴权是宿主的事，不是 durable 的事）。

请求体：

```json
{ "signal": "app.answer", "version": 1, "key": "answer", "value": { "text": "..." }, "schema": { "type": "object" } }
```

- `signal`：signal 名，非空且不含 `/`。
- `key`：一次等待的键（空串 → `invalid`）。
- `value`：任意 JSON。
- `version`：正整数，缺省 `1`；`schema`：可选 JSON Schema。**两者都只是兜底**：宿主装了这个名字的
  signal 定义（`#160 C` 的注册表，upstream spec §5.7 `defineSignal`）时，**版本 / schema / `migrate` /
  扩展归属一律以注册表为准**，请求体里的 `version` / `schema` 被忽略；只有宿主没装载这个名字
  （扩展住在进程外、宿主手里没有它的定义）时才按请求体校验。因此同一个值在两种装配下的结果可以
  不同 —— 以 `result` 为准，客户端不要自己按请求体的 schema 预判。

回包 `{ "result": <结果> }`，`result` **逐字**是 upstream `SignalResult` 的五个值之一（HTTP 状态码
只是这张表的镜像，客户端以 `result` 为准）：

| result | HTTP | 含义 |
|---|---|---|
| `delivered` | 200 | durable 已落库（值先到也保留，稍后睡在该 key 上立即唤醒） |
| `duplicate` | 200 | 该 key 已有值（webhook 重试即此），不重复唤醒 |
| `invalid` | 400 | key 为空，或值不符 schema |
| `closed` | 409 | 任务已终态 / `completing` / 已标 abort，或该 sleep 的 `until` 先到（同一次提交把 key 标 expired） |
| `not_found` | 404 | 没有这条任务 |

`duplicate` 与 `closed` 是**最终答复**：宿主原样回给发送方，不重试。请求体本身不合法（缺字段 /
`signal` 带 `/` / `version` 非正整数）回 400 `{ error }`（与其它端点的错误形状一致）。

### GET /v1/device

`{ self, origin, node, startedAt, model, faux, data, catalog, available }`。

我们依赖：`model`（默认模型）+ `faux`（假 provider 标志，本地验流式时用）。About 面板显示引擎版本用 `node`。

#79：`catalog` 现在是 device 自己那份诊断对象（`state` / `source` / `path` / `fetchedAt` / `error`），
不是 `null`。`fetchedAt` 是最近一次成功刷新的时刻，`error` 是最近一次失败的原因；
两者都可能为 `null`（缺席）。字段形状以 `crates/Nous/Server/tests/catalog_refresh.rs` 为准。

#171：`catalog` / `model` / `available` 与 `GET /v1/models` **同源**（都读「当前编目」：
注入 → 刷新 → 装配 → 元素组 → 文件）。真装配走元素组时 `source` 是 `elements`；不许因为
静态文件来源是空表就报 `state:"missing"`。

### GET /v1/plugins/:name/readme

`{ module, version, markdown, bytes }`。插件「人话 README」（`docs/plugins.md` 规则 7）的
只读口；桌面端「关于 → 插件」详情页直接渲染 `markdown`，不在客户端拼文档。

- 正文**不进二进制**：源文件在 `crates/<vendor>/<module>/README.md`，`scripts/deploy.sh`
  随产物发布到 `<产物目录>/docs/plugins/<module>.md`。改文档跑 `deploy.sh --docs-only`
  即可生效，不重编译、不发版（目录跟着版本走，回退旧产物时文档也一起回退）。
- `name` 只认**盘上 `plugin.toml` 全集**（`#97` 任务 A：端点模块与依赖层的库一视同仁；
  白名单来自 `server/build.rs` 生成的静态表，不是手抄的 `MANIFEST`）：不在全集里 → **404**
  `{ error: "unknown_module", module, hint }`（`..` 之类的路径穿越也落在这里）。
  所以 `durable` / `Wire` / `Routes` 这类库的 README 也能读 —— `scripts/deploy.sh` 本来
  就遍历所有 `plugin.toml` 发布文档。
- 清单里有、产物里没带这份文档 → **404**
  `{ error: "readme_not_installed", module, hint }`。客户端按「暂无文档」展示，不当错误弹窗。
- 引擎读盘带 mtime + 长度缓存：文件没动不重读，改了立刻生效（不用重启）。
- `version` 与 `capabilities.modules[].version` 同源（`#93`）：都是这个插件自己的版本，
  不是发行版号。**库不在 capabilities 里，但这一格照样给**（同一张生成表）。
  客户端不拿它做判定，只用来显示「这份文档属于哪一版」。

### GET /v1/selection · POST /v1/selection

`{ id }` 或 `{ id: null }` —— 「现在盯着哪个对话」。桌面端三栏同屏时，左栏高亮当前会话就用它，
**别为左栏开 N 条 SSE**。SSE 只连当前会话，其余靠 `GET /v1/sessions` 低频轮询。

本库把这两条归到 `Sessions` 模块（selection 是两行状态，不是独立能力面）。状态落 durable
会话库（`qrd3wh.sessions` 文档），重启后还在；指向已删会话时 `GET` 回 `null` 并清掉死指针。

### POST /v1/sessions/:id/config

逐键覆盖会话配置：`readOnly` / `model`（`provider/modelId`）/ `thinkingLevel` / `skills` /
`extensions` / `template`（单值或 `null`）/ `machine` / `cwd` / `instructions` / `compaction`。**未出现的键不动**；
`skills` / `extensions` 是相对增删，不是整份覆盖。换模型按新模型的 `thinkingLevels` 重新夹
档位（`off` 一定要在表里，没有就退成 `off`）。回包是生效值，**并带 `id`（放在最前，就是路径里
那条会话）** —— 客户端拿回包覆盖本地会话时靠它确认覆盖的是哪条；除 `id` 外的键与「只有生效值」
时一字不变（#130）。

`compaction` 是会话自己的压缩设置（spec §8.7，D2 #151）：

```
{ enabled?, reserveTokens?, keepRecentTokens?, backgroundTokens?,
  modelOverrides?: { "provider/modelId": { enabled?, reserveTokens?, keepRecentTokens?, backgroundTokens? } } }
```

`reserveTokens` / `keepRecentTokens` / `backgroundTokens` 必须是**非负整数**；给小数或负数
按 `400` 拒绝（上游 `configure()` 的 `RangeError` 的对应物，整份 patch 不落）。`backgroundTokens: 0`
关掉后台压缩。生效值按四层取值（会话 `modelOverrides` → 全局设置的 `modelOverrides` → 会话字段
→ 全局设置；同层会话胜全局，例外是会话自己的 `enabled: false` 也胜过全局的 model override）。
`modelOverrides` 的键是 `"provider/modelId"`，**精确匹配**。子会话与 fork 继承这份设置。

### 压缩（spec §8.7，D2 #151）

**没有新端点**：手动压缩是库面 `tasks::compaction::compact(instructions?)`，由宿主决定挂哪个
路由（端点归插件，见 `docs/magento2-migration.md`）。客户端能看见的只有下面三样（全是加法）：

- **`pi.compaction` entry**：压缩产出的摘要。`kind = "pi.compaction"`，`head` 是**第一条原样保留
  的 entry id**（数字），`model[0]` 是包在 `<summary>` 里的一段 user 正文，`data.reason` 是
  `manual` / `threshold` / `overflow`。entry 不可变、压缩**不删 entry** —— 按 entry id 界的读取
  在压缩前后读到的是同一批记录。活动上下文的顺序是「`head` 标记在前，然后 id ≥ `head` 的 entry」。
- **`pi.live.compactions`**（数组，缺席 = 没有压缩在跑）：每一项 `{ taskId, trigger
  (manual|threshold|overflow), blocking, attempt, retry? }`，`retry` 是 `{ at, error }`。
- **`pi.live.compactionFailure`**（对象，缺席 = 没有失败）：`{ taskId, trigger, error }`，保留最近
  一次失败直到有一次压缩产出摘要。
- **`pi.live.contextUsage`**（对象，缺席 = 窗口未知 / 这一轮还没起过）：**当前活动上下文**的
  规模与生效阈值，Desk 的用量条只读这一份（`#186`）：

  ```jsonc
  { "usedTokens": 96400, "windowTokens": 200000, "reserveTokens": 16384,
    "keepRecentTokens": 20000, "thresholdTokens": 183616,
    "backgroundTokens": 32768, "backgroundThresholdTokens": 150848,
    "remainingTokens": 87216, "enabled": true, "model": "anthropic/claude-sonnet-4.5",
    "at": 1794212000000 }
  ```

  - `usedTokens` 与阈值判定用**同一个** `estimate_context`（活动视图上「最近一条 usage 非零的
    assistant 的 `context_tokens` + 其后逐条估算」），所以「还差多少」和引擎什么时候真压是同一个数。
  - **不是 `pi.usage`**：那份是只增不减的累计花费账本（含已被压缩掉的内容），拿它当占用会永远停在
    「已到点」。两份文档回答两个问题，别互相替代。
  - `thresholdTokens = windowTokens - reserveTokens`（阻塞阈值）；
    `backgroundThresholdTokens = thresholdTokens - backgroundTokens`（后台阈值，`backgroundTokens == 0`
    时等于关闭）；`remainingTokens = thresholdTokens - usedTokens`，**可以为负**（已越线、在等压缩）。
  - 写入点只有两处：每轮生成进 `prepare`（与阈值判定同一次提交）和压缩摘要落地的那次提交。
    长工具轮中间不会刷新（不按 token 每 delta 写盘）；`at` 就是最后一次观测时刻，客户端要显示
    「几秒前」用它，不拿本地墙钟猜。
  - `enabled` / 三档阈值都是**四层取值之后**的生效值：客户端要显示「当前生效的设置」就读这里，
    不要自己按 modelOverrides 再算一遍（会话设置没有读端点，这是唯一的读面）。
  - 窗口未知（编目没写 `contextWindow`）时**整项不写**：没有分母就不编百分比，客户端按「不显示
    用量条」处理。

客户端对这三样都**只显示不解释**：老客户端读到未知键 / 未知 kind 不会坏（`pi.compaction` 按
「其余 kind 降级显示」处理）。

### GET /v1/unread

每条会话的未读数，**平铺的 map**，一个会话一个键（**没有 `items` 包一层**）：

```
{ "14": { unread: 3, readAt: 1794212000000 }, "2": { unread: 0, readAt: null }, ... }
```

我们依赖：`unread` `readAt`。

- `unread` 是引擎按「EntryId 水位之后还有几条」数好的，**客户端不自己数**
  （条数会被 fork / compaction 弄错，水位不会）。
- `readAt` 是上次标已读的时刻（epoch ms），可能为 `null` —— 那是引擎种的水位，
  `null` 不是「读到过」，只是一个还没被 `POST /v1/read/:id` 推进过的水位。
- 覆盖**所有**会话；没有水位的会话给 `{ unread: 0, readAt: null }`。
- 跟 `GET /v1/sessions` **一起拉**（同一帧并发），别一会拉一个。

### GET /v1/origins

会话血缘反查：`{ items: [{ id, ultimate, trigger, at, forced }] }`。
`id` 是会话 id（数字），`ultimate` 是终极模板/模板 ref 名，`trigger` 是点火的触发器 slug，
`at` 是点火时刻（epoch 毫秒），`forced` 只给手动 launch —— 触发器点起来的恒 `false`。
`?trigger=<code>` 按键过滤；手动建的会话**没有**条目。
状态与 `names` / `pins` 同住 `qrd3wh.sessions` 文档的 `origins` 键，不建表；重启后仍可反查。

### POST /v1/read/:id

把这条会话标成读到最新，body 空。回 `{ id, readAt, unread: 0 }`。

- 不存在的会话 → 404；只有 `POST`，别的动词 → 405。
- 打开会话时打它；水位只进不退（引擎那边钉住了）。
- **别自己推水位**，也别把「已读」写本地就完事 —— 引擎才是水位的事实源，重装客户端不该丢未读。

### POST /v1/sessions/:id/fork

body `{ entryId?, name? }`。`entryId` 省略 = **从最后一条分叉**。回 201 `{ id, at }`，
`id` 是新会话，`at` 是在父会话的哪条 entry 上分的叉。

- 分出来的会话在列表里带 `parent: {id, at}`。
- 名字不给就是空串 `""`（本库不生成默认名，见上面 `GET /v1/sessions` 的 `name` 那条），要区分就自己带 `name`。

### POST /v1/sessions/:id/rename

body `{"name":"…"}`。回 200 `{"id":514,"name":"新的名字"}`。

- **名字是引擎说了算的**：它 trim（`"  改过的名字  "` → `"改过的名字"`），trim 完是空
  就 400 `{"error":"name 是空的"}`。回包里的 `name` 才是生效值，客户端拿它覆盖本地。
- 空名字不能靠「发个空串试试」来判 —— 前端提交前就拦住，不然白跑一趟还弹一句错。
- 改名**没有回执的时间字段**：回包里只有 `{id, name}`，客户端就地改本地那一行的 `name`
  即可（`updatedAt` 该不该跟着动没验过，别在这里编）。

### 会话归档：`archive` / `purge` / 归档库 / `restore`

**这一版引擎起有**：内核 2026-11-10 起（ADR 0001）；客户端 v0.4.0 起接。
旧引擎把会话复印进 `data/archives/gen-YYYYMMDD.sqlite` + 写墓碑，**不是删**；
撕原件 = 真删（活库那行 + 那份复印件）。本库同语义，但 gen 文件后缀是 `.db`
（`archives/gen-YYYYMMDD.db`，见 `docs/decisions.md` 的 #67 决策）；四个方法在本库
分别是 session 命令 `archive_conversation` / `purge_session` / `list_archives` /
`restore_conversation`，UI 层一行 HTTP 都不碰。

#### GET /v1/openapi.json

只读机读视图：从 `meta::ROUTES` 生成 OpenAPI `paths`，与 `/v1/capabilities` / `/v1/_routes`
三处同源。加端点先改 `meta::ROUTES`，这里自动跟着变；不手抄第二份路径清单。

#### GET /v1/capabilities

一个发行版一张清单：`modules[]` 每个模块声明 `name` / `enabled` 与 `endpoints` 或 `reason`，
顶层给 `contract` / `server` / `runtime` / `services`。字段形状以
`crates/Nous/Server/tests/capabilities_shapes.rs::capabilities_declares_modules_and_reasons` 为准。

- `runtime.provider`：`kind` 是装配种类（`faux` / `real`）；`configured` 的语义是
  **这个进程现在能不能发消息** —— `faux` 恒 `true`，真装配下只有「至少一个供应商的凭证
  解析成功并绑上、编目里至少有一条可选模型」才是 `true`。`kind:"real"` 本身不代表配好了；
  密钥全解不出来时 `configured:false`，这时 `message` 才可以说「发消息会 503」。

- #88：`modules[]` 每个模块（含未启用的）另带版本、类型、层、必需、来源 crate、说明六列，
  取自 `docs/plugins.md` 同一张表；判据 `capabilities_manifest.rs::manifest_metadata_matches_the_plugins_table_cell_by_cell`
  逐格比对编译后的清单与文档表。`crate` 可能是 `—` 或 `(待建) xxx`，不可当成可运行的包名。
- `layer` 四值封闭、`kind` 三值封闭；`enabled:false` 的模块用 `reason.code` 四值封闭解释原因。
- 六列是加法：老引擎没有这些字段时，桌面端降级成「版本 = server.version，类型 / 层 = —」，
  不据此判模块不存在。新字段一律只读，`endpoints` / `reason` 的既有语义不变。
- `#93`：`modules[].version` 是**这个插件自己的**版本（规则 8），不是发行版号 ——
  来源是它自己的 `plugin.toml`（`server/build.rs` 编译期生成 `模块名 → version` 静态表），
  所以各模块的数不一样。取不到清单时才回退 `server.version`，那时另带
  `"versionSource": "release"` 如实说明回退（回退不静默）。
  `GET /v1/plugins/:name/readme` 的 `version` 同一来源。
- `modules[].name` 是**模块全名**（`docs/plugins.md` 规则 12）：照 Magento 2 的 `Vendor_Module`
  长相，例如 `Nous_Device`；老模块的小写连字符名（`data-manager` / `env`）继续有效。
  `name` 是 `/v1/plugins/:name/*` 与 `/v1/_routes` 的 `module` 标签，也是桌面端的显示名。
  **同一样东西的三套写法**（`docs/plugins.md` 规则 12）：全名 `Nous_Device`、目录
  `crates/Nous/Device`（PascalCase）、包名 `nous-device`（cargo 全小写）与 capability
  `device`。客户端只认 `name`，别从包名或目录名反推。
- **2026-11-27 改名**：`Element_Models` → `Models`（只动全名；目录 `crates/Element/Models`、
  包名 `element-models`、capability `models`、元素库组 id `element-models` 一个字没动）。
  桌面端不改代码：它只透传 `name`，插件页那一行从 `Element_Models` 变成 `Models`。
  `/v1/plugins/Element_Models/readme` 从此 404 `unknown_module`（名字是身份，不做别名）。
- `modules[].vendor`：**出品方**（规则 10，`docs/plugins.md` 的 `vendor` 列），**PascalCase**：
  `Nous` / `Data` / `Element`（目录第一段就是它；全名第一段是它的小写形）。
  与 `version` 同一份生成表（`plugin.toml` 的 `vendor`，`server/build.rs` 编译期读出来），
  桌面端拿它当插件列表的副标题（`data-manager` 的供应商是 `Data`）。
  没有清单的模块（运行时外挂 / `(待建)`）这里回 `null` —— **不猜**，不用 `Nous` 顶替。
  判据：`crates/Nous/Server/tests/plugin_versions.rs`（遍历 `docs/plugins.md` 的行，不点名模块）。
- `#113`：顶层另带 `resumeOrphans`（布尔）。**语义是「这个进程会接管孤儿 live 续写」**，不是
  「这个发行版有这条代码」：只读装配 / `--check` / 没装运行时（provider 与工具表）的进程回
  `false` —— 那种进程根本起不了轮，报 `true` 就是假话。宿主侧的判定是
  `Host::resume_orphans()`（= 有装配运行时），客户端不读它也不改变行为（见下一节）。

#### 能力粒度：`agent` 块（#156）

`Sessions` 模块的 `enabled` 只说「装没装」，说不了「能不能 steer」「审批门在哪」
「慢客户端会怎样」。桌面端的 `capability.rs` **只读这一块**，不靠 404 猜。

- 顶层 `contract` 从 1 升到 **2**（`whenBusy` 加了 `followUp` 别名、`agent` 是加法块；
  老客户端不读 `agent`，行为不变）。
- 块里的值按功能票落地推进；**未实现就写 `false`，不写「大概能用」。**
- 客户端读**缺省**（老引擎没有这一格）时按 `false`：入口关，不许猜成可用。
  所以 `features.contextExclusions` 只出现在实现了排除 / 恢复的发行版上；
  它必须是**布尔**（`true` / `false`），形状判据在
  `crates/Nous/Server/tests/context_edit_sse.rs`（`ctx168_the_capability_gate_is_a_boolean_and_the_route_is_registered`）。
- 扩展的可观察状态：`pi.ext` 文档 + `POST /v1/extensions/reload` 之后注册表重新发布
  （能力表在 reload 后**不变**：它描述发行版，不描述某次装载）。

<!-- agent-capabilities:start -->
```json
{
  "contract": 2,
  "snapshot": {
    "cut": "seq",
    "fields": [
      "session", "generation", "live", "entries", "tasks",
      "submissions", "documents", "signals", "context"
    ]
  },
  "events": {
    "identity": [
      "sessionId", "seq", "taskId", "submissionId", "requestId",
      "callId", "parentCallId", "messageId", "entryId"
    ],
    "runIdentity": "live.run.taskId",
    "seq": { "last": "seq", "first": "seqFrom", "gapsAreLossless": true },
    "slowConsumer": "disconnect"
  },
  "features": {
    "signals": true,
    "approvals": false,
    "steer": false,
    "followUp": true,
    "reset": false,
    "handoff": false,
    "contextExclusions": true,
    "compaction": { "configure": true, "manual": false, "auto": false, "triggers": [] },
    "nestedTools": { "snapshot": true, "events": false },
    "backgroundTasks": { "observe": true, "signal": true, "abort": false }
  },
  "whenBusy": {
    "accepted": ["queue", "interrupt", "followUp"],
    "aliases": { "followUp": "queue" },
    "unsupported": ["steer", "reject"]
  },
  "extensions": {
    "protocol": 4,
    "stateDocument": "pi.ext",
    "reload": true,
    "probe": true,
    "registryRefresh": "reload"
  }
}
```
<!-- agent-capabilities:end -->

判据：`crates/Nous/Server/tests/client_contract.rs` 的 `capabilities_declare_agent_granularity`
（逐键）与 `the_agent_capability_block_in_wire_md_matches_the_declaration`（**本文件这段 JSON
与编译器里的常量逐字段相等** —— 文档不是散文）。

#### 启动续写：`resumeOrphans`（#113）

引擎重启后自己接着写完上一辈子被打断的那一轮。**没有新端点、没有新 SSE 事件**：
续写的正文仍走 `message_update`（同一个 `pi.live.generation.message`），收尾仍走
`message_end`；客户端零改动。

- 判据窗口：**这一轮生成死了多久** —— 锚是 `pi.live.generation.startedAt`（见下一条），
  距今 ≤ 10 分钟；老文档没有这个键时回退到该会话最新一条 entry 的 `model[].timestamp`。
  每次启动最多接管 3 条；同一条会话最多接管 **3 次（含第一次接管）**。
  窗口外 / 超上限 / 次数用满 → 仍按今天的语义补一条 `reason:"abandoned"` 的终态 entry
  （终态五值不变）。
- `pi.live.generation.startedAt`（`#113` 新加的键，epoch ms，**加法**）：这一轮**开始生成**
  的时刻，起轮时写一次。客户端**一律忽略**它（老客户端读到未知键也不会坏）；引擎用它算上面
  那个窗口，也用它当接管的屏障。缺省（#113 之前写的库）意味着「不知道」，按回退锚算。
- 续写期间的帧仍是 `message_update`，但变更类型是 `text_delta`（**追加**）：库里的半截正文是
  `pi.live.generation.message` 的基线，每次 partial 提交都是「基线 + 增量」。客户端**不需要**
  改代码 —— 关键是它不会收到把正文抹掉再长回来的 `block`。
- 接管**不写第二条 `pi.user`**：复用原来那条 `input/queued` submission（`submissionId` 不变）
  与原来那条用户 entry；终态 entry 的 `reason` 是 `done`，`settle_submission` 用原 submission id。
- 半截回答留在 `pi.live.generation.message`（不落 entry），续写时作为 assistant prefill 交给
  provider，终态 entry 里是「半截 + 续写」拼起来的全文 —— 历史里仍只有一个 assistant 气泡。
- 重启点落在「一个字都没生成」（`pi.live` 还不存在）时，接管等于**重跑整轮**：用户会看到
  等一会儿之后从头吐字（`docs/decisions.md` 2026-11-30 那条的 R9）。
- 客户端不该把它当开关，也不该据 `resumeOrphans:false` 做降级 —— 它只是自述。

#### POST /v1/sessions/:id/archive

body 空。回 200 `{"gen":"20261113","ids":[699],"rows":17}`。

- `gen` 是 8 位 `YYYYMMDD`，`rows` 是复印进去的条数。**客户端不读回包**（`Value` 收着），
  刷新靠重拉 `/v1/sessions` 和 `/v1/archive` —— 别拿回包自己改本地列表。
- **本库口径（#67）**：归档后 `/v1/sessions` **仍返回该会话**，带 `archived` 墓碑
  `{at, gen, purged:false}`；捞回后墓碑回到 `null`。旧引擎的「默认隐藏 + `?archived=1`」
  在本库不实现 —— 墓碑是事实源，显示/隐藏由客户端按墓碑决定，别在这里悄悄滤行。
- 失败：忙（会话有非终态任务）/ 有活后代 → 409 `{error}`，正文列出活分支。原样显示，别改写。

#### POST /v1/sessions/:id/purge

body 空。回 200 `{"purged":[699],"gen":"20261113","rows":6}`。**真删**，不可撤销。

- **必须先归档**；会话闲置、分支里没有活后代也是引擎的前置条件。不满足返回 409 / 400，
  形状还是 `{error}`，照原文显示。

本库口径（#64 + #67）：**必须先归档**（有 `archived[id]` 墓碑，否则 409）。一次事务删干净
conversations / entries / tasks / submissions / documents / document_revisions 与该会话的
pins / unread 条目，墓碑改写成 `archived[id]={at, gen, purged:true}`；`record_ids` 不删（id
永不复用，见 `docs/decisions.md`）。会话不存在 → 404，已 purged → 409。

#### GET /v1/archive

回 `{"gens":[{"gen":"YYYYMMDD","items":[…]}]}`，一个 `gen` = 一份 `gen-YYYYMMDD.db`，
组标题就写 `11月10日 · gen-20261110.db`。item 形状：

```
{ id, parent: {id, at} | null, entries: number, last: {id, kind, text} | null,
  name, archived: null | {at, gen, purged}, live: bool }
```

我们依赖：`id` `name` `archived` `live` `parent` `entries` `last`。

- `archived` 为 `null` ⇔ **没有墓碑**（捞回之后被抹掉）；有对象才谈「归档过 / 撕过」。
- `live` 是「活库里这行还在」，**引擎算好的**，客户端不推。
- 四态判据（客户端依赖它，照面板页 `mcfpqm` 的 `stateOf`；四态在真引擎上都实测出现过）：

| 判据（按顺序判） | 态 | 界面 | 给什么动作 |
|---|---|---|---|
| `archived.purged` | 已销毁 | 「已销毁」 | 打捞 |
| `live && archived` | 原件在 | 「原件在」 | 撕原件 |
| `live && !archived` | 已捞回 | 「已捞回」 | 无 |
| 其余 | 无墓碑 | 「无墓碑」 | 打捞 |

`purged` 必须**先判**：已销毁那条 `live` 也是 false 且 `archived` 也在，顺序反了会推成「无墓碑」。
四态**只看 item 自己**，别拿「id 在不在主列表里」当判据 —— 两份判据一定会分叉。

#### POST /v1/archive/:id/restore

body `{"gen":"YYYYMMDD"}`（哪一份复印件，取自 `GET /v1/archive`）。
回 200 `{"restored":[699],"gen":"20261113","rows":17}`。

- 捞回来之后 `/v1/sessions` 里那条**真的回来了**；`/v1/archive` 里它的 `archived` 变 `null`、
  `live` 仍是 true（「已捞回」）。
- **对「原件还在」（`here`）的会话返回 500，不是 409**：
  `{"error":"会话 699 已经在活库里 —— 不用捞"}`。所以 UI 只在「已销毁 / 无墓碑」上给「打捞」——
  这个约束是引擎强制的，不是产品挑的。
- 四个动作的回包都是同一形状 `{<动作过去分词>: [ids], gen, rows}`，客户端一律不读。

### presets：模板 / 预设（#60 · TS 内核同形）

模板私库（`NOUS_PRESETS`，默认 `/opt/Nous-Template`）的 HTTP 面。**盘是唯一真相**：
`<root>/sections.json` 定段，每条住在 `<root>/<段>/<名>/<该段的清单文件>`。
段清单里 `manifest` / `checker` 两列决定用哪个文件、跑哪套形状闸：

```
{ v: 1, sections: [ { id, title, manifest, checker, summary? } ] }
```

`Session-Template` → `preset.json` / `preset`；`Ultimate-Template` → `ultimate.json` / `ultimate`。
段 ID **就是文件夹名**（目录名 = git 路径 = URL 段），没有「默认段」这种隐式状态：
认不出来的段一律 `404`，不猜、不退回第一段。没有 `sections.json` 的老仓按目录名兜底两段。

#### 端点表

| 方法 + 路径 | 语义 |
|---|---|
| `GET /v1/presets` | 段清单：`{ root, sections: [{ id, title, count, manifest, checker }] }` |
| `GET /v1/presets/model` | 预设能引用的模型清单（只读，沿用原状） |
| `GET /v1/presets/:section` | overview（名册 + 归档 + 词表 + 仓状态），见下 |
| `GET /v1/presets/:section/order` | 盘上的排序表 `{ order: [...] }` |
| `PUT /v1/presets/:section/order` | 整段顺序，一次写全（幂等） |
| `GET /v1/presets/:section/categories` | 段内类别名册（含零计数类别）+ 每条挂着的类别 |
| `POST /v1/presets/:section/categories` | 词表增 / 删 / 改名：`{ op, name, to? }`，连带改预设挂着的类别 |
| `POST /v1/presets/:section/category` | 改**一条**预设挂着的类别：`{ name, category }` |
| `POST /v1/presets/:section/create` | 起手式三种：`spec` / `from: "device"` / 空白，见下 |
| `POST /v1/presets/:section/rename` | 改名：目录 + 清单 `name` + 引用它的终极模板 `session`，一次做完 |
| `POST /v1/presets/:section/archive` | 归档：搬进 `<段>/.archive/<名>/`，body `{ name }` |
| `POST /v1/presets/:section/restore` | 从归档搬回，body `{ name }` |
| `POST /v1/presets/:section/purge` | 彻底删除归档副本（不可逆），body `{ name }` |
| `GET /v1/presets/:section/validate` | 只读校验（`?name=` 或 POST `{ spec }`）：形状 + 引用，回 `{ ok, errors, warnings, spec, resolved }` |
| `POST /v1/presets/:section/validate` | 同上（草稿用 `spec`） |
| `GET /v1/presets/:section/resolve` | 只要解析结果：`{ ok, errors, warnings, resolved }` |
| `POST /v1/presets/:section/resolve` | 同上 |
| `GET /v1/presets/:section/files` | 一条预设目录里的文件：`?name=` → `{ files: [{ path, size }] }` |
| `GET /v1/presets/:section/file` | 单个文件原文：`?name=&path=` → `{ text, etag }` |
| `PUT /v1/presets/:section/file` | 写回单个文件：`{ name, path, text, base? }`；写清单先过形状闸 |
| `GET /v1/presets/:section/pending` | 仓状态 + 待提交单元（一条预设一个 unit） |
| `POST /v1/presets/:section/sync` | 提交这一段（可给 `paths` / `message`） |
| `POST /v1/presets/:section/publish` | 形状闸 → 提交这一段；闸不过一个字节都不动 |
| `POST /v1/presets/:section/reload` | 重扫（本库没有常驻名册，重扫 = 每次读都扫） |
| `GET /v1/presets/:section/:name` | 单条原文 + `ETag`（= `version`） |
| `PUT /v1/presets/:section/:name` | 建或覆盖；`If-Match` 缺失=新建、匹配=覆盖、不匹配=412；`?dry_run=1` 校验不落盘 |
| `PATCH /v1/presets/:section/:name` | 元数据位：`{ archived }` / `{ name }` / `{ category }` / `{ order }` |
| `DELETE /v1/presets/:section/:name` | 软删 = 搬进 `.archive/`（盘保留） |
| `POST /v1/presets/:section/:name/copy` | 复制成新名，body `{ name, requestId }` |
| `GET /v1/presets/:section/:name/revisions` | 引擎内修订清单：`n` / 时间 / `actor` / `sha` / 摘要 |
| `GET /v1/presets/:section/:name/revisions/:n` | 某一版原文（diff 由 Desk 算，无状态） |
| `POST /v1/presets/:section/:name/rollback` | 回到第 `n` 版，原子写一次修订，body `{ n, requestId }` |
| `POST /v1/presets/Ultimate-Template/launch` | #82：手动起一条终极模板（跳过触发器判定，`forced:true`） |

#### `GET /v1/presets/:section` 的回包

```
{ section, title, root, repo: { head, dirty, ahead, behind, remote, error? },
  presets: [...], archived: [...], categories: [...] }
```

每条 preset（**清单即详情**）：

```
{ name, summary, description, category, spec, specError, tracked, dir, resolved,
  version, sha, order }
```

- `spec` 是**整份清单 body**（扁平：`model` / `thinkingLevel` / `skills` / … 在顶层），
  不是再包一层 `spec` 键。老条目里如果真有一个嵌套 `spec` 键，形状闸会报「不认识的键」。
- `specError` 非空 = 这条**自己写坏了**（JSON / 形状），红；`null` = 形状通过。
  **引用失效不算 `specError`** —— 那是「现在开不了」，由 `resolved` 报 `invalid`。
- `tracked` = HEAD 里有 `<段>/<名>`；`false` = 盘上有、仓里没（未发布）。
  没有 git 仓时一律 `false`（诚实：无从判「仓里有没有」）。
- `dir` 是预设目录的真实绝对路径。
- `resolved` 是引擎算好的解析结果，形状见下。形状坏了的条目不 resolve（`null`）。
- `version` 是乐观锁的 ETag；`sha` 是清单**文件字节**的 sha256（不是某个字段）。
- `order` 是排序表里的位置；表里没有的是 `i64::MAX`。

`resolved`（会话模板）是七个维度 + 两个附加位：`model` / `thinking` / `skills` /
`extensions` / `template` / `cwd` / `machine`，每维都带 `state`（`ok` / `auto` / `invalid`）
和 `ref` / `value`；`model` 另带 `thinkingLevels`（编目里那几档），`template` / `cwd` /
`machine` 另带 `mode`（`default` / `none` / `picked`）；`readOnly` 是布尔；`absence` 是
八个「键在不在」的布尔值（给面板画 chip 用，不参与判定）。字段名以
`crates/Template/PresetsAdmin/src/resolve.rs` 为准 —— 这里不抄第二份。

- `state` 只有三值：`ok`（钉住了 / 走默认，两种都成立）、`auto`（**只有 `model`**：
  没钉模型，跟设备默认走）、`invalid`（引用失效，现在开不了）。
- 三态展开成四种可读形状：`template` / `cwd` / `machine` 的 `mode` 是
  `default`（键缺席）/ `none`（显式 `null`）/ `picked`（字符串）。`template: "auto"`
  归一成 `default`（唯一被规范化掉的魔法值）。
- 档位钉了模型但不在它那几档里 → `thinking.state = "invalid"`，**值不改**（不静默夹档）。
- 名牌（`prompt:<名>` / `skill:<名>`）混进 `extensions` → `invalid`。
- **能否启动的判据全是引擎算好的**：`resolved.*.state === "invalid"` 或 `specError` 非空
  → 不开。客户端不自己拼规则。

`resolved`（终极模板）：`{ name, trigger: { state, ref, value, version, params: [...], unknown: [] },
session: { state, ref }, enabled }`。`params[].state` 是 `ok` / `invalid` / `missing` / `default`；
`unknown` 是「触发器已经没有这个参数了」的键名。

`archived[]` 是 `{ name, summary, category, archivedAt }`（`archivedAt` = 目录 mtime，epoch ms）。

`categories` = 词表（`<段>/categories.json`）∪ 每条挂着的类别，去重后**父在子前**。
本库没有 ICU，同级按码点排（TS 内核用 `localeCompare('zh-CN')` 按拼音）；层级关系一致，
客户端按路径建树，不靠绝对序。

#### 写端点的共同约束

- 形状闸与 TS 内核同一套：未知键必须报错（拼错的键 = 那条设置静默没生效）、`v` 必须是 `1`、
  `name` 必须等于目录名、`category` 必须是字符串数组。`model` 只能有 `provider` / `modelId`。
- 写端点整段串行锁；`requestId` 是幂等锚：重放回第一次的回执，`version` 不涨。
- 修订落在 `nous-plugins.db` 的 `presets_revisions` 表（`section` / `name` / `n` / `sha` /
  `body` / `actor` / `at` / `request_id`），**不是私库 git 历史**。`rollback` 替代 `git revert`。
- 归档是**搬目录**：`<段>/<名>` ↔ `<段>/.archive/<名>`。归档不删文件，还原就是搬回来。
- 排序表是 `<段>/order.json` 的 `{ v: 1, order: [...] }`（文件不是目录，扫描器不把它当条目）。
  `GET /presets/:section` 的 `presets[]` **已经按它排好** —— 客户端别自己再排一遍。
- `publish` / `sync` 走 `nous_repo`（唯一的 git 进程面）。没有 git 仓时 `pushed: null`，
  不拿 `{}` 冒充「有一笔提交」。
- `create` 的起手式：`spec` 整份原样落 → 再盖 `v` / `name` / `summary` / `category`；
  `from: "device"` 时补上设备默认模型；什么都没有 = 空白（可选键都不写）。
  终极模板还要 `trigger` / `session`，并在落盘前过**引用闸**（触发器在不在、参数对不对得上、
  会话模板在不在）—— 存一条引用已经坏掉的行等于造一条红卡。

### GET /v1/combos/:section · PATCH /v1/combos/:section/:name

组合（终极模板里「触发器 + 会话模板」那一条）的开关面。**段只有一个值：`Ultimate-Template`**
（`Session-Template` 的条目是「开一条会话用什么」，没有触发器，不是组合；传它一律 `400`，
不静默返回空清单）。名册由扫 `<root>/Ultimate-Template/<name>/preset.json` 得出
（`<root>` 是 `NOUS_PRESETS`，与 `Presets` 共用数据根），进程内不留常驻名单。

`GET` 回 `{ combos: [...] }`，每条：

```
{ name, trigger, params, session, enabled, problem }
```

未知字段原样透传（`serde_json::Value` 收着，不 `deny_unknown_fields`）。

- `enabled` 是**引擎算的**：`spec.enabled !== false`（缺省 true）**且**引用的 trigger /
  preset 存在可用；算不出来则 `enabled=false` 且 `problem` 写人话。客户端只显示 + 写穿，
  不自己拼规则。
- `params` 是对象（字符串 / 数字 / 布尔）；`session` 指向 `Session-Template` 段的名字。
- `problem` 是字符串：写坏 / 引用没了都在这里说清楚，页面照原文显示。

`PATCH` 只改 `{ enabled: true|false }`，不碰别的字段、别的组合。必带 `If-Match`
（版本不匹配 → 412）与 `requestId`（幂等锚：重放回第一次回执，`version` 不涨）。
回包 `{ name, trigger, params, session, enabled, problem, version, requestId }`；
写的是 `spec.enabled` 那一位，不是新增一份开关表。
**文件里没有 `spec` 对象时补一个 `{}` 再写**（老条目就是这样），不回 400 ——
「没有 spec」是旧形状，不是坏数据。

> 旧版 `POST /v1/combos/:name/enable` 与 `/disable` 已取消：`enabled` 是一个字段，不是
> 两个动作，两条路径等于给同一个位开两个入口。只留一条 `PATCH {enabled}`。

### POST /v1/combos/:section/:name/fire（#82）

试跑一次组合：用 `#73` 的 `evaluate` **问一次触发器**，判定 `fire:true` 才建会话；
不 fire 就不建会话（`Sessions` 条数不变），也不写血缘。只在 `Ultimate-Template` 段上成立。
body 必带幂等锚 `requestId`。回包给判定结果 `fired`、人话 `reason` 和可选 `sessionId`；
不 fire 时 `sessionId` 为 `null`。

起会话时写血缘 `origins`：`{ultimate, trigger, at, forced:false}`（#74，与点火路径同一条
`record_origin`）。`requestId` 重放回第一次回执，不新建会话、不追加血缘。

### GET /v1/models

返回默认模型 + 模型列表。

字段形状以 `crates/Nous/Server/tests/wire_shapes.rs::models_response_pins_default_and_item_field_shape` 为准（本文件只索引端点与约束）。

- `default` 是**盘上那只眼当前指着的**模型，不是我们的默认值。
- `thinkingLevels` 从少想到多（`off` … `max`），**每个模型不一样**。换模型必须按新模型的表
  重新夹档位（`off` 一定要在表里，没有就退成 `off`）。
- 242 个模型是常态 —— 模型那一列必须能滚，别想着一次画完。
- #65：多一个 `catalog` 诊断块（字段形状见 `crates/Nous/Server/tests/device_endpoints.rs`）。
  `missing` + `items: []` 是**诚实空表**（没有编目来源），客户端别把它当成「加载中」无限重试；
  `ok` 时 `source` 指明是内联（`NOUS_MODELS`）、文件（`NOUS_MODELS_FILE`）还是远端（`remote`）。
- #79：远端刷新成功后内存里的编目优先于文件来源；`fetchedAt` / `error` 由刷新写入。
- #129：真装配（`NOUS_PROVIDER` 不是 `faux`）下 `items` 从**已绑定供应商运行时**投影，
  不是元素库全集：密钥解不出来的供应商**不在清单里**（点了也 503，清单不许骗人），
  所以 `default` 也必须真的在 `items` 里，否则回 `null`（不许把不可用的模型当默认值发下去）。
  一条供应商都没绑上时是诚实空表（`items:[]` + `default:null` + `catalog.state:"missing"`）。
- #129：`items[]` 多一个 `input`：模型登记的输入模态，`["text"]` / `["text","image"]`，
  没写就是纯文本。`GET /v1/models/elements` 的 `items[]` 同形（两条数据面不许分叉）。

### POST /v1/catalog/refresh

拉一次远端编目写进本地缓存，回 `{ default, items, fetchedAt, error? }`。
远端入口是 `NOUS_CATALOG_BASE`（`{base}/models.json`）+ `NOUS_CATALOG_TOKEN`（Bearer）。
字段形状以 `crates/Nous/Server/tests/catalog_refresh.rs` 为准（本文件只索引端点与约束）。

- 成功：远端三条就回三条，`fetchedAt` 非空，`error` 缺席；`/v1/models` 立即换成新表。
- 失败（含 HTTP 500）：**回 200 但带 `error`**，`items` 仍是旧表，绝不把模型表清空。
- 密钥只在内存的请求头里过一手：不落盘、不进日志、不进响应、不进会话记录。换密钥刷新即可。

### PUT /v1/default

body `{ provider, modelId }`，写回同一份编目的 `default` 字段，回 `{ default, wrote: true }`。

- 模型不在 `items` 里 → 400（`{ error: string }`），不许写一个不存在的模型。
- 写是原子的（临时文件 + rename）：写入过程中断，旧文件与 mtime 不变。
- 内联编目（`NOUS_MODELS`）没有文件路径可写 → 400，改用 `NOUS_MODELS_FILE`。

### GET /v1/skills

`{ root: string, present: boolean, missing: string | null, categories: string[], repo, skills: [...] }`。
`root` 永远是解析后的路径（未显式要求「不要数据根」时不会是 `null`）；目录不存在时
`present=false` 且 `missing` 给一句人话，`skills=[]`。服务端只读，不建目录、不写私库。
技能那条：

```
{ name, path, description, dir, file, hidden, category: string[], tracked, load: { state } }
```

- `path` 是条目在 `Skill/` 根下的**相对目录**（`工程/事故/incident-postmortem`
  或 `ask-matt`）；`name` 永远只是最后一段，也是会话里的键（`skill:<name>`）。
- `category` 是**单值**、从目录推导（`[]` = 未分类，住在 `Skill/` 直下）。`SKILL.md`
  frontmatter 里的 `category` 不再是真相；不一致由内容仓的 lint 报错。
- **只列 `load.state == "ok" && !hidden`**。`hidden` 是 `disable-model-invocation`，
  勾上也不会动；`state != ok` 的加载不出来。
- `categories` 只是词表，和技能身上挂的 `category` 取并集才是栏里该有的那些。
- `?usage=1`（#85）：反查模式，回 `{ <技能名>: [<会话 id>, ...] }` —— 谁在用这个技能。
  没人用就回 `{}`（空映射，**不是 404**）。不带该参数仍是上面的技能目录形状。

### 资源仓管理面：`/v1/{skills,prompts,extensions}/{files,file,create,publish}`

Desk 的三个编辑页（技能 / 提示词 / 扩展）共用这一副骨架：列清单 → 读 → 存 → 新建 → 发布。
文件读写与 git 语义都复用 `nous_repo`（`/v1/repos/:repo/*` 的同一套），这里只是按条目目录
切片的翻译层。**所有写端点都不自动 commit**：落盘归 PUT，提交归 publish。

| 方法 + 路径 | 语义 |
|---|---|
| `GET /v1/{kind}/files?name=` | 回 `{name, files:[{path, size}]}`。`path` 是**条目目录内**的相对路径，递归到底（不截层数），跳过点开头与 `node_modules`，单次最多 200 个、单文件 >512KB 的不列。条目不存在 404。 |
| `GET /v1/{kind}/file?name=&path=` | 回 `{name, path, text, etag}`。`etag` 是内容 sha256（写回时当 `base`）。二进制（含 NUL）/ 非 UTF-8 → 400，路径含 `..` / 绝对路径 → 400。 |
| `PUT /v1/{kind}/file` | body `{name, path, text, base?}`。`base` 给上就是 If-Match：与磁盘现状不符回 409（不静默覆盖）；省掉 = 新建/硬写。回 `{name, path, etag, created}`。 |
| `POST /v1/prompts/create` | body `{name, summary, category?, body?}`。落 `<category>/<name>/PROMPT.md`（不给正文就写 `# <name>`）+ `<category>/<name>/nous.json`（`summary` 在这里）。`category` 是**一个**路径（数组取首个；空 = 未分类落根）。201 回 `{name, path, files}`，`path` 是相对目录；重名 409，`summary` 空 400。 |
| `POST /v1/skills/create` | body `{name, description, category?}`。落 `<category>/<name>/SKILL.md`（frontmatter 带 `name`/`description`）+ `<name>/nous.json`（`summary` 是空串）。`category` 是**一个**路径（数组取首个；空 = 未分类落根）。201 回 `{name, path, files}`，`path` 是相对目录；重名 409，`description` 空 400。 |
| `POST /v1/{kind}/duplicate` | body `{name, to}`（`{kind}` 目前是 `skills` / `prompts`）。整目录复制一条（含子目录 / 附件，跳过点开头与 `node_modules`），把 `nous.json` 的 `name`（技能另改 `SKILL.md` frontmatter 的 `name:`）改成 `to`，**不提交**。201 回 `{name, to, files}`；源不存在 404，目标已存在 409，名字不合法 400。 |
| `POST /v1/{kind}/publish` | body `{message?}`（可省）。把私库里 dirty 的路径交给 `nous_repo::commit`（内容闸 + pathspec 防搭车 + push 都在那层）。回 `{commit, pushed, refs}`；只有「已提交没推」时只 push（`commit:null`）；没有改动回 400。默认文案随仓：`skill: 更新技能仓库` / `prompt: 更新模板仓库` / `extend: 更新扩展仓库`。 |

- `{kind}` 三值：`skills`（`NOUS_LIBRARY/Skill`）/ `prompts`（`NOUS_LIBRARY/Prompt`）/
  `extensions`（私库键是 `extend`，根 `NOUS_LIBRARY/Extension`）。扩展的 `create` 不在这里 ——
  它在 `/v1/extensions/create`（#84，带骨架与运行时），`files` / `file` / `publish` 共用本表。
- 名字规矩沿用旧面板 `checkName`：`^[a-z0-9][a-z0-9._-]*$`、≤64 字，且不许撞仓库根
  的保留名（`index.json` / `nous.json` / `SKILL.md` / `PROMPT.md` / `sources.json` / `node_modules` …）。
- 私库没装配（`NOUS_LIBRARY` 下对应 kind 目录不存在）→ 409，不退回空 200。
- 判据见 `crates/Nous/Server/tests/resource_admin_endpoints.rs`。

### POST /v1/repos/{repo}/commit

body `{paths, message, request_id}` → `{commit, pushed, refs}`。`paths` 是**仓根相对**
（`GET /v1/repos/{repo}/pending` 的 `units[].paths` 原样给回去）。

- 按 pathspec 限住，**不** `git add .`：只有工作区里真在的路径才 `add`，删除 / 改名靠
  `git commit -- <pathspec>`；`changed_paths` 既认精确路径也认**目录前缀**（porcelain 只列文件）。
- 这些路径都没有可提交的改动 → **400**（不是 500）；仓不存在 → 404。
- `request_id` 是幂等锚：同一锚重放回第一次的回执，不落第二条提交。
- 只有「已提交没推」的内容不走这里 —— `POST /v1/{kind}/publish` 在没有 dirty 路径时只推。

### POST /v1/repos/{repo}/categories

类别就是目录（合仓之后），所以建 / 改名 / 删类别是**目录动作**，不再是模板系统那份词表。

body `{op: "add"|"rename"|"remove", from, to?}`，回
`{op, from, to, moved, categories}`：

- `moved` 是被挪了目录的条目名（排序），`categories` 是改完之后盘上真有的类别路径（父在子前）。
- `add`：建 `<from>` 目录（父目录一起建）；已存在 409，空名 400。
- `rename`：`<from>` 整棵改成 `<to>`，**子类别跟着改前缀**（`写作/长文` → `文字/长文`），
  被挪条目的 `nous.json` 的 `category` 一并改写；目标已存在 409，源不存在 404。
- `remove`：`<from>` 整棵删掉，里面的条目**挪回 kind 根、清成未分类**（撞名落 `name-2`）——
  不删内容，删条目是 `archive` / `purge` 的事。
- 只动工作区、**不提交**（与 create / duplicate 同规矩），发布走 `POST /v1/{kind}/publish`。

### GET /v1/extensions

正常回真装载清单（#81 解冻，不再是 `{ items: [] }` 的冻结占位）：

```
{ items: [{ name, version, kind, loaded, pid, state, error? }] }
```

- `name` / `version` / `kind` 来自扩展自己的 `nous.json`（`kind` 是 `category`，缺席给 `native`）。
- `loaded` = 清单 + 握手都过；装载失败也留一项（`loaded:false` + `error`），不静默消失。
- `pid` 是扩展子进程 pid（`u32`，没进程时 `null`）；`state` 是五态之一，进程死了但状态机
  还没推进时如实给 `crashed`（不是 `normal`）。`error` 只在失败/崩溃时有值。
- `draft`（#112）：**启用中**（`kind == native` 且清单装载成功）的条目给这个数 —— 盘上
  比上次**发布**多了几个**文件**不同（数文件，不数行；新建文件、删除文件、内容变了各算一处）。
  判定基准是发布端点推上去的那个快照（私库的上游跟踪引用；没配远端时退到 HEAD），
  只读 GET 顺带扫一次条目目录得到，不另建哈希缓存、不加端点。没发布过的新建条目
  → 盘上全部文件都算 draft。`0` = 与已发布一致，发布后回 `0`。文件集合与 `/files` 同一份
  遍历、同一个 200 文件上限（超过时 `draft` 是下限，按该上限截断）。
  **非 on 档位**（没装运行时、`legacy-js` / `invalid` / 装载失败 / `absent`）不给这个字段，
  客户端当 `0` 渲染。
- 源码根走 `<NOUS_LIBRARY>/Extension`（默认 `/opt/Nous-Library/Extension`；目录名来自内容仓的
  `library.json`，读不到就用内置默认），产物在源码根旁 `artifacts/`。
  没装配运行时（测试路由）仍回 `{ items: [] }`，不伪造内容。
- `?usage=1`（#85）回 `{ <扩展名>: [<会话 id>, ...] }` —— 扫会话记录里的 `extensions` 字段；
  没人用回 `{}`，不因为一个可选参数把端点判死。

### GET /v1/extensions/refs（#110）

卸载 / 归档前问一句「谁还在用这个扩展」。`?name=<name>` 必填，名字按注册表里的
条目名判断（含内置 `nous` / `skills` / `prompts` 与已卸载或归档的条目）；不存在 → 404。

```
{ refs: [
  { kind: "trigger" | "session", name: string, detail: string },
  ...
] }
```

- `kind` 只有 `trigger` / `session` 两值；`name` 是触发器或会话自己的名字（可空串）。
  `detail` 是给人看的一句话：触发器给周期 / 条件摘要，会话给日期 / 标题，只作展示。
- **只读**：不写任何库、不 spawn。触发器扫 `triggers.spec` 的规则列里 **`params` 的字符串值**
  （扩展名该出现的字段位；不扫 `schedule` / `on` 这类封闭枚举，避免同名误报），
  不读点火账本；删除 / 归档 / 真删的触发器不算引用。
  会话扫 durable 里 **active**（非 archived、非 purged）会话的 `settings.extensions`
  生效值 —— `extensions` 只能加不能减，空数组不是清空；请求里勾没勾不算，只看库里生下来的值。
- 没人用回 `{refs: []}`（干净，**不是 404**）。未被装配的 store / 会话源按空处理，
  不把「没装配」伪装成「没有引用」以外的状态码。
- 未知字段一律 `serde_json::Value` 透传，不加 `deny_unknown_fields`。

### POST /v1/extensions/reload

按盘上现状重装所有已装载扩展（真起新进程，pid 会变），回 `{ reloaded: [name, ...] }`。
失败的那一项保留旧进程与旧状态，错误进扩展自己的诊断；不返回假成功。
文件管理面（`{file,files,publish,create}`）由 #75 的 repo 层提供，不在这里重复实现。

### POST /v1/extensions/probe（#111）

跑一次**只读**探针：body `{ name }`，回
`{ steps: [{ step, ok, detail }], ok, elapsedMs }`。
`step` 五值封闭：`manifest` / `spawn` / `handshake` / `invoke` / `teardown`；
第一步失败即停，后面的步骤不出现。`detail` 是给人看的错误原文（例如
`handshake: handshake timeout 2000ms`），原样透出、不美化。
五步判定只在 `library-extend/src/probe.rs` **一处**，端点自己不判任何一步；
dev 的 `nous-ext-probe` 是场景判据，复用同一批真动作（manifest 装载 / 起进程 / 握手 /
一次调用 / kill），不另写五步合成。跑的是盘上现状，与 reload 同一语义：只在已注册
（启用中清单）的扩展上跑；未注册 / 已卸载 → 404（与 `refs` 同口径问注册表）。
**坏清单不是 404**：它停在 `manifest` 步红（`200 {ok:false}`）；只有 legacy-js 档位回
`422`，detail 带 `legacy-js` 与「需按 nous-ext-sdk 重写」的待重写语义，
不把它伪装成「重试能好」的探针失败。
探针进程独立、不进会话记录、不写任何库（`db: None`），teardown 必须
退干净；teardown 失败本身就是一步红。同名探针进行中 → `409`。
**30s 硬上限**（握手与调用预算被压到这个上限内）；超时按失败回，不挂死。

### 扩展状态文档 `pi.ext` 与帧协议 v4（#145 C2）

**「状态搬进提交，进程留在外面」**：扩展私有状态不再落在扩展进程自己的存储里，而是落成
会话里的 `pi.ext` 文档，与本次 tool-result **同一个 commit**。扩展进程只读宿主投影的已提交状态、
只返回新状态，不持跨调用可变状态。

文档 kind：`pi.ext`，与 `pi.agent` **同级**（都是 conversation 作用域文档）。

| 字段 | 值 |
|---|---|
| `kind` | `pi.ext` |
| `key` | 扩展名（每会话每扩展一份） |
| `scope` | `{kind: "conversation", conversationId}` |
| `history` | `rewindable` |
| `fork` | `asOf`（子会话从分叉点的状态起走，父后续改动不泄漏） |
| 值 | 全量 `{version, state}`（不是 delta；`version` 是扩展声明的状态 schema 版本） |

**帧协议 v4**（`PROTOCOL` 3 → 4）：host→ext 的 `section` / `tool` 帧多了三样通道：
`state`（本会话本扩展已提交的 `{version,state}`，没有就是 `null`）、
`snapshot`（等价 `api.snapshot()`：`{now, agent:{selected}, state}`，其中 `now` 是**注入的
Harness 钟**，不是进程 `SystemTime`）、`memo`（任务自己的 memos；hook memo 与任务 memo
共享一个命名空间，hook 作者给名字加前缀）。tool 的终帧 `result` 可带 `state`（新全量状态）
与 `stateVersion`（扩展 schema 版本），宿主把它们与 `pi.tool-result` 放进同一次提交。
握手回复带 `stateVersion`，宿主拿它与已提交文档的 `version` 比：**存的比支持的新就拒**
（`task_too_old` 同构，不静默降级）。

- **升级路径**：已装扩展要用 v4 SDK **重编**（旧二进制自报 v3，宿主 v4 握手即拒，
  `reason=protocol_host=4 protocol_ext=3`）。决定见 `docs/decisions.md` 2026-12-05 条。
- **fork**：`POST /v1/sessions/:id/fork` 现在会按每份 conversation 文档的 `fork` 策略复制
  （`asOf` 拿分叉点 entry 所属提交处的值、`current` 拿当前值、`initial` 不复制）；`pi.ext`
  用 `asOf`。
- **纯度纪律**：扩展只允许读宿主喂的已提交状态与注入的 `now`；**不许**持跨调用可变状态、
  取进程时钟 / 随机 / 环境变量。写在 SDK 的 `Section` / `Tool` 文档与探针判据里
  （`nous-ext-probe state-purity` / `state-resume` / `state-idempotent`）。

### 用量文档 `pi.usage`（#152 D3）

**花费的真相在文档域**：每会话一份 `pi.usage`，`/v1/stats/*` 的用量与账单只做投影
（spec §8.6）。会话第一次记账时铸造（`fork: initial` 的子会话从零起算），字段名照上游 camelCase：

| 字段 | 值 |
|---|---|
| `kind` | `pi.usage` |
| `scope` | `{kind: "conversation", conversationId}` |
| `history` | `rewindable`（as-of 读 = 该点的用量；**与上游 `latest` 的偏离见 decisions 2026-12-19**） |
| `fork` | `initial`（子会话从零起算，父后续花费不泄漏） |
| 值 | `{models: {"provider/modelId": Usage}, tools: {toolName: Usage}}` |

- **`models`**：assistant entry 的 `usage`（按消息自己的 `provider/modelId` 归桶），外加压缩摘要
  每次尝试的响应 `usage`（§8.7，那笔没有 entry）。
- **`tools`**：`pi.tool-result` 的 `usage`，按工具名归桶（工具的花费没有模型身份）；嵌套调用的
  结果提交也计在这里。
- **记账点 = 提交点**：每次 `commit` 一次变更、写整份 base（§8.6 `checkpoint: complete base on
  every change`），与产生它的 entry / 状态转换**同一个 commit**，不是事后补账。

### 扩展管理面（#84）：create / duplicate / install / uninstall / 类别 / usage / pending

人手动作都写在 `<NOUS_LIBRARY>/Extension` 这份内容仓目录里，git 发布与 pending 一律复用 #75 的
`/v1/repos/extend/*`，这里不重复实现。写端点都不自动 commit。

| 方法 + 路径 | 语义 |
|---|---|
| `POST /v1/extensions/create` | body `{name, category?}`。生成 `<name>/` 下三个文件：`nous.json` / `README.md` / `main.rs`。201 回 `{name, dir, files}`。名字已存在 409，非法名字 400。 |
| `POST /v1/extensions/duplicate` | body `{name, to, unbind?}`。整目录复制，只改 `nous.json` 的 `name`（`unbind=true` 时连 `file`/`entry` 一起改成 `to`）。其余文件字节不变。201 回 `{name, to, files}`。 |
| `POST /v1/extensions/uninstall` | body `{name}`。源码移到 `<NOUS_DATA>/extend-trash/<name>-<epochms>/`，并把名字写进 `<NOUS_DATA>/extend/deleted.json`（防 git pull 复活；名单是机器状态，不进内容仓）。运行时同步卸载。核心扩展 `nous`/`skills`/`prompts` → 400。回 `{name, trashed, deleted}`。 |
| `POST /v1/extensions/install` | body `{name}`。从垃圾站最新一份（没有就从 HEAD）装回 `<name>/`，经 #81 的装载入口起进程。回 `{name, state, from}`，`state` 是装载后的真状态。 |
| `GET /v1/extensions/categories` | 回 `{categories:[...]}`，读私库根的 `categories.json`（在私库里，随发布进历史）。文件不存在回空表。 |
| `POST /v1/extensions/categories` | body `{op:"add"\|"rename"\|"remove", name, to?}`。`rename` 同时改写所有挂它的扩展的 `nous.json.category`。回 `{categories, affected}`。 |
| `POST /v1/extensions/category` | body `{name, category}`。给一个扩展挂/改单值类别（`null` 清除），写 `nous.json`。回 `{name, category}`。 |
| `GET /v1/extensions/trash` | 回 `{items:[{name, entry, trashed_at, has_manifest, dir}]}`，读 `<NOUS_DATA>/extend-trash/`。`entry` 是目录名 `<name>-<epochms>`，`name` 从它切出来。新的在前。垃圾站不在内容仓里、不随发布走。 |
| `POST /v1/extensions/trash/purge` | body `{entry}`。**按条目删**（不按名字：同一扩展卸载过几次就有几份）。回 `{entry, removed}`，没有这份 400。不可逆。 |
| pending 三件 | **没有** `/v1/extensions/pending` 端点：**直接复用** `/v1/repos/extend/pending` / `/pending/diff` / `/pending/commit`，不另开实现。 |

- `<NOUS_DATA>/extend/deleted.json` 是删除名单而不是墓碑表：名字在里面，扫描就跳过这个扩展，
  即使 `git pull` 把目录带回来也不会复活。名单随机器状态走，重启后仍生效；升级前的
  `<Extension>/deleted-extensions.json` 照读一次（兜底不复活），写入一律走新位置。
- `categories.json` 是字符串数组；`nous.json` 的 `category` 是单值字符串（见 SDK 清单），
  不是 skills 那种数组。词表与扩展字段共用同一套字符串，不另造 id。
- 判据见 `crates/Nous/Server/tests/extension_admin_endpoints.rs`。

### GET /v1/search

`GET /v1/search?q=&kind=&limit=`（#85）：服务端一次扫描完成，**客户端不许逐会话拉正文**。

- `kind=sessions` 搜会话名 + entry 正文；`kind=documents` 搜 durable 会话文档名
  （`kind/section/name`）与正文；`kind=all`（默认）两者合并，新的在前。后者是会话内部文档的
  只读投影，与 #90 下线的内容端点无关。
- 回 `{ items: [{kind, id, title, snippet, at}], total, truncated }`。`kind` 是
  `"sessions" | "documents"`；`id` 是会话 id 的字符串 / 文档地址 `kind/name`；
  `snippet` 带命中上下文（前后各 40 字符），`at` 是 epoch 毫秒，来源不明给 `null`。
- `total` 是**命中总数**（不受 `limit` 影响）；`truncated = total > items.len()`。
- `limit` 默认 20、上限 100、最小 1（越界夹到边界）。大小写不敏感；`q` 先 `trim`，
  少于两个字符回 `400 {error}`（不许全表扫）。

#71 把「盘上真相」补上（只解析 `SKILL.md` 的 frontmatter，不碰 git）：

- `name` 缺省用目录名；`description` 可为 `null`；`category` 是字符串数组；
  `hidden` 来自 `disable-model-invocation: true`（条目仍全部返回，隐藏是渲染层的事）。
- `attachments` 是目录内除正文外的文件数，跳过点开头、`node_modules`、`test`。
- `load.state` 为 `problem` 时带 `detail` 原文 —— 缺正文或 frontmatter 坏都不能恒报 ok。
- `tracked` **可空，当前不提供（恒 null）**。判定要问 git，而本引擎不 spawn git；
  填 `false` 是撒谎。
- `repo` 块只给 `root` 与 `present`（#63 形状），**没有 git 状态字段**。
- `categories` 取词表与技能 `category` 的并集去重（`categories.json` 存在就读，不写回）。
- 判据见 `crates/Nous/Server/tests/skills_endpoints.rs` 与 `crates/Library/Skill/tests/scan.rs`。

#83：建会话 / `POST /v1/sessions/:id/config` 选的 `skills` 落在会话的 `pi.agent` 文档里，
起轮时按**选中顺序**读 `<skill>/SKILL.md` 正文（去掉 frontmatter）拼进 `pi.system` 的
`model[0].sections.prompts`。技能缺失 / frontmatter 坏只留 `skill: missing` / `skill: problem`
诊断，轮次照跑；只读会话照样注入。判据见 `crates/Nous/Server/tests/skill_injection.rs`。

### /v1/documents —— v1 不提供（#90 下线）

`documents` 的数据库文档与 12 条泛型端点已下线：内容真相只有四个私库的文件
（内容仓 `<NOUS_LIBRARY>/Skill` + `/Prompt`，以及模板私库 `NOUS_PRESETS`）。
本服务不注册任何 `/v1/documents/*` 路径，`/v1/_routes` 与 `/v1/capabilities` 不声明
`documents`；请求这些路径得到 404。判据见 `crates/Nous/Server/tests/documents_off.rs`。

### GET /v1/prompts

`{ default: string | null, root: string, present: boolean, missing: string | null, categories: string[], prompts: [...] }`。
`root` / `present` / `missing` 与 skills 同义：有路径但没目录是正常状态，不是 `null`。
模板那条至少有
`{ name, description?, category?, load: { state } }`。
字段形状以 `crates/Nous/Server/tests/prompts_endpoints.rs::prompts_lists_real_directories_and_names_an_unconfigured_default` 为准。

- 真读 `<NOUS_LIBRARY>/Prompt`：每个子目录一条 `path`，至少要有 `PROMPT.md` + `nous.json`；
  缺哪份就在 `problem` 里点名，不许把坏目录从列表里抹掉。
- `settings.json` 的 `default` 指向不存在的模板时照样回那个名字（不变成 null），
  并在 `problem` 里说清“不存在”。
- `prompt:<名>` 会话模板在起轮时把 `PROMPT.md` 正文放进 `pi.system` 的
  `model[0].sections.prompts`（见 `crates/Nous/Server/tests/prompt_injection.rs`）；
  模板缺失时轮次照跑，诊断以 `template: missing` 写进同一段。

- 和技能不是一回事：**模板是单值**（每轮都带的那份规则），技能是集合。所以列表里
  模板用单选框、技能用复选框 —— 形状本身在说能选几个。
- 仓库 `settings.json` 的默认值只用来**预勾**，选不选仍然是人的事。

### GET /v1/machines

`{ at, machines: [{ name, user, port, ips: [{addr,label}], addr, note, tags }] }`。

- #65：机器编目优先读 `NOUS_MACHINES_FILE` 给的 JSON；没有就用内置两台（形状不变）。

- 没有 `machine` 字段 = **本机**。名字要和创建请求里的 `machine` 对得上。
- 本库的静态编目不知道具体 `user` / `port` / `ips` / `addr`，就回 `null` / `[]` / `""` ——
  不编造地址。旧字段（`hostname` / `os` / `arch` / `triples` / `rustc` / `roles` /
  `annotations` / `items`）保留一版，客户端按任一套都能读到。

## 私库读写与发布（#75）

六套私库（`:repo` ∈ `presets | skills | prompts | extend | triggers | elements`）共用一套端点；文件 CRUD
在 `nous-repo` 的公共 API，HTTP 只暴露发布与读视图。字段形状以
`crates/Nous/Server/tests/repos_endpoints.rs` 为准（本文件只索引端点与约束）。

- `GET /v1/repos/:repo/status` → `{root, head, branch, ahead, behind, dirty, locked, remote}`。
  `remote` 是 `origin` 的 URL，没配远端给 `null`（与 `PresetsAdmin` 的 `repo_view` 同口径）；
  客户端靠它决定「在浏览器打开」画不画 —— 别拿 `root` 去猜远端。
- `GET /v1/repos/:repo/pending` → `{units:[{name, state, aheadCommits, paths[]}]}`，按目录单元分组。
- `GET /v1/repos/:repo/pending/diff?path=` / `history/diff?name=&hash=&path=` → `{before, after}`（全文，不是 git patch）。
- `GET /v1/repos/:repo/pending/commit?hash=` → `{hash, message, files[]}`。
- `POST /v1/repos/:repo/commit` `{paths[], message, requestId}` → `{commit, pushed, refs}`。
  `pushed` 三态 `true | false | null`，推送失败不能报 true；pathspec 防搭车。
- `GET /v1/repos/:repo/history?name=&limit=` → `{items:[{hash, at, actor, message}]}`，是私库 git 历史，
  与 `#60` 的引擎内 `revisions` 不同，不许混。
  #116 起每条还带 `version?` / `summary?`：读**该提交里**的 `<name>/nous.json`，清单里
  **有这两个键才出现**（键存在且是字符串就原样带，空串也带），缺键整个键省略（老客户端不受影响）。
- `POST /v1/repos/:repo/{archive,restore,purge}` `{name, requestId}` → `{commit, pushed}`。
  合仓后条目住在类别目录里（`<类别>/<name>`）：归档把它移到 `.<kind 根>/.archive/<name>`，
  并在条目的 `nous.json` 里写 `archiveOrigin`（原类别路径，未分类是 `""`）；`restore`
  按它搬回**原来的类别**。没有这一行的老归档落回 kind 根。目标已存在 → 409，不覆盖。
- `POST /v1/repos/extend/rollback` `{name, hash}` → `{name, hash, head, filesChanged:[path]}`：
  `git checkout <hash> -- <name>/` 后**停在盘上** —— 不 commit、不 push、HEAD 不变（与
  `/v1/presets/:section/:name/rollback`、`/v1/trigger-projects/rollback` 相反，那两个是
  checkout + 同段发布；扩展这边等用户再点 `POST /v1/extensions/publish`，同「保存 ≠ 发布」）。
  `hash` 必须是 `[0-9a-f]+`（**只认小写十六进制**）否则 **400**；
  提交不存在、或那条提交里没有 `<name>/` → **404 `该版本不存在`**（文案逐字，不带 hash）；
  `:repo` 不是 `extend`（含未知仓名）→ **404 `该仓不支持回滚`**；
  仓写锁被占（有发布在飞）→ **409**，不当成功、也不排队等（锁是**整仓**粒度：扩展的发布
  一次提交所有 pending unit，见 `docs/decisions.md` 2026-12-06 那条）。
  `head` 是**回滚之后** HEAD 的**全 sha**（40 位，与 `GET /v1/repos/:repo/status` 的 `head`
  同口径，不截短）；回滚不移动 HEAD，所以它就是回滚前的那个值 —— 带上它是让客户端不必再拉
  一次 `status` 就能说「HEAD 没动」。
  `filesChanged` 是**这次回滚实际动到的路径**（相对仓根，已排序去重），不是事后 `git status`
  的快照：① `git checkout <hash> -- <name>/` 之前的工作树 vs 目标提交的差异（含**回滚前就脏、
  被这次 checkout 覆盖掉的路径**）；② 目标提交里没有、HEAD 里有的**已跟踪**文件 —— 这些会被
  从盘上删掉（`git checkout` 只写目标提交里有的路径，不删多出来的），删掉的路径也进这个集合。
  **未跟踪文件一律不碰**（用户的草稿，确认层已经点名它们）。
  幂等天然（同一 hash checkout 两次结果相同），**不**收 `requestId`。

#### 变体（#76，只给 `skills` / `extend`）

绑定表是数据文件 `NOUS_DATA/variants/skills.local.json` / `NOUS_DATA/variants/extend.local.json`
（状态不进内容仓；没配 `NOUS_DATA` 时变体功能不装配，端点回 409）：
`{v:1, variants:{family:{id:{root,branch}}}}`，本地状态，不进私库发布。变体是仓库自己的
worktree + 分支：主干（main/master/HEAD）永远不许变。

- `GET /v1/repos/:repo/variants` → `{v, variants}` 原样回绑定表（缺文件回 `{v:1, variants:{}}`）。
- `POST /v1/repos/:repo/variants/bind` `{id, paths?}` → `{id, root, branch}`。分支存在就 checkout，
  不存在就 `-b`；未提交的改动从工作区拷到 worktree 并在变体分支提交。
- `POST /v1/repos/:repo/variants/unbind` `{id}` → `{id, removed:true}`；只解绑定，树还在。
- `POST /v1/repos/:repo/variants/branch` `{id, branch}` → `{id, branch, root}`；
  `main` / `master` / `HEAD` → 400。
- `POST /v1/repos/:repo/variants/publish` `{id, message, requestId?}` → `{commit, pushed, branch}`；
  只 commit/push 变体分支，主干不动。
- `POST /v1/repos/:repo/variants/prune` `{id, force?}` → `{unmerged, remoteBranch, removed:true}`；
  未合并且不带 `force:true` → 409，确认后删 worktree + 本地分支 + 远端分支。
- `GET /v1/repos/:repo/variants/usage?id=` → `[会话 id...]`：扫会话 `skills` / `extensions` 字段
  反查谁在用这个变体；没人用回空数组，不 404。

#### 上游追踪（#77，`:repo` 恒为 `skills`）

镜像是 `data/upstream/<name>/` 缓存（不进内核库），订阅清单 `sources.json` 在技能私库里，
`{v, sources:[{name,url,branch?,prefix?,version?,avatar?,credential?,license?,license_file?,tag?}]}`，整份替换后走 `/commit` 才进历史。
`credential`（#103）是元素库里一个 `kind:"credential"` 包的 id；缺省 = 匿名，见下面「凭证包」。
`version.commit` 是**锚**，只由 `pin` / `sync` 与首拉基线写，其余动作一律不改；
`tag`（#104）是给人看的**门面**（钉的 tag 名，缺省 = 无），上游删 tag / 改指向时门面失效、
锚仍在（`tag_orphan`）。顶层 `pin` 键是外部写者的锚别名，读进来折进 `version.commit`，
写出去只写 `version`（老文件不动、不迁移）。
`avatar`（#101）是 **owner 名**（文件按 owner 定位 `data/avatars/<owner>.png`），不是路径；
只有新增的 GitHub 源（`https://github.com/<owner>/<repo>` / `git@github.com:<owner>/<repo>`）
取图成功才写，取不到不写键（订阅照常成功）。
`license` / `license_file`（#105）由**每次 refresh** 重判：只看镜像 HEAD 根目录的
`LICENSE` / `LICENSE.*` / `COPYING` / `COPYING.*`（不区分大小写，不落工作树），
值是 `MIT` / `Apache-2.0` / `GPL-3.0` / `GPL-2.0` / `AGPL-3.0` / `LGPL-*` / `MPL-2.0` /
`BSD-2-Clause` / `BSD-3-Clause` / `custom`（有文件但认不出）/ `none`（看过、没文件）。
（只认 spec 列的五个家族：MIT / Apache / GNU GPL 系 / Mozilla / BSD；ISC / Unlicense 等一律 `custom`。）
`license_file` 是有文件时的文件名。**缺键 = 老数据没判过**（读端点不补键、不迁移）。

- `GET/POST /v1/repos/:repo/sources` → `{v, sources:[...]}`；GET 只读盘上正文，POST 整份替换（写盘不提交）。
- `GET /v1/repos/:repo/upstream` → `{sources:[{...,mirror,mirrorHead,pinned,cur,cur_sha,latest,latest_sha,behind,tag_orphan,newer,drift,bytes,entries,dead,dead_reason,license,license_file?}], errors}`。
  `pinned` / `cur_sha` 是认的 commit（同一件事，新老字段并存）；`cur` 是钉的 tag（无 → null）；
  `latest` / `latest_sha` 是**镜像 tag 清单**里最新的那一条（只读盘、不联网；没 tag / 没镜像 →
  null），`behind` = 认的这一版后面还有几个 tag（0 = 最新或算不出来）；`tag_orphan` = 钉的 tag
  已经不在上游清单里（锚还在）**或**还在但已改指向别的 commit。
  `license` **每行显式出现**（老数据没判过 = `null`，判过没文件 = `"none"`）；
  `license_file` 只在有文件时出现。`newer` = 远端 HEAD ≠ `pinned`（上次 check 的缓存）；
  `drift` = 镜像 HEAD ≠ `pinned`，或镜像工作区有手改（认的版本与看到的不是一版）。
  没有 check 过就 `newer:false`，打开面板不联网。

  `dead` / `dead_reason`（#102）：远端**确定**死了才标，`dead_reason` 是封闭枚举
  `repo-gone`（404 / not found、或远端答话但一个 ref 都没有 = 仓被清空 / 重定向到空仓）/ `auth-failed`（401/403、ssh 拒认）/ `unreachable`
  （超时 / DNS / 连不上）/ `moved`（410）。判据只有一份：`refresh` / `check` 实际出网后
  git 吐出来的错误分类，本地错误（盘满、镜像目录坏了）**不标**；`unreachable` 要连续
  `DEAD_STRIKES`（=3）次才升级，成功一次（`refresh` 或 **POST** `check`）就把计数清零；
  `GET …/upstream/:id/check` 是只读探测，成功失败都不改写 Health（一个 GET 不改任何状态）。证据落在
  `data/upstream/.health/<name>.json`（镜像目录之外 —— 首拉就失败时镜像根本不存在）。
  镜像还在（`mirror:ready`）的源标 dead **只报不降级**：`tree` / `file` / `adopt` 照常。
- `POST /v1/repos/:repo/upstream/{refresh,pin,check,sync}`：
  `refresh` 只拉不改 `pinned`（顺带抓 tag：`fetch --depth=1 --force --prune origin '+refs/tags/*:refs/tags/*'`，镜像里的 tag 清单要能离线现查；无 tag 仓会退回非深度补一次）；
  `pin {name, pin?|commit?, tag?, requestId?}` 是日常唯一写 `version` 的入口：
  `pin`（老客户端写 `commit`，两个都收）是任意 7-40 位 commit sha，缺省 = 镜像 HEAD；
  `tag` 可选，必须在镜像 tag 清单里且必须指向这一版（否则 400，回包带 `{tag,tags:[{t,sha,date}]}`）；
  pin 会把镜像 **checkout 到目标 commit**（#104 起认的版本与看到的版本不再分叉），回执
  `{ok,name,commit,pin,tag,version,checked_out,requestId}` —— `version` 每次真的钉成功 +1，
  同一个 `requestId` 重放回第一次的回执、`version` 不涨、盘一个字节都不碰；
  `check {name?}` 只 `ls-remote` 问 refs，写 `.git/nous-check.json` 缓存，不下载对象；
  `sync {name}` = refresh + pin 到远端 HEAD。首拉自动记基线是唯一一次非 pin 写入。
- `GET /v1/repos/:repo/upstream/:id/tags` → `{mirror, mirror_head, tags:[{t,sha,date}]}`：
  **只读镜像**（`git for-each-ref refs/tags`，不联网、不新增存储），按版本号新→旧排；
  annotated tag 的 `sha` 是剥壳后的 commit（钉它就是钉那一版）。镜像不存在 / 未拉过 / 无 tag
  仓 → `tags:[]` + `mirror:"missing"|"ready"`，不 500。
- `GET /v1/repos/:repo/upstream/:id/check` → `{latest, latest_sha, behind, checked_at}`：
  `git ls-remote --tags` 只查不拉不 checkout，**不落盘、不动镜像、不动 pin**（Desk 定时探新版
  专用，量小）。出网失败 → 200 `{latest:null,latest_sha:null,behind:0,checked_at,unreachable:true}`
  （语义与 #102 dead-link 一致：只是没问到，不在这条腿上判死）。

  `refresh` / `sync` 出网失败 → **502**，回包 `{error, source, kind}`（`error` 是人话，
  `kind` 同上封闭枚举 —— 老客户端只读 `error` 也还能用）。
  `check {name?}` 回 `{ok, checks, errors}`：批量（`name` 空）时坏的那条进
  `errors:[{source,error,kind}]`，其余照常进 `checks`；单条失败则直接回 502。
- `GET /v1/repos/:repo/upstream/tree?name=&path=` → `{items:[{path,sha,mode,size}], history}`（只读上游 tree）。
  #106：`history` 是这条技能（`path`）的导入历史，最近在前，空数组 = 没导过；`path` 为空（根目录）
  时恒为空数组。账本是内核 `data/adopt_history.json`（**不进用户技能仓**），追加式只记事实；
  `adopt` 时记一条，`purge`（真删除，不是 archive）时给对应那条补 `removed_at`。
  不要求这个源还在 `sources.json` 里；老仓没有账本 / 老版本 adopt 过的 → 空历史，零变化。
- `GET /v1/repos/:repo/upstream/file?name=&path=` → `{path,text}`（只读 upstream blob）。
- `GET /v1/repos/:repo/upstream/files?name=&path=` → `{files:[{path,state,size}]}`；
  `state ∈ same|diff|missing`，按 git blob sha 比本地正文。
- `upstream/tree|file|files` 的 `path` 在**镜像 HEAD 的树里不存在**时（上游删了 / 改名了 /
  本来就没有）→ **404**，`error` 是那句人话「这条技能在当前上游版本里不存在（可能已删除或改名）」，
  `kind` 是封闭枚举里的 `path-gone`（与 #102 的 `dead_reason` 同风格：只放分类，不放进程细节）。
  回包里**不许**出现 git 原文（`fatal: …`）—— 那是实现细节，不是给人看的。镜像目录坏了 /
  盘满仍是 500：归一判定只在 `upstream.rs::classify_path_gone` 一处，通用 git 出口不吞错。
- `GET /v1/repos/:repo/upstream/diff?name=&from=&to=` → `{name, from:{ref,sha}, to:{ref,sha},
  summary:{files,added,deleted}, files:[{path,state,from_path?,added?,deleted?,binary?}], truncated}`（#125）：
  **版本间**差异，只读 `data/upstream/<name>/` 镜像的 git 对象（`rev-parse` 解析 ref + `git diff
  --numstat/--name-status`），**纯只读、不出网**（不 fetch / 不 clone）。`from` / `to` 是镜像里真实存在的
  tag / 短 sha / 完整 sha / 分支名（`to` 缺省 = 镜像 HEAD）；`state ∈ added|deleted|modified|renamed`
  （`renamed` 带 `from_path`），二进制 `binary:true` 且**不带** `added`/`deleted`（`--numstat` 的 `-` 是
  「没行数」，不是 0）。镜像不存在 → **404**「先 refresh」；`from`/`to` 解析不出 → **400 + 现有 tag 清单**
  （与 pin 400 同口径）；`from == to` → `files:[]` + summary 全 0（不是错误）；条目 > 500 → 截到 500、
  `truncated:true`（`summary` 仍是全量总数）。
- `POST /v1/repos/:repo/upstream/{copy,adopt}` `{name,path,to?,requestId}`：
  抄一条上游技能（整目录 + 附件）；`adopt` 在 `nous.json` 写 `upstream` foot 标记
  `<source>/<path>@<sha>`，`copy` 只写 `copiedFrom` 便条、不写 foot。目标已存在 → 409，
  源不存在 → 400；写盘不提交，发布走 `/commit`。
  #106：`adopt` 回包多 `neighbors:[{skill,present}]` —— 正文里按词边界提到的同仓其它技能
  （`grill` 不命中 `grilling` / `grill-based`），`present` = 用户技能仓里已有一条同名目录。
  只报不代做，批量导入由客户端逐条走这条腿；`copy` 不扫邻居（`neighbors:[]`）。
  **#105 版权伴随文件**：`adopt` 时若 `license != "none"` 且有 `license_file`，把上游那份声明
  原样拷到技能目录旁 `LICENSE.upstream`（内容逐字节一致，**不进** `nous.json`、不进文件清单）；
  `none` 不拷也不拦（提示归 Desk 确认层），`custom` 照拷。
- `GET /v1/repos/:repo/upstream/states` → `{skills:[{name,source,path,local,remote}]}`：
  列表行挂 chip 的唯一依据；只列**导入过**的技能（`nous.json` 里有 `upstream` 脚标）。
  `local ∈ same|drift|unknown`（本地 vs 镜像那一版；`same` 还要求本地没有上游之外的文件）。
  `remote ∈ changed|same|unknown|orphan`（本地 vs 远端最新，读最近一次 check 的缓存）：
  `unknown` = 还没 check 过 / 拉不到那个 commit；#102 起**死链源下已导入技能的 `remote`
  一律 `unknown`** —— 上游死了就没有「远端最新」可言，不许拿上次缓存冒充 `same`；
  **`orphan`（#100）= 脚标指向的源已经不在 `sources.json` 里**，这条技能照常出现在
  `skills[]` 里，不许静默蒸发 —— 界面没 chip、治理页看不见就永远修不掉。
- `GET /v1/repos/:repo/upstream/avatar?owner=` → **`image/png` 字节流**（repo 里唯一非 JSON 回包）
  + `Cache-Control: max-age=604800`。缓存优先：`data/avatars/<owner>.png` 在就不出网、
  同 owner 幂等。owner 过 GitHub 白名单（字母 / 数字 / 连字符，≤39，`400`）—— 这同时是
  **SSRF 防线**：只拼 `https://github.com/<owner>.png?size=64` 一个固定模板，owner 不进域名 / 协议位。
  订阅表里没有这个 owner 的 GitHub 源（内网源）或取不到（5s 超时 / 上游 404）一律 **404**，
  客户端当「没有头像」处理，不回 500。
- `POST /v1/repos/:repo/upstream/purge` `{name}` → `{ok,name,removed,bytes}`：删
  `data/upstream/<name>` 整个目录。**`sources.json` 不动、已导入技能不动**（摘脚标是 Desk 的事）。
  名字过 `clean_name`（不合法 400）；源不在订阅表 → 404（和 pin 同款：宁可响得明显）；
  幂等：重复 purge 同名源回同一形状（`removed:false, bytes:0`），不写任何东西。
  `removed:false` 表示本来就没有镜像，也是成功。

- `:repo` 不在六值里 → 400；`If-Match` 不符 → 409（回包带磁盘当前正文）；内容闸失败 → 400
  且 `{field, problem}`，不 commit 不 push。推送失败不改盘上文件。

### 元素库：组 / 包（`/v1/elements`）

旧面板 `k3skws` 块的 Rust 落点。盘上真相是私库之一 `NOUS_ELEMENTS`
（默认 `/opt/Nous-Elements`）：`groups/<id>.json`、`packages/<id>.json`，一份 JSON 一个元素；
包的二进制素材在 `media/<包 id>/`（只读，见本节末尾「包素材与挑图公式」）。
写事务（落盘 + 提交 + 尽力推）在 `element-core`，git 只在 `nous-repo` 里。

| 端点 | 回包 |
|---|---|
| `GET /v1/elements` | `{ kind:"elements", repo, groups[], packages[], resolved }` |
| `GET /v1/elements/{kind}` | `{ kind, items[] }`（只扫这一段，不解析引用） |
| `GET /v1/elements/{kind}/{id}` | `{ kind, id, fields, etag }` |
| `PUT /v1/elements/{kind}/{id}` | `{ fields, base?, requestId? }` → 写一次提交一次 |
| `POST /v1/elements/{kind}` | 同 PUT，`id` 从 `fields.id` 取，201 |
| `DELETE /v1/elements/{kind}/{id}` | `?base=&requestId=` → 删掉并提交；锁着 423 |
| `POST /v1/elements/{kind}/{id}/lock` | `{ locked, base?, requestId? }` → 上锁 / 解锁 |
| `POST /v1/elements/push` | 手动补推 → `{ kind:"elements", pushed, repo }` |
| `GET /v1/elements/{kind}/{id}/media` | 包素材清单 → `{ kind:"media", id, declared, format, colors[], layers[], consistent, items[], pick }` |
| `GET /v1/elements/{kind}/{id}/media/{layer}/{name}` | 无配色套的一张图（二进制 + `etag` / `content-type` / `cache-control`） |
| `GET /v1/elements/{kind}/{id}/media/{layer}/{color}/{name}` | 有配色套的一张图（同上） |

- `{kind}` 只认 `groups` / `packages`（单数 `group` / `package` 也收）；别的 400，不猜。
- 一条元素：`{ kind, id, fields, etag, state, detail }`。`fields` 是整份 JSON（含未知字段）；
  `state ∈ ok | problem`。读不出来的那份 `state:"problem"`、`fields:null`、`detail` 给原文，
  **只标红它，同一目录里别的照列**。
- `repo` 块：`{ root, present, missing, head, branch, remote, dirty, ahead, behind }`。
  私库没装配时 `present:false` 并给 `missing` 一句话：读端点 200 空表，写端点 409。
- `resolved`：`{ groups: { <组 id>: { <包 id>: { state: "ok" | "missing" | "mismatch" } } }, missing: ["<组>/<包>"], mismatched: ["<组>/<包>"] }`。
  `mismatch` 只对凭证包有意义（组名 ≠ 包 host），见下面「凭证包」。
- **未知字段原样透传**：只校验 `id` / `name` 必填、`id` 与文件名一致、`packages` / `tags` /
  `body` 的类型；删字段是客户端的活儿，服务端一个键都不删、不补默认值。
- **`id` 就是文件名**：`[a-z0-9-]`、字母数字开头、最长 64；没有 rename —— 改名 = 新建 + 删旧的。
- **写一次提交一次**：PUT / POST / DELETE 各 `git commit` 一条
  （`feat(group): <id>` / `chore(package): rm <id>`）；`push` 尽力而为 —— 推不上去回
  `pushed:false`，本地提交不回滚。回执：`{ kind, id, created, etag, commit, pushed, refs, replay }`。
- **幂等**：同一个 `requestId` 只提交一次；重放回 `replay:true`、`commit:null`，一个字节都不写。
- **提交失败 = 这次什么都没发生**（`nous-repo` 的不变式）：`git commit` 失败（`pre-commit`
  钩子拒了、磁盘满、身份没配）时，盘上那份内容与索引**都还原回动手之前**，再把 500 交出去。
  不还原就会出现「盘上已经是新的、`git log` 里查不到」的半成品 —— 锁最怕这个状态
  （`locked: true` 落了盘却没人认领，推也推不上去）。
- 内容与盘上一致时不制造空提交：`commit:null`、`etag` 照给（不是错误）。
- `base` = `If-Match`：与磁盘内容指纹不符 → 409（不静默覆盖）。
- **锁**（`locked: true`）：那一份 JSON 里多一个 `"locked": true`，跟着提交走（谁锁的、
  什么时候锁的看 `git log`）。锁着时 **PUT / POST / DELETE 一律 423**（`{ error }` 里点名
  解锁地址），盘上那份一个字节都不动。**只有 `/lock` 能改锁**：`PUT` 的 `fields.locked`
  与盘上不一致 → 400 `{field:"locked"}`（客户端整份回写时带回同一个值是允许的）。
  解锁 = 同一个端点 `{ locked: false }`，它**不受锁约束**（否则锁死就再也解不开），
  但它**照样认 `base`**：拿着旧指纹去解锁回 409（别人刚改过，先拉一遍再决定）。
  **锁先于 `If-Match`**：锁着又拿着旧指纹时回 **423**，不是 409 —— 409 的言下之意是
  「刷新一下再来」，而锁着的东西刷新多少遍也写不进去。
  回执：`{ kind, id, locked, changed, etag, commit, pushed, refs, replay }`；
  `changed:false` = 状态本来就对，没写盘、没提交。锁的提交是
  `chore(group): lock <id>` / `chore(group): unlock <id>`。

#### 凭证包（#103）：`kind:"credential"`

凭证是**包的一种 kind**，不是新端点、不是新页面。**元数据进元素库（跟着 git 版本走），
值进 `data/credentials.json`（0600，内核独占）** —— 元素仓里永远搜不到真值。

```jsonc
// packages/gh-pat-readonly.json（git 版本化，无密）
{ "id": "gh-pat-readonly", "name": "只读 PAT", "kind": "credential",
  "host": "github.com", "ckind": "token", "scope": "contents:read", "tags": ["team"] }

// groups/github-com.json —— 组名即域
{ "id": "github-com", "name": "github.com", "packages": ["gh-pat-readonly"] }

// data/credentials.json（0600）
{ "gh-pat-readonly": "ghp_…", "acme-ci": { "user": "ci-bot", "pass": "…" } }
```

- `ckind ∈ token | ssh-key | userpass | api-key`；`value` 的形状：前三种里的 token / api-key /
  ssh-key 是**字符串**（ssh-key 必须是含 `PRIVATE KEY` 头的多行私钥，token / api-key 必须单行），
  `userpass` 是 `{user, pass}`。`host` 只是一个域（可带 `http://` 前缀与端口），不许带路径。
- **写入照收真值、回读永远打码**：`POST` / `PUT` 的 `fields.value` 是真值；`GET /v1/elements*`
  对 credential 包的 `fields.value` 一律回 `"***"`（没有值可打时不出这个键）。
  元素 JSON 里**永不出现 `value` 键** —— `nous-repo` 深处挡一道（带了就 400），不只靠 routes。
- **保存前试探**（5s）：`POST` / `PUT` 带 `value` 时内核对 `host` 发一次最小请求
  （token / api-key → `Authorization: Bearer`、userpass → Basic 的 HEAD；ssh-key 只探 `host:22`）。
  401/403 → `400 {error:"凭证探不通（auth）：…"}`、超时 `timeout`、证书 `tls`、其它 `unreachable`，
  **不落盘**（元数据与值都不写）。`insecure_tls: true` 只对这一次请求关校验（**开关在包上**，不在组上：信任决定属于那把钥匙 ——
组只是分类，同一组里可以有一份走得通、一份自签的源；要按组管就是每个包各写一次，不新增第二处真相）。
  试探是 **host 级**的：能判「这个域要不要认证、值对不对、证书可不可信」，判不了
  「这个 token 对这个仓有没有权限」（那需要一个仓地址）—— 后者留给第一条订阅的 `refresh`，
  它会把 `kind:"auth-failed"` 原样回出来。不拿「根路径回 200」冒充「token 能用」。
  不带 `value` 的 `PUT` 只改元数据，盘上的值原样留着。
- **状态由内核现算**：credential 包的回包多一块 `credential:{state:"ready"|"missing", ckind, host}`，
  **不进元素 JSON**（`ready` = 值文件里有这一条）。Desk 只消费它。
- **值的家是 `$NOUS_DATA/credentials.json`**（没配 `NOUS_DATA` = 写凭证包回 409
  「没有 data 根」；读旧元素一切照旧）。写入次序是 **试探 → 提交元数据 → 写值**：
  值文件写失败（盘满）时元数据已经在，包显示 `credential.state:"missing"`
  —— 宁可少一把钥匙，不要出现「值在、元数据不在」的半成品。
- **删除联动**：`DELETE` 一份 credential 包时同删值文件里那条，回执多两格
  `valueRemoved`（bool）与 `references`（`["<源名>…"]`，从技能私库的 `sources.json` 数）。
  被订阅源引用**不拦**，只把代价摆出来：那些源下次 `refresh` 会 401。
- **组名 = 域**：`resolved` 对「凭证包的 host ≠ 所在组的 `name`」回
  `state:"mismatch"` + `groupHost` 与 `packageHost` 两格，并列进 `resolved.mismatched`
  （`missing` 同款机制，客户端只消费、不自己判）。
- **订阅源引用**：`sources.json` 那行只加一个可选键 `credential: "<包 id>"`（缺省 = 匿名，
  老数据不迁移）。`refresh` / `check` 出网时按包注入：https 走临时 `GIT_ASKPASS` 脚本
  （值只从 env 读，**不进 argv**），ssh-key 走临时 key 文件 + `GIT_SSH_COMMAND`，
  用完即删；`insecure_tls` 翻成 `-c http.<host>/.sslVerify=false`（按域，不是全局关 TLS）。
  引用的包**缺值 / 不存在 / ckind 读不出来** 一律 `kind:"auth-failed"`（不是 `unreachable`）。

#### 包素材（`media/`）与挑图公式 v2

素材是包的附带数据，二进制，跟那份包 JSON 同仓、同一次 git 提交。**只读** —— 没有上传端点
（素材只经 git 提交；`Repo::write_file` 的 `check_text` 本来就拒二进制）。组没有素材：组的
JSON 只是一份引用清单。

**头像是图层叠出来的**，不是「包里存 N 张成品图」：

```text
{NOUS_ELEMENTS}/media/<包 id>/<层>/<配色>/<形状>.<格式>     # 有配色的套
{NOUS_ELEMENTS}/media/<包 id>/<层>/<形状>.<格式>            # 无配色的套
```

包 JSON 声明**结构**，不声明数量：

```jsonc
"media": {
  "format": "png",
  "colors": ["blue", "brown", "green", "grey", "orange", "pink", "purple", "red", "white", "yellow"],
  "layers": ["body", "face", "accessory", "eyes", "mouth"]   // 数组顺序 = 叠图顺序（先画的在下）
}
```

- `format` 只认小写字母数字；`colors` 缺省/空 = 这套图不分配色；`layers` 不许为空、
  名字不许重复、每个名字都得过 `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`（与元素 `id` 同宽）。
- **数量不进 JSON**：一套图会长，计数会烂。形状数由清单端点按磁盘实报；
  `consistent` 是「声明与磁盘逐目录对得上」（目录都在、编号从 `0000` 连续、没有多余目录或文件）。

| 端点 | 回包 |
|---|---|
| `GET /v1/elements/{kind}/{id}/media` | `{ kind:"media", id, declared, format, colors[], layers[{name, shapes[{color?, count}]}], consistent, items[{name, bytes, etag}], pick:{version, available, modes} }` |
| `GET /v1/elements/{kind}/{id}/media/{layer}/{name}` | 二进制 + `content-type`（按扩展名）/ `etag`（sha256 hex，带引号）/ `cache-control: public, max-age=60` / `x-content-type-options: nosniff` |
| `GET /v1/elements/{kind}/{id}/media/{layer}/{color}/{name}` | 同上（有配色的套） |

- `{kind}` 只认 `packages`；`groups` → 404 `{error:"组没有素材…"}`。
- 包不存在 → 404（「没有这份包」）；包在但 JSON 里没有 `media` 块 → 200 +
  `declared:false` + `items:[]`（不是错误，`pick.available:false`）。
- **层 / 配色不在声明里 → 404**，即使文件在磁盘上：声明是唯一的结构真相，
  磁盘上多出来的东西只能经 git 提交进声明，不能靠猜路径取到。
- 清单里 `items[].name` 是**相对路径**（`mouth/blue/0007.png`），直接拿去拼 URL / 当缓存键；
  清单里的 `etag` 与取图回包逐字节相等。`shapes[].color` 只在有配色的套里出现。
- 名字逐段校验（层 / 配色 / 文件名都过同一条规则），`.` 开头的临时文件不列、不算进形状数；
  路径再经 `nous_repo::files::safe_path`（符号链接也逃不出仓根）。
- 素材文件名是 `{index:04}.{format}`（四位零填充，从 `0000` 连续）。
- 认不出的扩展名回 `application/octet-stream` —— 不猜 `image/*`。

**挑图公式 v2（两端必须逐字节一致）**：

```text
H_avatar = sha256(bytes(包 id) ‖ 0x00 ‖ bytes(seed))
H_layer  = sha256(bytes(包 id) ‖ 0x00 ‖ bytes(seed) ‖ 0x00 ‖ bytes(层名))

颜色（有配色的套）：index = u64::from_be_bytes(H[0..8]) % colors.len()
                     mode = "whole"（整张同色）取 H_avatar；"layer"（逐层配色）取 H_layer
形状：              index = u64::from_be_bytes(H_layer[8..16]) % 该层该配色的形状数
```

- 颜色的两个槽分开取（`H[0..8]` 管颜色、`H[8..16]` 管形状）—— **换色不换脸**。
- `mode` 只是消费方的选择，不是两套公式：`whole` 对齐 robohash.org 的「整张一个 color
  目录」，`layer` 是逐层自由配色；同一个窄层在两种模式下挑出的形状一致。
- 包 id 空 / `layers` 空 / 该层该配色 0 张 → 挑不出（客户端显示占位符，**不猜第一张**）。
- `seed` 由消费方给：会话用 `sessionId`，模板 / 触发器 / 扩展用各自的稳定 id。
  客户端复刻公式时拿这组金矢量做单测（`crates/Element/Core/src/media.rs` 的
  `pick::GOLDEN`；改了公式 = 新版本、新开一套包，**不原地改**）：

```text
# (包 id, seed, mode, 层, 形状数) → (配色, 形状序号)
["robohash-robots", "sess-1",      "whole", "body",  10]  = ("red",  2)
["robohash-robots", "sess-1",      "layer", "body",  10]  = ("blue", 2)
["robohash-robots", "sess-2",      "whole", "mouth", 10]  = ("blue", 4)
["robohash-robots", "会话-中文",   "layer", "eyes",  10]  = ("pink", 9)
["robohash-cats",   "sess-1",      "whole", "fur",   10]  = (null,   6)
["robohash-cats",   "sess-1",      "whole", "eyes",  15]  = (null,   9)
["robohash-humans", "sess-1",      "whole", "top",   365] = (null,   348)
["robohash-robots", "sess-1",      "whole", "body",  1]   = ("red",  0)
```

- **v1 已作废**（它只发布过在分支里、从未合并 / 部署）：v1 = 包里 120 张成品图 +
  `sha256(包 id ‖ 0x00 ‖ seed)[0..8] % count`，只有 120 种脸、没有逐层配色。
  现在包里的 `media` 块一律按 v2 读；v1 那种「`media/<包>/0007.png` 平铺」的目录会被
  `consistent:false` 标出来（旧残骸看得见，但取不到图）。

### GET /v1/models/elements —— 模型入口组 → 编目

盘上真相还是元素库（上一节），这里只把「约定组」投影成编目。约定：

- **组 id 固定是 `element-models`**，引擎只读这一个组；别的组与模型无关。
- 组里 `packages[]` 引两类包：`kind:"provider"`（供应商连接 + `models[]` 清单）和
  `kind:"model"`（单条模型覆盖，`provider` + `modelId` 定位）。别的 `kind` 只标红，不猜。
- 组的 `default` 写 `"provider/modelId"`，`provider` 是**供应商键**（`wb2api`），不是包 id
  （`provider-wb2api` 也收，写进 `default` 时归一成供应商键）。
- 覆盖包按 `(provider, modelId)` **逐键合并**：两边都是对象就递归，数组与标量整体替换；
  身份键（`id` / `name` / `kind` / `provider` / `modelId`）不参与合并。

回包：`{ kind:"models", repo, state, group?, default?, items[], providers[], packages[], missing[], problems[] }`。

- `state ∈ ok | missing | problem`：`ok` = 编目能用；`missing` = 组不存在或表为空；
  `problem` = 有写错的东西（未知 `kind`、悬空覆盖、默认模型不在表里、坏文件）。
- `items[]` 与 `GET /v1/models` 的 `items[]` 同形（`provider` / `modelId` / `name` /
  `thinkingLevels` / `contextWindow` / `maxTokens` / `input`），思考档顺序是规范序
  `off,minimal,low,medium,high,xhigh,max`，不是 JSON 里的书写顺序。
- `providers[]` 的 `key` **只回形状**（`env` / `cmd` / `secret` / `missing` / `plaintext`）：
  元素库只收 `$ENV` / `!cmd` / `secret:<id>` 三种引用，出现明文只标红、**不回显值**。
- `missing[]` 是 `"<组>/<包>"` 或 `"<组>/<供应商>/<模型>"`；缺一个包不许把同一组的其余编目吞掉。
- 只读：这个端点不改元素库一个字节（写面走 `/v1/elements`）。

### PUT /v1/providers/{id}/secret —— 给供应商填密钥（值不进元素库）

元素库只存引用（`apiKey: "$WB2API_API_KEY"`），**值落在那台机器的密钥文件里**（一份
`EnvironmentFile`）。这条端点就是把值写进去；`{id}` 是**供应商键**（`wb2api`），不是包 id。

请求 `{ "value": "…" }`。回执：
`{ kind:"secret", provider, package, name, path, replaced, restartRequired:true, detail }`。
**回执不含值**，日志也不许有；`replaced:true` 表示这个变量本来就在文件里（覆盖，不是新增）。

- 只改得起 `$NAME` 引用：`!cmd` / `secret:<id>` 是别人家的东西，回 **409** 并说清改哪去。
- 包里没写 `apiKey` **422**（先加一条 `"$NAME"` 引用再来填）；写了明文 **422**（元素库不收明文）。
- 值是空串 / 含换行 **422**；供应商不在约定组里 **404**；组引用了但盘上没有那个包 **404**（点名包 id）。
- 宿主没开这个能力（`NOUS_SECRETS_FILE` 未配且没有默认位置）**503**，不许假装写成功。
- 写盘：同目录临时文件 + `rename` 原子替换，文件 `0600`、目录 `0700`；**只改这一个变量**，
  注释与别的变量原样保留，同名多行收敛成一行（systemd 取最后一行，重复会读到旧值）。
- **元素库一个字节都不改**：这条端点不碰 `/v1/elements` 的写面。
- 生效需要**重启引擎**：密钥只在装配时读一次（`restartRequired` 就是在说这件事）。

### GET /v1/fs/dirs?path=&machine=&hidden=

`{ path, dirs: [{ name, path, hidden }], truncated }`。**列的是引擎那台机器上的目录。**

- 不带 `path` = 引擎给的起点：`NOUS_START_DIRS` 的第一条（冒号分隔）或进程 cwd；
  `path: ""` 是起点，不是「没有路径」。**不做 home 展开**：`~` 由客户端展开，
  引擎只认绝对路径。
- 只列子目录（符号链接不算目录），按名字稳定排序；点开头的目录默认跳过，
  `?hidden=1` 时收录并标 `hidden: true`。最多 500 条，超出时 `truncated: true`。
- `machine` 省略 / 空 = 本机。远端机器（`machine` 不等于本机主机名）回 **501**
  `{ "error": "ssh 未实现" }`，**不许静默退回本机目录**（SSH 远端由 env-ssh 另票）。
- 错误：相对路径 / `~` 开头 **400**，绝对路径不存在 **404**，权限不足 **403**，
  路径指向文件 **400**，其余读失败 500；错误体统一 `{ error: string }`。
- 只读：这个端点不改目标目录（mtime 与内容都不变）。
- 浏览发生在引擎进程里：引擎以后跑在远程机器上，这一页一行都不用改。

### POST /v1/sessions —— 建会话

字段形状以 `crates/Nous/Server/tests/wire_shapes.rs::create_session_request_and_response_are_snapshotted` 为准（本文件只索引端点与约束）。

- `skills` 可省 = 不挂。
- 名字省略就是空串 `""` —— 本库不生成默认名；显示为「对话 N」是客户端自己的占位，别写回库里。
- `template` **总是发**：`null` 是「明确不要」。省略会被服务端当成使用仓库默认值，于是
  「点了无模板又被塞回来」。
- `extensions` **只能加，不能减**（见下面那条 ⚠）。
- 请求键是 **camelCase**（`thinkingLevel` / `cwd` / `machine`）。写成 snake_case
  不会报错，只会**悄悄不生效**。键名语义属于约束，不等于这里抄了完整 body 形状。
- 201 回来带 `missing` / `missingExtensions` / `missingTemplates`：引擎那边找不到的东西，
  客户端要如实说，别当成功。
- 建完再 `POST /v1/selection { id }` 把盘上那只眼切过去（切不过去不该把会话判死）。

- ⚠ **`extensions` 只能加，不能减**（2026-11-16 实测，不是推断）：内核
  `createConversation` 的 `settings.extensions` 无条件带
  `coding-tools + nous + skills + prompts`，请求里的 `extensions` 只用来**额外 add**。
  所以 `[]` 不是「一个都不要」而是「就用默认四个」，勾掉核心三条也不生效。
  只有**勾上非核心扩展**真会生效；`missingExtensions` 会如实点名找不到的 id。
  **别把空数组当「清空」写进文档或 UI** —— 桌面端 `ExtKind::Core` 那几行能取消勾选是
  一个「界面说能做、引擎做不到」的假动作，详见 `decisions.md` 那条。
  反悔点（要真支持减）：改 qrd3wh 的 `settings.extensions`，让它按请求清单来；
  改完回来把这句话和上面那段 body 注释一起改掉。

- **「复制设置」抄不了扩展**：`GET /v1/sessions` 的每一项里**没有**这条会话生效的扩展清单
  （只有建会话的 201 响应 `CreatedSession.extensions` 才有）。所以复制时只能省掉
  `extensions` 这个键 = 引擎给默认（全开），跟原来那条可能不一样。要补上得先让会话对象带上它。


## 模块依赖图（`GET /v1/modules/graph`，模块 `About_Modules`）

插件页的「依赖 / 被依赖」用它。**一次给全**，不按模块分页：30 来个模块、几十条边，
逐个查会多 30 次往返，还会拿到「查了 A 之后 B 变了」的半个视图。

```json
{ "generatedFor": "0.1.44",
  "nodes": ["Device", "Sessions", "…"],
  "edges": [ { "from": "Device", "to": "Routes", "via": "nous-routes" } ],
  "unmapped": ["nous-fixture"] }
```

另有一节「册页」，与 `nodes` 同序同长，每个节点一格（键名照抄 `plugin.toml`）：

```json
{ "name": "Device", "layer": "app", "version": "0.11.0",
  "crate": "nous-device", "vendor": "Nous" }
```

- **`nodes` 是模块全名**，与 `/v1/capabilities` 的 `modules[].name` 同一套字面量（规则 12）：
  客户端拿它跟自己的能力表对名字，不用另建映射。**客户端不许自己再算一遍图** —— 反向索引
  （「被依赖」）在客户端做是允许的，但边的**真相**只有这一份。
- **边是 crate 边**：A 的 `plugin.toml [requires]` 里有 B 的包名 → `A → B`，`via` 是被用到的
  包名。这份原料由 `scripts/check-plugins.sh` 与 `cargo metadata` 双向逐条比对，不是猜的。
- **没有语义边**：「A 干活得靠 B」在内核里没有机器可读来源（`Library_Extend` 自己调标准库拿
  临时目录，`[requires]` 里就没有 `nous-env`）。客户端**不要**把「某个端点出现在 A 的 handler 里」
  当依赖补上 —— 缺的就显示缺，别编。
- **`unmapped`** 是「被依赖、但没有对应模块」的包名（夹具 / 只给测试用的 crate）。它不参与
  `nodes`，但**必须显示或至少不要假装不存在**：丢一条边又不说话，图会在没人察觉的地方不完整。
- **`nodeInfo`（0.1.43 起）是节点的册页**，与 `nodes` 同序同长：`name` / `layer` / `version` /
  `crate` / `vendor`，四格全部照抄各自 `plugin.toml`。**为什么它必须在图上**：
  `/v1/capabilities` 只收录**自带端点**的模块，图里的依赖层库（`Routes` / `durable` / `Wire` …）
  在那里没有条目 —— 客户端想知道「这个库是哪一层、什么版本、哪个 crate」只有图这一处来源。
  缺清单的字段给**空串**（不是省略、也不拿发行版号顶）：空串就一个含义「清单里确实没写」。
  老引擎没有这个键 → 客户端按「没有册页」降级成 `—`，不报错。
  **反悔点**：如果以后往册页里加字段（例如 `required`），旧客户端会忽略未知键 —— 这条能加；
  但如果哪天要把 `nodes` 改成对象数组，那是**断合约**，得走一次带版本的迁移，别顺手改。
- **`generatedFor`** 是生成这张图的发行版号（workspace 版本），不是本插件的版本。
  客户端拿它与 `/v1/capabilities` 的 `server.version` 比：不一致只是「图比引擎旧」，降级显示，
  别当错误 —— 两条发布线本来就会错开。
- 图是**编译期内嵌**的（`build.rs` 把清单抄成静态表）：启动零 IO，也不存在「跑着的引擎 vs 盘上
  清单」两份真相。**反悔点**：如果以后要在不改二进制的情况下看到图的变化，就得改成读盘 + mtime
  缓存（照 `GET /v1/plugins/{name}/readme` 那套），那时 `generatedFor` 会失去意义。

## 模块版本对照（`GET /v1/modules/updates`，模块 `About_Modules`）

插件页要显示「这个模块落后没有」。端点给两列版本，**不做比较**：哪个版本「更新」是展示层
自己的判定（预发布 / build metadata / 非 semver 字符串都得处理），内核只提供事实。

- `current` 是**这个产物里装的**版本：构建期把各 `plugin.toml` 的 `version` 抄成静态表内嵌
  （同一个 `build.rs` 也产 `/v1/modules/graph` 那份清单），不是「盘上此刻有什么」。
- `latest` 是**仓库 `main` 上的版本**（`plugin-versions.json`，生成物），不是 GitHub release tag。
  一个已合入 `main`、还没发版的模块会被报成「有新版」—— 这是刻意的：问的是「仓库里的最新」。

```json
{ "available": false,
  "stale": false,
  "modules": [ … ],
  "missing": [ … ],
  "error": "…" }
```

回包的字段（**不抄成一份清单**，说语义就够；形状以客户端类型定义为准）：

| 字段 | 含义 |
|---|---|
| `available` | 有一次成功的上游数据可用。`false` = 从没拉到过，**不是「全都是最新」** |
| `checkedAt` | 这份数据的拉取时刻（epoch 毫秒）；`available:false` 时是 `null` |
| `source` | 这次用的是哪个上游（默认仓库 `main` 上的生成物，可被 `NOUS_UPDATES_SOURCE` 覆盖） |
| `stale` | 有旧数据、但这次没拉到新的（超时 / 5xx / 解析失败）；`error` 同时给出原因 |
| `server` | `current` = 发行版号，`latest` = 上游清单记的发行版号 |
| `modules[]` | 每个模块的 `name` / `current` / `currentSource` / `latest`；按 `name` 有序 |
| `modules[].currentSource` | `module` = 清单自报的版本；`release` = 没有自报版本（`current` 是 `null`） |
| `missing` | `current` 有、`latest` 没有的模块（上游清单里没有它），**不许当「最新」** |
| `onlyInManifest` | 上游有、这个产物里没有的模块（引擎比仓库旧），比「某模块落后」更严重 |
| `error` | 这一次失败的原因（一句人话）；成功时是 `null` |

- **`current: null` + `currentSource: "release"`**：这个模块的 `plugin.toml` 没写版本（或不是合法
  `X.Y.Z`），所以**没有可比的自报版本**。客户端不许拿 `caps.server.version` 顶上再比 —— 那会把
  「某个模块落后」说成「引擎落后」。这种情况下只显示 `latest`，不出「可更新」。
- **`missing`**：`current` 有、`latest` 没有的模块（清单里没有它）。**不许把 `latest: null` 当「最新」**。
- **`onlyInManifest`**：仓库 `main` 上有、这个产物里没有的模块 —— 引擎比仓库旧。它比「某模块落后」
  更严重，客户端要单独说一句，别混在 `missing` 里。
- **`available: false`**：一次都没拉到过上游（没网 / 上游 404 / 清单解析不了）。这**不等于**
  「全都是最新」，客户端必须显示「检查不可用」。此时 `checkedAt` 是 `null`、所有 `latest` 是 `null`。
- **`stale: true`**：有旧数据，这次（`?refresh=1` 或 TTL 过了）没拉到新的。数据照给、`error` 说明原因。
- **永不 5xx**：这类失败一律 200（见上三个字段）。5xx 会被客户端当成「端点坏了」而整块消失。
- **上游一定是一次请求**：`plugin-versions.json` 是生成物（`python3 scripts/plugin-versions.py
  --write-json`，`verify.sh` 0e 段校验不漂）。per-module 打 GitHub API 是 30 多次请求、未认证限流
  60 次/小时 —— 一次页面就把预算打满，不做。
- 缓存 6 小时（内存 + `NOUS_DATA/updates/plugin-versions.json`，没配 `NOUS_DATA` 只进内存），
  带 `ETag`（304 不重新解析），`?refresh=1` 穿透。超时 **3 秒**（它是挂在设置页上的交互，
  不能让一次外网往返把页面拖住）。
- 配置：`NOUS_UPDATES_SOURCE`（换成内网镜像 / 自建清单 / 假源）、`NOUS_UPDATES_TOKEN`
  （私有仓或限流时用，没配就匿名请求）。**token 不进任何回包**；`source` 只作为 `source`
  字段回显实际使用的上游地址（其中不含凭据）。

**反悔点**：如果要把「最新」改成「最新 release tag」，只换上游源与解析层，回包形状不变；
语义变了要改这一节（现在明确写的是 **`main` 上的版本**）。

## 模块运行时启停（`POST /v1/modules/:name/enabled`，模块 `Device`）

L2：**端点真 404，后台循环不停**。关掉的模块从 `/v1/_routes` / `/v1/capabilities` /
`/v1/openapi.json` 三处一起消失；middleware 在请求期拦下它的端点，回
`404 {"error":"module_disabled","module":"<name>"}` —— 这个 JSON 体跟 axum 自己的空 404
能区分开。已经建立的 SSE 不硬断，自然收尾；后台循环（dispatcher 等）照旧跑。
界面必须如实标注「循环还在跑」，那是客户端的事。

```http
POST /v1/modules/Element_Core/enabled
{ "enabled": false, "requestId": "toggle-1" }
```

200 回：

```json
{ "name": "Element_Core", "enabled": false, "changed": true, "version": 1,
  "routes": { "enabled": 0, "total": 8 }, "…": "…" }
```

| 字段 | 意思 |
|---|---|
| `name` / `enabled` | 改的是谁、改成了什么 |
| `changed` | 这一次是不是有效变更（重复提交同一个状态是 `false`，但锚照记） |
| `version` | 只按有效变更增长的计数；重放同锚不涨 |
| `appliedAt` | 这次生效的时刻（重放回第一次的值，不重算） |
| `routes` | 假设这个状态下，全引擎并着的路由数 / 总数（不落盘、不改真状态，只是把判据跑一遍） |
| `requestId` | 这次的幂等锚，原样回显 |

- `requestId` **必填**幂等锚：重放回第一次的回执，`version` 不重复涨；锚只留最近 50 个
  （与 sessions pin 同口径）。重放时回包逐字一致，连 `routes` 两格都不重算。
- `version` 只按**有效变化**增长；重复提交同一个状态回 `changed:false`，不涨版本但仍记锚。
- 名字不在 `MANIFEST` → `404 {"error":"unknown_module: <name>"}`；`required:true` 的模块
  → `422 module_required`（`Device` 自己也 required，关了就没有自省）；body 缺 `requestId`
  → `400 missing_request_id`。
- 覆盖集：`$NOUS_DATA/module-toggles.toml`（只记**改过的**行，`"Element_Core" = false`），
  启动时读一次；`NOUS_DATA` 没配就只在内存里，不猜数据根。手工把 required 模块写成 false
  不生效（防御性闸）。无需重启。
- `/v1/capabilities` 的每个 module 多一个 `enabledSource: "manifest" | "override"`：
  只有被显式覆盖过的模块才是 `override`，如实说开关来自哪里。
- **未知字段照旧透传**：body 用 `serde_json::Value` 收着，不 `deny_unknown_fields`；
  只取 `enabled` / `requestId` 两格。

### 坏法（模块开关）

| 写法 | 坏在哪 |
|---|---|
| 关模块时重建 router / 重新 mount | 正在跑的 SSE 与在途请求被打断；L2 只要求新请求 404 |
| 把关闭状态写进 `docs/plugins.md` 或 `plugin.toml` | 那是发行清单，不是运行时状态；改它需要重编译 |
| 关掉 `Device` / 其它 required 模块 | 自省端点一起消失，客户端再也看不到「模块被关了」 |
| 给关掉的模块回 axum 的空 404 | 客户端分不清「模块关了」与「端点不存在」，无法标注 |
| `requestId` 留作可选 | 重放会翻两次开关，`version` 与回执分叉 |
| 回包自己做第二遍 enabled 判定 | 三处视图和 middleware 必须共用 `line_enabled`，不许第二份实现 |
| 把后台循环一起停掉 | 那不是 L2；端点关了不等于任务停了，界面要如实标注 |

## 引擎改了会怎么坏（按我们依赖的字段）

| 引擎改动 | 我们会怎样 |
|---|---|
| 删 `busy` / 换成布尔 | 列表忙闲角标消失或全红 |
| 删 `last` / 换形状 | 列表预览空了 |
| `parent` 语义变 | fork 过滤逻辑失效 |
| 删 `updatedAt` / 单位换成秒 | 列表时间全空，或者每条都显示成 1970 |
| `categories` 里把零计数的类别滤掉 | 通讯录里「建了但还没挂东西」的类别消失 |
| `category` 的 `/` 改成另一种分隔符 | 层级树断成一层，父级筛选丢失整枝 |
| `repo` 整块没了 / `head` 变必填 | 段脚注显示「仓状态未知」，最坏是解析失败 |
| 终极模板的 `trigger` / `session` 改名 | 那一段的 chip 没了（只是少显示，不报错） |
| `/v1/unread` 改回 `{items:[]}` / 改成数组 | 未读角标全灭（形状对不上） |
| `unread` 改成客户端自己数 | 水位退化成条数，fork 之后未读数永久错位 |
| `POST /v1/read/:id` 语义变（不再推到最新） | 未读点了不消，或者一次点掉不该消的 |
| SSE 事件改名 / `changes[]` 换结构 | 气泡不更新，流式死掉，症状是「能发出去但一个字不出来」 |
| `requestId` 幂等被去掉 | 重发会答两遍 |
| `/v1/selection` 语义变 | 三栏高亮错位 |
| `archive` 不再从 `/v1/sessions` 藏掉 | 归档后那一行不消失，看着像没成功（我们不在本地滤） |
| `archived` 墓碑字段没了 / 恒为 `null` | 四态全退化成「无墓碑」，「原件在」和「已销毁」都认不出来 |
| `archived.purged` 改名 / 换语义 | 撕过的显示成「原件在」，会让人重复撕 |
| `live` 没了 / 恒为 true | 「已捞回」和「无墓碑」颠倒，该给「打捞」的不给 |
| `restore` 收 `gen` 改成收别的 | 打捞 400，归档库页点了没反应 |
| `combos[].enabled` 改成客户端自己算 | 开关状态跟引擎分叉，Desk 灰掉的页会误亮 |
| `Combos` 的 `problem` 不再是人话 / 恒空 | 引用失效的组合看着像能用，点了才报错 |
| `PATCH /v1/combos` 丢了 `If-Match` 或 `requestId` | 并发覆盖 / 重放翻两次开关，version 与盘面分叉 |
| `/v1/modules/graph` 没了 / `edges` 改名 | 插件详情的「依赖 / 被依赖」整块空掉（我们显示「引擎未提供」，不猜） |
| `/v1/modules/updates` 没了（老引擎 404） | 插件页的版本徽标整块不出现（页面与今天一模一样） |
| `modules[].latest` 换成 `outdated` 之类的状态位 | 客户端不读状态位，徽标全灭 —— 版本对照要的是两列事实，不是结论 |
| `currentSource` 被去掉 / 恒为 `module` | 没有自报版本的模块会被拿来跟清单比，标出**假**的「可更新」 |
| 边的方向反过来（`to` 变 `from`） | 依赖与被依赖两栏互换，看着像每个插件都在依赖自己的下游 |
| `POST /v1/modules/:name/enabled` 没了 | 插件页的开关点了没反应（404），但端点与后台循环照旧 |
| `modules[].enabledSource` 没了 / 恒 `manifest` | 界面看不出开关是清单给的还是运行时改的，重启后误判 |
| `module_disabled` 404 换成空 body | 客户端只能把「关了」显示成「不存在」，L2 的诚实标注失效 |

所以：启动时打 `GET /v1/device` 记引擎版本，About 里显示，出问题先对版本。

---

## 另一个来源：`d6s4v1`（`agent.sqlite` 的 X 光机）—— **已失效**

> **2026-11-18 起这一节只是存档**：`d6s4v1` 是旧面板的块，面板已下线，`/api/*` 本库一条都没实现。
> 桌面端的数据监控室因此只会拿到 404（`crates/nousdesk/src/data_console.rs` 的注释里记了这件事）。
> 下面留着是因为**等本库真出等价端点时**（监控库/文件/成本这类只读面），这几条教训仍然成立：
> `mtime` 是毫秒、WAL 下文件长度与页数不等。字段形状别照抄。

数据监控室有一半数据**不走引擎**，走的是面板 `d6s4v1`：`/p/<board>/d6s4v1/api/*`。

客户端在 `crates/nous-engine/src/console.rs`，五个端点：

**这段只做端点索引，不抄字段**：`GET api/overview`
（文件 / pragma / 字节统计 / 表与索引 / entries 的 kind 分布 / 完整性 / 目标库）、
`GET api/conversations`（会话树）、`GET api/conversation?id=N`（单条会话的 entry / task /
document / submission / prompt）、`GET api/cost`（按日 / 时 / 模型 / 会话的消耗），
`GET api/health`（任务 / 提交 / 文档 / WAL / freelist / 维护计划）。字段形状无测试背书，
暂不写在这里；真正用到时先补测试再把指针换上。

几条别忘：

- **`mtime` / `walMtime` 是 epoch 毫秒**（不是秒）。乘 1000 会得到 5 万年后的时间。
- **`file.db`（文件字节）和 `pageSize × pageCount` 不总相等**：WAL 模式下 db 文件长度会落后几页。
  真库上差 2 页，别断言相等。
- 每份响应都带一段 `diagrams`（mermaid 源码）。桌面端不渲 mermaid，用 `Value` / `BTreeMap`
  收着透传，别删字段。
- 面板崩的时候回的是**整页 HTML**（502 网关那种）。错误文案必须先压平去标签再上屏，
  否则一个红框能把整页顶下去（`console::flatten`）。
- 这些端点是**只读**的：没有 POST。归档 / 打捞 / 撕原件仍然走引擎 `/v1/*`。
