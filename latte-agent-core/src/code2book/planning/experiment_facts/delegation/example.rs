//! Evaluate integer comparisons feeding two literal returns through pure calls.
//! These are predictions for an approved call, never measurements.
use super::*;
mod entry;

pub(super) struct Shape {
    names: Vec<String>,
    negated: bool,
    exits: [(usize, i32); 2],
}

fn literal(raw: &str, mut stmt: Node<'_>) -> Option<(usize, i32)> {
    if stmt.kind() == "compound_statement" {
        let items = children(stmt)?;
        let [one] = items.as_slice() else { return None };
        stmt = *one;
    }
    if stmt.kind() != "return_statement" {
        return None;
    }
    let items = children(stmt)?;
    let [expr] = items.as_slice() else {
        return None;
    };
    let number = &raw[expr.byte_range()];
    if expr.kind() != "number_literal" || (number.len() > 1 && number.starts_with('0')) {
        return None;
    }
    Some((
        stmt.start_position().row + 1,
        i32::from(number.parse::<i16>().ok()?),
    ))
}

pub(super) fn integer_function(raw: &str, node: Node<'_>) -> Option<Vec<String>> {
    if &raw[node.child_by_field_name("type")?.byte_range()] != "int"
        || node.child_by_field_name("declarator")?.kind() != "function_declarator"
    {
        return None;
    }
    parameters(node)?
        .into_iter()
        .map(|param| {
            let id = param.child_by_field_name("declarator")?;
            (id.kind() == "identifier"
                && &raw[param.child_by_field_name("type")?.byte_range()] == "int")
                .then(|| raw[id.byte_range()].to_owned())
        })
        .collect()
}

pub(super) fn shape(raw: &str, caller: Node<'_>, code: &str, callee: Node<'_>) -> Option<Shape> {
    let names = integer_function(raw, caller)?;
    integer_function(code, callee)?;
    let items = children(caller.child_by_field_name("body")?)?;
    let [test, fallback] = items.as_slice() else {
        return None;
    };
    if test.child_by_field_name("alternative").is_some() {
        return None;
    }
    let condition = plain(test.child_by_field_name("condition")?)?;
    Some(Shape {
        names,
        negated: condition.kind() == "unary_expression",
        exits: [
            literal(raw, *fallback)?,
            literal(raw, test.child_by_field_name("consequence")?)?,
        ],
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::code2book) struct Prediction {
    call: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::code2book) entry_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    entry_via: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(in crate::code2book) entry_sites: Vec<Source>,
    parameters: BTreeMap<String, i64>,
    comparison: String,
    comparison_site: String,
    comparison_value: bool,
    guard_line: usize,
    negated: bool,
    taken: bool,
    return_line: usize,
    result: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contrast: Option<Contrast>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Contrast {
    parameter: String,
    from: i64,
    to: i64,
    arguments: Vec<i64>,
    comparison: String,
    taken: bool,
    return_line: usize,
    result: i32,
}

// A read-only view over the exact call selected by the claim. The contrast
// changes one binding and has its own branch and exit, never the main result.
pub(in crate::code2book) struct VerifiedCase<'a> {
    bindings: &'a BTreeMap<String, i64>,
    changed: Option<&'a Contrast>,
    pub guard_line: usize,
    pub taken: bool,
    pub return_line: usize,
    pub result: i32,
}

impl VerifiedCase<'_> {
    pub(in crate::code2book) fn binding(&self, name: &str) -> Option<i64> {
        let original = *self.bindings.get(name)?;
        match self.changed.filter(|c| c.parameter == name) {
            Some(c) => (original == c.from).then_some(c.to),
            None => Some(original),
        }
    }
}

fn compare(a: i64, op: &str, b: i64) -> Option<bool> {
    Some(match op {
        "==" => a == b,
        "!=" => a != b,
        "<" => a < b,
        ">" => a > b,
        "<=" => a <= b,
        ">=" => a >= b,
        _ => return None,
    })
}

