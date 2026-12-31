//! Local statements in the pinned function. These facts describe syntax,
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
    CallbackReturn {
        callee: String,
        value: String,
        callback: String,
        definition_line: usize,
    },
    BooleanReturn {
        value: bool,
    },
    ReturnExpression {
        expression: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<ReturnBranch>,
    },
    Return {
        name: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct ReturnBranch {
    line: usize,
    when_true: bool,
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
            Self::CallbackReturn { callee, value, callback, .. } => format!(
                "把 {value} 的值和函数 {callback} 的地址传给 {callee}，直接返回调用结果。取地址时不会执行 {callback}。"
            ),
            Self::BooleanReturn { value } => {
                format!("执行到本行时，return 语句的返回表达式为 {value}。")
            }
            Self::ReturnExpression { expression, branch } => {
                let prefix = branch
                    .as_ref()
                    .map(|b| {
                        let arm = if b.when_true { "成立" } else { "不成立" };
                        format!("本行位于第 {} 行判断的{arm}分支。", b.line)
                    })
                    .unwrap_or_default();
                format!("{prefix}执行到本行时，return 语句的返回表达式为 {expression}。")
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

// Match a complete primary row, including its byte columns. Do not follow
// returns into nested functions, closures, macros or arbitrary expressions.
fn return_rows(m: &Material, raw: &str, lang: &str, body: Node<'_>) -> BTreeMap<usize, Fact> {
    let mut facts = BTreeMap::new();
    if body.has_error() || m.start_line == 0 {
        return facts;
    }
    for (offset, row) in m.code.iter().enumerate() {
        let line = m.start_line + offset;
        if !row.trim_start().starts_with("return") {
            continue;
        }
        let start = tree_sitter::Point::new(line - 1, row.len() - row.trim_start().len());
        let end = tree_sitter::Point::new(line - 1, row.trim_end().len());
        let Some(mut stmt) = body.named_descendant_for_point_range(start, end) else {
            continue;
        };
        if stmt.start_position() != start
            || stmt.end_position() != end
            || &raw[stmt.byte_range()] != row.trim()
        {
            continue;
        }
        if lang == "rust" && stmt.kind() == "expression_statement" {
            let Some(expr) = stmt.named_child(0) else {
                continue;
            };
            stmt = expr;
        }
        let Some(value) = return_facts::branches::literal_return(raw, lang, stmt) else {
            continue;
        };
        let mut child = stmt;
        let mut parent = stmt.parent();
        let mut branch = None;
        while let Some(node) = parent {
            if node == body {
                let fact = match (value, branch) {
                    ("true" | "True", None) => Fact::BooleanReturn { value: true },
                    ("false" | "False", None) => Fact::BooleanReturn { value: false },
                    (expression, branch) => Fact::ReturnExpression {
                        expression: expression.into(),
                        branch,
                    },
                };
                facts.insert(line, fact);
                break;
            }
            if !matches!(
                node.kind(),
                "block"
                    | "compound_statement"
                    | "statement_block"
                    | "statement_list"
                    | "if_statement"
                    | "if_expression"
                    | "else_clause"
                    | "elif_clause"
                    | "expression_statement"
            ) {
                break;
            }
            if branch.is_none() && matches!(node.kind(), "if_statement" | "if_expression") {
                let guard = node.start_position().row + 1;
                // Record only the immediate arm, not a sufficient condition
                // for reaching it. An elif chain is not a binary else.
                if guard >= m.start_line
                    && guard < line
                    && node
                        .child_by_field_name("condition")
                        .is_some_and(|c| c.end_position().row + 1 < line)
                    && !argument_paths::children(node)
                        .is_some_and(|v| v.iter().any(|n| n.kind() == "elif_clause"))
                {
                    let yes = node.child_by_field_name("consequence") == Some(child);
                    if yes || node.child_by_field_name("alternative") == Some(child) {
                        branch = Some(ReturnBranch {
                            line: guard,
                            when_true: yes,
                        });
                    }
                }
            }
            child = node;
            parent = node.parent();
        }
    }
    facts
}

#[cfg(test)]
pub(super) fn collect(m: &Material, raw: &str) -> Option<BTreeMap<usize, Fact>> {
    with_definition(m, raw, |_, _, _| {})
}

// Bind only an unambiguous single-statement wrapper. An address expression
// alone cannot tell a function from a local variable or a function pointer.
pub(super) fn callback_return(
    raw: &str,
    function: Node<'_>,
    body: Node<'_>,
    sites: &[symbols::Site],
    tree: &tree_sitter::Tree,
) -> Option<(usize, Fact)> {
    let statements = argument_paths::children(body)?;
    let [ret] = statements.as_slice() else {
        return None;
    };
    if ret.kind() != "return_statement" || ret.start_position().row != ret.end_position().row {
        return None;
    }
    let call = ret.named_child(0)?;
    if call.kind() != "call_expression" {
        return None;
    }
    let callee = call.child_by_field_name("function")?;
    let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
    let [value, address] = args.as_slice() else {
        return None;
    };
    if callee.kind() != "identifier"
        || value.kind() != "identifier"
        || address.kind() != "pointer_expression"
        || !raw[address.byte_range()].starts_with('&')
    {
        return None;
    }
    let name = address.child_by_field_name("argument")?;
    if name.kind() != "identifier" {
        return None;
    }
    let callback = &raw[name.byte_range()];
    let header = &raw[function.start_byte()..body.start_byte()];
    if crate::learn_cite::contains_word(header, callback) {
        return None;
    }
    let mut definitions = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == callback);
    let definition = definitions.next()?;
    if definitions.next().is_some()
        || definition.end >= function.start_position().row + 1
        || definition.syntax_node(tree)?.kind() != "function_definition"
    {
        return None;
    }
    Some((
        ret.start_position().row + 1,
        Fact::CallbackReturn {
            callee: raw[callee.byte_range()].to_owned(),
            value: raw[value.byte_range()].to_owned(),
            callback: callback.into(),
            definition_line: definition.start,
        },
    ))
}

pub(super) fn forwarded_callback(m: &Material) -> Option<(&str, &str, &str)> {
    m.local_facts.values().find_map(|f| match f {
        Fact::CallbackReturn {
            callee,
            value,
            callback,
            ..
        } => Some((callee.as_str(), value.as_str(), callback.as_str())),
        _ => None,
    })
}

pub(super) fn with_definition(
    m: &Material,
    raw: &str,
    inspect: impl FnOnce(Node<'_>, &[symbols::Site], &tree_sitter::Tree),
) -> Option<BTreeMap<usize, Fact>> {
    if m.code.is_empty() {
        return None;
    }
    let source = Source {
        path: m.source_path.clone(),
        symbol: m.symbol.clone(),
        start: m.start_line,
        end: m.start_line.checked_add(m.code.len() - 1)?,
        definition: None,
    };
    let lang = graph_language(&m.source_path).ok()?;
    let shared = shared_statements::supports(&m.source_path);
    let (sites, tree) = if shared {
        shared_statements::parse(&m.source_path, raw)?
    } else {
        if !m
            .code
            .iter()
            .any(|line| line.trim_start().starts_with("return"))
        {
            return None;
        }
        (
            symbols::index(lang, raw).ok()?,
            source_snapshot::parse(lang, raw)?,
        )
    };
    let site = defining_site(&sites, &source)?;
    let function = site.syntax_node(&tree)?;
    if shared {
        inspect(function, &sites, &tree);
    }
    let body = function.child_by_field_name("body")?;
    let returns = return_rows(m, raw, lang, body);
    if lang != "c" || function.kind() != "function_definition" {
        return (!returns.is_empty()).then_some(returns);
    }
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
    facts.extend(returns);
    if let Some((line, fact)) = callback_return(raw, function, body, &sites, &tree) {
        if (source.start..=source.end).contains(&line)
            && raw.lines().nth(line - 1).map(str::trim) == Some(m.code[line - source.start].trim())
        {
            facts.insert(line, fact);
        }
    }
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
    fn article_boolean_notes_and_prose_share_the_pinned_line() {
        let c = "bool run(bool x) {\n if(x) {\n  return true;\n }\n return false;\n}";
        let js = "function run(x) {\n if(x) {\n  return true;\n }\n return false;\n}";
        for (path, code) in [
            ("unit.c", c),
            ("unit.cpp", c),
            ("unit.js", js),
            ("unit.ts", js),
            ("unit.tsx", js),
            (
                "unit.rs",
                "fn run(x: bool) -> bool {\n if x {\n  return true;\n }\n return false;\n}",
            ),
            (
                "unit.go",
                "func run(x bool) bool {\n if x {\n  return true\n }\n return false\n}",
            ),
            (
                "unit.py",
                "def run(x):\n    if x:\n        return True\n\n    return False",
            ),
        ] {
            let raw = format!("\n\n{code}");
            let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
            m.source_path = path.into();
            m.symbol = "run".into();
            m.start_line = 5;
            m.code = raw.lines().skip(4).take(3).map(str::to_owned).collect();
            m.local_facts = collect(&m, &raw).unwrap_or_else(|| panic!("{path}"));
            for (line, value) in [(5, true), (7, false)] {
                assert!(
                    matches!(m.local_facts.get(&line),Some(Fact::BooleanReturn{value:v}) if *v==value),
                    "{path}:{line}"
                );
                let note = article_batches::derived_note(&m, line).unwrap();
                assert!(note.contains(&value.to_string()));
                assert!(article_contract::note_error(&m, line, &note).is_none());
                let bad = format!("第 {line} 行返回 {}", !value);
                assert!(
                    article_contract::prose_error(&m, &bad)
                        .unwrap()
                        .contains("矛盾")
                );
                assert!(
                    article_contract::note_error(&m, line, &bad)
                        .unwrap()
                        .contains("矛盾")
                );
                assert!(
                    article_contract::prose_error(&m, &format!("第 {line} 行返回 {value}"))
                        .is_none()
                );
                assert!(
                    return_facts::branches::article_conflict(&m, &format!("{bad}？")).is_none()
                );
            }
            m.supporting_evidence.push(serde_json::from_value(json!({
                "source":{"path":"other.c","symbol":"other","start":5,"end":5},"code":["return false;"]
            })).unwrap());
            assert!(return_facts::branches::article_conflict(&m, "第 5 行返回 false").is_none());
            m.code[0] = "return false;".into();
            assert!(!collect(&m, &raw).unwrap_or_default().contains_key(&5));
        }
    }

    #[test]
    fn return_operands_bind_the_cited_arm_without_predicting_runtime_conversions() {
        let raw = "unsigned run(int x) {\n if (x) {\n  return -1;\n } else {\n  return (0);\n }\n}";
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.source_path = "unit.c".into();
        m.symbol = "run".into();
        m.start_line = 2;
        m.code = raw.lines().skip(1).take(5).map(str::to_owned).collect();
        m.local_facts = collect(&m, raw).unwrap();
        for (line, literal, arm) in [(3, "-1", true), (5, "0", false)] {
            let serialized = json!(&m.local_facts[&line]);
            assert_eq!(serialized["expression"], literal);
            assert_eq!(serialized["branch"], json!({"line":2,"when_true":arm}));
            let note = article_batches::derived_note(&m, line).unwrap();
            assert!(
                article_contract::note_error(&m, line, &note).is_none(),
                "{note}"
            );
            assert!(article_contract::note_error(&m, line, "返回某个值").is_some());
        }
        let conflict = |text| return_facts::branches::article_conflict(&m, text);
        for bad in [
            "第 3 行 return 1",
            "第 5 行返回表达式为 -1",
            "第 3 行 return -1。第 5 行 return NULL",
        ] {
            assert!(conflict(bad).is_some(), "{bad}");
        }
        for ok in [
            "第 3 行 return -1",
            "第 3 行返回 4294967295",
            "第 5 行返回 NULL",
            "第 3 行 return 0？",
            "第 3 行 return -1 + n",
        ] {
            assert!(conflict(ok).is_none(), "{ok}");
        }
        for expr in ["0x10", "017", "1u", "x + 1", "next()", "-0"] {
            let other = raw.replace("-1", expr);
            m.code = other.lines().skip(1).take(5).map(str::to_owned).collect();
            assert!(!collect(&m, &other).unwrap().contains_key(&3), "{expr}");
        }
    }

    #[test]
    fn return_operands_keep_language_specific_null_spelling() {
        for (path, code, literal) in [
            ("unit.c", "void *run(void) {\n return NULL;\n}", "NULL"),
            ("unit.cpp", "int *run() {\n return nullptr;\n}", "nullptr"),
            ("unit.go", "func run() *int {\n return nil\n}", "nil"),
            ("unit.py", "def run():\n    return None", "None"),
            ("unit.js", "function run() {\n return null;\n}", "null"),
            ("unit.ts", "function run() {\n return null;\n}", "null"),
            ("unit.tsx", "function run() {\n return null;\n}", "null"),
            ("unit.rs", "fn run() -> i32 {\n return -7;\n}", "-7"),
        ] {
            let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
            m.source_path = path.into();
            m.symbol = "run".into();
            m.start_line = 2;
            m.code = vec![code.lines().nth(1).unwrap().to_owned()];
            m.local_facts = collect(&m, code).unwrap_or_else(|| panic!("{path}"));
            assert_eq!(json!(&m.local_facts[&2])["expression"], literal, "{path}");
            assert!(
                article_contract::prose_error(&m, "第 2 行 return 42")
                    .unwrap()
                    .contains("矛盾")
            );
            assert!(
                return_facts::branches::article_conflict(&m, &format!("第 2 行 return {literal}"))
                    .is_none()
            );
        }
    }

    #[test]
    fn boolean_notes_skip_nested_functions_and_partial_statements() {
        let raw = "function run(x) {\n function inner() {\n  return true;\n }\n if (x) return true;\n return inner();\n}";
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.source_path = "unit.js".into();
        m.symbol = "run".into();
        m.start_line = 1;
        m.code = raw.lines().map(str::to_owned).collect();
        assert!(collect(&m, raw).unwrap_or_default().is_empty());
    }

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
        assert!(
            facts[&3]
                .note()
                .contains("bytes，用 capacity(n) 的值初始化")
        );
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
    fn address_argument_requires_a_unique_unshadowed_function() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 3;
        let line = " return dispatch(size, &slow);";
        m.code = vec![line.into()];
        let run = |definition: &str, args: &str| {
            let raw = format!("{definition}\nvoid *alloc({args}) {{\n{line}\n}}");
            collect(&m, &raw).unwrap().remove(&3).map(|f| f.note())
        };
        let def = "void *slow(int size) { return 0; }";
        assert!(run(def, "int size").unwrap().contains("函数 slow 的地址"));
        assert!(run(def, "int size, int slow").is_none());
        assert!(run("int slow;", "int size").is_none());
        assert!(run(&format!("{def} {def}"), "int size").is_none());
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
