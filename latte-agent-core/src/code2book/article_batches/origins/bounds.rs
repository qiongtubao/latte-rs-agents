//! Local integer decrement evidence. These are bounds on the displayed
//! operations, never an invariant over aliases, callers or runtime states.
use super::*;
use std::sync::LazyLock;

fn decimal(n: Node<'_>, src: &str) -> Option<i64> {
    let digits = &src[n.byte_range()];
    (n.kind() == "number_literal" && (!digits.starts_with('0') || digits == "0"))
        .then(|| digits.parse().ok())?
}

// Only match a stable reference and the first action in the true arm.
// In particular, a comparison on x[i] cannot constrain x[j] or x[i++].
fn minimum(stmt: Node<'_>, target: Node<'_>, src: &str) -> Option<i64> {
    let mut field = target;
    if target.kind() == "subscript_expression" {
        let index = target.child_by_field_name("index")?;
        if !matches!(index.kind(), "identifier" | "number_literal") {
            return None;
        }
        field = target.child_by_field_name("argument")?;
    }
    if field.child_by_field_name("argument")?.kind() != "identifier" {
        return None;
    }
    let mut arm = stmt;
    if stmt.parent()?.kind() == "compound_statement" {
        if stmt.prev_named_sibling().is_some() {
            return None;
        }
        arm = stmt.parent()?;
    }
    let branch = arm.parent()?;
    if branch.kind() != "if_statement" || branch.child_by_field_name("consequence")? != arm {
        return None;
    }
    let cmp = branch.child_by_field_name("condition")?.named_child(0)?;
    if cmp.kind() != "binary_expression" || cmp.has_error() {
        return None;
    }
    let left = cmp.child_by_field_name("left")?;
    let right = cmp.child_by_field_name("right")?;
    let op = &src[cmp.child_by_field_name("operator")?.byte_range()];
    let (other, strict) = if src[left.byte_range()] == src[target.byte_range()] {
        (
            right,
            match op {
                ">" => true,
                ">=" => false,
                _ => return None,
            },
        )
    } else if src[right.byte_range()] == src[target.byte_range()] {
        (
            left,
            match op {
                "<" => true,
                "<=" => false,
                _ => return None,
            },
        )
    } else {
        return None;
    };
    let limit = decimal(other, src)?;
    if strict {
        Some(limit)
    } else {
        limit.checked_sub(1).filter(|n| *n >= 0)
    }
}

#[derive(Default)]
pub(super) struct Writes {
    blocked: bool,
    lowest_store: Option<i64>,
    decrement: Option<(i64, usize)>,
}

impl Writes {
    pub(super) fn record(
        &mut self,
        stmt: Node<'_>,
        expr: Node<'_>,
        target: Node<'_>,
        src: &str,
        visible: bool,
    ) {
        if !visible || self.observe(stmt, expr, target, src).is_none() {
            self.blocked = true;
        }
    }

    fn observe(
        &mut self,
        stmt: Node<'_>,
        expr: Node<'_>,
        target: Node<'_>,
        src: &str,
    ) -> Option<()> {
        match &src[expr.child_by_field_name("operator")?.byte_range()] {
            "++" => (),
            "=" => {
                let v = decimal(expr.child_by_field_name("right")?, src)?;
                self.lowest_store = Some(self.lowest_store.unwrap_or(v).min(v));
            }
            "--" => {
                let v = minimum(stmt, target, src)?;
                if self.decrement.is_none_or(|(old, _)| v < old) {
                    self.decrement = Some((v, stmt.start_position().row + 1));
                }
            }
            _ => return None,
        }
        Some(())
    }

    pub(super) fn evidence(&self, field: &str) -> Option<Value> {
        let (min, line) = self.decrement?;
        (!self.blocked && self.lowest_store? >= min && min > 0)
            .then(|| json!({"field":field,"line":line,"min_after_decrement":min}))
    }
}

// Bind only a nearby subject. A glossary entry can describe several
// quantities (e.g. a shift and its result), even within a single clause.
fn refers_to(field: &str, term: Option<&str>, clause: &str) -> bool {
    static MODIFIERS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^\s*`?(?:\[[a-zA-Z_0-9]+\])?`?\s*",
            r"(?:的值|其值|该值|可能|可以|将|会|能|被|最低|最小|最多|直接|最终|逐步|逐渐|也|可|再|才|就|只|\s)*$"
        )).unwrap()
    });
    let tail = if crate::learn_cite::contains_word(clause, field) {
        clause.rsplit_once(field).unwrap().1
    } else if term.is_some_and(|t| crate::learn_cite::contains_word(t, field))
        && !clause.bytes().any(|b| b.is_ascii_alphabetic() || b == b'_')
    {
        clause.rsplit(['时', '后']).next().unwrap_or_default()
    } else {
        return false;
    };
    MODIFIERS.is_match(tail)
}

pub(super) fn conflict(facts: &Value, term: Option<&str>, text: &str) -> Option<String> {
    let bounds = facts["decrement_bounds"].as_array()?;
    static RESULT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:[减降调改修变缩][至到]|[修改调变设置降]为|变成|最小值为|下限为|减一后为|递减后为)",
            r"\s*[`]?(-?[0-9]+|零)"
        ))
        .unwrap()
    });
    for sentence in text.split_inclusive(['。', '！', '？', '?', '\n']) {
        if sentence.ends_with(['？', '?']) {
            continue;
        }
        for hit in RESULT.captures_iter(sentence) {
            let span = hit.get(0)?;
            let clause = sentence[..span.start()]
                .rsplit(['，', ',', '；', ';'])
                .next()?;
            if [
                "不", "未", "没有", "假设", "如果", "若", "是否", "并非", "无法", "避免", "防止",
                "假如",
            ]
            .iter()
            .any(|w| clause.contains(w))
                || sentence[span.end()..]
                    .starts_with(['.', 'x', 'X', '%', '％', '次', '位', '个', '字'])
            {
                continue;
            }
            let Some(v) = (if &hit[1] == "零" {
                Some(0)
            } else {
                hit[1].parse::<i64>().ok()
            }) else {
                continue;
            };
            for bound in bounds {
                let field = bound["field"].as_str()?;
                let min = bound["min_after_decrement"].as_i64()?;
                if v < min && refers_to(field, term, clause) {
                    return Some(format!(
                        "{} 第 {} 行的 {field} 受条件限制，执行该递减后的值至少为 {min}，不能据此说明会变为 {v}。请区分初值、递减结果与本次读数。",
                        facts["path"].as_str()?,
                        bound["line"]
                    ));
                }
            }
        }
    }
    None
}
