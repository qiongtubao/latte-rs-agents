//! Link a second occurrence through an explicit impact or an independently
//! verified contradiction at the same pinned source statement.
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
    let Some((original, anchor)) = head.split_once("」「") else {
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
    if !out.iter().any(|item| item.target == "explanation") {
        out.extend(declaration_link(f, m, draft, anchor, &ids, original));
    }
    out
}

// Only a direct predicate, not a reference to an assertion or its inputs.
fn assertion_claim(text: &str) -> bool {
    let Some((_, predicate)) = text.split_once("断言") else {
        return false;
    };
    let predicate = predicate.trim_start().trim_start_matches('`');
    predicate.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        || ["该", "此", "指针", "返回值"]
            .iter()
            .any(|prefix| predicate.starts_with(prefix))
}

// A verified note and a direct line claim in the body can describe the
// same statement incorrectly. Never infer ownership from a line number
// alone. Require a single pinned declaration and two positive claims.
fn declaration_link(
    f: &Finding,
    m: &Value,
    draft: &Value,
    anchor: &str,
    ids: &str,
    quote: &str,
) -> Option<Finding> {
    let line: usize = f.target.strip_prefix("notes.")?.parse().ok()?;
    let note = article_repair::field(draft, &f.target).as_str()?;
    if line == 0
        || ids.contains(',')
        || !anchor.starts_with(&format!("{}{ids}=code:L{line} ", catalog::PREFIX))
        || !note.starts_with(quote)
        || !assertion_claim(quote)
        || !["在此断言", "此处断言", "这里断言", "断言"]
            .iter()
            .any(|prefix| quote.starts_with(prefix))
        || note.contains(['？', '?', '“', '「'])
    {
        return None;
    }
    let source = Material::deserialize(m).ok()?;
    if graph_language(&source.source_path).ok()? != "c"
        || article_contract::locations::overlaps_other_file(&source, line)
        || derived_line(&source, draft, &f.target).is_some()
    {
        return None;
    }
    let row = source.code.get(line.checked_sub(source.start_line)?)?;
    let tree = return_facts::parse_c(row)?;
    let root = tree.root_node();
    let stmt = root.named_child(0)?;
    if root.has_error()
        || root.named_child_count() != 1
        || stmt.kind() != "declaration"
        || stmt.child_by_field_name("declarator")?.kind() != "init_declarator"
        || row.to_ascii_lowercase().contains("assert")
    {
        return None;
    }
    let target = "explanation";
    let text = draft[target].as_str()?;
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[，,；;、])\s*(第\s*([0-9]+)\s*行\s*断言[^，,；;、。！？\n]+)")
            .unwrap()
    });
    let mut claims = text
        .split_inclusive(['。', '！', '？', '\n'])
        .filter(|s| !s.contains(['？', '?', '“', '”', '「', '」', '"']))
        .flat_map(|s| CLAIM.captures_iter(s))
        .filter(|c| c[2].parse::<usize>() == Ok(line));
    let claim = claims.next()?.get(1)?.as_str().trim();
    if !assertion_claim(claim)
        || claims.next().is_some()
        || normalize(claim).chars().count() < 8
        || text.matches(claim).count() != 1
    {
        return None;
    }
    let bound = catalog::bind(m, target, ids)?;
    Some(Finding {
        target: target.into(),
        reason: format!("[FACT]「{claim}」「{bound}」影响：关联问题 notes.{line}。第 {line} 行是带初始值的声明，正文将其写成了断言。建议：按该行的声明和初始化表达式修正这处说明。"),
    })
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
    matches.next().is_none().then(|| sentence_key(full))
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '`')
        .collect()
}

// Formatting around code may change without correcting a claim. A separator
// between identifier characters, however, distinguishes two tokens from one.
pub(super) fn sentence_key(text: &str) -> String {
    let mut key = String::new();
    let mut word = false;
    let mut gap = false;
    for ch in text.chars().filter(|&ch| ch != '`') {
        if ch.is_whitespace() {
            gap = true;
            continue;
        }
        let ident = ch.is_ascii_alphanumeric() || ch == '_';
        if gap && word && ident {
            key.push(' ');
        }
        key.push(ch);
        word = ident;
        gap = false;
    }
    key
}

