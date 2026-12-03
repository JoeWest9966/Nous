# 提交代价实测（`#14` 的前置门：immediate 顶不顶得掉 deferred）

上游流式 partial 是**延迟落库**的（`packages/durable/src/harness/live.ts:236`
`PROGRESS_COMMIT = { persistence: { kind: "deferred" } }`），而本库 `#13` 的 `Session::commit`
明确拒绝 deferred（`SessionError::DeferredUnsupported`）。所以 `#14` 必须先回答：不补 deferred，
1,000 次 immediate 提交要多久。

结论（用户 2026-11-17 拍板）：**deferred 永久砍掉，不留「以后再说」**。判据是下面那张表里
**真实节流下**的数字（160 次 = 110 ms），不是 1,000 次的极限值。

**预算是 3,000 ms，不是 2,000 ms**：2,000 是按「最坏值 = 红线」写的 —— 实测最坏一次 1,989 ms，
离红线 11 ms；五次运行的散布 1,805-1,989 ms。那是假红制造机，不是判据。改成留 50% 余量后，
这个数才是在说「数量级对不对」。

## 环境（数字只在同一环境内可比）

| 项 | 值 |
|---|---|
| CPU | AMD Ryzen 5 5500U with Radeon Graphics（12 线程） |
| 内存 | 15 GiB |
| 文件系统 | ext4，`/dev/nvme0n1p2`，`/var/tmp`（**不是 tmpfs**，见下面那条坑） |
| 内核/发行 | Linux 6.x（asus 本机） |
| rustc | 1.99.1 (58cf8f9c3 2026-10-13) |
| profile | `--release` |
| runtime | `#[tokio::test(flavor = "current_thread")]`，单进程 |
| 每批 | 1 条 delta（`a` 追加 32 字节到 `pi.live` 的 `generation.message.content[0].text`） |
| 预热 | 无（首次打开含迁移） |

## 跑法

```bash
cargo test --release -p nous-durable --test commit_throughput -- --ignored --nocapture
NOUS_BENCH_DIR=/some/ext4/dir cargo test ...        # 改落点
```

`crates/nous-durable/tests/commit_throughput.rs` 里四条（跑基准加 `--test-threads=1`：同一个进程里并行跑会互相踩盘）：

| 测试 | 量什么 |
|---|---|
| `the_writer_connection_runs_in_wal_with_normal_synchronous`（**不是** ignored） | 前提条件：WAL + `synchronous=NORMAL` |
| `one_thousand_immediate_partial_commits_stay_within_the_budget` | 1,000 次提交、**一条不断长的 delta 链** |
| `one_thousand_commits_with_a_checkpoint_every_hundred` | 同样 1,000 次，但每 100 次打一次 base |
| `a_single_partial_commit_does_not_get_slower_as_the_chain_grows`（`#25` 加） | 链长 200 / 400 / 800 时**单次提交**的耗时，证明它不随链长涨 |

## 数字

每次运行都是独立新库（`temp_db` 会删旧文件）。

| 场景 | 落点 / FS | `synchronous` | 1,000 次提交 | 每次 |
|---|---|---|---|---|
| 一条不断长的链 | /tmp（**tmpfs**） | FULL（默认） | 1,813 ms | 1.8 ms |
| 同上 | tmpfs | NORMAL | 1,770 ms | 1.8 ms |
| 同上 | tmpfs | OFF | 1,726 ms | 1.7 ms |
| 同上 | **ext4（NVMe）** | FULL | 11,854 / 10,701 / 11,226 ms | 11 ms |
| 同上 | ext4 | **NORMAL** | **散布 1,805-1,989 ms**（五次：1,805 / 1,868 / 1,886 / 1,916 / 1,989） | 1.8-2.0 ms |
| 每 100 次打一次 base | ext4 | FULL | 11,888 / 10,747 ms | 11 ms |
| 同上 | ext4 | **NORMAL** | **散布 448-517 ms**（用户复跑 460 ms） | 0.5 ms |
| **160 次**（真实节流：100 ms 一次 = 16 秒流式输出） | ext4 | NORMAL | **110 ms** | 0.7 ms |

