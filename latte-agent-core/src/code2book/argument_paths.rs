//! Conditional C parameter evidence, never a proof of runtime reachability.
//! Recheck graph hints against the pinned tree, including their call lines.
use super::*;
pub(super) mod boolean;
mod copies;
use copies::Forward;
mod linkage;
pub(super) mod scope;
mod values;
pub(super) mod references;
use tree_sitter::{Node, Tree};

pub(super) fn forwarded_parameter(
    function: Node<'_>,
    arg: Node<'_>,
    raw: &str,
) -> Option<(usize, String)> {
    values::resolve(function, arg, raw, true)
        .or_else(|| values::resolve(function, arg, raw, false))
        .map(|forward| (forward.index, forward.name))
}

struct File {
    text: String,
    tree: Tree,
    sites: std::sync::Arc<Vec<symbols::Site>>,
}

pub(super) fn children(n: Node<'_>) -> Option<Vec<Node<'_>>> {
    if n.has_error() {
        return None;
    }
    let mut cursor = n.walk();
    Some(
        n.named_children(&mut cursor)
            .filter(|c| !c.is_extra())
            .collect(),
    )
}

pub(super) fn parameters(function: Node<'_>) -> Option<Vec<Node<'_>>> {
    // In C, a pointer return type wraps the function declarator.
    let mut decl = function.child_by_field_name("declarator")?;
    while decl.kind() == "pointer_declarator" {
        decl = decl.child_by_field_name("declarator")?;
    }
    let list = decl.child_by_field_name("parameters")?;
    let params = children(list)?;
    params
        .iter()
        .all(|p| p.kind() == "parameter_declaration")
        .then_some(params)
}

pub(super) fn pointer_name(param: Node<'_>, raw: &str) -> Option<String> {
    let pointer = param.child_by_field_name("declarator")?;
    if pointer.kind() != "pointer_declarator" {
        return None;
    }
    let name = pointer.child_by_field_name("declarator")?;
    (name.kind() == "identifier").then(|| raw[name.byte_range()].to_owned())
}

// A syntactic store through a named C pointer parameter. This says
// nothing about aliases, whether the statement runs, or the final value.
pub(super) fn stores_through_parameter(function: Node<'_>, raw: &str) -> bool {
    let Some(params) = parameters(function) else {
        return false;
    };
    let pointers: BTreeSet<_> = params
        .into_iter()
        .filter_map(|p| pointer_name(p, raw))
        .collect();
    let Some(body) = function.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(expr) = stmt.named_child(0) else {
            continue;
        };
        let target = match expr.kind() {
            "assignment_expression" => expr.child_by_field_name("left"),
            "update_expression" => expr.child_by_field_name("argument"),
            _ => None,
        };
        let Some(target) = target else { continue };
        let Some(base) = target.child_by_field_name("argument") else {
            continue;
        };
        let through_pointer = match target.kind() {
            "pointer_expression" => target.child(0).is_some_and(|op| op.kind() == "*"),
            "field_expression" => target
                .child_by_field_name("operator")
                .is_some_and(|op| op.kind() == "->"),
            "subscript_expression" => true,
            _ => false,
        };
        if through_pointer
            && base.kind() == "identifier"
            && pointers.contains(&raw[base.byte_range()])
        {
            return true;
        }
    }
    false
}

// An explicit write to a named parameter needs evidence in the cited
// window. A local record assembled there and passed to a later call is
// not such evidence. Do not infer the callee's effects from its name.
pub(super) fn write_target(suffix: &str) -> Option<&str> {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^\s*行?\s*(?:核对|检查|观察|验证)?\s*对\s*([^，。；：？！\n]{1,100}?)的(?:持久)?写入",
        )
        .unwrap()
    });
    let claim = CLAIM.captures(suffix)?;
    let target = claim.get(1)?.as_str();
    if ["是否", "没有", "并未", "不涉及", "可能", "局部"]
        .iter()
        .any(|s| target.contains(s))
    {
        return None;
    }
    Some(target)
}

