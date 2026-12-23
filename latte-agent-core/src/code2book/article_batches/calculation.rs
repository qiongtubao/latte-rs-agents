//! A two-line initialization is one operation. Use only a complete pinned
//! C declaration, never infer what the operand expressions evaluate to.
use super::*;

pub(super) struct Calculation {
    first: usize,
    pub(super) reads: origins::Reads,
    dynamic: Option<[String; 2]>,
    name: String,
    left: String,
    right: String,
    op: String,
    result: u32,
    call: Option<[String; 2]>,
}

pub(super) fn derive(m: &Material) -> Option<Calculation> {
    if graph_language(&m.source_path).ok()? != "c"
        || m.experiment.is_some()
        || m.coverage.as_ref()?.contrast.is_some()
    {
        return None;
    }
    let source = m.code.join("\n");
    let tree = return_facts::parse_c(&source)?;
    let body = return_facts::definition(&tree, &source, &m.symbol)?.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut found = None;
    for decl in body
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "declaration")
    {
        let Some(init) = decl.child_by_field_name("declarator") else {
            continue;
        };
        if init.kind() != "init_declarator" || decl.named_child_count() != 2 {
            continue;
        }
        let ty = decl.child_by_field_name("type")?;
        if !matches!(&source[ty.byte_range()], "unsigned" | "unsigned int") {
            continue;
        }
        let id = init.child_by_field_name("declarator")?;
        let expr = init.child_by_field_name("value")?;
        let name = &source[id.byte_range()];
        if id.kind() != "identifier"
            || expr.kind() != "binary_expression"
            || !crate::learn_cite::contains_word(&m.question, name)
        {
            continue;
        }
        let left = expr.child_by_field_name("left")?;
        let right = expr.child_by_field_name("right")?;
        let operator = expr.child_by_field_name("operator")?;
        let start = decl.start_position().row;
        if left.end_position().row != start
            || operator.start_position().row != start + 1
            || decl.end_position().row != start + 1
            || expr.named_child_count() != 2
            || found.is_some()
        {
            return None;
        }
        let op = &source[operator.byte_range()];
        // These are hypothetical small unsigned operands, not a claim that
        // this program can actually produce them.
        let result = match op {
            ">>" => 13 >> 2,
            "<<" => 13 << 2,
            "+" => 13 + 2,
            "-" => 13 - 2,
            "*" => 13 * 2,
            "/" => 13 / 2,
            "%" => 13 % 2,
            "&" => 13 & 2,
            "|" => 13 | 2,
            "^" => 13 ^ 2,
            _ => return None,
        };
        let operand = |n: tree_sitter::Node<'_>| {
            let raw = &source[n.byte_range()];
            (raw.len() <= 120 && !raw.contains(['\n', '\r', '`']) && !raw.contains("/*"))
                .then(|| raw.to_owned())
        };
        found = Some(Calculation {
            first: m.start_line + start,
            reads: origins::reads(left, right, &source),
            dynamic: runtime_name(left, &source)
                .zip(runtime_name(right, &source))
                .map(|(a, b)| [a, b]),
            name: name.to_owned(),
            left: operand(left)?,
            right: operand(right)?,
            op: op.to_owned(),
            result,
            call: following_call(decl, &source, name),
        });
    }
    found
}

// Describe the next use only when every argument belongs to exactly one
// source line. Argument positions do not imply C evaluation order.
fn following_call(decl: tree_sitter::Node<'_>, source: &str, name: &str) -> Option<[String; 2]> {
    let stmt = decl.next_named_sibling()?;
    let first = decl.end_position().row + 1;
    if stmt.kind() != "expression_statement"
        || stmt.start_position().row != first
        || stmt.end_position().row != first + 1
        || stmt.byte_range().len() > 200
    {
        return None;
    }
    let call = stmt.named_child(0)?;
    let func = call.child_by_field_name("function")?;
    if call.kind() != "call_expression" || func.kind() != "identifier" {
        return None;
    }
    let callee = &source[func.byte_range()];
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut rows = [Vec::new(), Vec::new()];
    let mut position = None;
    for (i, arg) in args.named_children(&mut cursor).enumerate() {
        let row = arg.start_position().row;
        if row != arg.end_position().row
            || !matches!(
                arg.kind(),
                "identifier"
                    | "number_literal"
                    | "pointer_expression"
                    | "subscript_expression"
                    | "field_expression"
            )
        {
            return None;
        }
        let text = &source[arg.byte_range()];
        if text.contains("/*") || text.contains('`') {
            return None;
        }
        if text == name && position.replace(i + 1).is_some() {
            return None;
        }
        rows.get_mut(row.checked_sub(first)?)?.push(text);
    }
    let position = position?;
    if rows.iter().any(Vec::is_empty) {
        return None;
    }
    Some([
        format!(
            "开始调用 {callee}，本行列出前 {} 个实参：{}。实参列表延续到下一行。",
            rows[0].len(),
            rows[0].join("、")
        ),
        format!(
            "接上行，{callee} 剩余的实参为 {}。刚算出的 {name} 是这次调用的第 {position} 个实参。",
            rows[1].join("、")
        ),
    ])
}

