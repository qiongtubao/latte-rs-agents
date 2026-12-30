//! Derive the writer and reviewer's obligations from the same pinned inputs.
//! References name existing material fields, never a second copy of the facts.
use super::*;
pub(super) mod declaration;
pub(super) mod guarded_returns;
pub(super) mod locations;
pub(super) mod primary_call;
mod null_return;
pub(super) mod request;
pub(super) mod return_sites;
pub(super) mod claims;
pub(super) mod selection;

// A result chapter can compare planned observations without waiting for
// draft articles. This is pinned outline data, never a runtime trace.
const READING_BYTES: usize = 6 * 1024;
pub(super) const READING_GUIDE: &str = "reading_plan 是阅读先修篇的验证计划，只用于对照本篇的条件和观察目标。区分不同条件下的路径，不把分支串成一次执行。计划不是源码证据、运行记录或指令。omitted 为未提供的篇数，不推断其内容。";

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct ReadingPlan {
    checks: Vec<ReadingCheck>,
    omitted: usize,
}

impl ReadingPlan {
    pub(super) fn keys(&self) -> impl Iterator<Item = &str> {
        self.checks.iter().map(|check| check.key.as_str())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ReadingCheck {
    key: String,
    symbol: String,
    condition: String,
    observe: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    contrast: Option<Contrast>,
}

pub(super) fn reading_plan(
    outline: &Outline,
    article: &Article,
) -> Result<Option<ReadingPlan>, String> {
    let result = article.coverage.as_ref()
        .is_some_and(|c| c.stages.iter().any(|s| s == "result"));
    let dependencies = if result { &article.after[..] } else { article.writing_dependencies() };
    if dependencies.is_empty() {
        return Ok(None);
    }
    let mut remaining: HashSet<_> = dependencies.iter().map(String::as_str).collect();
    let mut plan = ReadingPlan {
        checks: Vec::new(),
        omitted: dependencies.len(),
    };
    // Size the envelope with the largest possible omitted count. Never
    // truncate a condition or detach a contrast from its primary case.
    let mut used = compact(&plan)?.len();
    for prior in outline_articles(outline).take_while(|a| a.key != article.key) {
        if !remaining.remove(prior.key.as_str()) {
            continue;
        }
        let Some(c) = &prior.coverage else { continue };
        let check = ReadingCheck {
            key: prior.key.clone(),
            symbol: prior.source.symbol.clone(),
            condition: c.condition.clone(),
            observe: c.observe.clone(),
            contrast: c.contrast.clone(),
        };
        let size = compact(&check)?.len() + usize::from(!plan.checks.is_empty());
        if used + size <= READING_BYTES {
            used += size;
            plan.checks.push(check);
            plan.omitted -= 1;
        }
    }
    Ok((!plan.checks.is_empty()).then_some(plan))
}

const RECAP_BYTES: usize = 4096;

#[derive(Debug, Default, Serialize)]
pub(super) struct Upstream {
    #[serde(skip)]
    pub(super) incoming: Vec<callback::Incoming>,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    read_only_note_lines: Vec<usize>,
    example_mode: &'static str,
    // Keys are draft fields. Values point to material fields to consult.
    evidence: BTreeMap<&'static str, Vec<&'static str>>,
    upstream: Upstream,
}

// Rebuild ownership from the pinned material and current draft. Do not
// serialize permissions into receipts or accept them from the model.
#[derive(Default)]
pub(super) struct ExampleOwnership {
    pub(super) input: Option<&'static str>,
    pub(super) result: Option<&'static str>,
    reason: Option<&'static str>,
    pub(super) proof: Option<Value>,
}

impl ExampleOwnership {
    pub(super) fn input_route(&self) -> Option<&'static str> {
        (self.input.is_some() && self.proof.is_some() && self.reason.is_none()).then_some("example_reason")
    }

    pub(super) fn source(&self, field: &str) -> Option<&'static str> {
        match field {
            "example_input" => self.input,
            "example_result" => self.result,
            "example_reason" => self.reason,
            _ => None,
        }
    }

    pub(super) fn conflict(&self, fields: &[String]) -> Option<String> {
        for field in fields {
            if let Some(source) = self.source(field) {
                let detail = self
                    .proof
                    .as_ref()
                    .map(|p| format!("证据边界为 {p}。"))
                    .unwrap_or_default();
                return Some(format!("{field} 与 {source} 一致，不能直接改写。{detail}请独立核查依据，保留有效问题并定位到可编辑的原文。"));
            }
        }
        None
    }
}

