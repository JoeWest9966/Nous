# 元素库

元素库的盘上真相：一个 JSON 一个元素，分「组」和「包」两类，写一次提交一次。

**什么时候用**：要复用提示词、规则、清单或文件，并且希望它们像数据一样被版本管理时。

包里有一种 `kind: "credential"`（#103）：带 `host` / `ckind`，**元数据进元素库跟着版本走，
值进 data 根的 `credentials.json`（0600）**。回包对 `value` 一律打码 `***`，状态
（`ready` / `missing`）由引擎现算；保存前会对 host 做一次 5s 试探，探不通就不落盘。

**不负责**：不做模型编目投影（那在 element-models），也不做 git 发布（那在 repo）；
凭证值的存取、试探与 git 注入都在 `nous_repo::credentials`（这里只管元素库那一半）。
