//! Connect a recalled lesson to an invocation in the current excerpt. Both
//! sites come from the book revision. A summary alone never proves a link.
use super::*;

pub(super) fn enrich(project: &Path, book: &Book, current: &Article, mut row: Value) -> Value {
    let lookup = || -> Option<Value> {
        let prior = outline_articles(&book.outline)
            .take_while(|a| a.key != current.key)
            .find(|a| row["key"] == a.key)?;
        let from = &prior.source;
        let to = &current.source;
        if from.symbol == to.symbol
            || graph_language(&from.path).ok()? != "c"
            || graph_language(&to.path).ok()? != "c"
        {
            return None;
        }
        let entry = source_text(project, &book.revision, &from.path).ok()?;
        let body = source_text(project, &book.revision, &to.path).ok()?;
        connect(from, &entry, to, &body, row["recap"].as_str()?)
    };
    if let Some(proof) = lookup() {
        row["bridge"] = proof;
    }
    row
}

fn connect(from: &Source, entry: &str, to: &Source, raw: &str, recap: &str) -> Option<Value> {
    let sites = symbols::index("c", entry).ok()?;
    let tree = source_snapshot::parse("c", entry)?;
    let function = defining_site(&sites, from)?.syntax_node(&tree)?;
    let body = function.child_by_field_name("body")?;
    let (
        line,
        local_facts::Fact::CallbackReturn {
            callee, callback, ..
        },
    ) = local_facts::callback_return(entry, function, body, &sites, &tree)?
    else {
        return None;
    };
    if !(from.start..=from.end).contains(&line)
        || callee != to.symbol
        || !crate::learn_cite::contains_word(recap, &callback)
    {
        return None;
    }
    let (routes, formal) = call_diagram::analyze_returns(raw, to, true)?;
    let (exit, statement) = routes.invocation();
    let transfer = entry.lines().nth(line - 1)?.trim();
    let signature = raw.lines().nth(formal - 1)?.trim();
    if !crate::learn_cite::contains_word(signature, &routes.parameter)
        || [transfer, signature, statement]
            .iter()
            .any(|s| s.len() > 320)
    {
        return None;
    }
    let mut link = json!({
        "kind":"callback_return",
        "entry":from.symbol, "callee":callee, "callback":callback, "parameter":routes.parameter,
        "transfer":{"path":from.path,"line":line,"code":transfer},
        "receive":{"path":to.path,"line":formal,"code":signature},
        "invoke":{"path":to.path,"line":exit,"code":statement}
    });
    if let Some(attempt) = preceding_attempt(raw, to) {
        link["preceding_attempt"] = attempt;
    }
    Some(link)
}

// Only include a complete neighboring attempt. An arbitrary line window can
// start inside a comment, lose the condition, or cross a function boundary.
fn preceding_attempt(raw: &str, to: &Source) -> Option<Value> {
    let sites = symbols::index("c", raw).ok()?;
    let tree = source_snapshot::parse("c", raw)?;
    let f = defining_site(&sites, to)?.syntax_node(&tree)?;
    let statements = argument_paths::children(f.child_by_field_name("body")?)?;
    let [attempt, guard, current] = statements
        .windows(3)
        .find(|w| w[2].start_position().row + 1 == to.start)?
    else {
        return None;
    };
    if guard.kind() != "if_statement"
        || guard.child_by_field_name("alternative").is_some()
        || guard.end_position().row + 2 != to.start
        || attempt.start_position().row + 9 < to.start
    {
        return None;
    }
    let assignment = |stmt: tree_sitter::Node<'_>| {
        let expr = stmt.named_child(0)?;
        if stmt.kind() != "expression_statement"
            || expr.kind() != "assignment_expression"
            || expr.child_by_field_name("right")?.kind() != "call_expression"
        {
            return None;
        }
        let lhs = expr.child_by_field_name("left")?;
        (lhs.kind() == "identifier").then(|| &raw[lhs.byte_range()])
    };
    let name = assignment(*attempt)?;
    if assignment(*current)? != name {
        return None;
    }
    let body = guard.child_by_field_name("consequence")?;
    let ret = if body.kind() == "compound_statement" {
        *argument_paths::children(body)?.last()?
    } else {
        body
    };
    if ret.kind() != "return_statement" || &raw[ret.named_child(0)?.byte_range()] != name {
        return None;
    }
    let code = &raw[attempt.start_byte()..guard.end_byte()];
    if code.len() > 640 || code.contains("/*") || code.contains("//") {
        return None;
    }
    Some(json!({"path":to.path,"line":attempt.start_position().row+1,"code":code}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_complete_preceding_return_of_the_same_result_is_included() {
        let src = Source {
            path: "src.h".into(),
            symbol: "take".into(),
            start: 5,
            end: 6,
            definition: None,
        };
        let raw="int take(int n) {\n int ret;\n ret = first(n);\n if (ret) { return ret; }\n ret = second(n);\n return ret;\n}";
        let proof = preceding_attempt(raw, &src).unwrap();
        assert_eq!(proof["line"], 3);
        assert_eq!(proof["code"], "ret = first(n);\n if (ret) { return ret; }");
        assert!(preceding_attempt(&raw.replace("return ret;", "return n;"), &src).is_none());
        assert!(preceding_attempt(&raw.replace("ret = second", "n = second"), &src).is_none());
        assert!(
            preceding_attempt(&raw.replace("if (ret)", "if (ret) /* ignore */"), &src).is_none()
        );
    }
    #[test]
    fn connects_only_the_selected_return_and_rejects_ambiguous_origins() {
        let entry = "void *fallback(int n) { return 0; }\nvoid *alloc(int n) {\n return dispatch(n, &fallback);\n}";
        let raw = "void *dispatch(int size, void *(slow)(int)) {\n if (size > 10) { return slow(size); }\n void *ret = next();\n if(ret) return ret;\n return slow(size);\n}";
        let src = |name: &str, start, end| Source {
            path: "src.h".into(),
            symbol: name.into(),
            start,
            end,
            definition: None,
        };
        let from = src("alloc", 3, 3);
        let to = src("dispatch", 4, 5);
        let link = connect(&from, entry, &to, raw, "传入 fallback 的地址").unwrap();
        assert_eq!(link["invoke"]["line"], 5);
        assert_eq!(link["transfer"]["line"], 3);
        assert_eq!(link["parameter"], "slow");
        assert!(connect(&from, entry, &to, raw, "other_fallback").is_none());
        assert!(connect(&from, entry, &src("dispatch", 2, 5), raw, "fallback").is_none());
        assert!(connect(&from, entry, &src("dispatch", 3, 4), raw, "fallback").is_none());
        assert!(connect(
            &from,
            entry,
            &to,
            &raw.replace("if(ret)", "slow = other; if(ret)"),
            "fallback"
        )
        .is_none());
        assert!(connect(
            &from,
            &entry.replace("dispatch(", "other("),
            &to,
            raw,
            "fallback"
        )
        .is_none());
    }
}