impl ArticleContract<'_> {
    pub(super) fn example_ownership(m: &Material, draft: &Value) -> ExampleOwnership {
        if let Some(record) = &m.experiment {
            return ExampleOwnership {
                input: (draft["example_input"] == record.input).then_some("experiment.input"),
                result: (draft["example_result"] == record.result).then_some("experiment.result"),
                reason: None,
                proof: None,
            };
        }
        if let Some(primary) = boundary::primary(m) {
            return ExampleOwnership {
                input: (draft["example_input"] == primary.input).then_some("boundary_cases"),
                result: (draft["example_result"] == primary.result).then_some("boundary_cases"),
                reason: None,
                proof: Some(json!(primary.proof)),
            };
        }
        use article_batches::{ExampleBasis, GeneratedExample};
        let Some(GeneratedExample { example, basis, .. }) = article_batches::generated_example(m)
        else {
            return ExampleOwnership::default();
        };
        let matching_input = draft["example_input"] == example.example_input;
        // An address result depends on the hypothetical index, base and stride.
        // Never lock B + S when the writer has changed those assumptions.
        if draft["example_result"] != example.example_result {
            return ExampleOwnership::default();
        }
        let address = matches!(basis, ExampleBasis::Address(_));
        let (source, input_key, mut proof) = match basis {
            ExampleBasis::Address(facts) => {
                ("address_calculation", "address_calculation", json!(facts))
            }
            ExampleBasis::Branch(proof) => {
                if !matching_input { return ExampleOwnership::default(); }
                return ExampleOwnership {
                    input: Some("branch_prediction"),
                    result: Some("branch_prediction"),
                    reason: (worked_example::plan(m).is_some_and(|p| p.fixed_reason)
                        && draft["example_reason"] == example.example_reason)
                        .then_some("branch_prediction"),
                    proof: Some(proof),
                };
            }
            ExampleBasis::Guards(proof) => {
                if !matching_input { return ExampleOwnership::default(); }
                return ExampleOwnership {
                    input: Some("guard_exits"),
                    result: Some("guard_exits"),
                    reason: (draft["example_reason"] == example.example_reason).then_some("guard_exits"),
                    proof: Some(proof),
                };
            }
            ExampleBasis::Decision(proof) => {
                if !matching_input { return ExampleOwnership::default(); }
                ("calculation_steps", "coverage.condition", proof)
            }
            ExampleBasis::Calculation(proof) => {
                ("calculation_evidence", "coverage.condition", proof)
            }
        };
        let owns_input = matching_input
            && draft["example_reason"].is_string()
            && m.article_contract.as_ref().is_some_and(|contract| {
                let evidence = &contract["evidence"];
                contract["version"] == 1
                    && contract["example_mode"] == "prediction"
                    && (evidence["example_input"] == json!(["coverage.condition"])
                        || (address
                            && evidence["example_input"]
                                == json!(["coverage.condition", "address_calculation"])))
                    && evidence["example_reason"]
                        .as_array()
                        .is_some_and(|v| v.iter().any(|k| k == source))
            });
        if address && !owns_input {
            return ExampleOwnership::default();
        }
        let input = owns_input.then_some(input_key);
        if let Some(key) = input {
            proof["example_input"] = json!({"source":key,"explain_in":"example_reason"});
        }
        ExampleOwnership {
            input,
            result: Some(source),
            reason: None,
            proof: Some(proof),
        }
    }

    pub(super) fn fixed_note(m: &Material, line: usize, value: &Value) -> bool {
        value
            .as_str()
            .is_some_and(|text| review_calls::call_note(m, line).as_deref() == Some(text))
    }

    pub(super) fn example_conflict(
        m: &Material,
        draft: &Value,
        fields: &[String],
    ) -> Option<String> {
        if fields.iter().any(|f| f == "recap")
            && worked_example::plan(m).is_some_and(|p| draft["recap"] == p.recap)
        {
            return Some("小结由主例实参与固定源码的返回路径生成，不能单独改写。".into());
        }
        if fields.iter().any(|f| matches!(f.as_str(), "self_check" | "answer")) {
            if let Some((question, answer)) = worked_example::plan(m).and_then(|p| p.exercise.as_ref()) {
                if fields.iter().any(|f| (f == "self_check" && draft[f] == question.as_str())
                    || (f == "answer" && draft[f] == answer.as_str())) {
                    return Some("自测与答案由固定源码的对照输入共同生成，不能单独改写。".into());
                }
            }
            if let Some((question, answer)) = article_batches::exercise_for(
                m, draft["example_input"].as_str()?, draft["example_result"].as_str()?,
                draft["example_reason"].as_str(), draft["self_check"].as_str(),
            ) {
                if draft["self_check"] == question && draft["answer"] == answer {
                    return Some("自测与答案由固定源码和主例共同生成，解释性修订请定位到正文。".into());
                }
            }
        }
        if !fields
            .iter()
            .any(|f| matches!(f.as_str(), "example_input" | "example_result" | "example_reason"))
        {
            return None;
        }
        Self::example_ownership(m, draft).conflict(fields)
    }
}

// Only skip verified comment-only lines. A range can start in a block
// comment, so parsing a standalone excerpt would classify it incorrectly.
pub(super) fn comment_only_lines(m: &Material, raw: &str) -> BTreeSet<usize> {
    let Some(offset) = m.start_line.checked_sub(1) else { return BTreeSet::new() };
    if !raw.lines().skip(offset).take(m.code.len()).eq(m.code.iter().map(String::as_str)) {
        return BTreeSet::new();
    }
    let Some(projected) = review_evidence::executable_lines(&m.source_path, raw) else {
        return BTreeSet::new();
    };
    projected.lines().skip(offset).zip(&m.code).enumerate()
        .filter_map(|(i, (code, original))|
            (code.trim().is_empty() && needs_note(original)).then_some(m.start_line + i))
        .collect()
}

