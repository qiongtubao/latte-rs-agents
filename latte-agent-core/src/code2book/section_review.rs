//! Editable projection of a stopped writing receipt. Only the replayed Batch
//! supplies source evidence, accepted sections, callbacks and audit decisions.
use super::*;
use article_batches::Batch;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    pub condition: Option<String>,
    pub explanation: String,
}

#[derive(Serialize, Deserialize)]
struct Pause {
    binding: String,
    revision: String,
    base: String,
    workflow: String,
    session: Option<String>,
    item: Value,
    edit: Option<Edit>,
    submitted: bool,
    history: Vec<Value>,
}

fn path(id: &str, ch: &str, k: &str) -> String {
    format!(".latte/code2book/{id}/section-review/{ch}/{k}.json")
}
fn hash(data: &impl Serialize) -> Result<String, String> {
    Ok(publication::sha256(compact(data)?.as_bytes()))
}

impl Pause {
    fn present(&self) -> Result<Value, String> {
        Ok(
            json!({"snapshot":hash(self)?,"workflow":self.workflow,"session":self.session,
            "item":self.item,"edit":self.edit,"submitted":self.submitted,"history":self.history}),
        )
    }
    fn current(
        &self,
        cwd: &Path,
        id: &str,
        ch: &str,
        k: &str,
        revision: &str,
    ) -> Result<bool, String> {
        Ok(self.revision == revision && self.base == publication::article_base(cwd, id, ch, k)?)
    }
}

pub(super) fn attach(cwd: &Path, view: &mut Value) -> Result<(), String> {
    let revision = view["revision"].as_str().unwrap_or_default().to_owned();
    for a in view["articles"].as_array_mut().into_iter().flatten() {
        let (id, ch, k) = article_ref(a["reference"].as_str().ok_or("缺少篇目标识")?)?;
        if let Some(record) = board_context::read::<Pause>(cwd, &path(id, ch, k))? {
            if record.current(cwd, id, ch, k, &revision)? {
                a["section_review"] = record.present()?;
            }
        }
    }
    Ok(())
}

pub(super) fn save(
    cwd: &Path,
    id: &str,
    ch: &str,
    k: &str,
    token: &str,
    edit: Edit,
) -> Result<Value, String> {
    let _guard = publication::lock(cwd, id)?;
    let file = path(id, ch, k);
    let mut record: Pause = board_context::read(cwd, &file)?.ok_or("没有待复核分段")?;
    let book = snapshot(cwd, id)?;
    if record.submitted
        || hash(&record)? != token
        || !record.current(cwd, id, ch, k, &book.revision)?
        || !chapters(&book).any(|c| c.key == ch && c.articles.iter().any(|a| a.key == k))
    {
        return Err("分段或书稿已变化，请刷新后再修改".into());
    }
    edit.validate(&record.item["passages"])?;
    if let Some(previous) = record.edit.replace(edit) {
        record
            .history
            .push(json!({"edit":previous,"reason":record.item["reason"]}));
        if record.history.len() > 10 {
            record.history.remove(0);
        }
    }
    atomic_write(cwd, &file, &encode(&record)?)?;
    record.present()
}

impl Edit {
    pub(super) fn validate(&self, before: &Value) -> Result<(), String> {
        let section = before["condition"].is_string();
        if self.condition.is_some() != section {
            return Err("只能编辑退回的字段".into());
        }
        let limit = if section { 320 } else { 4000 };
        for s in self
            .condition
            .iter()
            .chain(std::iter::once(&self.explanation))
        {
            if !(4..=limit).contains(&s.trim().chars().count())
                || s.contains(['\n', '\r'])
                || !s.chars().any(|c| ('一'..='龥').contains(&c))
            {
                return Err(format!("请填写 4 至 {limit} 字的单行中文"));
            }
        }
        if self.condition.as_deref().map(str::trim) == before["condition"].as_str().map(str::trim)
            && Some(self.explanation.trim()) == before["explanation"].as_str().map(str::trim)
        {
            return Err("内容未改变，请针对退回理由修改后再送审".into());
        }
        Ok(())
    }
}

// Both an explicit resume and a board redispatch must reproduce the stopped
// candidate and its input binding before picking up a human amendment.
pub(crate) fn exchange(
    cwd: &Path,
    topic: &str,
    workflow: &str,
    session: Option<&str>,
    batch: &Batch,
    index: usize,
    material: &str,
) -> Result<Option<String>, String> {
    let (id, ch, k) = article_ref(topic)?;
    let root = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    let _guard = publication::lock(&root, id)?;
    let input: Value = decode(material)?;
    let file = path(id, ch, k);
    let item = batch.manual_item()?;
    let binding = hash(&(index, material, &item))?;
    let mut previous: Option<Pause> = board_context::read(&root, &file)?;
    let revision = snapshot(&root, id)?.revision;
    let base = publication::article_base(&root, id, ch, k)?;
    if input["revision"] != revision || input["_article_base"] != base {
        return Err("书稿或源码版本已变化，请重新执行写作".into());
    }
    // A late resume must not replace a more recent run's review.
    if let Some(old) = &previous {
        let timestamp = |name: &str| name.rsplit_once('-')?.1.parse::<u128>().ok();
        if let Some((prior, incoming)) = timestamp(&old.workflow).zip(timestamp(workflow)) {
            if prior > incoming {
                return Err("已有更新的写作审核，请刷新后续跑最新任务".into());
            }
        }
    }
    if let Some(record) = previous.as_mut().filter(|r| r.binding == binding) {
        if let Some(edit) = &record.edit {
            let raw = compact(edit)?;
            batch.apply_manual(&raw)?;
            record.workflow = workflow.to_owned();
            record.session = session.map(str::to_owned);
            record.submitted = true;
            atomic_write(&root, &file, &encode(record)?)?;
            return Ok(Some(raw));
        }
        if record.workflow == workflow {
            return Ok(None);
        }
    }
    let mut history = Vec::new();
    if let Some(old) = previous {
        history = old.history;
        if let Some(edit) = old.edit {
            history.push(json!({"edit":edit,"reason":old.item["reason"]}));
            if history.len() > 10 {
                history.remove(0);
            }
        }
    }
    let record = Pause {
        binding,
        revision,
        base,
        workflow: workflow.into(),
        session: session.map(str::to_owned),
        item,
        edit: None,
        submitted: false,
        history,
    };
    atomic_write(&root, &file, &encode(&record)?)?;
    Ok(None)
}

#[test]
fn board_only_exposes_reviews_for_the_current_revision_and_publication() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let record = Pause {
        binding: "private".into(),
        revision: "v1".into(),
        base: "absent".into(),
        workflow: "wf-write-1".into(),
        session: None,
        item: json!({"reason":"缺少前提"}),
        edit: None,
        submitted: false,
        history: vec![],
    };
    atomic_write(cwd, &path("book", "ch", "one"), &encode(&record).unwrap()).unwrap();
    let read = |revision: &str| {
        let mut view = json!({"revision":revision,"articles":[{"reference":"book/ch/one"}]});
        attach(cwd, &mut view).unwrap();
        view["articles"][0]["section_review"].clone()
    };
    let current = read("v1");
    assert_eq!(current["snapshot"], hash(&record).unwrap());
    assert!(current.get("binding").is_none());
    assert!(read("v2").is_null());
    atomic_write(cwd, ".latte/code2book/book/published/ch/one.json", "{}").unwrap();
    assert!(read("v1").is_null());
}
