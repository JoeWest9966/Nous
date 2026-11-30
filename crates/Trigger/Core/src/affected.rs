//! #117：引用面的**判定本体** —— 一个组合的 `params` 会不会因为参数声明的变化而坏。
//!
//! 这一份是 `affected` 的唯一判据：`preflight`（发布前）与 `rollback`（回滚前）都调它，
//! 不许各写一套。判据只吃两样数据：
//!
//! - `combos`：`GET /v1/combos/Ultimate-Template` 的回包（`name` / `trigger` / `params`）；
//! - `before` / `after`：变化前后各一份 `params[]` 声明（`nous.json` 的 `params`）。
//!
//! 时间、盘面、HTTP 都不在这层：调用方把两份声明凑齐，这里只做对比。

use serde_json::{json, Value};

/// 参数声明的封闭词表（与 `nous_repo::manifest_issues` 的 `TYPES` 同一套）。
const TYPES: [&str; 6] = ["epoch", "number", "string", "text", "boolean", "select"];

/// 一条参数声明。只取判定要用的四格：名字 / 类型 / 必填 / 选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamDecl {
    pub name: String,
    pub kind: String,
    pub required: bool,
    pub options: Vec<String>,
    /// 有没有 `default`（有默认值 = 老组合不传也跑得动）。
    pub has_default: bool,
}

impl ParamDecl {
    /// 从 `params[]` 的一项读出来。**没有 `name` 的项不算声明**（清单判据会单独报它）。
    fn parse(value: &Value) -> Option<Self> {
        let name = value.get("name").and_then(Value::as_str)?.to_string();
        Some(Self {
            name,
            kind: value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("string")
                .to_string(),
            required: value.get("required").and_then(Value::as_bool).unwrap_or(false),
            options: value
                .get("options")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
            has_default: value.get("default").is_some_and(|default| !default.is_null()),
        })
    }

    /// 老组合不传这个参数时能不能活：有默认值、或本来就不是必填。
    fn optional(&self) -> bool {
        self.has_default || !self.required
    }
}

/// 一份参数声明表。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schema {
    pub params: Vec<ParamDecl>,
}

impl Schema {
    /// 从 `nous.json` 的 `params` 值读：不是数组 → `Err`（判不了就别假装没人坏）。
    pub fn parse(value: Option<&Value>) -> std::result::Result<Self, String> {
        let Some(value) = value else { return Ok(Self::default()) };
        if value.is_null() {
            return Ok(Self::default());
        }
        let items = value.as_array().ok_or_else(|| "params 必须是数组".to_string())?;
        Ok(Self {
            params: items.iter().filter_map(ParamDecl::parse).collect(),
        })
    }

    fn get(&self, name: &str) -> Option<&ParamDecl> {
        self.params.iter().find(|param| param.name == name)
    }
}

/// 一个参数值跟声明对不对得上。`None` = 合格。
///
/// 六种类型的判定与 `nous_repo::manifest_issues` 的 `default` 判据同一套口径
/// （`epoch` 只认整数、`select` 只认非空字符串、其余按 JSON 类型）。
fn value_problem(param: &ParamDecl, value: &Value) -> Option<&'static str> {
    // 封闭词表之外的 `type` 不猜：清单判据会单独报它（`params[i].type 不认识`）。
    if !TYPES.contains(&param.kind.as_str()) {
        return None;
    }
    let ok = match param.kind.as_str() {
        "epoch" => value.as_i64().is_some_and(|seconds| seconds >= 0),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "select" | "string" | "text" => value.is_string(),
        // `TYPES` 已挡在上面；这里的兜底只为 match 完备。
        _ => true,
    };
    if ok {
        return None;
    }
    Some("类型对不上")
}

