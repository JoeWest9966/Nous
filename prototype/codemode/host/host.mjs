// #161 阶段 1 定型 / 阶段 3 扩功能面：Code Mode JS 宿主进程。
//
// 进/出 Nous（阶段 1 是测试驱动方，阶段 2 是 Rust durable adapter）走 stdio 上的
// length-prefixed JSON 帧（见 frame.mjs / PROTOCOL.md）。每个帧带：
//   v    —— 协议版本（CODEMODE_PROTOCOL，不符即拒并报双方版本）
//   req  —— 请求标识，原样回显，配对请求/响应
//   run  —— run 标识（驱动方给的 durable 身份），原样回显
//   其余未知字段 —— 原样透传回响应帧（照 #159① 的扩展帧规矩：协议是哑的）
//
// 职责边界（做死）：宿主只驱动 djs run、脚本面（options/store/text/image/console/
// exit/工具发现/models.* 的宿主一半）与预算/审计；**不执行任何工具**（engine.mjs 的
// async 工具函数是哨兵）、不碰 SQLite、不落业务副作用（审计与结果临时文件除外）。
// 工具结果只能从 settle 帧进来；store 写入只缓冲，落库归 durable。
//
// 运行：node host.mjs [--audit <file>] [--output-dir <dir>]（审计默认走 stderr 的 JSONL）
import { CODEMODE_PROTOCOL, MAX_FRAME_BYTES, makeFrameReader, writeFrame } from "./frame.mjs";
import { DEFAULT_BUDGETS, resolveBudgets } from "./budgets.mjs";
import { Audit } from "./audit.mjs";
import { RunHost, DJS_VERSION, TOOL_IDENTITIES } from "./engine.mjs";
import { MAX_STORE_TOTAL_CHARS, MAX_STORE_VALUE_CHARS } from "./store.mjs";
import { DEFAULT_MAX_OUTPUT_TOKENS, OUTPUT_LIMITS } from "./output.mjs";
import { DEFAULT_INLINE_BUDGET } from "./declarations.mjs";
import { constrainedSamplingDeclaration } from "./source.mjs";
import { SandboxError } from "@earendil-works/djs";

const argv = process.argv.slice(2);
let auditFile = null;
let outputDir = process.env.CODEMODE_OUTPUT_DIR ?? null;
for (let i = 0; i < argv.length; i++) {
  if (argv[i] === "--audit") auditFile = argv[++i];
  else if (argv[i] === "--output-dir") outputDir = argv[++i];
}
const audit = new Audit(auditFile ?? process.env.CODEMODE_AUDIT_FILE ?? null);
const runs = new Map(); // run id -> RunHost（每次 begin 一个独立沙箱，§3.2）
const out = process.stdout;
const readFrame = makeFrameReader(process.stdin);

// 请求帧里属于已知 schema 的键；**其余一律算未知字段原样透传**。
const KNOWN_KEYS = new Set([
  "v", "type", "req", "run",
  "hello", "begin", "settle", "advance", "snapshot", "loadSnapshot", "abort", "end",
  "code", "params", "deliveries", "startedAt", "seed", "filename", "budgets", "tools",
  "namespaces", "store", "storeWrites", "capabilities", "models", "outputDir",
  "inlineBudget", "outputLimits",
  "callId", "ok", "value", "properties", "toolError", "now",
  "payloadB64", "sha256", "bytes", "output",
]);

function passthrough(frame) {
  const extra = {};
  for (const [k, v] of Object.entries(frame)) {
    if (!KNOWN_KEYS.has(k)) extra[k] = v;
  }
  return extra;
}

function reply(frame, request, extra) {
  const r = { v: CODEMODE_PROTOCOL, req: request?.req, run: request?.run, ...frame };
  return Object.assign(r, extra ?? passthrough(request ?? {}));
}

