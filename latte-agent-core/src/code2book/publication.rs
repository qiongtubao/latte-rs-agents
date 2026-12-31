//! Assemble an offline edition exclusively from reviewed drafts.
use super::*;
mod assets;
mod rollback;
use ring::digest::{SHA256, digest};

// Hold the open descriptor across the entire read/modify/write sequence.
// The file is never unlinked: all CLI and Web processes lock the same inode.
fn lock_path(cwd: &Path, id: &str) -> Result<std::path::PathBuf, String> {
    if !key(id) {
        return Err("无效的大纲 ID".into());
    }
    output_target(cwd, &format!(".latte/code2book/{id}/publication.lock"))
}

pub(super) fn lock(cwd: &Path, id: &str) -> Result<std::fs::File, String> {
    let file = latte_doc_core::lock(&lock_path(cwd, id)?, latte_doc_core::DEFAULT_WAIT)
        .map_err(|e| format!("锁定书籍失败：{e}"))?;
    rollback::recover(cwd, id)?;
    Ok(file)
}

pub(super) async fn lock_for_run(cwd: &Path, id: &str, ctx: &WorkflowRunContext) -> Result<std::fs::File, String> {
    use std::sync::atomic::Ordering;
    let cancelled = || ctx.cancel_flag.load(Ordering::SeqCst)
        || ctx.turn_cancel_flag.as_ref().is_some_and(|f| f.load(Ordering::SeqCst));
    let file = latte_doc_core::lock_async(&lock_path(cwd, id)?, latte_doc_core::DEFAULT_WAIT, cancelled)
        .await.map_err(|e| if e.kind() == std::io::ErrorKind::Interrupted {
            "运行已取消".to_owned()
        } else { format!("锁定书籍失败：{e}") })?;
    rollback::recover(cwd, id)?;
    Ok(file)
}

#[derive(Serialize, Deserialize)]
struct Pending {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restore: Option<String>,
    topic: String,
    receipt: Value,
}

pub(super) mod history;

fn journal(id: &str) -> String {
    format!(".latte/code2book/{id}/pending-publication.json")
}

// The model supplies only the verdict. The serial runner binds it to the
// inputs it actually presented before saving the review checkpoint.
pub(super) fn review_pass(material: &str, draft: &str, sources: &BTreeSet<Source>) -> Result<String, String> {
    if !sources.is_empty() {
        let hash = sha256(compact(&(material, draft, sources))?.as_bytes());
        return Ok(format!("VERDICT: PASS\nBOOK_REVIEW_SHA256: {hash}\nBOOK_REVIEW_SOURCES: {}", compact(sources)?));
    }
    let hash = sha256(compact(&(material, draft))?.as_bytes());
    Ok(format!("VERDICT: PASS\nBOOK_REVIEW_SHA256: {hash}"))
}

pub(crate) fn bind_article_review(
    response: &str,
    prompt: &str,
    vars: &std::collections::HashMap<String, String>,
    baseline: Option<&article_repair::ReviewBaseline>,
) -> Result<String, String> {
    let verdict = crate::workflow::parse_verdict_field(response, "VERDICT", &["PASS", "REJECT"])?;
    let presented = |key: &str| {
        vars.get(key)
            .filter(|text| {
                !text.trim().is_empty() && (prompt.contains(text.as_str())
                    || (key == "material" && article_repair::presents_numbered_material(
                        text, vars.get("article_draft").map(String::as_str), prompt,
                    ))
                    || (key == "article_draft" && article_repair::presents_draft(vars, prompt)))
            })
            .ok_or_else(|| format!("正文审阅缺少完整的 {key}，不能批准"))
    };
    let material = presented("material")?;
    let draft = presented("article_draft")?;
    if verdict == "REJECT" {
        return article_repair::check_rejection(response, material, draft);
    }
    if article_repair::has_targets(response) {
        return Err("通过回执不能同时指定待修字段".into());
    }
    let sources = baseline.map(|b| b.reviewed_sources(vars, prompt)).transpose()?.unwrap_or_default();
    polish::bind(review_pass(material, draft, &sources)?, response)
}

pub(super) fn require_review(receipt: &str, material: &str, draft: &str) -> Result<BTreeSet<Source>, String> {
    let sources = receipt.lines().find_map(|s| s.strip_prefix("BOOK_REVIEW_SOURCES: "))
        .map(decode::<BTreeSet<Source>>).transpose()?.unwrap_or_default();
    if receipt != polish::bind(review_pass(material, draft, &sources)?, receipt)? {
        return Err("当前正文或材料缺少匹配的审阅通过记录，请重新审阅".into());
    }
    Ok(sources)
}

type Dependencies = BTreeMap<String, String>;

// A human review can update a local exercise without changing anything
// consumed by later articles. Keep history and concurrent edits on raw hashes.
pub(super) fn dependency_version(raw: &[u8]) -> String {
    if let Ok(receipt) = serde_json::from_slice::<Value>(raw) {
        let blocks = &receipt["_blocks"];
        if let Some(version) = blocks["dependency_version"].as_str() {
            if version.len() == 64 && version.bytes().all(|b| b.is_ascii_hexdigit())
                && blocks["manual"]["confirmed"] == true
                && verified_blocks(&receipt).unwrap_or(false)
            {
                return version.to_owned();
            }
        }
    }
    sha256(raw)
}

fn dependencies(cwd: &Path, id: &str, book: &Book, key: &str) -> Result<Dependencies, String> {
    let article = outline_articles(&book.outline)
        .find(|a| a.key == key)
        .ok_or("找不到文章")?;
    let mut dependencies = BTreeMap::new();
    if legacy_check(article).is_none() {
        for dep in article.writing_dependencies() {
            let chapter = chapters(book)
                .find(|c| c.articles.iter().any(|a| a.key == *dep))
                .ok_or_else(|| format!("缺少写作依赖 {dep}"))?;
            let path = published_draft(id, &chapter.key, dep);
            let bytes = std::fs::read(cwd.join(&path)).map_err(|e| {
                format!(
                    "文章 {key} 需要上游验收稿 {dep}：{e}，请运行 /book-write --incremental {id}"
                )
            })?;
            dependencies.insert(dep.clone(), dependency_version(&bytes));
        }
    }
    Ok(dependencies)
}

// Offline export cannot assume the same workflow configuration is installed.
// Bind the approved inputs and content to the upstream versions at publication.
fn seal(receipt: &Value, deps: &Dependencies) -> Result<String, String> {
    let data = (
        &receipt["_write_inputs"],
        &receipt["_approval_sha256"],
        deps,
    );
    if let Some(blocks) = receipt.get("_blocks") {
        return Ok(sha256(compact(&(data, blocks))?.as_bytes()));
    }
    Ok(sha256(compact(&data)?.as_bytes()))
}

// Verify against the original dependencies only for extracting candidate
// blocks. Publication, recovery and export still require current dependencies.
pub(super) fn verified_blocks(receipt: &Value) -> Result<bool, String> {
    let Some(blocks) = receipt.get("_blocks") else {
        return Ok(false);
    };
    let Ok(original) = serde_json::from_value::<Dependencies>(blocks["dependencies"].clone())
    else {
        return Ok(false);
    };
    Ok(receipt["_review_seal"] == seal(receipt, &original)?)
}

pub(super) fn check_seal(cwd: &Path, id: &str, book: &Book, key: &str, receipt: &Value) -> Result<(), String> {
    check_dependency_seal(id, key, receipt, &dependencies(cwd, id, book, key)?)
}

fn check_dependency_seal(
    id: &str,
    key: &str,
    receipt: &Value,
    deps: &Dependencies,
) -> Result<(), String> {
    // Block receipts were introduced after dependency seals. A missing seal
    // must not turn a damaged block receipt into an independent legacy page.
    if receipt.get("_review_seal").is_none() && deps.is_empty() && receipt.get("_blocks").is_none() {
        return Ok(());
    }
    if receipt["_review_seal"] != seal(receipt, deps)? {
        return Err(format!(
            "文章 {key} 的验收记录或上游版本已变化，请运行 /book-write --incremental {id}"
        ));
    }
    Ok(())
}

// Scoped to one read under the book lock. Hash the exact bytes that passed
// validation. Never cache drafts or share results between publication attempts.
#[derive(Default)]
struct VerifiedPages(Dependencies);

impl VerifiedPages {
    fn dependencies(&self, article: &Article) -> Result<Dependencies, String> {
        if legacy_check(article).is_some() {
            return Ok(Dependencies::new());
        }
        article.writing_dependencies().iter().map(|key| {
            let hash = self.0.get(key).ok_or_else(|| {
                format!("文章 {} 的写作依赖 {key} 缺失或未排在本篇之前", article.key)
            })?;
            Ok((key.clone(), hash.clone()))
        }).collect()
    }

    fn verify(
        &mut self,
        id: &str,
        article: &Article,
        input: &str,
        material: &mut Material,
        raw: &str,
        purpose: Purpose,
    ) -> Result<(Draft, String, bool), String> {
        if self.0.contains_key(&article.key) {
            return Err(format!("大纲中存在重复文章 {}", article.key));
        }
        let receipt: Value = decode(raw)?;
        check_dependency_seal(id, &article.key, &receipt, &self.dependencies(article)?)?;
        let (draft, digest) = read_review(input, material, raw, &receipt, purpose)?;
        let signed = receipt["_approval_sha256"] == digest;
        self.0.insert(article.key.clone(), dependency_version(raw.as_bytes()));
        Ok((draft, digest, signed))
    }
}

pub(super) fn check_upstream(
    cwd: &Path,
    id: &str,
    book: &Book,
    key: &str,
) -> Result<(article_contract::Upstream, Dependencies), String> {
    read_upstream(cwd, id, book, key, Purpose::Current)
}

// A journal records a decision that already happened. Finish it under the
// original integrity checks so a new rule cannot strand the book lock.
// Subsequent consumers must still validate the restored text as a new submission.
#[derive(Clone, Copy)]
enum Purpose {
    Current,
    RecoverJournal,
}

fn article_index(book: &Book) -> Result<BTreeMap<&str, &Article>, String> {
    let mut index = BTreeMap::new();
    for article in outline_articles(&book.outline) {
        if index.insert(article.key.as_str(), article).is_some() {
            return Err(format!("大纲中存在重复文章 {}", article.key));
        }
    }
    Ok(index)
}

// Preserve the DFS order used to allocate the limited recap budget. A
// verified prefix only needs the order, never another walk of old receipts.
fn traversal<'a>(
    index: &BTreeMap<&str, &'a Article>,
    target: &'a Article,
    order_only: bool,
) -> Result<(HashSet<&'a str>, Vec<&'a str>), String> {
    let key = target.key.as_str();
    let direct = target.writing_dependencies();
    let mut pending = vec![key];
    let mut visited = HashSet::new();
    let mut recap_order = Vec::new();
    while let Some(current) = pending.pop() {
        if !visited.insert(current) {
            continue;
        }
        let article = index.get(current).ok_or_else(|| format!("缺少写作依赖 {current}"))?;
        if current != key && direct.iter().any(|id| id == current) {
            recap_order.push(current);
            if order_only && recap_order.len() == direct.len() {
                break;
            }
        }
        if legacy_check(article).is_none() {
            pending.extend(article.writing_dependencies().iter().map(String::as_str));
        }
    }

    Ok((visited, recap_order))
}

