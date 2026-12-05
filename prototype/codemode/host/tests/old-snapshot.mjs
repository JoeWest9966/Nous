// #161 阶段 4：§7.1 / §11 **旧版 djs 的真实 snapshot fixture**（升级验收）。
//
// `fixtures/snapshot-djs-0.3.0-window0.json` / `-window1.json` 是上一版官方包
// `@earendil-works/djs@0.3.0` 跑**本仓 host.mjs** 导出的真实 payload（造法见
// `fixtures/README.md`；每个已发布的 Nous 版本都要保留对应的旧 fixture）。
//
// 判据（票 §7.1 优先路径）：
// - 新版（本次锁定的 0.3.1）**接受**旧快照：从同一 idle 点继续，open call 的
//   durable id / 函数名 / 实参**逐字相同**（身份不变），fuelUsed 连续（跨快照累计），
//   deadline 与 options 按持久化的值（不是重新读默认），缓冲 output 不重记；
// - 已交付的调用不重交付（window1 的 deliveries 里那一条不会重新出现在 calls[]）；
// - 续跑结果与同版本新跑一遍**一致**（升级不改语义）；
// - 旧快照里的 open call 只执行一次（驱动方台账）。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { HostClient, driveNested } from "./driver.mjs";

const here = new URL(".", import.meta.url).pathname;

function fixture(phase) {
  return JSON.parse(readFileSync(`${here}../fixtures/snapshot-djs-0.3.0-${phase}.json`, "utf8"));
}

/** fixture 的 frames → loadSnapshot（驱动方把 run 文档里的字段原样发回去）。 */
function loadFrames(fx, extra = {}) {
  return {
    type: "loadSnapshot",
    payloadB64: fx.snapshot.payloadB64,
    sha256: fx.snapshot.sha256,
    bytes: fx.snapshot.bytes,
    code: fx.code,
    tools: fx.tools,
    startedAt: fx.deterministic.startedAt,
    seed: fx.deterministic.seed,
    output: fx.output,
    storeWrites: fx.storeWrites,
    ...extra,
  };
}

/** 旧快照里那些调用的「执行结果」：值取实参，台账只记真的执行了的。 */
function nestedFor() {
  return (call) => ({ structuredOutput: call.args[0].v });
}

async function baseline(work) {
  const fx = fixture("window0");
  const client = new HostClient().start();
  await client.hello();
  const state = await client.send({
    type: "begin",
    run: "baseline",
    code: fx.code,
    tools: fx.tools,
    startedAt: fx.deterministic.startedAt,
    seed: fx.deterministic.seed,
  });
  const toolLog = [];
  const done = await driveNested(client, "baseline", state, {
    nested: nestedFor(),
    toolLog,
  });
  await client.end();
  assert.equal(done.state, "done", JSON.stringify(done));
  return { value: done.value, executions: toolLog.map((call) => call.args[0].v) };
}

export async function run(work, auditFile) {
  const base = await baseline(work);
  assert.deepEqual(base.value, { a: 1, b: 2 });
  assert.deepEqual(base.executions, [1, 2], "基线：两波工具各执行一次");

  // —— 1. window0（begin 之后、任何交付之前的真实旧快照）——
  {
    const fx = fixture("window0");
    assert.equal(fx.djs, "0.3.0", "fixture 必须来自上一版官方包（换成 0.3.1 就等于没验升级）");
    assert.equal(fx.deliveries.length, 0, "window0 的 fixture 还没有交付过任何调用");
    const client = new HostClient().start({ auditFile });
    const ready = await client.hello();
    assert.notEqual(ready.djs, fx.djs, "判据前提：宿主是**新版** djs");

    const loaded = await client.send(loadFrames(fx, { run: "r-old-w0" }));
    assert.equal(loaded.type, "state", `新版必须接受上一版的快照：${JSON.stringify(loaded).slice(0, 400)}`);
    assert.equal(loaded.state, "idle");
    assert.deepEqual(
      loaded.calls.map((call) => [call.id, call.fn, call.args]),
      fx.openCalls.map((call) => [call.id, call.fn, call.args]),
      "从快照继续：open call 的 durable id / 函数名 / 实参逐字相同",
    );
    assert.equal(loaded.fuelUsed, fx.fuelUsed, "fuelUsed 跨快照连续（票 §7.5：预算累计）");
    assert.deepEqual(loaded.output, fx.output, "缓冲 output 来自 run 文档，不重记");
    assert.deepEqual(loaded.options, fx.options, "options 按持久化的那份（截断预算不能变）");
    assert.equal(loaded.deadline, fx.deadline, "deadline 按持久化的值（重启不让超时延长）");

    const toolLog = [];
    const done = await driveNested(client, "r-old-w0", loaded, { nested: nestedFor(), toolLog });
    await client.end();
    assert.equal(done.state, "done", JSON.stringify(done));
    assert.deepEqual(done.value, base.value, "旧快照续跑结果与同版本新跑一致");
    assert.deepEqual(toolLog.map((call) => call.args[0].v), [1, 2], "两波工具各执行一次（旧快照里的调用不多跑）");
    assert.ok(done.fuelUsed > fx.fuelUsed, "续跑后 fuelUsed 继续增长（不是从 0 重算）");
    assert.deepEqual(
      done.output.map((item) => item.text),
      ["wave-1", "got 1"],
      "output 只有一份（回灌的缓冲 + 续跑的新行）：" + JSON.stringify(done.output),
    );
  }

  // —— 2. window1（第一次交付之后的真实旧快照，带 deliveries）——
  {
    const fx = fixture("window1");
    assert.equal(fx.djs, "0.3.0");
    assert.deepEqual(fx.deliveries.map((d) => [d.id, d.fn, d.value]), [[2, "tools.echo", 1]],
      "window1 的 fixture 里记着第一次交付");
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const loaded = await client.send(loadFrames(fx, { run: "r-old-w1" }));
    assert.equal(loaded.type, "state", JSON.stringify(loaded).slice(0, 400));
    assert.deepEqual(
      loaded.calls.map((call) => [call.id, call.args]),
      [[4, [{ v: 2 }]]],
      "已交付的调用不重新出现（身份不变、不重交付）",
    );
    assert.equal(loaded.fuelUsed, fx.fuelUsed, "fuelUsed 从旧快照继续");
    assert.deepEqual(
      loaded.output.map((item) => item.text),
      ["wave-1", "got 1"],
      "旧快照里的缓冲 output 不重记",
    );

    const toolLog = [];
    const done = await driveNested(client, "r-old-w1", loaded, { nested: nestedFor(), toolLog });
    await client.end();
    assert.deepEqual(done.value, base.value, "window1 续跑结果与基线一致");
    assert.deepEqual(toolLog.map((call) => call.args[0].v), [2], "旧快照里已交付的调用不重执行");
  }

  return {
    name: "old-snapshot",
    ok: true,
    checks: [
      "djs-0.3.0-window0-accepted",
      "djs-0.3.0-window1-accepted",
      "identity-preserved",
      "fuel-carried-over",
      "output-not-duplicated",
      "result-equals-baseline",
    ],
  };
}
