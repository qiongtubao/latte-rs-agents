//! Draft-scoped edits with engine-bound call excerpts. Layout and
//! dependency changes still use the atomic whole-review patch contract.
use super::*;

pub(super) fn prose_slot(field: &str) -> Option<&'static str> {
    Some(match field {
        "title" => "title",
        "question" => "question",
        "reader.goal" => "goal",
        "coverage.condition" => "condition",
        "coverage.observe" => "observe",
        "coverage.contrast.condition" => "contrast_condition",
        "coverage.contrast.observe" => "contrast_observe",
        _ => return None,
    })
}

fn slot_template(slots: &BTreeMap<&str, String>) -> Value {
    Value::Object(slots.keys().map(|name| (name.to_string(), json!("修订后的文字"))).collect())
}

// A rendered prompt omits the revision, authorization inventory and some
// validation inputs. Frame these separately so identical excerpts from
// different snapshots cannot authorize the same saved response.
fn binding(parts: &[&[u8]]) -> Vec<u8> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(b"code2book/prose/v2");
    for part in parts {
        hash.update(&(part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finish().as_ref().to_vec()
}

// Keep the full survey (including pinned revision and routing) global.
// Article evidence and supplemental permissions are keyed by article. The
// final apply still validates the entire current inventory and all siblings.
struct EvidenceBasis {
    survey: Vec<u8>,
    entries: BTreeMap<String, Value>,
}

impl EvidenceBasis {
    fn new(survey: &str, evidence: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            survey: outline_version(survey),
            entries: evidence.map(decode).transpose()?.unwrap_or_default(),
        })
    }

    fn for_keys(&self, inventory: &EvidenceInventory, keys: &[String]) -> Result<Vec<u8>, String> {
        let scoped = keys.iter().map(|key| {
            let extra = self.entries.get("$supplemental")
                .and_then(|items| items.get(key.as_str()))
                .map(|value| (value, self.entries.get("$supplement_version")));
            (key, inventory.0.get(key), self.entries.get(key), extra)
        }).collect::<Vec<_>>();
        Ok(binding(&[&self.survey, compact(&scoped)?.as_bytes()]))
    }
}

pub(crate) struct ProseBatch {
    evidence_id: Vec<u8>,
    review_id: Vec<u8>,
    slots: BTreeMap<&'static str, String>,
    pub(crate) prompt: String,
    pub(crate) keys: Vec<String>,
    review: OutlineReview,
    // Only sibling diagnostics already present on this exact base draft.
    // Never serialized into a receipt or passed to the final merge.
    deferred: Vec<Issue>,
    template: Value,
    citations: BTreeMap<String, Value>,
    can_add_contrast: BTreeSet<String>,
}

