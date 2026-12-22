//! A bounded operation starts at a forwarding entry and ends at the
//! dispatcher's returns. A function passed by address is separate evidence,
//! never an assertion that the callback ran.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Lesson {
    chapter: String,
    key: String,
    source: Source,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    supporting_sources: Vec<Source>,
    stages: Vec<String>,
    after: Vec<String>,
    write_after: Vec<String>,
}

struct Span {
    start: usize,
    end: usize,
    branch: bool,
    returns: bool,
}

// Keep the entire statement, including predicate, both arms and result.
// Do not split oversized statements or select one preprocessor arm.
fn spans(n: &Node, raw: &str, forward: Option<&str>) -> Option<Vec<Span>> {
    let lang = graph_language(&n.path).ok()?;
    let tree = symbols::parser_for(lang).ok()?.parse(raw, None)?;
    let sites = symbols::index(lang, raw).ok()?;
    let site = sites.iter().find(|s| {
        s.kind == Kind::Definition && s.name == n.name && s.start == n.start && s.end == n.end
    })?;
    let body = site.syntax_node(&tree)?.child_by_field_name("body")?;
    if body.has_error() {
        return None;
    }
    let mut cursor = body.walk();
    let mut out: Vec<Span> = Vec::new();
    let stmts: Vec<_> = body
        .named_children(&mut cursor)
        .filter(|s| !s.is_extra())
        .collect();
    if let Some(target) = forward {
        let [stmt] = stmts.as_slice() else {
            return None;
        };
        let expr = stmt.named_child(0)?;
        if stmt.kind() != "return_statement"
            || expr.kind() != "call_expression"
            || expr
                .child_by_field_name("function")?
                .utf8_text(raw.as_bytes())
                .ok()?
                != target
        {
            return None;
        }
    }
    for (index, stmt) in stmts.iter().enumerate() {
        let start = stmt.start_position().row + 1;
        let end = stmt.end_position().row + 1;
        if end - start >= MAX_EXCERPT || stmt.kind().starts_with("preproc") {
            return None;
        }
        let branch = matches!(
            stmt.kind(),
            "if_statement" | "if_expression" | "switch_statement"
        );
        let returns = stmt.kind() == "return_statement";
        // Keep the producer of a flag with the following guard if putting
        // it in the current window would strand the guard in the next one.
        let pair_end = stmts
            .get(index + 1)
            .filter(|next| {
                stmt.kind() == "expression_statement"
                    && next.kind() == "if_statement"
                    && next.end_position().row + 1 - start < MAX_EXCERPT
            })
            .map_or(end, |next| next.end_position().row + 1);
        if let Some(prev) = out.last_mut().filter(|s| pair_end - s.start < MAX_EXCERPT) {
            prev.end = end;
            prev.branch |= branch;
            prev.returns |= returns;
        } else {
            if out.last().is_some_and(|s| s.end >= start) {
                return None;
            }
            out.push(Span {
                start,
                end,
                branch,
                returns,
            });
        }
    }
    let first = out.first_mut()?;
    if first.end - n.start < MAX_EXCERPT {
        first.start = n.start;
    }
    let last = out.last_mut()?;
    if n.end - last.start < MAX_EXCERPT {
        last.end = n.end;
    }
    Some(out)
}

pub(super) fn plan(
    entry: &Node,
    dispatch: &Node,
    callback: Option<&Node>,
    sources: &BTreeMap<&String, String>,
) -> Option<Vec<Lesson>> {
    if entry.name == dispatch.name || !inference::production(&dispatch.path) {
        return None;
    }
    let one = spans(entry, sources.get(&entry.path)?, Some(&dispatch.name))?;
    let [wrapper] = one.as_slice() else {
        return None;
    };
    if !wrapper.returns || wrapper.branch {
        return None;
    }
    let body = spans(dispatch, sources.get(&dispatch.path)?, None)?;
    if !body.iter().any(|s| s.branch) || !body.last()?.returns {
        return None;
    }
    let mut lessons = Vec::<Lesson>::new();
    let mut append = |chapter: &str, n: &Node, span: &Span, stages: Vec<String>| {
        let after: Vec<_> = lessons.last().map(|l| l.key.clone()).into_iter().collect();
        let write_after = if span.returns || span.branch || lessons.len() == 1 {
            after.clone()
        } else {
            vec![]
        };
        lessons.push(Lesson {
            supporting_sources: vec![],
            chapter: chapter.into(),
            key: format!("lesson-{}", lessons.len() + 1),
            stages,
            after,
            write_after,
            source: Source {
                path: n.path.clone(),
                symbol: n.name.clone(),
                start: span.start,
                end: span.end,
                definition: Some(Definition {
                    start: n.start,
                    end: n.end,
                }),
            },
        });
    };
    append("ch-1", entry, wrapper, vec!["entry".into()]);
    for span in &body {
        let mut stages = vec![if span.branch { "branch" } else { "state" }.into()];
        if span.returns {
            stages.push("result".into());
        }
        append("ch-1", dispatch, span, stages);
    }
    if let Some(target) = callback {
        if target.name == entry.name || target.name == dispatch.name {
            return None;
        }
        let implementation = spans(target, sources.get(&target.path)?, None)?;
        for span in &implementation {
            let mut stages = vec!["state".into()];
            if span.returns {
                stages.push("result".into());
            }
            append("ch-2", target, span, stages);
        }
    }
    if lessons.len() > 12
        || !lessons
            .iter()
            .any(|l| l.stages.iter().any(|s| s == "state"))
    {
        return None;
    }
    // A single forwarding statement can be preceded by a long declaration
    // and documentation. Prove the whole entry, not just its return line.
    let first = &mut lessons[0];
    let mut line = entry.start;
    while line < first.source.start {
        if first.supporting_sources.len() == MAX_SUPPORTING_SOURCES {
            return None;
        }
        let end = (line + MAX_EXCERPT - 1).min(first.source.start - 1);
        first.supporting_sources.push(Source {
            start: line,
            end,
            ..first.source.clone()
        });
        line = end + 1;
    }
    Some(lessons)
}

