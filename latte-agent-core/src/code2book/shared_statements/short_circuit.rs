//! Check claims about evaluation, not the truth of an arbitrary C expression.
//! Bind both operands to a single, complete multiline if in the primary citation.
use super::*;
use regex::Regex;

#[derive(Debug, Serialize)]
pub(in crate::code2book) struct Rule {
    left: usize,
    right: usize,
    operator: &'static str,
}

impl Rule {
    fn evaluates(&self, left: bool) -> bool {
        left == (self.operator == "&&")
    }
}

fn binary<'a>(n: Node<'a>, raw: &str) -> Option<Node<'a>> {
    let mut expr = n;
    loop {
        expr = match expr.kind() {
            "parenthesized_expression" => expr.named_child(0)?,
            "call_expression"
                if matches!(
                    &raw[expr.child_by_field_name("function")?.byte_range()],
                    "likely" | "unlikely"
                ) =>
            {
                let args = argument_paths::children(expr.child_by_field_name("arguments")?)?;
                let [only] = args.as_slice() else { return None };
                *only
            }
            "binary_expression" => return Some(expr),
            _ => return None,
        };
    }
}

pub(in crate::code2book) fn rules(a: &Article, raw: &str, function: Node<'_>) -> Vec<Rule> {
    let mut result = Vec::new();
    let mut stack = vec![function];
    while let Some(node) = stack.pop() {
        let start = node.start_position().row + 1;
        if start > a.source.end || node.end_position().row + 1 < a.source.start {
            continue;
        }
        stack.extend(node.named_children(&mut node.walk()));
        if node.kind() != "if_statement" || start < a.source.start || node.has_error() {
            continue;
        }
        let Some(test) = node.child_by_field_name("condition") else {
            continue;
        };
        let Some(expr) = binary(test, raw) else {
            continue;
        };
        let (Some(op), Some(lhs), Some(rhs)) = (
            expr.child_by_field_name("operator"),
            expr.child_by_field_name("left"),
            expr.child_by_field_name("right"),
        ) else {
            continue;
        };
        let operator = match &raw[op.byte_range()] {
            "||" => "||",
            "&&" => "&&",
            _ => continue,
        };
        let left = lhs.start_position().row + 1;
        let right = rhs.start_position().row + 1;
        if left >= right
            || lhs.end_position().row + 1 != left
            || test.end_position().row + 1 > a.source.end
        {
            continue;
        }
        // Do not assign "first operand" to a chain or a nested decision.
        if [lhs, rhs].iter().any(|side| {
            let code = &raw[side.byte_range()];
            code.contains("&&") || code.contains("||") || code.contains('?')
        }) {
            continue;
        }
        if a.supporting_sources.iter().any(|s| {
            s.path != a.source.path
                && ((s.start..=s.end).contains(&left) || (s.start..=s.end).contains(&right))
        }) {
            continue;
        }
        result.push(Rule {
            left,
            right,
            operator,
        });
    }
    result
}

