//! #71：`SKILL.md` 的盘上真相。测试打在 `library_skill` 的公开 API 接缝上。
//!
//! 2026-12-08 合仓：**类别是目录**（`工具/搜索/with-description`），未分类 = kind 根直下；
//! frontmatter 里的 `category` 不再当真相。没有 `SKILL.md` 的目录 = 类别目录，不是坏技能
//! （有内容却缺主文件由内容仓的 lint 报，不由内核报 problem）。
//!
//! 每个断言的名字就是判据的领域陈述；前缀 `rejects_` 的是负向哨兵的靶子。

use std::path::PathBuf;

use library_skill::{scan, SkillEntry};

/// 临时技能根（= one kind root）：两个技能（一个在类别目录里）+ 一个类别目录。
struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Repo {
    fn three() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();

        // 分类技能：住在 `工具/搜索/` 里。frontmatter 故意留老形状的 `category`，
        // 目录才是唯一真相（不一致由内容仓 lint 报，内核不改口）。
        let ok = root.join("工具/搜索/with-description");
        std::fs::create_dir_all(&ok).unwrap();
        std::fs::write(
            ok.join("SKILL.md"),
            "---\nname: 带描述的技能\ndescription: 从 frontmatter 读出来的那句话\ncategory: [工具, 搜索]\n---\n\n# 正文\n",
        )
        .unwrap();

        // 未分类技能：kind 根直下。
        let no_desc = root.join("without-description");
        std::fs::create_dir_all(&no_desc).unwrap();
        std::fs::write(no_desc.join("SKILL.md"), "---\nname: 没描述的技能\n---\n\n# 正文\n").unwrap();

        // 有内容、没有 SKILL.md 的目录：新语义下是**类别目录**，不是一条问题技能。
        let missing = root.join("missing-file");
        std::fs::create_dir_all(&missing).unwrap();
        std::fs::write(missing.join("notes.md"), "有正文但缺主文件\n").unwrap();

        Self { _dir: dir, root }
    }

    fn entry<'a>(skills: &'a [SkillEntry], dir_name: &str) -> &'a SkillEntry {
        skills
            .iter()
            .find(|skill| skill.dir.file_name().and_then(|s| s.to_str()) == Some(dir_name))
            .unwrap_or_else(|| panic!("找不到技能 {dir_name}，实际：{skills:?}"))
    }
}

/// 判据 1：两个技能两条；类别 / `path` 从目录推导；缺主文件的目录不当技能。
#[test]
fn listing_reports_description_and_load_state_from_disk() {
    let repo = Repo::three();
    let scanned = scan(&repo.root);

    assert_eq!(scanned.skills.len(), 2, "盘上两个 SKILL.md 目录就该有两条");
    let ok = Repo::entry(&scanned.skills, "with-description");
    assert_eq!(ok.description.as_deref(), Some("从 frontmatter 读出来的那句话"));
    assert_eq!(ok.load.state, "ok");
    assert_eq!(
        ok.category,
        vec!["工具/搜索".to_string()],
        "类别是目录（单值），不是 frontmatter 里的 [工具, 搜索]"
    );
    assert_eq!(ok.path, "工具/搜索/with-description", "path 相对 kind 根，客户端靠它开文件");
    assert_eq!(ok.name, "带描述的技能", "name 仍是 frontmatter 的显示名");

    let no_desc = Repo::entry(&scanned.skills, "without-description");
    assert!(no_desc.description.is_none(), "frontmatter 没有 description 就该是 null");
    assert_eq!(no_desc.load.state, "ok", "缺 description 不是加载失败");
    assert!(no_desc.category.is_empty(), "kind 根直下 = 未分类（category: []）");
    assert_eq!(no_desc.path, "without-description", "未分类路径就是目录名");

    assert!(
        scanned.skills.iter().all(|skill| skill.path != "missing-file"),
        "没有 SKILL.md 的目录是类别，不是坏技能：{:?}",
        scanned.skills
    );
}

