//! #84：扩展源码的管理动作。
//!
//! 这里只操作内容仓里 `Extension/` 那份源码目录（平台能力在 `nous-repo`，进程在
//! `runtime`）：写文件是原子写，垃圾站移动是 rename，删除名单落数据根（`NOUS_DATA`，
//! 这台机器的状态，不进内容仓）。本模块不 spawn git、不读取环境变量、不持有运行时状态。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{ExtError, ExtResult};
use crate::runtime::now_ms;

/// 删除名单的**旧**位置（`<扩展私库根>/deleted-extensions.json`）。
///
/// 2026-12-08 合仓后名单搬到数据根（[`DATA_DELETED`]）：内容仓只放内容，
/// 「谁卸载过什么」是这台机器的状态。这里只剩**升级兜底**：老部署的名单还在
/// 私库根，照读一次（否则升级后已删的扩展会被 git pull 复活）。
pub const REPO_DELETED_FILE: &str = "deleted-extensions.json";
/// 删除名单在数据根下的相对路径（从垃圾站父目录推导：`NOUS_DATA/extend/deleted.json`）。
pub const DATA_DELETED: &str = "extend/deleted.json";
/// 类别词表（在私库里，随发布进历史）。
pub const REPO_CATEGORIES_FILE: &str = "categories.json";
/// 三个核心扩展：引擎自己需要，不能本地删。
pub const CORE_EXTENSIONS: &[&str] = &["nous", "skills", "prompts"];

/// 把垃圾站条目名拆回 `(扩展名, 卸载毫秒)`。名字里可能带 `-`，所以只按最后一个
/// `-<数字>` 切；拆不出来就整串当名字、时间记 0（旧垃圾站条目也不许变成看不见的黑洞）。
fn split_trash_entry(entry: &str) -> (String, u64) {
    match entry.rsplit_once('-') {
        Some((name, stamp)) if !name.is_empty() => match stamp.parse::<u64>() {
            Ok(ms) => (name.to_string(), ms),
            Err(_) => (entry.to_string(), 0),
        },
        _ => (entry.to_string(), 0),
    }
}

/// 删除名单在数据根下的位置：`<trash 父目录>/extend/deleted.json`（= `NOUS_DATA/extend/deleted.json`）。
///
/// 垃圾站与名单同属一套布局（`<data>/extend-trash` 的兄弟 `extend/deleted.json`），
/// 所以数据根从垃圾站推导，不另读环境变量 —— 数据根只有一个入口（宿主装配时传下来）。
/// 推导不出来（垃圾站是光名字的相对路径）就回 `None`，调用方退回旧位置，不猜数据根。
pub fn deleted_file(trash: &Path) -> Option<PathBuf> {
    let parent = trash.parent().filter(|parent| !parent.as_os_str().is_empty())?;
    Some(parent.join(DATA_DELETED))
}

/// 扫描扩展目录时跳过删除名单里的名字（名单是机器状态，住在数据根，不随发布走）。
///
/// `at` 是名单的新位置；`None` 只读旧位置。两处取并集，见 [`deleted_names`]。
pub fn scan_active(
    root: &Path,
    at: Option<&Path>,
) -> Vec<(PathBuf, ExtResult<crate::manifest::LoadedManifest>)> {
    let deleted = deleted_names(root, at);
    crate::manifest::scan(root)
        .into_iter()
        .filter(|(dir, _)| {
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            !deleted.iter().any(|item| item == &name)
        })
        .collect()
}
/// 新建扩展落下的三个文件（名字与顺序稳定，判据逐个数）。
pub const SCAFFOLD_FILES: &[&str] = &["nous.json", "README.md", "main.rs"];

#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub name: String,
    pub category: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DuplicateOptions {
    pub name: String,
    pub to: String,
    /// 解绑变体：清单里的 file / entry 也改成新名字。
    pub unbind: bool,
}

/// 扩展源码根 + 垃圾站根。
/// HEAD 回退回调。手写 Debug 只为让 `AdminStore` 继续保持 `#[derive(Debug)]`。
#[derive(Clone)]
pub struct HeadRestore(pub std::sync::Arc<dyn Fn(&std::path::Path, &str) -> std::result::Result<(), String> + Send + Sync>);
impl std::fmt::Debug for HeadRestore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("HeadRestore(...)") }
}

