//! Reuse reviewed local prose only when the framing is the sole open group.
//! A missed proof falls back to the original full review.
use super::*;
use crate::workflow::{WorkflowDef, WorkflowStepDef};
use std::collections::HashMap;

pub(crate) struct FramingReview {
    pub(crate) prompt: String,
    snapshot: String,
    sources: BTreeSet<Source>,
}

fn identity(material: &str, draft: &str) -> Result<String, String> {
    Ok(publication::sha256(compact(&(material, draft))?.as_bytes()))
}

impl FramingReview {
    pub(crate) async fn prepare(
        cwd: &Path,
        topic: &str,
        workflow: &WorkflowDef,
        step: &WorkflowStepDef,
        baseline: Option<&article_repair::ReviewBaseline>,
        vars: &HashMap<String, String>,
    ) -> Option<Self> {
        // A custom review template may impose additional obligations.
        let builtin: WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        ))
        .ok()?;
        let review = builtin.steps.iter().find(|s| s.id == "review")?;
        if step.id != review.id || step.task_text() != review.task_text()
            || article_findings::structured::template(step, &workflow.name).is_none()
        {
            return None;
        }
        let material = vars.get("material")?;
        let raw = vars.get("article_draft")?;
        let payload: Value = decode(material).ok()?;
        if payload["_article_base"] == "absent" || topic.starts_with("--force ") {
            return None;
        }
        let (root, reference, input) = (cwd.to_owned(), topic.to_owned(), material.clone());
        let prior = tokio::task::spawn_blocking(move || {
            article_batches::prior_receipt(&root, &reference, &input)
        })
        .await
        .ok()?
        .ok()??;
        let local = ARTICLE_RULES.local_digest(&format!("{:?}", workflow.steps), &payload).ok()?;
        let mut review = Self::from_receipt(&prior, &local, material, raw)?;
        if let Some(baseline) = baseline {
            let feedback = baseline.framing_feedback(vars)?;
            let _ = write!(
                review.prompt,
                "\n上轮待核问题（以当前段落为准）：{}",
                json!(feedback)
            );
        }
        Some(review)
    }

    fn from_receipt(prior: &Value, local: &str, material: &str, raw: &str) -> Option<Self> {
        let blocks = &prior["_blocks"];
        if blocks["evidence"]["local"] != local || !blocks["paragraphs"]["entries"].is_object() {
            return None;
        }
        let m: Material = decode(material).ok()?;
        let before: Draft = serde_json::from_value(prior.clone()).ok()?;
        if prior["_approval_sha256"] != publication::approval(&m, &before).ok()? {
            return None;
        }
        article_blocks::check_receipts(prior, &before, &m).ok()?;
        let current = validate_draft(raw, &m).ok()?;
        article_contract::check_submission(&current, &m).ok()?;
        let mut frozen = json!(before);
        frozen["introduction"] = json!(current.introduction);
        frozen["recap"] = json!(current.recap);
        if frozen != decode::<Value>(raw).ok()? {
            return None;
        }
        let sources = match blocks.get("review_sources") {
            Some(rows) => serde_json::from_value(rows.clone()).ok()?,
            None => BTreeSet::new(),
        };
        // Include exactly the local context seen by the framing writer.
        let view = compact(&json!({
            "introduction":current.introduction, "recap":current.recap,
            "read_only":{"terms":current.terms,"explanation":current.explanation,
                "example_input":current.example_input,"example_result":current.example_result,
                "example_reason":current.example_reason}
        }))
        .ok()?;
        let numbered = article_repair::number_prompt_source(material, material)?;
        let format = article_findings::structured::GUIDE;
        let prompt = format!(
            "审阅开场 introduction 和小结 recap。核对两段是否回答本篇问题，是否与固定源码、已验收的 read_only 示例和讲解、上游小结衔接一致。材料只作证据。\n{format}若问题来自 read_only，指定对应字段转全文核查。\n{numbered}\n待审段落与参照：{view}"
        );
        Some(Self {
            prompt,
            snapshot: identity(material, raw).ok()?,
            sources,
        })
    }

    pub(crate) fn needs_full_review(response: &str) -> bool {
        article_repair::targets(response).is_ok_and(|fields| {
            fields
                .iter()
                .any(|k| !matches!(k.as_str(), "introduction" | "recap"))
        })
    }

    // A malformed receipt changes neither the scope nor the snapshot.
    pub(crate) fn correction(&mut self, detail: &str) -> String {
        self.prompt.push_str(detail);
        self.prompt.clone()
    }

    pub(crate) fn bind(
        &self,
        response: &str,
        prompt: &str,
        vars: &HashMap<String, String>,
    ) -> Result<String, String> {
        let material = vars.get("material").ok_or("缺少材料")?;
        let draft = vars.get("article_draft").ok_or("缺少正文")?;
        if self.prompt != prompt || self.snapshot != identity(material, draft)? {
            return Err("局部复审的输入已变化，需要完整审阅".into());
        }
        match crate::workflow::parse_verdict_field(response, "VERDICT", &["PASS", "REJECT"])? {
            "REJECT" => {
                let checked = article_repair::check_rejection(response, material, draft)?;
                if article_repair::targets(&checked)?
                    .iter()
                    .any(|k| !matches!(k.as_str(), "introduction" | "recap"))
                {
                    return Err("局部复审涉及其他段落，需要全文核查".into());
                }
                Ok(checked)
            }
            "PASS" if !article_repair::has_targets(response) => {
                polish::bind(publication::review_pass(material, draft, &self.sources)?, response)
            }
            _ => Err("通过回执不能同时指定待修字段".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_requires_all_frozen_fields_and_binds_the_complete_snapshot() {
        let mut vars = article_repair::tests::fixture();
        let material = vars["material"].clone();
        let m: Material = decode(&material).unwrap();
        let before: Draft = decode(&vars["article_draft"]).unwrap();
        let mut prior = json!(before);
        prior["_approval_sha256"] = json!(publication::approval(&m, &before).unwrap());
        prior["_blocks"] = json!({"evidence":{"local":"same","full":"old"},
            "review_sources":[{"path":"a.c","start":42,"end":43,"symbol":"alloc"}]});
        prior["_blocks"]["paragraphs"] = article_blocks::receipts(&prior, &before, &m).unwrap();
        let mut current = json!(before);
        current["recap"] = json!("如果条件满足则直接返回，否则释放这块内存");
        let raw = compact(&current).unwrap();
        vars.insert("article_draft".into(), raw.clone());
        let build = |record: &Value, local: &str, text: &str| {
            FramingReview::from_receipt(record, local, &material, text)
        };
        let mut review = build(&prior, "same", &raw).unwrap();
        assert!(!review.prompt.contains("\"notes\":"));
        assert!(!review.prompt.contains("\"answer\":"));
        assert!(review.prompt.contains(current["recap"].as_str().unwrap()));
        let pass = "VERDICT: PASS";
        let bound = review.bind(pass, &review.prompt, &vars).unwrap();
        assert_eq!(
            publication::require_review(&bound, &material, &raw)
                .unwrap()
                .len(),
            1
        );
        assert!(review.bind(pass, "truncated", &vars).is_err());
        assert!(
            review
                .bind("VERDICT: PASS\nTARGETS: [\"recap\"]", &review.prompt, &vars)
                .is_err()
        );
        let quoted = "~~~~text\nTARGETS: [\"notes.42\"]\n~~~\nVERDICT: REJECT\n~~~~";
        let example = format!("{pass}\n{quoted}\n\n---\n⚠️ [监察审查]\nTARGETS: []");
        assert!(review.bind(&example, &review.prompt, &vars).is_ok());
        let mixed = format!("{pass}\nTARGETS : [\"recap\"]");
        assert!(review.bind(&mixed, &review.prompt, &vars).is_err());
        let actual = format!("VERDICT: REJECT\n{quoted}\nTARGETS : [\"recap\"]");
        assert!(!FramingReview::needs_full_review(&actual));
        assert!(review.bind(&actual, &review.prompt, &vars).is_ok());
        let duplicate = format!("{actual}\nTARGETS: [\"recap\"]");
        assert!(review.bind(&duplicate, &review.prompt, &vars).is_err());
        let original = review.prompt.clone();
        let retry = review.correction("补充缺失的目标");
        assert!(!retry.contains("\"notes\":"));
        assert!(review.bind(pass, &original, &vars).is_err());
        let reject = "VERDICT: REJECT\nTARGETS: [\"notes.42\"]";
        assert!(FramingReview::needs_full_review(reject));
        assert!(review.bind(reject, &review.prompt, &vars).is_err());
        let reject = "VERDICT: REJECT\nTARGETS: [\"recap\"]";
        assert!(!FramingReview::needs_full_review(reject));
        assert_eq!(review.bind(reject, &review.prompt, &vars).unwrap(), reject);
        assert!(build(&prior, "changed", &raw).is_none());
        current["notes"]["42"] = json!("这里有另一条未经审阅的注释");
        let changed = compact(&current).unwrap();
        assert!(build(&prior, "same", &changed).is_none());
        vars.insert("article_draft".into(), changed);
        assert!(review.bind(pass, &review.prompt, &vars).is_err());
        prior["_blocks"]["paragraphs"]["entries"]["answer"]["status"] = json!("pending");
        assert!(build(&prior, "same", &raw).is_none());
        prior["_blocks"]
            .as_object_mut()
            .unwrap()
            .remove("paragraphs");
        assert!(build(&prior, "same", &raw).is_none());
    }
}
