//! Human revisions are separate from machine-approved publication receipts.
use super::*;
use std::io::Read;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    base: String,
    version: u64,
    status: String,
    note: String,
    markdown: String,
}

pub fn manuscript(
    cwd: &Path,
    book: &str,
    chapter: &str,
    article: &str,
    edit: Option<Revision>,
) -> Result<Value, String> {
    if ![book, chapter, article].iter().all(|s| key(s)) {
        return Err("无效篇目标识".into());
    }
    let saved: Book = board_context::read(cwd, &book_store(book))?.ok_or("大纲不存在")?;
    if !saved
        .outline
        .parts
        .iter()
        .flat_map(|p| &p.chapters)
        .any(|c| c.key == chapter && c.articles.iter().any(|a| a.key == article))
    {
        return Err("篇目不属于本章".into());
    }
    let _guard = if edit.is_some() {
        Some(publication::lock(cwd, book)?)
    } else {
        None
    };
    locked(cwd, book, chapter, article, edit)
}

fn locked(
    cwd: &Path,
    book: &str,
    chapter: &str,
    article: &str,
    edit: Option<Revision>,
) -> Result<Value, String> {
    let mut original = String::new();
    board_context::open(cwd, &paths(book, chapter, article).0)?
        .ok_or("正文尚未生成")?
        .take(1048577)
        .read_to_string(&mut original)
        .map_err(|e| e.to_string())?;
    if original.len() > 1048576 {
        return Err("正文超过 1 MiB".into());
    }
    let base = publication::sha256(original.as_bytes());
    // An updated original starts a new revision stream. Old work remains on disk.
    let path = format!(".latte/code2book/{book}/manual/{chapter}/{article}/{base}.json");
    let mut current: Revision = board_context::read(cwd, &path)?.unwrap_or_else(|| Revision {
        base: base.clone(),
        version: 0,
        status: "draft".into(),
        note: String::new(),
        markdown: original.clone(),
    });
    if current.base != base {
        return Err("修订稿版本不匹配".into());
    }
    if let Some(mut incoming) = edit {
        check_edit(&current, &incoming)?;
        incoming.version = incoming.version.checked_add(1).ok_or("版本号溢出")?;
        atomic_write(
            cwd,
            &path,
            &serde_json::to_string(&incoming).map_err(|e| e.to_string())?,
        )?;
        current = incoming;
    }
    Ok(json!({"original":original,"revision":current}))
}

fn check_edit(current: &Revision, incoming: &Revision) -> Result<(), String> {
    if incoming.base != current.base || incoming.version != current.version {
        return Err("原文或修订稿已有变化，请先下载本地修改再重新打开".into());
    }
    if !matches!(incoming.status.as_str(), "draft" | "revise" | "accepted")
        || incoming.markdown.trim().is_empty()
        || incoming.markdown.contains('\0')
        || incoming.markdown.len() > 1048576
        || incoming.note.chars().count() > 2000
        || (incoming.status == "revise" && incoming.note.trim().is_empty())
    {
        return Err("请检查正文和审核状态，要求修改时须填写意见".into());
    }
    Ok(())
}

