//! Reuse text, never an approval, when a refined call trace only removes
//! impossible exits. Reconstruct the old inputs instead of weakening the
//! signatures used by normal publication and recovery.
use super::*;

fn removed_lines(previous: &Value, current: &Value) -> Option<BTreeSet<u64>> {
    let mut projected = previous.clone();
    let mut removed = BTreeSet::new();
    let chain = "/0/definition/decisions/0/assignment/null_exit";
    let old = projected.pointer_mut(chain)?.as_array_mut()?;
    let new = current.pointer(chain)?.as_array()?;
    for (before, after) in old.iter_mut().zip(new) {
        if before == after {
            continue;
        }
        let exits = before.get("other_exits")?.as_array()?;
        let kept = after.get("other_exits")?.as_array()?;
        let mut next = kept.iter().peekable();
        for exit in exits {
            if next.peek() == Some(&exit) {
                next.next();
            } else {
                removed.insert(exit.get("line")?.as_u64()?);
                removed.insert(exit.get("returned")?.as_u64()?);
            }
        }
        if next.next().is_some() {
            return None;
        }
        before["other_exits"] = Value::Array(kept.clone());
    }
    (!removed.is_empty() && projected == *current).then_some(removed)
}

pub(super) fn candidate(
    receipt: &Value,
    payload: &Value,
    step: &crate::workflow::WorkflowStepDef,
    draft: &Draft,
    m: &Material,
) -> Option<migration::Seed> {
    let blocks = &receipt["_blocks"];
    if blocks.get("review_sources").is_some()
        || m.experiment.is_some()
        || !blocks["paragraphs"]["entries"].is_object()
    {
        return None;
    }
    let previous = blocks.get("calculation_steps")?;
    let removed = removed_lines(previous, payload.get("calculation_steps")?)?;
    let mut original = payload.clone();
    original["calculation_steps"] = previous.clone();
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
    // A reference to a removed row in authored text needs a writer.
    // Even an ambiguous number is a cache miss, not permission to erase it.
    let text = compact(&next).ok()?;
    if text
        .split(|c: char| !c.is_ascii_digit())
        .any(|n| n.parse::<u64>().is_ok_and(|n| removed.contains(&n)))
    {
        return None;
    }
    identifier_facts::correct_source_citations(m, &mut next.explanation);
    article_contract::check_submission(&next, m).ok()?;
    Some(migration::Seed::Draft(compact(&next).ok()?))
}
