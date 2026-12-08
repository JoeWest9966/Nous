//! 包媒体：`media/<包 id>/<文件名>` —— 元素仓里的二进制素材（图像集）。
//!
//! 为什么素材进元素仓：素材是**数据**，跟那份包 JSON 一起被 git 版本化（`ElementRepo`
//! 的 head / dirty / 回滚白拿），而内核仓只留代码 —— 给图像集加一套图，`cargo build`
//! 一秒不涨、编译机 bundle 不变大。元素仓的 README 原来写着「不进二进制」，那条随着
//! imagemet（2026-12）改成「JSON 是元素、`media/` 是素材，二者同仓」。
//!
//! 三条线：
//!
//! - **只读**：媒体只能走 git 提交。写入端点不开上传 —— `Repo::write_file` 的
//!   `check_text` 本来就拒二进制，这里也不绕过去。上传 = 真资产 + 引用计数 + 回收，
//!   是另一件事（`decisions.md` 的同一节写了反悔点）。
//! - **包才有**：组没有媒体（组的 JSON 只是一份引用清单），请求回 404 而不是空表。
//! - **文件名只认一档**：`[A-Za-z0-9][A-Za-z0-9._-]{0,127}`，以 `.` 开头的不收；
//!   路径再经 `Repo::read_file` 的路径闸兜一道（符号链接也逃不出仓根）。
//!
//! ## 挑图公式（v1，合同的一部分）
//!
//! 同一个 `(包 id, seed)` 在任何一端都得挑出同一张图 —— 所以公式必须钉死，
//! 两边各抄一份实现时要拿 [`pick::GOLDEN`] 里的金矢量做单测：
//!
//! ```text
//! h = sha256(bytes(包 id) ‖ 0x00 ‖ bytes(seed))       // 单字节 0 作分隔，包 id 非空
//! index = u64::from_be_bytes(h[0..8]) % count         // 大端
//! name  = format!("{index:04}.{format}")              // 例：0007.png
//! ```
//!
//! `count` 与 `format` 来自包 JSON 的 `media` 块（见 [`Declared`]）。`count == 0` 或包 id
//! 为空 → 挑不出图（**不猜**第一张，客户端该显示占位符并说明原因）；`count` 与实际
//! 文件数不符不影响挑图（仍按声明算），但清单会标 `consistent:false`。
//!
//! `seed` 允许为空串（公式给出确定结果）—— 「seed 不该为空」是消费方的约束，
//! 不是挑图函数的事：空 seed 回一张稳定的图，好过回一个空白头像。

use nous_repo::{Repo, RepoError, Result};

pub use pick::{pick_index, pick_name, PICK_VERSION};

/// 元素仓里素材的根目录。一个包一个子目录，子目录名 = 包 id。
pub const MEDIA_DIR: &str = "media";

/// 文件名上限（与元素 `id` 一样是 64 —— 长文件名在 URL 里没有好处）。
pub const NAME_MAX: usize = 64;

/// 包 JSON 里 `media` 块的形状：`{ "count": 120, "format": "png" }`。
///
/// 只认这两个键。`count` 是**声明**的数量，跟实际文件数一不一致由清单端点如实报
/// （[`Listing::consistent`]），不在这里改成「实际数」—— 声明错了要能被看见。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declared {
    pub count: u32,
    pub format: String,
}

impl Declared {
    /// 从包 JSON 的 `fields` 里读 `media` 块。缺块 / 形状不对 = `None`（不是空声明）。
    pub fn from_fields(fields: &serde_json::Value) -> Option<Self> {
        let block = fields.get("media")?.as_object()?;
        let count = block.get("count")?.as_u64()?;
        let format = block.get("format")?.as_str()?;
        if count > u32::MAX as u64 || !is_format(format) {
            return None;
        }
        Some(Self { count: count as u32, format: format.to_string() })
    }
}

/// 素材格式只认小写字母数字（`png` / `jpg` / `webp` / `svg`）。别的既不猜 MIME、也不拼文件名。
fn is_format(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 8
        && raw.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// 文件名规则：不能为空、不能以 `.` 开头（隐藏文件 / `..`）、只收 `[A-Za-z0-9._-]`。
pub fn check_name(raw: &str) -> std::result::Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("文件名不能为空".into());
    }
    if name.len() > NAME_MAX {
        return Err(format!("文件名最长 {NAME_MAX} 个字符"));
    }
    if name.starts_with('.') {
        return Err("文件名不能以 . 开头".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        return Err("文件名只认字母、数字、点、下划线、连字符".into());
    }
    Ok(name.to_string())
}

/// 清单里的一条。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MediaFile {
    pub name: String,
    pub bytes: usize,
    pub etag: String,
}

