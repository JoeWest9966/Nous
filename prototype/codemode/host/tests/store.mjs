// #161 阶段 3：`store` / `load` 的会话级 JSON store（票 §4.5、§5）。
// 判据：起始快照可见、写入只缓冲在 `{set,delete}` 里、大小限制是脚本可捕获的 RangeError、
// 成功才写（threw 不带 storeWrites）、`exit()` 保留写入、同一 run 重放产出同一批写入、
// fork-asOf 只看到 fork 点的值、恢复（loadSnapshot）靠 storeWrites 回灌已缓冲的写入。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";

const EMPTY = { set: {}, delete: [] };

const DOUBLE_CODE = `
  store("n", load("n") + 1);
  const a = await tools.double(load("n"));
  const b = await tools.double(a.value);
  return [load("n"), a.value, b.value];
`;

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. 成功：起始快照可见；写入批次 = 只含本轮碰过的 key；delete 先于 set
  {
    const state = await client.send({
      type: "begin",
      run: "r-store-ok",
      code: `
        const kept = load("old");
        store("n", { v: 1 });
        store("list", [1, 2]);
        store("gone", undefined);
        return [kept, load("gone"), load("n")];
      `,
      store: { old: "keep", gone: "x" },
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    // 返回值按 JSON 走：数组里的 undefined 变 null（与上游 `JSON.stringify` 一致）
    assert.deepEqual(state.value, ["keep", null, { v: 1 }]);
    assert.deepEqual(state.storeWrites, {
      set: { n: { v: 1 }, list: [1, 2] },
      delete: ["gone"],
    });
  }

  // 2. 大小限制：单值 256K 字符、总量 1MiB，都是脚本可捕获的 RangeError（store 没写进去）
  {
    const state = await client.send({
      type: "begin",
      run: "r-store-limits",
      code: `
        const errors = [];
        try { store("big", "x".repeat(300 * 1024)); } catch (e) { errors.push([e.name, /limit of 262144/.test(e.message)]); }
        try {
          for (let i = 0; i < 5; i++) store("k" + i, "y".repeat(240 * 1024));
        } catch (e) { errors.push([e.name, /store is full/.test(e.message)]); }
        return errors;
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.deepEqual(state.value, [["RangeError", true], ["RangeError", true]]);
    // 被拒的值不进批次；但之前成功的 k0..k3 留在缓冲里（脚本最终成功，它们该被提交）
    assert.ok(!("big" in state.storeWrites.set), "超限的单值不许写进去");
    assert.ok(!("k4" in state.storeWrites.set), "撞总量的那个 key 不许写进去");
    assert.deepEqual(Object.keys(state.storeWrites.set).sort(), ["k0", "k1", "k2", "k3"]);
  }

  // 3. 失败不写：脚本 threw 后 storeWrites 必须是空的（票 §5/§10.3）
  {
    const state = await client.send({
      type: "begin",
      run: "r-store-threw",
      code: 'store("k", 1); throw new Error("boom");',
    });
    assert.equal(state.state, "threw");
    assert.deepEqual(state.storeWrites, EMPTY, "失败执行不写 store");
    // 错误摘要里交代已做过的调用
    assert.equal(state.details.calls.length, 0);
  }

  // 4. exit() 是正常结束：写入与输出都保留（票 §6.3）
  {
    const state = await client.send({
      type: "begin",
      run: "r-store-exit",
      code: 'store("k", "kept"); text("before exit"); exit({ done: true });',
    });
    assert.equal(state.state, "done");
    assert.equal(state.exited, true);
    assert.deepEqual(state.value, { done: true });
    assert.deepEqual(state.storeWrites, { set: { k: "kept" }, delete: [] });
    assert.ok(JSON.stringify(state.result).includes("before exit"));
  }

  // 5. 重放（同一 run 的 begin+deliveries）：起始 store 相同 → 写入逐字相同，不是叠加
  {
    const a = new HostClient().start({ auditFile });
    await a.hello();
    let state = await a.send({
      type: "begin", run: "r-store-replay", code: DOUBLE_CODE, store: { n: 1 },
    });
    assert.equal(state.state, "idle");
    assert.deepEqual(state.storeWrites, { set: { n: 2 }, delete: [] }, "窗口里已经能看到缓冲写入");
    await a.send({ type: "settle", run: "r-store-replay", callId: state.calls[0].id, ok: true, value: { value: 4 } });
    state = await a.send({ type: "advance", run: "r-store-replay" });
    assert.equal(state.state, "idle");
    const snap = await a.send({ type: "snapshot", run: "r-store-replay" });
    assert.deepEqual(snap.storeWrites, { set: { n: 2 }, delete: [] });
    assert.ok(snap.deliveries.length >= 1);
    await a.end();

    const b = new HostClient().start({ auditFile });
    await b.hello();
    let replay = await b.send({
      type: "begin",
      run: "r-store-replay",
      code: DOUBLE_CODE,
      store: { n: 1 },
      deliveries: snap.deliveries,
    });
    assert.equal(replay.state, "idle", "重放到最后一个 idle 点");
    assert.equal(replay.calls.length, 1);
    await b.send({ type: "settle", run: "r-store-replay", callId: replay.calls[0].id, ok: true, value: { value: 8 } });
    replay = await b.send({ type: "advance", run: "r-store-replay" });
    assert.equal(replay.state, "done");
    assert.deepEqual(replay.value, [2, 4, 8], "重放里 load 看到的是同一份值（2，不是 3）");
    assert.deepEqual(replay.storeWrites, { set: { n: 2 }, delete: [] }, "重放产出同一批写入（幂等）");
    await b.end();
  }

  // 6. fork-asOf：两个 run 从同一份 as-of 快照出发，谁也不看谁的写入
  {
    const forked = new HostClient().start({ auditFile });
    await forked.hello();
    const a = await forked.send({
      type: "begin", run: "r-fork-a", code: 'const before = load("n"); store("n", 2); return before;', store: { n: 1 },
    });
    assert.deepEqual(a.value, 1);
    assert.deepEqual(a.storeWrites, { set: { n: 2 }, delete: [] });
    // 假定 durable 已把 A 的写入提交进 conversation store（n=2）。fork 用**它自己的**
    // as-of 快照点（n=1），不是当前值。
    const b = await forked.send({
      type: "begin", run: "r-fork-b", code: 'const before = load("n"); store("n", 3); return before;', store: { n: 1 },
    });
    assert.deepEqual(b.value, 1, "fork-asOf：看不到 fork 点之后的写入");
    assert.deepEqual(b.storeWrites, { set: { n: 3 }, delete: [] });
    await forked.end();
  }

  // 7. 恢复（loadSnapshot）：已缓冲的写入靠 storeWrites 回灌，否则恢复后 load 看不到
  {
    const code = 'store("k", "v"); const a = await tools.double(1); return [load("k"), a.value];';
    const a = new HostClient().start({ auditFile });
    await a.hello();
    let state = await a.send({ type: "begin", run: "r-store-restore", code, store: {} });
    assert.equal(state.state, "idle");
    const snap = await a.send({ type: "snapshot", run: "r-store-restore" });
    await a.end();

    const b = new HostClient().start({ auditFile });
    await b.hello();
    state = await b.send({
      type: "loadSnapshot", run: "r-store-restore",
      payloadB64: snap.payloadB64, sha256: snap.sha256, bytes: snap.bytes,
      output: snap.output,
      store: {},
      storeWrites: snap.storeWrites,
      code,
    });
    assert.equal(state.type, "state", JSON.stringify(state));
    assert.equal(state.state, "idle");
    await b.send({ type: "settle", run: "r-store-restore", callId: state.calls[0].id, ok: true, value: { value: 2 } });
    const done = await b.send({ type: "advance", run: "r-store-restore" });
    assert.equal(done.state, "done");
    assert.deepEqual(done.value, ["v", 2], "恢复后 load 看得到快照前缓冲的写入");
    assert.deepEqual(done.storeWrites, { set: { k: "v" }, delete: [] });
    await b.end();
  }

  await client.end();
  return { name: "store", ok: true, checks: ["success", "limits", "failure-no-write", "exit", "replay", "fork-asOf", "restore"] };
}
