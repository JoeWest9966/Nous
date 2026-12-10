#!/usr/bin/env bash
# 第二个实例的隔离判据：deploy-box.sh 与 nous-box.service 不许碰生产那一份。
#
#   ./scripts/check-deploy-box.sh
#
# 两件事，都是「空扫不算绿」：
# 1. unit 里必须是 4799 / /opt/nous-app-box / /var/lib/nous-box / /etc/nous-box/token，
#    且**没有** 4789 / /opt/nous-app/current / /var/lib/nous/ / /etc/nous/token；
# 2. 部署脚本的**代码行**（注释不算）里不许出现生产那三个路径与 4789。
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1

CHECKED=0
MISMATCHED=0
ok() { printf '  \033[32m✓\033[0m %s\n' "$*"; CHECKED=$((CHECKED + 1)); }
bad() { printf '  \033[31m✗\033[0m %s\n' "$*"; CHECKED=$((CHECKED + 1)); MISMATCHED=$((MISMATCHED + 1)); }

UNIT=deploy/box-instance/nous-box.service
SCRIPT=scripts/deploy-box.sh

[ -f "$UNIT" ] || { bad "$UNIT 不存在"; printf '\nchecked=%d mismatched=%d\n' "$CHECKED" "$MISMATCHED"; exit 1; }
[ -f "$SCRIPT" ] || { bad "$SCRIPT 不存在"; printf '\nchecked=%d mismatched=%d\n' "$CHECKED" "$MISMATCHED"; exit 1; }

# ── 判据 1：unit 只认 box 实例的那套路径 ────────────────────────────────
for want in 'NOUS_LISTEN=0.0.0.0:4799' 'NOUS_DB=/var/lib/nous-box/nous.db' \
	'NOUS_DATA=/var/lib/nous-box/data' 'NOUS_TOKEN_FILE=/etc/nous-box/token' \
	'ExecStart=/opt/nous-app-box/current/nous-app'; do
	if grep -qxF "Environment=$want" "$UNIT" || grep -qxF "$want" "$UNIT"; then
		ok "unit 有 $want"
	else
		bad "unit 缺 $want"
	fi
done
# 生产那一份的路径与端口：出现就是两个实例会撞（前几条不拦，是因为它们可能是注释，
# 所以只扫非注释行）。
UNIT_CODE=$(grep -vE '^[[:space:]]*#' "$UNIT")
for never in '4789' '/opt/nous-app/current' '/var/lib/nous/' '/etc/nous/token'; do
	if printf '%s\n' "$UNIT_CODE" | grep -qF "$never"; then
		bad "unit 的非注释行出现了生产实例的 $never"
	else
		ok "unit 不碰 $never"
	fi
done

# ── 判据 2：脚本的代码行同样不碰 ────────────────────────────────────────
SCRIPT_CODE=$(grep -vE '^[[:space:]]*#' "$SCRIPT")
# 正向对照：脚本里必须有它自己的路径，否则「没出现生产路径」可能是文件读错了。
for want in '/opt/nous-app-box' '/var/lib/nous-box' '/etc/nous-box' '4799'; do
	if printf '%s\n' "$SCRIPT_CODE" | grep -qF "$want"; then
		ok "脚本有 $want"
	else
		bad "脚本缺 $want（对照是死的：判据可能在空扫）"
	fi
done
for never in '4789' '/opt/nous-app/current' '/var/lib/nous/' '/etc/nous/token'; do
	if printf '%s\n' "$SCRIPT_CODE" | grep -qF "$never"; then
		bad "脚本的代码行出现了生产实例的 $never："
		printf '%s\n' "$SCRIPT_CODE" | grep -nF "$never" | sed 's/^/       /'
	else
		ok "脚本不碰 $never"
	fi
done

printf '\nchecked=%d mismatched=%d\n' "$CHECKED" "$MISMATCHED"
[ "$MISMATCHED" -eq 0 ]
