//! Start a new proposal from a verified book, leaving the original run intact.
use super::*;
use crate::workflow::review::Ledger;

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Iteration {
    book: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<Recovery>,
    pub(super) targets: BTreeSet<String>,
    pub(super) ledger: Option<Ledger>,
    pub(super) note: String,
    calls: BTreeMap<String, Vec<Value>>,
}

impl Iteration {
    pub(super) fn summary(&self, seed: &Outline, current: &Outline) -> String {
        let scope = if self.targets.is_empty() {
            "全书".to_owned()
        } else {
            format!("选定的 {} 篇", self.targets.len())
        };
        let mut before: BTreeMap<_, _> = outline_articles(seed)
            .map(|a| (a.key.as_str(), a))
            .collect();
        let mut changed = Vec::new();
        for article in outline_articles(current) {
            if before.remove(article.key.as_str()) != Some(article) {
                changed.push(article.key.as_str());
            }
        }
        changed.extend(before.into_keys());
        let result = if seed == current {
            "大纲内容未变".into()
        } else if changed.is_empty() {
            "书名、编章或顺序有调整".into()
        } else {
            format!("变更篇目 {}", changed.join("、"))
        };
        let mut info = String::new();
        if let Some(r) = &self.recovery {
            info = format!("从 {} 恢复并重新审核 {}。", r.run, r.restored.join("、"));
            let pending = r
                .pending
                .difference(&self.targets)
                .cloned()
                .collect::<Vec<_>>();
            if !pending.is_empty() {
                info.push_str(&format!(
                    "原失败草稿另有待核实篇目 {}，未沿用其被驳回的修改。",
                    pending.join("、")
                ));
            }
        }
        format!(
            "{info}基于 `{}` 复审{scope}，{result}。原提案已保留。\n",
            self.book
        )
    }

    pub(super) fn retain_calls(&self, ledger: &Ledger, evidence: &mut BTreeMap<String, Value>) {
        let saved: BTreeMap<_, _> = self
            .calls
            .iter()
            .filter(|(key, _)| ledger.approved(key) && !evidence.contains_key(*key))
            .collect();
        if !saved.is_empty() {
            evidence.insert(argument_paths::RETAINED.into(), json!(saved));
        }
    }
}

fn targets(scope: &str, outline: &Outline) -> Result<BTreeSet<String>, String> {
    if scope == "*" {
        return Ok(BTreeSet::new());
    }
    let mut keys = BTreeSet::new();
    for name in scope.split(',') {
        if !outline_articles(outline).any(|a| a.key == name) || !keys.insert(name.to_owned()) {
            return Err(format!("复审文章不存在或重复：{name}"));
        }
    }
    Ok(keys)
}

