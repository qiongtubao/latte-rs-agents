//! Bind a literal call in a line annotation to the pinned C syntax.
//! A matching argument list is local to one line, not a global alias.
use super::*;

#[derive(Debug, Default)]
pub(super) struct ByLine {
    single: BTreeMap<usize, BTreeMap<String, BTreeSet<String>>>,
    direct: Vec<DirectCall>,
    headers: BTreeMap<usize, Vec<conditions::Header>>,
}

#[derive(Debug)]
struct DirectCall {
    bytes: std::ops::Range<usize>,
    span: std::ops::RangeInclusive<usize>,
    name: String,
    arguments: Vec<Option<String>>,
}

impl ByLine {
    pub(super) fn record(&mut self, node: tree_sitter::Node<'_>, raw: &str, start: usize) {
        let (Some(name), Some(args)) = (
            node.child_by_field_name("function"),
            node.child_by_field_name("arguments"),
        ) else {
            return;
        };
        if name.kind() != "identifier" || node.has_error() {
            return;
        }
        let line = start.saturating_add(name.start_position().row);
        let end = start.saturating_add(node.end_position().row);
        let mut cursor = args.walk();
        let arguments = args
            .named_children(&mut cursor)
            .filter(|child| !child.is_extra())
            .map(|child| operand(child, raw))
            .collect();
        self.direct.push(DirectCall {
            bytes: node.byte_range(),
            span: line..=end,
            name: raw[name.byte_range()].to_owned(),
            arguments,
        });
        if line != end {
            return;
        }
        let key = raw[args.byte_range()]
            .split_ascii_whitespace()
            .collect::<String>();
        self.single
            .entry(line)
            .or_default()
            .entry(key)
            .or_default()
            .insert(raw[name.byte_range()].to_owned());
    }
}

// Retain syntax only. Nested calls and expressions still occupy their slot,
// but do not establish an identity, type, or runtime value.
fn operand(node: tree_sitter::Node<'_>, raw: &str) -> Option<String> {
    match node.kind() {
        "identifier" | "true" | "false" => Some(raw[node.byte_range()].into()),
        "pointer_expression" if &raw[node.child_by_field_name("operator")?.byte_range()] == "&" => {
            let id = node.child_by_field_name("argument")?;
            (id.kind() == "identifier").then(|| format!("&{}", &raw[id.byte_range()]))
        }
        _ => None,
    }
}

fn ordinal(text: &str) -> Option<usize> {
    text.parse().ok().or_else(|| {
        "一二三四五六七八九十"
            .chars()
            .position(|ch| text == ch.to_string())
            .map(|i| i + 1)
    })
}

// A shortened subject must also be an actual input at this exact
// call site. A name prefix alone cannot establish participation.
pub(in crate::code2book) fn has_input(
    m: &Material,
    callee: &str,
    line: usize,
    subject: &str,
) -> bool {
    let calls = &m.identifiers.get_or_init(|| Index::build(m)).calls.direct;
    let mut matching = calls
        .iter()
        .filter(|c| c.name == callee && *c.span.start() == line);
    matching
        .next()
        .is_some_and(|c| c.unique_position(subject).is_some())
        && matching.next().is_none()
}

impl DirectCall {
    fn unique_position(&self, value: &str) -> Option<usize> {
        let mut positions = self
            .arguments
            .iter()
            .enumerate()
            .filter(|(_, arg)| arg.as_deref() == Some(value));
        let (index, _) = positions.next()?;
        positions.next().is_none().then_some(index + 1)
    }
}

// An abbreviated function label needs both an unambiguous component suffix
// and independent evidence in its definition. Do not infer aliases from a
// single word or rename a real identifier from another cited snippet.
pub(super) fn callee_key(m: &Material, key: &str, meaning: &str) -> Option<String> {
    if !identifier(key)
        || key.split('_').filter(|s| !s.is_empty()).count() < 2
        || !meaning.contains("函数")
        || key == m.symbol
    {
        return None;
    }
    let index = m.identifiers.get_or_init(|| Index::build(m));
    let suffix = format!("_{key}");
    if index.names.contains_key(key)
        || index.known.contains(key)
        || m.local_call_context
            .iter()
            .filter_map(|e| e["definition"]["source"]["symbol"].as_str())
            .any(|name| name == key || (name.ends_with(&suffix) && !index.names.contains_key(name)))
    {
        return None;
    }
    let mut matching = index
        .calls
        .direct
        .iter()
        .filter(|c| c.name.ends_with(&suffix));
    let call = matching.next()?;
    if matching.next().is_some()
        || !identifier(&call.name)
        || index
            .names
            .keys()
            .chain(index.known.iter())
            .any(|name| name != &call.name && name.ends_with(&suffix))
    {
        return None;
    }
    let plain = meaning.replace([' ', '`'], "");
    let explicit = crate::learn_cite::contains_word(meaning, &call.name)
        || plain.contains(&format!("第{}行调用", call.span.start()));
    let output = call
        .arguments
        .iter()
        .flatten()
        .filter_map(|s| s.strip_prefix('&'))
        .any(|id| {
            crate::learn_cite::contains_word(meaning, id)
                || (plain.contains("指针")
                    && plain.contains("写回")
                    && calculation_steps::context::verified_output(
                        m,
                        &call.name,
                        *call.span.start(),
                    ) == Some(id))
        });
    (explicit || output).then(|| call.name.clone())
}

