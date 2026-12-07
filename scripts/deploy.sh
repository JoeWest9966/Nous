#!/usr/bin/env bash
# 部署 nous-app 到 j1900（issue #52）。
#
#   scripts/deploy.sh                     # 首次安装或升级（幂等）
#   scripts/deploy.sh --uninstall         # 只摘产物/服务，不动数据与 token
#   scripts/deploy.sh --purge --yes-i-mean-it   # 连数据一起删
#   scripts/deploy.sh --rotate-token      # 轮转 /etc/nous/token
#
# 三条硬边界：不碰 4790 / nous-panel / content；不 chown|chgrp /opt/*；脚本里不放凭据。
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1

HOST=${NOUS_DEPLOY_HOST:-deploy@j1900}
REMOTE_ROOT=/opt/nous-app
DATA_DIR=/var/lib/nous
TOKEN_PATH=/etc/nous/token
TOKEN_MODE=0640
UNIT_SRC=deploy/nous-app.service
UNIT_DST=/etc/systemd/system/nous-app.service
UNIT_NAME=nous-app
LISTEN_ADDR=0.0.0.0:4789
TARGET=x86_64-unknown-linux-musl
OLD_COUNT=2
HEALTH_TRIES=6
HEALTH_WAIT=5
BUILD_DIR=target/x86_64-unknown-linux-musl/release
# `NOUS_APP_BIN`：用现成产物，跳过编译。给「编译在开发机、部署在这台」的用法 ——
# 这台可能没有 musl-gcc，或者干脆不想为了一个静态二进制把整仓编一遍。
# 与 `check-desk.sh` 同名同义，别再发明第二个名字。
BIN_LOCAL=${NOUS_APP_BIN:-$BUILD_DIR/nous-app}
TS=$(date -u +%Y%m%dT%H%M%SZ)
MODE=deploy
PURGE_CONFIRM=0

usage() {
	cat <<'EOF'
用法：
  scripts/deploy.sh                          首次安装或升级（同 sha 幂等）
  scripts/deploy.sh --uninstall              停服务 + 摘 unit + 删 /opt/nous-app
  scripts/deploy.sh --purge --yes-i-mean-it  卸载后删 /var/lib/nous + /etc/nous/token
  scripts/deploy.sh --rotate-token           重建 /etc/nous/token（root:nous 0640）
  scripts/deploy.sh --docs-only              只同步插件 README（不重编译、不发版、不重启）
  scripts/deploy.sh --selftest-prune         prune 选择逻辑自测（本地临时目录，不碰远端）
  scripts/deploy.sh --selftest-gate          闸门用哪个产物自测（同上）
  scripts/deploy.sh --selftest-docs          文档铺到历史版本目录自测（同上）
  scripts/deploy.sh --selftest-rollback      回退目标 + 幂等判据自测（同上，不碰远端）
  scripts/deploy.sh --selftest-rollback      回退目标 + 幂等判据自测（同上，不碰远端）
EOF
}

die() { printf '✗ %s\n' "$*" >&2; exit 1; }
info() { printf '→ %s\n' "$*"; }

# 首次 SSH/sudo 失败时打印可复制的三行手工设置（D10）。
manual_setup() {
	cat >&2 <<'EOF'
手工设置（在 asus 上跑完再重跑 deploy.sh）：
ssh-keygen -t ed25519 -N ''
ssh-copy-id deploy@j1900
ssh j1900 "sudo useradd --system --home /srv/nous/deploy --shell /bin/bash deploy 2>/dev/null; sudo install -d -m 0755 /etc/sudoers.d; echo 'deploy ALL=(root) NOPASSWD: ALL' | sudo tee /etc/sudoers.d/nous-deploy >/dev/null; sudo chmod 0440 /etc/sudoers.d/nous-deploy"   # 注意 shell 必须是真 shell：nologin 会直接拒掉非交互 ssh
EOF
}

# ssh 把**多个参数**用空格拼成一条命令串发过去，内层引号全丢：
#   ssh host sudo -n -- sh -c 'set -e; echo hi'   →  远端跑的是 `sh -c set`（只 dump 环境）
# 所以这里自己拼一条命令：每个参数单引号包住，内部单引号按 POSIX 的 '\'' 转义。远端是 sh。
q_() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }
remote() {
	local cmd="" a
	for a in "$@"; do cmd="$cmd$(q_ "$a") "; done
	ssh -o BatchMode=yes "$HOST" "sudo -n -- $cmd"
}
rs() { remote "$@"; }
# 远端 stdout 收集（rsync 是本地进程，单独走 ssh）。
rs_out() { remote "$@"; }

require_local() {
	local c
	# 用现成产物时不需要本机有 cargo/musl-gcc，只留「搬过去 + 记账」要用的。
	if [ -n "${NOUS_APP_BIN:-}" ]; then
		for c in ssh sha256sum cut date mktemp jq python3 file; do
			command -v "$c" >/dev/null 2>&1 || die "本机缺 $c"
		done
		[ -f "$UNIT_SRC" ] || die "缺 $UNIT_SRC"
		return 0
	fi
	for c in ssh cargo sha256sum cut date mktemp jq python3; do
		command -v "$c" >/dev/null 2>&1 || die "本机缺 $c"
	done
	[ -f "$UNIT_SRC" ] || die "缺 $UNIT_SRC"
}

preflight_remote() {
	local out rc=0
	out=$(rs true 2>&1) || rc=$?
	if [ $rc -ne 0 ]; then
		printf '%s\n' "$out" >&2
		manual_setup
		die "SSH/sudo 不通（$HOST）；上面三行是可直接复制的手工设置"
	fi
	# 前置检查：命令、磁盘余量；不碰 nous-panel / 4790 / content。
	out=$(rs sh -c 'set -e; for c in systemctl rsync install ln mv cp rm curl grep sed awk stat chown chmod od jq; do command -v "$c" >/dev/null 2>&1 || { echo "missing:$c"; exit 1; }; done; df -P /opt /var/lib 2>/dev/null | awk "NR>1 && \$5+0 > 90 {print \"disk-full:\" \$6; exit 1}"' 2>&1) || rc=$?
	[ $rc -eq 0 ] && [ -z "$out" ] || die "j1900 前置检查失败：$out"
}

unit_sha() { sha256sum "$UNIT_SRC" | awk '{print $1}'; }

# ── 下面四段是「字符串生成器」：远端跑的和 `--selftest-rollback` 在本地临时目录上跑的
#    是**同一个字符串**（与 `prune_command` / `docs_fanout_command` 同一路数）。
#    这样自测断言的是真代码，不是复制粘贴的另一份。

# 切链：先写 `current.tmp` 再 `mv -Tf`（原子替换；直接 ln -sfn 有半秒窗口暴露半成品）。
# 走位置参数（`sh -c "<这份脚本>" _ <root> <target>`）：路径里带引号/空格也不会拼错，
# 也不再需要把值先 q_ 一遍嵌进字符串里。
switch_current_command() {
	cat <<'EOS'
set -e
root=$1; target=$2
ln -sfn "$target" "$root/current.tmp"
mv -Tf "$root/current.tmp" "$root/current"
EOS
}

