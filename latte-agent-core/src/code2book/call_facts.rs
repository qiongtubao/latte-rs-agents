//! Pinned C call sites, wrapper definitions and literal arguments.
//! Dynamic values and hypothetical self-checks are left to semantic review.
use super::*;
pub(super) mod effects;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Caller {
    pub source: Source,
    pub code: Vec<String>,
    pub call_lines: Vec<usize>,
    pub condition: Option<String>,
}

// Treat same-file definitions as supporting source, never as proof of
// dispatch. Follow only a direct return in an already cited C wrapper.
fn forwarded(raw: &str, source: &Source) -> Option<SupportingEvidence> {
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, source)?;
    let mut calls = sites
        .iter()
        .filter(|s| owner.contains_call(s) && source.start <= s.start && s.end <= source.end);
    let call = calls.next()?;
    if calls.next().is_some() || call.name == owner.name || !identifier(&call.name) {
        return None;
    }
    let line = raw.lines().nth(call.start.checked_sub(1)?)?.trim();
    let returned = line.strip_prefix("return")?.strip_suffix(';')?.trim();
    if returned != call.call_expression(raw)? || !returned.starts_with(&call.name) {
        return None;
    }
    unique_definition(raw, &sites, &source.path, &call.name)
}

pub(super) fn unique_definition(
    raw: &str,
    sites: &[symbols::Site],
    path: &str,
    name: &str,
) -> Option<SupportingEvidence> {
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == name);
    let def = defs.next()?;
    if defs.next().is_some() || def.end - def.start >= 64 {
        return None;
    }
    let code = raw
        .lines()
        .skip(def.start - 1)
        .take(def.end - def.start + 1)
        .map(str::to_owned)
        .collect();
    Some(SupportingEvidence {
        source: Source {
            path: path.to_owned(),
            symbol: def.name.clone(),
            start: def.start,
            end: def.end,
            definition: None,
        },
        code,
    })
}

#[derive(Serialize)]
pub(super) struct Forwarded {
    via: String,
    pub definition: SupportingEvidence,
}

pub(super) fn forwarded_sources(cwd: &Path, m: &Material) -> Vec<Forwarded> {
    let mut snippets = Vec::new();
    let mut remaining = 4096usize;
    let mut seen = BTreeSet::new();
    for cited in &m.supporting_evidence {
        let source = &cited.source;
        if syntax(&source.path).map(|s| s.0) != Some("c") {
            continue;
        }
        let Ok(raw) = pinned_source_text(cwd, &m.revision, &source.path, MAX_TARGET_SOURCE_BYTES)
        else {
            continue;
        };
        let Some(extra) = forwarded(&raw, source) else {
            continue;
        };
        let target = &extra.source;
        if (target.path == m.source_path && target.symbol == m.symbol)
            || m.supporting_evidence
                .iter()
                .any(|e| e.source.path == target.path && e.source.symbol == target.symbol)
            || !seen.insert(target.clone())
        {
            continue;
        }
        let snippet = Forwarded {
            via: source.symbol.clone(),
            definition: extra,
        };
        let Ok(encoded) = compact(&snippet) else {
            continue;
        };
        let Some(left) = remaining.checked_sub(encoded.len() + 1) else {
            continue;
        };
        remaining = left;
        snippets.push(snippet);
    }
    snippets
}

pub(super) fn forwarded_context(cwd: &Path, m: &Material) -> Option<Value> {
    let snippets = forwarded_sources(cwd, m);
    (!snippets.is_empty()).then(|| json!({
        "guide":"仅为辅助引文直接转调的同文件同名定义。按传入参数核对分支，区分前提和推论，不能据此断言实际运行路径。",
        "snippets":snippets
    }))
}

