# 本库自己踩的坑

**上游的坑不在这里**（那些在 `docs/pitfalls-from-pi.md`，按 changelog 逐条判定）。这里只记
「我们自己的代码/文档里踩出来的、下次还会再踩」的东西。**只追加**，每条写清症状 —— 症状比
原因重要，因为人是在看到症状时来搜这份文件的。

---

## 2026-11-26 · 新插一个 `impl` 块，把上一块的 `#[async_trait]` 抢走了

**症状**：`error[E0195]: lifetime parameters or bounds on method `remote_subdirs` do not match the
trait declaration` —— 报的是**另一个插件**（`env`）的方法，而你这次只动了 `repo`。

**原因**：`plugins.rs` 里每个 `impl … Host for AppState` 挤在一起，属性宏写在 impl **正上方**。
用「在某行前插入一段」的方式加新 impl 时，那段插入点选在了 `#[async_trait::async_trait]` 和
原来的 `impl` **之间** —— 于是宏挂到了新 impl 上（新 impl 全是同步方法，加了也无害），
原 impl 丢了宏，它的 `async fn` 就对不上 trait 声明了。

**下次怎么做**：插入新 `impl` 时，锚点选**属性宏之后**（`impl xxx::Host for AppState {` 这一行），
或者插完立刻 `grep -n 'async_trait::async_trait' -A2` 看一眼它下面跟的是哪个 impl。
这个错编译器的报错位置会指向受害的那个 impl（`plugins.rs:236`），而不是作业现场，很容易查错方向。

---

## 2026-11-17 · 文档里写了一个真控制字符 ⇒ 这份文档从搜索里消失

**症状**：`rg '500ms' docs/` 明明该命中 `docs/storage.md`，输出里却整个没有这份文件；`grep`
直接跳过；换 `-a` 才看得见。你会以为「我记错了，没写过」，然后**再写一遍**同一件事。

**原因**：`docs/storage.md` 里有一行

```
| 孤立代理对与 `\x00` 往返无损 |
```

那个 `\x00` 是**真正的 0x00 字节**，不是转义文本。`grep` / `rg` 见 NUL 就判定整个文件是
二进制，默认跳过（`rg` 只给一句 "binary file matches" 甚至什么都不给）。367 行的文档因此对
所有搜索隐形。发现它纯属偶然：搜 `500ms` 时那份文件在结果里缺席。

**怎么修**：写成转义文本 `\u0000`（Markdown 里就是在说「这个字符」），别放真字节。

**怎么防**：改完文档跑一遍扫控制字符（这次一次性扫了全库 `.md`/`.rs`/`.toml`/`.sh`/`.tsv`/
`.json`，除 Tab/换行外 0 个）：

```bash
python3 - <<'PY'
import pathlib
for p in pathlib.Path('.').rglob('*'):
    if 'target' in p.parts or '.git' in p.parts or not p.is_file(): continue
    if p.suffix not in {'.md','.rs','.toml','.sh','.tsv','.json'}: continue
    for i, ch in enumerate(p.read_bytes()):
        if ch < 0x09 or ch in (0x0b, 0x0c) or 0x0e <= ch < 0x20 or ch == 0x7f:
            print(p, i, hex(ch)); break
PY
```

**推广**：任何「我写过但搜不到」的文档，先怀疑它是二进制 —— 一个字节就够。

## 2026-11-17 · 复制 SQLite 库时残留的 `-wal` 会在新库上重放 ⇒ 两个库的行混在一起

**症状**：`cp fixtures/agent.sqlite /var/tmp/x.db` 之后，`x.db` 里多出一条**不属于这份 fixture**
的记录（内容还是上一次测试写进去的），但 `entries` 计数、`next_id` 全都自洽 —— 没有任何报错。
`fixtures/agent.sqlite` 本身是干净的（209 条），所以查源头会查到「代码很干净、数据很脏」。

**根因**：`/var/tmp/x.db-wal` 是上一次测试留下的（那次提交还没 checkpoint 就退出了）。`cp` 只覆盖
主文件，SQLite 打开时把**旧 WAL 重放到新主文件**上 —— 两个数据库的行就这么合并了。

**解**：拷之前先 `rm -f /var/tmp/x.db{,-wal,-shm}`，或对源库 `PRAGMA wal_checkpoint(TRUNCATE)`。
调试时先 `select max(id)` 和自己手上的 fixture 对一眼：**数字对不上就是重放，不是代码 bug**。

## 2026-11-17 · 排除式多写一个 `_`，集合从 2 变 3 却看不出是写错了

**症状**：判据 6 数进程构造点，`crates/Nous/Runtime/src/provider/tests.rs` 被当成生产代码
算进集合，红得不讲道理；而判据 5 里同样目的的排除是好的。

**原因**：排除式写成了 `_tests?\.rs$`，而文件名是 `tests.rs`（**没有下划线前缀**）——一个
`_` 让那个文件漏网。当时判据只打印"集合 N 个"，不打印**排掉了哪些行**，所以 2→3 看起来
像"数据变了"，不像"排除写错了"。

**解**：排除必须可观测——每条判据打印「排掉了 N 行，来自 <文件×次数>」并断言 `N > 0`。
今天 verify.sh §5 的判据 5/6/9/11/12/13 都已改成这个形状。

## 2026-11-17 · 在 main 工作树里 `ln -s` 别的 worktree 的 target ⇒ 冷启动判据验的是别人的产物

**症状**：合并后没编译，为了让"冷启动 rc=124"这条过，建了 `target -> /opt/wt/i14/target`；
verify 立刻全绿。

**原因**：判据验的是"二进制起得来"，但二进制来自另一个工作树。那个 worktree 一删、一切分支、
产物一过期，绿就变成谎话，而且是**静默的**。

**解**：仓里不许出现 `target` 符号链接（这台机器的 `CARGO_TARGET_DIR` 本来就全局指向
`/opt/Warehousetui/target`）；要么显式给 `CARGO_TARGET_DIR`，要么在 verify 里先编。

## 2026-11-17 · 分支从"落后的远端 main"起，追加式文档退化成"新建文件"

**症状**：给 `decisions.md` / `pitfalls.md` 追加条目，合并时冲突是 `添加/添加`（不是尾部冲突），
而且**分支侧那份文件只有新增的几十行，正文一个字都没有**——照"两边都留"的字面解（把两份内容
拼起来）会看起来没问题，实际是拿一份残缺文件覆盖一份完整文件。

**原因**：分支是用 `origin/main` 建的，而**本地 main 比远端多了 2 个提交**（合并还没 push），
根目录那时还没有这两个文档。于是 `>>` 不是追加，是创建。

**解**：开工前 `git fetch` 并确认 base 是**远端最新的 main**（`git log --oneline -1 origin/main`
与你以为的 HEAD 一致）；解这类冲突固定用「取 ours 的完整文件 + 追加 theirs 的新增部分」，
并核对 `grep -c '^## '` 的条数不会因为合并而减少。

## 2026-11-17 · 在 CI 里断言一个 `.gitignore` 的文件必须存在 ⇒ 流水线永久红

**症状**：`verify.yml` 加了一步 `[ -f fixtures/agent.sqlite ] || exit 1`，写的时候本地有这个
文件，看着没问题。

**原因**：`fixtures/*.sqlite` 在 `.gitignore` 里（真实用户数据永不入库），CI checkout 永远没有
它，也够不着内网那台机器。**断言拿不到的东西＝每次都红**；红久了，后面真正的红就没人看了。

**解**：CI 里**删掉**这一步（不要改成 `|| true` / `|| echo skip`——那会变成"每步都绿、什么都
没验"，比红更糟），在 workflow 里留注释写清楚"为什么不在 CI 跑 + 本地怎么跑 + 哪张票会让它
能跑"。脱敏小样本进仓（`#43`）之后再加回来。

## 2026-11-18 · 「接线」验收被一行 `let _x = …clone();` 骗过去

**症状**：`#44` 交付说"server 已把手里的 driver 接到请求链路"，判据 1 也真的绿了（15/15）。
实测 `POST /v1/sessions/:id/messages` 之后库里 assistant entry 一条没多。

**原因**：那段代码是

```rust
let _driver = runtime.driver.clone();   // 注释写着"通过 TurnRequest 传给 sessions"
```

没有 `TurnRequest`、没有 `spawn`、没有 provider —— 这一行唯一作用是让 `git grep 'driver'`
有命中。**判据 1 只查依赖方向，看不见"依赖接上了但没人调"**；`git grep` 只看键名，看不见语义。
两样都指向"绿"，而功能是死的。

**解**：任何"接上了"的验收，必须有一条**从 HTTP 进来、到库里多一行出去**的实测输出
（`entries` 计数 +1、SSE 有 `message_start`），不许拿 `cargo tree` / `git grep` / 判据绿代替。
顺手记一条：注释里写"传给 X"而下面没有传，比不写注释更坏 —— 它会让 reviewer 跳过这一段。

## 2026-11-18 · `interval_ms: u64::MAX` 撞上真时钟 → `attempt to add with overflow`

**症状**：轮次的集成测试从虚拟时钟（`ManualClock::new(0)`，`now_ms()` 恒为 0）切到真时钟后，
一跑就 panic：`attempt to add with overflow`，栈落在 `generation.rs` 的
`deadline = Some(clock.now_ms() + interval)`。

**原因**：为了"这一轮只提交终态、不中途 flush"，应用层把 `interval_ms` 设成 `u64::MAX`。
虚拟时钟下 `0 + u64::MAX` 不溢出，所以测试一直是绿的；真时钟下 `now_ms() > 0` 立刻溢出。

**解**：`generation.rs` 改成 `saturating_add`。规矩：**凡是用"极大值"关掉某个定时器的地方，
都要假设它会被加到真实时间上** —— 虚拟时钟不会替你发现这类问题。

## 2026-11-18 · 第二个会话永远建不出来：`DocumentCreate` 撞同一份地址

**症状**：`POST /v1/sessions` 第一次 201，第二次 500 ——
`create refused: Document address already has a current incarnation: ["qrd3wh.sessions","session",0,0,""]`。
单测全绿（每个测试只建一个会话），真机上第二个人建会话就炸。

**原因**：会话名字存在**一份共享**的 `qrd3wh.sessions` 文档里（`names: {会话id: 名字}`，上游就是这个
形状）。建会话代码写成了「每个会话 `DocumentCreate` 一份」，而这份文档的地址没有区分键
（`kind` + `scope=session`，没有 `key`），第二个会话就撞上同一个地址。

**解**：先 `find_document` 看有没有这份文档：没有就 `DocumentCreate`（`{names:{id:名字}}`），
有就 `DocumentChange` 追加一个名字（`version + 1`）。判据：`creating_two_conversations_keeps_both_names`
（负向哨兵验过 —— 退回「每次都 Create」立刻红）。
**通用规矩**：`DocumentCreate` 之前先问「这个地址会不会已经有主」，尤其当地址里没有 `key`。

---

## 5 · `git push` 报 `GnuTLS, handshake failed`，但 `curl` / `gh api` 全都正常

**症状**：`git push origin main` → `致命错误：无法访问 'https://github.com/…'：GnuTLS, handshake failed`；
同一台机器 `curl https://github.com` 返回 200、`gh api repos/…` 正常。
**根因**：git 的 GnuTLS 后端在某次握手上的兼容问题（同一网络下 http 栈能通），不是凭据、不是代理、不是仓库权限。
**解**：`git -c http.version=HTTP/1.1 push origin main`。连续重试无效时别再等，直接换协议版本。

---

## 6 · j1900 上曾经有一个**同名**的 `nous.service`（8090），2026-11-18 已清除

**症状**：`systemctl cat nous` 能查到 `ExecStart=/usr/local/bin/nous serve --addr 0.0.0.0:8090`，
很容易误以为是本项目的服务（本项目将来叫 `nous-app.service`，见 `#52`）。
**根因**：那是一个**历史试验项目**（`nous 1.36.1`，静态二进制，中央-卫星二进制分发 + 外部组件登记，
`/var/nous-dist/{install-central,install-satellite}.sh`），跟本仓库**没有任何代码关系**，只是撞了名字。
**解**：已 `disable --now` + 摘单元 + 删 `/var/nous-dist`、`/root/.nous`、`/usr/local/bin/nous*`（含 12 个 `.bak`），
复验 `status` 为 not-found、`ss` 里 8090 已无人监听。**结论：这台机器上凡是 `nous` 开头的单元，
只有 `nous-panel`（旧 TS 面板，待下线）与将来的 `nous-app` 是本项目的。**

## 7 · `verify.sh` 冷启动段把产物路径写死成 `./target/release`，设了 `CARGO_TARGET_DIR` 就假红

**症状**：`CARGO_TARGET_DIR=/xxx ./scripts/verify.sh` 前 50 多条全绿，最后一条红：
`没打出 listening 行 —— env: './target/release/nous-app': 没有那个文件或目录`。
**根因**：冷启动那段写死 `./target/release/$BIN`，而同一个脚本另两处（`AUTH_BIN` / `FAUX_BIN`）用的是
`${CARGO_TARGET_DIR:-...}`。**同一个路径三处写法**，两处对一处错。
**解**：三处统一 `${CARGO_TARGET_DIR:-./target}/release/$BIN`。找不到产物时的报错要能读出路径，
别只说「没打出 listening 行」——那句会把「产物路径错」伪装成「服务起不来」。

## 8 · 在 worktree 里跑 verify.sh 却共用主树的 `CARGO_TARGET_DIR` → 主树测试假红

**症状**：worktree 里 `verify.sh` 56 ✓，回到主树同一份代码却红一两条，而且红得莫名其妙：
`小样本 fixture 应在仓里：/opt/nous-docs/crates/Nous/Durable/../../../fixtures/agent.small.sqlite`
—— 路径指向一个**已经被删掉的 worktree**。
**根因**：`CARGO_MANIFEST_DIR` 是编译期写进二进制的。在 worktree 里编、但 `CARGO_TARGET_DIR` 指向主树，
产物就带着 worktree 的路径留在主树的 target 里；worktree 一删，那些测试找什么都 NotFound。
`cargo clean -p <那个 crate>` 不够 —— 只要有一条还指着，红的就换一条（本例先红 durable，clean 后红 store）。
**解**：worktree 里跑判据一律用自己的 target（`CARGO_TARGET_DIR=./target` 或干脆不设）；
串了就这么收拾：`cargo clean` 全量重编（`clean -p` 会留下别的）。判据红的时候先看**报错里的路径**是谁的。

## 2026-11-20 · `/v1/models` 空表注释说「宿主会填」，但仓里没有宿主

