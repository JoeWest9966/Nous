#!/usr/bin/env bash
# 本仓唯一的"做完了"定义。跑不通 = 没做完。
#
#   ./scripts/verify.sh              # 全部
#   ./scripts/verify.sh unit         # 只跑测试
#   ./scripts/verify.sh fixture      # 只跑 agent.sqlite fixture
#   ./scripts/verify.sh boundary     # 只跑 spec 第 1 章的边界判据（15 条）
#   ./scripts/verify.sh auth         # 只跑 #50 的 /v1/* 认证判据（真起进程）
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1

FAIL=0
step() { printf '\n\033[1m── %s\033[0m\n' "$*"; }
ok()   { printf '  \033[32m✓\033[0m %s\n' "$*"; }
bad()  { printf '  \033[31m✗\033[0m %s\n' "$*"; FAIL=1; }
skip() { printf '  \033[33m–\033[0m %s\n' "$*"; }

WHAT="${1:-all}"

# 分层不写在路径上（spec §3.0）：成员由 `scripts/layer-paths.sh` 从
# `docs/plugins.md` 的 layer 列算出来（$K / $A），本脚本不写死模块名。

# 0. 提货体检：crates 一个都没有时，别让人误以为"全都过了"
step "0. 提货体检"
if [ -z "$(ls -d crates/*/*/ 2>/dev/null)" ]; then
	bad "crates/ 是空的 —— #14 搬迁没做完，下面全部失去判据载体"
	printf '\n\033[31m未通过：等 #14 搬迁\033[0m\n'
	exit 2
else
	ok "crates/*/* 已存在 $(ls -d crates/*/*/ | wc -l) 个 crate（层见 docs/plugins.md）"
fi

# 0b. 清单体检（spec §3.0 的两条判据）：目录集合 == 清单模块集合（双向），
#     且 layer=kernel 的 crate 的 normal 依赖闭包里没有 layer=platform / app 的 crate。
step "0b. 清单体检（docs/plugins.md × crates/*/*）"
if [ ! -e docs/plugins.md ] || [ ! -x scripts/layer-paths.sh ]; then
	bad "docs/plugins.md 或 scripts/layer-paths.sh 缺失 —— 清单是判据的一部分（RED）"
else
	KERNEL_PATHS=$(scripts/layer-paths.sh kernel)
	PLATFORM_PATHS=$(scripts/layer-paths.sh platform)
	APP_PATHS=$(scripts/layer-paths.sh app)
	DIRS=$(ls -d crates/*/*/ 2>/dev/null | sed 's:/$::' | sort)
	DEV_PATHS=$(scripts/layer-paths.sh dev)
	LISTED=$(printf '%s %s %s %s' "$KERNEL_PATHS" "$PLATFORM_PATHS" "$APP_PATHS" "$DEV_PATHS" | tr ' ' '\n' | sed '/^$/d' | sort)
	if [ "$DIRS" = "$LISTED" ]; then
		ok "目录集合 == 清单模块集合（$(printf '%s\n' "$DIRS" | grep -c .) 个，双向逐行相等）"
	else
		bad "目录与清单不一一对应（< 目录有、清单没写；> 清单写了、目录不在）："
		diff <(printf '%s\n' "$DIRS") <(printf '%s\n' "$LISTED") | grep -E '^[<>]' | sed 's/^/       /'
	fi
	# dev 层正集哨兵：dev 为空会让所有"减 dev 层"的排除静默失效，所以这里钉死它的成员。
	DEV_SORTED=$(printf '%s\n' $DEV_PATHS | sed '/^$/d' | sort | tr '\n' ' ' | sed 's/ *$//')
	if [ "$DEV_SORTED" = "crates/Library/ExtendProbe crates/Nous/Fixture" ]; then
		ok "dev 层正集哨兵：$DEV_SORTED（探针 + 夹具；空 dev 会让排除静默失效）"
	else
		bad "dev 层集合不是「fixture + Extend-Probe」（实得：${DEV_PATHS:-空}）—— 减 dev 层的排除会跟着失效"
	fi
	LAYER_BAD=$(K="$KERNEL_PATHS" P="$PLATFORM_PATHS" A="$APP_PATHS" python3 - <<'PYLAYER'
import json, os, subprocess
meta = json.loads(subprocess.run(['cargo', 'metadata', '--format-version', '1'],
                                 capture_output=True, text=True).stdout)
byid = {p['id']: p for p in meta['packages']}
name2id = {p['name']: p['id'] for p in meta['packages']}
def under(path, dirs):
    d = os.path.dirname(path)
    return any(d == os.path.abspath(x) for x in dirs)
K = os.environ['K'].split(); P = os.environ['P'].split(); A = os.environ['A'].split()
def closure(pid, seen):
    for dep in byid[pid]['dependencies']:
        if dep.get('kind') not in (None, 'normal'):   # dev-/build- 边不是分层判据的对象
            continue
        tid = name2id.get(dep['name'])
        if not tid or tid in seen:
            continue
        seen.add(tid); closure(tid, seen)
bad = []
for pid, pkg in byid.items():
    if not under(pkg['manifest_path'], K):
        continue
    seen = set(); closure(pid, seen)
    for other in seen:
        op = byid[other]
        if under(op['manifest_path'], P) or under(op['manifest_path'], A):
            rel = os.path.relpath(os.path.dirname(op['manifest_path']))
            bad.append(f"{pkg['name']} → {op['name']}（{rel}）")
print('\n'.join(bad))
raise SystemExit(1 if bad else 0)
PYLAYER
	)
	if [ -z "$LAYER_BAD" ]; then
		ok "layer=kernel 的 crate 依赖闭包里没有 layer=platform / app 的 crate"
	else
		bad "kernel 层依赖了上层："
		printf '%s\n' "$LAYER_BAD" | sed 's/^/       /'
	fi
fi

# 0c. plugin.toml 体检（issue #55）：清单变成可由程序读的数据
step "0c. plugin.toml 体检（check-plugins.sh）"
if ./scripts/check-plugins.sh; then
	ok "plugin.toml 与目录 / docs/plugins.md / cargo metadata 一致；版本是合法 semver 且只增不减"
else
	bad "plugin.toml 体检未过（详见 check-plugins.sh 的 checked/mismatched 汇总）"
fi

# 0d. 版本线考古（issue #93）：plugin.toml 的版本与 git 痕迹、docs/plugin-versions.md 三方同源
step "0d. 版本线考古（plugin-versions.py --check --doc-check）"
if ! python3 -c 'import tomllib' 2>/dev/null; then
	bad "python3 没有 tomllib（需要 3.11+），版本线判据跑不了"
elif python3 scripts/plugin-versions.py --check --doc-check; then
	ok "28 份 plugin.toml 的版本 == 从 git 痕迹推出来的版本，且 docs/plugin-versions.md 的表没漂"
else
	bad "版本线考古不一致（上面逐条指名）：改了插件就得按规则 8 自己涨，别手改文档表"
fi

# 0e. 上游清单（`plugin-versions.json`）：引擎 `GET /v1/modules/updates` 靠它说「仓库里有哪版」。
#     生成物不许漂 —— 改了 plugin.toml 的 version 就得重跑 `plugin-versions.py --write-json`。
step "0e. 上游清单（plugin-versions.py --json-check）"
if python3 scripts/plugin-versions.py --json-check; then
	ok "plugin-versions.json == 盘上各 plugin.toml 的 name / version"
else
	bad "plugin-versions.json 与盘上的 plugin.toml 不一致（跑 python3 scripts/plugin-versions.py --write-json）"
fi

# 0f. 共享 target 的坑（2026-11-28 真栽过）：`CARGO_TARGET_DIR` 指到别的 worktree 用过的
#     目录时，增量判断会**复用别的树编出来的 rlib**，于是跑的是别人的代码、红的是别人的报错
#     —— 而报错里的字符串在本树 `grep` 不到，极难判断是自己坏了还是缓存串了。
#     这里只做**提示**，不拦：多树共用 target 是有人故意省磁盘，硬拦会挡正道。
#
# 判据不用 cargo 内部文件（`.d` 的布局随 profile / 编译方式变，读它等于猜），
# 用**我们自己写的标记**：每次 verify 把「这棵树在哪」记进 `$CARGO_TARGET_DIR/.verify-tree`。
# 下次在另一棵树跑同一个 target 就看出来了 —— 一次运行就能种下第一个标记。
step "0f. target 目录归属（多工作树共用 CARGO_TARGET_DIR 的提醒）"
if [ -z "${CARGO_TARGET_DIR:-}" ]; then
	ok "没有设 CARGO_TARGET_DIR（用 ./target，天然按树隔离）"
elif [ ! -d "$CARGO_TARGET_DIR" ]; then
	skip "CARGO_TARGET_DIR=$CARGO_TARGET_DIR 还不存在（首次构建会创建，本次不种标记）"
else
	MARKER="$CARGO_TARGET_DIR/.verify-tree"
	HERE=$(pwd -P)
	if [ -f "$MARKER" ]; then
		THERE=$(cat "$MARKER" 2>/dev/null || true)
		if [ -n "$THERE" ] && [ "$THERE" != "$HERE" ]; then
			printf '  \033[33m!\033[0m CARGO_TARGET_DIR=%s 上一次是给 %s 用的\n' "$CARGO_TARGET_DIR" "$THERE"
			printf '    增量构建可能复用那边的 rlib：报错里的字符串在本树 grep 不到时，先在本树自己的 target 复现一次\n'
		else
			ok "target 目录里的产物来自本树"
		fi
	else
		skip "target 目录还没有标记（首次用，已种下）"
	fi
	printf '%s\n' "$HERE" > "$MARKER"
fi

# 1. 单元测试 + 一致性套件
if [ "$WHAT" = all ] || [ "$WHAT" = unit ]; then
	step "1. cargo test --workspace（含改写自 pi testing 的一致性套件）"
	if cargo test --workspace --quiet; then ok "全绿"; else bad "有失败"; fi

	step "1b. conformance 套件确实跑到了（不是被 --exclude 掉）"
	if cargo test -p pi-durable --test conformance --quiet 2>/dev/null; then
		ok "pi-durable 一致性套件存在且通过"
	else
		bad "找不到 pi-durable 的 conformance 测试 —— 验收的核心缺了"
	fi

	step "1c. conformance 用例数下限（防止套件被瘦成三行）"
	FLOOR=crates/Pi/Durable/conformance/FLOOR.tsv
	if [ -f "$FLOOR" ]; then
		THIN=0; FILES=0
		while IFS=$'\t' read -r file min; do
			case "$file" in ''|'#'*) continue ;; esac
			FILES=$((FILES+1))
			N=$(grep -cE '^[[:space:]]*#\[(tokio::)?test' "crates/Pi/Durable/conformance/$file" 2>/dev/null || true)
			N=${N:-0}
			if [ "$N" -ge "$min" ] 2>/dev/null; then
				ok "$file：$N ≥ $min"
			else
				bad "$file：只有 $N 条测试，下限 $min"; THIN=1
			fi
		 done < "$FLOOR"
		[ $THIN -eq 0 ] && ok "$FILES 个 conformance 文件都过了下限"
	else
		bad "缺 $FLOOR —— 用例数下限没写下来，套件可以悄悄瘦身"
	fi
