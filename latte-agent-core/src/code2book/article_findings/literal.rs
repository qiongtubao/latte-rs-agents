//! Check direct source quotations and opt-in review requests against the
//! same pinned syntax. Neither path establishes a runtime result.
use super::*;
use std::sync::LazyLock;

pub(super) const CALL: &str = "GAP_CALL";
pub(super) const RETURN: &str = "GAP_RETURN";
pub(super) const CONDITION: &str = "GAP_CONDITION";
pub(super) const ARGUMENT: &str = "GAP_ARGUMENT";
pub(super) const KINDS: [&str; 4] = [CALL, RETURN, CONDITION, ARGUMENT];

pub(super) fn tag(impact: &str) -> Option<&'static str> {
    let (kind, _) = impact.strip_prefix('[')?.split_once(']')?;
    KINDS.into_iter().find(|&k| k == kind)
}

#[derive(Clone, Debug)]
pub(super) enum Literal {
    Call(String),
    Return(String),
    Condition(String),
    Argument(String),
}

impl Literal {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Call(s) | Self::Return(s) | Self::Condition(s) | Self::Argument(s) => s,
        }
    }

    pub(super) fn present(&self, value: &Value) -> bool {
        let Some(text) = value.as_str() else {
            return false;
        };
        match self {
            Self::Argument(reference) => text.contains(reference),
            Self::Condition(header) => contains_header(text, header),
            Self::Call(source) => {
                let key = |s: &str| s.split_ascii_whitespace().collect::<String>();
                let expected = key(source);
                CALL_SITE.find_iter(text).any(|hit| {
                    let before = text[..hit.start()].trim_end();
                    !before.ends_with('.')
                        && !before.ends_with("::")
                        && !before.ends_with("->")
                        && !text[..hit.start()].ends_with(word)
                        && key(hit.as_str()) == expected
                })
            }
            Self::Return(source) => {
                let operand = source.strip_prefix("return").unwrap().trim();
                let call = operand.ends_with(')');
                let remainder = |text| {
                    if call {
                        strip_tokens(text, operand)
                    } else {
                        str::strip_prefix(text, operand)
                    }
                };
                text.match_indices("return").any(|(start, _)| {
                    let rest = &text[start + "return".len()..];
                    !text[..start].ends_with(word)
                        && rest.starts_with(char::is_whitespace)
                        && remainder(rest.trim_start()).is_some_and(|tail| {
                            let tail = tail.trim_start();
                            tail.is_empty()
                                || tail.starts_with(|c: char| !c.is_ascii() || ";`".contains(c))
                                || (!call && tail.starts_with(')'))
                        })
                })
            }
        }
    }
}

// Compare whole tokens. Removing whitespace from the raw string could
// turn two operators into one or join adjacent identifiers.
static TOKEN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[A-Za-z_0-9]+|^(?:===|!==|==|!=|<=|>=|&&|\|\||[()!<>.,])").unwrap()
});

fn token(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let hit = TOKEN.find(text)?;
    Some((hit.as_str(), &text[hit.end()..]))
}

fn strip_tokens<'a>(mut text: &'a str, mut expected: &str) -> Option<&'a str> {
    while !expected.is_empty() {
        let (a, next) = token(expected)?;
        let (b, tail) = token(text)?;
        if a != b {
            return None;
        }
        expected = next;
        text = tail;
    }
    Some(text)
}

fn contains_header(text: &str, header: &str) -> bool {
    text.match_indices("if").any(|(start, _)| {
        !text[..start].ends_with(word)
            && strip_tokens(&text[start..], header).is_some_and(|rest| {
                let tail = rest.trim_start();
                tail.is_empty() || tail.starts_with(|c: char| !c.is_ascii() || "{:`".contains(c))
            })
    })
}

// A line can have several calls but only one complete return expression.
// Bind that expression as a unit without choosing a callee or predicting
// its result. Limit matching to tokens whose boundaries we can preserve.
fn returns_call(node: tree_sitter::Node<'_>, raw: &str, text: &str) -> bool {
    let Some(call) = node.named_child(0) else {
        return false;
    };
    matches!(call.kind(), "call_expression" | "call")
        && !call.is_missing()
        && text.strip_prefix("return").is_some_and(|rest| {
            rest.starts_with(char::is_whitespace)
                && rest.trim_start() == &raw[call.byte_range()]
                && rest.chars().all(|c| word(c) || "(), \t\r\n".contains(c))
        })
}

// Keep persisted receipts on one line. Only fold whitespace after syntax
// validation has ruled out comments, strings and unsupported operators.
fn receipt_text(text: &str) -> String {
    if text.contains(['\n', '\r']) {
        text.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        text.to_owned()
    }
}

