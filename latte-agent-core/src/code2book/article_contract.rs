//! Derive the writer and reviewer's obligations from the same pinned inputs.
//! References name existing material fields, never a second copy of the facts.
use super::*;

const RECAP_BYTES: usize = 4096;

#[derive(Debug, Default, Serialize)]
pub(super) struct Upstream {
    recaps: BTreeMap<String, String>,
    omitted: Vec<String>,
    #[serde(skip)]
    used: usize,
}

impl Upstream {
    // Partial sentences can drop a condition or negation. Omit whole recaps.
    pub(super) fn add(&mut self, key: &str, recap: Option<String>) -> Result<(), String> {
        if let Some(text) = recap {
            let size = compact(&(key, &text))?.len() + 1;
            if self.used + size <= RECAP_BYTES {
                self.used += size;
                self.recaps.insert(key.into(), text);
                return Ok(());
            }
        }
        self.omitted.push(key.into());
        Ok(())
    }
}

#[derive(Serialize)]
pub(super) struct ArticleContract<'a> {
    version: u8,
    article: &'a str,
    required_note_lines: Vec<usize>,
    example_mode: &'static str,
    // Keys are draft fields. Values point to material fields to consult.
    evidence: BTreeMap<&'static str, Vec<&'static str>>,
    upstream: Upstream,
}

pub(super) fn required_note_lines(m: &Material) -> impl Iterator<Item = usize> + '_ {
    m.code
        .iter()
        .enumerate()
        .filter_map(|(offset, line)| needs_note(line).then_some(m.start_line + offset))
}

impl<'a> ArticleContract<'a> {
    pub(super) fn new(
        article: &'a str,
        m: &Material,
        facts: &BTreeMap<&str, Value>,
        upstream: Upstream,
        coverage: Option<&Coverage>,
    ) -> Self {
        let mut explanation = vec!["question", "code"];
        if !m.supporting_evidence.is_empty() {
            explanation.push("supporting_evidence");
        }
        let mut reason = vec!["code"];
        if coverage.is_some_and(|c| c.contrast.is_some()) {
            reason.push("coverage.contrast");
        }
        for field in [
            "caller_context",
            "fixed_arguments",
            "direct_return",
            "argument_paths",
        ] {
            if facts.contains_key(field) {
                reason.push(field);
            }
        }
        let mut evidence = BTreeMap::from([
            ("explanation", explanation),
            ("example_reason", reason),
            ("recap", vec!["question", "chapter_goal"]),
        ]);
        if m.experiment.is_some() {
            evidence.insert("example_input", vec!["experiment.input"]);
            evidence.insert("example_result", vec!["experiment.result"]);
        } else {
            if coverage.is_some() {
                evidence.insert("example_input", vec!["coverage.condition"]);
                evidence.insert("example_result", vec!["coverage.observe"]);
            }
            if facts.contains_key("fixed_arguments") {
                evidence
                    .entry("example_input")
                    .or_default()
                    .push("fixed_arguments");
            }
        }
        Self {
            version: 1,
            article,
            required_note_lines: required_note_lines(m).collect(),
            example_mode: if m.experiment.is_some() {
                "experiment"
            } else {
                "prediction"
            },
            evidence,
            upstream,
        }
    }
}

pub(super) fn note_error(m: &Material, line: usize, note: &str) -> Option<&'static str> {
    if !(m.start_line..m.start_line + m.code.len()).contains(&line) {
        return Some("不在主引文内，请移除该行讲解");
    }
    article_text_error(note).or_else(|| {
        (m.experiment.is_none() && measurement_claim(note).is_some())
            .then_some("缺少实测记录，请按源码解释")
    })
}

// Apply additional submission rules before review and again at publication.
// Existing offline receipts continue to use their original draft checks.
pub(super) fn check_submission(draft: &Draft, m: &Material) -> Result<(), article_repair::Failure> {
    let mut failures = check_fields(draft, m);
    for (&line, note) in &draft.notes {
        if let Some(error) = note_error(m, line, note) {
            failures.add(&format!("notes.{line}"), error);
        }
    }
    failures.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material() -> Material {
        serde_json::from_value(json!({
            "revision":"abc","title":"分配","question":"分配多少","chapter_goal":"比较分支",
            "previous":[],"code":["// comment","if (x) {","", " return value;","}"],
            "start_line":41,"source_path":"a.c","symbol":"alloc",
            "coverage":{"condition":"有缓存","observe":"直接返回","stages":["branch"],
                "contrast":{"condition":"无缓存","observe":"重新分配"}}
        }))
        .unwrap()
    }

    #[test]
    fn contract_selects_only_available_evidence_and_respects_experiments() {
        let mut m = material();
        let facts = BTreeMap::from([("fixed_arguments", json!({"x":1}))]);
        let build = |m: &Material| {
            json!(ArticleContract::new(
                "book/ch/alloc",
                m,
                &facts,
                Upstream::default(),
                m.coverage.as_ref()
            ))
        };
        let inferred = build(&m);
        assert_eq!(inferred["required_note_lines"], json!([42, 44]));
        assert_eq!(inferred["example_mode"], "prediction");
        assert_eq!(
            inferred["evidence"]["example_input"],
            json!(["coverage.condition", "fixed_arguments"])
        );
        assert_eq!(
            inferred["evidence"]["example_reason"],
            json!(["code", "coverage.contrast", "fixed_arguments"])
        );
        m.experiment = Some(serde_json::from_value(json!({"article":"book/ch/alloc","revision":"abc","probe_sha256":"a".repeat(64),"input":"1","result":"64"})).unwrap());
        let measured = build(&m);
        assert_eq!(measured["example_mode"], "experiment");
        assert_eq!(
            measured["evidence"]["example_result"],
            json!(["experiment.result"])
        );
        assert_eq!(
            measured["evidence"]["example_input"],
            json!(["experiment.input"])
        );
    }

    #[test]
    fn never_cut_a_qualification_or_include_an_unverified_recap() {
        let mut context = Upstream::default();
        context.add("legacy", None).unwrap();
        context
            .add("oversized", Some("条".repeat(RECAP_BYTES)))
            .unwrap();
        context
            .add("current", Some("仅在缓存未命中时".into()))
            .unwrap();
        assert_eq!(
            json!(context),
            json!({"omitted":["legacy","oversized"],"recaps":{"current":"仅在缓存未命中时"}})
        );
    }

    #[test]
    fn reject_hidden_notes_and_unsupported_measurements() {
        let m = material();
        let text = "根据源码推演预期结果";
        let mut draft = validate_draft(&json!({"terms":{"术语":"解释"},"notes":{"42":text,"44":text},"introduction":text,"explanation":text,
            "example_input":text,"example_result":text,"example_reason":text,"recap":text,"self_check":text,"answer":text}).to_string(),&m).unwrap();
        check_submission(&draft, &m).unwrap();
        draft.notes.insert(46, text.into());
        assert!(
            check_submission(&draft, &m)
                .unwrap_err()
                .reason()
                .contains("notes.46")
        );
        draft.notes.remove(&46);
        draft.notes.insert(42, "实测已经返回".into());
        assert!(
            check_submission(&draft, &m)
                .unwrap_err()
                .reason()
                .contains("notes.42")
        );
        draft.notes.insert(42, "未实测的预期返回值".into());
        check_submission(&draft, &m).unwrap();
    }
}
