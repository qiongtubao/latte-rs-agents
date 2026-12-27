//! A candidate implementation can invalidate an unqualified guarantee.
//! It does not establish dispatch, build configuration or runtime reachability.
use super::*;
use std::sync::LazyLock;

pub(super) fn boolean_argument<'s>(site: &symbols::Site, raw: &'s str) -> Option<&'s str> {
    let arg = site
        .call_expression(raw)?
        .strip_prefix(&site.name)?
        .trim()
        .strip_prefix('(')?
        .strip_suffix(')')?
        .trim();
    matches!(arg, "true" | "false").then_some(arg)
}

static NEVER: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?P<callee>[A-Za-z_][A-Za-z0-9_]*)\(\s*(?P<value>true|false)\s*\)\s*",
        r"(?:在\s*(?P<flag>[A-Za-z_][A-Za-z0-9_]*)\(\)\s*为(?:真|true)时\s*)?",
        r"(?:不会|不可能|绝不)返回\s*(?P<result>NULL|true|false)(?:[^A-Za-z0-9_]|$)"
    ))
    .unwrap()
});

pub(in crate::code2book) fn check(
    lines: &mut ReferenceLines<'_>,
    survey: &Survey,
    article: &Article,
    text: &str,
) -> Option<String> {
    let cwd = lines.cwd?;
    let route = survey.route.as_ref()?;
    if route.boolean_callees.is_empty() || !text.contains("返回") {
        return None;
    }
    for hit in NEVER.captures_iter(text) {
        let matched = hit.get(0)?;
        if matched.as_str().ends_with(['？', '?']) {
            continue;
        }
        let clause = text[..matched.start()]
            .rsplit(['。', '！', '？', '；', '\n'])
            .next()?;
        if [
            "平台",
            "配置",
            "实现",
            "版本",
            "构建",
            "仅限",
            "假设",
            "是否",
            "如果",
            "并非",
            "不能说",
        ]
        .iter()
        .any(|w| clause.contains(w))
        {
            continue;
        }
        let (callee, value, result) = (&hit["callee"], &hit["value"], &hit["result"]);
        let flag = hit.name("flag").map(|m| m.as_str());
        let Some(paths) = route.boolean_callees.get(callee) else {
            continue;
        };
        let source = &article.source;
        if graph_language(&source.path).ok()? != "c" {
            continue;
        }
        let raw = lines.pinned(cwd, survey, &source.path).ok()?;
        let sites = symbols::index("c", raw).ok()?;
        let owner = defining_site(&sites, source)?;
        let cited = |s: &&symbols::Site| {
            owner.contains_call(s) && source.start <= s.start && s.end <= source.end
        };
        if !sites
            .iter()
            .filter(cited)
            .any(|s| s.name == callee && boolean_argument(s, raw) == Some(value))
            || flag.is_some_and(|f| !sites.iter().filter(cited).any(|s| s.name == f))
        {
            continue;
        }
        for path in paths.iter().take(8) {
            let Ok(raw) = lines.pinned(cwd, survey, path) else {
                continue;
            };
            if let Some((line, guard)) = witness(raw, callee, value, flag, result) {
                return Some(format!("固定版本 {path}:{line} 的 {callee} 在 {guard} 分支显式返回 {result}。请限定适用实现或说明该分支条件，不能据此断定当前构建实际执行了该分支"));
            }
        }
    }
    None
}

fn witness(
    raw: &str,
    callee: &str,
    value: &str,
    flag: Option<&str>,
    result: &str,
) -> Option<(usize, String)> {
    let sites = symbols::index("c", raw).ok()?;
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == callee);
    let site = defs.next()?;
    if defs.next().is_some() {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let func = site.syntax_node(&tree)?;
    let params = argument_paths::parameters(func)?;
    let [param] = params.as_slice() else {
        return None;
    };
    let text = |n: tree_sitter::Node<'_>| n.utf8_text(raw.as_bytes()).ok();
    let name = text(param.child_by_field_name("declarator")?)?;
    let expected = if value == "false" {
        format!("!{name}")
    } else {
        name.to_string()
    };
    let predicate = flag.map(|f| format!("{f}()"));
    let body = func.child_by_field_name("body")?;
    for stmt in argument_paths::children(body)? {
        // A prior control transfer or reassignment can invalidate the
        // substitution of the caller's literal into this guard.
        if matches!(stmt.kind(), "declaration" | "expression_statement") {
            if changes_parameter(stmt, raw, name) {
                return None;
            }
            continue;
        }
        let exit = calculation_steps::callers::exit_statement(stmt)?;
        if exit.named_child(0).and_then(text) != Some(result) {
            return None;
        }
        let cond = stmt.child_by_field_name("condition")?;
        let mut terms = Vec::new();
        conjunction(cond, raw, &mut terms)?;
        // Restrict evidence to the claimed flag, the actual argument and
        // optionally one explicit null test. Never infer a branch from OR.
        if !terms.contains(&expected) || predicate.as_ref().is_some_and(|p| !terms.contains(p)) {
            return None;
        }
        if !terms.iter().all(|term| {
            term == &expected
                || predicate.as_ref() == Some(term)
                || term
                    .strip_suffix("==NULL")
                    .is_some_and(|id| id != name && identifier(id))
                || (predicate.is_none() && term.strip_suffix("()").is_some_and(identifier))
        }) {
            return None;
        }
        return Some((
            exit.start_position().row + 1,
            text(cond)?.split_whitespace().collect::<Vec<_>>().join(" "),
        ));
    }
    None
}

