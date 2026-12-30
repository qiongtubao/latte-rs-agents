//! Identify a single initialization from the pinned C syntax tree. Its
//! source layout controls annotations, never the meaning of the expression.
use super::*;

pub(super) struct Calculation {
    first: usize,
    last: usize,
    split_operands: bool,
    constants: [Option<u32>; 2],
    pub(super) reads: origins::Reads,
    right_read: bool,
    dynamic: Option<[String; 2]>,
    name: String,
    left: String,
    right: String,
    op: String,
    result: u32,
    call: Option<[String; 2]>,
}

// A storage annotation can be parsed as a type with the real return
// type in an ERROR node. Mask only that one token and require an otherwise
// clean reparse at exactly the original declarator and body offsets.
fn calculation_tree(source: &str, symbol: &str) -> Option<tree_sitter::Tree> {
    let tree = return_facts::parse_c(source)?;
    let root = tree.root_node();
    if !root.has_error() {
        return Some(tree);
    }
    let f = root.named_child(0)?;
    let marker = f.child_by_field_name("type")?;
    let token = &source[marker.byte_range()];
    let decl = f.child_by_field_name("declarator")?;
    let body = f.child_by_field_name("body")?;
    if root.named_child_count() != 1
        || f.kind() != "function_definition"
        || marker.kind() != "type_identifier"
        || !token.bytes().any(|b| b.is_ascii_uppercase())
        || !token
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        || decl.has_error()
        || body.has_error()
    {
        return None;
    }
    let mut masked = source.to_owned();
    masked.replace_range(marker.byte_range(), &" ".repeat(token.len()));
    let parsed = return_facts::parse_c(&masked)?;
    let clean = return_facts::definition(&parsed, &masked, symbol)?;
    if clean.child_by_field_name("declarator")?.byte_range() != decl.byte_range()
        || clean.child_by_field_name("body")?.byte_range() != body.byte_range()
    {
        return None;
    }
    Some(parsed)
}

