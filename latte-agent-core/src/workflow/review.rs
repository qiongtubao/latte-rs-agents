//! Per-item review state, serialized with the accepting workflow step.
//! A request for evidence is not an implicit decision on its siblings.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const UNCHANGED_FIELDS: &str = "以下阻断问题指定的字段未修改：";

/// Build review versions in dependency order. Binding the upstream versions
/// makes a change invalidate all descendants, including across checkpoints.
#[derive(Default)]
pub(crate) struct Versions(BTreeMap<String, String>);

impl Versions {
    pub(crate) fn add<'a>(
        &mut self,
        key: &str,
        content: &[u8],
        dependencies: impl IntoIterator<Item = &'a String>,
    ) -> Result<(), String> {
        use ring::digest::{Context, SHA256};
        if key.is_empty() || self.0.contains_key(key) {
            return Err(format!("审阅项标识为空或重复：{key}"));
        }
        let mut digest = Context::new(&SHA256);
        // Preserve standalone hashes for leaves. For dependent items bind
        // both edge identities and versions in deterministic order.
        let dependencies = dependencies.into_iter().collect::<BTreeSet<_>>();
        if !dependencies.is_empty() {
            digest.update(b"workflow-review-v1");
            digest.update(&(content.len() as u64).to_be_bytes());
        }
        digest.update(content);
        for dependency in dependencies {
            let version = self
                .0
                .get(dependency)
                .ok_or_else(|| format!("审阅项 {key} 的依赖 {dependency} 必须在此前出现"))?;
            digest.update(&(dependency.len() as u64).to_be_bytes());
            digest.update(dependency.as_bytes());
            digest.update(version.as_bytes());
        }
        let version = digest
            .finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        self.0.insert(key.to_owned(), version);
        Ok(())
    }

    pub(crate) fn ledger(self, previous: Option<&Ledger>) -> Result<Ledger, String> {
        Ledger::for_items(self.0, previous)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    #[default]
    Pending,
    NeedsEvidence,
    NeedsRevision,
    Approved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Item {
    version: String,
    status: Status,
    decisions: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Ledger(BTreeMap<String, Item>);

impl Ledger {
    fn for_items(
        items: impl IntoIterator<Item = (String, String)>,
        previous: Option<&Self>,
    ) -> Result<Self, String> {
        let mut next = BTreeMap::new();
        for (key, version) in items {
            let item = previous
                .and_then(|ledger| ledger.0.get(&key))
                .filter(|item| item.version == version)
                .cloned()
                .unwrap_or(Item {
                    version,
                    status: Status::Pending,
                    decisions: 0,
                });
            if key.is_empty() || next.insert(key.clone(), item).is_some() {
                return Err(format!("审阅项标识为空或重复：{key}"));
            }
        }
        if next.is_empty() {
            return Err("审阅清单不能为空".into());
        }
        Ok(Self(next))
    }

    pub(crate) fn open(&self) -> Vec<String> {
        self.0
            .iter()
            .filter(|(_, item)| item.status != Status::Approved)
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(crate) fn reopen_approval(&mut self, key: &str) {
        if let Some(item) = self.0.get_mut(key).filter(|i| i.status == Status::Approved) {
            item.status = Status::Pending;
        }
    }

    pub(crate) fn pending_review(&self, key: &str) -> bool {
        self.0.get(key).is_some_and(|item| item.status == Status::Pending)
    }

    pub(crate) fn version(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(|item| item.version.as_str())
    }

    pub(crate) fn approved(&self, key: &str) -> bool {
        self.0
            .get(key)
            .is_some_and(|item| item.status == Status::Approved)
    }

    // Apply a batch to a copy. Invalid or incomplete final receipts never
    // mutate the base, including when the same model turn retries.
    pub(crate) fn decide<'a>(
        &self,
        decisions: impl IntoIterator<Item = (&'a str, Status)>,
        final_receipt: bool,
    ) -> Result<Self, String> {
        let mut next = self.clone();
        let mut seen = BTreeSet::new();
        for (key, status) in decisions {
            if !seen.insert(key) || status == Status::Pending {
                return Err(format!("审阅项 {key} 的结论重复、冲突或无效"));
            }
            let item = next
                .0
                .get_mut(key)
                .filter(|item| item.status != Status::Approved)
                .ok_or_else(|| format!("审阅项 {key} 不属于本轮待审范围"))?;
            item.status = status;
            item.decisions = item.decisions.checked_add(1).ok_or("审阅计数溢出")?;
        }
        if final_receipt {
            let open = next.open();
            if !open.is_empty() {
                return Err(format!("缺少明确通过的审阅项：{}", open.join(", ")));
            }
        }
        Ok(next)
    }
}

// Review decisions and outstanding corrections have different lifetimes.
// A new item version invalidates its approval, but never erases a blocker.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Issue {
    pub target: String,
    /// Other validated paths that can address this same finding. The
    /// chosen edit still needs its own resolution against the new draft.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<String>,
    pub requirement: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Resolution {
    #[serde(deserialize_with = "resolution_id")]
    pub id: usize,
    pub evidence: String,
}

// Models sometimes quote just some IDs in a resolution list. Only
// canonical decimal strings round-trip to the same ledger key.
fn resolution_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Number(usize),
        Text(String),
    }
    match Id::deserialize(d)? {
        Id::Number(n) => Ok(n),
        Id::Text(s) => s
            .parse::<usize>()
            .ok()
            .filter(|n| n.to_string() == s)
            .ok_or_else(|| serde::de::Error::custom("resolutions.id 必须是整数编号")),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change {
    id: usize,
    // The first id in this patch. Older entries lack a proven batch boundary.
    #[serde(default)]
    batch: usize,
    issue: Issue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reported_target: Option<String>,
    before: serde_json::Value,
    after: serde_json::Value,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct IssueLedger(Vec<Change>);

impl IssueLedger {
    // Each applied patch starts a batch at its first change ID. Legacy
    // histories without that boundary cannot justify a smaller retry count.
    pub(crate) fn patch_count(&self, owns: impl Fn(&str) -> bool) -> Option<usize> {
        let mut batch = 0;
        let mut counted = BTreeSet::new();
        for (index, change) in self.0.iter().enumerate() {
            if change.id != index + 1 || change.batch == 0
                || (change.batch != batch && change.batch != change.id)
            {
                return None;
            }
            batch = change.batch;
            if owns(&change.issue.target) {
                counted.insert(batch);
            }
        }
        Some(counted.len())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    // Number only the projected copy. Durable receipts, prior resolutions
    // and batch boundaries always use the original ledger IDs.
    pub(crate) fn local_checks(mut self) -> (Self, Vec<usize>) {
        let ids = self.0.iter_mut().enumerate()
            .map(|(index, change)| std::mem::replace(&mut change.id, index + 1))
            .collect();
        (self, ids)
    }

    // Keep historical values in the audit log. Only the current snapshot
    // can supply the value to adjudicate, including after several edits.
    pub(crate) fn review_items(
        &self,
        current: &BTreeMap<String, serde_json::Value>,
        challenge: impl Fn(&Issue) -> Option<String>,
    ) -> Vec<serde_json::Value> {
        // Preserve first-seen field order and the original IDs within each field.
        let mut positions = BTreeMap::new();
        let mut groups: Vec<(&str, Vec<serde_json::Value>)> = Vec::new();
        for change in &self.0 {
            let target = change.issue.target.as_str();
            let index = *positions.entry(target).or_insert_with(|| {
                groups.push((target, Vec::new()));
                groups.len() - 1
            });
            let mut check = serde_json::json!({
                "id": change.id,
                "requirement": change.issue.requirement,
                "changed_since_report": current.get(target).map(|v| v != &change.before),
            });
            // The original finding stays in the audit log. A disputed
            // premise still needs a resolution, but is not a new edit order.
            if let Some(reason) = challenge(&change.issue) {
                check["requirement"] = serde_json::json!(reason);
                check["disputed"] = serde_json::json!(true);
            }
            if let Some(reported) = &change.reported_target {
                check["reported_target"] = serde_json::json!(reported);
            }
            groups[index].1.push(check);
        }
        groups.into_iter().map(|(target, checks)| serde_json::json!({
            "target": target,
            "current": current.get(target),
            "checks": checks,
        })).collect()
    }

    pub(crate) fn targets(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|change| change.issue.target.as_str())
    }

    pub(crate) fn target(&self, id: usize) -> Option<&str> {
        self.0.iter().find(|change| change.id == id).map(|change| change.issue.target.as_str())
    }

    // Projections keep the original IDs even when a batch has gaps.
    pub(crate) fn projected(&self, include: impl Fn(&str) -> bool) -> Self {
        Self(self.0.iter().filter(|change| include(&change.issue.target)).cloned().collect())
    }

    // Only the engine supplies field values and allocates issue numbers.
    // The caller publishes this candidate atomically with the changed draft.
    pub(crate) fn advance(
        mut self,
        issues: &[Issue],
        before: &BTreeMap<String, serde_json::Value>,
        after: &BTreeMap<String, serde_json::Value>,
    ) -> Result<Self, String> {
        for entry in &mut self.0 {
            let target = &entry.issue.target;
            if before.get(target) != Some(&entry.after) {
                return Err(format!("问题 {} 与当前草稿不匹配", entry.id));
            }
            entry.after = after.get(target).cloned().unwrap_or_default();
            if entry.after == entry.before {
                return Err(format!("问题 {} 的 {target} 被还原到被拒版本", entry.id));
            }
        }
        let batch = self.0.len() + 1;
        let mut unchanged = Vec::new();
        for issue in issues {
            // Prefer a real edit to the requested path. Do not silently
            // guess between competing changes when that path was untouched.
            let mut target = &issue.target;
            if before.get(target) == after.get(target) {
                let mut changed = issue.alternatives.iter().filter(|p| before.get(*p) != after.get(*p));
                if let Some(path) = changed.next() {
                    if changed.next().is_some() {
                        return Err(format!("{target} 同时修改多项备选字段，无法唯一绑定，请只选一项"));
                    }
                    target = path;
                }
            }
            let old = before.get(target).ok_or_else(|| format!("未知修订字段 {target}"))?;
            let new = after.get(target).ok_or_else(|| format!("缺少修订字段 {target}"))?;
            if old == new {
                if !unchanged.contains(&target.as_str()) {
                    unchanged.push(target.as_str());
                }
                continue;
            }
            self.0.push(Change {
                id: self.0.len() + 1,
                batch,
                reported_target: (target != &issue.target).then(|| issue.target.clone()),
                issue: Issue { target: target.clone(), requirement: issue.requirement.clone(), alternatives: vec![] },
                before: old.clone(),
                after: new.clone(),
            });
        }
        if !unchanged.is_empty() {
            return Err(format!("{UNCHANGED_FIELDS}{}", unchanged.join("、")));
        }
        Ok(self)
    }

    fn pending(&self, resolutions: &[Resolution]) -> Result<BTreeSet<usize>, String> {
        let mut pending = self.0.iter().map(|e| e.id).collect::<BTreeSet<_>>();
        for item in resolutions {
            if item.evidence.trim().is_empty() || !pending.remove(&item.id) {
                return Err(format!("问题 {} 缺少验收依据、编号重复或不存在", item.id));
            }
        }
        Ok(pending)
    }

    pub(crate) fn missing_for(
        &self,
        resolutions: &[Resolution],
        include: impl Fn(&str) -> bool,
    ) -> Result<Self, String> {
        let pending = self.pending(resolutions)?;
        Ok(Self(self.0.iter().filter(|change| pending.contains(&change.id)
            && include(&change.issue.target)).cloned().collect()))
    }

    // A reviewer can resolve an old requirement while raising another
    // against the same field. Never credit that field as closed this round.
    pub(crate) fn retain_uncontested(
        &self,
        issues: &[Issue],
        resolutions: &mut Vec<Resolution>,
    ) -> Result<(), String> {
        self.pending(resolutions)?;
        let blocked: BTreeSet<_> = issues.iter().map(|i| i.target.as_str()).collect();
        let contested: BTreeSet<_> = self.0.iter()
            .filter(|e| blocked.contains(e.issue.target.as_str()))
            .map(|e| e.id)
            .collect();
        resolutions.retain(|r| !contested.contains(&r.id));
        Ok(())
    }

    // Only credit removal of previously blocked fields in the latest patch.
    // A partial resolution adjusts retry accounting, never final approval.
    pub(crate) fn narrowed(
        &self,
        issues: &[Issue],
        resolutions: &[Resolution],
    ) -> Result<bool, String> {
        let pending = self.pending(resolutions)?;
        let targets: BTreeSet<_> = issues.iter().map(|i| i.target.as_str()).collect();
        if self.0.iter().any(|e| !pending.contains(&e.id) && targets.contains(e.issue.target.as_str())) {
            return Err("同一字段不能同时标记为已解决和待修订".into());
        }
        let Some(batch) = self.0.last().map(|e| e.batch).filter(|b| *b != 0) else {
            return Ok(false);
        };
        let latest = self.0.iter().filter(|e| e.batch == batch);
        let prior: BTreeSet<_> = latest.clone().map(|e| e.issue.target.as_str()).collect();
        Ok(!targets.is_empty() && targets.len() < prior.len() && targets.is_subset(&prior)
            && latest.filter(|e| !targets.contains(e.issue.target.as_str()))
                .all(|e| !pending.contains(&e.id)))
    }

    // A follow-up on a different field starts its own streak only if all
    // requested edits for this owner in the latest patch were verified.
    pub(crate) fn latest_resolved_for(
        &self,
        resolutions: &[Resolution],
        owns: impl Fn(&str) -> bool,
    ) -> bool {
        let Some(batch) = self.0.last().map(|e| e.batch).filter(|b| *b != 0) else {
            return false;
        };
        let Ok(pending) = self.pending(resolutions) else { return false };
        let mut found = false;
        for change in self.0.iter().filter(|e| e.batch == batch && owns(&e.issue.target)) {
            if pending.contains(&change.id) { return false; }
            found = true;
        }
        found
    }

    // Credit only a completed item from the latest patch. Findings from
    // untouched batches remain open, while reviewed ones must be accounted for.
    pub(crate) fn batch_progress(
        &self,
        issues: &[Issue],
        resolutions: &[Resolution],
        completed: impl Fn(&str) -> bool,
        deferred: impl Fn(&str) -> bool,
    ) -> bool {
        let Some(batch) = self.0.last().map(|e| e.batch).filter(|b| *b != 0) else {
            return false;
        };
        let Ok(pending) = self.pending(resolutions) else { return false };
        let mut closed = false;
        for change in &self.0 {
            let target = &change.issue.target;
            if pending.contains(&change.id) {
                if !deferred(target) && !issues.iter().any(|issue| issue.target == *target) {
                    return false;
                }
            } else if change.batch == batch && completed(target) {
                closed = true;
            }
        }
        closed
    }

    // A smaller article batch may add checks to a still-open item. Require
    // every unresolved finding to remain explicitly blocked on its field.
    pub(crate) fn pending_are_blocked(&self, issues: &[Issue], resolutions: &[Resolution]) -> bool {
        let Ok(pending) = self.pending(resolutions) else { return false };
        !pending.is_empty() && self.0.iter().filter(|e| pending.contains(&e.id))
            .all(|e| issues.iter().any(|issue| issue.target == e.issue.target))
    }

    pub(crate) fn verify(&self, resolutions: &[Resolution]) -> Result<(), String> {
        let pending = self.pending(resolutions)?;
        if !pending.is_empty() {
            return Err(format!("pass 缺少阻断问题 {pending:?} 的 resolutions，请逐项填写 id 和 evidence"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_id_only_accepts_canonical_decimal_keys() {
        let parse = |id| {
            serde_json::from_value::<Resolution>(serde_json::json!({"id":id,"evidence":"verified"}))
        };
        for id in [serde_json::json!("2"), serde_json::json!(2)] {
            assert_eq!(parse(id).unwrap().id, 2);
        }
        for id in ["02", "+2", " 2", "2.0", "2e0", "-1", "18446744073709551616"] {
            assert!(parse(serde_json::json!(id)).is_err());
        }
    }

    use Status::*;

    #[test]
    fn dependency_versions_bind_keys_and_reject_missing_or_cyclic_edges() {
        let a = "a".to_string();
        let b = "b".to_string();
        let build = |deps: Vec<&String>| {
            let mut versions = Versions::default();
            assert!(versions.add("a", b"first", [&a]).is_err());
            assert!(versions.add("a", b"first", [&b]).is_err());
            versions.add("a", b"same", []).unwrap();
            versions.add("b", b"same", []).unwrap();
            versions.add("c", b"child", deps).unwrap();
            versions.ledger(None).unwrap()
        };
        assert_ne!(build(vec![&a]), build(vec![&b]));
        assert_eq!(build(vec![&a, &b]), build(vec![&b, &a, &a]));
    }

    #[test]
    fn decisions_are_atomic_and_survive_serialization() {
        let items = || [("one".into(), "1".into()), ("two".into(), "1".into())];
        let first = Ledger::for_items(items(), None).unwrap();
        for bad in [
            [("one", Approved), ("one", Approved)],
            [("one", Approved), ("one", NeedsEvidence)],
            [("one", Approved), ("unknown", NeedsRevision)],
        ] {
            assert!(first.decide(bad, false).is_err());
        }
        assert!(first.decide([("one", Approved)], true).is_err());
        assert_eq!(first.open(), ["one", "two"]);
        let next = first
            .decide([("one", Approved), ("two", NeedsEvidence)], false)
            .unwrap();
        let recovered: Ledger =
            serde_json::from_str(&serde_json::to_string(&next).unwrap()).unwrap();
        let resumed = Ledger::for_items(items(), Some(&recovered)).unwrap();
        assert_eq!(resumed, next);
        assert!(resumed.decide([("one", NeedsRevision)], false).is_err());
        let done = resumed.decide([("two", Approved)], true).unwrap();
        assert_eq!(done.0["one"].decisions, 1);
        assert_eq!(done.0["two"].decisions, 2);
        let changed = Ledger::for_items(
            [("one".into(), "2".into()), ("two".into(), "1".into())],
            Some(&done),
        )
        .unwrap();
        assert_eq!(changed.open(), ["one"]);
        assert_eq!(changed.0["one"].status, Pending);
        assert!(Ledger::for_items(
            [("one".into(), "a".into()), ("one".into(), "b".into())],
            None
        )
        .is_err());
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum EvidenceId {
    Index(usize),
    Symbol(String),
}

/// A reviewer reports a semantic decision on its current unit. The engine
/// owns item identity, scope, dependency state, and final acceptance.
#[derive(Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Decision {
    Pass {
        reason: String,
        // A provider may emit an explicit empty change list on success.
        // The zero-length array rejects null, non-arrays and mixed verdicts.
        #[serde(default)]
        changes: [(); 0],
        #[serde(default)]
        checks: Vec<Resolution>,
        #[serde(default)]
        withdraw: Vec<String>,
    },
    Revise {
        changes: Vec<ChangeRequest>,
        #[serde(default)]
        checks: Vec<Resolution>,
    },
    Evidence { ids: Vec<EvidenceId>, reason: String },
    Blocked { reason: String },
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum ChangeRequest {
    // Compatibility with earlier reviewers that quoted editable prose.
    Quote { quote: String, reason: String },
    Slot {
        slot: String,
        reason: String,
        // Some providers append a null placeholder. Never discard a
        // substantive note, an unknown field, or a second target.
        #[serde(default, rename = "reason_note")]
        _empty_note: (),
    },
}
