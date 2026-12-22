//! Structural acceptance belongs to the engine. A model can only decide
//! one article. Rebuild the parent view from the current ledger on each
//! receipt so a reopened dependency cannot leave a stale chapter approval.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::code2book) struct Levels {
    layout_version: Vec<u8>,
    // Empty lists denote complete chapters. Keep pending keys in reading order.
    pending_by_chapter: BTreeMap<String, Vec<String>>,
}

impl Levels {
    pub(super) fn collect(outline: &Outline, ledger: &Ledger) -> Result<Self, String> {
        let mut pending_by_chapter = BTreeMap::new();
        if outline.parts.is_empty() || outline.promise.trim().is_empty() {
            return Err("全书验收缺少目标或分编".into());
        }
        for part in &outline.parts {
            if part.chapters.is_empty() {
                return Err(format!("全书验收缺少章节：{}", part.title));
            }
            for chapter in &part.chapters {
                if chapter.key.trim().is_empty()
                    || chapter.goal.trim().is_empty()
                    || chapter.articles.is_empty()
                {
                    return Err(format!("章节验收缺少标识、目标或文章：{}", chapter.key));
                }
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
        }
        // The article ledger binds content and upstream versions. Bind the
        // remaining metadata, including goals, membership and ordering, here.
        let fields = fields(outline);
        let layout = compact(&(&outline.title, &outline.promise, &fields["layout"]))?;
        Ok(Self {
            layout_version: outline_version(&layout),
            pending_by_chapter,
        })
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
        assert!(
            round
                .compile_decision(r#"{"decision":"blocked","reason":"固定实验与代码矛盾"}"#)
                .is_err()
        );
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
}
