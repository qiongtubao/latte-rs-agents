//! Start a new proposal from a verified book, leaving the original run intact.
use super::*;
use crate::workflow::review::Ledger;

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Iteration {
    book: String,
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
        format!(
            "基于 `{}` 复审{scope}，{result}。原提案已保留。\n",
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
    if let Some(sources) = book.review_sources {
        fields.insert(RETAINED_REVIEW_SOURCES.into(), json!(sources));
    }
    let seed = encode(&seed)?;
    survey.iteration = Some(Iteration {
        book: id.into(),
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