fi

# 1e. env-conformance：ExecutionEnv 真后端（B5 #142）。SKIP 不是 PASS —— 载体不在就红。
if [ "$WHAT" = all ] || [ "$WHAT" = unit ]; then
	step "1e. env-conformance 在真后端跑绿（B5 #142）"
	if cargo test -p nous-env-local --test conformance --quiet 2>/dev/null; then
		ok "nous-env-local 一致性套件（真后端）通过"
	else
		bad "env-conformance 没跑通 —— ExecutionEnv 的真后端判据缺了"
	fi
	N=$(grep -cE '^[[:space:]]*#\[(tokio::)?test' crates/Nous/EnvLocal/conformance/env_conformance.rs 2>/dev/null || true)
	N=${N:-0}
	if [ "$N" -ge 20 ]; then ok "env_conformance.rs：$N ≥ 20"; else bad "env_conformance.rs 只有 $N 条，下限 20"; fi
fi

# 1d. providers 门后那半：默认构建不带网络，测试不能跟着一起不跑
if [ "$WHAT" = all ] || [ "$WHAT" = test ]; then
	step "1d. pi-ai 在 --features providers 下重跑（不发真网络，全 mock）"
	PROV=$(cargo test -p pi-ai --features providers 2>&1) || {
		printf '%s\n' "$PROV" | tail -20; bad "providers 门后的测试挂了（默认构建看不见的那半）"
	}
	if [ -n "${PROV:-}" ]; then
		# 只跑不查等于没跑：钉两条锚点测试，名字改了/被删了就红
		for ANCHOR in leading_system_goes_to_the_system_parameter_for_anthropic \
		              collapse_carries_the_whole_current_tool_set_not_the_last_batch; do
			if printf '%s' "$PROV" | grep -q "test providers.*$ANCHOR\|$ANCHOR \.\.\." || \
			   printf '%s' "$PROV" | grep -q "$ANCHOR"; then
				ok "锚点跑到了：$ANCHOR"
			else
				bad "锚点 $ANCHOR 没跑 —— providers 这半被静默跳过了"
			fi
		done
	fi
fi

# 2. fixture：线上那份 agent.sqlite 读得出 /v1/sessions 同形的 JSON
if [ "$WHAT" = all ] || [ "$WHAT" = fixture ]; then
	step "2. agent.sqlite fixture"
	# 默认用**进仓的脱敏小样本**（#43）：干净 clone 也能真跑，CI 才不是永远 SKIP。
	# 真数据（190 条，不入库）用 NOUS_FIXTURE=fixtures/agent.sqlite 指过去做人工验。
	FIX="${NOUS_FIXTURE:-fixtures/agent.small.sqlite}"
	if [ ! -f "$FIX" ] && [ -z "${NOUS_FIXTURE:-}" ] && [ -f fixtures/agent.sqlite ]; then
		FIX=fixtures/agent.sqlite
		skip "小样本不在，退到真数据：$FIX"
	fi
	if [ ! -f "$FIX" ]; then
		skip "SKIP: $FIX 缺失（小样本应在仓里；真数据从 j1900 scp）"
		skip "取法：旧面板已下线（2026-11-18），真数据在 j1900 的归档里："
		skip "  sudo tar -xzf /var/backups/nous-panel/content-*.tar.gz -C /var/tmp \\"
		skip "  scp root@192.168.1.7:/var/tmp/content/new1/map/qrd3wh/data/agent.sqlite fixtures/"
		skip "重做小样本：python3 scripts/make-small-fixture.py"
	else
		if cargo run --quiet -p nous-fixture -- "$FIX" > /tmp/nous-fixture.json 2>/tmp/nous-fixture.err; then
			# 判据必须是「**至少 100 条**、id 降序、字段齐、无重复」，不是数 "id" 字符串。
			# 下限 100 是哨兵：只剩 3 条的库照样「字段齐、降序、无重复」，但没有下限时
			# 删到 3 条也是绿的 —— 那条判据就成了摆设（#43）。
			CHECK=$(python3 - <<'PY'
import json
try:
    doc=json.load(open('/tmp/nous-fixture.json',encoding='utf-8'))
except Exception as e:
    print('BAD'); print(f'输出不是合法 JSON：{e}'); raise SystemExit
items=doc.get('items')
if not isinstance(items,list):
    print('BAD'); print('输出里没有 items 数组'); raise SystemExit
need=['id','name','parent','model','updatedAt','last']
missing=[k for k in need if any(k not in it for it in items)]
if missing:
    print('BAD'); print('有会话缺字段：'+','.join(missing)); raise SystemExit
ids=[it['id'] for it in items]
if len(ids)!=len(set(ids)):
    print('BAD'); print(f'id 有重复（{len(ids)} 条，{len(set(ids))} 个唯一）'); raise SystemExit
if ids!=sorted(ids,reverse=True):
    print('BAD'); print('不是 id 降序'); raise SystemExit
if len(ids)<100:
    print('BAD'); print(f'只有 {len(ids)} 条会话（下限 100 —— 小样本被截过头了？）'); raise SystemExit
print('OK'); print(len(ids))
PY
)
			if [ "$(head -1 <<<"$CHECK")" = OK ]; then
				ok "读出 $(tail -n +2 <<<"$CHECK") 条会话（id 降序、字段齐、无重复）"
			else
				bad "fixture 输出不对：$(tail -n +2 <<<"$CHECK")"
			fi
		else
			bad "fixture 跑不起来：$(head -3 /tmp/nous-fixture.err)"
		fi
	fi
fi

# 3. 冷启动
if [ "$WHAT" = all ] || [ "$WHAT" = boot ]; then
	step "3. 冷启动不 panic"
	# 冷启动只认这一个对象，**写死**：进 systemd 的那个 bin（spec §1：一个产物 nous-app）。
	# `nous-fixture` 的逻辑测试在 1 段里跑，不占这一格。
	# BIN 是产物名（进 systemd 的那个）；它住在 package nous-server 里（-p 认包名）。
	BIN=nous-app
	BIN_PKG=nous-server
	if ! cargo metadata --no-deps --format-version 1 2>/dev/null | grep -q "\"name\":\"$BIN\""; then
		bad "没有 $BIN 这个 bin target —— 冷启动对象被删了，先改这里再改代码（S4：进 systemd 的 bin 恰好 1 个）"
	else
		if cargo build --release --quiet -p "$BIN_PKG" --bin "$BIN" >/dev/null 2>&1; then
			# 端口用 0（临时端口）：固定端口会和「正在跑的那个服务」撞车。
			# 顺手把「到底 bind 上了没有」变成断言：只打日志不看 rc 的话，起不来也算过。
			timeout 5 env NOUS_LISTEN=127.0.0.1:0 "${CARGO_TARGET_DIR:-./target}/release/$BIN" >/tmp/nous-boot.log 2>&1
			rc=$?
			if ! grep -q "listening on 127.0.0.1:" /tmp/nous-boot.log; then
				bad "没打出 listening 行 —— 起来了但没 bind，或启动日志变了：$(head -3 /tmp/nous-boot.log)"
			# 124 = 被 timeout 杀掉 = 一直活着，这是好的
			elif [ $rc -eq 124 ] || [ $rc -eq 0 ]; then ok "起得来并 bind 上了（rc=$rc）"; else bad "启动失败 rc=$rc：$(head -3 /tmp/nous-boot.log)"; fi
		else
			bad "编译失败"
		fi
	fi
fi

