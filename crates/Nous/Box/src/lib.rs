//! box 插件：工作空间（无限层级的盒子）+ 每个盒子的资料段。
//!
//! 三块，各管一段：
//!
//! - [`spec`]：形状与规则（父指针决定的层级、成环判定、段的名字唯一、Treemap 的叶子权重）。
//!   纯函数，不碰盘、不读时钟。
//! - [`store`]：落库（`nous.db` 的 `boxes` / `box_sections`，独立迁移链），有「无 IO 替身」
//!   （[`store::BoxStore::open_in_memory`]）。
//! - [`routes`]：七条 `/v1/boxes*` 端点，宿主注入一份库 + 一个时钟。
//!
//! 一句话：**盒子是树（深度不限），段是盒子的属性**。不负责落文件、不解析路径、
//! 不跑 git —— 那些是 `Repo` 那一层。

pub mod routes;
pub mod spec;
pub mod store;

pub use spec::{
    clean_name, is_descendant, BoxNode, EditBox, NewBox, Refusal, Section, SectionWrite, Snapshot,
};
pub use store::{BoxStore, StoreError, CURRENT_VERSION, VERSION_TABLE};