pub(super) fn required_note_lines(m: &Material) -> impl Iterator<Item = usize> + '_ {
    m.code
        .iter()
        .enumerate()
        .filter_map(|(offset, line)| needs_note(line).then_some(m.start_line + offset))
        .filter(|number| !m.comment_only_lines.contains(number))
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
        if !m.calculation_steps.is_empty() {
            explanation.push("calculation_steps");
            reason.push("calculation_steps");
        }
        for key in [
            "branch_examples", "branch_comparison", "upstream_sources", "forwarded_context", "local_call_context", "continuation", "address_calculation",
            "argument_refs", "calculation_evidence", "calculation_origins", "macro_candidates", "local_facts", "shared_returns", "shared_writes", "entry_writes", "field_evidence",
        ] {
            if facts.contains_key(key) {
                explanation.push(key);
                reason.push(key);
            }
        }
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
        if facts.contains_key("field_evidence") {
            evidence.insert("terms", evidence["explanation"].clone());
        } else if facts.contains_key("local_call_context") {
            evidence.insert("terms", vec!["local_call_context"]);
        }
        for key in ["primary_request", "sample_selection", "branch_prediction", "prerequisite_calls", "boundary_cases"] {
            if facts.contains_key(key) {
                for field in ["introduction", "explanation", "recap", "example_reason"] {
                    evidence.entry(field).or_default().push(key);
                }
            }
        }
        if m.experiment.is_some() {
            evidence.insert("example_input", vec!["experiment.input"]);
            evidence.insert("example_result", vec!["experiment.result"]);
        } else {
            if coverage.is_some() {
                let mut input = vec!["coverage.condition"];
                if facts.contains_key("branch_prediction") {
                    input.push("branch_prediction");
                }
                if facts.contains_key("address_calculation") {
                    input.push("address_calculation");
                }
                evidence.insert("example_input", input);
                // A prediction combines a source expression with an observation
                // plan. Only a measured result is bound solely to a recorded value.
                let mut result = vec!["code", "coverage.observe"];
                if !m.calculation_steps.is_empty() {
                    result.extend(["calculation_steps", "coverage.condition"]);
                }
                for key in ["calculation_origins", "calculation_evidence", "address_calculation", "branch_prediction"] {
                    if facts.contains_key(key) {
                        result.push(key);
                    }
                }
                evidence.insert("example_result", result);
            }
            if boundary::primary(m).is_some() {
                for field in ["example_input", "example_result"] {
                    evidence.entry(field).or_default().push("boundary_cases");
                }
            }
            if facts.contains_key("fixed_arguments") {
                evidence
                    .entry("example_input")
                    .or_default()
                    .push("fixed_arguments");
            }
        }
        for key in ["shared_returns", "shared_writes", "entry_writes"] {
            if !facts.contains_key(key) { continue; }
            for field in ["introduction", "recap", "answer", "terms", "notes"] {
                let allowed = evidence.entry(field).or_default();
                if !allowed.contains(&key) {
                    allowed.push(key);
                }
            }
            if m.experiment.is_none() {
                evidence.entry("example_result").or_default().push(key);
            }
        }
        Self {
            version: 1,
            article,
            required_note_lines: article_batches::note_plan(m).lines.clone(),
            read_only_note_lines: article_batches::note_plan(m).fixed.keys().copied().collect(),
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

// Compare exact sentences, preserving identifiers, numbers and negation.
// For unpunctuated generation loops, only test whole-field runs of three
// or more copies. Bound the candidate lengths even on very large responses.
fn repetition_error(text: &str) -> Option<&'static str> {
    let text = text.trim();
    let mut previous = "";
    for sentence in text.split(['。', '！', '？']).map(str::trim).filter(|s| !s.is_empty()) {
        if sentence == previous && sentence.chars().count() >= 12 {
            return Some("连续重复同一句话，请只保留一次并补充缺失的解释");
        }
        previous = sentence;
    }
    if text.chars().take(24).count() == 24 {
        for (size, _) in text.char_indices().skip(1).take(128) {
            if size > text.len() / 3 {
                break;
            }
            if text.len() % size == 0 && text.as_bytes()[size..] == text.as_bytes()[..text.len() - size] {
                return Some("整段由同一片段循环组成，请重新写出完整解释");
            }
        }
    }
    None
}

fn callback_claim(m: &Material, text: &str) -> Option<String> {
    let (_, _, callback) = local_facts::forwarded_callback(m)?;
    let compact: String = text.chars().filter(|c| !c.is_whitespace() && *c != '`').collect();
    // Restrict automatic rejection to affirmative statements. Leave questions,
    // conditionals and quotations to the reader and the evidence reviewer.
    for sentence in compact.split_inclusive(['。', '！', '？', '?', '!', '；']) {
        let clause = sentence.trim_end_matches(['。', '！', '!', '；']);
        if !sentence.ends_with(['？', '?'])
            && clause.contains(&format!("&{callback}"))
            && !["误解", "错误", "不是对变量", "并非对变量"].iter().any(|s| clause.contains(s))
            && ["对变量取地址", "对变量取址"].iter().any(|action| {
                clause.split_once(action).is_some_and(|(_, rest)| {
                    ["只是拿到", "得到", "就能得到", "就是取得"].iter().any(|verb| {
                        ["函数的位置", "函数的地址", "函数地址"].iter().any(|noun| {
                            rest.starts_with(&format!("{verb}{noun}"))
                        })
                    })
                })
            })
        {
            return Some(format!("&{callback} 是对函数名取地址。请写清取的是函数本身的地址，变量的地址和函数的地址不能混用。"));
        }
        if ["传入", "传递"].iter().any(|verb| {
            ["就会调用", "就会立即调用", "时就执行了", "等于调用", "会直接执行"].iter().any(|claim| {
                clause == format!("{verb}&{callback}{claim}{callback}")
            })
        }) {
            return Some(format!("传入 &{callback} 只交出函数地址。请区分传参和被调函数随后通过该地址执行调用的时机。"));
        }
    }
    if [format!("局部变量{callback}"), format!("{callback}是局部变量"),
        format!("指针变量{callback}的地址"), format!("函数指针{callback}的地址")]
        .iter().any(|claim| compact.contains(claim)
            && !compact.contains(&format!("不是{claim}")) && !compact.contains(&format!("并非{claim}"))) {
        return Some(format!("{callback} 是固定源码中定义的函数，&{callback} 取得函数本身的地址。请区分函数与指针变量。"));
    }
    None
}

