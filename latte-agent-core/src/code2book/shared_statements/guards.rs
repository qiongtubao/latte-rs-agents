//! Local branch evidence only. Reaching the test is a prerequisite;
//! the test alone never proves that an input reaches this point.
use super::*;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Guard {
    // Preserve the single-test wire representation for old snapshots.
    #[serde(flatten)]
    first: Test,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    also: Vec<Test>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Test {
    line: usize,
    flag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compare_zero: Option<String>,
    required: bool,
}

// A selected AND requires every operand. A rejected OR excludes every
// operand. In the other two cases no individual operand is mandatory.
fn required_tests(
    n: Node<'_>,
    raw: &str,
    line: usize,
    required: bool,
    out: &mut Vec<Test>,
    depth: u8,
) {
    if depth == 0 || out.len() >= 8 || n.has_error() {
        return;
    }
    let child = |field| n.child_by_field_name(field);
    let text = |node: Node<'_>| &raw[node.byte_range()];
    let op = child("operator").map(text);
    let mut descend =
        |node: Node<'_>, state| required_tests(node, raw, line, state, out, depth - 1);
    match n.kind() {
        "parenthesized_expression" => {
            if let Some(inner) = n.named_child(0) {
                descend(inner, required)
            }
        }
        "unary_expression" if op == Some("!") => {
            if let Some(arg) = child("argument") {
                descend(arg, !required)
            }
        }
        "call_expression" if matches!(child("function").map(text), Some("likely" | "unlikely")) => {
            if let Some(args) = child("arguments").and_then(argument_paths::children) {
                if let [arg] = args.as_slice() {
                    descend(*arg, required);
                }
            }
        }
        "binary_expression"
            if matches!((op, required), (Some("&&"), true) | (Some("||"), false)) =>
        {
            if let (Some(left), Some(right)) = (child("left"), child("right")) {
                descend(left, required);
                descend(right, required);
            }
        }
        "binary_expression" if matches!(op, Some(">" | "<" | ">=" | "<=" | "==" | "!=")) => {
            let (Some(left), Some(right)) = (child("left"), child("right")) else {
                return;
            };
            let flag = text(left).split_whitespace().collect::<String>();
            if flag.len() <= 100
                && TARGET.is_match(&flag)
                && right.kind() == "number_literal"
                && text(right) == "0"
            {
                out.push(Test {
                    line,
                    flag,
                    compare_zero: op.map(str::to_owned),
                    required,
                });
            }
        }
        "identifier" | "field_expression" => {
            let flag = text(n).split_whitespace().collect::<String>();
            if flag.len() <= 100 && TARGET.is_match(&flag) {
                out.push(Test {
                    line,
                    flag,
                    compare_zero: None,
                    required,
                });
            }
        }
        _ => {}
    }
}

// Cross only a straight-line prefix. A direct return removes one edge.
// Labels, arbitrary calls, loops and unmodelled control flow end the walk.
fn straight(stmt: Node<'_>, raw: &str, changed: &mut BTreeSet<String>) -> bool {
    if stmt.kind() != "expression_statement" || stmt.has_error() {
        return false;
    }
    let Some(expr) = stmt.named_child(0) else {
        return false;
    };
    if expr.kind() == "call_expression" {
        if !expr
            .child_by_field_name("function")
            .is_some_and(|f| &raw[f.byte_range()] == "assert")
        {
            return false;
        }
        let mut pending = vec![expr];
        while let Some(node) = pending.pop() {
            if matches!(node.kind(), "assignment_expression" | "update_expression")
                || (node != expr && node.kind() == "call_expression")
            {
                return false;
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        return true;
    }
    if expr.kind() != "assignment_expression"
        || !expr
            .child_by_field_name("operator")
            .is_some_and(|op| &raw[op.byte_range()] == "=")
        || !expr
            .child_by_field_name("right")
            .is_some_and(|right| literal(&raw[right.byte_range()]))
    {
        return false;
    }
    let Some(left) = expr.child_by_field_name("left") else {
        return false;
    };
    let name = &raw[left.byte_range()];
    if !TARGET.is_match(name) || name.starts_with('*') {
        return false;
    }
    changed.insert(name.to_owned());
    true
}

pub(super) fn guard(stmt: Node<'_>, raw: &str) -> Option<Guard> {
    let mut tests: Vec<Test> = Vec::new();
    let mut changed = BTreeSet::new();
    let mut arm = stmt;
    'path: for _ in 0..16 {
        let Some(parent) = arm.parent() else { break };
        let (branch, positive) = match parent.kind() {
            "compound_statement" => {
                let mut prev = arm.prev_named_sibling();
                let mut budget = 16;
                while let Some(node) = prev {
                    if budget == 0 || tests.len() >= 8 {
                        break 'path;
                    }
                    budget -= 1;
                    prev = node.prev_named_sibling();
                    if node.kind() == "comment" || straight(node, raw, &mut changed) {
                        continue;
                    }
                    if calculation_steps::callers::exit_statement(node).is_some()
                        && !node.has_error()
                    {
                        if let Some(cond) = node.child_by_field_name("condition") {
                            required_tests(
                                cond,
                                raw,
                                node.start_position().row + 1,
                                false,
                                &mut tests,
                                16,
                            );
                        }
                    } else {
                        break 'path;
                    }
                }
                arm = parent;
                continue;
            }
            "else_clause" => (parent.parent()?, false),
            "if_statement" if parent.child_by_field_name("consequence") == Some(arm) => {
                (parent, true)
            }
            _ => break,
        };
        if branch.kind() != "if_statement" || branch.has_error() {
            break;
        }
        required_tests(
            branch.child_by_field_name("condition")?,
            raw,
            branch.start_position().row + 1,
            positive,
            &mut tests,
            16,
        );
        arm = branch;
    }
    // A later reference may describe the updated value rather than the
    // value read at the branch. Do not reject it on ambiguous evidence.
    tests.retain(|test| {
        !changed.iter().any(|name| {
            test.flag == *name
                || test
                    .flag
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('.') || rest.starts_with("->"))
        })
    });
    tests.sort_by_key(|test| test.line);
    tests.dedup();
    if tests.is_empty() {
        return None;
    }
    Some(Guard {
        first: tests.remove(0),
        also: tests,
    })
}

impl Guard {
    fn tests(&self) -> impl Iterator<Item = &Test> {
        std::iter::once(&self.first).chain(&self.also)
    }
    fn note(&self, line: usize, write: &Write) -> String {
        let checks = self
            .tests()
            .map(|test| {
                format!(
                    "第 {} 行判断时 {}{} 为{}",
                    test.line,
                    test.flag,
                    test.compare_zero
                        .as_ref()
                        .map(|op| format!(" {op} 0"))
                        .unwrap_or_default(),
                    if test.required { "真" } else { "假" }
                )
            })
            .collect::<Vec<_>>()
            .join("，且");
        format!(
            "执行第 {line} 行的 {} = {}，必须在{checks}。",
            write.target, write.value
        )
    }
}

// Read each pinned file once per projection and reuse its parsed definitions
// across all slices. Legacy outlines and task snapshots stay untouched.
pub(in crate::code2book) fn guides(cwd: &Path, book: &Book) -> BTreeMap<String, Vec<String>> {
    let mut files = BTreeMap::<&str, Vec<&Article>>::new();
    for a in outline_articles(&book.outline) {
        if a.coverage.is_some() && super::supports(&a.source.path) {
            files.entry(&a.source.path).or_default().push(a);
        }
    }
    let mut notes = BTreeMap::<String, Vec<String>>::new();
    for (path, articles) in files {
        let Ok(raw) = pinned_source_text(cwd, &book.revision, path, MAX_TARGET_SOURCE_BYTES) else {
            continue;
        };
        let Some((sites, tree)) = parse(path, &raw) else {
            continue;
        };
        let mut seen = BTreeSet::new();
        for a in articles {
            let Some(site) = defining_site(&sites, &a.source) else {
                continue;
            };
            if let Some(note) = site.syntax_node(&tree).and_then(|f| boundary::note(a, f, &raw)) {
                notes.entry(a.key.clone()).or_default().push(note);
            }
            for (line, input) in inputs::collect(&book.outline, a, &raw, &sites, &tree) {
                notes
                    .entry(a.key.clone())
                    .or_default()
                    .push(input.note(line, &a.source.symbol));
            }
            // Each slice has a different entry point, even in the same function.
            if let Some(note) = return_facts::branches::prior_return_note(&raw, &a.source) {
                notes.entry(a.key.clone()).or_default().push(note);
            }
            if graph_language(path) != Ok("c") {
                continue;
            }
            if let Some(f) = site.syntax_node(&tree) {
                for note in super::exits::notes(a, f, &raw) {
                    notes.entry(a.key.clone()).or_default().push(note);
                }
            }
            if !seen.insert(site.byte_end()) {
                continue;
            }
            let Some(function) = site.syntax_node(&tree) else {
                continue;
            };
            for (line, write) in collect(&book.outline, a, function, &raw).writes {
                if let Some(g) = &write.guard {
                    notes
                        .entry(write.lesson.clone())
                        .or_default()
                        .push(g.note(line, &write));
                }
            }
        }
    }
    notes
}

static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"^(?:当)?\s*([A-Za-z_][.A-Za-z_0-9>→\-]*)\s*为\s*(真|假|true|false|0|1)(?:时)?[，,]?\s*",
        r"(?:会|将|必定|一定)?执行第\s*([0-9]+)\s*行(?:的(?:写入|赋值))?$"
    ))
    .unwrap()
});

