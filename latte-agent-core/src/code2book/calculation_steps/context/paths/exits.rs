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

// Bind only claims about two concrete returns. Separate tests, independent
// data sources and outcomes across different calls are not exit claims.
pub(in super::super) fn conflict(m: &Material, text: &str) -> Option<String> {
    let exits = paths(m)?;
    if exits.len() < 2 || !text.contains("返回") {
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
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) || !sentence.contains("返回")
        {
            continue;
        }
        let plain = sentence.replace([' ', '\t', '`'], "");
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
        return Some(format!("第 {yes} 行的返回要求第 {guard} 行条件成立，第 {no} 行的返回要求它不成立。同一次调用中这两个出口互斥。"));
    }
    None
}
