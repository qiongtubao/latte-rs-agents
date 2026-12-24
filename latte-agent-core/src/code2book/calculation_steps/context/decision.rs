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

pub(in crate::code2book) fn prediction(m: &Material) -> Option<(String, String, Value)> {
    let d = selected(m)?;
    let Decision {
        callee,
        call_line,
        flag,
        guard_line,
        return_when,
        return_line,
        returned,
    } = d;
    let other = !return_when;
    let result = format!("若执行到第 {guard_line} 行，按此时的 {flag} 分两种情况。值为 {return_when} 时，第 {return_line} 行返回 {returned}；值为 {other} 时，跳过这条返回语句，继续执行。");
    let reason = format!("第 {call_line} 行调用 {callee}，传入的是 {flag} 的地址。调用返回后，第 {guard_line} 行检查 {flag}。要区分两条路径，需记录此时的值，再核对是否执行第 {return_line} 行的返回语句。这里推演两种结果，并未实测该标志的值。");
    Some((result, reason, json!(d)))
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
