//! Correct a skipped-code citation at the edge of a pinned excerpt.
//! A declaration is evidence for its own line, never for a later call.
use super::*;

pub(in crate::code2book) struct Correction {
    pub result: String,
    pub reason: String,
}

pub(in crate::code2book) fn skipped_after_return(
    m: &Material,
    input: &str,
    result: &str,
) -> Option<Correction> {
    if !result.contains("不执行第")
        || result.contains(['“', '”', '「', '」', '`', '"', '？', '?'])
        || m.experiment.is_some()
        || boundary::primary(m).is_some()
    {
        return None;
    }
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?:^|[，。；：]) *在第 *([0-9]+) *行 *(?:立刻|立即|直接)?返回 *([A-Za-z_]\w*\([A-Za-z_]\w*\))",
            r"(?: *的结果)?，(不执行第 *([0-9]+) *行起的 *([A-Za-z_]\w*)(?:\(\))? *",
            r"(?:及|和|与)后续(?:快路径)?代码)"
        ))
        .unwrap()
    });
    let mut claims = CLAIM.captures_iter(result);
    let hit = claims.next()?;
    let after = &result[hit.get(0)?.end()..];
    if claims.next().is_some() || !(after.is_empty() || after.starts_with(['。', '；'])) {
        return None;
    }
    let exit: usize = hit[1].parse().ok()?;
    let line: usize = hit[4].parse().ok()?;
    if exit >= line
        || locations::overlaps_other_file(m, exit)
        || locations::overlaps_other_file(m, line)
        || !callback::guard::exits(m)
            .iter()
            .any(|(guard, call)| guard + 1 == exit && call == &hit[2])
    {
        return None;
    }
    let local_facts::Fact::Declaration {
        name,
        ty,
        initializer: None,
    } = m.local_facts.get(&line)?
    else {
        return None;
    };
    let row = m.code.get(line.checked_sub(m.start_line)?)?;
    if row.trim() != format!("{ty} {name};") || name == &hit[5] || ty == &hit[5] {
        return None;
    }
    let draft = json!({"example_input":input,"example_result":result});
    if ArticleContract::example_ownership(m, &draft)
        .result
        .is_some()
    {
        return None;
    }
    let mut corrected = result.to_owned();
    corrected.replace_range(
        hit.get(3)?.range(),
        &format!("不会走到第 {line} 行声明 {name} 的位置，也不会执行后续代码"),
    );
    Some(Correction {
        result: corrected,
        reason: format!(
            "第 {line} 行是局部变量 {name} 的声明，不能把 {} 定位到这里。请只说明第 {exit} 行返回后不会走到该声明。",
            &hit[5]
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const CLAIM: &str =
        "条件成立，在第 43 行立刻返回 slow(n)，不执行第 45 行起的 resolve 及后续快路径代码。";

    fn material() -> Material {
        let mut m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        m.code = ["if (n > MAX) {", "return slow(n);", "}", "index_t ix;"]
            .map(str::to_owned)
            .to_vec();
        m.callback_ctx = Some(callback::Context {
            incoming: vec![callback::Incoming {
                origin: "entry".into(),
                title: "入口".into(),
                id: "q".into(),
                question: "何时调用备用函数？".into(),
            }],
            ..Default::default()
        });
        m.local_facts.insert(
            45,
            local_facts::Fact::Declaration {
                name: "ix".into(),
                ty: "index_t".into(),
                initializer: None,
            },
        );
        m
    }

    #[test]
    fn fixes_only_the_skipped_clause_and_passes_revalidation() {
        let m = material();
        let text = format!("先看第一关。{CLAIM}再看另一种情况。");
        let mut issues = article_repair::Failure::default();
        check_example_prose(&m, "条件成立", &text, "提前返回", &mut issues);
        assert!(issues.finish().unwrap_err().only_field("example_result"));
        let fix = skipped_after_return(&m, "条件成立", &text).unwrap();
        assert_eq!(fix.result, "先看第一关。条件成立，在第 43 行立刻返回 slow(n)，不会走到第 45 行声明 ix 的位置，也不会执行后续代码。再看另一种情况。");
        let mut issues = article_repair::Failure::default();
        check_example_prose(&m, "条件成立", &fix.result, "提前返回", &mut issues);
        assert!(issues.finish().is_ok());
    }

    #[test]
    fn no_rewrite_for_ambiguous_stale_or_protected_evidence() {
        let mut m = material();
        for other in [
            CLAIM.replace("slow(n)", "other(n)"),
            CLAIM.replace("43", "42"),
            CLAIM.replace("45", "46"),
            CLAIM.replace("resolve", "ix"),
            CLAIM.replace("在第", "不在第"),
            format!("「{CLAIM}」"),
            CLAIM.repeat(2),
            CLAIM.replace('。', "吗？"),
        ] {
            assert!(skipped_after_return(&m, "", &other).is_none(), "{other}");
        }
        m.experiment = Some(Experiment {
            article: "lesson".into(),
            revision: "abc".into(),
            probe_sha256: "0".repeat(64),
            input: "".into(),
            result: CLAIM.into(),
        });
        assert!(skipped_after_return(&m, "", CLAIM).is_none());
        m.experiment = None;
        m.code[3] = "index_t ix = resolve();".into();
        assert!(skipped_after_return(&m, "", CLAIM).is_none());
        m.code[3] = "index_t ix;".into();
        m.local_facts.clear();
        assert!(skipped_after_return(&m, "", CLAIM).is_none());
    }
}
