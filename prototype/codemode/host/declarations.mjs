// #161 阶段 4（p4b）：codemode system section 的 **TypeScript 声明段**（票 §4.6）。
//
// 薄适配，不是新引擎：把上游 `pi-codemode/src/declarations.ts` 的渲染规则（JSON Schema →
// TS 类型、属性注释/约束标签、`declare const tools: { … }`）与
// `pi-durable/src/codemode/describe.ts` 的段排版（ungrouped 先、namespace 按名字、
// inline token 预算轮流放、放不下明说用 `searchTools()` 找）按同一语义实现在这里。
// **不装 quickjs / pi-codemode**：那段依赖只为了 `declarations` 的渲染，把它装回生产依赖
// 会让 VM 选择回头（票面 §4 末尾的禁止项）。差分判据在 `tests/declarations.mjs`：
// 小面的渲染结果逐字节等于上游规则下写死的期望文本。
//
// 兼容两种工具面形状（协议是哑的，宿主读不到结构化 decl 时不许崩）：
//   - `["tools.read", …]`：只有名字 → `read(args: unknown): Promise<string>;`
//   - `{ name, description, inputSchema?/parameters?, outputSchema?/structuredOutputSchema?,
//       structured?, deferred?, hidden?, namespace? }`：有 schema 就渲染成类型；
//     `structured:true` 但没有 schema → `Promise<unknown>`（honest，不编造 schema）。
import { toCodemodeIdentifier } from "./tools.mjs";

/** 声明段的默认 inline 预算（上游 `DEFAULT_CODEMODE_INLINE_BUDGET`）。 */
export const DEFAULT_INLINE_BUDGET = 3000;
/** 估算 token 的字符数（上游同数）。 */
export const CHARS_PER_TOKEN = 4;
/** 单个 input schema 渲染的最大字符数，超过就渲染成 `unknown`。 */
export const DEFAULT_INPUT_SCHEMA_MAX_CHARS = 16_000;
/** 每个 schema 最多展开多少个本地 `$ref`（防止共享定义把输出撑爆）。 */
const MAX_REF_EXPANSIONS = 32;
/** 有数值/字符串值时以 `@keyword value` 标注的约束关键字。 */
const TAG_KEYWORDS = [
  "minimum",
  "exclusiveMinimum",
  "maximum",
  "exclusiveMaximum",
  "multipleOf",
  "minLength",
  "maxLength",
  "pattern",
  "format",
  "minItems",
  "maxItems",
];
const LOWER_BOUNDS = new Set(["minimum", "exclusiveMinimum", "minLength", "minItems"]);
const UPPER_BOUNDS = new Set(["maximum", "exclusiveMaximum", "maxLength", "maxItems"]);
const MAX_TAG_CHARS = 80;
const LINE_TERMINATORS = /[\r\n\u2028\u2029]/g;
const IDENTIFIER = /^[A-Za-z_$][A-Za-z0-9_$]*$/;
const INDENT = "  ";

/** 一个工具的声明视图：脚本看到的名字、描述、输入/输出 schema。 */
export function declarationOf(tool) {
  return {
    name: tool.name,
    description: typeof tool.description === "string" ? tool.description : "",
    inputSchema: tool.inputSchema,
    outputSchema: tool.outputSchema,
  };
}

/** 一次工具调用的签名：`<jsName>(args: T): Promise<R>;`（上游同形）。 */
export function renderToolSignature(tool, options = {}) {
  const input =
    tool.inputSchema === undefined
      ? "unknown"
      : schemaToType(tool.inputSchema, { maxChars: options.inputMaxChars ?? DEFAULT_INPUT_SCHEMA_MAX_CHARS });
  // `null` = 声明了 structuredOutputSchema 但宿主没读到 schema（honest 地给 unknown，不编造）
  const output = tool.outputSchema === undefined || tool.outputSchema === null ? "unknown" : schemaToType(tool.outputSchema);
  return `${toCodemodeIdentifier(tool.name)}(args: ${input}): Promise<${output}>;`;
}

/** 工具样本：描述 + `declare const tools: { … }` 代码块（上游 `renderToolSample`）。 */
export function renderToolSample(tool, options = {}) {
  const declaration = `declare const tools: { ${renderToolSignature(tool, options)} };`;
  const description = (tool.description ?? "").trim();
  return `${description}\n\ncodemode tool declaration:\n\`\`\`ts\n${declaration}\n\`\`\``;
}

