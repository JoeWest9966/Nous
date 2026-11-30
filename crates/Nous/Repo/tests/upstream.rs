//! #77 接缝 A · 判据 1-5：`Upstream` 公共 API，两个本地临时 git 仓模拟上游与我们。

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use nous_repo::{DeadReason, Source, SourceVersion, Upstream, DEAD_STRIKES};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    upstream: PathBuf,
    root: PathBuf,
    data: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let upstream = tmp.path().join("upstream-origin");
        let root = tmp.path().join("skills");
        let data = tmp.path().join("data");
        fs::create_dir_all(&upstream).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        git(&upstream, &["init", "-q"]);
        git(&upstream, &["config", "user.email", "t@e"]);
        git(&upstream, &["config", "user.name", "T"]);
        git(&upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        Self { _tmp: tmp, upstream, root, data }
    }

    fn commit(&self, rel: &str, content: &str) -> String {
        let path = self.upstream.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        git(&self.upstream, &["add", rel]);
        git(&self.upstream, &["commit", "-qm", "add {rel}"]);
        git(&self.upstream, &["rev-parse", "HEAD"])
    }

    fn seed_skill(&self, dir: &str) -> String {
        self.commit(
            &format!("{dir}/SKILL.md"),
            &format!("---\nname: {dir}\ndescription: 上游技能\n---\n正文 v1\n"),
        )
    }

    fn subscribe(&self) -> Upstream {
        let up = Upstream::open(&self.root, &self.data).unwrap();
        up.write_sources(&[Source {
            name: "skills".into(),
            url: self.upstream.to_string_lossy().into_owned(),
            branch: Some("main".into()),
            prefix: None,
            tag: None,
            pin: None,
            version: None,
            avatar: None,
            credential: None,
            license: None,
            license_file: None,
        }])
        .unwrap();
        up
    }

    /// 另开一个照常的本地上游仓：用来验「坏的那条不影响别的源」。
    fn extra_origin(&self, name: &str) -> String {
        let dir = self._tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["config", "user.email", "t@e"]);
        git(&dir, &["config", "user.name", "T"]);
        git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        fs::write(dir.join("SKILL.md"), "---\nname: other\ndescription: o\n---\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "other"]);
        dir.to_string_lossy().into_owned()
    }

    /// 把一条订阅搬到新地址：`sources.json` 与镜像的 `origin` 一起改
    /// （`refresh` 走镜像 origin，`check` 走 sources.json 里的 url）。
    fn rehome(&self, up: &Upstream, name: &str, url: &str) {
        let mut sources = up.sources().unwrap();
        sources.iter_mut().find(|s| s.name == name).unwrap().url = url.to_string();
        up.write_sources(&sources).unwrap();
        let mirror = self.data.join("upstream").join(name);
        if mirror.join(".git").is_dir() {
            git(&mirror, &["remote", "set-url", "origin", url]);
        }
    }
}

/// 一个只回固定状态码的假上游：git 会把它读成「远端 404 / 401 / 410」。
struct MockHttp {
    url: String,
}

impl MockHttp {
    fn status(code: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let response = format!(
                    "HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self { url: format!("http://{addr}/upstream.git") }
    }
}

/// 一个「没人听」的端口：连接立刻被拒 —— 网络抖那种失败。
fn refused_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}/upstream.git")
}