async function send(frame) {
  try {
    await writeFrame(out, frame);
  } catch (err) {
    if (err.code === "oversized") {
      // 结果帧超 1MB（如脚本 return 一个巨型字符串）：拒发结果，报 result_oversized。
      // 阶段 2 的 Rust 适配层有 token/输出预算，会先在这里之前拦住。
      audit.record(frame.run ?? null, "error", {
        code: "result_oversized",
        message: `state frame exceeds ${MAX_FRAME_BYTES} bytes`,
      });
      const slim = {
        v: CODEMODE_PROTOCOL, req: frame.req, run: frame.run,
        type: "error", code: "result_oversized",
        message: `result does not fit a frame (${MAX_FRAME_BYTES} bytes)`,
        fatal: true,
      };
      await writeFrame(out, slim);
      return;
    }
    throw err;
  }
}

async function sendError(request, code, message, { fatal = false, djsKind } = {}) {
  audit.record(request?.run ?? null, "error", { code, message, fatal });
  await send(reply({ type: "error", code, message, fatal, ...(djsKind ? { djsKind } : {}) }, request));
}

function runOf(request) {
  const rh = runs.get(request.run);
  if (!rh) {
    const e = new Error(`unknown run ${request.run}`);
    e.code = "unknown_run";
    throw e;
  }
  return rh;
}

async function handle(request) {
  switch (request.type) {
    case "hello": {
      await send(reply({
        type: "ready",
        hostV: CODEMODE_PROTOCOL,
        djs: DJS_VERSION,
        node: process.versions.node,
        maxFrameBytes: MAX_FRAME_BYTES,
        defaultBudgets: DEFAULT_BUDGETS,
        defaultMaxOutputTokens: DEFAULT_MAX_OUTPUT_TOKENS,
        defaultInlineBudget: DEFAULT_INLINE_BUDGET,
        maxStoreValueChars: MAX_STORE_VALUE_CHARS,
        maxStoreTotalChars: MAX_STORE_TOTAL_CHARS,
        outputDir,
        outputLimits: OUTPUT_LIMITS,
        // 脚本源码的 Lark grammar（工具声明里的 constrainedSampling，与上游同形）。
        // 宿主「能供」不等于 provider「已支持」：每帧 begin 的 capabilities.constrainedSampling
        // 才决定 state 里报不报 applied（见 PROTOCOL §15）。
        constrainedSampling: constrainedSamplingDeclaration(),
        tools: TOOL_IDENTITIES,
        // 阶段 3 的功能面（驱动方可据此决定发哪些帧字段；缺席 = 阶段 1/2 行为）
        features: [
          "options",
          "store",
          "text-image-console",
          "exit",
          "tool-discovery",
          "structured-output",
          "output-files",
          "models",
          "declarations",
          "constrained-sampling",
          "model-serial",
          "output-limits",
        ],
      }, request));
      return true;
    }

    case "begin": {
      if (runs.has(request.run)) {
        await sendError(request, "run_exists", `run ${request.run} already begun`, { fatal: true });
        return false;
      }
      if (typeof request.code !== "string") {
        await sendError(request, "bad_request", "begin requires a string code", { fatal: true });
        return false;
      }
      const budgets = resolveBudgets(request.budgets);
      const rh = new RunHost(request.run, budgets, audit, { outputDir });
      runs.set(request.run, rh);
      try {
        const state = await rh.begin({
          code: request.code,
          params: request.params,
          deliveries: request.deliveries,
          startedAt: request.startedAt,
          seed: request.seed,
          filename: request.filename,
          tools: request.tools,
          namespaces: request.namespaces,
          store: request.store,
          storeWrites: request.storeWrites,
          capabilities: request.capabilities,
          models: request.models,
          output: request.output,
          outputDir: request.outputDir ?? outputDir,
          inlineBudget: request.inlineBudget,
          outputLimits: request.outputLimits,
        });
        await send(reply({ type: "state", ...state }, request));
      } catch (err) {
        runs.delete(request.run);
        await sendError(request, err.code ?? "engine_error", String(err.message), { fatal: true });
      }
      return true;
    }

    case "settle": {
      const rh = runOf(request);
      if (typeof request.callId !== "number") {
        await sendError(request, "bad_request", "settle requires numeric callId", { fatal: false });
        return true;
      }
      try {
        const r = rh.settle(
          request.callId,
          request.ok !== false,
          request.value,
          request.properties,
          request.now,
          request.toolError === true,
        );
        await send(reply({ type: "ack", ...r }, request));
      } catch (err) {
        await sendError(request, err.code ?? "engine_error", String(err.message));
      }
      return true;
    }

    case "advance": {
      const rh = runOf(request);
      try {
        const state = await rh.advance();
        await send(reply({ type: "state", ...state }, request));
      } catch (err) {
        if (err instanceof SandboxError) {
          await sendError(request, `engine_${err.kind}`, String(err.message));
        } else {
          await sendError(request, err.code ?? "engine_error", String(err.message));
        }
      }
      return true;
    }

    case "snapshot": {
      const rh = runOf(request);
      try {
        const snap = rh.snapshot();
        await send(reply({ type: "snapshotData", ...snap }, request));
      } catch (err) {
        await sendError(request, err.code ?? "engine_error", String(err.message));
      }
      return true;
    }

    case "loadSnapshot": {
      if (typeof request.payloadB64 !== "string") {
        await sendError(request, "bad_request", "loadSnapshot requires payloadB64", { fatal: true });
        return false;
      }
      const rh = new RunHost(request.run, resolveBudgets(request.budgets), audit, { outputDir });
      runs.set(request.run, rh);
      try {
        const state = await rh.load({
          payloadB64: request.payloadB64,
          sha256: request.sha256,
          bytes: request.bytes,
          code: request.code,
          output: request.output,
          store: request.store,
          storeWrites: request.storeWrites,
          startedAt: request.startedAt,
          seed: request.seed,
          tools: request.tools,
          namespaces: request.namespaces,
          capabilities: request.capabilities,
          models: request.models,
          outputDir: request.outputDir ?? outputDir,
          inlineBudget: request.inlineBudget,
          outputLimits: request.outputLimits,
        });
        await send(reply({ type: "state", ...state }, request));
      } catch (err) {
        runs.delete(request.run);
        await sendError(request, err.code ?? "engine_error", String(err.message), { djsKind: err.djsKind });
        // snapshot_rejected / snapshot_integrity 不是宿主死亡：驱动方走重放分支
      }
      return true;
    }

    case "abort": {
      const rh = runOf(request);
      rh.abort();
      await send(reply({ type: "ack", ok: true, aborted: true }, request));
      return true;
    }

    case "end": {
      audit.record(null, "end", { runs: runs.size });
      await send(reply({ type: "bye", ok: true }, request));
      return false;
    }

    default: {
      await sendError(request, "unknown_type", `unknown frame type ${JSON.stringify(request.type)}`);
      return true;
    }
  }
}