/** `### \`id\`` / `### \`id\` (\`raw name\`)` + 描述 + 声明（上游 `renderToolSection`）。 */
function renderToolSection(tool) {
  const id = toCodemodeIdentifier(tool.name);
  const heading = id === tool.name ? `### \`${id}\`` : `### \`${id}\` (\`${tool.name}\`)`;
  return `${heading}\n${renderToolSample(declarationOf(tool)).trim()}`;
}

function costOf(section) {
  return Math.ceil(section.length / CHARS_PER_TOKEN);
}

/**
 * 选进段里的工具：每轮每个分组（ungrouped 先，然后 namespace 按名字）各放它**最便宜的**
 * 剩下一个；某个分组的下一个放不下就退出（其它组继续）。所以「每个 namespace 都有一个
 * 代表」先于「某个 namespace 放第二个」（上游 `selectCatalog`）。
 */
function selectCatalog(groups, budget) {
  const queues = groups.map((group) => [...group.entries].sort((a, b) => a.cost - b.cost));
  const shown = new Set();
  let remaining = budget;
  let active = queues.filter((queue) => queue.length > 0);
  while (active.length > 0) {
    active = active.filter((queue) => {
      const next = queue[0];
      if (next.cost > remaining) return false;
      remaining -= next.cost;
      shown.add(next.name);
      queue.shift();
      return queue.length > 0;
    });
  }
  return shown;
}

/**
 * `codemode` system section：`ungrouped` 工具先，然后每个 namespace（`## <name>` + 一行
 * 描述，**哪怕还没有工具**），各跟它放得进预算的工具声明。没有可声明工具也没有 namespace
 * 时返回 `undefined`（不吐空壳）。
 *
 * `tools` 是已经排除 hidden/deferred 的那批（`declaredTools()`）；
 * `namespaces` 是 `normalizeNamespaces()` 的结果。返回
 * `{ text, budget, tokens, declared, deferred, unlisted }`，`text` 就是内联进 system
 * 段的内容。
 */
export function codemodeSection(tools, namespaces, budget = DEFAULT_INLINE_BUDGET) {
  const declared = Array.isArray(tools) ? tools : [];
  const groups = Array.isArray(namespaces) ? namespaces : [];
  if (declared.length === 0 && groups.length === 0) return undefined;

  const byNamespace = new Map(groups.map((namespace) => [namespace.name, []]));
  const ungrouped = [];
  for (const tool of declared) {
    const entry = { name: tool.name, section: renderToolSection(tool) };
    entry.cost = costOf(entry.section);
    if (tool.namespace === null || tool.namespace === undefined) ungrouped.push(entry);
    else {
      if (!byNamespace.has(tool.namespace)) byNamespace.set(tool.namespace, []);
      byNamespace.get(tool.namespace).push(entry);
    }
  }
  const ordered = [
    { name: undefined, entries: ungrouped },
    ...[...byNamespace.entries()]
      .filter(([name]) => groups.some((namespace) => namespace.name === name))
      .sort(([a], [b]) => a.localeCompare(b))
      .map(([name, entries]) => ({ name, entries })),
  ];
  const shown = selectCatalog(ordered, budget);

  const parts = ["Tools scripts can call (`await tools.<name>(args)`):"];
  if (shown.size < declared.length) {
    parts.push("Some tools are not listed: find them with `searchTools()`.");
  }
  for (const group of ordered) {
    if (group.name !== undefined) {
      const namespace = groups.find((candidate) => candidate.name === group.name);
      parts.push(`## ${group.name}\n${(namespace?.description ?? "").trim()}`);
    }
    for (const entry of group.entries) if (shown.has(entry.name)) parts.push(entry.section);
  }
  const text = parts.join("\n\n");
  return {
    text,
    budget,
    tokens: Math.ceil(text.length / CHARS_PER_TOKEN),
    // 文本里实际出现的工具，按出现顺序
    declared: ordered.flatMap((group) => group.entries.filter((entry) => shown.has(entry.name)).map((entry) => entry.name)),
    unlisted: declared.filter((tool) => !shown.has(tool.name)).map((tool) => tool.name),
  };
}

// ── JSON Schema → TypeScript 类型（上游 `schemaToType` 的同一语义） ─────────────

