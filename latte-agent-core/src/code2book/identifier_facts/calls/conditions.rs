//! Check explicit line-bound C control headers. Natural-language descriptions
//! and clauses without a unique source location are not literal citations.
use super::*;
use std::{ops::Range, sync::LazyLock};

#[derive(Debug)]
pub(super) struct Header {
    keyword: &'static str,
    condition: String,
}

impl ByLine {
    // A branch entry may precede the primary excerpt. Keep supplemental
    // headers separate from call counts and other primary-only facts.
    pub(in crate::code2book::identifier_facts) fn supporting_headers(&mut self, m: &Material) {
        for e in &m.supporting_evidence {
            if e.source.path != m.source_path || e.source.symbol != m.symbol {
                continue;
            }
            let mut raw = e.code.join("\n");
            // Close a clipped block for parsing without inventing a predicate.
            raw.push_str("\n}");
            let Some(tree) = return_facts::parse_c(&raw) else {
                continue;
            };
            let mut stack = vec![tree.root_node()];
            while let Some(node) = stack.pop() {
                self.record_header(node, &raw, e.source.start);
                let mut cursor = node.walk();
                stack.extend(node.named_children(&mut cursor));
            }
        }
    }

    pub(in crate::code2book::identifier_facts) fn record_header(
        &mut self,
        node: tree_sitter::Node<'_>,
        raw: &str,
        start: usize,
    ) {
        let keyword = match node.kind() {
            "if_statement" => "if",
            "while_statement" => "while",
            "switch_statement" => "switch",
            _ => return,
        };
        let Some(expr) = node.child_by_field_name("condition") else {
            return;
        };
        if expr.has_error() || expr.is_missing() {
            return;
        }
        self.headers
            .entry(start + node.start_position().row)
            .or_default()
            .push(Header {
                keyword,
                condition: raw[expr.byte_range()].to_owned(),
            });
    }
}

// Let the C parser decide where the complete condition ends, including
// nested calls, comments and ')' inside literals. Bound work on broken text.
fn tokens(raw: &str) -> Option<Vec<String>> {
    let source = format!("guard{raw}");
    let tokens = site_counts::call_tokens(&source)?;
    Some(tokens.into_iter().skip(1).map(str::to_owned).collect())
}

fn quoted(raw: &str) -> Option<(usize, Vec<String>)> {
    raw.match_indices(')')
        .take_while(|(i, _)| *i < 1024)
        .take(24)
        .find_map(|(i, _)| tokens(&raw[..=i]).map(|t| (i + 1, t)))
}

struct Change {
    range: Range<usize>,
    replacement: String,
    line: usize,
}

fn inspect(m: &Material, text: &str) -> Result<Vec<Change>, String> {
    if !text.contains('行')
        || !text.contains('(')
        || graph_language(&m.source_path).ok() != Some("c")
    {
        return Ok(vec![]);
    }
    static SITE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"第\s*([0-9]{1,9})\s*行\s*(?:的|为|是)?\s*`?(if|while|switch)\s*\(")
            .unwrap()
    });
    let mut changes = vec![];
    for c in SITE.captures_iter(text) {
        let line = c[1].parse::<usize>().unwrap();
        let overlaps = std::iter::once((m.start_line, &m.code))
            .chain(
                m.supporting_evidence
                    .iter()
                    .map(|e| (e.source.start, &e.code)),
            )
            .filter(|(start, code)| line >= *start && line - *start < code.len())
            .count();
        if overlaps != 1 {
            continue;
        }
        let index = m.identifiers.get_or_init(|| Index::build(m));
        let Some(headers) = index.calls.headers.get(&line) else {
            continue;
        };
        let begin = c.get(0).unwrap().end() - 1;
        let Some((len, claim)) = quoted(&text[begin..]) else {
            continue;
        };
        let mut matching = headers.iter().filter(|h| h.keyword == &c[2]);
        let Some(header) = matching.next() else {
            return Err(format!(
                "{} 第 {line} 行与引用的 {} 语句不符",
                m.source_path, &c[2]
            ));
        };
        if matching.next().is_some() {
            continue;
        }
        let Some(actual) = tokens(&header.condition) else {
            continue;
        };
        if actual == claim {
            continue;
        }
        // Only restore an omitted branch hint with its exact operand.
        // Never infer polarity or replace a different predicate.
        if actual.len() == claim.len() + 3
            && matches!(actual[1].as_str(), "likely" | "unlikely")
            && actual[2..actual.len() - 1] == claim
            && !header.condition.contains(['\n', '\r'])
            && !header.condition.contains("/*")
            && !header.condition.contains("//")
        {
            changes.push(Change {
                range: begin..begin + len,
                replacement: header.condition.clone(),
                line,
            });
        } else {
            return Err(format!(
                "{} 第 {line} 行的条件应为 {} {}，请核对引用",
                m.source_path, header.keyword, header.condition
            ));
        }
    }
    Ok(changes)
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    match inspect(m, text) {
        Err(reason) => Some(reason),
        Ok(changes) => changes.first().map(|edit| {
            format!(
                "第 {} 行引用省略了源码条件中的分支提示，应为 {}",
                edit.line, edit.replacement
            )
        }),
    }
}

