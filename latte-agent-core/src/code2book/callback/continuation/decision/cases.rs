//! Evaluate only the two guard shapes recognized by chart(). These are
//! symbolic cases, not a claim that every input occurs in a particular build.
use super::*;
mod challenge;
use std::cmp::Ordering::{self, Equal, Greater, Less};

#[derive(Clone, Copy, Debug)]
struct Case {
    left: bool,
    right: Option<bool>,
    comparison: Option<Ordering>,
    null_test: Option<bool>,
    exit: Option<usize>,
}

pub(in crate::code2book) struct SharedGuard {
    groups: Vec<char>,
    lead: String,
    pub(in crate::code2book) opening: String,
    pub(in crate::code2book) guide: String,
    excluded: Vec<String>,
}

impl SharedGuard {
    pub(in crate::code2book) fn reserve(&self) -> usize {
        self.lead.chars().count() + self.opening.chars().count()
    }
    pub(in crate::code2book) fn assemble(&self, text: &str) -> Result<String, String> {
        for mark in &self.groups {
            let (_, rest) = text.split_once(*mark).ok_or("缺少分组")?;
            let group = rest
                .split(|c| ('①'..='⑳').contains(&c))
                .next()
                .unwrap_or_default();
            let compact: String = group
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '`')
                .collect();
            if compact.is_empty() || self.excluded.iter().any(|term| compact.contains(term)) {
                return Err(format!("{mark} 只能写后续推演。{}", self.guide));
            }
        }
        let first = self.groups[0];
        Ok(self.opening.clone() + &text.replacen(first, &format!("{first}{}", self.lead), 1))
    }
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

    // The source establishes the operator, not a build's numerical limit.
    // Use the given sizes only as explicit hypotheses on opposite sides.
    pub(in crate::code2book) fn paired_example(&self, input: &str) -> Option<String> {
        let plan = self.shared_guard(input)?;
        if plan.opening.is_empty() || plan.groups != ['②', '③'] {
            return None;
        }
        let compact: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '`')
            .collect();
        if compact
            .chars()
            .filter(|c| ('①'..='⑳').contains(c))
            .collect::<String>()
            != "①②③"
        {
            return None;
        }
        let (_, rest) = compact.split_once('②')?;
        let (second, third) = rest.split_once('③')?;
        let value = |group: &str, tail: &str| {
            let (_, rest) = group.split_once(&format!("），取{}=", self.value))?;
            let n = rest.strip_suffix(&format!("且{}返回{tail}", self.lookup))?;
            let size = n.parse::<u64>().ok()?;
            (size.to_string() == n).then_some(size)
        };
        let large = value(second, "非NULL的指针；")?;
        let small = value(third, "NULL。")?;
        if small >= large {
            return None;
        }
        let check = self.second_exit - 1;
        let over = self.evaluate(false, false, Greater, false);
        let within = self.evaluate(false, false, Equal, true);
        let boundary = self.evaluate(false, false, Equal, false);
        if over.null_test.is_some()
            || within.null_test != Some(true)
            || boundary.null_test != Some(false)
            || boundary.exit.is_some()
        {
            return None;
        }
        Some(format!("{}②{}第 {} 行取到非空指针。第 {check} 行按从左到右的顺序判断 {} > {} || {} == NULL。假设 {large} 超过上限，左边为真，跳过判空。返回调用结果不保证分配成功。第 {} 行返回 {} 的结果。③同样到达第 {} 行，这次取到的是空指针。假设 {small} 不超过上限，第 {check} 行左边为假，才需要检查 {} == NULL。判空结果为真，所以也在第 {} 行返回 {} 的结果。换成恰好等于上限且指针非空呢？两项比较都为假，跳过第 {} 行继续执行。此时还不能断定分配成功。",plan.opening,plan.lead,self.lookup_line,self.value,self.limit,self.pointer,over.exit?,self.call,self.lookup_line,self.pointer,within.exit?,self.call,self.second_exit))
    }

    // Keep an explicitly disjunctive input disjunctive. Only constrain the
    // numbered scenarios that state both paths or refer back to that pair.
    pub(in crate::code2book) fn shared_guard(&self, input: &str) -> Option<SharedGuard> {
        let compact: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '`')
            .collect();
        let line = self.first_exit - 1;
        let prefix = format!("第{line}行条件为假");
        let mut groups = Vec::new();
        let mut prior = false;
        let mut marks = compact
            .match_indices(|c| ('①'..='⑳').contains(&c))
            .peekable();
        while let Some((i, mark)) = marks.next() {
            let end = marks.peek().map_or(compact.len(), |x| x.0);
            let group = &compact[i + mark.len()..end];
            let both = group.starts_with(&prefix)
                && group.contains(&format!("{}为假", self.left))
                && group.contains('或')
                && group.contains(&self.negated);
            prior = both || (prior && group.starts_with(&format!("{prefix}（同上两种之一）")));
            if prior {
                groups.push(mark.chars().next()?);
            }
        }
        let first = *groups.first()?;
        let labels = groups.iter().collect::<String>();
        let opening = if first == '②'
            && compact
                .split_once('①')
                .and_then(|(_, s)| s.split_once('②'))
                .is_some_and(|(s, _)| {
                    s.starts_with(&format!("{}返回true且{}返回false", self.left, self.negated))
                        && s.contains(&format!("第{}行返回{}", self.first_exit, self.call))
                }) {
            format!("①第 {line} 行看的是 {} && !{}。左边为真，才会调用右边的函数。它返回假，取反得到真。两边都成立，第 {} 行直接返回 {} 的结果。",self.left,self.negated,self.first_exit,self.call)
        } else {
            String::new()
        };
        let lead=format!("第 {line} 行条件为假。只凭这个结果，看不出右侧是否执行。若 {} 返回假，就跳过 {}。若两个函数都返回真，右侧执行了，取反后为假。两种情况都会到达第 {} 行。",self.left,self.negated,self.lookup_line);
        let guide=format!("{labels} 各组只写从第 {} 行开始的步骤。不要提第一关、短路与否、第 {line} 行或两个谓词函数。系统会在 {first} 后自动插入这段说明「{lead}」。第二关用明确动作说明是否跳过判空。",self.lookup_line);
        Some(SharedGuard {
            groups,
            opening,
            lead,
            guide,
            excluded: vec![
                format!("第{line}行"),
                self.left.clone(),
                self.negated.clone(),
                "第一关".into(),
                "第一次短路".into(),
            ],
        })
    }

    pub(in crate::code2book) fn check_recall(
        &self,
        condition: Option<&str>,
        exit: Option<usize>,
        paths: Option<&[(Option<bool>, Option<bool>)]>,
    ) -> Value {
        let expected = format!("{} && !{}", self.left, self.negated);
        let expression = condition.unwrap_or_default().trim().trim_matches('`');
        let mut why = String::new();
        // Compare both the branch outcome and whether the RHS was reached.
        // Never run reader code. Unsupported expressions need manual review.
        static EXPR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"^(!?)\s*([a-zA-Z_]\w*\(\))\s*(&&|\|\|)\s*(!?)\s*([a-zA-Z_]\w*\(\))$",
            )
            .unwrap()
        });
        let logic = EXPR.captures(expression).map(|cap| {
            if cap[2] != self.left || cap[5] != self.negated {
                why = "调用对象或顺序与源码不符".into();
                return false;
            }
            for a in [false, true] {
                for b in [false, true] {
                    let left = a ^ (&cap[1] == "!");
                    let reached = left == (&cap[3] == "&&");
                    let result = if reached { b ^ (&cap[4] == "!") } else { left };
                    let source = self.evaluate(a, b, Equal, false);
                    let returns = source.exit == Some(self.first_exit);
                    if reached != source.right.is_some() || result != returns {
                        let action = |ran, ret| {
                            format!(
                                "{}右侧，{}",
                                if ran { "执行" } else { "跳过" },
                                if ret { "提前返回" } else { "继续" }
                            )
                        };
                        why = format!(
                            "假设 {} 返回 {a}，{} 若调用则返回 {b}。复述会{}，源码会{}。",
                            self.left,
                            self.negated,
                            action(reached, result),
                            action(source.right.is_some(), returns)
                        );
                        return false;
                    }
                }
            }
            true
        });
        let traces: BTreeSet<_> = self
            .cases()
            .filter(|c| c.exit != Some(self.first_exit))
            .map(|c| (Some(c.left), c.right))
            .collect();
        let fmt = |rows: &[(Option<bool>, Option<bool>)]| {
            let flag = |x| match x {
                Some(true) => "真",
                Some(false) => "假",
                None => "未调用",
            };
            rows.iter()
                .map(|&(a, b)| format!("{} / {}", flag(a), flag(b)))
                .collect::<Vec<_>>()
                .join("、")
        };
        let row = |title: &str, actual: String, key: String, ok: Option<bool>, note: &str| {
            json!({
                "title":title,"actual":actual,"expected":key,"status":match ok{Some(true)=>"match",Some(false)=>"conflict",None=>"unknown"},"note":note
            })
        };
        json!([
            row("判断条件", expression.into(), expected, logic, &why),
            row(
                "提前返回行",
                exit.map(|n| n.to_string()).unwrap_or_default(),
                self.first_exit.to_string(),
                exit.map(|n| n == self.first_exit),
                ""
            ),
            row(
                "条件为假时的调用结果",
                paths.map(fmt).unwrap_or_default(),
                fmt(&traces.iter().copied().collect::<Vec<_>>()),
                paths.map(|p| p.len() == traces.len()
                    && p.iter().copied().collect::<BTreeSet<_>>() == traces),
                "按函数出现顺序，记录取反前的值。"
            )
        ])
    }

    // Project the known observations onto all traces still possible. In
    // particular, an overall false result does not fix RHS evaluation.
    pub(in crate::code2book) fn reading_probe(&self) -> Vec<(String, &'static str)> {
        let line = self.first_exit - 1;
        let classify = |left: Option<bool>| {
            let mut seen = [false; 2];
            for case in self
                .cases()
                .filter(|c| c.exit != Some(self.first_exit) && left.is_none_or(|v| c.left == v))
            {
                seen[case.right.is_some() as usize] = true;
            }
            match seen {
                [true, false] => "跳过",
                [false, true] => "执行",
                _ => "无法确定",
            }
        };
        [
            (Some(true), format!("{} 返回真", self.left)),
            (None, "没有其他信息".into()),
            (Some(false), format!("{} 返回假", self.left)),
        ]
        .into_iter()
        .map(|(left, given)| {
            (
                format!(
                    "已知第 {line} 行整个条件为假，{given}。{} 是否执行？",
                    self.negated
                ),
                classify(left),
            )
        })
        .collect()
    }

    pub(in crate::code2book) fn contrast(&self) -> String {
        format!("只知道第 {} 行条件为假，无法确定这次是否短路。{} 返回假时，程序跳过 {}。若两者都返回真，右边执行了，取反后仍使整个条件为假。",self.first_exit-1,self.left,self.negated)
    }

    // Reject a direct inference only. A case that also fixes the left
    // operand can legitimately specify whether the right side ran.
    pub(super) fn false_implies_skip(&self, text: &str) -> Option<String> {
        let compact: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '`')
            .collect();
        let line = format!("第{}行", self.first_exit - 1);
        for sentence in compact.split_inclusive(['。', '？', '?', '！', '；']) {
            if sentence.ends_with(['？', '?']) {
                continue;
            }
            let sentence = sentence.trim_start_matches(|c| ('①'..='⑳').contains(&c));
            let Some(rest) = sentence.strip_prefix(&line) else {
                continue;
            };
            let Some(claim) = ["条件为假", "条件同样为假", "整体为假", "整个条件为假"]
                .iter()
                .find_map(|s| rest.strip_prefix(s))
            else {
                continue;
            };
            let claim = claim.trim_start_matches(['，', ',']);
            if [
                "绕过第一次短路",
                "所以一定短路",
                "所以一定没有短路",
                "因此一定短路",
                "因此一定没有短路",
                "说明一定短路",
                "说明没有短路",
                "因此发生了短路",
                "所以发生了短路",
            ]
            .iter()
            .any(|prefix| claim.starts_with(prefix))
            {
                return Some(self.contrast());
            }
        }
        None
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
    fn paired_example_separates_lookup_from_null_test_without_guessing_a_build_limit() {
        let m = material();
        let c = chart(&m).unwrap();
        let input="①ready() 返回 true 且 initialized() 返回 false，在第 44 行返回 slow(n)；②第 43 行条件为假（ready() 为假，或为真且 initialized() 返回 true），取 n=9 且 fetch(false) 返回非 NULL 的指针；③第 43 行条件为假（同上两种之一），取 n=4 且 fetch(false) 返回 NULL。";
        let s = c.paired_example(input).unwrap();
        assert!(
            s.contains("假设 9 超过上限")
                && s.contains("n > MAX || ptr == NULL")
                && s.contains("跳过判空")
        );
        assert!(s.contains("假设 4 不超过上限") && s.contains("才需要检查 ptr == NULL"));
        assert_eq!(s.matches("第 48 行返回 slow(n)").count(), 2);
        assert!(s.contains("两项比较都为假，跳过第 48 行继续执行"));
        for bad in [
            input.replace("n=9", "n=4"),
            input.replace("非 NULL", "NULL"),
            input.replace("③", "④"),
            input.replace("fetch(false)", "other()"),
        ] {
            assert!(c.paired_example(&bad).is_none());
        }
    }

    #[test]
    fn recall_compares_evaluation_not_just_the_return_line() {
        let m = material();
        let c = chart(&m).unwrap();
        let paths = [(Some(true), Some(true)), (Some(false), None)];
        let valid = c.check_recall(Some("ready() && !initialized()"), Some(44), Some(&paths));
        assert!(valid
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["status"] == "match"));
        let wrong = c.check_recall(
            Some("!ready() || !initialized()"),
            Some(43),
            Some(&paths[..1]),
        );
        assert!(wrong
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["status"] == "conflict"));
        assert!(wrong[0]["note"].as_str().unwrap().contains("假设"));
        let unknown = c.check_recall(Some("unknown"), None, None);
        assert!(unknown
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["status"] == "unknown"));
        for bad in [
            vec![paths[0], paths[0]],
            vec![paths[0], (Some(false), Some(false))],
        ] {
            assert_eq!(
                c.check_recall(None, None, Some(&bad))[2]["status"],
                "conflict"
            );
        }
    }

    #[test]
    fn only_a_proven_first_exit_can_supply_the_opening() {
        let m = material();
        let c = chart(&m).unwrap();
        let input="①ready() 返回 true 且 initialized() 返回 false，在第 44 行返回 slow(n)；②第 43 行条件为假（ready() 为假，或为真且 initialized() 返回 true）";
        let fixed = c
            .shared_guard(input)
            .unwrap()
            .assemble("②后续推演。")
            .unwrap();
        assert!(fixed.starts_with("①第 43 行看的是 ready() && !initialized()"));
        assert!(c
            .shared_guard(&input.replace("44", "45"))
            .unwrap()
            .opening
            .is_empty());
    }
    #[test]
    fn disjunctive_groups_keep_both_paths_without_touching_fixed_inputs() {
        let m = material();
        let c = chart(&m).unwrap();
        let plan=c.shared_guard("①ready() 为假②第 43 行条件为假（ready() 为假，或为真且 initialized() 返回 true）③第 43 行条件为假（同上两种之一）").unwrap();
        assert_eq!(plan.groups, vec!['②', '③']);
        assert!(plan
            .assemble("①返回。②本题为 ready() 为假。③取值。")
            .is_err());
        assert!(plan
            .assemble("①返回。②取值。③第 43 行同为假，绕过第一次短路。")
            .is_err());
        let s = plan.assemble("①返回。②超限。③判空。").unwrap();
        assert_eq!(s.matches("两个函数都返回真").count(), 1);
        assert!(s.ends_with("超限。③判空。"));
        assert!(c.shared_guard("①第43行条件为假，ready() 为假。").is_none());
    }
    #[test]
    fn false_conjunction_does_not_determine_rhs_evaluation() {
        let m = material();
        let c = chart(&m).unwrap();
        let probe = c.reading_probe();
        assert_eq!(
            probe.iter().map(|q| q.1).collect::<Vec<_>>(),
            ["执行", "无法确定", "跳过"]
        );
        assert!(probe[1].0.contains("initialized()"));
        for bad in [
            "③第 43 行条件同样为假，绕过第一次短路。",
            "第43行条件为假，所以一定短路。",
            "第43行整个条件为假，因此一定没有短路。",
        ] {
            assert_eq!(guard::conflict(&m, bad), Some(c.contrast()));
        }
        for ok in [
            "第47行条件为假，所以一定短路。",
            "第43行条件为假，所以一定短路？",
            "第43行条件为假，无法确定是否短路。",
            "第43行条件为假，左边为假时一定短路。",
            &c.contrast(),
        ] {
            assert!(guard::conflict(&m, ok).is_none(), "{ok}");
        }
    }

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