pub(super) fn retained(text: &Value, sentence: &str) -> bool {
    text.as_str().is_some_and(|s| {
        s.split(['。', '！', '？', '\n'])
            .any(|s| sentence_key(s) == sentence)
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

    #[test]
    fn correcting_a_split_identifier_reopens_review_but_reformatting_does_not() {
        let quote = "read _bytes 这个名字";
        let finding = Finding {
            target: "introduction".into(),
            reason: format!(
                "[FACT]「{quote}」「{}id」影响：标识符拼写错误",
                catalog::PREFIX
            ),
        };
        let draft = json!({"introduction":format!("先看调用。{quote}对应读取操作。")});
        let key = sentence(&draft, &finding).unwrap();
        assert!(retained(
            &json!(" `read  \t_bytes`这个名字对应读取操作。"),
            &key
        ));
        assert!(!retained(&json!("read_bytes 这个名字对应读取操作。"), &key));
        assert_ne!(sentence_key("load data"), sentence_key("loaddata"));
        assert_eq!(
            sentence_key("读取 `data` ( n )"),
            sentence_key("读取data(n)")
        );
    }

    #[test]
    fn one_pinned_declaration_links_only_unique_direct_assertion_claims() {
        let mut vars = article_repair::tests::fixture();
        let mut m: Value = decode(&vars["material"]).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        m["code"][0] = json!("size_t bytes = capacity(index);");
        let note = "在此断言指针非空。";
        draft["notes"]["42"] = json!(note);
        let claim = "第 42 行断言该指针可用";
        draft["explanation"] = json!(format!("先选择输入，{claim}，第 43 行释放资源。"));
        let id = catalog::view(&m)
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, label)| **label == "code:L42")
            .unwrap()
            .0
            .clone();
        let raw = json!({"summary":"语句类型","findings":[{"kind":"FACT","target":"notes.42",
            "quote":note,"evidence":id,"impact":"这里是声明，非断言","suggestion":"说明如何初始化变量"}]});
        let response = structured::decode_review(&raw.to_string(), Some(&m)).unwrap();
        vars.insert("material".into(), m.to_string());
        vars.insert("article_draft".into(), draft.to_string());
        let mut gate = evidence::EvidenceReview::for_template(evidence::FORMAT, false);
        let receipt = gate.assess(&vars, &response).unwrap().unwrap();
        assert_eq!(
            article_repair::targets(&receipt).unwrap(),
            ["notes.42", "explanation"]
        );
        let repair = article_repair::Repair::prepare(&vars, &receipt)
            .unwrap()
            .unwrap();
        let patch = |body: &str| {
            json!({"base":repair.binding().base,"changes":[
                {"target":"notes.42","value":"声明 bytes 并用容量计算结果初始化。"},
                {"target":"explanation","value":body}
            ]})
            .to_string()
        };
        assert!(repair
            .apply(&patch("第 42 行定义 bytes 并计算容量。第 43 行释放资源。"))
            .is_ok());
        let stale = format!("先核对输入。{}", draft["explanation"].as_str().unwrap());
        assert!(repair.apply(&patch(&stale)).unwrap_err().contains("原句"));
        let items = parse(&response).unwrap();
        let f = &items[0];
        let mut changed = m.clone();
        changed["code"][0] = json!("size_t size = capacity(index);");
        assert!(expand(f, &changed, &draft).is_empty());
        for body in [
            format!("{claim}。{claim}。"),
            format!("{claim}吗？"),
            format!("“{claim}”是错误的。"),
            "第 42 行没有断言该指针可用。".into(),
            "第 42 行断言所需的大小由函数算出。".into(),
            "第 43 行断言该指针可用。".into(),
        ] {
            draft["explanation"] = json!(body);
            assert!(expand(f, &m, &draft).is_empty(), "{body}");
        }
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
