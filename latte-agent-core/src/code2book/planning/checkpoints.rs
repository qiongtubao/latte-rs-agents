//! Additional path obligations are pinned with the survey. Resolve locations
//! from the same call index as the blueprint, never from model line numbers.
use super::*;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Checkpoint {
    key: String,
    #[serde(default)]
    after: Vec<String>,
    // Only consumers of approved results need to wait for other writers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    statements: Vec<[String; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sites: Vec<Source>,
    #[serde(default)]
    pinned_experiment: bool,
    before: Option<String>,
    split: Option<[String; 3]>,
    lead: Option<[String; 2]>,
    #[serde(default)]
    calls: Vec<[String; 2]>,
    #[serde(default)]
    result: bool,
    #[serde(default)]
    synthesis: bool,
    #[serde(default)]
    title: String,
    #[serde(default)]
    question: String,
    condition: String,
    observe: String,
}

pub(in crate::code2book) fn copy_guide(survey: &Survey) -> Vec<Value> {
    active(survey)
        .iter()
        .filter(|c| c.title.is_empty())
        .map(|c| {
            json!({
                "record":c.key, "calls":c.calls, "condition":c.condition, "observe":c.observe,
                "after":c.after, "synthesis":c.synthesis
            })
        })
        .collect()
}

fn owner(survey: &Survey, outline: &Outline, name: &str) -> Result<String, String> {
    let mut matches = outline_articles(outline).filter(|a| {
        a.key == name || (a.source.symbol == name && !active(survey).iter().any(|c| c.key == a.key))
    });
    match (matches.next(), matches.next()) {
        (Some(a), None) => Ok(a.key.clone()),
        _ => Err(format!("路径节点 {name} 缺少唯一文章")),
    }
}

fn active(survey: &Survey) -> &[Checkpoint] {
    if survey.prior_outline.is_some() || survey.migration.is_some() {
        return &[];
    }
    survey
        .route
        .as_ref()
        .map_or(&[], |r| r.checkpoints.as_slice())
}

// The reviewer and final validator share this policy. A fixed observation
// cannot be sent back to the writer as an editable text field.
pub(in crate::code2book) fn pinned_experiments(survey: &Survey) -> impl Iterator<Item = &str> {
    active(survey).iter().filter(|c| c.pinned_experiment).map(|c| c.key.as_str())
}

