//! A bounded, pinned index of candidate writes. Same spelling is not
//! proof of aliasing, execution order, or the effective runtime value.
use super::*;
mod access;
mod bounds;
mod branches;
mod guards;
pub(in crate::code2book) use guards::guard_conflict;
use tree_sitter::Node;

fn indexed_address<'a>(n: Node<'_>, src: &'a str) -> Option<&'a str> {
    if n.kind() != "pointer_expression" || !src[n.byte_range()].starts_with('&') {
        return None;
    }
    let item = n.child_by_field_name("argument")?;
    let base = item.child_by_field_name("argument")?;
    (item.kind() == "subscript_expression" && base.kind() == "identifier")
        .then(|| &src[base.byte_range()])
}

fn member<'a>(mut n: Node<'_>, src: &'a str) -> Option<&'a str> {
    if n.kind() == "subscript_expression" {
        n = n.child_by_field_name("argument")?;
    }
    let field = n.child_by_field_name("field")?;
    (n.kind() == "field_expression").then(|| &src[field.byte_range()])
}

// Only cross a local def-use edge when the call immediately follows a
// single declaration and passes its result as a separate argument.
fn producer<'a, 'b>(stmt: Node<'b>, args: Node<'b>, src: &'a str) -> Option<(Node<'b>, &'a str)> {
    let decl = stmt.prev_named_sibling()?;
    if decl.kind() != "declaration" || decl.has_error() || decl.named_child_count() != 2 {
        return None;
    }
    let init = decl.child_by_field_name("declarator")?;
    let id = init.child_by_field_name("declarator")?;
    let value = init.child_by_field_name("value")?;
    let func = value.child_by_field_name("function")?;
    if id.kind() != "identifier" || value.kind() != "call_expression" || func.kind() != "identifier"
    {
        return None;
    }
    let mut cursor = args.walk();
    let passed = args
        .named_children(&mut cursor)
        .any(|arg| arg.kind() == "identifier" && src[arg.byte_range()] == src[id.byte_range()]);
    passed.then(|| (decl, &src[func.byte_range()]))
}

// The end of a one-line citation is implicit. This leaves space for
// source comments after both sides of a field access have been included.
fn location(start: usize, end: usize, code: &str) -> Value {
    let mut row = json!({"start":start,"code":code});
    if end != start {
        row["end"] = json!(end);
    }
    row
}

fn excerpt(src: &str, first: Node<'_>, last: Node<'_>) -> Option<Value> {
    let code = src.get(first.start_byte()..last.end_byte())?;
    (code.len() <= 400).then(|| {
        location(
            first.start_position().row + 1,
            last.end_position().row + 1,
            code,
        )
    })
}

fn function_name<'a>(node: Node<'_>, src: &'a str) -> Option<&'a str> {
    let mut id = node.child_by_field_name("declarator")?;
    while id.kind() != "identifier" {
        id = id.child_by_field_name("declarator")?;
    }
    Some(&src[id.byte_range()])
}

// Keep enclosing branch polarity. A bare ++/-- can otherwise look like
// an unconditional update. Do not truncate a guard to fit the budget.
fn guarded_write(src: &str, stmt: Node<'_>) -> Option<Value> {
    let mut row = excerpt(src, stmt, stmt)?;
    let mut child = stmt;
    let mut guards = Vec::new();
    while let Some(parent) = child.parent() {
        match parent.kind() {
            "if_statement" | "while_statement" | "for_statement" => {
                let keyword = if parent.kind() == "if_statement"
                    && parent.child_by_field_name("alternative") == Some(child)
                {
                    "must_be_false"
                } else {
                    match parent.kind() {
                        "for_statement" => "for",
                        "while_statement" => "while",
                        _ => "must_be_true",
                    }
                };
                if let Some(condition) = parent.child_by_field_name("condition") {
                    if condition.has_error()
                        || condition.byte_range().len() > 180
                        || guards.len() >= 5
                    {
                        return None;
                    }
                    guards.push(json!({
                        "line": condition.start_position().row + 1,
                        (keyword): &src[condition.byte_range()]
                    }));
                }
            }
            "function_definition" => {
                row["in"] = json!(function_name(parent, src)?);
                break;
            }
            _ => {}
        }
        child = parent;
    }
    if !guards.is_empty() {
        guards.reverse();
        row["guards"] = json!(guards);
    }
    Some(row)
}