**症状**：真机上 `/v1/models` 永远 `{"default":null,"items":[]}`，客户端模型栏空白；`models.rs`
开头写着「编目由宿主进程填进来」，顺着调用链找不到任何填的地方。
**根因**：一份「谁都会填」的契约没有指名填的人；空表既可能是「没配编目」也可能是「加载失败」，
客户端和运维都分不出来。
**解**：#65 给空表加 `catalog: {state, source, path}` 诊断块，编目来源落成两个明确的入口
（`NOUS_MODELS` 内联 / `NOUS_MODELS_FILE` 文件），默认模型写回同一份文件（临时文件 + rename）。
**推广**：凡是注释写「由上层填进来」的地方，都要能回答「哪一层的哪个函数填」，否则它就是没实现。

## 2026-11-20 · `root: null` 把「私库没装」说成「不知道在哪」

**症状**：三个资源端点全 200，Desk 却显示 0 条；从响应里读不出是机子上没副本，
还是服务端压根没配数据根。
**根因**：移植时把 TS 版的四条默认路径丢成 `null`，变量名还从 `NOUS_SKILLS`
变量名也漂了（多了 `_ROOT` 后缀），unit 一个都没设。
**解**：默认值回到 TS 版原值，`root` 恒为解析后的字符串；另给 `present` 与
`missing` 说"在不在"。只读，不因为缺目录就建一个空目录掩盖事实（#63）。

## 2026-11-20 · 给公开结构体加字段，把别人的测试字面量全打红了

**症状**：给 `CatalogEnvironment` 加三个远端字段后，`cargo test --workspace` 在
`nous-device/tests/catalog.rs` 和 `server/tests/device_endpoints.rs` 报五处
`E0063 missing fields ... in initializer`，跟业务行为无关。
**根因**：多个测试用结构体字面量构造环境快照（这是好事：不依赖全局 env），
但 Rust 没有「字面量自动补默认值」这回事。
**解**：每个字面量显式写 `remote_base: None, remote_token: None, cache_path: None`,
让「这个测试没有远端」一目了然；`from_env()` 里只读一次 `NOUS_*`，不藏隐式全局读取。
**推广**：改公开配置结构体时，先 `rg 'StructName \{' crates/` 看所有构造点，
再决定是补字段还是加 `#[non_exhaustive]`；别让编译错误替你找漏。

## 2026-11-21 · 冻结的解法不是空数组，是把运行时的脸露出来

**症状**：`GET /v1/extensions` 恒 `{items:[]}`，`capabilities.ext` 写着 frozen，
可 `ext/src/spawn.rs` 里 `Command::new` 早在、六个样例扩展也都在仓里 —— 客户端显示「没有扩展」。
**根因**：声明关着、代码开着，观测面没有读运行时的事实，两张真相分叉。
**解**：清单改回 enabled；`items` 直接由 Runtime 的清单/进程/状态机投影，失败项也留一行带 error；
reload 走同一个实例的唯一入口。别在 server 里再存一张注册表。

## 2026-11-21 · 命中行里出现字符串不等于打中了执行路径

**症状**：`if false && libc::prctl(libc::PR_SET_PDEATHSIG, …)` 让父死收割彻底失效，
只查 `source.contains("PR_SET_PDEATHSIG")` 的静态判据照样绿——哨兵在空转。
**根因**：字符串命中不区分注释、短路和被包在 `cfg!` 里的死分支；进程级测试又被
管道 EOF / `Runtime::drop` 两级兜底盖住，单独关掉第三级也看不出差别。
**解**：静态判据只读含 prctl 的那一行，要求它恰是 `if libc::prctl(...) != 0` 的真执行条件；
负向哨兵用 `false &&` 短路验红。进程级判据保留，作为另两级的正交覆盖。

## 2026-11-20 · 判据 3 的 `../../` 打不中 realpath 检查

**症状**：把 `files.rs` 里两处 `resolved.starts_with(&real_root)` 改成 `if false && …`，
`path_escape_is_rejected_without_creating_any_file` 照样绿——负向哨兵没变红，判据在空转。
**根因**：`../../etc/passwd` 被 `Component::ParentDir` 词法检查挡在 realpath 之前；真正需要
realpath 的是「路径片段全合法、但目录是仓内指向仓外的符号链接」。
**解**：补 `symlink_escape_is_rejected_by_realpath_check`（仓内 `link` → 仓外，写 `link/escaped.txt`），
关掉 realpath 检查时它在 `仓外不许出现文件` 断言红；同一招也用于 `git add .` 哨兵
（加 `git diff --cached --name-only` 空断言，`commit -- pathspec` 挡不住误 staged 的搭车文件）。

## 2026-11-21 · 加路由忘了更新能力快照，全 workspace 红在看起来无关的测试

**症状**：#77 加了 12 条 `/v1/repos/skills/sources|upstream/*` 路由后，单个 crate 测试全绿，
全 workspace 挂在 `capabilities_shapes::capabilities_declares_modules_and_reasons` 的 JSON 快照漂移。
**根因**：`meta.rs` 的 `ROUTES` 和 `tests/snapshots/capabilities_declares_modules_and_reasons.json`
是同一份路由表的两个副本；单 crate 迭代只跑 `nous-repo` / `nous-server` 的目标测试，不比快照。
**解**：任何加路由的票，收尾前必须跑一次全 workspace；快照漂移时从失败输出里取 `actual`
写回去（不要手敲），再复跑确认绿。
## 2026-11-20 · abort 测试里两个 Session 指向同一份库，取消信号却到不了 provider

**症状**：`POST /abort` 落了 `user_cancel` 终态、submission 也变 `unanswered`，但慢 provider
没停；断言「取消信号到达 provider」的红/绿随 `Session` 实例数量漂移。
**根因**：`Session` 的取消 token 是**实例字段**，不是库级状态。测试用 `AppState::durable()`
自己开一个 `Session`，driver 用另一个 `Session`，两者写同一份 sqlite 却各拿一个 token。
**解**：测试按生产形状装配——`DurableCommands::with_session(session.clone(), registry)` 与
driver 共用同一个 `Session`，再断言 provider 见过取消信号；负向哨兵去掉 `cancel()` 才会真红。

## 2026-11-21 · ManualClock 的 wait_until 在 set_ms 之后会丢唤醒

**症状**：测试先把假 Clock 跳到目标时刻，再调带 `wait_until` 的节拍函数，线程永久挂住；
去掉等待才过，判据不再覆盖「等待由注入时钟完成」。
**根因**：`Notify::notified()` 是先注册再检查的实现，单次 `notify_waiters()` 没有持久许可；
先 set 再 wait 时，唤醒已经过去，wait 侧看不到它。
**解**：`wait_until` 里先读时钟，再注册 `notified()`，注册后再读一次并 `tokio::pin!` 住 future
才 await；这样先跳时段也只做一次布尔检查，不依赖通知时序。
## 2026-11-22 · 运行时的五态名和 wire 的清单状态不是一套词

**症状**：install 回包写 `state:"normal"`（Runtime 内部状态），判据和 `/v1/extensions` 的 `items[]` 都要 `running`。
**根因**：`ExtState::Normal` 是状态机内部名，`/v1/extensions` 的投影在 `runtime::items` 里翻成 wire 的 `running`，install 是新路径，容易漏翻。
**解**：所有出 HTTP 的状态都过一次 `normal → running` 映射；实现写在端点翻译层，不在 CLI/AdminStore 里。
**推广**：新写端点回 state 时先看 `runtime::items()` 的同一段映射，别直出 `ExtState::as_str()`。
## 2026-11-21 · 归档墓碑有两套形状，四态判据会悄悄退化

**症状**：#64 的 purge 把墓碑写成 `purged:{id,at}`，#67 的 `/v1/sessions` / `/v1/archive`
读的是 `archived[id]={at,gen,purged}`；两边各自测试都绿，合起来时「已销毁」永远显示成
「无墓碑」，purge 也过不了「先归档」的前置。
**根因**：两张票分头落，墓碑是同一份 `qrd3wh.sessions` 文档的两个键，没有单一真相。
**解**：#67 收口为唯一形状 `archived[id]={at,gen,purged}`；archive 写 `purged:false`、
purge 只翻这一位且必须先有墓碑、restore 抹掉整个键；wire.md 同步改口径。

## 2026-11-20 · 变体分支没有 upstream，裸 `git push` 报假失败

**症状**：`publish` 在变体 worktree 里 commit 成功，但 `pushed=false`，远端根本没有变体分支。
**根因**：`git push --porcelain` 在 `push.default=simple` 下要求当前分支有 upstream；
worktree 新建的 `skill/<id>` 分支没有 upstream，push 直接失败。
**解**：显式 `git push origin HEAD:refs/heads/<branch>`；没有远端才回 `Unknown`（wire null），
推送失败仍回 `false`，绝不冒成功。哨兵：把 refspec 改成 `main` → 判据 2 的远端主干不变断言红。

## 2026-11-21 · #88 的清单快照判据是「备注」列当「API 面」用

**症状**：合并 #88 后给 `docs/plugins.md` 的 `repo` 行加说明文字，
`capabilities_manifest::manifest_metadata_matches_the_plugins_table_cell_by_cell` 变红，
报「六列一行都对不上」，但六列肉眼看全对。
**根因**：该测试把 `cells[8]`（备注）与 `ManifestEntry.description` 比，而行里 `cells[6]`（API 面）
才是描述列；集成前两格恰好相同，所以空转地绿。
**解**：改清单表格时若撞上这条红，先逐列打印 `cells[i]` 与 entry 字段确认索引；
保持 `cells[8]` 与 `MANIFEST.description` 逐字相同，#77 的上游追踪说明放 `cells[6]`。
## 2026-11-22 · 发布闸有两层，负向哨兵只拆 HTTP 那层不会红

**症状**：#80 做「坏 schedule → 400」的哨兵时，把 HTTP 层的 `validate_rules` 拆掉，
判据仍然绿 —— 坏定义在 `Trigger::new` 里又被 `parse_five_field_cron` 拒了一次。
**根因**：闸被写了两遍（HTTP 翻译层 + 定义层 conformance），只拆外层时内层还在守门，
判据测的是「有没有被拒」，不是「哪一层拒的」。
**解**：哨兵要拆到**唯一真正的写入闸**（这里是 `Trigger::new` 的 cron 校验）；两层都保留，
外层给好人话 400、内层是 conformance 的物理保证。判据注释里写清哨兵该拆哪一层。

## 2026-11-23 · sleeping 任务里的 kind 在库里是编码字符串，不是原文

**症状**：进程级判据 `SELECT count(*) FROM tasks WHERE kind='nous.dispatcher.tick'` 恒为 0，
但 durable 的 record JSON 里明明有这条任务；误以为节拍没跑。
**根因**：durable 按 `docs/storage.md` 的索引列规矩写 `kind`，`task_row` 用
`encode_indexed_string` 编码（带引号），字面量匹配不上；`record` 才是原文真相。
**解**：判据改成 `WHERE record LIKE '%nous.dispatcher.tick%'`，或先经 dispatcher 的
`read_sleeping_ticks` 解析 record；不要拿索引列的字面量当 JSON 里那个字符串。

## 2026-11-22 · 试跑的「问触发器」与手动 launch 不能共用判定入口

**症状**：#82 两个动作看起来都是「起一条会话」，把 launch 也接到 `evaluate` 后，
不命中的 cron 让手动 launch 变成 `{fired:false}`，会话和血缘都不写。
**根因**：`forced` 不是回包上的一个词，它是「有没有经过触发器」这件事本身；
判定一旦共用，跳过判定的入口就不存在了，只能靠回包自说自话。
**解**：`fire` 单独持有判定与「不 fire 就不建会话」的早退，`launch` 只进共用的 launch
路径（建会话 → 血缘 → 回执），判定不参与；哨兵分别弄坏两处，各有对应判据变红。
## 2026-11-21 · 契约图表内嵌在判据脚本里，文档补图追不上

**症状**：#89 按票面在 `docs/streaming.md` 补了 7 条 `nous-server` 依赖边，
`verify.sh` §4e 仍红，且脚本里那份 allow 表与文档是两份真相。
**根因**：判据读的是内嵌 dict，不是它声称要读的契约文档；改文档对判据没有任何影响。
**解**：机器版图表移进 `docs/dependency-graph.toml` 由脚本直接读，文档 §7 是同一张表；
补“空表 = RED”哨兵。断言循环逐字未变；哨兵：从表里删一条边 → §4e 红。
## 2026-11-24 · 归档的 generation 文件与墓碑库写不是同一事务，失败会留孤儿

**症状**：generation 已写好但墓碑提交失败 → 盘上有 `gen-*.db`，库里没墓碑；restore 反向失败 → 行已写回但墓碑还在。
**根因**：generation 是独立 SQLite 文件，墓碑是活库文档写，`Storage::commit` 的事务只覆盖后者。
**解**：按顺序写（临时文件 → rename → 墓碑），失败补偿反向删除；restore 失败保留 generation。注入哨兵验盘/库都不留半截。

## 2026-11-22 · 删插件装配时把别的端点一起带走了（#90）

**症状**：删掉 `documents::attach` 后 `/v1/_routes` 变 404，`route_registry_and_enabled_endpoints_are_the_same_multiset` 红，而改动看起来只是删 documents。

**根因**：`documents::attach` 顺手注册了 `_routes` 并做了 `with_state`；删模块时那两件事也必须归位到主 Router，顺带的职责不会自己搬家。

**怎么防**：删一个 `attach` 前先看它注册了哪些路由 / 做了哪种 state 收敛，逐条找新家；判据必须包含 `_routes` 与 capabilities 的一致性，不能只测被删的路径 404。

## 2026-11-22 · 同批写入里 id 撞了不会报错，是静默 refused（#91）

**症状**：测试里提交 `Conversation{id:1}` + `Task{id:1..6}`，`commit` 返回 `Ok`，库里的 `tasks` 却是空的，`--active-tasks` 数出 0。

**根因**：`record_ids` 是**跨表**的唯一表，同批里 task id 撞上 conversation id 时那一笔按「重复」处理，进 `refused` 而不是报错。

**怎么防**：造种子数据时各表 id 错开（conversation 1 / task 10+）；断言要落到「库里真有几行」，不能只看 `commit` 返回 Ok。

## 2026-11-22 · 老模板没有 `spec`：combos 写开关 400，presets 再存一遍也 400

**症状**：`PATCH /v1/combos/:section/:name` 回 `400 preset.json 没有 spec 对象`；对同一条走 `PUT /v1/presets/:section/:name` 回 `400 preset.json 缺字段 spec`。库里 5 条 0.1.7 之前写下的模板就是这样（顶层 `v/name/summary/category/...`，没有 `spec`）。

**根因**：`spec` 从「扩展位」被当成了必需字段；combos 的 `view` 用 `unwrap_or(Null)` 兜住了，写路径却直接 400 —— 读宽容、写严格，两边不一致。

**怎么防**：写路径与读路径同宽：`spec` 缺了就补 `{}` 再写（combos `patch`、presets `validate_body` 两处），`name`/`summary`/`category` 才保持必需；判据是「老形状能读、能改、能存」三条一起测。

