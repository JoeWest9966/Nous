// #161 阶段 1：结构化审计。每次 run 的 begin/结算/快照/拒绝都留 JSONL 一行。
// 阶段 1 落文件（路径由 argv/env 给），阶段 2 由 Rust 适配层换成自己的审计通道。
// 审计写失败是致命的：宁可停也不许「跑过但没记录」。
import { appendFileSync } from "node:fs";

export class Audit {
  constructor(file) {
    this.file = file;
    this.count = 0;
  }
  record(runId, event, details = {}) {
    const line = JSON.stringify({ ts: new Date().toISOString(), run: runId, event, ...details });
    if (this.file) appendFileSync(this.file, line + "\n");
    else process.stderr.write(line + "\n"); // 没配文件时至少留结构化 stderr
    this.count++;
  }
}
