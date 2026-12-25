//! An ignored return value makes a call worth inspecting for side effects.
//! It does not prove a mutation. Keep the definition and its checks together.
use super::*;

pub(in crate::code2book) fn resolve(
    cwd: &Path,
    m: &Material,
    name: &str,
    remaining: &mut usize,
) -> Option<SupportingEvidence> {
    let hits = git(
        cwd,
        &[
            "grep",
            "-l",
            "-z",
            "-w",
            "-F",
            "-e",
            name,
            &m.revision,
            "--",
            "*.c",
            "*.h",
        ],
    )
    .ok()?;
    let paths = std::str::from_utf8(&hits).ok()?.strip_suffix('\0')?;
    if paths.split('\0').count() > 12 {
        return None;
    }
    let directive = regex::Regex::new(&format!(
        r"(?m)^[ \t]*#[ \t]*(?:define|undef)[ \t]+{name}\b"
    ))
    .ok()?;
    let mut found = None;
    for hit in paths.split('\0') {
        let path = hit.strip_prefix(&m.revision)?.strip_prefix(':')?;
        let raw = pinned_source_text(cwd, &m.revision, path, *remaining).ok()?;
        *remaining = remaining.checked_sub(raw.len())?;
        if directive.is_match(&raw) {
            return None;
        }
        let sites = symbols::index("c", &raw).ok()?;
        let Some(site) = sites
            .iter()
            .find(|s| s.kind == Kind::Definition && s.name == name)
        else {
            continue;
        };
        if found.is_some()
            || (path != m.source_path
                && path.ends_with(".c")
                && crate::learn_cite::contains_word(site.definition_header(&raw)?, "static"))
        {
            return None;
        }
        found = Some(unique_definition(&raw, &sites, path, name)?);
    }
    found
}

// Report assertion operands as source evidence, never as measured results.
// A branch can exit before reaching a check, and builds can disable it.
fn checks(def: &SupportingEvidence, arity: usize) -> Option<Vec<Value>> {
    let raw = def.code.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let func = return_facts::definition(&tree, &raw, &def.source.symbol)?;
    let params = argument_paths::parameters(func)?;
    let void = params.len() == 1 && &raw[params[0].byte_range()] == "void";
    if arity != if void { 0 } else { params.len() } {
        return None;
    }
    let mut assertions = vec![];
    for stmt in argument_paths::children(func.child_by_field_name("body")?)? {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(call) = stmt
            .named_child(0)
            .filter(|n| n.kind() == "call_expression")
        else {
            continue;
        };
        if &raw[call.child_by_field_name("function")?.byte_range()] != "assert" {
            continue;
        }
        let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
        if let [expr] = args.as_slice() {
            assertions.push(json!({"line":def.source.start+call.start_position().row,"condition":&raw[expr.byte_range()]}));
        }
    }
    Some(assertions)
}

pub(in crate::code2book) fn extend(
    cwd: &Path,
    raw: &str,
    source: &Source,
    m: &Material,
    calls: &mut Vec<Value>,
) -> Option<()> {
    if graph_language(&source.path).ok()? != "c"
        || m.revision.len() < 40
        || !m.revision.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, source)?;
    let tree = return_facts::parse_c(raw)?;
    let function = owner.syntax_node(&tree)?;
    if function.child_by_field_name("body")?.has_error() {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut remaining = 2 * 1024 * 1024;
    for site in sites
        .iter()
        .filter(|s| owner.contains_call(s) && source.start <= s.start && s.end <= source.end)
    {
        let name = site.name.as_str();
        if name == source.symbol
            || !identifier(name)
            || name == "assert"
            || calls.iter().any(|entry| entry["via"] == name)
            || m.supporting_evidence
                .iter()
                .any(|e| e.source.symbol == name)
        {
            continue;
        }
        let Some(call) = site.syntax_node(&tree) else {
            continue;
        };
        if call.child_by_field_name("function")?.kind() != "identifier"
            || call.parent()?.kind() != "expression_statement"
            || crate::learn_cite::contains_word(
                &raw[function.start_byte()..call.start_byte()],
                name,
            )
            || !seen.insert(name)
        {
            continue;
        }
        if seen.len() > 2 || remaining == 0 {
            break;
        }
        let arity = argument_paths::children(call.child_by_field_name("arguments")?)?.len();
        let Some(def) = resolve(cwd, m, name, &mut remaining) else {
            continue;
        };
        let Some(assertions) = checks(&def, arity) else {
            continue;
        };
        calls.push(
            json!({"via":name,"call_path":source.path,"call_line":site.start,
            "standalone":true,"definition":def,"assertions":assertions}),
        );
        if compact(calls).map_or(true, |s| s.len() > MAX_REVIEW_TAIL_BYTES) {
            calls.pop();
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn collect(raw: &str, other: &str, header: &str) -> Vec<Value> {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        git(cwd, &["init", "-q"]).unwrap();
        for (path, text) in [("run.c", raw), ("action.c", other), ("api.h", header)] {
            std::fs::write(cwd.join(path), text).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        git(
            cwd,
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
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .into();
        m.source_path = "run.c".into();
        let src = Source {
            symbol: "run".into(),
            path: m.source_path.clone(),
            start: 2,
            end: 2,
            definition: None,
        };
        std::fs::write(cwd.join("action.c"), "void flush(int *p) { dirty(); }").unwrap();
        let mut entries = vec![];
        extend(cwd, raw, &src, &m, &mut entries);
        entries
    }
    const RAW: &str = "void run(int *p) {\n flush(p);\n}";
    const DEF: &str = "void flush(int *p) {\n int old=*p;\n drain(p);\n assert(*p == old);\n}";
    #[test]
    fn standalone_call_is_bound_before_review_without_feedback() {
        let rows = collect(RAW, DEF, "void flush(int *p);");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["call_line"], 2);
        assert_eq!(rows[0]["definition"]["source"]["path"], "action.c");
        assert_eq!(
            rows[0]["assertions"],
            json!([{"line":4,"condition":"*p == old"}])
        );
        assert!(!rows[0].to_string().contains("dirty"));
    }
    #[test]
    fn ambiguous_static_macro_indirect_or_incompatible_calls_are_not_bound() {
        for (raw, other, header) in [
            (RAW, DEF, DEF),
            (RAW, DEF, "#define flush(x) opaque(x)"),
            (RAW, "static void flush(int *p) {}", ""),
            (RAW, "void flush(void) {}", ""),
            (
                "void run(void (*flush)(int *), int *p) {\n flush(p);\n}",
                DEF,
                "",
            ),
            ("void run(int *p) {\n obj->flush(p);\n}", DEF, ""),
            ("void run(int *p) {\n use(flush(p));\n}", DEF, ""),
        ] {
            assert!(
                collect(raw, other, header).is_empty(),
                "{raw} {other} {header}"
            );
        }
    }
}