// Keep the same indexed definition and all previously established call edges.
// The exceptional fourth excerpt must still be reproducible from pinned code.
pub(super) fn citation_patch(cwd: &Path, survey: &Survey, article: &Article) -> Option<Value> {
    let route = survey.route.as_ref()?;
    let defs = planning::indexed_definitions(survey);
    let before = route.fixed_targets(article, &defs);
    let source = &article.source;
    if !before.iter().any(|(caller, _)| caller == &source.symbol) {
        return None;
    }
    let span = indexed_definition(survey, source)?;
    let window = |start: usize| Source {
        start,
        end: span.end.min(start.saturating_add(MAX_EXCERPT - 1)),
        definition: None,
        ..source.clone()
    };
    let mut next = article.clone();
    if planning::verified_extension(cwd, survey, article) {
        let extra = next.supporting_sources.pop()?;
        if extra.start < span.start || extra.end > span.end {
            return None;
        }
        next.source = window(extra.start);
        if let Some(extra) = planning::fixed_call_extension(cwd, survey, &next) {
            next.supporting_sources.push(extra);
        }
    } else {
        if span.end.checked_sub(span.start)? >= MAX_EXCERPT * (MAX_SUPPORTING_SOURCES + 1) {
            return None;
        }
        next.supporting_sources.retain(|s| {
            !(s.path == source.path
                && s.symbol == source.symbol
                && s.start >= span.start
                && s.end <= span.end)
        });
        let mut windows = (span.start..=span.end).step_by(MAX_EXCERPT).map(window);
        next.source = windows.next()?;
        next.supporting_sources.extend(windows);
        if next.supporting_sources.len() > MAX_SUPPORTING_SOURCES {
            return None;
        }
    }
    if next.source.citation() == source.citation()
        || !before.is_subset(&route.fixed_targets(&next, &defs))
    {
        return None;
    }
    Some(json!({"source":next.source,"supporting_sources":next.supporting_sources}))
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
        let needs_source = self.issues.iter().any(|i| i.target.ends_with(".source"));
        // Nested experiment edits are easy to close at the wrong level.
        // Collect one article at a time, then validate the entire patch.
        let nested = self.issues.iter().any(|i| i.target.contains(".coverage."));
        let mut slots = BTreeMap::new();
        let local_text = keys.len() == 1
            && self.issues.iter().all(|i| {
                i.alternatives.is_empty()
                    && i.target
                        .strip_prefix(&format!("articles.{}.", keys[0]))
                        .is_some_and(|field| {
                            let Some(slot) = prose_slot(field) else {
                                return false;
                            };
                            slots.insert(slot, format!("/{}", field.replace('.', "/")));
                            true
                        })
            });
        if !local_text {
            slots.clear();
        }
        if (!local_text && (keys.len() == 1 || (keys.len() <= 3 && !needs_source && !nested)))
            || self.issues.is_empty()
            || self.base != outline_version(draft)
        {
            return Ok(vec![]);
        }
        let outline: Outline = decode(draft)?;
        let pinned = needs_source.then(|| decode::<Survey>(survey)).transpose()?;
        let mut patches = BTreeMap::new();
        let mut fields = BTreeMap::<String, Value>::new();
        for issue in &self.issues {
            let Some((key, path)) = issue
                .target
                .strip_prefix("articles.")
                .and_then(|s| s.split_once('.'))
            else {
                return Ok(vec![]);
            };
            if path == "source" {
                let Some(patch) = outline_articles(&outline)
                    .find(|a| a.key == key)
                    .and_then(|a| citation_patch(cwd, pinned.as_ref()?, a))
                else {
                    return Ok(vec![]);
                };
                patches.insert(key.to_owned(), patch);
                continue;
            }
            if !matches!(
                path,
                "title"
                    | "question"
                    | "reader.goal"
                    | "coverage.stages"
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
            *field = if path == "coverage.stages" {
                json!(["entry|branch|state|result"])
            } else {
                json!("修订后的文字")
            };
        }
        if keys.len() != fields.len() || !keys.iter().all(|k| fields.contains_key(k)) {
            return Ok(vec![]);
        }
        let order: Vec<_> = outline_articles(&outline)
            .filter(|a| fields.contains_key(&a.key))
            .map(|a| a.key.clone())
            .collect();
        if order.len() != keys.len() {
            return Err("审阅文章与原稿不一致".into());
        }
        let basis = EvidenceBasis::new(survey, evidence)?;
        // Includes the exact draft base and findings deferred to sibling batches.
        let record = compact(self)?;
        let review_id = outline_version(&record);
        let mut batches = vec![];
        for group in order.chunks(if nested { 1 } else { 3 }) {
            let mut review: OutlineReview = decode(&record)?;
            review.articles = Some(group.to_vec());
            let (local, deferred) = review.issues.into_iter().partition(|i| {
                group.iter().any(|key| i.target.starts_with(&format!("articles.{key}.")))
            });
            review.issues = local;
            review.reason = "按本批阻断字段逐项修订。".into();
            let template = json!({"articles":group.iter().map(|k| &fields[k]).collect::<Vec<_>>()});
            let wire = if local_text {
                slot_template(&slots)
            } else {
                template.clone()
            };
            let mut prompt = review
                .repair_prompt_inner(cwd, draft, survey, evidence, inventory, Some(&wire))?
                .ok_or("缺少本批修订材料")?;
            let citations: BTreeMap<_, _> = group
                .iter()
                .filter_map(|k| patches.remove(k).map(|p| (k.clone(), p)))
                .collect();
            if !citations.is_empty() {
                prompt.push_str(&format!(
                    "\n引擎已安排的引文范围（只读）{}",
                    json!(citations)
                ));
            }
            let can_add_contrast = outline_articles(&outline)
                .filter(|a| {
                    group.contains(&a.key) && fields[&a.key]["coverage"]["stages"].is_array()
                })
                .filter(|a| {
                    a.coverage
                        .as_ref()
                        .is_some_and(|c| c.contrast.is_none() && c.case_id.is_none())
                })
                .map(|a| a.key.clone())
                .collect();
            batches.push(ProseBatch {
                evidence_id: basis.for_keys(inventory, group)?,
                review_id: review_id.clone(),
                slots: slots.clone(),
                can_add_contrast,
                citations,
                prompt,
                keys: group.to_vec(),
                review,
                deferred,
                template,
            });
        }
        Ok(batches)
    }
}

impl ProseBatch {
    pub(crate) fn receipt_digest(&self, rendered_prompt: &str) -> Vec<u8> {
        binding(&[&self.evidence_id, &self.review_id, rendered_prompt.as_bytes()])
    }

