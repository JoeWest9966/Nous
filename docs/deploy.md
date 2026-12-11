# 部署 nous-app（issue #52）

一句版：在 asus 上 `scripts/deploy.sh`，一条命令装好；装完用 `GET /v1/device`（带 token）探针验收。
（`deploy-check.sh` 已于 2026-12 删除：CI 已验过产物，线上只留探针，见 `decisions.md` 同日条。）

**编译可以不在 asus 做**：静态产物在别的机器上编好后，`NOUS_APP_BIN=/path/to/nous-app scripts/deploy.sh`
直接部署（跳过 `cargo build`，仍会校验「ELF + 静态链接」再搬）。这条给两种场合用：asus 上没装
`musl-tools`，或者为了一个静态二进制不想把整仓编一遍。产物 sha 与 `--version` 仍写进 manifest，
所以「部署的是什么」照样能对账。

开发机磁盘分根分区（256G）与工作区盘（512G）：`CARGO_TARGET_DIR` 一律指到工作区，
否则一个 release 构建就能把根分区吃掉一大半。
绑 `0.0.0.0:4789` + `NOUS_TOKEN_FILE`（成对；缺 token 进程拒绝启动、退出 78）。
旧面板 `nous-panel`（4790）已于 2026-11-18 停用并 disable，`content/` 已归档到 j1900 的
`/var/backups/nous-panel/` 并从仓里移除。

**内容仓与模板路径不进 unit**（#63，2026-12-08 合仓后）：`NOUS_LIBRARY` 默认
`/opt/Nous-Library`（技能 `Skill/`、提示词 `Prompt/`、扩展 `Extension/` 三个目录），
`NOUS_PRESETS` 默认 `/opt/Nous-Template`（模板，**不并入内容仓**），在
`crates/Nous/Env/src/content.rs` 一处解析。`NOUS_SKILLS` / `NOUS_PROMPTS` /
`NOUS_EXTEND` 已删除，不做双名兼容。
unit 里写这四个变量就会变成两份真相 —— 要换路径只在环境里改一处；缺目录是正常状态，
`/v1/skills` / `/v1/prompts` 仍回 `root` 字符串 + `present=false`，不会回 `null`。

## 出网凭证（push / fetch / ls-remote）—— 换一台机器先配这一块

内核跑 git 时**故意把环境清干净**（`GIT_TERMINAL_PROMPT=0`、`GIT_CONFIG_GLOBAL=/dev/null`、
`stdin(null)`）。私有远端因此**必须有凭证注入**，否则 `git push` 只会停在
`could not read Username` 上直到超时 —— 症状是发布「卡一分多钟 / 静默 `pushed:false`」，
不是网络故障（`pitfalls.md` 2026-12-10 两条）。

凭证住在**元素库**里，一张包一个 host：

```jsonc
// <NOUS_ELEMENTS>/packages/gitee.json —— 元数据进 git，值不进
{ "id": "gitee", "name": "Gitee", "kind": "credential",
  "host": "gitee.com", "ckind": "userpass" }
```

- 值（`{user, pass}` 或裸 token）落在 `NOUS_DATA/credentials.json`（`0600`），用
  `POST /v1/elements/packages` 写才会先 probe 再落盘；**别手工编辑那个文件**。
- `ckind`：`userpass`（Gitee 这类要真用户名的）、`token`（用户名写死 `x-access-token`，
  GitHub 那一路）、`ssh-key`（临时私钥，`GIT_SSH_COMMAND`）、`api-key`。
- 匹配只按 **host**（忽略 scheme 与默认端口）：`https://gitee.com/<owner>/<repo>.git`
  命中 `host: gitee.com`。**不要**把 token 写进 remote URL —— 它会随 `git remote -v` 泄露。
- 换托管商 = 新建一张包 + `git remote set-url`，代码一行不改。
- 报错里的凭据会被打码（`git_auth::redact`），日志可以放心贴。