pub(super) fn survey(cwd: &Path, request: &str) -> Result<String, String> {
    let mut args = request.trim().splitn(3, ' ');
    let id = args.next().unwrap_or_default();
    let scope = args.next().unwrap_or_default();
    let note = args.next().unwrap_or_default().trim();
    if !key(id) || scope.is_empty() || note.chars().count() > 1000 {
        return Err("用法：--review 大纲ID 文章key列表或* [审核重点，最多1000字]".into());
    }
    let (from, note) = if let Some(rest) = note.strip_prefix("--from ") {
        let (run, focus) = rest.split_once(' ').unwrap_or((rest, ""));
        (Some(run), focus.trim())
    } else {
        (None, note)
    };
    let project = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    let book = snapshot(&project, id)?;
    let targets = targets(scope, &book.outline)?;
    let root = checkpoint_root(&project, id)?.ok_or("原大纲审核记录缺失，无法复审")?;
    let state = crate::workflow::load_checkpoint(&root, id)?;
    let mut survey: Survey = decode(state.output("survey").ok_or("缺少原始源码调查")?)?;
    let draft = state.output("outline_draft").ok_or("缺少原始草稿")?;
    let receipt = state.output("outline_review").ok_or("缺少原始审阅记录")?;
    let approval = outline_review_for(draft, receipt).ok_or("原审阅记录和草稿不匹配")?;
    let original: Outline = decode(draft)?;
    review::require_complete(&original, &approval)?;
    validate_outline_approval_evidence(draft, receipt, state.output("outline_evidence"))?;
    if state.workflow_name != "book_outline"
        || survey.revision != book.revision
        || survey.format != book.format
        || original != book.outline
    {
        return Err("书籍与原始审阅的固定版本或内容不一致，无法复用".into());
    }
    // Start a fresh issue history. Preserve citations but never feed the old
    // reviewer verdict back as a verdict on this new workflow.
    let mut seed: Value = decode(draft)?;
    let fields = seed.as_object_mut().ok_or("大纲格式错误")?;
    for field in [REVIEW_ISSUES, REVIEW_PARENT, REVISED_ARTICLES] {
        fields.remove(field);
    }
    if let Some(sources) = &book.review_sources {
        fields.insert(RETAINED_REVIEW_SOURCES.into(), json!(sources));
    }
    let recovery = from
        .map(|run| recover(&project, run, &book, id, &targets, &mut seed))
        .transpose()?;
    let seed = encode(&seed)?;
    survey.iteration = Some(Iteration {
        book: id.into(),
        recovery,
        ledger: if targets.is_empty() {
            None
        } else {
            approval.ledger
        },
        targets,
        note: note.into(),
        calls: book.argument_calls,
    });
    survey.prior_outline = Some(seed);
    encode(&survey)
}

// A local wording edit changes the transitive publication digest, but a
// reviewer only consumes the article and its direct prerequisites. Never
// transfer a verdict across a change to the graph, sources, or case identity.
fn wording_only(before: &Article, after: &Article) -> bool {
    let mut copy = before.clone();
    copy.title.clone_from(&after.title);
    copy.question.clone_from(&after.question);
    if let (Some(a), Some(b)) = (&mut copy.coverage, &after.coverage) {
        a.condition.clone_from(&b.condition);
        a.observe.clone_from(&b.observe);
        if let (Some(a), Some(b)) = (&mut a.contrast, &b.contrast) {
            a.condition.clone_from(&b.condition);
            a.observe.clone_from(&b.observe);
        }
    }
    &copy == after
}

#[derive(Debug, Deserialize, Serialize)]
struct Recovery {
    run: String,
    baseline: String,
    restored: Vec<String>,
    pending: BTreeSet<String>,
}

impl Iteration {
    pub(super) fn baseline<'a>(&'a self, seed: &'a str) -> &'a str {
        self.recovery.as_ref().map_or(seed, |r| &r.baseline)
    }

    pub(super) fn local_ledger(
        &self,
        seed: &str,
        current: &Outline,
        previous: &Ledger,
        ledger: Ledger,
        links: &mut BTreeMap<String, Value>,
    ) -> Result<Ledger, String> {
        use crate::workflow::review::Status;
        let Some(original) = self.ledger.as_ref().filter(|_| !self.targets.is_empty()) else {
            return Ok(ledger);
        };
        let mut baseline: Outline = decode(self.baseline(seed))?;
        let verified = review::versions(&baseline)?.ledger(Some(original))?;
        if &verified != original || !verified.open().is_empty() {
            return Err("局部复审的原始大纲与审核记录不匹配".into());
        }
        let mut changed = BTreeMap::new();
        let mut now = outline_articles(current);
        for old in baseline
            .parts
            .iter_mut()
            .flat_map(|p| &mut p.chapters)
            .flat_map(|c| &mut c.articles)
        {
            let Some(new) = now.next() else {
                return Ok(ledger);
            };
            if old != new {
                if !self.targets.contains(&old.key) || !wording_only(old, new) {
                    return Ok(ledger);
                }
                changed.insert(old.key.clone(), json!({"before":old,"after":new}));
                old.clone_from(new);
            }
        }
        if &baseline != current || changed.is_empty() {
            return Ok(ledger);
        }
        // Only unchanged, previously approved direct consumers can use the
        // narrow prompt. Open issues and structural edits keep full review.
        for article in outline_articles(current).filter(|a| {
            !self.targets.contains(&a.key) && previous.approved(&a.key) && !ledger.approved(&a.key)
        }) {
            let inputs: BTreeMap<_, _> = article
                .after
                .iter()
                .chain(article.writing_dependencies())
                .filter_map(|key| changed.get(key).map(|v| (key, v)))
                .collect();
            if !inputs.is_empty() {
                links.insert(article.key.clone(), json!(inputs));
            }
        }
        let reusable = outline_articles(current).filter(|a| {
            !self.targets.contains(&a.key)
                && previous.approved(&a.key)
                && !ledger.approved(&a.key)
                && !links.contains_key(&a.key)
        });
        ledger.decide(reusable.map(|a| (a.key.as_str(), Status::Approved)), false)
    }
}

