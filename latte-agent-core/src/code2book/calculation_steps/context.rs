//! Keep the displayed excerpt small. Recover control statements from the
//! unique enclosing definition in the same pinned file, never from a slice.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Scope {
    pub(super) start: usize,
    pub(super) end: usize,
    returns: Vec<usize>,
}

// Reject only an explicit claim about the statement itself. A final return
// outside an if can still depend on earlier exits, so never infer the converse.
pub(super) fn conflict(guides: &[Guide], text: &str) -> Option<String> {
    let guide = guides.iter().find(|g| g.definition.is_some())?;
    let scope = guide.definition.as_ref()?;
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^第([0-9]+)行(?:会)?无条件返回(?:[a-zA-Z_][a-zA-Z_0-9]*)?$").unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?']) {
            continue;
        }
        let plain = sentence.replace([' ', '\t', '`'], "");
        let Some(c) = CLAIM.captures(&plain) else {
            continue;
        };
        let Ok(line) = c[1].parse::<usize>() else {
            continue;
        };
        if !scope.returns.contains(&line) {
            continue;
        }
        let mut matches = guide.steps.iter().filter(|s| s.line == line);
        let step = matches.next()?;
        if matches.next().is_none() && !step.when.is_empty() {
            return Some(format!(
                "{} 第 {line} 行的返回语句位于分支内，外层条件为 `{}`。",
                guide.function,
                step.when.join(" && ")
            ));
        }
    }
    None
}

pub(in crate::code2book) fn needed(source: &Source) -> bool {
    source.definition.is_some() && graph_language(&source.path).ok() == Some("c")
}

pub(in crate::code2book) fn include(raw: &str, source: &Source, m: &mut Material) {
    if !needed(source)
        || source.symbol != m.symbol
        || source.path != m.source_path
        || source.start != m.start_line
        || source.start == 0
        || source.end < source.start
        || source.end - source.start != m.code.len().saturating_sub(1)
        || m.code.is_empty()
        || !raw
            .lines()
            .skip(source.start - 1)
            .take(m.code.len())
            .eq(m.code.iter().map(String::as_str))
    {
        return;
    }
    let Some(guide) = trace(raw, source) else {
        return;
    };
    m.calculation_steps.insert(0, guide);
    if compact(&m.calculation_steps).map_or(true, |s| s.len() > 4096) {
        m.calculation_steps.remove(0);
    }
}

fn fragment(raw: &str, n: Node<'_>) -> Option<String> {
    let text = &raw[n.byte_range()];
    if text.len() > 240 || text.contains(['`', '\\']) || text.contains("//") || text.contains("/*")
    {
        return None;
    }
    Some(text.lines().map(str::trim).collect::<Vec<_>>().join(" "))
}

