//! Read-only comparison. Never resolve a book citation against a moving HEAD.
use super::*;
use latte_doc_review_graph::document::{DocEdge, DocGraph};

pub(crate) fn book_impact(cwd: &Path, id: &str) -> Result<String, String> {
    let root = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf());
    let mut book = snapshot(&root, id)?;
    if book.review_sources.is_none() {
        book.review_sources = recover_review_sources(&root, id, &book)?;
    }
    let head = String::from_utf8(git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])?)
        .map_err(|e| e.to_string())?;
    let head = head.trim();
    let Impact {
        changed,
        direct,
        mut reasons,
    } = analyze(&root, id, &book, head)?;
    let base = &book.revision;
    let mut output = format!("大纲 {id} · {base} → {head}\n变更文件 {} 个，直接关联 {direct} 篇，下游复核 {} 篇。仅比较已提交版本，未修改大纲或文章。", changed, reasons.len()-direct);
    for chapter in chapters(&book) {
        for article in &chapter.articles {
            if let Some(items) = reasons.remove(&article.key) {
                let _ = write!(
                    output,
                    "\n- {id}/{}/{} · {}",
                    chapter.key,
                    article.key,
                    items.into_iter().collect::<Vec<_>>().join("；")
                );
            }
        }
    }
    Ok(output)
}

pub(super) struct Impact {
    changed: usize,
    direct: usize,
    pub(super) reasons: BTreeMap<String, BTreeSet<String>>,
}