/**
 * JSON Schema → TS 类型表达式：对象单行（属性按名字排序）或带 `//` 注释的多行；
 * 数组 `Array<T>`；本地 `$ref` 解析，递归/远程引用渲染成 `unknown`；超 `maxChars`
 * 先去掉约束标签重渲染，还超就 `unknown`。
 */
export function schemaToType(schema, options = {}) {
  const render = (tags) => toType(schema, { root: schema, resolving: new Set(), expansions: 0, tags });
  const type = render(true);
  if (options.maxChars === undefined || type.length <= options.maxChars) return type;
  const untagged = render(false);
  return untagged.length <= options.maxChars ? untagged : "unknown";
}

function toType(schema, context) {
  if (schema === true) return "unknown";
  if (schema === false) return "never";
  if (typeof schema !== "object" || schema === null || Array.isArray(schema)) return "unknown";
  if (typeof schema.$ref === "string") {
    const ref = schema.$ref;
    if (context.resolving.has(ref) || context.expansions >= MAX_REF_EXPANSIONS) return "unknown";
    const target = resolveSchemaRef(ref, context.root);
    if (target === undefined) return "unknown";
    context.expansions++;
    context.resolving.add(ref);
    try {
      return toType(target, context);
    } finally {
      context.resolving.delete(ref);
    }
  }
  if ("const" in schema) return JSON.stringify(schema.const) ?? "unknown";
  if (Array.isArray(schema.enum)) return union(schema.enum.map((value) => JSON.stringify(value) ?? "unknown"));

  const variants = Array.isArray(schema.anyOf) ? schema.anyOf : Array.isArray(schema.oneOf) ? schema.oneOf : undefined;
  if (variants) return union(variants.map((variant) => toType(variant, context)));
  if (Array.isArray(schema.allOf)) {
    const parts = schema.allOf.map((part) => toType(part, context)).filter((part) => part !== "unknown");
    return parts.length === 0
      ? "unknown"
      : parts.map((part) => (part.includes(" | ") ? `(${part})` : part)).join(" & ");
  }

  const type = schema.type;
  if (Array.isArray(type)) return union(type.map((entry) => toType({ ...schema, type: entry }, context)));
  switch (type) {
    case "string":
      return "string";
    case "number":
    case "integer":
      return "number";
    case "boolean":
      return "boolean";
    case "null":
      return "null";
    case "array":
      return arrayType(schema, context);
    case "object":
      return objectType(schema, context);
    case undefined:
      if ("properties" in schema || "additionalProperties" in schema || "required" in schema) {
        return objectType(schema, context);
      }
      if ("items" in schema || "prefixItems" in schema) return arrayType(schema, context);
      return "unknown";
    default:
      return "unknown";
  }
}

/** 本地 `$ref`（`#`、`#/$defs/…`、`#/definitions/…`）解析；远程引用与指不到的引用是 undefined。 */
export function resolveSchemaRef(ref, root) {
  if (ref !== "#" && !ref.startsWith("#/")) return undefined;
  let current = root;
  for (const segment of ref.slice(2).split("/").filter(Boolean)) {
    let decoded;
    try {
      decoded = decodeURIComponent(segment);
    } catch {
      // 工具/MCP 的 schema 带坏转义：当作指不到，而不是让调用方失败
      return undefined;
    }
    const key = decoded.replaceAll("~1", "/").replaceAll("~0", "~");
    if (typeof current !== "object" || current === null || Array.isArray(current) || !(key in current)) {
      return undefined;
    }
    current = current[key];
  }
  if (typeof current === "boolean") return current;
  return typeof current === "object" && current !== null && !Array.isArray(current) ? current : undefined;
}

function union(types) {
  const unique = [...new Set(types)];
  if (unique.includes("unknown")) return "unknown";
  return unique.length === 0 ? "never" : unique.join(" | ");
}

function arrayType(schema, context) {
  if (schema.items !== undefined && !Array.isArray(schema.items)) {
    return `Array<${toType(schema.items, context)}>`;
  }
  const tuple = Array.isArray(schema.prefixItems) ? schema.prefixItems : Array.isArray(schema.items) ? schema.items : [];
  if (tuple.length > 0) return `[${tuple.map((item) => toType(item, context)).join(", ")}]`;
  return "unknown[]";
}

function descriptionOf(property) {
  const description = property?.description;
  return typeof description === "string" ? description.trim() : "";
}

