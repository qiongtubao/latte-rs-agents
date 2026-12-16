//! Exact function locations shared by Code Graph and pinned book evidence.
//! Cache only ranges and identifiers, never file contents or working-tree paths.
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use tree_sitter::Node;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Definition,
    Call,
    Declaration,
}

#[derive(Debug)]
pub(crate) struct Site {
    pub name: String,
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
    bytes: std::ops::Range<usize>,
    head_end: usize,
}

impl Site {
    pub(crate) fn contains_call(&self, call: &Site) -> bool {
        self.kind == Kind::Definition
            && call.kind == Kind::Call
            && self.head_end <= call.bytes.start
            && call.bytes.end <= self.bytes.end
    }

    pub(crate) fn byte_end(&self) -> usize {
        self.bytes.end
    }
}

type Cache = VecDeque<((String, [u8; 32]), Arc<Vec<Site>>)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

fn declarator(mut n: Node<'_>) -> Option<Node<'_>> {
    loop {
        match n.kind() {
            "identifier" | "field_identifier" | "property_identifier" => return Some(n),
            "qualified_identifier" | "template_function" => n = n.child_by_field_name("name")?,
            "parenthesized_declarator" | "parenthesized_expression" => n = n.named_child(0)?,
            "field_expression" => n = n.child_by_field_name("field")?,
            "member_expression" => n = n.child_by_field_name("property")?,
            "attribute" => n = n.child_by_field_name("attribute")?,
            "selector_expression" => n = n.child_by_field_name("field")?,
            "scoped_identifier" => n = n.child_by_field_name("name")?,
            _ => n = n.child_by_field_name("declarator")?,
        }
    }
}

fn site(n: Node<'_>, text: &str, lang: &str) -> Option<Site> {
    let field = |key: &str| n.child_by_field_name(key);
    let (kind, target, body) = match n.kind() {
        "function_definition"
        | "function_item"
        | "function_declaration"
        | "method_declaration"
        | "method_definition"
        | "generator_function_declaration" => (
            Kind::Definition,
            field("name").or_else(|| field("declarator"))?,
            Some(field("body")?),
        ),
        "variable_declarator"
            if matches!(
                field("value")?.kind(),
                "arrow_function" | "function_expression" | "generator_function"
            ) =>
        {
            (
                Kind::Definition,
                field("name")?,
                field("value")?.child_by_field_name("body"),
            )
        }
        "call_expression" | "call" => (Kind::Call, field("function")?, None),
        "declaration" if field("declarator")?.kind() == "function_declarator" => {
            (Kind::Declaration, field("declarator")?, None)
        }
        "function_signature_item" | "function_signature" | "method_signature" => {
            (Kind::Declaration, field("name")?, None)
        }
        _ => return None,
    };
    // A C member is a callback slot, even if a function has the same name.
    let id = if lang == "c" && kind == Kind::Call {
        let mut callee = target;
        while callee.kind() == "parenthesized_expression" {
            if callee.has_error() {
                return None;
            }
            callee = callee
                .named_children(&mut callee.walk())
                .find(|n| !n.is_extra())?;
        }
        if callee.kind() != "identifier" {
            return None;
        }
        callee
    } else {
        declarator(target)?
    };
    let mut name = text.get(id.byte_range())?;
    // In C, stacked prefix attributes can consume the declarator. Tree-sitter
    // then parses the typed parameter list as a malformed trailing call.
    if lang == "c" && kind == Kind::Definition && !name.bytes().any(|b| b.is_ascii_lowercase()) {
        if let Some(call) = id
            .parent()
            .filter(|p| p.kind() == "function_declarator")
            .and_then(|p| p.named_child(p.named_child_count().checked_sub(1)? as _))
            .filter(|c| c.kind() == "call_expression" && c.has_error())
            .and_then(|c| c.child_by_field_name("function"))
            .filter(|f| f.kind() == "identifier")
        {
            let candidate = text.get(call.byte_range())?;
            if candidate.bytes().any(|b| b.is_ascii_lowercase()) {
                name = candidate;
            }
        }
    }
    if name.is_empty() || name.len() > 256 {
        return None;
    }
    Some(Site {
        name: name.into(),
        kind,
        start: n.start_position().row + 1,
        end: n.end_position().row + 1,
        bytes: n.byte_range(),
        head_end: body.map_or(n.end_byte(), |b| b.start_byte()),
    })
}

// Walked in source order. Once a variable shadows a function, calls through
// that name stay unresolved until the end of its lexical scope. Nested
// bindings of the same name cannot shorten an outer binding.
fn record_c_bindings<'a>(node: Node<'_>, text: &'a str, bindings: &mut HashMap<&'a str, usize>) {
    let params = node.kind() == "parameter_declaration";
    let mut scope = node;
    loop {
        let Some(parent) = scope.parent() else { return };
        scope = parent;
        match scope.kind() {
            "function_definition" if params => break,
            "parameter_declaration" | "declaration" | "type_definition" | "field_declaration" => {
                return;
            }
            "compound_statement" | "for_statement" | "translation_unit" if !params => break,
            _ => {}
        }
    }
    for d in node.children_by_field_name("declarator", &mut node.walk()) {
        let Some(id) = declarator(d) else { continue };
        // Block and file scope function prototypes still denote functions.
        if !params
            && id
                .parent()
                .is_some_and(|p| p.kind() == "function_declarator")
        {
            continue;
        }
        let end = bindings.entry(&text[id.byte_range()]).or_default();
        *end = (*end).max(scope.end_byte());
    }
}