#[test]
fn check_reports_newer_sync_pins_and_only_pin_writes_version() {
    let f = Fixture::new();
    let first = f.seed_skill("demo");
    let up = f.subscribe();

    let head = up.refresh("skills").unwrap();
    assert_eq!(head, first, "首拉 HEAD 是上游当前 commit");
    // 首拉顺手记基线：唯一一次非 pin 写 version。
    assert_eq!(up.sources().unwrap()[0].version.as_ref().unwrap().commit, first);

    // 上游加一个文件 → check 报 newer:true（远端 HEAD 与认的不一样）。
    let second = f.commit("demo/extra.md", "新增附件\n");
    let check = up.check(Some("skills")).unwrap();
    assert_eq!(check.checks[0].head, second);
    let status = up.status().unwrap();
    assert_eq!(status[0].mirror_head.as_deref(), Some(first.as_str()), "check 不改镜像");
    assert_eq!(status[0].pinned_commit(), first, "pinned 是认的版本");
    assert!(status[0].newer, "远端 HEAD != pinned → newer");
    assert!(!status[0].drift, "镜像还没动，不该 drift");

    // sync = refresh + pin：pinned 变成上游 HEAD，newer 归零。
    let synced = up.sync("skills").unwrap();
    assert_eq!(synced, second);
    let status = up.status().unwrap();
    assert_eq!(status[0].pinned_commit(), second, "sync 必须更新 pinned");
    assert!(!status[0].newer, "sync 后 newer 归零");
    assert!(!status[0].drift);
    assert_eq!(up.sources().unwrap()[0].version.as_ref().unwrap().commit, second);

    // 别的端点都不许改 version：refresh / check / tree / file / status 后仍是 second。
    up.refresh("skills").unwrap();
    up.check(None).unwrap();
    let _ = up.tree_items("skills", "demo").unwrap();
    let _ = up.file("skills", "demo/SKILL.md").unwrap();
    let _ = up.status().unwrap();
    assert_eq!(up.sources().unwrap()[0].version.as_ref().unwrap().commit, second, "只有 pin/sync 能改 version");

    // #104 起 pin 会 checkout 到目标：认的版本与看到的版本不再分叉。
    let pinned = up.pin("skills", Some(&first)).unwrap();
    assert_eq!(pinned, first);
    assert_eq!(up.sources().unwrap()[0].version.as_ref().unwrap().commit, first);
    let status = up.status().unwrap();
    assert!(!status[0].drift, "pin 之后镜像 checkout 到目标 commit：{status:?}");
}

#[test]
fn manual_mirror_edit_drifts_and_refresh_clears_it() {
    let f = Fixture::new();
    let first = f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();

    // 手改镜像里的工作区文件 → drift:true（工作区与认的版本已经不是一回事）。
    let mirror = f.data.join("upstream/skills");
    fs::write(mirror.join("demo/SKILL.md"), "---\nname: demo\ndescription: 本地改过\n---\n").unwrap();
    let status = up.status().unwrap();
    assert_eq!(status[0].mirror_head.as_deref(), Some(first.as_str()));
    assert!(status[0].drift, "镜像里手改文件 → drift:true");

    // 在镜像工作树里提交 → 镜像 HEAD 前进但 version 不动 → drift:true。
    git(&mirror, &["add", "demo/SKILL.md"]);
    git(&mirror, &["config", "user.email", "t@e"]);
    git(&mirror, &["config", "user.name", "T"]);
    git(&mirror, &["commit", "-qm", "manual"]);
    let manual = git(&mirror, &["rev-parse", "HEAD"]);
    assert_ne!(manual, first, "手动提交应让镜像 HEAD 前进");
    assert!(up.status().unwrap()[0].drift, "镜像 HEAD 手动前进 → drift");

    // refresh 拉回远端：HEAD 回到 first，drift 清零。
    up.refresh("skills").unwrap();
    let status = up.status().unwrap();
    assert_eq!(status[0].mirror_head.as_deref(), Some(first.as_str()), "refresh 后镜像 HEAD 回到远端 {first}（manual={manual}）");
    assert!(!status[0].drift, "refresh 后 drift 清零");
}

