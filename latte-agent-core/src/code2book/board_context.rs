//! Read-only projection. Viewing a book must not create artifact directories,
//! recover transactions, or expose draft internals and approval seals.
use super::*;

pub(super) fn open(cwd: &Path, path: &str) -> Result<Option<std::fs::File>, String> {
    if !safe_path(path) {
        return Err("无效的上下文路径".into());
    }
    let mut target = cwd.to_owned();
    for part in Path::new(path).components() {
        target.push(part);
        match target.symlink_metadata() {
            Ok(m) if m.is_symlink() => return Err(format!("上下文路径包含符号链接 {path}")),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        }
    }
    if !target.is_file() {
        return Err(format!("上下文记录不是文件 {path}"));
    }
    std::fs::File::open(target)
        .map(Some)
        .map_err(|e| e.to_string())
}

pub(super) fn read<T: serde::de::DeserializeOwned>(cwd: &Path, path: &str) -> Result<Option<T>, String> {
    let Some(file) = open(cwd, path)? else {
        return Ok(None);
    };
    serde_json::from_reader(std::io::BufReader::new(file))
        .map(Some)
        .map_err(|e| format!("{path} · {e}"))
}

// Only the selected outline run owns planning history. Don't expose prompts,
// draft submissions, other runs or article review records through this view.
fn planning_reviews(cwd: &Path, id: &str) -> Result<Vec<Value>, String> {
    use std::io::BufRead;
    let mut reviews = vec![];
    let Some(file) = open(cwd, &format!(".latte/workflow-runs/{id}.jsonl"))? else {
        return Ok(reviews);
    };
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|e| e.to_string())?;
        let Ok(row) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if row["type"] != "step"
            || row["wf_id"] != id
            || !matches!(
                row["workflow_name"].as_str(),
                Some("book_outline" | "code2book_plan")
            )
            || !matches!(row["step_id"].as_str(), Some("check" | "review"))
        {
            continue;
        }
        let Some(output) = row["output"].as_str() else {
            continue;
        };
        let mut lines = output.lines();
        let verdict = match lines.next().map(str::trim) {
            Some("VERDICT: PASS") => "pass",
            Some("VERDICT: REJECT") => "reject",
            _ => continue,
        };
        reviews.push(json!({"stage":row["step_id"],"verdict":verdict,"detail":lines.collect::<Vec<_>>().join("\n")}));
    }
    Ok(reviews)
}

#[derive(Deserialize, Serialize)]
struct Question {
    id: String,
    question: String,
    origin: String,
    target: Option<String>,
    status: String,
    answer: Option<String>,
    #[serde(default, skip_deserializing, skip_serializing_if="Option::is_none")]
    evidence: Option<callback::guard::Proof>,
}

#[derive(Deserialize)]
struct Summary {
    #[serde(default)]
    followups: Vec<callback::Followup>,
    explanation: String,
    recap: String,
    example_input: String,
    example_result: String,
    terms: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Suggestions {
    entries: Vec<Suggestion>,
}

#[derive(Deserialize, Serialize)]
struct Suggestion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manual_reason: Option<String>,
    target: Option<String>,
    suggestion: String,
}

pub fn board_book_context(cwd: &Path, outline: &str) -> Result<Value, String> {
    let (mut view, manual) = projection(cwd, outline)?;
    reader::triage::attach(cwd, &mut view, manual)?;
    reader::plans::attach(cwd, &mut view)?;
    reader::plans::assessment::attach(cwd, &mut view);
    reader::readiness::attach(cwd,&mut view);
    reader::comprehension::attach(cwd,&mut view);
    section_review::attach(cwd,&mut view)?;
    Ok(view)
}

