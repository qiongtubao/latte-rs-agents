//! Distinguish a local absence from a path-wide denial. A delegated
//! comparison in source says nothing about reachability on every input.
use super::*;
use argument_paths::{children, parameters};
use tree_sitter::Node;
mod example;
pub(in crate::code2book) use example::Prediction;

static DENIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:该|这条|整个|本次|此)?(?:调用|执行)?路径(?:中|上)?(?:未|没有|不|从未)(?:检查|判断|比较)\s*",
        r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:是否)?\s*(<=|>=|==|!=|≤|≥|<|>|小于等于|大于等于|小于|大于|等于|不等于)\s*",
        r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:[,，]\s*(?:(?:该|这项|这一)?(?:判断|检查|比较))?(?:交由|由)\s*",
        r"([a-zA-Z_][a-zA-Z_0-9]*)(?:\s*(?:完成|负责|执行))?)?$"
    )).unwrap()
});

type External<'a> = (Source, &'a str, Node<'a>);

// Use an explicit citation as a hard boundary. If the writer supplied
// none, the graph must identify both this exact call and one definition.
// In either case linkage and both source ranges are checked in pinned Git.
pub(super) fn pinned(
    lines: &mut ReferenceLines<'_>,
    survey: &Survey,
    definitions: &Definitions<'_>,
    article: &Article,
    text: &str,
) -> Option<String> {
    let source = &article.source;
    let cwd = lines.cwd?;
    let mut paths = argument_paths::Paths::new(cwd, &survey.revision);
    check(
        source,
        text,
        || lines.pinned(cwd, survey, &source.path).ok(),
        |name, line| {
            let [(path, def)] = definitions.get(name)?.as_slice() else {
                return None;
            };
            if *path == source.path {
                return None;
            }
            let mut cited = article
                .supporting_sources
                .iter()
                .filter(|s| s.symbol == name);
            let target = match cited.next() {
                Some(target) if target.path == *path && cited.next().is_none() => target.clone(),
                Some(_) => return None,
                None => {
                    if !call_sites(definitions, &source.symbol, name)
                        .contains(&(source.path.as_str(), line))
                    {
                        return None;
                    }
                    Source {
                        path: (*path).to_owned(),
                        symbol: name.to_owned(),
                        start: usize::try_from(def["start"].as_u64()?).ok()?,
                        end: usize::try_from(def["end"].as_u64()?).ok()?,
                        definition: None,
                    }
                }
            };
            let span = indexed_definition(survey, &target)?;
            if span.end.checked_sub(span.start)? >= MAX_REPAIR_FUNCTION_LINES {
                return None;
            }
            let (raw, node) = paths.cited_guard(&source.path, line, &target)?;
            if node.start_position().row + 1 != span.start
                || node.end_position().row + 1 != span.end
            {
                return None;
            }
            Some((target, raw, node))
        },
    )
}

fn check<'a, 'b>(
    source: &Source,
    text: &str,
    load: impl FnOnce() -> Option<&'a str>,
    external: impl FnOnce(&str, usize) -> Option<External<'b>>,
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
        forwarding,
        path,
        line,
        a,
        op,
        b,
        at,
        conditional,
        ..
    } = guard(source, raw, external)?;
    let leaf = forwarding.last().copied().unwrap_or(name);
    for hit in claims {
        // With early exits, only flag an explicit attribution to the same
        // helper. The comparison may not run on a particular path.
        if hit
            .get(4)
            .map_or(conditional, |callee| callee.as_str() != leaf)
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
        let reversed = match op.as_str() {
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
                "固定版本 {}:{line} 的 {} 用 {name} 的结果决定分支，{leaf} 在 {}:{at} 包含对应比较 {a} {op} {b}。请区分函数体内未直接比较与整条路径未检查，说明判断由谁执行及适用条件",
                source.path, source.symbol, path
            ));
        }
    }
    None
}

struct Guard<'a> {
    name: &'a str,
    forwarding: Vec<&'a str>,
    path: String,
    line: usize,
    a: String,
    op: String,
    b: String,
    at: usize,
    conditional: bool,
    shape: Option<example::Shape>,
}

