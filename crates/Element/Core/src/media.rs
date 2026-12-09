//! 包媒体：`media/<包 id>/<层>/[<配色>/]<0000>.<格式>` —— 元素仓里的二进制素材（图像集）。
//!
//! 为什么素材进元素仓：素材是**数据**，跟那份包 JSON 一起被 git 版本化（`ElementRepo`
//! 的 head / dirty / 回滚白拿），而内核仓只留代码 —— 给图像集加一套图，`cargo build`
//! 一秒不涨、编译机 bundle 不变大。
//!
//! ## 三层结构（v2）
//!
//! 头像是**图层叠出来的**，不是「包里存 N 张成品图」：
//!
//! ```text
//! media/robohash-robots/mouth/blue/0007.png      ← 有配色的套：<层>/<配色>/<形状>
//! media/robohash-cats/fur/0003.png               ← 无配色的套：<层>/<形状>
//! ```
//!
//! 包的 `media` 块声明**结构**，不声明数量：
//!
//! ```json
//! { "format": "png", "colors": ["blue", "red"], "layers": ["body", "face", "mouth"] }
//! ```
//!
//! `layers` 的**数组顺序就是叠图顺序**（先画的在下）。数量由清单端点如实报
//! （[`Listing`]），声明错了看得见 —— 但数量不进 JSON：一套图会长，计数会烂。
//!
//! v1 是「包里 120 张成品图 + `sha256 % count` 挑一张」，只有 120 种脸，也没有逐层
//! 配色。v1 没发布过（分支内改的），所以直接换成 v2，不留兼容层。
//!
//! ## 只读、只挂在包下
//!
//! - **只读**：媒体只能走 git 提交。上传端点不存在 —— `Repo::write_file` 的 `check_text`
//!   本来就拒二进制，这里也不绕过去。上传 = 真资产 + 引用计数 + 回收，是另一件事。
//! - **包才有**：组没有媒体（组的 JSON 只是一份引用清单），请求回 404 而不是空表。
//! - **名字逐段校验**：层 / 配色 / 文件名都过 [`check_name`]，`.` 开头的不收；
//!   路径再经 `Repo::read_file` 的路径闸兜一道（符号链接也逃不出仓根）。
//!
//! ## 挑图公式（v2，合同的一部分）
//!
//! 同一个 `(包 id, seed)` 在任何一端都得挑出同一套图 —— 所以公式必须钉死，
//! 两边各抄一份实现时要拿 [`pick::GOLDEN`] 里的金矢量做单测：
//!
//! ```text
//! H_avatar = sha256(bytes(包 id) ‖ 0x00 ‖ bytes(seed))
//! H_layer  = sha256(bytes(包 id) ‖ 0x00 ‖ bytes(seed) ‖ 0x00 ‖ bytes(层名))
//!
//! 颜色（有配色的套）：index = be(H[0..8])  % colors.len()
//!                     整张同色（mode=whole）取 H_avatar，逐层配色（mode=layer）取 H_layer
//! 形状：              index = be(H_layer[8..16]) % 该层该配色的形状数
//! ```
//!
//! 颜色的两个槽分开取（`H[0..8]` 管颜色、`H[8..16]` 管形状），所以「整张同色」与
//! 「逐层配色」在同一层上挑出的形状一致 —— 换色不换脸。`seed` 允许空串（回一张稳定的
//! 图，好过回空白）；`包 id` 空或层表空 → 挑不出（**不猜**第一张）。

use nous_repo::{Repo, RepoError, Result};

pub use pick::{pick_all, ColorMode, Picked, PICK_VERSION};

/// 元素仓里素材的根目录。一个包一个子目录，子目录名 = 包 id。
pub const MEDIA_DIR: &str = "media";

/// 路径段上限（与元素 `id` 一样是 64 —— 长名字在 URL 里没有好处）。
pub const NAME_MAX: usize = 64;

/// 包 JSON 里 `media` 块的形状（v2）。
///
/// 只认这三个键；`width` / `height` 之类的提示字段留在 JSON 里但**不读**（图片自己的
/// 像素尺寸才是真相，读声明等于给自己找第二份真相）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declared {
    pub format: String,
    /// 空 = 这套图不分配色（图层目录直接放形状）。
    pub colors: Vec<String>,
    /// 顺序即叠图顺序。
    pub layers: Vec<String>,
}