#[derive(Debug, Clone)]
pub struct AdminStore {
    pub root: PathBuf,
    /// `NOUS_DATA/extend-trash/`，不在内容仓里（机器状态，不随发布走）。
    pub trash: PathBuf,
    /// #84 HEAD 回退：由 app 装配注入（唯一 git 调用面在 nous-repo），ext 自己不 spawn git。
    pub head_restore: Option<HeadRestore>,
}

impl AdminStore {
    pub fn new(root: impl Into<PathBuf>, trash: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), trash: trash.into(), head_restore: None }
    }

    fn dir(&self, name: &str) -> ExtResult<PathBuf> {
        let name = valid_name(name)?;
        // 合仓后扩展住在类别目录里（`工具/搜索/xxx`）：先找盘上真实位置，
        // 找不到（新建时还不存在）就回落 kind 根。
        Ok(nous_repo::entry_rel(&self.root, name)
            .map(|rel| self.root.join(rel))
            .unwrap_or_else(|| self.root.join(name)))
    }

    /// 新建时要落的目录：`<类别>/<name>`（类别空 = kind 根）。
    fn dir_for_new(&self, name: &str, category: &str) -> ExtResult<PathBuf> {
        let name = valid_name(name)?;
        let category = category.trim().trim_matches('/');
        if category.is_empty() {
            return Ok(self.root.join(name));
        }
        let category = nous_repo::check_category(category)
            .map_err(|error| ExtError::Spawn(format!("类别不合法：{error}")))?;
        Ok(self.root.join(category).join(name))
    }

    /// 删除名单的写入位置：`<trash 父目录>/extend/deleted.json`（= `NOUS_DATA/extend/deleted.json`）。
    ///
    /// 从垃圾站推导而不是从扩展根：垃圾站本来就在数据根下，两者同属一份机器状态；
    /// 推导不出来（垃圾站是光名字的相对路径）就退回旧位置，不猜数据根。
    fn deleted_path(&self) -> PathBuf {
        deleted_file(&self.trash).unwrap_or_else(|| self.root.join(REPO_DELETED_FILE))
    }

    fn categories_path(&self) -> PathBuf {
        self.root.join(REPO_CATEGORIES_FILE)
    }

    /// 写删除名单：只写数据根那一处；旧位置（升级前的部署）存在时**一并改写**。
    ///
    /// 不写旧位置会让「装回来」失效：读取取的是并集（[`deleted_names`]），旧文件里的
    /// 名字会永远压着它 —— 装回后下一次扫描又把它当成已删除，等于复活不了。
    fn write_deleted(&self, names: &[String]) -> ExtResult<()> {
        let bytes = serde_json::to_vec_pretty(names).unwrap_or_default();
        let path = self.deleted_path();
        write_file(&path, &bytes)?;
        let legacy = self.root.join(REPO_DELETED_FILE);
        if legacy != path && legacy.is_file() {
            write_file(&legacy, &bytes)?;
        }
        Ok(())
    }

    pub fn deleted(&self) -> Vec<String> {
        deleted_names(&self.root, Some(&self.deleted_path()))
    }

    /// #110：名字在不在注册表里 —— 启用中目录 / 删除名单 / 垃圾站 / 内置都算。
    /// 只读，不因为查询建目录；refs 的 404 只认这个口径。
    pub fn known(&self, name: &str) -> bool {
        if CORE_EXTENSIONS.contains(&name) || self.deleted().iter().any(|item| item == name) {
            return true;
        }
        if scan_active(&self.root, Some(&self.deleted_path())).iter().any(|(dir, _)| {
            dir.file_name().is_some_and(|part| part.to_string_lossy() == name)
        }) {
            return true;
        }
        self.trash_items().iter().any(|item| item["name"] == name)
    }

    pub fn categories(&self) -> Vec<String> {
        read_string_array(&self.categories_path())
    }

    /// 新建扩展骨架：目录 + 三个文件，不做 git 提交。
    pub fn create(&self, input: &CreateOptions) -> ExtResult<Value> {
        let category = input.category.as_deref().unwrap_or("");
        let dir = self.dir_for_new(&input.name, category)?;
        if dir.exists() || self.dir(&input.name)?.exists() {
            return Err(ExtError::Spawn(format!("扩展 {} 已存在", input.name)));
        }
        fs::create_dir_all(&dir)
            .map_err(|error| ExtError::Spawn(format!("mkdir {}: {error}", dir.display())))?;
        let mut manifest = json!({
            "name": input.name,
            "version": "0.1.0",
            "protocol": 3,
            "file": format!("exts-{}", input.name),
            "entry": format!("exts-{}", input.name),
            "sections": [],
            "handles": [],
            "summary": format!("{}（#84 新建）", input.name),
        });
        if let Some(category) = &input.category {
            if !category.trim().is_empty() {
                manifest["category"] = json!(category);
            }
        }
        let readme = format!("# {}\n\n由 `POST /v1/extensions/create` 生成。\n", input.name);
        let main = format!("// {} 的入口骨架。编译产物放在 artifacts/ 下。\nfn main() {{}}\n", input.name);
        write_file(&dir.join(SCAFFOLD_FILES[0]), manifest.to_string().as_bytes())?;
        write_file(&dir.join(SCAFFOLD_FILES[1]), readme.as_bytes())?;
        write_file(&dir.join(SCAFFOLD_FILES[2]), main.as_bytes())?;
        Ok(json!({
            "name": input.name,
            "dir": dir.to_string_lossy().into_owned(),
            "files": SCAFFOLD_FILES,
        }))
    }

    /// 整目录复制：除 `nous.json` 外逐个文件字节不变。
    pub fn duplicate(&self, input: &DuplicateOptions) -> ExtResult<Value> {
        let source = self.dir(&input.name)?;
        if !source.is_dir() {
            return Err(ExtError::Spawn(format!("扩展 {} 不存在", input.name)));
        }
        // 副本落在**源扩展所在的类别**里（同一条扩展的变体不该被搬到未分类）。
        let category = nous_repo::entry_rel(&self.root, &input.name)
            .and_then(|rel| rel.rsplit_once('/').map(|(category, _)| category.to_string()))
            .unwrap_or_default();
        let target = self.dir_for_new(&input.to, &category)?;
        if target.exists() {
            return Err(ExtError::Spawn(format!("扩展 {} 已存在", input.to)));
        }
        let mut files = Vec::new();
        for entry in fs::read_dir(&source)
            .map_err(|error| ExtError::Spawn(format!("read {}: {error}", source.display())))?
        {
            let entry = entry.map_err(|error| ExtError::Spawn(error.to_string()))?;
            if !entry.path().is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let content = fs::read(entry.path())
                .map_err(|error| ExtError::Spawn(format!("read {}: {error}", entry.path().display())))?;
            if name == "nous.json" {
                let mut manifest: Value = serde_json::from_slice(&content)
                    .map_err(|error| ExtError::Spawn(format!("解析清单：{error}")))?;
                manifest["name"] = json!(input.to);
                if input.unbind {
                    manifest["file"] = json!(format!("exts-{}", input.to));
                    manifest["entry"] = json!(format!("exts-{}", input.to));
                }
                let bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
                write_file(&target.join(&name), &bytes)?;
            } else {
                write_file(&target.join(&name), &content)?;
            }
            files.push(name);
        }
        files.sort();
        Ok(json!({ "name": input.name, "to": input.to, "files": files }))
    }

    /// 卸载：源码移到垃圾站 + 记删除名单。核心扩展直接拒。
    pub fn uninstall(&self, name: &str) -> ExtResult<Value> {
        if CORE_EXTENSIONS.contains(&name) {
            return Err(ExtError::Spawn(format!("核心扩展 {name} 不许本地删")));
        }
        let dir = self.dir(name)?;
        if !dir.is_dir() {
            return Err(ExtError::Spawn(format!("扩展 {name} 不存在")));
        }
        fs::create_dir_all(&self.trash)
            .map_err(|error| ExtError::Spawn(format!("mkdir {}: {error}", self.trash.display())))?;
        let trashed = self.trash.join(format!("{name}-{}", now_ms()));
        fs::rename(&dir, &trashed)
            .map_err(|error| ExtError::Spawn(format!("移到垃圾站失败：{error}")))?;
        let mut deleted = self.deleted();
        if !deleted.iter().any(|item| item == name) {
            deleted.push(name.to_string());
            deleted.sort();
            self.write_deleted(&deleted)?;
        }
        Ok(json!({
            "name": name,
            "trashed": trashed.to_string_lossy().into_owned(),
            "deleted": deleted,
        }))
    }

    /// 垃圾站里有什么。`uninstall` 把源码目录 rename 成 `<name>-<ms>`，
    /// 名字里就带着卸载时间 —— 不用额外记一份索引，垃圾站本身是唯一真相。
    /// 界面上「装回来 / 彻底删除」都要先能看见它，否则点了卸载就等于扔了。
    pub fn trash_items(&self) -> Vec<Value> {
        let Ok(entries) = fs::read_dir(&self.trash) else { return Vec::new() };
        let mut items = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() { continue; }
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            let (name, trashed_at) = split_trash_entry(&entry_name);
            items.push(json!({
                "name": name,
                "entry": entry_name,
                "trashed_at": trashed_at,
                "has_manifest": path.join("nous.json").is_file(),
                "dir": path.to_string_lossy().into_owned(),
            }));
        }
        // 新的在前：一次卸载留下好几份时，人想装回的是最近那份。
        items.sort_by_key(|item| std::cmp::Reverse(item["trashed_at"].as_u64().unwrap_or(0)));
        items
    }

    /// 彻底删掉垃圾站里的**一份**（按 `entry`，不按名字）。
    /// 按名字删会把同一个扩展的每一次卸载都铲掉 —— 那是不可逆的，得人指着哪份删哪份。
    pub fn purge_trash(&self, entry: &str) -> ExtResult<Value> {
        let safe = valid_name(entry).map_err(|_| ExtError::Spawn(format!("垃圾站条目不合法：{entry}")))?;
        let path = self.trash.join(&safe);
        if !path.is_dir() {
            return Err(ExtError::Spawn(format!("垃圾站里没有 {entry}")));
        }
        fs::remove_dir_all(&path)
            .map_err(|error| ExtError::Spawn(format!("删除 {} 失败：{error}", path.display())))?;
        Ok(json!({ "entry": safe, "removed": true }))
    }

    /// 安装：优先垃圾站最新一份，没有就读 HEAD（由调用方先 `git restore`）。
    pub fn install(&self, name: &str) -> ExtResult<Value> {
        let dir = self.dir(name)?;
        let listed = self.deleted().iter().any(|item| item == name);
        if dir.is_dir() && !listed {
            return Err(ExtError::Spawn(format!("扩展 {name} 已在源码根")));
        }
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.trash) {
            for entry in entries.flatten() {
                let path = entry.path();
                let file = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() && file.starts_with(&format!("{name}-")) {
                    candidates.push(path);
                }
            }
        }
        candidates.sort();
        let (from, source) = if let Some(path) = candidates.last() {
            ("trash", path.clone())
        } else {
            let head = self.root.join(valid_name(name)?);
            if !head.is_dir() {
                // 工作树里没有：请 app 注入的 git 调用面从 HEAD 物化（#84 回退分支）。
                if let Some(restore) = &self.head_restore {
                    (restore.0)(&self.root, name).map_err(ExtError::Spawn)?;
                }
                if !head.is_dir() {
                    return Err(ExtError::Spawn(format!("垃圾站和 HEAD 里都没有扩展 {name}")));
                }
            }
            ("head", head)
        };
        if from == "trash" {
            // git pull 可能已带回来一个残目录：先用垃圾站的完整内容替换它。
            if dir.is_dir() {
                fs::remove_dir_all(&dir)
                    .map_err(|error| ExtError::Spawn(format!("清残目录失败：{error}")))?;
            }
            fs::rename(&source, &dir)
                .map_err(|error| ExtError::Spawn(format!("从垃圾站装回失败：{error}")))?;
        }
        let deleted: Vec<String> = self.deleted().into_iter().filter(|item| item != name).collect();
        self.write_deleted(&deleted)?;
        Ok(json!({ "name": name, "from": from }))
    }

    /// 类别词表：增 / 改名 / 删。改名同时改写所有挂它的 `nous.json.category`。
    pub fn edit_categories(&self, op: &str, name: &str, to: Option<&str>) -> ExtResult<Value> {
        let mut categories = self.categories();
        let mut affected = Vec::new();
        match op {
            "add" => {
                if !categories.iter().any(|item| item == name) {
                    categories.push(name.to_string());
                }
            }
            "rename" => {
                let to = to.ok_or_else(|| ExtError::Spawn("rename 需要 to".into()))?;
                if !categories.iter().any(|item| item == name) {
                    return Err(ExtError::Spawn(format!("词表里没有类别 {name}")));
                }
                for item in &mut categories {
                    if item == name { *item = to.to_string(); }
                }
                affected = self.rewrite_category(name, Some(to))?;
            }
            "remove" => {
                categories.retain(|item| item != name);
                affected = self.rewrite_category(name, None)?;
            }
            other => return Err(ExtError::Spawn(format!("未知词表操作：{other}"))),
        }
        categories.sort();
        categories.dedup();
        write_file(&self.categories_path(), serde_json::to_vec_pretty(&categories).unwrap_or_default().as_slice())?;
        Ok(json!({ "categories": categories, "affected": affected }))
    }

    fn rewrite_category(&self, from: &str, to: Option<&str>) -> ExtResult<Vec<String>> {
        let mut affected = Vec::new();
        // 合仓后扩展可能在类别目录里：走与运行时同一份扫描（`manifest::scan`）。
        for (dir, _) in crate::manifest::scan(&self.root) {
            let manifest_path = dir.join("nous.json");
            if !manifest_path.is_file() { continue; }
            let text = fs::read_to_string(&manifest_path)
                .map_err(|error| ExtError::Spawn(format!("read {}: {error}", manifest_path.display())))?;
            let mut manifest: Value = serde_json::from_str(&text)
                .map_err(|error| ExtError::Spawn(format!("解析清单：{error}")))?;
            if manifest.get("category").and_then(Value::as_str) != Some(from) { continue; }
            if let Some(value) = to {
                manifest["category"] = json!(value);
            } else if let Some(map) = manifest.as_object_mut() {
                map.remove("category");
            }
            write_file(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap_or_default().as_slice())?;
            if let Some(name) = dir.file_name() {
                affected.push(name.to_string_lossy().into_owned());
            }
        }
        affected.sort();
        Ok(affected)
    }

    /// 给一个扩展挂/改类别；`None` 清除。
    pub fn set_category(&self, name: &str, category: Option<&str>) -> ExtResult<Value> {
        let dir = self.dir(name)?;
        let path = dir.join("nous.json");
        if !path.is_file() {
            return Err(ExtError::Spawn(format!("扩展 {name} 的清单不存在")));
        }
        let text = fs::read_to_string(&path)
            .map_err(|error| ExtError::Spawn(format!("read {}: {error}", path.display())))?;
        let mut manifest: Value = serde_json::from_str(&text)
            .map_err(|error| ExtError::Spawn(format!("解析清单：{error}")))?;
        if let Some(value) = category {
            manifest["category"] = json!(value);
        } else if let Some(map) = manifest.as_object_mut() {
            map.remove("category");
        }
        write_file(&path, serde_json::to_vec_pretty(&manifest).unwrap_or_default().as_slice())?;
        Ok(json!({ "name": name, "category": category }))
    }
}

