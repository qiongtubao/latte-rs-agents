//! Bind explicit quotations to a unique statement in a pinned definition.
//! Locations do not establish reachability or the runtime value of an expression.
use super::*;
use std::sync::LazyLock;
use tree_sitter::Node;

#[derive(Default)]
struct Index {
    rows: BTreeMap<String, BTreeSet<usize>>,
    return_ends: BTreeSet<usize>,
}

// Inspect the last direct statement of each block, never a return in a
// nested condition. Go wraps a statement list and Rust can wrap a return.
fn closes_return(block: Node<'_>, lang: &str) -> bool {
    fn last(node: Node<'_>) -> Option<Node<'_>> {
        node.named_child(node.named_child_count().checked_sub(1)? as _)
    }
    let Some(mut tail) = last(block) else {
        return false;
    };
    if tail.kind() == "statement_list" {
        let Some(stmt) = last(tail) else { return false };
        tail = stmt;
    }
    if tail.kind() == "expression_statement" && lang == "rust" {
        let Some(expr) = tail.named_child(0) else {
            return false;
        };
        tail = expr;
    }
    matches!(tail.kind(), "return_statement" | "return_expression")
        && tail.start_position().row == tail.end_position().row
        && tail.end_position().row + 1 == block.end_position().row
}

impl Index {
    fn build(path: &str, name: &str, code: &[String]) -> Option<Self> {
        let raw = code.join("\n");
        let lang = graph_language(path).ok()?;
        let sites = symbols::index(lang, &raw).ok()?;
        let mut defs = sites.iter().filter(|s| {
            s.kind == Kind::Definition && s.name == name && s.start == 1 && s.end == code.len()
        });
        let site = defs.next()?;
        if defs.next().is_some() {
            return None;
        }
        let tree = symbols::parser_for(lang).ok()?.parse(&raw, None)?;
        if tree.root_node().has_error() {
            return None;
        }
        let body = site.syntax_node(&tree)?.child_by_field_name("body")?;

        let mut index = Self::default();
        let mut stack = vec![body];
        while let Some(node) = stack.pop() {
            match node.kind() {
                "block" | "compound_statement" | "statement_block" => {
                    if closes_return(node, lang) {
                        index.return_ends.insert(node.end_position().row);
                    }
                }
                "statement_list" | "expression_statement" | "else_clause" => {}
                "if_statement" | "if_expression" => {
                    if let Some(condition) = node.child_by_field_name("condition") {
                        index.record(condition, &raw);
                        if condition.kind() == "parenthesized_expression"
                            && condition.named_child_count() == 1
                        {
                            index.record(condition.named_child(0)?, &raw);
                        }
                    }
                }
                "assignment_expression"
                | "assignment_statement"
                | "assignment"
                | "short_var_declaration"
                | "let_declaration"
                | "declaration"
                | "lexical_declaration"
                | "variable_declaration"
                | "call_expression"
                | "call"
                | "return_statement"
                | "return_expression" => {
                    index.record(node, &raw);
                    continue;
                }
                // Do not descend into callbacks, macros or nested definitions.
                _ => continue,
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        Some(index)
    }

    fn record(&mut self, node: Node<'_>, raw: &str) {
        let row = node.start_position().row;
        if row == node.end_position().row && node.byte_range().len() <= 256 {
            let quote = raw[node.byte_range()].trim_end_matches(';').trim();
            self.rows.entry(quote.into()).or_default().insert(row);
        }
    }
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"第[ \t]*([1-9][0-9]{0,8})[ \t]*行[ \t]*(?:直接)?(执行|调用|判断|判|声明|赋值)?[ \t]*",
        )
        .unwrap()
    });
    // Compare tokens only for a complete identifier / integer comparison.
    // Expressions with strings or compound operators require exact spelling.
    static TEST: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^([a-zA-Z_][a-zA-Z_0-9]*)\s*(==|!=|<=|>=|<|>)\s*(-?[0-9]+)(?:\s*为[真假](?:后.*)?)?$",
        )
        .unwrap()
    });
    static RETURN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^`?(?:return\b|(?:就|立即)?提前返回(?:[，。\s]|$)|返回(?:退出码)?[ \t]*`?(?:[-+]?\d|true\b|false\b))").unwrap()
    });
    // A block or a definition can end on a brace. Only an explicit claim
    // about the function exiting describes execution of the return.
    static EXIT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(?:就|立即|直接|提前)?(?:结束|退出)(?:了|执行)?$").unwrap()
    });
    // Parse a window at most once per field. Do not retain trees across revisions.
    let mut indexes = BTreeMap::new();
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」'])
            || planning::EXPERIMENT_FILE.is_match(sentence)
        {
            continue;
        }
        for hit in CLAIM.captures_iter(sentence) {
            let prefix = sentence[..hit.get(0)?.start()].trim_end();
            if ["不是", "并非", "不能", "不在", "不会", "误写为"]
                .iter()
                .any(|s| prefix.ends_with(s))
            {
                continue;
            }
            let line = hit[1].parse::<usize>().ok()?;
            let quote = sentence[hit.get(0)?.end()..].split('，').next()?.trim();
            let test = hit
                .get(2)
                .filter(|v| matches!(v.as_str(), "判" | "判断"))
                .and_then(|_| TEST.captures(quote));
            let returning =
                RETURN.is_match(quote) || (prefix.ends_with("函数在") && EXIT.is_match(quote));
            // Bare equations may describe a runtime state, not an assignment.
            if !returning && (hit.get(2).is_none() || quote.is_empty() || quote.len() > 256) {
                continue;
            }
            let mut windows = std::iter::once((&m.source_path, &m.symbol, m.start_line, &m.code))
                .chain(
                    m.supporting_evidence
                        .iter()
                        .chain(&m.upstream_sources)
                        .map(|e| (&e.source.path, &e.source.symbol, e.source.start, &e.code)),
                )
                .enumerate()
                .filter(|(_, (_, _, start, code))| line >= *start && line - *start < code.len());
            let Some((id, (path, name, start, code))) = windows.next() else {
                continue;
            };
            let row = line - start;
            let terminal = returning && row > 0 && code[row].trim() == "}";
            if windows.next().is_some()
                || (!terminal
                    && test.is_none()
                    && (code[row].contains(quote) || !code.iter().any(|r| r.contains(quote))))
            {
                continue;
            }
            let Some(index) = indexes
                .entry(id)
                .or_insert_with(|| Index::build(path, name, code))
            else {
                continue;
            };
            let (target, detail) = if terminal && index.return_ends.contains(&row) {
                (line - 1, "只有右花括号，前一条返回语句")
            } else {
                let quote = if let Some(expected) = test {
                    let mut matches = index.rows.keys().filter(|key| {
                        TEST.captures(key)
                            .is_some_and(|actual| (1..=3).all(|i| actual[i] == expected[i]))
                    });
                    let Some(key) = matches.next() else { continue };
                    if matches.next().is_some() || code[row].contains(key) {
                        continue;
                    }
                    key.as_str()
                } else {
                    quote
                };
                let Some(rows) = index.rows.get(quote) else {
                    continue;
                };
                // A second spelling with different spacing is ambiguous too.
                // Compact text only to veto a match, never to establish one.
                let compact = |s: &str| s.split_whitespace().collect::<String>();
                let key = compact(quote);
                if rows.len() != 1 || code.iter().filter(|r| compact(r).contains(&key)).count() != 1
                {
                    continue;
                }
                (start + rows.first()?, "没有该表达式，原文")
            };
            if m.callee_locals.iter().any(|s| {
                s.path != *path && [line, target].iter().any(|n| (s.start..=s.end).contains(n))
            }) || (path != &m.source_path
                && target >= m.start_line
                && target - m.start_line < m.code.len())
                || m.supporting_evidence
                    .iter()
                    .chain(&m.upstream_sources)
                    .any(|e| {
                        e.source.path != *path && (e.source.start..=e.source.end).contains(&target)
                    })
            {
                continue;
            }
            return Some(format!(
                "{path} 的 {name} 第 {line} 行{detail}在第 {target} 行（{}）。请核对引用位置。",
                code[target - start].trim()
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn return_position_in_supporting_or_primary_definition() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 30;
        m.supporting_evidence = vec![serde_json::from_value(json!({
            "source":{"path":"lib.c","symbol":"diff","start":10,"end":15},
            "code":["int diff(int a,int b) {"," if(a<b) {","  return -1;"," }"," return a-b;","}"]
        })).unwrap()];
        for bad in [
            "而是第 15 行返回 12-4=8。",
            "diff 于是在第 15 行返回 12-4=8。",
            "第15行 return a-b;",
        ] {
            assert!(
                super::super::conflict(&m, bad)
                    .unwrap()
                    .contains("第 14 行")
            );
        }
        for wrong in [
            "第 13 行返回 -1",
            "成立时在第 13 行就提前返回，不执行第 14 行。",
            "条件成立时函数在第 13 行就结束了，第 14 行没有执行。",
            "函数在第13行退出。",
        ] {
            assert!(conflict(&m, wrong).unwrap().contains("第 12 行"));
        }
        for ok in [
            "第 13 行不会提前返回",
            "分支在第 13 行就结束了。",
            "函数在第 13 行结束定义。",
            "函数在第 12 行就结束了。",
            "第 14 行返回 12-4=8。",
            "第15行返回调用者。",
            "第15行返回 8？",
            "并非第15行返回 8",
            "第 12 行返回 -1",
            "第14-15行返回 8",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
        let e = &m.supporting_evidence[0];
        m.source_path = "other.c".into();
        m.symbol = e.source.symbol.clone();
        m.code = e.code.clone();
        m.start_line = 10;
        assert!(conflict(&m, "第15行返回 8").is_none());
        m.supporting_evidence.clear();
        assert!(conflict(&m, "第15行返回 8").is_some());
        m.code[1] = " if ( {".into();
        assert!(conflict(&m, "第15行返回 8").is_none());
    }

    #[test]
    fn terminal_returns_follow_each_grammar() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 50;
        m.symbol = "delta".into();
        m.supporting_evidence.clear();
        for (path, header, statement) in [
            ("lib.cpp", "int delta(int x) {", "return x - 1;"),
            ("lib.js", "function delta(x) {", "return x - 1;"),
            ("lib.ts", "function delta(x: number) {", "return x - 1;"),
            ("lib.go", "func delta(x int) int {", "return x - 1"),
            ("lib.rs", "fn delta(x: i32) -> i32 {", "return x - 1;"),
        ] {
            m.source_path = path.into();
            m.code = vec![header.into(), statement.into(), "}".into()];
            assert!(conflict(&m, "第52行返回 7").is_some(), "{path}");
            assert!(conflict(&m, "第51行返回 7").is_none(), "{path}");
        }
        m.code[1] = "x - 1".into();
        assert!(conflict(&m, "第52行返回 7").is_none());
    }
    #[test]
    fn exact_statements_need_one_visible_location() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 40;
        m.source_path = "lib.c".into();
        m.symbol = "run".into();
        m.supporting_evidence.clear();
        m.code = [
            "int run(int x) {",
            " int n = 0;",
            " if (x > 0) {",
            "  n = x + 1;",
            "  emit(n);",
            " }",
            " return n;",
            "}",
        ]
        .map(String::from)
        .to_vec();
        for (claim, actual) in [
            ("第42行声明 int n = 0。", 41),
            ("第44行判断 x > 0。", 42),
            ("第44行判 x>0 为真后继续。", 42),
            ("第41行执行 n = x + 1。", 43),
            ("第46行调用 emit(n)。", 44),
            ("第44行 return n。", 46),
        ] {
            let error = conflict(&m, claim).unwrap_or_else(|| panic!("{claim}"));
            assert!(error.contains(&format!("第 {actual} 行")), "{error}");
            assert!(
                conflict(
                    &m,
                    &format!("第{actual}行{}", claim.split_once('行').unwrap().1)
                )
                .is_none()
            );
        }
        for ok in [
            "第42行判 x>0 为真后继续。",
            "第41行执行 n = x。",
            "第44行 n = x + 1。",
            "第43行判断 x > 0？",
            "第42行调用 emit(x)。",
            "第42行判断 x > 0，随后第44行调用 emit(n)。",
            "第40行执行 n = x + 1 + 2。",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
        m.code[1] = " emit(n);".into();
        assert!(conflict(&m, "第42行调用 emit(n)。").is_none());
        m.code[1] = " // n=x+1".into();
        assert!(conflict(&m, "第42行执行 n = x + 1。").is_none());
        m.supporting_evidence.push(serde_json::from_value(json!({"source":{"path":"other.c","symbol":"run","start":42,"end":42},"code":["int run(void);"]})).unwrap());
        assert!(conflict(&m, "第44行判断 x > 0。").is_none());
    }

    #[test]
    fn supported_windows_resolve_statements_in_their_own_language() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 1;
        m.code = vec!["unrelated".into()];
        for (path, header, statement) in [
            ("lib.cpp", "int run(int x) {", "x = x + 1;"),
            ("lib.js", "function run(x) {", "x = x + 1;"),
            ("lib.ts", "function run(x: number) {", "x = x + 1;"),
            ("lib.rs", "fn run(mut x: i32) -> i32 {", "x = x + 1;"),
            ("lib.go", "func run(x int) int {", "x = x + 1"),
            ("lib.py", "def run(x):", "x = x + 1"),
        ] {
            let mut rows = vec![
                header.to_owned(),
                format!("    {statement}"),
                "    return x;".into(),
            ];
            if path != "lib.py" {
                rows.push("}".into())
            }
            m.supporting_evidence = vec![
                serde_json::from_value(json!({
                    "source":{"path":path,"symbol":"run","start":100,"end":99+rows.len()},
                    "code":rows
                }))
                .unwrap(),
            ];
            let error = super::super::conflict(&m, "第102行执行 x = x + 1。")
                .unwrap_or_else(|| panic!("{path}"));
            assert!(error.contains("第 101 行"), "{path} {error}");
            assert!(super::super::conflict(&m, "第101行执行 x = x + 1。").is_none());
        }
    }
}
