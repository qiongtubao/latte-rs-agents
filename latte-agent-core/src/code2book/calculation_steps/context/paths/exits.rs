//! An exit pair needs a common branch with opposite required outcomes.
//! No path enumeration or assumptions about mutable variables at the exit.
use super::*;

pub(in super::super) type Exits = BTreeMap<usize, Outcomes>;

fn paths(m: &Material) -> Option<&Exits> {
    let guide = m.calculation_steps.first()?;
    if guide.function != m.symbol {
        return None;
    }
    Some(&guide.definition.as_ref()?.exit_paths)
}

fn split(a: &Outcomes, b: &Outcomes) -> Option<usize> {
    a.iter().find_map(|(&guard, &taken)| {
        b.get(&guard)
            .is_some_and(|&other| other != taken)
            .then_some(guard)
    })
}

pub(in super::super) fn excluded(m: &Material, target: usize) -> Option<(String, Value)> {
    let exits = paths(m)?;
    let required = exits.get(&target)?;
    let conflicts: BTreeMap<_, _> = exits
        .range(..target)
        .filter_map(|(&line, other)| split(other, required).map(|guard| (line, guard)))
        .collect();
    if conflicts.is_empty() {
        return None;
    }
    let lines = conflicts
        .keys()
        .map(|n| format!("第 {n} 行"))
        .collect::<Vec<_>>()
        .join("、");
    let mut note = format!("要执行到第 {target} 行，必须先跳过{lines}的提前返回。");
    // A previous exit can be excluded by an outer branch. Only describe
    // tests actually required to be false on the target path.
    let checks = conflicts
        .iter()
        .filter_map(|(&exit, &guard)| {
            if required.get(&guard) != Some(&false)
                || article_contract::locations::overlaps_other_file(m, guard)
            {
                return None;
            }
            let condition = predicate(m, guard, exit)?;
            Some(format!("第 {guard} 行的 {condition}"))
        })
        .collect::<Vec<_>>();
    if checks.len() >= 2
        && checks.len() == conflicts.len()
        && checks.iter().map(String::len).sum::<usize>() <= 240
    {
        note.push_str(&format!("在这条路径上，{} 均不成立。", checks.join("、")));
    }
    note.push_str(&format!("同一次调用中，这些出口与第 {target} 行互斥。"));
    Some((note, json!(conflicts)))
}

// Each recorded outcome is necessary to reach its exit, even if the
// article excerpt contains only that one return. It is not sufficient:
// a matching condition alone never proves that the return is reached.
fn outcome_conflict(m: &Material, exits: &Exits, sentence: &str) -> Option<String> {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"第([0-9]+)行的?(?:if)?(?:取反后?的?)?(?:条件判断|条件|判断)",
            r"(为真|为假|成立|不成立)(?:时|后)?(?:，|,)?",
            r"(?:为何|为什么)?(?:因此|所以)?(?:仍然|仍|就|会|可|可以)?",
            r"(?:沿|从|在|走到|走|执行到|执行|进入|到达|到)",
            r"第([0-9]+)行(?:的)?(?:返回|return\b|return[0-9])"
        ))
        .unwrap()
    });
    for hit in CLAIM.captures_iter(sentence) {
        let (Ok(guard), Ok(exit)) = (hit[1].parse::<usize>(), hit[3].parse::<usize>()) else {
            continue;
        };
        let Some(&required) = exits.get(&exit).and_then(|path| path.get(&guard)) else {
            continue;
        };
        if required == matches!(&hit[2], "为真" | "成立")
            || [guard, exit]
                .iter()
                .any(|&line| article_contract::locations::overlaps_other_file(m, line))
        {
            continue;
        }
        let prefix = &sentence[..hit.get(0)?.start()];
        let suffix = &sentence[hit.get(0)?.end()..];
        if [
            "并非",
            "不是",
            "不能",
            "不应",
            "错误",
            "否定",
            "误以为",
            "是否",
            "能否",
        ]
        .iter()
        .any(|word| prefix.contains(word))
            || ["吗", "么", "不成立", "是错", "的说法", "的判断"]
                .iter()
                .any(|word| suffix.starts_with(word))
        {
            continue;
        }
        let truth = if required { "真" } else { "假" };
        return Some(format!(
            "固定源码 {} 中，到达第 {exit} 行的返回语句要求第 {guard} 行完整条件为{truth}。请核对条件真假与返回行。",
            m.source_path
        ));
    }
    None
}

// Bind only claims about two concrete returns. Separate tests, independent
// data sources and outcomes across different calls are not exit claims.
pub(in super::super) fn conflict(m: &Material, text: &str) -> Option<String> {
    let exits = paths(m)?;
    if exits.is_empty()
        || !text.contains("行")
        || !(text.contains("返回") || text.contains("return"))
    {
        return None;
    }
    static ROW: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"第([0-9]+)行").unwrap());
    static INDEPENDENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:提前返回|返回分支|返回语句|返回路径|返回[a-zA-Z_0-9]+的分支)(?:彼此|相互)独立",
        )
        .unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        let plain = sentence.replace([' ', '\t', '`'], "");
        if let Some(reason) = outcome_conflict(m, exits, &plain) {
            return Some(reason);
        }
        if exits.len() < 2 || !plain.contains("返回") {
            continue;
        }
        let independent = INDEPENDENT.is_match(&plain);
        let simultaneous = plain.contains("同一次调用")
            && ["同时执行", "先后执行", "都执行"]
                .iter()
                .any(|s| plain.contains(s));
        if !(independent || simultaneous)
            || [
                "不能",
                "不会",
                "并非",
                "不可能",
                "不同调用",
                "分别调用",
                "两次调用",
                "不应",
            ]
            .iter()
            .any(|s| plain.contains(s))
        {
            continue;
        }
        let lines: BTreeSet<_> = ROW
            .captures_iter(&plain)
            .filter_map(|c| c[1].parse::<usize>().ok())
            .collect();
        let mut lines = lines.into_iter();
        let (Some(a), Some(b), None) = (lines.next(), lines.next(), lines.next()) else {
            continue;
        };
        if [a, b]
            .iter()
            .any(|&line| article_contract::locations::overlaps_other_file(m, line))
        {
            continue;
        }
        let Some((left, right)) = exits.get(&a).zip(exits.get(&b)) else {
            continue;
        };
        let Some(guard) = split(left, right) else {
            continue;
        };
        let (yes, no) = if left[&guard] { (a, b) } else { (b, a) };
        return Some(format!(
            "第 {yes} 行的返回要求第 {guard} 行条件成立，第 {no} 行的返回要求它不成立。同一次调用中这两个出口互斥。"
        ));
    }
    None
}
