//! Check ordered boolean claims against pinned C call sites. An input
//! chosen for a test is not a claim that the source always passes it.
use super::*;

fn position(function: Node<'_>, raw: &str, name: &str) -> Option<(usize, usize)> {
    let params = parameters(function)?;
    let index = params.iter().position(|p| {
        p.child_by_field_name("declarator")
            .is_some_and(|id| id.kind() == "identifier" && &raw[id.byte_range()] == name)
            && p.child_by_field_name("type")
                .is_some_and(|ty| matches!(&raw[ty.byte_range()], "bool" | "_Bool"))
    })?;
    Some((index, params.len()))
}

// Accept earlier by-value forwarding, but not a possible reassignment,
// shadow declaration, address escape or preprocessor branch.
fn forwarded(function: Node<'_>, arg: Node<'_>, raw: &str) -> Option<(usize, usize)> {
    if arg.kind() != "identifier" {
        return None;
    }
    let name = &raw[arg.byte_range()];
    let pos = position(function, raw, name)?;
    let body = function.child_by_field_name("body")?;
    if raw[body.start_byte()..arg.start_byte()].contains('#') {
        return None;
    }
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if node.start_byte() >= arg.start_byte() {
            continue;
        }
        if node.kind() == "identifier"
            && &raw[node.byte_range()] == name
            && node.parent()?.kind() != "argument_list"
        {
            return None;
        }
        pending.extend(children(node)?);
    }
    Some(pos)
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
    let hits = String::from_utf8(git(paths.cwd, &args).ok()?).ok()?;
    let mut values = BTreeMap::new();
    let mut matched = false;
    for hit in hits.split_terminator('\0') {
        let Some((_, path)) = hit.split_once(':') else {
            continue;
        };
        if !survey.files.contains_key(path) {
            continue;
        }
        let file = paths.by_path(path)?;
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
        regex::Regex::new(r"([a-zA-Z_][a-zA-Z0-9_]*)\s*分别为\s*((?:true|false)(?:\s*[,，、]\s*(?:true|false))+)(?:[^a-zA-Z0-9_]|$)").unwrap()
    });
    if locations.len() < 2 || !text.contains("分别为") {
        return None;
    }
    let mut paths = Paths::new(cwd, &survey.revision);
    for claim in CLAIM.captures_iter(text) {
        let start = claim.get(1)?.start();
        let clause = text[..start]
            .rfind(['。', '；', ';', '？'])
            .map_or(0, |p| p + text[p..].chars().next().unwrap().len_utf8());
        let prefix = &text[clause..start];
        let values: Vec<_> = claim[2].split([',', '，', '、']).map(str::trim).collect();
        let sites: Vec<_> = locations
            .iter()
            .filter(|(at, _, _)| (clause..start).contains(at))
            .collect();
        if sites.len() != values.len() || sites.len() > 8 {
            continue;
        }
        let file = paths.by_path(&source.path)?;
        let function = defining_site(&file.sites, source)?.syntax_node(&file.tree)?;
        let (index, arity) = position(function, &file.text, &claim[1])?;
        let mut pending = Vec::new();
        for (&(_, path, line), value) in sites.into_iter().zip(values) {
            let file = paths.by_path(path)?;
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
            if let Some(pos) = forwarded(caller.syntax_node(&file.tree)?, arg, &file.text) {
                pending.push((path, line, caller.name.clone(), actual.to_owned(), pos));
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
        .any(|marker| prefix.contains(marker))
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

// Expose both origins even when the prose contains no recognizable claim.
// This is static argument evidence; neither path is guaranteed to execute.
pub(super) struct Inputs {
    arity: usize,
    flags: Vec<(usize, String)>,
}

pub(super) fn inputs(source: &Source, raw: &str) -> Option<Inputs> {
    if graph_language(&source.path).ok()? != "c" {
        return None;
    }
    let sites = symbols::index("c", raw).ok()?;
    let site = defining_site(&sites, source)?;
    let header = site.definition_header(raw)?;
    if !header.contains("bool") && !header.contains("_Bool") {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let owner = site.syntax_node(&tree)?;
    let params = parameters(owner)?;
    let arity = params.len();
    let flags: Vec<_> = params
        .iter()
        .enumerate()
        .filter_map(|(i, param)| {
            let id = param.child_by_field_name("declarator")?;
            let name = &raw[id.byte_range()];
            position(owner, raw, name)?;
            Some((i, name.to_owned()))
        })
        .collect();
    (!flags.is_empty()).then_some(Inputs { arity, flags })
}

pub(super) fn trace(
    paths: &mut Paths<'_>,
    symbol: &str,
    inputs: Inputs,
    hints: &[Value],
) -> Option<Value> {
    let Inputs { arity, flags } = inputs;
    for (index, name) in flags {
        for via in hints
            .iter()
            .filter(|h| h["depth"] == 1 && h["callee"] == symbol)
        {
            let Some((param, (i, n))) = paths.file(via).and_then(|f| {
                let (func, arg) = f.call(via, index, arity)?;
                Some((
                    f.text[arg.byte_range()].to_owned(),
                    forwarded(func, arg, &f.text)?,
                ))
            }) else {
                continue;
            };
            let mut origins = BTreeMap::new();
            for from in hints
                .iter()
                .filter(|h| h["depth"] == 2 && h["callee"] == via["caller"])
            {
                let Some(literal) = paths.file(from).and_then(|f| {
                    let (_, arg) = f.call(from, i, n)?;
                    f.text[arg.byte_range()].parse::<bool>().ok()
                }) else {
                    continue;
                };
                origins.insert(literal,json!({"from":[from["caller"],from["line"],i+1,literal],
                    "from_path":from["path"],"via":[via["caller"],via["line"],param],"via_path":via["path"]}));
            }
            if origins.len() == 2 {
                let fact = json!({"parameter":name,"position":index+1,"paths":origins.into_values().collect::<Vec<_>>()});
                paths.remaining = paths.remaining.checked_sub(fact.to_string().len())?;
                return Some(fact);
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
    let code = "void send(int id, bool ready) {}\nint *relay(bool enabled, int id) { log_flag(enabled); send(id, enabled); return 0; }\nvoid fixed(void) { send(1, /* flag */ false); }\nvoid changed(bool enabled, int id) { enabled = true; send(id, enabled); }\n";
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
    let claim = "在 relay(calls.c:2)、fixed(calls.c:3) 调用点，ready 分别为 true、false";
    let error = validate(claim);
    assert!(
        error.contains("entry.c:1") && error.contains("entry.c:2") && error.contains("enabled"),
        "{error}"
    );
    assert!(validate(&format!("本实验选取{claim}")).is_empty());
    assert!(
        validate(&format!("本实验选取{}", claim.replace("、false", "、true")))
            .contains("第 2 个实参")
    );
    assert!(validate(&claim.replace("relay(calls.c:2)", "changed(calls.c:4)")).is_empty());
    assert!(validate(&claim.replace("ready", "result")).is_empty());
}