fn claims<'a>(
    condition: &'a str,
    observe: &'a str,
) -> impl Iterator<Item = (String, bool, usize)> + 'a {
    let pair = format!(
        "{}，{}",
        condition.trim_end_matches('。'),
        observe.trim_end_matches('。')
    );
    let parse = |s: &str| {
        let hit = CLAIM.captures(s.trim())?;
        Some((
            hit[1].replace('→', "->"),
            matches!(&hit[2], "真" | "true" | "1"),
            hit[3].parse().ok()?,
        ))
    };
    parse(&pair)
        .into_iter()
        .chain(observe.split(['。', '；', '\n']).filter_map(parse))
}

pub(in crate::code2book) fn experiment<'a>(
    article: &Article,
    condition: &str,
    observe: &str,
    raw: impl FnOnce() -> Option<&'a str>,
) -> Option<String> {
    if !observe.contains("执行第") {
        return None;
    }
    let mut claims = claims(condition, observe).peekable();
    claims.peek()?;
    let raw = raw()?;
    let sites = symbols::index("c", raw).ok()?;
    let tree = return_facts::parse_c(raw)?;
    let function = defining_site(&sites, &article.source)?.syntax_node(&tree)?;
    let index = collect_slices(&[article], function, raw);
    for (flag, value, line) in claims {
        if article
            .supporting_sources
            .iter()
            .any(|s| s.path != article.source.path && (s.start..=s.end).contains(&line))
        {
            continue;
        }
        if let Some(reason) = index
            .writes
            .get(&line)
            .and_then(|w| contradiction(w, line, &flag, value))
        {
            return Some(reason);
        }
    }
    None
}