    pub(crate) fn rows(&self, raw: &str) -> Result<Vec<Value>, String> {
        if !self.slots.is_empty() {
            // Some writers wrap a single edit in the full patch envelope.
            // Unwrap only an exact match for this batch's sole article.
            let key = self.keys.first().filter(|_| self.keys.len() == 1)
                .ok_or("文字槽位必须绑定单篇文章")?;
            let input: Value = decode(raw)?;
            let mut fields = match input.as_object() {
                Some(obj) if obj.len() == 1 && obj.contains_key("articles") => {
                    let Some([item]) = input["articles"].as_array().map(Vec::as_slice) else {
                        return Err("只提交当前文章".into());
                    };
                    if item["key"].as_str() != Some(key.as_str()) {
                        return Err("修订文章与当前任务不匹配".into());
                    }
                    item.clone()
                }
                Some(obj) if obj.len() == 1 && obj.get(key).is_some_and(Value::is_object) => input[key].clone(),
                _ => input,
            };
            if let Some(id) = fields.as_object_mut().and_then(|o| o.remove("key")) {
                if id.as_str() != Some(key.as_str()) {
                    return Err("修订文章与当前任务不匹配".into());
                }
            }
            // The writer can use flat slots or the canonical article shape.
            // Reconstruct the entire accepted input from authorized paths:
            // mixed shapes, extra siblings and partial edits must all fail.
            let retry = || format!(
                "仅提交这一个扁平 JSON 对象，填齐所有键，删除额外字段，不要使用点路径或嵌套对象。模板 {}",
                slot_template(&self.slots)
            );
            let nested = fields.get("coverage").is_some() || fields.get("reader").is_some();
            let mut row = self.template["articles"][0].clone();
            let mut accepted = if nested { row.clone() } else { json!({}) };
            if nested {
                accepted.as_object_mut().unwrap().remove("key");
            }
            for (slot, path) in &self.slots {
                let input = if nested { fields.pointer(path) } else { fields.get(*slot) };
                let value = input.and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| format!("缺少修订文字 {slot}。{}", retry()))?;
                if nested {
                    *accepted.pointer_mut(path).ok_or("修订模板与字段不匹配")? = json!(value);
                } else {
                    accepted[*slot] = json!(value);
                }
                *row.pointer_mut(path).ok_or("修订模板与字段不匹配")? = json!(records::plain_inline(value));
            }
            if fields != accepted {
                return Err(retry());
            }
            return Ok(vec![row]);
        }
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
            if dst.is_array() {
                let stages: Vec<String> =
                    serde_json::from_value(src.clone()).map_err(|_| "stages 必须是阶段数组")?;
                if !records::valid_stages(&stages) {
                    return Err("stages 必须列出一到两个不同的流程环节".into());
                }
                *dst = json!(stages);
            } else if let Some(fields) = dst.as_object_mut() {
                for (key, value) in fields {
                    bind(value, &src[key])?;
                }
            } else {
                let text = src.as_str().ok_or("请按本批模板填写所有文字字段")?;
                *dst = json!(records::plain_inline(text));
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
            // A new branch needs its paired observation in the same patch.
            // Never enable stage or contrast rewrites on sibling articles.
            if row["key"]
                .as_str()
                .is_some_and(|key| self.can_add_contrast.contains(key))
                && item["coverage"]["stages"]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|v| v == "branch"))
            {
                row["coverage"]["contrast"] = json!({"condition":"对照条件","observe":"对照观察"});
                if !item["coverage"]["contrast"].is_object() {
                    return Err(format!(
                        "branch 缺少对照，需同时提交 coverage.contrast {}",
                        row["coverage"]["contrast"]
                    ));
                }
            }
            bind(&mut row, item)?;
            if let Some(patch) = row["key"].as_str().and_then(|k| self.citations.get(k)) {
                row["source"] = patch["source"].clone();
                row["supporting_sources"] = patch["supporting_sources"].clone();
            }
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
        if EvidenceBasis::new(survey, evidence)?.for_keys(inventory, &self.keys)? != self.evidence_id {
            return Err("修订任务的源码或审阅证据已变化，请重新生成本批任务".into());
        }
        let rows = self.rows(raw)?;
        self.review.apply_inner(
            cwd,
            draft,
            survey,
            &json!({"articles":rows}).to_string(),
            inventory,
            evidence,
            &self.deferred,
        ).map_err(|error| {
            if self.slots.len() > 1 && self.slots.keys().all(|slot| matches!(*slot, "title" | "question" | "goal")) {
                format!("{error} 请同时返回全部指定字段，不得只提交一项。模板 {}", slot_template(&self.slots))
            } else {
                error
            }
        })?;
        Ok(rows)
    }
}
