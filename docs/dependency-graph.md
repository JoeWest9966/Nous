# 依赖契约图（人读版）

> 本文件原是 `docs/harness.md` §7，2026-12-10 拆出单放（`harness.md` 已拆成
> `docs/streaming.md` / `docs/projection.md` / 本文件）。机器版（判据唯一真相）是
> `docs/dependency-graph.toml`；两处必须逐行相等，只改一处 = 空跑的绿。

`scripts/verify.sh` §4e 对 `cargo metadata` 里每个 `nous-*` 依赖做同一件事：
**若目标包名不在下表的 `allow` 集合里，就报「依赖边不在契约图表里」并判红。**
这张表的机器版是 `docs/dependency-graph.toml`（判据直接读它）；下表是给人看的同一份。
两处必须逐行相等；只改一处 = 空跑的绿。

| 包 | 允许的 `nous-*` 直接依赖 | 出处 |
|---|---|---|
| `nous-telemetry` `pi-chord` `nous-wire` `nous-store` | 无 | 契约 / 语义 / 第二个库，零内部依赖（#56） |
| `nous-env` | `pi-chord` `nous-routes` | 路径与 shell 契约 + 自带 `GET /v1/fs/dirs`（远端分支是宿主能力 trait：`nous-env-ssh` 的 requires 里有它，反向依赖成环） |
| `pi-ai` | `nous-telemetry` `nous-ai-types` | provider trait 与纯类型 |
| `nous-tools` | `pi-ai` `nous-env` | 第一方工具 |
| `nous-runtime` | `pi-ai` | 执行绑定 |
| `pi-durable` | `pi-chord` `pi-ai` `nous-wire` `nous-telemetry` `nous-env` `nous-ai-types` | 语义层；永久禁 HTTP（判据另有断言） |
| `nous-dispatcher` | `pi-chord` `pi-durable` `nous-store` | #73 注入 Clock + durable sleeping 任务的节拍：chord 处理增量、durable 落 tick、store 读写账本 |
| `nous-server` | `pi-durable` `nous-wire` `nous-telemetry` `pi-ai` `nous-runtime` `nous-sessions` `nous-tools` `nous-store` `nous-env` · **#65** `nous-device` · **#78** `nous-env-ssh` · **#81** `nous-extend` · **#57/#80** `trigger-core` · **#72/#71/#83** `nous-prompts` `nous-skills` · **#75/#76/#77** `nous-repo` · **#62** `data-data-manager` · **#67** `data-archive` · **#73** `nous-dispatcher` · **#60** `nous-presets-admin` · **element-models** `element-models` · **路由契约** `nous-routes` | 组装根：拼 HTTP 面就要摸到这些插件（#44/#47/#48/#49/#51/#57 原始边；#89 补齐 7 条实际边；#73 补 dispatcher 边） |
| `nous-store` | 无 | 独立迁移链；多一条边（尤其 `pi-durable`）就是判据 1 破 |
| `nous-routes` | 无 | 端点契约层：一条声明同时是「装进 Router」和「注册表登记」。零 `nous-*` 依赖是硬要求 —— `nous-env` 依赖它，任何反向依赖都会成环（`env → routes → … → env`）。HTTP 回包壳 `HttpRefusal` 只认状态码数值 + JSON 体，不认领域错误类型 |
| `element-models` | `element-core` `nous-runtime` `nous-env` `nous-repo` `nous-routes` | 模型编目插件：读元素库、投影成编目、自带 `GET /v1/models/elements` 与密钥写面 |
| `data-archive` | `pi-durable` `nous-routes` | #67 会话归档插件：三条命令走 durable 的 session commands（活库写锁 + 补偿方向在那里），端点由 `routes()` 声明 |
| `data-databases` | `pi-durable` `nous-routes` | #175 库清单模块：清单 / 生命周期 / 物理改名 / 删除；`StorageProvider` 缝只碰 durable 的 `Storage`，端点由 `routes()` 声明 |
| `element-core` | `nous-env` `nous-repo` `nous-routes` | 元素库插件：盘上真相与「写一次提交一次」在 repo，自带 8 条 `/v1/elements*`（读写 / 锁 / 补推） |
| `nous-combos` | `nous-dispatcher` `pi-durable` `nous-repo` `nous-routes` | #61/#82 组合插件：名册扫盘 + 开关写穿 + 试跑 / launch；判定走 dispatcher 的纯函数，起会话与写血缘走 durable 的命令面，内容版本号复用 repo 的 sha256 |
| `library-skill` | `nous-env` `nous-repo` `nous-routes` | 技能插件：`SKILL.md` 解析层 + 自带 7 条 `/v1/skills*`；盘面规矩在 `nous_repo::entries`，与 `prompts` / `extend` 共用同一份 |
| `nous-repo` | `nous-env` `nous-routes` | 私库层：六套私库的文件读写、git 发布，以及 `/v1/repos/*` 三十六条端点（自带 handler + `Host` trait）。`Refusal`（`RepoError → 状态码` 的唯一翻译）也在这里 —— 它拥有 `RepoError`，翻译自己家的错误方向永远是对的 |
| `nous-prompts` | `nous-env` `nous-repo` `nous-routes` | 模板插件：`PROMPT.md` + `nous.json` + `settings.json` 只读扫描与纯 `render()`，自带 7 条 `/v1/prompts*`（含 `GET /v1/prompts` 只读投影） |
| `nous-presets` | `nous-presets-admin` | #98 补的登记身体：模板名册的读面（13 条 `/v1/presets*` 归本模块，现全名 `Presets`）；实现暂时薄壳转发 `Presets-Admin`，端点归属不动 |
| `nous-extend` / `library-extend` | `pi-durable` `nous-ext-sdk` `nous-repo` `nous-routes` | 扩展插件：一个扩展一个进程 + 帧协议 + 熔断 + 热重载，自带 15 条 `/v1/extensions*`（管理面 9 条 + 编辑页 4 条走 `nous_repo::entries`）；git 只在 `nous-repo` 里 spawn |
| `trigger-core` | `nous-store` `pi-durable` `nous-sessions` `pi-ai` `nous-dispatcher` `nous-repo` `nous-tools` `nous-routes` | 触发器插件：定义面（点火六步 + 观测读口 + 调度健康，11 条）+ 工程面（盘上的 cargo 项目与发布 + 排序，15 条）；git 只在 `nous-repo`、起进程只走 `nous-tools` |
| `aboutme-module-relationship-network` | `nous-routes` | 模块关系网插件：`plugin.toml [requires]` / `version` 的只读投影（构建期静态表）+ `GET /v1/modules/graph` + `GET /v1/modules/updates`。不依赖任何插件，否则图会污染自己 |

**#99 改名后**：本表按包名列边（包名不动），所以 `nous-sessions` / `nous-repo` / `nous-prompts` /
`nous-combos` / `nous-presets` / `nous-presets-admin` / `aboutme-module-relationship-network`
的键与边名不变；变的是模块全名（`Sessions` / `Repo` / `Prompts` / `Combos` / `Presets` /
`Presets-Admin` / `About_Modules`）与目录（`Template` / `Settings` / `Library`）。

**这张表不是许可证**：它只回答「这条边有没有人签字」，不替代判据 2（内核层不许依赖应用层）
或判据 §1.1（`nous-app` 的 normal 依赖里不许有 `rusqlite` / `pi-chord`）。扩边只在实现真的
需要该能力时做，并在上表标出票号；判据脚本里的阈值与断言不动。

### #89 为什么改读表方式

原表内嵌在 `verify.sh` 里，而票面要求「补 `docs/harness.md` 的图表并让判据读到」——内嵌表
使文档永远追不上判据。现在判据读 `docs/dependency-graph.toml`，文档 §7 是同一张表的说明；
新增“表为空即 RED”的哨兵，防止把表清空获得空跑的绿。断言循环逐字未变。
