//! A bounded operation starts at a forwarding entry and ends at the
//! dispatcher's returns. A function passed by address is separate evidence,
//! never an assertion that the callback ran.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Lesson {
    // Only during graph construction. Supplemental targets must not steal
    // ownership of calls from the lesson explaining the target itself.
    #[serde(skip)]
    jumps: Vec<(usize, usize)>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    diagnostics: BTreeSet<String>,
    chapter: String,
    key: String,
    source: Source,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    supporting_sources: Vec<Source>,
    stages: Vec<String>,
    after: Vec<String>,
    write_after: Vec<String>,
}

#[derive(Clone, Debug)]
struct Span {
    jumps: Vec<(usize, usize)>,
    start: usize,
    end: usize,
    branch: bool,
    returns: bool,
}

// Keep the entire statement, including predicate, both arms and result.
// Do not split oversized statements or select one preprocessor arm.
fn spans(n: &Node, raw: &str, forward: Option<&str>, limit: usize) -> Option<Vec<Span>> {
    let lang = graph_language(&n.path).ok()?;
    let tree = symbols::parser_for(lang).ok()?.parse(raw, None)?;
    let sites = symbols::index(lang, raw).ok()?;
    let site = sites.iter().find(|s| {
        s.kind == Kind::Definition && s.name == n.name && s.start == n.start && s.end == n.end
    })?;
    layout(site, &tree, lang, raw, forward, limit)
}

fn layout(
    site: &symbols::Site,
    tree: &tree_sitter::Tree,
    lang: &str,
    raw: &str,
    forward: Option<&str>,
    limit: usize,
) -> Option<Vec<Span>> {
    let body = site.syntax_node(tree)?.child_by_field_name("body")?;
    if body.has_error() {
        return None;
    }
    let mut cursor = body.walk();
    let mut out: Vec<Span> = Vec::new();
    let stmts: Vec<_> = body
        .named_children(&mut cursor)
        .filter(|s| !s.is_extra())
        .collect();
    if let Some(target) = forward {
        let [stmt] = stmts.as_slice() else {
            return None;
        };
        let expr = stmt.named_child(0)?;
        if stmt.kind() != "return_statement"
            || expr.kind() != "call_expression"
            || expr
                .child_by_field_name("function")?
                .utf8_text(raw.as_bytes())
                .ok()?
                != target
        {
            return None;
        }
    }
    for (index, stmt) in stmts.iter().enumerate() {
        let start = stmt.start_position().row + 1;
        let end = stmt.end_position().row + 1;
        if end - start >= limit || stmt.kind().starts_with("preproc") {
            return None;
        }
        let branch = matches!(
            stmt.kind(),
            "if_statement" | "if_expression" | "switch_statement"
        );
        let returns = stmt.kind() == "return_statement";
        // Keep the producer of a flag with the following guard if putting
        // it in the current window would strand the guard in the next one.
        let pair_end = stmts
            .get(index + 1)
            .filter(|next| {
                stmt.kind() == "expression_statement"
                    && next.kind() == "if_statement"
                    && next.end_position().row + 1 - start < MAX_EXCERPT
            })
            .map_or(end, |next| next.end_position().row + 1);
        if let Some(prev) = out.last_mut().filter(|s| pair_end - s.start < MAX_EXCERPT) {
            prev.end = end;
            prev.branch |= branch;
            prev.returns |= returns;
        } else {
            if out.last().is_some_and(|s| s.end >= start) {
                return None;
            }
            out.push(Span {
                jumps: Vec::new(),
                start,
                end,
                branch,
                returns,
            });
        }
    }
    let first = out.first_mut()?;
    if first.end - site.start < limit {
        first.start = site.start;
    }
    let last = out.last_mut()?;
    if site.end - last.start < limit {
        last.end = site.end;
    }
    if lang == "c" {
        attach_jump_ranges(&stmts, raw, &mut out);
    }
    Some(out)
}

// Only direct gotos to top-level labels in this definition. Stop at the next
// label and require a complete local exit inside a single evidence window.
fn attach_jump_ranges(stmts: &[tree_sitter::Node<'_>], raw: &str, spans: &mut [Span]) {
    let label = |node: tree_sitter::Node<'_>| {
        node.child_by_field_name("label")?
            .utf8_text(raw.as_bytes())
            .ok()
    };
    let mut exits = BTreeMap::new();
    for (index, stmt) in stmts.iter().enumerate() {
        if stmt.kind() != "labeled_statement" {
            continue;
        }
        let Some(name) = label(*stmt) else { continue };
        let start = stmt.start_position().row + 1;
        // In the C grammar the first statement belongs to the label.
        // In particular, "fail: return -1;" has no following sibling.
        let first = stmt
            .named_children(&mut stmt.walk())
            .find(|child| !child.is_extra() && child.kind() != "statement_identifier");
        for exit in first.into_iter().chain(stmts[index + 1..].iter().copied()) {
            let end = exit.end_position().row + 1;
            if end - start >= MAX_EXCERPT
                || matches!(exit.kind(), "labeled_statement" | "goto_statement")
            {
                break;
            }
            if exit.kind() == "return_statement" {
                exits.insert(name, (start, end));
                break;
            }
        }
    }
    if exits.is_empty() {
        return;
    }
    let mut stack = stmts.to_vec();
    while let Some(node) = stack.pop() {
        if node.kind() == "goto_statement" {
            let Some(&(start, end)) = label(node).and_then(|name| exits.get(name)) else {
                continue;
            };
            let line = node.start_position().row + 1;
            if let Some(span) = spans.iter_mut().find(|s| (s.start..=s.end).contains(&line)) {
                if (end < span.start || start > span.end) && !span.jumps.contains(&(start, end)) {
                    span.jumps.push((start, end));
                }
            }
        } else if node.kind() != "function_definition" {
            stack.extend(node.named_children(&mut node.walk()));
        }
    }
}