/// 一个组合在声明变化前后的**坏因**：空 = 不会坏。
///
/// 三条判据（顺序即 `reason` 里的顺序，客户端原样显示）：
/// 1. 组合传着的参数在新声明里**没了**（老声明里有）—— 值无处可去；
/// 2. 新声明里**必填且没有默认值**的参数组合没给；
/// 3. 组合传着的值在新类型下**不合格**（`epoch` 要整数秒、`select` 只收字符串）。
///
/// 故意**不**报「组合传的某个参数两边都没声明」：那是它本来就有的毛病（组合页的
/// `problem` 会显形），不是这次发布弄坏的。`affected` 只说**这次变化**会弄坏谁。
fn combo_problems(before: &Schema, after: &Schema, params: &Value) -> Vec<String> {
    let given = params.as_object();
    let mut problems = Vec::new();

    // ① 老参数没了 / ③ 类型变了。
    if let Some(given) = given {
        for (name, value) in given {
            match after.get(name) {
                None => {
                    if before.get(name).is_some() {
                        problems.push(format!("参数「{name}」新版没有了"));
                    }
                }
                Some(param) => {
                    if let Some(problem) = value_problem(param, value) {
                        problems.push(format!("参数「{name}」{problem}（{}）", param.kind));
                    }
                }
            }
        }
    }

    // ② 新声明要的、组合没给的必填参数。
    for param in &after.params {
        if param.optional() {
            continue;
        }
        if given.is_none_or(|given| !given.contains_key(&param.name)) {
            problems.push(format!("缺必填参数「{}」", param.name));
        }
    }

    problems
}

/// `affected` 的一行：谁坏了、它传的什么、为什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Affected {
    pub combo: String,
    pub params: Value,
    pub reason: String,
}

impl Affected {
    pub fn to_json(&self) -> Value {
        json!({
            "combo": self.combo,
            "params": self.params,
            "reason": self.reason,
        })
    }
}

/// **唯一**的影响面函数：发布前与回滚前共用。
///
/// `combos` 是 `GET /v1/combos/Ultimate-Template` 回包里的 `combos` 数组（原始 JSON：
/// 这一层只读 `name` / `trigger` / `params` 三格，别的字段原样忽略）。
/// 只算 `trigger == code` 的组合，按组合名排序（不靠盘面扫描顺序）。
pub fn affected(combos: &[Value], code: &str, before: &Schema, after: &Schema) -> Vec<Affected> {
    let mut out: Vec<Affected> = combos
        .iter()
        .filter(|combo| combo.get("trigger").and_then(Value::as_str) == Some(code))
        .filter_map(|combo| {
            let name = combo.get("name").and_then(Value::as_str)?.to_string();
            let params = combo.get("params").cloned().unwrap_or_else(|| json!({}));
            let problems = combo_problems(before, after, &params);
            if problems.is_empty() {
                return None;
            }
            Some(Affected { combo: name, params, reason: problems.join("；") })
        })
        .collect();
    out.sort_by(|a, b| a.combo.cmp(&b.combo));
    out
}

