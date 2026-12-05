// 场景 3（阶段一，进程 A）：begin → 执行并交付 call 1 → advance →
// 落盘 snapshot + deliveries + 副作用台账，然后进程退出。
// 用法：node restore-phase1.mjs <workdir>
import { newSandbox, Effects } from "../harness.mjs";
import { writeFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import assert from "node:assert/strict";

const work = process.argv[2];
mkdirSync(work, { recursive: true });
const CODE = `
  const a = await tools.double(21);
  const b = await tools.double(a.value);
  const c = await tools.concat(a.value, "!");
  return [a.value, b.value, c.value];
`;

const sb = await newSandbox();
const run = sb.begin(CODE, {}, { filename: "restore.js" });
assert.equal(run.calls.length, 1);

const ef = new Effects(join(work, "effects.json"));
// 执行 call 1（嵌套工具真正跑了一次）
run.settle(run.calls[0].id, { ok: true, value: { value: 42 } });
ef.record("tools.double", [21]);
await run.advance();
assert.equal(run.state, "idle");
assert.equal(run.calls.length, 1);
assert.equal(run.calls[0].id, 2);

// 保存：snapshot（含 open call 2）+ 已交付记录
const snap = run.snapshot({ states: { [run.calls[0].id]: { nestedTask: "pending" } } });
writeFileSync(join(work, "snapshot.bin"), snap);
writeFileSync(join(work, "deliveries.json"), JSON.stringify(run.takeDeliveries()));
writeFileSync(join(work, "script.json"), JSON.stringify({ code: CODE, options: { deterministic: true } }));

console.log(JSON.stringify({ phase: 1, snapshotBytes: snap.length, effects: ef.count(), fuelUsed: run.fuelUsed }));
