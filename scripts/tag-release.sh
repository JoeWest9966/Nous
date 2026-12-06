#!/usr/bin/env bash
#
# 发版打 tag 的入口：把「上一版之后的改动」整理成草稿，让你改完再 `git tag -a`。
#
#   scripts/tag-release.sh                 # 自动算下一个版本号，草稿丢给 $EDITOR
#   scripts/tag-release.sh --version 0.1.52
#   scripts/tag-release.sh --dry-run       # 只打印草稿，不写文件、不打 tag
#   scripts/tag-release.sh --no-edit       # 草稿原样用（自动化/演练）
#   scripts/tag-release.sh --full          # 测试/文档/杂务也逐条列（默认只给计数）
#
# 环境变量：TAG_RELEASE_CAP（默认 12）—— 一个分组最多逐条列几条，超了截断 + 报总数。
#
# 为什么有这个脚本（docs/decisions.md 2026-12-06）：
#   Release 正文取自 **annotated tag 的注释**（`.github/workflows/package.yml` 的
#   「发正式 Release」那一步）。也就是说：**tag 注释写什么，Release 页面就长什么样**。
#   手打容易漏、容易写成一行标题，页面上就只剩一行。这个脚本把能自动算的都算好
#   （版本号、提交分组、验收数字提醒），人只负责改措辞。
#
# 它**不**做的事：不编译、不 bump Cargo.toml / plugin-versions.json、不推 main、不推 tag。
# 编译在编译机（AGENTS.md「编译机」），合并/推送由用户点头（AGENTS.md「分支与交付」）。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION=""
DRY_RUN=0
NO_EDIT=0
FULL=0
CAP="${TAG_RELEASE_CAP:-12}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      [[ $# -ge 2 && "$2" != -* ]] || { echo "错误：--version 后面要跟版本号，例如 --version 0.1.52" >&2; exit 2; }
      VERSION="$2"; shift 2 ;;
    --version=*) VERSION="${1#--version=}"; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --no-edit) NO_EDIT=1; shift ;;
    --full) FULL=1; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "不认识的参数：$1" >&2; exit 2 ;;
  esac
done

die() { echo "错误：$*" >&2; exit 1; }
note() { echo "· $*"; }
warn() { echo "警告：$*" >&2; }

# ── 前置检查：分支 / 干净 / 同步 ────────────────────────────────────────────
[[ -z "$(git status --porcelain)" ]] || die "工作树不干净，先提交或 stash（发版只该有一个干净的点）"

BRANCH="$(git rev-parse --abbrev-ref HEAD)"
[[ "$BRANCH" == "main" ]] || die "当前在 '$BRANCH'，发版要在 main 上（先合并再发）"

git fetch -q origin --tags || die "git fetch 失败（检查网络/远端）"
if [[ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]]; then
  die "本地 main 与 origin/main 不同步（先 push / pull），发出去的 tag 必须指向 main 上的提交"
fi

