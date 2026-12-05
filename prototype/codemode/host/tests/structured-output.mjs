// #161 阶段 3：nested 工具结果 → 脚本 outcome 的 `structuredOutput` 特例（票 §4.2、§4.8）。
// 判据：声明了 structuredOutputSchema 的工具（`structured:true`）**错误结果带值时 resolve**
// （bash 非零退出带 {output, exitCode} 是脚本该读的值）；没声明的工具错误一律 reject
// （message 取文本输出，否则 error 级 diagnostics）；reject 的 Error 上挂 structuredOutput；
// 结果行如实标 error（即使脚本读到了值）。顺带钉住阶段 1a 的坑：settle 帧用
// `{message}` 对象也必须让脚本读到原 message（djs 对对象值只给 "[object Object]"）。
import assert from "node:assert/strict";
import { HostClient, driveNested } from "./driver.mjs";
import { outcomeOf, settleFrame } from "../outcome.mjs";

const TOOLS = [
  { name: "bash", description: "Run a shell command", structured: true },
  { name: "fail", description: "A schema-less tool that can fail" },
  { name: "echo", description: "Resolve with its argument" },
];

const FAIL_TEXT = {
  isError: true,
  structuredOutput: "tool boom",
  diagnostics: [{ severity: "error", message: "boom diagnostic" }],
};

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. structured 工具 + 错误结果带值：resolve（bash 非零退出），行是 error
  {
    let state = await client.send({
      type: "begin",
      run: "r-so-bash",
      code: "const r = await tools.bash({ cmd: 'false' }); return r;",
      tools: TOOLS,
    });
    assert.equal(state.state, "idle");
    assert.equal(state.calls[0].structured, true);
    const done = await driveNested(client, "r-so-bash", state, {
      nested: () => ({
        isError: true,
        structuredOutput: { output: "oops", exitCode: 3 },
        diagnostics: [{ severity: "error", message: "exit 3" }],
      }),
    });
    assert.equal(done.state, "done", JSON.stringify(done));
    assert.deepEqual(done.value, { output: "oops", exitCode: 3 }, "错误结果带值 → 脚本读到值，不是 reject");
    assert.equal(done.details.calls[0].status, "error", "结果行仍是 error（工具确实失败了）");
    assert.ok(JSON.stringify(done.details.calls[0].error).includes("exitCode"), JSON.stringify(done.details.calls[0]));
  }

  // 2. 无 schema 工具错误：reject，message 取文本输出（不是 diagnostics）
  {
    const state = await client.send({
      type: "begin",
      run: "r-so-reject",
      code: `
        try { await tools.fail({}); return "resolved"; }
        catch (e) { return [e.message, e.structuredOutput]; }
      `,
      tools: TOOLS,
    });
    const done = await driveNested(client, "r-so-reject", state, { nested: () => FAIL_TEXT });
    assert.equal(done.state, "done");
    assert.equal(done.value[0], "tool boom", "错误 message = 工具的文本输出");
    assert.equal(done.value[1], "tool boom", "reject 的 Error 上挂 structuredOutput（上游 properties）");
    assert.equal(done.details.calls[0].status, "error");
  }

  // 3. 无 schema 工具错误且没有文本：message 退到 error 级 diagnostics
  {
    const state = await client.send({
      type: "begin",
      run: "r-so-diagnostics",
      code: 'try { await tools.fail({}); } catch (e) { return e.message; }',
      tools: TOOLS,
    });
    const done = await driveNested(client, "r-so-diagnostics", state, {
      nested: () => ({
        isError: true,
        structuredOutput: { output: [{ type: "image", data: "AA==", mimeType: "image/png" }] },
        diagnostics: [
          { severity: "error", message: "real problem" },
          { severity: "warn", message: "not the message" },
        ],
      }),
    });
    assert.equal(done.state, "done");
    assert.equal(done.value, "real problem");
  }

  // 4. structured 工具错误但没有值：reject，message 用 diagnostics，没有 structuredOutput 属性
  {
    const state = await client.send({
      type: "begin",
      run: "r-so-structured-no-value",
      code: `
        try { await tools.bash({ cmd: "x" }); return "resolved"; }
        catch (e) { return [e.message, "structuredOutput" in e]; }
      `,
      tools: TOOLS,
    });
    const done = await driveNested(client, "r-so-structured-no-value", state, {
      nested: () => ({ isError: true, diagnostics: [{ severity: "error", message: "spawn failed" }] }),
    });
    assert.deepEqual(done.value, ["spawn failed", false]);
  }

  // 5. 成功的结果：structured 给值，无 schema 给文本（image block 丢掉）
  {
    const state = await client.send({
      type: "begin",
      run: "r-so-ok",
      code: `
        const bash = await tools.bash({ cmd: "true" });
        const blocks = await tools.echo({ v: 3 });
        const object = await tools.echo({ v: 4 });
        return [bash, blocks, object];
      `,
      tools: TOOLS,
    });
    const done = await driveNested(client, "r-so-ok", state, {
      nested: (call) =>
        call.name === "bash"
          ? { isError: false, structuredOutput: { output: "ok", exitCode: 0 } }
          : call.args[0].v === 3
            ? {
                isError: false,
                structuredOutput: [
                  { type: "text", text: "line a" },
                  { type: "image", data: "AA==", mimeType: "image/png" },
                  { type: "text", text: "line b" },
                ],
              }
            : // 无 schema 工具拿到对象值：按文本输出折叠（对象没有 text block → ""，上游同形）
              { isError: false, structuredOutput: { value: 4 } },
    });
    assert.equal(done.state, "done");
    assert.deepEqual(done.value, [{ output: "ok", exitCode: 0 }, "line a\nline b", ""]);
    assert.equal(done.details.calls[0].status, "ok", "成功结果的行不是 error");
  }

  // 6. 阶段 1a 坑：settle 帧的 `{message}` 对象必须让脚本读到原 message
  {
    const state = await client.send({
      type: "begin",
      run: "r-so-message-object",
      code: 'try { await tools.fail({}); } catch (e) { return [e.message, e.name]; }',
      tools: TOOLS,
    });
    await client.send({
      type: "settle", run: "r-so-message-object", callId: state.calls[0].id,
      ok: false, value: { message: "no tool", code: "E_NO_TOOL" },
    });
    const done = await client.send({ type: "advance", run: "r-so-message-object" });
    assert.equal(done.state, "done");
    assert.deepEqual(done.value, ["no tool", "Error"], "对象值也要给对 message（djs 只给 [object Object]）");
    // 自有属性也带过去（上游 properties 的同一语义）
    const props = await client.send({
      type: "begin",
      run: "r-so-properties",
      code: 'try { await tools.fail({}); } catch (e) { return [e.message, e.code, e.structuredOutput]; }',
      tools: TOOLS,
    });
    await client.send({
      type: "settle", run: "r-so-properties", callId: props.calls[0].id,
      ok: false, value: "failed", properties: { code: "E_X", structuredOutput: { exitCode: 1 } },
    });
    const withProps = await client.send({ type: "advance", run: "r-so-properties" });
    assert.deepEqual(withProps.value, ["failed", "E_X", { exitCode: 1 }]);
  }

  await client.end();

  // 7. 纯函数判据：settleFrame 的形状（message 与 properties 分开）
  {
    const rejected = outcomeOf("fail", false, FAIL_TEXT);
    assert.deepEqual(rejected, { ok: false, message: "tool boom", properties: { structuredOutput: "tool boom" } });
    assert.deepEqual(settleFrame(rejected), {
      ok: false,
      value: "tool boom",
      properties: { structuredOutput: "tool boom" },
    });
    assert.deepEqual(settleFrame({ ok: true, value: 1 }), { ok: true, value: 1 });
  }

  return {
    name: "structured-output",
    ok: true,
    checks: ["structured-error-resolves", "schemaless-rejects", "diagnostics-fallback", "structured-no-value", "success-shapes", "message-object"],
  };
}
