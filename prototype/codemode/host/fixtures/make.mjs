// 造「上一版 djs 的真实 snapshot fixture」（票 #161 §7.1 / §11）。
//
// 用法（**用上一版官方包**跑本仓的宿主，不要用当前版本 —— 那样等于没验升级）：
//
//   cp -a prototype/codemode/host /tmp/host-old
//   cd /tmp/host-old
//   # package.json 的 dependencies 与 engine.mjs 的 DJS_VERSION 改成上一版，例如 0.3.0
//   npm install
//   node fixtures/make.mjs /tmp/host-old prototype/codemode/host/fixtures
//
// 产物：`snapshot-djs-<旧版本>-window0.json`（begin 之后、任何交付之前）与
// `-window1.json`（第一次交付之后，带 deliveries）。两个都是真实 payload：
// 不是手写 JSON、不是截断模拟。
import { spawn } from "node:child_process";
import { writeFileSync } from "node:fs";
import { makeFrameReader, writeFrame } from "../frame.mjs";

const hostDir = process.argv[2];
const outDir = process.argv[3];
if (!hostDir || !outDir) {
  console.error("usage: node fixtures/make.mjs <host-dir-of-the-old-djs> <fixtures-dir>");
  process.exit(2);
}

// 判据脚本：两波调用 + text/console（sync 调用也占 djs 的 call id —— 快照里 id 是 2/4）。
const CODE = `text("wave-1");
const a = await tools.echo({ v: 1 });
console.log("got", a);
const b = await tools.echo({ v: 2 });
return { a, b };`;
const TOOLS = [{ name: "echo", description: "Echo a value back (fixture tool)", structured: true }];
const DETERMINISTIC = { startedAt: 1700000000000, seed: "161" };

const proc = spawn(process.execPath, [`${hostDir}/host.mjs`], { stdio: ["pipe", "pipe", "pipe"] });
proc.stderr.on("data", (data) => process.stderr.write(`[host] ${data}`));
const readFrame = makeFrameReader(proc.stdout);
let seq = 0;
async function send(frame) {
  const req = `fx${++seq}`;
  await writeFrame(proc.stdin, { v: 1, req, ...frame });
  for (;;) {
    const response = await readFrame();
    if (response.req === req) return response;
  }
}

const ready = await send({ type: "hello" });
const begin = await send({ type: "begin", run: "fixture", code: CODE, tools: TOOLS, ...DETERMINISTIC });
if (begin.type !== "state") throw new Error(JSON.stringify(begin));

function doc(snapshot, phase) {
  return {
    djs: ready.djs,
    hostV: ready.hostV,
    producedBy: `@earendil-works/djs@${ready.djs}（上一版）跑本仓 host.mjs 导出的真实快照`,
    note: "真实快照 fixture：升级 djs 时必须能加载它并续跑到同一结果（票 #161 §7.1/§11）。重造方法见 fixtures/README.md。",
    phase,
    code: CODE,
    tools: TOOLS,
    deterministic: DETERMINISTIC,
    snapshot: {
      payloadB64: snapshot.payloadB64,
      bytes: snapshot.bytes,
      sha256: snapshot.sha256,
    },
    deliveries: snapshot.deliveries,
    openCalls: snapshot.openCalls,
    fuelUsed: snapshot.fuelUsed,
    output: snapshot.output,
    storeWrites: snapshot.storeWrites,
    options: snapshot.options,
    deadline: snapshot.deadline,
  };
}

if (ready.djs === "0.3.1") {
  console.error("拒绝：这个宿主就是当前锁定版本，用它造的 fixture 验不了「上一版」");
  process.exit(1);
}

// window0：begin 之后、任何交付之前
const snapshot0 = await send({ type: "snapshot", run: "fixture" });
if (snapshot0.type !== "snapshotData") throw new Error(JSON.stringify(snapshot0));
writeFileSync(
  `${outDir}/snapshot-djs-${ready.djs}-window0.json`,
  `${JSON.stringify(doc(snapshot0, "window0-idle-before-any-delivery"), null, 2)}\n`,
);

// window1：交付第一个调用、推进到下一个 idle 之后再拍（带一条 delivery）
const first = begin.calls[0];
const settled = await send({
  type: "settle",
  run: "fixture",
  callId: first.id,
  ok: true,
  value: first.args[0].v,
  // 虚拟时钟写死在确定性起点：fixture 的 payload 里嵌着它，不带就会随墙钟变
  //（真实快照照样是真实的，只是重造不可复现）。
  now: DETERMINISTIC.startedAt,
});
if (settled.type !== "ack") throw new Error(JSON.stringify(settled));
const advanced = await send({ type: "advance", run: "fixture" });
if (advanced.type !== "state" || advanced.state !== "idle") throw new Error(JSON.stringify(advanced));
const snapshot1 = await send({ type: "snapshot", run: "fixture" });
if (snapshot1.type !== "snapshotData") throw new Error(JSON.stringify(snapshot1));
writeFileSync(
  `${outDir}/snapshot-djs-${ready.djs}-window1.json`,
  `${JSON.stringify(doc(snapshot1, "window1-after-first-delivery"), null, 2)}\n`,
);

console.error(
  `written djs=${ready.djs}: window0 ${snapshot0.bytes}B (calls ${JSON.stringify(snapshot0.openCalls.map((c) => c.id))}), ` +
    `window1 ${snapshot1.bytes}B (calls ${JSON.stringify(snapshot1.openCalls.map((c) => c.id))}, ` +
    `deliveries ${snapshot1.deliveries.length})`,
);
await send({ type: "end" });
