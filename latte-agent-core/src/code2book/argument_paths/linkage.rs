//! A graph hint identifies a call expression, not its target. Check both ends
//! of every edge against the pinned files before using parameter positions.
use super::*;

impl File {
    fn internal(&self, site: &symbols::Site) -> Option<bool> {
        let node = site.syntax_node(&self.tree)?;
        let mut cursor = node.walk();
        let private = node.named_children(&mut cursor).any(|n| {
            n.kind() == "storage_class_specifier" && &self.text[n.byte_range()] == "static"
        });
        Some(private)
    }

    fn included_at(&self, caller: &str, header: &str) -> Option<usize> {
        let dir = Path::new(caller).parent()?;
        let root = self.tree.root_node();
        let mut cursor = root.walk();
        let included = root
            .named_children(&mut cursor)
            .filter(|n| n.kind() == "preproc_include")
            .filter_map(|n| n.child_by_field_name("path"))
            .filter(|n| n.kind() == "string_literal")
            .find_map(|n| {
                let s = self.text[n.byte_range()]
                    .strip_prefix('"')?
                    .strip_suffix('"')?;
                (dir.join(s) == Path::new(header)).then_some(n.end_position().row + 1)
            });
        included
    }
}

// One file may contain calls on both sides of the include. A file-level
// link alone cannot authorize either a graph hint or a survey candidate.
pub(super) struct Link<'a> {
    pub(super) file: &'a File,
    after: usize,
}

impl<'a> Link<'a> {
    pub(super) fn at(&self, line: usize) -> Option<&'a File> {
        (line > self.after).then_some(self.file)
    }
}

// Navigation may have no local prototype (e.g. a declaration imported
// through another header). If one is present, compare the ordered types
// and pointer depths. Unknown declarator shapes cannot certify a match.
fn interface(node: Node<'_>, raw: &str) -> Option<Vec<String>> {
    if node.child_by_field_name("declarator")?.kind() != "function_declarator" {
        return None;
    }
    let ty = |n: Node<'_>| Some(raw[n.child_by_field_name("type")?.byte_range()].to_owned());
    let mut types = vec![ty(node)?];
    for param in parameters(node)? {
        let mut name = ty(param)?;
        let mut decl = param.child_by_field_name("declarator");
        let mut layer = param;
        while let Some(d) = decl {
            match d.kind() {
                "identifier" => break,
                "pointer_declarator" | "abstract_pointer_declarator" => {
                    // Top-level parameter qualifiers do not affect C type
                    // compatibility. Qualifiers on a pointee do.
                    for child in layer.named_children(&mut layer.walk()) {
                        if child.kind() == "type_qualifier" {
                            name.push(' ');
                            name.push_str(&raw[child.byte_range()]);
                        }
                    }
                    name.push('*');
                    layer = d;
                    decl = d.child_by_field_name("declarator");
                }
                _ => return None,
            }
        }
        types.push(name);
    }
    Some(types)
}