pub(in crate::code2book) fn expand(
    cwd: &Path,
    survey: &Survey,
    outline: &mut Outline,
    stages: &mut BTreeMap<String, Vec<String>>,
    fixed: &mut BTreeMap<String, Coverage>,
    copy: &BTreeMap<String, [String; 2]>,
) -> Result<(), String> {
    if active(survey).is_empty() {
        return Ok(());
    }
    let defs = indexed_definitions(survey);
    let resolve = |[from, to]: &[String; 2]| {
        blueprint::excerpts(cwd, survey, &defs, from, &[to])
            .and_then(|mut spans| spans.pop())
            .ok_or_else(|| format!("固定版本缺少唯一调用证据 {from} → {to}"))
    };
    for c in active(survey) {
        let mut after = c
            .after
            .iter()
            .map(|name| owner(survey, outline, name))
            .collect::<Result<Vec<_>, _>>()?;
        // For a result with intervening checks, the first predecessor
        // owns the original exit and the last anchors the insertion.
        let outcome = after.first().cloned().ok_or("补充路径缺少先修文章")?;
        let anchor = after.last().cloned().ok_or("补充路径缺少先修文章")?;
        let mut write_after = if c.synthesis { after.clone() } else { vec![] };
        for name in &c.inputs {
            let input = owner(survey, outline, name)?;
            if !after.contains(&input) {
                after.push(input.clone());
            }
            if !write_after.contains(&input) {
                write_after.push(input);
            }
        }
        let before = c
            .before
            .as_deref()
            .map(|name| owner(survey, outline, name))
            .transpose()?;
        let mut spans = c.calls.iter().map(resolve).collect::<Result<Vec<_>, _>>()?;
        for site in &c.sites {
            if spans.iter().any(|s| s.covers_citation(site)) {
                continue;
            }
            let def = site.definition.as_ref().ok_or("语句缺少定义范围")?;
            spans.push(Source {
                start: site.start.saturating_sub(4).max(def.start),
                end: (site.end + 12).min(def.end),
                ..site.clone()
            });
        }
        if spans.is_empty()
            || !within_support_budget(&spans[1..])
            || stages.contains_key(&c.key)
        {
            return Err(format!("无效的路径节点 {}", c.key));
        }
        // A follow-up outcome supersedes the provisional graph leaf.
        if c.result && !c.synthesis {
            if let Some(labels) = stages.get_mut(&outcome).filter(|s| s.len() > 1) {
                labels.retain(|label| label != "result");
                if let Some(case) = fixed.get_mut(&outcome) {
                    case.stages.clone_from(labels);
                }
            }
        }
        let mut labels = vec!["state".to_owned()];
        if c.result {
            labels.push("result".into());
        }
        let (title, question) = match copy.get(&c.key) {
            Some([title, question]) => (title, question),
            None if !c.title.is_empty() => (&c.title, &c.question),
            _ => return Err(format!("目录缺少 {}", c.key)),
        };
        let article = Article {
            topic: None,
            reader: None,
            key: c.key.clone(),
            title: title.clone(),
            question: question.clone(),
            source: spans.remove(0),
            supporting_sources: spans,
            write_after: Some(write_after),
            after: after.clone(),
            coverage: None,
        };
        let chapters = &mut outline.parts.first_mut().ok_or("缺少编")?.chapters;
        let chapter = chapters
            .iter_mut()
            .find(|ch| ch.articles.iter().any(|a| a.key == anchor))
            .ok_or("路径节点缺少所属章节")?;
        let index = chapter
            .articles
            .iter()
            .position(|a| a.key == anchor)
            .ok_or("缺少先修节点")?;
        if let Some(edge) = &c.lead {
            // Attribute the callback body to the earlier article that
            // passes it, leaving the branch's citation slots for its guards.
            let mut owners = chapter.articles[..index]
                .iter()
                .enumerate()
                .filter(|(_, row)| {
                    row.supporting_sources.len() < MAX_SUPPORTING_SOURCES
                        && excerpt(cwd, &survey.revision, &row.source).is_ok_and(|lines| {
                            lines
                                .iter()
                                .any(|line| tokens(line).contains(edge[0].as_str()))
                        })
                });
            let pos = match (owners.next(), owners.next()) {
                (Some((i, _)), None) => i,
                _ => index,
            };
            chapter.articles[pos]
                .supporting_sources
                .push(resolve(edge)?);
            let parent = &mut chapter.articles[index];
            if parent.supporting_sources.len() < MAX_SUPPORTING_SOURCES {
                let mut spans: Vec<_> = sources(parent)
                    .filter(|s| s.symbol == parent.source.symbol && s.path == parent.source.path)
                    .collect();
                spans.sort_by_key(|s| s.start);
                if let Some(first) = spans.first() {
                    if let Some(def) = &first.definition {
                        let start = def.start;
                        let end = first.start.saturating_sub(1);
                        if start <= end && end - start < MAX_EXCERPT {
                            let prefix = Source {
                                start,
                                end,
                                ..(*first).clone()
                            };
                            parent.supporting_sources.push(prefix);
                        }
                    }
                }
            }
        }
        if c.synthesis {
            chapters.push(Chapter {
                key: format!("ch-{}", chapters.len() + 1),
                title: title.clone(),
                goal: question.clone(),
                articles: vec![article],
            });
        } else {
            chapter.articles.insert(index + 1, article);
            if let Some([head, tail, goal]) = &c.split {
                let articles = chapter.articles.split_off(index + 2);
                if articles.is_empty() {
                    return Err(format!("{} 后没有可独立成章的分支", c.key));
                }
                chapter.title.clone_from(head);
                let current = chapter.key.clone();
                let pos = chapters
                    .iter()
                    .position(|ch| ch.key == current)
                    .ok_or("缺少分章位置")?;
                chapters.insert(
                    pos + 1,
                    Chapter {
                        key: format!("ch-{}", chapters.len() + 1),
                        title: tail.clone(),
                        goal: goal.clone(),
                        articles,
                    },
                );
            }
        }
        if let Some(next) = before {
            let target = chapters
                .iter_mut()
                .flat_map(|ch| &mut ch.articles)
                .find(|a| a.key == next)
                .ok_or("缺少路径下游文章")?;
            target.after.push(c.key.clone());
        }
        stages.insert(c.key.clone(), labels.clone());
        fixed.insert(
            c.key.clone(),
            Coverage {
                stages: labels,
                condition: c.condition.clone(),
                observe: c.observe.clone(),
                case_id: None,
                expected: None,
                contrast: None,
            },
        );
    }
    number_titles(survey, outline);
    Ok(())
}

