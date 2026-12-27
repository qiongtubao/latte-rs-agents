//! Local C statements in the pinned function. These facts describe syntax,
//! not execution, storage allocation, aliasing or reaching definitions.
use super::*;
use tree_sitter::Node;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Fact {
    ResultType {
        function: String,
        ty: String,
        body_line: usize,
    },
    Parameters {
        names: Vec<String>,
        opens_body: bool,
    },
    Declaration {
        name: String,
        ty: String,
        initializer: Option<String>,
    },
    FlagWrite {
        target: String,
        value: String,
    },
    Assignment {
        name: String,
        call: String,
    },
    Return {
        name: String,
    },
}

impl Fact {
    pub(super) fn note(&self) -> String {
        match self {
            Self::ResultType {
                function,
                ty,
                body_line,
            } => format!(
                "函数 {function} 的返回类型是 {ty}。函数体从第 {body_line} 行的左花括号开始。"
            ),
            Self::Parameters { names, opens_body } => {
                let end = if *opens_body {
                    "。右圆括号结束形参列表，左花括号开始函数体。"
                } else {
                    "，形参列表在下一行继续。"
                };
                format!("本行声明形参 {}{end}", names.join("、"))
            }
            Self::Declaration {
                name,
                ty,
                initializer,
            } => {
                let kind = if ty.ends_with('*') {
                    "局部指针变量"
                } else {
                    "局部变量"
                };
                match initializer {
                    Some(expr) => {
                        format!("声明类型为 {ty} 的{kind} {name}，用 {expr} 的值初始化。")
                    }
                    None => format!("声明类型为 {ty} 的{kind} {name}，本行未提供初始值。"),
                }
            }
            Self::FlagWrite { target, value } => {
                format!("将 {target} 设为 {value}。本行只写入这个标记。")
            }
            Self::Assignment { name, call } => {
                format!("将调用表达式 {call} 的结果赋给局部变量 {name}。")
            }
            Self::Return { name } => format!("将局部变量 {name} 的当前值作为函数结果返回。"),
        }
    }
}

fn declaration(stmt: Node<'_>, raw: &str) -> Option<Fact> {
    // Exclude storage qualifiers, attributes, multiple declarators, arrays,
    // function pointers, and macros with a declaration-like invocation.
    if stmt.named_child_count() != 2 {
        return None;
    }
    let ty = stmt.child_by_field_name("type")?;
    if !matches!(
        ty.kind(),
        "primitive_type" | "type_identifier" | "sized_type_specifier"
    ) {
        return None;
    }
    let mut decl = stmt.child_by_field_name("declarator")?;
    let initializer = if decl.kind() == "init_declarator" {
        let value = decl.child_by_field_name("value")?;
        let simple_call = value.kind() == "call_expression"
            && value.child_by_field_name("function")?.kind() == "identifier"
            && argument_paths::children(value.child_by_field_name("arguments")?)?
                .iter()
                .all(|arg| matches!(arg.kind(), "identifier" | "number_literal"));
        if !simple_call
            && !matches!(
                value.kind(),
                "field_expression" | "identifier" | "number_literal" | "null"
            )
        {
            return None;
        }
        decl = decl.child_by_field_name("declarator")?;
        Some(raw[value.byte_range()].to_owned())
    } else {
        None
    };
    let mut ty = raw[ty.byte_range()].to_owned();
    if decl.kind() == "pointer_declarator" && decl.named_child_count() == 1 {
        ty.push_str(" *");
        decl = decl.child_by_field_name("declarator")?;
    }
    let name = &raw[decl.byte_range()];
    if decl.kind() != "identifier" || !identifier(name) {
        return None;
    }
    Some(Fact::Declaration {
        name: name.into(),
        ty,
        initializer,
    })
}

fn simple_field(mut target: Node<'_>) -> bool {
    if target.kind() == "subscript_expression" {
        if !target
            .child_by_field_name("index")
            .is_some_and(|n| matches!(n.kind(), "identifier" | "number_literal"))
        {
            return false;
        }
        let Some(array) = target.child_by_field_name("argument") else {
            return false;
        };
        target = array;
    }
    target.kind() == "field_expression"
        && target
            .child_by_field_name("argument")
            .is_some_and(|base| base.kind() == "identifier")
}

