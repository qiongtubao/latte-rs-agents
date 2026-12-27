//! Conservative facts for short functions. An unsupported expression is
//! unknown, never evidence that a heading is wrong.
use super::*;
pub(super) mod branches;
pub(super) mod calls;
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
    if function.kind() != "function_definition" {
        return None;
    }
    let mut decl = function.child_by_field_name("declarator")?;
    while decl.kind() != "identifier" {
        decl = decl.child_by_field_name("declarator")?;
    }
    if decl.utf8_text(raw.as_bytes()).ok()? != symbol {
        return None;
    }
    Some(function)
}

// A decision table already covered by the primary citation needs no
// supplemental excerpt. Only the latter can authorize a new line range.
pub(super) enum ExitEvidence {
    Inline(Value),
    Supplement(Value),
}

impl ExitEvidence {
    pub(super) fn attach(
        self,
        entry: &mut serde_json::Map<String, Value>,
        budget: &mut usize,
    ) -> Option<Value> {
        match self {
            Self::Inline(edges) => {
                let cost = compact(&edges).ok()?.len() + r#","return_edges":"#.len();
                *budget = budget.checked_sub(cost)?;
                entry.insert("return_edges".into(), edges);
                None
            }
            Self::Supplement(value) => Some(value),
        }
    }
}

fn exit_context(raw: &str, source: &Source, span: &Definition) -> Option<Value> {
    if source.end >= span.end {
        return None;
    }
    match project(raw, source, span)? {
        ExitEvidence::Supplement(value) => Some(value),
        ExitEvidence::Inline(_) => None,
    }
}

pub(super) fn project(raw: &str, source: &Source, span: &Definition) -> Option<ExitEvidence> {
    let lang = graph_language(&source.path).ok()?;
    if span.start == 0
        || span.start > source.start
        || source.end > span.end
        || source.end < source.start
        || span.end - span.start >= MAX_REPAIR_FUNCTION_LINES
    {
        return None;
    }
    let body = raw
        .lines()
        .skip(span.start - 1)
        .take(span.end - span.start + 1)
        .collect::<Vec<_>>()
        .join("\n");
    if body.len() > MAX_REPAIR_SOURCE_BYTES {
        return None;
    }
    // Keep established cleanup and accounting evidence when both views fit.
    if lang == "c" && source.end < span.end {
        if let Some(value) = cleanup_context(raw, &body, source, span) {
            return Some(ExitEvidence::Supplement(value));
        }
    }
    branches::context(raw, &body, source, span)
}

fn cleanup_context(raw: &str, body: &str, source: &Source, span: &Definition) -> Option<Value> {
    let tree = parse_c(body)?;
    let function = definition(&tree, body, &source.symbol)?;
    let block = function.child_by_field_name("body")?;
    let mut cursor = block.walk();
    let nodes: Vec<_> = block
        .named_children(&mut cursor)
        .filter(|n| n.kind() != "comment")
        .collect();
    let (last, prior) = nodes.split_last()?;
    if last.kind() != "return_statement" {
        return None;
    }
    let end = span.start + last.end_position().row;
    let mut start = span.start + last.start_position().row;
    let mut steps = Vec::new();
    for node in prior.iter().rev() {
        let line = span.start + node.start_position().row;
        if line <= source.end || end - line >= MAX_EXCERPT {
            break;
        }
        let text = |n: Node<'_>| n.utf8_text(body.as_bytes()).ok();
        let step = match node.kind() {
            "if_statement" if node.child_by_field_name("alternative").is_none() => {
                let condition = text(node.child_by_field_name("condition")?)?;
                json!({"line":line,"if":condition,"through":span.start+node.end_position().row})
            }
            "expression_statement" => {
                let expr = node.named_child(0)?;
                if expr.kind() != "call_expression" {
                    break;
                }
                let name = expr.child_by_field_name("function")?;
                if name.kind() != "identifier" {
                    break;
                }
                json!({"line":line,"call":text(name)?})
            }
            _ => break,
        };
        start = line;
        steps.push(step);
    }
    if !steps.iter().any(|s| s.get("if").is_some())
        || !steps.iter().any(|s| s.get("call").is_some())
    {
        return None;
    }
    steps.reverse();
    let tail = Source {
        start,
        end,
        definition: Some(span.clone()),
        ..source.clone()
    };
    let code = excerpt_from_text(raw, &tail).ok()?;
    let value = json!({"source":tail,"code":code,"kind":"body_range","before_final_return":steps});
    (compact(&value).ok()?.len() <= MAX_REVIEW_TAIL_BYTES).then_some(value)
}

