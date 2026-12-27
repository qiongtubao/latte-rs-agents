//! Necessary past branch outcomes, never assertions about current variable values.
use super::*;
pub(super) mod exits;

type Outcomes = BTreeMap<usize, bool>;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Call {
    requires: Outcomes,
    callee: String,
    returns: bool,
    // Required outcomes alone do not prove that taking a branch
    // necessarily reaches its return. Older receipts have no such proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct_guard: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arguments: Option<String>,
}

impl Call {
    pub(super) fn omit_details(&mut self) {
        self.end = None;
        self.arguments = None;
    }
}

pub(in crate::code2book) fn path_note(m: &Material, line: usize) -> Option<String> {
    let guide = m.calculation_steps.first()?;
    if guide.function != m.symbol {
        return None;
    }
    let paths = &guide.definition.as_ref()?.paths;
    let Some(call) = paths.get(&line) else {
        return guard_note(m, paths, line).or_else(|| argument_note(m, paths, line));
    };
    let history = call
        .requires
        .iter()
        .map(|(row, taken)| {
            let outcome = if *taken { "成立" } else { "未成立" };
            format!("第 {row} 行的条件{outcome}")
        })
        .collect::<Vec<_>>()
        .join("，");
    let exit = if call.returns {
        "，并将调用结果直接返回"
    } else {
        ""
    };
    let site = call
        .end
        .map_or_else(|| "本行".to_owned(), |end| format!("第 {line} 至 {end} 行"));
    let args = call.arguments.as_deref().unwrap_or_default();
    Some(format!(
        "执行到本行之前，{history}。{site}调用 {}{args}{exit}。",
        call.callee
    ))
}

// The first line owns the call and its control-flow proof. A continuation
// owns only the complete argument expressions written on that line. Check
// the whole statement against the saved path before binding a read-only note.
fn argument_note(m: &Material, paths: &BTreeMap<usize, Call>, line: usize) -> Option<String> {
    let (&start, call) = paths.range(..line).next_back()?;
    let end = call.end?;
    let expected = call.arguments.as_deref()?;
    if line > end || end <= start {
        return None;
    }
    let rows = m
        .code
        .get(start.checked_sub(m.start_line)?..=end.checked_sub(m.start_line)?)?;
    let raw = rows.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let statements = argument_paths::children(tree.root_node())?;
    let [stmt] = statements.as_slice() else {
        return None;
    };
    let kind = if call.returns {
        "return_statement"
    } else {
        "expression_statement"
    };
    if stmt.kind() != kind || raw[stmt.byte_range()] != *raw.trim() {
        return None;
    }
    let expr = stmt.named_child(0)?;
    let name = expr.child_by_field_name("function")?;
    if expr.kind() != "call_expression"
        || name.kind() != "identifier"
        || raw[name.byte_range()] != call.callee
        || simple_arguments(&raw, expr)? != expected
    {
        return None;
    }
    let args = argument_paths::children(expr.child_by_field_name("arguments")?)?;
    let row = line - start;
    let mut parts = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if arg.start_position().row > row || arg.end_position().row < row {
            continue;
        }
        if arg.start_position().row != row || arg.end_position().row != row {
            return None;
        }
        parts.push(format!("第 {} 个实参为 {}", i + 1, &raw[arg.byte_range()]));
    }
    if parts.is_empty() {
        return None;
    }
    let mut note = format!(
        "接续第 {start} 行对 {} 的调用，{}。",
        call.callee,
        parts.join("，")
    );
    if line == end && call.returns {
        note.push_str("调用结束后，当前函数直接返回该调用的结果。");
    }
    Some(note)
}

// A row number alone cannot bind a condition. Match the displayed if to
// the innermost lexical predicate of its pinned return, including on replay.
fn predicate(m: &Material, guard: usize, exit: usize) -> Option<&str> {
    let guide = m.calculation_steps.first()?;
    if guide.function != m.symbol || guard >= exit {
        return None;
    }
    let row = m.code.get(guard.checked_sub(m.start_line)?)?.trim();
    let condition = guide
        .steps
        .iter()
        .find(|step| step.line == exit)?
        .when
        .last()?;
    if row.strip_prefix("if")?.trim_end_matches('{').trim() != condition {
        return None;
    }
    let inner = condition.strip_prefix('(')?.strip_suffix(')')?;
    (inner.len() <= 120 && !inner.contains(['"', '\''])).then_some(inner)
}

