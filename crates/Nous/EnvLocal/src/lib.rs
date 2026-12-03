//! `LocalExecutionEnv`：`nous_env::FileSystem` + `nous_env::Shell` 的本地实现。
//!
//! B5 #142 的目的：把 `nous-env` 的两张 trait 面真正落到一个真后端上 —— 真实文件系统
//! （`std::fs`）与真实进程（`tokio::process`），于是 `env-conformance` 能在**真后端**上
//! 跑绿，而不是拿一个假后端糊过去（`docs/not-ported.md` 的等待条件在这兑现）。
//!
//! ## 这一层负责什么
//!
//! - 必需 14 个文件方法 + `read_binary_file` / `append_file` / `truncate_file` /
//!   `flush_file` / `canonical_path` / `read_text_lines`；
//! - 三个原语：`open_binary_reader`（按字节区间读 / 扫描行）、`open_dir_reader`（分页列目录）、
//!   `exec`（命令行走 shell、argv 直接 exec，逐块标出是哪条流）；
//! - 可选 `list_files`：任意深度、跳过 git ignore、到界 `truncated`。
//!
//! ## 不负责
//!
//! - `watch` 仍返回 `not_supported`（可选能力；原生文件监听的 9 个 watch 用例不在 B5 范围）。
//! - 不实现远程沙箱 / 容器后端（那是 `env-ssh` 与外围插件）。
//! - `id` 只是「这个命名空间」的稳定标识（本地 = 绝对 cwd）：`edit` / `write` 靠它 +
//!   路径把同一文件的修改串行化（共享队列在 `nous-tools` 的 `EnvBridge`）。

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};

use async_trait::async_trait;

use nous_env::{
    io_to_file_error, BinaryReader, Command, Context, ContextExt, CreateDirOptions, DirPage,
    DirReader, ExecutionError, ExecutionErrorCode, FileContent, FileError, FileErrorCode, FileInfo,
    FileKind, FileListEntry, FileListing, FileSystem, LineScan, ListFilesOptions,
    OpenBinaryReaderOptions, OutputSink, ReadTextLinesOptions, RemoveOptions, ScanLinesOptions,
    Shell, ShellExecOptions, ShellExecResult, ShellOutputInfo, ShellStream, TempFileOptions,
};

/// 本地执行环境。
pub struct LocalExecutionEnv {
    /// 文件命名空间标识：本地用绝对 cwd。同 id 见到同一批文件的同一路径。
    id: String,
    cwd: PathBuf,
}