async function main() {
  while (true) {
    let frame;
    try {
      frame = await readFrame();
    } catch (err) {
      process.stderr.write(`codemode-host: frame error ${err.code}: ${err.message}\n`);
      process.exit(1);
    }
    if (frame === null || typeof frame !== "object") {
      await send({ v: CODEMODE_PROTOCOL, type: "error", code: "bad_request", message: "frame must be an object", fatal: true });
      continue;
    }
    if (frame.v !== CODEMODE_PROTOCOL) {
      await send({
        v: CODEMODE_PROTOCOL,
        req: frame.req,
        run: frame.run,
        type: "error",
        code: "version_mismatch",
        hostV: CODEMODE_PROTOCOL,
        peerV: frame.v,
        fatal: true,
        ...passthrough(frame),
      });
      audit.record(frame.run ?? null, "error", { code: "version_mismatch", peerV: frame.v });
      process.exit(78); // 拒绝启动语义（EX_CONFIG），配 RestartPreventExitStatus=78 的同族规矩
    }
    let keep = true;
    try {
      keep = await handle(frame);
    } catch (err) {
      await sendError(frame, err.code ?? "host_error", String(err.message));
      keep = true;
    }
    if (!keep) process.exit(0);
  }
}

main().catch((err) => {
  process.stderr.write(`codemode-host: fatal ${err.stack}\n`);
  process.exit(1);
});
