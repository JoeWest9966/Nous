// #161 阶段 4（p4b）：codemode system section 的 TypeScript 声明段（票 §4.6）。
// 判据：工具面（字符串名 / 结构化 ToolDecl 两种形状）渲染成 TS 声明段，供驱动方内联进
// system 段：`declare const tools: { <jsName>(args: T): Promise<R>; };`；inline token 预算
// （每 token 4 字符估算，默认 3000）按「每个 namespace 先放最便宜的一个，再放第二个」；
// 每个 namespace 都列出（哪怕没有工具）；放不下的工具明说用 `searchTools()` 找；
// deferred 工具永不声明、hidden 内部工具完全不可见。
//
// 与上游差分：下面 `UPSTREAM_ECHO_SECTION` 是照上游
// `pi-durable/src/codemode/describe.ts` + `pi-codemode/src/declarations.ts` 的渲染规则
// 逐字写死的期望文本（不是本实现在运行时生成的），逐字节比对。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";
import {
  DEFAULT_INLINE_BUDGET,
  codemodeSection,
  schemaToType,
} from "../declarations.mjs";
import { declaredTools, normalizeFace, normalizeNamespaces } from "../tools.mjs";
import { toCodemodeIdentifier } from "../tools.mjs";

const TOOLS = [
  {
    name: "read",
    description: "Read a file from disk and return its text",
    namespace: "fs",
    structured: true,
    inputSchema: {
      type: "object",
      properties: { path: { type: "string", description: "Path to read" } },
      required: ["path"],
    },
    structuredOutputSchema: {
      type: "object",
      properties: { text: { type: "string" }, lines: { type: "integer" } },
      required: ["text"],
    },
  },
  {
    name: "write",
    description: "Write text to a file on disk",
    namespace: "fs",
    parameters: {
      type: "object",
      properties: { path: { type: "string" }, content: { type: "string" } },
      required: ["path", "content"],
    },
  },
  { name: "mcp__docs__search", description: "Search documentation pages by query", namespace: "docs" },
  { name: "apply_patch", description: "Apply a unified diff patch", deferred: true },
  { name: "pi.codemode.models.classify", description: "internal paid call", hidden: true },
  { name: "my-tool", description: "A tool whose name is not an identifier" },
];
const NAMESPACES = [
  { name: "fs", description: "File system", instructions: "Paths are relative to the workspace." },
  { name: "docs", description: "Documentation" },
];

// 上游规则下的期望文本（小面：一个无 namespace 的工具，input/output 都有 schema）。
const UPSTREAM_ECHO_SECTION = [
  "Tools scripts can call (`await tools.<name>(args)`):",
  "",
  "### `echo`",
  "Echo text back",
  "",
  "codemode tool declaration:",
  "```ts",
  "declare const tools: { echo(args: { text: string; }): Promise<string>; };",
  "```",
].join("\n");

