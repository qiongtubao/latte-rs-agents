//! Transport only. The workflow still owns evidence checks, repair scope,
//! approval hashes and publication. Neither tool nor text can supply a seal.
use super::*;
pub(crate) mod scope;

pub(super) const SCOPE_DISPUTE: &str = "findings.scope";

pub(crate) const GUIDE: &str = "通过 structured_output 提交审阅结果。若没有该通道，返回同结构的 JSON 对象。summary 写可独立回答的问题。advisories 每项给出 target、原文唯一片段 quote、证据编号数组 evidence_ids 和 suggestion。纯文字润色可用空数组，事实建议须引用对应编号。findings 只列阻断发布的事实冲突或必要信息缺失。两者没有内容时各填空数组。findings 每项给出 target、kind、quote、evidence、impact、suggestion。FACT 的 quote 逐字摘自目标字段，缺失项的 quote 为空。需要引用源码或实参路径时，可选 review_evidence_ids.literal_gaps 中列出的类型和对应的完整编号组合。evidence 优先从 review_evidence_ids 选择 1 至 6 个对应的 @编号，用英文逗号分隔。没有适用编号时逐字摘录一段材料。";

pub(crate) fn template(step: &crate::workflow::WorkflowStepDef, workflow: &str) -> Option<String> {
    if workflow != ARTICLE_WORKFLOW
        || step.output_key.as_deref() != Some("article_review")
        || step.output_contract.schema.is_some()
        || step.max_tool_calls != Some(0)
    {
        return None;
    }
    let task = step.task_text();
    let normalized = task
        .replace(LEGACY_FORMAT, evidence::FORMAT)
        .replace(LINE_FORMAT, evidence::FORMAT);
    let instruction = format!(
        "输出唯一一行 VERDICT: PASS 或 VERDICT: REJECT。{}",
        evidence::FORMAT
    );
    normalized
        .contains(&instruction)
        .then(|| normalized.replacen(&instruction, GUIDE, 1))
}

