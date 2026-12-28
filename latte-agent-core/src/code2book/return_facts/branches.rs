//! Bounded local control flow, starting at an explicit test. No inference
//! about entry reachability, build configuration or the value of a call.
use super::*;

#[derive(Clone, Serialize)]
struct Exit {
    line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expression: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum Edge {
    Return(Exit),
    Test { test: usize },
}

#[derive(Serialize)]
struct Decision {
    line: usize,
    condition: String,
    when_true: Edge,
    when_false: Edge,
}

struct Flow {
    tests: BTreeMap<usize, Decision>,
    end: usize,
}

impl Flow {
    // Preserve existing projections and prompt digests for linear tails.
    fn evidence(&self) -> Value {
        let mut guards = Vec::new();
        let mut tests = self.tests.values().peekable();
        while let Some(test) = tests.next() {
            let Edge::Return(exit) = &test.when_true else {
                break;
            };
            let next = match (&test.when_false, tests.peek()) {
                (Edge::Test { test }, Some(next)) if *test == next.line => *test,
                (Edge::Return(end), None) => end.line,
                _ => break,
            };
            guards.push(json!({"line":test.line,"condition":test.condition,
                "when_true":exit,"when_false_next":next}));
            if let Edge::Return(last) = &test.when_false {
                return json!({"guards":guards,"fallthrough":last});
            }
        }
        json!({"entry_test":self.tests.keys().next(),"decisions":self.tests.values().collect::<Vec<_>>()})
    }

    // Follow every possible successor. An unknown return or a second
    // site for the same result makes a line-level contradiction unprovable.
    fn unique_exit(&self, line: usize, result: bool) -> Option<usize> {
        let mut work = vec![Edge::Test { test: line }];
        let mut visited = BTreeSet::new();
        let mut exits = BTreeSet::new();
        while let Some(edge) = work.pop() {
            match edge {
                Edge::Test { test } if visited.insert(test) => {
                    let branch = self.tests.get(&test)?;
                    work.extend([branch.when_true.clone(), branch.when_false.clone()]);
                }
                Edge::Test { .. } => {}
                Edge::Return(exit) => {
                    if exit.value? == result {
                        exits.insert(exit.line);
                    }
                }
            }
        }
        (exits.len() == 1).then(|| *exits.first().unwrap())
    }
}

struct Builder<'a> {
    code: &'a str,
    start: usize,
    lang: &'a str,
    graph: Flow,
}

fn single(node: Node<'_>) -> Option<Node<'_>> {
    let parts = argument_paths::children(node)?;
    let [one] = parts.as_slice() else { return None };
    Some(*one)
}

fn statements(block: Node<'_>) -> Option<Vec<Node<'_>>> {
    if !matches!(
        block.kind(),
        "compound_statement" | "block" | "statement_block"
    ) {
        return None;
    }
    let parts = argument_paths::children(block)?;
    match parts.as_slice() {
        [list] if list.kind() == "statement_list" => argument_paths::children(*list),
        _ => Some(parts),
    }
}

fn operand<'a>(code: &'a str, node: Node<'_>) -> Option<&'a str> {
    if node.start_position().row != node.end_position().row {
        return None;
    }
    let mut expr = single(node)?;
    if expr.kind() == "expression_list" {
        expr = single(expr)?;
    }
    while expr.kind() == "parenthesized_expression" {
        expr = single(expr)?;
    }
    let text = &code[expr.byte_range()];
    if text.len() > 256 {
        return None;
    }
    Some(text)
}

fn returned(code: &str, lang: &str, start: usize, node: Node<'_>) -> Option<Exit> {
    let text = operand(code, node)?;
    let value = match (lang, text) {
        ("python", "True") => Some(true),
        ("python", "False") => Some(false),
        ("python", _) => None,
        _ => text.parse::<bool>().ok(),
    };
    Some(Exit {
        line: start + node.start_position().row,
        value,
        expression: value.is_none().then(|| text.into()),
    })
}

// A literal belongs to its own statement, independently of whether a
// complete suffix can be reconstructed or the statement is reachable.
pub(in crate::code2book) fn literal_return<'a>(
    code: &'a str,
    lang: &str,
    node: Node<'_>,
) -> Option<&'a str> {
    if !matches!(node.kind(), "return_statement" | "return_expression") {
        return None;
    }
    let text = operand(code, node)?;
    // Source spelling only. Do not evaluate macros, implicit conversions,
    // type suffixes, octal notation, or shadowable library constructors.
    let known = match text {
        "true" | "false" => lang != "python",
        "True" | "False" | "None" => lang == "python",
        "NULL" => matches!(lang, "c" | "cpp"),
        "nullptr" => lang == "cpp",
        "nil" => lang == "go",
        "null" => matches!(lang, "javascript" | "typescript" | "tsx"),
        _ => text.parse::<i64>().is_ok_and(|n| n.to_string() == text),
    };
    known.then_some(text)
}

