//! Changes are staged against immutable inputs. Only the scheduler publishes
//! an accepted result. A rejected candidate can be corrected but never replaces
//! an upstream artifact or its approval.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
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
