//! Check the position of a return, independently of its runtime value.
use super::*;
use std::sync::LazyLock;

pub(super) fn conflict(m: &Material, text: &str) -> Option<String> {
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"第[ \t]*([1-9][0-9]{0,8})[ \t]*行[ \t]*(?:直接|执行)?[ \t]*`?(?:return\b|返回[ \t]*`?(?:[-+]?\d|true\b|false\b))").unwrap()
    });
    text.split(['。', '；', ';', '\n'])
        .filter(|sentence| {
            !sentence.contains(['？', '?', '“', '”', '「', '」'])
                && !planning::EXPERIMENT_FILE.is_match(sentence)
        })
        .find_map(|sentence| {
            CLAIM.captures_iter(sentence).find_map(|hit| {
                let prefix = sentence[..hit.get(0)?.start()].trim_end();
                if ["不是", "并非", "不能", "不在", "不会", "误写为"]
                    .iter()
                    .any(|s| prefix.ends_with(s))
                {
                    return None;
                }
                misplaced(m, hit[1].parse().ok()?)
            })
        })
}

fn misplaced(m: &Material, line: usize) -> Option<String> {
    let mut windows = std::iter::once((&m.source_path, &m.symbol, m.start_line, &m.code))
        .chain(
            m.supporting_evidence
                .iter()
                .map(|e| (&e.source.path, &e.source.symbol, e.source.start, &e.code)),
        )
        .filter(|(_, _, start, code)| line >= *start && line - *start < code.len());
    let (path, name, start, code) = windows.next()?;
    let row = line - start;
    if windows.next().is_some()
        || row == 0
        || row + 1 != code.len()
        || code[row].trim() != "}"
        || m.callee_locals
            .iter()
            .any(|s| s.path != *path && s.start <= line && line - 1 <= s.end)
    {
        return None;
    }
    // Require a complete definition with a direct terminal return. A nested
    // branch, implicit result or a truncated excerpt cannot prove the site.
    let raw = code.join("\n");
    let lang = graph_language(path).ok()?;
    let sites = symbols::index(lang, &raw).ok()?;
    let mut defs = sites.iter().filter(|s| {
        s.kind == Kind::Definition && s.name == *name && s.start == 1 && s.end == code.len()
    });
    let site = defs.next()?;
    if defs.next().is_some() {
        return None;
    }
    let tree = symbols::parser_for(lang).ok()?.parse(&raw, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    let body = site.syntax_node(&tree)?.child_by_field_name("body")?;
    let mut last = body.named_child(body.named_child_count().checked_sub(1)? as _)?;
    if last.kind() == "statement_list" {
        last = last.named_child(last.named_child_count().checked_sub(1)? as _)?;
    }
    if last.kind() == "expression_statement" && lang == "rust" {
        last = last.named_child(0)?;
    }
    if !matches!(last.kind(), "return_statement" | "return_expression")
        || last.start_position().row != row - 1
        || last.end_position().row != row - 1
    {
        return None;
    }
    Some(format!(
        "{path} 的 {name} 第 {line} 行只有右花括号，前一条返回语句在第 {} 行（{}）。请核对引用位置。",
        line - 1,
        code[row - 1].trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn return_position_in_supporting_or_primary_definition() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 30;
        m.supporting_evidence = vec![serde_json::from_value(json!({
            "source":{"path":"lib.c","symbol":"diff","start":10,"end":15},
            "code":["int diff(int a,int b) {"," if(a<b) {","  return -1;"," }"," return a-b;","}"]
        })).unwrap()];
        for bad in [
            "而是第 15 行返回 12-4=8。",
            "diff 于是在第 15 行返回 12-4=8。",
            "第15行 return a-b;",
        ] {
            assert!(
                super::super::conflict(&m, bad)
                    .unwrap()
                    .contains("第 14 行")
            );
        }
        for ok in [
            "第 14 行返回 12-4=8。",
            "第15行返回调用者。",
            "第15行返回 8？",
            "并非第15行返回 8",
            "第 13 行返回 -1",
            "第14-15行返回 8",
        ] {
            assert!(conflict(&m, ok).is_none(), "{ok}");
        }
        let e = &m.supporting_evidence[0];
        m.source_path = "other.c".into();
        m.symbol = e.source.symbol.clone();
        m.code = e.code.clone();
        m.start_line = 10;
        assert!(conflict(&m, "第15行返回 8").is_none());
        m.supporting_evidence.clear();
        assert!(conflict(&m, "第15行返回 8").is_some());
        m.code[1] = " if ( {".into();
        assert!(conflict(&m, "第15行返回 8").is_none());
    }

    #[test]
    fn terminal_returns_follow_each_grammar() {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.start_line = 50;
        m.symbol = "delta".into();
        m.supporting_evidence.clear();
        for (path, header, statement) in [
            ("lib.cpp", "int delta(int x) {", "return x - 1;"),
            ("lib.js", "function delta(x) {", "return x - 1;"),
            ("lib.ts", "function delta(x: number) {", "return x - 1;"),
            ("lib.go", "func delta(x int) int {", "return x - 1"),
            ("lib.rs", "fn delta(x: i32) -> i32 {", "return x - 1;"),
        ] {
            m.source_path = path.into();
            m.code = vec![header.into(), statement.into(), "}".into()];
            assert!(conflict(&m, "第52行返回 7").is_some(), "{path}");
            assert!(conflict(&m, "第51行返回 7").is_none(), "{path}");
        }
        m.code[1] = "x - 1".into();
        assert!(conflict(&m, "第52行返回 7").is_none());
    }
}
