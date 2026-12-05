// 场景 1：顺序工具调用。begin → settle(1) → advance → settle(2) → advance → done。
import { newSandbox, driveToIdleOrDone } from "../harness.mjs";
import assert from "node:assert/strict";

export async function run(ctx) {
  const effects = ctx.effects;
  const sb = await newSandbox();
  const code = `
    const a = await tools.double(21);
    const b = await tools.double(a.value);
    return [a.value, b.value];
  `;
  const t = { beginMs: 0, advanceMs: [] };
  let t0 = performance.now();
  const run = sb.begin(code, {}, { filename: "sequential.js" });
  t.beginMs = +(performance.now() - t0).toFixed(3);

  assert.equal(run.state, "idle");
  assert.equal(run.calls.length, 1, "顺序脚本第一拍只有一个 open call");
  assert.equal(run.calls[0].fn, "tools.double");
  assert.deepEqual(run.calls[0].args, [21]);

  t0 = performance.now();
  await driveToIdleOrDone(run, effects);
  t.advanceMs.push(+(performance.now() - t0).toFixed(3));
  assert.equal(run.state, "idle", "第一次交付后应停在第二个 await");
  assert.equal(run.calls.length, 1);
  assert.equal(run.calls[0].id, 2, "第二个 call 的 durable id 是 2");
  assert.deepEqual(run.calls[0].args, [42], "参数由第一次结果决定");

  t0 = performance.now();
  await driveToIdleOrDone(run, effects);
  t.advanceMs.push(+(performance.now() - t0).toFixed(3));
  assert.equal(run.state, "done");
  assert.deepEqual(run.value, [42, 84]);

  const toolEffects = effects.byFn("tools.double");
  assert.equal(toolEffects.length, 2, "每工具恰执行一次");
  assert.deepEqual(toolEffects.map((e) => e.args), [[21], [42]], "副作用顺序=调用顺序");

  return {
    name: "sequential",
    ok: true,
    budget: {
      heapBytes: sb.heapSize,
      fuelUsed: run.fuelUsed,
      snapshotBytes: null,
      beginMs: t.beginMs,
      advanceMs: t.advanceMs,
    },
  };
}