**当前生产**（j1900，2026-12-11）：两个私库的 `origin` 都在 Gitee，凭证包共用
`elements/packages/gitee.json`；旧的 GitHub 远端一律改名 `github` 留作备份、不再推送。

| 仓 | 路径 | origin |
|---|---|---|
| 内容仓 | `/opt/Nous-Library`（`Skill/` `Prompt/` `Extension/`） | `https://gitee.com/joewest9966/Nous-Library.git` |
| 模板仓 | `/opt/Nous-Template`（`Session-Template/` `Ultimate-Template/`） | `https://gitee.com/joewest9966/Nous-Template.git` |

j1900 直连 github.com 的吞吐实测低于 1KB/s（`Operation too slow … last 60 seconds`），
到 gitee.com 是 0.5 秒 —— 所以私库都走 Gitee。

**换 remote 的顺序别搞反**（2026-12-11 踩过）：`git remote rename origin github` 会把
`branch.<name>.remote` 一起改写成 `github`，于是之后裸 `git push` 还在往旧地址推、
凭证按 host 命中 GitHub 的包 → `Invalid username or token`。改完 remote 要补
`git config branch.main.remote origin`（或 `branch --set-upstream-to`），再看一眼
`git status -sb` 那行是不是 `...origin/main`。

## 发版清单（涨版本号时别漏第 2 条）

1. `Cargo.toml` 的 workspace `version` 涨一格 + `cargo metadata --offline` 刷 `Cargo.lock`。
2. **快照里的版本号要跟着改**（两类：`server.version` 的发行版号、`modules[].version` 的模块版本）：`crates/Nous/Server/tests/snapshots/` 里
   `capabilities_declares_modules_and_reasons.json`（`server.version` + 回退发行版号的那几个模块）
   与 `device_response_pins_client_shape.json`（`node` / `version`）是**逐字比对**的，不改就红。
   涨某个插件的 `plugin.toml` 版本时，`dispatches` 快照里那条 `modules[].version` 也要同步
   （2026-11-25 又踩一次：29 个插件集体涨 minor，`presets-admin` 快照红）。
   没有 `BLESS` 开关，`sed` 一把最省事：`sed -i 's/"0\.1\.28"/"0.1.29"/g' <快照>`。
   2026-11-29 #99 的模块改名（`Sessions` / `Repo` / `Presets` / `Presets-Admin` / `Combos` /
   `Prompts` / `About_Modules`）同样会让能力的 `name` / `vendor` / `version` 快照红；旧名叫法
   留在历史条目里，新的按新名改。
   2026-11-25 真踩过：`v0.1.29` 的 tag 打完后才跑判据，两个快照全红。
3. 判据顺序：`plugin-versions.py --check --doc-check` → `verify.sh` → `cargo test --workspace`，
   全绿再 `git tag -a vX.Y.Z`。

### 第 2 条里「回退发行版号的那几个模块」是哪些

规则 8 把 `plugin.toml` 的 `version` 与发行版号解绑之后，`capabilities.modules[].version`
**大多数来自各自的 `plugin.toml`**，涨发行版号不用碰它们。但有一类模块**没有自己的清单**，
版本只能取发行版号 —— `plugin_versions::version_of()` 找不到清单就回退 `RELEASE_VERSION`，
并在回包里带 `versionSource: "release"` 如实说明（回退不静默，`Device` 那条
`readme` 也照这个规矩带同一格）。

**当前只有 `presets` 一个是这种**（`crates/Nous/Presets/` 不存在，`plugin.toml` 也没有；
`meta.rs` 的 MANIFEST 里 `crate_name: "—"`）。所以涨版本时：

> 2026-11-29 #99 补记（旧文保留）：#98 已给 `Presets` 补了身体（现目录
> `crates/Template/Presets/`），上面这句「只有 `presets` 没有清单」已不成立；
> 当前回退集合为空。判断办法与下面几条照旧。

