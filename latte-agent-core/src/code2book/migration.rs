//! Prepare a new, unapproved outline at a pinned commit. Only the normal
//! outline check, evidence, review and save steps can publish this candidate.
use super::*;

struct File {
    text: String,
    sites: std::sync::Arc<Vec<symbols::Site>>,
}

impl File {
    fn load(cwd: &Path, revision: &str, path: &str) -> Result<Self, String> {
        let text = pinned_source_text(cwd, revision, path, MAX_TARGET_SOURCE_BYTES)?;
        let sites = symbols::index(graph_language(path)?, &text)?;
        Ok(Self { text, sites })
    }

    fn relocate(&self, old: &File, source: &Source) -> Result<Source, String> {
        let prior = excerpt_from_text(&old.text, source)?;
        let owner = defining_site(&old.sites, source);
        let mut next = source.clone();
        let lines: Vec<_> = self.text.lines().collect();
        if self.text != old.text {
            let mut candidates = lines
                .windows(prior.len())
                .enumerate()
                .filter(|(_, slice)| *slice == prior.as_slice())
                .map(|(i, _)| (i + 1, i + prior.len()))
                .filter(|&(start, end)| {
                    owner.is_none()
                        || self.sites.iter().any(|site| {
                            site.kind == Kind::Definition
                                && site.name == source.symbol
                                && site.start <= start
                                && end <= site.end
                        })
                });
            let (start, end) = match (candidates.next(), candidates.next()) {
                (Some(range), None) => range,
                (None, None) => {
                    let before = owner.ok_or("原引文不在同名定义中，且原文已变化")?;
                    let mut defs = self
                        .sites
                        .iter()
                        .filter(|s| s.kind == Kind::Definition && s.name == source.symbol);
                    let after = defs.next().ok_or("新版本找不到同名定义")?;
                    if defs.next().is_some()
                        || old
                            .sites
                            .iter()
                            .filter(|s| s.kind == Kind::Definition && s.name == source.symbol)
                            .count()
                            != 1
                    {
                        return Err("同名定义不唯一".into());
                    }
                    // A changed definition is a candidate for *full* review.
                    // Keep short functions whole. Anchor longer slices only on
                    // an original boundary or a unique surviving statement.
                    if after.end - after.start < MAX_EXCERPT {
                        (after.start, after.end)
                    } else if source.start == before.start {
                        (after.start, after.start + MAX_EXCERPT - 1)
                    } else if source.end == before.end {
                        (after.end + 1 - MAX_EXCERPT, after.end)
                    } else {
                        let body = &lines[after.start - 1..after.end];
                        // Comment insertions/deletions can shift every line by a
                        // different amount. Keep the span between ordered anchors.
                        let mut anchors = Vec::new();
                        for line in &prior {
                            let text = line.trim();
                            if !text.chars().any(|c| c.is_alphanumeric())
                                || text.starts_with(['/', '*'])
                                || prior.iter().filter(|l| l.trim() == text).count() != 1
                            {
                                continue;
                            }
                            let mut hits =
                                body.iter().enumerate().filter(|(_, x)| x.trim() == text);
                            if let (Some((j, _)), None) = (hits.next(), hits.next()) {
                                anchors.push(after.start + j);
                            }
                        }
                        if anchors.len() < 2
                            || !anchors.windows(2).all(|pair| pair[0] < pair[1])
                            || anchors[anchors.len() - 1] - anchors[0] >= MAX_EXCERPT
                        {
                            return Err("函数内部缺少一致的定位依据".into());
                        }
                        (anchors[0], anchors[anchors.len() - 1])
                    }
                }
                _ => return Err("新版本有多处相同引文".into()),
            };
            next.start = start;
            next.end = end;
        }
        next.definition = covering_definition(&self.text, &next)?;
        if owner.is_some() && next.definition.is_none() {
            return Err("新引文不在同名定义内".into());
        }
        excerpt_from_text(&self.text, &next)?;
        Ok(next)
    }
}

