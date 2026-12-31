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
    Some(json!({
        "kind":"callback_return",
        "entry":from.symbol, "callee":callee, "callback":callback, "parameter":routes.parameter,
        "transfer":{"path":from.path,"line":line,"code":transfer},
        "receive":{"path":to.path,"line":formal,"code":signature},
        "invoke":{"path":to.path,"line":exit,"code":statement}
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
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
