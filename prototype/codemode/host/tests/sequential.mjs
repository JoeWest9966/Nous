// 场景 1：顺序调用走帧。begin → settle(1) → advance → settle(2) → advance → done。
// 判据：call id 序列（1、2）、参数依赖链、宿主从未执行工具（审计无 tool 执行事件）、
// 未知字段透传（begin 带 x-passthrough，state 帧原样带回）。
import assert from "node:assert/strict";
import { HostClient, driveToDone } from "./driver.mjs";

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  const code = `
    const a = await tools.double(21);
    const b = await tools.double(a.value);
    return [a.value, b.value];
  `;
  const state = await client.send({
    type: "begin", run: "r-seq", code,
    "x-passthrough": { note: "unknown fields must survive the round trip", n: 7 },
  });
  assert.deepEqual(state["x-passthrough"], { note: "unknown fields must survive the round trip", n: 7 },
    "未知字段必须原样透传回 state 帧");

  assert.equal(state.type, "state");
  assert.equal(state.state, "idle");
  assert.equal(state.calls.length, 1);
  assert.equal(state.calls[0].fn, "tools.double");
  assert.deepEqual(state.calls[0].args, [21]);

  const toolLog = [];
  const done = await driveToDone(client, "r-seq", state, { toolLog });
  assert.equal(done.state, "done");
  assert.deepEqual(done.value, [42, 84]);
  assert.deepEqual(toolLog, [
    { fn: "tools.double", args: [21] },
    { fn: "tools.double", args: [42] },
  ], "工具执行台账 = 调用顺序，且发生在驱动方");

  await client.end();
  return {
    name: "sequential",
    ok: true,
    budget: { fuelUsed: done.fuelUsed, heapBytes: done.heapBytes, outputBytes: done.outputBytes },
  };
}
