//! Static origins of C value arguments. Preserve the expression and its
//! position; do not evaluate a conversion, macro or callee.
use super::*;

fn parameter<'a>(param: Node<'_>, raw: &'a str) -> Option<(&'a str, bool)> {
    let id = param.child_by_field_name("declarator")?;
    if id.kind() != "identifier" {
        return None;
    }
    let ty = param.child_by_field_name("type")?;
    Some((
        &raw[id.byte_range()],
        matches!(&raw[ty.byte_range()], "bool" | "_Bool"),
    ))
}

pub(super) fn position(
    function: Node<'_>,
    raw: &str,
    name: &str,
    boolean: bool,
) -> Option<(usize, usize)> {
    let params = parameters(function)?;
    let index = params
        .iter()
        .position(|p| parameter(*p, raw) == Some((name, boolean)))?;
    Some((index, params.len()))
}

// Accept earlier by-value forwarding, but not a possible reassignment,
// shadow declaration, address escape or preprocessor branch.
pub(super) fn forwarded(
    function: Node<'_>,
    arg: Node<'_>,
    raw: &str,
    boolean: bool,
) -> Option<(usize, usize)> {
    if arg.kind() != "identifier" {
        return None;
    }
    let name = &raw[arg.byte_range()];
    let pos = position(function, raw, name, boolean)?;
    let body = function.child_by_field_name("body")?;
    if raw[body.start_byte()..arg.start_byte()].contains('#') {
        return None;
    }
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if node.start_byte() >= arg.start_byte() {
            continue;
        }
        if node.kind() == "identifier"
            && &raw[node.byte_range()] == name
            && node.parent()?.kind() != "argument_list"
        {
            return None;
        }
        pending.extend(children(node)?);
    }
    Some(pos)
}

pub(super) fn resolve(function: Node<'_>, arg: Node<'_>, raw: &str, boolean: bool) -> Option<Forward> {
    if let Some((index, arity)) = forwarded(function, arg, raw, boolean) {
        return Some(Forward::direct(&raw[arg.byte_range()], index, arity));
    }
    let copy = copies::trace(function, arg, raw, false)?;
    position(function, raw, &copy.name, boolean)?;
    Some(copy)
}

pub(super) struct Inputs {
    arity: usize,
    fields: Vec<(usize, String, bool)>,
    operands: BTreeSet<String>,
}

// Only request single-site evidence for parameters used as operands in
// the cited range. This records the incoming argument, never its value
// after intervening statements or implicit conversions.
fn operands(owner: Node<'_>, source: &Source, raw: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Some(body) = owner.child_by_field_name("body") else {
        return names;
    };
    let mut cursor = body.walk();
    for decl in body.named_children(&mut cursor) {
        if decl.kind() != "declaration"
            || decl.has_error()
            || decl.start_position().row + 1 < source.start
            || decl.end_position().row + 1 > source.end
        {
            continue;
        }
        let Some(value) = decl
            .child_by_field_name("declarator")
            .and_then(|d| d.child_by_field_name("value"))
            .and_then(ungroup)
            .filter(|n| n.kind() == "binary_expression")
        else {
            continue;
        };
        for side in ["left", "right"] {
            if let Some(id) = value
                .child_by_field_name(side)
                .and_then(ungroup)
                .filter(|n| n.kind() == "identifier")
            {
                names.insert(raw[id.byte_range()].to_owned());
            }
        }
    }
    names
}