function textOf(state) {
  return state.result.map((item) => item.text).join("\n");
}

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  const ready = await client.hello();

  // 0. 能力位：宿主自报声明段预算与功能面
  assert.equal(ready.defaultInlineBudget, DEFAULT_INLINE_BUDGET, "hello 自报声明段预算（上游 3000）");
  assert.ok(ready.features.includes("declarations"), "hello 的 features 含 declarations");

  // 1. 声明段：ungrouped 先、namespace 按名字排序、deferred/hidden 不在、TS 签名带 schema
  {
    const state = await client.send({
      type: "begin",
      run: "r-decl",
      code: "return 1;",
      tools: TOOLS,
      namespaces: NAMESPACES,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    const decl = state.declaration;
    assert.equal(decl.budget, DEFAULT_INLINE_BUDGET);
    assert.equal(decl.tokens, Math.ceil(decl.text.length / 4), "tokens = ceil(字符数/4)");
    const text = decl.text;

    assert.ok(text.startsWith("Tools scripts can call (`await tools.<name>(args)`):"), text);
    assert.ok(text.includes("### `my_tool` (`my-tool`)"), "非法标识符用 jsName 作标题并注原名");
    assert.ok(text.includes("my_tool(args: unknown): Promise<string>;"), text);
    assert.ok(text.includes("### `read`"), text);
    assert.ok(
      text.includes(
        "read(args: {\n  // Path to read\n  path: string;\n}): Promise<{\n  // @integer\n  lines?: number;\n  text: string;\n}>;",
      ),
      `结构化工具的 TS 声明（input 属性注释 + structuredOutputSchema 的返回类型 + integer 约束标签）：${text}`,
    );
    assert.ok(text.includes("write(args: { content: string; path: string; }): Promise<string>;"), text);
    assert.ok(text.includes("mcp__docs__search(args: unknown): Promise<string>;"), "没有声明 schema 的工具解析成文本");
    assert.ok(text.includes("## docs\nDocumentation"), "namespace 描述在组标题下");
    assert.ok(text.includes("## fs\nFile system"), text);
    assert.ok(text.indexOf("### `my_tool`") < text.indexOf("## docs"), "ungrouped 工具排在最前");
    assert.ok(text.indexOf("## docs") < text.indexOf("## fs"), "namespace 按名字排序");
    assert.equal(text.includes("apply_patch"), false, "deferred 不进声明段");
    assert.equal(text.includes("classify"), false, "hidden 内部工具完全不可见");
    assert.deepEqual(decl.deferred, ["apply_patch"], "被排除的 deferred 工具要能交代");
    assert.deepEqual(decl.unlisted, [], "默认预算下都放得下");
    assert.deepEqual([...decl.declared].sort(), ["mcp__docs__search", "my-tool", "read", "write"], "declared 用原名（nested 任务名）");
    // 声明顺序 = 文本出现顺序（文本用 jsName）
    const positions = decl.declared.map((name) => text.indexOf(`### \`${toCodemodeIdentifier(name)}\``));
    assert.deepEqual(positions, [...positions].sort((a, b) => a - b), "declared 是文本里的顺序");
  }

  // 2. 上游差分：同一小面渲染出逐字节相同的段
  {
    const face = normalizeFace([
      {
        name: "echo",
        description: "Echo text back",
        inputSchema: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
        outputSchema: { type: "string" },
      },
    ]);
    const section = codemodeSection(declaredTools(face), normalizeNamespaces([], face), DEFAULT_INLINE_BUDGET);
    assert.equal(section.text, UPSTREAM_ECHO_SECTION, "与上游 describe.ts 的渲染逐字节一致");
  }

  // 3. token 预算：放不下的明说用 searchTools() 找；每个 namespace 先放一个再放第二个
  {
    const state = await client.send({
      type: "begin",
      run: "r-decl-tight",
      code: "return 1;",
      tools: TOOLS,
      namespaces: NAMESPACES,
      inlineBudget: 10,
    });
    const decl = state.declaration;
    assert.equal(decl.budget, 10);
    assert.deepEqual(decl.declared, [], "预算 10 token 一个都放不下");
    assert.ok(decl.unlisted.length > 0, "放不下的工具要列出来（不是静默丢）");
    const text = decl.text;
    assert.ok(text.includes("Some tools are not listed: find them with `searchTools()`."), text);
    assert.ok(text.includes("## docs") && text.includes("## fs"), "预算不足也要列出每个 namespace（MCP 等登录时不抖动）");
    assert.ok(decl.tokens > decl.budget, `预算只约束工具段，不含固定头（实际 ${decl.tokens}）`);
  }

  // 3b. 中等预算：先每个 namespace 一个，不会把预算花在一个 namespace 的第二个工具上
  {
    const state = await client.send({
      type: "begin",
      run: "r-decl-mid",
      code: "return 1;",
      tools: TOOLS,
      namespaces: NAMESPACES,
      inlineBudget: 140,
    });
    const decl = state.declaration;
    assert.ok(decl.declared.length >= 1 && decl.declared.length < 4, `部分工具入段：${JSON.stringify(decl.declared)}`);
    assert.ok(decl.unlisted.length > 0, "剩下的进 searchTools 路径");
    const byNamespace = new Map();
    for (const name of decl.declared) {
      const namespace = TOOLS.find((tool) => tool.name === name)?.namespace ?? "-";
      byNamespace.set(namespace, (byNamespace.get(namespace) ?? 0) + 1);
    }
    for (const [namespace, count] of byNamespace) {
      assert.equal(count, 1, `${namespace} 在第一轮只该有一个工具（轮流放，不偏科）`);
    }
  }

  // 4. 兼容阶段 1/2 的字符串面：没有 schema 时 input unknown、非 structured 返回 string
  {
    const state = await client.send({
      type: "begin",
      run: "r-decl-strings",
      code: "return 1;",
      tools: ["tools.echo", "tools.dash-name"],
    });
    const text = state.declaration.text;
    assert.ok(text.includes("echo(args: unknown): Promise<string>;"), text);
    assert.ok(text.includes("### `dash_name` (`dash-name`)"), text);
    assert.deepEqual(state.declaration.declared, ["echo", "dash-name"], "declared 用原名");
  }

  // 5. 只声明 structured、没给 schema：返回类型 honest 地是 unknown（不是编造 schema）
  {
    const state = await client.send({
      type: "begin",
      run: "r-decl-structured-noschema",
      code: "return 1;",
      tools: [{ name: "s", description: "structured without schema", structured: true }],
    });
    assert.ok(state.declaration.text.includes("s(args: unknown): Promise<unknown>;"), state.declaration.text);
  }

  // 6. 没有可声明工具也没有 namespace：没有声明段（undefined，不是空壳）
  {
    const state = await client.send({
      type: "begin",
      run: "r-decl-empty",
      code: "return 1;",
      tools: [{ name: "hidden-only", hidden: true }],
    });
    assert.equal(state.declaration, undefined, "空面不给声明段");
  }

  // 7. schema -> TS 类型：排序、可选、数组、enum、union、$ref 递归、约束标签、超长回退
  assert.equal(
    schemaToType({ type: "object", properties: { b: { type: "number" }, a: { type: "string" } }, required: ["a"] }),
    "{ a: string; b?: number; }",
  );
  assert.equal(schemaToType({ type: "array", items: { type: "string" } }), "Array<string>");
  assert.equal(schemaToType({ enum: ["a", 1] }), '"a" | 1');
  assert.equal(schemaToType({ anyOf: [{ type: "string" }, { type: "null" }] }), "string | null");
  assert.equal(schemaToType({}), "unknown");
  assert.equal(schemaToType(true), "unknown");
  assert.equal(schemaToType(false), "never");
  {
    const root = { $defs: { node: { type: "object", properties: { next: { $ref: "#/$defs/node" } } } }, $ref: "#/$defs/node" };
    // 递归引用在路径上就回退 unknown（不是无限展开）
    assert.equal(schemaToType(root), "{ next?: unknown; }");
    assert.equal(schemaToType({ $ref: "https://example.com/schema.json" }), "unknown", "远程引用渲染成 unknown");
  }
  {
    const tagged = schemaToType({
      type: "object",
      properties: { n: { type: "integer", minimum: 1, maximum: 10, description: "count" } },
    });
    assert.ok(tagged.includes("// count"), tagged);
    assert.ok(tagged.includes("// @integer @minimum 1 @maximum 10"), tagged);
  }
  {
    const huge = schemaToType(
      { type: "object", properties: { a: { type: "string" } } },
      { maxChars: 5 },
    );
    assert.equal(huge, "unknown", "超长 schema 渲染成 unknown（不让声明段爆掉）");
  }

  // 8. 驱动方能看到终态结果（声明段不影响脚本语义）
  {
    const state = await client.send({
      type: "begin",
      run: "r-decl-done",
      code: 'text("hi"); return "done";',
      tools: TOOLS,
      namespaces: NAMESPACES,
    });
    assert.equal(state.state, "done");
    assert.ok(textOf(state).includes("Script completed"), textOf(state));
  }

  await client.end();
  return {
    name: "declarations",
    ok: true,
    checks: [
      "ts-section",
      "upstream-render-diff",
      "inline-budget",
      "namespace-roundrobin",
      "string-face-compat",
      "structured-no-schema",
      "empty-section",
      "schema-to-type",
    ],
  };
}
