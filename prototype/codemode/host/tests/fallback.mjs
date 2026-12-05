// #161 阶段 4：§7.2 **djs 拒载 → deliveries 重放**子矩阵（升级 fallback）。
//
// 前置：`fixtures/snapshot-djs-0.3.0-window1.json` 是上一版官方包留下的真实快照
// （已交付第一个调用：deliveries 里一条，open call id=4）。
//
// 判据（逐项）：
// 1. **零新副作用**：拒载后的 `begin(code, deliveries)` 重放期间不产生任何新的 async
//    工具调用（宿主审计里 `settle` 条数不涨；驱动方台账为空），text/console 是桩。
// 2. **结果同基线**：重放到同一 idle 点（同一 call id、同一实参），续跑结果与基线逐字相同。
// 3. **两类真实拒绝**都走同一条 fallback：截断快照（完整性闸按截断后重算，djs 结构闸拒）
//    与缺失 host 函数（工具面里没有 `tools.echo`）。两者 `kind=misuse`。
// 4. **divergence 判定**：重放不带持久化的 deliveries 时，VM 会把**已交付**的调用重新报成
//    open call —— 与 run 文档记录的 open call 不一致。父层（Rust adapter）据此结算
//    `diverged`（`c161_w9_replay_divergence_*`）；这里钉住「差异可见、可判定」这一半。
// 5. **output 不重复**：重放桩不重记缓冲；回灌的那份 + 续跑的新行各一次。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { HostClient, driveNested } from "./driver.mjs";

const here = new URL(".", import.meta.url).pathname;
const FX = JSON.parse(
  readFileSync(`${here}../fixtures/snapshot-djs-0.3.0-window1.json`, "utf8"),
);
const RECORDED_OPEN = FX.openCalls.map((call) => [call.id, call.fn, call.args]);

function frames(extra = {}) {
  return {
    payloadB64: FX.snapshot.payloadB64,
    sha256: FX.snapshot.sha256,
    bytes: FX.snapshot.bytes,
    code: FX.code,
    tools: FX.tools,
    startedAt: FX.deterministic.startedAt,
    seed: FX.deterministic.seed,
    output: FX.output,
    storeWrites: FX.storeWrites,
    ...extra,
  };
}

/** 拒载后的重放帧（父层把 persisted deliveries + 缓冲 output 一并回灌）。 */
function replayFrame(runId, overrides = {}) {
  return {
    type: "begin",
    run: runId,
    code: FX.code,
    tools: FX.tools,
    startedAt: FX.deterministic.startedAt,
    seed: FX.deterministic.seed,
    deliveries: FX.deliveries,
    output: FX.output,
    storeWrites: FX.storeWrites,
    ...overrides,
  };
}

function auditEvents(file) {
  return readFileSync(file, "utf8").trim().split("\n").map((line) => JSON.parse(line));
}

function nestedFor(toolLog) {
  return (call) => {
    toolLog.push(call.args[0].v);
    return { structuredOutput: call.args[0].v };
  };
}

async function baseline() {
  const client = new HostClient().start();
  await client.hello();
  const state = await client.send({
    type: "begin",
    run: "fallback-baseline",
    code: FX.code,
    tools: FX.tools,
    startedAt: FX.deterministic.startedAt,
    seed: FX.deterministic.seed,
  });
  const log = [];
  const done = await driveNested(client, "fallback-baseline", state, { nested: nestedFor(log), toolLog: [] });
  await client.end();
  return { value: done.value, executions: log };
}

