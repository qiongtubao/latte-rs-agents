//! A header definition is a candidate, not a preprocessor trace. Never infer
//! an active definition or a build flag's value from its name.
use super::*;
use std::sync::LazyLock;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Candidate {
    call_lines: BTreeSet<usize>,
    source: Source,
    code: Vec<String>,
}

pub(super) fn collect(cwd: &Path, m: &Material, raw: &str) -> Vec<Candidate> {
    if graph_language(&m.source_path).ok() != Some("c")
        || !matches!(m.revision.len(), 40 | 64)
        || !m.revision.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return vec![];
    }
    let Ok(sites) = symbols::index("c", raw) else {
        return vec![];
    };
    let mut calls = BTreeMap::<String, BTreeSet<usize>>::new();
    for site in sites.iter() {
        if site.start < m.start_line
            || site.end >= m.start_line + m.code.len()
            || !identifier(&site.name)
            || !site
                .call_expression(raw)
                .and_then(|expr| expr.strip_prefix(&site.name))
                .is_some_and(|args| args.trim_start().starts_with('('))
        {
            continue;
        }
        calls
            .entry(site.name.clone())
            .or_default()
            .insert(site.start);
    }
    if calls.is_empty() || calls.len() > 64 {
        return vec![];
    }
    // One search for the entire excerpt. Ignore private macros of unrelated
    // translation units, but count local overrides and undefs as ambiguity.
    let pattern = format!(
        r"^[[:blank:]]*#[[:blank:]]*(define|undef)[[:blank:]]+({})([^a-zA-Z0-9_]|$)",
        calls.keys().cloned().collect::<Vec<_>>().join("|")
    );
    let Ok(bytes) = git(
        cwd,
        &[
            "grep",
            "-I",
            "-n",
            "-z",
            "-E",
            "-e",
            &pattern,
            &m.revision,
            "--",
            "*.h",
            &format!(":(literal){}", m.source_path),
        ],
    ) else {
        return vec![];
    };
    let Ok(rows) = std::str::from_utf8(&bytes) else {
        return vec![];
    };
    let mut hits = BTreeMap::new();
    static DIRECTIVE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^\s*#\s*(?:define|undef)\s+([A-Za-z_][A-Za-z_0-9]*)").unwrap()
    });
    for row in rows.lines() {
        let Some((file, rest)) = row.split_once('\0') else {
            return vec![];
        };
        let Some((line, text)) = rest.split_once('\0') else {
            return vec![];
        };
        let Some(path) = file
            .strip_prefix(&m.revision)
            .and_then(|s| s.strip_prefix(':'))
        else {
            return vec![];
        };
        let Some(name) = DIRECTIVE.captures(text).and_then(|cap| cap.get(1)) else {
            return vec![];
        };
        hits.entry(name.as_str())
            .and_modify(|v| *v = None)
            .or_insert(Some((path, line)));
    }
    let mut result = vec![];
    let mut budget = 3072;
    for (name, (path, line)) in hits
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .take(8)
    {
        let Some(lines) = calls.remove(name) else {
            continue;
        };
        let Some(item) = definition(cwd, &m.revision, path, line, name, lines) else {
            continue;
        };
        let Ok(encoded) = compact(&item) else {
            continue;
        };
        if encoded.len() <= budget {
            budget -= encoded.len();
            result.push(item);
        }
    }
    result
}

fn definition(
    cwd: &Path,
    rev: &str,
    path: &str,
    line: &str,
    name: &str,
    call_lines: BTreeSet<usize>,
) -> Option<Candidate> {
    let start = line.parse::<usize>().ok()?;
    let raw = source_text(cwd, rev, path).ok()?;
    let row = raw.lines().nth(start.checked_sub(1)?)?;
    let offset = raw
        .split_inclusive('\n')
        .take(start - 1)
        .map(str::len)
        .sum::<usize>()
        + row.find('#')?;
    let tree = source_snapshot::parse("c", &raw)?;
    let mut node = tree
        .root_node()
        .descendant_for_byte_range(offset, offset + 1)?;
    while node.kind() != "preproc_function_def" {
        node = node.parent()?;
    }
    if node.has_error()
        || node.start_byte() != offset
        || node
            .child_by_field_name("name")?
            .utf8_text(raw.as_bytes())
            .ok()?
            != name
    {
        return None;
    }
    let text = node.utf8_text(raw.as_bytes()).ok()?.trim_end();
    if text.len() > 1536 || text.lines().count() > 24 || text.ends_with('\\') {
        return None;
    }
    let code: Vec<String> = text.lines().map(String::from).collect();
    Some(Candidate {
        call_lines,
        source: Source {
            symbol: name.into(),
            path: path.into(),
            definition: None,
            start,
            end: start + code.len() - 1,
        },
        code,
    })
}