fn invocation(symbol: &str, args: &[i64]) -> String {
    format!(
        "{}({})",
        symbol,
        args.iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

impl Shape {
    // At a scalar comparison the only boundaries are equality and its
    // neighbours. Try the left operand first, then the right at int limits.
    fn contrast(&self, g: &Guard<'_>, args: &[i64], taken: bool) -> Option<Contrast> {
        let left = self.names.iter().position(|name| name == &g.a)?;
        let right = self.names.iter().position(|name| name == &g.b)?;
        for (index, fixed) in [(left, right), (right, left)] {
            let boundary = args[fixed];
            for to in [boundary, boundary + 1, boundary - 1] {
                if to == args[index] || !(-32767..=32767).contains(&to) {
                    continue;
                }
                let mut arguments = args.to_vec();
                arguments[index] = to;
                let (a, b) = (arguments[left], arguments[right]);
                let other = compare(a, &g.op, b)? ^ self.negated;
                if other == taken {
                    continue;
                }
                let (return_line, result) = self.exits[usize::from(other)];
                return Some(Contrast {
                    parameter: self.names[index].clone(),
                    from: args[index],
                    to,
                    arguments,
                    comparison: format!("{a} {} {b}", g.op),
                    taken: other,
                    return_line,
                    result,
                });
            }
        }
        None
    }
}

impl Prediction {
    // A parent lesson may cite the guard's owner, without naming the leaf.
    // Only expand the exact path proven by the same resolver used for examples.
    pub(in crate::code2book) fn forwarding_path<'a>(
        src: &Source,
        raw: &'a str,
    ) -> Option<Vec<&'a str>> {
        let g = guard(src, raw, |_, _| None)?;
        if g.conditional || g.shape.is_none() || g.forwarding.is_empty() {
            return None;
        }
        Some(std::iter::once(g.name).chain(g.forwarding).collect())
    }

    // A numeric question ("...返回 3 吗？") is not a claim. Only match
    // an explicit leading call and a definite result at a title boundary.
    pub(in crate::code2book) fn title_conflict<'a>(
        src: &Source,
        title: &str,
        load: impl FnOnce() -> Option<&'a str>,
    ) -> Option<String> {
        static RESULT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^\s*(?:[：:]\s*)?(?:为何|为什么|如何)?\s*(?:会)?返回(?:值为|值是|了)?\s*(-?[0-9]+)\s*(?:$|[：:，,。]|的路径$)").unwrap()
        });
        if !src.path.ends_with(".c") || src.symbol.is_empty() {
            return None;
        }
        let tail = title
            .trim_start()
            .strip_prefix(&src.symbol)?
            .trim_start()
            .strip_prefix('(')?;
        let (_, suffix) = tail.split_once(')')?;
        let claim = RESULT.captures(suffix)?[1].parse::<i64>().ok()?;
        let args = article_contract::primary_call::arguments(tail)?;
        let proof = Self::evaluate(src, load()?, &args, |_, _| None)?;
        (claim != i64::from(proof.result)).then(|| format!(
            "标题中的 {} 返回值写成了 {claim}。{} 比较 {}，按 {}:{} 应返回 {}，请同步核对问题和实验",
            proof.call, proof.comparison_site, proof.comparison, src.path, proof.return_line, proof.result
        ))
    }

    pub(in crate::code2book) fn derive(
        cwd: &Path,
        book: &Book,
        article: &Article,
        m: &Material,
        raw: &str,
    ) -> Option<Self> {
        let src = &article.source;
        if !src.path.ends_with(".c") || m.coverage.is_none() {
            return None;
        }
        let mut paths = argument_paths::Paths::new(cwd, &book.revision);
        let (args, entry) = match article_contract::primary_call::derive(m) {
            Some(call) => (call.arguments, None),
            None => {
                let (args, trace) = entry::select(cwd, book, article, m, raw, &mut paths)?;
                (args, Some(trace))
            }
        };
        let mut prediction = Self::evaluate(src, raw, &args, |name, line| {
            let mut target: Option<&Source> = None;
            let mut path = None;
            for candidate in outline_articles(&book.outline)
                .flat_map(|a| std::iter::once(&a.source).chain(&a.supporting_sources))
                .filter(|s| s.symbol == name)
            {
                if path
                    .replace(&candidate.path)
                    .is_some_and(|p| p != &candidate.path)
                {
                    return None;
                }
                if candidate.definition.is_none() {
                    if target.is_some_and(|old| old != candidate) {
                        return None;
                    }
                    target = Some(candidate);
                }
            }
            let target = target?;
            let (code, node) = paths.cited_guard(&src.path, line, target)?;
            if node.start_position().row + 1 != target.start
                || node.end_position().row + 1 != target.end
            {
                return None;
            }
            Some((target.clone(), code, node))
        })?;
        if let Some(trace) = entry {
            prediction.entry_line = Some(trace.line);
            prediction.entry_via = trace.via;
            prediction.entry_sites = trace.sites;
        }
        Some(prediction)
    }

    fn evaluate<'a>(
        src: &Source,
        raw: &str,
        args: &[i64],
        external: impl FnOnce(&str, usize) -> Option<External<'a>>,
    ) -> Option<Self> {
        let mut owner = src.clone();
        if let Some(span) = &src.definition {
            owner.start = span.start;
            owner.end = span.end;
        }
        let g = guard(&owner, raw, external)?;
        let shape = g.shape.as_ref()?;
        if g.conditional
            || args.len() != shape.names.len()
            || args.iter().any(|a| !(-32767..=32767).contains(a))
        {
            return None;
        }
        let parameters: BTreeMap<_, _> = shape
            .names
            .iter()
            .cloned()
            .zip(args.iter().copied())
            .collect();
        if parameters.len() != args.len() {
            return None;
        }
        let (a, b) = (*parameters.get(&g.a)?, *parameters.get(&g.b)?);
        let comparison_value = compare(a, &g.op, b)?;
        let taken = comparison_value ^ shape.negated;
        let (return_line, result) = shape.exits[usize::from(taken)];
        if !(src.start..=src.end).contains(&return_line) {
            return None;
        }
        Some(Self {
            call: invocation(&src.symbol, args),
            entry_line: None,
            entry_via: Vec::new(),
            entry_sites: Vec::new(),
            contrast: shape.contrast(&g, args, taken),
            parameters,
            comparison: format!("{a} {} {b}", g.op),
            comparison_site: if let Some((leaf, middle)) = g.forwarding.split_last() {
                let chain = std::iter::once(g.name)
                    .chain(middle.iter().copied())
                    .collect::<Vec<_>>()
                    .join(" → ");
                format!("{chain} 转发至 {}:{} 的 {leaf}", g.path, g.at)
            } else {
                format!("{}:{} 的 {}", g.path, g.at, g.name)
            },
            comparison_value,
            guard_line: g.line,
            negated: shape.negated,
            taken,
            return_line,
            result,
        })
    }

    // A paragraph may cite either verified example. Never extrapolate the
    // result to other calls, even if they differ by just one argument.
    pub(in crate::code2book) fn known_case(
        &self,
        symbol: &str,
        args: &[i32],
    ) -> Option<VerifiedCase<'_>> {
        let (name, tail) = self.call.split_once('(')?;
        if symbol != name {
            return None;
        }
        let matches = |values: &[i64]| {
            args.iter()
                .copied()
                .map(i64::from)
                .eq(values.iter().copied())
        };
        let changed = if matches(&article_contract::primary_call::arguments(tail)?) {
            None
        } else {
            Some(self.contrast.as_ref().filter(|c| matches(&c.arguments))?)
        };
        Some(VerifiedCase {
            bindings: &self.parameters,
            changed,
            guard_line: self.guard_line,
            taken: changed.map_or(self.taken, |c| c.taken),
            return_line: changed.map_or(self.return_line, |c| c.return_line),
            result: changed.map_or(self.result, |c| c.result),
        })
    }

    // Shape accepts exactly an if without else followed by a literal
    // return. Either the main call or its contrast can take that branch.
    pub(in crate::code2book) fn return_sites(
        &self,
    ) -> Option<article_contract::return_sites::Sites> {
        let other = self.contrast.as_ref()?;
        if self.taken == other.taken {
            return None;
        }
        let (early, terminal) = if self.taken {
            (self.return_line, other.return_line)
        } else {
            (other.return_line, self.return_line)
        };
        (self.guard_line <= early && early < terminal).then_some(
            article_contract::return_sites::Sites {
                guard: self.guard_line,
                early,
                terminal,
            },
        )
    }

    pub(in crate::code2book) fn exercise(&self) -> Option<(String, String)> {
        let c = self.contrast.as_ref()?;
        let symbol = self.call.split_once('(')?.0;
        let call = invocation(symbol, &c.arguments);
        let truth = |b| if b { "真" } else { "假" };
        let operation = if self.negated { "取反后的" } else { "" };
        Some((
            format!(
                "从主例 {} 出发，只把 {} 从 {} 改为 {}，调用 {call} 时会执行哪条返回语句？返回值是多少？",
                self.call, c.parameter, c.from, c.to
            ),
            format!(
                "{} 比较 {}，结果为{}。第 {} 行{operation}条件为{}，因此执行第 {} 行的 return {}。",
                self.comparison_site,
                c.comparison,
                truth(c.taken ^ self.negated),
                self.guard_line,
                truth(c.taken),
                c.return_line,
                c.result
            ),
        ))
    }

    pub(in crate::code2book) fn guard_note(&self, line: usize) -> Option<String> {
        if line != self.guard_line {
            return None;
        }
        let truth = |v| if v { "真" } else { "假" };
        let operation = if self.negated {
            "用 ! 取反后，"
        } else {
            ""
        };
        Some(format!(
            "主例中，{} 的结果为{}。{operation}if 条件为{}，因此执行第 {} 行的 return {}。",
            self.comparison,
            truth(self.comparison_value),
            truth(self.taken),
            self.return_line,
            self.result
        ))
    }

    pub(in crate::code2book) fn recap(&self) -> String {
        let condition = if self.taken { "成立" } else { "不成立" };
        format!(
            "调用 {} 时，第 {} 行的条件{condition}，执行第 {} 行的返回语句，调用方得到 {}。",
            self.call, self.guard_line, self.return_line, self.result
        )
    }

    pub(in crate::code2book) fn fields(&self) -> (String, String, String) {
        let truth = |b| if b { "真" } else { "假" };
        let bindings = self
            .parameters
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("，");
        let operation = if self.negated { "取反后的" } else { "" };
        (
            format!("调用 {}，其中 {bindings}", self.call),
            if !self.entry_via.is_empty() {
                format!(
                    "{} 返回 {}，该值经 {} 原样返回给 main。",
                    self.call, self.result, self.entry_via.join(" → ")
                )
            } else if self.entry_line.is_some() {
                format!("{} 返回 {}，main 直接返回同一个值。", self.call, self.result)
            } else {
                format!("{} 返回 {}", self.call, self.result)
            },
            format!(
                "{} 比较 {}，结果为{}。第 {} 行{operation}条件为{}，因此执行第 {} 行的 return {}。",
                self.comparison_site,
                self.comparison,
                truth(self.comparison_value),
                self.guard_line,
                truth(self.taken),
                self.return_line,
                self.result
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "static int lower(int a, int b) { return a < b; }\nint pick(int x, int y) {\n if (!lower(y, x)) {\n  return 3;\n }\n return 9;\n}";
    fn source() -> Source {
        Source {
            path: "sample.c".into(),
            symbol: "pick".into(),
            start: 2,
            end: 7,
            definition: None,
        }
    }
    fn predict(raw: &str, values: &[i64]) -> Option<Prediction> {
        Prediction::evaluate(&source(), raw, values, |_, _| None)
    }

    #[test]
    fn follows_only_unambiguous_integer_forwarders() {
        let raw = RAW
            .replace(
                "int pick",
                "static int fits(int cap, int size) { return lower(size, cap); }\nint pick",
            )
            .replace("!lower(y, x)", "!fits(x, y)");
        let src = Source {
            start: 3,
            end: 8,
            ..source()
        };
        let eval = |text: &str| Prediction::evaluate(&src, text, &[8, 7], |_, _| None);
        let p = eval(&raw).unwrap();
        assert_eq!(p.comparison_site, "fits 转发至 sample.c:1 的 lower");
        assert_eq!(p.comparison, "7 < 8");
        let conflict = |title| Prediction::title_conflict(&src, title, || Some(&raw));
        assert!(
            conflict("pick(8,7) 为何返回 3：调用链")
                .unwrap()
                .contains("应返回 9")
        );
        assert!(conflict("pick(8,7)：返回 3 的路径").is_some());
        assert!(conflict("pick(8,7)：返回 3").is_some());
        for title in [
            "pick(8,7) 返回 9",
            "pick(8,7) 返回 3 吗？",
            "pick(8,7) 返回 3 + 6",
            "pick(08,7) 返回 3",
        ] {
            assert!(conflict(title).is_none());
        }
        assert_eq!(p.result, 9);
        assert_eq!(p.contrast.unwrap().result, 3);
        for bad in [
            "fits(size, cap)",
            "lower(size + 1, cap)",
            "lower(7, cap)",
            "lower(cap, cap)",
            "!lower(size, cap)",
        ] {
            assert!(eval(&raw.replace("lower(size, cap)", bad)).is_none());
        }
        assert!(eval(&raw.replace("return lower", "cap++; return lower")).is_none());
        assert!(eval(&format!("{raw}\n{}", RAW.lines().next().unwrap())).is_none());
        assert!(eval(&raw.replace("int size", "unsigned int size")).is_none());
    }

    #[test]
    fn bounded_forwarding_stops_at_cycles_macros_and_the_depth_limit() {
        let mut raw = RAW.to_owned();
        for depth in 1..=5 {
            let previous = if depth == 1 {
                "lower".into()
            } else {
                format!("wrap{}", depth - 1)
            };
            raw = raw
                .replace(&format!("!{previous}("), &format!("!wrap{depth}("))
                .replace(
                    "int pick",
                    &format!(
                        "int wrap{depth}(int a, int b) {{ return {previous}(a, b); }}\nint pick"
                    ),
                );
            let src = Source {
                start: 2 + depth,
                end: 7 + depth,
                ..source()
            };
            let eval = |text: &str| Prediction::evaluate(&src, text, &[8, 7], |_, _| None);
            assert_eq!(eval(&raw).map(|p| p.result), (depth <= 4).then_some(9));
            let mut shifted = src.clone();
            shifted.start += 1;
            shifted.end += 1;
            let shadowed = raw.replacen("\n", "\n#define lower(a,b) 0\n", 1);
            assert!(Prediction::evaluate(&shifted, &shadowed, &[8, 7], |_, _| None).is_none());
            assert_eq!(
                eval(&format!("{raw}\n#define lower(a,b) 0\n")).is_some(),
                depth <= 4
            );
            assert!(eval(&raw.replace("return lower(", "return wrap1(")).is_none());
        }
    }

    #[test]
    fn predicts_reordered_arguments_and_negation_before_rendering() {
        for (args, taken, result, line) in [
            ([8, 7], false, 9, 6),
            ([7, 8], true, 3, 4),
            ([8, 8], true, 3, 4),
            ([-1, -2], false, 9, 6),
        ] {
            let prediction = predict(RAW, &args).unwrap();
            assert_eq!(
                (prediction.taken, prediction.result, prediction.return_line),
                (taken, result, line)
            );
            let sites = prediction.return_sites().unwrap();
            assert_eq!((sites.guard, sites.early, sites.terminal), (3, 4, 6));
            assert_eq!(prediction.comparison_value, !taken);
            assert_eq!(prediction.parameters["x"], args[0]);
        }
        let direct = predict(&RAW.replace("!lower", "lower"), &[8, 7]).unwrap();
        assert_eq!((direct.taken, direct.result), (true, 3));
    }

    #[test]
    fn contrast_changes_one_forwarded_operand_and_flips_the_actual_branch() {
        for op in ["<", "<=", ">", ">=", "==", "!="] {
            for negation in ["!", ""] {
                let raw = RAW
                    .replace("a < b", &format!("a {op} b"))
                    .replace("!lower", &format!("{negation}lower"));
                for args in [[8, 7], [7, 8], [0, 0], [32767, 32767], [-32767, -32767]] {
                    let p = predict(&raw, &args).unwrap();
                    let c = p.contrast.as_ref().unwrap();
                    assert_eq!(
                        args.iter()
                            .zip(&c.arguments)
                            .filter(|(a, b)| a != b)
                            .count(),
                        1
                    );
                    let other = predict(&raw, &c.arguments).unwrap();
                    assert_ne!(other.taken, p.taken);
                    assert_eq!((other.return_line, other.result), (c.return_line, c.result));
                    let (question, answer) = p.exercise().unwrap();
                    assert!(question.contains(&other.call) && answer.contains(&other.comparison));
                }
            }
        }
    }

    #[test]
    fn incomplete_or_unsafe_paths_do_not_produce_a_prediction() {
        for raw in [
            RAW.replace("return a", "if (b == 0) return 1; return a"),
            RAW.replace("a < b", "a + b"),
            RAW.replace("return 3", "return y"),
            RAW.replace("return 9", "return 010"),
            RAW.replace("int x", "unsigned int x"),
            RAW.replace("lower(y, x)", "lower(y+1, x)"),
        ] {
            assert!(predict(&raw, &[8, 7]).is_none(), "{raw}");
        }
        assert!(predict(RAW, &[8]).is_none());
        assert!(predict(RAW, &[8, 65536]).is_none());
        let mut src = source();
        src.definition = Some(Definition { start: 2, end: 7 });
        src.end = 4;
        assert!(Prediction::evaluate(&src, RAW, &[8, 7], |_, _| None).is_none());
    }

    #[test]
    fn pinned_examples_check_reworded_claims_without_requiring_the_helper_excerpt() {
        let m: Material = serde_json::from_value(json!({
            "revision":"abc","source_path":"sample.c","start_line":2,"symbol":"pick",
            "title":"选择输入","question":"返回多少","chapter_goal":"比较","previous":[],
            "code": RAW.lines().skip(1).collect::<Vec<_>>(),
            "coverage":{"condition":"进入函数","observe":"返回值","stages":["state"]},
            "branch_prediction":predict(RAW,&[8,7]).unwrap()
        }))
        .unwrap();
        for (claim, expected) in [
            ("pick(8,7) 返回 3。", "返回 9"),
            ("调用 `pick(8,7)` 会返回 3。", "返回 9"),
            ("调用 pick(8, 7) 的返回值是 3。", "返回 9"),
            ("pick(8,7) 在第 4 行返回 9。", "返回 9"),
            ("对照调用 pick(8,8) 应返回 9。", "返回 3"),
            ("pick(8,7) 的形参 x 为 7。", "x=8"),
            ("调用 pick(8,7) 时，形参 y=8。", "y=7"),
            ("对照调用 pick(8,8) 的参数 y 是 7。", "y=8"),
            ("pick(8,7) 的 if 条件为真。", "条件为假"),
            ("pick(8,8) 在第 3 行的 if 条件为 false。", "条件为真"),
        ] {
            let reason = return_facts::calls::conflict(&m, claim)
                .unwrap_or_else(|| panic!("missed {claim}"));
            assert!(reason.contains(expected), "{reason}");
            let mut failed = article_repair::Failure::default();
            check_paragraph("explanation", claim, &m, &mut failed);
            assert!(failed.only_field("explanation"));
            assert!(article_contract::note_error(&m, 3, claim).is_some());
            let suggestion = format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「原文」「return 9;」影响：返回值。建议：改为：{claim}");
            assert!(
                article_findings::evidence::repair_conflict(&m, &Value::Null, &suggestion)
                    .is_some()
            );
        }
        for ok in [
            "pick(8,7) 返回 9。",
            "pick(8,8) 返回 3。",
            "pick(7,8) 返回 9。",
            "other(8,7) 返回 3。",
            "pick(08,7) 返回 3。",
            "pick(8,x) 返回 3。",
            "pick(8,7) 返回 3？",
            "`pick(8,7) 返回 3`是错误的。",
            "调用 `pick(8,7) 返回 3。",
            "假设输入改变，pick(8,7) 返回 3。",
            "「pick(8,7) 返回 3」是错误的。",
            "pick(8,7) 返回 3 + 6。",
            "pick(8,7) 的形参 x 为 8。",
            "pick(8,8) 的形参 y 为 8。",
            "pick(8,7) 的 if 条件为假。",
            "pick(8,8) 的 if 条件为真。",
            "pick(8,7) 的形参 z 为 7。",
            "pick(8,7) 的形参 x 为 7 + 1。",
            "pick(8,7) 的 if 条件为真？",
            "pick(8,7) 在第 5 行的 if 条件为真。",
            "pick(7,8) 的形参 x 为 8。",
            "假设改变实现，pick(8,7) 的 if 条件为真。",
            "pick(8,7) 的比较结果为真。",
            "pick(8,7) 的形参 x 为 08。",
            "other(8,7) 的形参 x 为 7。",
        ] {
            assert!(return_facts::calls::conflict(&m, ok).is_none(), "{ok}");
        }
    }

    #[tokio::test]
    async fn verified_gap_preserves_branch_trace() {
        use article_repair::{Repair, ReviewBaseline};
        let cwd = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let payload = json!({
            "revision":"abc","source_path":"sample.c","start_line":2,"symbol":"pick",
            "title":"选择输入","question":"返回多少","chapter_goal":"比较","previous":[],
            "code": RAW.lines().skip(1).collect::<Vec<_>>(),
            "coverage":{"condition":"进入函数","observe":"返回值","stages":["state"]},
            "branch_prediction":predict(RAW,&[8,7]).unwrap()
        });
        let m: Material = serde_json::from_value(payload.clone()).unwrap();
        let proof = m.branch_prediction.as_ref().unwrap();
        let (input, result, reason) = proof.fields();
        let (question, answer) = proof.exercise().unwrap();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["example_input"] = json!(input);
        draft["example_result"] = json!(result);
        draft["example_reason"] = json!(reason);
        draft["self_check"] = json!(question);
        draft["answer"] = json!(answer);
        draft["recap"] = json!(proof.recap());
        draft["notes"] = json!({});
        for line in article_contract::required_note_lines(&m) {
            draft["notes"][line.to_string()] = json!(article_batches::derived_note(&m, line)
                .unwrap_or_else(|| "这里继续执行当前函数中的语句。".to_owned()));
        }
        let catalog = article_findings::catalog::view(&payload);
        let id = catalog
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, label)| **label == "code:L3")
            .unwrap()
            .0;
        let anchor = article_findings::catalog::bind(&payload, "example_reason", id).unwrap();
        let review = format!("VERDICT: REJECT\nTARGETS: [\"example_reason\"]\nexample_reason：[GAP]「{anchor}」影响：缺少参数顺序。建议：解释参数顺序。");
        vars.insert("material".into(), payload.to_string());
        vars.insert("article_draft".into(), draft.to_string());
        let baseline = ReviewBaseline::capture(cwd.path(), &vars, &review, None)
            .await
            .unwrap();
        let repair = Repair::prepare(&vars, &review)
            .unwrap()
            .unwrap()
            .bind_review(Some(&baseline));
        let patch = |text: &str| {
            json!({"base":repair.binding().base,"changes":[{"target":"example_reason","value":text}]}).to_string()
        };
        let extra = "这里先传入第二个参数，再传入第一个参数。";
        let full = format!("{reason}{extra}");
        let next = repair.apply(&patch(extra)).unwrap();
        let changed: Value = decode(&next).unwrap();
        assert_eq!(changed["example_reason"], full);
        assert_eq!(repair.apply(&patch(&full)).unwrap(), next);
        assert!(repair.apply(&patch(&reason)).is_err());
        assert!(repair.apply(&patch("pick(8,7) 返回 3。")).is_err());
        assert!(repair
            .prompt(&vars["material"])
            .contains("fixed_example_reason"));
        // A separate field must not expand the write scope of the paragraph,
        // or lose its own read-only trace when both are reviewed together.
        let mut mixed = vars.clone();
        let mut body = draft.clone();
        body["explanation"] = json!("先看输入。这里总会提前返回。最后核对结果。");
        mixed.insert("article_draft".into(), body.to_string());
        let source = article_findings::catalog::bind(&payload, "explanation", id).unwrap();
        let feedback = format!("VERDICT: REJECT\nTARGETS: [\"explanation\",\"example_reason\"]\nexplanation：[FACT]「这里总会提前返回」「{source}」影响：遗漏分支。建议：说明条件。\nexample_reason：[GAP]「{anchor}」影响：缺少参数顺序。建议：解释参数顺序。");
        let replacement = "条件成立才会提前返回。";
        for batch in [false, true] {
            let feedback = if batch {
                format!(
                    "{feedback}\nexplanation：[GAP]「{source}」影响：遗漏取反。建议：补充取反。"
                )
            } else {
                feedback.clone()
            };
            let mut independent = article_findings::ledger::Ledger::default();
            independent.reject_with_material(
                &payload,
                &body,
                &feedback.replace(
                    &format!("example_reason：[GAP]「{anchor}」"),
                    "example_reason：",
                ),
            );
            assert_eq!(independent.batch().is_some(), batch);
            assert_eq!(independent.explanation_edit().is_some(), !batch);
            independent.reject_with_material(
                &payload,
                &body,
                &format!("{feedback}\nexplanation：还需核查。"),
            );
            assert!(independent.batch().is_none() && independent.explanation_edit().is_none());
            let baseline = ReviewBaseline::capture(cwd.path(), &mixed, &feedback, None)
                .await
                .unwrap();
            let repair = Repair::prepare(&mixed, &feedback)
                .unwrap()
                .unwrap()
                .bind_review(Some(&baseline));
            let prompt = repair.prompt(&mixed["material"]);
            let template: Value = decode(prompt.split_once("补丁格式：").unwrap().1).unwrap();
            assert!(prompt.contains("fixed_example_reason"));
            assert!(template["changes"][1]["value"].is_string());
            assert_eq!(template["changes"][0]["value"].is_object(), batch);
            let patch = |value: Value, note: &str| {
                let mut raw = json!({"changes":[{"target":"example_reason","value":note},{"target":"explanation","value":value}]});
                repair.binding().bind(&mut raw).unwrap();
                repair.apply_checked(&raw.to_string())
            };
            let tail = "比较结果需要取反。";
            let edit = if batch {
                json!({"s2":replacement,"s4":tail})
            } else {
                json!(replacement)
            };
            let changed: Value = decode(&patch(edit, extra).unwrap()).unwrap();
            let expected = format!(
                "先看输入。{replacement}最后核对结果。{}",
                if batch { tail } else { "" }
            );
            assert_eq!(changed["explanation"], expected);
            assert_eq!(changed["example_reason"], full);
            let echoed: Value = decode(&patch(json!(expected), extra).unwrap()).unwrap();
            assert_eq!(echoed, changed);
            let mutated = expected.replace("先看输入。", "篡改旁句。");
            assert!(patch(json!(mutated), extra).is_err());
            let mut revised = mixed.clone();
            revised.insert("article_draft".into(), changed.to_string());
            assert!(baseline.focus(&revised, "").is_some());
            if batch {
                let failure =
                    patch(json!({"s2":"多了一句。再一句。","s4":tail}), &reason).unwrap_err();
                let paths: BTreeSet<_> = failure
                    .issues
                    .iter()
                    .map(|issue| issue.path.as_str())
                    .collect();
                assert_eq!(
                    paths,
                    BTreeSet::from(["/changes/0/value", "/changes/1/value/s2"])
                );
                let missing = json!({"base":repair.binding().base,"changes":[{"target":"explanation","value":{}}]});
                let failure = repair.apply_checked(&missing.to_string()).unwrap_err();
                assert_eq!(failure.issues[0].code, "incomplete_article_patch");
            }
        }
        // A factual correction in authored prose must not replace the proof.
        let mut fact_vars = vars.clone();
        let mut annotated = draft.clone();
        let wrong = "这里按原顺序传参。";
        annotated["example_reason"] = json!(format!("{reason}{wrong}"));
        fact_vars.insert("article_draft".into(), annotated.to_string());
        let fact = format!("VERDICT: REJECT\nTARGETS: [\"example_reason\"]\nexample_reason：[FACT]「{wrong}」「{anchor}」影响：参数顺序错误。建议：修正参数顺序。");
        let fact_baseline = ReviewBaseline::capture(cwd.path(), &fact_vars, &fact, None)
            .await
            .unwrap();
        let correction = Repair::prepare(&fact_vars, &fact)
            .unwrap()
            .unwrap()
            .bind_review(Some(&fact_baseline));
        let replace = |text: &str| {
            json!({"base":correction.binding().base,"changes":[{"target":"example_reason","value":text}]}).to_string()
        };
        let corrected: Value = decode(&correction.apply(&replace(extra)).unwrap()).unwrap();
        assert_eq!(corrected["example_reason"], full);
        assert_eq!(
            correction.apply(&replace(&full)).unwrap(),
            correction.apply(&replace(extra)).unwrap()
        );
        let removed: Value = decode(&correction.apply(&replace(&reason)).unwrap()).unwrap();
        assert_eq!(removed["example_reason"], reason);
        let duplicate = format!("{full}{reason}");
        for (mut vars, baseline, review, can_remove) in [
            (vars, baseline, review, false),
            (fact_vars, fact_baseline, fact, true),
        ] {
            let original = vars["article_draft"].clone();
            for (text, valid) in [
                (full.as_str(), true),
                (extra, false),
                (&reason, can_remove),
                (&duplicate, false),
            ] {
                draft["example_reason"] = json!(text);
                let body = draft.to_string();
                vars.insert("article_draft".into(), body.clone());
                assert_eq!(baseline.focus(&vars, "").is_some(), valid);
                let material = &vars["material"];
                let prompt = format!("{material} {body}");
                let pass = publication::bind_article_review(
                    "VERDICT: PASS",
                    &prompt,
                    &vars,
                    Some(&baseline),
                );
                assert_eq!(pass.is_ok(), valid, "{pass:?}");
                let signed = publication::review_pass(material, &body, &BTreeSet::new()).unwrap();
                let step =
                    |key: &str, data: &str| (String::new(), Some(key.to_owned()), data.to_owned());
                let state = article_findings::ledger::replay(&[
                    step("material", material),
                    step("article_draft", &original),
                    step("article_review", &review),
                    step("article_draft", &body),
                    step("article_review", &signed),
                ]);
                assert_eq!(state[0]["status"], if valid { "resolved" } else { "open" });
            }
        }
    }

    #[test]
    fn replay_binds_inputs_and_results_but_allows_explanation_edits() {
        let m: Material = serde_json::from_value(json!({
            "revision":"abc","source_path":"sample.c","start_line":2,"symbol":"pick",
            "title":"pick(8,7)","question":"返回多少","chapter_goal":"比较","previous":[],
            "code": RAW.lines().skip(1).collect::<Vec<_>>(),
            "coverage":{"condition":"pick(8,7)","observe":"返回值","stages":["branch"]},
            "branch_prediction":predict(RAW,&[8,7]).unwrap()
        }))
        .unwrap();
        let prediction = m.branch_prediction.as_ref().unwrap();
        let note = article_batches::derived_note(&m, 3).unwrap();
        assert!(note.contains("7 < 8 的结果为真。用 ! 取反后，if 条件为假"));
        assert!(note.contains("第 6 行的 return 9"));
        assert!(article_contract::note_error(&m, 3, &note).is_none());
        assert!(prediction.guard_note(4).is_none());
        let direct = predict(&RAW.replace("!lower", "lower"), &[8, 7]).unwrap();
        let direct = direct.guard_note(3).unwrap();
        assert!(!direct.contains("取反"));
        assert!(direct.contains("if 条件为真，因此执行第 4 行的 return 3"));
        let mut claim = "先看函数。第 4 行和第 6 行各有一次提前返回，取决于条件。".to_owned();
        assert!(
            article_contract::prose_error(&m, &claim)
                .unwrap()
                .contains("末尾的第 6 行")
        );
        let finding = format!(
            "VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「原文」「return 9;」影响：出口角色不符。建议：改为：{claim}"
        );
        assert!(article_findings::evidence::repair_conflict(&m, &Value::Null, &finding).is_some());
        assert!(identifier_facts::correct_source_citations(&m, &mut claim));
        assert_eq!(
            claim,
            "先看函数。第 4 行提前返回，第 6 行在函数末尾返回，取决于条件。"
        );
        assert!(!identifier_facts::correct_source_citations(&m, &mut claim));
        assert!(article_contract::prose_error(&m, &claim).is_none());
        let (question, answer) = prediction.exercise().unwrap();
        let pair = json!({"self_check":question, "answer":answer});
        for field in ["self_check", "answer"] {
            assert!(
                article_contract::ArticleContract::example_conflict(&m, &pair, &[field.into()])
                    .is_some()
            );
        }
        let mut stale = json!(prediction);
        stale.as_object_mut().unwrap().remove("contrast");
        let prior: Prediction = serde_json::from_value(stale).unwrap();
        assert!(prior.exercise().is_none());
        assert!(prior.return_sites().is_none());
        let mut issues = article_repair::Failure::default();
        check_body(
            &m,
            &BTreeMap::from([("比较".into(), "判断两个数的大小关系。".into())]),
            "交换实参顺序后再比较。",
            &question,
            "旧答案与对照例不符。",
            &mut issues,
        );
        assert!(issues.only_field("answer"), "{}", issues.reason());
        let generated = article_batches::generated_example(&m).unwrap();
        let mut draft = json!(generated.example);
        draft["example_reason"] = json!("先比较两个参数，再判断条件。");
        draft["recap"] = json!(m.branch_prediction.as_ref().unwrap().recap());
        assert!(draft["recap"].as_str().unwrap().contains("条件不成立"));
        assert!(
            article_contract::ArticleContract::example_conflict(&m, &draft, &["recap".into()])
                .is_some()
        );
        draft["recap"] = json!("过期的小结");
        assert!(
            article_contract::ArticleContract::example_conflict(&m, &draft, &["recap".into()])
                .is_none()
        );
        let ownership = article_contract::ArticleContract::example_ownership(&m, &draft);
        assert!(ownership.input.is_some() && ownership.result.is_some());
        let mut issues = article_repair::Failure::default();
        check_example(
            &m,
            draft["example_input"].as_str().unwrap(),
            "pick(8, 7) 返回 3",
            draft["example_reason"].as_str().unwrap(),
            &mut issues,
        );
        assert!(issues.only_field("example_result"), "{}", issues.reason());
    }
}
