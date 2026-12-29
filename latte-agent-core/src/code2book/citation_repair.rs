//! Reconstruct repair permissions from failed checks of the pinned draft.
//! A diagnostic or a model response alone cannot authorize a source edit.
use super::*;

#[derive(Clone)]
pub(super) struct CitationRepair {
    invalid: BTreeMap<String, BTreeSet<usize>>,
    hints: Vec<Value>,
}

pub(crate) fn citation_review(
    cwd: &Path,
    draft: &str,
    survey: &str,
    check: &str,
) -> Option<OutlineReview> {
    let reason = check.strip_prefix("VERDICT: REJECT\n文章 ")?;
    let survey: Survey = decode(survey).ok()?;
    let outline: Outline = decode(draft).ok()?;
    let inventory = outline_evidence_inventory(draft);
    let mut invalid = BTreeMap::<String, BTreeSet<usize>>::new();
    let mut hints = Vec::new();
    let mut remaining = MAX_REPAIR_SOURCE_BYTES;
    let mut keys = HashSet::new();
    for (n, article) in outline_articles(&outline).enumerate() {
        if n >= 24
            || !key(&article.key)
            || !keys.insert(&article.key)
            || !within_support_budget(&article.supporting_sources)
        {
            return None;
        }
        for (i, source) in std::iter::once(&article.source)
            .chain(&article.supporting_sources)
            .enumerate()
        {
            let Err(error) =
                checked_article_source(cwd, &survey, &inventory, &article.key, &mut source.clone())
            else {
                continue;
            };
            let field = if i == 0 {
                "source".to_string()
            } else {
                format!("supporting_sources[{}]", i - 1)
            };
            if hints.is_empty() && reason != format!("{} {field}：{error}", article.key) {
                return None;
            }
            invalid.entry(article.key.clone()).or_default().insert(i);
            let mut hint = json!({"key":article.key,"field":field,"error":error});
            if let Some((candidate, code)) = suggestion(cwd, &survey, source) {
                hint["candidate"] = json!(candidate);
                let size = compact(&code).ok()?.len();
                if size <= remaining {
                    hint["code"] = json!(code);
                    remaining -= size;
                }
            }
            hints.push(hint);
        }
    }
    if invalid.is_empty() {
        return None;
    }
    Some(OutlineReview {
        followups: Default::default(),
        replaces_invalid: false,
        issues: vec![],
        resolutions: vec![],
        ledger: None,
        levels: None,
        base: outline_version(draft),
        approved: false,
        evidence_only: false,
        articles: Some(invalid.keys().cloned().collect()),
        requests: vec![],
        withdraw: vec![],
        reason: reason.into(),
        gap_repair: None,
        check_parent: None,
        citation_repair: Some(CitationRepair { invalid, hints }),
    })
}

// The survey is a truncated view. Look up the exact symbol in the same
// pinned file. A possible definition is evidence, never an automatic edit.
fn suggestion(cwd: &Path, survey: &Survey, source: &Source) -> Option<(Source, Vec<String>)> {
    survey.files.get(&source.path)?;
    let raw = source_text(cwd, &survey.revision, &source.path).ok()?;
    let sites = symbols::index(graph_language(&source.path).ok()?, &raw).ok()?;
    let mut defs = sites
        .iter()
        .filter(|s| s.kind == Kind::Definition && s.name == source.symbol);
    let def = defs.next()?;
    if defs.next().is_some() {
        return None;
    }
    let candidate = Source {
        start: def.start,
        end: def.end.min(def.start.saturating_add(MAX_EXCERPT - 1)),
        definition: None,
        ..source.clone()
    };
    let code = excerpt_from_text(&raw, &candidate).ok()?;
    Some((candidate, code))
}

impl CitationRepair {
    pub(super) fn prompt(&self, selected: &[&Article], survey: &Survey) -> Result<String, String> {
        let fallback = if self.hints.iter().any(|h| h.get("candidate").is_none()) {
            compact(&survey.files)?
        } else {
            String::new()
        };
        Ok(format!("只修复清单中未通过核实的引用。固定版本的候选定义供核对，确认能支持原文再采用。只返回 JSON 对象，articles 每项填 key 和有误的 source 或完整 supporting_sources 数组。保持数组长度、顺序、其他引文、正文和实验不变，不输出整书。\n错误与候选\n{}\n待修原篇\n{}\n{}",
            compact(&self.hints)?, compact(&selected)?, fallback
        ))
    }

    pub(super) fn verify(
        &self,
        article: &Article,
        source: Option<&Source>,
        supporting: Option<&[Source]>,
    ) -> Result<(), String> {
        let allowed = self.invalid.get(&article.key).ok_or("不是待修文章")?;
        if source.is_some_and(|s| !allowed.contains(&0) && s != &article.source)
            || supporting.is_some_and(|list| {
                list.len() != article.supporting_sources.len()
                    || list
                        .iter()
                        .zip(&article.supporting_sources)
                        .enumerate()
                        .any(|(i, (a, b))| a != b && !allowed.contains(&(i + 1)))
            })
        {
            return Err(format!(
                "文章 {} 只能修复未通过核实的引用，保留其余引用及顺序",
                article.key
            ));
        }
        Ok(())
    }
}