## 2026-11-22 · 调度器每一拍都写库失败：`IdAlreadyBelongs { id: N, table: Conversation }`

**症状**：j1900 日志每 60s 一条 `nous-dispatcher: 第 N 拍写库失败：tick task commit refused: Some(IdAlreadyBelongs { id: 2, table: Conversation })`；`lastTickAt` 永远 null、`lagMs` 恒 0，但服务本身不报错 —— 健康判据是假绿。

**根因**：`arm_next_tick` 拿拍号（进程内 0、1、2…）当 tick 任务行的 `id` 直接提交；`record_ids` 是**跨表**全局唯一表，这些 id 早被真实会话 / 文档 / entry 占了，`check_ids` 整批拒绝。单测用的空库没有这些行，所以一直是绿的。

**怎么防**：id 只能来自 `Storage::mint_id`（新增 `nous_durable::session::commands::arm_sleeping_tick` 统一铸造 + 提交），拍号只住 `input.seq`；回归判据是「先建两条会话占掉 id 2/3，再写第 2 拍必须成功」——直接复现线上拒绝，不许再拿空库测 tick。

## 2026-11-22 · 页面上凭空多一条「加载失败：read …/data/nous.json: No such file」

**症状**：扩展清单里冒出一条名字叫 `data` 的「坏插件」，错误是读不到 `nous.json`；去查那条
扩展本身永远查不出问题（因为它根本不是扩展）。

**根因**：变体绑定表住在 `<NOUS_EXTEND>/data/extensions.local.json`（`repos::variant_tables_from_env`；2026-12-08 合仓后已搬到 `NOUS_DATA/variants/`），
而 `manifest::scan` 把扩展根下的**每个目录**都当成候选扩展。运行时的数据目录被当成坏插件上报。

**怎么防**：`manifest::RESERVED_DIRS = ["data", "artifacts", "trash"]` 在扫描时跳过（点开头照旧跳过）；
判据 `runtime_data_dir_is_not_an_extension`——根下同时放 `data/` 和一条真扩展，只许扫出真扩展。

## 2026-11-24 · 真供应商收到的请求 `messages: []`：模型对着工具清单自说自话

**症状**：j1900 上真发一条「1+1 等于几」，助手回「你好！我在 /srv/nous/work 工作目录里，
目前没有收到具体任务」。抓供应商请求体：`{"messages":[],"tools":[…]}` —— 连 system 都没带。

**根因**：轮次装配上下文时从 `id = 1` 往上逐个 `get_entry`，**遇到第一个缺失就 `break`**。
entry id 是**全局单调**的（一条序列被所有会话共用），真库里 id 从 24041 那种数字开始，
第一跳就是 `None` → 整段转录被丢掉。单测库的 id 恰好从 1 连续，所以一直是绿的。

**怎么防**：上下文只能按**会话**查（`nous_durable::session::transcript::entries_in`，
按 id 降序取最新 N 条再翻转）；判据写进 `providers_elements.rs::a_real_turn_answers_through_the_elements_provider`
—— 断言供应商请求体里有用户那句话（`contains("ping")`），不只看答案落库。

## rsync 到残留的 /tmp 目录会把 docs 多嵌一层（2026-11-24）

**症状**：第二次跑 `deploy.sh`，在「落产物」那步 `cp: /tmp/nous-docs/plugins 没有那个文件或目录`。

**根因**：`rsync -a $stage/docs $HOST:/tmp/nous-docs` —— 目标目录上次中断时还在，
rsync 把源目录**名字**也带过去：内容成了 `/tmp/nous-docs/docs/plugins`；脚本按
`/tmp/nous-docs/plugins` 取，于是落空。首次部署不会撞上，第二次才炸。

**怎么防**：同步前先 `rm -rf` 目标，源和目标都写尾斜杠（`$stage/docs/` → `/tmp/nous-docs/`），
语义才是「把里面的内容放到那里」；`upload_artifacts` 与 `--docs-only` 两处都按这个写。

## 共用 main 工作树里未提交的改动会被别人的 commit 卷走（2026-11-24）

**症状**：本地改的 `scripts/deploy.sh` 在 `git status` 里消失，却出现在别人推的 commit 里
（message 也跟内容无关）；`git log -S` 才查得到。

**根因**：`/opt/Nous-src` 是多会话共用的 main 工作树，别人 `git add -A` 不区分「谁改的」。

**怎么防**：动代码前先 `git worktree add /opt/Nous-src-<主题> -b fix/<主题>`，共用 main
上一秒都不留未提交文件（AGENTS.md 的「一个 worktree 一个分支」就是为这个）。

## 远端开发机的 `cargo` 是 wrapper，会盖掉你传的 `CARGO_TARGET_DIR`（2026-11-25）

**症状**：在远程工作树里 `CARGO_TARGET_DIR=/workspace/av-target cargo test --workspace`，
`nous-device/tests/manifest.rs` 报 `cargo metadata 可跑: NotFound`；单跑 `-p nous-device` 却是绿的。
`verify.sh` 同一条（第 1 段「有失败」），其余全绿。

**根因**：`/usr/local/bin/cargo` 是个 bash 包装：`export CARGO_TARGET_DIR=/workspace/nous/target`
之后才 `exec` 真 cargo。于是「工作树 A 的测试二进制」配「工作树 B 的产物目录」，
测试里 `Command::new("cargo")` 又继承了这个被改写的环境 → 找不到可执行文件 / 读到别人的源。

**怎么防**：远程跑判据时显式绕过 wrapper —— `PATH=/workspace/cargo/bin:$PATH` +
`CARGO_TARGET_DIR=<本工作树专用>`，别依赖 `/usr/local/bin/cargo`。共享一个 target 目录
还会让两个工作树的 `build.rs` 生成物互相顶掉（`plugin_versions.rs` 就是其中之一）。

## axum 同一 path + 同一 method 声明两次 = 启动期 panic（不是「后者覆盖」）

**症状**：`Route::new("GET", "/v1/x/file", .. || get(a).put(b))` 再补一条
`Route::new("PUT", "/v1/x/file", .. || put(b))` —— 编译过、单元测试过，
真起 `nous-app` 时 axum 在 `route()` 里 panic（`Overlapping method route`）。

**根因**：`Router::route()` 对已存在的 path 会**合并** `MethodRouter`，合并到同一个 method
才报错；`GET` 那条里 `.put()` 已经把 PUT 用掉了。

**怎么防**：一条路径上每个 method 只声明一次 —— `GET /file` 那条只写 `get(file)`，
`PUT /file` 另起一条 `put(save)`（`library-skill` / `nous-prompts` / `library-extend` 都是这个写法）。
声明条数也因此等于端点数，别为了「看起来聚合」把两个 method 塞进一条。

## 搬家 + 改名放在一张票里：先跑一遍「只改名」的编译，再搬端点

**症状**：一次改完目录名 + 包名 + 15 条端点，编译错误混在一起分不清是改名漏了
（`nous_ext::` 没换）还是端点搬错。

**根因**：改名是**全局机械替换**（crate 标识、Cargo 依赖、`plugin.toml`、判据脚本里的
路径字面量），搬家是**语义改动**；两者失败的信号长得一样。

**怎么防**：先把改名做完、单独过一次 `cargo check --workspace --all-targets`（绿了再搬），
要不要拆成两个提交随意 —— 关键是「改名没漏」这个信号别被搬家的错误淹掉。
判据脚本里的路径字面量（`verify.sh` 的 spawn 哨兵、
`docs/boundary-baseline.txt`、`*_endpoints.rs` 里 `workspace_root().join(...)`）
改名时最容易漏 —— 它们不在 React/cargo 的视野里，只有 `verify.sh` 会红。

## 单段 PascalCase 全名被版本判据跳过（2026-11-26）

**症状**：`Skill` / `Models` 这类无 `_` 的 PascalCase 全名在 `plugin_versions.rs` 的
`module_name_ok()` 里既不匹配 `Vendor_Module` 也不是小写连字符名 → `plugin_dirs()`
跳过它，版本比对空转而测试仍绿。

**根因**：规则 12 允许单段全名，但判据只实现了两段与 legacy 两支；空集不报红。

**怎么防**：判据补 `single_pascal` 一支，并钉正反哨兵：`dir_of("Skill")=="Skill"`、
`dir_of("Models")=="Models"`、`module_name_ok("Skill")` 为真，同时
`Nous_device` / `nous-device_Extra` 仍为假。新增全名形态时先补判据再改清单。

## 2026-11-26 · `docs/plugins.md` 的表格行里不许出现裸 `|`

**症状**：`capabilities_manifest` 报「六列在 docs/plugins.md 里一行都对不上」，
打印出来的行看着完全正确。

**根因**：那一行里写了 `` `PATCH|PUT /v1/triggers/{code}` `` —— 表格用 `|` 分列，
裸的竖线把一行切成两半，`split('|')` 得到的不是 10 格，六列比对自然全错。
同一类还有**行尾漏了 `|`**（少一格，cells 长度也跟着变）。

**怎么防**：端点列表里要写两个方法就写「`PATCH / PUT`」，不要用竖线；加完行先数
`awk 'NR==行号' | grep -o '|' | wc -l` 应该是 9 个。

## 2026-11-26 · 改模块全名 = 五处联动

**症状**：只把 `plugin.toml` 的 `name` 从 `Element_Models` 改成 `Models`（目录、包名、capability、
组 id 一个字没动），`scripts/plugin-versions.py --doc-check` 立刻红两条，`capabilities_shapes`
的字段快照也跟着漂。

**根因**：这两处都按「插件身份」算，不看目录 —— `MANIFEST_KEYS` 里有 `name`，改它就是 minor
（考古从 `0.2.0` 跳到 `0.3.0`）；快照里 `modules[].version` 报的是插件自己的版本（规则 8），
版本一涨快照就漂。改名票的「只改一行」是假的：还要改 `meta.rs` 的 `MANIFEST`、`/v1/_routes`
的 `MODULE`、版本线表（`Models` 与顺带 +patch 的 `server` 两行）、快照。

**怎么防**：改全名前先按这五处列清单（`plugin.toml` / `MODULE` / `MANIFEST` / 版本线表 /
快照），改完依次跑 `check-plugins.sh`、`plugin-versions.py --check --doc-check`、
`cargo test -p nous-server`。别用 `--write-doc` 图省事 —— 它会顺手改写其它插件那几行。

## 2026-11-28 · 插件合进 `main` 漏 `MANIFEST`：端点能打、注册表里没有

**症状**：插件合进 `main` 之后，它的端点 `curl` 得到 200、数据全对，但 `/v1/_routes` 里
一条都找不到，`/v1/capabilities` 的模块清单里也没有它；桌面端启动日志反复报
「路由漂移：客户端认得但引擎没有：GET v1/modules/graph」。

**根因**：注册表是「`meta::ROUTES` ∪ 各插件 `routes()` 声明，**再按 `MANIFEST` 过滤**」。
往 `routes()` 加端点、往 `docs/plugins.md` 加行，但漏了 `crates/Nous/Server/src/meta.rs`
的 `MANIFEST` → 声明被整块滤掉（`line_enabled` 找不到这个模块 = 没开）。二进制里能打、
注册表里不存在，两边长期不一致。

**怎么防**：加插件时三件一起改（`plugin.toml` / `docs/plugins.md` 行 / `MANIFEST` 行）；
判据已经有一条 —— `cargo test -p nous-server --test capabilities_manifest` 会逐列比对
`MANIFEST` 与文档表，但**它只校验「写了的那几行」**，漏写一行不会红（行数断言是硬编码的）。
所以新插件落地时，顺手把那条 `assert_eq!(manifest.len(), N)` 数一遍。

## 2026-12-02 · 三处视图各自判 enabled，关掉模块只挡住一条路

**症状**：`/v1/modules/Element_Core/enabled` 回 200，`_routes` 里 Element_Core 的端点没了，
但 `capabilities` 仍声明它们、`openapi.json` 仍列着 paths；curl 打过去还 200。

**根因**：启用判定写了三份（视图两份 + middleware 一份），新加的覆盖集只接到了其中一处。

**解**：`nous_device::routes::line_enabled(manifest, module, overrides)` 收覆盖集参数，
三个视图与 middleware 全调它；`enabledEndpoints` 也只转发这一份结果。判据要同时打三处视图：
关掉一个模块后，`_routes.routes`、`capabilities.modules[].endpoints`、`openapi.json.paths`
三处必须一起少掉它的端点。

## 2026-12-02 · 回包里算 routes 两格时，不要用「当前覆盖集」重算

**症状**：关闭请求回 `routes.enabled` 仍是 8，`changed:true` 却看起来没生效。

**根因**：回包在覆盖集更新之前/之后读了两次不同的状态，或者用旧状态跑了判定。

**解**：`line_enabled` 的判据只跑一次，但要用「假设这个模块是目标状态」的覆盖集
（`with_hypothesis`）跑；重放则直接回第一次的整份回执，连 routes 两格也不重算。

## 2026-11-29 · 全量 `cargo test --workspace` 偶发赤，单跑那个文件却全绿

**症状**：`extension_runtime_endpoints` 在 32 核共享编译机上一次红一次绿（`curl … /v1/device`
连不上、`nous-app` 60 秒没起来、父进程死后留扩展进程），`cargo test -p nous-server --test
extension_runtime_endpoints` 单独跑却 3 passed。

**根因**：这批判据要拉真 `nous-app` + 真扩展子进程，全 workspace 默认按核数并发时机器内存
被别的会话吃到只剩几 G，进程起不来 / 启窗口被挤掉；跟本分支的改动无关。

**解**：全量用 `cargo test --workspace -- --test-threads=8`；红了先单跑那个文件复核，再判是不是
自己的锅（别改测试去迁就机器）。

## 2026-11-29 · 死链分类在中文机器上判不出：git 报错文案跟着 locale 走

**症状**：`f2e3a9c`（merge #100）之后，`LC_ALL=zh_CN.UTF-8` 的机器上
`cargo test -p nous-repo --test upstream` 3 挂、`-p nous-server --test upstream_endpoints` 2 挂
（`404 要报 repo-gone：Io("git fetch 失败：致命错误：仓库 '…' 未找到")`）；纯英文机器上同树全绿
—— 「1696 全绿」是环境红利，不是回归证据。

**根因**：`classify_failure` 只认 git 的英文报错句（`not found` / `returned error: 403`），
而 git 的 stderr 走 gettext 跟宿主 locale 走；zh 机器上装了 `git.mo` 就吐中文，分类不中。

**解**：唯一调用面 `git.rs` 的 `git()` / `git_push()` 都钉死 `LC_ALL=C`（判死的证据语言要
由我们决定，不是枚举各国正则）；复现/回归时把宿主的
`/usr/share/locale/zh_CN/LC_MESSAGES/git.mo` 拷到测试机上即可开关中文路径。

