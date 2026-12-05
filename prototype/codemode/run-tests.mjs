// 判据入口：node run-tests.mjs（或 npm test）
// 四类场景 + 预算表。跨进程恢复用真正的两个子进程跑（不是同进程模拟）。
import { mkdtempSync, rmSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { Effects } from "./harness.mjs";
import assert from "node:assert/strict";

const here = new URL(".", import.meta.url).pathname;
const results = [];
const work = mkdtempSync(join(tmpdir(), "codemode-proto-"));

// —— 场景 1/2/4：进程内 ——
for (const name of ["sequential", "promise-all", "reject-replay"]) {
  const effectsFile = join(work, `${name}-effects.json`);
  const mod = await import(`./scenarios/${name}.mjs`);
  const r = await mod.run({ effects: new Effects(effectsFile), work });
  results.push(r);
  console.log(`ok  ${name}  fuel=${r.budget.fuelUsed} heap=${r.budget.heapBytes}B`);
}

// —— 场景 3：真跨进程 ——
{
  const dir = join(work, "restore");
  const phase1 = spawnSync(process.execPath, [join(here, "scenarios/restore-phase1.mjs"), dir], { encoding: "utf8" });
  if (phase1.status !== 0) { console.error(phase1.stderr); assert.fail("restore-phase1 退出非零"); }
  const p1 = JSON.parse(phase1.stdout);
  const phase2 = spawnSync(process.execPath, [join(here, "scenarios/restore-phase2.mjs"), dir], { encoding: "utf8" });
  if (phase2.status !== 0) { console.error(phase2.stderr); assert.fail("restore-phase2 退出非零"); }
  const p2 = JSON.parse(phase2.stdout);
  const { value, fuelUsed } = JSON.parse(readFileSync(join(dir, "result.json"), "utf8"));
  assert.deepEqual(value, [42, 84, "42!"]);
  results.push({
    name: "restore-cross-process",
    ok: true,
    budget: {
      heapBytes: null,
      fuelUsed,
      snapshotBytes: p1.snapshotBytes,
      loadMs: p2.loadMs,
      advanceMs: [],
      phases: [p1, p2],
    },
  });
  console.log(`ok  restore-cross-process  snapshot=${p1.snapshotBytes}B loadMs=${p2.loadMs} fuel=${fuelUsed}`);
}

// —— 预算表 ——
writeFileSync(join(here, "budget.json"), JSON.stringify(results.map((r) => ({ name: r.name, ...r.budget })), null, 2));
console.log("\nbudget.json 已写入 prototype/codemode/budget.json");
rmSync(work, { recursive: true, force: true });
process.exit(0);
