// Optional evidence for a narrow C pattern: a zero-argument predicate
// comparing a file-scope object against a named state. Never use live files.
use super::*;

#[derive(Serialize)]
pub(super) struct Concept {
    revision: String,
    pub(super) function: String,
    pub(super) variable: String,
    #[serde(skip)]
    pub(super) state: String,
    pub(super) note: String,
    sources: Vec<Value>,
}

fn predicate(raw: &str, name: &str) -> Option<(usize, String, String, String)> {
    if !identifier(name) {
        return None;
    }
    let pattern=regex::Regex::new(&format!(r"(?m)^{name}\(void\)\s*\{{\s*return\s+\(\s*([A-Za-z_]\w*)\s*==\s*([A-Za-z_]\w*)\s*\);\s*\}}")).ok()?;
    let mut hits = pattern.captures_iter(raw);
    let hit = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    let at = hit.get(0)?.start();
    let tree = return_facts::parse_c(raw)?;
    let node = tree
        .root_node()
        .descendant_for_byte_range(at, at + name.len())?;
    if node.kind() != "identifier" || node.parent()?.kind() != "function_declarator" {
        return None;
    }
    Some((
        node.start_position().row + 1,
        hit[1].into(),
        hit[2].into(),
        hit[0].into(),
    ))
}

fn file_declaration(raw: &str, at: usize, recover: bool) -> bool {
    let Some(tree) = return_facts::parse_c(raw) else {
        return false;
    };
    let Some(mut n) = tree.root_node().descendant_for_byte_range(at, at + 1) else {
        return false;
    };
    while n.kind() != "declaration" {
        let Some(p) = n.parent() else { return false };
        n = p;
    }
    if n.start_byte() != at || n.has_error() {
        return false;
    }
    while let Some(p) = n.parent() {
        if p.kind() == "translation_unit" {
            return true;
        }
        // Conditional fragments in unrelated initializers can make the C
        // parser wrap later top-level declarations in an ERROR node. Require
        // an intact original declaration plus a second, same-offset parse.
        if recover && p.is_error() && p.parent().is_some_and(|n| n.kind() == "translation_unit") {
            let Some(prefix) = neutral_prefix(&raw[..at]) else {
                return false;
            };
            let Some((decl, _)) = raw[at..].split_once(';') else {
                return false;
            };
            return file_declaration(&format!("{prefix}{decl};"), at, false);
        }
        if p.kind() != "preproc_ifdef" {
            return false;
        }
        n = p;
    }
    false
}

fn neutral_prefix(raw: &str) -> Option<String> {
    let mut depth = 0usize;
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        let directive = line
            .trim_start()
            .strip_prefix('#')
            .and_then(|s| s.split_whitespace().next());
        match directive {
            Some("if" | "ifdef" | "ifndef") => depth += 1,
            Some("endif") => depth = depth.checked_sub(1)?,
            Some("else" | "elif") if depth > 0 => {}
            _ => {
                if depth != 0 && line.contains(['{', '}']) {
                    return None;
                }
                out.push_str(line);
                continue;
            }
        }
        if line.trim_end().ends_with('\\') {
            return None;
        }
        out.push_str(&" ".repeat(line.len().checked_sub(1)?));
        out.push('\n');
    }
    (depth == 0 && raw.len() == out.len() && raw != out).then_some(out)
}

fn evidence(cwd: &Path, revision: &str, path: &str, name: &str) -> Option<Concept> {
    let raw = source_text(cwd, revision, path).ok()?;
    let (line, var, state, body) = predicate(&raw, name)?;
    if !identifier(&var) || !identifier(&state) {
        return None;
    }
    let bytes = git(
        cwd,
        &[
            "grep", "-l", "-z", "-w", "-F", "-e", &var, revision, "--", "*.c", "*.h",
        ],
    )
    .ok()?;
    let paths = std::str::from_utf8(&bytes)
        .ok()?
        .split_terminator('\0')
        .collect::<Vec<_>>();
    if paths.len() > 12 {
        return None;
    }
    let declaration = regex::Regex::new(&format!(
        r"(?m)^(extern[ \t]+)?([A-Za-z_]\w*)[ \t]+{var}[ \t]*(=[ \t]*[A-Za-z_]\w*)?;[ \t]*$"
    ))
    .ok()?;
    let ambiguous=regex::Regex::new(&format!(r"(?m)^[ \t]*(?:#[ \t]*(?:define|undef)[ \t]+{var}\b|.*\b(?:_Thread_local|thread_local|__thread)\b.*\b{var}\b)")).ok()?;
    let mut decl = None;
    let mut def = None;
    for hit in paths {
        let file = hit.strip_prefix(revision)?.strip_prefix(':')?;
        let text = source_text(cwd, revision, file).ok()?;
        if ambiguous.is_match(&text) {
            return None;
        }
        for cap in declaration.captures_iter(&text) {
            let span = cap.get(0)?;
            if !file_declaration(&text, span.start(), true) {
                return None;
            }
            let slot = match (cap.get(1), cap.get(3)) {
                (Some(_), None) => &mut decl,
                (None, Some(_)) => &mut def,
                _ => return None,
            };
            let n = text[..span.start()].lines().count() + 1;
            let source = json!({"path":file,"line":n,"text":span.as_str().trim()});
            if slot.replace((cap[2].to_owned(), source)).is_some() {
                return None;
            }
        }
    }
    let ((t, decl), (u, def)) = (decl?, def?);
    if t != u {
        return None;
    }
    let function = format!("{name}()");
    let note = format!(
        "{function} 读的是文件作用域变量 {var}，检查它是否等于 {state}。线程读到的是同一份状态。"
    );
    Some(Concept {
        revision: revision.into(),
        function,
        variable: var,
        state,
        note,
        sources: vec![json!({"path":path,"line":line,"text":body}), decl, def],
    })
}

