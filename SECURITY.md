# 安全

## 报告漏洞

发现安全问题请**不要开公开 issue**，用 GitHub 私有漏洞报告（Security → Report a vulnerability），
或直接联系维护者（仓库 owner）。

请包含：影响面（哪个端点/进程）、复现步骤、你用的版本（`nous-app --version`）。

## 响应

- 个人维护的项目，尽力在 7 天内确认收到，30 天内给出修复或缓解方案。
- 修复随正常发版节奏（`vX.Y.Z` tag）发布，不单独出安全版。

## 已知边界

- 服务监听地址与 token 文件**成对**配置（`NOUS_LISTEN` + `NOUS_TOKEN_FILE`），缺了拒启动（退出码 78）。
- token 文件建议 0600，轮换走 `scripts/deploy.sh --rotate-token`。
- `/var/lib/nous/` 下的库是线上数据，权限 root 0750。
