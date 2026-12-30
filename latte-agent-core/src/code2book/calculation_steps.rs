//! Engine-owned walkthroughs of bounded C producers. A path is a sequence
//! of source decisions, not a measured trace or a claim about runtime values.
use super::*;
use tree_sitter::Node;
pub(super) mod callers;
pub(super) mod context;
mod flow;
pub(super) mod diagram;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Guide {
    function: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    definition: Option<context::Scope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caller_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<callers::Binding>,
    steps: Vec<Step>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Step {
    line: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    when: Vec<String>,
    action: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sources: BTreeMap<String, BTreeSet<usize>>,
}

struct Builder<'a> {
    raw: &'a str,
    first: usize,
    guards: Vec<String>,
    steps: Vec<Step>,
    shifted: bool,
    locations: BTreeMap<usize, usize>,
    loops: usize,
}

// Keep the expressions verbatim. Omit the entire guide on an unsupported
// statement instead of presenting the remaining operations as complete.
impl Builder<'_> {
    fn text(&self, n: Node<'_>) -> Option<String> {
        self.fragment(&self.raw[n.byte_range()])
    }

    fn fragment(&self, s: &str) -> Option<String> {
        (s.len() <= 160 && !s.contains(['\r', '`', '\\']) && !s.contains("/*") && !s.contains("//"))
            .then(|| s.lines().map(str::trim).collect::<Vec<_>>().join(" "))
    }

    fn emit(&mut self, n: Node<'_>, action: String) -> Option<()> {
        self.locations.insert(n.start_byte(), self.steps.len());
        self.emit_at(n.start_position().row, action)
    }

    fn emit_at(&mut self, row: usize, action: String) -> Option<()> {
        if self.steps.len() >= 24 {
            return None;
        }
        self.steps.push(Step {
            sources: BTreeMap::new(),
            line: self.first.checked_add(row)?,
            when: self.guards.clone(),
            action,
        });
        Some(())
    }

    fn assign(&mut self, n: Node<'_>, left: Node<'_>, right: Node<'_>) -> Option<()> {
        if left.kind() != "identifier" {
            return None;
        }
        let shift = right
            .child_by_field_name("operator")
            .filter(|_| right.kind() == "binary_expression")
            .and_then(|op| self.text(op))
            .and_then(|op| match op.as_str() {
                "<<" => Some("左移"),
                ">>" => Some("右移"),
                _ => None,
            });
        let action = if let Some(direction) = shift {
            self.shifted = true;
            format!(
                "将 `{}` {direction} `{}` 位，结果存入 `{}`",
                self.text(right.child_by_field_name("left")?)?,
                self.text(right.child_by_field_name("right")?)?,
                self.text(left)?
            )
        } else {
            format!("将 `{}` 设为 `{}`", self.text(left)?, self.text(right)?)
        };
        self.emit(n, action)
    }

    fn walk(&mut self, n: Node<'_>) -> Option<()> {
        if self.guards.len() + self.loops > 4 {
            return None;
        }
        match n.kind() {
            "comment" => Some(()),
            "compound_statement" | "else_clause" => {
                let mut cursor = n.walk();
                for child in n.named_children(&mut cursor) {
                    self.walk(child)?;
                }
                Some(())
            }
            "for_statement" | "while_statement" => {
                n.child_by_field_name("condition")?;
                let body = n.child_by_field_name("body")?;
                let header = self.fragment(self.raw[n.start_byte()..body.start_byte()].trim())?;
                self.emit(
                    n,
                    format!("进入循环 `{header}`，首次检查条件不成立时跳过循环体"),
                )?;
                self.loops += 1;
                self.walk(body)?;
                self.loops -= 1;
                let update =
                    if n.kind() == "for_statement" && n.child_by_field_name("update").is_some() {
                        "先执行更新表达式，再"
                    } else {
                        ""
                    };
                self.emit_at(
                    body.end_position().row,
                    format!(
                        "本轮结束，{update}回到第 {} 行检查循环条件",
                        self.first.checked_add(n.start_position().row)?
                    ),
                )
            }
            "if_statement" => {
                let cond = self.text(n.child_by_field_name("condition")?)?;
                self.guards.push(cond.clone());
                self.walk(n.child_by_field_name("consequence")?)?;
                self.guards.pop();
                if let Some(other) = n.child_by_field_name("alternative") {
                    self.guards.push(format!("!{cond}"));
                    self.walk(other)?;
                    self.guards.pop();
                }
                Some(())
            }
            "declaration" if n.named_child_count() == 2 => {
                let d = n.child_by_field_name("declarator")?;
                match d.kind() {
                    "identifier" => self.emit(n, format!("声明 `{}`，本行未初始化", self.text(d)?)),
                    "init_declarator" => self.assign(
                        n,
                        d.child_by_field_name("declarator")?,
                        d.child_by_field_name("value")?,
                    ),
                    _ => None,
                }
            }
            "expression_statement" if n.named_child_count() == 1 => {
                let expr = n.named_child(0)?;
                match expr.kind() {
                    "assignment_expression" => {
                        let lhs = expr.child_by_field_name("left")?;
                        let rhs = expr.child_by_field_name("right")?;
                        let op = self.text(expr.child_by_field_name("operator")?)?;
                        if op == "=" {
                            return self.assign(n, lhs, rhs);
                        }
                        if lhs.kind() != "identifier" {
                            return None;
                        }
                        self.shifted |= matches!(op.as_str(), ">>=" | "<<=");
                        self.emit(
                            n,
                            format!(
                                "执行 `{}`，用运算结果更新 `{}`",
                                self.text(expr)?,
                                self.text(lhs)?
                            ),
                        )
                    }
                    "update_expression" => {
                        let op = match self.text(expr.child_by_field_name("operator")?)?.as_str() {
                            "++" => "加一",
                            "--" => "减一",
                            _ => return None,
                        };
                        self.emit(
                            n,
                            format!(
                                "将 `{}` {op}",
                                self.text(expr.child_by_field_name("argument")?)?
                            ),
                        )
                    }
                    "call_expression" => self.emit(n, format!("调用 `{}`", self.text(expr)?)),
                    _ => None,
                }
            }
            "return_statement" if n.named_child_count() == 1 => {
                self.emit(n, format!("返回 `{}`", self.text(n.named_child(0)?)?))
            }
            _ => None,
        }
    }
}

