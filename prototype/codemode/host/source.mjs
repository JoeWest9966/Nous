// #161 阶段 3：脚本源的 options 行（`// @options: {...}`）。
//
// 与上游 `@earendil-works/pi-codemode/source` 的 `parseCodemodeSource` 逐条对齐（错误文案
// 也照抄，便于差分）：可选的**首行** options、只认 `max_output_tokens` / `timeout_ms`、
// 未知字段报错而不是静默忽略、空脚本报错、options 行不在首行报错。
// 不装 quickjs：这段是薄适配，语义在本仓自己的判据里（tests/options.mjs）。
export const CODEMODE_OPTIONS_PREFIX = "// @options:";

/**
 * 脚本源码的 Lark grammar（上游 `pi-codemode/src/source.ts` 的 `CODEMODE_SOURCE_GRAMMAR`）。
 * 它只固定**选项行的形状**；options JSON 与代码本身仍由 `parseCodemodeSource` 校验。
 * 宿主把它作为 `constrainedSampling` 声明露给驱动方（上游 `createCodemodeTool` 同形），
 * provider 支持时由 pi-ai 那一层应用 —— 宿主不假装自己是 provider。
 */
export const CODEMODE_SOURCE_GRAMMAR = String.raw`
start: options_source | plain_source
options_source: OPTIONS_LINE NEWLINE SOURCE
plain_source: SOURCE

OPTIONS_LINE: /[ \t]*\/\/ @options:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
`;

/** 工具的 `constrainedSampling` 声明（`{type:"grammar", variants:{openai_lark: …}}`）。 */
export function constrainedSamplingDeclaration() {
  return { type: "grammar", variants: { openai_lark: CODEMODE_SOURCE_GRAMMAR } };
}

const SUPPORTED_FIELDS = ["max_output_tokens", "timeout_ms"];
const SUPPORTED_FIELDS_TEXT = "`max_output_tokens` and `timeout_ms`";
/** `setTimeout` 支持的最大延迟，同样是 `timeout_ms` 的上界。 */
const MAX_TIMEOUT_MS = 2_147_483_647;

export class CodemodeSourceError extends Error {
  constructor(message) {
    super(message);
    this.name = "CodemodeSourceError";
    this.code = "bad_options";
  }
}

function isSafeInteger(value) {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function parseOptions(directive) {
  if (directive === "") {
    throw new CodemodeSourceError(
      `@options must be a JSON object with supported fields ${SUPPORTED_FIELDS_TEXT}`,
    );
  }
  let value;
  try {
    value = JSON.parse(directive);
  } catch (error) {
    throw new CodemodeSourceError(
      `@options must be valid JSON with supported fields ${SUPPORTED_FIELDS_TEXT}: ${
        error instanceof Error ? error.message : String(error)
      }`,
    );
  }
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new CodemodeSourceError(
      `@options must be a JSON object with supported fields ${SUPPORTED_FIELDS_TEXT}`,
    );
  }
  for (const key of Object.keys(value)) {
    if (!SUPPORTED_FIELDS.includes(key)) {
      throw new CodemodeSourceError(
        `@options only supports ${SUPPORTED_FIELDS_TEXT}; got \`${key}\``,
      );
    }
  }
  const options = {};
  const { max_output_tokens, timeout_ms } = value;
  if (max_output_tokens !== undefined) {
    if (!isSafeInteger(max_output_tokens)) {
      throw new CodemodeSourceError(
        "@options field `max_output_tokens` must be a non-negative safe integer",
      );
    }
    options.maxOutputTokens = max_output_tokens;
  }
  if (timeout_ms !== undefined) {
    if (!isSafeInteger(timeout_ms) || timeout_ms === 0 || timeout_ms > MAX_TIMEOUT_MS) {
      throw new CodemodeSourceError(
        `@options field \`timeout_ms\` must be a positive integer up to ${MAX_TIMEOUT_MS}`,
      );
    }
    options.timeoutMs = timeout_ms;
  }
  return options;
}

/**
 * 拆出可选的 `// @options: {...}` 首行。空输入、非法 options、options 行不在首行
 * （否则会被无声忽略）都抛 [`CodemodeSourceError`]。
 */
export function parseCodemodeSource(input) {
  if (typeof input !== "string" || input.trim() === "") {
    throw new CodemodeSourceError(
      'Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {"max_output_tokens": 1000}`.',
    );
  }
  const lines = input.split("\n");
  const misplaced = lines.findIndex(
    (line, index) => index > 0 && line.trimStart().startsWith(CODEMODE_OPTIONS_PREFIX),
  );
  if (misplaced !== -1) {
    throw new CodemodeSourceError(
      `The ${CODEMODE_OPTIONS_PREFIX} line must be the first line of the input; found one on line ${misplaced + 1}`,
    );
  }
  const newline = input.indexOf("\n");
  const firstLine = lines[0].replace(/\r$/, "");
  const trimmed = firstLine.trimStart();
  if (!trimmed.startsWith(CODEMODE_OPTIONS_PREFIX)) return { code: input, options: {} };
  const code = newline === -1 ? "" : input.slice(newline);
  if (code.trim() === "") {
    throw new CodemodeSourceError(
      "The @options line must be followed by JavaScript source on subsequent lines",
    );
  }
  return {
    code,
    options: parseOptions(trimmed.slice(CODEMODE_OPTIONS_PREFIX.length).trim()),
  };
}