// Stop at the condition, even if the body starts on the same row.
fn header(node: tree_sitter::Node<'_>, raw: &str) -> Option<Literal> {
    let condition = node.child_by_field_name("condition")?;
    if condition.has_error()
        || condition.is_missing()
    {
        return None;
    }
    let text = &raw[node.start_byte()..condition.end_byte()];
    if text.len() > 160 || !text.starts_with("if") {
        return None;
    }
    let mut rest = text;
    while !rest.is_empty() {
        (_, rest) = token(rest)?;
    }
    Some(Literal::Condition(receipt_text(text)))
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

// Whitespace is insignificant only between these tokens. A literal string,
// nested call or compound expression needs a different verification contract.
static CALL_SITE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"[A-Za-z_][A-Za-z_0-9]*\s*\(\s*(?:(?:&\s*)?[A-Za-z_0-9]+(?:\s*,\s*(?:&\s*)?[A-Za-z_0-9]+)*)?\s*\)").unwrap()
});
static RETURN_SITE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^return\s+(?:[A-Za-z_][A-Za-z_0-9]*|-?[0-9]+)$").unwrap());

pub(super) type Sites = BTreeMap<(u64, &'static str), Literal>;

type Ranges = BTreeMap<(u64, &'static str), (u64, Literal)>;

// A note about one row must never inherit a requirement from another row.
fn sites(m: &Value) -> Sites {
    ranges(m)
        .into_iter()
        .filter_map(|(key, (end, site))| (key.0 == end).then_some((key, site)))
        .collect()
}

pub(super) fn ranges(m: &Value) -> Ranges {
    extract(m).unwrap_or_default()
}

#[derive(Debug)]
pub(in crate::code2book) struct NoteSites(Sites);

impl NoteSites {
    fn for_material(m: &Material) -> &Sites {
        &m.note_sites
            .get_or_init(|| {
                Self(sites(&json!({
                    "source_path":m.source_path, "start_line":m.start_line, "code":m.code
                })))
            })
            .0
    }
}

// Both syntax nodes must cover the entire row together. Merely sharing a
// line does not prove that the return belongs to the branch.
pub(in crate::code2book) fn inline_guard_note(m: &Material, line: usize) -> Option<String> {
    let row = m.code.get(line.checked_sub(m.start_line)?)?.trim();
    if !row.starts_with("if") || !row.contains("return") {
        return None;
    }
    let index = NoteSites::for_material(m);
    let guard = index.get(&(line as u64, CONDITION))?.text();
    let exit = index.get(&(line as u64, RETURN))?.text();
    let body = row.strip_prefix(guard)?.trim();
    let body = if let Some(block) = body.strip_prefix('{') {
        block.strip_suffix('}')?.trim()
    } else {
        body.strip_prefix(':').unwrap_or(body).trim()
    };
    if body.strip_suffix(';').unwrap_or(body).trim_end() != exit {
        return None;
    }
    Some(format!(
        "当 {guard} 的条件成立时，执行 {exit}。条件不成立时，跳过这条返回语句。"
    ))
}

// Only a direct assertion about the annotated line is a source quotation.
// Free prose, hypothetical inputs and statements about other lines have no
// such obligation. Share the review catalog's uniqueness and syntax rules.
pub(in crate::code2book) fn note_literal_conflict(
    m: &Material,
    line: usize,
    note: &str,
) -> Option<String> {
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(?:本行|这一行)(?:的)?(源码为|代码为|执行|调用|条件为)\s*(.+)$")
            .unwrap()
    });
    let head = note.trim().split(['。', '；']).next()?;
    if head.contains(['？', '?']) {
        return None;
    }
    let claim = CLAIM.captures(head)?;
    let code = claim[2]
        .split('，')
        .next()?
        .trim()
        .trim_end_matches(';')
        .trim_end();
    if !code.is_ascii() || code.contains("...") {
        return None;
    }
    let kind = if code
        .strip_prefix("return")
        .is_some_and(|s| s.starts_with(char::is_whitespace))
    {
        RETURN
    } else if code
        .strip_prefix("if")
        .is_some_and(|s| s.starts_with('(') || s.starts_with(char::is_whitespace))
    {
        CONDITION
    } else if CALL_SITE.find(code).is_some_and(|hit| hit.as_str() == code) {
        CALL
    } else {
        return None;
    };
    let expected = NoteSites::for_material(m).get(&(line as u64, kind))?;
    // A quoted if statement may include its body on the same row.
    let row = m
        .code
        .get(line.checked_sub(m.start_line)?)?
        .trim()
        .trim_end_matches(';')
        .trim_end();
    if code == row || strip_tokens(code, row) == Some("") || expected.present(&json!(code)) {
        return None;
    }
    // A concrete example can substitute values for formal parameters.
    // For ordinary call descriptions only a permutation proves a mismatch.
    if kind == CALL && !matches!(&claim[1], "源码为" | "代码为") {
        let arguments = |s: &str| {
            let (name, args) = s.split_once('(')?;
            let mut args = args
                .trim_end_matches(')')
                .split(',')
                .map(|s| s.split_ascii_whitespace().collect::<String>())
                .collect::<Vec<_>>();
            args.sort();
            Some((name.trim().to_owned(), args))
        };
        if arguments(code) != arguments(expected.text()) {
            return None;
        }
    }
    Some(format!(
        "第 {line} 行的源码是 {}，请核对本行引用。",
        expected.text()
    ))
}