fn output_conflict(m: &Material, call: &DirectCall, sentence: &str) -> Option<String> {
    static SET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:把|将)\s*第\s*([1-9][0-9]*|[一二三四五六七八九十])\s*个实参\s*([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:置真|置假|设为|置为|写成)"
        ).unwrap()
    });
    for c in SET.captures_iter(sentence) {
        let pos = ordinal(&c[1])?;
        let name = &c[2];
        if call
            .arguments
            .get(pos - 1)
            .and_then(Option::as_deref)
            .and_then(|v| v.strip_prefix('&'))
            == Some(name)
        {
            return Some(format!("{} 第 {} 行调用 {} 时，第 {pos} 个实参是 &{name}。写回的是它指向的变量 {name}，请区分地址和变量。",m.source_path,call.span.start(),call.name));
        }
    }
    None
}

mod conditions;
pub(in crate::code2book) use conditions::restore_headers;
mod numbers;
mod site_counts;
pub(in crate::code2book) use numbers::{correct_call_number, line_conflict};
pub(in crate::code2book) use site_counts::{check_polish_advice, verified_counts};
#[cfg(test)]
use site_counts::check_advisory_sites;

// Bind a positive assertion to a unique invocation. A note can disambiguate
// repeated calls by its own line. Only a glossary key can imply the callee.
pub(in crate::code2book) fn position_conflict(
    m: &Material,
    term: Option<&str>,
    line: Option<usize>,
    text: &str,
) -> Option<String> {
    conditions::conflict(m, text)
        .or_else(|| site_counts::conflict(m, text))
        .or_else(|| argument_issue(m, term, line, text).map(|issue| issue.reason))
}

