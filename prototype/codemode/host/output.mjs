// #161 阶段 3：脚本输出缓冲、`text()` / `image()` / `console.*` 的内容类型，以及结果
// 的排版（token 截断 + 完整输出临时文件）。
//
// 对齐上游：`pi-codemode` 的 prelude（输出项是 `{type:"text",text,console?}` /
// `{type:"image",data,mimeType}`，image 必须是 PNG/JPEG/GIF/WebP 的 base64 data URI）与
// `pi-durable/src/codemode/output.ts` 的 `formatResult`（`==> text N/M <==` 标记、
// `<console_output>` 块、token 预算内的首尾截断、完整文本落 `output.txt`、图片落
// `image-N.ext` 并在旁边给出路径、失败时附「已做过的调用」摘要）。
//
// 边界：文件的**能力**由执行环境给（`write` 注入）。宿主默认写 `os.tmpdir()`；驱动方
// 显式关掉（`capabilities.outputFiles:false`）时不写，排版里如实写「无法保存」，不伪造路径。
import { mkdir, mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

/** 默认输出 token 预算（上游同数）。 */
export const DEFAULT_MAX_OUTPUT_TOKENS = 10_000;
/** 估算 token 的字符数（上游同数）。 */
const CHARS_PER_TOKEN = 4;
/** Harness 的输出上限；脚本自己的 token 预算先起作用，这里只兜「跑飞」。 */
export const OUTPUT_LIMITS = { maxBytes: 4 * 1024 * 1024, maxLines: 100_000 };

/**
 * 解析驱动方下发的 `outputLimits`（生产工具声明的 `outputLimits`，票 §8）：只许正整数；
 * 缺省用 [`OUTPUT_LIMITS`]；不合法就明确拒（`bad_limits`），不静默取默认值。
 */
export function resolveOutputLimits(input) {
  if (input === undefined || input === null) return { ...OUTPUT_LIMITS };
  if (typeof input !== "object" || Array.isArray(input)) {
    const error = new Error("outputLimits must be an object with maxBytes/maxLines");
    error.code = "bad_limits";
    throw error;
  }
  const limits = { ...OUTPUT_LIMITS };
  for (const key of ["maxBytes", "maxLines"]) {
    const value = input[key];
    if (value === undefined) continue;
    if (typeof value !== "number" || !Number.isSafeInteger(value) || value <= 0) {
      const error = new Error(`outputLimits.${key} must be a positive safe integer`);
      error.code = "bad_limits";
      throw error;
    }
    limits[key] = value;
  }
  return limits;
}

const IMAGE_EXTENSIONS = {
  "image/png": ".png",
  "image/jpeg": ".jpg",
  "image/gif": ".gif",
  "image/webp": ".webp",
};

export class OutputLimitError extends Error {
  constructor(message) {
    super(message);
    this.code = "budget_output";
  }
}

/**
 * `image()` 的参数 → `{data, mimeType}`。非法输入是脚本可捕获的 TypeError；远程 URL
 * 明确拒绝（tool output 里只收 base64 data URI），声明类型以**实际签名**为准。
 */
const IMAGE_HELPER_EXPECTS =
  'image expects a non-empty image URL string, an object with image_url, or an image block { type: "image", data, mimeType }';

function imageUrl(value) {
  if (typeof value === "string") return value;
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new TypeError(IMAGE_HELPER_EXPECTS);
  }
  if (value.image_url !== undefined) {
    if (typeof value.image_url !== "string") throw new TypeError(IMAGE_HELPER_EXPECTS);
    return value.image_url;
  }
  if (typeof value.type !== "string") throw new TypeError(IMAGE_HELPER_EXPECTS);
  if (value.type !== "image") {
    throw new TypeError(`image only accepts image blocks, got "${value.type}"`);
  }
  if (typeof value.data !== "string" || value.data === "") {
    throw new TypeError("image expected image block data");
  }
  if (value.data.toLowerCase().startsWith("data:")) return value.data;
  return `data:;base64,${value.data}`;
}

