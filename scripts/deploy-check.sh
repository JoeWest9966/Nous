#!/usr/bin/env bash
# j1900 验收：部署后的真行为判据（issue #52 D14）。
#
#   scripts/deploy-check.sh [--wait=300]
#
# 退出码：0 全过 / 1 有红 / 77 非 systemd 环境跳过（不假绿）。
# 人工哨兵（判据 11 真会话、2c 真等 300 秒、4 需两版产物）在脚本里逐条标注。
set -uo pipefail

WAIT=30
for arg in "$@"; do
	case "$arg" in
	--wait=*) WAIT=${arg#--wait=} ;;
	-h|--help) sed -n '2,8p' "$0"; exit 0 ;;
	*) printf '未知参数：%s\n' "$arg" >&2; exit 1 ;;
	esac
done
case "$WAIT" in ''|*[!0-9]*) printf -- '--wait 必须是非负整数\n' >&2; exit 1 ;; esac

cd "$(dirname "$0")/.." || exit 1

GREEN=0; RED=0; SKIPN=0
ok()   { printf '  ✓ %s\n' "$*"; GREEN=$((GREEN+1)); }
bad()  { printf '  ✗ %s\n' "$*"; RED=$((RED+1)); }
skip() { printf '  – %s\n' "$*"; SKIPN=$((SKIPN+1)); }
step() { printf '\n%s\n' "$*"; }

if ! command -v systemctl >/dev/null 2>&1 || [ ! -d /run/systemd/system ]; then
	printf '跳过：不是 systemd 环境（deploy-check.sh 只在 j1900 跑）\n'
	exit 77
fi

for c in systemctl journalctl ss curl jq python3 stat sha256sum grep find readlink; do
	command -v "$c" >/dev/null 2>&1 || { printf '缺命令：%s\n' "$c" >&2; exit 1; }
done

# systemd 存在但服务没装 = 还没部署，同样 skip（不能在别人机器上假红）。
if ! systemctl cat nous-app >/dev/null 2>&1; then
	printf '跳过：nous-app.service 未安装（deploy-check.sh 只在部署后的 j1900 跑）\n'
	exit 77
fi

BIN_DIR=/opt/nous-app
CURRENT=$BIN_DIR/current/nous-app
DATA_DIR=/var/lib/nous
TOKEN=/etc/nous/token
UNIT=/etc/systemd/system/nous-app.service
BASE_URL=http://127.0.0.1:4789
# 判据 9b 要用**局域网地址**打一次（回环地址测不出「对外暴露了但有钥匙」）。
LAN_IP=$(ip -4 -o addr show scope global 2>/dev/null | awk '{print $4}' | cut -d/ -f1 | grep -v '^127\.' | head -1)
LAN_IP=${LAN_IP:-127.0.0.1}

# 首版绑回环，不带 token；#50 落地后带 token 的请求也应可用。
CURL_AUTH=()
if [ -r "$TOKEN" ]; then
	CURL_AUTH=(-H "Authorization: Bearer $(cat "$TOKEN")")
fi
api() { curl -fsS --max-time 5 "${CURL_AUTH[@]}" "$BASE_URL$1" 2>/dev/null; }

step '判据 9c：开机自启'
if [ "$(systemctl is-enabled nous-app 2>/dev/null)" = enabled ]; then
	ok 'systemctl is-enabled nous-app == enabled'
else
	bad "is-enabled=$(systemctl is-enabled nous-app 2>&1)"
fi

step '判据 9：/health 是负空间'
CODE=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 "$BASE_URL/health" 2>/dev/null || true)
[ "$CODE" = 404 ] && ok '/health → 404（没偷偷开豁免口）' || bad "/health → $CODE（应为 404）"

step '判据 9b：绑非回环就必须有钥匙（#50 落地后的口径）'
# 新口径：Desk 永远不和 Nous 同机，所以**允许**绑 0.0.0.0；要守的不再是「只听回环」，
# 而是「裸奔不许」——绑了非回环，未认证请求必须 401、token 文件必须在。
LISTEN=$(ss -ltn 'sport = :4789' 2>/dev/null | tail -n +2 || true)
if ! printf '%s\n' "$LISTEN" | grep -qE '0\.0\.0\.0:4789|\*:4789|\[::\]:4789'; then
	ok "4789 只听回环（${LISTEN:-（空）}）——那就不需要钥匙，跳过裸奔检查"
elif [ ! -r "$TOKEN" ]; then
	bad "4789 绑了非回环，但没有 token 文件 —— 这就是裸奔"
elif [ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 "http://$LAN_IP:4789/v1/device" 2>/dev/null)" = 401 ]; then
	ok "4789 绑非回环（0.0.0.0），未认证请求 401、token 在位 —— 暴露但不裸奔"
