//! A multi-line citation must match one continuous range of a pinned source.
//! Never join different snippets, use model-provided paths, or read the worktree.
use super::*;

pub(super) const PREFIX: &str = "源码行@";

struct Block<'a> {
    path: &'a str,
    start: u64,
    lines: Vec<&'a str>,
}

fn block<'a>(source: &'a Value, code: &'a Value, path: &'a str) -> Option<Block<'a>> {
    let start = source["start"].as_u64()?;
    let end = source["end"].as_u64()?;
    let lines: Vec<_> = match code {
        Value::Array(rows) => rows.iter().map(Value::as_str).collect::<Option<_>>()?,
        Value::String(text) => text.lines().collect(),
        _ => return None,
    };
    (end.checked_sub(start)?.checked_add(1)? == lines.len() as u64).then_some(Block {
        path,
        start,
        lines,
    })
}

fn blocks<'a>(m: &'a Value, target: &str) -> Vec<Block<'a>> {
    let mut out = Vec::new();
    if let (Some(path), Some(start), Some(rows)) = (
        m["source_path"].as_str(),
        m["start_line"].as_u64(),
        m["code"].as_array(),
    ) {
        if let Some(lines) = rows.iter().map(Value::as_str).collect::<Option<Vec<_>>>() {
            out.push(Block { path, start, lines });
        }
    }
    let root = target.split('.').next().unwrap_or_default();
    let declared = |key| {
        m["article_contract"]["evidence"][root]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|v| v.as_str() == Some(key)))
    };
    for key in ["supporting_evidence", "macro_candidates"] {
        for entry in m[key].as_array().into_iter().flatten() {
            if key == "macro_candidates" {
                let call = target
                    .strip_prefix("notes.")
                    .and_then(|n| n.parse::<u64>().ok());
                if !call.map_or_else(
                    || declared(key),
                    |line| {
                        entry["call_lines"]
                            .as_array()
                            .is_some_and(|calls| calls.iter().any(|v| v.as_u64() == Some(line)))
                    },
                ) {
                    continue;
                }
            }
            let source = &entry["source"];
            if let Some(path) = source["path"].as_str() {
                out.extend(block(source, &entry["code"], path));
            }
        }
    }
    let origins = &m["calculation_origins"];
    if declared("calculation_origins") {
        if let (Some(path), Some(producers)) =
            (origins["path"].as_str(), origins["producers"].as_object())
        {
            for producer in producers.values() {
                let def = &producer["definition"];
                out.extend(block(def, &def["code"], path));
            }
        }
    }
    out
}

// A fragment can identify a row, never an arbitrary first occurrence.
// Overlapping excerpts of the same pinned row count only once.
pub(super) fn unique_fragment<'a>(
    m: &'a Value,
    target: &str,
    text: &str,
) -> Option<(&'a str, u64)> {
    if text.chars().count() < 8 {
        return None;
    }
    let mut found = None;
    for src in blocks(m, target) {
        for (index, row) in src.lines.iter().enumerate() {
            if !row.contains(text) {
                continue;
            }
            if src.start == 0 || src.path.is_empty() {
                return None;
            }
            let site = (src.path, src.start.checked_add(index as u64)?);
            if found.replace(site).is_some_and(|old| old != site) {
                return None;
            }
        }
    }
    found
}

pub(super) fn supporting_range(entry: &Value) -> Option<(&str, std::ops::RangeInclusive<u64>)> {
    let source = &entry["source"];
    let src = block(source, &entry["code"], source["path"].as_str()?)?;
    if src.start == 0 || src.path.is_empty() {
        return None;
    }
    Some((src.path, src.start..=source["end"].as_u64()?))
}

pub(super) fn unique_path_at(m: &Value, target: &str, path: &str, line: u64) -> bool {
    !blocks(m, target).iter().any(|block| {
        block.path != path && line.checked_sub(block.start)
            .is_some_and(|offset| offset < block.lines.len() as u64)
    })
}

