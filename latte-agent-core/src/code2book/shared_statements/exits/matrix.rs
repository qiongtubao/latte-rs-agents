//! Read-only projection. A token match in an observation does not establish reachability.
use super::*;

fn mentions(text: &str, token: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|s| s == token)
}

fn inspect(a: &Article, raw: &str, function: Node<'_>) -> Option<Value> {
    let body = function.child_by_field_name("body")?;
    if body.has_error() {
        return None;
    }
    let mut rows = vec![];
    let main = a.coverage.as_ref();
    let contrast = main.and_then(|m| m.contrast.as_ref());
    let mut add = |line: usize, test: String, action: String, token: &str| {
        rows.push(
            json!({"line":line,"test":test,"action":action,"token":token,
            "main":main.is_some_and(|m| mentions(&m.observe,token)),
            "contrast":contrast.is_some_and(|m| mentions(&m.observe,token))}),
        );
    };
    for stmt in children(body)? {
        if let Some(g) = abort_guard(stmt, raw, a) {
            add(
                g.line,
                format!("{} 下 {} 为真", g.label, g.test),
                "abort()".into(),
                "abort",
            );
            continue;
        }
        if line(stmt) < a.source.start || stmt.end_position().row >= a.source.end {
            continue;
        }
        let (test, exit) = if let Some(test) = condition(stmt, raw) {
            let Some(exit) = stmt
                .child_by_field_name("consequence")
                .and_then(only_statement)
            else {
                continue;
            };
            (format!("{test} 为真"), exit)
        } else {
            ("到达此行".into(), stmt)
        };
        if !matches!(exit.kind(), "return_statement" | "goto_statement") {
            continue;
        }
        let Some(arg) = exit.named_child(0) else {
            continue;
        };
        let token = match arg.kind() {
            "identifier" | "statement_identifier" | "null" => &raw[arg.byte_range()],
            _ => {
                let Some(id) = name(arg, raw) else { continue };
                id
            }
        };
        let action = match exit.kind() {
            "goto_statement" => format!("goto {token}"),
            _ if arg.kind() == "call_expression" => format!("return {token}(…)"),
            _ => format!("return {token}"),
        };
        add(line(exit), test, action, token);
    }
    let mut warnings = vec![];
    let rules = short_circuit::rules(a, raw, function);
    for (label, c, o) in main
        .map(|m| ("主例", &m.condition, &m.observe))
        .into_iter()
        .chain(contrast.map(|m| ("对照", &m.condition, &m.observe)))
    {
        for (slot, text) in [("条件", c), ("观察", o)] {
            if let Some(reason) = short_circuit::conflict(&rules, text) {
                warnings.push(format!("{label}{slot}：{reason}"));
            }
        }
        if let Some(reason) = experiment_inputs::conflict(label, c, o) {
            warnings.push(format!("{label}观察：{reason}"));
        }
        if let Some(reason) = missing_guard(a, raw, c, o) {
            warnings.push(format!("{label}：{reason}"));
        }
    }
    Some(json!({"rows":rows,"short_circuit":rules,"warnings":warnings,"supplement":third_path(body,raw,&a.source)}))
}

pub fn book_branch_report(cwd: &Path, id: &str) -> Result<Value, String> {
    let book = snapshot(cwd, id)?;
    let mut files = BTreeMap::<&str, Vec<&Article>>::new();
    for a in outline_articles(&book.outline) {
        if graph_language(&a.source.path) == Ok("c") {
            files.entry(&a.source.path).or_default().push(a);
        }
    }
    let mut traces = BTreeMap::new();
    let mut reports = BTreeMap::new();
    for (path, articles) in files {
        let Ok(raw) = pinned_source_text(cwd, &book.revision, path, MAX_TARGET_SOURCE_BYTES) else {
            continue;
        };
        let Some((sites, tree)) = parse(path, &raw) else {
            continue;
        };
        for a in articles {
            let Some(f) = defining_site(&sites, &a.source).and_then(|s| s.syntax_node(&tree))
            else {
                continue;
            };
            if let Some(trace) = trace::collect(a, &raw, f) {
                traces.insert(&a.key, trace);
            }
            if let Some(report) = inspect(a, &raw, f) {
                reports.insert(&a.key, report);
            }
        }
    }
    let articles = outline_articles(&book.outline).map(|a| {
        let mut supplements = Vec::new();
        if a.topic.as_ref().is_some_and(|t| t.gap.is_some()) {
            for source in book.review_sources_for(&a.key).take(6) {
                if let Ok(code) = excerpt(cwd, &book.revision, source) {
                    let text = code.iter().enumerate()
                        .map(|(i, s)| format!("{}  {}", source.start + i, s))
                        .collect::<Vec<_>>().join("\n");
                    if text.len() <= 8192 {
                        supplements.push(json!({"symbol":source.symbol,"path":source.path,"code":text}));
                    }
                }
            }
        }
        json!({"key":a.key,"title":a.title,"path":a.source.path,"report":reports.get(&a.key),
               "trace":traces.get(&a.key),"supplements":supplements})
    }).collect::<Vec<_>>();
    Ok(json!({"revision":book.revision,"articles":articles,"paths":reading_paths::collect(cwd, &book),
        "consistency":crate::code2book::consistency::scan(&book.outline)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_only_includes_complete_named_calls_in_the_selected_window() {
        let raw = "int run(int x) {\n before();\n /* fake() */ p->method(x); real(x);\n return later(\n x);\n}";
        let mut a: Article = decode(&json!({"key":"x","title":"x","question":"x",
            "source":{"path":"alloc.c","symbol":"run","start":3,"end":4},
            "topic":{"question":"测试？","gap":"还缺什么？","aside":false}}).to_string()).unwrap();
        let (sites, tree) = parse("alloc.c", raw).unwrap();
        let f = defining_site(&sites, &a.source).unwrap().syntax_node(&tree).unwrap();
        let trace = trace::collect(&a, raw, f).unwrap();
        assert_eq!(trace["calls"], json!([{"symbol":"real","line":3}]));
        assert_eq!(trace["excerpt"], "3   /* fake() */ p->method(x); real(x);\n4   return later(");
        a.topic = None;
        assert!(trace::collect(&a, raw, f).unwrap()["excerpt"].is_null());
    }

    #[test]
    fn distinguishes_token_mentions_and_respects_excerpt() {
        let raw="void *allocate(int a) {\n if (bad(a)) return NULL;\n if (a) return aligned(a);\n return plain(a);\n}";
        let mut a: Article = decode(
            &json!({"key":"x","title":"x","question":"x",
          "source":{"path":"alloc.c","symbol":"allocate","start":1,"end":5},
          "coverage":{"condition":"a","observe":"调用 aligned 和 plain_other","stages":[],
          "contrast":{"condition":"bad","observe":"返回 NULL"}}})
            .to_string(),
        )
        .unwrap();
        let (sites, tree) = parse("alloc.c", raw).unwrap();
        let f = defining_site(&sites, &a.source)
            .unwrap()
            .syntax_node(&tree)
            .unwrap();
        let report = inspect(&a, raw, f).unwrap();
        assert_eq!(report["rows"][0]["contrast"], true);
        assert_eq!(report["rows"][1]["main"], true);
        assert_eq!(report["rows"][2]["main"], false);
        assert!(report["supplement"].as_str().unwrap().contains("plain"));
        a.source.end = 3;
        let short = inspect(&a, raw, f).unwrap();
        assert_eq!(short["rows"].as_array().unwrap().len(), 2);
        assert!(short["supplement"].is_null());
    }
}