pub(super) fn write_evidence_error(
    raw: &str,
    source: &Source,
    start: usize,
    end: usize,
    target: &str,
) -> Option<String> {
    if graph_language(&source.path).ok()? != "c" {
        return None;
    }
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, source)?;
    if start < owner.start
        || end >= owner.end
        || owner.end - owner.start >= MAX_REPAIR_FUNCTION_LINES
    {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let function = owner.syntax_node(&tree)?;
    let has = crate::learn_cite::contains_word;
    let excerpt = raw
        .lines()
        .skip(start - 1)
        .take(end - start + 1)
        .collect::<Vec<_>>()
        .join("\n");
    let missing: Vec<_> = parameters(function)?
        .into_iter()
        .filter_map(|p| pointer_name(p, raw))
        .filter(|name| has(target, name) && !has(&excerpt, name))
        .collect();
    if missing.is_empty() {
        return None;
    }

    // Only ordinary block-local records, direct dot assignments and an
    // adjacent standalone call. Pointers, static storage and aliases are
    // outside this check. Tree traversal is bounded by the definition.
    let mut pending = vec![function.child_by_field_name("body")?];
    while let Some(node) = pending.pop() {
        if node.start_position().row >= end || node.end_position().row + 1 < start {
            continue;
        }
        let nodes = children(node)?;
        if node.kind() == "compound_statement" {
            for (i, decl) in nodes.iter().enumerate() {
                if decl.kind() != "declaration"
                    || decl.start_position().row + 1 < start
                    || children(*decl)?.len() != 2
                {
                    continue;
                }
                let Some(local) = decl.child_by_field_name("declarator") else {
                    continue;
                };
                if local.kind() != "identifier" {
                    continue;
                }
                let name = &raw[local.byte_range()];
                let rest = &nodes[i + 1..];
                let count = rest
                    .iter()
                    .take_while(|stmt| {
                        stmt.end_position().row < end && assigns_field(**stmt, name, raw)
                    })
                    .count();
                if count == 0 {
                    continue;
                }
                let Some(next) = rest.get(count) else {
                    continue;
                };
                if next.start_position().row < end || next.kind() != "expression_statement" {
                    continue;
                }
                let call = next.named_child(0)?;
                if call.kind() != "call_expression" {
                    continue;
                }
                let args = call.child_by_field_name("arguments")?;
                if !children(args)?
                    .iter()
                    .any(|a| a.kind() == "identifier" && &raw[a.byte_range()] == name)
                {
                    continue;
                }
                let Some(param) = missing.iter().find(|p| has(&raw[args.byte_range()], p)) else {
                    continue;
                };
                let callee = call.child_by_field_name("function")?;
                return Some(format!(
                    "{}:{start}-{end} 中的字段赋值目标是局部变量 {name}，片段未引用参数 {param}，不能据此认定对它写入。{}:{}-{} 的 {} 调用同时使用两者，请分开核对局部赋值和调用效果。",
                    source.path,
                    source.path,
                    call.start_position().row + 1,
                    call.end_position().row + 1,
                    &raw[callee.byte_range()]
                ));
            }
        }
        pending.extend(nodes);
    }
    None
}

fn assigns_field(stmt: Node<'_>, name: &str, raw: &str) -> bool {
    if stmt.kind() != "expression_statement" {
        return false;
    }
    let Some(expr) = stmt
        .named_child(0)
        .filter(|n| n.kind() == "assignment_expression")
    else {
        return false;
    };
    let Some(mut lhs) = expr
        .child_by_field_name("left")
        .filter(|n| n.kind() == "field_expression")
    else {
        return false;
    };
    while lhs.kind() == "field_expression" {
        if !lhs
            .child_by_field_name("operator")
            .is_some_and(|op| op.kind() == ".")
        {
            return false;
        }
        let Some(base) = lhs.child_by_field_name("argument") else {
            return false;
        };
        lhs = base;
    }
    lhs.kind() == "identifier" && &raw[lhs.byte_range()] == name
}

// Reject even a previous read. This deliberately excludes shadowing, writes,
// alias escapes and macro arguments before a value is tested or forwarded.
fn untouched(raw: &str, body: Node<'_>, before: Node<'_>, name: &str) -> bool {
    raw.get(body.start_byte()..before.start_byte())
        .is_some_and(|s| !s.contains('#') && !crate::learn_cite::contains_word(s, name))
}

enum Probe {
    Guard(Guard),
    Values(values::Inputs),
}