// The caller holds the book lock throughout this read-only pass. Derive the
// next input from exactly the bytes and recaps accepted earlier in this pass.
pub(super) fn verify_prefix(
    cwd: &Path,
    id: &str,
    book: &Book,
    prefix: &[String],
    workflow: &crate::workflow::WorkflowDef,
) -> Result<(), String> {
    let index = article_index(book)?;
    let mut pages = VerifiedPages::default();
    let pending = lifecycle::queue(cwd,id)?;
    let mut recaps = BTreeMap::<&str, String>::new();
    let mut incoming = BTreeMap::<String, Vec<callback::Incoming>>::new();
    let mut ordered = chapters(book).flat_map(|ch| ch.articles.iter().map(move |a| (ch, a)));
    for topic in prefix {
        let (chapter, article) = ordered.next().ok_or("续跑位置超出大纲")?;
        if *topic != format!("{id}/{}/{}", chapter.key, article.key) {
            return Err(format!("续跑文章顺序与大纲不符：{topic}"));
        }
        if pending.contains_key(&article.key){return Err(format!("{} 待复审，请从该篇重新开始",article.key));}
        let deps = pages.dependencies(article)?;
        let mut upstream = article_contract::Upstream::default();
        if !deps.is_empty() {
            for dep in traversal(&index, article, true)?.1 {
                upstream.add(dep, recaps.get(dep).cloned())?;
            }
        }
        upstream.incoming = incoming.remove(&article.key).unwrap_or_default();
        let (m, _, inputs, policy) = prepare_with_upstream(cwd, topic, book, workflow, upstream, deps)?;
        let stale = || format!("已完成的文章 {topic} 需要重新验收，请运行 /book-write --incremental {id}");
        let path = published_draft(id, &chapter.key, &article.key);
        let raw = std::fs::read_to_string(cwd.join(&path))
            .map_err(|e| format!("{}（{e}）", stale()))?;
        let receipt: Value = decode(&raw)?;
        if receipt.get("_review_seal").is_none() || receipt["_write_inputs"] != inputs {
            return Err(stale());
        }
        check_dependency_seal(id, &article.key, &receipt, &policy.dependencies)?;
        let draft = authenticate(&raw, &receipt, &m)?;
        article_contract::check_submission(&draft, &m).map_err(|_| stale())?;
        pages.0.insert(article.key.clone(), dependency_version(raw.as_bytes()));
        for item in &draft.followups {
            if let Some(target) = &item.target {
                incoming.entry(target.clone()).or_default().push(callback::Incoming::from(article, item));
            }
        }
        recaps.insert(&article.key, draft.recap);
    }
    Ok(())
}

fn read_upstream(
    cwd: &Path,
    id: &str,
    book: &Book,
    key: &str,
    purpose: Purpose,
) -> Result<(article_contract::Upstream, Dependencies), String> {
    let index = article_index(book)?;
    let target = *index.get(key).ok_or("找不到文章")?;
    let direct = target.writing_dependencies();
    if direct.is_empty() || legacy_check(target).is_some() {
        return Ok(Default::default());
    }
    let (visited, recap_order) = traversal(&index, target, false)?;

    // The outline is topologically ordered. Visit only the requested closure,
    // but allocate the bounded recap budget in the original traversal order.
    let mut pages = VerifiedPages::default();
    let mut recaps = BTreeMap::new();
    let mut upstream = article_contract::Upstream::default();
    'outline: for chapter in chapters(book) {
        for article in &chapter.articles {
            let current = article.key.as_str();
            if current == key {
                break 'outline;
            }
            if !visited.contains(current) {
                continue;
            }
            let topic = format!("{id}/{}/{current}", chapter.key);
            let raw = std::fs::read_to_string(cwd.join(published_draft(id, &chapter.key, current)))
                .map_err(|e| format!("文章 {key} 缺少上游验收稿 {current}：{e}，请运行 /book-write --incremental {id}"))?;
            let mut m = material(cwd, &topic, book)?;
            let (draft, _, signed) = pages.verify(id, article, &topic, &mut m, &raw, purpose)?;
            if signed {
                upstream.incoming.extend(draft.followups.iter()
                    .filter(|f| f.target.as_deref() == Some(key))
                    .map(|f| callback::Incoming::from(article, f)));
            }
            if signed && direct.iter().any(|id| id == current) {
                recaps.insert(current, draft.recap);
            }
        }
    }
    for dep in recap_order {
        upstream.add(dep, recaps.remove(dep))?;
    }
    Ok((upstream, pages.dependencies(target)?))
}

// Independent disk-based reference for verifying the single-pass digest.
#[cfg(test)]
fn write_inputs(
    cwd: &Path,
    id: &str,
    book: &Book,
    key: &str,
    m: &Material,
    policy: &str,
) -> Result<String, String> {
    let dependencies = dependencies(cwd, id, book, key)?;
    input_digest(id, key, m, policy, &dependencies)
}

pub(super) fn input_digest(
    id: &str,
    key: &str,
    m: &Material,
    policy: &str,
    dependencies: &Dependencies,
) -> Result<String, String> {
    input_digest_from_policy_hash(id, key, m, &sha256(policy.as_bytes()), dependencies)
}

fn input_digest_from_policy_hash(
    id: &str,
    key: &str,
    m: &Material,
    policy_hash: &str,
    dependencies: &Dependencies,
) -> Result<String, String> {
    Ok(sha256(
        compact(&(id, key, m, dependencies, policy_hash))?.as_bytes(),
    ))
}

// Replay both digests with the same sealed policy and upstream hashes.
// The caller separately verifies the permitted material delta.
pub(super) fn same_policy_inputs(
    receipt: &Value,
    payload: &Value,
    old: &Material,
    current: &Material,
) -> Option<bool> {
    let (id, _, key) = article_ref(payload["article_contract"]["article"].as_str()?).ok()?;
    let blocks = &receipt["_blocks"];
    let policy = blocks["evidence"]["full"].as_str()?;
    let deps: Dependencies = serde_json::from_value(blocks["dependencies"].clone()).ok()?;
    let digest = |m: &Material| input_digest_from_policy_hash(id, key, m, policy, &deps).ok();
    Some(
        verified_blocks(receipt).ok()?
            && receipt["_write_inputs"] == digest(old)?
            && payload["_write_inputs"] == digest(current)?,
    )
}

// The policy assembled by prepare_article includes every fact presented to
// this article, including the bounded upstream recaps and omitted keys.
// Replay the original digest with ONLY the dependency file hashes switched
// back. A changed recap, evidence set or workflow cannot pass this check.
fn can_rebind(
    receipt: &Value, id: &str, key: &str, material: &Material, policy: &str,
    current: &Dependencies,
) -> Result<bool, String> {
    if !verified_blocks(receipt)? {
        return Ok(false);
    }
    let previous: Dependencies = serde_json::from_value(receipt["_blocks"]["dependencies"].clone())
        .map_err(|e| e.to_string())?;
    Ok(previous != *current && previous.keys().eq(current.keys())
        && receipt["_write_inputs"] == input_digest(id, key, material, policy, &previous)?)
}

pub(super) fn reusable_draft(
    cwd: &Path,
    id: &str,
    book: &Book,
    chapter: &str,
    article: &str,
    m: &Material,
    inputs: &str,
    // Only locked incremental reuse may rebind metadata-only changes.
    policy: Option<&ArticlePolicy>,
) -> Result<Option<(Value, Draft)>, String> {
    let Some((receipt, draft)) = verified_base(cwd, id, book, chapter, article, m, inputs, policy)? else {
        return Ok(None);
    };
    if article_contract::check_submission(&draft, m).is_err() {
        return Ok(None);
    }
    Ok(Some((receipt, draft)))
}

fn authenticate(raw: &str, receipt: &Value, m: &Material) -> Result<Draft, String> {
    // Current field rules can reject historically valid text. Authenticate
    // the original first; reusable_draft and polish enforce the current gate.
    let draft: Draft = decode(raw)?;
    if receipt["_approval_sha256"] != approval(m, &draft)?
        || receipt["_verified_experiment"] != json!(m.experiment)
    {
        return Err("验收稿与摘要不符，请检查后使用 /book-write --force 重写".into());
    }
    article_blocks::check_receipts(receipt, &draft, m)?;
    Ok(draft)
}

// Historical integrity is sufficient for a repair base, never for publishing.
// The caller must enforce the current submission contract on the result.
pub(super) fn verified_base(
    cwd: &Path,
    id: &str,
    book: &Book,
    chapter: &str,
    article: &str,
    m: &Material,
    inputs: &str,
    // Only locked incremental reuse may rebind metadata-only changes.
    policy: Option<&ArticlePolicy>,
) -> Result<Option<(Value, Draft)>, String> {
    let path = published_draft(id, chapter, article);
    let raw = match std::fs::read_to_string(cwd.join(&path)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("读取验收稿 {path} 失败：{e}")),
    };
    let mut receipt: Value = decode(&raw)?;
    if receipt.get("_review_seal").is_none() {
        return Ok(None);
    }
    let rebind = if receipt["_write_inputs"] == inputs {
        if let Some(policy) = policy {
            check_dependency_seal(id, article, &receipt, &policy.dependencies)?;
        } else {
            check_seal(cwd, id, book, article, &receipt)?;
        }
        None
    } else {
        let Some(policy) = policy else { return Ok(None) };
        let current = &policy.dependencies;
        if !can_rebind(&receipt, id, article, m, &policy.full, current)?
            || input_digest(id, article, m, &policy.full, current)? != inputs
        {
            return Ok(None);
        }
        Some((current, policy))
    };
    let draft = authenticate(&raw, &receipt, m)?;
    if let Some((deps, policy)) = rebind {
        receipt["_blocks"]["evidence"] = policy.evidence();
        receipt["_write_inputs"] = json!(inputs);
        receipt["_blocks"]["dependencies"] = json!(deps);
        receipt["_blocks"]["paragraphs"] = article_blocks::receipts(&receipt, &draft, m)?;
        receipt["_review_seal"] = json!(seal(&receipt, deps)?);
    }
    Ok(Some((receipt, draft)))
}

pub(super) fn reuse(
    cwd: &Path,
    id: &str,
    book: &Book,
    chapter: &str,
    article: &str,
    m: &Material,
    inputs: &str,
    policy: &ArticlePolicy,
) -> Result<bool, String> {
    if lifecycle::queue(cwd,id)?.contains_key(article) { return Ok(false); }
    let Some((receipt, draft)) = reusable_draft(cwd, id, book, chapter, article, m, inputs, Some(policy))? else {
        return Ok(false);
    };
    let pending = Pending {
        restore: None,
        topic: format!("{id}/{chapter}/{article}"),
        receipt,
    };
    commit(cwd, id, book, &pending, m, &draft)?;
    Ok(true)
}

pub(super) const STALE_ARTICLE: &str =
    "写作期间本篇验收稿已变化，已保留当前版本，请重新加载文章材料";

// The book lock is released during generation and review. Track the observed
// revision separately from write_inputs so publication never invalidates itself.
pub(super) fn article_base(
    cwd: &Path,
    id: &str,
    chapter: &str,
    article: &str,
) -> Result<String, String> {
    Ok(snapshot(cwd, id, chapter, article)?.0)
}

