// #161 阶段 1：一个 run 的宿主侧状态机。包住 djs Sandbox/Run，只做四件事：
//   begin / settle / advance / snapshot|loadSnapshot，
// 外加预算闸与审计。**绝不执行工具**：async 工具函数只注册为「名字占位」，
// host-driven run 从不调用它们（djs 契约：call 只进 run.calls，等宿主 settle）；
// 万一被调用（负向哨兵），立刻报 host_boundary_violation 并作废整个宿主。
import { createHash } from "node:crypto";
import { RunExit, Sandbox, SandboxError } from "@earendil-works/djs";

export const DJS_VERSION = "0.3.1";

// 工具面（阶段 1 的假工具名；阶段 2 换成生产 pi.tool 面的名字注册，形状不变）
export const TOOL_IDENTITIES = ["tools.double", "tools.concat", "tools.fail"];

export class RunHost {
  constructor(runId, budgets, audit) {
    this.id = runId;
    this.budgets = budgets;
    this.audit = audit;
    this.sandbox = null;
    this.run = null;
    this.deadlineAt = 0;
    this.stopped = false; // abort
    this.replaying = false; // begin(deliveries) 期间 text/console 是无副作用重放桩
    this.toolFace = null; // begin 帧下发的工具面（null = 阶段 1 默认面）
    this.output = []; // [{ kind: "text"|"console", text }]
    this.outputBytes = 0;
    this.violation = null; // { code, message } 预算违规先记，state 帧里结算
  }