const IMAGE_SIGNATURES = [
  ["image/png", /^iVBORw0KGg/],
  ["image/jpeg", /^[/]9j[/](?!9)/],
  ["image/gif", /^R0lGOD[dl]h/],
  ["image/webp", /^UklG.{8}RUJQ/],
];

export function imageBlock(value) {
  const url = imageUrl(value);
  if (url === "") throw new TypeError(IMAGE_HELPER_EXPECTS);
  const colon = url.indexOf(":");
  const scheme = colon === -1 ? "" : url.slice(0, colon).toLowerCase();
  if (scheme === "http" || scheme === "https") {
    throw new TypeError(
      "remote image URLs are not supported in tool outputs. Pass a base64 data URI instead",
    );
  }
  const comma = url.indexOf(",");
  const header = comma === -1 ? [] : url.slice(colon + 1, comma).split(";");
  if (scheme !== "data" || comma === -1 || header.slice(1).every((part) => part.toLowerCase() !== "base64")) {
    throw new TypeError("invalid image output. Pass a base64 data URI instead");
  }
  const data = url.slice(comma + 1).replace(/\s+/g, "");
  if (data.length % 4 !== 0 || !/^[A-Za-z0-9+/]+={0,2}$/.test(data)) {
    throw new TypeError("invalid image output. The image data is not valid base64 (truncated or corrupted?)");
  }
  const head = data.slice(0, 16);
  const signature = IMAGE_SIGNATURES.find(([, pattern]) => pattern.test(head));
  if (!signature) {
    throw new TypeError("invalid image output. The image data is not a PNG, JPEG, GIF, or WebP image");
  }
  return { data, mimeType: signature[0] };
}

/** 与脚本 `text()` 同形：字符串原样，其他值紧凑 JSON。 */
export function valueText(value) {
  if (typeof value === "string") return value;
  if (value === undefined) return "undefined";
  const json = JSON.stringify(value);
  return json === undefined ? String(value) : json;
}

/** `console.*` 的参数格式化：字符串原样、Error 为 `Name: message`、其余 JSON。 */
export function consoleArg(value) {
  if (typeof value === "string") return value;
  if (value instanceof Error) return `${value.name}: ${value.message}`;
  const json = JSON.stringify(value);
  return json === undefined ? String(value) : json;
}

/** 一个 run 的输出：条目 + 字节数。超预算抛 [`OutputLimitError`]（脚本可捕获）。 */
export class OutputBuffer {
  constructor(limitBytes) {
    this.limitBytes = limitBytes;
    this.items = [];
    this.bytes = 0;
  }

  #push(item, bytes) {
    if (this.bytes + bytes > this.limitBytes) {
      throw new OutputLimitError(
        `output budget exceeded: ${this.bytes + bytes} > ${this.limitBytes} bytes`,
      );
    }
    this.items.push(item);
    this.bytes += bytes;
  }

  text(text, { console: isConsole = false } = {}) {
    const value = String(text);
    this.#push(
      isConsole ? { type: "text", text: value, console: true } : { type: "text", text: value },
      Buffer.byteLength(value, "utf8"),
    );
  }

  image({ data, mimeType }) {
    // base64 是 ASCII，字符数 = 字节数。
    this.#push({ type: "image", data, mimeType }, Buffer.byteLength(data, "utf8"));
  }

  /** 恢复驱动方持久化的缓冲（兼容阶段 1/2 的 `{kind:"text"|"console", text}` 形状）。 */
  restore(items) {
    if (!Array.isArray(items)) return;
    for (const item of items) {
      if (item === null || typeof item !== "object") continue;
      if (item.type === "image" && typeof item.data === "string") {
        this.#push({ type: "image", data: item.data, mimeType: String(item.mimeType ?? "image/png") },
          Buffer.byteLength(item.data, "utf8"));
        continue;
      }
      if (typeof item.text !== "string") continue;
      const isConsole = item.console === true || String(item.kind ?? "").startsWith("console");
      this.#push(
        isConsole ? { type: "text", text: item.text, console: true } : { type: "text", text: item.text },
        Buffer.byteLength(item.text, "utf8"),
      );
    }
  }
}

