//! Local C statements in the pinned function. These facts describe syntax,
//! not execution, storage allocation, aliasing or reaching definitions.
use super::*;
use tree_sitter::Node;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Fact {
    Declaration {
        name: String,
        ty: String,
        initializer: Option<String>,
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
        if !matches!(
            value.kind(),
            "field_expression" | "identifier" | "number_literal" | "null"
        ) {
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

pub(super) fn collect(m: &Material, raw: &str) -> Option<BTreeMap<usize, Fact>> {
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
    if function.kind() != "function_definition" || function.has_error() {
        return None;
    }
    let body = function.child_by_field_name("body")?;
    let mut names = BTreeSet::new();
    let mut facts = BTreeMap::new();
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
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
            if let Fact::Declaration { name, .. } = &fact {
                names.insert(name.clone());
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