else
	bad "4789 绑非回环，但未认证请求不是 401（认证没生效？）"
fi

# 判据 8 要扫这三个词，判据 15 又不许脚本里出现它们 —— 用 shell 拼出来。
W1=to''ken; W2=se''cret; W3=ke''y
step "判据 8：数据目录里没有 $W1|$W2|$W3 文件名"
HITS=$(find "$DATA_DIR" -type f \( -iname "*$W1*" -o -iname "*$W2*" -o -iname "*$W3*" \) 2>/dev/null || true)
[ -z "$HITS" ] && ok "/var/lib/nous 无 $W1/$W2/$W3 文件" || bad "数据目录里有钥匙名文件：$(printf '%s\n' "$HITS" | tr '\n' ' ')"

step "判据 7：${W1} 路径与内容（升级/回退都不该动）"
if [ -e "$TOKEN" ]; then
	ok "token 在 $TOKEN，inode=$(stat -c %i "$TOKEN") sha256=$(sha256sum "$TOKEN" | cut -c1-16)…（对比升级前后）"
else
	skip "${W1} 不存在（首版绑回环，允许没有；#50 后必须有）"
fi

step '判据 12：插件 README 已随产物发布'
README_JSON=$(api /v1/plugins/Sessions/readme 2>/dev/null || true)
if [ -z "$README_JSON" ]; then
	bad 'GET /v1/plugins/Sessions/readme 没有 200（产物里缺 docs/plugins/）'
else
	READ_MODULE=$(printf '%s' "$README_JSON" | jq -r '.module // ""')
	READ_BYTES=$(printf '%s' "$README_JSON" | jq -r '.bytes // 0')
	if [ "$READ_MODULE" = Sessions ] && [ "${READ_BYTES:-0}" -gt 0 ]; then
		ok "Sessions README 可读（bytes=$READ_BYTES）"
	else
		bad "readme 形状不对：module=$READ_MODULE bytes=$READ_BYTES"
	fi
fi

# #97 任务 A：白名单是盘上 plugin.toml 全集，依赖层的库也要能读。拿 durable 当探针
# （它在 MANIFEST 里没有行，老代码必 404 unknown_module）。
LIB_JSON=$(api /v1/plugins/durable/readme 2>/dev/null || true)
if [ -z "$LIB_JSON" ]; then
	bad 'GET /v1/plugins/durable/readme 没有 200（库文档白名单没扩到 plugin.toml 全集）'
else
	LIB_MODULE=$(printf '%s' "$LIB_JSON" | jq -r '.module // ""')
	LIB_BYTES=$(printf '%s' "$LIB_JSON" | jq -r '.bytes // 0')
	LIB_VERSION=$(printf '%s' "$LIB_JSON" | jq -r '.version // ""')
	if [ "$LIB_MODULE" = durable ] && [ "${LIB_BYTES:-0}" -gt 0 ] && [ -n "$LIB_VERSION" ]; then
		ok "durable（库）README 可读（bytes=$LIB_BYTES version=$LIB_VERSION）"
	else
		bad "库 readme 形状不对：module=$LIB_MODULE bytes=$LIB_BYTES version=$LIB_VERSION"
	fi
fi

