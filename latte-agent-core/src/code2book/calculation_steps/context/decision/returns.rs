//! Follow a bounded chain of returned calls, preserving the position of a
//! bool pointer. A source exit is conditional, never proof it ran.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Hop {
    path: String,
    symbol: String,
    line: usize,
    returned: usize,
    parameter: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_exits: Vec<FlagExit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior_call: Option<PriorCall>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FlagExit {
    line: usize,
    value: bool,
    returned: usize,
    result: String,
}

// Accept only a bare *parameter = literal statement. In particular a
// reassignment of the pointer, an escape or a shadow invalidates the chain.
fn flag_store<'a>(id: Node<'a>, raw: &str) -> Option<(Node<'a>, bool)> {
    let ptr = id.parent()?;
    if ptr.kind() != "pointer_expression" || ptr.child(0)?.kind() != "*" {
        return None;
    }
    let assign = ptr.parent()?;
    if assign.kind() != "assignment_expression"
        || assign.child_by_field_name("left")? != ptr
        || assign.child_by_field_name("operator")?.kind() != "="
    {
        return None;
    }
    let value = match &raw[assign.child_by_field_name("right")?.byte_range()] {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    let stmt = assign.parent()?;
    (stmt.kind() == "expression_statement").then_some((stmt, value))
}

// Collect syntactic pairs, never a truth table or a reachability claim.
// A direct sibling return cannot be taken from a different branch.
fn exits(
    body: Node<'_>,
    raw: &str,
    parameter: &str,
    first: usize,
    forwarded: Option<Node<'_>>,
) -> Option<Vec<FlagExit>> {
    let mut stack = vec![body];
    let mut pairs = Vec::new();
    let mut terminal = None;
    while let Some(node) = stack.pop() {
        if node.kind().starts_with("preproc_")
            || matches!(
                node.kind(),
                "function_definition" | "goto_statement" | "labeled_statement"
            )
        {
            return None;
        }
        if node.kind() == "identifier" && &raw[node.byte_range()] == parameter {
            if Some(node) == forwarded {
                continue;
            }
            if forwarded.is_some() {
                return None;
            }
            let (store, value) = flag_store(node, raw)?;
            if store.parent()?.kind() != "compound_statement" {
                return None;
            }
            let mut ret = store.next_named_sibling()?;
            while ret.is_extra() {
                ret = ret.next_named_sibling()?;
            }
            if ret.kind() != "return_statement" {
                return None;
            }
            let result = ret.named_child(0)?;
            if !matches!(result.kind(), "identifier" | "null") {
                return None;
            }
            terminal = Some(ret);
            pairs.push(FlagExit {
                line: first.checked_add(store.start_position().row)?,
                value,
                returned: first.checked_add(ret.start_position().row)?,
                result: raw[result.byte_range()].into(),
            });
        } else {
            stack.extend(argument_paths::children(node)?.into_iter().rev());
        }
    }
    // Distinct branches can share a source line. Match the exact return node.
    if forwarded.is_none() && terminal != argument_paths::children(body)?.last().copied() {
        return None;
    }
    Some(pairs)
}

#[derive(Debug, Serialize, Deserialize)]
struct PriorCall {
    symbol: String,
    line: usize,
    shared: String,
    last_arg: String,
}

// Require a standalone call and the returned call in the same straight-line
// suffix. Record a common argument spelling, not identity through aliases.
fn prior_call(
    prior: &[Node<'_>],
    site: Node<'_>,
    raw: &str,
    first: usize,
    flag: &str,
) -> Option<PriorCall> {
    let args = argument_paths::children(site.child_by_field_name("arguments")?)?;
    let names: BTreeSet<_> = args
        .into_iter()
        .filter_map(|n| named(raw, n))
        .filter(|n| n != flag)
        .collect();
    if names.is_empty() {
        return None;
    }
    for stmt in prior.iter().rev() {
        if stmt.start_byte() <= site.start_byte() && site.end_byte() <= stmt.end_byte() {
            continue;
        }
        if stmt.kind() != "expression_statement" {
            return None;
        }
        let expr = stmt.named_child(0)?;
        if expr.kind() == "assignment_expression" {
            let lhs = expr.child_by_field_name("left")?;
            if !matches!(lhs.kind(), "field_expression" | "subscript_expression")
                || !matches!(
                    expr.child_by_field_name("right")?.kind(),
                    "true" | "false" | "number_literal"
                )
            {
                return None;
            }
            continue;
        }
        if expr.kind() != "call_expression" {
            return None;
        }
        let symbol = named(raw, expr.child_by_field_name("function")?)?;
        if symbol == named(raw, site.child_by_field_name("function")?)? {
            return None;
        }
        let earlier = argument_paths::children(expr.child_by_field_name("arguments")?)?;
        let last_arg = named(raw, *earlier.last()?)?;
        let mut common = earlier
            .into_iter()
            .filter_map(|n| named(raw, n))
            .filter(|n| names.contains(n));
        let shared = common.next()?;
        if common.next().is_some() || shared == last_arg {
            return None;
        }
        return Some(PriorCall {
            symbol,
            line: first.checked_add(expr.start_position().row)?,
            shared,
            last_arg,
        });
    }
    None
}

struct Target {
    symbol: String,
    arity: usize,
    position: usize,
}

fn step(def: &SupportingEvidence, target: &Target) -> Option<(Hop, Option<Target>)> {
    let raw = def.code.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let sites = symbols::index("c", &raw).ok()?;
    let function = sites
        .iter()
        .find(|s| s.kind == Kind::Definition && s.name == target.symbol)?
        .syntax_node(&tree)?;
    if function.child_by_field_name("declarator")?.kind() != "pointer_declarator" {
        return None;
    }
    let params = argument_paths::parameters(function)?;
    if params.len() != target.arity {
        return None;
    }
    let param = *params.get(target.position.checked_sub(1)?)?;
    if !matches!(
        &raw[param.child_by_field_name("type")?.byte_range()],
        "bool" | "_Bool"
    ) {
        return None;
    }
    let parameter = argument_paths::pointer_name(param, &raw)?;
    let body = function.child_by_field_name("body")?;
    let statements = argument_paths::children(body)?;
    let (exit, prior) = statements.split_last()?;
    if exit.kind() != "return_statement" {
        return None;
    }
    let value = exit.named_child(0)?;
    let (site, next, forwarded) = if &raw[value.byte_range()] == "NULL" {
        (*prior.last()?, None, None)
    } else {
        let call = match value.kind() {
            "call_expression" => value,
            "identifier" => {
                let stmt = prior.last()?;
                if stmt.kind() != "expression_statement" {
                    return None;
                }
                let assign = stmt.named_child(0)?;
                if assign.kind() != "assignment_expression"
                    || &raw[assign.child_by_field_name("operator")?.byte_range()] != "="
                    || named(&raw, assign.child_by_field_name("left")?)? != named(&raw, value)?
                {
                    return None;
                }
                assign.child_by_field_name("right")?
            }
            _ => return None,
        };
        if call.kind() != "call_expression" {
            return None;
        }
        let symbol = named(&raw, call.child_by_field_name("function")?)?;
        let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
        let mut positions = args
            .iter()
            .enumerate()
            .filter(|(_, a)| named(&raw, **a).as_ref() == Some(&parameter));
        let (index, arg) = positions.next()?;
        if positions.next().is_some() {
            return None;
        }
        (
            call,
            Some(Target {
                symbol,
                arity: args.len(),
                position: index + 1,
            }),
            Some(*arg),
        )
    };
    let first = def.source.start;
    let mut other_exits = exits(body, &raw, &parameter, first, forwarded)?;
    if next.is_none() {
        let terminal = other_exits.pop()?;
        if terminal.value || terminal.result != "NULL" {
            return None;
        }
    }
    Some((
        Hop {
            path: def.source.path.clone(),
            symbol: target.symbol.clone(),
            line: first.checked_add(site.start_position().row)?,
            returned: first.checked_add(exit.start_position().row)?,
            prior_call: forwarded.and_then(|_| prior_call(prior, site, &raw, first, &parameter)),
            parameter,
            other_exits,
        },
        next,
    ))
}

fn trace(cwd: &Path, m: &Material) -> Option<Vec<Hop>> {
    let d = selected(m)?;
    let binding = d.assignment.as_ref()?;
    let position = binding.position;
    let mut target = Target {
        symbol: d.callee.clone(),
        arity: binding.arity.unwrap_or(position),
        position,
    };
    let mut remaining = 2 * 1024 * 1024;
    let mut visited = BTreeSet::from([m.symbol.clone()]);
    let mut chain = Vec::new();
    for _ in 0..3 {
        if !identifier(&target.symbol) || !visited.insert(target.symbol.clone()) {
            return None;
        }
        let def = call_facts::effects::resolve(cwd, m, &target.symbol, &mut remaining)?;
        let (hop, next) = step(&def, &target)?;
        let mut hop = hop;
        if !chain.is_empty() {
            hop.prior_call = None;
        }
        chain.push(hop);
        let Some(next) = next else { return Some(chain) };
        target = next;
    }
    None
}

pub(in crate::code2book) fn include_returns(cwd: &Path, m: &mut Material) {
    if m.revision.len() < 40 || !m.revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let Some(chain) = trace(cwd, m) else { return };
    fn binding(m: &mut Material) -> Option<&mut Assignment> {
        m.calculation_steps
            .first_mut()?
            .definition
            .as_mut()?
            .decisions
            .first_mut()?
            .assignment
            .as_mut()
    }
    if let Some(b) = binding(m) {
        b.null_exit = chain
    }
    // Extra exits are optional. Never evict the original null path for them.
    let fits = |m: &Material| compact(&m.calculation_steps).is_ok_and(|s| s.len() <= 4096);
    if !fits(m) {
        if let Some(first) = binding(m).and_then(|b| b.null_exit.first_mut()) {
            first.prior_call = None;
        }
    }
    if !fits(m) {
        if let Some(last) = binding(m).and_then(|b| b.null_exit.last_mut()) {
            last.other_exits.clear();
        }
    }
    if !fits(m) {
        if let Some(b) = binding(m) {
            b.null_exit.clear()
        }
    }
}

fn output_evidence(m: &Material) -> Option<(&Decision, &Hop, &FlagExit)> {
    let d = selected(m)?;
    let chain = &d.assignment.as_ref()?.null_exit;
    let last = chain.last()?;
    if chain.first()?.symbol != d.callee {
        return None;
    }
    Some((d, last, last.other_exits.iter().find(|e| e.value)?))
}

pub(in crate::code2book) fn verified_output<'a>(
    m: &'a Material,
    callee: &str,
    line: usize,
) -> Option<&'a str> {
    let (d, _, _) = output_evidence(m)?;
    (d.callee == callee && d.call_line == line).then_some(d.flag.as_str())
}