impl LocalExecutionEnv {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = normalize(&cwd.into());
        Self {
            id: format!("local:{}", cwd.display()),
            cwd,
        }
    }

    /// 便捷别名（判据 / 测试用）。
    pub fn with_cwd(cwd: impl Into<PathBuf>) -> Self {
        Self::new(cwd)
    }

    pub fn id_string(&self) -> &str {
        &self.id
    }

    /// 把契约面的路径解析成被寻址的绝对路径（纯函数，不碰盘）。
    fn resolve(&self, path: &str) -> PathBuf {
        let trimmed = path.trim();
        if let Some(rest) = trimmed.strip_prefix("file://") {
            return normalize(Path::new(rest));
        }
        if trimmed == "~" {
            return home().unwrap_or_else(|| self.cwd.clone());
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            if let Some(home) = home() {
                return normalize(&home.join(rest));
            }
        }
        let raw = PathBuf::from(trimmed);
        if raw.is_absolute() {
            normalize(&raw)
        } else {
            normalize(&self.cwd.join(raw))
        }
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// 词法归一：消掉 `.` 与 `..`，不碰盘。
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn kind_of(meta: &std::fs::Metadata) -> FileKind {
    let ft = meta.file_type();
    if ft.is_symlink() {
        FileKind::Symlink
    } else if ft.is_dir() {
        FileKind::Directory
    } else {
        FileKind::File
    }
}

fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn info_from(path: &Path, meta: &std::fs::Metadata) -> FileInfo {
    FileInfo {
        name: path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        kind: kind_of(meta),
        size: meta.len(),
        mtime_ms: mtime_ms(meta),
    }
}

// ───────────────────────────── FileSystem ─────────────────────────────

#[async_trait]
impl FileSystem for LocalExecutionEnv {
    fn id(&self) -> &str {
        &self.id
    }

    fn cwd(&self) -> &Path {
        &self.cwd
    }

    async fn absolute_path(&self, path: &str, _context: &Context) -> Result<String, FileError> {
        Ok(self.resolve(path).to_string_lossy().into_owned())
    }

    async fn join_path(&self, parts: &[&str], _context: &Context) -> Result<String, FileError> {
        Ok(parts.join("/"))
    }

    async fn read_text_file(&self, path: &str, context: &Context) -> Result<String, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        std::fs::read_to_string(&resolved).map_err(|e| io_to_file_error(e, Some(path)))
    }

    async fn read_binary_file(&self, path: &str, context: &Context) -> Result<Vec<u8>, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        std::fs::read(&resolved).map_err(|e| io_to_file_error(e, Some(path)))
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_to_file_error(e, Some(path)))?;
        }
        std::fs::write(&resolved, content.as_bytes()).map_err(|e| io_to_file_error(e, Some(path)))
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_to_file_error(e, Some(path)))?;
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&resolved)
            .map_err(|e| io_to_file_error(e, Some(path)))?;
        file.write_all(content.as_bytes())
            .map_err(|e| io_to_file_error(e, Some(path)))
    }

    async fn truncate_file(
        &self,
        path: &str,
        size: u64,
        context: &Context,
    ) -> Result<(), FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(&resolved)
            .map_err(|e| io_to_file_error(e, Some(path)))?;
        file.set_len(size).map_err(|e| io_to_file_error(e, Some(path)))
    }

    async fn flush_file(&self, path: &str, context: &Context) -> Result<(), FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&resolved)
            .map_err(|e| io_to_file_error(e, Some(path)))?;
        file.sync_all().map_err(|e| io_to_file_error(e, Some(path)))
    }

    async fn exists(&self, path: &str, context: &Context) -> Result<bool, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        match std::fs::symlink_metadata(&resolved) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_to_file_error(e, Some(path))),
        }
    }

    async fn file_info(&self, path: &str, context: &Context) -> Result<FileInfo, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let meta =
            std::fs::symlink_metadata(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        Ok(info_from(&resolved, &meta))
    }

    async fn list_dir(&self, path: &str, context: &Context) -> Result<Vec<FileInfo>, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let mut out = Vec::new();
        let entries = std::fs::read_dir(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        for entry in entries {
            let entry = entry.map_err(|e| io_to_file_error(e, Some(path)))?;
            let child = resolved.join(entry.file_name());
            let meta = match std::fs::symlink_metadata(&child) {
                Ok(m) => m,
                Err(_) => continue,
            };
            out.push(info_from(&child, &meta));
        }
        Ok(out)
    }

    async fn create_dir(
        &self,
        path: &str,
        options: CreateDirOptions,
        context: &Context,
    ) -> Result<(), FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let result = if options.recursive {
            std::fs::create_dir_all(&resolved)
        } else {
            std::fs::create_dir(&resolved)
        };
        result.map_err(|e| io_to_file_error(e, Some(path)))
    }

    async fn remove(
        &self,
        path: &str,
        options: RemoveOptions,
        context: &Context,
    ) -> Result<(), FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let meta = match std::fs::symlink_metadata(&resolved) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if options.force {
                    return Ok(());
                }
                return Err(io_to_file_error(e, Some(path)));
            }
            Err(e) => return Err(io_to_file_error(e, Some(path))),
        };
        let result = if meta.file_type().is_dir() {
            if options.recursive {
                std::fs::remove_dir_all(&resolved)
            } else {
                std::fs::remove_dir(&resolved)
            }
        } else {
            std::fs::remove_file(&resolved)
        };
        match result {
            Ok(()) => Ok(()),
            Err(e) if options.force && e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_to_file_error(e, Some(path))),
        }
    }

    async fn rename_file(
        &self,
        source: &str,
        destination: &str,
        context: &Context,
    ) -> Result<(), FileError> {
        context.check()?;
        let from = self.resolve(source);
        let to = self.resolve(destination);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_to_file_error(e, Some(destination)))?;
        }
        std::fs::rename(&from, &to).map_err(|e| io_to_file_error(e, Some(source)))
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        context: &Context,
    ) -> Result<String, FileError> {
        context.check()?;
        let prefix = prefix.unwrap_or("tmp-");
        let dir = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).map_err(|e| io_to_file_error(e, None))?;
        Ok(dir.to_string_lossy().into_owned())
    }

    async fn create_temp_file(
        &self,
        options: TempFileOptions,
        context: &Context,
    ) -> Result<String, FileError> {
        context.check()?;
        let path = std::env::temp_dir().join(format!(
            "{}{}{}",
            options.prefix(),
            uuid::Uuid::new_v4().simple(),
            options.suffix()
        ));
        std::fs::write(&path, b"").map_err(|e| io_to_file_error(e, None))?;
        Ok(path.to_string_lossy().into_owned())
    }

    async fn cleanup(&self, _context: &Context) {
        // 本地环境的「清理」是杀还在跑的命令：由 `Shell::cleanup` 承担。
    }

    async fn canonical_path(&self, path: &str, context: &Context) -> Result<String, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let canonical =
            std::fs::canonicalize(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        Ok(canonical.to_string_lossy().into_owned())
    }

    async fn read_text_lines(
        &self,
        path: &str,
        options: ReadTextLinesOptions,
        context: &Context,
    ) -> Result<Vec<String>, FileError> {
        context.check()?;
        let text = self.read_text_file(path, context).await?;
        let mut lines: Vec<String> = text.split('\n').map(|line| line.to_string()).collect();
        if text.ends_with('\n') {
            lines.pop();
        }
        if let Some(max) = options.max_lines {
            lines.truncate(max);
        }
        Ok(lines)
    }

    async fn open_binary_reader(
        &self,
        path: &str,
        options: OpenBinaryReaderOptions,
        context: &Context,
    ) -> Result<Box<dyn BinaryReader>, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let meta =
            std::fs::symlink_metadata(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        if meta.file_type().is_dir() {
            return Err(FileError::new(
                FileErrorCode::IsDirectory,
                "open_binary_reader on a directory",
            )
            .with_path(path));
        }
        if options.no_follow && meta.file_type().is_symlink() {
            return Err(FileError::new(
                FileErrorCode::Invalid,
                "open_binary_reader refused a symbolic link (noFollow)",
            )
            .with_path(path));
        }
        let file = std::fs::File::open(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        let meta = file.metadata().map_err(|e| io_to_file_error(e, Some(path)))?;
        Ok(Box::new(LocalBinaryReader {
            info: info_from(&resolved, &meta),
            file,
            closed: AtomicBool::new(false),
        }))
    }

    async fn open_dir_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn DirReader>, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let meta =
            std::fs::symlink_metadata(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        let meta = if meta.file_type().is_symlink() {
            std::fs::metadata(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?
        } else {
            meta
        };
        if !meta.is_dir() {
            return Err(FileError::new(
                FileErrorCode::NotDirectory,
                "open_dir_reader on a non-directory",
            )
            .with_path(path));
        }
        let mut names = Vec::new();
        let entries = std::fs::read_dir(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        for entry in entries {
            let entry = entry.map_err(|e| io_to_file_error(e, Some(path)))?;
            names.push(resolved.join(entry.file_name()));
        }
        Ok(Box::new(LocalDirReader {
            names,
            index: Mutex::new(0),
            closed: AtomicBool::new(false),
        }))
    }

    async fn list_files(
        &self,
        path: &str,
        options: ListFilesOptions,
        context: &Context,
    ) -> Result<FileListing, FileError> {
        context.check()?;
        let resolved = self.resolve(path);
        let meta =
            std::fs::symlink_metadata(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?;
        let meta = if meta.file_type().is_symlink() {
            std::fs::metadata(&resolved).map_err(|e| io_to_file_error(e, Some(path)))?
        } else {
            meta
        };
        if !meta.is_dir() {
            return Err(FileError::new(
                FileErrorCode::NotDirectory,
                "list_files on a non-directory",
            )
            .with_path(path));
        }
        list_files_impl(&resolved, &options, context)
    }
}

// ───────────────────────────── BinaryReader ─────────────────────────────

struct LocalBinaryReader {
    info: FileInfo,
    file: std::fs::File,
    closed: AtomicBool,
}

fn read_at(file: &std::fs::File, offset: u64, length: usize) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; length];
    let mut total = 0usize;
    while total < length {
        let n = file.read_at(&mut buf[total..], offset + total as u64)?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    Ok(buf)
}

#[async_trait]
impl BinaryReader for LocalBinaryReader {
    async fn info(&self, context: &Context) -> Result<FileInfo, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(FileError::new(FileErrorCode::Invalid, "reader is closed"));
        }
        context.check()?;
        Ok(self.info.clone())
    }

    async fn read(
        &self,
        offset: u64,
        length: usize,
        context: &Context,
    ) -> Result<Vec<u8>, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(FileError::new(FileErrorCode::Invalid, "reader is closed"));
        }
        context.check()?;
        if length == 0 || offset >= self.info.size {
            return Ok(Vec::new());
        }
        read_at(&self.file, offset, length).map_err(|e| io_to_file_error(e, Some(&self.info.path)))
    }

    async fn scan_lines(
        &self,
        options: ScanLinesOptions,
        context: &Context,
    ) -> Result<LineScan, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(FileError::new(FileErrorCode::Invalid, "reader is closed"));
        }
        context.check()?;
        if let Some(end) = options.end_line {
            if end <= options.start_line {
                return Err(FileError::new(
                    FileErrorCode::Invalid,
                    "scan_lines: endLine <= startLine",
                ));
            }
        }
        let bytes = read_at(&self.file, 0, self.info.size as usize)
            .map_err(|e| io_to_file_error(e, Some(&self.info.path)))?;
        Ok(scan_lines(&bytes, options))
    }

    async fn close(&self, _context: &Context) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// 在整份字节上按 `scan_lines` 的语义定位行区间（与 TS `decode + split` 口径一致）。
