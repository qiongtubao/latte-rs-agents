//! Only a pinned declaration can supply a calculation. Coverage is an
//! observation plan, not an execution trace or proof of a particular path.
use super::*;

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Conclusion {
    Exact { value: u32 },
    Range { min: u32, max: u32 },
    Symbolic,
}

// Plain decimal C int literals only. Stay within the portable positive
// range even for intermediate results. In particular 010 is not ten.
fn decimal(s: &str) -> Option<u32> {
    if !s.bytes().all(|b| b.is_ascii_digit()) || (s.starts_with('0') && s.len() > 1) {
        return None;
    }
    s.parse().ok().filter(|n| *n <= 32767)
}

impl Calculation {
    fn conclusion(&self) -> Option<Conclusion> {
        if self.dynamic.is_some() {
            return Some(Conclusion::Symbolic);
        }
        let a = decimal(&self.left)?;
        if self.op == ">>" && self.right_read && a > 0 {
            // For a defined shift of a positive literal, promotion to an
            // unsigned type cannot make the result larger than the input.
            return Some(Conclusion::Range { min: 0, max: a });
        }
        let b = decimal(&self.right)?;
        let value = match self.op.as_str() {
            ">>" if b < 16 => a >> b,
            "<<" if b < 16 => a << b,
            "+" => a + b,
            "-" => a.checked_sub(b)?,
            "*" => a * b,
            "/" => a.checked_div(b)?,
            "%" => a.checked_rem(b)?,
            "&" => a & b,
            "|" => a | b,
            "^" => a ^ b,
            _ => return None,
        };
        (value <= 32767).then_some(Conclusion::Exact { value })
    }

    fn evidence(&self) -> Option<Value> {
        let conclusion = self.conclusion()?;
        let boundary = match conclusion {
            Conclusion::Exact { .. } => "仅证明此处初始化的计算值，不证明执行过该路径。",
            Conclusion::Range { .. } => "移位有效时的保守范围，具体结果依赖右操作数。",
            Conclusion::Symbolic => "源码证明计算关系。初始化值、配置默认值和观察计划不能单独证明本次读取值。可列出有依据的条件推演，不要求唯一数值。",
        };
        Some(json!({
            "lines":[self.first, self.first + 1], "target":self.name,
            "left":self.left, "operator":self.op, "right":self.right,
            "conclusion":conclusion, "boundary":boundary
        }))
    }

    pub(in crate::code2book::article_batches) fn example(
        &self,
        coverage: &Coverage,
    ) -> Option<Example> {
        let result = match self.conclusion()? {
            Conclusion::Exact { value } => format!(
                "按源码推算，{} 的初始化结果为 {value}。", self.name),
            Conclusion::Range { min, max } => format!(
                "按源码推算，移位位数有效时，{} 的初始化结果在 {min} 到 {max} 之间。具体值取决于本次读取的移位位数。", self.name),
            Conclusion::Symbolic => format!(
                "按源码推算，{} = A {} B，其中 A 是本次读取的 {}，B 是本次读取的 {}。本例没有实测记录，代入同一次计算的两个读数才能核对实际结果。",
                self.name, self.op, self.left, self.right),
        };
        Some(Example {
            example_input: if coverage.condition.chars().count() < 8 {
                format!("本例的输入条件是{}。", coverage.condition)
            } else {
                coverage.condition.clone()
            },
            example_reason: format!(
                "执行到第 {}–{} 行时，将左操作数 {} 与右操作数 {} 按 {} 运算，两行合起来只做一次初始化。计划观察的内容是{}。",
                self.first, self.first + 1, self.left, self.right, self.op, coverage.observe.trim_end_matches('。')
            ),
            example_result: result,
        })
    }
}

pub(in crate::code2book) fn calculation_evidence(m: &Material) -> Option<Value> {
    derive(m)?.evidence()
}

