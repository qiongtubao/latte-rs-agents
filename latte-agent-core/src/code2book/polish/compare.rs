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
    #[serde(default)]
    paragraph_quote: String,
    #[serde(default)]
    paragraph_a: Option<String>,
    #[serde(default)]
    paragraph_b: Option<String>,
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

// Offer exact excerpts from the actual reading view, never model summaries.
// At most two unique clauses per line keep one long example from taking
// every slot. IDs exist only in this comparison and are bound by pair_id.
fn excerpts(side: &str, text: &str, other: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter(|line| !other.contains(line))
        .flat_map(|line| {
            line.split(['。', '，', '；', '？', '：'])
                .map(str::trim)
                .filter(|s| {
                    (8..=96).contains(&s.chars().count())
                        && !other.contains(s)
                        && text.matches(s).count() == 1
                })
                .take(2)
        })
        .take(16)
        .enumerate()
        .map(|(i, s)| (format!("@{side}{}", i + 1), s.to_owned()))
        .collect()
}

const TRIAL_FIELDS: [&str; 4] = ["introduction", "example_reason", "explanation", "recap"];

// Keep late sections selectable even when terms exhaust the general excerpt
// budget. Index both sides identically without disclosing publication order.
fn index_paragraphs(
    side: &str,
    text: &str,
    other: &str,
    draft: &Draft,
    anchors: &mut BTreeMap<String, String>,
) -> BTreeMap<&'static str, String> {
    let fields = json!(draft);
    let mut index = BTreeMap::new();
    for field in TRIAL_FIELDS {
        let Some(body) = fields[field].as_str() else {
            continue;
        };
        let Some(quote) = excerpts(side, body, other)
            .into_values()
            .find(|q| text.matches(q).count() == 1)
        else {
            continue;
        };
        let id = anchors
            .iter()
            .find(|(_, q)| **q == quote)
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| format!("@{side}_{field}"));
        anchors.insert(id.clone(), quote);
        index.insert(field, id);
    }
    index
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
    let mut anchors = excerpts("A", &a, &b);
    anchors.extend(excerpts("B", &b, &a));
    let (da, db) = if candidate == Side::A {
        (after, before)
    } else {
        (before, after)
    };
    let pa = index_paragraphs("A", &a, &b, da, &mut anchors);
    let pb = index_paragraphs("B", &b, &a, db, &mut anchors);
    let hash = publication::sha256(
        compact(&("article-pair-v2", base, after, &a, &b, &anchors))?.as_bytes(),
    );
    let source = (m.code.iter().map(String::len).sum::<usize>() <= 4096).then_some(&m.code);
    Ok(Pair {
        candidate,
        view: json!({"field":"whole_article","pair_id":&hash[..20],"anchors":anchors,"paragraphs":{"A":pa,"B":pb},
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
    // A mixed verdict can nominate a single challenger paragraph, never
    // authorize publication. Keep the rest of the verified incumbent intact.
    pub(in crate::code2book) fn trial(
        &self,
        raw: &str,
        before: &Draft,
        after: &Draft,
        m: &Material,
    ) -> Option<String> {
        if self.view["field"] != "whole_article" {
            return None;
        }
        let r = self.verified(Some(raw)).ok()?;
        let sides = [r.clarity, r.concision, r.teaching];
        if !matches!(r.accuracy, Side::Tie)
            || sides.contains(&Side::Unsure)
            || !sides.contains(&self.candidate)
            || !sides.iter().any(|&s| s != Side::Tie && s != self.candidate)
        {
            return None;
        }
        // Old checkpoints contain a single nomination. Never infer one
        // from the general comparison quotes or override an abstention.
        let quote = match (&r.paragraph_a, &r.paragraph_b) {
            (None, None) => r.paragraph_quote.trim(),
            (Some(a), Some(b)) if r.paragraph_quote.is_empty() => {
                let (side, id) = if self.candidate == Side::A {
                    ("A", a)
                } else {
                    ("B", b)
                };
                if !self.view["paragraphs"][side]
                    .as_object()?
                    .values()
                    .any(|v| v == id)
                {
                    return None;
                }
                self.view["anchors"][id].as_str()?
            }
            _ => return None,
        };
        if !(8..=160).contains(&quote.chars().count())
            || quote.chars().any(char::is_control)
            || reading(m, after).matches(quote).count() != 1
            || reading(m, before).contains(quote)
        {
            return None;
        }
        let revised = json!(after);
        let mut merged = json!(before);
        let key = TRIAL_FIELDS
            .into_iter()
            .find(|k| revised[*k].as_str().is_some_and(|s| s.contains(quote)))?;
        merged[key] = revised[key].clone();
        if merged == revised {
            return None;
        }
        let trial: Draft = serde_json::from_value(merged).ok()?;
        check_change(before, &trial, key).ok()?;
        article_contract::check_submission(&trial, m).ok()?;
        Some(format!("{key}\n{}", compact(&trial).ok()?))
    }

    // The publication path must never depend on the presence of a new
    // workflow step in a custom or resumed workflow. Missing means keep.
    fn verified(&self, raw: Option<&str>) -> Result<Report, String> {
        if self.view["A"] == self.view["B"] {
            return Err("读者可见内容未变".into());
        }
        let mut r: Report = decode(raw.ok_or("没有独立对比结果")?).map_err(|_| "对比结果不完整")?;
        if self.view["pair_id"] != r.pair_id {
            return Err("对比记录与本次修订不匹配".into());
        }
        if let Some(anchors) = self.view["anchors"].as_object() {
            for quote in [
                &mut r.quote_a,
                &mut r.quote_b,
                &mut r.redundant_quote,
                &mut r.paragraph_quote,
            ] {
                if let Some(exact) = anchors.get(quote.as_str()).and_then(Value::as_str) {
                    *quote = exact.to_owned();
                } else if quote.starts_with("@A") || quote.starts_with("@B") {
                    return Err("对比引文编号不属于本次修订".into());
                }
            }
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
        Ok(r)
    }

    pub(in crate::code2book) fn decide(&self, raw: Option<&str>) -> Result<String, String> {
        let r = self.verified(raw)?;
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
    #[test]
    fn late_paragraphs_remain_selectable_after_sixteen_excerpts() {
        let mut d = draft();
        d.recap = "调用方原样收到备用函数的结果。".into();
        let mut text: String = (0..20)
            .map(|i| format!("第{i}项不同的术语说明。\n"))
            .collect();
        text.push_str(&d.recap);
        let mut anchors = excerpts("B", &text, "");
        assert_eq!(anchors.len(), 16);
        let index = index_paragraphs("B", &text, "", &d, &mut anchors);
        assert_eq!(index["recap"], "@B_recap");
        assert_eq!(anchors["@B_recap"], d.recap.trim_end_matches('。'));
        assert!(!index.contains_key("explanation"));
        assert!(index_paragraphs("B", &text, &d.recap, &d, &mut anchors).is_empty());
    }

    #[test]
    fn only_a_unique_challenger_quote_can_seed_a_mixed_trial() {
        let m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let mut old = draft();
        old.introduction = "调用函数后会发生什么？".into();
        let mut new = old.clone();
        new.introduction = "哪个条件会让这个函数提前返回？".into();
        new.recap = "根据入口参数判断。".into();
        let p = article(&m, &old, &new, "base").unwrap();
        let (win, lose, a, b) = if p.candidate == Side::A {
            ("A", "B", &new, &old)
        } else {
            ("B", "A", &old, &new)
        };
        let report = json!({"pair_id":p.view["pair_id"], "accuracy":"Tie", "clarity":win,
            "concision":"Tie", "teaching":lose, "quote_a":a.introduction,
            "quote_b":b.introduction, "paragraph_quote":new.introduction,
            "reason":"提问更清楚，小结遗漏了推导。"});
        let trial = |r: &Value| p.trial(&r.to_string(), &old, &new, &m);
        let mut numbered = report.clone();
        numbered["quote_a"] = json!("@A1");
        numbered["quote_b"] = json!("@B1");
        numbered["paragraph_quote"] = json!(format!("@{win}1"));
        assert!(trial(&numbered).is_some());
        numbered["quote_a"] = json!("@B1");
        assert!(trial(&numbered).is_none());
        numbered["quote_a"] = json!("@A99");
        assert!(trial(&numbered).is_none());
        let mut both = report.clone();
        both.as_object_mut().unwrap().remove("paragraph_quote");
        both["paragraph_a"] = p.view["paragraphs"]["A"]["introduction"].clone();
        both["paragraph_b"] = p.view["paragraphs"]["B"]["introduction"].clone();
        let seed = trial(&report).unwrap();
        assert_eq!(trial(&both).as_ref(), Some(&seed));
        let key = if win == "A" {
            "paragraph_a"
        } else {
            "paragraph_b"
        };
        for bad in ["", "@A99", &format!("@{lose}1")] {
            both[key] = json!(bad);
            assert!(trial(&both).is_none());
        }
        both.as_object_mut().unwrap().remove(key);
        assert!(trial(&both).is_none());
        let (field, raw) = seed.split_once('\n').unwrap();
        assert_eq!(field, "introduction");
        let merged: Draft = decode(raw).unwrap();
        assert_eq!(merged.introduction, new.introduction);
        assert_eq!(merged.recap, old.recap);
        for (key, value) in [
            ("pair_id", "stale"),
            ("accuracy", lose),
            ("clarity", "Unsure"),
            ("teaching", win),
            ("paragraph_quote", &old.introduction),
            ("paragraph_quote", "不属于新稿的引用内容"),
            ("paragraph_quote", "提前返回"),
        ] {
            let mut bad = report.clone();
            bad[key] = json!(value);
            assert!(trial(&bad).is_none(), "{key}: {value}");
        }
    }

    fn draft() -> Draft {
        decode(&article_repair::tests::fixture()["article_draft"]).unwrap()
    }
}
