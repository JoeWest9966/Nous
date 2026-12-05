// #161 阶段 4：§10.1 上游差分的**脚本错误族**（throw / syntax / stalled）。
//
// 判据（与上游 `packages/codemode` 同形）：
// - 脚本 `throw` → `state:threw`，`error.kind=threw` + 原 message；缓冲 output 保留；
//   **已完成 calls 的摘要**在 `result` 文本与 `details.calls` 里（工具副作用不撤销）。
// - 语法错误 → `begin` 直接回 `engine_syntax`（fatal），run 不留在宿主表里
//   （后续帧是 `unknown_run`，不是半个沙箱）。
// - 永不 settle 的 Promise（顶层 `await new Promise(() => {})`）→ `engine_stalled`
//   （fatal），不是挂死宿主。
// - `Promise.reject` 逃出顶层 → 与 throw 同一结局（threw），不是 host 错误。
// - 嵌套工具错误（非 structured 工具 reject）已在 structured-output.mjs 判；这里补
//   「失败之后脚本继续跑」的对照：错误是脚本可捕获的，不是宿主的。
import assert from "node:assert/strict";
import { HostClient, settleNested } from "./driver.mjs";

const TOOLS = [
  { name: "double", description: "Double a number" },
  { name: "fail", description: "Always fails" },
];

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. throw：threw + 原 message + output 保留 + 已完成 calls 的摘要
  {
    const state = await client.send({
      type: "begin",
      run: "r-throw",
      code: 'const a = await tools.double(21);\ntext("after-call");\nthrow new Error("boom");',
      tools: TOOLS,
    });
    assert.equal(state.state, "idle", JSON.stringify(state));
    await settleNested(client, "r-throw", state.calls[0], { structuredOutput: 42 });
    const threw = await client.send({ type: "advance", run: "r-throw" });
    assert.equal(threw.type, "state", JSON.stringify(threw));
    assert.equal(threw.state, "threw", "脚本 throw 是 threw（脚本级结局，不是宿主错误）");
    assert.equal(threw.error.kind, "threw");
    assert.match(threw.error.message, /boom/);
    assert.deepEqual(
      threw.output.map((item) => item.text),
      ["after-call"],
      "throw 之前的缓冲 output 不丢",
    );
    assert.deepEqual(threw.dropped, [], "没有未 await 的调用");
    const summary = threw.result.map((part) => part.text).join("\n");
    assert.match(summary, /Script failed/, "结果文本是上游的失败排版");
    assert.match(summary, /Tool calls made before the failure \(they are not undone\): double \(ok\)/,
      "失败前已完成的调用要在结果里点名（副作用不撤销）：" + summary);
    assert.deepEqual(threw.details.calls, [
      { id: 1, name: "double", args: "[21]", status: "ok" },
    ], "details.calls 是已完成调用的台账");
    // 再推进一次：threw 之后不许再跑（不是可续跑的 idle）
    const again = await client.send({ type: "advance", run: "r-throw" });
    assert.equal(again.type, "error");
    assert.equal(again.code, "engine_misuse", "threw 的 run 不能再推进");
  }

  // 2. 语法错误：begin 就拒（fatal），run 不留在表里
  {
    const begin = await client.send({ type: "begin", run: "r-syntax", code: "const = ;", tools: TOOLS });
    assert.equal(begin.type, "error", JSON.stringify(begin));
    assert.equal(begin.code, "engine_syntax", `语法错误码：${JSON.stringify(begin)}`);
    assert.equal(begin.fatal, true, "语法错误是 fatal（这个 run 没有可恢复的东西）");
    assert.match(begin.message, /SyntaxError/);
    const after = await client.send({ type: "advance", run: "r-syntax" });
    assert.equal(after.code, "unknown_run", "拒掉的 run 不能留下半个沙箱");
  }

  // 3. 永不 settle 的 Promise（顶层 await）：engine_stalled，不挂死宿主
  {
    const begin = await client.send({
      type: "begin",
      run: "r-stalled",
      code: "await new Promise(() => {});\nreturn 1;",
      tools: TOOLS,
    });
    assert.equal(begin.type, "error", JSON.stringify(begin));
    assert.equal(begin.code, "engine_stalled", `stalled 错误码：${JSON.stringify(begin)}`);
    assert.match(begin.message, /never settle/);
    const after = await client.send({ type: "advance", run: "r-stalled" });
    assert.equal(after.code, "unknown_run", "stalled 的沙箱被销毁（票 §8：trap 后不复用）");
  }

  // 4. Promise.reject 逃出顶层：与 throw 同结局
  {
    const begin = await client.send({
      type: "begin",
      run: "r-reject",
      code: "return Promise.reject(new Error('rejected'));",
      tools: TOOLS,
    });
    assert.equal(begin.type, "state", JSON.stringify(begin));
    assert.equal(begin.state, "threw", "未捕获的 rejection 走 threw");
    assert.equal(begin.error.kind, "threw");
    assert.match(begin.error.message, /rejected/);
  }

  // 5. 嵌套工具错误可被脚本捕获，脚本继续跑（错误是脚本语义，不是宿主死亡）
  {
    const state = await client.send({
      type: "begin",
      run: "r-catch",
      code: `
        let caught = null;
        try { await tools.fail({}); } catch (e) { caught = e.message; }
        const ok = await tools.double(21);
        return [caught, ok];
      `,
      tools: TOOLS,
    });
    assert.equal(state.state, "idle");
    let settled = 0;
    let next = state;
    while (next.state !== "done" && next.state !== "threw" && next.type === "state") {
      for (const call of next.calls) {
        settled += 1;
        // 无 schema 工具：脚本读到的是文本输出（见 outcome.mjs）
        await settleNested(client, "r-catch", call, call.fn === "tools.fail"
          ? { isError: true, structuredOutput: "tool boom", diagnostics: [{ severity: "error", message: "tool boom" }] }
          : { structuredOutput: "42" });
      }
      next = await client.send({ type: "advance", run: "r-catch" });
    }
    assert.equal(next.state, "done", JSON.stringify(next));
    assert.equal(settled, 2, "两次调用各结算一次");
    assert.deepEqual(next.value, ["tool boom", "42"], "工具错误照样 reject 给脚本，脚本能接住继续跑");
    assert.deepEqual(
      next.details.calls.map((row) => row.status),
      ["error", "ok"],
      "结果行如实标 error/ok",
    );
  }

  await client.end();
  return {
    name: "errors",
    ok: true,
    checks: ["throw", "syntax", "stalled", "rejected-promise", "catchable-tool-error"],
  };
}
