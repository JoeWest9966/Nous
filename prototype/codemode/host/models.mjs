// #161 阶段 3：Code Mode 的 `models.*`（工具面的一部分，不是新扩展）。
//
// 上游把 `models.*` 分成两半（`pi-durable/src/codemode/models.ts`）：
// - **catalog**（`models.getModelsOfType` / `getAvailableOfType` / `getModelOfType`）是宿主
//   global，纯查询，答案来自 run 启动时的 catalog 快照；
// - **`models.classify` / `models.generateImages`** 是**付费副作用**，所以各自是一次内部
//   工具调用（上游名字 `pi.codemode.models.classify` / `…generateImages`，`callers:["tools"]`、
//   对脚本隐藏），走 nested `pi.tool` 任务：有任务身份、live 行、abort、用量与 replay 策略。
//
// 宿主（沙箱侧）能做的、也是这里做死的：
// - catalog 查询 + 参数/上下文形状校验（错误文案照上游，脚本看到的是真实错误）；
// - 把一次 `models.classify(...)` 呈现成**内部工具调用**的 durable 视图
//   （`fn: tools.pi.codemode.models.classify`、`args: [{ model: {provider,id}, context }]`）——
//   驱动方照 nested 任务执行，不伪造成功；
// - 能力缺席（run 没给 catalog / 显式关闭某能力 / 模型不在对应类型里）在**起调用之前**
//   就拒绝成真实错误（脚本收到 reject），不落一个假的 nested 任务。
// provider 自己不支持某能力（真实 API 报错）不归宿主：那由 durable 的工具结果如实回传
// （内部工具声明了 structuredOutputSchema，`stopReason !== "stop"` 是**带 errorMessage 的值**，
// 与上游 `modelResult` 同形，不是静默成功）。
export const CODEMODE_INTERNAL_PREFIX = "pi.codemode.";
export const CLASSIFY_TOOL = `${CODEMODE_INTERNAL_PREFIX}models.classify`;
export const GENERATE_IMAGES_TOOL = `${CODEMODE_INTERNAL_PREFIX}models.generateImages`;

/** 脚本的 global 名 -> 内部工具名。 */
export const MODEL_CALLS = {
  "models.classify": CLASSIFY_TOOL,
  "models.generateImages": GENERATE_IMAGES_TOOL,
};

/** catalog 的三个 global（`models` 命名空间）。 */
export const CATALOG_GLOBALS = [
  "models.getModelsOfType",
  "models.getAvailableOfType",
  "models.getModelOfType",
];

/** 一次脚本最多同时在飞的 classify/generateImages 调用数（上游同数；见 README 的边界说明）。 */
export const MAX_CONCURRENT_MODEL_CALLS = 4;

const MODEL_TYPES = new Set(["chat", "image", "classifier"]);

/** 脚本的 `models.classify` / `models.generateImages` 调用吗？ */
export function isModelCall(fn) {
  return Object.hasOwn(MODEL_CALLS, fn);
}

/** 这个 global 对应的内部工具名（不是 model 调用就给 undefined）。 */
export function internalToolOf(fn) {
  return MODEL_CALLS[fn];
}

