//! #179：**按库**整库备份 / 健康检查（`--backup` / `--backup-all` / `--check-all`）。
//!
//! 一份库要能**整库恢复**，光备 `nous.db` 不够：`nous-plugins.db`（触发器 / fires / 模板
//! 修订）、`archives/`（会话世代）、`resources/`（附件）、`credentials.json` 都在
//! `<data root>/databases/<dbId>/` 里。这里把整份库目录收进 `dest/<dbId>/`，再原子就位。
//!
//! ## 崩溃语义：临时目录 + rename
//!
//! 每份库先写到 `dest/.<dbId>.tmp-<pid>/`，全部写完再 `rename` 成 `dest/<dbId>/`。
//! 「写完临时目录、rename 之前」被 kill -9：最终目录要么是上一份完整备份、要么根本不存在，
//! **永远不会是半份**。临时目录名带 `.tmp-`，可被清理（与 `data_databases` 的原子写同一路数）。
//!
//! ## 旧单库（迁移前）
//!
//! 多库第一次部署时，新二进制还没把旧 `<root>/nous.db` 领养进 `databases/default/`，
//! 清单也可能还不存在。这里对 `default` 兜底：`<root>/databases/default/` 不在、而
//! `<root>/nous.db` 在 → 直接把数据根当 default 的库目录（只取它那几个每库件，不递归
//! `databases/`），这样升级前后都能备出一份完整快照。

use std::fs;
use std::path::{Path, PathBuf};

use data_databases::manifest;

/// 一份库备份的结果：id、落点、两份 SQLite 的字节数（给 manifest 记账）。
#[derive(Debug, Clone)]
pub struct DatabaseBackup {
    pub id: String,
    pub dest: PathBuf,
    pub durable_bytes: u64,
    pub plugins_bytes: u64,
}

/// 一份库的 `--check` 结果：durable 与 plugins 各自的 schema 版本（不存在 = `None`）。
#[derive(Debug, Clone)]
pub struct CheckReport {
    pub id: String,
    pub durable_schema: Option<u32>,
    pub plugins_schema: Option<u32>,
}

