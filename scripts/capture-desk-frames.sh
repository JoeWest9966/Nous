#!/usr/bin/env bash
# NousDesk #79 的**真**首帧与 SSE 帧夹具（`#160` F4）。
#
#   NOUS_APP_BIN=/path/to/nous-app ./scripts/capture-desk-frames.sh
#
# 干什么：对 `nous_server::scenarios::CATALOG` 的 11 条场景各起一个**真进程**（临时库），
# 读真 SSE，把 `fixtures/desk-79/` 里的两份东西写出来：
#
#   <scenario>.first-frame.json   重连第一帧（完整基线 snapshot，一个 JSON 对象）
#   <scenario>.frames.jsonl       这一轮抓到的全部帧（一行一帧，按到达顺序）
#
# 为什么要有这两份：Desk #79 只要 `wire.md` 与这些 JSON 就能画状态，不必读 Rust 内部类型；
# 引擎漂了由 `crates/Nous/Server/tests/faux_scenarios.rs` 的夹具判据抓红（键集对比）。
#
# SKIP 不是 PASS：产物不存在 / curl 不在 / 进程起不来，一律打印 SKIP 到 stderr 并退出非 0。
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1

BIN="${NOUS_APP_BIN:-${CARGO_TARGET_DIR:-./target}/debug/nous-app}"
OUT="fixtures/desk-79"

if [ ! -x "$BIN" ]; then
	printf 'SKIP: %s 不存在（先构建 nous-app，或用 NOUS_APP_BIN 指过去）\n' "$BIN" >&2
	exit 1
fi
if ! command -v curl >/dev/null 2>&1; then
	printf 'SKIP: curl 不在 PATH\n' >&2
	exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
	printf 'SKIP: python3 不在 PATH\n' >&2
	exit 1
fi

mkdir -p "$OUT"
WORK=$(mktemp -d)
PID=""
cleanup() {
	[ -n "$PID" ] && kill "$PID" 2>/dev/null
	[ -n "$PID" ] && wait "$PID" 2>/dev/null
	rm -rf "$WORK"
}
trap cleanup EXIT

# 场景名按票面第 6 节的顺序；与 `scenarios::CATALOG` 一一对应（那条由单元测试守）。
SCENARIOS="multi-message afterrun retry-poll-limit park approval nested steer-followup reset-handoff compaction recovered slow-stream context-edit"

# 每条场景：SSE 抓多久（毫秒）、要不要先发一条消息（provider 场景才需要）。
case_timeout() {
	case "$1" in
	multi-message) echo 8000 ;;
	slow-stream) echo 9000 ;;
	steer-followup) echo 3000 ;;
	*) echo 1000 ;;
	esac
}
needs_message() {
	case "$1" in
	multi-message | slow-stream) return 0 ;;
	*) return 1 ;;
	esac
}

FAILED=0
for NAME in $SCENARIOS; do
	DIR="$WORK/$NAME"
	mkdir -p "$DIR"
	env HOME="$DIR" \
		NOUS_DB="$DIR/nous.db" \
		NOUS_TOKEN_FILE="$DIR/no-token" \
		NOUS_LISTEN=127.0.0.1:0 \
		NOUS_PROVIDER=faux \
		NOUS_FAUX_SCENARIO="$NAME" \
		"$BIN" >"$DIR/out" 2>"$DIR/err" &
	PID=$!
	ADDR=""
	for _ in $(seq 1 150); do
		ADDR=$(grep -o '127\.0\.0\.1:[0-9]*' "$DIR/out" 2>/dev/null | head -1 || true)
		[ -n "$ADDR" ] && break
		kill -0 "$PID" 2>/dev/null || break
		sleep 0.1
	done
	if [ -z "$ADDR" ]; then
		printf 'FAIL %s: 进程没打出监听地址\n' "$NAME" >&2
		cat "$DIR/err" >&2
		FAILED=$((FAILED + 1))
		kill "$PID" 2>/dev/null
		wait "$PID" 2>/dev/null
		PID=""
		continue
	fi

	RAW="$DIR/stream.jsonl"
	( curl -sS -N --max-time "$(awk "BEGIN{print $(case_timeout "$NAME")/1000}")" \
		"http://$ADDR/v1/sessions/1/events" >"$RAW" 2>"$DIR/curl.err" ) &
	CURL_PID=$!
	# 等首帧到场再发消息（快照立刻到，场景不许等轮次）。
	for _ in $(seq 1 100); do
		grep -q '"type":"snapshot"' "$RAW" 2>/dev/null && break
		sleep 0.05
	done
	if needs_message "$NAME"; then
		curl -sS --max-time 5 -H 'content-type: application/json' \
			-d "{\"content\":\"capture\",\"requestId\":\"capture-$NAME\"}" \
			"http://$ADDR/v1/sessions/1/messages" >"$DIR/post.json" || true
	fi
	if [ "$NAME" = "steer-followup" ]; then
		# 队列的两条真链路：忙时受理一条（进队尾）→ abort（keep 留着、其余撤）。
		curl -sS --max-time 5 -H 'content-type: application/json' \
			-d '{"content":"one more","requestId":"req-http","whenBusy":"queue"}' \
			"http://$ADDR/v1/sessions/1/messages" >"$DIR/post.json" || true
		curl -sS --max-time 5 -X POST "http://$ADDR/v1/sessions/1/abort" >"$DIR/abort.json" || true
	fi
	wait "$CURL_PID" 2>/dev/null

	kill "$PID" 2>/dev/null
	wait "$PID" 2>/dev/null
	PID=""

	python3 - "$RAW" "$OUT/$NAME" "$NAME" <<'PY' || FAILED=$((FAILED + 1))
import json, sys

raw_path, out_prefix, name = sys.argv[1], sys.argv[2], sys.argv[3]
frames = []
with open(raw_path, "r", encoding="utf-8", errors="replace") as handle:
    for line in handle:
        line = line.strip()
        if not line.startswith("data: "):
            continue
        try:
            frames.append(json.loads(line[len("data: "):]))
        except json.JSONDecodeError:
            continue
if not frames:
    print(f"FAIL {name}: 一帧都没抓到", file=sys.stderr)
    sys.exit(1)
first = frames[0]
if first.get("type") != "snapshot":
    print(f"FAIL {name}: 第一帧不是 snapshot：{first.get('type')}", file=sys.stderr)
    sys.exit(1)
with open(out_prefix + ".first-frame.json", "w", encoding="utf-8") as handle:
    json.dump(first, handle, ensure_ascii=False, indent=2, sort_keys=True)
    handle.write("\n")
with open(out_prefix + ".frames.jsonl", "w", encoding="utf-8") as handle:
    for frame in frames:
        handle.write(json.dumps(frame, ensure_ascii=False, sort_keys=True) + "\n")
print(f"  ✓ {name}: {len(frames)} 帧")
PY
done

if [ "$FAILED" -ne 0 ]; then
	printf 'capture-desk-frames: %d 条场景失败\n' "$FAILED" >&2
	exit 1
fi
printf 'capture-desk-frames: 写好 %s/*.first-frame.json + *.frames.jsonl\n' "$OUT"
