//! An editor may propose copy, never approve evidence or overwrite a book.
use super::*;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CopyEdit {
    title: String,
    question: String,
    goal: String,
}

fn copy(article: &Article) -> Result<CopyEdit, String> {
    Ok(CopyEdit {
        title: article.title.clone(),
        question: article.question.clone(),
        goal: article.reader.as_ref().ok_or("缺少学习目标")?.goal.clone(),
    })
}

pub(super) fn apply(
    seed: &mut Value,
    original: &Outline,
    keys: &BTreeSet<String>,
    text: &str,
) -> Result<(), String> {
    if keys.len() != 1 {
        return Err("人工定稿一次只能提交一篇".into());
    }
    let edit: CopyEdit =
        serde_json::from_str(text).map_err(|_| "请提交仅含 title、question、goal 的 JSON 对象")?;
    for (pi, part) in original.parts.iter().enumerate() {
        for (ci, chapter) in part.chapters.iter().enumerate() {
            for (ai, a) in chapter.articles.iter().enumerate() {
                if !keys.contains(&a.key) {
                    continue;
                }
                let topic = &a.topic.as_ref().ok_or("缺少阅读主题")?.question;
                let mut reader = a.reader.clone().ok_or("缺少学习目标")?;
                reader.goal.clone_from(&edit.goal);
                alignment::validate_copy(&a.key, topic, &edit.title, &edit.question, &reader)?;
                reader_copy::check_progress(original, a, &edit.question)?;
                let item = &mut seed["parts"][pi]["chapters"][ci]["articles"][ai];
                item["title"] = json!(edit.title);
                item["question"] = json!(edit.question);
                item["reader"]["goal"] = json!(edit.goal);
                return Ok(());
            }
        }
    }
    Err("未找到待改篇目".into())
}

pub fn rejected_copy(cwd: &Path, run: &str) -> Result<Value, String> {
    if !key(run) || !run.starts_with("wf-book_outline-") {
        return Err("需要 book_outline 运行 ID".into());
    }
    let project = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    let root = checkpoint_root(&project, run)?.ok_or("找不到审核记录")?;
    let state = crate::workflow::load_checkpoint(&root, run)?;
    if !state.failed_outline_edit() {
        return Err("本次运行没有可处理的局部文案失败记录".into());
    }
    let raw = state.output("survey").ok_or("缺少调查")?;
    let draft = state.output("outline_draft").ok_or("缺少草稿")?;
    let receipt = state.output("outline_review").ok_or("缺少退回记录")?;
    let (owner, attempts) =
        alignment_rejection(raw, draft, receipt).ok_or("没有与草稿匹配的单篇文案退回记录")?;
    let survey: Survey = decode(raw)?;
    let iter = survey.iteration.ok_or("缺少原始提案")?;
    let book = snapshot(&project, &iter.book)?;
    let outline: Outline = decode(draft)?;
    let prior = outline_articles(&book.outline)
        .find(|a| a.key == owner)
        .ok_or("原篇不存在")?;
    let current = outline_articles(&outline)
        .find(|a| a.key == owner)
        .ok_or("候选篇不存在")?;
    if book.revision != survey.revision
        || book.format != survey.format
        || current.source != prior.source
    {
        return Err("候选稿与原提案的引文版本不一致".into());
    }
    let review = outline_review_for(draft, receipt).ok_or("退回记录已失效")?;
    let reasons: Vec<_> = review.issues.iter().map(|i| &i.requirement).collect();
    Ok(
        json!({"book":iter.book,"key":owner,"attempts":attempts,"original":copy(prior)?,
        "candidate":copy(current)?,"reasons":reasons,"topic":prior.topic.as_ref().map(|t| &t.question),
        "candidate_topic":current.topic.as_ref().map(|t| &t.question),"source":prior.source,
        "group":iter.targets.len()>1}),
    )
}

#[test]
fn editor_can_only_replace_three_fields_on_one_article() {
    let source = json!({"path":"lib.c","symbol":"run","start":1,"end":2});
    let article = json!({"key":"a","title":"标题","question":"多少？","reader":{"from":"base","goal":"能判断申请是否成功"},
        "topic":{"question":"能取到吗？"},"source":source});
    let seed = json!({"title":"书","promise":"目标","parts":[{"title":"开始","goal":"入门","chapters":[{"key":"ch","title":"第一章","goal":"理解","articles":[article]}]}]});
    let original: Outline = decode(&seed.to_string()).unwrap();
    let mut next = seed.clone();
    let keys = BTreeSet::from(["a".into()]);
    let mut edit =
        json!({"title":"第一次尝试","question":"返回空值说明什么？","goal":"能判断尝试是否成功"});
    for (field, value) in [
        ("source", "其他文件"),
        ("question", "两个？问号？"),
        ("goal", ""),
        ("topic", "新问题？"),
    ] {
        let mut bad = edit.clone();
        bad[field] = json!(value);
        assert!(apply(&mut next, &original, &keys, &bad.to_string()).is_err());
        assert_eq!(seed, next);
    }
    assert!(apply(&mut next, &original, &BTreeSet::new(), &edit.to_string()).is_err());
    apply(&mut next, &original, &keys, &edit.to_string()).unwrap();
    edit["reader"] = json!({"from":"base","goal":edit["goal"]});
    edit.as_object_mut().unwrap().remove("goal");
    let mut expected = seed;
    let a = &mut expected["parts"][0]["chapters"][0]["articles"][0];
    a.as_object_mut()
        .unwrap()
        .extend(edit.as_object().unwrap().clone());
    assert_eq!(expected, next);
}
