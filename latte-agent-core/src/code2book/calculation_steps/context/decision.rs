//! A call followed by a boolean guard proves a conditional outcome.
//! Passing an address alone never proves that the callee writes it.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Decision {
    callee: String,
    call_line: usize,
    flag: String,
    guard_line: usize,
    return_when: bool,
    return_line: usize,
    returned: String,
}

fn named(raw: &str, n: Node<'_>) -> Option<String> {
    (n.kind() == "identifier").then(|| raw[n.byte_range()].to_owned())
}

pub(super) fn extract(raw: &str, guard: Node<'_>, source: &Source) -> Option<Decision> {
    if guard.child_by_field_name("alternative").is_some() {
        return None;
    }
    let block = guard.parent()?;
    if block.kind() != "compound_statement" {
        return None;
    }
    let condition = guard.child_by_field_name("condition")?.named_child(0)?;
    if condition.kind() != "binary_expression" {
        return None;
    }
    let flag = named(raw, condition.child_by_field_name("left")?)?;
    let literal = &raw[condition.child_by_field_name("right")?.byte_range()];
    let op = &raw[condition.child_by_field_name("operator")?.byte_range()];
    let return_when = match (op, literal) {
        ("==", "true") | ("!=", "false") => true,
        ("==", "false") | ("!=", "true") => false,
        _ => return None,
    };
    let mut exit = guard.child_by_field_name("consequence")?;
    if exit.kind() == "compound_statement" {
        let children = argument_paths::children(exit)?;
        let [only] = children.as_slice() else {
            return None;
        };
        exit = *only;
    }
    if exit.kind() != "return_statement" || exit.end_position().row >= source.end {
        return None;
    }
    let value = exit.named_child(0)?;
    if !matches!(
        value.kind(),
        "identifier" | "null" | "number_literal" | "true" | "false"
    ) {
        return None;
    }
    let previous = guard.prev_named_sibling()?;
    let call_line = previous.start_position().row + 1;
    if previous.kind() != "expression_statement" || call_line < source.start {
        return None;
    }
    let mut call = previous.named_child(0)?;
    if call.kind() == "assignment_expression" {
        if &raw[call.child_by_field_name("operator")?.byte_range()] != "="
            || named(raw, call.child_by_field_name("left")?)? == flag
        {
            return None;
        }
        call = call.child_by_field_name("right")?;
    }
    if call.kind() != "call_expression" {
        return None;
    }
    let callee = named(raw, call.child_by_field_name("function")?)?;
    let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
    if !args.iter().any(|arg| {
        arg.kind() == "pointer_expression"
            && raw[arg.byte_range()].split_whitespace().collect::<String>() == format!("&{flag}")
    }) {
        return None;
    }
    // A non-boolean flag can have values other than 0 and 1.
    let declared = argument_paths::children(block)?
        .into_iter()
        .take_while(|stmt| stmt.start_byte() < previous.start_byte())
        .any(|stmt| {
            stmt.kind() == "declaration"
                && stmt
                    .child_by_field_name("type")
                    .is_some_and(|ty| matches!(&raw[ty.byte_range()], "bool" | "_Bool"))
                && stmt
                    .child_by_field_name("declarator")
                    .and_then(|d| named(raw, d))
                    .as_deref()
                    == Some(&flag)
        });
    declared.then(|| Decision {
        callee,
        call_line,
        flag,
        guard_line: guard.start_position().row + 1,
        return_when,
        return_line: exit.start_position().row + 1,
        returned: raw[value.byte_range()].to_owned(),
    })
}

impl Decision {
    pub(super) fn relevant(&self, m: &Material) -> bool {
        let Some(c) = &m.coverage else { return false };
        let mentions = |s: &str| {
            s.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .any(|word| word == self.flag)
        };
        m.experiment.is_none()
            && c.contrast.is_none()
            && c.expected.is_none()
            && mentions(&m.question)
            && mentions(&c.observe)
            && !mentions(&c.condition)
            && article_text_error(&c.condition).is_none()
    }
}

pub(in crate::code2book) fn return_note(m: &Material, line: usize) -> Option<String> {
    let d = selected(m)?;
    let source = m.code.get(line.checked_sub(m.start_line)?)?;
    if d.return_line != line || source.trim() != format!("return {};", d.returned) {
        return None;
    }
    Some(format!(
        "第 {} 行检查的 {} 为 {} 时，当前函数在这里直接返回 {}，后面的语句不再执行。",
        d.guard_line, d.flag, d.return_when, d.returned
    ))
}

fn selected(m: &Material) -> Option<&Decision> {
    let guide = m.calculation_steps.first()?;
    let [d] = guide.definition.as_ref()?.decisions.as_slice() else {
        return None;
    };
    if guide.function != m.symbol || !d.relevant(m) {
        return None;
    }
    Some(d)
}