// A short summary need not list every operation. Only check numbered
// walkthroughs that explicitly follow multiple statements to a return.
fn missing_exit_steps(text: &str, exit: &Value) -> Vec<String> {
    static NUMBER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[0-9]+").unwrap());
    if !text.contains("返回") && !crate::learn_cite::contains_word(text, "return") {
        return Vec::new();
    }
    let Some(steps) = exit["before_final_return"].as_array() else {
        return Vec::new();
    };
    let mut numbers = BTreeSet::new();
    let mut explicit = false;
    let mut prior = BTreeSet::new();
    let span = &exit["source"]["definition"];
    for hit in NUMBER.find_iter(text) {
        let before = text[..hit.start()].trim_end();
        let after = text[hit.end()..].trim_start();
        let marked = before.ends_with(['第', 'L'])
            || after.starts_with('行')
            || after
                .strip_prefix(['-', '–'])
                .is_some_and(|s| s.trim_start().starts_with(|ch: char| ch.is_ascii_digit()));
        if !marked
            && (hit.as_str().len() < 3
                || text[..hit.start()].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                || ["字节", "个", "次", "毫秒", "秒"]
                    .iter()
                    .any(|x| after.starts_with(*x)))
        {
            continue;
        }
        let Ok(line) = hit.as_str().parse::<u64>() else {
            continue;
        };
        if !steps.iter().any(|s| s["line"] == line) {
            if span["start"].as_u64().is_some_and(|start| start <= line)
                && exit["source"]["start"]
                    .as_u64()
                    .is_some_and(|end| line < end)
            {
                prior.insert(line);
            }
            continue;
        }
        numbers.insert(line);
        explicit |= marked
            || (after.contains("返回") || after.contains("return"))
                && (prior.len() >= 3
                    || steps
                        .iter()
                        .filter_map(|s| s["call"].as_str())
                        .any(|name| crate::learn_cite::contains_word(text, name)));
    }
    if !explicit {
        return Vec::new();
    }
    let cited = |step: &Value| step["line"].as_u64().is_some_and(|n| numbers.contains(&n));
    if steps.iter().filter(|s| cited(s)).count() < 2 {
        return Vec::new();
    }
    let mut missing = Vec::new();
    for step in steps.iter().filter(|s| cited(s)) {
        if let Some(name) = step["if"]
            .as_str()
            .and_then(|s| s.strip_prefix('(')?.strip_suffix(')'))
            .map(str::trim)
        {
            if identifier(name) && !crate::learn_cite::contains_word(text, name) {
                missing.push(format!(
                    "第 {}–{} 行的分支由 {name} 控制",
                    step["line"], step["through"]
                ));
            }
        }
    }
    if let Some(last) = steps.last() {
        if let Some(call) = last["call"].as_str() {
            if !cited(last) && !crate::learn_cite::contains_word(text, call) {
                missing.push(format!("末尾 return 前的第 {} 行调用 {call}", last["line"]));
            }
        }
    }
    missing
}

// Add only facts recovered from the pinned function, before validation
// and re-review. A note cannot turn an unchanged field into a repair.
fn annotate(text: &mut String, facts: &Value) {
    let missing = missing_exit_steps(text, facts);
    if !missing.is_empty() {
        let _ = write!(text, "（源码补注：{}。）", missing.join("，"));
    }
}

pub(super) fn annotate_exit(
    cwd: &Path,
    survey: &Survey,
    article: &mut Article,
    previous: &Coverage,
) {
    let Some(c) = article.coverage.as_mut() else {
        return;
    };
    if c.case_id.is_some()
        || c.contrast
            .as_ref()
            .is_some_and(|other| other.case_id.is_some())
    {
        return;
    }
    let Some(span) = indexed_definition(survey, &article.source) else {
        return;
    };
    let Some(facts) = source_text(cwd, &survey.revision, &article.source.path)
        .ok()
        .and_then(|raw| exit_context(&raw, &article.source, &span))
    else {
        return;
    };
    if c.observe != previous.observe {
        annotate(&mut c.observe, &facts);
    }
    if let Some(other) = &mut c.contrast {
        if previous
            .contrast
            .as_ref()
            .is_none_or(|old| old.observe != other.observe)
        {
            annotate(&mut other.observe, &facts);
        }
    }
}