fn use_site(stmt: Node<'_>, raw: &str, names: &BTreeSet<String>) -> Option<Fact> {
    let expr = stmt.named_child(0)?;
    if stmt.named_child_count() != 1 {
        return None;
    }
    if stmt.kind() == "return_statement" && expr.kind() == "identifier" {
        let name = &raw[expr.byte_range()];
        return names
            .contains(name)
            .then(|| Fact::Return { name: name.into() });
    }
    if stmt.kind() != "expression_statement"
        || expr.kind() != "assignment_expression"
        || &raw[expr.child_by_field_name("operator")?.byte_range()] != "="
    {
        return None;
    }
    let left = expr.child_by_field_name("left")?;
    let right = expr.child_by_field_name("right")?;
    // A boolean store alone says nothing about a preceding call's outcome.
    // Avoid side effects in the lvalue (calls, updates, or compound indices).
    let value = &raw[right.byte_range()];
    if matches!(value, "true" | "false") && simple_field(left) {
        return Some(Fact::FlagWrite {
            target: raw[left.byte_range()].into(),
            value: value.into(),
        });
    }
    let name = &raw[left.byte_range()];
    if left.kind() != "identifier"
        || !names.contains(name)
        || right.kind() != "call_expression"
        || right.child_by_field_name("function")?.kind() != "identifier"
    {
        return None;
    }
    Some(Fact::Assignment {
        name: name.into(),
        call: raw[right.byte_range()].into(),
    })
}

// Bind only an entire, simple multi-line C signature. The location of the
// opening brace comes from the compound statement, not a textual search.
fn signature(
    m: &Material,
    raw: &str,
    function: Node<'_>,
    body: Node<'_>,
) -> Option<BTreeMap<usize, Fact>> {
    let first = function.start_position().row + 1;
    let last = body.start_position().row + 1;
    if first < m.start_line
        || last <= first + 1
        || last - first > 12
        || last - m.start_line >= m.code.len()
        || function.named_child_count() != 3
    {
        return None;
    }
    let ty = function.child_by_field_name("type")?;
    if !matches!(
        ty.kind(),
        "primitive_type" | "type_identifier" | "sized_type_specifier"
    ) {
        return None;
    }
    let mut decl = function.child_by_field_name("declarator")?;
    if decl.kind() == "pointer_declarator" && decl.named_child_count() == 1 {
        decl = decl.child_by_field_name("declarator")?;
    }
    if decl.kind() != "function_declarator"
        || decl.start_position().row != first
        || decl.named_child_count() != 2
    {
        return None;
    }
    let name = decl.child_by_field_name("declarator")?;
    let params = decl.child_by_field_name("parameters")?;
    if name.kind() != "identifier"
        || &raw[name.byte_range()] != m.symbol
        || params.end_position().row + 1 != last
    {
        return None;
    }
    let header = raw.get(function.start_byte()..=body.start_byte())?;
    if header
        .lines()
        .zip(&m.code[first - m.start_line..])
        .any(|(a, b)| a.trim() != b.trim() || a.len() > 180)
    {
        return None;
    }
    let result = header.lines().next()?.trim();
    if !result
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '*' | ' ' | '\t'))
    {
        return None;
    }
    let mut groups = BTreeMap::<usize, Vec<String>>::new();
    let mut cursor = params.walk();
    for param in params.named_children(&mut cursor) {
        if param.kind() != "parameter_declaration"
            || param.start_position().row != param.end_position().row
        {
            return None;
        }
        let mut id = param.child_by_field_name("declarator")?;
        while id.kind() == "pointer_declarator" {
            id = id.child_by_field_name("declarator")?;
        }
        if id.kind() != "identifier" {
            return None;
        }
        groups
            .entry(param.start_position().row + 1)
            .or_default()
            .push(raw[id.byte_range()].into());
    }
    let mut facts = BTreeMap::new();
    facts.insert(
        first,
        Fact::ResultType {
            function: m.symbol.clone(),
            ty: result.into(),
            body_line: last,
        },
    );
    for line in first + 1..=last {
        facts.insert(
            line,
            Fact::Parameters {
                names: groups.remove(&line)?,
                opens_body: line == last,
            },
        );
    }
    Some(facts)
}

#[cfg(test)]
pub(super) fn collect(m: &Material, raw: &str) -> Option<BTreeMap<usize, Fact>> {
    with_definition(m, raw, |_, _, _| {})
}