/// 从「组合回包」里挑出钉着 `code` 的那些名字（只用来判「有没有人钉着」，不缓存）。
pub fn pinned_by<'a>(combos: &'a [Value], code: &str) -> Vec<&'a str> {
    combos
        .iter()
        .filter(|combo| combo.get("trigger").and_then(Value::as_str) == Some(code))
        .filter_map(|combo| combo.get("name").and_then(Value::as_str))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(params: Value) -> Schema {
        Schema::parse(Some(&params)).expect("声明是数组")
    }

    fn combo(name: &str, trigger: &str, params: Value) -> Value {
        json!({ "name": name, "trigger": trigger, "params": params })
    }

    /// 只加一个有默认值的参数：老组合没人坏（正向哨兵）。
    #[test]
    fn adding_an_optional_param_breaks_nobody() {
        let before = schema(json!([{ "name": "at", "type": "epoch", "required": true }]));
        let after = schema(json!([
            { "name": "at", "type": "epoch", "required": true },
            { "name": "tone", "type": "string", "default": "简洁" }
        ]));
        let combos = vec![combo("morning", "daily-digest", json!({ "at": 1_800_000_000 }))];
        assert!(affected(&combos, "daily-digest", &before, &after).is_empty());
    }

    /// 删掉组合传着的参数：它坏了，原因点名那个参数。
    #[test]
    fn dropping_a_param_the_combo_passes_breaks_it() {
        let before = schema(json!([
            { "name": "at", "type": "epoch", "required": true },
            { "name": "tone", "type": "string" }
        ]));
        let after = schema(json!([{ "name": "at", "type": "epoch", "required": true }]));
        let combos = vec![combo("morning", "daily-digest", json!({ "at": 1, "tone": "简洁" }))];
        let out = affected(&combos, "daily-digest", &before, &after);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].combo, "morning");
        assert_eq!(out[0].params, json!({ "at": 1, "tone": "简洁" }));
        assert_eq!(out[0].reason, "参数「tone」新版没有了");
    }

    /// 新加的必填参数没人给：钉着它的每个组合都坏。
    #[test]
    fn a_new_required_param_breaks_every_combo_that_does_not_pass_it() {
        let before = schema(json!([{ "name": "at", "type": "epoch", "required": true }]));
        let after = schema(json!([
            { "name": "at", "type": "epoch", "required": true },
            { "name": "mode", "type": "string", "required": true }
        ]));
        let combos = vec![
            combo("evening", "daily-digest", json!({ "at": 2 })),
            combo("morning", "daily-digest", json!({ "at": 1 })),
            // 别的触发器：不算进来。
            combo("other", "weekly-digest", json!({})),
        ];
        let out = affected(&combos, "daily-digest", &before, &after);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0].combo, "evening", "按组合名排序");
        assert_eq!(out[1].combo, "morning");
        assert_eq!(out[0].reason, "缺必填参数「mode」");
    }

    /// 类型换了：传着的值不合格（`epoch` 要整数秒）。
    #[test]
    fn changing_a_type_invalidates_the_value_the_combo_passes() {
        let before = schema(json!([{ "name": "at", "type": "epoch", "required": true }]));
        let after = schema(json!([{ "name": "at", "type": "string", "required": true }]));
        let combos = vec![combo("morning", "daily-digest", json!({ "at": 1_800_000_000 }))];
        let out = affected(&combos, "daily-digest", &before, &after);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].reason.contains("at"), "{:?}", out[0]);
        assert!(out[0].reason.contains("类型对不上"), "{:?}", out[0]);
    }

    /// 必填变可选 / 加默认值：原来缺它的组合不再坏（反向哨兵）。
    #[test]
    fn making_a_required_param_optional_unbreaks_the_combo() {
        let before = schema(json!([{ "name": "mode", "type": "string", "required": true }]));
        let after = schema(json!([{ "name": "mode", "type": "string", "default": "x" }]));
        let combos = vec![combo("morning", "daily-digest", json!({}))];
        assert!(affected(&combos, "daily-digest", &before, &after).is_empty());
    }

    /// 组合的 `params` 不是对象：当作「什么都没传」，必填参数照样算缺。
    #[test]
    fn a_combo_without_a_params_object_still_misses_required_ones() {
        let before = schema(json!([]));
        let after = schema(json!([{ "name": "at", "type": "epoch", "required": true }]));
        let combos = vec![json!({ "name": "morning", "trigger": "daily-digest" })];
        let out = affected(&combos, "daily-digest", &before, &after);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].params, json!({}));
        assert_eq!(out[0].reason, "缺必填参数「at」");
    }

    /// 声明读不出来就 `Err`：判不了不等于没人坏。
    #[test]
    fn a_schema_that_is_not_an_array_is_an_error() {
        let err = Schema::parse(Some(&json!({ "at": 1 }))).unwrap_err();
        assert!(err.contains("params"), "{err}");
        // `null` / 缺席 = 没有参数声明，不是错。
        assert!(Schema::parse(None).unwrap().params.is_empty());
        assert!(Schema::parse(Some(&Value::Null)).unwrap().params.is_empty());
    }

    /// 正向面：谁钉着这个触发器（`preflight` 用它说「没人钉着它」时不算空跑）。
    #[test]
    fn pinned_by_lists_the_combo_names_in_order() {
        let combos = vec![
            combo("morning", "daily-digest", json!({})),
            combo("other", "weekly-digest", json!({})),
            combo("evening", "daily-digest", json!({})),
        ];
        assert_eq!(pinned_by(&combos, "daily-digest"), vec!["morning", "evening"]);
    }

    /// 两边都没声明的参数不算「这次变化弄坏的」——那是组合自己本来就有的毛病。
    #[test]
    fn a_param_nobody_declares_is_not_this_change_s_fault() {
        let before = schema(json!([{ "name": "at", "type": "epoch" }]));
        let after = schema(json!([{ "name": "at", "type": "epoch" }]));
        let combos = vec![combo("morning", "daily-digest", json!({ "at": 1, "junk": true }))];
        assert!(affected(&combos, "daily-digest", &before, &after).is_empty());
    }

    /// `TYPES` 是封闭词表：判据里认不出的类型不猜（与清单判据同一套）。
    #[test]
    fn unknown_types_are_not_guessed() {
        assert!(TYPES.contains(&"epoch"));
        let before = schema(json!([{ "name": "x", "type": "weird" }]));
        let after = schema(json!([{ "name": "x", "type": "weird" }]));
        let combos = vec![combo("morning", "daily-digest", json!({ "x": [1, 2] }))];
        assert!(affected(&combos, "daily-digest", &before, &after).is_empty());
    }
}