impl Declared {
    /// 从包 JSON 的 `fields` 里读 `media` 块。缺块 / 形状不对 = `None`（不是空声明）。
    pub fn from_fields(fields: &serde_json::Value) -> Option<Self> {
        let block = fields.get("media")?.as_object()?;
        let format = block.get("format")?.as_str()?;
        if !is_format(format) {
            return None;
        }
        let colors = match block.get("colors") {
            None => Vec::new(),
            Some(value) => value
                .as_array()?
                .iter()
                .map(|item| item.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?,
        };
        let layers = block
            .get("layers")?
            .as_array()?
            .iter()
            .map(|item| match item {
                serde_json::Value::String(name) => Some(name.clone()),
                serde_json::Value::Object(fields) => {
                    fields.get("name")?.as_str().map(str::to_string)
                }
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        // 名字要能当路径段（逐字相等，不接受首尾空白），且不许重复 —— 重复层会让叠图
        // 顺序失去意义，重复配色只会把同一张图数两遍。
        let well_formed = colors
            .iter()
            .chain(layers.iter())
            .all(|name| check_name(name).is_ok_and(|checked| checked == *name));
        if !well_formed || layers.is_empty() {
            return None;
        }
        let mut seen = std::collections::HashSet::new();
        if !layers.iter().chain(colors.iter()).all(|name| seen.insert(name.as_str())) {
            return None;
        }
        Some(Self { format: format.to_string(), colors, layers })
    }

    pub fn colored(&self) -> bool {
        !self.colors.is_empty()
    }
}

/// 素材格式只认小写字母数字（`png` / `jpg` / `webp`）。别的既不猜 MIME、也不拼文件名。
fn is_format(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 8 && raw.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// 路径段规则：不能为空、不能以 `.` 开头（隐藏文件 / `..`）、只收 `[A-Za-z0-9._-]`。
pub fn check_name(raw: &str) -> std::result::Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("名字不能为空".into());
    }
    if name.len() > NAME_MAX {
        return Err(format!("名字最长 {NAME_MAX} 个字符"));
    }
    if name.starts_with('.') {
        return Err("名字不能以 . 开头".into());
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-') {
        return Err("名字只认字母、数字、点、下划线、连字符".into());
    }
    Ok(name.to_string())
}

/// 清单里的一条。`name` 是相对包素材目录的路径（`mouth/blue/0007.png`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MediaFile {
    pub name: String,
    pub bytes: usize,
    pub etag: String,
}

/// 一层里一组形状的计数。`color` 为 `None` = 这套图不分配色。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Shapes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub count: u32,
}

/// 一层：名字 + 每组配色的形状数。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Layer {
    pub name: String,
    pub shapes: Vec<Shapes>,
}

/// `GET /v1/elements/{kind}/{id}/media` 的回包主体（路由那层只管套 `kind` / `id`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Listing {
    /// 包 JSON 里有没有形状正确的 `media` 块。
    pub declared: bool,
    pub format: String,
    pub colors: Vec<String>,
    pub layers: Vec<Layer>,
    /// 声明与实际**逐目录**对得上：目录都在、编号从 `0000` 连续、没有多余目录或文件。
    pub consistent: bool,
    pub items: Vec<MediaFile>,
}

impl Listing {
    /// 挑图的输入：只有形状表，没有 etag（挑图不该看一眼文件内容）。
    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }
}

/// 媒体目录的相对路径：`media/<package>`。
pub fn dir_of(package: &str) -> String {
    format!("{MEDIA_DIR}/{package}")
}

/// 一个（层, 配色）目录的扫描结果。
struct Scanned {
    files: Vec<MediaFile>,
    /// 目录存在、非空、编号从 0000 连续、没有杂文件。
    clean: bool,
}

