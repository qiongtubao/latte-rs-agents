//! Trace a direct table[i].member initializer to a documented C field.
//! This is pinned source evidence, not a preprocessor or alias analysis.
use super::*;
use tree_sitter::Node;

struct Read {
    table: String,
    member: String,
    local: String,
    at: Value,
}

fn span(node: Node<'_>, raw: &str) -> Value {
    json!({"start": node.start_position().row + 1, "end": node.end_position().row + 1,
        "code": &raw[node.byte_range()]})
}

fn read(stmt: Node<'_>, raw: &str) -> Option<Read> {
    if stmt.kind() != "declaration"
        || stmt.named_child_count() != 2
        || stmt.has_error()
        || stmt.byte_range().len() > 256
    {
        return None;
    }
    let init = stmt.child_by_field_name("declarator")?;
    let id = init.child_by_field_name("declarator")?;
    let field = init.child_by_field_name("value")?;
    let sub = field.child_by_field_name("argument")?;
    let base = sub.child_by_field_name("argument")?;
    if id.kind() != "identifier"
        || field.kind() != "field_expression"
        || &raw[field.child_by_field_name("operator")?.byte_range()] != "."
        || sub.kind() != "subscript_expression"
        || base.kind() != "identifier"
    {
        return None;
    }
    let table = &raw[base.byte_range()];
    let member = &raw[field.child_by_field_name("field")?.byte_range()];
    if !identifier(table) || !identifier(member) {
        return None;
    }
    Some(Read {
        table: table.into(),
        member: member.into(),
        local: raw[id.byte_range()].into(),
        at: span(stmt, raw),
    })
}

fn reads(m: &Material, raw: &str) -> Option<Vec<Read>> {
    if graph_language(&m.source_path).ok()? != "c" || m.code.is_empty() {
        return None;
    }
    let sites = symbols::index("c", raw).ok()?;
    let tree = return_facts::parse_c(raw)?;
    let mut ranges = vec![(
        m.symbol.as_str(),
        m.start_line,
        m.start_line.checked_add(m.code.len() - 1)?,
    )];
    // The writer can also see complete helper definitions in calculation_origins.
    if let Some(producers) = m
        .calculation_origins
        .as_ref()
        .and_then(|v| v["producers"].as_object())
    {
        for (name, row) in producers {
            let def = &row["definition"];
            let Some(start) = def["start"].as_u64() else {
                continue;
            };
            ranges.push((
                name,
                start as usize,
                def["end"].as_u64().unwrap_or(start) as usize,
            ));
        }
    }
    let global = globals(tree.root_node());
    let mut out = Vec::new();
    for (name, start, end) in ranges {
        let source = Source {
            symbol: name.into(),
            path: m.source_path.clone(),
            start,
            end,
            definition: None,
        };
        let Some(function) = defining_site(&sites, &source).and_then(|s| s.syntax_node(&tree))
        else {
            continue;
        };
        if function.has_error() {
            continue;
        }
        let Some(body) = function.child_by_field_name("body") else {
            continue;
        };
        let mut cursor = body.walk();
        for stmt in body.named_children(&mut cursor) {
            if stmt.start_position().row + 1 < start || stmt.end_position().row + 1 > end {
                continue;
            }
            let Some(item) = read(stmt, raw) else {
                continue;
            };
            // A parameter or earlier local can shadow an external table.
            if crate::learn_cite::contains_word(
                &raw[function.start_byte()..stmt.start_byte()],
                &item.table,
            ) {
                continue;
            }
            if global.iter().any(|n| {
                matches!(
                    n.kind(),
                    "declaration" | "preproc_def" | "preproc_function_def"
                ) && crate::learn_cite::contains_word(&raw[n.byte_range()], &item.table)
            }) {
                continue;
            }
            out.push(item);
        }
    }
    Some(out)
}