// Fork an interrupted review. Copy text into a new draft, never copy a
// rejected verdict, its issue history, or any of its approval authority.
fn recover(
    project: &Path,
    run: &str,
    book: &Book,
    id: &str,
    targets: &BTreeSet<String>,
    seed: &mut Value,
) -> Result<Recovery, String> {
    if !key(run) || !run.starts_with("wf-book_outline-") || targets.is_empty() {
        return Err("恢复需要局部复审的 book_outline 运行 ID 和指定篇目".into());
    }
    let root = checkpoint_root(project, run)?.ok_or("未找到待恢复的复审记录")?;
    let state = crate::workflow::load_checkpoint(&root, run)?;
    let survey: Survey = decode(state.output("survey").ok_or("缺少复审调查")?)?;
    let prior = survey.iteration.ok_or("只能从提案复审中恢复")?;
    if state.workflow_name != "book_outline"
        || prior.book != id
        || survey.revision != book.revision
        || survey.format != book.format
        || !targets.is_subset(&prior.targets)
    {
        return Err("恢复记录的原提案、版本或选定篇目不匹配".into());
    }
    let draft = state.output("outline_draft").ok_or("缺少待恢复草稿")?;
    let review = outline_review_for(draft, state.output("outline_review").ok_or("缺少复审回执")?)
        .filter(|r| !r.approved && !r.needs_evidence() && r.article_scope().is_some())
        .ok_or("需要同一版草稿的局部修订回执")?;
    let outline: Outline = decode(draft)?;
    let saved = review.ledger.as_ref().ok_or("缺少逐篇复审记录")?;
    let checked = review::versions(&outline)?.ledger(Some(saved))?;
    if &checked != saved {
        return Err("恢复草稿与逐篇复审记录不匹配".into());
    }
    let pending = review.article_scope().unwrap().into_iter().collect();
    let baseline = encode(seed)?;
    let mut restored = Vec::new();
    for a in
        outline_articles(&outline).filter(|a| targets.contains(&a.key) && checked.approved(&a.key))
    {
        let old = outline_articles(&book.outline)
            .find(|b| b.key == a.key)
            .ok_or("恢复篇目不存在")?;
        if old == a {
            continue;
        }
        if !wording_only(old, a) {
            return Err(format!("{} 涉及结构或引文变更，需从原提案复审", a.key));
        }
        for p in seed["parts"].as_array_mut().ok_or("缺少分部")? {
            for c in p["chapters"].as_array_mut().ok_or("缺少章节")? {
                for item in c["articles"].as_array_mut().ok_or("缺少文章")? {
                    if item["key"] == a.key {
                        *item = json!(a);
                        restored.push(a.key.clone());
                    }
                }
            }
        }
    }
    if restored.is_empty() {
        return Err("没有已通过且发生变化的选定篇目可恢复".into());
    }
    Ok(Recovery {
        run: run.into(),
        baseline,
        restored,
        pending,
    })
}
