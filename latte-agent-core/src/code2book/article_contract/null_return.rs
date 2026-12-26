//! A caller can show how it handles NULL without showing why it was returned.
use super::guarded_returns::null_exit;
use super::*;

pub(super) fn prose_conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains("NULL") && !text.contains('空') {
        return None;
    }
    // Require an explicit callee in the same clause, never infer it from
    // the nearest mention in the paragraph or from a glossary definition.
    static NAMED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:^|[^a-zA-Z0-9_.])([a-zA-Z_][a-zA-Z0-9_]*)\s*(?:\(\))?\s*返回\s*(?:NULL|空指针|空)",
        )
        .unwrap()
    });
    text.split(['。', '；', ';']).find_map(|sentence| {
        let c = NAMED.captures(sentence)?;
        // Multiple return claims in a sentence have ambiguous ownership.
        if sentence.matches("返回").count() != 1 {
            return None;
        }
        conflict(m, &c[1], sentence)
    })
}

pub(super) fn conflict(m: &Material, term: &str, meaning: &str) -> Option<String> {
    if (!meaning.contains("NULL") && !meaning.contains('空'))
        || !identifier(term)
        || term == m.symbol
        || graph_language(&m.source_path).ok()? != "c"
        || m.supporting_evidence
            .iter()
            .any(|e| e.source.symbol == term)
        || m.local_call_context
            .iter()
            .any(|e| e["definition"]["source"]["symbol"] == term)
    {
        return None;
    }
    // Require an explicit diagnosis. A branch outcome, a possibility or
    // a question about failure is not an assertion about internal state.
    static DIAGNOSIS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"返回(?:NULL|空指针|空)(?:就|即)?(?:表示|意味着|说明|证明|是因为|代表)[^，,。；;]{0,20}(?:没有可用|无可用|已耗尽|不足|未初始化|不存在|分配失败|资源耗尽)").unwrap()
    });
    if !meaning.split(['。', '；', ';']).any(|s| {
        ![
            "可能",
            "不一定",
            "不能",
            "无法",
            "并非",
            "假设",
            "？",
            "?",
            "未必",
            "不代表",
        ]
        .iter()
        .any(|w| s.contains(w))
            && DIAGNOSIS.is_match(&s.split_whitespace().collect::<String>())
    }) {
        return None;
    }
    let line = null_exit(m, term)?;
    Some(format!("引文只显示 {term} 返回 NULL 时调用方在第 {line} 行返回 NULL，未展示被调函数内部原因。请仅说明调用方的处理。"))
}

#[cfg(test)]
mod tests {
    use super::*;
    const CLAIM: &str = "选择一个连接；返回 NULL 表示当前线程没有可用的连接。";