// A name in a comment or string is not a read. Conservatively discard
// names shadowed anywhere in the function, including parameters.
fn free_names<'a>(
    tree: &tree_sitter::Tree,
    src: &'a str,
    symbol: &str,
) -> Option<BTreeSet<&'a str>> {
    let mut stack = vec![return_facts::definition(tree, src, symbol)?];
    let mut names = BTreeSet::new();
    let mut locals = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if node.kind() == "identifier" {
            let name = &src[node.byte_range()];
            let parent = node.parent()?;
            if parent.child_by_field_name("declarator") == Some(node) {
                locals.insert(name);
            } else {
                names.insert(name);
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    names.retain(|name| !locals.contains(name));
    Some(names)
}

pub(in crate::code2book) fn calculation_origins(
    cwd: &Path,
    raw: &str,
    m: &Material,
) -> Option<Value> {
    let calc = calculation::derive(m)?;
    let Reads {
        tables,
        fields,
        getters,
    } = calc.reads;
    let mut pairs = BTreeSet::new();
    if tables.is_empty() && fields.is_empty() {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let mut stack = vec![tree.root_node()];
    let mut paths = branches::Paths::default();
    let mut writes = Vec::new();
    let mut limits = BTreeMap::<&str, bounds::Writes>::new();
    let mut links = Vec::new();
    let mut alternatives = Vec::new();
    let mut producers = BTreeSet::new();
    let mut globals = Vec::new();
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        let base = stack.len();
        stack.extend(node.named_children(&mut cursor));
        stack[base..].reverse();
        paths.visit(node, raw);
        if node.has_error() {
            continue;
        }
        if node.kind() == "declaration" && node.parent()?.kind() == "translation_unit" {
            globals.push(node);
            continue;
        }
        if node.kind() != "expression_statement" {
            continue;
        }
        let Some(expr) = node.named_child(0) else {
            continue;
        };
        match expr.kind() {
            "assignment_expression" | "update_expression" => {
                let lhs = expr
                    .child_by_field_name("left")
                    .or_else(|| expr.child_by_field_name("argument"));
                let Some(target) = lhs else { continue };
                if let Some(field) = member(target, raw).filter(|s| fields.contains(*s)) {
                    paths.write(field, node, expr, raw);
                    let row = (writes.len() < 5)
                        .then(|| guarded_write(raw, node))
                        .flatten();
                    limits
                        .entry(field)
                        .or_default()
                        .record(node, expr, target, raw, row.is_some());
                    writes.extend(row);
                }
            }
            "call_expression" => {
                let Some(args) = expr.child_by_field_name("arguments") else {
                    continue;
                };
                let mut cursor = args.walk();
                if !args
                    .named_children(&mut cursor)
                    .any(|arg| indexed_address(arg, raw).is_some_and(|s| tables.contains(s)))
                {
                    continue;
                }
                let link = producer(node, args, raw);
                let Some(func) = expr
                    .child_by_field_name("function")
                    .filter(|n| n.kind() == "identifier")
                else {
                    continue;
                };
                let callee = &raw[func.byte_range()];
                let start = link.map_or(node, |(decl, _)| decl);
                // Include a short enclosing loop's bounds where available.
                let bounds = node
                    .parent()
                    .filter(|n| n.kind() == "compound_statement")
                    .and_then(|block| block.parent())
                    .filter(|n| n.kind() == "for_statement" && !n.has_error())
                    .and_then(|n| excerpt(raw, n, n));
                let Some(mut row) = bounds.or_else(|| excerpt(raw, start, node)) else {
                    continue;
                };
                row["callee"] = json!(callee);
                let mut ancestor = node;
                while let Some(parent) = ancestor.parent() {
                    if parent.kind() == "function_definition" {
                        if let Some(id) = function_name(parent, raw) {
                            row["in"] = json!(id);
                        }
                        break;
                    }
                    ancestor = parent;
                }
                if let Some((_, name)) = link {
                    if links.len() < 3 {
                        if args.named_child_count() == 2 {
                            if let Some(table) =
                                args.named_child(0).and_then(|a| indexed_address(a, raw))
                            {
                                for (base, getter) in &getters {
                                    if base == table {
                                        pairs.insert((getter.as_str(), callee));
                                    }
                                }
                            }
                        }
                        links.push((callee, row));
                        producers.insert(name);
                    }
                } else if args
                    .named_children(&mut cursor)
                    .any(|arg| arg.kind() == "number_literal")
                {
                    alternatives.push((callee, row));
                }
            }
            _ => {}
        }
    }
    // Ordinary readers also take an address. Select producers first, then
    // literal alternatives using the same API, independent of source order.
    let mut calls: Vec<_> = links.iter().map(|(_, row)| row.clone()).collect();
    for (callee, row) in alternatives {
        if calls.len() >= 5 {
            break;
        }
        if links.iter().any(|(name, _)| *name == callee) {
            calls.push(row);
        }
    }
    if calls.is_empty() && writes.is_empty() {
        return None;
    }
    let mut out = json!({
        "path":m.source_path, "tables":tables, "members":fields,
        "member_writes":writes, "address_calls":calls,
        "scope":"候选读写不证明同一实例或执行路径，初值不能证明本次读数。"
    });
    let bounds: Vec<_> = limits
        .iter()
        .filter_map(|(name, w)| w.evidence(name))
        .collect();
    if !bounds.is_empty() {
        out["decrement_bounds"] = json!(bounds);
        if compact(&out).ok()?.len() > MAX_REVIEW_TAIL_BYTES {
            out.as_object_mut()?.remove("decrement_bounds");
        }
    }
    if compact(&out).ok()?.len() > MAX_REVIEW_TAIL_BYTES {
        return None;
    }
    if producers.is_empty() {
        paths.attach(raw, &mut out);
        return Some(out);
    }
    let Ok(sites) = symbols::index("c", raw) else {
        paths.attach(raw, &mut out);
        return Some(out);
    };
    let mut comments = BTreeMap::new();
    for name in producers {
        let Some(def) = call_facts::unique_definition(raw, &sites, &m.source_path, name) else {
            continue;
        };
        let body = def.code.join("\n");
        let Some(parsed) = return_facts::parse_c(&body) else {
            continue;
        };
        let Some(names) = free_names(&parsed, &body, name) else {
            continue;
        };
        let mut initializers = Vec::new();
        for decl in &globals {
            let Some(init) = decl.child_by_field_name("declarator") else {
                continue;
            };
            let Some(id) = init.child_by_field_name("declarator") else {
                continue;
            };
            if id.kind() == "identifier"
                && init
                    .child_by_field_name("value")
                    .is_some_and(|v| v.kind() == "number_literal")
                && names.contains(&raw[id.byte_range()])
            {
                let Some(row) = excerpt(raw, *decl, *decl) else {
                    continue;
                };
                if let Some(comment) = decl.prev_named_sibling().filter(|n| {
                    n.kind() == "comment"
                        && n.end_position().row + 1 == decl.start_position().row
                        && n.byte_range().len() <= 600
                        && raw[n.end_byte()..decl.start_byte()].trim().is_empty()
                        && n.prev_named_sibling().map_or(true, |prev| {
                            prev.end_position().row < n.start_position().row
                        })
                }) {
                    comments.insert((name, initializers.len()), comment);
                }
                initializers.push(row);
                if initializers.len() == 6 {
                    break;
                }
            }
        }
        let mut candidate = out.clone();
        candidate["producers"][name] = json!({"definition":location(def.source.start,def.source.end,&body),"file_initializers":initializers});
        if compact(&candidate).ok()?.len() <= MAX_REVIEW_TAIL_BYTES {
            out = candidate;
        }
    }
    // Give direct field evidence priority over comments. Keep both sides
    // or neither. An ambiguous pair is never resolved by source order.
    if pairs.len() == 1 {
        let (reader, writer) = pairs.into_iter().next()?;
        if let Some(pair) = access::pair(cwd, m, reader, writer) {
            let mut candidate = out.clone();
            candidate["field_access"] = pair;
            if compact(&candidate).ok()?.len() <= MAX_REVIEW_TAIL_BYTES {
                out = candidate;
            }
        }
    }
    paths.attach(raw, &mut out);
    // Attach whole documentation comments last so they cannot displace
    // either a definition or its initializers within the evidence budget.
    let mut comments = comments.into_iter().collect::<Vec<_>>();
    comments.sort_by_key(|(_, n)| std::cmp::Reverse(n.byte_range().len()));
    for ((name, index), comment) in comments {
        if out["producers"].get(name).is_none() {
            continue;
        }
        let mut candidate = out.clone();
        candidate["producers"][name]["file_initializers"][index]["preceding_comment"] = location(
            comment.start_position().row + 1,
            comment.end_position().row + 1,
            &raw[comment.byte_range()],
        );
        if compact(&candidate).ok()?.len() <= MAX_REVIEW_TAIL_BYTES {
            out = candidate;
        }
    }
    Some(out)
}

pub(super) struct Reads {
    tables: BTreeSet<String>,
    fields: BTreeSet<String>,
    getters: BTreeSet<(String, String)>,
}

pub(super) fn reads(left: Node<'_>, right: Node<'_>, src: &str) -> Reads {
    let mut getters = BTreeSet::new();
    let mut tables = BTreeSet::new();
    let mut fields = BTreeSet::new();
    for n in [left, right] {
        if let Some(field) = member(n, src) {
            fields.insert(field.to_owned());
        }
        if let Some(args) = n
            .child_by_field_name("arguments")
            .filter(|_| n.kind() == "call_expression")
        {
            let mut cursor = args.walk();
            if args.named_child_count() == 1 {
                if let (Some(base), Some(getter)) = (
                    args.named_child(0).and_then(|a| indexed_address(a, src)),
                    n.child_by_field_name("function")
                        .filter(|f| f.kind() == "identifier"),
                ) {
                    getters.insert((base.to_owned(), src[getter.byte_range()].to_owned()));
                }
            }
            tables.extend(
                args.named_children(&mut cursor)
                    .filter_map(|a| indexed_address(a, src).map(str::to_owned)),
            );
        }
    }
    Reads {
        tables,
        fields,
        getters,
    }
}

// A near spelling is not an alias. Require the exact callee in the
// evidence, without rewriting the candidate or accepting a fuzzy match.
pub(in crate::code2book) fn symbol_conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = identifier_facts::conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = guards::missing_write(m, text) {
        return Some(reason);
    }
    let facts = m.calculation_origins.as_ref()?;
    let calls = facts["address_calls"].as_array()?;
    for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if token.len() < 10 || !token.contains('_') || !identifier(token) {
            continue;
        }
        for row in calls {
            let Some(name) = row["callee"].as_str() else {
                continue;
            };
            if name.len().abs_diff(token.len()) != 1 {
                continue;
            }
            let (long, short) = if name.len() > token.len() {
                (name, token)
            } else {
                (token, name)
            };
            let common = short
                .bytes()
                .zip(long.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            if long.as_bytes()[common + 1..] != short.as_bytes()[common..] {
                continue;
            }
            if m.code
                .iter()
                .chain(
                    m.supporting_evidence
                        .iter()
                        .flat_map(|item| item.code.iter()),
                )
                .any(|line| crate::learn_cite::contains_word(line, token))
                || crate::learn_cite::contains_word(&facts.to_string(), token)
            {
                continue;
            }
            return Some(format!(
                "材料中找不到 {token}。{} 第 {}–{} 行实际调用 {name}，请核对函数名。",
                m.source_path,
                row["start"],
                row.get("end").unwrap_or(&row["start"])
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calculation_origins(raw: &str, m: &Material) -> Option<Value> {
        super::calculation_origins(Path::new("."), raw, m)
    }

    fn material() -> Material {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.question = "如何计算 count？".into();
        m.coverage = Some(
            serde_json::from_value(json!({
                "condition":"当队列中没有剩余对象时","observe":"读取结果","stages":["state"]
            }))
            .unwrap(),
        );
        m.code = "void alloc(void) {\n unsigned count = capacity(&bins[k])\n >> cfg->order[k];\n}"
            .lines()
            .map(str::to_owned)
            .collect();
        m
    }

    #[test]
    fn guarded_decrement_bounds_apply_to_each_claim_with_its_source_line() {
        let mut m = material();
        let raw = "void adjust(void) {\n cfg->order[i] = 3;\n if (cfg->order[k] > 1) {\n cfg->order[k]--;\n }\n}";
        m.calculation_origins = calculation_origins(raw, &m);
        let term = "order（指数）";
        let bad = "启动时被置为 3，失败和低水位时会修为 0 或更大的值。";
        let error = guard_conflict(&m, Some(term), bad).unwrap();
        assert!(
            error.contains("第 4 行") && error.contains("至少为 1"),
            "{error}"
        );
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.terms.insert(term.into(), bad.into());
        draft.explanation = "order 会减到 0。".into();
        draft.notes.insert(42, "order 将会降至零".into());
        draft.recap = "order 递减后为 0".into();
        let errors = article_contract::check_submission(&draft, &m)
            .unwrap_err()
            .reason();
        for field in ["terms.order", "notes.42", "explanation", "recap"] {
            assert!(errors.contains(field), "{errors}");
        }
        for good in [
            "不会减到 0",
            "最低可以减到 1",
            "假设降到 0",
            "是否会降到 0？",
            "size 会被置为 0",
            "order 减少时，count 降至 0",
            "order 会降至 0.9",
            "补货量会降到 0",
            "order 使结果变成 0",
            "order 的计数器被置为 0",
        ] {
            assert!(guard_conflict(&m, Some(term), good).is_none(), "{good}");
        }
    }

    #[test]
    fn decrement_requires_exact_target_direct_branch_and_no_competing_write() {
        let m = material();
        let evidence = |body: &str| {
            let raw = format!("void update(void) {{ cfg->order[i] = 4; {body} }}");
            calculation_origins(&raw, &m).unwrap()["decrement_bounds"].clone()
        };
        let bound = evidence("if (3 <= cfg->order[k]) --cfg->order[k];");
        assert_eq!(bound[0]["min_after_decrement"], 2);
        for body in [
                "if (cfg->order[i] > 1) cfg->order[k]--;",
                "if (cfg->order[k] > 1) {} else cfg->order[k]--;",
                "if (cfg->order[k] > 1) { mutate(); cfg->order[k]--; }",
                "if (cfg->order[k++] > 1) cfg->order[k++]--;",
                "if (cfg->order[k] > 1) cfg->order[k]--; cfg->order[i] = 0;",
                "if (cfg->order[k] > 1) cfg->order[k]--; cfg->order[k]--;",
                "if (cfg->order[k] > 1) cfg->order[k]--; cfg->order[k]++; cfg->order[k]++; cfg->order[k]++; cfg->order[k] = 0;",
            ] {
                assert!(evidence(body).is_null(), "{body}");
            }
    }

    const SOURCE: &str = r#"unsigned limit = 12;
unsigned unrelated = 42;
unsigned size_for(int i) { return limit + i; }
void reset(void) {
    for (int i=0; i<n; i++) {
        unsigned amount = size_for(i);
        init(&bins[i], amount);
    }
    init(&bins[n], 0);
    cfg->order[k] = 1;
    cfg->order[k]++;
    --cfg->order[k];
    other->orders[k] = 4;
    // cfg->order[k] = 99;
    read(&bins[k]);
    init(&other_bins[k], amount);
}"#;

    #[test]
    fn keeps_alternate_paths_and_scopes_file_initializers_to_the_producer() {
        let m = material();
        let evidence = calculation_origins(SOURCE, &m).unwrap();
        assert_eq!(evidence["member_writes"].as_array().unwrap().len(), 3);
        assert_eq!(evidence["member_writes"][0]["start"], 10);
        assert_eq!(evidence["address_calls"][0]["start"], 5);
        assert_eq!(evidence["address_calls"][1]["start"], 9);
        let def = &evidence["producers"]["size_for"];
        assert_eq!(def["definition"]["start"], 3);
        assert_eq!(def["file_initializers"].as_array().unwrap().len(), 1);
        assert_eq!(def["file_initializers"][0]["start"], 1);
        assert!(compact(&evidence).unwrap().len() <= MAX_REVIEW_TAIL_BYTES);
    }

    #[test]
    fn unrelated_readers_cannot_displace_a_producer_or_supply_global_values() {
        let src = SOURCE
            .replace(
                "void reset(void) {",
                &format!("void reset(void) {{\n{}", "read(&bins[k]);\n".repeat(12)),
            )
            .replace(
                "return limit + i;",
                "int unrelated = 4; /* limit */ return unrelated + i;",
            );
        let evidence = calculation_origins(&src, &material()).unwrap();
        assert_eq!(evidence["address_calls"].as_array().unwrap().len(), 2);
        assert_eq!(
            evidence["producers"]["size_for"]["file_initializers"],
            json!([])
        );
    }

    #[test]
    fn only_adjacent_standalone_comments_fit_after_the_definition() {
        for (prefix, keep) in [
            ("/* Number of objects per slab. */\n".to_owned(), true),
            ("/* Unrelated */\n\n".to_owned(), false),
            ("int x; /* unrelated */\n".to_owned(), false),
            (format!("/*{}*/\n", "x".repeat(610)), false),
        ] {
            let facts = calculation_origins(&format!("{prefix}{SOURCE}"), &material()).unwrap();
            let init = &facts["producers"]["size_for"]["file_initializers"][0];
            assert_eq!(init["code"], "unsigned limit = 12;");
            assert_eq!(init.get("preceding_comment").is_some(), keep);
        }
    }

    const PATHS: &str = "void raise(void) { if (safe) cfg->order[k]++; }\nvoid tune(void) {\n if (level > 0) { if (small) raise(); }\n else if (ready) cfg->order[k]--;\n}";

    #[test]
    fn caller_and_local_update_share_an_exact_branch_not_a_runtime_guarantee() {
        let mut m = material();
        m.calculation_origins = calculation_origins(PATHS, &m);
        let facts = m.calculation_origins.as_ref().unwrap();
        let pair = &facts["branch_updates"][0];
        assert_eq!(pair["line"], 3);
        assert_eq!(pair["call_line"], 3);
        assert_eq!(pair["condition"], "(level > 0)");
        assert_eq!(pair["increment_when_true"], true);
        assert_eq!(facts["member_writes"][0]["guards"][0]["must_be_true"], "(safe)");
        let check = |s| guard_conflict(&m, Some("config / order"), s);
        for bad in ["连续空仓时加 1，补到水线以上后减小", "level > 0 时 order 减一", "!(level > 0) 时 order 加一"] {
            assert!(check(bad).unwrap().contains("第 3 行"), "{bad}");
        }
        assert!(guard_conflict(&m, None, "关于 order：raise 每次连续空仓加 1").is_some());
        assert!(check("当 (level > 0) 为假时经第 3 行进入 raise，仅当 safe 时才更新。").is_some());
        assert!(check("当 (level > 0) 为真时走第 4 行的路径。").is_some());
        assert!(check("当 (level > 0) 为真时经第 3 行进入 raise。").is_none());
        assert!(check("当 (level > 0) 为假时走第 4 行的路径。").is_none());
        assert!(check("当 (level > 0) 为假时不会走第 3 行。").is_none());
        let error = check("raise 在其条件满足时对 order 加一").unwrap();
        assert!(error.contains("其条件满足") && error.contains("(safe)"), "{error}");
        assert!(check("level > 0 时不走递减路径").is_none());
        assert!(check("level > 0 时不走递减，但 level > 0 时 order 减一").is_some());
        assert!(check("raise 里的递减有下限").unwrap().contains("位于 tune"));
        assert!(check("tune 中的递增").is_some());
        assert!(check("tune 里的递减有下限").is_none());
        assert!(check("并非 raise 里的递减").is_none());
        assert!(guard_conflict(&m, None, "其他字段在 raise 里的递减").is_none());
        assert!(check("用于控制 order 何时减小").is_none());
        assert!(check("说明 order 什么时候增大").is_none());
        assert!(check("说明何时调整，level > 0 时 order 减一").is_some());
        assert!(check("raise 在 level > 0 时 order 减一").is_some());
        assert!(check("第 3 行 (level > 0)，为真时经调用，在第 1 行满足条件时把 order 加一").is_none());
        assert!(check("第 3 行 (level > 0)，为假时经调用，在第 1 行满足条件时把 order 加一").is_some());
        assert!(check("第 3 行 (level > 0)，为真时经调用，在第 4 行满足条件时把 order 加一").is_some());
        for ok in ["raise 在 safe 时 order 加一", "每次补的货按 2 倍递减", "level > 0 时 order 加一", "!(level > 0) 时 order 减一", "初始为 1，最小为 1", "连续空仓时加 1 吗？", "容量不足时 count 增加"] {
            assert!(check(ok).is_none(), "{ok}");
        }
    }

    #[test]
    fn submission_gate_routes_an_unsupported_branch_to_the_glossary_leaf() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.calculation_origins = calculation_origins(PATHS, &material());
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        draft.terms.insert("order".into(), "指数，连续空仓时加 1".into());
        let failure = article_contract::check_submission(&draft, &m).unwrap_err();
        assert!(failure.rejection().contains("terms.order"));
        assert!(failure.reason().contains("(level > 0)"));
        draft.terms.insert("order".into(), "指数，用于计算右移的位数".into());
        assert!(article_contract::check_submission(&draft, &m).is_ok());
    }

    #[test]
    fn only_complete_rendered_branches_leave_the_prose_task() {
        let facts = calculation_origins(PATHS, &material()).unwrap();
        let mut payload = serde_json::to_value(material()).unwrap();
        payload["calculation_steps"] = json!(calculation_steps::collect(&facts));
        payload["calculation_origins"] = facts;
        let origins = &mut payload["calculation_origins"];
        let other = json!({"start":42,"code":"cfg->order[k] = 1;"});
        origins["member_writes"].as_array_mut().unwrap().push(other.clone());
        origins["decrement_bounds"] = json!([{"field":"order","line":4},{"field":"other","line":22}]);
        let step = toml::from_str("id='write'\nrole='tech_writer'\ntask='{{material}}'").unwrap();
        let mut batch = Batch::start(&payload.to_string(), &step, None).unwrap();
        let state = Arc::make_mut(&mut batch);
        state.example = None;
        assert!(state.local_context().unwrap().contains("branch_updates"));
        state.example = Some(Example {
            example_input: "输入".into(),
            example_result: "输出".into(),
            example_reason: "原因".into(),
        });
        let view: Value = decode(state.local_context().unwrap()).unwrap();
        let writer = &view["calculation_origins"];
        assert!(writer.get("branch_updates").is_none());
        assert_eq!(writer["member_writes"], json!([other]));
        assert_eq!(writer["decrement_bounds"], payload["calculation_origins"]["decrement_bounds"]);
        assert_eq!(view["calculation_steps"][0]["update_functions"], json!({"increment":"raise","decrement":"tune"}));
        assert_eq!(view["calculation_steps"][0]["possible_writers"], json!(["raise", "tune"]));
        assert_eq!(view["calculation_steps"][0]["engine_rendered_section"], "order 的增减条件");
        assert_eq!(view["code"], payload["code"]);
        assert!(guard_conflict(&state.material, Some("order"), "当 (level > 0) 为假时经第 3 行进入 raise。").is_some());

        let mut stale = payload.clone();
        stale["calculation_steps"][0]["steps"][1]["when"] = json!([]);
        assert!(calculation_steps::prose_context(&stale).is_none());
        let guide = payload["calculation_steps"][0].clone();
        payload["calculation_steps"] = json!([guide, guide]);
        assert!(calculation_steps::prose_context(&payload).is_none());
        payload["calculation_steps"] = json!([]);
        assert!(calculation_steps::prose_context(&payload).is_none());
    }

    #[test]
    fn the_two_paths_survive_guide_serialization_and_rendering() {
        let mut m = material();
        let facts = calculation_origins(PATHS, &m).unwrap();
        let guides = calculation_steps::collect(&facts);
        m.calculation_steps = decode(&compact(&guides).unwrap()).unwrap();
        let (mut md, mut html) = (String::new(), String::new());
        calculation_steps::render(&m, &mut md, &mut html);
        assert!(md.contains("order 的增减条件") && md.contains("(level > 0) && (small) && (safe)"));
        assert!(md.contains("!(level > 0) && (ready)"));
        assert!(html.contains("level &gt; 0") && html.contains("加一") && html.contains("减一"));
    }

    #[test]
    fn branch_paths_require_unambiguous_links_and_opposite_updates() {
        for raw in [
            format!("{PATHS}\nvoid also(void) {{ raise(); }}"),
            PATHS.replace("raise();", "indirect();"),
            PATHS.replace("else if", "if"),
            PATHS.replace("k]--", "k]++"),
            PATHS.replace("else if (ready)", "if (level > 0) {} else"),
            PATHS.replace("order[k]--", "order[k]--; cfg->order[k]++"),
        ] {
            assert!(calculation_origins(&raw, &material()).unwrap()["branch_updates"].is_null(), "{raw}");
        }
        let raw = "void tune(void) { if (ready) --cfg->order[k]; else ++cfg->order[k]; }";
        let facts = calculation_origins(raw, &material()).unwrap();
        assert_eq!(facts["branch_updates"][0]["increment_when_true"], false);
        assert!(facts["branch_updates"][0]["call_line"].is_null());
    }

    #[test]
    fn updates_keep_the_function_and_both_sides_of_nested_guards() {
        let facts=calculation_origins("void tune(void) { if (skip) return; else if (active) { if (slots > 1) cfg->order[i]--; } }",&material()).unwrap();
        let write = &facts["member_writes"][0];
        assert_eq!(write["in"], "tune");
        assert_eq!(
            write["guards"],
            json!([
                {"line":1, "must_be_false":"(skip)"},
                {"line":1, "must_be_true":"(active)"},
                {"line":1, "must_be_true":"(slots > 1)"}
            ])
        );
    }

    #[test]
    fn verify_exact_callee_without_rewriting_or_rejecting_known_neighbors() {
        let mut m = material();
        let raw = SOURCE.replace("init(", "initialize_bin(");
        m.calculation_origins = calculation_origins(&raw, &m);
        assert!(symbol_conflict(&m, "调用 initialize_bin").is_none());
        assert!(symbol_conflict(&m, "调用 xinitialize_bin")
            .unwrap()
            .contains("5–8"));
        assert!(symbol_conflict(&m, "调用 initialize_bn").is_some());
        m.code.push("xinitialize_bin();".into());
        assert!(symbol_conflict(&m, "调用 xinitialize_bin").is_none());
    }

    #[test]
    fn skips_ambiguous_definitions_and_disconnected_arguments() {
        let m = material();
        for src in [
            format!("{SOURCE}\nunsigned size_for(int i) {{return 0;}}"),
            SOURCE.replace("bins[i], amount", "bins[i], another"),
            SOURCE.replace("init(&bins[i]", "amount++; init(&bins[i]"),
            SOURCE.replace(
                "return limit",
                &format!("/*{}*/ return limit", "x".repeat(5000)),
            ),
        ] {
            let evidence = calculation_origins(&src, &m).unwrap();
            assert!(evidence.get("producers").is_none());
            assert!(compact(&evidence).unwrap().len() <= MAX_REVIEW_TAIL_BYTES);
        }
        assert!(calculation_origins("void run(void) { x->orders[i]++; }", &m).is_none());
    }
    #[test]
    fn pairs_only_unique_matching_field_accesses_at_the_pinned_revision() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let mut m = material();
        std::fs::write(cwd.join("a.c"), SOURCE).unwrap();
        let getter = "static inline unsigned capacity(bin_t *b) {\n return b->limit;\n}";
        let setter =
            "void init(bin_t *out, unsigned n) {\n check(n);\n out->limit = (unsigned)n;\n}";
        std::fs::write(cwd.join("read.h"), getter).unwrap();
        let pin = |setter: &str| {
            std::fs::write(cwd.join("write.c"), setter).unwrap();
            git(cwd, &["add", "."]).unwrap();
            String::from_utf8(git(cwd, &["write-tree"]).unwrap())
                .unwrap()
                .trim()
                .to_owned()
        };
        m.revision = pin(setter);
        std::fs::write(cwd.join("write.c"), "invalid checkout").unwrap();
        let facts = super::calculation_origins(cwd, SOURCE, &m).unwrap();
        let pair = &facts["field_access"];
        assert_eq!(pair["field"], "limit");
        assert_eq!(pair["read"]["path"], "read.h");
        assert_eq!(pair["read"]["start"], 2);
        assert_eq!(pair["write"]["path"], "write.c");
        assert_eq!(pair["write"]["start"], 3);
        assert!(compact(&facts).unwrap().len() <= MAX_REVIEW_TAIL_BYTES);
        for invalid in [
            setter.replace("limit", "size"),
            setter.replace("bin_t", "other_t"),
            setter.replace("(unsigned)n", "n+1"),
            format!("static {setter}"),
        ] {
            m.revision = pin(&invalid);
            let remaining = super::calculation_origins(cwd, SOURCE, &m).unwrap();
            assert!(remaining.get("field_access").is_none());
            assert!(!remaining["address_calls"].as_array().unwrap().is_empty());
        }
        std::fs::write(cwd.join("ambiguous.h"), getter).unwrap();
        m.revision = pin(setter);
        assert!(super::calculation_origins(cwd, SOURCE, &m)
            .unwrap()
            .get("field_access")
            .is_none());
    }
}