/// 判据 2：hidden 的技能仍出现在列表里（隐藏是渲染层的事，不是过滤）。
#[test]
fn hidden_skills_are_listed_with_the_flag() {
    let dir = tempfile::tempdir().unwrap();
    let skill = dir.path().join("hidden-one");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: 隐藏技能\ndescription: 别显示但别删\ndisable-model-invocation: true\n---\n",
    )
    .unwrap();

    let scanned = scan(dir.path());
    assert_eq!(scanned.skills.len(), 1, "hidden 不能把条目从列表里过滤掉");
    assert_eq!(scanned.skills[0].name, "隐藏技能");
    assert!(scanned.skills[0].hidden, "disable-model-invocation: true 应翻成 hidden");
    assert!(scanned.skills[0].category.is_empty(), "根下技能未分类");
    assert_eq!(scanned.skills[0].path, "hidden-one");
}

/// 判据 3：attachments 只数「装得进去的东西」—— 跳过 node_modules 与 test。
#[test]
fn attachments_count_only_loadable_files() {
    let dir = tempfile::tempdir().unwrap();
    let skill = dir.path().join("counted");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: 数附件\n---\n").unwrap();
    std::fs::write(skill.join("a.md"), "附件一").unwrap();
    std::fs::write(skill.join("b.py"), "print(1)").unwrap();

    let scanned = scan(dir.path());
    assert_eq!(scanned.skills[0].attachments, 2, "两个真附件");
    assert!(scanned.skills[0].category.is_empty(), "附件不改变类别（根下 = 未分类）");

    std::fs::create_dir_all(skill.join("node_modules")).unwrap();
    std::fs::write(skill.join("node_modules").join("x.js"), "").unwrap();
    let scanned = scan(dir.path());
    assert_eq!(scanned.skills[0].attachments, 2, "node_modules 里的文件不算附件");

    std::fs::create_dir_all(skill.join("test")).unwrap();
    std::fs::write(skill.join("test").join("t.rs"), "").unwrap();
    let scanned = scan(dir.path());
    assert_eq!(scanned.skills[0].attachments, 2, "test 目录里的文件不算附件");
}

/// 判据 4：categories 去重 —— 同一类别目录下两个技能，词表里只留一条。
#[test]
fn categories_deduplicate_across_skills() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["one", "two"] {
        let skill = dir.path().join("工具/搜索").join(name);
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: x\n---\n").unwrap();
    }
    let scanned = scan(dir.path());
    assert_eq!(scanned.skills.len(), 2, "两条技能都在类别目录里");
    for skill in &scanned.skills {
        assert_eq!(skill.category, vec!["工具/搜索".to_string()], "类别 = 目录");
    }
    // 类别就是目录：`工具/搜索` 与它的父级 `工具` 都在清单里（树要能逐层走），各自只一条。
    assert_eq!(
        scanned.categories,
        vec!["工具".to_string(), "工具/搜索".to_string()],
        "父在子前、同一类别挂两个技能只留一条"
    );
}

/// 判据 4 续：根目录那份 `categories.json` 是**化石**，读都不读 —— 类别只看目录。
///
/// 症状（2026-12-10 真机）：文件里留着迁移前的 `写作` / `写作/长文`，盘上早就没有那两个
/// 目录了。旧实现把文件当词表，于是界面上出现点开必空的幽灵类别；反过来，刚 `add` 出来的
/// 空目录因为不在文件里，看不见。一份清单两个来源就是这个下场。
#[test]
fn legacy_categories_file_is_ignored_and_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let fossil = dir.path().join("categories.json");
    std::fs::write(&fossil, r#"{"v":1,"categories":["写作","写作/长文"]}"#).unwrap();
    let before = std::fs::read(&fossil).unwrap();
    let skill = dir.path().join("工具/搜索/one");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: x\n---\n").unwrap();
    // 空目录也是类别。
    std::fs::create_dir_all(dir.path().join("空类别")).unwrap();

    let scanned = scan(dir.path());
    assert_eq!(
        scanned.categories,
        vec!["工具".to_string(), "工具/搜索".to_string(), "空类别".to_string()],
        "只看盘：化石文件里的 `写作` 不许复活，空目录要在"
    );
    assert_eq!(std::fs::read(&fossil).unwrap(), before, "化石一个字都不动");
}

/// 判据 5：tracked 本票不判定 —— 所有条目都是 null，不是 false。
#[test]
fn tracked_is_null_because_this_ticket_never_asks_git() {
    let repo = Repo::three();
    let scanned = scan(&repo.root);
    assert_eq!(scanned.skills.len(), 2);
    for skill in &scanned.skills {
        assert!(
            skill.tracked.is_none(),
            "{} 的 tracked 必须是 null（本票不碰 git），实际 {:?}",
            skill.name,
            skill.tracked
        );
    }
}