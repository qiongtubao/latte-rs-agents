//! A two-line initialization is one operation. Use only a complete pinned
//! C declaration, never infer what the operand expressions evaluate to.
use super::*;

pub(super) struct Calculation {
    first: usize,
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
    #[test]
    fn one_operation_seeds_both_lines_and_a_separate_hypothetical_exercise() {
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
