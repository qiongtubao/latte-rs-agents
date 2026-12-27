//! A literal store immediately before a direct call, bound by argument
//! position. This describes the call site, never the state at a later read.
use super::*;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(in crate::code2book) struct Input {
    lesson: String,
    caller: String,
    write_line: usize,
    actual: String,
    position: usize,
    parameter: String,
    field: String,
    value: bool,
}

impl Input {
    pub(super) fn note(&self, line: usize, callee: &str) -> String {
        format!("{} 第 {} 行写入 {}->{} = {}，第 {line} 行调用 {callee} 时，实参 {} 对应第 {} 个形参 {}。该值仅描述此调用点。",
            self.caller,self.write_line,self.actual,self.field,self.value,self.actual,self.position,self.parameter)
    }
}

fn binding(call: Node<'_>, params: &[Node<'_>], raw: &str, owner: &Article) -> Option<Input> {
    let text = |n: Node<'_>| &raw[n.byte_range()];
    let stmt = call.parent()?;
    if !matches!(stmt.kind(), "return_statement" | "expression_statement")
        || stmt.parent()?.kind() != "compound_statement"
        || stmt.has_error()
        || call.child_by_field_name("function")?.kind() != "identifier"
    {
        return None;
    }
    let mut previous = stmt.prev_named_sibling()?;
    while previous.kind() == "comment" {
        previous = previous.prev_named_sibling()?;
    }
    if previous.kind() != "expression_statement"
        || previous.has_error()
        || previous.start_position().row + 1 < owner.source.start
        || previous.end_position().row >= stmt.start_position().row
    {
        return None;
    }
    let expr = previous.named_child(0)?;
    if expr.kind() != "assignment_expression" || text(expr.child_by_field_name("operator")?) != "="
    {
        return None;
    }
    let lhs = expr.child_by_field_name("left")?;
    if lhs.kind() != "field_expression" || text(lhs.child_by_field_name("operator")?) != "->" {
        return None;
    }
    let base = lhs.child_by_field_name("argument")?;
    let actual = text(base);
    let field = text(lhs.child_by_field_name("field")?);
    if base.kind() != "identifier" || !identifier(actual) || !identifier(field) {
        return None;
    }
    let value = match text(expr.child_by_field_name("right")?) {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    // Reject side effects and repeated arguments rather than guessing
    // evaluation order or which parameter the prose refers to.
    let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
    if args.len() != params.len()
        || args.iter().any(|a| {
            !matches!(
                a.kind(),
                "identifier" | "number_literal" | "true" | "false" | "null"
            )
        })
    {
        return None;
    }
    let mut matches = args.iter().enumerate().filter(|(_, a)| text(**a) == actual);
    let (index, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let parameter = argument_paths::pointer_name(params[index], raw)?;
    // A name that denotes a different argument on the other side of
    // the call would make an unqualified field reference ambiguous.
    if !identifier(&parameter)
        || args
            .iter()
            .enumerate()
            .any(|(i, a)| i != index && text(*a) == parameter)
        || params.iter().enumerate().any(|(i, p)| {
            i != index && argument_paths::pointer_name(*p, raw).as_deref() == Some(actual)
        })
    {
        return None;
    }
    Some(Input {
        lesson: owner.key.clone(),
        caller: owner.source.symbol.clone(),
        write_line: previous.start_position().row + 1,
        actual: actual.into(),
        position: index + 1,
        parameter,
        field: field.into(),
        value,
    })
}

// A text search would also match comments, string literals, or a suffix of
// another field name. Visit just the part of the parsed function in this lesson.
fn fields(function: Node<'_>, source: &Source, raw: &str) -> BTreeSet<(String, String)> {
    let mut found = BTreeSet::new();
    let mut pending = vec![function];
    while let Some(n) = pending.pop() {
        if n.start_position().row >= source.end || n.end_position().row + 1 < source.start {
            continue;
        }
        if n.kind() == "field_expression"
            && !n.has_error()
            && n.start_position().row + 1 >= source.start
            && n.end_position().row < source.end
        {
            if let (Some(base), Some(op), Some(field)) = (
                n.child_by_field_name("argument"),
                n.child_by_field_name("operator"),
                n.child_by_field_name("field"),
            ) {
                if base.kind() == "identifier" && &raw[op.byte_range()] == "->" {
                    found.insert((
                        raw[base.byte_range()].to_owned(),
                        raw[field.byte_range()].to_owned(),
                    ));
                }
            }
        }
        let mut cursor = n.walk();
        pending.extend(
            n.named_children(&mut cursor)
                .filter(|child| child.kind() != "function_definition"),
        );
    }
    found
}

// Restrict the evidence to approved caller ranges in this pinned file,
// and to a single definition. The call graph excludes callbacks and macros.
pub(in crate::code2book) fn collect(
    outline: &Outline,
    article: &Article,
    raw: &str,
    sites: &[symbols::Site],
    tree: &tree_sitter::Tree,
) -> BTreeMap<usize, Input> {
    let mut result = BTreeMap::new();
    let source = &article.source;
    if graph_language(&source.path).ok() != Some("c") {
        return result;
    }
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == source.symbol);
    let Some(def) = defs.next() else {
        return result;
    };
    if defs.next().is_some() || def.start > source.start || def.end < source.end {
        return result;
    }
    let Some(function) = def.syntax_node(tree) else {
        return result;
    };
    let fields = fields(function, source, raw);
    if fields.is_empty() {
        return result;
    }
    let Some(params) = argument_paths::parameters(function) else {
        return result;
    };
    let mut seen = BTreeSet::new();
    for site in sites
        .iter()
        .filter(|s| s.kind == Kind::Call && s.name == source.symbol)
    {
        if !seen.insert(site.start) {
            result.remove(&site.start);
            continue;
        }
        let mut owners = outline_articles(outline).filter(|a| {
            let s = &a.source;
            s.path == source.path
                && s.symbol != source.symbol
                && s.start <= site.start
                && site.end <= s.end
        });
        let Some(owner) = owners.next() else { continue };
        if owners.next().is_some()
            || !defining_site(sites, &owner.source).is_some_and(|s| s.contains_call(site))
        {
            continue;
        }
        let Some(input) = site
            .syntax_node(tree)
            .and_then(|call| binding(call, &params, raw, owner))
        else {
            continue;
        };
        if !fields.contains(&(input.parameter.clone(), input.field.clone())) {
            continue;
        }
        result.insert(site.start, input);
        if result.len() > 8 {
            return BTreeMap::new();
        }
    }
    result
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    if m.entry_writes.is_empty() {
        return None;
    }
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
        r"^(?:([A-Za-z_][A-Za-z_0-9]*)\s*)?在?第\s*([0-9]+)\s*行调用\s*([A-Za-z_][A-Za-z_0-9]*)\s*时[，,]?\s*",
        r"([A-Za-z_][A-Za-z_0-9]*)\s*(?:->|→)\s*([A-Za-z_][A-Za-z_0-9]*)\s*(?:为|=)\s*(true|false|真|假)$"
    )).unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        let Some(hit) = CLAIM.captures(sentence.trim()) else {
            continue;
        };
        let Ok(line) = hit[2].parse::<usize>() else {
            continue;
        };
        let Some(input) = m.entry_writes.get(&line) else {
            continue;
        };
        if hit.get(1).is_some_and(|s| s.as_str() != input.caller)
            || hit[3] != m.symbol
            || (hit[4] != input.actual && hit[4] != input.parameter)
            || hit[5] != input.field
            || article_contract::locations::overlaps_other_file(m, line)
        {
            continue;
        }
        if matches!(&hit[6], "true" | "真") != input.value {
            return Some(input.note(line, &m.symbol));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW:&str="int consume(int tag, Opt *mode) {\n return mode->ready;\n}\nint send(Opt *opts, int tag) {\n if (tag) {\n  opts->ready = false;\n  return consume(tag, opts);\n }\n opts->ready = true;\n return consume(tag, opts);\n}";
    fn inputs(raw: &str) -> BTreeMap<usize, Input> {
        let row = |name: &str, start, end| {
            json!({"key":name,"title":"入口","question":"调用条件是什么？",
            "source":{"path":"lib.c","symbol":name,"start":start,"end":end}})
        };
        let outline:Outline=serde_json::from_value(json!({"title":"书","promise":"目标","parts":[{"title":"编","goal":"目标",
            "chapters":[{"key":"sample","title":"章","goal":"目标","articles":[row("consume",1,3),row("send",4,11)]}]}]})).unwrap();
        let article = outline_articles(&outline).next().unwrap();
        collect(
            &outline,
            article,
            raw,
            &symbols::index("c", raw).unwrap(),
            &return_facts::parse_c(raw).unwrap(),
        )
    }

    #[test]
    fn resolves_renamed_parameter_by_position_and_keeps_paths_separate() {
        let fixture = article_repair::tests::fixture();
        let mut m: Material = decode(&fixture["material"]).unwrap();
        m.symbol = "consume".into();
        m.entry_writes = inputs(RAW);
        assert_eq!(m.entry_writes.len(), 2);
        let first = &m.entry_writes[&7];
        assert_eq!(first.position, 2);
        assert_eq!(first.parameter, "mode");
        assert!(!first.value && m.entry_writes[&10].value);
        let mut draft: Draft = decode(&fixture["article_draft"]).unwrap();
        draft.answer = "send 在第 7 行调用 consume 时，mode→ready 为真。".into();
        let bad = check_fields(&draft, &m)
            .finish()
            .unwrap_err()
            .batch_rejection();
        assert_eq!(bad.issues.len(), 1);
        assert_eq!(bad.issues[0].path, "/answer");
        assert!(bad.message.contains("opts->ready = false"));
        draft.answer = "第 10 行调用 consume 时 opts->ready = true。".into();
        assert!(check_fields(&draft, &m).finish().is_ok());
        for text in [
            "第 7 行调用 consume 时 mode->ready 为假。",
            "第 7 行调用 consume 时 mode->ready 为真？",
            "第 7 行调用 other 时 mode->ready 为真。",
            "假设第 7 行调用 consume 时 mode->ready 为真。",
            "第 8 行调用 consume 时 mode->ready 为真。",
        ] {
            assert!(conflict(&m, text).is_none(), "{text}");
        }
    }

    #[test]
    fn no_binding_for_ambiguous_or_interrupted_flow() {
        for raw in [
            RAW.replace("tag, opts", "opts, opts"),
            RAW.replace("tag, opts", "mode, opts"),
            RAW.replace("tag, opts", "mutate(opts), opts"),
            RAW.replace("return consume", "reset(opts); return consume"),
            RAW.replace("mode->ready", "0 /* mode->ready */"),
            RAW.replace("opts->ready =", "opts->ready |="),
            format!("{RAW}\nint consume(int x, Opt *p) {{ return x; }}"),
        ] {
            assert!(inputs(&raw).is_empty(), "{raw}");
        }
    }
}
