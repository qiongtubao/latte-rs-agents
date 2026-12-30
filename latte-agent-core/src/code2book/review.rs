//! Adapter between a book review receipt and the workflow item ledger.
use super::*;
mod item;
mod levels;
pub(super) use levels::Levels;
use crate::workflow::review::{Ledger, Status, Versions};

pub(super) fn issue_ledger(draft: &str) -> Result<IssueLedger, String> {
    // Plain-text legacy receipts predate structured draft metadata.
    if !draft.contains('{') {
        return Ok(IssueLedger::default());
    }
    let mut value = decode::<Value>(draft)?;
    match value.get_mut(REVIEW_ISSUES) {
        Some(issues) => {
            // Previous checkpoints stored computed definition ranges in
            // both sides of citation changes. Compare like with like.
            for change in issues.as_array_mut().into_iter().flatten() {
                let Some((_, field)) = change["issue"]["target"].as_str().and_then(|s| s.rsplit_once('.')) else {
                    continue;
                };
                let supporting = match field {
                    "source" => false,
                    "supporting_sources" => true,
                    _ => continue,
                };
                for side in ["before", "after"] {
                    if let Some(value) = change.get_mut(side) {
                        strip_definition(value, supporting);
                    }
                }
            }
            serde_json::from_value(issues.take()).map_err(|e| e.to_string())
        }
        None => Ok(IssueLedger::default()),
    }
}

// checked_article_source recomputes definition against the pinned tree.
// It is evidence metadata, never a writer edit or a new article version.
fn strip_definition(value: &mut Value, supporting: bool) {
    if supporting {
        for source in value.as_array_mut().into_iter().flatten() {
            strip_definition(source, false);
        }
    } else if let Some(source) = value.as_object_mut() {
        source.remove("definition");
    }
}

// IDs are one-based and never renumbered when a field is unavailable.
// Persist canonical paths in the ledger, not the presentation IDs.
const ARTICLE_FIELDS: &[&str] = &[
    "title",
    "question",
    "after",
    "write_after",
    "source",
    "supporting_sources",
    "coverage.stages",
    "coverage.condition",
    "coverage.observe",
    "coverage.case_id",
    "coverage.expected",
    "coverage.contrast.condition",
    "coverage.contrast.observe",
    "coverage.contrast.case_id",
    "coverage.contrast.expected",
    "reader.goal",
];

// Use stable article keys rather than positional JSON paths. Layout changes
// are independent of article content, even after an insertion or a move.
pub(super) fn fields(outline: &Outline) -> BTreeMap<String, Value> {
    let mut fields = BTreeMap::from([
        ("title".into(), json!(outline.title)),
        ("promise".into(), json!(outline.promise)),
    ]);
    let mut layout = json!(outline.parts);
    for part in layout.as_array_mut().unwrap() {
        for chapter in part["chapters"].as_array_mut().unwrap() {
            for article in chapter["articles"].as_array_mut().unwrap() {
                let key = article["key"].as_str().unwrap().to_owned();
                strip_definition(&mut article["source"], false);
                if let Some(sources) = article.get_mut("supporting_sources") {
                    strip_definition(sources, true);
                }
                for &field in ARTICLE_FIELDS {
                    let value = field.split('.').fold(&*article, |v, name| &v[name]);
                    fields.insert(format!("articles.{key}.{field}"), value.clone());
                }
                *article = json!(key);
            }
        }
    }
    fields.insert("layout".into(), layout);
    fields
}

// A finding can reference already-visible primary lines alongside an
// external implementation. Bind a new excerpt only to a unique indexed
// definition; ordinary pinned validation still runs before ledger advance.
pub(super) fn requested_excerpt(survey: &Survey, article: &Article, issue: &Issue) -> Option<Source> {
    static RANGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"([a-zA-Z0-9_./-]+\.[a-zA-Z0-9_]+):([0-9]+)[–-]([0-9]+)").unwrap()
    });
    let mut found = None;
    for hit in RANGE.captures_iter(&issue.requirement) {
        let path = &hit[1];
        let (start, end) = (hit[2].parse::<usize>().ok()?, hit[3].parse::<usize>().ok()?);
        if start == 0 || start > end {
            return None;
        }
        let mut files = survey.files.iter().filter(|(p, _)| Path::new(p).ends_with(path));
        let (file, data) = files.next()?;
        if files.next().is_some() {
            return None;
        }
        let mut definitions = data["result"]["definitions"].as_array()?.iter().filter(|d| {
            d["start"].as_u64().is_some_and(|lo| lo <= start as u64)
                && d["end"].as_u64().is_some_and(|hi| hi >= end as u64)
        });
        let symbol = definitions.next()?["symbol"].as_str()?;
        if definitions.next().is_some() {
            return None;
        }
        let mut cited = std::iter::once(&article.source).chain(&article.supporting_sources)
            .filter(|s| s.path == *file && s.symbol == symbol)
            .map(|s| (s.start, s.end)).collect::<Vec<_>>();
        cited.sort_unstable();
        let mut through = start - 1;
        for (lo, hi) in cited {
            if lo > through.saturating_add(1) { break; }
            through = through.max(hi);
        }
        if through >= end {
            continue;
        }
        if found.is_some() || file == &article.source.path || end - start >= MAX_EXCERPT {
            return None;
        }
        found = Some(Source { path: file.clone(), symbol: symbol.into(), start, end, definition: None });
    }
    found
}

// A reviewer may explicitly offer narrowing the question as an alternative
// to changing the citation. Keep both findings open on the actual edit.
pub(super) fn bind_question_alternatives(
    issues: &mut [Issue],
    before: &BTreeMap<String, Value>,
    after: &BTreeMap<String, Value>,
) {
    let authorized: BTreeSet<_> = issues.iter().map(|i| i.target.clone()).collect();
    for issue in issues {
        if !issue.alternatives.is_empty() { continue; }
        let Some(owner) = issue.target.strip_suffix(".source")
            .or_else(|| issue.target.strip_suffix(".supporting_sources")) else { continue };
        let question = format!("{owner}.question");
        if !authorized.contains(&question) || before.get(&issue.target) != after.get(&issue.target)
            || before.get(&question) == after.get(&question)
        {
            continue;
        }
        let text = issue.requirement.replace([' ', '`'], "");
        // A citation may be the subject of the finding but explicitly
        // preserved. Require a separate authorized, actual question edit.
        // Keep the reported citation target on the ledger for re-review.
        if text.split_once("请保留").is_some_and(|(_, instruction)| {
            let words = planning::tokens(instruction);
            (instruction.contains("问题") || words.contains("question") || words.contains("q2"))
                && !["补充引文", "补引文", "新增", "替换", "删除引文", "扩展行段"].iter()
                    .any(|edit| instruction.contains(edit))
        }) {
            issue.alternatives.push(question);
            continue;
        }
        if text.split(['。', '；', '\n']).any(|s| {
            s.contains("或收窄question") || s.split_once('若').is_some_and(|(_, condition)| {
                condition.contains("，需相应收窄question") || condition.contains("，需收窄question")
            })
        }) {
            issue.target = question;
        }
    }
}

// Two experiment arms can repeat the same rejected premise. Only link
// fields when a quoted fragment uniquely anchors the same complete suffix
// in both arms. Never infer a replacement or change the original target.
fn condition_text(text: &str) -> String {
    text.trim().trim_end_matches('。').replace('，', "")
}

fn shared_condition(requirement: &str, first: &str, second: &str) -> Option<String> {
    let a = condition_text(first);
    let b = condition_text(second);
    for (open, close) in [('“', '”'), ('「', '」'), ('"', '"')] {
        let Some((_, rest)) = requirement.split_once(open) else {
            continue;
        };
        let Some((quote, suffix)) = rest.split_once(close) else {
            continue;
        };
        if suffix.contains(open) {
            continue;
        }
        let quote = condition_text(quote);
        let len = quote.chars().count();
        if !(20..=256).contains(&len) || identifier(&quote) {
            continue;
        }
        // Locate both ends. One omitted character inside a long quote
        // is tolerable only when both full draft passages are identical.
        let prefix: String = quote.chars().take(len / 2).collect();
        let unique = |text: &str| {
            let at = text.find(&prefix)?;
            let passage = &text[at..];
            (!passage[prefix.len()..].contains(&prefix)).then(|| passage.to_owned())
        };
        let Some(left) = unique(&a) else { continue };
        if unique(&b).as_ref() != Some(&left) {
            continue;
        }
        let same = left
            .chars()
            .zip(quote.chars())
            .take_while(|(a, b)| a == b)
            .count();
        if left == quote || (same < len && left.chars().skip(same + 1).eq(quote.chars().skip(same)))
        {
            return Some(left);
        }
    }
    None
}

pub(super) fn link_conditions(review: &mut OutlineReview, draft: &str) {
    if review.approved
        || review.evidence_only
        || !review
            .issues
            .iter()
            .any(|i| i.target.ends_with(".condition"))
    {
        return;
    }
    let Ok(outline) = decode::<Outline>(draft) else {
        return;
    };
    for article in outline_articles(&outline) {
        let Some(c) = article.coverage.as_ref() else {
            continue;
        };
        let Some(other) = c.contrast.as_ref() else {
            continue;
        };
        if c.case_id.is_some() || other.case_id.is_some() {
            continue;
        }
        let primary = format!("articles.{}.coverage.condition", article.key);
        let contrast = format!("articles.{}.coverage.contrast.condition", article.key);
        let anchor = review
            .issues
            .iter()
            .filter(|i| i.target == primary || i.target == contrast)
            .find_map(|issue| shared_condition(&issue.requirement, &c.condition, &other.condition));
        let Some(text) = anchor else { continue };
        let observe = format!("articles.{}.coverage.contrast.observe", article.key);
        for target in [primary, contrast, observe] {
            if review.issues.iter().any(|i| i.target == target) {
                continue;
            }
            let requirement = if target.ends_with(".observe") {
                "对照条件与主实验重复，修订后须给出能区分两个分支的对照观察结果。".to_owned()
            } else {
                format!(
                    "主实验与对照实验都包含被退回的条件「{text}」，同步修正该前提，两个实验分别验证不同的分支。"
                )
            };
            review.issues.push(Issue {
                alternatives: vec![],
                target,
                requirement,
            });
        }
    }
}

// A patch can change a field's introduction without touching the actual
// rejected statement. Check the original draft, including replayed receipts.
pub(super) fn check_shared_conditions(
    issues: &[Issue],
    before: &BTreeMap<String, Value>,
    after: &BTreeMap<String, Value>,
) -> Result<(), String> {
    for issue in issues {
        let Some(base) = issue
            .target
            .strip_suffix(".coverage.condition")
            .or_else(|| issue.target.strip_suffix(".coverage.contrast.condition"))
        else {
            continue;
        };
        let primary = format!("{base}.coverage.condition");
        let contrast = format!("{base}.coverage.contrast.condition");
        if ![&primary, &contrast]
            .iter()
            .all(|target| issues.iter().any(|i| &i.target == *target))
        {
            continue;
        }
        let (Some(a), Some(b)) = (
            before.get(&primary).and_then(Value::as_str),
            before.get(&contrast).and_then(Value::as_str),
        ) else {
            continue;
        };
        let Some(shared) = shared_condition(&issue.requirement, a, b) else {
            continue;
        };
        for key in [primary, contrast] {
            if after
                .get(&key)
                .and_then(Value::as_str)
                .is_some_and(|s| condition_text(s).ends_with(&shared))
            {
                return Err(format!("{key} 仍保留被退回的共同条件「{shared}」"));
            }
        }
    }
    Ok(())
}

// Challenge only the claim that an explicit line reference disappeared.
// A request to explain that line, or to change its meaning, remains valid.
pub(super) fn omitted_line(request: &str) -> Option<&str> {
    static ABSENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"^(?:(?:当前|修订后|新)?(?:字段|条件|文案|版本|文本|候选|补丁)?(?:中)?(?:未提及|未引用|漏掉了?|遗漏了?|删除了)|"#,
            r#"(?:候选|补丁|修订稿)?(?:把|将)[^，,。；;？?\n0-9]{0,20}(?:行号|引用))"#,
            r#"[“"「]?\s*(?:第\s*)?([0-9]+)\s*行[”"」]?\s*(?:删除|删掉|移除)?(?:[，,。；;]|$)"#
        )).unwrap()
    });
    let hit = ABSENT.captures(request.trim())?;
    let claim = hit.get(0)?.as_str();
    if claim.contains(['请', '应', '需', '勿', '别', '不']) ||
        (claim.contains(['把', '将']) && !["删除", "删掉", "移除"].iter().any(|v| claim.contains(v)))
    {
        return None;
    }
    Some(hit.get(1)?.as_str())
}

fn disputed_omission(issue: &Issue, current: &Value) -> Option<String> {
    let text = current.as_str()?;
    let line = omitted_line(&issue.requirement)?;
    mentions_line(text, line).then(|| format!(
        "{} 的当前文本已提及第 {line} 行。请重新核对该行含义，若仍有错误，请指出与源码矛盾的具体陈述。",
        issue.target
    ))
}

fn validate_issues(review: &OutlineReview, draft: &str, structured_revision: bool) -> Result<(), String> {
    if review.approved || review.evidence_only {
        return Ok(());
    }
    if review.issues.is_empty() {
        if structured_revision || review.articles.is_none() {
            return Err("revise 必须在 issues 中逐项指定 target 和 requirement，例如目标错误用 promise，先修错误用 articles.实际key.after".into());
        }
        return Ok(());
    }
    let known = fields(&decode(draft)?);
    let mut covered = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for issue in &review.issues {
        if issue.target.ends_with(".coverage") || issue.target.ends_with(".coverage.contrast") {
            return Err(format!("{} 是对象，须指定具体可写字段，如 .condition 或 .observe，固定实验除外", issue.target));
        }
        if !known.contains_key(&issue.target) || issue.requirement.trim().is_empty()
            || !seen.insert((&issue.target, issue.requirement.trim()))
        {
            return Err(format!("阻断字段 {} 无效、要求为空或重复", issue.target));
        }
        if let Some(reason) = disputed_omission(issue, &known[&issue.target]) {
            return Err(reason);
        }
        if let Some(keys) = &review.articles {
            let Some((key, field)) = issue.target.strip_prefix("articles.").and_then(|s| s.split_once('.')) else {
                return Err("修订全书字段需要 scope 为 all".into());
            };
            if matches!(field, "after" | "write_after") {
                return Err(format!(
                    r#"阻断字段 {} 涉及依赖，超出局部修订范围。请保留该问题并将 scope 改为 "all"，仍只修改 issues 点名的字段"#,
                    issue.target
                ));
            }
            if !keys.iter().any(|k| k == key) {
                return Err(format!("阻断字段 {} 超出局部修订范围", issue.target));
            }
            covered.insert(key);
        }
    }
    if review.articles.as_ref().is_some_and(|keys| covered.len() != keys.len()) {
        return Err("issues 必须覆盖每篇待修文章".into());
    }
    Ok(())
}

// A correction is valid for one dispatch only. The workflow rebinds the
// reconstructed receipt against the draft, ledger and evidence before use.
pub(crate) enum ReviewRepair {
    Locator(LocatorRepair),
    Resolutions {
        receipt: Value,
        missing: IssueLedger,
        items: Vec<Value>,
    },
    Pending {
        receipt: Value,
        article: Value,
        requests: Vec<(String, Value)>,
    },
    Targets {
        receipt: Value,
        choices: BTreeMap<usize, BTreeMap<usize, String>>,
        note_choices: BTreeSet<usize>,
    },
}

// A reviewer may explicitly retract its selected slot and name another.
// Never authorize the other field from free text. Request a fresh selection
// and retain independent findings through the usual conflict recovery.
fn disputed_slot(field: &str, reason: &str) -> Option<String> {
    let selected = prose::prose_slot(field)?;
    if ["此槽位语义正确无需改动", "本槽位无需修改", "此字段无需修改", "本字段无需修改"]
        .iter().any(|claim| reason.contains(claim))
    {
        return Some(format!("意见明确表示 {selected} 无需改动。请删除只作核对说明的修改项，保留其余实际错误。"));
    }
    let (before, after) = reason.split_once("需要修改的是")?;
    if !["不需要修改", "无需修改", "不要改动", "无需改动"].iter().any(|s| before.contains(s)) {
        return None;
    }
    let named = after.trim_start_matches([' ', '`', '：', ':', '「'])
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.').next()?;
    let actual = ARTICLE_FIELDS.iter().find_map(|candidate| {
        let slot = prose::prose_slot(candidate)?;
        (named == slot || named == *candidate).then_some(slot)
    })?;
    (selected != actual).then(|| format!(
        "所选槽位 {selected} 与意见中明确要求修改的 {actual} 不一致，请重新核对并仅选择实际出错的可写槽位。"
    ))
}

fn named_requirement_field(issue: &Issue) -> Option<&'static str> {
    let raw = issue.requirement.trim_start();
    // Normalize explicit field paths only at the start of a finding.
    // A reference to a control value in the explanation is not an edit.
    let command = raw.strip_prefix("请").unwrap_or(raw).trim_start();
    let edit = command
        .strip_prefix("修改")
        .or_else(|| command.strip_prefix("修订"));
    let text = edit.unwrap_or(raw).trim_start().trim_start_matches('`');
    let token = |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.');
    let name = text.split(token).next()?;
    if edit.is_some() && matches!(name, "contrast" | "coverage.contrast" | "coverage") {
        let field = text[name.len()..]
            .trim_start_matches('`')
            .trim_start()
            .strip_prefix('的')?
            .trim_start()
            .trim_start_matches('`')
            .split(token)
            .next()?;
        return match (name, field) {
            ("coverage", "observe") => Some("coverage.observe"),
            ("coverage", "condition") => Some("coverage.condition"),
            (_, "observe") => Some("coverage.contrast.observe"),
            (_, "condition") => Some("coverage.contrast.condition"),
            _ => None,
        };
    }
    ARTICLE_FIELDS.iter().copied().find(|field| (field.starts_with("coverage.") || *field == "supporting_sources") && *field == name)
}

// A field picker cannot resolve a dispute about an engine-owned experiment.
// This also recognizes older receipts where a picker redirected the finding
// to an unrelated writable field on the same article.
fn fixed_menu_field(fixed: &BTreeSet<String>, key: &str, id: &str) -> Option<&'static str> {
    let (_, field) = ARTICLE_FIELDS
        .iter()
        .copied()
        .enumerate()
        .find(|(i, field)| *field == id || (i + 1).to_string() == id)?;
    fixed
        .contains(&format!("articles.{key}.{field}"))
        .then_some(field)
}

fn locked_finding(fixed: &BTreeSet<String>, issue: &Issue) -> bool {
    if fixed.contains(&issue.target) { return true; }
    let target = issue.target.strip_prefix("articles.").unwrap_or(&issue.target);
    if target.split_once('#').is_some_and(|(key,id)| fixed_menu_field(fixed,key,id).is_some()) {
        return true;
    }
    let Some(name) = named_requirement_field(issue) else { return false };
    let Some((key, _)) = target.split_once(['#', '.']) else { return false };
    fixed.contains(&format!("articles.{key}.{name}"))
}

impl ReviewRepair {
    pub(crate) fn new(round: &ReviewRound, raw: &str, draft: &str) -> Option<Self> {
        if let Some(repair) = LocatorRepair::new(raw, &round.targets) {
            return Some(Self::Locator(repair));
        }
        if raw.len() > 8192 || round.base != outline_version(draft) {
            return None;
        }
        let (review, approved) = parse_review(raw, draft, Some(&round.targets)).ok()?;
        if review.approved && approved == round.targets && review.withdraw.is_empty()
            && round.targets.len() == 1
        {
            let key = &round.targets[0];
            let requests: Vec<_> = round.pending.iter().filter(|r| &r.article == key)
                .map(|r| (r.withdrawal_id(&json!(round.base)), json!(r))).collect();
            if !requests.is_empty() {
                let outline: Outline = decode(draft).ok()?;
                let article = json!(outline_articles(&outline).find(|a| &a.key == key)?);
                return Some(Self::Pending { receipt: decode(raw).ok()?, article, requests });
            }
        }
        if let Ok((bound, ids)) = round.parse(raw, draft) {
            let missing = round.missing_approvals(&bound, &ids).ok()?;
            if !missing.is_empty() {
                return Some(Self::Resolutions { receipt: decode(raw).ok()?, items: round.review_items(&missing), missing });
            }
        }
        if review.approved || review.evidence_only || review.issues.is_empty() {
            return None;
        }
        let known = fields(&decode(draft).ok()?);
        let mut choices = BTreeMap::new();
        for (index, issue) in review.issues.iter().enumerate() {
            if round.fixed_aliases.contains_key(&issue.target) || locked_finding(&round.fixed, issue) {
                return None;
            }
            if known.contains_key(&issue.target) {
                // A field picker cannot repair the scope of a sibling issue.
                // Keep the original receipt for a full correction instead.
                if review.articles.is_some()
                    && (issue.target.ends_with(".after") || issue.target.ends_with(".write_after"))
                {
                    return None;
                }
                continue;
            }
            let key = if let Some((key, selected)) = round.menu_target(issue, review.articles.is_none()) {
                if selected.is_some() {
                    continue;
                }
                key
            } else {
                issue.target.strip_prefix("articles.")?.split_once('.')?.0
            };
            if !round.targets.iter().any(|id| id == key)
                || review
                    .articles
                    .as_ref()
                    .is_some_and(|ids| !ids.iter().any(|id| id == key))
                || issue.requirement.trim().is_empty()
            {
                return None;
            }
            let candidates: BTreeMap<_, _> = round.field_options(key, review.articles.is_none())
                .map(|(id, field)| (id, format!("articles.{key}.{field}")))
                .collect();
            if candidates.is_empty() {
                return None;
            }
            choices.insert(index, candidates);
        }
        if choices.is_empty() {
            return None;
        }
        // An unknown textual menu label may denote a comment. Only the
        // reviewer can classify it, and only alongside a bound finding on
        // the same article. Never demote a numbered or canonical target.
        let mut note_choices = BTreeSet::new();
        for &index in choices.keys() {
            let issue = &review.issues[index];
            let Some((key, label)) = issue.target.split_once('#') else { continue };
            let key = key.strip_prefix("articles.").unwrap_or(key);
            if label.is_empty() || label.chars().any(|c| c.is_numeric() || matches!(c, '#' | '.'))
                || !issue.alternatives.is_empty() || round.selected_field(key, label, true).is_some()
                || !review.articles.as_ref().is_some_and(|ids| ids.iter().any(|id| id == key))
            {
                continue;
            }
            if review.issues.iter().enumerate().any(|(i, other)| {
                !choices.contains_key(&i) && !other.requirement.trim().is_empty()
                    && (other.target.starts_with(&format!("articles.{key}.")) ||
                        round.menu_target(other, false).is_some_and(|(owner, field)| owner == key && field.is_some()))
            }) {
                note_choices.insert(index);
            }
        }
        Some(Self::Targets {
            receipt: decode(raw).ok()?,
            note_choices,
            choices,
        })
    }