pub(super) fn snapshot(
    cwd: &Path,
    id: &str,
    chapter: &str,
    article: &str,
) -> Result<(String, Option<Vec<u8>>), String> {
    let path = published_draft(id, chapter, article);
    match std::fs::read(cwd.join(&path)) {
        Ok(bytes) => Ok((sha256(&bytes), Some(bytes))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(("absent".into(), None)),
        Err(e) => Err(format!("读取验收稿 {path} 失败：{e}")),
    }
}

pub(super) fn publish(
    cwd: &Path,
    id: &str,
    book: &Book,
    chapter: &str,
    article: &str,
    material: &Material,
    draft: &Draft,
    inputs: &str,
    blocks: Option<Value>,
    base: &str,
) -> Result<(), String> {
    callback::check_body(material, &draft.followups, &draft.explanation)?;
    let mut receipt = json!(draft);
    receipt["_write_inputs"] = json!(inputs);
    receipt["_approval_sha256"] = json!(approval(material, draft)?);
    let deps = dependencies(cwd, id, book, article)?;
    receipt["_blocks"] = blocks.unwrap_or_else(|| json!({}));
    if let Some(ctx) = material.callback_ctx.as_ref().filter(|c| !c.incoming.is_empty() || !draft.followups.is_empty()) {
        receipt["_blocks"]["callbacks"] = json!({
            "incoming":ctx.incoming,
            "body":callback::fingerprint(&draft.followups, &draft.explanation)?
        });
        let proofs = callback::guard::proofs(material);
        if !proofs.is_empty() {
            receipt["_blocks"]["callbacks"]["proofs"] = json!(proofs);
        }
    }
    if let Some(worked_example::Proof::Branch(proof)) = &material.branch_prediction {
        if let Some(line) = proof.entry_line {
            receipt["_blocks"]["entry_call_line"] = json!(line);
            if !proof.entry_sites.is_empty() {
                receipt["_blocks"]["entry_call_sites"] = json!(proof.entry_sites);
            }
        }
    }
    if !material.callee_locals.is_empty() {
        receipt["_blocks"]["callee_locals"] = json!(material.callee_locals);
    }
    if !material.calculation_steps.is_empty() {
        receipt["_blocks"]["calculation_steps"] = json!(material.calculation_steps);
    }
    receipt["_blocks"]["dependencies"] = json!(deps);
    receipt["_blocks"]["diagram_plan"] = calculation_steps::diagram::brief(material);
    receipt["_blocks"]["paragraphs"] = article_blocks::receipts(&receipt, draft, material)?;
    receipt["_review_seal"] = json!(seal(&receipt, &deps)?);
    if let Some(record) = &material.experiment {
        receipt["_verified_experiment"] = json!(record);
    }
    // A replay after journal recovery may already have installed exactly
    // this receipt. Never substitute a different draft or review policy.
    let current = article_base(cwd, id, chapter, article)?;
    if current != base && current != sha256(encode(&receipt)?.as_bytes()) {
        return Err(STALE_ARTICLE.into());
    }
    let pending = Pending {
        restore: None,
        topic: format!("{id}/{chapter}/{article}"),
        receipt,
    };
    commit(cwd, id, book, &pending, material, draft)
}

// The journal is the commit decision. Rebuild paths from validated keys and
// regenerate the indexes, never replay arbitrary paths from the filesystem.
pub(super) fn recover(cwd: &Path, id: &str, book: &Book) -> Result<(), String> {
    let raw = match std::fs::read(cwd.join(journal(id))) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let pending: Pending =
        serde_json::from_slice(&raw).map_err(|e| format!("读取未完成发布失败：{e}"))?;
    let (_, _, key) = article_ref(&pending.topic)?;
    let (_, deps) = read_upstream(cwd, id, book, key, Purpose::RecoverJournal)?;
    check_dependency_seal(id, key, &pending.receipt, &deps)?;
    let mut m = material(cwd, &pending.topic, book)?;
    let (draft, signature) = read_review(
        &pending.topic, &mut m, &encode(&pending.receipt)?, &pending.receipt, Purpose::RecoverJournal,
    )?;
    if pending.receipt["_approval_sha256"] != signature {
        return Err("未完成发布缺少验收摘要".into());
    }
    commit(cwd, id, book, &pending, &m, &draft)
}

fn page_manifest(id: &str) -> String {
    format!(".latte/code2book/{id}/page-hashes.json")
}

pub(super) fn initialize_pages(
    cwd: &Path,
    id: &str,
    book: &Book,
    outline: &str,
) -> Result<(), String> {
    let mut pages = index_pages(cwd, id, book, |_| false);
    pages.push((outline.to_owned(), outline_markdown(cwd, book)));
    let manifest = guard_pages(cwd, id, &pages, None)?;
    pages.push(manifest);
    install(cwd, stage_all(cwd, pages)?)
}

// Both publication paths hold the book lock. Install this manifest last:
// after an interruption a page can match the old digest or the incoming
// bytes. Unknown existing pages are adopted only if reproduced exactly.
fn guard_pages(
    cwd: &Path,
    id: &str,
    pages: &[(String, String)],
    book: Option<&Book>,
) -> Result<(String, String), String> {
    let path = page_manifest(id);
    let mut hashes: BTreeMap<String, String> = match read_regular(cwd, &path)? {
        Some(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("读取页面摘要 {path} 失败：{e}"))?
        }
        None => BTreeMap::new(),
    };
    let mut legacy_indexes = None;
    for (page, body) in pages {
        let incoming = sha256(body.as_bytes());
        if let Some(bytes) = read_regular(cwd, page)? {
            if bytes != body.as_bytes() && hashes.get(page) != Some(&sha256(&bytes)) {
                // Older outline saves wrote pending indexes before the first
                // manifest. Reproduce the old index from the current file set.
                let known_index = !hashes.contains_key(page)
                    && book.is_some_and(|book| {
                        legacy_indexes
                            .get_or_insert_with(|| index_pages(cwd, id, book, |_| false))
                            .iter()
                            .any(|(path, original)| path == page && original.as_bytes() == bytes)
                    });
                if !known_index {
                    return Err(format!(
                        "页面已被修改或缺少发布记录，已保留原文件：{page}。请将该文件移出后重试"
                    ));
                }
            }
        }
        hashes.insert(page.clone(), incoming);
    }
    Ok((path, encode(&hashes)?))
}

