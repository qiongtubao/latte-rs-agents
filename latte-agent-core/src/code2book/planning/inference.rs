//! Automatic plans for small, bounded call trees. A pair of outgoing
//! calls is not a branch unless the pinned syntax places them in opposite arms.
use super::*;

fn opposite_arms(cwd: &Path, revision: &str, node: &Node, targets: &[String]) -> Option<()> {
    let raw = source_text(cwd, revision, &node.path).ok()?;
    let lang = graph_language(&node.path).ok()?;
    let tree = symbols::parser_for(lang).ok()?.parse(&raw, None)?;
    let sites = symbols::index(lang, &raw).ok()?;
    let mut arms = BTreeMap::new();
    for site in sites.iter().filter(|s| {
        s.kind == Kind::Call
            && targets.contains(&s.name)
            && node.start <= s.start
            && s.end <= node.end
    }) {
        let mut child = site.syntax_node(&tree)?;
        while let Some(parent) = child.parent() {
            if matches!(parent.kind(), "if_expression" | "if_statement") {
                for arm in ["consequence", "alternative"] {
                    if parent.child_by_field_name(arm) == Some(child) {
                        if arms.insert((parent.id(), arm), &site.name).is_some() {
                            return None;
                        }
                    }
                }
            }
            child = parent;
        }
    }
    arms.iter()
        .any(|(&(id, arm), a)| {
            arm == "consequence" && arms.get(&(id, "alternative")).is_some_and(|b| b != a)
        })
        .then_some(())
}

// Keep examples and tests available for explicit topics without allowing
// their entry points to displace the library under study.
pub(super) fn production(path: &str) -> bool {
    !path.split('/').any(|p| {
        matches!(
            p,
            "test"
                | "tests"
                | "fixtures"
                | "examples"
                | "scripts"
                | "bindings"
                | "bench"
                | "benches"
        )
    }) && !path.ends_with("_test.go")
}

pub(super) fn discover(
    cwd: &Path,
    revision: &str,
    nodes: &[Node],
    names: &BTreeMap<&str, Vec<usize>>,
) -> Option<Group> {
    let unique = |name: &str| match names.get(name)?.as_slice() {
        [i] => Some(*i),
        _ => None,
    };
    let entry = match names.get("main") {
        Some(_) => unique("main").filter(|&i| production(&nodes[i].path))?,
        None => {
            // A library with a single connected entry can be handled like
            // an executable. Ambiguous roots stay in the evidence planner.
            let called: BTreeSet<_> = nodes
                .iter()
                .filter(|n| production(&n.path))
                .flat_map(|n| n.calls.iter().map(|(_, name)| name.as_str()))
                .collect();
            let mut roots = nodes.iter().filter(|n| {
                production(&n.path)
                    && !called.contains(n.name.as_str())
                    && n.calls
                        .iter()
                        .any(|(_, name)| names.contains_key(name.as_str()))
            });
            let first = unique(&roots.next()?.name)?;
            if roots.next().is_some() {
                return None;
            }
            first
        }
    };
    let mut queue = VecDeque::from([entry]);
    let mut seen = BTreeSet::new();
    let mut edges = Vec::new();
    let mut compare = None;
    while let Some(i) = queue.pop_front() {
        let n = &nodes[i];
        if !production(&n.path)
            || !seen.insert(i)
            || seen.len() > 12
            || n.end - n.start >= MAX_EXCERPT
            || !identifier(&n.name)
        {
            return None;
        }
        let targets = n
            .calls
            .iter()
            .filter(|(_, name)| names.contains_key(name.as_str()))
            .map(|(_, name)| name.clone())
            .collect::<Vec<_>>();
        if targets.len() > 1 {
            if targets.len() != 2 || compare.is_some() || i == entry {
                return None;
            }
            opposite_arms(cwd, revision, n, &targets)?;
            compare = Some(n.name.clone());
        }
        for child in targets {
            queue.push_back(unique(&child)?);
            edges.push([n.name.clone(), child]);
        }
    }
    Some(Group {
        requires: None,
        entry: Some(nodes[entry].name.clone()),
        compare: Some(compare?),
        experiment: None,
        cases: None,
        terms: vec![nodes[entry].name.clone()],
        edges,
    })
}

pub(super) fn terminals(group: &Group) -> impl Iterator<Item = &String> {
    group
        .edges
        .iter()
        .map(|[_, b]| b)
        .filter(|b| !group.edges.iter().any(|[a, _]| a == *b))
}

