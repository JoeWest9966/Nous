#!/usr/bin/env bash
# #161 2a 的分块判据（本 key 工作树专用，不进 verify.sh）：
#   1. 内核接缝（ToolTx / ResultWithWrites）
#   2. FrameProc（隔离 + 帧通道）
#   3. c161 主链（真 Node 宿主端到端 + 窗口/崩溃/abort/递归/重放）
set -o pipefail
cd "$(dirname "$0")/.." || exit 1

echo "=== 1. pi-durable tasks_tool_tx ==="
cargo test -p pi-durable --test tasks_tool_tx 2>&1 | tail -40
echo "=== 2. library-extend frame_proc ==="
cargo test -p library-extend --test frame_proc 2>&1 | tail -40
echo "=== 3. nous-sessions c161_codemode_mainchain ==="
cargo test -p nous-sessions --test c161_codemode_mainchain 2>&1 | tail -400
echo "=== c161 done ==="
