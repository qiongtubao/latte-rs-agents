//! Exact call quotations may refer to a line outside the displayed excerpt.
//! Keep only unique, complete calls in the pinned enclosing function.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Site {
    call: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assigned_to: Option<String>,
    end: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    address: Option<Address>,
}

// Bind only the visible declaration of each local. A bare address proves
// neither that the callee writes through it nor which value it writes.
#[derive(Debug, Serialize, Deserialize)]
struct Address {
    flag: String,
    position: usize,
}

fn local<'a>(raw: &str, mut stmt: Node<'a>, name: &str) -> Option<Node<'a>> {
    loop {
        let block = stmt.parent()?;
        if block.kind() != "compound_statement" {
            return None;
        }
        let mut prev = stmt.prev_named_sibling();
        while let Some(node) = prev {
            prev = node.prev_named_sibling();
            if node.kind() != "declaration"
                || !crate::learn_cite::contains_word(&raw[node.byte_range()], name)
            {
                continue;
            }
            // A complex declaration mentioning this name is ambiguous.
            let decl = node.child_by_field_name("declarator")?;
            if !matches!(decl.kind(), "identifier" | "pointer_declarator") {
                return None;
            }
            return Some(node);
        }
        let parent = block.parent()?;
        if parent.kind() != "if_statement" {
            return None;
        }
        stmt = parent;
    }
}

fn address(raw: &str, call: Node<'_>, result: &str) -> Option<Address> {
    let stmt = call.parent()?.parent()?;
    if stmt.kind() != "expression_statement"
        || argument_paths::pointer_name(local(raw, stmt, result)?, raw).as_deref() != Some(result)
    {
        return None;
    }
    let args = argument_paths::children(call.child_by_field_name("arguments")?)?;
    let mut found = None;
    for (i, arg) in args.into_iter().enumerate() {
        if arg.kind() != "pointer_expression"
            || &raw[arg.child_by_field_name("operator")?.byte_range()] != "&"
        {
            continue;
        }
        let id = arg.child_by_field_name("argument")?;
        if id.kind() != "identifier" {
            continue;
        }
        let flag = &raw[id.byte_range()];
        let Some(decl) = local(raw, stmt, flag) else {
            continue;
        };
        let name = decl.child_by_field_name("declarator")?;
        if name.kind() != "identifier"
            || &raw[name.byte_range()] != flag
            || !matches!(
                &raw[decl.child_by_field_name("type")?.byte_range()],
                "bool" | "_Bool"
            )
        {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(Address {
            flag: flag.into(),
            position: i + 1,
        });
    }
    found
}

fn role_conflict(sites: &BTreeMap<usize, Site>, text: &str) -> Option<String> {
    if !text.contains("返回") || !sites.values().any(|s| s.address.is_some()) {
        return None;
    }
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，,：:]) *(?:第 *[0-9]+ *行 *)?([a-zA-Z_][a-zA-Z_0-9]*) *(?:的)?(?:直接)?返回(?:的|值是|值为|的是)? *",
            r"([a-zA-Z_][a-zA-Z_0-9]*)(?:$|[，,]| *为| *是| *等于)"
        )).unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        let plain = sentence.replace('`', "");
        for c in CLAIM.captures_iter(&plain) {
            for (line, site) in sites {
                let (Some(a), Some(result)) = (&site.address, &site.assigned_to) else {
                    continue;
                };
                if site.call.split_once('(')?.0 == &c[1] && a.flag == c[2] {
                    return Some(format!("第 {line} 行 {} 的返回值赋给指针变量 {result}。第 {} 个实参 &{} 传入布尔变量的地址，请区分返回值和参数。",&c[1],a.position,a.flag));
                }
            }
        }
    }
    None
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect()
}