impl Builder<'_> {
    // Build backwards: a nested if without an else rejoins the next
    // statement in its enclosing block. Never skip an unknown statement.
    fn edge(&mut self, mut stmt: Node<'_>, next: Option<Edge>, depth: usize) -> Option<Edge> {
        if depth > 8 || stmt.has_error() {
            return None;
        }
        if stmt.kind() == "else_clause"
            || (stmt.kind() == "expression_statement" && self.lang == "rust")
        {
            stmt = single(stmt)?;
        }
        if let Some(body) = statements(stmt) {
            if body.is_empty() || body.len() > 5 {
                return None;
            }
            let mut continuation = next;
            for child in body.into_iter().rev() {
                continuation = Some(self.edge(child, continuation, depth + 1)?);
            }
            return continuation;
        }
        if matches!(stmt.kind(), "return_statement" | "return_expression") {
            return returned(self.code, self.lang, self.start, stmt).map(Edge::Return);
        }
        if !matches!(stmt.kind(), "if_statement" | "if_expression")
            || stmt.child_by_field_name("initializer").is_some()
        {
            return None;
        }
        let line = self.start + stmt.start_position().row;
        let condition = &self.code[stmt.child_by_field_name("condition")?.byte_range()];
        if condition.len() > 256 || self.graph.end.checked_sub(line)? >= MAX_EXCERPT {
            return None;
        }
        let children = argument_paths::children(stmt)?;
        if children.iter().any(|n| n.kind() == "elif_clause") {
            return None;
        }
        let yes = self.edge(
            stmt.child_by_field_name("consequence")?,
            next.clone(),
            depth + 1,
        )?;
        let no = match stmt.child_by_field_name("alternative") {
            Some(other) => self.edge(other, next, depth + 1)?,
            None => next?,
        };
        if self.graph.tests.len() >= 4 || self.graph.tests.contains_key(&line) {
            return None;
        }
        self.graph.tests.insert(
            line,
            Decision {
                line,
                condition: condition.into(),
                when_true: yes,
                when_false: no,
            },
        );
        Some(Edge::Test { test: line })
    }
}

// Simplify only exact C negations. A branch hint is transparent only
// under the stated assumption, never a proof of a macro definition.
fn false_edge(code: &str, test: Node<'_>) -> Option<String> {
    let mut node = unparen(test)?;
    let mut assumption = String::new();
    if node.kind() == "call_expression" {
        let name = node.child_by_field_name("function")?.utf8_text(code.as_bytes()).ok()?;
        if !matches!(name, "likely" | "unlikely") {
            return None;
        }
        assumption = format!("若 {name} 保持参数真假值，则 ");
        node = unparen(single(node.child_by_field_name("arguments")?)?)?;
    }
    let text = |field| node.child_by_field_name(field)?.utf8_text(code.as_bytes()).ok();
    match (node.kind(), text("operator")?) {
        ("binary_expression", op @ ("==" | "!=")) => {
            let inverse = if op == "==" { "!=" } else { "==" };
            Some(format!("{assumption}{} {inverse} {}", text("left")?, text("right")?))
        }
        ("unary_expression", "!") => Some(format!("{assumption}{} 为真", text("argument")?)),
        _ => None,
    }
}

