// #161 2a：脚本 `exit()` 是宿主函数（djs RunExit）——不可捕获的正常提前结束。
// 判据：run 以 done + exited 收尾；value 是 exit 的值；未 await 的 open call 进 dropped，
// 宿主仍然从不执行工具（驱动方台账只记它被登记过、没有被 settle）。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  const code = `
    const first = await tools.double(21);
    const pending = tools.double(99);
    exit({ stopped: true, first: first.value });
    return "not reached";
  `;
  let state = await client.send({ type: "begin", run: "r-exit", code });
  assert.equal(state.type, "state");
  assert.equal(state.state, "idle", "先停在第一个 await 上");
  assert.equal(state.calls.length, 1);

  const first = state.calls[0];
  await client.send({
    type: "settle", run: "r-exit", callId: first.id, ok: true,
    value: { value: first.args[0] * 2 },
  });

  // advance 执行到 exit：run 是 done（不是 threw），djs 把未 await 的调用放进 dropped。
  state = await client.send({ type: "advance", run: "r-exit" });
  assert.equal(state.type, "state");
  assert.equal(state.state, "done");
  assert.equal(state.exited, true, "done 必须标明来自 exit()");
  assert.deepEqual(state.value, { stopped: true, first: 42 });
  assert.equal(state.dropped.length, 1, "未 await 的 open call 进 dropped，不是失败");
  assert.notEqual(state.dropped[0], first.id, "被 dropped 的是第二个调用，不是已交付的那个");

  await client.end();
  return {
    name: "exit",
    ok: true,
    checks: { exited: true, dropped: state.dropped.length },
    budget: { fuelUsed: state.fuelUsed, heapBytes: state.heapBytes, outputBytes: state.outputBytes },
  };
}
