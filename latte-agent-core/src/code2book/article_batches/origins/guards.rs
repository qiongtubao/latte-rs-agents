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

// Keep legacy receipts readable during replay. New facts encode the
// branch requirement separately from the verbatim source expression.
fn branch(value: &Value) -> Option<(usize, bool, &str)> {
    if let Some(old) = value.as_str() {
        let (line, body) = old.split_once(' ')?;
        let (kind, expr) = body.split_once(' ')?;
        return match kind {
            "if" | "unless" => Some((line.parse().ok()?, kind == "if", expr)),
            _ => None,
        };
    }
    let line = usize::try_from(value["line"].as_u64()?).ok()?;
    if let Some(expr) = value["must_be_false"].as_str() {
        return Some((line, false, expr));
    }
    Some((line, true, value["must_be_true"].as_str()?))
}

fn describe((line, required, expr): (usize, bool, &str)) -> String {
    format!(
        "第 {line} 行 {expr} 必须为{}",
        if required { "真" } else { "假" }
    )
}

// Only inherit an omitted subject for a direct predicate. A comparison
// such as "每次补的货按 2 倍递减" describes a result, not a field update.
pub(super) fn direct_predicate(before: &str) -> bool {
    static DIRECT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:时|后|每次|每当|总是|必定|必然|无条件|一定会|则|为真|为假)\s*(?:都|就|才)?(?:会|将)?(?:被|自动|执行|进行)?\s*$").unwrap()
    });
    DIRECT.is_match(before)
}

pub(in crate::code2book) fn guard_conflict(
    m: &Material,
    term: Option<&str>,
    text: &str,
) -> Option<String> {
    let facts = m.calculation_origins.as_ref()?;
    if let Some(error) = bounds::conflict(facts, term, text) {
        return Some(error);
    }
    if let Some(error) = branches::conflict(facts, term, text) {
        return Some(error);
    }
    let writes = facts["member_writes"].as_array()?;
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:每次|每当|总是|必定|必然|无条件|一定会)",
            r"[^，,。；;！？\n]{0,36}?",
            r"(?:(加一|加1|增加|递增|自增|\+\+)|(减一|减1|减少|递减|自减|--)|(加减|增减))"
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
                if !guards.iter().any(|g| branch(g).is_some()) {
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
                let op = hit
                    .get(1)
                    .or_else(|| hit.get(2))
                    .or_else(|| hit.get(3))?
                    .start();
                let inherited = direct_predicate(&sentence[..op])
                    && !local.bytes().any(|b| b.is_ascii_alphabetic() || b == b'_')
                    && (crate::learn_cite::contains_word(prefix, &field)
                        || term.is_some_and(|t| crate::learn_cite::contains_word(t, &field)));
                let named = inherited || crate::learn_cite::contains_word(local, &field);
                if !named {
                    continue;
                }
                let conditions = guards
                    .iter()
                    .filter_map(branch)
                    .map(describe)
                    .collect::<Vec<_>>()
                    .join("，");
                return Some(format!(
                    "{} 第 {} 行的 {owner} 仅在分支内{} {field}。条件为 {conditions}。不能由该处推断每次都会更新。",
                    m.source_path, row["start"], direction
                ));
            }
        }
    }
    None
}

// Only check explicit references to fields or pointers. The existence of
// an identifier in a snippet is necessary here, not evidence of a store.
fn cites_identifier(value: &Value, id: &str) -> bool {
    match value {
        Value::Array(items) => items.iter().any(|item| cites_identifier(item, id)),
        Value::Object(obj) => obj.iter().any(|(key, item)| {
            if key == "code" {
                item.as_str()
                    .is_some_and(|s| crate::learn_cite::contains_word(s, id))
            } else {
                cites_identifier(item, id)
            }
        }),
        _ => false,
    }
}

pub(super) fn missing_write(m: &Material, text: &str) -> Option<String> {
    let facts = m.calculation_origins.as_ref()?;
    static WRITE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:更新|修改|设置|改写|清空|重置)\s*(?:了\s*)?",
            r"(?P<label>字段|成员|指针)?\s*",
            r"(?P<path>[a-zA-Z_][a-zA-Z_0-9]*(?:(?:->|\.)[a-zA-Z_][a-zA-Z_0-9]*)*)"
        ))
        .unwrap()
    });
    for sentence in text.split_inclusive(['。', '！', '？', '?', '；', ';', '\n']) {
        if sentence.ends_with(['？', '?']) {
            continue;
        }
        for hit in WRITE.captures_iter(sentence) {
            let span = hit.get(0)?;
            let before = sentence[..span.start()].rsplit(['，', ',']).next()?;
            if [
                "不", "未", "没有", "假设", "如果", "是否", "可能", "无法", "并非",
            ]
            .iter()
            .any(|s| before.contains(s))
            {
                continue;
            }
            let path = &hit["path"];
            let id = path.rsplit(['>', '.']).next()?;
            let after = sentence[span.end()..].trim_start();
            let label = after
                .strip_prefix(['（', '('])
                .and_then(|s| s.split_once(['）', ')']).map(|(note, _)| note));
            if path == id
                && hit.name("label").is_none()
                && !["字段", "成员", "指针"]
                    .iter()
                    .any(|s| after.starts_with(s) || label.is_some_and(|n| n.contains(s)))
            {
                continue;
            }
            if !identifier(id)
                || m.code
                    .iter()
                    .chain(
                        m.supporting_evidence
                            .iter()
                            .flat_map(|item| item.code.iter()),
                    )
                    .any(|line| crate::learn_cite::contains_word(line, id))
                || cites_identifier(facts, id)
            {
                continue;
            }
            return Some(format!(
                "固定源码片段未出现标识符 {id}，无法核对对 {path} 的写入。请只描述材料可验证的操作。"
            ));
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
    fn legacy_guards_and_typed_guards_preserve_the_same_polarity() {
        for (old, new) in [
            (
                "12 unless (value > 0)",
                json!({"line":12,"must_be_false":"(value > 0)"}),
            ),
            ("15 if (ready)", json!({"line":15,"must_be_true":"(ready)"})),
        ] {
            assert_eq!(branch(&json!(old)), branch(&new));
        }
        assert!(branch(&json!({"line":9,"for":"i < n"})).is_none());
    }

    #[test]
    fn checks_direction_and_else_polarity_and_does_not_transfer_subjects() {
        let m = fixture();
        let check = |s| guard_conflict(&m, None, s);
        assert!(check("order 每次都会加一")
            .unwrap()
            .contains("第 2 行 (active) 必须为真"));
        assert!(check("order 总是自减")
            .unwrap()
            .contains("第 2 行 (active) 必须为假"));
        assert!(
            check("根据 state->order[k] 计算结果；初始为 1，在每次回收时会被加一或减一。")
                .is_some()
        );
        assert!(guard_conflict(&m, Some("order（指数）"), "每次操作时会被加减").is_some());
        assert!(guard_conflict(&m, Some("order"), "值越大，每次补的货按 2 倍递减。").is_none());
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
    fn checks_explicit_store_names_against_source_not_metadata() {
        let m = fixture();
        for bad in [
            "另一个函数更新 cursor（方向指针等内部状态）。",
            "修改字段 cursor",
            "重置 state->cursor",
            "清空 start 指针",
        ] {
            assert!(missing_write(&m, bad).is_some(), "{bad}");
        }
        for good in [
            "未更新 cursor 指针",
            "是否更新 cursor 指针？",
            "更新缓存状态",
            "修改 state->order",
            "设置字段 size",
            "更新 cache",
        ] {
            assert!(missing_write(&m, good).is_none(), "{good}");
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
