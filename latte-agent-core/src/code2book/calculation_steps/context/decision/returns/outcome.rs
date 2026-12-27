//! Shared evidence for call completion, flag writes and caller-side decisions.
use super::*;

// These are alternative lexical exits. Both return control to the caller;
// neither establishes which path a particular invocation took.
pub(super) struct ReturnedOutput<'a> {
    decision: &'a Decision,
    writer: &'a Hop,
    true_exit: &'a FlagExit,
    order: Option<OutputPath<'a>>,
}

impl<'a> ReturnedOutput<'a> {
    pub(super) fn derive(d: &'a Decision) -> Option<Self> {
        let chain = &d.assignment.as_ref()?.null_exit;
        if chain.first()?.symbol != d.callee {
            return None;
        }
        let writer = chain.last()?;
        let true_exit = writer.other_exits.iter().find(|exit| exit.value)?;
        let order = match chain.as_slice() {
            [first, next, ..] => first.prior_call.as_ref().map(|earlier| OutputPath {
                first,
                earlier,
                next,
            }),
            _ => None,
        };
        Some(Self {
            decision: d,
            writer,
            true_exit,
            order,
        })
    }

    fn distinction(&self) -> String {
        let d = self.decision;
        format!(
            "{} 正常返回时，{} 既可能为 true，也可能为 false。第 {} 行检查的是写回的标志值。",
            d.callee, d.flag, d.guard_line
        )
    }

    // Only reject direct claims about the named call. A qualified outcome,
    // a different function, or a description of a single run is not proof
    // that the writer is inferring an outcome from completion alone.
    pub(super) fn completion_conflict(&self, m: &Material, plain: &str) -> Option<String> {
        let rest = plain.strip_prefix(&self.decision.callee)?;
        let rest = rest.strip_prefix("()").unwrap_or(rest);
        let claim = ["正常返回", "调用完成", "返回"]
            .into_iter()
            .find_map(|s| rest.strip_prefix(s))?;
        let result = ["就说明", "就表示", "就意味着", "即可判定", "就能确定"]
            .into_iter()
            .find_map(|s| claim.strip_prefix(s))?;
        let fixed = result
            .strip_prefix(&self.decision.flag)
            .is_some_and(|tail| {
                matches!(tail, "为true" | "为false" | "一定为true" | "一定为false")
            });
        if !fixed {
            let op = self.operation(m)?;
            if !matches!(
                result.strip_prefix(op),
                Some("成功" | "失败" | "已成功" | "已失败")
            ) {
                return None;
            }
        }
        Some(format!(
            "{} {} 第 {} 行写入 true，第 {} 行写入 false。",
            self.distinction(),
            self.writer.path,
            self.true_exit.line,
            self.writer.line
        ))
    }
}

pub(in crate::code2book) fn verified_output<'a>(
    m: &'a Material,
    callee: &str,
    line: usize,
) -> Option<&'a str> {
    let d = ReturnedOutput::derive(selected(m)?)?.decision;
    (d.callee == callee && d.call_line == line).then_some(d.flag.as_str())
}

// A forwarded address is not proof of what operation succeeded. Describe
// only the observed pairs and avoid assigning business meaning to the flag.
pub(in crate::code2book) fn output_term(m: &Material) -> Option<(String, String)> {
    let ReturnedOutput {
        decision: d,
        writer: last,
        ..
    } = ReturnedOutput::derive(selected(m)?)?;
    // Group only identical write/return pairs. Multiple exits may store
    // the same flag but return different values.
    let mut groups = BTreeMap::<(bool, &str), BTreeSet<usize>>::new();
    for exit in &last.other_exits {
        groups
            .entry((exit.value, &exit.result))
            .or_default()
            .insert(exit.line);
    }
    groups.entry((false, "NULL")).or_default().insert(last.line);
    let writes = groups
        .into_iter()
        .map(|((flag, result), lines)| {
            let rows = lines
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join("、");
            format!("第 {rows} 行写入 {flag} 后返回 {result}")
        })
        .collect::<Vec<_>>()
        .join("，");
    let meaning = format!(
        "布尔输出变量。{} 接收它的地址。沿已追踪的返回路径，{} 通过 *{} 写回结果。{writes}。",
        d.callee, last.symbol, last.parameter
    );
    Some((d.flag.clone(), meaning))
}