pub(super) fn active(survey: &Survey) -> &[Lesson] {
    if survey.topic != DEFAULT_TOPIC || survey.prior_outline.is_some() || survey.migration.is_some()
    {
        return &[];
    }
    survey
        .route
        .as_ref()
        .map_or(&[], |r| r.operation.as_slice())
}

pub(super) fn compile(cwd: &Path, survey: &Survey) -> Option<blueprint::Blueprint> {
    let lessons = active(survey);
    let entry = &lessons.first()?.source.symbol;
    let dispatch = &lessons.get(1)?.source.symbol;
    let title = format!("从 {entry} 到 {dispatch} 的分支与返回");
    let promise =
        format!("从 {entry} 的调用点出发，能对照不同输入，解释 {dispatch} 的分支条件和返回路径。");
    let mut rows = vec![
        json!({"record":"plan","title":title,"promise":promise}),
        json!({"record":"part"}),
    ];
    let mut guide = vec![json!({"record":"part"})];
    let mut chapter = "";
    for lesson in lessons {
        if chapter != lesson.chapter {
            chapter = &lesson.chapter;
            rows.push(json!({"record":"chapter","key":chapter}));
            guide.push(json!({"record":chapter,"function":lesson.source.symbol}));
        }
        // The entry is a single proven return expression. Do not turn
        // comments before it into promises about downstream behavior.
        if lesson.key == lessons[0].key {
            rows.push(json!({"record":"article","key":lesson.key,"source":lesson.source,
                "supporting_sources":lesson.supporting_sources,"stages":lesson.stages,
                "after":lesson.after,"write_after":lesson.write_after,
                "title":format!("{entry} 如何转交给 {dispatch}"),
                "question":format!("{entry} 调用 {dispatch} 时传入哪些实参，又如何返回调用结果？")}));
            continue;
        }
        let evidence = lesson
            .supporting_sources
            .iter()
            .chain(std::iter::once(&lesson.source))
            .map(|s| Some(json!({"source":s, "code":excerpt(cwd,&survey.revision,s).ok()?})))
            .collect::<Option<Vec<_>>>()?;
        guide.push(json!({"record":lesson.key,"stages":lesson.stages,"evidence":evidence}));
        rows.push(json!({"record":"article","key":lesson.key,"source":lesson.source,"supporting_sources":lesson.supporting_sources,"stages":lesson.stages,
            "after":lesson.after,"write_after":lesson.write_after}));
    }
    Some(blueprint::copy_task(survey, rows, guide, &promise))
}

pub(super) fn validate(survey: &Survey, outline: &Outline) -> Result<(), String> {
    let lessons = active(survey);
    if lessons.is_empty() {
        return Ok(());
    }
    if outline.parts.len() != 1 {
        return Err("固定路径只能包含一编".into());
    }
    let mut actual = outline
        .parts
        .iter()
        .flat_map(|p| &p.chapters)
        .flat_map(|c| c.articles.iter().map(move |a| (&c.key, a)));
    for slot in lessons {
        let Some((chapter, a)) = actual.next() else {
            return Err(format!("缺少固定路径文章 {}", slot.key));
        };
        if *chapter != slot.chapter
            || a.key != slot.key
            || a.after != slot.after
            || a.writing_dependencies() != slot.write_after
            || !a.source.covers_citation(&slot.source)
            || slot
                .supporting_sources
                .iter()
                .any(|required| !sources(a).any(|s| s.covers_citation(required)))
            || a.coverage.as_ref().is_none_or(|c| {
                c.stages.len() != slot.stages.len()
                    || !slot.stages.iter().all(|s| c.stages.contains(s))
            })
        {
            return Err(format!(
                "{} 的章节、依赖、源码证据或验收环节与固定路径不符",
                slot.key
            ));
        }
    }
    if actual.next().is_some() {
        return Err("固定路径出现未规划的文章".into());
    }
    Ok(())
}
