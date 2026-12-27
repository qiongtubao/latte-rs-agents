//! Distinguish a local absence from a path-wide denial. A delegated
//! comparison in source says nothing about reachability on every input.
use super::*;
use argument_paths::{children, parameters};
use tree_sitter::Node;

static DENIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:该|这条|整个|本次|此)?(?:调用|执行)?路径(?:中|上)?(?:未|没有|不|从未)(?:检查|判断|比较)\s*",
        r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:是否)?\s*(<=|>=|==|!=|≤|≥|<|>|小于等于|大于等于|小于|大于|等于|不等于)\s*",
        r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:[,，]\s*(?:(?:该|这项|这一)?(?:判断|检查|比较))?(?:交由|由)\s*",
        r"([a-zA-Z_][a-zA-Z_0-9]*)(?:\s*(?:完成|负责|执行))?)?$"
    )).unwrap()
});

pub(super) fn conflict<'a>(
    source: &Source,
    text: &str,
    load: impl FnOnce() -> Option<&'a str>,
) -> Option<String> {
    if !text.contains("路径") {
        return None;
    }
    let mut claims = text
        .split(['。', '；', ';', '\n'])
        .filter_map(|s| DENIAL.captures(s.trim()))
        .peekable();
    claims.peek()?;
    let raw = load()?;
    let Guard {
        name,
        line,
        a,
        op,
        b,
        at,
        conditional,
    } = guard(source, raw)?;
    for hit in claims {
        // With early exits, only flag an explicit attribution to the same
        // helper. The comparison may not run on a particular path.
        if hit
            .get(4)
            .map_or(conditional, |callee| callee.as_str() != name)
        {
            continue;
        }
        let expected = match &hit[2] {
            "≤" | "小于等于" => "<=",
            "≥" | "大于等于" => ">=",
            "小于" => "<",
            "大于" => ">",
            "等于" => "==",
            "不等于" => "!=",
            other => other,
        };
        let reversed = match op {
            "<" => ">",
            ">" => "<",
            "<=" => ">=",
            ">=" => "<=",
            other => other,
        };
        if (hit[1] == a && hit[3] == b && expected == op)
            || (hit[1] == b && hit[3] == a && expected == reversed)
        {
            return Some(format!(
                "固定版本 {}:{line} 的 {} 用 {name} 的结果决定分支，{name} 在 {}:{at} 包含对应比较 {a} {op} {b}。请区分函数体内未直接比较与整条路径未检查，说明判断由谁执行及适用条件",
                source.path, source.symbol, source.path
            ));
        }
    }
    None
}

struct Guard<'a> {
    name: &'a str,
    line: usize,
    a: String,
    op: &'a str,
    b: String,
    at: usize,
    conditional: bool,
}

fn guard<'a>(source: &Source, raw: &'a str) -> Option<Guard<'a>> {
    let sites = symbols::index("c", raw).ok()?;
    let tree = return_facts::parse_c(raw)?;
    let owner = defining_site(&sites, source)?;
    let caller = owner.syntax_node(&tree)?;
    let guard = *children(caller.child_by_field_name("body")?)?.first()?;
    if guard.kind() != "if_statement" {
        return None;
    }
    let mut call = plain(guard.child_by_field_name("condition")?)?;
    if call.kind() == "unary_expression"
        && &raw[call.child_by_field_name("operator")?.byte_range()] == "!"
    {
        call = plain(call.child_by_field_name("argument")?)?;
    }
    if call.kind() != "call_expression" {
        return None;
    }
    let name = &raw[call.child_by_field_name("function")?.byte_range()];
    let line = call.start_position().row + 1;
    if line < source.start || call.end_position().row + 1 > source.end || name == source.symbol {
        return None;
    }
    if sites
        .iter()
        .any(|s| s.name == name && matches!(s.kind, Kind::Macro(_)))
    {
        return None;
    }
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == name);
    let helper = defs.next()?;
    if defs.next().is_some() || helper.end - helper.start >= MAX_REPAIR_FUNCTION_LINES {
        return None;
    }
    let callee = helper.syntax_node(&tree)?;
    if caller.parent()?.kind() != "translation_unit"
        || callee.parent()?.kind() != "translation_unit"
    {
        return None;
    }
    let args = children(call.child_by_field_name("arguments")?)?;
    let params = parameters(callee)?;
    let caller_params = parameters(caller)?;
    if args.len() != params.len()
        || caller_params.iter().any(|p| {
            p.child_by_field_name("declarator")
                .is_none_or(|id| id.kind() != "identifier" || &raw[id.byte_range()] == name)
        })
    {
        return None;
    }
    let mut origins = BTreeMap::new();
    for (param, arg) in params.into_iter().zip(args) {
        let formal = param.child_by_field_name("declarator")?;
        let (pos, actual) = argument_paths::forwarded_parameter(caller, arg, raw)?;
        let ty = |p: Node<'_>| Some(&raw[p.child_by_field_name("type")?.byte_range()]);
        if formal.kind() != "identifier"
            || arg.kind() != "identifier"
            || ty(param)? != ty(*caller_params.get(pos)?)?
            || origins.insert(&raw[formal.byte_range()], actual).is_some()
        {
            return None;
        }
    }
    let (comparison, conditional) = result_comparison(callee, raw)?;
    let origin = |key| {
        origins
            .get(&raw[comparison.child_by_field_name(key)?.byte_range()])
            .map(String::as_str)
    };
    let (a, b) = (origin("left")?, origin("right")?);
    let op = &raw[comparison.child_by_field_name("operator")?.byte_range()];
    let at = comparison.start_position().row + 1;
    (a != b).then(|| Guard {
        name,
        line,
        a: a.to_owned(),
        op,
        b: b.to_owned(),
        at,
        conditional,
    })
}