pub(super) fn analyze(root: &Path, id: &str, book: &Book, head: &str) -> Result<Impact, String> {
    let base = book.revision.as_str();
    if !matches!(base.len(), 40 | 64) || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("大纲缺少完整的固定版本".into());
    }
    // Preserve literal Git paths, including deleted files. A rename must also
    // invalidate references to the original path, even if the contents match.
    let diff = git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--name-only",
            "-z",
            base,
            head,
            "--",
        ],
    )?;
    let changed = diff
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .collect::<HashSet<_>>();
    let mut graph = DocGraph::new();
    let mut reasons = BTreeMap::<String, BTreeSet<String>>::new();
    let mut earlier = HashSet::new();
    let mut files = BTreeMap::new();
    for (chapter, article) in chapters(book).flat_map(|ch| ch.articles.iter().map(move |a| (ch, a)))
    {
        check_article_plan(article, &earlier)?;
        if !earlier.insert(&article.key) {
            return Err("大纲中存在重复文章".into());
        }
        let mut link = |prior: &str| {
            graph.edges.push(DocEdge {
                from: article.key.clone(),
                to: prior.to_owned(),
                direct_link: true,
                ..Default::default()
            })
        };
        if legacy_check(article).is_none() {
            for dep in article.writing_dependencies() {
                link(dep);
            }
        }
        if let Some(plan) = article_contract::reading_plan(&book.outline, article)? {
            for dep in plan.keys() {
                link(dep);
            }
        }
        if changed.is_empty() {
            continue;
        }
        // The accepted article may depend on calls resolved only during rework.
        if !key(&chapter.key) || !key(&article.key) {
            return Err("章节或文章标识无效".into());
        }
        if let (_, Some(bytes)) = publication::snapshot(root, id, &chapter.key, &article.key)? {
            // An unreadable historical receipt cannot establish independence.
            let receipt: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            if !receipt.is_object() {
                reasons.entry(article.key.clone()).or_default().insert("验收记录无法解析，需复核".into());
            } else if let Some(extra) = receipt["_blocks"].get("review_sources") {
                if !publication::verified_blocks(&receipt)? {
                    return Err(format!("文章 {} 补证记录与验收摘要不符", article.key));
                }
                let refs: BTreeSet<Source> = serde_json::from_value(extra.clone()).map_err(|e| e.to_string())?;
                for source in refs {
                    if changed.contains(source.path.as_bytes()) {
                        reasons.entry(article.key.clone()).or_default().insert(format!(
                            "复审补证 {}:{}-{} {}（文件变更）", source.path, source.start, source.end, source.symbol
                        ));
                    }
                }
            }
        }
        let m = article_material(root, book, chapter, article)?;
        let callers = caller_context(root, book, &m);
        let forwarded = call_facts::forwarded_sources(root, &m);
        let sources = std::iter::once(("主引文", &article.source, &m.code))
            .chain(m.supporting_evidence.iter().enumerate().map(|(i, e)| {
                let role = if i < article.supporting_sources.len() {
                    "辅助引文"
                } else {
                    "审阅引文"
                };
                (role, &e.source, &e.code)
            }))
            .chain(forwarded.iter().map(|f| ("转调定义", &f.definition.source, &f.definition.code)))
            .chain(callers.iter().map(|c| ("调用方", &c.source, &c.code)));
        for (role, source, prior) in sources {
            if !changed.contains(source.path.as_bytes()) {
                continue;
            }
            let latest = files.entry(source.path.clone()).or_insert_with(|| {
                pinned_source_text(root, head, &source.path, MAX_TARGET_SOURCE_BYTES).ok()
            });

            // Only derived definitions may exceed the normal citation limit.
            let state = match latest.as_deref() {
                None => "文件删除或不可读",
                Some(raw) if prior.len() <= MAX_EXCERPT &&
                    excerpt_from_text(raw, source).as_ref().is_ok_and(|lines| lines == prior)
                    => "同文件变更，片段未变",
                Some(raw) if prior.len() > MAX_EXCERPT && raw.lines().skip(source.start - 1).take(prior.len())
                    .eq(prior.iter().map(String::as_str)) => "同文件变更，片段未变",
                _ => "片段变化或移位",
            };
            reasons
                .entry(article.key.clone())
                .or_default()
                .insert(format!(
                    "{role} {}:{}-{} {}（{state}）",
                    source.path, source.start, source.end, source.symbol
                ));
        }
        for hint in book
            .argument_calls
            .get(&article.key)
            .into_iter()
            .flatten()
            .take(10)
        {
            if let Some(path) = hint["path"]
                .as_str()
                .filter(|p| changed.contains(p.as_bytes()))
            {
                reasons
                    .entry(article.key.clone())
                    .or_default()
                    .insert(format!("参数路径 {path}（文件变更）"));
            }
        }
    }
    let direct = reasons.len();
    let mut pending = VecDeque::from_iter(reasons.keys().cloned());
    while let Some(key) = pending.pop_front() {
        for dependent in graph.in_links_of(&key) {
            if !reasons.contains_key(&dependent) {
                pending.push_back(dependent.clone());
            }
            reasons
                .entry(dependent)
                .or_default()
                .insert(format!("依赖 {key}"));
        }
    }
    Ok(Impact {
        changed: changed.len(),
        direct,
        reasons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_diff_tracks_renames_and_downstream_but_not_reading_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]).unwrap();
        let commit = || {
            git(root, &["add", "--", "*.c"]).unwrap();
            git(
                root,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            )
            .unwrap();
        };
        for file in ["入口 a.c", "b.c", "c.c"] {
            std::fs::write(root.join(file), "void run(void) {}\n").unwrap();
        }
        let wrapper = "int impl(void) { return 1; }\nint easy(void) {\n return impl();\n}";
        std::fs::write(root.join("c.c"), format!("void run(void) {{}}\n{wrapper}")).unwrap();
        commit();
        let revision = String::from_utf8(git(root, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        let source = |file: &str| json!({"path":file,"symbol":"run","start":1,"end":1});
        let article = |id: &str, deps: Vec<&str>| {
            json!({"key":id,"title":"测试","question":"何时运行",
            "source":source("b.c"),"after":[],"write_after":deps,"coverage":{"stages":["state"],"condition":"启动","observe":"运行"}} )
        };
        let mut reader = article("read", vec![]);
        reader["after"] = json!(["one"]);
        let mut result = article("result", vec![]);
        result["after"] = json!(["three"]);
        result["coverage"]["stages"] = json!(["result"]);
        let mut unchanged = article("same", vec![]);
        unchanged["source"] = source("c.c");
        unchanged["supporting_sources"] = json!([{"path":"c.c","symbol":"easy","start":3,"end":5}]);
        let book = json!({"schema_version":SCHEMA,"revision":revision.trim(),"format":"md",
            "review_sources":{"one":[source("入口 a.c")]},
            "outline":{"title":"书","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行","chapters":[
            {"key":"ch","title":"入口","goal":"验证","articles":[article("one",vec![]),article("two",vec!["one"]),article("three",vec!["two"]),reader,result,unchanged]}]}]}});
        let saved = book.to_string();
        atomic_write(root, &book_store("demo"), &saved).unwrap();
        std::fs::rename(root.join("入口 a.c"), root.join("renamed.c")).unwrap();
        std::fs::write(root.join("c.c"), format!("void run(void) {{}}\n{}", wrapper.replace("return 1", "return 2"))).unwrap();
        assert!(book_impact(root, "demo").unwrap().contains("变更文件 0 个"));
        commit();
        let report = book_impact(root, "demo").unwrap();
        for expected in [
            "直接关联 2 篇，下游复核 3 篇",
            "审阅引文 入口 a.c",
            "转调定义 c.c:2-2 impl（片段变化或移位）",
            "辅助引文 c.c:3-5 easy（同文件变更，片段未变）",
            "文件删除或不可读",
            "同文件变更，片段未变",
            "two · 依赖 one",
            "three · 依赖 two",
            "result · 依赖 three",
        ] {
            assert!(report.contains(expected), "{report}");
        }
        assert!(!report.contains("demo/ch/read"));
        assert_eq!(
            std::fs::read_to_string(root.join(book_store("demo"))).unwrap(),
            saved
        );
        assert!(!root.join("docs").exists());
    }
}