impl Paths<'_> {
    pub(in crate::code2book) fn cited_guard(
        &mut self,
        caller: &str,
        call_line: usize,
        target: &Source,
    ) -> Option<(&str, Node<'_>)> {
        let name = &target.symbol;
        let file = self.linked(&target.path, name, caller)?.at(call_line)?;
        let mut calls = file
            .sites
            .iter()
            .filter(|s| s.start == call_line && s.name == *name && s.kind == Kind::Call);
        calls.next()?;
        if calls.next().is_some() {
            return None;
        }
        let mut declarations = file
            .sites
            .iter()
            .filter(|s| s.name == *name && s.kind == Kind::Declaration);
        // A branch prediction requires a visible, unambiguous prototype
        // or a direct include, even for an externally linked target.
        if target.path.ends_with(".h") {
            if file.included_at(caller, &target.path)? >= call_line || declarations.next().is_some()
            {
                return None;
            }
        } else {
            declarations.next()?;
            if declarations.next().is_some() {
                return None;
            }
        }
        let file = self.by_path(&target.path)?;
        if file
            .sites
            .iter()
            .any(|s| s.name == *name && matches!(s.kind, Kind::Macro(_)))
        {
            return None;
        }
        let site = defining_site(&file.sites, target)?;
        let node = site.syntax_node(&file.tree)?;
        // linked() already compared all explicit prototypes. Only plain
        // scalar signatures are supported by the comparison evaluator.
        if interface(node, &file.text)?
            .iter()
            .any(|ty| !matches!(ty.as_str(), "int" | "bool" | "_Bool"))
        {
            return None;
        }
        Some((&file.text, node))
    }

    pub(super) fn caller(&mut self, target: &str, hint: &Value) -> Option<&File> {
        self.linked(target, hint["callee"].as_str()?, hint["path"].as_str()?)?
            .at(usize::try_from(hint["line"].as_u64()?).ok()?)
    }

    // This rules out incompatible linkage, not arbitrary build-time aliases.
    // In particular a private header definition can be copied into a caller
    // by a quoted include. Never infer that inclusion from a basename alone.
    pub(super) fn linked(&mut self, target: &str, name: &str, caller: &str) -> Option<Link<'_>> {
        let file = self.by_path(target)?;
        let mut defs = file
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Definition && s.name == name);
        let definition = defs.next()?;
        if defs.next().is_some() {
            return None;
        }
        if target == caller {
            return Some(Link {
                file: self.by_path(caller)?,
                after: 0,
            });
        }
        let mut private = file.internal(definition)?;
        for decl in file
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Declaration && s.name == name)
        {
            private |= file.internal(decl)?;
        }
        let actual = interface(definition.syntax_node(&file.tree)?, &file.text);
        let file = self.by_path(caller)?;
        let mut after = if private {
            if !target.ends_with(".h") {
                return None;
            }
            file.included_at(caller, target)?
        } else {
            0
        };
        let mut first_decl = None;
        for site in file.sites.iter().filter(|s| s.name == name) {
            match site.kind {
                Kind::Definition => return None,
                Kind::Declaration => {
                    let decl = site.syntax_node(&file.tree)?;
                    if file.internal(site)?
                        || decl.parent()?.kind() != "translation_unit"
                        || interface(decl, &file.text)? != *actual.as_ref()?
                    {
                        return None;
                    }
                    first_decl.get_or_insert(site);
                }
                _ => {}
            }
        }
        if let Some(decl) = first_decl {
            // A prototype and a caller can share one physical line.
            // Never authorize an earlier call on that line by accident.
            let earlier = file.sites.iter().any(|site| {
                site.kind == Kind::Call
                    && site.name == name
                    && site.start == decl.end
                    && site.byte_end() <= decl.byte_end()
            });
            after = after.max(if earlier {
                decl.end
            } else {
                decl.end.saturating_sub(1)
            });
        }
        Some(Link { file, after })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_is_per_call_and_both_hops_reject_incompatible_prototypes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let leaf = "void leaf(int *p) {\n if (p != NULL) use(p);\n}\n";
        let relay = "void relay(int *x) { leaf(x); }";
        let entry = "void entry(void) { relay(NULL); }";
        for (path, code) in [
            ("leaf.c", leaf.to_string()),
            ("local.h", format!("static inline {leaf}")),
            (
                "late.c",
                format!("{relay}\n#include \"local.h\"\nvoid later(int *x) {{ leaf(x); }}"),
            ),
            ("ok.c", format!("extern void leaf(int *);\n{relay}")),
            ("bad.c", format!("extern void leaf(int);\n{relay}")),
            (
                "ok_entry.c",
                format!("extern void relay(int *value);\n{entry}"),
            ),
            (
                "bad_entry.c",
                format!("extern void relay(char *value);\n{entry}"),
            ),
            ("deep.c", format!("extern void relay(int **);\n{entry}")),
            (
                "const.c",
                format!("extern void relay(const int *);\n{entry}"),
            ),
            ("same.c", format!("\nextern void relay(int *); {entry}")),
            ("later.c", format!("\n{entry} extern void relay(int *);")),
            (
                "twice.c",
                "extern void relay(int *);\nvoid entry(void) { relay(NULL); relay(NULL); }".into(),
            ),
            (
                "wrong_return.c",
                format!("extern int relay(int *);\n{entry}"),
            ),
        ] {
            std::fs::write(cwd.join(path), code).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        // Editing the working tree must not repair a stale edge.
        std::fs::write(cwd.join("late.c"), format!("#include \"local.h\"\n{relay}")).unwrap();
        let mut paths = Paths::new(cwd, rev.trim());
        let link = paths.linked("local.h", "leaf", "late.c").unwrap();
        assert!(link.at(1).is_none());
        assert!(link.at(3).is_some());
        let trace = |via: &str, from: &str| {
            let source = Source {
                path: "leaf.c".into(),
                symbol: "leaf".into(),
                start: 1,
                end: 3,
                definition: None,
            };
            let hints = [
                json!({"depth":1,"path":via,"caller":"relay","callee":"leaf","line":2,"callsite":"leaf(x)"}),
                json!({"depth":2,"path":from,"caller":"entry","callee":"relay","line":2}),
            ];
            Paths::new(cwd, rev.trim()).for_source(&source, leaf, &hints)
        };
        assert!(trace("ok.c", "ok_entry.c").is_some());
        assert!(trace("bad.c", "ok_entry.c").is_none());
        assert!(trace("ok.c", "same.c").is_some());
        for path in [
            "bad_entry.c",
            "deep.c",
            "const.c",
            "later.c",
            "twice.c",
            "wrong_return.c",
        ] {
            assert!(trace("ok.c", path).is_none(), "{path}");
        }
    }

    #[test]
    fn both_hops_require_compatible_pinned_definitions() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let leaf = "void leaf(int *p) {\n if (p != NULL) use(p);\n}\n";
        let relay = "void relay(int *x) { leaf(x); }\n";
        let entry = "void entry(void) { relay(NULL); }\n";
        for (path, text) in [
            ("leaf.c", leaf.to_string()),
            ("private.c", format!("static {leaf}")),
            ("local.h", format!("static inline {leaf}")),
            ("relay.c", relay.to_string()),
            ("private_relay.c", format!("static {relay}")),
            ("shadow.c", format!("{relay}static {leaf}")),
            ("included.c", format!("#include \"local.h\"\n{relay}")),
            ("entry.c", entry.to_string()),
            ("other.c", format!("{entry}static {relay}")),
            ("decl.c", format!("static void relay(int *);\n{entry}")),
            ("duplicate.c", format!("{relay}{relay}")),
        ] {
            std::fs::write(cwd.join(path), text).unwrap();
        }
        git(cwd, &["add", "."]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(cwd.join("other.c"), entry).unwrap();
        let trace = |target: &str, via: &str, from: &str| {
            let source = Source {
                path: target.into(),
                symbol: "leaf".into(),
                start: 1,
                end: 3,
                definition: None,
            };
            let hints = [
                json!({"depth":1,"path":via,"caller":"relay","callee":"leaf","line":if via=="included.c"{2}else{1},"callsite":"leaf(x)"}),
                json!({"depth":2,"path":from,"caller":"entry","callee":"relay","line":if from=="decl.c"{2}else{1}}),
            ];
            let raw = source_text(cwd, rev.trim(), target).unwrap();
            Paths::new(cwd, rev.trim()).for_source(&source, &raw, &hints)
        };
        assert!(trace("leaf.c", "relay.c", "entry.c").is_some());
        assert!(trace("local.h", "included.c", "entry.c").is_some());
        for (target, via, from) in [
            ("private.c", "relay.c", "entry.c"),
            ("local.h", "relay.c", "entry.c"),
            ("leaf.c", "private_relay.c", "entry.c"),
            ("leaf.c", "shadow.c", "entry.c"),
            ("leaf.c", "relay.c", "other.c"),
            ("leaf.c", "relay.c", "decl.c"),
            ("leaf.c", "duplicate.c", "entry.c"),
        ] {
            assert!(trace(target, via, from).is_none(), "{target} {via} {from}");
        }
    }
}
