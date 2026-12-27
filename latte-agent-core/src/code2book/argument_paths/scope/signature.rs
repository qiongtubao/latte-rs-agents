//! Compact evidence from a resolved definition. Unknown types still count
//! toward arity but cannot justify a type rejection.
use super::*;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub(in crate::code2book) enum Signature {
    // Older workflow checkpoints only recorded the argument count.
    Arity(usize),
    Fixed {
        parameters: Vec<Option<String>>,
        result: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        printed_bool: Option<String>,
    },
}

impl Signature {
    pub(in crate::code2book) fn from_rust(item: Node<'_>, params: &[Node<'_>], text: &str) -> Self {
        let scalar = |n: Node<'_>| {
            let name = &text[n.byte_range()];
            matches!(
                name,
                "bool"
                    | "char"
                    | "&str"
                    | "()"
                    | "f32"
                    | "f64"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
            )
            .then(|| name.to_owned())
        };
        let parameters = params
            .iter()
            .map(|p| p.child_by_field_name("type").and_then(scalar))
            .collect();
        // An async function returns a future, not the annotated output.
        let result = if item.named_children(&mut item.walk()).any(|n| {
            n.kind() == "function_modifiers"
                && text[n.byte_range()]
                    .split_whitespace()
                    .any(|word| word == "async")
        }) {
            None
        } else {
            match item.child_by_field_name("return_type") {
                Some(ty) => scalar(ty),
                None => Some("()".into()),
            }
        };
        let printed_bool = printed_bool(item, params, text);
        Self::Fixed {
            parameters,
            result,
            printed_bool,
        }
    }

    pub(super) fn mismatch(&self, name: &str, actual: &[Option<String>]) -> Option<String> {
        let expected = match self {
            Self::Arity(n) => *n,
            Self::Fixed { parameters, .. } => parameters.len(),
        };
        if actual.len() != expected {
            return Some(format!(
                "固定版本中 {name} 接受 {expected} 个实参，这里传入了 {} 个",
                actual.len()
            ));
        }
        let Self::Fixed { parameters, .. } = self else {
            return None;
        };
        parameters
            .iter()
            .zip(actual)
            .enumerate()
            .find_map(|(i, (parameter, value))| {
                let (ty, got) = (parameter.as_deref()?, value.as_deref()?);
                let compatible = match got {
                    "整数" => ty.starts_with(['i', 'u']),
                    "浮点数" => ty.starts_with('f'),
                    _ => got == ty,
                };
                (!compatible).then(|| {
                    format!(
                        "固定版本中 {name} 的第 {} 个参数要求 {ty}，这里传入的是 {got}",
                        i + 1
                    )
                })
            })
    }
}

pub(super) fn rust_value(
    n: Node<'_>,
    text: &str,
    signatures: &BTreeMap<String, Signature>,
) -> Option<String> {
    let literal = &text[n.byte_range()];
    let kind = match n.kind() {
        "boolean_literal" => "bool",
        "char_literal" if literal.starts_with('\'') => "char",
        "string_literal" | "raw_string_literal" if literal.starts_with(['"', 'r']) => "&str",
        "unit_expression" => "()",
        "integer_literal" | "float_literal" => {
            let suffix = literal.rfind(['i', 'u', 'f']).map(|i| &literal[i..]);
            match suffix {
                Some(
                    s @ ("u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8" | "i16" | "i32"
                    | "i64" | "i128" | "isize"),
                ) => s,
                Some(s @ ("f32" | "f64")) if !literal.starts_with("0x") => s,
                _ if n.kind() == "float_literal" => "浮点数",
                _ => "整数",
            }
        }
        "call_expression" => {
            let target = n.child_by_field_name("function")?;
            let Signature::Fixed { result, .. } = signatures.get(&text[target.byte_range()])?
            else {
                return None;
            };
            return result.clone();
        }
        _ => return None,
    };
    Some(kind.into())
}

// Only recognize a whole, single-statement wrapper. A cast, a second
// output or a custom format can change the displayed representation.
fn printed_bool(item: Node<'_>, params: &[Node<'_>], text: &str) -> Option<String> {
    let [param] = params else { return None };
    if &text[param.child_by_field_name("type")?.byte_range()] != "bool" {
        return None;
    }
    let id = param.child_by_field_name("pattern")?;
    if id.kind() != "identifier" {
        return None;
    }
    let name = &text[id.byte_range()];
    let body = item.child_by_field_name("body")?;
    let stmts = children(body)?;
    let [stmt] = stmts.as_slice() else {
        return None;
    };
    let invocation = if stmt.kind() == "expression_statement" {
        stmt.named_child(0)?
    } else {
        *stmt
    };
    if invocation.kind() != "macro_invocation" {
        return None;
    }
    let compact = text[invocation.byte_range()]
        .split_whitespace()
        .collect::<String>();
    if compact == format!(r#"println!("{{{name}}}")"#)
        || compact == format!(r#"println!("{{}}",{name})"#)
    {
        Some(name.into())
    } else {
        None
    }
}

pub(super) fn output_conflict(m: &Material, text: &str) -> Option<String> {
    let mut outputs = m
        .call_signatures
        .iter()
        .filter_map(|(name, sig)| match sig {
            Signature::Fixed {
                printed_bool: Some(param),
                ..
            } => Some((name, param)),
            _ => None,
        });
    let (name, param) = outputs.next()?;
    if outputs.next().is_some() {
        return None;
    }
    static NUMERIC: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?:打印|输出)(?:了|为|是)?(?:一行)?\s*(?:([a-zA-Z_][a-zA-Z_0-9]*)\s*的值(?:为|是)?)?\s*[“`"]?(-?[0-9]+)(?:$|[”`"，。；、,！\s后并])"#).unwrap()
    });
    for sentence in text.split(['。', '！', '？', '\n', '；']) {
        let named = crate::learn_cite::contains_word(sentence, name);
        let observed = m
            .coverage
            .as_ref()
            .is_some_and(|c| crate::learn_cite::contains_word(&c.observe, name));
        if !named && !(observed && sentence.contains("终端")) {
            continue;
        }
        for hit in NUMERIC.captures_iter(sentence) {
            let prefix = sentence[..hit.get(0)?.start()].trim_end();
            if ["不", "不会", "没有", "不是", "并非", "而非", "禁止", "避免"]
                .iter()
                .any(|s| prefix.ends_with(s))
                || hit.get(1).is_some_and(|id| id.as_str() != param)
            {
                continue;
            }
            if hit.get(1).is_none()
                && !prefix.ends_with(name)
                && !prefix.ends_with("终端")
                && !prefix.ends_with("终端只")
            {
                continue;
            }
            return Some(format!(
                "固定版本的 {name} 直接打印布尔参数 {param}，输出只能是 true 或 false，请核对数值 {}",
                &hit[2]
            ));
        }
    }
    None
}