pub(super) fn plan(
    entry: &Node,
    dispatch: &Node,
    callback: Option<&Node>,
    sources: &mut index::Sources<'_>,
) -> Option<Vec<Lesson>> {
    if entry.name == dispatch.name || !inference::production(&dispatch.path) {
        return None;
    }
    let one = spans(
        entry,
        sources.get(&entry.path)?,
        Some(&dispatch.name),
        MAX_EXCERPT,
    )?;
    let [wrapper] = one.as_slice() else {
        return None;
    };
    if !wrapper.returns || wrapper.branch {
        return None;
    }
    let body = spans(dispatch, sources.get(&dispatch.path)?, None, MAX_EXCERPT)?;
    if !body.iter().any(|s| s.branch) || !body.last()?.returns {
        return None;
    }
    let mut lessons = Vec::<Lesson>::new();
    let mut append = |chapter: &str, n: &Node, span: &Span, stages: Vec<String>| {
        let after: Vec<_> = lessons.last().map(|l| l.key.clone()).into_iter().collect();
        let write_after = if span.returns || span.branch || lessons.len() == 1 {
            after.clone()
        } else {
            vec![]
        };
        lessons.push(Lesson {
            diagnostics: BTreeSet::new(),
            jumps: span.jumps.clone(),
            supporting_sources: vec![],
            chapter: chapter.into(),
            key: format!("lesson-{}", lessons.len() + 1),
            stages,
            after,
            write_after,
            source: Source {
                path: n.path.clone(),
                symbol: n.name.clone(),
                start: span.start,
                end: span.end,
                definition: Some(Definition {
                    start: n.start,
                    end: n.end,
                }),
            },
        });
    };
    append("ch-1", entry, wrapper, vec!["entry".into()]);
    for span in &body {
        let mut stages = vec![if span.branch { "branch" } else { "state" }.into()];
        if span.returns {
            stages.push("result".into());
        }
        append("ch-1", dispatch, span, stages);
    }
    if let Some(target) = callback {
        if target.name == entry.name || target.name == dispatch.name {
            return None;
        }
        let implementation = spans(target, sources.get(&target.path)?, None, MAX_EXCERPT)?;
        for span in &implementation {
            let mut stages = vec!["state".into()];
            if span.returns {
                stages.push("result".into());
            }
            append("ch-2", target, span, stages);
        }
    }
    if lessons.len() > 12
        || !lessons
            .iter()
            .any(|l| l.stages.iter().any(|s| s == "state"))
    {
        return None;
    }
    // A single forwarding statement can be preceded by a long declaration
    // and documentation. Prove the whole entry, not just its return line.
    let first = &mut lessons[0];
    let mut line = entry.start;
    while line < first.source.start {
        if first.supporting_sources.len() == MAX_SUPPORTING_SOURCES {
            return None;
        }
        let end = (line + MAX_EXCERPT - 1).min(first.source.start - 1);
        first.supporting_sources.push(Source {
            start: line,
            end,
            ..first.source.clone()
        });
        line = end + 1;
    }
    Some(lessons)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Deferred {
    pub(super) caller: String,
    pub(super) line: usize,
    pub(super) callee: String,
    pub(super) reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forwarded: Option<Forwarded>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Forwarded {
    via: Vec<Source>,
    target: String,
}

impl Deferred {
    // Keep caller, line and callee as a real edge even when a lesson
    // further down this path is the unit of scheduling.
    fn target(&self) -> &str {
        self.forwarded.as_ref().map_or(&self.callee, |p| &p.target)
    }
}

/// A definition to inspect in a later batch, not an accepted lesson.
/// Locations are relative to the containing survey/book revision.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Pending {
    pub(super) path: String,
    pub(super) symbol: String,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) callers: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) state_only: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    via: Vec<Source>,
}

fn owners(route: &Route) -> impl Iterator<Item = &Lesson> {
    route.ancestors.iter().chain(&route.operation)
}

pub(super) fn advance(
    route: &mut Route,
    id: String,
    book: Book,
    number: usize,
) -> Result<(), String> {
    let scope = book.source_scope.ok_or("缺少上卷范围")?;
    if scope.volume != route.volume
        || scope.forwarded != route.forwarded
        || scope.scanned_files != route.scanned
        || route.skipped_files != 0
        || scope.pending_definitions != route.pending_definitions
        || scope.planned_symbols
            != route
                .operation
                .iter()
                .map(|l| l.source.symbol.clone())
                .collect()
    {
        return Err(format!("大纲 {id} 的源码范围或待展开队列无法重现"));
    }
    validate_lessons(&route.operation, &book.outline)?;
    roll_volume(route, id, number);
    Ok(())
}

fn roll_volume(route: &mut Route, id: String, number: usize) {
    let skip = usize::from(route.volume.is_some());
    for mut lesson in route.operation.drain(..).skip(skip) {
        lesson.key = format!("{id}/{}", lesson.key);
        route.ancestors.push(lesson);
    }
    // Older policies discarded non-branching targets. Revisit only
    // replayed edges, never an edge supplied by the saved model output.
    if !route
        .frontier_policy
        .is_some_and(FrontierPolicy::includes_stores)
    {
        route.legacy_calls.extend(
            route
                .deferred_calls
                .iter()
                .filter(|d| d.reason == "non_branching")
                .cloned(),
        );
    }
    if !route
        .frontier_policy
        .is_some_and(FrontierPolicy::follows_calls)
    {
        route.layouts.legacy.extend(
            route
                .deferred_calls
                .iter()
                .filter(|d| d.reason == "non_branching")
                .cloned(),
        );
    }
    route.forwarded.clear();
    route.deferred_calls.retain(|d| {
        route
            .pending_definitions
            .iter()
            .any(|p| p.symbol == d.target())
    });
    route.pending_definitions.clear();
    route.followup_start = None;
    route.later_starts.clear();
    route.frontier_stop = None;
    route.volume = Some(Volume {
        parent: id,
        number,
        links: BTreeMap::new(),
    });
}

mod preview;
pub(super) use preview::{Preview, preview};

fn pending(route: &Route, nodes: &[Node], by_name: &BTreeMap<&str, Vec<usize>>) -> Vec<Pending> {
    let mut targets = BTreeMap::new();
    for call in &route.deferred_calls {
        // A deeper call may have been deferred before a shallower path
        // admitted the same definition in the current pass.
        if !matches!(call.reason.as_str(), "budget" | "depth")
            || owners(route).any(|l| l.source.symbol == call.target())
        {
            continue;
        }
        let Some(&[index]) = by_name.get(call.target()).map(Vec::as_slice) else {
            continue;
        };
        let node = &nodes[index];
        let Some((order, owner)) = owners(route)
            .enumerate()
            .find(|(_, lesson)| lesson.owns(&call.caller, call.line))
        else {
            continue;
        };
        let (first, target) = targets.entry(index).or_insert_with(|| {
            (
                order,
                Pending {
                    path: node.path.clone(),
                    symbol: node.name.clone(),
                    start: node.start,
                    end: node.end,
                    callers: vec![],
                    via: call
                        .forwarded
                        .as_ref()
                        .map(|p| p.via.clone())
                        .unwrap_or_default(),
                    state_only: route
                        .frontier_policy
                        .is_some_and(FrontierPolicy::includes_stores)
                        && route.layouts.stores.contains_key(&index),
                },
            )
        });
        *first = (*first).min(order);
        if !target.callers.contains(&owner.key) {
            target.callers.push(owner.key.clone());
        }
    }
    let mut queue: Vec<_> = targets.into_values().collect();
    queue.sort_by_key(|(order, _)| *order);
    queue.into_iter().map(|(_, target)| target).collect()
}