# ── 版本号：默认「上一个 tag 的 patch + 1」 ─────────────────────────────────
# 「上一版」= **提交图里离 HEAD 最近的那个 x.y.z tag**，不是版本号最大的那个。
# 这个仓有 `v2026.11.14`（基线归档 tag）这种看着像版本号的杂 tag，`--sort=-v:refname`
# 会把它排到 v0.1.51 前面，推出 2026.11.15 这种鬼版本号。所以按 tag 的提交日期倒序找，
# 只认 x.y.z 形状 + 是 HEAD 祖先的那一个。
PREV=""
while IFS= read -r cand; do
  [[ "$cand" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || continue
  git merge-base --is-ancestor "$cand" HEAD 2>/dev/null || continue
  PREV="$cand"; break
done < <(git for-each-ref --sort=-creatordate --format='%(refname:short)' 'refs/tags/v*')
[[ -n "$PREV" ]] || die "找不到上一个 v* tag，无法推断版本号（用 --version 显式指定）"
PREV_NUM="${PREV#v}"

if [[ -z "$VERSION" ]]; then
  IFS='.' read -r MAJ MIN PAT <<<"$PREV_NUM"
  [[ "$MAJ$MIN$PAT" =~ ^[0-9]+$ ]] || die "上一个 tag '$PREV' 不是 x.y.z 形式，用 --version 显式指定"
  # AGENTS.md：默认 patch +1，升 minor/major 必须用户明说。
  VERSION="$MAJ.$MIN.$((PAT + 1))"
fi
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "版本号 '$VERSION' 不是 x.y.z"

TAG="v$VERSION"
# 先查「这个 tag 在不在」再查「是不是同一个数」：两个都对时，前者的信息更有用
# （「已存在，要重打先删」比「与上一个相同」可操作）。上面的 fetch 已把远端 tag 拉下来。
if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
  die "tag $TAG 已存在（本地或远端已拉下来）；要重打先 git tag -d $TAG，远端有还得 push --delete"
fi

# 版本只能往前走。`--version` 手滑写个小的（0.1.46 而上一版是 0.1.47）不该静默通过：
# tag 一旦推出去就是永久的，倒着发的版本号会让 `--sort=-v:refname` 和部署判据都糊涂。
ver_key() { local IFS='.'; set -- $1; printf '%010d%010d%010d' "$1" "$2" "$3"; }
if [[ "$(ver_key "$VERSION")" < "$(ver_key "$PREV_NUM")" ]]; then
  die "版本号 $VERSION 比上一个 tag $PREV_NUM 还小 —— 版本只增不减"
fi
[[ "$VERSION" != "$PREV_NUM" ]] || die "版本号 $VERSION 与上一个 tag 相同"

# ── 三处版本号：Cargo.toml / plugin-versions.json / tag（缺一处 verify.sh 就红）──
WS_VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)"
[[ -n "$WS_VERSION" ]] || die "读不到 Cargo.toml 的 workspace version"
note "上一个 tag：$PREV（workspace 现在是 $WS_VERSION）"

if [[ "$WS_VERSION" == "$VERSION" ]]; then
  note "Cargo.toml 版本已经是 $VERSION —— 版本 bump 提交已经在 main 上了"
else
  warn "Cargo.toml 的 workspace version 是 $WS_VERSION，不是 $VERSION"
  echo "      发版提交（release: v$VERSION …）应该先合进 main；这个脚本不会替你改版本号" >&2
fi

# `plugin-versions.json` 的 `release` 字段由 scripts/plugin-versions.py 生成，
# `scripts/verify.sh` 的 0e 判据逐字比对它和 Cargo.toml —— 漏掉它 verify 就是红的。
if [[ -f plugin-versions.json ]]; then
  MANIFEST_RELEASE="$(sed -n 's/^[[:space:]]*"release": "\(.*\)",$/\1/p' plugin-versions.json | head -1)"
  if [[ "$MANIFEST_RELEASE" == "$VERSION" ]]; then
    note "plugin-versions.json 的 release 已经是 $VERSION"
  else
    warn "plugin-versions.json 的 release 是 $MANIFEST_RELEASE，不是 $VERSION"
    echo "      verify.sh 的 0e 判据会红。版本 bump 时补一条：" >&2
    echo "        python3 scripts/plugin-versions.py --write-json   # 再提交 plugin-versions.json" >&2
  fi
fi

# ── 提交分组：上一版之后的全部提交 ─────────────────────────────────────────
RANGE="$PREV..HEAD"
TOTAL="$(git rev-list --count "$RANGE")"
if [[ "$TOTAL" == 0 ]]; then
  die "上一个 tag $PREV 之后没有任何提交 —— 这次发版没有内容（版本号也没 bump 的话更可疑）"
fi
note "范围：$RANGE（$TOTAL 个提交）"

group_of() {
  local subject="$1"
  case "$subject" in
    feat*|Feat*|FEAT*) echo "新功能" ;;
    fix*|Fix*|FIX*)   echo "修复" ;;
    perf*|Perf*)      echo "性能" ;;
    docs*|Docs*)      echo "文档" ;;
    test*|Test*)      echo "测试" ;;
    ci*|CI*)          echo "构建/CI" ;;
    chore*|Chore*)    echo "杂务" ;;
    refactor*|Refactor*) echo "重构" ;;
    wip*|WIP*)        echo "未完成" ;;
    style*|Style*)    echo "排版" ;;
    merge*|Merge*)    echo "" ;;  # 合并提交不进正文（信息重复）
    release*|Release*) echo "" ;; # 发版提交自己不进正文
    *) echo "其它" ;;
  esac
}

