//! One pinned initializer supplies the operand identities for both the
//! submission gate and the read-only context of a partial revision.
use super::*;
use crate::learn_cite::contains_word;

pub(in crate::code2book) struct Formula {
    pub(super) calc: Calculation,
    operands: [BTreeSet<String>; 2],
}

fn compact_expr(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '`')
        .collect()
}

impl Formula {
    pub(in crate::code2book) fn derive_for(m: &Material) -> Option<Self> {
        let calc = derive(m)?;
        let names = calc.dynamic.as_ref()?;
        let mut operands = [BTreeSet::new(), BTreeSet::new()];
        for (i, expr) in [&calc.left, &calc.right].into_iter().enumerate() {
            let expression = compact_expr(expr);
            // Dropping a struct qualifier must keep the original index.
            // Never equate field[i] and field[j] by their base names.
            if let Some((path, _)) = expression.split_once('[') {
                if path.ends_with(&format!("->{}", names[i]))
                    || path.ends_with(&format!(".{}", names[i]))
                {
                    operands[i].insert(expression[path.len() - names[i].len()..].to_string());
                }
            }
            operands[i].insert(expression);
            operands[i].insert(names[i].clone());
            if let Some(pair) = m
                .calculation_origins
                .as_ref()
                .and_then(|v| v.get("field_access"))
            {
                if pair["read"]["symbol"] == names[i] {
                    if let Some(field) = pair["field"].as_str().filter(|s| identifier(s)) {
                        operands[i].insert(field.to_string());
                    }
                }
            }
        }
        // An ambiguous short name cannot establish operand order.
        if !operands[0].is_disjoint(&operands[1]) {
            return None;
        }
        Some(Self { calc, operands })
    }

    pub(super) fn indexed_right(&self) -> impl Iterator<Item = &str> {
        self.operands[1].iter().filter(|s| s.ends_with(']')).map(String::as_str)
    }

    fn mentions(&self, text: &str) -> bool {
        contains_word(text, &self.calc.name)
            || self
                .operands
                .iter()
                .flatten()
                .any(|id| contains_word(text, id))
    }

    // Only the engine's exact example binds the otherwise arbitrary A/B.
    fn example_aliases(&self, m: &Material, result: &str) -> bool {
        m.coverage
            .as_ref()
            .and_then(|c| self.calc.example(c))
            .is_some_and(|e| e.example_result == result)
    }