// Do not treat literals or local variables as unknown external inputs.
// Select the actual accessor or member, never its indexes or arguments.
fn runtime_name(node: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    let name = match node.kind() {
        "call_expression" => node.child_by_field_name("function")?,
        "field_expression" => node.child_by_field_name("field")?,
        "subscript_expression" => {
            return runtime_name(node.child_by_field_name("argument")?, source);
        }
        _ => return None,
    };
    matches!(name.kind(), "identifier" | "field_identifier")
        .then(|| source[name.byte_range()].to_owned())
}

// A coverage scenario identifies the inputs to observe. It does not supply
// their values. Keep examples symbolic when both operands are runtime reads.
impl Calculation {
    pub(super) fn example(&self, coverage: &Coverage) -> Option<Example> {
        self.dynamic.as_ref()?;
        Some(Example {
            example_input: if coverage.condition.chars().count() < 8 {
                format!("本例的输入条件是{}。", coverage.condition)
            } else {
                coverage.condition.clone()
            },
            example_reason: format!(
                "执行到第 {}–{} 行时，把 {} 的值记作 A，把 {} 的值记作 B。两行合起来只做一次初始化。",
                self.first,
                self.first + 1,
                self.left,
                self.right
            ),
            example_result: format!(
                "按源码推算，{} = A {} B。计划观察的内容是{}。本例没有实测记录，具体数值取决于本次的 A 和 B，不能仅凭输入条件确定。",
                self.name,
                self.op,
                coverage.observe.trim_end_matches('。')
            ),
        })
    }
}

// Require the result and both actual operands in one claim. A short field
// name is an alias only when the pinned getter was proved to read it.
fn shift_product(m: &Material, term: Option<&str>, text: &str) -> Option<&'static str> {
    use std::sync::LazyLock;
    if !text.contains("相乘") && !text.contains("乘以") && !text.contains("乘积") {
        return None;
    }
    static PRODUCT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"([a-zA-Z_][a-zA-Z_0-9]*)\s*",
            r"(?:(?:与|和|跟)\s*([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:相乘|的乘积)",
            r"|乘以\s*([a-zA-Z_][a-zA-Z_0-9]*))"
        ))
        .unwrap()
    });
    let calc = derive(m)?;
    let [left, right] = calc.dynamic.as_ref()?;
    let error = match calc.op.as_str() {
        ">>" => "源码将左操作数右移指定的位数，不能把两个操作数直接相乘。",
        "<<" => "源码将左操作数左移指定的位数，不能把两个操作数直接相乘。",
        _ => return None,
    };
    let matches = |name: &str, operand: &str| {
        name == operand
            || m.calculation_origins.as_ref().is_some_and(|facts| {
                let pair = &facts["field_access"];
                pair["read"]["symbol"] == operand && pair["field"] == name
            })
    };
    for clause in text.split_inclusive(['。', '；', '，', ',', '？', '?', '！', '\n']) {
        if clause.ends_with(['？', '?'])
            || [
                "不",
                "并非",
                "假设",
                "如果",
                "是否",
                "错误",
                "误以为",
                "避免",
            ]
            .iter()
            .any(|marker| clause.contains(marker))
        {
            continue;
        }
        if !crate::learn_cite::contains_word(clause, &calc.name)
            && !term.is_some_and(|t| crate::learn_cite::contains_word(t, &calc.name))
        {
            continue;
        }
        for pair in PRODUCT.captures_iter(clause) {
            let a = pair.get(1)?.as_str();
            let b = pair.get(2).or_else(|| pair.get(3))?.as_str();
            if (matches(a, left) && matches(b, right)) || (matches(a, right) && matches(b, left)) {
                return Some(error);
            }
        }
    }
    None
}

