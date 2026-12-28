// Article-local citations are derived from verified rows, never from a
// model-supplied lookup table. Ordinals exist only in the rendered edition.
use super::*;

pub(in crate::code2book) const PREFIX: &str = "【实参#";

pub(in crate::code2book) fn catalog(m: &Material) -> BTreeMap<String, usize> {
    let mut refs = BTreeMap::new();
    let Some(paths) = &m.argument_paths else {
        return refs;
    };
    for (i, (input, row, _)) in examples(paths, &m.symbol).enumerate() {
        let identity = json!([
            m.revision,
            m.source_path,
            m.symbol,
            input["position"],
            input["parameter"],
            row
        ]);
        let digest = publication::sha256(identity.to_string().as_bytes());
        let key = format!("{PREFIX}{}】", &digest[..12]);
        // Never resolve an ambiguous reference, even on duplicate input.
        refs.entry(key).and_modify(|n| *n = 0).or_insert(i + 1);
    }
    refs.retain(|_, n| *n != 0);
    refs
}

pub(in crate::code2book) fn resolve(
    m: &Material,
    text: &str,
    display: bool,
) -> Result<String, String> {
    let refs = catalog(m);
    let mut result = String::new();
    let mut rest = text;
    while let Some((before, tail)) = rest.split_once(PREFIX) {
        result.push_str(before);
        let (id, after) = tail.split_once('】').ok_or("实参引用缺少右括号")?;
        let n = refs
            .get(&format!("{PREFIX}{id}】"))
            .ok_or("实参引用不存在或已过期，请从当前 argument_refs 选择引用或移除该标记")?;
        if display {
            let _ = write!(result, "（见参数传递示例 {n}）");
        }
        rest = after;
    }
    result.push_str(rest);
    Ok(result)
}

pub(in crate::code2book) fn check<'a>(
    m: &Material,
    field: &str,
    text: &'a str,
) -> Result<std::borrow::Cow<'a, str>, String> {
    if !text.contains(PREFIX) {
        return Ok(text.into());
    }
    if !matches!(field, "example_reason" | "explanation") {
        return Err("实参引用仅用于 example_reason 和 explanation".into());
    }
    Ok(resolve(m, text, false)?.into())
}