pub(super) fn prose(m: &Material, text: &str) -> Option<String> {
    for (flag, value, line) in claims("", text) {
        if article_contract::locations::overlaps_other_file(m, line) {
            continue;
        }
        let Some(w) = m.shared_writes.get(&line) else {
            continue;
        };
        if let Some(reason) = contradiction(w, line, &flag, value) {
            return Some(reason);
        }
    }
    None
}

fn contradiction(write: &Write, line: usize, flag: &str, value: bool) -> Option<String> {
    let guard = write.guard.as_ref()?;
    let mut states = guard.tests().filter(|test| test.flag == flag).map(|test| {
        // Nonzero is not necessarily positive. Unknown comparisons
        // cannot prove a contradiction, even if another test can.
        let outcome = match test.compare_zero.as_deref() {
            None | Some("!=") => value,
            Some("==") => !value,
            Some(">" | "<") if !value => false,
            Some(">=" | "<=") if !value => true,
            _ => return false,
        };
        outcome != test.required
    });
    (states.next()? && states.all(|excluded| excluded)).then(|| guard.note(line, write))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn article() -> Article {
        serde_json::from_value(
            json!({"key":"publish","title":"结果","question":"何时写入？",
            "source":{"path":"demo.c","symbol":"publish","start":1,"end":7}}),
        )
        .unwrap()
    }
    const CODE:&str="void publish(struct options *opts, int *out) {\n if (!opts->ready) {\n  *out = 0;\n } else {\n  *out = 1;\n }\n}";
    #[test]
    fn pairs_true_and_false_arms_without_forcing_an_open_observation() {
        let a = article();
        let check = |c, o| experiment(&a, c, o, || Some(CODE));
        assert!(check("opts->ready 为真", "执行第 3 行的赋值")
            .unwrap()
            .contains("为假"));
        assert!(check("opts→ready 为假", "执行第 5 行")
            .unwrap()
            .contains("为真"));
        assert!(check("opts->ready 为真", "执行第 5 行").is_none());
        assert!(check("opts->ready 为真", "观察是否执行第 3 行").is_none());
        assert!(check("other 为真", "执行第 3 行").is_none());
        assert!(check("", "opts->ready 为真时执行第 3 行？").is_none());
        let index = collect_slices(
            &[&a],
            return_facts::definition(&return_facts::parse_c(CODE).unwrap(), CODE, "publish")
                .unwrap(),
            CODE,
        );
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.shared_writes = index.writes;
        assert!(conflict(&m, "opts->ready 为真时执行第 3 行。").is_some());
        assert!(conflict(&m, "opts->ready 为假时执行第 3 行。").is_none());
    }
    #[test]
    fn nested_exits_and_short_circuit_arms_supply_only_mandatory_tests() {
        let raw="void publish(int ready, int stop, int size) {\n if (stop || !ready) return;\n if (active && unlikely(size > 0)) {\n  if (!blocked) {\n   assert(ready);\n   state.flag = true;\n   state.count = 1;\n  }\n }\n}";
        let mut a = article();
        a.source.end = 10;
        let check = |flag: &str| experiment(&a, flag, "执行第 7 行的写入", || Some(raw));
        for forbidden in [
            "stop 为真",
            "ready 为假",
            "active 为假",
            "blocked 为真",
            "size 为 0",
        ] {
            let note = check(forbidden).unwrap_or_else(|| panic!("{forbidden}"));
            assert!(note.contains("size > 0") && note.contains("state.count = 1"));
        }
        for allowed in [
            "stop 为假",
            "ready 为真",
            "active 为真",
            "blocked 为假",
            "size 为 1",
        ] {
            assert!(check(allowed).is_none());
        }
        let other = raw.replace("stop || !ready", "stop && !ready");
        assert!(experiment(&a, "stop 为真", "执行第 7 行", || Some(&other)).is_none());
        let other = raw.replace("active && unlikely", "active || unlikely");
        assert!(experiment(&a, "active 为假", "执行第 7 行", || Some(&other)).is_none());
        let changed = raw.replace("state.flag = true;", "active = false;");
        assert!(experiment(&a, "active 为假", "执行第 7 行", || Some(&changed)).is_none());
        let other = raw.replace("return;", "reset();");
        assert!(experiment(&a, "stop 为真", "执行第 7 行", || Some(&other)).is_none());
    }

    #[test]
    fn old_guard_decodes_and_path_does_not_cross_a_label() {
        let old = json!({"line":2,"flag":"open","required":true});
        let g: Guard = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(json!(g), old);
        let raw = "void publish(int open) {\n if (!open) return;\n again:\n *out = 1;\n}";
        let mut a = article();
        a.source.end = 5;
        assert!(experiment(&a, "open 为假", "执行第 4 行", || Some(raw)).is_none());
    }

    #[test]
    fn skip_ambiguous_alternatives_and_intervening_calls() {
        for raw in [
            CODE.replace("!opts->ready", "!opts->ready || retry"),
            CODE.replace("*out = 0;", "change(opts);\n  *out = 0;"),
        ] {
            let tree = return_facts::parse_c(&raw).unwrap();
            let func = return_facts::definition(&tree, &raw, "publish").unwrap();
            let writes = collect_slices(&[&article()], func, &raw).writes;
            assert!(writes.values().all(|w| w.value != "0"));
        }
    }
}
