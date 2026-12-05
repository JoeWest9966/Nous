#!/usr/bin/env bash
# 在编译机（或任何干净 checkout）跑 Code Mode 宿主的全部判据。
#
# 宿主的 node_modules 不入库（build.sh 的 rsync 也排除它），所以这里先按锁文件装依赖：
# 依赖只有 `@earendil-works/djs@0.3.1`（无传递依赖），装完直接跑 `node run-tests.mjs`。
#
# 用法（在仓根）：bash prototype/codemode/host/run-remote.sh
# 编译机上也可以：/opt/_notes/pidualign/build.sh cm3 bg bash prototype/codemode/host/run-remote.sh
set -euo pipefail
cd "$(dirname "$0")"

if [ ! -d node_modules/@earendil-works/djs ]; then
  npm install --no-audit --no-fund
fi

exec node run-tests.mjs