/// 扫一个目录：只收 `<四位以上数字>.<格式>` 的文件，按形状编号排序。
///
/// 目录不存在不是错（包在、素材还没拷 —— 清单回空表 + `consistent:false`）；但混进来的
/// 杂文件（非数字名、别的扩展名）会让 `clean=false`：它们会让「第 index 张」算错。
fn scan(repo: &Repo, dir: &str, format: &str) -> Result<Scanned> {
    let mut scanned = Scanned { files: Vec::new(), clean: true };
    if !repo.root().join(dir).is_dir() {
        scanned.clean = false;
        return Ok(scanned);
    }
    let suffix = format!(".{format}");
    let mut numbered = Vec::new();
    for entry in repo.list_dir(dir)? {
        if entry.dir || entry.name.starts_with('.') {
            // 隐藏文件不收；子目录在这里也不该出现（层下面只有配色目录，那层另扫）。
            if entry.dir {
                scanned.clean = false;
            }
            continue;
        }
        let Some(stem) = entry.name.strip_suffix(&suffix) else {
            scanned.clean = false;
            continue;
        };
        let digits = stem.bytes().all(|b| b.is_ascii_digit()) && stem.len() >= 4;
        match stem.parse::<u32>() {
            Ok(index) if digits => numbered.push((index, entry.name, entry.path)),
            _ => scanned.clean = false,
        }
    }
    numbered.sort_by_key(|(index, _, _)| *index);
    // 编号必须正好是 0..n-1：挑图按「第 index 张」算，缺一张就会错位，所以错位要报出来。
    if numbered.iter().enumerate().any(|(want, (index, _, _))| want as u32 != *index) {
        scanned.clean = false;
    }
    if numbered.is_empty() {
        scanned.clean = false;
    }
    for (_, name, path) in numbered {
        let read = repo.read_file(&path)?;
        scanned.files.push(MediaFile { name, bytes: read.content.len(), etag: read.etag });
    }
    Ok(scanned)
}

/// 列一个包的素材。
///
/// 遍历声明里列出的层与配色，得到的顺序就是叠图顺序；`items` 的名字带相对路径，
/// 客户端拼 URL 或做缓存键都用它（清单里的 `etag` 与取图回包逐字节相等）。
///
/// 目录不存在 = 空清单（与「目录不存在 = 空库」同一条口径）；但**包本身不存在不是空清单**，
/// 那条判定在路由层做（先 `crate::get`，404 得干净）。
pub fn list(repo: &Repo, package: &str, declared: Option<&Declared>) -> Result<Listing> {
    let package = crate::check_id(package).map_err(RepoError::BadRequest)?;
    let Some(declared) = declared else {
        return Ok(Listing::default());
    };
    let mut listing = Listing {
        declared: true,
        format: declared.format.clone(),
        colors: declared.colors.clone(),
        layers: Vec::with_capacity(declared.layers.len()),
        consistent: true,
        items: Vec::new(),
    };
    let mut clean = true;
    for layer in &declared.layers {
        let mut shapes = Vec::with_capacity(declared.colors.len().max(1));
        if declared.colored() {
            for color in &declared.colors {
                let dir = format!("{}/{layer}/{color}", dir_of(&package));
                let scanned = scan(repo, &dir, &declared.format)?;
                clean &= scanned.clean;
                shapes.push(Shapes { color: Some(color.clone()), count: scanned.files.len() as u32 });
                listing.items.extend(scanned.files.into_iter().map(|file| MediaFile {
                    name: format!("{layer}/{color}/{}", file.name),
                    bytes: file.bytes,
                    etag: file.etag,
                }));
            }
        } else {
            let dir = format!("{}/{layer}", dir_of(&package));
            let scanned = scan(repo, &dir, &declared.format)?;
            clean &= scanned.clean;
            shapes.push(Shapes { color: None, count: scanned.files.len() as u32 });
            listing.items.extend(scanned.files.into_iter().map(|file| MediaFile {
                name: format!("{layer}/{}", file.name),
                bytes: file.bytes,
                etag: file.etag,
            }));
        }
        listing.layers.push(Layer { name: layer.clone(), shapes });
    }
    // 声明之外多出来的东西也算不一致：多半是改名 / 换套留下的残骸，清单该让人看见。
    clean &= audit(repo, &package, declared)?;
    listing.consistent = clean;
    Ok(listing)
}

/// 结构审计：`media/<包>` 下只许有声明里那些层目录；有配色的套里每层只许有声明里
/// 那些配色目录；没配色的套里层目录下只许有文件。多出来的都记不一致。
fn audit(repo: &Repo, package: &str, declared: &Declared) -> Result<bool> {
    let root_dir = dir_of(package);
    if !repo.root().join(&root_dir).is_dir() {
        return Ok(false);
    }
    let mut clean = true;
    for entry in repo.list_dir(&root_dir)? {
        if entry.name.starts_with('.') {
            continue;
        }
        if !entry.dir {
            // 层目录之外直接摆文件（`media/<包>/0000.png`）是 v1 的残骸，不是层。
            clean = false;
            continue;
        }
        if !declared.layers.contains(&entry.name) {
            clean = false;
            continue;
        }
        if declared.colored() {
            for child in repo.list_dir(&entry.path)? {
                if child.name.starts_with('.') {
                    continue;
                }
                if !child.dir || !declared.colors.contains(&child.name) {
                    clean = false;
                }
            }
        } else if repo.list_dir(&entry.path)?.iter().any(|child| child.dir) {
            clean = false;
        }
    }
    Ok(clean)
}

