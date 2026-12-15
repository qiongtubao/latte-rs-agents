//! Adapter between a book review receipt and the workflow item ledger.
use super::*;
use crate::workflow::review::{Ledger, Status, Versions};

pub(crate) struct ReviewRound {
    ledger: Ledger,
    base: Vec<u8>,
    pub(crate) targets: Vec<String>,
}

fn versions(outline: &Outline) -> Result<Versions, String> {
    let mut versions = Versions::default();
    for article in outline_articles(outline) {
        versions.add(
            &article.key,
            compact(article)?.as_bytes(),
            article
                .after
                .iter()
                .chain(article.write_after.iter().flatten()),
        )?;
    }
    Ok(versions)
}

impl ReviewRound {
    pub(crate) fn new(draft: &str, prior: Option<&str>) -> Result<Self, String> {
        let outline: Outline = decode(draft)?;
        let base = outline_version(draft);
        let metadata: Value = decode(draft)?;
        let revised = revised_articles(draft);
        let prior = prior.and_then(parse_record);
        // Only a bound supplement or an engine-produced nonstructural patch
        // can inherit decisions. Legacy receipts have no per-item approvals.
        let previous = prior
            .as_ref()
            .filter(|r| {
                (r.needs_evidence() && r.base == base)
                    || (!r.approved
                        && !r.needs_evidence()
                        && metadata[REVIEW_PARENT] == json!(r.base)
                        && revised.is_some()
                        && revised == r.articles)
            })
            .and_then(|r| r.ledger.as_ref());
        let ledger = versions(&outline)?.ledger(previous)?;
        let targets = ledger.open();
        if targets.is_empty() {
            return Err("当前审阅范围为空".into());
        }
        Ok(Self {
            ledger,
            targets,
            base,
        })
    }

    pub(crate) fn focus(&self) -> String {
        let keys = self.targets.join(", ");
        format!("复审文章 {keys}。这是本轮全部待审 key。逐篇核对先修文章和写作依赖变化后，本篇承诺与衔接是否仍成立。请逐篇核对，在 approved_articles 数组逐一列出本轮明确通过的 key，不得同时要求同一篇修订或补证。pass 必须覆盖本轮全部 key。未列入任何结论的文章仍待审。若需改变书名、目标或先修结构，请用 revise 并将 scope 设为 all。若 $supplement_unresolved 中有误提或与当前承诺无关的项，可在 pass 或 need_evidence 中另加 withdraw 数组，每项填 article、symbol 和 reason。仍需证明的承诺不得撤销。")
    }

    pub(crate) fn bind(&self, raw: &str, draft: &str) -> Result<String, String> {
        if self.base != outline_version(draft) {
            return Err("审阅期间草稿已变化，请重新核对".into());
        }
        let (mut review, approved) = parse_review(raw, draft, Some(&self.targets))?;
        let (status, blocked) = if review.approved {
            (Status::Approved, BTreeSet::new())
        } else if review.needs_evidence() {
            (
                Status::NeedsEvidence,
                review.requests.iter().map(|r| r.article.as_str()).collect(),
            )
        } else {
            (
                Status::NeedsRevision,
                review
                    .articles
                    .as_ref()
                    .unwrap_or(&self.targets)
                    .iter()
                    .map(String::as_str)
                    .collect(),
            )
        };
        let decisions = approved
            .iter()
            .map(|id| (id.as_str(), Status::Approved))
            .chain(blocked.into_iter().map(|id| (id, status)));
        review.ledger = Some(self.ledger.decide(decisions, review.approved).map_err(|why|
            format!("{why}。请用 approved_articles 逐一列出本轮通过的 key，仍有问题时提交修订或补证请求"))?);
        render_review(&review)
    }
}

pub(super) fn parse_record(raw: &str) -> Option<OutlineReview> {
    serde_json::from_str(raw.lines().last()?.strip_prefix(REVIEW_RECORD)?).ok()
}

