//! Exact call quotations may refer to a line outside the displayed excerpt.
//! Keep only unique, complete calls in the pinned enclosing function.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Site {
    call: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assigned_to: Option<String>,
    end: usize,
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect()
}

pub(super) fn index(raw: &str, body: Node<'_>) -> BTreeMap<usize, Site> {
    let mut pending = vec![body];
    let mut sites = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut repeated = std::collections::BTreeSet::new();
    let mut crowded = std::collections::BTreeSet::new();
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
        if node.kind() != "call_expression" {
            continue;
        }
        let Some(name) = node.child_by_field_name("function") else {
            continue;
        };
        if name.kind() != "identifier" {
            continue;
        }
        let call = &raw[node.byte_range()];
        if call.len() > 200
            || !call
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_(),&* \n\t\r".contains(c))
        {
            continue;
        }
        let call = normalize(call);
        if !seen.insert(call.clone()) {
            repeated.insert(call.clone());
        }
        let Some(parent) = node.parent() else {
            continue;
        };
        let assigned_to = if parent.kind() == "assignment_expression" {
            let Some(left) = parent.child_by_field_name("left") else {
                continue;
            };
            if left.kind() != "identifier"
                || parent.child_by_field_name("right") != Some(node)
                || !parent
                    .child_by_field_name("operator")
                    .is_some_and(|op| &raw[op.byte_range()] == "=")
                || parent.start_position().row != node.start_position().row
            {
                continue;
            }
            Some(raw[left.byte_range()].to_owned())
        } else if matches!(parent.kind(), "expression_statement" | "return_statement") {
            None
        } else {
            continue;
        };
        let line = node.start_position().row + 1;
        if sites
            .insert(
                line,
                Site {
                    call,
                    assigned_to,
                    end: node.end_position().row + 1,
                },
            )
            .is_some()
        {
            crowded.insert(line);
        }
    }
    sites.retain(|line, site| !crowded.contains(line) && !repeated.contains(&site.call));
    sites
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains("行") || !text.contains('(') {
        return None;
    }
    let guide = m.calculation_steps.first()?;
    let scope = guide.definition.as_ref()?;
    if guide.function != m.symbol || scope.sites.is_empty() {
        return None;
    }
    static QUOTE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，,：:；;]) *第 *([0-9]+) *行 *(?:调用 *)?\x60?",
            r"(?:([a-zA-Z_][a-zA-Z_0-9]*) *= *)?",
            r"([a-zA-Z_][a-zA-Z_0-9]* *\()"
        ))
        .unwrap()
    });
    let overlaps = |line| article_contract::locations::overlaps_other_file(m, line);
    for sentence in text.split(['。', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        for c in QUOTE.captures_iter(sentence) {
            let Ok(line) = c[1].parse::<usize>() else {
                continue;
            };
            if !(scope.start..=scope.end).contains(&line) || overlaps(line) {
                continue;
            }
            // The AST supplies the closing parenthesis, including nested
            // calls. A prefix ending at an inner argument is insufficient.
            let quoted: String = sentence[c.get(3)?.start()..]
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .take(200)
                .collect();
            let Some((&start, site)) = scope
                .sites
                .iter()
                .find(|(_, s)| quoted.starts_with(&s.call))
            else {
                continue;
            };
            if (start..=site.end).contains(&line)
                || overlaps(start)
                || c.get(2)
                    .is_some_and(|lhs| Some(lhs.as_str()) != site.assigned_to.as_deref())
            {
                continue;
            }
            return Some(format!(
                "{} 的 {} 中，{} 从第 {start} 行开始，请核对第 {line} 行的引用。",
                m.source_path, m.symbol, site.call
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "int choose(int n) {
 int value;
 value = load(n, &n);
 if (!value) {
  return 0;
 }
 return value;
}";
    fn material(raw: &str) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.symbol = "choose".into();
        m.start_line = 4;
        m.code = raw.lines().skip(3).take(3).map(str::to_owned).collect();
        let src = Source {
            symbol: m.symbol.clone(),
            path: "a.c".into(),
            start: 4,
            end: 6,
            definition: Some(Definition { start: 1, end: 8 }),
        };
        include(raw, &src, &mut m);
        decode(&compact(&m).unwrap()).unwrap()
    }
    #[test]
    fn assignment_before_excerpt_is_checked_after_replay() {
        let mut m = material(RAW);
        let bad = "前置步骤：第 2 行 value = load(n, &n); 取得输入。";
        for text in [bad, "第 6 行调用 load(n,&n)。"] {
            assert!(article_contract::prose_error(&m, text)
                .unwrap()
                .contains("第 3 行"));
            assert!(article_contract::locations::conflict(&m, text).is_some());
        }
        let good = "第 3 行 value = load(n, &n); 取得输入。";
        let draft = format!("读取参数。{bad}检查结果。");
        let edit = sentence::Edit::locate(&m, &draft, None).unwrap();
        assert_eq!(
            edit.apply(&draft, good).unwrap(),
            format!("读取参数。{good}检查结果。")
        );
        for text in [
            good,
            "第2行 other = load(n, &n);",
            "第2行 load(n,&x)",
            "第9行 load(n,&n)",
            "第2行 load(n,&n) 吗？",
            "“第2行 load(n,&n)”",
        ] {
            assert!(conflict(&m, text).is_none(), "{text}");
        }
        let nested = material(&RAW.replace("load(n, &n)", "load(index(n), &n)"));
        assert!(conflict(&nested, "第 2 行 value = load(index(n), &n);").is_some());
        assert!(conflict(&nested, "第 2 行 value = load(index(n), &x);").is_none());
        assert!(conflict(&nested, "第 2 行 value = load(index(n)").is_none());
        let duplicate = material(&RAW.replace("return value;", "return load(n, &n);"));
        assert!(conflict(&duplicate, bad).is_none());
        m.supporting_evidence.push(
            serde_json::from_value(json!({
                "source":{"path":"other.c","symbol":"other","start":2,"end":2},
                "code":["value = load(n,&n);"]
            }))
            .unwrap(),
        );
        assert!(conflict(&m, bad).is_none());
    }
}
