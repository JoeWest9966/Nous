//! 模块运行时启停的覆盖集（L2）：内存 RwLock + 可选落盘 TOML。
//!
//! - 只记**覆盖过**的行：`{ "Element_Core" = false }` 这样的 TOML 顶层布尔键。
//! - `NOUS_DATA` 没配就只在内存里，不猜一个数据根出来（与 updates 缓存同规矩）。
//! - `requestId` 是幂等锚：重放回第一次的回执，`version` 不重复涨；锚只留最近 50 个
//!   （与 sessions pin 的淘汰口径一致）。
//! - 写盘顺序是「先写临时文件 → sync → rename」，回执与覆盖行在同一个临界区里改完，
//!   落盘失败整体回滚，不许出现「内存变了、盘没变」的假成功。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde_json::{json, Value};

/// `$NOUS_DATA/module-toggles.toml` 的文件名，宿主只传数据根，文件名只有这一份。
pub const TOGGLES_FILE: &str = "module-toggles.toml";
/// 幂等锚的保留窗口（与 sessions pin 一致）。
pub const MAX_RECEIPTS: usize = 50;

/// 一次 `POST /v1/modules/:name/enabled` 的回执。回包字段就是这里的对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToggleReceipt {
    pub name: String,
    pub enabled: bool,
    pub changed: bool,
    pub version: u64,
    pub applied_at: String,
    pub enabled_routes: usize,
    pub total_routes: usize,
    pub request_id: String,
}

impl ToggleReceipt {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "enabled": self.enabled,
            "changed": self.changed,
            "version": self.version,
            "appliedAt": self.applied_at,
            "routes": { "enabled": self.enabled_routes, "total": self.total_routes },
            "requestId": self.request_id,
        })
    }
}

/// 运行时覆盖状态。所有操作同步：`RwLock` 只护进程内这一份，不碰 durable / store 两库。
pub struct ModuleToggles {
    inner: RwLock<TogglesInner>,
    path: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct TogglesInner {
    overrides: BTreeMap<String, bool>,
    receipts: BTreeMap<String, ToggleReceipt>,
    /// 只按有效变更增长：重放不涨。
    next_version: u64,
    /// 最近一次落盘的字节，用来避免无意义的 rename（同内容不写第二次）。
    saved_lines: String,
}

impl Default for ModuleToggles {
    fn default() -> Self {
        Self {
            inner: RwLock::new(TogglesInner::default()),
            path: None,
        }
    }
}

impl std::fmt::Debug for ModuleToggles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleToggles")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ModuleToggles {
    /// 启动期读一次盘。读不出来（坏 TOML / 权限）就把错误交回宿主，由它如实记日志；
    /// 不静默当作空覆盖集 —— 那会让「盘上关着、进程里开着」两边分叉。
    pub fn open(data_root: Option<&Path>) -> Result<Self, String> {
        let path = data_root.map(|root| root.join(TOGGLES_FILE));
        let mut inner = TogglesInner::default();
        if let Some(path) = &path {
            if path.exists() {
                let text = std::fs::read_to_string(path)
                    .map_err(|error| format!("读 {}: {error}", path.display()))?;
                inner.overrides = parse_overrides(&text)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                inner.saved_lines = serialize_overrides(&inner.overrides);
            }
        }
        Ok(Self {
            inner: RwLock::new(inner),
            path,
        })
    }