#[derive(Serialize)]
struct PriorReturn {
    if_line: usize,
    condition: String,
    #[serde(rename = "到达引文所需条件")]
    required: Option<String>,
    true_returns_at: usize,
}

// Keep the original conditions for review. In reader-facing text only
// show single-line expressions, never splice a multiline C comment into a task.
pub(in crate::code2book) fn prior_return_note(raw: &str, source: &Source) -> Option<String> {
    let guards = prior_guards(raw, source, source.definition.as_ref()?)?;
    let mut note = format!("沿函数顺序执行到第 {} 行前，逐项核对提前返回。", source.start);
    for guard in guards {
        if guard.condition.contains(['\n', '\r']) {
            return None;
        }
        let _ = write!(note, "第 {} 行 {} 须为假，否则在第 {} 行返回。",
            guard.if_line, guard.condition, guard.true_returns_at);
        if let Some(required) = guard.required {
            let _ = write!(note, "{required}。");
        }
    }
    Some(note)
}

pub(in crate::code2book) fn prior_returns(raw: &str, source: &Source, span: &Definition) -> Option<Value> {
    Some(json!({"顺序执行到引文前以下判断均须为假":prior_guards(raw, source, span)?}))
}

// A top-level if ending in return rules out its true edge on sequential
// paths to a later citation. Keep the original test, including macros.
fn prior_guards(raw: &str, source: &Source, span: &Definition) -> Option<Vec<PriorReturn>> {
    if span.start == 0 || source.start <= span.start || source.end > span.end
        || span.end.checked_sub(span.start)? >= MAX_REPAIR_FUNCTION_LINES
        || graph_language(&source.path).ok()? != "c"
    {
        return None;
    }
    let code = raw.lines().take(span.end).skip(span.start - 1).collect::<Vec<_>>().join("\n");
    if code.len() > MAX_REPAIR_SOURCE_BYTES || !code.contains("return") {
        return None;
    }
    let sites = symbols::index("c", &code).ok()?;
    let mut defs = sites.iter().filter(|s| s.kind == Kind::Definition && s.name == source.symbol);
    let site = defs.next()?;
    if defs.next().is_some() || site.start != 1 || site.end != span.end - span.start + 1 {
        return None;
    }
    let tree = symbols::parser_for("c").ok()?.parse(&code, None)?;
    let body = site.syntax_node(&tree)?.child_by_field_name("body")?;
    let mut guards = Vec::new();
    for stmt in statements(body)? {
        if span.start + stmt.end_position().row >= source.start {
            break;
        }
        if stmt.kind() != "if_statement" || stmt.child_by_field_name("alternative").is_some() {
            continue;
        }
        let arm = stmt.child_by_field_name("consequence")?;
        let exit = if arm.kind() == "compound_statement" {
            let parts = statements(arm)?;
            let Some((last, prefix)) = parts.split_last() else { continue };
            if !prefix.iter().all(|n| matches!(n.kind(), "expression_statement" | "declaration")) {
                continue;
            }
            *last
        } else {
            arm
        };
        if exit.kind() == "return_statement" {
            let test = stmt.child_by_field_name("condition")?;
            let condition = test.utf8_text(code.as_bytes()).ok()?;
            guards.push(PriorReturn {
                if_line: span.start + stmt.start_position().row,
                condition: condition.into(),
                required: false_edge(&code, test),
                true_returns_at: span.start + exit.start_position().row,
            });
        }
    }
    let facts = json!({"顺序执行到引文前以下判断均须为假":guards});
    (!guards.is_empty() && facts.to_string().len() <= 1024).then_some(guards)
}