fn scan_lines(bytes: &[u8], options: ScanLinesOptions) -> LineScan {
    let newline_offsets: Vec<usize> = bytes
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .map(|(i, _)| i)
        .collect();
    let newlines = newline_offsets.len() as u64;
    let line_count = newline_offsets.len() + 1;

    let line_start = |k: usize| -> usize {
        if k == 0 {
            0
        } else if k - 1 < newline_offsets.len() {
            newline_offsets[k - 1] + 1
        } else {
            bytes.len()
        }
    };
    let line_end = |k: usize| -> usize {
        if k < newline_offsets.len() {
            newline_offsets[k]
        } else {
            bytes.len()
        }
    };

    let start_line = options.start_line;
    if start_line >= line_count {
        return LineScan {
            newlines,
            start: bytes.len() as u64,
            end: bytes.len() as u64,
            first_line_end: bytes.len() as u64,
            last_line_start: bytes.len() as u64,
            selected_bytes: 0,
            first_line_bytes: 0,
        };
    }
    let end_line = options.end_line.unwrap_or(line_count);
    let last_index = (end_line - 1).min(line_count - 1);

    let start = line_start(start_line);
    let end = line_end(last_index);
    let first_line_end = line_end(start_line);
    let last_line_start = line_start(last_index);

    let selected_text = decode_range(bytes, start, end, start == 0);
    let first_text = decode_range(bytes, start, first_line_end, start == 0);

    LineScan {
        newlines,
        start: start as u64,
        end: end as u64,
        first_line_end: first_line_end as u64,
        last_line_start: last_line_start as u64,
        selected_bytes: selected_text.len() as u64,
        first_line_bytes: first_text.len() as u64,
    }
}

