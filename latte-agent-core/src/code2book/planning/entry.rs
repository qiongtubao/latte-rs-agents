//! Ground an explicitly named entry in the same revision as the plan.
//! The bounded survey can omit a wrapper even when it includes its file.
use super::*;

pub(in crate::code2book) fn bind(
    cwd: &Path,
    survey: &Survey,
    outline: &mut Outline,
    entry: usize,
) -> Result<(), crate::workflow::revision::Rejection> {
    use crate::workflow::revision::{Issue, Rejection};
    if !operation::active(survey).is_empty() || survey.prior_outline.is_some()
        || survey.migration.is_some()
        || !survey.route.as_ref().is_some_and(|r| r.groups.is_empty())
    {
        return Ok(());
    }
    let Some(first) = outline
        .parts
        .first_mut()
        .and_then(|p| p.chapters.first_mut())
        .and_then(|c| c.articles.get_mut(entry))
    else {
        return Ok(());
    };
    let Some(name) = first
        .title
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .find(|word| identifier(word))
    else {
        return Ok(());
    };
    let same_symbol = first.source.symbol == name;
    if !tokens(&first.question).contains(name)
        || (!same_symbol && tokens(&first.title).contains(first.source.symbol.as_str()))
    {
        return Ok(());
    }
    let reject = |detail: &str| {
        let message = format!("首篇标题和问题指向 {name}，{detail}。请核对首篇主题与入口引文。");
        Rejection {
            issues: ["title", "question", "source"]
                .map(|field| Issue {
                    path: format!("/records/{}/{field}", 3 + entry),
                    code: "entry_call".into(),
                    message: message.clone(),
                })
                .into(),
            message,
        }
    };
    let defs = indexed_definitions(survey);
    let path = match defs.get(name).map(Vec::as_slice) {
        Some([(file, _)]) => *file,
        Some(_) => return Err(reject("调查中存在多个同名定义")),
        None => first.source.path.as_str(),
    };
    // Never broaden paths= or read a path supplied solely by model output.
    if !survey.files.contains_key(path) {
        return Ok(());
    }
    let raw = source_text(cwd, &survey.revision, path)?;
    let sites = symbols::index(graph_language(path)?, &raw)?;
    let mut matching = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == name);
    let Some(def) = matching.next() else {
        // Ordinary prose may contain acronyms or external API names.
        return Ok(());
    };
    if matching.next().is_some() {
        return Err(reject("文件中存在多个同名定义"));
    }
    let mut calls = sites.iter().filter(|s| def.contains_call(s));
    let first_call = calls.next();
    if same_symbol
        && (calls.next().is_some()
            || first_call.is_none_or(|call| {
                first.source.start <= call.start && call.end <= first.source.end
            }))
    {
        return Ok(());
    }
    let mut start = def.start;
    if def.end - def.start >= MAX_EXCERPT {
        // A forwarding wrapper can have a long documentation prefix.
        // Never pick an arbitrary branch in a long multi-call function.
        let Some(call) = first_call.filter(|_| calls.next().is_none()) else {
            return Err(reject("长函数缺少唯一的入口调用点"));
        };
        start = call
            .start
            .saturating_sub(3)
            .max(def.start)
            .min(def.end + 1 - MAX_EXCERPT);
        if call.end >= start + MAX_EXCERPT {
            return Err(reject("调用表达式超出引文预算"));
        }
    }
    let mut source = Source {
        path: path.into(),
        symbol: name.into(),
        start,
        end: def.end.min(start + MAX_EXCERPT - 1),
        definition: None,
    };
    checked_article_source(
        cwd,
        survey,
        &EvidenceInventory::default(),
        &first.key,
        &mut source,
    )?;
    let mut refs = first.supporting_sources.clone();
    refs.retain(|s| !source.covers_citation(s));
    if !source.covers_citation(&first.source) {
        refs.push(first.source.clone());
    }
    if !within_support_budget(&refs) {
        return Err(reject("无法在保留原始引文的同时加入入口定义"));
    }
    first.source = source;
    first.supporting_sources = refs;
    Ok(())
}