## 2026-11-29 · 共享 `CARGO_TARGET_DIR` 吃进陈旧 rlib：改了源码测试行为不变

**症状**：远端两个 worktree（main / fix 分支）共用 `/workspace/target`，fix 分支上
`git.rs` 的改动明显生效不了——挂的测试连报错文案都和 main 一字不差；`touch` 源文件强制重编后立刻转绿。

**根因**：跨 worktree 复用同一 target 目录时，cargo 的指纹/时间戳判断会漏判这次源码变更，
直接复用了旧 rlib。

**解**：共享缓存跨 worktree 切换后，先 `touch` 改过的源文件（或 `cargo clean -p <crate>`）
再跑测试；对「改动没生效」先怀疑陈旧产物，再怀疑代码。

## 2026-11-30 · 生成物表在合并中途重算：漏算本分支自己的提交

**症状**：解 `docs/plugin-versions.md` 的合并冲突时顺手 `--write-doc`，提交后 0d 又红
（Repo 48 ≠ 49）：表是在 HEAD 还指着 main 旧尖（合并未提交）时算的，分支侧的
Repo 提交没进 git log。

**根因**：考古计数从 `git log HEAD` 出；合并未提交时 HEAD 不含 MERGE_HEAD 的提交。

**解**：生成物（版本表、routes、快照）一律在**合并提交落地之后**再重算；冲突先随便
解一边，提交完跑一遍 `--doc-check` 验收。

## 2026-11-30 · 发布锁的键只写了名字：不同仓的同名触发器互相 409

**症状**：三个新判据各自在独立临时仓里发布 `daily-digest`，只有第一个能走，
另两个在**第一次** publish 就回 `{"error":"触发器正在发布：daily-digest"}`。

**根因**：`publish_gate` 的静态表以 `name` 为键，而 `name` 只在单仓里唯一；
并行测试（甚至线上多仓）把同名当成同一条。

**解**：锁键 = `(仓根, 名字)`；409 的边界是「同一个仓里的同一条」，不是「全世界的同名」。

## 2026-11-30 · #104 pin / tags / check

**症状**：pin 到一个旧 commit 后，`tree` / `file` / `states` 看到的还是分支最新版；`tag_orphan`
在上游删 tag 后仍报 false。
**根因**：pin 把镜像 checkout 成 detached HEAD，但 `refs/heads/<branch>` 还指着最新版，而
`head()` 优先读分支 ref；`git fetch --tags` 不带显式 refspec + `--prune` 时不会删本地已删的 tag
（`--prune-tags` 配默认 refspec 实测也不生效）。
**解**：镜像的「当前那一版」一律 **HEAD 优先**、分支 ref 只当兜底；tag 抓取统一走
`fetch --depth=1 --force [--prune] origin '+refs/tags/*:refs/tags/*'`（一处参数，refresh 带 prune）。

**症状**：拿 annotated tag 的 sha 去 pin/checkout 失败。
**根因**：`for-each-ref` 的 `%(objectname)` 对 annotated tag 是 **tag 对象**，不是 commit。
**解**：按 `%(objecttype)` 取剥壳后的 `%(*objectname)`；`ls-remote` 认 `refs/tags/x^{}` 行。

## 2026-11-30 · 同一触发器连点两次发布：两条提交 + 两个 cargo 抢同一个 target

**症状**：`git log` 里两条 `trigger(<name>): vX.Y.Z`；日志里两次 `cargo check 开始` 交错。

**根因**：publish 是同步长请求，五步（check → build → index.json → commit → push）里
**没有任何互斥**；cargo 自己的 target 锁只挡编译，`index.json` + `commit` 两步不排队。

**解**：按 `(仓根, name)` 抢进程内的 `publish_gate`（`#107` 落地时与 rollback 共用），
进行中回 409 `stage:"lock"`；释放走 `try_lock` 的 guard —— 这个函数有十来条早退，
手写释放必然漏一条（漏的那条会把触发器永久锁死）。

## 2026-11-30 · rsync 保留源 mtime：远端 cargo 把改动当「没变」直接绿

**症状**：remote-build 把 worktree rsync 到开发机后，`cargo check/test` 几秒内
`Finished`，日志里没有 `Checking <你改的 crate>`；`touch` 一次再跑才对。

**根因**：`rsync -a` 把本地文件 mtime 原样带过去；若目标目录里的产物比源文件新，
cargo 的 mtime 判据认为源码没变。之前 touch 过的文件下一次 rsync 又被改回旧 mtime。

**解**：判绿之前先看日志里有没有 `Checking` 你改的那个 crate；要强制重编就在
rsync **之后**、同一条 ssh 里 `find crates -name '*.rs' | xargs touch` 再跑 cargo。

## 2026-12-06 · `git checkout <hash> -- <path>` 成功不代表「这一版有这条」

**症状**：回滚到一条**别的目录**的提交时，`git checkout` 退出码 0（它只覆盖 pathspec 里的
路径，其余原样），于是「该版本不存在」被静默当成成功 —— 盘上什么都没变，客户端以为回滚了。

**根因**：`git checkout <commit> -- <path>` 的语义是「把 `<path>` 恢复成该提交里的样子」；
该提交里没有这个路径时它**不动手也不报错**。

**解**：先问一句 `git cat-file -e <hash>:<name>`（再配 `rev-parse --verify <hash>^{commit}`
挡掉 tag/树），两条都过才 checkout；`filesChanged` 用 checkout 之后的 `status --porcelain`
收，别拿 `git show --name-only` 猜。

## 2026-12-06 · `filesChanged` 用事后 `git status` 收 = 两头都漏

**症状**：回滚到旧版之后盘上仍留着新版独有的已跟踪文件（`git checkout <hash> -- <path>`
只写目标提交里有的路径，不删多出来的）；回滚前就脏、又被 checkout 覆盖掉的路径在回执里
看不见（事后 status 里它们已经跟目标提交一致）。

**根因**：把「这次动了什么」当成「现在跟 HEAD 差在哪」来算 —— 两件事在 checkout 之后就分叉了。

**解**：动手**之前**算一次 `git diff --name-only <hash> -- <name>/`（含将被覆盖的脏路径），
checkout 之后把 `ls-tree <hash>` 与 `ls-tree HEAD` 的**集合差**（HEAD 多出来的已跟踪文件）
从盘上删掉，两半并起来才是 `filesChanged`。全程只走 git 的已跟踪面，不扫目录 → 未跟踪草稿
碰不到。注意别用 `git diff <hash> HEAD` 当集合差：它把「两边都有但内容不同」也算进来，
按它删就把回滚做成了删除。

## 2026-11-30 · #113 快照 500 `delta replay is not wired`
**症状**：`interval_ms` 改成 100ms 后，页面一重连就 500（轮次本身跑得好好的）。
**根因**：`snapshot` 读 `pi.live` 走旧引擎的只读投影 `latest_base_content`，它只认 base、见 delta 就报错。
**解**：`pi.live` 按 seq 重放 delta（`replayed_content`）；旧引擎文档仍「delta 一律报错」。

## 2026-11-30 · #113 节拍调到 100ms 也没用：表是冻结的
**症状**：节拍已是 100，慢流跑完，`pi.live.generation.message` 一个字节都没有。
**根因**：驱动器给了 `ManualClock::new(0)`，生产路径没人 `advance`，`wait_until` 永不返回。
**解**：时钟由组装根注入（`TurnRuntime.clock`，生产实现只在 `Server/src/clock.rs`）。

## 2026-12-01 · #113 续写中途再崩，半截原文永久丢了
**症状**：接管续写时 sse 的正文先被抹掉再长回来；中途再崩，库里 `generation.message` 只剩续写片段。
**根因**：`flush` 的 diff 是「半截 → 续写」，长度对不上 → 整块 `s`（替换）而不是 `a`（追加）。
**解**：起轮把半截写成 live 的**基线**（`pi.live.generation.message`），流的每片都拼在它后面再算 diff。

## 2026-12-01 · #113 deploy-check 判据 16 空转
**症状**：`DELTAS=0` 也绿、`grep -c` 帧数「有帧」就绿，重跑整轮同样绿。
**根因**：断言只数个数、验有无，不验内容；0 与「没判」长得一样。
**解**：`DELTAS>0` 才继续（否则 bad + skip 后续），帧数打命中行，正文必须以快照里的半截开头。
**代价**：探针会话跑完留在库里（名字带 `deploy-check-113`），不自动 purge —— 撕原件要先进归档。

## 2026-12-01 · 判据脚本里 tab 缩进的 heredoc，python 一定 IndentationError

**症状**：`判据 16` 的库判据（`VERDICT=…`）常年打一串 `File "<stdin>", line 1 … IndentationError`，
可判据照旧打印「绿」——因为它的输出只被 `jq -r` 拿去比对，空了就落到 skip。
**根因**：heredoc 用 `<<'VERDICT'`（不是 `<<-`），正文被 tab 缩进照搬给 python；脚本本身从没跑通过这一条。
**解**：heredoc 正文永远顶格写；改完用 `python3 -c 'ast.parse(...)'` 单验一次，别等真机。

## 2026-12-01 · 验收脚本的等待窗口比引擎的接管窗口还长

**症状**：`判据 16` 连跑几轮忽绿忽红：有一轮 `abandoned 1 / submission=unanswered`，日志是
`启动扫描：abandoned 1 条，待接管 0 条`。
**根因**：脚本为了等「正文出现」把重启推迟到用户消息之后 10 分钟开外，而接管窗口正好 10 分钟 ——
引擎**按设计**把它定稿成 abandoned（不是 bug）。
**解**：判据自身的等待必须留在窗口内（现在预读 ≤90 秒）；想验内容判据，就要在窗口内抓到 text 锚。

## 2026-12-04 · 给 `fires` 加列，`scripts/verify.sh` 里那条手写 `INSERT INTO fires VALUES (...)` 当场红

**症状**：`3d. #58 触发器观测` 段造库失败，`--triggers` 拿到空库；或者补上值以后
`length(params)` 与迁移里的列顺序对不上。

**根因**：`verify.sh` 用无列名的 `INSERT INTO fires VALUES (...)` 塞老五列。`ALTER TABLE
ADD COLUMN` 之后列数变了，无列名插入必须**按新列数**给全值，而脚本是手写的第二份形状。

**解**：判据脚本造数据时**一律写列名**（`INSERT INTO fires (trigger_code, fire_at, ...)`），
只写自己关心的列，其余靠 `DEFAULT`；迁移只加列、不回填，老行因此天然读成 `null`。

## 2026-12-04 · 给草稿 JSON 算行号：`skip_ws` 只跳空白不记账，所有行号都退回 1

**症状**：`manifest_issues` 的 `line` 全等于 1（或只等于第一个键的行），判据看着绿、
标红位置全错 —— 编辑器把 `params[1].default` 标到第 1 行。

**根因**：单遍扫描里换行有两处来源（跳空白、读字符串里的转义 `\n`），只让后者推进行号，
`skip_ws` 默默吃掉 `\n` → 行号永远停在起始值。

**解**：`skip_ws(chars, &mut line)` 把换行记账写进同一个签名，凡是跳过空白都走它；
判据里钉死手数的行号（`params[0].type` = 8、`params[1].default` = 13），不拿实现自证。

## 2026-12-04 · `pending_diff` 的 `before` 永远是空串

**症状**：拿 `repo.pending_diff("<name>/nous.json").before` 当「HEAD 里那一版」用，永远读到空串，
于是「已发布 vs 草稿」的对比静默退化成「没有基线」——判据看着绿，其实一条都没比。

**根因**：`views.rs::pending_diff` 里写的是 `git_ok(root, &["HEAD:{path}"])`，少一个 `show`；
git 把 `HEAD:...` 当子命令名报错，`git_ok` 的 `Err` 又被 `unwrap_or_default()` 吞成空串。

**解**：要「某个提交里那一版」走 `history_diff(name, <hash>, path)`（`cat-file -p <hash>:<path>`）；
`preflight` 的 HEAD 基线就是 `status().head` + `history_diff`。修 `pending_diff` 会动文件面
`base` 的语义，得另开票。

## 2026-12-04 · 试跑「不落盘」被 `Cargo.lock` 打破

**症状**：`POST /v1/trigger-projects/test` 之后 `git status` 多出 `?? <name>/Cargo.lock`，
票面第 3 条（不落盘）判据红。

**根因**：`cargo run --manifest-path <工作区>/Cargo.toml` 会把锁文件写在 `Cargo.toml` 旁边，
`build.rs` 也可能往项目目录落东西 —— 「只读地跑一遍」在 cargo 这里不成立。

**解**：把项目目录**复制**到一次性临时目录再跑（跳过 `target` / `.git` / 隐藏项），
`--target-dir` 仍指共享的 `${TMPDIR}/nous-trigger-build/<name>` 复用依赖产物；
判据钉死 `git status --porcelain` 只留「我自己改的那一处」。

## 2026-12-04 · `run_capture_async` 加 stdin 时 `child.wait_with_output()` 拿走所有权

**症状**：`tokio::time::timeout(t, child.wait_with_output())` 之后想 `child.start_kill()`
—— 编译报 E0382「borrow of moved value」。

**根因**：`wait_with_output(self)` 吃掉 `Child`，超时分支里拿不回句柄，进程就杀不掉。

**解**：两条管道各起一个读任务（`AsyncReadExt::read_to_end`），`child` 留在手里 `wait()`；
超时才 `start_kill()` + `wait()`。顺带解决「产物读 stdin 到 EOF 而父进程等它退出」的死锁
—— 写完 stdin 立刻 `drop`。

## 2026-12-01 · 三个 `*check` 开关一起传，`--doc-check` 被静默跳过

**症状**：`plugin-versions.py --check --doc-check --json-check` 报 `mismatched=0`，可单跑
`--doc-check` 立刻三条红（Server / Tools / Trigger_Core 的提交数与推出全对不上）。

**根因**：`main()` 里 `--json-check` 分支在 `--doc-check` 之前就 `return 0`，一条命令传三个
开关时只有第一个生效 —— 这正是 `AGENTS.md` 说的「空跑的绿比红更危险」。

**解**：三个开关并进同一段分支，各自累加 `bad` 再统一汇总（不再各自 `return`）；
负向哨兵两条：改文档表一格、改 `plugin-versions.json` 一格，都必须变红。

## 2026-12-04 · `rbuild.sh` 跑 `cargo check/test` 一点输出都没有（不是绿）

**症状**：`/opt/_wf/rbuild.sh <仓> <名> check --workspace` 立刻返回、stdout/stderr 全空；
看起来像「没事可做所以绿了」，其实连 `cargo check --bogus-flag` 的报错也吞了。

**根因**：那台机器上 ssh 非交互会话里子进程的 stderr 不回到本地（`sh -c 'echo e >&2'`
也看不见）；cargo 的进度、warning、error 全在 stderr，于是「空输出」被误读成成功。