impl Lesson {
    pub(super) fn has_result(&self) -> bool {
        self.stages.iter().any(|s| s == "result")
    }

    fn owns(&self, caller: &str, line: usize) -> bool {
        self.source.symbol == caller && (self.source.start..=self.source.end).contains(&line)
            || self.source.symbol == caller
                && self.supporting_sources.iter().any(|s| {
                    s.symbol == caller
                        && s.start == self.source.end + 1
                        && (s.start..=s.end).contains(&line)
                })
    }
}

const MAX_DEPTH: usize = 2;
const MAX_LESSONS: usize = 18;
const MAX_PROBES: usize = 12;

// Shared across waves. A rejected body cannot fit later as capacity shrinks.
#[derive(Default)]
struct Frontier {
    inspected: BTreeSet<usize>,
    rejected: BTreeMap<usize, &'static str>,
    // Per pinned survey. Never reuse sites across revisions.
    values: BTreeMap<String, ValueSites>,
}

const MAX_FRONTIER_PROBES: usize = 2 * MAX_PROBES;
const SHORT_BODY_LINES: usize = 8;

fn append_definition(
    route: &mut Route,
    child: &Node,
    chapter: usize,
    mut dependencies: Vec<String>,
    body: Vec<Span>,
) {
    for span in body {
        let key = format!("lesson-{}", route.operation.len() + 1);
        let mut stages = vec![if span.branch { "branch" } else { "state" }.into()];
        if span.returns {
            stages.push("result".into());
        }
        let source = Source {
            path: child.path.clone(),
            symbol: child.name.clone(),
            start: span.start,
            end: span.end.min(span.start + MAX_EXCERPT - 1),
            definition: Some(Definition {
                start: child.start,
                end: child.end,
            }),
        };
        // A long statement is one atomic lesson with contiguous windows.
        let supporting_sources = if source.end < span.end {
            vec![Source {
                start: source.end + 1,
                end: span.end,
                ..source.clone()
            }]
        } else {
            vec![]
        };
        route.operation.push(Lesson {
            diagnostics: BTreeSet::new(),
            jumps: span.jumps,
            chapter: format!("ch-{chapter}"),
            key: key.clone(),
            source,
            supporting_sources,
            stages,
            after: dependencies.clone(),
            write_after: std::mem::take(&mut dependencies),
        });
        dependencies = vec![key];
    }
}

// Rank calls by how their result is used. A frequently called logging
// helper must not displace a value that actually drives control flow.
#[derive(Default)]
struct ValueSites {
    used: BTreeSet<(usize, String)>,
    results: BTreeSet<(usize, String)>,
}

fn value_calls(
    frontier: &mut Frontier,
    route: &Route,
    sources: &mut index::Sources<'_>,
) -> BTreeMap<String, bool> {
    let mut used = BTreeMap::new();
    for call in &route.deferred_calls {
        if !matches!(call.reason.as_str(), "budget" | "depth") {
            continue;
        }
        let Some(owner) = owners(route).find(|l| l.owns(&call.caller, call.line)) else {
            continue;
        };
        let path = &owner.source.path;
        let sites = frontier
            .values
            .entry(path.clone())
            .or_insert_with(|| value_sites(path, sources).unwrap_or_default());
        let key = (call.line, call.callee.clone());
        if sites.used.contains(&key) {
            let result = sites.results.contains(&key);
            *used.entry(call.target().to_owned()).or_insert(false) |= result;
        }
    }
    used
}

fn value_sites(path: &str, sources: &mut index::Sources<'_>) -> Option<ValueSites> {
    let raw = sources.get(path)?;
    let lang = graph_language(path).ok()?;
    let tree = symbols::parser_for(lang).ok()?.parse(raw, None)?;
    let sites = symbols::index(lang, raw).ok()?;
    let outputs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition)
        .filter_map(|s| s.syntax_node(&tree))
        .flat_map(|function| result_sites(function, raw))
        .collect::<BTreeSet<_>>();
    let mut used = ValueSites::default();
    for site in sites.iter().filter(|s| s.kind == Kind::Call) {
        let Some(call) = site.syntax_node(&tree) else {
            continue;
        };
        let mut cursor = call.parent();
        while let Some(node) = cursor {
            match node.kind() {
                "assignment_expression"
                | "init_declarator"
                | "return_statement"
                | "if_statement"
                | "switch_statement"
                | "conditional_expression" => {
                    let key = (site.start, site.name.clone());
                    if outputs.contains(&call.start_byte()) {
                        used.results.insert(key.clone());
                    }
                    used.used.insert(key);
                    break;
                }
                "expression_statement" | "compound_statement" | "function_definition" => break,
                _ => cursor = node.parent(),
            }
        }
    }
    Some(used)
}

// Rank direct uses of a result before setup helpers. This is a syntactic
// hint, not proof of data flow. Walk each function once in reverse source
// order so repeated alternative assignments can share one output site.
fn result_sites(function: tree_sitter::Node<'_>, raw: &str) -> BTreeSet<usize> {
    let mut result = BTreeSet::new();
    let mut outputs = BTreeSet::new();
    let mut stack = vec![function];
    while let Some(node) = stack.pop() {
        let field = |key| node.child_by_field_name(key);
        let mut cursor = node.walk();
        match node.kind() {
            "function_definition" if node != function => continue,
            "return_statement" => {
                if let Some(value) = node.named_children(&mut cursor).find(|n| !n.is_extra()) {
                    match value.kind() {
                        "call_expression" => {
                            result.insert(value.start_byte());
                        }
                        "identifier" => {
                            outputs.insert(&raw[value.byte_range()]);
                        }
                        _ => {}
                    }
                }
            }
            "assignment_expression" | "init_declarator" => {
                let (left, right) = if node.kind() == "assignment_expression" {
                    (field("left"), field("right"))
                } else {
                    (field("declarator"), field("value"))
                };
                if let (Some(mut lhs), Some(rhs)) = (left, right) {
                    while lhs.kind() == "pointer_declarator" {
                        let Some(inner) = lhs.child_by_field_name("declarator") else {
                            break;
                        };
                        lhs = inner;
                    }
                    let store = lhs.kind() == "pointer_expression";
                    if store && rhs.kind() == "identifier" {
                        outputs.insert(&raw[rhs.byte_range()]);
                    }
                    if rhs.kind() == "call_expression"
                        && (store
                            || (lhs.kind() == "identifier"
                                && outputs.contains(&raw[lhs.byte_range()])))
                    {
                        result.insert(rhs.start_byte());
                    }
                }
            }
            _ => {}
        }
        stack.extend(node.named_children(&mut cursor));
    }
    result
}

