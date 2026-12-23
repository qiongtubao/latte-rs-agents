//! An objection is not evidence that the quoted text is still present.
//! Restrict this check to a verified patch chain on the same material.
use super::*;

pub(super) fn quotes(reason: &str) -> impl Iterator<Item = &str> {
    static QUOTES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"「([^」]+)」|“([^”]+)”|"([^"]+)"|`([^`]+)`"#).unwrap()
    });
    QUOTES.captures_iter(reason).filter_map(|c| {
        (1..=4)
            .find_map(|i| c.get(i))
            .map(|m| m.as_str().trim())
            .filter(|s| !s.is_empty())
    })
}

fn matches_text(text: &str, quote: &str) -> bool {
    text.trim() == quote || (quote.chars().count() >= 8 && text.contains(quote))
}

// A comparison of old and new prose can legitimately quote both. Only
// flag a quotation that disappeared without any current-field anchor.
pub(in crate::code2book) fn stale_targets(
    before: &Value,
    current: &Value,
    receipt: &str,
) -> BTreeSet<String> {
    parse(receipt)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let old = article_repair::field(before, &item.target).as_str()?;
            let now = article_repair::field(current, &item.target).as_str()?;
            (old != now
                && quotes(&item.reason).any(|s| matches_text(old, s) && !now.contains(s))
                && !quotes(&item.reason).any(|s| matches_text(now, s)))
            .then_some(item.target)
        })
        .collect()
}

pub(in crate::code2book) fn unsupported_reopens(
    ledger: &ledger::Ledger,
    m: &Material,
    current: &Value,
    receipt: &str,
    disputed: &BTreeMap<String, usize>,
) -> BTreeSet<String> {
    let Some(items) = parse(receipt) else {
        return disputed.keys().cloned().collect();
    };
    let mut missing = BTreeSet::new();
    for item in items {
        if !disputed.contains_key(&item.target) {
            continue;
        }
        let value = article_repair::field(current, &item.target);
        let supported = quotes(&item.reason).any(|s| {
            if ledger.cited(&item.target, s) {
                return false;
            }
            value.as_str().is_some_and(|text| matches_text(text, s))
                || value.as_object().is_some_and(|rows| {
                    rows.values()
                        .filter_map(Value::as_str)
                        .any(|v| matches_text(v, s))
                })
                || (s.chars().count() >= 8
                    && m.code
                        .iter()
                        .chain(m.supporting_evidence.iter().flat_map(|e| &e.code))
                        .any(|line| line.contains(s)))
        });
        if !supported {
            missing.insert(item.target);
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use article_repair::ReviewBaseline;

    fn reject(field: &str, reason: &str) -> String {
        normalize(&format!("VERDICT: REJECT\nFIX: {field} | {reason}")).unwrap()
    }

    #[tokio::test]
    async fn stale_quote_cannot_be_replayed_or_removed_to_unlock_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let first = reject(
            "answer",
            "原文「根据当前分支判断是否提前返回」没有说明判定条件",
        );
        let baseline = ReviewBaseline::capture(dir.path(), &vars, &first, None)
            .await
            .unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["answer"] = json!("输入非空时直接返回，否则继续处理。");
        vars.insert("article_draft".into(), draft.to_string());
        let stale = baseline.reopened(&vars, &first).unwrap();
        assert!(stale.unsupported.contains("answer"));
        let missing = reject("answer", "仍然缺少条件");
        let retry = baseline
            .reopened_after(&vars, &missing, &stale.disputed)
            .unwrap();
        assert!(retry.unsupported.contains("answer"));
        let current = reject("answer", "「输入非空时直接返回」需要说明输入的类型");
        assert!(baseline
            .reopened_after(&vars, &current, &stale.disputed)
            .unwrap()
            .unsupported
            .is_empty());
        assert!(baseline.reopened(&vars, &current).is_none());
        let comparison = reject(
            "answer",
            "把「根据当前分支判断是否提前返回」改为「输入非空时直接返回」仍不完整",
        );
        assert!(baseline.reopened(&vars, &comparison).is_none());
        let mut tampered = vars.clone();
        tampered.get_mut("material").unwrap().push(' ');
        assert!(baseline.reopened(&tampered, &first).is_none());
    }

    #[tokio::test]
    async fn inactive_fields_need_new_evidence_and_unrelated_findings_survive() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let first = reject("answer", "源码「if (x) return;」应说明条件");
        let a = ReviewBaseline::capture(dir.path(), &vars, &first, None)
            .await
            .unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["answer"] = json!("输入非空时直接返回，否则继续处理。");
        vars.insert("article_draft".into(), draft.to_string());
        let recap = reject("recap", "说明释放顺序");
        let b = ReviewBaseline::capture(dir.path(), &vars, &recap, Some(&a))
            .await
            .unwrap();
        draft["recap"] = json!("先根据输入判断是否直接返回。");
        vars.insert("article_draft".into(), draft.to_string());
        for reason in [
            "再次检查条件",
            "原文「从未出现过的错误引文」",
            "旧证据 “if (x) return;”",
        ] {
            let raw = reject("answer", reason);
            assert!(b
                .reopened(&vars, &raw)
                .unwrap()
                .unsupported
                .contains("answer"));
        }
        for reason in [
            "原文「输入非空时直接返回」未标出类型",
            "核查源码 `free(x);` 的后续行为",
        ] {
            let raw = reject("answer", reason);
            assert!(b.reopened(&vars, &raw).unwrap().unsupported.is_empty());
        }
        let mixed = normalize(
            "VERDICT: REJECT\nFIX: answer | 旧证据「if (x) return;」\nFIX: recap | 说明释放顺序",
        )
        .unwrap();
        let check = b.reopened(&vars, &mixed).unwrap();
        assert!(check.unsupported.contains("answer"));
        assert_eq!(check.reconcile("VERDICT: PASS".into()), recap);
    }
}