pub(super) fn with_definition(m: &Material, raw: &str, inspect: impl FnOnce(Node<'_>, &[symbols::Site], &tree_sitter::Tree)) -> Option<BTreeMap<usize, Fact>> {
    if graph_language(&m.source_path).ok()? != "c" || m.code.is_empty() {
        return None;
    }
    let source = Source {
        path: m.source_path.clone(),
        symbol: m.symbol.clone(),
        start: m.start_line,
        end: m.start_line.checked_add(m.code.len() - 1)?,
        definition: None,
    };
    let sites = symbols::index("c", raw).ok()?;
    let site = defining_site(&sites, &source)?;
    let tree = return_facts::parse_c(raw)?;
    let function = site.syntax_node(&tree)?;
    if function.kind() != "function_definition" {
        return None;
    }
    inspect(function, &sites, &tree);
    let body = function.child_by_field_name("body")?;
    // A type macro may confuse the signature parser. In that case bind
    // only complete declarations in a separately valid body.
    if body.kind() != "compound_statement" || body.has_error() {
        return None;
    }
    let mut names = BTreeSet::new();
    let mut facts = if function.has_error() {
        BTreeMap::new()
    } else {
        signature(m, raw, function, body).unwrap_or_default()
    };
    // A block-local declaration is self-contained. Never export its name
    // to the function-level use-site analysis or infer a branch was taken.
    let mut pending = argument_paths::children(body)?;
    pending.reverse();
    while let Some(stmt) = pending.pop() {
        let direct = stmt.parent() == Some(body);
        if matches!(
            stmt.kind(),
            "compound_statement"
                | "if_statement"
                | "else_clause"
                | "while_statement"
                | "do_statement"
                | "for_statement"
        ) {
            pending.extend(argument_paths::children(stmt)?.into_iter().rev());
            continue;
        }
        if (!direct || function.has_error())
            && (stmt.kind() != "declaration" || stmt.parent()?.kind() != "compound_statement")
        {
            continue;
        }
        let line = stmt.start_position().row + 1;
        if !(source.start..=source.end).contains(&line) || stmt.end_position().row + 1 != line {
            continue;
        }
        let text = &raw[stmt.byte_range()];
        if m.code[line - source.start].trim() != text
            || text.len() > 160
            || text.contains(['"', '\'', '`'])
            || text.contains("/*")
        {
            continue;
        }
        let fact = if stmt.kind() == "declaration" {
            declaration(stmt, raw)
        } else {
            use_site(stmt, raw, &names)
        };
        if let Some(fact) = fact {
            if direct {
                if let Fact::Declaration { name, .. } = &fact {
                    names.insert(name.clone());
                }
            }
            facts.insert(line, fact);
        }
    }
    Some(facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_declarations_do_not_escape_or_infer_branch_execution() {
        let raw = "void *alloc(int n) {
 if (n) {
 size_t bytes = capacity(n);
 int skip = next(n++);
 }
 return bytes;
}";
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 2;
        m.code = raw.lines().skip(1).take(5).map(str::to_owned).collect();
        let facts = collect(&m, raw).unwrap();
        assert_eq!(facts.keys().copied().collect::<Vec<_>>(), [3]);
        assert!(facts[&3]
            .note()
            .contains("bytes，用 capacity(n) 的值初始化"));
        let decorated = format!("ALWAYS_INLINE {raw}");
        let decorated_facts = collect(&m, &decorated).unwrap();
        assert_eq!(decorated_facts[&3].note(), facts[&3].note());
        let broken = raw.replace("return bytes;", "return (;");
        assert!(collect(&m, &broken).is_none());
        m.code[1] = "size_t bytes = capacity(0);".into();
        assert!(collect(&m, raw).unwrap().is_empty());
    }

    #[test]
    fn flag_stores_do_not_infer_the_outcome_of_a_preceding_call() {
        let raw = "void alloc(void) {\n fill();\n state->done[i] = true;\n state->done[i++] = false;\n state.enabled = false;\n}";
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 1;
        m.code = raw.lines().map(str::to_owned).collect();
        let facts = collect(&m, raw).unwrap();
        assert_eq!(facts.keys().copied().collect::<Vec<_>>(), [3, 5]);
        assert!(facts[&3].note().contains("state->done[i] 设为 true"));
        assert!(facts[&5].note().contains("state.enabled 设为 false"));
    }

    #[test]
    fn multi_line_header_binds_parameters_to_their_own_rows_only() {
        let raw = "void *\nalloc(int count,\n    void *buffer, int size,\n    int *status) {\n return buffer;\n}";
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 1;
        m.code = raw.lines().map(str::to_owned).collect();
        let facts = collect(&m, raw).unwrap();
        assert_eq!(facts.len(), 4);
        assert!(facts[&1].note().contains("void *。函数体从第 4 行"));
        assert!(facts[&3].note().contains("buffer、size"));
        assert!(!facts[&3].note().contains("status"));
        assert!(facts[&4].note().contains("左花括号开始函数体"));
        m.code.pop();
        m.code.pop();
        m.code.pop();
        assert!(collect(&m, raw).unwrap().is_empty());
    }

    #[test]
    fn only_direct_complete_statements_in_the_pinned_scope_are_bound() {
        let raw = "void *alloc(void) {\n void *item;\n int limit = 2;\n int a, b;\n int (*callback)(int);\n static int state;\n { int item; item = next(); }\n state = read();\n item = fetch(limit);\n return item;\n}\n";
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 2;
        m.code = raw.lines().skip(1).take(9).map(str::to_owned).collect();
        let facts = collect(&m, raw).unwrap();
        assert_eq!(facts.keys().copied().collect::<Vec<_>>(), [2, 3, 9, 10]);
        assert!(facts[&2].note().contains("void *"));
        assert!(facts[&3].note().contains("用 2 的值初始化"));
        assert!(facts[&9].note().contains("fetch(limit)"));
        assert!(facts[&10].note().contains("item 的当前值"));
        m.code[0] = " void *other;".into();
        assert_eq!(collect(&m, raw).unwrap().len(), 1);
        m.symbol = "other".into();
        assert!(collect(&m, raw).is_none());
    }
}
