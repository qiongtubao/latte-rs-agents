//! A call-site hint can omit the option assignments an experiment needs.
//! Recheck explicitly named callers against the pinned file. This projection
//! does not expand the article's approved citations or edit scope.
use super::*;

pub(in crate::code2book) fn attach(
    cwd: &Path,
    revision: &str,
    article: &Article,
    entry: &mut serde_json::Map<String, Value>,
) {
    entry.remove("caller_setup");
    let Some(coverage) = &article.coverage else {
        return;
    };
    let Some(hints) = entry.get("caller_hints").and_then(Value::as_array) else {
        return;
    };
    let names = planning::tokens(&coverage.condition)
        .into_iter()
        .chain(
            coverage
                .contrast
                .iter()
                .flat_map(|c| planning::tokens(&c.condition)),
        )
        .collect::<BTreeSet<_>>();
    let path = &article.source.path;
    let selected = hints
        .iter()
        .filter(|h| h["path"] == *path && h["caller"].as_str().is_some_and(|s| names.contains(s)))
        .take(2)
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return;
    }
    let Ok(raw) = source_text(cwd, revision, path) else {
        return;
    };
    let Ok(lang) = graph_language(path) else {
        return;
    };
    let Ok(sites) = symbols::index(lang, &raw) else {
        return;
    };
    let mut setup = Vec::new();
    for h in selected {
        let Some(call) = sites.iter().find(|c| {
            c.kind == Kind::Call
                && h["callee"] == c.name
                && h["line"].as_u64() == Some(c.start as u64)
        }) else {
            continue;
        };
        let Some(caller) = sites
            .iter()
            .filter(|d| d.kind == Kind::Definition && d.contains_call(call))
            .min_by_key(|d| d.end - d.start)
        else {
            continue;
        };
        if h["caller"] != caller.name {
            continue;
        }
        let start = caller.start.max(call.start.saturating_sub(MAX_EXCERPT - 1));
        let lines: Vec<_> = raw
            .lines()
            .enumerate()
            .take(call.start)
            .skip(start.saturating_sub(1))
            .filter(|(_, l)| !l.trim().is_empty())
            .map(|(i, l)| format!("{} {}", i + 1, l.trim_end()))
            .collect();
        let snippet = json!({"path":path,"caller":caller.name,"callee":call.name,
            "call_line":call.start,"prefix_omitted":start>caller.start,"lines":lines});
        if snippet.to_string().len() <= 2400 {
            setup.push(snippet);
        }
    }
    if !setup.is_empty() {
        entry.insert("caller_setup".into(), Value::Array(setup));
    }
}

#[test]
fn setup_uses_the_named_pinned_call_and_discards_stale_context() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]).unwrap();
    let file = cwd.join("a.c");
    std::fs::write(&file,"int entry(void) {\n int clear = 1;\n return allocate(clear);\n}\nint other(void) { return allocate(0); }").unwrap();
    git(cwd, &["add", "a.c"]).unwrap();
    git(
        cwd,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
        ],
    )
    .unwrap();
    let rev = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    std::fs::write(file, "changed").unwrap();
    let a: Article = serde_json::from_value(
        json!({"key":"item","title":"清空结果","question":"何时清空？",
      "source":{"path":"a.c","symbol":"allocate","start":1,"end":2},"after":[],
      "coverage":{"stages":["branch"],"condition":"调用 other_name","observe":"读取结果",
      "contrast":{"condition":"调用 entry","observe":"核对结果"}}}),
    )
    .unwrap();
    let mut view = json!({"caller_setup":"stale","caller_hints":[
        {"path":"a.c","caller":"entry","callee":"allocate","line":3},
        {"path":"a.c","caller":"other","callee":"allocate","line":5}]});
    attach(cwd, rev.trim(), &a, view.as_object_mut().unwrap());
    assert_eq!(view["caller_setup"].as_array().unwrap().len(), 1);
    assert_eq!(view["caller_setup"][0]["lines"][1], "2  int clear = 1;");
    view["caller_hints"][0]["line"] = json!(5);
    attach(cwd, rev.trim(), &a, view.as_object_mut().unwrap());
    assert!(view.get("caller_setup").is_none());
}