fn probe(source: &Source, raw: &str) -> Option<Probe> {
    guard(source, raw).map(Probe::Guard)
        .or_else(|| values::inputs(source, raw).map(Probe::Values))
}

struct Guard {
    name: String,
    line: usize,
    index: usize,
    arity: usize,
    not_equal: bool,
    prior_returns: Vec<Value>,
}

fn guard(source: &Source, raw: &str) -> Option<Guard> {
    if graph_language(&source.path).ok()? != "c"
        || !raw
            .lines()
            .skip(source.start.saturating_sub(1))
            .take(source.end.saturating_sub(source.start).saturating_add(1))
            .any(|line| line.contains("NULL"))
    {
        return None;
    }
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, source)?;
    let tree = return_facts::parse_c(raw)?;
    let function = owner.syntax_node(&tree)?;
    let params = parameters(function)?;
    let body = function.child_by_field_name("body")?;
    let mut prior_returns = Vec::new();
    let mut cursor = body.walk();
    for stmt in body
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "if_statement")
    {
        let line = stmt.start_position().row + 1;
        if !(source.start..=source.end).contains(&line) {
            continue;
        }
        let condition = stmt.child_by_field_name("condition")?;
        if condition.has_error() {
            return None;
        }
        // Expose an earlier exit as a precondition to check, never as proof
        // that a particular wrapper macro or build actually takes it.
        let branch = stmt.child_by_field_name("consequence")?;
        let last = if branch.kind() == "compound_statement" {
            children(branch)?.last().copied()
        } else {
            Some(branch)
        };
        if let Some(exit) = last.filter(|n| {
            n.kind() == "return_statement"
                && n.end_position().row < source.end
                && condition.byte_range().len() <= 120
        }) {
            prior_returns.push(json!({"line":line,"condition":&raw[condition.byte_range()],
                "return_line":exit.start_position().row+1}));
        }
        let Some(test) = condition.named_child(0) else {
            continue;
        };
        if test.kind() != "binary_expression"
            || test.has_error()
            || test.end_position().row >= source.end
        {
            continue;
        }
        let lhs = test.child_by_field_name("left")?;
        let rhs = test.child_by_field_name("right")?;
        let op = &raw[test.child_by_field_name("operator")?.byte_range()];
        let name = &raw[lhs.byte_range()];
        if lhs.kind() != "identifier"
            || &raw[rhs.byte_range()] != "NULL"
            || !matches!(op, "==" | "!=")
            || !untouched(raw, body, stmt, name)
        {
            continue;
        }
        if let Some(index) = params
            .iter()
            .position(|p| pointer_name(*p, raw).as_deref() == Some(name))
        {
            return Some(Guard {
                name: name.into(),
                line,
                index,
                arity: params.len(),
                not_equal: op == "!=",
                prior_returns: prior_returns
                    .into_iter()
                    .filter(|v| v["line"] != line)
                    .collect(),
            });
        }
    }
    None
}

impl File {
    fn load(cwd: &Path, revision: &str, path: &str) -> Option<Self> {
        if graph_language(path).ok()? != "c" {
            return None;
        }
        let text = source_text(cwd, revision, path).ok()?;
        let sites = symbols::index("c", &text).ok()?;
        let tree = return_facts::parse_c(&text)?;
        Some(Self { text, tree, sites })
    }

    fn call(&self, hint: &Value, index: usize, arity: usize) -> Option<(Node<'_>, Node<'_>)> {
        let line = usize::try_from(hint["line"].as_u64()?).ok()?;
        let mut sites = self
            .sites
            .iter()
            .filter(|s| s.kind == Kind::Call && s.start == line && hint["callee"] == s.name);
        let site = sites.next()?;
        if sites.next().is_some() {
            return None;
        }
        // The graph intentionally omits second-hop text outside the cited
        // files. Resolve that locator from the pinned AST. A supplied
        // expression must still match exactly, even on a later replay.
        match hint.get("callsite") {
            Some(expr) if expr.as_str()? == site.call_expression(&self.text)? => {}
            None if hint["depth"] == 2 => {}
            _ => return None,
        }
        let (owner, arg) = self.argument(site, index, arity)?;
        if hint["caller"] != owner.name {
            return None;
        }
        Some((owner.syntax_node(&self.tree)?, arg))
    }