fn ungroup(mut n: Node<'_>) -> Option<Node<'_>> {
    while n.kind() == "parenthesized_expression" {
        if n.named_child_count() != 1 {
            return None;
        }
        n = n.named_child(0)?;
    }
    Some(n)
}

pub(super) fn inputs(source: &Source, raw: &str) -> Option<Inputs> {
    if graph_language(&source.path).ok()? != "c" {
        return None;
    }
    let sites = symbols::index("c", raw).ok()?;
    let site = defining_site(&sites, source)?;
    let tree = return_facts::parse_c(raw)?;
    let owner = site.syntax_node(&tree)?;
    let params = parameters(owner)?;
    let mut fields: Vec<_> = params
        .iter()
        .enumerate()
        .filter_map(|(i, param)| {
            let (name, boolean) = parameter(*param, raw)?;
            Some((i, name.to_owned(), boolean))
        })
        .collect();
    // Keep existing boolean paths first when the evidence budget is tight.
    let operands = operands(owner, source, raw);
    fields.sort_by_key(|(_, name, boolean)| (!boolean, !operands.contains(name)));
    (!fields.is_empty()).then_some(Inputs {
        operands,
        arity: params.len(),
        fields,
    })
}

// A local initializer is evidence only for an ordinary declaration in the
// enclosing block with no intervening use, reassignment or address escape.
fn initializer<'a>(arg: Node<'_>, raw: &'a str) -> Option<(usize, &'a str)> {
    let name = &raw[arg.byte_range()];
    let mut stmt = arg;
    while stmt.parent()?.kind() != "compound_statement" {
        stmt = stmt.parent()?;
    }
    let mut prior = stmt.prev_named_sibling();
    while let Some(node) = prior {
        prior = node.prev_named_sibling();
        if node.kind() != "declaration" {
            continue;
        }
        let Some(decl) = node.child_by_field_name("declarator") else {
            continue;
        };
        if decl.kind() != "init_declarator" {
            continue;
        }
        let id = decl.child_by_field_name("declarator")?;
        if id.kind() != "identifier" || &raw[id.byte_range()] != name {
            continue;
        }
        let between = &raw[node.end_byte()..arg.start_byte()];
        if children(node)?.len() != 2
            || between.contains('#')
            || crate::learn_cite::contains_word(between, name)
        {
            return None;
        }
        let expr = decl.child_by_field_name("value")?;
        let text = &raw[expr.byte_range()];
        return (text.len() <= 100 && !text.contains(['\n', '#']))
            .then_some((expr.start_position().row + 1, text));
    }
    None
}

fn origin(
    file: &File,
    from: &Value,
    index: usize,
    arity: usize,
    boolean: bool,
) -> Option<(String, Value)> {
    let (function, arg) = file.call(from, index, arity)?;
    let raw = &file.text;
    let text = &raw[arg.byte_range()];
    if text.len() > 100 || text.contains(['\n', '#']) {
        return None;
    }
    let mut row =
        json!({"from":[from["caller"],from["line"],index+1,text],"from_path":from["path"]});
    if boolean {
        row["from"][3] = json!(text.parse::<bool>().ok()?);
    } else if arg.kind() == "identifier" {
        if let Some((i, _)) = forwarded(function, arg, raw, false) {
            row["parameter_position"] = json!(i + 1);
        } else if let Some((line, expr)) = initializer(arg, raw) {
            row["initializer"] = json!({"line":line,"expression":expr});
        }
    }
    let key = format!("{}:{}", text, row["initializer"]["expression"]);
    Some((key, row))
}

fn forwarded_origins(
    paths: &mut Paths<'_>,
    target: &str,
    via: &Value,
    index: usize,
    arity: usize,
    boolean: bool,
    hints: &[Value],
) -> Option<Vec<Value>> {
    let file = paths.caller(target, via)?;
    let (func, arg) = file.call(via, index, arity)?;
    let forward = resolve(func, arg, &file.text, boolean)?;
    let mut origins = BTreeMap::new();
    for from in hints
        .iter()
        .filter(|h| h["depth"] == 2 && h["callee"] == via["caller"])
    {
        let Some((key, mut row)) = paths
            .caller(via["path"].as_str()?, from)
            .and_then(|f| origin(f, from, forward.index, forward.arity, boolean))
        else {
            continue;
        };
        row["via"] = json!([via["caller"], via["line"], forward.name]);
        forward.annotate(&mut row);
        row["via_path"] = via["path"].clone();
        origins.entry(key).or_insert(row);
    }
    Some(origins.into_values().collect::<Vec<_>>())
}

