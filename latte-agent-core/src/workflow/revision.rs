//! Changes are staged against immutable inputs. Only the scheduler publishes
//! an accepted result. A rejected candidate can be corrected but never replaces
//! an upstream artifact or its approval.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

fn overlay(dst: &mut Value, changes: Value) {
    match (dst, changes) {
        (Value::Object(dst), Value::Object(changes)) => {
            for (key, value) in changes {
                overlay(dst.entry(key).or_insert(Value::Null), value);
            }
        }
        (dst, value) => *dst = value,
    }
}

/// Merge only object members explicitly supplied by the author. Arrays have
/// no implicit identity, so editing one requires an explicit replacement.
/// Deserialize the whole result to enforce the domain's types and unknown-key
/// policy even for changes several levels below the root.
pub(crate) fn merge_fields<T: Serialize + DeserializeOwned>(
    base: Option<&T>,
    changes: Value,
    normalize: impl FnOnce(&mut Value),
) -> Result<T, String> {
    if !changes.is_object() {
        return Err("字段补丁必须为对象".into());
    }
    let mut next = serde_json::to_value(base).map_err(|e| e.to_string())?;
    overlay(&mut next, changes);
    normalize(&mut next);
    serde_path_to_error::deserialize(next).map_err(|e| e.to_string())
}

/// A JSON Pointer in the submitted result, never a path in the schema or
/// the assembled article. The empty pointer requires a full resubmission.
#[derive(Serialize, Debug)]
pub(crate) struct Issue {
    pub(crate) path: String,
    pub(crate) code: String,
    pub(crate) message: String,
}

#[derive(Debug)]
pub(crate) struct Rejection {
    pub(crate) message: String,
    pub(crate) issues: Vec<Issue>,
}

impl From<String> for Rejection {
    fn from(message: String) -> Self {
        Self { message, issues: Vec::new() }
    }
}