    fn argument(
        &self, site: &symbols::Site, index: usize, arity: usize,
    ) -> Option<(&symbols::Site, Node<'_>)> {
        let owner = self
            .sites
            .iter()
            .filter(|s| s.contains_call(site))
            .min_by_key(|s| s.end - s.start)?;
        let call = site.syntax_node(&self.tree)?;
        if call.child_by_field_name("function")?.kind() != "identifier" {
            return None;
        }
        let args = children(call.child_by_field_name("arguments")?)?;
        if args.len() != arity {
            return None;
        }
        Some((owner, *args.get(index)?))
    }

    fn forward(&self, hint: &Value, g: &Guard) -> Option<Forward> {
        let (function, arg) = self.call(hint, g.index, g.arity)?;
        if let Some(copy) = copies::trace(function, arg, &self.text, true) {
            return Some(copy);
        }
        let name = &self.text[arg.byte_range()];
        let body = function.child_by_field_name("body")?;
        let call = arg.parent()?.parent()?;
        let statement = call.parent()?;
        if statement.kind() != "expression_statement"
            || statement.parent()? != body
            || arg.kind() != "identifier"
            || !untouched(&self.text, body, arg, name)
        {
            return None;
        }
        let params = parameters(function)?;
        let index = params
            .iter()
            .position(|p| pointer_name(*p, &self.text).as_deref() == Some(name))?;
        Some(Forward::direct(name, index, params.len()))
    }

    fn origin(&self, hint: &Value, index: usize, arity: usize) -> Option<(String, bool)> {
        let (_, arg) = self.call(hint, index, arity)?;
        let value = &self.text[arg.byte_range()];
        if value == "NULL" {
            return Some((value.into(), false));
        }
        if arg.kind() != "pointer_expression"
            || &self.text[arg.child_by_field_name("operator")?.byte_range()] != "&"
            || arg.child_by_field_name("argument")?.kind() != "identifier"
        {
            return None;
        }
        Some((value.into(), true))
    }
}

pub(super) const GUIDE: &str = "argument_paths 是固定版本的静态线索。from 为外层调用者、行号、实参位置（从 1 起）和表达式，via 为转发函数、行号和形参。direct 为 true 时是直接调用，无转发层。先核对同名目标和 prior_returns 提前返回条件。if_reached 只表示沿该链抵达 guard_line 时条件的值，不能证明实际执行，也不能用来新增引文。";

// Limit discovery to the two edges that Paths can verify. Run once per
// accepted plan (including cold replay), never inside a submission check.
pub(super) async fn for_plan(
    cwd: &Path,
    revision: &str,
    outline: &Outline,
) -> BTreeMap<String, Value> {
    let mut guards = BTreeMap::new();
    let mut cited = BTreeSet::new();
    let mut by_file = BTreeMap::<_, Vec<_>>::new();
    for article in outline_articles(outline) {
        let source = &article.source;
        cited.insert(source.path.clone());
        if graph_language(&source.path).ok() != Some("c") {
            continue;
        }
        by_file
            .entry(source.path.as_str())
            .or_default()
            .push(article);
    }
    for (path, articles) in by_file {
        let Ok(raw) = source_text(cwd, revision, path) else {
            continue;
        };
        for article in articles {
            let source = &article.source;
            if let Some(g) = probe(source, &raw) {
                guards.insert(&article.key, (source, g));
            }
        }
    }
    if guards.is_empty() {
        return BTreeMap::new();
    }
    let roots = guards
        .values()
        .map(|(source, _)| source.symbol.clone())
        .collect::<Vec<_>>();
    let hints = caller_hints(cwd, revision, &roots, &cited, &mut BTreeSet::new(), 2).await;
    let mut paths = Paths::new(cwd, revision);
    guards
        .into_iter()
        .filter_map(|(key, (source, g))| {
            Some((key.clone(), paths.trace(source, g, hints.get(&source.symbol)?)?))
        })
        .collect()
}

pub(super) const RETAINED: &str = "$retained_argument_calls";

