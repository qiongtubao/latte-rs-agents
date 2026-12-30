//! Optional edits never enter the approval or dependency graph. A user selects
//! one suggestion by content ID, and the normal write/check/review/publish
//! workflow runs against the exact published version on which it was offered.
use super::*;
mod context;
pub(super) mod compare;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::collections::HashMap;

const MARK: &str = "BOOK_ADVISORIES_B64: ";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proposal {
    target: String,
    quote: String,
    evidence_ids: Vec<String>,
    suggestion: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Note {
    Scoped(Proposal),
    Legacy(String),
}

#[cfg(test)]
impl From<&str> for Note {
    fn from(text: &str) -> Self {
        Self::Legacy(text.to_owned())
    }
}

// Input from older models remains visible, but a label in free text
// cannot create a new command. Already sealed receipts replay unchanged.
pub(super) fn attach_review(pass: String, notes: &[Note]) -> Result<String, String> {
    let notes = notes
        .iter()
        .map(|n| match n {
            Note::Legacy(s) if !s.trim().is_empty() => {
                Note::Legacy(format!("人工核对：{}", s.trim()))
            }
            n => n.clone(),
        })
        .collect::<Vec<_>>();
    attach_notes(pass, &notes)
}

#[cfg(test)]
fn attach(pass: String, notes: &[String]) -> Result<String, String> {
    attach_notes(
        pass,
        &notes.iter().cloned().map(Note::Legacy).collect::<Vec<_>>(),
    )
}

// Keep untrusted prose opaque to the line-oriented verdict/target parser.
fn attach_notes(mut pass: String, notes: &[Note]) -> Result<String, String> {
    let notes: Vec<_> = notes
        .iter()
        .filter(|n| match n {
            Note::Legacy(s) => !s.trim().is_empty() && s.len() <= 2048,
            Note::Scoped(p) => p.render().len() <= 2048,
        })
        .take(16)
        .collect();
    if !notes.is_empty() {
        write!(pass, "\n{MARK}{}", STANDARD.encode(compact(&notes)?)).unwrap();
    }
    Ok(pass)
}

fn notes(raw: &str) -> Vec<Note> {
    raw.lines()
        .find_map(|s| s.strip_prefix(MARK))
        .and_then(|s| STANDARD.decode(s).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(super) fn bind(pass: String, response: &str) -> Result<String, String> {
    let body = attach_notes(pass.clone(), &notes(response))?;
    if body == pass {
        return Ok(pass);
    }
    Ok(format!(
        "{body}\nBOOK_ADVISORIES_SHA256: {}",
        publication::sha256(body.as_bytes())
    ))
}

pub(crate) fn selection(topic: &str) -> Option<(&str, &str)> {
    topic.trim().strip_prefix("--polish ")?.split_once(' ')
}

fn path(reference: &str) -> Result<String, String> {
    let (book, chapter, article) = article_ref(reference)?;
    if reference != format!("{book}/{chapter}/{article}") {
        return Err("无效的润色文章引用".into());
    }
    Ok(format!(
        ".latte/code2book/{book}/advisories/{chapter}/{article}.json"
    ))
}

#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proposal: Option<Proposal>,
    target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manual_reason: Option<String>,
    suggestion: String,
}

impl Proposal {
    fn render(&self) -> String {
        format!(
            "{}：原文「{}」 {} {}",
            self.target,
            self.quote,
            self.suggestion,
            self.evidence_ids.join(",")
        )
        .trim_end()
        .to_owned()
    }

    fn validate(
        &self,
        draft: &Draft,
        key: &str,
        rendered: &str,
        payload: &Value,
    ) -> Result<(), String> {
        let current = json!(draft);
        let before = article_repair::field(&current, key)
            .as_str()
            .unwrap_or_default();
        let quote = &self.quote;
        if self.suggestion.trim().is_empty()
            || rendered.contains(['\n', '\r'])
            || quote.contains(['「', '」'])
            || quote.chars().filter(|c| c.is_alphanumeric()).count() < 4
            || before.find(quote).is_none()
            || before.find(quote) != before.rfind(quote)
            || (key == "explanation" && sentence::Edit::advisory(before, rendered).is_none())
        {
            return Err("建议未唯一定位到目标原文，请人工核对".into());
        }
        // The field can contain several facts. An explicit “replace X with Y”
        // must refer to the same span as the structured source quotation.
        static FROM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r#"(?:将|把)\s*(?:“([^”]+)”|「([^」]+)」|"([^"]+)")\s*(?:改为|改成|替换为|写成)"#).unwrap()
        });
        for captures in FROM.captures_iter(&self.suggestion) {
            let from = captures.iter().skip(1).flatten().next().unwrap().as_str().trim();
            if from.is_empty() || !quote.contains(from) || quote.find(from) != quote.rfind(from) {
                return Err("建议要替换的文字未唯一定位在所引用的原文中，请人工核对".into());
            }
        }
        // Old sidecars are checked again at selection. An explicit no-op
        // does not authorize a patch, even when it also mentions an option.
        if self.suggestion.split(['。', '；', '，', ';', ',', '\n'])
            .any(|part| matches!(part.trim(), "无需修改" | "无需改动" | "不需要修改"))
        {
            return Err("审阅已明确无需修改，保留意见供人工核对".into());
        }
        if !self.evidence_ids.is_empty() {
            if self
                .evidence_ids
                .iter()
                .any(|id| id.contains(',') || id.trim() != id)
            {
                return Err("建议的证据编号格式无效".into());
            }
            article_findings::catalog::bind(payload, key, &self.evidence_ids.join(","))
                .ok_or("建议证据重复、过期或超出目标范围")?;
        }
        Ok(())
    }
}

fn saved_note(row: &Value) -> Option<Note> {
    let text = row["suggestion"].as_str().filter(|s| s.len() <= 2048)?;
    match row.get("proposal") {
        None => Some(Note::Legacy(text.to_owned())),
        Some(raw) => {
            let p: Proposal = serde_json::from_value(raw.clone()).ok()?;
            (p.render() == text).then_some(Note::Scoped(p))
        }
    }
}

// A polish operation can only replace one existing text field. The
// review schema intersects this set with the current editable inventory.
pub(in crate::code2book) fn supports_target(key: &str) -> bool {
    matches!(key, "introduction" | "explanation" | "recap" | "example_input" | "example_result" | "example_reason" | "self_check" | "answer")
        || key.starts_with("notes.")
        || key.starts_with("terms.")
}

