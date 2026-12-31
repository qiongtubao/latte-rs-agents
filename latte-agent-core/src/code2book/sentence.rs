//! An edit is anchored to the immutable draft. The model never supplies
//! offsets, hashes or the unchanged parts of the explanation.
use super::*;
use std::ops::Range;

#[derive(Clone, Debug)]
pub(super) struct Edit {
    range: Range<usize>,
    pub reason: String,
}

pub(super) fn ranges(text: &str) -> Option<Vec<Range<usize>>> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut closing = Vec::new();
    for (i, c) in text.char_indices() {
        match c {
            '“' => closing.push('”'),
            '「' => closing.push('」'),
            '（' => closing.push('）'),
            '”' | '」' | '）' if closing.pop() != Some(c) => return None,
            '。' | '？' | '！' if closing.is_empty() => {
                let end = i + c.len_utf8();
                result.push(start..end);
                start = end;
            }
            _ => {}
        }
    }
    if !closing.is_empty() || !text[start..].trim().is_empty() || result.len() > 64 {
        return None;
    }
    Some(result)
}

// A verified review owns positions in one immutable paragraph. Findings
// about the same sentence share a slot. Gaps follow in receipt order.
#[derive(Clone)]
pub(super) struct Plan {
    before: String,
    edits: BTreeMap<usize, Edit>,
}

impl Plan {
    /// Audit IDs are ordinals in this exact draft, even for repeated prose.
    pub fn numbered<'a>(
        text: &str,
        findings: impl Iterator<Item = (usize, &'a str)>,
    ) -> Option<Self> {
        let spans = ranges(text)?;
        let mut edits = BTreeMap::new();
        for (id, reason) in findings {
            let span = spans.get(id.checked_sub(1)?)?;
            let start = span.end - text[span.clone()].trim_start().len();
            let edit = Edit {
                range: start..span.end,
                reason: reason.into(),
            };
            if edits.insert(id, edit).is_some() {
                return None;
            }
        }
        (!edits.is_empty()).then(|| Self {
            before: text.into(),
            edits,
        })
    }

    pub fn targets(&self) -> impl Iterator<Item = (usize, &str, &str)> {
        self.edits
            .iter()
            .map(|(id, edit)| (*id, &self.before[edit.range.clone()], edit.reason.as_str()))
    }

    pub fn verified<'a>(text: &str, reasons: impl Iterator<Item = &'a str>) -> Option<Self> {
        let spans = ranges(text)?;
        let mut edits = BTreeMap::<usize, Edit>::new();
        let mut next = spans.len();
        for reason in reasons {
            let edit = Edit::verified(text, reason, &spans)?;
            let index = if edit.range.is_empty() {
                next += 1;
                if next > 64 {
                    return None;
                }
                next
            } else {
                spans.iter().position(|r| r.end == edit.range.end)? + 1
            };
            edits
                .entry(index)
                .and_modify(|old| {
                    old.reason.push('\n');
                    old.reason.push_str(reason);
                })
                .or_insert(edit);
        }
        (!edits.is_empty()).then(|| Self {
            before: text.into(),
            edits,
        })
    }

    pub fn single(&self) -> Option<Edit> {
        (self.edits.len() == 1).then(|| self.edits.values().next().unwrap().clone())
    }

    pub fn multiple(&self) -> bool {
        self.edits.len() > 1
    }

    pub fn context(&self) -> Value {
        let mut value = json!({});
        for (index, edit) in &self.edits {
            value[format!("s{index}")] = edit.context(&self.before);
        }
        value
    }

    pub fn template(&self) -> Value {
        let mut value = json!({});
        for index in self.edits.keys() {
            value[format!("s{index}")] = json!("修订后的一句。");
        }
        value
    }

    pub fn apply(&self, values: &Value) -> Result<String, (Option<usize>, String)> {
        let Some(map) = values.as_object().filter(|v| v.len() == self.edits.len()) else {
            return Err((
                None,
                "请按给定的句子编号逐项提交，不要遗漏或增加编号".into(),
            ));
        };
        if self
            .edits
            .keys()
            .any(|i| !map.contains_key(&format!("s{i}")))
        {
            return Err((None, "句子编号与本次修订范围不匹配".into()));
        }
        let key = article_findings::ledger::sentence_key;
        let mut seen: BTreeSet<_> = ranges(&self.before)
            .unwrap()
            .into_iter()
            .map(|r| key(&self.before[r]))
            .collect();
        let mut result = self.before.clone();
        // Reverse order keeps every original byte offset valid, including
        // repeated insertions at the end of the paragraph.
        for (index, edit) in self.edits.iter().rev() {
            let text = map
                .get(&format!("s{index}"))
                .and_then(Value::as_str)
                .ok_or_else(|| (Some(*index), format!("缺少 s{index} 的修订句")))?;
            edit.validate(&self.before, text.trim())
                .map_err(|why| (Some(*index), format!("s{index}：{why}")))?;
            if !seen.insert(key(text.trim())) {
                return Err((Some(*index), format!("s{index} 重复已有句子")));
            }
            result.replace_range(edit.range.clone(), text.trim());
        }
        Ok(result)
    }

    // Extract by ordinal, then reconstruct exactly. Searching for neighbouring
    // text would silently accept edits when two sentences are identical.
    pub fn recover(&self, current: &str) -> Option<Value> {
        let spans = ranges(current)?;
        let mut values = json!({});
        for index in self.edits.keys() {
            values[format!("s{index}")] = json!(current[spans.get(index - 1)?.clone()].trim());
        }
        (self.apply(&values).ok()? == current).then_some(values)
    }
}