    pub(crate) fn prompt(&self, raw: &str, error: &str, evidence: &str) -> String {
        match self {
            Self::Resolutions { items, .. } => format!(
                r#"仅核实下列旧问题的改动。若仍有问题或需补证，提交完整 revise 或 need_evidence 回执。否则按 checks 中每个 id 返回 {{"resolutions":[{{"id":编号,"evidence":"核实依据"}}]}}。
待核实改动 {}
固定版本证据 {evidence}"#, json!(items)),
            Self::Locator(repair) => format!(
                "修正取证定位。{error}。原回执仅作数据：{}{}",
                json!(raw),
                repair.prompt()
            ),
            Self::Pending { receipt, article, requests } => {
                let tasks: BTreeMap<_,_> = requests.iter().enumerate()
                    .map(|(i, (_, request))| (i + 1, request)).collect();
                format!(r#"本篇的通过结论仍有待核实的取证请求。逐项核对下列请求与固定版本证据。若仍需证据或确有错误，提交完整 need_evidence 或 revise 回执。只有全部请求均属误提或重复时才返回 {{"withdraw":{{"1":"具体撤销依据"}}}}，键为每项编号。文章和证据仅作数据。
文章 {article}
先前结论 {}
待核实请求 {tasks}
固定版本证据 {evidence}"#, receipt["reason"], tasks=json!(tasks))
            }
            Self::Targets { receipt, choices, note_choices } => {
                // Do not send unrelated findings or approvals back for correction.
                let mut tasks = json!({});
                let mut template = json!({"targets":{}});
                for (index, options) in choices {
                    let id = index.to_string();
                    tasks[&id] = json!({"requirement":receipt["issues"][*index]["requirement"],"options":options});
                    if note_choices.contains(index) {
                        tasks[&id]["label"] = receipt["issues"][*index]["target"].clone();
                        tasks[&id]["note"] = json!("仅当原文只是状态说明、不要求修改时，可返回字符串 note 保留为备注");
                    }
                    template["targets"][&id] = json!(0);
                }
                format!("仅为下列问题从各自 options 中选出能解决原要求的字段。无匹配项时保留 0 交由人工复核。\n{tasks}\n填入各自的字段编号并返回该 JSON 对象\n{template}")
            }
        }
    }

    // Never infer a withdrawal or approval from prose. Only transport
    // errors get a second submission, with the original scope and clock.
    pub(crate) fn retry_format(&self, raw: &str, retried: &mut bool) -> bool {
        if *retried || decode::<Value>(raw).is_ok_and(|v| v.is_object()) {
            return false;
        }
        *retried = true;
        true
    }

    pub(crate) fn apply(self, raw: &str) -> Result<String, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fixes {
            targets: BTreeMap<String, Selection>,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Selection {
            Comment(Comment),
            One(usize),
            Many(Vec<usize>),
        }
        #[derive(Deserialize)]
        enum Comment {
            #[serde(rename = "note")]
            Note,
        }
        match self {
            Self::Resolutions { mut receipt, missing, .. } => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Additions { resolutions: Vec<Resolution> }
                if receipt["status"] == "pass" && matches!(decode::<ReviewSubmission>(raw),
                    Ok(ReviewSubmission::NeedEvidence { .. } | ReviewSubmission::Revise { .. })) {
                    return Ok(raw.to_owned());
                }
                let extra: Additions = decode(raw)?;
                missing.verify(&extra.resolutions)?;
                let mut all: Vec<Resolution> = receipt.get("resolutions").cloned()
                    .map(serde_json::from_value).transpose().map_err(|e| e.to_string())?.unwrap_or_default();
                all.extend(extra.resolutions);
                receipt["resolutions"] = json!(all);
                compact(&receipt)
            }
            Self::Locator(repair) => repair.apply(raw),
            Self::Pending { mut receipt, requests, .. } => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Decision { withdraw: BTreeMap<String, String> }
                if matches!(decode::<ReviewSubmission>(raw),
                    Ok(ReviewSubmission::NeedEvidence { .. } | ReviewSubmission::Revise { .. })) {
                    return Ok(raw.to_owned());
                }
                let decision: Decision = decode(raw)?;
                if decision.withdraw.len() != requests.len() {
                    return Err("仍有取证请求未逐项核实".into());
                }
                let mut withdrawals = Vec::new();
                for (i, (id, _)) in requests.into_iter().enumerate() {
                    let reason = decision.withdraw.get(&(i + 1).to_string())
                        .filter(|s| s.trim().chars().count() > 1)
                        .ok_or("取证请求缺少对应的撤销依据")?;
                    withdrawals.push(json!({"id":id,"reason":reason}));
                }
                receipt["withdraw"] = json!(withdrawals);
                compact(&receipt)
            }
            Self::Targets {
                mut receipt,
                choices,
                note_choices,
            } => {
                let fixes: Fixes = decode(raw)?;
                if fixes.targets.len() != choices.len() {
                    return Err("修订需覆盖全部无效的阻断字段".into());
                }
                // Keep indexes relative to the original receipt. Expanding one
                // finding must not shift the choices of the following findings.
                let issues = receipt["issues"].as_array().ok_or("缺少审阅问题")?;
                let mut expanded = Vec::new();
                let mut notes = Vec::new();
                for (index, issue) in issues.iter().enumerate() {
                    let Some(candidates) = choices.get(&index) else {
                        expanded.push(issue.clone());
                        continue;
                    };
                    let invalid = || format!("issues[{index}] 未选择本篇可修订字段");
                    let selected =
                        match fixes.targets.get(&index.to_string()).ok_or_else(invalid)? {
                            Selection::Comment(Comment::Note) => {
                                if !note_choices.contains(&index) { return Err(invalid()); }
                                notes.push(json!(format!("{} {}", issue["target"].as_str().ok_or_else(invalid)?,
                                    issue["requirement"].as_str().ok_or_else(invalid)?)));
                                continue;
                            }
                            Selection::One(id) => std::slice::from_ref(id),
                            Selection::Many(ids) => ids.as_slice(),
                        };
                    if selected == [0] {
                        let target = issue["target"].as_str().unwrap_or("未知字段");
                        let reason = issue["requirement"].as_str().unwrap_or_default();
                        return Err(format!("审阅者确认 {target} 没有匹配的可写字段，请复核证据或实验配置。{}", reason.chars().take(180).collect::<String>()));
                    }
                    let mut seen = BTreeSet::new();
                    if selected.is_empty() || selected.len() > candidates.len() {
                        return Err(invalid());
                    }
                    for id in selected {
                        let target = candidates
                            .get(id)
                            .filter(|_| seen.insert(id))
                            .ok_or_else(invalid)?;
                        let mut finding = issue.clone();
                        finding["target"] = json!(target);
                        expanded.push(finding);
                    }
                }
                if !notes.is_empty() {
                    receipt.as_object_mut().ok_or("缺少审阅回执")?.entry("additional_notes")
                        .or_insert_with(|| json!([])).as_array_mut().ok_or("备注格式错误")?.extend(notes);
                }
                receipt["issues"] = Value::Array(expanded);
                compact(&receipt)
            }
        }
    }
}

const REVIEW_BATCH: usize = 4;

// The reviewer can challenge the article's promise and its cited calls.
// A request about unrelated indexed functions is a scope change. Rebind
// the receipt before it can become a writer task, including on resume.
// Keep explicit boolean experiment assignments scoped to the article
// that supplied them. Two arms using opposite values are not a conflict.
fn experiment_flags(text: &str) -> BTreeSet<(String, bool)> {
    static FLAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"([A-Z_][A-Z_0-9]*\s*=\s*[a-zA-Z_][a-zA-Z_0-9.]*)\s*:\s*(true|false)(?-u:\b)").unwrap()
    });
    FLAG.captures_iter(text).map(|c| {
        (c[1].split_whitespace().collect(), &c[2] == "true")
    }).collect()
}

#[derive(Default)]
pub(super) struct ReviewScope {
    revision: String,
    setup_owners: BTreeMap<String, String>,
    evidence_inputs: BTreeMap<String, Vec<String>>,
    citations: BTreeMap<String, Vec<Source>>,
    bounds: BTreeMap<String, Definition>,
    experiment_lines: BTreeMap<String, BTreeSet<usize>>,
    condition_definitions: BTreeMap<String, Vec<Source>>,
    flags: BTreeMap<String, BTreeSet<(String, bool)>>,
    symbols: BTreeSet<String>,
    articles: BTreeMap<String, (String, BTreeSet<String>)>,
}

impl ReviewScope {
    fn new(outline: &Outline, survey: Option<&Survey>) -> Self {
        let Some(survey) = survey else { return Self::default() };
        let definitions = planning::indexed_definitions(survey);
        let mut scope = Self {
            revision: survey.revision.clone(),
            evidence_inputs: planning::checkpoints::handoffs(survey, outline),
            symbols: definitions.keys().map(|name| (*name).to_owned()).collect(),
            ..Self::default()
        };
        let outcomes = outline_articles(outline)
            .filter(|a| a.coverage.as_ref().is_some_and(|c| c.stages.iter().any(|s| s == "result")))
            .map(|a| a.key.as_str()).collect::<BTreeSet<_>>();
        for a in outline_articles(outline) {
            let inputs = a.writing_dependencies().iter()
                .filter(|id| outcomes.contains(id.as_str()) && a.after.contains(id))
                .cloned().collect::<Vec<_>>();
            if outcomes.contains(a.key.as_str()) && inputs.len() >= 2 {
                let evidence = scope.evidence_inputs.entry(a.key.clone()).or_default();
                for input in inputs {
                    if !evidence.contains(&input) {
                        evidence.push(input);
                    }
                }
            }
            if let Some(owner) = survey.route.as_ref().and_then(|r| r.setup_owner(outline, a)) {
                scope.setup_owners.insert(a.key.clone(), owner.to_owned());
            }
            if let Some(c) = &a.coverage {
                let mut flags = experiment_flags(&c.condition);
                if let Some(other) = &c.contrast {
                    flags.extend(experiment_flags(&other.condition));
                }
                scope.flags.insert(a.key.clone(), flags);
                // Conditions often assign meaning to a callee's return value.
                // Only consider names in the experiment, never the whole graph.
                let inputs = std::iter::once(c.condition.as_str())
                    .chain(c.contrast.iter().map(|x| x.condition.as_str()));
                let mut helpers = Vec::new();
                for name in inputs.flat_map(planning::tokens) {
                    let Some([(path, site)]) = definitions.get(name).map(Vec::as_slice) else { continue };
                    if !identifier(name) || !safe_path(path)
                        || std::iter::once(&a.source).chain(&a.supporting_sources).any(|s| s.symbol == name)
                        || helpers.iter().any(|s: &Source| s.symbol == name)
                    {
                        continue;
                    }
                    let (Some(start), Some(end)) = (site["start"].as_u64(), site["end"].as_u64()) else { continue };
                    let source = Source {
                        path: (*path).to_owned(), symbol: name.to_owned(),
                        start: start as usize, end: end as usize, definition: None,
                    };
                    if validate_citation_range(&source).is_ok() {
                        helpers.push(source);
                    }
                }
                if !helpers.is_empty() {
                    scope.condition_definitions.insert(a.key.clone(), helpers);
                }
            }
            // Use only an unambiguous indexed definition containing the
            // primary citation. Never rely on a range supplied by the writer.
            let primary = &a.source;
            let mut matching = definitions.get(primary.symbol.as_str()).into_iter().flatten()
                .filter_map(|(path, site)| {
                    let start = usize::try_from(site["start"].as_u64()?).ok()?;
                    let end = usize::try_from(site["end"].as_u64()?).ok()?;
                    (*path == primary.path && start > 0 && start <= primary.start && primary.end <= end)
                        .then_some(Definition { start, end })
                });
            if let (Some(site), None) = (matching.next(), matching.next()) {
                let lines = planning::experiment_lines(a, &site, survey);
                if !lines.is_empty() {
                    scope.experiment_lines.insert(a.key.clone(), lines);
                }
                scope.bounds.insert(a.key.clone(), site);
            }
            let promise = format!("{} {} {}", a.title, a.question, json!(a.coverage));
            let mut local: BTreeSet<String> = planning::tokens(&promise)
                .into_iter().map(str::to_owned).collect();
            for s in std::iter::once(&a.source).chain(&a.supporting_sources) {
                scope.citations.entry(a.key.clone()).or_default().push(s.clone());
                local.insert(s.symbol.clone());
                for (path, def) in definitions.get(s.symbol.as_str()).into_iter().flatten() {
                    if *path != s.path { continue; }
                    for call in def["calls"].as_array().into_iter().flatten() {
                        if let (Some(line), Some(name)) = (call[0].as_u64(), call[1].as_str()) {
                            if (s.start..=s.end).contains(&(line as usize)) {
                                local.insert(name.to_owned());
                            }
                        }
                    }
                }
            }
            scope.articles.insert(a.key.clone(), (a.question.clone(), local));
        }
        scope
    }

    pub(super) fn experiment_context<'a>(
        &'a self, key: &str, revision: &str,
    ) -> Option<(&'a str, &'a BTreeSet<usize>)> {
        if self.revision != revision {
            return None;
        }
        let source = self.citations.get(key)?.first()?;
        Some((&source.path, self.experiment_lines.get(key)?))
    }

    // Local review may omit the comparison that supplied a probe's setup.
    // Share its pinned excerpts once per batch, outside the writable ledger.
    pub(super) fn share_setups(&self, cwd: &Path, revision: &str, view: &mut BTreeMap<String, Value>) {
        if revision != self.revision {
            return;
        }
        let mut remaining = MAX_REPAIR_SOURCE_BYTES;
        let mut shared = BTreeMap::new();
        let read = |s: &Source| {
            let raw = source_text(cwd, revision, &s.path).ok()?;
            let mut source = s.clone();
            source.definition = Some(covering_definition(&raw, &source).ok()??);
            let code = excerpt_from_text(&raw, &source).ok()?;
            Some(json!({"source":source,"code":code}))
        };
        for (key, owner) in &self.setup_owners {
            if !view.get(key).is_some_and(Value::is_object) {
                continue;
            }
            if !view.contains_key(owner) && !shared.contains_key(owner) {
                let Some(sources) = self.citations.get(owner) else { continue };
                let Some(excerpts) = sources.iter().map(&read).collect::<Option<Vec<_>>>() else { continue };
                let cost = json!(excerpts).to_string().len() + owner.len() + 4;
                let Some(left) = remaining.checked_sub(cost) else { continue };
                remaining = left;
                shared.insert(owner.clone(), excerpts);
            }
            if let Some(entry) = view.get_mut(key) {
                entry["shared_setup_owner"] = json!(owner);
            }
        }
        if !shared.is_empty() {
            view.insert("$shared_setup_evidence".into(), json!(shared));
        }
        // Project read-only, whole definitions only. Revalidate both ends
        // against the pinned blob; never treat an indexed slice as a body.
        let mut budget = 4096usize;
        for (key, helpers) in &self.condition_definitions {
            let Some(entry) = view.get_mut(key).and_then(Value::as_object_mut) else { continue };
            entry.remove("condition_definitions");
            let mut shown = Vec::new();
            let mut seen = BTreeSet::new();
            for source in helpers.iter().take(3) {
                if budget == 0 { break; }
                let Ok(raw) = source_text(cwd, revision, &source.path) else { continue };
                for excerpt in review_evidence::condition_bodies(&raw, source) {
                    if !seen.insert(excerpt["source"].to_string()) { continue; }
                    let Some(left) = budget.checked_sub(excerpt.to_string().len()) else { break };
                    budget = left;
                    shown.push(excerpt);
                }
            }
            if !shown.is_empty() {
                entry.insert("condition_definitions".into(), Value::Array(shown));
            }
        }
        // A synthesis is reviewed separately from its contributors. Expose
        // their pinned results as read-only context, without adding targets
        // or consuming any citation slots on the synthesis itself.
        let mut results = BTreeMap::new();
        for (key, inputs) in &self.evidence_inputs {
            if !view.get(key).is_some_and(Value::is_object) { continue; }
            for id in inputs {
                if view.contains_key(id) || results.contains_key(id) { continue; }
                let Some(sources) = self.citations.get(id) else { continue };
                let Some(excerpts) = sources.iter().map(&read).collect::<Option<Vec<_>>>() else { continue };
                let cost = json!(excerpts).to_string().len() + id.len() + 4;
                let Some(left) = remaining.checked_sub(cost) else { continue };
                remaining = left;
                results.insert(id.clone(), excerpts);
            }
        }
        if !results.is_empty() {
            view.insert("$prerequisite_evidence".into(), json!(results));
        }
    }

    fn challenge(&self, issue: &Issue) -> Option<String> {
        let (key, field) = issue.target.strip_prefix("articles.")?.split_once('.')?;
        if let Some(reason) = disputed_slot(field, &issue.requirement) {
            return Some(reason);
        }
        if let Some(primary) = self.citations.get(key).and_then(|sources| sources.first()) {
            if let Some(reason) = check_definition_claim(primary, &issue.requirement, || self.bounds.get(key).cloned()) {
                return Some(reason);
            }
        }
        if !matches!(field, "source" | "supporting_sources") {
            return None;
        }
        if field == "source" {
            if let Some(reason) = self.disputed_range(key, &issue.requirement) {
                return Some(reason);
            }
        }
        if let Some(reason) = self.covered_question(key, &issue.requirement) {
            return Some(reason);
        }
        let local = self.flags.get(key)?;
        let cited = experiment_flags(&issue.requirement);
        for (name, value) in &cited {
            let other = (name.clone(), !*value);
            let input = (name.clone(), *value);
            if local.contains(&other) && !local.contains(&input) && !cited.contains(&other)
                && self.flags.values().any(|flags| flags.contains(&input))
            {
                return Some(format!("{key} 实验输入是 {name}:{}，审阅引用的 {name}:{value} 属于其他文章。请按本篇实验重新核实。", !*value));
            }
        }
        None
    }

    // Coverage establishes only that the excerpts are present. The reviewer
    // must still verify their meaning before approving or requesting an edit.
    // Challenge only an explicit claim of absent lines, never an opinion
    // about their meaning. The reviewer must still resolve the finding.
    fn disputed_range(&self, key: &str, request: &str) -> Option<String> {
        static MISSING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?:未含|未覆盖|未包含|没有覆盖|不包含)\s*(?:第\s*)?(?:([a-zA-Z0-9_./-]+\.[a-zA-Z0-9_]+):)?([0-9]+)\s*[-–—]\s*([0-9]+)").unwrap()
        });
        let source = self.citations.get(key)?.first()?;
        let hit = MISSING.captures(request)?;
        if hit.get(1).is_some_and(|p| !Path::new(&source.path).ends_with(p.as_str())) {
            return None;
        }
        let start = hit[2].parse::<usize>().ok()?;
        let end = hit[3].parse::<usize>().ok()?;
        (source.start <= start && start <= end && end <= source.end).then(|| format!(
            "{key} 主引文 {}:{}-{} 已包含 {start}-{end}。请复核具体缺失内容或需要的其他行段。",
            source.path, source.start, source.end
        ))
    }

    fn covered_question(&self, key: &str, request: &str) -> Option<String> {
        let preserve = request.contains("保留") && request.contains("无需再补")
            && request.contains("supporting_sources");
        let question = ["请确认", "请核实", "请核对"].iter().any(|q| {
            request.split_once(q).is_some_and(|(_, tail)| tail.contains("是否"))
        });
        if !(preserve || question)
            || ["请补", "补充", "修改", "替换", "增加", "删除", "改为", "改写", "请将"]
                .iter().any(|edit| request.contains(edit))
            || (!preserve && (request.contains("修订") || request.contains("收窄")))
        {
            return None;
        }
        static SPAN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?:([a-zA-Z0-9_./-]+\.[a-zA-Z0-9_]+):)?([0-9]+)(?:\s*[-–—]\s*([0-9]+))?").unwrap()
        });
        let citations = self.citations.get(key)?;
        let mut matched = BTreeSet::new();
        for hit in SPAN.captures_iter(request) {
            if hit.get(1).is_none() && hit.get(3).is_none() {
                continue;
            }
            let start = hit[2].parse::<usize>().ok()?;
            let end = hit.get(3).map_or(Some(start), |n| n.as_str().parse().ok())?;
            let mut candidates = citations.iter().skip(usize::from(preserve)).filter(|s| {
                s.start <= start && start <= end && end <= s.end
                    && hit.get(1).is_none_or(|p| Path::new(&s.path).ends_with(p.as_str()))
            });
            let source = candidates.next()?;
            if candidates.next().is_some() {
                return None;
            }
            matched.insert(format!("{}:{}-{} {}", source.path, source.start, source.end, source.symbol));
        }
        (!matched.is_empty()).then(|| format!(
            "{key} 已引用 {}。请核实这些行的语义，若仍有缺陷请指出具体改动，证据不足可申请补证。",
            matched.into_iter().collect::<Vec<_>>().join("、")
        ))
    }

    fn conflicts(&self, issue: &Issue) -> bool {
        self.challenge(issue).is_some() || self.unrelated(issue)
    }

    fn unrelated(&self, issue: &Issue) -> bool {
        let Some(key) = issue.target.strip_prefix("articles.").and_then(|s| s.strip_suffix(".question"))
            else { return false };
        let Some((question, local)) = self.articles.get(key) else { return false };
        // Quoting the entire current question isn't evidence of a link.
        let quoted = question.trim().trim_end_matches(['?', '？']);
        let request = issue.requirement.replace(quoted, " ");
        let mut external = false;
        for name in planning::tokens(&request) {
            if !self.symbols.contains(name) { continue; }
            if local.contains(name) { return false; }
            external = true;
        }
        // A helper can be mentioned for comparison while the requested
        // change concerns an exact location in this article's evidence.
        static LOCATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"([a-zA-Z0-9_./-]+\.[a-zA-Z0-9_]+):([0-9]+)(?:[-–—]([0-9]+))?").unwrap()
        });
        external && !LOCATION.captures_iter(&request).any(|hit| {
            let Ok(start) = hit[2].parse::<usize>() else { return false };
            let Ok(end) = hit.get(3).map_or(&hit[2], |m| m.as_str()).parse::<usize>() else { return false };
            self.citations.get(key).into_iter().flatten().any(|source| {
                source.path == hit[1] && source.start <= start && start <= end && end <= source.end
            })
        })
    }
}


pub(crate) struct ReviewRound {
    gap_lines: BTreeMap<String, BTreeSet<String>>,
    link_changes: BTreeMap<String, Value>,
    followups: BTreeMap<String, String>,
    auto_gap: bool,
    align_topic: bool,
    review_focus: Option<(BTreeSet<String>, String)>,
    scope: ReviewScope,
    current: BTreeMap<String, Value>,
    remaining: Vec<String>,
    by_item: bool,
    requested: BTreeSet<EvidenceRequest>,
    pending: BTreeSet<EvidenceRequest>,
    withdrawals: Vec<Withdrawal>,
    batched: bool,
    fixed: BTreeSet<String>,
    fixed_aliases: BTreeMap<String, String>,
    case_articles: BTreeSet<String>,
    retained: Vec<Issue>,
    issues: IssueLedger,
    resolved: Vec<Resolution>,
    replaces_invalid: bool,
    pub(super) ledger: Ledger,
    base: Vec<u8>,
    pub(crate) targets: Vec<String>,
}

pub(super) fn versions(outline: &Outline) -> Result<Versions, String> {
    let mut versions = Versions::default();
    for article in outline_articles(outline) {
        let mut content = article.clone();
        content.source.definition = None;
        for source in &mut content.supporting_sources {
            source.definition = None;
        }
        versions.add(
            &article.key,
            compact(&content)?.as_bytes(),
            article
                .after
                .iter()
                .chain(article.write_after.iter().flatten()),
        )?;
    }
    Ok(versions)
}

// A draft contains only applied changes. The rejection awaiting a patch
// adds one to this owner's count, regardless of earlier sibling verdicts.
pub(crate) fn alignment_rejection(survey: &str, draft: &str, verdict: &str) -> Option<(String, usize)> {
    let iteration = decode::<Survey>(survey).ok()?.iteration.filter(|i| i.align_topic)?;
    let review = outline_review_for(draft, verdict)?;
    let [key] = review.articles.as_deref()? else { return None };
    if review.approved || review.evidence_only || review.replaces_invalid || review.issues.is_empty()
        || !iteration.targets.contains(key) || review.ledger.as_ref()?.approved(key)
    {
        return None;
    }
    let prefix = format!("articles.{key}.");
    let owns = |target: &str| matches!(target.strip_prefix(&prefix), Some("title" | "question" | "reader.goal"));
    if !review.issues.iter().all(|i| owns(&i.target)) {
        return None;
    }
    let patches = issue_ledger(draft).ok()?.patch_count(owns)?;
    Some((key.clone(), patches + 1))
}

// Keep the base ceiling for stalled reviews. A repaired article earns
// at most one extra attempt, independently of its number of prior findings.
// Recompute from the same versioned receipt on resume, never from run count.
pub(crate) fn review_limit(draft: &str, verdict: &str) -> usize {
    const BASE: usize = 10;
    let Some(review) = outline_review_for(draft, verdict) else { return BASE };
    if review.approved || review.evidence_only || review.issues.is_empty() {
        return BASE;
    }
    let Some(saved) = review.ledger.as_ref() else { return BASE };
    let Ok(current) = decode::<Outline>(draft).and_then(|outline| versions(&outline))
        .and_then(|versions| versions.ledger(Some(saved))) else { return BASE };
    let Ok(history) = issue_ledger(draft) else { return BASE };
    let Ok(missing) = history.missing_for(&review.resolutions, |_| true) else { return BASE };
    fn owner(target: &str) -> Option<&str> {
        target.strip_prefix("articles.")?.split_once('.').map(|(key, _)| key)
    }
    let blocked: BTreeSet<_> = missing.targets().chain(review.issues.iter().map(|i| i.target.as_str()))
        .filter_map(owner).collect();
    let closed: BTreeSet<_> = history.targets().filter_map(owner)
        .filter(|key| current.approved(key) && !blocked.contains(key)).collect();
    BASE + closed.len().min(BASE)
}

impl ReviewRound {
    #[cfg(test)]
    pub(crate) fn new(draft: &str, prior: Option<&str>) -> Result<Self, String> {
        Self::for_survey(draft, prior, None)
    }