fn extract(code: &str, source: &Source, span: &Definition) -> Option<Flow> {
    if span.start == 0
        || span.end.checked_sub(span.start)? >= MAX_REPAIR_FUNCTION_LINES
        || code.len() > MAX_REPAIR_SOURCE_BYTES
        || !code.contains("return")
    {
        return None;
    }
    let lang = graph_language(&source.path).ok()?;
    let sites = symbols::index(lang, code).ok()?;
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == source.symbol);
    let site = defs.next()?;
    if defs.next().is_some() || site.start != 1 || site.end != span.end - span.start + 1 {
        return None;
    }
    let tree = symbols::parser_for(lang).ok()?.parse(code, None)?;
    let function = site.syntax_node(&tree)?;
    // A declaration macro can confuse the signature parser. The exact
    // indexed definition above and an error-free body are sufficient.
    let body = function.child_by_field_name("body")?;
    let nodes = statements(body)?;
    let (last, prior) = nodes.split_last()?;
    let end = span.start + last.end_position().row;
    let mut builder = Builder {
        code,
        start: span.start,
        lang,
        graph: Flow {
            tests: BTreeMap::new(),
            end,
        },
    };
    let mut entry = builder.edge(*last, None, 0)?;
    if matches!(&entry,Edge::Return(exit) if exit.value.is_none()) {
        return None;
    }
    for stmt in prior.iter().rev().take(4) {
        if !matches!(
            stmt.kind(),
            "if_statement" | "if_expression" | "expression_statement"
        ) {
            break;
        }
        let mark = builder.graph.tests.keys().copied().collect::<BTreeSet<_>>();
        let Some(Edge::Test { test }) = builder.edge(*stmt, Some(entry.clone()), 0) else {
            builder.graph.tests.retain(|line, _| mark.contains(line));
            break;
        };
        entry = Edge::Test { test };
    }
    let Edge::Test { test } = entry else {
        return None;
    };
    // An if/else may terminate on both arms before the trailing return.
    // Drop unreachable suffixes rather than claiming an edge to them.
    let mut work = vec![test];
    let mut reachable = BTreeSet::new();
    let mut last_line = 0;
    while let Some(line) = work.pop() {
        if !reachable.insert(line) {
            continue;
        }
        let decision = builder.graph.tests.get(&line)?;
        for successor in [&decision.when_true, &decision.when_false] {
            match successor {
                Edge::Test { test } => work.push(*test),
                Edge::Return(exit) => last_line = last_line.max(exit.line),
            }
        }
    }
    builder
        .graph
        .tests
        .retain(|line, _| reachable.contains(line));
    builder.graph.end = last_line;
    Some(builder.graph)
}

pub(super) fn context(
    raw: &str,
    code: &str,
    source: &Source,
    span: &Definition,
) -> Option<ExitEvidence> {
    let tail = extract(code, source, span)?;
    let start = *tail.tests.keys().next()?;
    let end = tail.end;
    if end <= source.end {
        return (source.start <= start).then(|| ExitEvidence::Inline(tail.evidence()));
    }
    if start > source.end.saturating_add(MAX_EXCERPT) {
        return None;
    }
    let range = Source {
        start,
        end,
        definition: Some(span.clone()),
        ..source.clone()
    };
    let lines = excerpt_from_text(raw, &range).ok()?;
    let value =
        json!({"source":range,"kind":"body_range","code":lines,"return_edges":tail.evidence()});
    (compact(&value).ok()?.len() <= MAX_REVIEW_TAIL_BYTES)
        .then_some(ExitEvidence::Supplement(value))
}

// The wording adapter only extracts explicit claims. Each claim must be
// independently contradicted by the same pinned control-flow graph.
enum Claim<'a> {
    Literal {
        line: usize,
        value: &'a str,
        expression: bool,
    },
    Exclusion {
        guard: usize,
        value: bool,
        excluded: usize,
    },
}

