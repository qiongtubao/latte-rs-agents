//! A sampling rule selects eligible runs. Setup alone does not establish
//! eligibility. Keep the approved input byte-exact and project its roles.
use super::*;

#[derive(Debug, Serialize)]
pub(in crate::code2book) struct Selection<'a> {
    setup: &'a str,
    inclusion_rule: &'a str,
    observation_target: &'a str,
    measured: bool,
}

pub(in crate::code2book) fn derive(m: &Material) -> Option<Selection<'_>> {
    let c = m.coverage.as_ref()?;
    if m.experiment.is_some() || c.expected.is_some() || c.contrast.is_some() {
        return None;
    }
    let input = c.condition.trim().trim_end_matches('。');
    let (setup, rule) = input.rsplit_once(['。', '；', ';'])?;
    let rule = rule.trim();
    let setup = setup.trim();
    let criteria = rule
        .strip_prefix("仅将")
        .or_else(|| rule.strip_prefix("只将"))?;
    let (requirements, group) = criteria.split_once("计入")?;
    if setup.is_empty()
        || requirements.trim().is_empty()
        || group.trim().is_empty()
        || setup.contains("计入")
        || group.contains("计入")
    {
        return None;
    }
    Some(Selection {
        setup,
        inclusion_rule: rule,
        observation_target: &c.observe,
        measured: false,
    })
}

fn names(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| s.len() >= 2 && identifier(s) && !matches!(*s, "true" | "false" | "NULL"))
        .collect()
}

// Require evidence of both halves in the same assertion. Never conclude
// that merely listing the selected cases asserts a runtime observation.
pub(in crate::code2book) fn conflict(m: &Material, text: &str) -> Option<String> {
    if !text.contains("满足") {
        return None;
    }
    let selection = derive(m)?;
    let setup = names(selection.setup);
    let (filter, _) = selection.inclusion_rule.split_once("计入")?;
    let (criteria, unit) = filter.rsplit_once('的')?;
    let unit = unit.trim();
    if unit.is_empty() || unit.chars().count() > 12 {
        return None;
    }
    let criteria = names(criteria);
    let distinct: Vec<_> = criteria.difference(&setup).copied().collect();
    if distinct.len() < 2 || setup.is_empty() {
        return None;
    }
    for sentence in text.split(['。', '；', ';', '\n']) {
        if sentence.contains(['？', '?', '“', '”', '「', '」', '"']) {
            continue;
        }
        let Some((before, after)) = sentence.split_once("满足") else {
            continue;
        };
        if !["条件：", "条件:", "以下条件：", "以下条件:"]
            .iter()
            .any(|prefix| after.trim_start().starts_with(prefix))
        {
            continue;
        }
        let Some((given, claim)) = before.rsplit_once(['，', ',']) else {
            continue;
        };
        if !given.trim_end().ends_with("前提下") && !given.trim_end().ends_with("配置下") {
            continue;
        }
        let subject = claim.trim();
        let subject = subject
            .strip_suffix("必然")
            .or_else(|| subject.strip_suffix("一定"))
            .unwrap_or(subject);
        let Some(prefix) = subject.trim_end().strip_suffix(unit) else {
            continue;
        };
        if !matches!(prefix.trim(), "" | "这个" | "这次" | "该" | "本次") {
            continue;
        }
        let premise = names(given);
        let asserted = names(after);
        if !setup.is_disjoint(&premise)
            && !distinct.iter().any(|id| premise.contains(id))
            && distinct.iter().all(|id| asserted.contains(id))
        {
            return Some(format!("“{}”是样本筛选规则。准备步骤不能证明本次请求已符合规则。请限定为满足这些条件的样本，保留未实测的前提。",selection.inclusion_rule));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const BAD:&str="在 MODE=fast、同线程首次申请的前提下，这个请求满足条件：lookup 未命中（第 5 行为真），choose 返回非空，disabled 为假。";
    fn material() -> Material {
        let mut v: Value = decode(&article_repair::tests::fixture()["material"]).unwrap();
        v["coverage"] = json!({"condition":"开启 MODE=fast。同线程首次申请。仅将 lookup 未命中、choose 返回非空且 disabled 为假的请求计入样本组","observe":"记录结果","stages":["state"]});
        decode(&compact(&v).unwrap()).unwrap()
    }
    #[test]
    fn filter_is_not_an_observation_and_only_the_wrong_sentence_changes() {
        let m = material();
        let selection = derive(&m).unwrap();
        assert_eq!(selection.setup, "开启 MODE=fast。同线程首次申请");
        assert_eq!(selection.observation_target, "记录结果");
        assert!(!selection.measured);
        let good = "只分析 lookup 未命中、choose 返回非空且 disabled 为假的样本。";
        for text in [good,"在 MODE=fast 的前提下，若请求满足条件：lookup 未命中，choose 返回非空，disabled 为假。","在 MODE=fast 的前提下，这个请求满足条件：lookup 未命中吗？","在 OTHER 的前提下，这个请求满足条件：lookup 未命中，choose 返回非空，disabled 为假。"] {
            assert!(conflict(&m,text).is_none(),"{text}");
        }
        let draft = format!("先看配置。{BAD}再看结果。");
        let edit = sentence::Edit::locate(&m, &draft, None).unwrap();
        assert_eq!(
            edit.apply(&draft, good).unwrap(),
            format!("先看配置。{good}再看结果。")
        );
        let advice = |text: &str| {
            let raw=format!("VERDICT: REJECT\nTARGETS: [\"explanation\"]\nexplanation：[FACT]「原文」「依据」建议改为“{text}”");
            article_findings::evidence::repair_conflict(&m, &Value::Null, &raw)
        };
        assert!(advice(BAD).is_some());
        assert!(advice(good).is_none());
    }
    #[test]
    fn subject_is_bound_to_the_unit_in_the_approved_rule() {
        let mut m = material();
        let c = m.coverage.as_mut().unwrap();
        c.condition = c.condition.replace("请求", "任务");
        assert!(conflict(&m, BAD).is_none());
        assert!(conflict(&m, &BAD.replace("这个请求", "该任务一定")).is_some());
    }

    #[test]
    fn measured_and_ambiguous_cases_are_not_reclassified() {
        let mut m = material();
        m.experiment = Some(Experiment {
            article: "x".into(),
            revision: m.revision.clone(),
            probe_sha256: "a".repeat(64),
            input: "运行".into(),
            result: "完成".into(),
        });
        assert!(derive(&m).is_none());
        assert!(conflict(&m, BAD).is_none());
        m.experiment = None;
        for input in [
            "开启 MODE=fast。",
            "仅将 a 计入组",
            "开启。仅将 a 计入甲组。仅将 b 计入乙组",
        ] {
            m.coverage.as_mut().unwrap().condition = input.into();
            assert!(derive(&m).is_none());
        }
    }
}
