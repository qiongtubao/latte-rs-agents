//! Keep a caller's branch distinct from a helper's local write guards.
//! These are necessary path conditions, not claims about object identity
//! or proof that either update actually executed.
use super::*;
use std::sync::LazyLock;

#[derive(Default)]
pub(super) struct Paths<'a> {
    definitions: BTreeMap<&'a str, usize>,
    calls: BTreeMap<&'a str, Vec<Node<'a>>>,
    updates: BTreeMap<&'a str, Vec<(Node<'a>, bool)>>,
}

fn owner<'a>(mut n: Node<'a>, src: &'a str) -> Option<&'a str> {
    while n.kind() != "function_definition" {
        n = n.parent()?;
    }
    function_name(n, src)
}

fn branches(mut n: Node<'_>) -> Vec<(Node<'_>, bool)> {
    let mut result = Vec::new();
    while let Some(parent) = n.parent() {
        if parent.kind() == "function_definition" {
            break;
        }
        if parent.kind() == "if_statement" {
            result.push((parent, parent.child_by_field_name("consequence") == Some(n)));
        }
        n = parent;
    }
    result
}

impl<'a> Paths<'a> {
    pub(super) fn visit(&mut self, n: Node<'a>, src: &'a str) {
        if n.kind() == "function_definition" {
            if let Some(name) = function_name(n, src) {
                *self.definitions.entry(name).or_default() += 1;
            }
        } else if n.kind() == "call_expression" {
            if let Some(f) = n
                .child_by_field_name("function")
                .filter(|f| f.kind() == "identifier")
            {
                self.calls.entry(&src[f.byte_range()]).or_default().push(n);
            }
        }
    }

    pub(super) fn write(&mut self, field: &'a str, stmt: Node<'a>, expr: Node<'a>, src: &str) {
        if expr.kind() == "update_expression" {
            if let Some(op) = expr.child_by_field_name("operator") {
                self.updates
                    .entry(field)
                    .or_default()
                    .push((stmt, &src[op.byte_range()] == "++"));
            }
        }
    }

    fn call(&self, name: &str) -> Option<Node<'a>> {
        let [call] = self.calls.get(name)?.as_slice() else {
            return None;
        };
        let stmt = call.parent()?;
        (stmt.kind() == "expression_statement" && !stmt.has_error()).then_some(stmt)
    }

    fn pair(&self, src: &str, field: &str, updates: &[(Node<'a>, bool)]) -> Option<Value> {
        let &[(mut a, inc), (mut b, other)] = updates else {
            return None;
        };
        if inc == other {
            return None;
        }
        let (left, right) = (owner(a, src)?, owner(b, src)?);
        if self.definitions.get(left) != Some(&1) || self.definitions.get(right) != Some(&1) {
            return None;
        }
        let target = |stmt: Node<'a>| {
            let lhs = stmt.named_child(0)?.child_by_field_name("argument")?;
            Some(src[lhs.byte_range()].split_whitespace().collect::<String>())
        };
        if target(a)? != target(b)? {
            return None;
        }
        let (up, down) = if inc { (a, b) } else { (b, a) };
        let mut via = None;
        if left != right {
            let from_left = self.call(right).filter(|n| owner(*n, src) == Some(left));
            let from_right = self.call(left).filter(|n| owner(*n, src) == Some(right));
            match (from_left, from_right) {
                (Some(n), None) => b = n,
                (None, Some(n)) => a = n,
                _ => return None,
            }
            via = from_left.or(from_right);
        }
        let other_path = branches(b);
        for (node, positive) in branches(a) {
            if !other_path.contains(&(node, !positive)) {
                continue;
            }
            let condition = node.child_by_field_name("condition")?;
            if condition.has_error() || condition.byte_range().len() > 180 {
                return None;
            }
            let mut fact = json!({"field":field,"line":condition.start_position().row+1,
                "condition":&src[condition.byte_range()],"increment_when_true":inc==positive,
                "up":up.start_position().row+1,"down":down.start_position().row+1});
            if let Some(stmt) = via {
                fact["call_line"] = json!(stmt.start_position().row + 1);
                let mut extra = Vec::new();
                for (guard, truth) in branches(stmt).into_iter().rev() {
                    if guard == node {
                        continue;
                    }
                    let expr = guard.child_by_field_name("condition")?;
                    if expr.has_error() || expr.byte_range().len() > 180 {
                        return None;
                    }
                    let test = &src[expr.byte_range()];
                    extra.push(if truth {
                        test.to_owned()
                    } else {
                        format!("!{test}")
                    });
                }
                if !extra.is_empty() {
                    fact["via"] = json!(extra);
                }
                fact["call_up"] = json!(if inc { a != up } else { b != up });
            }
            return Some(fact);
        }
        None
    }

    pub(super) fn attach(&self, src: &str, out: &mut Value) {
        let pairs = self
            .updates
            .iter()
            .filter_map(|(name, rows)| self.pair(src, name, rows))
            .collect::<Vec<_>>();
        if pairs.is_empty() {
            return;
        }
        out["branch_updates"] = json!(pairs);
        if !compact(out).is_ok_and(|s| s.len() <= MAX_REVIEW_TAIL_BYTES) {
            out.as_object_mut().unwrap().remove("branch_updates");
        }
    }
}

