//! Select a concrete input only when the approved prerequisite is a proven
//! return chain from the C entry point. The comparison evaluator still has to
//! prove the selected path and output independently.
use super::*;

pub(super) struct Trace {
    pub line: usize,
    pub via: Vec<String>,
    // From the lesson back to main. Local-only receipts predate this field.
    pub sites: Vec<Source>,
}

pub(super) fn select(
    cwd: &Path,
    book: &Book,
    lesson: &Article,
    m: &Material,
    local: &str,
    paths: &mut argument_paths::Paths,
) -> Option<(Vec<i64>, Trace)> {
    let plan = m.coverage.as_ref()?;
    if m.experiment.is_some()
        || plan.stages != ["state"]
        || plan.expected.is_some()
        || plan.contrast.is_some()
        || [&m.title, &m.question, &plan.condition].iter().any(|text| {
            text.contains(['(', '=', '<', '>', '≤', '≥', '≠'])
                || text.bytes().any(|b| b.is_ascii_digit())
                || ["大于", "小于", "等于", "不超过", "至少", "至多"]
                    .iter()
                    .any(|word| text.contains(word))
        })
    {
        return None;
    }
    let rows = m.prerequisite_calls.as_deref()?.as_array()?;
    // The prompt contains only a bounded sample. Check the approved graph for
    // competing entry points before trying any of the sampled call sites.
    let routes = entry_routes(&book.outline, lesson)?;
    // Check the proven path independently of dependency order even when the
    // pinned file cache is close to its limit.
    let mut selected = None;
    for route in routes {
        let first = route.first()?;
        let mut candidates = rows
            .iter()
            .filter(|row| row["article"] == first.key && row["callee"] == m.symbol);
        let Some(row) = candidates.next() else {
            continue;
        };
        if candidates.next().is_some() {
            return None;
        }
        let source: Source = serde_json::from_value(row["source"].clone()).ok()?;
        let Some(proof) = verify_route(cwd, book, &lesson.source, m, local, paths, &source, &route)
        else {
            continue;
        };
        if selected.replace(proof).is_some() {
            return None;
        }
    }
    let proof = selected?;
    // Never substitute main's input for a lesson explicitly about a different caller.
    for caller in
        outline_articles(&book.outline).filter(|a| lesson.writing_dependencies().contains(&a.key))
    {
        let name = &caller.source.symbol;
        if name != "main"
            && !proof.1.via.contains(name)
            && [&m.title, &m.question, &plan.condition]
                .iter()
                .any(|text| crate::learn_cite::contains_word(text, name))
        {
            return None;
        }
    }
    Some(proof)
}

fn entry_routes<'a>(outline: &'a Outline, lesson: &'a Article) -> Option<Vec<Vec<&'a Article>>> {
    let mut lookup = BTreeMap::new();
    for a in outline_articles(outline) {
        if lookup.insert(&a.key, a).is_some() {
            return None;
        }
    }
    let mut pending = vec![(lesson, Vec::<&Article>::new())];
    let mut routes = Vec::new();
    let mut entry = None;
    // Bound the entire search, not just each branch. Exhaustion cannot prove uniqueness.
    let mut budget = 64usize;
    while let Some((current, path)) = pending.pop() {
        for key in current.writing_dependencies() {
            budget = budget.checked_sub(1)?;
            let prior = *lookup.get(key)?;
            if prior.key == lesson.key || path.iter().any(|a| a.key == prior.key) {
                return None;
            }
            let mut next = path.clone();
            next.push(prior);
            if prior.source.symbol == "main" {
                if entry
                    .replace(&prior.source.path)
                    .is_some_and(|p| p != &prior.source.path)
                {
                    return None;
                }
                routes.push(next);
            } else if !prior.writing_dependencies().is_empty() {
                if next.len() > MAX_FORWARDERS {
                    return None;
                }
                pending.push((prior, next));
            }
        }
    }
    routes.sort_by(|a, b| a.iter().map(|x| &x.key).cmp(b.iter().map(|x| &x.key)));
    Some(routes)
}

