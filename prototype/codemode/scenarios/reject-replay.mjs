// 场景 4：版本/快照不兼容 → loadSnapshot 拒绝（misuse）→
// 用原脚本 + persisted deliveries 从头重放到最后 idle 点（不产生新副作用）→ 续跑完成。
// 「不兼容」用两种真实可复现的方式触发：
//  a) 快照被截断/损坏（djs 校验拒绝，kind=misuse）；
//  b) 加载方缺 host 函数（升级后 host 面变化，misuse）。
import { newSandbox, Effects, executeTool, deterministic } from "../harness.mjs";
import assert from "node:assert/strict";

const CODE = `
  const a = await tools.double(21);
  const b = await tools.double(a.value);
  return [a.value, b.value];
`;

export async function run(ctx) {
  const effects = ctx.effects;
  const sb = await newSandbox();

  // 基线（不中断的一次完整运行），用来对照重放结果
  const baseline = sb.begin(CODE, {}, { filename: "reject-replay.js" });
  const baseRun = await driveBaseline(baseline, effects);
  const baselineValue = baseRun.value;
  const baselineFuel = baseRun.fuelUsed;

  // 造出「有历史的」运行：交付 call 1 后拍快照 + 存 deliveries
  const sb2 = await newSandbox();
  const run = sb2.begin(CODE, {}, { filename: "reject-replay.js" });
  run.settle(run.calls[0].id, { ok: true, value: { value: 42 } });
  effects.record("tools.double", [21]);
  await run.advance();
  const snap = run.snapshot({ states: {} });
  const deliveries = run.takeDeliveries();
  const effectsBeforeReplay = effects.count();
  assert.equal(effectsBeforeReplay, 3, "基线 2 次 + 重放前 1 次");

  // a) 截断快照 → loadSnapshot 拒绝
  let rejected = null;
  try {
    const sbBad = await newSandbox();
    sbBad.loadSnapshot(snap.slice(0, snap.length - 5));
    assert.fail("截断的快照应当被拒绝");
  } catch (e) {
    rejected = e;
  }
  assert.equal(rejected.kind, "misuse", "拒绝必须是 misuse（可识别的拒绝，不是静默损坏）");

  // b) 缺 host 函数 → 拒绝（模拟升级后 host 面变化）
  const { Sandbox } = await import("@earendil-works/djs");
  let rejected2 = null;
  try {
    const sbNoFn = await Sandbox.create({ deterministic });
    sbNoFn.loadSnapshot(snap);
    assert.fail("缺 host 函数的快照应当被拒绝");
  } catch (e) { rejected2 = e; }
  assert.equal(rejected2.kind, "misuse");

  // fallback：原脚本 + deliveries 从头重放（begin 期间不跑任何 async host fn）
  const sb3 = await newSandbox();
  const t0 = performance.now();
  const rerun = sb3.begin(CODE, {}, { deliveries });
  const replayMs = +(performance.now() - t0).toFixed(3);

  assert.equal(rerun.state, "idle", "重放到最后 idle 点");
  assert.equal(rerun.calls.length, 1);
  assert.equal(rerun.calls[0].id, 2, "重放后等待同一 durable call id");
  assert.deepEqual(rerun.calls[0].args, [42]);
  assert.equal(effects.count(), effectsBeforeReplay, "重放不产生任何新副作用");

  // 重放后正常续跑 call 2 → 完成
  rerun.settle(rerun.calls[0].id, executeTool(effects, rerun.calls[0]));
  await rerun.advance();
  assert.equal(rerun.state, "done");
  assert.deepEqual(rerun.value, baselineValue, "重放路径最终结果与基线一致");
  assert.equal(effects.count(), effectsBeforeReplay + 1, "重放后只补执行未完成的那一次");
  assert.equal(effects.byFn("tools.double").length, 4, "总计：基线 2 + 重放路径 2，无重复");

  // 单字节翻转探测：记录未被校验和覆盖的风险（阶段 1 需宿主侧 SHA-256）
  let flippedLoaded = 0, flippedRejected = 0;
  for (let i = 0; i < snap.length; i += 7) {
    const bad = Uint8Array.from(snap); bad[i] ^= 0xa5;
    try { const s = await newSandbox(); s.loadSnapshot(bad); flippedLoaded++; s.dispose(); }
    catch { flippedRejected++; }
  }

  return {
    name: "reject-replay",
    ok: true,
    budget: {
      heapBytes: sb3.heapSize,
      fuelUsed: rerun.fuelUsed,
      snapshotBytes: snap.length,
      baselineFuel,
      replayMs,
      advanceMs: [],
      beginMs: replayMs,
      note: `snapshot corruption probe: ${flippedLoaded}/${flippedLoaded + flippedRejected} flipped-byte loads NOT rejected → host must store SHA-256`,
    },
  };
}

async function driveBaseline(run, effects) {
  while (run.state === "idle") {
    for (const c of run.calls) run.settle(c.id, executeTool(effects, c));
    await run.advance();
  }
  return run;
}
