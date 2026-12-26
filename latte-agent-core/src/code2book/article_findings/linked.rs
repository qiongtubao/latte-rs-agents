//! An impact can explicitly cite a second occurrence of the same error.
//! Field names alone, suggestions and fuzzy matches never grant edit scope.
use super::*;

pub(super) fn expand(f: &Finding, m: &Value, draft: &Value) -> Vec<Finding> {
    let Some((head, tail)) = f
        .reason
        .strip_prefix("[FACT]「")
        .and_then(|s| s.split_once("」影响："))
    else {
        return vec![];
    };
    let Some((_, anchor)) = head.split_once("」「") else {
        return vec![];
    };
    let Some((impact, _)) = tail.split_once("。建议：") else {
        return vec![];
    };
    if impact.contains(['?', '？']) || impact.starts_with("关联问题 ") {
        return vec![];
    }
    let Some(ids) = catalog::verified_ids(m, &f.target, anchor) else {
        return vec![];
    };
    // Require a direct negative assertion about a quoted field. A correct
    // comparison or a quotation in the suggested replacement is not a defect.
    static ALSO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，。；、\s和与及])`?(explanation|introduction|recap|example_reason)`?",
            r"\s*(?:第\s*[0-9]+\s*[步句段])?\s*(?:中的?|里(?:的)?|的)?\s*",
            r"(?:“([^“”「」\n]{8,180})”|「([^“”「」\n]{8,180})」)",
            r"\s*(?:一样|也|同样|均|都)(?:存在同一问题|错误|有误|不成立|没有依据|缺乏|缺少|不符合|未经证实)"
        )).unwrap()
    });
    let mut out = vec![];
    for cap in ALSO.captures_iter(impact).take(4) {
        let target = &cap[1];
        if target == f.target {
            continue;
        }
        let quote = cap.get(2).or_else(|| cap.get(3)).unwrap().as_str().trim();
        if quote.chars().count() < 8
            || !draft[target]
                .as_str()
                .is_some_and(|s| s.matches(quote).count() == 1)
        {
            continue;
        }
        let Some(bound) = catalog::bind(m, target, &ids) else {
            continue;
        };
        out.push(Finding {
            target: target.into(),
            reason: format!(
                "[FACT]「{quote}」「{bound}」影响：关联问题 {}。{impact}。建议：按同一证据修正本段被指出的表述。",
                f.id()
            ),
        });
    }
    out
}

// Compare the full sentence around a unique citation. A valid correction
// can retain a quoted phrase (e.g. by explaining why it does not hold).
pub(super) fn sentence(draft: &Value, f: &Finding) -> Option<String> {
    let (quote, rest) = f.reason.strip_prefix("[FACT]「")?.split_once("」「")?;
    if !rest.starts_with(catalog::PREFIX) || quote.chars().count() < 8 {
        return None;
    }
    let text = article_repair::field(draft, &f.target).as_str()?;
    if text.matches(quote).count() != 1 {
        return None;
    }
    let quote = quote.trim_end_matches(['。', '！', '？']);
    if normalize(quote).chars().count() < 8 {
        return None;
    }
    let mut matches = text
        .split(['。', '！', '？', '\n'])
        .filter(|s| s.contains(quote));
    let full = matches.next()?;
    matches.next().is_none().then(|| normalize(full))
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '`')
        .collect()
}

