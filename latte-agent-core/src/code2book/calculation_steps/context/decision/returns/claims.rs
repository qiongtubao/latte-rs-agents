//! A guard proves a branch action. It cannot by itself diagnose why an
//! earlier operation failed. Bind each claim to the current decision before
//! checking it or projecting it back to the observable branch.
use super::*;
use std::ops::Range;

fn statements(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.split_inclusive(['。', '！', '；', ';', '\n'])
        .scan(0, |offset, s| {
            let at = *offset;
            *offset += s.len();
            Some((at, s))
        })
        .filter(|(_, s)| !s.contains(['？', '?', '“', '”', '「', '」', '"']))
}

impl Decision {
    // Only trim an unsupported causal bridge if the sentence already
    // contains the exact guard, flag value and consequent return. The
    // remaining text must stand alone without any inferred replacement.
    fn causal_bridge(&self, m: &Material, sentence: &str) -> Option<Range<usize>> {
        if self.predicate.return_when() || self.returned != "NULL" || !sentence.contains("第") {
            return None;
        }
        ReturnedOutput::derive(self)?;
        let chain = &self.assignment.as_ref()?.null_exit;
        let first = chain.first()?;
        let prior = first.prior_call.as_ref()?;
        if first.symbol != self.callee
            || chain.len() < 2
            || chain.iter().any(|hop| {
                hop.other_exits
                    .iter()
                    .any(|exit| !exit.value && exit.result != "NULL")
            })
        {
            return None;
        }
        let expression = self.predicate.expression(&self.flag)?.replace(' ', "");
        let plain = |s: &str| s.replace([' ', '\t', '`'], "");
        let (head, rest) = sentence.split_once(['：', ':'])?;
        let head = plain(head);
        if !["判断", "检查"]
            .iter()
            .any(|verb| head.ends_with(&format!("第{}行{verb}{expression}", self.guard_line)))
        {
            return None;
        }
        let (claim, action) = rest.split_once(['，', ','])?;
        let action = plain(action);
        let action = action.trim_end_matches(['。', '！', '；', ';', '\n']);
        let action = action
            .strip_prefix("于是")
            .or_else(|| action.strip_prefix("因此"))
            .unwrap_or(action);
        let action = action.strip_prefix(&format!("第{}行", self.return_line))?;
        let action = action.strip_prefix("提前").unwrap_or(action);
        if !matches!(action, "returnNULL" | "返回NULL") {
            return None;
        }
        let (antecedent, conclusion) = claim.split_once("说明")?;
        if !matches!(
            plain(antecedent).as_str(),
            "这个条件成立（即标志为false）" | "条件成立" | "该条件成立" | "这个条件成立"
        ) {
            return None;
        }
        // An explicit assertion of failure about a named participant,
        // never a possibility, negated inference or a further condition.
        let conclusion = plain(conclusion);
        let end = conclusion.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
        let (subject, assertion) = conclusion.split_at(end);
        if subject.is_empty()
            || !(subject == prior.symbol
                || identifier_facts::has_input(m, &self.callee, self.call_line, subject)
                    && prior
                        .symbol
                        .strip_prefix(subject)
                        .is_some_and(|tail| tail.starts_with('_')))
            || !(matches!(assertion, "失败" | "未成功") || assertion.starts_with("没能"))
            || assertion.contains(['，', ',', '：', ':', '（', '('])
        {
            return None;
        }
        let start = sentence.len() - rest.len() + antecedent.len();
        Some(start..sentence.len() - rest.len() + claim.len())
    }
}

pub(in crate::code2book::calculation_steps::context::decision) fn conflict(
    m: &Material,
    d: &Decision,
    text: &str,
) -> Option<String> {
    for (_, sentence) in statements(text) {
        if !sentence.contains(&d.flag) {
            continue;
        }
        let plain = sentence.replace([' ', '\t', '`'], "");
        // Unlike the bound exercise, prose may describe a different
        // comparison on the same variable. Require a guard or exit anchor.
        if (plain.contains(&format!("第{}行", d.guard_line))
            || plain.contains(&format!("第{}行", d.return_line)))
            && !plain.contains("并非")
            && !plain.contains("不是")
        {
            if let Some(reason) = d.case_error(&plain) {
                return Some(reason);
            }
        }
        if d.causal_bridge(m, sentence).is_some() {
            return Some(format!(
                "第 {} 行的 {} 只能确定是否执行第 {} 行的返回语句，不能据此判定先前操作失败。",
                d.guard_line, d.flag, d.return_line
            ));
        }
    }
    None
}

pub(in crate::code2book) fn trim_unproven_cause(m: &Material, text: &mut String) -> bool {
    let Some(d) = selected(m) else { return false };
    let edits = statements(text)
        .filter_map(|(offset, s)| {
            let range = d.causal_bridge(m, s)?;
            Some(offset + range.start..offset + range.end)
        })
        .collect::<Vec<_>>();
    if edits.is_empty() {
        return false;
    }
    for range in edits.into_iter().rev() {
        text.replace_range(range, "");
    }
    true
}
