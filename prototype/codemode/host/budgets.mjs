// #161 阶段 1：资源预算（保守默认值 + 阶段 0 实测校准）。
//
// 票面 §8：默认预算先采用有依据的保守值并写进配置/文档，最终数值必须由本地
// 基准和恶意脚本测试校准。依据见 PROTOCOL.md 的预算表：
// - maxFuel 2M：阶段 0 真实脚本单 run < 1,000；2M 给足 3 个量级余量仍能秒级拦死循环。
// - memoryLimit 32MiB：阶段 0 微脚本 heap ~190KB；32MiB 覆盖中等 JSON 处理，
//   同时让 `"x".repeat(100MB)` 立刻撞 memory。
// - deadlineMs 30s：host-driven run 一拍亚毫秒；30s 是「驱动方失联也不至于挂死」的兜底。
// - maxOutputBytes 1MiB：与扩展帧/SSE 上限同数（spec 4.5），text/console 合计。
// - snapshot/deliveries 上限：阶段 0 实测 snapshot ~2.2KB，2MiB 是三个量级余量。

export const DEFAULT_BUDGETS = {
  maxFuel: 2_000_000,
  fuelSlice: 100_000,
  memoryLimit: 32 * 1024 * 1024,
  deadlineMs: 30_000,
  maxOutputBytes: 1024 * 1024,
  maxSnapshotBytes: 2 * 1024 * 1024,
  maxDeliveriesBytes: 2 * 1024 * 1024,
};

// begin 帧可携带 budgets 覆盖（判据/负向测试要极小值；生产由 Rust 适配层下发同一形状）。
export function resolveBudgets(override) {
  const b = { ...DEFAULT_BUDGETS };
  if (override && typeof override === "object") {
    for (const k of Object.keys(DEFAULT_BUDGETS)) {
      const v = override[k];
      if (v === undefined || v === null) continue;
      if (typeof v !== "number" || !Number.isFinite(v) || v <= 0) {
        throw new Error(`budget ${k} must be a positive finite number`);
      }
      b[k] = v;
    }
  }
  return b;
}
