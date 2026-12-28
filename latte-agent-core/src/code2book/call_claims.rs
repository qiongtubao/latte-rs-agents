//! Check only explicit statements about a declaration or a known prediction.
//! A call is free to pass expressions in any order.
use super::*;
use std::sync::LazyLock;

pub(super) fn parameters(symbol: &str, declaration: &str) -> Option<Vec<String>> {
    let source = format!("{declaration} {{}}");
    let tree = return_facts::parse_c(&source)?;
    let owner = return_facts::definition(&tree, &source, symbol)?;
    let mut names = Vec::new();
    for p in argument_paths::parameters(owner)? {
        let id = p.child_by_field_name("declarator")?;
        if id.kind() != "identifier" {
            return None;
        }
        let name = &source[id.byte_range()];
        if names.iter().any(|known| known == name) {
            return None;
        }
        names.push(name.to_owned());
    }
    (names.len() >= 2).then_some(names)
}

fn declared_order<'a>(m: &'a Material, name: &str) -> Option<Vec<&'a str>> {
    if let Some(names) = m
        .boundary_cases
        .as_ref()
        .and_then(|c| c.declared_order(name))
    {
        return Some(names);
    }
    let rows = m.prerequisite_calls.as_deref()?.as_array()?;
    let mut matches = rows.iter().filter(|row| row["source"]["symbol"] == name);
    let first = matches.next()?;
    let signature = &first["caller_signature"];
    if matches.any(|row| {
        row["source"]["path"] != first["source"]["path"] || row["caller_signature"] != *signature
    }) {
        return None;
    }
    signature["parameters"]
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect()
}