fn decimal(s: &str) -> Option<i32> {
    if (s.starts_with('0') && s.len() > 1) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

struct Arguments {
    count: usize,
    literals: BTreeMap<String, (usize, i32)>,
}

fn fixed_arguments(m: &Material) -> Option<Arguments> {
    let [caller] = m.callers.as_slice() else {
        return None;
    };
    let [line] = caller.call_lines.as_slice() else {
        return None;
    };
    if m.source_path != caller.source.path
        || !m.source_path.ends_with(".c")
        || !crate::learn_cite::contains_word(&m.coverage.as_ref()?.condition, &caller.source.symbol)
        || m.code.iter().map(String::len).sum::<usize>() > MAX_REPAIR_SOURCE_BYTES
    {
        return None;
    }
    let raw = m.code.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let callee = return_facts::definition(&tree, &raw, &m.symbol)?;
    let params = callee
        .child_by_field_name("declarator")?
        .child_by_field_name("parameters")?;
    let code = caller.code.join("\n");
    let origin = return_facts::parse_c(&code)?;
    let function = return_facts::definition(&origin, &code, &caller.source.symbol)?;
    let mut stack = vec![function.child_by_field_name("body")?];
    let mut args = None;
    while let Some(node) = stack.pop() {
        if node.kind() == "call_expression" {
            let target = node.child_by_field_name("function")?;
            if target.kind() == "identifier" && target.utf8_text(code.as_bytes()).ok()? == m.symbol
            {
                if args.is_some() || caller.source.start + node.start_position().row != *line {
                    return None;
                }
                args = node.child_by_field_name("arguments");
            }
        }
        stack.extend(node.named_children(&mut node.walk()));
    }
    let args = args?;
    if params.named_child_count() != args.named_child_count() {
        return None;
    }
    let mut fixed = BTreeMap::new();
    for i in 0..params.named_child_count() as u32 {
        let p = params.named_child(i)?;
        let a = args.named_child(i)?;
        // Comments are named AST nodes too. Never shift positional bindings.
        if p.kind() != "parameter_declaration" || a.is_extra() {
            return None;
        }
        if a.kind() != "number_literal"
            || p.child_by_field_name("type")?
                .utf8_text(raw.as_bytes())
                .ok()?
                != "int"
        {
            continue;
        }
        let name = p.child_by_field_name("declarator")?;
        if name.kind() == "identifier" {
            if let Some(value) = decimal(a.utf8_text(code.as_bytes()).ok()?) {
                fixed.insert(
                    name.utf8_text(raw.as_bytes()).ok()?.to_owned(),
                    (i as usize, value),
                );
            }
        }
    }
    (!fixed.is_empty()).then_some(Arguments {
        count: params.named_child_count(),
        literals: fixed,
    })
}

// A title is an example, never authority to override pinned call arguments.
pub(super) fn compatible_example(m: &Material, args: &[i64]) -> bool {
    fixed_arguments(m).is_none_or(|fixed| {
        fixed.count == args.len()
            && fixed.literals.values().all(|&(i, n)| args[i] == i64::from(n))
    })
}

// An excerpt can start inside a function. Give the writer its pinned
// declaration, not a guess about runtime argument values from the example.
pub(super) fn enclosing_signature(cwd: &Path, m: &Material) -> Option<Value> {
    if m.start_line <= 1 || graph_language(&m.source_path).ok()? != "c" {
        return None;
    }
    let raw = source_text(cwd, &m.revision, &m.source_path).ok()?;
    signature(&raw, &m.symbol, m.start_line, m.code.len())
}

pub(super) fn signature(raw: &str, symbol: &str, first: usize, count: usize) -> Option<Value> {
    let sites = symbols::index("c", raw).ok()?;
    let last = first.checked_add(count.checked_sub(1)?)?;
    let mut matching = sites.iter().filter(|s| {
        s.kind == Kind::Definition && s.name == symbol && s.start < first && s.end >= last
    });
    let owner = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    let header = owner.definition_header(raw)?.trim_end();
    let line = owner.start + header.lines().count().checked_sub(1)?;
    if line >= first {
        return None;
    }
    // Skip attributes and long leading documentation. Only expose a
    // self-contained declaration line that actually names this function.
    let text = header.lines().last()?.trim();
    let name = text
        .split_once('(')?
        .0
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .find(|s| !s.is_empty())?;
    if text.len() > 512 || !text.ends_with(')') || name != symbol {
        return None;
    }
    let mut result = json!({"line":line,"declaration":text});
    if first > line + 1 {
        if let Some(local) = preceding_local(raw, first, count) {
            result["preceding_local"] = local;
        }
    }
    Some(result)
}

// Include a complete adjacent initializer only as context. Parse in the
// original file so a declaration inside a block comment is never evidence.
fn preceding_local(raw: &str, first: usize, count: usize) -> Option<Value> {
    let row = first.checked_sub(2)?;
    let mut lines = raw.lines().skip(row);
    let source = lines.next()?;
    if source.len() > 512 || !source.trim_end().ends_with(';') {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let start = tree_sitter::Point::new(row, source.len() - source.trim_start().len());
    let end = tree_sitter::Point::new(row, source.trim_end().len());
    let node = tree.root_node().named_descendant_for_point_range(start, end)?;
    if node.kind() != "declaration" || node.has_error() || node.start_position() != start
        || node.end_position() != end || node.parent()?.kind() != "compound_statement"
    {
        return None;
    }
    let init = node.child_by_field_name("declarator")?;
    if init.kind() != "init_declarator" {
        return None;
    }
    let mut name = init.child_by_field_name("declarator")?;
    while name.kind() == "pointer_declarator" {
        name = name.child_by_field_name("declarator")?;
    }
    if name.kind() != "identifier" {
        return None;
    }
    let ident = name.utf8_text(raw.as_bytes()).ok()?;
    if !lines.take(count).any(|line| crate::learn_cite::contains_word(line, ident)) {
        return None;
    }
    Some(json!({"line":first - 1,"source":source}))
}

pub(super) fn writer_context(m: &Material) -> BTreeMap<&'static str, Value> {
    let mut facts = BTreeMap::new();
    if !m.callers.is_empty() {
        facts.insert("caller_context", json!(m.callers));
    }
    if let Some(fixed) = fixed_arguments(m) {
        let values: BTreeMap<_, _> = fixed
            .literals
            .into_iter()
            .map(|(name, (_, value))| (name, value))
            .collect();
        facts.insert("fixed_arguments", json!(values));
    }
    let source = Source {
        path: m.source_path.clone(),
        symbol: m.symbol.clone(),
        start: m.start_line,
        end: m.start_line + m.code.len().saturating_sub(1),
        definition: None,
    };
    if let Some(fact) = return_facts::extract(&source, &m.code) {
        facts.insert("direct_return", json!(fact));
    }
    facts
}

pub(super) fn relation(a: i32, op: &str, b: i32) -> Option<bool> {
    Some(match op {
        "大于" | ">" => a > b,
        "小于" | "<" => a < b,
        "大于等于" | ">=" | "≥" => a >= b,
        "小于等于" | "<=" | "≤" => a <= b,
        "等于" | "==" => a == b,
        "不等于" | "!=" => a != b,
        _ => return None,
    })
}

// A named example can contradict its own literals even when a lesson
// covers only a branch and has no fixed caller. Do not infer values from
// source, other examples, arbitrary expressions or hypothetical questions.
fn check_literal_relation(symbol: &str, input: &str) -> Result<(), String> {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:输入[：:]\s*)?(?:调用\s*)?([a-zA-Z_]\w*)\s*\(([^()]+)\)\s*[,，]\s*即\s*",
            r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(大于等于|小于等于|大于|小于|等于|不等于|>=|<=|==|!=|>|<|≥|≤)\s*",
            r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:的一组实参|的实参|的输入)?[。.]?$"
        )).unwrap()
    });
    let Some(c) = CLAIM.captures(input.trim()) else {
        return Ok(());
    };
    if &c[1] != symbol {
        return Ok(());
    }
    let mut values = BTreeMap::new();
    for arg in c[2].split(',') {
        let Some((name, value)) = arg.split_once('=') else {
            return Ok(());
        };
        let Some(n) = decimal(value.trim()) else {
            return Ok(());
        };
        if values.insert(name.trim(), n).is_some() {
            return Ok(());
        }
    }
    let (left, op, right) = (&c[3], &c[4], &c[5]);
    let (Some(a), Some(b)) = (values.get(left), values.get(right)) else {
        return Ok(());
    };
    let Some(valid) = relation(*a, op, *b) else {
        return Ok(());
    };
    if !valid {
        return Err(format!("example_input 中 {left}={a}、{right}={b} 与「{left} {op} {right}」矛盾，请按主例条件核对实参。"));
    }
    Ok(())
}