function isRecord(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** 模型信息给脚本前去掉 `headers`（配置里的 header 可能带凭据）。 */
function toModelInfo(model) {
  const info = { ...model };
  delete info.headers;
  return JSON.parse(JSON.stringify(info));
}

function describeValue(value) {
  if (value === undefined || value === null) return String(value);
  if (Array.isArray(value)) return value.length === 0 ? "an empty array" : "an array";
  if (typeof value === "object") {
    const keys = Object.keys(value);
    if (keys.length === 0) return "{}";
    return `{ ${keys.slice(0, 6).join(", ")}${keys.length > 6 ? ", ..." : ""} }`;
  }
  return typeof value === "string" ? "a string" : `a ${typeof value}`;
}

function withArticle(word) {
  return `${/^[aeiou]/.test(word) ? "an" : "a"} ${word}`;
}

function toModelType(value) {
  if (typeof value === "string" && MODEL_TYPES.has(value)) return value;
  throw new Error(`Unknown model type ${JSON.stringify(value)}. Use "chat", "image", or "classifier".`);
}

function toProvider(value) {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string") throw new Error("provider must be a string");
  return value;
}

/**
 * 规范化 catalog 快照：`{ chat: [...], image: [...], classifier: [...],
 * available?: { chat: [...], ... } }`。`available` 缺省 = 三类都可用。
 * catalog 缺席（帧里没有 `models`）= `null`：所有 `models.*` 都以真实错误关闭。
 */
export function normalizeCatalog(input) {
  if (input === undefined || input === null) return null;
  if (!isRecord(input)) throw new Error("begin models must be an object");
  const catalog = { chat: [], image: [], classifier: [], available: null };
  for (const type of MODEL_TYPES) {
    const list = input[type];
    if (list === undefined) continue;
    if (!Array.isArray(list)) throw new Error(`models.${type} must be an array`);
    list.forEach((model, index) => {
      if (!isRecord(model) || typeof model.provider !== "string" || typeof model.id !== "string") {
        throw new Error(`models.${type}[${index}] must be an object with provider and id`);
      }
    });
    catalog[type] = list;
  }
  if (isRecord(input.available)) {
    catalog.available = {};
    for (const type of MODEL_TYPES) {
      const list = input.available[type];
      if (list === undefined) continue;
      if (!Array.isArray(list)) throw new Error(`models.available.${type} must be an array`);
      list.forEach((model, index) => {
        if (!isRecord(model) || typeof model.provider !== "string" || typeof model.id !== "string") {
          throw new Error(`models.available.${type}[${index}] must be an object with provider and id`);
        }
      });
      catalog.available[type] = list.map((model) => `${model.provider}/${model.id}`);
    }
  }
  return catalog;
}

function findModel(catalog, type, provider, id) {
  return catalog[type].find((model) => model.provider === provider && model.id === id);
}

function isAvailable(catalog, type, provider, id) {
  if (catalog.available === null) return true;
  const list = catalog.available[type];
  if (list === undefined) return false;
  return list.includes(`${provider}/${id}`);
}

/** catalog 的三个 global：纯查询，答案来自 run 的 catalog 快照。 */
export function catalogFunctions(catalog) {
  const requireCatalog = () => {
    if (catalog === null) {
      throw new Error(
        "models.* is not available in this run: the host was given no model catalog.",
      );
    }
    return catalog;
  };
  return {
    "models.getModelsOfType"(type, provider) {
      const c = requireCatalog();
      const t = toModelType(type);
      const p = toProvider(provider);
      return c[t].filter((model) => p === undefined || model.provider === p).map(toModelInfo);
    },
    "models.getAvailableOfType"(type, provider) {
      const c = requireCatalog();
      const t = toModelType(type);
      const p = toProvider(provider);
      return c[t]
        .filter((model) => p === undefined || model.provider === p)
        .filter((model) => isAvailable(c, t, model.provider, model.id))
        .map(toModelInfo);
    },
    "models.getModelOfType"(type, provider, id) {
      const c = requireCatalog();
      const t = toModelType(type);
      if (typeof provider !== "string" || typeof id !== "string") {
        throw new Error(
          `models.getModelOfType(type, provider, id) expects three strings, got (${[type, provider, id]
            .map(describeValue)
            .join(", ")}). The provider and the id are separate arguments, for example models.getModelOfType("classifier", "typesafe", "jev-latest").`,
        );
      }
      const model = findModel(c, t, provider, id);
      return model === undefined ? undefined : toModelInfo(model);
    },
  };
}

const CLASSIFIER_CONTEXT_SHAPE =
  '{ state: { ... }, images?: [{ type: "image", data: <base64>, mimeType }], questions: { <id>: { type: "choice", instructions, criteria: { <label>: <meaning> } } | { type: "score", instructions, criteria: [<lowest level>, ..., <highest level>] } | { type: "bool", instructions, criteria: { true: <meaning>, false: <meaning> } } } }';

const IMAGES_CONTEXT_SHAPE =
  "{ input: [{ type: \"text\", text: <prompt> }, ...optional { type: \"image\", data: <base64>, mimeType } references] }";

function checkClassifierContext(context) {
  const fail = (problem) =>
    new Error(`models.classify() ${problem}. Expected context: ${CLASSIFIER_CONTEXT_SHAPE}.`);
  if (!isRecord(context)) {
    throw fail(`expects a context object as its second argument, got ${describeValue(context)}`);
  }
  if (!isRecord(context.state)) {
    throw fail(`context.state must be an object, got ${describeValue(context.state)}`);
  }
  const { images } = context;
  if (images !== undefined) {
    if (!Array.isArray(images)) {
      throw fail(`context.images must be an array, got ${describeValue(images)}`);
    }
    images.forEach((image, index) => {
      if (
        !isRecord(image) ||
        image.type !== "image" ||
        typeof image.data !== "string" ||
        typeof image.mimeType !== "string"
      ) {
        throw fail(`context.images[${index}] must be an image block, got ${describeValue(image)}`);
      }
    });
  }
  const { questions } = context;
  if (!isRecord(questions) || Object.keys(questions).length === 0) {
    throw fail(`context.questions must map question IDs to questions, got ${describeValue(questions)}`);
  }
  const isStrings = (values) => values.length > 0 && values.every((value) => typeof value === "string");
  for (const [id, question] of Object.entries(questions)) {
    const at = `context.questions.${id}`;
    if (!isRecord(question)) throw fail(`${at} must be a question object, got ${describeValue(question)}`);
    if (typeof question.instructions !== "string") throw fail(`${at}.instructions must be a string`);
    const { criteria } = question;
    if (question.type === "choice") {
      if (!isRecord(criteria) || !isStrings(Object.values(criteria))) {
        throw fail(`${at} is a "choice" question, so criteria must map each label to its meaning`);
      }
    } else if (question.type === "score") {
      if (!Array.isArray(criteria) || !isStrings(criteria)) {
        throw fail(`${at} is a "score" question, so criteria must list the levels as strings, lowest first`);
      }
    } else if (question.type === "bool") {
      if (!isRecord(criteria) || typeof criteria.true !== "string" || typeof criteria.false !== "string") {
        throw fail(`${at} is a "bool" question, so criteria must be { true: string, false: string }`);
      }
    } else {
      throw fail(`${at}.type must be "choice", "score", or "bool", got ${JSON.stringify(question.type)}`);
    }
  }
  return context;
}

function checkImagesContext(context) {
  const fail = (problem) =>
    new Error(`models.generateImages() ${problem}. Expected context: ${IMAGES_CONTEXT_SHAPE}.`);
  if (!isRecord(context)) {
    throw fail(`expects a context object as its second argument, got ${describeValue(context)}`);
  }
  const { input } = context;
  if (!Array.isArray(input) || input.length === 0) {
    throw fail(`context.input must be a non-empty array of blocks, got ${describeValue(input)}`);
  }
  input.forEach((block, index) => {
    if (isRecord(block) && block.type === "text" && typeof block.text === "string") return;
    if (
      isRecord(block) &&
      block.type === "image" &&
      typeof block.data === "string" &&
      typeof block.mimeType === "string"
    ) {
      return;
    }
    throw fail(`context.input[${index}] must be a text or image block, got ${describeValue(block)}`);
  });
  return context;
}

function resolveModelRef(name, type, model, catalog) {
  const listHint = `List the ${type} models you can use with models.getAvailableOfType("${type}").`;
  if (!isRecord(model) || typeof model.provider !== "string" || typeof model.id !== "string") {
    const undefinedHint =
      model === undefined || model === null
        ? " models.getModelOfType() returns undefined for an unknown provider or id."
        : "";
    throw new Error(
      `${name}() expects ${withArticle(type)} model as its first argument, got ${describeValue(model)}.${undefinedHint} ${listHint}`,
    );
  }
  const { provider, id } = model;
  const resolved = findModel(catalog, type, provider, id);
  if (resolved !== undefined) {
    if (!isAvailable(catalog, type, provider, id)) {
      throw new Error(
        `${provider}/${id} has no configured auth for ${type} models. ${listHint}`,
      );
    }
    return { provider, id };
  }
  const actualType = [...MODEL_TYPES].find(
    (other) => other !== type && findModel(catalog, other, provider, id) !== undefined,
  );
  throw new Error(
    actualType
      ? `"${provider}/${id}" is ${withArticle(actualType)} model, not ${withArticle(type)} model. ${listHint}`
      : `Unknown ${type} model "${provider}/${id}". ${listHint}`,
  );
}

/**
 * 宿主侧闸门：一次 `models.*` 调用能不能起一个内部工具任务。
 * `{ ok: true, args }` 时 `args` 是内部工具的参数（durable 视图）；
 * `{ ok: false, message }` 是脚本该收到的真实错误（宿主当场 reject，不落 nested 任务）。
 */
export function modelCallGate(fn, rawArgs, { catalog, capabilities }) {
  const internal = internalToolOf(fn);
  if (internal === undefined) return { ok: true, args: rawArgs };
  if (catalog === null) {
    return {
      ok: false,
      message: `${fn}() is not available in this run: the host was given no model catalog.`,
    };
  }
  const flags = capabilities?.models;
  const allowed = typeof flags === "object" && flags !== null ? flags : {};
  const kind = fn === "models.classify" ? "classify" : "generateImages";
  if (allowed[kind] === false || capabilities?.models === false) {
    return {
      ok: false,
      message: `${fn}() is not available in this run: its capability is turned off for this workspace.`,
    };
  }
  const args = Array.isArray(rawArgs) ? rawArgs : [];
  const [model, context] = args;
  try {
    if (fn === "models.classify") {
      const ref = resolveModelRef(fn, "classifier", model, catalog);
      return { ok: true, args: [{ model: ref, context: checkClassifierContext(context) }] };
    }
    const ref = resolveModelRef(fn, "image", model, catalog);
    return { ok: true, args: [{ model: ref, context: checkImagesContext(context) }] };
  } catch (error) {
    return { ok: false, message: String(error instanceof Error ? error.message : error) };
  }
}

/** `models.generateImages()` 结果里的 image block 数（决定要不要提醒脚本没展示图片）。 */
export function countImages(value) {
  const output = isRecord(value) ? value.output : undefined;
  if (!Array.isArray(output)) return 0;
  return output.filter((item) => isRecord(item) && item.type === "image").length;
}
