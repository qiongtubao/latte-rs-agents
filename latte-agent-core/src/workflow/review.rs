//! Per-item review state, serialized with the accepting workflow step.
//! A request for evidence is not an implicit decision on its siblings.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    pub(crate) fn for_items(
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

#[cfg(test)]
mod tests {
    use super::*;
    use Status::*;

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