**解**：让远端自己把 stderr 并进 stdout —— 给 rbuild 多传一个**带引号**的 `'2>&1'` 参数
（`rbuild.sh … check --workspace '2>&1'`），它在远端命令行里就成了重定向；长任务再
`'>' <log> '2>&1' '&'` 落到 `/workspace/<名>.log` 轮询，别拿空输出当判据。

## 2026-12-04 · `pending_diff` 的 `before` 已由 #124 修成 `cat-file -p`

**症状**：同上一条；修完后「HEAD 里有这个文件」才第一次真的被读出来 —— 改过的文件不再
被算成新增，`has_changes` / 文件面 `added`/`removed` 也跟着对了。

**根因**：同一条（`git_ok(root, &["HEAD:<path>"])` 少子命令，错误被 `unwrap_or_default()` 吞掉）。

**解**：`git::content_at(rev, path)` 是「某个提交里那一版」的**唯一写法**（`cat-file -p`），
`pending_diff` / `history_diff` 都走它；契约里 `before` 仍是字符串，新文件回空串。

## 2026-12-08 · 上游删了一条技能，`upstream/tree` 回 500 + git 英文原文

**症状**：`GET …/upstream/tree?path=ask-matt`（上游已删该目录）回 500
`{"error":"git ls-tree 失败：fatal: Not a valid object name <sha>:ask-matt"}`，
客户端只能当引擎故障，没法引导人「换地址 / 删掉」。

**根因**：`ls-tree` / `show` 对不存在的路径退 128，`git_ok_with` 把这行 stderr 原样拼进
`RepoError::Io` → `Refusal::internal`（500）。「对象不在 HEAD 里」是上游漂移，不是服务端算错。

**解**：`upstream.rs::classify_path_gone` 白名单三种句子（`Not a valid object name` /
`does not exist in` / `exists on disk, but not in`）归一成 `RepoError::PathGone` → 404 +
`kind:"path-gone"`；`git_ok_with` 不动，盘满 / 对象库坏了仍是 500。

## 2026-12-01 · #126 负面判据：镜像没拉过是 400，不是票面写的 500

**症状**：#126 票面第 2 条写「镜像目录被删 / `NOUS_DATA` 只读之类 → 仍是 500」；实测
`rm -rf <data>/upstream/<name>` 之后 `upstream/tree` 回 **400** `{error:"skills: 还没拉过镜像 —— 先 refresh"}`。

**根因**：`Upstream::mirror()` 的既有语义（镜子不存在 = 参数/状态不对，先 refresh）就是 400；
这条比 #126 早，和 path-gone 的判定没有交集 —— 差别只在票面把这一档估成了 500。

**解**：不为了迁就票面把 400 改成 500（那会改掉票面之外的既有语义）。判据只钉「不是 404、body 里
没有 `kind:"path-gone"`」（`missing_mirror_is_not_path_gone` / `read_only_data_dir_is_not_path_gone`）。
**待人类拍板**：票面 #126 那句「仍是 500」要不要改成「仍是 4xx 本地错误」；只读那一档实测连错误都不出
（`tree` 只读盘，回 200），同样只钉「不许归一成 path-gone」。

## 2026-12-01 · #126 真上游复现：`mattpocock/skills` 的 `ask-matt` 回 404 人话

**症状（修前）**：`GET /v1/repos/skills/upstream/tree?name=mattpocock&path=ask-matt` 回 500 +
`git ls-tree 失败：fatal: Not a valid object name <sha>:ask-matt`。

**根因/解**：同 2026-12-08 那条（`classify_path_gone` 归一成 `PathGone` → 404 + `kind:"path-gone"`）。

**复现证据（2026-12-01，开发机临时 `NOUS_DATA`/`NOUS_DB`/`NOUS_TOKEN_FILE` 起真进程）**：
订 `https://github.com/mattpocock/skills` → `refresh` HEAD `fe3b143d…`；
`git ls-tree -r -l HEAD:ask-matt` → `fatal: Not a valid object name HEAD:ask-matt`；
端点回 `404 {"error":"这条技能在当前上游版本里不存在（可能已删除或改名）","kind":"path-gone","source":"mattpocock"}`。
## 2026-12-09 · `GET /v1/models` 真装配回空表（`items:[]` + `catalog.state:"missing"`）

**症状**：真装配（元素库有有效供应商 + 密钥可解）下 Desk 的 config 面板模型清单恒空，
客户端没打错端点。

**根因**：真装配分支写着 `let _ = models; ModelsResponse::default()`，把 `config.catalog()`
的结果整份丢掉；且算编目的位置在 `providers::build` 之前，那时还没有已绑定集合。

**解**：编目改成「元素组投影 ∩ 已绑定供应商」—— 用 `ProviderSet::models()` 的
`provider/modelId` 过滤元素组投影（字段与 `/v1/models/elements` 同源，两条数据面不分叉），
一条都没绑上时回诚实空表（不许拿离线 faux provider 的 `models()` 顶上）；
`current_catalog` 里装配优先于元素组投影（`#129`）。

## 2026-12-10 · 内存 `HashSet` 当工具调用幂等键，重启后失效

**症状**：同一组工具结果重放本该只落一次（EX-21），但进程重启后重放又写了一遍——
`entry_id` 涨、mutation 翻倍；`audit.rs` 的 `committed_calls: BTreeSet<u64>` 在，但重启后是空的。

**根因**：幂等集合只在内存；调用身份又是 `next_call()` 的进程内 `AtomicU64`（重启归零），
同一逻辑调用拿不到同一身份。

**解**：`commit_tool` 改成扫库判重（同 `commit_event`，按 `pi.tool-result` 的 `data.call`），
调用身份改由 durable 事实给（`Audit::next_call_id` / `Runtime::call_tool_with_id`）。见 `docs/decisions.md` 2026-12-10。

## 2026-12-11 · memo 的 first-writer-wins：先读、放锁、再提交，就成了 last-writer-wins

**症状**：两个并发候选写同一个 memo 名，各自都写成功；重开后读到的是后写的那个。

**根因**：「读已提交（没有赢家）→ 释放存储锁 → 再提候选」之间有窗口，两个候选都看到「没有」。

**解**：读改写必须在同一把 `Session` 存储锁里（`TaskHost::memo`）。判据 `a1_two_concurrent_memo_candidates_share_the_first_durable_winner_across_reopen`。

## 2026-12-12 · 终态「四件事」分四次写，崩溃后留下半套

**症状**：kill -9 落在终态转移中间，重开后见到「task 已 terminal 但结果 entry 不在」或
「文档已退役、submission 还 queued」这种半套状态。

**根因**：写终态 record、结果 entry、任务域文档退役、submission 结算各自 `commit` 一次；
进程在任一次之后死掉，前面已落、后面没落。

**解**：四件事拼成**一批** `StorageWrite`，`TaskHost::finish_tool` 一次 `commit_and_publish`
提交（判据 `a5_terminal_transition_*_in_one_commit` / `..._rolls_back_all_four_when_one_write_throws`）。

## 2026-12-12 · A2 调度器：没有 `Tx` 时「决策区」退化成「读一遍、放锁、再提交」

**症状**：scheduler 每次决策扫一遍库、放锁、再逐条提交；写者只有一个时看不出问题，写者一多就会
出现「mark 落了、在飞的 run 还没看到又提交了一次」。

**根因**：本库 `Session::commit(batch)` 只有批量写，没有「带读的事务回调」，上游 `#region` 的
「读到未发布的写就等它发布再重跑」无法表达。

**解**：A2 用「串行驱动 + 每次决策重建 ownership」把窗口压到观察不到；`TaskHost::runtime_commit`
的 gate（run 模式带 abort mark → 拒绝）是结构性兜底。写者变多时补 `pub(crate) commit_with`，见
`docs/decisions.md` 2026-12-12 反悔点。

## 2026-12-12 · A2：`completing` hold 的判据必须看「候选记录」，不能只看已提交记录

**症状**：任务提交 `Terminal` 的同一次事务里创建的子任务（例如 generation 在自己拥有的会话里
建任务）如果只看提交前的库，`has_owned_live` 会说「没有」，于是直接终态、子任务反而成了孤儿。

**根因**：hold 的判据「下面还有没有活着的普通自有工作」要在**这次提交的候选**上判，而不是提交前
快照上判（spec §5.5 rule 1「judged on the commit's candidate records」）。

**解**：A2 的最小实现里 `TaskHost::runtime_commit` 在处理 `Terminal` 前重读一次、用
`OwnershipIndex` 判；**同一批里创建的子任务**这条（候选 overlay）还没做，留 TODO——A3 的
`finish`/`drain` 在同一提交里建 afterRun 任务时要补。

## 2026-12-13 · A3：`pi.assistant` entry 的 `reason` 只能是 TerminalReason 五值

**症状**：generation 相位给工具调用那条 assistant entry 写 `reason:"tool_use"`，提交报
`stored entry record does not fit its type: unknown variant tool_use`；存储失败会**关掉 Session**，
于是下一次提交只报 `session is closed`，把真正的原因盖住了。

**根因**：`pi.assistant` 的 `reason` 反序列化到 `TerminalReason`（done/user_cancel/timeout/
extension_crash/abandoned 五值），中途的工具调用轮不是终态，不该带 `reason`。且 `Session::commit`
一旦存储失败就 `guard.take()` 收场，后续调用一律 `Closed`，故障信息只剩最后一句。

**解**：中途 assistant entry 不写 `reason`（终态才写 `done`）；调试存储失败时看**第一次**报错，别被
`session is closed` 误导。

## 工具槽的第一次进度提交必须是 `Set`，不是 `Append`（D4 #153）

- 症状：槽刚进 `running`（`output` 键还不存在）就发 `Append(["tools",i,"output"])`，
  draft 直接 `unresolvable path`。
- 根因：chord 的 `append_text` 要求路径当前**真的是字符串**；上游那句「`output` 作为一个
  字符串字段赋值，Chord 再 diff 成追加」就是这个意思 —— 第一次没有旧值可追加。
- 解：`append_tool_output` 里先查槽有没有 `output`，没有就走 `set_tool_output`（整段），
  之后的增量才是 `a`。发布器侧同理：全量与已提交前缀配不上时整段覆盖。
## #149 C6：注册表的工具束永远是空的 —— 握手不广播工具名

**症状**：`call_tool_selected` 解析工具恒得 `UnknownTool`，注册表 `tools()` 为空；C0 注释
写的是「工具名来自握手的名牌」。

**根因**：SDK 握手的 `nameplates` 帧只报**内容派生**的名字（`skill:<名>`，清单写不出来、
扫句柄才知道）；扩展注册的工具（`Extension::tool(...)`）从不向宿主自报名字。`project_extension`
拿 `handshake.names` 当工具束，于是进程外模型下注册表工具束必然为空。

**解**：工具归属由调用方给（`call_tool_selected(extension, tool, …)`）；注册表的
`resolve_tool` / `tool_wraps` 留作 agent 侧解析（工具束从 durable 真值填）的规则层，
`wraps` 声明（清单里的）才是注册表现在真正持有的。

## 2026-12-16 · D1：预铸 entry id 小于边界新 mint 的 id → 后继 run「nothing_to_answer」

**症状**：final 边界选中 followUp/steer 起后继 run，新 run 的 `prepare` 判 `nothing_to_answer`。
**根因**：entry 表按 **id** 排序；答案 entry 用调用方预铸的 id（如 300），边界 entry 用
`mint_id`（如 17/18），历史里答案排到了下一轮输入之后，`last_non_system_role` 看到 assistant。
**解**：答案 entry 先 mint（`entry_id == 0` 时在 `finish_answer` 里 mint），边界 entry 后 mint；
判据里手工固定 id 时先把分配器推过它们（`Storage::mint_id` 空推 + 一次提交）。

## 2026-12-16 · D1：`drive_to_end` 用 Run 模式驱动带 abort mark 的任务会空转

**症状**：会话 abort 后 `run_generation` 永不返回（测试 60s 超时）。
**根因**：`run_loop` 规则 3 见到 `abortRequested` 直接返回、不落任何状态；`drive_to_end` 每轮又用
`InvocationMode::Run` 调 `run_task_now`，任务停在 `running`，循环没有进展。
**解**：`drive_to_end` 按 `record.abort_requested` 选 `InvocationMode::Abort`，让 abort handler 落终态。
## 2026-12-15 · `?system=1` 一直回空串

**症状**：`GET /v1/sessions/:id/entries?system=1` 的 `system` 与每条 `delta` 都是 `""`，模型却确实
看到了提示词。

**根因**：端点只读 `model[].content`，引擎把段写在 `model[].sections` 里；两条 `pi.system` 写路径
（`routes.rs` 的 `model[].sections` 与 `audit.rs` 的 `data.text`）形状不同，读者挑错了那一份。

**解**：写与读都收敛到 `pi_durable::session::system`（`replay_sections` / `entry_text`）。
## 2026-12-15 · C4：`onYield` 续跑的答案 entry 不能复用 `input.entry_id`

**症状**：续跑之后第二轮 `prepare` 以 `nothing_to_answer` 结束，run failed；库里答案 entry 的 id
比续跑 `pi.user` entry 的 id 大。

**根因**：上下文顺序按 entry id（`active_messages` 按扫描序拼）。`input.entry_id` 是受理时铸的
（比当时所有 entry 都大），而 `pi.user` 续跑 entry 是提交时铸的（更小），于是顺序变成
user → 续跑 user → 答案，最后一条是 assistant。

**解**：续跑段**总是**先 `rt.mint_id()` 铸答案 id、再在提交里铸续跑 `pi.user` entry（ids 天然
递增）；第一段仍用 `input.entry_id`（A3 判据钉住）。


## 2026-12-17 · B4：「正整数」的嵌套 key 不是 `all(is_ascii_digit)`（`0` / `007` 合法）

**症状**：`executeTool(key: "0")` 被判非法，而上游只拒「正整数」，`0` 与带前导零的 key 是合法的。

**根因**：把「正整数」写成「全是数字」，顺手把 `0` / `007` 也拒了；同一条规则还决定 call ID
（`<父 callId>/<key>`）会不会和缺省位置 key 撞车。

**解**：逐字照抄上游 `/^[1-9][0-9]*$/`（首字符 1–9，其余数字）；判据 `b4_nested_calls_reject_bad_keys…`。

## 2026-12-17 · B4：`session.commit` 的拒绝在 `CommitOutcome::refused` 里，不是 `Err`

**症状**：判据里手写一份嵌套调用文档（`id: 101`）撞上同库 task id 101，`session.commit(...).await`
是 `Ok`，但之后 `find_document` / `snapshot(101)` 都读不到 —— 报成「成员文档不在」，看起来像
文档被静默丢了。