/** 类型表达不了的约束，写成 JSDoc 风格标签：`@integer @minimum 1 @default 20`。 */
function constraintTags(schema) {
  if (typeof schema !== "object" || schema === null || Array.isArray(schema)) return "";
  const property = schema;
  // Pydantic 的 `int | None` 之类把约束放在非 null 分支上；两边的约束一起生效
  const variants = Array.isArray(property.anyOf) ? property.anyOf : property.oneOf;
  const nonNull = Array.isArray(variants) ? variants.filter((variant) => variant?.type !== "null") : [];
  const branch = nonNull.length === 1 ? nonNull[0] : undefined;
  const branches =
    typeof branch === "object" && branch !== null && !Array.isArray(branch) ? [property, branch] : [property];
  // Draft-04 / OpenAPI 3.0 用布尔 exclusiveMinimum/exclusiveMaximum 表达排他
  const schemas = branches.map((entry) => ({
    ...entry,
    ...(entry.exclusiveMinimum === true ? { minimum: undefined, exclusiveMinimum: entry.minimum } : {}),
    ...(entry.exclusiveMaximum === true ? { maximum: undefined, exclusiveMaximum: entry.maximum } : {}),
  }));
  const tags = [];
  const isInteger = (type) => type === "integer" || (Array.isArray(type) && type.includes("integer"));
  if (schemas.some((entry) => isInteger(entry.type))) tags.push("@integer");
  for (const keyword of TAG_KEYWORDS) {
    const values = schemas.map((entry) => entry[keyword]);
    if (LOWER_BOUNDS.has(keyword) || UPPER_BOUNDS.has(keyword)) {
      const numbers = values.filter((value) => typeof value === "number");
      if (numbers.length === 0) continue;
      tags.push(`@${keyword} ${LOWER_BOUNDS.has(keyword) ? Math.max(...numbers) : Math.min(...numbers)}`);
      continue;
    }
    for (const value of new Set(values)) {
      if (typeof value === "number" || typeof value === "string") tags.push(`@${keyword} ${value}`);
    }
  }
  if (schemas.some((entry) => entry.uniqueItems === true)) tags.push("@uniqueItems");
  // 注解（不像约束）只来自属性自己
  if (property.default !== undefined && property.default !== null) {
    tags.push(`@default ${JSON.stringify(property.default)}`);
  }
  if (property.deprecated === true) tags.push("@deprecated");
  return tags
    .filter((tag) => tag.length <= MAX_TAG_CHARS)
    .map((tag) => tag.replace(LINE_TERMINATORS, (char) => `\\u${char.charCodeAt(0).toString(16).padStart(4, "0")}`))
    .join(" ");
}

function propertyKey(name) {
  return IDENTIFIER.test(name) ? name : JSON.stringify(name);
}

function objectType(schema, context) {
  const properties =
    typeof schema.properties === "object" && schema.properties !== null && !Array.isArray(schema.properties)
      ? schema.properties
      : {};
  const required = new Set(Array.isArray(schema.required) ? schema.required : []);
  const names = Object.keys(properties).sort();
  const members = names.map((name) => {
    const optional = required.has(name) ? "" : "?";
    return `${propertyKey(name)}${optional}: ${toType(properties[name], context)};`;
  });
  const additional = schema.additionalProperties;
  if (additional !== undefined && additional !== false) {
    const type = additional === true ? "unknown" : toType(additional, context);
    members.push(`[key: string]: ${type};`);
  } else if (additional === undefined && names.length === 0) {
    members.push("[key: string]: unknown;");
  }
  if (members.length === 0) return "{}";
  const comments = names.map((name) => {
    const lines = descriptionOf(properties[name])
      .split(LINE_TERMINATORS)
      .map((line) => line.trim())
      .filter(Boolean);
    const tags = context.tags ? constraintTags(properties[name]) : "";
    return tags ? [...lines, tags] : lines;
  });
  if (!comments.some((comment) => comment.length > 0)) return `{ ${members.join(" ")} }`;

  const lines = ["{"];
  comments.forEach((comment, index) => {
    for (const line of comment) lines.push(`${INDENT}// ${line}`);
    lines.push(`${INDENT}${members[index].replaceAll("\n", `\n${INDENT}`)}`);
  });
  for (const member of members.slice(names.length)) lines.push(`${INDENT}${member}`);
  lines.push("}");
  return lines.join("\n");
}
