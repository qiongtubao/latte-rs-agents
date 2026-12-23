//! Reject an explicit unconditional update only when its subject, operation
//! and guard are all identifiable. Branch evidence is not a runtime trace.
use super::*;
use std::sync::LazyLock;

fn update(code: &str) -> Option<(String, &'static str)> {
    let source = format!("void f(void){{{code}}}");
    let tree = return_facts::parse_c(&source)?;
    let body = return_facts::definition(&tree, &source, "f")?.child_by_field_name("body")?;
    let expr = body.named_child(0)?.named_child(0)?;
    if body.named_child_count() != 1 || expr.kind() != "update_expression" {
        return None;
    }
    let field = member(expr.child_by_field_name("argument")?, &source)?;
    let op = match &source[expr.child_by_field_name("operator")?.byte_range()] {
        "++" => "增加",
        "--" => "减少",
        _ => return None,
    };
    Some((field.to_owned(), op))
}

pub(in crate::code2book) fn guard_conflict(
    m: &Material,
    term: Option<&str>,
    text: &str,
) -> Option<String> {
    let facts = m.calculation_origins.as_ref()?;
    let writes = facts["member_writes"].as_array()?;
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:每次|每当|总是|必定|必然|无条件|一定会)",
            r"[^，,。；;！？\n]{0,36}?",
            r"(?:(加一|加1|增加|递增|自增|\+\+)|(减一|减1|减少|递减|自减|--)|加减|增减)"
        ))
        .unwrap()
    });
    for sentence in text.split_inclusive(['。', '！', '？', '?', '\n']) {
        if sentence.ends_with(['？', '?']) {
            continue;
        }
        for hit in CLAIM.captures_iter(sentence) {
            let claim = hit.get(0)?;
            let prefix = &sentence[..claim.start()];
            let clause = prefix
                .rsplit(['，', ',', '；', ';'])
                .next()
                .unwrap_or_default();
            if [
                "不",
                "未必",
                "并非",
                "可能",
                "如果",
                "假设",
                "满足",
                "是否",
                "仅当",
                "只有",
                "条件成立",
            ]
            .iter()
            .any(|s| clause.contains(s) || claim.as_str().contains(s))
            {
                continue;
            }
            for row in writes {
                let Some(guards) = row["guards"].as_array().filter(|v| !v.is_empty()) else {
                    continue;
                };
                // A loop bound does not contradict "on every iteration".
                if !guards
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|g| matches!(g.split_whitespace().nth(1), Some("if" | "unless")))
                {
                    continue;
                }
                let Some((field, direction)) = row["code"].as_str().and_then(update) else {
                    continue;
                };
                if (hit.get(1).is_some() && direction != "增加")
                    || (hit.get(2).is_some() && direction != "减少")
                {
                    continue;
                }
                let owner = row["in"].as_str().unwrap_or_default();
                let local = &sentence[claim.start() - clause.len()..claim.end()];
                // Do not carry a subject across a comma when a new identifier
                // is present. A glossary key can supply an omitted subject.
                let inherited = !local.bytes().any(|b| b.is_ascii_alphabetic() || b == b'_')
                    && (crate::learn_cite::contains_word(prefix, &field)
                        || term.is_some_and(|t| crate::learn_cite::contains_word(t, &field)));
                let named = inherited || crate::learn_cite::contains_word(local, &field);
                if !named {
                    continue;
                }
                let conditions = guards
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("，");
                return Some(format!("{} 第 {} 行的 {owner} 仅在分支内{} {field}。条件为 {conditions}。不能由该处推断每次都会更新。",m.source_path,row["start"],direction));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Material {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let raw = "void adjust(void) {\n if (active) state->order[i]++;\n else state->order[i]--;\n for (; more;) state->count++;\n state->size++;\n}";
        let tree = return_facts::parse_c(raw).unwrap();
        let mut stack = vec![tree.root_node()];
        let mut writes = Vec::new();
        while let Some(node) = stack.pop() {
            if node.kind() == "expression_statement" {
                writes.push(guarded_write(raw, node).unwrap());
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        m.calculation_origins = Some(json!({"member_writes":writes}));
        m
    }

    #[test]
    fn checks_direction_and_else_polarity_and_does_not_transfer_subjects() {
        let m = fixture();
        let check = |s| guard_conflict(&m, None, s);
        assert!(check("order 每次都会加一")
            .unwrap()
            .contains("2 if (active)"));
        assert!(check("order 总是自减")
            .unwrap()
            .contains("2 unless (active)"));
        assert!(
            check("根据 state->order[k] 计算结果；初始为 1，在每次回收时会被加一或减一。")
                .is_some()
        );
        assert!(guard_conflict(&m, Some("order（指数）"), "每次操作时会被加减").is_some());
        for text in [
            "order 并非每次都加一",
            "order 每次可能递增",
            "order 每次满足条件时加一",
            "order 每次都减一吗？",
            "order 不一定会增加",
            "order 先读取，size 每次递增",
            "reorder 总是自减",
            "count 每次循环都增加",
            "size 总是递增",
        ] {
            assert!(check(text).is_none(), "{text}");
        }
    }

    #[test]
    fn submission_reports_each_conflicting_field() {
        let m = fixture();
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.explanation = "order 在每次请求时都会递增".into();
        draft.recap = draft.explanation.clone();
        draft.notes.insert(42, draft.explanation.clone());
        draft
            .terms
            .insert("order".into(), "每次请求后必定增加".into());
        let errors = article_contract::check_submission(&draft, &m)
            .unwrap_err()
            .reason();
        for field in ["notes.42", "explanation", "recap", "terms.order"] {
            assert!(errors.contains(field), "{errors}");
        }
    }
}
