//! Optional evidence for one reading gap. Only direct calls in the cited
//! lines are roots. Follow one further local edge, keeping the bridge.
use super::*;

pub(in crate::code2book) async fn gap_helpers(
    cwd: &Path,
    revision: &str,
    source: &Source,
    known: &BTreeSet<Source>,
) -> Vec<Vec<Source>> {
    if graph_language(&source.path).ok() != Some("c") {
        return Vec::new();
    }
    let Ok(raw) = pinned_source_text(cwd, revision, &source.path, MAX_TARGET_SOURCE_BYTES) else {
        return Vec::new();
    };
    let Ok(lines) = excerpt_from_text(&raw, source) else {
        return Vec::new();
    };
    let mut groups = Vec::new();
    for call in candidates(&raw, source, &lines.join("\n"))
        .into_iter()
        .take(FRESH_DEFINITIONS)
    {
        let body = match call.local {
            Some(local) => local,
            None => {
                let Some(body) = external(cwd, revision, &call.name).await else {
                    continue;
                };
                body
            }
        };
        let bridge = body.source;
        if validate_citation_range(&bridge).is_err() {
            continue;
        }
        let already_shown = known.iter().any(|k| {
            k.path == bridge.path
                && k.symbol == bridge.symbol
                && k.start <= bridge.start
                && k.end >= bridge.end
        });
        let mut group = if already_shown {
            Vec::new()
        } else {
            vec![bridge.clone()]
        };
        if let Ok(text) = pinned_source_text(cwd, revision, &bridge.path, MAX_TARGET_SOURCE_BYTES) {
            for next in candidates(&text, &bridge, &body.code.join("\n"))
                .into_iter()
                .filter_map(|c| c.local)
                .filter(|s| {
                    validate_citation_range(&s.source).is_ok()
                        && !known
                            .iter()
                            .any(|k| k.path == s.source.path && k.symbol == s.source.symbol)
                })
                .take(FRESH_DEFINITIONS)
            {
                if already_shown {
                    // The bridge already belongs to this article. Its children
                    // are independent citations, not a chain through each other.
                    groups.push(vec![next.source]);
                } else {
                    group.push(next.source);
                }
            }
        }
        if !group.is_empty() {
            groups.push(group);
        }
    }
    groups
}

#[tokio::test]
async fn stays_inside_citation_and_uses_pinned_unambiguous_helpers() {
    let (repo, revision) = crate::code2book::outline_repair_tests::pinned_c_fixture();
    let cwd = repo.path();
    std::fs::write(cwd.join("src/start.c"), "void start(){unverified();}").unwrap();
    let mut src = Source {
        path: "src/start.c".into(),
        symbol: "start".into(),
        start: 5,
        end: 5,
        definition: None,
    };
    let groups = gap_helpers(cwd, &revision, &src, &BTreeSet::new()).await;
    assert_eq!(groups.len(), 2);
    assert_eq!(
        groups[1]
            .iter()
            .map(|s| s.symbol.as_str())
            .collect::<Vec<_>>(),
        ["through"]
    );
    let known = BTreeSet::from([groups[0][0].clone(), groups[1][0].clone()]);
    assert!(gap_helpers(cwd, &revision, &src, &known).await.is_empty());
    src.symbol = "through".into();
    src.start = 4;
    src.end = 4;
    let groups = gap_helpers(cwd, &revision, &src, &BTreeSet::new()).await;
    assert_eq!(groups[0][0].path, "src/bridge.h");
    src.start = 3;
    assert!(gap_helpers(cwd, &revision, &src, &BTreeSet::new())
        .await
        .is_empty());
    src.path = "src/split.c".into();
    src.symbol = "entry".into();
    src.definition = Some(Definition { start: 3, end: 28 });
    src.start = 25;
    src.end = 27;
    let groups = gap_helpers(cwd, &revision, &src, &BTreeSet::new()).await;
    assert_eq!(
        groups[0]
            .iter()
            .map(|s| s.symbol.as_str())
            .collect::<Vec<_>>(),
        ["branch", "leaf"]
    );
    let known = BTreeSet::from([groups[0][0].clone()]);
    let children = gap_helpers(cwd, &revision, &src, &known).await;
    assert_eq!(children, vec![vec![groups[0][1].clone()]]);
    src.end = 26;
    assert!(gap_helpers(cwd, &revision, &src, &BTreeSet::new())
        .await
        .is_empty());
}