pub(super) fn check_input(m: &Material, input: &str) -> Result<(), String> {
    if m.experiment.is_some() || !input.contains(['=', '(']) {
        return Ok(());
    }
    check_literal_relation(&m.symbol, input)?;
    let Some(fixed) = fixed_arguments(m) else {
        return Ok(());
    };
    let caller = &m.callers[0];
    let verify = |name: &str, expected: i32, found: i32| {
        if expected == found {
            return Ok(());
        }
        Err(format!(
            "example_input 中 {name}={found} 与 {}:{} 的 {} 调用不符。主例子请按固定实参 {name}={expected} 推演，其他输入可放在 self_check。",
            caller.source.path, caller.call_lines[0], m.symbol
        ))
    };
    // Match whole input fields only. Never assign a value inferred from
    // part of a formula, a comparison or a nested call.
    for field in input.split(['，', '、', '：', ':', '；', ';', '。', '\n']) {
        let field = field.trim();
        let invocation = field
            .strip_prefix("调用函数")
            .or_else(|| field.strip_prefix("调用"))
            .unwrap_or(field)
            .trim();
        if let Some(args) = invocation
            .strip_prefix(&m.symbol)
            .and_then(|s| s.trim().strip_prefix('('))
            .and_then(|s| s.strip_suffix(')'))
        {
            let args: Vec<_> = args.split(',').map(str::trim).collect();
            if args.len() == fixed.count && !args.iter().any(|arg| arg.contains(['(', ')'])) {
                for (name, &(index, expected)) in &fixed.literals {
                    if let Some(found) = decimal(args[index]) {
                        verify(name, expected, found)?;
                    }
                }
            }
            continue;
        }
        for item in field.split(',') {
            let Some((name, value)) = item.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if let (Some(&(_, expected)), Some(found)) =
                (fixed.literals.get(name), decimal(value.trim()))
            {
                verify(name, expected, found)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_follow_unique_cited_returns_without_recursion_or_truncation() {
        let source = Source {
            path: "cache.h".into(),
            symbol: "easy".into(),
            start: 2,
            end: 4,
            definition: None,
        };
        let raw = "int impl(int x) { return deeper(x); }\nint easy(int x) {\n return impl(x);\n}";
        let extra = forwarded(raw, &source).unwrap();
        assert_eq!(extra.source.symbol, "impl");
        assert_eq!(extra.code, [raw.lines().next().unwrap()]);
        assert!(forwarded(&format!("{raw}\nint impl(int x) {{ return x; }}"), &source).is_none());
        assert!(forwarded(&raw.replace("return impl", "return 1 + impl"), &source).is_none());
        assert!(forwarded(&raw.replace("deeper(x)", &"\n".repeat(65)), &source).is_none());
        assert!(forwarded(raw, &Source { end: 2, ..source }).is_none());
    }

    #[test]
    fn signature_includes_adjacent_initializer_without_expanding_the_excerpt() {
        let raw = "void check(void) {\n  cache_t *cache = get_cache();\n  assert(cache);\n}";
        let view = signature(raw, "check", 3, 1).unwrap();
        assert_eq!(view["preceding_local"], json!({"line":2,"source":"  cache_t *cache = get_cache();"}));
        assert!(preceding_local(&raw.replace("assert(cache)", "assert(cache_ok)"), 3, 1).is_none());
        assert!(preceding_local("void f() { /*\nint x = 1;\n*/ use(x); }", 3, 1).is_none());
        assert!(preceding_local("void f() {\nint x;\nuse(x); }", 3, 1).is_none());
    }

    #[test]
    fn signature_must_enclose_the_entire_excerpt() {
        let raw = "void *\nalloc(size_t size) {\n  return run(size, &default_alloc);\n}\nvoid other(void) {}";
        assert_eq!(
            signature(raw, "alloc", 3, 2),
            Some(json!({"line":2,"declaration":"alloc(size_t size)"}))
        );
        assert!(signature(raw, "alloc", 2, 3).is_none());
        assert!(signature(raw, "other", 3, 1).is_none());
        assert!(signature(raw, "alloc", 3, 3).is_none());
    }

    fn fixture() -> Material {
        let mut m: Material = serde_json::from_value(json!({
            "revision":"abc","source_path":"main.c","symbol":"total","start_line":3,
            "code":["int total(int count, int price) {", "if (count < 0 || price < 0) return -1;", "return count * price;", "}"],
            "coverage":{"stages":["result"],"condition":"main 调用 total","observe":"输出六十"},
            "title":"计算","question":"计算什么","chapter_goal":"观察结果","previous":[]
        })).unwrap();
        m.callers.push(Caller {
            source: serde_json::from_value(
                json!({"path":"main.c","symbol":"main","start":7,"end":10}),
            )
            .unwrap(),
            code: [
                "int main() {",
                "int count = read_count();",
                "return total(count, 5);",
                "}",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            call_lines: vec![9],
            condition: None,
        });
        m
    }

    #[test]
    fn title_cannot_override_a_pinned_argument() {
        let mut m = fixture();
        m.title = "total(6, 10)".into();
        assert!(article_contract::primary_call::derive(&m).is_none());
        m.title = "total(12, 5)".into();
        assert!(article_contract::primary_call::derive(&m).is_some());
    }

    #[test]
    fn named_example_claims_must_agree_with_their_own_numbers_without_a_caller() {
        let mut m = fixture();
        m.callers.clear();
        for bad in [
            "调用 total(price=9, count=8)，即 count 大于 price 的一组实参",
            "total(count=8,price=8), 即 count != price",
            "输入：total(count=3,price=4)，即 count>=price。",
        ] {
            assert!(check_input(&m, bad).unwrap_err().contains("矛盾"));
        }
        for good in [
            "调用 total(price=8, count=9)，即 count 大于 price 的一组实参",
            "total(count=8,price=8), 即 count 小于等于 price",
            "total(count=3,price=4)，即 count > price - 2",
            "total(count=3,price=4)，即 count > price 吗？",
            "total(count=3,price=4)，即 count > other",
            "total(count=3,price=4,price=2)，即 count > price",
            "total(count=3,price=f())，即 count > price",
        ] {
            check_input(&m, good).unwrap();
        }
    }

    #[test]
    fn same_product_does_not_prove_the_caller_supplied_the_same_price() {
        let m = fixture();
        let facts = writer_context(&m);
        assert_eq!(facts["fixed_arguments"], json!({"price":5}));
        assert_eq!(facts["direct_return"]["line"], 5);
        assert_eq!(facts["direct_return"]["operation"], "乘法");
        for bad in [
            "手工教学推演输入：count=6、price=10。",
            "主例子：调用 total(6, 10)",
            "调用函数 total(6, 10)，其中 count 为 6，price 为 10",
            "count=6, price = 10",
            "total(6,10)",
        ] {
            let error = check_input(&m, bad).unwrap_err();
            assert!(
                error.contains("main.c:9") && error.contains("price=5"),
                "{error}"
            );
        }
        for good in [
            "输入：count=12、price=5。",
            "调用total(12,5)",
            "price==10",
            "price=10/2",
            "如果 price=10",
            "other_price=10",
            "total(g(1,2),5)",
        ] {
            check_input(&m, good).unwrap();
        }
    }

    #[test]
    fn ambiguous_or_dynamic_calls_do_not_grant_literal_facts() {
        for expr in [
            "total(count,price)",
            "total(count, 05)",
            "total(count, 5+1)",
            "total(count, 5) + total(count, 10)",
        ] {
            let mut m = fixture();
            m.callers[0].code[2] = format!("return {expr};");
            assert!(fixed_arguments(&m).is_none(), "{expr}");
        }
        let mut m = fixture();
        m.callers[0].call_lines.push(10);
        assert!(fixed_arguments(&m).is_none());
        let mut m = fixture();
        m.coverage.as_mut().unwrap().condition = "其他函数调用".into();
        assert!(fixed_arguments(&m).is_none());
        let mut m = fixture();
        m.experiment = Some(serde_json::from_value(json!({"article":"book/ch/total","revision":"abc","probe_sha256":"a".repeat(64),"input":"price=10","result":"60"})).unwrap());
        check_input(&m, "price=10").unwrap();
    }
}