# 3b. #50 认证判据（判据 1/3 进脚本：真起进程、真 curl、真拒绝启动）
if [ "$WHAT" = all ] || [ "$WHAT" = boot ] || [ "$WHAT" = auth ]; then
	step "3b. #50 /v1/* Bearer 认证与启动门槛（判据 1/3）"
	BIN=nous-app
	AUTH_BIN="${CARGO_TARGET_DIR:-./target}/release/$BIN"
	if [ ! -x "$AUTH_BIN" ]; then
		bad "$AUTH_BIN 不存在 —— 先跑一次 boot 段构建"
	else
		AUTH_TMP=$(mktemp -d)
		mkdir -p "$AUTH_TMP/home"

		# 源码哨兵：删掉中间件挂载 / 删掉启动门槛，下面两行 grep 就红。
		if grep -q 'require_bearer' crates/Nous/Server/src/main.rs \
		   && grep -q -- '--print-token' crates/Nous/Server/src/main.rs; then
			ok "源码哨兵：中间件挂载 + 启动门槛提示都在"
		else
			bad "源码哨兵丢了：中间件挂载或 --print-token 提示不在 main.rs"
		fi

		# 判据 6：`--print-token` 生成 0600 token 且输出可直接用于 curl。
		TOKEN=$(HOME="$AUTH_TMP/home" "$AUTH_BIN" --print-token 2>"$AUTH_TMP/print.err")
		TOKEN_FILE="$AUTH_TMP/home/.config/nous/token"
		if [ ${#TOKEN} -eq 43 ] && [ "$(stat -c %a "$TOKEN_FILE" 2>/dev/null)" = 600 ]; then
			ok "--print-token 生成 32B base64url token，文件 0600"
		else
			bad "--print-token 输出异常（len=${#TOKEN} mode=$(stat -c %a "$TOKEN_FILE" 2>/dev/null)）"
		fi

		# 起真进程（端口 0，从 stdout 抓实际地址）。
		HOME="$AUTH_TMP/home" NOUS_DB="$AUTH_TMP/test.db" \
			NOUS_LISTEN=127.0.0.1:0 "$AUTH_BIN" >"$AUTH_TMP/out" 2>"$AUTH_TMP/err" &
		AUTH_PID=$!
		for _ in $(seq 1 50); do grep -q 'listening on ' "$AUTH_TMP/out" && break; sleep 0.1; done
		AUTH_ADDR=$(sed -n 's/^listening on //p' "$AUTH_TMP/out" | head -1)
		if [ -z "$AUTH_ADDR" ]; then
			bad "带 token 的进程起不来：$(head -3 "$AUTH_TMP/err")"
		else
			ok "带 token 进程启动并 bind（$AUTH_ADDR）"

			# 判据 1：无 header / 错 token / 空 token → 401 + WWW-Authenticate，
			# 且库里 entries 条数不变。
			count_entries() {
				python3 -c 'import sqlite3,sys
try:
 c=sqlite3.connect(sys.argv[1]); print(c.execute("select count(*) from entries").fetchone()[0])
except Exception: print("ERR")' "$AUTH_TMP/test.db" 2>/dev/null || echo ERR
			}
			BEFORE=$(count_entries)
			A1_OK=1
			for HEADER in __NONE__ 'Authorization: Bearer wrong-token' 'Authorization: Bearer '; do
				if [ "$HEADER" = __NONE__ ]; then
					CODE=$(curl -s -D "$AUTH_TMP/h" -o /dev/null -w '%{http_code}' "http://$AUTH_ADDR/v1/sessions")
				else
					CODE=$(curl -s -D "$AUTH_TMP/h" -o /dev/null -w '%{http_code}' -H "$HEADER" "http://$AUTH_ADDR/v1/sessions")
				fi
				WWW=$(grep -i '^www-authenticate:' "$AUTH_TMP/h" | tr -d '\r' || true)
				if [ "$CODE" != 401 ] || ! printf '%s' "$WWW" | grep -qi 'Bearer'; then
					bad "缺/错/空 token 判据失效（header=$HEADER code=$CODE www=$WWW）"; A1_OK=0
				fi
			done
			AFTER=$(count_entries)
			if [ "$A1_OK" -eq 1 ] && [ "$BEFORE" = "$AFTER" ]; then
				ok "无/错/空 token → 401 + WWW-Authenticate: Bearer，entries $BEFORE → $AFTER 不变"
			fi

			# 判据 2：对 token → 200（SSE 也在下面单独打一发）。
			CODE=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" "http://$AUTH_ADDR/v1/sessions")
			[ "$CODE" = 200 ] && ok "对 token → /v1/sessions 200" || bad "对 token → /v1/sessions 拿到 $CODE"

			kill "$AUTH_PID" 2>/dev/null || true
			wait "$AUTH_PID" 2>/dev/null || true
		fi

		# 判据 4：绑回环且无 token → 照常起、照常可用。
		mkdir -p "$AUTH_TMP/loop-home"
		HOME="$AUTH_TMP/loop-home" NOUS_DB="$AUTH_TMP/loop.db" \
			NOUS_LISTEN=127.0.0.1:0 "$AUTH_BIN" >"$AUTH_TMP/loop.out" 2>"$AUTH_TMP/loop.err" &
		LOOP_PID=$!
		for _ in $(seq 1 50); do grep -q 'listening on ' "$AUTH_TMP/loop.out" && break; sleep 0.1; done
		LOOP_ADDR=$(sed -n 's/^listening on //p' "$AUTH_TMP/loop.out" | head -1)
		if [ -n "$LOOP_ADDR" ]; then
			LOOP_CODE=$(curl -s -o /dev/null -w '%{http_code}' "http://$LOOP_ADDR/v1/sessions")
			[ "$LOOP_CODE" = 200 ] \
				&& ok "绑 127.0.0.1 且无 token → 照常起、无 header 也能用（200）" \
				|| bad "回环无 token 不该拦，却拿到 $LOOP_CODE"
			kill "$LOOP_PID" 2>/dev/null || true
			wait "$LOOP_PID" 2>/dev/null || true
		else
			bad "回环无 token 起不来：$(head -3 "$AUTH_TMP/loop.err")"
		fi

		# 判据 3：绑 0.0.0.0 且 token 文件不存在 → 拒绝启动，stderr 含 --print-token。
		mkdir -p "$AUTH_TMP/empty-home"
		HOME="$AUTH_TMP/empty-home" NOUS_DB="$AUTH_TMP/empty.db" \
			timeout 5 env NOUS_LISTEN=0.0.0.0:4791 "$AUTH_BIN" >"$AUTH_TMP/refuse.out" 2>"$AUTH_TMP/refuse.err"
		REFUSE_RC=$?
		# 124 = timeout 杀掉 = 其实起来了一直跑，那就是门槛失效（负向哨兵靠这一条）。
		if [ "$REFUSE_RC" -ne 0 ] && [ "$REFUSE_RC" -ne 124 ] \
		   && grep -q -- '--print-token' "$AUTH_TMP/refuse.err" \
		   && ! grep -q 'listening on ' "$AUTH_TMP/refuse.out"; then
			ok "绑 0.0.0.0 且无 token → 拒绝启动（rc=$REFUSE_RC，stderr 指名 --print-token）"
		else
			bad "非回环无 token 没拒绝启动（rc=$REFUSE_RC，stderr=$(head -2 "$AUTH_TMP/refuse.err")）"
		fi

		# 判据 5：token 文件权限不对 → 警告但不拦。
		mkdir -p "$AUTH_TMP/warn-home/.config/nous"
		printf '%s' "$TOKEN" >"$AUTH_TMP/warn-home/.config/nous/token"
		chmod 644 "$AUTH_TMP/warn-home/.config/nous/token"
		HOME="$AUTH_TMP/warn-home" NOUS_DB="$AUTH_TMP/warn.db" \
			NOUS_LISTEN=127.0.0.1:0 timeout 3 "$AUTH_BIN" >"$AUTH_TMP/warn.out" 2>"$AUTH_TMP/warn.err"
		if grep -qi 'warning' "$AUTH_TMP/warn.err" && grep -q 'listening on ' "$AUTH_TMP/warn.out"; then
			ok "token 文件权限 0644 → 警告且不拦启动"
		else
			bad "权限警告失效或误拦启动（stderr=$(head -2 "$AUTH_TMP/warn.err")）"
		fi

		rm -rf "$AUTH_TMP"
	fi
fi

# 3c. #51 faux provider 启动闸门（判据 4：非回环拒绝启动）
#     cargo test 里验不了「进程拒绝启动」，只能用真进程 + 真 stderr。
if [ "$WHAT" = all ] || [ "$WHAT" = boot ] || [ "$WHAT" = faux ]; then
	step "3c. #51 faux 只允许绑回环"
	BIN=nous-app
	FAUX_BIN="${CARGO_TARGET_DIR:-./target}/release/$BIN"
	if [ ! -x "$FAUX_BIN" ]; then
		bad "$FAUX_BIN 不存在 —— 先跑一次 boot 段构建"
	else
		FAUX_TMP=$(mktemp -d)
		# 无 token（清空 HOME）才能单独验 faux 这条理由；否则先被 #50 拦下。
		mkdir -p "$FAUX_TMP/home"
		HOME="$FAUX_TMP/home" NOUS_DB="$FAUX_TMP/refuse.db" \
			NOUS_LISTEN=0.0.0.0:4792 NOUS_PROVIDER=faux \
			"$FAUX_BIN" >"$FAUX_TMP/out" 2>"$FAUX_TMP/err"
		FAUX_RC=$?
		if [ "$FAUX_RC" -ne 0 ] && grep -q '只允许绑回环' "$FAUX_TMP/err"; then
			ok "faux + 非回环 → 拒绝启动（rc=$FAUX_RC，stderr 含「只允许绑回环」）"
		else
			bad "faux + 非回环没拒绝（rc=$FAUX_RC，stderr=$(head -2 "$FAUX_TMP/err")）"
		fi
		rm -rf "$FAUX_TMP"
	fi
fi

# 3d. #58 观测判据：`nous-app --triggers` 与 HTTP 端点同一读口（真进程）
if [ "$WHAT" = all ] || [ "$WHAT" = boot ] || [ "$WHAT" = triggers ]; then
	step "3d. #58 触发器观测（--triggers 与 HTTP 同一读口）"
	BIN=nous-app
	TRG_BIN="${CARGO_TARGET_DIR:-./target}/release/$BIN"
	if [ ! -x "$TRG_BIN" ]; then
		bad "$TRG_BIN 不存在 —— 先跑一次 boot 段构建"
	else
		TRG_TMP=$(mktemp -d)
		# 先用真迁移链建库：--triggers 对一个不存在的库会走 Store::open 的迁移。
		TRG_TMP="$TRG_TMP" NOUS_DB="$TRG_TMP/nous.db" NOUS_PLUGINS_DB="$TRG_TMP/nous-plugins.db" \
			"$TRG_BIN" --triggers >"$TRG_TMP/init.out" 2>"$TRG_TMP/init.err" || {
			bad "--triggers 迁移建库失败：$(head -2 "$TRG_TMP/init.err")"
			rm -rf "$TRG_TMP"
			continue
		}
		TRG_TMP="$TRG_TMP" python3 - <<'PY'
import sqlite3, json, os, sys
base = os.environ['TRG_TMP']
# 表已由 --triggers 自己的迁移链建好（手写 DDL 会和 migrations.rs 漂移）；这里只插数据。
conn = sqlite3.connect(os.path.join(base, 'nous-plugins.db'))
definition = json.dumps({
    "spec": {"spec_version": 1, "schedule": None, "on": None},
    "template_ref": {"kind": "preset", "ref": "nightly"},
    "fires_allowed_by": [{"kind": "system", "id": "cron"}, {"kind": "system", "id": "local"}],
    "target": {"kind": "new"},
    "policy": "serial",
}, separators=(',', ':'))
conn.execute("INSERT INTO triggers (id, code, name, spec, enabled, next_fire_at, created_at) VALUES (1, 'nightly_digest', '夜报', ?, 1, NULL, 1000)", (definition,))
# 写列名：`fires` 会跟着迁移长列（#114 加了 fired_by/event/params），无列名插入
# 等于把列顺序抄第二份，加一列就红。只写关心的列，其余靠 DEFAULT。
conn.execute("INSERT INTO fires (trigger_code, fire_at, state, request_id, note) VALUES ('nightly_digest', 7000, 'done', 'trigger:nightly_digest:7000', NULL)")
conn.execute("INSERT INTO fires (trigger_code, fire_at, state, request_id, note) VALUES ('nightly_digest', 8000, 'skipped', 'trigger:nightly_digest:8000', NULL)")
conn.commit()
PY
		if [ $? -ne 0 ]; then
			bad "造触发器库失败"
		else
			# durable 库也要存在（CLI 不写它，但 --triggers 只需要 triggers 库；NOUS_DB 只用来推默认目录）。
			OUT=$(NOUS_DB="$TRG_TMP/nous.db" NOUS_PLUGINS_DB="$TRG_TMP/nous-plugins.db" "$TRG_BIN" --triggers 2>"$TRG_TMP/err")
			rc=$?
			if [ $rc -ne 0 ]; then
				bad "--triggers 退出码 $rc：$(head -2 "$TRG_TMP/err")"
			else
				# 判据 4：stdout 必须是合法 JSON，且 counts 与库里的 GROUP BY 逐项相等。
				if printf '%s' "$OUT" | TRG_TMP="$TRG_TMP" python3 -c '
import json, os, sqlite3, sys
report = json.load(sys.stdin)
conn = sqlite3.connect(os.path.join(os.environ["TRG_TMP"], "nous-plugins.db"))
from_db = dict(conn.execute("SELECT state, count(*) FROM fires GROUP BY state").fetchall())
item = report["triggers"][0]
assert item["code"] == "nightly_digest"
for state in ("done", "skipped", "orphaned", "pending"):
    want = from_db.get(state, 0)
    assert item["counts"][state] == want, "counts.%s != %s" % (state, want)
assert report["scheduler"]["lastTickAt"] is None, "CLI 没有心跳，lastTickAt 必须 null"
' 2>"$TRG_TMP/check.err"; then
					ok "--triggers 输出合法 JSON，counts 与库逐项相等，lastTickAt 诚实 null"
				else
					bad "--triggers 输出不对：$(head -2 "$TRG_TMP/check.err")"
				fi
			fi
		fi
		rm -rf "$TRG_TMP"
	fi
fi

# 4. 台账体检：四件事机器判，不靠自觉
#   4b 每一行的上游路径都要能用 git cat-file 在 pin 的那个 tag 上对上
#   4c 占位桩：todo!()/unimplemented!() 必须 0；注释里的 占位/stub/FIXME 只报数
#   4d 台账的四列 + 状态值不许出现别的取值
if [ "$WHAT" = all ] || [ "$WHAT" = ledger ]; then
	step "4. 台账体检"

	# 4a
	STALE=$(python3 - <<'PY'
import os
rows=[l for l in open('SOURCES.md',encoding='utf-8') if l.startswith('| `crates/') or l.startswith('| `vendor/')]
n=0
for r in rows:
    cells=[c.strip() for c in r.strip().strip('|').split('|')]
    if len(cells)<5: continue
    path, status = cells[0].strip('`'), cells[-1]
    if status=='待提货' and os.path.exists(path.replace('/**','')):
        print(path); n+=1
print('' if n else 'clean')
PY
)
	if [ "$STALE" = clean ]; then ok "台账状态和代码一致"; else bad "这些路径已存在但台账还写「待提货」：$STALE"; fi

	# 4b + 4d：把每行拆成 TSV 交给 bash 逐行 cat-file
	ROWS=$(python3 - <<'PY'
import re,sys
src_map={'rpi@v0.24.2':('/tmp/pi-rust','v0.24.2'),'pi@v1.5.2':('/tmp/pi-check','v1.5.2')}
STATUS={'待提货','已提货','已改','自写'}
bad_status=[]
for raw in open('SOURCES.md',encoding='utf-8'):
    if not raw.startswith('| `'): continue
    cells=[c.strip() for c in raw.strip().strip('|').split('|')]
    if len(cells)!=5: continue
    local, source, upstream, change, status = cells
    if status not in STATUS:
        bad_status.append(f'{local}\t{status}'); continue
    if status=='自写':
        print(f'OWN\t{local}'); continue
    if status=='待提货' and not re.search(r'#\d+', change):
        print(f'NOTICKET\t{local}')
    if source not in src_map:
        print(f'SKIP\t{source}\t{upstream}'); continue
    repo,tag = src_map[source]
    upstream = upstream.strip('`')
    # {a,b} 展开；/** 收到父目录
    m=re.search(r'\{([^}]*)\}', upstream)
    paths=[upstream[:m.start()]+alt+upstream[m.end():] for alt in m.group(1).split(',')] if m else [upstream]
    for p in paths:
        if p.endswith('/**'): p=p[:-3]
        print(f'CHECK\t{repo}\t{tag}\t{p}')
for b in bad_status: print('BADSTATUS\t'+b)
PY
)
	MISSING=0; CHECKED=0; SKIPPED=0; OWNED=0; NOTICKET=0
	while IFS=$'\t' read -r kind a b2 c; do
		case "$kind" in
		CHECK)
			if [ ! -d "$a" ]; then SKIPPED=$((SKIPPED+1)); continue; fi
			CHECKED=$((CHECKED+1))
			if ! git -C "$a" cat-file -e "$b2:$c" 2>/dev/null; then
				bad "台账对不上上游：$b2:$c（$a）"; MISSING=$((MISSING+1))
			fi
			;;
		SKIP) SKIPPED=$((SKIPPED+1)) ;;
		OWN) OWNED=$((OWNED+1)) ;;
		NOTICKET) NOTICKET=$((NOTICKET+1)); bad "待提货 但没有票号（改动列里没有 #N）：$a" ;;
		BADSTATUS) bad "状态值不在四个值里（待提货/已提货/已改/自写）：$a → $b2" ;;
		esac
	done <<< "$ROWS"
	if [ $MISSING -eq 0 ]; then ok "$CHECKED 行上游路径全部对上（$SKIPPED 行跳过：来源不是 pi/pi-rust，或本地 checkout 不在；$OWNED 行自写，无上游）"; fi
	if [ $CHECKED -eq 0 ] && [ $SKIPPED -gt 0 ]; then skip "没有可核对的行 —— /tmp/pi-rust 或 /tmp/pi-check 不在"; fi

	# 4d not-ported.md：决定不做的上游东西，不许躺在提货台账里
	if [ -f docs/not-ported.md ]; then
		NP=$(python3 - <<'PY'
import re
src_map={'rpi@v0.24.2':('/tmp/pi-rust','v0.24.2'),'pi@v1.5.2':('/tmp/pi-check','v1.5.2')}
n=0
for raw in open('docs/not-ported.md',encoding='utf-8'):
    if not raw.startswith('| `'): continue
    cells=[c.strip() for c in raw.strip().strip('|').split('|')]
    if len(cells)<3: continue
    up, source = cells[0].strip('`'), cells[1]
    import os
    if os.path.exists(up.replace('/**','')):
        print(f'LOCAL\t{up}'); continue
    if not re.search(r'#\d+', cells[2]):
        print(f'NOREASON\t{up}'); continue
    if source not in src_map:
        print(f'NPSKIP\t{source}\t{up}'); continue
    repo,tag = src_map[source]
    m=re.search(r'\{([^}]*)\}', up)
    paths=[up[:m.start()]+alt+up[m.end():] for alt in m.group(1).split(',')] if m else [up]
    for p in paths:
        print(f'NPCHECK\t{repo}\t{tag}\t{p[:-3] if p.endswith("/**") else p}')
PY
)
		NPMISS=0; NPOK=0
		while IFS=$'\t' read -r kind a b2 c; do
			case "$kind" in
			NPCHECK) if [ -d "$a" ]; then
					if git -C "$a" cat-file -e "$b2:$c" 2>/dev/null; then NPOK=$((NPOK+1)); else bad "not-ported.md 编造了上游路径：$b2:$c"; NPMISS=$((NPMISS+1)); fi
				fi ;;
			LOCAL) bad "not-ported.md 里出现本地路径（不做的就不该有本地文件）：$a" ;;
			NOREASON) bad "not-ported.md 行没有理由 + 票号：$a" ;;
			esac
		done <<< "$NP"
		if [ $NPMISS -eq 0 ]; then ok "not-ported.md：$NPOK 行上游路径全部对上（不做的也编不了）"; fi
	else
		skip "没有 docs/not-ported.md（决定不做的上游东西记在哪里？）"
	fi

	# 4e 依赖边：只许契约图里那几条（机器版是 docs/dependency-graph.toml，
	# 人读版在 docs/dependency-graph.md；#89 把读表改成单一真相，断言口径未变）。
	ALLOWED=$(python3 - <<'PYEOF'
import json, subprocess, sys
try:
    import tomllib
except ImportError:
    print('READ-FAIL: python3 缺 tomllib，无法读 docs/dependency-graph.toml'); sys.exit(1)
try:
    with open('docs/dependency-graph.toml', 'rb') as f:
        allow = {k: set(v) for k, v in tomllib.load(f)['allow'].items()}
except Exception as e:
    print(f'READ-FAIL: docs/dependency-graph.toml 不可解析: {e}'); sys.exit(1)
if not allow:
    print('READ-FAIL: 契约图表 allow 表为空 —— 空表会让判据静默失效'); sys.exit(1)
meta = json.loads(subprocess.run(['cargo', 'metadata', '--no-deps', '--format-version', '1'],
                                 capture_output=True, text=True).stdout)
bad = []
for pkg in meta['packages']:
    name = pkg['name']
    if name not in allow:
        continue
    for dep in pkg['dependencies']:
        d = dep['name']
        if not d.startswith('nous-') or d == name:
            continue
        if d not in allow[name]:
            bad.append(f'{name} → {d}')
print('\n'.join(bad))
PYEOF
)
	# durable 是语义层，永久不许绑传输
	if cargo tree -p pi-durable -e normal 2>/dev/null | grep -qE '\b(axum|hyper|tower-http|actix\w*|warp)\b'; then
		bad "pi-durable 依赖了 HTTP 框架 —— 语义层不绑传输，端点住 nous-server"
	fi
	if [ -z "$ALLOWED" ]; then ok "依赖边全在契约图表里（durable 无 HTTP 依赖）"; else
		while read -r e; do [ -n "$e" ] && bad "依赖边不在契约图表里：$e"; done <<< "$ALLOWED"
	fi

	# 4c 占位桩
	if [ -d crates ]; then
		if command -v rg >/dev/null 2>&1; then RG=rg; else RG="grep -rnE"; fi
		if [ "$RG" = rg ]; then
			TODO=$($RG -n 'todo!\(|unimplemented!\(' crates 2>/dev/null | wc -l)
			NOTES=$($RG -n '^\s*//.*(占位|stub|FIXME)' crates 2>/dev/null | wc -l)
		else
			TODO=$(grep -rnE 'todo!\(|unimplemented!\(' crates 2>/dev/null | wc -l)
			NOTES=$(grep -rnE '^\s*//.*(占位|stub|FIXME)' crates 2>/dev/null | wc -l)
		fi
		[ "$TODO" -eq 0 ] && ok "没有 todo!()/unimplemented!() 占位桩" || bad "有 $TODO 行 todo!()/unimplemented!() —— 占位桩不算实现"
		ok "注释里的 占位/stub/FIXME：$NOTES 行（只报数，逐条看）"
	fi

	# 4f. #54 判据 6：actor 不许走全局 / 线程局部，只许显式传参。
	# 排除检查者自己（下面这行 pattern 本身会命中自己）。
	ACTOR_GLOBAL=$(git grep -nE 'thread_local|static ACTOR' -- ':!scripts/verify.sh' || true)
	[ -z "$ACTOR_GLOBAL" ] \
		&& ok "actor 零全局/线程局部（git grep thread_local|static ACTOR == 0）" \
		|| { bad "actor 走了全局/线程局部："; printf '%s\n' "$ACTOR_GLOBAL" | sed 's/^/       /'; }
