use super::*;

struct Mismatch {
    range: std::ops::Range<usize>,
    name: String,
    lines: Vec<usize>,
    actual: usize,
    count: usize,
    simple: bool,
}

// Count written sites, never dynamic invocations. An excerpt can start or
// end inside a statement. Require every lexical occurrence of the name to
// be accounted for by a complete direct call before claiming an exact total.
fn mismatch(m: &Material, text: &str) -> Option<Mismatch> {
    if !text.contains('处') {
        return None;
    }
    static COUNT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:(?:本段代码|本段|这段代码|本片段|主引文)(?:中|里)?(?:所列的|共计|共有|有|共)?\s*)?",
            r"([1-9][0-9]{0,3}|[一二两三四五六七八九十])\s*处\s*",
            r"([a-zA-Z_][a-zA-Z_0-9]*)(.*)$"
        )).unwrap()
    });
    static REVERSE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:本段代码|本段|这段代码|本片段|主引文)(?:中|里)?\s*",
            r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:的)?(?:直接)?调用(?:共计|共有|有|共)\s*",
            r"([1-9][0-9]{0,3}|[一二两三四五六七八九十])\s*处(?:[，,].*)?$"
        ))
        .unwrap()
    });
    let mut offset = 0;
    for part in text.split_inclusive(['。', '；', ';', '\n']) {
        let start = offset + part.len() - part.trim_start().len();
        offset += part.len();
        let sentence = part.trim_end_matches(['。', '；', ';', '\n']).trim();
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"', '‘', '’'])
            || [
                "假设",
                "可能",
                "并非",
                "并不",
                "不是",
                "是否",
                "举例",
                "例如",
                "至少",
                "至多",
                "其他函数",
                "整个函数",
                "别处",
                "文件",
                "上游",
                "下游",
                "跨函数",
            ]
            .iter()
            .any(|s| sentence.contains(s))
        {
            continue;
        }
        // Keep offsets into the original UTF-8 string for both word orders.
        let (number, name, tail, total) = if let Some(c) = REVERSE.captures(sentence) {
            let number = c.get(2)?;
            (number, c.get(1)?.as_str(), "", true)
        } else if let Some(c) = COUNT.captures(sentence) {
            let number = c.get(1)?;
            let total = sentence[..number.start()].contains(['共', '有']);
            (
                number,
                c.get(2)?.as_str(),
                c.get(3)?.as_str().trim_start(),
                total,
            )
        } else {
            continue;
        };
        if !tail.is_empty()
            && !["调用", "在", "都", "均", "分别", "会", "若", "用于", "宏"]
                .iter()
                .any(|s| tail.starts_with(s))
        {
            continue;
        }
        let count = if number.as_str() == "两" {
            2
        } else {
            ordinal(number.as_str())?
        };
        let calls = &m.identifiers.get_or_init(|| Index::build(m)).calls.direct;
        let mut lines: Vec<_> = calls
            .iter()
            .filter(|call| call.name == name)
            .map(|call| *call.span.start())
            .collect();
        // Bare references can designate a subset. Only an explicit total
        // for the excerpt may undercount the observed sites.
        if lines.is_empty()
            || count == lines.len()
            || (count < lines.len() && !total)
            || m.code
                .iter()
                .flat_map(|s| tokens(s))
                .filter(|&s| s == name)
                .count()
                != lines.len()
        {
            continue;
        }
        lines.sort_unstable();
        let actual = lines.len();
        lines.dedup();
        // Bare counts may refer to another excerpt. Only patch them when
        // the surrounding prose also cites one of this excerpt's call sites.
        let local = number.start() != 0
            || lines.iter().any(|line| {
                text.contains(&format!("第 {line} 行")) || text.contains(&format!("第{line}行"))
            });
        let simple = local
            && !sentence.contains(['、', '：', ':', '（', '(', '第'])
            && !["分别", "依次", "其中", "前者", "后者", "各自"]
                .iter()
                .any(|w| sentence.contains(w))
            && (actual > 1 || !sentence.contains(['都', '均', '各']));
        return Some(Mismatch {
            range: start + number.start()..start + number.end(),
            name: name.to_owned(),
            lines,
            actual,
            count,
            simple,
        });
    }
    None
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    let Mismatch {
        name,
        lines,
        actual,
        count,
        ..
    } = mismatch(m, text)?;
    let rows = lines
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join("、");
    Some(format!(
        "{} 主引文中 {name} 的直接调用共 {actual} 处，见第 {rows} 行。请核对所写的 {count} 处，区分源码位置和运行次数。",
        m.source_path
    ))
}

// Never apply a partial fix if another count in this field still conflicts.
// The caller must validate the assembled draft before sending it to review.
pub(in crate::code2book) fn correct_site_count(m: &Material, text: &mut String) -> bool {
    let Some(issue) = mismatch(m, text).filter(|issue| issue.simple) else {
        return false;
    };
    let mut candidate = text.clone();
    let replacement = if !text[issue.range.clone()].is_ascii() && issue.actual <= 10 {
        "零一两三四五六七八九十"
            .chars()
            .nth(issue.actual)
            .unwrap()
            .to_string()
    } else {
        issue.actual.to_string()
    };
    candidate.replace_range(issue.range, &replacement);
    if mismatch(m, &candidate).is_some() {
        return false;
    }
    *text = candidate;
    true
}