impl Decision {
    // When the predicate inverts the flag, a bare "为真" after the
    // comparison has two possible antecedents with opposite outcomes.
    fn ambiguous_comparison(&self, plain: &str) -> bool {
        if self.return_when {
            return false;
        }
        static GUARD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"([a-zA-Z_][a-zA-Z_0-9]*)(?:==false|!=true)[)）]?(?:判断)?[：:，,]为(?:真|假|true|false)").unwrap()
        });
        GUARD.captures_iter(plain).any(|c| c[1] == self.flag)
    }

    fn result(&self) -> String {
        let Self {
            flag,
            guard_line,
            return_when,
            return_line,
            returned,
            ..
        } = self;
        let other = !return_when;
        format!("若执行到第 {guard_line} 行，按此时的 {flag} 分两种情况。值为 {return_when} 时，第 {return_line} 行返回 {returned}；值为 {other} 时，跳过这条返回语句，继续执行。")
    }
}

pub(in crate::code2book) fn prediction(m: &Material) -> Option<(String, String, Value)> {
    let d = selected(m)?;
    let Decision {
        callee,
        call_line,
        flag,
        guard_line,
        return_line,
        ..
    } = d;
    let reason = format!("第 {call_line} 行调用 {callee}，传入的是 {flag} 的地址。调用返回后，第 {guard_line} 行检查 {flag}。要区分两条路径，需记录此时的值，再核对是否执行第 {return_line} 行的返回语句。这里推演两种结果，并未实测该标志的值。");
    Some((d.result(), reason, json!(d)))
}