# 回退目标是**哪一版**：按 manifest 链读，不按目录 mtime（#121 判据 ①）。
# 目录 mtime 只在「真是这次装上去的」时才是部署顺序：同 sha 重部署时 `install -d`
# 复用的是已存在的旧目录，mtime 不动 —— 那时按 mtime 取「第二个」可能取到刚失败的
# 那一版本身（j1900 2026-12-01 实测：回退把 current 指回了刚红的那一版，幂等检查随后
# 因为「current 的目录名 == 本次 BIN_NAME」认定「已部署」，exit 0，实际线上是坏产物）。
#
# manifest 是部署顺序的唯一记账：失败那次的 manifest 写于 install **之前**，它的
# `binary_sha8` 是新产物、`predecessor` 指向上一份 manifest —— 上一份的 `binary_sha8`
# + `target` 就是「该回去的那一版」。没有 manifest（首次升级/手工现场）才退回 mtime 的第二个。
prev_version_command() {
	cat <<'EOS'
set -e
root=$1; backups=$2
newest=$(ls -1t "$backups"/nous-*.json 2>/dev/null | head -1 || true)
if [ -n "$newest" ]; then
  prev=$(jq -r '.predecessor // "null"' "$newest" 2>/dev/null || echo null)
  if [ "$prev" != null ] && [ -f "$backups/$prev" ]; then
    sha=$(jq -r '.binary_sha8' "$backups/$prev"); tgt=$(jq -r '.target' "$backups/$prev")
    d="$root/nous-app-$sha-$tgt"
    if [ -d "$d" ]; then printf '%s\n' "$d"; exit 0; fi
  fi
fi
ls -1dt "$root"/nous-app-*/ 2>/dev/null | sed 's#/$##' | sed -n '2p'
EOS
}

# 幂等判据（#121 判据 ②）：四样都对才算「已经部署过」——
#   current 指向本次 BIN_NAME 的**那个目录** / 目录里有可执行产物 / 没有 .failed 标记 /
#   unit 文件与本地源码逐字节一致。输出 `yes` / `no`（调用方只认这两个词）。
# 原来只比「current 的目录名」和 unit 两样：目录名可以相同而内容是上一版（同 sha 复用目录），
# 于是「exit 0 同 sha 幂等」但线上不是这东西。
# `.failed`：回退时给失败的那版目录留戳，同 sha 再来一次时不许被当成「已部署」。
idempotent_command() {
	cat <<'EOS'
set -e
root=$1; name=$2; want_unit=$3; unit_dst=$4
cur=$(readlink "$root/current" 2>/dev/null || true)
[ "$cur" = "$root/$name" ] || { echo no; exit 0; }
[ -x "$root/$name/nous-app" ] || { echo no; exit 0; }
if [ -e "$root/$name/.failed" ]; then echo no; exit 0; fi
r=$(sha256sum "$unit_dst" 2>/dev/null | awk '{print $1}')
if [ "$r" = "$want_unit" ]; then echo yes; else echo no; fi
EOS
}

# 失败戳：谁红就在谁的版本目录里留一行（回退之后同 sha 重跑必须重新装、不许幂等跳过）。
mark_failed_command() { printf 'install -d -m 0755 "$1" && : > "$1/.failed"' >/dev/null; cat <<'EOS'
set -e
install -d -m 0755 "$1" && : > "$1/.failed"
EOS
}
clear_failed_command() { cat <<'EOS'
rm -f "$1/.failed"
EOS
}

build_binary() {
	if [ -n "${NOUS_APP_BIN:-}" ]; then
		# 现成产物也要过同一道闸：静态链接、ELF、能跑。不然「部署成功」其实是
		# 把一个要 .so 的二进制塞进了没有那个 .so 的机器。
		local info_out
		[ -x "$BIN_LOCAL" ] || die "NOUS_APP_BIN 不可执行：$BIN_LOCAL"
		info_out=$(file -b "$BIN_LOCAL" 2>/dev/null || true)
		case "$info_out" in
		*ELF*) : ;;
		*) die "NOUS_APP_BIN 不是 ELF：$BIN_LOCAL（$info_out）" ;;
		esac
		case "$info_out" in
		*statically\ linked*|*static-pie*) : ;;
		*) die "NOUS_APP_BIN 不是静态链接：$info_out（j1900 上没有 glibc 运行时）" ;;
		esac
		BIN_SHA=$(sha256sum "$BIN_LOCAL" | cut -c1-8)
		BIN_NAME="nous-app-$BIN_SHA-$TARGET"
		info "用现成产物 $BIN_LOCAL（跳过编译）→ $BIN_NAME"
		return 0
	fi
	info "编译 musl 静态产物（$TARGET）"
	# 要装的是 $TARGET 的 std，不是 `rustc -vV` 里那串 commit 哈希
	# （原来从 `rustc -vV` split 出 `want`，拿到的是 "58cf8f9c3 2026-10-13)\nbinary: rustc…"，
	#  于是每次部署都被自己的守卫挡死，一行都没跑出去）。
	if ! rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
		die "本机缺 rust target $TARGET：rustup target add $TARGET"
	fi
	command -v musl-gcc >/dev/null 2>&1 || die "本机缺 musl-tools（musl-gcc）"
	cargo build --release --target "$TARGET" -p nous-server --bin nous-app || die "编译失败"
	[ -x "$BIN_LOCAL" ] || die "产物不存在：$BIN_LOCAL"
	BIN_SHA=$(sha256sum "$BIN_LOCAL" | cut -c1-8)
	BIN_NAME="nous-app-$BIN_SHA-$TARGET"
	info "产物 $BIN_NAME"
}

# 远端库状态。票面 D9：首次/升级只按 nous.db 分叉，不按产物分叉。
remote_state() {
	local out rc=0
	# #179：多库后「库在不在」看清单 / `databases/default/`，同时兼容升级前的旧单库 `/var/lib/nous/nous.db`。
	out=$(rs sh -c '{ test -e /var/lib/nous/nous.db || test -e /var/lib/nous/databases/manifest.json || test -e /var/lib/nous/databases/default/nous.db; } && echo db=yes || echo db=no; test -L /opt/nous-app/current && echo current=yes || echo current=no' 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "读远端状态失败：$out"
	DB_PRESENT=$(printf '%s\n' "$out" | sed -n 's/^db=//p')
	CURRENT_PRESENT=$(printf '%s\n' "$out" | sed -n 's/^current=//p')
	if [ "$DB_PRESENT" = yes ]; then
		FIRST_RUN=0
	elif [ "$CURRENT_PRESENT" = yes ]; then
		die "库文件不在但 current 在：不猜首次，人工对账后再部署"
	else
		FIRST_RUN=1
	fi
}

local_checks() {
	bash -n scripts/deploy.sh || die "deploy.sh 语法错"
	# 判据 9b 的新口径（#50 落地后）：绑非回环是**允许**的，但必须成对出现
	# ——`NOUS_LISTEN` 非回环 + `NOUS_TOKEN_FILE` 指向 token；缺一个就拒绝部署，
	# 别等到进程起来 `refuse: no-token-on-non-loopback` 才发现。
	grep -qxF "Environment=NOUS_LISTEN=$LISTEN_ADDR" "$UNIT_SRC" || die "unit 的 NOUS_LISTEN 不是 $LISTEN_ADDR（判据 9b）"
	case "$LISTEN_ADDR" in
	127.0.0.1:*|localhost:*) : ;;
	*) grep -qxF 'Environment=NOUS_TOKEN_FILE=/etc/nous/token' "$UNIT_SRC" \
		|| die "unit 绑了非回环却没有 NOUS_TOKEN_FILE（判据 9b：裸奔不许部署）" ;;
	esac
}

