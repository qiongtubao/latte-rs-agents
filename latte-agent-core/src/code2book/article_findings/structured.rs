//! Transport only. The workflow still owns evidence checks, repair scope,
//! approval hashes and publication. Neither tool nor text can supply a seal.
use super::*;

pub(crate) const GUIDE: &str = "通过 structured_output 提交审阅结果。若没有该通道，返回同结构的 JSON 对象。summary 写可独立回答的问题。findings 只列阻断发布的实质问题，无问题时提交空数组。每项给出 target、kind、quote、evidence、impact、suggestion。FACT 的 quote 逐字摘自目标字段，GAP 的 quote 为空；evidence 逐字摘自材料，不加引号。";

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
    json!({
        "type":"object","additionalProperties":false,
        "required":["summary","findings"],
        "properties":{
            "summary":{"type":"string","description":"读者能独立回答的问题，不包含裁决或修改意见"},
            "findings":{"type":"array","items":{
                "type":"object","additionalProperties":false,
                "required":["target","kind","quote","evidence","impact","suggestion"],
                "properties":{
                    "target":{"type":"string","description":"一个字段名，例如 explanation、notes.42 或 terms.术语"},
                    "kind":{"type":"string","enum":["FACT","GAP"]},
                    "quote":{"type":"string","description":"FACT 的原文，GAP 为空字符串"},
                    "evidence":{"type":"string","description":"材料中的原文"},
                    "impact":{"type":"string"},
                    "suggestion":{"type":"string"}
                }
            }}
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    summary: String,
    findings: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    target: String,
    kind: IssueKind,
    quote: String,
    evidence: String,
    impact: String,
    suggestion: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum IssueKind {
    Fact,
    Gap,
}

fn line<'a>(name: &str, value: &'a str) -> Result<&'a str, String> {
    if value.trim().is_empty() || value.contains(['\n', '\r']) {
        return Err(format!("{name} 必须是非空单行文本"));
    }
    Ok(value.trim())
}

fn reason(f: &Item, i: usize, evidence: &str) -> Result<String, String> {
    let field = |key: &str| format!("findings[{i}].{key}");
    if f.evidence.trim_start().starts_with(source_span::PREFIX) {
        return Err(format!("{} 需要原文，不能直接提交引文标识", field("evidence")));
    }
    let evidence = line(&field("evidence"), evidence)?;
    if evidence.contains(['「', '」']) || f.quote.contains(['「', '」']) {
        return Err(format!(
            "{} 的引文含有边界符，请改用不含边界符的原文片段",
            field("evidence")
        ));
    }
    let anchor = match f.kind {
        IssueKind::Fact => format!("[FACT]「{}」", line(&field("quote"), &f.quote)?),
        IssueKind::Gap if f.quote.is_empty() => "[GAP]".into(),
        IssueKind::Gap => return Err(format!("{} 在 GAP 中必须为空字符串", field("quote"))),
    };
    let impact = line(&field("impact"), &f.impact)?;
    let suggestion = line(&field("suggestion"), &f.suggestion)?;
    Ok(format!(
        "{anchor}「{evidence}」影响：{impact}。建议：{suggestion}"
    ))
}

pub(crate) fn decode_review(raw: &str, material: Option<&Value>) -> Result<String, String> {
    let review: Review = serde_json::from_str(raw).map_err(|e| format!("审阅结果结构错误：{e}"))?;
    // There is no independent model-supplied verdict. Only an explicit
    // empty list can proceed to the workflow's PASS checks.
    if review.findings.is_empty() {
        return Ok(format!(
            "VERDICT: PASS\n核验说明：{}",
            line("summary", &review.summary)?
        ));
    }
    let mut items = Vec::new();
    let mut first_error = None;
    let mut usable = false;
    for (i, f) in review.findings.into_iter().enumerate() {
        let field = |key: &str| format!("findings[{i}].{key}");
        let target = line(&field("target"), &f.target)?;
        if target.contains([':', '：', '|', '｜']) {
            return Err(format!("{} 只能指定一个字段", field("target")));
        }
        // A bad scalar must not erase a sibling before the workflow can
        // journal it. Keep only the validated address, never the malformed
        // text. Without a quote this placeholder cannot authorize an edit.
        let bound = if f.evidence.contains('\n') {
            material.and_then(|m| source_span::bind(m, target, &f.evidence))
        } else {
            None
        };
        let reason = match reason(&f, i, bound.as_deref().unwrap_or(&f.evidence)) {
            Ok(text) => {
                usable = true;
                text
            }
            Err(_) if f.evidence.contains(['\n', '\r']) => {
                "[GAP] 跨行引文尚未核验，请重新核对该字段并提供单行依据".into()
            }
            Err(error) => {
                first_error.get_or_insert(error);
                "[GAP] 审阅意见格式有误，请重新核对该字段的原文和依据".into()
            }
        };
        items.push(Finding {
            target: target.to_owned(),
            reason,
        });
    }
    if let Some(error) = first_error.filter(|_| !usable) {
        return Err(error);
    }
    canonical_receipt(items).ok_or_else(|| "审阅意见无法映射到字段".into())
}
