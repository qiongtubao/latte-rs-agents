//! Check ordered boolean claims against pinned C call sites. An input
//! chosen for a test is not a claim that the source always passes it.
use super::*;

// Only literal claims about one named argument at a specific outer call.
// A forwarded value is not a statement about every call to the leaf.
pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    let facts = m.argument_paths.as_ref()?;
    if !text.contains(':') || !(text.contains("true") || text.contains("false")) {
        return None;
    }
    static ASSERTION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:在\s*)?([a-zA-Z0-9_./-]+):([0-9]+)\s*",
            r"(?:[（(]([a-zA-Z_][a-zA-Z_0-9]*)[）)]\s*)?(?:处\s*)?",
            r"(?:调用\s*([a-zA-Z_][a-zA-Z_0-9]*)\s*时\s*)?",
            r"传入(?:的)?\s*([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:=|为)\s*(true|false)$"
        )).unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        let Some(hit) = ASSERTION.captures(sentence.trim()) else { continue };
        let Ok(line) = hit[2].parse::<u64>() else { continue };
        let inputs = std::iter::once(facts)
            .chain(facts["additional_inputs"].as_array().into_iter().flatten());
        let mut matches = inputs
            .flat_map(|input| input["paths"].as_array().into_iter().flatten())
            .filter(|row| {
                row["from_path"] == &hit[1]
                    && row["from"][1] == line
                    && hit.get(3).is_none_or(|name| row["from"][0] == name.as_str())
                    && hit.get(4).is_none_or(|name| row["via"][0] == name.as_str())
                    && row["via"][2] == &hit[5]
            });
        let Some(row) = matches.next() else { continue };
        let Some(actual) = row["from"][3].as_bool() else { continue };
        if matches.next().is_none() && actual != (&hit[6] == "true") {
            return Some(format!(
                "{}:{} 调用 {} 时传入 {}={actual}，与声明中的 {} 不符",
                &hit[1], &hit[2], row["via"][0].as_str()?, &hit[5], &hit[6]
            ));
        }
    }
    None
}

// The survey may keep a file but omit its less prominent definitions.
fn candidate_files<'a>(cwd: &Path, survey: &'a Survey, caller: &str) -> Option<Vec<&'a str>> {
    let mut args = vec![
        "--literal-pathspecs",
        "grep",
        "-l",
        "-z",
        "-F",
        "-w",
        "-e",
        caller,
        &survey.revision,
        "--",
    ];
    let options = args.len();
    args.extend(
        survey
            .files
            .keys()
            .filter(|p| safe_path(p) && graph_language(p).ok() == Some("c"))
            .map(String::as_str),
    );
    if args.len() == options {
        return None;
    }
    let hits = String::from_utf8(git(cwd, &args).ok()?).ok()?;
    hits.split_terminator('\0').map(|hit| {
        let (_, path) = hit.split_once(':')?;
        survey.files.get_key_value(path).map(|(key, _)| key.as_str())
    }).collect()
}

// A named entry point and relay bind an experiment to a particular call.
// Never generalize from a sampled caller list: resolve both edges in the
// pinned files and require a unique site in each named function.
fn unique_call<'a>(file: &'a File, caller: &str, callee: &str) -> Option<&'a symbols::Site> {
    let mut defs = file.sites.iter().filter(|s| s.kind == Kind::Definition && s.name == caller);
    let owner = defs.next()?;
    if defs.next().is_some() {
        return None;
    }
    let mut calls = file.sites.iter().filter(|s| {
        s.kind == Kind::Call && s.name == callee && owner.contains_call(s)
    });
    let site = calls.next()?;
    calls.next().is_none().then_some(site)
}