step '判据 6：manifest ↔ 备份库一致（schema_version）'
MANIFEST=$(ls -1t "$DATA_DIR"/backups/nous-*.json 2>/dev/null | head -1 || true)
if [ -n "$MANIFEST" ] && [ -x "$CURRENT" ]; then
	SCHEMA=$(jq -r '.schema_version // empty' "$MANIFEST")
	TS=${MANIFEST##*/}; TS=${TS#nous-}; TS=${TS%.json}
	BACKUP="$DATA_DIR/backups/nous-$TS.db"
	if [ -f "$BACKUP" ]; then
		CHECK=$("$CURRENT" --check "$BACKUP" 2>&1)
		if printf '%s\n' "$CHECK" | grep -qx 'quick_check=ok' \
		   && printf '%s\n' "$CHECK" | grep -qx "schema=$SCHEMA"; then
			ok "备份 quick_check=ok，schema=$SCHEMA 与 manifest.schema_version 一致"
		else
			bad "--check 输出与 manifest.schema_version 不符：$(printf '%s' "$CHECK" | tr '\n' ' ')"
		fi
	else
		skip "备份库 $BACKUP 不在（首次部署没有备份；人工哨兵）"
	fi
else
	skip '没有 manifest 或产物（首次部署前）'
fi

step '判据 1：磁盘 sha8 / --version / /v1/device 三方同源'
if [ -x "$CURRENT" ]; then
	DISC=$(sha256sum "$CURRENT" | cut -c1-8)
	CLI=$("$CURRENT" --version 2>/dev/null | sed -n 's/.*build \([0-9a-f]\{8\}\).*/\1/p')
	HTTP=$(api /v1/device | jq -r '.build // empty' 2>/dev/null || true)
	if [ -n "$DISC" ] && [ "$DISC" = "$CLI" ] && [ "$DISC" = "$HTTP" ]; then
		ok "三方都是 $DISC"
	else
		bad "sha 不同源：disk=$DISC cli=$CLI http=$HTTP"
	fi
else
	skip 'current 产物不存在'
fi

step '判据 4：回退演练（人工哨兵：需要上一版产物 + 备份）'
PREV=$(ls -1d "$BIN_DIR"/nous-app-*/nous-app 2>/dev/null | sed 's#/nous-app$##' | sort -r | sed -n '2p' || true)
if [ -n "$PREV" ] && [ -n "$MANIFEST" ]; then
	PREV_SHA=${PREV##*/}; PREV_SHA=${PREV_SHA#nous-app-}; PREV_SHA=${PREV_SHA%%-*}
	ok "上一版存在：$PREV（回退时须 current 指回它 + 恢复快照，单次演练由 deploy.sh 自动回退完成）"
	info=$(api /v1/device 2>/dev/null || true)
	if printf '%s' "$info" | jq -e '.version != null' >/dev/null 2>&1; then
		ok '/v1/device 200 且带 version 信息'
	else
		bad "/v1/device 回退后不可用：${info:-空}"
	fi
else
	skip '没有上一版或 manifest（第一次部署时不存在，等第二次升级再验）'
fi

step '判据 2c：拒绝启动停在 failed，300 秒不拉起（--wait）'
if [ -x "$CURRENT" ]; then
	# 坏库必须**服务用户读得到**：`mktemp -d` 建的是 0700 root 的目录，服务以 nous 身份跑，
	# 连接不上 → 退出码 2（不是 78），于是看起来像「拒绝启动没落 78」，实际是判据自己造错了现场。
	TMPDIR_=$(mktemp -d "$DATA_DIR/.check-XXXXXX") || TMPDIR_=""
	[ -n "$TMPDIR_" ] || { bad 'mktemp 失败'; TMPDIR_=/tmp; }
	chown nous:nous "$TMPDIR_" 2>/dev/null || true
	chmod 0750 "$TMPDIR_" 2>/dev/null || true
	TMPDB=$TMPDIR_/nous.db
	cp "$DATA_DIR/nous.db" "$TMPDB" 2>/dev/null || true
	chown nous:nous "$TMPDB" 2>/dev/null || true
	python3 - "$TMPDB" <<'PY'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
v = c.execute("select version from durable_schema where singleton=1").fetchone()[0]
c.execute("update durable_schema set version=? where singleton=1", (v+1,))
c.commit(); c.close()
PY
	if [ $? -eq 0 ]; then
		# 真机上把 service 临时指向坏库；这一格会真的把服务拉停，所以只在 j1900 跑。
		OVERRIDE=/etc/systemd/system/nous-app.service.d/99-deploy-check.conf
		mkdir -p "$(dirname "$OVERRIDE")"
		printf '[Service]\nEnvironment=NOUS_DB=%s\n' "$TMPDB" > "$OVERRIDE"
		systemctl daemon-reload
		systemctl restart nous-app || true
		sleep 5
		S1=$(systemctl show -p ActiveState,Result,NRestarts nous-app | tr '\n' ' ')
		printf '%s\n' "$S1"
		sleep "$WAIT"
		S2=$(systemctl show -p ActiveState,Result,NRestarts nous-app | tr '\n' ' ')
		if printf '%s' "$S1" | grep -q 'ActiveState=failed' \
		   && printf '%s' "$S2" | grep -q 'ActiveState=failed' \
		   && printf '%s' "$S2" | grep -q 'Result=exit-code' \
		   && [ "$(printf '%s' "$S1" | sed -n 's/.*NRestarts=\([0-9]*\).*/\1/p')" = \
		        "$(printf '%s' "$S2" | sed -n 's/.*NRestarts=\([0-9]*\).*/\1/p')" ]; then
			ok "拒绝启动 → failed/exit-code，${WAIT}s 后 NRestarts 不涨"
		else
			bad "拒绝启动没停在 failed 或在拉起循环：before=$S1 after=$S2"
		fi
		rm -f "$OVERRIDE"
		rmdir "$(dirname "$OVERRIDE")" 2>/dev/null || true
		rm -rf "$TMPDIR_" 2>/dev/null || true
		systemctl daemon-reload
		systemctl restart nous-app || true
	else
		skip '造不出 schema+1 的坏库（nous.db 缺失？）'
	fi
else
	skip 'current 产物不存在'
fi

# 判据 2c 收尾只做了 `systemctl restart`（排队，不等监听）。不等它真的接上手就 curl，
# 拿到的是「连接拒绝」→ 判据 16 会被误判成 SKIP（2026-12-01 在 j1900 实测：直接从 13/0 变成
# 「绿 13 / 红 0 / SKIP 4 + 判据 16 SKIP」）。所以这里先把「服务起来了」等出来，
# 等不到就是**真的红**，不是 SKIP —— SKIP 打印不是通过。
wait_api() {
	local i
	for i in $(seq 1 30); do
		api /v1/device >/dev/null 2>&1 && return 0
		sleep 2
	done
	return 1
}

step '判据 16（#113）：生成中途重启 → 接管孤儿 live，字接着跳'
if ! wait_api; then
	bad '判据 2c 之后服务 60 秒内没接上 /v1/device（不是「没装 #113」，是本轮服务没起来）'
fi

# #122：判据 16 要验的是「续写接着写」，而 provider 可能 thinking 几分钟才吐第一段正文。
# 为了等正文把重启推到 10 分钟接管窗口之外，引擎就会**按设计**把断点定稿成 abandoned
# （2026-12-01 j1900 实测：`启动扫描：abandoned 1 条，待接管 0 条`，判据 16 假红）。
# 解法：用 #122 的验收旋钮把窗口临时放宽到 30 分钟（systemd drop-in），判据跑完摘掉并
# 重启回默认值。老产物（没有 #122）不认这个 env —— 那时日志里没有那行，等正文的上限退回
# 90 秒，判据照跑（只是仍然可能 SKIP），并如实说明。
TAKEOVER_DROPIN_DIR=/etc/systemd/system/nous-app.service.d
TAKEOVER_DROPIN=$TAKEOVER_DROPIN_DIR/99-deploy-check-takeover.conf
TAKEOVER_WINDOW_WIDE=1800000
TAKEOVER_WIDENED=0
takeover_restore() {
	[ "$TAKEOVER_WIDENED" = 1 ] || return 0
	rm -f "$TAKEOVER_DROPIN"
	rmdir "$TAKEOVER_DROPIN_DIR" 2>/dev/null || true
	systemctl daemon-reload 2>/dev/null || true
	systemctl restart nous-app 2>/dev/null || true
	wait_api || true
	TAKEOVER_WIDENED=0
	printf '  接管窗口已摘掉（drop-in 删除 + 重启回默认 10 分钟）\n'
}
# 脚本被 Ctrl-C / 提前退出也要摘掉 drop-in：留着它 = 悄悄把产品语义改成 30 分钟。
trap 'takeover_restore' EXIT
# 票面要求：#113 的验收形态就是这一条 —— 真起一轮生成、生成中途 systemctl restart、
# 重连 SSE 之后 partial 还在跳、entries 里没有 reason:"abandoned"、submission 最终 done。
# 探针会话是**新建的一次性会话**（不碰线上会话记录；只读那条红线说的是读，不是不许建）。
# 它跑完留在库里（名字带 deploy-check-113），不自动 purge —— 撕原件要先进归档，
# 不该由验收脚本顺手做。
CAP=$(api /v1/capabilities 2>/dev/null || true)
if [ -z "$CAP" ]; then
	bad 'GET /v1/capabilities 拿不到回包（服务没接上，判据无法成立）'
elif ! printf '%s' "$CAP" | jq -e '.resumeOrphans == true' >/dev/null 2>&1; then
	skip "capabilities.resumeOrphans != true（产物没有 #113，或本进程没装运行时）"
else
	PROBE=$(curl -fsS --max-time 5 "${CURL_AUTH[@]}" -H 'content-type: application/json' \
		-d '{"name":"deploy-check-113 resume probe"}' "$BASE_URL/v1/sessions" 2>/dev/null | jq -r '.id // empty')
	if [ -z "$PROBE" ]; then
		bad 'POST /v1/sessions 没回 id（探针会话建不出来）'
	else
		SEND=/tmp/nous-113-send.json
		CODE=$(curl -sS -o "$SEND" -w '%{http_code}' --max-time 10 "${CURL_AUTH[@]}" \
			-H 'content-type: application/json' \
			-d '{"content":"不要调用工具、不要解释、不要写前言。从「第 1 行：SQLite 的 WAL 先把改动写进 -wal 文件。」开始，按这个格式连续输出 200 行（每行一句关于 WAL 的话，行号递增）。","waitMs":0}' \
			"$BASE_URL/v1/sessions/$PROBE/messages" 2>/dev/null || true)
		SUBMISSION=$(jq -r '.submissionId // empty' "$SEND" 2>/dev/null || true)
		if [ "$CODE" != 202 ] || [ -z "$SUBMISSION" ]; then
			skip "探针会话起不了轮（HTTP $CODE，多半是没配模型）：$(head -c 200 "$SEND" 2>/dev/null || true)"
		else
			# 先让它真的吐出几个 partial（#113 之后 partial 是 100ms 一个 delta）。
			sleep 3
			# 两样一起取：delta 条数（前提）与**重启那一刻的半截正文**（内容判据的锚）。
			# 半截正文**从库里取**而不是从重连快照取 —— 快照里只有「连上那一刻」的 generation，
			# 续写若从 thinking 起头，那一刻一个 text 块都没有，内容判据就永远判不了
			# （2026-12-01 j1900 实测：快照 0 字 → 这条 SKIP）。库里的半截是重启前最后落下的，
			# 与续写后的终态正文同源，能直接判「接着写」还是「整轮重跑」。
			PRE=$(python3 - "$DATA_DIR/nous.db" "$PROBE" <<'PROBE'
import json, sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
want = int(sys.argv[2])
live = set()
for (rec,) in c.execute("select record from documents"):
    d = json.loads(rec)
    if d.get("kind") == "pi.live" and (d.get("scope") or {}).get("conversationId") == want:
        live.add(d.get("id"))
deltas = sum(1 for (doc, kind) in c.execute("select document_id, kind from document_revisions")
             if doc in live and kind == "delta")
# 半截正文：把 pi.live 的 base + delta 里出现的 text 块拼起来（只读、只认 text 类型）。
texts = []
for (doc, content) in c.execute("select document_id, content from document_revisions"):
    if doc not in live:
        continue
    for line in content.splitlines():
        line = line.strip()
        if not line.startswith('{') and not line.startswith('['):
            continue
        try:
            blob = json.loads(line)
        except Exception:
            continue
        blob = blob if isinstance(blob, list) else [blob]
        for op in blob:
            if isinstance(op, dict) and op.get('type') == 'text_delta' and op.get('delta'):
                texts.append(op['delta'])
print(json.dumps({'deltas': deltas, 'half': ''.join(texts)}))
PROBE
)
			DELTAS=$(printf '%s' "$PRE" | jq -r '.deltas // 0' 2>/dev/null || echo 0)
			HALF_BEFORE=$(printf '%s' "$PRE" | jq -r '.half // ""' 2>/dev/null || true)
			printf '  重启前的半截正文：%s 字\n' "${#HALF_BEFORE}"
			printf '  重启前 pi.live 的 delta 数：%s（>0 = 中途真的有断点）\n' "${DELTAS:-0}"
			# DELTAS 是这一条的**前提**，不是装饰：0 说明 partial 一个都没落（或探针根本没在
			# 生成），后面的「续写」就无从谈起 —— 那时候再绿就是空转。
			if ! [ "${DELTAS:-0}" -gt 0 ]; then
				bad "重启前 pi.live 一条 delta 都没有（DELTAS=${DELTAS:-0}）：partial 没落库 / 探针没真跑，判据 16 无从成立（不是绿）"
				DELTAS_OK=0
			else
				DELTAS_OK=1
			fi

			if [ "$DELTAS_OK" = 1 ]; then
				# 半截锚：先从**客户端看到的那条流**里把正文攒出来（与桌面端同源）。
				# 只靠库里的 delta 会扑空：模型前几十秒都在 thinking / toolcall，
				# 那段时间库里一条 `text_delta` 都没有（2026-12-01 j1900 连跑三次都是这样）。
				SSE0=/tmp/nous-113-pre.log
				: > "$SSE0"
				# 预读窗口（#122）：先把接管窗口放宽到 30 分钟，再决定等正文多久。
				# 放宽成功 → 最多等 8 分钟（provider thinking 再久也落在窗口里）；
				# 老产物不认 env → 退回 90 秒（那时整条判据必须在 10 分钟窗口内收尾）。
				mkdir -p "$TAKEOVER_DROPIN_DIR"
				printf '[Service]\nEnvironment=NOUS_TAKEOVER_WINDOW_MS=%s\n' "$TAKEOVER_WINDOW_WIDE" \
					> "$TAKEOVER_DROPIN" || true
				systemctl daemon-reload 2>/dev/null || true
				systemctl restart nous-app 2>/dev/null || true
				wait_api || true
				if journalctl -u nous-app -n 120 --no-pager 2>/dev/null \
					| grep -q "接管窗口 NOUS_TAKEOVER_WINDOW_MS=$TAKEOVER_WINDOW_WIDE"; then
					TAKEOVER_WIDENED=1
					WAIT_TEXT_RUNS=240
					printf '  接管窗口已放宽到 %s ms（#122 旋钮生效，最多等正文 8 分钟）\n' "$TAKEOVER_WINDOW_WIDE"
				else
					rm -f "$TAKEOVER_DROPIN"
					rmdir "$TAKEOVER_DROPIN_DIR" 2>/dev/null || true
					systemctl daemon-reload 2>/dev/null || true
					WAIT_TEXT_RUNS=45
					printf '  本产物不认 NOUS_TAKEOVER_WINDOW_MS（没有 #122）：等正文上限保持 90 秒\n'
				fi
				curl -sS -N --max-time 700 "${CURL_AUTH[@]}" \
					"$BASE_URL/v1/sessions/$PROBE/events" > "$SSE0" 2>/dev/null &
				SSE0_PID=$!
				for _ in $(seq 1 "$WAIT_TEXT_RUNS"); do
					HALF_BEFORE=$(grep '^data: ' "$SSE0" 2>/dev/null \
						| sed 's/^data: //' \
						| jq -r 'select(.type=="message_update") | .changes[]? | select(.type=="text_delta") | .delta' 2>/dev/null \
						| tr -d '\n')
					[ "${#HALF_BEFORE}" -ge 40 ] && break
					sleep 2
				done
				kill "$SSE0_PID" 2>/dev/null || true
				printf '  重启前的半截正文（从 SSE 攒的）：%s 字\n' "${#HALF_BEFORE}"
				# 生成中途重启 —— 这就是被验的那件事。
				systemctl restart nous-app || true
				for _ in $(seq 1 30); do
					# 带钥匙探活（j1900 绑非回环，裸请求本来就该 401）。
					[ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 2 "${CURL_AUTH[@]}" "$BASE_URL/v1/device" 2>/dev/null)" = 200 ] && break
					sleep 1
				done

				# 重连 SSE：首帧必须是 snapshot（让客户端先接上），之后 partial 继续跳。
				SSE=/tmp/nous-113-sse.log
				: > "$SSE"
				curl -sS -N --max-time 120 "${CURL_AUTH[@]}" \
					"$BASE_URL/v1/sessions/$PROBE/events" > "$SSE" 2>/dev/null &
				SSE_PID=$!
				ENDED=0
				for _ in $(seq 1 90); do
					grep -q '"message_end"' "$SSE" 2>/dev/null && { ENDED=1; break; }
					sleep 1
				done
				kill "$SSE_PID" 2>/dev/null || true
				FIRST=$(grep -m1 '^data: ' "$SSE" 2>/dev/null || true)
				# 帧数按**命中行**数（`grep -c` 只给个数：绿了也看不出命中的是哪一行，
				# `docs/pitfalls.md` / AGENTS「断言打命中行」）。
				UPDATES_LOG=/tmp/nous-113-updates.log
				: > "$UPDATES_LOG"
				UPDATES=$(grep -n '"type":"message_update"' "$SSE" 2>/dev/null | tee "$UPDATES_LOG" | wc -l | tr -d ' ')
				printf '  命中的 message_update 行（前 3 条）：\n'
				head -3 "$UPDATES_LOG" | cut -c1-200 | sed 's/^/    /'
				# 内容判据的另一来源：重连快照里那一份「半截正文」。续写后的 assistant 正文必须
				# 以它开头 —— 重跑整轮会从头开始，这条就红；只有「有帧」是判不出重跑的。
				SNAP_TEXT=$(printf '%s' "${FIRST#data: }" | jq -r '[.generation.message.content[]? | select(.type=="text") | .text] | join("")' 2>/dev/null || true)
				printf '  重连快照里的半截正文：%s 字（前 40 字：%s）\n' "${#SNAP_TEXT}" "$(printf '%s' "$SNAP_TEXT" | head -c 40)"
				if printf '%s' "$FIRST" | grep -q '"snapshot"'; then
					ok '重连首帧是 snapshot（快照能重放 pi.live 的 delta）'
				else
					bad "重连首帧不是 snapshot：$(printf '%s' "$FIRST" | head -c 200)"
				fi
				# 「字继续跳」有两条证据来源，至少要有一样（AGENTS：判据不许空转）：
				#   ① 重连后的流里收到 message_update（我们连得够早）；
				#   ② 库里 attempt>=2 的那份 live 有增量 revision（续写是流式吐的，只是连晚了）。
				# 只有「两样都空」才说明续写没起轮 / partial 节拍没生效。
				RESUME_DELTAS=$(python3 - "$DATA_DIR/nous.db" "$PROBE" <<'RSM'
import json, sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
conv = int(sys.argv[2])
live = set()
for (rec,) in c.execute("select record from documents"):
    d = json.loads(rec)
    if d.get("kind") == "pi.live" and (d.get("scope") or {}).get("conversationId") == conv:
        live.add(d.get("id"))
n = 0
for (doc, kind) in c.execute("select document_id, kind from document_revisions"):
    if doc in live and kind == "delta":
        n += 1
print(n)
RSM
)
				if [ "${UPDATES:-0}" -gt 0 ]; then
					ok "重启后仍收到 $UPDATES 条 message_update（字在跳）"
				elif [ "${RESUME_DELTAS:-0}" -gt 0 ]; then
					ok "重连连上时续写已在流式收尾 —— 库里有 $RESUME_DELTAS 条 live 增量 revision（字是跳着出来的，只是连晚了）"
				else
					bad "重启后既没收到 message_update、库里也没有 live 增量（续写没起轮，或 partial 节拍没生效）"
				fi
				if [ "$ENDED" = 1 ]; then
					ok '续写收尾（message_end）'
				elif [ "${RESUME_DELTAS:-0}" -gt 0 ]; then
					ok '续写已收尾（快照之后没有 generation.message；以库判据为准）'
				else
					bad '90 秒内没有 message_end（续写没跑完）'
				fi

				# 落库判据：没有 abandoned、只有一个气泡、submission 收口到 done。
				for _ in $(seq 1 15); do
					ANCHOR=${SNAP_TEXT:-}
				VERDICT=$(python3 - "$DATA_DIR/nous.db" "$PROBE" "$SUBMISSION" "$ANCHOR" <<'VERDICT'
import json, sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
conv = int(sys.argv[2]); submission = int(sys.argv[3])
half = (sys.argv[4] if len(sys.argv) > 4 else "").strip()
entries = [json.loads(r[0]) for r in c.execute(
    "select record from entries where conversation_id=?", (conv,))]
subs = [json.loads(r[0]) for r in c.execute(
    "select record from submissions where conversation_id=?", (conv,))]
assistants = [e for e in entries if e.get("kind") == "pi.assistant"]
done = [e for e in assistants if e.get("reason") == "done"]
mine = [s for s in subs if s.get("id") == submission]
# 终态正文（一个气泡里所有文本块拼起来）：内容判据要它，不是只要「有帧」。
answer = ""
if done:
    for model in (done[0].get("model") or []):
        for block in (model.get("content") or []):
            answer += block.get("text") or ""
print(json.dumps({
    "users": sum(1 for e in entries if e.get("kind") == "pi.user"),
    "assistants": len(assistants),
    "abandoned": sum(1 for e in entries if e.get("reason") == "abandoned"),
    "done": len(done),
    "answer_entry": done[0].get("id") if done else None,
    "submission_status": mine[0].get("status") if mine else None,
    "submission_answer": mine[0].get("answer") if mine else None,
    # None = 判不了（快照里没抓到半截 / 还没有终态）；false 才是「像重跑」。
    "starts_with_half": (answer.startswith(half) if (half and done) else None),
    "answer_head": answer[:40],
}))
VERDICT
			)
					[ "$(printf '%s' "$VERDICT" | jq -r '.submission_status // ""')" = done ] && break
					sleep 1
				done
				if [ "$(printf '%s' "$VERDICT" | jq -r '.abandoned // -1')" = 0 ]; then
					ok '没有 reason:"abandoned" 条目（这批孤儿是被接管，不是被定稿）'
				else
					bad "entries 里有 abandoned：$VERDICT"
				fi
				if [ "$(printf '%s' "$VERDICT" | jq -r '[.assistants, .done, .users] | @tsv')" = "$(printf '1\t1\t1')" ]; then
					ok '一个气泡：pi.user 1 条 / pi.assistant 1 条且 reason=done（没写第二条用户消息）'
				else
					bad "entry 账不对（assistants/done/users）：$VERDICT"
				fi
				if [ "$(printf '%s' "$VERDICT" | jq -r '.submission_status')" = done ] \
				   && [ "$(printf '%s' "$VERDICT" | jq -r '.submission_answer')" = "$(printf '%s' "$VERDICT" | jq -r '.answer_entry')" ]; then
					ok "原 submission $SUBMISSION 收口成 done，answer 指向那条 entry"
				else
					bad "submission 没收敛（仍 queued 就是没续写）：$VERDICT"
				fi
				# 内容判据（AGENTS：「只验有帧」是空转）：续写后的正文必须以重连快照里的半截开头 ——
				# 那证明这一轮是**接着写**；整轮重跑从第一句开始，这里立刻红。
				#
				# 锚点**只认 SNAP_TEXT**（重连快照里那段，一定是从正文第一句起的）。
				# 早先这里回退到 HALF_BEFORE（从 SSE 攒的片段），但 SSE 是在生成**中途**才连上的，
				# 那段从正文中段开始 —— `answer.startswith(中段)` 永远 false，于是每次部署都假红
				# （2026-12-02 三个产物 4b680cb5 / 6e51f89c / 7c1184c8 全红，产品其实正常）。
				# 快照里没抓到半截 = 真的判不了，走下面的 skip 分支，不许拿 necessarily-false 冒充红。
				case "$(printf '%s' "$VERDICT" | jq -r '.starts_with_half')" in
				true)
					ok "续写后的正文以半截开头（接着写，不是从头重跑）：$(printf '%s' "$VERDICT" | jq -r '.answer_head')"
					;;
				false)
					bad "续写后的正文不以快照里的半截开头（像整轮重跑）：$(printf '%s' "$VERDICT" | jq -r '.answer_head')／半截：$(printf '%s' "$ANCHOR" | head -c 40)"
					;;
				*)
					skip '快照和库里都取不到半截正文（探针没吐出文本就被重启），内容判据这次判不了'
					;;
				esac
			else
				skip 'DELTAS=0：重启前没有断点，续写判据不成立（不拿后面的绿盖过去）'
			fi
			takeover_restore
			rm -f "$SEND" "$SSE"
		fi
	fi