// Keep quoted examples (including nested titles and multi-sentence quotes)
// out of both signature checks and call-direction checks. The patterns here
// only match code names, arguments and connective words, never delimiters.
pub(super) fn assertions<'a>(
    text: &'a str,
    pattern: &'a regex::Regex,
) -> impl Iterator<Item = (&'a str, regex::Captures<'a>, &'a str)> {
    let mut closing = Vec::new();
    let mut checked = 0;
    pattern.captures_iter(text).filter_map(move |hit| {
        let span = hit.get(0)?;
        for ch in text[checked..span.start()].chars() {
            if closing.last() == Some(&ch) {
                closing.pop();
            } else {
                match ch {
                    '“' => closing.push('”'),
                    '「' => closing.push('」'),
                    '《' => closing.push('》'),
                    '"' | '`' => closing.push(ch),
                    _ => {}
                }
            }
        }
        checked = span.end();
        if !closing.is_empty() {
            return None;
        }
        let stops = ['。', '！', '？', '?', '；', '\n'];
        let before = text[..span.start()].rsplit(stops).next()?.trim_end();
        let after = text[span.end()..]
            .split_inclusive(stops)
            .next()
            .unwrap_or("")
            .trim_start();
        if before.ends_with(['.', ':', '>', '!', '#']) || after.ends_with(['？', '?']) {
            return None;
        }
        Some((before, hit, after))
    })
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains('(') || (m.prerequisite_calls.is_none() && m.boundary_cases.is_none()) {
        return None;
    }
    static CALL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"([A-Za-z_][A-Za-z_0-9]*)[ \t]*\(([A-Za-z_0-9, \t-]{1,256})\)").unwrap()
    });
    static RESULT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^\s*(?:应当|应该|将|会|应)?(?:返回值(?:为|是)|返回)\s*(true|false|[01])\s*(?:$|[，,。；！])").unwrap()
    });
    for (prefix, hit, after) in assertions(text, &CALL) {
        let context = prefix.rsplit(['，', ',', '：']).next()?.trim();
        let name = &hit[1];
        let args = hit[2].split(',').map(str::trim).collect::<Vec<_>>();
        if let Some(result) = RESULT.captures(after) {
            if matches!(
                context,
                "" | "调用"
                    | "调用函数"
                    | "例如"
                    | "例如调用"
                    | "而"
                    | "因此"
                    | "所以"
                    | "此时"
                    | "对照"
                    | "对照调用"
            ) {
                if let Some(reason) = m
                    .boundary_cases
                    .as_ref()
                    .and_then(|c| c.result_conflict(name, &args, &result[1]))
                {
                    return Some(reason);
                }
            }
        }
        if !(matches!(
            context,
            "函数签名为" | "函数签名是" | "函数定义为" | "函数定义是" | "形参顺序为"
        ) || (matches!(context, "" | "从" | "在" | "函数" | "进入" | "先看")
            && ["里", "中", "的函数体", "的定义", "的形参"]
                .iter()
                .any(|p| after.starts_with(p))))
        {
            continue;
        }
        let Some(expected) = declared_order(m, name) else {
            continue;
        };
        if expected != args
            && expected.len() == args.len()
            && expected.iter().all(|arg| args.contains(arg))
        {
            return Some(format!("固定源码中 {name} 的形参顺序为 {name}({})，请区分调用方的函数定义与传给下游的实参。",expected.join(", ")));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let declaration = "int dispatch(int limit, int amount)";
        let names = parameters("dispatch", declaration).unwrap();
        m.prerequisite_calls = Some(Box::new(
            json!([{"source":{"path":"entry.c","symbol":"dispatch"},
            "caller_signature":{"declaration":declaration,"parameters":names}}]),
        ));
        m.boundary_cases = Some(
            serde_json::from_value(json!({
                "symbol":"accept","line":42,"parameters":["amount","limit"],
                "predictions":[{"arguments":[1,1],"expected":1},{"arguments":[2,1],"expected":0}]
            }))
            .unwrap(),
        );
        m
    }

    #[test]
    fn only_a_definition_claim_binds_the_callers_parameter_order() {
        let mut m = fixture();
        for bad in [
            "从 dispatch(amount, limit) 里那行判断出发，回看「入口篇」。",
            "调用方：dispatch(amount,limit) 中的表达式",
            "函数签名为 dispatch(amount, limit)。",
        ] {
            assert!(conflict(&m, bad)
                .unwrap()
                .contains("dispatch(limit, amount)"));
        }
        for ok in [
            "调用 dispatch(amount, limit) 传递实参。",
            "调用 accept(limit, amount) 作为对照。",
            "在 dispatch(limit, amount) 中调用 accept(amount, limit)。",
            "假设 dispatch(amount, limit) 里会执行判断。",
            "从 dispatch(8, 9) 中得到什么？",
            "函数签名不是 dispatch(amount,limit)。",
            "从 obj.dispatch(amount,limit) 中读取",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
        assert!(conflict(&m, "函数签名为 accept(limit, amount)。")
            .unwrap()
            .contains("accept(amount, limit)"));
        m.prerequisite_calls
            .as_mut()
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(json!({"source":{"symbol":"dispatch","path":"other.c"}}));
        assert!(conflict(&m, "函数签名为 dispatch(amount,limit)").is_none());
        assert!(parameters("dispatch", "int dispatch(int, int)").is_none());
        assert!(parameters("dispatch", "int other(int x, int y)").is_none());
    }

    #[test]
    fn literal_return_checks_are_local_and_skip_questions_and_unproven_calls() {
        let m = fixture();
        for bad in [
            "调用 accept(2, 1) 应返回 1。",
            "accept(1,1) 返回 1，而 accept(2,1) 返回值为 1。",
        ] {
            let mut failed = article_repair::Failure::default();
            check_paragraph("explanation", bad, &m, &mut failed);
            assert!(failed.only_field("explanation"));
            assert!(conflict(&m, bad).unwrap().contains("应返回 0"));
        }
        assert!(article_contract::note_error(&m, 42, "accept(2,1) 返回 1。")
            .unwrap()
            .contains("应返回 0"));
        for ok in [
            "accept(2,1) 返回 0。",
            "accept(2,1) 返回 1？",
            "假设 accept(2,1) 返回 1。",
            "不是 accept(2,1) 返回 1。",
            "accept(2,1) 返回 10。",
            "accept(2,1) 返回 1 + x",
            "accept(1,2) 返回 1。",
            "obj.accept(2,1) 返回 1。",
            "“accept(2,1) 返回 1”是错误的。",
            "“看《比较》。accept(2,1) 返回 1。”是错误的。",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
    }
}