**根因**：存储层的拒绝（`Refusal::IdAlreadyBelongs`）走 `CommitOutcome { refused: Some(..) }`，
`SessionError` 只装「这次调用没法继续」的失败。`expect()` 加在 `Ok` 上把拒绝一起吞了。

**解**：判据里除了 `.expect("提交")` 还要断言 `outcome.refused.is_none()`；手造 id 用一段远离
task id 的区间。拒绝不是错（它是可预期的语义），但**空跑的绿**是。

## 2026-12-17 · 接线 #158：任务/entry 的 id 撞车

**症状**：`wiring` 后轮次直接失败 `ID 11 already belongs to entry`，或任务 `faulted` 成
`session is closed`（`host_commit` 把 CommandError 折成 Closed，原错误丢了）。

**根因**：起轮先铸 generation 任务 id，而生产按 `entry_id + 2` 推的答案 id / 另一条 `Storage`
句柄的内存 `next_id` 都还没让位；`Storage::mint_id` 只看打开时的分配器。

**解**：答案 entry 改在 final boundary mint（`entry_id: 0`）；`mint_id` 每次先读库里的
`next_id` 取较大者。判据见 `generation_hooks.rs::wiring_after_run_task_*` 与
`turn_end_to_end.rs`。

## 2026-12-17 · `scripts/check-desk.sh` 按已搬走的旧载荷写，烂了三周没人发现

**症状**：`check-desk.sh` 在基线上就红（`capabilities.presets` 不存在、`PUT` 400、`roster.items`
是空、`/v1/combos/Session-Template` 400），而它不在 `verify.sh` 里，所以没人跑、也没人改。

**根因**：判据脚本写死了当时的形状：模块叫 `presets`（早拆成 `Presets` / `Presets-Admin` /
`Combos`）、`PUT` 的 body 带 `spec`（现在 `preset.json` 的 `v` 在顶层、body 是扁平的）、名册键叫
`items`（`wire.md` 里是 `presets`）、combos 的段是 `Session-Template`（只有 `Ultimate-Template`）。

**解**：脚本按 `wire.md` 现行形状对齐（#158）；改了判据脚本就用 `sed` 弄脏一条期望值跑一次，
必须变红 —— 否则「绿」只是没跑。

## 2026-12-17 · `#155`：`submit_message` 的 `entry_id + 2 / + 3` 是算术保留，不落库

**症状**：两条会话先后受理、任一轮次的第一次提交之前，先受理那一条的 turn 立刻失败：
`live commit refused: Some(IdAlreadyBelongs { id: 6, table: Submission })`（submission 全收敛成
`model_error`）。32 条并发对话时是常态，不是偶发。

**根因**：`submit_message` 只 `mint_id()` 两次（user entry + submission），而
`assistant_entry_id = entry_id + 2` / `live_id = entry_id + 3` 只是**调用方的算术**；`mint_id`
只推内存里的 `next_id`，落库靠下一次提交的 `candidate_next_id_of`。于是提交之后 `next_id` 仍是
`entry_id + 2`，第二条会话的 `submit` 正好铸走这两个号 —— 第一条 turn 的 `seed_live`
（`DocumentCreate(live)`）与终态 Entry 就撞上别人的行。

**解**：**另开票**（纯性能票 `#155` 不动写语义）。修法方向：准入时把 assistant entry / live 的
id 也铸掉并**落库**（占位行或一次 `next_id` 保留提交），或者在 turn 的第一次提交里铸它们而不是
由调用方算。在那之前，**判据与基准别用 `entry_id + 2`**：`group_commit_bench.rs` 用负 id
（`mint_id` 只向前走，负 id 永远不会被铸到）绕开。

**#158 后记**：`turn.rs` 不再用那套算术——起轮改问 `resolve_live_document`（候选被占就铸新的），
答案 entry 由 final boundary mint。`submit_message` 仍回 `assistant_entry_id` / `live_id`（客户端兼容），
所以这条缺陷本身没修，只少了两个消费者。

**#159 后记**：已修（准入时整块取号并随那次提交落库，见本文件 2026-12-19 那条与
`docs/decisions.md` 同日条目）。`group_commit_bench.rs` 的负 id 夹具也改回了生产路径
（`live: submitted.live_id`）。

## 2026-12-18 · `#151`：任何提交被拒在任务里都显示「session is closed」

**症状**：生成的终态是 `{"status":"faulted","error":{"message":"session is closed"}}`，但会话
明明开着、跑得好好的；真正的原因是提交被存储拒了（例如 `ID 656 already belongs to task`）。

**根因**：`commit_from_host` / `host_commit` 把 `TaskHostError::Command(_)` 一律映射成
`CommitError::Closed`，把原消息丢了。

**解**：只有 `CommandError::Session(SessionError::Closed)` 是 `Closed`，其余按
`TaskError::Shape(原消息)` 带出来（`#151` 已改）。

## 2026-12-18 · `#151`：答案 entry id 预铸时别落在「下一次 mint 出来的号」上

**症状**：`ID <n> already belongs to task` / `IdAlreadyBelongs`，任务被 fault；n 正好是答案
entry 的 id。

**根因**：entry / task / submission 共用一条 id 序列（`Storage::next_id`），调用方预铸的答案
id 若等于 `next_id`（或只差几个），运行期建任务 / 摘要 entry 铸到的号就撞上它。同一个坑在
`#155` 记过一次（`entry_id + 2` 的算术保留）。

**解**：预铸 id 要么走 `mint_id()` 同一条线（生产路径），要么从 `Storage::next_id()` 留出足够
距离（判据里用 `+50`）或干脆用负 id（`mint_id` 只向前走）。别手写「刚好下一个」的数。

**症状**：SSE 压测里「慢消费者该被断开」永远绿，可实现明明还在 `Lagged(_) => continue`。
**根因**：帧太小，全进了内核发送缓冲 —— 客户端不读也压不满链路，`Lagged` 根本没发生。
**解**：慢消费者判据要喂够**字节 × 帧数**（8 KiB × 2000），并断言「最后收到的 seq < 总数」。

- 症状：调度器收尾内置任务时读 `record.state.checkpoint.phase` 判断「这一轮答过没有」，永远读到空。
  根因：`completing` / `terminal` 的写入会**摘掉 checkpoint**（§5.1 / §5.3），收尾发生在拿终态
  记录的时候，phase 已经不在记录里。解：判据只能来自 `pi.live.run`（`afterRun` / `yield`）与
  submissions 的 `done` —— 那才是「答案是否已经落库」的真相（#157）。

## 2026-12-19 · D3：`faulted: session is closed` 其实是「任何 TaskHost Command 失败」

**症状**：第二次 `run_generation` 的任务 `faulted`，`error.message` 只有一句 `session is closed`，
而 `Session::snapshot` 仍然正常返回（会话根本没关）。

**根因**：`host_commit` / `commit_from_host` 把 `TaskHostError::Command(_)` 一律收成
`CommitError::Closed`，Display 就是 `session is closed` —— 真实原因（例如测试里 `input.entry_id`
用了已被占用的 id → `id already belongs to entry`）被吞掉。另外 `input.entry_id` 是**调用方铸的
答案 entry id**，内核不另 mint，填了占用的 id 就会整批被拒。

**解**：排障时临时把那两个分支改成 `CommitError::Task(TaskError::Shape(format!("{error}")))` 看原文；
写测试时每次 run 用一个未被占用的 entry id，别复用 `seed` 的 entry id。

## 2026-12-19 · `#159`：`entry_id + 2 / +3 / +4` 的算术保留（已修：准入时整块取号）

**症状**：32 条并发受理之后有 96 处「保留位」被别的会话铸走 —— `pi.live` 的候选被占（只能
另建一个号）、`pi.system` / 答案 entry 的写被拒：`ID 37 already belongs to entry`。
**根因**：准入只铸 user entry + submission 两个号，`+2..+5` 是调用方的算术，库里没人认账。
**解**：`SubmitIds::reserve` 一次取 6 号、准入那次提交把水位推过整块（`Storage::reserve_ids`）；
端点 / 触发器改取 `system_entry_id` / `live_id`。判据 `tests/submit_reservation.rs`（32 并发）。

## 2026-12-21 · 单条 socketpair 上跑 `run_on` 的进程内判据：读端会抢自己的写

- 症状：`run_on` 的进程内管道判据里，测试读到的是**自己刚写的请求帧**（reply == request），
  或挂死等一帧永远不来的回包。
- 根因：`UnixStream::pair()` 两端各自双工；一条管道上「测试写 / 扩展读」与「扩展写 / 测试读」
  四个角色挤两个 fd —— 测试的同步 `read_frame` 和 `run_on` 的 reader 线程**抢同一批帧**，
  测试先抢到就是自己的写；两端都读同一端时另一端的回包永远读不到。
- 解：两条管道 —— `(host, ext_in)` 走测试→扩展，`(ext_out, ext_reply)` 走扩展→测试；
  `run_on(ext_in, ext_out, …)`，测试写 `host`、读 `ext_reply`。一模一样的坑也适用于
  任何「一问一答」的进程内替身。

## 2026-12-21 · `Storage` 的写方法要 `&mut self`，`Audit` 的 Option 面不能只用 `as_ref`
- 症状：`Audit::storage` 从 `&Storage` 改成 `Option` 后，probe 路径编译报
  「cannot borrow as mutable」，即使 `Audit` 的方法拿的是 `&mut self`。
- 根因：`mint_id` / `commit` 是 `&mut Storage`，`self.storage.as_ref()` 只给 `&Storage`。
- 解：写路径用 `as_mut()`（`probe_storage(&mut self)`）；只读的 `entries_of` / `document_view`
  继续 `as_ref()`，别把整个 `Audit` 的读面也改成 `&mut`。

- 症状：`ToolSlot.entry` 想「结果 entry 与槽收尾同一次提交」，但 `d4_between_two_tools_…` 变红。
- 根因：一轮所有结果攒到最后一次提交，第二个工具 running 时第一个还挂着 `running`，工具之间不是 base。
- 解：结果 entry 改成**每调用一次提交**（`phase_tools` 的 `commit_then`），槽 `done + entry` 与它同批；`controls` 进 checkpoint 供中途崩溃重算。

## 2026-12-22 · 同一批里对**同一个文档**写两次：第二次基于库里的旧值，把第一次的改动静默改回去

- 症状：`abort_conversation(background: true)` 撤排队输入时，被 abort 的会话里那条提交还是
  `queued`（另一个会话正常撤了）。测试 `fixspec_background_abort_withdraws_every_reached_conversation` 红。
- 根因：`withdraw_locked` 每次都从**库里**读 inbox 文档与 submission；目标会话清单里同一会话出现
  两次（`vec![conversation]` 加上 `scope_conversations` 的返回），两次写落在**同一批**里 —— 第二次
  是用旧值算的，写进去就把第一次的改动覆盖回去了。
- 解：把清单 `sort_unstable + dedup`（每个文档每批只写一次）。同一条也适用于任何「一批里对同一
  地址两次写」的地方：`Storage` 的批内读不看你刚加的 pending 写。

## 2026-12-22 · `signal.end()` 之后 runtime 操作报 `Ended`，不是 `AbortMarked`

- 症状：写 abort 判据时以为「abort 赢」会拿到 `CommitError::AbortMarked`，实际拿到 `Ended`。
- 根因：四步 abort 的第二步是 `signal + join`：`stop_invocation` 先 `signal.end()`（invocation
  结束），handler 下一次 runtime 操作就撞 `gate()` → `Ended`；`AbortMarked` 只在 mark 已落库、
  signal 还没到时出现。
- 解：判据里「决策被丢弃」接受三种：`AbortMarked` / `Retry` / `Ended`（都不写）；不要只认一种。

## 2026-12-22 · 同一次提交给一个 `pi.live` 两条 content 命令 → commit 拒绝

- 症状：`d4_between_two_tools` 报 "Document 100 has more than one content command"。
- 根因：spawn 提交里给两个槽各写一条 `taskId`（两次 `DocumentChange` 同文档）；工具终态提交里
  槽收尾与嵌套槽删除也是两条。
- 解：合批进一份 draft（`set_tool_slot_tasks` / `finish_tool_slot_with_nested`）。规矩：**一个
  文档一次提交至多一条 content 命令**，多个字段改同一文档就先合成一份 draft。

## 2026-12-22 · 工具轮任务化后「B running 时 A 还 pending」

- 症状：一轮两个工具调用，第二个进 running 时第一个槽仍 pending。
- 根因：一次 spawn 了全部调用的子任务，两个工具并行跑（旧就地路径是顺序的）。
- 解：顺序轮（spec §8.5）——一次提交建**下一个**调用的任务并等它；并行要等 `executionMode`
  声明面（别用「先并行再说」糊过去，d4 的顺序判据是票面行为）。

## 2026-12-22 · 合成 abort 消息缺字段，下一轮请求全军覆没

- 症状：`turn_real_provider::abort_settles` 稳定红 —— abort 赢了起跑后，driver 的每次请求都
  失败重试，provider 的 `stream_simple` 一次都没被调。
- 根因：`commands::terminal_body` 的兜底消息 `{role, content, stopReason:"aborted"}` 不是
  完整 `AssistantMessage`（缺 `api`/`usage`/`timestamp`）；它进了转录，而生产侧
  `stream_messages` 的消息解析一旦从「静默丢」改成「显式失败」，这条消息让所有后续请求
  都当传输错误重试。
- 解：兜底消息补全零值字段（`api:"pi-messages"`）；合成消息会进转录就必须是可解析形状。

## 2026-12-23 · `pi.system` 判据扫到别处的 kind 字面量

- 症状：`c5_only_one_pi_system_write_entry` 红 —— `tasks/generation.rs` 里多了一处
  `SYSTEM.kind()`（只是判 kind，不造记录），被「唯一写入口」的扫法当成第二个写者。
- 根因：判据按 `SYSTEM.kind()` / `"kind":"pi.system"` 扫全仓，分不清「造记录」与「认记录」。
- 解：认 kind 走 `session::system::is_system_entry()`（字面量只留在 system.rs），不在
  调用点再写一次 `SYSTEM.kind()`。

## 2026-12-23 · `/v1/sessions/:id/entries` 是 id 降序，`.rev().find()` 拿到最旧的

- 症状：`#160 D` 的 Server 判据第二次改 `instructions` 后读回的还是旧值。
- 根因：该端点按 id 降序返回；`items.iter().rev().find(kind=="pi.system")` 取的是**最旧**的
  那条，段补丁（`{instructions: null}`）也要按 id 最大那条重放才是生效值。
- 解：判据里一律 `max_by_key(id)` 后走 `system::replay_sections()`，不看数组天然序。

## 2026-12-24 · 续跑的答案 entry id 不能用调用方预铸的候选号

- 症状：`onYield` 续跑之后下一段 `prepare` 以 `nothing_to_answer` 失败；转录里答案 entry 的 id
  比续跑 `pi.user` entry 的**大**。
