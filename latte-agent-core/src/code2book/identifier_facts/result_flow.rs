//! Distinguish the pointer returned by a simple C wrapper from a boolean
//! pointer passed to its final call. Syntax alone cannot prove a store.
use super::*;
use tree_sitter::Node;

// A straight-line tail says how the return statement is reached after
// preceding operations complete. It says nothing about the value on failure.
#[derive(Debug)]
pub(super) struct Exit {
    result: String,
    line: usize,
    pointer: bool,
}

impl Exit {
    pub(super) fn derive<'a>(
        m: &Material,
        function: Node<'a>,
        raw: &str,
    ) -> Option<(Self, Vec<Node<'a>>)> {
        let mut preceding = argument_paths::children(function.child_by_field_name("body")?)?;
        let exit = preceding.pop()?;
        if exit.kind() != "return_statement"
            || preceding
                .iter()
                .any(|n| !matches!(n.kind(), "declaration" | "expression_statement"))
        {
            return None;
        }
        let values = argument_paths::children(exit)?;
        let [value] = values.as_slice() else {
            return None;
        };
        let result = &raw[value.byte_range()];
        if value.kind() != "identifier" || !identifier(result) {
            return None;
        }
        Some((
            Self {
                result: result.into(),
                line: m.start_line.checked_add(exit.start_position().row)?,
                pointer: function.child_by_field_name("declarator")?.kind() == "pointer_declarator",
            },
            preceding,
        ))
    }

    pub(super) fn conflict(&self, m: &Material, text: &str) -> Option<String> {
        if !text.contains("返回") || !(text.contains("成功") || text.contains("失败")) {
            return None;
        }
        // Bind a claim to the exact statement. A description of a successful
        // value alone ("成功时返回有效指针") is not a claim about control flow.
        static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?:^|[，,])(?P<subject>本函数|[a-zA-Z_][a-zA-Z_0-9]*)?",
                r"(?:只有|仅在|若|如果)?(?:调用|重试|分配)?(?:成功|失败)(?:时|后)?[，,]?",
                r"(?P<guard>才会|才|则|就|会)?在?(?:第(?P<line>[0-9]+)行)?",
                r"(?:才会|才|直接)?返回(?P<result>[a-zA-Z_][a-zA-Z_0-9]*|该指针|此指针)",
            ))
            .unwrap()
        });
        for sentence in text.split(['。', '；', ';', '\n']) {
            if sentence.contains(['？', '?']) {
                continue;
            }
            let plain = sentence.replace(['`', ' ', '\t'], "");
            for c in CLAIM.captures_iter(&plain) {
                let rest = &plain[c.get(0)?.end()..];
                if !rest.is_empty() && !rest.starts_with(['，', ',']) {
                    continue;
                }
                let subject = c.name("subject").map(|s| s.as_str());
                if subject.is_some_and(|s| s != "本函数" && s != m.symbol) {
                    continue;
                }
                let exclusive = c
                    .name("guard")
                    .is_some_and(|s| s.as_str().starts_with('才'));
                // Paired descriptions can be explaining the two possible
                // values returned by the same statement.
                if !exclusive && plain.contains("成功") && plain.contains("失败") {
                    continue;
                }
                let bound = match c.name("line") {
                    Some(line) => line.as_str().parse::<usize>().ok() == Some(self.line),
                    None => subject.is_some() && exclusive,
                };
                if bound
                    && (c["result"] == self.result
                        || (self.pointer && matches!(&c["result"], "该指针" | "此指针")))
                {
                    return Some(format!(
                        "{} 第 {} 行的 `return {};` 没有成功或失败条件。前面的操作完成后直接返回 {}，请将返回语句与返回值的含义分开说明。",
                        m.source_path, self.line, self.result, self.result
                    ));
                }
            }
        }
        None
    }
}

#[derive(Debug)]
pub(super) struct Flow {
    result: String,
    flag: String,
    callee: String,
    argument: usize,
    assignment: usize,
    exit: usize,
}

fn pointer_name<'a>(node: Node<'_>, raw: &'a str) -> Option<&'a str> {
    let decl = node.child_by_field_name("declarator")?;
    let id = decl.child_by_field_name("declarator")?;
    (decl.kind() == "pointer_declarator" && id.kind() == "identifier")
        .then(|| &raw[id.byte_range()])
}