pub(crate) fn parameters() -> Value {
    let kinds = ["FACT","GAP"].into_iter().chain(literal::KINDS).collect::<Vec<_>>();
    json!({
        "type":"object","additionalProperties":false,
        "required":["summary","findings","advisories"],
        "properties":{
            "summary":{"type":"string","description":"读者能独立回答的问题，不包含裁决或修改意见"},
            "advisories":{"type":"array","items":{
                "type":"object","additionalProperties":false,
                "required":["target","quote","evidence_ids","suggestion"],
                "properties":{
                    "target":{"type":"string","description":"一个可编辑字段名"},
                    "quote":{"type":"string","description":"该字段内唯一的原文片段，至少四个字，限一句内"},
                    "evidence_ids":{"type":"array","items":{"type":"string"},"description":"相关 review_evidence_ids 的 @编号，纯文字润色可为空"},
                    "suggestion":{"type":"string"}
                }
            }},
            "findings":{"type":"array","description":"仅阻断发布的事实冲突与必要信息缺失","items":{
                "type":"object","additionalProperties":false,
                "required":["target","kind","quote","evidence","impact","suggestion"],
                "properties":{
                    "target":{"type":"string","description":"一个字段名，例如 explanation、notes.42 或 terms.术语"},
                    "kind":{"type":"string","enum":kinds},
                    "quote":{"type":"string","description":"FACT 的原文，缺失项为空字符串"},
                    "evidence":{"type":"string","description":"review_evidence_ids.common 或 by_target 中目标字段的 @编号（terms 子项共享 terms），多个用英文逗号分隔，或材料原文"},
                    "impact":{"type":"string"},
                    "suggestion":{"type":"string"}
                }
            }}
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review<'a> {
    #[serde(default, deserialize_with = "scope::read_resolutions")]
    resolutions: Option<Vec<scope::Resolution>>,
    summary: String,
    // Optional on old transports. A present field must be an array, even
    // when empty. Editorial notes carry no patch permissions.
    #[serde(default, deserialize_with = "advisories")]
    advisories: Option<Vec<polish::Note>>,
    // Keep object boundaries and duplicate keys intact. Deserializing
    // through Value first would silently turn duplicate keys into last-wins.
    #[serde(borrow)]
    findings: Vec<&'a serde_json::value::RawValue>,
}

fn advisories<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<polish::Note>>, D::Error> {
    Vec::<polish::Note>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    target: String,
    kind: String,
    quote: String,
    evidence: String,
    impact: String,
    suggestion: String,
}

fn line<'a>(name: &str, value: &'a str) -> Result<&'a str, String> {
    if value.trim().is_empty() || value.contains(['\n', '\r']) {
        return Err(format!("{name} 必须是非空单行文本"));
    }
    Ok(value.trim())
}

fn reason(f: &Item, i: usize, evidence: &str) -> Result<String, String> {
    let field = |key: &str| format!("findings[{i}].{key}");
    if f.evidence.trim_start().starts_with(source_span::PREFIX)
        || f.evidence.trim_start().starts_with(catalog::PREFIX)
    {
        return Err(format!(
            "{} 需要原文，不能直接提交引文标识",
            field("evidence")
        ));
    }
    let anchor = match f.kind.as_str() {
        kind if literal::KINDS.contains(&kind) && f.quote.is_empty() => "[GAP]".into(),
        "GAP" if f.quote.is_empty() => "[GAP]".into(),
        // A quoted omission must satisfy both FACT checks downstream:
        // the current field must contain the quote and the source must
        // support the finding. Never drop the quote to make it a GAP.
        "FACT" | "GAP" => {
            let quote = line(&field("quote"), &f.quote)?;
            // Keep name and meaning anchors distinct in journalled receipts.
            if f.target.trim().strip_prefix("terms.") == Some(quote) {
                format!("[FACT]词条名「{quote}」")
            } else {
                format!("[FACT]「{quote}」")
            }
        }
        _ => return Err(format!("{} 需要合法的审阅类型，源码缺失项的 quote 必须为空", field("kind"))),
    };
    let impact = line(&field("impact"), &f.impact)?;
    let suggestion = line(&field("suggestion"), &f.suggestion)?;
    if evidence.contains(['\n', '\r']) {
        return Ok("[GAP] 跨行引文尚未核验，请重新核对该字段并提供单行依据".into());
    }
    let evidence = line(&field("evidence"), evidence)?;
    if evidence.contains(['「', '」']) || f.quote.contains(['「', '」']) {
        return Err(format!(
            "{} 的引文含有边界符，请改用不含边界符的原文片段",
            field("evidence")
        ));
    }
    Ok(format!(
        "{anchor}「{evidence}」影响：{impact}。建议：{suggestion}"
    ))
}

fn decode_item(
    raw: &str,
    i: usize,
    material: Option<&Value>,
    legacy: bool,
    snapshot: Option<&scope::Snapshot>,
) -> Result<Finding, String> {
    // Serde also accepts positional arrays for structs. The tool contract
    // requires an object, even on the tool-free fallback.
    if !raw.starts_with('{') {
        return Err(format!("findings[{i}] 必须是对象"));
    }
    let mut f: Item = serde_json::from_str(raw).map_err(|e| format!("findings[{i}]：{e}"))?;
    if let Some(snapshot) = snapshot {
        if f.target.trim() == "terms" && !(f.kind == "GAP" && f.quote.is_empty()) {
            let quote = line(&format!("findings[{i}].quote"), &f.quote)?;
            f.target = snapshot.term_owner(quote)
                .ok_or_else(|| format!("findings[{i}] 无法唯一定位可编辑词条"))?;
        }
    }
    let target = line(&format!("findings[{i}].target"), &f.target)?;
    if matches!(target, "findings" | SCOPE_DISPUTE)
        || target.starts_with("findings[")
        || target.contains([':', '：', '|', '｜'])
        || matches!(target, "VERDICT" | "TARGETS" | "FIX" | "BOOK_REVIEW_SHA256")
    {
        return Err(format!("findings[{i}].target 只能指定一个字段"));
    }
    let bound = if f.evidence.trim_start().starts_with('@') {
        use catalog::ReferenceError;
        let m = material.ok_or_else(|| format!("findings[{i}].evidence 缺少审阅材料"))?;
        // Tolerate one trailing list separator on the wire only. The
        // persisted receipt still binds every ID through strict resolution.
        let ids = f.evidence.trim_end();
        match catalog::resolve(m, target, ids.strip_suffix(',').unwrap_or(ids)) {
            Ok(anchor) => Some(anchor),
            Err(ReferenceError::Unknown(n)) => {
                return Err(format!("findings[{i}].evidence 第 {} 个引用无效", n + 1))
            }
            Err(ReferenceError::InvalidSet) => {
                return Err(format!("findings[{i}].evidence 引用无效、重复或超过 6 个"))
            }
            Err(ReferenceError::OutsideScope(ids)) => {
                // A well-formed dispute belongs to the durable review gate.
                // Keep no editable target, untrusted prose or partial binding.
                reason(&f, i, &f.evidence)?;
                return Ok(Finding {
                    target: SCOPE_DISPUTE.into(),
                    reason: scope::dispute(&f, target, ids),
                });
            }
        }
    } else if f.evidence.contains('\n') {
        material.and_then(|m| source_span::bind(m, target, &f.evidence))
    } else {
        None
    };
    if literal::KINDS.contains(&f.kind.as_str()) {
        let site = material.zip(bound.as_deref()).and_then(|(m, anchor)| {
            revisions::bound_literal(m, target, anchor, &f.kind)
        }).ok_or_else(|| format!("findings[{i}] 请从 literal_gaps 选择对应类型的完整证据编号组合"))?;
        let impact = line(&format!("findings[{i}].impact"), &f.impact)?;
        f.impact = format!("[{}] 需引用 {}。{impact}", f.kind, site.text());
    } else if literal::tag(f.impact.trim_start()).is_some() {
        return Err(format!("findings[{i}] 源码缺失类型应由 kind 指定"));
    }
    let mut reason = reason(&f, i, bound.as_deref().unwrap_or(&f.evidence))?;
    // A conflicting disposition is neither a withdrawal nor a patch.
    // Keep the legacy STYLE handling only for unbound older receipts.
    let disposition = f
        .suggestion
        .trim()
        .trim_end_matches(['。', '.'])
        .rsplit(['。', '；', ';'])
        .next()
        .unwrap_or_default()
        .trim();
    let optional = f.suggestion.trim_start().strip_prefix("可选")
        .is_some_and(|s| s.trim_start().starts_with(['：', ':']));
    if (optional || matches!(
        disposition,
        "非阻断" | "无需修改" | "无需修改，仅作核对记录"
    )) && !reason.starts_with("[GAP] 跨行引文")
    {
        if !legacy {
            return Ok(scope::conflicting_disposition(&f, target));
        }
        reason.insert_str(0, "[STYLE]");
    }
    Ok(Finding {
        target: target.to_owned(),
        reason,
    })
}

// Summary is prose, not a second control channel. Normalize paragraph
// breaks only after excluding embedded workflow directives.
fn summary(raw: &str) -> Result<String, String> {
    let mut parts = Vec::new();
    for part in raw
        .split(['\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some((key, _)) = part.split_once([':', '：']) {
            if matches!(
                key.trim().to_ascii_uppercase().as_str(),
                "VERDICT" | "TARGETS" | "FIX" | "BOOK_REVIEW_SHA256"
            ) {
                return Err("summary 不能包含裁决或修改指令".into());
            }
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return Err("summary 不能为空".into());
    }
    Ok(parts.join(" "))
}

pub(crate) fn intact_envelope(raw: &str) -> bool {
    raw.trim_start().starts_with('{') && serde_json::from_str::<Review<'_>>(raw).is_ok()
}

pub(crate) fn decode_review(raw: &str, material: Option<&Value>) -> Result<String, String> {
    decode_payload(raw, material, false, None)
}

// A workflow bound to a snapshot can journal even an entirely malformed
// item list. A broken envelope is never recoverable at this layer.
pub(crate) fn decode_bound_review(raw: &str, material: &Value) -> Result<String, String> {
    decode_payload(raw, Some(material), true, None)
}

fn decode_payload(raw: &str, material: Option<&Value>, bound: bool, snapshot: Option<&scope::Snapshot>) -> Result<String, String> {
    if !raw.trim_start().starts_with('{') {
        return Err("审阅结果必须是 JSON 对象".into());
    }
    let review: Review = serde_json::from_str(raw).map_err(|e| format!("审阅结果结构错误：{e}"))?;
    let body = decode_findings(&review, material, bound, snapshot)?;
    if review.resolutions.is_some()
        && !review.findings.is_empty()
        && parse(&body).is_none_or(|items| items.len() != review.findings.len())
    {
        return Err("复核问题序号无法唯一对应，请删除重复或无效问题".into());
    }
    scope::attach(body, material, review.resolutions)
}

fn decode_findings(
    review: &Review<'_>,
    material: Option<&Value>,
    bound: bool,
    snapshot: Option<&scope::Snapshot>,
) -> Result<String, String> {
    // There is no independent model-supplied verdict. Only an explicit
    // empty list can proceed to the workflow's PASS checks.
    if review.findings.is_empty() {
        let pass = format!("VERDICT: PASS\n核验说明：{}", summary(&review.summary)?);
        return polish::attach_review(pass, review.advisories.as_deref().unwrap_or_default());
    }
    let mut items = Vec::new();
    let mut first_error = None;
    let mut valid = false;
    // Omitting the new property on the text fallback must not opt a live
    // snapshot back into the legacy prose-based disposition.
    let legacy = !bound && review.advisories.is_none();
    for (i, entry) in review.findings.iter().enumerate() {
        match decode_item(entry.get(), i, material, legacy, snapshot) {
            Ok(item) => {
                valid = true;
                items.push(item);
            }
            Err(error) => {
                first_error.get_or_insert(error);
                // Keep the original ordinal. Never replay a malformed target,
                // quote, model instruction or serde diagnostic as evidence.
                items.push(scope::unlocated(i + 1, entry.get()));
            }
        }
    }
    if !valid && !bound {
        return Err(first_error.unwrap_or_else(|| "缺少可解析的审阅意见".into()));
    }
    canonical_receipt(items).ok_or_else(|| "审阅意见无法映射到字段".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_term_name_can_authorize_a_scoped_rename_only_while_present() {
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["terms"]["ptr_ptr.open"] = json!("打开对象");
        vars.insert("article_draft".into(), draft.to_string());
        let review = |quote: &str, source: &str| {
            decode_review(
                &json!({"summary":"核对术语","findings":[{
            "target":"terms.ptr_ptr.open","kind":"FACT","quote":quote,"evidence":source,
            "impact":"名称错误","suggestion":"更正词条名"}]})
                .to_string(),
                None,
            )
            .unwrap()
        };
        let assess =
            |v: &HashMap<String, String>, s: &str| evidence::EvidenceReview::default().assess(v, s);
        assert!(assess(&vars, &review("ptr.open", "free(x);")).is_err());
        assert!(assess(&vars, &review("ptr_ptr.open", "unknown();")).is_err());
        let raw = review("ptr_ptr.open", "free(x);");
        let rejection = assess(&vars, &raw).unwrap().unwrap();
        let repair = article_repair::Repair::prepare(&vars, &rejection)
            .unwrap()
            .unwrap();
        let patch = json!({"base":repair.binding().base,"changes":[{"target":"terms.ptr_ptr.open","value":{"name":"ptr.open","meaning":"打开对象"}}]});
        let after = repair.apply(&patch.to_string()).unwrap();
        let updated: Value = decode(&after).unwrap();
        assert_eq!(updated["terms"]["ptr.open"], "打开对象");
        assert_eq!(updated["terms"]["指针"], draft["terms"]["指针"]);
        vars.insert("article_draft".into(), after);
        assert!(assess(&vars, &raw).is_err());
    }

    #[test]
    fn explicit_advice_cannot_request_an_edit_or_grant_approval() {
        let vars = article_repair::tests::fixture();
        let advice = json!({"target":"recap","kind":"FACT","quote":"根据当前分支",
            "evidence":"free(x);","impact":"术语可优化","suggestion":"可补充背景。非阻断。"});
        let mut defect = advice.clone();
        defect["target"] = json!("explanation");
        defect["suggestion"] = json!("无需修改标题，但要说明释放条件。");
        let review = |items: Value| {
            decode_review(
                &json!({"summary":"核对条件","findings":items}).to_string(),
                None,
            )
            .unwrap()
        };
        let mut gate = evidence::EvidenceReview::default();
        let mut optional = advice.clone();
        optional["suggestion"] = json!("可选：在词条末尾加半句");
        let live = json!({"summary":"核对条件","findings":[optional],"advisories":[]});
        assert!(decode_review(&live.to_string(), None).unwrap().contains(SCOPE_DISPUTE));
        let mixed = review(json!([optional, defect]));
        let repair = gate.assess(&vars, &mixed).unwrap().unwrap();
        assert!(repair.contains("explanation") && !repair.contains("recap"));
        let mut gate = evidence::EvidenceReview::default();
        let only = review(json!([advice]));
        assert!(only.starts_with("VERDICT: REJECT"));
        assert!(gate.assess(&vars, &only).is_err());
        assert!(gate.ready_repair(&vars).is_none());
        let mixed = review(json!([advice, defect]));
        let repair = gate.assess(&vars, &mixed).unwrap().unwrap();
        assert!(repair.contains("explanation") && !repair.contains("recap"));
    }

    #[test]
    fn one_trailing_separator_does_not_change_bound_evidence() {
        let m = json!({"revision":"pinned","start_line":7,"code":["free(x);"]});
        let ids = catalog::view(&m);
        let id = ids.as_object().unwrap().keys().next().unwrap();
        let decode = |evidence: &str| {
            decode_review(
                &json!({"summary":"核查","findings":[{
            "target":"recap","kind":"GAP","quote":"","evidence":evidence,
            "impact":"缺少条件","suggestion":"补充条件"}]})
                .to_string(),
                Some(&m),
            )
        };
        assert_eq!(decode(id).unwrap(), decode(&format!("{id}, ")).unwrap());
        for bad in [
            format!("{id},,"),
            format!("{id},@unknown,"),
            format!("{id},{id},"),
        ] {
            assert!(decode(&bad).is_err());
        }
    }

    #[test]
    fn quoted_gaps_survive_a_disputed_sibling_only_with_current_text_and_evidence() {
        let vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let ids = catalog::view(&m);
        let id = ids.as_object().unwrap().keys().next().unwrap();
        let note = json!({"target":"notes.42","kind":"GAP","quote":"根据当前分支",
            "evidence":id,"impact":"缺少条件","suggestion":"补充返回条件"});
        let mut other = note.clone();
        other["target"] = json!("notes.43");
        let mut prose = note.clone();
        prose["target"] = json!("explanation");
        prose["kind"] = json!("FACT");
        let mut disputed = note.clone();
        disputed["target"] = json!("introduction");
        disputed["evidence"] = json!("@unknown");
        for (key, value, valid) in [
            ("quote", "根据当前分支", true),
            ("quote", "已经改掉的注释", false),
            ("evidence", "并不存在的源码", false),
        ] {
            let mut candidate = note.clone();
            candidate[key] = json!(value);
            let input = json!({"summary":"核对条件","findings":[prose,disputed,candidate,other]});
            let receipt = decode_review(&input.to_string(), Some(&m)).unwrap();
            let mut gate = evidence::EvidenceReview::default();
            assert!(gate.assess(&vars, &receipt).is_err());
            let repair = gate.ready_repair(&vars).unwrap();
            assert!(repair.contains("explanation") && repair.contains("notes.43"));
            assert_eq!(repair.contains("notes.42"), valid);
            assert!(!repair.contains("introduction"));
            assert_eq!(gate.assess(&vars, "VERDICT: PASS").unwrap(), Some(repair));
        }
    }
}