fn guard_note(m: &Material, paths: &BTreeMap<usize, Call>, guard: usize) -> Option<String> {
    let (&line, exit) = paths
        .iter()
        .find(|(_, call)| call.direct_guard == Some(guard))?;
    if !exit.returns || exit.requires.get(&guard) != Some(&true) || line <= guard {
        return None;
    }
    let condition = predicate(m, guard, line)?;
    let span = match exit.end {
        Some(end) => format!("第 {line} 至 {end} 行"),
        None => format!("第 {line} 行"),
    };
    let mut note = format!(
        "若 {condition} 成立，{span}调用 {} 并直接返回其结果。",
        exit.callee
    );
    // Opposite requirements prove exclusion, not execution on the other path.
    if let Some((next, call)) = paths
        .range(line..)
        .find(|(_, call)| call.requires.get(&guard) == Some(&false))
    {
        note.push_str(&format!(
            "这条返回路径不会执行第 {next} 行的 {} 调用。",
            call.callee
        ));
    }
    Some(note)
}

// Bind an explicit argument claim to one exact pinned call span. Do not
// reinterpret descriptions of callee behaviour as literal argument names.
pub(super) fn argument_conflict(m: &Material, text: &str) -> Option<String> {
    let guide = m.calculation_steps.first()?;
    if let Some((_, replacement)) = misplaced_sources(m, text).first() {
        return Some(format!(
            "括注把后续调用归给了前面的条件，请按源码核对{replacement}。"
        ));
    }
    let paths = &guide.definition.as_ref()?.paths;
    if guide.function != m.symbol || paths.is_empty() || !text.contains("行") {
        return None;
    }
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:转交|调用) *([a-zA-Z_][a-zA-Z_0-9]*) *[（(]第 *([0-9]+) *(?:至|到|–|-) *([0-9]+) *行[）)]",
            r" *[，,]? *(?:并带|并传入|传入的实参是|实参为) *([a-zA-Z_][a-zA-Z_0-9]*)",
            r"(?: *(?:和|与|、) *([a-zA-Z_][a-zA-Z_0-9]*))? *(?:$|[，,])"
        )).unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        for c in CLAIM.captures_iter(sentence) {
            let (Ok(start), Ok(end)) = (c[2].parse::<usize>(), c[3].parse::<usize>()) else {
                continue;
            };
            let Some(call) = paths.get(&start) else {
                continue;
            };
            if call.callee != c[1]
                || call.end != Some(end)
                || article_contract::locations::overlaps_other_file(m, start)
                || article_contract::locations::overlaps_other_file(m, end)
            {
                continue;
            }
            let Some(args) = &call.arguments else {
                continue;
            };
            let ids = args.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_');
            for id in [c.get(4), c.get(5)].into_iter().flatten() {
                if !ids.clone().any(|name| name == id.as_str()) {
                    return Some(format!(
                        "第 {start} 至 {end} 行的调用为 {}{args}，实参中没有 {}。",
                        call.callee,
                        id.as_str()
                    ));
                }
            }
        }
    }
    None
}

