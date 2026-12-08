#!/usr/bin/env bash
# Desk 闸门判据（#60 判据 8）：真起 nous-app → 真 HTTP → 真落盘。
#
#   ./scripts/check-desk.sh
#   NOUS_APP_BIN=/path/nous-app ./scripts/check-desk.sh   # 用现成产物（不编译）
#
# 断言（缺一不可）：
#   1. GET /v1/capabilities 里 `Presets` 模块 enabled == true 且 reason 消失；
#   2. PUT 一条模板后 GET /v1/presets/Session-Template 200 且 `presets` 非空；
#   3. #61：GET /v1/combos/Ultimate-Template 200 且 `combos` 是数组；
#   4. #175：`/v1/databases` 四条生命周期端点（列 / 建 / 改 / 删 + 幂等重放）；
#   5. #180：**多库段** —— faux 多库场景（default + work）→ 建库即开即用 → 建会话到非
#      default 库 → 收 SSE 三帧 → 归档 → 删库即下线；负向：错库 id 404 / 跨库 parent 拒绝。
#
# 载荷以 `wire.md` 的 §`/v1/presets` 为准：模块名是 `Presets`（旧的 `presets` 已拆成
# `Presets` / `Presets-Admin` / `Combos`），`PUT` 的 body 是**扁平**的 preset（不是 `{preset:…}`），
# 名册键是 `presets`（不是 `items`），combos 的段是 `Ultimate-Template`。
#
# 本脚本**不在 CI 里**（`.github/workflows/verify.yml` 不跑它）：它要一份真产物 + 真信号。
# 跑法：先在别处 `cargo build -p nous-server`（或在 CI 取产物），再
#   NOUS_APP_BIN=<产物> ./scripts/check-desk.sh
#
# SKIP 不是 PASS：任何一步跑不起来都打印 SKIP 到 stderr 并退出非 0。
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1
export PATH="$HOME/.cargo/bin:$PATH"

BIN="${NOUS_APP_BIN:-${CARGO_TARGET_DIR:-./target}/debug/nous-app}"
if [ ! -x "$BIN" ]; then
	printf 'SKIP: %s 不存在（先 cargo build -p nous-server，或设 NOUS_APP_BIN=现成产物）\n' "$BIN" >&2
	exit 1
fi
if ! command -v curl >/dev/null 2>&1; then
	printf 'SKIP: curl 不在 PATH\n' >&2
	exit 1
fi

TMP=$(mktemp -d)
trap 'kill ${PID:-} 2>/dev/null || true; wait ${PID:-} 2>/dev/null || true; rm -rf "$TMP"' EXIT

mkdir -p "$TMP/home" "$TMP/presets"
cat >"$TMP/preset.json" <<'JSON'
{"v":1,"name":"desk-gate","summary":"判据样本","description":"","category":["默认"],"requestId":"desk-gate-1"}
JSON

env HOME="$TMP/home" \
    NOUS_DB="$TMP/nous.db" \
    NOUS_PLUGINS_DB="$TMP/nous-plugins.db" \
    NOUS_PRESETS="$TMP/presets" \
    NOUS_LISTEN=127.0.0.1:0 \
    NOUS_FAUX_SCENARIO="${NOUS_FAUX_SCENARIO:-multi-db}" \
    "$BIN" >"$TMP/out" 2>"$TMP/err" &
PID=$!

ADDR=""
for _ in $(seq 1 100); do
	ADDR=$(grep -o '127\.0\.0\.1:[0-9]*' "$TMP/out" 2>/dev/null | head -1 || true)
	[ -n "$ADDR" ] && break
	kill -0 "$PID" 2>/dev/null || break
	sleep 0.1
done
if [ -z "$ADDR" ]; then
	printf 'SKIP: 服务没打出监听地址（stderr 如下）\n' >&2
	cat "$TMP/err" >&2
	exit 1
fi

FAILED=0
SKIPPED=0
check() { # $1=描述 $2=实际值 $3=期望值
	if [ "$2" = "$3" ]; then
		printf '  ✓ %s: %s\n' "$1" "$2"
	else
		printf '  ✗ %s: 实际 %s，期望 %s\n' "$1" "$2" "$3" >&2
		FAILED=$((FAILED + 1))
	fi
}

