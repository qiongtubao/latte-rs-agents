//! Coordinate split lessons by the statements in their common pinned
//! definition. No dependency on publication order or another writer's prose.
use super::*;
use std::sync::LazyLock;
use tree_sitter::Node;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Exit {
    lesson: String,
    expression: String,
}

pub(super) fn collect(
    outline: &Outline,
    article: &Article,
    function: Node<'_>,
    raw: &str,
) -> BTreeMap<usize, Exit> {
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
    if slices.len() < 2 {
        return BTreeMap::new();
    }
    let mut exits = BTreeMap::new();
    // Require a whole statement on its own line. A second return, a
    // comment, a nested definition or a macro expansion is not evidence.
    let mut pending = vec![function];
    while let Some(node) = pending.pop() {
        if node.kind() == "return_statement" {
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
            let Some(expr) = node.named_child(0) else {
                continue;
            };
            let value = &raw[expr.byte_range()];
            if !literal(value) || node.named_child_count() != 1 {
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
            exits.insert(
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
    exits
}

fn literal(value: &str) -> bool {
    matches!(value, "true" | "false" | "NULL" | "0" | "1")
        || (identifier(value) && value.len() > 1 && !value.bytes().any(|b| b.is_ascii_lowercase()))
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    if m.shared_returns.is_empty() {
        return None;
    }
    static EXIT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:([A-Za-z_][A-Za-z0-9_]*)\s*|本函数)?在?第\s*([0-9]+)\s*行\s*",
            r"(?:直接|显式)?(?:返回(?:值为)?|return)\s*[`「]?([A-Za-z0-9_]+)[`」]?$"
        ))
        .unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?']) {
            continue;
        }
        let clause = sentence.split(['，', ',']).next().unwrap_or_default();
        let Some(hit) = EXIT.captures(clause.trim()) else {
            continue;
        };
        if hit.get(1).is_some_and(|s| s.as_str() != m.symbol) {
            continue;
        }
        let Ok(line) = hit[2].parse::<usize>() else {
            continue;
        };
        let Some(exit) = m.shared_returns.get(&line) else {
            continue;
        };
        let claimed = &hit[3];
        if claimed == exit.expression
            || !literal(claimed)
            || article_contract::locations::overlaps_other_file(m, line)
        {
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
        let exits = collect(&outline, rows.next().unwrap(), function, RAW);
        assert_eq!(
            exits,
            collect(&outline, rows.next().unwrap(), function, RAW)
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
    fn never_merge_overlapping_lines_or_different_sources() {
        let mut outline = plan();
        let tree = return_facts::parse_c(RAW).unwrap();
        let function = return_facts::definition(&tree, RAW, "finish").unwrap();
        let first = outline_articles(&outline).next().unwrap().clone();
        outline.parts[0].chapters[0].articles[1].source.start = 3;
        assert!(!collect(&outline, &first, function, RAW).contains_key(&3));
        outline.parts[0].chapters[0].articles[1].source.path = "other.c".into();
        assert!(collect(&outline, &first, function, RAW).is_empty());
    }

    #[test]
    #[ignore = "requires LATTE_SURVEY_REPO and LATTE_SURVEY_BOOK"]
    fn inspect_shared_returns() {
        let cwd = std::path::PathBuf::from(std::env::var_os("LATTE_SURVEY_REPO").unwrap());
        let id = std::env::var("LATTE_SURVEY_BOOK").unwrap();
        let book: Book =
            decode(&std::fs::read_to_string(cwd.join(book_store(&id))).unwrap()).unwrap();
        let mut count = 0;
        for chapter in chapters(&book) {
            for a in &chapter.articles {
                let topic = format!("{id}/{}/{}", chapter.key, a.key);
                let m = material(&cwd, &topic, &book).unwrap();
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
