//! 附件（resource）落盘与寻址（#123）。
//!
//! ## 为什么在 `sessions` 模块里
//!
//! 附件不是独立业务：它存在的唯一理由是**被会话里的一条消息引用**（`Desk#73` 把长粘贴转成
//! `resource #r-12` 写进正文）。所以存储跟着「消息能指向它」这件事走，端点注册在 `Sessions`
//! 模块（规则 12 的全名 `Sessions`），不另开一个插件 —— 另开插件还要再抄一份清单行 / 端点表 /
//! README，收益是零（它没有自己独立的语义、权限、装配物）。
//!
//! ## 盘上形状（决定：元数据旁挂，不进 `nous.db`）
//!
//! ```text
//! <data>/resources/
//!   .seq                # 单调序号（原子替换：写 tmp 再 rename）
//!   r-12.bin            # 正文，原样字节
//!   r-12.json           # 元数据 {id,name,bytes,sha256,mime,createdAt}
//! ```
//!
//! 为什么不进 `nous.db`：正文是二进制、几十 MB 起，进库会把「一个写者 + 单库事务」那条
//! 设计撑破（备份 / `--check` / schema 闸门都按行算）。元数据旁挂的代价是「两份东西可能
//! 不同步」，所以写入顺序固定为**先写正文、再写元数据**（`rename` 原子）：存在 `.json`
//! 就一定存在 `.bin`；反过来残留的 `.bin` 没人认，启动扫描时清掉。
//!
//! ## id 是持久的
//!
//! `r-<n>` 的 `n` 来自 `.seq`（原子递增），进程重启后从盘上读回来 —— 不是进程内计数器，
//! 所以「重启后引用仍可解析」是结构保证，不靠重放。`.seq` 落后于盘上最大 id 时（例如手工
//! 拷进来的文件）以盘上为准，避免覆盖别人的 id。

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::SessionError;

/// 单个附件上限（10 MB）。超了回 `413`，不做「截断后静默接受」。
pub const MAX_BYTES: usize = 10 * 1024 * 1024;

/// 盘上全部附件总字节上限（512 MB）：到顶回 `413`，不靠运维偶发发现盘满。
pub const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

/// 名字长度上限（字节）。与常见文件系统 255 的约束对齐，别在跨盘拷贝时才发现。
pub const MAX_NAME_BYTES: usize = 255;

/// 一个附件的元数据（回包形状，`wire.md` 是依据面）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceMeta {
    pub id: String,
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
    pub mime: String,
    pub created_at: u64,
}

impl ResourceMeta {
    /// 回包：`{id,name,bytes,sha256,createdAt}`（**不含** mime —— 与票面形状逐字一致；
    /// mime 只在下载响应头里出现，客户端不需要它来决定引用写法）。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "bytes": self.bytes,
            "sha256": self.sha256,
            "createdAt": self.created_at,
        })
    }

    pub fn mime_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "bytes": self.bytes,
            "sha256": self.sha256,
            "mime": self.mime,
            "createdAt": self.created_at,
        })
    }
}

/// 名字校验：只挡**路径穿越 / 控制字符 / 空名**，其余原样保留（不做白名单 —— 中文名、
/// 空格、括号都是正常文件名）。
///
/// 不做「静默改名」：`../../etc/passwd` 必须 400 冒出来，而不是被削成 `passwd` 存下去。
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name 不能为空".to_string());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(format!("name 超过 {MAX_NAME_BYTES} 字节"));
    }
    if name.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("name 含控制字符".to_string());
    }
    // `/` 与 `\` 都拒（后者在别人眼里是分隔符），`..` 单独拒 —— 不靠「拼完再规范化」，
    // 「先拼再检查」的写法一旦漏一个分支就是穿越。
    if name.contains('/') || name.contains('\\') {
        return Err("name 不能含路径分隔符（不静默改名，换一个名字）".to_string());
    }
    if name == "." || name == ".." || name.contains("..") {
        return Err("name 不能含 `..`".to_string());
    }
    Ok(())
}

/// 磁盘上的附件库。**一个进程一份**（内部 `Mutex` 只护序号与总量，不护 IO）。
pub struct ResourceStore {
    root: PathBuf,
    seq: Mutex<u64>,
}

