//! Check equality at a comparison, never infer the outcome of an enclosing
//! conjunction, disjunction or function from one operand.
use super::*;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Comparison {
    line: usize,
    left: String,
    op: String,
    right: String,
}

pub(super) fn extract(raw: &str, src: &Source) -> Vec<Comparison> {
    let Ok(lang) = graph_language(&src.path) else {
        return vec![];
    };
    let Some(tree) = source_snapshot::parse(lang, raw) else {
        return vec![];
    };
    let mut stack = vec![tree.root_node()];
    let mut out = Vec::new();
    while let Some(node) = stack.pop() {
        if node.start_position().row >= src.end || node.end_position().row + 1 < src.start {
            continue;
        }
        if node.kind() == "binary_expression"
            && !node.has_error()
            && node.start_position().row == node.end_position().row
        {
            if let (Some(a), Some(op), Some(b)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("operator"),
                node.child_by_field_name("right"),
            ) {
                let op = &raw[op.byte_range()];
                if a.kind() == "identifier"
                    && b.kind() == "identifier"
                    && matches!(op, ">=" | ">" | "<=" | "<")
                {
                    out.push(Comparison {
                        line: node.start_position().row + 1,
                        left: raw[a.byte_range()].into(),
                        op: op.into(),
                        right: raw[b.byte_range()].into(),
                    });
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    out.sort_by_key(|c| c.line);
    out
}

static PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([a-zA-Z_][a-zA-Z_0-9]*)[`\s]*(>=|<=|>|<|≥|≤|达到或超过|大于或等于|小于或等于|大于等于|小于等于|不小于|不大于|不超过|小于|大于|超过|达到)[`\s]*([a-zA-Z_][a-zA-Z_0-9]*)").unwrap()
});
pub(super) fn applicable(task: &Value) -> bool {
    task["checks"].as_object().is_some_and(|items| {
        items
            .values()
            .any(|c| PAIR.is_match(c["basis"].as_str().unwrap_or_default()))
    })
}
fn comparisons(text: &str, c: &Comparison) -> BTreeSet<&'static str> {
    PAIR.captures_iter(text)
        .filter(|m| m[1] == c.left && m[3] == c.right)
        .map(|m| match &m[2] {
            ">=" | "≥" | "达到或超过" | "大于或等于" | "大于等于" | "不小于" | "达到" => {
                ">="
            }
            "<=" | "≤" | "小于或等于" | "小于等于" | "不大于" | "不超过" => "<=",
            ">" | "大于" | "超过" => ">",
            _ => "<",
        })
        .collect()
}

fn conflict(c: &Comparison, check: &Value) -> Option<String> {
    let basis = comparisons(check["basis"].as_str()?, c);
    if basis.len() != 1 {
        return None;
    }
    let expected = *basis.first()?;
    // A contrast can intentionally describe the opposite side.
    if expected != c.op
        && !matches!(
            (expected, c.op.as_str()),
            ("<", ">=") | (">", "<=") | ("<=", ">") | (">=", "<")
        )
    {
        return None;
    }
    let mut fields = vec![];
    for (field, title) in [("question", "问题"), ("criterion", "验收标准")] {
        let text = check[field].as_str()?;
        let ops = comparisons(text, c);
        let explicit = ops.len() == 1
            && ops.iter().any(|op| {
                matches!(
                    (expected, *op),
                    (">=", ">") | (">", ">=") | ("<=", "<") | ("<", "<=")
                )
            })
            && ![
                "未触发",
                "不会触发",
                "不满足",
                "不是",
                "并非",
                "误以为",
                "举例",
                "例如",
                "相等",
                "恰好",
            ]
            .iter()
            .any(|p| text.contains(p));
        // Only flag a narrow, positive threshold phrase. A negation, a
        // counterexample or an explicit equality case needs semantic review.
        let prose = c.right.eq_ignore_ascii_case("threshold")
            && expected == ">="
            && ["超过阈值", "超过分配阈值", "大于阈值"]
                .iter()
                .any(|phrase| text.contains(phrase))
            && ![
                "未超过",
                "没有超过",
                "没有大于",
                "未大于",
                "举例",
                "例如",
                "不超过",
                "没超过",
                "不大于",
                "达到",
                "等于",
                "相等",
                "并非",
                "不是",
                "误以为",
                "恰好",
                "刚好",
                "≥",
                ">=",
            ]
            .iter()
            .any(|p| text.contains(p));
        if explicit || prose {
            fields.push(title);
        }
    }
    if fields.is_empty() {
        return None;
    }
    Some(format!(
        "{}与目录条件 {} {} {} 的边界可能不一致。请明确两边相等时的情况。",
        fields.join("、"),
        c.left,
        expected,
        c.right
    ))
}

// Never manufacture a model verdict. A deterministic warning can still
// withhold disputed writing instructions until someone fixes the check.
pub(super) fn preflight(data: &Value, task: &mut Value) {
    let mut notes = BTreeMap::new();
    for (id, check) in data["checks"].as_object().unwrap() {
        let (rows, issue) = inspect(data, check);
        if rows.is_empty() {
            continue;
        }
        if issue.is_some() {
            task["source_blocked"] = json!(true);
        }
        notes.insert(id, json!({"boundaries":rows,"warning":issue}));
    }
    if !notes.is_empty() {
        task["preflight"] = json!(notes);
    }
}

pub(super) fn inspect(data: &Value, check: &Value) -> (Vec<Value>, Option<String>) {
    let mut rows = vec![];
    let mut issue = None;
    let Some(guards) = data["comparisons"].as_array() else {
        return (rows, issue);
    };
    for entry in guards {
        let Ok(c) = serde_json::from_value::<Comparison>(entry.clone()) else {
            continue;
        };
        if comparisons(check["basis"].as_str().unwrap_or_default(), &c).is_empty() {
            continue;
        }
        if guards.iter().any(|other| {
            other["left"] == c.left && other["right"] == c.right && other["op"] != c.op
        }) {
            continue;
        }
        let note = format!(
            "L{} · {} {} {} · 两边相等时，此比较为{}",
            c.line,
            c.left,
            c.op,
            c.right,
            if c.op.contains('=') { "真" } else { "假" }
        );
        if let Some(reason) = conflict(&c, check) {
            issue.get_or_insert_with(|| format!("{note}。{reason}"));
        }
        rows.push(json!(note));
    }
    (rows, issue)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet_for(raw: &str) -> Value {
        let src = Source {
            path: "a.h".into(),
            start: 1,
            end: raw.lines().count(),
            symbol: "f".into(),
            definition: None,
        };
        json!({"comparisons":extract(raw,&src)})
    }
    #[test]
    fn ignore_comments_and_strings_and_only_speak_for_the_comparison() {
        let data = packet_for(
            "int f(int size) {\n// if (size >= MAX)\nconst char *s = \"size >= MAX\";\nif (size > MAX || !ready) return 1;\nreturn 0; }",
        );
        assert_eq!(data["comparisons"].as_array().unwrap().len(), 1);
        let mut check = json!({"basis":"size ≤ MAX","question":"未超限时会怎样？","criterion":"未触发 size 大于 MAX 的分支"});
        let (notes, warning) = inspect(&data, &check);
        assert!(warning.is_none());
        assert_eq!(notes[0], "L4 · size > MAX · 两边相等时，此比较为假");
        check["criterion"] = json!("size < MAX 时继续判断");
        assert!(inspect(&data, &check).1.is_some());
    }
    #[test]
    fn threshold_is_inclusive_even_when_the_reader_says_otherwise() {
        let data = packet_for("void f(){ if (unlikely(allocated_after >= threshold)) return; }");
        let mut check = json!({"basis":"allocated_after >= threshold","question":"超过阈值才走备用路径吗？","criterion":"达到阈值即返回"});
        assert!(inspect(&data, &check).1.unwrap().contains("比较为真"));
        for good in [
            "达到或超过阈值时会发生什么？",
            "没有超过阈值就一定安全吗？",
            "恰好等于和超过阈值会怎样？",
            "碰到分配阈值后会怎样？",
        ] {
            check["question"] = json!(good);
            assert!(inspect(&data, &check).1.is_none());
        }
        check["criterion"] = json!("allocated_after > threshold 时直接返回");
        assert!(inspect(&data, &check).1.unwrap().contains("验收标准"));
        check["basis"] = json!("other >= threshold");
        assert!(inspect(&data, &check).0.is_empty());
    }
    #[test]
    fn ambiguous_guards_do_not_produce_an_automatic_verdict() {
        let data = packet_for("void f(){ if(x>=threshold) foo(); if(x>threshold) bar(); }");
        let check = json!({"basis":"x >= threshold","question":"超过阈值时呢？","criterion":"x > threshold"});
        assert!(inspect(&data, &check).0.is_empty());
    }
    #[test]
    fn before_any_review_disputed_checks_are_withheld_without_inventing_a_verdict() {
        let mut data = packet_for("void f(){ if(x>=threshold) foo(); }");
        data["checks"] = json!({"one":{"basis":"x >= threshold","question":"超过阈值时会怎样？","criterion":"x >= threshold 时会调用函数。"}});
        let mut task = json!({"checks":data["checks"],"goal":"什么情况到达阈值？"});
        assert!(applicable(&task));
        preflight(&data, &mut task);
        assert!(task["preflight"]["one"]["warning"].is_string());
        assert!(task.get("source_audit").is_none());
        assert!(
            handoff(&json!("origin"), &json!("怎样处理？"), &task)
                .get("checks")
                .is_none()
        );
    }
    #[test]
    fn old_positive_audit_cannot_override_a_detected_gap() {
        let mut data = packet_for("void f(){ if(x>=threshold) foo(); }");
        data["focus"] = json!({"start":1,"end":1});
        data["lines"] = json!({"1":"void f(){ if(x>=threshold) foo(); }"});
        data["checks"] = json!({"one":{"basis":"x >= threshold","question":"超过阈值时会怎样？","criterion":"x >= threshold 时会调用函数。"}});
        let mut old = data.clone();
        old.as_object_mut().unwrap().remove("comparisons");
        let record = Record {
            model: "test".into(),
            stamp: digest(&old).unwrap(),
            findings: BTreeMap::from([(
                "one".into(),
                Finding {
                    label: "supported".into(),
                    reason: "所有条件都符合源码。".into(),
                    lines: vec![1],
                },
            )]),
        };
        let report = render(&data, &record).unwrap();
        assert_eq!(report["items"]["one"]["label"], "unsure");
    }
}
