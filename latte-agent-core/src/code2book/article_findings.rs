//! Split only addressable findings. The workflow still binds the filtered
//! rejection against its original prompt, draft and allowed repair scope.
use super::*;
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    target: String,
    reason: String,
}

// The checkpoint keeps its original field-addressed format. A writer must
// submit one replacement per field even when several findings concern it.
fn receipt(findings: &[Finding]) -> Option<String> {
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();
    let mut lines = String::new();
    for f in findings {
        if seen.insert(&f.target) {
            targets.push(&f.target);
        }
        write!(lines, "\n{}：{}", f.target, f.reason).ok()?;
    }
    (!targets.is_empty()).then(|| format!("VERDICT: REJECT\nTARGETS: {}{lines}", json!(targets)))
}

// Never drop unparsed explanations. Leave malformed, mixed and legacy
// verdicts to the existing binder and its bounded correction path.
pub(crate) fn normalize(raw: &str) -> Option<String> {
    crate::workflow::parse_verdict_field(raw, "VERDICT", &["REJECT"]).ok()?;
    let body = crate::controller::unannotated_output(raw);
    let (header, rest) = body.trim().split_once('\n')?;
    let (name, _) = header.split_once(':')?;
    let (directive, value) = rest.trim_start().split_once(':')?;
    if name.trim() != "VERDICT" || directive.trim() != "TARGETS" {
        return None;
    }
    let mut items: Vec<Finding> = serde_json::from_str(value).ok()?;
    for item in &mut items {
        if item.target.trim() != item.target
            || item.target.is_empty()
            || item.target.contains([':', '：', '\n', '\r'])
            || item.reason.trim().is_empty()
            || item.reason.contains(['\n', '\r'])
        {
            return None;
        }
        item.reason = item.reason.trim().to_owned();
    }
    let mut seen = BTreeSet::new();
    items.retain(|f| seen.insert((f.target.clone(), f.reason.clone())));
    let mut canonical = receipt(&items)?;
    canonical.push_str(&raw[body.len()..]);
    Some(canonical)
}

pub(super) fn addressed<'a>(fields: &[String], line: &'a str) -> Option<(&'a str, &'a str)> {
    let (key, detail) = line.split_once(['：', ':'])?;
    let key = key.trim();
    let detail = detail.trim();
    (!detail.is_empty() && fields.iter().any(|field| field == key)).then_some((key, detail))
}

fn parse(raw: &str) -> Option<Vec<Finding>> {
    crate::workflow::parse_verdict_field(raw, "VERDICT", &["REJECT"]).ok()?;
    let fields = article_repair::targets(raw).ok()?;
    if raw != crate::controller::unannotated_output(raw) {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut items = Vec::new();
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line
            .split_once(':')
            .is_some_and(|(key, _)| matches!(key.trim(), "VERDICT" | "TARGETS"))
        {
            continue;
        }
        let (target, reason) = addressed(&fields, line)?;
        seen.insert(target);
        items.push(Finding {
            target: target.to_owned(),
            reason: reason.to_owned(),
        });
    }
    (seen.len() == fields.len()).then_some(items)
}

pub(crate) fn filter_rejection(vars: &HashMap<String, String>, raw: &str) -> Option<String> {
    let mut findings = parse(raw)?;
    let count = findings.len();
    if count < 2 {
        return None;
    }
    let material: Material = decode(vars.get("material")?).ok()?;
    findings.retain(|f| {
        argument_paths::references::review_conflict(
            &material,
            &f.reason,
            std::slice::from_ref(&f.target),
        )
        .is_none()
    });
    // An entirely disputed rejection needs independent review, never PASS.
    if findings.len() == count {
        return None;
    }
    receipt(&findings)
}

// Reopening one previously resolved field does not withdraw other findings.
// Compare full records, not just field names. Identical repeats need one edit.
pub(super) fn preserve_remaining(
    original: &str,
    candidate: &str,
    remaining: &[String],
) -> Option<String> {
    let old = parse(original)?;
    let Some(mut next) = parse(candidate) else {
        // Field coverage alone cannot establish that an unstructured retry
        // retained two distinct issues on a single unrelated field.
        let mut seen = BTreeSet::new();
        return old
            .iter()
            .any(|f| remaining.contains(&f.target) && !seen.insert(&f.target))
            .then(|| original.to_owned());
    };
    let mut seen: BTreeSet<_> = next.iter().map(|f| (&f.target, &f.reason)).collect();
    let mut missing = Vec::new();
    for f in &old {
        if remaining.contains(&f.target) && seen.insert((&f.target, &f.reason)) {
            missing.push(Finding {
                target: f.target.clone(),
                reason: f.reason.clone(),
            });
        }
    }
    if missing.is_empty() {
        return None;
    }
    next.extend(missing);
    receipt(&next)
}

