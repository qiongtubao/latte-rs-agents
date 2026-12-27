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
    excluded: &[std::ops::Range<usize>],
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
            if excluded
                .iter()
                .any(|span| span.contains(&store.start_byte()))
            {
                continue;
            }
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
    constants: Vec<(usize, bool)>,
    symbol: String,
    arity: usize,
    position: usize,
}

// Specialize only a direct boolean guard whose parameter occurs exactly
// once in the body. Any mutation, alias, shadowing or second use forfeits
// this proof. Never skip the syntax/escape checks inside a dead branch.
fn excluded_branches(
    body: Node<'_>,
    params: &[Node<'_>],
    raw: &str,
    target: &Target,
) -> Vec<std::ops::Range<usize>> {
    if target.constants.is_empty() || body.has_error() {
        return vec![];
    }
    let mut skipped = Vec::new();
    for &(slot, value) in &target.constants {
        let Some(param) = params.get(slot) else {
            continue;
        };
        let Some(ty) = param.child_by_field_name("type") else {
            continue;
        };
        if !matches!(&raw[ty.byte_range()], "bool" | "_Bool") {
            continue;
        }
        let Some(id) = param.child_by_field_name("declarator") else {
            continue;
        };
        if id.kind() != "identifier" {
            continue;
        }
        let name = &raw[id.byte_range()];
        let mut stack = vec![body];
        let mut uses = Vec::new();
        while let Some(node) = stack.pop() {
            if node.kind() == "identifier" && &raw[node.byte_range()] == name {
                uses.push(node);
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        let [usage] = uses.as_slice() else { continue };
        let Some(mut expr) = usage.parent() else {
            continue;
        };
        let mut taken = value;
        if expr.kind() == "unary_expression"
            && expr
                .child_by_field_name("operator")
                .is_some_and(|op| op.kind() == "!")
        {
            taken = !taken;
            let Some(parent) = expr.parent() else {
                continue;
            };
            expr = parent;
        }
        if expr.kind() != "parenthesized_expression" {
            continue;
        }
        let Some(branch) = expr.parent() else {
            continue;
        };
        if branch.kind() != "if_statement"
            || branch.child_by_field_name("condition") != Some(expr)
            || branch.parent() != Some(body)
        {
            continue;
        }
        if let Some(dead) =
            branch.child_by_field_name(if taken { "alternative" } else { "consequence" })
        {
            skipped.push(dead.byte_range());
        }
    }
    skipped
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
                constants: args
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, arg)| match arg.kind() {
                        "true" => Some((slot, true)),
                        "false" => Some((slot, false)),
                        _ => None,
                    })
                    .collect(),
                symbol,
                arity: args.len(),
                position: index + 1,
            }),
            Some(*arg),
        )
    };
    let first = def.source.start;
    let excluded = excluded_branches(body, &params, &raw, target);
    let mut other_exits = exits(body, &raw, &parameter, first, forwarded, &excluded)?;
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
        constants: vec![],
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

pub(super) mod claims;
mod outcome;
use outcome::ReturnedOutput;
pub(in crate::code2book) use outcome::{
    operation_terms, ordered_term, output_term, qualify_output, verified_output,
};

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
pub(super) fn conflict(m: &Material, d: &Decision, text: &str) -> Option<String> {
    let chain = &d.assignment.as_ref()?.null_exit;
    let output = ReturnedOutput::derive(d);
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
        if let Some(error) = output
            .as_ref()
            .and_then(|o| o.completion_conflict(m, &plain))
        {
            return Some(error);
        }
        if let Some(error) = output.as_ref().and_then(|o| {
            plain
                .split(['，', ',', '：', ':'])
                .find_map(|clause| o.wrong_origin(clause))
        }) {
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
                constants: vec![],
                symbol: "load".into(),
                arity: 1,
                position: 1,
            },
        )
    }

    #[test]
    fn only_constant_unmodified_boolean_guards_exclude_flag_writes() {
        let exits = |input: &str, body: &str| {
            let code = format!("void *load(bool *ok) {{ return read_data(ok, {input}); }}");
            let target = check(&code).unwrap().1.unwrap();
            let definition = SupportingEvidence {
                source: Source {
                    symbol: "read_data".into(),
                    path: "read.c".into(),
                    start: 10,
                    end: 14,
                    definition: None,
                },
                code: body.lines().map(str::to_owned).collect(),
            };
            let (hop, _) = step(&definition, &target).unwrap();
            hop.other_exits
                .into_iter()
                .map(|e| e.line)
                .collect::<Vec<_>>()
        };
        let code = "void *read_data(bool *ok, bool enabled) {\n if (!enabled) { *ok = false; return NULL; }\n if (found) { *ok = true; return item; }\n *ok = false; return NULL;\n}";
        assert_eq!(exits("true", code), [12]);
        assert_eq!(exits("false", code), [11, 12]);
        assert_eq!(exits("unknown", code), [11, 12]);
        assert_eq!(exits("false", &code.replace("!enabled", "enabled")), [12]);
        for change in ["enabled = false;", "mutate(&enabled);", "observe(enabled);"] {
            let changed = code.replacen("if (!enabled)", &format!("{change} if (!enabled)"), 1);
            assert_eq!(exits("true", &changed), [11, 12]);
        }
        let complex = code.replace("!enabled", "!enabled || other");
        assert_eq!(exits("true", &complex), [11, 12]);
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