pub(super) fn trace(
    paths: &mut Paths<'_>,
    source: &Source,
    inputs: Inputs,
    hints: &[Value],
) -> Option<Value> {
    let mut result: Option<Value> = None;
    let Inputs {
        arity,
        fields,
        operands,
    } = inputs;
    for (index, name, boolean) in fields {
        let calculation = !boolean && operands.contains(&name);
        let mut fallback = Vec::new();
        let budget = paths.remaining;
        let fit = |rows: &[Value]| {
            let fact = json!({"parameter":name,"position":index+1,"paths":rows});
            let candidate = if let Some(first) = &result {
                let mut both = first.clone();
                both["additional_inputs"] = json!([fact]);
                both
            } else {
                fact
            };
            (candidate.to_string().len() <= budget).then_some(candidate)
        };
        let mut selected = None;
        for via in hints
            .iter()
            .filter(|h| h["depth"] == 1 && h["callee"] == source.symbol)
        {
            let origins =
                forwarded_origins(paths, &source.path, via, index, arity, boolean, hints).unwrap_or_default();
            if origins.len() >= 2 {
                selected = fit(&origins);
                if selected.is_some() {
                    break;
                }
            } else if calculation && fallback.len() < 3 {
                // Preserve the more informative two-hop comparisons first.
                // A sole origin still identifies the source of a calculation.
                let row = origins.into_iter().next().or_else(|| {
                    let (_, mut row) = origin(paths.caller(&source.path, via)?, via, index, arity, false)?;
                    row["direct"] = json!(true);
                    Some(row)
                });
                if let Some(row) = row.filter(|r| !fallback.contains(r)) {
                    fallback.push(row);
                }
            }
        }
        if selected.is_none() {
            selected = (1..=fallback.len()).rev().find_map(|n| fit(&fallback[..n]));
        }
        if let Some(candidate) = selected {
            result = Some(candidate);
        }
        if result
            .as_ref()
            .is_some_and(|r| r["additional_inputs"].is_array())
        {
            break;
        }
    }
    let result = result?;
    paths.remaining -= result.to_string().len();
    Some(result)
}

#[test]
fn value_origins_keep_positions_and_drop_stale_initializers() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]).unwrap();
    let raw = "void sink(index_t slot, bool on) {}\nvoid relay(bool active, index_t id) { sink(id, active); }\nvoid large(int n) { index_t idx = convert(n); relay(false, idx); }\nvoid small(index_t bin) { relay(true, bin); }\nvoid changed(void) { int idx = 1; idx++; relay(false, idx); }\n";
    std::fs::write(cwd.join("paths.c"), raw).unwrap();
    git(cwd, &["add", "."]).unwrap();
    git(
        cwd,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.org",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
        ],
    )
    .unwrap();
    let rev = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    std::fs::write(cwd.join("paths.c"), "changed").unwrap();
    let mut paths = Paths::new(cwd, rev.trim());
    let source = Source {
        path: "paths.c".into(),
        symbol: "sink".into(),
        start: 1,
        end: 1,
        definition: None,
    };
    let mut hints = vec![
        json!({"path":"paths.c","depth":1,"caller":"relay","callee":"sink","callsite":"sink(id, active)","line":2}),
        json!({"path":"paths.c","depth":2,"caller":"large","callee":"relay","line":3}),
        json!({"path":"paths.c","depth":2,"caller":"small","callee":"relay","line":4}),
    ];
    let fact = paths.for_source(&source, raw, &hints).unwrap();
    assert_eq!(fact["parameter"], "on");
    let (mut md, mut html) = (String::new(), String::new());
    super::render(&fact, "sink", &mut md, &mut html);
    for page in [md, html] {
        assert_eq!(page.matches("参数传递示例").count(), 1);
        assert!(page.contains("传入 false"));
        assert!(page.contains("传入 true"));
        assert!(page.contains("第 3 行初始化为 convert(n)"));
        assert!(page.contains("传入 bin（调用者的第 1 个参数）"));
        assert!(page.contains("转发给 sink 的第 1 个参数 slot"));
    }
    let other = &fact["additional_inputs"][0];
    assert_eq!(other["parameter"], "slot");
    assert_eq!(other["position"], 1);
    let rows = other["paths"].as_array().unwrap();
    let large = rows.iter().find(|r| r["from"][0] == "large").unwrap();
    assert_eq!(large["from"], json!(["large", 3, 2, "idx"]));
    assert_eq!(
        large["initializer"],
        json!({"line":3,"expression":"convert(n)"})
    );
    assert_eq!(
        rows.iter().find(|r| r["from"][0] == "small").unwrap()["parameter_position"],
        1
    );
    hints[1]["caller"] = json!("changed");
    hints[1]["line"] = json!(5);
    let updated = Paths::new(cwd, rev.trim())
        .for_source(&source, raw, &hints)
        .unwrap();
    assert!(!updated.to_string().contains("initializer"));
}

