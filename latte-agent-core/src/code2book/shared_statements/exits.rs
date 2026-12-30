//! C exit paths inside a pinned lesson. The experiment may start at a
//! guard; no assertion here proves that a public API reaches that guard.
use super::*;
use argument_paths::children;
pub(in crate::code2book) mod matrix;
mod trace;

fn line(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

fn name<'a>(call: Node<'_>, raw: &'a str) -> Option<&'a str> {
    let id = call.child_by_field_name("function")?;
    (call.kind() == "call_expression" && id.kind() == "identifier").then(|| &raw[id.byte_range()])
}

fn condition(test: Node<'_>, raw: &str) -> Option<String> {
    if test.kind() != "if_statement" || test.child_by_field_name("alternative").is_some() {
        return None;
    }
    let expr = test.child_by_field_name("condition")?;
    let text = &raw[expr.byte_range()];
    (text.len() <= 180 && !text.contains(['\n', '#'])).then(|| text.to_owned())
}

fn only_statement(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() != "compound_statement" {
        return Some(node);
    }
    let statements = children(node)?;
    let [one] = statements.as_slice() else {
        return None;
    };
    Some(*one)
}

// Two direct exits followed by a distinct final return. Require all three
// to be within the primary excerpt and keep the original evaluation order.
fn third_path(body: Node<'_>, raw: &str, source: &Source) -> Option<String> {
    let stmts = children(body)?;
    let [.., first, second, last] = stmts.as_slice() else {
        return None;
    };
    if line(*first) < source.start
        || last.end_position().row >= source.end
        || last.kind() != "return_statement"
    {
        return None;
    }
    let target = name(last.named_child(0)?, raw)?;
    let mut guards = Vec::new();
    let mut arms = Vec::new();
    for test in [*first, *second] {
        let expr = condition(test, raw)?;
        let exit = only_statement(test.child_by_field_name("consequence")?)?;
        if exit.kind() != "return_statement" || name(exit.named_child(0)?, raw) == Some(target) {
            return None;
        }
        let prefix = if guards.is_empty() {
            String::new()
        } else {
            format!("{}，再让", guards.join("，"))
        };
        let result = name(exit.named_child(0)?, raw)
            .map(|id| format!("调用 {id} 并"))
            .unwrap_or_default();
        arms.push(format!(
            "{prefix}第 {} 行 {expr} 为真时，核对第 {} 行是否{result}返回",
            line(test),
            line(exit)
        ));
        guards.push(format!("第 {} 行 {} 为假", line(test), expr));
    }
    Some(format!(
        "补充实验：从第 {} 行分别核对三条路径。{}。{}，核对第 {} 行是否调用 {} 并返回其结果。",
        line(*first),
        arms.join("。"),
        guards.join("，再让"),
        line(*last),
        target
    ))
}

struct Guard<'a> {
    label: &'a str,
    test: String,
    line: usize,
}

fn abort_guard<'a>(stmt: Node<'_>, raw: &'a str, article: &Article) -> Option<Guard<'a>> {
    if stmt.kind() != "labeled_statement" || stmt.has_error() {
        return None;
    }
    let parts = children(stmt)?;
    let [label, test] = parts.as_slice() else {
        return None;
    };
    let test_text = condition(*test, raw)?;
    let branch = test.child_by_field_name("consequence")?;
    let stop = if branch.kind() == "compound_statement" {
        let steps = children(branch)?;
        let (stop, prefix) = steps.split_last()?;
        // Never skip an earlier return, nested branch or jump in this arm.
        for step in prefix {
            if step.kind() != "expression_statement" {
                return None;
            }
            name(step.named_child(0)?, raw)?;
        }
        *stop
    } else {
        branch
    };
    if stop.kind() != "expression_statement" || name(stop.named_child(0)?, raw) != Some("abort") {
        return None;
    }
    let covered = std::iter::once(&article.source)
        .chain(&article.supporting_sources)
        .any(|s| {
            s.path == article.source.path
                && s.symbol == article.source.symbol
                && s.start <= line(stmt)
                && stop.end_position().row < s.end
        });
    covered.then(|| Guard {
        label: &raw[label.byte_range()],
        test: test_text,
        line: line(*test),
    })
}

