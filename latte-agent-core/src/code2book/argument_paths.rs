//! Conditional C parameter evidence, never a proof of runtime reachability.
//! Recheck graph hints against the pinned tree, including their call lines.
use super::*;
use tree_sitter::{Node, Tree};

struct File {
    text: String,
    tree: Tree,
    sites: std::sync::Arc<Vec<symbols::Site>>,
}

fn children(n: Node<'_>) -> Option<Vec<Node<'_>>> {
    if n.has_error() {
        return None;
    }
    let mut cursor = n.walk();
    Some(
        n.named_children(&mut cursor)
            .filter(|c| !c.is_extra())
            .collect(),
    )
}

fn parameters(function: Node<'_>) -> Option<Vec<Node<'_>>> {
    let list = function
        .child_by_field_name("declarator")?
        .child_by_field_name("parameters")?;
    let params = children(list)?;
    params
        .iter()
        .all(|p| p.kind() == "parameter_declaration")
        .then_some(params)
}

fn pointer_name(param: Node<'_>, raw: &str) -> Option<String> {
    let pointer = param.child_by_field_name("declarator")?;
    if pointer.kind() != "pointer_declarator" {
        return None;
    }
    let name = pointer.child_by_field_name("declarator")?;
    (name.kind() == "identifier").then(|| raw[name.byte_range()].to_owned())
}

// Reject even a previous read. This deliberately excludes shadowing, writes,
// alias escapes and macro arguments before a value is tested or forwarded.
fn untouched(raw: &str, body: Node<'_>, before: Node<'_>, name: &str) -> bool {
    raw.get(body.start_byte()..before.start_byte())
        .is_some_and(|s| !s.contains('#') && !crate::learn_cite::contains_word(s, name))
}

struct Guard {
    name: String,
    line: usize,
    index: usize,
    arity: usize,
    not_equal: bool,
    prior_returns: Vec<Value>,
}

fn guard(source: &Source, raw: &str) -> Option<Guard> {
    if graph_language(&source.path).ok()? != "c" || !raw.contains("NULL") {
        return None;
    }
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, source)?;
    let tree = return_facts::parse_c(raw)?;
    let function = owner.syntax_node(&tree)?;
    let params = parameters(function)?;
    let body = function.child_by_field_name("body")?;
    let mut prior_returns = Vec::new();
    let mut cursor = body.walk();
    for stmt in body
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "if_statement")
    {
        let line = stmt.start_position().row + 1;
        if !(source.start..=source.end).contains(&line) {
            continue;
        }
        let condition = stmt.child_by_field_name("condition")?;
        if condition.has_error() {
            return None;
        }
        // Expose an earlier exit as a precondition to check, never as proof
        // that a particular wrapper macro or build actually takes it.
        let branch = stmt.child_by_field_name("consequence")?;
        let last = if branch.kind() == "compound_statement" {
            children(branch)?.last().copied()
        } else {
            Some(branch)
        };
        if let Some(exit) = last.filter(|n| {
            n.kind() == "return_statement"
                && n.end_position().row < source.end
                && condition.byte_range().len() <= 120
        }) {
            prior_returns.push(json!({"line":line,"condition":&raw[condition.byte_range()],
                "return_line":exit.start_position().row+1}));
        }
        let Some(test) = condition.named_child(0) else {
            continue;
        };
        if test.kind() != "binary_expression"
            || test.has_error()
            || test.end_position().row >= source.end
        {
            continue;
        }
        let lhs = test.child_by_field_name("left")?;
        let rhs = test.child_by_field_name("right")?;
        let op = &raw[test.child_by_field_name("operator")?.byte_range()];
        let name = &raw[lhs.byte_range()];
        if lhs.kind() != "identifier"
            || &raw[rhs.byte_range()] != "NULL"
            || !matches!(op, "==" | "!=")
            || !untouched(raw, body, stmt, name)
        {
            continue;
        }
        if let Some(index) = params
            .iter()
            .position(|p| pointer_name(*p, raw).as_deref() == Some(name))
        {
            return Some(Guard {
                name: name.into(),
                line,
                index,
                arity: params.len(),
                not_equal: op == "!=",
                prior_returns: prior_returns
                    .into_iter()
                    .filter(|v| v["line"] != line)
                    .collect(),
            });
        }
    }
    None
}