fn argument_issue(
    m: &Material,
    term: Option<&str>,
    line: Option<usize>,
    text: &str,
) -> Option<numbers::Issue> {
    if !text.contains('第') || !(text.contains("实参") || text.contains("参数")) {
        return None;
    }
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:第\s*([1-9][0-9]*)\s*行\s*)?(?:调用\s*)?",
            r"(?:([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:的\s*)?)?",
            r"第\s*([1-9][0-9]*|[一二三四五六七八九十])\s*个(?:实参\s*(?:是|为|传入)|参数\s*传入)\s*",
            r"(&\s*)?([a-zA-Z_][a-zA-Z_0-9]*)\s*(的地址)?$"
        ))
        .unwrap()
    });
    static REVERSE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(&?\s*[a-zA-Z_][a-zA-Z_0-9]*\s*(?:的地址)?)\s*(?:是|为)\s*",
            r"([a-zA-Z_][a-zA-Z_0-9]*\s*的\s*第\s*(?:[1-9][0-9]*|[一二三四五六七八九十])\s*个实参)$"
        ))
        .unwrap()
    });
    // Join only an explicit call-site introduction immediately followed by
    // an ordinal. Do not borrow the nearest symbol from unrelated prose.
    static SITE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^((?:第\s*[1-9][0-9]*\s*行\s*)?调用\s*[a-zA-Z_][a-zA-Z_0-9]*)\s*[，,]\s*第",
        )
        .unwrap()
    });
    let calls = &m.identifiers.get_or_init(|| Index::build(m)).calls.direct;
    // A replacement may target an older abbreviated key. Resolve it for
    // validation only; a scoped edit cannot change the dictionary key.
    let canonical = term.and_then(|key| callee_key(m, key, text));
    let term = canonical.as_deref().or(term);
    let mut scoped = calls.iter().filter(|c| Some(c.name.as_str()) == term);
    let owner = scoped.next().filter(|_| scoped.next().is_none());
    let mut offset = 0;
    for part in text.split_inclusive(['。', '；', ';', '\n']) {
        let start = offset + part.len() - part.trim_start().len();
        offset += part.len();
        let sentence = part.trim_end_matches(['。', '；', ';', '\n']);
        if sentence.contains(['？', '?', '「', '」', '“', '”', '"'])
            || ["假设", "如果", "若", "并非", "不是", "误写", "错误"]
                .iter()
                .any(|w| sentence.contains(w))
        {
            continue;
        }
        let plain = sentence.replace('`', "");
        if let Some(call) = owner {
            if !["不能", "不应", "没有", "避免", "不可", "不要"]
                .iter()
                .any(|w| plain.contains(w))
            {
                if let Some(error) = output_conflict(m, call, &plain) {
                    return Some(numbers::Issue::report(error));
                }
            }
        }
        let joined = SITE.replace(plain.trim(), "${1} 的第");
        for (index, clause) in joined.split(['，', ',']).enumerate() {
            let normalized = REVERSE.replace(clause.trim(), "${2}是${1}");
            let Some(c) = CLAIM.captures(&normalized) else {
                continue;
            };
            let implicit = term.filter(|_| index == 0);
            let Some(name) = c.get(2).map(|v| v.as_str()).or(implicit) else {
                continue;
            };
            let mut candidates = calls.iter().filter(|call| {
                call.name == name
                    && line.is_none_or(|n| call.span.contains(&n))
                    && c.get(1).is_none_or(|n| {
                        n.as_str().parse::<usize>().ok() == Some(*call.span.start())
                    })
            });
            let Some(call) = candidates.next() else {
                continue;
            };
            if candidates.next().is_some() || (c.get(4).is_some() && c.get(6).is_some()) {
                continue;
            }
            let value = if c.get(4).is_some() || c.get(6).is_some() {
                format!("&{}", &c[5])
            } else {
                c[5].into()
            };
            // Compare syntax only for the same identifier at the claimed
            // position. An unrelated operand is not a proven address error.
            if let Some(pos) = ordinal(&c[3]) {
                if let Some(Some(arg)) = call.arguments.get(pos - 1) {
                    if arg.strip_prefix('&') == Some(value.as_str())
                        || value.strip_prefix('&') == Some(arg.as_str())
                    {
                        return Some(numbers::Issue::report(format!("{} 第 {} 行调用 {name} 的第 {pos} 个实参为 {arg}，请按源码区分变量和地址。",m.source_path,call.span.start())));
                    }
                }
            }
            let Some(actual) = call.unique_position(&value) else {
                continue;
            };
            if ordinal(&c[3]).is_some_and(|pos| pos != actual) {
                let reason = format!(
                    "{} 第 {} 行调用 {name} 时，{value} 是第 {actual} 个实参，非第 {} 个。",
                    m.source_path,
                    call.span.start(),
                    &c[3]
                );
                let edit = if c.get(2).is_some()
                    && !article_contract::locations::overlaps_other_file(m, *call.span.start())
                    && !m.supporting_evidence.iter().any(|e| e.code.iter().any(|s| words(s).any(|w| w == name)))
                {
                    numbers::ordinal_edit(sentence.trim(), start, &c[3], actual, &joined)
                } else {
                    None
                };
                return Some(numbers::Issue { reason, edit });
            }
        }
    }
    None
}

// Only check assertions about literal arguments. A variable may evaluate
// to true at runtime; its value cannot be inferred from its position.
fn literal_position(call: &DirectCall, note: &str) -> Option<String> {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"第([1-9][0-9]*|[一二三四五六七八九十])个实参(?:是|为|传入)(?:注释(?:标明|标注)的)?(true|false)(?:[，。；,;.]|$)").unwrap()
    });
    if !note.contains("实参") || !words(note).any(|word| word == call.name) {
        return None;
    }
    let text: String = note.split_whitespace().collect();
    for claim in CLAIM.captures_iter(&text) {
        let before = &text[..claim.get(0)?.start()];
        if ["如果", "假设", "若", "当", "并非", "不是", "误写", "错误"]
            .iter()
            .any(|key| before.contains(key))
        {
            continue;
        }
        let pos = ordinal(&claim[1])?;
        let value = &claim[2];
        let Some(actual) = call.unique_position(value) else {
            continue;
        };
        if pos != actual {
            return Some(format!(
                "{} 第 {} 至 {} 行调用的字面量 {value} 是第 {} 个实参，非第 {pos} 个。",
                call.name,
                call.span.start(),
                call.span.end(),
                actual
            ));
        }
    }
    None
}

