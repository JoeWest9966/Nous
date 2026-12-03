//! 声明式 wrap 的宿主侧解释（#149 C6）。
//!
//! 进程外扩展拿不到宿主内存里的对象（上游 `wrapTool(tool, wrapper)` 的信息面问题），
//! `nous.json` 的 `wraps` 声明因此只带「目标 + aspect 枚举」，本体在这里按枚举实现。
//! 全部是**纯函数**：数据进、数据出，不改入参、不产生新副作用面（spec §7.1 官方三条之二）。

use pi_durable::harness::registry::WrapDecl;
use serde_json::Value;

/// argvPrefix 的参数改写（#149 C6）。
///
/// 语义钉死（decisions 2026-12-15）：args 是对象时前缀接到**第一个字符串字段值**前面
/// （bash 的 `command` 就是它；venv 场景 = `source .venv/bin/activate ls`）；args 是字符串时
/// 直接前缀；数组取第一个字符串元素。**没有字符串可前缀时返回 `None`** —— 调用方记诊断，
/// 不静默吞掉（也不拿没改的参数假装改过）。
pub fn apply_argv_prefix(args: &Value, prefix: &str) -> Option<Value> {
    match args {
        Value::String(text) => Some(Value::String(format!("{prefix}{text}"))),
        Value::Array(items) => {
            let position = items.iter().position(Value::is_string)?;
            let mut items = items.clone();
            if let Value::String(text) = &mut items[position] {
                let take = text.clone();
                *text = format!("{prefix}{take}");
            }
            Some(Value::Array(items))
        }
        Value::Object(map) => {
            // serde_json 开了 preserve_order：键序即插入序，第一个字符串字段是确定性的。
            let (key, text) = map.iter().find_map(|(map_key, value)| {
                value.as_str().map(|text| (map_key.clone(), text.to_string()))
            })?;
            let mut rewritten = serde_json::Map::new();
            for (map_key, value) in map {
                if map_key.as_str() == key.as_str() {
                    rewritten.insert((*map_key).clone(), Value::String(format!("{prefix}{text}")));
                } else {
                    rewritten.insert((*map_key).clone(), value.clone());
                }
            }
            Some(Value::Object(rewritten))
        }
        _ => None,
    }
}

/// 段的文本后处理（#149 C6 wrapSection）：`prefix` 接到渲染输出前面，`suffix` 接后面。
///
/// 尾换行不参与装饰（否则 suffix 会落到下一行）：先把末尾的 `\n` 拆下来，装饰正文后再
/// 原样接回 —— `[ROLE] 正文 [/ROLE]\n`，不是 `[ROLE] 正文\n [/ROLE]`。
pub fn apply_section_wrap(text: &str, wrap: &WrapDecl) -> Option<String> {
    let body = text.trim_end_matches('\n');
    let tail = &text[body.len()..];
    match wrap {
        WrapDecl::Section { aspect, .. } => match aspect {
            pi_durable::harness::registry::SectionAspect::Prefix(edge) => {
                Some(format!("{edge}{body}{tail}"))
            }
            pi_durable::harness::registry::SectionAspect::Suffix(edge) => {
                Some(format!("{body}{edge}{tail}"))
            }
        },
        WrapDecl::Tool { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_durable::harness::registry::{SectionAspect, ToolAspect};

    /// argvPrefix 接到对象第一个字符串字段值前（bash command 的 venv 场景）。
    #[test]
    fn c6_argv_prefix_first_string_field() {
        let args = serde_json::json!({ "command": "ls -la", "cwd": "/tmp" });
        let rewritten = apply_argv_prefix(&args, "source .venv/bin/activate ").expect("改写");
        assert_eq!(
            rewritten,
            serde_json::json!({ "command": "source .venv/bin/activate ls -la", "cwd": "/tmp" }),
            "只改第一个字符串字段，其余原样"
        );
        // 入参一个字节都没变（纯）。
        assert_eq!(args, serde_json::json!({ "command": "ls -la", "cwd": "/tmp" }));
    }

    /// args 是字符串：直接前缀。
    #[test]
    fn c6_argv_prefix_string_args() {
        let rewritten = apply_argv_prefix(&serde_json::json!("ls"), "PREFIX-").expect("改写");
        assert_eq!(rewritten, serde_json::json!("PREFIX-ls"));
    }

    /// 数组取第一个字符串元素；非字符串数组不改。
    #[test]
    fn c6_argv_prefix_array_args() {
        let rewritten = apply_argv_prefix(&serde_json::json!(["ls", "-la"]), "X:").expect("改写");
        assert_eq!(rewritten, serde_json::json!(["X:ls", "-la"]));
        assert!(apply_argv_prefix(&serde_json::json!([1, 2]), "X:").is_none(), "没有字符串可前缀");
    }

    /// 没有字符串可前缀（数字 / 空对象）→ None，调用方记诊断，不静默吞。
    #[test]
    fn c6_argv_prefix_without_string_is_none() {
        assert!(apply_argv_prefix(&serde_json::json!({ "lines": 5 }), "P:").is_none());
        assert!(apply_argv_prefix(&serde_json::json!(1), "P:").is_none());
        assert!(apply_argv_prefix(&serde_json::json!({}), "P:").is_none());
    }

    /// 段 wrap：prefix 接前面、suffix 接后面；多次 wrap 按序叠加。
    #[test]
    fn c6_section_wrap_prefix_and_suffix() {
        let prefix = WrapDecl::Section {
            section: "preamble".to_string(),
            aspect: SectionAspect::Prefix("[ROLE] ".to_string()),
        };
        let suffix = WrapDecl::Section {
            section: "preamble".to_string(),
            aspect: SectionAspect::Suffix(" [/ROLE]".to_string()),
        };
        let once = apply_section_wrap("You are an agent", &prefix).expect("prefix");
        assert_eq!(once, "[ROLE] You are an agent");
        let twice = apply_section_wrap(&once, &suffix).expect("suffix");
        assert_eq!(twice, "[ROLE] You are an agent [/ROLE]");
        // 带尾换行的渲染输出：suffix 落在换行前，不另起一行。
        let wrapped = apply_section_wrap("[ROLE] 正文\n", &suffix).expect("suffix");
        assert_eq!(wrapped, "[ROLE] 正文 [/ROLE]\n");
        // 工具 wrap 不该出现在段通道上。
        let tool_wrap = WrapDecl::Tool {
            tool: "preamble".to_string(),
            aspect: ToolAspect::Deny("declined".to_string()),
        };
        assert!(apply_section_wrap("x", &tool_wrap).is_none());
    }
}