pub(in crate::code2book) fn numeric_conflict(
    m: &Material,
    term: Option<&str>,
    text: &str,
) -> Option<&'static str> {
    use std::sync::LazyLock;
    if let Some(reason) = shift_product(m, term, text) {
        return Some(reason);
    }
    static VALUE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[^A-Za-z_0-9])([A-Za-z_][A-Za-z_0-9]*)(?:\s*\[[^\]]{1,80}\])?",
            r"\s*(?:默认值|的值|初始值)?\s*(?:=|为|是|等于|取值为)\s*[+-]?[0-9]+"
        ))
        .unwrap()
    });
    static DEFAULT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"默认[^。！？；\n]{0,60}(?:为|是|等于|=|取值)\s*[+-]?[0-9]").unwrap()
    });
    const CONSTANT: &str = "编译期常量";
    if !text.contains(CONSTANT) && !VALUE.is_match(text) && !DEFAULT.is_match(text) {
        return None;
    }
    let calc = derive(m)?;
    let [a, b] = calc.dynamic.as_ref()?;
    let names = [calc.name.as_str(), a.as_str(), b.as_str()];
    for sentence in text.split(['。', '！', '？', '；', '\n']) {
        let named = term.is_some_and(|t| names.contains(&t))
            || names
                .iter()
                .any(|n| crate::learn_cite::contains_word(sentence, n));
        for (pos, _) in sentence.match_indices(CONSTANT) {
            let prefix = sentence[..pos].trim_end();
            if ["不是", "并非", "不能确认是", "不一定是", "未必是"]
                .iter()
                .any(|s| prefix.ends_with(s))
            {
                continue;
            }
            // A lookup does not prove that the backing table was built at
            // compile time. Match only a referenced operand identifier.
            let after = sentence[pos + CONSTANT.len()..]
                .trim_start_matches('表')
                .trim_start();
            let id = after
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()?;
            if !id.is_empty()
                && [calc.left.as_str(), calc.right.as_str()]
                    .iter()
                    .any(|expr| crate::learn_cite::contains_word(expr, id))
            {
                return Some(
                    "当前引文只证明读取了操作数，不能据此断定其为编译期常量。请说明读取位置。",
                );
            }
        }
        let default = named && DEFAULT.is_match(sentence);
        let assignment = VALUE.captures_iter(sentence).any(|hit| {
            let suffix = sentence[hit.get(0).unwrap().end()..].trim_start();
            names.contains(&&hit[1])
                && !suffix.starts_with(['时', '则'])
                && !["假设", "假定", "如果", "若", "举例", "例如"]
                    .iter()
                    .any(|word| sentence[..hit.get(1).unwrap().start()].contains(word))
        });
        if default || assignment {
            return Some(
                "运行时操作数缺少已验证的数值依据。保留源码公式，或明确标注假设值，不能推断默认值。",
            );
        }
    }
    None
}

// Rebuild the same bounded group for validation, review and patch replay.
// Existing address/argument facts take precedence over a calculation.
pub(in crate::code2book) fn calculation_note(m: &Material, line: usize) -> Option<String> {
    let calc = derive(m)?;
    let range = calc.first..calc.first + 4;
    if !range.contains(&line) {
        return None;
    }
    let lines: Vec<_> = article_contract::required_note_lines(m)
        .filter(|n| range.contains(n))
        .collect();
    let mut notes: BTreeMap<_, _> = lines
        .iter()
        .filter_map(|&n| review_calls::base_call_note(m, n).map(|note| (n, note)))
        .collect();
    if notes.contains_key(&line) {
        return None;
    }
    calc.seed(&lines, &mut notes);
    notes.remove(&line)
}