// A forwarded address is not proof of what operation succeeded. Describe
// only the observed pairs and avoid assigning business meaning to the flag.
pub(in crate::code2book) fn output_term(m: &Material) -> Option<(String, String)> {
    let (d, last, alternate) = output_evidence(m)?;
    let meaning = format!(
        "布尔输出变量。{} 接收它的地址。沿已追踪的返回路径，{} 通过 *{} 写回结果。第 {} 行写入 true 后返回 {}，第 {} 行写入 false 后返回 NULL。",
        d.callee, last.symbol, last.parameter, alternate.line, alternate.result, last.line
    );
    Some((d.flag.clone(), meaning))
}

// Keep the directly observed operation distinct from the caller's higher-
// level goal. The earlier call shares an operand, but not the output pointer.
struct OutputPath<'a> {
    decision: &'a Decision,
    first: &'a Hop,
    earlier: &'a PriorCall,
    next: &'a Hop,
}

fn output_path(m: &Material) -> Option<OutputPath<'_>> {
    let (decision, _, _) = output_evidence(m)?;
    let [first, next, ..] = decision.assignment.as_ref()?.null_exit.as_slice() else {
        return None;
    };
    let earlier = first.prior_call.as_ref()?;
    Some(OutputPath {
        decision,
        first,
        earlier,
        next,
    })
}