pub(super) fn derive(m: &Material) -> Option<Calculation> {
    if graph_language(&m.source_path).ok()? != "c"
        || m.experiment.is_some()
        || m.coverage.as_ref()?.contrast.is_some()
    {
        return None;
    }
    let source = m.code.join("\n");
    let tree = calculation_tree(&source, &m.symbol)?;
    let function = return_facts::definition(&tree, &source, &m.symbol)?;
    let body = function.child_by_field_name("body")?;
    let mut variables = BTreeSet::new();
    let mut declarator = function.child_by_field_name("declarator")?;
    while declarator.kind() == "pointer_declarator" {
        declarator = declarator.child_by_field_name("declarator")?;
    }
    if let Some(params) = declarator.child_by_field_name("parameters") {
        let mut cursor = params.walk();
        for param in params.named_children(&mut cursor) {
            if let Some(id) = param
                .child_by_field_name("declarator")
                .filter(|n| n.kind() == "identifier")
            {
                variables.insert(&source[id.byte_range()]);
            }
        }
    }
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
        let id = init.child_by_field_name("declarator")?;
        if id.kind() != "identifier" {
            continue;
        }
        let name = &source[id.byte_range()];
        let ty = decl.child_by_field_name("type")?;
        if !crate::learn_cite::contains_word(&m.question, name)
            || !matches!(&source[ty.byte_range()], "unsigned" | "unsigned int")
        {
            variables.insert(name);
            continue;
        }
        let expr = ungroup(init.child_by_field_name("value")?)?;
        if expr.kind() != "binary_expression" {
            variables.insert(name);
            continue;
        }
        let left = expr.child_by_field_name("left")?;
        let right = expr.child_by_field_name("right")?;
        let operator = expr.child_by_field_name("operator")?;
        let start = decl.start_position().row;
        let end = decl.end_position().row;
        // Never take ownership of an adjacent statement on the same line.
        let prefix = m.code.get(start)?.get(..decl.start_position().column)?;
        let suffix = m.code.get(end)?.get(decl.end_position().column..)?;
        if end - start > 7
            || expr.named_child_count() != 2
            || found.is_some()
            || !prefix.trim().is_empty()
            || !suffix.trim().is_empty()
        {
            return None;
        }
        let split_operands = end == start + 1
            && left.end_position().row == start
            && right.start_position().row == end;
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
            if raw.len() > 120
                || raw.contains(['\r', '`', '\\'])
                || raw.contains("/*")
                || raw.contains("//")
            {
                return None;
            }
            Some(raw.lines().map(str::trim).collect::<Vec<_>>().join(" "))
        };
        let read = |n| {
            let node = ungroup(n)?;
            let raw = &source[node.byte_range()];
            if node.kind() == "identifier" && variables.contains(raw) {
                Some(raw.to_owned())
            } else {
                runtime_name(node, &source)
            }
        };
        let right_name = read(right);
        let last = m.start_line.checked_add(end)?;
        last.checked_add(2)?;
        found = Some(Calculation {
            first: m.start_line.checked_add(start)?,
            last,
            split_operands,
            constants: [
                proof::constant(left, &source),
                proof::constant(right, &source),
            ],
            reads: origins::reads(ungroup(left)?, ungroup(right)?, &source),
            right_read: right_name.is_some(),
            dynamic: read(left).zip(right_name).map(|(a, b)| [a, b]),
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

fn ungroup(mut node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    while node.kind() == "parenthesized_expression" {
        if node.named_child_count() != 1 {
            return None;
        }
        node = node.named_child(0)?;
    }
    Some(node)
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

mod consistency;
pub(in crate::code2book) use consistency::Formula;
mod proof;
pub(in crate::code2book) use proof::calculation_evidence;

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
    let formula = Formula::derive_for(m)?;
    let calc = &formula.calc;
    let error = match calc.op.as_str() {
        ">>" => "源码将左操作数右移指定的位数，不能把两个操作数直接相乘。",
        "<<" => "源码将左操作数左移指定的位数，不能把两个操作数直接相乘。",
        _ => return None,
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
            if formula.pair_matches(a, b) || formula.pair_matches(b, a) {
                return Some(error);
            }
        }
    }
    None
}

// A paired update identifies a mutable shift count, never its trajectory.
// Bind an indexed spelling only when the complete operand matches the pinned read.
struct ShiftTerm {
    names: Vec<String>,
    meaning: String,
}

impl ShiftTerm {
    pub(in crate::code2book) fn derive_for(m: &Material) -> Option<Self> {
        let pairs = m.calculation_origins.as_ref()?["branch_updates"].as_array()?;
        let formula = Formula::derive_for(m)?;
        let calc = &formula.calc;
        let [left, field] = calc.dynamic.as_ref()?;
        if calc.op != ">>" || left == field || *field == calc.name
            || !pairs.iter().any(|pair| pair["field"] == *field)
        {
            return None;
        }
        let meaning = format!(
            "计算 {} 时读取的右移位数。它决定把左操作数向右移多少位。源码中有增加和减少该位数的不同分支，本次取值取决于读取时的状态。",
            calc.name
        );
        let mut names: Vec<_> = formula.indexed_right().map(str::to_owned).collect();
        names.push(field.clone());
        Some(Self { names, meaning })
    }

    pub(in crate::code2book) fn definition(&self, key: &str) -> Option<&str> {
        let key = key.trim();
        let suffix = self.names.iter().find_map(|name| key.strip_prefix(name))?.trim();
        if !suffix.is_empty() {
            let label = suffix.strip_prefix('（').and_then(|s| s.strip_suffix('）'))
                .or_else(|| suffix.strip_prefix('(')?.strip_suffix(')'))?;
            if label.is_empty() || !label.chars().all(|c| ('一'..='鿿').contains(&c)) {
                return None;
            }
        }
        Some(&self.meaning)
    }

}

// IDs are local to the pinned material. Labels are presentation aliases,
// never authority to grant a write or to import a fact from another draft.
#[derive(Clone, Copy)]
enum OutputFact {
    Flag,
    Order,
    Operation,
    Failure,
}

impl OutputFact {
    fn id(self) -> &'static str {
        match self {
            Self::Flag => "calculation_steps[0].output_flag",
            Self::Order => "calculation_steps[0].call_order",
            Self::Operation => "calculation_steps[0].operation",
            Self::Failure => "calculation_steps[0].failure",
        }
    }
}

pub(in crate::code2book) struct GeneratedTerms {
    shift: Option<ShiftTerm>,
    outputs: BTreeMap<String, (OutputFact, String)>,
}

