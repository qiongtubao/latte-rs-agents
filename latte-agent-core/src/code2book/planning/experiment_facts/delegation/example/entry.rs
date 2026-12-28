//! Select a concrete input only when the approved prerequisite is a direct
//! return from the C entry point. The comparison evaluator still has to
//! prove the selected path and output independently.
use super::*;

pub(super) fn select(m: &Material, raw: &str) -> Option<(Vec<i64>, usize)> {
    let plan = m.coverage.as_ref()?;
    if m.experiment.is_some()
        || plan.stages != ["state"]
        || plan.expected.is_some()
        || plan.contrast.is_some()
        || [&m.title, &m.question, &plan.condition].iter().any(|text| {
            text.contains(['(', '=', '<', '>', '≤', '≥', '≠'])
                || text.bytes().any(|b| b.is_ascii_digit())
                || ["大于", "小于", "等于", "不超过", "至少", "至多"]
                    .iter()
                    .any(|word| text.contains(word))
        })
    {
        return None;
    }
    let [row] = m.prerequisite_calls.as_deref()?.as_array()?.as_slice() else {
        return None;
    };
    let source: Source = serde_json::from_value(row["source"].clone()).ok()?;
    if source.path != m.source_path || source.symbol != "main" || row["callee"] != m.symbol {
        return None;
    }
    let tree = return_facts::parse_c(raw)?;
    let sites = symbols::index("c", raw).ok()?;
    let owner = defining_site(&sites, &source)?;
    if sites
        .iter()
        .any(|s| matches!(s.kind, Kind::Macro(_)) && (s.name == "main" || s.name == m.symbol))
    {
        return None;
    }
    let main = owner.syntax_node(&tree)?;
    if main.parent()?.kind() != "translation_unit"
        || main.has_error()
        || &raw[main.child_by_field_name("type")?.byte_range()] != "int"
        || main.child_by_field_name("declarator")?.kind() != "function_declarator"
    {
        return None;
    }
    let params = main
        .child_by_field_name("declarator")?
        .child_by_field_name("parameters")?;
    if !matches!(
        raw[params.byte_range()].trim_matches(['(', ')']).trim(),
        "" | "void"
    ) {
        return None;
    }
    let statements = children(main.child_by_field_name("body")?)?;
    let [stmt] = statements.as_slice() else {
        return None;
    };
    if stmt.kind() != "return_statement" {
        return None;
    }
    let expressions = children(*stmt)?;
    let [expr] = expressions.as_slice() else {
        return None;
    };
    let call = plain(*expr)?;
    if call.kind() != "call_expression"
        || call.start_position().row + 1 != source.start
        || call.end_position().row + 1 != source.end
        || &raw[call.child_by_field_name("function")?.byte_range()] != m.symbol
    {
        return None;
    }
    let args = &raw[call.child_by_field_name("arguments")?.byte_range()];
    let values = article_contract::primary_call::arguments(args.strip_prefix('(')?)?;
    if !args.ends_with(')')
        || args.matches(')').count() != 1
        || !call_facts::compatible_example(m, &values)
    {
        return None;
    }
    Some((values, source.start))
}