// Look only at file-scope declarations. Do not mix in local arrays or
// members of an unrelated struct with the same spelling.
fn globals(root: Node<'_>) -> Vec<Node<'_>> {
    let mut todo = vec![root];
    let mut result = Vec::new();
    while let Some(node) = todo.pop() {
        match node.kind() {
            "translation_unit" | "preproc_ifdef" | "preproc_if" | "preproc_else"
            | "preproc_elif" => {
                let mut cursor = node.walk();
                todo.extend(node.named_children(&mut cursor));
            }
            "declaration"
            | "type_definition"
            | "struct_specifier"
            | "preproc_def"
            | "preproc_function_def" => result.push(node),
            _ => {}
        }
    }
    result
}

fn documented(raw: &str, nodes: &[Node<'_>], item: &Read) -> Option<Value> {
    let text = |n: Node<'_>| &raw[n.byte_range()];
    let mut candidates = nodes.iter().copied().filter(|n| {
        n.kind() == "declaration" && crate::learn_cite::contains_word(text(*n), &item.table)
    });
    let decl = candidates.next()?;
    if candidates.next().is_some()
        || decl.has_error()
        || decl.byte_range().len() > 256
        || !decl
            .named_child(0)
            .is_some_and(|node| node.kind() == "storage_class_specifier" && text(node) == "extern")
        || nodes.iter().any(|n| {
            matches!(n.kind(), "preproc_def" | "preproc_function_def")
                && n.child_by_field_name("name")
                    .is_some_and(|name| text(name) == item.table)
        })
    {
        return None;
    }
    let array = decl.child_by_field_name("declarator")?;
    let ty = decl.child_by_field_name("type")?;
    if array.kind() != "array_declarator"
        || text(array.child_by_field_name("declarator")?) != item.table
        || ty.kind() != "type_identifier"
    {
        return None;
    }
    let mut aliases = nodes.iter().copied().filter(|n| {
        n.kind() == "type_definition"
            && n.child_by_field_name("declarator")
                .is_some_and(|id| text(id) == text(ty))
    });
    let alias = aliases.next()?;
    if alias.named_child_count() != 2
        || aliases.next().is_some()
        || alias.has_error()
        || alias.child_by_field_name("declarator")?.kind() != "type_identifier"
    {
        return None;
    }
    let spec = alias.child_by_field_name("type")?;
    if spec.kind() != "struct_specifier" {
        return None;
    }
    let structure = if spec.child_by_field_name("body").is_some() {
        spec
    } else {
        let tag = text(spec.child_by_field_name("name")?);
        let mut defs = nodes.iter().copied().filter(|n| {
            n.kind() == "struct_specifier"
                && n.child_by_field_name("name")
                    .is_some_and(|id| text(id) == tag)
                && n.child_by_field_name("body").is_some()
        });
        let def = defs.next()?;
        if defs.next().is_some() {
            return None;
        }
        def
    };
    let body = structure.child_by_field_name("body")?;
    if body.has_error() {
        return None;
    }
    let mut cursor = body.walk();
    let mut field = None;
    for child in body.named_children(&mut cursor) {
        if child.kind() == "comment" {
            continue;
        }
        if child.kind() != "field_declaration" {
            return None;
        }
        if child
            .child_by_field_name("declarator")
            .is_some_and(|id| id.kind() == "field_identifier" && text(id) == item.member)
        {
            if field.is_some() || child.named_child_count() != 2 {
                return None;
            }
            field = Some(child);
        }
    }
    let field = field?;
    let comment = field.prev_named_sibling()?;
    if comment.kind() != "comment"
        || comment.end_position().row + 1 != field.start_position().row
        || comment.byte_range().len() > 480
        || field.byte_range().len() > 200
        || !raw[comment.end_byte()..field.start_byte()]
            .trim()
            .is_empty()
        || !raw[..comment.start_byte()]
            .rsplit('\n')
            .next()?
            .trim()
            .is_empty()
    {
        return None;
    }
    Some(
        json!({"table_declaration":span(decl,raw),"element_type":text(ty),
        "typedef_line":alias.start_position().row+1,"struct_line":structure.start_position().row+1,
        "field":span(field,raw),"field_comment":span(comment,raw)}),
    )
}

fn resolve(cwd: &Path, m: &Material, item: &Read) -> Option<Value> {
    let hits = git(
        cwd,
        &[
            "grep",
            "-l",
            "-z",
            "-F",
            "-w",
            "-e",
            &item.table,
            &m.revision,
            "--",
            "*.h",
        ],
    )
    .ok()?;
    let mut remaining = 1024 * 1024;
    let mut found = None;
    for (index, hit) in std::str::from_utf8(&hits)
        .ok()?
        .split_terminator('\0')
        .enumerate()
    {
        if index >= 12 {
            return None;
        }
        let path = hit.strip_prefix(&m.revision)?.strip_prefix(':')?;
        let raw = pinned_source_text(cwd, &m.revision, path, remaining).ok()?;
        remaining = remaining.checked_sub(raw.len())?;
        let tree = return_facts::parse_c(&raw)?;
        let nodes = globals(tree.root_node());
        if !nodes.iter().any(|n| {
            matches!(
                n.kind(),
                "declaration" | "preproc_def" | "preproc_function_def"
            ) && crate::learn_cite::contains_word(&raw[n.byte_range()], &item.table)
        }) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let mut evidence = documented(&raw, &nodes, item)?;
        evidence["path"] = json!(path);
        found = Some(evidence);
    }
    let header = found?;
    Some(
        json!({"local":item.local,"read_path":m.source_path,"read":item.at,
        "table":item.table,"member":item.member,"header":header}),
    )
}

pub(super) fn may_read_table(m: &Material) -> bool {
    graph_language(&m.source_path).ok() == Some("c") && m.code.iter().any(|s| s.contains('['))
}

pub(super) fn collect(cwd: &Path, m: &Material, raw: &str) -> Option<Value> {
    if !matches!(m.revision.len(), 40 | 64)
        || !m.revision.bytes().all(|c| c.is_ascii_hexdigit())
        || (!may_read_table(m) && m.calculation_origins.is_none())
    {
        return None;
    }
    let mut rows = Vec::new();
    let mut budget = 3071; // Reserve the array delimiters and separators.
    for item in reads(m, raw)?.into_iter().take(3) {
        if let Some(row) = resolve(cwd, m, &item) {
            let size = compact(&row).ok()?.len() + 1;
            if size <= budget {
                budget -= size;
                rows.push(row);
            }
        }
    }
    (!rows.is_empty()).then(|| json!(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    const HEADER: &str = "#ifndef META_H\n#define META_H\ntypedef struct group group_t;\nstruct group {\n /* Number of regions. */\n unsigned count;\n};\nextern group_t groups[12];\n#endif\n";
    const CODE: &str =
        "unsigned alloc(unsigned i) {\n unsigned amount = groups[i].count;\n return amount;\n}\n";

    fn pin(dir: &Path) -> String {
        git(dir, &["add", "."]).unwrap();
        git(
            dir,
            &[
                "-c",
                "user.name=Book",
                "-c",
                "user.email=book@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "pin",
            ],
        )
        .unwrap();
        String::from_utf8(git(dir, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .into()
    }
    fn material() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 1;
        m.code = CODE.lines().map(String::from).collect();
        m
    }
    #[test]
    fn resolves_pinned_table_member_not_same_named_field_or_dirty_header() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q"]).unwrap();
        std::fs::write(dir.join("a.c"), CODE).unwrap();
        std::fs::write(dir.join("groups.h"), HEADER).unwrap();
        std::fs::write(
            dir.join("other.h"),
            "struct other {\n /* number of pages */\n unsigned count;\n};\n",
        )
        .unwrap();
        let mut m = material();
        m.revision = pin(dir);
        std::fs::write(dir.join("groups.h"), "dirty").unwrap();
        let evidence = collect(dir, &m, CODE).unwrap();
        assert_eq!(evidence[0]["local"], "amount");
        assert_eq!(evidence[0]["read"]["start"], 2);
        let h = &evidence[0]["header"];
        assert_eq!(h["element_type"], "group_t");
        assert_eq!(h["field_comment"]["code"], "/* Number of regions. */");
        assert_eq!(h["field"]["start"], 6);
        assert_eq!(h["table_declaration"]["start"], 8);
        std::fs::write(dir.join("groups.h"), HEADER).unwrap();
        std::fs::write(dir.join("duplicate.h"), HEADER).unwrap();
        m.revision = pin(dir);
        assert!(collect(dir, &m, CODE).is_none());
    }
    #[test]
    fn rejects_shadowed_table_and_detached_comments() {
        let m = material();
        let shadow = CODE.replace("unsigned i", "group_t *groups, unsigned i");
        assert!(reads(&m, &shadow).unwrap().is_empty());
        let item = reads(&m, CODE).unwrap().pop().unwrap();
        for header in [
            HEADER.replace("*/\n", "*/\n\n"),
            HEADER.replace("unsigned count;", "unsigned size;"),
            HEADER.replace("group_t groups", "other_t groups"),
        ] {
            let tree = return_facts::parse_c(&header).unwrap();
            assert!(documented(&header, &globals(tree.root_node()), &item).is_none());
        }
    }
}