// A survey is pinned to one revision and one node table. Parse each
// candidate file once across all waves and volumes. Cache layouts only for
// unique definitions that could fit alongside a continuation's entry.
#[derive(Default, Debug)]
pub(super) struct Layouts {
    files: BTreeSet<String>,
    stores: BTreeMap<usize, Vec<Span>>,
    forwards: BTreeMap<usize, String>,
    legacy: Vec<Deferred>,
    bodies: BTreeMap<usize, Result<Vec<Span>, &'static str>>,
}

impl Layouts {
    fn index_file(
        &mut self,
        path: &str,
        raw: &str,
        by_name: &BTreeMap<&str, Vec<usize>>,
    ) -> Result<(), String> {
        let lang = graph_language(path)?;
        let sites = symbols::index(lang, raw)?;
        let tree = symbols::parser_for(lang)?
            .parse(raw, None)
            .ok_or("无法解析候选源码")?;
        for site in sites.iter().filter(|s| s.kind == Kind::Definition) {
            let Some(&[id]) = by_name.get(site.name.as_str()).map(Vec::as_slice) else {
                continue;
            };
            let body = match layout(site, &tree, lang, raw, None, 2 * MAX_EXCERPT) {
                None => Err("unsupported_body"),
                Some(body) if !body.iter().any(|span| span.branch) => {
                    if lang == "c"
                        && body.len() < MAX_BOOK_ARTICLES
                        && site
                            .syntax_node(&tree)
                            .is_some_and(|f| argument_paths::stores_through_parameter(f, raw))
                    {
                        self.stores.insert(id, body);
                    }
                    if lang == "c" && site.end - site.start < MAX_EXCERPT {
                        if let Some(name) =
                            site.syntax_node(&tree).and_then(|f| direct_forward(f, raw))
                        {
                            self.forwards.insert(id, name.to_owned());
                        }
                    }
                    Err("non_branching")
                }
                Some(body) if body.len() >= MAX_BOOK_ARTICLES => Err("exceeds_volume"),
                Some(body) => Ok(body),
            };
            self.bodies.insert(id, body);
        }
        Ok(())
    }
}

// A single direct call, with or without a returned value. Checking
// the call index separately excludes nested calls in the arguments.
fn direct_forward<'a>(function: tree_sitter::Node<'_>, raw: &'a str) -> Option<&'a str> {
    let body = function.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut stmts = body.named_children(&mut cursor).filter(|s| !s.is_extra());
    let stmt = stmts.next()?;
    if stmts.next().is_some() || !matches!(stmt.kind(), "return_statement" | "expression_statement")
    {
        return None;
    }
    let expr = stmt.named_child(0)?;
    if expr.kind() != "call_expression" {
        return None;
    }
    let name = expr.child_by_field_name("function")?;
    if name.kind() != "identifier" {
        return None;
    }
    // A computed argument can hide a write, a conditional or a nested
    // macro call. Treat only simple forwarding and literal policy flags
    // as transparent; the symbol index must also have one direct call.
    let args = expr.child_by_field_name("arguments")?;
    if args.named_children(&mut args.walk()).any(|arg| {
        !arg.is_extra()
            && !matches!(
                arg.kind(),
                "identifier" | "number_literal" | "char_literal" | "true" | "false" | "null"
            )
    }) {
        return None;
    }
    Some(&raw[name.byte_range()])
}

impl Layouts {
    fn ensure(
        &mut self,
        path: &str,
        by_name: &BTreeMap<&str, Vec<usize>>,
        sources: &mut index::Sources<'_>,
    ) -> Result<(), String> {
        if self.files.insert(path.to_owned()) {
            let raw = sources
                .read(path)
                .map_err(|why| format!("读取候选源码 {path} 失败，{why}"))?;
            self.index_file(path, raw, by_name)?;
        }
        Ok(())
    }

    fn trace(
        &mut self,
        first: &str,
        nodes: &[Node],
        by_name: &BTreeMap<&str, Vec<usize>>,
        sources: &mut index::Sources<'_>,
    ) -> Result<Option<Forwarded>, String> {
        let mut via = Vec::new();
        let mut seen = BTreeSet::new();
        let mut next = first;
        while let Some(&[id]) = by_name.get(next).map(Vec::as_slice) {
            let n = &nodes[id];
            if !seen.insert(id)
                || !inference::production(&n.path)
                || graph_language(&n.path)? != "c"
            {
                break;
            }
            self.ensure(&n.path, by_name, sources)?;
            if self.stores.contains_key(&id) || self.bodies.get(&id).is_some_and(Result::is_ok) {
                return Ok((!via.is_empty()).then(|| Forwarded {
                    via,
                    target: n.name.clone(),
                }));
            }
            // Reserve a window for the terminal definition's continuation.
            if via.len() >= MAX_SUPPORTING_SOURCES - 1 {
                break;
            }
            let [(_, callee)] = n.calls.as_slice() else {
                break;
            };
            if self.forwards.get(&id) != Some(callee) {
                break;
            }
            via.push(Source {
                path: n.path.clone(),
                symbol: n.name.clone(),
                start: n.start,
                end: n.end,
                definition: Some(Definition {
                    start: n.start,
                    end: n.end,
                }),
            });
            next = callee;
        }
        Ok(None)
    }
}

fn follow_paths(
    route: &mut Route,
    nodes: &[Node],
    by_name: &BTreeMap<&str, Vec<usize>>,
    sources: &mut index::Sources<'_>,
) -> Result<(), String> {
    let mut reserved: BTreeSet<_> = owners(route).map(|l| l.source.symbol.clone()).collect();
    reserved.extend(
        route
            .deferred_calls
            .iter()
            .filter(|d| matches!(d.reason.as_str(), "budget" | "depth"))
            .map(|d| d.target().to_owned()),
    );
    let current = route.deferred_calls.len();
    route.deferred_calls.append(&mut route.layouts.legacy);
    for i in 0..route.deferred_calls.len() {
        let call = &route.deferred_calls[i];
        if call.reason != "non_branching" || !owners(route).any(|l| l.owns(&call.caller, call.line))
        {
            continue;
        }
        let Some(path) = route.layouts.trace(&call.callee, nodes, by_name, sources)? else {
            continue;
        };
        if !reserved.insert(path.target.clone()) {
            continue;
        }
        let call = &mut route.deferred_calls[i];
        call.forwarded = Some(path);
        call.reason = "depth".into();
    }
    let recovered = route.deferred_calls.split_off(current);
    route
        .deferred_calls
        .extend(recovered.into_iter().filter(|d| d.forwarded.is_some()));
    Ok(())
}

