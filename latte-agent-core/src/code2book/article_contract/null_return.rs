//! A caller can show how it handles NULL without showing why it was returned.
use super::*;
use tree_sitter::Node;

fn guarded_call<'a>(raw: &'a str, guard: Node<'_>) -> Option<(&'a str, usize)> {
    if guard.has_error() {
        return None;
    }
    let text = |node: Node<'_>| &raw[node.byte_range()];
    let exit = calculation_steps::callers::exit_statement(guard)?;
    if text(exit.named_child(0)?) != "NULL" {
        return None;
    }
    let mut test = guard.child_by_field_name("condition")?.named_child(0)?;
    if test.kind() == "call_expression"
        && matches!(
            text(test.child_by_field_name("function")?),
            "likely" | "unlikely"
        )
    {
        let args = argument_paths::children(test.child_by_field_name("arguments")?)?;
        let [arg] = args.as_slice() else { return None };
        test = *arg;
    }
    if test.kind() != "binary_expression" || text(test.child_by_field_name("operator")?) != "==" {
        return None;
    }
    let var = match (
        text(test.child_by_field_name("left")?),
        text(test.child_by_field_name("right")?),
    ) {
        ("NULL", var) | (var, "NULL") => var,
        _ => return None,
    };
    let mut stmt = guard.prev_named_sibling()?;
    while stmt.kind() == "comment" {
        stmt = stmt.prev_named_sibling()?;
    }
    if stmt.kind() != "expression_statement" || stmt.has_error() {
        return None;
    }
    let assignment = stmt.named_child(0)?;
    let lhs = assignment.child_by_field_name("left")?;
    let call = assignment.child_by_field_name("right")?;
    if assignment.kind() != "assignment_expression"
        || text(assignment.child_by_field_name("operator")?) != "="
        || lhs.kind() != "identifier"
        || text(lhs) != var
        || call.kind() != "call_expression"
    {
        return None;
    }
    let name = call.child_by_field_name("function")?;
    (name.kind() == "identifier").then(|| (text(name), exit.start_position().row))
}

