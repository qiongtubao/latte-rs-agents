//! Bounded, straight-line copies of a parameter before a direct call.
//! No casts, writes, nested scopes, computed operands or address escapes.
use super::*;

pub(super) struct Forward {
    pub name: String,
    pub index: usize,
    pub arity: usize,
    copies: Vec<(usize, String)>,
}

impl Forward {
    pub(super) fn direct(name: &str, index: usize, arity: usize) -> Self {
        Self {
            name: name.into(),
            index,
            arity,
            copies: vec![],
        }
    }

    pub(super) fn annotate(&self, row: &mut Value) {
        if !self.copies.is_empty() {
            row["via_copies"] = json!(self.copies);
        }
    }
}

fn variable<'a>(node: Node<'_>, raw: &'a str, pointer: bool) -> Option<&'a str> {
    let id = if pointer {
        if node.kind() != "pointer_declarator" || children(node)?.len() != 1 {
            return None;
        }
        node.child_by_field_name("declarator")?
    } else {
        node
    };
    (id.kind() == "identifier").then(|| &raw[id.byte_range()])
}

// Require a prefix of plain declarations followed immediately by the call.
// Each initializer must read the preceding copy or the original parameter.
pub(super) fn trace(
    function: Node<'_>,
    arg: Node<'_>,
    raw: &str,
    pointer: bool,
) -> Option<Forward> {
    if arg.kind() != "identifier" {
        return None;
    }
    let body = function.child_by_field_name("body")?;
    let args = arg.parent()?;
    let call = args.parent()?;
    let stmt = call.parent()?;
    if args.kind() != "argument_list"
        || call.kind() != "call_expression"
        || call.child_by_field_name("function")?.kind() != "identifier"
        || !matches!(stmt.kind(), "expression_statement" | "return_statement")
        || stmt.parent()? != body
        || stmt.has_error()
        || children(args)?.iter().any(|a| {
            !matches!(
                a.kind(),
                "identifier" | "number_literal" | "true" | "false" | "null"
            )
        })
    {
        return None;
    }
    let params = parameters(function)?;
    let mut name = &raw[arg.byte_range()];
    let mut ty = None;
    let mut copies: Vec<(usize, String)> = vec![];
    let mut previous = stmt.prev_named_sibling();
    while let Some(node) = previous {
        previous = node.prev_named_sibling();
        if node.kind() == "comment" {
            continue;
        }
        if node.kind() != "declaration" || copies.len() >= 4 || children(node)?.len() != 2 {
            return None;
        }
        let declared = &raw[node.child_by_field_name("type")?.byte_range()];
        if ty.replace(declared).is_some_and(|t| t != declared) {
            return None;
        }
        let init = node.child_by_field_name("declarator")?;
        if init.kind() != "init_declarator"
            || variable(init.child_by_field_name("declarator")?, raw, pointer)? != name
            || copies.iter().any(|(_, n)| n == name)
        {
            return None;
        }
        let rhs = init.child_by_field_name("value")?;
        if rhs.kind() != "identifier" {
            return None;
        }
        copies.push((node.start_position().row + 1, name.to_owned()));
        name = &raw[rhs.byte_range()];
    }
    let ty = ty?;
    let mut index = None;
    for (i, p) in params.iter().enumerate() {
        let decl = p.child_by_field_name("declarator")?;
        if copies
            .iter()
            .any(|(_, n)| crate::learn_cite::contains_word(&raw[decl.byte_range()], n))
        {
            return None;
        }
        if variable(decl, raw, pointer) == Some(name) {
            if index.replace(i).is_some()
                || children(*p)?.len() != 2
                || &raw[p.child_by_field_name("type")?.byte_range()] != ty
            {
                return None;
            }
        }
    }
    copies.reverse();
    Some(Forward {
        name: name.into(),
        index: index?,
        arity: params.len(),
        copies,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_copies_keep_original_parameter_and_render_intermediate_names() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let leaf = "void consume(bool ready) {}\nvoid inspect(int *p) { if (p == NULL) return; }\n";
        let relay = "void relay(int id, bool enabled) {\n bool a = enabled;\n bool b = a;\n consume(b);\n}\nvoid wrap(int *input) {\n int *local = input;\n inspect(local);\n}";
        let outer = "void first(void) { relay(1, true); }\nvoid second(void) { relay(2, false); }\nvoid empty(void) { wrap(NULL); }";
        for (path, text) in [("leaf.c", leaf), ("relay.c", relay), ("outer.c", outer)] {
            std::fs::write(cwd.join(path), text).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(cwd.join("relay.c"), "unrelated").unwrap();
        let mut paths = Paths::new(cwd, rev.trim());
        let source = |symbol: &str, line| Source {
            path: "leaf.c".into(),
            symbol: symbol.into(),
            start: line,
            end: line,
            definition: None,
        };
        let hints = [
            json!({"depth":1,"path":"relay.c","line":4,"caller":"relay","callee":"consume","callsite":"consume(b)"}),
            json!({"depth":2,"path":"outer.c","line":1,"caller":"first","callee":"relay"}),
            json!({"depth":2,"path":"outer.c","line":2,"caller":"second","callee":"relay"}),
        ];
        let fact = paths
            .for_source(&source("consume", 1), leaf, &hints)
            .unwrap();
        assert_eq!(fact["paths"].as_array().unwrap().len(), 2);
        for row in fact["paths"].as_array().unwrap() {
            assert_eq!(row["via"], json!(["relay", 4, "enabled"]));
            assert_eq!(row["from"][2], 2);
            assert_eq!(row["via_copies"], json!([[2, "a"], [3, "b"]]));
        }
        let (mut md, mut html) = (String::new(), String::new());
        render(&fact, "consume", &mut md, &mut html);
        for page in [md, html] {
            assert!(page.contains("第 2 个参数 enabled"));
            assert!(page.contains("第 2 行复制到 a，第 3 行复制到 b"));
        }
        let hints = [
            json!({"depth":1,"path":"relay.c","line":8,"caller":"wrap","callee":"inspect","callsite":"inspect(local)"}),
            json!({"depth":2,"path":"outer.c","line":3,"caller":"empty","callee":"wrap"}),
        ];
        let fact = paths
            .for_source(&source("inspect", 2), leaf, &hints)
            .unwrap();
        let row = &fact["paths"][0];
        assert_eq!(row["via"], json!(["wrap", 8, "input"]));
        assert_eq!(row["via_copies"], json!([[7, "local"]]));
        assert_eq!(row["if_reached"], true);
    }

    #[test]
    fn reject_unsafe_or_unbounded_copies() {
        for prefix in [
            "bool tmp = !flag;",
            "int tmp = flag;",
            "bool tmp = (bool)flag;",
            "bool tmp = flag; tmp = false;",
            "bool tmp = flag; mutate(&tmp);",
            "bool tmp = flag; if (skip) return;",
            "bool a=flag,b=a; bool tmp=b;",
            "bool a=flag; bool b=a; bool c=b; bool d=c; bool tmp=d;",
            "bool tmp=tmp;",
            "static bool tmp=flag;",
            "#if CONFIG\nbool tmp=flag;\n#endif\n",
        ] {
            let raw = format!("void relay(bool flag) {{\n{prefix}\n consume(tmp); }}");
            let tree = return_facts::parse_c(&raw).unwrap();
            let func = return_facts::definition(&tree, &raw, "relay").unwrap();
            let start = raw.rfind("tmp").unwrap();
            let arg = func.descendant_for_byte_range(start, start + 3).unwrap();
            assert!(forwarded_parameter(func, arg, &raw).is_none(), "{prefix}");
        }
    }
}
