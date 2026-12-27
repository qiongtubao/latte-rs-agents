//! Derive a pair of adjacent, representable inputs for a complete predicate.
//! These are predictions from the pinned source, never execution receipts.
use super::*;
use tree_sitter::Node;

fn plain(mut n: Node<'_>) -> Option<Node<'_>> {
    while n.kind() == "parenthesized_expression" {
        n = n.named_child(0)?;
    }
    Some(n)
}

fn bounds(ty: &str) -> Option<(i128, i128)> {
    let bits = match ty {
        "i8" | "u8" => 8,
        "i16" | "u16" => 16,
        "i32" | "u32" => 32,
        "i64" | "u64" => 64,
        _ => return None, // no host assumptions for pointer-sized integers
    };
    Some(if ty.starts_with('u') {
        (0, (1i128 << bits) - 1)
    } else {
        let half = 1i128 << (bits - 1);
        (-half, half - 1)
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Cases {
    line: usize,
    symbol: String,
    parameters: Vec<String>,
    predictions: [Prediction; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parameter_comparison: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Prediction {
    arguments: Vec<Literal>,
    expected: Literal,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Literal {
    Integer(serde_json::Number),
    Flag(bool),
}

impl std::fmt::Display for Literal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Integer(v) => v.fmt(f),
            Self::Flag(v) => v.fmt(f),
        }
    }
}

impl Cases {
    fn direct(&self, condition: &str) -> Option<&Prediction> {
        let direct = condition
            .strip_prefix("调用")
            .unwrap_or(condition)
            .trim_start();
        let (call, tail) = direct.split_once(')')?;
        if tail.contains(['(', ')'])
            || !(tail.is_empty() || tail.trim_start().starts_with(['，', ',', '。', '；']))
        {
            return None;
        }
        let (name, args) = call.split_once('(')?;
        if name.trim_end() != self.symbol {
            return None;
        }
        self.predictions.iter().find(|p| {
            args.split(',')
                .map(str::trim)
                .eq(p.arguments.iter().map(ToString::to_string))
        })
    }

    // Only a closed relation can choose an invented teaching input.
    // Extra constraints, negations, and explicit numbers stay with the author.
    fn for_relation(&self, condition: &str) -> Option<&Prediction> {
        self.parameter_comparison.as_ref()?;
        let [first, second] = self.parameters.as_slice() else {
            return None;
        };
        let condition = condition.trim_end_matches('。').trim_end();
        let body = condition
            .strip_suffix(&self.symbol)
            .and_then(|s| s.trim_end().strip_suffix("调用"))
            .unwrap_or(condition)
            .trim_end();
        let body = ["构造", "选择", "取", "令", "使"]
            .iter()
            .find_map(|p| body.strip_prefix(p))
            .unwrap_or(body)
            .trim_start();
        let body = ["的两数组合", "的一组实参", "的实参", "的输入"]
            .iter()
            .find_map(|p| body.strip_suffix(p))
            .unwrap_or(body)
            .trim_end();
        for (lhs, rhs, i, j) in [(first, second, 0, 1), (second, first, 1, 0)] {
            let Some(op) = body.strip_prefix(lhs).and_then(|s| s.strip_suffix(rhs)) else {
                continue;
            };
            let mut candidates = self.predictions.iter().filter(|p| {
                let number = |index: usize| match p.arguments.get(index)? {
                    Literal::Integer(n) => i32::try_from(n.as_i64()?).ok(),
                    _ => None,
                };
                number(i)
                    .zip(number(j))
                    .and_then(|(a, b)| call_facts::relation(a, op.trim(), b))
                    == Some(true)
            });
            if let Some(selected) = candidates.next() {
                return candidates.next().is_none().then_some(selected);
            }
        }
        None
    }

    fn call(&self, prediction: &Prediction) -> String {
        let args = prediction
            .arguments
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}({args})", self.symbol)
    }

    pub(super) fn declared_order(&self, name: &str) -> Option<Vec<&str>> {
        (self.symbol == name).then(|| self.parameters.iter().map(String::as_str).collect())
    }

    pub(super) fn result_conflict(
        &self,
        name: &str,
        args: &[&str],
        stated: &str,
    ) -> Option<String> {
        if self.symbol != name {
            return None;
        }
        let prediction = self.predictions.iter().find(|p| {
            args.iter()
                .copied()
                .eq(p.arguments.iter().map(ToString::to_string))
        })?;
        let expected = prediction.expected.to_string();
        (expected != stated).then(|| {
            format!(
                "按固定源码第 {} 行推导，{} 应返回 {expected}，请核对文中的 {stated}。",
                self.line,
                self.call(prediction)
            )
        })
    }

    pub(super) fn note(&self) -> String {
        let [lo, hi] = &self.predictions;
        format!(
            "按第 {} 行推导，{} 应返回 {}，{} 应返回 {}。",
            self.line,
            self.call(lo),
            lo.expected,
            self.call(hi),
            hi.expected
        )
    }

    // Only expand a complete named representation of a known prediction.
    // Never evaluate expressions or guess the order from the writer's text.
    pub(super) fn positional(&self, prose: &str) -> String {
        use std::sync::LazyLock;
        static CALL: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"(?P<name>[\w#]+)\((?P<args>[\w=, \t-]+)\)").unwrap()
        });
        CALL.replace_all(prose, |cap: &regex::Captures<'_>| {
            let original = || cap[0].to_owned();
            let prefix = &prose[..cap.get(0).unwrap().start()];
            if cap["name"] != self.symbol
                || (prefix.trim_end().ends_with('.') || prefix.trim_end().ends_with("::"))
            {
                return original();
            }
            let mut named = BTreeMap::new();
            for pair in cap["args"].split(',') {
                let Some((name, value)) = pair.split_once('=') else {
                    return original();
                };
                if named.insert(name.trim(), value.trim()).is_some() {
                    return original();
                }
            }
            if named.len() != self.parameters.len() {
                return original();
            }
            self.predictions
                .iter()
                .find(|p| {
                    p.arguments.len() == self.parameters.len()
                        && self.parameters.iter().zip(&p.arguments).all(|(name, arg)| {
                            named
                                .get(name.as_str())
                                .is_some_and(|v| *v == arg.to_string())
                        })
                })
                .map(|p| self.call(p))
                .unwrap_or_else(original)
        })
        .into_owned()
    }
}