impl Edit {
    // The ledger has verified the evidence and uniqueness of the quote.
    // Missing information has no rejected sentence, so use an empty range.
    fn verified(text: &str, reason: &str, spans: &[Range<usize>]) -> Option<Self> {
        let range = if reason.starts_with("[GAP]") {
            if spans.is_empty() || spans.len() >= 64 {
                return None;
            }
            text.len()..text.len()
        } else {
            let (quote, _) = reason.strip_prefix("[FACT]「")?.split_once("」「")?;
            if spans.len() < 2 || text.find(quote) != text.rfind(quote) {
                return None;
            }
            let r = spans.iter().find(|r| text[(*r).clone()].contains(quote))?;
            let start = r.end - text[r.clone()].trim_start().len();
            start..r.end
        };
        Some(Self {
            range,
            reason: reason.into(),
        })
    }

    pub fn instruction(&self) -> &'static str {
        if self.range.is_empty() {
            "explanation 的 value 只提交补充的一句中文，包含句末标点。原段由引擎保留。"
        } else {
            "explanation 的 value 只提交替换原句的一句中文，包含句末标点。前后文由引擎保留。"
        }
    }

    pub fn example_scope(m: &Material, input: &str, result: &str, text: &str) -> Option<Self> {
        let spans = ranges(text)?;
        if spans.len() < 2 {
            return None;
        }
        let mut conflicts = spans.into_iter().filter_map(|range| {
            let reason =
                calculation_steps::context::scope_conflict(m, input, result, &text[range.clone()])?;
            let start = range.end - text[range.clone()].trim_start().len();
            Some(Self {
                range: start..range.end,
                reason,
            })
        });
        let edit = conflicts.next()?;
        conflicts.next().is_none().then_some(edit)
    }

    // A suggestion can also quote proposed wording. Only verbatim anchors
    // in the accepted explanation count, and they must agree on one span.
    pub fn advisory(text: &str, suggestion: &str) -> Option<Self> {
        let spans = ranges(text)?;
        if spans.len() < 2 {
            return None;
        }
        let mut selected = None;
        let mut rest = suggestion;
        while let Some((_, tail)) = rest.split_once(['"', '“', '「']) {
            let open = rest[..rest.len() - tail.len()].chars().next_back()?;
            let close = match open {
                '“' => '”',
                '「' => '」',
                _ => '"',
            };
            let (quote, next) = tail.split_once(close)?;
            rest = next;
            if quote.trim().chars().filter(|c| c.is_alphanumeric()).count() < 4
                || !text.contains(quote)
            {
                continue;
            }
            if text.find(quote) != text.rfind(quote) {
                return None;
            }
            let span = spans.iter().find(|r| text[(*r).clone()].contains(quote))?;
            if selected.is_some_and(|prior| prior != span) {
                return None;
            }
            selected = Some(span);
        }
        let range = selected?;
        let start = range.end - text[range.clone()].trim_start().len();
        Some(Self {
            range: start..range.end,
            reason: suggestion.to_owned(),
        })
    }

    pub fn unique_failure(text: &str, check: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let spans = ranges(text)?;
        if spans.len() < 2 {
            return None;
        }
        let mut failed = spans.into_iter().filter_map(|range| {
            let sentence = &text[range.clone()];
            let reason = check(sentence)?;
            let start = range.end - sentence.trim_start().len();
            Some(Self {
                range: start..range.end,
                reason,
            })
        });
        let first = failed.next()?;
        failed.next().is_none().then_some(first)
    }

    pub fn locate(m: &Material, text: &str, feedback: Option<&str>) -> Option<Self> {
        let spans = ranges(text)?;
        if spans.len() < 2 {
            return None;
        }
        let (range, reason) = if let Some(reason) = article_contract::prose_error(m, text) {
            let mut failed = spans
                .into_iter()
                .filter_map(|r| article_contract::prose_error(m, &text[r.clone()]).map(|e| (r, e)));
            let (r, why) = failed.next()?;
            if why != reason || failed.next().is_some() {
                return None;
            }
            (r, reason)
        } else {
            // A single, addressed finding with a unique verbatim opening
            // quotation. No fuzzy matching or choice between repeated text.
            let reason = article_findings::explanation_reason(feedback?)?;
            let (prefix, rest) = reason.split_once('“')?;
            if !matches!(
                prefix.trim(),
                "" | "原文" | "原文说" | "原文写" | "原文：" | "原文称" | "正文"
            ) {
                return None;
            }
            let (quote, tail) = rest.split_once('”')?;
            if quote.chars().count() < 8
                || tail.contains('“')
                || text.find(quote) != text.rfind(quote)
            {
                return None;
            }
            let r = spans
                .into_iter()
                .find(|r| text[r.clone()].contains(quote))?;
            (r, reason)
        };
        let start = range.end - text[range.clone()].trim_start().len();
        Some(Self {
            range: start..range.end,
            reason,
        })
    }

    pub fn context(&self, text: &str) -> Value {
        let before = &text[..self.range.start];
        let start = before.char_indices().rev().nth(119).map_or(0, |(i, _)| i);
        json!({"before": &before[start..], "sentence":&text[self.range.clone()],
            "after":text[self.range.end..].chars().take(120).collect::<String>(), "reason":self.reason})
    }

    // Checkpoints contain the assembled paragraph. Recover the exact
    // replacement without searching for a potentially repeated substring.
    pub fn replacement<'a>(&self, before: &str, current: &'a str) -> Option<&'a str> {
        current
            .strip_prefix(&before[..self.range.start])?
            .strip_suffix(&before[self.range.end..])
    }

    // On rework the original quote may be gone. The unchanged prefix and
    // suffix still delimit the only sentence the user chose to edit.
    pub fn rebase(mut self, before: &str, current: &str) -> Option<Self> {
        let replacement = self.replacement(before, current)?;
        if before != current && self.apply(before, replacement).ok()? != current {
            return None;
        }
        self.range.end = self.range.start + replacement.len();
        Some(self)
    }

    fn validate(&self, text: &str, replacement: &str) -> Result<(), String> {
        if replacement == text[self.range.clone()].trim()
            || !replacement.chars().any(char::is_alphanumeric)
            || !ranges(replacement).is_some_and(|r| r.len() == 1)
            || text[..self.range.start].contains(replacement)
            || text[self.range.end..].contains(replacement)
        {
            return Err(
                "仅提交一条修改后的完整中文句子，包含句末标点，不能重复原句或其他句子".into(),
            );
        }
        Ok(())
    }

    pub fn apply(&self, text: &str, replacement: &str) -> Result<String, String> {
        let replacement = replacement.trim();
        self.validate(text, replacement)?;
        let mut result = text.to_owned();
        result.replace_range(self.range.clone(), replacement);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbered_repairs_are_atomic_even_with_identical_sentences() {
        let before = "重复的句子。  重复的句子。保留这一句。待改句。";
        let plan = Plan::numbered(before, [(2, "重复"), (4, "错误")].into_iter()).unwrap();
        let edits = json!({"s2":"第二句已修订。", "s4":"末句已修订。"});
        let after = plan.apply(&edits).unwrap();
        assert_eq!(
            after,
            "重复的句子。  第二句已修订。保留这一句。末句已修订。"
        );
        assert_eq!(plan.recover(&after), Some(edits));
        assert!(plan.apply(&json!({"s2":"第二句已修订。"})).is_err());
        assert!(Plan::numbered(before, [(2, "重复"), (2, "重复")].into_iter()).is_none());
        assert!(Plan::numbered(before, [(5, "越界")].into_iter()).is_none());
    }

    #[test]
    fn prose_fact_repair_keeps_other_sentences_and_replays_assembled_fields() {
        for target in ["example_reason", "example_result", "recap"] {
            let mut vars = article_repair::tests::fixture();
            let m: Value = decode(&vars["material"]).unwrap();
            let mut draft: Value = decode(&vars["article_draft"]).unwrap();
            draft[target] = json!("先检查输入。这里总是会释放对象。然后结束。");
            vars.insert("article_draft".into(), draft.to_string());
            let catalog = article_findings::catalog::view(&m);
            let id = catalog
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, v)| **v == "code:L42")
                .unwrap()
                .0;
            let anchor = article_findings::catalog::bind(&m, target, id).unwrap();
            let feedback = article_findings::normalize(&format!(
                "VERDICT: REJECT\nFIX: {target} | [FACT]「这里总是会释放对象」「{anchor}」影响：遗漏提前返回。建议：核对条件。"
            )).unwrap();
            let repair = article_repair::Repair::prepare(&vars, &feedback)
                .unwrap()
                .unwrap();
            assert!(repair.prompt("材料").contains("\"s2\""));
            let apply = |value: Value| {
                let mut patch = json!({"changes":[{"target":target,"value":value}]});
                repair.binding().bind(&mut patch).unwrap();
                repair.apply(&patch.to_string())
            };
            let replacement = "当 x 非零时直接返回。";
            assert!(apply(json!({"s1":replacement})).is_err());
            assert!(apply(json!({"s2":replacement,"s3":"另加一句。"})).is_err());
            assert!(apply(json!("偷偷改了开头。当 x 非零时直接返回。然后结束。")).is_err());
            let next: Value = decode(&apply(json!({"s2":replacement})).unwrap()).unwrap();
            assert_eq!(next[target], "先检查输入。当 x 非零时直接返回。然后结束。");
            assert_eq!(
                decode::<Value>(&apply(next[target].clone()).unwrap()).unwrap(),
                next
            );
        }
    }

    #[tokio::test]
    async fn verified_batch_edits_are_atomic_and_replay_by_sentence_position() {
        use article_repair::{Repair, ReviewBaseline};
        let root = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["explanation"] =
            json!("这里一定会继续执行。检查输入。这里总是会释放对象。检查输入。");
        let original = draft.to_string();
        vars.insert("article_draft".into(), original.clone());
        let catalog = article_findings::catalog::view(&m);
        let id = catalog
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| **v == "code:L42")
            .unwrap()
            .0;
        let anchor = article_findings::catalog::bind(&m, "explanation", id).unwrap();
        let feedback = article_findings::normalize(&format!("VERDICT: REJECT\nFIX: explanation | [FACT]「这里总是会释放对象」「{anchor}」影响：释放条件错误。建议：补充条件。\nFIX: explanation | [GAP]「{anchor}」影响：遗漏返回位置。建议：指出行号。\nFIX: explanation | [FACT]「这里一定会继续执行」「{anchor}」影响：没有考虑提前返回。建议：修正条件。")).unwrap();
        let baseline = ReviewBaseline::capture(root.path(), &vars, &feedback, None)
            .await
            .unwrap();
        let repair = Repair::prepare(&vars, &feedback)
            .unwrap()
            .unwrap()
            .bind_review(Some(&baseline));
        let patch = |value: Value| {
            let mut raw = json!({"changes":[{"target":"explanation","value":value}]});
            repair.binding().bind(&mut raw).unwrap();
            repair.apply(&raw.to_string())
        };
        let a = "当 x 非零时直接返回。";
        let b = "只有继续执行才会释放对象。";
        let c = "提前返回发生在第 42 行。";
        assert!(patch(json!(a)).is_err());
        let bad = json!({"base":repair.binding().base, "changes":[{"target":"explanation","value":{"s1":a,"s3":"两句。错误。","s5":c}}]});
        let err = repair.apply_checked(&bad.to_string()).unwrap_err();
        assert_eq!(err.issues.len(), 1);
        assert_eq!(err.issues[0].path, "/changes/0/value/s3");
        assert!(repair.prompt(&vars["material"]).contains("s3"));
        for bad in [
            json!({"s1":a,"s3":b}),
            json!({"s1":a,"s2":b,"s5":c}),
            json!({"s1":a,"s3":b,"s5":"检查 输入！"}),
            json!({"s1":a,"s3":b,"s5":a}),
            json!({"s1":a,"s3":b,"s5":"多一句。又一句。"}),
        ] {
            assert!(patch(bad).is_err());
        }
        let next: Value = decode(&patch(json!({"s5":c,"s3":b,"s1":a})).unwrap()).unwrap();
        let expected = format!("{a}检查输入。{b}检查输入。{c}");
        assert_eq!(next["explanation"], expected);
        for (text, valid) in [
            (expected.clone(), true),
            (expected.replacen("检查输入。", "删改旁句。", 1), false),
        ] {
            draft["explanation"] = json!(text);
            let body = draft.to_string();
            vars.insert("article_draft".into(), body.clone());
            assert_eq!(baseline.focus(&vars, "").is_some(), valid);
            let material = &vars["material"];
            let prompt = format!("{material} {body}");
            assert_eq!(
                publication::bind_article_review("VERDICT: PASS", &prompt, &vars, Some(&baseline))
                    .is_ok(),
                valid
            );
            let signed = publication::review_pass(material, &body, &BTreeSet::new()).unwrap();
            let step =
                |key: &str, data: &str| (String::new(), Some(key.to_owned()), data.to_owned());
            let state = article_findings::ledger::replay(&[
                step("material", material),
                step("article_draft", &original),
                step("article_review", &feedback),
                step("article_draft", &body),
                step("article_review", &signed),
            ]);
            assert_eq!(state.as_array().unwrap().len(), 3);
            for item in state.as_array().unwrap() {
                assert_eq!(item["status"], if valid { "resolved" } else { "open" });
            }
        }
    }

    #[tokio::test]
    async fn verified_explanation_repairs_keep_uncontested_sentences() {
        use article_repair::{Repair, ReviewBaseline};
        let root = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let catalog = article_findings::catalog::view(&m);
        let id = catalog
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| **v == "code:L42")
            .unwrap()
            .0;
        let anchor = article_findings::catalog::bind(&m, "explanation", id).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let extra = "当 x 非零时直接返回。";
        for (finding, before, expected) in [
            (
                format!("[FACT]「这里一定会继续执行」「{anchor}」"),
                "先读取输入。这里一定会继续执行。最后核对结果。",
                "先读取输入。当 x 非零时直接返回。最后核对结果。",
            ),
            (
                format!("[GAP]「{anchor}」"),
                "先读取输入。随后检查分支。",
                "先读取输入。随后检查分支。当 x 非零时直接返回。",
            ),
        ] {
            let review = format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：{finding}影响：返回条件不明确。建议：说明条件。");
            draft["explanation"] = json!(before);
            let original = draft.to_string();
            vars.insert("article_draft".into(), original.clone());
            let baseline = ReviewBaseline::capture(root.path(), &vars, &review, None)
                .await
                .unwrap();
            let repair = Repair::prepare(&vars, &review)
                .unwrap()
                .unwrap()
                .bind_review(Some(&baseline));
            let patch = |text: &str| {
                json!({"base":repair.binding().base,"changes":[{"target":"explanation","value":text}]}).to_string()
            };
            let next: Value = decode(&repair.apply(&patch(extra)).unwrap()).unwrap();
            assert_eq!(next["explanation"], expected);
            assert!(repair.apply(&patch("先读取输入。")).is_err());
            assert!(repair.apply(&patch("先 读取输入！")).is_err());
            assert!(repair.apply(&patch("先说明一项。再改另一项。")).is_err());
            let mut unbound = article_findings::ledger::Ledger::default();
            unbound.reject_with_material(&m, &draft, &review.replace(&anchor, "过期证据"));
            assert!(unbound.explanation_edit().is_none());
            for (text, valid) in [(expected, true), (extra, false)] {
                draft["explanation"] = json!(text);
                let body = draft.to_string();
                vars.insert("article_draft".into(), body.clone());
                assert_eq!(baseline.focus(&vars, "").is_some(), valid);
                let material = &vars["material"];
                let prompt = format!("{material} {body}");
                let pass = publication::bind_article_review(
                    "VERDICT: PASS",
                    &prompt,
                    &vars,
                    Some(&baseline),
                );
                assert_eq!(pass.is_ok(), valid, "{pass:?}");
                let signed = publication::review_pass(material, &body, &BTreeSet::new()).unwrap();
                let step =
                    |key: &str, data: &str| (String::new(), Some(key.to_owned()), data.to_owned());
                let state = article_findings::ledger::replay(&[
                    step("material", material),
                    step("article_draft", &original),
                    step("article_review", &review),
                    step("article_draft", &body),
                    step("article_review", &signed),
                ]);
                assert_eq!(state[0]["status"], if valid { "resolved" } else { "open" });
            }
        }
    }

    #[tokio::test]
    async fn review_replays_only_the_anchored_sentence_and_blocks_exact_cycles() {
        use article_repair::{Repair, ReviewBaseline};
        let root = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["explanation"] = json!("先看输入。这里没有说明返回条件。最后核对结果。");
        vars.insert("article_draft".into(), draft.to_string());
        let feedback = r#"VERDICT: REJECT
TARGETS: ["explanation"]
explanation：原文“这里没有说明返回条件”没有解释分支"#;
        let first = ReviewBaseline::capture(root.path(), &vars, feedback, None)
            .await
            .unwrap();
        let repair = Repair::prepare(&vars, feedback).unwrap().unwrap();
        let patch = |r: &Repair, value: &str| {
            json!({"base":r.binding().base,
            "changes":[{"target":"explanation","value":value}]})
            .to_string()
        };
        let edited = repair
            .apply(&patch(&repair, "输入非空时提前返回。"))
            .unwrap();
        vars.insert("article_draft".into(), edited.clone());
        assert!(first.focus(&vars, "").unwrap().contains("awaiting_review"));
        for changed in [
            edited.replace("先看输入", "先看其他输入"),
            edited.replace("最后核对结果", "最后读取结果"),
            edited.replace("提前返回", "提前返回。再检查"),
        ] {
            vars.insert("article_draft".into(), changed);
            assert!(first.focus(&vars, "").is_none());
        }
        vars.insert("article_draft".into(), edited);
        let feedback = feedback.replace("这里没有说明返回条件", "输入非空时提前返回");
        let next = ReviewBaseline::capture(root.path(), &vars, &feedback, Some(&first))
            .await
            .unwrap();
        let repair = Repair::prepare(&vars, &feedback)
            .unwrap()
            .unwrap()
            .bind_review(Some(&next));
        let old = patch(&repair, "这里没有说明返回条件。");
        assert!(repair.apply(&old).unwrap_err().contains("已被拒绝"));
        assert!(repair
            .apply(&patch(&repair, "输入为零时继续执行释放操作。"))
            .is_ok());
        // Losing the verified predecessor also loses its rejection history.
        let fresh = ReviewBaseline::capture(root.path(), &vars, &feedback, None)
            .await
            .unwrap();
        let independent = Repair::prepare(&vars, &feedback)
            .unwrap()
            .unwrap()
            .bind_review(Some(&fresh));
        assert!(independent.apply(&old).is_ok());
    }

    #[test]
    fn quoted_finding_preserves_the_rest_of_the_draft() {
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["explanation"] =
            json!("先问“条件成立吗？”。  这里是一段需要修订的原文。最后再检查。");
        vars.insert("article_draft".into(), draft.to_string());
        let feedback = r#"VERDICT: REJECT
TARGETS: ["explanation"]
explanation：原文“这里是一段需要修订的原文”有误"#;
        let repair = article_repair::Repair::prepare(&vars, feedback)
            .unwrap()
            .unwrap();
        let patch = json!({"base":repair.binding().base,"changes":[{"target":"explanation","value":"成立则直接返回。"}]});
        let raw = repair.apply(&patch.to_string()).unwrap();
        draft["explanation"] = json!("先问“条件成立吗？”。  成立则直接返回。最后再检查。");
        assert_eq!(decode::<Value>(&raw).unwrap(), draft);
        let m: Material = decode(&vars["material"]).unwrap();
        let text = "这里是一段需要修订的原文。另一句。";
        assert!(Edit::locate(&m, &text.repeat(2), Some(feedback)).is_none());
        assert!(Edit::locate(&m, text, Some(&format!("{feedback}，“另一句”也有误"))).is_none());
        assert!(Edit::locate(&m, text, Some(&feedback.replace("原文”", "旧文”"))).is_none());
        assert!(Edit::locate(
            &m,
            "coverage.observe 记录缓存命中。coverage.observe 记录缓存命中。",
            None
        )
        .is_none());
    }
}