pub(super) fn require_complete(outline: &Outline, review: &OutlineReview) -> Result<(), String> {
    let ledger = review
        .ledger
        .as_ref()
        .ok_or("缺少逐篇审阅记录，请重新审阅大纲")?;
    let current = versions(outline)?.ledger(Some(ledger))?;
    if !review.approved || current != *ledger || !current.open().is_empty() {
        return Err("大纲仍有未通过、内容已变化或范围不匹配的审阅项".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> Value {
        let articles = (0..12)
            .map(|i| {
                json!({
                    "key":format!("page-{i}"),"title":"文章","question":"观察什么",
                    "source":{"path":"src/a.rs","symbol":"entry","start":1,"end":2}
                })
            })
            .collect::<Vec<_>>();
        json!({"title":"测试","promise":"目标","parts":[{"title":"开始","goal":"说明",
            "chapters":[{"key":"sample","title":"章","goal":"阅读","articles":articles}]}]})
    }

    fn pass(ids: &[String]) -> String {
        json!({"status":"pass","approved_articles":ids,"reason":"已核对"}).to_string()
    }

    #[test]
    fn supplement_does_not_grant_the_other_eleven_approvals() {
        let text = draft().to_string();
        let first = ReviewRound::new(&text, None).unwrap();
        let request = json!({"status":"need_evidence","reason":"核实调用点",
            "requests":[{"article":"page-0","symbol":"entry"}]});
        let receipt = first.bind(&request.to_string(), &text).unwrap();
        let next = ReviewRound::new(&text, Some(&receipt)).unwrap();
        assert_eq!(next.targets.len(), 12);
        assert!(next
            .bind(&pass(&["page-0".into()]), &text)
            .unwrap_err()
            .contains("page-11"));
        assert!(next.bind("VERDICT: PASS", &text).is_err());
        let mut partial = request;
        partial["approved_articles"] = json!(first.targets);
        assert!(first.bind(&partial.to_string(), &text).is_err());
        partial["approved_articles"] = json!(&first.targets[1..]);
        let receipt = first.bind(&partial.to_string(), &text).unwrap();
        let pending = json!({"$supplement_version":outline_version(&text),
            "$supplement_unresolved":{"page-1":["entry"]}});
        assert!(
            validate_outline_approval_evidence(&text, &receipt, Some(&pending.to_string()))
                .is_err()
        );
        let last = ReviewRound::new(&text, Some(&receipt)).unwrap();
        assert_eq!(last.targets, ["page-0"]);
        assert!(last.bind(&pass(&first.targets), &text).is_err());
        let approved = last.bind(&pass(&last.targets), &text).unwrap();
        let mut result = outline_review_for(&text, &approved).unwrap();
        let outline = decode(&text).unwrap();
        require_complete(&outline, &result).unwrap();
        result.ledger = None;
        assert!(require_complete(&outline, &result).is_err());
        let mut old = parse_record(&receipt).unwrap();
        old.ledger = None;
        assert_eq!(
            ReviewRound::new(&text, Some(&render_review(&old).unwrap()))
                .unwrap()
                .targets
                .len(),
            12
        );
    }

    #[test]
    fn upstream_patch_reopens_only_transitive_read_and_write_dependents() {
        let mut value = draft();
        let articles = &mut value["parts"][0]["chapters"][0]["articles"];
        articles[1]["after"] = json!(["page-0"]);
        articles[1]["write_after"] = json!([]);
        articles[2]["write_after"] = json!(["page-0"]);
        articles[3]["after"] = json!(["page-2"]);
        articles[3]["write_after"] = json!(["page-1"]);
        articles[5]["after"] = json!(["page-4"]);
        let text = value.to_string();
        let first = ReviewRound::new(&text, None).unwrap();
        let receipt = first
            .bind(
                &json!({
                    "status":"revise","reason":"修订目标","scope":["page-0"],
                    "approved_articles": &first.targets[1..]
                })
                .to_string(),
                &text,
            )
            .unwrap();
        value[REVISED_ARTICLES] = json!(["page-0"]);
        value[REVIEW_PARENT] = json!(outline_version(&text));
        value["parts"][0]["chapters"][0]["articles"][0]["question"] = json!("新问题");
        let revised = value.to_string();
        let round = ReviewRound::new(&revised, Some(&receipt)).unwrap();
        assert_eq!(round.targets, ["page-0", "page-1", "page-2", "page-3"]);
        assert!(round.bind(&pass(&["page-0".into()]), &revised).is_err());
        let approved = round.bind(&pass(&round.targets), &revised).unwrap();
        let review = parse_record(&approved).unwrap();
        assert!(review.complete_for(&revised));
        let stale = parse_record(&first.bind(&pass(&first.targets), &text).unwrap()).unwrap();
        assert!(require_complete(&decode(&revised).unwrap(), &stale).is_err());
    }

    #[test]
    fn smaller_patch_without_approvals_does_not_reset_retry_count() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0", "page-1", "page-2"]);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut reply = json!({"status":"revise","reason":"修订目标","scope":["page-0"]});
        let incomplete = round.bind(&reply.to_string(), &text).unwrap();
        assert!(!review_narrowed(&text, &incomplete));
        reply["approved_articles"] = json!(&round.targets[1..]);
        let narrowed = round.bind(&reply.to_string(), &text).unwrap();
        assert!(review_narrowed(&text, &narrowed));
    }

    #[test]
    fn scoped_patch_retains_only_explicit_unchanged_approvals() {
        let mut value = draft();
        let text = value.to_string();
        let first = ReviewRound::new(&text, None).unwrap();
        let rejection = json!({"status":"revise","reason":"修订目标","scope":["page-0"],
            "approved_articles":["page-1","page-2"]});
        let record = first.bind(&rejection.to_string(), &text).unwrap();
        value[REVISED_ARTICLES] = json!(["page-0"]);
        value[REVIEW_PARENT] = json!(outline_version(&text));
        value["parts"][0]["chapters"][0]["articles"][0]["title"] = json!("更新后的文章");
        let revised = value.to_string();
        let next = ReviewRound::new(&revised, Some(&record)).unwrap();
        assert_eq!(next.targets.len(), 10);
        assert!(next.targets.contains(&"page-0".into()));
        assert!(next.bind(&pass(&next.targets), &text).is_err());
        value["parts"][0]["chapters"][0]["articles"][1]["title"] = json!("另一项发生变化");
        let altered = ReviewRound::new(&value.to_string(), Some(&record)).unwrap();
        assert_eq!(altered.targets.len(), 11);
        value[REVIEW_PARENT] = json!([]);
        assert_eq!(
            ReviewRound::new(&value.to_string(), Some(&record))
                .unwrap()
                .targets
                .len(),
            12
        );
    }
}