链长扫描（tmpfs，FULL；同一进程内改 `COMMITS`）：200 → 89 ms、400 → 329 ms、800 → 1,089 ms。
**总耗时近似平方**，不是线性。

## 结论一：fsync 是真原因，`synchronous=NORMAL` 就是那个「先改同步级别」

- tmpfs 上 FULL / NORMAL / OFF 三者无差别（1,726-1,813 ms）—— 因为 tmpfs 的 `fsync` 是空操作。
  在 tmpfs 上测这件事会得出「fsync 不是瓶颈」的错误结论。
- ext4 上 FULL 11,200 ms、NORMAL 1,890 ms：**82% 的时间在等 fsync**，每次提交 ~11 ms。
- 于是按 `#14` 定的门：`synchronous=NORMAL` 落进 `SqliteStore::open_writer`
  （`crates/nous-durable/src/storage/mod.rs`），代价写清楚 —— **掉电会丢最近若干个提交，库不会坏**
  （WAL 下的 NORMAL 只保证 checkpoint 落盘，SQLite 文档明确这条取舍）。判据
  `the_writer_connection_runs_in_wal_with_normal_synchronous` 钉住这两条 pragma。

## 结论二：deferred **砍掉**，不留「以后再说」

真实节流是 **100 ms** 一次（`settings.progress.partialIntervalMs` 的默认值），不是 16 ms ——
16 ms 是 `wire.md` 里 **SSE 合帧**的节拍（`#22`，客户端那一侧），两件事别混。
按 100 ms 算，16 秒流式输出 = 160 次提交 = **110 ms**（ext4 + NORMAL）。

deferred 能省的只是「把这 110 ms 摊薄」，代价是补 `session/transaction.rs` 的 `plans`/`holds`、
连带改 `#13` 的关闭语义（关会话时 hold 里的东西要落）。**不值。**
决策记录见 `docs/decisions.md` 的「deferred 持久化：不做」。

## 结论三：剩下的 1.9 s 是另一件事，别混进 deferred 的理由里

「1,000 次 ≤ 3s」在 ext4 + NORMAL 下是 **1,805-1,989 ms** —— 过，但**这是极限值，不是我们的节流**。
原因不是 fsync，是**每个 delta 提交都要 `materialize(Current)` 重放整条修订链**
（`crates/nous-durable/src/storage/commit.rs:526` `stored_batch` → `:585` `materialize`），
这是 `#13` 定下的语义（「delta 的 publication `value` 必须等于直接读回该文档当前值」）。

证据：同样 1,000 次提交，链被 base 切断后是 **448 ms**，不切断是 **1,805 ms**；链长 200 → 800
时每次提交从 0.45 ms 涨到 1.36 ms。O(n²)。

- 按真实节流（160 次/16 秒）这件事**不影响 `#14`**：110 ms。
- 长回答（60 秒 = 600 次提交）会把这条曲线走上去；`#22` 一旦按 16 ms 提交就会撞上。
- **处理方式：`#25`**（把 materialize 的结果在 `Storage` 里按文档缓存，base/版本变化时失效），
  排期在 `#14`/`#22` 之后。**先写「外部连接改了同一份文档，缓存必须失效」那条测试、先红，再优化** ——
  加缓存就必然有失效问题，先优化后补测试等于给自己装一个「读到旧值」的静默 bug。

## 为什么这条基准是 `#[ignore]` 而不是判据

墙上时间在共享机器上有噪声：同一个二进制两次跑能差 10%（上面 1,805 vs 1,989 就是同一天量的）。
钉进 `verify.sh` 的后果只有两种：要么把预算放到大到没有意义，要么必然假红。

所以分工是：**测试产出数字，人来判，判据留在这份文件里**（带环境、带散布）。真正进
`verify.sh` 的是**前提条件**——`journal_mode=WAL` + `synchronous=NORMAL`（这两条是机器判的，
设错了整个基准量的是另一个系统）。

