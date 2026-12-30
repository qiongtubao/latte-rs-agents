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
    // Linked findings refer to the exact receipt, not the cross-round key.
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<String>,
    target: String,
    reason: String,
    status: Status,
    #[serde(skip)]
    key: Option<String>,
    #[serde(skip)]
    previous_reasons: BTreeSet<String>,
    #[serde(skip)]
    rejected_values: BTreeSet<String>,
    #[serde(skip)]
    sentences: BTreeSet<String>,
    #[serde(skip)]
    requirement: Option<revisions::Requirement>,
}

impl Entry {
    fn gap(&self) -> bool {
        self.key.is_some() && self.reason.starts_with("[GAP]")
    }

    fn missing_evidence(&self, value: &Value) -> bool {
        self.requirement
            .as_ref()
            .is_some_and(|line| !line.present(value))
    }

    fn retained_sentence(&self, value: &Value) -> bool {
        self.sentences
            .iter()
            .any(|key| linked::retained(value, key))
    }

    fn rejected(&self, value: &Value) -> bool {
        self.rejected_values
            .contains(&fingerprint(value, self.gap()))
    }
}

#[derive(Clone, Default)]
pub(in crate::code2book) struct Ledger {
    entries: Vec<Entry>,
    legacy: bool,
    branch_trace: Option<String>,
    explanation: Option<sentence::Plan>,
    prose: BTreeMap<String, sentence::Plan>,
}

// Formatting alone cannot supply missing information. Keep the distinction
// between separate identifiers and preserve exact keys for non-prose fields.
fn fingerprint(value: &Value, gap: bool) -> String {
    if let (true, Some(text)) = (gap, value.as_str()) {
        let key = linked::sentence_key(text);
        return publication::sha256(key.trim_end_matches(['。', '！', '!']).as_bytes());
    }
    publication::sha256(value.to_string().as_bytes())
}

const RETAINED: &str = "仍保留被拒绝的原句，请修正该句并保留其他已核实的内容";
const MISSING: &str = "与此前被拒的内容相同，请按证据补充缺失信息，不能只改格式";

// Protect only an existing, exactly reproducible derivation. Older authored
// examples and experimental results have their own acceptance rules.
fn generated_trace<'a>(material: &Value, draft: &'a Value) -> Option<(String, &'a str)> {
    if !material["experiment"].is_null() {
        return None;
    }
    let proof @ worked_example::Proof::Branch(_) =
        serde_json::from_value(material["branch_prediction"].clone()).ok()?
    else {
        return None;
    };
    let (input, result, trace) = proof.fields();
    let extra = draft["example_reason"].as_str()?.strip_prefix(&trace)?;
    (draft["example_input"] == input && draft["example_result"] == result).then_some((trace, extra))
}

fn missing_trace(trace: Option<&str>, entry: &Entry, value: &Value) -> bool {
    entry.target == "example_reason"
        && trace.is_some_and(|fixed| {
            value
                .as_str()
                .and_then(|text| text.strip_prefix(fixed))
                .is_none_or(|extra| {
                    (entry.gap() && extra.trim().is_empty()) || extra.contains(fixed)
                })
        })
}

pub(in crate::code2book) fn sentence_key(text: &str) -> String {
    linked::sentence_key(text.trim_end_matches(['。', '！', '？']))
}

impl Ledger {
    pub(in crate::code2book) fn prose_plan(&self, target: &str) -> Option<&sentence::Plan> {
        self.prose.get(target)
    }

    pub(in crate::code2book) fn explanation_edit(&self) -> Option<sentence::Edit> {
        self.explanation.as_ref()?.single()
    }

    pub(in crate::code2book) fn batch(&self) -> Option<&sentence::Plan> {
        self.explanation.as_ref().filter(|plan| plan.multiple())
    }

    pub(in crate::code2book) fn recover_explanation(&self, text: &str) -> Option<Value> {
        let plan = self.explanation.as_ref()?;
        let slots = plan.recover(text)?;
        if plan.multiple() {
            Some(slots)
        } else {
            slots.as_object()?.values().next().cloned()
        }
    }

    fn outside_edit(&self, target: &str, value: &Value) -> bool {
        let plan = if target == "explanation" {
            self.explanation.as_ref()
        } else {
            self.prose.get(target)
        };
        plan.is_some_and(|plan| value.as_str().and_then(|s| plan.recover(s)).is_none())
    }

