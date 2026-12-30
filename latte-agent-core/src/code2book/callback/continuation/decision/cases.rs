//! Evaluate only the two guard shapes recognized by chart(). These are
//! symbolic cases, not a claim that every input occurs in a particular build.
use super::*;
use std::cmp::Ordering::{self, Equal, Greater, Less};

#[derive(Clone, Copy, Debug)]
struct Case {
    left: bool,
    right: Option<bool>,
    comparison: Option<Ordering>,
    null_test: Option<bool>,
    exit: Option<usize>,
}

impl Chart<'_> {
    fn evaluate(&self, left: bool, right: bool, size: Ordering, null: bool) -> Case {
        let mut case = Case {
            left,
            right: left.then_some(right),
            comparison: None,
            null_test: None,
            exit: None,
        };
        if left && !right {
            case.exit = Some(self.first_exit);
            return case;
        }
        case.comparison = Some(size);
        if size != Greater {
            case.null_test = Some(null);
        }
        if size == Greater || null {
            case.exit = Some(self.second_exit);
        }
        case
    }

    fn cases(&self) -> impl Iterator<Item = Case> + '_ {
        [false, true].into_iter().flat_map(move |a| {
            [false, true].into_iter().flat_map(move |b| {
                [Less, Equal, Greater].into_iter().flat_map(move |size| {
                    [false, true]
                        .into_iter()
                        .map(move |null| self.evaluate(a, b, size, null))
                })
            })
        })
    }

    // Only the reviewer gets this key, including on scoped re-review.
    pub(in crate::code2book) fn counterexamples(&self) -> String {
        let mut out = format!(
            "源码反例核对（假设情境，非运行记录）。先用以下各行反驳拟议修改，再决定是否提报。区分跳过与求值为假。若原句和改句逐行等价，不报事实错误。仍须引用源码。\n第 {} 行 {} | {} | 第 {} 行 {} 相对 {} | {} 判空结果 | 去向\n",
            self.first_exit - 1, self.left, self.negated, self.second_exit - 1,
            self.value, self.limit, self.pointer
        );
        let flag = |x| match x {
            Some(true) => "真",
            Some(false) => "假",
            None => "跳过",
        };
        // One change per pair: flip the RHS, cross the limit, or change the pointer.
        for (a, b, size, null) in [
            (true, false, Equal, false),
            (true, true, Equal, false),
            (false, false, Equal, false),
            (false, false, Equal, true),
            (false, false, Greater, true),
            (false, false, Less, true),
        ] {
            let c = self.evaluate(a, b, size, null);
            let order = match c.comparison {
                None => "未到达",
                Some(Less) => "小于",
                Some(Equal) => "等于",
                Some(Greater) => "大于",
            };
            let next = c
                .exit
                .map_or_else(|| "继续，结果未知".to_owned(), |n| format!("第 {n} 行返回"));
            let _ = writeln!(
                out,
                "{} | {} | {order} | {} | {next}",
                flag(Some(c.left)),
                flag(c.right),
                flag(c.null_test)
            );
        }
        out
    }

    // Check an explicit change from an alternative to a required conjunction.
    // Bind both operands to the actual guard and the old fragment to one
    // occurrence in the draft. A sufficient example need not be necessary.
    pub(in crate::code2book) fn conjunction_conflict(
        &self,
        before: &str,
        advice: &str,
    ) -> Option<String> {
        let compact = |s: &str| {
            s.chars()
                .filter(|c| !c.is_whitespace() && *c != '`')
                .collect::<String>()
        };
        let text = compact(before);
        let suggestion = compact(advice);
        let (_, edit) = suggestion.split_once("“或")?;
        let (old, rest) = edit.split_once('”')?;
        if old.is_empty() || old.chars().count() > 40 || old.contains(['。', '？', '，', '“'])
        {
            return None;
        }
        let (verb, new) = rest.split_once('“')?;
        if !matches!(verb, "明确为" | "改成" | "改为" | "替换为")
            || new.split_once('”')?.0 != format!("且{}为真", self.negated)
        {
            return None;
        }
        let anchor = format!("{}为假或{old}", self.left);
        if text.matches(&anchor).count() != 1 {
            return None;
        }
        let sentence = text
            .split(['。', '；', '？'])
            .find(|s| s.contains(&anchor))?;
        let (prefix, tail) = sentence.split_once(&anchor)?;
        if !prefix.contains("只有") || !tail.contains("才") {
            return None;
        }
        self.cases().find(|c| {
            c.left && c.right == Some(true) && c.comparison == Some(Equal) && c.exit.is_none()
        })?;
        Some(format!(
            "第 {} 行的反例：{} 和 {} 均为真时，取反后整个条件为假，仍会到达第 {} 行。若 {} 等于 {} 且 {} 非空，两关都通过。改成“且”会错误要求 {} 必须为假。",
            self.first_exit - 1, self.left, self.negated, self.lookup_line, self.value, self.limit,
            self.pointer, self.left
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::material;
    use super::*;

    #[test]
    fn all_guard_combinations_keep_skips_distinct_from_false() {
        let m = material();
        let chart = chart(&m).unwrap();
        let rows: Vec<_> = chart.cases().collect();
        assert_eq!(rows.len(), 24);
        for c in &rows {
            assert_eq!(c.left, c.right.is_some());
            match (c.left, c.right, c.comparison, c.null_test, c.exit) {
                (true, Some(false), None, None, Some(44)) => {}
                (true, Some(false), ..) => panic!("continued after return: {c:?}"),
                (_, _, Some(Greater), None, Some(48)) => {}
                (_, _, Some(Equal | Less), Some(true), Some(48)) => {}
                (_, _, Some(Equal | Less), Some(false), None) => {}
                _ => panic!("incorrect guard trace: {c:?}"),
            }
        }
        let key = chart.counterexamples();
        assert!(key.contains("真 | 真 | 等于 | 假 | 继续，结果未知"));
        assert!(key.contains("假 | 跳过 | 等于 | 真 | 第 48 行返回"));
        assert!(key.contains("假 | 跳过 | 大于 | 跳过 | 第 48 行返回"));
    }

    #[test]
    fn challenge_only_a_bound_necessary_condition_edit() {
        let mut m = material();
        let text =
            "只有两关都不成立，也就是 ready() 为假或初始化已完成、n 不超限且 ptr 非空时，才继续。";
        let advice = "把第一段的“或初始化已完成”明确为“且 initialized() 为真”，避免误读。";
        let check = |m: &Material, before: &str, suggestion: &str| {
            article_findings::evidence::advice_conflict(
                m,
                &json!({"example_reason":before}),
                "example_reason",
                suggestion,
            )
        };
        let reason = check(&m, text, advice).unwrap();
        assert!(reason.contains("第 43 行") && reason.contains("第 46 行"));
        assert!(check(&m, &text.repeat(2), advice).is_none());
        assert!(check(&m, &text.replace("只有", "例如"), advice).is_none());
        assert!(check(&m, text, &advice.replace("且", "或")).is_none());
        assert!(check(&m, text, &advice.replace("initialized()", "other()")).is_none());
        m.code[5] = "if (unlikely((n >= MAX) || ptr == NULL)) {".into();
        assert!(check(&m, text, advice).is_none());
    }
}
