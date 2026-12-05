// #161 阶段 3：`// @options:` 首行（票 §4.4）。
// 判据：合法字段进 state（maxOutputTokens/timeoutMs/deadline）；解析错误、未知字段、
// 空脚本、options 不在首行、只有 options 没有代码，全部是 `bad_options`（在起沙箱之前）；
// `timeout_ms` 真的变成这次 run 的 deadline（死循环在 120ms 被打断，而不是 30s）。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";
import { parseCodemodeSource } from "../source.mjs";

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. 合法：两个字段都进 state；deadline = startedAt + 生效预算（timeout 与预算取小）
  {
    const code = '// @options: {"max_output_tokens": 40, "timeout_ms": 5000}\nreturn "ok";';
    const state = await client.send({
      type: "begin", run: "r-opt-ok", code, startedAt: 1700000000000, seed: 7,
    });
    assert.equal(state.type, "state", JSON.stringify(state));
    assert.equal(state.state, "done");
    assert.deepEqual(state.options, { maxOutputTokens: 40, timeoutMs: 5000 });
    assert.equal(state.deadline, 1700000005000, "deadline = startedAt + 生效预算（给驱动方持久化）");
    assert.equal(state.value, "ok");
    // 截断预算也要生效：40 token 对短输出不截断
    assert.ok(!JSON.stringify(state.result).includes("truncated"));
  }

  // 1b. timeout_ms 比宿主兜底预算大：生效的是较小的 budgets.deadlineMs（30s）
  {
    const state = await client.send({
      type: "begin",
      run: "r-opt-min",
      code: '// @options: {"timeout_ms": 60000}\nreturn 1;',
      startedAt: 1700000000000,
    });
    assert.equal(state.options.timeoutMs, 60000);
    assert.equal(state.deadline, 1700000030000, "deadline 不许比实际生效的预算宽");
  }

  // 2. 没有 options 行：默认值（不猜、不报错）
  {
    const state = await client.send({ type: "begin", run: "r-opt-none", code: 'return 1;' });
    assert.equal(state.state, "done");
    assert.deepEqual(state.options, { maxOutputTokens: 10_000, timeoutMs: null });
  }

  // 3. 解析错误一族：全部 bad_options（先于沙箱）
  const bad = [
    {
      name: "unknown-field",
      code: '// @options: {"max_output_tokens": 10, "nope": 1}\nreturn 1;',
      match: /only supports .*got `nope`/,
    },
    {
      name: "bad-json",
      code: '// @options: {"max_output_tokens": 10,,}\nreturn 1;',
      match: /must be valid JSON/,
    },
    {
      name: "not-object",
      code: '// @options: [1,2]\nreturn 1;',
      match: /must be a JSON object/,
    },
    {
      name: "empty-options",
      code: "// @options:\nreturn 1;",
      match: /must be a JSON object/,
    },
    {
      name: "token-negative",
      code: '// @options: {"max_output_tokens": -1}\nreturn 1;',
      match: /`max_output_tokens` must be a non-negative safe integer/,
    },
    {
      name: "token-float",
      code: '// @options: {"max_output_tokens": 1.5}\nreturn 1;',
      match: /`max_output_tokens` must be a non-negative safe integer/,
    },
    {
      name: "timeout-zero",
      code: '// @options: {"timeout_ms": 0}\nreturn 1;',
      match: /`timeout_ms` must be a positive integer/,
    },
    {
      name: "timeout-overflow",
      code: '// @options: {"timeout_ms": 2147483648}\nreturn 1;',
      match: /`timeout_ms` must be a positive integer/,
    },
    {
      name: "options-not-first",
      code: 'const a = 1;\n// @options: {"timeout_ms": 10}\nreturn a;',
      match: /must be the first line of the input; found one on line 2/,
    },
    {
      name: "options-without-code",
      code: '// @options: {"timeout_ms": 10}',
      match: /must be followed by JavaScript source/,
    },
    {
      name: "empty-script",
      code: "   \n  \t",
      match: /Expected JavaScript source text \(non-empty\)/,
    },
  ];
  for (const [index, item] of bad.entries()) {
    const state = await client.send({ type: "begin", run: `r-opt-bad-${index}`, code: item.code });
    assert.equal(state.type, "error", `${item.name}: 应该是 error 帧，实际 ${JSON.stringify(state)}`);
    assert.equal(state.code, "bad_options", `${item.name}: ${state.message}`);
    assert.match(state.message, item.match, `${item.name}: 错误文案要与上游一致`);
  }

  // 4. `timeout_ms` 变成真 deadline：死循环在 120ms 被打断（预算给到 60s / 大 fuel）
  {
    const state = await client.send({
      type: "begin",
      run: "r-opt-timeout",
      code: '// @options: {"timeout_ms": 120}\nwhile (true) { }',
      budgets: { deadlineMs: 60_000, maxFuel: 500_000_000, fuelSlice: 10_000 },
    });
    assert.equal(state.type, "error", JSON.stringify(state));
    assert.equal(state.code, "budget_deadline", `timeout_ms 必须打断死循环：${state.message}`);
  }

  await client.end();

  // 5. 纯函数判据：CRLF 首行、首行前有空白也算 options 行（上游一致）
  {
    const parsed = parseCodemodeSource('  // @options: {"max_output_tokens": 1}\r\nreturn 2;');
    assert.deepEqual(parsed.options, { maxOutputTokens: 1 });
    assert.equal(parsed.code, "\nreturn 2;");
  }

  // 6. 空输入直接抛（不是静默空脚本）
  assert.throws(() => parseCodemodeSource(""), /non-empty/);
  return { name: "options", ok: true, checks: ["max_output_tokens", "timeout_ms", "bad_options-rules", "deadline"] };
}
