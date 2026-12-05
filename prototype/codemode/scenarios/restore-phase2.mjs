// 场景 3（阶段二，进程 B，全新 Node 进程）：loadSnapshot 恢复 →
// 断言旧结果不重交付/旧工具不重执行 → 续跑新工具 → done。
// 用法：node restore-phase2.mjs <workdir>
import { newSandbox, Effects, executeTool } from "../harness.mjs";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import assert from "node:assert/strict";

const work = process.argv[2];
const snapBytes = new Uint8Array(readFileSync(join(work, "snapshot.bin")));
const { code } = JSON.parse(readFileSync(join(work, "script.json"), "utf8"));
const ef = new Effects(join(work, "effects.json"));

// 恢复点：旧进程在交付 call 1 之后退出，台账里恰有一次 tools.double 副作用
const before = ef.count();
assert.equal(before, 1, "恢复前副作用台账应只有 call 1 的一次");

const sb = await newSandbox();
const t0 = performance.now();
const run = sb.loadSnapshot(snapBytes);
const loadMs = +(performance.now() - t0).toFixed(3);

assert.equal(run.state, "idle");
assert.equal(run.calls.length, 1, "恢复后等待 call 2");
assert.equal(run.calls[0].id, 2, "open call 的 durable id 不变");
assert.deepEqual(run.calls[0].args, [42], "call 2 参数与快照一致");
assert.deepEqual(run.calls[0].state, { nestedTask: "pending" }, "宿主自定义 state 随快照往返");

// 旧结果不重交付：恢复本身不产生新副作用
assert.equal(ef.count(), before, "loadSnapshot 不重放旧副作用");

// 续跑 call 2（真正执行一次）
run.settle(run.calls[0].id, executeTool(ef, run.calls[0]));
await run.advance();
assert.equal(ef.count(), before + 1, "call 2 恰执行一次");

// 续跑 call 3
assert.equal(run.state, "idle");
assert.equal(run.calls[0].id, 3);
run.settle(run.calls[0].id, executeTool(ef, run.calls[0]));
await run.advance();

assert.equal(run.state, "done");
assert.deepEqual(run.value, [42, 84, "42!"], "跨进程恢复后最终结果与不中断一致");
assert.equal(ef.count(), 3, "三个工具各执行一次，无重复");

writeFileSync(join(work, "result.json"), JSON.stringify({
  value: run.value,
  fuelUsed: run.fuelUsed,
  effects: ef.count(),
}));
console.log(JSON.stringify({ phase: 2, loadMs, fuelUsed: run.fuelUsed, effects: ef.count() }));
