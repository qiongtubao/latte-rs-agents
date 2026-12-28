//! A single pinned byte-offset expression drives the worked example,
//! the boundary question and the read-only facts seen during repair.
use super::*;

#[derive(Serialize)]
pub(super) struct Address {
    pub index: String,
    pub selector: String,
    pub base: String,
    pub stride: String,
    pub result: String,
    pub line: usize,
    pub selection_line: usize,
    split_sum: bool,
    pub zero_offset: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    occupancy: Option<Value>,
}

pub(super) fn derive(m: &Material) -> Option<Address> {
    let c = m.coverage.as_ref()?;
    if m.experiment.is_some()
        || c.contrast.is_some()
        || !c.stages.iter().any(|s| s == "result")
        || graph_language(&m.source_path).ok()? != "c"
        || m.supporting_evidence.is_empty()
    {
        return None;
    }
    let code = m.code.join("\n");
    let tree = return_facts::parse_c(&code)?;
    let body = return_facts::definition(&tree, &code, &m.symbol)?.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let nodes = body
        .named_children(&mut cursor)
        .filter(|n| n.kind() != "comment")
        .collect::<Vec<_>>();
    let (ret, prior) = nodes.split_last()?;
    if ret.kind() != "return_statement" {
        return None;
    }
    let text = |n: tree_sitter::Node<'_>| n.utf8_text(code.as_bytes()).ok();
    // Require a direct assignment and two explicit uintptr_t conversions.
    // In particular, ordinary pointer addition scales by sizeof(*p).
    static OFFSET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
        r"^([a-zA-Z_]\w*)=\(void\*\)\(\(uintptr_t\)([a-zA-Z_]\w*(?:\([a-zA-Z_]\w*\))?)\+\(uintptr_t\)\(([a-zA-Z_]\w*(?:->\w+)?)\*([a-zA-Z_]\w*)\)\);$"
    ).unwrap()
    });
    let mut found = None;
    for (i, pair) in prior.windows(2).enumerate() {
        let [pick, calc] = pair else { continue };
        if calc.kind() != "expression_statement" {
            continue;
        }
        let expr = text(*calc)?.split_whitespace().collect::<String>();
        let Some(hit) = OFFSET.captures(&expr) else {
            continue;
        };
        let (result, base, stride, index) = (&hit[1], &hit[2], &hit[3], &hit[4]);
        let assign = pick.named_child(0)?;
        let selector = text(
            assign
                .child_by_field_name("right")?
                .child_by_field_name("function")?,
        )?;
        let stride_field = stride.rsplit("->").next()?;
        if found.is_some()
            || index == result
            || text(ret.named_child(0)?)? != result
            || text(assign.child_by_field_name("left")?)? != index
            || !crate::learn_cite::contains_word(&m.question, index)
            || !crate::learn_cite::contains_word(&c.observe, stride_field)
            || prior[i + 2..].iter().any(|n| {
                n.kind() != "expression_statement"
                    || n.named_child(0)
                        .is_none_or(|x| x.kind() != "call_expression")
                    || text(*n).is_none_or(|s| crate::learn_cite::contains_word(s, result))
            })
        {
            return None;
        }
        let selection_line = m.start_line + pick.start_position().row;
        let order = review_calls::ordered_call(m, selection_line)?;
        found = Some(Address {
            selection_line,
            split_sum: calc.end_position().row == calc.start_position().row + 1
                && m.code
                    .get(calc.start_position().row)?
                    .trim_end()
                    .ends_with('+')
                && text(*calc)?.trim_end().ends_with(';'),
            occupancy: occupancy(
                m,
                pick.start_position().row,
                calc.end_position().row + 1,
                &order.helper,
            ),
            index: index.into(),
            selector: selector.into(),
            base: base.into(),
            stride: stride.into(),
            result: result.into(),
            line: m.start_line + calc.start_position().row,
            zero_offset: format!("{index} 为 0 时偏移为 0，下标从 0 开始。"),
        });
    }
    found
}

