// 场景 4：版本拒绝与 deliveries 重放走帧。
//  (a) 协议版本拒绝：驱动方发 v=0 的帧 → 宿主回 version_mismatch（带双方版本）并退出 78。
//  (b) 快照被拒（模拟 djs 新版拒载：改一字节但重算 sha，完整性通过、djs 拒）→
//      驱动方走 begin(code, deliveries) 从头重放到同一 idle 点，零新副作用，续跑结果与基线一致。
//  (c) 超限帧：声明 > 1MB 的长度前缀 → 宿主在读入 payload 之前就死（退出码 1）。
import assert from "node:assert/strict";
import { HostClient, driveToDone } from "./driver.mjs";
import { CODEMODE_PROTOCOL } from "../frame.mjs";
import { createHash } from "node:crypto";

const CODE = `
  const a = await tools.double(21);
  text("got " + a.value);
  const b = await tools.double(a.value);
  return [a.value, b.value];
`;

export async function run(work, auditFile) {
  // —— (a) 协议版本拒绝 ——
  {
    const client = new HostClient().start();
    const resp = await client.send({ type: "hello", v: 0, "x-who": "old-adapter" });
    assert.equal(resp.type, "error");
    assert.equal(resp.code, "version_mismatch");
    assert.equal(resp.hostV, CODEMODE_PROTOCOL);
    assert.equal(resp.peerV, 0);
    assert.equal(resp["x-who"], "old-adapter", "版本拒绝帧也透传未知字段");
    const exit = await client.waitExit();
    assert.equal(exit.code, 78, "版本不符 = 拒载退出码 78（EX_CONFIG 同族）");
  }

  // —— 基线：正常跑完拿结果 ——
  const baselineValue = await (async () => {
    const client = new HostClient().start({ auditFile: join_(work, "audit-baseline.jsonl") });
    await client.hello();
    const state = await client.send({ type: "begin", run: "r-baseline", code: CODE });
    const done = await driveToDone(client, "r-baseline", state);
    await client.end();
    return done.value;
  })();

  // —— (b) 快照拒载 + deliveries 重放 ——
  {
    // 拍快照（含 text 之后的 idle 点）：call 1 已交付
    const snap = await (async () => {
      const client = new HostClient().start({ auditFile });
      await client.hello();
      const state = await client.send({ type: "begin", run: "r-reject", code: CODE });
      const firstId = state.calls[0].id;
      await client.send({ type: "settle", run: "r-reject", callId: firstId, ok: true, value: { value: 42 } });
      await client.send({ type: "advance", run: "r-reject" });
      const snap = await client.send({ type: "snapshot", run: "r-reject" });
      await client.end();
      return snap;
    })();

    // 模拟新 djs 拒载：payload 翻一个字节，重算 sha256（完整性闸通过，djs 结构闸拒绝）
    const payload = Buffer.from(snap.payloadB64, "base64");
    payload[payload.length - 1] ^= 0xff;
    const tampered = {
      payloadB64: payload.toString("base64"),
      bytes: payload.length,
      sha256: createHash("sha256").update(payload).digest("hex"),
    };

    const client = new HostClient().start({ auditFile });
    await client.hello();
    const rejected = await client.send({ type: "loadSnapshot", run: "r-replay", ...tampered });
    assert.equal(rejected.type, "error");
    assert.equal(rejected.code, "snapshot_rejected", "djs 拒载映射为 snapshot_rejected");
    assert.equal(rejected.djsKind, "misuse", "阶段 0 实测：拒载 kind=misuse");

    // 重放：begin(code, {deliveries, output})——重放桩保证 text 不重记、工具零执行；
    // output 回灌已持久化的缓冲（否则窗口提交会把 run 文档里的 output 覆盖成空）。
    const replayState = await client.send({
      type: "begin", run: "r-replay", code: CODE, deliveries: snap.deliveries, output: snap.output,
    });
    assert.equal(replayState.type, "state");
    assert.equal(replayState.state, "idle");
    assert.equal(replayState.calls.length, 1);
    assert.equal(replayState.calls[0].id, snap.openCalls[0].id, "重放到同一 idle 点：下一个 call id 一致");
    assert.deepEqual(replayState.calls[0].args, [42], "重放后参数一致");
    assert.deepEqual(replayState.output, snap.output, "重放期间 text 是无副作用桩，不重记输出（缓冲回灌一次）");
    assert.equal(replayState.budget, undefined, "重放期间无预算违规");

    // 续跑（text 已经交过，重放桩之外不应再有新 text；第二个 call 结束即 done）
    const toolLog = [];
    const done = await driveToDone(client, "r-replay", replayState, { toolLog });
    assert.equal(done.state, "done");
    assert.deepEqual(done.value, baselineValue, "重放续跑结果与基线一致");
    assert.deepEqual(toolLog.map((t) => t.args), [[42]], "重放期间零新工具执行，续跑只执行新 call");
    // 基线里 text 在交付后执行；重放期间它是桩，续跑段也不会再执行——缓冲只有回灌的那一份
    assert.deepEqual(done.output, snap.output, "text 全程只出现一次（回灌的缓冲，重放不重复记）");
    assert.deepEqual(done.output.map((item) => item.text), ["got 42"]);
    await client.end();
  }

  // —— (c) 超限帧：读入前拒绝 ——
  {
    const client = new HostClient().start();
    await client.hello();
    client.writeOversizedPrefix(2 * 1024 * 1024); // 声明 2MB，不写 payload
    const exit = await client.waitExit();
    assert.notEqual(exit.code, 0, "超限帧必须杀掉宿主（不能读完 payload 妥协）");
  }

  return { name: "reject-replay", ok: true, budget: {} };
}

function join_(dir, file) {
  return `${dir}/${file}`.replaceAll("//", "/");
}
