//! A reading dependency selects candidate source, never a proven call.
//! Only show exits preceding a unique direct call in the same lexical block.
use super::*;

pub(in crate::code2book) fn include(cwd: &Path, book: &Book, article: &Article, m: &mut Material) {
    if article.after.is_empty() || graph_language(&m.source_path).ok() != Some("c") {
        return;
    }
    let mut seen = BTreeSet::new();
    for prior in outline_articles(&book.outline)
        .filter(|a| article.after.contains(&a.key))
        .take(4)
    {
        let source = &prior.source;
        if graph_language(&source.path).ok() != Some("c")
            || source.symbol == m.symbol
            || source.path.contains('`')
        {
            continue;
        }
        let Ok(raw) =
            pinned_source_text(cwd, &book.revision, &source.path, MAX_TARGET_SOURCE_BYTES)
        else {
            continue;
        };
        let Some(guide) = trace(&raw, source, &m.symbol) else {
            continue;
        };
        if !seen.insert((
            source.path.as_str(),
            source.symbol.as_str(),
            guide.steps.last().map(|s| s.line),
        )) {
            continue;
        }
        m.calculation_steps.push(guide);
        if compact(&m.calculation_steps).map_or(true, |s| s.len() > 4096) {
            m.calculation_steps.pop();
        }
    }
}

fn trace(raw: &str, source: &Source, target: &str) -> Option<Guide> {
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, source)?;
    let mut calls = sites
        .iter()
        .filter(|s| owner.contains_call(s) && s.name == target);
    let site = calls.next()?;
    if calls.next().is_some() || site.start < source.start || site.end > source.end {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let body = owner.syntax_node(&tree)?.child_by_field_name("body")?;
    let call = site.syntax_node(&tree)?;
    if body.has_error() || call.child_by_field_name("function")?.kind() != "identifier" {
        return None;
    }
    let mut stmt = call.parent()?;
    if stmt.kind() == "assignment_expression" && stmt.child_by_field_name("right")? == call {
        stmt = stmt.parent()?;
    }
    if !matches!(stmt.kind(), "expression_statement" | "return_statement") {
        return None;
    }
    let block = stmt.parent()?;
    if block.kind() != "compound_statement" {
        return None;
    }
    let mut steps = Vec::new();
    let mut required = Vec::new();
    if block != body {
        let outer = block.parent()?;
        if outer.kind() != "if_statement" || outer.child_by_field_name("consequence")? != block {
            return None;
        }
        let condition = &raw[outer.child_by_field_name("condition")?.byte_range()];
        if condition.len() > 160 || condition.contains(['\n', '\r', '`']) {
            return None;
        }
        required.push(condition.to_owned());
        steps.push(Step {
            line: outer.start_position().row + 1,
            when: required.clone(),
            action: "进入包含调用点的分支".into(),
            sources: BTreeMap::new(),
        });
    }
    let entry = steps.len();
    let mut cursor = block.walk();
    for prior in block.named_children(&mut cursor).take_while(|n| *n != stmt) {
        match prior.kind() {
            "declaration" | "expression_statement" | "comment" => continue,
            "if_statement" if prior.child_by_field_name("alternative").is_none() => {}
            _ => return None,
        }
        let mut exit = prior.child_by_field_name("consequence")?;
        if exit.kind() == "compound_statement" {
            let mut c = exit.walk();
            let mut children = exit
                .named_children(&mut c)
                .filter(|n| n.kind() != "comment");
            exit = children.next()?;
            if children.next().is_some() {
                return None;
            }
        }
        if exit.kind() != "return_statement" {
            return None;
        }
        let cond = &raw[prior.child_by_field_name("condition")?.byte_range()];
        let action = raw[exit.byte_range()]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cond.len() > 160
            || action.len() > 180
            || cond.contains(['\n', '\r', '`'])
            || action.contains('`')
        {
            return None;
        }
        steps.push(Step {
            line: prior.start_position().row + 1,
            when: vec![cond.to_owned()],
            action: format!("执行 `{action}`，提前返回，不进入 `{target}`"),
            sources: BTreeMap::new(),
        });
        required.push(format!("!{cond}"));
    }
    if steps.len() == entry {
        return None;
    }
    steps.push(Step {
        line: site.start,
        when: required,
        action: format!("才可能调用 `{target}`"),
        sources: BTreeMap::new(),
    });
    Some(Guide {
        function: source.symbol.clone(),
        caller_path: Some(source.path.clone()),
        branch_line: None,
        steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "int route(int i) {
    if (miss(i)) {
        if (i < 0) return 0;
        if (disabled(i)) { /* bypass */ return fallback(i); }
        flush(i);
        return load(i);
    }
    return 1;
}";

    fn source() -> Source {
        Source {
            path: "api.h".into(),
            symbol: "route".into(),
            start: 5,
            end: 6,
            definition: None,
        }
    }

    #[test]
    fn caller_exits_are_bound_to_the_rendered_article() {
        let guide = trace(RAW, &source(), "load").unwrap();
        assert_eq!(guide.steps.len(), 4);
        assert_eq!(guide.steps[2].line, 4);
        assert_eq!(guide.steps[3].line, 6);
        assert_eq!(
            guide.steps[3].when,
            ["(miss(i))", "!(i < 0)", "!(disabled(i))"]
        );
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let draft: Draft = decode(&vars["article_draft"]).unwrap();
        let before = publication::approval(&m, &draft).unwrap();
        m.calculation_steps.push(guide);
        assert_ne!(before, publication::approval(&m, &draft).unwrap());
        let (md, html) = render_article(&m, &draft);
        assert!(md.contains("return fallback(i)") && html.contains("i &lt; 0"));
        article_blocks::verify(&md, &m, &draft).unwrap();
        assert!(article_blocks::verify(&md.replace("fallback(i)", "load(i)"), &m, &draft).is_err());
    }

    #[test]
    fn no_inference_from_unrelated_or_ambiguous_calls() {
        let mut outside = source();
        outside.end = 5;
        assert!(trace(RAW, &outside, "load").is_none());
        for other in [
            "load(i);",
            "if (i) flush(i);",
            "goto skip;",
            "skip: flush(i);",
        ] {
            assert!(
                trace(&RAW.replace("flush(i);", other), &source(), "load").is_none(),
                "{other}"
            );
        }
        for other in ["flag && load(i)", "ops->load(i)", "other(i)"] {
            assert!(
                trace(&RAW.replace("load(i)", other), &source(), "load").is_none(),
                "{other}"
            );
        }
    }
}