fn claims(text: &str) -> impl Iterator<Item = Claim<'_>> + '_ {
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，,\s])\s*(?:第\s*)?([0-9]+)\s*行",
            r"(?:\s*(?:直接)?(返回表达式为|返回|return\s+)\s*(true|false|True|False|NULL|nullptr|nil|null|None|-?(?:0|[1-9][0-9]{0,18}))\s*$",
            r"|[^0-9]{0,64}?(?:则|就)(?:直接|会)?返回\s*(true|false)\s*[，,]\s*",
            r"(?:观察不到|不会执行到|不会走到|无法到达)\s*(?:第\s*)?([0-9]+)\s*行\s*的?\s*(?:返回|return))"
        )).unwrap()
    });
    text.split_inclusive(['。', '；', ';', '？', '?', '\n'])
        .filter(|s| !s.ends_with(['？', '?']))
        .flat_map(|s| CLAIM.captures_iter(s.trim_end_matches(['。', '；', ';', '\n'])))
        .filter_map(|hit| {
            let line = hit[1].parse().ok()?;
            if let Some(value) = hit.get(3) {
                // A comma can introduce a hypothetical or a quoted correction.
                if hit.get(0)?.start() != 0 {
                    return None;
                }
                return Some(Claim::Literal {
                    line,
                    value: value.as_str(),
                    expression: &hit[2] != "返回",
                });
            }
            Some(Claim::Exclusion {
                guard: line,
                value: hit[4].parse().ok()?,
                excluded: hit[5].parse().ok()?,
            })
        })
}

pub(in crate::code2book) fn article_conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains('行') || m.local_facts.is_empty() || planning::EXPERIMENT_FILE.is_match(text)
    {
        return None;
    }
    claims(text).find_map(|claim| {
        let Claim::Literal {
            line,
            value,
            expression,
        } = claim
        else {
            return None;
        };
        let actual = match m.local_facts.get(&line)? {
            local_facts::Fact::BooleanReturn { value } => {
                if *value {
                    "true"
                } else {
                    "false"
                }
            }
            local_facts::Fact::ReturnExpression { expression, .. } => expression.as_str(),
            _ => return None,
        };
        // A runtime result can differ from a source operand (e.g. return
        // -1 in unsigned C). Only compare such operands in explicit code claims.
        let boolean = |s: &str| match s {
            "true" | "True" => Some(true),
            "false" | "False" => Some(false),
            _ => None,
        };
        let conflict = match (boolean(actual), boolean(value)) {
            (Some(a), Some(b)) => a != b,
            _ => expression && actual != value,
        };
        if !conflict || article_contract::locations::overlaps_other_file(m, line) {
            return None;
        }
        Some(format!(
            "固定版本 {}:{line} 的返回表达式为 {actual}，与所述返回 {value} 矛盾",
            m.source_path
        ))
    })
}

impl Flow {
    fn contradicts(
        &self,
        claim: Claim<'_>,
        code: &str,
        span: &Definition,
    ) -> Option<(usize, String)> {
        let (line, result, excluded) = match claim {
            Claim::Literal { line, value, .. } => {
                let value = value.parse::<bool>().ok()?;
                // Two returns on a single line cannot be distinguished by a line citation.
                let row = code.lines().nth(line.checked_sub(span.start)?)?;
                if row.matches("return").count() != 1 {
                    return None;
                }
                let actual = self
                    .tests
                    .values()
                    .flat_map(|d| [&d.when_true, &d.when_false])
                    .find_map(|edge| match edge {
                        Edge::Return(exit) if exit.line == line => exit.value,
                        _ => None,
                    })?;
                return (actual != value)
                    .then(|| (line, format!("此处返回 {actual}，与所述返回 {value} 矛盾")));
            }
            Claim::Exclusion {
                guard,
                value,
                excluded,
            } => (guard, value, excluded),
        };
        if self.unique_exit(line, result)? != excluded {
            return None;
        }
        let branch = self.tests.get(&line)?;
        let detail = match (&branch.when_true, &branch.when_false) {
            (Edge::Return(yes), Edge::Return(no)) => format!(
                "条件 {} 成立时第 {} 行返回 {}，否则第 {} 行返回 {}。",
                branch.condition, yes.line, yes.value?, no.line, no.value?
            ),
            _ => format!("从此判断返回 {result} 的路径均经过第 {excluded} 行。"),
        };
        Some((
            line,
            format!("{detail}从该判断返回 {result} 与排除第 {excluded} 行矛盾"),
        ))
    }
}

