//! #81：扩展运行时的进程级装配；#159 ②：把它的提交线接到宿主 `Session`。
//!
//! 这是 `main` 与判据**共用的唯一一处**装配（原先住在 `main.rs` 里，判据只能
//! 复制一份配置 —— 复制出来的那份永远测不到「生产到底注入了什么」）。
//!
//! ## 两条写路径，生产只走第一条
//!
//! - **生产**：宿主注入的 [`nous_sessions::ext_store::SessionSinks`]（写走
//!   `pi_durable::Session::commit`，与 `pi.system` / `pi.tool-result` 同一把写锁、
//!   同一次提交）。扩展运行时**不**再自己开库，`nous.db` 只有一个写者。
//! - **probe / 独立进程**：`RuntimeConfig::db` 自己开库（`crates/Library/Extend` 的
//!   判据与 `ext-probe` 沙盒），这里**不设**。
//!
//! 只读装配（没有 durable `Session`）不注入 sink：扩展照样能装载 / 渲染，只是不落
//! 会话提交 —— 不假装有写后端。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::AppState;

/// 生产入口：源码根走 `NOUS_LIBRARY/Extension`（一处解析），产物根与它并列。
pub fn assemble_extensions(state: Arc<AppState>, db: &str) -> Arc<AppState> {
    assemble_extensions_at(state, nous_env::EXTEND.resolve(), db)
}

/// 同 [`assemble_extensions`]，但源码根由调用方给定（判据用临时沙盒，不碰真目录）。
///
/// 产物根的推导保持 #81 的形状：源码根名是 `exts` 时产物在它的 **兄弟** `artifacts/`；
/// 否则退化为根下 `artifacts/`（兼容简单布局）。
pub fn assemble_extensions_at(
    state: Arc<AppState>,
    root: impl AsRef<Path>,
    db: &str,
) -> Arc<AppState> {
    assemble_extensions_with(state, root, db, |_| {})
}

/// 同 [`assemble_extensions_at`]，但允许调用方在装配前调一次配置（判据关掉 uid 隔离这类
/// **只影响测试环境**的项；生产两个入口都不改配置）。
pub fn assemble_extensions_with(
    state: Arc<AppState>,
    root: impl AsRef<Path>,
    db: &str,
    tweak: impl FnOnce(&mut library_extend::RuntimeConfig),
) -> Arc<AppState> {
    let root = root.as_ref().to_path_buf();
    // 合仓后源码根是 `<NOUS_LIBRARY>/Extension`（名字不是 `exts`），旧的「兄弟 artifacts」
    // 推导会把**编译产物落回内容仓**。有数据根就放 `NOUS_DATA/extensions-artifacts/`，
    // 没有才退回旧推导（测试 / 简单布局）。
    let artifacts = nous_env::data_root()
        .map(|data| data.join("extensions-artifacts"))
        .unwrap_or_else(|| artifacts_for(&root));
    // #84：管理面的垃圾站住在**数据根**下（`NOUS_DATA/extend-trash`），不在内容仓里 ——
    // 卸载是这台机器做过的事，不该被 git pull 带回来；内容仓只放内容。
    // 没配 `NOUS_DATA` 时保持旧行为（进程 workdir 的 `data/extend-trash`）：
    // 不猜一个数据根，但也不让写入无处落。
    let trash = nous_env::data_root()
        .unwrap_or_else(|| PathBuf::from("data"))
        .join("extend-trash");
    let mut config = library_extend::RuntimeConfig::new(root.clone(), artifacts);
    // 删除名单与垃圾站同属数据根（`NOUS_DATA/extend/deleted.json`）：运行时扫描要跳过
    // 名单里的名字，所以路径在装配时算一次、两边共用，别让 runtime 与 admin 各推一份。
    config.deleted_file = library_extend::deleted_file(&trash);
    tweak(&mut config);
    // #159 ②：会话级 sink 由工厂按会话给（今天全库一个 Session，共用同一把写锁）。
    // 只读装配没有写后端 Session → 不注入（扩展运行时仍可装载，只是不落提交）。
    if let Some(session) = state.durable_session() {
        config.session_sinks = Some(Arc::new(
            nous_sessions::ext_store::SessionSinks::new(session, db),
        ));
    }
    config.handles.insert(
        "skills".to_string(),
        library_extend::HandleValue::dir(nous_env::SKILLS.resolve()),
    );
    config.handles.insert(
        "prompts".to_string(),
        library_extend::HandleValue::dir(nous_env::PROMPTS.resolve()),
    );
    let runtime = library_extend::Runtime::new(config);
    // 一个扩展坏了只记诊断，主进程照常监听（EX-66）。
    runtime.start_all();
    state.with_ext(runtime).with_ext_admin(root, trash)
}

/// #81 的产物根推导（与源码根并列的 `artifacts/`）。
fn artifacts_for(root: &Path) -> PathBuf {
    root.parent()
        .filter(|_| root.file_name().is_some_and(|name| name == "exts"))
        .map(|parent| parent.join("artifacts"))
        .unwrap_or_else(|| root.join("artifacts"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifacts_live_next_to_an_exts_root() {
        assert_eq!(
            artifacts_for(Path::new("/opt/Nous-extend/exts")),
            PathBuf::from("/opt/Nous-extend/artifacts")
        );
        // 根名不是 exts（简单布局）：产物在根下。
        assert_eq!(
            artifacts_for(Path::new("/tmp/sandbox")),
            PathBuf::from("/tmp/sandbox/artifacts")
        );
    }
}
