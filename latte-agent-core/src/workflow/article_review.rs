//! A disputed article verdict is progress inside review, never a completed
//! step. Replay the reviewer inputs through the same evidence and ownership
//! checks instead of trusting a persisted list of writable fields.
use super::*;
use crate::code2book::article_findings::evidence::{EvidenceReview, FORMAT};

pub(super) fn binding(
    topic: &str,
    step: &str,
    task: &str,
    vars: &HashMap<String, String>,
) -> Vec<u8> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    for value in [
        "article-dispute-v2",
        topic,
        step,
        task,
        FORMAT,
        vars.get("material").map_or("", String::as_str),
        vars.get("article_draft").map_or("", String::as_str),
        vars.get("article_review").map_or("", String::as_str),
    ] {
        hash.update(&(value.len() as u64).to_be_bytes());
        hash.update(value.as_bytes());
    }
    hash.finish().as_ref().to_vec()
}

pub(super) fn replay(
    review: &mut EvidenceReview,
    vars: &HashMap<String, String>,
    digest: &[u8],
    saved: &[BatchReceipt],
) -> Result<Option<String>, String> {
    if saved.first().is_none_or(|item| item.digest != digest) {
        return Ok(None);
    }
    let mut last = None;
    for item in saved {
        if item.digest != digest {
            return Err("审阅断点中的正文或材料不一致，无法恢复".into());
        }
        // Only a dispute is journalled. A PASS or ordinary rejection here
        // is not a valid recovery record and must never grant publication.
        last = Some(
            review
                .assess(vars, &item.response)
                .err()
                .ok_or("审阅断点未能还原待复核意见，已暂停")?,
        );
    }
    Ok(last)
}

pub(super) fn recheck_prompt(full: &str, reason: &str) -> String {
    format!("{full}\n{reason}。已核实的其他意见由引擎保留。")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code2book::{article_findings::normalize, article_repair, ARTICLE_WORKFLOW};

    fn mixed() -> String {
        normalize("VERDICT: REJECT\nFIX: explanation | [FACT]「根据当前分支」「free(x);」未说明释放\nFIX: recap | [GAP]「材料里没有的文字」缺少条件").unwrap()
    }

    #[test]
    fn successor_keeps_verified_siblings_until_the_review_step_commits() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let vars = article_repair::tests::fixture();
        let digest = binding("topic", "review", FORMAT, &vars);
        let log = CheckpointLog::new(cwd, "wf-initial", ARTICLE_WORKFLOW, "topic", [], None);
        log.record_step("write", Some("article_draft"), &vars["article_draft"])
            .unwrap();
        let mut live = EvidenceReview::for_template(FORMAT, false);
        for index in 0..2 {
            assert!(live.assess(&vars, &mixed()).is_err());
            log.record_review_batch(index, digest.clone(), &mixed())
                .unwrap();
        }
        let state = load_checkpoint(cwd, "wf-initial").unwrap();
        let next = CheckpointLog::resume_for_test(cwd, "wf-resumed", &state);
        next.record_step("check", Some("article_check"), "ok")
            .unwrap();
        let state = load_checkpoint(cwd, "wf-resumed").unwrap();
        let saved = state.units.get(&UnitStream::Review);
        assert_eq!(saved.len(), 2);
        let mut restored = EvidenceReview::for_template(FORMAT, false);
        let reason = replay(&mut restored, &vars, &digest, saved)
            .unwrap()
            .unwrap();
        assert!(reason.contains("缺少条件"));
        let ready = restored.ready_repair(&vars).unwrap();
        assert_eq!(live.ready_repair(&vars).unwrap(), ready);
        assert!(ready.contains("未说明释放") && !ready.contains("recap"));
        let pass = "VERDICT: PASS";
        let result = restored.assess(&vars, pass).unwrap().unwrap();
        assert_eq!(live.assess(&vars, pass).unwrap().unwrap(), result);
        assert_eq!(result.matches("未说明释放").count(), 1);
        assert!(result.contains("VERDICT: REJECT"));
        assert!(!result.contains("recap"));
        next.record_step("review", Some("article_review"), &result)
            .unwrap();
        assert!(load_checkpoint(cwd, "wf-resumed")
            .unwrap()
            .units
            .get(&UnitStream::Review)
            .is_empty());
    }

    #[test]
    fn stale_or_invalid_replay_never_supplies_a_verdict() {
        let vars = article_repair::tests::fixture();
        let digest = binding("topic", "review", FORMAT, &vars);
        let mut saved = [BatchReceipt {
            digest: digest.clone(),
            response: mixed(),
        }];
        for key in ["material", "article_draft", "article_review"] {
            let mut changed = vars.clone();
            changed.insert(key.to_string(), "changed".to_string());
            let mut state = EvidenceReview::default();
            assert!(replay(
                &mut state,
                &changed,
                &binding("topic", "review", FORMAT, &changed),
                &saved
            )
            .unwrap()
            .is_none());
            assert!(state.assess(&changed, "VERDICT: PASS").unwrap().is_none());
        }
        assert_ne!(digest, binding("other", "review", FORMAT, &vars));
        assert_ne!(digest, binding("topic", "review", "new policy", &vars));
        saved[0].response = "VERDICT: PASS".into();
        assert!(replay(&mut EvidenceReview::default(), &vars, &digest, &saved).is_err());
    }
}
