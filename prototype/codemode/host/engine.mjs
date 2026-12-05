// #161 阶段 3：一个 run 的宿主侧状态机。包住 djs Sandbox/Run，只做四件事：
//   begin / settle / advance / snapshot|loadSnapshot，
// 外加脚本面（options 行、store/load、text/image/console/exit、工具发现、models.*）、
// 预算闸与审计。**绝不执行工具**：async 工具函数只注册为「名字占位」，host-driven run
// 从不调用它们（djs 契约：call 只进 run.calls，等宿主 settle）；万一被调用（负向哨兵），
// 立刻报 host_boundary_violation 并作废整个宿主。
//
// 阶段 3 在阶段 1 结构上加的东西，全部是**可独立于 durable store 的功能面**：
// - `// @options:`（source.mjs）→ max_output_tokens 进结果排版、timeout_ms 进 deadline；
// - `store`/`load`（store.mjs）→ 只缓冲 `{set,delete}`，成功终态才交给驱动方提交；
// - `text`/`image`/`console.*`（output.mjs）→ 结构化输出项（image 不伪造：没能力就报错）；
// - `searchTools`/`describeTool`/`describeNamespace`（tools.mjs）→ 答案来自 run 的 Start 面；
// - `models.*`（models.mjs）→ catalog 是 global，classify/generateImages 呈现成内部工具调用，
//   能力缺席/模型不存在在起调用之前就拒绝成真实错误；
// - 结果排版：token 截断 + 完整输出临时文件 + 失败时的已完成调用摘要。
import { createHash } from "node:crypto";
import { RunExit, Sandbox, SandboxError } from "@earendil-works/djs";

import { constrainedSamplingDeclaration, parseCodemodeSource } from "./source.mjs";
import { DEFAULT_INLINE_BUDGET, codemodeSection } from "./declarations.mjs";
import { StoreBuffer } from "./store.mjs";
import {
  DEFAULT_MAX_OUTPUT_TOKENS,
  OUTPUT_LIMITS,
  OutputBuffer,
  OutputLimitError,
  consoleArg,
  createFileWriter,
  formatResult,
  imageBlock,
  noFiles,
  resolveOutputLimits,
  valueText,
} from "./output.mjs";
import {
  aliasesOf,
  allTools,
  declaredTools,
  discoveryFunctions,
  missingMemberMessage,
  normalizeFace,
  normalizeNamespaces,
} from "./tools.mjs";
import {
  CATALOG_GLOBALS,
  CODEMODE_INTERNAL_PREFIX,
  MAX_CONCURRENT_MODEL_CALLS,
  MODEL_CALLS,
  catalogFunctions,
  countImages,
  internalToolOf,
  isModelCall,
  modelCallGate,
  normalizeCatalog,
} from "./models.mjs";

export const DJS_VERSION = "0.3.1";

// 工具面（阶段 1 的假工具名；阶段 2 换成生产 pi.tool 面的名字注册，形状不变）
export const TOOL_IDENTITIES = ["tools.double", "tools.concat", "tools.fail"];

const ARGS_PREVIEW_CHARS = 200;
const ERROR_PREVIEW_CHARS = 500;
/** 一次 advance 里模型调用被拒的轮次上限（只在契约被破坏时用；正常由 fuel/deadline 兜底）。 */
const MAX_REFUSAL_ROUNDS = 64;

function cut(text, max) {
  return text.length > max ? `${text.slice(0, max - 3)}...` : text;
}

export class RunHost {
  constructor(runId, budgets, audit, options = {}) {
    this.id = runId;
    this.budgets = budgets;
    this.audit = audit;
    this.sandbox = null;
    this.run = null;
    this.deadlineAt = 0;
    this.stopped = false; // abort
    this.replaying = false; // begin(deliveries) 期间 text/image/console 是无副作用重放桩
    this.toolFace = null; // 下发/恢复的工具面（null = 阶段 1 默认面）
    this.face = normalizeFace(TOOL_IDENTITIES);
    this.namespaces = [];
    this.store = new StoreBuffer({});
    this.outputBuffer = new OutputBuffer(budgets.maxOutputBytes);
    this.catalog = null;
    this.modelsEnabled = false;
    this.capabilities = {};
    this.options = {};
    this.inlineBudget = DEFAULT_INLINE_BUDGET;
    this.declaration = undefined; // 本次 run 的 codemode system section（含 inline 预算）
    this.outputLimits = { ...OUTPUT_LIMITS };
    this.providerSupportsGrammar = false;
    this.admittedModels = new Set(); // 已放出槽位的内部模型调用 id（FIFO 准入账本）
    this.rows = new Map(); // VM call id -> 结果里展示的行
    this.violation = null; // { code, message } 预算违规先记，state 帧里结算
    this.generatedImages = 0;
    this.formatted = null; // 终态排版只算一次
    this.defaultFileWriter = options.outputDir ? createFileWriter({ dir: options.outputDir }) : null;
    this.fileWriter = this.defaultFileWriter ?? createFileWriter();
    this.wallStartedAt = Date.now();
    this.virtualNow = null;
  }