/// 解一段 UTF-8；`strip_bom` = 这段从文件头开始时剥掉开头 BOM（等价 TextDecoder
/// `ignoreBOM=false`，只对从 0 起的段生效）。
fn decode_range(bytes: &[u8], start: usize, end: usize, strip_bom: bool) -> String {
    let mut slice = &bytes[start.min(bytes.len())..end.min(bytes.len())];
    if strip_bom && slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
        slice = &slice[3..];
    }
    String::from_utf8_lossy(slice).into_owned()
}

// ───────────────────────────── DirReader ─────────────────────────────

struct LocalDirReader {
    names: Vec<PathBuf>,
    index: Mutex<usize>,
    closed: AtomicBool,
}

#[async_trait]
impl DirReader for LocalDirReader {
    async fn next(&self, max_entries: usize, context: &Context) -> Result<DirPage, FileError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(FileError::new(FileErrorCode::Invalid, "directory reader is closed"));
        }
        if max_entries == 0 {
            return Err(FileError::new(FileErrorCode::Invalid, "max_entries must be positive"));
        }
        context.check()?;
        let mut index = self.index.lock().expect("dir reader index");
        let mut entries = Vec::new();
        while *index < self.names.len() && entries.len() < max_entries {
            let path = &self.names[*index];
            *index += 1;
            // 枚举期间被删掉的条目跳过；symlink 按 symlink 报，不跟随。
            let meta = match std::fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            entries.push(info_from(path, &meta));
        }
        let done = *index >= self.names.len();
        Ok(DirPage { entries, done })
    }

    async fn close(&self, _context: &Context) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

// ───────────────────────────── list_files ─────────────────────────────