pub(in crate::code2book) fn restore_headers(m: &Material, text: &mut String) -> bool {
    let Ok(changes) = inspect(m, text) else {
        return false;
    };
    if changes.is_empty()
        || changes
            .windows(2)
            .any(|w| w[0].range.end > w[1].range.start)
    {
        return false;
    }
    for edit in changes.into_iter().rev() {
        text.replace_range(edit.range, &edit.replacement);
    }
    true
}

pub(super) fn confirmed(m: &Material, line: usize, keyword: &str, header: &str) -> bool {
    let Some(claim) = tokens(header[keyword.len()..].trim_start()) else {
        return false;
    };
    let index = m.identifiers.get_or_init(|| Index::build(m));
    index
        .calls
        .headers
        .get(&line)
        .into_iter()
        .flatten()
        .any(|h| h.keyword == keyword && tokens(&h.condition).as_ref() == Some(&claim))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.code = vec![
            "if (unlikely(!ready)) return;".into(),
            "while (likely(read(ctx, ')'))) next();".into(),
            "switch (mode) { default: break; }".into(),
            "if (check(x)) return;".into(),
            "if (likely(x)) a(); if (unlikely(x)) b();".into(),
        ];
        m
    }

    #[test]
    fn clipped_entry_in_same_function_can_restore_a_guard_but_overlap_cannot() {
        let mut m = material();
        let entry: SupportingEvidence = serde_json::from_value(json!({
            "source":{"path":"a.c","symbol":"alloc","start":39,"end":41},
            "code":["assert(valid);","if (unlikely(!ready)) {","  int count;"]
        }))
        .unwrap();
        m.supporting_evidence.push(entry.clone());
        let mut text = "到达这里前，先在第 40 行的 if (!ready) 分支入口进入。".to_owned();
        assert!(restore_headers(&m, &mut text));
        assert!(text.contains("if (unlikely(!ready))"));
        m.supporting_evidence.push(entry);
        assert!(conflict(&m, "第 40 行 if (ready)").is_none());
    }

    #[test]
    fn exact_operands_restore_only_branch_hints() {
        let m = material();
        let mut text =
            "第 42 行的 if (!ready) 分支，第 43 行 `while (read(ctx, ')'))` 循环。".to_owned();
        assert!(article_contract::prose_error(&m, &text).is_some());
        assert!(restore_headers(&m, &mut text));
        assert_eq!(text, "第 42 行的 if (unlikely(!ready)) 分支，第 43 行 `while (likely(read(ctx, ')')))` 循环。");
        assert!(!restore_headers(&m, &mut text));
        assert!(conflict(&m, &text).is_none());
        assert!(site_counts::check_advisory_sites(&m, &text).is_ok());
    }

    #[test]
    fn contradictory_or_ambiguous_headers_never_authorize_a_rewrite() {
        let m = material();
        for bad in [
            "第42行 if (ready)",
            "第42行 if (likely(!ready))",
            "第44行 switch (other)",
            "第45行 if (x)",
            "第42行 while (!ready)",
        ] {
            let original = format!("第42行 if (!ready)，{bad}");
            let mut text = original.clone();
            assert!(conflict(&m, bad).is_some(), "{bad}");
            assert!(!restore_headers(&m, &mut text));
            assert_eq!(text, original);
        }
        for safe in [
            "第42行判断 ready 是否为假",
            "第46行 if (x)",
            "第44行 switch(mode)",
            "第42行 if ( unlikely ( ! ready ) )",
        ] {
            assert!(conflict(&m, safe).is_none(), "{safe}");
            assert!(!restore_headers(&m, &mut safe.to_owned()));
        }
    }
}
