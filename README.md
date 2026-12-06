# Nous

一个 Rust 写的自托管 AI agent 内核，配一个桌面客户端 [NousDesk](https://github.com/JoeWest9966/NousDesk)。

一个仓、一个 workspace、一个产物（`nous-app`）：

```
HTTP + Bearer token（/v1/*，SSE 流）
  └─ axum 服务器（nous-server）
       ├─ 会话 / 任务 / 触发器 / 模板（crates/Nous/*、crates/Template/*）
       ├─ 插件：一插件一进程、帧通道、审计（crates/Library/Extend）
       ├─ durable 语义层：chord delta / sqlite 存储（crates/Pi/*）
       └─ SQLite：nous.db（会话）+ nous-plugins.db（插件自己的表）
```

## 快速开始

```bash
# 跑测试
cargo test --workspace

# 起服务（默认 0.0.0.0:4789；token 文件与监听地址成对配置）
NOUS_LISTEN=0.0.0.0:4789 NOUS_TOKEN_FILE=./token NOUS_DB=./nous.db \
  cargo run -p nous-server --bin nous-app

# 生成 token
head -c 32 /dev/urandom | base64 > token && chmod 600 token
```

协议契约见 [`wire.md`](wire.md)。客户端连不上先分三层查：地址通不通（`curl -H "authorization: Bearer …" /v1/device`）→ token 对不对（401）→ contract 对不对。

## 结构

| 路径 | 内容 |
|---|---|
| `crates/` | 33 个 crate，按「所有者 / 模块」两级分目录（`crates/Nous/Sessions` 等） |
| `exts/` | 示例扩展（combo / nameplate / section / tool / hooks / handle / evil） |
| `docs/` | spec、storage、plugins、deploy 等设计与判据文档 |
| `wire.md` | 协议契约（客户端与服务端共享的唯一真相） |
| `SOURCES.md` | 提货台账：哪个文件来自上游哪条路径（有机器判据） |
| `scripts/` | verify.sh（判据总入口）、deploy.sh、judge.sh、tag-release.sh（发版打 tag） |
| `vendor/pi-env-daemon` | 上游 daemon 的逐字节原样拷贝（只 build 不改） |

## 发版

**Release 正文 = tag 的注释**（`package.yml` 从 annotated tag 的 `%(contents)` 取），
所以别手打 `git tag v0.1.52`（轻量 tag，页面上一行都没有）：

```bash
scripts/tag-release.sh --dry-run          # 只看草稿：版本号、按 type 分组的提交、验收数字
scripts/tag-release.sh                    # 草稿 → $EDITOR 改 → 确认后打 annotated tag
scripts/tag-release.sh --version 0.1.52   # 显式指定版本号（默认「上一个 tag 的 patch + 1」）
```

脚本只打本地 tag，**不推送**，也不 bump 版本号。它推之前检查：工作树干净、在 `main` 上、
与 `origin/main` 同步、tag 不存在、版本只增不减、范围里有提交、正文非空且占位符已改。
版本号三处要同步（`Cargo.toml` / `plugin-versions.json` / tag），脚本发现不一致会提示。

推 `git push origin v0.1.52` 之后 CI 出 musl 产物并把正文发成 Release。

## 开发方式

判据优先：`scripts/verify.sh` 是本仓的总验收入口，CI（`.github/workflows/verify.yml`）跑同一套。写代码先读 [`AGENTS.md`](AGENTS.md)（给 agent 的纲领）和 [`GLOSSARY.md`](GLOSSARY.md)（术语表）。决策与踩坑记录在 `docs/decisions.md`、`坑.md`。

## 许可证

[MIT](LICENSE)。

本仓包含来自上游的 MIT / Apache-2.0 代码与资源，各自的声明与许可见
[`THIRD-PARTY.md`](THIRD-PARTY.md)；逐文件提货台账见 [`SOURCES.md`](SOURCES.md)。

报告安全漏洞：开 issue 或见 [`SECURITY.md`](SECURITY.md)。
