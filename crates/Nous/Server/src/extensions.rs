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

/// 生产入口：源码根走 `NOUS_EXTEND`（一处解析），产物根与它并列。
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
    // #159 ②：单库——会话级 sink 绑这一条 Session。多库装配走 `assemble_extensions_with_sinks`。
    let sinks = state.durable_session().map(|session| {
        Arc::new(nous_sessions::ext_store::SessionSinks::new(session, db))
            as Arc<dyn library_extend::SessionSinkFactory>
    });
    assemble_extensions_inner(state, root, sinks, tweak)
}

/// 多库（#176）：审计 sink 由调用方给（按库选提交线的 router）。扩展运行时仍全局一份。
pub fn assemble_extensions_with_sinks(
    state: Arc<AppState>,
    root: impl AsRef<Path>,
    sinks: Option<Arc<dyn library_extend::SessionSinkFactory>>,
    tweak: impl FnOnce(&mut library_extend::RuntimeConfig),
) -> Arc<AppState> {
    assemble_extensions_inner(state, root, sinks, tweak)
}

fn assemble_extensions_inner(
    state: Arc<AppState>,
    root: impl AsRef<Path>,
    sinks: Option<Arc<dyn library_extend::SessionSinkFactory>>,
    tweak: impl FnOnce(&mut library_extend::RuntimeConfig),
) -> Arc<AppState> {
    let root = root.as_ref().to_path_buf();
    let artifacts = artifacts_for(&root);
    let mut config = library_extend::RuntimeConfig::new(root.clone(), artifacts);
    tweak(&mut config);
    // #159 ②：会话级 sink 由工厂按会话给。只读装配没有写后端 Session → 不注入
    // （扩展运行时仍可装载，只是不落提交）。多库时 sinks 是按库选提交线的 router。
    if let Some(factory) = sinks {
        config.session_sinks = Some(factory);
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
    // #84：管理面的垃圾站住在进程 workdir/data 下，不在私库里（不随发布走）。
    let trash = PathBuf::from("data").join("extend-trash");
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