fn classify(
    route: &mut Route,
    nodes: &[Node],
    by_name: &BTreeMap<&str, Vec<usize>>,
    sources: &mut index::Sources<'_>,
) -> Result<(), String> {
    let include_stores = route
        .frontier_policy
        .is_some_and(FrontierPolicy::includes_stores);
    let current = route.deferred_calls.len();
    if include_stores {
        route.deferred_calls.append(&mut route.legacy_calls);
    }
    for call in &mut route.deferred_calls {
        if !matches!(call.reason.as_str(), "budget" | "depth")
            && !(include_stores && call.reason == "non_branching")
        {
            continue;
        }
        let Some(&[id]) = by_name.get(call.target()).map(Vec::as_slice) else {
            continue;
        };
        let path = &nodes[id].path;
        route.layouts.ensure(path, by_name, sources)?;
        match route.layouts.bodies.get(&id) {
            Some(Ok(_)) => {}
            Some(Err(_)) if include_stores && route.layouts.stores.contains_key(&id) => {
                if call.reason == "non_branching" {
                    call.reason = "depth".into();
                }
            }
            Some(Err(reason)) => call.reason = (*reason).into(),
            None => return Err(format!("无法重现 {} 的唯一源码定义", call.callee)),
        }
    }
    if route.deferred_calls.len() > current {
        let recovered = route.deferred_calls.split_off(current);
        let covered: BTreeSet<_> = owners(route).map(|l| l.source.symbol.clone()).collect();
        let mut seen: BTreeSet<_> = route
            .deferred_calls
            .iter()
            .map(|d| (d.caller.clone(), d.callee.clone()))
            .collect();
        route
            .deferred_calls
            .extend(recovered.into_iter().filter(|d| {
                d.reason == "depth"
                    && !covered.contains(&d.callee)
                    && seen.insert((d.caller.clone(), d.callee.clone()))
            }));
    }
    if route.skipped_files == 0
        && route
            .frontier_policy
            .is_some_and(FrontierPolicy::follows_calls)
    {
        follow_paths(route, nodes, by_name, sources)?;
    }
    Ok(())
}

// Freeze the frontier before admitting children. Every candidate must still
// identify the same unique definition and retain its original call owners.
// Only whole functions consume slots, so a large candidate cannot strand a
// partial chapter or starve a later small candidate.
fn schedule_followup(
    frontier: &mut Frontier,
    route: &mut Route,
    nodes: &[Node],
    by_name: &BTreeMap<&str, Vec<usize>>,
    sources: &mut index::Sources<'_>,
    connections: &mut BTreeSet<[String; 2]>,
    chapter: &mut usize,
) -> Vec<usize> {
    let start = route.operation.len();
    let mut admitted = Vec::new();
    if start >= MAX_BOOK_ARTICLES || frontier.inspected.len() >= MAX_FRONTIER_PROBES {
        return admitted;
    }
    let mut queue = pending(route, nodes, by_name);
    if queue.is_empty() {
        return Vec::new();
    }
    let used = value_calls(frontier, route, sources);
    let result_policy = matches!(route.frontier_policy, Some(FrontierPolicy::ResultPaths));
    queue.sort_by_key(|target| {
        let local =
            owners(route).any(|l| target.callers.contains(&l.key) && l.source.path == target.path);
        let result = used.get(&target.symbol) == Some(&true);
        (
            // Preserve the saved admission order when replaying old volumes.
            result_policy && !result,
            if start == 0 {
                target.state_only
            } else {
                !target.state_only
            },
            !used.contains_key(&target.symbol),
            !local,
            // Short adapters can already be cited at their call site.
            target.end - target.start < SHORT_BODY_LINES,
            std::cmp::Reverse(target.callers.len()),
        )
    });
    for candidate in queue {
        let anchor = route.volume.is_some() && route.operation.is_empty();
        if anchor && candidate.state_only {
            continue;
        }
        let remaining = MAX_BOOK_ARTICLES - route.operation.len() - usize::from(anchor);
        // Close a wave at a function boundary. A single large function
        // may span several experiment batches, but never two waves.
        if remaining == 0
            || route.operation.len() - start >= records::BATCH
            || frontier.inspected.len() >= MAX_FRONTIER_PROBES
        {
            break;
        }
        let Some(&[j]) = by_name.get(candidate.symbol.as_str()).map(Vec::as_slice) else {
            continue;
        };
        let node = &nodes[j];
        if node.path != candidate.path
            || node.start != candidate.start
            || node.end != candidate.end
            || !frontier.inspected.insert(j)
        {
            continue;
        }
        let result = if candidate.state_only {
            route.layouts.stores.get(&j).cloned()
        } else if route.frontier_policy.is_some() {
            route
                .layouts
                .bodies
                .get(&j)
                .and_then(|body| body.as_ref().ok())
                .cloned()
        } else {
            sources
                .get(&node.path)
                .and_then(|raw| spans(node, raw, None, 2 * MAX_EXCERPT))
        };
        let body = match result {
            Some(body)
                if (candidate.state_only || body.iter().any(|s| s.branch))
                    && body.len() <= remaining =>
            {
                body
            }
            other => {
                let reason = match other {
                    None => "unsupported_body",
                    Some(body) if !candidate.state_only && !body.iter().any(|s| s.branch) => {
                        "non_branching"
                    }
                    _ => "budget",
                };
                frontier.rejected.insert(j, reason);
                for call in &mut route.deferred_calls {
                    if call.target() == candidate.symbol
                        && matches!(call.reason.as_str(), "budget" | "depth")
                    {
                        call.reason = reason.into();
                    }
                }
                continue;
            }
        };
        for call in &route.deferred_calls {
            if call.target() == candidate.symbol {
                connections.insert([call.caller.clone(), call.callee.clone()]);
                if let Some(path) = &call.forwarded {
                    for (from, to) in path.via.iter().zip(
                        path.via
                            .iter()
                            .skip(1)
                            .map(|s| &s.symbol)
                            .chain([&path.target]),
                    ) {
                        connections.insert([from.symbol.clone(), to.clone()]);
                    }
                }
            }
        }
        let (external, mut local): (Vec<_>, Vec<_>) =
            candidate.callers.into_iter().partition(|k| k.contains('/'));
        if anchor {
            let Some(owner) = route.ancestors.iter().find(|l| external.contains(&l.key)) else {
                continue;
            };
            *chapter += 1;
            route.operation.push(Lesson {
                jumps: vec![],
                diagnostics: BTreeSet::new(),
                chapter: "ch-1".into(),
                key: "lesson-1".into(),
                source: owner.source.clone(),
                supporting_sources: owner.supporting_sources.clone(),
                stages: vec!["entry".into(), "state".into()],
                after: vec![],
                write_after: vec![],
            });
            local.push("lesson-1".into());
        }
        if let Some(volume) = &mut route.volume {
            if !external.is_empty() {
                volume
                    .links
                    .insert(format!("lesson-{}", route.operation.len() + 1), external);
            }
        }
        *chapter += 1;
        let first = route.operation.len();
        append_definition(route, node, *chapter, local, body);
        if !candidate.via.is_empty() {
            let lesson = &mut route.operation[first];
            lesson
                .supporting_sources
                .extend(candidate.via.iter().cloned());
            route.forwarded.insert(lesson.key.clone(), candidate.via);
        }
        admitted.push(j);
    }
    if start > 0 && !admitted.is_empty() {
        if route.followup_start.is_none() {
            route.followup_start = Some(start);
        } else {
            route.later_starts.push(start);
        }
    }
    admitted
}

