//! Additional path obligations are pinned with the survey. Resolve locations
//! from the same call index as the blueprint, never from model line numbers.
use super::*;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Checkpoint {
    key: String,
    after: Vec<String>,
    before: Option<String>,
    split: Option<[String; 3]>,
    lead: Option<[String; 2]>,
    calls: Vec<[String; 2]>,
    #[serde(default)]
    result: bool,
    #[serde(default)]
    synthesis: bool,
    title: String,
    question: String,
    condition: String,
    observe: String,
}

impl Checkpoint {
    pub(super) fn edges(&self) -> impl Iterator<Item = &[String; 2]> {
        self.lead.iter().chain(&self.calls)
    }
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

pub(in crate::code2book) fn expand(
    cwd: &Path,
    survey: &Survey,
    outline: &mut Outline,
    stages: &mut BTreeMap<String, Vec<String>>,
    fixed: &mut BTreeMap<String, Coverage>,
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
        let after = c
            .after
            .iter()
            .map(|name| owner(survey, outline, name))
            .collect::<Result<Vec<_>, _>>()?;
        let anchor = after.last().ok_or("补充路径缺少先修文章")?;
        let before = c
            .before
            .as_deref()
            .map(|name| owner(survey, outline, name))
            .transpose()?;
        let mut spans = c.calls.iter().map(resolve).collect::<Result<Vec<_>, _>>()?;
        if spans.is_empty()
            || spans.len() > MAX_SUPPORTING_SOURCES + 1
            || stages.contains_key(&c.key)
        {
            return Err(format!("无效的路径节点 {}", c.key));
        }
        // A follow-up outcome supersedes the provisional graph leaf.
        if c.result && !c.synthesis {
            if let Some(labels) = stages.get_mut(anchor).filter(|s| s.len() > 1) {
                labels.retain(|label| label != "result");
                if let Some(case) = fixed.get_mut(anchor) {
                    case.stages.clone_from(labels);
                }
            }
        }
        let mut labels = vec!["state".to_owned()];
        if c.result {
            labels.push("result".into());
        }
        let article = Article {
            key: c.key.clone(),
            title: c.title.clone(),
            question: c.question.clone(),
            source: spans.remove(0),
            supporting_sources: spans,
            write_after: Some(if c.synthesis { after.clone() } else { vec![] }),
            after: after.clone(),
            coverage: None,
        };
        let chapters = &mut outline.parts.first_mut().ok_or("缺少编")?.chapters;
        let chapter = chapters
            .iter_mut()
            .find(|ch| ch.articles.iter().any(|a| &a.key == anchor))
            .ok_or("路径节点缺少所属章节")?;
        let index = chapter
            .articles
            .iter()
            .position(|a| &a.key == anchor)
            .ok_or("缺少先修节点")?;
        if let Some(edge) = &c.lead {
            chapter.articles[index]
                .supporting_sources
                .push(resolve(edge)?);
        }
        if c.synthesis {
            chapters.push(Chapter {
                key: format!("ch-{}", chapters.len() + 1),
                title: c.title.clone(),
                goal: c.question.clone(),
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
    Ok(())
}

// The review menu and the final gate must agree on which result
// obligations cannot be removed by editing a stage label.
pub(in crate::code2book) fn results(
    survey: &Survey,
    outline: &Outline,
) -> Result<BTreeSet<String>, String> {
    let mut keys = BTreeSet::new();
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
    if active(survey).is_empty() {
        return Ok(());
    }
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
        for name in &c.after {
            let id = owner(survey, outline, name)?;
            if !a.after.contains(&id)
                || (c.synthesis && !a.write_after.as_ref().unwrap_or(&a.after).contains(&id))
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
        let mut evidence = c.calls.iter().map(|edge| (a, edge)).collect::<Vec<_>>();
        if let Some(edge) = &c.lead {
            let key = owner(survey, outline, c.after.last().ok_or("缺少调用入口")?)?;
            let parent = outline_articles(outline)
                .find(|b| b.key == key)
                .ok_or("缺少调用入口")?;
            evidence.push((parent, edge));
        }
        for (target, [from, to]) in evidence {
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
    #[ignore = "requires LATTE_CHECKOUT pointing to a pinned jemalloc checkout"]
    fn pinned_default_operation() {
        let path = std::env::var("LATTE_CHECKOUT").unwrap();
        let cwd = Path::new(&path);
        let raw = survey_pinned(cwd, "").unwrap();
        let survey: Survey = decode(&raw).unwrap();
        let (prompt, decoder) = records::graph_planner(cwd, &raw).unwrap();
        let guide: Vec<Value> = serde_json::from_str(prompt.lines().last().unwrap()).unwrap();
        let rows = guide.iter().enumerate().map(|(i,r)| json!({"record":r["record"],"title":format!("检查第{i}步"),"text":format!("第{i}步有哪些结果？")})).collect::<Vec<_>>();
        let mut draft = records::Draft::start(cwd, &decoder(&rows).unwrap().to_string(), &raw)
            .unwrap()
            .unwrap();
        assert!(draft.advance_fixed().unwrap());
        let mut outline: Outline = decode(&draft.finish().unwrap()).unwrap();
        validate_outline(cwd, &survey, &mut outline, &EvidenceInventory::default()).unwrap();
        check(&survey, &outline).unwrap();
        let result = outline_articles(&outline).last().unwrap();
        let code = excerpt(cwd, &survey.revision, &result.source).unwrap();
        assert!(code.iter().any(|line| line.contains("return ret;")));
        assert_eq!(outline_articles(&outline).count(), 14);
        assert_eq!(
            outline.parts[0]
                .chapters
                .iter()
                .map(|ch| ch.articles.len())
                .collect::<Vec<_>>(),
            [3, 5, 5, 1]
        );
        let removed = outline.parts[0].chapters[0].articles[2]
            .supporting_sources
            .pop()
            .unwrap();
        assert!(validate(&survey, &outline).is_err());
        outline.parts[0].chapters[0].articles[2]
            .supporting_sources
            .push(removed);
        outline.parts[0].chapters.last_mut().unwrap().articles[0].write_after = Some(vec![]);
        assert!(check(&survey, &outline).is_err());
    }
}