#[test]
fn check_uses_ls_remote_only_and_never_touches_mirror_files() {
    let f = Fixture::new();
    let first = f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    f.commit("demo/extra.md", "上游加了文件\n");

    let mirror = f.data.join("upstream/skills");
    let before: Vec<_> = walk(&mirror)
        .filter(|(p, _)| p.file_name().and_then(|n| n.to_str()) != Some("nous-check.json"))
        .map(|(p, m)| (p, m.modified().unwrap()))
        .collect();
    let before_objects = count_objects(&mirror);

    up.check(Some("skills")).unwrap();

    // 2026-12-03 起 check **会**往 .git 里抓远端那个 commit 的树：逐条口径（states）
    // 要比「本地 vs 远端最新」，那一版的树不在盘上就比不了。判据收窄成三条实质：
    // 工作树一个字节不动、HEAD 不动、认的版本不动（认版本是 pin / sync 的事）。
    let after: Vec<_> = walk(&mirror)
        .filter(|(p, _)| p.file_name().and_then(|n| n.to_str()) != Some("nous-check.json"))
        .filter(|(p, _)| !p.to_string_lossy().contains("/.git/"))
        .map(|(p, m)| (p, m.modified().unwrap()))
        .collect();
    let worktree: Vec<_> = before
        .into_iter()
        .filter(|(p, _)| !p.to_string_lossy().contains("/.git/"))
        .collect();
    assert_eq!(worktree, after, "check 不改镜像工作树里任何文件");
    assert_eq!(git(&mirror, &["rev-parse", "HEAD"]), first, "check 不动镜像 HEAD");
    let _ = before_objects;
}

#[test]
fn adopt_writes_foot_and_compares_blob_sha_states() {
    let f = Fixture::new();
    f.seed_skill("demo");
    f.commit("demo/attach.md", "附件原文\n");
    let up = f.subscribe();
    up.refresh("skills").unwrap();

    let result = up.adopt("skills", "demo", None, true).unwrap();
    assert_eq!(result.name, "demo");
    let foot = result.foot.expect("adopt 必须写 foot 标记");
    assert!(foot.starts_with("skills/demo@"), "foot 形状 source/path@commit：{foot}");
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(f.root.join("demo/nous.json")).unwrap()).unwrap();
    assert_eq!(manifest["upstream"], serde_json::Value::String(foot.clone()), "foot 要落进 nous.json");
    assert_eq!(fs::read_to_string(f.root.join("demo/attach.md")).unwrap(), "附件原文\n", "整目录 + 附件都要抄过来");

    let states = up.compare("skills", "demo").unwrap();
    assert!(states.iter().any(|s| s.path == "SKILL.md" && s.state == "same"), "刚 adopt 的文件应 same：{states:?}");

    // diff：本地改一个字节 → blob sha 不同。
    fs::write(f.root.join("demo/attach.md"), "本地改过\n").unwrap();
    let states = up.compare("skills", "demo").unwrap();
    assert!(states.iter().any(|s| s.path == "attach.md" && s.state == "diff"), "改过的文件应 diff：{states:?}");

    // missing：本地删掉一个文件。
    fs::remove_file(f.root.join("demo/attach.md")).unwrap();
    let states = up.compare("skills", "demo").unwrap();
    assert!(states.iter().any(|s| s.path == "attach.md" && s.state == "missing"), "删掉的文件应 missing：{states:?}");
}

#[test]
fn copy_does_not_write_foot_and_rejects_duplicate_target() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();

    let result = up.adopt("skills", "demo", Some("copied"), false).unwrap();
    assert_eq!(result.foot, None, "copy 不写 foot 标记");
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(f.root.join("copied/nous.json")).unwrap()).unwrap();
    assert!(manifest.get("upstream").is_none(), "copy 的 nous.json 不该有 upstream");
    assert_eq!(manifest["copiedFrom"], "skills/demo");

    let err = up.adopt("skills", "demo", Some("copied"), true).unwrap_err();
    assert!(format!("{err:?}").contains("Conflict"), "目标已存在必须 409：{err:?}");
}

