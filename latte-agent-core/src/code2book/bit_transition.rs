//! Cross-check explicit physical transitions against a guarded XOR write.
//! Logical "set", arbitrary binary numbers and unrelated masks are not evidence.
use super::*;
use std::sync::LazyLock;

fn guarded_xor(lines: &[String]) -> bool {
    static XOR: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^([a-zA-Z_]\w*)\s*\^=\s*((?:1[uUlL]*|[A-Za-z_]\w*\(1\))\s*<<\s*[a-zA-Z_0-9() &]+);$",
        )
        .unwrap()
    });
    let Some(expr) = review_calls::paired_predicate(lines) else {
        return false;
    };
    let Some(start) = lines
        .iter()
        .position(|line| line.trim() == format!("assert(!{expr});"))
    else {
        return false;
    };
    lines[start + 1..].windows(5).any(|w| {
        let Some(hit) = XOR.captures(w[2].trim()) else {
            return false;
        };
        let (word, mask) = (&hit[1], &hit[2]);
        let Some(ptr) = w[0]
            .trim()
            .strip_prefix(&format!("{word} = *"))
            .and_then(|s| s.strip_suffix(';'))
        else {
            return false;
        };
        w[4].trim() == format!("assert({expr});")
            && identifier(ptr)
            && w[1].trim() == format!("assert({word} & ({mask}));")
            && w[3].trim() == format!("*{ptr} = {word};")
    })
}

pub(super) fn helper(m: &Material) -> Option<(&str, &str)> {
    let mut found = None;
    for entry in &m.supporting_evidence {
        let s = &entry.source;
        if graph_language(&s.path).ok() != Some("c") || !guarded_xor(&entry.code) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let (getter, _) = review_calls::paired_predicate(&entry.code)?.split_once('(')?;
        found = Some((s.symbol.as_str(), getter));
    }
    found
}

const CONFLICT: &str = "固定源码中，写回前断言掩码选中的位非零，再用相同掩码异或。对于单个位，底层存储位从 1 清为 0，逻辑置位与物理写回方向相反。请核对该处表述。";

pub(super) fn conflict(m: &Material, text: &str) -> Option<&'static str> {
    static REVERSED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"(?:底层(?:存储)?|物理|存储)(?:比特|位)?(?:从|由|是|为|的变化为|方向为|：)?0(?:→|->|变为|翻成|变成|到|置为)1(?:[^0-9]|$)"
    ).unwrap()
    });
    if let Some(reason) = address::conflict(m, text) {
        return Some(reason);
    }
    if m.supporting_evidence.is_empty()
        || !(text.contains("空闲") || (text.contains('0') && text.contains('1')))
    {
        return None;
    }
    let (name, getter) = helper(m)?;
    // The domain meaning comes from the same passage, never from a
    // function name. The assertion after the write requires true.
    if text.contains("空闲") && text.contains("占用") {
        let claims = |symbol: &str, verbs: &[&str], state: &str| {
            text.split(['。', '；', '，', '\n']).any(|clause| {
                let Some((_, tail)) = clause.split_once(symbol) else {
                    return false;
                };
                let tail = normalize(tail);
                crate::learn_cite::contains_word(clause, symbol)
                    && !qualified(clause)
                    && verbs.iter().any(|verb| tail.starts_with(verb))
                    && tail.contains(state)
            })
        };
        if claims(name, &["把", "将"], "为已占用")
            && claims(getter, &["返回", "判断", "检查"], "是否空闲")
        {
            return Some(
                "同一段把写回结果称为已占用，但又把读操作为真解释成空闲。源码断言该读操作写回前为假、写回后为真，请统一两处含义。",
            );
        }
    }
    let reversed = text.split(['。', '；', '\n']).any(|s| {
        let clause = normalize(s);
        REVERSED.is_match(&clause)
            && !qualified(&clause)
            && crate::learn_cite::contains_word(s, name)
    });
    reversed.then_some(CONFLICT)
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '`' | '*'))
        .collect()
}

fn qualified(s: &str) -> bool {
    [
        "不是",
        "并非",
        "不能",
        "不应",
        "错误",
        "误写",
        "不等于",
        "原文",
        "应改为1→0",
        "逻辑方向",
    ]
    .iter()
    .any(|v| s.contains(v))
}

pub(crate) fn review_conflict(material: &str, response: &str) -> Option<&'static str> {
    let m: Material = decode(material).ok()?;
    let (name, _) = helper(&m)?;
    // A reviewer can quote bad prose. Only challenge an inference that
    // names the verified writer and attributes the transition to it.
    response
        .split(['。', '；', '\n'])
        .any(|line| {
            let s = normalize(line);
            crate::learn_cite::contains_word(line, name)
                && !qualified(&s)
                && (conflict(&m, line).is_some()
                    || (s.contains("^=") && (s.contains("方向为0→1") || s.contains("方向为0->1"))))
        })
        .then_some(CONFLICT)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Material {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.supporting_evidence.push(SupportingEvidence {
            source: Source {
                path: "map.h".into(),
                symbol: "reserve".into(),
                start: 20,
                end: 25,
                definition: None,
            },
            code: [
                "assert(!used(map, i));",
                "g = *gp;",
                "assert(g & (ZU(1) << (i & MASK)));",
                "g ^= ZU(1) << (i & MASK);",
                "*gp = g;",
                "assert(used(map, i));",
            ]
            .map(str::to_string)
            .to_vec(),
        });
        m
    }
    #[test]
    fn only_a_matching_mask_and_writeback_can_challenge_review() {
        let mut m = fixture();
        let feedback = "证据：`reserve` 断言链（前底层 1、后底层 0）与 `g ^= ZU(1) << ...` 给出方向为 0→1；全文应保持一致。";
        let challenged = |m: &Material, s: &str| review_conflict(&compact(m).unwrap(), s).is_some();
        assert!(challenged(&m, feedback));
        assert!(!challenged(&m, &feedback.replace("0→1", "1→0")));
        assert!(!challenged(&m, &format!("原文：{feedback}")));
        assert!(!challenged(
            &m,
            &feedback.replace("reserve", "reserve_other")
        ));
        assert!(conflict(&m, "reserve 的底层存储位从 0 变为 1").is_some());
        assert!(conflict(&m, "reserve 的逻辑位从 0 变为 1").is_none());
        assert!(conflict(&m, "reserve 的底层位不是 0→1").is_none());
        assert!(conflict(&m, "restore 的底层位从 0 变为 1").is_none());
        let wrong = "reserve 把指定位标为已占用；used 返回该位是否空闲（底层位为 0 时返回 true）。";
        assert!(conflict(&m, wrong).is_some());
        assert!(conflict(&m, &wrong.replace("是否空闲", "是否已占用")).is_none());
        assert!(conflict(&m, &wrong.replace("used", "other")).is_none());
        assert!(conflict(&m, &wrong.replace("标为已占用", "标为空闲")).is_none());
        for i in [0, 1, 2, 3, 4, 5] {
            let old = std::mem::take(&mut m.supporting_evidence[0].code[i]);
            assert!(!challenged(&m, feedback));
            m.supporting_evidence[0].code[i] = old;
        }
        m.supporting_evidence.push(m.supporting_evidence[0].clone());
        assert!(!challenged(&m, feedback));
    }
}