## 陷阱（写下来是因为已经踩过一次）

1. **`std::env::temp_dir()` 常常是 tmpfs。** 第一版基准落在 `/tmp`，那里 `fsync` 是空操作 ——
   FULL / NORMAL / OFF 三者差在噪声内（1,813 / 1,770 / 1,726 ms），于是得出「fsync 不是瓶颈」
   的错误结论。基准库默认改到 `/var/tmp`（ext4），可用 `NOUS_BENCH_DIR` 覆盖，**测试会打印落点**。
   这条已升级成人工哨兵 `S3`（`docs/pitfalls-from-pi.md`）：**基准必须打印落点**。
2. **两种节流别混**：存储 100 ms（本文件）/ SSE 合帧 16 ms（`wire.md`、`#22`）。
3. **WAL 的自动 checkpoint 会落进测量窗口。** `wal_autocheckpoint` 是 1,000 页，触发的那一次
   提交 20-30 ms（跟链长无关）。用均值量「单次提交」会被它拖走一倍（链长 200 的第一个窗口
   0.72-1.14 ms，第二个窗口逐个 0.14-0.20 ms），所以链长扫描报**中位数**。
4. **`CommitResult.stored` 数的是文档修订条数**，不是「写了几条」—— 一批里带会话行时它仍然是 1。

## 2026-11-17 `#25`：`materialize(Current)` 的结果在 `Storage` 里缓存之后

改的是什么：delta 提交的 publication `value` 以前每次都要 `materialize(Current)` 重放整条修订链，
现在是「缓存的上一个值 + 本批 ops」。缓存按文档 id 存，**有效性判据只有一条**：库里这份文档
`MAX(seq)` 等于缓存记下的 `seq`（revision 只插不改 ⇒「最新那条还是我算值的那一条」⇒ 中间没人
写过）。退役不写 revision，所以另外每次也读 `retired_at`。判据在
`crates/nous-durable/tests/materialize_cache.rs`（四条，**先写、先绿，再动实现**）。

环境同上（AMD Ryzen 5 5500U / 15 GiB / ext4 `/var/tmp` / NVMe / rustc 1.99.1 / `--release` /
`current_thread` / `synchronous=NORMAL`）。**跑法加了 `--test-threads=1`**：三个基准同进程并行会
互相踩盘，数字直接不可比。

| 场景 | `#25` 之前 | `#25` 之后（三次，同一台机器） |
|---|---|---|
| 一条不断长的链，1,000 次提交 | 1,805-1,989 ms | **292 / 295 / 328 ms**（另有两次被别的编译挤到 424 / 499） |
| 每 100 次打一次 base，1,000 次提交 | 448-517 ms | **275 / 292 / 299 ms**（不退步） |
| 链长 200，单次提交 | 0.45 ms | **0.178 / 0.185 / 0.264 ms**（中位数） |
| 链长 400，单次提交 | 0.82 ms | **0.179 / 0.218 / 0.242 ms** |
| 链长 800，单次提交 | 1.36 ms | **0.207 / 0.233 / 0.268 ms** |

`#25` 的门是「1,000 次 ≤ 500 ms」：**过**（满负荷时 292-499，安静时 271-306）。链长扫描是平的
（0.18-0.27 ms 与链长无关），不是「常数项变小了、斜率还在」—— 这是那张票要求分开报的原因。

### 两条新的量法纪律（都是这次踩出来的）

> 2026-12-17 又添了第三条（`#155`）。标题不改：台账是追加式，前两条是 `#25` 那次量的。

1. **链长扫描必须取中位数，不能取均值。** WAL 的 `wal_autocheckpoint`（1,000 页）会恰好落进某个
   窗口里，那一次 20-30 ms；链长 200 的第一个窗口均值因此是 0.72-1.14 ms，而同一链长的第二个
   窗口逐个都是 0.14-0.20 ms。把 checkpoint 算进「单次提交成本」等于在量 SQLite 的维护动作。