fn walk(dir: &Path) -> impl Iterator<Item = (PathBuf, fs::Metadata)> {
    fn collect(dir: &Path, out: &mut Vec<(PathBuf, fs::Metadata)>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        out.push((path, meta));
                    } else if meta.is_dir() {
                        collect(&path, out);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    collect(dir, &mut out);
    out.into_iter()
}

fn count_objects(mirror: &Path) -> usize {
    let objects = mirror.join(".git/objects");
    walk(&objects).count()
}

trait PinnedCommit {
    fn pinned_commit(&self) -> &str;
}

impl PinnedCommit for nous_repo::UpstreamStatus {
    fn pinned_commit(&self) -> &str {
        self.source.version.as_ref().map(|v| v.commit.as_str()).unwrap_or_default()
    }
}

// 显式构造 SourceVersion 的构造器也要在公共 API 上（pin/sync 用它写盘）。
#[test]
fn source_version_shape_is_public() {
    let v = SourceVersion { commit: "a".repeat(40), at: "2026-11-20T00:00:00Z".into() };
    assert_eq!(v.commit.len(), 40);
}

// ---------------------------------------------------------------- #102 死链稳定可判

fn row(up: &Upstream, name: &str) -> nous_repo::UpstreamStatus {
    let mut rows = up.status().unwrap();
    let index = rows.iter().position(|r| r.source.name == name).unwrap();
    rows.remove(index)
}

#[test]
fn dead_marked_after_gone_and_other_sources_still_fine() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let other_url = f.extra_origin("other-origin");
    let up = f.subscribe();
    let mut sources = up.sources().unwrap();
    sources.push(Source {
        name: "other".into(),
        url: other_url,
        branch: Some("main".into()),
        prefix: None,
        tag: None,
        pin: None,
        version: None,
        avatar: None,
        credential: None,
        license: None,
        license_file: None,
    });
    up.write_sources(&sources).unwrap();
    up.refresh("skills").unwrap();
    up.refresh("other").unwrap();

    // 仓库没了：远端回 404。镜像还在盘上。
    f.rehome(&up, "skills", &MockHttp::status(404).url);
    let err = up.refresh("skills").unwrap_err();
    assert!(format!("{err:?}").contains("RepoGone"), "404 要报 repo-gone：{err:?}");

    let skills = row(&up, "skills");
    assert!(skills.dead, "404 一次就判死：{skills:?}");
    assert_eq!(skills.dead_reason, Some(DeadReason::RepoGone));
    assert_eq!(skills.mirror, "ready", "只报不降级：镜像还在");
    let other = row(&up, "other");
    assert!(!other.dead, "别的源照常：{other:?}");
    assert_eq!(other.dead_reason, None);
}

#[test]
fn unreachable_needs_three_strikes_and_success_clears_them() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    f.rehome(&up, "skills", &refused_url());

    // 连着抖 `DEAD_STRIKES - 1` 次都不算死。
    for round in 1..DEAD_STRIKES {
        let err = up.refresh("skills").unwrap_err();
        assert!(format!("{err:?}").contains("Unreachable"), "第 {round} 次是网络抖：{err:?}");
        let now = row(&up, "skills");
        assert!(!now.dead, "第 {round} 次抖动不判死：{now:?}");
        assert_eq!(now.dead_reason, None);
    }
    let _ = up.refresh("skills").unwrap_err();
    let dead = row(&up, "skills");
    assert!(dead.dead, "连续 {DEAD_STRIKES} 次才判死：{dead:?}");
    assert_eq!(dead.dead_reason, Some(DeadReason::Unreachable));

    // 一次成功就把连败计数清零：抖过来的上游不该红一星期。
    let good = f.upstream.to_string_lossy().into_owned();
    f.rehome(&up, "skills", &good);
    up.refresh("skills").unwrap();
    let alive = row(&up, "skills");
    assert!(!alive.dead, "成功一次清零：{alive:?}");
    assert_eq!(alive.dead_reason, None);
}

#[test]
fn auth_failed_is_dead_after_a_single_strike() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    f.rehome(&up, "skills", &MockHttp::status(401).url);

    let err = up.refresh("skills").unwrap_err();
    assert!(format!("{err:?}").contains("AuthFailed"), "401 要报 auth-failed：{err:?}");
    let now = row(&up, "skills");
    assert!(now.dead, "凭证问题一次就判死：{now:?}");
    assert_eq!(now.dead_reason, Some(DeadReason::AuthFailed));
}

#[test]
fn states_report_unknown_remote_for_dead_source() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    up.adopt("skills", "demo", None, true).unwrap();
    up.check(Some("skills")).unwrap();
    let states = up.states().unwrap();
    assert_eq!(states[0].remote, "same", "远端没动 → same：{states:?}");

    f.rehome(&up, "skills", &MockHttp::status(404).url);
    up.refresh("skills").unwrap_err();
    let states = up.states().unwrap();
    assert_eq!(states[0].remote, "unknown", "上游死了就不许说 same：{states:?}");
}