pub(in crate::code2book) fn ordered_term(m: &Material) -> Option<(String, String)> {
    let OutputPath {
        decision,
        first,
        earlier,
        next,
    } = output_path(m)?;
    let meaning=format!(
        "在 {} 的这条返回路径上，先调用 {}，末尾实参是 {}，再调用 {}。两次调用都传入 {}。后一次调用的返回值原样返回给调用方，输出标志通过指针 {} 写回。",
        first.path,earlier.symbol,earlier.last_arg,next.symbol,earlier.shared,first.parameter
    );
    Some((decision.callee.clone(), meaning))
}

// The question supplies only the label. Require the observation plan to
// identify the same operation and failure exit, and the pinned chain to
// prove the actual flag write. Never derive a cause from that label.
pub(in crate::code2book) fn failure_term(m: &Material) -> Option<(String, String)> {
    let path = output_path(m)?;
    let d = path.decision;
    let (subject, operation) = m
        .question
        .trim_end_matches(['？', '?'])
        .strip_suffix("是否成功")?
        .rsplit_once("判断")?;
    let operation = operation.trim();
    let observe = &m.coverage.as_ref()?.observe;
    if d.returned != "NULL"
        || d.predicate.return_when()
        || !subject.trim_end().ends_with(&d.flag)
        || !crate::learn_cite::contains_word(subject, &d.flag)
        || d.assignment.as_ref()?.null_exit.iter().any(|hop| {
            hop.other_exits
                .iter()
                .any(|exit| !exit.value && exit.result != "NULL")
        })
        || !crate::learn_cite::contains_word(subject, &d.callee)
        || !(2..=12).contains(&operation.chars().count())
        || !operation
            .chars()
            .all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
        || !observe.contains(operation)
        || !observe.contains("失败")
        || !crate::learn_cite::contains_word(observe, "NULL")
    {
        return None;
    }
    let meaning = format!(
        "本节按 {} 返回后的 {} 判断。沿这条路径，{} 之后的 {} 返回 NULL，{} 为 false，调用方在第 {} 行返回 NULL。仅凭这个标志无法确定失败原因。",
        d.callee, d.flag, path.earlier.symbol, path.next.symbol, d.flag, d.return_line
    );
    Some((format!("{operation}失败"), meaning))
}

