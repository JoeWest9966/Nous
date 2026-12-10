#!/usr/bin/env bash
# 在 j1900 上装 / 升 / 卸 **第二个内核实例**：box 分支的产物，端口 4799。
#
#   scripts/deploy-box.sh                        装或升级（幂等：同 sha 再跑什么都不做）
#   scripts/deploy-box.sh --token                只打印这个实例的 token（贴进客户端的 desktop.toml）
#   scripts/deploy-box.sh --uninstall            停服务 + 摘 unit + 删 /opt/nous-app-box
#   NOUS_APP_BIN=/path/nous-app scripts/deploy-box.sh   用现成产物（CI 下载的那份）
#
# **这个实例的 token 与生产那一份不是同一个**：两个实例各有一把，混用就是 401。
# 装完脚本会把 token 打出来，客户端 `desktop.toml` 里那行 `token = "…"` 就抄它。
#
# 与生产那一个（nous-app.service，4789，/opt/nous-app，/var/lib/nous）**完全并列**：
# - 不同的 unit、端口、产物目录、数据目录、token；
# - 这个脚本永远不碰生产那三处：/opt/nous-app、/var/lib/nous、/etc/nous/token
#   （判据 `scripts/check-deploy-box.sh` 会 grep 它）。
#
# 为什么单独一份脚本而不是给 deploy.sh 加一堆开关：deploy.sh 带着闸门、备份、
# 回退、prune 一整条生产线，参数化它等于把两条路径搅在一起；第二个实例只需要
# 「送产物 + 装 unit + 起服务」这一小段。
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1

HOST=${NOUS_DEPLOY_HOST:-deploy@j1900}
REMOTE_ROOT=/opt/nous-app-box
DATA_DIR=/var/lib/nous-box
TOKEN_DIR=/etc/nous-box
TOKEN_PATH=$TOKEN_DIR/token
UNIT_SRC=deploy/box-instance/nous-box.service
UNIT_DST=/etc/systemd/system/nous-box.service
UNIT_NAME=nous-box
TARGET=x86_64-unknown-linux-musl
BIN_LOCAL=${NOUS_APP_BIN:-target/$TARGET/release/nous-app}
MODE=deploy

usage() {
	cat <<'EOF'
用法：
  scripts/deploy-box.sh                 装或升级（幂等）
  scripts/deploy-box.sh --token         只打印 token（这个实例自己的那一把）
  scripts/deploy-box.sh --uninstall     停服务 + 摘 unit + 删 /opt/nous-app-box（数据留着）

环境：
  NOUS_APP_BIN   现成的 musl 产物（默认 target/x86_64-unknown-linux-musl/release/nous-app）
  NOUS_DEPLOY_HOST  ssh 目标（默认 deploy@j1900）
EOF
}

die() { printf '✗ %s\n' "$*" >&2; exit 1; }
info() { printf '→ %s\n' "$*"; }

for arg in "$@"; do
	case "$arg" in
		--uninstall) MODE=uninstall ;;
		--token) MODE=token ;;
		-h|--help) usage; exit 0 ;;
		*) usage; exit 2 ;;
	esac
done

# 远端命令：每个参数单引号包住（ssh 会把多个参数拼成一条命令串）。
q_() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }
remote() {
	local cmd="" a
	for a in "$@"; do cmd="$cmd$(q_ "$a") "; done
	ssh -o BatchMode=yes "$HOST" "sudo -n -- $cmd"
}

if [ "$MODE" = token ]; then
	# 只读远端那一份，不部署、不重启。
	ssh -o BatchMode=yes "$HOST" "sudo -n -- cat $TOKEN_PATH" || die "读不到 $TOKEN_PATH（先跑一次不带参数的部署）"
	exit 0
fi

if [ "$MODE" = uninstall ]; then
	info "停 $UNIT_NAME 并摘 unit（数据 $DATA_DIR 留着）"
	remote sh -c "systemctl disable --now $UNIT_NAME.service 2>/dev/null; rm -f $UNIT_DST; systemctl daemon-reload; rm -rf $REMOTE_ROOT"
	info "已卸。数据在 $DATA_DIR、token 在 $TOKEN_PATH，要一起删就手动 rm"
	exit 0
fi

# ── 本地产物 ────────────────────────────────────────────────────────────
[ -f "$BIN_LOCAL" ] || die "没有 $BIN_LOCAL
  先编：cargo build --release --target $TARGET -p nous-server --bin nous-app
  或从 CI 下载：gh release download ci -p 'nous-app-<sha>-x86_64-unknown-linux-musl' 后 NOUS_APP_BIN=… 再跑"
