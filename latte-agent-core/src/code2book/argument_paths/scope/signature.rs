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
    },
}

impl Signature {
    pub(super) fn from_rust(item: Node<'_>, params: &[Node<'_>], text: &str) -> Self {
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
        Self::Fixed { parameters, result }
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
