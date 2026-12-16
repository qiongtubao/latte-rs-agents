//! Conservative facts for short C functions. An unsupported expression is
//! unknown, never evidence that a heading is wrong.
use super::*;
use std::sync::LazyLock;
use tree_sitter::Node;

#[derive(Serialize)]
pub(super) struct ReturnFact {
    line: usize,
    operation: &'static str,
    expression: String,
}

fn unparen(mut node: Node<'_>) -> Option<Node<'_>> {
    while node.kind() == "parenthesized_expression" {
        node = node.named_child(0)?;
    }
    Some(node)
}

pub(super) fn parse_c(raw: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_c::LANGUAGE.into()).ok()?;
    parser.parse(raw, None)
}

pub(super) fn definition<'a>(
    tree: &'a tree_sitter::Tree,
    raw: &str,
    symbol: &str,
) -> Option<Node<'a>> {
    let root = tree.root_node();
    if root.has_error() || root.named_child_count() != 1 {
        return None;
    }
    let function = root.named_child(0)?;
    let decl = function.child_by_field_name("declarator")?;
    let text = |node: Node<'_>| node.utf8_text(raw.as_bytes()).ok();
    if function.kind() != "function_definition"
        || text(decl.child_by_field_name("declarator")?)? != symbol
    {
        return None;
    }
    Some(function)
}

// Only accept a direct return on two parameters, optionally preceded by
// guards returning literal error codes. Skip macros, calls and mixed formulas.
pub(super) fn extract(source: &Source, lines: &[String]) -> Option<ReturnFact> {
    if graph_language(&source.path).ok()? != "c" || lines.len() > MAX_EXCERPT {
        return None;
    }
    if lines.iter().map(String::len).sum::<usize>() > MAX_REPAIR_SOURCE_BYTES {
        return None;
    }
    let raw = lines.join("\n");
    let tree = parse_c(&raw)?;
    let function = definition(&tree, &raw, &source.symbol)?;
    let decl = function.child_by_field_name("declarator")?;
    let text = |node: Node<'_>| node.utf8_text(raw.as_bytes()).ok();
    let params = decl.child_by_field_name("parameters")?;
    let body = function.child_by_field_name("body")?;
    let last = body.named_child_count().checked_sub(1)?;
    for i in 0..last {
        let guard = body.named_child(i as u32)?;
        let exit = guard.child_by_field_name("consequence")?;
        if guard.kind() != "if_statement"
            || guard.child_by_field_name("alternative").is_some()
            || exit.kind() != "return_statement"
            || exit.named_child(0)?.kind() != "number_literal"
        {
            return None;
        }
    }
    let ret = body.named_child(last as u32)?;
    let expr = unparen(ret.named_child(0)?)?;
    if ret.kind() != "return_statement" || expr.kind() != "binary_expression" {
        return None;
    }
    for field in ["left", "right"] {
        let operand = unparen(expr.child_by_field_name(field)?)?;
        let name = text(operand)?;
        if operand.kind() != "identifier"
            || !params
                .named_children(&mut params.walk())
                .any(|p| p.child_by_field_name("declarator").and_then(text) == Some(name))
        {
            return None;
        }
    }
    if expr.named_child_count() != 2 || text(expr)?.len() > 160 {
        return None;
    }
    let operation = match text(expr.child_by_field_name("operator")?)? {
        "+" => "加法",
        "-" => "减法",
        "*" => "乘法",
        "/" => "除法",
        _ => return None,
    };
    Some(ReturnFact {
        line: source.start + expr.start_position().row,
        operation,
        expression: text(expr)?.to_owned(),
    })
}

fn claimed(title: &str, symbol: &str) -> Option<&'static str> {
    // Match affirmative labels only, not a mention in a question,
    // comparison, negation, or a description of a different function.
    static LABEL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(加法|求和|减法|求差|乘法|求积|除法|求商)(?:[与和及的]?(?:运算|计算|返回值|结果|输出|实现|流程|步骤|逻辑|边界|检查|处理))*$").unwrap()
    });
    let label = title
        .strip_prefix(symbol)
        .unwrap_or(title)
        .trim_start_matches([' ', '：', ':', '的']);
    match LABEL.captures(label)?.get(1)?.as_str() {
        "加法" | "求和" => Some("加法"),
        "减法" | "求差" => Some("减法"),
        "乘法" | "求积" => Some("乘法"),
        "除法" | "求商" => Some("除法"),
        _ => None,
    }
}