- `server.version` → 跟着涨（就是发行版号）。
- `modules[]` 里**带 `versionSource: "release"` 的那些** → 跟着涨，**其它一律不动**。
- 判别方法（别靠记）：

  ```sh
  python3 - <<'EOF'
  import json
  d = json.load(open('crates/Nous/Server/tests/snapshots/capabilities_declares_modules_and_reasons.json'))
  print([m['name'] for m in d['modules'] if m.get('versionSource') == 'release'])
  EOF
  ```

  输出的名字就是要跟发行版号一起涨的那几个；今天跑出来是 `['presets']`。

- 什么时候这条会变：给 `presets` 补上 `plugin.toml`（或别的模块丢了自己的清单），
  上面那条命令的输出就会变 —— **以命令输出为准，不以这段文字为准**。
  `plugin_versions::version_problems()` 会在构建期把「清单在但版本读不出来」的模块点名，
  对应的单测 `every_manifest_that_exists_has_a_usable_version` 会红。

## 0 · 一次性准备（人做，脚本不代劳）

j1900（`root` 登录一次）：

```sh
useradd --system --home /srv/nous/deploy --shell /usr/sbin/nologin deploy
install -d -m 0755 /etc/sudoers.d
printf '%s\n' 'deploy ALL=(root) NOPASSWD: ALL' | tee /etc/sudoers.d/nous-deploy >/dev/null
chmod 0440 /etc/sudoers.d/nous-deploy
```

asus：

```sh
ssh-keygen -t ed25519 -N ''
ssh-copy-id deploy@j1900
```

这三行也写在 `deploy.sh` 的“SSH/sudo 不通”分支里，直接复制即可。现在 deploy 是
`NOPASSWD: ALL`（D10 的反悔点：j1900 上多一个人用这台机器时再收窄到枚举命令）。
本机还要 `rustup target add x86_64-unknown-linux-musl` 与 `musl-tools`。

## 1 · 首次部署

```sh
cd /opt/Nous
scripts/deploy.sh
```

脚本按顺序做：前置检查（SSH/sudo、命令、磁盘）→ 本地编 musl 产物 →
**按数据分叉**（看 `/var/lib/nous/nous.db` 在不在，不看产物）→
建 `/srv/nous/work`、`/var/lib/nous`，`deploy.sh` 生成 `/etc/nous/token`（root:nous 0640）→
rsync 到版本目录 → 写 manifest → `ln -sfn current` → unit 快照 + 安装 →
`daemon-reload && enable --now` → 6 次 × 5 秒打 `/v1/device`，断言 `.build == sha8`。

首次路径**只多出 `nous.db`（+ `-wal`/`-shm`）**；不建 `backups/`、不备份、不查活跃任务。
库由应用自己建表；脚本不提前造一个空库。

> 上线当天第一个 `bash` 工具会是 `EACCES`：`/srv/nous/work` 首版是空目录，`nous` 还没有
> 可写的对象。那不是装坏了。脚本**不会** `chown`/`chgrp` 任何 `/opt/*` 仓。

验收（deploy-check.sh 已删，只留探针）：

```sh
nous-app --version
ssh j1900 sudo -n curl -s -H "authorization: Bearer $(sudo cat /etc/nous/token)" \
  http://127.0.0.1:4789/v1/device | jq '{version,build,target}'
```

回读 `/v1/device` **必须带 token**：无/错 token 都是 401（`/health` 不存在，别拿它当探针）。

## 2 · 升级 / 幂等

同 sha 再跑一次是**零副作用**：`/opt/nous-app` 树和 `current` 指向都不变（判据 3）。