impl File {
    fn load(cwd: &Path, revision: &str, path: &str) -> Option<Self> {
        if graph_language(path).ok()? != "c" {
            return None;
        }
        let text = source_text(cwd, revision, path).ok()?;
        let sites = symbols::index("c", &text).ok()?;
        let tree = return_facts::parse_c(&text)?;
        Some(Self { text, tree, sites })
    }

    fn call(&self, hint: &Value, index: usize, arity: usize) -> Option<(Node<'_>, Node<'_>)> {
        let line = usize::try_from(hint["line"].as_u64()?).ok()?;
        let mut sites = self
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Call && s.start == line && hint["callee"] == s.name);
        let site = sites.next()?;
        if sites.next().is_some()
            || site.call_expression(&self.text)? != hint["callsite"].as_str()?
        {
            return None;
        }
        let owner = self
            .sites
            .iter()
            .filter(|s| s.contains_call(site))
            .min_by_key(|s| s.end - s.start)?;
        if hint["caller"] != owner.name {
            return None;
        }
        let call = site.syntax_node(&self.tree)?;
        if call.child_by_field_name("function")?.kind() != "identifier" {
            return None;
        }
        let args = children(call.child_by_field_name("arguments")?)?;
        if args.len() != arity {
            return None;
        }
        Some((owner.syntax_node(&self.tree)?, *args.get(index)?))
    }

    fn forward(&self, hint: &Value, g: &Guard) -> Option<(String, usize, usize)> {
        let (function, arg) = self.call(hint, g.index, g.arity)?;
        let name = &self.text[arg.byte_range()];
        let body = function.child_by_field_name("body")?;
        let call = arg.parent()?.parent()?;
        let statement = call.parent()?;
        if statement.kind() != "expression_statement"
            || statement.parent()? != body
            || arg.kind() != "identifier"
            || !untouched(&self.text, body, arg, name)
        {
            return None;
        }
        let params = parameters(function)?;
        let index = params
            .iter()
            .position(|p| pointer_name(*p, &self.text).as_deref() == Some(name))?;
        Some((name.into(), index, params.len()))
    }

    fn origin(&self, hint: &Value, index: usize, arity: usize) -> Option<(String, bool)> {
        let (_, arg) = self.call(hint, index, arity)?;
        let value = &self.text[arg.byte_range()];
        if value == "NULL" {
            return Some((value.into(), false));
        }
        if arg.kind() != "pointer_expression"
            || &self.text[arg.child_by_field_name("operator")?.byte_range()] != "&"
            || arg.child_by_field_name("argument")?.kind() != "identifier"
        {
            return None;
        }
        Some((value.into(), true))
    }
}

pub(super) struct Paths<'a> {
    cwd: &'a Path,
    revision: &'a str,
    files: BTreeMap<String, Option<File>>,
    remaining: usize,
}

impl<'a> Paths<'a> {
    pub(super) fn new(cwd: &'a Path, revision: &'a str) -> Self {
        Self {
            cwd,
            revision,
            files: BTreeMap::new(),
            remaining: 2048,
        }
    }
    fn file(&mut self, hint: &Value) -> Option<&File> {
        let path = hint["path"].as_str()?;
        if self.files.len() >= 8 && !self.files.contains_key(path) {
            return None;
        }
        self.files
            .entry(path.to_owned())
            .or_insert_with(|| File::load(self.cwd, self.revision, path))
            .as_ref()
    }