2. **机器上的别的活会污染基准。** 同一天 load average 从 6 涨到 15（另外两条线在编 Rust），
   同一个二进制同一份数据在 271 ms 和 604 ms 之间跳。所以：贴**散布**，贴**跑法**（`--test-threads=1`），
   并且**别用单次数字做结论**。
3. **同一进程里连跑几档会把上一档的尾巴带进下一档**（`#155` 观察到的，根因未完全定）：把四档放在
   一个进程里跑，1 ms 那档的单次提交中位数是 3.9 ms、吞吐 32-41 runs/s；同一档单独跑是 1.16 ms / 77。
   候选原因有两个，两个都指向同一个处置：上一档留下的脏页回写、以及**共用机器上别的活**，都会落进
   下一档**第一个探针窗口**里（探针只有 40 次提交 ≈ 50 ms，一次插队就能占掉中位数的一半）。
   处置：**一档一个进程**，每档开量前先落定两秒（`measure` 开头那段 `sleep`），并且吞吐与中位数
   **一起看** —— 被插队的是探针窗口，不是往返本身。

## 2026-12-17 `#155` D6：group commit 的前置基线（32 并发会话 × 注入往返）

上游 `packages/durable/docs/group-commit.md`（design revision 2）的前提是**远地存储**：一条会话只有
一条变更线，每次提交都串行一次存储往返；32 并发会话、每次调用注入 4 ms 往返时只有 **26.8 runs/s**，
合批之后约 **250 runs/s**。本票的第一步是量**我们**的同一条线，再决定搬不搬。

结论（决定与反悔点见 `docs/decisions.md` 2026-12-17）：**暂缓**。我们的往返是本地一次函数调用
（`0.082 ms`），线上真实节拍下写线只占 **1.1-1.5%**；上游那 4 ms 的前提（远地存储）在本库是
明确的「不采纳后端」（`docs/spec-from-pi-durable.md` §3），没有对应物可优化。

### 测法与跑法

`crates/Nous/Sessions/tests/group_commit_bench.rs`（四条 `#[ignore]`，数字进这张表，判据不在这里）。
一个 run 的形状走**生产路径**：`submit_message` → `HarnessTurnDriver::run`（faux 模型流 + 一次工具
调用），32 条会话共享**同一条 `Session`**（= 线上那唯一一条写线，`DurableCommands::open` 也是
一条 Session 一份库）。往返延迟由 `Storage::set_commit_latency`（本票新增，默认 `None`）注入 ——
**在事务之前、在写线之内阻塞**，与真实后端同形；`0 ms` 不注入，就是本地 SQLite 的真实形状。

```bash
# 一档一个进程（理由见上面「量法纪律」第 3 条；--test-threads=1 是给同一进程里多档用的保险）
for f in zero_latency one_millisecond four_milliseconds production_pace; do
  cargo test --release -p nous-sessions --test group_commit_bench -- \
    --ignored --nocapture --test-threads=1 "$f"
done
NOUS_BENCH_DIR=/some/ext4/dir cargo test ...        # 改基准库落点（默认 /var/tmp，测试会打印落点）
```

每次都是新库；`run` 是「一次 `submit` + 一轮带一个工具的回答」。每条会话的 provider 是**各自**一份
（faux 的脚本是一个队列，共享一份会让「工具调用 → 文本」两步按到达顺序乱配）。

### 环境（数字只在同一环境内可比）

| 项 | 值 |
|---|---|
| CPU | AMD EPYC 9K65，32 vCPU（编译机，容器） |
| 落点 | `/var/tmp`，**overlayfs**（不是 tmpfs；容器里没有独立的盘挂载） |
| rustc | 1.100.1 |
| profile | `--release` |
| runtime | `#[tokio::test(flavor = "multi_thread", worker_threads = 8)]`，单进程 |
| sqlite | WAL + `synchronous=NORMAL`（前提条件由 `commit_throughput.rs` 那条非 ignored 的钉着） |
| 并发 | 32 条会话 × 6 个 run（生产节拍那档 × 3 个 run） |