/// 删除名单（纯函数，运行时扫描也用它 —— 防 git pull 复活）。
///
/// 两处取并集：**新**位置 `at`（数据根，写入只写这里）与**旧**位置
/// `<root>/deleted-extensions.json`。旧位置不作写入目标，是升级兜底：老部署的名单还在
/// 私库根，不读它，升级后已删的扩展就会被下一次 git pull 复活（旧文件已存在时
/// `AdminStore::write_deleted` 会把内容同步过去，并集才不会永远压住刚装回的名字）。
pub fn deleted_names(root: &Path, at: Option<&Path>) -> Vec<String> {
    let mut names = read_string_array(&root.join(REPO_DELETED_FILE));
    if let Some(at) = at {
        for name in read_string_array(at) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// 名字必须是单一普通路径段：防 `../` 逃出私库根。
fn valid_name(name: &str) -> ExtResult<&str> {
    let path = Path::new(name);
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(_)) if components.next().is_none() && !name.is_empty() => Ok(name),
        _ => Err(ExtError::Spawn(format!("非法扩展名：{name}"))),
    }
}

fn read_string_array(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Array(items)) => {
            let mut seen = BTreeSet::new();
            items.into_iter().filter_map(|item| item.as_str().map(str::to_string))
                .filter(|item| seen.insert(item.clone())).collect()
        }
        _ => Vec::new(),
    }
}

fn write_file(path: &Path, content: &[u8]) -> ExtResult<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| ExtError::Spawn(format!("mkdir {}: {error}", parent.display())))?;
    }
    let mut file = fs::File::create(path)
        .map_err(|error| ExtError::Spawn(format!("create {}: {error}", path.display())))?;
    file.write_all(content)
        .map_err(|error| ExtError::Spawn(format!("write {}: {error}", path.display())))?;
    file.sync_all()
        .map_err(|error| ExtError::Spawn(format!("fsync {}: {error}", path.display())))?;
    Ok(())
}