// Replace only an explicit source attribution, never the surrounding claim.
// The later call must be on a path that skipped the first return.
fn misplaced_sources(m: &Material, text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    if !text.contains("调用行") {
        return vec![];
    }
    let Some(scope) = m
        .calculation_steps
        .first()
        .and_then(|g| g.definition.as_ref())
    else {
        return vec![];
    };
    static SOURCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"第\s*([0-9]+)\s*行的?(?:判空检查|条件判断|条件|判断|检查)\s*",
            r"(（来自\s*([a-zA-Z_][a-zA-Z_0-9]*)\s*的调用行\s*([0-9]+)\s*(?:不通过|通过|未成立|成立)?）)"
        )).unwrap()
    });
    let mut edits = Vec::new();
    let mut offset = 0;
    for sentence in text.split_inclusive(['。', '！', '？', '\n']) {
        let start = offset;
        offset += sentence.len();
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"', '`'])
            || ["并非", "不是", "不能", "不应", "错误"]
                .iter()
                .any(|word| sentence.contains(word))
        {
            continue;
        }
        for cap in SOURCE.captures_iter(sentence) {
            let (Ok(first), Ok(later)) = (cap[1].parse::<usize>(), cap[4].parse::<usize>()) else {
                continue;
            };
            if first >= later
                || [first, later]
                    .into_iter()
                    .any(|n| article_contract::locations::overlaps_other_file(m, n))
            {
                continue;
            }
            let mut guards = scope.exit_paths.iter().filter_map(|(&exit, path)| {
                if exit >= later || path.get(&first) != Some(&true) {
                    return None;
                }
                predicate(m, first, exit)
            });
            let Some(condition) = guards.next() else {
                continue;
            };
            let name = &cap[3];
            if guards.next().is_some() || crate::learn_cite::contains_word(condition, name) {
                continue;
            }
            let verified = scope.exit_paths.iter().any(|(&exit, path)| {
                path.get(&first) == Some(&false)
                    && path.get(&later) == Some(&true)
                    && predicate(m, later, exit).is_some_and(|expr| {
                        expr.match_indices(name).any(|(i, _)| {
                            !expr[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                                && expr[i + name.len()..].trim_start().starts_with('(')
                        })
                    })
            });
            if verified {
                let span = cap.get(2).unwrap();
                edits.push((
                    start + span.start()..start + span.end(),
                    format!("（条件为 {condition}）"),
                ));
            }
        }
    }
    edits
}

pub(super) fn bind_sources(m: &Material, text: &mut String) {
    for (range, replacement) in misplaced_sources(m, text).into_iter().rev() {
        text.replace_range(range, &replacement);
    }
}

// Parse only direct claims. A skipped branch, a question or a quotation
// does not assert that the call ran under the stated condition.
pub(in crate::code2book) fn path_conflict(m: &Material, text: &str) -> Option<String> {
    use std::sync::LazyLock;
    let guide = m.calculation_steps.first()?;
    if let Some((_, replacement)) = misplaced_sources(m, text).first() {
        return Some(format!(
            "括注把后续调用归给了前面的条件，请按源码核对{replacement}。"
        ));
    }
    let paths = &guide.definition.as_ref()?.paths;
    if guide.function != m.symbol || paths.is_empty() || !text.contains("行") {
        return None;
    }
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，,：:；;])(?:如果|若|当)?第([0-9]+)行",
            r"(?:的?条件)?(不成立|未成立|成立)(?:时|后)?",
            r"(?:[，,]?(?:则|就|才)?(?:会)?(?:执行|到达|走到|进入)第([0-9]+)行)?"
        ))
        .unwrap()
    });
    let unique = |line| !article_contract::locations::overlaps_other_file(m, line);
    for sentence in text.split(['。', '\n', '！']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        let plain = sentence.replace([' ', '\t'], "");
        for claim in CLAIM.captures_iter(&plain) {
            let rest = &plain[claim.get(0)?.end()..];
            if !rest.is_empty() && !rest.starts_with(['，', ',', '：', ':', '；', ';']) {
                continue;
            }
            let Ok(guard) = claim[1].parse::<usize>() else {
                continue;
            };
            if !unique(guard) {
                continue;
            }
            let action = if paths.contains_key(&guard) {
                guard
            } else {
                let Some(line) = claim.get(3).and_then(|v| v.as_str().parse::<usize>().ok()) else {
                    continue;
                };
                let Some(required) = paths.get(&line).and_then(|call| call.requires.get(&guard))
                else {
                    continue;
                };
                if !unique(line) || *required == (&claim[2] == "成立") {
                    continue;
                }
                line
            };
            let kind = if paths.get(&action)?.returns {
                "返回语句"
            } else {
                "调用语句"
            };
            let note = path_note(m, action)?;
            return Some(format!(
                "{} 第 {action} 行是{kind}，判断条件见前面的分支。{note}",
                guide.function
            ));
        }
    }
    None
}

