//! Map the structured draft to the same addresses in review, Markdown and HTML.
//! Headings, measured values and copied source are never model edit targets.
use super::*;

pub(super) struct Paragraph {
    pub id: Option<String>,
    pub text: String,
}

impl Paragraph {
    fn fixed(text: impl Into<String>) -> Self {
        Self {
            id: None,
            text: text.into(),
        }
    }

    fn editable(target: &str, text: impl Into<String>) -> Self {
        Self {
            id: Some(block_id(target)),
            text: text.into(),
        }
    }
}

// Term names can contain arbitrary punctuation and Unicode. Hash the literal
// key, never its position, displayed meaning or a lossy normalized slug.
fn block_id(target: &str) -> String {
    match target.strip_prefix("terms.") {
        Some(term) => format!("terms.{}", publication::sha256(term.as_bytes())),
        None => target.to_owned(),
    }
}

pub(super) fn sections(
    d: &Draft,
    experiment: Option<&Experiment>,
) -> Vec<(&'static str, Vec<Paragraph>)> {
    use Paragraph as P;
    let example = match experiment {
        Some(record) => vec![
            P::fixed("固定版本实测（仅核对输入与标准输出）"),
            P::fixed(format!("输入：{}", record.input)),
            P::fixed(format!("输出：{}", record.result)),
            P::editable("example_reason", format!("解释：{}", d.example_reason)),
            P::fixed(format!("验证程序 SHA-256：{}", record.probe_sha256)),
        ],
        None => vec![
            P::fixed("教学推演（未运行）"),
            P::editable(
                "example_input",
                format!(
                    "输入：{}",
                    prediction_text(&d.example_input, "coverage.condition")
                ),
            ),
            P::editable("example_reason", format!("推演：{}", d.example_reason)),
            P::editable(
                "example_result",
                format!(
                    "预期结果：{}",
                    prediction_text(&d.example_result, "coverage.observe")
                ),
            ),
        ],
    };
    vec![
        (
            "先看一个具体问题",
            vec![P::editable("introduction", &d.introduction)],
        ),
        (
            "先认识这些词",
            d.terms
                .iter()
                .map(|(term, meaning)| {
                    P::editable(&format!("terms.{term}"), format!("{term}：{meaning}"))
                })
                .collect(),
        ),
        ("用例子走一遍", example),
        (
            "实现为什么这样写",
            vec![P::editable("explanation", &d.explanation)],
        ),
        (
            "小结与自检",
            vec![
                P::editable("recap", &d.recap),
                P::editable("self_check", format!("问题：{}", d.self_check)),
                P::editable("answer", format!("答案：{}", d.answer)),
            ],
        ),
    ]
}

pub(super) fn published_sections(d: &Draft, m: &Material) -> Vec<(&'static str, Vec<Paragraph>)> {
    let mut result = sections(d, m.experiment.as_ref());
    let hooks: Vec<_> = d.followups.iter().filter_map(|q| {
        let key = q.target.as_ref()?;
        let title = m.callback_ctx.as_ref()?.targets.get(key)?;
        Some(Paragraph::fixed(format!("{} 详见《{}》。", q.question, title)))
    }).collect();
    if !hooks.is_empty() {
        result.push(("留给后文的问题", hooks));
    }
    for (_, paragraphs) in &mut result {
        for p in paragraphs {
            // In C and C++ assignments inside an argument list may have side effects.
            if m.experiment.is_none() && p.id.is_some() && m.source_path.ends_with(".rs") {
                if let Some(cases) = &m.boundary_cases {
                    p.text = cases.positional(&p.text);
                }
            }
            if matches!(p.id.as_deref(), Some("example_reason" | "explanation"))
                && p.text.contains(argument_paths::references::PREFIX)
            {
                if let Ok(expanded) = argument_paths::references::resolve(m, &p.text, true) {
                    p.text = expanded;
                }
            }
        }
    }
    result
}

