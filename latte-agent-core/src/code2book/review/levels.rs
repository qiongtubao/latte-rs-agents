//! Structural acceptance belongs to the engine. A model can only decide
//! one article. Rebuild the parent view from the current ledger on each
//! receipt so a reopened dependency cannot leave a stale chapter approval.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::code2book) struct Levels {
    layout_version: Vec<u8>,
    #[serde(default)]
    chapter_versions: BTreeMap<String, String>,
    #[serde(default)]
    part_versions: Vec<String>,
    // Empty lists denote complete chapters. Keep pending keys in reading order.
    pending_by_chapter: BTreeMap<String, Vec<String>>,
}

impl Levels {
    pub(super) fn collect(outline: &Outline, ledger: &Ledger) -> Result<Self, String> {
        let mut chapter_versions = BTreeMap::new();
        let mut part_versions = Vec::new();
        let mut pending_by_chapter = BTreeMap::new();
        if outline.parts.is_empty() || outline.promise.trim().is_empty() {
            return Err("全书验收缺少目标或分编".into());
        }
        for part in &outline.parts {
            if part.chapters.is_empty() {
                return Err(format!("全书验收缺少章节：{}", part.title));
            }
            let mut children = Vec::new();
            for chapter in &part.chapters {
                if chapter.key.trim().is_empty()
                    || chapter.goal.trim().is_empty()
                    || chapter.articles.is_empty()
                {
                    return Err(format!("章节验收缺少标识、目标或文章：{}", chapter.key));
                }
                // Bind ordered membership and dependency-aware article versions.
                // Approval status is tracked separately and may change on retry.
                let articles = chapter
                    .articles
                    .iter()
                    .map(|a| {
                        let version = ledger.version(&a.key).ok_or_else(|| {
                            format!("章节 {} 缺少文章 {} 的审阅版本", chapter.key, a.key)
                        })?;
                        Ok::<_, String>((&a.key, version))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let version = publication::sha256(
                    compact(&(&chapter.key, &chapter.title, &chapter.goal, articles))?.as_bytes(),
                );
                children.push(version.clone());
                chapter_versions.insert(chapter.key.clone(), version);
                let pending = chapter
                    .articles
                    .iter()
                    .filter(|article| !ledger.approved(&article.key))
                    .map(|article| article.key.clone())
                    .collect();
                if pending_by_chapter
                    .insert(chapter.key.clone(), pending)
                    .is_some()
                {
                    return Err(format!("章节验收标识重复：{}", chapter.key));
                }
            }
            part_versions.push(publication::sha256(
                compact(&(&part.title, &part.goal, children))?.as_bytes(),
            ));
        }
        let layout = compact(&(&outline.title, &outline.promise, &part_versions))?;
        Ok(Self {
            layout_version: outline_version(&layout),
            chapter_versions,
            part_versions,
            pending_by_chapter,
        })
    }

    // Pre-upgrade checkpoints bound the layout separately. The caller still
    // verifies every article version and status against the same saved ledger.
    pub(super) fn verify_saved(&self, saved: &Self, outline: &Outline) -> Result<(), String> {
        if saved == self {
            return Ok(());
        }
        if saved.chapter_versions.is_empty()
            && saved.part_versions.is_empty()
            && saved.pending_by_chapter == self.pending_by_chapter
        {
            let layout = compact(&(&outline.title, &outline.promise, &fields(outline)["layout"]))?;
            if saved.layout_version == outline_version(&layout) {
                return Ok(());
            }
        }
        Err("章节归属、目标或验收状态已变化，请重新审阅大纲".into())
    }

    pub(super) fn require_book(&self) -> Result<(), String> {
        if let Some((key, pending)) = self.pending_by_chapter.iter().find(|(_, v)| !v.is_empty()) {
            return Err(format!("章节 {key} 仍有文章未通过：{}", pending.join(", ")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> Value {
        let chapter = |id: &str, after: &[&str]| {
            json!({"key":id,"title":format!("章节标题{id}"),"goal":format!("章节目标{id}"),
                "articles":[{"key":format!("page-{id}"),"title":format!("文章{id}"),
                    "question":format!("如何验证{id}"),"after":after,
                    "source":{"path":"lib.c","symbol":"run","start":1,"end":2}}]})
        };
        json!({"title":"全书标题","promise":"全书目标","parts":[{"title":"开始","goal":"分编目标",
            "chapters":[chapter("one",&[]),chapter("two",&["page-one"]),chapter("three",&[])]}]})
    }

    #[test]
    fn article_gets_only_local_claims_and_direct_dependencies() {
        let text = draft().to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let pass = round
            .compile_decision(r#"{"decision":"pass","reason":"已核对"}"#)
            .unwrap();
        assert!(round.advance_batch(&pass, &text, None).unwrap());
        let mut vars = Default::default();
        let evidence = json!({"page-two":{"code":["1 local"]},"page-three":{"code":["1 other"]}});
        round.prompt_vars(
            Path::new("."),
            &text,
            Some(&evidence.to_string()),
            &mut vars,
        );
        let prompt = round.item_prompt(&vars).unwrap();
        for local in ["文章one", "如何验证two", "1 local"] {
            assert!(prompt.contains(local), "{local}");
        }
        for outer in [
            "全书标题",
            "全书目标",
            "分编目标",
            "章节标题",
            "章节目标",
            "文章three",
            "1 other",
        ] {
            assert!(!prompt.contains(outer), "{outer}");
        }
        assert!(round
            .compile_decision(r#"{"decision":"blocked","reason":"固定实验与代码矛盾"}"#)
            .is_err());
        let revise = round
            .compile_decision(
                r#"{"decision":"revise","changes":[{"slot":"question","reason":"收窄问题"}]}"#,
            )
            .unwrap();
        let receipt = parse_record(&round.bind(&revise, &text).unwrap()).unwrap();
        let levels = receipt.levels.unwrap();
        assert!(levels.pending_by_chapter["one"].is_empty());
        assert_eq!(levels.pending_by_chapter["two"], ["page-two"]);
        assert_eq!(levels.pending_by_chapter["three"], ["page-three"]);
        assert!(levels.require_book().is_err());
    }

    #[test]
    fn parent_receipts_bind_order_goals_and_transitive_dependencies() {
        let mut raw = draft();
        let text = raw.to_string();
        let mut round = ReviewRound::new(&text, None).unwrap();
        round.schedule_items(&text, "{}").unwrap();
        let saved = loop {
            let pass = round
                .compile_decision(r#"{"decision":"pass","reason":"已核对"}"#)
                .unwrap();
            if !round.advance_batch(&pass, &text, None).unwrap() {
                break parse_record(&round.bind(&pass, &text).unwrap()).unwrap();
            }
        };
        assert!(saved.complete_for(&text));
        let mut legacy = parse_record(&render_review(&saved).unwrap()).unwrap();
        let levels = legacy.levels.as_mut().unwrap();
        let outline: Outline = decode(&text).unwrap();
        levels.chapter_versions.clear();
        levels.part_versions.clear();
        levels.layout_version = outline_version(
            &compact(&(
                &outline.title,
                &outline.promise,
                &fields(&outline)["layout"],
            ))
            .unwrap(),
        );
        require_complete(&outline, &legacy).unwrap();
        legacy.levels.as_mut().unwrap().layout_version.clear();
        assert!(require_complete(&outline, &legacy).is_err());
        let ledger = saved.ledger.as_ref().unwrap();
        raw["parts"][0]["chapters"][1]["goal"] = json!("改变章目标");
        let changed: Outline = decode(&raw.to_string()).unwrap();
        assert!(require_complete(&changed, &saved).is_err());
        raw = draft();
        raw["parts"][0]["chapters"]
            .as_array_mut()
            .unwrap()
            .swap(1, 2);
        let moved: Outline = decode(&raw.to_string()).unwrap();
        assert!(require_complete(&moved, &saved).is_err());
        raw["parts"][0]["chapters"][0]["articles"][0]["question"] = json!("新问题");
        let revised: Outline = decode(&raw.to_string()).unwrap();
        let current = versions(&revised).unwrap().ledger(Some(ledger)).unwrap();
        let levels = Levels::collect(&revised, &current).unwrap();
        assert_eq!(levels.pending_by_chapter["one"], ["page-one"]);
        assert_eq!(levels.pending_by_chapter["two"], ["page-two"]);
        assert!(levels.pending_by_chapter["three"].is_empty());
        assert!(levels.require_book().is_err());
    }

    #[test]
    fn renewed_approvals_change_only_dependent_ancestors() {
        let mut raw = draft();
        let other = raw["parts"][0]["chapters"]
            .as_array_mut()
            .unwrap()
            .pop()
            .unwrap();
        raw["parts"].as_array_mut().unwrap().push(json!({
            "title":"独立分编", "goal":"独立学习目标", "chapters":[other]
        }));
        let approve = |raw: &Value, prior: Option<&Ledger>| {
            let outline: Outline = decode(&raw.to_string()).unwrap();
            let ledger = versions(&outline).unwrap().ledger(prior).unwrap();
            let keys = ledger.open();
            let approved = ledger
                .decide(
                    keys.iter().map(|key| (key.as_str(), Status::Approved)),
                    true,
                )
                .unwrap();
            let receipt = Levels::collect(&outline, &approved).unwrap();
            receipt.require_book().unwrap();
            (receipt, approved)
        };
        let (old, ledger) = approve(&raw, None);
        raw["parts"][0]["chapters"][0]["articles"][0]["question"] = json!("新问题");
        let (updated, fresh) = approve(&raw, Some(&ledger));
        assert_eq!(old.pending_by_chapter, updated.pending_by_chapter);
        for id in ["one", "two"] {
            assert_ne!(old.chapter_versions[id], updated.chapter_versions[id]);
        }
        assert_eq!(
            old.chapter_versions["three"],
            updated.chapter_versions["three"]
        );
        assert_ne!(old.part_versions[0], updated.part_versions[0]);
        assert_eq!(old.part_versions[1], updated.part_versions[1]);
        assert_ne!(old.layout_version, updated.layout_version);
        assert_eq!(approve(&raw, Some(&fresh)).0, updated);
    }
}