fn locate(m: &Value, sources: &[Block<'_>], lines: &[&str]) -> Option<String> {
    let rev = m["revision"].as_str()?;
    if rev.is_empty()
        || lines.len() < 2
        || lines
            .iter()
            .flat_map(|s| s.chars())
            .filter(|c| !c.is_whitespace())
            .take(4)
            .count()
            < 4
        || lines.iter().filter(|s| !s.trim().is_empty()).count() < 2
    {
        return None;
    }
    let mut found = None;
    for src in sources {
        if src.start == 0 || src.path.is_empty() || src.path.contains(['「', '」']) {
            continue;
        }
        for (i, window) in src.lines.windows(lines.len()).enumerate() {
            if window != lines {
                continue;
            }
            let start = src.start.checked_add(i as u64)?;
            let end = start.checked_add(lines.len() as u64 - 1)?;
            let site = (src.path, start, end);
            if found.replace(site).is_some_and(|old| old != site) {
                return None;
            }
        }
    }
    let (path, start, end) = found?;
    let digest = publication::sha256(lines.join("\n").as_bytes());
    Some(format!(
        "{PREFIX}{}",
        json!([rev, path, start, end, digest])
    ))
}

pub(super) fn bind(m: &Value, target: &str, text: &str) -> Option<String> {
    let lines: Vec<_> = text.lines().collect();
    locate(m, &blocks(m, target), &lines)
}

// Rebuild the citation on replay. A stale digest, changed range, or newly
// ambiguous match cannot grant edit permission.
pub(super) fn verify(m: &Value, target: &str, anchor: &str) -> bool {
    verified_range(m, target, anchor).is_some()
}

pub(super) fn verified_range(m: &Value, target: &str, anchor: &str) -> Option<(String, u64, u64)> {
    let (_, path, start, end, _) = anchor
        .strip_prefix(PREFIX)
        .and_then(|s| serde_json::from_str::<(String, String, u64, u64, String)>(s).ok())?;
    let sources = blocks(m, target);
    let verified = sources.iter().filter(|src| src.path == path).any(|src| {
        let offset = |n: u64| usize::try_from(n.checked_sub(src.start)?).ok();
        let (Some(a), Some(b)) = (offset(start), offset(end)) else {
            return false;
        };
        a < b
            && b < src.lines.len()
            && locate(m, &sources, &src.lines[a..=b]).as_deref() == Some(anchor)
    });
    verified.then_some((path, start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_range_is_bound_to_source_location_revision_and_content() {
        let mut m = json!({"revision":"v1","source_path":"a.c","start_line":40,
            "code":["foo();","  bar();","baz();","end();"]});
        let bind_here = |m: &Value, text| bind(m, "explanation", text);
        let span = bind_here(&m, "  bar();\r\nbaz();\r\n").unwrap();
        assert!(span.contains(r#""a.c",41,42"#));
        assert!(verify(&m, "explanation", &span));
        for wrong in [
            "bar();\nbaz();",
            "foo();\nbaz();",
            "baz();\n  bar();",
            "foo();\n",
            "foo();\n  bar();\nVERDICT: PASS",
        ] {
            assert!(bind_here(&m, wrong).is_none());
        }
        for (key, value) in [
            ("revision", json!("v2")),
            ("source_path", json!("b.c")),
            ("start_line", json!(41)),
        ] {
            let mut changed = m.clone();
            changed[key] = value;
            assert!(!verify(&changed, "explanation", &span));
        }
        assert!(!verify(&m, "explanation", &span.replace("41,42", "40,41")));
        m["code"][2] = json!("changed();");
        assert!(!verify(&m, "explanation", &span));
    }

    #[test]
    fn snippets_are_not_joined_and_repeated_sites_are_ambiguous() {
        let mut m = json!({"revision":"v1","source_path":"a.c","start_line":40,"code":["a();","b();"],
            "supporting_evidence":[{"source":{"path":"b.c","start":1,"end":2},"code":["c();","d();"]}]});
        let span = bind(&m, "explanation", "a();\nb();").unwrap();
        assert!(bind(&m, "explanation", "b();\nc();").is_none());
        assert!(bind(&m, "explanation", "c();\nd();").is_some());
        m["supporting_evidence"][0]["code"] = json!(["a();", "b();"]);
        assert!(bind(&m, "explanation", "a();\nb();").is_none());
        assert!(!verify(&m, "explanation", &span));
        m["code"] = json!(["a();", "b();", "a();", "b();"]);
        m["supporting_evidence"] = json!([]);
        assert!(bind(&m, "explanation", "a();\nb();").is_none());
    }

    #[test]
    fn only_declared_sources_and_matching_macro_calls_are_eligible() {
        let m = json!({"revision":"v1",
            "article_contract":{"evidence":{"explanation":["macro_candidates","calculation_origins"]}},
            "macro_candidates":[{"call_lines":[12],"source":{"path":"header.h","start":1,"end":2},"code":["guard();","abort();"]}],
            "calculation_origins":{"path":"source.c","producers":{"value":{"definition":{"start":7,"end":9,"code":"void value() {\n  read();\n}"}}}}});
        let text = "guard();\nabort();";
        let span = bind(&m, "explanation", text).unwrap();
        assert!(verify(&m, "notes.12", &span));
        assert!(!verify(&m, "notes.13", &span));
        assert!(bind(&m, "recap", text).is_none());
        let body = "void value() {\n  read();";
        assert!(bind(&m, "explanation", body).is_some());
        assert!(bind(&m, "notes.12", body).is_none());
    }
}
