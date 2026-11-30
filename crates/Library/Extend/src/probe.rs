//! #111：一次扩展探针的**唯一五步判定**。
//!
//! `POST /v1/extensions/probe` 只调这里，端点自己不做任何一步判定（只做 HTTP 分类：
//! 名字不在注册表 → 404、legacy-js → 422）。dev 的 `nous-ext-probe` 是**场景判据**
//! （每个 EX-nn 一个 case），它复用同一批真动作（[`LoadedManifest::load`] /
//! [`Runtime::start_one`] / [`Runtime::probe_section`] / [`Runtime::kill_process`]），
//! 但不调用这个五步合成 —— 那是端点的产品行为，不是判据场景。两边各有一个入口，
//! 底下只有一份真动作。
//!
//! | step | 真动作 |
//! |---|---|
//! | manifest | [`LoadedManifest::load`]（含 legacy-js 判定） |
//! | spawn / handshake | [`Runtime::start_one_staged`]（内部就是 resolve → spawn → handshake） |
//! | invoke | [`Runtime::probe_section`]（向清单声明的第一个 section 发一次真帧） |
//! | teardown | [`Runtime::kill_process`] + 读 `/proc/<pid>` 确认进程真退了 |
//!
//! 只读：探针 runtime 的 `db = None`，不落审计、不写任何库；
//! 探完 teardown 必须把进程收干净（teardown 失败本身算一步红）。
//! 30s 是一份**全局共享预算**：握手、invoke 都从同一个 deadline 里取剩余时间，
//! 不是每步各给 30s（最坏 60s+ 的那条路已经堵死）。

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::RuntimeConfig;
use crate::error::ExtError;
use crate::manifest::LoadedManifest;
use crate::runtime::LoadStage;
use crate::Runtime;

/// 五步封闭顺序（wire.md 契约）。
pub const STEP_NAMES: [&str; 5] = ["manifest", "spawn", "handshake", "invoke", "teardown"];

/// 一次探针的硬上限（毫秒）。握手与调用共用这一份预算，超了按失败回。
pub const PROBE_TIMEOUT_MS: u64 = 30_000;

/// 一步的结果。`detail` 是错误原文，端点原样透出、不美化。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeStep {
    pub step: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// 一次探针结果。失败即停，后面的步骤不出现。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeOutcome {
    pub steps: Vec<ProbeStep>,
    pub ok: bool,
    /// 毫秒。由真动作耗时给出，端点按 wire 的 `elapsedMs` 序列化。
    #[serde(rename = "elapsedMs")]
    pub elapsed_ms: u128,
    /// 端点要的 HTTP 分类。只有 legacy-js 需要拒绝（422）而不是「探针失败」；
    /// 名字不在注册表由 handler 先问宿主（404）。这里不参与序列化。
    #[serde(skip)]
    pub refusal: Option<ProbeRefusal>,
}

/// 探针本身的拒绝分类：manifest 那一步读出来是 TS 时代 JS 插件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeRefusal {
    Legacy,
}

/// manifest 步的唯一判定结果：要么交出一份已装载清单（后面复用，不二次读盘），
/// 要么带着「是不是 legacy」与原文停下。
enum ManifestStep {
    Loaded(LoadedManifest),
    Failed { legacy: bool, detail: String },
}

fn load_manifest(dir: &Path) -> ManifestStep {
    match LoadedManifest::load(dir) {
        Ok(loaded) => ManifestStep::Loaded(loaded),
        Err(error) => ManifestStep::Failed {
            legacy: matches!(&error, ExtError::LegacyJsExtension),
            detail: error.to_string(),
        },
    }
}

/// 同名探针进行中的闸：并发同名第二次直接 409，不排队、不伪装成功。
static INFLIGHT: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn inflight() -> &'static Mutex<Vec<String>> {
    INFLIGHT.get_or_init(|| Mutex::new(Vec::new()))
}

/// 拿一个名字的探针槽。拿不到说明同名在跑（409）。
pub struct ProbeGuard {
    name: String,
}