// Bind only a direct primary invocation. An adjacent contrast, a negated
// call or a prose mention does not select a primary example.
pub(super) struct Primary<'a> {
    pub(super) input: String,
    pub(super) result: String,
    pub(super) proof: &'a Cases,
}

pub(super) fn primary(m: &Material) -> Option<Primary<'_>> {
    let c = m.coverage.as_ref()?;
    if m.experiment.is_some() || m.branch_prediction.is_some() || c.expected.is_some() {
        return None;
    }
    let cases = m.boundary_cases.as_ref()?;
    let condition = c.condition.trim();
    let selected = cases
        .direct(condition)
        .or_else(|| cases.for_relation(condition))?;
    let mut input = format!("调用函数 {}", cases.call(selected));
    if cases.parameter_comparison.is_some() {
        let bindings = cases
            .parameters
            .iter()
            .zip(&selected.arguments)
            .map(|(name, value)| format!("{name} 为 {value}"))
            .collect::<Vec<_>>();
        input.push_str(&format!("，其中 {}", bindings.join("，")));
    }
    call_facts::check_input(m, &input).ok()?;
    Some(Primary {
        input,
        result: format!("函数的预期返回值为 {}", selected.expected),
        proof: cases,
    })
}

pub(super) fn note(article: &Article, function: Node<'_>, raw: &str) -> Option<String> {
    Some(derive(article, function, raw)?.note())
}

// Portable minima only. Reject platform-dependent widths and implicit
// conversions outside the guaranteed range of the declared parameter.
fn c_bounds(ty: &str) -> Option<(i128, i128)> {
    match ty {
        "int" | "short" | "short int" | "signed" | "signed int" => Some((-32767, 32767)),
        "unsigned" | "unsigned int" | "unsigned short" | "unsigned short int" => Some((0, 65535)),
        "int8_t" => bounds("i8"),
        "uint8_t" => bounds("u8"),
        "int16_t" => bounds("i16"),
        "uint16_t" => bounds("u16"),
        "int32_t" => bounds("i32"),
        "uint32_t" => bounds("u32"),
        _ => None,
    }
}