/// 读一张素材：回（条目, 字节）。层 / 配色不在声明里 = 404；名字出格 = 400。
pub fn read(
    repo: &Repo,
    package: &str,
    declared: &Declared,
    layer: &str,
    color: Option<&str>,
    name: &str,
) -> Result<(MediaFile, Vec<u8>)> {
    let package = crate::check_id(package).map_err(RepoError::BadRequest)?;
    let layer = check_name(layer).map_err(RepoError::BadRequest)?;
    let name = check_name(name).map_err(RepoError::BadRequest)?;
    let color = match color {
        Some(color) => Some(check_name(color).map_err(RepoError::BadRequest)?),
        None => None,
    };
    if !declared.layers.contains(&layer) {
        return Err(RepoError::NotFound(format!("这个包没有这一层：{layer}")));
    }
    let path = if declared.colored() {
        let Some(color) = color else {
            return Err(RepoError::NotFound(format!("{package} 是分配色的套：取图路径要带配色段")));
        };
        if !declared.colors.contains(&color) {
            return Err(RepoError::NotFound(format!("这个包没有这个配色：{color}")));
        }
        format!("{}/{layer}/{color}/{name}", dir_of(&package))
    } else {
        if color.is_some() {
            return Err(RepoError::NotFound(format!("{package} 不分配色：取图路径不要带配色段")));
        }
        format!("{}/{layer}/{name}", dir_of(&package))
    };
    if !name.ends_with(&format!(".{}", declared.format)) {
        return Err(RepoError::NotFound(format!("素材格式是 {}：{name}", declared.format)));
    }
    let read = repo
        .read_file(&path)
        .map_err(|error| match error {
            RepoError::NotFound(_) => RepoError::NotFound(format!("没有这张素材：{path}")),
            other => other,
        })?;
    let file = MediaFile { name: name.clone(), bytes: read.content.len(), etag: read.etag };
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

/// 挑图：`(包 id, seed, 层表)` → 每层一张图。
///
/// 单独一个模块是为了让金矢量测试与 `wire.md` 的公式贴着放；`pub use` 在文件顶上，
/// 调用方只写 `media::pick_all`。
pub mod pick {
    use super::Layer;

    /// 公式版本。改了公式就得换版本。v1（成品图集 + `% count`）没发布过，直接改成了 v2；
    /// 从此以后「改公式」等于「新开一套包」，不回改老包。
    pub const PICK_VERSION: u32 = 2;

    /// 有配色的套怎么配色。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ColorMode {
        /// 整张一个配色（对齐 robohash.org 的 `assemble(color=…)`）。
        Whole,
        /// 每层各自一个配色。
        Layer,
    }

    impl ColorMode {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Whole => "whole",
                Self::Layer => "layer",
            }
        }
    }

    /// 挑出来的一层：`path` 就是清单里那个 `name`（直接拿去拼 URL / 当缓存键）。
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Picked {
        pub layer: String,
        pub color: Option<String>,
        pub index: u32,
        pub path: String,
    }

    /// 金矢量：`(包 id, seed, 模式, 层名, 配色表, 形状数) -> (配色, 形状序号)`。
    ///
    /// 每一条都当过判据：Python 与这里的实现逐字节一致（生成命令写在下面）。客户端
    /// 复刻公式时拿这些条做单测 —— 对不上就是漂移。
    ///
    /// Python:
    /// ```text
    /// h_a = hashlib.sha256(p.encode() + b'\0' + s.encode()).digest()
    /// h_l = hashlib.sha256(p.encode() + b'\0' + s.encode() + b'\0' + l.encode()).digest()
    /// src = h_l if mode == 'layer' else h_a
    /// color = colors[int.from_bytes(src[:8], 'big') % len(colors)]
    /// index = int.from_bytes(h_l[8:16], 'big') % count
    /// ```
    pub const GOLDEN: [(&str, &str, ColorMode, &str, &[&str], u32, Option<&str>, u32); 8] = [
        ("robohash-robots", "sess-1", ColorMode::Whole, "body", ROBOTS_COLORS, 10, Some("red"), 2),
        ("robohash-robots", "sess-1", ColorMode::Layer, "body", ROBOTS_COLORS, 10, Some("blue"), 2),
        ("robohash-robots", "sess-2", ColorMode::Whole, "mouth", ROBOTS_COLORS, 10, Some("blue"), 4),
        ("robohash-robots", "会话-中文", ColorMode::Layer, "eyes", ROBOTS_COLORS, 10, Some("pink"), 9),
        ("robohash-cats", "sess-1", ColorMode::Whole, "fur", &[], 10, None, 6),
        ("robohash-cats", "sess-1", ColorMode::Whole, "eyes", &[], 15, None, 9),
        ("robohash-humans", "sess-1", ColorMode::Whole, "top", &[], 365, None, 348),
        ("robohash-robots", "sess-1", ColorMode::Whole, "body", ROBOTS_COLORS, 1, Some("red"), 0),
    ];

    /// set1 的十个配色（与元素仓的包 JSON 逐字一致）。
    pub const ROBOTS_COLORS: &[&str] =
        &["blue", "brown", "green", "grey", "orange", "pink", "purple", "red", "white", "yellow"];

    fn digest(package: &str, seed: &str, layer: Option<&str>) -> [u8; 32] {
        let mut material = Vec::with_capacity(package.len() + seed.len() + 2 + layer.map_or(0, str::len));
        material.extend_from_slice(package.as_bytes());
        material.push(0);
        material.extend_from_slice(seed.as_bytes());
        if let Some(layer) = layer {
            material.push(0);
            material.extend_from_slice(layer.as_bytes());
        }
        nous_repo::sha256(&material)
    }

    fn slot(head: &[u8; 32]) -> u64 {
        u64::from_be_bytes(head[..8].try_into().expect("前 8 字节"))
    }

    /// 按公式挑一整套。任何一个输入不成立就回 `None`（**不猜**第一张）。
    pub fn pick_all(
        package: &str,
        seed: &str,
        format: &str,
        layers: &[Layer],
        mode: ColorMode,
    ) -> Option<Vec<Picked>> {
        let package = package.trim();
        if package.is_empty() || layers.is_empty() || !super::is_format(format) {
            return None;
        }
        let avatar = digest(package, seed, None);
        let mut picked = Vec::with_capacity(layers.len());
        for layer in layers {
            let head = digest(package, seed, Some(&layer.name));
            let colors: Vec<&str> =
                layer.shapes.iter().filter_map(|shape| shape.color.as_deref()).collect();
            let color = if colors.is_empty() {
                None
            } else {
                let source = match mode {
                    ColorMode::Whole => &avatar,
                    ColorMode::Layer => &head,
                };
                Some(colors[(slot(source) % colors.len() as u64) as usize].to_string())
            };
            if colors.is_empty() && layer.shapes.len() != 1 {
                return None;
            }
            let count = layer
                .shapes
                .iter()
                .find(|shape| shape.color.as_deref() == color.as_deref())
                .map(|shape| shape.count)
                .filter(|count| *count > 0)?;
            let index = (u64::from_be_bytes(head[8..16].try_into().expect("形状槽")) % count as u64) as u32;
            let path = match &color {
                Some(color) => format!("{}/{color}/{index:04}.{format}", layer.name),
                None => format!("{}/{index:04}.{format}", layer.name),
            };
            picked.push(Picked { layer: layer.name.clone(), color, index, path });
        }
        Some(picked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(name: &str, colors: &[&str], count: u32) -> Layer {
        Layer {
            name: name.to_string(),
            shapes: if colors.is_empty() {
                vec![Shapes { color: None, count }]
            } else {
                colors.iter().map(|c| Shapes { color: Some((*c).to_string()), count }).collect()
            },
        }
    }

    /// 金矢量：公式改一个字这里就红。
    #[test]
    fn the_pick_formula_matches_the_golden_vectors() {
        for (package, seed, mode, layer_name, colors, count, color, index) in pick::GOLDEN {
            let layers = [layer(layer_name, colors, count)];
            let picked = pick::pick_all(package, seed, "png", &layers, mode).expect("挑得出");
            assert_eq!(picked.len(), 1);
            assert_eq!(picked[0].index, index, "{package}/{seed}/{mode:?}/{layer_name}");
            assert_eq!(picked[0].color.as_deref(), color, "{package}/{seed}/{mode:?}/{layer_name}");
            let want = match picked[0].color.as_deref() {
                Some(color) => format!("{layer_name}/{color}/{index:04}.png"),
                None => format!("{layer_name}/{index:04}.png"),
            };
            assert_eq!(picked[0].path, want);
        }
    }

    /// 同一个 seed 每次都一样；分隔符与非空检查都有效。
    #[test]
    fn pick_is_stable_and_the_separator_matters() {
        let layers = [layer("body", pick::ROBOTS_COLORS, 10), layer("mouth", pick::ROBOTS_COLORS, 10)];
        let once = pick::pick_all("robohash-robots", "sess-1", "png", &layers, ColorMode::Whole);
        for _ in 0..8 {
            assert_eq!(
                pick::pick_all("robohash-robots", "sess-1", "png", &layers, ColorMode::Whole),
                once
            );
        }
        // `0x00` 分隔：`ab`+`c` 与 `a`+`bc` 拼出来不一样。
        let one = [layer("x", &[], 1000)];
        assert_ne!(
            pick::pick_all("ab", "c", "png", &one, ColorMode::Whole),
            pick::pick_all("a", "bc", "png", &one, ColorMode::Whole),
        );
        // 层名也是材料的一部分：换层名（不是换顺序）就是另一张图。
        let a = [layer("mouth", &[], 1000)];
        let b = [layer("eyes", &[], 1000)];
        assert_ne!(
            pick::pick_all("p", "s", "png", &a, ColorMode::Whole).expect("挑得出")[0].index,
            pick::pick_all("p", "s", "png", &b, ColorMode::Whole).expect("挑得出")[0].index,
        );
    }

    /// 换配色不换脸：同一层的形状槽与配色槽分开取。
    #[test]
    fn switching_the_color_mode_keeps_the_shape() {
        let layers = [layer("mouth", pick::ROBOTS_COLORS, 10)];
        let whole = pick::pick_all("robohash-robots", "sess-1", "png", &layers, ColorMode::Whole).unwrap();
        let per_layer =
            pick::pick_all("robohash-robots", "sess-1", "png", &layers, ColorMode::Layer).unwrap();
        assert_eq!(whole[0].index, per_layer[0].index, "形状槽只认 H_layer[8..16]");
    }

    /// 不可用的输入回 `None`，不回第一张。
    #[test]
    fn pick_refuses_impossible_inputs_instead_of_guessing() {
        let empty = [layer("body", &[], 0)];
        assert_eq!(pick::pick_all("", "sess-1", "png", &empty, ColorMode::Whole), None);
        assert_eq!(pick::pick_all("robohash-robots", "s", "png", &[], ColorMode::Whole), None);
        assert_eq!(pick::pick_all("robohash-robots", "s", "PNG", &empty, ColorMode::Whole), None);
        assert_eq!(pick::pick_all("robohash-robots", "s", "png", &empty, ColorMode::Whole), None);
        // 无配色的层必须正好一组形状：形状表畸形的输入不猜。
        let mut two = layer("body", &[], 10);
        two.shapes.push(Shapes { color: None, count: 4 });
        assert_eq!(pick::pick_all("p", "s", "png", &[two], ColorMode::Whole), None);
    }

    #[test]
    fn names_are_one_narrow_shape() {
        for good in ["0001.png", "robot-042.webp", "a", "x_1.PNG", "face-colors"] {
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
        let ok = serde_json::json!({
            "media": { "format": "png", "colors": ["blue", "red"], "layers": ["body", "mouth"] }
        });
        assert_eq!(
            Declared::from_fields(&ok),
            Some(Declared {
                format: "png".into(),
                colors: vec!["blue".into(), "red".into()],
                layers: vec!["body".into(), "mouth".into()],
            })
        );
        // 只给 text 的旧式元素（没有 media 块）不是错误，只是没有素材。
        assert_eq!(Declared::from_fields(&serde_json::json!({ "text": "x" })), None);
        for bad in [
            serde_json::json!({ "media": {} }),
            serde_json::json!({ "media": { "format": "png" } }),
            serde_json::json!({ "media": { "format": "png", "layers": [] } }),
            serde_json::json!({ "media": { "format": "PNG", "layers": ["body"] } }),
            serde_json::json!({ "media": { "format": "png", "layers": ["body", "body"] } }),
            serde_json::json!({ "media": { "format": "png", "layers": ["body"], "colors": ["red", "red"] } }),
            serde_json::json!({ "media": { "format": "png", "layers": ["a/b"] } }),
            serde_json::json!({ "media": { "format": "png", "layers": [7] } }),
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