pub(super) fn validate(cwd: &Path, revision: &str, outline: &Outline) -> Result<(), String> {
    let mut errors = Vec::new();
    for chapter in outline.parts.iter().flat_map(|p| &p.chapters) {
        for article in &chapter.articles {
            let source = &article.source;
            let titles = std::iter::once(("文章", &article.key, &article.title)).chain(
                (chapter.articles.len() == 1).then_some(("章", &chapter.key, &chapter.title)),
            );
            let claims: Vec<_> = titles
                .filter_map(|(level, key, title)| {
                    Some((level, key, title, claimed(title, &source.symbol)?))
                })
                .collect();
            if claims.is_empty() || graph_language(&source.path)? != "c" {
                continue;
            }
            let Some(actual) = extract(source, &excerpt(cwd, revision, source)?) else {
                continue;
            };
            for (level, key, title, expected) in claims {
                if actual.operation != expected {
                    errors.push(format!(
                        "{level} {key} 的 title《{title}》表示{expected}，但 {}:{} 的 {} 返回表达式 {} 是{}。请修正标题并同步核对各编章目标。",
                        source.path, actual.line, source.symbol, actual.expression, actual.operation
                    ));
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_return_contradicts_heading_even_when_checkout_agrees_with_it() {
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path();
        git(cwd, &["init", "-q"]).unwrap();
        let raw = "int main() { return 0; }\n\nint total(int count, int price) {\n    if (count < 0 || price < 0) return -1;\n    return count * price;\n}\n";
        std::fs::write(cwd.join("main.c"), raw).unwrap();
        git(cwd, &["add", "main.c"]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "fixture",
            ],
        )
        .unwrap();
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(cwd.join("main.c"), raw.replace('*', "+")).unwrap();
        let survey: Survey = serde_json::from_value(json!({
            "revision":revision.trim(),"format":"md","topic":"程序","files":{"main.c":{}}
        }))
        .unwrap();
        let mut outline: Outline = serde_json::from_value(json!({
            "title":"费用计算","promise":"追踪费用","parts":[{"title":"计算","goal":"验证返回值","chapters":[
                {"key":"entry","title":"入口","goal":"检查入口","articles":[
                    {"key":"main","title":"主函数","question":"程序从哪开始","source":{"path":"main.c","symbol":"main","start":1,"end":1}}]},
                {"key":"total-chapter","title":"求和与结果","goal":"核对结果","articles":[
                    {"key":"result","title":"total 的加法","question":"返回多少","source":{"path":"main.c","symbol":"total","start":3,"end":6}}]}
            ]}]
        })).unwrap();
        let check =
            |o: &mut Outline| validate_outline(cwd, &survey, o, &EvidenceInventory::default());
        let err = check(&mut outline).unwrap_err();
        for expected in [
            "章 total-chapter",
            "文章 result",
            "main.c:5",
            "count * price",
            "乘法",
        ] {
            assert!(err.contains(expected), "{err}");
        }
        let chapter = &mut outline.parts[0].chapters[1];
        chapter.title = "乘法与结果".into();
        chapter.articles[0].title = "为什么不是求和？".into();
        check(&mut outline).unwrap();
        let chapters = &mut outline.parts[0].chapters;
        let mut combined = chapters.remove(0);
        combined.title = "求和".into();
        combined.articles.append(&mut chapters[0].articles);
        *chapters = vec![combined];
        check(&mut outline).unwrap();
    }

    #[test]
    fn only_simple_parameter_arithmetic_has_a_known_return() {
        let source: Source =
            serde_json::from_value(json!({"path":"x.c","symbol":"f","start":1,"end":1})).unwrap();
        let fact = |body: &str| extract(&source, &[format!("int f(int x, int y) {{ {body} }}")]);
        for (op, expected) in [("+", "加法"), ("-", "减法"), ("*", "乘法"), ("/", "除法")] {
            assert_eq!(
                fact(&format!("return (x {op} y);")).unwrap().operation,
                expected
            );
        }
        for body in [
            "return x*y+1;",
            "return other(x,y);",
            "return x*z;",
            "return *x;",
            "if(x) return x+y; return x*y;",
            "return x + ;",
            "/* return x+y; */ return 0;",
        ] {
            assert!(fact(body).is_none(), "{body}");
        }
        for title in [
            "不是求和",
            "求和与乘法",
            "求和是否正确",
            "other 的求和",
            "如何避免求和",
        ] {
            assert!(claimed(title, "f").is_none(), "{title}");
        }
    }
}