/// 清单里的库 id（稳定排序）。清单空时兜底：先看旧单库，再扫 `databases/*/nous.db`。
pub fn database_ids(data_root: &Path) -> Result<Vec<String>, String> {
    let manifest = manifest::read_manifest(data_root)
        .map_err(|error| format!("read manifest {}: {error}", data_root.display()))?;
    let mut ids: Vec<String> = manifest
        .databases
        .into_iter()
        .map(|entry| entry.id)
        .collect();
    if ids.is_empty() {
        // 迁移前：旧单库还在数据根上。
        if data_root.join("nous.db").exists() {
            ids.push("default".to_string());
        } else {
            // 清单丢了但库目录还在：按目录兜底（与 `Databases::open` 的「目录有清单无=领养」同精神）。
            let root = manifest::databases_root(data_root);
            if let Ok(entries) = fs::read_dir(&root) {
                for entry in entries.flatten() {
                    if entry.path().join("nous.db").exists() {
                        if let Some(name) = entry.file_name().to_str() {
                            ids.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
    ids.sort();
    Ok(ids)
}

/// 一份库的源目录：迁移后是 `databases/<id>/`，迁移前 `default` 落在数据根本身。
fn source_dir(data_root: &Path, id: &str) -> PathBuf {
    let dir = manifest::database_dir(data_root, id);
    // 真正的库文件在 `databases/<id>/` 里 → 用新布局。
    if dir.join("nous.db").exists() {
        return dir;
    }
    // 新目录在但库还没搬进去（迁移半截）：旧单库仍在数据根 → 以旧根为准，别备空。
    if id == "default" && data_root.join("nous.db").exists() {
        return data_root.to_path_buf();
    }
    dir
}

/// 递归复制目录，返回复制的字节数（源不在 = 0）。符号链接跳过（库目录里没有）。
fn copy_dir_all(src: &Path, dst: &Path) -> Result<u64, String> {
    if !src.exists() {
        return Ok(0);
    }
    fs::create_dir_all(dst).map_err(|error| format!("mkdir {}: {error}", dst.display()))?;
    let mut total = 0u64;
    let entries =
        fs::read_dir(src).map_err(|error| format!("readdir {}: {error}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("readdir {}: {error}", src.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("file type {}: {error}", entry.path().display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            total += copy_dir_all(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to).map_err(|error| format!("copy {}: {error}", from.display()))?;
            total += fs::metadata(&to).map(|m| m.len()).unwrap_or(0);
        }
    }
    Ok(total)
}

fn copy_optional_file(source: &Path, dest: &Path) -> Result<(), String> {
    if source.exists() {
        fs::copy(source, dest).map_err(|error| format!("copy {}: {error}", source.display()))?;
    }
    Ok(())
}

/// 备份一份库到 `dest_root/<id>/`。
pub fn backup_database(
    data_root: &Path,
    id: &str,
    dest_root: &Path,
) -> Result<DatabaseBackup, String> {
    let fail = std::env::var("NOUS_TEST_BACKUP_FAIL_AFTER_WRITE").ok();
    backup_database_inner(data_root, id, dest_root, fail.as_deref())
}

/// `--backup-all`：按清单逐库整库备份，返回每库结果（给 deploy 记 manifest）。
pub fn backup_all(data_root: &Path, dest_root: &Path) -> Result<Vec<DatabaseBackup>, String> {
    let fail = std::env::var("NOUS_TEST_BACKUP_FAIL_AFTER_WRITE").ok();
    backup_all_inner(data_root, dest_root, fail.as_deref())
}

/// 测试用的注入口：`fail_id == Some(id)` 时，在「临时目录写完、rename 之前」返回错误，
/// 模拟 kill -9 落在原子就位之前。**不写生产路径**（生产只经 [`backup_database`]）。
pub fn backup_database_inner(
    data_root: &Path,
    id: &str,
    dest_root: &Path,
    fail_id: Option<&str>,
) -> Result<DatabaseBackup, String> {
    let source = source_dir(data_root, id);
    let dest = dest_root.join(id);
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| format!("mkdir {}: {error}", parent.display()))?;
    let tmp = parent.join(format!(".{id}.tmp-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|error| format!("mkdir {}: {error}", tmp.display()))?;

    // durable：走 SQLite backup API（WAL 已提交事务也一起带走）。
    let durable_src = source.join("nous.db");
    let mut durable_bytes = 0;
    if durable_src.exists() {
        let durable_str = durable_src
            .to_str()
            .ok_or_else(|| format!("durable path not utf8: {}", durable_src.display()))?;
        let target = tmp.join("nous.db");
        pi_durable::ops::backup(durable_str, &target)
            .map_err(|error| format!("backup durable {id}: {error}"))?;
        durable_bytes = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    }

    // plugins：`VACUUM INTO` 出一份一致快照（与 durable 同一个原子读口径）。
    let plugins_src = source.join("nous-plugins.db");
    let mut plugins_bytes = 0;
    if plugins_src.exists() {
        let store = nous_store::Store::open_read_only(&plugins_src)
            .map_err(|error| format!("open plugins {id}: {error}"))?;
        let target = tmp.join("nous-plugins.db");
        store
            .backup_to(&target)
            .map_err(|error| format!("backup plugins {id}: {error}"))?;
        plugins_bytes = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    }

    // 归档世代 / 附件 / 每库凭证 —— 整库可恢复缺一不可。
    copy_dir_all(&source.join("archives"), &tmp.join("archives"))?;
    copy_dir_all(&source.join("resources"), &tmp.join("resources"))?;
    copy_optional_file(
        &source.join("credentials.json"),
        &tmp.join("credentials.json"),
    )?;

    // kill -9 模拟：临时目录写完、rename 之前进程没了 → 清掉临时目录，最终目录不存在。
    if fail_id == Some(id) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("injected backup failure after write for {id}"));
    }

    // 原子就位：先移走旧备份，再 rename。中间被 kill -9 最多丢旧备份，不会留半份。
    if dest.exists() {
        fs::remove_dir_all(&dest)
            .map_err(|error| format!("remove old {}: {error}", dest.display()))?;
    }
    fs::rename(&tmp, &dest).map_err(|error| format!("rename {}: {error}", dest.display()))?;
    Ok(DatabaseBackup {
        id: id.to_string(),
        dest,
        durable_bytes,
        plugins_bytes,
    })
}

/// [`backup_all`] 的注入版（测试用它，避免进程级环境变量竞态）。
pub fn backup_all_inner(
    data_root: &Path,
    dest_root: &Path,
    fail_id: Option<&str>,
) -> Result<Vec<DatabaseBackup>, String> {
    let mut out = Vec::new();
    for id in database_ids(data_root)? {
        out.push(backup_database_inner(data_root, &id, dest_root, fail_id)?);
    }
    Ok(out)
}

/// `--check`（按库）：durable 走 `pi_durable::ops::check`，plugins 走 `nous_store::presets::quick_check`。
pub fn check_database(data_root: &Path, id: &str) -> Result<CheckReport, String> {
    let dir = source_dir(data_root, id);
    let durable = dir.join("nous.db");
    let durable_schema = if durable.exists() {
        let schema = pi_durable::ops::check(&durable)
            .map_err(|error| format!("check durable {id}: {error}"))?;
        Some(schema as u32)
    } else {
        None
    };
    let plugins = dir.join("nous-plugins.db");
    let plugins_schema = if plugins.exists() {
        let store = nous_store::Store::open_read_only(&plugins)
            .map_err(|error| format!("open plugins {id}: {error}"))?;
        let quick = nous_store::presets::quick_check(&store)
            .map_err(|error| format!("check plugins {id}: {error}"))?;
        if quick != "ok" {
            return Err(format!("check plugins {id}: quick_check={quick}"));
        }
        Some(
            store
                .schema_version()
                .map_err(|error| format!("schema plugins {id}: {error}"))?,
        )
    } else {
        None
    };
    Ok(CheckReport {
        id: id.to_string(),
        durable_schema,
        plugins_schema,
    })
}

/// `--check-all`：逐库 `--check`。
pub fn check_all(data_root: &Path) -> Result<Vec<CheckReport>, String> {
    let mut out = Vec::new();
    for id in database_ids(data_root)? {
        out.push(check_database(data_root, &id)?);
    }
    Ok(out)
}