// The model sees provisional chapter slots. Number only after the graph has
// inserted checkpoints and split chapters. Never renumber article keys.
pub(in crate::code2book) fn number_titles(survey: &Survey, outline: &mut Outline) {
    if active(survey).is_empty() {
        return;
    }
    static PREFIX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:(?:第\s*[0-9一二三四五六七八九十百]+\s*[章节篇]|[0-9]+(?:[.．][0-9]+)+[节章]?)(?:[\s、:：.．-]+|$))+").unwrap()
    });
    let label = |title: &str| {
        let clean = PREFIX.replace(title.trim(), "");
        if clean.is_empty() { title.trim().to_owned() } else { clean.into_owned() }
    };
    for (i, chapter) in outline.parts.iter_mut().flat_map(|p| &mut p.chapters).enumerate() {
        let n = i + 1;
        chapter.title = format!("第 {n} 章　{}", label(&chapter.title));
        for (j, article) in chapter.articles.iter_mut().enumerate() {
            let text = label(&article.title);
            let title = format!("{n}.{}　{text}", j + 1);
            article.title = if fits_board_title(&article.key, &title) { title } else { text };
        }
    }
}

// A callback handoff may be cited by an earlier page than the branch
// immediately preceding this path. Include both without changing its scope.
pub(in crate::code2book) fn handoffs(
    survey: &Survey,
    outline: &Outline,
) -> BTreeMap<String, Vec<String>> {
    let mut inputs = BTreeMap::new();
    if active(survey).is_empty() {
        return inputs;
    }
    let defs = indexed_definitions(survey);
    for c in active(survey) {
        let lead = c.lead.as_ref().map(|[from, to]| (from, call_sites(&defs, from, to)));
        let Some(page) = outline_articles(outline).find(|a| a.key == c.key) else {
            continue;
        };
        if lead.is_none() && c.inputs.is_empty() {
            continue;
        }
        let keys = outline_articles(outline)
            .take_while(|a| a.key != c.key)
            .filter(|a| page.writing_dependencies().contains(&a.key)
                || lead.as_ref().is_some_and(|(from, sites)|
                    page.after.contains(&a.key) || cites_call(a, from, sites)))
            .map(|a| a.key.clone())
            .collect();
        inputs.insert(c.key.clone(), keys);
    }
    inputs
}

// The review menu and the final gate must agree on which result
// obligations cannot be removed by editing a stage label.
pub(in crate::code2book) fn results(
    survey: &Survey,
    outline: &Outline,
) -> Result<BTreeSet<String>, String> {
    let mut keys = inference::results(survey, outline)?;
    for c in active(survey) {
        if c.result {
            keys.insert(c.key.clone());
        }
        if c.synthesis {
            for name in &c.after {
                keys.insert(owner(survey, outline, name)?);
            }
        }
    }
    Ok(keys)
}