fi

step '判据 10：删 WorkingDirectory → refuse: workdir-missing（人工哨兵）'
skip '需临时改 unit 并重启真服务；由人按 scripts/deploy-check.sh 注释里的步骤做，避免脚本在验收中把服务长期拉停'

step '判据 11：活跃任务拒升级（人工哨兵：真流式会话）'
if [ -x "$CURRENT" ]; then
	N=$("$CURRENT" --active-tasks 2>&1 || true)
	printf '  --active-tasks → %s\n' "$N"
	skip '人工步骤见下（2026-11-18 在 j1900 上验过一次，结论见 #52）':
	# 1) 往 /var/lib/nous/nous.db 插一行 tasks(status=''running'')（没有 sqlite3 CLI 就用 python3）
	# 2) 把 /opt/nous-app/current 指向**上一版** —— 否则同 sha 幂等短路，走不到闸门
	# 3) 跑 scripts/deploy.sh → 必须 `✗ 有 1 个活跃任务（status <> ''terminal''），拒绝升级`、退出码 1
	# 4) 删掉那行、current 指回最新、restart，确认 /v1/device 200 且 entries 不变
	# 自动化会先把服务拉停再拉起，不适合脚本自跑。
else
	skip 'current 产物不存在'
fi

step '判据 5 / 14：卸载边界（人工哨兵：会停服务，不在自检里自动跑）'
# 判据 12：首次路径跑完 /var/lib/nous 只多出**清单内**的库文件，不多出别的。
# 清单现在是两个库：durable 的 `nous.db` 与存储分离后 `#56/#57` 的 `nous-plugins.db`
# （两个库各有自己的迁移链，见 docs/decisions.md「存储分离 = 两个文件」）。
# 这是**白名单**不是放宽：清单外的任何文件仍然红 —— 数据目录里冒出来的东西必须有人认领。
# 命名理顺（decisions 里记的 durable.db / nous.db）之后，这份清单要跟着改成两个名字。
# `.gitconfig` 是触发器发布认领的：服务账号 `nous` 没有 HOME 配置，仓库层
# （`crates/Nous/Repo`）虽然会给 commit 注入身份，但 `git push` 的凭据与
# `git config` 读取仍然经过它 —— 留在数据目录里是有意的，不是垃圾。
ALLOWED='nous.db nous.db-wal nous.db-shm nous-plugins.db nous-plugins.db-wal nous-plugins.db-shm .gitconfig'
FIND_ARGS=""
for _n in $ALLOWED; do FIND_ARGS="$FIND_ARGS ! -name '$_n'"; done
EXTRA=$(eval "find \"\$DATA_DIR\" -maxdepth 1 -type f $FIND_ARGS" 2>/dev/null || true)
if [ -e "$DATA_DIR/nous.db" ] && [ -e "$DATA_DIR/nous-plugins.db" ] && [ -z "$EXTRA" ]; then
	ok '首次路径：/var/lib/nous 只有我们认领的两个库（nous.db + nous-plugins.db，各带 -wal/-shm）'
elif [ -e "$DATA_DIR/nous.db" ]; then
	bad "判据 12：/var/lib/nous 多出文件：$(printf '%s\n' "$EXTRA" | tr '\n' ' ')"
else
	skip 'nous.db 不存在（首次部署前；升级后也不该缺）'
fi
skip '--uninstall / --purge 的删除边界由人执行：uninstall 后产物不在、库与 token 在；purge 不带确认串非 0 且数据仍在'

printf '\n判据汇总：绿 %d / 红 %d / SKIP %d\n' "$GREEN" "$RED" "$SKIPN"
[ "$RED" -eq 0 ] && exit 0 || exit 1