impl ProbeGuard {
    pub fn acquire(name: &str) -> Option<Self> {
        let mut names = inflight().lock().ok()?;
        if names.iter().any(|item| item == name) {
            return None;
        }
        names.push(name.to_string());
        Some(Self { name: name.to_string() })
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if let Ok(mut names) = inflight().lock() {
            names.retain(|item| item != &self.name);
        }
    }
}

fn green(step: &'static str) -> ProbeStep {
    ProbeStep {
        step,
        ok: true,
        detail: String::new(),
    }
}

fn fail(step: &'static str, detail: impl Into<String>) -> ProbeStep {
    ProbeStep {
        step,
        ok: false,
        detail: detail.into(),
    }
}

/// 全局 deadline 的剩余毫秒（至少 1ms：0 会让 recv_timeout 立刻超时，
/// 报出来的还是「超时」而不是「预算用完」）。
fn remaining_ms(deadline: Instant) -> u64 {
    let left = deadline.saturating_duration_since(Instant::now());
    (left.as_millis() as u64).max(1)
}

/// 进程还活着吗（`/proc/<pid>/stat` 的 state；Z 算已退）。读不到就当已退。
fn process_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next());
    state.is_some_and(|ch| ch != 'Z')
}

/// 跑一次五步探针。
///
/// `config` 是探针**专用**的运行时配置（`db: None`，不写库）；
/// handles / 产物根目录都由调用方按盘上现状装配好。
pub fn probe(config: &RuntimeConfig, dir: &Path) -> ProbeOutcome {
    let started = Instant::now();
    let mut steps = Vec::new();

    // ① manifest：唯一一次 `LoadedManifest::load`，成功就把结果留给后面复用。
    let loaded = match load_manifest(dir) {
        ManifestStep::Loaded(loaded) => {
            steps.push(green(STEP_NAMES[0]));
            loaded
        }
        ManifestStep::Failed { legacy, detail } => {
            steps.push(fail(STEP_NAMES[0], detail));
            let mut outcome = finish(steps, started);
            if legacy {
                outcome.refusal = Some(ProbeRefusal::Legacy);
            }
            return outcome;
        }
    };
    let name = loaded.manifest.name.clone();

    // 探针专用 runtime：db=None（只读，不写任何库）。预算是一份全局 deadline，
    // 握手 / invoke 都从这里取剩余时间。
    let deadline = started + Duration::from_millis(PROBE_TIMEOUT_MS);
    let mut probe_config = config.clone();
    probe_config.db = None;
    probe_config.limits.handshake_timeout_ms = remaining_ms(deadline);
    probe_config.limits.section_budget_ms = remaining_ms(deadline);
    probe_config.limits.tool_timeout_ms = Some(remaining_ms(deadline));
    let runtime = Runtime::new(probe_config);

    // ② spawn + ③ handshake：复用 `start_one_staged` 那一份真判定，
    // 阶段由它给出，不从错误文案反推。
    match runtime.start_one_staged(loaded) {
        Ok(()) => {
            steps.push(green(STEP_NAMES[1]));
            steps.push(green(STEP_NAMES[2]));
        }
        Err((stage, error)) => {
            let step = match stage {
                LoadStage::Spawn => STEP_NAMES[1],
                LoadStage::Handshake => STEP_NAMES[2],
            };
            steps.push(fail(step, error.to_string()));
            runtime.kill_process(&name);
            return finish(steps, started);
        }
    }

    // teardown 判据要拿探针自己的那个 pid（kill 之后再取必然是 None，那样判据是空转）。
    let pid = runtime.pid_of(&name);

    // ④ invoke：向清单声明的第一个 section 发一次真帧。工具名不在契约里
    // （清单只声明 sections / handles），所以清单没有 sections 时这一步给明确 detail，
    // 不硬编码一个 `echo` 去撞运气。
    let section = runtime
        .manifest_of(&name)
        .and_then(|manifest| manifest.sections.first().map(|section| section.key.clone()));
    let cwd = runtime.dir_of(&name).map(|dir| dir.display().to_string()).unwrap_or_default();
    let invoke = match section {
        Some(key) => runtime
            .probe_section(&name, &cwd, deadline)
            .map(|_| key)
            .map_err(|error| error.to_string()),
        None => Err(
            "清单没有声明 sections：工具名不在契约里，探针没有可发起的一次调用".to_string(),
        ),
    };
    match invoke {
        Ok(key) => steps.push(ProbeStep {
            step: STEP_NAMES[3],
            ok: true,
            detail: format!("section={key}"),
        }),
        Err(detail) => {
            steps.push(fail(STEP_NAMES[3], detail));
            runtime.kill_process(&name);
            return finish(steps, started);
        }
    }

    // ⑤ teardown：先记 pid，kill，再读 /proc 确认那个 pid 真没了 —— 不是「kill 后
    // pid_of 变 None」那种恒真判据（pid_of 在 kill 前后取，同步 kill 之后必 None）。
    runtime.kill_process(&name);
    let (clean, detail) = match pid {
        Some(pid) if process_alive(pid) => {
            (false, format!("teardown: 进程 {pid} 未退干净"))
        }
        Some(_) => (true, String::new()),
        None => (
            false,
            "teardown: 探针没有拿到可收的进程（装载成功后 pid 为空）".to_string(),
        ),
    };
    steps.push(ProbeStep {
        step: STEP_NAMES[4],
        ok: clean,
        detail,
    });
    finish(steps, started)
}