// Keep the directly observed operation distinct from the caller's higher-
// level goal. The earlier call shares an operand, but not the output pointer.
struct OutputPath<'a> {
    first: &'a Hop,
    earlier: &'a PriorCall,
    next: &'a Hop,
}

pub(in crate::code2book) struct OrderedTerm<'a> {
    pub(in crate::code2book) name: &'a str,
    pub(in crate::code2book) meaning: String,
    pub(in crate::code2book) calls: [&'a str; 2],
}

pub(in crate::code2book) fn ordered_term(m: &Material) -> Option<OrderedTerm<'_>> {
    let output = ReturnedOutput::derive(selected(m)?)?;
    let decision = output.decision;
    let OutputPath {
        first,
        earlier,
        next,
    } = output.order?;
    let meaning = format!(
        "在 {} 的这条返回路径上，第 {} 行先调用 {}，末尾实参是 {}，第 {} 行再调用 {}。两次调用都传入 {}。后一次调用的返回值原样返回给调用方，输出标志通过指针 {} 写回。",
        first.path, earlier.line, earlier.symbol, earlier.last_arg, first.line,
        next.symbol, earlier.shared, first.parameter
    );
    Some(OrderedTerm {
        name: &decision.callee,
        meaning,
        calls: [&earlier.symbol, &next.symbol],
    })
}

// The question supplies only the label. Require the observation plan to
// identify the same operation and failure exit, and the pinned chain to
// prove the actual flag write. Never derive a cause from that label.
impl ReturnedOutput<'_> {
    fn operation<'a>(&self, m: &'a Material) -> Option<&'a str> {
        let d = self.decision;
        let (subject, operation) = m
            .question
            .trim_end_matches(['？', '?'])
            .strip_suffix("是否成功")?
            .rsplit_once("判断")?;
        let operation = operation.trim();
        let observe = &m.coverage.as_ref()?.observe;
        if d.returned != "NULL"
            || d.predicate.return_when()
            || !subject.trim_end().ends_with(&d.flag)
            || !crate::learn_cite::contains_word(subject, &d.flag)
            || d.assignment.as_ref()?.null_exit.iter().any(|hop| {
                hop.other_exits
                    .iter()
                    .any(|exit| !exit.value && exit.result != "NULL")
            })
            || !crate::learn_cite::contains_word(subject, &d.callee)
            || !(2..=12).contains(&operation.chars().count())
            || !operation
                .chars()
                .all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
            || !observe.contains(operation)
            || !observe.contains("失败")
            || !crate::learn_cite::contains_word(observe, "NULL")
        {
            return None;
        }
        Some(operation)
    }
}

type OperationTerms = ((String, String), BTreeMap<String, String>);

pub(in crate::code2book) fn operation_terms(m: &Material) -> Option<OperationTerms> {
    let output = ReturnedOutput::derive(selected(m)?)?;
    let operation = output.operation(m)?;
    let d = output.decision;
    let path = output.order?;
    let meaning = format!(
        "本节按 {} 返回后的 {} 判断。沿这条路径，{} 之后的 {} 返回 NULL，{} 为 false，调用方在第 {} 行返回 NULL。仅凭这个标志无法确定失败原因。",
        d.callee, d.flag, path.earlier.symbol, path.next.symbol, d.flag, d.return_line
    );
    let mut terms = BTreeMap::new();
    // Do not infer aliases from a topic alone. Only a full callee or an
    // exact trailing component independently present in the flag qualifies.
    let definition = format!(
        "在 {} 中，先调用 {}，再调用 {}。{} 反映后一次调用的结果。仅凭它无法判断前一次调用完成了多少工作。",
        d.callee, path.earlier.symbol, path.next.symbol, d.flag
    );
    terms.insert(format!("{operation}（{}）", d.callee), definition.clone());
    if let Some((_, suffix)) = d.callee.rsplit_once('_') {
        if suffix.len() >= 4
            && suffix.bytes().all(|c| c.is_ascii_alphabetic())
            && d.flag.split('_').any(|part| part == suffix)
        {
            terms.insert(format!("{operation}（{suffix} 路径）"), definition);
        }
    }
    Some(((format!("{operation}失败"), meaning), terms))
}

