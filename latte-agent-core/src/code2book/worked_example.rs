//! Keep the old branch proof wire format. A call-site proof has no
//! branch outcome, guard, or return value to feed to downstream checks.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Proof {
    Branch(planning::Prediction),
    Forward {
        condition: String,
        call_line: usize,
        callee: String,
        argument: String,
        callback: String,
    },
}

// One pinned proof owns the example and its dependent fields. Branch
// explanations may be authored, but a forwarding proof also fixes the
// limits of what a caller can establish about a callback.
#[derive(Debug)]
pub(super) struct Plan {
    pub input: String,
    pub result: String,
    pub reason: String,
    pub fixed_reason: bool,
    pub recap: String,
    pub exercise: Option<(String, String)>,
}

pub(super) fn plan(m: &Material) -> Option<&Plan> {
    if m.experiment.is_some() {
        return None;
    }
    let proof = m.branch_prediction.as_ref()?;
    Some(m.example_plan.get_or_init(|| {
        let (input, result, reason) = proof.fields();
        Plan {
            input,
            result,
            reason,
            fixed_reason: matches!(proof, Proof::Forward { .. }),
            recap: proof.recap(),
            exercise: proof.exercise(),
        }
    }))
}

impl Plan {
    pub(super) fn matches_example(&self, input: &str, result: &str, reason: &str) -> bool {
        self.input == input && self.result == result && (!self.fixed_reason || self.reason == reason)
    }

    pub(super) fn refresh_dependents(&self, draft: &mut Draft) -> bool {
        let mut changed = false;
        if draft.recap != self.recap {
            draft.recap.clone_from(&self.recap);
            changed = true;
        }
        if let Some((question, answer)) = &self.exercise {
            if draft.self_check != *question || draft.answer != *answer {
                draft.self_check.clone_from(question);
                draft.answer.clone_from(answer);
                changed = true;
            }
        }
        changed
    }
}

impl Proof {
    pub(super) fn forwarding(
        m: &Material,
        raw: &str,
        function: tree_sitter::Node<'_>,
        sites: &[symbols::Site],
    ) -> Option<Self> {
        let c = m.coverage.as_ref()?;
        if !m.source_path.ends_with(".c")
            || c.stages != ["entry"]
            || c.expected.is_some()
            || c.contrast.is_some()
            || !c.observe.contains("回调")
            || !c.observe.contains("传入")
            || article_text_error(&c.condition).is_some()
            || call_facts::check_input(m, &c.condition).is_err()
        {
            return None;
        }
        let body = function.child_by_field_name("body")?;
        let [stmt]: [_; 1] = argument_paths::children(body)?.try_into().ok()?;
        let [call]: [_; 1] = argument_paths::children(stmt)?.try_into().ok()?;
        let line = stmt.start_position().row + 1;
        if stmt.kind() != "return_statement"
            || call.kind() != "call_expression"
            || line < m.start_line
            || stmt.end_position().row + 1
                > m.start_line.checked_add(m.code.len().checked_sub(1)?)?
        {
            return None;
        }
        let ident =
            |n: tree_sitter::Node<'_>| (n.kind() == "identifier").then(|| &raw[n.byte_range()]);
        let callee = ident(call.child_by_field_name("function")?)?;
        let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
        let [first, second] = args.as_slice() else {
            return None;
        };
        let argument = ident(*first)?;
        if second.kind() != "pointer_expression"
            || &raw[second.child_by_field_name("operator")?.byte_range()] != "&"
        {
            return None;
        }
        let callback = ident(second.child_by_field_name("argument")?)?;
        // An address can also designate data. Require a unique indexed
        // function and reject shadowing in the wrapper's declaration.
        let declaration = &raw[function.start_byte()..body.start_byte()];
        if crate::learn_cite::contains_word(declaration, callback)
            || crate::learn_cite::contains_word(declaration, callee)
            || sites
                .iter()
                .filter(|s| s.kind == Kind::Definition && s.name == callback)
                .count()
                != 1
            || !sites.iter().any(|s| {
                s.kind == Kind::Call && s.name == callee && s.start == call.start_position().row + 1
            })
            || ![callee, argument, callback]
                .iter()
                .all(|name| crate::learn_cite::contains_word(&c.observe, name))
        {
            return None;
        }
        Some(Self::Forward {
            condition: c.condition.clone(),
            call_line: line,
            callee: callee.into(),
            argument: argument.into(),
            callback: callback.into(),
        })
    }