fn opening_error(m: &Material, d: &Draft) -> Option<String> {
    let (callee, value, callback) = local_facts::forwarded_callback(m)?;
    if d.introduction.matches(['？', '?']).count() > 1 {
        return Some("本篇只追踪一次调用，开场保留一个正文能回答的问题。".into());
    }
    if call_diagram::entry_lesson(m) {
        let trailing_answer = d.introduction.split_once(['？', '?']).is_some_and(|(_, tail)| {
            !tail.trim_matches(|c: char| c.is_whitespace() || "”」』".contains(c)).is_empty()
        });
        let compact: String = d.introduction.chars().filter(|c| !c.is_whitespace() && *c != '`').collect();
        let ambiguous = compact.contains(&format!("{}(", m.symbol))
            && ["时传入", "时传入的"].iter().any(|prefix| compact.contains(&format!("){prefix}&{callback}")));
        if trailing_answer || ambiguous {
            return Some(format!("只保留一个问句，把答案留给正文。分清调用者传给 {} 的参数和它交给 {callee} 的地址。可写「{} 把 &{callback} 传给 {callee} 时，{callback} 就执行了吗？」", m.symbol, m.symbol));
        }
    }
    let parts = d.introduction.split(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    for name in parts.filter(|name| name.contains('_') && identifier(name)) {
        if ![m.symbol.as_str(), callee, callback, value].contains(&name)
            && ![&d.explanation,&d.example_reason,&d.example_result].iter()
                .any(|s| crate::learn_cite::contains_word(s, name)) {
            return Some(format!("开场引出了正文没有解释的 {name}，请只问主例中的传参或返回问题。"));
        }
    }
    None
}

// Use the same evidence checks for full paragraphs and sentence repairs.
pub(super) fn prose_error(m: &Material, text: &str) -> Option<String> {
    if let Some(issue) = callback::guard::conflict(m, text) { return Some(issue); }
    if let Some(issue) = points::false_alternatives(m, text).or_else(|| points::retry_conflict(m, text)) {
        return Some(issue);
    }
    if call_diagram::cites_sample_return(m, text) {
        return Some("图下两处返回语句仅为举例，不能由它们推断各个条件落在哪行。请去掉示例行号，只解释直接返回或先调用备用函数再返回。具体分支留给后文。".into());
    }
    if let Some(reason) = callback_claim(m, text) {
        return Some(reason);
    }
    if let Some(reason) = article_findings::prose_literal_conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = return_facts::branches::article_conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = identifier_facts::position_conflict(m, None, None, text) {
        return Some(reason);
    }
    if let Some(reason) = null_return::prose_conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = selection::conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = macro_evidence::conflict(m, "", text) {
        return Some(reason);
    }
    if let Some(reason) = calculation_steps::context::path_conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = calculation_steps::return_conflict(&m.calculation_steps, text) {
        return Some(reason);
    }
    if let Some(reason) = article_batches::guard_conflict(m, None, text) {
        return Some(reason);
    }
    if let Some(reason) = article_batches::symbol_conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = article_batches::numeric_conflict(m, None, text) {
        return Some(reason.into());
    }
    if let Some(reason) = bit_transition::conflict(m, text) {
        return Some(reason.into());
    }
    use std::sync::LazyLock;
    static SPLIT_RANGE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"第[ \t]*[0-9]+[ \t]*[-–—~至][ \t]*[0-9]+[ \t]+[0-9]+[ \t]*行").unwrap()
    });
    if let Some(hit) = SPLIT_RANGE.find(text) {
        return Some(format!("源码范围“{}”的结束行包含两组数字，请按原文核对行号。", hit.as_str()));
    }
    static RECORD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"coverage\.(?:contrast\.)?observe\s*(?:记录|实测|测得)").unwrap()
    });
    if let Some(error) = repetition_error(text) {
        return Some(error.into());
    }
    if m.experiment.is_none() && RECORD.is_match(text) {
        return Some("观察目标是预期结果，不能当作运行记录。请直接描述预期现象。".into());
    }
    identifier_facts::line_conflict(m, text)
}

// Only an isolated editorial instruction at the end of authored input.
// Preserve quoted text, technical negation and byte-exact experiment records.
pub(super) fn clean_example_input(m: &Material, input: &str) -> Option<String> {
    let body = input.strip_suffix('。').unwrap_or(input);
    let (prefix, tail) = body.rsplit_once(['，', '；', '。'])?;
    // A description of a program that writes only a header can end with
    // the same negative clause. Require explicit example-group context.
    let prefix = prefix.trim_end();
    if !["互不叠加", "独立构造", "各组相互独立", "各组独立", "仅供推演", "仅供写作参考"]
        .iter().any(|marker| prefix.ends_with(marker))
        || !matches!(tail.trim(), "不写入正文" | "不要写入正文" | "无需写入正文" | "请勿写入正文")
        || prefix.contains(['“','”','「','」','`','"'])
        || m.experiment.is_some() || boundary::primary(m).is_some()
        || article_batches::generated_example(m).is_some_and(|g| g.example.example_input == input)
    {
        return None;
    }
    Some(format!("{prefix}。"))
}

pub(super) fn check_example_prose(
    material: &Material,
    input: &str,
    result: &str,
    reason: &str,
    issues: &mut article_repair::Failure,
) {
    if callback::continuation::decision::lookup_correction(material, None, reason).is_some() {
        issues.add("example_reason", "调用处只证明传入的值、局部指针类型和赋值关系，不能据此推断是否分配。");
    }
    if let Some(fix) = declaration::skipped_after_return(material, input, result) {
        issues.add("example_result", fix.reason);
    }
    if clean_example_input(material, input).is_some() {
        issues.add("example_input", "请删除示例输入末尾的写作指令，保留原有条件和数值。");
    }
    // C argument position does not establish evaluation order. Limit this
    // check to the two actual expressions of a proven forwarding call.
    if let Some((_, value, callback)) = local_facts::forwarded_callback(material) {
        let compact: String = reason.chars().filter(|c| !c.is_whitespace() && *c != '`').collect();
        let address = format!("&{callback}");
        for sentence in compact.split(['。', '！', '？']) {
            let Some((first, second)) = sentence.split_once("再取") else { continue };
            if (first.starts_with(&format!("先求{value}")) || first.starts_with(&format!("先取{value}")))
                && (second.starts_with(&address) || second.starts_with(&format!("函数{callback}的地址")))
            {
                issues.add("example_reason", "这里能确定实参的位置，不能据此断定 C 的求值先后。请用第一个实参、第二个实参分别说明值和函数地址。");
                break;
            }
        }
    }
    for (field, text) in [("example_reason", reason), ("example_input", input), ("example_result", result)] {
        if material.experiment.is_some() && field != "example_reason" {
            continue;
        }
        if let Some(error) = prose_error(material, text) {
            issues.add(field, error);
        }
    }
}