file "$BIN_LOCAL" | grep -q 'ELF 64-bit' || die "$BIN_LOCAL 不是 ELF"
ldd "$BIN_LOCAL" 2>&1 | grep -q '=>' && die "$BIN_LOCAL 不是静态链接（j1900 上没有 glibc 运行时）"

SHA=$(sha256sum "$BIN_LOCAL" | cut -c1-8)
NAME="nous-app-$SHA-$TARGET"
info "产物 $BIN_LOCAL（sha256 前 8 位 $SHA）"

# ── 远端：目录、用户、token ──────────────────────────────────────────────
# 与生产同一个系统用户 `nous`（unit 里就是它），只是数据目录不同。
remote sh -c "id -u nous >/dev/null 2>&1 || useradd --system --home /srv/nous/work --shell /usr/sbin/nologin nous"
remote sh -c "install -d -m 0755 $REMOTE_ROOT && install -d -m 0750 -o nous -g nous $DATA_DIR $DATA_DIR/data && install -d -m 0750 -o root -g nous $TOKEN_DIR"
# 目录是 root:nous 0750 而不是 root:root：token 是 `nous` 读的，
# 目录不让人穿过去的话，文件权限再对也是 Permission denied（真踩过）。
remote sh -c "chown root:nous $TOKEN_DIR && chmod 0750 $TOKEN_DIR"
if ! ssh -o BatchMode=yes "$HOST" "sudo -n -- test -s $TOKEN_PATH"; then
	info "生成 $TOKEN_PATH（只在这个实例自己的目录里）"
	TOKEN=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')
	printf '%s' "$TOKEN" | ssh -o BatchMode=yes "$HOST" "sudo -n -- sh -c 'umask 077; cat > $TOKEN_PATH'"
	remote sh -c "chown root:nous $TOKEN_PATH && chmod 0640 $TOKEN_PATH"
fi

# ── 送产物 ──────────────────────────────────────────────────────────────
info "上传 → $HOST:$REMOTE_ROOT/$NAME"
ssh -o BatchMode=yes "$HOST" "sudo -n -- install -d -m 0755 '$REMOTE_ROOT/$NAME'"
scp -q "$BIN_LOCAL" "$HOST:/tmp/$NAME"
remote sh -c "install -m 0755 /tmp/$NAME $REMOTE_ROOT/$NAME/nous-app && rm -f /tmp/$NAME"
remote sh -c "ln -sfn $REMOTE_ROOT/$NAME $REMOTE_ROOT/current.tmp && mv -Tf $REMOTE_ROOT/current.tmp $REMOTE_ROOT/current"

# ── 装 unit ─────────────────────────────────────────────────────────────
info "装 unit → $UNIT_DST"
scp -q "$UNIT_SRC" "$HOST:/tmp/nous-box.service"
remote sh -c "install -m 0644 /tmp/nous-box.service $UNIT_DST && rm -f /tmp/nous-box.service && systemctl daemon-reload && systemctl enable $UNIT_NAME.service >/dev/null 2>&1; systemctl restart $UNIT_NAME.service"

# ── 验收：端口真的在听、token 真的认得 ───────────────────────────────────
info "验收 GET /v1/device（带 token）"
ok=0
for _ in 1 2 3 4 5 6; do
	out=$(ssh -o BatchMode=yes "$HOST" "sudo -n -- sh -c 'tok=\$(cat $TOKEN_PATH); curl -fsS --max-time 4 -H \"authorization: Bearer \$tok\" http://127.0.0.1:4799/v1/device'" 2>/dev/null)
	if [ -n "$out" ]; then printf '%s\n' "$out" | head -c 300; echo; ok=1; break; fi
	sleep 3
done
[ "$ok" = 1 ] || die "4799 上的 /v1/device 没有回话：ssh $HOST journalctl -u $UNIT_NAME -n 50"
# token 直接打出来：混用生产那一把就是 401，而 401 从客户端那边看不出是谁的错。
printf '\n客户端 desktop.toml（便携包放在 nousdesk 同一个目录）：\n'
printf '  host = "http://<j1900 的地址>:4799"\n'
printf '  token = "%s"\n' "$(ssh -o BatchMode=yes "$HOST" "sudo -n -- cat $TOKEN_PATH" 2>/dev/null)"
printf '  # 与生产那一把不是同一个：抄错了就是 401\n'
info "完成。实例：$UNIT_NAME @ 0.0.0.0:4799（数据 $DATA_DIR）"