pub(super) fn read_regular(cwd: &Path, path: &str) -> Result<Option<Vec<u8>>, String> {
    let target = output_target(cwd, path)?;
    match target.symlink_metadata() {
        Ok(meta) if meta.is_file() => std::fs::read(target)
            .map(Some)
            .map_err(|e| format!("读取 {path} 失败：{e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(format!("发布目标不是可读取的普通文件：{path}")),
    }
}

fn commit(
    cwd: &Path,
    id: &str,
    book: &Book,
    pending: &Pending,
    m: &Material,
    draft: &Draft,
) -> Result<(), String> {
    let (owner, chapter, article) = article_ref(&pending.topic)?;
    if owner != id {
        return Err("未完成发布所属书籍不匹配".into());
    }
    let (md_path, html_path) = paths(id, chapter, article);
    let (mut md, mut html) = render_article(m, draft);
    Edition::default().attach(
        cwd,
        &pending.topic,
        &book.revision,
        &mut md,
        &mut html,
        true,
    )?;
    article_blocks::verify(&md, m, draft)?;
    let indexes = index_pages(cwd, id, book, |path| {
        path == md_path || (book.format != Format::Md && path == html_path)
    });
    let mut pages = vec![(md_path, md)];
    if book.format != Format::Md {
        pages.push((html_path, html));
    }
    pages.extend(indexes);
    let manifest = guard_pages(cwd, id, &pages, Some(book))?;
    let receipt = encode(&pending.receipt)?;
    history::archive(cwd, &pending.topic, &receipt)?;
    if let Some(version) = &pending.restore {
        pages.push(history::advice(cwd, pending, version)?);
    }
    pages.insert(0, (published_draft(id, chapter, article), receipt));
    if let Some(queue) = lifecycle::stage_queue(cwd,id,book,chapter,article,&pages[0].1,pending.restore.is_some())? {
        pages.insert(0, queue);
    }
    pages.push(manifest);
    // Keep unchanged pages and approval receipts stable on incremental runs.
    // Check ancestors before reading so a symlink cannot bypass staging.
    let mut changed = Vec::new();
    for (path, body) in pages {
        let target = output_target(cwd, &path)?;
        if target
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == body.len() as u64)
            && std::fs::read(&target).is_ok_and(|old| old == body.as_bytes())
        {
            continue;
        }
        changed.push((path, body));
    }
    if changed.is_empty() && !cwd.join(journal(id)).exists() {
        return Ok(());
    }
    let staged = stage_all(cwd, changed)?;
    let marker = journal(id);
    atomic_write(cwd, &marker, &encode(pending)?)?;
    install(cwd, staged)?;
    std::fs::remove_file(cwd.join(marker)).map_err(|e| format!("清理发布记录失败：{e}"))
}

type Staged = Vec<(String, tempfile::TempPath)>;

fn stage_all(cwd: &Path, pages: Vec<(String, String)>) -> Result<Staged, String> {
    pages
        .into_iter()
        .map(|(path, body)| {
            let file = stage_page(cwd, &path, &body).map_err(|e| format!("{path}：{e}"))?;
            Ok((path, file))
        })
        .collect()
}

fn install(cwd: &Path, staged: Staged) -> Result<(), String> {
    for (path, file) in staged {
        file.persist(cwd.join(&path))
            .map_err(|e| format!("发布 {path}：{e}"))?;
    }
    Ok(())
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn approval(material: &Material, draft: &Draft) -> Result<String, String> {
    Ok(sha256(compact(&(material, draft))?.as_bytes()))
}

#[cfg(test)]
fn approved(input: &str, material: &mut Material, raw: &str) -> Result<(Draft, String), String> {
    read_review(input, material, raw, &decode(raw)?, Purpose::Current)
}

fn read_review(
    input: &str,
    material: &mut Material,
    raw: &str,
    saved: &Value,
    purpose: Purpose,
) -> Result<(Draft, String), String> {
    if let Some(locals) = saved["_blocks"].get("callee_locals") {
        if saved.get("_approval_sha256").is_none() || !verified_blocks(saved)? {
            return Err(format!("{input} 的调用位置缺少有效验收记录"));
        }
        material.callee_locals = serde_json::from_value(locals.clone())
            .map_err(|e| format!("{input} 的调用位置格式错误：{e}"))?;
    }
    if let Some(steps) = saved["_blocks"].get("calculation_steps") {
        if saved.get("_approval_sha256").is_none() || !verified_blocks(saved)? {
            return Err(format!("{input} 的计算步骤缺少有效验收记录"));
        }
        material.calculation_steps = serde_json::from_value(steps.clone())
            .map_err(|e| format!("{input} 的计算步骤格式错误：{e}"))?;
    }
    if let Some(record) = saved.get("_verified_experiment") {
        let record: Experiment =
            serde_json::from_value(record.clone()).map_err(|e| e.to_string())?;
        record.check(input, &material.revision)?;
        material.experiment = Some(record);
        material.branch_prediction = None;
        material.calculation_origins = None;
    }
    if let Some(plan) = saved["_blocks"].get("diagram_plan") {
        if *plan != calculation_steps::diagram::brief(material) {
            return Err(format!("{input} 图解规划与源码不符，请重新审核"));
        }
    }
    let draft: Draft = decode(raw).map_err(|e| format!("{input}：{e}"))?;
    let signature = approval(material, &draft)?;
    // Legacy drafts predate the digest and still pass the full draft checks.
    if saved
        .get("_approval_sha256")
        .is_some_and(|s| s != &signature)
    {
        return Err(format!("{input} 的材料或正文与验收版本不符，请重新审阅"));
    }
    article_blocks::check_receipts(saved, &draft, material)?;
    // Bind new generated fields to the pinned entry call. Historical prose
    // needs a factual check, but has no obligation to match a later template.
    let entry = match &material.branch_prediction {
        Some(worked_example::Proof::Branch(p)) if p.entry_line.is_some() => Some(p),
        _ => None,
    };
    let blocks = &saved["_blocks"];
    if blocks.get("entry_call_line").is_some() || blocks.get("entry_call_sites").is_some() {
        let sites = entry.filter(|p| !p.entry_sites.is_empty()).map(|p| json!(p.entry_sites));
        if blocks.get("entry_call_sites") != sites.as_ref() {
            return Err(format!("{input} 的入口调用链与验收版本不符，请重新审阅"));
        }
        let line = &blocks["entry_call_line"];
        if line.as_u64().is_none() || *line != json!(entry.and_then(|p| p.entry_line)) || !verified_blocks(saved)? {
            return Err(format!("{input} 的入口调用与验收版本不符，请重新审阅"));
        }
    } else if let Some(proof) = entry {
        if matches!(purpose, Purpose::Current) {
            if let Some(reason) = proof.legacy_entry_conflict(&draft) {
                return Err(format!("{input}：example_result {reason}。请运行 /book-write {input}"));
            }
        }
        material.branch_prediction = None;
    }
    match purpose {
        Purpose::Current => article_contract::check_submission(&draft, material),
        Purpose::RecoverJournal => check_fields(&draft, material).finish(),
    }
    .map_err(|failure| format!("{input}：{}。请运行 /book-write {input}", failure.reason().trim_end_matches('。')))?;
    Ok((draft, signature))
}

struct Exporter {
    extension: &'static str,
    index: &'static str,
    embedded: fn(&str) -> String,
    check: fn(&str, &str, &BTreeSet<String>) -> Result<(), String>,
}

const EXPORTERS: &[Exporter] = &[
    Exporter {
        extension: "md",
        index: "README.md",
        embedded: str::to_owned,
        check: check_md,
    },
    Exporter {
        extension: "html",
        index: "index.html",
        embedded: escape,
        check: check_html,
    },
];

fn exporters(format: Format) -> impl Iterator<Item = &'static Exporter> {
    // HTML includes its editable Markdown source for existing book consumers.
    EXPORTERS
        .iter()
        .filter(move |e| format != Format::Md || e.extension == "md")
}

// Generated navigation only uses relative paths without anchors. Resolve
// against the in-memory edition, never against stale files on disk.
fn link(page: &str, target: &str, pages: &BTreeSet<String>) -> Result<(), String> {
    let mut path = Path::new(page).parent().unwrap().to_path_buf();
    for component in Path::new(target).components() {
        match component {
            Component::Normal(name) => path.push(name),
            Component::ParentDir if path.pop() => (),
            _ => return Err(format!("{page} 的链接越界：{target}")),
        }
    }
    if !pages.contains(path.to_str().unwrap_or_default()) {
        return Err(format!("{page} 的链接缺少目标：{target}"));
    }
    Ok(())
}

fn check_md(path: &str, text: &str, pages: &BTreeSet<String>) -> Result<(), String> {
    if !text.starts_with("# ") {
        return Err(format!("{path} 缺少标题"));
    }
    let mut fenced = false;
    for line in text.lines() {
        if line.starts_with("````") {
            fenced = !fenced;
        } else if !fenced {
            for rest in line.split("](").skip(1) {
                let (url, _) = rest
                    .split_once(')')
                    .ok_or_else(|| format!("{path} 链接不完整"))?;
                link(path, url, pages)?;
            }
        }
    }
    if fenced {
        return Err(format!("{path} 代码块未闭合"));
    }
    Ok(())
}

fn check_html(path: &str, text: &str, pages: &BTreeSet<String>) -> Result<(), String> {
    if !text.starts_with("<!doctype html>")
        || !text.contains("<style>")
        || !text.ends_with("</html>\n")
    {
        return Err(format!("{path} HTML 或内嵌样式不完整"));
    }
    for rest in text
        .split("<a href=\"")
        .skip(1)
        .chain(text.split("<img src=\"").skip(1))
    {
        let (url, _) = rest
            .split_once('"')
            .ok_or_else(|| format!("{path} 链接不完整"))?;
        link(path, url, pages)?;
    }
    Ok(())
}

#[derive(Default)]
struct Edition {
    assets: BTreeMap<String, Vec<u8>>,
    pages: Vec<(String, String)>,
    resources: BTreeMap<String, String>,
    articles: BTreeMap<String, String>,
}

impl Edition {
    fn assemble(cwd: &Path, id: &str, book: &Book) -> Result<Self, String> {
        let pending = lifecycle::queue(cwd,id)?;
        if !pending.is_empty() {
            return Err(format!("以下篇目仍待复审：{}",pending.keys().cloned().collect::<Vec<_>>().join("、")));
        }
        goal_facts::validate_saved(cwd, book)?;
        let mut edition = Self::default();
        let mut pages = VerifiedPages::default();
        for chapter in chapters(book) {
            for article in &chapter.articles {
                let input = format!("{id}/{}/{}", chapter.key, article.key);
                let mut material = material(cwd, &input, book)?;
                let raw = std::fs::read_to_string(cwd.join(published_draft(
                    id,
                    &chapter.key,
                    &article.key,
                )))
                .map_err(|e| format!("文章 {input} 还没有可导出的审核稿：{e}"))?;
                let (draft, signature, _) = pages.verify(
                    id, article, &input, &mut material, &raw, Purpose::Current,
                )?;
                edition.articles.insert(input.clone(), signature);
                let mut sources = Vec::new();
                let mut source = |path: &str, start: usize, code: &[String]| {
                    let text = code.join("\n");
                    edition.resources.insert(
                        format!("{path}:{start}-{}", start + code.len() - 1),
                        sha256(text.as_bytes()),
                    );
                    sources.push(text);
                };
                source(&material.source_path, material.start_line, &material.code);
                for extra in &material.supporting_evidence {
                    source(&extra.source.path, extra.source.start, &extra.code);
                }
                let (mut md, mut html) = render_article(&material, &draft);
                edition.attach(cwd, &input, &book.revision, &mut md, &mut html, false)?;
                article_blocks::verify(&md, &material, &draft)?;
                let (md_path, html_path) = paths(id, &chapter.key, &article.key);
                let mut rendered =
                    BTreeMap::from([("md", (md_path, md)), ("html", (html_path, html))]);
                for exporter in exporters(book.format) {
                    let (path, body) = rendered
                        .remove(exporter.extension)
                        .ok_or("缺少格式渲染器")?;
                    for text in &sources {
                        if !body.contains(&(exporter.embedded)(text)) {
                            return Err(format!("{path} 未包含验收的源码片段"));
                        }
                    }
                    edition.pages.push((path, body));
                }
            }
        }
        edition.pages.extend(index_pages(cwd, id, book, |_| true));
        Ok(edition)
    }

    fn validate(&self, root: &str, format: Format) -> Result<(), String> {
        let mut count = 0;
        for exporter in exporters(format) {
            let pages = self.pages.iter().filter(|(p, _)| {
                Path::new(p)
                    .extension()
                    .is_some_and(|e| e == exporter.extension)
            });
            let mut names: BTreeSet<_> = pages.clone().map(|(p, _)| p.clone()).collect();
            if !names.contains(&format!("{root}/{}", exporter.index))
                || names.len() != pages.clone().count()
            {
                return Err(format!("{} 缺少首页或存在重复路径", exporter.extension));
            }
            names.extend(self.assets.keys().cloned());
            for (name, body) in pages {
                (exporter.check)(name, body, &names)?;
                count += 1;
            }
        }
        if count != self.pages.len() {
            return Err("存在未注册的导出格式".into());
        }
        Ok(())
    }
}

pub(super) fn export(cwd: &Path, topic: &str) -> Result<String, String> {
    source_snapshot::with_snapshot(|| export_snapshot(cwd, topic))
}

// A single preview can precede the rest of the book. Verify the same
// dependency closure and receipt as a full export, without creating an
// incomplete book manifest or overwriting the user's edition.
fn preview_html(cwd: &Path, topic: &str) -> Result<String, String> {
    let (id, chapter, key) = article_ref(topic)?;
    let _guard = lock(cwd, id)?;
    let book = load_locked(cwd, id)?;
    recover(cwd, id, &book)?;
    if lifecycle::queue(cwd,id)?.contains_key(key){return Err("该篇仍待复审".into());}
    let mut m = material(cwd, topic, &book)?;
    let article = *article_index(&book)?.get(key).ok_or("找不到文章")?;
    let (upstream, deps) = check_upstream(cwd, id, &book, key)?;
    m.callback_ctx.get_or_insert_with(Default::default).incoming = upstream.incoming;
    let bytes = read_regular(cwd, &published_draft(id, chapter, key))?
        .ok_or_else(|| format!("{topic} 尚无验收稿"))?;
    let raw = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    let (draft, _, signed) = VerifiedPages(deps).verify(id, article, topic, &mut m, raw, Purpose::Current)?;
    if !signed {
        return Err(format!("{topic} 缺少已签署的验收稿"));
    }
    let (mut md, mut html) = render_article(&m, &draft);
    Edition::default().attach(cwd, topic, &book.revision, &mut md, &mut html, true)?;
    article_blocks::verify(&md, &m, &draft)?;
    // The chapter and book HTML indexes may not exist yet.
    if let Some((start, end)) = html.find("<nav>").zip(html.find("</nav>")) {
        html.replace_range(start..end + "</nav>".len(), "");
    }
    let digest = sha256(html.as_bytes());
    let path = format!("docs/books/{id}/chapters/{chapter}/{key}.preview-{}.html", &digest[..12]);
    match read_regular(cwd, &path)? {
        None => atomic_write(cwd, &path, &html)?,
        Some(old) if old != html.as_bytes() => return Err(format!("预览文件已被编辑，保留原文件 {path}")),
        Some(_) => {}
    }
    Ok(format!("已导出 {path}"))
}

fn export_snapshot(cwd: &Path, topic: &str) -> Result<String, String> {
    let (id, name) = topic
        .trim()
        .split_once(char::is_whitespace)
        .ok_or("用法：/book-export <大纲 ID> md|html|both")?;
    if id.contains('/') && name.trim() == "html" {
        return preview_html(cwd, id);
    }
    if !key(id) {
        return Err("无效的大纲 ID".into());
    }
    let name = name.trim();
    let format: Format =
        serde_json::from_value(json!(name)).map_err(|_| "格式应为 md、html 或 both")?;
    let _guard = lock(cwd, id)?;
    let retry = format!("/book-export {id} {name}");
    let status = format!(".latte/code2book/{id}/exports/{name}.json");
    let root = format!("docs/books/{id}");
    let mut record =
        json!({"schema_version":SCHEMA,"book":id,"format":format,"retry":retry,"status":"running"});
    let result = (|| -> Result<(), String> {
        atomic_write(cwd, &status, &encode(&record)?)?;
        let mut book = load_locked(cwd, id)?;
        recover(cwd, id, &book)?;
        book.format = format;
        record["revision"] = json!(book.revision);
        let edition = Edition::assemble(cwd, id, &book)?;
        edition.validate(&root, format)?;
        record["assets"] = json!(
            edition
                .assets
                .iter()
                .map(|(p, b)| (p, sha256(b)))
                .collect::<BTreeMap<_, _>>()
        );
        record["articles"] = json!(edition.articles);
        record["embedded_sources"] = json!(edition.resources);
        record["pages"] = json!(
            edition
                .pages
                .iter()
                .map(|(p, s)| (p, sha256(s.as_bytes())))
                .collect::<BTreeMap<_, _>>()
        );
        let manifest = guard_pages(cwd, id, &edition.pages, Some(&book))?;
        let mut staged = Vec::new();
        for (path, bytes) in edition.assets {
            staged.push((path.clone(), stage_bytes(cwd, &path, &bytes)?));
        }
        staged.extend(stage_all(
            cwd,
            edition.pages.into_iter().chain([manifest]).collect(),
        )?);
        record["status"] = json!("completed");
        rollback::publish(cwd, id, name, staged, &encode(&record)?)
    })();
    if let Err(error) = result {
        record["status"] = json!("failed");
        record["error"] = json!(error);
        let mut message = format!("{error}。修复后重试 {retry}");
        if let Err(e) = atomic_write(cwd, &status, &encode(&record)?) {
            message.push_str(&format!("（无法记录导出状态：{e}）"));
        }
        return Err(message);
    }
    let index = exporters(format).last().ok_or("没有可用导出器")?.index;
    Ok(format!("已导出 {root}/{index}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_replay_restores_only_reviewed_callee_positions() {
        let vars = article_repair::tests::fixture();
        let fresh = || decode::<Material>(&vars["material"]).unwrap();
        let mut m = fresh();
        m.callee_locals = article_contract::locations::collect(&[json!({"definition":{
            "source":{"path":"other.c","symbol":"load","start":100,"end":103},
            "code":["int load(void) {"," int first = data();"," int count = size();"," return count; }"]
        }})]);
        let draft: Draft = decode(&vars["article_draft"]).unwrap();
        let deps = Dependencies::new();
        let mut saved = json!(draft);
        saved["_approval_sha256"] = json!(approval(&m, &draft).unwrap());
        saved["_blocks"] = json!({"dependencies":deps,"callee_locals":m.callee_locals});
        saved["_review_seal"] = json!(seal(&saved, &deps).unwrap());
        let mut restored = fresh();
        approved("book/ch/page", &mut restored, &saved.to_string()).unwrap();
        assert!(article_contract::locations::conflict(&restored, "第 101 行读取 count。").is_some());
        saved["_blocks"]["callee_locals"][0]["declarations"]["count"] = json!(101);
        saved["_review_seal"] = json!(seal(&saved, &deps).unwrap());
        assert!(approved("book/ch/page", &mut fresh(), &saved.to_string()).is_err());
    }

    #[test]
    fn offline_replay_preserves_reviewed_calculations_and_rejects_modified_steps() {
        let vars = article_repair::tests::fixture();
        let fresh = || decode::<Material>(&vars["material"]).unwrap();
        let mut m = fresh();
        let draft: Draft = decode(&vars["article_draft"]).unwrap();
        let mut saved = json!(draft);
        saved["_approval_sha256"] = json!(approval(&m, &draft).unwrap());
        approved("book/ch/page", &mut fresh(), &saved.to_string()).unwrap();

        m.calculation_steps = calculation_steps::collect(&json!({
            "producers":{"grow":{"definition":{"start":10,
                "code":"unsigned grow(unsigned n) { unsigned y = n << 1; return y; }"}}}
        }));
        assert_eq!(m.calculation_steps.len(), 1);
        let deps = Dependencies::new();
        saved["_approval_sha256"] = json!(approval(&m, &draft).unwrap());
        saved["_blocks"] = json!({"dependencies":deps,"calculation_steps":m.calculation_steps});
        saved["_review_seal"] = json!(seal(&saved, &deps).unwrap());
        let mut restored = fresh();
        let (copy, _) = approved("book/ch/page", &mut restored, &saved.to_string()).unwrap();
        assert_eq!(render_article(&restored, &copy), render_article(&m, &draft));
        saved["_blocks"]["calculation_steps"][0]["steps"][0]["action"] = json!("另一种计算");
        assert!(approved("book/ch/page", &mut fresh(), &saved.to_string()).is_err());
        saved["_review_seal"] = json!(seal(&saved, &deps).unwrap());
        assert!(approved("book/ch/page", &mut fresh(), &saved.to_string()).is_err());
    }

    #[test]
    fn book_lock_excludes_another_process_but_not_another_book() {
        const CHILD: &str = "LATTE_TEST_PUBLICATION_LOCK_DIR";
        if let Some(dir) = std::env::var_os(CHILD) {
            let cwd = Path::new(&dir);
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(cwd.join(".latte/code2book/sample/publication.lock"))
                .unwrap();
            assert!(matches!(
                f.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            let _other = lock(cwd, "other").unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path(), "sample").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{}::book_lock_excludes_another_process_but_not_another_book",
                    module_path!().split_once("::").unwrap().1
                ),
            ])
            .env(CHILD, dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        drop(held);
        let _again = lock(dir.path(), "sample").unwrap();
    }

    #[test]
    fn first_publication_recognizes_pending_indexes_but_preserves_user_edits() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let book: Book = serde_json::from_value(json!({"schema_version":SCHEMA,"revision":"abc","format":"both",
            "outline":{"title":"分配","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行","chapters":[
            {"key":"ch","title":"入口","goal":"验证","articles":[{"key":"alloc","title":"分配","question":"返回多少？",
            "source":{"path":"a.c","symbol":"alloc","start":1,"end":1}}]}]}]}})).unwrap();
        let outline = "docs/books/demo/OUTLINE.md";
        initialize_pages(cwd, "demo", &book, outline).unwrap();
        let path = "docs/books/demo/chapters/ch/README.md";
        let manifest = cwd.join(page_manifest("demo"));
        let hashes: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        for file in [outline, path, "docs/books/demo/chapters/ch/index.html"] {
            assert_eq!(
                hashes[file],
                sha256(&std::fs::read(cwd.join(file)).unwrap())
            );
        }
        let pages = index_pages(cwd, "demo", &book, |_| true);
        guard_pages(cwd, "demo", &pages, Some(&book)).unwrap();
        std::fs::remove_file(manifest).unwrap();
        guard_pages(cwd, "demo", &pages, Some(&book)).unwrap();
        atomic_write(cwd, path, "保留我的目录").unwrap();
        assert!(
            guard_pages(cwd, "demo", &pages, Some(&book))
                .unwrap_err()
                .contains(path)
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join(path)).unwrap(),
            "保留我的目录"
        );
    }

    #[test]
    fn page_guard_requires_known_bytes_and_preserves_other_formats() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let md = "docs/books/book/README.md";
        let html = "docs/books/book/index.html";
        let pages = [
            (md.into(), "header A footer".into()),
            (html.into(), "html".into()),
        ];
        atomic_write(cwd, md, "header B footer").unwrap();
        assert!(guard_pages(cwd, "book", &pages, None).is_err());
        atomic_write(cwd, md, &pages[0].1).unwrap();
        let (path, data) = guard_pages(cwd, "book", &pages, None).unwrap();
        atomic_write(cwd, &path, &data).unwrap();
        atomic_write(cwd, html, "html").unwrap();
        let (_, md_only) = guard_pages(cwd, "book", &pages[..1], None).unwrap();
        assert_eq!(md_only, data);
        atomic_write(cwd, md, "header B footer").unwrap();
        assert!(
            guard_pages(cwd, "book", &pages, None)
                .unwrap_err()
                .contains(md)
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join(md)).unwrap(),
            "header B footer"
        );
        std::fs::remove_file(cwd.join(md)).unwrap();
        guard_pages(cwd, "book", &pages, None).unwrap();
    }

    #[test]
    fn export_rebuilds_the_same_local_callees_as_authoring() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let path = cwd.join("lib.rs");
        std::fs::write(&path, "fn run(){decode();}\nfn decode(){let _ = Some(1).unwrap_or(0);}").unwrap();
        git(cwd, &["add", "lib.rs"]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let book: Book = serde_json::from_value(json!({
            "schema_version":SCHEMA,"revision":rev.trim(),"format":"both","review_sources":{},
            "outline":{"title":"流程","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行",
            "chapters":[{"key":"sample","title":"示例","goal":"复现","articles":[{
                "key":"run","title":"启动","question":"调用 decode 做什么？",
                "coverage":{"stages":["entry"],"condition":"启动程序","observe":"检查 decode 的调用"},
                "source":{"path":"lib.rs","symbol":"run","start":1,"end":1}
            }]}]}]}
        })).unwrap();
        let wf = toml::from_str(include_str!("../../../config/workflows/code2book_write_article.toml")).unwrap();
        let topic = "book/sample/run";
        let (_, payload, _) = article_inputs(cwd, topic, &book, &wf).unwrap();
        std::fs::remove_file(path).unwrap();
        let restored = material(cwd, topic, &book).unwrap();
        assert_eq!(json!(restored.local_call_context), payload["local_call_context"]);
        assert!(payload["local_call_context"].to_string().contains("unwrap_or"));
    }

    fn review_fixture(cwd: &Path, plan: &[(&str, &[&str])]) -> (Book, Draft) {
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(cwd.join("a.c"), "int alloc(void) { return 64; }\n").unwrap();
        git(cwd, &["add", "a.c"]).unwrap();
        let rev = String::from_utf8(git(cwd, &["write-tree"]).unwrap()).unwrap();
        let articles: Vec<_> = plan.iter().map(|(key, deps)| json!({
            "key":key, "title":"分配", "question":"返回多少？", "write_after":deps,
            "source":{"path":"a.c","symbol":"alloc","start":1,"end":1}
        })).collect();
        let book: Book = serde_json::from_value(json!({
            "schema_version":SCHEMA,"revision":rev.trim(),"format":"both","review_sources":{},
            "outline":{"title":"分配","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行",
            "chapters":[{"key":"sample","title":"示例","goal":"复现","articles":articles}]}]}
        })).unwrap();
        let mut draft: Draft = decode(&article_repair::tests::fixture()["article_draft"]).unwrap();
        draft.notes = BTreeMap::from([(1, "核对源码与返回的结果是否一致".into())]);
        (book, draft)
    }

    #[test]
    fn memory_resume_checks_frozen_paragraph_without_backend_access() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let (book, _) = review_fixture(cwd, &[("start", &[]), ("middle", &[]), ("last", &[])]);
        let text = "返回多少？分配的结果是指针。";
        let mut receipt = json!({"recap":text, "_blocks":{
            "dependencies":{}, "paragraphs":{"version":1,"entries":{
                "recap":{"status":"accepted","content_sha256":sha256(text.as_bytes())}
            }}
        }});
        receipt["_review_seal"] = json!(seal(&receipt, &Dependencies::new()).unwrap());
        let path = published_draft("book", "sample", "start");
        atomic_write(cwd, &path, &encode(&receipt).unwrap()).unwrap();
        let frozen = json!({"_reading_memory":[{"key":"start",
            "recap":format!("已核验正文小结 · 分配 · {text}")}]});
        let check = |mut value: Value| recall::check_frozen(cwd, "book", &book, "last", &mut value);
        assert!(check(frozen.clone()));
        let mut injected = frozen.clone();
        injected["_reading_memory"][0]["recap"] = json!("任意外部文本");
        assert!(!check(injected));
        receipt["recap"] = json!("未经审核的新段落");
        assert!(verified_blocks(&receipt).unwrap());
        atomic_write(cwd, &path, &encode(&receipt).unwrap()).unwrap();
        assert!(!check(frozen));
    }

    #[test]
    fn callbacks_reach_only_the_verified_target_and_survive_resume() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let (book, draft) = review_fixture(cwd, &[
            ("start",&[]), ("parallel",&[]), ("middle",&["start"]), ("last",&["middle"]),
        ]);
        atomic_write(cwd, &book_store("book"), &encode(&book).unwrap()).unwrap();
        let wf: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        )).unwrap();
        let series = incremental_articles(cwd, "book").unwrap();
        let question = "返回的数值由谁决定？";
        let board = || board_book_context(cwd, "docs/books/book/OUTLINE.md").unwrap();
        for topic in &series.topics {
            let (id, ch, key) = article_ref(topic).unwrap();
            let (m, payload, inputs, _) = prepare_article(cwd, topic, &book, &wf).unwrap();
            let mut d = draft.clone();
            let ctx = m.callback_ctx.as_ref().unwrap();
            if key == "start" {
                assert!(!ctx.targets.contains_key("parallel"));
                assert!(ctx.targets.contains_key("last"));
                let mut item = callback::Followup { question:question.into(), answer:None, target:Some("parallel".into()) };
                assert!(ctx.check(&[item.clone()], "").is_err());
                item.target = Some("last".into());
                d.followups.push(item);
                d.followups.push(callback::Followup{question:"怎样观察其他函数的返回值？".into(), answer:None, target:None});
                d.followups.push(callback::Followup{question:"本篇已经解释了什么？".into(), answer:Some(d.explanation.clone()), target:None});
            }
            if key == "last" {
                assert_eq!(ctx.incoming.len(),1);
                assert_eq!(payload["callback_ctx"]["incoming"][0]["origin"], "start");
                assert!(payload["article_contract"]["upstream"]["recaps"].get("start").is_none());
                assert!(publish(cwd,id,&book,ch,key,&m,&d,&inputs,None,"absent").is_err());
                d.explanation = question.into();
                assert!(article_contract::check_submission(&d, &m).is_err());
                assert!(ctx.incoming[0].answer(&format!("{question}先留到后文。")).is_none());
                d.explanation.push_str("函数直接返回常量六十四。");
            } else {
                assert!(ctx.incoming.is_empty());
            }
            publish(cwd,id,&book,ch,key,&m,&d,&inputs,None,"absent").unwrap();
            if key == "start" {
                let (md,html) = render_article(&m,&d);
                assert!(md.contains(question) && html.contains(question));
                assert!(!md.contains("怎样观察其他函数"));
                let preview = export(cwd, "book/sample/start html").unwrap();
                let path = cwd.join(preview.strip_prefix("已导出 ").unwrap());
                let page = std::fs::read_to_string(&path).unwrap();
                assert!(page.contains(question) && !page.contains("<nav>"));
                assert!(export(cwd, "book/sample/last html").is_err());
                assert_eq!(export(cwd, "book/sample/start html").unwrap(), preview);
                std::fs::write(&path, "edited").unwrap();
                assert!(export(cwd, "book/sample/start html").is_err());
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
                let records=board();
                assert_eq!(records["questions"][0]["status"],"assigned");
                assert_eq!(records["questions"][1]["status"],"unassigned");
                assert_eq!(records["questions"][2]["target"],"start");
                assert_eq!(records["questions"][2]["answer"],d.explanation);
                assert_eq!(records["question_audit"]["assigned"],1);
            }
        }
        verify_series_prefix(cwd,"book",&series,4,&wf).unwrap();
        let before=board();
        assert_eq!(before["questions"][0]["status"],"verified");
        assert_eq!(before["question_audit"]["verified"],2);
        assert_eq!(before["question_audit"]["unassigned"],1);
        assert_eq!(before["questions"][0]["answer"],"函数直接返回常量六十四。");
        let path=cwd.join(published_draft("book","sample","middle"));
        let raw=std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path,format!("{raw}\n")).unwrap();
        let after=board();
        assert_eq!(after["questions"][0]["status"],"reopened");
        assert_eq!(after["question_audit"]["reopened"],1);
        assert!(after["questions"][0]["answer"].is_null());
        assert_eq!(before["questions"][0]["id"],after["questions"][0]["id"]);
        assert!(verify_series_prefix(cwd,"book",&series,4,&wf).is_err());
    }

    #[test]
    fn resume_verifies_each_predecessor_once_and_rejects_stale_branches() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let (book, draft) = review_fixture(cwd, &[
            ("root", &[]), ("left", &["root"]), ("right", &["root"]),
            ("join", &["left", "right"]), ("next", &["join"]),
        ]);
        atomic_write(cwd, &book_store("book"), &encode(&book).unwrap()).unwrap();
        let wf: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        )).unwrap();
        let series = incremental_articles(cwd, "book").unwrap();
        for topic in series.topics.iter().take(4) {
            let (id, chapter, key) = article_ref(topic).unwrap();
            let (material, _, inputs, _) = prepare_article(cwd, topic, &book, &wf).unwrap();
            publish(cwd, id, &book, chapter, key, &material, &draft, &inputs, None, "absent").unwrap();
        }
        let check = |count| verify_series_prefix(cwd, "book", &series, count, &wf);
        assert!(check(6).is_err());
        let mut reordered = incremental_articles(cwd, "book").unwrap();
        reordered.topics.swap(0, 1);
        assert!(verify_series_prefix(cwd, "book", &reordered, 2, &wf).is_err());
        check(4).unwrap();
        let path = cwd.join(published_draft("book", "sample", "left"));
        let original = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{original}\n")).unwrap();
        check(3).unwrap();
        assert!(check(4).unwrap_err().contains("join"));
        std::fs::write(&path, original).unwrap();
        check(4).unwrap();
        assert!(check(5).unwrap_err().contains("next"));
    }

    #[test]
    fn diamond_dependencies_use_only_current_verified_bytes_and_direct_recaps() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let (mut book, draft) = review_fixture(cwd, &[
            ("root", &[]), ("unrelated", &[]), ("left", &["root"]),
            ("right", &["root"]), ("leaf", &["left","right"]),
        ]);
        let path = |key| published_draft("book", "sample", key);
        for key in ["root", "left", "right"] {
            let topic = format!("book/sample/{key}");
            let m = material(cwd, &topic, &book).unwrap();
            publish(cwd, "book", &book, "sample", key, &m, &draft, "test", None, "absent").unwrap();
        }
        let (upstream, hashes) = check_upstream(cwd, "book", &book, "leaf").unwrap();
        assert_eq!(json!(upstream)["recaps"], json!({"left":draft.recap,"right":draft.recap}));
        assert_eq!(hashes, dependencies(cwd, "book", &book, "leaf").unwrap());
        assert_eq!(hashes.len(), 2);
        // The root still decodes to the same draft, but the reviewed bytes
        // changed. A subsequent pass must invalidate both direct consumers.
        let root = cwd.join(path("root"));
        let original = std::fs::read_to_string(&root).unwrap();
        std::fs::write(&root, format!("{original}\n")).unwrap();
        let error = check_upstream(cwd, "book", &book, "leaf").unwrap_err();
        assert!(error.contains("left"), "{error}");
        book.outline.parts[0].chapters[0].articles.swap(2, 3);
        let error = check_upstream(cwd, "book", &book, "leaf").unwrap_err();
        assert!(error.contains("right"), "{error}");
        std::fs::write(&root, original).unwrap();
        book.outline.parts[0].chapters[0].articles.swap(3, 4);
        assert!(check_upstream(cwd, "book", &book, "leaf").is_err());
    }

    #[test]
    fn historical_review_can_recover_but_cannot_feed_a_new_edition() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let (mut book, mut draft) = review_fixture(cwd, &[("first", &[])]);
        let mut child = book.outline.parts[0].chapters[0].articles[0].clone();
        child.key = "child".into();
        child.write_after = Some(vec!["first".into()]);
        let topic = "book/sample/first";
        let m = material(cwd, topic, &book).unwrap();
        draft.introduction = "上一章介绍了如何跟踪分配请求。".into();
        assert!(check_fields(&draft, &m).finish().is_ok());
        assert!(article_contract::check_submission(&draft, &m).unwrap_err().only_field("introduction"));
        let mut receipt = json!(draft);
        receipt["_approval_sha256"] = json!(approval(&m, &draft).unwrap());
        receipt["_write_inputs"] = json!("historical");
        receipt["_blocks"] = json!({"dependencies":{}});
        receipt["_review_seal"] = json!(seal(&receipt, &Dependencies::new()).unwrap());
        let mut damaged = receipt.clone();
        damaged.as_object_mut().unwrap().remove("_review_seal");
        assert!(check_seal(cwd, "book", &book, "first", &damaged).is_err());
        let pending = Pending { restore: None, topic: topic.into(), receipt };
        atomic_write(cwd, &journal("book"), &encode(&pending).unwrap()).unwrap();
        recover(cwd, "book", &book).unwrap();
        assert!(!cwd.join(journal("book")).exists());
        let export = Edition::assemble(cwd, "book", &book).err().unwrap_or_default();
        book.outline.parts[0].chapters[0].articles.push(child);
        let upstream = check_upstream(cwd, "book", &book, "child").err().unwrap_or_default();
        for error in [export, upstream] {
            assert!(error.contains(topic) && error.contains("introduction"), "{error}");
        }
    }

    #[test]
    fn article_preflight_and_interrupted_publication_are_recoverable() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        git(cwd, &["init", "-q"]).unwrap();
        std::fs::write(cwd.join("a.c"), "int alloc(void) { return 64; }\n").unwrap();
        git(cwd, &["add", "a.c"]).unwrap();
        git(
            cwd,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "test",
            ],
        )
        .unwrap();
        let rev = String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        let book:Book=serde_json::from_value(json!({"schema_version":SCHEMA,"revision":rev.trim(),"format":"both","review_sources":{},
            "outline":{"title":"分配","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[{"key":"alloc","title":"分配","question":"返回多少？验证：读取返回值","source":{"path":"a.c","symbol":"alloc","start":1,"end":1}}]}]}]}})).unwrap();
        let topic = "book/sample/alloc";
        atomic_write(cwd, &book_store("book"), &encode(&book).unwrap()).unwrap();
        let wf: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        let (_, mut inputs, _) = article_inputs(cwd, topic, &book, &wf).unwrap();
        let resume =
            |inputs: &Value| article_resume(cwd, topic, &wf, &encode(inputs).unwrap()).unwrap();
        assert_eq!(resume(&inputs), ArticleResume::PublicationChanged);
        inputs["_article_base"] = json!("absent");
        assert_eq!(resume(&inputs), ArticleResume::Continue);
        let mut stale = inputs.clone();
        stale["_write_inputs"] = json!("old policy");
        assert_eq!(resume(&stale), ArticleResume::Reload);
        let m = material(cwd, topic, &book).unwrap();
        let text = "核对源码与返回的结果是否一致";
        let draft=validate_draft(&json!({"terms":{"术语":"解释"},"notes":{"1":text},"introduction":text,"explanation":text,
            "example_input":text,"example_result":text,"example_reason":text,"recap":text,"self_check":text,"answer":text}).to_string(),&m).unwrap();
        let receipt = cwd.join(published_draft("book", "sample", "alloc"));
        let (md, html) = paths("book", "sample", "alloc");
        let index = cwd.join("docs/books/book/index.html");
        std::fs::create_dir_all(&index).unwrap();
        assert!(
            publish(
                cwd, "book", &book, "sample", "alloc", &m, &draft, "test", None, "absent"
            )
            .is_err()
        );
        assert!(!receipt.exists() && !cwd.join(&md).exists() && !cwd.join(&html).exists());
        std::fs::remove_dir(&index).unwrap();
        let mut saved = json!(draft);
        saved["_approval_sha256"] = json!(approval(&m, &draft).unwrap());
        let marker = journal("book");
        let pending = Pending {
            restore: None,
            topic: topic.into(),
            receipt: saved,
        };
        atomic_write(cwd, &marker, &encode(&pending).unwrap()).unwrap();
        let (hash_path, hashes) =
            guard_pages(cwd, "book", &[(md.clone(), "interrupted".into())], None).unwrap();
        atomic_write(cwd, &hash_path, &hashes).unwrap();
        atomic_write(cwd, &md, "interrupted").unwrap();
        recover(cwd, "book", &book).unwrap();
        assert!(receipt.is_file() && index.is_file() && !cwd.join(marker).exists());
        assert_eq!(resume(&inputs), ArticleResume::PublicationChanged);
        let (expected_md, expected_html) = render_article(&m, &draft);
        assert_eq!(std::fs::read_to_string(cwd.join(md)).unwrap(), expected_md);
        assert_eq!(
            std::fs::read_to_string(cwd.join(html)).unwrap(),
            expected_html
        );
        recover(cwd, "book", &book).unwrap();

        // The first page predates dependency seals. Independent legacy pages
        // still export, but changing one invalidates the dependent edition.
        let mut book = book;
        let articles = &mut book.outline.parts[0].chapters[0].articles;
        let mut child = articles[0].clone();
        child.key = "child".into();
        child.write_after = Some(vec!["alloc".into()]);
        articles.push(child);
        let child_m = material(cwd, "book/sample/child", &book).unwrap();
        let (_, _, inputs, _) = prepare_article(cwd, "book/sample/child", &book, &wf).unwrap();
        publish(
            cwd, "book", &book, "sample", "child", &child_m, &draft, &inputs, None, "absent",
        )
        .unwrap();
        Edition::assemble(cwd, "book", &book).unwrap();
        let mut leaf = book.outline.parts[0].chapters[0].articles[1].clone();
        leaf.key = "leaf".into();
        leaf.write_after = Some(vec!["child".into()]);
        book.outline.parts[0].chapters[0].articles.push(leaf);
        let upstream = json!(check_upstream(cwd, "book", &book, "leaf").unwrap().0);
        assert_eq!(upstream["recaps"], json!({"child":draft.recap}));
        assert_eq!(upstream["omitted"], json!([]));
        let base = article_base(cwd, "book", "sample", "alloc").unwrap();
        let mut changed = draft;
        changed.recap = "新的总结必须使旧的下游审阅失效".into();
        publish(
            cwd,
            "book",
            &book,
            "sample",
            "alloc",
            &m,
            &changed,
            "new-input",
            None,
            &base,
        )
        .unwrap();
        let accepted = std::fs::read(&receipt).unwrap();
        let retry = |inputs: &str, observed: &str| {
            publish(
                cwd, "book", &book, "sample", "alloc", &m, &changed, inputs, None, observed,
            )
        };
        retry("new-input", &base).unwrap();
        for stale in ["absent", &base] {
            assert_eq!(retry("other", stale).unwrap_err(), STALE_ARTICLE);
            assert_eq!(std::fs::read(&receipt).unwrap(), accepted);
            assert!(!cwd.join(journal("book")).exists());
        }
        assert!(
            check_upstream(cwd, "book", &book, "leaf")
                .unwrap_err()
                .contains("child")
        );
        let updated = json!(check_upstream(cwd, "book", &book, "child").unwrap().0);
        assert_eq!(updated["recaps"]["alloc"], changed.recap);
        book.outline.parts[0].chapters[0].articles.pop();
        assert!(
            Edition::assemble(cwd, "book", &book)
                .err()
                .unwrap()
                .contains("child")
        );
        let (_, _, current_inputs, policy) = prepare_article(cwd, "book/sample/child", &book, &wf).unwrap();
        assert!(
            !reuse(
                cwd,
                "book",
                &book,
                "sample",
                "child",
                &child_m,
                &current_inputs,
                &policy
            )
            .unwrap()
        );
        let last = article_base(cwd, "book", "sample", "alloc").unwrap();
        std::fs::remove_file(&receipt).unwrap();
        assert_eq!(
            publish(
                cwd,
                "book",
                &book,
                "sample",
                "alloc",
                &m,
                &changed,
                "new-input",
                None,
                &last
            )
            .unwrap_err(),
            STALE_ARTICLE
        );
        assert!(!receipt.exists());
        assert!(write_inputs(cwd, "book", &book, "child", &child_m, "policy").is_err());
    }

    #[test]
    fn numbered_review_requires_all_evidence_and_seals_the_original_bytes() {
        let raw = r#"{ "start_line": 17, "code": ["call();"], "revision": "fixed" }"#;
        let vars = std::collections::HashMap::from([
            ("material".to_string(), raw.to_string()),
            ("article_draft".to_string(), "draft text".to_string()),
        ]);
        let prompt = article_repair::number_prompt_source(raw, &format!("{raw} / draft text")).unwrap();
        let bind = |shown: &str| bind_article_review("VERDICT: PASS", shown, &vars, None);
        let receipt = bind(&prompt).unwrap();
        assert!(require_review(&receipt, raw, "draft text").is_ok());
        for token in ["fixed", "17", "call();", "draft text"] {
            assert!(bind(&prompt.replace(token, "changed")).is_err());
        }
    }

    #[test]
    fn only_a_pass_on_the_current_material_and_draft_authorizes_publication() {
        let vars = std::collections::HashMap::from([
            ("material".to_string(), "source snapshot".to_string()),
            ("article_draft".to_string(), "draft text".to_string()),
        ]);
        let prompt = "source snapshot / draft text";
        let pass = "VERDICT: PASS\n核验通过";
        let bound = bind_article_review(pass, prompt, &vars, None).unwrap();
        assert!(require_review(&bound, "source snapshot", "draft text").is_ok());
        let sources = BTreeSet::from([Source { path:"lib.h".into(), symbol:"take".into(),
            start: 5, end: 8, definition: None }]);
        let stamped = review_pass("source snapshot", "draft text", &sources).unwrap();
        assert_eq!(require_review(&stamped, "source snapshot", "draft text").unwrap(), sources);
        assert!(require_review(&stamped.replace("lib.h", "other.h"), "source snapshot", "draft text").is_err());
        assert!(require_review(stamped.lines().take(2).collect::<Vec<_>>().join("\n").as_str(),
            "source snapshot", "draft text").is_err());
        assert!(require_review(pass, "source snapshot", "draft text").is_err());
        assert!(require_review(&bound, "new source", "draft text").is_err());
        assert!(require_review(&bound, "source snapshot", "edited").is_err());
        assert!(bind_article_review(pass, "draft text", &vars, None).is_err());
        for invalid in [
            "VERDICT: REJECT",
            "VERDICT: PASS\nVERDICT: REJECT",
            "无结论",
        ] {
            let output = bind_article_review(invalid, prompt, &vars, None).unwrap_or_default();
            assert!(require_review(&output, "source snapshot", "draft text").is_err());
        }
    }

    #[tokio::test]
    async fn restore_requires_the_entire_sealed_set_of_pinned_direct_calls() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        git(root, &["init", "-q"]).unwrap();
        let code = "void release(void) {}\nvoid other(void) {}\nvoid run(void) { release(); finish(); close_file(); }\nvoid finish(void) {}\nvoid close_file(void) {}";
        std::fs::write(root.join("demo.c"), code).unwrap();
        git(root, &["add", "demo.c"]).unwrap();
        git(root, &["-c", "user.name=test", "-c", "user.email=test@example.com",
            "commit", "-qm", "fixture"]).unwrap();
        let rev = String::from_utf8(git(root, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        std::fs::write(root.join("demo.c"), "void release(void) { changed(); }").unwrap();
        let mut payload: Value = decode(&article_repair::tests::fixture()["material"]).unwrap();
        payload["revision"] = json!(rev.trim());
        payload["symbol"] = json!("run");
        payload["source_path"] = json!("demo.c");
        payload["start_line"] = json!(3);
        payload["code"] = json!(["void run(void) { release(); finish(); close_file(); }"]);
        payload["_write_inputs"] = json!("same");
        let source = json!({"path":"demo.c","symbol":"release","start":1,"end":1});
        let other = json!({"path":"demo.c","symbol":"other","start":2,"end":2});
        let signed = |sources: Value| {
            let mut receipt = json!({"_approval_sha256":"approved","_write_inputs":"same",
                "_blocks":{"review_sources":sources,"dependencies":{}}});
            receipt["_review_seal"] = json!(seal(&receipt, &Dependencies::new()).unwrap());
            receipt
        };
        let mut prior = signed(json!([source]));
        let restored = review_calls::restore(root, &prior, &payload).await.unwrap();
        let prompt = restored.prompt().unwrap();
        assert!(prompt.contains("void release(void) {}") && !prompt.contains("changed"));
        for rows in [json!([]), json!([source, source]), json!([source, other]), json!([other])] {
            assert!(review_calls::restore(root, &signed(rows), &payload).await.is_none());
        }
        // A later review may keep an earlier definition alongside two new ones.
        let finish = json!({"path":"demo.c","symbol":"finish","start":4,"end":4});
        let close = json!({"path":"demo.c","symbol":"close_file","start":5,"end":5});
        let accumulated = signed(json!([close, finish, source]));
        let complete = review_calls::restore(root, &accumulated, &payload).await.unwrap();
        assert_eq!(complete.sources().count(), 3);
        assert!(complete.prompt().unwrap().contains("void close_file(void) {}"));
        let missing = signed(json!([source, finish, other]));
        assert!(review_calls::restore(root, &missing, &payload).await.is_none());
        let mut tampered = accumulated;
        tampered["_blocks"]["review_sources"][2]["end"] = json!(2);
        assert!(review_calls::restore(root, &tampered, &payload).await.is_none());
        prior["_blocks"]["review_sources"][0]["start"] = json!(2);
        assert!(review_calls::restore(root, &prior, &payload).await.is_none());
        payload["_write_inputs"] = json!("new");
        assert!(review_calls::restore(root, &signed(json!([source])), &payload).await.is_none());
    }

    #[test]
    fn block_receipt_checks_the_original_seal_without_approving_stale_dependencies() {
        let deps = Dependencies::from([("upstream".into(), "before".into())]);
        let mut receipt = json!({"_approval_sha256":"approved","_write_inputs":"policy",
            "_blocks":{"notes":"v1","example":"v2","dependencies":deps}});
        receipt["_review_seal"] = json!(seal(&receipt, &deps).unwrap());
        assert!(verified_blocks(&receipt).unwrap());
        let current = Dependencies::from([("upstream".into(), "after".into())]);
        assert_ne!(receipt["_review_seal"], seal(&receipt, &current).unwrap());
        for key in ["notes", "example", "dependencies"] {
            let mut modified = receipt.clone();
            modified["_blocks"][key] = json!("changed");
            assert!(!verified_blocks(&modified).unwrap());
        }
        receipt.as_object_mut().unwrap().remove("_blocks");
        assert!(!verified_blocks(&receipt).unwrap());
    }

    #[test]
    fn callback_note_migration_only_reuses_authenticated_prose() {
        check_note_migration(false);
        check_note_migration(true);
    }

    fn check_note_migration(previous_callbacks: bool) {
        let vars = article_repair::tests::fixture();
        let wf: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        )).unwrap();
        let step = wf.steps.iter().find(|s| s.id == "write").unwrap();
        let mut old: Value = decode(&vars["material"]).unwrap();
        old["symbol"] = json!("dispatch");
        old["code"] = json!([
            "static inline void *", "dispatch(size_t n, void *(slow)(size_t)) {",
            "if (ready() && !initialized()) {", "return slow(n);", "}",
            "state_t *ptr = fetch(false);", "if (unlikely((n > MAX) || ptr == NULL)) {",
            "return slow(n);", "}"
        ]);
        old["code"].as_array_mut().unwrap().push(json!(r#"TRACE("allocator.start", "bytes: %zu", n);"#));
        old["macro_candidates"] = json!([{"call_lines":[51],
            "source":{"path":"a.h","symbol":"TRACE","start":5,"end":5},
            "code":["#define TRACE(key, ...) emit(key, __VA_ARGS__)"]}]);
        old["callback_ctx"] = json!({"targets":{}, "incoming":[{
            "id":"a","origin":"entry","title":"入口",
            "question":"在 dispatch 里，什么条件会让程序走到第 45 行，调用 slow？"
        }]});
        old["article_contract"] = json!({"article":"book/ch/lesson"});
        let m: Material = decode(&old.to_string()).unwrap();
        let plan = article_batches::note_plan(&m);
        assert_eq!(plan.fixed.len(), 7);
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        draft.notes = plan.lines.iter().map(|&line| (line, "手写的原始讲解".into())).collect();
        if previous_callbacks {
            let mut fixed = plan.fixed.clone();
            assert!(fixed.remove(&51).is_some());
            old["article_contract"]["read_only_note_lines"] = json!(fixed.keys().collect::<Vec<_>>());
            draft.notes.extend(fixed);
        }
        draft.explanation = callback::guard::opening(&m).unwrap();
        let deps = Dependencies::new();
        let mut receipt = json!(draft);
        receipt["_write_inputs"] = json!(input_digest("book", "lesson", &m, "old", &deps).unwrap());
        receipt["_approval_sha256"] = json!(approval(&m, &draft).unwrap());
        receipt["_blocks"] = article_batches::signatures(&old, &draft, step).unwrap();
        receipt["_blocks"]["dependencies"] = json!(deps);
        receipt["_blocks"]["paragraphs"] = article_blocks::receipts(&receipt, &draft, &m).unwrap();
        receipt["_review_seal"] = json!(seal(&receipt, &deps).unwrap());
        let mut current = old.clone();
        current["article_contract"]["read_only_note_lines"] = json!(plan.fixed.keys().collect::<Vec<_>>());
        let seed = |r:&Value, p:&Value| article_batches::review_seed(r, p, step, &p.to_string(), None);
        let mut expected = draft.clone();
        expected.notes.extend(plan.fixed.clone());
        article_contract::check_submission(&expected, &m).unwrap();
        let Some(migration::Seed::Draft(raw)) = seed(&receipt, &current) else {
            panic!("expected a new review of the unchanged prose")
        };
        assert_eq!(decode::<Value>(&raw).unwrap(), json!(expected));
        for key in ["_review_seal", "explanation", "_approval_sha256"] {
            let mut changed = receipt.clone();
            changed[key] = json!("changed");
            assert!(seed(&changed, &current).is_none());
        }
        current["question"] = json!("另一个问题");
        assert!(seed(&receipt, &current).is_none());
    }

    #[test]
    fn pruned_exit_reuses_only_verified_text_and_never_its_verdict() {
        let vars = article_repair::tests::fixture();
        let wf: crate::workflow::WorkflowDef = toml::from_str(include_str!(
            "../../../config/workflows/code2book_write_article.toml"
        ))
        .unwrap();
        let step = wf.steps.iter().find(|s| s.id == "write").unwrap();
        let mut original: Value = decode(&vars["material"]).unwrap();
        original["article_contract"] = json!({"article":"book/ch/child"});
        original["calculation_steps"] = json!([{"function":"alloc","steps":[],"definition":{
            "start":40,"end":45,"returns":[43],"decisions":[{
                "callee":"load","call_line":42,"flag":"ready","guard_line":43,
                "equals":false,"return_line":43,"returned":"NULL",
                "assignment":{"result":"value","end":42,"position":1,"null_exit":[
                    {"path":"load.c","symbol":"load","line":90,"returned":91,"parameter":"ok",
                     "other_exits":[{"line":80,"value":false,"returned":81,"result":"NULL"},
                     {"line":83,"value":true,"returned":84,"result":"item"}]}
                ]}
            }]
        }}]);
        let old: Material = decode(&original.to_string()).unwrap();
        let deps = Dependencies::new();
        let digest = |m: &Material| input_digest("book", "child", m, "policy", &deps).unwrap();
        original["_write_inputs"] = json!(digest(&old));
        let mut current = original.clone();
        let exits =
            "/calculation_steps/0/definition/decisions/0/assignment/null_exit/0/other_exits";
        current
            .pointer_mut(exits)
            .unwrap()
            .as_array_mut()
            .unwrap()
            .remove(0);
        current["_write_inputs"] = json!(digest(&decode(&current.to_string()).unwrap()));
        let signed = |draft: &Draft| {
            let mut receipt = json!(draft);
            receipt["_write_inputs"] = original["_write_inputs"].clone();
            receipt["_approval_sha256"] = json!(approval(&old, draft).unwrap());
            receipt["_blocks"] = article_batches::signatures(&original, draft, step).unwrap();
            receipt["_blocks"]["dependencies"] = json!(deps);
            receipt["_blocks"]["evidence"]["full"] = json!(sha256(b"policy"));
            receipt["_blocks"]["calculation_steps"] = original["calculation_steps"].clone();
            receipt["_blocks"]["paragraphs"] =
                article_blocks::receipts(&receipt, draft, &old).unwrap();
            receipt["_review_seal"] = json!(seal(&receipt, &deps).unwrap());
            receipt
        };
        let seed =
            |r: &Value, p: &Value| article_batches::review_seed(r, p, step, &p.to_string(), None);
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        let receipt = signed(&draft);
        let Some(migration::Seed::Draft(text)) = seed(&receipt, &current) else {
            panic!("expected a fresh review")
        };
        assert_eq!(decode::<Value>(&text).unwrap(), json!(draft));
        for key in ["_review_seal", "_approval_sha256", "explanation"] {
            let mut changed = receipt.clone();
            changed[key] = json!("changed");
            assert!(seed(&changed, &current).is_none());
        }
        let mut changed = current.clone();
        changed["_write_inputs"] = json!("changed");
        assert!(seed(&receipt, &changed).is_none());
        let mut changed = current.clone();
        changed.pointer_mut(exits).unwrap()[0]["line"] = json!(85);
        changed["_write_inputs"] = json!(digest(&decode(&changed.to_string()).unwrap()));
        assert!(seed(&receipt, &changed).is_none());
        for ranges in ["第 80 至 81 行或第 90 至 91 行", "第 90 至 91 行或第 80 至 81 行"] {
            draft.explanation = format!("执行到 load.c {ranges}时先把 *ok 设为 false。");
            let Some(migration::Seed::Draft(text)) = seed(&signed(&draft), &current) else {
                panic!("equivalent citations should only need a fresh review")
            };
            let mut expected = json!(draft);
            expected["explanation"] = json!("执行到 load.c 第 90 至 91 行时先把 *ok 设为 false。");
            assert_eq!(decode::<Value>(&text).unwrap(), expected);
        }
        draft.explanation = "执行到 load.c 第 80 至 81 行或第 83 至 84 行时先把 *ok 设为 false。".into();
        assert!(matches!(seed(&signed(&draft),&current),Some(migration::Seed::Repair(_))));
        draft.explanation = "先检查输入。第 80 行写回了一个标志。最后核对结果。".into();
        let Some(migration::Seed::Repair(patch)) = seed(&signed(&draft), &current) else {
            panic!("expected repair only for the stale citation")
        };
        let (repair, feedback) = *patch;
        assert_eq!(article_repair::targets(&feedback).unwrap(), ["explanation"]);
        let edit =
            |value: &str| {
                repair.apply(&json!({
            "base":repair.binding().base, "changes":[{"target":"explanation","value":value}]
        }).to_string())
            };
        assert!(edit("第 79 至 82 行写回标志。").is_err());
        assert!(edit("第 81 行写回标志。").is_err());
        assert!(edit("改写开头。替换解释。").is_err());
        let next: Draft = decode(&edit("根据当前分支判断是否提前返回。").unwrap()).unwrap();
        assert_eq!(
            next.explanation,
            "先检查输入。根据当前分支判断是否提前返回。最后核对结果。"
        );
        draft.explanation = "这里分配 80 字节。".into();
        assert!(seed(&signed(&draft), &current).is_none());
    }

    #[test]
    fn rebind_requires_the_original_approved_inputs_and_same_dependency_keys() {
        let vars = article_repair::tests::fixture();
        let m: Material = decode(&vars["material"]).unwrap();
        let original = Dependencies::from([("upstream".into(), "old".into())]);
        let current = Dependencies::from([("upstream".into(), "new".into())]);
        let inputs = input_digest("book", "child", &m, "review-v1", &original).unwrap();
        let mut receipt = json!({
            "_blocks":{"dependencies":original},
            "_approval_sha256":"approved",
            "_write_inputs":inputs,
        });
        receipt["_review_seal"] = json!(seal(&receipt, &original).unwrap());
        let eligible = |record: &Value, policy: &str, deps: &Dependencies| {
            can_rebind(record, "book", "child", &m, policy, deps).unwrap()
        };
        assert!(eligible(&receipt, "review-v1", &current));
        assert!(!eligible(&receipt, "review-v2", &current));
        assert!(!eligible(&receipt, "review-v1", &Dependencies::new()));
        assert!(!eligible(&receipt, "review-v1", &Dependencies::from([("other".into(), "new".into())])));
        receipt["_blocks"]["dependencies"]["upstream"] = json!("edited");
        assert!(!eligible(&receipt, "review-v1", &current));
    }

    #[test]
    fn old_field_errors_allow_repair_but_not_reuse_or_tampering() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let book: Book = serde_json::from_value(json!({
            "schema_version":SCHEMA,"revision":"abc","format":"md","review_sources":{},
            "outline":{"title":"分配","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行",
                "chapters":[{"key":"sample","title":"示例","goal":"复现","articles":[
                    {"key":"first","title":"示例","question":"验证什么","write_after":[],
                     "source":{"path":"a.c","symbol":"alloc","start":42,"end":43}}
                ]}]}]}
        })).unwrap();
        let vars = article_repair::tests::fixture();
        let m: Material = decode(&vars["material"]).unwrap();
        let mut draft: Draft = decode(&vars["article_draft"]).unwrap();
        draft.recap = "小结".into();
        assert!(check_fields(&draft, &m).only_field("recap"));
        let mut receipt = json!(draft);
        receipt["_blocks"] = json!({"dependencies":{}});
        receipt["_write_inputs"] = json!("same");
        receipt["_approval_sha256"] = json!(approval(&m, &draft).unwrap());
        receipt["_review_seal"] = json!(seal(&receipt, &Dependencies::new()).unwrap());
        let path = published_draft("book", "sample", "first");
        atomic_write(cwd, &path, &compact(&receipt).unwrap()).unwrap();
        let base = || verified_base(cwd, "book", &book, "sample", "first", &m, "same", None);
        assert!(base().unwrap().is_some());
        assert!(reusable_draft(cwd, "book", &book, "sample", "first", &m, "same", None).unwrap().is_none());
        receipt["recap"] = json!("修改后的结论没有签名");
        atomic_write(cwd, &path, &compact(&receipt).unwrap()).unwrap();
        assert!(base().is_err());
    }

    #[test]
    fn incremental_writing_tracks_explicit_dependencies_and_policy() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        let article = |key: &str, deps: Vec<&str>| json!({"key":key,"title":"示例","question":"验证什么","write_after":deps,"source":{"path":"a.c","symbol":"alloc","start":1,"end":1}});
        let book:Book=serde_json::from_value(json!({"schema_version":SCHEMA,"revision":"abc","format":"md","review_sources":{},
            "outline":{"title":"分配","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行","chapters":[{"key":"sample","title":"示例","goal":"复现",
            "articles":[article("first",vec![]),article("second",vec!["first"]),article("third",vec![])]}]}]}})).unwrap();
        let mut m:Material=serde_json::from_value(json!({"revision":"abc","title":"分配","question":"分配多少",
            "chapter_goal":"观察","previous":[],"code":["alloc()"],"start_line":1,"source_path":"a.c","symbol":"alloc"})).unwrap();
        let signature =
            |key, policy, m: &Material| write_inputs(cwd, "book", &book, key, m, policy).unwrap();
        atomic_write(cwd, &published_draft("book", "sample", "first"), "original").unwrap();
        let downstream = signature("second", "v1", &m);
        let independent = signature("third", "v1", &m);
        atomic_write(cwd, &published_draft("book", "sample", "first"), "changed").unwrap();
        assert_ne!(downstream, signature("second", "v1", &m));
        assert_eq!(independent, signature("third", "v1", &m));
        assert_ne!(independent, signature("third", "v2", &m));
        m.code.push("return 1;".into());
        assert_ne!(independent, signature("third", "v1", &m));
    }

    #[test]
    fn offline_navigation_ignores_code_and_rejects_missing_or_cross_format_links() {
        let root = "docs/books/test";
        let md = format!("{root}/README.md");
        let html = format!("{root}/index.html");
        let mut edition = Edition {
            pages: vec![
                (md, "# 书\n````rust\n[x](missing)\n````\n".into()),
                (html, page("书", "<a href=\"index.html\">首页</a>")),
            ],
            ..Default::default()
        };
        assert!(edition.validate(root, Format::Both).is_ok());
        edition.pages[1].1 = page("书", "<a href=\"README.md\">错误格式</a>");
        assert!(edition.validate(root, Format::Both).is_err());
        edition.pages.pop();
        edition.pages[0].1.push_str("[遗失](../test2/README.md)");
        assert!(edition.validate(root, Format::Md).is_err());
    }

    #[test]
    fn missing_outline_records_retry_without_writing_public_pages() {
        let dir = tempfile::tempdir().unwrap();
        assert!(export(dir.path(), "sample html").is_err());
        let raw =
            std::fs::read_to_string(dir.path().join(".latte/code2book/sample/exports/html.json"))
                .unwrap();
        let status: Value = decode(&raw).unwrap();
        assert_eq!(status["status"], "failed");
        assert_eq!(status["retry"], "/book-export sample html");
        assert!(!dir.path().join("docs").exists());
    }
}