pub(super) fn projection(cwd: &Path, outline: &str) -> Result<(Value,usize), String> {
    let id = board_book_id(outline)?;
    let book: Book = read(cwd, &book_store(id))?.ok_or("未找到书籍大纲")?;
    let dir = format!(".latte/code2book/{id}");
    let pending = lifecycle::queue(cwd,id)?;
    let mut articles = Vec::new();
    let mut questions: Option<Vec<Question>> = read(cwd, &format!("{dir}/context/questions.json"))?;
    // External records are display-only. Never match them to engine receipts.
    let manual = questions.as_ref().map_or(0, Vec::len);
    let mut published = BTreeSet::new();
    let mut hashes = BTreeMap::<String, String>::new();
    let mut replies = BTreeMap::new();
    for chapter in book.outline.parts.iter().flat_map(|p| &p.chapters) {
        for a in &chapter.articles {
            if !key(&chapter.key) || !key(&a.key) {
                return Err("无效的章节或文章标识".into());
            }
            let name = format!("{}/{}", chapter.key, a.key);
            let mut draft = None;
            let mut knowledge=Value::Null;
            let mut teaching=teaching::view(a,None);
            if let Some(mut file) = open(cwd, &published_draft(id, &chapter.key, &a.key))? {
                use std::io::Read;
                published.insert(a.key.clone());
                let mut raw = Vec::new();
                file.read_to_end(&mut raw).map_err(|e| e.to_string())?;
                let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                let d: Summary = serde_json::from_value(data.clone()).map_err(|e| e.to_string())?;
                let blocks = &data["_blocks"];
                let current = !pending.contains_key(&a.key) && publication::verified_blocks(&data)?
                    && blocks["dependencies"].as_object().is_some_and(|deps| {
                        deps.iter()
                            .all(|(k, v)| hashes.get(k).is_some_and(|h| v == h))
                    });
                if current {
                    teaching=teaching::view(a,Some(&data));
                    reader::supplement::attach(cwd, id, &chapter.key, &a.key, &raw, &mut teaching);
                    knowledge=blocks["knowledge"]["points"].clone();
                    hashes.insert(a.key.clone(), publication::dependency_version(&raw));
                }
                if let Some(cb) = blocks.get("callbacks") {
                    let valid = current
                        && cb["body"] == callback::fingerprint(&d.followups, &d.explanation)?;
                    if valid {
                        let incoming: Vec<callback::Incoming> =
                            serde_json::from_value(cb["incoming"].clone())
                                .map_err(|e| e.to_string())?;
                        let proofs: Vec<callback::guard::Proof> = cb.get("proofs").cloned()
                            .map(serde_json::from_value).transpose().map_err(|e| e.to_string())?.unwrap_or_default();
                        for f in incoming {
                            if let Some(answer) = f.answer(&d.explanation) {
                                let proof = proofs.iter().find(|p| p.id == f.id);
                                if proof.is_some_and(|p| p.answer != answer) { continue; }
                                replies.insert((a.key.clone(), f.id), (answer.to_owned(), proof.cloned()));
                            }
                        }
                    }
                    for f in &d.followups {
                        let link = callback::Incoming::from(a, f);
                        questions.get_or_insert_with(Vec::new).push(Question {
                            id: link.id,
                            evidence: None,
                            question: f.question.clone(),
                            origin: a.key.clone(),
                            target: if f.answer.is_some() {
                                Some(a.key.clone())
                            } else {
                                f.target.clone()
                            },
                            status: if !valid {
                                "reopened"
                            } else if f.answer.is_some() {
                                "verified"
                            } else if f.target.is_some() {
                                "assigned"
                            } else {
                                "unassigned"
                            }
                            .into(),
                            answer: if valid { f.answer.clone() } else { None },
                        });
                    }
                }
                draft = Some(d);
            }
            let advice: Option<Suggestions> = read(cwd, &format!("{dir}/advisories/{name}.json"))?;
            articles.push(json!({
                "reference":format!("{id}/{name}"),"key":a.key,"title":a.title,
                "question":a.question,"after":a.after,"knowledge":knowledge,"teaching":teaching,
                "summary":draft.map(|d|json!({"recap":d.recap,"terms":d.terms,
                    "input":d.example_input,"result":d.example_result})),
                "suggestions":advice.map(|s|s.entries).unwrap_or_default()
            }));
        }
    }
    for q in questions
        .iter_mut()
        .flatten()
        .skip(manual)
        .filter(|q| q.status == "assigned")
    {
        if let Some(key) = &q.target {
            if let Some((answer, proof)) = replies.get(&(key.clone(), q.id.clone())) {
                q.status = "verified".into();
                q.answer = Some(answer.clone());
                q.evidence = proof.clone();
            } else if published.contains(key) {
                q.status = "reopened".into();
            }
        }
    }
    let rows = questions.as_deref().unwrap_or_default();
    let tracked = &rows[manual..];
    let mut seen = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    for q in tracked {
        if !seen.insert(&q.question) {
            repeated.insert(&q.question);
        }
    }
    let count = |status: &str| tracked.iter().filter(|q| q.status == status).count();
    let audit = json!({
        "published":published.len(),"total":articles.len(),"current":hashes.len(),
        "verified":count("verified"),"assigned":count("assigned"),
        "unassigned":count("unassigned"),"reopened":count("reopened"),
        "repeated":repeated,
    });
    Ok((
        json!({"memory":recall::project_lessons(cwd,id,&book.outline,None),"question_audit":audit,"book":id,"revision":book.revision,"articles":articles,"questions":questions,"planning":planning_reviews(cwd,id)?}),manual
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_is_read_only_and_rejects_non_book_paths() {
        let root = tempfile::tempdir().unwrap();
        assert!(board_book_context(root.path(), "docs/books/../OUTLINE.md").is_err());
        assert!(board_book_context(root.path(), "docs/books/demo/OUTLINE.md").is_err());
        assert!(!root.path().join(".latte").exists());
    }

    #[test]
    fn separates_outline_reviews_from_writing_and_other_books() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".latte/workflow-runs");
        std::fs::create_dir_all(&dir).unwrap();
        let rows=[("demo","book_outline"),("demo","code2book_write_article"),("other","book_outline")].map(|(id,wf)|json!({"type":"step","wf_id":id,"workflow_name":wf,"step_id":"review","output":"VERDICT: REJECT\nproblem","topic":"private"}).to_string());
        std::fs::write(dir.join("demo.jsonl"), rows.join("\n")).unwrap();
        assert_eq!(
            planning_reviews(root.path(), "demo").unwrap(),
            vec![json!({"stage":"review","verdict":"reject","detail":"problem"})]
        );
    }
}
