//! A name in prose is not necessarily a symbol. Check an explicit call relation
//! only when its opposite endpoint matches a pinned call site exactly.
use super::*;
use std::sync::LazyLock;

#[derive(Serialize)]
struct Edge<'a> {
    caller: &'a str,
    callee: &'a str,
    path: &'a str,
    line: u64,
}

fn edges(m: &Material) -> impl Iterator<Item = Edge<'_>> {
    m.prerequisite_calls
        .as_deref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let source = &row["source"];
            let caller = source["symbol"].as_str()?;
            let callee = row["callee"].as_str()?;
            if callee != m.symbol || !identifier(caller) || !identifier(callee) {
                return None;
            }
            Some(Edge {
                caller,
                callee,
                path: source["path"].as_str()?,
                line: source["start"].as_u64()?,
            })
        })
}

// Framing gets the same bounded links as validation, not entire upstream drafts.
pub(in crate::code2book) fn framing(m: &Material) -> Option<Value> {
    let calls = edges(m).collect::<Vec<_>>();
    (!calls.is_empty()).then(|| json!(calls))
}

// Titles, reading plans and article keys can contain the very typo being
// checked. Only source identifiers may veto an otherwise unique diagnosis.
fn known(m: &Material, name: &str) -> bool {
    let mentions = |s: &str| tokens(s).any(|word| word == name);
    let matches =
        |s: &Source, lines: &[String]| s.symbol == name || lines.iter().any(|line| mentions(line));
    m.symbol == name
        || m.code.iter().any(|line| mentions(line))
        || m.reachable_functions.iter().any(|f| f == name)
        || m.callers.iter().any(|c| matches(&c.source, &c.code))
        || m.supporting_evidence
            .iter()
            .chain(&m.upstream_sources)
            .any(|e| matches(&e.source, &e.code))
        || m.prerequisite_calls
            .as_deref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|row| {
                row["source"]["symbol"].as_str() == Some(name)
                    || row["caller_signature"]["declaration"]
                        .as_str()
                        .is_some_and(mentions)
                    || row["code"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .any(mentions)
            })
}

impl References<'_> {
    pub(super) fn edge_conflict(&self, text: &str) -> Option<String> {
        if self.material.prerequisite_calls.is_none() || !text.contains("调用") {
            return None;
        }
        static RELATION: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
            r"([a-zA-Z_][a-zA-Z_0-9]*)[ \t]*(?:会|将)?(?:先|直接|再)?调用[ \t]*(?:函数[ \t]*)?([a-zA-Z_][a-zA-Z_0-9]*)"
        ).unwrap()
        });
        for clause in text.split_inclusive(['。', '？', '?', '！', '；', '\n']) {
            if clause.ends_with(['？', '?']) {
                continue;
            }
            for hit in RELATION.captures_iter(clause) {
                let whole = hit.get(0)?;
                let before = clause[..whole.start()].trim_end();
                let after = clause[whole.end()..].trim_start();
                if before.ends_with(['.', ':', '>', '#'])
                    || after.starts_with(['.', ':'])
                    || [
                        "假设", "假如", "如果", "若", "不是", "并非", "反例", "错误", "不会",
                        "不要", "不应",
                    ]
                    .iter()
                    .any(|p| before.ends_with(p))
                    || before.ends_with(['“', '「', '"', '《'])
                {
                    continue;
                }
                let (caller, callee) = (&hit[1], &hit[2]);
                let mut candidates = edges(self.material).filter_map(|edge| {
                    let (found, want) = if callee == edge.callee {
                        (caller, edge.caller)
                    } else if caller == edge.caller {
                        (callee, edge.callee)
                    } else {
                        return None;
                    };
                    if found.len().min(want.len()) < 4
                        || !one_edit(found.as_bytes(), want.as_bytes())
                    {
                        return None;
                    }
                    Some((found, want, edge))
                });
                let Some((found, want, edge)) = candidates.next() else {
                    continue;
                };
                if known(self.material, found) || candidates.any(|(_, other, _)| other != want) {
                    continue;
                }
                return Some(format!(
                    "{} 第 {} 行的调用关系是 {} 调用 {}，请核对「{}」的拼写。",
                    edge.path, edge.line, edge.caller, edge.callee, found
                ));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.symbol = "decide".into();
        m.title = "routes-entry".into();
        m.code = vec!["int decide(int n) {return n;}".into()];
        m.prerequisite_calls = Some(Box::new(json!([{"article":"routes-entry",
            "source":{"path":"run.c","symbol":"route","start":6},
            "code":[" return decide(n);"],"callee":"decide"}])));
        m
    }

    #[test]
    fn framing_and_validation_use_the_same_pinned_names() {
        let m = fixture();
        assert_eq!(
            framing(&m).unwrap(),
            json!([{"caller":"route","callee":"decide","path":"run.c","line":6}])
        );
        let refs = References::new(&m);
        for text in [
            "先修篇《route 先问 decide》交代了 routes 会先调用 decide，接着返回。",
            "route 调用 decied",
        ] {
            let error = refs.conflict(text).unwrap();
            assert!(
                error.contains("run.c 第 6 行") && error.contains("route 调用 decide"),
                "{error}"
            );
        }
        for text in [
            "route 调用 decide",
            "routes 不会调用 decide",
            "假设 routes 调用 decide",
            "routes 调用 decide？",
            "obj.routes 调用 decide",
            "multiple routes",
            "routes 调用 other",
        ] {
            assert_eq!(refs.conflict(text), None, "{text}");
        }
    }

    #[test]
    fn only_the_affected_field_needs_repair() {
        let mut m = fixture();
        m.code = vec!["int decide(int n) {".into(), "return n; }".into()];
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.introduction = "从入口看，routes 会先调用 decide，接着返回。".into();
        assert!(check_fields(&draft, &m).only_field("introduction"));
        draft.introduction = draft.introduction.replace("routes", "route");
        assert!(check_fields(&draft, &m).finish().is_ok());
    }

    #[test]
    fn no_guess_for_missing_ambiguous_or_known_names() {
        let mut m = fixture();
        let text = "routes 调用 decide";
        m.code.push("int routes;".into());
        assert_eq!(References::new(&m).conflict(text), None);
        m.code.pop();
        let rows = m
            .prerequisite_calls
            .as_mut()
            .unwrap()
            .as_array_mut()
            .unwrap();
        let mut other = rows[0].clone();
        other["source"]["symbol"] = json!("routex");
        rows.push(other);
        assert_eq!(References::new(&m).conflict(text), None);
        m.prerequisite_calls = None;
        assert_eq!(framing(&m), None);
        assert_eq!(References::new(&m).conflict(text), None);
    }
}
