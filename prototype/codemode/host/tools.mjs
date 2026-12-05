// #161 阶段 3：Code Mode 的**工具面**与工具发现（`ALL_TOOLS` / `searchTools` /
// `describeTool` / `describeNamespace`）。
//
// 这不是独立的 tool-search 扩展（票面 §4.7 点名的边界）：发现只回答**本次 run 启动时
// 定下的工具面**（Start 数据），因此重放/恢复看到同一批名字、同一份描述，不需要网络，
// 也不会把脚本没声明的工具泄漏进来。
//
// 面（face）的输入两种形状都收（协议是哑的）：
//   - `["tools.read", ...]`：阶段 1/2 的形状（Rust 现在就这么发），`tools.` 前缀去掉后
//     当作工具名；
//   - `[{ name, description?, structured?, deferred?, hidden?, namespace? }, ...]`：
//     阶段 3 的完整形状。`structured` = 工具声明了 structuredOutputSchema（错误结果带值
//     时脚本拿到值而不是 reject）；`deferred` = 不在声明段里列出（但仍能搜索到）；
//     `hidden` = 本扩展内部工具（不进 tools / ALL_TOOLS / 搜索）。
//
// 名字映射照上游：脚本用 `tools.<jsName>`，`jsName` 是非法标识符字符换成 `_`；原名不是
// 标识符时用 djs 的 `aliases` 补 `tools["原名"]`。上报给驱动方的 `fn` 始终是
// **`tools.<原名>`**（durable 的 nested 工具名是原名，不是 jsName）。
import { rankDocuments } from "./search.mjs";

const IDENTIFIER_START = /^[A-Za-z_$]$/;
const IDENTIFIER_CHAR = /^[A-Za-z0-9_$]$/;

/** 脚本用的标识符：非法字符换成 `_`（`mcp__docs__search` 不变，`my-tool` → `my_tool`）。 */
export function toCodemodeIdentifier(name) {
  let identifier = "";
  for (const char of String(name)) {
    const valid = identifier === "" ? IDENTIFIER_START.test(char) : IDENTIFIER_CHAR.test(char);
    identifier += valid ? char : "_";
  }
  return identifier === "" ? "_" : identifier;
}

function isIdentifier(name) {
  if (typeof name !== "string" || name === "") return false;
  const chars = [...name];
  return IDENTIFIER_START.test(chars[0]) && chars.slice(1).every((c) => IDENTIFIER_CHAR.test(c));
}

/** 一条工具：原名、脚本名、沙箱里的 host function identity，以及声明/发现用的字段。 */
function toEntry(item) {
  if (typeof item === "string") {
    const name = item.startsWith("tools.") ? item.slice("tools.".length) : item;
    // 阶段 1/2 形状没有 schema：输入 unknown、非 structured 的返回是文本（上游 `Promise<string>`）
    return { name, description: "", outputSchema: { type: "string" } };
  }
  if (item === null || typeof item !== "object" || typeof item.name !== "string") {
    throw new Error("tool face entries must be strings or { name, ... } objects");
  }
  const name = item.name.startsWith("tools.") ? item.name.slice("tools.".length) : item.name;
  const structured = item.structured === true;
  // 声明段的输入/输出 schema：完整形状给 `inputSchema`/`outputSchema`（或上游的
  // `parameters`/`structuredOutputSchema`）；只有 `structured:true` 没 schema 时输出类型
  // 老实给 `unknown`（`null` 是显式“声明了 schema 但宿主没读到”的标记）。
  const outputSchema = item.outputSchema ?? item.structuredOutputSchema;
  return {
    name,
    description: typeof item.description === "string" ? item.description : "",
    inputSchema: item.inputSchema ?? item.parameters,
    outputSchema: outputSchema !== undefined ? outputSchema : structured ? null : { type: "string" },
    structured,
    deferred: item.deferred === true,
    hidden: item.hidden === true,
    namespace: typeof item.namespace === "string" && item.namespace !== "" ? item.namespace : null,
  };
}

/**
 * 规范化工具面。`entries` 保持输入顺序（含 hidden）；`registerable` 是真正注册进沙箱的
 * 那批（非 hidden、同一 jsName 先到先得，和上游「第一个赢」一致）。
 */
export function normalizeFace(tools) {
  const entries = (Array.isArray(tools) ? tools : []).map(toEntry);
  const byIdentity = new Map();
  const registerable = [];
  const taken = new Set();
  for (const entry of entries) {
    const jsName = toCodemodeIdentifier(entry.name);
    const identity = `tools.${jsName}`;
    const full = {
      ...entry,
      jsName,
      identity,
      // 原名不是标识符时（`my-tool`）：沙箱里 `tools.my_tool` 之外再给 `tools["my-tool"]`。
      alias: entry.name !== jsName && !isIdentifier(entry.name) ? entry.name : null,
    };
    if (entry.hidden) continue;
    if (taken.has(jsName)) continue;
    taken.add(jsName);
    byIdentity.set(identity, full);
    registerable.push(full);
  }
  return { entries, byIdentity, registerable };
}

/** djs `aliases`：identity -> 原名（非标识符时），让 `tools["my-tool"]` 也能调。 */
export function aliasesOf(face) {
  const aliases = {};
  for (const tool of face.registerable) if (tool.alias) aliases[tool.identity] = [tool.alias];
  return aliases;
}