export async function run(work, auditFile) {
  const base = await baseline();
  assert.deepEqual(base.value, { a: 1, b: 2 });

  // —— 1. 截断快照：完整性闸通过（按截断后重算 sha）、djs 结构闸拒 ——
  {
    const payload = Buffer.from(FX.snapshot.payloadB64, "base64");
    const cut = payload.subarray(0, Math.floor(payload.length * 0.6));
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const rejected = await client.send({
      type: "loadSnapshot",
      run: "r-cut",
      ...frames({
        payloadB64: cut.toString("base64"),
        bytes: cut.length,
        sha256: createHash("sha256").update(cut).digest("hex"),
      }),
    });
    assert.equal(rejected.type, "error", JSON.stringify(rejected).slice(0, 400));
    assert.equal(rejected.code, "snapshot_rejected", "截断快照必须映射成 snapshot_rejected（走 fallback）");
    assert.equal(rejected.djsKind, "misuse", "阶段 0 实测：djs 拒载 kind=misuse");

    const before = auditEvents(auditFile).filter((event) => event.event === "settle").length;
    const replay = await client.send(replayFrame("r-cut"));
    assert.equal(replay.type, "state", JSON.stringify(replay).slice(0, 400));
    assert.deepEqual(
      replay.calls.map((call) => [call.id, call.fn, call.args]),
      RECORDED_OPEN,
      "重放到同一 idle 点：未决调用的 id/函数/实参逐字相同",
    );
    const after = auditEvents(auditFile).filter((event) => event.event === "settle").length;
    assert.equal(after, before, "重放期间零新 side effect（审计里没有新的 settle）");
    assert.deepEqual(
      replay.output,
      FX.output,
      "重放桩不重记 output；回灌的那份只出现一次",
    );
    assert.deepEqual(replay.storeWrites, FX.storeWrites, "重放产出的 storeWrites 与旧快照逐字相同（幂等）");

    const log = [];
    const done = await driveNested(client, "r-cut", replay, { nested: nestedFor(log), toolLog: [] });
    await client.end();
    assert.deepEqual(done.value, base.value, "重放续跑结果与基线一致");
    assert.deepEqual(log, [2], "重放不重执行已交付的调用，只跑新的一波");
    assert.deepEqual(
      done.output.map((item) => item.text),
      ["wave-1", "got 1"],
      "output 不重复：" + JSON.stringify(done.output),
    );
  }

  // —— 2. 缺 host 函数：快照在，但工具面里没有 tools.echo ——
  {
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const rejected = await client.send({
      type: "loadSnapshot",
      run: "r-missing",
      ...frames({ tools: [] }),
    });
    assert.equal(rejected.type, "error", JSON.stringify(rejected).slice(0, 400));
    assert.equal(rejected.code, "snapshot_rejected", "缺 host 函数同样是拒载（不是崩）");
    assert.match(rejected.message, /no host value or function tools, tools\.echo/, "拒绝理由点名缺失的 host 函数：" + rejected.message);
    assert.equal(rejected.djsKind, "misuse");

    const replay = await client.send(replayFrame("r-missing"));
    assert.equal(replay.type, "state", JSON.stringify(replay).slice(0, 400));
    assert.deepEqual(
      replay.calls.map((call) => [call.id, call.fn, call.args]),
      RECORDED_OPEN,
      "缺 host 函数 + 带 deliveries 重放：回到同一 idle 点",
    );
    const log = [];
    const done = await driveNested(client, "r-missing", replay, { nested: nestedFor(log), toolLog: [] });
    await client.end();
    assert.deepEqual(done.value, base.value, "结果同基线");
    assert.deepEqual(log, [2], "零新副作用（旧交付不重跑）");
  }

  // —— 3. divergence 判定：重放丢掉 persisted deliveries，已交付的调用会重新冒出来 ——
  {
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const replay = await client.send(replayFrame("r-diverge", { deliveries: [], output: [] }));
    assert.equal(replay.type, "state", JSON.stringify(replay).slice(0, 400));
    const restored = replay.calls.map((call) => [call.id, call.fn, call.args]);
    assert.notDeepEqual(
      restored,
      RECORDED_OPEN,
      "重放结果与 run 文档记录的 open call 不一致 = diverged（父层据此结算，不再释放新调用）",
    );
    assert.deepEqual(restored, [[2, "tools.echo", [{ v: 1 }]]], "丢 deliveries 后重放回到**前一个** idle 点");
    assert.deepEqual(
      replay.output.map((item) => item.text),
      ["wave-1"],
      "output 缓冲也回不到已提交的那份（少了 console 行）—— 两份证据一起判定 divergence",
    );
    assert.notDeepEqual(replay.output, FX.output, "已提交的 output 与重放产出不同 = diverged");
    await client.end();
  }

  return {
    name: "fallback",
    ok: true,
    checks: [
      "truncated-rejected",
      "missing-host-rejected",
      "zero-new-side-effects",
      "same-idle-point",
      "result-equals-baseline",
      "output-not-duplicated",
      "divergence-visible",
    ],
  };
}
