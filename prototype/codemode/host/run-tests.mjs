// #161 判据入口：node run-tests.mjs（或 npm test，在 host/ 目录下跑）。
//
// 阶段 1：顺序 / Promise.all / 跨进程恢复 / 版本拒绝重放 + 安全负向。
// 阶段 3：options 行、store/load、text/image/console 与截断、工具发现、
// structuredOutput 特例、models.*。
// 阶段 4（p4b）：声明段渲染、constrained sampling、models.* 真串行、截断边界、语言差异台账。
// 阶段 4（p4c）：§10.1 脚本错误族（throw/syntax/stalled）、§11 旧版 djs snapshot
// fixture 升级验收、§7.2 拒载 fallback 子矩阵（deliveries 重放 + divergence）。
// 全部走帧协议（宿主是独立子进程），预算表写 budget-phase1.json（各场景的行都追加在里面）。
import { mkdtempSync, readdirSync, rmSync, writeFileSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import assert from "node:assert/strict";

const here = new URL(".", import.meta.url).pathname;
const work = mkdtempSync(join(tmpdir(), "codemode-host-"));
const results = [];

// settle = 这个场景里应该有工具交付（没有工具调用的场景不要求审计里有 settle）
const scenarios = [
  { name: "sequential" },
  { name: "promise-all" },
  { name: "restore" },
  { name: "reject-replay" },
  { name: "exit" },
  { name: "security" },
  { name: "options", settle: false },
  { name: "store" },
  { name: "output", settle: false },
  { name: "discovery" },
  { name: "structured-output" },
  { name: "models" },
  { name: "declarations", settle: false },
  { name: "constrained-sampling", settle: false },
  { name: "model-serial" },
  { name: "truncation", settle: false },
  { name: "language", settle: false },
  { name: "errors" },
  // 这两个场景从上一版 djs 签入的 fixture 起手（loadSnapshot，不是 begin）
  { name: "old-snapshot", loaded: true },
  { name: "fallback", loaded: true },
];

for (const scenario of scenarios) {
  const { name } = scenario;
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
    assert.ok(
      events.has("begin") || (scenario.loaded === true && events.has("loadSnapshot")),
      `${name}: 审计缺 begin/loadSnapshot`,
    );
    if (scenario.settle !== false) {
      assert.ok(
        audit.some((a) => a.event === "settle" || a.event === "settle_unknown" || a.event === "model_refused"),
        `${name}: 审计缺 settle`,
      );
    }
    if (name === "restore" || name === "reject-replay" || scenario.loaded === true) {
      assert.ok(events.has("snapshot") || events.has("loadSnapshot") || events.has("error"), `${name}: 审计缺快照/拒绝类事件`);
    }
    assert.ok(events.has("end"), `${name}: 审计缺 end`);
  }
}

// 负向哨兵：宿主哨兵（async 工具函数被调用）绝不能出现在任何审计里
for (const file of readdirSync(work)) {
  if (!file.endsWith("-audit.jsonl")) continue;
  const audit = readFileSync(join(work, file), "utf8");
  assert.ok(!audit.includes("host_boundary_violation"), `负向哨兵被触发：${file}`);
}

// 反向哨兵：`models.*` 拒绝路径必须真的留痕（判据不许空跑）
{
  const audit = readFileSync(join(work, "models-audit.jsonl"), "utf8");
  assert.ok(audit.includes('"model_refused"'), "models 拒绝路径必须在审计里留痕");
}

rmSync(work, { recursive: true, force: true });
writeFileSync(join(here, "budget-phase1.json"), JSON.stringify(results, null, 2));
console.log("\nbudget-phase1.json 已写入 prototype/codemode/host/");
process.exit(0);