/** `ALL_TOOLS`：非 hidden 的工具（deferred 也在，票面 §4.5 的「声明段排除」不等于不能搜）。 */
export function allTools(face) {
  return face.registerable.map((tool) => ({ name: tool.jsName, description: tool.description }));
}

/**
 * 声明段（`codemode` system section）会列出的工具：非 hidden 且**非 deferred**。
 * TypeScript 声明段的渲染与 inline token 预算在 `declarations.mjs`（判据
 * `tests/declarations.mjs`）：这里只定“谁该被列出”的集合。
 */
export function declaredTools(face) {
  return face.registerable.filter((tool) => !tool.deferred);
}

/** 名字空间：声明的按名字排序（同名先到先得），工具引用了但没声明的补在后面。 */
export function normalizeNamespaces(namespaces, face) {
  const byName = new Map();
  for (const namespace of Array.isArray(namespaces) ? namespaces : []) {
    if (namespace === null || typeof namespace !== "object") continue;
    if (typeof namespace.name !== "string" || namespace.name === "") continue;
    if (byName.has(namespace.name)) continue;
    byName.set(namespace.name, {
      name: namespace.name,
      description: typeof namespace.description === "string" ? namespace.description : undefined,
      instructions:
        typeof namespace.instructions === "string" ? namespace.instructions : undefined,
      tools: [],
    });
  }
  for (const tool of face.registerable) {
    if (tool.namespace === null) continue;
    if (!byName.has(tool.namespace)) {
      byName.set(tool.namespace, { name: tool.namespace, tools: [] });
    }
  }
  const declared = [...byName.values()].sort((a, b) => a.name.localeCompare(b.name));
  for (const namespace of declared) {
    namespace.tools = face.registerable
      .filter((tool) => tool.namespace === namespace.name)
      .map((tool) => tool.name);
  }
  return declared;
}

const DEFAULT_SEARCH_LIMIT = 8;

/**
 * `searchTools()` / `describeTool()` / `describeNamespace()`：同步宿主函数（脚本写
 * `await searchTools(...)` 也能用），答案全部来自本次 run 的 Start 数据。
 */
export function discoveryFunctions(face, namespaces) {
  const visible = face.registerable;
  const namespaceOfTool = (name) =>
    namespaces.find((namespace) => namespace.tools.includes(name));
  const matchesNamespace = (namespace, query) =>
    namespace.name === query ||
    toCodemodeIdentifier(namespace.name) === toCodemodeIdentifier(query);

  return {
    describeTool(name) {
      if (typeof name !== "string") throw new Error("describeTool() expects a tool name");
      return visible.find((tool) => tool.name === name || tool.jsName === name)?.description;
    },

    describeNamespace(name) {
      if (typeof name !== "string") throw new Error("describeNamespace() expects a namespace name");
      const namespace = namespaces.find((candidate) => matchesNamespace(candidate, name));
      if (namespace === undefined) return undefined;
      return {
        name: namespace.name,
        ...(namespace.description === undefined ? {} : { description: namespace.description }),
        ...(namespace.instructions === undefined ? {} : { instructions: namespace.instructions }),
        tools: namespace.tools.map((tool) => toCodemodeIdentifier(tool)),
      };
    },

    searchTools(query, options) {
      if (typeof query !== "string") throw new Error("searchTools() expects a query string");
      const limit = options?.limit ?? DEFAULT_SEARCH_LIMIT;
      if (typeof limit !== "number" || !Number.isInteger(limit) || limit <= 0) {
        throw new Error("searchTools() limit must be a positive integer");
      }
      const namespace = options?.namespace;
      if (namespace !== undefined && namespace !== null && typeof namespace !== "string") {
        throw new Error("searchTools() namespace must be a string");
      }
      const documents = visible.flatMap((tool) => {
        const own = namespaceOfTool(tool.name);
        if (typeof namespace === "string" && (own === undefined || !matchesNamespace(own, namespace))) {
          return [];
        }
        const namespaceText =
          own === undefined ? "" : [own.name, own.description ?? "", own.instructions ?? ""].join(" ");
        return [{ name: tool.name, text: tool.description, namespaceText }];
      });
      return rankDocuments(query, documents, limit).map((name) => {
        const tool = visible.find((candidate) => candidate.name === name);
        return { name: tool.jsName, description: tool.description };
      });
    },
  };
}

/** djs `missingMember`：读不存在的成员时报一个能改的名字错（上游 guard 的同一语义）。 */
export function missingMemberMessage(label, names) {
  const comparable = (name) => name.toLowerCase().replace(/[^a-z0-9]/g, "");
  return (namespace, member) => {
    if (namespace !== label) return undefined;
    const wanted = comparable(member);
    const exact = names.filter((name) => comparable(name) === wanted);
    const close =
      exact.length > 0
        ? exact
        : names.filter(
            (name) => wanted && (comparable(name).includes(wanted) || wanted.includes(comparable(name))),
          );
    let message = `${label}.${member} does not exist.`;
    if (close.length > 0) {
      message += ` Did you mean ${close.slice(0, 5).map((name) => `${label}.${name}`).join(", ")}?`;
    } else if (names.length <= 20) {
      message += ` Available: ${names.join(", ")}.`;
    }
    return `${message} Check for a member with "${member}" in ${label}.`;
  };
}