impl ResourceStore {
    /// 打开（不存在就建）。启动扫描会清掉没有元数据的孤儿 `.bin`，并把序号抬到盘上最大值。
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        let mut max_id = 0u64;
        let mut keep = BTreeSet::new();
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(rest) = name.strip_suffix(".json") {
                    if let Some(n) = rest.strip_prefix("r-").and_then(|s| s.parse::<u64>().ok()) {
                        max_id = max_id.max(n);
                        keep.insert(format!("r-{n}"));
                    }
                }
            }
        }
        // 孤儿正文（没有 .json）清掉：写入顺序保证「有 .json 必有 .bin」，反过来不成立。
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(stem) = name.strip_suffix(".bin") {
                    if !keep.contains(stem) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
        let on_disk = read_seq(&root).unwrap_or(0).max(max_id);
        let store = Self { root, seq: Mutex::new(on_disk) };
        store.write_seq()?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn seq_path(&self) -> PathBuf {
        self.root.join(".seq")
    }

    fn write_seq(&self) -> std::io::Result<()> {
        let seq = *self.seq.lock().unwrap_or_else(|poison| poison.into_inner());
        let tmp = self.root.join(".seq.tmp");
        fs::write(&tmp, seq.to_string().into_bytes())?;
        fs::rename(&tmp, self.seq_path())?;
        Ok(())
    }

    fn bin_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.bin"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    /// 已用总字节（每次算一遍盘面：附件数量本来就有上限，别为它再维护一份可能漂的账）。
    fn total_bytes(&self) -> u64 {
        let mut total = 0;
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".bin") {
                    if let Ok(meta) = entry.metadata() {
                        total += meta.len();
                    }
                }
            }
        }
        total
    }

    /// 收一个附件。返回元数据；**任何失败都不落盘**（先写 tmp 再 rename）。
    pub fn put(
        &self,
        name: &str,
        mime: Option<&str>,
        body: &[u8],
        now_ms: u64,
    ) -> Result<ResourceMeta, SessionError> {
        validate_name(name).map_err(|message| SessionError::BadRequest(message))?;
        if body.len() > MAX_BYTES {
            return Err(SessionError::TooLarge(format!(
                "附件 {} 字节，超过单文件上限 {MAX_BYTES}",
                body.len()
            )));
        }
        let used = self.total_bytes();
        if used + body.len() as u64 > MAX_TOTAL_BYTES {
            return Err(SessionError::TooLarge(format!(
                "附件存储已用 {used} 字节，再加 {} 会超过总上限 {MAX_TOTAL_BYTES}",
                body.len()
            )));
        }
        let id = {
            let mut seq = self.seq.lock().unwrap_or_else(|poison| poison.into_inner());
            *seq += 1;
            format!("r-{seq}")
        };
        let sha256 = sha256_hex(body);
        let meta = ResourceMeta {
            id: id.clone(),
            name: name.to_string(),
            bytes: body.len() as u64,
            sha256,
            mime: mime.unwrap_or("application/octet-stream").to_string(),
            created_at: now_ms,
        };
        // 正文先落（tmp + rename），再落元数据：任何一刻被读到，`.json` 存在就意味着
        // `.bin` 存在（反过来残留 `.bin` 由 `open()` 清）。
        let bin_tmp = self.root.join(format!("{id}.bin.tmp"));
        fs::write(&bin_tmp, body)
            .and_then(|_| fs::rename(&bin_tmp, self.bin_path(&id)))
            .map_err(|error| SessionError::Internal(format!("写附件失败：{error}")))?;
        let meta_tmp = self.root.join(format!("{id}.json.tmp"));
        let encoded = serde_json::to_vec(&meta.mime_json())
            .map_err(|error| SessionError::Internal(format!("编码元数据失败：{error}")))?;
        if let Err(error) =
            fs::write(&meta_tmp, encoded).and_then(|_| fs::rename(&meta_tmp, self.meta_path(&id)))
        {
            // 元数据没落成 = 这个附件不存在：把正文清掉，别留孤儿。
            let _ = fs::remove_file(self.bin_path(&id));
            return Err(SessionError::Internal(format!("写元数据失败：{error}")));
        }
        self.write_seq()
            .map_err(|error| SessionError::Internal(format!("写序号失败：{error}")))?;
        Ok(meta)
    }

    /// 元数据（`GET` / `HEAD`）。
    pub fn meta(&self, id: &str) -> Result<ResourceMeta, SessionError> {
        if !is_resource_id(id) {
            return Err(SessionError::BadRequest(format!("附件 id 形状不对：{id}")));
        }
        let raw = fs::read(self.meta_path(id))
            .map_err(|_| SessionError::NotFound(format!("附件不存在：{id}")))?;
        let value: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|error| SessionError::Internal(format!("元数据坏了（{id}）：{error}")))?;
        Ok(ResourceMeta {
            id: value["id"].as_str().unwrap_or(id).to_string(),
            name: value["name"].as_str().unwrap_or_default().to_string(),
            bytes: value["bytes"].as_u64().unwrap_or(0),
            sha256: value["sha256"].as_str().unwrap_or_default().to_string(),
            mime: value["mime"].as_str().unwrap_or("application/octet-stream").to_string(),
            created_at: value["createdAt"].as_u64().unwrap_or(0),
        })
    }

    /// 正文（下载）。
    pub fn body(&self, id: &str) -> Result<Vec<u8>, SessionError> {
        let meta = self.meta(id)?;
        let mut file = File::open(self.bin_path(id))
            .map_err(|_| SessionError::NotFound(format!("附件正文丢了：{id}")))?;
        let mut buf = Vec::with_capacity(meta.bytes as usize);
        file.read_to_end(&mut buf)
            .map_err(|error| SessionError::Internal(format!("读附件失败（{id}）：{error}")))?;
        Ok(buf)
    }
}