/** 写一个结果文件：返回 `{kind:"saved", path}` 或 `{kind:"failed", error}`（从不抛）。 */
export function createFileWriter({ dir } = {}) {
  let directory = dir;
  return async (name, data) => {
    try {
      directory ??= await mkdtemp(join(tmpdir(), "nous-codemode-"));
      // 显式给的 outputDir 可能还不存在：结果文件目录由宿主（执行环境）负责建。
      await mkdir(directory, { recursive: true });
      const path = join(directory, name);
      await writeFile(path, data);
      return { kind: "saved", path };
    } catch (error) {
      return { kind: "failed", error: error instanceof Error ? error.message : String(error) };
    }
  };
}

/** 关掉文件能力时的 writer：结果里如实写「无法保存」，不伪造路径。 */
export const noFiles = async () => ({
  kind: "failed",
  error: "no execution environment for output files",
});

/**
 * 排版脚本结果。`calls` 是脚本做过的**工具**调用（行：`{name,status,error?}`）。
 * 返回 `{content, fullOutputPath?}`。
 */
export async function formatResult({
  ok,
  value,
  output,
  error,
  generatedImages = 0,
  wallMs = 0,
  maxOutputTokens = DEFAULT_MAX_OUTPUT_TOKENS,
  calls = [],
  limits = OUTPUT_LIMITS,
  write = noFiles,
}) {
  const items = [...output];
  if (ok && value !== undefined) items.push({ type: "text", text: valueText(value) });
  const formatted = formatItems(items);
  if (!ok) formatted.push({ type: "text", text: `Script error:\n${formatError(error, calls)}` });
  if (generatedImages > 0 && !formatted.some((item) => item.type === "image")) {
    formatted.push({
      type: "text",
      text: `Note: models.generateImages() returned ${generatedImages} image${generatedImages === 1 ? "" : "s"} that the script did not show. Show each image block of result.output with image(block).`,
    });
  }
  const truncated = await truncate(joinAdjacentText(formatted), maxOutputTokens, limits, write);
  const content = joinAdjacentText(await saveImages(truncated.items, write));
  const header = `${ok ? "Script completed" : "Script failed"}\nWall time ${(wallMs / 1000).toFixed(1)} seconds\nOutput:\n`;
  return {
    content: [{ type: "text", text: header }, ...content],
    ...(truncated.fullOutputPath === undefined ? {} : { fullOutputPath: truncated.fullOutputPath }),
  };
}

/** 多个 text 条目用 `==> text N/M <==` 分区；console 行集中到最后一个 `<console_output>`。 */
function formatItems(output) {
  const total = output.filter((item) => item.type === "text" && !item.console).length;
  const items = [];
  const consoleLines = [];
  let index = 0;
  for (const item of output) {
    if (item.type === "image") items.push(item);
    else if (item.console) consoleLines.push(item.text);
    else {
      index++;
      items.push({
        type: "text",
        text: total > 1 ? `==> text ${index}/${total} <==\n${item.text}` : item.text,
      });
    }
  }
  if (consoleLines.length > 0) {
    items.push({ type: "text", text: `<console_output>\n${consoleLines.join("\n")}\n</console_output>` });
  }
  return items;
}

/** 相邻 text 条目拼起来，各部分各起一行（按最后一段判断，避免二次拼接的平方开销）。 */
function joinAdjacentText(items) {
  const joined = [];
  let parts = [];
  let lastPart = "";
  const flush = () => {
    if (parts.length > 0) joined.push({ type: "text", text: parts.join("") });
    parts = [];
    lastPart = "";
  };
  for (const item of items) {
    if (item.type !== "text") {
      flush();
      joined.push(item);
      continue;
    }
    if (lastPart !== "" && !lastPart.endsWith("\n")) {
      parts.push("\n");
      lastPart = "\n";
    }
    parts.push(item.text);
    if (item.text !== "") lastPart = item.text;
  }
  flush();
  return joined;
}