fn finish(steps: Vec<ProbeStep>, started: Instant) -> ProbeOutcome {
    // 五步全绿才算过：步数不足时 `ok:false`，但**不伪造**第六个名字不在封闭表里的 step。
    let ok = steps.len() == STEP_NAMES.len() && steps.iter().all(|step| step.ok);
    ProbeOutcome {
        steps,
        ok,
        elapsed_ms: started.elapsed().as_millis(),
        refusal: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_dir(root: &std::path::Path, name: &str) -> std::path::PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("nous.json"),
            r#"{"name":"legacy","file":"index.js","sections":["preamble"]}"#,
        )
        .unwrap();
        dir
    }

    /// manifest 那一步用的是 `LoadedManifest::load` 那一份判定：
    /// legacy-js 在那份判定里就是 `LegacyJsExtension`，端点只做 HTTP 分类。
    #[test]
    fn manifest_step_classifies_legacy_js_without_rewriting_the_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = legacy_dir(tmp.path(), "legacy");
        let config = RuntimeConfig::new(tmp.path(), tmp.path().join("artifacts"));
        let outcome = probe(&config, &dir);
        let first = &outcome.steps[0];
        assert_eq!(first.step, "manifest");
        assert!(!first.ok);
        assert!(first.detail.contains("legacy-js"), "{}", first.detail);
        assert_eq!(outcome.refusal, Some(ProbeRefusal::Legacy));
        assert!(!outcome.ok);
    }

    /// 坏清单（不是 legacy）停在 manifest 步红 —— 不再是 404。
    #[test]
    fn broken_manifest_stops_at_manifest_step_without_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nous.json"), "not json").unwrap();
        let config = RuntimeConfig::new(tmp.path(), tmp.path().join("artifacts"));
        let outcome = probe(&config, &dir);
        assert_eq!(outcome.steps.len(), 1, "{:?}", outcome.steps);
        assert_eq!(outcome.steps[0].step, "manifest");
        assert!(!outcome.steps[0].ok);
        assert_eq!(outcome.refusal, None);
    }

    #[test]
    fn step_catalog_is_the_five_closed_values_in_order() {
        assert_eq!(
            STEP_NAMES,
            ["manifest", "spawn", "handshake", "invoke", "teardown"]
        );
    }

    #[test]
    fn same_name_probe_is_rejected_while_one_is_running() {
        let guard = ProbeGuard::acquire("alpha").expect("first acquire");
        assert!(ProbeGuard::acquire("alpha").is_none());
        assert!(ProbeGuard::acquire("beta").is_some());
        drop(guard);
        assert!(ProbeGuard::acquire("alpha").is_some());
    }
}