// Carry only the locations of articles still approved by the dependency
// ledger. A missing path on a reopened article invalidates its old hints.
pub(super) fn retain_approved(
    previous: Option<&str>,
    revision: &str,
    ledger: &crate::workflow::review::Ledger,
    evidence: &mut BTreeMap<String, Value>,
) {
    evidence.remove(RETAINED);
    let Some(entries) = previous.and_then(|s| decode::<BTreeMap<String, Value>>(s).ok()) else {
        return;
    };
    if entries
        .get("$graph")
        .and_then(|g| g["key"]["revision"].as_str())
        != Some(revision)
    {
        return;
    }
    let mut saved = collect_calls(entries);
    saved.retain(|id, _| ledger.approved(id) && !evidence.contains_key(id));
    if !saved.is_empty() {
        evidence.insert(RETAINED.into(), json!(saved));
    }
}

// Keep only locations and the exact expressions used for revalidation.
// Saved model-facing conclusions are never authoritative writer inputs.
pub(super) fn reviewed_calls(evidence: Option<&str>) -> BTreeMap<String, Vec<Value>> {
    evidence
        .and_then(|s| decode(s).ok())
        .map(collect_calls)
        .unwrap_or_default()
}

fn collect_calls(mut entries: BTreeMap<String, Value>) -> BTreeMap<String, Vec<Value>> {
    let mut saved: BTreeMap<String, Vec<Value>> = entries
        .remove(RETAINED)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    for (id, entry) in entries {
        if !key(&id) {
            continue;
        }
        saved.remove(&id);
        if !entry["argument_paths"].is_object() {
            continue;
        }
        let calls: Vec<_> = entry["caller_hints"]
            .as_array()
            .into_iter()
            .flatten()
            .take(10)
            .filter(|h| h["depth"] == 2 || (h["depth"] == 1 && h["callsite"].is_string()))
            .map(|h| {
                let mut locator = json!({"path":h["path"],"line":h["line"],"depth":h["depth"],
                    "caller":h["caller"],"callee":h["callee"]});
                if let Some(expr) = h.get("callsite") {
                    locator["callsite"] = expr.clone();
                }
                locator
            })
            .collect();
        if !calls.is_empty() {
            saved.insert(id, calls);
        }
    }
    saved
}

pub(super) fn for_writer(cwd: &Path, book: &Book, article: &str) -> Option<Value> {
    let hints = book.argument_calls.get(article)?;
    let source = &outline_articles(&book.outline)
        .find(|a| a.key == article)?
        .source;
    let raw = source_text(cwd, &book.revision, &source.path).ok()?;
    Paths::new(cwd, &book.revision).for_source(source, &raw, &hints[..hints.len().min(10)])
}

fn example(input: &Value, row: &Value, symbol: &str) -> Option<String> {
    let from = &row["from"];
    let via = &row["via"];
    let value = match &from[3] {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    let direct = row["direct"] == true;
    let (callee, parameter) = if direct {
        (symbol, input["parameter"].as_str()?)
    } else {
        (via[0].as_str()?, via[2].as_str()?)
    };
    let mut text = format!(
        "{}（{}:{}）向 {} 的第 {} 个参数 {} 传入 {}",
        from[0].as_str()?,
        row["from_path"].as_str()?,
        from[1].as_u64()?,
        callee,
        from[2].as_u64()?,
        parameter,
        value
    );
    let init = &row["initializer"];
    if let Some(expr) = init["expression"].as_str() {
        write!(text, "（第 {} 行初始化为 {expr}）", init["line"].as_u64()?).ok()?;
    } else if let Some(pos) = row["parameter_position"].as_u64() {
        write!(text, "（调用者的第 {pos} 个参数）").ok()?;
    }
    if direct {
        text.push('。');
        return Some(text);
    }
    if let Some(copies) = row["via_copies"].as_array() {
        write!(text, "，在 {}", row["via_path"].as_str()?).ok()?;
        for copy in copies {
            write!(text, "，第 {} 行复制到 {}", copy[0].as_u64()?, copy[1].as_str()?).ok()?;
        }
    }
    write!(
        text,
        "，再由 {}:{} 转发给 {} 的第 {} 个参数 {}。",
        row["via_path"].as_str()?,
        via[1].as_u64()?,
        symbol,
        input["position"].as_u64()?,
        input["parameter"].as_str()?
    )
    .ok()?;
    Some(text)
}

// Use exactly the same ordering for references and both output formats.
fn examples<'a>(paths: &'a Value, symbol: &'a str) -> impl Iterator<Item = (&'a Value, &'a Value, String)> {
    std::iter::once(paths)
        .chain(paths["additional_inputs"].as_array().into_iter().flatten())
        .flat_map(move |input| {
            input["paths"].as_array().into_iter().flatten().filter_map(move |row| {
                Some((input, row, example(input, row, symbol)?))
            })
        })
}