pub(crate) fn pointer_key(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

#[derive(Default)]
pub(super) struct Candidate {
    pub(super) revision: u32,
    issues: Vec<Issue>,
    allowed: BTreeSet<String>,
    pub(super) value: Option<Value>,
    pub(super) surrounding: Option<(String, String)>,
}

impl Candidate {
    // A model may echo the entire JSONL plan in response to a field-level
    // correction. Treat that echo as a patch against the same ordered records,
    // never as permission to overwrite unrelated portions of the plan.
    pub(super) fn scoped_records(&self, submitted: Option<Value>) -> Result<Option<Value>, String> {
        let Some(base) = &self.value else {
            return Ok(submitted);
        };
        let Some(rows) = base.get("records").and_then(Value::as_array) else {
            return Ok(submitted);
        };
        if self.allowed.is_empty() || !self.allowed.iter().all(|p| p.starts_with("/records/")) {
            return Ok(submitted);
        }
        let raw = submitted.as_ref().ok_or("仅能修订已有目录的指定字段")?;
        let next = raw
            .get("records")
            .and_then(Value::as_array)
            .ok_or("请沿用原目录或提交局部补丁")?;
        if rows.len() != next.len()
            || rows.iter().zip(next).enumerate().any(|(i, (old, new))| {
                old.get("record") != new.get("record")
                    || (old.get("key") != new.get("key")
                        && !self.allowed.contains(&format!("/records/{i}/key")))
            })
        {
            return Err("目录记录数量、顺序或标识发生变化，请按原编号提交局部补丁".into());
        }
        self.merge_allowed(base, raw).map(Some)
    }

    pub(super) fn scoped_experiments(&self, raw: Value) -> Result<Value, String> {
        let Some(base) = &self.value else {
            return Ok(raw);
        };
        if self.allowed.is_empty() || !self.allowed.iter().all(|p| p.starts_with("/articles/")) {
            return Ok(raw);
        }
        let old = base["articles"]
            .as_array()
            .ok_or("原实验批次缺少 articles")?;
        let new = raw["articles"].as_array().ok_or("实验批次缺少 articles")?;
        if old.len() != new.len()
            || old
                .iter()
                .zip(new)
                .any(|(a, b)| a.get("key") != b.get("key"))
        {
            return Err("实验批次必须保留原文章数量、顺序和 key".into());
        }
        self.merge_allowed(base, &raw)
    }

    // Combine only a structurally checked, incomplete patch and a delta
    // against the same snapshot. Keep incoming indices stable for diagnostics.
    pub(super) fn complete_article_patch(&self, raw: &mut Value) -> Result<bool, String> {
        if !matches!(self.issues.as_slice(), [issue] if issue.code == "incomplete_article_patch") {
            return Ok(false);
        }
        let Some(base) = &self.value else { return Ok(false) };
        if raw.get("base").and_then(Value::as_str).is_none() || raw["base"] != base["base"] {
            return Err("补丁版本不匹配，请原样复制 base".into());
        }
        let Some(previous) = base["changes"].as_array() else { return Ok(false) };
        let Some(rows) = raw.get_mut("changes").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let fields: BTreeSet<_> = rows.iter().filter_map(|r| r["target"].as_str()).collect();
        if fields.len() != rows.len() || rows.is_empty() {
            return Ok(false);
        }
        let carried: Vec<_> = previous.iter().filter(|row| {
            row["target"].as_str().is_some_and(|key| !fields.contains(key))
        }).cloned().collect();
        let gained = !carried.is_empty() && rows.len() + carried.len() > previous.len();
        if gained {
            rows.extend(carried);
        }
        Ok(gained)
    }

    pub(super) fn only_unchanged(&self) -> bool {
        !self.issues.is_empty() && self.issues.iter().all(|i| i.code == "unchanged")
    }

    fn can_retry_article(&self) -> bool {
        !self.allowed.is_empty() && !self.issues.is_empty() && self.issues.iter().all(|i| {
            matches!(i.code.as_str(),
                "article_field" | "article_note" | "article_patch" | "unchanged" | "sentence"
                | "unresolved_finding")
        })
    }

    pub(super) fn article_scope(&self) -> Option<&BTreeSet<String>> {
        self.can_retry_article().then_some(&self.allowed)
    }

    // Keep correction transport identical to the writer's first submission.
    // The candidate owns array positions, including nested glossary paths.
    // Never advertise a partial scope unless the same merge can enforce it.
    pub(super) fn article_changes(&self) -> Option<(Value, Value)> {
        if !self.can_retry_article() {
            return None;
        }
        let rows = self.value.as_ref()?.get("changes")?.as_array()?;
        let mut edits = BTreeMap::new();
        let mut issues = Vec::new();
        for issue in &self.issues {
            let (index, field) = issue.path.strip_prefix("/changes/")?.split_once('/')?;
            let index = index.parse::<usize>().ok()?;
            let target = rows.get(index)?.get("target")?.as_str()?;
            issues.push(serde_json::json!({"target":target,"message":issue.message}));
            if !self.allowed.contains(&issue.path) {
                continue;
            }
            let edit = edits.entry(index).or_insert_with(|| {
                serde_json::json!({"target":target,"value":{}})
            });
            if field == "value" {
                edit["value"] = Value::from("按原字段类型填写修订值");
            } else if target == "explanation" && issue.code == "sentence" {
                let key = field.strip_prefix("value/")?;
                let ordinal = key.strip_prefix('s')?.parse::<usize>().ok()?;
                if ordinal == 0 || key != format!("s{ordinal}") {
                    return None;
                }
                edit["value"][key] = Value::from("修订后的一句。");
            } else if target == "terms" {
                let key = field.strip_prefix("value/")?.replace("~1", "/").replace("~0", "~");
                edit["value"][key] = Value::from("修订后的释义");
            } else {
                return None;
            }
        }
        let example = serde_json::json!({"changes":edits.into_values().collect::<Vec<_>>()});
        Some((example, Value::Array(issues)))
    }

    // A native article retry can be a plain object containing only the
    // rejected fields. Resolve row identities before interpreting the original
    // JSON pointers. A partial array never replaces the original array.
    pub(super) fn article_retry(&self, raw: &Value) -> Result<Option<Value>, String> {
        let Some(base) = &self.value else {
            return Ok(None);
        };
        if !self.can_retry_article() {
            return Ok(None);
        }
        // A retry can echo just one rejected change. Normalize only the
        // exact row shape, then use the same identity and pointer checks.
        let wrapped;
        let raw = if base["changes"].is_array()
            && raw.as_object().is_some_and(|row| row.len() == 2
                && row.get("target").is_some_and(Value::is_string) && row.contains_key("value"))
        {
            wrapped = serde_json::json!({"changes":[raw]});
            &wrapped
        } else {
            raw
        };
        let mut aligned = raw.clone();
        let Some(incoming) = aligned.as_object_mut() else {
            return Ok(None);
        };
        // Transport metadata is never part of a patch or an approval.
        // Bind it to this candidate before projecting the submitted rows.
        if base.get("changes").is_some() && incoming.contains_key("revision") {
            if incoming.remove("revision") != Some(Value::from(self.revision)) {
                return Err("候选版本已变化".into());
            }
            if incoming.get("status").and_then(Value::as_str) == Some("ok") {
                incoming.remove("status");
            }
        }
        if incoming.keys().any(|k| base.get(k).is_none()) {
            return Err("修订包含原候选之外的字段".into());
        }
        let kind = if base.get("changes").is_some() {
            if base.get("base").and_then(Value::as_str).is_none()
                || raw.get("base").is_some_and(|id| id != &base["base"])
            {
                return Err("补丁版本不匹配".into());
            }
            Some(("changes", "target"))
        } else if base.get("notes").is_some_and(Value::is_array) {
            Some(("notes", "line"))
        } else {
            None
        };
        if let Some((list, key)) = kind {
            let old = base[list].as_array().ok_or("原候选缺少修订列表")?;
            let rows = raw[list].as_array().ok_or("修订缺少列表")?;
            let mut selected = vec![Value::Null; old.len()];
            for row in rows {
                let id = row.get(key).ok_or("修订缺少原始标识")?;
                let mut matches = old
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.get(key) == Some(id));
                let (index, original) = matches.next().ok_or("修订标识超出本批范围")?;
                if matches.next().is_some()
                    || !selected[index].is_null()
                    || row
                        .as_object()
                        .unwrap()
                        .keys()
                        .any(|k| original.get(k).is_none())
                {
                    return Err("修订标识重复或字段不在本批范围".into());
                }
                selected[index] = row.clone();
            }
            aligned[list] = Value::Array(selected);
        }
        // Keep omitted fields in the rejected candidate. The assembled draft
        // must still pass the ordinary validators before it can be returned.
        let mut merged = base.clone();
        let mut supplied = false;
        for path in &self.allowed {
            if let Some(value) = aligned.pointer(path) {
                *merged.pointer_mut(path).ok_or("原结果中不存在修订字段")? = value.clone();
                supplied = true;
            }
        }
        if !supplied {
            return Err("重交结果缺少本次要求修订的字段".into());
        }
        Ok(Some(merged))
    }

    fn merge_allowed(&self, base: &Value, raw: &Value) -> Result<Value, String> {
        let mut merged = base.clone();
        for path in &self.allowed {
            let value = raw
                .pointer(path)
                .ok_or_else(|| format!("重交结果缺少 {path}"))?;
            *merged.pointer_mut(path).ok_or("原结果中不存在修订字段")? = value.clone();
        }
        Ok(merged)
    }

    // A scoped review declares the only stable identities in this array.
    // Stage edits in memory; the ordinary domain validator still checks the
    // entire patch. Structural changes stand alone.
    pub(super) fn merge_article_correction(&self, keys: &[String], incoming: &Value) -> Option<Value> {
        fn rows<'a>(value: &'a Value, keys: &[String]) -> Option<&'a Vec<Value>> {
            if !value.as_object()?.keys().all(|k| k=="articles" || k=="insertions" && value[k]==serde_json::json!([])) {
                return None;
            }
            let articles = value.get("articles")?.as_array()?;
            let mut seen = BTreeSet::new();
            for row in articles {
                let key = row.get("key")?.as_str()?;
                if !keys.iter().any(|k| k == key) || !seen.insert(key) { return None; }
            }
            Some(articles)
        }
        let changes = rows(incoming, keys)?;
        if changes.is_empty() {
            return None;
        }
        let mut articles = rows(self.value.as_ref()?, keys)?.clone();
        for change in changes {
            let Some(row) = articles.iter_mut().find(|row| row["key"] == change["key"]) else {
                articles.push(change.clone());
                continue;
            };
            // A replacement supersedes a rejected append from the previous
            // turn. If both were sent together, leave validation to the domain.
            if change.get("supporting_sources").is_some_and(Value::is_array)
                && change.get("add_sources").is_none()
            {
                row.as_object_mut()?.remove("add_sources");
            }
            for (field, value) in change.as_object()? {
                if field == "coverage" {
                    overlay(&mut row[field], value.clone());
                } else {
                    row[field] = value.clone();
                }
            }
        }
        // A retry can mention every key while supplying only one field per
        // article. Never treat a change in ordering alone as a field delta.
        if changes.len() == keys.len() {
            articles.sort_by_key(|row| changes.iter().position(|v| v["key"] == row["key"]));
            if articles == *changes {
                return None;
            }
        }
        Some(serde_json::json!({"articles":articles}))
    }

    pub(super) fn stage(
        &mut self,
        value: Value,
        surrounding: Option<(String, String)>,
    ) -> Result<(), String> {
        self.revision = self.revision.checked_add(1).ok_or("候选版本已耗尽")?;
        self.issues.clear();
        self.allowed.clear();
        self.value = Some(value);
        self.surrounding = surrounding;
        Ok(())
    }

    // Bind authoritative diagnostics to this version only. Prefer an
    // existing parent when several diagnostics overlap. Never guess a
    // replacement for root failures or fields absent from this batch.
    pub(super) fn reject(&mut self, failure: Rejection) -> String {
        let Some(value) = self.value.as_ref() else { return failure.message };
        let mut remaining = 4096usize;
        for mut issue in failure.issues {
            issue.message = super::output_excerpt(&issue.message, 240);
            let size = issue.path.len() + issue.message.len() + issue.code.len();
            if size > remaining || self.issues.len() == 32 {
                self.issues.truncate(31);
                self.issues.push(Issue { path: String::new(), code: "truncated".into(),
                    message: "诊断超出上限，请完整提交".into() });
                break;
            }
            remaining -= size;
            self.issues.push(issue);
        }
        let paths: BTreeSet<_> = self.issues.iter().map(|issue| issue.path.as_str()).collect();
        if paths.iter().all(|path| !path.is_empty() && value.pointer(path).is_some()) {
            for path in paths {
                if !path.match_indices('/').skip(1).any(|(i, _)| self.allowed.contains(&path[..i])) {
                    self.allowed.insert(path.to_owned());
                }
            }
        }
        failure.message
    }

    pub(super) fn render(&self, value: &Value) -> String {
        match &self.surrounding {
            Some((before, after)) => format!("{before}{value}{after}"),
            None => value.to_string(),
        }
    }
    // Validation errors may name missing fields. Replacement must instead
    // target an existing parent. Never include candidate values in the index.
    pub(super) fn describe(&self, feedback: &mut Value, error: &str) {
        let Some(value) = self.value.as_ref() else {
            return;
        };
        if !self.issues.is_empty() {
            feedback["revision"] = Value::from(self.revision);
            feedback["issues"] = serde_json::json!(self.issues);
            feedback["allowed_replace_paths"] = serde_json::json!(self.allowed);
            if self.allowed.is_empty() {
                feedback["replace_rule"] = Value::from("本次需要重新提交完整结果。");
            } else {
                let replacements: BTreeMap<_, _> = self.allowed.iter()
                    .map(|path| (path, "按原字段类型填写完整新值")).collect();
                feedback["update_example"] = serde_json::json!({"$workflow_update":{
                    "revision":self.revision,"replace":replacements
                }});
                feedback["replace_rule"] = Value::from("局部修订仅能替换 allowed_replace_paths 中的路径。替换对象时保留其他字段，也可重新提交完整结果。");
            }
            return;
        }
        let mut paths = Vec::new();
        let mut budget = 1536usize;
        let mut queue = std::collections::VecDeque::from([(String::new(), value)]);
        while let Some((parent, node)) = queue.pop_front() {
            let mut add = |key: &str, child| {
                if paths.len() >= 32 || key.len() > 128 {
                    return false;
                }
                let key = pointer_key(key);
                let path = format!("{parent}/{key}");
                let Some(left) = budget.checked_sub(path.len() + 3) else {
                    return false;
                };
                budget = left;
                queue.push_back((path.clone(), child));
                paths.push(path);
                true
            };
            match node {
                Value::Object(fields) => {
                    for (key, child) in fields {
                        if !add(key, child) {
                            break;
                        }
                    }
                }
                Value::Array(items) => {
                    for (i, child) in items.iter().enumerate() {
                        if !add(&i.to_string(), child) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        feedback["revision"] = Value::from(self.revision);
        if !paths.is_empty() {
            // Never teach a repair to overwrite an unrelated first field.
            // Use only paths in the bounded index, including literal dotted
            // dictionary keys. A missing pointer can name an existing parent.
            let target = error.lines().take(32).find_map(|line| {
                let name = line.strip_prefix("候选中不存在 ").unwrap_or(line)
                    .split_whitespace().next()?;
                if name.len() > 1536 {
                    return None;
                }
                if name.starts_with('/') {
                    let mut pointer = name;
                    while !pointer.is_empty() {
                        if paths.iter().any(|p| p == pointer) {
                            return Some(pointer.to_owned());
                        }
                        pointer = pointer.rsplit_once('/')?.0;
                    }
                    return None;
                }
                let literal = format!("/{}", pointer_key(name));
                if paths.contains(&literal) {
                    return Some(literal);
                }
                let (parent, key) = name.split_once('.')?;
                let pointer = format!("/{}/{}", pointer_key(parent), pointer_key(key));
                paths.contains(&pointer).then_some(pointer)
            });
            if let Some(target) = target {
                feedback["update_example"] = serde_json::json!({"$workflow_update":{
                    "revision":self.revision,"replace":{(target):"按原字段类型填写完整新值"}
                }});
            }
            feedback["existing_paths_sample"] = serde_json::json!(paths);
            feedback["replace_rule"] = Value::from(
                "只能替换候选中已有路径。缺字段时完整替换其已存在的父对象，保留其他字段，或提交完整结果。",
            );
        }
    }

    // A stray opening quote before a known pointer is unambiguous only
    // when deleting that one byte yields a valid, scoped update. Never edit
    // values, invent a field, or accept a repeated key.
    pub(super) fn repair_pointer_quote(&self, text: &str) -> Option<Value> {
        if self.allowed.is_empty() || !text.contains(r#""$workflow_update""#) {
            return None;
        }
        let mut candidates = self.allowed.iter().filter_map(|path| {
            let quoted = serde_json::to_string(path).ok()?;
            let (index, _) = text.match_indices(&format!("\"{quoted}")).next()?;
            let before = text[..index].trim_end();
            if !before.ends_with([',', '{']) || text.matches(&quoted).count() != 1 {
                return None;
            }
            let mut fixed = text.to_owned();
            fixed.remove(index);
            let value: Value = serde_json::from_str(&fixed).ok()?;
            let update = value.get("$workflow_update")?;
            if value.as_object()?.len() != 1 || update.get("replace")?.get(path).is_none() {
                return None;
            }
            self.replace(update).ok()?;
            Some(value)
        });
        let value = candidates.next()?;
        candidates.next().is_none().then_some(value)
    }

    // A replacement is applied to a copy, never to the accepted draft.
    // Unknown paths, stale revisions and overlapping edits reject the batch.
    pub(super) fn replace(&self, raw: &Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            revision: u32,
            replace: BTreeMap<String, Value>,
        }
        let update: Update = serde_json::from_value(raw.clone()).map_err(|e| e.to_string())?;
        let mut candidate = self.value.clone().ok_or("当前没有可修订的候选结果")?;
        if update.revision != self.revision || update.replace.is_empty() {
            return Err("候选版本已变化或修改为空".into());
        }
        // A whole experiment array is also a possible transport for a
        // field-only update. Reuse the same row and key checks as resubmission.
        if update.replace.len() == 1
            && !self.allowed.is_empty()
            && self.allowed.iter().all(|p| p.starts_with("/articles/"))
            && self.issues.iter().all(|i| i.code == "experiment")
        {
            if let Some(rows) = update.replace.get("/articles") {
                return self.scoped_experiments(serde_json::json!({"articles":rows}));
            }
        }
        let mut paths = BTreeSet::new();
        for (mut path, mut value) in update.replace {
            // A whole row echoed for an invalid key authorizes only the key.
            // Recheck the record kind and discard any unrelated edits.
            if path.strip_prefix("/records/").is_some_and(|id| id.parse::<usize>().is_ok())
                && self.allowed.contains(&format!("{path}/key"))
                && candidate.pointer(&path).is_some_and(|old| {
                    old.get("record").is_some() && old.get("record") == value.get("record")
                })
            {
                value = value.get("key").cloned().ok_or("目录修订缺少 key")?;
                path.push_str("/key");
            }
            // A whole-row correction may fix malformed fields, but a
            // different article at this position would silently erase work.
            if path
                .strip_prefix("/records/")
                .is_some_and(|id| id.parse::<usize>().is_ok())
            {
                if let Some(old) = candidate.pointer(&path) {
                    if old["record"] == "article"
                        && old["key"].as_str().is_some_and(|k| !k.is_empty())
                        && (value["record"] != old["record"] || value["key"] != old["key"])
                    {
                        return Err(format!("{path} 修订必须保留原文章 key {}", old["key"]));
                    }
                }
            }
            if !self.issues.is_empty() && !self.allowed.contains(&path) {
                // A planner may echo a citation already normalized locally.
                // Compare with the submitted revision, never an earlier patch.
                if !self.allowed.is_empty()
                    && path.starts_with("/records/")
                    && self.value.as_ref().and_then(|v| v.pointer(&path)) == Some(&value)
                {
                    continue;
                }
                return Err("补丁超出本次校验范围，请仅修改允许的路径或完整提交".into());
            }
            if paths.contains(&path) || !path.starts_with('/')
                || path
                    .match_indices('~')
                    .any(|(i, _)| !matches!(path.as_bytes().get(i + 1), Some(b'0' | b'1')))
                || path
                    .match_indices('/')
                    .skip(1)
                    .any(|(i, _)| paths.contains(&path[..i]))
            {
                return Err("请分别替换互不重叠的字段".into());
            }
            *candidate
                .pointer_mut(&path)
                .ok_or_else(|| format!("候选中不存在 {path}"))? = value;
            paths.insert(path);
        }
        if paths.is_empty() {
            return Err("补丁未修改本次校验范围内的字段".into());
        }
        Ok(candidate)
    }
}

#[test]
fn record_patch_cannot_replace_a_different_article() {
    let mut candidate = Candidate::default();
    candidate
        .stage(
            serde_json::json!({"records":[{"record":"article","key":"first"}]}),
            None,
        )
        .unwrap();
    let patch = |key| {
        serde_json::json!({"revision":1,"replace":{"/records/0":{
            "record":"article","key":key,"title":"修订"
        }}})
    };
    assert!(candidate.replace(&patch("second")).is_err());
    assert_eq!(
        candidate.replace(&patch("first")).unwrap()["records"][0]["title"],
        "修订"
    );
}

#[test]
fn sentence_retry_only_replaces_the_rejected_slot() {
    use serde_json::json;
    let mut candidate = Candidate::default();
    let patch = |values: Value| json!({"base":"draft","changes":[{"target":"explanation","value":values}]});
    candidate.stage(patch(json!({"s1":"原句。","s3":"错误。"})), None).unwrap();
    candidate.reject(Rejection {
        message: "修订句子".into(),
        issues: vec![Issue {
            path: "/changes/0/value/s3".into(),
            code: "sentence".into(),
            message: "重复".into(),
        }],
    });
    let (example, _) = candidate.article_changes().unwrap();
    assert_eq!(example["changes"][0]["value"], json!({"s3":"修订后的一句。"}));
    let retry = patch(json!({"s1":"越权。","s3":"修正。"}));
    assert_eq!(candidate.article_retry(&retry).unwrap().unwrap(),
        patch(json!({"s1":"原句。","s3":"修正。"})));
}
