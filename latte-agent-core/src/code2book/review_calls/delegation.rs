//! Syntactic return edges, not a claim about which branch executes or
//! which downstream implementation performs an operation.
use super::*;
use argument_paths::children;
use tree_sitter::Node;

pub(super) fn returned_call<'a>(stmt: Node<'a>, text: &'a str) -> Option<(&'a str, Vec<Node<'a>>)> {
    if stmt.kind() != "return_statement" {
        return None;
    }
    let parts = children(stmt)?;
    let [expr] = parts.as_slice() else {
        return None;
    };
    if expr.kind() != "call_expression" {
        return None;
    }
    let name = expr.child_by_field_name("function")?;
    if name.kind() != "identifier" {
        return None;
    }
    Some((
        &text[name.byte_range()],
        children(expr.child_by_field_name("arguments")?)?,
    ))
}

pub(super) fn derive(
    source: &Source,
    rows: &[String],
    line: usize,
    def: &SupportingEvidence,
) -> Option<Value> {
    let target = &def.source;
    if graph_language(&source.path).ok()? != "c" || graph_language(&target.path).ok()? != "c" {
        return None;
    }
    // Parse only a complete return beginning at the verified call site.
    let tail = rows.get(line.checked_sub(source.start)?..)?;
    if !tail.first()?.trim_start().starts_with("return") {
        return None;
    }
    let end = tail.iter().position(|row| row.contains(';'))?;
    let snippet = format!("void caller() {{\n{}\n}}", tail[..=end].join("\n"));
    let tree = return_facts::parse_c(&snippet)?;
    let caller = return_facts::definition(&tree, &snippet, "caller")?;
    let statements = children(caller.child_by_field_name("body")?)?;
    let [stmt] = statements.as_slice() else {
        return None;
    };
    let (name, actuals) = returned_call(*stmt, &snippet)?;
    if name != target.symbol {
        return None;
    }
    let text = def.code.join("\n");
    let tree = return_facts::parse_c(&text)?;
    let function = return_facts::definition(&tree, &text, name)?;
    if argument_paths::parameters(function)?.len() != actuals.len() {
        return None;
    }
    let mut stack = vec![function.child_by_field_name("body")?];
    let mut edges = vec![];
    while let Some(node) = stack.pop() {
        if node.kind() == "function_definition" {
            return None;
        }
        if node.kind() != "return_statement" {
            stack.extend(children(node)?.into_iter().rev());
            continue;
        }
        let Some((downstream, args)) = returned_call(node, &text) else {
            continue;
        };
        let mut forwarded = vec![];
        for (index, arg) in args.into_iter().enumerate() {
            let Some((pos, parameter)) = argument_paths::forwarded_parameter(function, arg, &text) else {
                continue;
            };
            let actual = actuals.get(pos)?;
            if actual.kind() != "identifier" {
                continue;
            }
            let mut edge = json!({"caller_arg":pos+1,"actual":&snippet[actual.byte_range()],
                "parameter":parameter,"downstream_arg":index+1});
            let passed = &text[arg.byte_range()];
            if passed != parameter {
                edge["downstream_actual"] = json!(passed);
            }
            forwarded.push(edge);
        }
        if !forwarded.is_empty() {
            edges.push(
                json!({"return_line":target.start.checked_add(node.start_position().row)?,
                "callee":downstream,"forwarded":forwarded}),
            );
        }
    }
    (!edges.is_empty()).then(|| {
        json!({"caller":source.symbol,"return_line":line,
        "callee":name,"downstream_returns":edges})
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(body: &str) -> (Source, Vec<String>, SupportingEvidence) {
        let caller = Source {
            path: "a.c".into(),
            symbol: "allocate".into(),
            start: 20,
            end: 21,
            definition: None,
        };
        let rows = vec!["return route(ctx,".into(), "    clear);".into()];
        let code: Vec<String> = format!("void *route(void *p, bool reset) {{\n{body}\n}}")
            .lines()
            .map(str::to_owned)
            .collect();
        let def = SupportingEvidence {
            source: Source {
                path: "b.c".into(),
                symbol: "route".into(),
                start: 50,
                end: 49 + code.len(),
                definition: None,
            },
            code,
        };
        (caller, rows, def)
    }
    #[test]
    fn caller_and_downstream_positions_are_separate_and_budgeted() {
        let (source, rows, def) = fixture(
            "if (!p) return NULL;\nif (small(p)) return fast(reset,p);\nreturn slow(p,reset);",
        );
        let facts = derive(&source, &rows, 20, &def).unwrap();
        let edges = &facts["downstream_returns"];
        assert_eq!(edges.as_array().unwrap().len(), 2);
        assert_eq!(
            edges[0],
            json!({"return_line":52,"callee":"fast","forwarded":[{"caller_arg":2,"actual":"clear","parameter":"reset","downstream_arg":1}]})
        );
        assert_eq!(edges[1]["forwarded"][0]["downstream_arg"], 2);
        let mut supplement = Supplement::default();
        supplement.add(Entry {
            via: source.symbol,
            call_path: source.path,
            call_line: 20,
            definition: def,
            delegation: Some(facts),
        });
        assert!(supplement.prompt().unwrap().contains("return_delegation"));
        supplement.0[0].delegation = Some(json!("x".repeat(LIMIT)));
        let prompt = supplement.prompt().unwrap();
        assert!(!prompt.contains("return_delegation"));
        assert!(prompt.contains("return slow(p,reset)"));
    }

    #[test]
    fn copied_argument_keeps_formal_and_downstream_names_separate() {
        let (source, rows, def) = fixture("bool local = reset; return slow(local,p);");
        let facts = derive(&source, &rows, 20, &def).unwrap();
        assert_eq!(facts["downstream_returns"][0]["forwarded"], json!([{
            "caller_arg":2,"actual":"clear","parameter":"reset",
            "downstream_arg":1,"downstream_actual":"local"
        }]));
    }

    #[test]
    fn no_inference_across_mutation_shadowing_or_indirect_results() {
        for body in [
            "reset=false; return slow(p,reset);",
            "{bool reset=true; return slow(p,reset);}",
            "return slow(p,!reset);",
            "return (*fn)(reset);",
            "return NULL;",
        ] {
            let (source, rows, def) = fixture(body);
            assert!(derive(&source, &rows, 20, &def).is_none(), "{body}");
        }
        let (source, mut rows, def) = fixture("return slow(p,reset);");
        rows[0] = "return another(ctx,".into();
        assert!(derive(&source, &rows, 20, &def).is_none());
    }
}
