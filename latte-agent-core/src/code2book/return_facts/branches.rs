//! Evidence for a contiguous suffix of guarded returns. These edges start
//! at the indicated test. They imply nothing about reaching it from entry.
use super::*;

#[derive(Serialize)]
struct Exit {
    line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expression: Option<String>,
}

#[derive(Serialize)]
struct Guard {
    line: usize,
    condition: String,
    when_true: Exit,
    when_false_next: usize,
}

#[derive(Serialize)]
struct Tail {
    guards: Vec<Guard>,
    fallthrough: Exit,
}

fn returned(mut node: Node<'_>, code: &str, start: usize) -> Option<Exit> {
    if node.kind() == "compound_statement" {
        let statements = argument_paths::children(node)?;
        let [stmt] = statements.as_slice() else {
            return None;
        };
        node = *stmt;
    }
    if node.kind() != "return_statement" || node.start_position().row != node.end_position().row {
        return None;
    }
    let parts = argument_paths::children(node)?;
    let [expr] = parts.as_slice() else {
        return None;
    };
    let text = &code[unparen(*expr)?.byte_range()];
    if text.len() > 256 {
        return None;
    }
    let value = text.parse::<bool>().ok();
    Some(Exit {
        line: start + node.start_position().row,
        value,
        expression: value.is_none().then(|| text.to_owned()),
    })
}

fn extract(code: &str, source: &Source, span: &Definition) -> Option<Tail> {
    if span.start == 0
        || span.end.checked_sub(span.start)? >= MAX_REPAIR_FUNCTION_LINES
        || code.len() > MAX_REPAIR_SOURCE_BYTES
        || !code.contains("return")
    {
        return None;
    }
    // A project attribute macro may confuse the signature parser. Require
    // an exact Code Graph definition and a fully parsed compound body.
    let sites = symbols::index("c", code).ok()?;
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == source.symbol);
    let site = defs.next()?;
    if defs.next().is_some() || site.start != 1 || site.end != span.end - span.start + 1 {
        return None;
    }
    let tree = parse_c(code)?;
    let body = site.syntax_node(&tree)?.child_by_field_name("body")?;
    let statements = argument_paths::children(body)?;
    let (last, prior) = statements.split_last()?;
    let fallthrough = returned(*last, code, span.start)?;
    // Restrict this table to Boolean tails. Earlier returns can be
    // expressions: preserve the syntax without evaluating their values.
    fallthrough.value?;
    let mut next = fallthrough.line;
    let mut guards = Vec::new();
    for stmt in prior.iter().rev().take(4) {
        if stmt.kind() != "if_statement" || stmt.child_by_field_name("alternative").is_some() {
            break;
        }
        let line = span.start + stmt.start_position().row;
        if span.start + stmt.end_position().row >= next || fallthrough.line - line >= MAX_EXCERPT {
            break;
        }
        let Some(exit) = returned(stmt.child_by_field_name("consequence")?, code, span.start)
        else {
            break;
        };
        let condition = &code[stmt.child_by_field_name("condition")?.byte_range()];
        if condition.len() > 256 {
            break;
        }
        guards.push(Guard {
            line,
            condition: condition.into(),
            when_true: exit,
            when_false_next: next,
        });
        next = line;
    }
    guards.reverse();
    (!guards.is_empty()).then_some(Tail {
        guards,
        fallthrough,
    })
}

pub(super) fn context(raw: &str, code: &str, source: &Source, span: &Definition) -> Option<Value> {
    let tail = extract(code, source, span)?;
    let start = tail.guards.first()?.line;
    let end = tail.fallthrough.line;
    if end <= source.end || start > source.end + MAX_EXCERPT {
        return None;
    }
    let range = Source {
        start,
        end,
        definition: Some(span.clone()),
        ..source.clone()
    };
    let lines = excerpt_from_text(raw, &range).ok()?;
    let value = json!({"source":range,"kind":"body_range","code":lines,"return_edges":tail});
    (compact(&value).ok()?.len() <= MAX_REVIEW_TAIL_BYTES).then_some(value)
}