// A continuation may name its enclosing call without repeating arguments.
// Require a unique syntax span and a long exact compound suffix. Never infer
// a replacement for another known API, a qualified member or a numbered variant.
fn multiline_conflict(m: &Material, index: &Index, line: usize, note: &str) -> Option<String> {
    let mut spans = index
        .calls
        .direct
        .iter()
        .filter(|call| call.span.start() != call.span.end() && call.span.contains(&line));
    let call = spans.next()?;
    if spans.next().is_some() {
        return None;
    }
    if let Some(reason) = literal_position(call, note) {
        return Some(reason);
    }
    let (span, actual) = (&call.span, &call.name);
    let (prefix, tail) = actual.split_once('_')?;
    if prefix.len() < 4
        || tail.len() < 8
        || !tail.contains('_')
        || !actual.bytes().all(|c| c.is_ascii_alphabetic() || c == b'_')
    {
        return None;
    }
    for token in words(note) {
        let Some((head, rest)) = token.split_once('_') else {
            continue;
        };
        if rest != tail
            || head.len() < 4
            || !head.bytes().all(|c| c.is_ascii_alphabetic())
            || head.as_bytes()[0] != prefix.as_bytes()[0]
            || !one_edit(head.as_bytes(), prefix.as_bytes())
            || token == m.symbol
            || index.names.contains_key(token)
            || index.known.contains(token)
            || m.callers.iter().any(|c| c.source.symbol == token)
            || m.calculation_steps
                .iter()
                .any(|g| g.caller().is_some_and(|(caller, _)| caller == token))
            || note.match_indices(token).any(|(i, _)| {
                let before = note[..i].trim_end();
                before.ends_with(['.', ':']) || before.ends_with("->")
            })
        {
            continue;
        }
        return Some(format!(
            "讲解中的 {token} 与 {} 第 {} 至 {} 行的跨行调用 {actual} 拼写不符，请核对调用名。",
            m.source_path,
            span.start(),
            span.end()
        ));
    }
    None
}