# 正文里**逐条列**的组：这四类是人真正想读的。其余（测试/文档/杂务/排版/构建/其它）
# 默认只给一行计数 —— 这个仓一版之间常有 100+ 个提交，全列出来就不是「发布说明」而是
# `git log` 了。`--full` 全列。
ORDER_FULL=("新功能" "修复" "性能" "重构" "测试" "文档" "排版" "构建/CI" "杂务" "未完成" "其它")
ORDER_BRIEF=("新功能" "修复" "性能" "重构")
COUNT_ONLY=("测试" "文档" "排版" "构建/CI" "杂务" "未完成" "其它")
declare -A BUCKETS

while IFS= read -r line; do
  [[ -z "$line" ]] && continue
  subject="${line#* }"                    # 去掉 sha
  g="$(group_of "$subject")"
  [[ -z "$g" ]] && continue
  # 去掉 `feat(scope): ` / `fix: ` 这类前缀，留下正文；剥不掉就原样
  body="$(sed -E 's/^(feat|fix|perf|docs|test|ci|chore|refactor|wip|style|release)(\([^)]*\))?!?:[[:space:]]*//I' <<<"$subject")"
  BUCKETS["$g"]+="- $body"$'\n'
done < <(git log --no-merges --format='%h %s' "$RANGE")

# wip 提交混进发版是脏的：不拦（有时是硬要发的半成品），但必须点名。
if [[ -n "${BUCKETS[未完成]:-}" ]]; then
  warn "范围里有 wip 提交：$(printf '%s' "${BUCKETS[未完成]}" | grep -c '^- ') 条 —— 确认它们该进这个版本"
fi

# ── 验收数字：从 验证.md 里抓最近一次的全量结果，抓不到就提醒手填 ──────────
# 这个仓没有「发布闸」小节，数字散在 `验证.md` 各段里，形状是
# 「207 组 test result: ok，0 失败」和「绿 19 / 红 0 / SKIP 4」。抓最近的各一条。
TESTS="$(grep -oE '[0-9]+ 组 `?test result: ok`?，[0-9]+ 失败' 验证.md 2>/dev/null | tail -1 || true)"
GATES="$(grep -oE '绿 [0-9]+ / 红 [0-9]+ / SKIP [0-9]+' 验证.md 2>/dev/null | tail -1 || true)"
if [[ -n "$TESTS" || -n "$GATES" ]]; then
  STATS=""
  [[ -n "$TESTS" ]] && STATS+="cargo test --workspace：$TESTS"
  [[ -n "$GATES" ]] && STATS+="${STATS:+；}判据：$GATES"
else
  STATS="（手填：env -u CARGO_TARGET_DIR ./scripts/verify.sh 的汇总；没跑就别编）"
fi

# ── 草稿 ───────────────────────────────────────────────────────────────────
DRAFT="$(mktemp /tmp/nous-tag-$VERSION.XXXXXX.md)"
BODY_FILE=""
trap 'rm -f "$DRAFT" ${BODY_FILE:+"$BODY_FILE"}' EXIT