fn collect_sites(
    tree: &tree_sitter::Tree,
    text: &str,
    lang: &str,
) -> (Vec<Site>, Vec<(usize, usize)>) {
    let mut cursor = tree.walk();
    let mut sites = Vec::new();
    let mut candidates = Vec::new();
    let mut bindings = HashMap::new();
    'visit: loop {
        let node = cursor.node();
        if lang == "c"
            && node.is_error()
            && node.start_position().column == 0
            && candidates.len() < 32
            && text[node.start_byte()..].starts_with("static ")
        {
            candidates.push((node.start_byte(), node.start_position().row));
        }
        if lang == "c" && matches!(node.kind(), "declaration" | "parameter_declaration") {
            record_c_bindings(node, text, &mut bindings);
        }
        if let Some(s) = site(node, text, lang) {
            if !(lang == "c"
                && s.kind == Kind::Call
                && (bindings
                    .get(s.name.as_str())
                    .is_some_and(|end| node.start_byte() < *end)
                    || node
                        .parent()
                        .is_some_and(|p| p.kind() == "function_declarator")))
            {
                sites.push(s)
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'visit;
            }
        }
    }
    (sites, candidates)
}

pub(crate) fn index(lang: &str, text: &str) -> Result<Arc<Vec<Site>>, String> {
    let hash = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let key = (lang.to_owned(), hash.as_ref().try_into().unwrap());
    if let Some((_, sites)) = CACHE.lock().iter().find(|(k, _)| k == &key) {
        return Ok(sites.clone());
    }
    let grammar = match lang {
        "c" => tree_sitter_c::LANGUAGE,
        "cpp" => tree_sitter_cpp::LANGUAGE,
        "rust" => tree_sitter_rust::LANGUAGE,
        "python" => tree_sitter_python::LANGUAGE,
        "go" => tree_sitter_go::LANGUAGE,
        "javascript" => tree_sitter_javascript::LANGUAGE,
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        _ => return Err(format!("未支持的符号语言 {lang}")),
    };
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&grammar.into())
        .map_err(|e| e.to_string())?;
    let tree = parser.parse(text, None).ok_or("源码解析中断")?;
    let (mut sites, candidates) = collect_sites(&tree, text, lang);
    // Standalone macro invocations can swallow the following C definition
    // into an erroneous argument list. Reparse only bounded, unindented
    // static definitions beginning at an actual parser error. Keep source
    // coordinates and require an independently valid, complete function.
    for (offset, row) in candidates {
        let tail = &text.as_bytes()[offset..];
        let Some(end) = tail[..tail.len().min(16384)]
            .windows(2)
            .position(|w| w == b"\n}")
        else {
            continue;
        };
        let body = &text[offset..offset + end + 2];
        let Some(local) = parser.parse(body, None) else {
            continue;
        };
        let root = local.root_node();
        if root.has_error()
            || root.named_child_count() != 1
            || !root
                .named_child(0)
                .is_some_and(|n| n.kind() == "function_definition")
        {
            continue;
        }
        let (mut recovered, _) = collect_sites(&local, body, lang);
        if !matches!(recovered.first(), Some(s) if s.kind == Kind::Definition && s.bytes == (0..body.len()))
        {
            continue;
        }
        for item in &mut recovered {
            item.start += row;
            item.end += row;
            item.bytes.start += offset;
            item.bytes.end += offset;
            item.head_end += offset;
        }
        sites.retain(|s| s.bytes.start < offset || s.bytes.start >= offset + body.len());
        let index = sites.partition_point(|s| s.bytes.start < offset);
        sites.splice(index..index, recovered);
    }
    let sites = Arc::new(sites);
    if sites.len() <= 16_384 {
        let mut cache = CACHE.lock();
        while cache.len() >= 256
            || cache.iter().map(|(_, s)| s.len()).sum::<usize>() + sites.len() > 100_000
        {
            cache.pop_front();
        }
        cache.push_back((key, sites.clone()));
    }
    Ok(sites)
}

