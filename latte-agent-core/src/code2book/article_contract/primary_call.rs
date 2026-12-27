//! An explicit call in an approved title identifies the worked example.
//! It is not evidence that the program ran or that it returned any value.
use super::*;

#[derive(Debug, PartialEq, Serialize)]
pub(in crate::code2book) struct Call<'a> {
    symbol: &'a str,
    pub(in crate::code2book) arguments: Vec<i64>,
}

// Do not match a suffix of a longer identifier or another receiver's method.
pub(in crate::code2book) fn calls<'a>(symbol: &'a str, text: &'a str) -> impl Iterator<Item = &'a str> {
    text.match_indices(symbol).filter_map(move |(start, _)| {
        let before = &text[..start];
        if before.ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$'))
            || before.ends_with("::")
            || before.ends_with("->")
        {
            return None;
        }
        text[start + symbol.len()..].trim_start().strip_prefix('(')
    })
}

pub(in crate::code2book) fn arguments(tail: &str) -> Option<Vec<i64>> {
    tail.split_once(')')?
        .0
        .split(',')
        .map(|raw| {
            let raw = raw.trim();
            let digits = raw.strip_prefix('-').unwrap_or(raw);
            if !digits.bytes().all(|b| b.is_ascii_digit())
                || (digits.starts_with('0') && digits.len() > 1)
            {
                return None;
            }
            raw.parse().ok()
        })
        .collect()
}

pub(in crate::code2book) fn derive(m: &Material) -> Option<Call<'_>> {
    if m.experiment.is_some() || m.symbol.is_empty() || !m.title.contains('(') {
        return None;
    }
    let mut titles = calls(&m.symbol, &m.title);
    let args = arguments(titles.next()?)?;
    if titles.next().is_some() || !call_facts::compatible_example(m, &args) {
        return None;
    }
    // A competing input in the plan is ambiguous. Never silently override it.
    if let Some(plan) = &m.coverage {
        if calls(&m.symbol, &plan.condition)
            .filter_map(arguments)
            .any(|other| other != args)
        {
            return None;
        }
    }
    Some(Call {
        symbol: &m.symbol,
        arguments: args,
    })
}

pub(in crate::code2book) fn conflict(m: &Material, field: &str, text: &str) -> Option<String> {
    if !matches!(
        field,
        "example_input"
            | "example_result"
            | "example_reason"
            | "explanation"
            | "introduction"
            | "recap"
    ) || !text.contains('(')
    {
        return None;
    }
    let expected = derive(m)?;
    // Classify each mention by its preceding context. A later contrast or
    // question must not exempt an earlier claim about the main example.
    let mut unlabelled = None;
    let mut ambiguous = false;
    let mut explicit = None;
    for tail in calls(expected.symbol, text) {
        let Some(args) = arguments(tail) else {
            continue;
        };
        let prefix = &text[..text.len() - tail.len()];
        let clause = prefix.rsplit(['。', '；', ';', '\n']).next()?;
        let context = clause.rsplit("主例").next()?;
        if [
            "对照",
            "反例",
            "换成",
            "改为",
            "而非",
            "并非",
            "不是",
            "假如",
            "如果改",
            "另一个",
        ]
        .iter()
        .any(|marker| context.contains(marker))
        {
            continue;
        }
        // Two different values inside one explicit main case are a
        // contradiction even if one of them matches the title.
        if clause.contains("主例") && args != expected.arguments {
            explicit = Some(args);
            break;
        }
        if let Some(first) = &unlabelled {
            ambiguous |= first != &args;
        } else {
            unlabelled = Some(args);
        }
    }
    let actual =
        explicit.or_else(|| unlabelled.filter(|args| !ambiguous && args != &expected.arguments))?;
    let display = |args: &[i64]| {
        format!(
            "{}({})",
            expected.symbol,
            args.iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    Some(format!(
        "本篇标题指定的主例是 {}，此处却使用 {}。请按主例的实参顺序重新推演。",
        display(&expected.arguments),
        display(&actual)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material() -> Material {
        serde_json::from_value(json!({
            "revision":"abc", "source_path":"calc.rs", "symbol":"scale","start_line":1,
            "code":["fn scale(x:i64, y:i64) -> i64 { x * y }"],
            "title":"跟踪 scale(8, 7) 的结果","question":"如何计算","chapter_goal":"比较",
            "previous":[], "coverage":{"condition":"正数","observe":"乘积","stages":["result"]}
        }))
        .unwrap()
    }

    #[test]
    fn later_contrast_or_question_does_not_hide_a_different_primary_call() {
        let m = material();
        for text in [
            "本篇用 scale(7,7) 看结果是不是 49。",
            "按标题主例，scale(8,7) 在调用处写作 scale(7,8)。",
            "主例使用 scale(7,7)。对照时使用 scale(7,8)。",
            "对照使用 scale(7,8)，主例使用 scale(7,7)。",
        ] {
            assert!(conflict(&m, "introduction", text).is_some(), "{text}");
        }
        assert!(conflict(&m, "explanation", "主例 scale(8,7)。对照 scale(7,8)。").is_none());
    }

    #[test]
    fn writer_and_reviewer_share_the_title_case_without_overriding_measurements() {
        let mut m = material();
        let mut issues = article_repair::Failure::default();
        check_paragraph("example_input", "调用 scale(7,7)", &m, &mut issues);
        assert!(issues.only_field("example_input"));
        let finding = "VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「根据当前分支」「x * y」影响：实参不一致。建议：改为：调用 scale(7,7)";
        assert!(
            article_findings::evidence::repair_conflict(&m, &Value::Null, finding)
                .unwrap()
                .contains("scale(8, 7)")
        );
        m.experiment = Some(
            serde_json::from_value(json!({
                "article":"book/ch/scale","revision":"abc","probe_sha256":"a".repeat(64),
                "input":"scale(7,7)","result":"49"
            }))
            .unwrap(),
        );
        assert!(derive(&m).is_none());
    }

    #[test]
    fn one_case_binds_dependent_fields_but_not_exercises_or_other_symbols() {
        let m = material();
        for field in [
            "example_input",
            "example_result",
            "example_reason",
            "introduction",
            "explanation",
            "recap",
        ] {
            let error = conflict(&m, field, "输入：调用 scale(7,8)").unwrap();
            assert!(error.contains("scale(8, 7)") && error.contains("scale(7, 8)"));
        }
        for text in [
            "scale (8,7)",
            "rescale(7,8)",
            "a.scale(7,8)",
            "scale(x,8)",
            "对照 scale(7,8)",
            "scale(7,8) 和 scale(8,7)",
            "scale(07,8)",
        ] {
            assert!(conflict(&m, "example_reason", text).is_none(), "{text}");
        }
        for field in ["answer", "self_check", "notes.1"] {
            assert!(conflict(&m, field, "scale(7,8)").is_none());
        }
    }

    #[test]
    fn ambiguous_titles_and_conflicting_plan_do_not_choose_a_case() {
        let mut m = material();
        for title in [
            "scale(8,7) 与 scale(7,8)",
            "scale(-1,x)",
            "scale(1+2,3)",
            "rescale(8,7)",
        ] {
            m.title = title.into();
            assert!(derive(&m).is_none());
        }
        m.title = "scale(-1, 3)".into();
        assert_eq!(derive(&m).unwrap().arguments, [-1, 3]);
        m.coverage.as_mut().unwrap().condition = "scale(3, -1)".into();
        assert!(derive(&m).is_none());
    }
}