// A cited call/write site fixes the necessary caller polarity even when
// the description of the arithmetic appears in a different clause.
fn site_conflict(pair: &Value, sentence: &str) -> Option<String> {
    static SITE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"为(真|假)时[，,]?(?:经由?|走到?|进入|执行|调用|在|到)?第([0-9]+)行").unwrap()
    });
    let text = sentence.split_whitespace().collect::<String>().replace('`', "");
    let expr = pair["condition"].as_str()?;
    let condition = expr.split_whitespace().collect::<String>();
    let inc = pair["increment_when_true"].as_bool()?;
    for hit in SITE.captures_iter(&text) {
        let prefix = &text[..hit.get(0)?.start()];
        let Some(before) = prefix.strip_suffix(&condition) else { continue };
        if before.ends_with('!') || before.ends_with("并非") {
            continue;
        }
        let line = hit[2].parse::<u64>().ok()?;
        let mut polarities = BTreeSet::new();
        for (site, increasing) in [
            ("up", Some(true)),
            ("down", Some(false)),
            ("call_line", pair["call_up"].as_bool()),
        ] {
            if pair[site].as_u64() == Some(line) {
                polarities.insert(increasing? == inc);
            }
        }
        if polarities.len() == 1 && !polarities.contains(&(&hit[1] == "真")) {
            let expected = if polarities.contains(&true) { "真" } else { "假" };
            return Some(format!("第 {line} 行所在路径要求第 {} 行 {expr} 为{expected}，还需满足路径内部条件。", pair["line"]));
        }
    }
    None
}

// A named write site can be wrong even without a claim about timing.
// Compare only the two distinct owners of a verified opposite-update pair.
fn owner_conflict(facts: &Value, pair: &Value, sentence: &str) -> Option<String> {
    static OWNER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:里|中)的(递增|递减|自增|自减)").unwrap()
    });
    let rows = facts["member_writes"].as_array()?;
    let owner = |site: &str| {
        let mut hits = rows.iter().filter(|row| row["start"] == pair[site]);
        let name = hits.next()?["in"].as_str()?;
        hits.next().is_none().then_some(name)
    };
    let (up, down) = (owner("up")?, owner("down")?);
    if up == down { return None; }
    for hit in OWNER.captures_iter(sentence) {
        let prefix = &sentence[..hit.get(0)?.start()];
        if ["并非", "不是", "不能", "误以为", "是否"].iter().any(|w| prefix.contains(w)) {
            continue;
        }
        let (expected, other) = match &hit[2] {
            "递增" | "自增" => (up, down),
            _ => (down, up),
        };
        if &hit[1] == other {
            return Some(format!("{} 的{}写入位于 {expected}。第 {} 行由 {up} 加一，第 {} 行由 {down} 减一。", pair["field"].as_str()?, &hit[2], pair["up"], pair["down"]));
        }
    }
    None
}

