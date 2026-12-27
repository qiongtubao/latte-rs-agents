//! A writing dependency selects a candidate, never proof of runtime dispatch.
//! Expose only complete, unqualified call sites from the same pinned file.
use super::*;

pub(super) fn collect(outline: &Outline, item: &Article, raw: &str) -> Option<Value> {
    let source = &item.source;
    let deps = item.writing_dependencies();
    if deps.is_empty() || !identifier(&source.symbol) {
        return None;
    }
    let lang = graph_language(&source.path).ok()?;
    if !matches!(lang, "c" | "cpp" | "rust" | "go") {
        return None;
    }
    let sites = symbols::index(lang, raw).ok()?;
    let target = defining_site(&sites, source)?;
    if target.rust_receiver
        || sites.iter().any(|s| {
            s.kind == Kind::Definition
                && s.name == source.symbol
                && s.byte_end() != target.byte_end()
        })
    {
        return None;
    }
    let mut budget = 2048usize;
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for prior in outline_articles(outline)
        .filter(|a| {
            deps.contains(&a.key)
                && a.source.path == source.path
                && a.source.symbol != source.symbol
        })
        .take(4)
    {
        let Some(owner) = defining_site(&sites, &prior.source) else {
            continue;
        };
        for call in sites
            .iter()
            .filter(|s| {
                owner.contains_call(s)
                    && !s.rust_receiver
                    && s.name == source.symbol
                    && prior.source.start <= s.start
                    && s.end <= prior.source.end
            })
            .take(8)
        {
            let Some(expr) = call.call_expression(raw) else {
                continue;
            };
            if !expr
                .strip_prefix(&source.symbol)
                .is_some_and(|tail| tail.trim_start().starts_with('('))
                || !seen.insert((call.start, call.end))
            {
                continue;
            }
            let span = Source {
                path: source.path.clone(),
                symbol: prior.source.symbol.clone(),
                start: call.start,
                end: call.end,
                definition: Some(Definition {
                    start: owner.start,
                    end: owner.end,
                }),
            };
            let Ok(code) = excerpt_from_text(raw, &span) else {
                continue;
            };
            let row = json!({"article":prior.key,"source":span,"code":code,"callee":source.symbol});
            let Some(left) = budget.checked_sub(compact(&row).ok()?.len() + 1) else {
                continue;
            };
            budget = left;
            rows.push(row);
            if rows.len() == 4 {
                return Some(Value::Array(rows));
            }
        }
    }
    (!rows.is_empty()).then_some(Value::Array(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use article_findings::catalog;

    const RAW: &str =
        "bool gate(int n) { return n > 7; }\nint run() {\n return gate(\n  8) ? 0 : 1;\n}";
    fn fixture() -> Outline {
        serde_json::from_value(json!({"title":"条件","promise":"跟踪调用","parts":[{"title":"一","goal":"比较","chapters":[
            {"key":"ch","title":"判断","goal":"判断","articles":[
            {"key":"entry","title":"调用方","question":"入口如何调用","source":{"path":"lib.cpp","start":2,"end":5,"symbol":"run"}},
            {"key":"test","title":"判断","question":"条件何时成立","source":{"path":"lib.cpp","start":1,"end":1,"symbol":"gate"},"after":["entry"]}
        ]}]}]})).unwrap()
    }
    fn calls(outline: &Outline, raw: &str) -> Option<Value> {
        collect(outline, &outline.parts[0].chapters[0].articles[1], raw)
    }

    #[test]
    fn only_complete_direct_calls_in_writing_dependencies_are_citable() {
        let mut outline = fixture();
        let data = calls(&outline, RAW).unwrap();
        assert_eq!(data[0]["code"], json!([" return gate(", "  8) ? 0 : 1;"]));
        assert_eq!(data[0]["source"]["start"], 3);
        assert_eq!(data[0]["source"]["end"], 4);
        for other in [
            RAW.replace("return gate", "return obj.gate"),
            RAW.replace("return gate", "return other::gate"),
            RAW.replace("return gate", "return other"),
            format!("{RAW}\nbool gate(double x) {{return false;}}"),
        ] {
            assert!(calls(&outline, &other).is_none(), "{other}");
        }
        outline.parts[0].chapters[0].articles[0].source.end = 3;
        assert!(calls(&outline, RAW).is_none());
        let mut outline = fixture();
        outline.parts[0].chapters[0].articles[1].write_after = Some(vec![]);
        assert!(calls(&outline, RAW).is_none());
    }

    #[test]
    fn evidence_handles_bind_the_correct_fields_and_pinned_call_text() {
        let mat: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let rows = calls(&fixture(), RAW).unwrap();
        let cases = json!({"symbol":"gate","line":1,"parameters":["n"],"predictions":[
            {"arguments":[7],"expected":false},{"arguments":[8],"expected":true}
        ]});
        let facts = BTreeMap::from([
            ("prerequisite_calls", rows.clone()),
            ("boundary_cases", cases.clone()),
        ]);
        let contract = article_contract::ArticleContract::new(
            "book/ch/test",
            &mat,
            &facts,
            Default::default(),
            None,
        );
        let mut payload = json!({"revision":"abc","source_path":"lib.cpp","symbol":"gate","start_line":1,
            "prerequisite_calls":rows,"boundary_cases":cases,"article_contract":contract});
        let view = catalog::view(&payload);
        let id = view
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| **v == "prerequisite_calls[0]")
            .unwrap()
            .0;
        let boundary = view
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| **v == "boundary_cases")
            .unwrap()
            .0;
        let combined = format!("{id},{boundary}");
        assert!(catalog::bind(&payload, "introduction", &combined).is_some());
        assert!(catalog::bind(&payload, "notes.1", &combined).is_none());
        for target in ["example_reason", "explanation", "introduction", "recap"] {
            assert!(catalog::advisory_binding(&payload, target, id)
                .unwrap()
                .is_some());
        }
        for target in ["notes.1", "example_result", "example_input"] {
            assert!(catalog::advisory_binding(&payload, target, id).is_err());
        }
        payload["prerequisite_calls"][0]["code"][1] = json!("  9) ? 1 : 0;");
        assert!(catalog::advisory_binding(&payload, "example_reason", id).is_err());
    }
}