#[test]
fn calculation_inputs_revalidate_direct_and_single_forwarded_sites() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]).unwrap();
    let raw = "void sink(int tag, int delta) {\n unsigned count = 8 - (delta);\n}\n";
    let calls = "void serve(int n) { sink(0, n - 2); }\nvoid relay(int n) { sink(1, n); }\nvoid entry(void) { int k = load(); relay(k); }\nvoid wrong(void) { sink(3); }\n";
    std::fs::write(cwd.join("sink.h"), raw).unwrap();
    std::fs::write(cwd.join("calls.c"), calls).unwrap();
    git(cwd, &["add", "."]).unwrap();
    let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
    std::fs::write(cwd.join("calls.c"), "stale").unwrap();
    let mut paths = Paths::new(cwd, rev.trim());
    let mut source = Source {
        path: "sink.h".into(),
        symbol: "sink".into(),
        start: 1,
        end: 3,
        definition: None,
    };
    let direct = json!({"path":"calls.c","depth":1,"caller":"serve","callee":"sink","callsite":"sink(0, n - 2)","line":1});
    let fact = paths
        .for_source(&source, raw, std::slice::from_ref(&direct))
        .unwrap();
    assert_eq!(fact["parameter"], "delta");
    assert_eq!(fact["paths"][0]["from"], json!(["serve", 1, 2, "n - 2"]));
    assert_eq!(fact["paths"][0]["direct"], true);
    let checkpoint = json!({"lesson":{"argument_paths":fact, "caller_hints":[direct]}}).to_string();
    let saved = reviewed_calls(Some(&checkpoint));
    let replay = Paths::new(cwd, rev.trim()).for_source(&source, raw, &saved["lesson"]);
    assert_eq!(replay.as_ref(), Some(&fact));
    let (mut md, mut html) = (String::new(), String::new());
    render(&fact, "sink", &mut md, &mut html);
    for page in [md, html] {
        assert!(page.contains("向 sink 的第 2 个参数 delta 传入 n - 2"));
        assert!(!page.contains("转发给"));
    }
    let hints = [
        json!({"path":"calls.c","depth":1,"caller":"relay","callee":"sink","callsite":"sink(1, n)","line":2}),
        json!({"path":"calls.c","depth":2,"caller":"entry","callee":"relay","line":3}),
    ];
    let fact = paths.for_source(&source, raw, &hints).unwrap();
    let row = &fact["paths"][0];
    assert_eq!(row["via"], json!(["relay", 2, "n"]));
    assert_eq!(row["initializer"]["expression"], "load()");
    let mut stale = direct.clone();
    stale["callsite"] = json!("sink(0, n + 2)");
    let wrong = json!({"path":"calls.c","depth":1,"caller":"wrong","callee":"sink","callsite":"sink(3)","line":4});
    assert!(paths.for_source(&source, raw, &[wrong, stale]).is_none());
    source.end = 1;
    assert!(paths.for_source(&source, raw, &[direct]).is_none());
}