pub(super) fn results(survey: &Survey, outline: &Outline) -> Result<BTreeSet<String>, String> {
    let Some(route) = survey.route.as_ref().filter(|r| r.inferred) else {
        return Ok(BTreeSet::new());
    };
    let [group] = route.groups.as_slice() else {
        return Err("推导路径缺少唯一入口".into());
    };
    let mut keys = BTreeSet::new();
    for symbol in terminals(group) {
        let mut rows = outline_articles(outline)
            .filter(|a| a.source.symbol == *symbol && a.key != "path-summary");
        let (Some(row), None) = (rows.next(), rows.next()) else {
            return Err(format!("缺少唯一的分支终点 {symbol}"));
        };
        keys.insert(row.key.clone());
    }
    keys.insert("path-summary".into());
    Ok(keys)
}

pub(super) fn validate(survey: &Survey, outline: &Outline) -> Result<(), String> {
    let Some(route) = survey.route.as_ref().filter(|r| r.inferred) else {
        return Ok(());
    };
    let mut keys = results(survey, outline)?;
    keys.remove("path-summary");
    let summary = outline_articles(outline)
        .find(|a| a.key == "path-summary")
        .ok_or("缺少分支结果汇总")?;
    if !keys
        .iter()
        .all(|id| summary.after.contains(id) && summary.writing_dependencies().contains(id))
    {
        return Err("汇总必须依赖每条分支的结果".into());
    }
    let defs = indexed_definitions(survey);
    for [from, to] in &route.groups[0].edges {
        let mut rows =
            outline_articles(outline).filter(|a| a.key != summary.key && a.source.symbol == *from);
        let (Some(parent), None) = (rows.next(), rows.next()) else {
            return Err(format!("调用节点 {from} 不唯一"));
        };
        if !cites_call(parent, from, &call_sites(&defs, from, to))
            || !outline_articles(outline).any(|a| {
                a.key != summary.key && a.source.symbol == *to && a.after.contains(&parent.key)
            })
        {
            return Err(format!("未保留调用证据或先修关系 {from} → {to}"));
        }
    }
    Ok(())
}

// Resolve only a unique shortest static path. Equal-length alternatives
// must not be decided by the order files happened to be indexed.
pub(super) fn bridge(
    nodes: &[Node],
    names: &BTreeMap<&str, Vec<usize>>,
    start: &str,
    end: &str,
) -> Option<Vec<[String; 2]>> {
    let index = |name: &str| match names.get(name)?.as_slice() {
        [i] => Some(*i),
        _ => None,
    };
    let (start, end) = (index(start)?, index(end)?);
    let mut queue = VecDeque::from([start]);
    let mut paths = BTreeMap::from([(start, (0usize, Some(start)))]);
    while let Some(i) = queue.pop_front() {
        let (depth, unique) = paths[&i];
        if i == end || depth >= MAX_SUPPORTING_SOURCES + 1 {
            continue;
        }
        let targets = nodes[i]
            .calls
            .iter()
            .filter_map(|(_, n)| index(n))
            .collect::<BTreeSet<_>>();
        for next in targets {
            if let Some((distance, parent)) = paths.get_mut(&next) {
                if *distance == depth + 1 {
                    *parent = None;
                }
            } else {
                paths.insert(next, (depth + 1, unique.map(|_| i)));
                queue.push_back(next);
            }
        }
    }
    let mut edges = Vec::new();
    let mut current = end;
    while current != start {
        let parent = paths.get(&current)?.1?;
        edges.push([nodes[parent].name.clone(), nodes[current].name.clone()]);
        current = parent;
    }
    edges.reverse();
    (!edges.is_empty()).then_some(edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_handoff_is_not_resolved_by_file_order() {
        let node = |name: &str, calls: &[&str]| Node {
            path: "src/lib.rs".into(),
            name: name.into(),
            start: 1,
            end: 2,
            calls: calls.iter().map(|n| (1, n.to_string())).collect(),
        };
        let mut nodes = vec![
            node("entry", &["a", "a"]),
            node("a", &["end"]),
            node("b", &["end"]),
            node("end", &[]),
        ];
        let mut names = BTreeMap::from([
            ("entry", vec![0]),
            ("a", vec![1]),
            ("b", vec![2]),
            ("end", vec![3]),
        ]);
        assert_eq!(bridge(&nodes, &names, "entry", "end").unwrap().len(), 2);
        nodes[0].calls.push((1, "b".into()));
        assert!(bridge(&nodes, &names, "entry", "end").is_none());
        names.insert("end", vec![3, 4]);
        assert!(bridge(&nodes, &names, "entry", "end").is_none());
    }
}