pub(super) fn derive(article: &Article, function: Node<'_>, raw: &str) -> Option<Cases> {
    let source = &article.source;
    if function.has_error()
        || !article
            .coverage
            .as_ref()?
            .stages
            .iter()
            .any(|s| s == "branch")
    {
        return None;
    }
    let text = |n: Node<'_>| &raw[n.byte_range()];
    let lang = graph_language(&source.path).ok()?;
    let rust = lang == "rust";
    let (params, boolean_result) = match (lang, function.kind()) {
        ("rust", "function_item") => {
            if function
                .prev_named_sibling()
                .is_some_and(|p| p.kind() == "attribute_item")
                || function
                    .named_children(&mut function.walk())
                    .any(|n| matches!(n.kind(), "function_modifiers" | "type_parameters"))
                || text(function.child_by_field_name("return_type")?) != "bool"
            {
                return None;
            }
            (
                argument_paths::children(function.child_by_field_name("parameters")?)?,
                true,
            )
        }
        ("c" | "cpp", "function_definition") => {
            let decl = function.child_by_field_name("declarator")?;
            let name = decl.child_by_field_name("declarator")?;
            if function.parent()?.kind() != "translation_unit"
                || decl.kind() != "function_declarator"
                || name.kind() != "identifier"
                || text(name) != source.symbol
                || text(decl).contains("...")
            {
                return None;
            }
            let ret = text(function.child_by_field_name("type")?);
            if !matches!(ret, "int" | "bool" | "_Bool") {
                return None;
            }
            (
                argument_paths::parameters(function)?,
                lang == "cpp" && ret == "bool",
            )
        }
        _ => return None,
    };
    let mut numeric = None;
    let mut second = None;
    let mut flag = None;
    let mut names = Vec::new();
    for p in params {
        let id = p.child_by_field_name(if rust { "pattern" } else { "declarator" })?;
        if id.kind() != "identifier" {
            return None;
        }
        let name = text(id);
        if names.contains(&name) {
            return None;
        }
        let ty = text(p.child_by_field_name("type")?);
        match ty {
            "bool" | "_Bool" if flag.is_none() && (ty == "bool" || lang == "c") => {
                flag = Some(name)
            }
            _ if numeric.is_none() => {
                numeric = Some((name, if rust { bounds(ty)? } else { c_bounds(ty)? }, ty))
            }
            _ if second.is_none() && numeric.as_ref()?.2 == ty => second = Some(name),
            _ => return None,
        }
        names.push(name);
    }
    let (param, (min, max), _) = numeric?;
    if second.is_some() && flag.is_some() {
        return None;
    }
    let body = argument_paths::children(function.child_by_field_name("body")?)?;
    let [tail] = body.as_slice() else { return None };
    let mut expr = if rust {
        plain(*tail)?
    } else {
        if tail.kind() != "return_statement" {
            return None;
        }
        let values = argument_paths::children(*tail)?;
        let [value] = values.as_slice() else {
            return None;
        };
        plain(*value)?
    };
    let op = |n: Node<'_>| n.child_by_field_name("operator").map(text);
    let mut enabled = false;
    if let Some(flag) = flag {
        enabled = match op(expr)? {
            "&&" => true,
            "||" => false,
            _ => return None,
        };
        let left = plain(expr.child_by_field_name("left")?)?;
        let right = plain(expr.child_by_field_name("right")?)?;
        expr = if text(left) == flag {
            right
        } else if text(right) == flag {
            left
        } else {
            return None;
        };
    }
    if expr.kind() != "binary_expression"
        || expr.start_position().row + 1 < source.start
        || expr.end_position().row + 1 > source.end
    {
        return None;
    }
    let left = plain(expr.child_by_field_name("left")?)?;
    let right = plain(expr.child_by_field_name("right")?)?;
    let (literal, reverse) = if text(left) == param {
        (right, false)
    } else if text(right) == param {
        (left, true)
    } else {
        return None;
    };
    // Keep the second argument at 1. Its neighbours 0 and 2 are
    // representable in every supported integer type, including unsigned.
    let k = if let Some(other) = second {
        if literal.kind() != "identifier" || text(literal) != other {
            return None;
        }
        1
    } else if rust {
        if !matches!(literal.kind(), "integer_literal" | "unary_expression") {
            return None;
        }
        text(literal).replace('_', "").parse::<i128>().ok()?
    } else {
        // Leading zero means octal in C/C++. Never strip type suffixes or
        // rewrite an unsigned comparison as a signed one.
        let token = text(literal);
        let digits = token.strip_prefix('-').unwrap_or(token);
        if !matches!(literal.kind(), "number_literal" | "unary_expression")
            || (digits.starts_with('0') && digits.len() > 1)
            || !digits.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        token.parse::<i128>().ok()?
    };
    if !(min..=max).contains(&k) {
        return None;
    }
    let operator = op(expr)?;
    let (hi, above) = match (operator, reverse) {
        (">", false) | ("<", true) => (k + 1, true),
        (">=", false) | ("<=", true) => (k, true),
        ("<", false) | (">", true) => (k, false),
        ("<=", false) | (">=", true) => (k + 1, false),
        _ => return None,
    };
    if hi <= min || hi > max {
        return None;
    }
    let truth = |value: bool, boolean| {
        if boolean {
            Literal::Flag(value)
        } else {
            Literal::Integer(u8::from(value).into())
        }
    };
    let prediction = |value: i128, expected| {
        let number = serde_json::Number::from_i128(value)?;
        let arguments = names
            .iter()
            .map(|name| {
                if *name == param {
                    Literal::Integer(number.clone())
                } else if second.is_some() {
                    Literal::Integer(1.into())
                } else {
                    truth(enabled, lang != "c")
                }
            })
            .collect();
        Some(Prediction {
            arguments,
            expected: truth(expected, boolean_result),
        })
    };
    Some(Cases {
        line: expr.start_position().row + 1,
        symbol: source.symbol.clone(),
        predictions: [prediction(hi - 1, !above)?, prediction(hi, above)?],
        parameter_comparison: second.map(|_| format!("{} {operator} {}", text(left), text(right))),
        parameters: names.into_iter().map(str::to_owned).collect(),
    })
}