pub(in crate::code2book) fn note_call_conflict(
    m: &Material,
    line: usize,
    note: &str,
) -> Option<String> {
    if !note.contains('(') && !note.contains('_') && !note.contains("实参") {
        return None;
    }
    let index = m.identifiers.get_or_init(|| Index::build(m));
    if let Some(reason) = multiline_conflict(m, index, line, note) {
        return Some(reason);
    }
    if !note.contains('(') {
        return None;
    }
    let calls = index.calls.single.get(&line)?;
    // Bare words and single-argument examples are too weak. Compare only
    // simple expressions with two operands and preserve the operator.
    static CALL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"([a-zA-Z_][a-zA-Z_0-9]*)[ \t]*(\([ \t]*[a-zA-Z_][a-zA-Z_0-9]*[ \t]*(?:==|!=|<=|>=|<|>|,)[ \t]*[a-zA-Z_0-9]+[ \t]*\))").unwrap()
    });
    for matched in CALL.captures_iter(note) {
        let claim = matched.get(1)?;
        let name = claim.as_str();
        let before = note[..claim.start()].trim_end();
        if name.len() < 5
            || !identifier(name)
            || name == m.symbol
            || index.names.contains_key(name)
            || index.known.contains(name)
            || m.calculation_steps
                .iter()
                .any(|g| g.caller().is_some_and(|(caller, _)| caller == name))
            || m.callers.iter().any(|caller| caller.source.symbol == name)
            || before.ends_with(['.', ':'])
            || before.ends_with("->")
        {
            continue;
        }
        let key = matched[2].split_ascii_whitespace().collect::<String>();
        let Some(names) = calls.get(&key) else {
            continue;
        };
        if names.len() != 1 {
            continue;
        }
        let actual = names.first()?;
        // A non-trivial substitution needs corroboration in the same note.
        // Never replace an unknown helper just because it takes the same args.
        if !one_edit(name.as_bytes(), actual.as_bytes())
            && !(name.as_bytes().get(..2) == actual.as_bytes().get(..2)
                && crate::learn_cite::contains_word(note, actual))
        {
            continue;
        }
        return Some(format!("讲解中的 {name}{key} 与 {} 第 {line} 行不符，该行调用的是 {actual}{key}。请核对调用名。", m.source_path));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material(code: &[&str]) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.code = code.iter().map(|s| s.to_string()).collect();
        m
    }

    #[test]
    fn advisory_citations_require_the_complete_call_not_just_a_matching_callee() {
        let m = material(&[
            "inspect(item,",
            "  /* output */ &ready, read(ctx, 1));",
            "emit(\"a b\"); emit(\"xyz\");",
            "use_value(i + +j);",
        ]);
        for valid in [
            "第 42-43 行 `inspect(item,&ready,read(ctx, 1))`",
            "第 43 行 `read(ctx,1)`",
            "第 44 行 `emit( \"a b\" )`",
            "第 44 行 `emit(\"xyz\")`",
            "第 45 行 `use_value(i+ +j)`",
        ] {
            assert!(check_advisory_sites(&m, valid).is_ok(), "{valid}");
        }
        for wrong in [
            "第 42 行 `inspect(item,ready,read(ctx,1))`",
            "第 42 行 `inspect(item, &ready, read(ctx, 2))`",
            "第 44 行 `emit(\"ab\")`",
            "第 44 行 `emit(\"xyz\"); emit(\"a b\")`",
            "第 45 行 `use_value(i++j)`",
            "第 43 行 `read(ctx,1)`，第 44 行 `emit(\"other\")`",
        ] {
            assert!(check_advisory_sites(&m, wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn conflicting_advisory_totals_are_not_executable() {
        let m = material(&["inspect(a);", "inspect(b);"]);
        for name in ["inspect", "“inspect”", "「inspect」", "`inspect`", "\"inspect\""] {
            let note = format!("explanation：本段有 4 处 {name}，但后面只提到两处。");
            let reason = check_advisory_sites(&m, &note).unwrap_err();
            assert!(reason.contains("42、43"), "{reason}");
            assert!(check_advisory_sites(&m, &note.replace("4 处", "2 处")).is_ok());
        }
        for safe in [
            "recap：原文写的是“三处 inspect”，建议按两处解释。",
            "answer：本段有三处 inspect 吗？",
            "explanation：请删除“本段有 4 处 inspect”。",
        ] {
            assert!(check_advisory_sites(&m, safe).is_ok());
        }
    }

    #[test]
    fn corrections_change_only_the_bound_numeric_token() {
        let m = material(&["fetch2(ctx, slot, &ready);", "release(slot);"]);
        for (old, expected) in [
            (
                "先检查输入。 第 42 行调用 fetch2，第 2 个实参传入 ready 的地址。",
                "先检查输入。 第 42 行调用 fetch2，第 3 个实参传入 ready 的地址。",
            ),
            (
                "&ready 是 fetch2 的第二个实参。",
                "&ready 是 fetch2 的第三个实参。",
            ),
            (
                "fetch2 的第三个实参为 slot。",
                "fetch2 的第二个实参为 slot。",
            ),
            (
                "前文有 42 个对象；第 42 行 release(slot)。",
                "前文有 42 个对象；第 43 行 release(slot)。",
            ),
        ] {
            let mut text = old.to_string();
            assert!(article_contract::prose_error(&m, old).is_some(), "{old}");
            assert!(correct_call_number(&m, &mut text), "{old}");
            assert_eq!(text, expected);
            assert!(!correct_call_number(&m, &mut text));
        }
        for old in [
            "第 42 行 release(slot) 是错误引用。",
            "“第 42 行 release(slot)”是旧稿。",
            "第 42 行 release(slot)。fetch2 的第二个实参是 &ready。",
            "fetch2 的第三个实参是 ready。",
            "fetch2 的第二个实参是 &ready，同时检查变量。",
            "如果 fetch2 的第二个实参为 &ready。",
            "fetch2 的第二个实参是 &ready 吗？",
        ] {
            let mut text = old.to_string();
            assert!(!correct_call_number(&m, &mut text), "{old}");
            assert_eq!(text, old);
        }
        for (code, old) in [
            (
                ["fetch(ctx, slot, slot);", "done();"],
                "fetch 的第一个实参为 slot。",
            ),
            (
                ["fetch(ctx, slot);", "fetch(ctx, slot);"],
                "fetch 的第一个实参为 slot。",
            ),
            (["fetch(ctx);", "fetch(ctx);"], "第 42 行 fetch(ctx)。"),
            (
                ["done();", "log_msg(\"a b\");"],
                "第 42 行 log_msg(\"ab\")。",
            ),
        ] {
            let mut text = old.to_string();
            assert!(!correct_call_number(&material(&code), &mut text), "{old}");
            assert_eq!(text, old);
        }
    }

    #[test]
    fn exact_count_patch_preserves_utf8_offsets_and_declines_ambiguous_edits() {
        let m = material(&["inspect(a);", "inspect(b);"]);
        for (old, expected) in [
            (
                "第 42 行先检查输入。 三处 inspect 在调试时检查。",
                "第 42 行先检查输入。 两处 inspect 在调试时检查。",
            ),
            (
                "前文有 13 个对象；本段中 inspect 的直接调用共 13 处。",
                "前文有 13 个对象；本段中 inspect 的直接调用共 2 处。",
            ),
            (
                "本段代码共有一处 inspect 调用。",
                "本段代码共有两处 inspect 调用。",
            ),
        ] {
            let mut text = old.to_string();
            assert!(correct_call_number(&m, &mut text), "{old}");
            assert_eq!(text, expected);
            assert!(!correct_call_number(&m, &mut text));
        }
        for old in [
            "三处 inspect 在调试时检查。",
            "本段共有三处 inspect 调用，分别位于第 42、43 和 44 行。",
            "本段共有三处 inspect。主引文中 inspect 调用共 5 处。",
            "本段共有三处 inspect 调用吗？",
            "“本段共有三处 inspect”是旧说法。",
        ] {
            let mut text = old.to_string();
            assert!(!correct_call_number(&m, &mut text), "{old}");
            assert_eq!(text, old);
        }
    }

    #[test]
    fn count_written_sites_across_nested_and_multiline_calls_not_executions() {
        let m = material(&[
            "if (flag) {",
            "    inspect(",
            "        next());",
            "}",
            "inspect(item);",
        ]);
        let claim = "三处 inspect 在调试构建中会检查输入。";
        let reason = article_contract::prose_error(&m, claim).unwrap();
        assert!(
            reason.contains("共 2 处") && reason.contains("43、46"),
            "{reason}"
        );
        for bad in [
            "本段代码共有一处 inspect 调用。",
            "主引文中 inspect 的直接调用共三处，分别见下文。",
            "本段 inspect 调用共 1 处。",
            "本段所列的3处 inspect 都做检查。",
        ] {
            assert!(article_contract::prose_error(&m, bad).is_some(), "{bad}");
        }
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.explanation = format!("先核对输入。{claim}最后返回。");
        assert!(sentence::Edit::locate(&m, &draft.explanation, None).is_some());
        draft.terms.insert("检查".into(), claim.into());
        draft.example_reason = claim.into();
        draft.recap = claim.into();
        let fields = article_contract::check_submission(&draft, &m)
            .unwrap_err()
            .into_fields();
        for field in ["explanation", "terms.检查", "example_reason", "recap"] {
            assert!(fields.iter().any(|key| key == field), "{fields:?}");
        }
        for safe in [
            "本段所列的两处 inspect 在调试构建中检查输入。",
            "主引文中 inspect 的直接调用共两处，见第 43 和 46 行。",
            "一处 inspect 调用在条件分支中。",
            "inspect 在循环中执行了三次。",
            "三处 inspect 都检查输入吗？",
            "“三处 inspect”是旧版描述。",
            "整个文件共有三处 inspect。",
            "三处 inspect 分别在不同文件中。",
            "三处 inspect_more 在调试时检查。",
            "三处 inspect 的说法有误。",
        ] {
            assert!(article_contract::prose_error(&m, safe).is_none(), "{safe}");
        }
        let same = material(&["inspect(a); inspect(b);"]);
        assert!(article_contract::prose_error(&same, "本段共有两处 inspect。").is_none());
        for incomplete in [
            "inspect(a); inspect(",
            "inspect(a); obj.inspect(b);",
            "inspect(a); /* inspect(b); */",
            "inspect(a); log(\"inspect(b)\");",
        ] {
            assert!(article_contract::prose_error(&material(&[incomplete]), claim).is_none());
        }
    }

    #[test]
    fn abbreviated_function_terms_need_a_unique_corroborated_call() {
        let m = material(&["ret = pool_fetch_small_hard(slot,", "    &ready);"]);
        let alias = "fetch_small_hard";
        let full = "pool_fetch_small_hard";
        let meaning = "缓存未命中时调用的函数，通过指针参数写回 ready 标志。";
        let original = BTreeMap::from([(alias.to_owned(), meaning.to_owned())]);
        let mut terms = original.clone();
        bind_glossary(&m, &mut terms);
        assert_eq!(terms.get(full).map(String::as_str), Some(meaning));
        assert!(!terms.contains_key(alias));
        for other in [
            material(&["pool_fetch_small_hard(slot,&ready); other_fetch_small_hard(slot,&ok);"]),
            material(&["pool_fetch_small_hard(fetch_small_hard,&ready);"]),
            material(&["pool_fetch_small_hard(slot,ready);"]),
        ] {
            let mut terms = original.clone();
            bind_glossary(&other, &mut terms);
            assert_eq!(terms, original);
        }
        let mut collision = original.clone();
        collision.insert(full.to_owned(), "已有释义".into());
        let before = collision.clone();
        bind_glossary(&m, &mut collision);
        assert_eq!(collision, before);
        let mut concept = BTreeMap::from([(alias.to_owned(), "一种缓存策略".to_owned())]);
        bind_glossary(&m, &mut concept);
        assert!(concept.contains_key(alias));
    }

    #[test]
    fn address_operands_are_not_output_variables() {
        let m = material(&["ret = pool_fetch_small_hard(slot,", "    &ready);"]);
        let full = "pool_fetch_small_hard";
        let bad="先填充缓存箱，再调用内层 fetch 借块；取到则返回块地址并把第 2 个实参 ready 置真，取不到则返回 NULL 并置假";
        let error = position_conflict(&m, Some(full), None, bad).unwrap();
        assert!(error.contains("&ready") && error.contains("第 2 个实参"));
        for text in [
            "pool_fetch_small_hard 的第二个实参为 ready。",
            "pool_fetch_small_hard 的第一个实参为 &slot。",
        ] {
            assert!(article_contract::prose_error(&m, text).is_some(), "{text}");
        }
        for text in [
            "第 2 个实参是 &ready。",
            "将第 2 个实参指向的 ready 置真。",
            "把第 2 个实参 ready 的地址传给下游。",
            "不能把第 2 个实参 ready 置真。",
            "把第 2 个实参 ready 置真吗？",
            "第 2 个实参是 ready 的地址。",
        ] {
            assert!(
                position_conflict(&m, Some(full), None, text).is_none(),
                "{text}"
            );
        }
        assert!(position_conflict(&m, Some("other"), None, bad).is_none());
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.terms.insert(full.into(), bad.into());
        let err = article_contract::check_submission(&draft, &m).unwrap_err();
        assert!(err.into_fields().contains(&format!("terms.{full}")));
        let fix=format!("VERDICT: REJECT\nTARGETS: [\"terms.{full}\"]\nterms.{full}: [FACT]「原文」「依据」建议改为{bad}");
        assert!(article_findings::evidence::repair_conflict(&m, &json!(draft), &fix).is_some());
    }

    #[test]
    fn caller_positions_are_checked_across_text_notes_terms_and_repairs() {
        let m = material(&["out = fetch(pair(x, y), slot,", "  /* result */ &ready);"]);
        let bad = "fetch 的第二个实参为 &ready。";
        for claim in [
            bad,
            "fetch 第 2 个实参传入 ready 的地址。",
            "fetch 的第 2 个参数传入 &ready。",
            "&ready 是 fetch 的第二个实参。",
            "第 42 行调用 fetch 的第 1 个实参是 slot。",
            "第 42 行调用 fetch，第 2 个实参传入 ready 的地址。",
        ] {
            let error = article_contract::prose_error(&m, claim).unwrap();
            assert!(error.contains("fetch") && error.contains("42"), "{error}");
        }
        assert!(article_contract::note_error(&m, 43, bad)
            .unwrap()
            .contains("第 3 个实参"));
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft
            .terms
            .insert("fetch".into(), "第一个实参是 &ready。".into());
        let err = article_contract::check_submission(&draft, &m).unwrap_err();
        assert!(err.into_fields().contains(&"terms.fetch".to_owned()));
        for safe in [
            "fetch 的第三个实参为 &ready。",
            "第 42 行调用 fetch，第 3 个实参传入 ready 的地址。",
            "第 41 行调用 fetch，第 2 个实参传入 ready 的地址。",
            "假设 fetch 的第二个实参为 &ready。",
            "另一个函数 other 的第 2 个实参为 &ready。",
            "fetch 的第二个实参为 &ready 吗？",
            "fetch 的第二个实参为 &ready[index]。",
            "fetch 的第二个实参为 ready。",
            "fetch 的第一个参数是 slot。",
        ] {
            assert!(article_contract::prose_error(&m, safe).is_none(), "{safe}");
        }
    }

    #[test]
    fn argument_identity_needs_a_unique_site_and_operand() {
        let m = material(&["fetch(flag, slot);", "fetch(slot, flag);"]);
        let claim = "fetch 的第 1 个实参是 slot。";
        assert!(article_contract::prose_error(&m, claim).is_none());
        assert!(article_contract::note_error(&m, 42, claim).is_some());
        assert!(article_contract::note_error(&m, 43, claim).is_none());
        assert!(position_conflict(
            &m,
            Some("fetch"),
            Some(42),
            "转交 other，第一个实参为 slot。"
        )
        .is_none());
        let repeated = material(&["fetch(slot, x, slot);"]);
        assert!(article_contract::prose_error(&repeated, "fetch 的第 2 个实参为 slot。").is_none());
    }

    #[test]
    fn literal_positions_ignore_comments_and_nested_commas() {
        let m = material(&["flush(p, pair(a, b), x, size,", "    /* enabled */ true);"]);
        let bad = "flush 的实参分成两行，其中第二个实参是注释标明的 true，表示启用。";
        for text in [bad, "flush 的第 2 个实参为 true。"] {
            let error = article_contract::note_error(&m, 43, text).unwrap();
            assert!(error.contains("第 5 个实参"), "{error}");
        }
        for text in [
            bad.replace("第二", "第五"),
            "假设 flush 的第二个实参为 true。".into(),
            "other 的第二个实参为 true。".into(),
            "flush 的第二个实参为 true 时退出。".into(),
        ] {
            assert!(note_call_conflict(&m, 43, &text).is_none());
        }
        let repeated = material(&["flush(true, p,", "    true);"]);
        assert!(note_call_conflict(&repeated, 43, bad).is_none());
    }

    #[test]
    fn continuation_checks_only_an_unambiguous_enclosing_call() {
        let code = [
            "cache_bin_flush_pending(buf,",
            "    /* enabled */ true);",
            "done();",
        ];
        let m = material(&code);
        let bad = "czache_bin_flush_pending 的最后一个参数为真。";
        let reason = article_contract::note_error(&m, 43, bad).unwrap();
        assert!(
            reason.contains("cache_bin_flush_pending") && reason.contains("42 至 43"),
            "{reason}"
        );
        assert!(note_call_conflict(&m, 44, bad).is_none());
        for ok in [
            "cache_bin_flush_pending",
            "obj.czache_bin_flush_pending",
            "czache_bin_flush_other",
            "cache2_bin_flush_pending",
        ] {
            assert!(note_call_conflict(&m, 43, ok).is_none(), "{ok}");
        }
        for other in [
            vec![code[0], code[1], "czache_bin_flush_pending();"],
            vec!["cache_bin_flush_pending(outer(", "    true));"],
            vec!["/* cache_bin_flush_pending(buf,", "    true); */"],
            vec!["obj->cache_bin_flush_pending(buf,", "    true);"],
        ] {
            assert!(note_call_conflict(&material(&other), 43, bad).is_none());
        }
    }

    #[test]
    fn only_a_unique_direct_call_on_the_claimed_line_is_evidence() {
        let m = material(&["if (unlikely(arena == NULL)) {", "return 0;", "}"]);
        let bad = "当 unused(arena == NULL) 为真时进入该分支（unlikely 是给编译器的分支预测提示）；随后在下一行返回。";
        let reason = article_contract::note_error(&m, 42, bad).unwrap();
        assert!(reason.contains("unused") && reason.contains("unlikely") && reason.contains("42"));
        assert!(article_contract::note_error(&m, 42, &bad.replace("unused", "unlikely")).is_none());
        assert!(note_call_conflict(&m, 43, bad).is_none());
        assert!(note_call_conflict(&m, 42, "调用 unlikley (arena==NULL)").is_some());
        for note in [
            "unused(arena == NULL)",
            "调用 unlikley(arena != NULL)",
            "调用 unlikley(other == NULL)",
            "obj.unlikley(arena == NULL)",
            "unlikley(arena)",
        ] {
            assert!(note_call_conflict(&m, 42, note).is_none(), "{note}");
        }
        for code in [
            "/* unlikely(arena == NULL) */",
            "log_msg(\"unlikely(arena == NULL)\");",
            "if (obj->unlikely(arena == NULL)) {}",
            "if (unlikely(arena == NULL) || check(arena == NULL)) {}",
        ] {
            assert!(
                note_call_conflict(&material(&[code]), 42, bad).is_none(),
                "{code}"
            );
        }
    }

    #[test]
    fn other_cited_symbols_and_languages_cannot_suggest_replacements() {
        let note = "这里调用 merges(a,b)";
        let lines = ["merge(a, b);"];
        let mut m = material(&lines);
        m.source_path = "test.rs".into();
        assert!(note_call_conflict(&m, 42, note).is_none());
        let mut m = material(&lines);
        m.supporting_evidence = serde_json::from_value(json!([{"source":{"path":"other.c","symbol":"merges","start":1,"end":1},"code":["void merges(int a,int b);"]}])).unwrap();
        assert!(note_call_conflict(&m, 42, note).is_none());
        assert!(
            note_call_conflict(&material(&["merge(a,b);", "merges(x,y);"]), 42, note).is_none()
        );
    }

    #[test]
    fn wrong_callee_rejects_only_the_corresponding_batch_entry() {
        let workflow: crate::workflow::WorkflowDef = toml::from_str(
            r#"
name = "code2book_write_article"
[[steps]]
id = "write"
role = "tech_writer"
task = "材料 {{material}} 批次 {{article_batch}}"
"#,
        )
        .unwrap();
        let m = material(&["init();", "merge(a, b);"]);
        let batch =
            article_batches::Batch::start(&json!(m).to_string(), &workflow.steps[0], None).unwrap();
        let submit = |name: &str| {
            batch.accept_checked(
                &json!({"notes":[
                    {"line":42,"text":"初始化。"},
                    {"line":43,"text":format!("调用 {name}(a,b) 合并两个对象。")}
                ]})
                .to_string(),
            )
        };
        let article_batches::Output::Next(next) = submit("merges").unwrap() else {
            panic!()
        };
        assert!(next.retrying_notes());
        let rejection = next
            .accept_checked(
                &json!({"notes":[
                    {"line":43,"text":"调用 merges(a,b) 合并两个对象。"}
                ]})
                .to_string(),
            )
            .err()
            .unwrap();
        assert_eq!(rejection.issues.len(), 1);
        assert_eq!(rejection.issues[0].path, "/notes/0/text");
        assert!(submit("merge").is_ok());
    }
}
