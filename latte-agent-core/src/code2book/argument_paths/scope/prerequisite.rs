//! Reuse the pinned resolvers, without turning a matching name into a call edge.
use super::*;

pub(in crate::code2book) fn external_calls(
    cwd: &Path,
    revision: &str,
    caller: &Source,
    target: &Source,
) -> Option<(String, Vec<(usize, usize)>)> {
    let lang = graph_language(&caller.path).ok()?;
    if !matches!(lang, "c" | "rust") || graph_language(&target.path).ok()? != lang {
        return None;
    }
    let raw = source_text(cwd, revision, &caller.path).ok()?;
    let sites = symbols::index(lang, &raw).ok()?;
    let owner = defining_site(&sites, caller)?;
    let tree = symbols::parser_for(lang).ok()?.parse(&raw, None)?;
    let function = owner.syntax_node(&tree)?;
    if function.has_error() {
        return None;
    }
    let mut paths = Paths::new(cwd, revision);
    let mut modules = (lang == "rust")
        .then(|| rust::Modules::new(cwd, revision, &caller.path, &raw, sites.clone()));
    let mut ranges = Vec::new();
    for site in sites
        .iter()
        .filter(|s| {
            owner.contains_call(s)
                && s.name == target.symbol
                && !s.rust_receiver
                && caller.start <= s.start
                && s.end <= caller.end
        })
        .take(8)
    {
        let Some(node) = site.syntax_node(&tree) else {
            continue;
        };
        let Some(args) = node.child_by_field_name("arguments").and_then(children) else {
            continue;
        };
        if let Some(modules) = &mut modules {
            let mut signatures = BTreeMap::new();
            let Some((path, index)) =
                modules.target(&caller.path, owner, site, Some(&mut signatures))
            else {
                continue;
            };
            let Some(Signature::Fixed { parameters, .. }) = signatures.values().next() else {
                continue;
            };
            if path != target.path
                || defining_site(&index, target).is_none()
                || parameters.len() != args.len()
            {
                continue;
            }
        } else {
            // contains_call requires Kind::Call. Code Graph already classifies
            // shadowing variables and macros separately at each call site.
            if node
                .child_by_field_name("function")
                .is_none_or(|n| n.kind() != "identifier")
            {
                continue;
            }
            let Some((_, def)) = paths.cited_guard(&caller.path, site.start, target) else {
                continue;
            };
            if parameters(def).is_none_or(|p| p.len() != args.len()) {
                continue;
            }
        }
        ranges.push((site.start, site.end));
    }
    (!ranges.is_empty()).then_some((raw, ranges))
}