// Restrict the occupancy interpretation to a selecting call bracketed
// by the same free-count check and decrement, with the selected bit
// passed to the verified guarded writer before the selector returns.
fn occupancy(m: &Material, start: usize, end: usize, writer: &str) -> Option<Value> {
    let (guarded, getter) = bit_transition::helper(m)?;
    if guarded != writer {
        return None;
    }
    static FREE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^assert\(([a-zA-Z_]\w*free\w*)_get\(([a-zA-Z_]\w*)\)>0\);$").unwrap()
    });
    for line in m.code.get(..start)? {
        let compact = line.split_whitespace().collect::<String>();
        let Some(hit) = FREE.captures(&compact) else {
            continue;
        };
        let dec = format!("{}_dec({});", &hit[1], &hit[2]);
        if m.code
            .get(end..)?
            .iter()
            .any(|l| l.split_whitespace().collect::<String>() == dec)
        {
            return Some(
                json!({"free_count_guard":line.trim(),"decrement":dec,"writer":writer,"predicate":getter,
                "before":{"storage_bit":1,"predicate_value":false,"role":"空闲，可分配"},
                "after":{"storage_bit":0,"predicate_value":true,"role":"已占用"}}),
            );
        }
    }
    None
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<&'static str> {
    if !text.contains("底层") && !text.contains("存储位") && !text.contains('第') {
        return None;
    }
    let facts = derive(m)?;
    let compact = text.split_whitespace().collect::<String>();
    if compact.contains(&format!("第{}个", facts.index)) && !compact.contains("从0开始") {
        return Some("下标从 0 开始，请用“下标为该值的位置”区分下标和从 1 开始的序号");
    }
    facts.occupancy?;
    static WRONG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
        r"(?:底层(?:存储)?(?:位|存储中)?|存储位)(?:为|是|=)?([01])(?:对应逻辑值?(?:false|true|假|真)[，,]?)?(?:表示|代表|即|=|对应)(?:该)?(?:region|区域|位置)?(已占用|占用|空闲)"
    ).unwrap()
    });
    for sentence in compact.split(['。', '；']) {
        if ["并非", "不是", "不能", "误写", "错误"]
            .iter()
            .any(|n| sentence.contains(n))
        {
            continue;
        }
        if WRONG
            .captures_iter(sentence)
            .any(|hit| matches!((&hit[1], &hit[2]), ("1", "占用" | "已占用") | ("0", "空闲")))
        {
            return Some(
                "此处与同一次分配的写回方向冲突。写回前空闲，存储位 1，读操作为假；写回后已占用，存储位 0，读操作为真。",
            );
        }
    }
    None
}

impl Address {
    pub(super) fn allocated_at(&self, line: usize) -> bool {
        self.selection_line == line && self.occupancy.is_some()
    }
    pub(super) fn offset_note(&self, line: usize) -> Option<String> {
        if !self.split_sum {
            return None;
        }
        let Self {
            base,
            stride,
            index,
            result,
            ..
        } = self;
        match line.checked_sub(self.line)? {
            0 => Some(format!(
                "这条赋值跨两行。{base} 提供基址，转换成 uintptr_t 后，行尾的加号连接下一行的字节偏移。整个和转成 void * 后赋给 {result}。"
            )),
            1 => Some(format!(
                "这里用步长 {stride} 乘以下标 {index}，把乘积转成 uintptr_t 作为上一行加法的右操作数，并闭合赋值表达式。下标 0 对应基址，下标 1 对应第二个位置。"
            )),
            _ => None,
        }
    }

    pub(super) fn example(&self, condition: &str) -> (String, String, String) {
        let Self {
            index,
            selector,
            base,
            stride,
            result,
            ..
        } = self;
        (
            format!(
                "{}。假设本次调用满足前置条件，{selector} 返回下标 1。把 {base} 的地址值记为 B，把 {stride} 记为 S 字节。",
                condition.trim_end_matches('。')
            ),
            format!("{result} 指向地址 B + S，即从基址起向后移动一个步长的位置。"),
            format!(
                "{selector} 返回的 1 赋给 {index}。把它代入地址公式，偏移量是 S × 1 = S 字节，加到 B 上得到 B + S。下标 0 对应起点，所以下标 1 对应第二个位置。"
            ),
        )
    }

