//! Conditional source-level results for explicit calls in prose. Never run
//! user code or infer that a particular input reaches a real entry point.
use super::*;
use argument_paths::children;
pub(in crate::code2book) mod comparison;

// Keep a named grandparent distinct from fixed arguments of the direct
// caller. Both edges must be visible in the pinned file, and the middle
// edge must actually occur in a cited window.
pub(in crate::code2book) fn upstream(m: &Material, raw: &str) -> Vec<SupportingEvidence> {
    let Some(c) = &m.coverage else {
        return Vec::new();
    };
    if graph_language(&m.source_path).ok() != Some("c") || m.supporting_evidence.is_empty() {
        return Vec::new();
    }
    let Ok(sites) = symbols::index("c", raw) else {
        return Vec::new();
    };
    let mut hints = vec![&m.question, &c.condition, &c.observe];
    if let Some(other) = &c.contrast {
        hints.extend([&other.condition, &other.observe]);
    }
    let mut bridges = BTreeSet::new();
    for middle in m
        .supporting_evidence
        .iter()
        .map(|e| &e.source)
        .filter(|s| s.path == m.source_path && s.symbol != m.symbol)
    {
        let Some(owner) = defining_site(&sites, middle) else {
            continue;
        };
        if sites.iter().any(|call| {
            owner.contains_call(call)
                && call.name == m.symbol
                && middle.start <= call.start
                && call.end <= middle.end
        }) {
            bridges.insert(middle.symbol.as_str());
        }
    }
    if bridges.is_empty() {
        return Vec::new();
    }
    // Bound candidate lookups even when a shared helper has many callers.
    let mut result = Vec::new();
    let mut budget = 4096usize;
    for parent in sites
        .iter()
        .filter(|s| {
            s.kind == Kind::Definition
                && s.name != m.symbol
                && identifier(&s.name)
                && hints
                    .iter()
                    .any(|hint| crate::learn_cite::contains_word(hint, &s.name))
        })
        .take(16)
    {
        if m.supporting_evidence
            .iter()
            .any(|e| e.source.symbol == parent.name)
            || !sites
                .iter()
                .any(|call| parent.contains_call(call) && bridges.contains(call.name.as_str()))
        {
            continue;
        }
        let Some(def) = call_facts::unique_definition(raw, &sites, &m.source_path, &parent.name)
        else {
            continue;
        };
        let Ok(encoded) = compact(&def) else { continue };
        let Some(left) = budget.checked_sub(encoded.len() + 1) else {
            continue;
        };
        budget = left;
        result.push(def);
        if result.len() == 2 {
            break;
        }
    }
    result
}

type Locals = BTreeMap<String, i32>;

fn literal(text: &str) -> Option<i32> {
    match text {
        "true" => Some(1),
        "false" => Some(0),
        _ => {
            let n = text.parse::<i32>().ok()?;
            (n.to_string() == text && (-32767..=32767).contains(&n)).then_some(n)
        }
    }
}

fn convert(ty: &str, value: i32) -> Option<i32> {
    match ty {
        "int" => Some(value),
        "bool" | "_Bool" => Some(i32::from(value != 0)),
        _ => None,
    }
}

struct Proof<'a> {
    material: &'a Material,
    helpers: &'a [SupportingEvidence],
    remaining: u8,
    trace: Option<comparison::Trace>,
    exits: Vec<(std::ops::RangeInclusive<usize>, String)>,
}