fn guard<'a, 'b>(
    source: &Source,
    raw: &'a str,
    external: impl FnOnce(&str, usize) -> Option<External<'b>>,
) -> Option<Guard<'a>> {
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
    let (citation, code, mut callee) = if let Some(helper) = defs.next() {
        if defs.next().is_some() {
            return None;
        }
        (None, raw, helper.syntax_node(&tree)?)
    } else {
        let (target, code, node) = external(name, line)?;
        (Some(target), code, node)
    };
    if callee.end_position().row - callee.start_position().row >= MAX_REPAIR_FUNCTION_LINES
        || caller.parent()?.kind() != "translation_unit"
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
        let caller_param = *caller_params.get(pos)?;
        if formal.kind() != "identifier"
            || arg.kind() != "identifier"
            || code[param.child_by_field_name("type")?.byte_range()]
                != raw[caller_param.child_by_field_name("type")?.byte_range()]
            || origins.insert(&code[formal.byte_range()], actual).is_some()
        {
            return None;
        }
    }
    // A cited external definition only authorizes that one source span.
    // Locally, compose parameter maps across pure integer forwarding calls.
    let mut forwarding = Vec::new();
    let (comparison, conditional) = loop {
        if let Some(result) = result_comparison(callee, code) {
            break result;
        }
        if citation.is_some() || forwarding.len() >= MAX_FORWARDERS {
            return None;
        }
        let call = forwarding_call(callee)?;
        let target = call.child_by_field_name("function")?;
        let next = &raw[target.byte_range()];
        if target.kind() != "identifier"
            || next == name
            || next == source.symbol
            || forwarding.contains(&next)
            || origins.contains_key(next)
            || sites
                .iter()
                .any(|s| s.name == next && matches!(s.kind, Kind::Macro(_)))
        {
            return None;
        }
        let mut defs = sites
            .iter()
            .filter(|s| s.kind == Kind::Definition && s.name == next);
        let helper = defs.next()?.syntax_node(&tree)?;
        if defs.next().is_some()
            || helper.parent()?.kind() != "translation_unit"
            || helper.end_position().row - helper.start_position().row >= MAX_REPAIR_FUNCTION_LINES
        {
            return None;
        }
        example::integer_function(raw, callee)?;
        example::integer_function(raw, helper)?;
        let args = children(call.child_by_field_name("arguments")?)?;
        let params = parameters(helper)?;
        if args.len() != params.len() {
            return None;
        }
        let mut mapped = BTreeMap::new();
        for (param, arg) in params.into_iter().zip(args) {
            if arg.kind() != "identifier" {
                return None;
            }
            let formal = &raw[param.child_by_field_name("declarator")?.byte_range()];
            let origin = origins.get(&raw[arg.byte_range()])?;
            if mapped.insert(formal, origin.clone()).is_some() {
                return None;
            }
        }
        forwarding.push(next);
        origins = mapped;
        callee = helper;
    };
    let origin = |key| {
        origins
            .get(&code[comparison.child_by_field_name(key)?.byte_range()])
            .map(String::as_str)
    };
    let (a, b) = (origin("left")?, origin("right")?);
    let op = &code[comparison.child_by_field_name("operator")?.byte_range()];
    let at = comparison.start_position().row + 1;
    if citation
        .as_ref()
        .is_some_and(|s| at < s.start || comparison.end_position().row + 1 > s.end)
    {
        return None;
    }
    (a != b).then(|| Guard {
        shape: example::shape(raw, caller, code, callee),
        path: citation.as_ref().unwrap_or(source).path.clone(),
        name,
        forwarding,
        line,
        a: a.to_owned(),
        op: op.to_owned(),
        b: b.to_owned(),
        at,
        conditional,
    })
}

pub(in crate::code2book) const MAX_FORWARDERS: usize = 4;

// Resolve only the source link for review. No numeric outcome is inferred.
pub(in crate::code2book) fn forwards_at(
    raw: &str,
    owner: &str,
    line: u64,
    target: &str,
) -> Option<()> {
    let tree = return_facts::parse_c(raw)?;
    let func = return_facts::definition(&tree, raw, owner)?;
    let call = forwarding_call(func)?;
    let name = call.child_by_field_name("function")?;
    (name.kind() == "identifier"
        && &raw[name.byte_range()] == target
        && call.start_position().row as u64 == line)
        .then_some(())
}

