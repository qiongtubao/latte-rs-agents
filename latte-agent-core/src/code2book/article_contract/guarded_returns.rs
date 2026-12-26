//! Source-level facts about the caller, never a diagnosis of the callee.
//! Built from pinned rows only. No draft or cached projection is an input.
use super::*;
use tree_sitter::Node;

#[derive(Serialize)]
struct GuardedReturn {
    callee: String,
    call_line: usize,
    receiver: String,
    guard_line: usize,
    operator: String,
    compared_to: String,
    return_line: usize,
    returns: String,
}

fn literal(node: Node<'_>, raw: &str) -> bool {
    node.kind() == "number_literal" || matches!(&raw[node.byte_range()], "NULL" | "true" | "false")
}

fn guarded_call(raw: &str, guard: Node<'_>, start: usize) -> Option<GuardedReturn> {
    if guard.has_error() {
        return None;
    }
    let text = |node: Node<'_>| &raw[node.byte_range()];
    let exit = calculation_steps::callers::exit_statement(guard)?;
    let returned = exit.named_child(0)?;
    if !literal(returned, raw) {
        return None;
    }
    let mut test = guard.child_by_field_name("condition")?.named_child(0)?;
    if test.kind() == "call_expression"
        && matches!(
            text(test.child_by_field_name("function")?),
            "likely" | "unlikely"
        )
    {
        let args = argument_paths::children(test.child_by_field_name("arguments")?)?;
        let [arg] = args.as_slice() else { return None };
        test = *arg;
    }
    if test.kind() != "binary_expression" {
        return None;
    }
    let left = test.child_by_field_name("left")?;
    let right = test.child_by_field_name("right")?;
    let op = text(test.child_by_field_name("operator")?);
    if !matches!(op, "==" | "!=" | "<" | "<=" | ">" | ">=") {
        return None;
    }
    let (var, value) = if literal(right, raw) {
        (text(left), text(right))
    } else if matches!(op, "==" | "!=") && literal(left, raw) {
        (text(right), text(left))
    } else {
        return None;
    };
    let mut stmt = guard.prev_named_sibling()?;
    while stmt.kind() == "comment" {
        stmt = stmt.prev_named_sibling()?;
    }
    if stmt.kind() != "expression_statement" || stmt.has_error() {
        return None;
    }
    let assignment = stmt.named_child(0)?;
    let lhs = assignment.child_by_field_name("left")?;
    let call = assignment.child_by_field_name("right")?;
    if assignment.kind() != "assignment_expression"
        || text(assignment.child_by_field_name("operator")?) != "="
        || lhs.kind() != "identifier"
        || text(lhs) != var
        || call.kind() != "call_expression"
    {
        return None;
    }
    let name = call.child_by_field_name("function")?;
    if name.kind() != "identifier" {
        return None;
    }
    Some(GuardedReturn {
        callee: text(name).into(),
        call_line: start.checked_add(name.start_position().row)?,
        receiver: var.into(),
        guard_line: start.checked_add(guard.start_position().row)?,
        operator: op.into(),
        compared_to: value.into(),
        return_line: start.checked_add(exit.start_position().row)?,
        returns: text(returned).into(),
    })
}

// A supplementary excerpt can end immediately before the primary guard.
// Never bridge a gap, choose between competing predecessors or join files.
fn derive(m: &Material) -> Option<Vec<GuardedReturn>> {
    if graph_language(&m.source_path).ok()? != "c"
        || m.start_line == 0
        || !m.code.iter().any(|row| row.contains("return"))
    {
        return None;
    }
    let mut preceding = m.supporting_evidence.iter().filter(|e| {
        let s = &e.source;
        s.path == m.source_path
            && s.symbol == m.symbol
            && s.end.checked_add(1) == Some(m.start_line)
            && m.start_line.checked_sub(s.start) == Some(e.code.len())
    });
    let prefix = preceding
        .next()
        .map(|e| e.code.as_slice())
        .unwrap_or_default();
    if preceding.next().is_some() {
        return None;
    }
    let raw = prefix
        .iter()
        .chain(&m.code)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let mut stack = vec![tree.root_node()];
    let mut facts = Vec::new();
    let start = m.start_line.checked_sub(prefix.len())?;
    while let Some(node) = stack.pop() {
        if node.kind() == "if_statement" && node.start_position().row >= prefix.len() {
            if let Some(fact) = guarded_call(&raw, node, start) {
                facts.push(fact);
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    facts.reverse();
    Some(facts)
}

pub(in crate::code2book) fn project(m: &Material, payload: &mut Value) {
    let Some(fields) = payload.as_object_mut() else {
        return;
    };
    fields.remove("return_dispatches");
    let dispatches = review_calls::dispatch::material_facts(m, None);
    if !dispatches.is_empty() {
        fields.insert("return_dispatches".into(), json!(dispatches));
    }
    fields.remove("guarded_returns");
    if let Some(facts) = derive(m).filter(|v| !v.is_empty()) {
        fields.insert("guarded_returns".into(), json!(facts));
    }
}

pub(super) fn null_exit(m: &Material, term: &str) -> Option<usize> {
    let mut facts = derive(m)?.into_iter().filter(|f| f.callee == term);
    let fact = facts.next()?;
    (facts.next().is_none()
        && fact.operator == "=="
        && fact.compared_to == "NULL"
        && fact.returns == "NULL")
        .then_some(fact.return_line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_and_exit_values_are_distinct_and_not_assumed_to_be_null() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.code = vec![
            "rc = prepare(ctx);".into(),
            "if (rc < 0) return 7;".into(),
            "ok = commit(ctx);".into(),
            "if (ok == false) return false;".into(),
        ];
        let facts = derive(&m).unwrap();
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].callee, "prepare");
        assert_eq!(facts[0].operator, "<");
        assert_eq!(facts[0].compared_to, "0");
        assert_eq!(facts[0].returns, "7");
        assert_eq!(facts[1].callee, "commit");
        assert_eq!(facts[1].compared_to, "false");
        assert_eq!(facts[1].return_line, 45);
        assert!(null_exit(&m, "prepare").is_none());
        m.code[1] = "if (rc < 0) return compute(rc);".into();
        m.code[3] = "if (ok == false) return true; else return false;".into();
        assert!(derive(&m).unwrap().is_empty());
    }
}
