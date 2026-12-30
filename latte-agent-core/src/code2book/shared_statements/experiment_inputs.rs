//! Check only concrete, explicitly scoped alignment examples. Numbers in
//! source citations, predicates and observed results are not experiment inputs.
use regex::Regex;
use std::sync::LazyLock;

pub(in crate::code2book) fn conflict(
    label: &str,
    condition: &str,
    observe: &str,
) -> Option<String> {
    static BINDING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?-u:\b)(?:dopts->)?alignment\s*=\s*([1-9][0-9]*)(?:[，、。：；）]|$)")
            .unwrap()
    });
    static EXAMPLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[。；])\s*本观察仅?针对(主例|对照)输入\s*[（(]?\s*(?:例如|如)?\s*(?:非\s*2\s*的幂\s+|(?:dopts->)?alignment\s*=\s*)([1-9][0-9]*)(?:[，；）)]|$)").unwrap()
    });
    let mut values = BINDING
        .captures_iter(condition)
        .map(|m| m.get(1).unwrap().as_str());
    let fixed = values.next()?;
    if values.any(|v| v != fixed) {
        return None;
    }
    let example = EXAMPLE.captures(observe)?;
    if &example[1] != label {
        return None;
    }
    let actual = &example[2];
    (actual != fixed).then(|| format!(
        "条件固定 alignment={fixed}，观察却以 {actual} 为输入。请按 alignment={fixed} 核对并修正观察中的示例和结果。"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_unambiguous_scoped_inputs() {
        let c =
            "固定 sopts->min_alignment=8、dopts->alignment=24：再读 dopts->alignment=24，24<8 为假";
        let o = "返回 EINVAL（2653）。本观察仅针对主例输入（如非 2 的幂 3，且未中止）";
        assert!(conflict("主例", c, o).unwrap().contains("alignment=24"));
        assert!(conflict("主例", c, &o.replace("幂 3", "幂 24")).is_none());
        assert!(conflict(
            "主例",
            c,
            "本观察仅针对主例输入 dopts->alignment=24（非 2 的幂）"
        )
        .is_none());
        assert!(conflict("对照", c, "本观察仅针对对照输入 alignment=3，未中止").is_some());
        assert!(conflict("主例", c, "比较非 2 的幂 3 和 24，并非使用 3").is_none());
        for ambiguous in [
            "min_alignment=8",
            "alignment==24",
            "alignment=24+4",
            "alignment=24，alignment=3",
        ] {
            assert!(conflict("主例", ambiguous, o).is_none());
        }
    }
}
