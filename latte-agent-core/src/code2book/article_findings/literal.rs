//! Literal source examples are opt-in. The model selects a kind and a pinned
//! row, never the expression to accept. Do not infer runtime results here.
use super::*;
use std::sync::LazyLock;

pub(super) const CALL: &str = "GAP_CALL";
pub(super) const RETURN: &str = "GAP_RETURN";

pub(super) fn tag(impact: &str) -> Option<&'static str> {
    let (kind, _) = impact.strip_prefix('[')?.split_once(']')?;
    [CALL, RETURN].into_iter().find(|&k| k == kind)
}

#[derive(Clone)]
pub(super) enum Literal {
    Call(String),
    Return(String),
}

impl Literal {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Call(s) | Self::Return(s) => s,
        }
    }

    pub(super) fn present(&self, value: &Value) -> bool {
        let Some(text) = value.as_str() else {
            return false;
        };
        match self {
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
                text.match_indices("return").any(|(start, _)| {
                    let rest = &text[start + "return".len()..];
                    !text[..start].ends_with(word)
                        && rest.starts_with(char::is_whitespace)
                        && rest.trim_start().strip_prefix(operand).is_some_and(|tail| {
                            let tail = tail.trim_start();
                            tail.is_empty()
                                || tail.starts_with(|c: char| !c.is_ascii() || ";`)".contains(c))
                        })
                })
            }
        }
    }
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

pub(super) fn sites(m: &Value) -> Sites {
    extract(m).unwrap_or_default()
}

fn extract(m: &Value) -> Option<Sites> {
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
            "call" | "call_expression" => Some(CALL),
            "return_statement" | "return_expression" => Some(RETURN),
            _ => None,
        };
        if let Some(kind) = kind {
            let key = (first.checked_add(n.start_position().row as u64)?, kind);
            let text = raw[n.byte_range()].trim_end_matches(';').trim_end();
            if !seen.insert(key) {
                sites.remove(&key);
            } else if !n.has_error()
                && n.start_position().row == n.end_position().row
                && text.len() <= 160
            {
                if kind == CALL
                    && n.child_by_field_name("function")
                        .is_some_and(|f| f.kind() == "identifier")
                    && CALL_SITE.find(text).is_some_and(|hit| hit.as_str() == text)
                {
                    sites.insert(key, Literal::Call(text.into()));
                } else if kind == RETURN && RETURN_SITE.is_match(text) {
                    sites.insert(key, Literal::Return(text.into()));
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
