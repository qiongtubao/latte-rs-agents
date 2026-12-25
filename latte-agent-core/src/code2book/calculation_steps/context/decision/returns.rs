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
    let (site, next) = if &raw[value.byte_range()] == "NULL" {
        let store = prior.last()?;
        if store.kind() != "expression_statement"
            || raw[store.byte_range()]
                .split_whitespace()
                .collect::<String>()
                != format!("*{parameter}=false;")
        {
            return None;
        }
        (*store, None)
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
        let position = positions.next()?.0 + 1;
        if positions.next().is_some() {
            return None;
        }
        (
            call,
            Some(Target {
                symbol,
                arity: args.len(),
                position,
            }),
        )
    };
    // Do not infer identity through reassignment, aliasing or multiple
    // uses of the forwarded parameter.
    let uses = raw[body.byte_range()]
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|id| *id == parameter)
        .count();
    if next.is_some() && uses != 1 {
        return None;
    }
    let first = def.source.start;
    Some((
        Hop {
            path: def.source.path.clone(),
            symbol: target.symbol.clone(),
            line: first + site.start_position().row,
            returned: first + exit.start_position().row,
            parameter,
        },
        next,
    ))
}

fn trace(cwd: &Path, m: &Material) -> Option<Vec<Hop>> {
    let d = selected(m)?;
    let position = d.assignment.as_ref()?.position;
    // The bound address is the last argument of this call.
    let mut target = Target {
        symbol: d.callee.clone(),
        arity: position,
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
    if !compact(&m.calculation_steps).is_ok_and(|s| s.len() <= 4096) {
        if let Some(b) = binding(m) {
            b.null_exit.clear()
        }
    }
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
    Some(format!("沿返回值追踪 {names}。若执行到 {} 第 {} 至 {} 行，先把 *{} 设为 false，再返回 NULL{propagation}。",last.path,last.line,last.returned,last.parameter))
}

// A lexical exit does not prove reachability for a given input. Require
// qualification only for explicit blanket claims about the named result.
pub(super) fn conflict(d: &Decision, chain: &[Hop], text: &str) -> Option<String> {
    let first = chain.first()?;
    let last = chain.last()?;
    static STORE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^a-zA-Z_0-9])([a-zA-Z_][a-zA-Z_0-9]*)(?:会)?(?:把|将)([a-zA-Z_][a-zA-Z_0-9]*)(?:设为|置为|写成)false").unwrap()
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
}
