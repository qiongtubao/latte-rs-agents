//! A generated question identifies a precise return site. Only state a
//! local condition once control has reached this guard, never a global path.
use super::*;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::code2book) struct Proof {
    pub id: String,
    pub answer: String,
    pub path: String,
    pub guard: usize,
    pub exit: usize,
    pub condition: String,
    pub statement: String,
}

fn predicate(raw: &str, node: tree_sitter::Node<'_>) -> Option<String> {
    if node.kind() != "call_expression" {
        return None;
    }
    let name = node.child_by_field_name("function")?;
    let args = argument_paths::children(node.child_by_field_name("arguments")?)?;
    (name.kind() == "identifier" && args.is_empty())
        .then(|| format!("{}()", &raw[name.byte_range()]))
}

// Restrict generation to a conjunction of two boolean calls. The second
// call is negated and may carry an explicit unlikely hint.
pub(super) fn conjunction(raw: &str, test: tree_sitter::Node<'_>) -> Option<(String, String)> {
    if test.kind() != "binary_expression"
        || &raw[test.child_by_field_name("operator")?.byte_range()] != "&&"
    {
        return None;
    }
    let first = predicate(raw, test.child_by_field_name("left")?)?;
    let mut right = test.child_by_field_name("right")?;
    if right.kind() == "call_expression"
        && &raw[right.child_by_field_name("function")?.byte_range()] == "unlikely"
    {
        let args = argument_paths::children(right.child_by_field_name("arguments")?)?;
        let [arg] = args.as_slice() else { return None };
        right = *arg;
    }
    if right.kind() != "unary_expression"
        || &raw[right.child_by_field_name("operator")?.byte_range()] != "!"
    {
        return None;
    }
    Some((
        first,
        predicate(raw, right.child_by_field_name("argument")?)?,
    ))
}

fn derive(m: &Material, f: &Incoming) -> Option<Proof> {
    if graph_language(&m.source_path).ok()? != "c" {
        return None;
    }
    let (line, callback) = f
        .question
        .strip_prefix(&format!("在 {} 里，什么条件会让程序走到第 ", m.symbol))?
        .strip_suffix('？')?
        .split_once(" 行，调用 ")?;
    if !identifier(callback) {
        return None;
    }
    let exit: usize = line.parse().ok()?;
    let guard = exit.checked_sub(1)?;
    let i = guard.checked_sub(m.start_line)?;
    let rows = m.code.get(i..i.checked_add(3)?)?;
    if rows[2].trim() != "}" {
        return None;
    }
    let raw = rows.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let children = argument_paths::children(tree.root_node())?;
    let [branch] = children.as_slice() else {
        return None;
    };
    let ret = calculation_steps::callers::exit_statement(*branch)?;
    if ret.start_position().row != 1 || ret.end_position().row != 1 {
        return None;
    }
    let call = ret.named_child(0)?;
    if call.kind() != "call_expression" {
        return None;
    }
    let name = call.child_by_field_name("function")?;
    let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
    let [arg] = args.as_slice() else { return None };
    if name.kind() != "identifier" || arg.kind() != "identifier" {
        return None;
    }
    // A return of another helper is not the callback from the previous lesson.
    let parameter = &raw[name.byte_range()];
    let value = &raw[arg.byte_range()];
    let signature = m.code[..i]
        .iter()
        .find(|line| line.trim_start().starts_with(&format!("{}(", m.symbol)))?;
    let signature = format!("void *{}\n}}", signature.trim());
    let sig = return_facts::parse_c(&signature)?;
    let func = return_facts::definition(&sig, &signature, &m.symbol)?;
    let params = argument_paths::parameters(func)?;
    let [first_param, second_param] = params.as_slice() else {
        return None;
    };
    let input = first_param.child_by_field_name("declarator")?;
    let callback_decl = second_param.child_by_field_name("declarator")?;
    let compact: String = signature[callback_decl.byte_range()]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let declarator = compact.trim_start_matches('*');
    if input.kind() != "identifier"
        || &signature[input.byte_range()] != value
        || !(declarator.starts_with(&format!("({parameter})("))
            || declarator.starts_with(&format!("(*{parameter})(")))
    {
        return None;
    }
    let condition = branch.child_by_field_name("condition")?;
    let (first, second) = conjunction(&raw, condition.named_child(0)?)?;
    let invoke = &raw[call.byte_range()];
    let answer = format!("执行到第 {guard} 行时，如果 {first} 为真且 {second} 为假，第 {exit} 行就会执行 {invoke}，并返回这次调用的结果。");
    Some(Proof {
        id: f.id.clone(),
        answer,
        path: m.source_path.clone(),
        guard,
        exit,
        condition: raw[condition.byte_range()].into(),
        statement: raw[ret.byte_range()].into(),
    })
}

