// 场景 3：真跨进程恢复走帧。两个独立宿主进程：
import { join } from "node:path";
//   A：begin → settle(1) → snapshot（帧取回 payload+sha256+deliveries+openCalls）→ end
//   B：loadSnapshot（带 sha256 验完整性）→ 同一 call id/参数 → settle(2) → advance → done
// 判据：durable call id 不变（不是进程内序号）、旧工具不重执行（驱动方台账只有一次）、
// text 输出只在 B 的活段出现一次。
import assert from "node:assert/strict";
import { writeFileSync, readFileSync } from "node:fs";

import { HostClient } from "./driver.mjs";

const CODE = `
  const a = await tools.double(21);
  text("got " + a.value);
  const b = await tools.concat(a.value, "!");
  return [a.value, b.value];
`;

export async function run(work, auditFile) {
  const save = join(work, "restore-snapshot.json");
  let fuelA, secondId;

  // —— 进程 A ——
  {
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const state = await client.send({ type: "begin", run: "r-restore", code: CODE });
    const firstId = state.calls[0].id;
    await client.send({ type: "settle", run: "r-restore", callId: firstId, ok: true, value: { value: 42 } });
    const after = await client.send({ type: "advance", run: "r-restore" });
    assert.equal(after.state, "idle");
    assert.equal(after.calls.length, 1);
    secondId = after.calls[0].id;
    assert.notEqual(secondId, firstId, "第二个 call 是新 durable id");
    assert.deepEqual(after.calls[0].args, [42, "!"]);
    assert.equal(after.output.length, 1, "A 段的 text 已进输出缓冲（随快照语义留在宿主内存，跨进程不带走）");
    fuelA = after.fuelUsed;

    const snap = await client.send({ type: "snapshot", run: "r-restore" });
    assert.equal(snap.type, "snapshotData");
    assert.equal(snap.bytes, Buffer.from(snap.payloadB64, "base64").length, "字节数声明一致");
    assert.match(snap.sha256, /^[0-9a-f]{64}$/, "快照带 SHA-256");
    assert.equal(snap.openCalls.length, 1);
    assert.equal(snap.openCalls[0].id, secondId, "快照里的 open call id 与 run 一致");
    assert.ok(snap.deliveries.length >= 1, "快照取回 deliveries（供拒绝后重放）");

    writeFileSync(save, JSON.stringify({ snapshot: snap, code: CODE }));
    await client.end();
  }

  // —— 进程 B ——
  {
    const { snapshot } = JSON.parse(readFileSync(save, "utf8"));
    const client = new HostClient().start({ auditFile });
    await client.hello();
    const state = await client.send({
      type: "loadSnapshot", run: "r-restore",
      payloadB64: snapshot.payloadB64, sha256: snapshot.sha256, bytes: snapshot.bytes,
      output: snapshot.output,
    });
    assert.equal(state.type, "state");
    assert.equal(state.state, "idle");
    assert.equal(state.calls.length, 1);
    assert.equal(state.calls[0].id, secondId, "恢复后 durable call id 不变（非进程内序号）");
    assert.deepEqual(state.calls[0].args, [42, "!"]);
    assert.deepEqual(state.output.map((o) => o.text), ["got 42"], "A 段缓冲的 text 随快照回来（驱动方持久化过）");
    assert.ok(state.fuelUsed >= fuelA, "fuel 跨快照累计");

    await client.send({ type: "settle", run: "r-restore", callId: secondId, ok: true, value: { value: "42!" } });
    const done = await client.send({ type: "advance", run: "r-restore" });
    assert.equal(done.state, "done");
    assert.deepEqual(done.value, [42, "42!"]);
    assert.deepEqual(done.output.map((o) => o.text), ["got 42"], "text 全程只出现一次（A 段缓冲 + B 段无新增）");
    await client.end();
    return {
      name: "restore-cross-process",
      ok: true,
      budget: { snapshotBytes: snapshot.bytes, deliveries: snapshot.deliveries.length, fuelUsed: done.fuelUsed },
    };
  }
}
