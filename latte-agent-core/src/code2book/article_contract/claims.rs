//! Evidence checks shared by each writing batch and the assembled article.
use super::*;

pub(in crate::code2book) fn measurement(m: &Material, text: &str) -> Option<String> {
    if m.experiment.is_some() {
        return None;
    }
    let mark = measurement_claim(text)?;
    Some(format!(
        "其中的“{mark}”缺少本篇固定版本的实验记录。请改写为源码推演的预期结果，运行状态由系统标注。"
    ))
}

// Scope belongs to a particular input/result pair. Do not apply a prediction
// from a different example, or treat a question as an assertion.
pub(in crate::code2book) fn body_scope(
    m: &Material,
    input: &str,
    result: &str,
    explanation: &str,
    answer: &str,
    terms: &BTreeMap<String, String>,
    issues: &mut article_repair::Failure,
) {
    for (field, text) in [("explanation", explanation), ("answer", answer)] {
        if let Some(reason) = calculation_steps::context::scope_conflict(m, input, result, text) {
            issues.add(field, reason);
        }
    }
    for (term, meaning) in terms {
        if let Some(reason) = calculation_steps::context::scope_conflict(m, input, result, meaning)
        {
            issues.add(&format!("terms.{term}"), reason);
        }
    }
}

// Only contradict an explicit direct invocation at the proven return site.
// A call inside the callee, even on the same path, is outside this proof.
pub(in crate::code2book) fn invocation(m: &Material, text: &str) -> Option<String> {
    let worked_example::Proof::Forward {
        call_line,
        callee,
        callback,
        ..
    } = m.branch_prediction.as_ref()?
    else {
        return None;
    };
    if !text.contains(callback) || !text.contains("调用") {
        return None;
    }
    static DIRECT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:第\s*(?<line>[0-9]+)\s*行|(?:表达式\s*)?&(?<address>[a-zA-Z_]\w*))\s*",
            r"(?:会|就|已|已经)?(?:直接|立即)?调用(?:了)?\s*(?<name>[a-zA-Z_][a-zA-Z_0-9]*)",
            r"(?:\([^()]*\))?$"
        ))
        .unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        let Some(c) = DIRECT.captures(sentence.trim()) else {
            continue;
        };
        if &c["name"] != callback {
            continue;
        }
        let same_line = c
            .name("line")
            .and_then(|n| n.as_str().parse::<usize>().ok())
            == Some(*call_line);
        let same_address = c.name("address").is_some_and(|n| n.as_str() == callback);
        if same_line || same_address {
            return Some(format!("第 {call_line} 行直接调用的是 {callee}。&{callback} 仅传入地址，无法据此确认回调执行。"));
        }
    }
    None
}
