//! Start a new proposal from a verified book, leaving the original run intact.
use super::*;
pub(crate) mod alignment;
pub(super) mod manual;
pub(crate) mod proposal;
use crate::workflow::review::Ledger;

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Iteration {
    book: String,
    #[serde(default)]
    pub(super) auto_gap: bool,
    #[serde(default)]
    pub(super) align_topic: bool,
    #[serde(default)]
    infer_topic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<Recovery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic_baseline: Option<String>,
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

// The same navigation question lives on every task in one reading group.
// Change only that field in the original JSON, preserving engine metadata.
fn edit_topic(
    seed: &mut Value,
    outline: &Outline,
    keys: &BTreeSet<String>,
    command: &str,
) -> Result<(), String> {
    let rename = command.strip_prefix("--topic ").map(str::trim);
    let answer = command.strip_prefix("--resolve-gap ").map(str::trim);
    if let Some(q) = rename {
        let checked = records::editorial::reader_question(q, "阅读主题", 36)?;
        if checked != q || q.chars().any(char::is_control) {
            return Err("请用单行问句填写新主题".into());
        }
    } else if let Some(text) = answer {
        if !ReadingTopic::valid_answer(text) {
            return Err("请提交 6 至 160 字的单行中文答案，不要重复问题".into());
        }
    } else if !matches!(command, "--reopen-gap" | "--auto-gap" | "--refocus") {
        return Err("缺少阅读主题或补证答案".into());
    }
    let mut group = None;
    for (pi, part) in outline.parts.iter().enumerate() {
        for (ci, chapter) in part.chapters.iter().enumerate() {
            let mut start = 0;
            for articles in chapter.articles.chunk_by(|a, b| a.topic == b.topic) {
                if let Some(topic) = &articles[0].topic {
                    if rename == Some(topic.question.as_str()) {
                        return Err("阅读主题已存在，请换一个新问题".into());
                    }
                    if articles.len() == keys.len()
                        && articles.iter().all(|a| keys.contains(&a.key))
                    {
                        if let Some(q) = rename {
                            if topic.gap.as_deref() == Some(q) {
                                return Err("不能把待补证问题直接当作阅读主题".into());
                            }
                        } else if command == "--refocus" {
                            if articles.len() != 1 || topic.gap.is_some() {
                                return Err("自动提炼只支持无补证问题的单篇主题，请指定新的阅读问题".into());
                            }
                            return Ok(());
                        } else if topic.gap.is_none()
                            || topic.answer.is_some() != (command == "--reopen-gap")
                        {
                            return Err(
                                "问题状态不匹配，请重新打开提案。已补证的问题需先重新打开".into()
                            );
                        }
                        group = Some((pi, ci, start));
                    }
                }
                start += articles.len();
            }
        }
    }
    let (pi, ci, start) = group.ok_or("须选择同一阅读主题下的全部篇目，不能跨主题操作")?;
    if command == "--auto-gap" {
        return Ok(());
    }
    for index in start..start + keys.len() {
        let topic = &mut seed["parts"][pi]["chapters"][ci]["articles"][index]["topic"];
        if let Some(q) = rename {
            topic["question"] = json!(q);
        } else if let Some(text) = answer {
            topic["answer"] = json!(text);
        } else {
            topic
                .as_object_mut()
                .ok_or("阅读主题格式错误")?
                .remove("answer");
        }
    }
    Ok(())
}

pub(super) fn survey(cwd: &Path, request: &str) -> Result<String, String> {
    let mut args = request.trim().splitn(3, ' ');
    let id = args.next().unwrap_or_default();
    let scope = args.next().unwrap_or_default();
    let note = args.next().unwrap_or_default().trim();
    if !key(id) || scope.is_empty() || note.chars().count() > 1000 {
        return Err("用法：--review 大纲ID 文章key列表或* [审核重点，最多1000字]".into());
    }
    let topic = matches!(
        note.split_whitespace().next(),
        Some("--topic" | "--resolve-gap" | "--reopen-gap" | "--auto-gap")
    );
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
    let manual = note.strip_prefix("--apply-copy ");
    if note.starts_with("--apply-copy") {
        if recovery.is_some() { return Err("人工定稿不能与 --from 混用".into()); }
        manual::apply(&mut seed, &original, &targets, manual.ok_or("缺少人工文案")?)?;
    }
    let infer_topic = note == "--refocus";
    let specified = note.strip_prefix("--refocus ").map(str::trim);
    let refocus = infer_topic || specified.is_some();
    let feedback = note.strip_prefix("--align-topic --feedback ").map(str::trim);
    if feedback.is_some_and(|text| text.is_empty() || targets.len() != 1 || text.chars().count() > 800) {
        return Err("人工审核意见须指定一篇，填写 1 至 800 字".into());
    }
    let align_topic = (note == "--align-topic" || feedback.is_some() || manual.is_some() || refocus) && recovery.is_none();
    if note.starts_with("--refocus") {
        if !refocus || !align_topic || !(1..=3).contains(&targets.len()) {
            return Err("请指定同一阅读主题下全部 1 至 3 篇文章，不支持 --from".into());
        }
        let rename = specified.map(|q| format!("--topic {q}"));
        edit_topic(&mut seed, &original, &targets, rename.as_deref().unwrap_or("--refocus"))?;
    }
    if note.starts_with("--align-topic") && (!align_topic || !(1..=3).contains(&targets.len())) {
        return Err("对齐阅读主题时须指定 1 至 3 篇文章，不接受额外指令".into());
    }
    let topic_baseline = if align_topic {
        Some(compact(&original)?)
    } else if topic {
        edit_topic(&mut seed, &original, &targets, note)?;
        Some(compact(&original)?)
    } else {
        None
    };
    let seed = encode(&seed)?;
    survey.iteration = Some(Iteration {
        book: id.into(),
        auto_gap: note == "--auto-gap",
        align_topic,
        infer_topic,
        recovery,
        topic_baseline,
        ledger: if targets.is_empty() {
            None
        } else {
            approval.ledger
        },
        targets,
        note: if let Some(text) = feedback {
            format!("人工审核意见：{text}")
        } else if align_topic {
            "只核对本篇标题、问题、学习目标与阅读主题、实验和引文的一致性。".into()
        } else if note.starts_with("--resolve-gap ") || note == "--auto-gap" {
            "核对本主题的补证答案。材料不足或答案有误时必须 blocked，不要反向改写原实验来迁就答案。"
                .into()
        } else if note == "--reopen-gap" {
            "该基础问题重新待补证，不再依赖旧答案。".into()
        } else if topic {
            "核对阅读主题和本篇内容是否相符。保留证据边界，不能把待补证问题当成已解决。无需为统一措辞重写篇目。若新主题与本组材料无关或承诺了无法核验的结论，请用 blocked 指明冲突，不要反向改写实验迎合新主题。".into()
        } else {
            note.into()
        },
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
    if let (Some(a), Some(b)) = (&mut copy.topic, &after.topic) {
        a.question.clone_from(&b.question);
        a.answer.clone_from(&b.answer);
    }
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
        self.topic_baseline
            .as_deref()
            .unwrap_or_else(|| self.recovery.as_ref().map_or(seed, |r| &r.baseline))
    }

    pub(super) fn local_ledger(
        &self,
        seed: &str,
        current: &Outline,
        previous: &Ledger,
        mut ledger: Ledger,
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
        let mut goals = BTreeSet::new();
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
                let mut wording = old.clone();
                if self.align_topic {
                    if let (Some(a), Some(b)) = (&mut wording.reader, &new.reader) {
                        if a.goal != b.goal {
                            goals.insert(old.key.clone());
                            a.goal.clone_from(&b.goal);
                        }
                    }
                }
                if !self.targets.contains(&old.key) || !wording_only(&wording, new) {
                    return Ok(ledger);
                }
                changed.insert(old.key.clone(), json!({"before":old,"after":new}));
                old.clone_from(new);
            }
        }
        if &baseline != current || changed.is_empty() {
            return Ok(ledger);
        }
        // A teaching prerequisite need not be a scheduling dependency.
        for article in outline_articles(current) {
            if article
                .reader
                .as_ref()
                .is_some_and(|r| goals.contains(&r.from))
            {
                ledger.reopen_approval(&article.key);
            }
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
                .chain(
                    article
                        .reader
                        .iter()
                        .map(|r| &r.from)
                        .filter(|k| goals.contains(*k)),
                )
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
        if old.topic != a.topic || !wording_only(old, a) {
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

#[test]
fn topic_revision_preserves_group_boundaries_and_review_metadata() {
    let articles = ["a", "b", "c"].map(|key| {
        json!({
            "key":key, "title":"文章", "question":"如何查表？",
            "source":{"path":"lib.c","symbol":"run","start":1,"end":3},
            "topic":{"question":if key=="c" {"如何返回？"} else {"申请多少？"},
                     "gap":"为什么需要编号？","aside":true}
        })
    });
    let draft = json!({"title":"测试","promise":"目标","parts":[{"title":"开始","goal":"说明",
        "chapters":[{"key":"sample","title":"章","goal":"阅读","articles":articles}]}],
        "_preserve":{"key":"value"}});
    let outline: Outline = serde_json::from_value(draft.clone()).unwrap();
    let mut seed = draft.clone();
    let keys = BTreeSet::from(["a".to_owned(), "b".to_owned()]);
    for selection in [keys.clone(), BTreeSet::from(["a".into()]), BTreeSet::from(["c".into()])] {
        assert!(edit_topic(&mut seed, &outline, &selection, "--refocus").is_err());
        assert_eq!(seed, draft);
    }
    let resolve = "--resolve-gap 第一次查表得到编号，第二次用编号查到字节数。";
    for bad in [
        "--resolve-gap",
        "--resolve-gap 不知道",
        "--resolve-gap 为什么需要编号？",
        "--reopen-gap",
    ] {
        assert!(edit_topic(&mut seed, &outline, &keys, bad).is_err());
    }
    assert!(edit_topic(&mut seed, &outline, &BTreeSet::from(["a".into()]), resolve).is_err());
    edit_topic(&mut seed, &outline, &keys, resolve).unwrap();
    let answered: Outline = serde_json::from_value(seed.clone()).unwrap();
    for a in outline_articles(&answered) {
        let t = a.topic.as_ref().unwrap();
        assert_eq!(t.answer.is_some(), a.key != "c");
        assert_eq!(t.gap.as_deref(), Some("为什么需要编号？"));
    }
    assert!(edit_topic(&mut seed, &answered, &keys, resolve).is_err());
    edit_topic(&mut seed, &answered, &keys, "--reopen-gap").unwrap();
    assert_eq!(seed, draft);
    let new = "申请 100 字节，为什么要查两次表？";
    for bad in ["*", "a", "b,c", "a,b,c"] {
        let partial = targets(bad, &outline).unwrap();
        assert!(edit_topic(&mut seed, &outline, &partial, &format!("--topic {new}")).is_err());
    }
    for bad in [
        "如何返回？",
        "为什么需要编号？",
        "谁？谁？",
        "调用 sz_lookup 吗？",
        "缺问号",
    ] {
        assert!(edit_topic(&mut seed, &outline, &keys, &format!("--topic {bad}")).is_err());
    }
    assert_eq!(seed, draft);
    edit_topic(&mut seed, &outline, &keys, &format!("--topic {new}")).unwrap();
    let mut expected = draft;
    for i in 0..2 {
        expected["parts"][0]["chapters"][0]["articles"][i]["topic"]["question"] = json!(new);
    }
    assert_eq!(seed, expected);
}