// Only take explicit, affirmative statements in one sentence. The two line
// numbers must identify the operands; no cross-example inference.
pub(in crate::code2book) fn conflict(rules: &[Rule], text: &str) -> Option<String> {
    static CLAIM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r"^(?:判断\s*|第\s*)?([0-9]+)\s*行?\s*(?:时实际读取[^。；]{1,90}，[^。；，]{0,28}使)?",
        r"(?:左侧|左边|左操作数|第一个操作数|左侧条件)\s*为\s*(真|假|true|false)\s*(?:后|时)?[，,]?\s*(?:因此|所以|则)?\s*",
        r"(?:(?:第\s*)?([0-9]+)\s*行?\s*(?:的右侧|右侧|右操作数)?\s*(不实际求值|不会求值|不求值|未求值|被跳过|继续求值|实际求值|会求值)",
        r"|(跳过|继续求值|实际求值)\s*(?:第\s*)?([0-9]+)\s*行?)",
        r"(?:[，,。；;\s]|$)"
    )).unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」']) {
            continue;
        }
        let Some(hit) = CLAIM.captures(sentence.trim()) else {
            continue;
        };
        let left = hit[1].parse::<usize>().ok()?;
        let right = hit
            .get(3)
            .or_else(|| hit.get(6))?
            .as_str()
            .parse::<usize>()
            .ok()?;
        let Some(rule) = rules.iter().find(|r| r.left == left && r.right == right) else {
            continue;
        };
        let truth = matches!(&hit[2], "真" | "true");
        let claimed = matches!(
            hit.get(4).or_else(|| hit.get(5))?.as_str(),
            "继续求值" | "实际求值" | "会求值"
        );
        if claimed != rule.evaluates(truth) {
            let value = if truth { "真" } else { "假" };
            let action = if claimed {
                "短路跳过"
            } else {
                "继续求值"
            };
            return Some(format!(
                "第 {left}–{right} 行使用 {}。按本句给出的左侧为{value}，应{action}第 {right} 行的右操作数。请核对左侧结果和求值顺序。",
                rule.operator
            ));
        }
    }
    None
}

pub(in crate::code2book) fn check(a: &Article, raw: &str, text: &str) -> Option<String> {
    let (sites, tree) = parse(&a.source.path, raw)?;
    let f = defining_site(&sites, &a.source)?.syntax_node(&tree)?;
    conflict(&rules(a, raw, f), text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn article() -> Article {
        decode(
            &json!({"key":"a","title":"判断","question":"是否继续？",
            "source":{"path":"a.c","symbol":"pick","start":1,"end":6}})
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn both_operators_and_both_left_values() {
        for (op, left, expected) in [
            ("||", "真", "跳过"),
            ("||", "假", "继续求值"),
            ("&&", "真", "继续求值"),
            ("&&", "假", "跳过"),
        ] {
            let code = format!(
                "int pick(int x) {{\n if (unlikely(x < 8\n {op} (x & (x - 1)) != 0)) {{\n return 1;\n }} return 0;\n}}"
            );
            for action in ["跳过", "继续求值"] {
                let claim = format!("第 2 行左侧为{left}，{action}第 3 行。");
                assert_eq!(
                    check(&article(), &code, &claim).is_some(),
                    action != expected,
                    "{op}: {claim}"
                );
            }
        }
    }

    #[test]
    fn replay_alignment_pair_and_reject_only_explicit_claims() {
        let raw = "int pick(int x) {\n if (unlikely(x < 8\n || (x & (x-1)) != 0)) {\n return 1;\n } return 0;\n}";
        for bad in [
            "判断 2 时实际读取 x 与下限，16 >= 8 使第一个操作数为假，3 不实际求值，4 不跳转。",
            "2 第一个操作数为假，3 不实际求值，4 不跳转。",
        ] {
            assert!(check(&article(), raw, bad).unwrap().contains("继续求值"));
        }
        for ok in [
            "2 左侧为假后继续求值 3 的 (16 & 15) != 0，结果也为假。",
            "2 左侧为假，4 不实际求值。",
            "第 2 行左侧为假，跳过第 3 行吗？",
            "“2 左侧为假，3 不实际求值”是错误的。",
            "2 左侧为假。3 不实际求值。",
        ] {
            assert!(check(&article(), raw, ok).is_none(), "{ok}");
        }
        let claim = "2 左侧为假，3 不实际求值。";
        for op in ["|", "&& x ||", "|| x &&"] {
            assert!(check(&article(), &raw.replace("||", op), claim).is_none());
        }
        let mut a = article();
        a.source.end = 2;
        assert!(check(&a, raw, claim).is_none());
        let mut a = article();
        a.supporting_sources.push(Source {
            path: "b.c".into(),
            ..a.source.clone()
        });
        assert!(check(&a, raw, claim).is_none());
    }
}
