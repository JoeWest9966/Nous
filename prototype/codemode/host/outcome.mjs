// #161 阶段 3：一个 nested 工具结果 → 脚本看到的 outcome（`structuredOutput` 特例）。
//
// 这段是**驱动方/适配层的语义**（阶段 2 的 Rust adapter 同一套；宿主只在 calls[] 里给出
// `structured` 标志）。上游 `pi-durable/src/codemode/codemode.ts` 的 `outcomeOf`
// 逐条照搬，因为差分判据要的就是这个：
// - 声明了 `structuredOutputSchema` 的工具（`structured:true`）：resolve 成
//   `structuredOutput`；**错误结果带值时也 resolve**（`bash` 非零退出带
//   `{output, exitCode}` 是脚本该读的值，不是异常）。
// - 没声明的工具：resolve 成它的文本输出（image block 丢掉，只留 text）。
//   错误结果一律 reject，message 优先取文本输出，否则取 error 级 diagnostics。
// - 没声明但错误结果带 `structuredOutput` 时：reject 的 Error 上挂
//   `structuredOutput` 属性（上游的 `properties`），脚本仍能读，但走 catch 分支。
function isText(item) {
  return typeof item === "object" && item !== null && item.type === "text";
}

/** 无 schema 工具折叠后的文本：字符串、单张图、或 text/image block 数组。 */
export function textOf(value) {
  if (typeof value === "string") return value;
  if (!Array.isArray(value)) return "";
  return value.flatMap((item) => (isText(item) ? [item.text] : [])).join("\n");
}

/**
 * `result` 形状照 `NestedToolExecutionResult`：
 * `{ isError, structuredOutput?, diagnostics?: [{severity, code?, message}] }`。
 */
export function outcomeOf(name, structured, result) {
  const value = structured ? result.structuredOutput : textOf(result.structuredOutput);
  if (!result.isError || (structured && value !== undefined)) return { ok: true, value };
  const message = structured ? "" : value;
  const diagnostics = (result.diagnostics ?? [])
    .filter((diagnostic) => diagnostic.severity === "error")
    .map((diagnostic) => diagnostic.message)
    .join("\n");
  return {
    ok: false,
    message: message || diagnostics || `Tool ${name} failed`,
    ...(value === undefined ? {} : { properties: { structuredOutput: value } }),
  };
}

/** outcome → `settle` 帧的 `{ok, value, properties?}`（宿主把 properties 挂到脚本的 Error 上）。 */
export function settleFrame(outcome) {
  if (outcome.ok) return { ok: true, value: outcome.value };
  return {
    ok: false,
    value: String(outcome.message ?? ""),
    ...(outcome.properties === undefined ? {} : { properties: outcome.properties }),
  };
}