fn entry(
    reference: &str,
    base: &str,
    draft: &Draft,
    note: Note,
    payload: &Value,
) -> Result<Entry, String> {
    let (suggestion, proposal) = match note {
        Note::Scoped(p) => (p.render(), Some(p)),
        Note::Legacy(s) => (s, None),
    };
    // Only old receipts need to recover a key from the display text.
    let key = match &proposal {
        Some(p) => p.target.as_str(),
        None => {
            let key = suggestion
                .split_once(['：', ':'])
                .filter(|(_, body)| !body.trim().is_empty())
                .map_or("", |(key, _)| key.trim());
            key.strip_prefix("字段名 ")
                .unwrap_or(key)
                .trim_start_matches(' ')
        }
    };
    let target = (supports_target(key)
        && key.strip_prefix("terms.").is_none_or(|name| draft.terms.contains_key(name))
        && key.strip_prefix("notes.").is_none_or(|row| {
            row.parse::<usize>().is_ok_and(|n| row == n.to_string() && draft.notes.contains_key(&n))
        }))
        .then(|| key.to_owned());
    let binding = match (target.as_deref(), &proposal) {
        (Some(key), Some(p)) => p
            .validate(draft, key, &suggestion, payload)
            .and_then(|_| article_findings::catalog::advisory_binding(payload, key, &suggestion)),
        (Some(key), None) => article_findings::catalog::advisory_binding(payload, key, &suggestion),
        (None, Some(p)) if key == "terms" && draft.terms.contains_key(p.quote.trim()) => {
            Err("该词条已存在，建议没有定位到具体释义，需人工核对".into())
        }
        (None, _) => Ok(None),
    };
    // Recheck before granting a command and again when resolving a saved ID.
    // A valid source handle alone does not establish the proposed claim.
    let binding = binding.and_then(|anchor| {
        if let Some(key) = target.as_deref() {
            let advice = proposal.as_ref().map(|p| p.suggestion.as_str())
                .or_else(|| suggestion.split_once(['：', ':']).map(|(_, text)| text.trim()))
                .unwrap_or_default();
            let m = Material::deserialize(payload).map_err(|_| "无法验证建议的源码材料".to_owned())?;
            if let Some(reason) = article_findings::evidence::advice_conflict(&m, &json!(draft), key, advice) {
                return Err(reason);
            }
        }
        Ok(anchor)
    });
    // Preserve IDs for suggestions without handles. A scoped suggestion
    // incorporates the full evidence digest, not only its displayed prefix.
    let identity = match &binding {
        Ok(Some(anchor)) => compact(&(reference, base, &target, &suggestion, anchor))?,
        _ => compact(&(reference, base, &target, &suggestion))?,
    };
    let identity = match &proposal {
        Some(p) => compact(&(identity, p))?,
        None => identity,
    };
    let id = publication::sha256(identity.as_bytes())[..24].to_owned();
    Ok(Entry {
        proposal,
        id,
        target: target.filter(|_| binding.is_ok()),
        manual_reason: binding.err(),
        suggestion,
    })
}

// A repair may be initiated by revalidation instead of --polish. The
// previous receipt must already be verified. Only transfer suggestions
// when the actual delta is exactly the failing set, with no sibling edits.
pub(super) fn repaired_fields(before: &Draft, after: &Draft, m: &Material) -> Option<Vec<String>> {
    let fields = article_contract::check_submission(before, m)
        .err()?
        .into_fields();
    let keys = fields.iter().map(String::as_str).collect::<Vec<_>>();
    check_changes(before, after, &keys).ok()?;
    Some(fields)
}

// A local PASS closes the edited span. Another optional style edit may
// target an untouched passage, but reopening accepted prose needs manual
// review. Blocking findings are handled separately before publication.
fn reopens_change(entry: &Entry, key: &str, before: &Value, current: &Value) -> bool {
    let (Some(proposal), Some(old), Some(new)) = (
        entry.proposal.as_ref(),
        article_repair::field(before, key).as_str(),
        article_repair::field(current, key).as_str(),
    ) else {
        return true;
    };
    let quote = proposal.quote.as_str();
    // validate() already establishes a unique, literal occurrence in new.
    // A formerly ambiguous quote cannot identify an unchanged passage.
    !old.contains(quote)
        || old.find(quote) != old.rfind(quote)
        || article_findings::quotes(&proposal.suggestion)
            .any(|text| old.contains(text) && !new.contains(text))
}