impl Proof<'_> {
    fn call(&mut self, name: &str, args: &[i32], path: Option<&str>) -> Option<i32> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let m = self.material;
        let mut windows = std::iter::once((&m.source_path, &m.symbol, m.start_line, &m.code))
            .chain(
                m.supporting_evidence
                    .iter()
                    .chain(&m.upstream_sources)
                    .chain(self.helpers)
                    .map(|e| (&e.source.path, &e.source.symbol, e.source.start, &e.code)),
            )
            .filter(|(_, symbol, _, _)| symbol.as_str() == name);
        let (file, _, start, code) = windows.next()?;
        if windows.next().is_some()
            || path.is_some_and(|p| p != file)
            || graph_language(file).ok()? != "c"
        {
            return None;
        }
        let raw = code.join("\n");
        let tree = parse_c(&raw)?;
        let function = definition(&tree, &raw, name)?;
        let decl = function.child_by_field_name("declarator")?;
        if decl.kind() != "function_declarator"
            || decl.child_by_field_name("declarator")?.kind() != "identifier"
        {
            return None;
        }
        let ty = &raw[function.child_by_field_name("type")?.byte_range()];
        let mut params = argument_paths::parameters(function)?;
        if params.len() == 1 && &raw[params[0].byte_range()] == "void" {
            params.clear();
        }
        if args.len() != params.len() {
            return None;
        }
        let mut locals = Locals::new();
        for (param, &arg) in params.into_iter().zip(args) {
            let id = param.child_by_field_name("declarator")?;
            let ty = &raw[param.child_by_field_name("type")?.byte_range()];
            let arg = if let Some(trace) = &mut self.trace {
                trace.argument(name, &raw[id.byte_range()], arg)
            } else {
                arg
            };
            if id.kind() != "identifier"
                || locals
                    .insert(raw[id.byte_range()].into(), convert(ty, arg)?)
                    .is_some()
            {
                return None;
            }
        }
        if let Some(trace) = &mut self.trace {
            trace.enter(name, &locals)?;
        }
        let mut frame = Frame {
            name,
            raw: &raw,
            file,
            locals,
        };
        for mut stmt in children(function.child_by_field_name("body")?)? {
            match stmt.kind() {
                "declaration" => {
                    let parts = children(stmt)?;
                    let [kind, init] = parts.as_slice() else {
                        return None;
                    };
                    if init.kind() != "init_declarator" {
                        return None;
                    }
                    let id = init.child_by_field_name("declarator")?;
                    if id.kind() != "identifier" || frame.locals.contains_key(&raw[id.byte_range()])
                    {
                        return None;
                    }
                    let value = frame.expr(self, init.child_by_field_name("value")?, 12)?;
                    frame.locals.insert(
                        raw[id.byte_range()].into(),
                        convert(&raw[kind.byte_range()], value)?,
                    );
                    continue;
                }
                "if_statement" => {
                    if stmt.child_by_field_name("alternative").is_some() {
                        return None;
                    }
                    let taken = frame.expr(self, stmt.child_by_field_name("condition")?, 12)? != 0;
                    if let Some(trace) = &mut self.trace {
                        trace.branch(name, start.checked_add(stmt.start_position().row)?, taken)?;
                    }
                    if !taken {
                        continue;
                    }
                    stmt = stmt.child_by_field_name("consequence")?;
                    if stmt.kind() == "compound_statement" {
                        let body = children(stmt)?;
                        let [one] = body.as_slice() else { return None };
                        stmt = *one;
                    }
                }
                _ => {}
            }
            if stmt.kind() != "return_statement" {
                return None;
            }
            let parts = children(stmt)?;
            let [value] = parts.as_slice() else {
                return None;
            };
            let result = convert(ty, frame.expr(self, *value, 12)?)?;
            let line = start.checked_add(stmt.start_position().row)?;
            let end = start.checked_add(stmt.end_position().row)?;
            if let Some(trace) = &mut self.trace {
                trace.returns.insert(name.to_owned(), line);
            }
            let shown = if ty == "int" {
                result.to_string()
            } else {
                (result != 0).to_string()
            };
            let inputs = args
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            self.exits.push((
                line..=end,
                format!("{name}({inputs})（{file}:{line}）返回 {shown}"),
            ));
            return Some(result);
        }
        None
    }
}

struct Frame<'a> {
    name: &'a str,
    raw: &'a str,
    file: &'a str,
    locals: Locals,
}

