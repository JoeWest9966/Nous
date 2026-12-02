//! `EnvBridge`：把 `nous_env::ExecutionEnv`（B5 #142 的真契约面）适配成内置工具用的
//! `Legacy*` 形状（`crate::compat`）与 `MutatingEnv`。
//!
//! ## 为什么要这座桥
//!
//! 内置工具（read/write/edit/bash/...）是上游 `rpi-tools` 的原样提货，收的是
//! `Arc<dyn LegacyExecutionEnv>`；而 `nous-env` 的对外契约是另一套 shape（`Command` /
//! `ShellExecOptions` / `&Context`）。`env` 被接进工具执行后，工具得能在同一套 `env` 上跑，
//! 于是这里做一次单向翻译：**新契约 → 旧形状**（不是第二套契约，只是让冻结的实现能编译）。
//!
//! ## `id` 语义（spec §2.2 / README「Environment」）
//!
//! `edit` / `write` 靠环境的 `id` + 路径把同一文件的修改串行化。每次工具调用都新建一个
//! `env` 是允许的 —— 只要同 `id` 的 `env` 共享同一份写队列。这里按 `env.id()` 进程内共享
//! 一个 [`MutationQueueRegistry`]（本地 id = 绝对 cwd；容器 / 远端各有自己的 id）。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use nous_env::{
    Command, Context, ContextExt, CreateDirOptions, ExecutionEnv, FileContent, FileError, FileInfo,
    OutputSink, ReadTextLinesOptions, RemoveOptions, ShellExecOptions, ShellOutputInfo, ShellStream,
};

use crate::compat::{
    check_cancel_exec, FileInfo as LegacyFileInfo, LegacyExecutionEnv, LegacyFileSystem,
    LegacyShell, LegacyShellExecOptions, ShellOutput,
};
use crate::file_mutation_queue::{with_file_mutation_queue, MutationQueueRegistry, MutatingEnv};
use nous_env::{ExecutionError, FileKind};

/// 进程内按 id 共享的写队列注册表。同 id 的（可能是每次新建的）env 共用一份。
fn registries() -> &'static Mutex<HashMap<String, Arc<MutationQueueRegistry>>> {
    static REGISTRIES: OnceLock<Mutex<HashMap<String, Arc<MutationQueueRegistry>>>> = OnceLock::new();
    REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn registry_for(id: &str) -> Arc<MutationQueueRegistry> {
    let mut map = registries().lock().expect("mutation registries");
    map.entry(id.to_string())
        .or_insert_with(|| Arc::new(MutationQueueRegistry::new()))
        .clone()
}

/// `nous_env::ExecutionEnv` → 内置工具的 `Legacy*` + `MutatingEnv` 视图。
pub struct EnvBridge {
    env: Arc<dyn ExecutionEnv>,
    registry: Arc<MutationQueueRegistry>,
}

impl EnvBridge {
    pub fn new(env: Arc<dyn ExecutionEnv>) -> Self {
        let registry = registry_for(env.id());
        Self { env, registry }
    }

    /// 测试 / 诊断用：底层共享注册表的 `Arc`，按身份判等。
    pub fn registry_arc(&self) -> &Arc<MutationQueueRegistry> {
        &self.registry
    }

    /// 新契约的 `&Context`，从旧契约的 `Option<&CancellationToken>` 转。
    fn context(cancel: Option<&CancellationToken>) -> Context {
        match cancel {
            Some(token) => Context::with_cancel(token.clone()),
            None => Context::new(),
        }
    }
}

fn legacy_info(info: FileInfo) -> LegacyFileInfo {
    LegacyFileInfo {
        name: info.name,
        path: PathBuf::from(info.path),
        kind: info.kind,
        size: info.size,
        mtime_ms: info.mtime_ms,
    }
}

#[async_trait]
impl LegacyFileSystem for EnvBridge {
    fn cwd(&self) -> &Path {
        self.env.cwd()
    }

    async fn absolute_path(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.env
            .absolute_path(path, &Self::context(cancel))
            .await
            .map(PathBuf::from)
    }

    async fn join_path(
        &self,
        parts: &[&str],
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.env
            .join_path(parts, &Self::context(cancel))
            .await
            .map(PathBuf::from)
    }