// Follow the implementation behind the supplied callback first, then the
// dispatcher. A graph edge is evidence of a call site, not runtime execution.
pub(super) fn expand(
    route: &mut Route,
    nodes: &[Node],
    by_name: &BTreeMap<&str, Vec<usize>>,
    sources: &mut index::Sources<'_>,
    connections: &mut BTreeSet<[String; 2]>,
) -> Result<Vec<usize>, String> {
    let mut pinned = Vec::new();
    for lesson in &route.operation {
        if let Some(&[i]) = by_name
            .get(lesson.source.symbol.as_str())
            .map(Vec::as_slice)
        {
            if !pinned.contains(&i) {
                pinned.push(i);
            }
        }
    }
    let mut stack: Vec<_> = pinned.iter().skip(1).map(|&i| (i, 0)).collect();
    let mut chapter = route
        .operation
        .iter()
        .map(|l| &l.chapter)
        .collect::<BTreeSet<_>>()
        .len();
    let mut probes = 0;
    let mut frontier = Frontier::default();
    loop {
        if stack.is_empty() {
            // Even the last, full wave must publish a usable next queue.
            if route.frontier_policy.is_some() {
                classify(route, nodes, by_name, sources)?;
            }
            let added = schedule_followup(
                &mut frontier,
                route,
                nodes,
                by_name,
                sources,
                connections,
                &mut chapter,
            );
            // Each successful wave consumes at least one edition slot.
            // Inspect even the last wave so its children remain visible.
            stack.extend(added.iter().rev().map(|&i| (i, MAX_DEPTH)));
            pinned.extend(added);
        }
        let Some((i, depth)) = stack.pop() else { break };
        let caller = &nodes[i];
        let mut calls = Vec::new();
        let mut unique = BTreeSet::new();
        for (line, name) in &caller.calls {
            if !unique.insert(name) {
                continue;
            }
            let defer = |reason: &str| Deferred {
                caller: caller.name.clone(),
                line: *line,
                callee: name.clone(),
                reason: reason.into(),
                forwarded: None,
            };
            let Some(&[j]) = by_name.get(name.as_str()).map(Vec::as_slice) else {
                route.deferred_calls.push(defer("unresolved_or_ambiguous"));
                continue;
            };
            if pinned.contains(&j)
                || route
                    .ancestors
                    .iter()
                    .any(|l| l.source.symbol == nodes[j].name)
            {
                continue;
            }
            if nodes[j].path != caller.path {
                // A unique name in a partial cross-file index is insufficient.
                if route.skipped_files != 0 {
                    route.deferred_calls.push(defer("partial_index"));
                    continue;
                }
                if !inference::production(&nodes[j].path)
                    || graph_language(&nodes[j].path).ok() != graph_language(&caller.path).ok()
                {
                    route.deferred_calls.push(defer("outside_source_scope"));
                    continue;
                }
            }
            calls.push((j, defer));
        }
        // Prefer substantial local implementations over tiny setup helpers.
        calls.sort_by_key(|(j, _)| {
            (
                nodes[*j].path != caller.path,
                std::cmp::Reverse(nodes[*j].end - nodes[*j].start),
            )
        });
        let mut children = Vec::new();
        for (j, defer) in calls {
            let child = &nodes[j];
            // New callers must inherit an earlier rejection, even on the
            // last wave where no further probes are available.
            if let Some(&reason) = frontier.rejected.get(&j) {
                route.deferred_calls.push(defer(reason));
                continue;
            }
            if depth >= MAX_DEPTH {
                route.deferred_calls.push(defer("depth"));
                continue;
            }
            if probes >= MAX_PROBES || route.operation.len() >= MAX_LESSONS {
                route.deferred_calls.push(defer("budget"));
                continue;
            }
            probes += 1;
            let spans = sources
                .get(&child.path)
                .and_then(|raw| spans(child, raw, None, 2 * MAX_EXCERPT));
            let reason = match &spans {
                None => Some("unsupported_body"),
                Some(body) if !body.iter().any(|s| s.branch) => Some("non_branching"),
                Some(body) if body.len() + route.operation.len() > MAX_LESSONS => Some("budget"),
                _ => None,
            };
            if let Some(reason) = reason {
                frontier.rejected.insert(j, reason);
                route.deferred_calls.push(defer(reason));
                continue;
            }
            let call = defer("");
            let Some(owner) = route
                .operation
                .iter()
                .find(|l| l.owns(&caller.name, call.line))
            else {
                route.deferred_calls.push(defer("missing_call_site"));
                continue;
            };
            let dependencies = vec![owner.key.clone()];
            chapter += 1;
            append_definition(route, child, chapter, dependencies, spans.unwrap());
            connections.insert([caller.name.clone(), child.name.clone()]);
            pinned.push(j);
            children.push((j, depth + 1));
        }
        stack.extend(children.into_iter().rev());
    }
    route.deferred_calls.retain(|d| {
        !route
            .operation
            .iter()
            .any(|l| l.source.symbol == d.target())
    });
    route.pending_definitions = pending(route, nodes, by_name);
    route.frontier_stop = if route.pending_definitions.is_empty() {
        None
    } else if route.operation.len() >= MAX_BOOK_ARTICLES {
        Some(FrontierStop::EditionFull)
    } else if frontier.inspected.len() >= MAX_FRONTIER_PROBES {
        Some(FrontierStop::ProbeLimit)
    } else {
        Some(FrontierStop::NoWholeFunctionFits)
    };
    for lesson in &mut route.operation {
        let available = MAX_SUPPORTING_SOURCES.saturating_sub(lesson.supporting_sources.len());
        lesson.jumps.sort_unstable();
        for (start, end) in lesson.jumps.drain(..).take(available) {
            lesson.supporting_sources.push(Source {
                start,
                end,
                ..lesson.source.clone()
            });
        }
    }
    if route.volume.is_some() {
        if let Some(entry) = route.operation.first() {
            pinned.insert(0, by_name[entry.source.symbol.as_str()][0]);
        }
    }
    if route.skipped_files == 0 {
        for source in route.forwarded.values().flatten() {
            let j = by_name[source.symbol.as_str()][0];
            if !pinned.contains(&j) {
                pinned.push(j);
            }
        }
        attach_forwarders(route, nodes, by_name, sources, &mut pinned);
    }
    for lesson in &mut route.operation {
        for source in std::iter::once(&lesson.source).chain(&lesson.supporting_sources) {
            if let Some(raw) = sources.get(&source.path) {
                for line in raw.lines().take(source.end).skip(source.start - 1) {
                    lesson.diagnostics.extend(quoted_diagnostics(line));
                }
            }
        }
    }
    Ok(pinned)
}