// A description may name only the entry and the leaf. Recover a single
// local relay from a direct return call. Do not select one branch of a
// multi-return entry or infer a target from the shape of the prose.
fn returned_relay(file: &File, entry: &str, leaf: &str) -> Option<String> {
    let owner = file.sites.iter().find(|s| s.kind == Kind::Definition && s.name == entry)?;
    let body = owner.syntax_node(&file.tree)?.child_by_field_name("body")?;
    let stmts = children(body)?;
    let last = *stmts.last()?;
    if last.kind() != "return_statement" {
        return None;
    }
    let mut earlier = stmts[..stmts.len() - 1].to_vec();
    while let Some(stmt) = earlier.pop() {
        if stmt.kind() == "return_statement" || stmt.kind().starts_with("preproc_") {
            return None;
        }
        earlier.extend(children(stmt)?);
    }
    let call = last.named_child(0)?;
    let name = call.child_by_field_name("function")?;
    if call.kind() != "call_expression" || name.kind() != "identifier"
        || file.sites.iter().any(|s| owner.contains_call(s) && s.name == leaf)
    {
        return None;
    }
    let relay = &file.text[name.byte_range()];
    let inner = unique_call(file, relay, leaf)?;
    (inner.syntax_node(&file.tree)?.parent()?.kind() == "return_statement").then(|| relay.into())
}

fn unique_path<'a>(paths: &mut Paths<'_>, survey: &'a Survey, name: &str) -> Option<&'a str> {
    let mut found = None;
    for path in candidate_files(paths.cwd, survey, name)? {
        let file = paths.by_path(path)?;
        for _ in file.sites.iter().filter(|s| s.kind == Kind::Definition && s.name == name) {
            if found.replace(path).is_some() {
                return None;
            }
        }
    }
    found
}

// A call expression is evidence of the argument's origin, not of its result.
// Only challenge an unconditional statement attached to a named call.
pub(in crate::code2book) fn null_arguments(
    cwd: &Path,
    survey: &Survey,
    source: &Source,
    text: &str,
) -> Option<String> {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，,；;。]\s*)(?:再由|由|经)?\s*([A-Za-z_]\w*)\s*(?:转发到|调用)\s*([A-Za-z_]\w*)",
            r"\s*(?:第\s*([0-9]+)\s*行\s*)?[（(；;，,]\s*",
            r"([A-Za-z_][A-Za-z_0-9]*)(?:\s*(?:与|和|、)\s*([A-Za-z_][A-Za-z_0-9]*))?",
            r"\s*(?:均|都)?(?:为空|为\s*NULL|=\s*NULL)(?:[）)，,；;。]|$)"
        )).unwrap()
    });
    if !(text.contains("为空") || text.contains("NULL"))
        || ["假设", "如果", "若", "是否", "可能", "？", "?", "或"].iter().any(|w| text.contains(w))
    {
        return None;
    }
    let hit = CLAIM.captures(text.trim())?;
    if hit[2] != source.symbol {
        return None;
    }
    let caller = &hit[1];
    let mut paths = Paths::new(cwd, &survey.revision);
    let path = unique_path(&mut paths, survey, caller)?;
    let leaf = paths.by_path(&source.path)?;
    let function = defining_site(&leaf.sites, source)?.syntax_node(&leaf.tree)?;
    let names: Vec<_> = parameters(function)?.into_iter()
        .map(|p| pointer_name(p, &leaf.text)).collect();
    let link = paths.linked(&source.path, &source.symbol, path)?;
    let site = unique_call(link.file, caller, &source.symbol)?;
    let file = link.at(site.start)?;
    for name in [hit.get(4), hit.get(5)].into_iter().flatten() {
        let Some(index) = names.iter().position(|n| n.as_deref() == Some(name.as_str())) else {
            continue;
        };
        let (_, arg) = file.argument(site, index, names.len())?;
        if arg.kind() == "call_expression" && !arg.has_error() {
            let expr = &file.text[arg.byte_range()];
            return Some(format!(
                "固定版本 {path}:{} 的 {caller} 调用 {} 时，指针参数 {} 的实参是 {expr}。仅凭调用无法断定返回 NULL，请写出实参来源或明确标注返回值假设。",
                site.start, source.symbol, name.as_str()
            ));
        }
    }
    None
}

