// #161 阶段 1 判据入口：node run-tests.mjs（或 npm test，在 host/ 目录下跑）。
// 四类场景（顺序 / Promise.all / 跨进程恢复 / 版本拒绝重放）+ 安全负向，
// 全部走帧协议（宿主是独立子进程），预算表写 budget-phase1.json。
import { mkdtempSync, rmSync, writeFileSync, readFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import assert from "node:assert/strict";

const here = new URL(".", import.meta.url).pathname;
const work = mkdtempSync(join(tmpdir(), "codemode-host-"));
const results = [];

for (const name of ["sequential", "promise-all", "restore", "reject-replay", "exit", "security"]) {
  const auditFile = join(work, `${name}-audit.jsonl`);
  const t0 = performance.now();
  const mod = await import(`./tests/${name}.mjs`);
  const r = await mod.run(work, auditFile);
  const ms = +(performance.now() - t0).toFixed(1);
  results.push(r);
  console.log(`ok  ${name}  ${ms}ms  ${JSON.stringify(r.budget ?? r.checks ?? "")}`);

  // 审计判据：每个场景都留了结构化审计（begin/结算/快照/拒绝至少各一类在场）
  if (name !== "security") {
    const audit = readFileSync(auditFile, "utf8").trim().split("\n").map((l) => JSON.parse(l));
    const events = new Set(audit.map((a) => a.event));
    assert.ok(events.has("begin"), `${name}: 审计缺 begin`);
    assert.ok(audit.some((a) => a.event === "settle" || a.event === "settle_unknown"), `${name}: 审计缺 settle`);
    if (name === "restore" || name === "reject-replay") {
      assert.ok(events.has("snapshot") || events.has("loadSnapshot") || events.has("error"), `${name}: 审计缺快照/拒绝类事件`);
    }
    assert.ok(events.has("end"), `${name}: 审计缺 end`);
  }
}

// 负向哨兵：宿主哨兵（async 工具函数被调用）绝不能出现在任何审计里
for (const f of ["reject-replay-audit.jsonl", "security-audit.jsonl"]) {
  const p = join(work, f);
  if (existsSync(p)) {
    const audit = readFileSync(p, "utf8");
    assert.ok(!audit.includes("host_boundary_violation"), `负向哨兵被触发：${f}`);
  }
}

rmSync(work, { recursive: true, force: true });
writeFileSync(join(here, "budget-phase1.json"), JSON.stringify(results, null, 2));
console.log("\nbudget-phase1.json 已写入 prototype/codemode/host/");
process.exit(0);