fn verify_route(
    cwd: &Path,
    book: &Book,
    lesson: &Source,
    m: &Material,
    local: &str,
    paths: &mut argument_paths::Paths,
    source: &Source,
    route: &[&Article],
) -> Option<(Vec<i64>, Trace)> {
    let mut target = lesson;
    let mut trace = Vec::new();
    let mut via = Vec::new();
    let mut maps: Vec<Vec<usize>> = Vec::new();
    let mut seen = BTreeSet::from([target.symbol.as_str()]);
    for article in route {
        let src = &article.source;
        let name = src.symbol.as_str();
        if !seen.insert(name) || (via.is_empty() && src.path != source.path) {
            return None;
        }
        let remote;
        let raw = if src.path == lesson.path {
            local
        } else {
            if graph_language(&src.path).ok()? != "c" {
                return None;
            }
            remote = source_text(cwd, &book.revision, &src.path).ok()?;
            &remote
        };
        let tree = return_facts::parse_c(raw)?;
        let sites = symbols::index("c", raw).ok()?;
        if sites.iter().any(|s| {
            matches!(s.kind, Kind::Macro(_)) && (s.name == name || s.name == target.symbol)
        }) || sites
            .iter()
            .filter(|s| s.kind == Kind::Definition && s.name == name)
            .count()
            != 1
        {
            return None;
        }
        let func = defining_site(&sites, src)?.syntax_node(&tree)?;
        if func.parent()?.kind() != "translation_unit"
            || func.has_error()
            || &raw[func.child_by_field_name("type")?.byte_range()] != "int"
            || func.child_by_field_name("declarator")?.kind() != "function_declarator"
        {
            return None;
        }
        let call = forwarding_call(func)?;
        let callee = call.child_by_field_name("function")?;
        let start = call.start_position().row + 1;
        let end = call.end_position().row + 1;
        if callee.kind() != "identifier"
            || &raw[callee.byte_range()] != target.symbol
            || start < src.start
            || end > src.end
            || (via.is_empty()
                && (name != source.symbol || start != source.start || end != source.end))
        {
            return None;
        }
        // A writing dependency alone cannot prove external C linkage.
        if src.path != target.path {
            if outline_articles(&book.outline)
                .flat_map(|a| std::iter::once(&a.source).chain(&a.supporting_sources))
                .any(|s| s.symbol == target.symbol && s.path != target.path)
            {
                return None;
            }
            paths.cited_guard(&src.path, start, target)?;
        }
        trace.push(Source {
            path: src.path.clone(),
            symbol: name.into(),
            start,
            end,
            definition: None,
        });
        let args = call.child_by_field_name("arguments")?;
        if name == "main" {
            let params = func
                .child_by_field_name("declarator")?
                .child_by_field_name("parameters")?;
            if !matches!(
                raw[params.byte_range()].trim_matches(['(', ')']).trim(),
                "" | "void"
            ) {
                return None;
            }
            let args = &raw[args.byte_range()];
            let mut values = article_contract::primary_call::arguments(args.strip_prefix('(')?)?;
            if !args.ends_with(')') || args.matches(')').count() != 1 {
                return None;
            }
            // Walk from main back down to the lesson, inverting traversal order.
            for map in maps.iter().rev() {
                if values.len() != map.len() {
                    return None;
                }
                values = map.iter().map(|&i| values[i]).collect();
            }
            if trace.iter().all(|s| s.path == lesson.path) {
                trace.clear();
            }
            return call_facts::compatible_example(m, &values).then_some((
                values,
                Trace {
                    line: start,
                    via,
                    sites: trace,
                },
            ));
        }
        let names = integer_function(raw, func)?;
        let mut map = Vec::new();
        for arg in children(args)? {
            let id = plain(arg)?;
            if id.kind() != "identifier" {
                return None;
            }
            let param = &raw[id.byte_range()];
            let i = names.iter().position(|n| n == param)?;
            if map.contains(&i)
                || sites
                    .iter()
                    .any(|s| matches!(s.kind, Kind::Macro(_)) && s.name == param)
            {
                return None;
            }
            map.push(i);
        }
        if map.len() != names.len() {
            return None;
        }
        maps.push(map);
        via.push(name.to_owned());
        target = src;
    }
    None
}

