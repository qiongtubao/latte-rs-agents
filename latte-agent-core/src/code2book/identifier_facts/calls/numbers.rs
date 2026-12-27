//! Numeric corrections are byte ranges into the same immutable field the
//! validator inspected. Never recover an edit by parsing a diagnostic.
use super::*;
use std::{ops::Range, sync::LazyLock};

pub(super) struct Issue {
    pub reason: String,
    pub edit: Option<Edit>,
}

impl Issue {
    pub fn report(reason: String) -> Self {
        Self { reason, edit: None }
    }
}

pub(super) struct Edit {
    range: Range<usize>,
    replacement: String,
}

impl Edit {
    pub fn new(text: &str, range: Range<usize>, value: usize, count: bool) -> Self {
        let replacement = if !text[range.clone()].is_ascii() && value <= 10 {
            let digits = if count {
                "零一两三四五六七八九十"
            } else {
                "零一二三四五六七八九十"
            };
            digits.chars().nth(value).unwrap().to_string()
        } else {
            value.to_string()
        };
        Self { range, replacement }
    }
}

// Normalization may have moved the callee or joined a call introduction.
// Locate the single ordinal in the original sentence, never a line number
// or a digit embedded in a name. Leave compound claims to the writer.
pub(super) fn ordinal_edit(
    sentence: &str,
    start: usize,
    claimed: &str,
    actual: usize,
    joined: &str,
) -> Option<Edit> {
    if joined.contains(['，', ',']) || sentence.contains('`') {
        return None;
    }
    static SLOT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"第\s*([1-9][0-9]*|[一二三四五六七八九十])\s*个").unwrap()
    });
    let mut slots = SLOT.captures_iter(sentence);
    let slot = slots.next()?.get(1)?;
    if slot.as_str() != claimed || slots.next().is_some() {
        return None;
    }
    let mut edit = Edit::new(sentence, slot.range(), actual, false);
    edit.range = start + slot.start()..start + slot.end();
    Some(edit)
}

pub(in crate::code2book) fn correct_call_number(m: &Material, text: &mut String) -> bool {
    if !text.contains(['处', '第']) {
        return false;
    }
    let edit = site_counts::edit(m, text)
        .or_else(|| argument_issue(m, None, None, text)?.edit)
        .or_else(|| line_issue(m, text)?.edit);
    let Some(edit) = edit else { return false };
    let mut candidate = text.clone();
    candidate.replace_range(edit.range, &edit.replacement);
    if article_contract::prose_error(m, &candidate).is_some() {
        return false;
    }
    *text = candidate;
    true
}

fn unique_statement(m: &Material, name: &str, expr: &str, line: usize) -> bool {
    let calls = &m.identifiers.get_or_init(|| Index::build(m)).calls.direct;
    let mut named = calls.iter().filter(|call| call.name == name);
    let Some(call) = named.next() else {
        return false;
    };
    named.next().is_none()
        && call.span == (line..=line)
        && m.code[line - m.start_line]
            .trim()
            .strip_suffix(';')
            .map(str::trim_end)
            == Some(expr)
}

fn standalone(text: &str, range: Range<usize>) -> bool {
    let separators = ['。', '；', ';', '\n'];
    text[..range.start]
        .rsplit(separators)
        .next()
        .unwrap()
        .trim()
        .is_empty()
        && text[range.end..]
            .split(separators)
            .next()
            .unwrap()
            .trim()
            .is_empty()
}

pub(in crate::code2book) fn line_conflict(m: &Material, text: &str) -> Option<String> {
    line_issue(m, text).map(|issue| issue.reason)
}

fn line_issue(m: &Material, text: &str) -> Option<Issue> {
    static QUOTE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"第\s*([0-9]{1,9})\s*行\s*([a-zA-Z_][a-zA-Z_0-9]*)\s*\(([^()\n]{0,96})\)",
        )
        .unwrap()
    });
    for hit in QUOTE.captures_iter(text) {
        let line = hit[1].parse::<usize>().ok()?;
        let mut excerpts = std::iter::once((m.start_line, &m.code, true))
            .chain(
                m.supporting_evidence
                    .iter()
                    .map(|e| (e.source.start, &e.code, false)),
            )
            .filter(|(start, code, _)| line >= *start && line - *start < code.len());
        let Some((start, code, primary)) = excerpts.next() else {
            continue;
        };
        let idx = line - start;
        if excerpts.next().is_some() || code[idx].contains(&hit[2]) {
            continue;
        }
        let quoted = &text[hit.get(2)?.start()..hit.get(0)?.end()];
        let number = hit.get(1)?.range();
        // Removing whitespace inside a string or character literal changes
        // the expression. Even the diagnostic needs a verbatim match there.
        let literal = quoted.contains(['"', '\'']);
        let normalize = |s: &str| s.split_whitespace().collect::<String>();
        let expr = if literal {
            quoted.to_owned()
        } else {
            normalize(quoted)
        };
        let mut matches = [idx.checked_sub(1), Some(idx + 1)]
            .into_iter()
            .flatten()
            .filter(|&i| {
                code.get(i).is_some_and(|s| {
                    if literal {
                        s.trim_start().starts_with(&expr)
                    } else {
                        normalize(s).starts_with(&expr)
                    }
                })
            });
        if let (Some(found), None) = (matches.next(), matches.next()) {
            let reason = format!(
                "第{line}行没有 {expr}，相邻的第{}行有该表达式。请核对行号或直接引用表达式。",
                start + found
            );
            let actual = start + found;
            let edit = (primary
                && !article_contract::locations::overlaps_other_file(m, actual)
                && unique_statement(m, &hit[2], quoted, actual)
                && standalone(text, hit.get(0)?.range()))
            .then(|| Edit::new(text, number, actual, false));
            return Some(Issue { reason, edit });
        }
    }
    None
}