#[test]
fn mirror_ready_dead_source_still_browsable() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    f.rehome(&up, "skills", &MockHttp::status(404).url);
    up.refresh("skills").unwrap_err();
    let now = row(&up, "skills");
    assert!(now.dead && now.mirror == "ready", "死的是远端更新：{now:?}");

    // 本地 39 条候选还能看、还能导入。
    let items = up.tree_items("skills", "demo").unwrap();
    assert!(items.iter().any(|i| i.path == "demo/SKILL.md"), "tree 照常：{items:?}");
    assert!(up.file("skills", "demo/SKILL.md").unwrap().text.contains("正文 v1"));
    let adopted = up.adopt("skills", "demo", Some("copied"), true).unwrap();
    assert_eq!(adopted.name, "copied");
    assert!(adopted.foot.is_some(), "adopt 照常写 foot");
}

#[test]
fn empty_remote_counts_as_gone_after_a_check() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    // 仓被清空：远端答了话，但一个 ref 都没有。
    let empty = f._tmp.path().join("emptied.git");
    git(f._tmp.path(), &["init", "-q", "--bare", empty.to_str().unwrap()]);
    f.rehome(&up, "skills", &empty.to_string_lossy());

    let err = up.check(Some("skills")).unwrap_err();
    assert!(format!("{err:?}").contains("RepoGone"), "空仓要并进 repo-gone：{err:?}");
    let now = row(&up, "skills");
    assert!(now.dead, "空仓也是死链证据：{now:?}");
    assert_eq!(now.dead_reason, Some(DeadReason::RepoGone));
}

#[test]
fn local_error_is_not_dead_evidence() {
    // 盘上错误不是死链证据：镜像目录坏了是本地事故，不该进健康记录。
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    let mirror = f.data.join("upstream/skills");
    fs::remove_dir_all(mirror.join(".git")).unwrap();
    fs::create_dir_all(mirror.join(".git")).unwrap();
    let err = up.refresh("skills").unwrap_err();
    assert!(!format!("{err:?}").contains("Upstream"), "本地错误不该被分类：{err:?}");
    let rows = up.status_with_errors().0;
    let now = rows.iter().find(|r| r.source.name == "skills").unwrap();
    assert!(!now.dead && now.dead_reason.is_none(), "本地错误不许标死：{now:?}");
}

// ---------------------------------------------------------------- #106 导入历史 + 邻居

fn adopt_demo(f: &Fixture, up: &Upstream) -> String {
    let adopted = up.adopt("skills", "demo", None, true).unwrap();
    adopted.foot.expect("adopt 必须回 foot 标记")
}

#[test]
fn adopt_records_history() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    let foot = adopt_demo(&f, &up);

    let history = up.history("skills", "demo").unwrap();
    assert_eq!(history.len(), 1, "adopt 一次记一条：{history:?}");
    assert_eq!(history[0].source, "skills");
    assert_eq!(history[0].skill, "demo");
    assert!(foot.ends_with(&history[0].sha), "sha 就是脚标里那一版：{foot} / {history:?}");
    assert!(history[0].adopted_at.contains('T'), "ISO-8601 时刻：{}", history[0].adopted_at);
    assert!(history[0].removed_at.is_none(), "还在仓里就没有 removed_at");
}

#[test]
fn remove_updates_removed_at() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    let foot = adopt_demo(&f, &up);

    assert!(up.record_removal(&foot).unwrap(), "删掉导入过的技能要能补上记录");
    let history = up.history("skills", "demo").unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].removed_at.is_some(), "删除腿补 removed_at：{history:?}");

    // 老仓没有历史时，删除腿零变化（不新建、不报错）。
    assert!(!up.record_removal("skills/unheard@0000000000000000000000000000000000000000").unwrap());
}