/// 一条 gitignore / exclude 规则。
struct IgnoreRule {
    /// 规则所在目录（相对匹配根的前缀，空 = 根）。
    base: PathBuf,
    pattern: String,
    negated: bool,
    dir_only: bool,
}

fn load_gitignore(dir: &Path, base: &Path, into: &mut Vec<IgnoreRule>) {
    let path = dir.join(".gitignore");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        push_rule(trimmed, base, into);
    }
}

fn push_rule(raw: &str, base: &Path, into: &mut Vec<IgnoreRule>) {
    let (negated, mut body) = match raw.strip_prefix('!') {
        Some(rest) => (true, rest.to_string()),
        None => (false, raw.to_string()),
    };
    if body.ends_with('/') {
        body.pop();
    }
    if body.starts_with('/') {
        body.remove(0);
    }
    if body.is_empty() {
        return;
    }
    into.push(IgnoreRule {
        base: base.to_path_buf(),
        pattern: body,
        negated,
        dir_only: raw.ends_with('/'),
    });
}

/// 判断 `rel`（相对 git 工作树根）是否被这组规则忽略；后匹配者胜（含 `!` 反忽略）。
fn is_ignored(rel: &Path, is_dir: bool, rules: &[IgnoreRule]) -> bool {
    let name = rel
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut ignored = false;
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        let sub = if rule.base.as_os_str().is_empty() {
            Some(rel)
        } else {
            rel.strip_prefix(&rule.base).ok()
        };
        let Some(sub) = sub else { continue };
        let matched = if rule.pattern.contains('/') {
            glob_match(&rule.pattern, &sub.to_string_lossy())
        } else {
            glob_match(&rule.pattern, &name)
        };
        if matched {
            ignored = !rule.negated;
        }
    }
    ignored
}

/// `*` / `?` 通配（`*` 不跨 `/`），字符级回溯。
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

struct WalkState<'a> {
    root: &'a Path,
    work_tree: Option<&'a Path>,
    options: &'a ListFilesOptions,
    entries: Vec<FileListEntry>,
    bytes: usize,
    truncated: bool,
    rules: Vec<IgnoreRule>,
}

fn list_files_impl(
    root: &Path,
    options: &ListFilesOptions,
    context: &Context,
) -> Result<FileListing, FileError> {
    let work_tree = if options.gitignore {
        find_work_tree(root)
    } else {
        None
    };
    let mut state = WalkState {
        root,
        work_tree: work_tree.as_deref(),
        options,
        entries: Vec::new(),
        bytes: 0,
        truncated: false,
        rules: Vec::new(),
    };
    if let Some(wt) = state.work_tree {
        // 全局 exclude（最低优先级）。
        if let Ok(text) = std::fs::read_to_string(wt.join(".git/info/exclude")) {
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                push_rule(trimmed, Path::new(""), &mut state.rules);
            }
        }
        // 从工作树根到匹配根沿途的 .gitignore（越深优先级越高）。
        let root_base = root.strip_prefix(wt).unwrap_or(Path::new("")).to_path_buf();
        load_gitignore(wt, Path::new(""), &mut state.rules);
        let mut acc = PathBuf::new();
        for part in root_base.components() {
            if let Component::Normal(name) = part {
                acc = acc.join(name);
                load_gitignore(&wt.join(&acc), &acc, &mut state.rules);
            }
        }
    }

    walk(root, &mut state, context)?;
    Ok(FileListing {
        entries: state.entries,
        truncated: state.truncated,
    })
}