/** 截断后首/尾各留几行：总行数不超 Harness 的行上限（不拿固定 margin 拍脑袋）。 */
function headTailLines(limits) {
  const max = Math.max(1, Math.floor(limits.maxLines));
  // 上限只有 1 行时保尾（尾是「刚发生了什么」，比首更有用）
  if (max === 1) return { head: 0, tail: 1 };
  const head = Math.max(1, Math.floor((max - 1) / 2));
  return { head, tail: Math.max(1, max - 1 - head) };
}

/** token 预算：超了就把 text 条目合并成「首 + 尾」，完整文本落 `output.txt`。 */
async function truncate(items, maxTokens, limits, write) {
  const texts = items.filter((item) => item.type === "text").map((item) => item.text);
  const combined = texts.join("\n");
  const budget = Math.max(0, Math.min(maxTokens * CHARS_PER_TOKEN, Math.floor(limits.maxBytes / 4)));
  const { head: headLines, tail: tailLines } = headTailLines(limits);
  const lines = combined.split("\n").length;
  const overChars = combined.length > budget;
  const overLines = lines > Math.max(1, Math.floor(limits.maxLines));
  if (texts.length === 0 || (!overChars && !overLines)) {
    return { items: [...items] };
  }
  let head = "";
  let tail = "";
  if (overChars) {
    const headChars = Math.max(0, Math.floor(budget / 2));
    const tailChars = Math.max(0, budget - headChars);
    if (headChars > 0) head = combined.slice(0, headChars).split("\n").slice(0, headLines).join("\n");
    if (tailChars > 0) tail = combined.slice(-tailChars).split("\n").slice(-tailLines).join("\n");
  } else {
    head = combined.split("\n").slice(0, headLines).join("\n");
    tail = combined.split("\n").slice(-tailLines).join("\n");
  }
  const removed = combined.length - head.length - tail.length;
  let text = `Warning: truncated output (original token count: ${Math.ceil(combined.length / CHARS_PER_TOKEN)})\nTotal output lines: ${lines}\n\n${head}…${Math.ceil(removed / CHARS_PER_TOKEN)} tokens truncated…${tail}`;
  const spilled = await write("output.txt", combined);
  text +=
    spilled.kind === "saved"
      ? `\n\n[Full output: ${spilled.path} (read with offset/limit)]`
      : `\n\n[Could not save the full output: ${spilled.error}]`;
  return {
    items: [{ type: "text", text }, ...items.filter((item) => item.type === "image")],
    ...(spilled.kind === "saved" ? { fullOutputPath: spilled.path } : {}),
  };
}

/** 每张图片落一个文件并在它前面加一行路径；同一张图出现两次只落一次。 */
async function saveImages(items, write) {
  const labels = new Map();
  const label = async ({ data, mimeType }, index) => {
    const bytes = Buffer.from(data, "base64");
    const kind = `${mimeType}, ${bytes.length} bytes`;
    const saved = await write(`image-${index}${IMAGE_EXTENSIONS[mimeType] ?? ".bin"}`, bytes);
    return saved.kind === "saved"
      ? `[Image saved to ${saved.path} (${kind})]`
      : `[Image (${kind}) could not be saved: ${saved.error}]`;
  };
  const result = await Promise.all(
    items.map(async (item) => {
      if (item.type !== "image") return [item];
      let pending = labels.get(item.data);
      if (pending === undefined) {
        pending = label(item, labels.size + 1);
        labels.set(item.data, pending);
      }
      return [{ type: "text", text: await pending }, item];
    }),
  );
  return result.flat();
}

/** 失败结果的错误段：错误正文 + 「失败前做过的调用」（不撤销，但要如实交代）。 */
function formatError(error, calls) {
  const kind = error?.kind ?? "script";
  const message = error?.message ?? "the script failed";
  const head =
    kind === "script"
      ? (error?.stack ?? `Error: ${message}`)
      : kind === "timeout"
        ? `Script timed out: ${message}`
        : kind === "aborted"
          ? `Script aborted: ${message}`
          : `Script sandbox failed: ${message}`;
  const summary =
    calls.length === 0
      ? "No tool calls were made."
      : `Tool calls made before the failure (they are not undone): ${calls
          .map((call) => `${call.name} (${call.status})`)
          .join(", ")}`;
  return `${head}\n\n${summary}`;
}