// Old approvals contain free-form examples. Do not compare their wording to
// a new template. Check only unambiguous statements about the same call.
impl Prediction {
    pub(in crate::code2book) fn legacy_entry_conflict(&self, draft: &Draft) -> Option<String> {
        let line = self.entry_line?;
        let (symbol, tail) = self.call.split_once('(')?;
        let expected = article_contract::primary_call::arguments(tail)?;
        let mut calls = article_contract::primary_call::calls(symbol, &draft.example_input);
        if article_contract::primary_call::arguments(calls.next()?)? != expected
            || calls.next().is_some()
        {
            return None;
        }
        static CLAIM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?:([a-zA-Z_][a-zA-Z_0-9]*)\s*返回(?:值为|值是)?|退出码(?:是|为))\s*(-?[0-9]+)",
            )
            .unwrap()
        });
        for (before, hit, after) in call_claims::assertions(&draft.example_result, &CLAIM) {
            if hit
                .get(1)
                .is_some_and(|s| s.as_str() != symbol && s.as_str() != "main")
                || !(after.is_empty() || after.starts_with(['，', '。', '；', ',', ';', '！']))
                || ["假设", "如果", "若", "对照", "不是", "并非", "否则", "改为"]
                    .iter()
                    .any(|s| before.contains(s))
            {
                continue;
            }
            let claimed = hit[2].parse::<i32>().ok()?;
            // A platform can truncate the process exit status even when
            // main returns the full integer. Never infer that conversion.
            if hit.get(1).is_none() && !(0..=255).contains(&self.result) {
                continue;
            }
            if claimed != self.result {
                return Some(format!(
                    "第 {line} 行直接返回 {} 的结果，按第 {} 行应返回 {}",
                    self.call, self.return_line, self.result
                ));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RAW:&str="extern int fits(int,int);\nint route(int cap, int n) {\n if (!fits(n, cap)) {\n  return 3;\n }\n return 9;\n}\nint main(void) {\n return route(5, 6);\n}";
    fn fixture() -> (tempfile::TempDir, Book) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(cwd.join("app.c"), RAW).unwrap();
        std::fs::write(
            cwd.join("test.c"),
            "int fits(int a,int b) { return a <= b; }",
        )
        .unwrap();
        git(cwd, &["add", "."]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let book:Book=serde_json::from_value(json!({"schema_version":SCHEMA,"revision":rev.trim(),"format":"both","review_sources":{},
            "outline":{"title":"分配","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[
            {"key":"entry","title":"入口","question":"首先执行什么","source":{"path":"app.c","symbol":"main","start":8,"end":10}},
            {"key":"route","title":"条件与返回","question":"如何决定返回值","source":{"path":"app.c","symbol":"route","start":2,"end":7},"write_after":["entry"],
            "coverage":{"stages":["state"],"condition":"进入函数","observe":"根据条件决定返回值"}},
            {"key":"test","title":"比较","question":"如何比较","source":{"path":"test.c","symbol":"fits","start":1,"end":1}}
        ]}]}]}})).unwrap();
        (dir, book)
    }

    #[test]
    fn pinned_entry_drives_cross_file_prediction_and_owns_result() {
        let (dir, book) = fixture();
        std::fs::write(dir.path().join("app.c"), RAW.replace("5, 6", "6, 5")).unwrap();
        let m = material(dir.path(), "book/sample/route", &book).unwrap();
        let proof = m.branch_prediction.as_ref().unwrap();
        let (input, result, reason) = proof.fields();
        assert!(input.contains("route(5, 6)"));
        assert!(
            result.contains("返回 3") && reason.contains("6 <= 5") && reason.contains("第 4 行")
        );
        let worked_example::Proof::Branch(branch) = proof else {
            panic!()
        };
        let mut old: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        old.example_input = "从入口执行 return route(5, 6);".into();
        old.example_result = "在最终一行执行时，route 返回 9；退出码是 9。".into();
        assert!(branch
            .legacy_entry_conflict(&old)
            .unwrap()
            .contains("应返回 3"));
        for text in [
            "route 返回 3。",
            "假设 route 返回 9。",
            "route 返回 9？",
            "另一个函数 helper 返回 9。",
        ] {
            old.example_result = text.into();
            assert!(branch.legacy_entry_conflict(&old).is_none());
        }
        let mut failure = article_repair::Failure::default();
        check_example(
            &m,
            &input,
            "route 返回 9，程序退出码是 9。",
            &reason,
            &mut failure,
        );
        assert!(failure.only_field("example_result"), "{}", failure.reason());
        let mut valid = article_repair::Failure::default();
        check_example(&m, &input, &result, &reason, &mut valid);
        assert!(valid.finish().is_ok());
    }
    #[test]
    fn never_guess_a_call_or_override_competing_inputs() {
        let (dir, book) = fixture();
        let mut m = material(dir.path(), "book/sample/route", &book).unwrap();
        assert_eq!(select(&m, RAW), Some((vec![5, 6], 9)));
        for replacement in [
            "return route(05, 6);",
            "return route(5+1, 6);",
            "int x=1; return route(5,6);",
            "return !route(5,6);",
            "return route(5,6)+1;",
        ] {
            assert_eq!(
                select(&m, &RAW.replace("return route(5, 6);", replacement)),
                None
            );
        }
        m.title = "另看 route(1,2)".into();
        assert!(select(&m, RAW).is_none());
        m.title = "条件".into();
        m.coverage.as_mut().unwrap().condition = "n > cap".into();
        assert!(select(&m, RAW).is_none());
        m.coverage.as_mut().unwrap().condition = "选择 n 小于 cap 的输入".into();
        assert!(select(&m, RAW).is_none());
        m.coverage.as_mut().unwrap().condition = "进入函数".into();
        let rows = m
            .prerequisite_calls
            .as_mut()
            .unwrap()
            .as_array_mut()
            .unwrap();
        rows.push(rows[0].clone());
        assert!(select(&m, RAW).is_none());
    }
}