// Only the quoted display form of a newline-terminated diagnostic may be
// matched later. Never infer a new prefix from the model's own prose.
fn quoted_diagnostics(line: &str) -> impl Iterator<Item = String> + '_ {
    static LOG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#""(<[a-zA-Z][a-zA-Z0-9-]*>: [^"<>\r\n\\]{1,240})\\n""#).unwrap()
    });
    LOG.captures_iter(line).map(|c| format!("\"{}\"", &c[1]))
}

pub(in crate::code2book) fn diagnostics<'a>(
    survey: &'a Survey,
    key: &str,
) -> Option<&'a BTreeSet<String>> {
    active(survey)
        .iter()
        .find(|l| l.key == key)
        .map(|l| &l.diagnostics)
}

// Tiny forwarding bodies often select a policy via a literal argument.
// Include the actual call expression without allocating another lesson.
// Do this last so supplemental citations never change graph ownership.
fn attach_forwarders(
    route: &mut Route,
    nodes: &[Node],
    by_name: &BTreeMap<&str, Vec<usize>>,
    sources: &mut index::Sources<'_>,
    pinned: &mut Vec<usize>,
) {
    let owners = pinned.clone();
    let mut verified = BTreeMap::new();
    for lesson in &mut route.operation {
        let Some(&[i]) = by_name
            .get(lesson.source.symbol.as_str())
            .map(Vec::as_slice)
        else {
            continue;
        };
        let caller = &nodes[i];
        if graph_language(&caller.path).ok() != Some("c") {
            continue;
        }
        for (line, name) in &caller.calls {
            if lesson.supporting_sources.len() >= MAX_SUPPORTING_SOURCES {
                break;
            }
            if !lesson.owns(&caller.name, *line)
                || lesson.supporting_sources.iter().any(|s| s.symbol == *name)
            {
                continue;
            }
            let Some(&[j]) = by_name.get(name.as_str()).map(Vec::as_slice) else {
                continue;
            };
            let target = &nodes[j];
            let [(_, callee)] = target.calls.as_slice() else {
                continue;
            };
            if owners.contains(&j)
                || target.end - target.start >= SHORT_BODY_LINES
                || !inference::production(&target.path)
                || graph_language(&target.path).ok() != Some("c")
            {
                continue;
            }
            if !verified.contains_key(&j) && verified.len() >= MAX_PROBES {
                continue;
            }
            let ok = verified.entry(j).or_insert_with(|| {
                sources
                    .get(&target.path)
                    .and_then(|raw| spans(target, raw, Some(callee), MAX_EXCERPT))
                    .is_some()
            });
            if !*ok {
                continue;
            }
            lesson.supporting_sources.push(Source {
                path: target.path.clone(),
                symbol: target.name.clone(),
                start: target.start,
                end: target.end,
                definition: Some(Definition {
                    start: target.start,
                    end: target.end,
                }),
            });
            if !pinned.contains(&j) {
                pinned.push(j);
            }
        }
    }
}

pub(super) fn active(survey: &Survey) -> &[Lesson] {
    if survey.topic != DEFAULT_TOPIC || survey.prior_outline.is_some() || survey.migration.is_some()
    {
        return &[];
    }
    survey
        .route
        .as_ref()
        .map_or(&[], |r| r.operation.as_slice())
}

pub(super) fn symbols_in_plan(survey: &Survey) -> BTreeSet<String> {
    active(survey)
        .iter()
        .map(|l| l.source.symbol.clone())
        .collect()
}