// Apply only to newly authored text. A scoped patch may replace a complete
// paragraph, so rebuilding the qualification must be idempotent.
pub(in crate::code2book) fn qualify_output(m: &Material, field: &str, text: &mut String) {
    if text.trim().is_empty() || !matches!(field, "explanation" | "recap" | "example_reason") {
        return;
    }
    let Some(OutputPath {
        decision,
        earlier,
        next,
        ..
    }) = output_path(m)
    else {
        return;
    };
    let flag = &decision.flag;
    let before = &earlier.symbol;
    let after = &next.symbol;
    if field != "example_reason"
        && (!(text.contains("成功") || text.contains("失败"))
            || !crate::learn_cite::contains_word(text, flag))
    {
        return;
    }
    let scope=match field {
        "explanation"=>format!("{before} 执行后，{after} 才接收输出指针。用 {flag} 判断成功或失败时，判断的是后一次调用的结果。仅凭这个标志无法单独确认 {before} 是否成功。"),
        "recap"=>format!("这里的成功或失败以 {before} 之后那次 {after} 的结果为准。仅凭 {flag} 不能判定 {before} 失败。"),
        _=>format!("沿这条路径，先执行 {before}，再执行 {after}。记录 {flag} 时，观察的是后一次调用写回的值。")
    };
    if field == "explanation" {
        let context = format!("在 {} 的这条返回路径上，", decision.callee);
        if text.starts_with(&scope) {
            text.insert_str(0, &context);
        } else if !text.contains(&scope) {
            text.insert_str(0, &format!("{context}{scope}"));
        }
        return;
    }
    if text.contains(&scope) {
        return;
    }
    if field == "recap" {
        if !text.ends_with(['。', '！', '？', '.', '!', '?']) {
            text.push('。');
        }
        text.push_str(&scope);
    } else {
        text.insert_str(0, &scope);
    }
}

fn wrong_origin(d: &Decision, chain: &[Hop], clause: &str) -> Option<String> {
    let [first, next, ..] = chain else {
        return None;
    };
    let earlier = first.prior_call.as_ref()?;
    if first.symbol != d.callee || !chain.last()?.other_exits.iter().any(|exit| exit.value) {
        return None;
    }
    let name = &earlier.symbol;
    let flag = &d.flag;
    if !clause.contains(name) || !clause.contains(flag) {
        return None;
    }
    if ["表示", "反映", "直接反映", "记录"]
        .iter()
        .any(|verb| clause == format!("{flag}{verb}{name}是否成功"))
        || ["直接写回", "写回", "直接设置"]
            .iter()
            .any(|verb| clause == format!("{name}{verb}{flag}"))
        || clause == format!("{flag}由{name}写回")
    {
        return Some(format!("{} 第 {} 行调用的 {} 没有接收输出指针 {}。第 {} 行把它传给 {}，请将 {} 的直接来源与前一步区分开。",first.path,earlier.line,name,first.parameter,first.line,next.symbol,flag));
    }
    None
}