impl Frame<'_> {
    fn expr(&self, proof: &mut Proof<'_>, node: Node<'_>, depth: u8) -> Option<i32> {
        let next = depth.checked_sub(1)?;
        let node = unparen(node)?;
        let text = &self.raw[node.byte_range()];
        let field = |key: &str| node.child_by_field_name(key);
        match node.kind() {
            "number_literal" | "true" | "false" => literal(text),
            "identifier" => self.locals.get(text).copied(),
            "call_expression" => {
                let name = field("function")?;
                if name.kind() != "identifier"
                    || self.locals.contains_key(&self.raw[name.byte_range()])
                {
                    return None;
                }
                let nodes = children(field("arguments")?)?;
                if self.raw[name.byte_range()] == proof.material.symbol {
                    if let Some(trace) = &mut proof.trace {
                        trace.forward(self.name, &nodes, self.raw)?;
                    }
                }
                let args = nodes
                    .into_iter()
                    .map(|arg| self.expr(proof, arg, next))
                    .collect::<Option<Vec<_>>>()?;
                proof.call(&self.raw[name.byte_range()], &args, Some(self.file))
            }
            "unary_expression" => {
                let value = self.expr(proof, field("argument")?, next)?;
                match &self.raw[field("operator")?.byte_range()] {
                    "!" => Some(i32::from(value == 0)),
                    "-" => Some(-value),
                    _ => None,
                }
            }
            "binary_expression" => {
                let a = self.expr(proof, field("left")?, next)?;
                let b = self.expr(proof, field("right")?, next)?;
                let value = match &self.raw[field("operator")?.byte_range()] {
                    "+" => a + b,
                    "-" => a - b,
                    "*" => a * b,
                    "<" => i32::from(a < b),
                    ">" => i32::from(a > b),
                    "<=" => i32::from(a <= b),
                    ">=" => i32::from(a >= b),
                    "==" => i32::from(a == b),
                    "!=" => i32::from(a != b),
                    _ => return None,
                };
                (-32767..=32767).contains(&value).then_some(value)
            }
            _ => None,
        }
    }
}

pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = comparison::conflict(m, text) {
        return Some(reason);
    }
    if !text.contains("返回") || !text.contains('(') {
        return None;
    }
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:对照调用|调用函数|调用)?\s*`?([a-zA-Z_][a-zA-Z_0-9]*)\s*\(([^()]{0,96})\)`?\s*",
            r"(?:在第\s*([1-9][0-9]{0,8})\s*行\s*)?",
            r"(?:(?:会|直接|应当|应该|应|将)?返回(?:值为|值是)?|的返回值(?:为|是))\s*(-?[0-9]+|true|false)$"
        ))
        .unwrap()
    });
    text.split(['。', '；', ';', '\n'])
        .filter(|s| {
            !s.contains(['？', '?', '“', '”', '「', '」', '"'])
                && !["假设", "假如", "如果", "若把", "若将"]
                    .iter()
                    .any(|word| s.contains(word))
        })
        .flat_map(|s| s.split('，').map(move |clause| (s, clause)))
        .find_map(|(sentence, clause)| {
            let hit = CLAIM.captures(clause.trim())?;
            // Only a complete inline call may be marked as code. Do not
            // interpret a quoted assertion or a fragment of a code block.
            if sentence.contains('`')
                && (clause.matches('`').count() != 2 || sentence.matches('`').count() != 2)
            {
                return None;
            }
            let args = if hit[2].trim().is_empty() {
                Vec::new()
            } else {
                hit[2]
                    .split(',')
                    .map(|s| literal(s.trim()))
                    .collect::<Option<Vec<_>>>()?
            };
            let claimed = literal(&hit[4])?;
            let mut proof = Proof {
                material: m,
                helpers: &[],
                remaining: 6,
                trace: None,
                exits: Vec::new(),
            };
            let stated_line = hit.get(3).and_then(|n| n.as_str().parse::<usize>().ok());
            let Some(value) = proof.call(&hit[1], &args, None) else {
                // A helper outside the excerpt can prevent local evaluation.
                // The pinned branch proof already resolved its linkage.
                let Some(worked_example::Proof::Branch(prediction)) = &m.branch_prediction else {
                    return None;
                };
                if m.experiment.is_some()
                    || hit[1] != m.symbol
                    || hit[2].contains("true")
                    || hit[2].contains("false")
                {
                    return None;
                }
                let (line, result) = prediction.known_exit(&hit[1], &args)?;
                // A literal return can span multiple lines. Only contradict a
                // position when it identifies the other proven exit.
                let opposite = stated_line.is_some_and(|n| {
                    n != line
                        && prediction
                            .return_sites()
                            .is_some_and(|sites| n == sites.early || n == sites.terminal)
                });
                return (opposite || claimed != result).then(|| {
                    format!(
                        "按固定源码推演，{}({}) 在 {}:{line} 返回 {result}。请核对“{}”的返回值和位置。",
                        &hit[1], hit[2].trim(), m.source_path, clause.trim()
                    )
                });
            };
            let wrong_line = stated_line.is_some_and(|line| {
                proof
                    .exits
                    .last()
                    .is_some_and(|(span, _)| !span.contains(&line))
            });
            if !wrong_line && value == claimed {
                return None;
            }
            let trace = proof
                .exits
                .into_iter()
                .map(|(_, description)| description)
                .collect::<Vec<_>>()
                .join("，");
            Some(format!(
                "按固定源码推演，{trace}。请核对“{}”的返回值和位置。",
                clause.trim()
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.source_path = "unit.c".into();
        m.start_line = 30;
        m.symbol = "run".into();
        m.code = [
            "int run(void) {",
            " int n = diff(12, 4);",
            " if (n < 0) return 1;",
            " return 0;",
            "}",
        ]
        .map(String::from)
        .to_vec();
        m.supporting_evidence=serde_json::from_value(json!([
            {"source":{"path":"unit.c","symbol":"diff","start":20,"end":25},
             "code":["static int diff(int a, int b) {"," if (!valid(a,b)) {","  return -1;"," }"," return a-b;","}"]},
            {"source":{"path":"unit.c","symbol":"valid","start":10,"end":14},
             "code":["static bool valid(int max, int n) {"," if (n <= 0)","  return false;"," return n <= max;","}"]}
        ])).unwrap();
        m
    }
    #[test]
    fn propagates_arguments_guards_and_signed_results() {
        let mut m = material();
        for (claim, site) in [
            ("run() 返回 1。", "unit.c:33"),
            (
                "对照此输入，valid(12, 4) 在第 12 行返回 true，继续检查。",
                "unit.c:13",
            ),
            ("diff(12, 0) 在第 22 行返回 8。", "unit.c:22"),
            ("diff(12, 4) 返回 -1", "unit.c:24"),
            ("diff(12, 0) 返回 12", "unit.c:22"),
            ("diff(12, 13) 返回 1", "unit.c:22"),
            ("diff(12, 12) 返回 -1", "unit.c:24"),
            ("valid(12, 4) 返回 false", "unit.c:13"),
            ("valid(12, -1) 返回 true", "unit.c:12"),
        ] {
            let error = article_contract::locations::conflict(&m, claim)
                .unwrap_or_else(|| panic!("{claim}"));
            assert!(error.contains(site), "{error}");
        }
        let trace = conflict(&m, "run() 返回 1").unwrap();
        assert!(
            trace.contains("unit.c:13") && trace.contains("unit.c:24"),
            "{trace}"
        );
        m.code[1] = " int n = diff(12, 0);".into();
        assert!(conflict(&m, "run() 返回 0").unwrap().contains("unit.c:32"));
        assert!(conflict(&m, "run() 返回 1").is_none());
    }
    #[test]
    fn incomplete_or_ambiguous_evidence_is_not_a_contradiction() {
        let mut m = material();
        for ok in [
            "diff(12, 4) 返回 8",
            "valid(12,4) 在第 13 行返回 true。",
            "若输出有误，diff(12,4) 返回 2，是真的吗？",
            "valid(12, 4) 返回 true",
            "diff(12, 0) 返回 -1",
            "diff(12, 12) 返回 0",
            "run() 返回 0",
            "diff(12,4) 返回 0？",
            "假设 diff(12,4) 返回 0",
            "diff(012,4) 返回 0",
            "diff(12,x) 返回 1",
            "diff(12) 返回 0",
            "diff(12,4) 返回 0 + 8",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
        let check = |m: &Material| assert!(conflict(m, "run() 返回 9").is_none());
        for line in [
            " int n = run();",
            " int n = 32767 + 1;",
            " int n = global;",
            " int n = (*fp)(1);",
            " unsigned n = 1;",
            " int n = diff(12,4), x = 1;",
            " int n = ;",
        ] {
            m.code[1] = line.into();
            check(&m);
        }
        let mut m = material();
        m.supporting_evidence[1].source.path = "other.c".into();
        check(&m);
        m.supporting_evidence[1].source.path = "unit.c".into();
        let other =
            serde_json::from_value(serde_json::to_value(&m.supporting_evidence[1]).unwrap())
                .unwrap();
        m.supporting_evidence.push(other);
        check(&m);
        m.supporting_evidence.truncate(1);
        check(&m);
    }

    #[test]
    fn pinned_grandparent_is_separate_from_direct_caller_arguments() {
        let mut m = material();
        let leaf = m.supporting_evidence.pop().unwrap();
        let mut lines = vec![String::new(); 34];
        lines[9..14].clone_from_slice(&leaf.code);
        lines[19..25].clone_from_slice(&m.supporting_evidence[0].code);
        lines[29..34].clone_from_slice(&m.code);
        let raw = lines.join("\n");
        m.symbol = leaf.source.symbol;
        m.start_line = 10;
        m.code = leaf.code;
        m.coverage=Some(serde_json::from_value(json!({"stages":["branch"],"condition":"判断输入","observe":"检查结果","contrast":{"condition":"拒绝","observe":"run 的退出码"}})).unwrap());
        let before = compact(&m).unwrap();
        m.upstream_sources = upstream(&m, &raw);
        assert_eq!(m.upstream_sources.len(), 1);
        assert_eq!(m.upstream_sources[0].source.start, 30);
        assert_eq!(compact(&m).unwrap(), before);
        assert!(conflict(&m, "run() 返回 1").unwrap().contains("unit.c:33"));
        assert!(upstream(&m, &raw.replace("diff(12, 4)", "other(12, 4)")).is_empty());
        m.supporting_evidence[0].source.start = 22;
        assert!(upstream(&m, &raw).is_empty());
    }

    fn contrast_material() -> Material {
        let mut m = material();
        let leaf = m.supporting_evidence.pop().unwrap();
        m.upstream_sources.push(SupportingEvidence {
            source: Source {
                path: m.source_path.clone(),
                symbol: m.symbol.clone(),
                start: 30,
                end: 34,
                definition: None,
            },
            code: std::mem::take(&mut m.code),
        });
        m.symbol = leaf.source.symbol;
        m.start_line = 10;
        m.code = leaf.code;
        m.coverage=Some(serde_json::from_value(json!({
            "stages":["branch"], "condition":"传入 max=12、n=4，正常", "observe":"返回",
            "contrast":{"condition":"传入 max=12、n=0（或任一 n<=0 的值），拒绝","observe":"run 的退出码"}
        })).unwrap());
        m
    }

    #[test]
    fn compares_reached_branches_and_distinct_returns_across_frames() {
        let mut m = contrast_material();
        let check = |m: &Material| {
            let facts = json!(comparison::derive(m).unwrap());
            assert_eq!(facts["changed_branches"], json!([11, 21, 32]));
            assert_eq!(facts["original_only_returns"], json!([13, 24, 33]));
            assert_eq!(facts["hypothetical_only_returns"], json!([12, 22, 32]));
            let error=article_contract::locations::conflict(m,"两组输入只改变 valid 第 11 行和 diff 第 21 行的分支走向，其余行按上述顺序照常执行。").unwrap();
            assert!(
                error.contains("run 第 32 行") && error.contains("12、22、32"),
                "{error}"
            );
            for ok in [
                "两组输入只改变 valid 第 11 行、diff 第 21 行和 run 第 32 行的分支走向。",
                "两组输入只改变 valid 第 11 行的分支走向？",
                "在 valid 内，两组输入只改变 valid 第 11 行的分支走向。",
            ] {
                assert!(conflict(m, ok).is_none(), "{ok}");
            }
        };
        check(&m);
        // The middle function's argument order and names need not match the leaf.
        m.upstream_sources[0].code[1] = " int n = diff(4, 12);".into();
        m.supporting_evidence[0].code[1] = " if (!valid(b,a)) {".into();
        // 4 - 12 and -1 are both negative. The caller takes the same arm.
        let facts = json!(comparison::derive(&m).unwrap());
        assert_eq!(facts["changed_branches"], json!([11, 21]));
        assert!(
            conflict(
                &m,
                "两组输入只改变 valid 第 11 行和 diff 第 21 行的分支走向。"
            )
            .is_none()
        );
        m.supporting_evidence[0].code[4] = " return b-a;".into();
        check(&m);
    }

    #[test]
    fn named_and_positional_inputs_produce_the_same_trace() {
        let mut m = contrast_material();
        let expected = json!(comparison::derive(&m).unwrap());
        let c = m.coverage.as_mut().unwrap();
        c.condition = "调用 valid(12, 4)，观察分支".into();
        c.contrast.as_mut().unwrap().condition = "valid(12, 0)".into();
        assert_eq!(json!(comparison::derive(&m).unwrap()), expected);
        for invalid in [
            "other(12,0)",
            "valid(12)",
            "valid(12,0,1)",
            "valid(12,0)+1",
            "valid(12, 0x0)",
            "n=0,other=12",
            "valid(0, 12 + 1)",
        ] {
            m.coverage
                .as_mut()
                .unwrap()
                .contrast
                .as_mut()
                .unwrap()
                .condition = invalid.into();
            assert!(comparison::derive(&m).is_none(), "{invalid}");
        }
    }

    #[test]
    fn qualified_calls_preserve_the_reviewed_values_in_branch_examples() {
        let mut m = material();
        let middle = m.supporting_evidence.remove(0);
        m.code = middle.code;
        m.symbol = middle.source.symbol;
        m.start_line = middle.source.start;
        m.coverage = Some(
            serde_json::from_value(json!({
                "stages":["branch","result"],
                "condition":"以 a=12、b=13 调用 diff，检查失败路径", "observe":"拒绝",
                "contrast":{"condition":"以 b=4、a=12 调用 diff，检查成功路径", "observe":"放行"}
            }))
            .unwrap(),
        );
        let data = ComparisonInputs::examples_for(&m).unwrap();
        assert_eq!(data["source"], "reviewed_inputs");
        assert_eq!(data["examples"][0]["return"], -1);
        assert_eq!(data["examples"][1]["return"], 8);
    }

    #[test]
    fn independent_branch_examples_require_a_proven_flip_and_stay_out_of_coverage() {
        let mut m = material();
        let middle = m.supporting_evidence.remove(0);
        m.code = middle.code;
        m.symbol = middle.source.symbol;
        m.start_line = middle.source.start;
        m.coverage = Some(
            serde_json::from_value(json!({
                "stages":["branch"], "condition":"输入超过上限", "observe":"拒绝",
                "contrast":{"condition":"输入有效", "observe":"放行"}
            }))
            .unwrap(),
        );
        let before = compact(&m).unwrap();
        let pair = ComparisonInputs::probe(&m).unwrap();
        let data = pair.examples(&m).unwrap();
        assert_eq!(data["source"], "independent_ast_examples");
        let examples = data["examples"].as_array().unwrap();
        assert_eq!(examples.len(), 2);
        let mut outcomes = BTreeSet::new();
        for row in examples {
            let a = row["args"]["a"].as_i64().unwrap();
            let b = row["args"]["b"].as_i64().unwrap();
            let rejected = b <= 0 || b > a;
            outcomes.insert(rejected);
            assert_eq!(row["branches"]["21"][1], rejected);
            assert_eq!(row["return"], if rejected { -1 } else { a - b });
        }
        assert_eq!(outcomes.len(), 2);
        assert_eq!(before, compact(&m).unwrap());
        m.coverage.as_mut().unwrap().case_id = Some("fixed".into());
        assert!(ComparisonInputs::probe(&m).is_none());
        m.coverage.as_mut().unwrap().case_id = None;
        let helper = m.supporting_evidence.pop().unwrap();
        assert!(ComparisonInputs::probe(&m).is_none());
        let local = json!({"via":"valid", "definition":helper});
        m.local_call_context.push(local.clone());
        assert_eq!(ComparisonInputs::examples_for(&m).unwrap(), data);
        m.local_call_context.push(local);
        assert!(ComparisonInputs::probe(&m).is_none());
        m.local_call_context.pop();
        let mut partial = helper;
        partial.code.truncate(1);
        partial.source.end = partial.source.start;
        m.supporting_evidence.push(partial);
        assert!(ComparisonInputs::probe(&m).is_none());
    }

    #[test]
    fn uncertain_or_unbound_contrasts_do_not_supply_evidence() {
        for input in [
            "max=12、n<=0",
            "max=12、n=0+1",
            "max=12、n=0、n=4",
            "max=12",
            "max=12、n=4",
            "max=12、n=010",
        ] {
            let mut m = contrast_material();
            m.coverage
                .as_mut()
                .unwrap()
                .contrast
                .as_mut()
                .unwrap()
                .condition = input.into();
            assert!(comparison::derive(&m).is_none(), "{input}");
        }
        let mut m = contrast_material();
        m.upstream_sources[0].code[1] = " int n = diff(12, 3);".into();
        assert!(comparison::derive(&m).is_none());
        m.upstream_sources[0].code[1] = " int n = diff(12, 4) + diff(12, 4);".into();
        assert!(comparison::derive(&m).is_none());
        m.upstream_sources[0].code[1] = " int n = diff(12, 4);".into();
        m.supporting_evidence[0].code[1] = " if (!valid(a,b+0)) {".into();
        assert!(comparison::derive(&m).is_none());
    }
}
