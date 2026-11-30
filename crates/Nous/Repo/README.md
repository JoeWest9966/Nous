# 私库

四套私库的文件读写与发布：增删改、git 提交与归档、变体、上游追踪。全仓唯一的 git 进程面。

**什么时候用**：任何要落盘并留下版本记录的技能、模板、扩展或提示词改动。

上游订阅可以引用一个凭证包（`sources.json` 的 `credential` 键，#103）：出网时按包注入 ——
https 走临时 `GIT_ASKPASS`（值只进 env，不进 argv、不进日志），ssh-key 走临时 key 文件 +
`GIT_SSH_COMMAND`，自签证书按域 `-c http.<host>/.sslVerify=false`。值本身在 data 根的
`credentials.json`（0600），元素库只存元数据；缺值 / 缺包一律 `auth-failed`。

**不负责**：不解析配置路径（env 给），也不决定内容长什么样（各插件自己判定）。

扩展的回滚（`POST /v1/repos/extend/rollback`）只把目录 checkout 回某一版就停：不 commit、
不 push、HEAD 不变，等用户再点发布（同「保存 ≠ 发布」）。盘上要真的回到旧快照，
所以 HEAD 里多出来的已跟踪文件会被删掉，`filesChanged` 报的是这次回滚实际动到的路径。