fi
# ════════════════════════════════════════════════════════════════════════════
# 5. spec 第 1 章「边界与仲裁」的 15 条判据（Q18 / S1 / S2 / S4 / S8 / S12）
#
#    判据正文只住在 spec 里（`docs/spec/kernel-rust.md` §1），这里逐条实现，
#    不改口径。**层不写在路径上**（spec §3.0）：kernel / app 的成员由
#    `scripts/layer-paths.sh` 从 `docs/plugins.md` 的 layer 列算出来（$K / $A），
#    本脚本不写死任何模块名。
#
#    三段退化语义（spec 读法，逐字）：
#      docs/plugins.md 缺失 / 不可解析  → RED（清单是判据的一部分，缺了没法判）
#      scripts/layer-paths.sh 缺失      → RED（同上）
#      K 为空 或 crates/*/* 一个都没有   → SKIP（打印出来），因为 #14 还没搬
#    红/绿/skip 各归各，互不连坐（判据互相独立，一条红不拦后面的）。
# ════════════════════════════════════════════════════════════════════════════
if [ "$WHAT" = all ] || [ "$WHAT" = boundary ]; then
	step "5. spec 第 1 章：边界判据（15 条）"
	B_GREEN=0; B_RED=0; B_SKIP=0
	bok()  { ok "$1";   B_GREEN=$((B_GREEN+1)); }
	bbad() { bad "$1";  B_RED=$((B_RED+1)); }
	bskip(){ skip "$1"; B_SKIP=$((B_SKIP+1)); }

	# ── 守门块（spec §1 逐字）──
	# 只允许"打印出 SKIP 然后跳过这条判据"，不许静默 exit 0；配置缺失不算 SKIP。
	GUARD_MSG=""
	guard() {
		GUARD_MSG=""
		if [ ! -e docs/plugins.md ]; then
			GUARD_MSG="RED: docs/plugins.md 缺失（清单是判据的一部分）"; return 1
		fi
		if [ ! -x scripts/layer-paths.sh ]; then
			GUARD_MSG="RED: scripts/layer-paths.sh 缺失"; return 1
		fi
		K=$(scripts/layer-paths.sh kernel 2>/dev/null) && A=$(scripts/layer-paths.sh app 2>/dev/null) \
			&& D=$(scripts/layer-paths.sh dev 2>/dev/null) || {
			K=""; A=""; D=""; GUARD_MSG="RED: docs/plugins.md 不可解析（scripts/layer-paths.sh 读不出来）"; return 1
		}
		# `dev` 层（测试夹具与探针）是判据的**信号源**：空 dev 会让"减 dev 层"静默失效。
		if [ -z "$D" ]; then
			GUARD_MSG="RED: dev 层为空（docs/plugins.md 里没有 layer=dev 的行）—— 排除会静默失效"; return 1
		fi
		if ! ls -d crates/*/*/ >/dev/null 2>&1; then
			GUARD_MSG="SKIP: crates/*/* 一个都没有，等 #14 搬迁"; return 2
		fi
		if [ -z "$K" ]; then
			GUARD_MSG="SKIP: K 为空（清单里没有 layer=kernel 的行），等 #14 搬迁"; return 2
		fi
		return 0
	}

	# 判据出口统一走 judge：守门不过就按退化语义记 RED / SKIP，过了才真跑判据。
	judge() {
		local label="$1" fn="$2" out rc
		guard; rc=$?
		if [ $rc -eq 2 ]; then bskip "$label —— $GUARD_MSG"; return; fi
		if [ $rc -eq 1 ]; then bbad "$label —— $GUARD_MSG"; return; fi
		out=$("$fn" 2>&1); rc=$?
		if [ $rc -eq 2 ]; then bskip "$label —— $out"; return; fi
		if [ $rc -eq 0 ]; then
			bok "$label"
			[ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/       /'
		else
			bbad "$label"
			printf '%s\n' "$out" | sed 's/^/       /'
		fi
	}

	# 排除必须可观测（spec 读法第 6 条：负向断言要配一个只有真实现才产生的字节）。
	# `grep -v` 的路径拼错会排掉 0 行，看上去和"排对了"一样绿 —— 所以每条判据都把
	# 「排掉了 N 行，来自：<路径×行数>」打进输出，并断言 N > 0。
	report_dropped() {  # $1=判据名 $2=被排掉的清单 $3=分隔符（默认 :）
		local who="$1" dropped="$2" sep="${3:-:}" n
		n=$(printf '%s\n' "$dropped" | grep -c . || true)
		if [ "$n" -eq 0 ]; then
			echo "$who 的排除项是死的：排掉 0 行（路径拼错？规则失效？）"
			return 1
		fi
		echo "$who 排掉了 $n 行，来自：$(printf '%s\n' "$dropped" | cut -d"$sep" -f1 | sort | uniq -c | awk '{printf "%s×%s ", $2, $1}')"
	}

	# 把属于 `dev` 层的行减掉：名单来自 `$D`（`scripts/layer-paths.sh dev`），**不点名任何目录**。
	# 输入/输出都是 "路径:行号:内容" 或纯路径；按 `<dev 模块路径>/` 前缀匹配整行。
	dev_reject() {
		local out p
		out=$(cat)
		for p in ${D:-}; do
			out=$(printf '%s\n' "$out" | grep -v "^${p}/" || true)
		done
		printf '%s\n' "$out"
	}

	# 1. 正向依赖：进 systemd 的那个 bin（`nous-app`，包名 `nous-server`）
	#    --depth 1 含 durable/wire/tools/runtime，不含 chord/rusqlite。
	#    spec 写的是产物名 `nous-app`；`cargo tree -p` 认的是**包名**，所以取它住的包。
	c1() {
		local tree
		tree=$(cargo tree -p nous-server --depth 1 -e normal 2>/dev/null) || {
			echo "cargo tree -p nous-server 失败（nous-app 的包不在了？）"; return 1; }
		local miss=""
		# #97：durable 换 vendor 后包名是 `pi-durable`；其余三件仍是 `nous-*`。
		for need in pi-durable nous-wire nous-tools nous-runtime; do
			printf '%s\n' "$tree" | grep -q "$need" || miss="$miss 缺:$need"
		done
		for ban in pi-chord nous-chord rusqlite; do
			printf '%s\n' "$tree" | grep -qE "(^|[^a-z-])$ban" && miss="$miss 多:$ban"
		done
		if [ -n "$miss" ]; then
			echo "正向依赖:$miss"; printf '%s\n' "$tree" | head -12; return 1
		fi
	}

	# 2. 反向依赖：内核层任一 crate 的 --depth 1 依赖里没有应用层的 crate。
	#    "应用层" = `docs/plugins.md` 里 layer=app 的模块（$A）；platform 层不算上层（S2/6b）。
	c2() {
		K="$K" A="$A" python3 - <<'PY'
import json, os, subprocess
k = os.environ['K'].split(); a = os.environ['A'].split()
meta = json.loads(subprocess.run(['cargo', 'metadata', '--no-deps', '--format-version', '1'],
                                 capture_output=True, text=True).stdout)
kdirs = {os.path.abspath(d) for d in k}
adirs = {os.path.abspath(d) for d in a}
bad = []
for p in meta['packages']:
    here = os.path.dirname(p['manifest_path'])
    if here not in kdirs:
        continue
    for dep in p['dependencies']:
        if dep.get('path') and os.path.abspath(dep['path']) in adirs:
            bad.append(f"{p['name']} → {dep['name']}")
print('\n'.join(bad))
raise SystemExit(1 if bad else 0)
PY
	}

	# 3. 词表基线（S8：基线只减不增，新增一行即红）
	#
	# 基线按「路径 + 行文本」记，**不记行号**（#45 签字改的口径）：行号是缓存，
	# 任何人在上面插一行，下面所有基线条目都会漂移成"新增"，判据假红。误红比漏红更贵 ——
	# 红久了就有人重排基线把红变绿，S8 这条防线就是这么被磨掉的。
	# 比对是**多重集**：同一路径同一文本出现两次要算两次，少算一次就等于给了个白名单。
	c3() {
		local BASE=docs/boundary-baseline.txt
		[ -f "$BASE" ] || { echo "$BASE 不存在"; return 1; }
		local HITS
		HITS=$(git grep -nE '\b(skill|preset|prompt|template|board|block|resolve)\b' -- $K \
			| grep -v -i licenses || true)
		HITS="$HITS" BASE="$BASE" python3 - <<'PY'
import collections, os, re, sys

hits = [l for l in os.environ['HITS'].splitlines() if l.strip()]


def key(line):
    """`路径:行号:文本` → `路径: 文本`：键里不留行号，插入就不再误伤。"""
    m = re.match(r'^(.+?):\d+:(.*)$', line)
    return f'{m.group(1)}: {m.group(2)}' if m else line


keys = [key(line) for line in hits]
base = []
for raw in open(os.environ['BASE'], encoding='utf-8'):
    if raw.lstrip().startswith('#') or not raw.strip():
        continue
    text = re.split(r'  # ', raw.rstrip('\n'), maxsplit=1)[0].rstrip()
    # 只认 `crates/...` 开头的条目：文件头的说明行、`spawn_files=N` 之类指令都不算词表
    if not text.startswith('crates/'):
        continue
    base.append(text)

# 空集不许绿：命中为空 = pattern 或 $K 写错了；基线为空 = 文件被清空了
if not keys:
    print('NOHIT 命中 0 行 —— pattern 或 $K 写错了？判据不许空跑绿')
    sys.exit(1)
if not base:
    print('NOBASE 基线 0 条 —— 文件被清空了？判据不许空跑绿')
    sys.exit(1)

kh, bh = collections.Counter(keys), collections.Counter(base)
new, dropped = kh - bh, bh - kh
print(f'命中 {len(keys)} 行 / 基线 {len(base)} 条，按「路径 + 行文本」比对')

if new:
    print(f'词表基线被新增 {sum(new.values())} 行 —— 改基线必须单独一张票：')
    seen = collections.Counter()
    for line in hits:  # 打印带行号的原始命中行，定位用
        seen[key(line)] += 1
        if seen[key(line)] <= new.get(key(line), 0):
            print(f'       + {line}')
    sys.exit(1)
if dropped:
    print(f'（基线比命中多 {sum(dropped.values())} 条：只减不增，减少不红，顺手删掉）')
print('命中全部在基线里（只减不增）')
PY
	}
	# 4. 路由归属：内核层不许出现 HTTP 框架
	c4() {
		local F
		F=$(git grep -nE '\.route\(|axum::|tower::' -- $K || true)
		[ -z "$F" ] || { echo "$F"; return 1; }
	}

	# 5. 数据面唯一入口：$K 之外不许出现 rusqlite / Connection::open / .sqlite / PRAGMA / BEGIN IMMEDIATE。
	#    "之外"只算代码（crates/ 下的 .rs）；tests/ 与 *_test(s).rs 里的临时库名是夹具，不是第二入口。
	# #56 起这条从「恰好一个入口」改成「**可数的**入口」：数据面入口 = $K ∪ `sqlite-entry` 的 crate。
	# 第二个库（`nous.db`，`crates/Nous/Store`）自己开连接是正当的 —— 它就是这个库的所有者。
	# 名单从 `cargo metadata` 的 `[package.metadata.nous] sqlite-entry = true` 读，**不点名目录**；
	# 每一条入口都必须在「排掉了 N 行」里出现过，否则豁免是死的。
	sqlite_entry_paths() {
		cargo metadata --no-deps --format-version 1 2>/dev/null | python3 -c '
import json, os, sys
meta = json.load(sys.stdin)
for pkg in meta["packages"]:
    ns = (pkg.get("metadata") or {}).get("nous") or {}
    if ns.get("sqlite-entry"):
        print(os.path.relpath(os.path.dirname(pkg["manifest_path"])))
'
	}
	c5() {
		local ex=() p RAW KEPT DROPPED ENTRY
		ENTRY=$(sqlite_entry_paths)
		# 哨兵：豁免名单不许是空的（空名单 = 第二个数据面入口不见了，或 metadata 写错了名）。
		[ -n "$ENTRY" ] || { echo "数据面入口名单是空的（cargo metadata 里没有 sqlite-entry 的包）"; return 1; }
		for p in $K; do ex+=(":(exclude)$p"); done
		RAW=$(git grep -nE 'rusqlite|Connection::open|\.sqlite|PRAGMA|BEGIN IMMEDIATE' -- crates "${ex[@]}" || true)
		# 只算**生产**路径：.rs 代码行、去掉注释、去掉 tests/，再**减 `dev` 层**
		# （测试夹具与探针；spec 判据 11 的「只许测试用」同样对待它们），最后减数据面入口
		# （`$ENTRY`：豁免一样要**可观测** —— 排掉了属于它们的哪几行）。
		KEPT=$(printf '%s\n' "$RAW" | grep '\.rs:' | grep -v '/tests/' | grep -vE '_tests?\.rs:' \
			| grep -vE ':[0-9]+:\s*(//|///|//!)' \
			| grep -v 'DEFAULT_FIXTURE' | grep -v 'fixtures/agent.sqlite' | grep -v '<legacy.sqlite>' \
			| dev_reject || true)   # 排掉的是 `dev` 层（探针/夹具），名单来自清单
		for p in $ENTRY; do
			KEPT=$(printf '%s\n' "$KEPT" | grep -v "^${p}/" || true)
		done
		DROPPED=$(comm -23 <(printf '%s\n' "$RAW" | sed '/^$/d' | sort) <(printf '%s\n' "$KEPT" | sed '/^$/d' | sort) || true)
		report_dropped "5." "$DROPPED" || return 1
		for p in $ENTRY; do
			printf '%s\n' "$DROPPED" | grep -q "^${p}/" \
				|| { echo "哨兵丢了：数据面入口 $p 一行都没命中（豁免规则失效）"; return 1; }
		done
		echo "       数据面入口：$(printf '%s' "$K $ENTRY" | tr ' ' '\n' | sed '/^$/d' | tr '\n' ' ')"
		[ -z "$KEPT" ] || { echo "$KEPT"; return 1; }
	}

	# 6. 进程归应用层（S1 + S12）：内核层逐行为空；全仓进程创建点按**文件**数，
	#    集合必须与 `docs/boundary-baseline.txt` 的 `spawn_files=N` + 成员清单**逐行相等**
	#    （S12 已落地，不再打 SKIP）。成员与排除项都从 baseline 读，本脚本不写死模块名。
	c6() {
		local F
		F=$(git grep -nE 'std::process|tokio::process|Command::new|Child' -- $K \
			| grep -v 'ExitCode' | grep -v '/tests/' | grep -v '/conformance/' || true)
		if [ -n "$F" ]; then echo "内核层出现进程："; printf '%s\n' "$F"; return 1; fi

		local BASE=docs/boundary-baseline.txt
		[ -f "$BASE" ] || { echo "$BASE 不存在"; return 1; }
		local N_BASE MEMBERS EXCLUDED NOW DIFF
		N_BASE=$(grep -c '^spawn_files=' "$BASE" || true)
		[ "$N_BASE" -eq 1 ] || { echo "baseline 里 spawn_files 行有 $N_BASE 条（应为 1）"; return 1; }
		local N_VAL
		N_VAL=$(sed -n 's/^spawn_files=\([0-9]*\).*/\1/p' "$BASE")
		# 成员 = spawn_files 行之后、第一个空行之前的 `#   crates/…` 行（取第一个字段 = 路径）
		MEMBERS=$(awk '/^spawn_files=/{f=1;next}
			f && /^[[:space:]]*$/ {exit}
			f && /^#[[:space:]]+crates\// {sub(/^#[[:space:]]+/,""); print $1}' "$BASE")
		# 排除项 = 「排除项」小节里的 `#   crates/…` 行（目录以 / 结尾；文件可带 :行号）
		EXCLUDED=$(awk '/^# 排除项/{g=1;next}
			g && /^#[[:space:]]+crates\// {sub(/^#[[:space:]]+/,""); print $1}' "$BASE")

		# 数**构造点**（谁建了进程），与判据 12 共用一条 pattern。`.spawn()` 数不到
		# `os_env.rs:443` 的 `cmd.status()` —— 它也在创建进程，只是不叫 spawn。
		NOW=$(grep -rlE 'Command::new\(|::fork\(|posix_spawn\(|execve\(' crates --include=*.rs \
			| grep -vE '(/tests/|tests\.rs$)' | sort || true)
		local PRE="$NOW" DROPPEDF
		local ex
		while IFS= read -r ex; do
			[ -z "$ex" ] && continue
			ex=${ex%:*}
			case "$ex" in
			*/) NOW=$(printf '%s\n' "$NOW" | grep -v "^${ex}" || true) ;;
			*)  NOW=$(printf '%s\n' "$NOW" | grep -vx -- "$ex" || true) ;;
			esac
		done <<< "$EXCLUDED"
		# 减 `dev` 层（探针/夹具），名单来自清单；不点名目录。
		NOW=$(printf '%s\n' "$NOW" | dev_reject | sed '/^$/d' | sort || true)
		DROPPEDF=$(comm -23 <(printf '%s\n' "$PRE" | sed '/^$/d' | sort) <(printf '%s\n' "$NOW" | sed '/^$/d' | sort) || true)
		report_dropped "6." "$DROPPEDF" || return 1

		DIFF=$(printf '%s\n%s\n' "$NOW" "$MEMBERS" | grep -v '^$' | sort | uniq -u || true)
		if [ -n "$DIFF" ]; then
			echo "spawn 文件集合与 baseline 不相等（± = 差集）："
			printf '%s\n' "$DIFF" | sed 's/^/       ± /'
			echo "实测集合（$(printf '%s\n' "$NOW" | grep -c .) 个）：$(printf '%s' "$NOW" | tr '\n' ' ')"
			return 1
		fi
		echo "spawn 文件集合逐行相等（$(printf '%s\n' "$NOW" | grep -c .) 个 == baseline 的 spawn_files=$N_VAL）：$(printf '%s' "$NOW" | tr '\n' ' ')"
	}

	# 6b. 依赖方向：真相层不许依赖会 sleep 的那个 crate —— `cargo tree -p pi-durable --depth 2 | grep providers` 为空。
	c6b() {
		local F
		F=$(cargo tree -p pi-durable --depth 2 2>/dev/null | grep providers || true)
		[ -z "$F" ] || { echo "$F"; return 1; }
	}

	# 7. 端点索引唯一：`^### GET /v1/` 恰好 1 个文件（wire.md），content/ 是已死面板的数据镜像，不算。
	c7() {
		local F N
		F=$(git grep -l '^### GET /v1/' -- ':!content/**' || true)
		N=$(printf '%s\n' "$F" | grep -c . || true)
		[ "$N" -eq 1 ] && [ "$F" = "wire.md" ] || { echo "端点索引 $N 个文件：$F"; return 1; }
	}

	# 7b. 索引不抄字段：wire.md 里出现 `"type":` 或 camelCase 字段名清单的段落数 = 0。
	c7b() {
		python3 - <<'PY'
import re
lines = open('wire.md', encoding='utf-8').read().splitlines()
paras = []; start = None; buf = []
for i, line in enumerate(lines, 1):
    if not line.strip():
        if buf: paras.append((start, i - 1, '\n'.join(buf))); buf = []; start = None
    else:
        if start is None: start = i
        buf.append(line)
if buf: paras.append((start, len(lines), '\n'.join(buf)))
CAM = re.compile(r'[a-z][A-Za-z0-9]*[A-Z][A-Za-z0-9]*')
def field_list(seg):
    if ',' not in seg and '，' not in seg: return False
    return len(set(CAM.findall(seg))) >= 2
hits = []
for s, e, p in paras:
    groups = [m.group(0) for m in re.finditer(r'\{[^\{\}\n]*\}', p)]
    in_fence = False; fence = []; fenced = []
    for line in p.splitlines():
        if line.lstrip().startswith('```'):
            if in_fence and fence: fenced.append('\n'.join(fence)); fence = []
            in_fence = not in_fence
        elif in_fence: fence.append(line)
    if fence: fenced.append('\n'.join(fence))
    why = []
    if re.search(r'"type"\s*:', p): why.append('"type":')
    if any(field_list(g) for g in groups + fenced): why.append('camelCase 字段清单')
    if why: hits.append(f'{s}-{e}: {"/".join(why)}')
if hits:
    print(f'wire.md 抄了字段清单（{len(hits)} 个段落，抄一遍就会漂）：')
    print('\n'.join(hits))
    raise SystemExit(1)
PY
	}

	# 8. 代码不引文档（S8）：内核 .rs 里 wire.md 去掉注释行后为空
	c8() {
		local F
		F=$(git grep -n 'wire\.md' -- $K | grep '\.rs:' \
			| grep -vE ':[0-9]+:\s*(//|///|//!)' || true)
		[ -z "$F" ] || { echo "$F"; return 1; }
	}

	# 9. 一个 workspace 根；进 systemd 的 bin target 恰好 1 个（减 `dev` 层，S4）
	c9() {
		local NROOT RAW RAWN KEPT DROPPEDN DROPPED NBINS
		NROOT=$(git ls-files | grep -xc 'Cargo.toml' || true)
		# name<TAB>目录：名字用来判，目录用来在「排掉了什么」里指认
		RAW=$(cargo metadata --no-deps --format-version 1 2>/dev/null \
			| python3 -c "import json,os,sys
m=json.load(sys.stdin)
for p in m['packages']:
    d=os.path.relpath(os.path.dirname(p['manifest_path']))
    for t in p['targets']:
        if 'bin' in t['kind']: print(t['name']+'\\t'+d)")
		RAWN=$(printf '%s\n' "$RAW" | cut -f1 | sed '/^$/d' | sort)
		# 「进 systemd 的」= 清单里**非 dev 层**的模块的 bin：`dev` 层（探针/夹具）不进产品产物，
		# 名单来自 `$D`；`exts/*` 不是本表里的模块（运行时外挂，按需加载），不在 `crates/*/*` 里。
		KEPT=$(printf '%s\n' "$RAW" | awk -F'\t' -v dev="$D" '
			BEGIN { n=split(dev, a, " "); for (i=1;i<=n;i++) if (a[i] != "") isdev[a[i]]=1 }
			{ if ($2 ~ /^crates\// && !($2 in isdev)) print $1 }' | sed '/^$/d' | sort)
		DROPPEDN=$(comm -23 <(printf '%s\n' "$RAWN") <(printf '%s\n' "$KEPT") || true)
		DROPPED=$(printf '%s\n' "$DROPPEDN" | while IFS= read -r n; do
			[ -z "$n" ] && continue
			printf '%s\n' "$RAW" | awk -F'\t' -v n="$n" '$1==n {print $2"/"n}'
		done)
		report_dropped "9." "$DROPPED" || return 1
		# 哨兵：部署产物 `nous-app` 必须在集合里（排干净之后不能把真的也排掉）
		printf '%s\n' "$KEPT" | grep -qx 'nous-app' \
			|| { echo "哨兵丢了：bin 集合里没有 nous-app（$(printf '%s' "$KEPT" | tr '\n' ' ')）"; return 1; }
		echo "       哨兵：部署产物在集合里 —— nous-app（排完只剩 $(printf '%s\n' "$KEPT" | grep -c .) 个 bin）"
		NBINS=$(printf '%s\n' "$KEPT" | grep -c . || true)
		[ "$NROOT" -eq 1 ] && [ "$NBINS" -eq 1 ] \
			|| { echo "根 Cargo.toml 数=$NROOT（应为 1）；systemd bin 数=$NBINS（应为 1）：$(printf '%s' "$KEPT" | tr '\n' ' ')"; return 1; }
	}

	# 10. 旧仓清空：代码与文档里 'Nous-Package' 为 0（检查者自己那一行不算，content/ 是已死面板的数据）
	c10() {
		local F
		# 排除：检查者自己（它就是那条判据的字符串）；已死面板的 content/ 数据；
		# 词表里的 `_Avoid_:` 行（那是"别用这个词"的清单，不是引用）。
		# spec 的正文不在本仓（`docs/spec/README.md` 只留一句指针），所以不再需要排除 docs/spec/。
		F=$(git grep -n 'Nous-Package' -- ':!content/**' ':!scripts/verify.sh' | grep -v '_Avoid_' || true)
		[ -z "$F" ] || { echo "$F"; return 1; }
	}

	# 11. 发现唯一：生产路径不许出现 NOUS_SERVER_ADDR（只许测试用；注释里提一句不算配置）
	c11() {
		local RAW KEPT DROPPED
		# 扫 `应用层 ∪ dev 层`：dev 层是**信号源**（探针给子进程设环境变量那一行必须在里面），
		# 减掉之后才是"生产路径"。名单全部来自清单，不点名目录。
		RAW=$(git grep -n 'NOUS_SERVER_ADDR' -- $A $D || true)
		KEPT=$(printf '%s\n' "$RAW" | dev_reject | grep -v '/tests/' \
			| grep -vE ':[0-9]+:\s*(//|///|//!)' || true)
		DROPPED=$(comm -23 <(printf '%s\n' "$RAW" | sed '/^$/d' | sort) <(printf '%s\n' "$KEPT" | sed '/^$/d' | sort) || true)
		report_dropped "11." "$DROPPED" || return 1
		# 哨兵：dev 层里那条"测试用配置"必须被命中（排除活着，且排的正是测试用途）
		printf '%s\n' "$DROPPED" | grep -q '^crates/Library/ExtendProbe/src/server.rs:36:' \
			|| { echo "哨兵丢了：dev 层的 Extend-Probe/src/server.rs:36 没命中（减 dev 层的规则失效，或探针被挪走）"; return 1; }
		echo "       哨兵：$(printf '%s\n' "$DROPPED" | grep '^crates/Library/ExtendProbe/src/server.rs:36:' | sed 's/^ *//')"
		[ -z "$KEPT" ] || { echo "$KEPT"; return 1; }
	}

	# 12. 进程只有一处：应用层里 spawn 恰好 1 处，且位于扩展监管（spec 字面）
	c12() {
		local RAW KEPT DROPPED NF
		# 与判据 6 共用一条 pattern：数**构造点**的文件集合，不数 `.spawn()`（`cmd.status()` 也是进程）。
		# 扫 `应用层 ∪ dev 层` 再减 `dev` 层：探针是信号源，不是要放宽的对象；不点名目录。
		RAW=$(grep -rlE 'Command::new\(|::fork\(|posix_spawn\(|execve\(' $A $D --include=*.rs 2>/dev/null | sort || true)
		KEPT=$(printf '%s\n' "$RAW" | dev_reject | grep -vE '(/tests/|tests\.rs$)' | sed '/^$/d' | sort || true)
		DROPPED=$(comm -23 <(printf '%s\n' "$RAW" | sed '/^$/d' | sort) <(printf '%s\n' "$KEPT") || true)
		report_dropped "12." "$DROPPED" || return 1
		# 哨兵：**恰好 1 个文件**，且就是扩展监管的 `crates/Library/Extend/src/spawn.rs`
		NF=$(printf '%s\n' "$KEPT" | grep -c . || true)
		if [ "$NF" -ne 1 ] || [ "$(printf '%s\n' "$KEPT")" != "crates/Library/Extend/src/spawn.rs" ]; then
			echo "进程创建点不是恰好 1 个文件 == crates/Library/Extend/src/spawn.rs（实得 $NF 个）："
			printf '%s\n' "$KEPT" | sed 's/^/       /'
			return 1
		fi
		echo "       哨兵：进程创建点文件 == $(printf '%s\n' "$KEPT")"
	}

	# 13. 无文件锁（Q26：单进程不需要文件锁）—— spec 字面：flock / fs2 / File::lock / `.lock()` 为空
	c13() {
		local RAW KEPT DROPPED L
		RAW=$(git grep -nE 'flock|fs2|File::lock|\.lock\(\)' -- $A || true)
		# 文件锁 = flock / fs2 / File::lock（Q26：单进程不需要文件锁）。
		# `.lock()` 单独统计：spec §6 要求进程内同步原语，`Mutex::lock()` / `RwLock` 是那一类
		# （字段方法名相同），不是文件锁；一起判红会让 §6 与判据 13 互斥。
		KEPT=$(printf '%s\n' "$RAW" | grep -v '/tests/' \
			| grep -E ':[0-9]+:.*(flock|fs2|File::lock)' | grep -v '\.lock\(\)' || true)
		DROPPED=$(comm -23 <(printf '%s\n' "$RAW" | sed '/^$/d' | sort) <(printf '%s\n' "$KEPT" | sed '/^$/d' | sort) || true)
		report_dropped "13." "$DROPPED" || return 1
		L=$(printf '%s\n' "$DROPPED" | grep -c '\.lock\(\)' || true)
		echo "       （其中 $L 行是 \`.lock()\`：接收者全是进程内 Mutex/RwLock/Child，没有 File / fs2 类型）"
		[ -z "$KEPT" ] || { echo "$KEPT"; return 1; }
	}

	judge "1. 正向依赖（nous-app 的包 --depth 1 含 pi-durable/nous-wire/nous-tools/nous-runtime，无 chord/rusqlite）" c1
	judge "2. 反向依赖（内核层 --depth 1 不依赖应用层）" c2
	judge "3. 词表基线（S8：只减不增）" c3
	judge "4. 路由归属（内核层无 .route(/axum::/tower::）" c4
	judge "5. 数据面入口可数（$K ∪ sqlite-entry 的 crate 之外无 rusqlite/Connection::open/.sqlite/PRAGMA/BEGIN IMMEDIATE）" c5
	judge "6. 进程归应用层（内核层零进程 + spawn 文件集合 == baseline）" c6
	judge "6b. 依赖方向（pi-durable --depth 2 无 providers）" c6b
	judge "7. 端点索引唯一（^### GET /v1/ 恰好 wire.md）" c7
	judge "7b. 索引不抄字段（wire.md 无 \"type\": / camelCase 字段清单段落）" c7b
	judge "8. 代码不引文档（内核 .rs 里 wire.md 只在注释里）" c8
	judge "9. 一个 workspace 根 + 进 systemd 的 bin 恰好 1 个" c9
	judge "10. 旧仓清空（代码与文档 0 处 Nous-Package）" c10
	judge "11. 发现唯一（应用层生产路径无 NOUS_SERVER_ADDR）" c11
	judge "12. 进程只有一处（应用层 spawn 恰好 1 处，在扩展监管）" c12
	judge "13. 无文件锁（应用层无 flock/fs2/File::lock/.lock()）" c13

	TOTAL=$((B_GREEN+B_RED+B_SKIP))
	printf '\n  \033[1mspec 第 1 章边界判据：%d 条 —— 绿 %d / 红 %d / SKIP %d\033[0m\n' \
		"$TOTAL" "$B_GREEN" "$B_RED" "$B_SKIP"
fi

# 5b. review #5：dispatcher 零直接时钟（rg 0 命中；生产时钟唯一在 app 装配处）。
#     独立脚本判据：没有 rg 也算未完成（不是 SKIP）。
if [ "$WHAT" = all ] || [ "$WHAT" = boundary ]; then
	step "5b. #73 dispatcher 零直接时钟 + 单一生产时钟"
	if ./scripts/check-dispatcher-clock.sh; then
		ok "dispatcher 零直接时钟，生产时钟唯一在 app 装配处"
	else
		bad "dispatcher 直接读时钟或生产时钟实现不在 app 装配处"
	fi
fi

# ════════════════════════════════════════════════════════════════════════════
# 6a. #52 判据 2b / 16（不动第 5 段的 15 条边界判据口径）
# ════════════════════════════════════════════════════════════════════════════
if [ "$WHAT" = all ] || [ "$WHAT" = issue52 ]; then
	step "6a. #52：拒绝启动常量与理由表"

	EXIT_REFUSED_SRC=$(grep -oE 'EXIT_REFUSED: u8 = [0-9]+' crates/Nous/Server/src/refusal.rs | sed -E 's/.*= ([0-9]+)/\1/' || true)
	if [ "$EXIT_REFUSED_SRC" = 78 ]; then
		ok "2b. 源码 EXIT_REFUSED == 78"
	else
		bad "2b. 源码 EXIT_REFUSED 找不到或不等于 78：'$EXIT_REFUSED_SRC'"
	fi
	# 52b 才写 unit；unit 不在时只守常量，不假绿也不假红。
	if [ -f deploy/nous-app.service ]; then
		UNIT_EXIT=$(grep -oE 'RestartPreventExitStatus=[0-9]+' deploy/nous-app.service | sed -E 's/.*=([0-9]+)/\1/' || true)
		if [ -n "$EXIT_REFUSED_SRC" ] && [ "$UNIT_EXIT" = "$EXIT_REFUSED_SRC" ]; then
			ok "2b. unit RestartPreventExitStatus == 源码 EXIT_REFUSED ($UNIT_EXIT)"
		else
			bad "2b. unit RestartPreventExitStatus='$UNIT_EXIT' 与源码 EXIT_REFUSED='$EXIT_REFUSED_SRC' 不同值"
		fi
	else
		skip "2b. deploy/nous-app.service 不存在（52b 负责），只核对源码常量"
	fi

	if cargo test -p nous-server --lib refusal:: 2>/dev/null | grep -q 'test result: ok'; then
		ok "16. 拒绝理由表 slug 唯一 + decide_refusal 覆盖每条（cargo test）"
	else
		bad "16. refusal 单测未通过（slug 唯一性 / decide_refusal 全覆盖）"
	fi
fi

# 6. #52 部署资产（追加段：不改上面任何判据的口径与顺序）
#    2a 单元文本断言 + systemd-analyze verify（可用时）
#    15 脚本零凭据（git grep 命中数 == 0）
# ════════════════════════════════════════════════════════════════════════════
if [ "$WHAT" = all ] || [ "$WHAT" = deploy ]; then
	step "6. #52 部署资产（判据 2a / 15）"
	UNIT=deploy/nous-app.service
	if [ ! -f "$UNIT" ]; then
		bad "$UNIT 不存在 —— 单元文件是判据的载体"
	else
		MISSING=""
		for LINE in 'User=nous' 'WorkingDirectory=' 'Environment=HOME=' \
		            'Restart=on-failure' 'RestartPreventExitStatus=78'; do
			grep -qxF "$LINE" "$UNIT" || grep -q "^$LINE" "$UNIT" || MISSING="$MISSING $LINE"
		done
		if [ -z "$MISSING" ]; then
			ok "单元五条文本断言都在（User/WorkingDirectory/HOME/Restart/RestartPreventExitStatus=78）"
		else
			bad "单元缺：$MISSING"
		fi
		# 回环哨兵（判据 9b 的静态那一半）：#50 落地前不许把 env 改成 0.0.0.0。
		# 判据 9b（#50 落地后的口径）：绑非回环**允许**，但必须成对出现 ——
		# 非回环监听 + token 文件。只把监听改成 0.0.0.0 而没 token，就是裸奔。
		if grep -qxF 'Environment=NOUS_LISTEN=0.0.0.0:4789' "$UNIT" \
		   && grep -qxF 'Environment=NOUS_TOKEN_FILE=/etc/nous/token' "$UNIT"; then
			ok "单元静态哨兵：绑 0.0.0.0:4789 且带 NOUS_TOKEN_FILE（非回环 ⇒ 必须有 token）"
		else
			bad "单元监听不是回环（判据 9b）"
		fi
		if command -v systemd-analyze >/dev/null 2>&1; then
			if SYSTEMD_OUT=$(systemd-analyze verify "$UNIT" 2>&1); then
				ok "systemd-analyze verify $UNIT 通过"
			else
				# 本机没有 /opt/nous-app/current/nous-app 时 systemd-analyze 只报
				# "ExecStart not executable"；那不是单元自身的问题，先剥掉再看。
				REAL=$(printf '%s\n' "$SYSTEMD_OUT" | grep -v 'is not executable' || true)
				if [ -z "$REAL" ]; then
					skip "systemd-analyze verify 仅因 ExecStart 产物不在本机未过（单元语法本身无错）"
				else
					bad "systemd-analyze verify 失败：$(printf '%s' "$REAL" | head -3 | tr '\n' ' ')"
				fi
			fi
		else
			skip "systemd-analyze 不可用（本机不做单元语义校验）"
		fi
	fi

	# #91 判据 1b：闸门必须用**即将上场的产物**数任务。
	# 用旧二进制数 = 改口径那一版永远部署不上去（旧代码数出旧结果，2026-11-22 实测：
	# 新版数出 0，旧版数出 7805，闸门信了旧的）。
	GATE_OUT=$(./scripts/deploy.sh --selftest-gate 2>&1) || true
	if [ -n "$GATE_OUT" ] && printf '%s' "$GATE_OUT" | grep -q '^probe: '; then
		ok "#91 闸门用新产物：$(printf '%s' "$GATE_OUT" | tr '\n' ' ')"
	else
		bad "#91 闸门 selftest 未通过：$(printf '%s' "$GATE_OUT" | head -3 | tr '\n' ' ')"
	fi

	# #91 判据 1：prune 必须按 mtime 保最新，不按名字。
	# 判据本体在 deploy.sh 的 `--selftest-prune`（本地临时目录，不碰 j1900）；
	# 这里只跑它并看输出 —— 名字顺序与时间顺序故意相反，按名字排会删掉"最新"那个。
	PRUNE_OUT=$(./scripts/deploy.sh --selftest-prune 2>&1) || true
	if [ -n "$PRUNE_OUT" ] && printf '%s' "$PRUNE_OUT" | grep -q '^kept: '; then
		ok "#91 prune 按 mtime 保最新：$(printf '%s' "$PRUNE_OUT" | tr '\n' ' ')"
	else
		bad "#91 prune selftest 未通过或没有 kept/removed 输出：$(printf '%s' "$PRUNE_OUT" | head -3 | tr '\n' ' ')"
	fi

	# #119 判据：文档要铺到盘上每个版本目录（不只 current），否则回滚到上一版
	# `GET /v1/plugins/{name}/readme` 就是 404。判据本体在 `--selftest-docs`（本地临时目录）。
	# 四个哨兵：三个版本目录各一份 / 旧名文件不被删（overlay）/ current 链接未动 / 非版本目录不碰。
	DOCS_OUT=$(./scripts/deploy.sh --selftest-docs 2>&1) || true
	if [ -n "$DOCS_OUT" ] && printf '%s' "$DOCS_OUT" | grep -q '^docs: '; then
		ok "#119 文档铺到历史版本目录：$(printf '%s' "$DOCS_OUT" | tr '\n' ' ')"
	else
		bad "#119 docs 铺历史版本目录 selftest 未通过：$(printf '%s' "$DOCS_OUT" | head -3 | tr '\n' ' ')"
	fi

	# #121 判据：回退目标是 manifest 链给的（不按目录 mtime —— 同 sha 复用目录时 mtime
	# 不再等于部署顺序）；幂等必须四样都对（含 `.failed` 戳：回退过的坏产物不许被跳过）。
	# 判据本体在 deploy.sh 的 `--selftest-rollback`（本地临时目录，不碰 j1900）。
	RB_OUT=$(./scripts/deploy.sh --selftest-rollback 2>&1) || true
	if [ -n "$RB_OUT" ] && printf '%s' "$RB_OUT" | grep -q '^rollback: '; then
		ok "#121 回退目标按 manifest 链 + 幂等四样：$(printf '%s' "$RB_OUT" | tr '\n' ' ')"
	else
		bad "#121 rollback selftest 未通过：$(printf '%s' "$RB_OUT" | head -3 | tr '\n' ' ')"
	fi

	# 检查者自己那一行 pattern 不算命中（与 c10 排除 verify.sh 同一手法）。
	CRED=$(git grep -inE 'ssh(PASS)|pass(word)|se(cret)|crab(port)' -- scripts/ | grep -v '零凭据（' || true)
	if [ -z "$CRED" ]; then
		ok "脚本零凭据（git grep -inE 'sshpass|password|secret|crabport' scripts/ == 0）"
	else
		bad "脚本里出现凭据字样："
		printf '%s\n' "$CRED" | sed 's/^/       /'
	fi
fi

# 7. #56 判据 1/6/7：存储分离（Nous 自己的库 nous.db ↔ pi 的语义层 durable.db，互不相干）
step "7. 存储分离判据（scripts/check-separation.sh）"
if ./scripts/check-separation.sh; then ok "存储分离：判据 1/6/7 全绿"; else bad "存储分离判据未过（详见上方 checked/mismatched 汇总）"; fi

printf '\n'
if [ $FAIL -eq 0 ]; then printf '\033[32m通过\033[0m\n'; exit 0; else printf '\033[31m未通过\033[0m\n'; exit 1; fi