// Never trust a model-supplied marker or freeze an author's own result.
// Reconstruct ownership from the expression and exact generated text.
pub(in crate::code2book) fn fixed_result(m: &Material, draft: &Value) -> Option<Value> {
    let calc = derive(m)?;
    let example = calc.example(m.coverage.as_ref()?)?;
    if draft.get("example_result")?.as_str()? != example.example_result {
        return None;
    }
    calc.evidence()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material(left: &str, right: &str) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.question = "如何计算 count？".into();
        m.coverage = Some(
            serde_json::from_value(json!({
                "condition":"首次申请 64 字节","observe":"记录 count","stages":["state"]
            }))
            .unwrap(),
        );
        m.code = format!("void alloc(void) {{\n unsigned count = {left}\n {right};\n}}")
            .lines()
            .map(str::to_owned)
            .collect();
        m
    }

    #[test]
    fn conclusions_are_limited_to_portable_defined_operations() {
        let proof = |a, b| calculation_evidence(&material(a, b)).map(|v| v["conclusion"].clone());
        assert_eq!(proof("13", ">> 2"), Some(json!({"kind":"exact","value":3})));
        assert_eq!(proof("10", "+ 2"), Some(json!({"kind":"exact","value":12})));
        assert_eq!(
            proof("13", ">> cfg->shift"),
            Some(json!({"kind":"range","min":0,"max":13}))
        );
        for (a, b) in [
            ("13", "/ 0"),
            ("13", ">> 16"),
            ("010", "+ 1"),
            ("1", "- 2"),
            ("300", "* 300"),
            ("1", "<< 15"),
            ("table[i]", ">> 2"),
            ("size()", "+ 2"),
        ] {
            assert!(proof(a, b).is_none(), "{a} {b}");
        }
        let mut m = material("get_size()", ">> cfg->shift");
        m.experiment = Some(Experiment {
            article: "a".into(),
            revision: "abc".into(),
            probe_sha256: "a".repeat(64),
            input: "input".into(),
            result: "output".into(),
        });
        assert!(calculation_evidence(&m).is_none());
    }

    #[test]
    fn fixed_formula_is_not_a_license_to_discard_other_findings_or_approve() {
        let mut m = material("get_size(&table[i])", ">> cfg->shift[i]");
        m.calculation_origins = Some(json!({"member_writes":[{"code":"cfg->shift[i] = 1;"}]}));
        assert_eq!(
            calculation_evidence(&m).unwrap()["conclusion"]["kind"],
            "symbolic"
        );
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let generated = derive(&m)
            .unwrap()
            .example(m.coverage.as_ref().unwrap())
            .unwrap();
        draft["example_result"] = json!(generated.example_result);
        vars.insert("material".into(), json!(m).to_string());
        vars.insert("article_draft".into(), draft.to_string());
        let shown = article_repair::separate_source_notes(&vars, &vars["article_draft"]).unwrap();
        let view: Value = decode(&shown).unwrap();
        assert_eq!(
            view["read_only_calculation"]["conclusion"]["kind"],
            "symbolic"
        );
        let allowed = view["editable_targets"].as_array().unwrap();
        assert!(!allowed.contains(&json!("example_result")));
        assert!(allowed.contains(&json!("example_reason")));
        let only = article_findings::normalize(
            "VERDICT: REJECT\nFIX: example_result | 首次申请就应给出结果数值",
        )
        .unwrap();
        assert!(article_repair::review_conflict(&vars, &only).is_some());
        assert!(article_repair::Repair::prepare(&vars, &only).is_err());
        assert!(article_findings::filter_after_recheck(&vars, &only, true).is_none());
        let mixed = article_findings::normalize("VERDICT: REJECT\nFIX: example_result | 未给出数值\nFIX: example_reason | 初始化与本次读取混淆").unwrap();
        let kept = article_findings::filter_rejection(&vars, &mixed).unwrap();
        assert_eq!(article_repair::targets(&kept).unwrap(), ["example_reason"]);
        assert!(kept.contains("初始化与本次读取混淆"));
        assert!(article_repair::Repair::prepare(&vars, &kept)
            .unwrap()
            .is_some());
        draft["example_result"] = json!("根据初始值推算 count=10。");
        vars.insert("article_draft".into(), draft.to_string());
        assert!(fixed_result(&m, &draft).is_none());
        assert!(article_repair::Repair::prepare(&vars, &only)
            .unwrap()
            .is_some());
        assert!(
            article_contract::prose_error(&m, draft["example_result"].as_str().unwrap()).is_some()
        );
    }
}