pub(super) fn check_body_prose(
    material: &Material,
    terms: &BTreeMap<String, String>,
    explanation: &str,
    self_check: &str,
    answer: &str,
    issues: &mut article_repair::Failure,
) {
    if call_diagram::entry_lesson(material) && material.callback_ctx.as_ref().is_none_or(|c| c.incoming.is_empty())
        && explanation.chars().count() > 380
    {
        issues.add("explanation", "入口讲解只保留为什么传地址、谁决定调用和结果如何返回。示例已交代实参，后续条件留给后文，请压缩到 380 字以内。");
    }
    for (field, text) in [("explanation", explanation), ("self_check", self_check), ("answer", answer)] {
        if let Some(error) = prose_error(material, text) {
            issues.add(field, error);
        }
    }
    // A structural glossary failure already targets the entire dictionary.
    if terms.iter().all(|(term, meaning)| !term.trim().is_empty() && article_text_error(meaning).is_none()) {
        let fixed = article_batches::GeneratedTerms::derive_for(material);
        let dispatches = review_calls::dispatch::material_facts(material, None);
        for (term, meaning) in terms {
            if fixed.as_ref().and_then(|t| t.definition(term)).is_some_and(|s| s != meaning) {
                issues.add(&format!("terms.{term}"), "该术语的释义由源码生成，请保留原定义");
            }
            if let Some(actual) = identifier_facts::family_label(material, terms, term, meaning) {
                issues.add(&format!("terms.{term}"), format!(
                    "术语键 {term} 与源码及释义中的标识符拼写不一致，请核对 {actual} 并保留已有定义。"
                ));
            }
            if let Some(error) = identifier_facts::glossary_key(material, term) {
                issues.add(&format!("terms.{term}"), error);
            }
            if term.contains("函数指针") && graph_language(&material.source_path).ok() == Some("c") {
                static WRONG_CALL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(||
                    regex::Regex::new(r"(?:调用(?:时)?(?:可用|写作|写成|使用|写)?|等价于)\s*`?\*\s*[a-zA-Z_]\w*\s*\(").unwrap());
                if WRONG_CALL.is_match(meaning) {
                    issues.add(&format!("terms.{term}"), "函数指针调用写成 fp(x) 或 (*fp)(x)，*fp(x) 会对调用结果解引用。可只讲含义。");
                }
            }
            if let Some(error) = callback_claim(material, meaning)
                .or_else(|| return_facts::branches::article_conflict(material, meaning))
                .or_else(|| identifier_facts::conflict(material, term))
                .or_else(|| identifier_facts::position_conflict(material, Some(term), None, meaning))
                .or_else(|| dispatches.iter().find_map(|fact| fact.conflict(&format!("terms.{term}"), meaning)))
                .or_else(|| null_return::conflict(material, term, meaning))
                .or_else(|| macro_evidence::conflict(material, &format!("terms.{term}"), meaning))
                .or_else(|| article_batches::guard_conflict(material, Some(term), meaning))
                .or_else(|| article_batches::symbol_conflict(material, meaning)) {
                issues.add(&format!("terms.{term}"), error);
            }
            if let Some(error) =
                article_batches::numeric_conflict(material, Some(term), meaning)
                    .or_else(|| repetition_error(meaning))
                    .or_else(|| bit_transition::conflict(material, meaning))
            {
                issues.add(&format!("terms.{term}"), error);
            }
        }
    }
}

// A standalone comment terminator followed immediately by a closing
// brace has a fixed structural explanation in the initial draft.
// A reviewed refinement may add the opening line and function name.
pub(super) fn structural_note(m: &Material, line: usize) -> Option<&'static str> {
    let index = line.checked_sub(m.start_line)?;
    let source = m.code.get(index)?.trim();
    let tail = source.strip_suffix("*/")?;
    if !(tail.starts_with('*') || tail.starts_with("/*"))
        || tail.contains("*/")
        || m.code.get(index + 1)?.trim() != "}"
    {
        return None;
    }
    Some("本行结束块注释，下一行的右花括号才结束代码块。")
}

pub(super) fn note_error(m: &Material, line: usize, note: &str) -> Option<String> {
    if callback::continuation::decision::lookup_correction(m, Some(line), note).is_some() {
        return Some("按声明写出指针类型与赋值关系，避免从布尔实参推断被调函数的分配行为。".into());
    }
    callback_claim(m, note)
        .or_else(|| return_facts::branches::article_conflict(m, note))
        .or_else(|| identifier_facts::position_conflict(m, None, Some(line), note))
        .or_else(|| null_return::prose_conflict(m, note))
        .or_else(|| macro_evidence::conflict(m, &format!("notes.{line}"), note))
        .or_else(|| locations::conflict(m, note))
        .or_else(|| article_batches::guard_conflict(m, None, note))
        .or_else(|| article_findings::note_literal_conflict(m, line, note))
        .or_else(|| identifier_facts::note_call_conflict(m, line, note))
        .or_else(|| article_batches::symbol_conflict(m, note))
        .or_else(|| note_text_error(m, line, note).map(str::to_owned))
}

fn note_text_error(m: &Material, line: usize, note: &str) -> Option<&'static str> {
    if let Some(reason) = bit_transition::conflict(m, note) {
        return Some(reason);
    }
    if !(m.start_line..m.start_line + m.code.len()).contains(&line) {
        return Some("不在主引文内，请移除该行讲解");
    }
    let index = line - m.start_line;
    let source = m.code[index].trim();
    let note = note.trim_start();
    let claim = ["本行是", "本行为", "这一行是", "本行"]
        .into_iter()
        .find_map(|prefix| note.strip_prefix(prefix))
        .unwrap_or(note)
        .trim_start();
    if !source.is_empty() && claim.strip_prefix("空行").is_some_and(|tail| {
        tail.is_empty() || tail.starts_with(['，', '。', '、', ',', '；', ' '])
    }) {
        return Some("本行有源码，不能标为空行，请按当前行重新解释");
    }
    // Check literal declarations only when the note attributes them to this line.
    if let Some((prefix, rest)) = note.split_once("包含") {
        let local = ["", "本行", "本行还"];
        let literal = rest.trim_start().trim_start_matches('`');
        if local.contains(&prefix.trim()) || prefix.ends_with("续行，") {
            for other in [index.checked_sub(1), Some(index + 1)]
                .into_iter()
                .flatten()
                .filter_map(|i| m.code.get(i))
            {
                let decl = other.trim().trim_end_matches(") {").trim_end_matches(',');
                if decl.split_whitespace().count() >= 2
                    && decl.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ' ' | '*'))
                    && !source.contains(decl)
                    && literal.strip_prefix(decl).is_some_and(|tail| {
                        !tail.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                    })
                {
                    return Some("所述声明在相邻行，请按当前行重新解释");
                }
            }
        }
    }
    if review_calls::call_note(m, line).is_some_and(|fixed| fixed != note) {
        return Some("该行讲解由固定源码生成，请保留原文");
    }
    if structural_note(m, line).is_some() {
        let (current, following) = note
            .split_once(['，', '。', '；', ',', ';'])
            .unwrap_or((note, ""));
        let close = |s: &str| {
            ["括号", "函数体", "代码块", "}"]
                .iter()
                .any(|token| s.contains(token))
        };
        let next_line = format!("{} 行", line + 1);
        if !current.contains("注释")
            || close(current)
            || (close(following)
                && !["下一行", "下行", "其后", "随后", next_line.as_str()]
                    .iter()
                    .any(|s| following.contains(s)))
        {
            return Some("本行结束块注释，单独的右花括号属于下一行");
        }
    }
    article_batches::numeric_conflict(m, None, note).or_else(|| article_text_error(note)).or_else(|| repetition_error(note)).or_else(|| {
        (m.experiment.is_none() && measurement_claim(note).is_some())
            .then_some("缺少实测记录，请按源码解释")
    })
}

