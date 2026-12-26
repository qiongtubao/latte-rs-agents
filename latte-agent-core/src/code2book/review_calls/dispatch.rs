//! The last two return calls can establish a local branch condition.
//! They say nothing about earlier exits or how a caller computed the inputs.
use super::*;
use argument_paths::children;

#[derive(Clone, Serialize)]
pub(in crate::code2book) struct Dispatch {
    pub(in crate::code2book) symbol: String,
    path: String,
    line: usize,
    condition: String,
    parameter: String,
    #[serde(skip)]
    forwarded: Vec<String>,
}

pub(super) fn derive(def: &SupportingEvidence) -> Option<Dispatch> {
    let source = &def.source;
    if graph_language(&source.path).ok()? != "c" {
        return None;
    }
    let raw = def.code.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let function = return_facts::definition(&tree, &raw, &source.symbol)?;
    let statements = children(function.child_by_field_name("body")?)?;
    let [.., guard, tail] = statements.as_slice() else {
        return None;
    };
    let yes = calculation_steps::callers::exit_statement(*guard)?;
    let (a, first) = delegation::returned_call(yes, &raw)?;
    let (b, second) = delegation::returned_call(*tail, &raw)?;
    if a == b {
        return None;
    }
    let mut test = guard.child_by_field_name("condition")?.named_child(0)?;
    if test.kind() == "call_expression" {
        if !matches!(
            &raw[test.child_by_field_name("function")?.byte_range()],
            "likely" | "unlikely"
        ) {
            return None;
        }
        let args = children(test.child_by_field_name("arguments")?)?;
        let [arg] = args.as_slice() else { return None };
        test = *arg;
    }
    if test.kind() != "binary_expression"
        || !matches!(
            test.child_by_field_name("operator")?.kind(),
            "<" | ">" | "<=" | ">="
        )
    {
        return None;
    }
    let left = test.child_by_field_name("left")?;
    argument_paths::forwarded_position(function, left, &raw)?;
    let right = test.child_by_field_name("right")?;
    let limit = &raw[right.byte_range()];
    if right.kind() != "number_literal"
        && !(right.kind() == "identifier"
            && limit
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && argument_paths::parameters(function)?
                .iter()
                .all(|p| !crate::learn_cite::contains_word(&raw[p.byte_range()], limit)))
    {
        return None;
    }
    let parameter = &raw[left.byte_range()];
    let forwarded: Vec<_> = first
        .into_iter()
        .chain(second)
        .filter_map(|arg| {
            argument_paths::forwarded_position(function, arg, &raw)?;
            let name = &raw[arg.byte_range()];
            (name != parameter).then(|| name.to_owned())
        })
        .collect();
    if forwarded.is_empty() {
        return None;
    }
    Some(Dispatch {
        symbol: source.symbol.clone(),
        path: source.path.clone(),
        line: source.start.checked_add(guard.start_position().row)?,
        condition: raw[test.byte_range()].into(),
        parameter: parameter.into(),
        forwarded,
    })
}

impl Dispatch {
    pub(in crate::code2book) fn conflict(&self, target: &str, text: &str) -> Option<String> {
        if target.strip_prefix("terms.")? != self.symbol {
            return None;
        }
        for clause in text.split(['。', '；', ';', '，', ',', '\n']) {
            if crate::learn_cite::contains_word(clause, &self.parameter)
                || [
                    "非",
                    "不",
                    "假设",
                    "若",
                    "可能",
                    "？",
                    "?",
                    "调用方",
                    "上游",
                ]
                .iter()
                .any(|w| clause.contains(w))
            {
                continue;
            }
            for marker in ["按", "根据", "依据"] {
                let Some((_, rest)) = clause.rsplit_once(marker) else {
                    continue;
                };
                let rest = rest.trim_start_matches([' ', '`']);
                let name = rest
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()?;
                if !self.forwarded.iter().any(|s| s == name) {
                    continue;
                }
                let action = rest[name.len()..].trim_start_matches([' ', '`']);
                let action = action
                    .strip_prefix("换算")
                    .and_then(|s| s.split_once('并'))
                    .map_or(action, |(_, tail)| tail);
                let action = action.strip_prefix("自行").unwrap_or(action);
                if ["决定", "选择", "判断", "区分"]
                    .iter()
                    .any(|verb| action.starts_with(verb))
                    && (action.contains("路径") || action.contains("分支"))
                {
                    return Some(format!("{} 第 {} 行 {} 的末尾分支条件为 {}，不能将传给下游的 {} 写成该条件的判断参数",self.path,self.line,self.symbol,self.condition,name));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(condition: &str) -> SupportingEvidence {
        let code=format!("void *route(size_t count, int index) {{\n if ({condition}) {{\n return fast(index);\n }}\n return slow(convert(index));\n}}");
        SupportingEvidence {
            source: Source {
                path: "src/route.c".into(),
                symbol: "route".into(),
                start: 20,
                end: 25,
                definition: None,
            },
            code: code.lines().map(str::to_owned).collect(),
        }
    }
    #[test]
    fn separate_return_arguments_from_dispatch_inputs() {
        let fact = derive(&fixture("likely(count <= SMALL_LIMIT)")).unwrap();
        assert_eq!(fact.line, 21);
        for bad in ["可选：在词条末尾加半句「该函数按 index 换算尺寸并自行决定 small/large 路径，本函数的分支因此不参与」","该函数按 index 换算尺寸并自行决定 small 或 large 路径","根据 index 选择分支"]{
            assert!(fact.conflict("terms.route",bad).unwrap().contains("count <= SMALL_LIMIT"));
            assert!(fact.conflict("terms.other",bad).is_none());
        }
        for good in [
            "按 count 选择分支",
            "按 index 换算尺寸",
            "不是按 index 决定路径",
            "按 index 换算尺寸并按 count 决定路径",
            "调用方根据 index 选择分支",
        ] {
            assert!(fact.conflict("terms.route", good).is_none());
        }
        for unknown in [
            "count < index",
            "check(count)",
            "count && index",
            "count <= LIMIT && ready",
        ] {
            assert!(derive(&fixture(unknown)).is_none());
        }
    }
    #[test]
    fn repair_cannot_publish_a_forwarded_argument_as_the_guard() {
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = serde_json::from_str(&vars["article_draft"]).unwrap();
        draft["terms"]["route"] = json!("选择返回路径。");
        vars.insert("article_draft".into(), draft.to_string());
        let mut repair = article_repair::Repair::prepare(
            &vars,
            "VERDICT: REJECT\nTARGETS: [\"terms.route\"]\n核对判断依据",
        )
        .unwrap()
        .unwrap();
        repair
            .dispatches
            .push(derive(&fixture("count < 42")).unwrap());
        let patch = |text: &str| {
            repair.apply(&json!({"base":repair.binding().base,"changes":[{"target":"terms.route","value":text}]}).to_string())
        };
        assert!(patch("按 index 选择路径。")
            .unwrap_err()
            .contains("count < 42"));
        patch("按 count 选择路径。").unwrap();
    }
}
