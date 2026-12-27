//! Keep the displayed excerpt small. Recover control statements from the
//! unique enclosing definition in the same pinned file, never from a slice.
use super::*;
mod continuation;
mod decision;
mod paths;
mod sites;
pub(in crate::code2book) use decision::{
    trim_unproven_cause, decision_note, exercise, include_returns, operation_terms, ordered_term, output_term, prediction, scope_conflict, verified_output,
};
pub(in crate::code2book) use paths::path_note;

pub(in crate::code2book) fn qualify_output(m: &Material, field: &str, text: &mut String) {
    if matches!(field, "explanation" | "recap" | "example_reason") {
        paths::bind_sources(m, text);
    }
    decision::qualify_output(m, field, text);
}

pub(in crate::code2book) fn path_conflict(m: &Material, text: &str) -> Option<String> {
    article_contract::return_sites::conflict(m, text)
        .or_else(|| paths::exits::conflict(m, text))
        .or_else(|| sites::conflict(m, text))
        .or_else(|| decision::address_conflict(m, text))
        .or_else(|| paths::argument_conflict(m, text))
        .or_else(|| paths::path_conflict(m, text))
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Scope {
    pub(super) start: usize,
    pub(super) end: usize,
    returns: Vec<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    join_notes: BTreeMap<usize, continuation::Join>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    decisions: Vec<decision::Decision>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    paths: BTreeMap<usize, paths::Call>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    exit_paths: paths::exits::Exits,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sites: BTreeMap<usize, sites::Site>,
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
    let Some(mut guide) = trace(raw, source) else {
        return;
    };
    if let Some(scope) = &mut guide.definition {
        scope.decisions.retain(|d| d.relevant(m));
        if scope.decisions.len() != 1 {
            scope.decisions.clear();
        }
    }
    m.calculation_steps.insert(0, guide);
    // Keep existing notes and the control trace ahead of optional examples.
    let fits = |m: &Material| compact(&m.calculation_steps).is_ok_and(|s| s.len() <= 4096);
    if fits(m) {
        return;
    }
    if let Some(scope) = &mut m.calculation_steps[0].definition {
        scope.exit_paths.clear();
    }
    if fits(m) {
        return;
    }
    if let Some(scope) = &mut m.calculation_steps[0].definition {
        scope.sites.clear();
    }
    if fits(m) {
        return;
    }
    if let Some(scope) = &mut m.calculation_steps[0].definition {
        // Preserve the branch proof before spending space on call details.
        for call in scope.paths.values_mut() {
            call.omit_details();
        }
    }
    if fits(m) {
        return;
    }
    if let Some(scope) = &mut m.calculation_steps[0].definition {
        scope.paths.clear();
    }
    if fits(m) {
        return;
    }
    if let Some(scope) = &mut m.calculation_steps[0].definition {
        scope.decisions.clear();
    }
    if fits(m) {
        return;
    }
    if let Some(scope) = &mut m.calculation_steps[0].definition {
        scope.join_notes.clear();
    }
    if !fits(m) {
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

pub(in crate::code2book) fn join_note(m: &Material, line: usize) -> Option<String> {
    let guide = m.calculation_steps.first()?;
    if guide.function != m.symbol {
        return None;
    }
    Some(guide.definition.as_ref()?.join_notes.get(&line)?.note())
}

// A lexical join, not a proof of runtime reachability. Only follow siblings
// in the same compound statement. Calls may still fail or never return.
fn join(raw: &str, node: Node<'_>) -> Option<continuation::Join> {
    if node.parent()?.kind() != "compound_statement"
        || node.child_by_field_name("alternative").is_some()
    {
        return None;
    }
    let body = node.child_by_field_name("consequence")?;
    let row = node.start_position().row;
    if body.kind() != "compound_statement"
        || body.start_position().row != row
        || !raw[..node.start_byte()]
            .rsplit('\n')
            .next()?
            .trim()
            .is_empty()
    {
        return None;
    }
    let children = argument_paths::children(body)?;
    if !children.iter().all(|n| {
        matches!(
            n.kind(),
            "expression_statement" | "declaration" | "return_statement"
        )
    }) {
        return None;
    }
    let start = children.first()?.start_position().row + 1;
    let end = children.last()?.end_position().row + 1;
    if start <= row + 1 || end >= body.end_position().row + 1 {
        return None;
    }
    let condition = fragment(raw, node.child_by_field_name("condition")?)?;
    let mut prev = node.prev_named_sibling()?;
    while matches!(
        prev.kind(),
        "expression_statement" | "declaration" | "comment"
    ) {
        prev = prev.prev_named_sibling()?;
    }
    if prev.kind() != "if_statement" || prev.child_by_field_name("alternative").is_some() {
        return None;
    }
    let earlier = prev.child_by_field_name("consequence")?;
    if earlier.kind() != "compound_statement"
        || !argument_paths::children(earlier)?
            .iter()
            .all(|n| match n.kind() {
                "expression_statement" | "declaration" => true,
                "if_statement" => n.child_by_field_name("alternative").is_none(),
                _ => false,
            })
    {
        return None;
    }
    let prior = prev.start_position().row + 1;
    let stop = earlier.end_position().row + 1;
    let earlier_children = argument_paths::children(earlier)?;
    let tail_guard = earlier_children
        .last()
        .filter(|stmt| stmt.kind() == "if_statement")
        .map(|stmt| stmt.start_position().row + 1);
    Some(continuation::Join::Structured(continuation::Guard {
        prior,
        prior_end: stop,
        tail_guard,
        guard: row + 1,
        condition,
        body_start: start,
        body_end: end,
    }))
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
    let mut decisions = Vec::new();
    let mut join_notes = BTreeMap::new();
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        let line = node.start_position().row + 1;
        if node.kind() == "if_statement" && (source.start..=source.end).contains(&line) {
            decisions.extend(decision::extract(raw, node, source));
            if let Some(note) = join(raw, node) {
                join_notes.insert(line, note);
            }
        }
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
    if steps.is_empty() {
        return None;
    }
    let (paths, exit_paths) = paths::collect(raw, body, source).unwrap_or_default();
    Some(Guide {
        function: source.symbol.clone(),
        definition: Some(Scope {
            start: span.start,
            end: span.end,
            returns,
            join_notes,
            decisions,
            sites: sites::index(raw, body),
            paths,
            exit_paths,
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
    fn sibling_guard_note_survives_replay_and_rejects_exclusive_path_claims() {
        let raw = "int choose(int n) {\n if (!n) {\n  if (slow()) return 0;\n }\n check(n);\n if (flag(n)) {\n  n++;\n }\n return n;\n}";
        let mut src = source();
        src.start = 6;
        src.end = 8;
        src.definition.as_mut().unwrap().end = 10;
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = src.start;
        m.code = raw.lines().skip(5).take(3).map(str::to_owned).collect();
        m.symbol = src.symbol.clone();
        include(raw, &src, &mut m);
        let note = review_calls::base_call_note(&m, 6).unwrap();
        assert!(note.contains("第 2 行") && note.contains("跳过") && note.contains("第 7 行"));
        assert!(note.contains("flag(n)"));
        assert_eq!(article_text_error(&note), None);
        let replay: Material = decode(&compact(&m).unwrap()).unwrap();
        assert!(article_contract::ArticleContract::fixed_note(
            &replay,
            6,
            &json!(note)
        ));
        assert_eq!(article_contract::note_error(&replay, 6, &note), None);
        assert!(
            article_contract::note_error(&replay, 6, "只有进入前一个分支才会到这里。").is_some()
        );
        for other in [
            raw.replace("if (slow()) return 0;", "return 0;"),
            raw.replace("check(n);", "return 1;"),
            raw.replace("check(n);", "else check(n);"),
            raw.replace("n++;", "here: n++;"),
        ] {
            let guide = trace(&other, &src).unwrap();
            assert!(guide.definition.unwrap().join_notes.is_empty());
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