// Called under the publication lock after the article is committed. A
// missing sidecar cannot invalidate a published page or approve a revision.
pub(super) fn save(
    cwd: &Path,
    reference: &str,
    draft: &Draft,
    vars: &HashMap<String, String>,
    previous: Option<(&str, &Draft, &[String])>,
) -> Result<String, String> {
    let (book, chapter, article) = article_ref(reference)?;
    let path = path(reference)?;
    let payload: Value = decode(vars.get("material").ok_or("缺少审阅材料")?)?;
    let mut suggestions = notes(vars.get("article_review").ok_or("缺少审阅记录")?);
    // A local review only saw the changed field. Carry forward verified
    // siblings, never a global suggestion or an old authorization token.
    if let Some((old_base, _, changed)) = previous {
        if let Some(saved) = publication::read_regular(cwd, &path)?
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter(|v| v["base"] == old_base && v["article"] == reference)
        {
            for row in saved["entries"].as_array().into_iter().flatten().take(16) {
                let Some(key) = row["target"]
                    .as_str()
                    .filter(|s| !changed.iter().any(|field| field == *s))
                else {
                    continue;
                };
                let Some(note) = saved_note(row) else {
                    continue;
                };
                let prior = entry(reference, old_base, draft, note.clone(), &payload)?;
                if prior.target.as_deref() == Some(key) && row["id"] == prior.id {
                    suggestions.push(note);
                }
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    suggestions.retain(|s| seen.insert(s.clone()));
    suggestions.truncate(16);
    if suggestions.is_empty() && !cwd.join(&path).exists() {
        return Ok(String::new());
    }
    let base = publication::article_base(cwd, book, chapter, article)?;
    let mut entries = suggestions
        .into_iter()
        .map(|s| entry(reference, &base, draft, s, &payload))
        .collect::<Result<Vec<_>, _>>()?;
    // A literal field label can still name an engine-owned block. Give the
    // user a manual note, not a command that the patch writer cannot run.
    let source = vars
        .get("material")
        .and_then(|raw| decode::<Material>(raw).ok());
    let current = json!(draft);
    let prior = previous.map(|(_, before, changed)| (json!(before), changed));
    for entry in &mut entries {
        if let (Some((before, changed)), Some(key)) = (&prior, &entry.target) {
            if changed.contains(key) && reopens_change(entry, key, before, &current) {
                entry.manual_reason = Some("建议涉及刚通过复审的改动，已保留当前版本，请人工核对".into());
                entry.target = None;
                continue;
            }
        }
        if let (Some(m), Some(key)) = (&source, &entry.target) {
            let before = article_repair::field(&current, key)
                .as_str()
                .unwrap_or_default();
            if let Err(reason) = identifier_facts::check_polish_advice(m, before, &entry.suggestion)
            {
                entry.manual_reason = Some(reason);
                entry.target = None;
                continue;
            }
        }
        if let Some(key) = &entry.target {
            let scope = format!("TARGETS: {}", json!([key]));
            if article_repair::remaining_targets(&scope, vars) != Some(1) {
                entry.target = None;
            }
        }
    }
    atomic_write(
        cwd,
        &path,
        &encode(&json!({"article":reference,"base":base,"entries":entries}))?,
    )?;
    if entries.is_empty() {
        return Ok(String::new());
    }
    let count = entries.iter().filter(|e| e.target.is_some()).count();
    let mut message = format!(
        "\n{} 条可选建议已保存至 {path}，其中 {count} 条可按编号润色",
        entries.len()
    );
    if count > 0 {
        write!(message, "，命令为 /book-write --polish <id> {reference}").unwrap();
    }
    Ok(message)
}

// Reuse skips publication. Downgrade conflicting commands from older reviews
// without reauthorizing any entry or changing the sealed article.
pub(super) fn refresh_advice(cwd: &Path, reference: &str, m: &Material) -> Result<String, String> {
    let path = path(reference)?;
    let Some(raw) = publication::read_regular(cwd, &path)? else { return Ok(String::new()) };
    let mut saved: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let (book, chapter, article) = article_ref(reference)?;
    let (base, bytes) = publication::snapshot(cwd, book, chapter, article)?;
    if saved["article"] != reference || saved["base"] != base {
        return Ok(String::new());
    }
    let Some(bytes) = bytes else { return Ok(String::new()) };
    let draft: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let mut count = 0;
    for row in saved["entries"].as_array_mut().ok_or("建议列表格式无效")? {
        let Some(key) = row["target"].as_str() else { continue };
        let Some(Note::Scoped(p)) = saved_note(row) else { continue };
        if let Some(reason) = article_findings::evidence::advice_conflict(m, &draft, key, &p.suggestion) {
            row["target"] = Value::Null;
            row["manual_reason"] = json!(reason);
            count += 1;
        }
    }
    if count == 0 { return Ok(String::new()); }
    if publication::read_regular(cwd, &path)?.as_deref() != Some(raw.as_slice())
        || publication::article_base(cwd, book, chapter, article)? != base {
        return Err("建议或验收稿已变化".into());
    }
    atomic_write(cwd, &path, &encode(&saved)?)?;
    Ok(format!("\n{count} 条旧建议与源码冲突，已转人工核对"))
}

pub(super) fn selected(
    cwd: &Path,
    topic: &str,
    base: &str,
    draft: &Draft,
    payload: &Value,
) -> Result<(String, String), String> {
    let (id, reference) = selection(topic).ok_or("缺少润色编号")?;
    let raw =
        publication::read_regular(cwd, &path(reference)?)?.ok_or("当前文章没有已保存的建议")?;
    let saved: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if saved["base"] != base || saved["article"] != reference {
        return Err(publication::STALE_ARTICLE.into());
    }
    let row = saved["entries"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == id))
        .ok_or("建议编号无效或已更新")?;
    if row["target"].is_null() {
        return Err(row["manual_reason"].as_str()
            .unwrap_or("建议涉及只读内容、引用未核实或未指定单个字段，需人工核对").into());
    }
    let item = entry(
        reference,
        base,
        draft,
        saved_note(row).ok_or("建议无效")?,
        payload,
    )?;
    if let Some(reason) = item.manual_reason {
        return Err(reason);
    }
    if item.id != id || row["target"] != json!(item.target) {
        return Err("润色建议或字段已变化".into());
    }
    let key = item.target.ok_or("建议没有明确的单个字段，需人工核对")?;
    let current = json!(draft);
    let before = article_repair::field(&current, &key)
        .as_str()
        .ok_or("原文已变化")?;
    let m = Material::deserialize(payload).map_err(|e| e.to_string())?;
    if let Some(reason) = article_contract::ArticleContract::example_conflict(&m, &current, std::slice::from_ref(&key)) {
        return Err(reason);
    }
    if article_repair::generated_target(&key, &m, &current) {
        return Err("该字段由源码生成，不能润色".into());
    }
    identifier_facts::check_polish_advice(&m, before, &item.suggestion)?;
    Ok((key, item.suggestion))
}

pub(crate) fn prepare(
    cwd: &Path,
    topic: &str,
    vars: &HashMap<String, String>,
    retry: Option<article_repair::Repair>,
) -> Result<(article_repair::Repair, String), String> {
    let material = vars.get("material").ok_or("润色缺少材料")?;
    let receipt =
        article_batches::prior_receipt(cwd, topic, material)?.ok_or("润色需要已验收的原稿")?;
    let draft: Draft = serde_json::from_value(receipt).map_err(|e| e.to_string())?;
    let payload: Value = decode(material)?;
    let root = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    let (key, suggestion) = selected(
        &root,
        topic,
        payload["_article_base"].as_str().ok_or("缺少验收稿版本")?,
        &draft,
        &payload,
    )?;
    let mut repair = if let Some(repair) = retry {
        repair
    } else {
        let mut vars = vars.clone();
        vars.insert("article_draft".into(), compact(&draft)?);
        let scope = format!(
            "TARGETS: {}\n润色编号 {}",
            json!([key]),
            selection(topic).ok_or("缺少润色编号")?.0
        );
        article_repair::Repair::prepare(&vars, &scope)?.ok_or("无法定位待润色字段")?
    };
    repair.anchor_polish(&draft, &key, &suggestion)?;
    Ok((
        repair,
        format!("用户选定的可选润色建议，仅供核对：{}", json!(suggestion)),
    ))
}

// A structured glossary suggestion addresses a literal substring. Keep
// its surroundings from the verified publication through retries and replay.
pub(super) struct TermEdit {
    original: String,
    prefix: String,
    suffix: String,
    inline: bool,
}

impl TermEdit {
    pub(super) fn locate(original: &Draft, key: &str, suggestion: &str) -> Result<Option<Self>, String> {
        let Some(term) = key.strip_prefix("terms.") else { return Ok(None) };
        let Some(body) = suggestion.strip_prefix(key).and_then(|s| s.strip_prefix("：原文「")) else {
            return Ok(None);
        };
        let (quote, _) = body.split_once('」').ok_or("词条引用缺少结束标记")?;
        let text = original.terms.get(term).ok_or("找不到原词条")?;
        if quote.is_empty() || text.find(quote) != text.rfind(quote) {
            return Err("词条引用没有唯一位置".into());
        }
        let (prefix, suffix) = text.split_once(quote).ok_or("词条引用已失效")?;
        let inline = (!prefix.is_empty() || !suffix.is_empty())
            && !quote.contains(['；', ';', '。', '！', '？']);
        Ok(Some(Self { original: quote.into(), prefix: prefix.into(), suffix: suffix.into(), inline }))
    }

    pub(super) fn fragment<'a>(&self, text: &'a str) -> Option<&'a str> {
        text.strip_prefix(&self.prefix)?.strip_suffix(&self.suffix)
    }

    pub(super) fn instruction(&self) -> &'static str {
        if self.inline {
            "只提交选中短语的替换字符串，不另起分句，不附加句末标点。前后文由引擎保留。"
        } else {
            "本次词条润色只提交待修片段的替换字符串，前后文由引擎保留，不能删除或改名。"
        }
    }

    pub(super) fn apply(&self, value: &Value) -> Result<String, String> {
        let text = value.as_str().ok_or("词条润色只接受替换文本")?;
        if self.inline && text.contains(['；', ';', '。', '！', '？']) {
            return Err(self.instruction().into());
        }
        if text.trim().is_empty()
            || (self.prefix.chars().count() >= 4 && text.starts_with(&self.prefix))
            || (self.suffix.chars().count() >= 4 && text.ends_with(&self.suffix))
        {
            return Err("只提交选中片段的新文本，不要重复词条前后文".into());
        }
        self.check_context(text)?;
        Ok(format!("{}{text}{}", self.prefix, self.suffix))
    }
}