// Scope claims concern the whole example, not a local walkthrough of
// one branch. Bind them only to the exact pair emitted by this engine.
pub(in crate::code2book) fn scope_conflict(
    m: &Material,
    input: &str,
    result: &str,
    text: &str,
) -> Option<String> {
    let d = selected(m)?;
    if input != m.coverage.as_ref()?.condition || result != d.result() {
        return None;
    }
    static EXCLUSIVE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:本例|本示例|本次示例|这个例子|该示例|主例子|主示例)(?:只|仅|仅仅)(?:推演|覆盖|考虑|讨论|包含|展示|演示|分析|走)(?:了)?(.+)$").unwrap()
    });
    for sentence in text.split(['。', '！', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」']) {
            continue;
        }
        let plain = sentence.replace([' ', '\t', '`'], "");
        if d.ambiguous_comparison(&plain) {
            return Some(format!(
                "第 {} 行的条件与 {} 的真假相反。请指明是条件成立还是标志为真。{} 为 false 时才执行第 {} 行的返回语句。",
                d.guard_line, d.flag, d.flag, d.return_line
            ));
        }
        let Some(c) = EXCLUSIVE.captures(&plain) else {
            continue;
        };
        let claim = c[1].split(['，', ',']).next().unwrap_or_default();
        // Keep lists ("flag 为 true 或 false") and other identifiers out
        // of a single-branch assertion, even when the flag is not repeated.
        let token = |value: &str| {
            plain
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .any(|word| word == value)
        };
        let one_value = token("true") != token("false");
        let assigned = claim.match_indices(&d.flag).any(|(i, _)| {
            !claim[..i].ends_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
                && ["为", "==", "="].iter().any(|op| {
                    claim[i + d.flag.len()..]
                        .strip_prefix(op)
                        .is_some_and(|s| s.starts_with("true") || s.starts_with("false"))
                })
        });
        if (one_value && assigned) || matches!(claim, "一种情况" | "一条路径" | "一个分支")
        {
            return Some(format!("主示例同时推演了 {} 为 true 和 false 的路径。第 {} 行的条件在该标志为 {} 时成立，第 {} 行返回 {}。若只讲其中一条路径，请限定为该分支，保留主示例的两种结果。",d.flag,d.guard_line,d.return_when,d.return_line,d.returned));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "int choose(void) {\n bool ready;\n int value;\n value = load(&ready);\n if (ready == false) {\n  return 0;\n }\n return value;\n}";

    fn material(raw: &str) -> Material {
        let mut m: Material = serde_json::from_value(json!({
            "revision":"abc","title":"结果","question":"如何判断 ready 的值？","chapter_goal":"比较分支",
            "previous":[],"code":raw.lines().skip(3).take(4).collect::<Vec<_>>(),
            "start_line":4,"source_path":"a.c","symbol":"choose",
            "coverage":{"condition":"设置输入后调用加载操作","observe":"观察 ready 与返回路径","stages":["state"]},
            "article_contract":{"version":1,"example_mode":"prediction","evidence":{
                "example_input":["coverage.condition"], "example_reason":["calculation_steps"]}}
        })).unwrap();
        let source = Source {
            path: "a.c".into(),
            symbol: "choose".into(),
            start: 4,
            end: 7,
            definition: Some(Definition { start: 1, end: 9 }),
        };
        include(raw, &source, &mut m);
        m
    }

    #[test]
    fn only_a_bound_example_owns_the_two_paths_and_the_repair_is_local() {
        let m = material(RAW);
        let e = json!(article_batches::generated_example(&m).unwrap().example);
        let input = e["example_input"].as_str().unwrap();
        let result = e["example_result"].as_str().unwrap();
        let bad = "本例只推演成功（ready 为 true）时进入后续分支的状态。";
        for text in [
            bad,
            "主示例仅覆盖 ready == false 的情况。",
            "本例只包含一条路径。",
            "第 5 行用 ready == false 判断：为假说明已经处理过，为真说明成功。",
            "检查 ready != true，为 true 时返回。",
        ] {
            assert!(scope_conflict(&m, input, result, text).is_some(), "{text}");
        }
        for text in [
            "这里仅分析 ready 为 true 的分支。",
            "检查 ready == false：条件成立时返回，否则继续。",
            "检查 ready == false，标志为 true 时继续。",
            "检查 other_ready == false，为真时返回。",
            "检查 ready == false 这个表达式，为真时返回。",
            "本例只推演 ready 为 true 的情况吗？",
            "本例只推演 other_ready 为 true 的情况。",
            "本例只推演 ready 为 true 和 ready 为 false 两条路径。",
            "本例不会只推演 ready 为 true 的情况。",
            "本例只推演 ready 为 true 或 false 的情况。",
        ] {
            assert!(scope_conflict(&m, input, result, text).is_none(), "{text}");
        }
        assert!(scope_conflict(&m, "假设某个特定值", result, bad).is_none());
        assert!(scope_conflict(&m, input, "另一个示例的结果", bad).is_none());
        let text = format!("先读调用。{bad}最后核对返回值。");
        let edit = sentence::Edit::example_scope(&m, input, result, &text).unwrap();
        let fixed = edit
            .apply(&text, "这里仅分析 ready 为 true 的分支。")
            .unwrap();
        assert_eq!(
            fixed,
            "先读调用。这里仅分析 ready 为 true 的分支。最后核对返回值。"
        );
        assert!(sentence::Edit::example_scope(&m, input, result, &text.repeat(2)).is_none());
        let feedback = |advice: &str| {
            format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「先读调用」「load(&ready)」影响：错误。建议：{advice}")
        };
        assert!(article_findings::evidence::repair_conflict(&m, &e, &feedback(bad)).is_some());
        assert!(article_findings::evidence::repair_conflict(
            &m,
            &e,
            &feedback(&format!("把「{bad}」改为「{fixed}」"))
        )
        .is_none());
    }

    #[test]
    fn guarded_call_example_survives_replay_and_keeps_both_outcomes() {
        let m = material(RAW);
        let mut replay: Material = decode(&compact(&m).unwrap()).unwrap();
        replay.article_contract = m.article_contract.clone();
        let note = review_calls::call_note(&replay, 6).unwrap();
        assert!(note.contains("ready 为 false") && note.contains("直接返回 0"));
        assert!(article_contract::note_error(&replay, 6, &note).is_none());
        assert!(article_contract::note_error(&replay, 6, "继续使用返回对象。").is_some());
        assert!(return_note(&replay, 5).is_none());
        let generated = article_batches::generated_example(&replay).unwrap();
        let draft = json!(generated.example);
        let text = draft["example_result"].as_str().unwrap();
        assert!(text.contains("false 时，第 6 行返回 0") && text.contains("true 时，跳过"));
        let ownership = article_contract::ArticleContract::example_ownership(&replay, &draft);
        assert_eq!(ownership.input, Some("coverage.condition"));
        assert_eq!(ownership.result, Some("calculation_steps"));
        let mut failures = article_repair::Failure::default();
        check_example(
            &replay,
            &generated.example.example_input,
            text,
            draft["example_reason"].as_str().unwrap(),
            &mut failures,
        );
        assert!(failures.finish().is_ok());
        let inverse = material(&RAW.replace("== false", "!= false"));
        assert!(prediction(&inverse)
            .unwrap()
            .0
            .contains("true 时，第 6 行返回 0"));
    }

    #[test]
    fn no_prediction_for_unrelated_or_ambiguous_guards() {
        for other in [
            RAW.replace("&ready", "&other"),
            RAW.replace("bool ready", "int ready"),
            RAW.replace("return 0;", "cleanup(); return 0;"),
            RAW.replace("== false", "== other"),
            RAW.replace("load(&ready);", "load(&ready); ready = true;"),
        ] {
            assert!(prediction(&material(&other)).is_none(), "{other}");
        }
        let mut m = material(RAW);
        m.coverage.as_mut().unwrap().condition = "假设 ready 为真".into();
        assert!(prediction(&m).is_none());
    }
}