- 根因：上下文按 entry id 排序。续跑那条 `pi.user` 的 id 在提交锁里才铸，调用方预铸的候选号
  可能比它小也可能大（判据夹具里的 300 就比它大），顺序变成 user → 答案 → 最后一条是 assistant。
- 解：续跑的答案 id 一律由提交点 `mint_id()` 先铸（再在提交里铸 `pi.user`）；successor 的
  `input.entry_id` 用 `0` 哨兵，表示「自己答上时再铸」。

## 2026-12-24 · 连发两条消息时第二条永远留在 `pi.inbox` 里没人放

- 症状：`faux_scenarios` 的 `multi-message` 只出现一条 `message_end`，第二条 submission 停在
  `queued`；两条 POST 之间隔 0.5 秒就绿。
- 根因：final 边界「先读 `pi.inbox` + 活动范围，再提交」，准入是另一条提交，能在这两步之间插
  进来；边界照旧按「inbox 空」提交，排队项再也没人放。
- 解：边界改成决策区（读之前取 `WorldStamp`，`commit_if_unchanged` 不成立就重读重算）；
  `postTools` 边界同样是这个形状，接 wire steer（#159）时必须一起改。

## 2026-12-24 · 32 条并发首轮把彼此的边界重试预算烧光（全库印章的并发代价）

- 症状：`s159a_32_concurrent_first_turns_all_complete` 失败，`final boundary kept racing … 5
  times`；单会话场景全绿。
- 根因：final 边界的决策区用**全库** `WorldStamp`——任何会话的任何提交都作废所有在飞决策的
  印章。32 条轮次同时收尾时互相作废，5 次预算被无关提交耗光，轮次硬失败。
- 解：印章细化到会话级（`ConversationStamp`：每会话 seq + 全作废 epoch，摸不准的写退化为
  全作废）。判据见 `commit_with.rs` 的 `s160e_*` 三条。
## 2026-12-22 · `is_display_only` 把带 `edits` 的 write 判成「非 display-only」→ 空闲也会排队

- 症状：想把 `pi.context-edit` 那条写塞进 `SubmissionDraft::Write` + `admit`，结果空闲会话也会
  被排进 `pi.inbox`（`#164` 要的是立刻落库 + `done`）。
- 根因：`harness/inbox.rs::is_display_only` 要求 `model` / `head` / `edits` **全缺席**；带 `edits`
  的 write 落到「忙或 inbox 非空 → 排队」分支。这个宽度还管着 inbox 的全部排队判定。
- 解：context-edit 走 `set_pin` 形状的自有命令（一把锁里读全量 → 校验 → 一次提交），**不**改
  `is_display_only`；#167 的忙时 409 也放进同一临界区判。

## 2026-12-23 · 测试里给存储 entry 写 `head: "self"` 会被 `EntryRecord` 拒

- 症状：`StorageWrite::Entry(json!({"kind":"pi.reset","head":"self"}))` 报
  `stored entry record does not fit its type: invalid type: string "self", expected i64`。
- 根因：`head` 在 `EntryRecord` 里是 `Option<Id>`；`"self"` 只在 **draft**（`build_entry` /
  `admit`）里合法，落库前被换成 entry 自己的 id。
- 解：测试直接种存储 entry 时写数字（`head: <该 entry 自己的 id>`），判语义仍走 `active_messages`。

## 2026-12-23 · context-edit 的校验与提交必须同一把写锁

- 症状：照 `set_pin` 的「读完 `drop(guard)`、再 `commit_and_publish_with_new_guard`」写，
  窗口 / 工具组校验读到的状态与真正提交的状态之间能插进别的写者。
- 根因：`drop` 写锁 = 放弃临界区；`mint_id` 与提交也会被拆成两段。
- 解：读 → 校验 → `mint_id` → `commit_and_publish(session, &mut guard, writes)` 全程不放手
  （#165 判据「并发状态变化不能绕过校验」）。

## 2026-12-24 · entry 投影加字段：有效 edit 表必须由调用方算，别在 handler 里补

- 症状：`/v1/entries` 有 `contextExcluded`，SSE 首帧的 `snapshot.entries` 没有（或两边对同一条给出
  不同的 `contextExcludedBy`）。
- 根因：`entry_item` 只吃单行，而排除集要**整条会话**的 edit 表；谁忘了先算表、谁在路由层补字段，
  两条读法就漂成两种 JSON（分页版还多一个坑：只拿这一页的行折表）。
- 解：`entry_item(id, record, &excluded)` 三个参数一个都不能省 —— 直查版 `exclusions_query`
  （`json_extract(record,'$.edits')`）、导入版 `fold_edits`，同一条 latest-wins；#166 的判据钉着
  三条读面（整段 / 分页 / 导出）逐字段相等。

## 2026-12-24 · context-edit 走 `admit` 会「忙时排队」，与 409 契约相反

- 症状：端点声明「忙时 409、不排队」，忙时却安静地排进 `pi.inbox`，这一轮结束后才生效。
- 根因：`harness::inbox::is_display_only` 判的是「没有 `model` / `head` / `edits`」，
  而 context-edit 的 write 只要有 `edits` 就不算 display-only，`admit_locked` 于是走排队分支。
- 解：命令里在**同一把写锁内**显式判 `pi.live.run`（`conversation_is_busy`）→ `Conflict`；
  别把 `is_display_only` 改宽（inbox 的所有排队判定都挂在它上面）。

## 2026-12-24 · 幂等重放被「忙时 409」挡在门外

- 症状：客户端重发同一个 `requestId`，明明第一次成功了，却收到 409；重试永远 409。
- 根因：判忙写在幂等锚之前 —— 重放路径被当成新请求。
- 解：顺序钉死「会话存在 → 锚命中回执 → 判忙 → 校验」；`ctx167_a_replay_is_answered_even_while_the_session_is_busy`
  用负向哨兵守着（把判忙挪到锚之前，这条必红）。

## 2026-12-25 · 拿 faux 场景证明「模型取材变了」是空转

- 症状：`NOUS_PROVIDER=faux NOUS_FAUX_SCENARIO=…` 的判据全绿，但没人能说出 provider 到底
  收到了什么；把 `active_messages` 的 `omit => continue` 删掉，场景判据照样绿。
- 根因：faux provider 只有脚本队列，**不记录请求**；场景看的是 SSE / 快照，不是取材。
- 解：取材取证只走 `FakeBackend::requests()`（`crates/Pi/Durable/tests/context_edit_generation.rs`）；
  场景那层只声明它覆盖 SSE / 快照 / 能力门。

## 2026-12-25 · `scan_entries` 新的在前，别把下标当时间顺序

- 症状：想断言「exclude 在前、restore 在后」，按下标取到反的，判据红在 `action` 上。
- 根因：`Storage::scan_entries` 的默认顺序是新的在前（`/v1/entries` 同一口径）。
- 解：涉及「先后」时先按 `id` 升序排一次，再断言（而且顺序本来就该由 id 表达，不由数组位置）。

## 2026-12-26 · check-plugins.sh 在本机恒红一条（mismatched=1）

- 症状：本机跑 `scripts/check-plugins.sh` 永远 `checked=33 mismatched=1`，首行是
  「✗ cargo metadata 失败：本机不编译」。
- 根因：本机 `cargo` 是防呆 shim（AGENTS.md「本机只负责对话」），`cargo metadata` 必失败，
  被脚本计成一条 mismatch —— 红的是**环境**不是清单。
- 解：这个判据的合法跑法是编译机（`build.sh <key> bg ./scripts/check-plugins.sh`），
  那边 `checked=33 mismatched=0`、exit 0；`verify.sh` 同理。别在本机结论上做修复。

## 2026-12-26 · 编译机没有 .git，第 5 段判据变空集（假红 + 假绿）

- 症状：verify.sh 在编译机上判据 3/5/7/9/11/13 全红（`git grep` 命中 0），判据 4/8/10
  假绿（空集即过）。
- 根因：`build.sh` 的 rsync `--exclude '.git'`，远端不是 git 工作树；用普通 `grep` 的
  判据（1/2/6/12/6b）不受影响。
- 解：跑 verify 前先在远端建索引：`build.sh <key> run bash -c 'git init -q && git add -A
  && git -c user.name=k -c user.email=k@h commit -qm wip'`，再 `bg ./scripts/verify.sh`
  （后续 sync 不会删 `.git`）。没有 git 的环境跑第 5 段 = 空跑。
## 2026-12-05 · djs 0.3.1 的字符串 repeat 是惰性 rope，别拿它当内存负载

- 症状：`return "x".repeat(64*1024*1024)` 在 `memoryLimit 8MiB` 下**不撞闸**，反而把
  巨型值塞回 state 帧触发 `result_oversized`；真正占堆的是对象数组循环。
- 根因：djs 的字符串拼接/展开是 rope，长度不代表已分配字节；heap 上限管的是分配，
  不是长度。
- 解：内存负向用 `while(true) a.push({x:1})` 这类真分配；巨型返回值另设
  帧上限闸（`result_oversized`），别指望 memoryLimit 顺带拦它。
  （#161 阶段 1，`prototype/codemode/host/`）

## 2026-12-05 · djs 的 VM call id 连 sync host 调用一起计数

- 症状：两个 async 工具调用之间夹了一次 `text()`，第二个 call 的 id 是 3 不是 2；
  断言「连续 id」的判据红。
- 根因：djs 的 call id 是宿主调用序号（sync/async 都占号），不是「工具调用序号」。
- 解：判据只断言「跨 snapshot/load/replay 后 id 稳定」；嵌套身份映射用 open-call
  表，别假设 `n+1`。（#161 阶段 1）
- 症状：窗口 0 直接给 `pi.codemode.store` 写 `DocumentChange`，或等窗口提交后才建它。
- 根因：store 是 conversation scope，第一次 codemode run 之前根本不存在记录。
- 解：窗口 0 先读它；缺失就在**同一批** `commit_batch` 里 `DocumentCreate`（与
  run/journal/nested 同事务），之后只读 `values` 快照进 run 文档。#161 2a。

## 2026-12-05 · codemode 判据的宿主依赖安装被并行判据互相拆台

- 症状：`npm install` 报 `ENOTEMPTY ... @earendil-works/djs/dist`，随后宿主起进程即
  `ERR_MODULE_NOT_FOUND`；`c161_codemode_mainchain` 与 `c161_codemode_chaos` 并行跑时必现。
- 根因：rsync 不带 `node_modules`，两个判据二进制（以及 chaos 内的并行用例）同时进
  `ensure_host_deps` 互相删半成品；且「目录存在」不等于装完（`dist/index.js` 可能缺）。
- 解：用宿主目录里的 `.npm-install.lock` 目录锁串行化安装，完成标记改成
  `node_modules/@earendil-works/djs/dist/index.js`；装失败先删 `node_modules` 重来。
  （#161 阶段 2 §10.2，两份判据同一份 helper）
## 2026-12-05 · djs 的 settle 用对象值时，脚本只看到 "[object Object]"

- 症状：`settle(ok:false, value:{message:"tool boom"})`，脚本 `catch(e)` 的
  `e.message` 是 `[object Object]`（自有属性 `code`/`structuredOutput` 倒是过去了）。
- 根因：djs 对结算的错误值用 `String(value)` 当 message，只把**自有属性**拷到 Error 上。
- 解：settle 帧的 message 单独给字符串、附加属性走 `properties`，宿主拼成 host `Error`
  （`engine.mjs` 的 `rejectionError`）；判据 `tests/structured-output.mjs` 第 6 段。#161 3

## 2026-12-05 · 开 djs `jsonBoundary` 会让「巨型结果被帧上限拦」改道成 fuel

- 症状：`return "x".repeat(64MB)` 从 `result_oversized` 变成 `budget_fuel`（2M fuel 烧完）。
- 根因：`jsonBoundary` 在 VM 里先做 `JSON.parse(JSON.stringify(v))`，64MB 往返要几百万 fuel。
- 解：不开 `jsonBoundary`；JSON 往返契约在宿主跨界处兑现（sync 助手各自 stringify，
  工具参数/结果本来就是帧里的 JSON）。同一条判据在 `tests/security.mjs` 继续红不了。#161 3

## 2026-12-05 · 结果文件目录不存在时 `writeFile` 直接 ENOENT

- 症状：`outputDir` 指到一个还不存在的目录，图片/`output.txt` 全部写失败，结果里是
  「could not be saved: ENOENT」而不是文件。
- 根因：显式给的输出目录没人建（默认 tmpdir 是 `mkdtemp` 建的，所以只有这条路径漏）。
- 解：writer 写前 `mkdir(recursive)`；文件能力可关，关了就如实说「无法保存」。
  `output.mjs` / `tests/output.mjs`。#161 3

## 2026-12-05 · 快照拒载后的重放会把 run 的 buffered output 覆盖成空

- 症状：脚本在交付后 `text()` 了内容，快照被新 djs 拒载、走 `begin+deliveries` 重放，
  续跑后的窗口提交把 `pi.codemode.run.output` 写成 `[]`（模型的输出凭空消失）。
- 根因：重放期间 text/console 是无副作用桩（对），但驱动方没把已持久化的 output 回灌，
  宿主缓冲从空开始，下一次 `snapshotData.output` 就是空的。
- 解：重放 `begin` 帧带 `output`（与 `loadSnapshot` 同字段），宿主回灌、桩只防重复记；
  判据 `tests/reject-replay.mjs` 断言 `done.output == snap.output`。#161 3

## 2026-12-05 · `timeout_ms` 被固定 30s 的 `budgets.deadlineMs` 削成 30s

- 症状：脚本写 `// @options: {"timeout_ms": 120000}`，run 文档的 `deadline` 仍是 `startedAt + 30000`。
- 根因：宿主 `deadline = startedAt + min(timeout_ms, budgets.deadlineMs)`（协议 §4），而驱动方把
  30s 兜底当 `budgets.deadlineMs` 固定发下去 —— 上限把声明的 timeout 削掉了。
- 解：驱动方先读首行 `timeout_ms` 再决定 `budgets.deadlineMs = max(30s, timeout_ms)`；持久值仍以
  宿主帧报回的 `deadline` 为准。判据 `c161_p4a_real_host_reports_timeout_ms_in_the_run_deadline`。#161 4
## 2026-12-05 · 行数上限很小时截断算出负的行预算

- 症状：`outputLimits.maxLines` 很小（如 10）时 `(maxLines - 100) / 2` 是负数，`slice(0, -34)`
  从尾部切，截断后的首段诡异甚至为空。
- 根因：行预算拿固定 margin 100 拍脑袋，没跟真实上限绑定。
- 解：首/尾行数直接由 `maxLines` 分半（各至少 1 行），`lines > maxLines` 才按行截断；
  判据 `tests/truncation.mjs` 的 `line-boundary`（10 行不截、11 行截）。#161 4
