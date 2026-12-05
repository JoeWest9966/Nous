// #161 阶段 4（p4b）：constrained sampling grammar（票 §4.10）。
// 判据：宿主把 **脚本源码的 Lark grammar** 作为能力位暴露出来（`constrainedSampling`,
// 与上游 `createCodemodeTool` 的 `{type:"grammar", variants:{openai_lark: …}}` 同形），
// 只有驱动方在帧里声明「provider 支持」时 state 才报 `applied:true`；不支持时不宣称
// provider 已支持（`applied:false` + 原因），但**普通参数校验照旧生效**（options 行 /
// 空脚本 / 位置错误仍是 bad_options）。
//
// grammar 的权威文本抄自上游 `pi-codemode/src/source.ts` 的 `CODEMODE_SOURCE_GRAMMAR`
// （固定 0.3.1 基线的同一份），这里当差分夹具逐字比对，不在测试里引用实现常量。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";

const UPSTREAM_GRAMMAR = String.raw`
start: options_source | plain_source
options_source: OPTIONS_LINE NEWLINE SOURCE
plain_source: SOURCE

OPTIONS_LINE: /[ \t]*\/\/ @options:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
`;

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  const ready = await client.hello();

  // 1. 能力位：hello 自报 grammar（宿主「能供」不等于 provider「已支持」）
  assert.ok(ready.features.includes("constrained-sampling"), "hello 的 features 含 constrained-sampling");
  assert.equal(ready.constrainedSampling.type, "grammar", "与上游 tool declaration 的 constrainedSampling 同形");
  assert.equal(
    ready.constrainedSampling.variants.openai_lark,
    UPSTREAM_GRAMMAR,
    "Lark grammar 与上游固定版本逐字一致（差分夹具）",
  );

  // 2. provider 声明支持：走同一生成路径（applied:true），脚本语义不变
  {
    const state = await client.send({
      type: "begin",
      run: "r-grammar-on",
      capabilities: { constrainedSampling: true },
      code: '// @options: {"max_output_tokens": 50}\nreturn "ok";',
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.equal(state.value, "ok");
    assert.equal(state.constrainedSampling.applied, true);
    assert.equal(state.constrainedSampling.providerSupports, true);
    assert.equal(state.constrainedSampling.variants.openai_lark, UPSTREAM_GRAMMAR);
    assert.equal(state.constrainedSampling.type, "grammar");
  }

  // 3. provider 不支持（帧里没给）：不宣称支持，但声明本身照旧可给
  {
    const state = await client.send({
      type: "begin",
      run: "r-grammar-off",
      code: "return 1;",
    });
    assert.equal(state.state, "done");
    assert.equal(state.constrainedSampling.applied, false, "没声明支持就不许说 applied");
    assert.equal(state.constrainedSampling.providerSupports, false);
    assert.match(state.constrainedSampling.reason, /does not advertise grammar support/);
    assert.match(state.constrainedSampling.reason, /validated normally/);
    // 不宣称 provider 已支持：state 里没有 applied:true，也没有「supports」为真的字段
    assert.equal(JSON.stringify(state).includes('"applied":true'), false);
    assert.equal(JSON.stringify(state).includes('"providerSupports":true'), false);
  }

  // 4. 不支持 grammar 的 provider：普通参数校验照旧（bad_options 不是被 grammar 兜住）
  const badSources = [
    { name: "bad-json", code: '// @options: {nope\nreturn 1;', match: /valid JSON/ },
    { name: "unknown-field", code: '// @options: {"temperature": 1}\nreturn 1;', match: /only supports/ },
    { name: "options-not-first", code: 'const a = 1;\n// @options: {"timeout_ms": 10}\nreturn a;', match: /first line/ },
    { name: "empty", code: "", match: /empty/ },
  ];
  for (const item of badSources) {
    for (const constrainedSampling of [undefined, true]) {
      const response = await client.send({
        type: "begin",
        run: `r-grammar-bad-${item.name}-${constrainedSampling ? "on" : "off"}`,
        code: item.code,
        ...(constrainedSampling ? { capabilities: { constrainedSampling: true } } : {}),
      });
      assert.equal(response.type, "error", `${item.name}: 应当是错误帧（${constrainedSampling ? "支持" : "不支持"}）`);
      assert.equal(response.code, "bad_options", `${item.name}: ${JSON.stringify(response)}`);
      assert.match(response.message, item.match, `${item.name}: 普通校验文案`);
    }
  }

  // 5. grammar 只固定形状：首行 options 之后是脚本正文，body 里的 @options 注释不算指令
  {
    const state = await client.send({
      type: "begin",
      run: "r-grammar-body",
      capabilities: { constrainedSampling: true },
      code: 'const note = "// @options: not a directive";\nreturn note;',
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.match(state.value, /not a directive/);
    assert.deepEqual(state.options, { maxOutputTokens: 10000, timeoutMs: null }, "正文里的 @options 不改预算");
  }

  await client.end();
  return {
    name: "constrained-sampling",
    ok: true,
    checks: [
      "capability-bit",
      "upstream-grammar-fixture",
      "applied-when-supported",
      "no-claim-when-unsupported",
      "normal-validation-fallback",
      "grammar-shape-only",
    ],
  };
}
