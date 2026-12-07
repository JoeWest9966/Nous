//! 库清单（`<data>/databases/manifest.json`）的形状、校验与原子落盘。
//!
//! ## 原子写
//!
//! 清单只有一条写路径：临时文件（同目录，`.<名>.tmp-<pid>`）→ `fsync` → `rename`。
//! kill -9 落在写中途，留下的是**临时文件**，`manifest.json` 还是上一版；`Databases::open`
//! 会把残留临时文件清掉。`rename` 本身是原子的，所以「清单写半截」不会发生。
//!
//! ## 名字不当文件名
//!
//! 库 id 是**路由 key 也是目录名**，只允许小写字母 / 数字 / `-` / `_`。大写直接拒 ——
//! 这就是「大小写冲突」的闸；路径穿越（`/`、`\`、`..`）连字符白名单都过不了。
//! 显示名不是路径，只挡空、换行与超长。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::DatabasesError;

/// 库 id 的长度上限（目录名 + 路由 key 共用）。
pub const MAX_DB_ID_LEN: usize = 64;

/// 显示名的长度上限（字符数，不是字节数）。
pub const MAX_DISPLAY_NAME_LEN: usize = 64;

/// `requestId` 的长度上限。
pub const MAX_REQUEST_ID_LEN: usize = 128;

/// 清单里一条库。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseEntry {
    /// 稳定 id：路由 / 目录 / 备份清单的唯一身份。
    pub id: String,
    /// 显示名：随便改，不参与路径。
    pub display_name: String,
    /// 建库时刻（epoch 毫秒）。
    pub created_at: i64,
    /// 清单修订号：改一次 +1（PATCH 幂等的前置条件，与 pin 同口径）。
    #[serde(default)]
    pub version: i64,
    /// 上一次改动的 `requestId`（重放同 id 原样返回，不再改）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// 库清单：全局真相，只有这一份。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    #[serde(default)]
    pub databases: Vec<DatabaseEntry>,
}

/// 物理改名的 intent 记录（改名前落盘，成功后删）。崩溃对账靠它。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RenameIntent {
    pub from: String,
    pub to: String,
    pub request_id: String,
    pub at: i64,
}

/// `<root>/databases/`：清单、intents 与每库目录都住在这里。
pub fn databases_root(root: &Path) -> PathBuf {
    root.join("databases")
}

/// `<root>/databases/manifest.json`。
pub fn manifest_path(root: &Path) -> PathBuf {
    databases_root(root).join("manifest.json")
}

/// `<root>/databases/intents/`。
pub fn intents_root(root: &Path) -> PathBuf {
    databases_root(root).join("intents")
}

/// 一次只允许一个改名在飞，所以 intent 文件是固定名（用户输入不进文件名）。
pub fn intent_path(root: &Path) -> PathBuf {
    intents_root(root).join("rename.json")
}

/// `<root>/databases/<dbId>/`。
pub fn database_dir(root: &Path, id: &str) -> PathBuf {
    databases_root(root).join(id)
}

/// 旧单库的领养来源：`<root>/nous.db`（数据根下的那一份，与 `databases/` 同级）。
pub fn legacy_db_path(root: &Path) -> PathBuf {
    root.join("nous.db")
}

/// 旧单库时代跟着 `nous.db` 住的每库件。迁移只搬不拆 —— 新策略归 #179。
///
/// **SQLite 的侧车文件必须跟着主库一起搬**：`journal_mode=WAL` 下已提交事务先落
/// `nous.db-wal`，只搬主库会把它们丢在旧根上（重启后凭空消失）。顺序是「主库 → 它的
/// 侧车 → 下一份主库」，崩溃在任意一条之间都能在下次启动接着搬（见 `adopt_legacy`）。
pub const LEGACY_FILES: &[&str] = &[
    "nous.db",
    "nous.db-wal",
    "nous.db-shm",
    "nous.db-journal",
    "nous-plugins.db",
    "nous-plugins.db-wal",
    "nous-plugins.db-shm",
    "nous-plugins.db-journal",
    "archives",
    "resources",
    "credentials.json",
];

/// SQLite 侧车文件名 → 主库名（`nous.db-wal` → `nous.db`）；不是侧车返回 `None`。
pub fn sidecar_base(name: &str) -> Option<&str> {
    for suffix in ["-wal", "-shm", "-journal"] {
        if let Some(base) = name.strip_suffix(suffix) {
            return Some(base);
        }
    }
    None
}

/// 清单里的 id 是不是合法目录名 / 路由 key。
pub fn validate_db_id(raw: &str) -> Result<String, DatabasesError> {
    let id = raw.trim();
    if id.is_empty() {
        return Err(DatabasesError::InvalidId("不能空".to_string()));
    }
    if id.len() > MAX_DB_ID_LEN {
        return Err(DatabasesError::InvalidId(format!(
            "{id:?} 超过 {MAX_DB_ID_LEN} 字节"
        )));
    }
    if id == "." || id == ".." || id.contains("..") {
        return Err(DatabasesError::InvalidId(format!(
            "{id:?} 是路径穿越（..）"
        )));
    }
    if id.starts_with('.') {
        return Err(DatabasesError::InvalidId(format!(
            "{id:?} 不能以 `.` 开头（临时 / 隐藏目录）"
        )));
    }
    if id.contains('/') || id.contains('\\') {
        return Err(DatabasesError::InvalidId(format!(
            "{id:?} 带路径分隔符（不是文件名）"
        )));
    }
    let mut chars = id.chars();
    let first = chars.next().unwrap_or_default();
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(DatabasesError::InvalidId(format!(
            "{id:?} 必须以小写字母或数字开头"
        )));
    }
    if let Some(bad) = id.chars().find(|c| c.is_ascii_uppercase()) {
        return Err(DatabasesError::InvalidId(format!(
            "{id:?} 含大写字母 {bad:?}（大小写冲突一律拒）"
        )));
    }
    if let Some(bad) =
        chars.find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-' || *c == '_'))
    {
        return Err(DatabasesError::InvalidId(format!(
            "{id:?} 含非法字符 {bad:?}（只允许小写字母 / 数字 / - / _）"
        )));
    }
    Ok(id.to_string())
}