  // ── 面 / 沙箱选项 ─────────────────────────────────────────────────────────

  /**
   * 定下这次 run（或这次恢复）的 Start 数据：工具面、namespace、store 快照、
   * capabilities、catalog、输出缓冲。begin 与 loadSnapshot 用**同一份帧字段**，
   * 快照里按名字引用的 host function 才能对上（djs 拒载名字对不上的快照）。
   */
  #configure({
    tools,
    namespaces,
    store,
    storeWrites,
    capabilities,
    models,
    output,
    outputDir,
    inlineBudget,
    outputLimits,
  }) {
    this.toolFace = Array.isArray(tools) ? tools : null;
    this.face = normalizeFace(this.toolFace ?? TOOL_IDENTITIES);
    this.namespaces = normalizeNamespaces(namespaces, this.face);
    // 声明段：deferred/hidden 的排除在 declaredTools()/normalizeFace()，这里只渲染 + 预算。
    this.inlineBudget =
      typeof inlineBudget === "number" && Number.isSafeInteger(inlineBudget) && inlineBudget >= 0
        ? inlineBudget
        : DEFAULT_INLINE_BUDGET;
    this.declaration = codemodeSection(declaredTools(this.face), this.namespaces, this.inlineBudget);
    // Harness 的 outputLimits（工具声明的 4 MiB / 100k 行）；不合法在起沙箱之前就拒。
    this.outputLimits = resolveOutputLimits(outputLimits);
    // grammar 只在驱动方声明 provider 支持时才算「已应用」；不支持就照常做参数校验。
    this.providerSupportsGrammar = capabilities?.constrainedSampling === true;
    this.store = new StoreBuffer(store ?? {});
    if (storeWrites !== undefined) this.store.restoreWrites(storeWrites);
    this.catalog = normalizeCatalog(models);
    this.capabilities = {
      image: capabilities?.image !== false,
      outputFiles: capabilities?.outputFiles !== false,
      models:
        capabilities?.models === undefined
          ? true
          : capabilities.models === false
            ? false
            : typeof capabilities.models === "object" && capabilities.models !== null
              ? { ...capabilities.models }
              : true,
    };
    // catalog 或缺省的 capabilities.models 都没有 → 这个 run 不提供 models 面。
    this.modelsEnabled =
      this.catalog !== null ||
      (capabilities?.models !== undefined && capabilities.models !== false);
    if (Array.isArray(output)) this.outputBuffer.restore(output);
    if (outputDir && typeof outputDir === "string") {
      this.fileWriter = createFileWriter({ dir: outputDir });
    } else {
      this.fileWriter = this.capabilities.outputFiles
        ? (this.defaultFileWriter ?? createFileWriter())
        : noFiles;
    }
  }

  /** max_output_tokens / timeout_ms 落到本次调用：timeout 取 options 与预算的较小者。 */
  #applyDeadline() {
    const timeout = this.options?.timeoutMs;
    const limit =
      timeout === undefined ? this.budgets.deadlineMs : Math.min(timeout, this.budgets.deadlineMs);
    this.effectiveDeadlineMs = limit;
    this.deadlineAt = Date.now() + limit;
  }

  #sandboxOptions() {
    const b = this.budgets;
    const self = this;
    const asyncFunctions = {};
    const boundary = (identity) => async () => {
      // 负向哨兵：host-driven run 永远不该走到这里（§3.2 / §10.3）
      self.violation = {
        code: "host_boundary_violation",
        message: `async host function ${identity} was invoked; codemode host must never execute tools`,
      };
      self.stopped = true;
      throw new Error("codemode host never executes tools");
    };
    for (const tool of this.face.registerable) asyncFunctions[tool.identity] = boundary(tool.identity);
    // models.classify / generateImages 也是 async host function（内部工具），同样从不被宿主调用。
    if (this.modelsEnabled) {
      for (const global of Object.keys(MODEL_CALLS)) asyncFunctions[global] = boundary(global);
    }

    const functions = {
      // 脚本面的输出助手：只进缓冲；重放期间是桩（原 run 已交过这份输出）。
      text: (value) => {
        if (self.replaying) return undefined;
        self.#guardOutput(() => self.outputBuffer.text(valueText(value)));
        return undefined;
      },
      image: (value) => {
        if (self.replaying) return undefined;
        if (!self.capabilities.image) {
          // 不伪造：宿主没有图片能力就给结构化「不支持」错误（脚本可捕获）。
          const error = new TypeError(
            "image() is not available in this run: the host has no image capability (capabilities.image = false).",
          );
          error.code = "unsupported_capability";
          throw error;
        }
        self.#guardOutput(() => self.outputBuffer.image(imageBlock(value)));
        return undefined;
      },
      // #161 2a：`exit()` 是宿主函数（djs RunExit）——脚本不可捕获的正常提前结束。
      exit: (value) => {
        throw new RunExit(value);
      },
      // store/load：只操作缓冲（store.mjs）。重放期间也照常写缓冲：阶段 2a 的重放路径
      // 不带回已缓存的写入，重跑是唯一真相（确定性保证逐字相同，见 PROTOCOL §3）。
      store: (key, value) => {
        self.store.write(key, value);
        return undefined;
      },
      load: (key) => self.store.read(key),
      ...discoveryFunctions(this.face, this.namespaces),
    };
    if (this.modelsEnabled) {
      // catalog 三个 global；没有 catalog 时它们也报真实错误（不是 ReferenceError）。
      Object.assign(functions, catalogFunctions(this.catalog));
    }

    const toolsGuard = missingMemberMessage(
      "tools",
      this.face.registerable.map((tool) => tool.jsName),
    );
    const modelsGuard = missingMemberMessage("models", modelMembers(this.modelsEnabled));

    return {
      deterministic: this.deterministic,
      typescript: true,
      frozenBuiltins: true,
      maxFuel: b.maxFuel,
      fuelSlice: b.fuelSlice,
      memoryLimit: b.memoryLimit,
      interrupt: () => self.stopped || Date.now() > self.deadlineAt,
      asyncFunctions,
      functions,
      // 注意：不开 djs 的 `jsonBoundary`。它会把脚本的 return 值在 VM 里做一次
      // `JSON.parse(JSON.stringify(v))`，64MB 字符串的往返要烧掉几百万 fuel —— 阶段 1 的
      // 负向哨兵（巨型结果必须被帧上限拦，而不是 fuel）会因此改道。上游的 JSON 往返契约
      // 由宿主在跨界处兑现：sync 助手的参数各自 stringify，工具参数/结果本来就是帧里的 JSON。
      aliases: aliasesOf(this.face),
      // `ALL_TOOLS`：宿主数据，不是 host function；快照按名字引用，恢复时必须再给同一份。
      values: { ALL_TOOLS: allTools(this.face) },
      missingMember: (namespace, member) =>
        toolsGuard(namespace, member) ?? modelsGuard(namespace, member),
      console: {
        log: (...args) => self.#consoleLine(args),
        info: (...args) => self.#consoleLine(args),
        warn: (...args) => self.#consoleLine(args),
        error: (...args) => self.#consoleLine(args),
        debug: (...args) => self.#consoleLine(args),
      },
    };
  }

  #consoleLine(args) {
    if (this.replaying) return;
    this.#guardOutput(() =>
      this.outputBuffer.text(args.map((arg) => consoleArg(arg)).join(" "), { console: true }),
    );
  }

  /** 输出预算命中：记违规、停 run，并把错误抛回脚本（脚本捕获也拦不住 run 结束）。 */
  #guardOutput(fn) {
    try {
      fn();
    } catch (error) {
      if (error instanceof OutputLimitError || error?.code === "budget_output") {
        this.violation = { code: "budget_output", message: String(error.message) };
        this.stopped = true;
      }
      throw error;
    }
  }

  // ── 引擎错误 → 预算/引擎错误码 ────────────────────────────────────────────

  #engineError(err) {
    // 预算违规优先于引擎给的 kind（输出超顶被脚本 catch 后 run 会被 interrupt 打死）
    if (this.violation) {
      const violation = this.violation;
      this.violation = null;
      this.audit.record(this.id, "budget_violation", violation);
      const error = new Error(violation.message);
      error.code = violation.code;
      return error;
    }
    if (err instanceof SandboxError) {
      const map = { fuel: "budget_fuel", memory: "budget_heap", aborted: "budget_deadline" };
      if (map[err.kind]) {
        const error = new Error(err.message);
        error.code = map[err.kind];
        return error;
      }
      if (err.kind === "threw" && /out of memory/i.test(String(err.message))) {
        const error = new Error(err.message);
        error.code = "budget_heap";
        return error;
      }
      const error = new Error(err.message);
      error.code = `engine_${err.kind}`;
      return error;
    }
    return err;
  }

  // ── begin：新脚本（deliveries 非空 = 拒绝快照后的重放路径） ──────────────────

  async begin({
    code,
    params = {},
    deliveries,
    startedAt,
    seed,
    filename,
    tools,
    namespaces,
    store,
    storeWrites,
    capabilities,
    models,
    output,
    outputDir,
    inlineBudget,
    outputLimits,
  }) {
    // `// @options:`：解析错误（空脚本 / 未知字段 / 不在首行）在起沙箱之前就是 bad_options。
    const parsed = parseCodemodeSource(code);
    this.code = code;
    this.options = parsed.options;
    this.#configure({
      tools,
      namespaces,
      store,
      storeWrites,
      capabilities,
      models,
      output,
      outputDir,
      inlineBudget,
      outputLimits,
    });
    // 帧是 JSON，BigInt 走不进来：seed 允许 number/string，统一转 BigInt
    this.deterministic = { startedAt: startedAt ?? 1700000000000, seed: BigInt(seed ?? 161) };
    this.#applyDeadline();
    this.sandbox = await Sandbox.create(this.#sandboxOptions());
    this.replaying = Array.isArray(deliveries) && deliveries.length > 0;
    const opts = { filename: filename ?? "codemode.js" };
    if (this.replaying) opts.deliveries = deliveries;
    try {
      this.run = this.sandbox.begin(parsed.code, params ?? {}, opts);
    } catch (err) {
      throw this.#engineError(err);
    } finally {
      this.replaying = false;
    }
    this.audit.record(this.id, "begin", {
      replay: Array.isArray(deliveries) && deliveries.length > 0,
      deliveries: deliveries?.length ?? 0,
      startedAt: this.deterministic.startedAt,
      seed: String(this.deterministic.seed),
      maxOutputTokens: this.options?.maxOutputTokens ?? DEFAULT_MAX_OUTPUT_TOKENS,
      timeoutMs: this.options?.timeoutMs ?? null,
    });
    await this.#settleRefusals();
    return this.#state();
  }

  // ── settle：驱动方（将来是 Rust 适配层拿着 NestedCallDoc 结果）交付 ──────────

  settle(callId, ok, value, properties, now, toolError) {
    if (!this.run) throw new Error("run not begun");
    // run.calls 是活视图（阶段 0 发现 2）：先拷贝再 settle
    const open = [...this.run.calls];
    const target = open.find((call) => call.id === callId);
    if (!target) {
      // 重复 settle 或未知 id：djs settle 本身是 no-op，但审计必须留痕
      this.audit.record(this.id, "settle_unknown", { callId });
      return { settled: false };
    }
    // 付费模型调用按槽位真串行：排队中的 id 还没被放出，settle 它是越权（no-op + 审计）。
    if (internalToolOf(target.fn) !== undefined && !this.admittedModels.has(target.id)) {
      this.audit.record(this.id, "settle_unknown", { callId, reason: "queued" });
      return { settled: false, queued: true };
    }
    const settlement = ok
      ? { ok: true, value }
      : { ok: false, value: rejectionError(value, properties) };
    if (typeof now === "number" && Number.isFinite(now)) {
      settlement.now = now;
      this.virtualNow = now;
    }
    this.run.settle(callId, settlement);
    // 槽位立刻释放：下一次 #presentCalls 按 FIFO 放出排在最前的那个。
    this.admittedModels.delete(callId);
    // `toolError`：结构化工具的错误结果即使 resolve，结果行仍是 error（上游 `finishRow`）。
    this.#finishRow(
      callId,
      ok && toolError !== true,
      ok && toolError === true
        ? (typeof value === "object" && value !== null
            ? (JSON.stringify(value) ?? "tool returned an error result")
            : String(value ?? "tool returned an error result"))
        : rejectionMessage(value, properties),
    );
    if (ok && target.fn === "models.generateImages") {
      this.generatedImages += countImages(value);
    }
    this.audit.record(this.id, "settle", {
      callId,
      fn: target.fn,
      ok,
      ...(toolError === true ? { toolError: true } : {}),
    });
    return { settled: true };
  }

  async advance() {
    if (!this.run) throw new Error("run not begun");
    await this.#advanceOnce();
    await this.#settleRefusals();
    return this.#state();
  }

  async #advanceOnce() {
    try {
      await this.run.advance({ yieldMs: 50 });
    } catch (err) {
      throw this.#engineError(err);
    }
  }

  /**
   * 模型调用的宿主侧闸门：能力缺席 / catalog 里没有这个模型 / 参数或上下文形状不对，
   * 都在**起嵌套任务之前**结算成真实错误（脚本的 promise reject），不伪造成功、也不留
   * 一个注定失败的空任务。通过闸门的调用留在 run.calls 里，由驱动方按内部工具执行。
   */
  async #settleRefusals() {
    let rounds = 0;
    while (this.run.state === "idle" && rounds++ < MAX_REFUSAL_ROUNDS) {
      let refused = 0;
      for (const call of [...this.run.calls]) {
        if (!isModelCall(call.fn)) continue;
        const gate = modelCallGate(call.fn, call.args, {
          catalog: this.catalog,
          capabilities: this.capabilities,
        });
        if (gate.ok) continue;
        const error = new Error(gate.message);
        // 被拒的调用仍进结果行（它能被脚本 catch 到，就该在「做过的调用」里交代），
        // 但从不变成 nested 任务：没有任务身份、没有副作用、没有 live 槽。
        this.#ensureRow(call.id, displayName(internalToolOf(call.fn) ?? call.fn), modelView(call.args).args);
        this.run.settle(call.id, { ok: false, value: error });
        this.#finishRow(call.id, false, gate.message);
        this.audit.record(this.id, "model_refused", {
          callId: call.id,
          fn: call.fn,
          message: gate.message,
        });
        refused++;
      }
      if (refused === 0) return;
      await this.#advanceOnce();
    }
  }

  // ── snapshot：只在 idle；带 SHA-256 + 原始字节数（阶段 0 发现 1：djs 无校验和） ──

  snapshot() {
    if (!this.run || this.run.state !== "idle") throw new Error("snapshot requires an idle run");
    const payload = this.run.snapshot({ states: {} });
    if (payload.length > this.budgets.maxSnapshotBytes) {
      const error = new Error(
        `snapshot budget exceeded: ${payload.length} > ${this.budgets.maxSnapshotBytes}`,
      );
      error.code = "budget_snapshot";
      throw error;
    }
    const deliveries = this.run.takeDeliveries();
    const deliveriesBytes = Buffer.byteLength(JSON.stringify(deliveries), "utf8");
    if (deliveriesBytes > this.budgets.maxDeliveriesBytes) {
      const error = new Error(
        `deliveries budget exceeded: ${deliveriesBytes} > ${this.budgets.maxDeliveriesBytes}`,
      );
      error.code = "budget_deliveries";
      throw error;
    }
    this.audit.record(this.id, "snapshot", { bytes: payload.length, deliveries: deliveries.length });
    const presented = this.#presentCalls();
    return {
      payloadB64: Buffer.from(payload).toString("base64"),
      bytes: payload.length,
      sha256: createHash("sha256").update(payload).digest("hex"),
      deliveries,
      openCalls: presented.calls,
      queuedCalls: presented.queued,
      fuelUsed: this.run.fuelUsed,
      // §6.2：text/console 只积累缓冲，随提交窗口（这里随 snapshotData 帧）交给驱动方持久化
      output: this.outputBuffer.items,
      outputBytes: this.outputBuffer.bytes,
      // 阶段的 store 写入也随提交窗口走（终态才应用；崩溃后重跑产出同一批）
      storeWrites: this.store.writes(),
      options: this.#optionsFrame(),
      deadline: this.#deadlineFrame(),
    };
  }

  /**
   * loadSnapshot：先验完整性（sha256 + 字节数），再交给 djs；output / store / 工具面 /
   * capabilities / catalog 由驱动方从 run 文档回灌 —— 恢复的沙箱必须用**原**确定性参数
   * 与**原**工具面，否则快照引用对不上（djs 直接拒载）。
   */
  async load({
    payloadB64,
    sha256,
    bytes,
    code,
    output,
    store,
    storeWrites,
    startedAt,
    seed,
    tools,
    namespaces,
    capabilities,
    models,
    outputDir,
    inlineBudget,
    outputLimits,
  }) {
    // 恢复时也要重新读 options 行：截断预算（max_output_tokens）必须与第一次一致。
    if (typeof code === "string") {
      try {
        this.code = code;
        this.options = parseCodemodeSource(code).options;
      } catch {
        this.options = {};
      }
    }
    this.#configure({
      tools,
      namespaces,
      store,
      storeWrites,
      capabilities,
      models,
      output,
      outputDir,
      inlineBudget,
      outputLimits,
    });
    if (startedAt !== undefined || seed !== undefined) {
      this.deterministic = { startedAt: startedAt ?? 1700000000000, seed: BigInt(seed ?? 161) };
    }
    this.deterministic = this.deterministic ?? { startedAt: 1700000000000, seed: BigInt(161) };
    const payload = Buffer.from(payloadB64, "base64");
    if (typeof bytes === "number" && payload.length !== bytes) {
      const error = new Error(`snapshot bytes mismatch: got ${payload.length} declared ${bytes}`);
      error.code = "snapshot_integrity";
      throw error;
    }
    const digest = createHash("sha256").update(payload).digest("hex");
    if (sha256 !== undefined && digest !== sha256) {
      const error = new Error(`snapshot sha256 mismatch: got ${digest}`);
      error.code = "snapshot_integrity";
      throw error;
    }
    if (payload.length > this.budgets.maxSnapshotBytes) {
      const error = new Error(`snapshot budget exceeded: ${payload.length}`);
      error.code = "budget_snapshot";
      throw error;
    }
    // 恢复的 timeout 也按「本次调用剩余预算」算：持久化 deadline 的判定归驱动方（PROTOCOL §3）。
    this.#applyDeadline();
    // 独立沙箱（§3.2）：load 也是新 Sandbox，不与任何旧 run 共进程内状态
    this.sandbox = await Sandbox.create(this.#sandboxOptions());
    try {
      this.run = this.sandbox.loadSnapshot(payload);
    } catch (err) {
      if (err instanceof SandboxError) {
        // djs 拒载（阶段 0：kind=misuse）。交给驱动方走 deliveries 重放分支。
        const error = new Error(`snapshot rejected by djs: kind=${err.kind} ${err.message}`);
        error.code = "snapshot_rejected";
        error.djsKind = err.kind;
        throw error;
      }
      throw err;
    }
    this.audit.record(this.id, "loadSnapshot", { bytes: payload.length });
    // 快照里的 open call 是**已准入**的 nested 任务：恢复时不重新过模型闸（否则会
    // 撤掉一个真实任务，或与已提交的映射分岔）。新调用在下一次 advance 里过闸。
    return this.#state();
  }

  abort() {
    this.stopped = true;
    this.audit.record(this.id, "abort", { fuelUsed: this.run?.fuelUsed ?? null });
  }

  // ── 状态帧数据（给 host.mjs 组帧） ────────────────────────────────────────

  /** 声明段给驱动方的内容：文本 + 预算/估算 + 被排除的工具（deferred 与没放下的）。 */
  #declarationFrame() {
    const section = this.declaration;
    return {
      text: section.text,
      budget: section.budget,
      tokens: section.tokens,
      declared: section.declared,
      unlisted: section.unlisted,
      // deferred 是策略排除（不是预算排除），单独列出来便于对账
      deferred: this.face.entries
        .filter((tool) => tool.deferred === true && tool.hidden !== true)
        .map((tool) => tool.name),
    };
  }

  /**
   * constrained sampling：宿主给出 grammar 声明；只有驱动方声明 provider 支持时才报
   * `applied:true`。不支持时不宣称 provider 已支持，参数校验照常（`parseCodemodeSource`）。
   */
  #constrainedSamplingFrame() {
    const declaration = constrainedSamplingDeclaration();
    if (this.providerSupportsGrammar) {
      return { ...declaration, applied: true, providerSupports: true };
    }
    return {
      ...declaration,
      applied: false,
      providerSupports: false,
      reason:
        "the provider does not advertise grammar support; arguments are validated normally",
    };
  }

  #optionsFrame() {
    return {
      maxOutputTokens: this.options?.maxOutputTokens ?? DEFAULT_MAX_OUTPUT_TOKENS,
      timeoutMs: this.options?.timeoutMs ?? null,
    };
  }

  #deadlineFrame() {
    // 给驱动方持久化的 deadline：startedAt + **本次生效**的预算（timeout_ms 与
    // budgets.deadlineMs 取较小者），不是原始 timeout_ms —— 否则持久化的值比实际宽。
    const startedAt = this.deterministic?.startedAt ?? 0;
    return startedAt + (this.effectiveDeadlineMs ?? this.budgets.deadlineMs);
  }

  /**
   * run.calls 的**durable 视图** + 付费模型调用的**真排队**。
   *
   * 普通工具照旧立刻呈现。`models.classify` / `generateImages` 每次最多
   * [`MAX_CONCURRENT_MODEL_CALLS`] 个进 `calls`（按 call id 升序 = 脚本调用顺序），其余进
   * `queuedCalls`：它们**没有 nested 任务身份**（驱动方不该拿它建任务）、没有副作用、也不
   * 许被 settle。槽位空出来后下一次 `advance` 按 FIFO 放出最前面的一个 —— 不是阶段 3 那种
   * 「先建任务再打 waiting 标记、串行甩给启动方」。
   */
  #presentCalls() {
    const open = [...this.run.calls];
    const openIds = new Set(open.map((call) => call.id));
    // 结算/取消掉的调用释放槽位（`settle()` 里也会立刻删；这里兜住 abort/重放路径）。
    for (const id of [...this.admittedModels]) if (!openIds.has(id)) this.admittedModels.delete(id);
    const calls = [];
    const queued = [];
    for (const call of open) {
      const internal = internalToolOf(call.fn);
      if (internal !== undefined) {
        // 行/参数只带规范化后的 `{model:{provider,id}, context}`：脚本伪造的
        // headers/baseUrl 既不外传给驱动方，也不进结果里的调用摘要。
        const view = modelView(call.args);
        if (!this.admittedModels.has(call.id)) {
          if (this.admittedModels.size >= MAX_CONCURRENT_MODEL_CALLS) {
            this.#ensureRow(call.id, displayName(internal), view.args, "queued");
            queued.push({
              id: call.id,
              fn: `tools.${internal}`,
              name: internal,
              target: "internal",
              args: view.args,
              structured: true,
              queued: true,
            });
            continue;
          }
          this.admittedModels.add(call.id);
        }
        calls.push({
          id: call.id,
          fn: `tools.${internal}`,
          name: internal,
          target: "internal",
          args: view.args,
          structured: true,
        });
        this.#ensureRow(call.id, displayName(internal), view.args);
        continue;
      }
      const tool = this.face.byIdentity.get(call.fn);
      const name = tool?.name ?? call.fn.replace(/^tools\./, "");
      calls.push({
        id: call.id,
        fn: `tools.${name}`,
        name,
        target: "tool",
        args: call.args,
        structured: tool?.structured === true,
        ...(tool?.deferred ? { deferred: true } : {}),
      });
      this.#ensureRow(call.id, name, call.args);
    }
    return { calls, queued };
  }

  #ensureRow(id, name, args, status = "running") {
    if (this.rows.has(id)) return;
    const json = args === undefined ? "" : (JSON.stringify(args) ?? "");
    this.rows.set(id, { id, name, args: cut(json, ARGS_PREVIEW_CHARS), status });
  }

  /**
   * 终止时补上「脚本结束时还没结算」的行：djs 的 `run.dropped` 里有它们的 id/fn/args，
   * 上游要求未启动的调用在 details 里也是 `cancelled`（不是从列表里消失）。
   */
  #ensureDroppedRows() {
    if (!this.run) return;
    for (const call of this.run.dropped ?? []) {
      const internal = internalToolOf(call.fn);
      if (internal !== undefined) {
        this.#ensureRow(call.id, displayName(internal), modelView(call.args).args, "queued");
        continue;
      }
      const tool = this.face.byIdentity.get(call.fn);
      this.#ensureRow(call.id, tool?.name ?? call.fn.replace(/^tools\./, ""), call.args, "queued");
    }
  }

  #finishRow(id, ok, message) {
    const row = this.rows.get(id);
    if (!row) return;
    row.status = ok ? "ok" : "error";
    if (!ok) row.error = cut(String(message ?? "tool failed"), ERROR_PREVIEW_CHARS);
  }

  #rows() {
    return [...this.rows.values()]
      .sort((a, b) => a.id - b.id)
      .map((row) => (row.status === "running" || row.status === "queued" ? { ...row, status: "cancelled" } : row));
  }

  #wallMs() {
    if (this.virtualNow !== null) return Math.max(0, this.virtualNow - this.deterministic.startedAt);
    return Math.max(0, Date.now() - this.wallStartedAt);
  }

  async #formatted(run) {
    if (this.formatted !== null) return this.formatted;
    const ok = run.state === "done";
    this.formatted = await formatResult({
      ok,
      value: run.value,
      output: this.outputBuffer.items,
      error: ok
        ? undefined
        : {
            kind: run.error?.kind === "threw" ? "script" : (run.error?.kind ?? "script"),
            message: run.error?.message ?? "the script failed",
            stack: run.error?.stack,
          },
      generatedImages: this.generatedImages,
      wallMs: this.#wallMs(),
      maxOutputTokens: this.options?.maxOutputTokens ?? DEFAULT_MAX_OUTPUT_TOKENS,
      calls: this.#rows(),
      limits: this.outputLimits,
      write: this.fileWriter,
    });
    return this.formatted;
  }

  async #state() {
    const run = this.run;
    const presented = this.#presentCalls();
    const state = {
      run: this.id,
      state: run.state,
      fuelUsed: run.fuelUsed,
      heapBytes: this.sandbox.heapSize,
      outputBytes: this.outputBuffer.bytes,
      output: this.outputBuffer.items,
      calls: presented.calls,
      // 付费模型调用排队：不是 nested 任务，驱动方别执行；槽位空出来下一次 advance 放一个
      queuedCalls: presented.queued,
      // codemode system section 的 TS 声明段（驱动方内联进 system 段；没有就不给）
      ...(this.declaration === undefined ? {} : { declaration: this.#declarationFrame() }),
      constrainedSampling: this.#constrainedSamplingFrame(),
      options: this.#optionsFrame(),
      deadline: this.#deadlineFrame(),
      // 窗口/终态都可能提交它：成功终态由驱动方应用，threw 时下面清空（失败不写）。
      storeWrites: this.store.writes(),
    };
    if (run.state === "done") {
      state.value = run.value;
      // `exit()` 结束的 run（djs Run.exited）：驱动方据此记「正常提前结束」，不是 threw；
      // exit 是正常结束，store 写入保留（票 §6.3）。
      state.exited = run.exited;
      state.dropped = [...run.dropped].map((call) => call.id);
    }
    if (run.state === "threw") {
      state.error = { kind: run.error.kind, message: run.error.message };
      // 失败执行不写 store（票 §5）。
      state.storeWrites = { set: {}, delete: [] };
      // JS 堆顶的 InternalError（out of memory）也是堆闸命中，归一报 budget_heap
      if (run.error.kind === "threw" && /out of memory/i.test(String(run.error.message))) {
        state.budget = { code: "budget_heap", message: run.error.message };
      }
      state.dropped = [...run.dropped].map((call) => call.id);
    }
    if (run.state === "done" || run.state === "threw") {
      this.#ensureDroppedRows();
      const formatted = await this.#formatted(run);
      // 结果排版（token 截断 + 完整输出文件 + 失败时的已完成调用摘要）。
      state.result = formatted.content;
      state.details = {
        calls: this.#rows(),
        ...(formatted.fullOutputPath === undefined
          ? {}
          : { fullOutputPath: formatted.fullOutputPath }),
      };
      if (formatted.fullOutputPath !== undefined) {
        state.fullOutputPath = formatted.fullOutputPath;
      }
    }
    if (this.violation) {
      state.budget = this.violation; // 预算违规优先于脚本错误上报
      this.audit.record(this.id, "budget_violation", this.violation);
      this.violation = null;
    }
    return state;
  }
}