pub(super) fn index(raw: &str, body: Node<'_>) -> BTreeMap<usize, Site> {
    let mut pending = vec![body];
    let mut sites = BTreeMap::new();
    let mut counts = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut repeated = std::collections::BTreeSet::new();
    let mut crowded = std::collections::BTreeSet::new();
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
        if node.kind() != "call_expression" {
            continue;
        }
        let Some(name) = node.child_by_field_name("function") else {
            continue;
        };
        if name.kind() != "identifier" {
            continue;
        }
        *counts.entry(&raw[name.byte_range()]).or_insert(0usize) += 1;
        let call = &raw[node.byte_range()];
        if call.len() > 200
            || !call
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_(),&* \n\t\r".contains(c))
        {
            continue;
        }
        let call = normalize(call);
        if !seen.insert(call.clone()) {
            repeated.insert(call.clone());
        }
        let Some(parent) = node.parent() else {
            continue;
        };
        let assigned_to = if parent.kind() == "assignment_expression" {
            let Some(left) = parent.child_by_field_name("left") else {
                continue;
            };
            if left.kind() != "identifier"
                || parent.child_by_field_name("right") != Some(node)
                || !parent
                    .child_by_field_name("operator")
                    .is_some_and(|op| &raw[op.byte_range()] == "=")
                || parent.start_position().row != node.start_position().row
            {
                continue;
            }
            Some(raw[left.byte_range()].to_owned())
        } else if matches!(parent.kind(), "expression_statement" | "return_statement") {
            None
        } else {
            continue;
        };
        let line = node.start_position().row + 1;
        if sites
            .insert(
                line,
                Site {
                    call,
                    address: assigned_to
                        .as_deref()
                        .and_then(|result| address(raw, node, result)),
                    assigned_to,
                    end: node.end_position().row + 1,
                },
            )
            .is_some()
        {
            crowded.insert(line);
        }
    }
    sites.retain(|line, site| !crowded.contains(line) && !repeated.contains(&site.call));
    for site in sites.values_mut() {
        if site
            .call
            .split_once('(')
            .is_none_or(|(name, _)| counts.get(name) != Some(&1))
        {
            site.address = None;
        }
    }
    sites
}

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    let guide = m.calculation_steps.first()?;
    let scope = guide.definition.as_ref()?;
    if guide.function != m.symbol || scope.sites.is_empty() {
        return None;
    }
    if let Some(reason) = role_conflict(&scope.sites, text) {
        return Some(reason);
    }
    if !text.contains("行") {
        return None;
    }
    // A verified output address already requires a unique callee in the
    // enclosing function. Only use that evidence for bare result claims.
    static RESULT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，,：:；;]) *第 *([0-9]+) *行 *`?([a-zA-Z_][a-zA-Z_0-9]*)`? *",
            r"返回(?:空|NULL|非空|true|false|[0-9])(?:$|[，,；; ])"
        ))
        .unwrap()
    });
    static QUOTE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，,：:；;]) *第 *([0-9]+) *行 *(?:调用 *)?\x60?",
            r"(?:([a-zA-Z_][a-zA-Z_0-9]*) *= *)?",
            r"([a-zA-Z_][a-zA-Z_0-9]* *\()"
        ))
        .unwrap()
    });
    let overlaps = |line| article_contract::locations::overlaps_other_file(m, line);
    for sentence in text.split(['。', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        for c in RESULT.captures_iter(sentence) {
            let Ok(line) = c[1].parse::<usize>() else {
                continue;
            };
            if !(scope.start..=scope.end).contains(&line) || overlaps(line) {
                continue;
            }
            if let Some((&start, site)) = scope.sites.iter().find(|(_, site)| {
                site.address.is_some()
                    && site
                        .call
                        .split_once('(')
                        .is_some_and(|(name, _)| name == &c[2])
            }) {
                if !(start..=site.end).contains(&line) && !overlaps(start) {
                    return Some(format!(
                        "{} 的 {} 中，{} 从第 {start} 行开始，请核对第 {line} 行的引用。",
                        m.source_path, m.symbol, site.call
                    ));
                }
            }
        }
        for c in QUOTE.captures_iter(sentence) {
            let Ok(line) = c[1].parse::<usize>() else {
                continue;
            };
            if !(scope.start..=scope.end).contains(&line) || overlaps(line) {
                continue;
            }
            // The AST supplies the closing parenthesis, including nested
            // calls. A prefix ending at an inner argument is insufficient.
            let quoted: String = sentence[c.get(3)?.start()..]
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .take(200)
                .collect();
            let Some((&start, site)) = scope
                .sites
                .iter()
                .find(|(_, s)| quoted.starts_with(&s.call))
            else {
                continue;
            };
            if (start..=site.end).contains(&line)
                || overlaps(start)
                || c.get(2)
                    .is_some_and(|lhs| Some(lhs.as_str()) != site.assigned_to.as_deref())
            {
                continue;
            }
            return Some(format!(
                "{} 的 {} 中，{} 从第 {start} 行开始，请核对第 {line} 行的引用。",
                m.source_path, m.symbol, site.call
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW: &str = "int choose(int n) {
 int value;
 value = load(n, &n);
 if (!value) {
  return 0;
 }
 return value;
}";
    fn material(raw: &str) -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.symbol = "choose".into();
        m.start_line = 4;
        m.code = raw.lines().skip(3).take(3).map(str::to_owned).collect();
        let src = Source {
            symbol: m.symbol.clone(),
            path: "a.c".into(),
            start: 4,
            end: 6,
            definition: Some(Definition { start: 1, end: 8 }),
        };
        include(raw, &src, &mut m);
        decode(&compact(&m).unwrap()).unwrap()
    }
    #[test]
    fn caller_result_and_flag_are_distinct_before_the_excerpt() {
        let raw = RAW
            .replace("int value;", "void *value; bool ready;")
            .replace("load(n, &n)", "load(n, &ready)");
        let m = material(&raw);
        let wrong_line = "检查结果：第 4 行 load 返回空，读取失败。";
        assert!(article_contract::prose_error(&m, wrong_line)
            .unwrap()
            .contains("第 3 行"));
        assert!(conflict(&m, "第 3 行 load 返回空。").is_none());
        assert!(conflict(&m, "第 4 行判断 load 返回空。").is_none());
        assert!(conflict(&m, "第 4 行 load 返回空吗？").is_none());
        let repeated = material(&raw.replace("return value;", "return load(n, &ready);"));
        assert!(conflict(&repeated, wrong_line).is_none());
        let bad = "前置步骤：load 返回的 ready 为 false 说明没有取到数据。";
        for text in [bad, "load 的返回值是 ready。", "load 返回 ready。"] {
            let why = article_contract::prose_error(&m, text).unwrap_or_else(|| panic!("{text}"));
            assert!(why.contains("第 2 个实参") && why.contains("value"));
            assert!(article_contract::locations::conflict(&m, text).is_some());
        }
        let good = "load 的返回值是 value。";
        for text in [
            good,
            "load 返回后 ready 为 false。",
            "load 返回的 ready 为 false 吗？",
            "不要说 load 返回 ready。",
            "other 返回 ready。",
            "load 返回的 ready_count 为零。",
        ] {
            assert!(conflict(&m, text).is_none(), "{text}");
        }
        let draft = format!("读取参数。{bad}检查结果。");
        let edit = sentence::Edit::locate(&m, &draft, None).unwrap();
        assert_eq!(
            edit.apply(&draft, good).unwrap(),
            format!("读取参数。{good}检查结果。")
        );
        for other in [
            raw.replace("bool ready;", "bool *ready;"),
            raw.replace("void *value;", "int value;"),
            raw.replace("return value;", "return load(1, &ready);"),
            raw.replace("value = load", "if(n){ int ready; value = load")
                .replace("&ready);", "&ready); }"),
        ] {
            assert!(conflict(&material(&other), bad).is_none(), "{other}");
        }
    }

    #[test]
    fn assignment_before_excerpt_is_checked_after_replay() {
        let mut m = material(RAW);
        let bad = "前置步骤：第 2 行 value = load(n, &n); 取得输入。";
        for text in [bad, "第 6 行调用 load(n,&n)。"] {
            assert!(article_contract::prose_error(&m, text)
                .unwrap()
                .contains("第 3 行"));
            assert!(article_contract::locations::conflict(&m, text).is_some());
        }
        let good = "第 3 行 value = load(n, &n); 取得输入。";
        let draft = format!("读取参数。{bad}检查结果。");
        let edit = sentence::Edit::locate(&m, &draft, None).unwrap();
        assert_eq!(
            edit.apply(&draft, good).unwrap(),
            format!("读取参数。{good}检查结果。")
        );
        for text in [
            good,
            "第2行 other = load(n, &n);",
            "第2行 load(n,&x)",
            "第9行 load(n,&n)",
            "第2行 load(n,&n) 吗？",
            "“第2行 load(n,&n)”",
        ] {
            assert!(conflict(&m, text).is_none(), "{text}");
        }
        let nested = material(&RAW.replace("load(n, &n)", "load(index(n), &n)"));
        assert!(conflict(&nested, "第 2 行 value = load(index(n), &n);").is_some());
        assert!(conflict(&nested, "第 2 行 value = load(index(n), &x);").is_none());
        assert!(conflict(&nested, "第 2 行 value = load(index(n)").is_none());
        let duplicate = material(&RAW.replace("return value;", "return load(n, &n);"));
        assert!(conflict(&duplicate, bad).is_none());
        m.supporting_evidence.push(
            serde_json::from_value(json!({
                "source":{"path":"other.c","symbol":"other","start":2,"end":2},
                "code":["value = load(n,&n);"]
            }))
            .unwrap(),
        );
        assert!(conflict(&m, bad).is_none());
    }
}
