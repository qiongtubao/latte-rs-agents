//! Check a simple input contract before any executable code can change it.
//! Only a direct assertion on two named parameters is evidence.
use super::*;
use tree_sitter::Node;

static FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)([A-Za-z_][A-Za-z_0-9]*)\s*(?:为|==|=)\s*(?:true(?-u:\b)|真)").unwrap()
});
static NONNULL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)([A-Za-z_][A-Za-z_0-9]*)\s*(?:!=|非|不等于)\s*NULL(?-u:\b)").unwrap()
});

pub(super) fn check(
    lines: &mut ReferenceLines<'_>,
    survey: &Survey,
    source: &Source,
    condition: &str,
    observe: &str,
) -> Option<String> {
    if !condition.contains("NULL")
        || condition.contains(['或', '否', '？', '?'])
        || condition.contains("||")
        || [
            "分别",
            "否则",
            "改为",
            "切换",
            "排除",
            "避免",
            "并非",
            "不是",
            "不能",
            "不应",
            "不允许",
            "禁止",
        ]
        .iter()
        .any(|term| condition.contains(term))
        || condition.contains("断言")
        || claims_failure(observe)
        || observe.contains("触发断言")
        || observe.contains("abort")
    {
        return None;
    }
    let mut flags = FLAG.captures_iter(condition);
    let flag = flags.next()?;
    let mut ptrs = NONNULL.captures_iter(condition);
    let ptr = ptrs.next()?;
    if flags.next().is_some() || ptrs.next().is_some() {
        return None;
    }
    for hit in [&flag, &ptr] {
        let before = condition[..hit.get(0)?.start()].trim_end();
        if before.ends_with(['!', '.', '>']) {
            return None;
        }
    }
    let span = indexed_definition(survey, source)?;
    if span.end.checked_sub(span.start)? >= MAX_REPAIR_FUNCTION_LINES {
        return None;
    }
    let raw = lines.pinned(lines.cwd?, survey, &source.path).ok()?;
    let code = function_text(raw, &span)?;
    let offset = required_null(&code, &source.symbol, &flag[1], &ptr[1])?;
    let line = span.start + offset;
    if !(source.start..=source.end).contains(&line) {
        return None;
    }
    Some(format!(
        "固定版本 {}:{line} 的断言要求 {} 为 true 时 {} 必须为 NULL。当前实验同时指定该标志为真和指针非 NULL，请按实际调用实参修正。",
        source.path, &flag[1], &ptr[1]
    ))
}

fn required_null(code: &str, symbol: &str, flag: &str, ptr: &str) -> Option<usize> {
    let sites = symbols::index("c", code).ok()?;
    let site = sites.iter().find(|s| {
        s.kind == Kind::Definition
            && s.name == symbol
            && s.start == 1
            && s.end == code.lines().count()
    })?;
    let tree = return_facts::parse_c(code)?;
    let function = site.syntax_node(&tree)?;
    let params = argument_paths::parameters(function)?;
    let named = |n: Node<'_>, name: &str| n.kind() == "identifier" && &code[n.byte_range()] == name;
    if !params.iter().any(|p| {
        p.child_by_field_name("declarator")
            .is_some_and(|n| named(n, flag))
    }) || !params
        .iter()
        .any(|p| argument_paths::pointer_name(*p, code).as_deref() == Some(ptr))
    {
        return None;
    }
    for stmt in argument_paths::children(function.child_by_field_name("body")?)? {
        if stmt.kind() == "declaration" && !code[stmt.byte_range()].contains('=') {
            continue;
        }
        let call = stmt.named_child(0)?;
        if stmt.kind() != "expression_statement"
            || call.kind() != "call_expression"
            || !named(call.child_by_field_name("function")?, "assert")
        {
            return None;
        }
        let test = argument(call)?;
        if op(test, code) != Some("||") {
            return None;
        }
        let left = plain(test.child_by_field_name("left")?)?;
        let right = plain(test.child_by_field_name("right")?)?;
        if op(left, code) == Some("!")
            && named(plain(left.child_by_field_name("argument")?)?, flag)
            && op(right, code) == Some("==")
            && named(plain(right.child_by_field_name("left")?)?, ptr)
            && &code[plain(right.child_by_field_name("right")?)?.byte_range()] == "NULL"
        {
            return Some(stmt.start_position().row);
        }
        return None;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_contradictory_normal_calls_are_rejected() {
        let source: Source = serde_json::from_value(json!({
            "path":"a.c","symbol":"alloc","start":1,"end":4
        }))
        .unwrap();
        let survey: Survey = serde_json::from_value(json!({
            "revision":"pinned","topic":"test","format":"md",
            "files":{"a.c":{"result":{"definitions":[source]}}}
        }))
        .unwrap();
        let mut lines = ReferenceLines::new(Some(Path::new(".")));
        lines.pinned_files.insert("a.c".into(),
            "int alloc(bool internal, void *cache) {\n assert(!internal || cache == NULL);\n return 1;\n}".into());
        let mut check_case =
            |condition, observe| check(&mut lines, &survey, &source, condition, observe);
        let invalid = "经入口以 internal 为 true 转发，zero 为 false 且 cache 非 NULL";
        assert!(check_case(invalid, "观察正常返回")
            .unwrap()
            .contains("a.c:2"));
        assert!(check_case("internal == true 且 cache != NULL", "观察正常返回").is_some());
        assert!(check_case(invalid, "观察断言失败").is_none());
        for acceptable in [
            "internal 为 true 且 cache 为 NULL",
            "internal 为 false 且 cache 非 NULL",
            "internal 为真或 cache 非 NULL",
            "避免 internal 为 true 且 cache 非 NULL",
            "ctx->internal 为 true 且 cache 非 NULL",
            "internal 为 true 时随后改为 cache 非 NULL",
        ] {
            assert!(check_case(acceptable, "观察正常返回").is_none());
        }
    }

    #[test]
    fn only_direct_parameter_contracts_before_mutation() {
        let code = "INLINE void *\nalloc(bool internal, void *cache) {\n void *result;\n assert(!internal || cache == NULL);\n return result;\n}";
        let check = |body: &str| required_null(body, "alloc", "internal", "cache");
        assert_eq!(check(code), Some(3));
        for change in ["cache = NULL; assert", "if (enabled) assert", "// assert"] {
            assert_eq!(check(&code.replace("assert", change)), None);
        }
        assert_eq!(check(&code.replace("==", "!=")), None);
        assert_eq!(check(&code.replace("!internal", "!other")), None);
    }
}
