// Issue #161 阶段 0：最小 host-driven harness。
// 模拟 Nous 生产形态：宿主（这里是我们，将来是 Rust adapter）驱动 djs run，
// 工具副作用只由「执行器」产生并落盘（effects.json），begin/advance 从不直接调 async 工具。
import { Sandbox, SandboxError } from "@earendil-works/djs";
import { readFileSync, writeFileSync, existsSync } from "node:fs";

export const DJS_VERSION = "0.3.1";
// 与生产形态一致：确定性模式（快照跨进程 + deliveries 重放的前提）
export const deterministic = { startedAt: 1700000000000, seed: 161n };

// ---- 假工具面（生产里对应嵌套 pi.tool 任务）----
// 纯函数部分：给定参数算出确定结果，不产生任何副作用。
export const TOOLS = {
  "tools.double": (args) => ({ value: args[0] * 2 }),
  "tools.concat": (args) => ({ value: String(args[0]) + String(args[1]) }),
  "tools.fail": () => {
    throw new Error("tool boom");
  },
};

export function sandboxOptions({ withTools = true } = {}) {
  const o = { deterministic };
  if (withTools) o.asyncFunctions = Object.fromEntries(
    Object.entries(TOOLS).map(([name, fn]) => [name, async (...a) => fn(...a)])
  );
  return o;
}

export async function newSandbox(opts = {}) {
  return Sandbox.create(sandboxOptions(opts));
}

// ---- 副作用台账（跨进程共享，唯一真相）----
export class Effects {
  constructor(file) { this.file = file; this.list = existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : []; }
  record(fn, args) { this.list.push({ fn, args }); this.#flush(); }
  count() { return this.list.length; }
  byFn(fn) { return this.list.filter((e) => e.fn === fn); }
  #flush() { writeFileSync(this.file, JSON.stringify(this.list, null, 1)); }
}

// ---- 工具执行器：宿主决定执行某 call 时调用（模拟嵌套工具任务真正跑了一次）----
export function executeTool(effects, call) {
  effects.record(call.fn, call.args);
  const impl = TOOLS[call.fn];
  if (!impl) throw new Error(`unknown tool ${call.fn}`);
  try { return { ok: true, value: impl(call.args) }; }
  catch (e) { return { ok: false, value: { message: String(e.message) } }; }
}

// ---- host-driven 驱动环 ----
export async function driveToIdleOrDone(run, effects, { execute = executeTool } = {}) {
  // 把当前 run.calls 全部交给执行器（生产：创建嵌套 pi.tool 任务并提交）
  for (const call of run.calls) run.settle(call.id, execute(effects, call));
  await run.advance();
  return run;
}

// ---- 预算测量 ----
export function budget(sandbox, run, timings) {
  return {
    heapBytes: sandbox.heapSize,
    fuelUsed: run.fuelUsed,
    snapshotBytes: null, // 由调用方填
    beginMs: timings.beginMs,
    advanceMs: timings.advanceMs,
  };
}

export { Sandbox, SandboxError };