### 数字（每档三次独立进程；`生产节拍` = 每个 run 之前等 2 秒模拟真模型）

| 场景 | runs/s | 单次提交中位数 | 提交/run | run p50 | 写线占用 |
|---|---|---|---|---|---|
| 往返 **0 ms**（本地 SQLite，满负荷） | **330 / 369 / 372** | **0.082 / 0.083 / 0.083 ms** | 9.0 | 72-86 ms | 25-27% |
| 往返 **1 ms** | **76 / 76 / 77** | 1.156 / 1.165 ms ※ | 9.0 | 356-382 ms | 79-80% |
| 往返 **4 ms** | **23.2 / 23.4 / 24.5** | 4.168 / 4.187 / 4.202 ms | 9.2-9.5 | 1,247-1,454 ms | 92-93% |
| 往返 0 ms + **模型 2 s**（生产节拍） | **15.5 / 15.6 / 15.6** | 0.082-0.104 ms | 9.0 | 50-60 ms | **1.1-1.5%** |

**噪声（必须一起看，否则这些数字会被当成硬指标）**：这台编译机是**几个子代理共用的**（同一个容器里
`/workspace/b/{align,b4,c4,d2,d3,d6}` 同时在编 / 在跑）。安静窗口里三次复现很紧（上表）；忙窗口里
同一份二进制同一档可以看到 0 ms → 118-287 runs/s、1 ms → 34-50 runs/s 且单次提交中位数被抬到
2.5-3.0 ms、4 ms → 20.2 runs/s / 中位数 4.994 ms（定时器唤醒被占着的 CPU 拖后）。所以：

- **单次提交中位数**是最稳的可比项（0.082-0.098 ms，所有窗口一致）；
- **0 ms 那档的吞吐**最不禁噪声（它被写线**之外**的 CPU 卡着，见下）；
- **生产节拍那档的写线占用**（1.1-1.5%）在忙窗口里也不动 —— 它只跟到站率和单次提交成本有关。

※ 1 ms 那档有一次（复现三次里的一次）探针被插队：中位数 2.678 ms，但吞吐 76.6 与另两次一致、
写线占用算出来 184%（中位数被抬高导致的分母错）。**吞吐与中位数一起看**，别拿单一列做结论。

上游同一条线（MemoryStorage，单核，注入往返）的对照：**4 ms → 26.8 runs/s**、**1 ms → 84**、
**0 ms → 895**；合批之后 4 ms 约 **250 runs/s**。我们前两档几乎一模一样（23-25 / 76-77），
说明「一条写线串行一次往返」这个模型在我们这儿是成立的 —— 但**往返长度不是一个量级**：
本地一次 `Storage::commit` 是 **0.082 ms**，不是 4 ms。

### 这张表在读什么

1. **写线的上限是 1 / 0.082 ms ≈ 12,000 次提交/秒 ≈ 1,300 runs/s**（9 次提交/run）。满负荷实测
   330-372 runs/s，是**被别的东西卡住的**（32 条会话挤 8 个 worker 的 CPU：JSON 投影、转录扫描、
   文档 diff），写线只占 25-27%。也就是说零往返时瓶颈**已经不在存储**。
2. **注入 4 ms 时写线占用 92-93%** —— 那时瓶颈确实是往返，与上游一致。所以「要不要合批」不是
   架构问题，是**一次往返有多长**的问题。
3. 生产节拍（模型 2 秒/run，32 条会话**全都**在生成）下写线只占 **1.1-1.5%**：线上的到站率是
   15 个 run/秒 ≈ 140 次提交/秒，而这条线一秒能做 12,000 次。合批能省的等待量在这条线的噪声里。
4. 一次 run 是 **9 次提交**（上游 12），与「一次带工具的回答」同量级 —— 所以上游的 26.8 → ~250
   那个收益模型，换成我们的形状也大致成立（合批后一次 run 只剩「等一次往返」）。它在 4 ms 下值钱，
   在 0.082 ms 下不值钱。

