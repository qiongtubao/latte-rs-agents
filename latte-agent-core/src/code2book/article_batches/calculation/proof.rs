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

// Fold only complete subtrees. Each intermediate result must be safe
// independently, even when the final expression would fit in an int.
pub(super) fn constant(node: tree_sitter::Node<'_>, source: &str) -> Option<u32> {
    fn visit(node: tree_sitter::Node<'_>, source: &str, depth: u8) -> Option<u32> {
        let node = ungroup(node)?;
        match node.kind() {
            "number_literal" => decimal(&source[node.byte_range()]),
            "binary_expression" if depth > 0 && node.named_child_count() == 2 => {
                let op = node.child_by_field_name("operator")?;
                let a = visit(node.child_by_field_name("left")?, source, depth - 1)?;
                let b = visit(node.child_by_field_name("right")?, source, depth - 1)?;
                evaluate(a, &source[op.byte_range()], b)
            }
            _ => None,
        }
    }
    visit(node, source, 12)
}

fn evaluate(a: u32, op: &str, b: u32) -> Option<u32> {
    let value = match op {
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
    (value <= 32767).then_some(value)
}

impl Calculation {
    fn conclusion(&self) -> Option<Conclusion> {
        if self.dynamic.is_some() {
            return Some(Conclusion::Symbolic);
        }
        let a = self.constants[0]?;
        if self.op == ">>" && self.right_read && a > 0 {
            return Some(Conclusion::Range { min: 0, max: a });
        }
        let value = evaluate(a, &self.op, self.constants[1]?)?;
        Some(Conclusion::Exact { value })
    }

    fn evidence(&self) -> Option<Value> {
        let conclusion = self.conclusion()?;
        let boundary = match conclusion {
            Conclusion::Exact { .. } => "仅证明此处初始化的计算值，不证明执行过该路径。",
            Conclusion::Range { .. } => "移位有效时的保守范围，具体结果依赖右操作数。",
            Conclusion::Symbolic => "源码证明计算关系。初始化值、配置默认值和观察计划不能单独证明本次读取值。可列出有依据的条件推演，不要求唯一数值。",
        };
        Some(json!({
            "lines":[self.first, self.last], "target":self.name,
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
                "执行到{}时，将左操作数 {} 与右操作数 {} 按 {} 运算，{}计划观察的内容是{}。",
                self.location(),
                self.left,
                self.right,
                self.op,
                if self.last == self.first + 1 {
                    "两行合起来只做一次初始化。"
                } else {
                    "用结果初始化变量。"
                },
                coverage.observe.trim_end_matches('。')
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
    let mut proof = calc.evidence()?;
    // Only the exact condition-only example is engine-owned. Fixed arguments,
    // experiments, legacy contracts and author edits retain their own rules.
    if let Some(contract) = &m.article_contract {
        let evidence = &contract["evidence"];
        if contract["version"] == 1
            && contract["example_mode"] == "prediction"
            && evidence["example_input"] == json!(["coverage.condition"])
            && evidence["example_reason"]
                .as_array()
                .is_some_and(|v| v.iter().any(|k| k == "calculation_evidence"))
            && draft["example_input"] == example.example_input
            && draft["example_reason"].is_string()
        {
            proof["example_input"] =
                json!({"source":"coverage.condition","explain_in":"example_reason"});
        }
    }
    Some(proof)
}

pub(in crate::code2book) fn fixed_input(m: &Material, draft: &Value) -> bool {
    fixed_result(m, draft).is_some_and(|proof| proof.get("example_input").is_some())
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

    fn source(code: &str) -> Material {
        let mut m = material("1", "+ 1");
        m.code = code.lines().map(str::to_owned).collect();
        m
    }

    #[test]
    fn one_line_initializers_keep_parameter_evidence_and_following_call_distinct() {
        let m = source("FAST_INLINE void\nalloc(unsigned rem) {\n size_t cached = load();\n unsigned count = cached - rem;\n send(ctx, buf,\n      &info[index], count);\n}");
        let proof = calculation_evidence(&m).unwrap();
        assert_eq!(proof["lines"], json!([45, 45]));
        assert_eq!(proof["conclusion"]["kind"], "symbolic");
        let calc = derive(&m).unwrap();
        let mut notes = BTreeMap::new();
        calc.seed(&[45, 46, 47], &mut notes);
        assert!(!notes[&45].contains("下一行"));
        assert!(notes[&46].contains("ctx、buf"));
        assert!(notes[&47].contains("第 4 个实参"));
        assert!(!calc
            .example(m.coverage.as_ref().unwrap())
            .unwrap()
            .example_reason
            .contains("两行"));
        let header = source(
            "static inline void alloc(unsigned n) {\n unsigned count = get_size(bin, info) - n;\n}",
        );
        assert_eq!(
            calculation_evidence(&header).unwrap()["conclusion"]["kind"],
            "symbolic"
        );
    }

    #[test]
    fn source_ranges_follow_the_declaration_and_constants_check_every_step() {
        let m = source("void alloc(void) {\n unsigned count = (\n (8 + 5)\n >> (1 + 1));\n}");
        let proof = calculation_evidence(&m).unwrap();
        assert_eq!(proof["lines"], json!([43, 45]));
        assert_eq!(proof["conclusion"], json!({"kind":"exact","value":3}));
        let mut notes = BTreeMap::new();
        derive(&m).unwrap().seed(&[43, 44, 45], &mut notes);
        assert!(notes.is_empty());
        assert_eq!(
            calculation_evidence(&material("13 >>", "2")).unwrap()["conclusion"],
            proof["conclusion"]
        );
        for code in [
            "FAST_INLINE void alloc(void) {\n unsigned count = 1 + ;\n}",
            "void alloc(void) {\n unsigned count = 1 + 2; use(count);\n}",
            "void alloc(void) {\n unsigned count = FOO - BAR;\n}",
        ] {
            assert!(calculation_evidence(&source(code)).is_none(), "{code}");
        }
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
            ("(32767 + 1)", ">> 1"),
            ("8", "/ (4 - 4)"),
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

    #[test]
    fn only_a_reconstructed_condition_routes_input_findings_to_the_reason() {
        let m = material("get_size()", ">> cfg->shift");
        let example = derive(&m)
            .unwrap()
            .example(m.coverage.as_ref().unwrap())
            .unwrap();
        let mut snapshot = json!(m);
        snapshot["article_contract"] = json!({"version":1,"example_mode":"prediction",
            "evidence":{"example_input":["coverage.condition"], "example_reason":["code","calculation_evidence"]}});
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        draft["example_input"] = json!(example.example_input);
        draft["example_result"] = json!(example.example_result);
        vars.insert("material".into(), snapshot.to_string());
        vars.insert("article_draft".into(), draft.to_string());
        let shown = article_repair::separate_source_notes(&vars, &vars["article_draft"]).unwrap();
        let view: Value = decode(&shown).unwrap();
        let allowed = view["editable_targets"].as_array().unwrap();
        assert!(!allowed.contains(&json!("example_input")));
        assert!(allowed.contains(&json!("example_reason")));
        let raw = article_findings::normalize("VERDICT: REJECT\nFIX: example_input | 需要交代两个读数的来源\nFIX: example_reason | 说明适用条件\nFIX: recap | 补充边界").unwrap();
        let routed = article_findings::filter_rejection(&vars, &raw).unwrap();
        assert_eq!(
            article_repair::targets(&routed).unwrap(),
            ["example_reason", "recap"]
        );
        assert!(routed.contains("example_reason：需要交代两个读数的来源"));
        assert!(routed.contains("example_reason：说明适用条件"));
        assert!(routed.contains("recap：补充边界"));
        assert!(article_findings::filter_rejection(&vars, &routed).is_none());
        assert_eq!(
            article_repair::check_rejection(&raw, &vars["material"], &vars["article_draft"])
                .unwrap(),
            routed
        );
        assert_eq!(article_repair::remaining_targets(&raw, &vars), Some(2));
        let only =
            article_findings::normalize("VERDICT: REJECT\nFIX: example_input | 缺少推演").unwrap();
        let kept = article_findings::filter_after_recheck(&vars, &only, true).unwrap();
        assert_eq!(article_repair::targets(&kept).unwrap(), ["example_reason"]);
        let repair = article_repair::Repair::prepare(&vars, &only)
            .unwrap()
            .unwrap();
        let mut patch = json!({"changes":[
            {"target":"example_input","value":"越权修改观察条件"},
            {"target":"example_reason","value":"补充两个读数的来源及推演依据。"}
        ]});
        repair.binding().bind(&mut patch).unwrap();
        assert_eq!(patch["changes"].as_array().unwrap().len(), 1);
        assert_eq!(patch["changes"][0]["target"], "example_reason");
        patch["changes"][0]["target"] = json!("example_input");
        assert!(repair.apply(&patch.to_string()).is_err());
        for key in ["example_input", "example_result"] {
            let mut custom = draft.clone();
            custom[key] = json!("手工修改的内容");
            vars.insert("article_draft".into(), custom.to_string());
            assert!(article_findings::filter_rejection(&vars, &raw).is_none());
        }
        vars.insert("article_draft".into(), draft.to_string());
        snapshot["article_contract"]["evidence"]["example_input"] =
            json!(["coverage.condition", "fixed_arguments"]);
        vars.insert("material".into(), snapshot.to_string());
        assert!(article_findings::filter_rejection(&vars, &raw).is_none());
        vars.insert("material".into(), json!(m).to_string());
        assert!(article_findings::filter_rejection(&vars, &raw).is_none());
    }
}