// Reconstruct the scope at check and publish, including after a retry
// or checkpoint resume where the original patch object may be gone.
pub(super) fn check_selected(
    m: &Material,
    before: &Draft,
    after: &Draft,
    key: &str,
    suggestion: &str,
) -> Result<(), String> {
    check_change(before, after, key)?;
    if let Some(edit) = TermEdit::locate(before, key, suggestion)? {
        let current = json!(after);
        let text = article_repair::field(&current, key).as_str().ok_or("词条缺失")?;
        let value = edit.fragment(text).ok_or("润色超出选定词条片段，已保留原稿")?;
        edit.apply(&json!(value))?;
    }
    let facts = |draft: &Draft| {
        let snapshot = json!(draft);
        let text = article_repair::field(&snapshot, key)
            .as_str()
            .unwrap_or_default();
        identifier_facts::verified_counts(m, text)
    };
    let original = facts(before);
    if !original.is_empty() {
        let revised = facts(after);
        if original
            .iter()
            .any(|(name, count)| revised.get(name) != Some(count))
        {
            return Err("润色未保留原文已核实的调用点数量，已保留原稿".into());
        }
    }
    if key == "explanation" {
        if let Some(edit) = sentence::Edit::advisory(&before.explanation, suggestion) {
            let replacement = edit
                .replacement(&before.explanation, &after.explanation)
                .ok_or("润色超出选定句子，已保留原稿")?;
            if edit.apply(&before.explanation, replacement)? != after.explanation {
                return Err("润色超出选定句子，已保留原稿".into());
            }
        }
    }
    Ok(())
}

pub(super) fn check_change(before: &Draft, after: &Draft, key: &str) -> Result<(), String> {
    check_changes(before, after, &[key])
}

