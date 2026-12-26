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
    from_rows(
        &def.source.path,
        &def.source.symbol,
        def.source.start,
        &def.code,
    )
}

// Only use complete, uniquely located definitions. An excerpt or another
// file with the same symbol must not silently win by iteration order.
pub(in crate::code2book) fn material_facts(m: &Material, term: Option<&str>) -> Vec<Dispatch> {
    let local: Vec<_> = m
        .local_call_context
        .iter()
        .map(|item| &item["definition"])
        .filter(|value| term.is_none_or(|t| value["source"]["symbol"] == t))
        .filter_map(|value| SupportingEvidence::deserialize(value).ok())
        .collect();
    let primary = (
        m.symbol.as_str(),
        (m.source_path.as_str(), m.start_line, m.code.as_slice()),
    );
    let extras = m.supporting_evidence.iter().chain(&local).map(|def| {
        let s = &def.source;
        (
            s.symbol.as_str(),
            (s.path.as_str(), s.start, def.code.as_slice()),
        )
    });
    let mut unique = BTreeMap::new();
    for (symbol, rows) in std::iter::once(primary).chain(extras) {
        if term.is_some_and(|t| t != symbol) {
            continue;
        }
        let entry = unique.entry(symbol).or_insert(Some(rows));
        if *entry != Some(rows) {
            *entry = None;
        }
    }
    unique
        .into_iter()
        .filter_map(|(symbol, rows)| {
            let (path, start, code) = rows?;
            from_rows(path, symbol, start, code)
        })
        .collect()
}

fn single_return(mut n: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    while matches!(n.kind(), "else_clause" | "compound_statement") {
        let nodes = children(n)?;
        let [stmt] = nodes.as_slice() else {
            return None;
        };
        n = *stmt;
    }
    (n.kind() == "return_statement").then_some(n)
}

fn unparen(mut n: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    while n.kind() == "parenthesized_expression" {
        let nodes = children(n)?;
        let [expr] = nodes.as_slice() else {
            return None;
        };
        n = *expr;
    }
    Some(n)
}

fn from_rows(path: &str, symbol: &str, start: usize, code: &[String]) -> Option<Dispatch> {
    if graph_language(path).ok()? != "c" || start == 0 {
        return None;
    }
    let raw = code.join("\n");
    if raw.matches("return").take(2).count() < 2 {
        return None;
    }
    let tree = return_facts::parse_c(&raw)?;
    let function = return_facts::definition(&tree, &raw, symbol)?;
    let statements = children(function.child_by_field_name("body")?)?;
    let (guard, yes, no) = match statements.as_slice() {
        [.., guard] if guard.kind() == "if_statement" => (
            *guard,
            single_return(guard.child_by_field_name("consequence")?)?,
            single_return(guard.child_by_field_name("alternative")?)?,
        ),
        [.., guard, tail] => (
            *guard,
            calculation_steps::callers::exit_statement(*guard)?,
            *tail,
        ),
        _ => return None,
    };
    let (a, first) = delegation::returned_call(yes, &raw)?;
    let (b, second) = delegation::returned_call(no, &raw)?;
    if a == b {
        return None;
    }
    let mut test = unparen(guard.child_by_field_name("condition")?)?;
    if test.kind() == "call_expression" {
        if !matches!(
            &raw[test.child_by_field_name("function")?.byte_range()],
            "likely" | "unlikely"
        ) {
            return None;
        }
        let args = children(test.child_by_field_name("arguments")?)?;
        let [arg] = args.as_slice() else { return None };
        test = unparen(*arg)?;
    }
    if test.kind() != "binary_expression"
        || !matches!(
            test.child_by_field_name("operator")?.kind(),
            "<" | ">" | "<=" | ">="
        )
    {
        return None;
    }
    let left = unparen(test.child_by_field_name("left")?)?;
    let right = unparen(test.child_by_field_name("right")?)?;
    let (input, threshold) = match (
        argument_paths::forwarded_position(function, left, &raw),
        argument_paths::forwarded_position(function, right, &raw),
    ) {
        (Some(_), None) => (left, right),
        (None, Some(_)) => (right, left),
        _ => return None,
    };
    let limit = &raw[threshold.byte_range()];
    if threshold.kind() != "number_literal"
        && !(threshold.kind() == "identifier"
            && limit
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && argument_paths::parameters(function)?
                .iter()
                .all(|p| !crate::learn_cite::contains_word(&raw[p.byte_range()], limit)))
    {
        return None;
    }
    let parameter = &raw[input.byte_range()];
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
        symbol: symbol.into(),
        path: path.into(),
        line: start.checked_add(guard.start_position().row)?,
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

    #[test]
    fn original_evidence_checks_drafts_and_replayed_proposals_without_supplement() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        let source = fixture("count < 42");
        let bad = "按 index 选择路径。";
        draft.terms.insert("route".into(), bad.into());
        let advice = "VERDICT: REJECT\nTARGETS: [\"terms.route\"]\nterms.route: [FACT]「原文」「依据」建议改为按 index 选择路径。";
        let check = |m: &Material| {
            let error = article_contract::check_submission(&draft, m).unwrap_err();
            assert!(error.into_fields().contains(&"terms.route".to_owned()));
            let proposal = article_findings::evidence::repair_conflict(m, &json!(draft), advice);
            assert!(proposal.unwrap().contains("count < 42"));
        };
        m.supporting_evidence.push(source.clone());
        check(&m);
        m.supporting_evidence.clear();
        m.local_call_context.push(json!({"definition":source}));
        check(&m);
        m.local_call_context.clear();
        m.symbol = source.source.symbol;
        m.start_line = source.source.start;
        m.code = source.code;
        check(&m);
    }

    #[test]
    fn both_arms_must_be_single_returns_and_the_threshold_unambiguous() {
        let mut def = fixture("unlikely((42 >= (count)))");
        def.code[3] = " } else {".into();
        def.code[5] = " }}".into();
        let fact = derive(&def).unwrap();
        assert_eq!(fact.parameter, "count");
        assert_eq!(fact.condition, "42 >= (count)");
        def.code[4] = " trace(); return slow(index);".into();
        assert!(derive(&def).is_none());
        for expr in [
            "LIMIT < index + count",
            "index < count",
            "count < limit()",
            "ready && count < 10",
        ] {
            assert!(derive(&fixture(expr)).is_none());
        }
    }

    #[test]
    fn rebuild_projections_and_skip_ambiguous_names() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let mut other = fixture("42 >= count");
        m.supporting_evidence.push(other.clone());
        let mut payload = json!(m);
        payload["return_dispatches"] = json!([{"parameter":"forged"}]);
        let raw = payload.to_string();
        let step = toml::from_str("id='write'\nrole='worker'\ntask='{{article_batch}}'").unwrap();
        let batch = article_batches::Batch::start(&raw, &step, None).unwrap();
        let local: Value = decode(batch.local_context().unwrap()).unwrap();
        assert_eq!(local["return_dispatches"][0]["parameter"], "count");
        let view = article_repair::local_review_source(&raw, &["terms.route"]).unwrap();
        let numbered: Value = decode(view.split_once('\n').unwrap().1).unwrap();
        assert_eq!(numbered["return_dispatches"], local["return_dispatches"]);
        m.local_call_context.push(json!({"definition":other}));
        assert_eq!(material_facts(&m, None).len(), 1);
        other.source.path = "other.c".into();
        m.supporting_evidence.push(other);
        assert!(material_facts(&m, Some("route")).is_empty());
        article_contract::guarded_returns::project(&m, &mut payload);
        assert!(payload.get("return_dispatches").is_none());
    }
}