pub(in crate::code2book) fn notes(article: &Article, function: Node<'_>, raw: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(body) = function.child_by_field_name("body") else {
        return notes;
    };
    let Some(stmts) = children(body) else {
        return notes;
    };
    if let Some(note) = third_path(body, raw, &article.source) {
        notes.push(note);
    }
    for g in stmts
        .into_iter()
        .filter_map(|s| abort_guard(s, raw, article))
        .take(4)
    {
        notes.push(format!("进入 {} 后，第 {} 行 {} 为真时执行 abort()。验证后续错误码或输出参数时须使该条件为假。",g.label,g.line,g.test));
    }
    notes
}

pub(in crate::code2book) fn pinned(article: &Article, raw: &str) -> Option<Vec<String>> {
    let path = &article.source.path;
    if graph_language(path).ok()? != "c" {
        return None;
    }
    let (sites, tree) = parse(path, raw)?;
    let function = defining_site(&sites, &article.source)?.syntax_node(&tree)?;
    let rows = notes(article, function, raw);
    (!rows.is_empty()).then_some(rows)
}

// Ask for the missing precondition only when the experiment explicitly
// pairs a local label with a positive claim to return its errno constant.
// A mention of the guard is left to review; it is not proof of its value.
pub(in crate::code2book) fn missing_guard(
    article: &Article,
    raw: &str,
    condition: &str,
    observe: &str,
) -> Option<String> {
    static RETURN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?:^|[，,。：:；;、]\s*|函数|(?:跳(?:转)?[到至]?|进入|goto)\s*([a-zA-Z_][a-zA-Z0-9_]*)\s+)返回(?:值为|码为)?\s*(E[A-Z0-9_]+)(?:$|[^A-Za-z0-9_])",
        )
        .unwrap()
    });
    let text = format!("{condition} {observe}");
    if !raw.contains("abort")
        || [
            "abort", "终止", "中止", "是否", "可能", "假设", "否则", "除非", "?", "？",
        ]
        .iter()
        .any(|w| text.contains(w))
    {
        return None;
    }
    let code = RETURN.captures(observe)?;
    let errno = code.get(2)?.as_str();
    let (sites, tree) = parse(&article.source.path, raw)?;
    let function = defining_site(&sites, &article.source)?.syntax_node(&tree)?;
    let stmts = children(function.child_by_field_name("body")?)?;
    for (i, stmt) in stmts.iter().enumerate() {
        let Some(g) = abort_guard(*stmt, raw, article) else {
            continue;
        };
        // For “跳 label_oom 返回 ENOMEM” the adjacent label must match,
        // even if the experiment also mentions another guard elsewhere.
        if code.get(1).is_some_and(|label| label.as_str() != g.label) {
            continue;
        }
        if !text
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| word == g.label)
        {
            continue;
        }
        let Some(exit) = stmts[i + 1..].iter().find(|s| {
            matches!(
                s.kind(),
                "labeled_statement" | "return_statement" | "goto_statement"
            )
        }) else {
            continue;
        };
        if exit.kind() != "return_statement" || &raw[exit.named_child(0)?.byte_range()] != errno
        {
            continue;
        }
        // A disabled guard operand is already a stated precondition.
        // Ignore negations on unrelated inputs (e.g. alignment = 0).
        static OFF: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?:关闭|禁用|未开启|不启用|!)\s*([A-Za-z_][A-Za-z_0-9]*)",
                r"|([A-Za-z_][A-Za-z_0-9]*)\s*(?:为假|关闭|禁用|未开启|(?:为|==|=)\s*(?:false|0)(?-u:\b))"
            )).unwrap()
        });
        let flags: BTreeSet<_> = g
            .test
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|s| !s.is_empty())
            .collect();
        if OFF.captures_iter(&text).any(|hit| {
            hit.get(1)
                .or_else(|| hit.get(2))
                .is_some_and(|id| flags.contains(id.as_str()))
        }) {
            continue;
        }
        return Some(format!(
            "实验声明进入 {} 并返回 {}，但缺少排除第 {} 行 {} 触发 abort() 的前提。请明确用内部测试桩直接调用 {}，写出具体输入及使终止条件为假的开关取值。只写条件，不重复结果。勿将内部字段当作公开接口的入参。位运算允许零值不等于零是 2 的幂。",
            g.label, errno, g.line, g.test, article.source.symbol
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn article(end: usize) -> Article {
        let a: Article = decode(
            &json!({"key":"a","title":"分配","question":"何时返回",
            "source":{"path":"alloc.c","symbol":"allocate","start":1,"end":end}})
            .to_string(),
        )
        .unwrap();
        a
    }

    fn check(raw: &str, end: usize) -> Vec<String> {
        pinned(&article(end), raw).unwrap_or_default()
    }

    #[test]
    fn checks_only_a_positive_return_for_the_matching_label() {
        let raw = "int allocate(void) {\nfail:\n if (opt_die) abort();\n return ENOMEM;\n}";
        let check = |c: &str, o: &str| missing_guard(&article(5), raw, c, o);
        let claim = "跳转到 fail，返回 ENOMEM";
        assert!(check("触发错误", "回滚后跳 fail 返回 ENOMEM").is_some());
        assert!(check("触发错误", "跳转到 fail 返回 ENOMEM").is_some());
        assert!(check("提及 fail", "跳 other 返回 ENOMEM").is_none());
        assert!(check("触发错误", "跳 fail 不返回 ENOMEM").is_none());
        assert!(check("opt_die=false", "跳 fail 返回 ENOMEM").is_none());
        let error = check("触发错误", claim).unwrap();
        assert!(error.contains("opt_die"));
        assert!(error.contains("内部测试桩直接调用 allocate"));
        assert!(check("opt_die 为假", claim).is_none());
        assert!(check("关闭 opt_die", claim).is_none());
        assert!(check("opt_die=false", claim).is_none());
        assert!(check("size=0", claim).is_some());
        assert!(check("触发错误", "跳转到 fail，不返回 ENOMEM").is_none());
        assert!(check("触发错误", "跳转到 other，返回 ENOMEM").is_none());
        assert!(check("触发错误", "跳转到 fail，返回 EINVAL").is_none());
        assert!(check("触发错误", "跳转到 fail，返回 ENOMEM 或 abort").is_none());
    }

    #[test]
    fn distinguishes_default_call_from_two_early_returns() {
        let code = "void *allocate(int a) {\n if (bad(a)) return NULL;\n if (a != 0) {return aligned(a);}\n return plain(a);\n}";
        let notes = check(code, 5);
        assert_eq!(notes.len(), 1);
        for term in ["bad(a)", "a != 0", "调用 aligned", "plain", "第 4 行", "第 2 行是否返回"] {
            assert!(notes[0].contains(term));
        }
        assert!(check(code, 3).is_empty());
        assert!(check(&code.replace("return NULL;", "log(a);"), 5).is_empty());
    }

    #[test]
    fn label_guard_requires_a_real_abort_call_inside_the_excerpt() {
        let code = "int allocate(int fast) {\nfail:\n if (!fast && die) {log_error(); abort();}\n return 1;\n}";
        let notes = check(code, 5);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("fail") && notes[0].contains("!fast && die"));
        assert!(check(code, 2).is_empty());
        assert!(check(&code.replace("abort();", "/* abort(); */"), 5).is_empty());
        assert!(check(&code.replace("abort();", "if (x) abort();"), 5).is_empty());
        assert!(check(&code.replace("log_error();", "if (x) return 2;"), 5).is_empty());
    }
}