// Display concrete call sites, without inferring which branch runs.
pub(super) fn render(paths: &Value, symbol: &str, md: &mut String, html: &mut String) {
    for (i, (_, _, text)) in examples(paths, symbol).enumerate() {
        if i == 0 {
            let note = "以下示例来自固定版本的静态调用点，实际执行取决于分支条件。";
            let _ = write!(md, "\n### 参数传递示例\n\n{note}\n");
            let _ = write!(html, "<h3>参数传递示例</h3><p>{note}</p>");
        }
        let text = format!("示例 {}　{text}", i + 1);
        let safe = escape(&text.replace(['\n', '\r'], " "));
        md.push_str("\n- ");
        for ch in safe.chars() {
            if matches!(ch, '\\' | '*' | '_' | '[' | ']' | '`' | '~' | '|') {
                md.push('\\');
            }
            md.push(ch);
        }
        md.push('\n');
        let _ = write!(html, "<p>{safe}</p>");
    }
}

pub(super) struct Paths<'a> {
    cwd: &'a Path,
    revision: &'a str,
    files: BTreeMap<String, Option<File>>,
    remaining: usize,
}

impl<'a> Paths<'a> {
    pub(super) fn new(cwd: &'a Path, revision: &'a str) -> Self {
        Self {
            cwd,
            revision,
            files: BTreeMap::new(),
            remaining: 2048,
        }
    }

    fn by_path(&mut self, path: &str) -> Option<&File> {
        if self.files.len() >= 8 && !self.files.contains_key(path) {
            return None;
        }
        self.files
            .entry(path.to_owned())
            .or_insert_with(|| File::load(self.cwd, self.revision, path))
            .as_ref()
    }

    pub(super) fn for_source(
        &mut self,
        source: &Source,
        raw: &str,
        hints: &[Value],
    ) -> Option<Value> {
        if self.remaining < 100 || !hints.iter().any(|h| h["depth"] == 1) {
            return None;
        }
        self.trace(source, probe(source, raw)?, hints)
    }

