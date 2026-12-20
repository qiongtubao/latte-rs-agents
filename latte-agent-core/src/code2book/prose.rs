//! Draft-scoped edits of independent text fields. Layout, evidence and
//! dependency changes still use the atomic whole-review patch contract.
use super::*;

pub(crate) struct ProseBatch {
    pub(crate) prompt: String,
    pub(crate) keys: Vec<String>,
    review: OutlineReview,
    template: Value,
}

impl OutlineReview {
    pub(crate) fn prose_batches(
        &self,
        cwd: &Path,
        draft: &str,
        survey: &str,
        evidence: Option<&str>,
        inventory: &EvidenceInventory,
    ) -> Result<Vec<ProseBatch>, String> {
        let Some(keys) = self.correction_keys() else {
            return Ok(vec![]);
        };
        if keys.len() <= 3 || self.issues.is_empty() || self.base != outline_version(draft) {
            return Ok(vec![]);
        }
        let mut fields = BTreeMap::<String, Value>::new();
        for issue in &self.issues {
            let Some((key, path)) = issue
                .target
                .strip_prefix("articles.")
                .and_then(|s| s.split_once('.'))
            else {
                return Ok(vec![]);
            };
            if !matches!(
                path,
                "title"
                    | "question"
                    | "coverage.condition"
                    | "coverage.observe"
                    | "coverage.contrast.condition"
                    | "coverage.contrast.observe"
            ) {
                return Ok(vec![]);
            }
            let mut field = fields
                .entry(key.into())
                .or_insert_with(|| json!({"key":key}));
            for name in path.split('.') {
                field = &mut field[name];
            }
            *field = json!("修订后的文字");
        }
        if keys.len() != fields.len() || !keys.iter().all(|k| fields.contains_key(k)) {
            return Ok(vec![]);
        }
        let outline: Outline = decode(draft)?;
        let order: Vec<_> = outline_articles(&outline)
            .filter(|a| fields.contains_key(&a.key))
            .map(|a| a.key.clone())
            .collect();
        if order.len() != keys.len() {
            return Err("审阅文章与原稿不一致".into());
        }
        let mut batches = vec![];
        for group in order.chunks(3) {
            let mut review: OutlineReview = decode(&compact(self)?)?;
            review.articles = Some(group.to_vec());
            review.issues.retain(|i| {
                group
                    .iter()
                    .any(|key| i.target.starts_with(&format!("articles.{key}.")))
            });
            review.reason = "按本批阻断字段逐项修订。".into();
            let template = json!({"articles":group.iter().map(|k| &fields[k]).collect::<Vec<_>>()});
            let prompt = review
                .repair_prompt_inner(cwd, draft, survey, evidence, inventory, Some(&template))?
                .ok_or("缺少本批修订材料")?;
            batches.push(ProseBatch {
                prompt,
                keys: group.to_vec(),
                review,
                template,
            });
        }
        Ok(batches)
    }
}

impl ProseBatch {
    pub(crate) fn rows(&self, raw: &str) -> Result<Vec<Value>, String> {
        let input: Value = decode_patch(raw)?;
        let rows = input["articles"].as_array().ok_or("缺少本批 articles")?;
        if rows.len() != self.keys.len()
            || !input.as_object().is_some_and(|o| {
                o.keys()
                    .all(|k| k == "articles" || k == "insertions" && input[k] == json!([]))
            })
        {
            return Err(format!("只提交本批文章 {}", json!(self.keys)));
        }
        fn bind(dst: &mut Value, src: &Value) -> Result<(), String> {
            if let Some(fields) = dst.as_object_mut() {
                for (key, value) in fields {
                    bind(value, &src[key])?;
                }
            } else {
                let text = src.as_str().ok_or("请按本批模板填写所有文字字段")?;
                *dst = json!(text);
            }
            Ok(())
        }
        let mut edits = Vec::new();
        for mut row in self.template["articles"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
        {
            let item = rows
                .iter()
                .find(|r| r["key"] == row["key"])
                .ok_or_else(|| format!("缺少待修文章 {}", row["key"]))?;
            bind(&mut row, item)?;
            edits.push(row);
        }
        Ok(edits)
    }

    pub(crate) fn check(
        &self,
        cwd: &Path,
        draft: &str,
        survey: &str,
        raw: &str,
        inventory: &EvidenceInventory,
        evidence: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        let rows = self.rows(raw)?;
        self.review.apply(
            cwd,
            draft,
            survey,
            &json!({"articles":rows}).to_string(),
            inventory,
            evidence,
        )?;
        Ok(rows)
    }
}
