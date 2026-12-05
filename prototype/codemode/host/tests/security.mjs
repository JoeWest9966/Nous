// #161 阶段 1 安全负向（票面 §8）：脚本无 fetch/fs/net/timer/process/module I/O；
// 死循环/超大字符串/深递归/超预算输出必须被 fuel/heap/deadline/output 闸拦下；
// 篡改快照必须被宿主侧完整性闸先拦（不给 djs 碰）。
import assert from "node:assert/strict";
import { HostClient, driveToDone } from "./driver.mjs";

// 预算拦截可能以两种形状结算：error 帧（begin/advance 直接抛）或 state 帧
//（run 落进 threw，s.budget 带违规码）。统一归一为 { code, kind, frame }。
async function runScript(code, { budgets, auditFile } = {}) {
  const client = new HostClient().start({ auditFile });
  await client.hello();
  let frame = await client.send({
    type: "begin", run: "r-sec", code, ...(budgets ? { budgets } : {}),
  });
  while (frame.type === "state" && frame.state === "idle") {
    // 有 open call 就按「工具失败」结算，让脚本走到 throw 段
    for (const call of frame.calls) {
      await client.send({ type: "settle", run: "r-sec", callId: call.id, ok: false, value: { message: "no tool" } });
    }
    frame = await client.send({ type: "advance", run: "r-sec" });
  }
  try { await client.end(); } catch { /* 预算死刑后宿主可能已死 */ }
  if (frame.type === "error") return { code: frame.code, kind: frame.djsKind, frame };
  return {
    code: frame.budget?.code ?? (frame.state === "threw" ? `engine_${frame.error.kind}` : null),
    kind: frame.error?.kind,
    frame,
  };
}

export async function run(work, auditFile) {
  const results = [];

  // 1. 无 I/O 面：typeof 全 undefined
  {
    const code = `
      return [
        typeof fetch, typeof XMLHttpRequest, typeof process, typeof require,
        typeof setTimeout, typeof setInterval, typeof setImmediate,
        typeof fs, typeof Deno, typeof Bun, typeof module, typeof __dirname,
      ].join(",");
    `;
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const state = await client.send({ type: "begin", run: "r-sec1", code });
    const done = await driveToDone(client, "r-sec1", state);
    await client.end();
    assert.equal(done.state, "done");
    assert.equal(
      done.value,
      "undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined",
      "沙箱里没有任何宿主 I/O 面",
    );
    results.push("no-io-surface");
  }

  // 2. 死循环 → maxFuel
  {
    const r = await runScript("while (true) { }", { auditFile, budgets: { maxFuel: 50_000, deadlineMs: 60_000 } });
    assert.equal(r.code, "budget_fuel", `死循环必须被 fuel 拦，实际 ${JSON.stringify(r.frame).slice(0, 300)}`);
    results.push("infinite-loop-fuel");
  }

  // 3. 超大分配 → heap 闸（djs 的 repeat 是惰性 rope，用对象数组才真占堆）
  {
    const r = await runScript(
      "let a=[]; while(true) a.push({x:1}); return a.length;",
      { auditFile, budgets: { memoryLimit: 8 * 1024 * 1024, maxFuel: 100_000_000 } },
    );
    assert.equal(r.code, "budget_heap", `超大分配必须被 heap 拦，实际 ${JSON.stringify(r.frame).slice(0, 300)}`);
    results.push("huge-alloc-memory");
  }

  // 3b. 巨型结果（惰性 rope 串）→ 帧上限：result_oversized，不给它读出去
  {
    const r = await runScript('return "x".repeat(64 * 1024 * 1024);', { auditFile,
      budgets: { memoryLimit: 256 * 1024 * 1024 },
    });
    assert.equal(r.code, "result_oversized", `巨型结果必须被帧上限拦，实际 ${JSON.stringify(r.frame).slice(0, 300)}`);
    results.push("result-frame-cap");
  }

  // 4. 深递归 → trap / fuel / heap（都算被拦）
  {
    const r = await runScript("function f(){ return f() + 1; } return f();", { auditFile, budgets: { maxFuel: 200_000 } });
    assert.ok(
      ["budget_fuel", "engine_trap", "budget_heap"].includes(r.code),
      `深递归必须被拦（trap/fuel/heap），实际 ${JSON.stringify(r.frame).slice(0, 300)}`,
    );
    results.push(`deep-recursion-${r.code}`);
  }

  // 5. 输出预算 → budget_output（text 缓冲超顶）
  {
    const r = await runScript('text("x".repeat(64 * 1024));', { auditFile,
      budgets: { maxOutputBytes: 16 * 1024 },
    });
    assert.equal(r.code, "budget_output", `输出超预算必须报 budget_output，实际 ${JSON.stringify(r.frame).slice(0, 300)}`);
    results.push("output-bytes-cap");
  }

  // 6. deadline → 中断（interrupt → aborted → budget_deadline）
  {
    const r = await runScript("while (true) { }", { auditFile,
      budgets: { maxFuel: 500_000_000, deadlineMs: 150, fuelSlice: 10_000 },
    });
    assert.equal(r.code, "budget_deadline", `deadline 必须打断死循环，实际 ${JSON.stringify(r.frame).slice(0, 300)}`);
    results.push("deadline-interrupt");
  }

  // 7. 篡改快照（sha 不符）→ snapshot_integrity，不给 djs 碰
  {
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const state = await client.send({ type: "begin", run: "r-sec7", code: "const a = await tools.double(1); const b = await tools.double(2); return [a.value, b.value];" });
    await client.send({ type: "settle", run: "r-sec7", callId: state.calls[0].id, ok: true, value: { value: 2 } });
    await client.send({ type: "advance", run: "r-sec7" });
    // 此刻 idle 等第二个 call，可拍快照
    const snap = await client.send({ type: "snapshot", run: "r-sec7" });
    assert.equal(snap.type, "snapshotData", `拍快照应成功，实际 ${JSON.stringify(snap).slice(0, 200)}`);
    // payload 改一字节，sha256 保留原值：完整性闸必须先于 djs 拒绝
    const payload = Buffer.from(snap.payloadB64, "base64");
    payload[0] ^= 0x01;
    const resp = await client.send({
      type: "loadSnapshot", run: "r-sec7b",
      payloadB64: payload.toString("base64"), sha256: snap.sha256, bytes: snap.bytes,
    });
    assert.equal(resp.code, "snapshot_integrity", "sha 不符必须在 djs 之前拒绝");
    await client.end();
    results.push("snapshot-integrity-gate");
  }

  return { name: "security-negatives", ok: true, checks: results };
}
