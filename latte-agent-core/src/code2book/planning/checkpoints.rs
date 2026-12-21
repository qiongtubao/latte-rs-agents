//! Additional path obligations are pinned with the survey. Resolve locations
//! from the same call index as the blueprint, never from model line numbers.
use super::*;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Checkpoint {
    key: String,
    #[serde(default)]
    after: Vec<String>,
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

impl Checkpoint {
    pub(super) fn edges(&self) -> impl Iterator<Item = &[String; 2]> {
        self.lead.iter().chain(&self.calls)
    }
}

pub(super) fn resolve_paths(
    route: &mut Route,
    nodes: &[Node],
    names: &BTreeMap<&str, Vec<usize>>,
) -> Result<(), String> {
    if route.checkpoints.is_empty() {
        return Ok(());
    }
    let groups = blueprint::default_groups(route).ok_or("默认路径入口不唯一")?;
    let mut exits = blueprint::exits(&groups, false);
    for c in &mut route.checkpoints {
        if c.calls.is_empty() {
            let (Some([_, start]), Some(end)) = (&c.lead, &c.before) else {
                return Err(format!("{} 缺少路径端点", c.key));
            };
            c.calls = inference::bridge(nodes, names, start, end)
                .ok_or_else(|| format!("无法确认唯一短路径 {start} → {end}"))?;
        }
        if c.synthesis && c.after.is_empty() {
            c.after = exits.iter().cloned().collect();
        } else if c.result && !c.synthesis {
            if let Some(last) = c.after.last() {
                exits.remove(last);
            }
            exits.insert(c.key.clone());
        }
    }
    Ok(())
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
        let (title, question) = match copy.get(&c.key) {
            Some([title, question]) => (title, question),
            None if !c.title.is_empty() => (&c.title, &c.question),
            _ => return Err(format!("目录缺少 {}", c.key)),
        };
        let article = Article {
            key: c.key.clone(),
            title: title.clone(),
            question: question.clone(),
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
    Ok(())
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
        let Some([from, to]) = &c.lead else { continue };
        let sites = call_sites(&defs, from, to);
        let Some(page) = outline_articles(outline).find(|a| a.key == c.key) else {
            continue;
        };
        let keys = outline_articles(outline)
            .take_while(|a| a.key != c.key)
            .filter(|a| page.after.contains(&a.key) || cites_call(a, from, &sites))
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
        // Replay the two long ranges from a failed revision against the
        // real graph. The original call remains primary and the reviewer
        // receives the full prefix and helper body from the same commit.
        let original = encode(&outline).unwrap();
        let receipt = json!({"status":"revise","reason":"补充证据","scope":["refill-return"],
            "issues":[{"target":"articles.refill-return.supporting_sources","requirement":"核对补货调用的返回值"}]});
        let (review, _) = parse_review(&receipt.to_string(), &original, None).unwrap();
        let patch = json!({"articles":[{"key":"refill-return",
            "source":{"path":"src/arena.c","symbol":"arena_cache_bin_fill_small","start":1338,"end":1402},
            "supporting_sources":[
                {"path":"src/arena.c","symbol":"arena_slab_reg_alloc_batch","start":437,"end":452},
                {"path":"src/arena.c","symbol":"arena_cache_bin_fill_small","start":1454,"end":1477},
                {"path":"src/tcache.c","symbol":"tcache_alloc_small_hard","start":228,"end":244},
                {"path":"include/jemalloc/internal/cache_bin.h","symbol":"cache_bin_finish_fill","start":581,"end":591},
                {"path":"include/jemalloc/internal/cache_bin.h","symbol":"cache_bin_alloc_impl","start":347,"end":391}
            ]}]});
        let apply = |patch: &Value| review.apply(cwd, &original, &raw, &patch.to_string(),
            &EvidenceInventory::default(), None);
        let revised = apply(&patch).unwrap();
        let updated: Outline = decode(&revised).unwrap();
        let a = outline_articles(&updated).find(|a| a.key == "refill-return").unwrap();
        assert_eq!((a.source.start, a.source.end), (1379, 1402));
        let mut evidence = BTreeMap::new();
        seed_revised_evidence(cwd, &survey.revision, &revised, None, &mut evidence).unwrap();
        let pages = evidence["$supplemental"]["refill-return"].as_array().unwrap();
        assert_eq!(pages.len(), 4);
        for (symbol, start, end) in [("arena_cache_bin_fill_small", 1338, 1378),
                                     ("cache_bin_alloc_impl", 347, 391)] {
            let lines = pages.iter().filter(|p| p["source"]["symbol"] == symbol)
                .flat_map(|p| {
                    let s: Source = serde_json::from_value(p["source"].clone()).unwrap();
                    assert!(validate_citation_range(&s).is_ok());
                    assert_eq!(p["code"], json!(excerpt(cwd, &survey.revision, &s).unwrap()));
                    s.start..=s.end
                }).collect::<Vec<_>>();
            assert_eq!(lines, (start..=end).collect::<Vec<_>>());
        }
        let mut crossed = patch.clone();
        crossed["articles"][0]["source"]["start"] = json!(1324);
        assert!(apply(&crossed).is_err());
        let receipt = json!({"status":"revise","reason":"核实入口","scope":["lesson-1"],
            "issues":[{"target":"articles.lesson-1.supporting_sources","requirement":"补充回调签名"}]});
        let (review, _) = parse_review(&receipt.to_string(), &original, None).unwrap();
        let entry = json!({"articles":[{"key":"lesson-1",
            "source":{"path":"src/jemalloc.c","symbol":"je_malloc","start":2786,"end":2818},
            "add_sources":[
                {"path":"src/jemalloc.c","symbol":"malloc_default","start":2698,"end":2711},
                {"path":"src/jemalloc.c","symbol":"je_malloc","start":2819,"end":2822}
            ]}]});
        let revised = review.apply(cwd, &original, &raw, &entry.to_string(),
            &EvidenceInventory::default(), None).unwrap();
        let updated: Outline = decode(&revised).unwrap();
        assert_eq!(pinned_entry(&survey, &updated), Some("lesson-1"));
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
