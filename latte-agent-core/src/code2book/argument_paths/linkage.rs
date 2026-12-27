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

    fn includes(&self, caller: &str, header: &str) -> bool {
        let Some(dir) = Path::new(caller).parent() else {
            return false;
        };
        let root = self.tree.root_node();
        let mut cursor = root.walk();
        let included = root
            .named_children(&mut cursor)
            .filter(|n| n.kind() == "preproc_include")
            .filter_map(|n| n.child_by_field_name("path"))
            .filter(|n| n.kind() == "string_literal")
            .any(|n| {
                self.text[n.byte_range()]
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .is_some_and(|s| dir.join(s) == Path::new(header))
            });
        included
    }
}

impl Paths<'_> {
    pub(super) fn caller(&mut self, target: &str, hint: &Value) -> Option<&File> {
        self.linked(target, hint["callee"].as_str()?, hint["path"].as_str()?)
    }

    // This rules out incompatible linkage, not arbitrary build-time aliases.
    // In particular a private header definition can be copied into a caller
    // by a quoted include. Never infer that inclusion from a basename alone.
    pub(super) fn linked(&mut self, target: &str, name: &str, caller: &str) -> Option<&File> {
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
            return self.by_path(caller);
        }
        let mut private = file.internal(definition)?;
        for decl in file
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Declaration && s.name == name)
        {
            private |= file.internal(decl)?;
        }
        let file = self.by_path(caller)?;
        if private && !(target.ends_with(".h") && file.includes(caller, target)) {
            return None;
        }
        for site in file.sites.iter().filter(|s| s.name == name) {
            if site.kind == Kind::Definition
                || (site.kind == Kind::Declaration && file.internal(site)?)
            {
                return None;
            }
        }
        Some(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
