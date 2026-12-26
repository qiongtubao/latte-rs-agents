//! Rebuild from the ordered article checkpoints. No second file to commit,
//! no model-authored status and no approval based on an omitted finding.
use super::*;

#[derive(Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Open,
    Modified,
    AwaitingReview,
    Resolved,
}

#[derive(Clone, Serialize)]
struct Entry {
    id: String,
    target: String,
    reason: String,
    status: Status,
    #[serde(skip)]
    rejected_value: String,
    #[serde(skip)]
    sentence: Option<String>,
}

#[derive(Clone, Default)]
pub(in crate::code2book) struct Ledger {
    entries: Vec<Entry>,
    legacy: bool,
}

fn fingerprint(draft: &Value, target: &str) -> String {
    publication::sha256(article_repair::field(draft, target).to_string().as_bytes())
}

impl Ledger {
    pub(super) fn reasons<'a>(&'a self, field: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries.iter().filter(move |e| e.target == field).map(|e| e.reason.as_str())
    }

    // Match only the same field on the verified predecessor chain. A new
    // reason that merely quotes a shorter slice of old evidence is not new.
    pub(super) fn cited(&self, field: &str, fragment: &str) -> bool {
        self.reasons(field).any(|reason| reason.contains(fragment))
    }


    pub(in crate::code2book) fn retained<'a>(
        &self,
        lookup: impl Fn(&str) -> &'a Value,
    ) -> BTreeSet<&str> {
        self.entries.iter().filter_map(|entry| {
            let sentence = entry.sentence.as_deref()?;
            linked::retained(lookup(&entry.target), sentence).then_some(entry.target.as_str())
        }).collect()
    }

    fn observe(&mut self, draft: &Value, reviewing: bool) {
        for entry in &mut self.entries {
            entry.status = if fingerprint(draft, &entry.target) == entry.rejected_value
                || entry.sentence.as_deref().is_some_and(|s| linked::retained(article_repair::field(draft, &entry.target), s)) {
                Status::Open
            } else if reviewing {
                Status::AwaitingReview
            } else {
                Status::Modified
            };
        }
    }

    pub(in crate::code2book) fn reject(&mut self, draft: &Value, response: &str) {
        self.observe(draft, true);
        let parsed = parse(crate::controller::unannotated_output(response));
        self.legacy = parsed.is_none();
        let Some(items) = parsed else { return };
        for finding in items {
            let id = finding.id();
            let entry = Entry {
                id,
                rejected_value: fingerprint(draft, &finding.target),
                sentence: linked::sentence(draft, &finding),
                target: finding.target,
                reason: finding.reason,
                status: Status::Open,
            };
            if let Some(old) = self
                .entries
                .iter_mut()
                .find(|old| old.target == entry.target && old.reason == entry.reason)
            {
                *old = entry;
            } else {
                self.entries.push(entry);
            }
        }
    }

    pub(in crate::code2book) fn context(&self, draft: &Value, feedback: &str) -> Value {
        if self.entries.is_empty() {
            return json!(feedback);
        }
        let mut view = self.clone();
        view.observe(draft, true);
        // Keep every identity in the prompt, including findings beyond the
        // old raw-text cutoff. Only the displayed explanations are shortened.
        let budget = 2400 / view.entries.len();
        for entry in &mut view.entries {
            if entry.reason.chars().count() > budget {
                entry.reason = entry.reason.chars().take(budget).collect();
                entry.reason.push('…');
            }
        }
        let mut context = json!({"findings":view.entries});
        if self.legacy {
            context["legacy_review"] = json!(feedback);
        }
        context
    }
}

pub(crate) fn replay(steps: &[(String, Option<String>, String)]) -> Value {
    let mut state = Ledger::default();
    let mut material = None;
    let mut draft: Option<(&str, Value)> = None;
    for (_, key, raw) in steps {
        let text = crate::controller::unannotated_output(raw);
        match key.as_deref() {
            Some("material") if material != Some(text) => {
                material = Some(text);
                draft = None;
                state = Ledger::default();
            }
            Some("article_draft") => {
                if draft.as_ref().is_some_and(|(prev, _)| *prev == text) {
                    continue;
                }
                draft = decode::<Draft>(text).ok().map(|d| (text, json!(d)));
                if let Some((_, value)) = &draft {
                    state.observe(value, false);
                }
            }
            Some("article_review") => {
                let (Some(m), Some((body, value))) = (material, &draft) else {
                    continue;
                };
                if publication::require_review(text, m, body).is_ok() {
                    state.observe(value, true);
                    for entry in &mut state.entries {
                        if entry.status == Status::AwaitingReview {
                            entry.status = Status::Resolved;
                        }
                    }
                } else if crate::workflow::parse_verdict_field(text, "VERDICT", &["REJECT"]).is_ok()
                {
                    state.reject(value, text);
                }
            }
            _ => {}
        }
    }
    json!(state.entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn focus_preserves_late_findings_and_verified_predecessors_only() {
        let cwd = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let rejection = format!(
            "VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：{}\nexplanation：缺少边界条件",
            "缺少输入条件".repeat(500)
        );
        let base = article_repair::ReviewBaseline::capture(cwd.path(), &vars, &rejection, None)
            .await
            .unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["explanation"] = json!("输入为空时提前返回，不再处理对象。");
        vars.insert("article_draft".into(), draft.to_string());
        let focus = base.focus(&vars, "").unwrap();
        assert!(focus.contains("缺少边界条件"));
        assert_eq!(focus.matches("awaiting_review").count(), 2);

        let other = "VERDICT: REJECT\nTARGETS: [\"recap\"]\nrecap：小结漏掉前提";
        let next = article_repair::ReviewBaseline::capture(cwd.path(), &vars, other, Some(&base))
            .await
            .unwrap();
        draft["recap"] = json!("本例首先检查了输入是否为空。");
        vars.insert("article_draft".into(), draft.to_string());
        let focus = next.focus(&vars, "").unwrap();
        assert_eq!(focus.matches("awaiting_review").count(), 3);
        assert!(focus.contains("缺少边界条件") && focus.contains("小结漏掉前提"));
        draft["answer"] = json!("未获授权的字段变化不能复用审阅记录");
        vars.insert("article_draft".into(), draft.to_string());
        assert!(next.focus(&vars, "").is_none());
    }
}
