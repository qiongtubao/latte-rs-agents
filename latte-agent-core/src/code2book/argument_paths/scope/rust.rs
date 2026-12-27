//! Resolve direct Rust child modules against the same Git tree as the article.
//! Never fall back to a bare name for a qualified or receiver call.
use super::*;
use std::sync::Arc;

pub(super) struct Modules<'a> {
    cwd: &'a Path,
    revision: &'a str,
    files: BTreeMap<String, Option<File>>,
    children: BTreeMap<String, Option<String>>,
}

fn parse(text: String, sites: Arc<Vec<symbols::Site>>) -> Option<File> {
    let tree = symbols::parser_for("rust").ok()?.parse(&text, None)?;
    (!tree.root_node().has_error()).then_some(File { text, tree, sites })
}

fn attributed(node: Node<'_>) -> bool {
    let mut prev = node.prev_named_sibling();
    while let Some(n) = prev {
        if !n.is_extra() {
            return n.kind() == "attribute_item";
        }
        prev = n.prev_named_sibling();
    }
    false
}

fn child(file: &File, name: &str) -> Option<String> {
    let root = file.tree.root_node();
    let mut cursor = root.walk();
    let mut matching = root.named_children(&mut cursor).filter(|n| {
        n.kind() == "mod_item"
            && n.child_by_field_name("name")
                .is_some_and(|id| &file.text[id.byte_range()] == name)
    });
    let module = matching.next()?;
    if matching.next().is_some()
        || attributed(module)
        || module.child_by_field_name("body").is_some()
    {
        return None;
    }
    Some(name.to_owned())
}

// Reject possible local bindings, even in a different branch. A name match
// is not sufficient evidence when parameters, imports or patterns can hide it.
fn shadowed(owner: Node<'_>, name: &str, text: &str) -> bool {
    let mut cursor = owner.walk();
    loop {
        let n = cursor.node();
        let binding = match n.kind() {
            "use_declaration" => return true,
            "mod_item" | "function_item" if n != owner => n.child_by_field_name("name"),
            "let_declaration" | "let_condition" | "parameter" | "for_expression" | "match_arm" => {
                n.child_by_field_name("pattern")
            }
            _ => None,
        };
        if binding.is_some_and(|b| {
            text[b.byte_range()]
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|token| token == name)
        }) {
            return true;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
        }
    }
}

impl<'a> Modules<'a> {
    pub(super) fn new(
        cwd: &'a Path,
        revision: &'a str,
        root: &str,
        raw: &str,
        sites: Arc<Vec<symbols::Site>>,
    ) -> Self {
        Self {
            cwd,
            revision,
            files: BTreeMap::from([(root.to_owned(), parse(raw.to_owned(), sites))]),
            children: BTreeMap::new(),
        }
    }

