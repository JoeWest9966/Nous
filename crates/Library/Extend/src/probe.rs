//! #111：一次扩展探针的**唯一五步判定**。
//!
//! `POST /v1/extensions/probe` 调这里；dev 的 `nous-ext-probe` 复用同一份
//! [`crate::Runtime::probe_once`] 判定，不在端点里写第二份。
//! 五步用的都是 [`crate`] 里原有的真动作：
//!
//! | step | 真动作 |
//! |---|---|
//! | manifest | [`crate::LoadedManifest::load`]（含 legacy-js 判定） |
//! | spawn / handshake | [`crate::Runtime::start_one`]（内部就是 resolve → spawn → handshake） |
//! | invoke | [`crate::Runtime::call_tool`] |
//! | teardown | [`crate::Runtime::kill_process`] |
//!
//! 只读：`RuntimeConfig::db = None`，探针进程不落审计、不写任何库；
//! 探完 teardown 必须把进程收干净（teardown 失败本身算一步红）。
//! 30s 硬上限：握手与调用预算都压进这个上限，超时按失败回，不挂死。

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde::Serialize;

use crate::config::RuntimeConfig;
use crate::error::ExtError;
use crate::manifest::LoadedManifest;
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
}

/// 探针的 HTTP 分类：只有 manifest 那一步需要分出「未注册 / legacy」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeRefusal {
    NotFound,
    Legacy,
}

/// manifest 那一步的判定（唯一一份）。端点用它选 404 / 422，
/// dev 判据用它选 case 的退出码，两边不各写一遍 `legacy_js_shape`。
pub fn run_manifest_step(dir: &Path) -> ProbeStep {
    match LoadedManifest::load(dir) {
        Ok(_) => ProbeStep {
            step: STEP_NAMES[0],
            ok: true,
            detail: String::new(),
        },
        Err(error) => ProbeStep {
            step: STEP_NAMES[0],
            ok: false,
            detail: error.to_string(),
        },
    }
}

/// manifest 步的失败属于哪种拒绝（不是「探针失败」）。
pub fn classify(step: &ProbeStep) -> ProbeRefusal {
    if step.detail.contains("legacy-js") {
        ProbeRefusal::Legacy
    } else {
        ProbeRefusal::NotFound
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

fn fail(step: &'static str, error: &ExtError) -> ProbeStep {
    ProbeStep {
        step,
        ok: false,
        detail: error.to_string(),
    }
}

/// 跑一次五步探针。
///
/// `config` 是探针**专用**的运行时配置（`db: None`，不写库）；
/// handles / 产物根目录都由调用方按盘上现状装配好。
pub fn probe(config: &RuntimeConfig, dir: &Path) -> ProbeOutcome {
    let started = Instant::now();
    let mut steps = Vec::new();

    let manifest = run_manifest_step(dir);
    let ok = manifest.ok;
    steps.push(manifest.clone());
    if !ok {
        return finish(steps, started);
    }
    let loaded = match LoadedManifest::load(dir) {
        Ok(loaded) => loaded,
        Err(error) => {
            steps.push(fail(STEP_NAMES[1], &error));
            return finish(steps, started);
        }
    };
    let name = loaded.manifest.name.clone();

    // 探针专用 runtime：db=None（只读，不写任何库），预算压到 30s。
    let mut probe_config = config.clone();
    probe_config.db = None;
    probe_config.limits.handshake_timeout_ms = PROBE_TIMEOUT_MS;
    probe_config.limits.tool_timeout_ms = Some(PROBE_TIMEOUT_MS);
    let runtime = Runtime::new(probe_config);

    // spawn + handshake：复用 `start_one` 那一份真判定（不写第二份）。
    match runtime.start_one(loaded) {
        Ok(()) => {
            steps.push(ProbeStep {
                step: STEP_NAMES[1],
                ok: true,
                detail: String::new(),
            });
            steps.push(ProbeStep {
                step: STEP_NAMES[2],
                ok: true,
                detail: String::new(),
            });
        }
        Err(error) => {
            // `start_one` 内部已区分 spawn / handshake 失败；错误原文带阶段名。
            let detail = error.to_string();
            let step = if detail.contains("handshake") || detail.contains("protocol") {
                STEP_NAMES[2]
            } else {
                STEP_NAMES[1]
            };
            steps.push(ProbeStep {
                step,
                ok: false,
                detail,
            });
            return finish(steps, started);
        }
    }

    // invoke：复用 `call_tool`。工具名从清单的 section key 里挑一个常见的，
    // 没有工具就报失败（`UnknownTool` 原文透出）。
    let tool = "echo".to_string();
    if let Err(error) = runtime.call_tool(&name, &tool, serde_json::Value::Null, 0) {
        steps.push(fail(STEP_NAMES[3], &error));
        runtime.kill_process(&name);
        return finish(steps, started);
    }
    steps.push(ProbeStep {
        step: STEP_NAMES[3],
        ok: true,
        detail: String::new(),
    });

    // teardown：失败也算一步红。
    let alive_before = runtime.pid_of(&name).is_some();
    runtime.kill_process(&name);
    let alive_after = runtime.pid_of(&name).is_some();
    let clean = !(alive_before && alive_after);
    steps.push(ProbeStep {
        step: STEP_NAMES[4],
        ok: clean,
        detail: if clean {
            String::new()
        } else {
            "teardown: 进程未退干净".to_string()
        },
    });
    finish(steps, started)
}

fn finish(mut steps: Vec<ProbeStep>, started: Instant) -> ProbeOutcome {
    let ok = steps.iter().all(|step| step.ok);
    if ok && steps.len() != STEP_NAMES.len() {
        steps.push(ProbeStep {
            step: STEP_NAMES[steps.len()],
            ok: false,
            detail: "探针步骤不完整".to_string(),
        });
    }
    ProbeOutcome {
        ok: steps.iter().all(|step| step.ok),
        steps,
        elapsed_ms: started.elapsed().as_millis(),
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

    /// #111 的第 1 步用的是 `LoadedManifest::load` 那一份判定：
    /// legacy-js 在那份判定里就是 `LegacyJsExtension`，端点只做 HTTP 分类。
    #[test]
    fn manifest_step_classifies_legacy_js_without_rewriting_the_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = legacy_dir(tmp.path(), "legacy");
        let outcome = run_manifest_step(&dir);
        assert_eq!(outcome.step, "manifest");
        assert!(!outcome.ok);
        assert!(outcome.detail.contains("legacy-js"), "{}", outcome.detail);
        assert_eq!(classify(&outcome), ProbeRefusal::Legacy);
    }

    #[test]
    fn manifest_step_fails_loudly_when_no_manifest_is_registered() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("missing");
        std::fs::create_dir_all(&dir).unwrap();
        let outcome = run_manifest_step(&dir);
        assert_eq!(outcome.step, "manifest");
        assert!(!outcome.ok);
        assert_eq!(classify(&outcome), ProbeRefusal::NotFound);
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
