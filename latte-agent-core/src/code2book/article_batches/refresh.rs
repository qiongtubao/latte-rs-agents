//! Reuse text, never an approval, when a refined call trace only removes
//! impossible exits. Reconstruct the old inputs instead of weakening the
//! signatures used by normal publication and recovery.
use super::*;

mod facts;

// Keep the field identity. A receipt can contain the same citation in
// several fields, and a patch must not move it to a different one.
#[derive(Debug, Default)]
pub(in crate::code2book) struct RetiredLines(BTreeSet<u64>);

impl RetiredLines {
    fn references(&self, text: &str) -> Option<BTreeSet<u64>> {
        static ROWS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"第\s*([0-9]+)(?:\s*[-–—~至]\s*([0-9]+))?\s*行").unwrap()
        });
        let mut hits = BTreeSet::new();
        let ambiguous = |part: &str| {
            part.split(|c: char| !c.is_ascii_digit())
                .any(|n| n.parse::<u64>().is_ok_and(|n| self.0.contains(&n)))
        };
        let mut offset = 0;
        for c in ROWS.captures_iter(text) {
            let span = c.get(0)?;
            if ambiguous(&text[offset..span.start()]) {
                return None;
            }
            let start = c[1].parse::<u64>().ok()?;
            let end = c
                .get(2)
                .map(|v| v.as_str().parse::<u64>())
                .transpose()
                .ok()?
                .unwrap_or(start);
            if start > end {
                return None;
            }
            hits.extend(self.0.range(start..=end).copied());
            offset = span.end();
        }
        (!ambiguous(&text[offset..])).then_some(hits)
    }

    pub(in crate::code2book) fn reason(&self, text: &str) -> Option<String> {
        let hits = self.references(text)?;
        (!hits.is_empty()).then(|| Self::message(&hits))
    }

    fn message(hits: &BTreeSet<u64>) -> String {
        format!(
            "当前调用路径不再包含源码行 {}，请依据最新证据修正引用及对应结论",
            json!(hits)
        )
    }

    pub(in crate::code2book) fn check(
        &self,
        draft: &Draft,
    ) -> Option<Result<(), article_repair::Failure>> {
        if self.0.is_empty() {
            return Some(Ok(()));
        }
        let mut failures = article_repair::Failure::default();
        let mut inspect = |key: &str, text: &str| {
            let hits = self.references(text)?;
            if !hits.is_empty() {
                failures.add(key, Self::message(&hits));
            }
            Some(())
        };
        let fields = json!(draft);
        for (key, value) in fields.as_object()? {
            if let Some(text) = value.as_str() {
                inspect(key, text)?;
            } else {
                for (leaf, text) in value.as_object()? {
                    inspect(&format!("{key}.{leaf}"), text.as_str()?)?;
                }
            }
        }
        Some(failures.finish())
    }
}

// The handwritten-note prompt contains the pinned excerpt, declaration,
// question and selected evidence. Derived traces and callee locals are
// consumed by the engine, but not shown to this writer. Replay the old
// notes digest with ONLY those sealed projections switched back.
pub(super) fn previous_notes(
    payload: &Value,
    step: &crate::workflow::WorkflowStepDef,
    draft: &Draft,
    blocks: &Value,
) -> Option<Material> {
    if blocks.get("review_sources").is_some() || !blocks["paragraphs"]["entries"].is_object() {
        return None;
    }
    let mut previous = payload.clone();
    for key in ["calculation_steps", "callee_locals"] {
        if let Some(value) = blocks.get(key) {
            previous[key] = value.clone();
        } else {
            previous.as_object_mut()?.remove(key);
        }
    }
    if previous == *payload
        || note_evidence(&previous) != note_evidence(payload)
        || signatures(&previous, draft, step).ok()?["notes"] != blocks["notes"]
    {
        return None;
    }
    serde_json::from_value(previous).ok()
}

// Only the new contrast may differ. Authenticate the old text against
// its exact inputs and re-review the result without importing a verdict.
pub(super) fn branch_exercise(
    receipt: &Value,
    payload: &Value,
    step: &crate::workflow::WorkflowStepDef,
    draft: &Draft,
    m: &Material,
) -> Option<migration::Seed> {
    let (question, answer) = m.branch_prediction.as_ref()?.exercise()?;
    let blocks = &receipt["_blocks"];
    if m.experiment.is_some()
        || blocks.get("review_sources").is_some()
        || !blocks["paragraphs"]["entries"].is_object()
        || !publication::verified_blocks(receipt).ok()?
    {
        return None;
    }
    let mut previous = payload.clone();
    previous["branch_prediction"].as_object_mut()?.remove("contrast")?;
    let old: Material = serde_json::from_value(previous.clone()).ok()?;
    if signatures(&previous, draft, step).ok()?["framing"] != blocks["framing"]
        || receipt["_approval_sha256"] != publication::approval(&old, draft).ok()?
    {
        return None;
    }
    article_blocks::check_receipts(receipt, draft, &old).ok()?;
    let mut next = draft.clone();
    next.self_check = question;
    next.answer = answer;
    article_contract::check_submission(&next, m).ok()?;
    Some(migration::Seed::Draft(compact(&next).ok()?))
}