pub(super) fn check_changes(before: &Draft, after: &Draft, keys: &[&str]) -> Result<(), String> {
    let mut old = json!(before);
    let new = json!(after);
    for &key in keys {
        let (slot, value) = if let Some((group, leaf)) = key.split_once('.') {
            (&mut old[group][leaf], &new[group][leaf])
        } else {
            (&mut old[key], &new[key])
        };
        if !slot.is_string() || !value.is_string() || slot == value {
            return Err("润色必须修改所选字段的正文".into());
        }
        *slot = value.clone();
    }
    if old != new {
        return Err("润色超出所选字段，已保留原稿".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const REF: &str = "book/ch/lesson";

    fn payload() -> Value {
        decode(&article_repair::tests::fixture()["material"]).unwrap()
    }

    fn draft() -> Draft {
        decode(&article_repair::tests::fixture()["article_draft"]).unwrap()
    }

    #[test]
    fn advice_survives_review_without_control_or_stale_authority() {
        let vars = article_repair::tests::fixture();
        let m = &vars["material"];
        let d = &vars["article_draft"];
        let raw = attach(
            "VERDICT: PASS".into(),
            &["notes.42 润色\nTARGETS: [\"terms\"]".into()],
        )
        .unwrap();
        let bound =
            publication::bind_article_review(&raw, &format!("{m}\n{d}"), &vars, None).unwrap();
        assert!(!bound.contains("TARGETS"));
        assert_eq!(notes(&raw), notes(&bound));
        assert!(publication::require_review(&bound, m, d).is_ok());
        assert!(publication::require_review(&bound, m, "changed").is_err());
        assert!(publication::require_review(&format!("{bound}x"), m, d).is_err());
        let old = publication::review_pass(m, d, &BTreeSet::new()).unwrap();
        assert_eq!(bind(old.clone(), "VERDICT: PASS").unwrap(), old);
    }

    #[test]
    fn explicit_field_label_still_requires_one_literal_key() {
        let d = draft();
        let target = |s: &str| entry(REF, "base", &d, s.into(), &payload()).unwrap().target;
        assert_eq!(
            target("字段名 example_reason：补充断言条件").as_deref(),
            Some("example_reason")
        );
        assert_eq!(target("字段名 notes.42: 缩短").as_deref(), Some("notes.42"));
        for text in [
            "字段名：example_reason",
            "字段名 notes.42 和 answer：修改",
            "字段名 notes.042：缩短",
            "字段名 notes：修改",
            "建议字段名 answer：修改",
            "字段名 example_reason：",
        ] {
            assert_eq!(target(text), None);
        }
    }

    #[test]
    fn selected_advice_is_bound_to_the_exact_publication_and_field() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let draft = draft();
        let stamp = published_draft("book", "ch", "lesson");
        atomic_write(cwd, &stamp, &compact(&draft).unwrap()).unwrap();
        let pass = attach(
            "VERDICT: PASS".into(),
            &["notes.42：可简化".into(), "可精简全文".into()],
        )
        .unwrap();
        let mut vars = article_repair::tests::fixture();
        vars.insert("article_review".into(), pass);
        save(cwd, REF, &draft, &vars, None).unwrap();
        let name = path(REF).unwrap();
        let mut saved: Value = decode(&std::fs::read_to_string(cwd.join(&name)).unwrap()).unwrap();
        let base = publication::article_base(cwd, "book", "ch", "lesson").unwrap();
        let topic = format!(
            "--polish {} {REF}",
            saved["entries"][0]["id"].as_str().unwrap()
        );
        assert_eq!(article_ref(&topic).unwrap(), ("book", "ch", "lesson"));
        assert_eq!(
            selected(cwd, &topic, &base, &draft, &payload()).unwrap().0,
            "notes.42"
        );
        assert!(saved["entries"][1]["target"].is_null());
        assert!(selected(cwd, &topic, "another", &draft, &payload()).is_err());
        saved["entries"][0]["target"] = json!("explanation");
        atomic_write(cwd, &name, &compact(&saved).unwrap()).unwrap();
        assert!(selected(cwd, &topic, &base, &draft, &payload()).is_err());
        vars.insert("article_review".into(), "VERDICT: PASS".into());
        save(cwd, REF, &draft, &vars, None).unwrap();
        assert!(selected(cwd, &topic, &base, &draft, &payload()).is_err());
        assert_eq!(
            std::fs::read_to_string(cwd.join(stamp)).unwrap(),
            compact(&draft).unwrap()
        );
    }

    #[test]
    fn scoped_polish_and_rejection_share_argument_evidence_even_on_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut d = draft();
        let mut m = payload();
        m["code"] = json!(["return dispatch(length, &on_error);"]);
        m["branch_prediction"] = json!({
            "condition":"发送一条消息", "call_line":42, "callee":"dispatch",
            "argument":"length", "callback":"on_error"
        });
        d.terms.insert("重试".into(), "只有配置允许时才重试".into());
        let target = "terms.重试";
        let view = article_findings::catalog::review_view(&m, Some(&[target]));
        let code = view["common"].as_object().unwrap().keys().next().unwrap();
        let note = |text: &str| Note::Scoped(Proposal {
            target: target.into(), quote:"只有配置允许时才重试".into(),
            evidence_ids:vec![code.clone()], suggestion:text.into(),
        });
        let invalid = "改为“最外层入口传入 retry 标志为真时才重试”，请核对源码。";
        let valid = "改为“入口传入 length 参数”，原文没有说明。";
        let notes = [note(invalid), note(valid)];
        vars.insert("material".into(), compact(&m).unwrap());
        vars.insert("article_draft".into(), compact(&d).unwrap());
        vars.insert("article_review".into(), attach_notes("VERDICT: PASS".into(), &notes).unwrap());
        save(dir.path(), REF, &d, &vars, None).unwrap();
        let file = path(REF).unwrap();
        let mut saved: Value = decode(&std::fs::read_to_string(dir.path().join(&file)).unwrap()).unwrap();
        let bad = &saved["entries"][0];
        assert!(bad["target"].is_null());
        assert!(bad["manual_reason"].as_str().unwrap().contains("retry"));
        assert_eq!(saved["entries"][1]["target"], target);
        let feedback = format!("VERDICT: REJECT\nTARGETS: [\"{target}\"]\n{target}：[FACT]「只有配置允许时才重试」「dispatch」影响：错误。建议{invalid}");
        let material = Material::deserialize(&m).unwrap();
        assert!(article_findings::evidence::repair_conflict(&material, &json!(d), &feedback).is_some());
        // A pre-upgrade sidecar may still list the suggestion as executable.
        let topic = format!("--polish {} {REF}", bad["id"].as_str().unwrap());
        saved["entries"][0]["target"] = json!(target);
        saved["entries"][0].as_object_mut().unwrap().remove("manual_reason");
        atomic_write(dir.path(), &file, &compact(&saved).unwrap()).unwrap();
        assert!(selected(dir.path(), &topic, "absent", &d, &m).unwrap_err().contains("retry"));
        for ok in ["入口传入 on_error 回调。", "入口传入 retry 标志吗？", "下游入口传入 retry 标志。", "入口没有传入 retry 标志。"] {
            assert!(article_contract::claims::forwarded_argument(&material, ok).is_none());
        }
    }

    #[test]
    fn replacement_source_must_belong_to_the_quoted_span() {
        let mut d = draft();
        d.terms.insert("通知".into(), "发送事件通知。启动后开启。".into());
        let check = |advice: &str| {
            let note = Note::Scoped(Proposal {
                target: "terms.通知".into(),
                quote: "发送事件通知".into(),
                evidence_ids: vec![],
                suggestion: advice.into(),
            });
            entry(REF, "base", &d, note, &payload()).unwrap().target.is_some()
        };
        assert!(check("可将“事件通知”改为“事件提醒”。"));
        assert!(!check("可将“启动后开启”改为“默认开启”。"));
        assert!(!check("把“发送”改成“投递”，再把“开启”改成“打开”。"));
        assert!(check("改为“通知接收方”。"));
    }

    #[test]
    fn structured_advice_requires_live_evidence_and_one_original_sentence() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut draft = draft();
        draft.explanation = "先看输入。读取数据时出现重复文字。最后核对结果。".into();
        vars.insert("article_draft".into(), compact(&draft).unwrap());
        let payload = payload();
        let view = article_findings::catalog::review_view(&payload, Some(&["explanation"]));
        let code = view["common"].as_object().unwrap().keys().next().unwrap();
        let good = json!({"target":"explanation","quote":"出现重复文字","evidence_ids":[code],"suggestion":"精简重复表达"});
        let mut rows = vec![good.clone(), json!("explanation：改写全文")];
        for (key, value) in [
            ("quote", json!("已经消失的片段")),
            ("quote", json!("先看输入。读取数据")),
            ("evidence_ids", json!([code, code])),
            ("evidence_ids", json!(["@0000000000"])),
            ("target", json!("answer")),
            ("suggestion", json!("同时改掉「最后核对结果」")),
        ] {
            let mut item = good.clone();
            item[key] = value;
            rows.push(item);
        }
        let raw = json!({"summary":"核对条件","findings":[],"advisories":rows});
        let pass =
            article_findings::structured::decode_bound_review(&raw.to_string(), &payload).unwrap();
        let bound = bind("VERDICT: PASS".into(), &pass).unwrap();
        vars.insert("article_review".into(), bound);
        save(dir.path(), REF, &draft, &vars, None).unwrap();
        let path = path(REF).unwrap();
        let mut saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(&path)).unwrap()).unwrap();
        let entries = saved["entries"].as_array().unwrap();
        assert_eq!(entries.len(), rows.len());
        assert_eq!(entries[0]["proposal"], good);
        assert_eq!(entries[0]["target"], "explanation");
        assert!(entries[1..].iter().all(|row| row["target"].is_null()));
        let topic = format!("--polish {} {REF}", entries[0]["id"].as_str().unwrap());
        let pick = || selected(dir.path(), &topic, "absent", &draft, &payload);
        assert!(pick().is_ok());
        saved["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove("proposal");
        atomic_write(dir.path(), &path, &compact(&saved).unwrap()).unwrap();
        assert!(pick().is_err());
    }

    #[test]
    fn advice_requires_every_cited_fact_to_match_the_current_field_and_revision() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut payload: Value = decode(&vars["material"]).unwrap();
        payload["primary_request"] = json!({"size":64});
        payload["article_contract"]["evidence"]["explanation"] = json!(["primary_request"]);
        vars.insert("material".into(), payload.to_string());
        let view = article_findings::catalog::review_view(&payload, Some(&["explanation"]));
        let code = view["common"].as_object().unwrap().keys().next().unwrap();
        let scoped = view["by_target"]["explanation"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap();
        let pass = attach(
            "VERDICT: PASS".into(),
            &[
                format!("explanation：核对 {scoped} 和 {code}，再说明 {scoped}。"),
                format!("answer：核对 {code} 和 {scoped}。"),
                format!("recap：引用 {code} 和 @0000000000。"),
            ],
        )
        .unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &draft(), &vars, None).unwrap();
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        let rows = saved["entries"].as_array().unwrap();
        assert_eq!(rows[0]["target"], "explanation");
        for row in &rows[1..] {
            assert!(row["target"].is_null());
            assert!(row["manual_reason"].is_string());
        }
        let topic = format!("--polish {} {REF}", rows[0]["id"].as_str().unwrap());
        let pick = |m| selected(dir.path(), &topic, "absent", &draft(), m);
        assert!(pick(&payload).is_ok());
        let mut stale = payload.clone();
        stale["revision"] = json!("next");
        assert!(pick(&stale).is_err());
        let mut restricted = payload.clone();
        restricted["article_contract"]["evidence"]["explanation"] = json!([]);
        assert!(pick(&restricted).is_err());
    }

    #[test]
    fn unsupported_inline_call_location_keeps_advice_manual() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let good = "explanation：第 43 行 `free(x)` 可以解释得更清楚。";
        let bad = "recap：第 43 行 `free(x)`、第 42-43 行（`flag` 下）的 `cleanup(check(x))`。";
        let wrong_line = "answer：第 42 行 `free(x)`。";
        let pass = attach(
            "VERDICT: PASS".into(),
            &[
                good.into(),
                bad.into(),
                wrong_line.into(),
                "recap：第 43 行 `free(y)`。".into(),
                "answer：第 44-46 行（条件分支）的 `free(x)`。".into(),
            ],
        )
        .unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &draft(), &vars, None).unwrap();
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        let rows = saved["entries"].as_array().unwrap();
        assert_eq!(rows[0]["target"], "explanation");
        assert!(rows[0].get("manual_reason").is_none());
        for row in &rows[1..] {
            assert!(row["target"].is_null());
            assert!(row["manual_reason"].as_str().unwrap().contains("人工核对"));
            let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
            assert!(selected(dir.path(), &topic, "absent", &draft(), &payload()).is_err());
        }
    }

    #[test]
    fn dictionary_advice_cannot_add_an_existing_term() {
        let note = Note::Scoped(Proposal {
            target: "terms".into(),
            quote: "指针".into(),
            evidence_ids: vec![],
            suggestion: "补充定义".into(),
        });
        let item = entry(REF, "base", &draft(), note, &payload()).unwrap();
        assert!(item.target.is_none());
        assert!(item.manual_reason.unwrap().contains("已存在"));
    }

    #[test]
    fn authored_example_fields_can_be_selected_independently() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let d = draft();
        let pass = attach("VERDICT: PASS".into(), &[
            "example_input：说明输入条件".into(), "example_result：说明观察结果".into()
        ]).unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &d, &vars, None).unwrap();
        let saved: Value = decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        for (i,key) in ["example_input","example_result"].iter().enumerate() {
            let row = &saved["entries"][i];
            let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
            assert_eq!(selected(dir.path(), &topic, "absent", &d, &payload()).unwrap().0, *key);
            let mut other = d.clone();
            other.example_input.push_str("输入");
            other.example_result.push_str("结果");
            assert!(check_change(&d, &other, key).is_err());
        }
    }

    #[test]
    fn saved_example_advice_cannot_override_a_verified_experiment() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let d = draft();
        let pass = attach("VERDICT: PASS".into(), &[
            "example_input：说明输入条件".into(), "example_result：说明观察结果".into()
        ]).unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &d, &vars, None).unwrap();
        let saved: Value = decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        let mut m = payload();
        m["experiment"] = json!({"article":REF, "revision":"abc", "probe_sha256":"a".repeat(64),
            "input":d.example_input, "result":d.example_result});
        for row in saved["entries"].as_array().unwrap() {
            let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
            assert!(selected(dir.path(), &topic, "absent", &d, &m).unwrap_err().contains("experiment."));
        }
        vars.insert("material".into(), m.to_string());
        assert!(!save(dir.path(), REF, &d, &vars, None).unwrap().contains("--polish"));
    }

    #[test]
    fn generated_note_advice_is_visible_but_not_actionable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut vars, _, _) = article_findings::evidence::tests::generated_note_fixture();
        let draft: Draft = decode(&vars["article_draft"]).unwrap();
        let pass = attach("VERDICT: PASS".into(), &["notes.2：补充解释".into()]).unwrap();
        vars.insert("article_review".into(), pass);
        let status = save(dir.path(), REF, &draft, &vars, None).unwrap();
        assert!(!status.contains("--polish"));
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        let row = &saved["entries"][0];
        assert_eq!(row["suggestion"], "notes.2：补充解释");
        assert!(row["target"].is_null());
        let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
        assert!(selected(dir.path(), &topic, "absent", &draft, &payload()).is_err());
    }

    #[test]
    fn polish_cannot_erase_or_reverse_an_accepted_call_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut vars = article_repair::tests::fixture();
        let mut raw = payload();
        raw["code"] = json!(["inspect(a);", "inspect(b);"]);
        let m = Material::deserialize(&raw).unwrap();
        vars.insert("material".into(), raw.to_string());
        let mut before = draft();
        before.explanation = "两处 inspect 在调试时检查输入。".into();
        vars.insert("article_draft".into(), compact(&before).unwrap());
        let bad = "explanation：改为「三处检查在调试时执行」。";
        let good = "explanation：改为「本段共有 2 处 inspect 调用」。";
        let pass = attach("VERDICT: PASS".into(), &[bad.into(), good.into()]).unwrap();
        vars.insert("article_review".into(), pass);
        save(dir.path(), REF, &before, &vars, None).unwrap();
        let saved: Value =
            decode(&std::fs::read_to_string(dir.path().join(path(REF).unwrap())).unwrap()).unwrap();
        assert!(saved["entries"][0]["target"].is_null());
        assert_eq!(saved["entries"][1]["target"], "explanation");
        let mut after = before.clone();
        after.explanation = "本段共有 2 处 inspect 调用。".into();
        assert!(check_selected(&m, &before, &after, "explanation", good).is_ok());
        for changed in [
            "三处检查在调试时执行。",
            "两处 other 在调试时检查。",
            "调试时执行检查。",
        ] {
            after.explanation = changed.into();
            assert!(check_selected(&m, &before, &after, "explanation", good).is_err());
        }
    }

    #[test]
    fn glossary_polish_assembles_only_the_quoted_fragment_and_checks_rework() {
        let mut original = draft();
        let key = "terms.send.mode";
        let advice = "terms.send.mode：原文「使用上面的队列」 说明队列用途";
        let text = "入口处使用上面的队列，失败时返回错误。";
        original.terms.insert("send.mode".into(), text.into());
        let prepare = |d: &Draft| {
            let mut vars = article_repair::tests::fixture();
            vars.insert("article_draft".into(), compact(d).unwrap());
            let mut repair = article_repair::Repair::prepare(
                &vars, &format!("TARGETS: {}", json!([key])),
            ).unwrap().unwrap();
            repair.anchor_polish(&original, key, advice)?;
            Ok::<_, String>(repair)
        };
        let repair = prepare(&original).unwrap();
        let patch = |value: Value| json!({
            "base":repair.binding().base,"changes":[{"target":key,"value":value}]
        }).to_string();
        let mut after: Draft = decode(&repair.apply(&patch(json!("使用消息队列"))).unwrap()).unwrap();
        assert_eq!(after.terms["send.mode"], "入口处使用消息队列，失败时返回错误。");
        let m = Material::deserialize(&payload()).unwrap();
        assert!(check_selected(&m, &original, &after, key, advice).is_ok());
        assert!(prepare(&after).is_ok());
        for v in [
            Value::Null, json!(""), json!(text), json!("使用消息队列；遇到失败返回错误"),
            json!("使用消息队列。"), json!({"name":"改名","meaning":"更换名称"}),
        ] {
            assert!(repair.apply(&patch(v)).is_err());
        }
        after.terms.insert("send.mode".into(), "改了开头使用消息队列，失败时返回错误。".into());
        assert!(prepare(&after).is_err());
        assert!(check_selected(&m, &original, &after, key, advice).is_err());
    }

    #[test]
    fn rework_reanchors_the_rewritten_sentence_without_widening_the_patch() {
        let mut original = draft();
        original.explanation = "先看输入。读取数据时出现重复文字。最后核对结果。".into();
        let advice = "explanation：建议改掉「重复文字」。";
        let prepare = |text: &str, key: &str| {
            let mut vars = article_repair::tests::fixture();
            let mut current = original.clone();
            current.explanation = text.into();
            vars.insert("article_draft".into(), compact(&current).unwrap());
            let mut repair =
                article_repair::Repair::prepare(&vars, &format!("TARGETS: {}", json!([key])))
                    .unwrap()
                    .unwrap();
            repair.anchor_polish(&original, "explanation", advice)?;
            Ok::<_, String>(repair)
        };
        let current = "先看输入。改成新句。最后核对结果。";
        let repair = prepare(current, "explanation").unwrap();
        let patch = |value| {
            json!({"base":repair.binding().base, "changes":[{"target":"explanation","value":value}]}).to_string()
        };
        let next: Draft = decode(&repair.apply(&patch("进一步说明读取条件。")).unwrap()).unwrap();
        assert_eq!(
            next.explanation,
            "先看输入。进一步说明读取条件。最后核对结果。"
        );
        assert!(repair.apply(&patch("全文重写。改动其他句。")).is_err());
        assert!(prepare(&next.explanation, "explanation").is_ok());
        assert!(prepare("改了输入。改成新句。最后核对结果。", "explanation").is_err());
        assert!(prepare(current, "recap").is_err());
    }

    #[test]
    fn quoted_polish_is_bound_to_one_sentence_at_write_and_publish() {
        let m = Material::deserialize(&payload()).unwrap();
        let mut before = draft();
        before.explanation = "先看输入。读取数据时出现重复文字。最后核对结果。".into();
        let advice = r#"explanation：建议把 "重复文字" 改成 "其他措辞"。"#;
        let mut vars = article_repair::tests::fixture();
        vars.insert("article_draft".into(), compact(&before).unwrap());
        let mut patch = article_repair::Repair::prepare(&vars, r#"TARGETS: ["explanation"]"#)
            .unwrap()
            .unwrap();
        patch.anchor_polish(&before, "explanation", advice).unwrap();
        assert!(patch.prompt(&vars["material"]).contains("sentence_context"));
        let mut after = draft();
        after.explanation = "先看输入。读取数据时出现其他措辞。最后核对结果。".into();
        assert!(check_selected(&m, &before, &after, "explanation", advice).is_ok());
        after.explanation = "修改输入。读取数据时出现其他措辞。最后核对结果。".into();
        assert!(check_selected(&m, &before, &after, "explanation", advice).is_err());
        after.explanation = "先看输入。改成两句。再添一句。最后核对结果。".into();
        assert!(check_selected(&m, &before, &after, "explanation", advice).is_err());
        for ambiguous in [
            "“先看输入”和「最后核对结果」",
            "“先看输入。读取数据”",
            "“不存在的字”",
        ] {
            assert!(sentence::Edit::advisory(&before.explanation, ambiguous).is_none());
        }
        assert!(sentence::Edit::advisory("重复文字。重复文字。", advice).is_none());
    }

    #[test]
    fn auto_repair_requires_the_exact_rejected_delta_before_reissuing_advice() {
        let m: Material = decode(&article_repair::tests::fixture()["material"]).unwrap();
        let mut old = draft();
        let mut new = draft();
        assert!(repaired_fields(&old, &new, &m).is_none());
        old.explanation = "本段共有三处 free 调用。".into();
        new.explanation = "本段只有一处 free 调用。".into();
        assert_eq!(repaired_fields(&old, &new, &m).unwrap(), ["explanation"]);
        new.answer = "额外修改。".into();
        assert!(repaired_fields(&old, &new, &m).is_none());
        old.answer = "主引文中 free 的直接调用共三处。".into();
        assert_eq!(
            repaired_fields(&old, &new, &m).unwrap(),
            ["answer", "explanation"]
        );
    }

    #[test]
    fn local_pass_keeps_reversals_manual_but_allows_an_untouched_passage() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut vars = article_repair::tests::fixture();
        let mut before = draft();
        before.terms.insert("发送".into(), "这里发送上面的数据。请核对返回值。".into());
        let mut after = before.clone();
        after.terms.insert("发送".into(), "这里发送指定数据。请核对返回值。".into());
        let key = "terms.发送";
        let note = |quote: &str, suggestion: &str| Note::Scoped(Proposal {
            target: key.into(),
            quote: quote.into(),
            evidence_ids: vec![],
            suggestion: suggestion.into(),
        });
        let notes = [
            note("发送指定数据", "可以换个说法。"),
            note("这里发送", "建议恢复“上面的数据”。"),
            note("请核对返回值", "建议简化这句。"),
            note("请核对返回值", "现文正确，无需修改。也可以换个说法。"),
        ];
        vars.insert("article_draft".into(), compact(&after).unwrap());
        vars.insert("article_review".into(), attach_notes("VERDICT: PASS".into(), &notes).unwrap());
        atomic_write(cwd, &published_draft("book", "ch", "lesson"), &compact(&after).unwrap()).unwrap();
        save(cwd, REF, &after, &vars, Some(("old", &before, &[key.to_owned()]))).unwrap();
        let saved: Value = decode(&std::fs::read_to_string(cwd.join(path(REF).unwrap())).unwrap()).unwrap();
        let rows = saved["entries"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        for (i, row) in rows.iter().enumerate() {
            let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
            let pick = selected(cwd, &topic, saved["base"].as_str().unwrap(), &after, &payload());
            assert_eq!(pick.is_ok(), i == 2, "{row}");
            assert_eq!(row["target"].is_string(), i == 2);
        }
        for row in &rows[..2] {
            assert!(row["manual_reason"].as_str().unwrap().contains("复审"));
        }
        assert!(rows[3]["manual_reason"].as_str().unwrap().contains("无需修改"));
    }

    #[test]
    fn local_review_reissues_only_unchanged_verified_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut article = draft();
        let stamp = published_draft("book", "ch", "lesson");
        let mut vars = article_repair::tests::fixture();
        let read = || {
            decode::<Value>(&std::fs::read_to_string(cwd.join(path(REF).unwrap())).unwrap())
                .unwrap()
        };
        atomic_write(cwd, &stamp, &compact(&article).unwrap()).unwrap();
        let pass = attach(
            "VERDICT: PASS".into(),
            &[
                "explanation：改写".into(),
                "notes.42：简化".into(),
                "全文待查".into(),
                "answer：说明".into(),
            ],
        )
        .unwrap();
        vars.insert("article_review".into(), pass);
        save(cwd, REF, &article, &vars, None).unwrap();
        let mut old = read();
        old["entries"][3]["suggestion"] = json!("answer：变更");
        atomic_write(cwd, &path(REF).unwrap(), &compact(&old).unwrap()).unwrap();
        let before = article.clone();
        article.explanation = "修改过的内容。".into();
        atomic_write(cwd, &stamp, &compact(&article).unwrap()).unwrap();
        vars.insert("article_draft".into(), compact(&article).unwrap());
        vars.insert("article_review".into(), "VERDICT: PASS".into());
        save(
            cwd,
            REF,
            &article,
            &vars,
            Some((old["base"].as_str().unwrap(), &before, &["explanation".into()])),
        )
        .unwrap();
        let new = read();
        assert_eq!(new["entries"].as_array().unwrap().len(), 1);
        let row = &new["entries"][0];
        assert_eq!(row["target"], "notes.42");
        assert_ne!(row["id"], old["entries"][1]["id"]);
        let topic = format!("--polish {} {REF}", row["id"].as_str().unwrap());
        assert!(selected(
            cwd,
            &topic,
            new["base"].as_str().unwrap(),
            &article,
            &payload()
        )
        .is_ok());
    }

    #[test]
    fn final_polish_cannot_change_siblings_or_delete_terms() {
        let before = draft();
        let mut after = draft();
        assert!(check_change(&before, &after, "notes.42").is_err());
        after.notes.insert(42, "检查分支".into());
        assert!(check_change(&before, &after, "notes.42").is_ok());
        after.recap = "修改其他字段".into();
        assert!(check_change(&before, &after, "notes.42").is_err());
        let mut after = draft();
        after.terms.clear();
        assert!(check_change(&before, &after, "terms.指针").is_err());
    }
}