pub(super) fn conflict(facts: &Value, term: Option<&str>, text: &str) -> Option<String> {
    let pairs = facts["branch_updates"].as_array()?;
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:时|后|每次|每当|若|当|如果|则|为真|为假)[^，,。；;！？\n]{0,40}?",
            r"(?:(加\s*[1一]|增加|增大|递增|自增|\+\+)|(减\s*[1一]|减少|减小|递减|自减|--))"
        ))
        .unwrap()
    });
    for pair in pairs {
        let field = pair["field"].as_str()?;
        let expr = pair["condition"].as_str()?;
        let inc = pair["increment_when_true"].as_bool()?;
        let test = expr.split_whitespace().collect::<String>();
        let test = test
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(&test);
        let mentions = |s: &str| crate::learn_cite::contains_word(s, field);
        for sentence in text.split_inclusive(['。', '！', '？', '?', '\n']) {
            if sentence.ends_with(['？', '?']) {
                continue;
            }
            if term.is_some_and(mentions) || mentions(sentence) {
                if let Some(reason) = site_conflict(pair, sentence).or_else(|| owner_conflict(facts, pair, sentence)) {
                    return Some(reason);
                }
            }
            for hit in CLAIM.captures_iter(sentence) {
                let found = hit.get(0)?;
                // An indirect question about timing gives no branch condition.
                if found.as_str().starts_with('时')
                    && (sentence[..found.start()].ends_with('何')
                        || sentence[..found.start()].ends_with("什么"))
                {
                    continue;
                }
                let prefix = &sentence[..found.end()];
                let clause = prefix.rsplit(['，', ',', '；', ';']).next()?;
                if ["是否", "未必", "不一定", "并非", "不会", "假设", "可能"]
                    .iter()
                    .any(|w| clause.contains(w))
                {
                    continue;
                }
                let compact = clause.split_whitespace().collect::<String>();
                let scoped = term.is_some_and(mentions) || mentions(prefix);
                let subject = compact.replace(test, "");
                let op = hit.get(1).or_else(|| hit.get(2))?;
                if sentence[..op.start()].trim_end().ends_with("不走") {
                    continue;
                }
                let direct = guards::direct_predicate(&sentence[..op.start()]);
                let named_owner = facts["member_writes"].as_array()?.iter().any(|row| {
                    row["in"]
                        .as_str()
                        .is_some_and(|name| crate::learn_cite::contains_word(clause, name))
                        && row["code"].as_str().is_some_and(mentions)
                });
                if !mentions(clause)
                    && !(scoped
                        && (named_owner
                            || (direct
                                && !subject
                                    .bytes()
                                    .any(|b| b.is_ascii_alphabetic() || b == b'_'))))
                {
                    continue;
                }
                let increasing = hit.get(1).is_some();
                let positive = increasing == inc;
                let negative = compact.contains(&format!("!({test})"))
                    || (identifier(test) && compact.contains(&format!("!{test}")))
                    || compact.contains(&format!("{test}为假"))
                    || compact.contains(&format!("{test})为假"));
                let cited = crate::learn_cite::contains_word(&compact, test);
                // A helper-local explanation may cite its own guard instead
                // of repeating the caller path printed by the engine.
                let site = &pair[if increasing { "up" } else { "down" }];
                let write = facts["member_writes"].as_array()?.iter().find(|row| {
                    row["start"] == *site && row["code"].as_str().is_some_and(mentions)
                });
                let wrong_owner = named_owner
                    && write.is_some_and(|row| {
                        row["in"]
                            .as_str()
                            .is_some_and(|name| !crate::learn_cite::contains_word(clause, name))
                    });
                let local = write.is_some_and(|row| {
                    row["guards"].as_array().is_some_and(|guards| {
                        guards.iter().any(|g| {
                            let Some(raw) = g["must_be_true"].as_str().filter(|v| *v != expr)
                            else {
                                return false;
                            };
                            let raw = raw.split_whitespace().collect::<String>();
                            let guard = raw
                                .strip_prefix('(')
                                .and_then(|v| v.strip_suffix(')'))
                                .unwrap_or(&raw);
                            crate::learn_cite::contains_word(&compact, guard)
                                && !compact.contains(&format!("!({guard})"))
                        })
                    })
                });
                // A comma can separate the caller test from the write.
                // Require both an explicit polarity and this exact write site
                // before carrying a condition across clause boundaries.
                let linked = site.as_u64().is_some_and(|line| {
                    if !compact.contains(&format!("第{line}行")) {
                        return false;
                    }
                    let prior = prefix.split_whitespace().collect::<String>();
                    let Some((_, tail)) =
                        prior.rsplit_once(expr.split_whitespace().collect::<String>().as_str())
                    else {
                        return false;
                    };
                    let polarity = tail.trim_start_matches(['，', ',', '`']);
                    let expected = if positive { "为真" } else { "为假" };
                    polarity.starts_with(expected)
                        && !polarity[expected.len()..].contains("为真")
                        && !polarity[expected.len()..].contains("为假")
                });
                if !wrong_owner
                    && (if cited {
                        positive != negative
                    } else {
                        local || linked
                    })
                {
                    continue;
                }
                let path = pair["call_line"]
                    .as_u64()
                    .map(|line| {
                        format!(
                            "，{}路径经第 {line} 行调用",
                            if pair["call_up"] == true {
                                "递增"
                            } else {
                                "递减"
                            }
                        )
                    })
                    .unwrap_or_default();
                let fragment = clause.trim().chars().take(80).collect::<String>();
                let mut evidence = String::new();
                if let Some(row) = write {
                    let conditions = row["guards"].as_array().into_iter().flatten()
                        .filter_map(|g| g["must_be_true"].as_str())
                        .filter(|guard| *guard != expr)
                        .collect::<Vec<_>>().join(" && ");
                    if !conditions.is_empty() {
                        let excerpt = conditions.chars().take(240).collect::<String>();
                        evidence = format!("第 {site} 行写入的局部条件为 {excerpt}。");
                    }
                }
                return Some(format!("对 {field} 的增减条件缺少可核对的分支依据。「{fragment}」{evidence}第 {} 行 {expr} 为真时走{}路径，为假时走{}路径{path}。请明确引用条件并保留各自的内部限制，或只说明该字段在计算中的用途。",pair["line"],if inc {"递增"}else{"递减"},if inc {"递减"}else{"递增"}));
            }
        }
    }
    None
}