pub(super) fn retained(text: &Value, sentence: &str) -> bool {
    text.as_str().is_some_and(|s| {
        s.split(['。', '！', '？', '\n'])
            .any(|s| normalize(s) == sentence)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const WRONG: &str = "清空缓存能保证所有读取成功";
    fn setup() -> (HashMap<String, String>, Value, String) {
        let mut vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["terms"]["指针"] = json!("指针地址永远不会失效。");
        draft["explanation"] = json!(format!("先检查调用的前置条件。{WRONG}。"));
        vars.insert("article_draft".into(), draft.to_string());
        let id = catalog::view(&m)
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        let review = json!({"summary":"生命周期","findings":[{"kind":"FACT","target":"terms.指针",
        "quote":"指针地址永远不会失效","evidence":id,
        "impact":format!("和 explanation 第 2 步“{WRONG}”一样缺乏依据"),
        "suggestion":"核对释放条件"}]});
        let response = structured::decode_review(&review.to_string(), Some(&m)).unwrap();
        (vars, m, response)
    }

    #[tokio::test]
    async fn linked_claims_need_both_edits_even_after_an_empty_review() {
        let (mut vars, _, response) = setup();
        let mut gate = evidence::EvidenceReview::for_template(evidence::FORMAT, false);
        let receipt = gate.assess(&vars, &response).unwrap().unwrap();
        assert_eq!(
            article_repair::targets(&receipt).unwrap(),
            ["terms.指针", "explanation"]
        );
        let repair = article_repair::Repair::prepare(&vars, &receipt)
            .unwrap()
            .unwrap();
        let changes = |text: &str| {
            json!({"base":repair.binding().base,"changes":[
                {"target":"terms.指针","value":"指针保存对象的地址，释放后不可继续使用。"},
                {"target":"explanation","value":text}
            ]})
            .to_string()
        };
        let stale = format!("先检查参数是否为空。{WRONG}。");
        assert!(repair.apply(&changes(&stale)).unwrap_err().contains("原句"));
        let corrected = repair
            .apply(&changes("先检查调用的前置条件。清空缓存不能保证读取成功。"))
            .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let baseline = article_repair::ReviewBaseline::capture(cwd.path(), &vars, &receipt, None)
            .await
            .unwrap();
        let mut partial: Value = decode(&corrected).unwrap();
        partial["explanation"] = json!(stale);
        for (draft, ok) in [(partial.to_string(), false), (corrected, true)] {
            vars.insert("article_draft".into(), draft);
            let prompt = format!("{} {}", vars["material"], vars["article_draft"]);
            let result =
                publication::bind_article_review("VERDICT: PASS", &prompt, &vars, Some(&baseline));
            assert_eq!(result.is_ok(), ok, "{result:?}");
        }
    }

    #[tokio::test]
    async fn later_patch_cannot_restore_an_earlier_rejected_sentence() {
        use article_repair::{Repair, ReviewBaseline};
        let (mut vars, _, first) = setup();
        let cwd = tempfile::tempdir().unwrap();
        let baseline = ReviewBaseline::capture(cwd.path(), &vars, &first, None)
            .await
            .unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["terms"]["指针"] = json!("释放后不能再访问原对象。");
        vars.insert("article_draft".into(), draft.to_string());
        assert!(baseline.focus(&vars, "").is_some());
        let next = "VERDICT: REJECT\nTARGETS: [\"terms.指针\",\"recap\"]\nterms.指针：补充指针定义\nrecap：说明释放条件";
        let review = ReviewBaseline::capture(cwd.path(), &vars, next, Some(&baseline))
            .await
            .unwrap();
        let prepare = || Repair::prepare(&vars, next).unwrap().unwrap();
        let repair = prepare().bind_review(Some(&review));
        let patch = |value: Value| {
            json!({"base":repair.binding().base,"changes":[
                {"target":"recap","value":"先判断输入是否为空，再决定是否释放。"},
                {"target":"terms.指针","value":value}
            ]})
            .to_string()
        };
        let reverted = patch(json!("指针保存对象地址。指针地址永远不会失效。"));
        assert!(prepare().apply(&reverted).is_ok());
        let failure = repair.apply_checked(&reverted).unwrap_err();
        assert_eq!(failure.issues.len(), 1);
        assert_eq!(failure.issues[0].path, "/changes/1/value");
        assert_eq!(failure.issues[0].code, "unresolved_finding");
        let renamed = patch(json!({"name":"对象指针","meaning":"指针地址永远不会失效。"}));
        assert!(repair.apply(&renamed).unwrap_err().contains("原句"));
        let whole = "VERDICT: REJECT\nTARGETS: [\"terms\"]";
        let whole_review = ReviewBaseline::capture(cwd.path(), &vars, whole, Some(&baseline))
            .await
            .unwrap();
        let dictionary = Repair::prepare(&vars, whole)
            .unwrap()
            .unwrap()
            .bind_review(Some(&whole_review));
        let edit = json!({"base":dictionary.binding().base,"changes":[
            {"target":"terms","value":{"指针":"指针地址永远不会失效。"}}
        ]});
        let err = dictionary.apply_checked(&edit.to_string()).unwrap_err();
        assert_eq!(err.issues[0].path, "/changes/0/value/指针");
        assert!(prepare()
            .bind_review(Some(&whole_review))
            .apply(&reverted)
            .is_ok());
        let fixed = repair
            .apply(&patch(json!("指针保存对象地址，释放后不可访问原对象。")))
            .unwrap();
        vars.insert("article_draft".into(), fixed);
        assert!(review.focus(&vars, "").is_some());
    }

    #[test]
    fn ambiguous_references_and_suggestions_never_grant_a_second_edit() {
        let (vars, m, raw) = setup();
        let draft: Value = decode(&vars["article_draft"]).unwrap();
        for other in [
            raw.replace("一样缺乏依据", "一样缺乏依据吗？"),
            raw.replace("一样缺乏依据", "是正确的"),
            raw.replace("explanation", "notes.42"),
            raw.replace("一样缺乏依据", "一样没有错误"),
            raw.replace(WRONG, "未提供的段落引用原文"),
            raw.replace("影响：", "影响：不正确。建议："),
        ] {
            assert!(
                expand(&parse(&other).unwrap()[0], &m, &draft).is_empty(),
                "{other}"
            );
        }
        let mut duplicate = draft.clone();
        duplicate["explanation"] = json!(format!("{WRONG}。{WRONG}。"));
        assert!(expand(&parse(&raw).unwrap()[0], &m, &duplicate).is_empty());
    }
}