pub(super) fn validate(survey: &Survey, outline: &Outline) -> Result<(), String> {
    operation::validate(survey, outline)?;
    inference::validate(survey, outline)?;
    for key in results(survey, outline)? {
        if !outline_articles(outline).any(|a| {
            a.key == key
                && a.coverage
                    .as_ref()
                    .is_some_and(|v| v.stages.iter().any(|s| s == "result"))
        }) {
            return Err(format!("{key} 缺少路径结果"));
        }
    }
    let defs = indexed_definitions(survey);
    for c in active(survey) {
        let a = outline_articles(outline)
            .find(|a| a.key == c.key)
            .ok_or_else(|| format!("缺少路径节点 {}", c.key))?;
        if c.pinned_experiment && !a.coverage.as_ref().is_some_and(|v|
            v.condition == c.condition && v.observe == c.observe && v.contrast.is_none()
        ) {
            return Err(format!("{} 固定实验的条件或观察目标被改写", c.key));
        }
        if c.sites.len() != c.statements.len() {
            return Err(format!("{} 固定语句定位不完整", c.key));
        }
        for site in &c.sites {
            if !sources(a).any(|s| s.covers_citation(site)) {
                return Err(format!("{} 缺少 {} 的固定语句证据", c.key, site.symbol));
            }
        }
        for name in c.after.iter().chain(&c.inputs) {
            let id = owner(survey, outline, name)?;
            if !a.after.contains(&id)
                || ((c.synthesis || c.inputs.contains(name)) && !a.writing_dependencies().contains(&id))
            {
                return Err(format!("{} 缺少依赖 {id}", c.key));
            }
        }
        if let Some(next) = &c.before {
            let id = owner(survey, outline, next)?;
            if !outline_articles(outline).any(|b| b.key == id && b.after.contains(&c.key)) {
                return Err(format!("{id} 缺少先修 {}", c.key));
            }
        }
        if let Some([from, to]) = &c.lead {
            let sites = call_sites(&defs, from, to);
            if !outline_articles(outline)
                .take_while(|b| b.key != a.key)
                .any(|b| cites_call(b, from, &sites))
            {
                return Err(format!("{} 之前缺少入口 {from} → {to}", a.key));
            }
        }
        for [from, to] in &c.calls {
            let target = a;
            let sites = call_sites(&defs, from, to);
            if !cites_call(target, from, &sites) {
                return Err(format!("{} 未覆盖 {from} → {to}", target.key));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_handoff_survives_revision_and_survey_replay() {
        let mut survey: Survey = serde_json::from_value(json!({
            "revision":"abc", "format":"md", "topic":"测试", "files":{}
        })).unwrap();
        let checkpoint = json!({
            "key":"finish", "after":["start"], "inputs":["start"],
            "pinned_experiment":true, "condition":"输入一个对象", "observe":"比较调用方的返回值",
            "statements":[["finish","return value;"]],
            "sites":[{"symbol":"finish","path":"a.c","start":6,"end":6}]
        });
        survey.route = Some(Route {
            checkpoints: vec![serde_json::from_value(checkpoint).unwrap()],
            ..Default::default()
        });
        let survey: Survey = decode(&encode(&survey).unwrap()).unwrap();
        let mut outline: Outline = serde_json::from_value(json!({
            "title":"书", "promise":"跟踪一次请求", "parts":[{"title":"开始","goal":"验证",
            "chapters":[{"key":"one","title":"入口","goal":"跟踪","articles":[
                {"key":"start","title":"入口","question":"如何调用？",
                 "source":{"path":"a.c","symbol":"start","start":1,"end":3},"after":[]},
                {"key":"finish","title":"返回","question":"如何返回？",
                 "source":{"path":"a.c","symbol":"finish","start":4,"end":6},
                 "after":["start"],"write_after":["start"],
                 "coverage":{"stages":["state"],"condition":"输入一个对象","observe":"比较调用方的返回值"}}
            ]}]}]
        })).unwrap();
        validate(&survey, &outline).unwrap();
        fn last(o: &mut Outline) -> &mut Article { &mut o.parts[0].chapters[0].articles[1] }
        last(&mut outline).write_after = Some(vec![]);
        assert!(validate(&survey, &outline).unwrap_err().contains("缺少依赖"));
        last(&mut outline).write_after = None;
        last(&mut outline).source.end = 5;
        assert!(validate(&survey, &outline).unwrap_err().contains("固定语句"));
        last(&mut outline).source.end = 6;
        last(&mut outline).coverage.as_mut().unwrap().observe = "只检查局部变量".into();
        assert!(validate(&survey, &outline).unwrap_err().contains("固定实验"));
    }

    #[test]
    #[ignore = "requires LATTE_CHECKOUT pointing to a local repository"]
    fn pinned_default_operation() {
        let path = std::env::var("LATTE_CHECKOUT").unwrap();
        let raw = survey_pinned(Path::new(&path), "").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let route = survey.route.as_ref().unwrap();
        assert!(route.probes.is_empty() && route.checkpoints.is_empty());
        assert!(route.groups.is_empty() || route.inferred);
        assert!(indexed_definitions(&survey).values().flatten().any(|(_, def)| {
            def["calls"].as_array().is_some_and(|calls| !calls.is_empty())
        }));
    }
}