CAP=$(curl -sS --max-time 5 "http://$ADDR/v1/capabilities")
ENABLED=$(printf '%s' "$CAP" | python3 -c 'import json,sys; m=[m for m in json.load(sys.stdin)["modules"] if m["name"]=="Presets"]; print("true" if m and m[0]["enabled"] is True else "false")')
HAS_REASON=$(printf '%s' "$CAP" | python3 -c 'import json,sys; m=[m for m in json.load(sys.stdin)["modules"] if m["name"]=="Presets"]; print("true" if m and "reason" in m[0] else "false")')
check 'capabilities.Presets.enabled' "$ENABLED" 'true'
check 'capabilities.Presets.reason 消失' "$HAS_REASON" 'false'

CODE=$(curl -sS --max-time 5 -o "$TMP/put.json" -w '%{http_code}' \
	-X PUT -H 'content-type: application/json' \
	--data-binary @"$TMP/preset.json" \
	"http://$ADDR/v1/presets/Session-Template/desk-gate")
check 'PUT /v1/presets/Session-Template/desk-gate' "$CODE" '201'

CODE=$(curl -sS --max-time 5 -o "$TMP/roster.json" -w '%{http_code}' \
	"http://$ADDR/v1/presets/Session-Template")
check 'GET /v1/presets/Session-Template' "$CODE" '200'
COUNT=$(python3 -c 'import json,sys; print(len(json.load(open(sys.argv[1]))["presets"]))' "$TMP/roster.json")
if [ "$COUNT" -ge 1 ]; then
	printf '  ✓ roster.presets 非空: %s 条\n' "$COUNT"
else
	printf '  ✗ roster.presets 是空的 —— Desk 模板页会白屏\n' >&2
	FAILED=$((FAILED + 1))
fi

CODE=$(curl -sS --max-time 5 -o "$TMP/combos.json" -w '%{http_code}' \
	"http://$ADDR/v1/combos/Ultimate-Template")
check 'GET /v1/combos/Ultimate-Template' "$CODE" '200'
COMBOS_OK=$(python3 -c 'import json,sys; print("true" if isinstance(json.load(open(sys.argv[1]))["combos"], list) else "false")' "$TMP/combos.json")
check 'combos 是数组' "$COMBOS_OK" 'true'

# ── 库生命周期（#175）：模块自带 4 条 /v1/databases*，handler 在
#    crates/Data/Databases/src/routes.rs。**装配在 #176**，所以没挂载时是 SKIP，不是 PASS。
DBCODE=$(curl -sS --max-time 5 -o "$TMP/databases.json" -w '%{http_code}' \
	"http://$ADDR/v1/databases")
if [ "$DBCODE" = '404' ]; then
	printf 'SKIP: /v1/databases 还没挂载（#175 模块自带 routes，装配在 #176）\n' >&2
	SKIPPED=$((SKIPPED + 1))
else
	check 'GET /v1/databases' "$DBCODE" '200'
	DBLIST_OK=$(python3 -c 'import json,sys; print("true" if isinstance(json.load(open(sys.argv[1])).get("databases"), list) else "false")' "$TMP/databases.json")
	check 'databases 是数组' "$DBLIST_OK" 'true'

	cat >"$TMP/db-create.json" <<'JSON'
{"id":"desk-gate","displayName":"Desk 闸门","requestId":"desk-db-1"}
JSON
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-created.json" -w '%{http_code}' \
		-X POST -H 'content-type: application/json' \
		--data-binary @"$TMP/db-create.json" \
		"http://$ADDR/v1/databases")
	check 'POST /v1/databases' "$DBCODE" '201'
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-replay.json" -w '%{http_code}' \
		-X POST -H 'content-type: application/json' \
		--data-binary @"$TMP/db-create.json" \
		"http://$ADDR/v1/databases")
	check 'POST /v1/databases 重放' "$DBCODE" '200'

	cat >"$TMP/db-patch.json" <<'JSON'
{"version":0,"requestId":"desk-db-2","displayName":"Desk 闸门（改名）"}
JSON
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-patched.json" -w '%{http_code}' \
		-X PATCH -H 'content-type: application/json' \
		--data-binary @"$TMP/db-patch.json" \
		"http://$ADDR/v1/databases/desk-gate")
	check 'PATCH /v1/databases/desk-gate' "$DBCODE" '200'

	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-deleted.json" -w '%{http_code}' \
		-X DELETE "http://$ADDR/v1/databases/desk-gate?force=true")
	check 'DELETE /v1/databases/desk-gate' "$DBCODE" '200'