pub(super) fn survey(cwd: &Path, id: &str) -> Result<String, String> {
    let root = crate::task_worktree::TaskWorktree::resolve_repo_root(cwd)
        .unwrap_or_else(|_| cwd.to_owned());
    let mut book = snapshot(&root, id)?;
    if book.review_sources.is_none() {
        book.review_sources = recover_review_sources(&root, id, &book)?;
    }
    let mut survey: Survey = decode(&survey_pinned(cwd, "")?)?;
    survey.format = book.format;
    if survey.revision == book.revision {
        return Err("大纲已在当前版本，无需迁移".into());
    }
    let mut inventory = EvidenceInventory::default();
    let mut retained = book.review_sources.unwrap_or_default();
    let mut files = BTreeMap::new();
    for article in book
        .outline
        .parts
        .iter_mut()
        .flat_map(|p| &mut p.chapters)
        .flat_map(|c| &mut c.articles)
    {
        let key = &article.key;
        let mut moved = |source: &mut Source| -> Result<(), String> {
            let path = &source.path;
            if !files.contains_key(path) {
                files.insert(
                    path.clone(),
                    (
                        File::load(&root, &book.revision, path)?,
                        File::load(&root, &survey.revision, path)?,
                    ),
                );
            }
            let (old, new) = &files[path];
            *source = new.relocate(old, source).map_err(|e| {
                format!(
                    "文章 {key} 的 {}:{}-{} {} 无法迁移：{e}",
                    source.path, source.start, source.end, source.symbol
                )
            })?;
            Ok(())
        };
        let mut seen = BTreeSet::new();
        for source in std::iter::once(&mut article.source).chain(&mut article.supporting_sources) {
            moved(source)?;
            inventory
                .0
                .entry(key.clone())
                .or_default()
                .push(source.clone());
        }
        seen.insert(article.source.clone());
        article
            .supporting_sources
            .retain(|s| seen.insert(s.clone()));
        if let Some(extra) = retained.get_mut(key) {
            for source in extra.iter_mut() {
                moved(source)?;
            }
            extra.retain(|s| seen.insert(s.clone()));
        }
    }
    // Resolve fixed experiment recipes at the target version. A case must
    // still match its declared event; never copy an old experiment receipt.
    if let Some(route) = &survey.route {
        for article in book
            .outline
            .parts
            .iter_mut()
            .flat_map(|p| &mut p.chapters)
            .flat_map(|c| &mut c.articles)
        {
            route.bind_experiment(article);
        }
    }
    planning::attach_named_calls(&mut book.outline, &survey);
    let mut draft: Value = decode(&outline_snapshot(&book.outline, &inventory, None)?)?;
    draft[RETAINED_REVIEW_SOURCES] = json!(canonical_review_sources(&book.outline, retained)?);
    survey.prior_outline = Some(compact(&draft)?);
    compact(&survey)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(text: &str) -> File {
        File {
            text: text.into(),
            sites: symbols::index(graph_language("a.c").unwrap(), text).unwrap(),
        }
    }

    #[test]
    fn migration_pins_committed_sources_without_copying_approvals_or_writing_a_book() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        git(cwd, &["init", "-q"]).unwrap();
        let commit = |text: &str| {
            std::fs::write(cwd.join("main.c"), text).unwrap();
            git(cwd, &["add", "main.c"]).unwrap();
            git(
                cwd,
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
            String::from_utf8(git(cwd, &["rev-parse", "HEAD"]).unwrap())
                .unwrap()
                .trim()
                .to_owned()
        };
        let old = commit("int main(void) { return 0; }\n");
        let saved = json!({"schema_version":SCHEMA,"revision":old,"format":"both","review_sources":{},
            "outline":{"title":"入口","promise":"跟踪请求","parts":[{"title":"开始","goal":"运行","chapters":[
            {"key":"ch","title":"入口","goal":"验证","articles":[{"key":"entry","title":"入口","question":"返回多少？",
            "source":{"path":"main.c","symbol":"main","start":1,"end":1}}]}]}]}});
        atomic_write(cwd, &book_store("demo"), &saved.to_string()).unwrap();
        assert!(survey(cwd, "demo").unwrap_err().contains("无需迁移"));
        let head = commit("// moved\nint main(void) { return 0; }\n");
        std::fs::write(cwd.join("main.c"), "uncommitted").unwrap();
        let pinned: Survey = decode(&survey(cwd, "demo").unwrap()).unwrap();
        assert_eq!(pinned.revision, head);
        assert_eq!(pinned.format, Format::Both);
        let seed = pinned.prior_outline.unwrap();
        let outline: Outline = decode(&seed).unwrap();
        let first = outline_articles(&outline).next().unwrap();
        assert_eq!(first.source.start, 2);
        assert!(outline_evidence_inventory(&seed).covers("entry", &first.source));
        assert_eq!(snapshot(cwd, "demo").unwrap().revision, old);
        assert!(!cwd.join("docs").exists());
    }

    #[test]
    fn comment_deletions_may_shift_anchors_but_not_reverse_them() {
        let padding = "    tick();\n".repeat(26);
        let old = file(&format!(
            "int run(void) {{\n    start();\n    // explanation\n    finish();\n{padding}}}\n"
        ));
        let source = Source {
            path: "a.c".into(),
            symbol: "run".into(),
            start: 2,
            end: 4,
            definition: Some(Definition { start: 1, end: 31 }),
        };
        let next = file(&format!(
            "int run(void) {{\n    start();\n    finish();\n{padding}}}\n"
        ));
        let moved = next.relocate(&old, &source).unwrap();
        assert_eq!((moved.start, moved.end), (2, 3));
        let reversed = file(&format!(
            "int run(void) {{\n    finish();\n    start();\n{padding}}}\n"
        ));
        assert!(reversed.relocate(&old, &source).is_err());
    }

    #[test]
    fn exact_body_must_stay_in_its_definition_and_ambiguous_edits_stop() {
        let old = file("int run(void) {\nreturn 1;\n}\n");
        let source = Source {
            path: "a.c".into(),
            symbol: "run".into(),
            start: 2,
            end: 2,
            definition: Some(Definition { start: 1, end: 3 }),
        };
        let moved = file("int other(void) {\nreturn 1;\n}\nint run(void) {\nreturn 1;\n}\n");
        let next = moved.relocate(&old, &source).unwrap();
        assert_eq!((next.start, next.end), (5, 5));
        assert_eq!(next.definition.unwrap().start, 4);
        let duplicate = file("int run(void) {\nreturn 1;\nreturn 1;\n}\n");
        assert!(duplicate.relocate(&old, &source).is_err());
        assert!(file("int other(void) {\nreturn 1;\n}\n")
            .relocate(&old, &source)
            .is_err());
        let changed = file("int run(void) {\nreturn 2;\n}\n");
        let next = changed.relocate(&old, &source).unwrap();
        assert_eq!((next.start, next.end), (1, 3));
        assert_eq!(source.start, 2);
    }
}