#[test]
fn revision_rejects_stale_or_invalid_reviews() {
    let make = || Revision {
        base: "source".into(),
        version: 2,
        status: "draft".into(),
        markdown: "原文".into(),
        note: String::new(),
    };
    let mut edit = make();
    edit.status = "revise".into();
    assert!(check_edit(&make(), &edit).is_err());
    edit.note = "先解释输入".into();
    assert!(check_edit(&make(), &edit).is_ok());
    edit.version = 1;
    assert!(check_edit(&make(), &edit).is_err());
    edit.version = 2;
    edit.base = "other".into();
    assert!(check_edit(&make(), &edit).is_err());
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditorialAction {
    CheckSourceClaims { revision: String, snapshot: String, model: String, fact: Option<String> },
    SaveSectionEdit { snapshot:String, condition:Option<String>, explanation:String },
    SourceInventory { revision: String },
    RepairComprehension { auditor: Option<String>, snapshot: String, claim_snapshot: Option<String>, model: String, teacher: String, step: String, #[serde(default)] item: String, #[serde(default)] field: String, draft: Option<Value> },
    PreviewWholeEdit { snapshot:String, model:String, field:String, novice:Option<String> },
    WholeReading { snapshot: String, model: String },
    ComprehensionHistory { snapshot: String },
    CheckComprehension { snapshot: String, model: String, teacher: String, #[serde(default)] regrade: bool },
    CheckReadiness { snapshot: String, model: String },
    ReviseCheck { question: usize, snapshot: String, target: String, check: String, model: String, draft: Option<Value> },
    AuditSource { question: usize, snapshot: String, target: String, model: String },
    SplitQuestion { question: usize, snapshot: String, model: String },
    AssessAnswer { question: usize, snapshot: String, target: Option<String>, model: String },
    AssignQuestion { question: usize, snapshot: String },
    ReviewAnswer { question: usize, snapshot: String, target: String, version: String, quote: String },
    CancelQuestion { question: usize, snapshot: String },
    RouteQuestions { snapshot: String, model: String },
    BlindRead { snapshot: String, model: String },
    Review {
        base: String,
        version: u64,
        model: String,
    },
    Publish {
        base: String,
        version: u64,
        token: String,
    },
}

struct Candidate {
    book: Book,
    material: Material,
    draft: Draft,
    inputs: String,
    original_receipt: String,
    proof: Value,
    digest: String,
    evidence: Value,
    review_path: String,
    impact: lifecycle::Queue,
    packet: Value,
    echoes: BTreeSet<String>,
    dependency_version: String,
}

// Only delimited reader text may change. Rebuild the typed draft rather than
// trusting arbitrary Markdown as a publication page or a machine receipt.
fn apply_edit(
    original: &str,
    edited: &str,
    m: &Material,
    d: &mut Draft,
) -> Result<Vec<Value>, String> {
    let mut rebuilt = original.to_string();
    let mut changed = Vec::new();
    for paragraph in article_blocks::published_sections(d, m)
        .into_iter()
        .flat_map(|(_, p)| p)
    {
        let Some(id) = paragraph.id else { continue };
        let start = format!("<!-- latte:block {id} -->\n");
        let body = |text: &str| -> Result<String, String> {
            let (_, rest) = text
                .split_once(&start)
                .ok_or_else(|| format!("请保留 {id} 段落标记"))?;
            let (value, _) = rest
                .split_once("\n<!-- latte:end -->")
                .ok_or("段落结束标记缺失")?;
            Ok(value.to_string())
        };
        let old = body(original)?;
        let new = body(edited)?;
        if new == old {
            continue;
        }
        if new.contains("<!--") || new.contains('\r') {
            return Err("正文不能包含内部标记".into());
        }
        let value = new
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&amp;", "&")
            .replace("\n\n", "\n");
        let value = |prefix: &str| {
            value
                .strip_prefix(prefix)
                .map(str::to_owned)
                .ok_or_else(|| format!("请保留 {id} 开头的「{prefix}」"))
        };
        match id.as_str() {
            "introduction" => d.introduction = value("")?,
            "explanation" => d.explanation = value("")?,
            "recap" => d.recap = value("")?,
            "self_check" => d.self_check = value("问题：")?,
            "answer" => d.answer = value("答案：")?,
            "example_input" => d.example_input = value("输入：")?,
            "example_result" => d.example_result = value("预期结果：")?,
            "example_reason" => {
                d.example_reason = value(if m.experiment.is_some() {
                    "解释："
                } else {
                    "推演："
                })?
            }
            _ => {
                let (term, meaning) = d
                    .terms
                    .iter_mut()
                    .find(|(k, _)| id == format!("terms.{}", publication::sha256(k.as_bytes())))
                    .ok_or("未知段落")?;
                *meaning = value(&format!("{term}："))?;
            }
        }
        rebuilt = rebuilt.replacen(&format!("{start}{old}"), &format!("{start}{new}"), 1);
        changed.push(json!({"field":id,"before":old,"after":new}));
    }
    if rebuilt != edited {
        return Err("只能编辑 latte:block 与 latte:end 之间的正文。请保留标题、源码、行号、图解和段落标记。".into());
    }
    Ok(changed)
}

fn candidate(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    base: &str,
    version: u64,
) -> Result<Candidate, String> {
    let reference = format!("{id}/{ch}/{key}");
    let book = load_locked(cwd, id)?;
    publication::recover(cwd, id, &book)?;
    lifecycle::require_ready(cwd, id, &book, key)?;
    let saved = manuscript(cwd, id, ch, key, None)?;
    let rev: Revision =
        serde_json::from_value(saved["revision"].clone()).map_err(|e| e.to_string())?;
    if rev.base != base || rev.version != version || version == 0 || rev.status == "revise" {
        return Err("请先保存当前修订并处理退修意见，再重新复审".into());
    }
    let workflow = crate::workflow::load_workflow(ARTICLE_WORKFLOW, cwd)?;
    let (material, payload, inputs, policy) = prepare_article(cwd, &reference, &book, &workflow)?;
    let raw = publication::read_regular(cwd, &published_draft(id, ch, key))?
        .ok_or("缺少已发布的结构化正文")?;
    let prior: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if !publication::verified_blocks(&prior)? {
        return Err("原始验收记录无效，请重新生成文章".into());
    }
    let mut draft: Draft = serde_json::from_value(prior.clone()).map_err(|e| e.to_string())?;
    let original = saved["original"].as_str().ok_or("原文缺失")?;
    let changed = apply_edit(original, &rev.markdown, &material, &mut draft)?;
    article_contract::check_submission(&draft, &material).map_err(|f| f.reason())?;
    callback::check_body(&material, &draft.followups, &draft.explanation)?;
    let original_receipt = publication::sha256(&raw);
    let mut proof = json!({"evidence":policy.evidence()});
    teaching::record(&payload,&draft,&mut proof);
    if let Some(keys) = prior["_blocks"].get("memory_sources") {
        proof["memory_sources"] = keys.clone();
    }
    let mut sources = BTreeMap::new();
    for (i, line) in material.code.iter().enumerate() {
        sources.insert(format!("L{}", material.start_line + i), line.clone());
    }
    let evidence = json!({"article":reference,"changed":changed,"sources":sources,"draft":draft,
        "prerequisites":payload["article_contract"]["upstream"],
        "recheck_upstream":lifecycle::recheck_inputs(cwd,id,&book,key)?,
        "callbacks":payload["callback_ctx"],"supporting":material.supporting_evidence,
        "question":material.question,"revision":book.revision});
    // Only the two local exercise fields are outside the downstream contract.
    // Bind to the original accepted draft; never waive a queued recheck.
    let pending = lifecycle::queue(cwd, id)?;
    let local = !pending.contains_key(key)
        && changed
            .iter()
            .all(|delta| matches!(delta["field"].as_str(), Some("self_check" | "answer")))
        && publication::verified_base(cwd, id, &book, ch, key, &material, &inputs, None)?.is_some();
    let echoes = knowledge::echoes(cwd, id, &book, key, &evidence["changed"])?;
    if !echoes.is_empty() {
        proof["echoes"] = json!(echoes);
    }
    let impact = if local {
        if let Some(old) = prior["_blocks"].get("knowledge") {
            proof["knowledge"] = old.clone();
        }
        proof["dependency_version"] = json!(publication::dependency_version(&raw));
        lifecycle::Queue::new()
    } else {
        lifecycle::scoped(cwd, id, &book, key, &BTreeSet::new(), &echoes)?
    };
    let packet = if !local
        && !pending.contains_key(key)
        && !impact.is_empty()
        && publication::verified_base(cwd, id, &book, ch, key, &material, &inputs, None)?.is_some()
    {
        knowledge::packet(
            cwd,
            id,
            &book,
            key,
            &impact,
            &evidence["changed"],
            &payload["point_plan"],
        )?
    } else {
        Value::Null
    };
    let digest = publication::sha256(
        compact(&(
            &inputs,
            &original_receipt,
            &rev,
            &evidence,
            &impact,
            &pending,
            &local,
            &packet,
            &echoes,
        ))?
        .as_bytes(),
    );
    let review_path = format!(".latte/code2book/{id}/manual/{ch}/{key}/{base}.review.json");
    Ok(Candidate {
        book,
        material,
        draft,
        inputs,
        original_receipt,
        proof,
        digest,
        evidence,
        review_path,
        impact,
        packet,
        echoes,
        dependency_version: publication::dependency_version(&raw),
    })
}

pub async fn editorial_action(
    cwd: &Path,
    resolver: &crate::model_resolver::ModelResolver,
    id: &str,
    ch: &str,
    key_: &str,
    action: EditorialAction,
) -> Result<Value, String> {
    if ![id, ch, key_].iter().all(|s| key(s)) {
        return Err("无效篇目标识".into());
    }
    let prepare = |base: &str, version| candidate(cwd, id, ch, key_, base, version);
    match action {
        EditorialAction::CheckSourceClaims { revision, snapshot, model, fact } =>
            source_inventory::claims::run(cwd,resolver,id,ch,key_,&revision,&snapshot,&model,fact.as_deref()).await,
        EditorialAction::SaveSectionEdit {snapshot,condition,explanation} => section_review::save(cwd,id,ch,key_,&snapshot,section_review::Edit{condition,explanation}),
        EditorialAction::SourceInventory { revision } => source_inventory::view(cwd,id,ch,key_,&revision),
        EditorialAction::PreviewWholeEdit {snapshot,model,field,novice} => reader::comprehension::whole::preview(cwd,resolver,id,ch,key_,&snapshot,&model,&field,novice.as_deref()).await,
        EditorialAction::WholeReading {snapshot,model} => reader::comprehension::whole::run(cwd,resolver,id,ch,key_,&snapshot,&model).await,
        EditorialAction::RepairComprehension { auditor,snapshot,claim_snapshot,model,teacher,step,item,field,draft } => {
            reader::comprehension::repair(cwd,resolver,id,ch,key_,&snapshot,&model,&teacher,&step,&item,&field,draft,claim_snapshot.as_deref(),auditor.as_deref()).await
        }
        EditorialAction::ComprehensionHistory { snapshot } =>
            reader::comprehension::history(cwd, id, ch, key_, &snapshot),
        EditorialAction::CheckComprehension { snapshot, model, teacher, regrade } => {
            reader::comprehension::run(cwd,resolver,id,ch,key_,&snapshot,&model,&teacher,regrade).await
        }
        EditorialAction::CheckReadiness { snapshot, model } => {
            reader::readiness::run(cwd,resolver,id,ch,key_,&snapshot,&model).await
        }
        EditorialAction::ReviseCheck { question, snapshot, target, check, model, draft } => {
            reader::plans::facts::run(cwd, resolver, id, ch, key_, question, &snapshot, &target, &model, Some((&check, draft.as_ref()))).await
        }
        EditorialAction::AuditSource { question, snapshot, target, model } => {
            reader::plans::facts::run(cwd, resolver, id, ch, key_, question, &snapshot, &target, &model, None).await
        }
        EditorialAction::SplitQuestion { question, snapshot, model } => {
            reader::plans::breakdown::run(cwd, resolver, id, ch, key_, question, &snapshot, &model).await
        }
        EditorialAction::AssessAnswer { question, snapshot, target, model } => {
            reader::plans::assessment::run(cwd, resolver, id, ch, key_, question, target.as_deref(), &snapshot, &model).await
        }
        EditorialAction::AssignQuestion { .. } | EditorialAction::ReviewAnswer { .. }
        | EditorialAction::CancelQuestion { .. } => {
            reader::plans::update(cwd, id, ch, key_, action)
        }
        EditorialAction::RouteQuestions { snapshot, model } => {
            reader::triage::run(cwd, resolver, id, ch, key_, &snapshot, &model).await
        }
        EditorialAction::BlindRead { snapshot, model } => {
            reader::supplement::run(cwd, resolver, id, ch, key_, &snapshot, &model).await
        }
        EditorialAction::Review {
            base,
            version,
            model,
        } => {
            let mut item = {
                let _lock = publication::lock(cwd, id)?;
                prepare(&base, version)?
            };
            // No file lock is held while a remote model is running.
            let (verdict, mut comparison) = tokio::join!(
                semantic::technical_review(resolver, &model, &item.evidence),
                semantic::compare_points(resolver, &model, &item.packet)
            );
            let verdict = verdict?;
            let _lock = publication::lock(cwd, id)?;
            let fresh = prepare(&base, version)?;
            if fresh.digest != item.digest {
                return Err("复审过程中内容有变，请重新复审".into());
            }
            if !comparison.is_null() {
                comparison["base"] = json!(item.original_receipt);
                let exempt = serde_json::from_value(comparison["exempt"].clone())
                    .map_err(|e| e.to_string())?;
                item.impact = lifecycle::scoped(cwd, id, &item.book, key_, &exempt, &item.echoes)?;
            }
            let token = publication::sha256(
                compact(&(&item.digest, &model, &verdict, &comparison))?.as_bytes(),
            );
            let clear = verdict["label"] == "clear";
            item.proof = json!({"digest":item.digest,"model":model,"verdict":verdict,"comparison":comparison,"token":token});
            atomic_write(cwd, &item.review_path, &encode(&item.proof)?)?;
            Ok(
                json!({"verdict":verdict,"token":clear.then_some(token),"impact":item.impact,"comparison":comparison,
                    "changes":item.evidence["changed"],"local":fresh.proof.get("dependency_version").is_some()}),
            )
        }
        EditorialAction::Publish {
            base,
            version,
            token,
        } => {
            let (impact, format, complete) = {
                let _lock = publication::lock(cwd, id)?;
                let mut item = prepare(&base, version)?;
                let review: Value =
                    board_context::read(cwd, &item.review_path)?.ok_or("请先技术复审")?;
                if review["verdict"]["label"] != "clear"
                    || review["digest"] != item.digest
                    || review["token"] != token
                    || token.is_empty()
                {
                    return Err("技术复审未通过或稿件、依赖已变化，请重新复审".into());
                }
                let comparison = &review["comparison"];
                if !comparison.is_null() {
                    let expected = publication::sha256(
                        compact(&(
                            &item.digest,
                            &review["model"],
                            &review["verdict"],
                            comparison,
                        ))?
                        .as_bytes(),
                    );
                    if token != expected {
                        return Err("差异审核已变化，请重新复审".into());
                    }
                    if comparison["exempt"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty())
                    {
                        item.proof["dependency_version"] = json!(item.dependency_version);
                    }
                    item.proof["knowledge"] = comparison.clone();
                }
                item.proof["manual"] = json!({"confirmed":true,"version":version,"review":review});
                publication::publish(
                    cwd,
                    id,
                    &item.book,
                    ch,
                    key_,
                    &item.material,
                    &item.draft,
                    &item.inputs,
                    Some(item.proof),
                    &item.original_receipt,
                )?;
                let complete = chapters(&item.book).all(|c| {
                    c.articles
                        .iter()
                        .all(|a| cwd.join(published_draft(id, &c.key, &a.key)).is_file())
                });
                (lifecycle::queue(cwd, id)?, item.book.format, complete)
            };
            let edition = if !impact.is_empty() || !complete {
                "仍有待写或待复审文章，暂缓整书导出。".to_owned()
            } else {
                let name = match format {
                    Format::Md => "md",
                    Format::Html => "html",
                    Format::Both => "both",
                };
                match publication::export(cwd, &format!("{id} {name}")) {
                    Ok(_) => "已重新导出整书。".to_owned(),
                    Err(e) => {
                        format!("单篇已发布，整书导出失败，建议重试 /book-export {id} {name}。{e}")
                    }
                }
            };
            let memory = recall::after_commit(cwd, cwd, id, "manual_publish", None).await;
            Ok(json!({"published":true,"pending":impact,"memory":memory,"edition":edition}))
        }
    }
}

// Caller holds the publication lock and has revalidated the assessment snapshot.
pub(super) fn stage_lesson(
    cwd: &Path,
    id: &str,
    ch: &str,
    key: &str,
    markdown: String,
    note: String,
) -> Result<Value, String> {
    let saved = manuscript(cwd, id, ch, key, None)?;
    let mut rev: Revision =
        serde_json::from_value(saved["revision"].clone()).map_err(|e| e.to_string())?;
    if rev.version != 0 {
        return Err("已有人工修订，请在修订页手动合并，未覆盖原稿".into());
    }
    rev.markdown = markdown;
    rev.note = note;
    locked(cwd, id, ch, key, Some(rev))?;
    Ok(json!({"staged":true}))
}
