//! Keep the minimum number of bounded note batches. Among equivalent
//! partitions prefer cuts between statements over cuts inside expressions.
use super::*;
use std::ops::Range;

pub(super) fn plan(m: &Material, lines: &[usize]) -> Vec<Range<usize>> {
    let n = lines.len();
    let mut split = vec![false; n + 1];
    if n > NOTE_BATCH && !n.is_multiple_of(NOTE_BATCH) {
        mark_continuations(m, lines, &mut split);
    }
    // Backward DP. Longer first windows break ties to preserve the original
    // checkpoint prompts whenever the fixed-size boundaries are equally good.
    let mut cost = vec![(0usize, 0usize); n + 1];
    let mut next = vec![n; n];
    for start in (0..n).rev() {
        let end = (start + 1..=n.min(start + NOTE_BATCH))
            .rev()
            .min_by_key(|&end| (cost[end].0, cost[end].1 + usize::from(split[end])))
            .unwrap();
        cost[start] = (cost[end].0 + 1, cost[end].1 + usize::from(split[end]));
        next[start] = end;
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < n {
        ranges.push(start..next[start]);
        start = next[start];
    }
    ranges
}

fn mark_continuations(m: &Material, lines: &[usize], split: &mut [bool]) {
    let Ok(mut parser) = graph_language(&m.source_path).and_then(symbols::parser_for) else {
        return;
    };
    let Some(tree) = parser.parse(m.code.join("\n"), None) else {
        return;
    };
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let start = node.start_position().row;
        let end = node.end_position();
        if start == end.row {
            continue;
        }
        if !node.has_error()
            && matches!(
                node.kind(),
                "declaration"
                    | "let_declaration"
                    | "lexical_declaration"
                    | "variable_declaration"
                    | "short_var_declaration"
                    | "expression_statement"
                    | "return_statement"
                    | "binary_expression"
                    | "binary_operator"
                    | "assignment"
                    | "assignment_expression"
                    | "call_expression"
                    | "call"
                    | "argument_list"
                    | "parameter_list"
                    | "parameters"
                    | "formal_parameters"
                    | "parenthesized_expression"
            )
        {
            let first = lines.partition_point(|&line| line < m.start_line + start);
            let stop = lines.partition_point(|&line| {
                line < m.start_line + end.row + usize::from(end.column > 0)
            });
            if stop > first + 1 && stop - first <= NOTE_BATCH {
                split[first + 1..stop].fill(true);
                continue;
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_split_calculations_and_calls_together_within_budget() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.code = "void f(void) {\n a();\n b();\n c();\n d();\n e();\n f();\n unsigned count = capacity()\n >> shift;\n send(count,\n extra);\n}".lines().map(str::to_owned).collect();
        let lines: Vec<_> = (42..54).collect();
        assert_eq!(plan(&m, &lines), [0..7, 7..12]);
        m.source_path = "sample.py".into();
        m.code = "a()\nb()\nc()\nd()\ne()\nf()\ng()\nsend(\n    a, b)\nh()"
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(plan(&m, &lines[..10]), [0..7, 7..10]);
    }

    #[test]
    fn partition_preserves_order_size_and_hard_batch_limit() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.code = "send(\n x);\n"
            .repeat(32)
            .lines()
            .map(str::to_owned)
            .collect();
        for n in 0..=64 {
            let lines: Vec<_> = (42..42 + n).collect();
            let ranges = plan(&m, &lines);
            assert_eq!(ranges.len(), n.div_ceil(NOTE_BATCH));
            assert!(ranges.iter().all(|r| (1..=NOTE_BATCH).contains(&r.len())));
            assert_eq!(
                ranges.into_iter().flatten().collect::<Vec<_>>(),
                (0..n).collect::<Vec<_>>()
            );
        }
    }
}