pub(super) fn lookup(cwd: &Path, m: &Material, call: &str) -> Option<Concept> {
    let name = call.strip_suffix("()")?;
    source_snapshot::with_snapshot(|| evidence(cwd, &m.revision, &m.source_path, name))
}

impl Concept {
    pub(super) fn grade(&self, claim: Option<&str>, prose: &str) -> Value {
        let suspicious = prose.split_inclusive(['。', '！', '？']).find(|s| {
            !s.ends_with('？')
                && !["不是", "并非", "不能", "不代表", "无法", "并不"]
                    .iter()
                    .any(|k| s.contains(k))
                && (s.contains(&self.function)
                    || s.contains(&self.variable)
                    || s.contains("初始化"))
                && [
                    "当前线程分配器",
                    "每个线程各自",
                    "线程私有",
                    "线程独有",
                    "当前线程的初始化",
                ]
                .iter()
                .any(|k| {
                    s.match_indices(k).any(|(at, _)| {
                        // Negation applies to this occurrence, not the whole sentence.
                        let prefix = s[..at].trim_end();
                        !["而非", "而非各", "而非每个"].iter().any(|n| prefix.ends_with(n))
                    })
                })
        });
        let status = match claim {
            Some("线程私有") => "conflict",
            Some("共享") if suspicious.is_none() => "match",
            _ => "unknown",
        };
        json!({"title":format!("{} 读取的状态",self.function),"status":status,"actual":claim.unwrap_or("未作答"),"expected":"共享",
            "note":suspicious.map(|s|format!("请核对复述里的线程归属「{s}」")).unwrap_or_else(||self.note.clone())})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conditional_recovery_rejects_changes_to_block_scope() {
        assert!(neutral_prefix("#ifdef X\nvoid f(){\n#endif\n").is_none());
        assert!(neutral_prefix("#if X\n").is_none());
        let src = "#ifndef X\nattr(weak)\n#endif\n";
        assert_eq!(neutral_prefix(src).unwrap().len(), src.len());
    }
    #[test]
    fn only_a_pinned_unique_ordinary_definition_supports_shared_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let save = |name: &str, body: &str| std::fs::write(root.join(name), body).unwrap();
        git(root, &["init", "-q"]).unwrap();
        let commit = || {
            git(root, &["add", "."]).unwrap();
            git(
                root,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            )
            .unwrap();
            String::from_utf8(git(root, &["rev-parse", "HEAD"]).unwrap())
                .unwrap()
                .trim()
                .to_owned()
        };
        save("test.h","extern flag_t state;\nstatic inline int\nready(void) { return (state == done); }\nint unrelated;\n");
        save("test.c", "flag_t state = initial;\n");
        let rev = commit();
        let read = |rev: &str| evidence(root, rev, "test.h", "ready");
        let c = read(&rev).unwrap();
        assert_eq!(
            c.sources[0]["text"],
            "ready(void) { return (state == done); }"
        );
        assert_eq!(c.sources[0]["line"], 3);
        assert_eq!(
            c.grade(Some("共享"), "说明当前线程分配器还没初始化。")["status"],
            "unknown"
        );
        assert_eq!(
            c.grade(Some("共享"), "不是线程私有的初始化标志。")["status"],
            "match"
        );
        assert_eq!(
            c.grade(Some("共享"), "两线程共享 state，ready() 读取的就是这个变量，而非各线程私有状态。")["status"],
            "match"
        );
        assert_eq!(
            c.grade(Some("共享"), "ready() 读取线程私有状态，而非共享状态。")["status"],
            "unknown"
        );
        assert_eq!(
            c.grade(Some("共享"), "ready() 读取 state 而非各线程私有状态，但 state 是线程私有的。")["status"],
            "unknown"
        );
        assert_eq!(c.grade(Some("线程私有"), "")["status"], "conflict");
        save("more.c", "flag_t state = other;\n");
        assert!(read(&commit()).is_none());
        save("more.c", "");
        for body in [
            "_Thread_local flag_t state = initial;\n",
            "void f(void){\nflag_t state = initial;\n}\n",
            "/*\nflag_t state = initial;\n*/\n",
            "flag_t state = initial;\n#define state other\n",
        ] {
            save("test.c", body);
            assert!(read(&commit()).is_none(), "{body}");
        }
        assert!(read(&rev).is_some());
    }
}
