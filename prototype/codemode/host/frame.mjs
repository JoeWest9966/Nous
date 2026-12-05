// #161 阶段 1：Code Mode JS 宿主的帧编解码。
//
// 形状对齐仓内扩展帧（crates/Library/ExtendSDK/src/frame.rs）：一对管道 +
// 4 字节大端长度 + JSON payload。单帧上限 1MB，双向各算各的；拒绝发生在
// 读入/分配之前（先看长度前缀）。管道断开即进程死亡，不做心跳。
//
// 与 ExtendSDK 的差异：这是 Code Mode 宿主自己的协议版本（CODEMODE_PROTOCOL），
// 不复用扩展协议 v4 的帧语义——两个进程族各自演进，版本号独立。

export const CODEMODE_PROTOCOL = 1;
export const MAX_FRAME_BYTES = 1024 * 1024;

export class FrameError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code; // "oversized" | "short_prefix" | "closed" | "bad_json"
  }
}

// —— 读：一个可异步入队 chunk 的来源（Node stream）上按帧解析 ——
export function makeFrameReader(readable) {
  let buf = Buffer.alloc(0);
  let ended = false;
  const queue = [];
  const waiters = [];
  readable.on("data", (chunk) => {
    buf = buf.length === 0 ? chunk : Buffer.concat([buf, chunk]);
    pump();
  });
  readable.on("end", () => {
    ended = true;
    pump();
  });
  readable.on("error", (err) => {
    ended = true;
    queue.push({ err });
    pump();
  });

  function pump() {
    while (true) {
      if (buf.length >= 4) {
        const declared = buf.readUInt32BE(0);
        if (declared > MAX_FRAME_BYTES) {
          const e = new FrameError("oversized", `frame too large: declared=${declared} limit=${MAX_FRAME_BYTES}`);
          queue.push({ err: e });
          // 超限：不读 payload，直接判死（与 EX-58 同规矩）
          ended = true;
          readable.destroy();
          break;
        }
        if (buf.length >= 4 + declared) {
          const payload = buf.subarray(4, 4 + declared);
          buf = buf.subarray(4 + declared);
          let frame;
          try {
            frame = JSON.parse(payload.toString("utf8"));
          } catch (err) {
            queue.push({ err: new FrameError("bad_json", String(err.message)) });
            continue;
          }
          queue.push({ frame });
          continue;
        }
      }
      break;
    }
    while (waiters.length && queue.length) {
      waiters.shift()(queue.shift());
    }
    if (ended) {
      while (waiters.length) {
        const w = waiters.shift();
        if (!queue.length) queue.push({ err: new FrameError("closed", "frame channel closed") });
        w(queue.shift());
      }
    }
  }

  return function readFrame() {
    if (queue.length) {
      const item = queue.shift();
      if (item.err) throw item.err;
      return Promise.resolve(item.frame);
    }
    if (ended) {
      return Promise.reject(new FrameError("closed", "frame channel closed"));
    }
    return new Promise((resolve, reject) => {
      waiters.push((item) => {
        if (item.err) reject(item.err);
        else resolve(item.frame);
      });
    });
  };
}

// —— 写：超限在序列化后、写之前拒绝 ——
export async function writeFrame(writable, frame) {
  const payload = Buffer.from(JSON.stringify(frame), "utf8");
  if (payload.length > MAX_FRAME_BYTES) {
    throw new FrameError("oversized", `frame too large: declared=${payload.length} limit=${MAX_FRAME_BYTES}`);
  }
  const prefix = Buffer.alloc(4);
  prefix.writeUInt32BE(payload.length, 0);
  await new Promise((resolve, reject) => {
    writable.write(Buffer.concat([prefix, payload]), (err) => (err ? reject(err) : resolve()));
  });
}
