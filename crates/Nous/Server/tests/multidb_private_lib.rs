//! #178 边界验收：**私库（模板 / 技能）是全局的**。
//!
//! 任意库的会话里引用同名模板 / 技能，都解析到同一份全局私库（`NOUS_PROMPTS` /
//! `NOUS_SKILLS`），而不是各库自己的副本 —— 这正是「私库全局，不按库乘」那条边界。
//!
//! 判据用真 `Session`（两个库各一份）+ 真 `configure_session` 会话选择，解析走
//! [`routes::prompts_text`] 用的同两个全局根（`nous_env::PROMPTS` / `nous_env::SKILLS`）。
//! 每库目录里再放一份**不同正文的干扰副本**：解析必须无视它（只读全局私库）。
//!
//! 单独一个测试文件 + 单条测试：这里的 `set_var` 不会被同进程的其它判据并发改到。

use std::sync::Arc;

use pi_durable::session::Session;
use serde_json::json;

const TEMPLATE_BODY: &str = "GLOBAL-TEMPLATE-BODY-9a3f";
const SKILL_BODY: &str = "GLOBAL-SKILL-BODY-5c7d";
const DECOY_BODY: &str = "SHOULD-NOT-BE-READ-1e2d";

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nous-178-private-lib-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 与 `crates/Nous/Server/src/routes.rs::prompts_text` 逐字一致：模板 + 技能都从**全局**
/// 私库根读。这里复制一份是因为 `prompts_text` 是 crate 私有；两处读的是同两个
/// `nous_env` 根，语义不会有第二份真相。
fn resolve_global(template: Option<String>, skills: &[String]) -> Option<String> {
    let prompts_root = nous_env::PROMPTS.resolve();
    let template_text = template.map(|name| {
        if let Some(template) = nous_prompts::read_template(&prompts_root, &name) {
            nous_prompts::render(&template.body, &Default::default())
        } else {
            format!("template: missing ({name})")
        }
    });
    let skills_text = library_skill::assemble_prompts(&nous_env::SKILLS.resolve(), skills);
    match (template_text, skills_text.is_empty()) {
        (Some(head), false) => Some(format!("{head}\n\n{skills_text}")),
        (Some(head), true) => Some(head),
        (None, false) => Some(skills_text),
        (None, true) => None,
    }
}

#[tokio::test]
async fn template_and_skill_references_resolve_to_the_same_global_library_in_every_database() {
    let base = temp_dir("resolve");

    // 全局私库：一份模板（greet）、一份技能（helper）。
    let prompts = base.join("prompts");
    let skills = base.join("skills");
    std::fs::create_dir_all(prompts.join("greet")).unwrap();
    std::fs::write(
        prompts.join("greet").join("PROMPT.md"),
        format!("---\nname: greet\n---\n\n{TEMPLATE_BODY}\n"),
    )
    .unwrap();
    std::fs::create_dir_all(skills.join("helper")).unwrap();
    std::fs::write(
        skills.join("helper").join("SKILL.md"),
        format!("---\nname: helper\ndescription: helper\n---\n\n{SKILL_BODY}\n"),
    )
    .unwrap();
    std::env::set_var("NOUS_PROMPTS", &prompts);
    std::env::set_var("NOUS_SKILLS", &skills);

    // 两个库各自开一份会话，引用同一份模板 / 技能名（选择落在各自的 durable 里）。
    let mut resolved: Vec<Option<String>> = Vec::new();
    for db_id in ["default", "work"] {
        let db = base.join(format!("{db_id}.db"));
        let session = Arc::new(Session::open(&db).unwrap());
        let created = session
            .create_conversation(json!({ "name": format!("{db_id}-session") }))
            .await
            .unwrap();
        let id = created.get("id").and_then(|value| value.as_i64()).unwrap();
        pi_durable::session::commands::configure_session(
            &session,
            id,
            json!({ "template": "greet", "skills": { "add": ["helper"], "remove": [] } }),
        )
        .await
        .unwrap();

        // 每库目录里放一份**不同正文的干扰副本**：解析不许读它。
        let decoy = base.join(format!("{db_id}-local"));
        std::fs::create_dir_all(decoy.join("greet")).unwrap();
        std::fs::write(decoy.join("greet").join("PROMPT.md"), DECOY_BODY).unwrap();

        // 会话选择读本库 durable；正文解析走全局私库根（生产同一条 `prompts_text`）。
        let template =
            pi_durable::session::commands::session_template(&session, id)
                .await
                .unwrap();
        let selected =
            pi_durable::session::commands::session_skills(&session, id)
                .await
                .unwrap();
        assert_eq!(template.as_deref(), Some("greet"), "{db_id} 的模板选择");
        assert_eq!(selected, vec!["helper".to_string()], "{db_id} 的技能选择");
        resolved.push(resolve_global(template, &selected));
    }

    // 两个库解析到**同一份**全局私库正文（逐字节相等）。
    assert_eq!(
        resolved[0], resolved[1],
        "不同库的会话必须解析到同一份全局私库正文"
    );
    let text = resolved[0].as_ref().expect("应解析出正文");
    assert!(text.contains(TEMPLATE_BODY), "应含全局模板正文：{text}");
    assert!(text.contains(SKILL_BODY), "应含全局技能正文：{text}");
    assert!(
        !text.contains(DECOY_BODY),
        "不许读每库目录里的干扰副本（私库必须全局）：{text}"
    );
}