pub(super) fn candidate(
    receipt: &Value,
    payload: &Value,
    step: &crate::workflow::WorkflowStepDef,
    draft: &Draft,
    loaded: &str,
    m: &Material,
) -> Option<migration::Seed> {
    let blocks = &receipt["_blocks"];
    if blocks.get("review_sources").is_some()
        || m.experiment.is_some()
        || !blocks["paragraphs"]["entries"].is_object()
    {
        return None;
    }
    let delta = facts::Delta::between(blocks, payload)?;
    let removed = delta.lines(draft)?;
    // A bare row number shared with the main excerpt or another
    // supporting window does not identify a retired exit uniquely.
    if removed.iter().any(|&row| {
        let line = row as usize;
        (m.start_line..m.start_line.saturating_add(m.code.len())).contains(&line)
            || m.supporting_evidence
                .iter()
                .any(|e| (e.source.start..=e.source.end).contains(&line))
    }) {
        return None;
    }
    let mut original = payload.clone();
    for key in ["calculation_steps", "callee_locals"] {
        if let Some(value) = blocks.get(key) {
            original[key] = value.clone();
        }
    }
    let old: Material = serde_json::from_value(original.clone()).ok()?;
    if !publication::same_policy_inputs(receipt, payload, &old, m)?
        || signatures(&original, draft, step).ok()?["framing"] != blocks["framing"]
        || receipt["_approval_sha256"] != publication::approval(&old, draft).ok()?
    {
        return None;
    }
    article_blocks::check_receipts(receipt, draft, &old).ok()?;
    let mut next = draft.clone();
    GeneratedTerms::bind(m, &mut next.terms);
    for (&line, note) in &mut next.notes {
        let prior = derived_note(&old, line);
        let fresh = derived_note(m, line);
        if prior != fresh {
            if prior.as_ref() != Some(note) {
                return None;
            }
            *note = fresh?;
        }
    }
    delta.reduce_alternatives(&mut next.explanation);
    identifier_facts::correct_source_citations(m, &mut next.explanation);
    let retired = RetiredLines(removed);
    article_contract::check_submission(&next, m).ok()?;
    if let Err(failure) = retired.check(&next)? {
        let mut patch = failure.published_repair(loaded, &next)?;
        patch.0.bind_retired(retired);
        return Some(migration::Seed::Repair(Box::new(patch)));
    }
    Some(migration::Seed::Draft(compact(&next).ok()?))
}

// The writer now owns some formerly authored rows. Replay the exact former
// field inventory; reuse the text only, and require a new review and seal.
pub(super) fn generated_notes(
    receipt: &Value,
    payload: &Value,
    step: &crate::workflow::WorkflowStepDef,
    draft: &Draft,
    m: &Material,
) -> Option<migration::Seed> {
    let plan = note_plan(m);
    let blocks = &receipt["_blocks"];
    if (plan.callback_lines.is_empty() && plan.variadic_lines.is_empty())
        || m.experiment.is_some()
        || blocks.get("review_sources").is_some()
        || !blocks["paragraphs"]["entries"].is_object()
        || !publication::verified_blocks(receipt).ok()?
        || receipt["_approval_sha256"] != publication::approval(m, draft).ok()?
    {
        return None;
    }
    let inventory = &payload["article_contract"]["read_only_note_lines"];
    if inventory != &json!(plan.fixed.keys().collect::<Vec<_>>()) {
        return None;
    }
    article_blocks::check_receipts(receipt, draft, m).ok()?;
    // Walk backward through known releases. Match the sealed signature
    // before replacing only the rows introduced since that release.
    let mut added = BTreeSet::new();
    for group in [&plan.variadic_lines, &plan.callback_lines] {
        if group.is_empty() {
            continue;
        }
        added.extend(group.iter().copied());
        let mut previous = payload.clone();
        let contract = previous["article_contract"].as_object_mut()?;
        let old: Vec<_> = plan.fixed.keys().filter(|n| !added.contains(*n)).collect();
        if old.is_empty() {
            contract.remove("read_only_note_lines");
        } else {
            contract.insert("read_only_note_lines".into(), json!(old));
        }
        if signatures(&previous, draft, step).ok()?["framing"] != blocks["framing"] {
            continue;
        }
        let mut next = draft.clone();
        for line in &added {
            *next.notes.get_mut(line)? = plan.fixed.get(line)?.clone();
        }
        article_contract::check_submission(&next, m).ok()?;
        return Some(migration::Seed::Draft(compact(&next).ok()?));
    }
    None
}