「已部署」是**四样都对**才成立（#121；`deploy.sh` 的 `idempotent_command`，自测同一份字符串）：
`current` 指到本次 `nous-app-<sha8>-<target>/`、目录里有可执行产物、**没有 `.failed` 戳**、
盘上 unit 与本地 `deploy/nous-app.service` 逐字节一致。只看目录名不够 —— 同 sha 重部署会
**复用**已有目录（`install -d` 不改 mtime），目录名对得上而内容可能是上一版或刚回退的那版。
不同 sha 走升级：

1. `stop nous-app`
2. `--active-tasks` 查**在飞**的任务（`pending` / `running` / `waiting` / `completing`）；
   `sleeping`（触发器排队）与 `terminal`（已收尾）不算 —— 否则触发器一上线就永远升不了级（#91）；
   库里只有 `sleeping` 时闸门打印 `0`
3. `--backup` 单库到 `backups/nous-<ts>.db`，`--check` 打出两行
   `quick_check=ok` / `schema=<n>`；manifest 里的 `schema_version` 必须等于那一行（判据 6）
4. 新版本目录 → `ln -sfn current` → unit 快照 → `start`
5. 健康检查里一旦看到 `refuse:`（journal 或响应），**立即**回退，不等 6 次

版本目录与备份各留 2 份（判据 13）。回退 = `current` 指回上一版 + 恢复**这次部署之前**的库
+ 恢复上一条 unit 快照 + `restart`；只换 binary 不换库会 `SchemaTooNew` → 78。

「上一版」由 **manifest 链**决定，不按目录 mtime（#121）：本次 manifest 的 `predecessor` 指向
上一份，那份的 `binary_sha8`+`target` 就是该回去的目录；库用本次 manifest 自己那份
`nous-<ts>.db`（它写于 `install` **之前**，正是这次动手前的现场）；unit 快照按名字（=时间戳）
倒序挑第一份不是本次 `$TS` 的。回退完给失败的那版目录留 `.failed` 戳 —— 同 sha 再来一次时
幂等判据不许跳过它。回退也起不来就**停在 failed**，
把 `journalctl -u nous-app -n 200` 落到
`/var/lib/nous/backups/failed-<ts>.log`，不再回退第二层。

人工回退演练（判据 4，第一次部署时没有上一版，要第二次升级后才有对象）：

```sh
ssh j1900 sudo -n ls -1d /opt/nous-app/nous-app-*/nous-app
ssh j1900 sudo -n ls -1t /var/lib/nous/backups/*.json
# 演练口径与脚本一致（#121）：上一版 = 最新 manifest 的 predecessor 里那个 binary_sha8/target；
# 库 = 最新那份 manifest 自己同名的 nous-<ts>.db；unit = nous-app.service.* 里第一份不是本次 $TS 的。
```

## 3 · 已完成的切换：`127.0.0.1` → `0.0.0.0:4789`（2026-11-18 做完，留作记录）

首版绑回环是因为 #50 的认证与 NousDesk `#8` 的 header 注入当时都还没实现：
`0.0.0.0` + 一个带 bash 工具、零认证的服务 = 局域网内任意设备可执行命令。
**判据 9b 的口径也跟着换了**：不再要求「只听回环」，而是「绑了非回环就必须有钥匙」——
从局域网打 `192.168.1.7:4789`，未认证必须 401、token 文件必须在；只听回环时跳过裸奔检查。

**前置**：#50 合入（非回环无 token → `refuse: no-token-on-non-loopback` / 78），
且 NousDesk `#8` 已合入（`desktop.toml` 有 token、`client.rs` 统一注入 header）。

**动作**（一次显式改动，不混在别处）：

```sh
ssh j1900 sudo -n systemctl edit nous-app
# [Service]
# Environment=NOUS_LISTEN=0.0.0.0:4789
ssh j1900 sudo -n systemctl daemon-reload
ssh j1900 sudo -n systemctl restart nous-app
# 跑 401 判据：无/错/空 token → 401（探针：curl 带/不带 token 各打一次 /v1/device）
```

不要在 deploy.sh 里偷偷改这一行；判据 9b 会在改口前一直红。

