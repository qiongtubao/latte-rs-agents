//! Changes are staged against immutable inputs. Only the scheduler publishes
//! an accepted result. A rejected candidate can be corrected but never replaces
//! an upstream artifact or its approval.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Merge only object members explicitly supplied by the author. Arrays have
/// no implicit identity, so editing one requires an explicit replacement.
/// Deserialize the whole result to enforce the domain's types and unknown-key
/// policy even for changes several levels below the root.
pub(crate) fn merge_fields<T: Serialize + DeserializeOwned>(
    base: Option<&T>,
    changes: Value,
    normalize: impl FnOnce(&mut Value),
) -> Result<T, String> {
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
    if !changes.is_object() {
        return Err("字段补丁必须为对象".into());
    }
    let mut next = serde_json::to_value(base).map_err(|e| e.to_string())?;
    overlay(&mut next, changes);
    normalize(&mut next);
    serde_path_to_error::deserialize(next).map_err(|e| e.to_string())
}

#[derive(Default)]
pub(super) struct Candidate {
    pub(super) revision: u32,
    pub(super) value: Option<Value>,
    pub(super) surrounding: Option<(String, String)>,
}

impl Candidate {
    pub(super) fn stage(
        &mut self,
        value: Value,
        surrounding: Option<(String, String)>,
    ) -> Result<(), String> {
        self.revision = self.revision.checked_add(1).ok_or("候选版本已耗尽")?;
        self.value = Some(value);
        self.surrounding = surrounding;
        Ok(())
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
        let mut paths = Vec::new();
        let mut budget = 1536usize;
        let mut queue = std::collections::VecDeque::from([(String::new(), value)]);
        while let Some((parent, node)) = queue.pop_front() {
            let mut add = |key: &str, child| {
                if paths.len() >= 32 || key.len() > 128 {
                    return false;
                }
                let key = key.replace('~', "~0").replace('/', "~1");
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
            let escape = |s: &str| s.replace('~', "~0").replace('/', "~1");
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
                let literal = format!("/{}", escape(name));
                if paths.contains(&literal) {
                    return Some(literal);
                }
                let (parent, key) = name.split_once('.')?;
                let pointer = format!("/{}/{}", escape(parent), escape(key));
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
        let mut paths = BTreeSet::new();
        for (path, value) in update.replace {
            if !path.starts_with('/')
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
        Ok(candidate)
    }
}
