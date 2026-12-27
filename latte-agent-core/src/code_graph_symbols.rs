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
    // Source locations only. Neither implies a resolved runtime target.
    Callback { line: usize, declaration: usize },
    Assignment(usize),
    Macro(usize),
    Declaration,
}

#[derive(Debug)]
pub(crate) struct Site {
    pub name: String,
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
    // Preserve receiver syntax before reducing a target to its terminal name.
    pub rust_receiver: bool,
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

    // Use the parser's complete expression, even when arguments span lines.
    // The caller must supply the same snapshot used to build this index.
    pub(crate) fn call_expression<'a>(&self, source: &'a str) -> Option<&'a str> {
        if self.kind != Kind::Call {
            return None;
        }
        source.get(self.bytes.clone())
    }

    pub(crate) fn syntax_node<'a>(&self, tree: &'a tree_sitter::Tree) -> Option<Node<'a>> {
        let node = tree.root_node().descendant_for_byte_range(self.bytes.start, self.bytes.end)?;
        (node.byte_range() == self.bytes).then_some(node)
    }

    pub(crate) fn definition_header<'a>(&self, source: &'a str) -> Option<&'a str> {
        if self.kind != Kind::Definition {
            return None;
        }
        source.get(self.bytes.start..self.head_end)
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
        "assignment_expression"
            if lang == "c"
                && field("left")?.kind() == "identifier"
                && field("operator")?.kind() == "=" =>
        {
            (Kind::Assignment(0), field("left")?, None)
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
    let rust_receiver = lang == "rust" && match kind {
        Kind::Call => id.kind() == "field_identifier",
        Kind::Definition => field("parameters").is_some_and(|params| {
            params.named_children(&mut params.walk()).any(|p| p.kind() == "self_parameter")
        }),
        _ => false,
    };
    Some(Site {
        rust_receiver,
        name: name.into(),
        kind,
        start: n.start_position().row + 1,
        end: n.end_position().row + 1,
        bytes: n.byte_range(),
        head_end: body.map_or(n.end_byte(), |b| b.start_byte()),
    })
}

// Keep outer bindings so a shadowed callback regains its own declaration
// after a block. Preprocessor definitions instead follow source order.
#[derive(Default)]
struct CBindings<'a> {
    variables: HashMap<&'a str, Vec<(usize, usize, usize)>>,
    macros: HashMap<&'a str, usize>,
}