  #sandboxOptions() {
    const b = this.budgets;
    const self = this;
    const asyncFunctions = {};
    for (const name of this.toolFace ?? TOOL_IDENTITIES) {
      asyncFunctions[name] = async () => {
        // 负向哨兵：host-driven run 永远不该走到这里（§3.2 / §10.3）
        self.violation = {
          code: "host_boundary_violation",
          message: `async host function ${name} was invoked; codemode host must never execute tools`,
        };
        self.stopped = true;
        throw new Error("codemode host never executes tools");
      };
    }
    return {
      deterministic: this.deterministic,
      typescript: true,
      frozenBuiltins: true,
      maxFuel: b.maxFuel,
      fuelSlice: b.fuelSlice,
      memoryLimit: b.memoryLimit,
      interrupt: () => self.stopped || Date.now() > self.deadlineAt,
      asyncFunctions,
      // sync host function：text 只进缓冲区（副作用由驱动方在事务里提交，阶段 2）
      functions: {
        text: (value) => {
          if (self.replaying) return undefined; // 重放桩：原 run 已交过这份输出
          const text = typeof value === "string" ? value : JSON.stringify(value);
          self.#addOutput("text", text);
          return undefined;
        },
        // #161 2a：`exit()` 是宿主函数（djs RunExit）——脚本不可捕获的正常提前结束。
        // 正常结束保留已产生的 output；store 写入（阶段 3）也只能随成功结果提交。
        exit: (value) => {
          throw new RunExit(value);
        },
      },
      console: {
        log: (...args) => self.#consoleLine("log", args),
        warn: (...args) => self.#consoleLine("warn", args),
        error: (...args) => self.#consoleLine("error", args),
        debug: (...args) => self.#consoleLine("debug", args),
      },
    };
  }

  #consoleLine(kind, args) {
    if (this.replaying) return;
    this.#addOutput(`console.${kind}`, args.map((a) => String(a)).join(" "));
  }

  #addOutput(kind, text) {
    const bytes = Buffer.byteLength(text, "utf8");
    if (this.outputBytes + bytes > this.budgets.maxOutputBytes) {
      this.violation = {
        code: "budget_output",
        message: `output budget exceeded: ${this.outputBytes + bytes} > ${this.budgets.maxOutputBytes} bytes`,
      };
      this.stopped = true; // interrupt 会在下个 fuel slice 把 run 打死
      throw new Error("codemode output budget exceeded");
    }
    this.output.push({ kind, text });
    this.outputBytes += bytes;
  }

  // —— begin：新脚本（deliveries 非空 = 拒绝快照后的重放路径） ——
  async begin({ code, params = {}, deliveries, startedAt, seed, filename, tools }) {
    // 帧是 JSON，BigInt 走不进来：seed 允许 number/string，统一转 BigInt
    this.deterministic = { startedAt: startedAt ?? 1700000000000, seed: BigInt(seed ?? 161) };
    // #161 2a：Rust 适配层下发工具面（生产 pi.tool 的 callable 名）；缺席 = 阶段 1 默认。
    if (Array.isArray(tools)) this.toolFace = tools.filter((t) => typeof t === "string");
    this.deadlineAt = Date.now() + this.budgets.deadlineMs;
    this.sandbox = await Sandbox.create(this.#sandboxOptions());
    this.replaying = Array.isArray(deliveries) && deliveries.length > 0;
    const opts = { filename: filename ?? "codemode.js" };
    if (this.replaying) opts.deliveries = deliveries;
    try {
      this.run = this.sandbox.begin(code, params, opts);
    } catch (err) {
      // begin 的第一步就会撞预算（死循环/超内存/输出超顶都在这里死）
      if (this.violation) {
        this.audit.record(this.id, "budget_violation", this.violation);
        const e = new Error(this.violation.message);
        e.code = this.violation.code;
        this.violation = null;
        throw e;
      }
      if (err instanceof SandboxError) {
        if (err.kind === "fuel") { const e = new Error(err.message); e.code = "budget_fuel"; throw e; }
        if (err.kind === "memory") { const e = new Error(err.message); e.code = "budget_heap"; throw e; }
        if (err.kind === "aborted") { const e = new Error(err.message); e.code = "budget_deadline"; throw e; }
        if (err.kind === "threw" && /out of memory/i.test(String(err.message))) {
          const e = new Error(err.message); e.code = "budget_heap"; throw e; // JS 堆顶的 InternalError 也是堆闸命中
        }
        const e = new Error(err.message);
        e.code = `engine_${err.kind}`;
        throw e;
      }
      throw err;
    } finally {
      this.replaying = false;
    }
    this.audit.record(this.id, "begin", {
      replay: this.replaying,
      deliveries: deliveries?.length ?? 0,
      startedAt: this.deterministic.startedAt,
      seed: String(this.deterministic.seed),
    });
    return this.#state();
  }

  // —— settle：驱动方（将来是 Rust 适配层拿着 NestedCallDoc 结果）交付 ——
  settle(callId, ok, value) {
    if (!this.run) throw new Error("run not begun");
    // run.calls 是活视图（阶段 0 发现 2）：先拷贝再 settle
    const open = [...this.run.calls];
    const target = open.find((c) => c.id === callId);
    if (!target) {
      // 重复 settle 或未知 id：djs settle 本身是 no-op，但审计必须留痕
      this.audit.record(this.id, "settle_unknown", { callId });
      return { settled: false };
    }
    this.run.settle(callId, { ok, value });
    this.audit.record(this.id, "settle", { callId, fn: target.fn, ok });
    return { settled: true };
  }

  async advance() {
    if (!this.run) throw new Error("run not begun");
    try {
      await this.run.advance({ yieldMs: 50 });
    } catch (err) {
      if (err instanceof SandboxError) {
        if (err.kind === "fuel") { const e = new Error(err.message); e.code = "budget_fuel"; throw e; }
        if (err.kind === "memory") { const e = new Error(err.message); e.code = "budget_heap"; throw e; }
        if (err.kind === "aborted") { const e = new Error(err.message); e.code = "budget_deadline"; throw e; }
        if (err.kind === "threw" && /out of memory/i.test(String(err.message))) {
          const e = new Error(err.message); e.code = "budget_heap"; throw e;
        }
        const e = new Error(err.message);
        e.code = `engine_${err.kind}`;
        throw e;
      }
      throw err;
    }
    return this.#state();
  }

  // —— snapshot：只在 idle；带 SHA-256 + 原始字节数（阶段 0 发现 1：djs 无校验和） ——
  snapshot() {
    if (!this.run || this.run.state !== "idle") throw new Error("snapshot requires an idle run");
    const payload = this.run.snapshot({ states: {} });
    if (payload.length > this.budgets.maxSnapshotBytes) {
      const e = new Error(`snapshot budget exceeded: ${payload.length} > ${this.budgets.maxSnapshotBytes}`);
      e.code = "budget_snapshot";
      throw e;
    }
    const deliveries = this.run.takeDeliveries();
    const deliveriesBytes = Buffer.byteLength(JSON.stringify(deliveries), "utf8");
    if (deliveriesBytes > this.budgets.maxDeliveriesBytes) {
      const e = new Error(`deliveries budget exceeded: ${deliveriesBytes} > ${this.budgets.maxDeliveriesBytes}`);
      e.code = "budget_deliveries";
      throw e;
    }
    this.audit.record(this.id, "snapshot", { bytes: payload.length, deliveries: deliveries.length });
    return {
      payloadB64: Buffer.from(payload).toString("base64"),
      bytes: payload.length,
      sha256: createHash("sha256").update(payload).digest("hex"),
      deliveries,
      openCalls: [...this.run.calls].map((c) => ({ id: c.id, fn: c.fn, args: c.args })),
      fuelUsed: this.run.fuelUsed,
      // §6.2：text/console 只积累缓冲，随提交窗口（这里随 snapshotData 帧）交给驱动方持久化
      output: this.output,
      outputBytes: this.outputBytes,
    };
  }

  // —— loadSnapshot：先验完整性（sha256 + 字节数），再交给 djs；output 恢复驱动方持久化的缓冲 ——
  // #161 2a：startedAt/seed 也由驱动方从 run 文档回传 —— 恢复的沙箱必须用**原**确定性参数，
  // 否则重放/恢复后的 Date.now()/随机序列与原 run 分岔。
  async load(payloadB64, sha256, bytes, output, startedAt, seed, tools) {
    if (startedAt !== undefined || seed !== undefined) {
      this.deterministic = { startedAt: startedAt ?? 1700000000000, seed: BigInt(seed ?? 161) };
    }
    // #161 2a：恢复的沙箱必须注册**原**工具面（快照引用 host function 名字，
    // 面不一致 djs 直接拒载）。
    if (Array.isArray(tools)) this.toolFace = tools.filter((t) => typeof t === "string");
    if (Array.isArray(output)) {
      const bytesSum = output.reduce((n, o) => n + Buffer.byteLength(String(o.text ?? ""), "utf8"), 0);
      if (bytesSum > this.budgets.maxOutputBytes) {
        const e = new Error(`restored output exceeds budget: ${bytesSum}`);
        e.code = "budget_output";
        throw e;
      }
      this.output = output;
      this.outputBytes = bytesSum;
    }
    const payload = Buffer.from(payloadB64, "base64");
    if (typeof bytes === "number" && payload.length !== bytes) {
      const e = new Error(`snapshot bytes mismatch: got ${payload.length} declared ${bytes}`);
      e.code = "snapshot_integrity";
      throw e;
    }
    const digest = createHash("sha256").update(payload).digest("hex");
    if (sha256 !== undefined && digest !== sha256) {
      const e = new Error(`snapshot sha256 mismatch: got ${digest}`);
      e.code = "snapshot_integrity";
      throw e;
    }
    if (payload.length > this.budgets.maxSnapshotBytes) {
      const e = new Error(`snapshot budget exceeded: ${payload.length}`);
      e.code = "budget_snapshot";
      throw e;
    }
    // 独立沙箱（§3.2）：load 也是新 Sandbox，不与任何旧 run 共进程内状态
    this.deterministic = this.deterministic ?? { startedAt: 1700000000000, seed: BigInt(161) };
    this.sandbox = await Sandbox.create(this.#sandboxOptions());
    this.deadlineAt = Date.now() + this.budgets.deadlineMs;
    try {
      this.run = this.sandbox.loadSnapshot(payload);
    } catch (err) {
      if (err instanceof SandboxError) {
        // djs 拒载（阶段 0：kind=misuse）。交给驱动方走 deliveries 重放分支。
        const e = new Error(`snapshot rejected by djs: kind=${err.kind} ${err.message}`);
        e.code = "snapshot_rejected";
        e.djsKind = err.kind;
        throw e;
      }
      throw err;
    }
    this.audit.record(this.id, "loadSnapshot", { bytes: payload.length });
    return this.#state();
  }

  abort() {
    this.stopped = true;
    this.audit.record(this.id, "abort", { fuelUsed: this.run?.fuelUsed ?? null });
  }

  // —— 状态帧数据（给 host.mjs 组帧） ——
  #state() {
    const run = this.run;
    const s = {
      run: this.id,
      state: run.state,
      fuelUsed: run.fuelUsed,
      heapBytes: this.sandbox.heapSize,
      outputBytes: this.outputBytes,
      output: this.output,
      calls: [...run.calls].map((c) => ({ id: c.id, fn: c.fn, args: c.args })),
    };
    if (run.state === "done") {
      s.value = run.value;
      // `exit()` 结束的 run（djs Run.exited）：驱动方据此记「正常提前结束」，
      // 不是脚本 threw。
      s.exited = run.exited;
      s.dropped = [...run.dropped].map((c) => c.id);
    }
    if (run.state === "threw") {
      s.error = { kind: run.error.kind, message: run.error.message };
      // JS 堆顶的 InternalError（out of memory）也是堆闸命中，归一报 budget_heap
      if (run.error.kind === "threw" && /out of memory/i.test(String(run.error.message))) {
        s.budget = { code: "budget_heap", message: run.error.message };
      }
      s.dropped = [...run.dropped].map((c) => c.id);
    }
    if (this.violation) {
      s.budget = this.violation; // 预算违规优先于脚本错误上报
      this.audit.record(this.id, "budget_violation", this.violation);
      this.violation = null;
    }
    return s;
  }
}
