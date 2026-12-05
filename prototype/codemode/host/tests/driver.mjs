// #161 阶段 1 测试驱动方：起宿主子进程，按帧协议驱动。
// 这个文件扮演的是阶段 2 Rust durable adapter 的角色——「执行工具」的是它
// （用纯函数算结果再 settle 回去），宿主只登记 open call。
import { spawn } from "node:child_process";
import { CODEMODE_PROTOCOL, makeFrameReader, writeFrame } from "../frame.mjs";

export class HostClient {
  constructor() {
    this.proc = null;
    this.readFrame = null;
    this.pending = new Map(); // req -> {resolve, reject, frame}
    this.exitInfo = null;
  }

  start({ auditFile } = {}) {
    const here = new URL(".", import.meta.url).pathname;
    const args = [`${here}../host.mjs`];
    if (auditFile) args.push("--audit", auditFile);
    this.proc = spawn(process.execPath, args, { stdio: ["pipe", "pipe", "pipe"] });
    this.readFrame = makeFrameReader(this.proc.stdout);
    this.proc.stderr.on("data", (d) => process.stderr.write(`[host] ${d}`));
    this.proc.on("exit", (code, signal) => {
      this.exitInfo = { code, signal };
      for (const { reject } of this.pending.values()) {
        reject(new Error(`host exited code=${code} signal=${signal}`));
      }
      this.pending.clear();
    });
    return this;
  }

  async hello(extra = {}) {
    return this.send({ type: "hello", ...extra });
  }

  // 发一帧，等同 req 的响应帧。
  async send(frame) {
    const req = frame.req ?? `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    const full = { v: CODEMODE_PROTOCOL, req, ...frame };
    const waiter = new Promise((resolve, reject) => {
      this.pending.set(req, { resolve, reject });
    });
    await writeFrame(this.proc.stdin, full);
    // 读循环：把别人的响应也接住（一问一答的串行模型，这里顺序读即可）
    (async () => {
      while (this.pending.has(req)) {
        let resp;
        try {
          resp = await this.readFrame();
        } catch (err) {
          const p = this.pending.get(req);
          if (p) { this.pending.delete(req); p.reject(err); }
          return;
        }
        const p = this.pending.get(resp.req);
        if (p) { this.pending.delete(resp.req); p.resolve(resp); }
      }
    })();
    const resp = await waiter;
    // error 帧一律返回给调用方断言（fatal 与否是宿主语义，不是驱动方传输错误）
    return resp;
  }

  // 故意写一个声明超限的长度前缀（不写 payload）：宿主必须在读入前拒绝。
  writeOversizedPrefix(declared) {
    const prefix = Buffer.alloc(4);
    prefix.writeUInt32BE(declared, 0);
    this.proc.stdin.write(prefix);
  }

  // 直接写一帧（不走 send 的配对逻辑，用于协议负向）。
  async writeRaw(frame) {
    await writeFrame(this.proc.stdin, frame);
  }

  async end() {
    try {
      await this.send({ type: "end" });
    } catch { /* 宿主可能已死 */ }
    await this.waitExit();
  }

  waitExit() {
    if (this.exitInfo) return Promise.resolve(this.exitInfo);
    return new Promise((resolve) => this.proc.once("exit", (code, signal) => resolve({ code, signal })));
  }
}

// 「执行工具」：驱动方一侧的纯函数工具面（阶段 2 换成 nested pi.tool 任务结果）
export function executeTool(call) {
  switch (call.fn) {
    case "tools.double":
      return { ok: true, value: { value: call.args[0] * 2 } };
    case "tools.concat":
      return { ok: true, value: { value: String(call.args[0]) + String(call.args[1]) } };
    case "tools.fail":
      return { ok: false, value: { message: "tool boom" } };
    default:
      return { ok: false, value: { message: `unknown tool ${call.fn}` } };
  }
}

// 驱动到 done：拿 begin/loadSnapshot 的 state 帧起手，每拍把 open calls 交给
// executeTool 再 settle、advance。返回最终 state 帧；工具执行台账给判据用
// （宿主侧永远不该执行工具——这是驱动方台账，不是宿主的）。
export async function driveToDone(client, runId, state, { onCall = executeTool, toolLog = [] } = {}) {
  for (;;) {
    if (state.type === "error" || state.state === "done" || state.state === "threw") return state;
    for (const call of state.calls) {
      toolLog.push({ fn: call.fn, args: call.args });
      const outcome = onCall(call);
      await client.send({ type: "settle", run: runId, callId: call.id, ok: outcome.ok, value: outcome.value });
    }
    state = await client.send({ type: "advance", run: runId });
  }
}

// ── 阶段 3：按 nested `pi.tool` 结果结算（structuredOutput 特例在 outcome.mjs） ──
import { outcomeOf, settleFrame } from "../outcome.mjs";

/** 把一个 nested 结果按 `structured` 声明结算回脚本，返回脚本看到的 outcome。 */
export async function settleNested(client, runId, call, result) {
  const outcome = outcomeOf(call.name, call.structured === true, result);
  await client.send({
    type: "settle",
    run: runId,
    callId: call.id,
    ...settleFrame(outcome),
    // 结构化工具的错误结果即使 resolve，结果行仍是 error（与上游 `finishRow` 同形）
    ...(result.isError ? { toolError: true } : {}),
  });
  return outcome;
}

/** 驱动到终止：每个 open call 交给 `nested(call)`（返回 nested 结果）再结算。 */
export async function driveNested(client, runId, state, { nested, toolLog = [] } = {}) {
  for (;;) {
    if (state.type === "error" || state.state === "done" || state.state === "threw") return state;
    for (const call of state.calls) {
      toolLog.push({ fn: call.fn, name: call.name, args: call.args });
      await settleNested(client, runId, call, nested(call));
    }
    state = await client.send({ type: "advance", run: runId });
  }
}
