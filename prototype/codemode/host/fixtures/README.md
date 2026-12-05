# 旧版 djs snapshot fixture（#161 §7.1 / §11）

`snapshot-djs-0.3.0-window0.json` / `-window1.json` 是**上一版官方包** `@earendil-works/djs@0.3.0`
跑本仓 `host.mjs` 导出的**真实** snapshot（不是手写 JSON、不是截断模拟）：

| 文件 | 拍在哪 | 内容 |
| --- | --- | --- |
| `-window0.json` | `begin` 之后、任何交付之前 | `deliveries: []`，open call `id=2` |
| `-window1.json` | 交付第一个调用、推进到下一个 idle 之后 | `deliveries` 一条（`id=2`），open call `id=4` |

脚本（`code` 字段，就是真实 `begin` 的那份）：

```js
text("wave-1");
const a = await tools.echo({ v: 1 });
console.log("got", a);
const b = await tools.echo({ v: 2 });
return { a, b };
```

## 谁在读它们

- `tests/old-snapshot.mjs`：升级验收 —— 新版 djs（当前锁定 0.3.1）必须**接受**旧 fixture，
  从同一 idle 点继续，open call 的 durable id / 函数名 / 实参逐字不变，`fuelUsed` 连续，
  缓冲 output 不重记，续跑结果与同版本新跑一致（票 §7.1）。
- `tests/fallback.mjs`：拒载 fallback 子矩阵 —— 截断快照、缺 host 函数两类真实拒绝 →
  `begin(code, deliveries)` 重放（零新副作用、同一 idle 点、结果同基线）+ divergence 判据。
- Rust 端 `crates/Nous/Sessions/tests/c161_codemode_chaos.rs` 的
  `c161_w9b_*`：把 `-window0.json` 的快照换成 run 文档里的那份，验 durable 主链上的升级续跑。

## 什么时候要重造（每次 djs bump）

升级 djs 的 PR 必须：先把**旧版本**的 fixture 签进来（若仓里还没有），再让新版本跑上面两组
判据；旧 fixture 不许删、不许改成新版本产出（那样等于没验升级，票 §11）。

```bash
# 1) 用**上一版**官方包准备一份宿主副本（不要动工作树里的 host/）
cp -a prototype/codemode/host /tmp/host-old && cd /tmp/host-old
#    package.json 的 dependencies 与 engine.mjs 的 DJS_VERSION 改成旧版本（例：0.3.0）
npm install

# 2) 导出 fixture（两个窗口各一份；虚拟时钟写死，重造逐字可复现）
node fixtures/make.mjs /tmp/host-old <repo>/prototype/codemode/host/fixtures

# 3) 把新版本的 fixture 也签进来，然后跑判据
cd <repo>/prototype/codemode/host && npm test
```

`make.mjs` 的两道闸：宿主 `hello` 报的 djs 版本等于当前锁定版本时**拒绝**产出
（那样造的 fixture 验不了「上一版」）；window1 必须真的停在 idle 才拍。
