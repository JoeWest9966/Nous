// 场景 2：Promise.all 三路并发走帧。一拍 3 个 open call，乱序 settle，
// 一次 advance 全部应用，结果位置正确、工具各执行恰一次。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  const code = `
    const [a, b, c] = await Promise.all([
      tools.double(10),
      tools.double(20),
      tools.double(30),
    ]);
    return [a.value, b.value, c.value];
  `;
  const state = await client.send({ type: "begin", run: "r-all", code });
  assert.equal(state.state, "idle");
  assert.equal(state.calls.length, 3, "一拍 3 个 open call");
  assert.deepEqual(state.calls.map((c) => c.args), [[10], [20], [30]]);

  // 乱序 settle（3→1→2）：djs 一次只应用一个 delivery，结果位置不依赖 settle 顺序
  const byArg = Object.fromEntries(state.calls.map((c) => [c.args[0], c.id]));
  for (const arg of [30, 10, 20]) {
    await client.send({ type: "settle", run: "r-all", callId: byArg[arg], ok: true, value: { value: arg * 2 } });
  }
  const done = await client.send({ type: "advance", run: "r-all" });
  assert.equal(done.state, "done");
  assert.deepEqual(done.value, [20, 40, 60], "结果按 Promise.all 位置，不按 settle 顺序");

  await client.end();
  return { name: "promise-all", ok: true, budget: { fuelUsed: done.fuelUsed, heapBytes: done.heapBytes } };
}