impl Calculation {
    pub(super) fn seed(&self, lines: &[usize], notes: &mut BTreeMap<usize, String>) {
        let n = self.first;
        if [n, n + 1]
            .iter()
            .any(|k| !lines.contains(k) || notes.contains_key(k))
        {
            return;
        }
        notes.insert(
            n,
            format!(
                "声明无符号整数 {}，{} 是初始化表达式的左操作数，运算延续到下一行。",
                self.name, self.left
            ),
        );
        notes.insert(
            n + 1,
            format!(
                "接上行，用 {} 作为 {} 的右操作数，将整个表达式的结果用于初始化 {}。",
                self.right, self.op, self.name
            ),
        );
        if let Some(call) = &self.call {
            if [n + 2, n + 3]
                .iter()
                .all(|k| lines.contains(k) && !notes.contains_key(k))
            {
                notes.insert(n + 2, call[0].clone());
                notes.insert(n + 3, call[1].clone());
            }
        }
    }

    pub(super) fn exercise(&self) -> (String, String) {
        (
            format!(
                "只练习第 {}–{} 行初始化 {} 时用到的 {} 运算。假设左右操作数是无符号整数 13 和 2，结果是多少？",
                self.first,
                self.first + 1,
                self.name,
                self.op
            ),
            format!(
                "代入假设值，13 {} 2 = {}。实际计算要使用 {} 和 {} 的值。",
                self.op, self.result, self.left, self.right
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material() -> Material {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.question = "如何计算 count？".into();
        m.coverage = Some(
            serde_json::from_value(
                json!({"condition":"非空输入","observe":"读取结果","stages":["state"]}),
            )
            .unwrap(),
        );
        m.code = "void alloc(void) {\n unsigned count = capacity()\n >> cfg->order;\n}"
            .lines()
            .map(str::to_owned)
            .collect();
        m
    }

    #[test]
    fn seeded_example_is_not_restored_and_only_owns_its_matching_exercise() {
        let workflow: crate::workflow::WorkflowDef = toml::from_str(
            r#"
name = "code2book_write_article"
[[steps]]
id = "write"
role = "tech_writer"
task = "材料 {{material}} 批次 {{article_batch}}"
"#,
        )
        .unwrap();
        let m = material();
        let mut batch = Batch::start(&json!(m).to_string(), &workflow.steps[0], None).unwrap();
        let batch = Arc::make_mut(&mut batch);
        for &n in &batch.lines {
            batch.notes.entry(n).or_insert_with(|| "函数边界".into());
        }
        batch.seed_example();
        assert_eq!(batch.reused(), (0, false));
        let (question, answer) = batch.example_check().unwrap();
        assert!(question.ends_with('？') && !question.contains("= 3"));
        assert!(answer.contains("13 >> 2 = 3"));
        batch.example.as_mut().unwrap().example_reason = "另一种推演".into();
        assert!(batch.example_check().is_none());
    }

    #[test]
    fn calculation_review_repairs_explanation_and_refreshes_only_stale_notes() {
        let workflow: crate::workflow::WorkflowDef = toml::from_str(
            r#"
name = "code2book_write_article"
[[steps]]
id = "write"
role = "tech_writer"
task = "材料 {{material}} 批次 {{article_batch}}"
"#,
        )
        .unwrap();
        let step = &workflow.steps[0];
        let m = material();
        let payload = json!(m);
        let raw = payload.to_string();
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        let batch = Batch::start(&raw, step, None).unwrap();
        for &line in &batch.lines {
            draft.notes.insert(
                line,
                batch
                    .notes
                    .get(&line)
                    .cloned()
                    .unwrap_or_else(|| "这里是函数的边界".into()),
            );
        }
        let text = compact(&draft).unwrap();
        for feedback in [
            r#"TARGETS: ["notes.43","notes.44"]"#,
            r#"TARGETS: ["notes.42","notes.43"]"#,
            r#"TARGETS: ["notes.43","explanation"]"#,
        ] {
            assert!(article_repair::check_rejection(feedback, &raw, &text).is_err());
        }
        let note = draft.notes[&43].clone();
        draft
            .notes
            .insert(43, "旧稿在这里塞入了错误的计算顺序".into());
        assert!(article_contract::note_error(&m, 43, &draft.notes[&43]).is_some());
        let signatures = signatures(&payload, &draft, step).unwrap();
        let restored = Batch::start(&raw, step, Some(Prior { signatures, draft })).unwrap();
        assert_eq!(restored.notes[&43], note);
        assert_eq!(restored.reused(), (batch.lines.len() - 1, false));
        assert!(restored.pending().is_empty());
        assert!(!restored.framing_only());
    }

    #[test]
    fn shift_is_not_a_product_of_the_two_runtime_reads() {
        let mut m = material();
        let claim = "具体 count 数值还需从当次读取的 limit 与 order 相乘得出。";
        assert!(numeric_conflict(&m, None, claim).is_none());
        m.calculation_origins = Some(json!({
            "field_access":{"read":{"symbol":"capacity"},"field":"limit"}
        }));
        assert!(numeric_conflict(&m, None, claim).unwrap().contains("右移"));
        assert!(numeric_conflict(&m, Some("count"), "取 order 和 limit 的乘积").is_some());
        for valid in [
            "count 不是 limit 与 order 相乘的结果。",
            "count 取 limit 与 order 相乘的结果吗？",
            "另一个值由 limit 与 order 相乘得出。",
            "count 取 limit 与 factor 的乘积。",
            "count 由 limit 乘以 2 的负 order 次幂得出。",
            "count 另举例，只计算 limit 和 reorder 的乘积。",
        ] {
            assert!(numeric_conflict(&m, None, valid).is_none(), "{valid}");
        }
        m.code[2] = " << cfg->order;".into();
        assert!(numeric_conflict(&m, None, "count 是 capacity 乘以 order")
            .unwrap()
            .contains("左移"));
        m.code[2] = " * cfg->order;".into();
        assert!(numeric_conflict(&m, None, claim).is_none());
    }

    #[test]
    fn dynamic_calculations_do_not_imply_defaults() {
        let mut m = material();
        m.code[1] = " unsigned count = capacity(&table[index])".into();
        m.code[2] = " >> cfg->order[index];".into();
        let calc = derive(&m).unwrap();
        let example = calc.example(m.coverage.as_ref().unwrap()).unwrap();
        assert!(example.example_result.contains("count = A >> B"));
        assert!(example.example_result.contains("没有实测记录"));
        assert!(measurement_claim(&example.example_result).is_none());
        assert!(example.example_reason.contains("cfg->order[index]"));
        for text in [
            "读取的是编译期常量表 table",
            "count=10",
            "order[index] 为 1",
            "capacity 默认值为 20",
            "count 的默认配置下结果是 10",
        ] {
            assert!(numeric_conflict(&m, None, text).is_some(), "{text}");
        }
        for text in [
            "不是编译期常量表 table",
            "编译期常量表 unrelated",
            "假设 count=10",
            "当 count 为 10 时",
            "如果 order[index] 等于 2，结果会怎样？",
            "例如 order[index] 为 1",
            "count = A >> B",
            "discount=10",
            "第 43 行的 count",
            "读取 64 字节档的值",
        ] {
            assert!(numeric_conflict(&m, None, text).is_none(), "{text}");
        }
        assert!(numeric_conflict(&m, Some("capacity"), "默认配置下 64 字节档是 20").is_some());
        assert!(numeric_conflict(&m, Some("other"), "默认配置下 64 字节档是 20").is_none());
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.example_result = "补货时 count=10".into();
        draft
            .terms
            .insert("capacity".into(), "默认配置下 64 字节档是 20".into());
        draft.notes.insert(43, "计算得 count=10".into());
        draft.recap = "所以 count=10".into();
        let reason = article_contract::check_submission(&draft, &m)
            .unwrap_err()
            .reason();
        for field in ["example_result", "terms.capacity", "notes.43", "recap"] {
            assert!(reason.contains(field), "{reason}");
        }
        m.code[2] = " >> 2;".into();
        assert!(derive(&m)
            .unwrap()
            .example(m.coverage.as_ref().unwrap())
            .is_none());
    }

    #[test]
    fn derived_arguments_never_become_prose_edits_on_review_or_resume() {
        let mut m = material();
        m.code.insert(3, " send(ctx, buf,".into());
        m.code.insert(4, "      &info[index], count);".into());
        let mut vars = article_repair::tests::fixture();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        let note = calculation_note(&m, 46).unwrap();
        assert!(note.contains("第 4 个实参"));
        draft.notes.insert(46, note);
        vars.insert("material".into(), compact(&m).unwrap());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let raw =
            "VERDICT: REJECT\nTARGETS: [\"notes.46\"]\nnotes.46：没有声明，不能确认第四个实参";
        for rejection in [
            raw.to_owned(),
            raw.replace("notes.46", "read_only_source_notes.46"),
            raw.replacen("notes.46", "explanation", 1),
        ] {
            assert!(article_findings::filter_rejection(&vars, &rejection).is_none());
            let conflict = article_repair::review_conflict(&vars, &rejection).unwrap();
            assert!(conflict.contains("第 46 行"));
            assert!(article_repair::check_rejection(
                &rejection,
                &vars["material"],
                &vars["article_draft"]
            )
            .is_err());
            assert!(article_repair::Repair::prepare(&vars, &rejection).is_err());
        }
        let mixed = format!(
            "{}\nrecap：缺少边界条件",
            raw.replace("\"]", "\",\"recap\"]")
        );
        assert!(article_findings::filter_rejection(&vars, &mixed).is_none());
        let after = article_findings::filter_after_recheck(&vars, &mixed, true).unwrap();
        assert_eq!(article_repair::targets(&after).unwrap(), ["recap"]);
        assert!(after.contains("缺少边界条件"));
        assert!(article_findings::filter_after_recheck(&vars, raw, true).is_none());
        let broken = r#"VERDICT: REJECT
TARGETS: [{"target":"answer","reason":"少一个引号。},{"target":"recap","reason":"另一个问题"}]"#;
        let recover = |original, retry| article_findings::recover_rejection(&vars, original, retry);
        assert_eq!(recover(&mixed, broken).as_deref(), Some(after.as_str()));
        assert!(recover(raw, broken).is_none());
        assert!(recover(&mixed, "VERDICT: PASS").is_none());
        assert!(recover(&mixed, &after).is_none());
        let quoted = mixed.replace(
            "没有声明，不能确认第四个实参",
            "“adjust 第 157 0行”行号有误",
        );
        draft.explanation = "更新发生在 adjust 第 157 0行。".into();
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let kept = article_findings::filter_rejection(&vars, &quoted).unwrap();
        assert_eq!(
            article_repair::targets(&kept).unwrap(),
            ["explanation", "recap"]
        );
        assert!(kept.contains("缺少边界条件") && kept.contains("行号有误"));
        assert!(!kept.contains("notes.46"));
        assert!(article_repair::review_conflict(&vars, &kept).is_none());
        let original = draft.recap.clone();
        draft.recap = draft.explanation.clone();
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        assert!(article_findings::filter_rejection(&vars, &quoted).is_none());
        draft.recap = original;
        draft.notes.insert(46, "尚未核对的手写说明".into());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        assert!(article_findings::filter_rejection(&vars, &quoted).is_none());
        assert!(article_repair::review_conflict(&vars, raw).is_none());
    }

    #[test]
    fn one_operation_seeds_both_lines_and_a_separate_hypothetical_exercise() {
        let mut m = material();
        let calc = derive(&m).unwrap();
        let mut notes = BTreeMap::new();
        calc.seed(&[43, 44], &mut notes);
        assert!(notes[&43].contains("左操作数"));
        assert!(notes[&44].contains("初始化 count"));
        let (q, a) = calc.exercise();
        assert!(q.ends_with('？') && a.contains("13 >> 2 = 3"));
        m.code.insert(3, " send(ctx, buf,".into());
        m.code.insert(4, "      &info[index], count);".into());
        let call = derive(&m).unwrap().call.unwrap();
        assert!(call[0].contains("ctx、buf") && !call[0].contains("info"));
        assert!(call[1].contains("&info[index]、count") && call[1].contains("第 4 个实参"));
        m.code[3] = " send(ctx, buf[index +".into();
        m.code[4] = "      1], count);".into();
        assert!(derive(&m).unwrap().call.is_none());
        m.question = "另一个计算".into();
        assert!(derive(&m).is_none());
        m.question = "如何计算 count？".into();
        m.code[2] = " + other;".into();
        assert!(derive(&m).unwrap().exercise().1.contains("13 + 2 = 15"));
        m.code.pop();
        assert!(derive(&m).is_none());
    }
}
