use super::*;

struct SiteClaim {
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
fn site_claim(m: &Material, text: &str, verified: bool) -> Option<SiteClaim> {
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
            || (count == lines.len()) != verified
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
        return Some(SiteClaim {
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
    let SiteClaim {
        name,
        lines,
        actual,
        count,
        ..
    } = site_claim(m, text, false)?;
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

pub(super) fn edit(m: &Material, text: &str) -> Option<super::numbers::Edit> {
    let issue = site_claim(m, text, false).filter(|issue| issue.simple)?;
    Some(super::numbers::Edit::new(
        text,
        issue.range,
        issue.actual,
        true,
    ))
}

// A wording-only edit cannot silently remove a previously checked fact.
// Compare the callee and total, not the spelling or position of a numeral.
pub(in crate::code2book) fn verified_counts(m: &Material, text: &str) -> BTreeMap<String, usize> {
    text.split(['。', '；', ';', '\n'])
        .filter_map(|s| site_claim(m, s, true))
        .map(|claim| (claim.name, claim.actual))
        .collect()
}

pub(in crate::code2book) fn check_polish_advice(
    m: &Material,
    before: &str,
    advice: &str,
) -> Result<(), String> {
    check_advisory_sites(m, advice)?;
    let Some((_, replacement)) = advice.rsplit_once("改为") else {
        return Ok(());
    };
    if !replacement.contains('处') || !before.contains('处') {
        return Ok(());
    }
    static COUNT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"([1-9][0-9]{0,3}|[一二两三四五六七八九十])\s*处").unwrap()
    });
    let facts = verified_counts(m, before);
    if !facts.is_empty() {
        for c in COUNT.captures_iter(replacement) {
            let n = if &c[1] == "两" {
                Some(2)
            } else {
                ordinal(&c[1])
            };
            if !facts.values().any(|&v| Some(v) == n) {
                return Err("建议中的数量无法与原文已核实的调用点对应，请人工核对".into());
            }
        }
    }
    Ok(())
}

// An advisory is optional, so keep an inconsistent claim visible for manual
// review. Strip markup only around individual identifiers, never around a
// quoted passage or the wording the reviewer proposes to remove.
fn advisory_count_conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains('处') {
        return None;
    }
    static SYMBOL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"“([a-zA-Z_]\w*)”|「([a-zA-Z_]\w*)」|`([a-zA-Z_]\w*)`|"([a-zA-Z_]\w*)""#,
        )
        .unwrap()
    });
    let (_, body) = text.split_once(['：', ':'])?;
    for sentence in body.split(['。', '；', ';', '\n']) {
        let clause = sentence.split(['，', ',']).next()?.trim();
        if !["本段", "这段代码", "本片段", "主引文"]
            .iter()
            .any(|scope| clause.starts_with(scope))
        {
            continue;
        }
        let plain = SYMBOL.replace_all(clause, "$1$2$3$4");
        if let Some(reason) = conflict(m, &plain) {
            return Some(reason);
        }
    }
    None
}

// Compare complete C tokens. Removing whitespace from raw source would
// also change literals and merge operators such as "+ +" into "++".
pub(super) fn call_tokens(raw: &str) -> Option<Vec<&str>> {
    let source = format!("{raw};");
    let tree = return_facts::parse_c(&source)?;
    let root = tree.root_node();
    let call = root.named_child(0)?.named_child(0)?;
    if root.has_error() || call.kind() != "call_expression" || call.byte_range() != (0..raw.len()) {
        return None;
    }
    let mut tokens = Vec::new();
    let mut cursor = call.walk();
    loop {
        let node = cursor.node();
        if node.kind() != "comment" {
            if !matches!(node.kind(), "string_literal" | "char_literal")
                && cursor.goto_first_child()
            {
                continue;
            }
            tokens.push(&raw[node.byte_range()]);
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(tokens);
            }
        }
    }
}

// An advisory can contain several inline citations. A single unsupported
// location makes the entire suggestion unsuitable for automatic execution.
// Out-of-window citations cannot authorize an edit to the main excerpt.
pub(in crate::code2book) fn check_advisory_sites(m: &Material, text: &str) -> Result<(), String> {
    if let Some(reason) = conditions::conflict(m, text) {
        return Err(reason);
    }
    if let Some(reason) = advisory_count_conflict(m, text) {
        return Err(format!("{reason} 请人工核对建议。"));
    }
    if !text.contains("行")
        || !text.contains('(')
        || graph_language(&m.source_path).ok() != Some("c")
    {
        return Ok(());
    }
    static SITE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"第\s*([0-9]{1,9})(?:\s*[-–—~至]\s*([0-9]{1,9}))?\s*行\s*",
            r"(?:（[^（）\n。]{1,80}）\s*)?(?:的|调用|为|是)?\s*",
            r"`(([a-zA-Z_][a-zA-Z_0-9]*)\s*\([^`\n]*\))`"
        ))
        .unwrap()
    });
    let source = std::cell::OnceCell::new();
    for c in SITE.captures_iter(text) {
        let Ok(start) = c[1].parse::<usize>() else {
            continue;
        };
        let end = c
            .get(2)
            .and_then(|s| s.as_str().parse::<usize>().ok())
            .unwrap_or(start);
        let quoted = &c[3];
        let name = &c[4];
        if start > end || start < m.start_line || end >= m.start_line.saturating_add(m.code.len()) {
            return Err(format!(
                "建议引用的第 {start} 至 {end} 行 {name} 调用不在主引文范围内，请人工核对"
            ));
        }
        // A control header is not a call. Require an actual indexed
        // header before accepting it through the inline citation path.
        if matches!(name, "if" | "while" | "switch") {
            if start == end && conditions::confirmed(m, start, name, quoted) {
                continue;
            }
            return Err(format!("无法确认第 {start} 行的 {name} 条件，请人工核对"));
        }
        let calls = &m.identifiers.get_or_init(|| Index::build(m)).calls.direct;
        let raw = source.get_or_init(|| m.code.join("\n"));
        let expected = std::cell::OnceCell::new();
        if !calls.iter().any(|call| {
            if call.name != name || !(start..=end).contains(call.span.start()) {
                return false;
            }
            let Some(actual) = raw.get(call.bytes.clone()) else {
                return false;
            };
            actual == quoted
                || expected
                    .get_or_init(|| call_tokens(quoted))
                    .as_ref()
                    .is_some_and(|tokens| call_tokens(actual).as_ref() == Some(tokens))
        }) {
            return Err(format!(
                "无法在主引文 {} 第 {start} 至 {end} 行确认 {name} 调用及实参，请人工核对建议",
                m.source_path
            ));
        }
    }
    Ok(())
}