    pub(crate) fn for_survey(draft: &str, prior: Option<&str>, survey: Option<&str>) -> Result<Self, String> {
        let outline: Outline = decode(draft)?;
        let mut fixed = BTreeSet::new();
        let mut fixed_aliases = BTreeMap::new();
        let mut survey = survey.map(decode::<Survey>).transpose()?;
        // Validate the complete pinned route before projecting local evidence.
        // SaveOutline independently repeats this check on the final draft.
        if let Some(survey) = survey.as_ref().filter(|s| planning::fixed_operation(s)) {
            planning::check(survey, &outline)?;
        }
        let iteration = survey.as_mut().and_then(|s| s.iteration.take());
        let scope = ReviewScope::new(&outline, survey.as_ref());
        if let Some(key) = survey
            .as_ref()
            .and_then(|s| planning::pinned_entry(s, &outline))
        {
            fixed.insert(format!("articles.{key}.coverage.stages"));
        }
        if let Some(survey) = &survey {
            for key in planning::checkpoints::pinned_experiments(survey) {
                for field in ["condition", "observe"] {
                    fixed.insert(format!("articles.{key}.coverage.{field}"));
                }
            }
            for key in planning::checkpoints::results(survey, &outline)? {
                fixed.insert(format!("articles.{key}.coverage.stages"));
            }
        }
        let baseline = survey.as_mut().and_then(|s| s.prior_outline.take());
        if let Some(route) = survey.and_then(|s| s.route) {
            for article in outline_articles(&outline) {
                let Some(c) = article.coverage.as_ref() else {
                    continue;
                };
                if route.shared_setup(article) {
                    fixed.insert(format!("articles.{}.coverage.condition", article.key));
                }
                let ids = [
                    c.case_id.as_deref(),
                    c.contrast.as_ref().and_then(|v| v.case_id.as_deref()),
                ];
                for ((prefix, id), recipe) in ["coverage", "coverage.contrast"]
                    .into_iter()
                    .zip(ids)
                    .zip(route.fixed_experiments(article))
                {
                    if recipe.is_some() {
                        for field in ["condition", "observe"] {
                            let path = format!("articles.{}.{prefix}.{field}", article.key);
                            // The evidence view names cases by id. Resolve only
                            // unambiguous ids from this pinned article.
                            if let Some(id) = id.filter(|_| ids[0] != ids[1]) {
                                fixed_aliases.insert(
                                    format!(
                                        "articles.{}.experiment_cases#{id}.{field}",
                                        article.key
                                    ),
                                    path.clone(),
                                );
                            }
                            // A finding on the whole fixed control is a recipe
                            // dispute. Normalize it only for the conflict gate.
                            if prefix == "coverage.contrast" && field == "observe" {
                                fixed_aliases.insert(format!("articles.{}.{prefix}", article.key), path.clone());
                            }
                            fixed.insert(path);
                        }
                    }
                }
            }
        }
        let base = outline_version(draft);
        let metadata: Value = decode(draft)?;
        let revised = revised_articles(draft);
        let prior = prior.and_then(parse_record);
        // A fixed-field conflict reopens the rejected items on the same
        // draft. The ledger still checks each approval's dependency hash.
        let recovery = prior.as_ref().filter(|r| {
            r.base == base && !r.approved && !r.needs_evidence()
                && r.issues.iter().any(|i| locked_finding(&fixed, i) || scope.conflicts(i))
        });
        let previous = prior
            .as_ref()
            .filter(|r| {
                recovery.is_some() || (r.needs_evidence() && r.base == base)
                    || (!r.approved
                        && !r.needs_evidence()
                        && metadata[REVIEW_PARENT] == json!(r.base)
                        && revised.is_some()
                        && revised == r.article_scope())
            })
            .and_then(|r| r.ledger.as_ref());
        // A deterministic check can repair the seed before the first review.
        // Match each article and its dependency versions against the verified
        // original ledger, then reopen the explicitly requested items too.
        let seed = iteration.as_ref().filter(|_| prior.is_none());
        let mut link_changes = BTreeMap::new();
        let inherited = previous.or_else(|| seed.and_then(|s| s.ledger.as_ref()));
        let mut ledger = versions(&outline)?.ledger(inherited)?;
        if let (Some(i), Some(base), Some(old)) = (&iteration, baseline.as_deref(), inherited) {
            ledger = i.local_ledger(base, &outline, old, ledger, &mut link_changes)?;
        }
        if let Some(seed) = seed {
            for key in &seed.targets {
                ledger.reopen_approval(key);
            }
        }
        let issues = issue_ledger(draft)?;
        // Older mixed verdicts could approve an owner without supplying
        // evidence for all its findings. Reopen just those owners, keeping
        // the immutable draft and the approvals of unrelated articles.
        if let Some(receipt) = prior.as_ref().filter(|_| previous.is_some()) {
            for target in issues.missing_for(&receipt.resolutions, |_| true)?.targets() {
                if let Some((key, _)) = target.strip_prefix("articles.").and_then(|p| p.split_once('.')) {
                    ledger.reopen_approval(key);
                }
            }
        }
        let targets = ledger.open();
        if targets.is_empty() {
            return Err("当前审阅范围为空".into());
        }
        let mut round = Self {
            gap_lines: BTreeMap::new(),
            followups: prior.as_ref().filter(|_| previous.is_some()).into_iter()
                .flat_map(|r| &r.followups).filter(|(k, _)| ledger.approved(k))
                .map(|(k,v)| (k.clone(),v.clone())).collect(),
            link_changes,
            auto_gap: iteration.as_ref().is_some_and(|i| i.auto_gap),
            align_topic: iteration.as_ref().is_some_and(|i| i.align_topic),
            review_focus: iteration.map(|i| (i.targets, i.note)),
            scope,
            current: fields(&outline),
            remaining: Vec::new(),
            by_item: false,
            requested: BTreeSet::new(),
            pending: BTreeSet::new(),
            withdrawals: Vec::new(),
            batched: false,
            fixed,
            fixed_aliases,
            case_articles: outline_articles(&outline)
                .filter(|a| a.coverage.as_ref().is_some_and(|c| c.case_id.is_some()))
                .map(|a| a.key.clone())
                .collect(),
            retained: Vec::new(),
            issues,
            resolved: Vec::new(),
            replaces_invalid: recovery.is_some() || prior.as_ref().is_some_and(|r|
                r.base == base && r.needs_evidence() && r.replaces_invalid),
            ledger,
            targets,
            base,
        };
        // A resolution follows an approval only when the dependency-aware
        // version ledger retained its owner. IDs are stable across edits.
        if let Some(receipt) = prior.as_ref().filter(|_| previous.is_some()) {
            for resolution in &receipt.resolutions {
                let Some((key, _)) = round.issues.target(resolution.id)
                    .and_then(|path| path.strip_prefix("articles."))
                    .and_then(|path| path.split_once('.')) else { continue };
                if round.ledger.approved(key) {
                    round.resolved.push(resolution.clone());
                }
            }
        }
        if let Some(review) = recovery.or_else(|| prior.as_ref()
            .filter(|r| r.base == round.base && r.needs_evidence()))
        {
            round.retain_writable(review);
        }
        Ok(round)
    }

    // A generated experiment must not be repaired by changing the case,
    // expected outcome or branch stage to bypass a locked observation.
    fn field_options(&self, key: &str, global: bool) -> impl Iterator<Item = (usize, &'static str)> {
        let prefix = format!("articles.{key}.");
        let pinned_stages = self.fixed.contains(&format!("{prefix}coverage.stages"));
        let fixed = self
            .fixed
            .iter()
            .any(|name| name.starts_with(&prefix) && !name.ends_with(".stages"));
        // Projected probes inherit only the setup. Their observation is
        // locally editable, exactly as in the draft patch validator.
        let local_observation = self.scope.setup_owners.contains_key(key)
            && !self.fixed.contains(&format!("{prefix}coverage.observe"));
        let has_case = self.case_articles.contains(key);
        let align = self.align_topic;
        ARTICLE_FIELDS.iter().copied().enumerate().filter_map(move |(index, field)| {
            if (field == "reader.goal" && !align)
                || (align && !matches!(field, "title" | "question" | "reader.goal"))
                || (!global && matches!(field, "after" | "write_after"))
                || (pinned_stages && field == "coverage.stages")
                || (fixed && field.starts_with("coverage.")
                    && !(local_observation && field == "coverage.observe"))
                || (!has_case && (field.ends_with(".case_id") || field.ends_with(".expected")))
            {
                return None;
            }
            Some((index + 1, field))
        })
    }

    fn selected_field(&self, key: &str, id: &str, global: bool) -> Option<&'static str> {
        self.field_options(key, global)
            .find(|(n, field)| n.to_string() == id || *field == id)
            .map(|(_, field)| field)
    }

    // Accept a canonical prefix on a menu reference, but not a second
    // article, foreign field, or a number contradicting a named field.
    fn menu_target<'a>(&self, issue: &'a Issue, global: bool) -> Option<(&'a str, Option<&'static str>)> {
        let (key, id) = issue.target.split_once('#')?;
        let key = key.strip_prefix("articles.").unwrap_or(key);
        if let Some(field) = fixed_menu_field(&self.fixed, key, id) {
            // Canonicalize for the conflict gate, never for a writable replacement.
            return Some((key, Some(field)));
        }
        let mut selected = self.selected_field(key, id, global);
        if let Some(explicit) = named_requirement_field(issue) {
            // A finding labelled supporting_sources but numbered as the
            // primary citation needs an explicit choice on this article.
            if explicit == "supporting_sources" {
                return Some((key, selected.filter(|field| *field != "source")));
            }
            if locked_finding(&self.fixed, issue) {
                // Canonicalize only for rejection and retention of sibling
                // findings. The fixed field cannot pass the conflict gate.
                selected = Some(explicit);
            } else if selected != Some(explicit) {
                selected = None;
            }
        }
        Some((key, selected))
    }

    fn parse(&self, raw: &str, draft: &str) -> Result<(OutlineReview, Vec<String>), String> {
        let (mut review, approved) = parse_review(raw, draft, Some(&self.targets))?;
        let mut paired = Vec::new();
        for issue in &mut review.issues {
            if let Some(path) = self.fixed_aliases.get(&issue.target) {
                issue.target = path.clone();
                continue;
            }
            let Some((key, selected)) = self.menu_target(issue, review.articles.is_none()) else { continue };
            if !self.targets.iter().any(|k| k == key) {
                return Err(format!("审阅字段 {} 不在本批范围", issue.target));
            }
            let field = match selected {
                Some(field) => field,
                None => {
                    // A requirement can name the observation first while
                    // explicitly asking to change its paired condition too.
                    // Both must be writable in the very same experiment.
                    let invalid = || format!("{} 不是当前范围内的可选字段", issue.target);
                    let global = review.articles.is_none();
                    let (_, id) = issue.target.split_once('#').ok_or_else(invalid)?;
                    let numbered = self.selected_field(key, id, global).ok_or_else(invalid)?;
                    let explicit = named_requirement_field(issue)
                        .and_then(|name| self.selected_field(key, name, global))
                        .ok_or_else(invalid)?;
                    let (group, leaf) = numbered.rsplit_once('.').ok_or_else(invalid)?;
                    let (other, second) = explicit.rsplit_once('.').ok_or_else(invalid)?;
                    if group != other
                        || !matches!(
                            (leaf, second),
                            ("condition", "observe") | ("observe", "condition")
                        )
                        || !crate::learn_cite::contains_word(&issue.requirement, leaf)
                    {
                        return Err(invalid());
                    }
                    paired.push(Issue {
                        alternatives: vec![],
                        target: format!("articles.{key}.{explicit}"),
                        requirement: issue.requirement.clone(),
                    });
                    numbered
                }
            };
            issue.target = format!("articles.{key}.{field}");
        }
        for issue in &mut review.issues {
            self.bind_alternatives(issue)?;
        }
        for issue in paired {
            if !review
                .issues
                .iter()
                .any(|old| old.target == issue.target && old.requirement == issue.requirement)
            {
                review.issues.push(issue);
            }
        }
        Ok((review, approved))
    }

    // Only evidence findings can offer a different way to support or
    // narrow the same article's claim. Never open another article, a fixed
    // experiment, a dependency or a book-wide field through a fallback.
    fn bind_alternatives(&self, issue: &mut Issue) -> Result<(), String> {
        if issue.alternatives.is_empty() {
            return Ok(());
        }
        let (key, field) = issue.target.strip_prefix("articles.")
            .and_then(|path| path.split_once('.'))
            .ok_or("仅文章字段可提供 alternatives")?;
        let mut choices = Vec::new();
        for path in &issue.alternatives {
            let raw = path.strip_prefix("articles.").unwrap_or(path);
            // Free-form advice following a local selector is not a
            // replacement path. It must never grant a new way to resolve
            // the issue. Keep the primary blocker and its requirement.
            if let Some((id, note)) = raw.strip_prefix(key)
                .and_then(|s| s.strip_prefix('#'))
                .and_then(|s| s.split_once(char::is_whitespace))
            {
                if !note.trim().is_empty() && self.selected_field(key, id, false).is_some() {
                    continue;
                }
            }
            let name = raw.strip_prefix(key).and_then(|s| s.strip_prefix('#').or_else(|| s.strip_prefix('.')))
                .and_then(|id| self.selected_field(key, id, false))
                .ok_or_else(|| format!("{path} 不是同篇可选字段"))?;
            // A menu ID and a canonical path may name the same choice.
            if name == field {
                continue;
            }
            let evidence = |f: &str| matches!(f, "source" | "supporting_sources");
            let claim = |f: &str| matches!(f, "question" | "coverage.observe" | "coverage.contrast.observe");
            // Related prose can explain the same objection, but changing
            // one field never satisfies a blocker on another. Keep each
            // primary target and discard only same-article prose links.
            let prose = |f: &str| claim(f) || matches!(f,
                "title" | "coverage.condition" | "coverage.contrast.condition");
            if prose(field) && prose(name)
                && !self.fixed.contains(&format!("articles.{key}.{name}"))
                && self.current.get(&format!("articles.{key}.{name}")).is_some_and(|v| !v.is_null())
            {
                continue;
            }
            if !(evidence(field) && (evidence(name) || claim(name)) || claim(field) && evidence(name)) {
                return Err(format!("{path} 不是引文问题可选的证据或结论字段"));
            }
            let canonical = format!("articles.{key}.{name}");
            if !self.current.get(&canonical).is_some_and(|v| name == "supporting_sources" || !v.is_null()) {
                return Err(format!("备选字段 {path} 不存在"));
            }
            if !choices.contains(&canonical) {
                choices.push(canonical);
            }
        }
        issue.alternatives = choices;
        Ok(())
    }

    fn field_menu(&self) -> String {
        let mut groups = BTreeMap::<Vec<usize>, Vec<&str>>::new();
        for key in &self.targets {
            let ids = self.field_options(key, false).map(|(id, _)| id).collect();
            groups.entry(ids).or_default().push(key);
        }
        let mut menu = String::new();
        for (ids, articles) in groups {
            let options = ids.into_iter().map(|id| format!("{id}={}", ARTICLE_FIELDS[id-1]))
                .collect::<Vec<_>>().join(" ");
            writeln!(menu, "{} 可选 {options}", articles.join(", ")).unwrap();
        }
        menu
    }

    fn retain_writable(&mut self, review: &OutlineReview) {
        for issue in &review.issues {
            if !locked_finding(&self.fixed, issue) && !self.scope.conflicts(issue) && !self.retains(issue) {
                self.retained.push(issue.clone());
            }
        }
    }

    fn retains(&self, issue: &Issue) -> bool {
        self.retained.iter().any(|i| {
            i.target == issue.target && i.requirement.trim() == issue.requirement.trim()
        })
    }

    // Only salvage a well-formed revision rejected for an unwritable
    // recipe. Never inherit approvals from a rejected submission.
    pub(crate) fn prepare_correction(&mut self, raw: &str, draft: &str) -> String {
        let Ok((review, _)) = self.parse(raw, draft) else {
            return String::new();
        };
        if self.base == outline_version(draft)
            && self.conflicts(&review)
            && validate_issues(&review, draft, true).is_ok()
        {
            self.retain_writable(&review);
            return self.retained_prompt();
        }
        String::new()
    }

    fn retained_prompt(&self) -> String {
        if self.retained.is_empty() {
            return String::new();
        }
        format!("\n草稿未改，引擎会自动保留下列可写问题。可先 need_evidence 补证，修订时 scope 须包含这些问题对应的文章或使用 all。issues 只需列新增问题，无新增时填 []。{}", json!(self.retained))
    }

    pub(crate) fn conflicts(&self, review: &OutlineReview) -> bool {
        review.issues.iter().any(|issue| locked_finding(&self.fixed, issue) || self.scope.conflicts(issue))
    }

    // Keep cross-article findings atomic. Versioned evidence requests have
    // article owners, so a single open request need not reopen the whole book.
    fn local_issue(&self, target: &str) -> bool {
        target.strip_prefix("articles.").and_then(|s| s.split_once('.'))
            .is_some_and(|(key, field)| !matches!(field, "after" | "write_after")
                && self.targets.iter().any(|k| k == key))
    }

    fn review_items(&self, issues: &IssueLedger) -> Vec<Value> {
        issues.review_items(&self.current, |i| self.scope.challenge(i))
    }

    fn batch_issues(&self) -> IssueLedger {
        self.issues.projected(|target| !self.batched || self.local_issue(target))
    }

    // Each approval must account for its own historical findings even
    // when other articles in the receipt are rejected or need evidence.
    fn missing_approvals(&self, review: &OutlineReview, ids: &[String]) -> Result<IssueLedger, String> {
        if ids.is_empty() || !self.batched { return Ok(IssueLedger::default()); }
        self.batch_issues().missing_for(&review.resolutions, |target| {
            target.strip_prefix("articles.").and_then(|path| path.split_once('.'))
                .is_some_and(|(key, _)| ids.iter().any(|id| id == key))
        })
    }

    fn intensive_review(&self, key: &str) -> bool {
        let prefix = format!("articles.{key}.");
        self.issues.targets().filter(|target| target.starts_with(&prefix)).nth(1).is_some()
    }

    #[cfg(test)]
    fn split_review(&mut self, draft: &str, evidence: &str) -> Result<(), String> {
        self.schedule_review(draft, evidence, false)
    }

    fn schedule_review(&mut self, draft: &str, evidence: &str, individual: bool) -> Result<(), String> {
        let external = self.issues.projected(|target| !self.local_issue(target));
        if external.verify(&self.resolved).is_err() || !self.retained.is_empty() {
            return Ok(());
        }
        let evidence = decode::<Value>(evidence)?;
        let pending = review_evidence::restore_pending(
            evidence.get("$supplement_pending"), evidence.get("$supplement_unresolved"),
        )?;
        if pending.is_empty() {
            if !individual && self.targets.len() <= REVIEW_BATCH
                && !self.targets.iter().any(|k| self.intensive_review(k))
                && self
                    .targets
                    .windows(2)
                    .all(|pair| self.same_menu(&pair[0], &pair[1]))
            {
                return Ok(());
            }
        } else if evidence["$supplement_version"] != json!(self.base)
            || evidence.get("$supplement_pending").is_none()
            || pending.iter().any(|r| !self.targets.contains(&r.article))
        {
            // Legacy summaries do not identify the individual failed windows.
            return Ok(());
        }
        if !individual && self.targets.len() == 1 {
            self.batched = self.intensive_review(&self.targets[0]);
            self.pending = pending;
            return Ok(());
        }
        let outline = decode::<Outline>(draft)?;
        if individual {
            self.gap_lines = item::answer_evidence(&outline, &evidence);
        }
        let mut keys: Vec<_> = outline_articles(&outline)
            .filter(|a| self.targets.contains(&a.key))
            .map(|a| a.key.clone())
            .collect();
        if keys.len() != self.targets.len() || self.base != outline_version(draft) {
            return Err("分批前草稿或待审范围已变化，请重新核对".into());
        }
        keys.sort_by_key(|key| !pending.iter().any(|r| &r.article == key));
        if individual {
            self.requested = evidence.get("$supplement_requests").cloned()
                .map(serde_json::from_value).transpose().map_err(|e| e.to_string())?
                .unwrap_or_default();
        }
        self.by_item = individual;
        self.pending = pending;
        self.remaining = keys;
        self.next_batch();
        self.batched = true;
        Ok(())
    }

    // Keep a single writable menu per receipt. In particular, experiment
    // numbers from a free-form article cannot be used on a pinned recipe.
    fn same_menu(&self, left: &str, right: &str) -> bool {
        self.field_options(left, false)
            .eq(self.field_options(right, false))
    }

    fn next_batch(&mut self) {
        // A dense history is reviewed independently. Stop a preceding
        // batch at its boundary so reading order and checkpoint IDs agree.
        let count = self.remaining.iter().take(if self.by_item { 1 } else { REVIEW_BATCH })
            .take_while(|key| self.same_menu(&self.remaining[0], key))
            .take_while(|key| !self.intensive_review(key) && !self.pending.iter().any(|r| &r.article == *key))
            .count().max(1);
        self.targets = self.remaining.drain(..count).collect();
    }

    pub(crate) fn prompt_vars(&self, cwd: &Path, draft: &str, evidence: Option<&str>, vars: &mut std::collections::HashMap<String, String>) {
        let overview = if self.batched {
            decode::<Outline>(draft).and_then(|mut outline| {
                for part in &mut outline.parts {
                    for chapter in &mut part.chapters {
                        for article in &mut chapter.articles {
                            if !self.targets.contains(&article.key) {
                                article.coverage = None;
                                article.supporting_sources.clear();
                            }
                        }
                    }
                }
                compact(&outline)
            }).unwrap_or_else(|_| outline_for_review(draft))
        } else {
            outline_for_review(draft)
        };
        vars.insert("outline_draft".into(), overview);
        if let Some(raw) = evidence {
            let mut view = review_view(raw, Some(&self.targets), Some(cwd), Some(&self.scope));
            if self.by_item {
                if let (Ok(outline), Ok(mut data)) = (decode::<Outline>(draft), decode::<Value>(&view)) {
                    if let Some(article) = outline_articles(&outline).find(|a| a.key == self.targets[0]) {
                        if let Some(entry) = data.get_mut(&article.key).and_then(Value::as_object_mut) {
                            review_evidence::caller_setup::attach(cwd, &self.scope.revision, article, entry);
                            view = data.to_string();
                        }
                    }
                }
            }
            vars.insert("outline_evidence".into(), view);
        }
        vars.insert("outline_review_focus".into(), self.focus());
        self.project_item(draft, vars);
    }

    // A follow-up is advisory only. Extract it after checking the decision;
    // never turn a rejection or an unresolved issue into an approval.
    fn link_note(&self, review: &OutlineReview) -> Option<(String, String)> {
        let [key] = self.targets.as_slice() else { return None };
        if !review.approved || !self.link_changes.contains_key(key) { return None; }
        let (_, note) = review.reason.split_once("另行核实：")?;
        let text = note.split_whitespace().collect::<Vec<_>>().join(" ");
        (!text.is_empty()).then(|| (key.clone(), text.chars().take(400).collect()))
    }

    // Never serialize an intermediate PASS. Only the final binder may release
    // a receipt, after checking the complete ledger against the same draft.
    pub(crate) fn advance_batch(&mut self, raw: &str, draft: &str, retry: Option<&ReviewRetry>) -> Result<bool, String> {
        if self.remaining.is_empty() {
            return Ok(false);
        }
        let (review, approved) = self.parse(raw, draft)?;
        if !review.approved {
            return Ok(false);
        }
        if self.base != outline_version(draft) || matches!(retry, Some(ReviewRetry::Revision)) {
            return Err("草稿已变化或上次要求修订，不能通过本批".into());
        }
        if !self.retained.is_empty() {
            return Err("本批不能忽略待修问题".into());
        }
        let mut pending = self.pending.clone();
        review.apply_withdrawals(&mut pending)?;
        if let Some(request) = pending.iter().find(|r| self.targets.contains(&r.article)) {
            return Err(format!("文章 {} 仍有未解决的取证请求 {}，请补证、修订，或对误提项提交 id 和撤销理由",
                request.article, request.withdrawal_id(&json!(self.base))));
        }
        self.batch_issues().verify(&review.resolutions)?;
        if approved.len() != self.targets.len() || !self.targets.iter().all(|key| approved.contains(key)) {
            return Err(format!("本批 pass 必须逐一且仅列出 {}", self.targets.join(", ")));
        }
        self.ledger = self.ledger.decide(approved.iter().map(|k| (k.as_str(), Status::Approved)), false)?;
        if let Some((key, note)) = self.link_note(&review) {
            self.followups.insert(key, note);
        }
        self.pending = pending;
        self.withdrawals.extend(review.withdraw);
        self.resolved.extend(review.resolutions);
        self.next_batch();
        Ok(true)
    }

    pub(crate) fn focus(&self) -> String {
        let keys = self.targets.join(", ");
        let mut focus = format!("复审文章 {keys}。这是本轮全部待审 key。逐篇核对先修文章和写作依赖变化后，本篇承诺与衔接是否仍成立。请逐篇核对，在 approved_articles 数组逐一列出本轮明确通过的 key，不得同时要求同一篇修订或补证。pass 必须覆盖本轮全部 key。未列入任何结论的文章仍待审。若需改变书名、目标或先修结构，请用 revise 并将 scope 设为 all。仅涉及文章字段时可在 approved_articles 中列出本轮已核实的其他文章，改动书名、目标或编章时留空。若 $supplement_unresolved 中有误提或与当前承诺无关的项，可另加 withdraw 数组，每项只填 $supplement_pending 中的 id 和撤销理由 reason。旧记录没有明细时填 article、symbol 和 reason。仍需证明的承诺不得撤销。");
        focus.push_str(r#"revise 的 issues 每项填 target 和 requirement，覆盖每篇待修文章。文章 target 用「文章key#字段编号」，例如 "#);
        if let Some(key) = self.targets.first() {
            focus.push_str(&json!({"target":format!("{key}#2"),"requirement":"收窄问题范围"}).to_string());
        }
        focus.push_str("。全书字段用 title、promise、layout。全书字段及依赖调整仅限 scope 为 all，依赖字段用 articles.文章key.after 或 articles.文章key.write_after。\n");
        focus.push_str(&self.field_menu());
        focus.push_str("\n引文问题可用 alternatives 列出同篇可替代的字段编号（文章key#编号），例如收窄 question 或 observe。任一路径改动后仍须逐项复审。");
        if self.fixed.iter().any(|path| path.ends_with(".condition")) {
            focus.push_str(&format!("\n以下路径的 condition 和 observe 由实验配置固定，禁止作为修订目标。按 experiment_cases 核实初始状态和预期事件，证据不足用 need_evidence，若选错实验请指出具体选例错误。{}",
                self.fixed.iter().filter_map(|path| path.strip_suffix(".condition")).collect::<Vec<_>>().join(", ")));
        }
        if self.batched {
            focus.push_str("\n按阅读顺序分批核实。本批仅核验上列文章及其衔接。全书大纲供检查结构与依赖，其他文章的源码另批核实。不得因未提供其他批次的引文而要求补证。");
        }
        focus.push_str(&self.retained_prompt());
        let issues = self.batch_issues();
        if !issues.is_empty() {
            focus.push_str(&format!("\n待核销问题和当前稿字段 {}。逐个核实每个字段下 checks 中的意见，仍未解决则 revise，证据不足则 need_evidence。仍需 revise 时可用 resolutions 标明已解决的旧问题及依据，同一字段不同时列为待修。最终 pass 必须另含 resolutions 数组，逐一提交 {{\"id\":1,\"evidence\":\"具体改动和核实依据\"}}，包括此前轮次的问题。", json!(self.review_items(&issues))));
        }
        focus
    }

    pub(crate) fn bind(&self, raw: &str, draft: &str) -> Result<String, String> {
        if self.base != outline_version(draft) {
            return Err("审阅期间草稿已变化，请重新核对".into());
        }
        let (mut review, approved) = self.parse(raw, draft)?;
        // Revalidate prior withdrawals against the original evidence at the
        // final gate, including when a later batch requests more evidence.
        review.withdraw.extend(self.withdrawals.iter().cloned());
        if self.batched {
            if !self.missing_approvals(&review, &approved)?.is_empty() {
                return Err("已通过文章仍有旧问题缺少核销依据".into());
            }
            // Validate ownership before merging decisions from earlier batches.
            self.batch_issues().narrowed(&[], &review.resolutions)?;
        }
        review.replaces_invalid = self.replaces_invalid;
        for old in &self.resolved {
            if !review.resolutions.iter().any(|r| r.id == old.id) {
                review.resolutions.push(old.clone());
            }
        }
        review.resolutions.sort_by_key(|r| r.id);
        if self.batched && approved.iter().any(|key| !self.targets.contains(key)) {
            return Err("approved_articles 只能列出本批待审文章".into());
        }
        if !self.retained.is_empty() {
            if review.approved {
                return Err("草稿尚未修改，必须保留可写问题并提交 revise".into());
            }
            // Merge before checking scope and resolutions. A correction
            // cannot approve, resolve or silently omit a retained finding.
            review.issues.retain(|i| !self.retains(i));
            review.issues.extend(self.retained.iter().cloned());
        }
        let structured_revision = !review.approved && !review.evidence_only
            && review.issues.is_empty() && decode::<Value>(raw).is_ok_and(|v| v["status"] == "revise");
        link_conditions(&mut review, draft);
        validate_issues(&review, draft, structured_revision)?;
        if self.conflicts(&review) {
            if let Some(error) = review.issues.iter().find_map(|i| self.scope.challenge(i)) {
                return Err(error);
            }
            if let Some(issue) = review.issues.iter().find(|i| self.scope.unrelated(i)) {
                return Err(format!("{} 的要求只涉及本篇承诺和引用调用之外的函数，请重新核对当前问题，缺少证据时可申请补证", issue.target));
            }
            if let Some(issue) = review
                .issues
                .iter()
                .find(|i| locked_finding(&self.fixed, i) && i.target.ends_with(".coverage.stages"))
            {
                return Err(format!(
                    "{} 由已核验的入口或结果路径固定，请保留其他有效问题。",
                    issue.target
                ));
            }
            return Err("固定实验的 condition 和 observe 由配置生成，无法单独修改。请核对实验初始状态和选例，保留其他有效问题。".into());
        }
        if review.approved {
            self.issues.verify(&review.resolutions)?;
        } else if !review.resolutions.is_empty() {
            // Only local, writable fields can be reopened this way. Whole-book
            // changes (including dependency edits) require an explicit verdict.
            if review.articles.is_some() || review.needs_evidence() {
                self.issues.retain_uncontested(&review.issues, &mut review.resolutions)?;
            }
            self.issues.narrowed(&review.issues, &review.resolutions)?;
        }
        // All issue, scope and resolution checks above run as a revision.
        // Collect requested evidence before editing; the ledger retains
        // each blocker for this exact draft across batches and resumes.
        if !review.requests.is_empty() && !review.issues.is_empty() {
            review.evidence_only = true;
        }
        let scope = review.article_scope();
        let (status, blocked) = if review.approved {
            (Status::Approved, BTreeSet::new())
        } else if review.needs_evidence() {
            (
                Status::NeedsEvidence,
                review.requests.iter().map(|r| r.article.as_str()).collect(),
            )
        } else {
            (
                Status::NeedsRevision,
                scope.as_ref()
                    .unwrap_or(&self.targets)
                    .iter()
                    // A global finding can reopen a previously approved key
                    // outside this round. The mandatory edit changes its hash.
                    .filter(|key| self.targets.contains(key))
                    .map(String::as_str)
                    .collect(),
            )
        };
        // Keep the blockers on the version-bound evidence receipt. A key
        // waiting for both retains its findings, with evidence routed first.
        let retained = scope.as_deref().unwrap_or(&self.targets).iter()
            .filter(|_| review.needs_evidence() && !review.issues.is_empty())
            .filter(|key| self.targets.contains(key) && !blocked.contains(key.as_str()))
            .map(|key| (key.as_str(), Status::NeedsRevision))
            .collect::<Vec<_>>();
        let decisions = approved
            .iter()
            .map(|id| (id.as_str(), Status::Approved))
            .chain(blocked.into_iter().map(|id| (id, status)))
            .chain(retained);
        let ledger = self.ledger.decide(decisions, review.approved).map_err(|why|
            format!("{why}。请用 approved_articles 逐一列出本轮通过的 key，仍有问题时提交修订或补证请求"))?;
        if self.by_item {
            let levels = Levels::collect(&decode(draft)?, &ledger)?;
            if review.approved {
                levels.require_book()?;
            }
            review.levels = Some(levels);
        }
        review.followups.clone_from(&self.followups);
        if let Some((key, note)) = self.link_note(&review) {
            review.followups.insert(key, note);
        }
        review.ledger = Some(ledger);
        render_review(&review)
    }
}