## 4 · token 轮换 / 卸载

```sh
scripts/deploy.sh --rotate-token     # 重建 32B，root:nous 0640，只回显路径
scripts/deploy.sh --uninstall        # 停服务、摘 unit、删 /opt/nous-app
scripts/deploy.sh --purge --yes-i-mean-it   # 才删 /var/lib/nous 与 /etc/nous/token
```

`--uninstall` 后：`/opt/nous-app` 不在，`/var/lib/nous` 与 `/etc/nous/token` 一个字节不动
（判据 5）。`--purge` 必须手打完整确认串，不接受 `-y`。升级与回退不得改变 token 的
inode 与 sha256（判据 7）。

## 5 · 供应商密钥从哪来（元素库只存引用）

元素库里的包只存 `apiKey` **引用**，明文密钥不进 git（`packages/provider-*.json` 里
出现明文会被元素库的写入口直接拒掉）。引擎启动时（`crates/Nous/Server/src/providers.rs`）
把引用解成值，只放进请求头，不进日志、不进响应体；解不出来的供应商**整条跳过**并在
journal 里点名（`nous-server: provider: 供应商 \`wb2api\`：环境变量 WB2API_API_KEY 没有值，跳过`）。

| 包的写法 | 引擎从哪取 |
|---|---|
| `"apiKey": "$WB2API_API_KEY"` | 进程环境变量，值放 unit 的 `EnvironmentFile` |
| `"apiKey": "!cat /etc/nous/wb2api.key"` | 跑这条命令取 stdout（超时 10 秒，失败就跳过） |
| `"apiKey": "secret:wb2api"` | 环境变量 `NOUS_SECRET_WB2API`（id 转大写、非字母数字换 `_`） |

部署时的推荐做法：密钥进 `/etc/nous/providers.env`（`root:nous 0640`），unit 里加一条
`EnvironmentFile=-/etc/nous/providers.env`（`-` 表示文件可以不存在）：

```sh
sudo install -m 0640 -o root -g nous /dev/null /etc/nous/providers.env
printf '%s\n' 'WB2API_API_KEY=…' | sudo tee -a /etc/nous/providers.env >/dev/null
sudo systemctl restart nous-app   # 密钥只在启动时解一次
```

改密钥要重启服务（装配只跑一次）；`GET /v1/models` 仍会列出所有模型，但没解出密钥的
供应商在发消息时会明确报错（轮次收敛成 `model_error`，不会静默停在 `queued`）。

### 从 Desk 填密钥（写面）

`PUT /v1/providers/{id}/secret { "value": "…" }` 把值写进**引擎自己能写的那份文件**：

```
NOUS_SECRETS_FILE（默认 /var/lib/nous/secrets/providers.env，nous:nous 0600）
```

`/etc/nous/providers.env` 是 `root:nous 0640`，引擎以 `nous` 用户跑，写不进去 —— 所以 unit
里两条 `EnvironmentFile=` 都留着：`/etc/...` 给运维手写（部署期），`/var/lib/nous/...` 给
Desk 写（运行期）。**后读的优先**，所以 Desk 改过的变量以 `/var/lib/nous/...` 为准；要收回
控制权，把那一行从可写文件里删掉再重启。

这条写面只认得起 `$NAME` 引用（`!cmd` / `secret:<id>` 回 409），元素库一个字节都不改；
写盘是「同目录临时文件 + rename」的原子替换，文件 `0600`、目录 `0700`。写完仍要
`sudo systemctl restart nous-app`（端点回执里 `restartRequired: true` 就是在说这件事）。

## 6 · 人工哨兵清单