pub(super) fn render(paragraph: Paragraph, md: &mut String, html: &mut String) {
    let escaped = escape(&paragraph.text);
    let body = escaped.replace('\n', "\n\n");
    let content = escaped.replace('\n', "</p><p>");
    if let Some(id) = paragraph.id {
        let _ = write!(
            md,
            "\n<!-- latte:block {id} -->\n{body}\n<!-- latte:end -->\n"
        );
        let _ = write!(html, r#"<p id="{id}">{content}</p>"#);
    } else {
        let _ = write!(md, "\n{body}\n");
        let _ = write!(html, "<p>{content}</p>");
    }
}

// Compare the payload a reader sees. Adding a discarded coverage label
// cannot count as progress on a rejected paragraph.
fn editable(d: &Draft, m: &Material) -> BTreeMap<String, String> {
    published_sections(d, m)
        .into_iter()
        .flat_map(|(_, paragraphs)| paragraphs)
        .filter_map(|p| Some((p.id?, p.text)))
        .chain(
            d.notes
                .iter()
                .map(|(line, text)| (format!("notes.{line}"), text.clone())),
        )
        .collect()
}

// A paragraph inherits acceptance only from a successfully reviewed draft.
// Keep the evidence shared by siblings separate from their individual text.
// These records never authorize skipping a changed article's final review.
pub(super) fn receipts(receipt: &Value, d: &Draft, m: &Material) -> Result<Value, String> {
    let blocks = &receipt["_blocks"];
    let evidence = &blocks["evidence"];
    let local = publication::sha256(
        compact(&(m, &blocks["review_sources"], &evidence["local"]))?.as_bytes(),
    );
    let example = publication::sha256(compact(&(&local, &d.notes))?.as_bytes());
    let body = publication::sha256(
        compact(&(
            &example,
            &d.example_input,
            &d.example_reason,
            &d.example_result,
        ))?
        .as_bytes(),
    );
    let framing = publication::sha256(
        compact(&(&body, &evidence["full"], &d.explanation, &d.terms))?.as_bytes(),
    );
    let mut entries = BTreeMap::new();
    for (id, body_text) in editable(d, m) {
        let digest = match id.as_str() {
            "introduction" | "recap" => &framing,
            key if key.starts_with("notes.") => &local,
            key if key.starts_with("example_") => &example,
            _ => &body,
        };
        entries.insert(
            id,
            json!({
                "status":"accepted",
                "content_sha256":publication::sha256(body_text.as_bytes()),
                "evidence_sha256":digest,
            }),
        );
    }
    Ok(json!({"version":1,"entries":entries}))
}

pub(super) fn check_receipts(receipt: &Value, d: &Draft, m: &Material) -> Result<(), String> {
    if let Some(record) = receipt["_blocks"].get("paragraphs") {
        if record != &receipts(receipt, d, m)? {
            return Err("段落验收记录与材料或正文不一致，请重新审阅".into());
        }
    }
    Ok(())
}

// Reuse the publication dependency graph. A changed evidence digest means
// the paragraph must be checked for consistency, not that it may be edited.
pub(super) fn polish_view(
    prior: &Value,
    before: &Draft,
    current: &Draft,
    m: &Material,
    targets: &[&str],
) -> Option<Value> {
    let first = *targets.first()?;
    polish::check_changes(before, current, targets).ok()?;
    let old = prior["_blocks"]["paragraphs"]["entries"].as_object()?;
    let updated = receipts(prior, current, m).ok()?;
    let new = updated["entries"].as_object()?;
    let changed: BTreeSet<_> = targets.iter().map(|key| block_id(key)).collect();
    if !old.keys().eq(new.keys())
        || changed.iter().any(|id| {
            !old.contains_key(id) || old[id]["content_sha256"] == new[id]["content_sha256"]
        })
    {
        return None;
    }
    let mut affected = BTreeMap::new();
    let mut context = BTreeMap::new();
    let lines: BTreeSet<_> = targets
        .iter()
        .filter_map(|target| target.strip_prefix("notes.")?.parse::<usize>().ok())
        .collect();
    let mut labels = BTreeMap::new();
    for term in current.terms.keys() {
        let field = format!("terms.{term}");
        labels.insert(block_id(&field), field);
    }
    for (id, text) in editable(current, m) {
        if changed.contains(&id) {
            continue;
        }
        if old[&id]["content_sha256"] != new[&id]["content_sha256"] {
            return None;
        }
        let label = labels.remove(&id).unwrap_or_else(|| id.clone());
        if old[&id]["evidence_sha256"] != new[&id]["evidence_sha256"] {
            affected.insert(label, text);
        } else if !id.starts_with("notes.")
            || lines.iter().any(|&n| {
                id[6..]
                    .parse::<usize>()
                    .is_ok_and(|other| other.abs_diff(n) == 1)
            })
        {
            context.insert(label, text);
        }
    }
    let before = json!(before);
    let after = json!(current);
    let delta = |target: &str| {
        json!({
            "target":target,
            "before":article_repair::field(&before, target),
            "after":article_repair::field(&after, target),
        })
    };
    let mut view = if targets.len() == 1 {
        delta(first)
    } else {
        json!({"changes": targets.iter().map(|key| delta(key)).collect::<Vec<_>>()})
    };
    view["affected"] = json!(affected);
    view["read_only"] = json!(context);
    Some(view)
}

pub(super) fn check_patch(
    before: &Draft,
    after: &Draft,
    m: &Material,
    scope: &[String],
    renamed: &BTreeSet<String>,
) -> Result<(), String> {
    let old = editable(before, m);
    let new = editable(after, m);
    let allowed: BTreeSet<_> = scope
        .iter()
        .map(|target| block_id(target))
        .chain(
            renamed
                .iter()
                .map(|term| block_id(&format!("terms.{term}"))),
        )
        .collect();
    if let Some(id) = old.keys().chain(new.keys()).find(|id| {
        old.get(*id) != new.get(*id)
            && !allowed.contains(*id)
            && !(id.starts_with("terms.") && allowed.contains("terms"))
    }) {
        return Err(format!("修订越界，已保留未授权段落 {id}"));
    }
    if old == new
        && !(m.experiment.is_some()
            && (before.example_input != after.example_input
                || before.example_result != after.example_result))
    {
        return Err("修订未改变任何可见段落".into());
    }
    Ok(())
}

// Check the final assembled Markdown, including assets and source fences,
// before either publication path stages any file.
pub(super) fn verify(md: &str, m: &Material, d: &Draft) -> Result<(), String> {
    if let Some((opening, _)) = call_diagram::opening(m) {
        if !md.contains(&opening) {
            return Err("开场调用语句与固定源码不符".into());
        }
    }
    if !m.calculation_steps.is_empty() || m.callback_routes.is_some()
        || callback::continuation::decision::chart(m).is_some()
    {
        let mut expected = String::new();
        calculation_steps::render(m, &mut expected, &mut String::new());
        if !md.contains(&expected) {
            return Err("发布页面缺少完整的源码计算步骤".into());
        }
    }
    // A valid paragraph must not point at a missing or edited call example.
    if let Some(paths) = &m.argument_paths {
        let mut expected = String::new();
        argument_paths::render(paths, &m.symbol, &mut expected, &mut String::new());
        if !expected.is_empty() && !md.contains(&expected) {
            return Err("发布页面的参数传递示例与固定源码不符".into());
        }
    }
    let actual = latte_doc_core::blocks::bodies(md)?;
    let mut count = 0;
    for (_, paragraphs) in published_sections(d, m) {
        for p in paragraphs {
            let Some(id) = p.id else { continue };
            count += 1;
            if p.text.contains(argument_paths::references::PREFIX) {
                return Err(format!("发布段落存在未解析的实参引用：{id}"));
            }
            let expected = escape(&p.text).replace('\n', "\n\n");
            if actual.get(id.as_str()).copied() != Some(expected.as_str()) {
                return Err(format!("发布段落与验收稿不符：{id}"));
            }
        }
    }
    if actual.len() != count {
        return Err("发布页面含未验收的段落标记".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Material, Draft) {
        let vars = article_repair::tests::fixture();
        (
            decode(&vars["material"]).unwrap(),
            decode(&vars["article_draft"]).unwrap(),
        )
    }

    #[test]
    fn derived_arguments_stay_outside_editable_blocks_and_draft_data() {
        let (mut m, d) = fixture();
        let original = compact(&m).unwrap();
        m.argument_paths = Some(json!({"parameter":"slot","position":1,"paths":[{
            "from":["caller",7,2,"n < 5 && a[i]"],"from_path":"a.c",
            "via":["relay",4,"id"],"via_path":"b.c"
        }]}));
        assert_eq!(compact(&m).unwrap(), original);
        let (md, html) = render_article(&m, &d);
        verify(&md, &m, &d).unwrap();
        assert!(md.contains(r"n &lt; 5 &amp;&amp; a\[i\]"));
        assert!(html.contains("n &lt; 5 &amp;&amp; a[i]"));
    }

    #[test]
    fn one_edit_roundtrips_through_the_shared_patch_protocol() {
        let (m, mut d) = fixture();
        d.terms.insert("key.中文<&".into(), "definition".into());
        let (md, html) = render_article(&m, &d);
        verify(&md, &m, &d).unwrap();
        let bodies = latte_doc_core::blocks::bodies(&md).unwrap();
        assert_eq!(bodies.len(), 10);
        for id in bodies.keys() {
            assert!(html.contains(&format!("id=\"{id}\"")));
        }
        let term_id = block_id("terms.key.中文<&");
        assert!(bodies.contains_key(term_id.as_str()));
        d.recap = "new & short".into();
        let patched =
            latte_doc_core::blocks::patch(&md, "recap", bodies["recap"], "new &amp; short")
                .unwrap();
        assert_eq!(render_article(&m, &d).0, patched);
        assert!(verify(&md, &m, &d).is_err());
        assert!(
            verify(
                &patched.replace("latte:block recap", "latte:block answer"),
                &m,
                &d
            )
            .is_err()
        );
        assert!(
            verify(
                &format!("{patched}\n<!-- latte:block extra -->\ntext\n<!-- latte:end -->"),
                &m,
                &d
            )
            .is_err()
        );
    }

    #[test]
    fn paragraph_receipts_follow_only_the_evidence_seen_by_each_group() {
        let (m, mut d) = fixture();
        let mut receipt = json!({"_blocks":{"evidence":{"local":"same", "full":"upstream-v1"}}});
        let first = receipts(&receipt, &d, &m).unwrap();
        receipt["_blocks"]["paragraphs"] = first.clone();
        check_receipts(&receipt, &d, &m).unwrap();
        receipt["_blocks"]["evidence"]["full"] = json!("upstream-v2");
        assert!(check_receipts(&receipt, &d, &m).is_err());
        let next = receipts(&receipt, &d, &m).unwrap();
        let rows = &next["entries"];
        for (id, row) in first["entries"].as_object().unwrap() {
            assert_eq!(
                row != &rows[id],
                matches!(id.as_str(), "introduction" | "recap")
            );
        }
        d.answer.push('。');
        let changed = receipts(&receipt, &d, &m).unwrap();
        for (id, row) in rows.as_object().unwrap() {
            assert_eq!(row != &changed["entries"][id], id == "answer");
        }
        d.notes.insert(42, "变更注释".into());
        let notes = receipts(&receipt, &d, &m).unwrap();
        assert_eq!(notes["entries"]["notes.43"], rows["notes.43"]);
        assert_ne!(notes["entries"]["example_reason"], rows["example_reason"]);
    }

    #[test]
    fn guard_refuses_invisible_progress_and_unrelated_mutations() {
        let (m, before) = fixture();
        let (_, mut after) = fixture();
        let check =
            |d: &Draft, key: &str| check_patch(&before, d, &m, &[key.into()], &BTreeSet::new());
        after.example_input = format!("coverage.condition：{}", before.example_input);
        assert!(check(&after, "example_input").is_err());
        after.example_input = before.example_input.clone();
        after.recap.push('。');
        assert!(check(&after, "recap").is_ok());
        after.notes.insert(42, "changed".into());
        assert!(check(&after, "recap").is_err());
    }
}