/// 显示名：不是路径，只挡空、换行与超长。
pub fn validate_display_name(raw: &str) -> Result<String, DatabasesError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(DatabasesError::InvalidDisplayName("不能空".to_string()));
    }
    if name.chars().count() > MAX_DISPLAY_NAME_LEN {
        return Err(DatabasesError::InvalidDisplayName(format!(
            "{name:?} 超过 {MAX_DISPLAY_NAME_LEN} 字"
        )));
    }
    if name.contains(['\n', '\r']) {
        return Err(DatabasesError::InvalidDisplayName(format!(
            "{name:?} 带换行"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(DatabasesError::InvalidDisplayName(format!(
            "{name:?} 带控制字符"
        )));
    }
    Ok(name.to_string())
}

/// `requestId`：幂等键，只做形状校验（不落进文件名）。
pub fn validate_request_id(raw: &str) -> Result<String, DatabasesError> {
    let id = raw.trim();
    if id.is_empty() {
        return Err(DatabasesError::InvalidRequestId("不能空".to_string()));
    }
    if id.len() > MAX_REQUEST_ID_LEN {
        return Err(DatabasesError::InvalidRequestId(format!(
            "{id:?} 超过 {MAX_REQUEST_ID_LEN} 字节"
        )));
    }
    if let Some(bad) = id
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.' || *c == ':'))
    {
        return Err(DatabasesError::InvalidRequestId(format!(
            "{id:?} 含非法字符 {bad:?}"
        )));
    }
    Ok(id.to_string())
}

/// epoch 毫秒。清单文件的 `createdAt` / intent 的 `at` 用；engine 层不读时钟就由调用方传。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// 读清单。文件不在 = 空清单（首次启动）；在但读不出来 = 明确失败，不静默重置。
pub fn read_manifest(root: &Path) -> Result<Manifest, DatabasesError> {
    let path = manifest_path(root);
    if !path.exists() {
        return Ok(Manifest::default());
    }
    let bytes = fs::read(&path)?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    Ok(manifest)
}

/// 原子写清单：临时文件 → fsync → rename → 目录 fsync。
pub fn write_manifest(root: &Path, manifest: &Manifest) -> Result<(), DatabasesError> {
    let bytes = serde_json::to_vec_pretty(manifest)?;
    write_atomic(&manifest_path(root), &bytes)
}

/// 原子写一个文件：同目录临时文件 + `fsync` + `rename`。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), DatabasesError> {
    let parent = path.parent().ok_or_else(|| {
        DatabasesError::Io(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("{} 没有父目录", path.display()),
        ))
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{file_name}.tmp-{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// 清掉崩溃留下的临时文件（只删 `.<已知名>.tmp-<pid>` 形状的文件）。
pub fn purge_temps(root: &Path) -> Result<(), DatabasesError> {
    let dir = databases_root(root);
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') && name.contains(".tmp-") {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// 读 intent（有就返回）。intent 是原子写的，读不出来 = 明确失败。
pub fn read_intent(root: &Path) -> Result<Option<RenameIntent>, DatabasesError> {
    let path = intent_path(root);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path)?;
    let intent: RenameIntent = serde_json::from_slice(&bytes)?;
    Ok(Some(intent))
}

/// 写 intent（原子）：「改名前落盘」这一句就是这里。
pub fn write_intent(root: &Path, intent: &RenameIntent) -> Result<(), DatabasesError> {
    fs::create_dir_all(intents_root(root))?;
    let bytes = serde_json::to_vec_pretty(intent)?;
    write_atomic(&intent_path(root), &bytes)
}

/// 删 intent：已经不在也算成功（对账的最后一步）。
pub fn clear_intent(root: &Path) -> Result<(), DatabasesError> {
    match fs::remove_file(intent_path(root)) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_id_rejects_traversal_and_uppercase() {
        for raw in ["../evil", "a/b", "a\\b", "..", ".hidden", "Work", "a b", ""] {
            assert!(validate_db_id(raw).is_err(), "{raw:?} 不该过");
        }
        for raw in ["default", "work", "db-1", "team_a"] {
            assert_eq!(validate_db_id(raw).unwrap(), raw);
        }
    }

    #[test]
    fn display_name_rejects_empty_and_newline() {
        assert!(validate_display_name("  ").is_err());
        assert!(validate_display_name("a\nb").is_err());
        assert_eq!(validate_display_name(" 工作 ").unwrap(), "工作");
    }

    /// 主库与它的 SQLite 侧车（`-wal` / `-shm` / `-journal`）一份都不能漏。
    #[test]
    fn legacy_sidecars_are_all_covered_by_the_adoption_list() {
        for name in [
            "nous.db-wal",
            "nous.db-shm",
            "nous.db-journal",
            "nous-plugins.db-wal",
            "nous-plugins.db-shm",
            "nous-plugins.db-journal",
        ] {
            assert!(LEGACY_FILES.contains(&name), "领养清单没写 {name}");
            let base = sidecar_base(name).expect("sidecar_base 应认得侧车");
            assert!(
                LEGACY_FILES.contains(&base),
                "侧车 {name} 的主库 {base} 不在清单里"
            );
        }
        assert_eq!(sidecar_base("nous.db"), None);
    }
}