    fn fixture() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.supporting_evidence.push(SupportingEvidence {
            source: Source {
                path: m.source_path.clone(),
                symbol: m.symbol.clone(),
                start: 39,
                end: 41,
                definition: None,
            },
            code: vec![
                "if (cold) {".into(),
                "bool ok;".into(),
                "conn = choose(ctx, conn);".into(),
            ],
        });
        m.code = vec![
            "if (unlikely(conn == NULL)) {".into(),
            " return NULL;".into(),
            "}".into(),
            "use(conn);".into(),
            "}".into(),
        ];
        m
    }

    #[test]
    fn chinese_null_descriptions_are_bound_to_the_same_caller_guard() {
        let m = fixture();
        for word in ["空", "空指针"] {
            let claim = format!("返回{word}表示没有可用的连接。");
            assert!(conflict(&m, "choose", &claim).is_some());
            assert!(prose_error(&m, &format!("choose {claim}")).is_some());
        }
        for safe in [
            "返回空数组表示没有可用的连接。",
            "返回空指针可能表示没有可用的连接。",
            "返回空时调用方退出。",
        ] {
            assert!(conflict(&m, "choose", safe).is_none());
        }
    }

    #[test]
    fn prose_and_notes_require_an_explicit_unique_call_owner() {
        let m = fixture();
        let bad = "choose 返回 NULL 表示没有可用的连接。";
        assert!(prose_error(&m, bad).unwrap().contains("第 43 行"));
        assert!(note_error(&m, 42, bad).unwrap().contains("第 43 行"));
        for safe in [
            "choose 返回 NULL 时提前退出。",
            "choose 返回 NULL，other 返回 NULL 表示资源耗尽。",
            "other 返回 NULL 表示资源耗尽。",
            "choose 返回 NULL 可能表示资源耗尽。",
            "返回 NULL 表示没有可用的连接。",
        ] {
            assert!(prose_conflict(&m, safe).is_none(), "{safe}");
        }
    }

    #[test]
    fn caller_facts_are_rebuilt_from_pinned_rows_for_writing_review_and_repair() {
        let m = fixture();
        let mut payload = json!(m);
        payload["guarded_returns"] = json!([{"callee":"forged"}]);
        let raw = payload.to_string();
        let step = toml::from_str("id='write'\nrole='worker'\ntask='{{article_batch}}'").unwrap();
        let batch = article_batches::Batch::start(&raw, &step, None).unwrap();
        let local: Value = decode(batch.local_context().unwrap()).unwrap();
        let expected = json!([{"callee":"choose","call_line":41,"receiver":"conn",
            "guard_line":42,"operator":"==","compared_to":"NULL","return_line":43,"returns":"NULL"}]);
        assert_eq!(local["guarded_returns"], expected);
        for prompt in [
            article_repair::number_prompt_source(&raw, &raw).unwrap(),
            article_repair::local_review_source(&raw, &["terms.choose"]).unwrap(),
        ] {
            let view: Value = decode(prompt.split_once('\n').unwrap().1).unwrap();
            assert_eq!(view["guarded_returns"], expected);
            assert!(!prompt.contains("forged"));
        }
        payload["code"][0] = json!("if (other == NULL) {");
        let raw = payload.to_string();
        let prompt = article_repair::number_prompt_source(&raw, &raw).unwrap();
        assert!(!prompt.contains("guarded_returns"));
    }

    #[test]
    fn only_a_diagnosis_without_callee_evidence_reopens_the_matching_term() {
        let mut m = fixture();
        assert_eq!(null_exit(&m, "choose"), Some(43));
        let mut issues = article_repair::Failure::default();
        let text = "根据当前分支判断是否提前返回";
        let terms = BTreeMap::from([
            ("choose".to_owned(), CLAIM.to_owned()),
            ("other".to_owned(), CLAIM.to_owned()),
        ]);
        check_body_prose(&m, &terms, text, text, text, &mut issues);
        let failure = issues.finish().unwrap_err();
        assert_eq!(failure.single_field(), Some("terms.choose"));
        assert!(failure.reason().contains("第 43 行"));
        for meaning in [
            "返回 NULL 时调用方直接返回 NULL。",
            "返回 NULL 不代表连接已耗尽。",
            "返回 NULL 表示可能没有可用的连接。",
            "返回 NULL 表示没有可用的连接吗？",
        ] {
            assert!(conflict(&m, "choose", meaning).is_none());
        }
        m.local_call_context
            .push(json!({"definition":{"source":{"symbol":"choose"}}}));
        assert!(conflict(&m, "choose", CLAIM).is_none());
        m.local_call_context.clear();
        m.supporting_evidence[0].source.symbol = "choose".into();
        assert!(conflict(&m, "choose", CLAIM).is_none());
    }

    #[test]
    fn never_join_different_owners_or_infer_a_guard_across_mutation() {
        let mut m = fixture();
        m.supporting_evidence[0].source.path = "other.c".into();
        assert!(null_exit(&m, "choose").is_none());
        let mut m = fixture();
        m.supporting_evidence[0].source.end -= 1;
        assert!(null_exit(&m, "choose").is_none());
        let mut m = fixture();
        m.supporting_evidence.clear();
        m.code.insert(0, "conn = choose(ctx);".into());
        assert_eq!(null_exit(&m, "choose"), Some(44));
        for guard in [
            "if (other == NULL) {",
            "if (conn != NULL) {",
            "if (custom(conn == NULL)) {",
            "if (conn == NULL || flag) {",
        ] {
            m.code[1] = guard.into();
            assert!(null_exit(&m, "choose").is_none(), "{guard}");
        }
        m.code[1] = "if (NULL == conn) {".into();
        assert_eq!(null_exit(&m, "choose"), Some(44));
        m.code.insert(1, "conn = fallback;".into());
        assert!(null_exit(&m, "choose").is_none());
    }
}
