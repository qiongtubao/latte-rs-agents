//! Coordinate split lessons by the statements in their common pinned
//! definition. No dependency on publication order or another writer's prose.
use super::*;
pub(super) mod guards;
pub(super) mod short_circuit;
pub(super) mod experiment_inputs;
pub(super) mod exits;
pub(super) mod inputs;
use std::sync::LazyLock;
use tree_sitter::Node;

// Both outline guidance and article validation use the same grammar and
// source offsets as Code Graph. Unsupported analyses are optional.
pub(super) fn supports(path: &str) -> bool {
    inputs::supports(path) || graph_language(path) == Ok("cpp")
}

pub(super) fn parse(
    path: &str,
    raw: &str,
) -> Option<(std::sync::Arc<Vec<symbols::Site>>, tree_sitter::Tree)> {
    if !supports(path) {
        return None;
    }
    let lang = graph_language(path).ok()?;
    let sites = symbols::index(lang, raw).ok()?;
    let tree = source_snapshot::parse(lang, raw)?;
    Some((sites, tree))
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Exit {
    lesson: String,
    expression: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Write {
    lesson: String,
    target: String,
    value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard: Option<guards::Guard>,
}

#[derive(Default, Debug, PartialEq)]
pub(super) struct Index {
    pub(super) returns: BTreeMap<usize, Exit>,
    pub(super) writes: BTreeMap<usize, Write>,
}

// Keep only side-effect-free lvalues. The RHS denotes source spelling,
// not the runtime value of a variable or a macro expansion.
fn assignment(stmt: Node<'_>, raw: &str, owner: &Article) -> Option<Write> {
    let expr = stmt.named_child(0)?;
    if expr.kind() != "assignment_expression"
        || &raw[expr.child_by_field_name("operator")?.byte_range()] != "="
    {
        return None;
    }
    let lhs = expr.child_by_field_name("left")?;
    let rhs = expr.child_by_field_name("right")?;
    let value = &raw[rhs.byte_range()];
    if !literal(value) && !(rhs.kind() == "identifier" && identifier(value)) {
        return None;
    }
    let target = raw[lhs.byte_range()].split_whitespace().collect::<String>();
    if target.len() > 100 || !TARGET.is_match(&target) {
        return None;
    }
    Some(Write {
        lesson: owner.key.clone(),
        target,
        value: value.into(),
        guard: guards::guard(stmt, raw),
    })
}

static TARGET: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^\*?[A-Za-z_][A-Za-z_0-9]*(?:(?:->|\.)[A-Za-z_][A-Za-z_0-9]*)*$").unwrap()
});

pub(super) fn collect(
    outline: &Outline,
    article: &Article,
    function: Node<'_>,
    raw: &str,
) -> Index {
    let source = &article.source;
    let slices: Vec<_> = outline_articles(outline)
        .filter(|a| {
            let s = &a.source;
            s.path == source.path
                && s.symbol == source.symbol
                && s.start > function.start_position().row
                && s.end <= function.end_position().row + 1
        })
        .collect();
    collect_slices(&slices, function, raw)
}

fn collect_slices(slices: &[&Article], function: Node<'_>, raw: &str) -> Index {
    if slices.is_empty() {
        return Index::default();
    }
    let mut index = Index::default();
    // Require a whole statement on its own line. A second return, a
    // comment, a nested definition or a macro expansion is not evidence.
    let mut pending = vec![function];
    while let Some(node) = pending.pop() {
        if matches!(node.kind(), "return_statement" | "expression_statement") {
            let line = node.start_position().row + 1;
            if node.has_error() || node.end_position().row + 1 != line {
                continue;
            }
            let mut owners = slices
                .iter()
                .filter(|a| (a.source.start..=a.source.end).contains(&line));
            let Some(owner) = owners.next() else { continue };
            if owners.next().is_some() {
                continue;
            }
            let range = node.byte_range();
            if !raw[..range.start]
                .rsplit('\n')
                .next()
                .unwrap_or("")
                .trim()
                .is_empty()
                || !raw[range.end..]
                    .split('\n')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .is_empty()
            {
                continue;
            }
            if node.kind() == "expression_statement" {
                if let Some(write) = assignment(node, raw, owner) {
                    if slices.len() > 1 || write.guard.is_some() {
                        index.writes.insert(line, write);
                    }
                }
                continue;
            }
            if slices.len() < 2 {
                continue;
            }
            let Some(expr) = node.named_child(0) else {
                continue;
            };
            let value = &raw[expr.byte_range()];
            if !literal(value) || node.named_child_count() != 1 {
                continue;
            }
            index.returns.insert(
                line,
                Exit {
                    lesson: owner.key.clone(),
                    expression: value.into(),
                },
            );
        } else if matches!(
            node.kind(),
            "function_definition"
                | "compound_statement"
                | "if_statement"
                | "else_clause"
                | "labeled_statement"
                | "case_statement"
                | "switch_statement"
                | "while_statement"
                | "for_statement"
                | "do_statement"
        ) {
            let mut cursor = node.walk();
            pending.extend(
                node.named_children(&mut cursor)
                    .filter(|n| n.kind() != "function_definition"),
            );
        }
    }
    index
}