// Match only explicit statements in one clause about a named guard, its
// returned literal and an excluded return line. Never infer a predicate
// from natural language or assume uniqueness across the whole function.
pub(in crate::code2book) fn conflict(
    code: &str,
    source: &Source,
    span: &Definition,
    text: &str,
) -> Option<String> {
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
        r"(?:^|[，,；;。\s])(?:第\s*)?([0-9]+)\s*行[^0-9。；;？?\n]{0,64}?",
        r"(?:则|就)(?:直接|会)?返回\s*(true|false)\s*[，,]\s*",
        r"(?:观察不到|不会执行到|不会走到|无法到达)\s*(?:第\s*)?([0-9]+)\s*行的?\s*(?:返回|return)"
    )).unwrap()
    });
    if !text.contains("返回") || text.contains(['？', '?']) {
        return None;
    }
    let hit = CLAIM.captures(text)?;
    let tail = extract(code, source, span)?;
    let guard = tail.guards.last()?;
    let end = &tail.fallthrough;
    let taken = guard.when_true.value?;
    let otherwise = end.value?;
    if hit[1].parse::<usize>().ok()? != guard.line || taken == otherwise {
        return None;
    }
    let result = hit[2].parse::<bool>().ok()?;
    let excluded = hit[3].parse::<usize>().ok()?;
    let actual = if result == otherwise {
        end
    } else {
        &guard.when_true
    };
    if excluded != actual.line {
        return None;
    }
    Some(format!(
        "固定版本 {}:{} 的条件 {} 成立时第 {} 行返回 {}，否则第 {} 行返回 {}。从该判断返回 {result} 与排除第 {excluded} 行矛盾",
        source.path, guard.line, guard.condition, guard.when_true.line, taken, end.line, otherwise
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_local_return_edges_from_entry_reachability() {
        let code = "bool select(int a, int b) {\n if (!a) return true;\n if (b) {\n  return false;\n }\n return true;\n}";
        let span = Definition { start: 10, end: 16 };
        let source = Source {
            path: "src/lib.c".into(),
            symbol: "select".into(),
            start: 10,
            end: 11,
            definition: None,
        };
        let raw = format!("{}{code}", "\n".repeat(9));
        let evidence = exit_context(&raw, &source, &span).unwrap();
        assert_eq!(evidence["return_edges"]["guards"][0]["when_false_next"], 12);
        assert_eq!(
            evidence["return_edges"]["guards"][1]["when_true"]["line"],
            13
        );
        assert_eq!(evidence["return_edges"]["fallthrough"]["line"], 15);
        let conditional = code.replace("if (!a) return true;", "if (!a) return b != 0;");
        let table = extract(&conditional, &source, &span).unwrap();
        assert_eq!(
            table.guards[0].when_true.expression.as_deref(),
            Some("b != 0")
        );
        assert!(table.guards[0].when_true.value.is_none());
        assert_eq!(table.guards[0].when_false_next, 12);
        let bad = "输入非零，12 行的判断（若条件不成立则返回 true，观察不到 15 行的返回路径）";
        assert!(
            conflict(code, &source, &span, bad)
                .unwrap()
                .contains("第 13 行返回 false")
        );
        for ok in [
            bad.replace("15 行", "13 行"),
            bad.replace("12 行", "11 行"),
            bad.replace("true", "false"),
            bad.replace("则返回", "不会返回"),
            format!("{bad}？"),
        ] {
            assert!(conflict(code, &source, &span, &ok).is_none());
        }
        for other in [
            code.replace("return false;", "return true;"),
            code.replace("return false;", "return next();"),
            code.replace("if (b)", "while (b)"),
            code.replace("return true;\n}", "notify(); return true;\n}"),
        ] {
            assert!(conflict(&other, &source, &span, bad).is_none());
        }
    }
}