// Count distinct text inputs, not invocations (the same text may be tested
// with several flags). Only evaluate explicit, closed, quoted examples.
pub(super) fn missing_inputs(article: &Article) -> Option<String> {
    use std::sync::LazyLock;
    static COUNT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?:^|[^0-9一二三四五六七八九十])([两二三四五六七八九2-9])\s*(?:个|种|组)\s*整数(?:文本|字符串)"
        ).unwrap()
    });
    static QUOTED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#""([^"\n]*)"|“([^”\n]*)”"#).unwrap());
    let c = article.coverage.as_ref()?;
    if c.case_id.is_some() || c.expected.is_some() {
        return None;
    }
    let question = [&article.question, &article.title]
        .into_iter()
        .find(|text| COUNT.is_match(text))?;
    let count = COUNT.captures(question)?;
    if ["不需要", "无需", "至多", "最多", "任选", "例如", "假设"]
        .iter()
        .any(|s| question.contains(s))
    {
        return None;
    }
    let required = match &count[1] {
        "两" => 2,
        n => n.parse().ok().or_else(|| {
            "一二三四五六七八九"
                .chars()
                .position(|ch| n.starts_with(ch))
                .map(|i| i + 1)
        })?,
    };
    let mut ints = BTreeSet::new();
    for input in std::iter::once(&c.condition).chain(c.contrast.iter().map(|x| &x.condition)) {
        if ["例如", "如 ", "比如", "等", "任意", "其他", "…", "..."]
            .iter()
            .any(|s| input.contains(s))
        {
            return None;
        }
        if !QUOTED.is_match(input)
            || QUOTED
                .replace_all(input, "")
                .bytes()
                .any(|b| b.is_ascii_digit())
        {
            return None;
        }
        for hit in QUOTED.captures_iter(input) {
            let text = hit.get(1).or_else(|| hit.get(2))?.as_str();
            let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                ints.insert(text);
            }
        }
    }
    (ints.len() < required).then(|| {
        format!(
            "问题要求 {required} 个不同的整数文本，实验条件只列出 {} 个。请补齐输入并核对观察结果",
            ints.len()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn article() -> Article {
        serde_json::from_value(json!({"key":"branch","title":"判断","question":"以两个整数文本和非法文本作为输入",
            "source":{"path":"lib.rs","symbol":"gate","start":1,"end":1},
            "coverage":{"stages":["branch"],"condition":"分别以 \"42\" 和 \"invalid\" 为输入","observe":"观察结果"}})).unwrap()
    }

    #[test]
    fn only_known_named_predictions_are_rendered_in_signature_order() {
        let raw = "fn gate(on:bool,n:u64)->bool{on && n>18446744073709551614}";
        let (sites, tree) = shared_statements::parse("lib.rs", raw).unwrap();
        let a = article();
        let site = defining_site(&sites, &a.source).unwrap();
        let cases = derive(&a, site.syntax_node(&tree).unwrap(), raw).unwrap();
        let payload = json!(cases);
        assert_eq!(
            payload["predictions"][1]["arguments"],
            json!([true, u64::MAX])
        );
        let cases: Cases = serde_json::from_value(payload).unwrap();
        let named = "gate(n = 18446744073709551615, on=true)";
        let call = "gate(true, 18446744073709551615)";
        assert_eq!(
            cases.positional(&format!("输入：{named} 和 {named}")),
            format!("输入：{call} 和 {call}")
        );
        for other in [
            format!("obj.{named}"),
            format!("other::{named}"),
            format!("another_{named}"),
            named.replace("true", "false"),
            named.replace("on=", "on=="),
            named.replace("on=", "missing="),
            named.replace("on=", "n="),
            named.replace("on=true", "on=true,on=false"),
            named.replace("15,", "16,"),
        ] {
            assert_eq!(cases.positional(&other), other);
        }
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let mut d: Draft = decode(&vars["article_draft"]).unwrap();
        m.source_path = "lib.rs".into();
        m.symbol = "gate".into();
        m.code = vec![raw.into()];
        m.boundary_cases = Some(Box::new(cases));
        d.example_input = named.into();
        d.introduction = named.into();
        for out in [render_article(&m, &d).0, render_article(&m, &d).1] {
            assert!(!out.contains(named));
            assert_eq!(out.matches(call).count(), 3);
        }
        m.experiment = Some(Experiment {
            article: a.key,
            revision: m.revision.clone(),
            probe_sha256: "a".repeat(64),
            input: named.into(),
            result: "true".into(),
        });
        assert!(render_article(&m, &d).0.contains(&format!("输入：{named}")));
    }

    #[test]
    fn primary_binds_only_the_selected_call_and_preserves_measured_values() {
        let raw = "bool gate(bool on, int n){ return on && n > 10; }";
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.source_path = "gate.cpp".into();
        m.symbol = "gate".into();
        m.start_line = 1;
        m.code = vec![raw.into()];
        m.coverage = article().coverage;
        m.boundary_cases = native("gate.cpp", raw).map(Box::new);
        for condition in [
            "不要调用 gate(true,11)",
            "gate(false,11)",
            "gate(true,11) && other",
            "gate(true,11)，再调用 gate(true,10)",
            "gate(true, 12)",
            "obj.gate(true,11)",
            "gate(true,1 1)",
        ] {
            m.coverage.as_mut().unwrap().condition = condition.into();
            assert!(primary(&m).is_none(), "{condition}");
        }
        for (condition, call, result) in [
            ("调用 gate(true,11)，观察条件", "gate(true, 11)", "true"),
            ("gate( true , 10 )", "gate(true, 10)", "false"),
        ] {
            m.coverage.as_mut().unwrap().condition = condition.into();
            let p = primary(&m).unwrap();
            assert_eq!(p.input, format!("调用函数 {call}"));
            assert_eq!(p.result, format!("函数的预期返回值为 {result}"));
            let reason = "先检查开关，再比较数量是否超过十";
            let draft =
                json!({"example_input":p.input,"example_result":p.result,"example_reason":reason});
            let owner = article_contract::ArticleContract::example_ownership(&m, &draft);
            assert_eq!(owner.source("example_input"), Some("boundary_cases"));
            assert_eq!(owner.source("example_result"), Some("boundary_cases"));
            assert_eq!(owner.source("example_reason"), None);
            let mut issues = article_repair::Failure::default();
            check_example(&m, &p.input, "函数的预期返回值为未知", reason, &mut issues);
            assert!(issues.only_field("example_result"));
        }
        m.experiment = Some(Experiment {
            article: "test".into(),
            revision: m.revision.clone(),
            probe_sha256: "a".repeat(64),
            input: "input".into(),
            result: "out".into(),
        });
        assert!(primary(&m).is_none());
    }

    fn native(path: &str, raw: &str) -> Option<Cases> {
        let mut a = article();
        a.source.path = path.into();
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.source_path = path.into();
        m.symbol = "gate".into();
        m.start_line = 1;
        m.code = vec![raw.into()];
        let mut cases = None;
        local_facts::with_definition(&m, raw, |f, _, _| cases = derive(&a, f, raw));
        cases
    }

    #[test]
    fn integer_pairs_keep_signature_order_and_language_result_types() {
        for (path, raw, want) in [
            (
                "gate.c",
                "int gate(int used,int cap){return used<=cap;}",
                "gate(1, 1) 应返回 1，gate(2, 1) 应返回 0",
            ),
            (
                "gate.cpp",
                "bool gate(unsigned n,unsigned min){return min <= n;}",
                "gate(0, 1) 应返回 false，gate(1, 1) 应返回 true",
            ),
            (
                "lib.rs",
                "fn gate(x:u8,y:u8)->bool { y > x }",
                "gate(0, 1) 应返回 true，gate(1, 1) 应返回 false",
            ),
            (
                "gate.c",
                "int gate(int x,int y){return x > y;}",
                "gate(1, 1) 应返回 0，gate(2, 1) 应返回 1",
            ),
        ] {
            let cases = native(path, raw).unwrap_or_else(|| panic!("{raw}"));
            assert!(cases.note().contains(want), "{}", cases.note());
        }
        for raw in [
            "int gate(int a,unsigned b){return a<b;}",
            "int gate(int a,int b){return a<5;}",
            "int gate(int a,int b){return a<a;}",
            "int gate(int a,int b){return a+1<b;}",
            "int gate(int a,int b,int c){return a<b;}",
        ] {
            assert!(native("gate.c", raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn closed_relation_selects_a_unique_positional_call_and_never_guesses_extra_constraints() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.symbol = "gate".into();
        m.coverage = article().coverage;
        let cases = native("gate.c", "int gate(int size,int max){return size<=max;}").unwrap();
        m.boundary_cases = Some(serde_json::from_value(json!(cases)).unwrap());
        for (condition, call, result) in [
            (
                "构造 size 小于等于 max 的两数组合调用 gate",
                "gate(1, 1)",
                "1",
            ),
            ("max < size", "gate(2, 1)", "0"),
            ("选择 size > max 的输入", "gate(2, 1)", "0"),
            ("调用 gate(2,1)", "gate(2, 1)", "0"),
        ] {
            m.coverage.as_mut().unwrap().condition = condition.into();
            let selected = primary(&m).unwrap();
            assert!(selected.input.starts_with(&format!("调用函数 {call}，")));
            assert!(!selected.input.contains('='));
            assert_eq!(selected.result, format!("函数的预期返回值为 {result}"));
        }
        for condition in [
            "不满足 size <= max",
            "size <= max 且 max = 9",
            "size < max",
            "size >= max",
            "size > max 调用 other",
            "gate(size=2,max=1)",
            "gate(8,9)",
        ] {
            m.coverage.as_mut().unwrap().condition = condition.into();
            assert!(primary(&m).is_none(), "{condition}");
        }
    }

    #[test]
    fn native_cases_preserve_language_and_parameter_order() {
        for (path, raw, want) in [
            (
                "gate.c",
                "int gate(unsigned int n){ return n >= 10; }",
                "gate(9) 应返回 0，gate(10) 应返回 1",
            ),
            (
                "gate.c",
                "_Bool gate(int n, _Bool on){ return on && n > -2; }",
                "gate(-2, 1) 应返回 0，gate(-1, 1) 应返回 1",
            ),
            (
                "gate.cpp",
                "bool gate(bool skip, int n){ return skip || (8 >= n); }",
                "gate(false, 8) 应返回 true，gate(false, 9) 应返回 false",
            ),
            (
                "gate.cpp",
                "int gate(int n){return n < 0;}",
                "gate(-1) 应返回 1，gate(0) 应返回 0",
            ),
        ] {
            let cases = native(path, raw).unwrap_or_else(|| panic!("{raw}"));
            assert!(cases.note().contains(want), "{}", cases.note());
        }
    }

    #[test]
    fn native_cases_decline_ambiguous_types_and_expressions() {
        for raw in [
            "int gate(int n){return n < 010;}",
            "int gate(int n){return n < 10u;}",
            "int gate(int n){return n > 32767;}",
            "int gate(unsigned n){return n > -1;}",
            "int gate(int *n){return n > 0;}",
            "int gate(int n,...){return n > 0;}",
            "int gate(int n){n++;return n > 0;}",
            "int gate(int n){return n > 0 && n < 10;}",
            "int gate(char n){return n > 1;}",
            "int gate(int n){return (n > 1, n < 9);}",
        ] {
            for path in ["gate.c", "gate.cpp"] {
                assert!(native(path, raw).is_none(), "{path}: {raw}");
            }
        }
    }

    fn predict(raw: &str) -> Option<String> {
        let (sites, tree) = shared_statements::parse("lib.rs", raw)?;
        let a = article();
        let site = defining_site(&sites, &a.source)?;
        note(&a, site.syntax_node(&tree)?, raw)
    }

    #[test]
    fn threshold_uses_adjacent_values_and_preserves_argument_order() {
        for (src, want) in [
            (
                "fn gate(n:u32,on:bool)->bool {on && n > 10}",
                "gate(10, true) 应返回 false，gate(11, true) 应返回 true",
            ),
            (
                "fn gate(skip:bool,n:i16)->bool {(20 <= n) || skip}",
                "gate(false, 19) 应返回 false，gate(false, 20) 应返回 true",
            ),
            (
                "fn gate(x:i8)->bool { x < -2 }",
                "gate(-3) 应返回 true，gate(-2) 应返回 false",
            ),
            (
                "fn gate(x:u64)->bool { 9_000 >= x }",
                "gate(9000) 应返回 true，gate(9001) 应返回 false",
            ),
        ] {
            assert!(predict(src).unwrap().contains(want), "{src}");
        }
    }

    #[test]
    fn never_predict_out_of_range_or_partial_expressions() {
        for src in [
            "fn gate(n:u8)->bool{n>255}",
            "fn gate(n:u32)->bool{n>=0}",
            "fn gate(n:i8)->bool{n < -128}",
            "fn gate(n:i32)->bool{let n=n+1; n>2}",
            "fn gate(n:u8)->bool{n>2 && n<5}",
            "fn gate(n:usize)->bool{n>42}",
            "async fn gate(n:i64)->bool{n>1}",
        ] {
            assert_eq!(predict(src), None, "{src}");
        }
    }

    #[test]
    fn repeated_cases_do_not_supply_another_integer_text() {
        let mut a = article();
        assert!(missing_inputs(&a).unwrap().contains("只列出 1 个"));
        for (input, missing) in [
            ("“5”和“5”", true),
            ("“5”和“-7”", false),
            ("例如 \"5\"", false),
            ("任意两种输入", false),
        ] {
            a.coverage.as_mut().unwrap().condition = input.into();
            assert_eq!(missing_inputs(&a).is_some(), missing, "{input}");
        }
    }

    #[test]
    fn outline_and_tasks_share_the_pinned_threshold() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let path = cwd.join("lib.rs");
        std::fs::write(&path, "fn gate(n: u16) -> bool { n >= 128 }").unwrap();
        git(cwd, &["add", "lib.rs"]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(&path, "fn gate(n: u16) -> bool { n > 99 }").unwrap();
        let mut a = article();
        a.question = "比较边界两侧的结果".into();
        let book: Book=serde_json::from_value(json!({"schema_version":SCHEMA,"revision":rev.trim(),"format":"md",
            "outline":{"title":"比较","promise":"观察结果","parts":[{"title":"条件","goal":"验证边界",
            "chapters":[{"key":"cases","title":"比较","goal":"比较边界","articles":[a]}]}]}})).unwrap();
        let guides = shared_statements::guards::guides(cwd, &book);
        let note = &guides["branch"][0];
        assert!(note.contains("gate(127) 应返回 false，gate(128) 应返回 true"));
        assert!(outline_markdown(cwd, &book).contains(note));
        assert!(plan_tasks("sample", &book, true, &guides)
            .unwrap()
            .contains(note));
    }
}