// Only accept a direct return after zero or more simple early exits.
// Assignments, preprocessing, local aliases and nested calls are unknown.
fn result_comparison<'a>(function: Node<'a>, raw: &str) -> Option<(Node<'a>, bool)> {
    let body = children(function.child_by_field_name("body")?)?;
    let (last, prefix) = body.split_last()?;
    for stmt in prefix {
        if stmt.kind() != "if_statement" || stmt.child_by_field_name("alternative").is_some() {
            return None;
        }
        let test = plain(stmt.child_by_field_name("condition")?)?;
        if test.kind() != "binary_expression"
            || !matches!(
                &raw[test.child_by_field_name("operator")?.byte_range()],
                "<" | ">" | "<=" | ">=" | "==" | "!="
            )
            || !children(test)?
                .iter()
                .all(|n| matches!(n.kind(), "identifier" | "number_literal"))
        {
            return None;
        }
        let mut exit = stmt.child_by_field_name("consequence")?;
        if exit.kind() == "compound_statement" {
            let items = children(exit)?;
            let [one] = items.as_slice() else { return None };
            exit = *one;
        }
        if exit.kind() != "return_statement" {
            return None;
        }
    }
    if last.kind() != "return_statement" {
        return None;
    }
    let expr = plain(*children(*last)?.first()?)?;
    (expr.kind() == "binary_expression").then_some((expr, !prefix.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "static int within(int x,int y) {\n if(x<0) return 0;\n return x<=y;\n}\nint admit(int cap,int size) {\n if (!within(size,cap)) return 0;\n return 1;\n}";
    const CLAIM: &str = "观察返回值；该路径未检查 size 是否小于等于 cap，该判断交由 within";
    fn source() -> Source {
        Source {
            path: "src/rules.c".into(),
            symbol: "admit".into(),
            start: 5,
            end: 8,
            definition: None,
        }
    }

    #[test]
    fn delegated_comparison_tracks_positions_and_early_exits() {
        let check = |text| conflict(&source(), text, || Some(RAW));
        let why = check(CLAIM).unwrap();
        assert!(
            why.contains("rules.c:6") && why.contains("rules.c:3") && why.contains("size <= cap")
        );
        assert!(check("整个调用路径没有判断 cap >= size，由 within 完成。").is_some());
        for ok in [
            "该路径未检查 size <= cap",
            "该路径未检查 size <= cap，该判断交由 other",
            "该路径未检查 cap <= size，该判断交由 within",
            "该路径未检查 size < cap，该判断交由 within",
            "该路径未直接检查 size <= cap，该判断交由 within",
            "该路径未检查 size <= cap，该判断交由 within？",
            "admit 自身未检查 size <= cap，由 within 完成",
        ] {
            assert!(check(ok).is_none(), "{ok}");
        }
        let direct = RAW.replace("if(x<0) return 0;", "");
        assert!(
            conflict(&source(), "该调用路径未检查 size <= cap", || Some(
                &direct
            ))
            .is_some()
        );
    }

    #[test]
    fn skips_ambiguous_or_unproven_delegation() {
        for raw in [
            RAW.replace("size,cap", "size+1,cap"),
            RAW.replace("size,cap", "cap,size"),
            RAW.replace("return x<=y;", "return 1; /* x<=y */"),
            RAW.replace("if(x<0) return 0;", "x++;"),
            RAW.replace("!within", "size && !within"),
            format!("{RAW}\nint within(int i,int j){{return i==j;}}"),
            RAW.replace("return x<=y;", "return x<y;"),
        ] {
            assert!(conflict(&source(), CLAIM, || Some(&raw)).is_none(), "{raw}");
        }
        assert!(
            conflict(
                &Source {
                    start: 7,
                    ..source()
                },
                CLAIM,
                || Some(RAW)
            )
            .is_none()
        );
    }

    #[test]
    fn pinned_check_targets_only_the_faulty_observation() {
        let survey: Survey = serde_json::from_value(
            json!({"revision":"pinned","topic":"test","format":"md","files":{}}),
        )
        .unwrap();
        let article:Article=serde_json::from_value(json!({"key":"rules","title":"边界","question":"何时允许？",
            "source":source(),"coverage":{"stages":["branch"],"condition":"给定参数","observe":"观察结果",
            "contrast":{"condition":"修改输入","observe":CLAIM}}})).unwrap();
        let mut lines = ReferenceLines::new(Some(Path::new(".")));
        lines.pinned_files.insert(source().path, RAW.into());
        let index = indexed_definitions(&survey);
        let invalid = article
            .review_fields()
            .filter(|(field, text)| {
                experiment_reference_error(&survey, &index, &article, field, text, &mut lines)
                    .is_some()
            })
            .map(|(field, _)| field)
            .collect::<Vec<_>>();
        assert_eq!(invalid, ["coverage.contrast.observe"]);
    }
}
