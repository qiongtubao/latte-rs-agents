//! A call followed by a boolean guard proves a conditional outcome.
//! Passing an address alone never proves that the callee writes it.
use super::*;
mod basis;
pub(in crate::code2book) use claims::trim_unproven_cause;
use returns::claims;
mod returns;
pub(in crate::code2book) use returns::{
    include_returns, operation_terms, ordered_term, output_term, qualify_output, verified_output,
};

// The old receipt stored only the flag value that caused the return.
// Keep it round-trippable; it cannot tell us which operator was written.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Predicate {
    ReturnWhen(bool),
    Equals(bool),
    NotEquals(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Return,
    FallThrough,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Case {
    flag_value: bool,
    condition: bool,
    action: Action,
}

impl Predicate {
    fn evaluate(self, flag_value: bool) -> Case {
        let condition = match self {
            Self::Equals(rhs) | Self::ReturnWhen(rhs) => flag_value == rhs,
            Self::NotEquals(rhs) => flag_value != rhs,
        };
        Case {
            flag_value,
            condition,
            action: if condition {
                Action::Return
            } else {
                Action::FallThrough
            },
        }
    }

    fn expression(self, flag: &str) -> Option<String> {
        match self {
            Self::Equals(rhs) => Some(format!("{flag} == {rhs}")),
            Self::NotEquals(rhs) => Some(format!("{flag} != {rhs}")),
            Self::ReturnWhen(_) => None,
        }
    }

    fn cases(self) -> [Case; 2] {
        [self.evaluate(false), self.evaluate(true)]
    }

    fn return_when(self) -> bool {
        self.evaluate(true).action == Action::Return
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Decision {
    callee: String,
    call_line: usize,
    flag: String,
    guard_line: usize,
    #[serde(flatten)]
    predicate: Predicate,
    return_line: usize,
    returned: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assignment: Option<Assignment>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Assignment {
    result: String,
    end: usize,
    position: usize,
    // Legacy assignments always bound the final argument.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arity: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    null_exit: Vec<returns::Hop>,
}

// Keep the assignment and address argument distinct. Neither implies a write.
fn assignment(raw: &str, stmt: Node<'_>, args: &[Node<'_>], flag: &str) -> Option<Assignment> {
    let end = stmt.end_position().row + 1;
    let expr = stmt.named_child(0)?;
    let result = named(raw, expr.child_by_field_name("left")?)?;
    let mut matched = args.iter().enumerate().filter(|(_, arg)| {
        arg.kind() == "pointer_expression"
            && raw[arg.byte_range()].split_whitespace().collect::<String>() == format!("&{flag}")
    });
    let (index, arg) = matched.next()?;
    if expr.kind() != "assignment_expression"
        || matched.next().is_some()
        || arg.start_position().row + 1 != end
        || !raw[..stmt.start_byte()]
            .rsplit('\n')
            .next()?
            .trim()
            .is_empty()
        || !raw[stmt.end_byte()..].split('\n').next()?.trim().is_empty()
    {
        return None;
    }
    Some(Assignment {
        result,
        end,
        position: index + 1,
        arity: (index + 1 != args.len()).then_some(args.len()),
        null_exit: Vec::new(),
    })
}

pub(super) fn address_conflict(m: &Material, text: &str) -> Option<String> {
    let d = selected(m)?;
    if let Some(reason) = claims::conflict(m, d, text) {
        return Some(reason);
    }
    let binding = d.assignment.as_ref()?;
    if let Some(reason) = d.basis().and_then(|basis| basis.conflict(d, text)) {
        return Some(reason);
    }
    if let Some(reason) = returns::conflict(m, d, text) {
        return Some(reason);
    }
    static POINTER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^a-zA-Z_0-9&.*>])([a-zA-Z_][a-zA-Z_0-9]*)\x60? *(?:指向的变量|是(?:一个)?(?:布尔|bool)?指针|为指针类型)").unwrap()
    });
    static EXTRA_ADDRESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:传入|传递|实参)(?:的是|为|了|是)? *\x60?& *([a-zA-Z_][a-zA-Z_0-9]*)\x60? *的地址(?:$|[，,：:])").unwrap()
    });
    static ADDRESS_OBJECT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:把|将) *\x60?& *([a-zA-Z_][a-zA-Z_0-9]*)\x60? *的地址 *(?:传入|传给|传递|作为实参)").unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) || !sentence.contains(&d.flag)
        {
            continue;
        }
        if [&*EXTRA_ADDRESS, &*ADDRESS_OBJECT]
            .iter()
            .any(|pattern| pattern.captures_iter(sentence).any(|c| c[1] == d.flag))
        {
            return Some(format!("第 {} 行的 &{} 已经表示 {} 的地址。请写“传入 {} 的地址”或“传入 &{}”，只取一次地址。", binding.end, d.flag, d.flag, d.flag, d.flag));
        }
        if POINTER.captures_iter(sentence).any(|c| {
            let name = c.get(1).unwrap();
            let prefix = sentence[..name.start()].trim_end_matches([' ', '\t', '`']);
            name.as_str() == d.flag && !prefix.ends_with(['&', '*', '.', '>'])
        }) {
            return Some(format!("{} 中的 {} 是布尔变量，第 {} 行传入的是 &{}，即该变量的地址。调用的返回值赋给 {}。",m.symbol,d.flag,binding.end,d.flag,binding.result));
        }
    }
    None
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
    let rhs = literal.parse::<bool>().ok()?;
    let predicate = match op {
        "==" => Predicate::Equals(rhs),
        "!=" => Predicate::NotEquals(rhs),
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
        assignment: assignment(raw, previous, &args, &flag),
        callee,
        call_line,
        flag,
        guard_line: guard.start_position().row + 1,
        predicate,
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

pub(in crate::code2book) fn decision_note(m: &Material, line: usize) -> Option<String> {
    let d = selected(m)?;
    let source = m.code.get(line.checked_sub(m.start_line)?)?;
    if let Some(binding) = &d.assignment {
        if d.call_line == line && line == binding.end {
            return Some(format!(
                "调用 {}，第 {} 个实参 &{} 传入布尔变量的地址，返回值赋给 {}。{}",
                d.callee,
                binding.position,
                d.flag,
                binding.result,
                returns::note(&binding.null_exit).unwrap_or_default()
            ));
        }
        if d.call_line == line {
            return Some(format!(
                "第 {line} 至 {} 行调用 {}，调用返回后把返回值赋给 {}。{}",
                binding.end,
                d.callee,
                binding.result,
                returns::note(&binding.null_exit).unwrap_or_default()
            ));
        }
        if binding.end == line {
            return Some(format!(
                "第 {} 个实参 &{} 传入布尔变量 {} 的地址。调用返回后，第 {} 行检查该变量的值。",
                binding.position, d.flag, d.flag, d.guard_line
            ));
        }
    }
    if d.guard_line == line {
        let expression = d.predicate.expression(&d.flag)?;
        let compact: String = source.split_whitespace().collect();
        let header = format!("if({})", expression.replace(' ', ""));
        if compact != header && compact != format!("{header}{{") {
            return None;
        }
        return Some(format!("这里判断 {expression}。{}", d.outcomes()));
    }
    if d.return_line != line || source.trim() != format!("return {};", d.returned) {
        return None;
    }
    Some(format!(
        "第 {} 行检查的 {} 为 {} 时，当前函数在这里直接返回 {}，后面的语句不再执行。",
        d.guard_line,
        d.flag,
        d.predicate.return_when(),
        d.returned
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
    // Parse only explicitly attributed claims. The action and truth value
    // are evaluated by the same predicate used for generated notes.
    fn contradicts_case(&self, plain: &str) -> bool {
        static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"([a-zA-Z_][a-zA-Z_0-9]*)为(true|false|真|假)时[，,]?(?:该)?(?:(?:条件|判断)(不?成立)|(跳过|执行)第([0-9]+)行|第([0-9]+)行(?:直接)?返回)").unwrap()
        });
        CLAIM.captures_iter(plain).any(|c| {
            if c[1] != self.flag {
                return false;
            }
            let row = self.predicate.evaluate(matches!(&c[2], "true" | "真"));
            if let Some(state) = c.get(3) {
                return row.condition != (state.as_str() == "成立");
            }
            let line = c
                .get(5)
                .or_else(|| c.get(6))
                .and_then(|n| n.as_str().parse::<usize>().ok());
            let action = if c.get(4).is_some_and(|s| s.as_str() == "跳过") {
                Action::FallThrough
            } else {
                Action::Return
            };
            line == Some(self.return_line) && action != row.action
        })
    }

    fn case_error(&self, plain: &str) -> Option<String> {
        self.contradicts_case(plain).then(|| {
            format!(
                "标志值与第 {} 行的条件或返回路径不符。{}",
                self.guard_line,
                self.outcomes()
            )
        })
    }

    // When the predicate inverts the flag, a bare "为真" after the
    // comparison has two possible antecedents with opposite outcomes.
    fn ambiguous_comparison(&self, plain: &str) -> bool {
        if self.predicate.return_when() {
            return false;
        }
        static GUARD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?:([a-zA-Z_][a-zA-Z_0-9]*)|第([0-9]+)行(?:用|判断)?)(?:==false|!=true)[)）]?(?:判断|显式比较)?[：:，,](?:为(?:真|假|true|false)|(?:true|false)(?:就|则|时))").unwrap()
        });
        GUARD.captures_iter(plain).any(|c| {
            c.get(1).is_some_and(|id| id.as_str() == self.flag)
                || c.get(2).and_then(|n| n.as_str().parse::<usize>().ok()) == Some(self.guard_line)
        })
    }

    fn outcomes(&self) -> String {
        self.predicate
            .cases()
            .map(|case| {
                let value = case.flag_value;
                let flag = &self.flag;
                let line = self.return_line;
                match case.action {
                    Action::Return => format!(
                        "{flag} 为 {value} 时，条件成立，第 {line} 行返回 {}。",
                        self.returned
                    ),
                    Action::FallThrough => {
                        format!("{flag} 为 {value} 时，条件不成立，跳过第 {line} 行。")
                    }
                }
            })
            .join("")
    }

    fn result(&self) -> String {
        let Self {
            flag,
            guard_line,
            predicate,
            return_line,
            returned,
            ..
        } = self;
        let return_when = predicate.return_when();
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
    let mut proof = json!(d);
    let reason = if let Some(basis) = d.basis() {
        proof["branch_basis"] = json!(basis);
        format!("第 {call_line} 行调用 {callee}，第 {} 个实参传入 {flag} 的地址。{}两种情况按调用结束后的 {flag} 值推演，未实测该标志的值。",basis.address_argument,basis.conclusion())
    } else {
        reason
    };
    let mut reason = reason;
    qualify_output(m, "example_reason", &mut reason);
    let reason = if let Some(selection) = article_contract::selection::derive(m) {
        proof["sample_selection"] = json!(selection);
        format!(
            "先按输入中的筛选规则选取样本。仅完成准备步骤，还不能确定样本是否符合条件。{reason}"
        )
    } else {
        reason
    };
    let reason = if let Some((explanation, excluded)) = paths::exits::excluded(m, d.return_line) {
        proof["excluded_exit_guards"] = excluded;
        format!("{reason}{explanation}")
    } else {
        reason
    };
    let reason = if let Some(next) = continuation::after(m, d.guard_line) {
        proof["continuation"] = json!(next);
        format!("{reason}{}", next.explanation(d.return_line))
    } else {
        reason
    };
    proof["cases"] = json!(d.predicate.cases());
    Some((d.result(), reason, proof))
}