impl GeneratedTerms {
    // Output definitions come from the selected decision in guide zero.
    // Shift definitions have different provenance and must not inherit it.
    pub(in crate::code2book) fn calculation_targets(m: &Material) -> Vec<String> {
        Self::derive_for(m).into_iter()
            .flat_map(|terms| terms.outputs.into_keys())
            .map(|name| format!("terms.{name}"))
            .collect()
    }

    pub(in crate::code2book) fn derive_for(m: &Material) -> Option<Self> {
        let shift = ShiftTerm::derive_for(m);
        let mut outputs = BTreeMap::new();
        if let Some((name, text)) = calculation_steps::context::output_term(m) {
            outputs.insert(name, (OutputFact::Flag, text));
        }
        if let Some(order) = calculation_steps::context::ordered_term(m) {
            outputs.insert(order.name.to_owned(), (OutputFact::Order, order.meaning));
        }
        if let Some((failure, aliases)) = calculation_steps::context::operation_terms(m) {
            outputs.insert(failure.0, (OutputFact::Failure, failure.1));
            for (name, text) in aliases {
                outputs.insert(name, (OutputFact::Operation, text));
            }
        }
        (shift.is_some() || !outputs.is_empty()).then_some(Self { shift, outputs })
    }

    pub(in crate::code2book) fn definition(&self, key: &str) -> Option<&str> {
        self.outputs.get(key.trim()).map(|(_, text)| text.as_str())
            .or_else(|| self.shift.as_ref()?.definition(key))
    }

    pub(in crate::code2book) fn fact_id(&self, key: &str, value: &str) -> Option<&'static str> {
        if self.definition(key)? != value {
            return None;
        }
        Some(match self.outputs.get(key.trim()) {
            Some((fact, _)) => fact.id(),
            None => "shift",
        })
    }

    // Only on a new, nonempty glossary. Replay and scoped patches must
    // never grow the dictionary or infer a concept from an unfamiliar alias.
    pub(in crate::code2book) fn supply_outputs(m: &Material, terms: &mut BTreeMap<String, String>) {
        if terms.is_empty() {
            return;
        }
        if let Some(fixed) = Self::derive_for(m) {
            for (key, (fact, text)) in fixed.outputs {
                if matches!(fact, OutputFact::Flag | OutputFact::Order) {
                    terms.entry(key).or_insert(text);
                }
            }
        }
    }

    pub(in crate::code2book) fn bind(m: &Material, terms: &mut BTreeMap<String, String>) {
        if let Some((callee, _, callback)) = local_facts::forwarded_callback(m) {
            if let Some(meaning) = terms.get_mut("函数指针") {
                *meaning = format!("指向函数的指针。这里 &{callback} 取得一个指向 {callback} 的指针，{callee} 可以通过它调用这个函数。传递指针时不会执行 {callback}。");
            }
        }
        if let Some(term) = Self::derive_for(m) {
            for (key, value) in terms {
                if let Some(meaning) = term.definition(key) {
                    *value = meaning.to_owned();
                }
            }
        }
    }
}

// A branch pair proves possible updates, not a sequence of executions.
// Require a repeated outcome and bind it to this computation. Leave worked
// examples and explicit changes in the shift distance to the formula checks.
fn repeated_shift_claim(sentence: &str, term: Option<&str>, field: &str, result: &str) -> bool {
    use crate::learn_cite::contains_word;
    use std::sync::LazyLock;
    static TREND: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:逐次|逐轮|逐步|每次|每轮|连续|反复)(?:都|会|就|再|自动|地|而|将|[0-9一二三四五六七八九十]+次)*(?:减半|翻倍|加倍)").unwrap()
    });
    let named = |s: &str| contains_word(s, field) || contains_word(s, result);
    if !named(sentence) && !term.is_some_and(named) {
        return false;
    }
    for hit in TREND.find_iter(sentence) {
        let prefix = &sentence[..hit.start()];
        let scope = prefix.rsplit('但').next().unwrap_or(prefix);
        if [
            "并非",
            "不是",
            "不能",
            "不会",
            "未必",
            "不一定",
            "可能",
            "是否",
            "误以为",
            "假设",
            "如果",
            "若",
            "例如",
            "举例",
            "每增加",
            "每减少",
            "加一",
            "减一",
            "加 1",
            "减 1",
        ]
        .iter()
        .any(|marker| scope.contains(marker))
        {
            continue;
        }
        let clause = scope.rsplit(['，', ',']).next().unwrap_or_default();
        if named(clause)
            || ((term.is_some_and(named) || named(scope))
                && !clause.bytes().any(|c| c.is_ascii_alphabetic() || c == b'_'))
        {
            return true;
        }
    }
    false
}