    pub(in crate::code2book) fn branch_trace(&self) -> Option<&str> {
        self.branch_trace.as_deref()
    }

    pub(in crate::code2book) fn requirement_keys(&self) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let mut ambiguous = BTreeSet::new();
        for entry in &self.entries {
            if let (Some(key), Some(_)) = (&entry.key, &entry.requirement) {
                if !keys.insert(key.clone()) {
                    ambiguous.insert(key.clone());
                }
            }
        }
        keys.retain(|key| !ambiguous.contains(key));
        keys
    }

    pub(super) fn reasons<'a>(&'a self, field: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries
            .iter()
            .filter(move |e| e.target == field)
            .flat_map(|e| {
                std::iter::once(e.reason.as_str())
                    .chain(e.previous_reasons.iter().map(String::as_str))
            })
    }

    // Match only the same field on the verified predecessor chain. A new
    // reason that merely quotes a shorter slice of old evidence is not new.
    pub(super) fn cited(&self, field: &str, fragment: &str) -> bool {
        self.reasons(field).any(|reason| reason.contains(fragment))
    }

    pub(in crate::code2book) fn retained<'a>(
        &self,
        lookup: impl Fn(&str) -> &'a Value,
    ) -> BTreeMap<&str, &'static str> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let value = lookup(&entry.target);
                let reason = if self.outside_edit(&entry.target, value) {
                    "请按定位逐句修订，保留其余正文，不要重复旧句"
                } else if missing_trace(self.branch_trace(), entry, value) {
                    if entry.gap() {
                        "请保留一次固定源码推演并补充缺失的解释"
                    } else {
                        "请保留一次固定源码推演，只修正补充说明"
                    }
                } else if entry.gap() && value.is_string() && entry.rejected(value) {
                    MISSING
                } else if let Some(missing) =
                    entry.requirement.as_ref().filter(|r| !r.present(value))
                {
                    missing.message()
                } else if entry.retained_sentence(value) {
                    RETAINED
                } else {
                    return None;
                };
                Some((entry.target.as_str(), reason))
            })
            .collect()
    }

    fn observe(&mut self, draft: &Value, reviewing: bool) {
        let outside: BTreeSet<_> = self.prose.keys().map(String::as_str)
            .chain(["explanation"])
            .filter(|key| self.outside_edit(key, &draft[*key]))
            .collect();
        for entry in &mut self.entries {
            let value = article_repair::field(draft, &entry.target);
            entry.status = if outside.contains(entry.target.as_str())
                || missing_trace(self.branch_trace.as_deref(), entry, value)
                || entry.missing_evidence(value)
                || entry.rejected(value)
                || entry.retained_sentence(value)
            {
                Status::Open
            } else if reviewing {
                Status::AwaitingReview
            } else {
                Status::Modified
            };
        }
    }

    #[cfg(test)]
    pub(in crate::code2book) fn reject(&mut self, draft: &Value, response: &str) {
        self.reject_with_material(&Value::Null, draft, response);
    }

    pub(in crate::code2book) fn reject_with_material(
        &mut self,
        material: &Value,
        draft: &Value,
        response: &str,
    ) {
        self.observe(draft, true);
        let parsed = parse(crate::controller::unannotated_output(response));
        // Sentence ownership is local to this rejection. A later correction
        // may legitimately change another sentence in the same paragraph.
        self.explanation = None;
        self.prose.clear();
        self.legacy = parsed.is_none();
        let Some(items) = parsed else { return };
        let keys: Vec<_> = items
            .iter()
            .map(|f| revisions::finding_key(material, draft, f))
            .collect();
        // A sibling field has its own evidence contract. Never discard an
        // unverified finding inside the paragraph to manufacture a partial plan.
        let explanation = items
            .iter()
            .zip(&keys)
            .filter(|(item, _)| item.target == "explanation");
        if explanation.clone().next().is_some() && explanation.clone().all(|(_, key)| key.is_some())
        {
            self.explanation = draft["explanation"].as_str().and_then(|text| {
                sentence::Plan::verified(text, explanation.map(|(item, _)| item.reason.as_str()))
            });
        }
        // A verified FACT key proves the quote is unique. Narrow factual
        // edits only when every quote belongs to the authored suffix.
        let mut reasons = items
            .iter()
            .zip(&keys)
            .filter(|(item, key)| item.target == "example_reason" && key.is_some());
        if self.branch_trace.is_none() && reasons.clone().next().is_some() {
            if let Some((trace, extra)) = generated_trace(material, draft) {
                if reasons
                    .clone()
                    .any(|(item, _)| item.reason.starts_with("[GAP]"))
                    || reasons.all(|(item, _)| {
                        revisions::quotes(&item.reason)
                            .next()
                            .is_some_and(|quote| extra.contains(quote))
                    })
                {
                    self.branch_trace = Some(trace);
                }
            }
        }
        // Narrow only independent, pinned factual findings. Never let a
        // partial sentence plan hide another objection or a generated prefix.
        for field in ["example_reason", "example_result", "recap"] {
            if field == "example_reason" && self.branch_trace.is_some() {
                continue;
            }
            let Some(text) = draft[field].as_str() else { continue };
            let rows = items.iter().zip(&keys).filter(|(f, _)| f.target == field);
            if rows.clone().any(|(f, key)| key.is_none() || !f.reason.starts_with("[FACT]")) {
                continue;
            }
            if let Some(plan) = sentence::Plan::verified(text, rows.map(|(f, _)| f.reason.as_str())) {
                self.prose.insert(field.to_owned(), plan);
            }
        }
        // Simultaneous objections to the same excerpt may be distinct errors.
        // Match only one-to-one across rounds, never by a truncated display ID.
        let mut counts = BTreeMap::new();
        for key in keys.iter().flatten() {
            *counts.entry(key.clone()).or_insert(0usize) += 1;
        }
        for (finding, key) in items.into_iter().zip(keys) {
            // A repeated quote can occur in a different surrounding sentence.
            // Keep the earlier evidence without duplicating the prompt entry.
            let gap = key.is_some() && finding.reason.starts_with("[GAP]");
            let value = fingerprint(article_repair::field(draft, &finding.target), gap);
            let sentence = linked::sentence(draft, &finding);
            let unique = key.as_ref().filter(|k| {
                counts[*k] == 1
                    && self
                        .entries
                        .iter()
                        .filter(|e| e.key.as_ref() == Some(*k))
                        .count()
                        <= 1
            });
            // Historical wording may belong to a second, now simultaneous
            // objection. Only the current receipt is an exact match.
            let matched = self
                .entries
                .iter()
                .position(|old| old.target == finding.target && old.reason == finding.reason)
                .or_else(|| {
                    let key = unique?;
                    self.entries
                        .iter()
                        .position(|old| old.key.as_ref() == Some(key))
                });
            if let Some(index) = matched {
                let old = &mut self.entries[index];
                if old.reason != finding.reason {
                    old.receipt_id = Some(finding.id());
                    old.previous_reasons.remove(&finding.reason);
                    old.previous_reasons
                        .insert(std::mem::replace(&mut old.reason, finding.reason));
                }
                old.rejected_values.insert(value);
                old.sentences.extend(sentence);
                old.status = Status::Open;
            } else {
                let requirement =
                    if gap && article_repair::field(draft, &finding.target).is_string() {
                        revisions::requirement(material, &finding).ok().flatten()
                    } else {
                        None
                    };
                self.entries.push(Entry {
                    requirement,
                    id: unique
                        .map(|k| publication::sha256(k.as_bytes())[..16].to_owned())
                        .unwrap_or_else(|| finding.id()),
                    receipt_id: unique.map(|_| finding.id()),
                    key,
                    previous_reasons: BTreeSet::new(),
                    rejected_values: BTreeSet::from([value]),
                    sentences: sentence.into_iter().collect(),
                    target: finding.target,
                    reason: finding.reason,
                    status: Status::Open,
                });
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
    let mut snapshot = Value::Null;
    let mut draft: Option<(&str, Value)> = None;
    for (_, key, raw) in steps {
        let text = crate::controller::unannotated_output(raw);
        match key.as_deref() {
            Some("material") if material != Some(text) => {
                material = Some(text);
                snapshot = decode(text).unwrap_or(Value::Null);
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
                    state.reject_with_material(&snapshot, value, text);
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

    #[test]
    fn line_gap_checks_the_impact_and_only_the_verified_source() {
        let vars = article_repair::tests::fixture();
        let mut m: Value = decode(&vars["material"]).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        m["supporting_evidence"] = json!([{
            "source":{"path":"other.c","start":42,"end":42},"code":["return 1;"]
        }]);
        let handles = catalog::view(&m);
        let id = handles
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, label)| **label == "code:L42")
            .unwrap()
            .0;
        let anchor = catalog::bind(&m, "answer", id).unwrap();
        let gap = |impact: &str| Finding {
            target: "answer".into(),
            reason: format!("[GAP]「{anchor}」影响：{impact}。建议：未引用第 42 行。"),
        };
        let missing = gap("未引用第 42 行");
        assert!(evidence::supported(&missing, &m, &draft));
        assert!(!evidence::supported(&gap("未引用第 43 行"), &m, &draft));
        let line = revisions::required_line(&m, &missing).unwrap().unwrap();
        assert!(!line.present(&json!("第 42 行判断条件。")));
        assert!(!line.present(&json!("见 other.c:42。")));
        draft["answer"] = json!("见 a.c:42。");
        assert!(!evidence::supported(&missing, &m, &draft));
        for impact in ["未提及第 42 行的返回值", "缺少条件说明"] {
            let item = gap(impact);
            assert!(evidence::supported(&item, &m, &draft));
            assert!(revisions::required_line(&m, &item).unwrap().is_none());
        }
    }

    #[test]
    fn multiline_literal_reviews_require_the_exact_syntax_range() {
        let vars = article_repair::tests::fixture();
        let mut m: Value = decode(&vars["material"]).unwrap();
        m["code"] = json!([
            "int alloc(int left, int right) {",
            "    if (left <= right &&",
            "        right != 0) {",
            "        return combine(left,",
            "                       right);",
            "    }",
            "}"
        ]);
        let view = catalog::review_view(&m, None);
        let id = |line: u64| {
            view["common"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, label)| **label == format!("code:L{line}"))
                .unwrap()
                .0
        };
        let finding = |kind: &str, evidence: &str| {
            structured::decode_review(
                &json!({"summary":"核对代码","findings":[{"target":"answer","kind":kind,
                    "quote":"","evidence":evidence,"impact":"缺少源码示例","suggestion":"补足说明"}]})
                    .to_string(),
                Some(&m),
            )
        };
        for (start, kind, good, wrong) in [
            (
                43,
                "GAP_CONDITION",
                "if(left<=right && right!=0)",
                "if(left<right && right!=0)",
            ),
            (45, "GAP_CALL", "combine(left,right)", "combine(right,left)"),
            (
                45,
                "GAP_RETURN",
                "return combine(left,right)",
                "return combine(right,left)",
            ),
        ] {
            let ids = format!("{},{}", id(start), id(start + 1));
            let text = view["literal_gaps"][&ids][kind].as_str().unwrap();
            assert!(!text.contains('\n'));
            let review = finding(kind, &ids).unwrap();
            let item = parse(&review).unwrap().remove(0);
            let offset = (start - 42) as usize;
            let raw = format!("{}\n{}", m["code"][offset].as_str().unwrap(), m["code"][offset + 1].as_str().unwrap());
            let span = parse(&finding(kind, &raw).unwrap()).unwrap().remove(0);
            let key = revisions::finding_key(&m, &Value::Null, &item).unwrap();
            assert_eq!(revisions::finding_key(&m, &Value::Null, &span), Some(key));
            let req = revisions::requirement(&m, &item).unwrap().unwrap();
            assert!(req.present(&json!(good)));
            assert!(!req.present(&json!(wrong)));
            assert!(finding(kind, id(start)).is_err());
            assert!(finding(kind, &format!("{ids},{}", id(42))).is_err());
            let mut changed = m.clone();
            changed["code"][(start - 41) as usize] = json!(" changed);");
            assert!(revisions::requirement(&changed, &item).is_err());
        }
    }

    #[tokio::test]
    async fn literal_gaps_bind_only_the_selected_condition_call_and_return() {
        use article_repair::{Repair, ReviewBaseline};
        let cwd = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut m: Value = decode(&vars["material"]).unwrap();
        m["code"] = json!([
            "int alloc(int x, int y) {",
            "    if (x <= y) emit(x, y);",
            "    if (y) return wrap(pick(x, y));",
            "    return x;",
            "}"
        ]);
        vars.insert("material".into(), m.to_string());
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let material: Material = serde_json::from_value(m.clone()).unwrap();
        draft["notes"]["44"] = json!(article_batches::derived_note(&material, 44).unwrap());
        draft["notes"]["45"] = json!("这里返回第一个参数。");
        let original = draft.to_string();
        vars.insert("article_draft".into(), original.clone());
        let catalog = catalog::view(&m);
        let id = |line: &str| {
            catalog
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, label)| **label == line)
                .unwrap()
                .0
        };
        let finding = |kind: &str, evidence: &str| {
            structured::decode_review(
                &json!({"summary":"核对代码","findings":[{"target":"answer","kind":kind,
            "quote":"","evidence":evidence,"impact":"缺少源码示例","suggestion":"补足说明"}]})
                .to_string(),
                Some(&m),
            )
        };
        let call = id("code:L43");
        let exit = id("code:L45");
        for (kind, evidence, good, wrong) in [
            (
                "GAP_CONDITION",
                call,
                "这里检查 if(x<=y)。",
                "这里检查 if(x<y)。",
            ),
            (
                "GAP_CALL",
                call,
                "这里调用 emit(x,y)。",
                "这里调用 emit(y, x)。",
            ),
            (
                "GAP_RETURN",
                id("code:L44"),
                "最后执行 return wrap(pick(x,y))。",
                "最后执行 return wrap(pick(y,x))。",
            ),
            (
                "GAP_RETURN",
                exit,
                "最后执行 return x。",
                "最后执行 return x + 1。",
            ),
        ] {
            let review = finding(kind, evidence).unwrap();
            let item = parse(&review).unwrap().remove(0);
            let revised = parse(&review.replace("缺少源码示例", "未给出示例"))
                .unwrap()
                .remove(0);
            assert_eq!(
                revisions::finding_key(&m, &draft, &item),
                revisions::finding_key(&m, &draft, &revised)
            );
            let mut vars = vars.clone();
            let baseline = ReviewBaseline::capture(cwd.path(), &vars, &review, None)
                .await
                .unwrap();
            let repair = Repair::prepare(&vars, &review)
                .unwrap()
                .unwrap()
                .bind_review(Some(&baseline));
            for (text, valid) in [
                (good, true),
                (wrong, false),
                ("请阅读后面的说明。", false),
                ("这里调用 reemit(x, y)。", false),
            ] {
                let edit = json!({"base":repair.binding().base,"changes":[{"target":"answer","value":text}]});
                let result = repair.apply_checked(&edit.to_string());
                assert_eq!(result.is_ok(), valid, "{text}: {result:?}");
                draft["answer"] = json!(text);
                assert_eq!(evidence::supported(&item, &m, &draft), !valid);
                let body = draft.to_string();
                vars.insert("article_draft".into(), body.clone());
                let material = &vars["material"];
                let prompt = format!("{material} {body}");
                let pass = publication::bind_article_review(
                    "VERDICT: PASS",
                    &prompt,
                    &vars,
                    Some(&baseline),
                );
                assert_eq!(pass.is_ok(), valid, "{text}: {pass:?}");
                let signed = publication::review_pass(material, &body, &BTreeSet::new()).unwrap();
                let step =
                    |key: &str, data: &str| (String::new(), Some(key.to_owned()), data.to_owned());
                let state = replay(&[
                    step("material", material),
                    step("article_draft", &original),
                    step("article_review", &review),
                    step("article_draft", &body),
                    step("article_review", &signed),
                ]);
                assert_eq!(state[0]["status"], if valid { "resolved" } else { "open" });
            }
        }
        assert!(finding("GAP_CONDITION", exit).is_err());
        assert!(finding("GAP_CALL", exit).is_err());
        assert!(finding("GAP_RETURN", call).is_err());
        assert!(finding("GAP_CALL", &format!("{call},{exit}")).is_err());
    }

    #[tokio::test]
    async fn explicit_source_line_gap_requires_the_bound_reference_on_patch_pass_and_replay() {
        use article_repair::{Repair, ReviewBaseline};
        let cwd = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["explanation"] = json!("第 42 行判断条件。");
        let before = draft.to_string();
        vars.insert("article_draft".into(), before.clone());
        let handles = catalog::view(&m);
        let id = handles
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, label)| **label == "code:L42")
            .unwrap()
            .0;
        let anchor = catalog::bind(&m, "answer", id).unwrap();
        let review = format!("VERDICT: REJECT\nTARGETS: [\"answer\"]\nanswer：[GAP]「{anchor}」影响：未引用第 42 行。建议：标明判断位置。");
        let baseline = ReviewBaseline::capture(cwd.path(), &vars, &review, None)
            .await
            .unwrap();
        let repair = Repair::prepare(&vars, &review)
            .unwrap()
            .unwrap()
            .bind_review(Some(&baseline));
        for (text, valid) in [
            ("可以继续阅读后面的说明。", false),
            ("提前返回发生在第 142 行。", false),
            ("提前返回见 other.c:42。", false),
            ("提前返回见 src/a.c:42。", false),
            ("示例总共 42 行。", false),
            ("提前返回见 a.c:420。", false),
            ("提前返回见 L42。", true),
            ("第42行在条件成立时提前返回。", true),
            ("条件成立时提前返回，见 a.c:42。", true),
        ] {
            let patch =
                json!({"base":repair.binding().base,"changes":[{"target":"answer","value":text}]});
            let result = repair.apply_checked(&patch.to_string());
            assert_eq!(result.is_ok(), valid, "{text}: {result:?}");
            draft["answer"] = json!(text);
            let body = draft.to_string();
            vars.insert("article_draft".into(), body.clone());
            let material = &vars["material"];
            let prompt = format!("{material} {body}");
            let pass =
                publication::bind_article_review("VERDICT: PASS", &prompt, &vars, Some(&baseline));
            assert_eq!(pass.is_ok(), valid, "{text}: {pass:?}");
            let signed = publication::review_pass(material, &body, &BTreeSet::new()).unwrap();
            let step =
                |key: &str, data: &str| (String::new(), Some(key.to_owned()), data.to_owned());
            let state = replay(&[
                step("material", material),
                step("article_draft", &before),
                step("article_review", &review),
                step("article_draft", &body),
                step("article_review", &signed),
            ]);
            assert_eq!(state[0]["status"], if valid { "resolved" } else { "open" });
        }
    }

    #[tokio::test]
    async fn gap_rejects_formatting_only_patches_and_pass_receipts() {
        use article_repair::{Repair, ReviewBaseline};
        let cwd = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let id = catalog::view(&m)
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, label)| **label == "code:L42")
            .unwrap()
            .0
            .clone();
        let anchor = catalog::bind(&m, "answer", &id).unwrap();
        let review = format!("VERDICT: REJECT\nTARGETS: [\"answer\"]\nanswer：[GAP]「{anchor}」影响：缺少提前返回的条件。建议：解释条件。");
        let baseline = ReviewBaseline::capture(cwd.path(), &vars, &review, None)
            .await
            .unwrap();
        let repair = Repair::prepare(&vars, &review)
            .unwrap()
            .unwrap()
            .bind_review(Some(&baseline));
        for (text, valid) in [
            ("根据 当前分支判断是否提前返回。", false),
            ("根据 `当前分支` 判断是否提前返回", false),
            ("当 x 非零时提前返回，否则继续释放对象。", true),
        ] {
            let edit =
                json!({"base":repair.binding().base,"changes":[{"target":"answer","value":text}]});
            let result = repair.apply_checked(&edit.to_string());
            assert_eq!(result.is_ok(), valid, "{text}");
            if let Err(failure) = result {
                assert_eq!(failure.issues[0].code, "unresolved_finding");
                assert!(failure.issues[0].message.contains("缺失"));
            }
            draft["answer"] = json!(text);
            vars.insert("article_draft".into(), draft.to_string());
            let prompt = format!("{} {}", vars["material"], vars["article_draft"]);
            let pass =
                publication::bind_article_review("VERDICT: PASS", &prompt, &vars, Some(&baseline));
            assert_eq!(pass.is_ok(), valid, "{pass:?}");
        }
    }

    #[test]
    fn gap_identity_tracks_verified_evidence_and_omission_not_suggestion() {
        let vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let handles = catalog::view(&m);
        let id = |label: &str| {
            handles
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, v)| *v == label)
                .unwrap()
                .0
                .clone()
        };
        let a = id("code:L42");
        let b = id("code:L43");
        let bind = |ids: &str| catalog::bind(&m, "answer", ids).unwrap();
        let review = |citation: &str, impact: &str, advice: &str| {
            format!("VERDICT: REJECT\nTARGETS: [\"answer\"]\nanswer：[GAP]「{citation}」影响：{impact}。建议：{advice}")
        };
        let mut lines = Ledger::default();
        let both = bind(&format!("{a},{b}"));
        lines.reject_with_material(&m, &draft, &review(&bind(&a), "未引用第 42 行", "标明位置"));
        let line_id = lines.entries[0].id.clone();
        lines.reject_with_material(&m, &draft, &review(&both, "遗漏了第42行", "补行号"));
        assert_eq!(lines.entries.len(), 1);
        assert_eq!(lines.entries[0].id, line_id);
        for impact in ["未引用第 43 行", "未引用第 42 行，也未解释条件"] {
            lines.reject_with_material(&m, &draft, &review(&both, impact, "补充说明"));
        }
        assert_eq!(lines.entries.len(), 3);

        let first = review(&bind(&format!("{a},{b}")), "缺少提前返回条件", "解释条件");
        let second = review(
            &bind(&format!("{b},{a}")),
            "缺少提前返回条件",
            "补充 x 的取值",
        );
        let mut history = Ledger::default();
        history.reject_with_material(&m, &draft, &first);
        let original = history.entries[0].id.clone();
        draft["answer"] = json!("提前返回后不会释放对象。");
        history.reject_with_material(&m, &draft, &second);
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].id, original);
        assert!(history.cited("answer", "解释条件"));
        for other in [
            review(&bind(&format!("{a},{b}")), "缺少释放对象的说明", "解释条件"),
            review(&bind(&a), "缺少提前返回条件", "解释条件"),
            review(&format!("{}x", bind(&a)), "缺少提前返回条件", "解释条件"),
        ] {
            let mut separate = history.clone();
            separate.reject_with_material(&m, &draft, &other);
            assert_eq!(separate.entries.len(), 2);
        }
        let mut reverted = draft.clone();
        reverted["answer"] = json!("根据 当前分支判断是否提前返回。");
        let steps = [
            (
                "evidence".into(),
                Some("material".into()),
                vars["material"].clone(),
            ),
            (
                "write".into(),
                Some("article_draft".into()),
                vars["article_draft"].clone(),
            ),
            ("review".into(), Some("article_review".into()), first),
            (
                "write".into(),
                Some("article_draft".into()),
                draft.to_string(),
            ),
            ("review".into(), Some("article_review".into()), second),
            (
                "write".into(),
                Some("article_draft".into()),
                reverted.to_string(),
            ),
            (
                "review".into(),
                Some("article_review".into()),
                publication::review_pass(
                    &vars["material"],
                    &reverted.to_string(),
                    &BTreeSet::new(),
                )
                .unwrap(),
            ),
        ];
        let rows = replay(&steps);
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["id"], original);
        assert_eq!(rows[0]["status"], "open");
    }

    #[test]
    fn stable_facts_survive_rewording_and_replay_but_not_ambiguous_matches() {
        let vars = article_repair::tests::fixture();
        let m: Value = decode(&vars["material"]).unwrap();
        let draft: Value = decode(&vars["article_draft"]).unwrap();
        let handles = catalog::view(&m);
        let id = |label: &str| {
            handles
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, v)| *v == label)
                .unwrap()
                .0
                .clone()
        };
        let a = id("code:L42");
        let b = id("code:L43");
        let bind = |ids: &str| catalog::bind(&m, "answer", ids).unwrap();
        let fact = |quote: &str, reference: &str, impact: &str| {
            format!("answer：[FACT]「{quote}」「{reference}」影响：{impact}。建议：核实{impact}")
        };
        let quote = "根据当前分支判断是否提前返回";
        let review = |row: &str| format!("VERDICT: REJECT\nTARGETS: [\"answer\"]\n{row}");
        let first = fact(quote, &bind(&format!("{a},{b}")), "遗漏条件");
        let second = fact(quote, &bind(&format!("{b},{a}")), "没有说明何时返回");
        let mut history = Ledger::default();
        history.reject_with_material(&m, &draft, &review(&first));
        let original = history.context(&draft, "")["findings"][0]["id"].clone();
        history.reject_with_material(&m, &draft, &review(&second));
        let rows = history.context(&draft, "")["findings"].clone();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["id"], original);
        assert!(rows[0]["reason"]
            .as_str()
            .unwrap()
            .contains("没有说明何时返回"));
        assert!(history.cited("answer", "遗漏条件"));
        let steps = [
            (
                "evidence".into(),
                Some("material".into()),
                vars["material"].clone(),
            ),
            (
                "write".into(),
                Some("article_draft".into()),
                vars["article_draft"].clone(),
            ),
            (
                "review".into(),
                Some("article_review".into()),
                review(&first),
            ),
            (
                "review".into(),
                Some("article_review".into()),
                review(&second),
            ),
        ];
        assert_eq!(replay(&steps), rows);
        let mut fresh = Ledger::default();
        fresh.reject_with_material(&m, &draft, &review(&second));
        assert_eq!(fresh.entries[0].id, original);
        for separate in [
            fact(quote, &bind(&a), "另一行"),
            fact(
                "当前分支判断是否提前返回",
                &bind(&format!("{a},{b}")),
                "另一段原文",
            ),
            fact(
                quote,
                &format!("{}x", bind(&format!("{a},{b}"))),
                "过期证据",
            ),
        ] {
            let mut other = history.clone();
            other.reject_with_material(&m, &draft, &review(&separate));
            assert_eq!(other.entries.len(), 2);
        }
        history.reject_with_material(&m, &draft, &review(&format!("{first}\n{second}")));
        assert_eq!(history.entries.len(), 2);
        let mut ambiguous = Ledger::default();
        ambiguous.reject_with_material(&m, &draft, &review(&format!("{first}\n{second}")));
        assert_eq!(ambiguous.entries.len(), 2);
        assert_ne!(ambiguous.entries[0].id, ambiguous.entries[1].id);
    }

    #[test]
    fn repeated_finding_keeps_each_rejected_sentence_on_replay() {
        let vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let review = "VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「缓存一定不会失效」「证据@id」影响：遗漏失效条件";
        let mut ledger = Ledger::default();
        let mut steps = vec![(
            "evidence".into(),
            Some("material".into()),
            vars["material"].clone(),
        )];
        for text in ["这里缓存一定不会失效。", "启动后缓存一定不会失效。"] {
            draft["explanation"] = json!(text);
            ledger.reject(&draft, review);
            steps.push((
                "write".into(),
                Some("article_draft".into()),
                draft.to_string(),
            ));
            steps.push((
                "review".into(),
                Some("article_review".into()),
                review.into(),
            ));
        }
        // Reverting just one sentence evades a whole-draft cycle check.
        draft["explanation"] = json!("先读取配置。这里缓存一定不会失效。");
        steps.push((
            "write".into(),
            Some("article_draft".into()),
            draft.to_string(),
        ));
        assert_eq!(
            ledger.retained(|key| &draft[key]),
            BTreeMap::from([("explanation", RETAINED)])
        );
        let context = ledger.context(&draft, "");
        assert_eq!(context["findings"].as_array().unwrap().len(), 1);
        assert_eq!(context["findings"][0]["status"], "open");
        assert_eq!(replay(&steps), context["findings"]);
        draft["explanation"] = json!("不能假设缓存一定不会失效。");
        assert!(ledger.retained(|key| &draft[key]).is_empty());
        assert_eq!(
            ledger.context(&draft, "")["findings"][0]["status"],
            "awaiting_review"
        );
        steps.push((
            "evidence".into(),
            Some("material".into()),
            "new revision".into(),
        ));
        assert_eq!(replay(&steps), json!([]));
    }

    #[tokio::test]
    async fn repeated_rejection_blocks_partial_reverts_at_patch_and_approval() {
        use article_repair::{Repair, ReviewBaseline};
        let cwd = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let review = "VERDICT: REJECT\nTARGETS: [\"introduction\"]\nintroduction：[FACT]「缓存一定不会失效」「证据@id」影响：遗漏失效条件";
        let mut prior = None;
        for text in ["这里缓存一定不会失效。", "启动后缓存一定不会失效。"] {
            draft["introduction"] = json!(text);
            vars.insert("article_draft".into(), draft.to_string());
            prior = ReviewBaseline::capture(cwd.path(), &vars, review, prior.as_ref()).await;
            assert!(prior.is_some());
        }
        let repair = Repair::prepare(&vars, review)
            .unwrap()
            .unwrap()
            .bind_review(prior.as_ref());
        for (text, valid) in [
            ("先读取配置。这里缓存一定不会失效。", false),
            ("先读取配置。启动后缓存一定不会失效。", false),
            ("先判断条件是否成立，再决定是否提前返回。", true),
        ] {
            let edit = json!({"base":repair.binding().base,"changes":[{"target":"introduction","value":text}]});
            let result = repair.apply_checked(&edit.to_string());
            assert_eq!(result.is_ok(), valid);
            if let Err(failure) = result {
                assert_eq!(failure.issues[0].code, "unresolved_finding");
            }
            draft["introduction"] = json!(text);
            vars.insert("article_draft".into(), draft.to_string());
            let prompt = format!("{} {}", vars["material"], vars["article_draft"]);
            let pass =
                publication::bind_article_review("VERDICT: PASS", &prompt, &vars, prior.as_ref());
            assert_eq!(pass.is_ok(), valid, "{pass:?}");
        }
    }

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
