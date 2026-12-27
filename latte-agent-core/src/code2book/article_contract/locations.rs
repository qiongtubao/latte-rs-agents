//! Bind explicit line claims to initialized locals in pinned C callees.
//! A later use is not a declaration. Never guess which of two overlapping
//! source ranges a bare line number refers to.
use super::*;
mod statements;

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::code2book) struct Locals {
    path: String,
    start: usize,
    end: usize,
    declarations: BTreeMap<String, usize>,
}

fn index(def: SupportingEvidence) -> Option<Locals> {
    let Source {
        path,
        symbol,
        start,
        end,
        ..
    } = def.source;
    if start == 0
        || end.checked_sub(start)?.checked_add(1)? != def.code.len()
        || graph_language(&path).ok()? != "c"
    {
        return None;
    }
    // Even an unparseable definition occupies its source range and can
    // make an otherwise unique bare line reference ambiguous.
    let declarations = declarations(&def.code, &symbol, start).unwrap_or_default();
    Some(Locals {
        path,
        start,
        end,
        declarations,
    })
}

fn declarations(code: &[String], symbol: &str, start: usize) -> Option<BTreeMap<String, usize>> {
    let raw = code.join("\n");
    let tree = return_facts::parse_c(&raw)?;
    let func = return_facts::definition(&tree, &raw, symbol)?;
    let mut declarations = BTreeMap::new();
    for stmt in argument_paths::children(func.child_by_field_name("body")?)? {
        if stmt.kind() != "declaration" {
            continue;
        }
        for init in argument_paths::children(stmt)?
            .into_iter()
            .filter(|n| n.kind() == "init_declarator")
        {
            let mut id = init.child_by_field_name("declarator")?;
            while id.kind() == "pointer_declarator" {
                id = id.child_by_field_name("declarator")?;
            }
            if id.kind() != "identifier" || stmt.start_position().row != id.start_position().row {
                continue;
            }
            let name = &raw[id.byte_range()];
            // Skip shadowing, earlier mentions and ambiguous redeclarations.
            if raw[..id.start_byte()]
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|s| s == name)
            {
                declarations.remove(name);
                continue;
            }
            declarations.insert(name.to_string(), start + id.start_position().row);
        }
    }
    Some(declarations)
}

pub(in crate::code2book) fn collect(calls: &[Value]) -> Vec<Locals> {
    let locals: Vec<_> = calls
        .iter()
        .filter_map(|call| index(serde_json::from_value(call.get("definition")?.clone()).ok()?))
        .collect();
    if locals.iter().any(|site| !site.declarations.is_empty()) {
        locals
    } else {
        Vec::new()
    }
}

pub(in crate::code2book) fn overlaps_other_file(m: &Material, line: usize) -> bool {
    m.callee_locals
        .iter()
        .any(|s| s.path != m.source_path && (s.start..=s.end).contains(&line))
        || m.supporting_evidence.iter().any(|e| {
            e.source.path != m.source_path
                && (e.source.start..=e.source.end).contains(&line)
        })
}

// A direct call quoted verbatim can be checked even when it occurs before
// the displayed excerpt. Require both rows in the same pinned window.
fn adjacent_call(m: &Material, text: &str) -> Option<String> {
    static CALL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:^|[，,:：]) *第 *([0-9]+) *行 *(?:调用 *)?([a-zA-Z_][a-zA-Z_0-9]*\([a-zA-Z_0-9 ,&*]*\))",
        )
        .unwrap()
    });
    if !text.contains('(') || graph_language(&m.source_path).ok()? != "c" {
        return None;
    }
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」']) {
            continue;
        }
        for c in CALL.captures_iter(sentence) {
            let Ok(line) = c[1].parse::<usize>() else {
                continue;
            };
            let call = &c[2];
            if overlaps_other_file(m, line) {
                continue;
            }
            let windows = std::iter::once((m.start_line, &m.code)).chain(
                m.supporting_evidence
                    .iter()
                    .filter(|e| e.source.path == m.source_path && e.source.symbol == m.symbol)
                    .map(|e| (e.source.start, &e.code)),
            );
            for (start, code) in windows {
                let Some(i) = line.checked_sub(start).filter(|&i| i < code.len()) else {
                    continue;
                };
                if code[i].contains(call.split_once('(')?.0) {
                    continue;
                }
                let mut hits = code.iter().enumerate().filter(|(_, row)| {
                    let Some((before, after)) = row.split_once(call) else {
                        return false;
                    };
                    let before = before.trim();
                    (before.is_empty() || before.ends_with('=') || before == "return")
                        && after.trim() == ";"
                });
                let Some((j, _)) = hits.next() else { continue };
                if hits.next().is_none() && i.abs_diff(j) == 1 {
                    return Some(format!(
                        "{} 中 {call} 位于第 {} 行，请核对第 {line} 行的引用。",
                        m.source_path,
                        start + j
                    ));
                }
            }
        }
    }
    None
}

pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    if let Some(reason) = m.run_root.conflict(text)
        .or_else(|| argument_paths::scope::signature_conflict(m, text))
        .or_else(|| call_claims::conflict(m, text))
        .or_else(|| argument_paths::scope::conflict(&m.reachable_functions, text))
        .or_else(|| claims::forwarded_argument(m, text))
        .or_else(|| claims::invocation(m, text))
        .or_else(|| return_facts::calls::conflict(m, text))
        .or_else(|| calculation_steps::context::path_conflict(m, text))
    {
        return Some(reason);
    }
    if !text.contains("行") {
        return None;
    }
    if let Some(reason) = shared_statements::conflict(m, text) {
        return Some(reason);
    }
    if let Some(reason) = statements::conflict(m, text).or_else(|| adjacent_call(m, text)) {
        return Some(reason);
    }
    if m.callee_locals.is_empty() {
        return None;
    }
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^第 *([0-9]+) *行 *(?:先|直接)?(?:读取|取出|获取|读|取|声明|定义|初始化) *`?([a-zA-Z_][a-zA-Z_0-9]*)`? *(?:$|[：:为的])").unwrap()
    });
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」']) {
            continue;
        }
        for clause in sentence.split(['，', ',']) {
            let Some(c) = CLAIM.captures(clause.trim()) else {
                continue;
            };
            let Ok(line) = c[1].parse::<usize>() else {
                continue;
            };
            if line
                .checked_sub(m.start_line)
                .is_some_and(|i| i < m.code.len())
                || m.supporting_evidence
                    .iter()
                    .any(|e| (e.source.start..=e.source.end).contains(&line))
            {
                continue;
            }
            let mut sites = m
                .callee_locals
                .iter()
                .filter(|s| (s.start..=s.end).contains(&line));
            let Some(site) = sites.next() else { continue };
            if sites.next().is_some() {
                continue;
            }
            let name = &c[2];
            let Some(&decl) = site.declarations.get(name) else {
                continue;
            };
            if line < decl {
                return Some(format!(
                    "{} 第 {decl} 行才声明局部变量 {name}，请核对第 {line} 行的归属。",
                    site.path
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_call_in_adjacent_supporting_row() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        m.supporting_evidence.push(
            serde_json::from_value(json!({
                "source":{"path":"a.c","symbol":"alloc","start":39,"end":41},
                "code":["int ok;"," ret = load(bin, &ok);"," assert(ok);"]
            }))
            .unwrap(),
        );
        assert!(
            conflict(&m, "从前一行看起：第 41 行 load(bin, &ok) 先取数据。")
                .unwrap()
                .contains("第 40 行")
        );
        for ok in [
            "第 40 行 load(bin, &ok)",
            "第 41 行 load(bin, &other)",
            "第 41 行 load(bin, &ok) 吗？",
            "第 42 行 load(bin, &ok)",
        ] {
            assert!(conflict(&m, ok).is_none());
        }
    }

    #[test]
    fn check_only_unambiguous_declarations_and_early_reads() {
        let vars = article_repair::tests::fixture();
        let mut m: Material = decode(&vars["material"]).unwrap();
        let call = json!({"definition":{"source":{"path":"other.c","symbol":"load","start":100,"end":104},
            "code":["int load(void) {"," int *head = data();"," int count = size();"," return count;","}"]}});
        m.callee_locals = collect(std::slice::from_ref(&call));
        let m: Material = decode(&compact(&m).unwrap()).unwrap();
        let bad = "看它的定义（other.c 第 100–104 行），第 101 行先取 count，若为 0 直接返回。";
        assert!(conflict(&m, bad).unwrap().contains("other.c 第 102 行"));
        assert!(note_error(&m, 42, bad).is_some());
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        draft.explanation = bad.into();
        assert!(check_submission(&draft, &m).is_err());
        for ok in [
            "第 101 行读取 head。",
            "第 102 行声明 count。",
            "第 103 行读 count。",
            "第 101 行读取 count 吗？",
            "不要写“第 101 行取 count”。",
            "第 101 行读取 count_total。",
            "第 101 至 102 行先取 count。",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
        let mut m = m;
        let mut other = call.clone();
        other["definition"]["source"]["path"] = json!("second.c");
        other["definition"]["code"][1] = json!("int # broken;");
        m.callee_locals = collect(&[call, other]);
        assert!(conflict(&m, bad).is_none());
    }
}
