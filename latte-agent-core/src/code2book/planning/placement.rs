//! Schedule content-only gap repairs against the immutable order of existing articles.
use super::*;

pub(in crate::code2book) fn schedule(
    cwd: &Path,
    survey: &Survey,
    outline: &mut Outline,
    items: &mut [Insertion],
) -> Result<(), String> {
    if !items
        .iter()
        .any(|i| matches!(i.position, Position::Automatic))
    {
        return Ok(()); // Legacy patches still use the scoped explicit insertion contract.
    }
    let old: Vec<_> = outline_articles(outline).collect();
    let n = old.len();
    if n == 0 || n + items.len() > MAX_BOOK_ARTICLES {
        return Err("补篇后全书需有 1–24 篇".into());
    }
    if items.iter().any(|i| {
        !matches!(i.position, Position::Automatic) || !i.anchor.is_empty() || i.prerequisite
    }) {
        return Err("自动补篇不能混用手动位置".into());
    }
    let all: Vec<_> = old
        .iter()
        .copied()
        .chain(items.iter().map(|i| &i.article))
        .collect();
    let keys: Vec<_> = all.iter().map(|a| a.key.clone()).collect();
    let defs = indexed_definitions(survey);
    let route = survey.route.as_ref().ok_or("补篇缺少调用图")?;
    let text = format!("{} {} {}", survey.topic, outline.title, outline.promise);
    let mut calls = vec![BTreeSet::new(); all.len()];
    let mut entry = BTreeSet::new();
    for group in route.promised(&text) {
        for [from, to] in &group.edges {
            let sites = call_sites(&defs, from, to);
            let Some(&(path, _)) = sites.first() else {
                continue;
            };
            if route.unresolved.contains(&format!("{from} -> {to}")) {
                continue;
            }
            let owners: Vec<_> = all
                .iter()
                .enumerate()
                .filter(|(_, a)| cites_call(a, from, &sites))
                .map(|(i, _)| i)
                .collect();
            if owners.is_empty() {
                continue;
            }
            let Some(site) =
                verified_call_window(cwd, survey, &defs, path, from, std::iter::once(to.as_str()))
            else {
                continue;
            };
            for i in owners {
                if !sources(all[i]).any(|s| {
                    s.path == site.path
                        && s.symbol == *from
                        && s.start <= site.start
                        && site.end <= s.end
                }) {
                    continue;
                }
                calls[i].insert((from, to));
                if group.entry.as_ref() == Some(from) && i >= n {
                    entry.insert(i);
                }
            }
        }
    }
    let mut deps = vec![BTreeSet::new(); all.len()];
    for (i, edges) in calls.iter().enumerate() {
        for (j, next) in calls.iter().enumerate() {
            if i == j || (i < n && j < n) {
                continue;
            }
            if edges
                .iter()
                .any(|(_, to)| next.iter().any(|(from, _)| to == from))
            {
                deps[j].insert(i);
            }
        }
    }
    if entry.len() > 1 {
        return Err("多个补篇竞争首篇入口".into());
    }
    if let Some(&first) = entry.first() {
        deps[0].insert(first);
    }
    // Propagate the nearest downstream boundary through chains of new
    // articles. An isolated chain cannot establish its own chapter.
    let mut upper: Vec<_> = (0..all.len()).map(|i| (i < n).then_some(i)).collect();
    for _ in 0..items.len() {
        for (i, parents) in deps.iter().enumerate() {
            if let Some(limit) = upper[i] {
                for &parent in parents.iter().filter(|&&j| j >= n) {
                    upper[parent] = Some(upper[parent].map_or(limit, |old| old.min(limit)));
                }
            }
        }
    }
    // A later comparison can cite the caller of an earlier lesson as
    // well as its alternative branch. If it explicitly depends on that
    // lesson, it cannot also be a prerequisite for the missing intermediate
    // step. Discard only that inferred edge, never a submitted dependency.
    for i in n..all.len() {
        let Some(next) = upper[i] else { continue };
        deps[i].retain(|&parent| {
            if parent >= n || parent <= next || !old[parent].after.contains(&keys[next]) {
                return true;
            }
            if !old[parent]
                .coverage
                .as_ref()
                .is_some_and(|c| c.contrast.is_some() && c.stages.iter().any(|s| s == "branch"))
            {
                return true;
            }
            let mut incoming = calls[parent]
                .iter()
                .filter(|(_, to)| calls[i].iter().any(|(from, _)| to == from));
            !incoming.all(|(from, to)| {
                calls[parent]
                    .iter()
                    .any(|(other, target)| other == from && target != to)
            })
        });
    }
    // A branch can precede two existing articles, with the earlier one
    // already a prerequisite of the later one. Inherit only the nearest
    // successor's prerequisites, never the successor itself.
    for (i, a) in old.iter().enumerate() {
        for j in deps[i].clone() {
            if upper[j] != Some(i) {
                continue;
            }
            for dep in &a.after {
                let k = keys[..n]
                    .iter()
                    .position(|key| key == dep)
                    .ok_or("原篇阅读依赖不存在")?;
                deps[j].insert(k);
            }
        }
    }
    // A definition without a proven incoming/outgoing call stays adjacent
    // to the existing article on the same symbol, never a guessed key.
    for i in n..all.len() {
        if deps[i].is_empty() && upper[i].is_none() {
            let src = &all[i].source;
            let owners: Vec<_> = old
                .iter()
                .enumerate()
                .filter(|(_, a)| sources(a).any(|s| s.path == src.path && s.symbol == src.symbol))
                .map(|(j, _)| j)
                .collect();
            // A profile may separate an operation from its optional branch.
            // Use the explicitly required operation as a reading prerequisite
            // only when verified edges identify exactly one original article.
            // This establishes teaching order, never a new call graph edge.
            if owners.is_empty() && !calls[i].is_empty() {
                let groups = route.promised(&text);
                let mut parents = BTreeSet::new();
                for group in &groups {
                    let Some(required) = &group.requires else {
                        continue;
                    };
                    if !group
                        .edges
                        .iter()
                        .any(|[from, to]| from == &src.symbol && calls[i].contains(&(from, to)))
                    {
                        continue;
                    }
                    for base in groups
                        .iter()
                        .filter(|g| g.requires.is_none() && g.terms.contains(required))
                    {
                        for (j, edges) in calls[..n].iter().enumerate() {
                            if base
                                .edges
                                .iter()
                                .any(|[from, to]| edges.contains(&(from, to)))
                            {
                                parents.insert(j);
                            }
                        }
                    }
                }
                if parents.len() == 1 {
                    deps[i].extend(parents);
                    continue;
                }
            }
            let [owner] = owners.as_slice() else {
                return Err(format!(
                    "{} 缺少可确定位置的相邻调用或唯一同符号原篇",
                    keys[i]
                ));
            };
            deps[i].insert(*owner);
        }
    }
    let mut slots: Vec<_> = (0..n)
        .map(|i| Some(i + 1))
        .chain(items.iter().map(|_| None))
        .collect();
    let mut order = BTreeMap::new();
    for rank in 0..items.len() {
        let i = (n..keys.len())
            .filter(|&i| slots[i].is_none() && deps[i].iter().all(|&j| slots[j].is_some()))
            .min_by_key(|&i| (!entry.contains(&i), &keys[i]))
            .ok_or("补篇调用依赖成环")?;
        let lower = deps[i].iter().filter_map(|&j| slots[j]).max();
        let slot = lower
            .or(upper[i])
            .ok_or_else(|| format!("{} 没有可定位的原篇", keys[i]))?;
        if upper[i].is_some_and(|u| slot > u) || (entry.contains(&i) && slot != 0) {
            return Err(format!("{} 的调用顺序与原篇阅读依赖冲突", keys[i]));
        }
        slots[i] = Some(slot);
        if order.insert(&keys[i], rank).is_some() {
            return Err("补篇 key 重复".into());
        }
    }
    for (offset, item) in items.iter_mut().enumerate() {
        let i = n + offset;
        let slot = slots[i].ok_or("补篇位置缺失")?;
        // Use the same anchor for the entire slot so before/after buckets
        // cannot reverse a topologically sorted chain at a chapter boundary.
        let before = slot == 0 || (slot < n && !deps[slot].is_empty());
        item.anchor = keys[if before { slot } else { slot - 1 }].clone();
        item.position = if before {
            Position::Before
        } else {
            Position::After
        };
        item.article.after = deps[i].iter().map(|&j| keys[j].clone()).collect();
        item.article.after.sort();
        item.article.write_after = Some(vec![]);
    }
    items.sort_by_key(|i| order[&i.article.key]);
    for (i, a) in outline
        .parts
        .iter_mut()
        .flat_map(|p| &mut p.chapters)
        .flat_map(|c| &mut c.articles)
        .enumerate()
    {
        if !deps[i].is_empty() {
            a.freeze_writing_dependencies();
            let mut additional: Vec<_> = deps[i].iter().map(|&j| keys[j].clone()).collect();
            additional.sort();
            a.after.extend(additional);
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fill {
    id: String,
    title: String,
    question: String,
    coverage: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    fills: Vec<Fill>,
}

// The slot is built from the pinned graph, never from a model-supplied path.
struct Slot {
    article: Article,
    targets: Vec<String>,
}

impl Slot {
    // A natural-language explanation need not spell out a function. When
    // the writer does name multiple code identifiers, reject a completely
    // unrelated set. Do not count the engine-supplied recipe as support.
    fn unrelated(&self, fill: &Fill) -> bool {
        let mut text = format!("{} {}", fill.title, fill.question);
        if self.article.coverage.is_none() {
            if let Some(coverage) = &fill.coverage {
                for field in ["condition", "observe"] {
                    if let Some(value) = coverage[field].as_str() {
                        text.push(' ');
                        text.push_str(value);
                    }
                }
            }
        }
        let words = tokens(&text);
        !words.contains(self.article.source.symbol.as_str())
            && !self
                .targets
                .iter()
                .any(|name| words.contains(name.as_str()))
            && words
                .iter()
                .filter(|w| w.contains('_') && identifier(w))
                .take(2)
                .count()
                == 2
    }
}

impl Gaps {
    fn call_sources(&self, cwd: &Path, survey: &Survey, from: &str) -> Option<Vec<Source>> {
        let defs = indexed_definitions(survey);
        let [(path, _)] = defs.get(from)?.as_slice() else {
            return None;
        };
        let mut sources: Vec<Source> = Vec::new();
        for issue in &self.issues {
            let Gap::Call(caller, to) = issue else {
                continue;
            };
            if caller != from {
                continue;
            }
            let source =
                verified_call_window(cwd, survey, &defs, path, from, std::iter::once(to.as_str()))?;
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        sources.sort_by_key(|s| s.start);
        let mut windows: Vec<Source> = Vec::new();
        for source in sources {
            if let Some(last) = windows
                .last_mut()
                .filter(|s| source.end.max(s.end) - s.start < MAX_EXCERPT)
            {
                last.end = last.end.max(source.end);
            } else {
                windows.push(source);
            }
        }
        (!windows.is_empty()).then_some(windows)
    }

    // Only attach evidence when one existing article owns every affected
    // symbol and all its missing calls fit. Never evict a submitted citation.
    pub(super) fn citation_edits(
        &self,
        cwd: &Path,
        survey: &Survey,
        outline: &Outline,
    ) -> Vec<Value> {
        let Some(route) = &survey.route else {
            return Vec::new();
        };
        outline_articles(outline)
            .filter_map(|a| {
                if !self.source_edits.contains(&a.key) {
                    return None;
                }
                let mut add = Vec::new();
                for from in self
                    .missing
                    .iter()
                    .filter(|name| sources(a).any(|s| &s.symbol == *name))
                {
                    if route
                        .groups
                        .iter()
                        .any(|g| g.compare.as_ref() == Some(from) || g.entry.as_ref() == Some(from))
                        || outline_articles(outline)
                            .filter(|other| sources(other).any(|s| &s.symbol == from))
                            .count()
                            != 1
                    {
                        return None;
                    }
                    add.extend(self.call_sources(cwd, survey, from)?);
                }
                (!add.is_empty()
                    && a.supporting_sources.len() + add.len() <= MAX_SUPPORTING_SOURCES)
                    .then(|| json!({"key":a.key,"add_sources":add}))
            })
            .collect()
    }

    fn slots(
        &self,
        cwd: &Path,
        survey: &Survey,
        outline: &Outline,
    ) -> Option<BTreeMap<String, Slot>> {
        if self.issues.is_empty()
            || self.entry_call.is_some()
            || !self.issues.iter().all(|i| matches!(i, Gap::Call(..)))
        {
            return None;
        }
        let route = survey.route.as_ref()?;
        let goal = format!("{} {} {}", survey.topic, outline.title, outline.promise);
        let mut slots = BTreeMap::new();
        let limit = 4.min(24usize.checked_sub(outline_articles(outline).count())?);
        if limit == 0 {
            return None;
        }
        // Follow route order, keeping the two arms of a comparison together.
        let mut seen = BTreeSet::new();
        for (index, [from, _]) in route
            .promised(&goal)
            .iter()
            .flat_map(|g| &g.edges)
            .enumerate()
        {
            if !self.missing.contains(from) || !seen.insert(from) {
                continue;
            }
            let Some(mut sites) = self.call_sources(cwd, survey, from) else {
                continue;
            };
            if sites.len() > MAX_SUPPORTING_SOURCES + 1 {
                continue;
            }
            // Keep the board title budget independent of long source identifiers.
            let id = if from.len() > 12 || !key(&from.to_ascii_lowercase()) {
                format!("call-site-{}", index + 1)
            } else {
                format!("call-{}", from.to_ascii_lowercase())
            };
            if !key(&id)
                || outline_articles(outline).any(|a| a.key == id)
                || slots.contains_key(&id)
            {
                continue;
            }
            let mut article = Article {
                topic: None,
                reader: None,
                key: id.clone(),
                title: String::new(),
                question: String::new(),
                source: sites.remove(0),
                supporting_sources: sites,
                after: vec![],
                write_after: None,
                coverage: None,
            };
            if route
                .groups
                .iter()
                .any(|g| g.compare.as_ref() == Some(from))
            {
                let Some(mut pair) = route.fixed_batch_pair(&article, &goal) else {
                    continue;
                };
                pair["stages"] = json!(["branch"]);
                article.coverage = Some(serde_json::from_value(pair).ok()?);
            }
            let targets = self
                .issues
                .iter()
                .filter_map(|issue| match issue {
                    Gap::Call(name, target) if name == from => Some(target.clone()),
                    _ => None,
                })
                .collect();
            slots.insert(id, Slot { article, targets });
            if slots.len() == limit {
                break;
            }
        }
        // Resolve anchors and cycles before asking the writer for prose.
        let mut preview: Outline = serde_json::from_value(json!(outline)).ok()?;
        let mut items: Vec<_> = slots
            .values()
            .map(|slot| Insertion {
                anchor: String::new(),
                position: Position::Automatic,
                prerequisite: false,
                article: slot.article.clone(),
            })
            .collect();
        schedule(cwd, survey, &mut preview, &mut items).ok()?;
        (!slots.is_empty()).then_some(slots)
    }

    pub(in crate::code2book) fn fill_prompt(
        &self,
        cwd: &Path,
        survey: &Survey,
        outline: &Outline,
    ) -> Option<String> {
        let slots = self.slots(cwd, survey, outline)?;
        let mut tasks = Vec::new();
        let mut template = Vec::new();
        for (id, slot) in slots {
            let mut excerpts = Vec::new();
            for source in sources(&slot.article) {
                let raw = source_text(cwd, &survey.revision, &source.path).ok()?;
                let code: Vec<_> = raw
                    .lines()
                    .skip(source.start.saturating_sub(5))
                    .take(source.end - source.start + 9)
                    .collect();
                excerpts.push(json!({"source":source,"context":code}));
            }
            let mut fields = json!({"id":id,"title":"标题","question":"问题"});
            let mut task = json!({"id":id,"targets":slot.targets,"excerpts":excerpts});
            if let Some(fixed) = slot.article.coverage {
                task["fixed"] = json!(fixed);
            } else {
                fields["coverage"] = json!({"condition":"如何触发","observe":"可观察的结果"});
            }
            template.push(fields);
            tasks.push(task);
        }
        Some(format!(
            "为《{}》补齐调用链。{}。每项对应一篇，引擎已绑定引文、篇目位置和阅读依赖。按下面的 JSON 模板逐项填写内容，保留 id。只返回 JSON。\n{}\n固定版本任务\n{}",
            outline.title, outline.promise, json!({"fills":template}), json!(tasks)
        ))
    }

    pub(in crate::code2book) fn expand_fills(
        &self,
        cwd: &Path,
        survey: &Survey,
        outline: &Outline,
        raw: &str,
    ) -> Result<Option<String>, String> {
        let Some(mut slots) = self.slots(cwd, survey, outline) else {
            return Ok(None);
        };
        let reply = decode_patch::<Reply>(raw)?;
        let mut unique = BTreeMap::new();
        for fill in reply.fills {
            if !slots.contains_key(&fill.id) {
                return Err(format!("未知的补篇任务 {}", fill.id));
            }
            // Never choose between conflicting variants of one key.
            unique
                .entry(fill.id.clone())
                .and_modify(|v| *v = None)
                .or_insert(Some(fill));
        }
        let mut items = Vec::new();
        let mut failure = "缺少唯一的补篇任务".to_string();
        for fill in unique.into_values().flatten() {
            let slot = slots.remove(&fill.id).ok_or("补篇任务已失效")?;
            if slot.unrelated(&fill) {
                failure = format!(
                    "{} 的内容涉及其他符号，请核实 {} 的调用点",
                    fill.id, slot.article.source.symbol
                );
                continue;
            }
            let mut article = slot.article;
            // Prose fields forbid raw angle brackets. Keep ordinary C
            // member access and comparisons readable in both renderers.
            article.title = outline_prose(fill.title);
            article.question = outline_prose(fill.question);
            if article.coverage.is_none() {
                let Some(mut coverage) = fill.coverage else {
                    failure = format!("{} 缺少实验条件和观察结果", fill.id);
                    continue;
                };
                if let Some(fields) = coverage.as_object_mut() {
                    fields.entry("stages").or_insert_with(|| json!(["state"]));
                }
                match serde_json::from_value(coverage) {
                    Ok(value) => article.coverage = Some(value),
                    Err(error) => {
                        failure = format!("{} 的实验格式错误 {error}", fill.id);
                        continue;
                    }
                }
            }
            items.push(json!({"article":article}));
        }
        if items.is_empty() {
            return Err(failure);
        }
        Ok(Some(json!({"articles":[],"insertions":items}).to_string()))
    }
}
