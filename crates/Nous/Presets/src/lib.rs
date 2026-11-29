//! `presets`：模板名册的读面（#98 补的身体）。
//!
//! 盘上的登记以前只有一个名字：`meta::MANIFEST` 与 `docs/plugins.md` 都有 `presets`，
//! 但没有目录、`plugin.toml` 与 `README.md`。于是：
//! - `scripts/deploy.sh` 按 `plugin.toml` 遍历拷文档 → `presets.md` 永远不发布；
//! - `/v1/plugins/presets/readme` 回落到清单行，版本借发行版号（`versionSource: "release"`）；
//! - 真机上照常 404 `readme_not_installed`。
//!
//! 本票只补身体，**不动端点归属**：`/v1/presets*` 32 条仍按 #60 搬家的静态表归账
//! （13 条挂 `presets`、19 条挂 `presets-admin`）。实现暂时薄壳转发 [`nous_presets_admin`]；
//! 把那 13 条拆出来是另一票，拆之前这里不复制第二份 handler。
//!
//! **不负责**：形状闸 / 引用解析 / 名册投影 / 写面，都在 `presets-admin`。

pub use nous_presets_admin as admin;