pub(in crate::code2book) fn named_path(
    cwd: &Path,
    survey: &Survey,
    source: &Source,
    text: &str,
) -> Option<String> {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:通过|经由|经)\s*([A-Za-z_][A-Za-z_0-9]*)\s*(?:路径)?调用\s*([a-zA-Z_][a-zA-Z_0-9]*)",
            r"\s*(?:[，,]\s*使|(?:第\s*[0-9]+\s*行\s*)?[（(])\s*",
            r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:为|==|=)\s*(true|false|真|假)",
            r"(?:[、，,。)）]|\s*(?:且|与)|$)"
        )).unwrap()
    });
    if text.contains(['或', '？', '?']) || text.contains("||") {
        return None;
    }
    // The writer also puts a concrete example after the leaf invocation.
    // Bind only an explicit two-hop path to the same named leaf.
    static EXAMPLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^以\s*([A-Za-z_][A-Za-z_0-9]*)\s*(?:为|==|=)\s*(true|false|真|假)",
            r"(?:\s*[、,，]\s*[A-Za-z_][A-Za-z_0-9]*\s*=\s*[A-Za-z_0-9]+)*",
            r"\s*调用\s*([A-Za-z_][A-Za-z_0-9]*)\s*(?:并分配成功\s*)?[（(]如\s*",
            r"([A-Za-z_][A-Za-z_0-9]*)\s*(?:→|->)\s*([A-Za-z_][A-Za-z_0-9]*)\s*路径[）)]"
        )).unwrap()
    });
    let text = text.trim();
    let (entry, named, flag, value) = if let Some(hit) = CLAIM.captures(text) {
        let (_, [entry, named, flag, value]) = hit.extract();
        (entry, named, flag, value)
    } else {
        let (_, [flag, value, leaf, entry, relay]) = EXAMPLE.captures(text)?.extract();
        if leaf != source.symbol || relay == leaf {
            return None;
        }
        (entry, relay, flag, value)
    };
    let claim = match value {
        "真" => "true",
        "假" => "false",
        literal => literal,
    };
    let mut paths = Paths::new(cwd, &survey.revision);
    let entry_path = unique_path(&mut paths, survey, entry)?;
    let inferred;
    let (relay, relay_path) = if named == source.symbol {
        inferred = returned_relay(paths.by_path(entry_path)?, entry, named)?;
        (inferred.as_str(), entry_path)
    } else {
        (named, unique_path(&mut paths, survey, named)?)
    };
    let leaf = paths.by_path(&source.path)?;
    let function = defining_site(&leaf.sites, source)?.syntax_node(&leaf.tree)?;
    let (index, arity) = values::position(function, &leaf.text, flag, true)?;
    let link = paths.linked(&source.path, &source.symbol, relay_path)?;
    let call = unique_call(link.file, relay, &source.symbol)?;
    let (owner, arg) = link.at(call.start)?.argument(call, index, arity)?;
    let forward = values::resolve(owner.syntax_node(&link.file.tree)?, arg, &link.file.text, true)?;
    if forward.name != flag {
        return None;
    }
    let link = paths.linked(relay_path, relay, entry_path)?;
    let call = unique_call(link.file, entry, relay)?;
    let (_, arg) = link.at(call.start)?.argument(call, forward.index, forward.arity)?;
    let actual = &link.file.text[arg.byte_range()];
    (matches!(actual, "true" | "false") && actual != claim).then(|| format!(
        "固定版本 {entry_path}:{} 的 {entry} 调用 {relay} 时第 {} 个实参为 {actual}，转发到 {} 时 {flag}={actual}，与实验中的 {flag}={claim} 冲突。请修正调用入口或取值并核对观察结果。",
        call.start, forward.index + 1, source.symbol
    ))
}

// The survey truncates edges. Search only pinned survey paths and verify
// every candidate with the same argument decoder as the first hop.
fn alternatives(
    paths: &mut Paths<'_>,
    survey: &Survey,
    caller: &str,
    owner_path: &str,
    pos: (usize, usize),
) -> Option<String> {
    let mut values = BTreeMap::new();
    let mut matched = false;
    for path in candidate_files(paths.cwd, survey, caller)? {
        let link = paths.linked(owner_path, caller, path)?;
        let file = link.file;
        // Do not join calls to different same-named static functions.
        for _ in file
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Definition && s.name == caller)
        {
            if matched || path != owner_path {
                return None;
            }
            matched = true;
        }
        for site in file
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Call && s.name == caller)
        {
            link.at(site.start)?;
            let Some((_, arg)) = file.argument(site, pos.0, pos.1) else {
                continue;
            };
            let literal = &file.text[arg.byte_range()];
            if matches!(literal, "true" | "false") {
                values
                    .entry(literal.to_owned())
                    .or_insert_with(|| format!("{path}:{}", site.start));
            }
        }
    }
    (matched && values.len() == 2).then(|| {
        format!(
            "{} 传入 false，{} 传入 true",
            values["false"], values["true"]
        )
    })
}

