//! Navigation hints, never evidence of reachability or a resolved reader question.
use super::*;

pub(super) fn collect(a: &Article, raw: &str, function: Node<'_>) -> Option<Value> {
    let source = &a.source;
    let body = function.child_by_field_name("body")?;
    if body.has_error()
        || source.start < line(function)
        || source.end > line_end(function)
        || source.end < source.start
    {
        return None;
    }
    let mut stack = vec![body];
    let mut calls = BTreeMap::new();
    while let Some(node) = stack.pop() {
        if line(node) > source.end || line_end(node) < source.start {
            continue;
        }
        if line(node) >= source.start && line_end(node) <= source.end {
            if let Some(symbol) = name(node, raw) {
                calls.entry(symbol).or_insert(line(node));
                if calls.len() == 32 {
                    break;
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(
            node.named_children(&mut cursor)
                .collect::<Vec<_>>()
                .into_iter()
                .rev(),
        );
    }
    let excerpt = a.topic.as_ref().and_then(|t| t.gap.as_ref()).map(|_| {
        raw.lines()
            .enumerate()
            .skip(source.start - 1)
            .take((source.end - source.start + 1).min(48))
            .map(|(i, s)| format!("{}  {}", i + 1, s))
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .take(4096)
            .collect::<String>()
    });
    let calls = calls
        .into_iter()
        .map(|(symbol, line)| json!({"symbol":symbol,"line":line}))
        .collect::<Vec<_>>();
    Some(json!({"symbol":source.symbol,"calls":calls,"excerpt":excerpt}))
}

fn line_end(node: Node<'_>) -> usize {
    node.end_position().row + 1
}
