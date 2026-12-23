//! Reaching assignments for ordinary scalar locals. A set contains syntactic
//! candidates, not a proof of runtime reachability. Zero means uninitialized.
use super::*;

type State = BTreeSet<usize>;

struct Trace<'a> {
    raw: &'a str,
    name: &'a str,
    first: usize,
    reads: BTreeMap<usize, State>,
    writes: BTreeSet<usize>,
}

impl Trace<'_> {
    fn mentions(&self, n: Node<'_>) -> bool {
        let mut pending = vec![n];
        while let Some(node) = pending.pop() {
            if node.kind() == "identifier" && &self.raw[node.byte_range()] == self.name {
                return true;
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        false
    }

    fn read(&mut self, stmt: Node<'_>, state: &State) {
        self.reads
            .entry(stmt.start_byte())
            .or_default()
            .extend(state);
    }

    fn visit(&mut self, node: Node<'_>, mut state: State) -> Option<State> {
        if state.is_empty() {
            return Some(state); // an earlier return terminated this arm
        }
        let mut cursor = node.walk();
        match node.kind() {
            "compound_statement" | "else_clause" => {
                for child in node.named_children(&mut cursor) {
                    state = self.visit(child, state)?;
                }
            }
            "if_statement" => {
                let mut yes =
                    self.visit(node.child_by_field_name("consequence")?, state.clone())?;
                let no = match node.child_by_field_name("alternative") {
                    Some(other) => self.visit(other, state)?,
                    None => state,
                };
                yes.extend(no);
                state = yes;
            }
            "for_statement" | "while_statement" => {
                let body = node.child_by_field_name("body")?;
                // Do not infer the effect of writes hidden in the header.
                for field in ["initializer", "update"] {
                    if node
                        .child_by_field_name(field)
                        .is_some_and(|n| self.mentions(n))
                    {
                        return None;
                    }
                }
                // Entry is also the zero-iteration exit. Each pass adds a
                // finite set of definition sites, never unroll runtime values.
                loop {
                    let back = self.visit(body, state.clone())?;
                    if back.is_subset(&state) {
                        break;
                    }
                    state.extend(back);
                }
            }
            "return_statement" => {
                if self.mentions(node) {
                    self.read(node, &state);
                }
                state.clear();
            }
            "declaration" | "expression_statement" if self.mentions(node) => {
                let expr = if node.kind() == "declaration" {
                    node.child_by_field_name("declarator")?
                } else {
                    node.named_child(0)?
                };
                let (target, reads) = match expr.kind() {
                    "init_declarator" => (
                        expr.child_by_field_name("declarator")?,
                        self.mentions(expr.child_by_field_name("value")?),
                    ),
                    "assignment_expression" => (
                        expr.child_by_field_name("left")?,
                        &self.raw[expr.child_by_field_name("operator")?.byte_range()] != "="
                            || self.mentions(expr.child_by_field_name("right")?),
                    ),
                    "update_expression" => (expr.child_by_field_name("argument")?, true),
                    "identifier" => return Some(state),
                    _ => return None,
                };
                if &self.raw[target.byte_range()] == self.name {
                    if reads {
                        self.read(node, &state);
                    }
                    self.writes.insert(node.start_byte());
                    state = State::from([self.first.checked_add(node.start_position().row)?]);
                } else {
                    self.read(node, &state);
                }
            }
            _ => {}
        }
        Some(state)
    }
}

// Limit the analysis to top-level non-shadowed locals. Reject nested
// effects, aliases and declarations whose scope cannot be reconstructed.
pub(super) fn annotate(body: Node<'_>, b: &mut Builder<'_>) {
    let mut pending = vec![body];
    let mut names = BTreeSet::new();
    let mut blocked = BTreeSet::new();
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
        match node.kind() {
            "sizeof_expression" | "alignof_expression" | "generic_expression" => return,
            "pointer_expression" if b.raw[node.byte_range()].starts_with('&') => return,
            "assignment_expression" | "update_expression"
                if !node.parent().is_some_and(|p| {
                    p.kind() == "expression_statement"
                        || (p.kind() == "for_statement"
                            && (p.child_by_field_name("update") == Some(node)
                                || p.child_by_field_name("initializer") == Some(node)))
                }) =>
            {
                return
            }
            "update_expression"
                if node
                    .child_by_field_name("argument")
                    .is_none_or(|a| a.kind() != "identifier") =>
            {
                return
            }
            "declaration" => {
                let Some(mut id) = node.child_by_field_name("declarator") else {
                    return;
                };
                if id.kind() == "init_declarator" {
                    let Some(n) = id.child_by_field_name("declarator") else {
                        return;
                    };
                    id = n;
                }
                let name = &b.raw[id.byte_range()];
                if node.parent() != Some(body) || !names.insert(name) {
                    blocked.insert(name);
                }
            }
            _ => {}
        }
    }
    for &name in names.difference(&blocked) {
        let mut trace = Trace {
            raw: b.raw,
            name,
            first: b.first,
            reads: BTreeMap::new(),
            writes: BTreeSet::new(),
        };
        if trace.visit(body, State::from([0])).is_none()
            || trace.writes.len() < 2
            || trace.reads.values().any(|sites| sites.contains(&0))
        {
            continue;
        }
        for (byte, sites) in trace.reads {
            if let Some(&idx) = b.locations.get(&byte) {
                b.steps[idx].sources.insert(name.into(), sites);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn primary(body: &str) -> Option<Guide> {
        analyze(
            "calc",
            &format!("unsigned calc(unsigned n) {{\n{body}\n}}"),
            20,
            true,
        )
    }

    #[test]
    fn loop_back_edges_include_entry_and_stop_at_overwrites() {
        let g = primary(
            "unsigned v = 0;\nfor (unsigned i=0; i<n; i++) {\n v += i;\n}\nv >>= 2;\nreturn v;",
        )
        .unwrap();
        let sources = |line| &g.steps.iter().find(|s| s.line == line).unwrap().sources["v"];
        assert_eq!(sources(23), &State::from([21, 23]));
        assert_eq!(sources(25), &State::from([21, 23]));
        assert_eq!(sources(26), &State::from([25]));
        assert!(g.steps[3].action.contains("更新表达式"));
        let g = primary("unsigned v = n;\nwhile (v > 1) v >>= 1;\nreturn v;").unwrap();
        assert_eq!(g.steps.last().unwrap().sources["v"], State::from([21, 22]));
    }

    #[test]
    fn return_paths_do_not_flow_into_later_reads() {
        let g = primary(
            "unsigned v;\nif (n) v = 3;\nelse v = 5;\nif (n > 1) { v = 7; return v; }\nreturn v;",
        )
        .unwrap();
        assert_eq!(g.steps.last().unwrap().sources["v"], State::from([22, 23]));
        assert_eq!(g.steps[g.steps.len() - 2].sources["v"], State::from([24]));
        let g = primary("unsigned v = n;\nif (n) v = 2;\nv = 4;\nreturn v;").unwrap();
        assert_eq!(g.steps.last().unwrap().sources["v"], State::from([23]));
    }

    #[test]
    fn incomplete_or_ambiguous_writes_do_not_supply_sources() {
        for body in [
            "unsigned v; if(n){v=1; v=2;} return v;",
            "unsigned v=0; if(n){unsigned v=2;} v++; return v;",
            "unsigned v=0; change(&v); v++; return v;",
            "unsigned v=0; if(v++) v=2; return v;",
            "unsigned v=0; for(;;) v++; return v;",
            "unsigned v=0; while(n){ if(n) break; v++; } return v;",
            "unsigned v=0; v=2; return obj.v;",
            "unsigned v=0; v=1; return sizeof(v);",
            "unsigned v; if(n) v=1; v++; return v;",
        ] {
            assert!(primary(body).is_none(), "{body}");
        }
    }
}
