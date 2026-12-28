//! A writing dependency selects a candidate, never proof of runtime dispatch.
//! Prefer local call sites. Cross-file rows require a language-specific resolver.
use super::*;

pub(super) fn collect(
    cwd: &Path,
    revision: &str,
    outline: &Outline,
    item: &Article,
    raw: &str,
) -> Option<Value> {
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
    let local = outline_articles(outline)
        .filter(|a| {
            deps.contains(&a.key)
                && a.source.path == source.path
                && a.source.symbol != source.symbol
        })
        .take(4);
    let external = outline_articles(outline)
        .filter(|a| {
            deps.contains(&a.key)
                && a.source.path != source.path
                && a.source.symbol != source.symbol
        })
        .take(4);
    let ambiguous = lang == "c"
        && outline_articles(outline)
            .any(|a| a.source.symbol == source.symbol && a.source.path != source.path);
    for prior in local.chain(external) {
        let remote;
        let (text, ranges) = if prior.source.path == source.path {
            let Some(owner) = defining_site(&sites, &prior.source) else {
                continue;
            };
            let ranges = sites
                .iter()
                .filter(|s| {
                    owner.contains_call(s)
                        && !s.rust_receiver
                        && s.name == source.symbol
                        && prior.source.start <= s.start
                        && s.end <= prior.source.end
                })
                .take(8)
                .filter(|s| {
                    s.call_expression(raw)
                        .and_then(|expr| expr.strip_prefix(&source.symbol))
                        .is_some_and(|tail| tail.trim_start().starts_with('('))
                })
                .map(|s| (s.start, s.end))
                .collect::<Vec<_>>();
            (raw, ranges)
        } else {
            if ambiguous {
                continue;
            }
            let Some((file, ranges)) =
                argument_paths::scope::external_calls(cwd, revision, &prior.source, source)
            else {
                continue;
            };
            remote = file;
            (remote.as_str(), ranges)
        };
        if ranges.is_empty() {
            continue;
        }
        let Ok(Some(definition)) = covering_definition(text, &prior.source) else {
            continue;
        };
        for (start, end) in ranges {
            if !seen.insert((&prior.source.path, start, end)) {
                continue;
            }
            let span = Source {
                path: prior.source.path.clone(),
                symbol: prior.source.symbol.clone(),
                start,
                end,
                definition: Some(definition.clone()),
            };
            let Ok(code) = excerpt_from_text(text, &span) else {
                continue;
            };
            let mut row =
                json!({"article":prior.key,"source":span,"code":code,"callee":source.symbol});
            // Caller parameters and outgoing arguments may be in opposite orders.
            // Keep the declaration only when it belongs to the cited window.
            if lang == "c" && prior.source.start == definition.start {
                if let Some(mut signature) =
                    call_facts::signature(text, &prior.source.symbol, start, end - start + 1)
                {
                    signature.as_object_mut()?.remove("preceding_local");
                    if let Some(names) = signature["declaration"]
                        .as_str()
                        .and_then(|decl| call_claims::parameters(&prior.source.symbol, decl))
                    {
                        signature["parameters"] = json!(names);
                    }
                    row["caller_signature"] = signature;
                }
            }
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
        collect(
            Path::new("."),
            "",
            outline,
            &outline.parts[0].chapters[0].articles[1],
            raw,
        )
    }

    fn cross(caller: &str, body: &str, target: &str, definition: &str) -> Option<Value> {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(cwd.join(caller), body).unwrap();
        std::fs::write(cwd.join(target), definition).unwrap();
        git(cwd, &["add", "."]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(cwd.join(caller), "changed").unwrap();
        std::fs::write(cwd.join(target), "changed").unwrap();
        let mut outline = fixture();
        let articles = &mut outline.parts[0].chapters[0].articles;
        articles[0].source.path = caller.into();
        articles[0].source.end = body.lines().count();
        articles[1].source.path = target.into();
        collect(
            cwd,
            rev.trim(),
            &outline,
            &outline.parts[0].chapters[0].articles[1],
            definition,
        )
    }

    #[test]
    fn pinned_cross_file_direction_rejects_only_the_reversed_claim() {
        let body = "extern int gate(int);\nint run(void){\n return gate(2);\n}";
        let definition = "int gate(int n) { return n>1; }";
        let rows = cross("run.c", body, "gate.c", definition).unwrap();
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.source_path = "gate.c".into();
        m.start_line = 1;
        m.symbol = "gate".into();
        m.code = vec![definition.into()];
        m.prerequisite_calls = Some(Box::new(rows));
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        draft.notes = BTreeMap::from([(1, "比较参数，判断是否超过阈值".into())]);
        draft.recap = "现在可以看出，gate 调用 run 完成比较。".into();
        assert!(check_fields(&draft, &m).only_field("recap"));
        draft.recap = "现在可以看出，run 调用 gate 完成比较。".into();
        assert!(check_fields(&draft, &m).finish().is_ok());
    }

    #[test]
    fn c_external_calls_require_visible_compatible_linkage_and_direct_calls() {
        let check = |body: &str| cross("run.c", body, "gate.c", "int gate(int n) { return n>1; }");
        let body = "extern int gate(int);\nint run(void){\n gate(1);\n return gate(2);\n}";
        let rows = check(body).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[1]["source"]["path"], "run.c");
        assert_eq!(rows[1]["caller_signature"]["declaration"], "int run(void)");
        assert_eq!(rows[1]["code"], json!([" return gate(2);"]));
        for other in [
            body.replace("extern int gate(int);", ""),
            body.replace("extern int gate(int);", "extern int gate(int *);"),
            body.replace("extern int gate(int);", "static int gate(int);"),
            body.replace("run(void)", "run(int (*gate)(int))"),
            body.replace("gate(1);", "int (*gate)(int) = 0;"),
            body.replace("gate(1);", "gate(1,2);")
                .replace("gate(2);", "gate();"),
            body.replace("extern int gate(int);", "#define gate(n) (n)"),
        ] {
            assert!(check(&other).is_none(), "{other}");
        }
        assert!(cross("run.c", body, "gate.c", "static int gate(int n){return n;}").is_none());
    }

    #[test]
    fn rust_external_calls_require_the_pinned_child_not_a_receiver_or_bare_name() {
        let check = |body: &str| {
            cross(
                "lib.rs",
                body,
                "checks.rs",
                "pub fn gate(n:i32)->bool { n>1 }",
            )
        };
        let body = "mod checks;\nfn run()->bool { checks::gate(2) }";
        let rows = check(body).unwrap();
        assert_eq!(rows[0]["source"]["path"], "lib.rs");
        for bad in [
            "gate(2)",
            "other::gate(2)",
            "checks.gate(2)",
            "checks::gate(1,2)",
        ] {
            assert!(
                check(&body.replace("checks::gate(2)", bad)).is_none(),
                "{bad}"
            );
        }
        assert!(check(&body.replace("mod checks;", "")).is_none());
        assert!(cross("lib.rs", body, "checks.rs", "fn gate(n:i32)->bool { n>1 }").is_none());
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