    fn conflicts(&self, text: &str, term: Option<&str>, aliases: bool) -> bool {
        let name = &self.calc.name;
        // Local definitions and actual C identifiers outrank example labels.
        let labels = aliases.then(|| compact_expr(text));
        let aliases = aliases
            && !self
                .operands
                .iter()
                .any(|side| side.contains("A") || side.contains("B"))
            && !["A是", "B是", "A为", "B为", "A=", "B="]
                .iter()
                .any(|marker| labels.as_deref().is_some_and(|s| s.contains(marker)));
        let commutative = matches!(self.calc.op.as_str(), "+" | "*" | "&" | "|" | "^");
        for sentence in text.split_inclusive(['。', '！', '？', '?', '；', ';', '\n']) {
            if sentence.ends_with(['？', '?']) {
                continue;
            }
            for clause in sentence
                .trim_end_matches(['。', '！', '；', ';'])
                .split(['，', ','])
            {
                if [
                    "假设",
                    "假定",
                    "如果",
                    "若",
                    "举例",
                    "例如",
                    "不是",
                    "并非",
                    "不能",
                    "不应",
                    "错误",
                    "误以为",
                    "避免",
                    "是否",
                ]
                .iter()
                .any(|s| clause.contains(s))
                {
                    continue;
                }
                let assignment = clause.match_indices(name).find_map(|(i, _)| {
                    if clause[..i].ends_with(|c: char| {
                        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '>')
                    }) {
                        return None;
                    }
                    let tail = clause[i + name.len()..].trim_start_matches([' ', '`']);
                    ["=", "＝", "等于", "为", "是"]
                        .iter()
                        .find_map(|op| tail.strip_prefix(op))
                });
                let Some(rhs) = assignment.or_else(|| {
                    term.filter(|key| contains_word(key, name))?;
                    Some(match clause.rsplit_once("等于") {
                        Some((subject, expr))
                            if !subject.contains(['不', '非'])
                                && !subject
                                    .bytes()
                                    .any(|b| b.is_ascii_alphabetic() || b == b'_') =>
                        {
                            expr
                        }
                        _ => clause,
                    })
                }) else {
                    continue;
                };
                let expr = compact_expr(rhs);
                let expr = expr.strip_suffix("的结果").unwrap_or(&expr);
                for (symbol, op) in [
                    (">>", ">>"),
                    ("<<", "<<"),
                    ("右移", ">>"),
                    ("左移", "<<"),
                    ("+", "+"),
                    ("-", "-"),
                    ("*", "*"),
                    ("/", "/"),
                    ("%", "%"),
                    ("&", "&"),
                    ("|", "|"),
                    ("^", "^"),
                    ("×", "*"),
                ] {
                    for (pos, _) in expr.match_indices(symbol) {
                        let lhs = &expr[..pos];
                        let mut rhs = &expr[pos + symbol.len()..];
                        if matches!(symbol, "右移" | "左移") {
                            rhs = rhs.strip_suffix('位').unwrap_or(rhs);
                        }
                        let same =
                            self.pair_matches(lhs, rhs) || aliases && (lhs, rhs) == ("A", "B");
                        let reverse =
                            self.pair_matches(rhs, lhs) || aliases && (lhs, rhs) == ("B", "A");
                        if (same || reverse) && (op != self.calc.op || reverse && !commutative) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    // Check an explicit ratio against an exactly divisible unsigned input.
    // Do not infer the runtime value of either operand.
    // A lower bound on B cannot supply an exact quotient. Only check
    // statements using the engine's own example and its A/B convention.
    fn symbolic_bound_conflict(&self, text: &str, aliases: bool) -> Option<String> {
        if !aliases || self.calc.op != ">>" || self.operands.iter().any(|side| {
            side.contains("A") || side.contains("B")
        }) {
            return None;
        }
        static EXACT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"A非负[、，,且]B(?:至少为?1|>=1|≥1)",
                r"(?:且移位(?:有效|合法))?时[，,]?(?:则)?结果(?:为|是|等于|至少为)",
                r"A的(?:一半|二分之一|1/2)"
            )).unwrap()
        });
        for part in text.split_inclusive(['。', '！', '？', '?', '；', ';', '\n']) {
            if part.ends_with(['？', '?']) || ["并非", "不能", "错误", "误以为", "是否"]
                .iter().any(|word| part.contains(word)) {
                continue;
            }
            if EXACT.is_match(&compact_expr(part)) {
                let smaller = proof::evaluate(8, ">>", 2)?;
                return Some(format!("B 至少为 1 只给出上界。例如 8 >> 2 = {smaller}，小于 8 的一半。请区分 B 等于 1 与 B 至少为 1。"));
            }
        }
        None
    }