    pub(super) fn boundary(&self) -> (String, String) {
        (
            format!(
                "沿用相同的基址 B 和步长 S，若 {} 返回 0，{} 指向哪里？",
                self.selector, self.result
            ),
            format!(
                "{} 是从 0 开始的下标。此时偏移量为 S × 0 = 0 字节，故返回地址就是基址 B。",
                self.index
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material() -> Material {
        serde_json::from_value(json!({
            "revision":"abc","title":"地址","question":"pick 返回的 slot 如何确定位置？",
            "previous":[],"start_line":40,"source_path":"a.c","symbol":"take","chapter_goal":"偏移",
            "coverage":{"condition":"申请一个元素","observe":"检查 width 与 slot 的乘积","stages":["result"]},
            "code":["static void *take(void) {"," int slot;"," void *out;"," slot = pick();",
            " out = (void *)((uintptr_t)base(p) +"," (uintptr_t)(info->width * slot));"," update(p);"," return out;","}"],
            "supporting_evidence":[{"source":{"path":"lib.h","symbol":"pick","start":10,"end":10,
                "definition":{"start":10,"end":10}},"code":["int pick(void) { int k = find(); mark(k); return k; }"]}]
        })).unwrap()
    }
    #[test]
    fn address_facts_require_an_unambiguous_chain() {
        let m = material();
        let fact = derive(&m).unwrap();
        assert_eq!(
            (fact.line, fact.stride.as_str(), fact.base.as_str()),
            (44, "info->width", "base(p)")
        );
        assert!(fact.offset_note(44).unwrap().contains("base(p)"));
        assert!(fact.offset_note(45).unwrap().contains("info->width"));
        assert!(fact.offset_note(46).is_none());
        assert!(fact.boundary().1.contains("S × 0 = 0"));
        assert!(fact.example("申请一个元素").2.contains("S × 1 = S"));
        for (i, line) in [
            (3, " slot = other();"),
            (4, " out = (void *)(base(p) +"),
            (5, " (uintptr_t)(info->width * other));"),
            (6, " out = alternate();"),
            (6, " mutate(&out);"),
            (7, " return p;"),
        ] {
            let mut m = material();
            m.code[i] = line.into();
            assert!(derive(&m).is_none(), "{line}");
        }
        let mut m = material();
        m.supporting_evidence.clear();
        assert!(derive(&m).is_none());
    }
    #[test]
    fn guarded_storage_roles_are_scoped_to_the_verified_allocator() {
        let mut m = material();
        m.code.insert(3, "assert(pool_free_get(p) > 0);".into());
        m.code[7] = "pool_free_dec(p);".into();
        m.supporting_evidence.push(
            serde_json::from_value(json!({
                "source":{"path":"lib.h","symbol":"mark","start":20,"end":25},
                "code":["assert(!used(map, i));","g = *gp;","assert(g & (ZU(1) << (i & MASK)));",
                    "g ^= ZU(1) << (i & MASK);","*gp = g;","assert(used(map, i));"]
            }))
            .unwrap(),
        );
        let wrong = "底层存储位 1 对应逻辑值 false，表示该 region 已占用，底层存储位 0 对应逻辑值 true，表示空闲可分配。";
        assert!(
            review_calls::call_note(&m, 44)
                .unwrap()
                .contains("从 1 清为 0")
        );
        assert!(conflict(&m, wrong).is_some());
        assert!(conflict(&m, "底层存储位 1 表示空闲，底层存储位 0 表示已占用").is_none());
        assert!(conflict(&m, "底层位 0 并非表示空闲").is_none());
        assert!(conflict(&m, "返回第 slot 个元素").is_some());
        assert!(conflict(&m, "返回下标为 slot 的元素").is_none());
        let mut issues = article_repair::Failure::default();
        article_contract::check_body_prose(
            &m,
            &BTreeMap::from([("位图".to_owned(), wrong.to_owned())]),
            "",
            "",
            "",
            &mut issues,
        );
        assert!(issues.reason().contains("terms.位图"));
        m.code[7] = "pool_free_dec(other);".into();
        assert!(conflict(&m, wrong).is_none());
    }
    #[test]
    fn address_assumptions_and_result_share_the_same_repair_boundary() {
        use article_contract::{ArticleContract, Upstream};
        let m = material();
        let address = derive(&m).unwrap();
        let facts = BTreeMap::from([("address_calculation", json!(address))]);
        let mut snapshot = json!(m);
        snapshot["article_contract"] = json!(ArticleContract::new(
            "book/ch/take",
            &m,
            &facts,
            Upstream::default(),
            m.coverage.as_ref()
        ));
        let mut vars = article_repair::tests::fixture();
        let mut draft: Value = decode(&vars["article_draft"]).unwrap();
        let (input, result, reason) = address.example(&m.coverage.as_ref().unwrap().condition);
        draft["example_input"] = json!(input);
        draft["example_result"] = json!(result);
        draft["example_reason"] = json!(reason);
        vars.insert("material".into(), snapshot.to_string());
        vars.insert("article_draft".into(), draft.to_string());
        let view: Value =
            decode(&article_repair::separate_source_notes(&vars, &vars["article_draft"]).unwrap())
                .unwrap();
        let allowed = view["editable_targets"].as_array().unwrap();
        assert!(!allowed.contains(&json!("example_input")));
        assert!(!allowed.contains(&json!("example_result")));
        let raw = article_findings::normalize(
            "VERDICT: REJECT\nFIX: example_input | 说明假设的来源\nFIX: recap | 补充边界",
        )
        .unwrap();
        let routed = article_findings::filter_rejection(&vars, &raw).unwrap();
        assert_eq!(
            article_repair::targets(&routed).unwrap(),
            ["example_reason", "recap"]
        );
        assert_eq!(
            article_repair::check_rejection(&raw, &vars["material"], &vars["article_draft"])
                .unwrap(),
            routed
        );
        let result =
            article_findings::normalize("VERDICT: REJECT\nFIX: example_result | 改结果").unwrap();
        assert!(article_repair::Repair::prepare(&vars, &result).is_err());
        draft["example_input"] = json!("改用下标 2 推算。");
        vars.insert("article_draft".into(), draft.to_string());
        assert!(article_findings::filter_rejection(&vars, &raw).is_none());
        assert!(article_repair::Repair::prepare(&vars, &result)
            .unwrap()
            .is_some());
    }

    #[test]
    fn address_batch_does_not_delegate_example_or_boundary_arithmetic() {
        use article_batches::{Batch, Output};
        let m = material();
        let wf: crate::workflow::WorkflowDef = toml::from_str(
            r#"
name = "code2book_write_article"
[[steps]]
id = "write"
role = "tech_writer"
task = "材料 {{material}} 批次 {{article_batch}}"
"#,
        )
        .unwrap();
        let b = Batch::start(&compact(&m).unwrap(), &wf.steps[0], None).unwrap();
        let notes = article_contract::required_note_lines(&m)
            .map(|line| json!({"line":line,"text":"根据当前位置继续计算返回地址"}))
            .collect::<Vec<_>>();
        let Output::Next(b) = b.accept(&json!({"notes":notes}).to_string()).unwrap() else {
            panic!()
        };
        let task = b.instruction();
        assert!(task.contains("S × 0 = 0") && task.contains("S × 1 = S"));
        assert!(!task.contains("换个输入以后会怎样"));
        let Output::Next(b)=b.accept(&json!({"terms":{"下标":"从零开始给每个位置编号"},"explanation":"将下标乘以步长，再加上基址得到返回地址。"}).to_string()).unwrap() else {panic!()};
        let Output::Complete(draft)=b.accept(&json!({"introduction":"从第二个位置的地址出发。","recap":"地址等于基址加上下标与步长的乘积。"}).to_string()).unwrap() else {panic!()};
        let mut draft: Draft = decode(&draft).unwrap();
        let (question, answer) = derive(&m).unwrap().boundary();
        assert_eq!(draft.self_check, question);
        assert_eq!(draft.answer, answer);
        for field in ["self_check", "answer"] {
            assert!(article_contract::ArticleContract::example_conflict(
                &m, &json!(draft), &[field.into()]
            ).is_some(), "{field}");
        }
        draft.answer = "下标为零时地址发生变化。".into();
        assert!(article_contract::check_submission(&draft, &m).unwrap_err().only_field("answer"));
        let mut payload = json!(m);
        payload["_write_inputs"] = json!("pinned");
        let mut receipt = json!(draft);
        receipt["_write_inputs"] = payload["_write_inputs"].clone();
        receipt["_approval_sha256"] = json!(publication::approval(&m, &draft).unwrap());
        receipt["_blocks"] = article_batches::signatures(&payload, &draft, &wf.steps[0]).unwrap();
        receipt["_blocks"]["paragraphs"] = article_blocks::receipts(&receipt, &draft, &m).unwrap();
        let seed = |r: &Value| article_batches::review_seed(
            r, &payload, &wf.steps[0], &payload.to_string(), None,
        );
        let Some(migration::Seed::Draft(raw)) = seed(&receipt) else {
            panic!("expected only the answer to be regenerated");
        };
        let mut expected = json!(draft);
        expected["answer"] = json!(answer);
        assert_eq!(decode::<Value>(&raw).unwrap(), expected);
        receipt["_write_inputs"] = json!("different");
        assert!(seed(&receipt).is_none());
        draft.self_check = "这里的下标表示什么？".into();
        draft.answer = "它表示当前位置的编号。".into();
        article_contract::check_submission(&draft, &m).unwrap();
        assert!(article_contract::ArticleContract::example_conflict(
            &m, &json!(draft), &["answer".into()]
        ).is_none());
    }
}
