//! Preserve explicitly requested per-article examples across draft and revision.
//! Only the survey supplies requirements. A model's promise cannot replace them.
use super::*;
use crate::workflow::revision::{Issue, Rejection};
use article_contract::primary_call::{arguments, calls};

fn separate_titles(topic: &str) -> bool {
    let text = topic.to_ascii_lowercase();
    text.split(['。', '！', '？', ';', '；', '\n'])
        .any(|sentence| {
            let words = sentence
                .split(|c: char| !c.is_ascii_alphabetic())
                .collect::<HashSet<_>>();
            let titles =
                sentence.contains("标题") || words.contains("title") || words.contains("titles");
            let separate = ["每篇", "各篇", "分别", "各写"]
                .iter()
                .any(|m| sentence.contains(m))
                || words.contains("each")
                || words.contains("separate");
            titles
                && separate
                && ![
                    "不要",
                    "无需",
                    "不必",
                    "例如",
                    "比如",
                    "不用",
                    "do not",
                    "don't",
                    "for example",
                ]
                .iter()
                .any(|marker| sentence.contains(marker))
        })
}

fn format_call(name: &str, values: &[i64]) -> String {
    format!(
        "{name}({})",
        values
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

// A lesson can demonstrate a literal call at the caller's own source row.
// Mere mentions in comments, supporting material or prose are insufficient.
fn cites_invocation(raw: &str, src: &Source, name: &str, args: &[i64]) -> Option<bool> {
    let sites = symbols::index(graph_language(&src.path).ok()?, raw).ok()?;
    let owner = defining_site(&sites, src)?;
    Some(sites.iter().any(|site| {
        site.name == name
            && owner.contains_call(site)
            && src.start <= site.start
            && site.end <= src.end
            && site
                .call_expression(raw)
                .and_then(|expr| expr.strip_prefix(name))
                .and_then(|rest| rest.trim_start().strip_prefix('('))
                .and_then(arguments)
                .as_deref()
                == Some(args)
    }))
}

pub(super) fn condition_error(
    topic: &str,
    name: &str,
    title: &str,
    condition: &str,
) -> Option<String> {
    if !identifier(name) || !condition.contains('(') || !separate_titles(topic) {
        return None;
    }
    let mut titles = calls(name, title);
    let args = arguments(titles.next()?)?;
    if titles.next().is_some() || !calls(name, topic).filter_map(arguments).any(|a| a == args) {
        return None;
    }
    let other = calls(name, condition)
        .filter_map(arguments)
        .find(|a| *a != args)?;
    Some(format!(
        "主实验指定调用为 {}，条件却使用了 {}，请核对主例与对照",
        format_call(name, &args),
        format_call(name, &other)
    ))
}

pub(in crate::code2book) fn validate(
    cwd: &Path,
    survey: &Survey,
    outline: &Outline,
) -> Result<(), Rejection> {
    if !survey.topic.contains('(') || !separate_titles(&survey.topic) {
        return Ok(());
    }
    let mut lines = ReferenceLines::new(Some(cwd));
    for (name, defs) in indexed_definitions(survey) {
        if defs.len() != 1 || !identifier(name) {
            continue;
        }
        let required = calls(name, &survey.topic)
            .filter_map(arguments)
            .collect::<BTreeSet<_>>();
        if required.is_empty() {
            continue;
        }
        let mut missing = required.clone();
        let mut candidates = Vec::new();
        let mut row = 0;
        for part in &outline.parts {
            row += 1;
            for chapter in &part.chapters {
                row += 1;
                for article in &chapter.articles {
                    row += 1;
                    let mut mentions = calls(name, &article.title);
                    let Some(args) = mentions.next().and_then(arguments) else {
                        continue;
                    };
                    if mentions.next().is_some() {
                        continue;
                    }
                    let src = &article.source;
                    if src.symbol != name || src.path != defs[0].0 {
                        if !required.contains(&args)
                            || !survey.files.contains_key(&src.path)
                            || lines
                                .pinned(cwd, survey, &src.path)
                                .ok()
                                .and_then(|raw| cites_invocation(raw, src, name, &args))
                                != Some(true)
                        {
                            continue;
                        }
                    }
                    if !required.contains(&args) {
                        candidates.push((row, article, args));
                        continue;
                    }
                    missing.remove(&args);
                }
            }
        }
        if missing.is_empty() {
            continue;
        }
        let examples = missing
            .iter()
            .map(|args| format_call(name, args))
            .collect::<Vec<_>>()
            .join("、");
        let message = format!(
            "用户指定的独立示例缺少 {examples}。每个调用须在对应源码文章的标题中单独出现，主实验须使用相同参数。"
        );
        // A missing article is a structural change. Only target a specific
        // record when exactly one unexpected input can explain the omission.
        if let [(index, article, other)] = candidates.as_slice() {
            if missing.len() == 1 {
                let message = format!(
                    "{message}请核对文章 {} 的 {}，同步修正问题和全书目标。",
                    article.key,
                    format_call(name, other)
                );
                let mut issues = Vec::new();
                for (path, text) in [
                    (format!("/records/{index}/title"), &article.title),
                    (format!("/records/{index}/question"), &article.question),
                    ("/records/0/promise".into(), &outline.promise),
                ] {
                    if calls(name, text)
                        .filter_map(arguments)
                        .any(|args| args == *other)
                    {
                        issues.push(Issue {
                            path,
                            code: "requested_example".into(),
                            message: message.clone(),
                        });
                    }
                }
                return Err(Rejection { message, issues });
            }
        }
        return Err(message.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(topic: &str, first: &str, second: &str) -> Result<(), Rejection> {
        let survey: Survey =
            serde_json::from_value(json!({"topic":topic,"revision":"r","format":"md",
            "files":{"app.c":{"result":{"definitions":[{"symbol":"pick"}]}}}}))
            .unwrap();
        let article = |id, title: &str| {
            json!({"key":id,"title":title,"question":title,
            "source":{"path":"app.c","symbol":"pick","start":1,"end":5}})
        };
        let outline = serde_json::from_value(json!({"title":"书","promise":second,
            "parts":[{"title":"编","goal":"目标","chapters":[{"key":"start","title":"章","goal":"目标",
            "articles":[article("one",first),article("two",second)]}]}]})).unwrap();
        validate(Path::new("."), &survey, &outline)
    }

    #[test]
    fn only_a_visible_literal_invocation_can_stand_in_for_the_definition() {
        let raw = "int main(void) { /* pick(8,9) */\n return pick(8,7);\n}";
        let mut src = Source {
            path: "app.c".into(),
            symbol: "main".into(),
            start: 1,
            end: 3,
            definition: None,
        };
        assert_eq!(cites_invocation(raw, &src, "pick", &[8, 7]), Some(true));
        assert_eq!(cites_invocation(raw, &src, "pick", &[8, 9]), Some(false));
        src.end = 1;
        assert_eq!(cites_invocation(raw, &src, "pick", &[8, 7]), Some(false));
    }

    #[test]
    fn primary_condition_matches_requested_title() {
        let check =
            |condition| condition_error("每篇标题写 pick(8,9)", "pick", "pick(8, 9)", condition);
        assert!(check("运行 pick(8,11)").is_some());
        assert!(check("运行 pick(8, 9)").is_none());
        assert!(check("观察 helper(9,8)").is_none());
    }

    #[test]
    fn exact_inputs_survive_draft_reordering_but_not_substitution() {
        let topic = "分别推演 pick(8,7) 和 pick(8,9)，每篇标题写出对应的一个调用";
        check(topic, "pick(8, 9)", "推演 pick (8,7)").unwrap();
        let err = check(topic, "pick(8,7)", "pick(8,11)").unwrap_err();
        assert!(err.message.contains("pick(8, 9)"));
        assert_eq!(
            err.issues
                .iter()
                .map(|i| i.path.as_str())
                .collect::<Vec<_>>(),
            [
                "/records/4/title",
                "/records/4/question",
                "/records/0/promise"
            ]
        );
        for other in [
            "pick(9,8)",
            "pick(8,7)",
            "pick(8,09)",
            "repick(8,9)",
            "obj.pick(8,9)",
            "pick(8,9) 与 pick(8,7)",
        ] {
            assert!(check(topic, "pick(8,7)", other).is_err());
        }
        check("解释 pick(8,7) 和 pick(8,9)", "概览", "对照").unwrap();
        check("分别解释 pick(8,7)，不要在标题中写参数", "概览", "对照").unwrap();
    }
}
