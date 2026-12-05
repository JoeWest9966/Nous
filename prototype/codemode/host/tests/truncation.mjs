// #161 阶段 4（p4b）：输出截断的细项（票 §4.8 / §8）。
// 三类上限各有边界：脚本自己的 `max_output_tokens`（字符/4）、Harness 的
// `outputLimits.maxBytes`（同样折成字符预算）与 `outputLimits.maxLines`。判据钉住：
//   - 刚好在预算内 → **不截断**、不写文件、没有 warning；
//   - 超一个字符/一行 → 截断（首 + 尾），warning 说清原始 token 数与总行数；
//   - 完整输出落固定文件名 `output.txt`（同一 outputDir 覆写，不追加），内容是
//     截断**之前**的完整排版文本；`state.fullOutputPath` 与 `details.fullOutputPath` 同步；
//   - `max_output_tokens: 0` → 只留 warning，仍写文件（不崩、不静默丢）；
//   - 没有文件能力 → 如实写「无法保存」，不给路径。
import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { HostClient } from "./driver.mjs";

function textOf(state) {
  return state.result.map((item) => item.type === "text" ? item.text : "").join("\n");
}

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  const ready = await client.hello();
  assert.deepEqual(ready.outputLimits, { maxBytes: 4 * 1024 * 1024, maxLines: 100_000 }, "hello 自报 Harness 输出上限");

  // 1. token 预算的边界：刚好 400 字符（100 token）不截断，多一个字符就截断
  {
    const exact = await client.send({
      type: "begin",
      run: "r-trunc-exact",
      outputDir: join(work, "trunc-exact"),
      code: `// @options: {"max_output_tokens": 100}\ntext("A".repeat(400));`,
    });
    assert.equal(exact.state, "done", JSON.stringify(exact));
    assert.equal(exact.fullOutputPath, undefined, "预算内不写完整输出文件");
    assert.equal(textOf(exact).includes("Warning: truncated output"), false);
    assert.ok(textOf(exact).includes("A".repeat(400)), "400 字符原样在结果里");

    const over = await client.send({
      type: "begin",
      run: "r-trunc-over",
      outputDir: join(work, "trunc-over"),
      code: `// @options: {"max_output_tokens": 100}\ntext("A".repeat(401));`,
    });
    const rendered = textOf(over);
    assert.ok(rendered.includes("Warning: truncated output (original token count: 101)"), rendered);
    assert.ok(rendered.includes("Total output lines: 1"), rendered);
    assert.equal(rendered.includes("A".repeat(401)), false, "超一个字符就不能原样给");
    assert.equal(over.fullOutputPath, join(work, "trunc-over", "output.txt"));
    assert.equal(readFileSync(over.fullOutputPath, "utf8"), "A".repeat(401), "文件里是完整原文");
  }

  // 2. 行数上限的边界（outputLimits.maxLines）：10 行不截断，11 行截断成首 4 + 尾 5
  {
    const linesCode = (count) => `text(Array.from({ length: ${count} }, (_, i) => "line-" + String(i + 1).padStart(2, "0")).join("\\n"));`;
    const exact = await client.send({
      type: "begin",
      run: "r-trunc-lines-exact",
      outputLimits: { maxLines: 10 },
      outputDir: join(work, "trunc-lines-exact"),
      code: linesCode(10),
    });
    assert.equal(exact.state, "done", JSON.stringify(exact));
    assert.equal(textOf(exact).includes("Warning: truncated output"), false, "10 行刚好在上限内");
    assert.equal(exact.fullOutputPath, undefined);

    const over = await client.send({
      type: "begin",
      run: "r-trunc-lines-over",
      outputLimits: { maxLines: 10 },
      outputDir: join(work, "trunc-lines-over"),
      code: linesCode(11),
    });
    const rendered = textOf(over);
    assert.ok(rendered.includes("Warning: truncated output"), rendered);
    assert.ok(rendered.includes("line-01") && rendered.includes("line-11"), "首尾都保留");
    assert.equal(rendered.includes("line-05"), false, `中间行被截：${rendered}`);
    assert.equal(rendered.includes("line-06"), false, `中间行被截：${rendered}`);
    assert.ok(rendered.includes("tokens truncated"), rendered);
    const full = readFileSync(over.fullOutputPath, "utf8");
    assert.equal(full.split("\n").length, 11, "完整文件里 11 行都在");
    assert.ok(full.includes("line-05") && full.includes("line-06"));

    // 极限：上限 1 行时保尾（首 0 行也不崩，不越上限行数）
    const single = await client.send({
      type: "begin",
      run: "r-trunc-lines-one",
      outputLimits: { maxLines: 1 },
      outputDir: join(work, "trunc-lines-one"),
      code: 'text("first\\nsecond");',
    });
    const oneRendered = textOf(single);
    assert.ok(oneRendered.includes("Warning: truncated output"), oneRendered);
    assert.ok(oneRendered.includes("second"), oneRendered);
    assert.equal(oneRendered.includes("first"), false, "1 行上限时只留尾");
  }

  // 3. 字节上限（outputLimits.maxBytes）：折成字符预算，独立于 token 预算生效
  {
    const state = await client.send({
      type: "begin",
      run: "r-trunc-bytes",
      outputLimits: { maxBytes: 400 },
      outputDir: join(work, "trunc-bytes"),
      code: 'text("H" + "M".repeat(298) + "T");',
    });
    const rendered = textOf(state);
    assert.ok(rendered.includes("Warning: truncated output (original token count: 75)"), rendered);
    assert.ok(rendered.startsWith("Script completed"), rendered);
    assert.ok(rendered.includes("[Full output:"), rendered);
    assert.equal(readFileSync(state.fullOutputPath, "utf8"), `H${"M".repeat(298)}T`);
  }

  // 4. max_output_tokens: 0 → 只留 warning，仍写完整文件（不崩、不静默丢）
  {
    const body = "Z".repeat(300);
    const state = await client.send({
      type: "begin",
      run: "r-trunc-zero",
      outputDir: join(work, "trunc-zero"),
      code: `// @options: {"max_output_tokens": 0}\ntext("${body}");`,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    const rendered = textOf(state);
    assert.ok(rendered.includes("Warning: truncated output (original token count: 75)"), rendered);
    assert.ok(rendered.includes("75 tokens truncated"), rendered);
    assert.ok(rendered.includes("[Full output:"), rendered);
    assert.equal(readFileSync(state.fullOutputPath, "utf8"), body);
  }

  // 5. 完整输出文件的内容 = 截断前的完整排版文本（含 text 序号、console 块与 return 值）
  {
    const state = await client.send({
      type: "begin",
      run: "r-trunc-layout",
      outputDir: join(work, "trunc-layout"),
      code: `// @options: {"max_output_tokens": 1}\ntext("first"); console.log("c"); return "last";`,
    });
    const expected = [
      "==> text 1/2 <==\nfirst",
      "==> text 2/2 <==\nlast",
      "<console_output>\nc\n</console_output>",
    ].join("\n");
    assert.equal(readFileSync(state.fullOutputPath, "utf8"), expected, "文件是完整排版文本，不是原始碎片");
    assert.equal(state.details.fullOutputPath, state.fullOutputPath);
  }

  // 6. 固定文件名：同一 outputDir 的第二次截断覆写 output.txt（不追加、不留第二份）
  {
    const dir = join(work, "trunc-fixed");
    const first = await client.send({
      type: "begin",
      run: "r-trunc-fixed-1",
      outputDir: dir,
      code: `// @options: {"max_output_tokens": 1}\ntext("first-run");`,
    });
    const second = await client.send({
      type: "begin",
      run: "r-trunc-fixed-2",
      outputDir: dir,
      code: `// @options: {"max_output_tokens": 1}\ntext("second-run");`,
    });
    assert.equal(first.fullOutputPath, second.fullOutputPath, "固定文件名，崩溃重跑覆写而不是新增");
    assert.deepEqual(readdirSync(dir), ["output.txt"]);
    assert.equal(readFileSync(second.fullOutputPath, "utf8"), "second-run");
    assert.equal(existsSync(first.fullOutputPath), true);
  }

  // 7. 没有文件能力：截断照旧，如实写「无法保存」，不给路径
  {
    const state = await client.send({
      type: "begin",
      run: "r-trunc-nofiles",
      capabilities: { outputFiles: false },
      outputLimits: { maxLines: 2 },
      code: 'text("a\\nb\\nc\\nd");',
    });
    const rendered = textOf(state);
    assert.ok(rendered.includes("Warning: truncated output"), rendered);
    assert.ok(rendered.includes("[Could not save the full output: no execution environment"), rendered);
    assert.equal(state.fullOutputPath, undefined);
  }

  // 8. 非法 outputLimits：明确拒绝（不静默取默认值）
  {
    const response = await client.send({
      type: "begin",
      run: "r-trunc-bad-limits",
      outputLimits: { maxLines: 0 },
      code: "return 1;",
    });
    assert.equal(response.type, "error");
    assert.equal(response.code, "bad_limits");
    assert.match(response.message, /maxLines/);
  }

  await client.end();
  return {
    name: "truncation",
    ok: true,
    checks: [
      "token-boundary-exact",
      "line-boundary",
      "byte-limit",
      "zero-budget",
      "full-file-layout",
      "fixed-file-name",
      "no-files-honest",
      "bad-limits",
    ],
  };
}