fn literal(value: &str) -> bool {
    matches!(value, "true" | "false" | "NULL" | "0" | "1")
        || (identifier(value) && value.len() > 1 && !value.bytes().any(|b| b.is_ascii_lowercase()))
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = inputs::conflict(m, text) {
        return Some(reason);
    }
    if m.shared_returns.is_empty() && m.shared_writes.is_empty() {
        return None;
    }
    if let Some(reason) = guards::prose(m, text) {
        return Some(reason);
    }
    static EXIT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:([A-Za-z_][A-Za-z0-9_]*)\s*|本函数)?在?第\s*([0-9]+)\s*行\s*",
            r"(?:直接|显式)?(?:返回(?:值为)?|return)\s*[`「]?([A-Za-z0-9_]+)[`」]?$"
        ))
        .unwrap()
    });
    static WRITE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:([A-Za-z_][A-Za-z0-9_]*)\s*|本函数)?在?第\s*([0-9]+)\s*行\s*",
            r"(?:直接|显式)?(?:将|把)?\s*[`「]?(?P<target>[*A-Za-z_0-9.>→\-]+)[`」]?\s*",
            r"(?P<op>设为|置为|赋值为|写为|=)\s*[`「]?(?P<value>[A-Za-z_0-9]+)[`」]?$"
        ))
        .unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?']) {
            continue;
        }
        let clause = sentence.split(['，', ',']).next().unwrap_or_default();
        let Some(hit) = EXIT
            .captures(clause.trim())
            .or_else(|| WRITE.captures(clause.trim()))
        else {
            continue;
        };
        if hit.get(1).is_some_and(|s| s.as_str() != m.symbol) {
            continue;
        }
        let Ok(line) = hit[2].parse::<usize>() else {
            continue;
        };
        if article_contract::locations::overlaps_other_file(m, line) {
            continue;
        }
        if let Some(claimed) = hit.name("value") {
            let Some(write) = m.shared_writes.get(&line) else {
                continue;
            };
            let value = claimed.as_str();
            if hit["target"].replace('→', "->") != write.target || value == write.value {
                continue;
            }
            // Explicit code compares tokens. Natural-language claims can
            // also describe an equivalent value, so require clear opposites.
            if &hit["op"] != "="
                && !matches!(
                    (value, write.value.as_str()),
                    ("true", "false") | ("false", "true") | ("0", "1") | ("1", "0")
                )
            {
                continue;
            }
            return Some(format!(
                "{} 的第 {line} 行（{}，{}）是 {} = {};，请核对该行的写入值。",
                m.symbol, m.source_path, write.lesson, write.target, write.value
            ));
        }
        let Some(exit) = m.shared_returns.get(&line) else {
            continue;
        };
        let claimed = &hit[3];
        if claimed == exit.expression || !literal(claimed) {
            continue;
        }
        // Values such as false and 0 can be equivalent after conversion.
        if matches!(claimed, "true" | "false" | "NULL")
            != matches!(exit.expression.as_str(), "true" | "false" | "NULL")
        {
            continue;
        }
        return Some(format!(
            "{} 的第 {line} 行（{}，{}）是 return {};，请按固定版本核对返回表达式。",
            m.symbol, m.source_path, exit.lesson, exit.expression
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW:&str="int finish(int err) {\n if (!err) {\n  return 0;\n }\n /* return EINVAL; */\n return ENOMEM;\n}";
    fn plan() -> Outline {
        let row = |key: &str, start, end| {
            json!({"key":key,"title":"返回路径","question":"何时退出？",
          "source":{"path":"lib.c","symbol":"finish","start":start,"end":end}})
        };
        serde_json::from_value(json!({"title":"书","promise":"目标","parts":[{"title":"编","goal":"目标",
          "chapters":[{"key":"sample","title":"章","goal":"目标","articles":[row("ok",1,4),row("fail",5,7)]}]}]})).unwrap()
    }
    #[test]
    fn both_lessons_share_exits_and_only_a_conflicting_field_needs_repair() {
        let outline = plan();
        let tree = return_facts::parse_c(RAW).unwrap();
        let function = return_facts::definition(&tree, RAW, "finish").unwrap();
        let mut rows = outline_articles(&outline);
        let exits = collect(&outline, rows.next().unwrap(), function, RAW).returns;
        assert_eq!(
            exits,
            collect(&outline, rows.next().unwrap(), function, RAW).returns
        );
        assert_eq!(exits.len(), 2);
        assert_eq!(exits[&6].lesson, "fail");
        let fixture = article_repair::tests::fixture();
        let mut m: Material = decode(&fixture["material"]).unwrap();
        m.source_path = "lib.c".into();
        m.symbol = "finish".into();
        m.shared_returns = exits;
        let mut d: Draft = decode(&fixture["article_draft"]).unwrap();
        d.recap = "finish 在第 6 行返回 EINVAL，退出函数。".into();
        let error = check_fields(&d, &m).finish().unwrap_err().batch_rejection();
        assert_eq!(error.issues.len(), 1, "{}", error.message);
        assert_eq!(error.issues[0].path, "/recap");
        assert!(error.message.contains("return ENOMEM;"));
        d.recap = "finish 在第 6 行返回 ENOMEM。".into();
        assert!(check_fields(&d, &m).finish().is_ok());
        for text in [
            "第 5 行返回 EINVAL。",
            "第 6 行返回 EINVAL 吗？",
            "其他实现第 6 行返回 EINVAL。",
            "other 第 6 行返回 EINVAL。",
            "第 6 行不返回 EINVAL。",
        ] {
            assert!(conflict(&m, text).is_none());
        }
    }

    #[test]
    fn exact_writes_share_ownership_and_repair_only_the_bad_field() {
        let raw="int finish(int err) {\n flag.ready = false;\n value += 1;\n update()->x = 0;\n *args->out = result;\n args->active = true;\n}";
        let outline = plan();
        let tree = return_facts::parse_c(raw).unwrap();
        let function = return_facts::definition(&tree, raw, "finish").unwrap();
        let mut rows = outline_articles(&outline);
        let facts = collect(&outline, rows.next().unwrap(), function, raw);
        assert_eq!(
            facts,
            collect(&outline, rows.next().unwrap(), function, raw)
        );
        assert_eq!(facts.writes.len(), 3);
        assert_eq!(facts.writes[&2].lesson, "ok");
        assert_eq!(facts.writes[&5].lesson, "fail");
        let fixture = article_repair::tests::fixture();
        let mut m: Material = decode(&fixture["material"]).unwrap();
        m.shared_writes = facts.writes;
        m.symbol = "finish".into();
        let mut draft: Draft = decode(&fixture["article_draft"]).unwrap();
        draft.recap = "finish 在第 5 行 *args->out = NULL。".into();
        let error = check_fields(&draft, &m)
            .finish()
            .unwrap_err()
            .batch_rejection();
        assert_eq!(error.issues.len(), 1);
        assert_eq!(error.issues[0].path, "/recap");
        assert!(error.message.contains("*args->out = result;"));
        draft.recap = "finish 在第 5 行 *args->out = result。".into();
        assert!(check_fields(&draft, &m).finish().is_ok());
        for text in [
            "第 2 行将 flag.ready 置为 true。",
            "第 6 行把 args->active 设为 false。",
            "第 6 行把 args→active 设为 false。",
        ] {
            assert!(conflict(&m, text).is_some(), "{text}");
        }
        for text in [
            "第 2 行将 flag.ready 置为 false。",
            "第 2 行将 flag.ready 置为 0。",
            "第 5 行将 *args->out 设为 NULL。",
            "第 6 行将 args->other 置为 false。",
            "第 6 行将 args->active 设为 false 吗？",
            "第 6 行 args->active == false。",
            "第 3 行 value = 0。",
            "other 在第 6 行 args->active = false。",
        ] {
            assert!(conflict(&m, text).is_none(), "{text}");
        }
    }

    #[test]
    fn never_merge_overlapping_lines_or_different_sources() {
        let mut outline = plan();
        let tree = return_facts::parse_c(RAW).unwrap();
        let function = return_facts::definition(&tree, RAW, "finish").unwrap();
        let first = outline_articles(&outline).next().unwrap().clone();
        outline.parts[0].chapters[0].articles[1].source.start = 3;
        assert!(!collect(&outline, &first, function, RAW)
            .returns
            .contains_key(&3));
        outline.parts[0].chapters[0].articles[1].source.path = "other.c".into();
        assert!(collect(&outline, &first, function, RAW).returns.is_empty());
    }

    // Smoke-test language dispatch and pinned graph discovery without
    // requiring an existing book or a particular planner strategy.
    #[test]
    #[ignore = "requires LATTE_SURVEY_REPO and LATTE_SURVEY_TOPIC"]
    fn inspect_project_evidence() {
        let cwd = std::path::PathBuf::from(std::env::var_os("LATTE_SURVEY_REPO").unwrap());
        let topic = std::env::var("LATTE_SURVEY_TOPIC").unwrap();
        let data = survey_pinned(&cwd, &topic).unwrap();
        assert_eq!(data, survey_pinned(&cwd, &topic).unwrap());
        let survey: Survey = decode(&data).unwrap();
        let mut rows = Vec::new();
        for path in survey.files.keys() {
            let raw = source_text(&cwd, &survey.revision, path).unwrap();
            let lang = graph_language(path).unwrap();
            let sites = symbols::index(lang, &raw).unwrap();
            for site in sites.iter().filter(|s| s.kind == Kind::Definition).take(8) {
                rows.push(json!({"key":format!("entry-{}",rows.len()),"title":"调用","question":"何时调用？",
                    "source":{"path":path,"symbol":site.name,"start":site.start,"end":site.end},
                    "coverage":{"stages":["branch"],"condition":"给定输入","observe":"观察分支"}}));
            }
        }
        assert!(!rows.is_empty());
        let book: Book=serde_json::from_value(json!({"schema_version":SCHEMA,"revision":survey.revision,
            "format":"md","outline":{"title":"书","promise":"目标","parts":[{"title":"编","goal":"目标",
            "chapters":[{"key":"sample","title":"章","goal":"目标","articles":rows}]}]}})).unwrap();
        let notes = guards::guides(&cwd, &book);
        if survey
            .files
            .keys()
            .all(|p| !inputs::supports(p))
        {
            assert!(notes.is_empty());
        }
        println!(
            "survey {} files {} definitions {} guides {}",
            survey.revision,
            survey.files.len(),
            rows.len(),
            notes.len()
        );
    }

    #[test]
    #[ignore = "requires LATTE_SURVEY_REPO and LATTE_SURVEY_BOOK"]
    fn inspect_shared_statements() {
        let cwd = std::path::PathBuf::from(std::env::var_os("LATTE_SURVEY_REPO").unwrap());
        let id = std::env::var("LATTE_SURVEY_BOOK").unwrap();
        let book: Book =
            decode(&std::fs::read_to_string(cwd.join(book_store(&id))).unwrap()).unwrap();
        let guides = guards::guides(&cwd, &book);
        let markdown = outline_markdown(&cwd, &book);
        let plan = plan_tasks(&id, &book, true, &guides).unwrap();
        for (key, notes) in &guides {
            for note in notes {
                println!("guard {key} {note}");
                assert!(markdown.contains(&escape(note)));
                assert!(plan.contains(&escape(note)));
            }
        }
        let mut count = 0;
        for chapter in chapters(&book) {
            for a in &chapter.articles {
                let topic = format!("{id}/{}/{}", chapter.key, a.key);
                let m = material(&cwd, &topic, &book).unwrap();
                for (line, input) in &m.entry_writes {
                    println!("input {} {}", a.key, input.note(*line, &m.symbol));
                }
                for (line, write) in &m.shared_writes {
                    if write.lesson == a.key
                        || article_contract::locations::overlaps_other_file(&m, *line)
                    {
                        continue;
                    }
                    let claim = |value: &str| format!("第 {line} 行 {} = {value}。", write.target);
                    assert!(conflict(&m, &claim(&write.value)).is_none());
                    let wrong = if write.value == "NULL" {
                        "result"
                    } else {
                        "NULL"
                    };
                    let reason = article_contract::locations::conflict(&m, &claim(wrong)).unwrap();
                    assert!(reason.contains(&format!("{} = {};", write.target, write.value)));
                    println!(
                        "write {} -> {} {}:{} {} = {}",
                        a.key, write.lesson, m.source_path, line, write.target, write.value
                    );
                    count += 1;
                }
                for (line, exit) in &m.shared_returns {
                    if exit.lesson == a.key {
                        continue;
                    }
                    let correct = format!("第 {line} 行返回 {}。", exit.expression);
                    assert!(conflict(&m, &correct).is_none());
                    let wrong = match exit.expression.as_str() {
                        "true" => "false",
                        "false" | "NULL" => "true",
                        "0" => "1",
                        _ => "0",
                    };
                    let claim = format!("第 {line} 行返回 {wrong}。");
                    if article_contract::locations::overlaps_other_file(&m, *line) {
                        continue;
                    }
                    assert!(conflict(&m, &claim).is_some());
                    println!(
                        "{} -> {} {}:{} {}",
                        a.key, exit.lesson, m.source_path, line, exit.expression
                    );
                    count += 1;
                }
            }
        }
        assert!(count > 0);
    }
}