{
  echo "$TAG —— <一句话标题：这次发版的主题>"
  echo
  if [[ "$FULL" = 1 ]]; then
    for g in "${ORDER_FULL[@]}"; do
      [[ -n "${BUCKETS[$g]:-}" ]] || continue
      echo "**$g**"
      printf '%s' "${BUCKETS[$g]}"
      echo
    done
  else
    for g in "${ORDER_BRIEF[@]}"; do
      [[ -n "${BUCKETS[$g]:-}" ]] || continue
      n="$(printf '%s' "${BUCKETS[$g]}" | grep -c '^- ')"
      echo "**$g**"
      # 逐条列只在「一屏能读完」时有用。超过 CAP 条就截断 + 报总数：全列 87 条没人读，
      # 还会把真正重要的三条埋掉；看全用 `git log $RANGE` 或 --full。
      if (( n > CAP )); then
        printf '%s' "${BUCKETS[$g]}" | grep '^- ' | head -n "$CAP"
        echo "- …还有 $((n - CAP)) 条（\`git log $RANGE\` 或 --full 看全）"
      else
        printf '%s' "${BUCKETS[$g]}"
      fi
      echo
    done
    BRIEF=""
    for g in "${COUNT_ONLY[@]}"; do
      [[ -n "${BUCKETS[$g]:-}" ]] || continue
      n="$(printf '%s' "${BUCKETS[$g]}" | grep -c '^- ')"
      BRIEF+="${BRIEF:+ · }$g $n"
    done
    [[ -z "$BRIEF" ]] || { echo "另有：$BRIEF（不逐条列；\`--full\` 看全）"; echo; }
  fi
  echo "验收：$STATS"
  echo
  echo "<!--"
  echo "写作提示："
  echo "  · 标题一行讲清「这次让人最想升级的那件事」，别写 'release: v$VERSION'。"
  echo "  · 分组里的条目来自提交标题，按需合并同类项、删掉内部细节。"
  echo "  · 测试/文档/杂务/排版默认只给一行计数（一版常有 100+ 提交）；要全列用 --full。"
  echo "  · 票号（#161 这类）留着 —— 它是对得上 decisions.md / 验证.md 的锚。"
  echo "  · 末尾的验收数字来自 验证.md 最近一次全量记录，没跑就删掉这行、别编。"
  echo "  · 这段会原样成为 GitHub Release 正文（.github/workflows/package.yml）。"
  echo "  · 「部署：NOUS_APP_BIN=… scripts/deploy.sh」那行由 CI 自动追加，不用写在这里。"
  echo "-->"
} >"$DRAFT"

if [[ "$DRY_RUN" = 1 ]]; then
  echo
  echo "──── 草稿（--dry-run，不写不提交） ────"
  cat "$DRAFT"
  echo "──────────────────────────────────────"
  exit 0
fi

if [[ "$NO_EDIT" = 0 ]]; then
  EDITOR_BIN="${EDITOR:-${VISUAL:-}}"
  if [[ -z "$EDITOR_BIN" ]] && command -v nano >/dev/null; then EDITOR_BIN=nano; fi
  if [[ -z "$EDITOR_BIN" ]] && command -v vi >/dev/null; then EDITOR_BIN=vi; fi
  [[ -n "$EDITOR_BIN" ]] || die "没有 \$EDITOR 也没有 nano/vi，用 --no-edit 或装一个编辑器"
  note "打开 $EDITOR_BIN 改草稿（改完保存退出）"
  "$EDITOR_BIN" "$DRAFT" || die "编辑器非零退出，放弃打 tag"
fi

# 去掉写作提示的注释块（`<!--` … `-->`），再裁掉尾部空行。
BODY="$(awk '
  /^<!--$/ { skip = 1 }
  skip && /^-->$/ { skip = 0; next }
  !skip { line[++n] = $0 }
  END {
    while (n > 0 && line[n] ~ /^[[:space:]]*$/) n--
    for (i = 1; i <= n; i++) print line[i]
  }
' "$DRAFT")"
if [[ -z "${BODY//[[:space:]]/}" ]]; then
  die "正文是空的 —— 空注释打出来的 Release 页面什么都没有"
fi
if [[ "$BODY" == *"<一句话标题"* ]]; then
  die "标题里的占位符 <一句话标题：…> 还没改"
fi

# 打 tag 用**清理后的正文**，不是草稿原文件 —— 草稿末尾那段 `<!-- … -->`
# 写作提示不能跟着进 tag 注释，否则 Release 页面会把提示也显示出来。
BODY_FILE="$(mktemp /tmp/nous-tag-body-$VERSION.XXXXXX.md)"
printf '%s\n' "$BODY" >"$BODY_FILE"
git tag -a "$TAG" -F "$BODY_FILE"
note "已创建 annotated tag：$TAG → $(git rev-parse --short HEAD)"
echo
echo "下一步（手动，脚本不替你推）："
echo "  git push origin $TAG      # 触发 package.yml 出 musl 产物，并把上面的正文发成 Release"
echo
echo "事后核对："
echo "  gh release view $TAG"