fn forwarding_call(function: Node<'_>) -> Option<Node<'_>> {
    let body = children(function.child_by_field_name("body")?)?;
    let [stmt] = body.as_slice() else { return None };
    if stmt.kind() != "return_statement" {
        return None;
    }
    let expressions = children(*stmt)?;
    let [expr] = expressions.as_slice() else {
        return None;
    };
    let call = plain(*expr)?;
    (call.kind() == "call_expression").then_some(call)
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
    fn conflict<'a>(
        source: &Source,
        text: &str,
        load: impl FnOnce() -> Option<&'a str>,
    ) -> Option<String> {
        check(source, text, load, |_, _| None)
    }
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
    #[test]
    fn cross_file_guard_requires_a_unique_compatible_pinned_and_cited_definition() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let helper = "int within(int amount, int limit) {\n return amount <= limit;\n}";
        let caller =
            "int admit(int cap, int size) {\n if (!within(size,cap)) return 0;\n return 1;\n}";
        let decl = "extern int within(int, int);";
        for (path, code) in [
            ("limits.c", helper.to_owned()),
            ("local.h", format!("static inline {helper}")),
            ("private.c", format!("static {helper}")),
            ("wrong.c", helper.replace("int amount", "bool amount")),
            ("caller.c", format!("{decl}\n{caller}")),
            ("include.c", format!("#include \"local.h\"\n{caller}")),
            ("late.c", format!("\n{caller}\n#include \"local.h\"")),
            ("unknown.c", format!("\n{caller}")),
            ("other.c", format!("{decl}\n{caller}\n{helper}")),
            (
                "swap.c",
                format!("{decl}\n{}", caller.replace("size,cap", "cap,size")),
            ),
            ("bad.c", format!("extern int within(int);\n{caller}")),
        ] {
            std::fs::write(cwd.join(path), code).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        let revision = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        // Rechecking a stored outline must ignore both working tree changes.
        std::fs::write(cwd.join("limits.c"), helper.replace("<=", ">")).unwrap();
        std::fs::write(cwd.join("caller.c"), "").unwrap();
        let verify = |from: &str,
                      to: &str,
                      end: Option<usize>,
                      call_line: usize,
                      duplicate: bool| {
            let file = |path: &str| json!({"result":{"definitions":[{"path":path,"symbol":"within","start":1,"end":3}]}});
            let mut survey:Survey = serde_json::from_value(json!({"revision":revision.trim(),"topic":"test","format":"md","files":{(to):file(to)}})).unwrap();
            if duplicate {
                survey.files.insert("other.c".into(), file("other.c"));
            }
            survey.files.insert(
                from.to_owned(),
                json!({"result":{"definitions":[
                    {"path":from,"symbol":"admit","start":2,"end":5,"calls":[[call_line,"within"]]}
                ]}}),
            );
            let article: Article = serde_json::from_value(
                json!({"key":"entry","title":"入口","question":"何时允许？",
                "source":{"path":from,"symbol":"admit","start":2,"end":5},
                "supporting_sources":end.map(|n| vec![json!({"path":to,"symbol":"within","start":1,"end":n})]).unwrap_or_default(),
                "coverage":{"stages":["state"],"condition":"给定参数","observe":CLAIM}}),
            )
            .unwrap();
            experiment_reference_error(
                &survey,
                &indexed_definitions(&survey),
                &article,
                "coverage.observe",
                CLAIM,
                &mut ReferenceLines::new(Some(cwd)),
            )
        };
        let reason = verify("caller.c", "limits.c", Some(3), 3, false).unwrap();
        assert!(
            reason.contains("caller.c:3")
                && reason.contains("limits.c:2")
                && reason.contains("size <= cap"),
            "{reason}"
        );
        assert_eq!(
            verify("caller.c", "limits.c", None, 3, false).as_deref(),
            Some(reason.as_str())
        );
        assert!(verify("caller.c", "limits.c", None, 4, false).is_none());
        assert!(verify("caller.c", "limits.c", None, 3, true).is_none());
        assert!(verify("include.c", "local.h", Some(2), 3, false).is_some());
        for (from, to) in [
            ("caller.c", "private.c"),
            ("caller.c", "wrong.c"),
            ("caller.c", "local.h"),
            ("unknown.c", "limits.c"),
            ("late.c", "local.h"),
            ("swap.c", "limits.c"),
            ("bad.c", "limits.c"),
        ] {
            assert!(
                verify(from, to, Some(3), 3, false).is_none(),
                "{from} -> {to}"
            );
        }
        assert!(verify("caller.c", "limits.c", Some(1), 3, false).is_none());
        assert!(verify("caller.c", "limits.c", Some(3), 3, true).is_none());
    }
}