pub(super) fn collect(
    raw: &str,
    body: Node<'_>,
    source: &Source,
) -> Option<(BTreeMap<usize, Call>, exits::Exits)> {
    let mut scan = Scan {
        raw,
        source,
        calls: BTreeMap::new(),
        exits: BTreeMap::new(),
        guards: std::collections::BTreeSet::new(),
    };
    scan.walk(body, Outcomes::new(), 0).ok()?;
    Some((scan.calls, scan.exits))
}

struct Scan<'a> {
    raw: &'a str,
    source: &'a Source,
    calls: BTreeMap<usize, Call>,
    exits: exits::Exits,
    guards: std::collections::BTreeSet<usize>,
}

impl Scan<'_> {
    // None is a terminating path. Err discards all evidence for unsupported flow.
    fn walk(
        &mut self,
        n: Node<'_>,
        mut facts: Outcomes,
        depth: usize,
    ) -> Result<Option<Outcomes>, ()> {
        if depth > 32 {
            return Err(());
        }
        match n.kind() {
            "compound_statement" | "else_clause" => {
                for child in argument_paths::children(n).ok_or(())? {
                    let Some(next) = self.walk(child, facts, depth + 1)? else {
                        return Ok(None);
                    };
                    facts = next;
                }
            }
            "if_statement" => {
                let line = n.start_position().row + 1;
                if !self.guards.insert(line)
                    || n.child_by_field_name("condition")
                        .ok_or(())?
                        .end_position()
                        .row
                        + 1
                        != line
                {
                    return Err(());
                }
                facts.insert(line, true);
                let yes = self.walk(
                    n.child_by_field_name("consequence").ok_or(())?,
                    facts.clone(),
                    depth + 1,
                )?;
                facts.insert(line, false);
                let no = match n.child_by_field_name("alternative") {
                    Some(other) => self.walk(other, facts, depth + 1)?,
                    None => Some(facts),
                };
                return Ok(match (yes, no) {
                    (Some(mut a), Some(b)) => {
                        a.retain(|row, value| b.get(row) == Some(value));
                        Some(a)
                    }
                    (a, b) => a.or(b),
                });
            }
            "return_statement" | "expression_statement" => {
                let returns = n.kind() == "return_statement";
                let line = n.start_position().row + 1;
                let direct_guard = if returns { self.direct_guard(n) } else { None };
                if self.calls.len() < 8
                    && line >= self.source.start
                    && n.end_position().row < self.source.end
                    && (direct_guard.is_some() || facts.values().any(|taken| !taken))
                {
                    if let Some((callee, arguments)) = self.direct_call(n) {
                        let end = n.end_position().row + 1;
                        self.calls.insert(
                            line,
                            Call {
                                requires: facts.clone(),
                                callee,
                                returns,
                                direct_guard,
                                end: (end > line).then_some(end),
                                arguments,
                            },
                        );
                    }
                }
                if returns {
                    if line >= self.source.start
                        && n.end_position().row < self.source.end
                        && !facts.is_empty()
                        && self.isolated(n)
                    {
                        self.exits.insert(line, facts);
                    }
                    return Ok(None);
                }
            }
            "declaration" | "comment" => (),
            _ => return Err(()),
        }
        Ok(Some(facts))
    }

    fn direct_guard(&self, exit: Node<'_>) -> Option<usize> {
        let parent = exit.parent()?;
        let guard = if parent.kind() == "compound_statement" {
            parent.parent()?
        } else {
            parent
        };
        let line = guard.start_position().row + 1;
        if line < self.source.start
            || guard.end_position().row >= self.source.end
            || !self.isolated(guard)
            || calculation_steps::callers::exit_statement(guard)? != exit
        {
            return None;
        }
        let condition = fragment(self.raw, guard.child_by_field_name("condition")?)?;
        (condition.len() <= 120 && !condition.contains(['"', '\''])).then_some(line)
    }

    fn isolated(&self, n: Node<'_>) -> bool {
        self.raw[..n.start_byte()]
            .rsplit('\n')
            .next()
            .is_some_and(|s| s.trim().is_empty())
            && self.raw[n.end_byte()..]
                .split('\n')
                .next()
                .is_some_and(|s| s.trim().is_empty())
    }

    fn direct_call(&self, n: Node<'_>) -> Option<(String, Option<String>)> {
        if !self.isolated(n) {
            return None;
        }
        let children = argument_paths::children(n)?;
        let [call] = children.as_slice() else {
            return None;
        };
        let name = call.child_by_field_name("function")?;
        if call.kind() != "call_expression"
            || name.kind() != "identifier"
            || name.start_position().row != n.start_position().row
        {
            return None;
        }
        let args = if n.end_position().row > n.start_position().row {
            simple_arguments(self.raw, *call)
        } else {
            None
        };
        Some((fragment(self.raw, name)?, args))
    }
}