fn trace(raw: &str, source: &Source) -> Option<Guide> {
    let span = source.definition.as_ref()?;
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, source)?;
    if (owner.start, owner.end) != (span.start, span.end)
        || (source.start, source.end) == (span.start, span.end)
    {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let body = owner.syntax_node(&tree)?.child_by_field_name("body")?;
    if body.has_error() || body.byte_range().len() > MAX_REPAIR_SOURCE_BYTES {
        return None;
    }
    let mut steps = Vec::new();
    let mut returns = Vec::new();
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        let line = node.start_position().row + 1;
        let mut when = Vec::new();
        let action = match node.kind() {
            "compound_statement" | "else_clause" => None,
            "if_statement" | "while_statement" | "for_statement" | "do_statement" => {
                let condition = node.child_by_field_name("condition")?;
                let kind = match node.kind() {
                    "if_statement" => "if",
                    "while_statement" => "while",
                    "for_statement" => "for",
                    _ => "do…while",
                };
                let end = node.end_position().row + 1;
                Some(format!(
                    "`{kind}` 条件为 `{}`，语句结束于第 {end} 行",
                    fragment(raw, condition)?
                ))
            }
            "labeled_statement" => Some(format!(
                "跳转标签 `{}`",
                fragment(raw, node.child_by_field_name("label")?)?
            )),
            "return_statement" | "goto_statement" | "continue_statement" | "break_statement" => {
                if node.kind() == "return_statement" {
                    returns.push(line);
                }
                // Only lexical if predicates. Never invert an unrelated
                // previous guard or assume the loop executes at least once.
                let mut child = node;
                while child != body {
                    let parent = child.parent()?;
                    if parent.kind() == "if_statement" {
                        let cond = fragment(raw, parent.child_by_field_name("condition")?)?;
                        when.push(
                            if parent.child_by_field_name("alternative") == Some(child) {
                                format!("!{cond}")
                            } else {
                                cond
                            },
                        );
                    }
                    child = parent;
                }
                when.reverse();
                Some(format!("执行 `{}`", fragment(raw, node)?))
            }
            "declaration" | "expression_statement" | "comment" => continue,
            _ => return None,
        };
        if let Some(action) = action {
            if steps.len() >= 24 {
                return None;
            }
            steps.push(Step {
                line,
                when,
                action,
                sources: BTreeMap::new(),
            });
        }
        let mut children = match node.kind() {
            "compound_statement" | "else_clause" => argument_paths::children(node)?,
            "if_statement" => [
                Some(node.child_by_field_name("consequence")?),
                node.child_by_field_name("alternative"),
            ]
            .into_iter()
            .flatten()
            .collect(),
            "while_statement" | "for_statement" | "do_statement" => {
                vec![node.child_by_field_name("body")?]
            }
            "labeled_statement" => argument_paths::children(node)?
                .into_iter()
                .skip(1)
                .collect(),
            _ => vec![],
        };
        children.reverse();
        pending.extend(children);
    }
    (!steps.is_empty()).then(|| Guide {
        function: source.symbol.clone(),
        definition: Some(Scope {
            start: span.start,
            end: span.end,
            returns,
        }),
        branch_line: None,
        caller_path: None,
        binding: None,
        steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW:&str="int choose(int n) {\n if (n) {\n  if (n < 0) return 0;\n } else {\n  return 2;\n }\n return n;\n}";
    fn source() -> Source {
        Source {
            path: "a.c".into(),
            symbol: "choose".into(),
            start: 3,
            end: 3,
            definition: Some(Definition { start: 1, end: 8 }),
        }
    }
    #[test]
    fn bounded_guide_preserves_lexical_guards_and_final_return() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 3;
        m.code = vec![RAW.lines().nth(2).unwrap().to_string()];
        m.symbol = "choose".into();
        include(RAW, &source(), &mut m);
        assert_eq!(m.code.len(), 1);
        let steps = &m.calculation_steps[0].steps;
        assert_eq!(steps[2].when, ["(n)", "(n < 0)"]);
        assert_eq!(steps[3].when, ["!(n)"]);
        assert_eq!(steps[4].line, 7);
        assert!(return_conflict(&m.calculation_steps, "第 5 行无条件返回。").is_some());
        assert!(return_conflict(&m.calculation_steps, "第 5 行无条件返回？").is_none());
        assert!(return_conflict(&m.calculation_steps, "第 7 行无条件返回。").is_none());
        assert!(steps[4].when.is_empty());
        let (mut md, mut html) = (String::new(), String::new());
        render(&m, &mut md, &mut html);
        assert!(md.contains("return n;") && html.contains("n &lt; 0"));
        m.calculation_steps.clear();
        include(&RAW.replace("return 0", "return 1"), &source(), &mut m);
        assert!(m.calculation_steps.is_empty());
    }
    #[test]
    fn loop_and_retry_outside_the_excerpt_are_retained() {
        let raw="int choose(int n) {\nagain:\n while(n) {\n  if(n<0) break;\n  n--;\n }\n if (n>0) goto again;\n return n; }";
        let guide = trace(raw, &source()).unwrap();
        assert!(guide
            .steps
            .iter()
            .any(|s| s.line == 2 && s.action.contains("again")));
        assert!(guide
            .steps
            .iter()
            .any(|s| s.line == 7 && s.action.contains("goto again") && s.when == ["(n>0)"]));
    }

    #[test]
    fn no_partial_guide_for_stale_or_unsupported_definitions() {
        let mut stale = source();
        stale.definition.as_mut().unwrap().end += 1;
        assert!(trace(RAW, &stale).is_none());
        for other in ["return (;", "switch(n){ case 1:return n; }"] {
            assert!(trace(&RAW.replace("return 0;", other), &source()).is_none());
        }
    }
}
