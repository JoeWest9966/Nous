// #161 阶段 3：工具发现面（票 §4.5、§4.7）。
// 判据：`ALL_TOOLS` 是宿主数据；`searchTools(query, {limit, namespace})` 按 BM25 从**本次
// run 的工具面**里答；`describeTool` / `describeNamespace` 给描述与成员；hidden 内部工具
// 不进 tools/ALL_TOOLS/搜索；deferred 工具可搜索、但不在「声明段该列出的集合」里；
// 非法工具名的调用仍是真实错误（不是静默 undefined）；`tools["my-tool"]` 的原名别名可用。
import assert from "node:assert/strict";
import { HostClient } from "./driver.mjs";
import { declaredTools, normalizeFace, normalizeNamespaces } from "../tools.mjs";

const TOOLS = [
  { name: "read", description: "Read a file from disk and return its text", namespace: "fs", structured: true },
  { name: "write", description: "Write text to a file on disk", namespace: "fs" },
  { name: "mcp__docs__search", description: "Search documentation pages by query", namespace: "docs" },
  { name: "apply_patch", description: "Apply a unified diff patch to files", deferred: true },
  { name: "pi.codemode.models.classify", description: "internal paid call", hidden: true },
  { name: "my-tool", description: "A tool whose name is not an identifier" },
];
const NAMESPACES = [
  { name: "fs", description: "File system", instructions: "Paths are relative to the workspace." },
  { name: "docs", description: "Documentation" },
];

export async function run(work, auditFile) {
  const client = new HostClient().start({ auditFile });
  await client.hello();

  // 1. 发现面：答案来自 Start 数据；hidden 排除、deferred 可搜
  {
    const state = await client.send({
      type: "begin",
      run: "r-disc",
      code: `
        return {
          all: ALL_TOOLS.map((tool) => tool.name),
          searched: (await searchTools("read file")).map((tool) => tool.name),
          docSearch: (await searchTools("search", { namespace: "docs" })).map((t) => t.name),
          deferred: (await searchTools("patch")).map((t) => t.name),
          hidden: (await searchTools("classify")).map((t) => t.name),
          tool: await describeTool("read"),
          byJsName: await describeTool("read"),
          namespace: await describeNamespace("fs"),
          namespaceByJsName: await describeNamespace("docs"),
          unknownTool: await describeTool("nope"),
          unknownNamespace: await describeNamespace("nope"),
        };
      `,
      tools: TOOLS,
      namespaces: NAMESPACES,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    const value = state.value;
    assert.deepEqual(value.all, ["read", "write", "mcp__docs__search", "apply_patch", "my_tool"], "hidden 不进 ALL_TOOLS；deferred 在");
    assert.equal(value.searched[0], "read", `BM25 应该把 read 排第一：${JSON.stringify(value.searched)}`);
    assert.deepEqual(value.docSearch, ["mcp__docs__search"], "namespace 过滤生效");
    assert.deepEqual(value.deferred, ["apply_patch"], "deferred 工具靠搜索找到（不列在声明段）");
    assert.deepEqual(value.hidden, [], "hidden 内部工具搜不到");
    assert.match(value.tool, /Read a file from disk/);
    assert.equal(value.byJsName, value.tool);
    assert.deepEqual(value.namespace, {
      name: "fs",
      description: "File system",
      instructions: "Paths are relative to the workspace.",
      tools: ["read", "write"],
    });
    assert.deepEqual(value.namespaceByJsName, { name: "docs", description: "Documentation", tools: ["mcp__docs__search"] });
    assert.equal(value.unknownTool, undefined);
    assert.equal(value.unknownNamespace, undefined);
  }

  // 2. searchTools 的参数校验是真实错误（脚本可捕获）
  {
    const state = await client.send({
      type: "begin",
      run: "r-disc-bad",
      code: `
        const got = [];
        for (const run of [
          () => searchTools(1),
          () => searchTools("read", { limit: 0 }),
          () => searchTools("read", { namespace: 3 }),
        ]) { try { run(); got.push("accepted"); } catch (e) { got.push(e.message); } }
        return got;
      `,
      tools: TOOLS,
      namespaces: NAMESPACES,
    });
    assert.equal(state.state, "done", JSON.stringify(state));
    assert.match(state.value[0], /expects a query string/);
    assert.match(state.value[1], /limit must be a positive integer/);
    assert.match(state.value[2], /namespace must be a string/);
  }

  // 3. 调用面：structured/deferred 标志进 calls[]；原名别名可用；读不存在的成员是可改的错误
  {
    let state = await client.send({
      type: "begin",
      run: "r-disc-calls",
      code: `
        const alias = await tools["my-tool"]({ v: 1 });
        const read = await tools.read({ path: "a.txt" });
        return [alias, read];
      `,
      tools: TOOLS,
      namespaces: NAMESPACES,
    });
    assert.equal(state.state, "idle");
    assert.deepEqual(state.calls.map((call) => call.fn), ["tools.my-tool"], "上报的是原名（nested 任务名）");
    assert.deepEqual(state.calls.map((call) => call.name), ["my-tool"]);
    assert.equal(state.calls[0].structured, false);
    assert.deepEqual(state.calls[0].args, [{ v: 1 }]);
    await client.send({ type: "settle", run: "r-disc-calls", callId: state.calls[0].id, ok: true, value: { value: "ok" } });
    state = await client.send({ type: "advance", run: "r-disc-calls" });
    assert.equal(state.state, "idle");
    assert.deepEqual(state.calls.map((call) => call.fn), ["tools.read"]);
    assert.equal(state.calls[0].structured, true, "structuredOutputSchema 的声明要传给驱动方");
    await client.send({ type: "settle", run: "r-disc-calls", callId: state.calls[0].id, ok: true, value: { value: "ok" } });
    state = await client.send({ type: "advance", run: "r-disc-calls" });
    assert.equal(state.state, "done");
    assert.deepEqual(state.details.calls.map((row) => row.name), ["my-tool", "read"]);
  }

  {
    const state = await client.send({
      type: "begin",
      run: "r-disc-missing",
      code: 'try { tools.raed; return "no error"; } catch (e) { return e.message; }',
      tools: TOOLS,
    });
    assert.equal(state.state, "done");
    assert.match(state.value, /tools\.raed does not exist/);
    assert.match(state.value, /Did you mean tools\.read\?|Available:/);
  }

  await client.end();

  // 4. 纯函数判据：声明段该列出的集合（hidden + deferred 排除），namespace 归组
  {
    const face = normalizeFace(TOOLS);
    assert.deepEqual(declaredTools(face).map((tool) => tool.name), ["read", "write", "mcp__docs__search", "my-tool"]);
    const namespaces = normalizeNamespaces(NAMESPACES, face);
    assert.deepEqual(namespaces.map((namespace) => [namespace.name, namespace.tools.length]), [["docs", 1], ["fs", 2]]);
    // 没声明但被工具引用的 namespace 也补上（工具在哪个组不该丢）
    const extra = normalizeNamespaces([], normalizeFace([{ name: "x", namespace: "other" }]));
    assert.deepEqual(extra.map((namespace) => namespace.name), ["other"]);
  }

  return {
    name: "discovery",
    ok: true,
    checks: ["all-tools", "searchTools", "describeTool", "describeNamespace", "deferred", "hidden", "aliases", "missing-member"],
  };
}
