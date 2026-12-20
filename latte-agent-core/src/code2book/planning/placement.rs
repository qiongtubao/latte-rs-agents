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
    if n == 0 || n + items.len() > 24 {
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
            let [(path, line)] = sites.as_slice() else {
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
            let Some(site) = verified_plan_call(cwd, survey, path, from, to, *line) else {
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
    // A definition without a proven incoming/outgoing call stays adjacent
    // to the existing article on the same symbol, never a guessed key.
    for i in n..all.len() {
        if deps[i].is_empty() && !deps.iter().any(|d| d.contains(&i)) {
            let src = &all[i].source;
            let owners: Vec<_> = old
                .iter()
                .enumerate()
                .filter(|(_, a)| sources(a).any(|s| s.path == src.path && s.symbol == src.symbol))
                .map(|(j, _)| j)
                .collect();
            let [owner] = owners.as_slice() else {
                return Err(format!(
                    "{} 缺少可确定位置的相邻调用或唯一同符号原篇",
                    keys[i]
                ));
            };
            deps[i].insert(*owner);
        }
    }
    // Existing reading dependencies are lower bounds on a successor's slot.
    // Inherit them when inserting immediately before the successor.
    for (i, a) in old.iter().enumerate() {
        for j in deps[i].clone() {
            for dep in &a.after {
                let k = keys[..n]
                    .iter()
                    .position(|key| key == dep)
                    .ok_or("原篇阅读依赖不存在")?;
                deps[j].insert(k);
            }
        }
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
    coverage: Coverage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    fills: Vec<Fill>,
}

impl Gaps {
    // Only offer slots for unique, pinned calls. Mixed repairs need the
    // normal patch contract, including edits to previously cited sources.
    fn slots(
        &self,
        cwd: &Path,
        survey: &Survey,
        outline: &Outline,
    ) -> Option<BTreeMap<String, Source>> {
        if !self.edits.is_empty()
            || self.issues.is_empty()
            || self.issues.len() + outline_articles(outline).count() > 24
        {
            return None;
        }
        let route = survey.route.as_ref()?;
        let defs = indexed_definitions(survey);
        let mut slots = BTreeMap::new();
        for issue in &self.issues {
            let Gap::Call(from, to) = issue else {
                return None;
            };
            if route.unresolved.contains(&format!("{from} -> {to}"))
                || route
                    .groups
                    .iter()
                    .any(|g| g.compare.as_ref() == Some(from))
            {
                return None;
            }
            let sites = call_sites(&defs, from, to);
            let [(path, line)] = sites.as_slice() else {
                return None;
            };
            let source = verified_plan_call(cwd, survey, path, from, to, *line)?;
            let id = format!("call-{}", from.to_ascii_lowercase());
            if !key(&id)
                || outline_articles(outline).any(|a| a.key == id)
                || slots.insert(id, source).is_some()
            {
                return None;
            }
        }
        Some(slots)
    }

    pub(in crate::code2book) fn fill_prompt(
        &self,
        cwd: &Path,
        survey: &Survey,
        outline: &Outline,
    ) -> Option<String> {
        let slots = self.slots(cwd, survey, outline)?;
        let mut tasks = Vec::new();
        for (id, source) in slots {
            let raw = source_text(cwd, &survey.revision, &source.path).ok()?;
            let code: Vec<_> = raw
                .lines()
                .skip(source.start.saturating_sub(5))
                .take(source.end - source.start + 9)
                .collect();
            tasks.push(json!({"id":id,"source":source,"context":code}));
        }
        Some(format!(
            r#"为《{}》补齐调用链。{}。每个任务对应一篇，引擎已绑定引文、篇目位置和阅读依赖。按任务 id 填写内容，只返回 JSON {{"fills":[{{"id":"任务id","title":"标题","question":"问题","coverage":{{"stages":["state"],"condition":"如何触发","observe":"可观察的结果"}}}}]}}。阶段可用 state 或 result，branch 还须给出 contrast 的 condition 和 observe。
{}
固定版本任务
{}"#,
            outline.title,
            outline.promise,
            self.messages.join("\n"),
            json!(tasks)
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
        let mut items = Vec::new();
        for fill in reply.fills {
            let source = slots
                .remove(&fill.id)
                .ok_or_else(|| format!("未知或重复的补篇任务 {}", fill.id))?;
            items.push(json!({"article":{"key":fill.id,"source":source,"title":fill.title,"question":fill.question,"coverage":fill.coverage}}));
        }
        Ok(Some(json!({"articles":[],"insertions":items}).to_string()))
    }
}
