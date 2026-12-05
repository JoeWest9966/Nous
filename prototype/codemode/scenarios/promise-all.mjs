// 场景 2：Promise.all 并发。begin 一拍拿到 3 个 open call，
// 乱序 settle，advance 按交付顺序应用，结果正确、每个副作用一次。
import { newSandbox, executeTool } from "../harness.mjs";
import assert from "node:assert/strict";

export async function run(ctx) {
  const effects = ctx.effects;
  const sb = await newSandbox();
  const code = `
    const rs = await Promise.all([
      tools.double(1),
      tools.double(2),
      tools.double(3),
    ]);
    return rs.map(r => r.value);
  `;
  const t = { beginMs: 0, advanceMs: [] };
  let t0 = performance.now();
  const run = sb.begin(code, {}, { filename: "promise-all.js" });
  t.beginMs = +(performance.now() - t0).toFixed(3);

  assert.equal(run.state, "idle");
  assert.equal(run.calls.length, 3, "Promise.all 三个并发 call 同时 open");
  const ids = run.calls.map((c) => c.id);
  assert.deepEqual(ids, [1, 2, 3]);

  const open = [...run.calls];
  // 乱序执行（模拟三个嵌套工具任务任意完成顺序），副作用按执行器实际顺序落盘
  for (const i of [2, 0, 1]) run.settle(open[i].id, executeTool(effects, open[i]));
  t0 = performance.now();
  await run.advance();
  t.advanceMs.push(+(performance.now() - t0).toFixed(3));

  assert.equal(run.state, "done", "一次 advance 应用全部三个交付后即完成");
  assert.deepEqual(run.value, [2, 4, 6], "结果按脚本对应位置，不受 settle 顺序影响");
  assert.equal(run.dropped.length, 0);
  assert.equal(effects.byFn("tools.double").length, 3, "每个并发工具恰执行一次");

  return {
    name: "promise-all",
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