    fn trace(&mut self, source: &Source, probe: Probe, hints: &[Value]) -> Option<Value> {
        let g = match probe {
            Probe::Guard(guard) => guard,
            Probe::Values(inputs) => return values::trace(self, source, inputs, hints),
        };
        let mut result = json!({"parameter":g.name, "position":g.index+1,
            "guard_line":g.line, "prior_returns":g.prior_returns, "paths":[]});
        let mut budget = self.remaining.checked_sub(result.to_string().len())?;
        let rows = result["paths"].as_array_mut()?;
        for via in hints
            .iter()
            .filter(|h| h["depth"] == 1 && h["callee"] == source.symbol)
        {
            let Some(forward) = self.caller(&source.path, via).and_then(|f| f.forward(via, &g))
            else {
                continue;
            };
            for from in hints
                .iter()
                .filter(|h| h["depth"] == 2 && h["callee"] == via["caller"])
            {
                let Some((expr, address)) =
                    self.caller(via["path"].as_str()?, from).and_then(|f| f.origin(from, forward.index, forward.arity))
                else {
                    continue;
                };
                let mut row = json!({"from":[from["caller"],from["line"],forward.index+1,expr],
                    "via":[via["caller"],via["line"],forward.name],
                    "from_path":from["path"],"via_path":via["path"],
                    "if_reached":address==g.not_equal});
                forward.annotate(&mut row);
                if let Some(left) = budget.checked_sub(row.to_string().len() + 1) {
                    budget = left;
                    rows.push(row);
                }
            }
        }
        if rows.is_empty() {
            return None;
        }
        self.remaining = budget;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rechecks_pinned_calls_and_preserves_positions_across_comments_and_reordering() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        let path = "chain.c";
        let raw = "void leaf(int flag, int *p) {\n if (!flag) return;\n if (p != NULL) use(p);\n}\nvoid relay(int *x, int flag) { leaf(flag, /* value */ x); }\nvoid entry(void) { int n; relay(&n, 1); }\nvoid empty(void) { relay(NULL, 0); }\n";
        std::fs::write(cwd.join(path), raw).unwrap();
        git(cwd, &["add", path]).unwrap();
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
        let revision = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(cwd.join(path), "// replaced").unwrap();
        let mut paths = Paths::new(cwd, revision.trim());
        let source = Source {
            path: path.into(),
            symbol: "leaf".into(),
            start: 1,
            end: 4,
            definition: None,
        };
        let mut hints = vec![
            json!({"depth":1,"path":path,"caller":"relay","line":5,"callee":"leaf","callsite":"leaf(flag, /* value */ x)"}),
            json!({"depth":2,"path":path,"caller":"entry","line":6,"callee":"relay","callsite":"relay(&n, 1)"}),
            json!({"depth":2,"path":path,"caller":"empty","line":7,"callee":"relay","callsite":"relay(NULL, 0)"}),
        ];
        let result = paths.for_source(&source, raw, &hints).unwrap();
        assert_eq!(result["position"], 2);
        assert_eq!(result["guard_line"], 3);
        assert_eq!(result["prior_returns"][0]["return_line"], 2);
        assert_eq!(result["paths"][0]["from"], json!(["entry", 6, 1, "&n"]));
        assert_eq!(result["paths"][0]["if_reached"], true);
        assert_eq!(result["paths"][1]["if_reached"], false);
        let mut book:Book=serde_json::from_value(json!({"schema_version":SCHEMA,"revision":revision.trim(),"format":"md","outline":{"title":"书","promise":"目标","parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"章","goal":"阅读","articles":[{"key":"page","title":"文章","question":"观察什么","source":source}]}]}]}})).unwrap();
        assert!(for_writer(cwd, &book, "page").is_none());
        let planned = for_plan(cwd, revision.trim(), &book.outline).await;
        assert_eq!(planned["page"], result);
        let evidence=json!({"page":{"caller_hints":hints,"argument_paths":{"untrusted":true}},"unrelated":{"caller_hints":hints}}).to_string();
        book.argument_calls = reviewed_calls(Some(&evidence));
        assert_eq!(book.argument_calls.len(), 1);
        let m = material(cwd, "book/sample/page", &book).unwrap();
        assert_eq!(m.argument_paths.unwrap(), result);
        book.argument_calls.get_mut("page").unwrap()[0]["callsite"] = json!("leaf(flag, stale)");
        let stale = material(cwd, "book/sample/page", &book).unwrap();
        assert!(stale.argument_paths.is_none());
        hints[0]["callsite"] = json!("leaf(flag, other)");
        assert!(paths.for_source(&source, raw, &hints).is_none());
        hints[0]["callsite"] = json!("leaf(flag, /* value */ x)");
        paths.remaining = 100;
        assert!(paths.for_source(&source, raw, &hints).is_none());
    }

    #[test]
    fn rejects_mutations_shadowing_ambiguous_calls_and_unverified_arity() {
        let source = Source {
            path: "a.c".into(),
            symbol: "leaf".into(),
            start: 1,
            end: 1,
            definition: None,
        };
        let g = guard(&source, "void leaf(int *p) { if (p == NULL) return; }").unwrap();
        assert!(!g.not_equal);
        assert!(
            guard(
                &source,
                "void leaf(int *p) { p = other; if (p == NULL) return; }"
            )
            .is_none()
        );
        for body in [
            "x = NULL; leaf(x);",
            "{ int *x = other; leaf(x); }",
            "leaf(x); leaf(x);",
            "while (go) leaf(x);",
            "leaf(x,0);",
        ] {
            let text = format!("void relay(int *x) {{ {body} }}");
            let f = File {
                sites: symbols::index("c", &text).unwrap(),
                tree: return_facts::parse_c(&text).unwrap(),
                text,
            };
            let call = if body == "leaf(x,0);" {
                "leaf(x,0)"
            } else {
                "leaf(x)"
            };
            assert!(
                f.forward(
                    &json!({"line":1,"caller":"relay","callee":"leaf","callsite":call}),
                    &g
                )
                .is_none(),
                "{body}"
            );
        }
    }
}