pub(in crate::code2book) fn exercise(
    m: &Material,
    input: &str,
    result: &str,
) -> Option<(String, String)> {
    let d = selected(m)?;
    let expression = d.predicate.expression(&d.flag)?;
    if input != m.coverage.as_ref()?.condition || result != d.result() {
        return None;
    }
    let skipped = d
        .predicate
        .cases()
        .into_iter()
        .find(|row| row.action == Action::FallThrough)?;
    let question = format!(
        "假设已执行第 {} 行的判断，却跳过了第 {} 行的返回语句。此时 {} 的值是什么？",
        d.guard_line, d.return_line, d.flag
    );
    let answer = format!(
        "跳过返回语句，说明条件 {expression} 的结果是 {}。由此反推，{} 的值是 {}。",
        skipped.condition, d.flag, skipped.flag_value
    );
    Some((question, answer))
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
        if let Some(reason) =
            continuation::after(m, d.guard_line).and_then(|next| next.conflict(&plain))
        {
            return Some(reason);
        }
        if let Some(reason) = d.case_error(&plain) {
            return Some(reason);
        }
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
            return Some(format!("主示例同时推演了 {} 为 true 和 false 的路径。第 {} 行的条件在该标志为 {} 时成立，第 {} 行返回 {}。若只讲其中一条路径，请限定为该分支，保留主示例的两种结果。",d.flag,d.guard_line,d.predicate.return_when(),d.return_line,d.returned));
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
    fn assignment_and_address_are_different_roles_on_replay() {
        let raw = RAW
            .replace("load(&ready);", "load(1,\n  &ready);")
            .replace(" }\n return value;", " } return value;");
        let m: Material = decode(&compact(&material(&raw)).unwrap()).unwrap();
        let start = decision_note(&m, 4).unwrap();
        let end = decision_note(&m, 5).unwrap();
        assert!(start.contains("返回值赋给 value"));
        let bad = "此处先读标志，第 4 至 5 行拿到的非空 value 才是分配成功的直接凭据。";
        assert!(article_contract::prose_error(&m, bad).is_some());
        assert!(article_contract::prose_error(&m, &bad.replace("4 至 5", "4 至 7")).is_none());
        assert!(sentence::Edit::locate(&m, &format!("先看调用。{bad}再读结果。"), None).is_some());
        assert!(end.contains("第 2 个实参 &ready"));
        for (line, note) in [(4, start), (5, end)] {
            assert_eq!(article_contract::note_error(&m, line, &note), None);
            assert!(article_contract::ArticleContract::fixed_note(
                &m,
                line,
                &json!(note)
            ));
        }
        for bad in [
            "把结果写到 ready 指向的变量。",
            "ready 是指针。",
            "传入的是 &ready 的地址，因此返回值赋给 value。",
            "第 4 至 5 行把 &ready 的地址传给加载函数。",
        ] {
            assert!(article_contract::prose_error(&m, bad).is_some());
            assert!(article_contract::locations::conflict(&m, bad).is_some());
        }
        for ok in [
            "把 ready 的地址传入。",
            "把 &ready 传给加载函数。",
            "传入的是 &ready。",
            "传入 ready 的地址。",
            "&ready 指向的变量。",
            "& ready 指向的变量。",
            "already 是指针。",
            "ready 是指针吗？",
            "不能说“ready 是指针”。",
        ] {
            assert!(address_conflict(&m, ok).is_none(), "{ok}");
        }
    }

    #[test]
    fn pinned_chain_survives_replay_and_checks_only_unqualified_results() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        git(cwd, &["init", "-q"]).unwrap();
        for (path,raw) in [
            ("load.c","void *load(int n, bool *ok) {\n void *p;\n prepare(n, count);\n p = fetch(ok,n);\n return p;\n}"),
            ("api.h","void *fetch(bool *ok, int n) {\n return inner(n,ok);\n}"),
            ("inner.c","void *inner(int n, bool *ok) {\n if(n) { *ok = true; return item; }\n *ok = false;\n return NULL;\n}")
        ] {std::fs::write(cwd.join(path),raw).unwrap();}
        git(cwd, &["add", "."]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=Book",
                "-c",
                "user.email=book@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "pin",
            ],
        )
        .unwrap();
        let raw = RAW
            .replace("load(&ready);", "load(1,\n  &ready);")
            .replace(" }\n return value;", " } return value;")
            .replace("int value;", "void *value;")
            .replace("int choose", "void *choose");
        let mut m = material(&raw);
        m.revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .into();
        std::fs::write(
            cwd.join("inner.c"),
            "void *inner(int n,bool *ok){return data();}",
        )
        .unwrap();
        include_returns(cwd, &mut m);
        let m: Material = decode(&compact(&m).unwrap()).unwrap();
        let note = decision_note(&m, 4).unwrap();
        assert!(note.contains("load → fetch → inner"), "{note}");
        assert!(note.contains("返回 NULL"));
        assert!(note.contains("*ok 设为 true，再返回 item"), "{note}");
        assert_eq!(article_contract::note_error(&m, 4, &note), None);
        let (_, reason, _) = prediction(&m).unwrap();
        assert!(
            reason.contains("prepare") && reason.contains("fetch"),
            "{reason}"
        );
        for bad in ["ready 表示 prepare 是否成功。", "prepare 直接写回 ready。"] {
            assert!(article_contract::prose_error(&m, bad).is_some(), "{bad}");
            let feedback = format!(
                "VERDICT: REJECT\nTARGETS: [\"recap\"]\nrecap: [FACT]「原文」「依据」建议改为{bad}"
            );
            assert!(article_findings::evidence::repair_conflict(&m, &Value::Null, &feedback).is_some());
        }
        for safe in [
            "ready 表示 fetch 是否成功。",
            "ready 并非表示 prepare 是否成功。",
            "prepare 直接写回 ready 吗？",
            "若 prepare 成功，下一步调用 fetch。",
        ] {
            assert!(article_contract::prose_error(&m, safe).is_none(), "{safe}");
        }
        for field in ["explanation", "recap", "example_reason"] {
            let mut text = "ready 为 false 表示处理失败。".to_owned();
            qualify_output(&m, field, &mut text);
            assert!(text.contains("prepare") && text.contains("fetch"), "{text}");
            if field != "example_reason" {
                assert!(text.contains("仅凭"), "{text}");
            }
            let once = text.clone();
            qualify_output(&m, field, &mut text);
            assert_eq!(once, text);
            assert!(article_contract::prose_error(&m, &text).is_none());
        }
        for original in ["", "already 为 true 表示成功。", "只记录 ready 的值。"] {
            let mut text = original.to_owned();
            qualify_output(&m, "explanation", &mut text);
            assert_eq!(text, original);
        }
        assert_eq!(verified_output(&m, "load", 4), Some("ready"));
        assert_eq!(verified_output(&m, "other", 4), None);
        assert_eq!(verified_output(&m, "load", 5), None);
        let mut terms = BTreeMap::from([
            ("ready".to_owned(), "猜测的处理结果".to_owned()),
            ("load".to_owned(), "两个操作任选其一".to_owned()),
            ("other".to_owned(), "保持原文".to_owned()),
        ]);
        let mut fresh = BTreeMap::new();
        identifier_facts::bind_glossary(&m, &mut fresh);
        assert!(fresh.is_empty());
        fresh.insert("概念".into(), "保持原文".into());
        identifier_facts::bind_glossary(&m, &mut fresh);
        assert_eq!(fresh["概念"], "保持原文");
        article_batches::GeneratedTerms::bind(&m, &mut terms);
        assert_eq!(fresh["load"], terms["load"]);
        assert!(terms["load"].contains("先调用 prepare") && terms["load"].contains("再调用 fetch"));
        assert!(terms["ready"].contains("inner") && terms["ready"].contains("*ok"));
        assert_eq!(terms["other"], "保持原文");
        let text = "根据当前分支判断是否提前返回";
        let mut issues = article_repair::Failure::default();
        article_contract::check_body_prose(&m, &terms, text, text, text, &mut issues);
        issues.finish().unwrap();
        terms.insert("ready".into(), "猜测的处理结果".into());
        let mut issues = article_repair::Failure::default();
        article_contract::check_body_prose(&m, &terms, text, text, text, &mut issues);
        assert_eq!(issues.finish().unwrap_err().single_field(), Some("terms.ready"));
        for bad in [
            "load 总是返回非空指针。",
            "load 直接把 *ok 设为 true。",
            "fetch 直接将 *ok 置为 false。",
            "若失败，沿途 inner 会把 ok 置为 false 并返回 NULL。",
            "尚未执行到第 6 行前 ready 还未被写入结果。",
            "load 不会返回 NULL。",
            "load 本身返回一块可用内存。",
        ] {
            assert!(article_contract::prose_error(&m, bad).is_some(), "{bad}");
            assert!(article_contract::locations::conflict(&m, bad).is_some());
        }
        for ok in [
            "成功时，load 返回非空指针。",
            "inner 直接将 *ok 置为 false。",
            "load 直接把 *ok 设为 true 吗？",
            "inner 会把 *ok 置为 false。",
            "第 4 行前 ready 尚未赋值。",
            "other 总是返回非空指针。",
            "load 不会返回 NULL 吗？",
            "load 可能返回 NULL。",
        ] {
            assert!(article_contract::prose_error(&m, ok).is_none(), "{ok}");
        }
    }

    #[test]
    fn branch_basis_binds_the_operand_not_a_correlated_result() {
        let raw = RAW.replace("load(&ready)", "load(1, &ready, 3)");
        let m: Material = decode(&compact(&material(&raw)).unwrap()).unwrap();
        let (_, reason, proof) = prediction(&m).unwrap();
        let basis = &proof["branch_basis"];
        assert_eq!(basis["expression"], "ready == false");
        assert_eq!(basis["assigned_result"], "value");
        assert_eq!(basis["address_argument"], 2);
        assert_eq!(proof["assignment"]["arity"], 3);
        assert!(reason.contains("返回值赋给 value"));
        assert!(reason.contains("第 5 行用 ready == false"));
        assert!(article_contract::prose_error(&m, &reason).is_none());
        let advice = |text: &str| {
            let raw=format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「原文」「依据」建议改为“{text}”");
            article_findings::evidence::repair_conflict(&m, &Value::Null, &raw)
        };
        for bad in [
            "第 5 行检查 value 是否为空。",
            "第 4 行拿到的非空 value 才是成功的直接凭据。",
        ] {
            assert!(article_contract::prose_error(&m, bad).is_some(), "{bad}");
            assert!(advice(bad).is_some(), "{bad}");
        }
        for ok in [
            "第 5 行检查 ready。",
            "第 8 行检查 value。",
            "第 5 行检查 value 吗？",
            "第 5 行检查 value_count。",
            "第 4 行拿到的非空 value 与成功相关。",
            "即使 value 非空，第 5 行仍检查 ready。",
        ] {
            assert!(article_contract::prose_error(&m, ok).is_none(), "{ok}");
            assert!(advice(ok).is_none(), "{ok}");
        }
        let ambiguous = material(&RAW.replace("load(&ready)", "load(&ready,&ready)"));
        assert!(prediction(&ambiguous)
            .unwrap()
            .2
            .get("branch_basis")
            .is_none());
    }

    #[test]
    fn comparison_cases_and_exercises_follow_both_operands() {
        for (expr, returns) in [
            ("== false", false),
            ("!= true", false),
            ("== true", true),
            ("!= false", true),
        ] {
            let m = material(&RAW.replace("== false", expr));
            let (result, _, proof) = prediction(&m).unwrap();
            let input = &m.coverage.as_ref().unwrap().condition;
            let (question, answer) = exercise(&m, input, &result).unwrap();
            let mut draft = json!({"example_input": input,"example_result":result,"self_check":question,"answer":answer});
            let locked = |v: &Value| {
                article_contract::ArticleContract::example_conflict(&m, v, &["answer".into()])
            };
            assert!(locked(&draft).is_some());
            draft["answer"] = json!("手工修改的答案");
            assert!(locked(&draft).is_none());
            let mut candidate: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
            candidate.example_input.clone_from(input);
            candidate.example_result.clone_from(&result);
            candidate.self_check.clone_from(&question);
            assert_eq!(article_batches::stale_answer(&m, &candidate).as_ref(), Some(&answer));
            candidate.example_input = "切换到另一个输入。".into();
            assert!(article_batches::stale_answer(&m, &candidate).is_none());
            assert!(scope_conflict(&m, input, &result, &answer).is_none());
            assert!(question.contains("跳过了第 6 行"));
            assert!(answer.contains(expr));
            assert!(answer.ends_with(&format!("ready 的值是 {}。", !returns)));
            let note = decision_note(&m, 5).unwrap();
            assert!(exercise(&m, "输入已变", &result).is_none());
            assert!(exercise(&m, input, "另一个结果").is_none());
            for (i, flag) in [false, true].into_iter().enumerate() {
                let row = &proof["cases"][i];
                assert_eq!(row["flag_value"], flag);
                assert_eq!(row["condition"], flag == returns);
                assert_eq!(
                    row["action"],
                    if flag == returns {
                        "return"
                    } else {
                        "fall_through"
                    }
                );
                let condition = if flag == returns {
                    "成立"
                } else {
                    "不成立"
                };
                assert!(note.contains(&format!("ready 为 {flag} 时，条件{condition}")));
            }
        }
    }

    #[test]
    fn legacy_guards_keep_their_receipt_without_guessing_an_operator() {
        let raw = r#"{"callee":"load","call_line":4,"flag":"ready","guard_line":5,"return_when":false,"return_line":6,"returned":"0"}"#;
        let old: Decision = decode(raw).unwrap();
        assert_eq!(compact(&old).unwrap(), raw);
        assert!(old.predicate.expression("ready").is_none());
        assert_eq!(old.predicate.evaluate(false).action, Action::Return);
    }

    #[test]
    fn glossary_scope_is_bound_to_the_same_example_as_prose_and_review() {
        let m = material(RAW);
        let e = json!(article_batches::generated_example(&m).unwrap().example);
        let input = e["example_input"].as_str().unwrap();
        let result = e["example_result"].as_str().unwrap();
        let bad = "本例只包含一条路径。";
        let terms = BTreeMap::from([
            ("状态".into(), bad.into()),
            ("成功".into(), "这里仅分析 ready 为 true 的分支。".into()),
        ]);
        let check = |value: &str| {
            let mut issues = article_repair::Failure::default();
            article_contract::claims::body_scope(&m, input, value, "", "", &terms, &mut issues);
            issues
        };
        assert!(check(result).only_field("terms.状态"));
        assert!(check("另一个示例的结果").finish().is_ok());
        let advice = format!("VERDICT: REJECT\nTARGETS: [\"terms.状态\"]\nterms.状态：[FACT]「状态」「load(&ready)」影响：错误。建议改为：{bad}");
        assert!(article_findings::evidence::repair_conflict(&m, &e, &advice).is_some());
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
            "第 5 行用 == false 显式比较：false 就 return 0。",
            "ready 为 true 时，条件成立。",
            "ready 为 false 时，跳过第 6 行。",
            "ready 为 true 时，第 6 行直接返回 0。",
        ] {
            assert!(scope_conflict(&m, input, result, text).is_some(), "{text}");
        }
        for text in [
            "这里仅分析 ready 为 true 的分支。",
            "第 15 行用 == false 显式比较：false 就 return 0。",
            "ready 为 false 时，条件成立。",
            "ready 为 true 时，跳过第 6 行。",
            "ready 为 true 时，第 8 行返回 value。",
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
        let guard = decision_note(&replay, 5).unwrap();
        assert!(guard.contains("ready == false") && guard.contains("ready 为 true 时，条件不成立"));
        assert!(article_contract::note_error(&replay, 5, &guard).is_none());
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