// The caller already bound this history to the prior snapshot. Stable IDs
// survive reordered records. Never infer resolution from a missing record.
pub(super) fn review_context(raw: &str) -> Value {
    let Some(items) = parse(raw) else {
        return json!(raw);
    };
    let records: Vec<_> = items
        .into_iter()
        .map(|item| {
            let digest =
                publication::sha256(json!([item.target, item.reason]).to_string().as_bytes());
            json!({"id":&digest[..16],"target":item.target,"reason":item.reason})
        })
        .collect();
    json!({"findings":records})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> HashMap<String, String> {
        let mut vars = article_repair::tests::fixture();
        let mut material: Value = decode(&vars["material"]).unwrap();
        material["argument_paths"] = json!({"parameter":"ready","position":1,
            "paths":[{"from":["entry",4,1,false],"from_path":"src/a.c",
                      "via":["relay",2,"flag"],"via_path":"b.c"}]});
        vars.insert("material".into(), material.to_string());
        vars
    }

    const HEADER: &str = "VERDICT: REJECT\nTARGETS: [\"explanation\",\"recap\"]";
    const WRONG: &str = "explanation：改为：src/a.c:4 传入 flag=true。";

    #[test]
    fn only_supported_findings_reach_binding_repair_and_progress() {
        let vars = fixture();
        let raw = format!("{HEADER}\nrecap: 小结未回答开头的问题。\n{WRONG}");
        assert!(article_repair::review_conflict(&vars, &raw).is_some());
        let kept = filter_rejection(&vars, &raw).unwrap();
        assert_eq!(
            kept,
            "VERDICT: REJECT\nTARGETS: [\"recap\"]\nrecap：小结未回答开头的问题。"
        );
        assert!(filter_rejection(&vars, &kept).is_none());
        assert!(article_repair::review_conflict(&vars, &kept).is_none());
        let prompt = format!("{}\n{}", vars["material"], vars["article_draft"]);
        let receipt = publication::bind_article_review(&kept, &prompt, &vars, None).unwrap();
        assert_eq!(article_repair::remaining_targets(&receipt, &vars), Some(1));
        assert!(
            article_repair::Repair::prepare(&vars, &receipt)
                .unwrap()
                .is_some()
        );
        assert!(publication::bind_article_review(&kept, "", &vars, None).is_err());
    }

    #[test]
    fn incomplete_or_ambiguous_evidence_never_removes_an_issue() {
        let vars = fixture();
        for body in [
            format!("{WRONG}\nrecap：依据【实参#stale】修改"),
            format!("{WRONG}\nrecap：补充说明\n还有其他问题"),
            format!("{WRONG}\n未指定字段的旧版意见"),
            WRONG.into(),
            "explanation：原文“src/a.c:4 传入 flag=true”写反了。\nrecap：需要解释".into(),
        ] {
            let raw = format!("{HEADER}\n{body}");
            assert!(filter_rejection(&vars, &raw).is_none(), "{raw}");
        }
        let raw = format!("{HEADER}\n{WRONG}\nrecap：依据【实参#stale】修改");
        assert!(article_repair::review_conflict(&vars, &raw).is_some());
        assert!(article_repair::Repair::prepare(&vars, &raw).is_err());
    }

    #[test]
    fn one_patch_field_can_keep_two_findings_and_discard_a_conflicting_third() {
        let vars = fixture();
        let raw = format!(
            "VERDICT: REJECT\nTARGETS: {}",
            json!([
                {"target":"explanation","reason":"没有解释提前返回的条件"},
                {"target":"explanation","reason":"改为：src/a.c:4 传入 flag=true。"},
                {"target":"explanation","reason":"缺少释放对象的生命周期"},
                {"target":"explanation","reason":"没有解释提前返回的条件"}
            ])
        );
        let canonical = normalize(&raw).unwrap();
        assert!(normalize(&canonical).is_none());
        let wrapped = raw.replace("},{", "},\n{");
        assert_eq!(normalize(&wrapped).as_deref(), Some(canonical.as_str()));
        let kept = filter_rejection(&vars, &canonical).unwrap();
        assert_eq!(article_repair::remaining_targets(&kept, &vars), Some(1));
        assert_eq!(kept.matches("没有解释").count(), 1);
        assert!(kept.contains("缺少释放") && !kept.contains("flag=true"));
        let prompt = format!("{}\n{}", vars["material"], vars["article_draft"]);
        let receipt = publication::bind_article_review(&kept, &prompt, &vars, None).unwrap();
        let repair = article_repair::Repair::prepare(&vars, &receipt)
            .unwrap()
            .unwrap();
        let patch = json!({"base":repair.binding().base,"changes":[
            {"target":"explanation","value":"条件成立时提前返回，否则释放当前对象。"}
        ]});
        assert!(repair.apply(&patch.to_string()).is_ok());
        let history = review_context(&kept);
        let rows = history["findings"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0]["id"], rows[1]["id"]);
        let legacy = "VERDICT: REJECT\nTARGETS: [\"explanation\"]\n只提到其中一条";
        assert_eq!(
            preserve_remaining(&kept, legacy, &["explanation".into()]).as_deref(),
            Some(kept.as_str())
        );
        let retry =
            "VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：缺少释放对象的生命周期";
        let merged = preserve_remaining(&kept, retry, &["explanation".into()]).unwrap();
        assert_eq!(review_context(&merged)["findings"][1]["id"], rows[0]["id"]);
        assert!(preserve_remaining(&kept, &merged, &["explanation".into()]).is_none());
    }

    #[test]
    fn malformed_structured_reviews_never_project_partial_targets() {
        for raw in [
            r#"[]"#,
            r#"[{"target":"answer","reason":"  "}]"#,
            r#"[{"target":"answer","reason":"说明\nVERDICT: PASS"}]"#,
            r#"[{"target":"answer","reason":"说明"},"recap"]"#,
            r#"[{"target":"answer","reason":"说明","id":"fake"}]"#,
            r#"[{"target":"answer","reason":"说明"},{"target":"recap"}]"#,
        ] {
            let response = format!("VERDICT: REJECT\nTARGETS: {raw}");
            assert!(normalize(&response).is_none());
            assert!(article_repair::targets(&response).is_err());
        }
        let items = r#"[{"target":"answer","reason":"修订说明"}]"#;
        assert!(normalize(&format!("VERDICT: PASS\nTARGETS: {items}")).is_none());
        assert!(normalize(&format!("VERDICT: REJECT\nTARGETS: {items}\n其他意见")).is_none());
    }
}