    async fn read_text_file(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, FileError> {
        self.env.read_text_file(path, &Self::context(cancel)).await
    }

    async fn read_text_lines(
        &self,
        path: &str,
        max_lines: Option<usize>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<String>, FileError> {
        self.env
            .read_text_lines(
                path,
                ReadTextLinesOptions { max_lines },
                &Self::context(cancel),
            )
            .await
    }

    async fn read_binary_file(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<u8>, FileError> {
        self.env.read_binary_file(path, &Self::context(cancel)).await
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.env.write_file(path, content, &Self::context(cancel)).await
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.env.append_file(path, content, &Self::context(cancel)).await
    }

    async fn truncate_file(
        &self,
        path: &str,
        len: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.env.truncate_file(path, len, &Self::context(cancel)).await
    }

    async fn rename_file(
        &self,
        source: &str,
        destination: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.env
            .rename_file(source, destination, &Self::context(cancel))
            .await
    }

    async fn file_info(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<LegacyFileInfo, FileError> {
        self.env
            .file_info(path, &Self::context(cancel))
            .await
            .map(legacy_info)
    }

    async fn list_dir(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<LegacyFileInfo>, FileError> {
        self.env
            .list_dir(path, &Self::context(cancel))
            .await
            .map(|entries| entries.into_iter().map(legacy_info).collect())
    }

    async fn canonical_path(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.env
            .canonical_path(path, &Self::context(cancel))
            .await
            .map(PathBuf::from)
    }

    async fn exists(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, FileError> {
        self.env.exists(path, &Self::context(cancel)).await
    }

    async fn create_dir(
        &self,
        path: &str,
        recursive: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.env
            .create_dir(path, CreateDirOptions { recursive }, &Self::context(cancel))
            .await
    }

    async fn remove(
        &self,
        path: &str,
        recursive: bool,
        force: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.env
            .remove(path, RemoveOptions { recursive, force }, &Self::context(cancel))
            .await
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.env
            .create_temp_dir(prefix, &Self::context(cancel))
            .await
            .map(PathBuf::from)
    }

    async fn create_temp_file(
        &self,
        prefix: &str,
        suffix: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.env
            .create_temp_file(
                nous_env::TempFileOptions {
                    prefix: Some(prefix.to_string()),
                    suffix: Some(suffix.to_string()),
                },
                &Self::context(cancel),
            )
            .await
            .map(PathBuf::from)
    }

    async fn cleanup(&self) {
        nous_env::FileSystem::cleanup(&*self.env, &Context::new()).await;
    }
}

#[async_trait]
impl LegacyShell for EnvBridge {
    async fn exec<'a>(
        &'a self,
        command: &str,
        options: LegacyShellExecOptions<'a>,
    ) -> Result<ShellOutput, ExecutionError> {
        let LegacyShellExecOptions {
            shell: _shell,
            cwd,
            env,
            inherit_env,
            timeout,
            cancel,
            mut on_stdout,
            mut on_stderr,
        } = options;
        check_cancel_exec(cancel)?;
        let context = Self::context(cancel);
        let cwd = cwd.map(|p| p.to_string_lossy().into_owned());
        let timeout = timeout.map(|secs| Duration::from_secs_f64(secs.max(0.0)));

        // 先收集（新契约的 sink 要求 `'static`，旧契约的回调借 `'a`），再按流回放给旧回调。
        let collected = Arc::new(Mutex::new((String::new(), String::new())));
        let sink: OutputSink = {
            let collected = collected.clone();
            Arc::new(move |text: &str, _: &Context, info: &ShellOutputInfo| {
                let mut guard = collected.lock().expect("output buffer");
                match info.stream {
                    ShellStream::Stdout => guard.0.push_str(text),
                    ShellStream::Stderr => guard.1.push_str(text),
                }
            })
        };
        let exec_options = ShellExecOptions {
            cwd,
            env: env.map(|map| map.into_iter().collect::<BTreeMap<_, _>>()),
            inherit_env,
            timeout,
            on_output: Some(sink),
            spill: None,
            window: None,
        };
        let result = self
            .env
            .exec(&Command::Line(command.to_string()), &exec_options, &context)
            .await?;
        let (stdout, stderr) = collected.lock().expect("output buffer").clone();
        if let Some(callback) = on_stdout.as_mut() {
            callback(&stdout);
        }
        if let Some(callback) = on_stderr.as_mut() {
            callback(&stderr);
        }
        Ok(ShellOutput {
            stdout,
            stderr,
            exit_code: result.exit_code,
        })
    }

    async fn cleanup(&self) {
        nous_env::Shell::cleanup(&*self.env, &Context::new()).await;
    }
}

#[async_trait]
impl LegacyExecutionEnv for EnvBridge {}

impl MutatingEnv for EnvBridge {
    fn as_env(&self) -> &dyn LegacyExecutionEnv {
        self
    }

    fn mutation_registry(&self) -> &MutationQueueRegistry {
        &self.registry
    }
}

/// 只是让外部能按需判断一个 `FileKind` 是目录（工具侧偶用）。
pub fn is_directory(kind: FileKind) -> bool {
    kind == FileKind::Directory
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use nous_env_local::LocalExecutionEnv;

    fn bridge(cwd: &Path) -> Arc<EnvBridge> {
        Arc::new(EnvBridge::new(Arc::new(LocalExecutionEnv::new(cwd))))
    }

    /// 判据 B5：同 `id`（本地 = 同 cwd）的**新建** env 共享同一份写队列 —— 于是每次工具调用
    /// 新建 env 也能把同一文件的修改串行化。
    #[tokio::test]
    async fn same_id_shares_mutation_registry_across_fresh_envs() {
        let dir = tempfile::tempdir().unwrap();
        let a = bridge(dir.path());
        let b = bridge(dir.path());
        assert!(
            Arc::ptr_eq(a.registry_arc(), b.registry_arc()),
            "同 id 的两份 env 必须共享写队列"
        );
        let other = bridge(&dir.path().join("elsewhere"));
        assert!(
            !Arc::ptr_eq(a.registry_arc(), other.registry_arc()),
            "不同 id 不能共享写队列"
        );
        let _ = a.as_env();
    }

    /// 判据 B5：同 `id` 的两次写（各自独立的 `EnvBridge`，模拟 fresh-per-call）在同一文件上串行化。
    #[tokio::test(flavor = "multi_thread")]
    async fn same_id_writes_serialize_across_fresh_envs() {
        let dir = tempfile::tempdir().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let spawn = |bridge: Arc<EnvBridge>, active: Arc<AtomicUsize>, peak: Arc<AtomicUsize>| {
            tokio::spawn(async move {
                let cancel = CancellationToken::new();
                with_file_mutation_queue(&*bridge, "same.txt", &cancel, |_c| {
                    Box::pin(async move {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok::<(), FileError>(())
                    })
                })
                .await
                .unwrap();
            })
        };

        let a = spawn(bridge(dir.path()), active.clone(), peak.clone());
        let b = spawn(bridge(dir.path()), active.clone(), peak.clone());
        futures::future::join_all([a, b]).await;
        assert_eq!(peak.load(Ordering::SeqCst), 1, "同 id 同路径的写不能重叠");
    }
}