pub(in crate::code2book) fn check(
    cwd: &Path,
    survey: &Survey,
    source: &Source,
    text: &str,
    locations: &[(usize, &str, usize)],
) -> Option<String> {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"([a-zA-Z_][a-zA-Z0-9_]*)([\p{Han}\s:=：]{1,16})((?:true|false)(?:\s*[,，、]\s*(?:true|false))+)(?:[^a-zA-Z0-9_]|$)").unwrap()
    });
    if locations.len() < 2 || !CLAIM.is_match(text) {
        return None;
    }
    let mut paths = Paths::new(cwd, &survey.revision);
    for claim in CLAIM.captures_iter(text) {
        let start = claim.get(1)?.start();
        let clause = text[..start]
            .rfind(['。', '；', ';', '？'])
            .map_or(0, |p| p + text[p..].chars().next().unwrap().len_utf8());
        let prefix = &text[clause..start];
        // Bind a literal list to the adjacent parameter, not to one
        // particular connective. Questions and negations assert no values.
        if ["是否", "不", "未", "可能", "能否"]
            .iter()
            .any(|s| claim[2].contains(s))
        {
            continue;
        }
        let values: Vec<_> = claim[3].split([',', '，', '、']).map(str::trim).collect();
        let sites: Vec<_> = locations
            .iter()
            .filter(|(at, _, _)| (clause..start).contains(at))
            .collect();
        if sites.len() != values.len() || sites.len() > 8 {
            continue;
        }
        let file = paths.by_path(&source.path)?;
        let function = defining_site(&file.sites, source)?.syntax_node(&file.tree)?;
        let Some((index, arity)) = values::position(function, &file.text, &claim[1], true) else {
            continue;
        };
        let mut pending = Vec::new();
        for (&(_, path, line), value) in sites.into_iter().zip(values) {
            let file = paths.linked(&source.path, &source.symbol, path)?.at(line)?;
            let mut matching = file
                .sites
                .iter()
                .filter(|s| s.kind == Kind::Call && s.start == line && s.name == source.symbol);
            let site = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            let (caller, arg) = file.argument(site, index, arity)?;
            let actual = &file.text[arg.byte_range()];
            if matches!(actual, "true" | "false") && actual != value {
                return Some(format!(
                    "{path}:{line} 调用 {} 的第 {} 个实参为 {actual}，与 {}={value} 不符",
                    source.symbol,
                    index + 1,
                    &claim[1]
                ));
            }
            if let Some(forward) =
                values::resolve(caller.syntax_node(&file.tree)?, arg, &file.text, true)
            {
                pending.push((path, line, caller.name.clone(), forward.name, (forward.index, forward.arity)));
            }
        }
        if [
            "假设",
            "设定",
            "取值示例",
            "本实验取",
            "选取",
            "指定",
            "测试输入",
        ]
        .iter()
        .any(|marker| prefix.contains(marker) || claim[2].contains(marker))
        {
            continue;
        }
        for (path, line, caller, name, pos) in pending {
            if let Some(origins) = alternatives(&mut paths, survey, &caller, path, pos) {
                return Some(format!(
                    "{path}:{line} 的 {} 实参转发 {caller} 的形参 {name}，不是固定值。上游调用点 {origins}。请明确实验选取的输入或分别说明两条路径。",
                    &claim[1]
                ));
            }
        }
    }
    None
}