/// `GET /v1/elements/{kind}/{id}/media` 的回包主体（路由那层只管套 `kind` / `id`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Listing {
    /// 声明的那份（包 JSON 里的 `media` 块）；缺块时两格是 `0` / `""`。
    #[serde(rename = "declaredCount")]
    pub declared_count: u32,
    #[serde(rename = "format")]
    pub format: String,
    /// 声明与实际文件数一致。`false` = 声明错了或图没拷全，管理页该标红。
    pub consistent: bool,
    pub items: Vec<MediaFile>,
}

/// 媒体目录的相对路径：`media/<package>`。
pub fn dir_of(package: &str) -> String {
    format!("{MEDIA_DIR}/{package}")
}

/// 列一个包的素材（按文件名排序）。
///
/// 目录不存在 = 空清单（与「目录不存在 = 空库」同一条口径）；但**包本身不存在不是空清单**，
/// 那条判定在路由层做（先 `crate::get`，404 得干净）。
pub fn list(repo: &Repo, package: &str, declared: Option<&Declared>) -> Result<Listing> {
    let package = crate::check_id(package).map_err(RepoError::BadRequest)?;
    let dir = dir_of(&package);
    let mut items = Vec::new();
    if repo.root().join(&dir).is_dir() {
        for entry in repo.list_dir(&dir)? {
            if entry.dir || entry.name.starts_with('.') {
                continue;
            }
            // 文件名不合规的素材不进清单：它多半是编辑器留下的临时文件 / `.DS_Store`，
            // 列出来只会让「声明 120 实际 123」这种账更难对。
            if check_name(&entry.name).is_err() {
                continue;
            }
            let read = repo.read_file(&entry.path)?;
            items.push(MediaFile { name: entry.name, bytes: read.content.len(), etag: read.etag });
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    let declared_count = declared.map(|d| d.count).unwrap_or(0);
    let format = declared.map(|d| d.format.clone()).unwrap_or_default();
    let consistent = declared.is_some_and(|d| d.count as usize == items.len());
    Ok(Listing { declared_count, format, consistent, items })
}

/// 读一张素材：回（清单条目, 字节）。名字不合规 = 400，文件不在 = 404。
pub fn read(repo: &Repo, package: &str, name: &str) -> Result<(MediaFile, Vec<u8>)> {
    let package = crate::check_id(package).map_err(RepoError::BadRequest)?;
    let name = check_name(name).map_err(RepoError::BadRequest)?;
    let path = format!("{}/{name}", dir_of(&package));
    let read = repo.read_file(&path).map_err(|error| match error {
        RepoError::NotFound(_) => {
            RepoError::NotFound(format!("没有这张素材：{path}"))
        }
        other => other,
    })?;
    let file = MediaFile {
        name: name.clone(),
        bytes: read.content.len(),
        etag: read.etag,
    };
    Ok((file, read.content))
}

/// 按扩展名给 MIME。认不出的给 `application/octet-stream`（**不猜** `image/*`）。
pub fn mime(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()) {
        Some(ext) if ext == "png" => "image/png",
        Some(ext) if ext == "jpg" || ext == "jpeg" => "image/jpeg",
        Some(ext) if ext == "webp" => "image/webp",
        Some(ext) if ext == "gif" => "image/gif",
        Some(ext) if ext == "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// 挑图：`(包 id, seed, count, format)` → 文件名。
///
/// 单独一个模块是为了让金矢量测试与 `wire.md` 的公式贴着放；`pub use` 在文件顶上，
/// 调用方只写 `media::pick_name`。
pub mod pick {
    use std::fmt::Write as _;

    /// 公式版本。改了公式就得换版本 —— 老客户端按 v1 算出来的图名必须继续对得上，
    /// 所以「改公式」等于「新开一套包」，不是原地改。
    pub const PICK_VERSION: u32 = 1;

    /// 金矢量：`(包 id, seed, count) -> index`。
    ///
    /// 每一条都当过判据：Python `hashlib` 与这里的实现逐字节一致（生成命令写在
    /// 每条的注释里，别手抄成魔数）。客户端复刻公式时拿这七条做单测 —— 对不上就是漂移。
    pub const GOLDEN: [(&str, &str, u32, u32); 7] = [
        // Python: int.from_bytes(hashlib.sha256(p.encode()+b'\0'+s.encode()).digest()[:8], 'big') % n
        ("robohash-robots", "sess-1", 120, 77),
        ("robohash-robots", "sess-2", 120, 20),
        ("robohash-robots", "", 120, 83),
        ("robohash-robots", "sess-1", 1, 0),
        ("robohash-cats", "sess-1", 64, 52),
        ("robohash-robots", "会话-中文", 120, 97),
        ("robohash-robots", "sess-1", 999, 995),
    ];

    /// `h[0..8]` 按大端 % `count`。`count == 0` / 包 id 空 / 格式空 → `None`。
    ///
    /// 分隔符是单个 `0x00`：`("ab","c")` 与 `("a","bc")` 拼出来不一样，两条都非空
    /// 也就不需要额外的长度前缀。
    pub fn pick_index(package: &str, seed: &str, count: u32) -> Option<u32> {
        let package = package.trim();
        if package.is_empty() || count == 0 {
            return None;
        }
        let mut material = Vec::with_capacity(package.len() + 1 + seed.len());
        material.extend_from_slice(package.as_bytes());
        material.push(0);
        material.extend_from_slice(seed.as_bytes());
        let digest = nous_repo::sha256(&material);
        let mut head = [0u8; 8];
        head.copy_from_slice(&digest[..8]);
        Some((u64::from_be_bytes(head) % count as u64) as u32)
    }

    /// 挑图并拼文件名：`0007.png`（四位零填充，`count` 上万也能读）。
    pub fn pick_name(package: &str, seed: &str, count: u32, format: &str) -> Option<String> {
        if !super::is_format(format) {
            return None;
        }
        let index = pick_index(package, seed, count)?;
        let mut name = String::with_capacity(5 + format.len());
        let _ = write!(name, "{index:04}.{format}");
        Some(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pick_formula_matches_the_golden_vectors() {
        for (package, seed, count, expected) in pick::GOLDEN {
            assert_eq!(
                pick::pick_index(package, seed, count),
                Some(expected),
                "{package}/{seed}/{count}"
            );
        }
    }

    #[test]
    fn pick_is_stable_and_the_separator_matters() {
        // 同一组参数必须每次都一样（头像不能刷一次按钮换一张脸）。
        let once = pick::pick_index("robohash-robots", "sess-1", 120);
        for _ in 0..8 {
            assert_eq!(pick::pick_index("robohash-robots", "sess-1", 120), once);
        }
        // `0x00` 分隔：``ab`` + ``c`` 与 ``a`` + ``bc`` 拼出来不一样。
        assert_ne!(
            pick::pick_index("ab", "c", 1000),
            pick::pick_index("a", "bc", 1000),
        );
    }

    #[test]
    fn pick_refuses_impossible_inputs_instead_of_guessing() {
        assert_eq!(pick::pick_index("robohash-robots", "sess-1", 0), None);
        assert_eq!(pick::pick_index("", "sess-1", 120), None);
        assert_eq!(pick::pick_name("robohash-robots", "sess-1", 120, "PNG"), None);
        assert_eq!(pick::pick_name("robohash-robots", "sess-1", 120, "../x"), None);
        assert_eq!(pick::pick_name("robohash-robots", "sess-1", 0, "png"), None);
    }

    #[test]
    fn pick_name_is_four_digit_padded() {
        assert_eq!(
            pick::pick_name("robohash-robots", "sess-1", 120, "png").as_deref(),
            Some("0077.png")
        );
        assert_eq!(
            pick::pick_name("robohash-robots", "sess-1", 999, "webp").as_deref(),
            Some("0995.webp")
        );
    }

    #[test]
    fn media_names_are_one_narrow_shape() {
        for good in ["0001.png", "robot-042.webp", "a", "x_1.PNG"] {
            assert_eq!(check_name(good).unwrap(), good);
        }
        for bad in ["", " ", ".", "..", ".hidden", "a/b", "a b", "a\\b", "é.png"] {
            assert!(check_name(bad).is_err(), "{bad} 应该被拒");
        }
        assert!(check_name(&"a".repeat(NAME_MAX)).is_ok());
        assert!(check_name(&"a".repeat(NAME_MAX + 1)).is_err());
    }

    #[test]
    fn declared_block_is_read_only_when_it_is_well_formed() {
        let ok = serde_json::json!({ "media": { "count": 120, "format": "png" } });
        assert_eq!(
            Declared::from_fields(&ok),
            Some(Declared { count: 120, format: "png".into() })
        );
        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "media": {} }),
            serde_json::json!({ "media": { "count": 120 } }),
            serde_json::json!({ "media": { "count": -1, "format": "png" } }),
            serde_json::json!({ "media": { "count": 120, "format": "PNG" } }),
            serde_json::json!({ "media": { "count": 120, "format": "p n g" } }),
            serde_json::json!({ "media": { "count": 120, "format": "" } }),
        ] {
            assert_eq!(Declared::from_fields(&bad), None, "{bad}");
        }
    }

    #[test]
    fn mime_follows_the_extension_and_never_guesses() {
        assert_eq!(mime("0001.png"), "image/png");
        assert_eq!(mime("0001.JPG"), "image/jpeg");
        assert_eq!(mime("0001.jpeg"), "image/jpeg");
        assert_eq!(mime("0001.webp"), "image/webp");
        assert_eq!(mime("0001.svg"), "image/svg+xml");
        assert_eq!(mime("0001.gif"), "image/gif");
        assert_eq!(mime("0001.bin"), "application/octet-stream");
        assert_eq!(mime("noext"), "application/octet-stream");
    }
}