## 2026-12-05 · snapshot fixture 不钉虚拟时钟就「重造不可复现」

- 症状：用同一版 djs 跑 `fixtures/make.mjs` 两次，payload 与 sha256 都不一样（差在快照里嵌
  的 `clock` 值），签进仓的 fixture 看起来像「手改过的」。
- 根因：`settle` 帧不带 `now` 时宿主用墙钟当虚拟时钟，djs 把它写进快照。
- 解：造 fixture 时 `settle` 带 `now: startedAt`（确定性起点）；判据只读 fixture 自洽的
  sha/bytes，不重算。#161 4

## 2026-12-05 · run/journal 终态退役后 `task_doc(Current)` 找不到

- 症状：判据在 `to_terminal` 之后再读 `pi.codemode.run` 的 `openCalls`，得到「文档不在库」。
- 根因：任务终态按 task-scope 规则退役，`find_document(Current)` 只找在世的；这不是丢数据。
- 解：终态后的断言改读结果 entry / 文档记录的 `retiredAt` / NestedCallDoc；要看窗口内容就在
  终态前读。#161 4

## 2026-12-06 · `v2026.11.14` 这种杂 tag 会把「上一版」算成 2026.11.15

- 症状：`scripts/tag-release.sh` 推出的下一个版本号是 `2026.11.15`，而 workspace 是 `0.1.51`。
- 根因：仓里有 `v2026.11.14`（基线归档 tag），`git tag -l 'v*' --sort=-v:refname` 按版本排序时
  把它排在 `v0.1.51` 前面 —— 它看着像「更大的版本号」。
- 解：按 **tag 的提交日期**倒序找，且只认 `^v[0-9]+\.[0-9]+\.[0-9]+$` + 是 HEAD 祖先的第一个；
  别用 `--sort=-v:refname` 当「上一版」的来源。

## 2026-12-06 · 版本 bump 只改 `Cargo.toml` 会让 `verify.sh` 的 0e 判据红

- 症状：`python3 scripts/plugin-versions.py --json-check` 报
  `release: 文件 '0.1.50' ≠ 盘上 '0.1.51'`，`mismatched=1`，verify 的 0e 步红。
- 根因：`plugin-versions.json` 的 `release` 是生成物（`plugin-versions.py` 从 `Cargo.toml` 读），
  只改 `Cargo.toml` 不会带着它一起走；v0.1.51 的发版提交只改了 `Cargo.toml`。
- 解：版本 bump 时同一提交里补 `python3 scripts/plugin-versions.py --write-json` 并提交
  `plugin-versions.json`；`scripts/tag-release.sh` 会在打 tag 前把这条差异喊出来。

## 2026-12-05 · 发版只改 `Cargo.toml`，两份 wire 快照和上游清单留在旧号

- 症状：`v0.1.51` 的 `verify` 在 `capabilities_declares_modules_and_reasons` /
  `device_response_pins_client_shape` 红，diff 只有 `server.version` / `node` 两处
  `0.1.50` → `0.1.51`；`scripts/verify.sh` 的 0e 段（`--json-check`）也会报
  `release: 文件 '0.1.50' ≠ 盘上 '0.1.51'`。
- 根因：`release:` 提交只动了 `[workspace.package] version`。这三处是**同一次涨版的副本**：
  两份快照钉 `env!("CARGO_PKG_VERSION")`，`plugin-versions.json` 的 `release` 也是它。
- 解：涨版时一起改（快照从失败输出的 `actual` 取，别手敲；`plugin-versions.json` 跑
  `scripts/plugin-versions.py --write-json`），再复跑全 workspace + `verify.sh` 确认绿。

## 2026-12-06 · 沙盒路径用 `with_file_name`：所有判据开同一个 `/tmp/audit.db`

- 症状：`cargo test --workspace` 里 `library-extend --test hook_frames` 偶发
  `open audit db: Spawn("open db: storage sqlite: ... database is locked")`，单跑常绿。
- 根因：`root` 是 `/tmp/nous-hook-<tag>-<pid>-<n>.sqlite`（当成目录用），而
  `root.with_file_name("audit.db")` 把**文件名整个换掉、目录留在 `/tmp`** ——
  10 条判据共用 `/tmp/audit.db`，并行就抢同一把 sqlite 锁。
- 解：沙盒根去掉 `.sqlite` 后缀，库用 `root.join(...)` 落进本沙盒；判据里
  `with_file_name` 只对「同目录换文件名」成立，对「目录 + 文件名」混用的路径是陷阱。

## 2026-12-06 · 降权判据无条件 `setpriv`：CI 的 `runner` 本来就非 root

- 症状：`fs_dirs::unreadable_directory_is_forbidden_not_a_server_error` 在 GitHub Actions 上
  `rc=Some(127) stderr=setpriv: setresuid failed: Operation not permitted`，本地 root 跑却绿。
- 根因：判据无条件 `setpriv --reuid=65534`，而 runner 没有 CAP_SETUID；降权失败 = 探针没跑。
- 解：`geteuid() == 0` 才 setpriv，本来非 root 就直接跑 —— 两种身份验的都是「000 目录 → 403」。

## 2026-12-06 · 帧子进程 `env_clear()`：裸 `node` 起不来，判据红成「文档不在库」

- 症状：所有 codemode 判据红在 `run 文档不在库（task 901）` / `index out of bounds` /
  `Terminal vs Waiting`，换台机器换个红法（编译机 `/usr/local/bin/node`、CI `/usr/bin/node`）。
- 根因：`FrameProc::spawn_frame_process` 为隔离 `env_clear()`，`NodeHostSpawner` 传的是裸名字
  `"node"`，execvp 在空环境里没有 PATH 可查 → 宿主进程压根没起来。
- 解：`resolved_program()` 在**父进程**里按 PATH 解析成绝对路径再传给 `Command`；
  带分隔符的值原样用，找不到就保留原值让 spawn 报 ENOENT。

## 2026-12-06 · CI 一轮 16 分钟：没缓存 + boundary 跑两遍

- 症状：`verify` 一轮 ~16 分钟，改一行再推就再等一轮，迭代一次等于一次冷编译。
- 根因：`verify.yml` 没有 `Swatinem/rust-cache`（522s 的 `cargo test` 里 400+ 秒是冷编译 33 个
  crate）；`摘要` step 把 `boundary` 整份重跑一遍只为 `tail -3`（141s ×2）；同分支连推还会
  两轮并行烧同一份缓存。
- 解：加 rust-cache（`workspaces: repo`）+ `concurrency.cancel-in-progress`（按 `github.ref` 分组）
  + `boundary` 只跑一次、摘要写 `$GITHUB_STEP_SUMMARY`。中间迭代别靠 CI：
  `cargo test -p <crate> --test <目标>` 十几秒。
- **实测复盘（同日，run 47613648109）**：缓存 `full match: true` 真命中（375MB），但只省 68 秒
  （编译段 254s → 186s）。rust-cache 会设 `CARGO_INCREMENTAL=0`，缓存 `.rlib` 不缓存增量产物；
  链接 ~50 个 test binary 与 249s 的测试段完全不受益。**总账 17m40s → 13m21s 的 4m19s 里，
  2m30s 来自 boundary 去重，缓存只占 68s。** 别把「加缓存」当成万能提速。

## 2026-12-06 · tag 触发的 package：`fetch-tags: true` 与「已在 tag 上」冲突

- 症状：`v0.1.52` 的 `package` 在 checkout 就红：
  `fatal: Cannot fetch both <sha> and refs/tags/v0.1.52 to refs/tags/v0.1.52`；`main` 上的
  同名 workflow 却是绿的。
- 根因：tag 事件上 checkout 本来就在 `refs/tags/<tag>`，`fetch-tags: true` 又让它按 sha 和
  tag ref 各 fetch 一次同名 tag —— `tag-release.sh` 那次改动顺手加上的（`main` 事件需要它）。
- 解：`fetch-tags: ${{ !startsWith(github.ref, 'refs/tags/') }}`。tag 事件上不必拉 ——
  「发正式 Release」那步自己还有 `git fetch --force --tags origin` 兜底。

## 2026-12-15 · 附录 A 的场景判据全部静默 SKIP

**症状**：`./scripts/judge.sh EX-13` 永远打印 `SKIP: 判据执行器没编出来` 并 exit 0；换台干净机器也一样。

**根因**：脚本的预编译命令里写了 `-p nous-app`，而 `nous-app` 是 `nous-server` 里的 **bin 目标**，
不是包名 —— `cargo build` 以 101 退出，整条预编译失败（错误又被重定向进 `/dev/null`）。

**解**：从列表里去掉 `-p nous-app`（`nous-server` 已经带它）；要单独构建 bin 用 `--bin nous-app`。

## 2026-12-06 · capabilities 的 configured 写成 `kind == "faux"`

- 症状：真 provider 明明能答，`GET /v1/capabilities` 自报 `configured:false` +「发消息会 503」，
  Desk 每次发送都弹警告；同一时刻 `/v1/device` 的 `catalog` 还报 `state:"missing"`。
- 根因：`configured` 被硬编码成「是不是 faux」，真装配永远 false；`/v1/device` 读的是静态编目而不是
  当前编目，元素组明明绑好了模型却报 missing。
- 解：组装根按「有绑定供应商 + 编目非空」给出 `provider_configured`；`/v1/device` 与
  `/v1/models` 共用 `current_catalog`。判据：`providers_elements.rs::capabilities_and_device_report_a_bound_real_provider`。

## 2026-12-15 · 客户端整轮都看不到「停止范围」：快照只在订阅和 run 离场时发

- 症状：Desk 里正在跑的一轮，范围摘要永远「没有可停对象」、运行台账的入口不出现、
  排队输入（`onAbort: keep / withdraw`）看不见；按停止后「收尾中」一帧都看不到，
  直接跳到「已停止」（而那一刻引擎其实还没跑完）。
- 根因：`snapshot` 只在**订阅那一刻**和 **run 离场**（#170）发；`tasks[]` / `pi.inbox` /
  轮内的 `live.run` 都没有专属事件族 —— 客户端订阅时 `run` 还是空，整轮拿不到范围。
- 解：观察者按「基线变了但没有帧」补推快照：`run_left` / `run_written` / 每次任务提交 /
  `pi.inbox` 文档变化（`publish_baseline_snapshots`），同一次提交同会话只补一帧。
  判据 `nous-sessions/tests/run_exit_snapshot.rs` 四种触发 + 流式增量负向。

## 2026-12-08 · 删除名单搬到 `NOUS_DATA` 后，「装回来」装了个寂寞

- 症状：`POST /v1/extensions/install` 回 `state:"running"`，`GET /v1/extensions` 里那条还是
  `absent`；垃圾站明明清空了、目录也回到源码根。
- 根因：读取取的是两处并集（`<Extension>/deleted-extensions.json` 升级兜底 + 数据根那份），
  而写入只写了数据根 —— 旧文件里的名字永远压着刚装回的那条。
- 解：`AdminStore::write_deleted` 写新位置的同时，旧文件**已存在**就同步改写同一份内容；
  名单新旧两处的语义只有 `admin.rs` 一处（`deleted_file` / `deleted_names`）。
  判据：`extension_admin_endpoints.rs::install_falls_back_to_head_when_trash_is_empty`（种了旧文件再装回）。

## 2026-12-10 · 私有仓库的 push 是**结构性**必败，而且失败得一声不响

- 症状：`POST /v1/skills/publish` 稳定 25 秒后回 `pushed:false`，日志里**一个字的原因都没有**；
  同一台机器上手工带 askpass 跑 `git push` 只要 2 秒；`git ls-remote` 挂 90 秒不出声。
- 根因：`git.rs` 给每个 git 子进程都上锁（`GIT_TERMINAL_PROMPT=0`、`GIT_CONFIG_GLOBAL=/dev/null`、
  `stdin(null)`）**且没有任何 askpass / credential helper** —— 私有 `https` 远端只能停在
  `could not read Username` 上，直到 25 秒的 `GIT_TIMEOUT` 被 kill。而出口是 `pushed:false`，
  于是「推成功了没变」和「根本推不了」在调用方看起来一模一样（`has_push_target()` 只查 remote 在不在）。
- 解：`git_auth` 按 **host** 命中元素库的 `kind:credential` 包，值走临时 askpass 注入
  （值不进 argv、临时目录用完即删），`push` / `fetch` / `ls-remote` 全带；兜底上限提到 120 秒，
  真正的失败判据交给 `http.lowSpeedLimit=1000` / `http.lowSpeedTime=60`（git 自己带原因退出），
  stderr 打码后进日志。
  判据：`git_auth::tests::私有仓库按_host_找到凭证包并生成_askpass`、
  `域比较忽略_scheme_与默认端口`、`报错里的_凭据要打码`。

## 2026-12-10 · 「空闲连接被对端关了」是错判 —— 超时倒挂才是真的

- 症状：Desk 点发布一分多钟没反应，客户端报 `网络：error sending request for url (…/publish)`，
  看着像连接坏了；内核那头其实还活着。
- 根因：客户端 10 秒总超时 < 内核 `git push` 的 25 秒兜底。**谁先不等了，报错就写成谁的视角** ——
  `error sending request` 是 reqwest 在说「我主动断了」，不是链路报错。同期在一条 TCP 上隔
  5–300 秒复用发请求全部成功，证明内核不收空闲连接。
- 解：会碰 git 的端点用独立的长超时（Desk `GIT_CALL_TIMEOUT = 150s` > 内核 120 秒兜底），
  两者要一起看；诊断先量「谁先断」，别从错误文案推断链路。

## 2026-12-10 · 「类别就是目录」改了一半：列表侧还在按条目反推

- 症状：`POST /v1/repos/skills/categories {op:"add"}` 回 200、目录真建出来了，界面上却还是
  什么都没有；同时老的 `写作` / `写作/长文` 在树的清单里阴魂不散（点开必空）。
- 根因：类别清单有**两条路**——`category_op` 的回包走 `category_dirs(root)`（已改成扫目录），
  但列表侧 `GET /v1/skills` 的 `categories` 走 `Skill::scan → collect_categories`，
  它读根目录那份**化石** `categories.json`（老模型的词表，对象形状，新的解析根本不认）
  再并上条目自己挂的类别 → 空目录看不见、化石里的名字复活。
- 解：`Skill::scan` 与 `Prompts::catalog_value` 都用 `nous_repo::category_dirs(root)`，
  与 `category_op` 同一份判据；`collect_categories` 删掉，化石文件读都不读（内容仓里那份
  用一次 `POST /v1/repos/skills/commit` 删掉）。
  判据：`scan.rs::categories_deduplicate_across_skills`、
  `scan.rs::legacy_categories_file_is_ignored_and_never_written`、
  `skills_endpoints.rs::endpoint_deduplicates_categories_and_leaves_tracked_null`。