#[test]
fn readopt_shows_history() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    let first = adopt_demo(&f, &up);
    up.record_removal(&first).unwrap();
    fs::remove_dir_all(f.root.join("demo")).unwrap();

    let second = adopt_demo(&f, &up);
    let history = up.history("skills", "demo").unwrap();
    assert_eq!(history.len(), 2, "重导要在历史里看见两条：{history:?}");
    assert_eq!(history[0].sha, second.rsplit_once('@').unwrap().1, "最近在前");
    assert!(history[0].removed_at.is_none(), "这次还在仓里");
    assert!(history[1].removed_at.is_some(), "上一次已经删了");
}

#[test]
fn history_file_not_in_user_repo() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    adopt_demo(&f, &up);

    assert!(f.data.join("adopt_history.json").is_file(), "账本在 data 根");
    assert!(!f.root.join("adopt_history.json").exists(), "用户技能仓里不许出现账本");
    let names: Vec<String> = fs::read_dir(&f.root)
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    assert!(names.iter().all(|n| n != "adopt_history.json"), "元素仓无痕：{names:?}");
}

#[test]
fn no_history_file_is_empty_not_an_error() {
    let f = Fixture::new();
    f.seed_skill("demo");
    let up = f.subscribe();
    // 还没 adopt、也没有 history 文件：空数组，且读一次不落盘。
    assert!(up.history("skills", "demo").unwrap().is_empty());
    assert!(!f.data.join("adopt_history.json").exists(), "只读不建文件");
    // 老 sources / 没这个源也照样空，而不是 400。
    assert!(up.history("skills", "never-adopted").unwrap().is_empty());
}

#[test]
fn adopt_detects_missing_neighbor() {
    let f = Fixture::new();
    f.commit(
        "demo/SKILL.md",
        "---\nname: demo\ndescription: d\n---\n先看 grill 的流程，再回来。\n",
    );
    f.seed_skill("grill");
    let up = f.subscribe();
    up.refresh("skills").unwrap();

    let adopted = up.adopt("skills", "demo", None, true).unwrap();
    let grill = adopted
        .neighbors
        .iter()
        .find(|n| n.skill == "grill")
        .unwrap_or_else(|| panic!("demo 引用了 grill：{:?}", adopted.neighbors));
    assert!(!grill.present, "用户仓里没有 grill → present:false");
    assert!(
        !adopted.neighbors.iter().any(|n| n.skill == "demo"),
        "不把自己算成邻居：{:?}",
        adopted.neighbors
    );
}

#[test]
fn all_present_no_hint() {
    let f = Fixture::new();
    f.commit(
        "demo/SKILL.md",
        "---\nname: demo\ndescription: d\n---\n先看 grill 的流程，再回来。\n",
    );
    f.seed_skill("grill");
    fs::create_dir_all(f.root.join("grill")).unwrap();
    let up = f.subscribe();
    up.refresh("skills").unwrap();

    let adopted = up.adopt("skills", "demo", None, true).unwrap();
    let grill = adopted.neighbors.iter().find(|n| n.skill == "grill").unwrap();
    assert!(grill.present, "仓里已有 grill → present:true（确认层无感）");
}

#[test]
fn neighbor_match_word_boundary() {
    let f = Fixture::new();
    f.commit(
        "demo/SKILL.md",
        "---\nname: demo\ndescription: d\n---\ngrilling 和 grill-based 都不是整词。\n",
    );
    f.seed_skill("grill");
    let up = f.subscribe();
    up.refresh("skills").unwrap();

    let adopted = up.adopt("skills", "demo", None, true).unwrap();
    assert!(
        !adopted.neighbors.iter().any(|n| n.skill == "grill"),
        "grill 不命中 grilling / grill-based：{:?}",
        adopted.neighbors
    );

    // 整词 / 被中文或标点包着才算。
    let f = Fixture::new();
    f.commit(
        "demo/SKILL.md",
        "---\nname: demo\ndescription: d\n---\n用 `grill` 时先问。\n",
    );
    f.seed_skill("grill");
    let up = f.subscribe();
    up.refresh("skills").unwrap();
    let adopted = up.adopt("skills", "demo", None, true).unwrap();
    assert!(
        adopted.neighbors.iter().any(|n| n.skill == "grill"),
        "整词要命中：{:?}",
        adopted.neighbors
    );
}