# 票面契约：--check 固定两行 quick_check=ok / schema=<n>。
parse_check() {
	local text=$1
	CHECK_OK=0; CHECK_SCHEMA=""
	CHECK_OK=$(printf '%s\n' "$text" | sed -n 's/^quick_check=//p' | head -1)
	CHECK_SCHEMA=$(printf '%s\n' "$text" | sed -n 's/^schema=//p' | head -1)
	[ "$CHECK_OK" = ok ] || return 1
	printf '%s' "$CHECK_SCHEMA" | grep -qE '^[0-9]+$' || return 1
}

ensure_dirs_and_token() {
	local out rc=0
	# 首次：只建 /srv/nous/work、/var/lib/nous、/etc/nous 和 token；
	# 不建 backups/、不提前建 nous.db（应用首次启动自己建）、不 chown/chgrp /opt/*。
	out=$(rs sh -c 'set -e
# 服务用户由部署脚本负责（unit 写死 User=nous）。缺了就在这里建，幂等。
getent group nous >/dev/null || groupadd --system nous
getent passwd nous >/dev/null || useradd --system --gid nous --home /srv/nous/work --shell /usr/sbin/nologin nous
install -d -m 0750 -o nous -g nous /srv/nous/work
install -d -m 0750 -o nous -g nous /var/lib/nous
install -d -m 0750 -o nous -g nous /var/lib/nous/data
install -d -m 0755 /etc/nous
if [ ! -e /etc/nous/token ]; then
  umask 0027
  od -An -N32 -tx1 /dev/urandom | tr -d " \n" | cut -c1-43 > /etc/nous/token
  chown root:nous /etc/nous/token
  chmod 0640 /etc/nous/token
fi
install -d -m 0755 /opt/nous-app' 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "建目录/token 失败：$out"
}

# 按库整库备份：backups/nous-<ts>/<dbId>/… + backups/nous-<ts>.json（#179）。
# 每库覆盖 nous.db + nous-plugins.db + archives/ + resources/（+ credentials.json），
# manifest 记每库 sha8 / 字节数。
backup_and_manifest() {
	local ts=$1 bin=$2 base backupdir manifest tmp_check out rc=0
	base=/var/lib/nous/backups
	backupdir=$base/nous-$ts
	manifest=$base/nous-$ts.json
	out=$(rs sh -c "set -e; install -d -m 0750 -o nous -g nous '$base'" 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "建备份目录失败：$out"

	# `--backup-all` 按清单逐库备份，stdout 逐行回库 id（迁移前旧单库也兜底成 default）。
	local ids
	ids=$(rs_out sh -c "NOUS_DB='$DATA_DIR/nous.db' '$bin' --backup-all '$backupdir'" 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "整库备份失败：$ids"
	[ -n "$ids" ] || die "备份未产出任何库（清单为空？$DATA_DIR/databases/manifest.json）"

	# 每库跑 `--check`（durable）；parse_check 认 durable 的 quick_check=ok + schema=<n>。
	local id CHECK_TEXT dbs_json="[]" dbytes pbytes dsha psha schema_version=""
	while IFS= read -r id; do
		[ -n "$id" ] || continue
		CHECK_TEXT=$(rs_out sh -c "NOUS_DB='$DATA_DIR/nous.db' '$bin' --check '$backupdir/$id/nous.db'" 2>&1) || rc=$?
		[ $rc -eq 0 ] || die "库 $id --check 失败：$CHECK_TEXT"
		parse_check "$CHECK_TEXT" || die "库 $id --check 输出不可解析：$CHECK_TEXT"
		[ -n "$schema_version" ] || schema_version=$CHECK_SCHEMA
		dbytes=$(rs_out stat -c %s "$backupdir/$id/nous.db" 2>/dev/null || echo 0)
		pbytes=$(rs_out stat -c %s "$backupdir/$id/nous-plugins.db" 2>/dev/null || echo 0)
		dsha=$(rs_out sh -c "sha256sum '$backupdir/$id/nous.db' 2>/dev/null | cut -c1-8" || true)
		psha=$(rs_out sh -c "sha256sum '$backupdir/$id/nous-plugins.db' 2>/dev/null | cut -c1-8" || true)
		dbs_json=$(printf '%s' "$dbs_json" | jq \
			--arg id "$id" --argjson db "$dbytes" --arg dsha "$dsha" \
			--argjson pb "$pbytes" --arg psha "$psha" \
			'. + [{id:$id,durable_bytes:$db,durable_sha8:$dsha,plugins_bytes:$pb,plugins_sha8:$psha}]')
	done <<EOF
$ids
EOF

	local usha predecessor
	usha=$(unit_sha)
	PREV_MANIFEST=$(rs_out sh -c 'ls -1t /var/lib/nous/backups/nous-*.json 2>/dev/null | head -1' 2>/dev/null || true)
	predecessor=${PREV_MANIFEST##*/}
	[ -n "$predecessor" ] || predecessor=null
	tmp_check=$(mktemp)
	jq -n \
		--arg binary_sha8 "$BIN_SHA" \
		--arg target "$TARGET" \
		--argjson schema_version "${schema_version:-0}" \
		--arg unit_sha256 "$usha" \
		--arg deployed_at "$(date -u +%FT%TZ)" \
		--arg predecessor "$predecessor" \
		--argjson databases "$dbs_json" \
		'{binary_sha8:$binary_sha8,target:$target,schema_version:$schema_version,unit_sha256:$unit_sha256,deployed_at:$deployed_at,predecessor:$predecessor,databases:$databases}' >"$tmp_check"
	out=$(rs sh -c "cat > '$manifest.tmp' && chmod 0640 '$manifest.tmp' && mv -f '$manifest.tmp' '$manifest'" <"$tmp_check" 2>&1) || rc=$?
	rm -f "$tmp_check"
	[ $rc -eq 0 ] || die "写 manifest 失败：$out"
	MANIFEST_PATH=$manifest
	BACKUP_DIR=$base
}

# 闸门用哪个二进制：新产物优先，其次 current（卸载过/上传失败时）。两者都没有 → 空（跳过闸门）。
gate_probe() {
	local new=$1 old=$2
	if [ -n "$new" ] && [ -e "$new" ]; then printf '%s' "$new"
	elif [ -n "$old" ] && [ -e "$old" ]; then printf '%s' "$old"
	fi
}

# #91 判据 1b：新产物在 → 必须用新的（不是 current）。
selftest_gate() {
	local tmp rc=0 probe
	tmp=$(mktemp -d) || return 1
	mkdir -p "$tmp/new" "$tmp/old"
	touch "$tmp/new/nous-app" "$tmp/old/nous-app"

	probe=$(gate_probe "$tmp/new/nous-app" "$tmp/old/nous-app")
	[ "$probe" = "$tmp/new/nous-app" ] || { printf '\n✗ 新产物在时闸门却用了 %s\n' "$probe" >&2; rc=1; }

	rm -f "$tmp/new/nous-app"
	probe=$(gate_probe "$tmp/new/nous-app" "$tmp/old/nous-app")
	[ "$probe" = "$tmp/old/nous-app" ] || { printf '\n✗ 新产物缺时闸门应退回 current，实得 %s\n' "$probe" >&2; rc=1; }

	rm -f "$tmp/old/nous-app"
	probe=$(gate_probe "$tmp/new/nous-app" "$tmp/old/nous-app")
	[ -z "$probe" ] || { printf '\n✗ 两个都不在时应跳过闸门，实得 %s\n' "$probe" >&2; rc=1; }

	rm -rf "$tmp"
	[ $rc -eq 0 ] && printf 'probe: 新产物优先 / 缺则 current / 都没有则跳过\n'
	return $rc
}

# 保留**最新** $3 个（按 mtime），删其余。选择逻辑只有这一份：远端 prune 与本地
# `--selftest-prune` 跑的是同一个字符串（#91：上一版按目录名 `sort -r`，刚装好的
# 新目录字典序最大时会被自己删掉，上一版还跟着陪葬）。
prune_command() {
	local dir=$1 pattern=$2 keep=$3
	# `ls -1dt` = 按 mtime 新→旧；`tail -n +N` 从第 N 个开始 = 只留前 keep 个。
	printf 'set -e; ls -1dt %s/%s 2>/dev/null | tail -n +%s | while IFS= read -r p; do rm -rf -- "$p"; done' \
		"$dir" "$pattern" "$((keep + 1))"
}

prune_keep_two() {
	local dir=$1 pattern=$2 out rc=0
	out=$(rs sh -c "$(prune_command "$dir" "$pattern" 2)" 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "prune $dir/$pattern 失败：$out"
}

# #91 判据 1：prune 的选择逻辑对「名字顺序 ≠ 时间顺序」必须保最新。
# 四个版本目录 + 一个非匹配文件 + 一个非匹配目录；保 2 个。
# 期望：留下 mtime 最新的两个（04e43eb8 / acb57535），删掉 7a461960 / b75daf6a；
# 按名字排（旧实现）会留下 acb57535 / b75daf6a、删掉 04e43eb8 —— 正好红。
selftest_prune() {
	local tmp rc=0
	tmp=$(mktemp -d) || return 1
	mkdir -p "$tmp/nous-app-7a461960" "$tmp/nous-app-b75daf6a" \
		"$tmp/nous-app-acb57535" "$tmp/nous-app-04e43eb8" "$tmp/other-dir"
	touch "$tmp/nous-app.service.20260101T000000Z"
	# mtime：7a461960 最旧 → 04e43eb8 最新（与名字顺序故意相反）
	touch -t 202601010101 "$tmp/nous-app-7a461960"
	touch -t 202601020202 "$tmp/nous-app-b75daf6a"
	touch -t 202601030303 "$tmp/nous-app-acb57535"
	touch -t 202601040404 "$tmp/nous-app-04e43eb8"

	sh -c "$(prune_command "$tmp" 'nous-app-*' 2)" || rc=1
	local kept removed
	kept=$(ls -1d "$tmp"/nous-app-* 2>/dev/null | xargs -r -n1 basename | sort | tr '\n' ' ')
	removed=$(ls -1d "$tmp"/nous-app-* 2>/dev/null | wc -l)

	if [ "$kept" != "nous-app-04e43eb8 nous-app-acb57535 " ] || [ "$removed" -ne 2 ]; then
		printf '\n✗ prune 选择错了：期望留下 nous-app-04e43eb8 / nous-app-acb57535，实得「%s」（%s 个）\n' "$kept" "$removed" >&2
		rc=1
	fi
	if [ ! -d "$tmp/other-dir" ] || [ ! -f "$tmp/nous-app.service.20260101T000000Z" ]; then
		printf '\n✗ prune 删到了非匹配项（other-dir 或 service 快照不见了）\n' >&2
		rc=1
	fi
	rm -rf "$tmp"
	if [ $rc -eq 0 ]; then
		printf 'kept: nous-app-04e43eb8 nous-app-acb57535\nremoved: nous-app-7a461960 nous-app-b75daf6a\n'
	fi
	return $rc
}

# #119：把 staging 里那份 `plugins/` 铺到 `$root` 下**每个**版本目录的 `docs/plugins/`。
# 三条边界（票面写死）：
#   ① 只铺盘上已有的版本目录（`ls -1d nous-app-*/`）—— 不建新目录、不靠版本表。
#   ② overlay 而非替换：不先 `rm -rf docs/plugins`，老 build 认的旧名文件留着
#      （回滚场景宁多勿缺）。只救旧 build 认识的模块，新名字在旧 build 上仍 404 是预期。
#   ③ 不碰 `current`：它是个链接，铺完照样指着原来那个目录。
# 只铺不清理（多出来的不删），重复跑幂等。与 `prune_command` 同一路数：
# 远端跑的和 `--selftest-docs` 跑的是同一个字符串，只差两个变量。
# 逐目录容错（`|| printf docs-warn` 而非整条 set -e 死掉）：历史目录只读/异常时
# 不能让一次 `--docs-only` 把 current 拖红，但必须出声 —— 静默跳过 = 判据空转。
docs_fanout_command() {
	local root=$1 src=$2
	printf 'for d in %s/nous-app-*/; do [ -d "$d" ] || continue; { install -d "${d}docs/plugins" && cp -a %s/. "${d}docs/plugins/"; } || printf "docs-warn: %%s\\n" "$d" >&2; done' \
		"$root" "$src"
}

# #121：回退目标 + 幂等判据自测（本地临时目录，不碰远端）。
# 两个现场都是 j1900 2026-12-01 那次真事儿的形状：
#   ① 同 sha 重部署 → `install -d` 复用旧目录、mtime 不动 → 目录 mtime 顺序 ≠ 部署顺序。
#      按 mtime 取「第二个」会取到刚红的那一版自己；按 manifest 链取才是上一版。
#   ② 回退之后，失败那版目录还在盘上（同 sha 同名）：下一次同 sha 部署不许被幂等判据跳过。
selftest_rollback() {
	local tmp rc=0 root backups unit_dst got
	# jq 缺了就只能退回 mtime 判定 —— 那正是这条判据要防的东西。缺依赖就明说，
	# 不许静默降级（判据空转 = 绿）。deploy.sh 的两条主路径本来也都 require jq。
	command -v jq >/dev/null 2>&1 || { printf '\n✗ 自测需要 jq（判 reads manifest 链）；缺 jq 时回退目标会退回 mtime\n' >&2; return 1; }
	tmp=$(mktemp -d) || return 1
	root=$tmp/opt-nous-app
	backups=$tmp/backups
	unit_dst=$tmp/nous-app.service
	mkdir -p "$root/nous-app-aaaa1111-x86_64-unknown-linux-musl" \
		"$root/nous-app-bbbb2222-x86_64-unknown-linux-musl" \
		"$root/nous-app-cccc3333-x86_64-unknown-linux-musl" "$backups"

	# 三个版本目录的 mtime **故意与部署顺序相反**：cccc3333 最新（就是这次要装的），
	# aaaa1111 最旧。按 mtime 取「第二个」会拿到 bbbb2222 —— 只有当 bbbb2222 真是
	# 上一版时才对；下面 manifest 链说上一版是 aaaa1111（bbbb2222 是更早的、已被回退跳过的一版）。
	touch -t 202601010101 "$root/nous-app-aaaa1111-x86_64-unknown-linux-musl"
	touch -t 202601020202 "$root/nous-app-bbbb2222-x86_64-unknown-linux-musl"
	touch -t 202601030303 "$root/nous-app-cccc3333-x86_64-unknown-linux-musl"
	for d in "$root"/nous-app-*; do : >"$d/nous-app"; chmod +x "$d/nous-app"; done
	ln -sfn "$root/nous-app-cccc3333-x86_64-unknown-linux-musl" "$root/current"

	# manifest 链：c(本次，失败) → predecessor=b（上一版是 a，b 指向 a）
	# 特意让 predecessor 指向 a，而 mtime 第二新是 b —— 两者分叉，正是要断言的地方。
	printf '{"binary_sha8":"aaaa1111","target":"x86_64-unknown-linux-musl","predecessor":null}\n' >"$backups/nous-20260101T000000Z.json"
	printf '{"binary_sha8":"bbbb2222","target":"x86_64-unknown-linux-musl","predecessor":"nous-20260101T000000Z.json"}\n' >"$backups/nous-20260102T000000Z.json"
	printf '{"binary_sha8":"cccc3333","target":"x86_64-unknown-linux-musl","predecessor":"nous-20260101T000000Z.json"}\n' >"$backups/nous-20260103T000000Z.json"
	# 三份 manifest 的 mtime 显式钉成**过去的**、递增的三个时刻：`printf` 出来的三份会在
	# 同一秒里，`ls -1t` 的「最新」就成了不确定的（第一版自测就是这么跳的 —— 谁最后写谁新，
	# 再被 touch 成过去的时间反而最旧）。自测不能依赖墙钟。
	touch -t 202501010101 "$backups/nous-20260101T000000Z.json"
	touch -t 202501020202 "$backups/nous-20260102T000000Z.json"
	touch -t 202501030303 "$backups/nous-20260103T000000Z.json"

	# ① 回退目标 = manifest 链给的 aaaa1111（不是 mtime 第二新的 bbbb2222）。
	got=$(sh -c "$(prev_version_command)" _ "$root" "$backups" 2>/dev/null || true)
	if [ "${got##*/}" != "nous-app-aaaa1111-x86_64-unknown-linux-musl" ]; then
		printf '\n✗ 回退目标错了：期望 nous-app-aaaa1111-…（manifest 链），实得「%s」（mtime 会给出 bbbb2222）\n' "$got" >&2
		rc=1
	fi

	# ② 切链：current 指到 aaaa1111，且 current 是**指向目录**的链接（不是裸文件）。
	sh -c "$(switch_current_command)" _ "$root" "$root/nous-app-aaaa1111-x86_64-unknown-linux-musl" || rc=1
	[ "$(readlink "$root/current")" = "$root/nous-app-aaaa1111-x86_64-unknown-linux-musl" ] \
		|| { printf '\n✗ 回退后 current 没指到上一版（→ %s）\n' "$(readlink "$root/current")" >&2; rc=1; }
	[ -d "$root/current" ] || { printf '\n✗ current 不是指向目录的链接（ExecStart 会 203/EXEC）\n' >&2; rc=1; }

	# ③ 幂等判据的四个面。unit 文件先写好再算 sha：判定比对的是**盘上**那份 unit。
	printf 'unit-v1\n' >"$unit_dst"
	local usha
	usha=$(sha256sum "$unit_dst" | awk '{print $1}')
	# (a) 同 sha 再部署：current 已指到 cccc3333、unit 一致、没有失败戳 → yes
	ln -sfn "$root/nous-app-cccc3333-x86_64-unknown-linux-musl" "$root/current"
	check_idem() { sh -c "$(idempotent_command)" _ "$root" "$1" "$2" "$unit_dst" 2>/dev/null || true; }
	if [ "$(check_idem nous-app-cccc3333-x86_64-unknown-linux-musl "$usha")" != yes ]; then
		printf '\n✗ 幂等判据：同 sha + unit 一致 + 无失败戳应为 yes\n' >&2
		rc=1
	fi
	# (b) 回退给失败目录留戳之后，同 sha 再来一次必须是 no（不许「幂等」跳过坏产物）。
	sh -c "$(mark_failed_command)" _ "$root/nous-app-cccc3333-x86_64-unknown-linux-musl" || rc=1
	if [ "$(check_idem nous-app-cccc3333-x86_64-unknown-linux-musl "$usha")" != no ]; then
		printf '\n✗ 幂等判据：有 .failed 戳却仍判「已部署」（同 sha 会跳过坏产物）\n' >&2
		rc=1
	fi
	# (c) 戳清掉 → 回到 yes（幂等不能永久锁死：修好后同 sha 必须能收尾）。
	sh -c "$(clear_failed_command)" _ "$root/nous-app-cccc3333-x86_64-unknown-linux-musl" || rc=1
	if [ "$(check_idem nous-app-cccc3333-x86_64-unknown-linux-musl "$usha")" != yes ]; then
		printf '\n✗ 幂等判据：清掉 .failed 后应为 yes\n' >&2
		rc=1
	fi
	# (d) unit 变了 → no（只改 unit 不许被当成「已部署」）。
	printf 'unit-v2\n' >"$unit_dst"
	if [ "$(check_idem nous-app-cccc3333-x86_64-unknown-linux-musl "$usha")" != no ]; then
		printf '\n✗ 幂等判据：unit 已变却仍判「已部署」（改了 unit 会被静默跳过）\n' >&2
		rc=1
	fi
	# (e) current 指向别的目录 → no（目录名不同不再靠「名字相等」蒙对）。
	ln -sfn "$root/nous-app-bbbb2222-x86_64-unknown-linux-musl" "$root/current"
	if [ "$(check_idem nous-app-cccc3333-x86_64-unknown-linux-musl "$usha")" != no ]; then
		printf '\n✗ 幂等判据：current 指着别的目录却判「已部署」\n' >&2
		rc=1
	fi

	rm -rf "$tmp"
	if [ $rc -eq 0 ]; then
		printf 'rollback: 目标取 manifest 链（%s）/ current 切到上一版 / 幂等四样（含 .failed 戳）\n' "aaaa1111"
	fi
	return $rc
}

# #119：文档要铺到盘上**每个**版本目录，不只是 current —— 否则回滚到上一版，
# `GET /v1/plugins/{name}/readme` 就是 404（上一版的 docs 是它部署时的旧版，或者干脆没有）。
# 判据：三个版本目录各拿到一份、旧名文件不被删（overlay 而非替换）、
# 版本目录里的别的东西与 `current` 链接一个字节不动、非版本目录不碰、跑两次幂等。
selftest_docs() {
	local tmp rc=0 root src d f
	tmp=$(mktemp -d) || return 1
	root=$tmp/opt-nous-app
	src=$tmp/nous-docs/plugins
	mkdir -p "$root/nous-app-aaaa1111/docs/plugins" "$root/nous-app-bbbb2222" \
		"$root/nous-app-cccc3333" "$root/other-dir" "$src"
	# 上一版部署时留下的旧文档：其中 `Legacy_Name.md` 是**改名前的旧名**，新文档集里没有。
	: >"$root/nous-app-aaaa1111/docs/plugins/Legacy_Name.md"
	: >"$root/nous-app-aaaa1111/docs/plugins/Env.md"
	: >"$root/nous-app-aaaa1111/README.stale"
	: >"$root/nous-app-cccc3333/nous-app"
	ln -sfn "$root/nous-app-cccc3333" "$root/current"
	: >"$src/Env.md"
	: >"$src/Presets.md"

	# 跑两次：第二次必须同样成功且不改结论（幂等，不重编译也能反复 --docs-only）。
	sh -c "$(docs_fanout_command "$root" "$src")" || rc=1
	sh -c "$(docs_fanout_command "$root" "$src")" || rc=1
	[ $rc -eq 0 ] || printf '\n✗ 铺文档命令执行失败（连跑两次，第二次必须也成功）\n' >&2
	# 容错不能变成静默：上面三目录都应该铺成功，一个 docs-warn 都不该出现。
	# 断言打命中行（判据规矩：不用 grep -c）—— 收集 warn 原文并打印，失败时能看见是哪个目录。
	local warns
	warns=$(sh -c "$(docs_fanout_command "$root" "$src")" 2>&1 | grep 'docs-warn:' || true)
	[ -z "$warns" ] || {
		printf '\n✗ 铺文档报了 docs-warn（应全部成功），命中行：\n%s\n' "$warns" >&2
		rc=1
	}

	for d in "$root"/nous-app-aaaa1111 "$root"/nous-app-bbbb2222 "$root"/nous-app-cccc3333; do
		for f in Env.md Presets.md; do
			[ -f "$d/docs/plugins/$f" ] || { printf '\n✗ %s 缺 docs/plugins/%s\n' "${d##*/}" "$f" >&2; rc=1; }
		done
	done

	# overlay：旧名文件不能被删 —— 回滚到老 build 时它的白名单里还是这个名字。
	[ -f "$root/nous-app-aaaa1111/docs/plugins/Legacy_Name.md" ] \
		|| { printf '\n✗ 铺文档删掉了旧名 Legacy_Name.md（应是 overlay，不是替换）\n' >&2; rc=1; }
	# 只铺不清理：版本目录里的别的东西一个字节不动。
	[ -f "$root/nous-app-aaaa1111/README.stale" ] && [ -f "$root/nous-app-cccc3333/nous-app" ] \
		|| { printf '\n✗ 铺文档动了版本目录里的非文档文件\n' >&2; rc=1; }
	# 不影响 current：链接还是原来那个。
	[ "$(readlink "$root/current")" = "$root/nous-app-cccc3333" ] \
		|| { printf '\n✗ current 链接被改了（→ %s）\n' "$(readlink "$root/current")" >&2; rc=1; }
	# 非版本目录不碰。
	[ ! -e "$root/other-dir/docs" ] \
		|| { printf '\n✗ 给非版本目录 other-dir 也铺了文档\n' >&2; rc=1; }

	rm -rf "$tmp"
	if [ $rc -eq 0 ]; then
		printf 'docs: 3 个版本目录各一份 docs/plugins/（overlay，旧名保留，current 未动）\n'
	fi
	return $rc
}

install_unit_and_link() {
	local ts=$1 out rc=0
	out=$(rs sh -c "set -e
chmod 0644 /tmp/nous-app.service.new
mv -f /tmp/nous-app.service.new '$UNIT_DST'
cp '$UNIT_DST' '$REMOTE_ROOT/nous-app.service.$ts'
ln -sfn '$REMOTE_ROOT/$BIN_NAME' '$REMOTE_ROOT/current.tmp'
mv -Tf '$REMOTE_ROOT/current.tmp' '$REMOTE_ROOT/current'
systemctl daemon-reload
systemctl enable nous-app >/dev/null 2>&1 || true
systemctl start nous-app" 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "装 unit/切链/启动失败：$out"
}

health_check() {
	local i code build text
	for i in $(seq 1 "$HEALTH_TRIES"); do
		sleep "$HEALTH_WAIT"
		# `#50` 落地后 `/v1/*` 全在认证后面：不带 token 的健康检查是**必然假红**
		# （curl -f 遇 401 直接失败，连 json 都拿不到，看起来像服务没起来）。
		text=$(rs_out sh -c "tok=\$(cat '$TOKEN_PATH' 2>/dev/null || true); if [ -n \"\$tok\" ]; then curl -fsS --max-time 4 -H \"authorization: Bearer \$tok\" http://127.0.0.1:4789/v1/device; else curl -fsS --max-time 4 http://127.0.0.1:4789/v1/device; fi" 2>&1 || true)
		if printf '%s' "$text" | grep -q 'refuse:'; then
			printf '%s\n' "$text" >&2
			return 1
		fi
		build=$(printf '%s' "$text" | jq -r '.build // empty' 2>/dev/null || true)
		[ "$build" = "$BIN_SHA" ] && return 0
		if [ -n "$text" ]; then
			# refuse: 快速失败：journal 里出现就别等满六次。
			local journal
			journal=$(rs_out journalctl -u nous-app -n 50 --no-pager 2>/dev/null || true)
			printf '%s\n' "$journal" | grep -q 'refuse:' && { printf '%s\n' "$journal" >&2; return 1; }
		fi
	done
	local j
	j=$(rs_out journalctl -u nous-app -n 50 --no-pager 2>/dev/null || true)
	printf '%s\n' "$j" >&2
	return 1
}

# 回退：current 指回上一版；有 manifest 就恢复快照与 unit；restart。
rollback() {
	local ts=$1 out rc=0 prev manifest restore_db snapshot
	# 回退目标是**manifest 链**给的（`prev_version_command`，自测跑同一份字符串）：
	# 目录 mtime 在同 sha 复用时不再等于部署顺序（`install -d` 复用旧目录、mtime 不动），
	# 按 mtime 取「第二个」可能正好取到刚红的那一版自己 —— 2026-12-01 j1900 实测。
	prev=$(rs_out sh -c "$(prev_version_command)" _ "$REMOTE_ROOT" "$DATA_DIR/backups" 2>/dev/null || true)
	if [ -z "$prev" ]; then
		info "没有上一版可切，停在 failed"
		rs systemctl stop nous-app >/dev/null 2>&1 || true
		return 1
	fi
	# 库回到「这次部署之前」的现场：本次 manifest（写于 install 之前）自己那份 db。
	# 以前取的是「第二新的 manifest + 它的 predecessor」—— 那是往回退两档，等于把库
	# 退回上上次部署前，和产物（上一版）对不上。取本次那份才对得上。
	manifest=$(rs_out sh -c "ls -1t $DATA_DIR/backups/nous-*.json 2>/dev/null | head -1" 2>/dev/null || true)
	restore_dir=""
	restore_db=""
	if [ -n "$manifest" ]; then
		case "$manifest" in
		*.json) restore_dir=${manifest%.json}; restore_db=${manifest%.json}.db ;;
		esac
	fi
	# 单元快照按部署时间戳命名：要的是**上一次**的那份，所以按名字（=时间）倒序挑
	# 第一份不是本次 $ts 的 —— 别按「第二新」，两者在并发/重跑时会分叉。
	snapshot=$(rs_out sh -c "ls -1t '$REMOTE_ROOT'/nous-app.service.* 2>/dev/null | grep -v '\.$ts\$' | head -1" 2>/dev/null || true)
	info "回退到 ${prev##*/}"
	# 切链走 `switch_current_command`（自测跑同一份字符串）；失败就不动库与 unit。
	out=$(rs sh -c "$(switch_current_command)" _ "$REMOTE_ROOT" "$prev" 2>&1) || rc=$?
	[ $rc -eq 0 ] || { info "回退切链失败：$out"; return 1; }
	out=$(rs sh -c "set -e
if [ -n '$restore_dir' ] && [ -d '$restore_dir' ]; then
  rm -rf /var/lib/nous/databases.restore
  mkdir -p /var/lib/nous/databases.restore
  cp -a '$restore_dir'/. /var/lib/nous/databases.restore/
  rm -rf /var/lib/nous/databases.rollback-old
  if [ -d /var/lib/nous/databases ]; then mv /var/lib/nous/databases /var/lib/nous/databases.rollback-old; fi
  mv /var/lib/nous/databases.restore /var/lib/nous/databases
elif [ -n '$restore_db' ] && [ -f '$restore_db' ]; then
  cp '$restore_db' /var/lib/nous/nous.db.tmp
  mv -f /var/lib/nous/nous.db.tmp /var/lib/nous/nous.db
fi
if [ -n '$snapshot' ] && [ -f '$snapshot' ]; then
  cp '$snapshot' '$UNIT_DST'
fi
systemctl daemon-reload
systemctl restart nous-app" 2>&1) || rc=$?
	# 失败的那版目录留戳：同 sha 重跑时不许被幂等判据当成「已部署」（#121 判据 ②）。
	rs sh -c "$(mark_failed_command)" _ "$REMOTE_ROOT/$BIN_NAME" >/dev/null 2>&1 || true
	[ $rc -eq 0 ] || { info "回退启动失败：$out"; return 1; }
	# 回退后做一次轻量健康检查；失败就停在 failed，不回退第二层。
	local j
	j=$(rs_out sh -c "tok=\$(cat '$TOKEN_PATH' 2>/dev/null || true); if [ -n \"\$tok\" ]; then curl -fsS --max-time 4 -H \"authorization: Bearer \$tok\" http://127.0.0.1:4789/v1/device; else curl -fsS --max-time 4 http://127.0.0.1:4789/v1/device; fi" 2>&1 || true)
	if ! printf '%s' "$j" | grep -q 'refuse:'; then
		return 0
	fi
	info "回退后仍 refuse：$(printf '%s' "$j" | head -2)"
	return 1
}

failed_log() {
	local ts=$1 out rc=0
	out=$(rs sh -c "install -d -m 0750 -o nous -g nous /var/lib/nous/backups; journalctl -u nous-app -n 200 --no-pager > /var/lib/nous/backups/failed-$ts.log 2>&1; chmod 0640 /var/lib/nous/backups/failed-$ts.log" 2>&1) || rc=$?
	[ $rc -eq 0 ] || info "写 failed 日志失败：$out"
	info "journal 尾部已存 /var/lib/nous/backups/failed-$ts.log"
}

# 把产物与单元推上去（只落到版本目录，**不**切链、不启动）。
# 之所以单独一步、且在「升级」之前：库在、current 不在（`--uninstall` 之后）
# 时没有远端旧产物可用来做 `--active-tasks` / `--backup`，只能拿新产物跑这两件事。
upload_artifacts() {
	local stage
	stage=$(mktemp -d)
	cp "$BIN_LOCAL" "$stage/$BIN_NAME"
	cp "$UNIT_SRC" "$stage/nous-app.service.new"
	# 插件 README 随产物发布：**不进二进制**（改文档不用重编译），落在版本目录的
	# `docs/plugins/<模块全名>.md`。文件名用 `plugin.toml` 的 `name`（规则 12：全名可能是
	# `Models`，而包叫 `element-models` —— 三者不同，端点按**全名**找人）。
	# 端点 `GET /v1/plugins/{name}/readme` 运行时读盘。
	mkdir -p "$stage/docs/plugins"
	for manifest in crates/*/*/plugin.toml; do
		[ -f "$manifest" ] || continue
		readme="$(dirname "$manifest")/README.md"
		[ -f "$readme" ] || continue
		name=$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["name"])' "$manifest") \
			|| die "读不出 $manifest 的 name"
		cp "$readme" "$stage/docs/plugins/$name.md"
	done
	rsync -a -e "ssh -o BatchMode=yes" "$stage/$BIN_NAME" "$HOST:/tmp/$BIN_NAME" || die "rsync 产物失败"
	rsync -a -e "ssh -o BatchMode=yes" "$stage/nous-app.service.new" "$HOST:/tmp/nous-app.service.new" || die "rsync unit 失败"
	# `/tmp/nous-docs` 可能是上一次中断留下的：源目录不带尾斜杠 + 目标已存在，
	# rsync 会把内容嵌成 `/tmp/nous-docs/docs/plugins`，后面按 `/tmp/nous-docs/plugins`
	# 取就扑空（真踩过：部署在「落产物」那步 cp stat 失败）。先清掉再按内容同步。
	rs sh -c "rm -rf '/tmp/nous-docs'" || die "清理远端临时文档目录失败"
	rsync -a -e "ssh -o BatchMode=yes" "$stage/docs/" "$HOST:/tmp/nous-docs/" || die "rsync 文档失败"
	rm -rf "$stage"
	# 版本是一**目录**（`nous-app-<sha8>-<target>/nous-app`），`current` 指向目录：
	# unit 的 ExecStart 是 `/opt/nous-app/current/nous-app`，回退逻辑也是按
	# `nous-app-*/nous-app` 找上一版。把产物落成裸文件，`current` 就成了指向文件的链接，
	# 起服务必然 203/EXEC（Not a directory）。
	rs sh -c "set -e; install -d -m 0755 '$REMOTE_ROOT'; install -d -m 0755 '$REMOTE_ROOT/$BIN_NAME'; install -m 0755 '/tmp/$BIN_NAME' '$REMOTE_ROOT/$BIN_NAME/nous-app'; install -d -m 0755 '$REMOTE_ROOT/$BIN_NAME/docs'; rm -rf '$REMOTE_ROOT/$BIN_NAME/docs/plugins'; cp -a '/tmp/nous-docs/plugins' '$REMOTE_ROOT/$BIN_NAME/docs/plugins'; $(docs_fanout_command "$REMOTE_ROOT" /tmp/nous-docs/plugins); rm -rf '/tmp/nous-docs'; rm -f '/tmp/$BIN_NAME'" || die "落产物失败"
}

# 只同步插件 README 到当前版本目录：改文档不用重编译、不发版、不重启。
# 文档跟着版本目录走（回退旧产物时文档也一起回退），所以先要一次完整部署。
do_docs_only() {
	preflight_remote
	local target stage out rc=0
	target=$(rs_out readlink -f /opt/nous-app/current 2>/dev/null || true)
	[ -n "$target" ] || die "--docs-only 需要 current（先跑一次完整部署）"
	stage=$(mktemp -d)
	mkdir -p "$stage/docs/plugins"
	for manifest in crates/*/*/plugin.toml; do
		[ -f "$manifest" ] || continue
		readme="$(dirname "$manifest")/README.md"
		[ -f "$readme" ] || continue
		name=$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["name"])' "$manifest") \
			|| die "读不出 $manifest 的 name"
		cp "$readme" "$stage/docs/plugins/$name.md"
	done
	rs sh -c "rm -rf '/tmp/nous-docs'" || { rm -rf "$stage"; die "清理远端临时文档目录失败"; }
	rsync -a -e "ssh -o BatchMode=yes" "$stage/docs/" "$HOST:/tmp/nous-docs/" || { rm -rf "$stage"; die "rsync 文档失败"; }
	rm -rf "$stage"
	# #119：不只 current —— 盘上每个版本目录都铺一份，回滚任意历史 build 都不用重跑本命令。
	out=$(rs sh -c "set -e; install -d -m 0755 '$target/docs'; rm -rf '$target/docs/plugins'; cp -a '/tmp/nous-docs/plugins' '$target/docs/plugins'; $(docs_fanout_command "$REMOTE_ROOT" /tmp/nous-docs/plugins); rm -rf '/tmp/nous-docs'" 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "同步文档失败：$out"
	info "文档已同步到 $target/docs/plugins 与盘上全部历史版本目录（无需重编译）"
}

do_deploy() {
	local_checks
	preflight_remote
	build_binary
	# 幂等（#121）：**四样**都对才跳过 —— current 指到本次目录、目录里有可执行产物、
	# 没有 `.failed` 戳、unit 与本地源码逐字节一致。判定在远端跑同一段字符串
	# （`idempotent_command`，`--selftest-rollback` 跑的是同一份），不在本地拼。
	#
	# 以前只比「current 的**目录名**」和 unit：同 sha 重部署时目录是复用的，目录名对得上
	# 而内容可能是上一版/刚回退过的那版 —— 于是「同 sha 幂等」exit 0，线上却不是这东西。
	# unit 也必须比：只改 unit（监听改 0.0.0.0、加 RestartPreventExitStatus）时二进制 sha 不变，
	# 只看二进制会静默什么都不做（实测踩到：说「同 sha 已部署」，远端还是老 unit）。
	if [ "$(rs_out sh -c "$(idempotent_command)" _ "$REMOTE_ROOT" "$BIN_NAME" "$(unit_sha)" "$UNIT_DST" 2>/dev/null || true)" = yes ]; then
		info "同 sha（$BIN_SHA）、unit 未变、无失败戳，current 已指向 $BIN_NAME（幂等）"
		exit 0
	fi
	remote_state
	ensure_dirs_and_token
	upload_artifacts

	if [ "$FIRST_RUN" -eq 0 ]; then
		info "升级：stop → active-tasks → backup → check"
		# `--uninstall` 之后 unit 不在（数据还在），这条命令必须容错：
		# 否则「卸载 → 再部署」这个正常流程会死在 stop 上。
		rs sh -c "systemctl stop nous-app 2>/dev/null || true" || die "stop 失败"
		local bin_old tasks ids id dbp
		bin_old=$(rs_out readlink -f /opt/nous-app/current/nous-app 2>/dev/null || true)
		# 闸门必须用**即将上场的产物**数任务：用旧二进制数 = 改口径那一版永远上不去
		# （2026-11-22 实测：新版数出 0，旧版数出 7805，闸门信了旧的）。产物不在才退回落 current。
		local probe
		probe=$(gate_probe "$REMOTE_ROOT/$BIN_NAME/nous-app" "$bin_old")
		if [ -n "$probe" ]; then
			# #179：逐库数任务（迁移前清单不在 → 兜底旧单库 default）。
			ids=$(rs_out sh -c "if [ -f '$DATA_DIR/databases/manifest.json' ]; then jq -r '.databases[].id' '$DATA_DIR/databases/manifest.json'; elif [ -e '$DATA_DIR/nous.db' ]; then echo default; fi" 2>/dev/null || true)
			for id in $ids; do
				# `NOUS_DB` 必须显式给：unit 里那是 `Environment=`，ssh 里没有，默认 `./nous.db` 会打不开。
				tasks=$(rs_out sh -c "db='$DATA_DIR/databases/$id/nous.db'; [ -f \"\$db\" ] || db='$DATA_DIR/nous.db'; [ -f \"\$db\" ] || exit 0; NOUS_DB=\"\$db\" '$probe' --active-tasks" 2>&1) || die "--active-tasks（$id）失败：$tasks"
				if printf '%s' "$tasks" | grep -qE 'task|conversation'; then
					printf '%s\n' "$tasks" >&2
					rs systemctl start nous-app >/dev/null 2>&1 || true
					die "库 $id 有活跃任务，拒绝升级（task id + conversation id 见上）"
				fi
				# 闸门口径（#91）：只数在飞的任务（pending/running/waiting/completing）；
				# `sleeping` 是触发器排队，不算在跑 —— 按 "非 terminal" 数会让升级永久被拒。
				if printf '%s' "$tasks" | grep -qE '^[1-9][0-9]*$'; then
					rs systemctl start nous-app >/dev/null 2>&1 || true
					die "库 $id 有 $tasks 个在飞的任务（pending/running/waiting/completing），拒绝升级"
				fi
			done
		fi
		backup_and_manifest "$TS" "${bin_old:-$REMOTE_ROOT/$BIN_NAME/nous-app}"
	fi

	install_unit_and_link "$TS"
	if health_check; then
		prune_keep_two "$REMOTE_ROOT" 'nous-app-*'
		[ "$FIRST_RUN" -eq 0 ] && prune_keep_two /var/lib/nous/backups 'nous-*.json'
		[ "$FIRST_RUN" -eq 0 ] && prune_keep_two /var/lib/nous/backups 'nous-*Z'
		info "部署完成（$BIN_NAME，sha8=$BIN_SHA）"
		exit 0
	fi

	info "健康检查失败 → 自动回退"
	if rollback "$TS"; then
		info "已回退到上一版；本次失败"
		exit 1
	fi
	failed_log "$TS"
	die "回退也起不来：停在 failed，见 /var/lib/nous/backups/failed-$TS.log"
}

do_uninstall() {
	preflight_remote || true
	local out rc=0
	out=$(rs sh -c 'set -e
systemctl stop nous-app 2>/dev/null || true
systemctl disable nous-app 2>/dev/null || true
rm -f /etc/systemd/system/nous-app.service
systemctl daemon-reload
rm -rf /opt/nous-app' 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "uninstall 失败：$out"
	# 数据目录与 token 一个字节不动。
	info "已卸载产物与服务；/var/lib/nous 与 /etc/nous/token 未动"
}

do_purge() {
	[ "$PURGE_CONFIRM" -eq 1 ] || die "--purge 必须显式带 --yes-i-mean-it（不接受 -y）"
	do_uninstall
	local out rc=0
	out=$(rs sh -c "set -e; rm -rf '$DATA_DIR'; rm -f '$TOKEN_PATH'" 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "purge 失败：$out"
	info "已删 $DATA_DIR 与 $TOKEN_PATH"
}

do_rotate_token() {
	preflight_remote
	local out rc=0
	out=$(rs sh -c "set -e
install -d -m 0755 /etc/nous
umask 0027
od -An -N32 -tx1 /dev/urandom | tr -d ' \n' | cut -c1-43 > '$TOKEN_PATH.tmp'
chown root:nous '$TOKEN_PATH.tmp'
chmod '$TOKEN_MODE' '$TOKEN_PATH.tmp'
mv -f '$TOKEN_PATH.tmp' '$TOKEN_PATH'
systemctl restart nous-app 2>/dev/null || true" 2>&1) || rc=$?
	[ $rc -eq 0 ] || die "rotate-token 失败：$out"
	info "token 已轮转（只回显路径，不回显内容）：$TOKEN_PATH"
}

while [ $# -gt 0 ]; do
	case "$1" in
	--uninstall) MODE=uninstall ;;
	--purge) MODE=purge ;;
	--yes-i-mean-it) PURGE_CONFIRM=1 ;;
	--rotate-token) MODE=rotate-token ;;
	--docs-only) MODE=docs-only ;;
	--selftest-prune) MODE=selftest-prune ;;
	--selftest-gate) MODE=selftest-gate ;;
	--selftest-docs) MODE=selftest-docs ;;
	--selftest-rollback) MODE=selftest-rollback ;;
	-h|--help) usage; exit 0 ;;
	*) die "未知参数：$1（--help 看用法）" ;;
	esac
	shift
done

case "$MODE" in
selftest-prune) selftest_prune; exit $? ;;
selftest-gate) selftest_gate; exit $? ;;
selftest-docs) selftest_docs; exit $? ;;
selftest-rollback) selftest_rollback; exit $? ;;
selftest-rollback) selftest_rollback; exit $? ;;
deploy) do_deploy ;;
uninstall) do_uninstall ;;
purge) do_purge ;;
rotate-token) do_rotate_token ;;
docs-only) do_docs_only ;;
esac
