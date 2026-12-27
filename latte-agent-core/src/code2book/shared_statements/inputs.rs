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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    dot: bool,
    field: String,
    value: bool,
}

impl Input {
    pub(super) fn note(&self, line: usize, callee: &str) -> String {
        format!(
            "{} 第 {} 行写入 {}{}{} = {}，第 {line} 行调用 {callee} 时，实参 {} 对应第 {} 个形参 {}。该值仅描述此调用点。",
            self.caller,
            self.write_line,
            self.actual,
            if self.dot { "." } else { "->" },
            self.field,
            self.value,
            self.actual,
            self.position,
            self.parameter
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Syntax {
    C,
    Rust,
    Go,
}

fn single(node: Node<'_>) -> Option<Node<'_>> {
    let children = argument_paths::children(node)?;
    (children.len() == 1).then(|| children[0])
}

pub(in crate::code2book) fn supports(path: &str) -> bool {
    Syntax::for_path(path).is_some()
}

impl Syntax {
    fn for_path(path: &str) -> Option<Self> {
        match graph_language(path).ok()? {
            "c" => Some(Self::C),
            "rust" => Some(Self::Rust),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    fn parameters(self, function: Node<'_>) -> Option<Vec<Node<'_>>> {
        let kind = match self {
            Self::C => return argument_paths::parameters(function),
            Self::Rust if function.kind() == "function_item" => "parameter",
            Self::Go if function.kind() == "function_declaration" => "parameter_declaration",
            _ => return None,
        };
        // Exclude methods, nested functions and grouped Go parameters,
        // which would invalidate positional matching.
        if function.parent()?.kind() != "source_file" || function.has_error() {
            return None;
        }
        let params = argument_paths::children(function.child_by_field_name("parameters")?)?;
        params
            .iter()
            .all(|p| p.kind() == kind && p.named_child_count() == 2)
            .then_some(params)
    }

    fn name(self, p: Node<'_>, raw: &str) -> Option<String> {
        let key = match self {
            Self::C => return argument_paths::pointer_name(p, raw),
            Self::Go if p.child_by_field_name("type")?.kind() == "pointer_type" => "name",
            Self::Rust if p.child_by_field_name("type")?.kind() == "reference_type" => "pattern",
            _ => return None,
        };
        let name = p.child_by_field_name(key)?;
        (name.kind() == "identifier").then(|| raw[name.byte_range()].to_owned())
    }

    fn member<'a>(self, n: Node<'_>, raw: &'a str) -> Option<(&'a str, &'a str)> {
        let key = match (self, n.kind()) {
            (Self::C, "field_expression")
                if &raw[n.child_by_field_name("operator")?.byte_range()] == "->" =>
            {
                "argument"
            }
            (Self::Go, "selector_expression") => "operand",
            (Self::Rust, "field_expression") => "value",
            _ => return None,
        };
        let base = n.child_by_field_name(key)?;
        let field = n.child_by_field_name("field")?;
        (base.kind() == "identifier").then(|| (&raw[base.byte_range()], &raw[field.byte_range()]))
    }

    fn statement(self, call: Node<'_>) -> Option<Node<'_>> {
        let parent = call.parent()?;
        let (stmt, block) = match (self, parent.kind()) {
            (Self::C, "return_statement" | "expression_statement") => {
                (parent, "compound_statement")
            }
            (Self::Go, "expression_list")
                if single(parent)? == call && parent.parent()?.kind() == "return_statement" =>
            {
                (parent.parent()?, "statement_list")
            }
            (Self::Go, "expression_statement") => (parent, "statement_list"),
            (Self::Rust, "block") => (call, "block"),
            (Self::Rust, "expression_statement") => (parent, "block"),
            (Self::Rust, "return_expression")
                if parent.parent()?.kind() == "expression_statement" =>
            {
                (parent.parent()?, "block")
            }
            _ => return None,
        };
        (stmt.parent()?.kind() == block && !stmt.has_error()).then_some(stmt)
    }
}

fn binding(
    syntax: Syntax,
    call: Node<'_>,
    params: &[Node<'_>],
    raw: &str,
    owner: &Article,
) -> Option<Input> {
    let text = |n: Node<'_>| &raw[n.byte_range()];
    let stmt = syntax.statement(call)?;
    if call.child_by_field_name("function")?.kind() != "identifier" {
        return None;
    }
    let mut previous = stmt.prev_named_sibling()?;
    while previous.kind() == "comment" {
        previous = previous.prev_named_sibling()?;
    }
    if previous.has_error()
        || previous.start_position().row + 1 < owner.source.start
        || previous.end_position().row >= stmt.start_position().row
    {
        return None;
    }
    let (lhs, rhs) = match (syntax, previous.kind()) {
        (Syntax::Go, "assignment_statement")
            if text(previous.child_by_field_name("operator")?) == "=" =>
        {
            (
                single(previous.child_by_field_name("left")?)?,
                single(previous.child_by_field_name("right")?)?,
            )
        }
        (Syntax::Rust | Syntax::C, "expression_statement") => {
            let expr = single(previous)?;
            if expr.kind() != "assignment_expression"
                || (syntax == Syntax::C && text(expr.child_by_field_name("operator")?) != "=")
            {
                return None;
            }
            (
                expr.child_by_field_name("left")?,
                expr.child_by_field_name("right")?,
            )
        }
        _ => return None,
    };
    let (actual, field) = syntax.member(lhs, raw)?;
    if !identifier(actual) || !identifier(field) {
        return None;
    }
    let value = match text(rhs) {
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
    let parameter = syntax.name(params[index], raw)?;
    // A name that denotes a different argument on the other side of
    // the call would make an unqualified field reference ambiguous.
    if !identifier(&parameter)
        || args
            .iter()
            .enumerate()
            .any(|(i, a)| i != index && text(*a) == parameter)
        || params
            .iter()
            .enumerate()
            .any(|(i, p)| i != index && syntax.name(*p, raw).as_deref() == Some(actual))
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
        dot: syntax != Syntax::C,
        field: field.into(),
        value,
    })
}

// A text search would also match comments, string literals, or a suffix of
// another field name. Visit just the part of the parsed function in this lesson.
fn fields(
    syntax: Syntax,
    function: Node<'_>,
    source: &Source,
    raw: &str,
) -> BTreeSet<(String, String)> {
    let mut found = BTreeSet::new();
    let mut pending = vec![function];
    while let Some(n) = pending.pop() {
        if n.start_position().row >= source.end || n.end_position().row + 1 < source.start {
            continue;
        }
        if n != function
            && matches!(
                n.kind(),
                "function_definition" | "function_item" | "func_literal" | "closure_expression"
            )
        {
            continue;
        }
        if n.start_position().row + 1 >= source.start
            && n.end_position().row < source.end
            && !n.has_error()
        {
            if let Some((base, field)) = syntax.member(n, raw) {
                found.insert((base.into(), field.into()));
            }
        }
        let mut cursor = n.walk();
        pending.extend(n.named_children(&mut cursor));
    }
    found
}

// Skip possible local bindings, including callback parameters and shadowed
// variables. For these languages only accept names used in one syntax role.
fn unambiguous(root: Node<'_>, name: &str, raw: &str, kind: &str, field: &str) -> bool {
    if root.has_error() {
        return false;
    }
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.kind() == "identifier"
            && &raw[node.byte_range()] == name
            && !node
                .parent()
                .is_some_and(|p| p.kind() == kind && p.child_by_field_name(field) == Some(node))
        {
            return false;
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    true
}

// Restrict the evidence to approved caller ranges in this pinned file,
// and to a single definition. A direct spelling can still be shadowed.
pub(in crate::code2book) fn collect(
    outline: &Outline,
    article: &Article,
    raw: &str,
    sites: &[symbols::Site],
    tree: &tree_sitter::Tree,
) -> BTreeMap<usize, Input> {
    let mut result = BTreeMap::new();
    let source = &article.source;
    let Some(syntax) = Syntax::for_path(&source.path) else {
        return result;
    };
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
    let fields = fields(syntax, function, source, raw);
    if fields.is_empty() {
        return result;
    }
    let Some(params) = syntax.parameters(function) else {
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
            .and_then(|call| binding(syntax, call, &params, raw, owner))
        else {
            continue;
        };
        if syntax != Syntax::C {
            let Some(caller) =
                defining_site(sites, &owner.source).and_then(|s| s.syntax_node(tree))
            else {
                continue;
            };
            let (kind, field) = if syntax == Syntax::Go {
                ("selector_expression", "operand")
            } else {
                ("field_expression", "value")
            };
            let Some(body) = function.child_by_field_name("body") else {
                continue;
            };
            if !unambiguous(caller, &source.symbol, raw, "call_expression", "function")
                || !unambiguous(body, &input.parameter, raw, kind, field)
            {
                continue;
            }
        }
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
        r"([A-Za-z_][A-Za-z_0-9]*)\s*(?:->|→|\.)\s*([A-Za-z_][A-Za-z_0-9]*)\s*(?:为|=)\s*(true|false|真|假)$"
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
    const RAW: &str = "int consume(int tag, Opt *mode) {\n return mode->ready;\n}\nint send(Opt *opts, int tag) {\n if (tag) {\n  opts->ready = false;\n  return consume(tag, opts);\n }\n opts->ready = true;\n return consume(tag, opts);\n}";
    fn inputs(raw: &str) -> BTreeMap<usize, Input> {
        project("lib.c", raw)
    }

    fn project(path: &str, raw: &str) -> BTreeMap<usize, Input> {
        let row = |name: &str, start, end| {
            json!({"key":name,"title":"入口","question":"调用条件是什么？",
            "source":{"path":path,"symbol":name,"start":start,"end":end}})
        };
        let outline:Outline=serde_json::from_value(json!({"title":"书","promise":"目标","parts":[{"title":"编","goal":"目标",
            "chapters":[{"key":"sample","title":"章","goal":"目标","articles":[row("consume",1,3),row("send",4,11)]}]}]})).unwrap();
        let article = outline_articles(&outline).next().unwrap();
        let (sites, tree) = parse(path, raw).unwrap();
        collect(&outline, article, raw, &sites, &tree)
    }

    #[test]
    fn direct_calls_in_rust_and_go() {
        let rust = "fn consume(tag: i32, mode: &Opt) -> bool {\n mode.ready\n}\nfn send(opts: &mut Opt, tag: i32) -> bool {\n if tag > 0 {\n  opts.ready = false;\n  return consume(tag, opts);\n }\n opts.ready = true;\n consume(tag, opts)\n}";
        let go = "package demo; func consume(tag int, mode *Opt) bool {\n return mode.ready\n}\nfunc send(opts *Opt, tag int) bool {\n if tag > 0 {\n  opts.ready = false\n  return consume(tag, opts)\n }\n opts.ready = true\n return consume(tag, opts)\n}";
        for (path, raw) in [("lib.rs", rust), ("lib.go", go)] {
            let entries = project(path, raw);
            assert_eq!(entries.len(), 2, "{path} {entries:?}");
            assert!(
                entries[&7]
                    .note(7, "consume")
                    .contains("opts.ready = false")
            );
            assert!(entries[&10].value);
            let fixture = article_repair::tests::fixture();
            let mut m: Material = decode(&fixture["material"]).unwrap();
            m.symbol = "consume".into();
            m.source_path = path.into();
            m.entry_writes = entries;
            assert!(conflict(&m, "第 7 行调用 consume 时 mode.ready 为真。").is_some());
            assert!(conflict(&m, "第 10 行调用 consume 时 mode.ready 为真。").is_none());
            let shadow = if path == "lib.rs" {
                "let consume = other; if tag"
            } else {
                "consume := other; if tag"
            };
            assert!(project(path, &raw.replace("if tag", shadow)).is_empty());
            for bad in [
                "other.consume(tag, opts)",
                "consume(tag, mutate(opts))",
                "consume(opts, opts)",
            ] {
                assert!(project(path, &raw.replace("consume(tag, opts)", bad)).is_empty());
            }
        }
        assert!(
            project(
                "lib.go",
                &go.replace("tag int, mode *Opt", "tag, mode *Opt")
            )
            .is_empty()
        );
        assert!(project("lib.rs", &rust.replace("mode: &Opt", "mode: Opt")).is_empty());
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