// A minimum shift is not a minimum result. Scope the check to a named
// dynamic result and a source-backed, mutable right operand. A post-write
// bound alone never establishes the value read by the caller.
fn shift_boundary(m: &Material, term: Option<&str>, text: &str) -> Option<&'static str> {
    use crate::learn_cite::contains_word;
    use std::sync::LazyLock;
    if !["至少", "不低于", "编译时", "编译期", "减半", "翻倍", "加倍"].iter().any(|s| text.contains(s)) {
        return None;
    }
    let origins = m.calculation_origins.as_ref()?;
    let calc = derive(m)?;
    let [_, field] = calc.dynamic.as_ref()?;
    if calc.op != ">>" || !origins["branch_updates"].as_array()?.iter().any(|p| p["field"] == *field) {
        return None;
    }
    static HALF: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"([a-zA-Z_][a-zA-Z_0-9]*)\s*(?:至少[为是有]?|不低于)\s*(?:上限|原值|容量|最大容量|左操作数)的(?:一半|二分之一|1/2)").unwrap()
    });
    let bounded = origins["decrement_bounds"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| row["field"] == *field && row["min_after_decrement"].as_u64().is_some_and(|n| n >= 1))
    });
    for sentence in text.split_inclusive(['。', '！', '？', '?', '；', ';', '\n']) {
        if sentence.ends_with(['？', '?']) { continue; }
        if repeated_shift_claim(sentence, term, field, &calc.name) {
            return Some("右移位数在不同分支中既可能增加也可能减少，不能据此推断结果会连续减半或翻倍。请说明本次计算中该字段的用途，或明确给出假设的操作数变化。");
        }
        for clause in sentence.split(['，', ',']) {
            if ["并非", "不是", "不能", "不一定", "误以为", "是否", "假设", "如果", "若"]
                .iter().any(|s| clause.contains(s)) {
                continue;
            }
            if bounded && HALF.captures_iter(clause).any(|hit| &hit[1] == calc.name) {
                return Some("右移位数的下界不能推出结果的下界。非负数在有效范围内右移至少一位，结果至多为原值的一半，向下取整。");
            }
            if (clause.contains("编译时初始化") || clause.contains("编译期初始化"))
                && (contains_word(clause, field)
                    || term.is_some_and(|t| contains_word(t, field))
                    || (clause.contains("后者") && contains_word(sentence, field)))
            {
                return Some("源码中的函数写入不能证明该字段在编译时初始化。请区分初始化语句与运行时读取。");
            }
        }
    }
    None
}

// An assignment in a named function is evidence of a write site, not a
// measurement. Only exempt that exact occurrence, never the whole sentence.
fn cites_member_write(m: &Material, sentence: &str, hit: &regex::Captures<'_>) -> bool {
    let Some(rows) = m
        .calculation_origins
        .as_ref()
        .and_then(|facts| facts["member_writes"].as_array())
    else {
        return false;
    };
    let start = hit.get(1).unwrap().start();
    let end = hit.get(0).unwrap().end();
    let prefix = sentence[..start]
        .rsplit(['，', ',', ';'])
        .next()
        .unwrap_or_default();
    if !["写入", "赋值", "初始化"]
        .iter()
        .any(|marker| prefix.contains(marker))
        || prefix.contains("读取")
        || prefix.trim_end().ends_with(['.', '>'])
        || !sentence[end..]
            .trim_start()
            .chars()
            .next()
            .is_none_or(|ch| matches!(ch, '，' | ',' | ';' | '`' | '”' | '」' | '）' | ')'))
    {
        return false;
    }
    let assignment = sentence[start..end].split_whitespace().collect::<String>();
    if !assignment.contains('=') {
        return false;
    }
    let matches = rows.iter().filter(|row| {
        let (Some(owner), Some(code)) = (row["in"].as_str(), row["code"].as_str()) else {
            return false;
        };
        if !crate::learn_cite::contains_word(prefix, owner) {
            return false;
        }
        let code = code.split_whitespace().collect::<String>();
        let Some(lhs) = code
            .strip_suffix(';')
            .and_then(|s| s.strip_suffix(&assignment))
        else {
            return false;
        };
        lhs.ends_with("->") || lhs.ends_with('.')
    });
    matches.take(2).count() == 1
}

