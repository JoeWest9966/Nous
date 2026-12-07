#!/usr/bin/env bash
# Desk 闸门判据（#60 判据 8）：真起 nous-app → 真 HTTP → 真落盘。
#
#   ./scripts/check-desk.sh
#
# 断言三件事（缺一不可）：
#   1. GET /v1/capabilities 里 `Presets` 模块 enabled == true 且 reason 消失；
#   2. PUT 一条模板后 GET /v1/presets/Session-Template 200 且 `presets` 非空；
#   3. #61：GET /v1/combos/Ultimate-Template 200 且 `combos` 是数组。
#
# 载荷以 `wire.md` 的 §`/v1/presets` 为准：模块名是 `Presets`（旧的 `presets` 已拆成
# `Presets` / `Presets-Admin` / `Combos`），`PUT` 的 body 是**扁平**的 preset（不是 `{preset:…}`），
# 名册键是 `presets`（不是 `items`），combos 的段是 `Ultimate-Template`。
#
# SKIP 不是 PASS：任何一步跑不起来都打印 SKIP 到 stderr 并退出非 0。
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1
export PATH="$HOME/.cargo/bin:$PATH"

BIN="${CARGO_TARGET_DIR:-./target}/debug/nous-app"
if [ ! -x "$BIN" ]; then
	printf 'SKIP: %s 不存在（先 cargo build -p nous-server）\n' "$BIN" >&2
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

if [ "$FAILED" -ne 0 ] || [ "$SKIPPED" -ne 0 ]; then
	printf 'check-desk: 红（%d 条红 / %d 条 SKIP；SKIP 不是 PASS）\n' "$FAILED" "$SKIPPED" >&2
	exit 1
fi
printf 'check-desk: 绿\n'