fn invocation_site(m: &Material, line: usize) -> Option<(&Candidate, String)> {
    let mut candidates = m
        .macro_candidates
        .iter()
        .filter(|c| c.call_lines.contains(&line));
    let item = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let site = m.code.get(line.checked_sub(m.start_line)?)?.trim();
    if site.len() > 180 || site.contains(['`', '#']) {
        return None;
    }
    Some((item, format!("void f(void){{{site}}}")))
}

fn invocation_args<'a>(
    tree: &'a tree_sitter::Tree,
    invocation: &str,
    name: &str,
) -> Option<tree_sitter::Node<'a>> {
    let body = return_facts::definition(tree, invocation, "f")?.child_by_field_name("body")?;
    let stmt = body.named_child(0)?;
    let call = stmt.named_child(0)?;
    if body.named_child_count() != 1
        || stmt.kind() != "expression_statement"
        || call.kind() != "call_expression"
        || &invocation[call.child_by_field_name("function")?.byte_range()] != name
    {
        return None;
    }
    call.child_by_field_name("arguments")
}

// A single string key followed by a string and a value is common in
// diagnostics. Describe argument binding, never the active expansion,
// evaluation of the argument or the presence of output.
pub(super) fn variadic_note(m: &Material, line: usize) -> Option<String> {
    let (item, raw) = invocation_site(m, line)?;
    let name = &item.source.symbol;
    let definition = item.code.first()?.strip_prefix("#define")?.trim_start();
    let (params, _) = definition
        .strip_prefix(name)?
        .strip_prefix('(')?
        .split_once(')')?;
    let (key, rest) = params.split_once(',')?;
    if !identifier(key.trim()) || rest.trim() != "..." {
        return None;
    }
    let tree = return_facts::parse_c(&raw)?;
    let args = invocation_args(&tree, &raw, name)?;
    if args.named_child_count() != 3 {
        return None;
    }
    let args = argument_paths::children(args)?;
    let [first, second, value] = args.as_slice() else {
        return None;
    };
    if first.kind() != "string_literal"
        || second.kind() != "string_literal"
        || value.kind() != "identifier"
    {
        return None;
    }
    let label = &raw[first.byte_range()];
    let format = &raw[second.byte_range()];
    let value = &raw[value.byte_range()];
    if ![label, format].iter().all(|s| {
        s.len() <= 64
            && s.starts_with('"')
            && s.ends_with('"')
            && s[1..s.len() - 1]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " ._:%-".contains(c))
    }) || !identifier(value)
    {
        return None;
    }
    Some(format!("本行给 {name} 传入 {label}、{format} 和 {value}。按候选宏定义，后两项是可变参数。仅凭调用处不能确定运行时是否有输出。"))
}

// The definition and invocation are separate evidence. Describe a single
// guarded block as written, without assuming that this header was selected,
// that a branch hint is transparent, or that a build removed the code.
pub(super) fn guarded_note(m: &Material, line: usize) -> Option<String> {
    let (item, invocation) = invocation_site(m, line)?;
    let name = &item.source.symbol;
    let tree = return_facts::parse_c(&invocation)?;
    let args = invocation_args(&tree, &invocation, name)?;
    if args.named_child_count() != 1 {
        return None;
    }
    let argument = &invocation[args.named_child(0)?.byte_range()];
    let raw = item.code.join("\n").replace("\\\n", "");
    let (param, expansion) = raw
        .strip_prefix("#define")?
        .trim_start()
        .strip_prefix(name)?
        .strip_prefix('(')?
        .split_once(')')?;
    let param = param.trim();
    if !identifier(param) || expansion.contains("##") {
        return None;
    }
    // C stringification in diagnostic arguments isn't a C expression.
    // Mask it for parsing only, retaining the original byte offsets.
    let original = format!("void f(void){{{expansion};}}");
    let parsed = original.replace(&format!("#{param}"), &format!(" {param}"));
    let tree = return_facts::parse_c(&parsed)?;
    let body = return_facts::definition(&tree, &parsed, "f")?.child_by_field_name("body")?;
    let once = body.named_child(0)?;
    let block = once.child_by_field_name("body")?;
    let branch = block.named_child(0)?;
    if body.named_child_count() != 1
        || once.kind() != "do_statement"
        || &parsed[once
            .child_by_field_name("condition")?
            .named_child(0)?
            .byte_range()]
            != "0"
        || block.kind() != "compound_statement"
        || block.named_child_count() != 1
        || branch.kind() != "if_statement"
        || branch.child_by_field_name("alternative").is_some()
    {
        return None;
    }
    let cond = &original[branch.child_by_field_name("condition")?.byte_range()];
    if cond.len() > 160
        || cond.contains(['#', '`', '\n', '"'])
        || !crate::learn_cite::contains_word(cond, param)
    {
        return None;
    }
    let actions = branch.child_by_field_name("consequence")?;
    if actions.kind() != "compound_statement" || !(1..=4).contains(&actions.named_child_count()) {
        return None;
    }
    let mut names = vec![];
    let mut cursor = actions.walk();
    for stmt in actions.named_children(&mut cursor) {
        let call = stmt.named_child(0)?;
        let func = call.child_by_field_name("function")?;
        if stmt.kind() != "expression_statement"
            || call.kind() != "call_expression"
            || func.kind() != "identifier"
        {
            return None;
        }
        names.push(&original[func.byte_range()]);
    }
    Some(format!(
        "本行调用 {name}，实参是 {argument}。若采用 {} 第 {} 行的候选宏定义，形参 {param} 对应该实参。条件 {cond} 为真时进入分支，其中写有对 {} 的调用。实际采用的定义和配置取决于构建环境。",
        item.source.path, item.source.start, names.join("、")
    ))
}

