# 贡献

本仓是个人主导的内核仓，开发节奏由 issue 驱动。欢迎的方式：

1. **报 issue**：bug、协议疑问、文档错误——这是最有用的贡献。
2. **改动前先读** [`AGENTS.md`](AGENTS.md)（纲领）与 [`GLOSSARY.md`](GLOSSARY.md)（术语），判据优先的文化在 `scripts/verify.sh`。
3. **提 PR**：先开 issue 对齐再动手；PR 描述里写清对应的票号。`main` 只进 `--no-ff` 合并，请保留分支历史。

提交信息风格（本仓现状）：`类型(范围): 一句话说清`，例：`fix(server): config 的 model 按对象发`。

跑判据：

```bash
./scripts/verify.sh   # 总入口（CI 跑同一套）
```

注意：`LICENSE`（MIT，主）、`third-party/**`（上游声明）与 `SOURCES.md`（提货台账）是合规三件套，
改动了提货关系（从上游搬进/搬出代码）必须同步改 `SOURCES.md`，机器会查。