    /// 给宿主/测试用的显式路径装配：路径就是开关文件本身（可叫别的名字）。
    pub fn at_file(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        let mut inner = TogglesInner::default();
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("读 {}: {error}", path.display()))?;
            inner.overrides = parse_overrides(&text)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            inner.saved_lines = serialize_overrides(&inner.overrides);
        }
        Ok(Self {
            inner: RwLock::new(inner),
            path: Some(path),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 查一个模块当前是否被关掉。没覆盖过 = 按清单走（manifest）。
    pub fn is_enabled(&self, name: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .overrides
            .get(name)
            .copied()
            .unwrap_or(true)
    }

    /// 这个模块有没有被显式覆盖过（`enabledSource` 的唯一来源）。
    pub fn has_override(&self, name: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .overrides
            .contains_key(name)
    }

    pub fn overridden(&self) -> BTreeMap<String, bool> {
        self.inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .overrides
            .clone()
    }

    /// 在已有覆盖集之上「假设某个模块是某个状态」求值，给回包里的 routes 两格用。
    /// 不落盘、不改真状态 —— 只是把 `line_enabled` 的唯一判据跑一遍。
    pub fn with_hypothesis(&self, name: &str, enabled: bool) -> BTreeMap<String, bool> {
        let mut map = self.overridden();
        map.insert(name.to_string(), enabled);
        map
    }

    /// 同一临界区里完成：查锚 → 改覆盖 → 涨版本 → 记回执 → 写盘。
    /// 写盘失败时回滚内存变更与回执，重放按全新请求执行（wire.md 的提交边界）。
    ///
    /// `enabled_routes` 在**锁外**先算：它是纯求值（「假设这个模块是这个状态，路由几条开」），
    /// 但调用方很容易在闭包里反过来查 toggles（with_hypothesis / overridden）——
    /// 那就是拿着写锁再拿读锁的自死锁（2026-11-28 真踩过，单测闭包不碰 toggles 所以没拦住）。
    pub fn apply<F: Fn(bool) -> usize>(
        &self,
        name: &str,
        enabled: bool,
        request_id: &str,
        now: &str,
        total_routes: usize,
        enabled_routes: F,
    ) -> ToggleReceipt {
        let routes_count = enabled_routes(enabled);
        let mut inner = self.inner.write().unwrap_or_else(|poison| poison.into_inner());
        if let Some(receipt) = inner.receipts.get(request_id) {
            return receipt.clone();
        }
        // 有效状态比：没覆盖过的模块按清单默认（开）算，「本来就是开」再开一次不算变更。
        let previous = inner.overrides.get(name).copied();
        let changed = previous.unwrap_or(true) != enabled;
        let version = if changed {
            inner.next_version += 1;
            inner.overrides.insert(name.to_string(), enabled);
            inner.next_version
        } else {
            inner.next_version
        };
        let receipt = ToggleReceipt {
            name: name.to_string(),
            enabled,
            changed,
            version,
            applied_at: now.to_string(),
            enabled_routes: routes_count,
            total_routes,
            request_id: request_id.to_string(),
        };
        let lines = serialize_overrides(&inner.overrides);
        // 同内容不写第二次；**没变更就完全不碰盘**（空覆盖集也会序列化出注释头，
        // 那不是用户改过任何东西，不该留一个只有注释的文件）。
        // saved_lines 在本临界区里比，write_disk 不许再碰锁
        //（apply 持着写锁，里面再拿读锁就是自死锁 —— 2026-11-28 真踩过）。
        let unchanged = !changed || lines == inner.saved_lines;
        if unchanged {
            // 盘上就是这份内容（或压根没有落盘路径）：直接算成功。
        } else if let Err(error) = self.write_disk(&lines) {
            // 补偿：内存回到写之前 —— 原来有覆盖行的**恢复原值**，没有的才删。
            // 只会 remove 的话，「false → true 写失败」会把 false 行整个弄丢。
            if changed {
                inner.next_version -= 1;
                match previous {
                    Some(value) => {
                        inner.overrides.insert(name.to_string(), value);
                    }
                    None => {
                        inner.overrides.remove(name);
                    }
                }
            }
            eprintln!("nous-server: 写 {} 失败，模块开关只在内存里生效：{error}",
                self.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
        } else {
            inner.saved_lines = lines;
        }
        // 锚无论 changed 与否都记：下一次同 requestId 必须回到同一份回包。
        inner.receipts.insert(request_id.to_string(), receipt.clone());
        while inner.receipts.len() > MAX_RECEIPTS {
            let oldest = inner
                .receipts
                .keys()
                .next()
                .cloned()
                .unwrap_or_default();
            inner.receipts.remove(&oldest);
        }
        receipt
    }

    /// 落盘：临时文件 → sync → rename。**不许碰 `inner` 的锁**（调用方持着写锁）。
    fn write_disk(&self, lines: &str) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let parent = path.parent().ok_or_else(|| "开关文件没有父目录".to_string())?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("建 {}: {error}", parent.display()))?;
        let staged = path.with_extension("toml.tmp");
        {
            let mut handle = std::fs::File::create(&staged)
                .map_err(|error| format!("建 {}: {error}", staged.display()))?;
            handle
                .write_all(lines.as_bytes())
                .and_then(|()| handle.sync_all())
                .map_err(|error| format!("写 {}: {error}", staged.display()))?;
        }
        std::fs::rename(&staged, path)
            .map_err(|error| format!("rename {} → {}: {error}", staged.display(), path.display()))
    }
}

/// 只认顶层 `name = bool` 行；其它行（注释、空行）忽略。
/// 严格解析：出现不是布尔的值就报错，不静默丢掉用户的开关。
pub fn parse_overrides(text: &str) -> Result<BTreeMap<String, bool>, String> {
    let mut out = BTreeMap::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(|| {
            format!("第 {} 行不是 `name = bool`：{line}", index + 1)
        })?;
        let name = key.trim().trim_matches('"');
        if name.is_empty() {
            return Err(format!("第 {} 行的模块名是空的", index + 1));
        }
        let value = value.trim();
        let enabled = match value {
            "true" => true,
            "false" => false,
            _ => return Err(format!("第 {} 行的值不是 true/false：{value}", index + 1)),
        };
        out.insert(name.to_string(), enabled);
    }
    Ok(out)
}