pub(super) fn note(chain: &[Hop]) -> Option<String> {
    let last = chain.last()?;
    let names = chain
        .iter()
        .map(|h| h.symbol.as_str())
        .collect::<Vec<_>>()
        .join(" → ");
    let propagation = if chain.len() > 1 {
        "，外层逐级返回这个空指针"
    } else {
        ""
    };
    let alternative = last
        .other_exits
        .iter()
        .find(|e| e.value)
        .map(|e| {
            let lines = if e.line == e.returned {
                e.line.to_string()
            } else {
                format!("{} 至 {}", e.line, e.returned)
            };
            format!(
                "若执行到同一函数第 {lines} 行，则先把 *{} 设为 true，再返回 {}。",
                last.parameter, e.result
            )
        })
        .unwrap_or_default();
    Some(format!("沿返回值追踪 {names}。若执行到 {} 第 {} 至 {} 行，先把 *{} 设为 false，再返回 NULL{propagation}。{alternative}",last.path,last.line,last.returned,last.parameter))
}

// A lexical exit does not prove reachability for a given input. Require
// qualification only for explicit blanket claims about the named result.
pub(super) fn conflict(d: &Decision, chain: &[Hop], text: &str) -> Option<String> {
    let first = chain.first()?;
    let last = chain.last()?;
    static STORE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^a-zA-Z_0-9])([a-zA-Z_][a-zA-Z_0-9]*)(?:会)?(?:把|将)([a-zA-Z_][a-zA-Z_0-9]*)(?:设为|置为|写成)false").unwrap()
    });
    static DIRECT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^([a-zA-Z_][a-zA-Z_0-9]*)(?:本身)?直接(?:把|将)\*([a-zA-Z_][a-zA-Z_0-9]*)(?:设为|置为|写成)(?:true|false)$").unwrap()
    });
    static BEFORE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:尚未执行到|执行到|到达)?第([0-9]+)行之?前[，,]?([a-zA-Z_][a-zA-Z_0-9]*)(?:还|仍)?(?:未被写入|没有被写入|尚未赋值)").unwrap()
    });

    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^([a-zA-Z_][a-zA-Z_0-9]*)(?:\(\))?(?:本身)?",
            r"(?:(?:总是|一定|必定|始终|无条件)?(?:会)?返回(?:一块可用内存|非空指针|非空地址)|(?:不会|不可能|永远不会)返回NULL)$"
        )).unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        let plain = sentence.replace([' ', '\t', '`'], "");
        if plain.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        if let Some(error) = plain
            .split(['，', ',', '：', ':'])
            .find_map(|clause| wrong_origin(d, chain, clause))
        {
            return Some(error);
        }
        if let Some(claim) = DIRECT.captures(&plain) {
            if let Some(pair) = chain
                .windows(2)
                .find(|p| p[0].symbol == claim[1] && p[0].parameter == claim[2])
            {
                return Some(format!(
                    "{} 第 {} 行把 {} 传给 {}。已核实的写入位于 {} 第 {} 行，写入目标是 *{}。",
                    pair[0].path,
                    pair[0].line,
                    pair[0].parameter,
                    pair[1].symbol,
                    last.path,
                    last.line,
                    last.parameter
                ));
            }
        }
        if STORE
            .captures_iter(&plain)
            .any(|c| c[1] == last.symbol && c[2] == last.parameter)
        {
            return Some(format!(
                "{} 第 {} 行写入的是 *{}，即指针指向的布尔变量。",
                last.path, last.line, last.parameter
            ));
        }
        if BEFORE
            .captures_iter(&plain)
            .any(|c| c[1].parse::<usize>() == Ok(d.guard_line) && c[2] == d.flag)
        {
            return Some(format!("在已追踪的失败路径上，{} 在返回 NULL 前已通过 *{} 写入 false。第 {} 行是在调用返回后读取 {}。",last.symbol,last.parameter,d.guard_line,d.flag));
        }
        if CLAIM.captures(&plain).is_some_and(|c| c[1] == first.symbol) {
            return Some(format!(
                "{} 请说明非空返回的适用条件，不能省略源码中的空指针出口。",
                note(chain)?
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn check(code: &str) -> Option<(Hop, Option<Target>)> {
        let def = SupportingEvidence {
            source: Source {
                symbol: "load".into(),
                path: "x.c".into(),
                start: 20,
                end: 20 + code.lines().count() - 1,
                definition: None,
            },
            code: code.lines().map(str::to_owned).collect(),
        };
        step(
            &def,
            &Target {
                symbol: "load".into(),
                arity: 1,
                position: 1,
            },
        )
    }

    #[test]
    fn only_unchanged_results_and_exact_forwarding_are_followed() {
        let code = "void *load(bool *ok) {\n void *p;\n p = fetch(0,ok);\n return p;\n}";
        let (hop, next) = check(code).unwrap();
        assert_eq!((hop.line, hop.returned), (22, 23));
        let next = next.unwrap();
        assert_eq!(
            (next.symbol.as_str(), next.position, next.arity),
            ("fetch", 2, 2)
        );
        for other in [
            code.replace("return p;", "return other;"),
            code.replace("return p;", "p = other; return p;"),
            code.replace("0,ok", "ok,ok"),
            code.replace("0,ok", "0,&ok"),
            code.replace("bool *ok", "int *ok"),
        ] {
            assert!(check(&other).is_none(), "{other}");
        }
        let terminal = "void *load(bool *ok) {\n *ok = false;\n return NULL;\n}";
        assert!(check(terminal).unwrap().1.is_none());
        assert!(check(&terminal.replace("false", "true")).is_none());
    }

    #[test]
    fn terminal_writes_must_still_target_the_original_pointer() {
        assert!(check(
            "void *load(bool *ok) { if (x) { *ok=false; return NULL; } log(); return NULL; }"
        )
        .is_none());
        for stmt in [
            "ok = fallback;",
            "redirect(&ok);",
            "if (x) { bool *ok = other; *ok = true; }",
            "ok++;",
            "alias = ok;",
        ] {
            let code = format!("void *load(bool *ok) {{ {stmt} *ok = false; return NULL; }}");
            assert!(check(&code).is_none(), "{stmt}");
        }
    }

    #[test]
    fn paired_stores_are_branch_local_and_survive_replay() {
        let code="void *load(bool *ok) {\n if (ready) { *ok = true; /* write */ return item; }\n if (empty) { *ok=false; return NULL; }\n *ok = false;\n return NULL;\n}";
        let (hop, _) = check(code).unwrap();
        let saved = serde_json::to_value(&hop).unwrap();
        let restored: Hop = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.other_exits.len(), 2);
        let text = note(&[restored]).unwrap();
        assert!(
            text.contains("第 21 行") && text.contains("true，再返回 item"),
            "{text}"
        );
        assert!(check(&code.replace("*ok = true;", "*ok = true; touch();")).is_none());
        assert!(check(&code.replace("*ok = true;", "*ok = unknown;")).is_none());
        assert!(check("void *load(bool *ok) { /* ok */ return child(ok); }").is_some());
        let old: Hop = serde_json::from_value(
            json!({"path":"x.c","symbol":"load","line":2,"returned":3,"parameter":"ok"}),
        )
        .unwrap();
        assert!(!note(&[old]).unwrap().contains("true"));
    }

    #[test]
    fn only_a_straight_line_pair_can_describe_the_callee() {
        let code="void *load(bool *ok) { prepare(bin, count); state->done = true; return fetch(bin,ok); }";
        let prior = check(code).unwrap().0.prior_call.unwrap();
        assert_eq!(
            (
                prior.symbol.as_str(),
                prior.shared.as_str(),
                prior.last_arg.as_str()
            ),
            ("prepare", "bin", "count")
        );
        for other in [
            code.replace("prepare", "if (x) prepare"),
            code.replace("bin, count", "other, count"),
            code.replace("state->done = true", "bin = other"),
            code.replace("state->done = true", "if (stop) return NULL"),
        ] {
            assert!(check(&other).unwrap().0.prior_call.is_none(), "{other}");
        }
    }
}