// A release guarantee needs build evidence. A conditional observation,
// a question, or a quoted claim under review is not such a guarantee.
pub(super) fn conflict(m: &Material, target: &str, text: &str) -> Option<String> {
    if m.macro_candidates.is_empty() {
        return None;
    }
    static GUARANTEE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)(?:",
            r"(?:不会|不再|会|未|不|必然|一定)(?:被)?(?:编译|包含|保留|打包)(?:进|入|到|在)(?:最终)?(?:发布|非调试|release)(?:的)?(?:代码|版本|构建|版|二进制|产物)",
            r"|(?:发布(?:构建|版本|版|模式)|非调试(?:构建|版本|版|模式)|(?-u:\brelease\b))",
            r"(?:中|下|时|模式|构建|版本|版|\s)*",
            r"(?:也|仍然?|同样|照样|依然|一定|总是|会|必然|要求|始终|都|默认|不再|不|未|被)*",
            r"(?:生效|成立|触发|执行|中止|有效|启用|检查|断言失败|禁用|失效|移除|编译掉|(?:是|为)?空操作))"
        )).unwrap()
    });
    let line = target
        .strip_prefix("notes.")
        .and_then(|v| v.parse::<usize>().ok());
    let term = target.strip_prefix("terms.").unwrap_or("");
    for clause in text.split_inclusive(['。', '！', '？', '?', '；', '\n']) {
        if clause.ends_with(['？', '?']) {
            continue;
        }
        for hit in GUARANTEE.find_iter(clause) {
            let before = &clause[..hit.start()];
            let after = &clause[hit.end()..];
            if [
                "无法证明",
                "不能推断",
                "无法确定",
                "不能说",
                "不保证",
                "并非",
                "是否",
                "假设",
                "如果",
                "不能保证",
                "可能",
                "不能断言",
                "无法推断",
            ]
            .iter()
            .any(|s| before.ends_with(s))
                || before.rsplit_once('“').is_some_and(|(lead, quoted)| {
                    !quoted.contains('”')
                        && after.contains('”')
                        && !["改为", "应为", "替换为", "改成", "写成"]
                            .iter()
                            .any(|verb| lead.trim_end_matches(['：', ':', ' ']).ends_with(verb))
                })
                || after.starts_with(['吗', '么'])
            {
                continue;
            }
            for item in &m.macro_candidates {
                let s = &item.source;
                if line.is_some_and(|n| item.call_lines.contains(&n))
                    || crate::learn_cite::contains_word(term, &s.symbol)
                    || crate::learn_cite::contains_word(clause, &s.symbol)
                {
                    return Some(format!(
                        "{}:{}–{} 仅提供 {} 的候选宏定义，未证明发布构建的有效配置。请依据宏体中的条件核对，不能断言「{}」。",
                        s.path,
                        s.start,
                        s.end,
                        s.symbol,
                        hit.as_str()
                    ));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variadic_notes_require_unique_definition_and_simple_arguments() {
        let mut payload: Value = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let site = r#"TRACE("allocator.start", "bytes: %zu", count);"#;
        let candidate = json!({"call_lines":[42],"source":{"path":"a.h","symbol":"TRACE","start":5,"end":5},
            "code":["#define TRACE(key, ...) emit(key, __VA_ARGS__)"]});
        payload["code"] = json!([site]);
        payload["macro_candidates"] = json!([candidate]);
        let m: Material = decode(&payload.to_string()).unwrap();
        let note = variadic_note(&m, 42).unwrap();
        assert!(
            note.contains("allocator.start")
                && note.contains("bytes: %zu")
                && note.contains("count")
        );
        assert!(note.contains("不能确定"));
        assert!(article_contract::ArticleContract::fixed_note(
            &m,
            42,
            &json!(note)
        ));
        for row in [
            site.replace("count", "next()"),
            site.replace("count", "count++"),
            site.replace("TRACE", "other"),
            site.replace("count", "count, x"),
            site.replace("allocator.start", "a\"b"),
            format!("{site} extra();"),
        ] {
            payload["code"] = json!([row]);
            let m: Material = decode(&payload.to_string()).unwrap();
            assert!(variadic_note(&m, 42).is_none(), "{row}");
        }
        payload["code"] = json!([site]);
        payload["macro_candidates"] = json!([candidate, candidate]);
        let m: Material = decode(&payload.to_string()).unwrap();
        assert!(variadic_note(&m, 42).is_none());
        payload["macro_candidates"] = json!([candidate]);
        payload["macro_candidates"][0]["code"] = json!(["#define TRACE(a,b,c) emit(a,b,c)"]);
        let m: Material = decode(&payload.to_string()).unwrap();
        assert!(variadic_note(&m, 42).is_none());
    }

    #[test]
    fn pinned_direct_calls_only_and_no_translation_unit_leak() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let raw = "void run(int x) {\n verify(x); /* hidden(x); */\n twice(x);\n}\n";
        std::fs::write(cwd.join("a.c"), raw).unwrap();
        std::fs::write(
            cwd.join("other.c"),
            "#undef verify\n#define verify(x) other(x)\n",
        )
        .unwrap();
        std::fs::write(cwd.join("a.h"),"#ifndef verify\n#define verify(x) do { \\\n if (checks && !(x)) stop(); \\\n} while (0)\n#endif\n#define hidden(x) 1\n#define twice(x) 2\n").unwrap();
        std::fs::write(cwd.join("b.h"), "#undef twice\n").unwrap();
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
        let rev = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(cwd.join("a.h"), "#define verify(x) dirty\n").unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut payload: Value = decode(&vars["material"]).unwrap();
        payload["revision"] = json!(rev.trim());
        payload["start_line"] = json!(2);
        payload["code"] = json!([" verify(x); /* hidden(x); */", " twice(x);"]);
        let m: Material = decode(&payload.to_string()).unwrap();
        let items = collect(cwd, &m, raw);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].call_lines, BTreeSet::from([2]));
        assert_eq!((items[0].source.start, items[0].source.end), (2, 4));
        assert!(items[0].code[1].contains("checks"));
        payload["macro_candidates"] = json!(items);
        vars.insert("material".into(), payload.to_string());
        let m: Material = decode(&vars["material"]).unwrap();
        assert!(article_contract::note_error(&m, 2, "发布构建中同样成立").is_some());
        assert!(article_contract::note_error(&m, 3, "发布构建中同样成立").is_none());
        assert!(conflict(&m, "terms.verify", "发布构建中也要求成立").is_some());
        assert!(conflict(&m, "notes.2", "若 checks 为真且条件失败，宏体会调用 stop").is_none());
        assert!(conflict(&m, "notes.2", "原文“发布构建中同样成立”缺少证据").is_none());
        assert!(conflict(&m, "terms.verify", "发布构建下默认为空操作。").is_some());
        assert!(conflict(&m, "terms.verify", "发布构建下可能被编译掉。").is_none());
        assert!(conflict(&m, "notes.2", "发布构建中也生效？").is_none());
        assert!(conflict(&m, "notes.2", "建议改为：“发布构建中也生效”。").is_some());
        let bad = "VERDICT: REJECT\nTARGETS: [\"notes.2\"]\nnotes.2：发布构建中也要求成立";
        assert!(
            article_repair::review_conflict(&vars, bad)
                .unwrap()
                .contains("a.h:2")
        );
        assert!(article_findings::filter_rejection(&vars, bad).is_none());
        let mixed = "VERDICT: REJECT\nTARGETS: [\"notes.2\",\"recap\"]\nnotes.2：发布构建中也要求成立\nrecap：说明输入来源";
        let kept = article_findings::filter_rejection(&vars, mixed).unwrap();
        assert!(kept.contains("说明输入来源") && !kept.contains("notes.2"));
    }
}
