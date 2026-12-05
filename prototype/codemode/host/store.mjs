// #161 阶段 3：脚本 `store(key, value)` / `load(key)` 的会话级 JSON store。
//
// 语义照上游 `pi-codemode` 的 prelude（`MAX_STORE_VALUE_CHARS` /
// `MAX_STORE_TOTAL_CHARS` / `store(key, undefined)` = 删除 / 值是 JSON 文本）：
// - **只缓冲**：脚本写完不是立刻生效，宿主把写入攒成 `{set, delete}` 批次，随
//   `snapshotData` / 终态 `state` 帧交给驱动方；真正落库（`pi.codemode.store`，
//   conversation scope、`history:"rewindable"`、`fork:"asOf"`）由 durable 在**成功终态
//   的同一次提交**里应用（阶段 2a 的窗口/终态提交已经接好，见 NOT_DONE 说明）。
// - **成功才写、失败不写**：`threw` 的 state 帧不带 `storeWrites`；`exit()` 是正常
//   结束（done），写入保留（票 §6.3）。
// - **rewind / fork-asOf**：fork 点 = 帧里给的那份 `store` 快照（durable 从
//   conversation 文档按 asOf 取），宿主不读任何跨 run 的进程内状态；同一 run 的每次
//   重放拿到同一份起始快照，因此重放产出的写入与第一次逐字相同（幂等，不是叠加）。
//
// 大小按**字符**算（key + JSON 文本），与上游一致；超限是脚本可捕获的 RangeError。
export const MAX_STORE_VALUE_CHARS = 256 * 1024;
export const MAX_STORE_TOTAL_CHARS = 1024 * 1024;

const STORE_HINT =
  "store() is for small state such as IDs or summaries. Show images with image(), keep large data in variables, or write it to a file with a tool.";

function stringifyKey(key) {
  try {
    return JSON.stringify(key);
  } catch {
    return String(key);
  }
}

export class StoreBuffer {
  /** `values`：帧里的起始快照（JSON 对象）；缺席 = 空 store（新会话）。 */
  constructor(values) {
    /** key -> JSON 文本（唯一真相，和上游 prelude 一样）。 */
    this.stored = new Map();
    /** key -> JSON 文本，或 `undefined`（删除）；本轮尚未提交的写入。 */
    this.pending = new Map();
    this.chars = 0;
    if (values !== undefined && values !== null) {
      if (typeof values !== "object" || Array.isArray(values)) {
        throw new Error("store snapshot must be a JSON object");
      }
      for (const [key, value] of Object.entries(values)) {
        const json = JSON.stringify(value);
        if (json === undefined) continue;
        this.stored.set(key, json);
        this.chars += key.length + json.length;
      }
    }
  }

  /** `load(key)`：起始快照 + 本轮已缓冲的写入，解析成新对象（脚本改不到缓冲）。 */
  read(key) {
    if (typeof key !== "string") throw new TypeError("load() key must be a string");
    if (this.pending.has(key)) {
      const json = this.pending.get(key);
      return json === undefined ? undefined : JSON.parse(json);
    }
    const json = this.stored.get(key);
    return json === undefined ? undefined : JSON.parse(json);
  }

  /** `store(key, value)`：`value === undefined` 删除；超限抛 RangeError（脚本可捕获）。 */
  write(key, value) {
    if (typeof key !== "string") throw new TypeError("store() key must be a string");
    const previous = this.stored.has(key) ? key.length + this.stored.get(key).length : 0;
    if (value === undefined) {
      this.stored.delete(key);
      this.chars -= previous;
      this.pending.set(key, undefined);
      return;
    }
    let json;
    try {
      json = JSON.stringify(value);
    } catch (error) {
      throw new TypeError(
        `store(${stringifyKey(key)}) value is not JSON-serializable: ${
          error instanceof Error ? error.message : String(error)
        }`,
      );
    }
    if (json === undefined) {
      throw new TypeError(`store(${stringifyKey(key)}) value is not JSON-serializable`);
    }
    if (json.length > MAX_STORE_VALUE_CHARS) {
      throw new RangeError(
        `store(${stringifyKey(key)}) value has ${json.length} characters of JSON, more than the limit of ${MAX_STORE_VALUE_CHARS}. ${STORE_HINT}`,
      );
    }
    const next = this.chars - previous + key.length + json.length;
    if (next > MAX_STORE_TOTAL_CHARS) {
      throw new RangeError(
        `store is full: stored values would exceed ${MAX_STORE_TOTAL_CHARS} characters of JSON. Delete keys with store(key, undefined). ${STORE_HINT}`,
      );
    }
    this.stored.set(key, json);
    this.chars = next;
    this.pending.set(key, json);
  }

  /** 恢复时把已持久化的缓冲写入回灌（loadSnapshot 帧的 `storeWrites`）。 */
  restoreWrites(writes) {
    if (writes === undefined || writes === null) return;
    for (const key of writes.delete ?? []) {
      this.write(key, undefined);
    }
    for (const [key, value] of Object.entries(writes.set ?? {})) {
      this.write(key, value);
    }
  }

  /** 驱动方要提交的批次：`{set: {key: value}, delete: [key]}`（delete 先、set 后）。 */
  writes() {
    const set = {};
    const del = [];
    for (const [key, json] of this.pending) {
      if (json === undefined) del.push(key);
      else set[key] = JSON.parse(json);
    }
    return { set, delete: del };
  }

  isEmpty() {
    return this.pending.size === 0;
  }

  /** 当前可见值（仅供判据/审计看，不进 state 帧）。 */
  snapshot() {
    const values = {};
    for (const [key, json] of this.stored) values[key] = JSON.parse(json);
    return values;
  }
}
