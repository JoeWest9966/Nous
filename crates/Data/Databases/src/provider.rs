//! `StorageProvider` 缝：**协议只认库 id，不认文件路径**。
//!
//! 今天只有一个实现（本地文件：`<root>/databases/<id>/nous.db`）。将来 Cloudflare
//! Durable Object 那一版换这里，`/v1/databases*` 与库维度路由一个字都不动 —— 它们只把
//! `dbId` 交进来，不拼路径。
//!
//! 注意：`Storage` 同一份文件只许一个 owner（上游 README「One process writes a storage
//! at a time」）。本 trait **不**做「同一 id 只开一次」的登记；那份账本归 #176 的
//! `DatabaseRuntime` 束（每个库一份，进程内唯一）。

use std::path::{Path, PathBuf};

use pi_durable::Storage;

use crate::error::DatabasesError;
use crate::manifest;

/// 库 id → 一份打开的 `Storage`。
pub trait StorageProvider: Send + Sync {
    /// 打开一份库。实现负责从 `dbId` 推出后端地址（本地文件 / 未来的 DO）。
    fn open(&self, db_id: &str) -> Result<Storage, DatabasesError>;
}

/// 本地文件实现：`<data root>/databases/<dbId>/nous.db`。
#[derive(Debug, Clone)]
pub struct LocalStorageProvider {
    root: PathBuf,
}

impl LocalStorageProvider {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 一份库的目录（`<root>/databases/<dbId>/`）。
    pub fn database_dir(&self, db_id: &str) -> PathBuf {
        manifest::database_dir(&self.root, db_id)
    }

    /// 一份库的 durable 文件（`<root>/databases/<dbId>/nous.db`）。
    pub fn durable_path(&self, db_id: &str) -> PathBuf {
        self.database_dir(db_id).join("nous.db")
    }
}

impl StorageProvider for LocalStorageProvider {
    fn open(&self, db_id: &str) -> Result<Storage, DatabasesError> {
        let id = manifest::validate_db_id(db_id)?;
        let path = self.durable_path(&id);
        // 新建库的目录里还没有 `nous.db`：写模式打开会建库 / 迁移，所以不在这里做
        // 「文件必须已存在」的闸。目录不在时由 sqlite 层明确报错。
        Storage::open(&path).map_err(|error| {
            // #176：schema 比代码新是「不想起」（拒绝启动 78），不能当普通打开失败（2）。
            if error.is_schema_too_new() {
                DatabasesError::SchemaTooNew(error.to_string())
            } else {
                DatabasesError::Storage(error.to_string())
            }
        })
    }
}