impl<'a> CBindings<'a> {
    fn observe(&mut self, node: Node<'_>, text: &'a str) {
        match node.kind() {
            "preproc_function_def" | "preproc_def" => {
                if let Some(id) = node.child_by_field_name("name") {
                    self.macros
                        .insert(&text[id.byte_range()], node.start_position().row + 1);
                }
                return;
            }
            "preproc_call" => {
                if let (Some(d), Some(arg)) = (
                    node.child_by_field_name("directive"),
                    node.child_by_field_name("argument"),
                ) {
                    if text[d.byte_range()].split_whitespace().collect::<String>() == "#undef" {
                        let name = text[arg.byte_range()]
                            .trim_start()
                            .split(|c: char| !c.is_alphanumeric() && c != '_')
                            .next()
                            .unwrap_or_default();
                        self.macros.remove(name);
                    }
                }
                return;
            }
            "declaration" | "parameter_declaration" => {}
            _ => return,
        }
        let params = node.kind() == "parameter_declaration";
        let mut scope = node;
        loop {
            let Some(parent) = scope.parent() else { return };
            scope = parent;
            match scope.kind() {
                "function_definition" if params => break,
                "parameter_declaration"
                | "declaration"
                | "type_definition"
                | "field_declaration" => {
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
            self.variables
                .entry(&text[id.byte_range()])
                .or_default()
                .push((
                    scope.end_byte(),
                    id.start_position().row + 1,
                    id.start_byte(),
                ));
        }
    }

    fn classify(&mut self, call: &Site) -> Kind {
        if let Some(&line) = self.macros.get(call.name.as_str()) {
            return Kind::Macro(line);
        }
        if let Some(stack) = self.variables.get_mut(call.name.as_str()) {
            while let Some(&(end, line, declaration)) = stack.last() {
                if call.bytes.start < end {
                    return Kind::Callback { line, declaration };
                }
                stack.pop();
            }
        }
        Kind::Call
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
    let mut bindings = CBindings::default();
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
        if lang == "c" {
            bindings.observe(node, text);
        }
        if let Some(mut s) = site(node, text, lang) {
            if matches!(s.kind, Kind::Assignment(_)) {
                if let Kind::Callback { declaration, .. } = bindings.classify(&s) {
                    s.kind = Kind::Assignment(declaration);
                    sites.push(s);
                }
            } else if lang == "c" && s.kind == Kind::Call {
                if !node
                    .parent()
                    .is_some_and(|p| p.kind() == "function_declarator")
                {
                    s.kind = bindings.classify(&s);
                    sites.push(s);
                }
            } else {
                sites.push(s);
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
    // Only keep writes to variables actually invoked as callbacks. Match
    // declaration offsets, not spelling or line: even one line can shadow.
    if lang == "c" {
        let callbacks: std::collections::HashSet<_> = sites
            .iter()
            .filter_map(|s| match s.kind {
                Kind::Callback { declaration, .. } => Some(declaration),
                _ => None,
            })
            .collect();
        sites.retain(|s| !matches!(s.kind, Kind::Assignment(id) if !callbacks.contains(&id)));
    }
    (sites, candidates)
}

pub(crate) fn parser_for(lang: &str) -> Result<tree_sitter::Parser, String> {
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
    Ok(parser)
}

pub(crate) fn index(lang: &str, text: &str) -> Result<Arc<Vec<Site>>, String> {
    let hash = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let key = (lang.to_owned(), hash.as_ref().try_into().unwrap());
    if let Some((_, sites)) = CACHE.lock().iter().find(|(k, _)| k == &key) {
        return Ok(sites.clone());
    }
    let mut parser = parser_for(lang)?;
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
            match &mut item.kind {
                Kind::Callback { line, declaration } => {
                    *line += row;
                    *declaration += offset;
                }
                Kind::Assignment(declaration) => *declaration += offset,
                Kind::Macro(line) => *line += row,
                _ => {}
            }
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

// A registration table can name a function via CTL(foo) -> foo_ctl.
// Only recognize a single identifier argument pasted to a literal suffix
// in the last initializer slot. This does not establish a direct caller.
fn pasted_reference(sites: &[Site], text: &str, target: &str) -> Option<Value> {
    if !target.contains('_') || !text.contains("##") {
        return None;
    }
    for site in sites {
        let Kind::Macro(line) = site.kind else {
            continue;
        };
        if site.start != site.end || site.bytes.len() > 200 {
            continue;
        }
        let Some(arg) = text[site.bytes.clone()]
            .strip_prefix(&site.name)
            .and_then(|s| s.trim().strip_prefix('('))
            .and_then(|s| s.strip_suffix(')'))
            .map(str::trim)
        else {
            continue;
        };
        let Some(suffix) = target.strip_prefix(arg) else {
            continue;
        };
        if !suffix.starts_with('_')
            || arg.is_empty()
            || !arg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            continue;
        }
        let Some(def) = text.lines().nth(line - 1).map(str::trim) else {
            continue;
        };
        if def.len() > 200 || def.matches('#').count() != 3 {
            continue;
        }
        let Some((param, body)) = def
            .strip_prefix("#define ")
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix(&site.name))
            .and_then(|s| s.strip_prefix('('))
            .and_then(|s| s.split_once(')'))
        else {
            continue;
        };
        let param = param.trim();
        if param.is_empty()
            || !param
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || body.contains(['/', '"', '\''])
        {
            continue;
        }
        let Some((_, slot)) = body.rsplit_once(',') else {
            continue;
        };
        if slot.trim() != format!("{param}##{suffix}") {
            continue;
        }
        let source = text.lines().nth(site.start - 1)?.trim();
        if source.len() <= 200 {
            return Some(
                json!({"kind":"macro_reference","name":target,"macro":site.name,
                "candidate_line":line,"candidate_source":def,"reference_line":site.start,
                "reference_source":source,"target_verified":false}),
            );
        }
    }
    None
}

/// Keep navigation hints separate from direct call facts. The declaration
/// can show an initializer, but assignments and build flags may change it.
pub(crate) fn binding_hints(
    sites: &[Site],
    text: &str,
    start: usize,
    end: usize,
    owner: &Site,
) -> Vec<Value> {
    let mut hints = Vec::new();
    if let Some(hint) = pasted_reference(sites, text, &owner.name) {
        hints.push(hint);
    }
    let mut seen = Vec::new();
    for site in sites {
        if site.start < start
            || site.start > end
            || site.bytes.start < owner.head_end
            || site.bytes.end > owner.bytes.end
        {
            continue;
        }
        let (kind, line) = match site.kind {
            Kind::Callback { line, .. } => ("callback_declaration", line),
            Kind::Macro(line) => ("macro_definition", line),
            _ => continue,
        };
        let key = (site.name.as_str(), site.kind);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let mut lines = text.lines().skip(line - 1);
        let Some(code) = lines.next() else { continue };
        let mut hint = json!({"kind":kind,"name":site.name,"call_line":site.start,"candidate_line":line,"target_verified":false});
        if code.len() <= 200 {
            let mut snippet = code.trim().to_owned();
            if matches!(site.kind, Kind::Macro(_)) {
                for next in lines.take(3) {
                    if !snippet.ends_with('\\') || snippet.len() + next.len() + 1 > 200 {
                        break;
                    }
                    snippet.push('\n');
                    snippet.push_str(next.trim());
                }
                if snippet.ends_with('\\') {
                    hint["truncated"] = json!(true);
                }
            }
            hint["candidate_source"] = json!(snippet);
        }
        if let Kind::Callback { declaration, .. } = site.kind {
            // Setters may be defined after the caller. Source order does
            // not imply execution order, so never select a "last" target.
            let mut writes = sites
                .iter()
                .filter(|s| s.kind == Kind::Assignment(declaration));
            let assignments: Vec<_> = writes
                .by_ref()
                .take(3)
                .map(|s| {
                    let mut write = json!({"line":s.start, "end":s.end});
                    if s.bytes.len() <= 160 {
                        write["source"] = json!(&text[s.bytes.clone()]);
                    }
                    write
                })
                .collect();
            if !assignments.is_empty() {
                hint["possible_writes"] = json!(assignments);
                if writes.next().is_some() {
                    hint["writes_truncated"] = json!(true);
                }
            }
        }
        hints.push(hint);
        if hints.len() == 4 {
            break;
        }
    }
    hints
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
        let mut def = json!({"path":path,"start":s.start,"end":s.end,"symbol":s.name});
        if lang == "c" && names.len() == 1 && definitions.is_empty() {
            let hints = binding_hints(&sites, text, s.start, s.end, s);
            if !hints.is_empty() {
                def["binding_hints"] = json!(hints);
            }
        }
        definitions.push(def);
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
    fn c_binding_hints_keep_lexical_origins_without_promoting_targets() {
        let src = "void (*release)(int) = &fallback;
#define DROP(p) release(p)
void run(void) {
    DROP(1);
    { callback release = custom; release(2); }
    release(3);
}
#undef DROP
void next(void) { DROP(4); }";
        let result = functions("hooks.c", "c", src, &["run"], false).unwrap();
        let hints = result["definitions"][0]["binding_hints"]
            .as_array()
            .unwrap();
        assert_eq!(hints.len(), 3);
        assert_eq!(hints[0]["candidate_source"], "#define DROP(p) release(p)");
        assert_eq!(hints[1]["candidate_line"], 5);
        assert_eq!(hints[2]["candidate_line"], 1);
        assert!(hints.iter().all(|h| h["target_verified"] == false));
        let sites = index("c", src).unwrap();
        assert_eq!(
            sites
                .iter()
                .filter(|s| s.kind == Kind::Call)
                .map(|s| s.start)
                .collect::<Vec<_>>(),
            [9]
        );
    }

    #[test]
    fn callback_writes_are_scoped_bounded_and_do_not_resolve_runtime_targets() {
        let src = "static hook_t hook;
void setter(hook_t f) { hook = f; }
void run(void) { hook(1); { hook_t hook; hook = shadow; hook(2); } }
void reset(void) { hook = NULL; obj.hook = other; hook = second; hook = third; }";
        let result = functions("hooks.c", "c", src, &["run"], false).unwrap();
        let hints = &result["definitions"][0]["binding_hints"];
        let writes = hints[0]["possible_writes"].as_array().unwrap();
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[0]["source"], "hook = f");
        assert_eq!(writes[1]["source"], "hook = NULL");
        assert_eq!(writes[2]["source"], "hook = second");
        assert_eq!(hints[0]["writes_truncated"], true);
        assert_eq!(hints[0]["target_verified"], false);
        assert_eq!(
            hints[1]["possible_writes"],
            json!([{"line":3,"end":3,"source":"hook = shadow"}])
        );
    }

    #[test]
    fn registration_macro_is_a_reference_and_never_a_direct_call() {
        let src = "#define CTL(c) 0, NULL, c##_ctl\nnode table[] = {{CTL(flush)}};\nvoid flush_ctl(void) { done(); }";
        let lookup = |text: &str| functions("ctl.c", "c", text, &["flush_ctl"], false).unwrap();
        let hints = &lookup(src)["definitions"][0]["binding_hints"];
        assert_eq!(hints[0]["reference_line"], 2);
        assert_eq!(hints[0]["candidate_line"], 1);
        assert_eq!(hints[0]["target_verified"], false);
        assert!(
            !index("c", src)
                .unwrap()
                .iter()
                .any(|s| s.kind == Kind::Call && s.name == "flush_ctl")
        );
        for changed in [
            src.replace("c##_ctl", "c##_other"),
            src.replace("CTL(flush)", "CTL(flush, x)"),
            src.replace("node table", "#undef CTL\nnode table"),
            src.replace("CTL(flush)", "/* CTL(flush) */ 0"),
        ] {
            assert!(
                lookup(&changed)["definitions"][0]
                    .get("binding_hints")
                    .is_none()
            );
        }
    }

    #[test]
    fn multiline_macro_hints_stop_at_the_definition_and_deduplicate() {
        let src = "#define DROP(p) \\\n release(p)\nvoid run(void) { DROP(1); DROP(2); }";
        let result = functions("hooks.c", "c", src, &["run"], false).unwrap();
        let hints = result["definitions"][0]["binding_hints"]
            .as_array()
            .unwrap();
        assert_eq!(hints.len(), 1);
        assert_eq!(
            hints[0]["candidate_source"],
            "#define DROP(p) \\\nrelease(p)"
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