// Apply only to newly authored text. A scoped patch may replace a complete
// paragraph, so rebuilding the qualification must be idempotent.
pub(in crate::code2book) fn qualify_output(m: &Material, field: &str, text: &mut String) {
    if text.trim().is_empty() || !matches!(field, "explanation" | "recap" | "example_reason") {
        return;
    }
    let Some(output) = selected(m).and_then(ReturnedOutput::derive) else {
        return;
    };
    let d = output.decision;
    let flag = &d.flag;
    if field != "example_reason"
        && (!(text.contains("成功") || text.contains("失败"))
            || !crate::learn_cite::contains_word(text, flag))
    {
        return;
    }
    let distinction = output.distinction();
    let Some(path) = output.order else {
        if field == "explanation" && !text.contains(&distinction) {
            text.insert_str(0, &distinction);
        }
        return;
    };
    let before = &path.earlier.symbol;
    let after = &path.next.symbol;
    match field {
        "explanation" => {
            if text.contains(&distinction) {
                return;
            }
            let context = format!("在 {} 的这条返回路径上，", d.callee);
            // Upgrade only our exact former introduction on a scoped edit.
            let old = format!("{before} 执行后，{after} 才接收输出指针。用 {flag} 判断成功或失败时，判断的是后一次调用的结果。仅凭这个标志无法单独确认 {before} 是否成功。");
            let previous = text.strip_prefix(&context).unwrap_or(text);
            let end = if previous.starts_with(&old) {
                text.len() - previous.len() + old.len()
            } else {
                0
            };
            text.replace_range(..end,&format!("{distinction}{context}先调用 {before}，再把输出指针传给 {after}。仅凭 {flag} 无法单独判断 {before} 是否成功。"));
        }
        "recap" => {
            let scope = format!("这里的成功或失败以 {before} 之后那次 {after} 的结果为准。仅凭 {flag} 不能判定 {before} 失败。");
            let body = text.strip_suffix(&scope).unwrap_or(text);
            // Keep a writer's own equivalent explanation. Only remove the
            // exact generated suffix, never a partial or user-edited sentence.
            if body.split('。').any(|sentence| {
                sentence.contains("仅凭")
                    && sentence.contains("写回")
                    && crate::learn_cite::contains_word(sentence, before)
                    && crate::learn_cite::contains_word(sentence, after)
                    && (sentence.contains("不能") || sentence.contains("无法"))
            }) {
                text.truncate(body.len());
            } else if !text.contains(&scope) {
                if !text.ends_with(['。', '！', '？', '.', '!', '?']) {
                    text.push('。');
                }
                text.push_str(&scope);
            }
        }
        _ => {
            let order = format!("沿这条路径，先执行 {before}，再执行 {after}。");
            let old = format!("{order}记录 {flag} 时，观察的是后一次调用写回的值。");
            if !text.contains(&distinction) {
                let end = if text.starts_with(&old) { old.len() } else { 0 };
                text.replace_range(..end, &format!("{order}{distinction}"));
            }
        }
    }
}

impl ReturnedOutput<'_> {
    pub(super) fn wrong_origin(&self, clause: &str) -> Option<String> {
        let OutputPath {
            first,
            next,
            earlier,
        } = self.order.as_ref()?;
        let d = self.decision;
        let name = &earlier.symbol;
        let flag = &d.flag;
        if !clause.contains(name) || !clause.contains(flag) {
            return None;
        }
        if ["表示", "反映", "直接反映", "记录"]
            .iter()
            .any(|verb| clause == format!("{flag}{verb}{name}是否成功"))
            || ["直接写回", "写回", "直接设置"]
                .iter()
                .any(|verb| clause == format!("{name}{verb}{flag}"))
            || clause == format!("{flag}由{name}写回")
        {
            return Some(format!("{} 第 {} 行调用的 {} 没有接收输出指针 {}。第 {} 行把它传给 {}，请将 {} 的直接来源与前一步区分开。",first.path,earlier.line,name,first.parameter,first.line,next.symbol,flag));
        }
        None
    }
}
