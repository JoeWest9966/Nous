# 元素库

元素库的盘上真相：一个 JSON 一个元素，分「组」和「包」两类，写一次提交一次。

**什么时候用**：要复用提示词、规则、清单或文件，并且希望它们像数据一样被版本管理时。

包里有一种 `kind: "credential"`（#103）：带 `host` / `ckind`，**元数据进元素库跟着版本走，
值进 data 根的 `credentials.json`（0600）**。回包对 `value` 一律打码 `***`，状态
（`ready` / `missing`）由引擎现算；保存前会对 host 做一次 5s 试探，探不通就不落盘。

**不负责**：不做模型编目投影（那在 element-models），也不做 git 发布（那在 repo）；
凭证值的存取、试探与 git 注入都在 `nous_repo::credentials`（这里只管元素库那一半）。

包里还有一种 `kind: "machine"`（#172 §3）：SSH 机器。约定组 id 是 `element-ssh`，
组里 `packages[]` 引用机器包；**机器键是包 id**（`name` 只给人看），`host` / `user` /
`port` / `defaultCwd` 是连接参数，`privateKeyRef` **只收 `credential://<id>`** ——
私钥值在 data 根的 `credentials.json`，元素正文里出现私钥或密钥路径一律 400。
机器包不在本 crate 里另开端点：写面走通用 CRUD，读面由 `GET /v1/machines` 投影
（`src/machines.rs` 只做投影与内容闸，不联网、不连 SSH）。