// The same gate protects live verdicts, repair replay and progress accounting.
// Never turn an unsupported rejection into an approval.
pub(in crate::code2book) fn review_conflict(
    m: &Material,
    feedback: &str,
    targets: &[String],
) -> Option<String> {
    if targets.iter().any(|key| {
        matches!(
            key.split(['.', '[']).next(),
            Some("argument_paths" | "argument_refs")
        )
    }) {
        return Some("参数证据由固定源码生成，只能修订引用它的正文。".into());
    }
    let plain = if feedback.contains(PREFIX) {
        match resolve(m, feedback, false) {
            Ok(text) => std::borrow::Cow::Owned(text),
            Err(reason) => return Some(reason),
        }
    } else {
        std::borrow::Cow::Borrowed(feedback)
    };
    // Only check a complete assertion or an explicit replacement. A
    // reviewer can quote an incorrect sentence to explain a valid finding.
    for line in plain.lines().map(str::trim) {
        let (target, line) = article_findings::addressed(targets, line)
            .unwrap_or_else(|| (if targets.len() == 1 { &targets[0] } else { "" }, line));
        if let Some(reason) = macro_evidence::conflict(m, target, line) {
            return Some(reason);
        }
        let claim = line
            .strip_prefix("改为：")
            .or_else(|| line.strip_prefix("改为:"))
            .unwrap_or(line);
        if claim != line {
            if let Some(reason) = identifier_facts::conflict(m, claim) {
                return Some(reason);
            }
        }
        if let Some(reason) = boolean::conflict(m, claim) {
            return Some(format!("审阅意见与固定源码冲突：{reason}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Material, Draft) {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.argument_paths = Some(json!({
            "parameter":"ready", "position":1,
            "paths":[
                {"from":["large",4,1,false],"from_path":"src/a.c","via":["relay",2,"flag"],"via_path":"b.c"},
                {"from":["small",5,1,true],"from_path":"src/a.c","via":["relay",2,"flag"],"via_path":"b.c"}
            ],
            "additional_inputs":[{"parameter":"slot","position":2,"paths":[
                {"from":["large",4,2,"n"],"from_path":"src/a.c","via":["relay",2,"id"],"via_path":"b.c","parameter_position":1}
            ]}]
        }));
        (m, decode(&vars["article_draft"]).unwrap())
    }

    #[tokio::test]
    async fn review_requires_the_selected_argument_path_not_its_display_ordinal() {
        use article_repair::{Repair, ReviewBaseline};
        let root = tempfile::tempdir().unwrap();
        let (m, mut draft) = fixture();
        draft.explanation = "先检查输入。".into();
        let mut vars = article_repair::tests::fixture();
        let mut payload = json!(m);
        payload["argument_paths"] = m.argument_paths.clone().unwrap();
        payload["argument_refs"] = json!({"【实参#forged】":1});
        payload["article_contract"] =
            json!({"evidence":{"explanation":["argument_refs"],"answer":["argument_refs"]}});
        let refs = catalog(&m);
        let key = |n| refs.iter().find(|(_, i)| **i == n).unwrap().0;
        let view = article_findings::catalog::review_view(&payload, None);
        let handle = view["literal_gaps"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, kinds)| kinds["GAP_ARGUMENT"] == key(1).as_str())
            .unwrap()
            .0;
        assert!(!view.to_string().contains("forged"));
        assert!(article_findings::catalog::bind(&payload, "answer", handle).is_none());
        let review = |material: &Value| {
            article_findings::structured::decode_review(
            &json!({"summary":"核对传递路径","findings":[{"target":"explanation","kind":"GAP_ARGUMENT",
            "quote":"","evidence":handle,"impact":"缺少调用点证据","suggestion":"引用对应实参示例"}]}).to_string(), Some(material))
        };
        let receipt = review(&payload).unwrap();
        vars.insert("material".into(), payload.to_string());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let baseline = ReviewBaseline::capture(root.path(), &vars, &receipt, None)
            .await
            .unwrap();
        let repair = Repair::prepare(&vars, &receipt)
            .unwrap()
            .unwrap()
            .bind_review(Some(&baseline));
        for (marker, valid) in [
            (key(1).as_str(), true),
            (key(2).as_str(), false),
            ("参数传递示例 1", false),
        ] {
            let sentence = format!("调用点可对照{marker}。");
            let patch = json!({"base":repair.binding().base,"changes":[{"target":"explanation","value":sentence}]});
            let result = repair.apply(&patch.to_string());
            assert_eq!(result.is_ok(), valid, "{result:?}");
            draft.explanation = format!("先检查输入。{sentence}");
            vars.insert("article_draft".into(), compact(&draft).unwrap());
            let prompt = format!("{} {}", vars["material"], vars["article_draft"]);
            let pass =
                publication::bind_article_review("VERDICT: PASS", &prompt, &vars, Some(&baseline));
            assert_eq!(pass.is_ok(), valid, "{pass:?}");
        }
        let paths = payload["argument_paths"]["paths"].as_array_mut().unwrap();
        paths.reverse();
        assert_eq!(review(&payload).unwrap(), receipt);
        let row = payload["argument_paths"]["paths"][1].clone();
        payload["argument_paths"]["paths"]
            .as_array_mut()
            .unwrap()
            .push(row);
        assert!(review(&payload).is_err());
    }

    #[test]
    fn references_follow_their_rows_in_both_formats_and_receipts() {
        let (mut m, mut d) = fixture();
        let refs = catalog(&m);
        let key = |n| refs.iter().find(|(_, i)| **i == n).unwrap().0;
        d.explanation.push_str(key(1));
        d.example_reason.push_str(key(3));
        m.argument_paths.as_mut().unwrap()["paths"]
            .as_array_mut()
            .unwrap()
            .reverse();
        validate_draft(&compact(&d).unwrap(), &m).unwrap();
        let (md, html) = render_article(&m, &d);
        article_blocks::verify(&md, &m, &d).unwrap();
        let damaged = md.replace("示例 2　large", "示例 2　other");
        assert!(article_blocks::verify(&damaged, &m, &d).is_err());
        for page in [md, html] {
            assert!(!page.contains(PREFIX));
            assert!(page.contains("见参数传递示例 2"));
            assert!(page.contains("见参数传递示例 3"));
            assert!(page.contains("示例 2　large"));
        }
        let receipt = article_blocks::receipts(&json!({}), &d, &m).unwrap();
        let rendered = "根据当前分支判断是否提前返回（见参数传递示例 2）";
        assert_eq!(
            receipt["entries"]["explanation"]["content_sha256"],
            publication::sha256(rendered.as_bytes())
        );
    }

    #[test]
    fn stale_ambiguous_and_incomplete_references_do_not_authorize_prose() {
        let (mut m, mut d) = fixture();
        let refs = catalog(&m);
        let key = refs.iter().find(|(_, i)| **i == 1).unwrap().0;
        let original = d.explanation.clone();
        for bad in [
            key.clone(),
            format!("{original}{PREFIX}unknown】"),
            format!("{original}{PREFIX}"),
        ] {
            d.explanation = bad;
            assert!(
                validate_draft(&compact(&d).unwrap(), &m)
                    .unwrap_err()
                    .contains("explanation")
            );
        }
        d.explanation = format!("src/a.c:4 传入 flag=true{key}。");
        assert!(
            validate_draft(&compact(&d).unwrap(), &m)
                .unwrap_err()
                .contains("flag=false")
        );
        d.explanation = format!("{original}{key}");
        let paths = m.argument_paths.as_mut().unwrap();
        paths["paths"][1] = paths["paths"][0].clone();
        assert!(!catalog(&m).contains_key(key));
        m.argument_paths.as_mut().unwrap()["paths"]
            .as_array_mut()
            .unwrap()
            .pop();
        m.revision.push('1');
        assert!(
            validate_draft(&compact(&d).unwrap(), &m)
                .unwrap_err()
                .contains("过期")
        );
        let (md, _) = render_article(&m, &d);
        assert!(article_blocks::verify(&md, &m, &d).is_err());
    }

    #[test]
    fn conflicting_review_cannot_create_or_resume_a_repair() {
        let (m, draft) = fixture();
        let mut vars = article_repair::tests::fixture();
        let mut payload = json!(m);
        payload["argument_paths"] = m.argument_paths.clone().unwrap();
        vars.insert("material".into(), payload.to_string());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let refs = catalog(&m);
        let key = refs.iter().find(|(_, n)| **n == 1).unwrap().0;
        let review =
            |reason: &str| format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\n{reason}");
        for bad in [
            review("src/a.c:4 传入 flag=true。"),
            review(&format!("改为：src/a.c:4 传入 flag=true{key}。")),
            review("请依据【实参#missing】修改说明。"),
            "VERDICT: REJECT\nTARGETS: [\"argument_paths.paths[0]\",\"explanation\"]".into(),
        ] {
            assert!(article_repair::review_conflict(&vars, &bad).is_some());
            assert!(
                article_repair::check_rejection(&bad, &vars["material"], &vars["article_draft"])
                    .is_err()
            );
            assert!(article_repair::Repair::prepare(&vars, &bad).is_err());
            assert!(article_repair::remaining_targets(&bad, &vars).is_none());
        }
        for good in [
            review(&format!("改为：src/a.c:4 传入 flag=false{key}。")),
            review("原文“src/a.c:4 传入 flag=true”写反了。"),
            review("src/a.c:4 传入 flag=true？"),
            review("请说明为什么走这个分支。"),
        ] {
            assert!(article_repair::review_conflict(&vars, &good).is_none());
            assert_eq!(
                article_repair::check_rejection(&good, &vars["material"], &vars["article_draft"])
                    .unwrap(),
                good
            );
            assert!(
                article_repair::Repair::prepare(&vars, &good)
                    .unwrap()
                    .is_some()
            );
            assert_eq!(article_repair::remaining_targets(&good, &vars), Some(1));
        }
    }
}
