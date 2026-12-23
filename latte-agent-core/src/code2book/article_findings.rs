//! Split only addressable findings. The workflow still binds the filtered
//! rejection against its original prompt, draft and allowed repair scope.
use super::*;
pub(crate) mod ledger;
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

// Existing installations may still use the shipped JSON template. Upgrade
// only its literal instruction before interpolation, never user material.
pub(crate) const LEGACY_FORMAT: &str = r#"拒绝时另起一行给出 TARGETS: [{"target":"notes.519","reason":"原文、证据、影响和建议"}] 这样的单行 JSON 数组，每个问题一项，同一字段可有多项，"#;
pub(crate) const LINE_FORMAT: &str = "拒绝时每个问题单独一行，格式为 FIX: 字段名 | 原文、证据、影响和建议。同一字段可有多行，";

fn fix_value(line: &str) -> Option<&str> {
    let (key, value) = line.trim().split_once([':', '：'])?;
    (key.trim() == "FIX").then_some(value.trim())
}

pub(super) fn has_fixes(raw: &str) -> bool {
    crate::controller::unannotated_output(raw).lines().any(|line| fix_value(line).is_some())
}

fn findings(rest: &str) -> Option<Vec<Finding>> {
    if has_fixes(rest) {
        // Every nonempty line must be accounted for. The prose after the
        // first separator is opaque, including quotes, pipes and braces.
        return rest.lines().map(str::trim).filter(|s| !s.is_empty()).map(|line| {
            let (field, reason) = fix_value(line)?.split_once(['|', '｜'])?;
            Some(Finding {
                target: field.trim().to_owned(),
                reason: reason.to_owned(),
            })
        }).collect();
    }
    let (directive, value) = rest.trim_start().split_once(':')?;
    if directive.trim() != "TARGETS" {
        return None;
    }
    // Preserve legacy structured responses with at most one encoding layer.
    serde_json::from_str::<Vec<Finding>>(value).ok().or_else(|| {
        serde_json::from_str::<Vec<String>>(value)
            .ok()?
            .iter()
            .map(|s| serde_json::from_str::<Finding>(s).ok())
            .collect()
    })
}