// Old approvals contain free-form examples. Do not compare their wording to
// a new template. Check only unambiguous statements about the same call.
impl Prediction {
    pub(in crate::code2book) fn legacy_entry_conflict(&self, draft: &Draft) -> Option<String> {
        let line = self.entry_line?;
        let (symbol, tail) = self.call.split_once('(')?;
        let expected = article_contract::primary_call::arguments(tail)?;
        let mut calls = article_contract::primary_call::calls(symbol, &draft.example_input);
        if article_contract::primary_call::arguments(calls.next()?)? != expected
            || calls.next().is_some()
        {
            return None;
        }
        static CLAIM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?:([a-zA-Z_][a-zA-Z_0-9]*)\s*返回(?:值为|值是)?|退出码(?:是|为))\s*(-?[0-9]+)",
            )
            .unwrap()
        });
        for (before, hit, after) in call_claims::assertions(&draft.example_result, &CLAIM) {
            if hit
                .get(1)
                .is_some_and(|s| s.as_str() != symbol && s.as_str() != "main")
                || !(after.is_empty() || after.starts_with(['，', '。', '；', ',', ';', '！']))
                || ["假设", "如果", "若", "对照", "不是", "并非", "否则", "改为"]
                    .iter()
                    .any(|s| before.contains(s))
            {
                continue;
            }
            let claimed = hit[2].parse::<i32>().ok()?;
            // A platform can truncate the process exit status even when
            // main returns the full integer. Never infer that conversion.
            if hit.get(1).is_none() && !(0..=255).contains(&self.result) {
                continue;
            }
            if claimed != self.result {
                return Some(format!(
                    "第 {line} 行的入口调用最终返回 {} 的结果，按第 {} 行应返回 {}",
                    self.call, self.return_line, self.result
                ));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn local_select(
        book: &Book,
        m: &Material,
        raw: &str,
    ) -> Option<(Vec<i64>, usize, Vec<String>)> {
        let cwd = Path::new(".");
        let lesson = outline_articles(&book.outline).find(|a| a.key == "route")?;
        let (args, trace) = select(
            cwd,
            book,
            lesson,
            m,
            raw,
            &mut argument_paths::Paths::new(cwd, &book.revision),
        )?;
        Some((args, trace.line, trace.via))
    }
    const RAW:&str="extern int fits(int,int);\nint route(int cap, int n) {\n if (!fits(n, cap)) {\n  return 3;\n }\n return 9;\n}\nint main(void) {\n return route(5, 6);\n}";
    fn fixture() -> (tempfile::TempDir, Book) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(cwd.join("app.c"), RAW).unwrap();
        std::fs::write(
            cwd.join("test.c"),
            "int fits(int a,int b) { return a <= b; }",
        )
        .unwrap();
        git(cwd, &["add", "."]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let book:Book=serde_json::from_value(json!({"schema_version":SCHEMA,"revision":rev.trim(),"format":"both","review_sources":{},
            "outline":{"title":"分配","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[
            {"key":"entry","title":"入口","question":"首先执行什么","source":{"path":"app.c","symbol":"main","start":8,"end":10}},
            {"key":"route","title":"条件与返回","question":"如何决定返回值","source":{"path":"app.c","symbol":"route","start":2,"end":7},"write_after":["entry"],
            "coverage":{"stages":["state"],"condition":"进入函数","observe":"根据条件决定返回值"}},
            {"key":"test","title":"比较","question":"如何比较","source":{"path":"test.c","symbol":"fits","start":1,"end":1}}
        ]}]}]}})).unwrap();
        (dir, book)
    }

    #[test]
    fn unrelated_callers_do_not_choose_the_example_or_hide_another_entry() {
        let (dir, mut book) = fixture();
        let cwd = dir.path();
        let raw = format!("{RAW}\nint probe(void) {{ return route(6,5); }}\n");
        std::fs::write(cwd.join("app.c"), &raw).unwrap();
        git(cwd, &["add", "app.c"]).unwrap();
        book.revision = String::from_utf8(git(cwd, &["write-tree"]).unwrap())
            .unwrap()
            .trim()
            .into();
        let articles = &mut book.outline.parts[0].chapters[0].articles;
        articles.insert(0,serde_json::from_value(json!({"key":"probe","title":"探测","question":"如何探测","source":{"path":"app.c","symbol":"probe","start":11,"end":11}})).unwrap());
        articles[2].write_after = Some(vec!["probe".into(), "entry".into()]);
        let mut m = material(cwd, "book/sample/route", &book).unwrap();
        assert_eq!(
            m.prerequisite_calls
                .as_deref()
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let worked_example::Proof::Branch(proof) = m.branch_prediction.as_ref().unwrap() else {
            panic!()
        };
        assert_eq!(proof.call, "route(5, 6)");
        assert_eq!(proof.result, 3);
        m.prerequisite_calls
            .as_mut()
            .unwrap()
            .as_array_mut()
            .unwrap()
            .reverse();
        assert_eq!(local_select(&book, &m, &raw), Some((vec![5, 6], 9, vec![])));
        m.question = "从 probe 进入会发生什么".into();
        assert!(local_select(&book, &m, &raw).is_none());
        m.question = "如何决定返回值".into();
        // Simulate prompt truncation. One visible row is not a uniqueness proof.
        m.prerequisite_calls
            .as_mut()
            .unwrap()
            .as_array_mut()
            .unwrap()
            .retain(|r| r["article"] == "entry");
        assert!(local_select(&book, &m, &raw).is_some());
        let other = &mut book.outline.parts[0].chapters[0].articles[0].source;
        other.symbol = "main".into();
        other.path = "other.c".into();
        assert!(local_select(&book, &m, &raw).is_none());
    }

    #[test]
    fn external_relays_require_visible_compatible_prototypes_at_every_hop() {
        let (dir, mut book) = fixture();
        let cwd = dir.path();
        let raw = RAW.split_once("int main").unwrap().0;
        let relay =
            "extern int route(int,int);\nint relay(int n,int cap) {\n return route(cap, n);\n}";
        let main = "extern int relay(int,int);\nint main(void) {\n return relay(6,5);\n}";
        let pin = |book: &mut Book, entry: &str, wrapper: &str| {
            for (file, text) in [("app.c", raw), ("entry.c", entry), ("relay.c", wrapper)] {
                std::fs::write(cwd.join(file), text).unwrap();
            }
            git(cwd, &["add", "."]).unwrap();
            book.revision = String::from_utf8(git(cwd, &["write-tree"]).unwrap())
                .unwrap()
                .trim()
                .into();
        };
        let articles = &mut book.outline.parts[0].chapters[0].articles;
        articles[0].source.path = "entry.c".into();
        articles[0].source.start = 2;
        articles[0].source.end = 4;
        articles[1].write_after = Some(vec!["relay".into()]);
        articles.insert(1,serde_json::from_value(json!({"key":"relay","title":"转交请求","question":"如何传参","source":{"path":"relay.c","symbol":"relay","start":2,"end":4},"write_after":["entry"]})).unwrap());
        pin(&mut book, main, relay);
        std::fs::write(cwd.join("entry.c"), main.replace("6,5", "5,6")).unwrap();
        let m = material(cwd, "book/sample/route", &book).unwrap();
        let worked_example::Proof::Branch(proof) = m.branch_prediction.as_ref().unwrap() else {
            panic!()
        };
        assert_eq!(proof.call, "route(5, 6)");
        let wrong = return_facts::calls::conflict(&m, "route(5,6) 的返回值是 9。").unwrap();
        assert!(wrong.contains("app.c:4 返回 3"), "{wrong}");
        assert!(return_facts::calls::conflict(&m, "route(5,6) 返回 3。").is_none());
        assert_eq!(proof.result, 3);
        assert_eq!(
            proof
                .entry_sites
                .iter()
                .map(|s| (s.path.as_str(), s.start))
                .collect::<Vec<_>>(),
            [("relay.c", 3), ("entry.c", 3)]
        );
        let (input, result, reason) = m.branch_prediction.as_ref().unwrap().fields();
        let mut valid = article_repair::Failure::default();
        check_example(&m, &input, &result, &reason, &mut valid);
        assert!(valid.finish().is_ok());
        for (entry, wrapper) in [
            (main.replace("int,int", "int,long"), relay.into()),
            (main.replace("extern", "static"), relay.into()),
            (main.into(), relay.replace("int,int", "long,int")),
            (main.into(), relay.replace("extern int route(int,int);", "")),
        ] {
            pin(&mut book, &entry, &wrapper);
            assert!(material(cwd, "book/sample/route", &book)
                .unwrap()
                .branch_prediction
                .is_none());
        }
    }

    #[test]
    fn permutes_arguments_only_through_approved_transparent_returns() {
        let (dir, mut book) = fixture();
        let raw = RAW
            .replace(
                "int main",
                "int relay(int n,int cap) {\n return route(cap, n);\n}\nint main",
            )
            .replace("route(5, 6)", "relay(6, 5)");
        let cwd = dir.path();
        std::fs::write(cwd.join("app.c"), &raw).unwrap();
        git(cwd, &["add", "app.c"]).unwrap();
        book.revision = String::from_utf8(git(cwd, &["write-tree"]).unwrap())
            .unwrap()
            .trim()
            .into();
        let articles = &mut book.outline.parts[0].chapters[0].articles;
        articles[0].source.start = 11;
        articles[0].source.end = 13;
        articles[1].write_after = Some(vec!["relay".into()]);
        articles.insert(1,serde_json::from_value(json!({"key":"relay","title":"转交请求","question":"如何传参","source":{"path":"app.c","symbol":"relay","start":8,"end":10},"write_after":["entry"]})).unwrap());
        std::fs::write(cwd.join("app.c"), raw.replace("6, 5", "5, 6")).unwrap();
        let m = material(cwd, "book/sample/route", &book).unwrap();
        let proof = m.branch_prediction.as_ref().unwrap();
        let (input, result, reason) = proof.fields();
        assert!(
            input.contains("route(5, 6)")
                && result.contains("返回 3")
                && result.contains("经 relay")
        );
        let mut valid = article_repair::Failure::default();
        check_example(&m, &input, &result, &reason, &mut valid);
        assert!(valid.finish().is_ok());
        assert_eq!(
            local_select(&book, &m, &raw.replace("6, 5", "5, 6")),
            Some((vec![6, 5], 12, vec!["relay".into()]))
        );
        for changed in [
            "route(n,n)",
            "route(cap+1,n)",
            "!route(cap,n)",
            "route(cap,n)+1",
        ] {
            assert!(local_select(&book, &m, &raw.replace("route(cap, n)", changed)).is_none());
        }
        book.outline.parts[0].chapters[0].articles[1].write_after = Some(vec!["relay".into()]);
        assert!(local_select(&book, &m, &raw).is_none());
    }

    #[test]
    fn pinned_entry_drives_cross_file_prediction_and_owns_result() {
        let (dir, book) = fixture();
        std::fs::write(dir.path().join("app.c"), RAW.replace("5, 6", "6, 5")).unwrap();
        let m = material(dir.path(), "book/sample/route", &book).unwrap();
        let proof = m.branch_prediction.as_ref().unwrap();
        let (input, result, reason) = proof.fields();
        assert!(input.contains("route(5, 6)"));
        assert!(
            result.contains("返回 3") && reason.contains("6 <= 5") && reason.contains("第 4 行")
        );
        let worked_example::Proof::Branch(branch) = proof else {
            panic!()
        };
        let mut old: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        old.example_input = "从入口执行 return route(5, 6);".into();
        old.example_result = "在最终一行执行时，route 返回 9；退出码是 9。".into();
        assert!(branch
            .legacy_entry_conflict(&old)
            .unwrap()
            .contains("应返回 3"));
        for text in [
            "route 返回 3。",
            "假设 route 返回 9。",
            "route 返回 9？",
            "另一个函数 helper 返回 9。",
        ] {
            old.example_result = text.into();
            assert!(branch.legacy_entry_conflict(&old).is_none());
        }
        let mut failure = article_repair::Failure::default();
        check_example(
            &m,
            &input,
            "route 返回 9，程序退出码是 9。",
            &reason,
            &mut failure,
        );
        assert!(failure.only_field("example_result"), "{}", failure.reason());
        let mut valid = article_repair::Failure::default();
        check_example(&m, &input, &result, &reason, &mut valid);
        assert!(valid.finish().is_ok());
    }
    #[test]
    fn never_guess_a_call_or_override_competing_inputs() {
        let (dir, book) = fixture();
        let mut m = material(dir.path(), "book/sample/route", &book).unwrap();
        assert_eq!(local_select(&book, &m, RAW), Some((vec![5, 6], 9, vec![])));
        for replacement in [
            "return route(05, 6);",
            "return route(5+1, 6);",
            "int x=1; return route(5,6);",
            "return !route(5,6);",
            "return route(5,6)+1;",
        ] {
            assert_eq!(
                local_select(&book, &m, &RAW.replace("return route(5, 6);", replacement)),
                None
            );
        }
        m.title = "另看 route(1,2)".into();
        assert!(local_select(&book, &m, RAW).is_none());
        m.title = "条件".into();
        m.coverage.as_mut().unwrap().condition = "n > cap".into();
        assert!(local_select(&book, &m, RAW).is_none());
        m.coverage.as_mut().unwrap().condition = "选择 n 小于 cap 的输入".into();
        assert!(local_select(&book, &m, RAW).is_none());
        m.coverage.as_mut().unwrap().condition = "进入函数".into();
        let rows = m
            .prerequisite_calls
            .as_mut()
            .unwrap()
            .as_array_mut()
            .unwrap();
        rows.push(rows[0].clone());
        assert!(local_select(&book, &m, RAW).is_none());
    }
}