pub(in crate::code2book) fn numeric_conflict(
    m: &Material,
    term: Option<&str>,
    text: &str,
) -> Option<&'static str> {
    use std::sync::LazyLock;
    if let Some(reason) = shift_product(m, term, text).or_else(|| shift_boundary(m, term, text)) {
        return Some(reason);
    }
    static VALUE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[^A-Za-z_0-9])([A-Za-z_][A-Za-z_0-9]*)(?:\s*\[[^\]]{1,80}\])?",
            r"\s*(?:默认值|的值|初始值)?\s*(?:=|为|是|等于|取值为)\s*[+-]?[0-9]+"
        ))
        .unwrap()
    });
    static NUMERIC_PREDICATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:为|是|等于|=|取值)\s*[+-]?[0-9]").unwrap()
    });
    const CONSTANT: &str = "编译期常量";
    if !text.contains(CONSTANT) && !VALUE.is_match(text) && !text.contains("默认") {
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
        // A lower or upper bound is not an exact default. Inspect each
        // predicate independently so a bound cannot mask another assignment.
        let default = named && sentence.contains("默认") && NUMERIC_PREDICATE.find_iter(sentence).any(|hit| {
            let Some((_, prefix)) = sentence[..hit.start()].rsplit_once("默认") else {
                return false;
            };
            prefix.chars().take(61).count() <= 60
                && !["至少", "至多", "最少", "最多"].iter().any(|limit| prefix.trim_end().ends_with(limit))
        });
        let assignment = VALUE.captures_iter(sentence).any(|hit| {
            let suffix = sentence[hit.get(0).unwrap().end()..].trim_start();
            // A compound condition can end after the second predicate.
            // Never scan into the next clause for an unrelated "时".
            let conditional = suffix.starts_with(['或','且'])
                && suffix.split(['，', ',', '：', ':']).next().is_some_and(|part|
                    part.split_once('时').is_some_and(|(before,after)|
                        before.chars().count() <= 32 && !after.starts_with(['间','长','刻'])));
            names.contains(&&hit[1])
                && !cites_member_write(m, sentence, &hit)
                && !conditional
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

impl Calculation {
    pub(super) fn seed(&self, lines: &[usize], notes: &mut BTreeMap<usize, String>) {
        let n = self.first;
        if (n..=self.last).any(|k| !lines.contains(&k) || notes.contains_key(&k)) {
            return;
        }
        if n == self.last {
            notes.insert(
                n,
                format!(
                    "用 {} 和 {} 做 {} 运算，将结果用于初始化无符号整数 {}。",
                    self.left, self.right, self.op, self.name
                ),
            );
        } else if self.split_operands {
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
        } else {
            // Wrapped arguments do not have a one-to-one mapping to lines.
            // Keep the expression evidence, but let the normal note pass
            // explain each source line instead of guessing its ownership.
            return;
        }
        if let Some(call) = &self.call {
            if [self.last + 1, self.last + 2]
                .iter()
                .all(|k| lines.contains(k) && !notes.contains_key(k))
            {
                notes.insert(self.last + 1, call[0].clone());
                notes.insert(self.last + 2, call[1].clone());
            }
        }
    }

    fn location(&self) -> String {
        if self.first == self.last {
            format!("第 {} 行", self.first)
        } else {
            format!("第 {}–{} 行", self.first, self.last)
        }
    }

    pub(super) fn exercise(&self) -> (String, String) {
        (
            format!(
                "只练习{}初始化 {} 时用到的 {} 运算。假设左右操作数是无符号整数 13 和 2，结果是多少？",
                self.location(),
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
        let mut draft = json!(batch.example.as_ref().unwrap());
        draft["self_check"] = json!(question);
        draft["answer"] = json!(answer);
        let locked = |value: &Value| article_contract::ArticleContract::example_conflict(
            &m, value, &["answer".into()]
        ).is_some();
        assert!(locked(&draft));
        draft["example_reason"] = json!("另一种推演");
        assert!(!locked(&draft));
        batch.example.as_mut().unwrap().example_reason = "另一种推演".into();
        assert!(batch.example_check().is_none());
        let mut question = "换一种推演核实结果".to_owned();
        let mut answer = "按新假设计算。".to_owned();
        batch.bind_check(&mut question, &mut answer);
        assert_eq!(question, "换一种推演核实结果");
        assert_eq!(answer, "按新假设计算。");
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
    fn shift_definition_is_stable_across_rewording_and_protected_during_repair() {
        let mut m = material();
        m.code[1] = " unsigned count = capacity(&table[index])".into();
        m.code[2] = " >> cfg->order[index];".into();
        m.calculation_origins = Some(json!({"branch_updates":[{"field":"order"}]}));
        let mut vars = article_repair::tests::fixture();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        let key = "order（指数）";
        draft.terms.insert(key.into(), "随补货次数调整的指数".into());
        draft.terms.insert("order[index]".into(), "逆移".into());
        draft.terms.insert("order[other]".into(), "单独说明索引".into());
        GeneratedTerms::bind(&m, &mut draft.terms);
        assert!(draft.terms[key].contains("计算 count 时读取的右移位数"));
        assert_eq!(draft.terms["order[index]"], draft.terms[key]);
        assert_eq!(draft.terms["order[other]"], "单独说明索引");
        let term = ShiftTerm::derive_for(&m).unwrap();
        assert_eq!(term.definition("cfg->order[index]（位数）"), term.definition(key));
        assert!(term.definition("other->order[index]").is_none());
        assert!(term.definition("order[index] 的来源").is_none());
        let first = draft.terms.clone();
        draft.terms.insert(key.into(), "随连续成功而逐次减半".into());
        GeneratedTerms::bind(&m, &mut draft.terms);
        assert_eq!(first, draft.terms);
        let mut input = json!(m);
        input["calculation_origins"] = json!(m.calculation_origins);
        vars.insert("material".into(), compact(&input).unwrap());
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let leaf = "VERDICT: REJECT\nTARGETS: [\"terms.order（指数）\"]";
        assert!(article_repair::check_rejection(leaf, &vars["material"], &vars["article_draft"]).is_err());
        let repair = article_repair::Repair::prepare(&vars, "VERDICT: REJECT\nTARGETS: [\"terms\"]").unwrap().unwrap();
        let patch = json!({"base":repair.binding().base,"changes":[{"target":"terms","value":{"other":"替换"}}]});
        assert!(repair.apply_checked(&patch.to_string()).unwrap_err().message.contains("保留"));
    }

    #[test]
    fn opposing_updates_do_not_prove_a_sequence_of_results() {
        let mut m = material();
        m.code[1] = " unsigned count = capacity(&table[index])".into();
        m.code[2] = " >> cfg->order[index];".into();
        let bad = "每个货架的指数，让补货量随连续成功而逐次减半，用来控制缓存规模。";
        assert!(numeric_conflict(&m, Some("order"), bad).is_none());
        m.calculation_origins = Some(json!({"branch_updates":[{"field":"order"}]}));
        assert!(numeric_conflict(&m, Some("order"), bad).is_some());
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.terms.insert("order".into(), bad.into());
        draft.explanation = format!("order 是{bad}");
        let failure = article_contract::check_submission(&draft, &m).unwrap_err();
        for field in ["terms.order", "explanation"] {
            assert!(failure.rejection().contains(field), "{}", failure.rejection());
        }
        assert!(numeric_conflict(&m, None, "count 每轮都会翻倍。").is_some());
        for ok in [
            "如果容量不变且位数每次增加一位，结果逐次减半。",
            "不能保证结果逐次减半。",
            "结果会逐次减半吗？",
            "other 每次翻倍。",
            "位数越大，结果越小。",
        ] {
            assert!(numeric_conflict(&m, Some("order"), ok).is_none(), "{ok}");
        }
        assert!(numeric_conflict(&m, Some("other"), bad).is_none());
        assert!(numeric_conflict(&m, None, "discount 每轮翻倍").is_none());
    }

    #[test]
    fn shift_count_lower_bound_cannot_be_applied_to_the_result() {
        let mut m = material();
        m.code[1] = " unsigned count = capacity(&table[index])".into();
        m.code[2] = " >> cfg->order[index];".into();
        let bad = "不会减到零，所以 count 至少是上限的一半。";
        assert!(numeric_conflict(&m, None, bad).is_none());
        m.calculation_origins = Some(json!({
            "branch_updates":[{"field":"order"}],
            "decrement_bounds":[{"field":"order","min_after_decrement":1}]
        }));
        let evidence = calculation_evidence(&m).unwrap();
        let bound = evidence["result_bound"].as_str().unwrap();
        assert!(derive(&m).unwrap().example(m.coverage.as_ref().unwrap()).unwrap().example_result.contains(bound));
        assert!(numeric_conflict(&m, None, bad).is_some());
        assert!(numeric_conflict(&m, None, "读取 cfg->order，后者是编译时初始化的值").is_some());
        for ok in ["count 至多是上限的一半", "count 至少是上限的一半吗？", "并非 count 至少是上限的一半", "discount 至少是上限的一半", "order 不是编译时初始化"] {
            assert!(numeric_conflict(&m, None, ok).is_none(), "{ok}");
        }
        m.code[2] = " << cfg->order[index];".into();
        assert!(calculation_evidence(&m).unwrap().get("result_bound").is_none());
        assert!(numeric_conflict(&m, None, bad).is_none());
    }

    #[test]
    fn pinned_assignment_is_not_a_runtime_reading() {
        let mut m = material();
        m.code[1] = " unsigned count = capacity(&table[index])".into();
        m.code[2] = " >> cfg->order[index];".into();
        let write = "B 的初始写入是 setup 在 i < size 时把 order[i] = 1";
        assert!(numeric_conflict(&m, None, write).is_some());
        m.calculation_origins = Some(json!({"member_writes":[
            {"in":"setup","code":"cfg->order[i] = 1;","start":17}
        ]}));
        assert!(numeric_conflict(&m, None, write).is_none());
        for bad in [
            write.replace("setup", "reset"),
            write.replace("[i]", "[index]"),
            write.replace("= 1", "= 10"),
            write.replace("= 1", "= 1 + 1"),
            write.replace("初始写入", "本次读取"),
            format!("{write}，所以 order[index] = 1"),
        ] {
            assert!(numeric_conflict(&m, None, &bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn dynamic_calculations_do_not_imply_defaults() {
        let mut m = material();
        m.code[1] = " unsigned count = capacity(&table[index])".into();
        m.code[2] = " >> cfg->order[index];".into();
        let calc = derive(&m).unwrap();
        let example = calc.example(m.coverage.as_ref().unwrap()).unwrap();
        assert!(example.example_result.contains("count = A >> B"));
        assert!(example.example_result.contains("至多为 A 的一半"));
        assert!(measurement_claim(&example.example_result).is_none());
        assert!(example.example_reason.contains("cfg->order[index]"));
        for text in [
            "读取的是编译期常量表 table",
            "count=10",
            "count 为 0 或更多，后续执行时再观察",
            "order[index] 为 1",
            "capacity 默认值为 20",
            "count 的默认配置下结果是 10",
            "默认配置下，order 至少为 1，结果是 10",
            "默认配置下结果是 10，order 至少为 1",
        ] {
            assert!(numeric_conflict(&m, None, text).is_some(), "{text}");
        }
        for text in [
            "不是编译期常量表 table",
            "编译期常量表 unrelated",
            "假设 count=10",
            "当 count 为 10 时",
            "count 为 0 或补货不足时仍可能未命中",
            "如果 order[index] 等于 2，结果会怎样？",
            "例如 order[index] 为 1",
            "count = A >> B",
            "discount=10",
            "第 43 行的 count",
            "为避免把默认值当成必然，材料给出两条边界：其一，B 的有依据下界是 B 至少为 1——order[i] 在初始化时写入。",
            "不能从默认值推导 count 的实际读数，只知道它至多为 10",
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
        let note = derived_note(&m, 46).unwrap();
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