// Only copy complete, short argument lists. Ignore comments between
// arguments, but never split nested expressions at textual commas.
fn simple_arguments(raw: &str, call: Node<'_>) -> Option<String> {
    let list = call.child_by_field_name("arguments")?;
    let mut args = Vec::new();
    for arg in argument_paths::children(list)? {
        let text = fragment(raw, arg)?;
        if !text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_(), &*".contains(c))
        {
            return None;
        }
        args.push(text);
    }
    let text = format!("({})", args.join(", "));
    (text.len() <= 120).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material(raw: &str) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 3;
        m.symbol = "choose".into();
        m.code = raw.lines().skip(2).map(str::to_owned).collect();
        let end = raw.lines().count();
        let src = Source {
            symbol: m.symbol.clone(),
            path: "a.c".into(),
            start: 3,
            end,
            definition: Some(Definition { start: 1, end }),
        };
        include(raw, &src, &mut m);
        decode(&compact(&m).unwrap()).unwrap()
    }

    #[test]
    fn one_exit_keeps_its_required_branch_outcome_across_review_and_replay() {
        let raw = "int choose(int n) {\n if (!valid(n)) {\n  return 0;\n }\n return 1;\n}";
        let mut m = material(raw);
        let scope = m.calculation_steps[0].definition.as_mut().unwrap();
        scope.exit_paths.retain(|&line, _| line == 5);
        let m: Material = decode(&compact(&m).unwrap()).unwrap();
        let bad = "看第 2 行的取反判断为真时为何仍沿第 5 行返回，以及调用方看到的是不是 1。";
        for claim in [bad, "第2行条件成立，执行第5行的 return 1。"] {
            let error = article_contract::prose_error(&m, claim).unwrap();
            assert!(error.contains("第 2 行完整条件为假") && error.contains("第 5 行"));
        }
        let mut issues = article_repair::Failure::default();
        check_paragraph("introduction", bad, &m, &mut issues);
        assert!(issues.only_field("introduction"));
        let finding = format!(
            "VERDICT: REJECT\nTARGETS: [\"introduction\"]\nintroduction：[FACT]「原文」「return 1;」影响：条件错误。建议：改为：{bad}"
        );
        assert!(article_findings::evidence::repair_conflict(&m, &Value::Null, &finding).is_some());
        for safe in [
            bad.replace("为真", "为假"),
            bad.replace("第 2", "第 4"),
            bad.replace("第 5", "第 3"),
            "第2行条件为真时不会沿第5行返回。".into(),
            "第2行判断为真时沿第5行返回吗？".into(),
            "不能说第2行判断为真时沿第5行返回。".into(),
            "第2行条件为真。下一次调用从第5行返回。".into(),
        ] {
            assert!(exits::conflict(&m, &safe).is_none(), "{safe}");
        }
        let other = material(raw);
        assert!(exits::conflict(&other, "第2行判断为假时从第3行返回。").is_some());
        assert!(exits::conflict(&other, "第2行判断为真时从第3行返回。").is_none());
    }

    #[test]
    fn guard_sources_follow_the_pinned_path_without_rewriting_other_claims() {
        let raw = "int choose(int n) {
 int value = n;
 if (value == 0) {
  return 0;
 }
 if (blocked(n)) {
  return alternate(n);
 }
 if (failed) {
  return 0;
 }
 return value;
}";
        let mut m = material(raw);
        let bad = "先看第 3 行的条件（来自 blocked 的调用行 6 不通过），再看第 6 行。";
        let fixed = "先看第 3 行的条件（条件为 value == 0），再看第 6 行。";
        let (note, proof) = exits::excluded(&m, 10).unwrap();
        assert_eq!(proof, json!({"4":3,"7":6}));
        assert!(
            note.contains("第 3 行的 value == 0、第 6 行的 blocked(n) 均不成立"),
            "{note}"
        );
        assert!(article_contract::prose_error(&m, bad).is_some());
        for field in ["explanation", "recap", "example_reason"] {
            let mut text =
                format!("说明。{bad}另一路径也要核对第 3 行的检查（来自 blocked 的调用行 6）。");
            let expected =
                format!("说明。{fixed}另一路径也要核对第 3 行的检查（条件为 value == 0）。");
            super::super::qualify_output(&m, field, &mut text);
            assert_eq!(text, expected);
            super::super::qualify_output(&m, field, &mut text);
            assert_eq!(text, expected);
            assert!(article_contract::prose_error(&m, &text).is_none());
        }
        for safe in [
            bad.replace("。", "？"),
            format!("“{bad}”"),
            bad.replace("blocked", "other"),
            bad.replace("调用行 6", "调用行 3"),
            bad.replace("来自", "并非来自"),
            format!("不能写成{bad}"),
        ] {
            assert!(misplaced_sources(&m, &safe).is_empty(), "{safe}");
        }
        let mut legacy = json!(m);
        legacy["calculation_steps"][0]["definition"]
            .as_object_mut()
            .unwrap()
            .remove("exit_paths");
        let legacy: Material = decode(&legacy.to_string()).unwrap();
        assert!(misplaced_sources(&legacy, bad).is_empty());
        m.code[0] = " if (other(n)) {".into();
        assert!(misplaced_sources(&m, bad).is_empty());
        let mut m = material(raw);
        m.callee_locals = article_contract::locations::collect(&[json!({"definition":{
            "source":{"path":"other.c","symbol":"load","start":4,"end":6},
            "code":["int load(void) {"," int n = read();"," return n; }"]
        }})]);
        assert!(misplaced_sources(&m, bad).is_empty());
    }

    #[test]
    fn exclusive_exit_proof_replays_and_keeps_predicates_separate() {
        let raw = "int choose(int n) {
 if (outer) {
  if (!n) {
   return 0;
  }
  if (bad) {
   return fallback(n);
  }
  if (failed) {
   return 0;
  }
 }
 return 1;
}";
        let m = material(raw);
        let (note, proof) = exits::excluded(&m, 10).unwrap();
        assert_eq!(proof, json!({"4":3,"7":6}));
        assert!(note.contains("第 4 行、第 7 行"));
        assert!(exits::excluded(&m, 13).is_none());
        let bad = "这两种提前返回 NULL 的分支彼此独立，位置不同（第 4 行与第 10 行）。";
        for text in [bad, "同一次调用中第 10 行和第 4 行的返回语句会先后执行。"]
        {
            let reason = article_contract::prose_error(&m, text).unwrap();
            assert!(reason.contains("第 3 行") && reason.contains("互斥"));
            let raw=format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「原文」「依据」建议改为“{text}”");
            assert!(article_findings::evidence::repair_conflict(&m, &Value::Null, &raw).is_some());
        }
        let good = "第 4 行与第 10 行的返回语句不能在同一次调用中同时执行。";
        for text in [
            good,
            "第 4 行与第 10 行的提前返回彼此独立吗？",
            "第 4 行与第 10 行的返回位置不同，两个条件彼此独立。",
            "第 3 行与第 10 行的提前返回相互独立。",
        ] {
            assert!(exits::conflict(&m, text).is_none(), "{text}");
        }
        let draft = format!("读取参数。{bad}结束。");
        let edit = sentence::Edit::locate(&m, &draft, None).unwrap();
        assert_eq!(
            edit.apply(&draft, good).unwrap(),
            format!("读取参数。{good}结束。")
        );
        assert!(exits::excluded(&material(&raw.replace("if (bad)", "while (bad)")), 10).is_none());
    }

    #[test]
    fn direct_return_guard_owns_only_proven_branch_effects() {
        let raw = "int choose(int n) {
 int value = n;
 if (unlikely(disabled(n))) {
  /* fallback */
  return alternate(
   value);
 }
 clean(n);
 return value;
}";
        let m = material(raw);
        let note = review_calls::call_note(&m, 3).unwrap();
        for part in [
            "disabled(n)",
            "第 5 至 6 行",
            "alternate",
            "直接返回",
            "第 8 行",
            "clean",
        ] {
            assert!(note.contains(part), "{note}");
        }
        assert_eq!(article_contract::note_error(&m, 3, &note), None);
        assert!(article_contract::ArticleContract::fixed_note(
            &m,
            3,
            &json!(note)
        ));
        let mut stale = material(raw);
        stale.code[0] = " if (other(n)) {".into();
        assert!(path_note(&stale, 3).is_none());
        let mut legacy = json!(m);
        legacy["calculation_steps"][0]["definition"]["paths"]["5"]
            .as_object_mut()
            .unwrap()
            .remove("direct_guard");
        let legacy: Material = decode(&legacy.to_string()).unwrap();
        assert!(path_note(&legacy, 3).is_none());
        assert!(path_note(&legacy, 5).is_some());
        for other in [
            raw.replace("/* fallback */", "if (value)"),
            raw.replace("/* fallback */", "log(n);"),
            raw.replace("return alternate", "return 1 + alternate"),
            raw.replace("}\n clean", "} else { log(n); }\n clean"),
            raw.replace("clean(n);", "while (n) n--;"),
        ] {
            assert!(path_note(&material(&other), 3).is_none(), "{other}");
        }
    }

    #[test]
    fn early_returns_constrain_calls_only_until_merge() {
        let m = material(
            "int choose(int n) {
 if (outer) {
  if (!n) return 0;
  if (bad) {
   /* fallback */
   return fallback(
    n);
  }
  clean(n);
 }
 after();
 return 1;
}",
        );
        let fallback = review_calls::call_note(&m, 6).unwrap();
        assert_eq!(fallback,"执行到本行之前，第 2 行的条件成立，第 3 行的条件未成立，第 4 行的条件成立。第 6 至 7 行调用 fallback(n)，并将调用结果直接返回。");
        let clean = review_calls::call_note(&m, 9).unwrap();
        assert!(clean.contains("第 4 行的条件未成立。本行调用 clean。"));
        for (line, note) in [(6, fallback), (9, clean)] {
            assert_eq!(article_contract::note_error(&m, line, &note), None);
            assert!(article_contract::ArticleContract::fixed_note(
                &m,
                line,
                &json!(note)
            ));
            assert!(article_contract::note_error(&m, line, "这里是条件判断。").is_some());
        }
        let tail = path_note(&m, 7).unwrap();
        assert!(tail.contains("第 1 个实参为 n") && tail.contains("直接返回"));
        assert_eq!(article_contract::note_error(&m, 7, &tail), None);
        assert!(path_note(&m, 11).is_none());
    }

    #[test]
    fn multiline_arguments_preserve_nested_calls_and_skip_comments() {
        let raw = "int choose(int n) {
 if (!n) return 0;
 clean(pair(n, n), n,
  /* enabled */ true);
 return n;
}";
        let mut m = material(raw);
        let bad = "转交 clean（第 3 至 4 行）并带 missing 和 n。";
        assert!(article_contract::prose_error(&m, bad)
            .unwrap()
            .contains("missing"));
        assert!(article_contract::locations::conflict(&m, bad).is_some());
        for ok in [
            "调用 clean（第 3 至 4 行）并传入 n 和 true。",
            "转交 clean（第 3 至 4 行）处理 missing。",
            "调用 other（第 3 至 4 行）并带 missing。",
            "调用 clean（第 2 至 4 行）并带 missing。",
        ] {
            assert!(argument_conflict(&m, ok).is_none(), "{ok}");
        }
        let note = path_note(&m, 3).unwrap();
        assert!(
            note.contains("第 3 至 4 行调用 clean(pair(n, n), n, true)"),
            "{note}"
        );
        assert_eq!(article_contract::note_error(&m, 3, &note), None);
        let tail = path_note(&m, 4).unwrap();
        assert!(tail.contains("第 3 个实参为 true") && !tail.contains("直接返回"));
        assert_eq!(article_contract::note_error(&m, 4, &tail), None);
        let multi = material(&raw.replace("/* enabled */ true", "n, /* enabled */ true"));
        let multi_note = path_note(&multi, 4).unwrap();
        assert!(multi_note.contains("第 3 个实参为 n，第 4 个实参为 true"));
        assert_eq!(article_contract::note_error(&multi, 4, &multi_note), None);
        m.code[1] = " false);".into();
        assert!(path_note(&m, 4).is_none());
        let call = m.calculation_steps[0]
            .definition
            .as_mut()
            .unwrap()
            .paths
            .get_mut(&3)
            .unwrap();
        call.omit_details();
        let old: Material = decode(&compact(&m).unwrap()).unwrap();
        assert!(path_note(&old, 3).unwrap().ends_with("本行调用 clean。"));
        assert!(path_note(&old, 4).is_none());
    }

    #[test]
    fn both_live_branches_drop_only_their_distinct_facts() {
        let raw = "int choose(int n) {
 if (!n) return 0;
 if (n > 1) {
  n--;
 } else {
  clean(n);
 }
 after();
 return 1;
}";
        let m = material(raw);
        assert!(path_note(&m, 6).unwrap().contains("第 3 行的条件未成立"));
        assert_eq!(
            path_note(&m, 8).unwrap(),
            "执行到本行之前，第 2 行的条件未成立。本行调用 after。"
        );
        for other in [
            raw.replace("after();", "after(); other();"),
            raw.replace("n--;", "while(n) n--;"),
            raw.replace("n--;", "goto done;")
                .replace("return 1;", "done: return 1;"),
            raw.replace("if (!n) return 0;", "if (!n) return 0; if (n) return 1;"),
        ] {
            assert!(path_note(&material(&other), 8).is_none());
        }
    }
    #[test]
    fn path_claims_use_the_same_evidence_for_prose_and_review() {
        let mut m = material(
            "int choose(int n) {
 if (!n) return 0;
 if (bad) {
  return fallback(n);
 }
 clean(n);
 return 1;
}",
        );
        let advice = |replacement: &str| {
            let raw = format!("VERDICT: REJECT\nFIX: explanation | [FACT]「原文描述执行路径」「clean(n);」建议将若第 4 行成立改为“{replacement}”");
            let raw = article_findings::normalize(&raw).unwrap();
            article_findings::evidence::repair_conflict(&m, &Value::Null, &raw)
        };
        let bad = "检查输入：若第 4 行成立，就转交处理。";
        for claim in [
            bad,
            "第 3 行成立时，执行第 6 行。",
            "第 2 行未成立，第 3 行成立时执行第 6 行。",
            "若第2行成立，就走到第4行。",
            "第3行条件未成立时到达第4行。",
        ] {
            assert!(
                article_contract::prose_error(&m, claim).is_some(),
                "{claim}"
            );
            assert!(advice(claim).is_some(), "{claim}");
        }
        let good = "若第 3 行成立，就执行第 4 行。";
        for claim in [
            good,
            "第3行未成立时，执行第6行。",
            "第3行成立时跳过第6行。",
            "第4行成立吗？",
            "不能写成“第4行成立”。",
            "第5行成立。",
        ] {
            assert!(
                article_contract::prose_error(&m, claim).is_none(),
                "{claim}"
            );
        }
        assert!(advice(good).is_none());
        let draft = format!("先检查输入。{bad}最后清理。");
        let edit = sentence::Edit::locate(&m, &draft, None).unwrap();
        assert_eq!(
            edit.apply(&draft, good).unwrap(),
            format!("先检查输入。{good}最后清理。")
        );
        m.callee_locals = article_contract::locations::collect(&[json!({"definition":{
            "source":{"path":"other.c","symbol":"load","start":4,"end":6},
            "code":["int load(void) {"," int n = read();"," return n; }"]
        }})]);
        assert!(path_conflict(&m, bad).is_none());
    }
}