| 判据 | 为什么不能自动化 / 怎么做 |
|---|---|
| 2c | 真 sleep 300 秒看 `NRestarts` 不涨（人工做：改坏库版本后等 300 秒；会真把服务拉停一次） |
| 4 | 第一次部署时没有“上一版产物”；要等第二次升级后才有回退对象 |
| 11 | 需要一个真流式会话；跑 deploy.sh 后断言 entries 条数不变，且拒绝信息打印 task id + conversation id |
| 5 | `--uninstall` / `--purge` 会真停服务并删数据，不在自检脚本里自动跑 |
| 10 | 临时删 unit 的 `WorkingDirectory=` 再重启真服务，验 `refuse: workdir-missing` + 78 + failed；验完恢复 |

## 7 · 三条硬边界

- 不碰 4790 / `nous-panel.service` / `content/` 下任何块目录 —— 旧面板已下线（2026-11-18），
  这几条现在只剩历史意义；判据 14 仍在守「部署不碰别人的东西」（判据 14：部署前后
  `systemctl is-active nous-panel` 与 `git -C /opt/Nous status --porcelain` 都不变）。
- 不 `chown`/`chgrp` 任何 `/opt/*`。
- 脚本里没有任何凭据：`git grep -inE 'sshpass|password|secret|crabport' scripts/` 必须 0 命中
  （判据 15）。能改宿主状态文件的人仍能解锁/改配置；这里给的是“没有顺手删掉这回事”，不是物理防线。

## 8 · 2026-11-24 · 0.1.26 部署记录（插件 README 端点）

- 产物 `nous-app-940ba150-x86_64-unknown-linux-musl`（在远程开发机编 musl 静态，
  `NOUS_APP_BIN=` 交给 `deploy.sh`，本机不编译），`current` 已切，上一版
  `298f386e` 留着回退。
- `docs/plugins/` 28 份随产物落到版本目录；端点 `GET /v1/plugins/{name}/readme`
  实测 200（`sessions`，`version = 0.1.26`，正文中文标题）。
- `deploy-check.sh`：绿 12 / 红 0 / SKIP 3（3 条人工哨兵），判据 12
  `sessions README 可读（bytes=325）`。
- 这次踩到并修掉：`/tmp/nous-docs` 残留时 rsync 会把 `docs/` 多嵌一层，部署在
  「落产物」cp 失败（见 `pitfalls.md` 同日那条）。

**取现成产物（2026-11-27 起）**：不想在本机冷编译，直接拿 `ci` 里的成品 ——

```sh
gh release view ci                       # 看有哪些提交的产物（最近 5 份）
gh release download ci -p 'nous-app-<sha8>*'
NOUS_APP_BIN=./nous-app-<sha8>-x86_64-unknown-linux-musl scripts/deploy.sh
```

`ci` 里有两个来源，**名字和校验码是同一套，后到的覆盖先到的**：

| 来源 | 什么时候有 | 一句话 |
|---|---|---|
| CI 自动（`.github/workflows/package.yml`） | 每次推 main，15–25 分钟 | 任何提交迟早都有货，不用等 |
| 开发机快通道（`scripts/publish-ci.sh`） | 你编完就跑，2 分钟 | 急着要某一份时用 |

`deploy.sh` 仍会自己校验「ELF + 静态链接」，所以 `ci` 里的东西坏了照样装不上。

**已验证（2026-11-27，main 合并后第一次真跑）**：`package` 工作流 3 分 56 秒跑通，
`gh release view ci` 里有 `nous-app-70bf6e91-x86_64-unknown-linux-musl`（26.8 MB）+ `.sha256` ——
冷构建在 4 核 runner 上是**分钟级**（258 个 crate），不是之前估的十几分钟。
**`ci` 里的是「某个提交」，没有版本号语义** —— 别拿它当发版记录，发版只有 `v*` 的 Release。

快通道的守卫（`publish-ci.sh` 会挡）：不是 64 位 ELF、`ldd` 有动态依赖、工作树脏 → 拒发
（工作树脏时产物对应不了任何提交，真发要加 `--dirty`，名字带 `-dirty`）。
