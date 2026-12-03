//! C5 #148 判据：段文本**只**来自已提交事实，进程内没有历史。
//!
//! 场景就是票面那条：「段渲染中途 kill -9（丢内存重开）→ 段文本由已提交状态重放出与崩溃前
//! 一致」。做法是真进程 + 真库 + 两代 Runtime：
//!
//! 1. 第一代：`exts-evil` 在 `no-nameplates` 模式下真渲染一段，`pi.system` 走唯一入口提交；
//! 2. 中途 `kill -9` 掉那个进程，并把模式改成 `crash`（重开之后照样装得上，但取段必崩）；
//! 3. 丢掉第一代 Runtime，起**第二代**（同一份盘、同一份库、零内存）；
//! 4. 第二代取段失败 → 它只能从已提交的 `pi.system` 重放出 「保留的 shown」。
//!
//! 失败的样子是可判的：要是谁把 shown 又塞回进程内缓存，第二代只会拿到空串，于是期望段表
//! 变成空、`pi.system` 被写一条删除增量 —— 这里的文本与条数两条断言都会红。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use library_extend::{Runtime, RuntimeConfig};
use serde_json::json;

/// 沙盒里那段渲染出来的字节（`exts-evil` 的 `Echo` 段恒回 "evil"，清单里 `tag = evil`）。
const WRAPPED: &str = "<evil>\nevil\n</evil>";

fn workspace_root() -> PathBuf {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop();
    root.pop();
    root.pop();
    root
}

/// 编译恶意样例 `exts-evil`（它是本判据的“装得上、取段必崩”载体）。
fn sample_ext_bin() -> PathBuf {
    let built = Command::new("cargo")
        .args(["build", "--quiet", "-p", "exts-evil", "--bin", "exts-evil"])
        .current_dir(workspace_root())
        .output()
        .expect("cargo build exts-evil");
    assert!(
        built.status.success(),
        "样例扩展编译失败：{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let path = PathBuf::from(env!("CARGO_BIN_EXE_nous-app"))
        .parent()
        .unwrap()
        .join("exts-evil");
    assert!(path.exists(), "样例扩展二进制不存在：{}", path.display());
    path
}

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "nous-c5-sections-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        for dir in ["exts/evil", "artifacts"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        std::fs::write(
            base.join("exts/evil/nous.json"),
            json!({
                "name": "evil", "version": "0.1.0", "protocol": 4,
                "file": "exts-evil", "entry": "exts-evil",
                "sections": [{ "key": "evil", "tag": "evil" }],
                "handles": [],
                "summary": "C5 判据载体", "category": "sample"
            })
            .to_string(),
        )
        .unwrap();
        Self { base }
    }

    /// `no-nameplates` = 装得上、取段正常；`crash` = 装得上、取段崩（EX-28 的老开关）。
    fn set_mode(&self, mode: &str) {
        let dir = self.base.join("exts/evil");
        std::fs::write(dir.join("mode"), mode).unwrap();
        chmod(&dir);
    }

    fn install(&self, binary: &Path) {
        let target = self.base.join("artifacts/exts-evil");
        std::fs::copy(binary, &target).unwrap();
        chmod(&target);
        let meta = Command::new("sha256sum").arg(&target).output().unwrap();
        let hash = String::from_utf8(meta.stdout)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();
        std::fs::write(
            self.base.join("artifacts/exts-evil.json"),
            json!({
                "hash": hash, "builtFrom": "c5", "buildMachine": "container",
                "protocol": 4, "triple": "x86_64-unknown-linux-gnu"
            })
            .to_string(),
        )
        .unwrap();
    }

    /// 新一代 Runtime：同一份盘、同一份库，**零内存**。
    fn runtime(&self) -> Arc<Runtime> {
        let root = self.base.join("exts");
        let artifacts = self.base.join("artifacts");
        let mut config = RuntimeConfig::new(&root, &artifacts);
        config.db = Some(self.base.join("nous.db"));
        config.isolation.enabled = false;
        let runtime = Runtime::new(config);
        runtime.start_all();
        runtime
    }
}

fn chmod(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
}

/// C5 判据 1：kill -9 掉渲染进程 → 丢内存重开 → 段文本由已提交状态重放，与崩溃前一致。
#[test]
fn c5_section_text_survives_restart_from_committed_state() {
    let binary = sample_ext_bin();
    let sandbox = Sandbox::new("restart");
    sandbox.install(&binary);
    sandbox.set_mode("no-nameplates");

    // 第一代：真渲染 + 走唯一入口提交。
    let first = sandbox.runtime();
    assert_eq!(
        first.state_of("evil").map(|state| state.as_str()),
        Some("normal"),
        "第一代要先真装上，判据才算数"
    );
    let first_turn = first.render_turn(7, 1, "/tmp/work");
    assert_eq!(
        first_turn.per_ext,
        vec![("evil".to_string(), WRAPPED.to_string())],
        "第一代要真渲染出这一段：{:?}",
        first_turn.per_ext
    );
    let (_, committed) = first.ensure_system(7, 1, &first_turn.sections).expect("audit");
    assert!(committed, "第一代必须真的写一条 pi.system");
    assert_eq!(
        first.committed_sections(7),
        first_turn.sections,
        "已提交段表就是刚渲染出来的那份"
    );

    // kill -9 掉渲染进程，并把重开后的模式改成「取段必崩」。
    let pid = first.pid_of("evil").expect("进程在");
    let killed = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill -9");
    assert!(killed.success(), "kill -9 {pid} 失败");
    sandbox.set_mode("crash");
    drop(first);

    // 第二代：零内存。取段会崩，唯一能拿到文本的地方是已提交的 pi.system。
    let second = sandbox.runtime();
    let second_turn = second.render_turn(7, 2, "/tmp/work");
    assert_eq!(
        second_turn.sections, first_turn.sections,
        "重开之后段文本必须由已提交状态重放出来，与崩溃前逐字一致：{:?}",
        second_turn.sections
    );
    assert_eq!(second_turn.text, WRAPPED, "只有一段：文本就是它的字节");
    assert_eq!(
        second_turn.calls.get("evil").copied(),
        Some(1),
        "第二代真的问过扩展（不是跳过了事）"
    );
    // 哨兵：取段真的失败了（不然这条判据可能在「扩展照样能渲染」的空跑绿）。
    assert!(
        !second.diagnostics_for("evil").is_empty(),
        "第二代应该是取段失败后的回退，不是又渲染成功了一遍"
    );

    // 同一份文本再提交 = 零增量（不新增 pi.system）。
    let (_, committed_again) = second.ensure_system(7, 2, &second_turn.sections).expect("audit");
    assert!(!committed_again, "重放出来的段与已提交的一致，必须是零增量");
    assert_eq!(second.count_kind(7, "pi.system"), 1, "从头到尾只该有一条 pi.system");

    let _ = std::fs::remove_dir_all(&sandbox.base);
}