#[test]
fn boolean_claim_checks_pinned_positions_and_distinguishes_test_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]).unwrap();
    let code = "void send(int id, bool ready) {}\nint *relay(bool enabled, int id) { log_flag(enabled); send(id, enabled); return 0; }\nvoid fixed(void) { send(1, /* flag */ false); }\nvoid changed(bool enabled, int id) { enabled = true; send(id, enabled); }\nvoid pass_on(bool ready) { send(1, ready); }\nvoid entry(void) { pass_on(false); }\nvoid both(void) { pass_on(false); pass_on(true); }\nvoid hop(bool ready) { return send(1, ready); }\nvoid outer(void) { return hop(false); }\nvoid forked(bool x) { if (x) return hop(true); return hop(false); }\nvoid consume(int *cache, int *pool) {}\nvoid supply(void) { consume(NULL, get_pool(0)); }\nvoid twice(void) { consume(NULL, NULL); consume(NULL, get_pool(1)); }\n";
    std::fs::write(cwd.join("calls.c"), code).unwrap();
    std::fs::write(cwd.join("entry.c"),"void a(void) { relay(false, 1); changed(true, 1); }\nvoid b(void) { relay(/*input*/ true, 2); changed(false, 2); }").unwrap();
    git(cwd, &["add", "."]).unwrap();
    git(
        cwd,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.org",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
        ],
    )
    .unwrap();
    let rev = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
    std::fs::write(cwd.join("entry.c"), "unrelated worktree").unwrap();
    let survey: Survey = decode(&json!({"revision":rev.trim(),"topic":"test","format":"md","files":{"calls.c":{},"entry.c":{}}}).to_string()).unwrap();
    let mut article: Article = decode(&json!({"key":"item","title":"分发","question":"何时分发？","source":{"path":"calls.c","symbol":"send","start":1,"end":1},"coverage":{"stages":["state"],"condition":"测试","observe":"核对结果"}}).to_string()).unwrap();
    let pointer: Source = decode(r#"{"path":"calls.c","symbol":"consume","start":11,"end":11}"#).unwrap();
    let check_null = |text: &str| null_arguments(cwd, &survey, &pointer, text);
    let bad_null = "经 entry 调用 supply，再由 supply 转发到 consume 第 11 行；cache 与 pool 为空，观察返回值";
    assert!(check_null(bad_null).unwrap().contains("get_pool(0)"));
    assert!(check_null("supply 调用 consume（pool 为 NULL）").is_some());
    for safe in ["supply 调用 consume（cache 为空）", "假设 supply 调用 consume（pool 为空）",
        "twice 调用 consume（pool 为空）", "supply 调用 unknown（pool 为空）",
        "supply 调用 consume（pool 为空时）"] {
        assert!(check_null(safe).is_none(), "{safe}");
    }
    let verify = |text: &str| named_path(cwd, &survey, &article.source, text);
    let example = "以 ready=true、id=1 调用 send 并分配成功（如 outer→hop 路径），观察返回值";
    assert!(verify(example).unwrap().contains("ready=false"));
    assert!(verify("以 ready=true 调用 send（如 outer -> hop 路径）").is_some());
    for safe in [
        example.replace("true", "false"),
        example.replace("send", "unknown"),
        example.replace("outer→hop", "outer→hop→send"),
        example.replace("outer→hop", "both→pass_on"),
        example.replace("如 ", "排除 "),
    ] {
        assert!(verify(&safe).is_none(), "{safe}");
    }
    let implicit = "经 outer 调用 send 第 1 行（ready 为真，传入有效指针）";
    assert!(verify(implicit).unwrap().contains("ready=false"));
    for safe in [
        implicit.replace("真", "假"),
        implicit.replace("outer", "forked"),
        implicit.replace("send", "unrelated"),
        implicit.replace("真", "真的可能吗？"),
        implicit.replace("outer", "both"),
    ] {
        assert!(verify(&safe).is_none(), "{safe}");
    }
    let bad = "通过 entry 路径调用 pass_on，使 ready 为 true、other 为 false，进入 send";
    assert!(verify(bad).unwrap().contains("ready=false"));
    for safe in [
        bad.replace("true", "false"),
        bad.replace("entry", "both"),
        bad.replace("entry", "unknown"),
        bad.replace("true、", "true 或"),
        bad.replace("true、", "true_value、"),
        format!("假设{bad}"),
    ] {
        assert!(verify(&safe).is_none(), "{safe}");
    }
    // The forwarding parameter is called enabled, not ready. An unrelated
    // value of the leaf parameter must not be attributed to the relay.
    assert!(verify("通过 a 路径调用 relay，使 ready 为 true。").is_none());
    assert!(verify("通过 a 路径调用 changed，使 enabled 为 false。").is_none());
    let mut hints = vec![
        json!({"depth":1,"path":"calls.c","caller":"relay","callee":"send","line":2,"callsite":"send(id, enabled)"}),
        json!({"depth":2,"path":"entry.c","caller":"a","callee":"relay","line":1,"callsite":"relay(false, 1)"}),
        json!({"depth":2,"path":"entry.c","caller":"b","callee":"relay","line":2,"callsite":"relay(/*input*/ true, 2)"}),
    ];
    let mut paths = Paths::new(cwd, rev.trim());
    let fact = paths.for_source(&article.source, code, &hints).unwrap();
    assert_eq!(fact["parameter"], "ready");
    assert_eq!(fact["position"], 2);
    assert_eq!(fact["paths"][0]["from"], json!(["a", 1, 1, false]));
    assert_eq!(fact["paths"][1]["from"], json!(["b", 2, 1, true]));
    let vars = article_repair::tests::fixture();
    let mut payload: Value = decode(&vars["material"]).unwrap();
    payload["argument_paths"] = fact.clone();
    let m: Material = decode(&payload.to_string()).unwrap();
    assert!(json!(m).get("argument_paths").is_none());
    for safe in [
        "entry.c:1 传入 enabled=false。",
        "entry.c:2 传入 enabled=true。",
        "假设 entry.c:1 传入 enabled=true。",
        "entry.c:1 传入 enabled=true？",
        "entry.c:1 传入 enabled=true && other。",
        "entry.c:1 调用 other 时传入 enabled=true。",
        "entry.c:1（b）传入 enabled=true。",
        "other/entry.c:1 传入 enabled=true。",
        "entry.c:1 传入 ready=true。",
    ] {
        assert!(conflict(&m, safe).is_none(), "{safe}");
    }
    let mut draft: Value = decode(&vars["article_draft"]).unwrap();
    draft["explanation"] = json!("在 entry.c:1（a）调用 relay 时传入 enabled=true。");
    draft["notes"]["42"] = json!("entry.c:2 传入的 enabled 为 false。");
    draft["terms"]["开关"] = json!("entry.c:1 传入 enabled=true。");
    let error = validate_draft(&draft.to_string(), &m).unwrap_err();
    for field in ["explanation", "notes.42", "terms.开关", "enabled=false", "enabled=true"] {
        assert!(error.contains(field), "{error}");
    }
    hints[1].as_object_mut().unwrap().remove("callsite");
    let stored = reviewed_calls(Some(
        &json!({"page":{"caller_hints":hints,"argument_paths":fact}}).to_string(),
    ));
    assert_eq!(
        paths
            .for_source(&article.source, code, &stored["page"])
            .unwrap(),
        fact
    );
    hints[1]["callsite"] = json!("relay(true, 1)");
    assert!(paths.for_source(&article.source, code, &hints).is_none());
    hints[1].as_object_mut().unwrap().remove("callsite");
    hints[2]["line"] = json!(1);
    assert!(paths.for_source(&article.source, code, &hints).is_none());
    let mut validate = |condition: &str| {
        article.coverage.as_mut().unwrap().condition = condition.to_string();
        let mut errors = Vec::new();
        experiment_errors(
            Some(cwd),
            std::iter::once((0, &article)),
            Some(&survey),
            |_, field, msg| {
                assert_eq!(field, "coverage.condition");
                errors.push(msg)
            },
        );
        errors.join("\n")
    };
    // A compact survey can omit both definitions. The normal outline check
    // must still report the editable condition, including after a restart.
    let diagnostic = validate(bad);
    assert!(diagnostic.contains("coverage.condition") && diagnostic.contains("calls.c:6")
        && diagnostic.contains("ready=false"), "{diagnostic}");
    assert!(validate(&bad.replace("true", "false")).is_empty());
    let claim = "在 relay(calls.c:2)、fixed(calls.c:3) 调用点，ready 分别为 true、false";
    let error = validate(claim);
    assert!(
        error.contains("entry.c:1") && error.contains("entry.c:2") && error.contains("enabled"),
        "{error}"
    );
    for wording in ["依次为", "参数分别为", "的实参取值是", " = "] {
        assert_eq!(validate(&claim.replace("分别为", wording)), error);
    }
    assert!(validate(&claim.replace("分别为", "是否分别为")).is_empty());
    assert!(validate(&format!("本实验选取{claim}")).is_empty());
    assert!(
        validate(&format!("本实验选取{}", claim.replace("、false", "、true")))
            .contains("第 2 个实参")
    );
    assert!(validate(&claim.replace("relay(calls.c:2)", "changed(calls.c:4)")).is_empty());
    assert!(validate(&claim.replace("ready", "result")).is_empty());
}