pub(crate) fn functions(
    path: &str,
    lang: &str,
    text: &str,
    names: &[&str],
    full: bool,
) -> Result<Value, String> {
    let sites = index(lang, text)?;
    let mut definitions = vec![];
    let mut lines = String::new();
    let mut total = 0;
    for s in sites.iter().filter(|s| {
        s.kind == Kind::Definition && (names.is_empty() || names.contains(&s.name.as_str()))
    }) {
        total += 1;
        if definitions.len() >= 200 {
            continue;
        }
        let body = if full {
            text[s.bytes.clone()].to_owned()
        } else {
            text[s.bytes.start..s.head_end]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let row = format!("{path}:{}-{}: {body}", s.start, s.end);
        if lines.len() + row.len() > 12000 {
            continue;
        }
        if !lines.is_empty() {
            lines.push('\n')
        }
        lines.push_str(&row);
        definitions.push(json!({"path":path,"start":s.start,"end":s.end,"symbol":s.name}));
    }
    let mut result = json!({"lang":lang,"matches":lines,"shown":definitions.len(),"total_matches":total,"definitions":definitions});
    if result["shown"] != result["total_matches"] {
        result["note"] = json!("结果已截断，请指定具体函数或使用 signatures")
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn c_macro_sequence_preserves_following_function_and_call_offsets() {
        let src = "GEN(foo, get(tsd), size_t *)\nGEN(bar, get(tsd), size_t *)\n\nstatic int\nfirst(int n) {\n    return n;\n}\n\nstatic int\nflush(int n) {\n    clear(n);\n    return 0;\n}\n";
        let sites = index("c", src).unwrap();
        let defs: Vec<_> = sites
            .iter()
            .filter(|s| s.kind == Kind::Definition && s.name == "flush")
            .collect();
        assert_eq!(defs.len(), 1, "{sites:?}");
        let def = defs[0];
        assert_eq!((def.start, def.end), (9, 13));
        assert_eq!(
            &src[def.bytes.start..def.head_end],
            "static int\nflush(int n) "
        );
        assert_eq!(
            sites
                .iter()
                .filter(|s| s.kind == Kind::Call && s.name == "clear" && s.start == 11)
                .count(),
            1
        );
        let truncated = index("c", src.trim_end_matches(['}', '\n'])).unwrap();
        assert!(
            !truncated
                .iter()
                .any(|s| s.name == "flush" && s.kind == Kind::Definition)
        );
    }

    #[test]
    fn c_prefix_attributes_do_not_replace_the_function_name() {
        let text =
            "void NOTHROW * ATTR(malloc) ALLOC_SIZE(1)\nallocate(size_t size) {return fast(size);}";
        let sites = index("c", text).unwrap();
        assert_eq!(
            sites.iter().map(|s| (&*s.name, s.kind)).collect::<Vec<_>>(),
            [("allocate", Kind::Definition), ("fast", Kind::Call)]
        );
        let normal = index("c", "int API(int n) AFTER(n) { return n; }").unwrap();
        assert_eq!(normal[0].name, "API");
    }

    #[test]
    fn c_dispatch_does_not_create_direct_edges() {
        let src = "void hook(ops *self, void (*alloc)(int), callback release) {
    self->alloc(1); (table.alloc)(2); (*alloc)(3); alloc(4); release(5);
    (direct)(nested());
}
void other(void) { alloc(6); { callback alloc = fallback; alloc(7); } alloc(8); }";
        let sites = index("c", src).unwrap();
        let calls: Vec<_> = sites
            .iter()
            .filter(|s| s.kind == Kind::Call)
            .map(|s| &src[s.bytes.clone()])
            .collect();
        assert_eq!(
            calls,
            ["(direct)(nested())", "nested()", "alloc(6)", "alloc(8)"]
        );
    }

    #[test]
    fn exact_names_and_roles() {
        for (lang, src) in [
            ("c", "int target(void); int *target(void){return other();}"),
            ("cpp", "int A::target(){return other();}"),
            ("rust", "impl A { fn target(&self){self.other();} }"),
            ("go", "package a\nfunc (x T) target(){ x.other() }\n"),
            ("typescript", "export const target = () => other();"),
            ("tsx", "const target = () => <div>{other()}</div>;"),
            ("javascript", "class A { target(){ this.other(); } }"),
            (
                "python",
                "class A:\n def target(self):\n  return self.other()\n",
            ),
        ] {
            let sites = index(lang, src).unwrap();
            assert!(
                sites
                    .iter()
                    .any(|s| s.name == "target" && s.kind == Kind::Definition),
                "{lang} {sites:?}"
            );
            assert!(
                sites
                    .iter()
                    .any(|s| s.name == "other" && s.kind == Kind::Call),
                "{lang} {sites:?}"
            );
            assert_eq!(
                functions("test", lang, src, &["other"], false).unwrap()["shown"],
                0
            );
        }
    }
}