pub(super) fn retain_exits(
    draft: &str,
    evidence: &mut BTreeMap<String, Value>,
    exits: Vec<(String, Value)>,
) -> Result<(), String> {
    if exits.is_empty() {
        return Ok(());
    }
    let mut extra = evidence
        .remove("$supplemental")
        .unwrap_or_else(|| json!({}));
    let original = compact(&extra)?.len();
    let limit = MAX_REVIEW_SOURCE_BYTES.min(original + MAX_REVIEW_TAIL_BYTES);
    for (key, snippet) in exits {
        let source: Source =
            serde_json::from_value(snippet["source"].clone()).map_err(|e| e.to_string())?;
        let mut candidate = extra.clone();
        let items = candidate
            .as_object_mut()
            .ok_or("补证检查点格式不正确")?
            .entry(key)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or("补证列表格式不正确")?;
        if items.iter().any(|v| {
            let s = &v["source"];
            s["path"] == source.path
                && s["symbol"] == source.symbol
                && s["start"]
                    .as_u64()
                    .is_some_and(|n| n <= source.start as u64)
                && s["end"].as_u64().is_some_and(|n| n >= source.end as u64)
        }) {
            continue;
        }
        items.push(snippet);
        if compact(&candidate)?.len() <= limit {
            extra = candidate;
        }
    }
    let added = compact(&extra)?.len().saturating_sub(original);
    if added > 0 {
        evidence.insert("$tail_bytes".into(), json!(added));
        evidence.insert("$supplement_version".into(), json!(outline_version(draft)));
    }
    if extra.as_object().is_some_and(|m| !m.is_empty()) {
        evidence.insert("$supplemental".into(), extra);
    }
    Ok(())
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
    fn guarded_exit_uses_absolute_lines_and_a_complete_pinned_tail() {
        let raw = "// fixture\nstatic void *\nget(int enabled) {\n  if (!ready()) return NULL;\n  if (enabled) {\n    count++;\n  }\n  /* ignored(); */\n  tick();\n  return result;\n}";
        let span = Definition { start: 2, end: 11 };
        let source = Source {
            path: "alloc.c".into(),
            symbol: "get".into(),
            start: 4,
            end: 4,
            definition: Some(span.clone()),
        };
        let value = exit_context(raw, &source, &span).unwrap();
        assert_eq!(value["source"]["start"], 5);
        assert_eq!(value["source"]["end"], 10);
        assert_eq!(
            value["before_final_return"],
            json!([
            {"line":5,"if":"(enabled)","through":7},{"line":9,"call":"tick"}])
        );
        assert_eq!(value["code"][5], "  return result;");
        assert!(exit_context(&raw.replace("get(", "other("), &source, &span).is_none());
        assert!(exit_context(&raw.replace("tick();", "broken(;"), &source, &span).is_none());
        assert!(exit_context(&raw.replace("tick();", ""), &source, &span).is_none());
        assert!(exit_context(raw, &Source { end: 6, ..source }, &span).is_none());

        assert_eq!(
            missing_exit_steps("第 5 行更新计数，9 行调用 tick 并返回", &value).len(),
            1
        );
        assert!(
            missing_exit_steps("第 5 行 enabled 成立才更新，9 行 tick 后返回", &value).is_empty()
        );
        assert!(missing_exit_steps("第 5 行更新计数", &value).is_empty());
        let path = json!({"before_final_return":[{"line":40,"if":"(stats)","through":43},{"line":44,"call":"unlock"},{"line":47,"call":"decay"}]});
        assert_eq!(
            missing_exit_steps("40-43 更新计数，第 44 行放锁后返回", &path).len(),
            2
        );
        assert!(
            missing_exit_steps(
                "40-43 在 stats 开启时更新，第 44 行放锁，decay 后返回",
                &path
            )
            .is_empty()
        );
        let mut observation = "第 40 行更新计数，第 44 行放锁后返回".to_owned();
        annotate(&mut observation, &path);
        let once = observation.clone();
        assert!(once.contains("stats") && once.contains("decay"));
        annotate(&mut observation, &path);
        assert_eq!(observation, once);
        assert!(missing_exit_steps("输入 40 个值，返回 44 字节", &path).is_empty());
        let numbered = json!({"source":{"start":120,"definition":{"start":100,"end":130}},
            "before_final_return":[{"line":120,"if":"(stats)","through":123},{"line":124,"call":"unlock"},{"line":128,"call":"tick"}]});
        assert_eq!(
            missing_exit_steps("跳过 101、102、103，在 120 统计并 124 放锁返回", &numbered).len(),
            2
        );
        assert!(missing_exit_steps("输入 120 个元素，返回 124 字节", &numbered).is_empty());
        assert!(
            missing_exit_steps(
                "1024 个样本，2048 次，4096 字节，120 到 124 返回",
                &numbered
            )
            .is_empty()
        );
        let mut evidence = BTreeMap::new();
        let exits = vec![("lesson".into(), value)];
        retain_exits("draft", &mut evidence, exits.clone()).unwrap();
        assert!(evidence["$tail_bytes"].as_u64().unwrap() > 0);
        let once = evidence.clone();
        retain_exits("draft", &mut evidence, exits.clone()).unwrap();
        assert_eq!(evidence, once);
        let mut full = BTreeMap::from([(
            "$supplemental".into(),
            json!({"prior":[{"code":"x".repeat(MAX_REVIEW_SOURCE_BYTES-50)}]}),
        )]);
        let before = full.clone();
        retain_exits("draft", &mut full, exits).unwrap();
        assert_eq!(full, before);
    }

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