pub(in crate::code2book) fn proofs(m: &Material) -> Vec<Proof> {
    m.callback_ctx
        .iter()
        .flat_map(|ctx| &ctx.incoming)
        .filter_map(|f| derive(m, f))
        .collect()
}

// Recheck the objection before a sentence repair is allowed to replace a
// required question/answer pair. An explanation gap belongs outside the pair.
pub(in crate::code2book) fn review_conflict(
    m: &Material, text: &str, quote: &str,
) -> Option<String> {
    if quote.is_empty() || !text.contains(quote) || text.find(quote) != text.rfind(quote) {
        return None;
    }
    for f in m.callback_ctx.iter().flat_map(|ctx| &ctx.incoming) {
        if !quote.contains(&f.question) { continue; }
        let Some(proof) = derive(m, f) else { continue };
        let pair = format!("{}{}", f.question, proof.answer);
        if pair.contains(quote) && text.contains(&pair) {
            return Some(format!(
                "该引用属于固定的跨篇追问和已核实答句。请核对第 {} 行条件与第 {} 行返回，保留原问答。若另缺回调绑定依据，请核对后文，并将缺口定位在可编辑的解释部分。",
                proof.guard, proof.exit
            ));
        }
    }
    if continuation::decision::chart(m)?.verified_null_check(quote) {
        return Some("原句符合 || 短路规则。超过上限时跳过判空，不超过上限（含相等）时才判空。请核查是否误判了同义表达，其他矛盾需单独引用。".into());
    }
    None
}

pub(super) fn check(m: &Material, text: &str) -> Result<(), String> {
    for f in m.callback_ctx.iter().flat_map(|ctx| &ctx.incoming) {
        if let Some(proof) = derive(m, f) {
            if f.answer(text) != Some(proof.answer.as_str()) {
                return Err(format!(
                    "请保留前文追问「{}」和源码核对过的直接回答「{}」，不要改用其他分支的条件。",
                    f.question, proof.answer
                ));
            }
        }
    }
    Ok(())
}

pub(in crate::code2book) fn opening(m: &Material) -> Option<String> {
    let ctx = m.callback_ctx.as_ref()?;
    let [f] = ctx.incoming.as_slice() else {
        return None;
    };
    let proof = derive(m, f)?;
    let mut opening = format!("{}{}", f.question, proof.answer);
    if let Some(chart) = continuation::decision::chart(m) {
        opening.push_str(&chart.continuation());
    }
    Some(opening)
}

// Pair a same-block guard with its immediately following single return.
// Other rows and negated or hypothetical claims stay with the reviewer.
pub(in crate::code2book) fn exits(m: &Material) -> Vec<(usize, String)> {
    if m.callback_ctx
        .as_ref()
        .is_none_or(|ctx| ctx.incoming.is_empty())
        || !matches!(graph_language(&m.source_path), Ok("c"))
    {
        return vec![];
    }
    m.code
        .windows(3)
        .enumerate()
        .filter_map(|(i, rows)| {
            if !rows[0].trim_start().starts_with("if")
                || !rows[1].trim_start().starts_with("return ")
                || rows[2].trim() != "}"
            {
                return None;
            }
            let raw = rows.join("\n");
            let tree = return_facts::parse_c(&raw)?;
            let children = argument_paths::children(tree.root_node())?;
            let [branch] = children.as_slice() else {
                return None;
            };
            let ret = calculation_steps::callers::exit_statement(*branch)?;
            let call = ret.named_child(0)?;
            (ret.start_position().row == 1 && call.kind() == "call_expression")
                .then(|| (m.start_line + i, raw[call.byte_range()].to_owned()))
        })
        .collect()
}

pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    if let Some((_, fact)) = continuation::correction(m, text) {
        return Some(fact);
    }
    if text.contains("短路") || text.contains("形参") || text.contains("只有") {
        if let Some(chart) = continuation::decision::chart(m) {
            if let Some(issue) = chart.prose_error(text) {
                return Some(issue);
            }
        }
    }
    if !text.contains("返回") {
        return None;
    }
    let sites = exits(m);
    if sites.is_empty() {
        return None;
    }
    let compact: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '`')
        .collect();
    for sentence in compact.split_inclusive(['。', '！', '？', '?', '；']) {
        if sentence.ends_with(['？', '?'])
            || ["并非", "不是", "并不", "错误", "误解", "假如", "“", "「"]
                .iter()
                .any(|w| sentence.contains(w))
        {
            continue;
        }
        for (line, call) in &sites {
            if ["直接", "立即", "提前", ""]
                .iter()
                .any(|adv| sentence.contains(&format!("第{line}行{adv}返回{call}")))
            {
                return Some(format!(
                    "第 {line} 行判断条件，第 {} 行才执行 return {call}。请区分判断行和返回行。",
                    line + 1
                ));
            }
        }
        if sentence.contains("返回的都是这个实参函数")
            || sentence.contains("计数结果就是") && sentence.contains("原样交出")
        {
            return Some(
                "return 调用表达式交回的是被调函数的结果。不要把它说成函数本身、参数值或计数结果。"
                    .into(),
            );
        }
    }
    None
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub(in crate::code2book::callback) fn material() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.symbol = "dispatch".into();
        m.code = [
            "dispatch(size_t n, void *(slow)(size_t)) {",
            "if (ready() && unlikely(!initialized())) {",
            "return slow(n);",
            "}",
            "if (n > MAX) {",
            "return slow(n);",
            "}",
        ]
        .map(String::from)
        .to_vec();
        m.callback_ctx = Some(Context {
            incoming: vec![Incoming {
                id: "a".into(),
                title: "来自入口".into(),
                origin: "entry".into(),
                question: "在 dispatch 里，什么条件会让程序走到第 44 行，调用 alloc？".into(),
            }],
            ..Default::default()
        });
        m
    }
    #[test]
    fn exact_exit_requires_the_complete_condition() {
        let mut m = material();
        let text = opening(&m).unwrap();
        assert!(text.contains("ready() 为真且 initialized() 为假"));
        assert!(check_body(&m, &[], &text).is_ok());
        assert!(check_body(&m, &[], &text.replace("为假", "为真")).is_err());
        assert!(check_body(&m, &[], &text.replace("第 43 行", "第 45 行")).is_err());
        assert!(check_body(&m, &[], &format!("{text}{text}")).is_err());
        assert_eq!(proofs(&m)[0].statement, "return slow(n);");
        m.code[2] = "return different(n);".into();
        assert!(opening(&m).is_none());
        m.code[2] = "return slow(n);".into();
        m.code[1] = "if (ready() || !initialized()) {".into();
        assert!(opening(&m).is_none());
    }
    #[test]
    fn check_only_explicit_misplaced_returns() {
        let m = material();
        assert!(conflict(&m, "分别在第 44 行和第 46 行提前返回 slow(n)。").is_some());
        for text in [
            "第 46 行判断，第 47 行返回 slow(n)。",
            "第 46 行返回 slow(n) 吗？",
            "并非第 46 行返回 slow(n)。",
        ] {
            assert!(conflict(&m, text).is_none());
        }
    }
}
