//! Only report a syntactic field read/write pair, never runtime aliasing.
//! A lookup that cannot inspect every candidate supplies no evidence.
use super::*;

fn definitions(cwd: &Path, revision: &str, names: [&str; 2]) -> Option<[SupportingEvidence; 2]> {
    if revision.len() < 40
        || !revision.bytes().all(|b| b.is_ascii_hexdigit())
        || names[0] == names[1]
        || !names.iter().all(|s| identifier(s))
    {
        return None;
    }
    let paths = git(
        cwd,
        &[
            "grep", "-l", "-z", "-w", "-F", "-e", names[0], "-e", names[1], revision, "--", "*.c",
            "*.h",
        ],
    )
    .ok()?;
    let mut budget = 2 * 1024 * 1024;
    let mut found = [None, None];
    for (i, item) in std::str::from_utf8(&paths)
        .ok()?
        .split_terminator('\0')
        .enumerate()
    {
        if i >= 12 {
            return None;
        }
        let path = item.strip_prefix(revision)?.strip_prefix(':')?;
        let raw = pinned_source_text(cwd, revision, path, budget).ok()?;
        budget = budget.checked_sub(raw.len())?;
        let sites = symbols::index("c", &raw).ok()?;
        for (name, slot) in names.into_iter().zip(&mut found) {
            if !sites
                .iter()
                .any(|s| s.kind == Kind::Definition && s.name == name)
            {
                continue;
            }
            if slot.is_some() {
                return None;
            }
            *slot = Some(call_facts::unique_definition(&raw, &sites, path, name)?);
        }
    }
    let [a, b] = found;
    Some([a?, b?])
}

struct Access {
    ty: String,
    field: String,
    at: Value,
}

fn access(def: &SupportingEvidence, write: bool, caller: &str) -> Option<Access> {
    let source = &def.source;
    let raw = def.code.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let func = return_facts::definition(&tree, &raw, &source.symbol)?;
    let text = |n: Node<'_>| &raw[n.byte_range()];
    let decl = func.child_by_field_name("declarator")?;
    if source.path != caller
        && source.path.ends_with(".c")
        && crate::learn_cite::contains_word(&raw[..decl.start_byte()], "static")
    {
        return None;
    }
    let params = decl.child_by_field_name("parameters")?;
    if params.named_child_count() != if write { 2 } else { 1 } {
        return None;
    }
    let first = params.named_child(0)?;
    let ty = text(first.child_by_field_name("type")?);
    let ptr = first.child_by_field_name("declarator")?;
    let id = ptr.child_by_field_name("declarator")?;
    if ptr.kind() != "pointer_declarator" || id.kind() != "identifier" {
        return None;
    }
    let body = func.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let last = body
        .named_children(&mut cursor)
        .filter(|n| !n.is_extra())
        .last()?;
    let expr = last.named_child(0)?;
    let field = if write {
        if last.kind() != "expression_statement"
            || expr.kind() != "assignment_expression"
            || text(expr.child_by_field_name("operator")?) != "="
        {
            return None;
        }
        let value = params.named_child(1)?.child_by_field_name("declarator")?;
        let mut rhs = expr.child_by_field_name("right")?;
        if rhs.kind() == "cast_expression" {
            rhs = rhs.child_by_field_name("value")?;
        }
        if value.kind() != "identifier" || rhs.kind() != "identifier" || text(value) != text(rhs) {
            return None;
        }
        expr.child_by_field_name("left")?
    } else {
        if body.named_child_count() != 1 || last.kind() != "return_statement" {
            return None;
        }
        expr
    };
    if field.kind() != "field_expression"
        || text(field.child_by_field_name("argument")?) != text(id)
        || text(field.child_by_field_name("operator")?) != "->"
    {
        return None;
    }
    let mut at = location(
        source.start + last.start_position().row,
        source.start + last.end_position().row,
        text(last),
    );
    at["path"] = json!(source.path);
    at["symbol"] = json!(source.symbol);
    Some(Access {
        ty: ty.to_owned(),
        field: text(field.child_by_field_name("field")?).to_owned(),
        at,
    })
}

pub(super) fn pair(cwd: &Path, m: &Material, reader: &str, writer: &str) -> Option<Value> {
    let [getter, setter] = definitions(cwd, &m.revision, [reader, writer])?;
    let read = access(&getter, false, &m.source_path)?;
    let write = access(&setter, true, &m.source_path)?;
    if read.ty != write.ty || read.field != write.field {
        return None;
    }
    Some(json!({"type":read.ty,"field":read.field,"read":read.at,"write":write.at}))
}