    fn ratio_conflict(&self, text: &str) -> Option<String> {
        if self.calc.op != ">>" || !text.contains("右移") {
            return None;
        }
        static RATIO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
            r"右移\s*([0-9]{1,2})\s*位[，, ]*(?:即|得到|得|等于|相当于|结果为|默认补到|补到|是|为)\s*",
            r"(?:原值的|原数的|最大容量的|容量的)?(一半|[二四八]分之一|[0-9]+分之一|1/[0-9]+)"
        )).unwrap()
        });
        for clause in text.split_inclusive(['。', '！', '？', '?', '；', ';', '\n']) {
            if clause.ends_with(['？', '?']) {
                continue;
            }
            for hit in RATIO.captures_iter(clause) {
                let prior = clause[..hit.get(0)?.start()].rsplit(['，', ',']).next()?;
                if ["并非", "不是", "不能", "不应", "误以为", "错误", "是否"]
                    .iter()
                    .any(|w| prior.contains(w))
                {
                    continue;
                }
                let shift = hit[1].parse::<u32>().ok()?;
                if shift > 14 {
                    continue;
                }
                let divisor = match &hit[2] {
                    "一半" | "二分之一" => 2,
                    "四分之一" => 4,
                    "八分之一" => 8,
                    other => other
                        .trim_end_matches("分之一")
                        .trim_start_matches("1/")
                        .parse::<u32>()
                        .ok()?,
                };
                let expected = 1u32 << shift;
                if divisor != expected {
                    let result = proof::evaluate(expected, ">>", shift)?;
                    return Some(format!("无符号整数右移 {shift} 位相当于除以 {expected} 后向下取整。例如 {expected} >> {shift} = {result}。此例只核对运算关系，不代表实际读数。"));
                }
            }
        }
        None
    }

    pub(in crate::code2book) fn review_conflict(&self, reason: &str) -> Option<String> {
        // The rejected quotation itself can be wrong. Only check the
        // proposed correction when one was explicitly supplied.
        let suggestion = reason.rsplit_once("建议").map_or(reason, |(_, s)| s);
        self.ratio_conflict(suggestion)
    }

    pub(super) fn pair_matches(&self, a: &str, b: &str) -> bool {
        self.operands[0].contains(a) && self.operands[1].contains(b)
    }

    fn check_field(
        &self,
        key: &str,
        text: &str,
        aliases: bool,
        issues: &mut article_repair::Failure,
    ) {
        if let Some(reason) = self.ratio_conflict(text)
            .or_else(|| self.symbolic_bound_conflict(text, aliases))
        {
            issues.add(key, reason);
        } else if self.conflicts(text, key.strip_prefix("terms."), aliases) {
            issues.add(
                key,
                format!(
                    "{}的初始化式为 {} = {} {} {}，请核对运算符和左右操作数顺序。",
                    self.calc.location(),
                    self.calc.name,
                    self.calc.left,
                    self.calc.op,
                    self.calc.right
                ),
            );
        }
    }

    pub(in crate::code2book::article_batches) fn check_body(
        &self,
        m: &Material,
        body: &Body,
        result: &str,
        issues: &mut article_repair::Failure,
    ) {
        let aliases = self.example_aliases(m, result);
        for (key, text) in &body.terms {
            self.check_field(&format!("terms.{key}"), text, aliases, issues);
        }
        for (key, text) in [
            ("explanation", &body.explanation),
            ("self_check", &body.self_check),
            ("answer", &body.answer),
        ] {
            self.check_field(key, text, aliases, issues);
        }
    }

    pub(in crate::code2book) fn check(
        &self,
        m: &Material,
        d: &Draft,
        issues: &mut article_repair::Failure,
    ) {
        let aliases = self.example_aliases(m, &d.example_result);
        let mut check = |key: &str, text: &str| self.check_field(key, text, aliases, issues);
        for (key, text) in [
            ("introduction", &d.introduction),
            ("explanation", &d.explanation),
            ("recap", &d.recap),
            ("example_input", &d.example_input),
            ("example_reason", &d.example_reason),
            ("example_result", &d.example_result),
            ("self_check", &d.self_check),
            ("answer", &d.answer),
        ] {
            check(key, text);
        }
        for (key, text) in &d.terms {
            check(&format!("terms.{key}"), text);
        }
        for (line, text) in &d.notes {
            check(&format!("notes.{line}"), text);
        }
    }

    pub(in crate::code2book) fn related(
        &self,
        draft: &Value,
        scope: &[String],
        out: &mut BTreeSet<String>,
    ) {
        let refers = |key: &str| {
            self.mentions(key)
                || article_repair::field(draft, key)
                    .as_str()
                    .is_some_and(|s| self.mentions(s))
        };
        let linked = scope.iter().any(|k| k == "terms" || refers(k));
        if !linked {
            return;
        }
        for key in [
            "introduction",
            "explanation",
            "example_input",
            "example_result",
            "example_reason",
            "recap",
            "self_check",
            "answer",
        ] {
            if refers(key) {
                out.insert(key.into());
            }
        }
        if !scope.iter().any(|k| k == "terms") {
            if let Some(terms) = draft["terms"].as_object() {
                for name in terms.keys().filter(|name| self.mentions(name)) {
                    out.insert(format!("terms.{name}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Material, Draft) {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.question = "如何计算 count？".into();
        m.coverage = Some(
            serde_json::from_value(
                json!({"condition":"首次申请一块内存","observe":"读取计算结果","stages":["state"]}),
            )
            .unwrap(),
        );
        m.code = "void alloc(void) {\n unsigned count = capacity() >> cfg->order;\n}"
            .lines()
            .map(str::to_string)
            .collect();
        m.calculation_origins =
            Some(json!({"field_access":{"read":{"symbol":"capacity"},"field":"limit"}}));
        let mut d: Draft = decode(&vars["article_draft"]).unwrap();
        let sample = derive(&m)
            .unwrap()
            .example(m.coverage.as_ref().unwrap())
            .unwrap();
        d.example_result = sample.example_result;
        d.example_reason = sample.example_reason;
        d.explanation = "初始化 count = limit >> order。".into();
        d.terms
            .insert("count（数量）".into(), "本次计算得到的数量。".into());
        d.notes.insert(44, "本行结束函数体，返回调用方。".into());
        (m, d)
    }

    #[test]
    fn shift_upper_bound_is_not_an_equality_in_the_recap() {
        let (m, mut d) = fixture();
        let formula = Formula::derive_for(&m).unwrap();
        let bad = "在 A 非负、B 至少为 1 且移位有效时结果为 A 的一半向下取整。";
        d.recap = bad.into();
        let mut issues = article_repair::Failure::default();
        formula.check(&m, &d, &mut issues);
        assert!(issues.rejection().contains(r#"TARGETS: ["recap"]"#));
        assert!(issues.reason().contains("8 >> 2 = 2"));
        assert!(formula.symbolic_bound_conflict(bad, false).is_none());
        for ok in [
            bad.replace("结果为", "结果至多为"),
            bad.replace("至少为", "等于"),
            bad.replace('。', "吗？"),
        ] {
            assert!(formula.symbolic_bound_conflict(&ok, true).is_none());
        }
    }

    #[test]
    fn one_source_identifies_only_the_conflicting_fields() {
        let (m, mut d) = fixture();
        let formula = Formula::derive_for(&m).unwrap();
        d.terms
            .insert("count（数量）".into(), "limit 左移 order 位的结果。".into());
        d.example_reason = "本例的 count = B >> A。".into();
        d.notes
            .insert(43, "本行 count = capacity() * cfg->order。".into());
        let mut issues = article_repair::Failure::default();
        formula.check(&m, &d, &mut issues);
        let reason = issues.rejection();
        assert!(
            reason.contains(r#"TARGETS: ["example_reason","notes.43","terms.count（数量）"]"#),
            "{reason}"
        );
        assert!(reason.contains("count = capacity() >> cfg->order"));
        d.example_result = "另一个例子，不沿用符号。".into();
        let mut issues = article_repair::Failure::default();
        formula.check(&m, &d, &mut issues);
        assert!(!issues.rejection().contains("example_reason"));
    }

    #[test]
    fn aliases_do_not_override_scope_or_commutativity() {
        let (mut m, _) = fixture();
        let formula = Formula::derive_for(&m).unwrap();
        for ok in [
            "count = capacity() >> cfg->order。",
            "count = limit 右移 order 位。",
            "count = A << B。",
            "other_count = limit << order。",
            "count = limit << order 吗？",
            "不要误以为 count = limit * order。",
            "count = limit * other。",
        ] {
            assert!(!formula.conflicts(ok, None, false), "{ok}");
        }
        assert!(!formula.conflicts("A 是另一个量，B 是偏移，count = A << B。", None, true));
        m.code[1] = " unsigned count = capacity() + cfg->order;".into();
        let formula = Formula::derive_for(&m).unwrap();
        assert!(!formula.conflicts("count = order + capacity", None, false));
        assert!(formula.conflicts("count = order - capacity", None, false));
    }

    #[test]
    fn short_member_notation_preserves_the_pinned_index() {
        let (mut m, _) = fixture();
        m.code[1] = " unsigned count = capacity() >> cfg->order[bin];".into();
        let formula = Formula::derive_for(&m).unwrap();
        let term = Some("count（数量）");
        assert!(formula.conflicts("本函数里等于 limit << order[bin]。", term, false));
        for ok in [
            "本函数里等于 limit >> order[bin]。",
            "本函数里等于 limit << order[other]。",
            "other 等于 limit << order[bin]。",
            "不等于 limit << order[bin]。",
        ] {
            assert!(!formula.conflicts(ok, term, false), "{ok}");
        }
    }

    #[test]
    fn glossary_revision_reads_the_example_without_acquiring_write_access() {
        let (m, d) = fixture();
        let mut vars = article_repair::tests::fixture();
        vars.insert("material".into(), json!(m).to_string());
        vars.insert("article_draft".into(), json!(d).to_string());
        let repair = article_repair::Repair::prepare(
            &vars,
            "VERDICT: REJECT\nTARGETS: [\"terms.count（数量）\"]\nterms.count（数量）：解释数量",
        )
        .unwrap()
        .unwrap();
        let prompt = repair.prompt(&vars["material"]);
        let context = prompt
            .split_once("只读关联字段：")
            .unwrap()
            .1
            .split_once("\n待修字段：")
            .unwrap()
            .0;
        assert!(context.contains("example_result") && context.contains("explanation"));
        assert!(!context.contains("terms.count（数量）"));
        let patch = |target: &str, value: &str| {
            let mut candidate = json!({"changes":[{"target":target,"value":value}]});
            repair.binding().bind(&mut candidate).unwrap();
            candidate.to_string()
        };
        assert!(repair
            .apply(&patch("example_result", "不应改写只读的结果。"))
            .is_err());
        let error = repair
            .apply_checked(&patch(
                "terms.count（数量）",
                "错误公式如下，count = A << B。",
            ))
            .unwrap_err();
        assert!(
            error
                .issues
                .iter()
                .any(|issue| issue.path == "/changes/0/value" && issue.message.contains("操作数")),
            "{error:?}"
        );
    }

    #[test]
    fn false_review_arithmetic_is_rechecked_without_losing_valid_siblings() {
        use crate::code2book::article_findings::{evidence::EvidenceReview, normalize};
        let (m, d) = fixture();
        let mut vars = article_repair::tests::fixture();
        vars.insert("material".into(), json!(m).to_string());
        vars.insert("article_draft".into(), json!(d).to_string());
        let bad="FIX: explanation | [FACT]「初始化 count」「capacity()」建议改为右移 1 位，得到最大容量的四分之一";
        let good = "FIX: recap | [GAP]「cfg->order」缺少右操作数来源";
        let mixed = normalize(&format!("VERDICT: REJECT\n{bad}\n{good}")).unwrap();
        let mut review = EvidenceReview::default();
        let reason = review.assess(&vars, &mixed).unwrap_err();
        assert!(reason.contains("2 >> 1 = 1"), "{reason}");
        let kept = review.assess(&vars, "VERDICT: PASS").unwrap().unwrap();
        assert!(kept.contains("缺少右操作数来源") && !kept.contains("四分之一"));
        let formula = Formula::derive_for(&m).unwrap();
        assert!(formula.ratio_conflict("右移 2 位得到一半。").is_some());
        for ok in [
            "右移 1 位得到一半。",
            "右移 2 位得到四分之一。",
            "不是右移 1 位得到四分之一。",
            "右移 1 位得到四分之一？",
        ] {
            assert!(formula.ratio_conflict(ok).is_none(), "{ok}");
        }
    }
}