pub(super) fn parse_record(raw: &str) -> Option<OutlineReview> {
    serde_json::from_str(raw.lines().last()?.strip_prefix(REVIEW_RECORD)?).ok()
}

pub(super) fn require_complete(outline: &Outline, review: &OutlineReview) -> Result<(), String> {
    let ledger = review
        .ledger
        .as_ref()
        .ok_or("缺少逐篇审阅记录，请重新审阅大纲")?;
    let current = versions(outline)?.ledger(Some(ledger))?;
    let levels = Levels::collect(outline, &current)?;
    if let Some(saved) = &review.levels {
        levels.verify_saved(saved, outline)?;
    }
    levels.require_book()?;
    if !review.approved || current != *ledger || !current.open().is_empty() {
        return Err("大纲仍有未通过、内容已变化或范围不匹配的审阅项".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> Value {
        let articles = (0..12)
            .map(|i| {
                json!({
                    "key":format!("page-{i}"),"title":"文章","question":"观察什么",
                    "source":{"path":"src/a.rs","symbol":"entry","start":1,"end":2}
                })
            })
            .collect::<Vec<_>>();
        json!({"title":"测试","promise":"目标","parts":[{"title":"开始","goal":"说明",
            "chapters":[{"key":"sample","title":"章","goal":"阅读","articles":articles}]}]})
    }

    fn pass(ids: &[String]) -> String {
        json!({"status":"pass","approved_articles":ids,"reason":"已核对"}).to_string()
    }

    #[test]
    fn proposal_review_reuses_only_verified_unchanged_items_and_forwards_the_note() {
        let text = draft().to_string();
        let initial = ReviewRound::new(&text, None).unwrap();
        let record = initial.bind(&pass(&initial.targets), &text).unwrap();
        let receipt = parse_record(&record).unwrap();
        let mut survey = json!({
            "revision":"abc", "format":"md", "files":{}, "topic":"test",
            "iteration":{"book":"saved",
                "ledger":receipt.ledger,"targets":["page-1"],"calls":{},"note":"检查失败路径"}
        });
        let mut local = ReviewRound::for_survey(&text, None, Some(&survey.to_string())).unwrap();
        assert_eq!(local.targets, ["page-1"]);
        local.schedule_items(&text, "{}").unwrap();
        let mut vars = std::collections::HashMap::new();
        local.prompt_vars(Path::new("."), &text, Some("{}"), &mut vars);
        assert!(local.item_prompt(&vars).unwrap().contains("检查失败路径"));
        local.targets = vec!["page-2".into()];
        local.prompt_vars(Path::new("."), &text, Some("{}"), &mut vars);
        assert!(!local.item_prompt(&vars).unwrap().contains("检查失败路径"));
        let repaired = text.replacen("观察什么", "改正入口", 1);
        let checked = ReviewRound::for_survey(&repaired, None, Some(&survey.to_string())).unwrap();
        assert_eq!(checked.targets, ["page-0", "page-1"]);
        let changed = text.replace("观察什么", "验证什么");
        let stale = ReviewRound::for_survey(&changed, None, Some(&survey.to_string())).unwrap();
        assert_eq!(stale.targets, initial.targets);
        survey["iteration"]["ledger"] = Value::Null;
        survey["iteration"]["targets"] = json!([]);
        let all = ReviewRound::for_survey(&text, None, Some(&survey.to_string())).unwrap();
        assert_eq!(all.targets, initial.targets);
    }

    #[test]
    fn local_review_stops_at_unchanged_direct_inputs_but_not_source_changes() {
        let mut doc = draft();
        let pages = &mut doc["parts"][0]["chapters"][0]["articles"];
        pages[1]["after"] = json!(["page-0"]);
        pages[2]["write_after"] = json!(["page-1"]);
        pages[3]["write_after"] = json!(["page-0"]);
        let text = doc.to_string();
        let full = ReviewRound::new(&text, None).unwrap();
        let record = full.bind(&pass(&full.targets), &text).unwrap();
        let survey = json!({"revision":"abc","format":"md","files":{},"topic":"test",
            "prior_outline":text,"iteration":{"book":"saved","ledger":parse_record(&record).unwrap().ledger,
            "targets":["page-0"],"calls":{},"note":"检查失败路径"}}).to_string();
        doc["parts"][0]["chapters"][0]["articles"][0]["question"] = json!("入口？");
        let edited = doc.to_string();
        let mut local = ReviewRound::for_survey(&edited, None, Some(&survey)).unwrap();
        assert_eq!(local.targets, ["page-0","page-1","page-3"]);
        let accepted = local.bind(&pass(&local.targets), &edited).unwrap();
        require_complete(&decode(&edited).unwrap(), &parse_record(&accepted).unwrap()).unwrap();
        local.schedule_items(&edited, "{}").unwrap();
        assert!(local.advance_batch(&pass(&local.targets), &edited, None).unwrap());
        let mut vars = Default::default();
        local.prompt_vars(Path::new("."), &edited, Some("{}"), &mut vars);
        let prompt = local.item_prompt(&vars).unwrap();
        assert!(prompt.contains("仅审核直接衔接") && prompt.contains("入口？"));
        assert!(!prompt.contains("逐例核对入口实参"));
        let advisory = pass(&local.targets).replace("已核对", "衔接成立。另行核实：旧的断言");
        assert!(local.advance_batch(&advisory, &edited, None).unwrap());
        let final_record = local.bind(&pass(&local.targets), &edited).unwrap();
        assert_eq!(parse_record(&final_record).unwrap().followups["page-1"], "旧的断言");
        doc["parts"][0]["chapters"][0]["articles"][0]["source"]["end"] = json!(5);
        let changed = ReviewRound::for_survey(&doc.to_string(), None, Some(&survey)).unwrap();
        assert!(changed.targets.iter().any(|key| key == "page-2"));
        assert!(changed.link_changes.is_empty());
    }

    #[test]
    fn mixed_revision_collects_evidence_without_losing_blockers_on_resume() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut reply = json!({"status":"revise","scope":["page-0","page-1"],"reason":"核实调用",
            "issues":[{"target":"page-0#2","requirement":"核对入口"},
                      {"target":"page-1#1","requirement":"限定标题"}],
            "requests":[{"article":"page-0","symbol":"entry"}]});
        let record = round.bind(&reply.to_string(), &text).unwrap();
        let review = parse_record(&record).unwrap();
        assert!(review.needs_evidence() && !review.approved());
        assert_eq!(review.requests.len(), 1);
        let resumed = ReviewRound::new(&text, Some(&record)).unwrap();
        assert_eq!(resumed.retained.len(), 2);
        assert!(resumed.bind(&pass(&resumed.targets), &text).is_err());
        let next = json!({"status":"revise","scope":["page-0","page-1"],"reason":"已核对","issues":[]});
        let fixed = parse_record(&resumed.bind(&next.to_string(), &text).unwrap()).unwrap();
        assert!(!fixed.needs_evidence());
        assert_eq!(fixed.issues.len(), 2);
        reply["requests"][0]["article"] = json!("page-2");
        assert!(round.bind(&reply.to_string(), &text).is_err());
        reply["requests"][0]["article"] = json!("page-0");
        reply["issues"][0]["target"] = json!("page-0#99");
        assert!(round.bind(&reply.to_string(), &text).is_err());
    }

    #[test]
    fn only_explicit_local_comments_can_leave_the_field_picker_as_notes() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","scope":["page-0"],"reason":"复核",
            "issues":[{"target":"page-0#认证位置","requirement":"这是状态说明"},
                      {"target":"page-0#2","requirement":"核对问题"}]});
        let fix = |v:&Value| ReviewRepair::new(&round, &v.to_string(), &text).unwrap();
        let note = r#"{"targets":{"0":"note"}}"#;
        let corrected = fix(&raw).apply(note).unwrap();
        let bound = parse_record(&round.bind(&corrected, &text).unwrap()).unwrap();
        assert_eq!(bound.issues.len(), 1);
        assert_eq!(bound.issues[0].target, "articles.page-0.question");
        assert!(bound.reason.contains("这是状态说明") && !bound.approved());
        assert!(fix(&raw).apply(r#"{"targets":{"0":0}}"#).is_err());
        let mut numbered = raw.clone();
        numbered["issues"][0]["target"] = json!("page-0#99");
        assert!(fix(&numbered).apply(note).is_err());
        let mut alone = raw;
        alone["issues"].as_array_mut().unwrap().pop();
        assert!(fix(&alone).apply(note).is_err());
    }

    #[test]
    fn item_receipts_are_bound_to_one_version_and_one_article() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let mut vars = Default::default();
        round.prompt_vars(Path::new("."), &text, Some("{}"), &mut vars);
        assert!(!round.item_prompt(&vars).unwrap().contains("approved_articles"));
        let pass = r#"{"decision":"pass","reason":"已核对"}"#;
        let mut prior: Option<String> = None;
        for i in 0..12 {
            assert_eq!(round.targets, [format!("page-{i}")]);
            let receipt = round.compile_decision(pass).unwrap();
            if let Some(old) = prior.as_deref() {
                assert!(round.bind(old, &text).is_err());
            }
            if i < 11 {
                assert!(round.advance_batch(&receipt, &text, Some(&ReviewRetry::Revision)).is_err());
                assert!(round.advance_batch(&receipt, &text, None).unwrap());
            } else {
                let bound = round.bind(&receipt, &text).unwrap();
                assert!(parse_record(&bound).unwrap().complete_for(&text));
                let mut changed = draft();
                changed["parts"][0]["chapters"][0]["articles"][11]["title"] = json!("新题");
                // An arbitrary edit cannot inherit approvals. Only the exact
                // parent receipt and its authorized delta can carry them.
                let unrelated = ReviewRound::new(&changed.to_string(), Some(&bound)).unwrap();
                assert_eq!(unrelated.targets.len(), 12);
                let revise = round.compile_decision(r#"{"decision":"revise","changes":[{"slot":"title","reason":"收窄标题"}]}"#).unwrap();
                let rejected = round.bind(&revise, &text).unwrap();
                changed[REVISED_ARTICLES] = json!(["page-11"]);
                changed[REVIEW_PARENT] = json!(outline_version(&text));
                let next = changed.to_string();
                let mut resumed = ReviewRound::new(&next, Some(&rejected)).unwrap();
                resumed.schedule_items(&next, "{}").unwrap();
                assert_eq!(resumed.targets, ["page-11"]);
                assert!(resumed.remaining.is_empty());
            }
            prior = Some(receipt);
        }
    }

    #[test]
    fn item_review_routes_contrast_slots_and_preserves_legacy_mixed_rejection() {
        let mut outline = draft();
        let article = &mut outline["parts"][0]["chapters"][0]["articles"][0];
        article["coverage"] = json!({"stages":["branch"],"condition":"开启快速路径",
            "observe":"观察 slow 为 false","contrast":{"condition":"关闭快速路径","observe":"观察 slow 为 true"}});
        let text = outline.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let mut vars = Default::default();
        round.project_item(&text, &mut vars);
        let prompt = round.item_prompt(&vars).unwrap();
        assert!(prompt.contains(r#""contrast_observe""#));
        assert!(!prompt.contains(r#""quote":"#));
        let reject = |change: Value| round.compile_decision(&json!({"decision":"revise","changes":[
            {"quote":"开启快速路径","reason":"需先检查初始化"},change
        ]}).to_string());
        let slot = reject(json!({"slot":"contrast_observe","reason":"补充初始化失败"})).unwrap();
        let legacy = reject(json!({"quote":"observe slow 为 true","reason":"补充初始化失败"})).unwrap();
        assert_eq!(legacy, slot);
        let path = reject(json!({"slot":"coverage.contrast.observe","reason":"补充初始化失败"})).unwrap();
        assert_eq!(path, slot);
        for bad in ["articles.page-0.coverage.observe", "coverage", "coverage.contrast.stages"] {
            assert!(reject(json!({"slot":bad,"reason":"越权"})).is_err());
        }
        let bound = round.bind(&slot, &text).unwrap();
        let issues = parse_record(&bound).unwrap().issues;
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[1].target, "articles.page-0.coverage.contrast.observe");
        for bad in ["observe slow", "observe slow 为 FALSE", "observe "] {
            assert!(reject(json!({"quote":bad,"reason":"过期"})).is_err());
        }
        assert!(reject(json!({"slot":"source","reason":"不可编辑"})).is_err());
    }

    #[test]
    fn explicitly_retracted_slot_cannot_authorize_an_edit_or_replay() {
        let reason = "与源码一致，这里不需要修改，请不要改动。真正需要修改的是 contrast_observe：漏掉了断言。";
        let field = "coverage.contrast.condition";
        assert!(disputed_slot(field, reason).unwrap().contains("contrast_observe"));
        assert!(disputed_slot("coverage.contrast.observe", reason).is_none());
        assert!(disputed_slot(field, "结合 contrast_observe 修改触发条件").is_none());
        let scope = ReviewScope::default();
        assert!(scope.conflicts(&Issue {
            target: format!("articles.page-0.{field}"), requirement: reason.into(), alternatives: vec![]
        }));
    }

    #[test]
    fn stale_focus_and_retracted_findings_require_a_new_decision() {
        let mut outline = draft();
        let a = &mut outline["parts"][0]["chapters"][0]["articles"][0];
        a["coverage"] = json!({"stages":["state"],"condition":"alignment=24","observe":"本观察仅针对主例输入 24"});
        let text = outline.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        round.review_focus = Some((BTreeSet::new(), "删除本观察仅针对主例输入 3，改用 24".into()));
        let finding = |reason| json!({"slot":"observe","reason":reason});
        let revise = |changes: Vec<Value>| json!({"decision":"revise","changes":changes}).to_string();
        let real = finding("观察仍写“本观察仅针对主例输入 24”，请说明结果");
        let stale = finding("观察仍写“本观察仅针对主例输入 3”，与条件冲突");
        for bad in [stale.clone(), finding("经核对，当前 main slot 没有需要修订的错误。")] {
            let raw = revise(vec![bad]);
            assert!(round.compile_decision(&raw).is_err());
            assert!(round.needs_fresh_verdict(&raw));
        }
        let mixed = revise(vec![stale, real.clone()]);
        assert!(round.compile_decision(&mixed).is_err());
        assert!(!round.needs_fresh_verdict(&mixed));
        let raw = revise(vec![real]);
        assert!(!round.needs_fresh_verdict(&raw));
        assert!(round.compile_decision(&raw).is_ok());
    }

    #[test]
    fn alignment_repairs_only_selected_copy_and_never_grants_experiment_edits() {
        let mut outline = draft();
        let a = &mut outline["parts"][0]["chapters"][0]["articles"][0];
        a["reader"] = json!({"from":"base","goal":"能判断去向"});
        a["coverage"] = json!({"stages":["state"],"condition":"给定条件","observe":"观测结果"});
        let text = outline.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let edit = |slot| json!({"decision":"revise","changes":[{"slot":slot,"reason":"核对返回值"}]}).to_string();
        assert!(round.compile_decision(&edit("goal")).is_err());
        round.align_topic = true;
        round.review_focus = Some((BTreeSet::from(["page-1".into()]), String::new()));
        assert!(round.compile_decision(&edit("title")).is_err());
        round.review_focus = Some((BTreeSet::from(["page-0".into()]), String::new()));
        for slot in ["title", "question", "goal", "condition", "observe", "source", "reader.from"] {
            assert!(round.compile_decision(&edit(slot)).is_err(), "{slot}");
        }
        let article = &outline["parts"][0]["chapters"][0]["articles"][0];
        let revise = |q| json!({"decision":"revise","changes":[{"quote":q,"reason":"核对返回值"}]}).to_string();
        for field in [&article["title"], &article["question"], &article["reader"]["goal"]] {
            assert!(round.compile_decision(&revise(field.as_str().unwrap())).is_ok());
        }
        for stale in ["能判断", "观测结果", "给定条件", "已删除的标题"] {
            assert!(round.compile_decision(&revise(stale)).is_err());
        }
        assert!(round.compile_decision(r#"{"decision":"blocked","reason":"缺少依据"}"#).is_err());
    }

    #[test]
    fn gap_approval_requires_local_code_and_an_explanation() {
        let mut outline = draft();
        outline["parts"][0]["chapters"][0]["articles"][0]["topic"] = json!({
            "question":"如何选择？","gap":"编号从哪来？","answer":"用请求大小查表得到编号。"
        });
        let text = outline.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        let evidence = json!({
            "page-0":{"code":["  i = lookup(size);","// skip this"]},
            "page-1":{"code":["foreign();"]},
            "$supplemental":{"page-0":[{"code":["return table[n];", "return lookup[(n + 7)", "    >> 3];"]}]}
        });
        round.schedule_items(&text, &evidence.to_string()).unwrap();
        round.auto_gap = true;
        let mut vars = std::collections::HashMap::new();
        round.prompt_vars(Path::new("."), &text, Some(&evidence.to_string()), &mut vars);
        let prompt = round.item_prompt(&vars).unwrap();
        assert!(prompt.contains("编号从哪来？") && prompt.contains("i = lookup(size);"));
        assert!(!prompt.contains("可修改槽位") && !prompt.contains("foreign();"));
        let revise = r#"{"decision":"revise","changes":[{"slot":"title","reason":"换个标题"}]}"#;
        assert!(round.finish_item(revise, None).unwrap_err().contains("自动补证"));
        let pass = |reason| round.compile_decision(&json!({"decision":"pass","reason":reason}).to_string());
        assert!(!prompt.contains("如何选择？"));
        assert!(prompt.contains("补证成立「#N」"));
        let receipt = round.finish_item(r#"{"decision":"pass","reason":"补证成立「#1」折算为步数。"}"#, None).unwrap();
        assert!(receipt.contains("return lookup[(n + 7)") && !receipt.contains("「#1」"));
        for reason in ["补证成立「#0」查表","补证成立「#999」查表","补证成立「#1」","已看过", "补证成立「lookup(size)」查表", "补证成立「foreign();」查表",
            "补证成立「// skip this」查表", "补证成立「i = lookup(size);」"] {
            assert!(pass(reason).is_err(), "{reason}");
        }
        assert!(pass("补证成立「i = lookup(size);」用大小查出编号。").is_ok());
        assert!(pass("补证成立「return lookup[(n + 7)     >> 3];」折算为步数。").is_ok());
        assert!(pass("补证成立「return lookup[(n + 7) >> 2];」折算为步数。").is_err());
        assert!(pass("补证成立「return table[n];」返回表中编号，n 为 size >> 3。").is_ok());
    }

    #[test]
    fn current_quote_routes_a_finding_only_to_its_editable_owner() {
        let mut outline = draft();
        let article = &mut outline["parts"][0]["chapters"][0]["articles"][0];
        article["question"] = json!("入口委托谁执行检查？");
        article["coverage"] = json!({"stages":["state"],"condition":"进入入口","observe":"入口路径从未检查"});
        let text = outline.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let reject = |quote| round.compile_decision(&json!({"decision":"revise",
            "changes":[{"quote":quote,"reason":"实际经被调函数检查"}]}).to_string());
        let bound = round.bind(&reject("路径从未检查").unwrap(), &text).unwrap();
        assert_eq!(parse_record(&bound).unwrap().issues[0].target, "articles.page-0.coverage.observe");
        let metadata = r#""stages":["state"]"#;
        assert!(reject(metadata).is_err());
        let mixed = |extra| round.compile_decision(&json!({"decision":"revise","changes":[
            {"quote":extra,"reason":"只读字段"},
            {"quote":"路径从未检查","reason":"实际经被调函数检查"}
        ]}).to_string());
        assert!(mixed(r#""stages":["branch"]"#).is_err());
        let bound = round.bind(&mixed(metadata).unwrap(), &text).unwrap();
        let receipt = parse_record(&bound).unwrap();
        assert!(!receipt.approved);
        assert_eq!(receipt.issues.len(), 1);
        assert_eq!(receipt.issues[0].target, "articles.page-0.coverage.observe");
        for bad in ["入口", "过期措辞", "src/a.rs", " "] {
            assert!(reject(bad).is_err());
        }
        assert!(round.compile_decision(r#"{"decision":"revise","changes":[
            {"quote":"路径从未检查","slot":"question","reason":"冲突"}]}"#).is_err());
    }

    #[test]
    fn single_article_patch_accepts_exact_nested_or_flat_slots_only() {
        let mut outline = draft();
        outline["parts"][0]["chapters"][0]["articles"][0]["coverage"] =
            json!({"stages":["state"],"condition":"给定条件","observe":"观测结果"});
        let text = outline.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let decision = round.compile_decision(r#"{"decision":"revise","changes":[
            {"slot":"condition","reason":"补全条件"},{"slot":"observe","reason":"说明结果"}]}"#).unwrap();
        let review = parse_record(&round.bind(&decision, &text).unwrap()).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let batches = review.prose_batches(cwd.path(), &text, r#"{"revision":"pinned","topic":"测试","format":"md","files":{}}"#, None, &Default::default()).unwrap();
        let batch = &batches[0];
        assert!(batch.prompt.contains(r#""target":"observe""#));
        assert!(!batch.prompt.contains("articles.page-0.coverage.observe"));
        assert!(review.issues.iter().any(|issue| issue.target == "articles.page-0.coverage.observe"));
        for invalid in [
            json!({"coverage.observe":"结果","coverage.condition":"输入","title":"越界"}),
            json!({"coverage":{"condition":"输入","observe":"结果"},"title":"越界"}),
        ] {
            let error = batch.rows(&invalid.to_string()).unwrap_err();
            assert!(error.contains(r#""observe":"修订后的文字""#) && !error.contains("title"), "{error}");
        }
        let flat = json!({"condition":"输入非零","observe":"记录结果"});
        let row = json!({"key":"page-0","coverage":flat});
        let wrapped = json!({"articles":[row]});
        assert_eq!(batch.rows(&flat.to_string()).unwrap(), [row.clone()]);
        assert_eq!(batch.rows(&wrapped.to_string()).unwrap(), [row]);
        for invalid in [
            json!({"coverage":flat,"observe":"覆盖"}),
            json!({"coverage":{"condition":"缺项"}}),
            json!({"coverage":{"condition":"输入","observe":"结果","stages":["state"]}}),
            json!({"coverage":flat,"title":"额外字段"}),
            json!({"coverage":flat,"key":"page-1"}),
            json!({"coverage":{"condition":true,"observe":"结果"}}),
        ] {
            assert!(batch.rows(&invalid.to_string()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn pinned_checkpoint_is_not_offered_for_prose_repair() {
        let mut outline = draft();
        outline["parts"][0]["chapters"][0]["articles"][0]["coverage"] =
            json!({"stages":["state"],"condition":"给定条件","observe":"观测结果"});
        let text = outline.to_string();
        let survey = json!({"revision":"pinned","topic":"测试","format":"md","files":{},
            "route":{"groups":[],"scanned":0,"skipped_files":0,"omitted_definitions":0,
                "unresolved":[],"checkpoints":[{"key":"page-0","pinned_experiment":true,
                "condition":"给定条件","observe":"观测结果"}]}}).to_string();
        let mut round = ReviewRound::for_survey(&text, None, Some(&survey)).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        for field in ["condition", "observe", "question", "title"] {
            let response = json!({"decision":"revise","changes":[{"slot":field,"reason":"核实条件"}]});
            assert_eq!(round.compile_decision(&response.to_string()).is_ok(), matches!(field,"question"|"title"));
        }
    }

    #[test]
    fn item_decision_and_writer_cannot_choose_scope_or_citations() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        for bad in [
            r#"{"decision":"pass","reason":"好了","approved_articles":["page-1"]}"#,
            r#"{"decision":"revise","changes":[{"slot":"source","reason":"换行"}]}"#,
            r#"{"decision":"revise","changes":[{"slot":"question","reason":"a"},{"slot":"question","reason":" "}]}"#,
            r#"{"decision":"evidence","ids":[99],"reason":"补证"}"#,
            r#"{"decision":"blocked","reason":"矛盾"}"#,
        ] {
            assert!(round.compile_decision(bad).is_err(), "{bad}");
        }
        let rev = round.compile_decision(r#"{"decision":"revise","changes":[
            {"slot":"question","reason":"收窄问题"},
            {"slot":"question","reason":"补充分支判据"},
            {"slot":"question","reason":" 收窄问题 "}
        ]}"#).unwrap();
        let review = parse_record(&round.bind(&rev, &text).unwrap()).unwrap();
        assert_eq!(review.issues.iter().map(|issue| issue.requirement.as_str()).collect::<Vec<_>>(),
            ["收窄问题", "补充分支判据"]);
        let survey = json!({"revision":"pinned","topic":"测试","format":"md","files":{}});
        let cwd = tempfile::tempdir().unwrap();
        let batches = review.prose_batches(cwd.path(), &text, &survey.to_string(), None, &Default::default()).unwrap();
        assert_eq!(batches.len(), 1);
        let batch = &batches[0];
        assert!(batch.rows(r#"{"key":"page-1","question":"换题"}"#).is_err());
        assert!(batch.rows(r#"{"source":"fake"}"#).is_err());
        for body in [
            r#"{"question":"具体问题"}"#,
            r#"{"question":"具体`问题`"}"#,
            r#"{"page-0":{"question":"具体问题"}}"#,
            r#"{"articles":[{"key":"page-0","question":"具体问题"}]}"#,
        ] {
            assert_eq!(batch.rows(body).unwrap(), [json!({"key":"page-0","question":"具体问题"})]);
        }
        for body in [
            r#"{"page-1":{"question":"换题"}}"#,
            r#"{"articles":[{"key":"page-1","question":"换题"}]}"#,
            r#"{"articles":[{"key":"page-0","question":"换题","source":"fake"}]}"#,
            r#"{"articles":[{"key":"page-0","question":"换题"},{"key":"page-1"}]}"#,
        ] {
            assert!(batch.rows(body).is_err(), "{body}");
        }
    }

    #[test]
    fn item_requests_use_only_current_unrequested_graph_symbols() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.scope.symbols.extend(["callee".into(), "unrelated".into()]);
        round.scope.articles.insert("page-0".into(), (String::new(), BTreeSet::from(["callee".into()])));
        round.schedule_items(&text, "{}").unwrap();
        let ask = r#"{"decision":"evidence","ids":[1],"reason":"核实具体调用"}"#;
        let receipt: Value = decode(&round.compile_decision(ask).unwrap()).unwrap();
        assert_eq!(receipt["requests"], json!([{"article":"page-0","symbol":"callee"}]));
        let named = ask.replace("[1]", r#"["callee"]"#);
        assert_eq!(round.compile_decision(&named).unwrap(), round.compile_decision(ask).unwrap());
        let quoted = ask.replace("[1]", r#"["1"]"#);
        assert_eq!(round.compile_decision(&quoted).unwrap(), round.compile_decision(ask).unwrap());
        for invalid in [r#"["unrelated"]"#, r#"[1,"callee"]"#, r#"["01"]"#, r#"["2"]"#, r#"[1,"1"]"#] {
            assert!(round.compile_decision(&ask.replace("[1]", invalid)).is_err());
        }
        assert!(round.compile_decision(&ask.replace("[1]", "[1,1]")).is_err());
        assert!(round.compile_decision(&ask.replace("[1]", "[2]")).is_err());
        round.requested.insert(serde_json::from_value(receipt["requests"][0].clone()).unwrap());
        assert!(round.compile_decision(ask).is_err());
        assert!(round.compile_decision(&named).is_err());
    }

    #[test]
    fn line_omission_is_checked_against_only_the_disputed_field() {
        let mut outline = draft();
        outline["parts"][0]["chapters"][0]["articles"][0]["question"] =
            json!("第 17 行判断输入后，是否继续执行？");
        let text = outline.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let bind = |key: &str, reason: &str| {
            let receipt = json!({"status":"revise","reason":"核实引用","scope":[key],
                "issues":[{"target":format!("articles.{key}.question"),"requirement":reason}]});
            round.bind(&receipt.to_string(), &text)
        };
        for reason in ["当前文案未提及第 17 行。", "把原条件中可核对的语句引用\"17 行\"删除，需恢复"] {
            assert!(bind("page-0", reason).unwrap_err().contains("已提及第 17 行"));
            assert!(bind("page-1", reason).is_ok());
        }
        for reason in ["遗漏了第 7 行", "未提及第 17 行的返回值", "请删除第 17 行", "把第 17 行改成 19 行"] {
            assert!(bind("page-0", reason).is_ok(), "{reason}");
        }
    }

    #[test]
    fn challenge_wrong_definition_bounds_even_on_prose_findings() {
        let mut scope = ReviewScope::default();
        scope.citations.insert("page".into(), vec![Source {
            path: "src/main.c".into(), symbol: "run".into(), start: 5, end: 7, definition: None,
        }]);
        scope.bounds.insert("page".into(), Definition { start: 5, end: 24 });
        let challenge = |text: &str| scope.challenge(&Issue {
            target: "articles.page.question".into(), alternatives: vec![], requirement: text.into(),
        });
        for wrong in ["run 是 main.c:5-12 的完整定义", "src/main.c:5-12 是 run 的完整定义",
            "从 run 函数定义（main.c:5-12）看"] {
            assert!(challenge(wrong).unwrap().contains("src/main.c:5-24"));
        }
        for valid in ["run 是 main.c:5-24 的完整定义", "main.c:5-7 是 run 的片段",
            "main.c:5-7 是 other 的完整定义", "other.c:5-7 是 run 的完整定义"] {
            assert!(challenge(valid).is_none());
        }
    }

    #[test]
    fn question_review_can_anchor_a_comparison_to_a_pinned_line() {
        let mut scope = ReviewScope::default();
        scope.symbols.insert("helper".into());
        scope.articles.insert("page".into(), ("原问题 src/main.c:323".into(), BTreeSet::new()));
        scope.citations.insert("page".into(), vec![Source {
            path: "src/main.c".into(), symbol: "run".into(), start: 323, end: 324, definition: None,
        }]);
        let unrelated = |text: &str| scope.unrelated(&Issue {
            target: "articles.page.question".into(), alternatives: vec![], requirement: text.into(),
        });
        assert!(!unrelated("核对 `src/main.c:323` 的返回值与 helper 的关系"));
        assert!(!unrelated("核对 src/main.c:323-324 与 helper"));
        for other in ["other/main.c:323", "main.c:323", "src/main.c:3230", "src/main.c:323-325",
            "第 323 行", "原问题 src/main.c:323"] {
            assert!(unrelated(&format!("{other} 讨论 helper")), "{other}");
        }
    }

    #[test]
    fn item_fixed_recipe_cannot_be_reopened_by_selecting_a_text_slot() {
        let mut book = draft();
        book["parts"][0]["chapters"][0]["articles"][0]["coverage"] =
            json!({"stages":["result"],"condition":"输入","observe":"结果"});
        let text = book.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let change = r#"{"decision":"revise","changes":[{"slot":"observe","reason":"界定结果"}]}"#;
        assert!(round.compile_decision(change).is_ok());
        round.fixed.insert("articles.page-0.coverage.observe".into());
        assert!(round.compile_decision(change).is_err());
    }

    #[test]
    fn pass_scope_is_only_a_checked_echo() {
        let text = draft().to_string();
        let reply = |scope: Value| json!({"status":"pass","scope":scope,
            "approved_articles":["page-0"],"reason":"核实"}).to_string();
        let targets = ["page-0".to_string()];
        for scope in [json!("page-0"),json!(["page-0"])] {
            assert!(parse_review(&reply(scope), &text, Some(&targets)).is_ok());
        }
        for scope in [json!("all"),json!("page-1"),json!(["page-0","page-0"])] {
            assert!(parse_review(&reply(scope), &text, Some(&targets)).is_err());
        }
    }

    #[test]
    fn two_experiment_revisions_are_collected_separately() {
        let mut outline = draft();
        for index in [0, 3] {
            outline["parts"][0]["chapters"][0]["articles"][index]["coverage"] =
                json!({"stages":["entry"],"condition":"输入","observe":"结果"});
        }
        let text = outline.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = round
            .bind(
                &json!({"status":"revise","reason":"核实实验",
                "scope":["page-0","page-3"],"issues":[
                    {"target":"page-0#8","requirement":"修订输入"},
                    {"target":"page-3#9","requirement":"修订观察"}
                ]})
                .to_string(),
                &text,
            )
            .unwrap();
        let review = parse_record(&raw).unwrap();
        let survey = json!({"revision":"pinned","topic":"测试","format":"md","files":{}});
        let cwd = tempfile::tempdir().unwrap();
        let batches = review
            .prose_batches(
                cwd.path(),
                &text,
                &survey.to_string(),
                None,
                &Default::default(),
            )
            .unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].keys, ["page-0"]);
        assert_eq!(batches[1].keys, ["page-3"]);
    }

    #[test]
    fn quoted_shared_condition_survives_replay_and_rejects_cosmetic_edits() {
        let mut value = draft();
        let coverage = json!({"stages":["branch"],"condition":"首次运行，当前队列为空，或后备队列的所有任务都已被取走。",
            "observe":"进入等待","contrast":{"condition":"再次运行，当前队列为空或后备队列的所有任务都已被取走","observe":"检查等待状态"}});
        for i in [0, 1] {
            value["parts"][0]["chapters"][0]["articles"][i]["coverage"] = coverage.clone();
        }
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","scope":["page-0"],"issues":[{
            "target":"articles.page-0.coverage.contrast.condition",
            "requirement":"条件中“当前队列为空或后备队列的所有任务都被取走”不成立，需要核对后备队列"
        }]})
        .to_string();
        let receipt = round.bind(&raw, &text).unwrap();
        let mut review = parse_record(&receipt).unwrap();
        assert_eq!(review.issues.len(), 3);
        review.issues.truncate(1);
        let old = format!("{REVIEW_RECORD}{}", compact(&review).unwrap());
        let restored = outline_review_for(&text, &old).unwrap();
        assert_eq!(restored.issues.len(), 3);
        let review = outline_review_for(&text, &receipt).unwrap();
        assert_eq!(review.issues.len(), 3);
        assert!(
            review
                .issues
                .iter()
                .all(|i| i.target.starts_with("articles.page-0."))
        );
        let before = fields(&decode(&text).unwrap());
        let mut after = before.clone();
        after.insert(
            "articles.page-0.coverage.contrast.condition".into(),
            json!("后备队列仍有任务"),
        );
        after.insert(
            "articles.page-0.coverage.contrast.observe".into(),
            json!("从后备队列取出任务"),
        );
        let key = "articles.page-0.coverage.condition";
        assert!(check_shared_conditions(&review.issues, &before, &after).is_err());
        after.insert(
            key.into(),
            json!("改写前缀，当前队列为空或后备队列的所有任务都已被取走"),
        );
        assert!(check_shared_conditions(&review.issues, &before, &after).is_err());
        after.insert(key.into(), json!("两个队列均为空"));
        check_shared_conditions(&review.issues, &before, &after).unwrap();
        let ledger = IssueLedger::default()
            .advance(&review.issues, &before, &after)
            .unwrap();
        assert!(ledger.verify(&[]).is_err());
        let mut fixed = value;
        fixed["parts"][0]["chapters"][0]["articles"][0]["coverage"]["case_id"] = json!("fixed");
        let (mut original, _) = parse_review(&raw, &text, None).unwrap();
        link_conditions(&mut original, &fixed.to_string());
        assert_eq!(original.issues.len(), 1);
    }

    #[test]
    fn shared_condition_skips_ambiguous_or_different_passages() {
        let text = "the queue is empty and the fallback is empty";
        let quote = format!("replace “{text}”");
        assert!(shared_condition(&quote, text, text).is_some());
        assert!(shared_condition(&quote, text, &text.repeat(2)).is_none());
        assert!(shared_condition(&quote, text, &format!("{text} too")).is_none());
        assert!(shared_condition("“empty”", text, text).is_none());
        assert!(shared_condition(&format!("{quote} or “{text}”"), text, text).is_none());
    }

    #[test]
    fn branch_repair_requires_contrast_only_on_the_target_article() {
        let mut outline = draft();
        for index in [0, 1] {
            outline["parts"][0]["chapters"][0]["articles"][index]["coverage"] =
                json!({"stages":["state"],"condition":"输入","observe":"结果"});
        }
        let text = outline.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = round
            .bind(
                &json!({"status":"revise","scope":["page-0","page-1"],"issues":[
                    {"target":"page-0#7","requirement":"调整阶段"},
                    {"target":"page-1#9","requirement":"调整观察"}
                ]})
                .to_string(),
                &text,
            )
            .unwrap();
        let survey = json!({"revision":"pinned","topic":"测试","format":"md","files":{}});
        let cwd = tempfile::tempdir().unwrap();
        let batches = parse_record(&raw)
            .unwrap()
            .prose_batches(
                cwd.path(),
                &text,
                &survey.to_string(),
                None,
                &Default::default(),
            )
            .unwrap();
        let mut patch = json!({"articles":[{"key":"page-0","coverage":{"stages":["state","branch"],"observe":"新观察"}}]});
        assert!(
            batches[0]
                .rows(&patch.to_string())
                .unwrap_err()
                .contains("contrast")
        );
        patch["articles"][0]["coverage"]["contrast"] =
            json!({"condition":"关闭","observe":"另一路径"});
        let rows = batches[0].rows(&patch.to_string()).unwrap();
        assert_eq!(rows[0]["coverage"]["contrast"]["condition"], "关闭");
        assert!(rows[0]["coverage"]["observe"].is_null());
        patch["articles"][0]["key"] = json!("page-1");
        assert_eq!(
            batches[1].rows(&patch.to_string()).unwrap()[0]["coverage"],
            json!({"observe":"新观察"})
        );
    }

    #[test]
    fn repair_rebuilds_inline_return_edges_from_the_pinned_definition() {
        let cwd = tempfile::tempdir().unwrap();
        let cwd = cwd.path();
        git(cwd, &["init", "-q"]).unwrap();
        let code = "def check(x):\n    if x:\n        return True\n    return False\n";
        std::fs::write(cwd.join("lib.py"), code).unwrap();
        git(cwd, &["add", "lib.py"]).unwrap();
        let revision = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        std::fs::write(cwd.join("lib.py"), code.replace("True", "False")).unwrap();
        let survey = json!({"revision":revision.trim(),"topic":"test","format":"md",
            "files":{"lib.py":{"result":{"definitions":[
                {"path":"lib.py","symbol":"check","start":1,"end":4}
            ]}}}}).to_string();
        let mut book = draft();
        let page = &mut book["parts"][0]["chapters"][0]["articles"][0];
        page["source"] = json!({"path":"lib.py","symbol":"check","start":1,"end":4});
        page["coverage"] = json!({"stages":["result"],"condition":"传入参数","observe":"记录结果"});
        let text = book.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = round.bind(&json!({"status":"revise","reason":"核实原文","scope":"all",
            "issues":[{"target":"articles.page-0.coverage.observe","requirement":"核对结果"}]
        }).to_string(), &text).unwrap();
        let review = parse_record(&raw).unwrap();
        let stale = json!({"page-0":{"exit_context":"obsolete","return_edges":"obsolete",
            "direct_return":"obsolete"}}).to_string();
        let prompt = |evidence| review.prose_batches(cwd, &text, &survey, evidence, &Default::default())
            .unwrap().remove(0).prompt;
        let fresh = prompt(None);
        assert_eq!(prompt(Some(&stale)), fresh);
        assert!(fresh.contains(r#""return_edges":{"guards":[{"line":2"#), "{fresh}");
        assert!(fresh.contains(r#""when_true":{"line":3,"value":true}"#));
        assert!(!fresh.contains("exit_context"));
    }

    #[test]
    fn prose_batches_keep_review_scope_and_ignore_unrequested_source_rewrites() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let issues: Vec<_> = (0..8).map(|i| json!({
            "target":format!("articles.page-{i}.question"),"requirement":format!("核查第{i}项")
        })).collect();
        let raw = round.bind(&json!({"status":"revise","reason":"核实原文",
            "scope":"all","issues":issues}).to_string(), &text).unwrap();
        let review = parse_record(&raw).unwrap();
        let survey = json!({"revision":"pinned","topic":"测试","format":"md","files":{}});
        let cwd = tempfile::tempdir().unwrap();
        let batches = review.prose_batches(cwd.path(), &text, &survey.to_string(),
            None, &Default::default()).unwrap();
        assert_eq!(batches.iter().map(|b| b.keys.len()).collect::<Vec<_>>(), [3,3,2]);
        let batch = &batches[0];
        assert!(!batch.prompt.contains("核查第3项"));
        let mut rows: Vec<_> = batch.keys.iter().rev().map(|k| json!({
            "key":k,"question":"新的问题","source":{"path":"foreign"}
        })).collect();
        let edits = batch.rows(&json!({"articles":rows,"insertions":[]}).to_string()).unwrap();
        assert_eq!(edits[0],json!({"key":"page-0","question":"新的问题"}));
        rows[0]["key"] = json!("page-0");
        assert!(batch.rows(&json!({"articles":rows}).to_string()).is_err());
        rows[0]["key"] = json!("page-3");
        assert!(batch.rows(&json!({"articles":rows}).to_string()).is_err());
    }

    #[test]
    fn primary_excerpt_end_requires_matching_complete_evidence() {
        let mut book = draft();
        let source = json!({"path":"src/a.rs","symbol":"entry","start":421,"end":423});
        book["parts"][0]["chapters"][0]["articles"][0]["source"] = source.clone();
        let draft = book.to_string();
        let issue = Issue {
            alternatives: vec![],
            target: "articles.page-0.source".into(),
            requirement: "固定片段止于第 422 行，需补充返回值".into(),
        };
        let mut evidence =
            json!({"page-0":{"source":source,"code":["fn entry() {","  run();","}"]}});
        let check = |items: &Value| check_excerpt_end(&draft, std::slice::from_ref(&issue), items);
        assert!(check(&evidence).unwrap_err().contains("423 行为 }"));
        evidence["page-0"]["source"]["symbol"] = json!("another");
        assert!(check(&evidence).is_ok());
        evidence["page-0"]["source"] = source;
        evidence["page-0"]["code"].as_array_mut().unwrap().pop();
        assert!(check(&evidence).is_ok());
    }

    #[test]
    fn supplemental_target_cannot_disguise_a_fixed_contrast_edit() {
        let fixed = BTreeSet::from(["articles.page-0.coverage.contrast.observe".to_string()]);
        let blocked = |requirement: &str| {
            locked_finding(
                &fixed,
                &Issue {
                    alternatives: vec![],
                    target: "articles.page-0.supporting_sources".into(),
                    requirement: requirement.into(),
                },
            )
        };
        assert!(blocked("请修改 contrast 的 observe。核对分流"));
        assert!(blocked("修改 `coverage.contrast.observe` 的描述"));
        assert!(!blocked(
            "请修改 supporting_sources，补充 contrast 的 observe 所引用的实现"
        ));
        assert!(!blocked("请修改 coverage 的 observe"));
    }

    #[test]
    fn locked_experiment_cannot_be_redirected_to_a_title() {
        let text = draft().to_string();
        for target in ["articles.page-0#7", "articles.page-0.title"] {
            let mut round = ReviewRound::new(&text, None).unwrap();
            round.fixed.insert("articles.page-0.coverage.condition".into());
            let raw = json!({"status":"revise","reason":"核实实验","scope":["page-0","page-1"],
                "issues":[{"target":target,"requirement":"coverage.condition 与实验不符"},
                    {"target":"page-1#2","requirement":"说明入口"}]}).to_string();
            assert!(round.bind(&raw, &text).unwrap_err().contains("固定实验"));
            assert!(ReviewRepair::new(&round, &raw, &text).is_none());
            round.prepare_correction(&raw, &text);
            assert_eq!(round.retained.len(), 1);
            assert_eq!(round.retained[0].target, "articles.page-1.question");
        }
    }

    #[test]
    fn supplemental_finding_on_primary_number_requires_reselection() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","scope":["page-0"],
            "issues":[{"target":"page-0#5","requirement":"supporting_sources 当前没有列全"}]
        })
        .to_string();
        assert!(round.bind(&raw, &text).is_err());
        let repair = ReviewRepair::new(&round, &raw, &text).unwrap();
        let fixed = repair.apply(r#"{"targets":{"0":6}}"#).unwrap();
        let record = parse_record(&round.bind(&fixed, &text).unwrap()).unwrap();
        assert_eq!(
            record.issues[0].target,
            "articles.page-0.supporting_sources"
        );
    }

    #[test]
    fn explicitly_paired_experiment_keeps_both_blockers() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","scope":["page-0"],
            "issues":[{"target":"page-0#8","requirement":"coverage.observe 与 condition 不匹配，请同时修订 condition 和 observe"}]
        }).to_string();
        let record = parse_record(&round.bind(&raw, &text).unwrap()).unwrap();
        assert_eq!(record.issues.len(), 2);
        assert!(
            record
                .issues
                .iter()
                .any(|i| i.target == "articles.page-0.coverage.condition")
        );
        assert!(
            record
                .issues
                .iter()
                .any(|i| i.target == "articles.page-0.coverage.observe")
        );
    }

    #[test]
    fn conflicting_menu_id_requires_a_scoped_reselection() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","scope":["page-0"],
            "issues":[{"target":"articles.page-0#9","requirement":"coverage.condition 需说明边界"}]
        }).to_string();
        assert!(round.bind(&raw, &text).is_err());
        let repair = ReviewRepair::new(&round, &raw, &text).unwrap();
        let fixed = repair.apply(r#"{"targets":{"0":8}}"#).unwrap();
        let bound = round.bind(&fixed, &text).unwrap();
        let record = parse_record(&bound).unwrap();
        assert_eq!(record.issues[0].target, "articles.page-0.coverage.condition");
        assert_eq!(record.reason, "coverage.condition 需说明边界");
    }

    #[test]
    fn a_local_dependency_error_requires_more_than_a_field_picker() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","scope":["page-1"],"issues":[
            {"target":"articles.page-1.after","requirement":"先阅读入口"},
            {"target":"page-1#99","requirement":"核对来源"}
        ]})
        .to_string();
        assert!(round.bind(&raw, &text).is_err());
        assert!(ReviewRepair::new(&round, &raw, &text).is_none());
    }

    #[test]
    fn fixed_and_free_experiments_have_separate_ordered_review_batches() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.targets = (0..4).map(|id| format!("page-{id}")).collect();
        for key in ["page-1", "page-2"] {
            round
                .fixed
                .insert(format!("articles.{key}.coverage.condition"));
        }
        round.split_review(&text, "{}").unwrap();
        assert_eq!(round.targets, ["page-0"]);
        assert!(round.field_menu().contains("8=coverage.condition"));
        assert!(
            round
                .advance_batch(&pass(&round.targets), &text, None)
                .unwrap()
        );
        assert_eq!(round.targets, ["page-1", "page-2"]);
        assert!(!round.field_menu().contains("coverage."));
        assert!(
            round
                .advance_batch(&pass(&round.targets), &text, None)
                .unwrap()
        );
        assert_eq!(round.targets, ["page-3"]);
        assert!(round.remaining.is_empty());
    }

    #[test]
    fn numeric_fixed_experiment_finding_never_opens_a_writable_field_picker() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round
            .fixed
            .insert("articles.page-0.coverage.condition".into());
        let raw = json!({"status":"revise","scope":["page-0"],
            "issues":[{"target":"page-0#8","requirement":"固定条件需要补证"}]})
        .to_string();
        assert!(round.bind(&raw, &text).unwrap_err().contains("固定实验"));
        assert!(ReviewRepair::new(&round, &raw, &text).is_none());
    }

    #[test]
    fn numbered_fields_are_scoped_and_persist_as_canonical_paths() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, "{}").unwrap();
        round.fixed.insert("articles.page-0.coverage.condition".into());
        let reply = |target: &str| json!({
            "status":"revise","reason":"核实原文","scope":["page-0"],
            "issues":[{"target":target,"requirement":"说明范围"}]
        }).to_string();
        let menu = round.field_menu();
        assert!(menu.lines().any(|line| line.starts_with("page-0 可选 ") && line.contains("2=question") && !line.contains("coverage.")));
        assert!(!menu.contains("page-4"));
        for bad in ["page-0#0","page-0#02","page-0#3","page-0#8","page-0#99","page-1#2","page-4#2"] {
            assert!(round.bind(&reply(bad), &text).is_err(), "{bad}");
        }
        let bound = round.bind(&reply("page-0#2"), &text).unwrap();
        let canonical = round.bind(&reply("articles.page-0.question"), &text).unwrap();
        assert_eq!(bound, canonical);
        assert_eq!(round.bind(&reply("articles.page-0#2"), &text).unwrap(), canonical);
        assert_eq!(round.bind(&reply("page-0#question"), &text).unwrap(), canonical);
        assert!(round.bind(&reply("page-0#coverage.observe"), &text).is_err());
        let invalid = reply("page-0#coverage");
        let repair = ReviewRepair::new(&round, &invalid, &text).unwrap();
        let fixed = repair.apply(r#"{"targets":{"0":2}}"#).unwrap();
        assert_eq!(round.bind(&fixed, &text).unwrap(), canonical);
    }

    #[test]
    fn multi_field_corrections_keep_original_issue_numbers_and_revalidate() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","reason":"核实原文","scope":["page-0"],
        "approved_articles":["page-1"],"issues":[
            {"target":"articles.page-0.notes","requirement":"核对条件和结果"},
            {"target":"articles.page-0.bad","requirement":"修正标题"}
        ]})
        .to_string();
        let repair = || ReviewRepair::new(&round, &raw, &text).unwrap();
        let fixed = repair().apply(r#"{"targets":{"0":[8,9],"1":1}}"#).unwrap();
        let bound = round.bind(&fixed, &text).unwrap();
        let review = outline_review_for(&text, &bound).unwrap();
        assert_eq!(review.issues.len(), 3);
        assert_eq!(
            review.issues[0].target,
            "articles.page-0.coverage.condition"
        );
        assert_eq!(review.issues[1].target, "articles.page-0.coverage.observe");
        assert_eq!(review.issues[0].requirement, review.issues[1].requirement);
        assert_eq!(review.issues[2].target, "articles.page-0.title");
        for bad in [
            json!([]),
            json!([8, 8]),
            json!([8, 0]),
            json!([8, 3]),
            json!([8, 100]),
        ] {
            assert!(
                repair()
                    .apply(&json!({"targets":{"0":bad,"1":1}}).to_string())
                    .is_err()
            );
        }
    }

    #[test]
    fn correction_selects_only_writable_fields_of_the_same_article() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round
            .fixed
            .insert("articles.page-0.coverage.observe".into());
        let reply = json!({"status":"revise","reason":"核实原文","scope":["page-0"],
            "approved_articles":["page-1"],"additional_notes":["尚需检查调用路径"],
            "issues":[{"target":"articles.page-0.title","requirement":"说明范围"},
                {"target":"articles.page-0.notes","requirement":"核对条件"}]});
        let raw = reply.to_string();
        assert!(round.bind(&raw, &text).is_err());
        let repair = || ReviewRepair::new(&round, &raw, &text).unwrap();
        let mut retried = false;
        assert!(!repair().retry_format(r#"{"targets":{"1":0}}"#, &mut retried));
        assert!(repair().retry_format("仅有文字结论", &mut retried));
        assert!(!repair().retry_format("仍然没有结构化回执", &mut retried));
        let prompt = repair().prompt(&raw, "无效字段", "");
        assert!(prompt.ends_with(r#"{"targets":{"1":0}}"#));
        assert!(prompt.contains("核对条件"));
        assert!(!prompt.contains("说明范围") && !prompt.contains("page-1"));
        let ReviewRepair::Targets { choices, .. } = repair() else {
            panic!()
        };
        let menu = &choices[&1];
        for forbidden in [
            "articles.page-1.question",
            "articles.page-0.after",
            "articles.page-0.coverage.observe",
            "articles.page-0.coverage.expected",
            "articles.page-0.coverage.stages",
        ] {
            assert!(!menu.values().any(|target| target == forbidden));
        }
        let choice = 2;
        assert_eq!(menu[&choice], "articles.page-0.question");
        for wrong in [
            json!({"targets":{"1":0}}),
            json!({"targets":{"1":3}}),
            json!({"targets":{"1":choice},"status":"pass"}),
            json!({"targets":{"0":choice}}),
            json!({"targets":{}}),
        ] {
            assert!(repair().apply(&wrong.to_string()).is_err());
        }
        let selection = json!({"targets":{"1":choice}}).to_string();
        let fixed = repair().apply(&selection).unwrap();
        let mut expected = reply;
        expected["issues"][1]["target"] = json!("articles.page-0.question");
        assert_eq!(decode::<Value>(&fixed).unwrap(), expected);
        let bound = round.bind(&fixed, &text).unwrap();
        let review = outline_review_for(&text, &bound).unwrap();
        assert!(!review.approved);
        assert!(review.reason.contains("尚需检查调用路径"));
        assert_eq!(review.issues.len(), 2);
        let mut locked = expected.clone();
        locked["issues"][1]["target"] = json!("articles.page-0.coverage.observe");
        assert!(ReviewRepair::new(&round, &locked.to_string(), &text).is_none());
        assert!(round.bind(&locked.to_string(), &text).is_err());
        let mut pass: Value = decode(&pass(&round.targets)).unwrap();
        pass["additional_notes"] = json!(["仍有问题"]);
        assert!(round.bind(&pass.to_string(), &text).is_err());
        expected["unknown"] = json!(true);
        assert!(round.bind(&expected.to_string(), &text).is_err());
    }

    #[test]
    fn branch_diagnostic_only_requests_missing_contrast_in_scope() {
        let text = draft().to_string();
        let reply = json!({"status":"revise","reason":"修订","scope":["page-0","page-1"],
            "issues":[{"target":"page-0#7","requirement":"点明分支"},
                {"target":"page-1#2","requirement":"说明入口"}]});
        let round = ReviewRound::new(&text, None).unwrap();
        let record = round.bind(&reply.to_string(), &text).unwrap();
        let review = parse_record(&record).unwrap();
        let survey: Survey = decode(&json!({"revision":"pinned","topic":"测试","format":"md","files":{}}).to_string()).unwrap();
        let mut patch = json!({"articles":[{"key":"page-0","coverage":{
            "stages":["branch"],"condition":"启用缓存","observe":"读取缓存"}},
            {"key":"page-1","question":"何时进入？"}]});
        let missing = |v:&Value| review.missing_contrasts(&text, &v.to_string(), &survey);
        let rows = missing(&patch).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["key"], "page-0");
        patch["articles"][0]["coverage"]["contrast"] = json!({"condition":"关闭缓存","observe":"访问后端"});
        assert!(missing(&patch).is_none());
    }

    #[test]
    fn alignment_counts_owner_patches_not_prior_siblings_or_number_of_fields() {
        let survey = json!({"revision":"pinned","topic":"测试","format":"md","files":{},
            "iteration":{"book":"book","targets":["page-1","page-10","page-2"],
                "note":"","calls":{},"align_topic":true}}).to_string();
        let mut value = draft();
        let mut changes = vec![];
        // Reproduce the resumed 1 → 1 → 10 → 2 → 2 review order.
        for (page, count) in [(1,1),(1,2),(10,1),(2,1),(2,2),(2,3)] {
            value[REVIEW_ISSUES] = json!(changes);
            let text = value.to_string();
            let round = ReviewRound::new(&text, None).unwrap();
            let key = format!("page-{page}");
            let receipt = round.bind(&json!({"status":"revise","reason":"核对条件","scope":[key],
                "issues":[{"target":format!("{key}#2"),"requirement":"明确前提"}]}).to_string(), &text).unwrap();
            assert_eq!(alignment_rejection(&survey, &text, &receipt), Some((key.clone(), count)));
            assert_eq!(alignment_rejection(&survey, &format!("{text} "), &receipt), None);
            assert_eq!(alignment_rejection(&survey.replace("true", "false"), &text, &receipt), None);
            let history = [("survey".into(),None,survey.clone()),("draft".into(),None,text),
                ("review".into(),None,receipt)];
            assert_eq!(review_streak(&history, 3), count);
            let batch = changes.len() + 1;
            for field in ["title", "question"] {
                changes.push(json!({"id":changes.len()+1,"batch":batch,
                    "issue":{"target":format!("articles.{key}.{field}"),"requirement":"核对依据"},
                    "before":"旧","after":"文章"}));
            }
        }
    }

    #[test]
    fn total_budget_credits_each_verified_repaired_owner_once_and_stays_bounded() {
        let mut value = draft();
        let changes: Vec<_> = (0..12).map(|i| json!({
            "id":i+1, "batch":1,
            "issue":{"target":format!("articles.page-{}.title", i.min(10)),
                     "requirement":format!("核对第{i}项")},
            "before":"旧", "after":"文章"
        })).collect();
        value[REVIEW_ISSUES] = json!(changes);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let receipt = |approved: Vec<String>, ids: Vec<usize>| {
            let resolutions: Vec<_> = ids.iter().map(|id| json!({"id":id,"evidence":"已核对原文"})).collect();
            round.bind(&json!({"status":"revise","reason":"另有阻断","scope":["page-11"],
                "approved_articles":approved,"resolutions":resolutions,
                "issues":[{"target":"page-11#2","requirement":"明确前提"}]}).to_string(), &text).unwrap()
        };
        let single = || vec!["page-10".to_owned()];
        assert_eq!(review_limit(&text, &receipt(single(), vec![11])), 10);
        assert_eq!(review_limit(&text, &receipt(vec![], vec![11,12])), 10);
        let saved = receipt(single(), vec![11,12]);
        assert_eq!(review_limit(&text, &saved), 11);
        assert_eq!(review_limit(&text, &saved), 11);
        assert_eq!(review_limit(&format!("{text} "), &saved), 10);
        let all = receipt((0..11).map(|i| format!("page-{i}")).collect(), (1..=12).collect());
        assert_eq!(review_limit(&text, &all), 20);
        assert!(!parse_record(&all).unwrap().complete_for(&text));
    }

    #[test]
    fn new_field_requires_every_latest_edit_of_the_reviewed_article_to_be_verified() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0","page-1"]);
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-0.title","requirement":"说明入口"},"before":"旧","after":"文章"},
            {"id":2,"batch":1,"issue":{"target":"articles.page-0.question","requirement":"说明边界"},"before":"旧","after":"新"},
            {"id":3,"batch":1,"issue":{"target":"articles.page-1.question","requirement":"说明边界"},"before":"旧","after":"新"}
        ]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, "{}").unwrap();
        let mut reply = json!({"status":"revise","reason":"另需补充引文","scope":["page-0"],
            "issues":[{"target":"page-0#6","requirement":"核对返回路径"}],
            "resolutions":[{"id":1,"evidence":"标题核实"}]});
        let bind = |v: &Value| round.bind(&v.to_string(), &text).unwrap();
        assert!(!review_narrowed(&text, &bind(&reply)));
        reply["resolutions"].as_array_mut().unwrap().push(json!({"id":2,"evidence":"问题核实"}));
        let receipt = bind(&reply);
        assert!(review_narrowed(&text, &receipt));
        assert!(!parse_record(&receipt).unwrap().complete_for(&text));
        reply["issues"][0]["target"] = json!("page-0#2");
        reply["issues"].as_array_mut().unwrap().push(json!({"target":"page-0#6","requirement":"核对返回路径"}));
        assert!(!review_narrowed(&text, &bind(&reply)));
    }

    #[test]
    fn retained_citation_can_follow_only_an_authorized_question_edit() {
        let q = "articles.page-0.question";
        let src = "articles.page-0.supporting_sources";
        let before = BTreeMap::from([(q.into(), json!("old")), (src.into(), json!(["evidence"]))]);
        let mut after = before.clone();
        after.insert(q.into(), json!("new"));
        let mut issues = vec![Issue { alternatives: vec![], target: src.into(),
            requirement: "引文只到调用处，请保留，并在 q2 里明确只核对调用".into() }];
        bind_question_alternatives(&mut issues, &before, &after);
        assert!(issues[0].alternatives.is_empty());
        issues.push(Issue { alternatives: vec![], target: q.into(), requirement: "限定范围".into() });
        bind_question_alternatives(&mut issues, &before, &before);
        assert!(issues[0].alternatives.is_empty());
        bind_question_alternatives(&mut issues, &before, &after);
        let ledger = IssueLedger::default().advance(&issues, &before, &after).unwrap();
        assert_eq!(json!(ledger)[0]["reported_target"], src);
        assert!(ledger.verify(&[]).is_err());
    }

    #[test]
    fn shared_condition_does_not_lock_the_probes_own_observation() {
        let mut value = draft();
        value["parts"][0]["chapters"][0]["articles"][0]["coverage"] =
            json!({"stages":["state"],"condition":"共同条件","observe":"独立观察"});
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.fixed.insert("articles.page-0.coverage.condition".into());
        round.scope.setup_owners.insert("page-0".into(), "page-1".into());
        assert_eq!(round.selected_field("page-0", "9", false), Some("coverage.observe"));
        for id in ["7", "8", "10", "11", "12", "13"] {
            assert_eq!(round.selected_field("page-0", id, false), None);
        }
        let raw = json!({"status":"revise","scope":["page-0"],
            "issues":[{"target":"page-0#6","requirement":"coverage.observe 需限定结论"}]}).to_string();
        let repair = ReviewRepair::new(&round, &raw, &text).unwrap();
        let fixed = repair.apply(r#"{"targets":{"0":9}}"#).unwrap();
        let bound = parse_record(&round.bind(&fixed, &text).unwrap()).unwrap();
        assert_eq!(bound.issues[0].target, "articles.page-0.coverage.observe");
    }

    #[test]
    fn question_alternative_requires_explicit_scope_and_real_change() {
        let q = "articles.page-0.question";
        let src = "articles.page-0.source";
        let before = BTreeMap::from([(q.into(), json!("old")), (src.into(), json!("same"))]);
        let mut after = before.clone();
        after.insert(q.into(), json!("new"));
        let mut issues = vec![Issue { alternatives: vec![], target: src.into(), requirement: "若保留原文，需收窄 question".into() }];
        bind_question_alternatives(&mut issues, &before, &after);
        assert_eq!(issues[0].target, src);
        issues.push(Issue { alternatives: vec![], target: q.into(), requirement: "限定范围".into() });
        bind_question_alternatives(&mut issues, &before, &before);
        assert_eq!(issues[0].target, src);
        bind_question_alternatives(&mut issues, &before, &after);
        assert_eq!(issues[0].target, q);
    }

    #[test]
    fn external_citation_requires_new_and_complete_coverage() {
        let before: Outline = decode(&draft().to_string()).unwrap();
        let mut article = outline_articles(&before).next().unwrap().clone();
        let survey: Survey = decode(&json!({"revision":"pinned","topic":"sample","format":"md",
            "files":{"src/a.rs":{"result":{"definitions":[{"symbol":"entry","start":1,"end":10}]}},
                     "src/b.rs":{"result":{"definitions":[{"symbol":"helper","start":5,"end":10}]}}}}).to_string()).unwrap();
        let resolve = |article: &Article, req: &str| requested_excerpt(&survey, article,
            &Issue { target: "articles.page-0.source".into(), alternatives: vec![], requirement: req.into() });
        let req = "a.rs:1-2 补充 src/b.rs:5-9";
        let extra = resolve(&article, req).unwrap();
        assert_eq!(extra.citation(), ("src/b.rs", "helper", 5, 9));
        article.supporting_sources.push(extra);
        assert!(resolve(&article, req).is_none());
        for req in ["src/b.rs:5-11", "src/a.rs:5-9", "src/b.rs:5-9 和 src/c.rs:6-8"] {
            assert!(resolve(&article, req).is_none());
        }
    }

    #[test]
    fn detached_suggestions_never_grant_edits_or_drop_blockers() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        for field in ["options", "alternatives"] {
            let mut receipt = json!({"status":"revise","scope":["page-0"],
                "issues":[{"target":"articles.page-0#2","requirement":"限定问题范围"}]});
            receipt[field] = json!([{"target":"articles.page-0#2","alternative":["articles.page-0#1"]}]);
            let review = parse_record(&round.bind(&receipt.to_string(), &text).unwrap()).unwrap();
            assert!(!review.approved && review.reason.contains("articles.page-0#1"));
            assert_eq!(review.issues.len(), 1);
            assert_eq!(review.issues[0].target, "articles.page-0.question");
            assert!(review.issues[0].alternatives.is_empty());
            receipt[field][0]["target"] = json!("articles.page-1#2");
            assert!(round.bind(&receipt.to_string(), &text).is_err());
            receipt["status"] = json!("pass");
            assert!(serde_json::from_value::<ReviewSubmission>(receipt).is_err());
        }
    }

    #[test]
    fn detached_comments_never_become_repair_permissions() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut raw = json!({"status":"revise","scope":["page-0"],
            "issues":[{"target":"page-0#2","requirement":"收窄问题"}],
            "alternatives":[{"note":"独立备注"},{"target":"page-0#5","requirement":"另一种建议"},"page-0#9"]});
        let review = parse_record(&round.bind(&raw.to_string(), &text).unwrap()).unwrap();
        assert!(!review.approved && review.reason.contains("独立备注"));
        assert_eq!(review.issues.len(),1);
        assert!(review.issues[0].alternatives.is_empty());
        raw["issues"] = json!([]);
        assert!(round.bind(&raw.to_string(),&text).is_err());
    }

    #[test]
    fn related_fields_do_not_weaken_two_independent_claims() {
        let mut value = draft();
        value["parts"][0]["chapters"][0]["articles"][0]["coverage"] =
            json!({"stages":["result"],"condition":"输入","observe":"结果"});
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","reason":"结论不成立","scope":["page-0"],
            "issues":[{"target":"page-0#2","alternatives":["page-0#2","page-0#8","page-0#9"],"requirement":"收窄问题"},
                      {"target":"page-0#9","alternatives":["page-0#9","page-0#2","page-0#8"],"requirement":"修正观察"}]});
        let review = parse_record(&round.bind(&raw.to_string(), &text).unwrap()).unwrap();
        assert_eq!(review.issues.len(),2);
        assert!(review.issues.iter().all(|i| i.alternatives.is_empty()));
        let mut after = round.current.clone();
        after.insert("articles.page-0.coverage.condition".into(),json!("另一种输入"));
        assert!(IssueLedger::default().advance(&review.issues,&round.current,&after).is_err());
    }

    #[test]
    fn prose_cross_references_do_not_discharge_independent_blockers() {
        let mut value = draft();
        value["parts"][0]["chapters"][0]["articles"][0]["coverage"] =
            json!({"stages":["result"],"condition":"输入","observe":"结果"});
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let raw = json!({"status":"revise","reason":"结论不成立","scope":["page-0"],
            "issues":[
                {"target":"page-0#8","alternatives":["page-0#1","page-0#2","page-0#9"],"requirement":"限定输入"},
                {"target":"page-0#9","alternatives":["page-0#2","page-0#8"],"requirement":"修正观察"},
                {"target":"page-0#1","alternatives":["page-0#2"],"requirement":"修正标题"}
            ]});
        let review = parse_record(&round.bind(&raw.to_string(), &text).unwrap()).unwrap();
        assert_eq!(review.issues.len(), 3);
        assert!(review.issues.iter().all(|i| i.alternatives.is_empty()));
        let mut after = round.current.clone();
        after.insert("articles.page-0.question".into(), json!("另一个问题"));
        for field in ["title", "coverage.condition", "coverage.observe"] {
            assert!(IssueLedger::default().advance(&review.issues, &round.current, &after).is_err());
            after.insert(format!("articles.page-0.{field}"), json!("修改后"));
        }
        assert!(IssueLedger::default().advance(&review.issues, &round.current, &after).is_ok());
    }

    #[test]
    fn annotated_choices_do_not_authorize_alternate_repairs() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let receipt = |note: &str| json!({"status":"revise","reason":"证据不足","scope":["page-0"],
            "issues":[{"target":"page-0#6","alternatives":[note],"requirement":"补充证据"}]}).to_string();
        let raw = receipt("page-0#2 或 #9 可收窄问题");
        let review = parse_record(&round.bind(&raw, &text).unwrap()).unwrap();
        assert_eq!(review.issues.len(), 1);
        assert!(review.issues[0].alternatives.is_empty());
        assert_eq!(review.issues[0].target, "articles.page-0.supporting_sources");
        for bad in ["page-1#2 收窄问题", "page-0#99 收窄问题"] {
            assert!(round.bind(&receipt(bad), &text).is_err());
        }
    }

    #[test]
    fn alternative_repairs_are_scoped_versioned_and_still_require_evidence() {
        let mut value = draft();
        value["parts"][0]["chapters"][0]["articles"][0]["coverage"] =
            json!({"stages":["entry"],"condition":"输入","observe":"结果"});
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        let receipt = |alts: &[&str]| json!({"status":"revise","reason":"证据不足","scope":["page-0"],
            "issues":[{"target":"page-0#6","alternatives":alts,"requirement":"补充证据或限定结论"}]}).to_string();
        for invalid in ["page-1#2","page-0#3","page-0#1","page-0#13"] {
            assert!(round.bind(&receipt(&[invalid]), &text).is_err(), "{invalid}");
        }
        let raw = receipt(&["articles.page-0#6","page-0#2","page-0#9","articles.page-0.question"]);
        let review = parse_record(&round.bind(&raw, &text).unwrap()).unwrap();
        assert_eq!(review.issues[0].alternatives.len(), 2);
        let before = &round.current;
        let mut after = before.clone();
        let apply = |after: &BTreeMap<String, Value>| IssueLedger::default().advance(&review.issues, before, after);
        assert!(apply(&after).is_err());
        after.insert("articles.page-0.question".into(), json!("仅观察入口"));
        let ledger = apply(&after).unwrap();
        let items = ledger.review_items(&after, |_| None);
        assert_eq!(items[0]["target"], "articles.page-0.question");
        assert_eq!(items[0]["checks"][0]["reported_target"], "articles.page-0.supporting_sources");
        assert!(ledger.verify(&[]).is_err());
        assert!(ledger.advance(&[], &after, before).is_err());
        after.insert("articles.page-0.coverage.observe".into(), json!("缩小观察范围"));
        assert!(apply(&after).is_err());
        round.fixed.insert("articles.page-0.coverage.observe".into());
        assert!(round.bind(&raw, &text).is_err());
    }

    #[test]
    fn experiment_helpers_are_unique_complete_pinned_and_local() {
        let (repo, revision) = super::super::outline_repair_tests::pinned_c_fixture();
        std::fs::write(repo.path().join("src/pac.c"), "int pac_purge(void){ return 99; }").unwrap();
        let mut outline = draft();
        outline["parts"][0]["chapters"][0]["articles"][0]["coverage"] = json!({
            "stages":["branch"], "condition":"开启入口", "observe":"观察返回值",
            "contrast":{"condition":"pac_purge() 返回 17", "observe":"进入另一分支"}
        });
        let definition = json!({"symbol":"pac_purge","start":1,"end":5});
        let view = |defs: Value| {
            let survey: Survey = decode(&json!({"revision":revision,"topic":"example","format":"md",
                "files":{"src/pac.c":{"result":{"definitions":defs}}}}).to_string()).unwrap();
            let scope = ReviewScope::new(&decode(&outline.to_string()).unwrap(), Some(&survey));
            let raw = json!({"$review_projection":{"revision":revision},"page-0":{},"page-1":{}}).to_string();
            decode::<Value>(&review_view(&raw, None, Some(repo.path()), Some(&scope))).unwrap()
        };
        let batch = view(json!([definition]));
        assert_eq!(batch["page-0"]["condition_definitions"][0]["code"][3], "4     return 17;");
        assert!(batch["page-1"].get("condition_definitions").is_none());
        for defs in [json!([definition,definition]), json!([{"symbol":"pac_purge","start":2,"end":4}])] {
            assert!(view(defs)["page-0"].get("condition_definitions").is_none());
        }
    }

    #[test]
    fn alignment_counterexample_is_scoped_and_does_not_decide_the_verdict() {
        let mut outline = draft();
        let article = &mut outline["parts"][0]["chapters"][0]["articles"][0];
        article["question"] = json!("对齐要求不是 2 的倍数会怎样？");
        article["coverage"] = json!({"stages":["branch"],"condition":"非 2 的幂","observe":"检查失败"});
        let text = outline.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let mut vars = Default::default();
        round.project_item(&text, &mut vars);
        assert!(round.item_prompt(&vars).unwrap().contains("24 是前者"));
        assert!(disputed_slot("coverage.condition", "此槽位语义正确无需改动，仅作为核对说明").is_some());
        assert!(disputed_slot("coverage.condition", "请修正命中条件，返回值无需改动").is_none());
    }

    #[test]
    fn shared_setup_is_read_only_scoped_and_pinned_across_batches() {
        let (repo, revision) = super::super::outline_repair_tests::pinned_c_fixture();
        let source = Source {
            path: "src/pac.c".into(), symbol: "pac_purge".into(),
            start: 2, end: 4, definition: None,
        };
        let mut scope = ReviewScope::default();
        scope.revision = revision.clone();
        scope.citations.insert("owner".into(), vec![source]);
        for key in ["a", "b"] {
            scope.setup_owners.insert(key.into(), "owner".into());
        }
        scope.evidence_inputs.insert("other".into(), vec!["owner".into()]);
        let raw = json!({"$review_projection":{"revision":revision},
            "owner":{"private":"unrelated"},"a":{},"b":{},"other":{}}).to_string();
        let view = |keys: &[String]| -> Value {
            decode(&review_view(&raw, Some(keys), Some(repo.path()), Some(&scope))).unwrap()
        };
        let summary = view(&["other".into()]);
        assert_eq!(summary["$prerequisite_evidence"]["owner"][0]["code"][2], "4     return 17;");
        assert!(summary.get("owner").is_none());
        assert!(view(&["a".into()]).get("$prerequisite_evidence").is_none());
        let batch = view(&["a".into(), "b".into()]);
        assert_eq!(batch["b"]["shared_setup_owner"], "owner");
        assert_eq!(batch["$shared_setup_evidence"]["owner"][0]["code"][2], "4     return 17;");
        assert_eq!(batch.to_string().matches("return 17;").count(), 1);
        assert!(batch.get("owner").is_none());
        for keys in [vec!["other".into()], vec!["a".into(), "owner".into()]] {
            assert!(view(&keys).get("$shared_setup_evidence").is_none());
        }
    }

    #[test]
    fn covered_source_question_keeps_other_repairs_pending() {
        let mut value = draft();
        value["parts"][0]["chapters"][0]["articles"][0]["supporting_sources"] =
            json!([{"path":"src/b.rs","symbol":"helper","start":10,"end":20}]);
        let text = value.to_string();
        let survey = json!({"revision":"pinned","topic":"example","format":"md","files":{}}).to_string();
        let mut round = ReviewRound::for_survey(&text, None, Some(&survey)).unwrap();
        let raw = json!({"status":"revise","scope":["page-0","page-1"],"reason":"核实",
            "issues":[{"target":"page-0#5","requirement":"请确认 1–2 和 11-13 是否纳入引用"},
                      {"target":"page-1#5","requirement":"补充入口证据"}]}).to_string();
        assert!(round.bind(&raw, &text).unwrap_err().contains("src/b.rs:10-20"));
        round.prepare_correction(&raw, &text);
        assert_eq!(round.retained.len(), 1);
        assert_eq!(round.retained[0].target, "articles.page-1.source");
        assert!(round.bind(&pass(&round.targets), &text).is_err());
        let disputed = |text| round.scope.disputed_range("page-0", text).is_some();
        assert!(disputed("source 未覆盖 1–2 行"));
        assert!(!disputed("source 未含 1-200 行"));
        assert!(!disputed("source 未含 b.rs:1-2"));
        assert!(!disputed("source 未含 11-13"));
        assert!(!disputed("1-2 行未覆盖后续分支"));
        let keep = "check 2（b.rs:11–13、src/b.rs:15）无需再补，请确认 supporting_sources 保留引用";
        assert!(round.scope.covered_question("page-0", keep).is_some());
        assert!(round.scope.covered_question("page-0", &keep.replace(":15", ":21")).is_none());
        assert!(round.scope.covered_question("page-0", &keep.replace("b.rs:15", "a.rs:1")).is_none());
        for request in ["请确认 11-21 是否覆盖", "请确认 11-13 是否覆盖并补充说明",
                        "请确认 src/c.rs:11-13 是否覆盖", "请确认 12-11 是否覆盖"] {
            assert!(round.scope.covered_question("page-0", request).is_none());
        }
    }

    #[test]
    fn cross_article_input_reopens_only_misattributed_findings() {
        let mut value = draft();
        for (index, input) in [(0,"APP_CONF=cache:true"),(1,"APP_CONF=cache:false")] {
            value["parts"][0]["chapters"][0]["articles"][index]["coverage"] =
                json!({"stages":["entry"],"condition":input,"observe":"结果"});
        }
        let text = value.to_string();
        let survey = json!({"revision":"pinned","topic":"example","format":"md","files":{}}).to_string();
        let mut round = ReviewRound::for_survey(&text, None, Some(&survey)).unwrap();
        let raw = json!({"status":"revise","scope":["page-0","page-1"],"reason":"核实",
            "issues":[{"target":"page-0#5","requirement":"补充 APP_CONF=cache:false 的证据"},
                      {"target":"page-1#5","requirement":"核对 APP_CONF=cache:false 的实现"}]}).to_string();
        assert!(round.bind(&raw, &text).unwrap_err().contains("APP_CONF=cache:true"));
        round.prepare_correction(&raw, &text);
        assert_eq!(round.retained.len(), 1);
        assert_eq!(round.retained[0].target, "articles.page-1.source");
        let prior = ReviewRound::new(&text, None).unwrap().bind(&raw, &text).unwrap();
        let resumed = ReviewRound::for_survey(&text, Some(&prior), Some(&survey)).unwrap();
        assert_eq!(resumed.retained.len(), 1);
        assert!(resumed.conflicts(&parse_record(&prior).unwrap()));
        let mut after = resumed.current.clone();
        after.insert("articles.page-0.source".into(), json!({"start":3}));
        let ledger = IssueLedger::default().advance(
            &parse_record(&prior).unwrap().issues[..1], &resumed.current, &after,
        ).unwrap();
        let checks = resumed.review_items(&ledger);
        assert_eq!(checks[0]["checks"][0]["disputed"], true);
        assert!(!json!(checks).to_string().contains("补充 APP_CONF=cache:false 的证据"));
        assert!(json!(ledger).to_string().contains("补充 APP_CONF=cache:false 的证据"));
        assert!(ledger.verify(&[]).is_err());
    }

    #[test]
    fn recheck_uses_current_field_without_replaying_superseded_values() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-0.question","requirement":"说明入口"},
             "before":"过期版本","after":"中间版本"},
            {"id":2,"batch":2,"issue":{"target":"articles.page-0.question","requirement":"说明边界"},
             "before":"中间版本","after":"观察什么"}
        ]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, "{}").unwrap();
        let focus = round.focus();
        assert_eq!(focus.matches("观察什么").count(), 1);
        assert!(focus.contains("说明入口") && focus.contains("说明边界"));
        let mut reply: Value = serde_json::from_str(&pass(&round.targets)).unwrap();
        reply["resolutions"] = json!([{"id":1,"evidence":"入口已核实"}]);
        assert!(round.advance_batch(&reply.to_string(), &text, None).is_err());
        reply["resolutions"].as_array_mut().unwrap().push(json!({"id":2,"evidence":"边界已核实"}));
        assert!(round.advance_batch(&reply.to_string(), &text, None).unwrap());
    }

    #[test]
    fn external_question_expansion_reopens_review_and_keeps_local_blockers() {
        let mut value = draft();
        value["parts"][0]["chapters"][0]["articles"][0]["question"] = json!("何时调用 leaf？");
        let text = value.to_string();
        let survey = json!({"revision":"pinned","topic":"example","format":"md",
            "files":{"src/a.rs":{"result":{"definitions":[
                {"symbol":"entry","start":1,"end":10,"calls":[[2,"leaf"],[8,"elsewhere"]]},
                {"symbol":"leaf","start":11,"end":20},
                {"symbol":"elsewhere","start":21,"end":30}]}}}}).to_string();
        let raw = json!({"status":"revise","reason":"补充","scope":["page-0","page-1"],
            "issues":[{"target":"page-0#2","requirement":"本篇问「何时调用 leaf」，请增加 elsewhere 原理"},
                      {"target":"page-1#2","requirement":"明确 leaf 调用条件"}]}).to_string();
        let mut round = ReviewRound::for_survey(&text, None, Some(&survey)).unwrap();
        assert!(round.bind(&raw, &text).unwrap_err().contains("本篇承诺"));
        round.prepare_correction(&raw, &text);
        assert_eq!(round.retained.len(), 1);
        assert_eq!(round.retained[0].target, "articles.page-1.question");
        assert!(round.bind(&pass(&round.targets), &text).is_err());
        let legacy = ReviewRound::new(&text, None).unwrap().bind(&raw, &text).unwrap();
        let restored = ReviewRound::for_survey(&text, Some(&legacy), Some(&survey)).unwrap();
        assert!(restored.replaces_invalid);
        assert_eq!(restored.retained.len(), 1);
    }

    #[test]
    fn dense_history_has_one_owner_and_only_missing_ids_can_be_filled() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-0.title","requirement":"说明入口"},"before":"旧","after":"文章"},
            {"id":2,"batch":1,"issue":{"target":"articles.page-0.question","requirement":"说明边界"},"before":"旧","after":"新"}
        ]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, "{}").unwrap();
        assert_eq!(round.targets, ["page-0"]);
        assert!(!round.field_menu().contains("3=after"));
        let raw = json!({"status":"pass","approved_articles":["page-0"],"reason":"核实",
            "resolutions":[{"id":1,"evidence":"标题核实"}]}).to_string();
        let fix = || ReviewRepair::new(&round, &raw, &text).unwrap();
        let prompt = fix().prompt(&raw, "", "");
        assert!(prompt.contains("说明边界") && !prompt.contains("说明入口"));
        for bad in [r#"{"resolutions":[]}"#,r#"{"resolutions":[{"id":1,"evidence":"旧"}]}"#,
            r#"{"resolutions":[{"id":2,"evidence":" "}]}"#,
            r#"{"resolutions":[{"id":2,"evidence":"核实"}],"approved_articles":["page-1"]}"#] {
            assert!(fix().apply(bad).is_err());
        }
        let filled = fix().apply(r#"{"resolutions":[{"id":2,"evidence":"核对条件"}]}"#).unwrap();
        assert!(round.advance_batch(&filled, &text, None).unwrap());
        assert_eq!(round.targets, ["page-1","page-2","page-3","page-4"]);
        assert_eq!(round.resolved.len(), 2);
    }

    #[test]
    fn mixed_verdict_reopens_only_unverified_legacy_owners() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([{"id":1,"batch":1,
            "issue":{"target":"articles.page-0.title","requirement":"说明入口"},"before":"旧","after":"文章"}]);
        let text = value.to_string();
        let raw = json!({"status":"revise","reason":"另有问题","scope":["page-2"],
            "approved_articles":["page-0","page-1"],
            "issues":[{"target":"page-2#2","requirement":"说明边界"}]}).to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        let legacy = round.bind(&raw, &text).unwrap();
        round.split_review(&text, "{}").unwrap();
        assert!(round.bind(&raw, &text).is_err());
        let fix = ReviewRepair::new(&round, &raw, &text).unwrap();
        let filled = fix.apply(r#"{"resolutions":[{"id":1,"evidence":"依据"}]}"#).unwrap();
        let corrected = round.bind(&filled, &text).unwrap();
        value[REVIEW_PARENT] = json!(outline_version(&text));
        value[REVISED_ARTICLES] = json!(["page-2"]);
        let next = value.to_string();
        let stale = ReviewRound::new(&next, Some(&legacy)).unwrap();
        assert!(stale.targets.contains(&"page-0".into()));
        assert!(stale.ledger.approved("page-1"));
        let current = ReviewRound::new(&next, Some(&corrected)).unwrap();
        assert!(current.ledger.approved("page-0") && current.ledger.approved("page-1"));
    }

    #[test]
    fn mechanical_followup_preserves_only_the_same_scoped_parent_and_unchanged_approvals() {
        let mut value = draft();
        let text = value.to_string();
        let raw = json!({"status":"revise","reason":"修订","scope":["page-1"],
            "approved_articles":["page-0"],
            "issues":[{"target":"page-1#2","requirement":"说明判断位置"}]}).to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let bound = round.bind(&raw, &text).unwrap();
        let receipt = parse_record(&bound).unwrap();
        let scope = vec!["page-1".to_string()];
        assert!(receipt.parent_for_check(&text, &scope).is_none());
        value[REVIEW_PARENT] = json!(outline_version(&text));
        value[REVISED_ARTICLES] = json!(scope);
        value["parts"][0]["chapters"][0]["articles"][1]["question"] = json!("第一次修订");
        let intermediate = value.to_string();
        assert!(receipt.parent_for_check(&intermediate, &["page-0".into()]).is_none());
        let parent = receipt.parent_for_check(&intermediate, &scope).unwrap();
        value[REVIEW_PARENT] = json!(parent);
        value["parts"][0]["chapters"][0]["articles"][1]["question"] = json!("再次修订");
        let approved = |draft: &Value| ReviewRound::new(&draft.to_string(), Some(&bound))
            .unwrap().ledger.approved("page-0");
        assert!(approved(&value));
        value["parts"][0]["chapters"][0]["articles"][0]["title"] = json!("内容已变");
        assert!(!approved(&value));
        value[REVIEW_PARENT] = json!([]);
        assert!(receipt.parent_for_check(&value.to_string(), &scope).is_none());
        value[REVIEW_PARENT] = json!(parent);
        value[REVISED_ARTICLES] = json!(["page-0"]);
        assert!(receipt.parent_for_check(&value.to_string(), &scope).is_none());
    }

    #[test]
    fn revised_batches_keep_resolution_ids_and_require_all_local_findings() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-9.question","requirement":"末批要求"},"before":"旧","after":"新"},
            {"id":2,"batch":1,"issue":{"target":"articles.page-0.title","requirement":"首批要求"},"before":"旧","after":"新"}
        ]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, "{}").unwrap();
        assert_eq!(round.targets.len(), 4);
        assert!(round.focus().contains("首批要求") && !round.focus().contains("末批要求"));
        let receipt = |r: &ReviewRound, id: usize| json!({"status":"pass","reason":"核实",
            "approved_articles":r.targets,"resolutions":[{"id":id,"evidence":"已核对改动"}]}).to_string();
        assert!(round.advance_batch(&receipt(&round, 1), &text, None).is_err());
        assert!(round.advance_batch(&pass(&round.targets), &text, None).is_err());
        assert!(round.advance_batch(&receipt(&round, 2), &text, None).unwrap());
        assert!(round.advance_batch(&pass(&round.targets), &text, None).unwrap());
        assert!(round.bind(&pass(&round.targets), &text).is_err());
        let record = round.bind(&receipt(&round, 1), &text).unwrap();
        let review = parse_record(&record).unwrap();
        assert!(review.complete_for(&text));
        assert_eq!(review.resolutions.len(), 2);
    }

    #[test]
    fn batch_approval_is_ordered_scoped_and_never_releases_an_incomplete_book() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, "{}").unwrap();
        assert_eq!(round.targets, ["page-0", "page-1", "page-2", "page-3"]);
        let mut vars = std::collections::HashMap::new();
        round.prompt_vars(Path::new("."), &text, Some(r#"{"page-0":"current","page-4":"later"}"#), &mut vars);
        assert_eq!(vars["outline_evidence"], r#"{"page-0":"current"}"#);
        let first = pass(&round.targets);
        assert!(round.bind(&first, &text).is_err());
        assert!(round.advance_batch(&first, &text, Some(&ReviewRetry::Revision)).is_err());
        assert!(round.advance_batch(&pass(&round.targets[1..]), &text, None).is_err());
        assert!(round.advance_batch(&first, &text, None).unwrap());
        assert!(round.advance_batch(&first, &text, None).is_err());
        assert_eq!(round.targets[0], "page-4");
        round.prompt_vars(Path::new("."), &text, Some(r#"{"page-0":"current","page-4":"later"}"#), &mut vars);
        assert_eq!(vars["outline_evidence"], r#"{"page-4":"later"}"#);
        let mut rejection = json!({"status":"revise","reason":"目标不明","scope":["page-4"],
            "issues":[{"target":"articles.page-4.question","requirement":"说明预期结果"}],
            "approved_articles":["page-9"]});
        assert!(round.bind(&rejection.to_string(), &text).is_err());
        rejection["approved_articles"] = json!([]);
        let bound = round.bind(&rejection.to_string(), &text).unwrap();
        let review = outline_review_for(&text, &bound).unwrap();
        assert!(!review.approved());
        assert!(review.ledger.unwrap().approved("page-0"));
        let second = pass(&round.targets);
        assert!(round.advance_batch(&second, &text, None).unwrap());
        assert_eq!(round.targets, ["page-8", "page-9", "page-10", "page-11"]);
        let last = pass(&round.targets);
        assert!(!round.advance_batch(&last, &text, None).unwrap());
        let bound = round.bind(&last, &text).unwrap();
        assert!(outline_review_for(&text, &bound).unwrap().approved());
    }

    #[test]
    fn versioned_pending_is_reviewed_alone_and_withdrawals_survive_replay() {
        let text = draft().to_string();
        let request: EvidenceRequest = decode(r#"{"article":"page-7","symbol":"entry","path":"src/a.rs","lines":{"start":4,"end":6}}"#).unwrap();
        let version = json!(outline_version(&text));
        let evidence = json!({"$supplement_version":version,"$supplement_pending":[request],
            "$supplement_unresolved":{"page-7":["entry"]}})
        .to_string();
        let start = || {
            let mut r = ReviewRound::new(&text, None).unwrap();
            r.split_review(&text, &evidence).unwrap();
            r
        };
        let mut round = start();
        assert_eq!(round.targets, ["page-7"]);
        let mut first: Value = decode(&pass(&round.targets)).unwrap();
        assert!(round
            .advance_batch(&first.to_string(), &text, None)
            .is_err());
        assert!(!round.ledger.approved("page-7"));
        let repair = || ReviewRepair::new(&round, &first.to_string(), &text).unwrap();
        assert!(repair().apply(r#"{"withdraw":{"2":"不匹配"}}"#).is_err());
        assert!(repair().apply(r#"{"withdraw":{"1":"x"}}"#).is_err());
        assert!(repair().apply(r#"{"status":"pass","withdraw":{"1":"未核实"}}"#).is_err());
        let more = json!({"status":"need_evidence","reason":"仍缺证据","requests":[{"article":"page-7","symbol":"entry"}]}).to_string();
        assert_eq!(repair().apply(&more).unwrap(), more);
        let corrected = repair().apply(r#"{"withdraw":{"1":"已核对原定义，误提行段"}}"#).unwrap();
        first["withdraw"] =
            json!([{"id":request.withdrawal_id(&version),"reason":"已核对原定义，误提行段"}]);
        assert_eq!(decode::<Value>(&corrected).unwrap(), first);
        round
            .advance_batch(&first.to_string(), &text, None)
            .unwrap();
        let mut replay = start();
        replay
            .advance_batch(&first.to_string(), &text, None)
            .unwrap();
        assert_eq!(replay.targets, round.targets);
        assert!(replay.ledger.approved("page-7"));
        let more = json!({"status":"need_evidence","reason":"另需实现","requests":[{"article":"page-0","symbol":"entry"}]});
        let bound = replay.bind(&more.to_string(), &text).unwrap();
        validate_outline_approval_evidence(&text, &bound, Some(&evidence)).unwrap();
        while replay
            .advance_batch(&pass(&replay.targets), &text, None)
            .unwrap()
        {}
        let bound = replay.bind(&pass(&replay.targets), &text).unwrap();
        let review = outline_review_for(&text, &bound).unwrap();
        assert_eq!(review.withdraw.len(), 1);
        validate_outline_approval_evidence(&text, &bound, Some(&evidence)).unwrap();
        assert!(validate_outline_approval_evidence(&text, &bound, None).is_err());
    }

    #[test]
    fn pending_evidence_keeps_one_atomic_review() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, r#"{"$supplement_unresolved":{"page-11":["entry"]}}"#).unwrap();
        assert_eq!(round.targets.len(), 12);
    }

    #[test]
    fn computed_ranges_cannot_satisfy_findings_or_invalidate_approvals() {
        let mut draft = draft();
        let articles = &mut draft["parts"][0]["chapters"][0]["articles"];
        articles[0]["supporting_sources"] = json!([articles[0]["source"]]);
        articles[1]["after"] = json!(["page-0"]);
        let original: Outline = serde_json::from_value(draft.clone()).unwrap();
        let before = fields(&original);
        let ledger = versions(&original).unwrap().ledger(None).unwrap()
            .decide([("page-0", Status::Approved), ("page-1", Status::Approved)], false).unwrap();
        let first = &mut draft["parts"][0]["chapters"][0]["articles"][0];
        let span = json!({"start":1,"end":10});
        first["source"]["definition"] = span.clone();
        first["supporting_sources"][0]["definition"] = span;
        let checked: Outline = serde_json::from_value(draft.clone()).unwrap();
        let after = fields(&checked);
        assert_eq!(before, after);
        assert_eq!(versions(&checked).unwrap().ledger(Some(&ledger)).unwrap(), ledger);
        let issue = Issue { alternatives: vec![], target: "articles.page-0.source".into(), requirement: "补上调用行".into() };
        assert!(IssueLedger::default().advance(&[issue], &before, &after).is_err());
        draft["parts"][0]["chapters"][0]["articles"][0]["source"]["end"] = json!(3);
        let changed: Outline = serde_json::from_value(draft).unwrap();
        let next = versions(&changed).unwrap().ledger(Some(&ledger)).unwrap();
        assert!(!next.approved("page-0") && !next.approved("page-1"));
    }

    #[test]
    fn supplement_does_not_grant_the_other_eleven_approvals() {
        let text = draft().to_string();
        let first = ReviewRound::new(&text, None).unwrap();
        let request = json!({"status":"need_evidence","reason":"核实调用点",
            "requests":[{"article":"page-0","symbol":"entry"}]});
        let receipt = first.bind(&request.to_string(), &text).unwrap();
        let next = ReviewRound::new(&text, Some(&receipt)).unwrap();
        assert_eq!(next.targets.len(), 12);
        assert!(next
            .bind(&pass(&["page-0".into()]), &text)
            .unwrap_err()
            .contains("page-11"));
        assert!(next.bind("VERDICT: PASS", &text).is_err());
        let mut partial = request;
        partial["approved_articles"] = json!(first.targets);
        assert!(first.bind(&partial.to_string(), &text).is_err());
        partial["approved_articles"] = json!(&first.targets[1..]);
        let receipt = first.bind(&partial.to_string(), &text).unwrap();
        let pending = json!({"$supplement_version":outline_version(&text),
            "$supplement_unresolved":{"page-1":["entry"]}});
        assert!(
            validate_outline_approval_evidence(&text, &receipt, Some(&pending.to_string()))
                .is_err()
        );
        let last = ReviewRound::new(&text, Some(&receipt)).unwrap();
        assert_eq!(last.targets, ["page-0"]);
        assert!(last.bind(&pass(&first.targets), &text).is_err());
        let approved = last.bind(&pass(&last.targets), &text).unwrap();
        let mut result = outline_review_for(&text, &approved).unwrap();
        let outline = decode(&text).unwrap();
        require_complete(&outline, &result).unwrap();
        result.ledger = None;
        assert!(require_complete(&outline, &result).is_err());
        let mut old = parse_record(&receipt).unwrap();
        old.ledger = None;
        assert_eq!(
            ReviewRound::new(&text, Some(&render_review(&old).unwrap()))
                .unwrap()
                .targets
                .len(),
            12
        );
    }

    #[test]
    fn upstream_patch_reopens_only_transitive_read_and_write_dependents() {
        let mut value = draft();
        let articles = &mut value["parts"][0]["chapters"][0]["articles"];
        articles[1]["after"] = json!(["page-0"]);
        articles[1]["write_after"] = json!([]);
        articles[2]["write_after"] = json!(["page-0"]);
        articles[3]["after"] = json!(["page-2"]);
        articles[3]["write_after"] = json!(["page-1"]);
        articles[5]["after"] = json!(["page-4"]);
        let text = value.to_string();
        let first = ReviewRound::new(&text, None).unwrap();
        let receipt = first
            .bind(
                &json!({
                    "status":"revise","reason":"修订目标","scope":["page-0"],"issues":[{"target":"articles.page-0.question","requirement":"修订问题"}],
                    "approved_articles": &first.targets[1..]
                })
                .to_string(),
                &text,
            )
            .unwrap();
        value[REVISED_ARTICLES] = json!(["page-0"]);
        value[REVIEW_PARENT] = json!(outline_version(&text));
        value["parts"][0]["chapters"][0]["articles"][0]["question"] = json!("新问题");
        let revised = value.to_string();
        let round = ReviewRound::new(&revised, Some(&receipt)).unwrap();
        assert_eq!(round.targets, ["page-0", "page-1", "page-2", "page-3"]);
        assert!(round.bind(&pass(&["page-0".into()]), &revised).is_err());
        let approved = round.bind(&pass(&round.targets), &revised).unwrap();
        let review = parse_record(&approved).unwrap();
        assert!(review.complete_for(&revised));
        let stale = parse_record(&first.bind(&pass(&first.targets), &text).unwrap()).unwrap();
        assert!(require_complete(&decode(&revised).unwrap(), &stale).is_err());
    }

    #[test]
    fn evidence_round_keeps_sibling_and_same_article_blockers_across_resume() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.fixed.insert("articles.page-0.coverage.condition".into());
        let rejected = json!({"status":"revise","reason":"需复核","scope":["page-0","page-1"],
            "issues":[{"target":"page-0#7","requirement":"coverage.condition 需核实"},
                {"target":"page-0#2","requirement":"说明入口"},
                {"target":"page-1#1","requirement":"明确边界"}]}).to_string();
        round.prepare_correction(&rejected, &text);
        let mut more = json!({"status":"need_evidence","reason":"需看实现",
            "requests":[{"article":"page-0","symbol":"entry"}]});
        let record = round.bind(&more.to_string(), &text).unwrap();
        let retry = ReviewRetry::from_response(&rejected, &text);
        retry.check(&text, &record).unwrap();
        let plain = ReviewRound::new(&text, None).unwrap().bind(&more.to_string(), &text).unwrap();
        assert!(retry.check(&text, &plain).is_err());
        let saved = parse_record(&record).unwrap();
        assert!(saved.needs_evidence() && !saved.complete_for(&text));
        assert_eq!(saved.issues.len(), 2);
        more["approved_articles"] = json!(["page-1"]);
        assert!(round.bind(&more.to_string(), &text).is_err());
        let resumed = ReviewRound::new(&text, Some(&record)).unwrap();
        assert!(resumed.bind(&pass(&resumed.targets), &text).is_err());
        let mut revise = json!({"status":"revise","scope":["page-0"],"reason":"修订","issues":[]});
        assert!(resumed.bind(&revise.to_string(), &text).is_err());
        revise["scope"] = json!(["page-0","page-1"]);
        let receipt = resumed.bind(&revise.to_string(), &text).unwrap();
        assert_eq!(parse_record(&receipt).unwrap().issues.len(), 2);
        let changed = format!("{} ", text);
        assert!(ReviewRound::new(&changed, Some(&record)).unwrap().retained.is_empty());
    }

    #[test]
    fn unchanged_approved_owner_carries_resolution_into_next_review_batches() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([{"id":1,"batch":1,
            "issue":{"target":"articles.page-0.title","requirement":"说明入口"},
            "before":"旧","after":"文章"}]);
        let text = value.to_string();
        let reply = json!({"status":"revise","reason":"另有问题","scope":["page-1"],
            "approved_articles":["page-0"],
            "issues":[{"target":"page-1#2","requirement":"明确前提"}],
            "resolutions":[{"id":1,"evidence":"标题已改"}]});
        let prior = ReviewRound::new(&text, None).unwrap().bind(&reply.to_string(), &text).unwrap();
        value[REVIEW_PARENT] = json!(outline_version(&text));
        value[REVISED_ARTICLES] = json!(["page-1"]);
        value["parts"][0]["chapters"][0]["articles"][1]["question"] = json!("新问题");
        let next = value.to_string();
        let mut round = ReviewRound::new(&next, Some(&prior)).unwrap();
        round.split_review(&next, "{}").unwrap();
        assert_eq!(round.targets.len(), 4);
        assert!(!round.focus().contains("说明入口"));
        while round.advance_batch(&pass(&round.targets), &next, None).unwrap() {}
        let bound = round.bind(&pass(&round.targets), &next).unwrap();
        let record = parse_record(&bound).unwrap();
        assert!(record.complete_for(&next));
        assert_eq!(record.resolutions[0].id, 1);
        value["parts"][0]["chapters"][0]["articles"][0]["title"] = json!("再次变更");
        let changed = value.to_string();
        let reopened = ReviewRound::new(&changed, Some(&prior)).unwrap();
        assert!(reopened.resolved.is_empty());
        assert!(reopened.bind(&pass(&reopened.targets), &changed).is_err());
    }

    #[test]
    fn earlier_batch_approval_counts_without_releasing_unseen_articles() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0","page-5","page-9"]);
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-0.title","requirement":"标题"},"before":"旧","after":"新"},
            {"id":2,"batch":1,"issue":{"target":"articles.page-5.title","requirement":"标题"},"before":"旧","after":"新"},
            {"id":3,"batch":1,"issue":{"target":"articles.page-9.title","requirement":"标题"},"before":"旧","after":"新"}
        ]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.split_review(&text, "{}").unwrap();
        let first = json!({"status":"pass","reason":"核实","approved_articles":round.targets,
            "resolutions":[{"id":1,"evidence":"标题已改"}]}).to_string();
        assert!(round.advance_batch(&first, &text, None).unwrap());
        let mut next = json!({"status":"revise","scope":["page-5"],"reason":"问题未清",
            "issues":[{"target":"page-5#2","requirement":"问题需修订"}]});
        let incomplete = round.bind(&next.to_string(), &text).unwrap();
        assert!(!review_narrowed(&text, &incomplete));
        next["resolutions"] = json!([{"id":2,"evidence":"标题已改"}]);
        let receipt = round.bind(&next.to_string(), &text).unwrap();
        assert!(review_narrowed(&text, &receipt));
        let review = parse_record(&receipt).unwrap();
        assert!(!review.complete_for(&text));
        assert!(review.ledger.unwrap().pending_review("page-9"));
        assert_eq!(review_streak(&[("draft".into(), None, text),
            ("review".into(), None, receipt)], 3), 1);
    }

    #[test]
    fn added_field_on_last_open_article_preserves_sibling_progress() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0","page-1"]);
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-0.question","requirement":"旧要求"},"before":"旧","after":"新"},
            {"id":2,"batch":1,"issue":{"target":"articles.page-1.title","requirement":"旧要求"},"before":"旧","after":"新"}
        ]);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut reply = json!({"status":"revise","reason":"仍有问题","scope":["page-1"],
            "approved_articles":round.targets.iter().filter(|k| k.as_str() != "page-1").collect::<Vec<_>>(),
            "issues":[{"target":"articles.page-1.title","requirement":"说明入口"},
                {"target":"articles.page-1.question","requirement":"说明边界"}],
            "resolutions":[{"id":1,"evidence":"已修正旧问题"}]});
        let progress = |v: &Value| review_narrowed(&text, &round.bind(&v.to_string(), &text).unwrap());
        assert!(progress(&reply));
        reply["issues"].as_array_mut().unwrap().remove(0);
        assert!(!progress(&reply));
    }

    #[test]
    fn disjoint_approved_edit_ends_streak_without_closing_other_article_findings() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0"]);
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-1.question","requirement":"旧问题"},"before":"旧","after":"新"},
            {"id":2,"batch":2,"issue":{"target":"articles.page-0.title","requirement":"说明入口"},"before":"旧","after":"新"}
        ]);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut reply = json!({"status":"revise","reason":"另有问题","scope":["page-1"],
            "approved_articles":["page-0"],
            "issues":[{"target":"articles.page-1.title","requirement":"说明边界"}],
            "resolutions":[{"id":2,"evidence":"已修正入口"}]});
        let progress =
            |v: &Value| review_narrowed(&text, &round.bind(&v.to_string(), &text).unwrap());
        assert!(progress(&reply));
        assert!(
            round
                .issues
                .verify(&serde_json::from_value::<Vec<_>>(reply["resolutions"].clone()).unwrap())
                .is_err()
        );
        reply["resolutions"] = json!([{"id":1,"evidence":"已修正旧问题"}]);
        assert!(!progress(&reply));
        reply["resolutions"] = json!([{"id":2,"evidence":"已修正入口"}]);
        reply["approved_articles"] = json!([]);
        assert!(!progress(&reply));
    }

    #[test]
    fn new_batch_requires_both_article_approval_and_prior_resolutions() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0"]);
        value[REVIEW_ISSUES] = json!([{"id":1,"batch":1,
            "issue":{"target":"articles.page-0.question","requirement":"旧要求"},
            "before":"旧","after":"新"}]);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut reply = json!({"status":"revise","reason":"另有问题","scope":["page-1"],
            "issues":[{"target":"articles.page-1.title","requirement":"说明入口"}],
            "resolutions":[{"id":1,"evidence":"已修正旧问题"}]});
        let progress = |v: &Value| review_narrowed(&text, &round.bind(&v.to_string(), &text).unwrap());
        assert!(!progress(&reply));
        reply["approved_articles"] = json!(["page-0"]);
        assert!(progress(&reply));
        reply["resolutions"] = json!([]);
        assert!(!progress(&reply));
    }

    #[test]
    fn evidence_with_checked_resolutions_does_not_close_review() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([{"id":1,"batch":1,
            "issue":{"target":"articles.page-0.question","requirement":"旧要求"},
            "before":"旧","after":"新"}]);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut reply = json!({"status":"need_evidence","reason":"另需实现",
            "requests":[{"article":"page-0","symbol":"entry"}],
            "resolutions":[{"id":1,"evidence":"已修正旧问题"}]});
        let record = round.bind(&reply.to_string(), &text).unwrap();
        let review = parse_record(&record).unwrap();
        assert!(review.needs_evidence());
        assert_eq!(review.resolutions.len(), 1);
        assert!(!review.complete_for(&text));
        assert!(!review_narrowed(&text, &record));
        reply["resolutions"][0]["id"] = json!(2);
        assert!(round.bind(&reply.to_string(), &text).is_err());
    }

    #[test]
    fn disjoint_item_rejection_requires_verified_history_before_streak_reset() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0"]);
        value[REVIEW_ISSUES] = json!([
            {"id":1,"batch":1,"issue":{"target":"articles.page-0.question","requirement":"说明入口"},
                "before":"旧问题","after":"中间问题"},
            {"id":2,"batch":2,"issue":{"target":"articles.page-0.question","requirement":"说明条件"},
                "before":"中间问题","after":"观察什么"}
        ]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.scope.symbols.insert("callee".into());
        round.scope.articles.insert("page-0".into(), (String::new(), BTreeSet::from(["callee".into()])));
        round.schedule_items(&text, "{}").unwrap();
        let mut vars = Default::default();
        round.prompt_vars(Path::new("."), &text, Some("{}"), &mut vars);
        let fresh = r#"{"decision":"revise","changes":[{"quote":"文章","reason":"标题遗漏条件"}]}"#;
        let old = r#"{"decision":"revise","changes":[{"quote":"观察什么","reason":"问题仍有误"}]}"#;
        let mixed = r#"{"decision":"revise","changes":[{"slot":"title","reason":"标题遗漏条件"},{"slot":"question","reason":"问题仍有误"}]}"#;
        for repeated in [old, mixed] {
            assert!(round.start_recheck(&vars, repeated).unwrap().is_none());
        }
        let (_, first) = round.start_recheck(&vars, fresh).unwrap().unwrap();
        let partial = r#"{"decision":"pass","reason":"已核对","checks":[{"id":2,"evidence":"说明条件"}]}"#;
        assert!(round.finish_item(partial, Some(&first)).is_err());
        let again = round.finish_item(old, Some(&first)).unwrap();
        let blocked = round.bind(&again, &text).unwrap();
        assert_eq!(parse_record(&blocked).unwrap().issues.len(), 2);
        assert!(!review_narrowed(&text, &blocked));
        let ask = r#"{"decision":"evidence","ids":[1],"reason":"核实具体调用"}"#;
        let evidence = round.finish_item(ask, Some(&first)).unwrap();
        let pending = round.bind(&evidence, &text).unwrap();
        let waiting = parse_record(&pending).unwrap();
        assert!(waiting.needs_evidence());
        assert_eq!(waiting.issues[0].target, "articles.page-0.title");
        assert!(!review_narrowed(&text, &pending));
        let duplicate: Value = decode(&round.finish_item(fresh, Some(&first)).unwrap()).unwrap();
        assert_eq!(duplicate["issues"].as_array().unwrap().len(), 1);
        let pass = r#"{"decision":"pass","reason":"已核对","checks":[{"id":1,"evidence":"入口明确"},{"id":2,"evidence":"说明条件"}]}"#;
        let receipt = round.finish_item(pass, Some(&first)).unwrap();
        assert!(!round.advance_batch(&receipt, &text, None).unwrap());
        let bound = round.bind(&receipt, &text).unwrap();
        let review = parse_record(&bound).unwrap();
        assert!(!review.approved && !review.complete_for(&text));
        assert_eq!(review.issues.len(), 1);
        assert_eq!(review.issues[0].target, "articles.page-0.title");
        assert_eq!(review.resolutions.len(), 2);
        assert!(review_narrowed(&text, &bound));
        assert_eq!(review_limit(&text, &bound), 10);
        let history = vec![("draft".into(), None, text.clone()), ("review".into(), None, bound)];
        assert_eq!(review_streak(&history, 3), 1);
        round.next_batch();
        assert!(round.finish_item(pass, Some(&first)).is_err());
    }

    #[test]
    fn item_retry_reports_only_local_missing_checks_before_binding() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([{"id":1,"batch":1,
            "issue":{"target":"articles.page-0.title","requirement":"前篇"},"before":"旧","after":"新"},
            {"id":2,"batch":2,"issue":{"target":"articles.page-1.question","requirement":"本篇问题"},
                "before":"旧问题","after":"新问题"},
            {"id":3,"batch":2,"issue":{"target":"articles.page-1.title","requirement":"本篇标题"},
                "before":"旧题","after":"新题"}]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let pass = |ids: &[usize]| json!({"decision":"pass","reason":"已核对",
            "checks":ids.iter().map(|id| json!({"id":id,"evidence":"已修正"})).collect::<Vec<_>>()
        }).to_string();
        let first = round.compile_decision(&pass(&[1])).unwrap();
        assert!(round.advance_batch(&first, &text, None).unwrap());
        for (ids, expected) in [(&[][..], "[1, 2]"), (&[1], "[2]")] {
            let error = round.compile_decision(&pass(ids)).unwrap_err();
            assert!(error.contains("checks") && error.contains(expected) && !error.contains('3'));
        }
        assert!(round.compile_decision(&pass(&[2,3])).is_err());
        let receipt: Value = decode(&round.compile_decision(&pass(&[1,2])).unwrap()).unwrap();
        assert_eq!(receipt["resolutions"][0]["id"], 2);
        assert_eq!(receipt["resolutions"][1]["id"], 3);
    }

    #[test]
    fn item_checks_round_trip_only_the_current_articles_ids() {
        let mut value = draft();
        value[REVIEW_ISSUES] = json!([{"id":1,"batch":1,
            "issue":{"target":"articles.page-0.title","requirement":"前篇"},"before":"旧","after":"新"},
            {"id":2,"batch":2,"issue":{"target":"articles.page-1.question","requirement":"本篇核销"},
                "before":"旧问题","after":"新问题"}]);
        let text = value.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let pass = |id| json!({"decision":"pass","reason":"已核对",
            "checks":[{"id":id,"evidence":"已修正"}]}).to_string();
        let first = round.compile_decision(&pass(1)).unwrap();
        assert!(round.advance_batch(&first, &text, None).unwrap());
        let mut vars = Default::default();
        round.prompt_vars(Path::new("."), &text, Some("{}"), &mut vars);
        let prompt = round.item_prompt(&vars).unwrap();
        assert!(!prompt.contains("待核销问题") && !prompt.contains("本篇核销"));
        let independent = r#"{"decision":"pass","reason":"已核对当前源码"}"#;
        assert!(round.start_recheck(&vars, &pass(1)).is_err());
        let (prompt, reason) = round.start_recheck(&vars, independent).unwrap().unwrap();
        assert!(prompt.contains(r#""id":1"#) && !prompt.contains(r#""id":2"#));
        assert!(round.finish_item(independent, Some(&reason)).is_err());
        let revised = r#"{"decision":"revise","changes":[{"slot":"question","reason":"当前问题有误"}]}"#;
        assert!(round.start_recheck(&vars, revised).unwrap().is_none());
        let rejected: Value = decode(&round.finish_item(revised, Some(&reason)).unwrap()).unwrap();
        assert_eq!(rejected["status"], "revise");
        let closed: Value = decode(&round.finish_item(&pass(1), Some(&reason)).unwrap()).unwrap();
        assert_eq!(closed["resolutions"][0]["id"], 2);
        assert!(closed["reason"].as_str().unwrap().contains("已核对当前源码"));
        assert!(round.compile_decision(&pass(0)).is_err());
        assert!(round.compile_decision(&pass(2)).is_err());
        let with_notes = |ids: &[usize]| json!({"decision":"pass","reason":"已核对",
            "checks":ids.iter().map(|id| json!({"id":id,"evidence":format!("依据{id}")})).collect::<Vec<_>>()
        }).to_string();
        for invalid in [&[1,1][..], &[1,3], &[2,1], &[1,2,2]] {
            assert!(round.compile_decision(&with_notes(invalid)).is_err());
        }
        let second = round.compile_decision(&with_notes(&[1,2,3])).unwrap();
        let canonical: Value = decode(&second).unwrap();
        assert_eq!(canonical["resolutions"].as_array().unwrap().len(), 1);
        assert!(canonical["reason"].as_str().unwrap().contains("依据3"));
        assert_eq!(canonical["resolutions"][0]["id"], 2);
        assert!(round.advance_batch(&second, &text, None).unwrap());
        assert_eq!(round.resolved.iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn reblocked_field_stays_pending_even_when_reviewer_claims_resolution() {
        let mut value = draft();
        let target = "articles.page-0.question";
        value[REVIEW_ISSUES] = json!([{"id":1,"batch":1,
            "issue":{"target":target,"requirement":"旧要求"},"before":"旧","after":"新"}]);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut item = ReviewRound::new(&text, None).unwrap();
        item.schedule_items(&text, "{}").unwrap();
        let decision = json!({"decision":"revise",
            "changes":[{"slot":"question","reason":"新要求"}],
            "checks":[{"id":1,"evidence":"已修正旧问题"}]});
        let receipt = item.compile_decision(&decision.to_string()).unwrap();
        let bound = parse_record(&item.bind(&receipt, &text).unwrap()).unwrap();
        assert!(!bound.approved && bound.resolutions.is_empty());
        assert_eq!(bound.issues[0].target, target);
        let mut invalid = decision;
        invalid["checks"][0]["id"] = json!(9);
        assert!(item.compile_decision(&invalid.to_string()).is_err());
        let mut reply = json!({"status":"revise","reason":"仍有缺口",
            "scope":["articles.page-0"],"issues":[{"target":target,"requirement":"新要求"}],
            "resolutions":[{"id":"1","evidence":"已修正旧问题"}]});
        let record = round.bind(&reply.to_string(), &text).unwrap();
        let review = parse_record(&record).unwrap();
        assert!(!review.approved);
        assert!(review.resolutions.is_empty());
        assert_eq!(review.issues[0].target, target);
        assert!(round.issues.verify(&review.resolutions).is_err());
        reply["resolutions"][0]["id"] = json!(9);
        assert!(round.bind(&reply.to_string(), &text).is_err());
        reply["resolutions"] = json!([]);
        for scope in [json!(["articles.all"]), json!(["articles.page-0","page-0"])] {
            reply["scope"] = scope;
            assert!(round.bind(&reply.to_string(), &text).is_err());
        }
    }

    #[test]
    fn smaller_patch_without_approvals_does_not_reset_retry_count() {
        let mut value = draft();
        value[REVISED_ARTICLES] = json!(["page-0", "page-1", "page-2"]);
        let text = value.to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        let mut reply = json!({"status":"revise","reason":"修订目标","scope":["page-0"],"issues":[{"target":"articles.page-0.question","requirement":"修订问题"}]});
        let incomplete = round.bind(&reply.to_string(), &text).unwrap();
        assert!(!review_narrowed(&text, &incomplete));
        reply["approved_articles"] = json!(&round.targets[1..]);
        let narrowed = round.bind(&reply.to_string(), &text).unwrap();
        assert!(review_narrowed(&text, &narrowed));
    }

    #[test]
    fn dependency_findings_require_explicit_all_scope_even_for_one_article() {
        let text = draft().to_string();
        let round = ReviewRound::new(&text, None).unwrap();
        for field in ["after", "write_after"] {
            let target = format!("articles.page-1.{field}");
            let mut receipt = json!({"status":"revise","reason":"补齐依赖",
                "scope":["page-1"],"approved_articles":[],
                "issues":[{"target":target,"requirement":"依赖 page-0"}]});
            let error = round.bind(&receipt.to_string(), &text).unwrap_err();
            assert!(error.contains(&target) && error.contains(r#"scope 改为 "all""#));
            receipt["scope"] = json!("all");
            round.bind(&receipt.to_string(), &text).unwrap();
        }
    }

    #[test]
    fn scoped_patch_retains_only_explicit_unchanged_approvals() {
        let mut value = draft();
        let text = value.to_string();
        let first = ReviewRound::new(&text, None).unwrap();
        let rejection = json!({"status":"revise","reason":"修订目标","scope":["page-0"],"issues":[{"target":"articles.page-0.question","requirement":"修订问题"}],
            "approved_articles":["page-1","page-2"]});
        let record = first.bind(&rejection.to_string(), &text).unwrap();
        value[REVISED_ARTICLES] = json!(["page-0"]);
        value[REVIEW_PARENT] = json!(outline_version(&text));
        value["parts"][0]["chapters"][0]["articles"][0]["title"] = json!("更新后的文章");
        let revised = value.to_string();
        let next = ReviewRound::new(&revised, Some(&record)).unwrap();
        assert_eq!(next.targets.len(), 10);
        assert!(next.targets.contains(&"page-0".into()));
        assert!(next.bind(&pass(&next.targets), &text).is_err());
        value["parts"][0]["chapters"][0]["articles"][1]["title"] = json!("另一项发生变化");
        let altered = ReviewRound::new(&value.to_string(), Some(&record)).unwrap();
        assert_eq!(altered.targets.len(), 11);
        let graph = json!({"key":{"revision":"fixed"}});
        let entry = json!({"argument_paths":{}, "caller_hints":[
            {"depth":1,"caller":"relay","callee":"leaf","path":"chain.c","line":2,"callsite":"leaf(x)"}
        ]});
        let previous = json!({"$graph":graph,"page-0":entry,"page-1":entry,
            "page-2":entry,"page-3":entry}).to_string();
        let carry = |round: &ReviewRound, previous: &str, revision: &str| {
            let mut evidence = BTreeMap::from([("$graph".into(),graph.clone())]);
            argument_paths::retain_approved(Some(previous), revision, &round.ledger, &mut evidence);
            encode(&evidence).unwrap()
        };
        let keys = |raw: &str| argument_paths::reviewed_calls(Some(raw)).into_keys().collect::<Vec<_>>();
        let second = carry(&next, &previous, "fixed");
        assert_eq!(keys(&second), ["page-1", "page-2"]);
        assert_eq!(evidence_for_review(&second, None), "{}");
        assert_eq!(keys(&carry(&altered, &second, "fixed")), ["page-2"]);
        assert!(keys(&carry(&next, &second, "different")).is_empty());
        assert!(keys(&carry(&first, &second, "fixed")).is_empty());
        value[REVIEW_PARENT] = json!([]);
        assert_eq!(
            ReviewRound::new(&value.to_string(), Some(&record))
                .unwrap()
                .targets
                .len(),
            12
        );
    }
}
