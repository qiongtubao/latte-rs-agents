//! A reading dependency selects candidate source, never a proven call.
//! Only show verified lexical paths to a unique direct call.
use super::*;

pub(in crate::code2book) fn include(cwd: &Path, book: &Book, article: &Article, m: &mut Material) {
    if article.after.is_empty() || graph_language(&m.source_path).ok() != Some("c") {
        return;
    }
    let sig = signature(m);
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
        let Some(guide) = trace(&raw, source, &m.symbol, sig.as_ref()) else {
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
            // Preserve a complete caller path if only the optional link
            // exceeds the existing evidence budget.
            m.calculation_steps.last_mut().unwrap().binding = None;
            if compact(&m.calculation_steps).map_or(true, |s| s.len() > 4096) {
                m.calculation_steps.pop();
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Binding {
    callee: String,
    receiver: String,
    parameter: String,
    argument: usize,
    flag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    null_exit: Option<usize>,
}

// Only the signature in this article's pinned definition determines which
// argument is a boolean pointer. Do not infer writes from a name or an '&'.
struct Signature {
    arity: usize,
    index: usize,
    name: String,
}

fn signature(m: &Material) -> Option<Signature> {
    let raw = m.code.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let function = return_facts::definition(&tree, &raw, &m.symbol)?;
    if function.child_by_field_name("declarator")?.kind() != "pointer_declarator" {
        return None;
    }
    let params = argument_paths::parameters(function)?;
    let mut found = None;
    for (index, p) in params.iter().enumerate() {
        if matches!(
            &raw[p.child_by_field_name("type")?.byte_range()],
            "bool" | "_Bool"
        ) {
            if let Some(name) = argument_paths::pointer_name(*p, &raw) {
                if found.is_some() || !identifier(&name) {
                    return None;
                }
                found = Some(Signature {
                    arity: params.len(),
                    index,
                    name,
                });
            }
        }
    }
    found
}

pub(in crate::code2book) fn exit_statement(guard: Node<'_>) -> Option<Node<'_>> {
    if guard.kind() != "if_statement" || guard.child_by_field_name("alternative").is_some() {
        return None;
    }
    let mut exit = guard.child_by_field_name("consequence")?;
    if exit.kind() == "compound_statement" {
        let children = argument_paths::children(exit)?;
        if children.len() != 1 {
            return None;
        }
        exit = children[0];
    }
    (exit.kind() == "return_statement").then_some(exit)
}

fn null_exit(raw: &str, stmt: Node<'_>, flag: &str) -> Option<usize> {
    let mut guard = stmt.next_named_sibling()?;
    while guard.kind() == "comment" {
        guard = guard.next_named_sibling()?;
    }
    let exit = exit_statement(guard)?;
    let test = guard.child_by_field_name("condition")?.named_child(0)?;
    let text = |node: Node<'_>| &raw[node.byte_range()];
    let false_branch = match test.kind() {
        "unary_expression" => {
            text(test.child_by_field_name("operator")?) == "!"
                && text(test.child_by_field_name("argument")?) == flag
        }
        "binary_expression" => {
            text(test.child_by_field_name("operator")?) == "=="
                && text(test.child_by_field_name("left")?) == flag
                && text(test.child_by_field_name("right")?) == "false"
        }
        _ => false,
    };
    (false_branch && text(exit.named_child(0)?) == "NULL").then(|| exit.start_position().row + 1)
}

fn bind(raw: &str, call: Node<'_>, stmt: Node<'_>, sig: &Signature) -> Option<Binding> {
    let expr = call.parent()?;
    if expr.kind() != "assignment_expression"
        || expr.child_by_field_name("right")? != call
        || &raw[expr.child_by_field_name("operator")?.byte_range()] != "="
    {
        return None;
    }
    let lhs = expr.child_by_field_name("left")?;
    let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
    if lhs.kind() != "identifier" || args.len() != sig.arity {
        return None;
    }
    let arg = args[sig.index];
    if arg.kind() != "pointer_expression"
        || &raw[arg.child_by_field_name("operator")?.byte_range()] != "&"
    {
        return None;
    }
    let id = arg.child_by_field_name("argument")?;
    let flag = &raw[id.byte_range()];
    let receiver = &raw[lhs.byte_range()];
    if id.kind() != "identifier" || flag == receiver || !identifier(flag) || !identifier(receiver) {
        return None;
    }
    Some(Binding {
        callee: raw[call.child_by_field_name("function")?.byte_range()].into(),
        parameter: sig.name.clone(),
        argument: sig.index + 1,
        flag: flag.into(),
        receiver: receiver.into(),
        null_exit: null_exit(raw, stmt, flag),
    })
}

impl Binding {
    pub(super) fn describe(&self) -> String {
        let mut detail = format!(
            "；调用结果赋给 `{}`，第 {} 个实参 `&{}` 对应形参 `{}`",
            self.receiver, self.argument, self.flag, self.parameter
        );
        if let Some(line) = self.null_exit {
            let _ = write!(
                detail,
                "。调用后若 `{}` 为假，调用方在第 {line} 行返回 `NULL`",
                self.flag
            );
        }
        detail
    }
}

pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains("返回") && !text.contains("实参") {
        return None;
    }
    let mut sites = m
        .calculation_steps
        .iter()
        .filter(|g| g.caller_path.is_some());
    let guide = sites.next()?;
    let b = guide.binding.as_ref()?;
    if sites.next().is_some() || b.callee != m.symbol {
        return None;
    }
    let site = guide.steps.last()?.line;
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?']) {
            continue;
        }
        for clause in sentence.split(['，', ',']) {
            let s = clause.replace(['`', ' ', '\t'], "");
            let wrong_argument = s
                .strip_prefix(&format!("{}的第{}个实参是", b.callee, b.argument))
                .is_some_and(|arg| {
                    arg == b.flag
                        || arg
                            .strip_prefix('&')
                            .is_some_and(|id| identifier(id) && id != b.flag)
                });
            if s == format!("{}的返回值赋给{}", b.callee, b.flag)
                || s == format!("{}的返回值存入{}", b.callee, b.flag)
                || wrong_argument
                || b.null_exit.is_some_and(|line| {
                    s == format!("{}为真时在第{line}行返回NULL", b.flag)
                        || s == format!("{}为真时调用方立即返回NULL", b.flag)
                })
            {
                return Some(format!(
                    "{} 第 {site} 行调用 `{}`{}。",
                    guide.function,
                    b.callee,
                    b.describe()
                ));
            }
        }
    }
    None
}

fn trace(raw: &str, source: &Source, target: &str, sig: Option<&Signature>) -> Option<Guide> {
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
    // Walk outward first, then evaluate the lexical prefixes in source
    // order. A later exit also depends on every earlier exit being skipped.
    let mut path = Vec::new();
    let mut child = stmt;
    loop {
        let block = child.parent()?;
        if block.kind() != "compound_statement" || path.len() >= 8 {
            return None;
        }
        path.push((block, child));
        if block == body {
            break;
        }
        let outer = block.parent()?;
        if outer.kind() != "if_statement" || outer.child_by_field_name("consequence")? != block {
            return None;
        }
        child = outer;
    }
    let condition = |n: Node<'_>| {
        let text = &raw[n.child_by_field_name("condition")?.byte_range()];
        (text.len() <= 160 && !text.contains(['\n', '\r', '`'])).then_some(text)
    };
    let mut steps = Vec::new();
    let mut required = Vec::new();
    let mut has_exit = false;
    for (block, child) in path.into_iter().rev() {
        let mut cursor = block.walk();
        for prior in block
            .named_children(&mut cursor)
            .take_while(|n| *n != child)
        {
            if matches!(
                prior.kind(),
                "declaration" | "expression_statement" | "comment"
            ) {
                continue;
            }
            let exit = exit_statement(prior)?;
            let cond = condition(prior)?;
            let action = raw[exit.byte_range()]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if action.len() > 180 || action.contains('`') || required.len() >= 16 {
                return None;
            }
            let mut when = required.clone();
            when.push(cond.to_owned());
            steps.push(Step {
                line: prior.start_position().row + 1,
                when,
                action: format!("执行 `{action}`，提前返回，不进入 `{target}`"),
                sources: BTreeMap::new(),
            });
            has_exit = true;
            required.push(format!("!{cond}"));
        }
        if child != stmt {
            required.push(condition(child)?.to_owned());
            steps.push(Step {
                line: child.start_position().row + 1,
                when: required.clone(),
                action: "进入包含调用点的分支".into(),
                sources: BTreeMap::new(),
            });
        }
    }
    if !has_exit {
        return None;
    }
    steps.push(Step {
        line: site.start,
        when: required,
        action: format!("才可能调用 `{target}`"),
        sources: BTreeMap::new(),
    });
    Some(Guide {
        definition: None,
        function: source.symbol.clone(),
        caller_path: Some(source.path.clone()),
        binding: sig.and_then(|sig| bind(raw, call, stmt, sig)),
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
        let guide = trace(RAW, &source(), "load", None).unwrap();
        assert_eq!(guide.steps.len(), 4);
        assert_eq!(guide.steps[2].line, 4);
        assert_eq!(
            guide.steps[2].when,
            ["(miss(i))", "!(i < 0)", "(disabled(i))"]
        );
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

    const ROUTE: &str = "void *route(int i) {
    if (i < 0) return NULL;
    if (miss(i)) {
        if (enabled(i)) {
            if (skip(i)) return NULL;
            bool worked;
            void *result;
            result = load(i, /* status */ &worked);
            if (worked == false) { return NULL; }
        }
    }
    return NULL;
}";

    fn linked_material() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.symbol = "load".into();
        m.code = vec!["void *load(int i, bool *ok) { return read(i, ok); }".into()];
        m
    }

    #[test]
    fn nested_exits_and_status_follow_the_actual_argument() {
        let mut m = linked_material();
        let sig = signature(&m).unwrap();
        let src = Source {
            start: 8,
            end: 8,
            ..source()
        };
        let guide = trace(ROUTE, &src, "load", Some(&sig)).unwrap();
        assert_eq!(
            guide.steps[3].when,
            ["!(i < 0)", "(miss(i))", "(enabled(i))", "(skip(i))"]
        );
        assert_eq!(
            guide.steps[4].when,
            ["!(i < 0)", "(miss(i))", "(enabled(i))", "!(skip(i))"]
        );
        assert_eq!(guide.binding.as_ref().unwrap().null_exit, Some(9));
        m.calculation_steps.push(guide);
        let (mut md, mut html) = (String::new(), String::new());
        render(&m, &mut md, &mut html);
        assert!(md.contains("第 2 个实参 `&worked`") && html.contains("&amp;worked"));
        for claim in [
            "load 的返回值赋给 worked",
            "load 的第 2 个实参是 &ok",
            "load 的第 2 个实参是 worked",
            "worked 为真时在第 9 行返回 NULL",
        ] {
            assert!(
                identifier_facts::result_conflict(&m, claim).is_some(),
                "{claim}"
            );
        }
        for claim in [
            "load 的返回值赋给 result",
            "load 的第 2 个实参是 &worked",
            "load 的返回值赋给 worked？",
            "load 的返回值没有赋给 worked",
            "worked 为真时返回 NULL",
        ] {
            assert!(
                identifier_facts::result_conflict(&m, claim).is_none(),
                "{claim}"
            );
        }
        m.calculation_steps
            .push(trace(RAW, &source(), "load", None).unwrap());
        assert!(conflict(&m, "load 的返回值赋给 worked").is_none());
    }

    #[test]
    fn uncertain_bindings_and_non_adjacent_returns_are_omitted() {
        let mut m = linked_material();
        let sig = signature(&m).unwrap();
        let src = Source {
            start: 8,
            end: 8,
            ..source()
        };
        let link = |raw: &str| trace(raw, &src, "load", Some(&sig)).unwrap().binding;
        for arg in ["worked", "&obj.worked", "&worked, i"] {
            assert!(link(&ROUTE.replace("&worked", arg)).is_none());
        }
        assert_eq!(
            link(&ROUTE.replace("worked == false", "!worked"))
                .unwrap()
                .null_exit,
            Some(9)
        );
        for guard in ["if (worked == true)", "worked = false; if (!worked)"] {
            assert_eq!(
                link(&ROUTE.replace("if (worked == false)", guard))
                    .unwrap()
                    .null_exit,
                None
            );
        }
        m.code[0] = m.code[0].replace("int i", "bool *other");
        assert!(signature(&m).is_none());
    }

    #[test]
    fn no_inference_from_unrelated_or_ambiguous_calls() {
        let mut outside = source();
        outside.end = 5;
        assert!(trace(RAW, &outside, "load", None).is_none());
        for other in [
            "load(i);",
            "if (i) flush(i);",
            "goto skip;",
            "skip: flush(i);",
        ] {
            assert!(
                trace(&RAW.replace("flush(i);", other), &source(), "load", None).is_none(),
                "{other}"
            );
        }
        for other in ["flag && load(i)", "ops->load(i)", "other(i)"] {
            assert!(
                trace(&RAW.replace("load(i)", other), &source(), "load", None).is_none(),
                "{other}"
            );
        }
    }
}