pub(super) fn compile(cwd: &Path, survey: &Survey) -> Option<blueprint::Blueprint> {
    let lessons = active(survey);
    let entry = &lessons.first()?.source.symbol;
    let dispatch = &lessons.get(1)?.source.symbol;
    let route = survey.route.as_ref()?;
    let volume = route.volume.as_ref();
    let direct = route
        .forwarded
        .get(&lessons[1].key)
        .and_then(|v| v.first())
        .map_or(dispatch, |s| &s.symbol);
    // A continuation can enter a void function. The result stage may
    // belong to a different definition later in the volume.
    let (title, promise) = if let Some(v) = volume {
        (
            format!("第 {} 卷 · 从 {entry} 追踪 {dispatch} 的分支", v.number),
            format!("从 {entry} 的调用点找出传给 {direct} 的实参，对照不同输入解释分支选择，并在各篇源码中核对可观察的结果。"),
        )
    } else {
        (
            format!("从 {entry} 到 {dispatch} 的分支与返回"),
            format!(
                "从 {entry} 的调用点出发，能对照不同输入，解释 {dispatch} 的分支条件和返回路径。"
            ),
        )
    };
    let mut rows = vec![
        json!({"record":"plan","title":title,"promise":promise}),
        json!({"record":"part"}),
    ];
    let mut guide = vec![json!({"record":"part"})];
    let mut chapter = "";
    let boundary = survey
        .route
        .as_ref()?
        .followup_start
        .unwrap_or(lessons.len());
    for (index, lesson) in lessons.iter().enumerate() {
        // Follow-up definitions have their own experiment batches. Do not
        // inflate the initial model call or let it reorder the base plan.
        if index >= boundary {
            let symbol = &lesson.source.symbol;
            if chapter != lesson.chapter {
                chapter = &lesson.chapter;
                rows.push(json!({"record":"chapter","key":chapter,
                    "title":format!("追踪 {symbol} 的实现"),
                    "goal":format!("能从调用点进入 {symbol}，对照源码解释不同输入下的执行路径。")}));
            }
            let start = lesson.source.start;
            let (focus, question) = match (
                lesson.stages.iter().any(|s| s == "branch"),
                lesson.stages.iter().any(|s| s == "result"),
            ) {
                (true, true) => ("分支与返回", "哪些条件改变执行路径，返回结果有什么差异"),
                (true, false) => ("分支条件", "判断依赖哪些值，不同取值会执行哪些语句"),
                (false, true) => ("结果来源", "返回的值来自哪里，如何验证"),
                (false, false) => ("状态变化", "哪些值被读取或写入，如何核对这些变化"),
            };
            let mut title = format!("{symbol} 的{focus}（第 {start} 行起）");
            if !fits_board_title(&lesson.key, &title) {
                title = format!("第 {start} 行起的{focus}");
            }
            rows.push(
                json!({"record":"article","key":lesson.key,"source":lesson.source,
                "supporting_sources":lesson.supporting_sources,"stages":lesson.stages,
                "after":lesson.after,"write_after":lesson.write_after,
                "title":title,"question":format!("从 {symbol} 第 {start} 行开始，{question}？")}),
            );
            continue;
        }
        if chapter != lesson.chapter {
            chapter = &lesson.chapter;
            rows.push(json!({"record":"chapter","key":chapter}));
            guide.push(json!({"record":chapter,"function":lesson.source.symbol}));
        }
        // A continuation starts at a call site, not necessarily a return.
        if lesson.key == lessons[0].key {
            let (title, question) = if volume.is_some() {
                (
                    format!("{entry} 如何调用 {direct}"),
                    format!("{entry} 在何处调用 {direct}，传入哪些实参？"),
                )
            } else {
                (
                    format!("{entry} 如何转交给 {dispatch}"),
                    format!("{entry} 调用 {dispatch} 时传入哪些实参，又如何返回调用结果？"),
                )
            };
            rows.push(
                json!({"record":"article","key":lesson.key,"source":lesson.source,
                "supporting_sources":lesson.supporting_sources,"stages":lesson.stages,
                "after":lesson.after,"write_after":lesson.write_after,
                "title":title,"question":question}),
            );
            continue;
        }
        let evidence = std::iter::once(&lesson.source)
            .chain(&lesson.supporting_sources)
            .map(|s| Some(json!({"source":s, "code":excerpt(cwd,&survey.revision,s).ok()?})))
            .collect::<Option<Vec<_>>>()?;
        guide.push(json!({"record":lesson.key,"stages":lesson.stages,"evidence":evidence}));
        rows.push(json!({"record":"article","key":lesson.key,"source":lesson.source,"supporting_sources":lesson.supporting_sources,"stages":lesson.stages,
            "after":lesson.after,"write_after":lesson.write_after}));
    }
    Some(blueprint::copy_task(survey, rows, guide, &promise))
}

pub(super) fn validate(survey: &Survey, outline: &Outline) -> Result<(), String> {
    validate_lessons(active(survey), outline)
}

fn validate_lessons(lessons: &[Lesson], outline: &Outline) -> Result<(), String> {
    if lessons.is_empty() {
        return Ok(());
    }
    if outline.parts.len() != 1 {
        return Err("固定路径只能包含一编".into());
    }
    let mut actual = outline
        .parts
        .iter()
        .flat_map(|p| &p.chapters)
        .flat_map(|c| c.articles.iter().map(move |a| (&c.key, a)));
    for slot in lessons {
        let Some((chapter, a)) = actual.next() else {
            return Err(format!("缺少固定路径文章 {}", slot.key));
        };
        if *chapter != slot.chapter
            || a.key != slot.key
            || a.after != slot.after
            || a.writing_dependencies() != slot.write_after
            || !a.source.covers_citation(&slot.source)
            || slot
                .supporting_sources
                .iter()
                .any(|required| !sources(a).any(|s| s.covers_citation(required)))
            || a.coverage.as_ref().is_none_or(|c| {
                c.stages.len() != slot.stages.len()
                    || !slot.stages.iter().all(|s| c.stages.contains(s))
            })
        {
            return Err(format!(
                "{} 的章节、依赖、源码证据或验收环节与固定路径不符",
                slot.key
            ));
        }
    }
    if actual.next().is_some() {
        return Err("固定路径出现未规划的文章".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_rank_tracks_direct_calls_but_not_nested_arguments_or_other_locals() {
        let raw = r#"int f(int *out, int x) {
            int aux = prepare(x);
            int ret = pick(aux);
            if (x) ret = alternate(x);
            *out = ret;
            if (x) return wrap(helper(x));
            int last = final_value(x);
            return last;
        }"#;
        let tree = symbols::parser_for("c").unwrap().parse(raw, None).unwrap();
        let sites = result_sites(tree.root_node().named_child(0).unwrap(), raw);
        let expected =
            ["pick(", "alternate(", "wrap(", "final_value("].map(|name| raw.find(name).unwrap());
        assert_eq!(sites, BTreeSet::from(expected));
    }

    #[test]
    fn only_a_pinned_diagnostic_can_omit_its_escaped_line_ending() {
        let known = quoted_diagnostics(r#"msg = "<worker>: job failed\n";"#).collect();
        let text = r#"记录 "<worker>: job failed""#;
        assert!(experiment_text_error(text).is_some());
        assert!(checked_experiment_text(text, Some(&known)).is_none());
        for bad in [
            r#"记录 "<worker>: wrong""#,
            r#"记录 "<other>: job failed""#,
            r#"记录 "<worker>: job failed" <br>"#,
        ] {
            assert!(checked_experiment_text(bad, Some(&known)).is_some());
        }
    }

    #[test]
    fn jump_evidence_stops_at_the_matching_exit_in_the_same_function() {
        let raw = format!(
            "int run(int x) {{\n if(x < 0) goto fail;\n // goto other;\n{} return x;\nfail:\n x = -1;\n return x;\nother:\n return 0;\n}}",
            " x += 1;\n".repeat(26)
        );
        let node = Node {
            path: "worker.c".into(),
            name: "run".into(),
            start: 1,
            end: raw.lines().count(),
            calls: vec![],
        };
        let windows = spans(&node, &raw, None, MAX_EXCERPT).unwrap();
        assert_eq!(windows[0].jumps, [(31, 33)]);
        assert!(windows[1..].iter().all(|span| span.jumps.is_empty()));
        let direct = raw.replace("goto fail;", "goto other;");
        let windows = spans(&node, &direct, None, MAX_EXCERPT).unwrap();
        assert_eq!(windows[0].jumps, [(34, 35)]);
    }
}