fn extract(m: &Value) -> Option<Ranges> {
    let lang = graph_language(m["source_path"].as_str()?).ok()?;
    let first = m["start_line"].as_u64()?;
    let rows = m["code"].as_array()?;
    if rows.len() > 512 {
        return None;
    }
    let raw = rows
        .iter()
        .map(|row| row.as_str().filter(|s| !s.contains('\n')))
        .collect::<Option<Vec<_>>>()?
        .join("\n");
    if raw.len() > 64 * 1024 {
        return None;
    }
    let tree = source_snapshot::parse(lang, &raw)?;
    let mut cursor = tree.walk();
    let mut sites = BTreeMap::new();
    let mut seen = BTreeSet::new();
    loop {
        let n = cursor.node();
        let kind = match n.kind() {
            "if_statement" | "if_expression" => Some(CONDITION),
            "call" | "call_expression" => Some(CALL),
            "return_statement" | "return_expression" => Some(RETURN),
            _ => None,
        };
        if let Some(kind) = kind {
            let key = (first.checked_add(n.start_position().row as u64)?, kind);
            let text = raw[n.byte_range()].trim_end_matches(';').trim_end();
            if !seen.insert(key) {
                sites.remove(&key);
            } else if kind == CONDITION {
                if let Some(guard) = header(n, &raw) {
                    let last = n.child_by_field_name("condition")?.end_position().row;
                    sites.insert(key, (first.checked_add(last as u64)?, guard));
                }
            } else if !n.has_error()
                && text.len() <= 160
            {
                let end = first.checked_add(n.end_position().row as u64)?;
                if kind == CALL
                    && n.child_by_field_name("function")
                        .is_some_and(|f| f.kind() == "identifier")
                    && CALL_SITE.find(text).is_some_and(|hit| hit.as_str() == text)
                {
                    sites.insert(key, (end, Literal::Call(receipt_text(text))));
                } else if kind == RETURN
                    && (RETURN_SITE.is_match(text) || returns_call(n, &raw, text))
                {
                    sites.insert(key, (end, Literal::Return(receipt_text(text))));
                }
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(sites);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_calls_do_not_become_single_row_claims() {
        for (path, code) in [
            ("app.c", "int f() {\n return emit(\n x, y);\n}"),
            ("app.rs", "fn f() {\n return emit(\n x, y);\n}"),
            ("app.py", "def f():\n    return emit(\n        x, y)"),
            ("app.ts", "function f(){\n return emit(\n x, y);\n}"),
        ] {
            let m = json!({"source_path":path, "start_line":7, "code":code.lines().collect::<Vec<_>>()});
            for kind in [CALL, RETURN] {
                assert_eq!(ranges(&m)[&(8, kind)].0, 9, "{path}");
                assert!(!sites(&m).contains_key(&(8, kind)), "{path}");
            }
        }
    }

    #[test]
    fn inline_guard_never_claims_an_unrelated_return() {
        for row in [
            "if (x) emit(x); return y;",
            "if (x) { emit(x); return y; }",
            "if (x) return y; else return z;",
            "if (x) if (y) return z;",
            "if (x) return y; emit(x);",
            "if (x) { /* return y; */ }",
        ] {
            let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
            m.code = vec![row.into()];
            assert!(inline_guard_note(&m, m.start_line).is_none(), "{row}");
        }
    }

    #[test]
    fn header_uses_the_complete_condition_not_the_body_or_an_operator_prefix() {
        for (path, code, expected, valid) in [
            (
                "app.c",
                "int f(int x) {\n if (x <= 2) {\n return 1;\n }\n return 0;\n}",
                "if (x <= 2)",
                "if(x<=2)",
            ),
            (
                "app.rs",
                "fn f(x:i32) {\n if x <= 2 {\n emit(x);\n }\n}",
                "if x <= 2",
                "if x<=2",
            ),
            (
                "app.py",
                "def f(x):\n    if x <= 2:\n        emit(x)",
                "if x <= 2",
                "if x<=2:",
            ),
            (
                "app.ts",
                "function f(x:number){\n if (x <= 2) {\n emit(x);\n }\n}",
                "if (x <= 2)",
                "if(x<=2)",
            ),
        ] {
            let m = json!({"revision":"rev","source_path":path,"start_line":7,"code":code.lines().collect::<Vec<_>>()});
            let available = sites(&m);
            let guard = &available[&(8, CONDITION)];
            assert_eq!(guard.text(), expected, "{path}");
            assert!(guard.present(&json!(format!("条件为 {valid}。"))));
            for wrong in [
                expected.replace("<=", "<"),
                expected.replace("<=", "< ="),
                expected.replace('2', "20"),
                format!("x{expected}"),
                format!("{expected} && ready"),
            ] {
                assert!(!guard.present(&json!(wrong)), "{wrong}");
            }
        }
        for line in [
            "if (x) if (y) return 1;",
            "if (s == \"ok\") return 1;",
            "/* if (x) */",
        ] {
            let m = json!({"source_path":"a.c","start_line":1,"code":["int f(int x) {",line,"}"]});
            assert!(!sites(&m).contains_key(&(2, CONDITION)));
        }
    }

    #[test]
    fn nested_return_binds_the_whole_expression_across_languages() {
        for (path, code) in [
            ("app.c", "int f(int x) {\n return wrap(pick(x, 2));\n}"),
            (
                "app.rs",
                "fn f(x:i32) -> i32 {\n return wrap(pick(x, 2));\n}",
            ),
            ("app.py", "def f(x):\n    return wrap(pick(x, 2))"),
            (
                "app.ts",
                "function f(x:number){\n return wrap(pick(x, 2));\n}",
            ),
        ] {
            let m =
                json!({"source_path":path,"start_line":7,"code":code.lines().collect::<Vec<_>>()});
            let available = sites(&m);
            assert!(!available.contains_key(&(8, CALL)));
            let exit = &available[&(8, RETURN)];
            assert!(exit.present(&json!("最后 return wrap (pick(x,2) );")));
            for wrong in [
                "return wrap",
                "return pick(x, 2)",
                "return wrap(pick(2, x))",
                "return wrap(pick(x, 2)) + 1",
                "return wrap(pick(x, 2)).value",
                "return wrap(pi ck(x, 2))",
                "return wrap(pick(x, 2)",
                "return wrap(pick(x, 2))) + 1",
            ] {
                assert!(!exit.present(&json!(wrong)), "{path}: {wrong}");
            }
        }
        for row in [
            "return wrap(x) + other(x);",
            r#"return wrap("other(x)");"#,
            "return wrap(x); return wrap(y);",
            "return wrap(/*x*/ y);",
            "return wrap(x",
        ] {
            let m = json!({"source_path":"a.c","start_line":1,"code":["int f(int x) {",row,"}"]});
            assert!(!sites(&m).contains_key(&(2, RETURN)), "{row}");
        }
    }

    #[test]
    fn kinds_come_from_the_pinned_language_and_unique_syntax() {
        for (path, code) in [
            ("app.c", "int f(int x) {\n emit(x, 2);\n return x;\n}"),
            (
                "app.rs",
                "fn f(x:i32) -> i32 {\n emit(x, 2);\n return x;\n}",
            ),
            ("app.py", "def f(x):\n    emit(x, 2)\n    return x"),
            (
                "app.ts",
                "function f(x:number){\n emit(x, 2);\n return x;\n}",
            ),
        ] {
            let m = json!({"revision":"rev","source_path":path,"start_line":7,"code":code.lines().collect::<Vec<_>>()});
            let available = sites(&m);
            assert_eq!(available.len(), 2, "{path}");
            let call = &available[&(8, CALL)];
            assert!(call.present(&json!("调用 emit( x , 2 )。")));
            for wrong in [
                "emit(2,x)",
                "emit(x,20)",
                "obj.emit(x,2)",
                "emit(x)",
                "emit",
            ] {
                assert!(!call.present(&json!(wrong)), "{wrong}");
            }
            let exit = &available[&(9, RETURN)];
            assert!(exit.present(&json!("返回语句为 return x;")));
            for wrong in [
                "return xx",
                "return x + y",
                "return x.y",
                "return x, y",
                "noreturn x",
            ] {
                assert!(!exit.present(&json!(wrong)), "{wrong}");
            }
            let view = catalog::review_view(&m, None);
            let id = view["common"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, label)| **label == "code:L8")
                .unwrap()
                .0;
            assert_eq!(view["literal_gaps"][id][CALL], "emit(x, 2)");
        }
        let m = json!({"source_path":"app.c","start_line":1,"code":[
            "int f(int x) {", "/* emit(x); */", "emit(x); emit(2);",
            "emit(\"x\");", "obj.emit(x);", "return x + 1;", "}"
        ]});
        assert!(sites(&m).is_empty());
    }
}
