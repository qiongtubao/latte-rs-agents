//! Split only addressable findings. The workflow still binds the filtered
//! rejection against its original prompt, draft and allowed repair scope.
use super::*;
use std::collections::HashMap;

struct Finding<'a> {
    field: &'a String,
    detail: &'a str,
}

pub(super) fn addressed<'a>(fields: &[String], line: &'a str) -> Option<(&'a str, &'a str)> {
    let (key, detail) = line.split_once(['：', ':'])?;
    let key = key.trim();
    let detail = detail.trim();
    (!detail.is_empty() && fields.iter().any(|field| field == key)).then_some((key, detail))
}

pub(crate) fn filter_rejection(vars: &HashMap<String, String>, raw: &str) -> Option<String> {
    crate::workflow::parse_verdict_field(raw, "VERDICT", &["REJECT"]).ok()?;
    let fields = article_repair::targets(raw).ok()?;
    if fields.len() < 2 || raw != crate::controller::unannotated_output(raw) {
        return None;
    }
    let mut details = BTreeMap::new();
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line
            .split_once(':')
            .is_some_and(|(key, _)| matches!(key.trim(), "VERDICT" | "TARGETS"))
        {
            continue;
        }
        let (key, detail) = addressed(&fields, line)?;
        if details.insert(key, detail).is_some() {
            return None;
        }
    }
    let material: Material = decode(vars.get("material")?).ok()?;
    let mut kept = Vec::new();
    for field in &fields {
        let detail = *details.get(field.as_str())?;
        if argument_paths::references::review_conflict(
            &material,
            detail,
            std::slice::from_ref(field),
        )
        .is_none()
        {
            kept.push(Finding { field, detail });
        }
    }
    // A wholly disputed rejection still needs independent review. It can
    // never become PASS by deleting findings.
    if kept.is_empty() || kept.len() == fields.len() {
        return None;
    }
    let keys: Vec<_> = kept.iter().map(|f| f.field).collect();
    let mut result = format!("VERDICT: REJECT\nTARGETS: {}", json!(keys));
    for f in kept {
        write!(result, "\n{}：{}", f.field, f.detail).ok()?;
    }
    Some(result)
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
            format!("{WRONG}\nrecap：补充说明\nrecap：另一个问题"),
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
}