fn walk(dir: &Path, state: &mut WalkState, context: &Context) -> Result<(), FileError> {
    context.check()?;
    let read = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    let mut names: Vec<std::ffi::OsString> = Vec::new();
    for entry in read {
        if let Ok(entry) = entry {
            names.push(entry.file_name());
        }
    }
    names.sort();

    for name in names {
        if state.truncated {
            return Ok(());
        }
        let name_str = name.to_string_lossy().into_owned();
        if name_str == ".git" {
            continue;
        }
        let path = dir.join(&name);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let kind = kind_of(&meta);
        let is_dir = kind == FileKind::Directory;

        if !state.options.hidden && name_str.starts_with('.') {
            continue;
        }
        if state.options.exclude.iter().any(|ex| ex == &name_str) {
            continue;
        }
        if let Some(wt) = state.work_tree {
            if let Ok(rel) = path.strip_prefix(wt) {
                if is_ignored(rel, is_dir, &state.rules) {
                    continue;
                }
            }
        }

        let rel = path
            .strip_prefix(state.root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let cost = rel.len() + 2;
        if state.entries.len() >= state.options.max_entries || state.bytes + cost > state.options.max_bytes {
            state.truncated = true;
            return Ok(());
        }
        state.bytes += cost;
        state.entries.push(FileListEntry { path: rel, kind });

        if is_dir {
            // 进目录前把它的 .gitignore 压进规则栈（base 相对工作树根），出来再弹掉。
            let before = state.rules.len();
            if let Some(wt) = state.work_tree {
                if let Ok(base) = path.strip_prefix(wt) {
                    load_gitignore(&path, base, &mut state.rules);
                }
            }
            walk(&path, state, context)?;
            state.rules.truncate(before);
        }
    }
    Ok(())
}

fn find_work_tree(root: &Path) -> Option<PathBuf> {
    let mut current = Some(root);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

// ───────────────────────────── Shell ─────────────────────────────

#[async_trait]
impl Shell for LocalExecutionEnv {
    async fn exec(
        &self,
        command: &Command,
        options: &ShellExecOptions,
        context: &Context,
    ) -> Result<ShellExecResult, ExecutionError> {
        context.check_exec()?;
        let cwd = match &options.cwd {
            Some(dir) => self.resolve(dir),
            None => self.cwd.clone(),
        };
        if !cwd.exists() {
            return Err(ExecutionError::new(
                ExecutionErrorCode::SpawnError,
                format!("Working directory does not exist: {}", cwd.display()),
            ));
        }

        let (program, args) = match command {
            Command::Line(line) => ("sh".to_string(), vec!["-c".to_string(), line.clone()]),
            Command::Argv(argv) => {
                if argv.is_empty() {
                    return Err(ExecutionError::new(
                        ExecutionErrorCode::SpawnError,
                        "empty argv",
                    ));
                }
                (argv[0].clone(), argv[1..].to_vec())
            }
        };

        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&args);
        cmd.current_dir(&cwd);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        if !options.inherit_env {
            cmd.env_clear();
        }
        if let Some(env) = &options.env {
            for (key, value) in env {
                cmd.env(key, value);
            }
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|error| {
            ExecutionError::new(
                ExecutionErrorCode::SpawnError,
                format!("failed to spawn {program}: {error}"),
            )
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let out_task = stdout.map(|pipe| spawn_stream_reader(pipe, ShellStream::Stdout, options.on_output.clone(), context.clone()));
        let err_task = stderr.map(|pipe| spawn_stream_reader(pipe, ShellStream::Stderr, options.on_output.clone(), context.clone()));

        let deadline = options.timeout.map(|d| Instant::now() + d);
        let outcome: Result<std::process::ExitStatus, ExecutionError> = loop {
            if context.is_cancelled() {
                let _ = child.start_kill();
                let _ = child.wait().await;
                break Err(ExecutionError::aborted());
            }
            if let Some(deadline) = deadline {
                if Instant::now() >= deadline {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    break Err(ExecutionError::timeout(
                        options.timeout.unwrap_or_default().as_secs().max(1),
                    ));
                }
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
                Err(error) => {
                    break Err(ExecutionError::new(
                        ExecutionErrorCode::Unknown,
                        format!("wait failed: {error}"),
                    ))
                }
            }
        };

        if let Some(task) = out_task {
            let _ = task.await;
        }
        if let Some(task) = err_task {
            let _ = task.await;
        }

        let status = outcome?;
        let exit_code = status.code().unwrap_or(-1);
        Ok(ShellExecResult {
            exit_code,
            spill_path: None,
        })
    }

    async fn cleanup(&self, _context: &Context) {
        // 本地环境不跟踪跨调用子进程；`exec` 会在超时 / 取消时杀掉自己的进程。
    }
}

fn spawn_stream_reader<R>(
    mut pipe: R,
    stream: ShellStream,
    sink: Option<OutputSink>,
    context: Context,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 8192];
        loop {
            let read = pipe.read(&mut buf).await;
            let n = match read {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            if let Some(sink) = &sink {
                // 逐块解码（跨块的半个多字节字符可能被替换成 U+FFFD；ASCII 输出无损）。
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                if !text.is_empty() {
                    sink(
                        &text,
                        &context,
                        &ShellOutputInfo {
                            stream,
                            skipped: None,
                        },
                    );
                }
            }
        }
    })
}