pub(in crate::code2book) fn conflict(
    code: &str,
    source: &Source,
    span: &Definition,
    text: &str,
) -> Option<String> {
    let mut candidates = claims(text).peekable();
    candidates.peek()?;
    let tail = extract(code, source, span)?;
    let (line, detail) = candidates.find_map(|claim| tail.contradicts(claim, code, span))?;
    Some(format!("固定版本 {}:{line}，{detail}", source.path))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_return_guards_before_the_citation_are_required_false() {
        let code = "
INLINE void *
alloc(int x, int adjust) {
 if (likely(x != 0)) {
  x++;
  return ptr;
 }
 if (!adjust) return NULL;
 if (x) { if (adjust) return NULL; }
 if (x != 1) return ptr;
 return NULL;
}";
        let span = Definition { start: 2, end: 12 };
        let mut source = Source {
            path: "cache.h".into(), symbol: "alloc".into(), start: 10, end: 12,
            definition: Some(span.clone()),
        };
        let facts = prior_returns(code, &source, &span).unwrap();
        assert_eq!(facts, json!({"顺序执行到引文前以下判断均须为假":[
            {"if_line":4, "condition":"(likely(x != 0))", "到达引文所需条件":"若 likely 保持参数真假值，则 x == 0", "true_returns_at":6},
            {"if_line":8, "condition":"(!adjust)", "到达引文所需条件":"adjust 为真", "true_returns_at":8}
        ]}));
        let note = prior_return_note(code, &source).unwrap();
        assert!(note.contains("第 10 行前") && note.contains("第 6 行返回"));
        assert!(note.contains("若 likely 保持参数真假值，则 x == 0"));
        assert!(note.contains("adjust 为真") && !note.contains("第 9 行"));
        source.start = 4;
        assert!(prior_return_note(code, &source).is_none());
        source.start = 10;
        source.symbol = "other".into();
        assert!(prior_returns(code, &source, &span).is_none());
    }

    #[test]
    fn distinguishes_local_return_edges_from_entry_reachability() {
        let code = "bool select(int a, int b) {\n if (!a) return true;\n if (b) {\n  return false;\n }\n return true;\n}";
        let span = Definition { start: 10, end: 16 };
        let source = Source {
            path: "src/lib.c".into(),
            symbol: "select".into(),
            start: 10,
            end: 11,
            definition: None,
        };
        let raw = format!("{}{code}", "\n".repeat(9));
        let evidence = exit_context(&raw, &source, &span).unwrap();
        assert_eq!(evidence["return_edges"]["guards"][0]["when_false_next"], 12);
        assert_eq!(
            evidence["return_edges"]["guards"][1]["when_true"]["line"],
            13
        );
        assert_eq!(evidence["return_edges"]["fallthrough"]["line"], 15);
        let conditional = code.replace("if (!a) return true;", "if (!a) return b != 0;");
        let table = extract(&conditional, &source, &span).unwrap();
        let guard = &table.evidence()["guards"][0];
        assert_eq!(guard["when_true"]["expression"], "b != 0");
        assert!(guard["when_true"]["value"].is_null());
        assert_eq!(guard["when_false_next"], 12);
        let bad = "输入非零，12 行的判断（若条件不成立则返回 true，观察不到 15 行的返回路径）";
        assert!(
            conflict(code, &source, &span, bad)
                .unwrap()
                .contains("第 13 行返回 false")
        );
        for ok in [
            bad.replace("15 行", "13 行"),
            bad.replace("12 行", "11 行"),
            bad.replace("true", "false"),
            bad.replace("则返回", "不会返回"),
            format!("{bad}？"),
        ] {
            assert!(conflict(code, &source, &span, &ok).is_none());
        }
        for other in [
            code.replace("return false;", "return true;"),
            code.replace("return false;", "return next();"),
            code.replace("if (b)", "while (b)"),
            code.replace("return true;\n}", "notify(); return true;\n}"),
        ] {
            assert!(conflict(&other, &source, &span, bad).is_none());
        }
    }
    #[test]
    fn nested_exits_and_shared_continuations_across_grammars() {
        let c =
            "bool run(bool a, bool b) {\n if (a) {\n  if (b) return true;\n }\n return false;\n}";
        let js = "function run(a, b) {\n if (a) {\n  if (b) return true;\n }\n return false;\n}";
        for (path, code) in [
            ("lib.c", c),
            (
                "macro.c",
                "PROJECT_INLINE bool run(bool a, bool b) {\n if (a) {\n  if (b) return true;\n }\n return false;\n}",
            ),
            ("lib.cpp", c),
            ("lib.js", js),
            ("lib.ts", js),
            ("lib.tsx", js),
            (
                "lib.go",
                "func run(a, b bool) bool {\n if a {\n  if b { return true }\n }\n return false\n}",
            ),
            (
                "lib.rs",
                "fn run(a: bool, b: bool) -> bool {\n if a {\n  if b { return true; }\n }\n return false;\n}",
            ),
            (
                "lib.py",
                "def run(a, b):\n    if a:\n        if b: return True\n\n    return False",
            ),
        ] {
            let span = Definition {
                start: 1,
                end: code.lines().count(),
            };
            let source = Source {
                path: path.into(),
                symbol: "run".into(),
                start: 1,
                end: 2,
                definition: None,
            };
            let flow = extract(code, &source, &span).unwrap_or_else(|| panic!("{path}"));
            assert_eq!(flow.unique_exit(2, true), Some(3), "{path}");
            assert_eq!(flow.unique_exit(2, false), Some(5), "{path}");
            assert_eq!(flow.unique_exit(3, false), Some(5), "{path}");
            let evidence = exit_context(code, &source, &span).unwrap();
            assert_eq!(evidence["return_edges"]["entry_test"], 2, "{path}");
            assert_eq!(
                evidence["return_edges"]["decisions"][0]["when_true"]["test"],
                3
            );
            assert!(
                conflict(
                    code,
                    &source,
                    &span,
                    "第 2 行条件成立则返回 true，观察不到第 3 行的返回"
                )
                .is_some()
            );
        }
    }

    #[test]
    fn competing_exits_and_unanalysed_arms_never_prove_a_unique_result() {
        let code = "bool run(int x) {\n if (x > 0) {\n  if (x > 1) return true;\n  return false;\n } else {\n  return true;\n }\n}";
        let span = Definition { start: 1, end: 8 };
        let source = Source {
            path: "test.c".into(),
            symbol: "run".into(),
            start: 1,
            end: 2,
            definition: None,
        };
        let graph = extract(code, &source, &span).unwrap();
        assert_eq!(graph.unique_exit(2, true), None);
        assert_eq!(graph.unique_exit(3, true), Some(3));
        assert_eq!(graph.unique_exit(2, false), Some(4));
        for other in [
            "while (x) return true;",
            "mutate();",
            "goto done;",
            "if (x > ) return true;",
        ] {
            assert!(
                extract(
                    &code.replace("if (x > 1) return true;", other),
                    &source,
                    &span
                )
                .is_none()
            );
        }
        let dynamic = code.replace("return false;", "return compute(x);");
        assert_eq!(
            extract(&dynamic, &source, &span)
                .unwrap()
                .unique_exit(3, true),
            None
        );
    }
}