impl Flow {
    pub(super) fn derive(
        m: &Material,
        function: Node<'_>,
        raw: &str,
        exit: &Exit,
        preceding: &[Node<'_>],
    ) -> Option<Self> {
        let decl = function.child_by_field_name("declarator")?;
        if decl.kind() != "pointer_declarator" {
            return None;
        }
        let params = decl
            .child_by_field_name("declarator")?
            .child_by_field_name("parameters")?;
        let mut flags = BTreeSet::new();
        let mut cursor = params.walk();
        for p in params.named_children(&mut cursor) {
            if p.kind() == "parameter_declaration"
                && matches!(
                    &raw[p.child_by_field_name("type")?.byte_range()],
                    "bool" | "_Bool"
                )
            {
                if let Some(name) = pointer_name(p, raw) {
                    flags.insert(name);
                }
            }
        }
        if flags.is_empty() {
            return None;
        }
        let body = function.child_by_field_name("body")?;
        let (assign, before) = preceding.split_last()?;
        if assign.kind() != "expression_statement" {
            return None;
        }
        let result = exit.result.as_str();
        let expr = assign.named_child(0)?;
        let call = expr.child_by_field_name("right")?;
        let callee = call.child_by_field_name("function")?;
        if expr.kind() != "assignment_expression"
            || &raw[expr.child_by_field_name("operator")?.byte_range()] != "="
            || &raw[expr.child_by_field_name("left")?.byte_range()] != result
            || call.kind() != "call_expression"
            || callee.kind() != "identifier"
            || !before
                .iter()
                .any(|n| n.kind() == "declaration" && pointer_name(*n, raw) == Some(result))
        {
            return None;
        }
        // A claim about the callee alone must identify a single call site.
        let callee = &raw[callee.byte_range()];
        if !identifier(callee)
            || words(&raw[body.byte_range()])
                .filter(|s| *s == callee)
                .count()
                != 1
        {
            return None;
        }
        let args = call.child_by_field_name("arguments")?;
        let mut cursor = args.walk();
        let mut selected = None;
        for (i, arg) in args
            .named_children(&mut cursor)
            .filter(|n| n.kind() != "comment")
            .enumerate()
        {
            let name = &raw[arg.byte_range()];
            if arg.kind() == "identifier" && flags.contains(name) {
                if selected.replace((i + 1, name)).is_some() {
                    return None;
                }
            }
        }
        let (argument, flag) = selected?;
        Some(Self {
            result: result.into(),
            flag: flag.into(),
            callee: callee.into(),
            argument,
            assignment: m.start_line.checked_add(assign.start_position().row)?,
            exit: exit.line,
        })
    }

    pub(super) fn conflict(&self, m: &Material, text: &str) -> Option<String> {
        if !text.contains(&self.flag) && !text.contains(&self.result) {
            return None;
        }
        // Match assertions about the bound names, not an arbitrary mention
        // in a question, prior quotation, negation, or another function.
        use std::sync::LazyLock;
        static STORE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
            r"^(?:把|将)[^。；，、？！]{1,48}写(?:回|入)\*?([a-zA-Z_][a-zA-Z_0-9]*)(?:并|同时|又)(?:作为|赋给|存入)([a-zA-Z_][a-zA-Z_0-9]*)(?:返回)?$"
        ).unwrap()
        });
        static RETURN: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
            r"^(本函数|[a-zA-Z_][a-zA-Z_0-9]*)(?:直接|最后|最终)?(?:的)?返回(?:的是|值是|值为)?\*?([a-zA-Z_][a-zA-Z_0-9]*)$"
        ).unwrap()
        });
        static ASSIGN: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
            r"^(?:把|将)?([a-zA-Z_][a-zA-Z_0-9]*)的(?:调用结果|返回值)(?:赋给|存入|写入|写回)\*?([a-zA-Z_][a-zA-Z_0-9]*)$"
        ).unwrap()
        });
        static ROLE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
            r"^([a-zA-Z_][a-zA-Z_0-9]*)(?:的类型)?(?:是|为)(布尔值|布尔类型|bool|成功标志|本函数的返回值)$"
        ).unwrap()
        });
        let result = &self.result;
        let flag = &self.flag;
        for sentence in text.split(['。', '；', ';', '\n']) {
            if sentence.contains(['？', '?']) {
                continue;
            }
            for clause in sentence.split(['，', ',']) {
                let plain = clause.replace(['`', ' ', '\t'], "");
                let wrong = STORE.captures(&plain).is_some_and(|c| {
                    &c[1] == flag
                        && &c[2] == result
                        && !["不要", "不能", "并非", "避免"]
                            .iter()
                            .any(|s| plain.contains(s))
                }) || RETURN
                    .captures(&plain)
                    .is_some_and(|c| (c[1] == m.symbol || &c[1] == "本函数") && &c[2] == flag)
                    || ASSIGN
                        .captures(&plain)
                        .is_some_and(|c| c[1] == self.callee && &c[2] == flag)
                    || ROLE.captures(&plain).is_some_and(|c| {
                        if &c[2] == "本函数的返回值" {
                            &c[1] == flag
                        } else {
                            &c[1] == result
                        }
                    });
                if wrong {
                    return Some(format!(
                    "{} 第 {} 行把 {} 的调用结果赋给指针变量 {result}，{flag} 是第 {} 个实参（布尔指针）；第 {} 行返回 {result}。请分别说明调用结果和实参。",
                    m.source_path,self.assignment,self.callee,self.argument,self.exit
                ));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "void *alloc(int slot, bool *ok) {\n void *object;\n object = fetch(slot, ok);\n return object;\n}";

    fn material(src: &str) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.code = src.lines().map(str::to_owned).collect();
        m
    }

    #[test]
    fn return_statement_is_distinct_from_a_successful_value() {
        let m = material(RAW);
        for bad in [
            "第 44 行调用 fetch(slot, ok) 重试，成功则第 45 行返回该指针。",
            "若重试失败，在第 45 行返回 `object`，结束调用。",
            "本函数只有成功时才返回 object。",
            "alloc 成功才会返回 object",
        ] {
            let reason = article_contract::prose_error(&m, bad).unwrap_or_else(|| panic!("{bad}"));
            assert!(
                reason.contains("第 45 行") && reason.contains("return object;"),
                "{reason}"
            );
        }
        for good in [
            "成功时返回有效指针，失败时返回 NULL。",
            "成功则第 45 行返回该指针，失败则返回 NULL。",
            "成功则第 46 行返回该指针。",
            "成功则第 45 行返回该指针吗？",
            "成功则第 45 行返回该指针所指的内容。",
            "并非成功则第 45 行返回该指针。",
            "调用方成功才返回 object。",
            "fetch 成功则第 45 行返回 object。",
            "「成功则第 45 行返回该指针」有误。",
            "第 45 行直接返回 object，成功时它是有效指针。",
        ] {
            assert!(result_conflict(&m, good).is_none(), "{good}");
        }
    }

    #[test]
    fn exit_evidence_requires_a_complete_straight_line_definition() {
        let src = "int alloc(int value) { return value; }";
        let claim = "本函数只有成功才返回 value";
        assert!(result_conflict(&material(src), claim).is_some());
        assert!(result_conflict(&material(src), "成功则第 42 行返回该指针").is_none());
        for other in [
            "if (value) return value;",
            "if (!value) return 0; return value;",
            "return value + 1;",
            "return (value;",
        ] {
            assert!(
                result_conflict(&material(&src.replace("return value;", other)), claim).is_none(),
                "{other}"
            );
        }
    }

    #[test]
    fn caller_result_is_not_its_boolean_pointer_argument() {
        let m = material(RAW);
        for bad in [
            "把是否拿到对象写回 ok 并作为 object",
            "本函数返回 *ok。",
            "alloc 的返回值是 ok",
            "object 是布尔值",
            "fetch 的返回值赋给 ok",
            "ok 是本函数的返回值",
        ] {
            let reason = result_conflict(&m, bad).unwrap_or_else(|| panic!("{bad}"));
            assert!(
                reason.contains("第 44 行")
                    && reason.contains("第 45 行")
                    && reason.contains("第 2 个实参"),
                "{reason}"
            );
        }
        for good in [
            "本函数返回 object，ok 用于回报状态。",
            "把结果写入 ok 并返回 object。",
            "object 不是布尔值",
            "调用者返回 *ok",
            "别把成功标志写回 ok 并作为 object",
            "本函数返回 ok 吗？",
            "object 是布尔值？",
            "fetch 的返回值赋给 object",
            "另一个函数返回 ok",
            "alloc 返回 ok_count",
        ] {
            assert!(result_conflict(&m, good).is_none(), "{good}");
        }
    }

    #[test]
    fn only_a_contradictory_replacement_blocks_review() {
        let m = material(RAW);
        let mut vars = article_repair::tests::fixture();
        vars.insert("material".into(), json!(m).to_string());
        let finding = |suggestion: &str| {
            format!(
            "VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「根据当前分支」「return object;」影响：object 是布尔值这一说法有误。建议：{suggestion}"
        )
        };
        let guarded = finding("改为：成功则第 45 行返回该指针");
        assert!(article_findings::evidence::repair_conflict(&m, &serde_json::Value::Null, &guarded).is_some());
        let bad = finding("改为：本函数返回 *ok");
        let good = finding("把「本函数返回 *ok」改为「本函数返回 object」");
        let mut gate = article_findings::evidence::EvidenceReview::for_template(
            article_findings::evidence::FORMAT,
            false,
        );
        assert!(gate
            .assess(&vars, &bad)
            .unwrap_err()
            .contains("返回路径冲突"));
        assert!(gate.ready_repair(&vars).is_none());
        assert!(article_findings::evidence::repair_conflict(&m, &serde_json::Value::Null, &bad).is_some());
        assert!(article_findings::evidence::repair_conflict(&m, &serde_json::Value::Null, &good).is_none());
        assert_eq!(gate.assess(&vars, &good).unwrap(), Some(good));
    }

    #[test]
    fn uncertain_flow_is_not_evidence() {
        for src in [
            RAW.replace("bool *ok", "int *ok"),
            RAW.replace("object = fetch", "fetch(slot, ok); object = fetch"),
            RAW.replace("slot, ok", "slot, &ok"),
            RAW.replace("slot, ok", "ok, ok"),
            RAW.replace("return object;", "return ok;"),
            RAW.replace("return object;", "object = NULL; return object;"),
            RAW.replace("object = fetch", "if (slot) return NULL; object = fetch"),
            RAW.replace("return object;", "return (object;"),
            RAW.replace("alloc(", "other("),
        ] {
            assert!(
                result_conflict(&material(&src), "本函数返回 ok").is_none(),
                "{src}"
            );
        }
    }
}