// A supplementary excerpt can end immediately before the primary guard.
// Never bridge a gap, choose between competing predecessors or join files.
fn null_exit(m: &Material, term: &str) -> Option<usize> {
    let mut preceding = m.supporting_evidence.iter().filter(|e| {
        let s = &e.source;
        s.path == m.source_path
            && s.symbol == m.symbol
            && s.end.checked_add(1) == Some(m.start_line)
            && m.start_line.checked_sub(s.start) == Some(e.code.len())
    });
    let prefix = preceding
        .next()
        .map(|e| e.code.as_slice())
        .unwrap_or_default();
    if preceding.next().is_some() {
        return None;
    }
    let raw = prefix
        .iter()
        .chain(&m.code)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let mut stack = vec![tree.root_node()];
    let mut found = None;
    while let Some(node) = stack.pop() {
        if node.kind() == "if_statement" {
            if let Some((name, row)) = guarded_call(&raw, node) {
                if name == term && node.start_position().row >= prefix.len() {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(m.start_line.checked_add(row.checked_sub(prefix.len())?)?);
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    found
}

pub(super) fn conflict(m: &Material, term: &str, meaning: &str) -> Option<String> {
    if !meaning.contains("NULL")
        || !identifier(term)
        || term == m.symbol
        || graph_language(&m.source_path).ok()? != "c"
        || m.supporting_evidence
            .iter()
            .any(|e| e.source.symbol == term)
        || m.local_call_context
            .iter()
            .any(|e| e["definition"]["source"]["symbol"] == term)
    {
        return None;
    }
    // Require an explicit diagnosis. A branch outcome, a possibility or
    // a question about failure is not an assertion about internal state.
    static DIAGNOSIS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"返回NULL(?:就|即)?(?:表示|意味着|说明|证明|是因为|代表)[^，,。；;]{0,20}(?:没有可用|无可用|已耗尽|不足|未初始化|不存在|分配失败|资源耗尽)").unwrap()
    });
    if !meaning.split(['。', '；', ';']).any(|s| {
        ![
            "可能",
            "不一定",
            "不能",
            "无法",
            "并非",
            "假设",
            "？",
            "?",
            "未必",
            "不代表",
        ]
        .iter()
        .any(|w| s.contains(w))
            && DIAGNOSIS.is_match(&s.split_whitespace().collect::<String>())
    }) {
        return None;
    }
    let line = null_exit(m, term)?;
    Some(format!("引文只显示 {term} 返回 NULL 时调用方在第 {line} 行返回 NULL，未展示被调函数内部原因。请仅说明调用方的处理。"))
}

#[cfg(test)]
mod tests {
    use super::*;
    const CLAIM: &str = "选择一个连接；返回 NULL 表示当前线程没有可用的连接。";

    fn fixture() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.supporting_evidence.push(SupportingEvidence {
            source: Source {
                path: m.source_path.clone(),
                symbol: m.symbol.clone(),
                start: 39,
                end: 41,
                definition: None,
            },
            code: vec![
                "if (cold) {".into(),
                "bool ok;".into(),
                "conn = choose(ctx, conn);".into(),
            ],
        });
        m.code = vec![
            "if (unlikely(conn == NULL)) {".into(),
            " return NULL;".into(),
            "}".into(),
            "use(conn);".into(),
            "}".into(),
        ];
        m
    }

    #[test]
    fn only_a_diagnosis_without_callee_evidence_reopens_the_matching_term() {
        let mut m = fixture();
        assert_eq!(null_exit(&m, "choose"), Some(43));
        let mut issues = article_repair::Failure::default();
        let text = "根据当前分支判断是否提前返回";
        let terms = BTreeMap::from([
            ("choose".to_owned(), CLAIM.to_owned()),
            ("other".to_owned(), CLAIM.to_owned()),
        ]);
        check_body_prose(&m, &terms, text, text, text, &mut issues);
        let failure = issues.finish().unwrap_err();
        assert_eq!(failure.single_field(), Some("terms.choose"));
        assert!(failure.reason().contains("第 43 行"));
        for meaning in [
            "返回 NULL 时调用方直接返回 NULL。",
            "返回 NULL 不代表连接已耗尽。",
            "返回 NULL 表示可能没有可用的连接。",
            "返回 NULL 表示没有可用的连接吗？",
        ] {
            assert!(conflict(&m, "choose", meaning).is_none());
        }
        m.local_call_context
            .push(json!({"definition":{"source":{"symbol":"choose"}}}));
        assert!(conflict(&m, "choose", CLAIM).is_none());
        m.local_call_context.clear();
        m.supporting_evidence[0].source.symbol = "choose".into();
        assert!(conflict(&m, "choose", CLAIM).is_none());
    }

    #[test]
    fn never_join_different_owners_or_infer_a_guard_across_mutation() {
        let mut m = fixture();
        m.supporting_evidence[0].source.path = "other.c".into();
        assert!(null_exit(&m, "choose").is_none());
        let mut m = fixture();
        m.supporting_evidence[0].source.end -= 1;
        assert!(null_exit(&m, "choose").is_none());
        let mut m = fixture();
        m.supporting_evidence.clear();
        m.code.insert(0, "conn = choose(ctx);".into());
        assert_eq!(null_exit(&m, "choose"), Some(44));
        for guard in [
            "if (other == NULL) {",
            "if (conn != NULL) {",
            "if (custom(conn == NULL)) {",
            "if (conn == NULL || flag) {",
        ] {
            m.code[1] = guard.into();
            assert!(null_exit(&m, "choose").is_none(), "{guard}");
        }
        m.code[1] = "if (NULL == conn) {".into();
        assert_eq!(null_exit(&m, "choose"), Some(44));
        m.code.insert(1, "conn = fallback;".into());
        assert!(null_exit(&m, "choose").is_none());
    }
}