// ── 小件 ──────────────────────────────────────────────────────────────────

/** 内部工具在结果行里的短名（上游 `started()` 去掉 `pi.codemode.` 前缀）。 */
function displayName(name) {
  return name.startsWith(CODEMODE_INTERNAL_PREFIX) ? name.slice(CODEMODE_INTERNAL_PREFIX.length) : name;
}

/** 一次 `models.*` 调用的可见部分：模型引用（只 provider/id）与上下文。 */
function modelView(rawArgs) {
  const [model, context] = Array.isArray(rawArgs) ? rawArgs : [];
  const ref =
    model !== null && typeof model === "object" && typeof model.provider === "string" && typeof model.id === "string"
      ? { provider: model.provider, id: model.id }
      : null;
  return { ref, context, args: [{ model: ref, context }] };
}

/** settle 帧的错误值 → 脚本看到的 Error（message + 自有属性，djs 会把属性带过去）。 */
function rejectionMessage(value, properties) {
  if (typeof value === "string") return value;
  if (value !== null && typeof value === "object" && typeof value.message === "string") {
    return value.message;
  }
  if (value === undefined || value === null) {
    return typeof properties?.message === "string" ? properties.message : "the tool call failed";
  }
  const json = JSON.stringify(value);
  return json === undefined ? String(value) : json;
}

function rejectionError(value, properties) {
  const message = rejectionMessage(value, properties);
  const error = new Error(message);
  const props = {};
  if (value !== null && typeof value === "object") {
    for (const [key, item] of Object.entries(value)) props[key] = item;
  }
  if (properties !== null && typeof properties === "object") {
    for (const [key, item] of Object.entries(properties)) props[key] = item;
  }
  for (const [key, item] of Object.entries(props)) {
    if (key === "name" || key === "message" || key === "stack") continue;
    error[key] = item;
  }
  if (typeof props.name === "string") error.name = props.name;
  return error;
}

/** `models` 命名空间的成员名（missingMember 提示用）。 */
function modelMembers(enabled) {
  if (!enabled) return [];
  return [...CATALOG_GLOBALS, ...Object.keys(MODEL_CALLS)].map((name) => name.slice("models.".length));
}