pub(crate) fn normalize(raw: &str) -> Option<String> {
    crate::workflow::parse_verdict_field(raw, "VERDICT", &["REJECT"]).ok()?;
    let body = crate::controller::unannotated_output(raw);
    let (header, rest) = body.trim().split_once('\n')?;
    if header.split_once(':')?.0.trim() != "VERDICT" {
        return None;
    }
    let mut items = findings(rest)?;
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

pub(super) fn explanation_reason(raw: &str) -> Option<String> {
    let mut findings = parse(raw)?.into_iter().filter(|f| f.target == "explanation");
    let reason = findings.next()?.reason;
    findings.next().is_none().then_some(reason)
}

// Rebuild ownership from the pinned syntax and exact draft, never from a
// reviewer-supplied path. A stale or handwritten annotation remains editable.
fn derived_line(material: &Material, draft: &Value, target: &str) -> Option<usize> {
    let key = target
        .strip_prefix("notes.")
        .or_else(|| target.strip_prefix("read_only_source_notes."))?;
    let line = key.parse::<usize>().ok()?;
    if key != line.to_string() || !draft["notes"][key].is_string() {
        return None;
    }
    let note = article_batches::derived_note(material, line)?;
    (draft["notes"][key] == note).then_some(line)
}

// Old checkpoints can say TARGETS: ["explanation"] while the actual
// finding still addresses notes.N. Never give the writer that impossible edit.
pub(super) fn derived_dispute(
    material: &Material,
    draft: &Value,
    fields: &[String],
    response: &str,
) -> Option<String> {
    let labels = response.lines().filter_map(|line| {
        let (key, reason) = line.split_once(['：', ':'])?;
        (!reason.trim().is_empty()).then_some(key.trim())
    });
    let line = fields
        .iter()
        .map(String::as_str)
        .chain(labels)
        .find_map(|key| derived_line(material, draft, key))?;
    Some(format!(
        "{} 第 {line} 行与固定源码重新生成的只读讲解一致，写作者不能修改该行。可编辑内容有误时应定位到实际出错字段。",
        material.source_path
    ))
}

// Some reviewers cite the source line even when quoting a defect in the
// article. Only an exact, unambiguous draft quotation can change ownership.
// Search every field (including frozen ones) before testing editability.
fn quoted_owner(material: &Material, draft: &Value, reason: &str) -> Option<String> {
    let mut owners = BTreeSet::new();
    let mut quote = None;
    for (i, ch) in reason.char_indices() {
        match (quote, ch) {
            (None, '“' | '「' | '"') => {
                let end = match ch {
                    '“' => '”',
                    '「' => '」',
                    _ => '"',
                };
                quote = Some((i + ch.len_utf8(), end));
            }
            (Some((start, end)), c) if c == end => {
                quote = None;
                let fragment = reason[start..i].trim();
                if fragment.chars().count() < 8 {
                    continue;
                }
                for (field, value) in draft.as_object()? {
                    if value.as_str().is_some_and(|s| s.contains(fragment)) {
                        owners.insert(field.clone());
                    } else if let Some(rows) = value.as_object() {
                        for (key, text) in rows {
                            if text.as_str().is_some_and(|s| s.contains(fragment)) {
                                owners.insert(format!("{field}.{key}"));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if owners.len() != 1 || quote.is_some() {
        return None;
    }
    let owner = owners.pop_first()?;
    if owner.starts_with("notes.")
        || (material.experiment.is_some()
            && matches!(owner.as_str(), "example_input" | "example_result"))
    {
        return None;
    }
    Some(owner)
}

// A broken second REJECT must not erase the first review's independently
// addressable findings. Never synthesize approval, merge partial wire data,
// or bypass the caller's normal scope, evidence and snapshot checks.
pub(crate) fn recover_rejection(
    vars: &HashMap<String, String>,
    original: &str,
    retry: &str,
) -> Option<String> {
    crate::workflow::parse_verdict_field(retry, "VERDICT", &["REJECT"]).ok()?;
    if article_repair::targets(retry).is_ok() {
        return None;
    }
    let kept = filter_after_recheck(vars, original, true)?;
    article_repair::review_conflict(vars, &kept).is_none().then_some(kept)
}

pub(crate) fn filter_rejection(vars: &HashMap<String, String>, raw: &str) -> Option<String> {
    filter_after_recheck(vars, raw, false)
}

// After a dispute or format retry, a fixed line must not prevent
// separately addressed writer defects from being repaired. Never turn a
// dispute into PASS or guess an editable owner. The assembled draft still
// has to pass the next review.
pub(crate) fn filter_after_recheck(
    vars: &HashMap<String, String>,
    raw: &str,
    rechecked: bool,
) -> Option<String> {
    let mut findings = parse(raw)?;
    let count = findings.len();
    let material: Material = decode(vars.get("material")?).ok()?;
    let draft = vars
        .get("article_draft")
        .and_then(|raw| decode::<Value>(raw).ok());
    let mut moved = false;
    if let Some(draft) = draft.as_ref() {
        for f in &mut findings {
            if derived_line(&material, draft, &f.target).is_some() {
                if let Some(owner) = quoted_owner(&material, draft, &f.reason) {
                    f.target = owner;
                    moved = true;
                } else if !rechecked {
                    return None;
                }
            }
        }
    }
    findings.retain(|f| {
        if rechecked && draft.as_ref().is_some_and(|d| derived_line(&material, d, &f.target).is_some()) {
            return false;
        }
        argument_paths::references::review_conflict(
            &material,
            &f.reason,
            std::slice::from_ref(&f.target),
        )
        .is_none()
    });
    // An entirely disputed rejection needs independent review, never PASS.
    if !moved && findings.len() == count {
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

impl Finding {
    fn id(&self) -> String {
        publication::sha256(json!([self.target, self.reason]).to_string().as_bytes())[..16].to_owned()
    }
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
        let review_context = |raw: &str| {
            let mut state = ledger::Ledger::default();
            state.reject(&json!({}), raw);
            state.context(&json!({}), raw)
        };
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
    fn one_extra_encoding_layer_preserves_every_finding_or_rejects_the_batch() {
        let first = json!({"target":"notes.237","reason":"解释右移的前提"});
        let second = json!({"target":"terms.右移","reason":"提前透露答案"});
        let review = |items: Value| normalize(&format!("VERDICT: REJECT\n\nTARGETS: {items}"));
        let canonical = review(json!([first, second])).unwrap();
        assert_eq!(
            review(json!([first.to_string(), second.to_string()])).unwrap(),
            canonical
        );
        assert!(review(json!([first.to_string(), "answer"])).is_none());
        assert!(review(json!([first, second.to_string()])).is_none());
        assert!(review(json!([serde_json::to_string(&second.to_string()).unwrap()])).is_none());
    }

    #[test]
    fn line_findings_round_trip_without_json_escaping() {
        let vars = fixture();
        let raw = r#"VERDICT: REJECT
FIX: explanation | 原文写 "flag"、a | b 和 {"x": 1，未解释条件。
FIX：explanation ｜ 应说明释放顺序。
FIX: recap | 边界不明。
FIX: recap | 边界不明。"#;
        let canonical = normalize(raw).unwrap();
        assert_eq!(article_repair::targets(&canonical).unwrap(), ["explanation", "recap"]);
        let items = parse(&canonical).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].reason, raw.lines().nth(1).unwrap().split_once(" | ").unwrap().1);
        let prompt = format!("{}\n{}", vars["material"], vars["article_draft"]);
        let bound = publication::bind_article_review(&canonical, &prompt, &vars, None).unwrap();
        assert!(article_repair::Repair::prepare(&vars, &bound).unwrap().is_some());
        assert!(include_str!("../../../config/workflows/code2book_write_article.toml").contains(LINE_FORMAT));
    }

    #[test]
    fn incomplete_lines_and_mixed_verdicts_never_bind() {
        let vars = fixture();
        let prompt = format!("{}\n{}", vars["material"], vars["article_draft"]);
        for suffix in ["FIX: recap | ", "漏掉字段", "FIX: | 缺字段", "TARGETS: [\"recap\"]", "VERDICT: PASS"] {
            let raw = format!("VERDICT: REJECT\nFIX: recap | 有问题\n{suffix}");
            assert!(normalize(&raw).is_none(), "{raw}");
            assert!(publication::bind_article_review(&raw, &prompt, &vars, None).is_err());
        }
        let pass = "VERDICT: PASS\nFIX: recap | 有问题";
        assert!(publication::bind_article_review(pass, &prompt, &vars, None).is_err());
        let unknown = normalize("VERDICT: REJECT\nFIX: missing | 无此字段").unwrap();
        assert!(publication::bind_article_review(&unknown, &prompt, &vars, None).is_err());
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