fi

# ── 多库（#180）：faux 多库场景 + 建库即开即用 + 非 default 库的会话/SSE/归档 + 删库下线。
#    进程带着 `NOUS_FAUX_SCENARIO=multi-db` 起：场景自己声明两个库（default / work），
#    启动装配先建清单/目录再 open_all —— 不需要先建库、也不需要重启。
SCOPED=$(curl -sS --max-time 5 -o "$TMP/work-sessions.json" -w '%{http_code}' \
	"http://$ADDR/v1/databases/work/sessions")
if [ "$SCOPED" = '404' ] || [ "$SCOPED" = '503' ]; then
	printf 'SKIP: /v1/databases/:db/* 还没挂载（#177/#180 装配缺失）：HTTP %s\n' "$SCOPED" >&2
	SKIPPED=$((SKIPPED + 1))
else
	check 'GET /v1/databases/work/sessions（场景声明的第二库）' "$SCOPED" '200'
	WORK_SID=$(python3 -c 'import json,sys; items=json.load(open(sys.argv[1]))["items"]; print(items[0]["id"] if items else "missing")' "$TMP/work-sessions.json")
	check 'work 库的会话 id（每库自己的号）' "$WORK_SID" '2'

	# 隔离负向：库 A 的会话 id 在库 B 的路由下 404（不串数据）。
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/foreign.json" -w '%{http_code}' \
		"http://$ADDR/v1/databases/work/sessions/1/entries")
	check '库 A 的会话 id 在库 B 下 404' "$DBCODE" '404'

	# 错库 id：清单里没有 → 404（503 只给「存在但没打开」）。
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/ghost.json" -w '%{http_code}' \
		"http://$ADDR/v1/databases/no-such-db/sessions")
	check 'GET /v1/databases/no-such-db/sessions' "$DBCODE" '404'

	# 跨库 parent 拒绝：default 的主 entry 是 10，work 的是 20；在 work 用 10 分叉 → 400。
	cat >"$TMP/fork.json" <<'JSON'
{"entryId":10}
JSON
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/fork-cross.json" -w '%{http_code}' \
		-X POST -H 'content-type: application/json' \
		--data-binary @"$TMP/fork.json" \
		"http://$ADDR/v1/databases/work/sessions/$WORK_SID/fork")
	check '跨库 parent（entryId 10 在 work 下）' "$DBCODE" '400'
	cat >"$TMP/fork-own.json" <<'JSON'
{"entryId":20}
JSON
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/fork-own-out.json" -w '%{http_code}' \
		-X POST -H 'content-type: application/json' \
		--data-binary @"$TMP/fork-own.json" \
		"http://$ADDR/v1/databases/work/sessions/$WORK_SID/fork")
	check '本库 parent（entryId 20 在 work 下）' "$DBCODE" '201'

	# **建库即开即用**：POST 之后紧接着打 scoped 路由，必须是 200（不是 503/404）。
	cat >"$TMP/db-live.json" <<'JSON'
{"id":"desk-live","displayName":"即开即用","requestId":"desk-db-live"}
JSON
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-live-created.json" -w '%{http_code}' \
		-X POST -H 'content-type: application/json' \
		--data-binary @"$TMP/db-live.json" \
		"http://$ADDR/v1/databases")
	check 'POST /v1/databases（desk-live）' "$DBCODE" '201'
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-live-sessions.json" -w '%{http_code}' \
		"http://$ADDR/v1/databases/desk-live/sessions")
	check '建库之后立刻 GET scoped（不重启）' "$DBCODE" '200'

	# 建会话到非 default 库。
	cat >"$TMP/session.json" <<'JSON'
{"name":"desk-multi"}
JSON
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/session-created.json" -w '%{http_code}' \
		-X POST -H 'content-type: application/json' \
		--data-binary @"$TMP/session.json" \
		"http://$ADDR/v1/databases/desk-live/sessions")
	check 'POST /v1/databases/desk-live/sessions' "$DBCODE" '201'
	LIVE_SID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$TMP/session-created.json")

	# 收 SSE：先订阅，再发一条消息（faux 真轮次），数到 ≥3 帧。
	curl -sN --max-time 25 "http://$ADDR/v1/databases/desk-live/sessions/$LIVE_SID/events" \
		>"$TMP/sse.txt" 2>/dev/null &
	SSEPID=$!
	sleep 0.7
	cat >"$TMP/message.json" <<'JSON'
{"content":"hi","waitMs":15000}
JSON
	DBCODE=$(curl -sS --max-time 20 -o "$TMP/message-out.json" -w '%{http_code}' \
		-X POST -H 'content-type: application/json' \
		--data-binary @"$TMP/message.json" \
		"http://$ADDR/v1/databases/desk-live/sessions/$LIVE_SID/messages")
	check 'POST messages（faux 真轮次）' "$DBCODE" '200'
	FRAMES=0
	for _ in $(seq 1 100); do
		FRAMES=$(grep -c '^data: ' "$TMP/sse.txt" 2>/dev/null || true)
		[ "${FRAMES:-0}" -ge 3 ] && break
		sleep 0.2
	done
	kill "$SSEPID" 2>/dev/null || true
	wait "$SSEPID" 2>/dev/null || true
	if [ "${FRAMES:-0}" -ge 3 ]; then
		printf '  ✓ SSE 帧数: %s（snapshot + 增量）\n' "$FRAMES"
	else
		printf '  ✗ SSE 只收到 %s 帧（要 ≥3：snapshot + message_start/entry_appended）\n' "${FRAMES:-0}" >&2
		FAILED=$((FAILED + 1))
	fi

	# 归档（轮次已结束：faux 答完之后不忙）。409 = 还在忙，重试几次再算红。
	DBCODE='000'
	for _ in $(seq 1 20); do
		DBCODE=$(curl -sS --max-time 5 -o "$TMP/archived.json" -w '%{http_code}' \
			-X POST "http://$ADDR/v1/databases/desk-live/sessions/$LIVE_SID/archive")
		[ "$DBCODE" = '200' ] && break
		sleep 0.5
	done
	check 'POST .../archive（非 default 库）' "$DBCODE" '200'

	# 删库即下线（force：刚归档的会话还在库里）。
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-live-deleted.json" -w '%{http_code}' \
		-X DELETE "http://$ADDR/v1/databases/desk-live?force=true")
	check 'DELETE /v1/databases/desk-live' "$DBCODE" '200'
	DBCODE=$(curl -sS --max-time 5 -o "$TMP/db-live-gone.json" -w '%{http_code}' \
		"http://$ADDR/v1/databases/desk-live/sessions")
	check '删库之后立刻 404（下线）' "$DBCODE" '404'

	# 同一物理文件被两个库 id 打开 = 装配层拒绝（`refuse: duplicate-database`）。
	# 脚本**构造不出**这个形状（对账会把「只有符号链接、没有真目录」的第二个名字当幽灵摘除），
	# 所以它不是 SKIP，而是由 Rust 判据守：
	#   tests/multidb_open_on_create.rs::two_database_ids_pointing_at_one_physical_directory_are_refused
	printf '  · 同文件双 open 拒绝：由 tests/multidb_open_on_create.rs 守（脚本构造不出重复物理目录）\n'
fi

if [ "$FAILED" -ne 0 ] || [ "$SKIPPED" -ne 0 ]; then
	printf 'check-desk: 红（%d 条红 / %d 条 SKIP；SKIP 不是 PASS）\n' "$FAILED" "$SKIPPED" >&2
	exit 1
fi
printf 'check-desk: 绿\n'
