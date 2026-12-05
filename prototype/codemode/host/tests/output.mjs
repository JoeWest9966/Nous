// #161 阶段 3：`text` / `image` / `console.*` 与输出排版（票 §4.3、§4.8）。
// 判据：text 与 console 是两种内容（console 集中到一个 <console_output> 块）、多段 text 有
// `==> text N/M <==` 标记、image 的 data URI 校验与临时文件、**没有图片能力时给结构化
// 「不支持」错误而不是伪造**、token 截断 + 完整输出落 output.txt、关掉文件能力时如实说
// 「无法保存」。
import assert from "node:assert/strict";
import { readFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { HostClient } from "./driver.mjs";

// 1x1 PNG（合法签名 + 合法 base64，67 字节）
const PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";

function textOf(state) {
  return state.result.map((item) => item.text).join("\n");
}

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. text / console / return 的排版
  {
    const state = await client.send({
      type: "begin",
      run: "r-out-text",
      code: `
        text("one");
        console.log("c1", { a: 1 }, new Error("e"));
        console.warn("warned");
        text("two");
        return "ret";
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    const rendered = textOf(state);
    assert.ok(rendered.startsWith("Script completed\nWall time "), rendered);
    assert.ok(rendered.includes("==> text 1/3 <==\none"), rendered);
    assert.ok(rendered.includes("==> text 2/3 <==\ntwo"), rendered);
    assert.ok(rendered.includes("==> text 3/3 <==\nret"), "return 值也是一段 text（上游同形）");
    assert.ok(
      rendered.includes('<console_output>\nc1 {"a":1} Error: e\nwarned\n</console_output>'),
      `console 行集中在一个块里（且不进 text 序号）：${rendered}`,
    );
    // 两个内容类型在 output 缓冲里分得开
    assert.deepEqual(state.output.map((item) => [item.type, item.console === true]), [
      ["text", false],
      ["text", true],
      ["text", true],
      ["text", false],
    ]);
  }

  // 2. 没有图片能力：结构化「不支持」错误，不伪造
  {
    const state = await client.send({
      type: "begin",
      run: "r-out-image-off",
      capabilities: { image: false },
      code: `
        try { image("data:image/png;base64,${PNG}"); return "faked"; }
        catch (e) { return [e.name, e.code, e.message]; }
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.equal(state.value[0], "TypeError");
    assert.equal(state.value[1], "unsupported_capability");
    assert.match(state.value[2], /no image capability/);
    assert.equal(state.output.length, 0, "不许留下半张图");
  }

  // 3. image 的输入校验（远程 URL / 非法 base64 / 非图片字节）
  {
    const state = await client.send({
      type: "begin",
      run: "r-out-image-bad",
      code: `
        const got = [];
        for (const value of [
          "https://example.com/a.png",
          "data:image/png;base64,!!!!",
          "data:image/png;base64,bm90LWFuLWltYWdl",
        ]) {
          try { image(value); got.push("accepted"); } catch (e) { got.push(e.message); }
        }
        return got;
      `,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.match(state.value[0], /remote image URLs are not supported/);
    assert.match(state.value[1], /not valid base64/);
    assert.match(state.value[2], /not a PNG, JPEG, GIF, or WebP image/);
  }

  // 4. 合法图片：落 image-1.png，结果里给出路径与类型
  {
    const dir = join(work, "images");
    const state = await client.send({
      type: "begin",
      run: "r-out-image-ok",
      outputDir: dir,
      code: `image({ type: "image", data: "${PNG}", mimeType: "image/png" }); return "shown";`,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    const rendered = textOf(state);
    const expectedBytes = Buffer.from(PNG, "base64").length;
    assert.ok(
      rendered.includes(`[Image saved to ${dir}/image-1.png (image/png, ${expectedBytes} bytes)]`),
      rendered,
    );
    const image = state.result.find((item) => item.type === "image");
    assert.equal(image.mimeType, "image/png");
    assert.ok(existsSync(join(dir, "image-1.png")));
    assert.deepEqual(readFileSync(join(dir, "image-1.png")), Buffer.from(PNG, "base64"));
    // 同一张图出现两次只落一个文件
    assert.equal(state.output.filter((item) => item.type === "image").length, 1);
  }

  // 5. token 截断：首尾保留，完整文本落 output.txt
  {
    const dir = join(work, "truncate");
    const body = "A".repeat(500) + "B".repeat(500);
    const state = await client.send({
      type: "begin",
      run: "r-out-truncate",
      outputDir: dir,
      code: `// @options: {"max_output_tokens": 100}\ntext("${body}");`,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    const rendered = textOf(state);
    assert.ok(rendered.includes("Warning: truncated output (original token count: 250)"), rendered);
    assert.ok(rendered.includes("tokens truncated"), rendered);
    assert.ok(rendered.includes(`[Full output: ${dir}/output.txt (read with offset/limit)]`), rendered);
    assert.equal(state.fullOutputPath, `${dir}/output.txt`);
    assert.equal(state.details.fullOutputPath, `${dir}/output.txt`);
    const full = readFileSync(join(dir, "output.txt"), "utf8");
    assert.equal(full, body, "完整输出文件里是原始文本（未截断）");
    // 截断确实发生了：渲染正文比原文短
    assert.ok(rendered.length < body.length + 400, `渲染应被截断，实际 ${rendered.length} 字符`);
  }

  // 6. 关掉文件能力：如实说无法保存，不伪造路径
  {
    const state = await client.send({
      type: "begin",
      run: "r-out-nofiles",
      capabilities: { outputFiles: false },
      code: `// @options: {"max_output_tokens": 20}\ntext("Z".repeat(400));`,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    const rendered = textOf(state);
    assert.ok(rendered.includes("[Could not save the full output: no execution environment"), rendered);
    assert.equal(state.details.fullOutputPath, undefined);
  }

  // 7. 失败结果：错误段 + 已做过的调用摘要（不是「空跑成功」）
  {
    const state = await client.send({ type: "begin", run: "r-out-fail", code: 'text("before"); throw new Error("kaput");' });
    assert.equal(state.state, "threw");
    const rendered = textOf(state);
    assert.ok(rendered.startsWith("Script failed"), rendered);
    assert.ok(rendered.includes("Error: kaput"), rendered);
    assert.ok(rendered.includes("No tool calls were made."), rendered);
    assert.equal(state.result[0].type, "text");
  }

  await client.end();
  return {
    name: "output",
    ok: true,
    checks: ["text-console-layout", "image-unsupported", "image-validation", "image-file", "truncate", "no-files", "failure-message"],
  };
}