    pub(super) fn for_source(
        &mut self,
        source: &Source,
        raw: &str,
        hints: &[Value],
    ) -> Option<Value> {
        if self.remaining < 100 || !hints.iter().any(|h| h["depth"] == 2) {
            return None;
        }
        let g = guard(source, raw)?;
        let mut result = json!({"parameter":g.name, "position":g.index+1,
            "guard_line":g.line, "prior_returns":g.prior_returns, "paths":[]});
        let mut budget = self.remaining.checked_sub(result.to_string().len())?;
        let rows = result["paths"].as_array_mut()?;
        for via in hints
            .iter()
            .filter(|h| h["depth"] == 1 && h["callee"] == source.symbol)
        {
            let Some((param, index, arity)) = self.file(via).and_then(|f| f.forward(via, &g))
            else {
                continue;
            };
            for from in hints
                .iter()
                .filter(|h| h["depth"] == 2 && h["callee"] == via["caller"])
            {
                let Some((expr, address)) =
                    self.file(from).and_then(|f| f.origin(from, index, arity))
                else {
                    continue;
                };
                let row = json!({"from":[from["caller"],from["line"],index+1,expr],
                    "via":[via["caller"],via["line"],param],
                    "if_reached":address==g.not_equal});
                if let Some(left) = budget.checked_sub(row.to_string().len() + 1) {
                    budget = left;
                    rows.push(row);
                }
            }
        }
        if rows.is_empty() {
            return None;
        }
        self.remaining = budget;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rechecks_pinned_calls_and_preserves_positions_across_comments_and_reordering() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let path = "chain.c";
        let raw = "void leaf(int flag, int *p) {\n if (!flag) return;\n if (p != NULL) use(p);\n}\nvoid relay(int *x, int flag) { leaf(flag, /* value */ x); }\nvoid entry(void) { int n; relay(&n, 1); }\nvoid empty(void) { relay(NULL, 0); }\n";
        std::fs::write(cwd.join(path), raw).unwrap();
        git(cwd, &["add", path]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@example.org",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "fixture",
            ],
        )
        .unwrap();
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(cwd.join(path), "// replaced").unwrap();
        let mut paths = Paths::new(cwd, revision.trim());
        let source = Source {
            path: path.into(),
            symbol: "leaf".into(),
            start: 1,
            end: 4,
            definition: None,
        };
        let mut hints = vec![
            json!({"depth":1,"path":path,"caller":"relay","line":5,"callee":"leaf","callsite":"leaf(flag, /* value */ x)"}),
            json!({"depth":2,"path":path,"caller":"entry","line":6,"callee":"relay","callsite":"relay(&n, 1)"}),
            json!({"depth":2,"path":path,"caller":"empty","line":7,"callee":"relay","callsite":"relay(NULL, 0)"}),
        ];
        let result = paths.for_source(&source, raw, &hints).unwrap();
        assert_eq!(result["position"], 2);
        assert_eq!(result["guard_line"], 3);
        assert_eq!(result["prior_returns"][0]["return_line"], 2);
        assert_eq!(result["paths"][0]["from"], json!(["entry", 6, 1, "&n"]));
        assert_eq!(result["paths"][0]["if_reached"], true);
        assert_eq!(result["paths"][1]["if_reached"], false);
        hints[0]["callsite"] = json!("leaf(flag, other)");
        assert!(paths.for_source(&source, raw, &hints).is_none());
        hints[0]["callsite"] = json!("leaf(flag, /* value */ x)");
        paths.remaining = 100;
        assert!(paths.for_source(&source, raw, &hints).is_none());
    }

    #[test]
    fn rejects_mutations_shadowing_ambiguous_calls_and_unverified_arity() {
        let source = Source {
            path: "a.c".into(),
            symbol: "leaf".into(),
            start: 1,
            end: 1,
            definition: None,
        };
        let g = guard(&source, "void leaf(int *p) { if (p == NULL) return; }").unwrap();
        assert!(!g.not_equal);
        assert!(
            guard(
                &source,
                "void leaf(int *p) { p = other; if (p == NULL) return; }"
            )
            .is_none()
        );
        for body in [
            "x = NULL; leaf(x);",
            "{ int *x = other; leaf(x); }",
            "leaf(x); leaf(x);",
            "while (go) leaf(x);",
            "leaf(x,0);",
        ] {
            let text = format!("void relay(int *x) {{ {body} }}");
            let f = File {
                sites: symbols::index("c", &text).unwrap(),
                tree: return_facts::parse_c(&text).unwrap(),
                text,
            };
            let call = if body == "leaf(x,0);" {
                "leaf(x,0)"
            } else {
                "leaf(x)"
            };
            assert!(
                f.forward(
                    &json!({"line":1,"caller":"relay","callee":"leaf","callsite":call}),
                    &g
                )
                .is_none(),
                "{body}"
            );
        }
    }
}