    pub(super) fn guard_note(&self, line: usize) -> Option<String> {
        let Self::Branch(p) = self else { return None };
        p.guard_note(line)
    }

    pub(super) fn return_sites(&self) -> Option<article_contract::return_sites::Sites> {
        let Self::Branch(p) = self else { return None };
        p.return_sites()
    }

    pub(super) fn fields(&self) -> (String, String, String) {
        match self {
            Self::Branch(p) => p.fields(),
            Self::Forward { condition, call_line, callee, argument, callback } => (
                condition.clone(),
                format!("第 {call_line} 行调用 {callee}，第一个实参是 {argument}，第二个实参是 &{callback}。"),
                format!("表达式 &{callback} 取得地址，求值时不会调用 {callback}。仅凭这里的传参，无法确定 {callee} 内部走哪条分支，也无法判断它是否会调用该回调。")
            )
        }
    }

    pub(super) fn recap(&self) -> String {
        match self {
            Self::Branch(p) => p.recap(),
            Self::Forward { callee, argument, callback, .. } => format!("入口把 {argument} 和 &{callback} 传给 {callee}，并返回它的结果。要确认回调是否执行，还需检查 {callee} 内部的调用路径。")
        }
    }

    pub(super) fn exercise(&self) -> Option<(String, String)> {
        match self {
            Self::Branch(p) => p.exercise(),
            Self::Forward { call_line, callee, callback, .. } => Some((
                format!("第 {call_line} 行出现了 {callback}，能据此断定它已经执行了吗？"),
                format!("不能。&{callback} 是传给 {callee} 的第二个实参。要确认实际执行，还需要看到调用该回调的语句和到达该语句的证据。"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material_for(statement: &str, parameters: &str, observation: &str) -> Material {
        let raw = format!("int on_error(int n) {{ return n; }}\nint send({parameters}) {{\n /* pass through */\n {statement}\n}}");
        let mut payload: Value = decode(&article_repair::tests::fixture()["material"]).unwrap();
        payload["symbol"] = json!("send");
        payload["start_line"] = json!(4);
        payload["code"] = json!([statement]);
        payload["coverage"] = json!({"stages":["entry"],"condition":"以长度为 8 的消息进入发送函数","observe":observation});
        let mut m: Material = serde_json::from_value(payload).unwrap();
        let mut proof = None;
        local_facts::with_definition(&m, &raw, |f, sites, _| {
            proof = Proof::forwarding(&m, &raw, f, sites)
        });
        m.branch_prediction = proof;
        m
    }

    const PASS: &str = "return dispatch(length, &on_error);";
    const OBSERVE: &str = "核对 dispatch 的 length 实参和传入的 on_error 回调";

    #[test]
    fn verified_example_refreshes_dependent_fields_together_before_review() {
        let workflow: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        let step = workflow.steps.iter().find(|s| s.id == "write").unwrap();
        let m = material_for(PASS, "int length", OBSERVE);
        let proof = m.branch_prediction.as_ref().unwrap();
        let mut payload = json!(m);
        payload["branch_prediction"] = json!(proof);
        payload["_write_inputs"] = json!("pinned");
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        (
            draft.example_input,
            draft.example_result,
            draft.example_reason,
        ) = proof.fields();
        draft.notes = BTreeMap::from([(4, "把消息长度和回调地址交给发送函数。".into())]);
        (draft.self_check, draft.answer) = proof.exercise().unwrap();
        draft.recap = proof.recap();
        article_contract::check_submission(&draft, &m).unwrap();
        let signed = |draft: &Draft| {
            let mut receipt = json!(draft);
            receipt["_write_inputs"] = payload["_write_inputs"].clone();
            receipt["_approval_sha256"] = json!(publication::approval(&m, draft).unwrap());
            receipt["_blocks"] = article_batches::signatures(&payload, draft, step).unwrap();
            receipt["_blocks"]["paragraphs"] =
                article_blocks::receipts(&receipt, draft, &m).unwrap();
            receipt
        };
        let seed = |receipt: &Value| {
            article_batches::review_seed(receipt, &payload, step, &payload.to_string(), None)
        };
        let mut old = draft.clone();
        old.self_check = "原问题？".into();
        old.answer = "旧答案。".into();
        old.recap = "旧总结。".into();
        let receipt = signed(&old);
        let Some(migration::Seed::Draft(raw)) = seed(&receipt) else {
            panic!("refresh proof-owned fields only")
        };
        assert_eq!(decode::<Value>(&raw).unwrap(), json!(draft));
        for key in ["_approval_sha256", "_write_inputs", "explanation"] {
            let mut changed = receipt.clone();
            changed[key] = json!("changed");
            assert!(seed(&changed).is_none(), "{key}");
        }
        old.example_reason = "因此回调一定执行。".into();
        assert!(seed(&signed(&old)).is_none());
    }

    #[test]
    fn address_is_not_a_trace_and_reason_is_not_a_repair_target() {
        let m = material_for(PASS, "int length", OBSERVE);
        let proof = m.branch_prediction.as_ref().unwrap();
        let restored: Proof = serde_json::from_value(json!(proof)).unwrap();
        assert!(restored.return_sites().is_none());
        let (input, result, reason) = restored.fields();
        assert!(result.contains("&on_error"));
        assert!(reason.contains("无法判断"));
        let mut issues = article_repair::Failure::default();
        check_example(&m, &input, &result, &reason, &mut issues);
        assert!(issues.finish().is_ok());
        let mut issues = article_repair::Failure::default();
        check_example(
            &m,
            &input,
            &result,
            "因此一定调用了 on_error。",
            &mut issues,
        );
        assert!(issues.finish().is_err());
        let draft = json!(article_batches::generated_example(&m).unwrap().example);
        let ownership = article_contract::ArticleContract::example_ownership(&m, &draft);
        assert!(ownership.input_route().is_none());
        assert!(article_contract::ArticleContract::example_conflict(
            &m,
            &draft,
            &["example_reason".into()]
        )
        .is_some());
    }

    #[test]
    fn call_site_claims_are_local_to_the_proven_expression() {
        let m = material_for(PASS, "int length", OBSERVE);
        let check = |text| article_contract::locations::conflict(&m, text);
        for bad in [
            "第 4 行直接调用 on_error。",
            "&on_error 会立即调用 on_error()。",
        ] {
            assert!(check(bad).is_some(), "{bad}");
        }
        for ok in [
            "第 4 行调用 dispatch。",
            "第 5 行直接调用 on_error。",
            "第 4 行直接调用 on_error 吗？",
            "第 4 行并未调用 on_error。",
            "若发送失败，dispatch 可能调用 on_error。",
            "第 4 行调用 on_error_extra。",
            "不能说第 4 行直接调用 on_error。",
        ] {
            assert!(check(ok).is_none(), "{ok}");
        }
        let (question, answer) = m.branch_prediction.as_ref().unwrap().exercise().unwrap();
        let check_terms = |meaning: &str| {
            let mut issues = article_repair::Failure::default();
            check_body(
                &m,
                &BTreeMap::from([("回调".into(), meaning.into())]),
                "这里把回调地址交给发送函数。",
                &question,
                &answer,
                &mut issues,
            );
            issues
        };
        assert!(check_terms("第 4 行直接调用 on_error。").only_field("terms.回调"));
        assert!(check_terms("本次实测回调已经执行。").only_field("terms.回调"));
        assert!(check_terms("未实测，不能据此确认回调执行。")
            .finish()
            .is_ok());
        let proposal = |advice| {
            format!("VERDICT: REJECT\nTARGETS: [\"terms.回调\"]\nterms.回调：[FACT]「传入地址」「on_error」影响：错误。建议{advice}")
        };
        let draft = json!({"terms":{"回调":"传入地址"}});
        assert!(article_findings::evidence::repair_conflict(
            &m,
            &draft,
            &proposal("改为本次实测回调已经执行。")
        )
        .is_some());
        assert!(article_findings::evidence::repair_conflict(
            &m,
            &draft,
            &proposal("将实测改为预期。")
        )
        .is_none());
    }

    #[test]
    fn reject_data_shadowing_side_effects_and_other_questions() {
        for (stmt, params, observe) in [
            (PASS, "int length, int on_error", OBSERVE),
            (
                "int on_error = 1; return dispatch(length, &on_error);",
                "int length",
                OBSERVE,
            ),
            (
                "return dispatch(length++, &on_error);",
                "int length",
                OBSERVE,
            ),
            (
                "return dispatch(length, on_error(length));",
                "int length",
                OBSERVE,
            ),
            (
                "return dispatch(length, &status);",
                "int length",
                "核对 dispatch 的 length 和传入的 status 回调",
            ),
            (PASS, "int length", "检查 dispatch 的返回值"),
        ] {
            assert!(material_for(stmt, params, observe)
                .branch_prediction
                .is_none());
        }
    }
}