/// 落盘形状：只记覆盖过的行，形如 `"Element_Core" = false`。
pub fn serialize_overrides(overrides: &BTreeMap<String, bool>) -> String {
    let mut out = String::from("# nous 模块运行时覆盖（只记改过的行）\n");
    for (name, enabled) in overrides {
        out.push_str(&format!("\"{name}\" = {enabled}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_serialize_round_trip_only_overridden_lines() {
        let text = "# 注释\n\"Element_Core\" = false\n\"Skill\" = true\n";
        let parsed = parse_overrides(text).unwrap();
        assert_eq!(parsed["Element_Core"], false);
        assert_eq!(parsed["Skill"], true);
        let lines = serialize_overrides(&parsed);
        assert_eq!(parse_overrides(&lines).unwrap(), parsed);
    }

    #[test]
    fn bad_boolean_is_an_error_not_a_silent_default() {
        let error = parse_overrides("\"x\" = 1\n").unwrap_err();
        assert!(error.contains("true/false"), "{error}");
    }

    #[test]
    fn replay_returns_the_first_receipt_and_does_not_bump_version() {
        let toggles = ModuleToggles::default();
        let enabled_routes = |enabled: bool| if enabled { 8 } else { 0 };
        let first = toggles.apply("x", false, "r1", "t1", 8, enabled_routes);
        assert_eq!(first.version, 1);
        assert_eq!(first.changed, true);
        let replay = toggles.apply("x", true, "r1", "t2", 8, enabled_routes);
        assert_eq!(replay, first, "重放回第一次的回执，连路由计数也不重算");
        let second = toggles.apply("x", true, "r2", "t3", 8, enabled_routes);
        assert_eq!(second.version, 2);
    }

    #[test]
    fn overrides_survive_a_restart_and_only_changed_lines_are_on_disk() {
        let path = std::env::temp_dir().join(format!(
            "nous-toggle-{}-{:?}", std::process::id(), std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let toggles = ModuleToggles::at_file(&path).unwrap();
        let count = |_: bool| 1;
        toggles.apply("Element_Core", false, "r1", "t1", 1, count);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"Element_Core\" = false"), "{text}");
        assert!(!text.contains("\"Device\""), "只记覆盖过的行：{text}");
        let reopened = ModuleToggles::at_file(&path).unwrap();
        assert_eq!(reopened.is_enabled("Element_Core"), false, "启动读回来");
        assert_eq!(reopened.is_enabled("Device"), true, "没覆盖过就按清单");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn routes_callback_may_requery_toggles_without_deadlock() {
        // 死锁回归 #2：apply 持写锁调 enabled_routes，闭包里反查 with_hypothesis /
        // overridden（真 handler 就是这么用的）—— 回调必须已在锁外算完。
        let toggles = ModuleToggles::default();
        let receipt = toggles.apply("x", false, "r1", "t1", 9, |enabled| {
            let hypothetical = toggles.with_hypothesis("x", enabled);
            hypothetical.values().filter(|v| **v).count()
        });
        assert_eq!(receipt.enabled_routes, 0, "假设关掉后没有开着的覆盖行");
        let replay = toggles.apply("x", true, "r1", "t2", 9, |enabled| {
            toggles.with_hypothesis("x", enabled).len()
        });
        assert_eq!(replay, receipt, "重放回第一次回执");
    }

    #[test]
    fn enable_on_a_never_overridden_module_is_no_change() {
        // 死锁回归：apply 持写锁时 write_disk 不许再拿读锁（2026-11-28 真踩过）。
        // 这条测试带落盘路径，死锁会挂死而不是失败。
        let path = std::env::temp_dir().join(format!(
            "nous-toggle-deadlock-{}-{:?}", std::process::id(), std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let toggles = ModuleToggles::at_file(&path).unwrap();
        let count = |_: bool| 1;
        let first = toggles.apply("x", true, "r1", "t1", 1, count);
        assert_eq!((first.changed, first.version), (false, 0), "默认开的再开一次不算变更");
        assert!(!path.exists(), "没变更就不落盘：{path:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn no_change_still_records_the_anchor_without_bumping_version() {
        let toggles = ModuleToggles::default();
        let count = |_: bool| 1;
        let first = toggles.apply("x", true, "r1", "t1", 1, count);
        assert_eq!((first.changed, first.version), (false, 0));
        let replay = toggles.apply("x", false, "r1", "t2", 1, count);
        assert_eq!(replay, first);
    }
}
