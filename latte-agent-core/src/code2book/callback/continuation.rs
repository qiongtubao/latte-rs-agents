//! Recover the facts available immediately after an OR guard returns early.
//! No assertion about downstream success follows from reaching that point.
use super::*;
pub(in crate::code2book) mod decision;

struct Bound<'a> {
    guard: usize,
    value: &'a str,
    limit: &'a str,
    pointer: &'a str,
}

fn bound(m: &Material) -> Option<Bound<'_>> {
    static CHECK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
        r"^\s*if\s*\(\s*unlikely\s*\(\s*\(\s*([a-zA-Z_]\w*)\s*>\s*([A-Z_]\w*)\s*\)\s*\|\|\s*([a-zA-Z_]\w*)\s*==\s*NULL\s*\)\s*\)\s*\{\s*$"
    ).unwrap()
    });
    let sites = guard::exits(m);
    let [(_, first), (guard, second)] = sites.as_slice() else {
        return None;
    };
    if first != second {
        return None;
    }
    let c = CHECK.captures(&m.code[*guard - m.start_line])?;
    Some(Bound {
        guard: *guard,
        value: c.get(1)?.as_str(),
        limit: c.get(2)?.as_str(),
        pointer: c.get(3)?.as_str(),
    })
}

pub(in crate::code2book) fn fact(m: &Material) -> Option<String> {
    let Bound {
        guard,
        value,
        limit,
        pointer,
    } = bound(m)?;
    Some(format!("能越过第 {guard} 行的判断，说明两项都为假，即 {value} 不超过 {limit}，且 {pointer} 不为 NULL。"))
}

// Match a complete affirmative misconception. Never edit questions,
// quotations, hypothetical examples or a different condition.
pub(in crate::code2book) fn correction<'a>(
    m: &Material,
    text: &'a str,
) -> Option<(&'a str, String)> {
    if !text.contains("不能断定") {
        return None;
    }
    let b = bound(m)?;
    let wrong = format!("不能断定{}在上限内且{}非NULL。", b.value, b.pointer);
    let mut matches = text
        .split_inclusive(['。', '！', '？', '?'])
        .map(str::trim)
        .filter(|s| {
            let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
            ["两处都未返回，", "两处都未返回时，", "两处都没有返回时，"]
                .iter()
                .any(|prefix| {
                    compact
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.trim_start_matches('仍') == wrong)
                })
        });
    let sentence = matches.next()?;
    if matches.next().is_some() || text.matches(sentence).count() != 1 {
        return None;
    }
    Some((sentence, fact(m)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disjunction_fallthrough_requires_both_tests_false() {
        let mut m = guard::tests::material();
        m.code[4] = "if (unlikely((n > MAX) || ptr == NULL)) {".into();
        let bad = "两处都未返回时，仍不能断定 n 在上限内且 ptr 非 NULL。";
        assert!(correction(&m, bad)
            .unwrap()
            .1
            .contains("n 不超过 MAX，且 ptr 不为 NULL"));
        assert!(correction(&m, "两处都未返回时，仍不能断定请求成功。").is_none());
        assert!(correction(&m, &format!("误解是{bad}")).is_none());
        m.code[4] = m.code[4].replace("||", "&&");
        assert!(correction(&m, bad).is_none());
    }
}