fn derive(name: &str, def: &Value) -> Option<Guide> {
    let raw = def["code"].as_str()?;
    let first = usize::try_from(def["start"].as_u64()?).ok()?;
    analyze(name, raw, first, false)
}

fn analyze(name: &str, raw: &str, first: usize, primary: bool) -> Option<Guide> {
    if first == 0 || raw.len() > 64 * 1024 {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let func = return_facts::definition(&tree, raw, name)?;
    let body = func.child_by_field_name("body")?;
    let mut b = Builder {
        raw,
        first,
        guards: vec![],
        steps: vec![],
        shifted: false,
        locations: BTreeMap::new(),
        loops: 0,
    };
    b.walk(body)?;
    flow::annotate(body, &mut b);
    let linked = b.steps.iter().any(|s| !s.sources.is_empty());
    if !(linked || (!primary && b.shifted))
        || !b.steps.iter().any(|s| s.action.starts_with("返回 "))
    {
        return None;
    }
    Some(Guide {
        definition: None,
        caller_path: None,
        binding: None,
        function: name.into(),
        branch_line: None,
        steps: b.steps,
    })
}

// Keep the two alternatives together. A local guard inside a helper does
// not replace the condition that selected the call in the first place.
fn branch_guide(pair: &Value, origins: &Value) -> Option<Guide> {
    let line = pair["line"].as_u64()?;
    let condition = pair["condition"].as_str()?;
    let positive = pair["increment_when_true"].as_bool()?;
    let writes = origins["member_writes"].as_array()?;
    let mut steps = Vec::new();
    for yes in [true, false] {
        let up = positive == yes;
        let site = pair[if up { "up" } else { "down" }].as_u64()?;
        let mut matches = writes.iter().filter(|row| row["start"] == site);
        let write = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let mut when = vec![if yes {
            condition.to_owned()
        } else {
            format!("!{condition}")
        }];
        let mut action = String::new();
        if let Some(call) = pair["call_line"].as_u64().filter(|_| pair["call_up"] == up) {
            action = format!("经第 {call} 行调用，");
            for guard in pair["via"].as_array().into_iter().flatten() {
                when.push(guard.as_str()?.to_owned());
            }
        }
        for g in write["guards"].as_array().into_iter().flatten() {
            if let Some(expr) = g["must_be_true"].as_str() {
                if g["line"] != line || expr != condition {
                    when.push(expr.to_owned());
                }
            } else if let Some(expr) = g["must_be_false"].as_str() {
                if g["line"] != line || expr != condition {
                    when.push(format!("!{expr}"));
                }
            } else {
                return None;
            }
        }
        if when
            .iter()
            .any(|e| e.contains(['`', '\\']) || e.contains("/*") || e.contains("//"))
        {
            return None;
        }
        let op = if up { "加一" } else { "减一" };
        action.push_str(&format!(
            "在 `{}` 中对 `{}` {op}",
            write["in"].as_str()?,
            pair["field"].as_str()?
        ));
        steps.push(Step {
            line: site.try_into().ok()?,
            when: when
                .into_iter()
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect(),
            action,
            sources: BTreeMap::new(),
        });
    }
    Some(Guide {
        definition: None,
        caller_path: None,
        binding: None,
        function: pair["field"].as_str()?.into(),
        branch_line: Some(line.try_into().ok()?),
        steps,
    })
}

// Only the prose writer gets this view. The reviewer, validator and replay
// binding keep the full pinned material. A budget-truncated guide must never
// hide a write: reconstruct both paths and require the exact published rows.
pub(super) fn prose_context(local: &Value) -> Option<Value> {
    let origins = &local["calculation_origins"];
    let pairs = origins["branch_updates"].as_array()?;
    let guides = local["calculation_steps"].as_array()?;
    if pairs.is_empty() {
        return None;
    }
    let writes = origins["member_writes"].as_array()?;
    let mut sites = BTreeSet::new();
    let mut view = local.clone();
    for pair in pairs {
        let guide = branch_guide(pair, origins)?;
        let expected = serde_json::to_value(&guide).ok()?;
        let mut matches = guides.iter().enumerate().filter(|(_, row)| **row == expected);
        let (index, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let mut writers = BTreeSet::new();
        let mut updates = BTreeMap::new();
        for step in &guide.steps {
            if !sites.insert(step.line as u64) {
                return None;
            }
            let write = writes.iter().find(|row| row["start"] == step.line)?;
            let name = write["in"].as_str()?;
            writers.insert(name);
            let op = if pair["up"] == step.line { "increment" } else { "decrement" };
            updates.insert(op, name);
        }
        // Keep mutability visible alongside any initializer. The specific
        // predicates and call sites belong to the rendered guide.
        view["calculation_steps"][index] = json!({
            "field": guide.function,
            "engine_rendered_section": guide.heading(),
            "possible_writers": writers,
            "update_functions": updates,
            "boundary": "这些函数可能改写该字段，初始值不能证明本次读取值。"
        });
    }
    let facts = view["calculation_origins"].as_object_mut()?;
    facts.remove("branch_updates");
    facts.get_mut("member_writes")?.as_array_mut()?.retain(|row| {
        !row["start"].as_u64().is_some_and(|n| sites.contains(&n))
    });
    Some(view)
}

pub(super) fn collect(origins: &Value) -> Vec<Guide> {
    let mut guides = Vec::new();
    let mut remaining = 4094;
    if let Some(rows) = origins["producers"].as_object() {
        for (name, row) in rows {
            let Some(guide) = derive(name, &row["definition"]) else {
                continue;
            };
            let Ok(encoded) = compact(&guide) else {
                continue;
            };
            if encoded.len() + 1 <= remaining {
                remaining -= encoded.len() + 1;
                guides.push(guide);
            }
        }
    }
    for pair in origins["branch_updates"].as_array().into_iter().flatten() {
        if let Some(guide) = branch_guide(pair, origins) {
            if let Ok(encoded) = compact(&guide) {
                if encoded.len() + 1 <= remaining {
                    remaining -= encoded.len() + 1;
                    guides.push(guide);
                }
            }
        }
    }
    guides
}

pub(super) fn include_primary(m: &mut Material) {
    if graph_language(&m.source_path).ok() != Some("c")
        || m.code.len() > 64
        || m.calculation_steps
            .iter()
            .any(|g| g.branch_line.is_none() && g.function == m.symbol)
    {
        return;
    }
    let Some(guide) = analyze(&m.symbol, &m.code.join("\n"), m.start_line, true) else {
        return;
    };
    m.calculation_steps.insert(0, guide);
    if compact(&m.calculation_steps).map_or(true, |s| s.len() > 4096) {
        m.calculation_steps.remove(0);
    }
}

impl Guide {
    pub(super) fn caller(&self) -> Option<(&str, &str)> {
        Some((&self.function, self.caller_path.as_deref()?))
    }

    fn heading(&self) -> String {
        if self.definition.is_some() {
            format!("{} 的分支与跳转", self.function)
        } else if self.caller_path.is_some() {
            format!("{} 中的提前返回", self.function)
        } else if self.branch_line.is_some() {
            format!("{} 的增减条件", self.function)
        } else {
            format!("{} 的计算步骤", self.function)
        }
    }
}

pub(super) fn render(m: &Material, md: &mut String, html: &mut String) {
    let illustrated = diagram::render(m, md, html);
    for guide in &m.calculation_steps {
        if illustrated && guide.function == m.symbol && guide.steps.len() == 1
            && guide.caller_path.is_none() && guide.branch_line.is_none()
        {
            continue;
        }
        let heading = guide.heading();
        let mut intro = format!(
            "按 {} 的源码顺序阅读。仅在条件成立时执行对应操作，遇到返回就结束本次调用。",
            m.source_path
        );
        if let Some(scope) = &guide.definition {
            let (first, last) = (scope.start, scope.end);
            intro = format!("{} 第 {first} 至 {last} 行是完整函数。以下按源码顺序列出控制语句。条件只表示语句所在的分支，先前的返回或跳转也会影响实际执行。", m.source_path);
        }
        if guide.function == m.symbol && guide.definition.is_some() && guide.caller_path.is_none() {
            if let Some(sites) = m.branch_prediction.as_ref().and_then(|p| p.return_sites()) {
                intro.push_str(&sites.describe());
            }
        }
        if let Some(path) = &guide.caller_path {
            intro = if guide.binding.is_some() {
                format!("沿 `{path}` 的调用路径阅读。以下条件按各自所在行的状态判断，最后一步列出调用结果和实参的对应关系。")
            } else {
                format!("沿 `{path}` 的调用路径阅读。以下条件按各自所在行的状态判断，只列出本段内的提前返回。")
            };
        }
        if let Some(line) = guide.branch_line {
            intro = format!("{} 第 {line} 行的两个分支分别通向以下写入点。这里列出必要条件，实际执行还要看路径上其他判断。", m.source_path);
        }
        if guide.steps.iter().any(|s| !s.sources.is_empty()) {
            intro.push_str("写入行按控制流列出候选来源，不代表每条路径都能执行。循环中同一行的旧值可来自上一轮。");
        }
        let _ = write!(md, "\n### {heading}\n\n{intro}\n\n");
        let _ = write!(
            html,
            "<h3>{}</h3><p>{}</p><ol>",
            escape(&heading),
            escape(&intro)
        );
        for (idx, step) in guide.steps.iter().enumerate() {
            let guard = if step.when.is_empty() {
                String::new()
            } else {
                format!("当 `{}` 时，", step.when.join(" && "))
            };
            let detail = guide
                .binding
                .as_ref()
                .filter(|_| idx + 1 == guide.steps.len())
                .map(callers::Binding::describe)
                .unwrap_or_default();
            let mut row = format!("第 {} 行，{guard}{}{detail}。", step.line, step.action);
            for (name, sites) in &step.sources {
                let lines = sites
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join("、");
                let _ = write!(row, "本步读取的 `{name}` 可能来自第 {lines} 行的写入。");
            }
            let _ = writeln!(md, "{}. {row}", idx + 1);
            let _ = write!(html, "<li>");
            for (i, s) in row.split('`').enumerate() {
                if i % 2 == 0 {
                    html.push_str(&escape(s));
                } else {
                    let _ = write!(html, "<code>{}</code>", escape(s));
                }
            }
            html.push_str("</li>");
        }
        html.push_str("</ol>");
    }
}

// Normalize both comparisons to the assertion's operand order. Strict
// bounds exclude equality, while <= and >= still overlap at equality.
fn incompatible(assertion: &regex::Captures<'_>, claim: &regex::Captures<'_>) -> bool {
    fn bound(op: &str) -> (bool, bool) {
        let less = matches!(op, "<" | "<=" | "小于" | "小于等于");
        let strict = matches!(op, "<" | ">" | "小于" | "大于");
        (less, strict)
    }
    let (less, strict) = bound(&assertion[2]);
    let (mut proposed_less, proposed_strict) = bound(&claim[2]);
    if assertion[1] == claim[3] && assertion[3] == claim[1] {
        proposed_less = !proposed_less;
    } else if assertion[1] != claim[1] || assertion[3] != claim[3] {
        return false;
    }
    less != proposed_less && (strict || proposed_strict)
}

// Limit this to adjacent steps on the same path. An assertion in another
// arm or a helper with a different return value cannot refute this claim.
pub(super) fn return_conflict(guides: &[Guide], text: &str) -> Option<String> {
    use std::sync::LazyLock;
    if guides.is_empty() || !text.contains("返回") {
        return None;
    }
    if let Some(reason) = context::conflict(guides, text) {
        return Some(reason);
    }
    static ASSERT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^调用 `assert\(\s*([a-zA-Z_]\w*)\s*(<|<=|>|>=)\s*([a-zA-Z_]\w*)\s*\)`$")
            .unwrap()
    });
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^a-zA-Z0-9_.>])([a-zA-Z_][a-zA-Z_0-9]*)\s*(>=|<=|<|>|大于等于|小于等于|大于|小于)\s*([a-zA-Z_][a-zA-Z_0-9]*)").unwrap()
    });
    for guide in guides {
        for pair in guide.steps.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let Some(ret) = b
                .action
                .strip_prefix("返回 `")
                .and_then(|s| s.strip_suffix('`'))
            else {
                continue;
            };
            if a.when != b.when
                || !crate::learn_cite::contains_word(text, ret)
                || guides.iter().flat_map(|g| &g.steps)
                    .filter(|s| s.action == b.action).take(2).count() != 1
            {
                continue;
            }
            let Some(assertion) = ASSERT.captures(&a.action) else {
                continue;
            };
            for sentence in text.split_inclusive(['。', '！', '？', '?', '；', ';', '\n']) {
                if sentence.ends_with(['？', '?']) {
                    continue;
                }
                let mut previous = "";
                for clause in sentence.split(['，', ',']) {
                    let prior = std::mem::replace(&mut previous, clause);
                    let Some((before, after)) = clause.split_once("返回") else {
                        continue;
                    };
                    if !after.trim_start().trim_start_matches('`').starts_with(ret)
                        || !crate::learn_cite::contains_word(after, ret)
                        || ["不", "并非", "错误", "误以为", "是否", "否则", "为假"]
                            .iter()
                            .any(|w| before.contains(w))
                    {
                        continue;
                    }
                    let condition = match before.trim() {
                        "" | "直接" | "则" | "该函数" | "该函数直接" | "函数直接" => prior,
                        _ => before,
                    };
                    if ["不", "并非", "错误", "误以为", "是否", "否则", "为假", "!("]
                        .iter().any(|w| condition.contains(w)) {
                        continue;
                    }
                    for claim in CLAIM.captures_iter(condition) {
                        if incompatible(&assertion, &claim) {
                            return Some(format!("{} 第 {} 行{}，第 {} 行才返回 {}。请核对返回路径，不能把与断言相反的条件写成返回前提。", guide.function, a.line, a.action, b.line, ret));
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: &str = "unsigned capacity(unsigned n, int scale, unsigned lo, unsigned hi) {
    unsigned v;
    if (scale < 0) v = n >> (-scale);
    else v = n << scale;
    if (v % 2 != 0) ++v;
    if (v <= lo) return lo;
    else if (v <= hi) return v;
    else return hi;
}";

    fn guide(src: &str) -> Option<Guide> {
        derive("capacity", &json!({"start":50,"code":src}))
    }

    #[test]
    fn return_requires_the_adjacent_assertion_on_the_same_path() {
        let src = SOURCE.replace("unsigned v;", "if (n >= lo) { assert(n < hi); return cap; } unsigned v;");
        let mut guides = [guide(&src).unwrap()];
        for bad in ["对 n 大于等于 hi 的档位，该函数直接返回 cap", "n >= hi 时返回 cap", "hi <= n 时返回 cap"] {
            assert!(return_conflict(&guides, bad).is_some());
        }
        for ok in ["n >= lo 时返回 cap", "n < hi 时返回 cap", "hi > n 时返回 cap", "n >= hi 时返回 hi",
            "n >= hi 时不会返回 cap", "n >= hi 时返回 cap 吗？", "bin >= hi 时返回 cap"] {
            assert!(return_conflict(&guides, ok).is_none(), "{ok}");
        }
        let ambiguous = [guide(&src).unwrap(), guide(&src).unwrap()];
        assert!(return_conflict(&ambiguous, "n >= hi 时返回 cap").is_none());
        let inclusive = [guide(&src.replace("assert(n < hi)", "assert(n <= hi)")).unwrap()];
        assert!(return_conflict(&inclusive, "hi <= n 时返回 cap").is_none());
        assert!(return_conflict(&inclusive, "hi < n 时返回 cap").is_some());
        guides[0].steps[1].when.clear();
        assert!(return_conflict(&guides, "n >= hi 时返回 cap").is_none());
    }

    #[test]
    fn both_shifts_then_rounding_then_all_clamp_exits() {
        let g = guide(SOURCE).unwrap();
        let s = &g.steps;
        assert_eq!(
            s.iter().map(|s| s.line).collect::<Vec<_>>(),
            [51, 52, 53, 54, 55, 56, 57]
        );
        assert!(s[1].action.contains("右移 `(-scale)`"));
        assert_eq!(s[2].when, ["!(scale < 0)"]);
        assert!(s[2].action.contains("左移"));
        assert_eq!(s[3].when, ["(v % 2 != 0)"]);
        assert!(s[3].action.contains("加一"));
        assert_eq!(s[5].when, ["!(v <= lo)", "(v <= hi)"]);
        assert_eq!(s[6].when, ["!(v <= lo)", "!(v <= hi)"]);
        assert_eq!(s[6].action, "返回 `hi`");
    }

    #[test]
    fn unsupported_syntax_or_budget_never_leaves_a_partial_guide() {
        for sub in ["while (v < 2) break;", "goto end;", "++ ;", "v.x += 1;"] {
            assert!(guide(&SOURCE.replace("++v;", sub)).is_none());
        }
        assert!(guide(&SOURCE.replace("++v;", &"++v;".repeat(26))).is_none());
        assert!(guide("int capacity(void) { return 7; }").is_none());
    }

    #[test]
    fn published_steps_are_immutable_and_html_escapes_conditions() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let d: Draft = decode(&vars["article_draft"]).unwrap();
        let baseline = publication::approval(&m, &d).unwrap();
        m.calculation_steps.push(guide(SOURCE).unwrap());
        assert_ne!(baseline, publication::approval(&m, &d).unwrap());
        let (md, html) = render_article(&m, &d);
        assert!(md.contains("第 52、53 行的写入") && html.contains("第 52、53 行的写入"));
        assert!(article_blocks::verify(&md.replace("52、53", "52"), &m, &d).is_err());
        assert!(md.contains("第 54 行") && html.contains("scale &lt; 0"));
        article_blocks::verify(&md, &m, &d).unwrap();
        assert!(article_blocks::verify(&md.replace("加一", "减一"), &m, &d).is_err());
    }
}
