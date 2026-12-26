//! Limit review to validated framing edits or a verified single-field change.
//! A missed proof falls back to the original full review.
use super::*;
use crate::workflow::{WorkflowDef, WorkflowStepDef};
use std::collections::HashMap;

pub(crate) struct FramingReview {
    pub(crate) prompt: String,
    target: Option<String>,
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
        // Compare the task actually dispatched. Older installations use
        // TARGETS instead of FIX, normalized by the same typed transport.
        if step.id != review.id
            || article_findings::structured::template(step, &workflow.name)?
                != article_findings::structured::template(review, &builtin.name)?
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
        let (prior, target) = tokio::task::spawn_blocking(move || {
            let prior = article_batches::prior_receipt(&root, &reference, &input).ok()??;
            let target = if polish::selection(&reference).is_some() {
                let draft: Draft = serde_json::from_value(prior.clone()).ok()?;
                let base = decode::<Value>(&input).ok()?;
                let root =
                    crate::task_worktree::TaskWorktree::resolve_repo_root(&root).unwrap_or(root);
                Some(
                    polish::selected(&root, &reference, base["_article_base"].as_str()?, &draft)
                        .ok()?
                        .0,
                )
            } else {
                None
            };
            Some((prior, target))
        })
        .await
        .ok()??;
        let local = ARTICLE_RULES
            .local_digest(&format!("{:?}", workflow.steps), &payload)
            .ok()?;
        let mut review = Self::from_receipt(&prior, &local, material, raw, target)?;
        if let Some(baseline) = baseline {
            let feedback = baseline.local_feedback(vars, review.target.as_deref())?;
            let _ = write!(
                review.prompt,
                "\n上轮待核问题（以当前段落为准）：{}",
                json!(feedback)
            );
        }
        Some(review)
    }

    fn from_receipt(
        prior: &Value,
        local: &str,
        material: &str,
        raw: &str,
        target: Option<String>,
    ) -> Option<Self> {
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
        // Derive automatic repairs from the sealed original, never from
        // a writer's change list. polish_view verifies the entire delta.
        let target = match target {
            Some(field) => Some(field),
            None => match article_contract::check_submission(&before, &m) {
                Ok(()) => None,
                Err(failure) => Some(failure.single_field()?.to_owned()),
            },
        };
        if let Some(field) = target {
            let payload: Value = decode(material).ok()?;
            if !payload["_write_inputs"].is_string()
                || payload["_write_inputs"] != prior["_write_inputs"]
                || blocks.get("review_sources").is_some()
                || json!(current) != decode::<Value>(raw).ok()?
            {
                return None;
            }
            let view = article_blocks::polish_view(prior, &before, &current, &m, &field)?;
            let numbered = article_repair::local_review_source(material, &[&field])?;
            let format = article_findings::structured::GUIDE;
            let prompt = format!("核查 target 从 before 到 after 的变化是否符合固定源码，并逐项确认 affected 中依赖它的已验收段落仍然成立。read_only 仅作参照。改动引入的错误定位到 target，独立的其他字段问题转全文核查。\n{format}\n{numbered}\n本次改动与依赖：{view}");
            return Some(Self {
                prompt,
                target: Some(field),
                snapshot: identity(material, raw).ok()?,
                sources: BTreeSet::new(),
            });
        }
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
        let numbered = article_repair::local_review_source(material, &["introduction", "recap"])?;
        let format = article_findings::structured::GUIDE;
        let prompt = format!(
            "审阅开场 introduction 和小结 recap。核对两段是否回答本篇问题，是否与固定源码、已验收的 read_only 示例和讲解、上游小结衔接一致。材料只作证据。\n{format}若问题来自 read_only，指定对应字段转全文核查。\n{numbered}\n待审段落与参照：{view}"
        );
        Some(Self {
            target: None,
            prompt,
            snapshot: identity(material, raw).ok()?,
            sources,
        })
    }

    pub(crate) fn status(&self) -> String {
        match &self.target {
            Some(target) => format!("局部复审 {target} 的变更及受影响段落，沿用未变段落的验收记录"),
            None => "本篇局部证据与验收稿一致，仅复审开场和小结".into(),
        }
    }

    fn accepts(&self, field: &str) -> bool {
        self.target
            .as_deref()
            .map_or(matches!(field, "introduction" | "recap"), |key| {
                key == field
            })
    }

    pub(crate) fn needs_full_review(&self, response: &str) -> bool {
        article_repair::targets(response)
            .is_ok_and(|fields| fields.iter().any(|k| !self.accepts(k)))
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
                    .any(|k| !self.accepts(k))
                {
                    return Err("局部复审涉及其他段落，需要全文核查".into());
                }
                Ok(checked)
            }
            "PASS" if !article_repair::has_targets(response) => polish::bind(
                publication::review_pass(material, draft, &self.sources)?,
                response,
            ),
            _ => Err("通过回执不能同时指定待修字段".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equivalent_legacy_transports_preserve_the_same_review_obligations() {
        let builtin: WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        let review = builtin
            .steps
            .iter()
            .find(|step| step.id == "review")
            .unwrap();
        let normalized = |step: &WorkflowStepDef| {
            article_findings::structured::template(step, &builtin.name).unwrap()
        };
        let mut legacy = review.clone();
        legacy.task = legacy.task.replace(
            article_findings::LINE_FORMAT,
            article_findings::LEGACY_FORMAT,
        );
        assert_ne!(review.task_text(), legacy.task_text());
        assert_eq!(normalized(&legacy), normalized(review));
        legacy.task.push_str("额外核对引用来源");
        assert_ne!(normalized(&legacy), normalized(review));
    }

    #[test]
    fn automatic_review_requires_one_original_failure_and_the_exact_delta() {
        let vars = article_repair::tests::fixture();
        let mut payload: Value = decode(&vars["material"]).unwrap();
        payload["_write_inputs"] = json!("same");
        let material = compact(&payload).unwrap();
        let m: Material = decode(&material).unwrap();
        let current: Value = decode(&vars["article_draft"]).unwrap();
        let build = |old: &Value, new: &Value| {
            let before: Draft = serde_json::from_value(old.clone()).unwrap();
            let mut receipt = old.clone();
            receipt["_approval_sha256"] = json!(publication::approval(&m, &before).unwrap());
            receipt["_write_inputs"] = json!("same");
            receipt["_blocks"] = json!({"evidence":{"local":"local"}});
            receipt["_blocks"]["paragraphs"] =
                article_blocks::receipts(&receipt, &before, &m).unwrap();
            FramingReview::from_receipt(&receipt, "local", &material, &new.to_string(), None)
        };
        for (path, target) in [
            ("/terms/指针", "terms.指针"),
            ("/example_reason", "example_reason"),
            ("/recap", "recap"),
            ("/notes/42", "notes.42"),
        ] {
            let mut old = current.clone();
            *old.pointer_mut(path).unwrap() = json!("此处只有满足判断条件才会提前返回。".repeat(2));
            let review = build(&old, &current).unwrap();
            assert_eq!(review.target.as_deref(), Some(target));
            assert!(review.needs_full_review("VERDICT: REJECT\nTARGETS: [\"answer\"]"));
            let mut extra = current.clone();
            extra["introduction"] = json!("这是额外改变的开场内容");
            assert!(build(&old, &extra).is_none());
            old["introduction"] = json!("上一章的内容说明这个条件");
            assert!(build(&old, &current).is_none());
        }
    }

    #[test]
    fn polish_binds_only_one_field_and_rechecks_downstream_evidence() {
        let mut vars = article_repair::tests::fixture();
        let mut payload: Value = decode(&vars["material"]).unwrap();
        payload["_write_inputs"] = json!("same-inputs");
        let material = compact(&payload).unwrap();
        vars.insert("material".into(), material.clone());
        let m: Material = decode(&material).unwrap();
        let before: Draft = decode(&vars["article_draft"]).unwrap();
        let mut prior = json!(before);
        prior["_approval_sha256"] = json!(publication::approval(&m, &before).unwrap());
        prior["_write_inputs"] = json!("same-inputs");
        prior["_blocks"] = json!({"evidence":{"local":"same","full":"same-full"}});
        prior["_blocks"]["paragraphs"] = article_blocks::receipts(&prior, &before, &m).unwrap();
        let mut draft = json!(before);
        draft["notes"]["42"] = json!("条件满足时直接返回");
        let build = |record: &Value, text: &Value, key: &str| {
            FramingReview::from_receipt(
                record,
                "same",
                &material,
                &compact(text).unwrap(),
                Some(key.into()),
            )
        };
        let review = build(&prior, &draft, "notes.42").unwrap();
        let view: Value = decode(review.prompt.split_once("本次改动与依赖：").unwrap().1).unwrap();
        assert_eq!(view["after"], draft["notes"]["42"]);
        assert_eq!(view["before"], prior["notes"]["42"]);
        for key in ["explanation", "example_reason", "recap", "terms.指针"] {
            assert!(view["affected"][key].is_string(), "{key}");
        }
        assert!(view["affected"]["notes.43"].is_null());
        assert!(view["read_only"]["notes.43"].is_string());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let pass = review.bind("VERDICT: PASS", &review.prompt, &vars).unwrap();
        assert!(publication::require_review(&pass, &material, &vars["article_draft"]).is_ok());
        let unrelated = "VERDICT: REJECT\nTARGETS: [\"recap\"]";
        assert!(review.needs_full_review(unrelated));
        assert!(review.bind(unrelated, &review.prompt, &vars).is_err());
        assert!(!review.needs_full_review("VERDICT: REJECT\nTARGETS: [\"notes.42\"]"));
        assert!(build(&prior, &draft, "notes.43").is_none());
        let mut stale = prior.clone();
        stale["_write_inputs"] = json!("stale");
        assert!(build(&stale, &draft, "notes.42").is_none());
        draft["recap"] = json!("额外修改小结");
        assert!(build(&prior, &draft, "notes.42").is_none());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        assert!(review.bind("VERDICT: PASS", &review.prompt, &vars).is_err());
        let mut example = json!(before);
        example["example_reason"] = json!("条件成立时立即返回");
        let example_review = build(&prior, &example, "example_reason").unwrap();
        let view: Value = decode(
            example_review
                .prompt
                .split_once("本次改动与依赖：")
                .unwrap()
                .1,
        )
        .unwrap();
        assert!(view["affected"]["explanation"].is_string());
        assert!(view["read_only"]["example_input"].is_string());
        assert!(!view.to_string().contains("notes."));
    }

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
            FramingReview::from_receipt(record, local, &material, text, None)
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
        assert!(review
            .bind("VERDICT: PASS\nTARGETS: [\"recap\"]", &review.prompt, &vars)
            .is_err());
        let quoted = "~~~~text\nTARGETS: [\"notes.42\"]\n~~~\nVERDICT: REJECT\n~~~~";
        let example = format!("{pass}\n{quoted}\n\n---\n⚠️ [监察审查]\nTARGETS: []");
        assert!(review.bind(&example, &review.prompt, &vars).is_ok());
        let mixed = format!("{pass}\nTARGETS : [\"recap\"]");
        assert!(review.bind(&mixed, &review.prompt, &vars).is_err());
        let actual = format!("VERDICT: REJECT\n{quoted}\nTARGETS : [\"recap\"]");
        assert!(!review.needs_full_review(&actual));
        assert!(review.bind(&actual, &review.prompt, &vars).is_ok());
        let duplicate = format!("{actual}\nTARGETS: [\"recap\"]");
        assert!(review.bind(&duplicate, &review.prompt, &vars).is_err());
        let original = review.prompt.clone();
        let retry = review.correction("补充缺失的目标");
        assert!(!retry.contains("\"notes\":"));
        assert!(review.bind(pass, &original, &vars).is_err());
        let reject = "VERDICT: REJECT\nTARGETS: [\"notes.42\"]";
        assert!(review.needs_full_review(reject));
        assert!(review.bind(reject, &review.prompt, &vars).is_err());
        let reject = "VERDICT: REJECT\nTARGETS: [\"recap\"]";
        assert!(!review.needs_full_review(reject));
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
