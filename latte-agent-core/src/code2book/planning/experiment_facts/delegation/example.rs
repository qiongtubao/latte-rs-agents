//! Evaluate only a direct integer comparison feeding two literal returns.
//! These are predictions for an approved call, never measurements.
use super::*;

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

fn integer_function(raw: &str, node: Node<'_>) -> Option<Vec<String>> {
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
    parameters: BTreeMap<String, i64>,
    comparison: String,
    comparison_site: String,
    comparison_value: bool,
    guard_line: usize,
    negated: bool,
    taken: bool,
    return_line: usize,
    result: i32,
}

impl Prediction {
    pub(in crate::code2book) fn derive(
        cwd: &Path,
        book: &Book,
        article: &Article,
        m: &Material,
        raw: &str,
    ) -> Option<Self> {
        let args = article_contract::primary_call::derive(m)?.arguments;
        let src = &article.source;
        if !src.path.ends_with(".c") || m.coverage.is_none() {
            return None;
        }
        let mut paths = argument_paths::Paths::new(cwd, &book.revision);
        Self::evaluate(src, raw, &args, |name, line| {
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
        })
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
        let shape = g.shape?;
        if g.conditional
            || args.len() != shape.names.len()
            || args.iter().any(|a| !(-32767..=32767).contains(a))
        {
            return None;
        }
        let parameters: BTreeMap<_, _> =
            shape.names.into_iter().zip(args.iter().copied()).collect();
        if parameters.len() != args.len() {
            return None;
        }
        let (a, b) = (*parameters.get(&g.a)?, *parameters.get(&g.b)?);
        let comparison_value = match g.op.as_str() {
            "==" => a == b,
            "!=" => a != b,
            "<" => a < b,
            ">" => a > b,
            "<=" => a <= b,
            ">=" => a >= b,
            _ => return None,
        };
        let taken = comparison_value ^ shape.negated;
        let (return_line, result) = shape.exits[usize::from(taken)];
        if !(src.start..=src.end).contains(&return_line) {
            return None;
        }
        Some(Self {
            call: format!(
                "{}({})",
                src.symbol,
                args.iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            parameters,
            comparison: format!("{a} {} {b}", g.op),
            comparison_site: format!("{}:{} 的 {}", g.path, g.at, g.name),
            comparison_value,
            guard_line: g.line,
            negated: shape.negated,
            taken,
            return_line,
            result,
        })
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
            format!("{} 返回 {}", self.call, self.result),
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
            assert_eq!(prediction.comparison_value, !taken);
            assert_eq!(prediction.parameters["x"], args[0]);
        }
        let direct = predict(&RAW.replace("!lower", "lower"), &[8, 7]).unwrap();
        assert_eq!((direct.taken, direct.result), (true, 3));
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
    fn replay_binds_inputs_and_results_but_allows_explanation_edits() {
        let m: Material = serde_json::from_value(json!({
            "revision":"abc","source_path":"sample.c","start_line":2,"symbol":"pick",
            "title":"pick(8,7)","question":"返回多少","chapter_goal":"比较","previous":[],
            "code": RAW.lines().skip(1).collect::<Vec<_>>(),
            "coverage":{"condition":"pick(8,7)","observe":"返回值","stages":["branch"]},
            "branch_prediction":predict(RAW,&[8,7]).unwrap()
        }))
        .unwrap();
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
