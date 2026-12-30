//! A passed source review establishes eligibility, not improvement. Compare
//! the selected field or full text with old/new labels withheld.
use super::*;

pub(in crate::code2book) struct Pair {
    pub view: Value,
    candidate: Side,
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
enum Side {
    A,
    B,
    Tie,
    Unsure,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    pair_id: String,
    accuracy: Side,
    clarity: Side,
    concision: Side,
    #[serde(default)]
    redundant_quote: String,
    teaching: Side,
    quote_a: String,
    quote_b: String,
    reason: String,
}

pub(in crate::code2book) fn pair(
    m: &Material,
    before: &Draft,
    after: &Draft,
    field: &str,
    base: &str,
) -> Result<Pair, String> {
    check_change(before, after, field)?;
    let mut context = json!(before);
    let revised = json!(after);
    let old = article_repair::field(&context, field)
        .as_str()
        .ok_or("原文缺失")?
        .to_owned();
    let new = article_repair::field(&revised, field)
        .as_str()
        .ok_or("修订内容缺失")?;
    let hash = |s: &str| publication::sha256(s.as_bytes());
    // Order independently of which version came first. Bind the report to
    // both actual texts and the same sealed publication at publish time.
    let (a, b, candidate) = if hash(new) < hash(&old) {
        (new, old.as_str(), Side::A)
    } else {
        (old.as_str(), new, Side::B)
    };
    let id = hash(&compact(&("polish-pair-v1", base, field, a, b))?);
    let fields = context.as_object_mut().ok_or("缺少正文")?;
    fields.remove("notes");
    fields.remove("followups");
    if let Some(term) = field.strip_prefix("terms.") {
        context["terms"].as_object_mut().unwrap().remove(term);
    } else {
        fields.remove(field);
    }
    let code = if let Some(n) = field
        .strip_prefix("notes.")
        .and_then(|s| s.parse::<usize>().ok())
    {
        n.checked_sub(m.start_line)
            .and_then(|i| m.code.get(i))
            .cloned()
    } else {
        None
    };
    let source = (m.code.iter().map(String::len).sum::<usize>() <= 4096).then_some(&m.code);
    Ok(Pair {
        candidate,
        view: json!({"pair_id":&id[..20],"question":m.question,"field":field,
        "A":a,"B":b,"context":context,"annotated_line":code,"source":source,
        "diagram":calculation_steps::diagram::brief(m)}),
    })
}

// Present the complete teaching text in reading order. Raw receipts, hidden
// triage decisions and publication metadata must not identify the incumbent.
fn reading(m: &Material, d: &Draft) -> String {
    let mut text = String::new();
    for (heading, paragraphs) in article_blocks::published_sections(d, m) {
        let _ = writeln!(text, "{heading}");
        for p in paragraphs {
            let _ = writeln!(text, "{}", p.text);
        }
    }
    // Give both versions the same reader-visible branch table. A short
    // example can rely on the other cases being covered by the table.
    if let Some(chart) = callback::continuation::decision::chart(m) {
        let mut diagram = String::new();
        chart.render(&mut diagram, &mut String::new());
        if let Some((_, table)) = diagram.rsplit_once("```") {
            text.push_str(table);
        }
    }
    for (line, note) in &d.notes {
        let _ = writeln!(text, "L{line} {note}");
    }
    text
}

pub(in crate::code2book) fn article(
    m: &Material,
    before: &Draft,
    after: &Draft,
    base: &str,
) -> Result<Pair, String> {
    let old = reading(m, before);
    let new = reading(m, after);
    let (a, b, candidate) =
        if publication::sha256(new.as_bytes()) < publication::sha256(old.as_bytes()) {
            (new, old, Side::A)
        } else {
            (old, new, Side::B)
        };
    let hash = publication::sha256(compact(&("article-pair-v1", base, after, &a, &b))?.as_bytes());
    let source = (m.code.iter().map(String::len).sum::<usize>() <= 4096).then_some(&m.code);
    Ok(Pair {
        candidate,
        view: json!({"field":"whole_article","pair_id":&hash[..20],
        "question":m.question,"A":a,"B":b,"source":source,
        "diagram":calculation_steps::diagram::brief(m)}),
    })
}

fn repeated(text: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for clause in text.split(['。', '！', '？', '；', '\n']) {
        let cleaned: String = clause.chars().filter(|c| c.is_alphanumeric()).collect();
        if cleaned.chars().count() >= 10 && !seen.insert(cleaned.clone()) {
            duplicates.insert(cleaned);
        }
    }
    duplicates
}

impl Pair {
    // The publication path must never depend on the presence of a new
    // workflow step in a custom or resumed workflow. Missing means keep.
    pub(in crate::code2book) fn decide(&self, raw: Option<&str>) -> Result<String, String> {
        if self.view["A"] == self.view["B"] {
            return Err("读者可见内容未变".into());
        }
        let r: Report = decode(raw.ok_or("没有独立对比结果")?).map_err(|_| "对比结果不完整")?;
        if self.view["pair_id"] != r.pair_id {
            return Err("对比记录与本次修订不匹配".into());
        }
        let a = self.view["A"].as_str().unwrap();
        let b = self.view["B"].as_str().unwrap();
        for (text, quote) in [(a, &r.quote_a), (b, &r.quote_b)] {
            if quote.trim().is_empty() || quote.chars().count() > 180 || !text.contains(quote) {
                return Err("对比引文无法在对应版本中核实".into());
            }
        }
        if (a.contains(&r.quote_b) && b.contains(&r.quote_a))
            || r.reason.trim().chars().count() < 6
            || r.reason.chars().count() > 240
            || r.reason.chars().any(char::is_control)
        {
            return Err("没有具体指出两个版本的差别".into());
        }
        let cut = r.redundant_quote.trim();
        let supported = match r.concision {
            Side::A => b.contains(cut) && !a.contains(cut),
            Side::B => a.contains(cut) && !b.contains(cut),
            Side::Tie | Side::Unsure => cut.is_empty(),
        };
        if !supported || cut.chars().count() > 180 {
            return Err("简洁性判定与可删原文不符".into());
        }
        let (old, new) = if self.candidate == Side::A {
            (b, a)
        } else {
            (a, b)
        };
        if !repeated(new).is_subset(&repeated(old)) {
            return Err("修订新增了重复句".into());
        }
        let mut gains = Vec::new();
        for (name, side) in [
            ("准确性", r.accuracy),
            ("清晰度", r.clarity),
            ("简洁性", r.concision),
            ("教学效果", r.teaching),
        ] {
            match side {
                Side::Tie => (),
                Side::Unsure => return Err(format!("{name}无法确认")),
                s if s == self.candidate => gains.push(name),
                _ => return Err(format!("{name}退步")),
            }
        }
        if gains.is_empty() {
            return Err("四项持平".into());
        }
        Ok(gains.join("、"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report(p: &Pair) -> Value {
        json!({"pair_id":p.view["pair_id"], "accuracy":"Tie","clarity":if p.candidate==Side::A {"A"}else{"B"},
            "concision":"Tie","teaching":"Tie","quote_a":p.view["A"],"quote_b":p.view["B"],
            "reason":"交代了函数地址与实际调用之间的区别。"})
    }
    #[test]
    fn comparing_a_polish_does_not_invalidate_prior_reviews() {
        let mut wf: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        let policy = article_policy_steps(&wf, true);
        let without_points = article_policy_steps(&wf, false);
        let mut legacy = wf.clone();
        legacy.steps.retain(|step| step.id != "points");
        assert_eq!(without_points, article_policy_steps(&legacy, false));
        assert_ne!(policy, without_points);
        let step = wf.steps.iter().find(|step| step.id == "compare").unwrap();
        assert!(!step.is_enabled("--force book/ch/article", "").0);
        assert!(
            step.is_enabled(
                "--polish suggestion book/ch/article",
                r#"{"pair_id":"test"}"#
            )
            .0
        );
        assert!(
            step.is_enabled("--force book/ch/article", r#"{"pair_id":"test"}"#)
                .0
        );
        wf.steps.retain(|step| step.id != "compare");
        assert_eq!(policy, format!("{:?}", wf.steps));
        wf.steps
            .iter_mut()
            .find(|s| s.id == "review")
            .unwrap()
            .task
            .push_str(" extra obligation");
        assert_ne!(policy, article_policy_steps(&wf, true));
    }

    #[test]
    fn only_a_grounded_gain_can_replace_the_original() {
        let m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let mut old = draft();
        old.explanation = "原来只提到了函数指针。".into();
        let mut new = old.clone();
        new.explanation = "传给对方的是函数地址，取地址不会执行函数。".into();
        let p = pair(&m, &old, &new, "explanation", "base").unwrap();
        assert!(p.view["context"].get("explanation").is_none());
        let good = report(&p);
        let decide = |v: &Value| p.decide(Some(&v.to_string()));
        assert_eq!(decide(&good).unwrap(), "清晰度");
        assert!(p.decide(None).is_err());
        let mut shorter = good.clone();
        shorter["concision"] = good["clarity"].clone();
        assert!(decide(&shorter).unwrap_err().contains("可删原文"));
        shorter["redundant_quote"] = json!(new.explanation);
        assert!(decide(&shorter).unwrap_err().contains("可删原文"));
        shorter["redundant_quote"] = json!(old.explanation);
        assert_eq!(decide(&shorter).unwrap(), "清晰度、简洁性");
        for (key, value) in [
            ("clarity", "Tie"),
            ("teaching", "Unsure"),
            ("pair_id", "stale"),
            ("quote_a", "不存在的引文"),
            ("extra", "A"),
            ("accuracy", if p.candidate == Side::A { "B" } else { "A" }),
        ] {
            let mut bad = good.clone();
            bad[key] = json!(value);
            assert!(decide(&bad).is_err());
        }
        new.explanation.push_str(&new.explanation.clone());
        let duplicate = pair(&m, &old, &new, "explanation", "base").unwrap();
        assert!(duplicate
            .decide(Some(&report(&duplicate).to_string()))
            .unwrap_err()
            .contains("重复"));
    }
    fn draft() -> Draft {
        decode(&article_repair::tests::fixture()["article_draft"]).unwrap()
    }
}