    fn resolve(&mut self, caller: &str, name: &str) -> Option<String> {
        let path = Path::new(caller);
        let mut dir = path.parent()?.to_owned();
        if !matches!(path.file_name()?.to_str()?, "main.rs" | "lib.rs" | "mod.rs") {
            dir.push(path.file_stem()?);
        }
        let base = dir.join(name).to_str()?.to_owned();
        if !safe_path(&base)
            || self.revision.len() < 40
            || !self.revision.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }
        if self.children.len() >= 8 && !self.children.contains_key(&base) {
            return None;
        }
        self.children
            .entry(base.clone())
            .or_insert_with(|| {
                let flat = format!("{base}.rs");
                let nested = format!("{base}/mod.rs");
                let files = git(
                    self.cwd,
                    &[
                        "--literal-pathspecs",
                        "ls-tree",
                        "-z",
                        "--name-only",
                        self.revision,
                        "--",
                        &flat,
                        &nested,
                    ],
                )
                .ok()?;
                let mut rows = files.split(|b| *b == 0).filter(|s| !s.is_empty());
                let found = std::str::from_utf8(rows.next()?).ok()?;
                (rows.next().is_none() && (found == flat || found == nested))
                    .then(|| found.to_owned())
            })
            .clone()
    }

    pub(super) fn target(
        &mut self,
        caller: &str,
        def: &symbols::Site,
        call: &symbols::Site,
        signatures: Option<&mut BTreeMap<String, Signature>>,
    ) -> Option<(String, Arc<Vec<symbols::Site>>)> {
        let file = self.files.get(caller)?.as_ref()?;
        let owner = def.syntax_node(&file.tree)?;
        if owner.parent()?.kind() != "source_file" {
            return None;
        }
        let node = call.syntax_node(&file.tree)?;
        let mut parent = node.parent()?;
        while parent != owner {
            if matches!(
                parent.kind(),
                "function_item" | "mod_item" | "closure_expression"
            ) {
                return None;
            }
            parent = parent.parent()?;
        }
        let callee = node.child_by_field_name("function")?;
        let spelling = file.text[callee.byte_range()].to_owned();
        let path = match callee.kind() {
            "identifier" if !shadowed(owner, &call.name, &file.text) => caller.to_owned(),
            "scoped_identifier" => {
                let module = callee.child_by_field_name("path")?;
                if module.kind() != "identifier" {
                    return None;
                }
                let name = child(file, &file.text[module.byte_range()])?;
                if shadowed(owner, &name, &file.text) {
                    return None;
                }
                self.resolve(caller, &name)?
            }
            _ => return None,
        };
        let target = self
            .files
            .entry(path.clone())
            .or_insert_with(|| {
                let text = source_text(self.cwd, self.revision, &path).ok()?;
                let sites = symbols::index("rust", &text).ok()?;
                parse(text, sites)
            })
            .as_ref()?;
        let mut defs = target
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Definition && s.name == call.name);
        let item = defs.next()?.syntax_node(&target.tree)?;
        if defs.next().is_some() || item.parent()?.kind() != "source_file" || attributed(item) {
            return None;
        }
        if path != caller && item.named_child(0)?.kind() != "visibility_modifier" {
            return None;
        }
        if let Some(signatures) = signatures {
            if let Some(params) = item.child_by_field_name("parameters").and_then(children) {
                // A cfg-gated or variadic signature has no fixed argument count.
                if params.iter().all(|p| p.kind() == "parameter") {
                    signatures.insert(spelling, Signature::from_rust(item, &params, &target.text));
                }
            }
        }
        Some((path, target.sites.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(raw: &str, files: &[(&str, &str)]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let root = Source {
            path: "src/lib.rs".into(),
            symbol: "run".into(),
            start: 1,
            end: 1,
            definition: None,
        };
        for (path, text) in std::iter::once((root.path.as_str(), raw)).chain(files.iter().copied())
        {
            let path = cwd.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        let tree = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::remove_dir_all(cwd.join("src")).unwrap();
        reachable(
            cwd,
            tree.trim(),
            &root,
            raw,
            std::iter::empty(),
            &mut BTreeMap::new(),
        )
        .unwrap_or_default()
    }

    #[test]
    fn pinned_modules_win_over_unrelated_same_name_functions() {
        let raw = "pub fn run(){codec::decode();}\nmod codec;\nfn decode(){wrong();}\nfn wrong(){}";
        let files = [
            ("src/codec.rs", "mod wire; pub fn decode(){wire::read();}"),
            (
                "src/codec/wire/mod.rs",
                "pub(super) fn read(){finish();} fn finish(){}",
            ),
        ];
        assert_eq!(trace(raw, &files), ["run", "decode", "read", "finish"]);
    }

    #[test]
    fn definitions_in_distinct_modules_are_counted_once_each() {
        let raw = "pub fn run(){left::read();right::read();left::read();}\nmod left; mod right;";
        let files = [
            ("src/left.rs", "pub fn read(){}"),
            ("src/right/mod.rs", "pub fn read(){}"),
        ];
        assert_eq!(
            trace(raw, &files),
            ["run", "src/left.rs::read", "src/right/mod.rs::read"]
        );
    }

    #[test]
    fn unresolved_or_ambiguous_modules_never_fall_back_to_local_names() {
        let raw = "pub fn run(){codec::decode();}\nmod codec;\nfn decode(){}";
        let flat = ("src/codec.rs", "pub fn decode(){}");
        assert!(trace(raw, &[flat, ("src/codec/mod.rs", flat.1)]).is_empty());
        assert!(trace(raw, &[("src/codec.rs", "fn decode(){}")]).is_empty());
        assert!(
            trace(
                &raw.replace("mod codec;", "#[path=\"other.rs\"] mod codec;"),
                &[flat]
            )
            .is_empty()
        );
        assert!(trace(&raw.replace("mod codec;", ""), &[flat]).is_empty());
    }

    #[test]
    fn receiver_and_shadowed_calls_do_not_prove_a_free_function_edge() {
        for raw in [
            "fn run(obj: T){obj.read();}",
            "fn run(read: fn()){read();}",
            "fn run(){let read=||{}; read();}",
            "fn run(){fn inner(){read();}}",
        ] {
            assert!(
                trace(&format!("{raw}\nfn read(){{}}"), &[]).is_empty(),
                "{raw}"
            );
        }
    }
}