fn changes_parameter(node: tree_sitter::Node<'_>, raw: &str, name: &str) -> bool {
    let target = match node.kind() {
        "assignment_expression" => node.child_by_field_name("left"),
        "update_expression" | "pointer_expression" => node.child_by_field_name("argument"),
        _ => None,
    };
    if target.is_some_and(|n| crate::learn_cite::contains_word(&raw[n.byte_range()], name)) {
        return true;
    }
    let mut cursor = node.walk();
    let changed = node
        .named_children(&mut cursor)
        .any(|n| changes_parameter(n, raw, name));
    changed
}

fn conjunction(n: tree_sitter::Node<'_>, raw: &str, out: &mut Vec<String>) -> Option<()> {
    if n.kind() == "parenthesized_expression" {
        return conjunction(n.named_child(0)?, raw, out);
    }
    if n.child_by_field_name("operator")
        .is_some_and(|op| &raw[op.byte_range()] == "&&")
    {
        conjunction(n.child_by_field_name("left")?, raw, out)?;
        return conjunction(n.child_by_field_name("right")?, raw, out);
    }
    out.push(raw[n.byte_range()].split_whitespace().collect());
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const IMPL: &str = "void *lookup(bool create) {\n if (active() && !create && slot == NULL) return NULL;\n return slot;\n}";
    #[test]
    fn only_a_matching_explicit_exit_can_challenge_a_claim() {
        assert_eq!(
            witness(IMPL, "lookup", "false", Some("active"), "NULL")
                .unwrap()
                .0,
            2
        );
        assert!(witness(IMPL, "lookup", "true", Some("active"), "NULL").is_none());
        assert!(witness(IMPL, "lookup", "false", Some("other"), "NULL").is_none());
        for other in [
            IMPL.replace("&&", "||"),
            IMPL.replace("if (", "create = true; if ("),
            IMPL.replace("if (", "if (!create) return slot; if ("),
            IMPL.replace("return NULL;", "/* return NULL; */ return slot;"),
            IMPL.replace("!create", "create"),
            format!("{IMPL}\n{IMPL}"),
        ] {
            assert!(witness(&other, "lookup", "false", Some("active"), "NULL").is_none());
        }
    }

    #[test]
    fn ambiguous_variants_use_pinned_definitions_and_repair_only_the_claim() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        for (path, raw) in [
            (
                "entry.c",
                "void *entry(void) {\n if (!active()) return NULL;\n return lookup(false);\n}",
            ),
            ("first.h", "void *lookup(bool create) { return slot; }"),
            ("second.h", IMPL),
        ] {
            std::fs::write(cwd.join(path), raw).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "Pin variants",
            ],
        )
        .unwrap();
        std::fs::write(cwd.join("second.h"), "").unwrap();
        let raw = survey_pinned(cwd, "").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let draft = json!({"title":"书","promise":"目标","parts":[{"title":"编","goal":"目标",
            "chapters":[{"key":"chapter","title":"章","goal":"目标","articles":[{"key":"entry",
                "title":"入口","question":"lookup(false) 在 active() 为真时不会返回 NULL。",
                "source":{"path":"entry.c","symbol":"entry","start":1,"end":4}}]}]}]})
        .to_string();
        let outline: Outline = decode(&draft).unwrap();
        let article = outline_articles(&outline).next().unwrap();
        let mut lines = ReferenceLines::new(Some(cwd));
        let mut validate = |text| check(&mut lines, &survey, article, text);
        let reason = validate(&article.question).unwrap();
        assert!(reason.contains("second.h:2"));
        let check = format!("VERDICT: REJECT\n文章 entry 的 question {reason}");
        let repair = outline_repair_for(cwd, &draft, None, Some(&check), Some(&raw)).unwrap();
        assert_eq!(repair.issues.len(), 1);
        assert_eq!(repair.issues[0].target, "articles.entry.question");
        for text in [
            "lookup(false) 在 active() 为真时可能返回 NULL。",
            "当前平台的 lookup(false) 在 active() 为真时不会返回 NULL。",
            "lookup(false) 不会返回 NULL？",
            "lookup(false) 不会返回 true。",
            "lookup(true) 在 active() 为真时不会返回 NULL。",
        ] {
            assert!(validate(text).is_none());
        }
    }
}