fn is_resource_id(id: &str) -> bool {
    id.strip_prefix("r-").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn read_seq(root: &Path) -> Option<u64> {
    fs::read_to_string(root.join(".seq")).ok()?.trim().parse().ok()
}

/// sha256（十六进制）。只在这里算一次：回包与盘上校验用它，不做第二种摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, ResourceStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ResourceStore::open(dir.path().join("resources")).unwrap();
        (dir, store)
    }

    #[test]
    fn put_then_meta_round_trips_and_sha_matches() {
        let (_dir, store) = store();
        let body = b"hello resource\n";
        let meta = store.put("deploy.log", Some("text/plain"), body, 1234).unwrap();
        assert_eq!(meta.id, "r-1");
        assert_eq!(meta.bytes, body.len() as u64);
        assert_eq!(meta.sha256, sha256_hex(body));

        let got = store.meta("r-1").unwrap();
        assert_eq!(got, meta);
        assert_eq!(store.body("r-1").unwrap(), body);
        // 正文真的在盘上，且和 sha256 对得上（不是只在回包里）。
        let on_disk = fs::read(store.root().join("r-1.bin")).unwrap();
        assert_eq!(sha256_hex(&on_disk), meta.sha256);
    }

    #[test]
    fn ids_are_monotonic_and_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("resources");
        {
            let store = ResourceStore::open(&root).unwrap();
            store.put("a.txt", None, b"a", 1).unwrap();
            store.put("b.txt", None, b"b", 2).unwrap();
        }
        // 重启：序号从盘上读回来，不从头开始（否则会覆盖别人的 id）。
        let store = ResourceStore::open(&root).unwrap();
        let third = store.put("c.txt", None, b"c", 3).unwrap();
        assert_eq!(third.id, "r-3", "重启后必须接着盘上的序号");
        assert_eq!(store.meta("r-1").unwrap().name, "a.txt", "老 id 仍可解析");
        assert_eq!(store.meta("r-2").unwrap().name, "b.txt");
    }

    #[test]
    fn traversal_and_control_characters_are_refused() {
        let (_dir, store) = store();
        for bad in ["../etc/passwd", "a/b", "a\\b", "..", ".", "", "nul\0byte", "line\nbreak"] {
            let error = store.put(bad, None, b"x", 1).unwrap_err();
            assert!(
                matches!(error, SessionError::BadRequest(_)),
                "{bad:?} 必须 400 而不是 {error:?}"
            );
        }
        // 盘上一个字节都没落（拒绝就是拒绝，不是「换个名字存下来」）。
        let files: Vec<_> = fs::read_dir(store.root())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, vec![".seq".to_string()], "拒绝后不该留下任何附件文件");
    }

    #[test]
    fn oversize_is_refused_with_too_large() {
        let (_dir, store) = store();
        let big = vec![0u8; MAX_BYTES + 1];
        let error = store.put("big.bin", None, &big, 1).unwrap_err();
        assert!(matches!(error, SessionError::TooLarge(_)), "{error:?}");
        assert!(store.meta("r-1").is_err(), "超限的附件不许落盘");
    }

    #[test]
    fn unknown_id_is_not_found_and_malformed_id_is_bad_request() {
        let (_dir, store) = store();
        assert!(matches!(store.meta("r-9").unwrap_err(), SessionError::NotFound(_)));
        assert!(matches!(store.meta("nope").unwrap_err(), SessionError::BadRequest(_)));
        assert!(matches!(store.meta("r-1x").unwrap_err(), SessionError::BadRequest(_)));
    }

    #[test]
    fn orphan_bin_without_meta_is_cleaned_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("resources");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("r-7.bin"), b"orphan").unwrap();
        let _store = ResourceStore::open(&root).unwrap();
        assert!(!root.join("r-7.bin").exists(), "没有 .json 的正文是孤儿，启动时清掉");
    }
}