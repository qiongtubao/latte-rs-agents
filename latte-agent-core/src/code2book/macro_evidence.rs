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
    let tree = symbols::parser_for("c").ok()?.parse(&raw, None)?;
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

// A release guarantee needs build evidence. A conditional observation,
// a question, or a quoted claim under review is not such a guarantee.
pub(super) fn conflict(m: &Material, target: &str, text: &str) -> Option<String> {
    if m.macro_candidates.is_empty() {
        return None;
    }
    static GUARANTEE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)(?:发布(?:构建|版本|版|模式)|非调试(?:构建|版本|版|模式)|(?-u:\brelease\b))",
            r"(?:中|下|时|模式|构建|版本|版|\s)*",
            r"(?:也|仍然?|同样|照样|依然|一定|总是|会|必然|要求|始终|都|默认|不再|不|未|被)*",
            r"(?:生效|成立|触发|执行|中止|有效|启用|检查|断言失败|禁用|失效|移除|编译掉|(?:是|为)?空操作)"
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
