//! Separate reader questions from editorial material in legacy outlines.
//! A checkpoint is a writing aid, never a new task or proof of coverage.
use super::*;

fn asks(s: &str) -> bool {
    [
        "哪",
        "何",
        "怎么",
        "是否",
        "能否",
        "为什么",
        "什么",
        "多少",
        "会不会",
        "吗",
        "怎样",
    ]
    .iter()
    .any(|w| s.contains(w))
}

pub(in crate::code2book) fn analyze(a: &Article) -> Option<Value> {
    let raw = a.question.trim();
    let text = raw.strip_prefix("本篇问答：").unwrap_or(raw);
    // Older outlines can append a procedure containing its own questions.
    let cutoff = ["验证：", "答案：", "参考答案：", "解析："]
        .iter()
        .filter_map(|marker| text.find(marker))
        .filter(|&i| i > 0)
        .min();
    let text = &text[..cutoff.unwrap_or(text.len())];
    let mut questions = Vec::new();
    let mut context = false;
    let mut end = 0;
    for (i, c) in text.char_indices() {
        if c != '？'
            && !(c == '?'
                && (text[i + 1..].trim().is_empty()
                    || asks(&text[end..i])
                        && !text[i + 1..]
                            .split(['。', '？', '?'])
                            .next()
                            .unwrap_or_default()
                            .contains(':')))
        {
            continue;
        }
        let part = &text[end..i];
        let (prefix, q) = part.rsplit_once('。').unwrap_or(("", part));
        let q = q.trim();
        // Keep explicitly supplied assumptions. Removing them could turn a
        // conditional answer into an unconditional one.
        let (prefix, q) = if ["假设", "设定", "给定", "已知", "如果", "若"]
            .iter()
            .any(|w| prefix.trim().starts_with(w))
        {
            ("", part.trim())
        } else {
            (prefix, q)
        };
        if q.is_empty() {
            continue;
        }
        context |= !prefix.trim().is_empty();
        let q = if !prefix.is_empty() {
            q.strip_prefix("此时，").unwrap_or(q)
        } else {
            q
        };
        questions.push(format!("{q}{c}"));
        end = i + c.len_utf8();
    }
    let tail = cutoff.is_some() || (!text[end..].trim().is_empty() && end > 0);
    let mut checkpoints = Vec::new();
    for q in &questions {
        let clauses: Vec<_> = q
            .trim_end_matches(['？', '?'])
            .split('；')
            .map(str::trim)
            .collect();
        if clauses.len() > 1 && clauses.iter().all(|s| asks(s)) {
            checkpoints.extend(clauses.into_iter().map(|s| format!("{s}？")));
        } else {
            checkpoints.push(q.clone());
        }
    }
    let mut reasons = Vec::new();
    if context {
        reasons.push("提问前混有背景陈述");
    }
    if tail {
        reasons.push("问号后还有说明，可能提前给出答案");
    }
    if checkpoints.len() > 1 {
        reasons.push("含多个可分别作答的问题");
    }
    if text.chars().count() > 180 {
        reasons.push("问题超过 180 字，建议压缩");
    }

    let mut question = if questions.is_empty() {
        text.trim().to_owned()
    } else {
        questions.join("")
    };
    // Multiple explicit source ranges are independent checks of the same
    // outcome. Only use ranges inside the citation, never numbers in the answer.
    let mut main = checkpoints
        .first()
        .cloned()
        .unwrap_or_else(|| question.clone());
    let mut citations = Vec::new();
    if checkpoints.len() == 1 {
        static RANGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"([0-9]+)\s*[-–—至]\s*([0-9]+)\s*行").unwrap()
        });
        let mut ranges = Vec::new();
        for m in RANGE.captures_iter(&question) {
            let (Ok(lo), Ok(hi)) = (m[1].parse::<usize>(), m[2].parse::<usize>()) else {
                continue;
            };
            if lo >= a.source.start && lo <= hi && hi <= a.source.end && !ranges.contains(&(lo, hi))
            {
                ranges.push((lo, hi));
            }
        }
        if ranges.len() > 1 {
            reasons.push("需分别核对多段源码的执行前提");
            let assertions = question.contains("断言") && question.contains("前提");
            // Match the two subjects, including optional spaces around the
            // conjunction. Keep the actual predicate instead of guessing it.
            static PAIR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"^[0-9]+\s*[-–—至]\s*[0-9]+\s*行\s*断言\s*[与和及]\s*[0-9]+\s*[-–—至]\s*[0-9]+\s*行\s*断言").unwrap()
            });
            if assertions && ranges.len() == 2 && PAIR.is_match(&question) {
                main = "哪些检查会执行，执行时又凭什么判断它们能通过？".into();
                question = PAIR.replace(&question, "前后两组断言").into_owned();
            }
            citations = ranges.clone();
            checkpoints = ranges
                .into_iter()
                .map(|(lo, hi)| {
                    if assertions {
                        format!("第 {lo}–{hi} 行在什么条件下执行？再说明断言成立需要哪些前提。")
                    } else {
                        format!("第 {lo}–{hi} 行在什么条件下执行？核对这里能推出的结论。")
                    }
                })
                .collect();
        }
    }
    if reasons.is_empty() || question.is_empty() {
        return None;
    }
    if let Some(reader) = &a.reader {
        main = reader.goal.clone();
    }
    Some(
        json!({"main":main,"question":question,"checks":checkpoints,"reasons":reasons,"ranges":citations}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scope(question: &str) -> Option<Value> {
        let a: Article =
            serde_json::from_value(json!({"key":"a","title":"判断","question":question,
            "source":{"path":"a.c","symbol":"f","start":10,"end":30}}))
            .unwrap();
        analyze(&a)
    }
    #[test]
    fn separates_notes_and_bounds_source_checks() {
        let s =
            scope("本篇问答：背景。11–12 行与 23-25 行分别检查什么？答案在 26–27 行。").unwrap();
        assert_eq!(s["main"], "11–12 行与 23-25 行分别检查什么？");
        assert_eq!(s["checks"].as_array().unwrap().len(), 2);
        assert!(!s.to_string().contains("26–27"));
        assert!(!s.to_string().contains("背景。"));
        let a = scope("11–12 行断言与 23–25 行断言各在什么前提下成立？").unwrap();
        assert_eq!(a["question"], "前后两组断言各在什么前提下成立？");
        assert!(a["checks"][0].as_str().unwrap().contains("11–12"));
        assert!(a["checks"][0].as_str().unwrap().contains("断言成立"));
        assert_eq!(
            scope("11–12 行与 40–42 行检查什么？附注。").unwrap()["checks"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn keeps_shared_conditions_and_distinct_questions() {
        assert!(scope("若 x 为真；否则走哪条分支？").is_none());
        assert!(scope("x ? a : b 返回什么？").is_none());
        assert_eq!(
            scope("函数返回多少；再次调用时返回结果是否变化？").unwrap()["checks"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            scope("假设未初始化。如何返回？答案：直接返回。").unwrap()["question"],
            "假设未初始化。如何返回？"
        );
        assert_eq!(
            scope("何时返回?验证：执行后是否成功？").unwrap()["question"],
            "何时返回?"
        );
        assert_eq!(
            scope("何时返回?这里是答案。").unwrap()["question"],
            "何时返回?"
        );
        let s = scope("何时返回；否则会做什么？为什么？").unwrap();
        assert_eq!(
            s["checks"],
            json!(["何时返回？", "否则会做什么？", "为什么？"])
        );
        assert_eq!(s["main"], "何时返回？");
    }
}