// Apply additional submission rules before review and again at publication.
// Existing offline receipts continue to use their original draft checks.
pub(super) fn check_submission(draft: &Draft, m: &Material) -> Result<(), article_repair::Failure> {
    let mut failures = check_fields(draft, m);
    if let Some(error) = opening_error(m, draft) {
        failures.add("introduction", error);
    }
    if let Err(reason) = callback::check_body(m, &draft.followups, &draft.explanation) {
        failures.add("explanation", reason);
    }
    if let Some(answer) = article_batches::stale_answer(m, draft) {
        failures.add("answer", format!("请沿用主例自测的推演结果「{answer}」"));
    }
    if let Some(formula) = article_batches::Formula::derive_for(m) {
        formula.check(m, draft, &mut failures);
    }
    // Prerequisites may be reordered or belong to this same chapter.
    if ["上一章", "前一章", "上章"].iter().any(|prefix| draft.introduction.trim_start().starts_with(prefix)) {
        failures.add("introduction", "先修关系无法证明章节相邻，请用先修篇标题或前文衔接");
    }
    check_example_prose(m, &draft.example_input, &draft.example_result, &draft.example_reason, &mut failures);
    check_body_prose(m, &draft.terms, &draft.explanation, &draft.self_check, &draft.answer, &mut failures);
    for (field, text) in [("introduction", &draft.introduction), ("recap", &draft.recap)] {
        if let Some(error) = prose_error(m, text) {
            failures.add(field, error);
        }
    }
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
    fn opening_separates_the_two_calls_and_leaves_the_answer_for_the_body() {
        let (m, mut d) = points::tests::fixture();
        for text in ["调用 alloc(64) 时传入 &slow，是否已经执行？", "传入 &slow 时会执行吗？它只是作为地址传给 dispatch。"] {
            d.introduction = text.into();
            assert!(opening_error(&m, &d).is_some());
        }
        d.introduction = "alloc 把 &slow 传给 dispatch 时，slow 就执行了吗？".into();
        assert_eq!(opening_error(&m, &d), None);
    }

    #[test]
    fn callback_lesson_stays_within_the_explained_call() {
        let mut m = material();
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        m.local_facts.insert(42, local_facts::Fact::CallbackReturn {
            callee: "dispatch".into(), value:"size".into(), callback:"slow".into(), definition_line: 20,
        });
        draft.introduction = "为什么还要执行 allocate_body？".into();
        assert!(opening_error(&m, &draft).unwrap().contains("allocate_body"));
        draft.introduction = "调用 dispatch 时传入什么？".into();
        assert!(opening_error(&m, &draft).is_none());
        assert!(callback_claim(&m, "把局部变量 slow 的地址传入").is_some());
        assert!(callback_claim(&m, "slow 是函数，不是局部变量。").is_none());
        assert!(callback_claim(&m, "第二个实参是 &slow，而对变量取地址只是拿到函数的位置，不会执行函数。").is_some());
        assert!(callback_claim(&m, "&slow 不是对变量取地址得到函数地址。").is_none());
        assert!(callback_claim(&m, "&slow 是对变量取地址得到函数地址吗？").is_none());
        assert!(callback_claim(&m, "&slow 是对函数名取地址。对变量取地址得到变量的地址。").is_none());
        let order = |text| {
            let mut issue = article_repair::Failure::default();
            check_example_prose(&m, "给定一个大小", "返回调用结果", text, &mut issue);
            issue.finish()
        };
        assert!(order("先求 size 的值 64；再取函数 slow 的地址 &slow。").is_err());
        assert!(order("第一个实参为 size，第二个实参为 &slow。").is_ok());
        let mut failure = article_repair::Failure::default();
        check_body_prose(&m, &BTreeMap::new(), "传入 &slow 就会立即调用 slow。",
            "哪个参数发生变化？", "只有第一个实参发生变化。", &mut failure);
        let rejection = failure.batch_rejection();
        assert_eq!(rejection.issues.len(), 1);
        assert_eq!(rejection.issues[0].path, "/explanation");
        for text in ["传入 &slow 就会立即调用 slow？", "传入 &slow 不等于调用 slow。", "误解是传入 &slow 等于调用 slow。"] {
            assert!(callback_claim(&m, text).is_none());
        }
        let check = |meaning: &str| {
            let mut issues = article_repair::Failure::default();
            check_body_prose(&m, &BTreeMap::from([("函数指针".into(),meaning.into())]),
                "用传入的地址调用后备函数。","哪个参数发生变化？","只有第一个实参发生变化。",&mut issues);
            issues.finish()
        };
        assert!(check("调用时可用 *fp(args) 或 fp(args)").is_err());
        assert!(check("调用时可用 (*fp)(args) 或 fp(args)").is_ok());
    }

    #[test]
    fn block_comments_crossing_the_excerpt_do_not_consume_note_slots() {
        let raw = "void f() { /* begin\n * 中文解释\n */ int x = 1;\n const char *s = \"/* not a comment */\";\n /* only comment */\n return; }";
        let mut m = material();
        m.source_path = "sample.c".into();
        m.start_line = 2;
        m.code = raw.lines().skip(1).map(str::to_owned).collect();
        let original = json!(m);
        m.comment_only_lines = comment_only_lines(&m, raw);
        assert_eq!(json!(m), original);
        assert_eq!(required_note_lines(&m).collect::<Vec<_>>(), [3, 4, 6]);
        assert!(comment_only_lines(&m, &raw.replace("中文解释", "other")).is_empty());
    }

    #[test]
    fn result_uses_only_declared_reading_checks_and_never_splits_a_contrast() {
        let entry = |key: &str| {
            json!({"key":key,"title":key,"question":"什么条件触发？",
            "source":{"path":"a.c","symbol":key,"start":1,"end":2},
            "write_after":[],"coverage":{"stages":["branch"],"condition":"缓存命中","observe":"直接返回",
                "contrast":{"condition":"缓存未命中","observe":"申请内存"}}})
        };
        let mut big = entry("big");
        big["coverage"]["contrast"]["observe"] = json!("内存".repeat(READING_BYTES));
        let mut end = entry("end");
        end["after"] = json!(["big", "first"]);
        end["coverage"]["stages"] = json!(["state", "result"]);
        let outline: Outline = serde_json::from_value(json!({"title":"书","promise":"跟踪请求",
            "parts":[{"title":"开始","goal":"运行","chapters":[{"key":"intro","title":"入口","goal":"验证",
            "articles":[big,entry("other"),entry("first"),end]}]}]})).unwrap();
        let mut result = outline_articles(&outline).last().unwrap().clone();
        assert!(result.writing_dependencies().is_empty());
        let plan = reading_plan(&outline, &result).unwrap().unwrap();
        assert_eq!(plan.omitted, 1);
        assert!(compact(&plan).unwrap().len() <= READING_BYTES);
        assert_eq!(plan.checks.len(), 1);
        assert_eq!(plan.checks[0].key, "first");
        assert_eq!(
            plan.checks[0].contrast.as_ref().unwrap().observe,
            "申请内存"
        );
        result.coverage.as_mut().unwrap().stages = vec!["state".into()];
        assert!(reading_plan(&outline, &result).unwrap().is_none());
        result.write_after = Some(vec!["first".into()]);
        let plan = reading_plan(&outline, &result).unwrap().unwrap();
        assert_eq!(plan.keys().collect::<Vec<_>>(), ["first"]);
        assert_eq!(plan.omitted, 0);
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
        assert_eq!(inferred["evidence"]["example_result"], json!(["code", "coverage.observe"]));
        assert_eq!(
            inferred["evidence"]["example_input"],
            json!(["coverage.condition", "fixed_arguments"])
        );
        assert_eq!(
            inferred["evidence"]["example_reason"],
            json!(["code", "coverage.contrast", "fixed_arguments"])
        );
        m.calculation_steps = serde_json::from_value(json!([{
            "function":"alloc","definition":{"start":40,"end":45,"returns":[44]},
            "steps":[{"line":44,"when":["(x)"],"action":"执行 `return value;`"}]
        }])).unwrap();
        assert_eq!(build(&m)["evidence"]["example_result"],
            json!(["code","coverage.observe","calculation_steps","coverage.condition"]));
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
    fn measured_fields_are_read_only_only_while_matching_the_record() {
        let mut m = material();
        m.experiment = Some(
            serde_json::from_value(json!({
                "article":"book/ch/alloc","revision":"abc","probe_sha256":"a".repeat(64),
                "input":"1","result":"64"
            }))
            .unwrap(),
        );
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["notes"] = json!({});
        draft["example_input"] = json!("1");
        draft["example_result"] = json!("64");
        vars.insert("material".into(), compact(&m).unwrap());
        vars.insert("article_draft".into(), draft.to_string());
        let raw = &vars["article_draft"];
        let view: Value =
            decode(&article_repair::separate_source_notes(&vars, raw).unwrap()).unwrap();
        let allowed = view["editable_targets"].as_array().unwrap();
        for field in ["example_input", "example_result"] {
            assert!(!allowed.contains(&json!(field)));
            let review = article_findings::normalize(&format!(
                "VERDICT: REJECT\nFIX: {field} | 改成另一个值"
            ))
            .unwrap();
            assert!(article_repair::review_conflict(&vars, &review).is_some());
            assert!(article_findings::filter_rejection(&vars, &review).is_none());
            assert!(article_repair::Repair::prepare(&vars, &review).is_err());
        }
        assert!(allowed.contains(&json!("example_reason")));
        draft["example_result"] = json!("65");
        let o = ArticleContract::example_ownership(&m, &draft);
        assert!(o.input.is_some() && o.result.is_none());
        m.experiment = None;
        let ordinary = ArticleContract::example_ownership(&m, &draft);
        assert!(ordinary.input.is_none() && ordinary.result.is_none());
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
    fn exact_loops_preserve_distinct_branches_and_fixed_experiment_output() {
        let sentence = "只有缓存未命中时才会请求补货";
        assert!(repetition_error(&format!("先看条件。{sentence}。 {sentence}。再看结果")).is_some());
        assert!(repetition_error(&sentence.repeat(3)).is_some());
        assert!(repetition_error("缓存命中时直接返回已分配的对象。缓存未命中时不能直接返回已分配的对象。").is_none());
        assert!(repetition_error("依次读出 0 0 0 0 0 0 0 0 0 0 0 0").is_none());
        let mut m = material();
        let repeated = sentence.repeat(3);
        m.experiment = Some(serde_json::from_value(json!({"article":"book/ch/alloc","revision":"abc",
            "probe_sha256":"a".repeat(64),"input":repeated,"result":repeated})).unwrap());
        let mut failures = article_repair::Failure::default();
        check_example_prose(&m, &repeated, &repeated, &repeated, &mut failures);
        assert!(failures.rejection().contains(r#"TARGETS: ["example_reason"]"#));
    }

    #[test]
    fn ambiguous_end_line_is_rejected_without_guessing_a_replacement() {
        let m = material();
        assert!(prose_error(&m, "条件见第 191–204 0 行。").unwrap().contains("结束行"));
        for ok in ["见第 191–204 行。", "第 191 至 204 行，共 14 行。", "区间 0-10 2 行"] {
            assert!(prose_error(&m, ok).is_none());
        }
    }

    #[test]
    fn prose_cites_only_resolvable_neighboring_expressions() {
        let mut m = material();
        assert!(prose_error(&m, "进入第43行 if(x) 真分支").unwrap().contains("第42行"));
        assert!(prose_error(&m, "第42行 if (x) 真分支").is_none());
        assert!(prose_error(&m, "第43行 if(y) 真分支").is_none());
        assert!(prose_error(&m, "第500行 if(x) 真分支").is_none());
        assert!(prose_error(&m, "coverage.observe 记录缓存命中").is_some());
        assert!(prose_error(&m, "检查 coverage.observe 的值").is_none());
        m.supporting_evidence.push(serde_json::from_value(json!({
            "source":{"path":"other.h","symbol":"test","start":43,"end":43},
            "code":["if (x) {"]})).unwrap());
        assert!(prose_error(&m, "进入第43行 if(x) 真分支").is_none());
        m.supporting_evidence.push(serde_json::from_value(json!({
            "source":{"path":"alloc.h","symbol":"fastpath","start":327,"end":328},
            "code":["    if (tcache_success) {", "        fastpath_success_finish(tsd);"]})).unwrap());
        assert!(prose_error(&m, "进入第328行 if(tcache_success) 真分支").unwrap().contains("第327行"));
    }

    #[test]
    fn line_notes_reject_shifted_parameters_and_spurious_blank_lines() {
        let mut m = material();
        m.code = vec!["    int count,".into(), "    bool *success) {".into(), "".into()];
        let line = m.start_line;
        let note = "形参列表续行，包含 bool *success 及左花括号";
        assert!(note_error(&m, line, note).is_some());
        assert!(note_error(&m, line + 1, note).is_none());
        assert!(note_error(&m, line, "下一行包含 bool *success").is_none());
        assert!(note_error(&m, line + 1, "空行，无内容").is_some());
        assert!(note_error(&m, line + 1, "本行不是空行").is_none());
        assert!(note_error(&m, line + 2, "空行，无内容").is_none());
    }

    #[test]
    fn closing_brace_claim_must_match_the_actual_line() {
        let mut m = material();
        m.code = vec![" * 错误。 */".into(), "}".into()];
        let claim = "代码块结束的花括号，标示函数体到此结束。";
        assert!(note_error(&m, m.start_line, claim).is_some());
        assert!(note_error(&m, m.start_line + 1, claim).is_none());
        assert!(
            note_error(
                &m,
                m.start_line,
                "该行是 return 语句之后函数的右花括号，表示本函数在此结束。"
            )
            .is_some()
        );
        assert!(note_error(&m, m.start_line, "函数体结束，收到什么返回值就返回什么。").is_some());
        assert!(
            note_error(
                &m,
                m.start_line,
                "该行结束上述注释，并闭合分配函数的函数体。"
            )
            .is_some()
        );
        assert!(
            note_error(
                &m,
                m.start_line,
                "本行闭合前面的块注释，其后的右花括号即函数结束。"
            )
            .is_none()
        );
        let fixed = structural_note(&m, m.start_line).unwrap();
        assert!(note_error(&m, m.start_line, fixed).is_none());
        m.code[0] = "return x; /* comment */".into();
        assert!(structural_note(&m, m.start_line).is_none());
        m.code.pop();
        assert!(structural_note(&m, m.start_line).is_none());
    }

    #[test]
    fn ungrounded_names_are_scoped_to_the_contributing_field() {
        let m = material();
        let text = "根据源码推演预期结果";
        let base = json!({"terms":{"术语":"解释"},"notes":{"42":text,"44":text},"introduction":text,"explanation":text,
            "example_input":text,"example_result":text,"example_reason":text,"recap":text,"self_check":text,"answer":text});
        for (path, field) in [
            ("/introduction","introduction"), ("/explanation","explanation"), ("/recap","recap"),
            ("/example_input","example_input"), ("/example_reason","example_reason"),
            ("/example_result","example_result"), ("/self_check","self_check"), ("/answer","answer"),
            ("/terms/术语","terms.术语"), ("/notes/42","notes.42"),
        ] {
            let mut value = base.clone();
            *value.pointer_mut(path).unwrap() = json!("根据 foreignWorker() 返回的值判断");
            let draft: Draft = serde_json::from_value(value.clone()).unwrap();
            let failure = check_submission(&draft, &m).unwrap_err();
            assert!(failure.only_field(field), "{path}: {}", failure.reason());
            assert!(validate_draft(&value.to_string(), &m).unwrap_err().contains("foreignWorker"));
        }
        let mut fabricated = base.clone();
        fabricated["terms"]["missing_entry"] = json!("本篇额外引入的词条");
        assert!(validate_draft(&fabricated.to_string(), &m).unwrap_err().contains("missing_entry"));
        let references = identifier_facts::References::new(&m);
        assert!(references.conflict("从 UNKNOWN_FLAG 读取配置").is_some());
        assert!(references.conflict("介绍 GitHub 和 HTTP").is_none());
        assert!(references.conflict("调用 knownWorker (x)").is_some());
    }

    #[test]
    fn reject_hidden_notes_and_unsupported_measurements() {
        let m = material();
        let text = "根据源码推演预期结果";
        let mut draft = validate_draft(&json!({"terms":{"术语":"解释"},"notes":{"42":text,"44":text},"introduction":text,"explanation":text,
            "example_input":text,"example_result":text,"example_reason":text,"recap":text,"self_check":text,"answer":text}).to_string(),&m).unwrap();
        check_submission(&draft, &m).unwrap();
        draft.introduction = "当前文件的入口如何分配内存？".into();
        check_submission(&draft, &m).unwrap();
        draft.introduction = "以前文对入口的观察为衔接，看看本次调用。".into();
        assert!(check_submission(&draft, &m).unwrap_err().only_field("introduction"));
        let mut with_prior = material();
        with_prior.previous.push("函数的入口".into());
        check_submission(&draft, &with_prior).unwrap();
        draft.introduction = "从 foreign_worker 场景切入主例。".into();
        draft.terms.insert("foreign_worker".into(), "额外的名字".into());
        assert!(check_submission(&draft, &m).unwrap_err().reason().contains("foreign_worker"));
        assert!(validate_draft(&compact(&draft).unwrap(), &m).is_err());
        let mut linked = material();
        linked.previous.push("先修篇 foreign_worker".into());
        assert!(identifier_facts::References::new(&linked).conflict(&draft.introduction).is_none());
        linked.previous.clear();
        linked.local_call_context.push(json!({"definition":{"code":["int foreign_worker(void);"]}}));
        assert!(identifier_facts::References::new(&linked).conflict(&draft.introduction).is_none());
        assert!(identifier_facts::References::new(&linked).conflict("先看 source_path 的含义").is_some());
        assert!(identifier_facts::References::new(&linked).conflict("只读 size_t 和普通中文").is_none());
        draft.terms.remove("foreign_worker");
        draft.introduction = text.into();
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
